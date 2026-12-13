package dev.troupekit.demo

import android.content.Context
import android.os.Handler
import android.os.Looper
import android.util.Log
import dev.troupekit.AgentBuilder
import dev.troupekit.AgentHandle
import dev.troupekit.EventKind
import dev.troupekit.HostModel
import dev.troupekit.KnowledgeConfig
import dev.troupekit.MemoryConfig
import dev.troupekit.Progress
import dev.troupekit.TroupekitException
import dev.troupekit.android.HttpUrlConnectionTransport
import dev.troupekit.android.OnDeviceModel
import dev.troupekit.next
import dev.troupekit.result
import java.io.File
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import kotlin.coroutines.Continuation
import kotlin.coroutines.resume
import kotlin.coroutines.startCoroutine
import kotlin.coroutines.suspendCoroutine
import kotlinx.coroutines.Dispatchers

/**
 * Launch options from the activity's extras: scripted mode (debug builds only), the test budget,
 * and the scripted model's pause between answer deltas (`scriptedGapMs`, 0 to 10000, default 800).
 * With `resumeForBudgetMs` set, Send starts the run and leaves it to the job window of that length.
 */
data class LaunchSettings(
    val scripted: Boolean = false,
    val resumeForBudgetMs: Long? = null,
    val scriptedGapMs: Long = DEFAULT_GAP_MS,
) {
    init {
        require(scriptedGapMs in 0..MAX_GAP_MS) { "scriptedGapMs out of range" }
    }

    companion object {
        const val DEFAULT_GAP_MS = 800L
        const val MAX_GAP_MS = 10_000L
    }
}

/**
 * Builds the support agent from the persona and articles in the app's assets.
 * The model is the debug scripted one when asked for, else a `.litertlm` file in the files folder,
 * else the persona's cloud model with the Keystore-sealed key. Articles use `HashEmbedder` always.
 */
object SupportAgent {
    const val USER = "demo-user"
    const val SESSION = "demo-session"
    const val INDEX = "docs_hash"

    /** Builds the agent for the app. Input: app context, launch options, key vault. Output: the handle, or a named error. */
    suspend fun build(context: Context, settings: LaunchSettings, vault: KeyVault): AgentHandle {
        val persona = context.assets.open("support.toml").use { it.readBytes().decodeToString() }
        val docs = copyDocs(context)
        val database = File(context.filesDir, "troupekit.db").path
        val modelFile = context.filesDir.listFiles()?.filter { it.isFile && it.name.endsWith(".litertlm") }?.minByOrNull { it.name }
        val model = (if (settings.scripted) ScriptedParts.model(settings.scriptedGapMs) else null)
            ?: modelFile?.let { OnDeviceModel(it.path, cacheDir = context.cacheDir.path) }
        return build(persona, docs, database, model, if (model == null) vault.load() else null)
    }

    /**
     * Builds the agent from plain inputs: a host model, or else the cloud model with `apiKey`
     * over the platform transport, never both. Input: persona TOML, articles folder, database path,
     * model, key. Output: the handle; fails when neither a model nor a key is given.
     */
    suspend fun build(persona: String, docs: File, database: String, model: HostModel?, apiKey: String?): AgentHandle {
        check(model != null || apiKey != null) {
            "No model available: tap Key and paste a cloud API key, or put a .litertlm model file in the app's files folder."
        }
        var builder = AgentBuilder.fromToml(persona)
            .sqlite(database)
            .memory(MemoryConfig(user = USER, session = SESSION, sqlite = database, preamble = true))
        builder = if (model != null) {
            builder.hostModel(model)
        } else {
            builder.apiKey(checkNotNull(apiKey)).hostTransport(HttpUrlConnectionTransport())
        }
        val knowledge = KnowledgeConfig(dir = docs.path, index = INDEX, store = database, allowFailed = false)
        return builder.knowledge(knowledge, HashEmbedder()).build()
    }

    private fun copyDocs(context: Context): File {
        val target = File(context.filesDir, "docs")
        check(target.isDirectory || target.mkdirs()) { "cannot create ${target.path}" }
        val names = context.assets.list("docs").orEmpty().filter { it.endsWith(".md") }
        check(names.isNotEmpty()) { "The support articles are missing from the app." }
        for (name in names) {
            context.assets.open("docs/$name").use { input ->
                File(target, name).outputStream().use { input.copyTo(it) }
            }
        }
        return target
    }
}

/**
 * Process-wide driver of the agent for the activity and the job: send with streaming, resume after
 * a relaunch, and resume inside the job window. Chat state changes run on the main thread only,
 * and one run call is in flight at a time; a call while busy is ignored.
 */
object AgentHost {
    private val main = Handler(Looper.getMainLooper())
    private val busy = AtomicBoolean(false)
    private lateinit var context: Context
    private val agentBuilds = AtomicInteger(0)
    @Volatile private var agent: AgentHandle? = null
    private var keyStale = false

    lateinit var state: ChatState
        private set
    lateinit var vault: KeyVault
        private set
    @Volatile var settings = LaunchSettings()

    /** Number of agents built in this process, shown on scripted launches for the end-to-end tests. */
    val builds: Int
        get() = agentBuilds.get()

    /** Creates the state once per process. Input: any context. Output: none; later calls are no-ops. */
    fun attach(context: Context) {
        check(Looper.myLooper() == Looper.getMainLooper()) { "attach runs on the main thread" }
        if (::state.isInitialized) return
        this.context = context.applicationContext
        state = ChatState(PrefsRunIdStore(this.context))
        vault = KeyVault(this.context)
    }

    /** Resumes a run left by an earlier process. Output: none; no-op when nothing is pending or busy. */
    fun resumePending() {
        val runId = state.pendingRunId ?: return
        if (!busy.compareAndSet(false, true)) return
        state.beginResume()
        call({ LeaseRetry.run(onWait = { status -> main.post { state.waiting(status) } }) { handle().resume(runId) } }) { result ->
            result.fold(state::finish, ::report)
        }
    }

    /** Asks one question. Input: the text. Output: none; the answer or failure lands on the state. */
    fun send(question: String) {
        if (!busy.compareAndSet(false, true)) return
        if (settings.resumeForBudgetMs != null) {
            call({ handle().start(question) }) { result ->
                result.fold({ runId ->
                    state.begin(question, runId)
                    ResumeJobService.schedule(context)
                }, ::report)
            }
        } else {
            call({ stream(question) }) { result -> result.fold(state::finish, ::report) }
        }
    }

    /** Runs one job window over the stored run. Input: called once when done. Output: false when there is nothing to run. */
    fun runWindow(done: (Boolean) -> Unit): Boolean {
        val runId = state.pendingRunId ?: return false
        if (!busy.compareAndSet(false, true)) return false
        val budget = (settings.resumeForBudgetMs ?: ResumeJobService.BUDGET_MS).toULong()
        call({ handle().resumeFor(runId, budget) }) { result ->
            result.fold({ progress ->
                apply(progress)
                done(true)
            }, { error ->
                report(error)
                done(false)
            })
        }
        return true
    }

    /**
     * Drops the built agent so the next call uses a changed key. Runs on the main thread.
     * Output: none; while a call is in flight the agent is marked stale and dropped when it ends.
     */
    fun keyChanged() {
        check(Looper.myLooper() == Looper.getMainLooper()) { "keyChanged runs on the main thread" }
        if (busy.get()) {
            keyStale = true
        } else {
            agent = null
        }
    }

    private suspend fun stream(question: String): String {
        val stream = handle().stream(question)
        val runId = stream.runId()
        onMainAndWait { state.begin(question, runId) }
        while (true) {
            val event = stream.next() ?: break
            when (val kind = event.kind) {
                is EventKind.TextDelta -> main.post { state.apply(kind.text) }
                is EventKind.StepFinished -> main.post { state.stepFinished() }
                else -> Unit
            }
        }
        return stream.result().text
    }

    private suspend fun handle(): AgentHandle {
        agent?.let { return it }
        return SupportAgent.build(context, settings, vault).also {
            agent = it
            agentBuilds.incrementAndGet()
        }
    }

    private fun apply(progress: Progress) {
        when (progress) {
            is Progress.Done -> state.finish(progress.text)
            is Progress.Pending -> {
                state.pending()
                if (settings.resumeForBudgetMs == null) ResumeJobService.schedule(context)
            }
        }
    }

    private fun report(error: Throwable) {
        Log.e("TroupekitDemo", "run failed", error)
        if (error is TroupekitException.Failure) {
            state.fail(error.detail, resumable = error.runId != null || LeaseRetry.heldDetail(error) != null)
        } else {
            state.fail(error.message ?: error.toString(), resumable = state.pendingRunId != null)
        }
    }

    private suspend fun onMainAndWait(block: () -> Unit): Unit = suspendCoroutine<Unit> { continuation ->
        main.post {
            block()
            continuation.resume(Unit)
        }
    }

    private fun <T> call(block: suspend () -> T, done: (Result<T>) -> Unit) {
        block.startCoroutine(Continuation(Dispatchers.Default) { result ->
            main.post {
                try {
                    done(result)
                } finally {
                    if (keyStale) {
                        agent = null
                        keyStale = false
                    }
                    busy.set(false)
                }
            }
        })
    }
}
