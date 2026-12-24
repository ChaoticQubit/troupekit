package dev.troupekit.real

import dev.troupekit.AgentBuilder
import dev.troupekit.HostTool
import dev.troupekit.RuntimeSettings
import dev.troupekit.TroupekitException
import dev.troupekit.initialize
import java.util.Collections

internal const val PAUSED = 12u

private const val INVALID_ARGUMENT = 16u

private const val EVENT_BUFFER = 16

private const val MODEL_KEY_ENV = "ANTHROPIC_API_KEY"

internal const val LEDGER_CAP_USD_MICROS = 5_000_000uL

private const val E2E_JOB_TIMEOUT_MINUTES = 120uL

internal const val LEDGER_HOLD_MS = E2E_JOB_TIMEOUT_MINUTES * 60_000uL

/**
 * Says why the ledger identity is not the GitHub run's own.
 * Input: the environment, `E2E_SPEND_DB` and `E2E_RUN_KEY`. Output: null
 * outside GitHub Actions or when both equal the run's identity, else the
 * reason. `GITHUB_*` and `RUNNER_*` cannot be overridden by a step; `E2E_*`
 * can.
 */
internal fun githubIdentityError(env: Map<String, String>, path: String, runKey: String): String? {
    if (env["GITHUB_ACTIONS"].isNullOrEmpty()) return null
    val runId = env["GITHUB_RUN_ID"].orEmpty()
    val attempt = env["GITHUB_RUN_ATTEMPT"].orEmpty()
    val temp = env["RUNNER_TEMP"].orEmpty()
    if (runId.isEmpty() || attempt.isEmpty() || temp.isEmpty()) {
        return "GITHUB_RUN_ID, GITHUB_RUN_ATTEMPT and RUNNER_TEMP must be set under GITHUB_ACTIONS"
    }
    if (runKey != "$runId-$attempt") return "E2E_RUN_KEY must be $runId-$attempt under GITHUB_ACTIONS"
    val own = java.io.File(temp, "e2e-spend.db").path
    if (path != own) return "E2E_SPEND_DB must be $own under GITHUB_ACTIONS"
    return null
}

/**
 * Says why a run key is refused. Input: `E2E_RUN_KEY`. Output: null for a key
 * with no surrounding whitespace, else the reason: a padded key would open a
 * second period with its own cap.
 */
internal fun runKeyError(runKey: String): String? {
    if (runKey != runKey.trim()) return "E2E_RUN_KEY must not start or end with whitespace, got '$runKey'"
    return null
}

/**
 * Says why a ledger path is refused as relative or padded.
 * Input: `E2E_SPEND_DB`. Output: null for an unpadded absolute path, else the reason:
 * each working directory would open its own ledger with its own cap.
 */
internal fun spendPathError(path: String): String? {
    if (path != path.trim()) return "E2E_SPEND_DB must not start or end with whitespace, got '$path'"
    if (java.io.File(path).isAbsolute) return null
    return "E2E_SPEND_DB must be an absolute path, got $path"
}

/**
 * Records every call of the agent in the shared e2e spend ledger.
 * Input: an agent builder. Output: the builder with the ledger attached at
 * the 5 USD e2e cap. Fails, never skips, when a model key is set and
 * `E2E_SPEND_DB` or `E2E_RUN_KEY` is missing, empty or, under GitHub
 * Actions, not the run's own, `E2E_SPEND_DB` is relative or padded, or
 * `E2E_RUN_KEY` is padded; without a key it returns the builder, as
 * nothing can spend.
 */
internal fun capped(builder: AgentBuilder): AgentBuilder {
    if (System.getenv(MODEL_KEY_ENV).isNullOrBlank()) return builder
    val path = System.getenv("E2E_SPEND_DB").orEmpty()
    val runKey = System.getenv("E2E_RUN_KEY").orEmpty()
    check(path.isNotEmpty() && runKey.isNotEmpty()) {
        "E2E_SPEND_DB and E2E_RUN_KEY are required with a model key: a paid run must record in the e2e ledger"
    }
    val relative = spendPathError(path)
    check(relative == null) { relative.orEmpty() }
    val padded = runKeyError(runKey)
    check(padded == null) { padded.orEmpty() }
    val why = githubIdentityError(System.getenv(), path, runKey)
    check(why == null) { why.orEmpty() }
    return builder.spendLedger(path, runKey, LEDGER_CAP_USD_MICROS, LEDGER_HOLD_MS)
}

/**
 * A host tool that returns fixed output and records each call.
 * Input: its name and the text it returns. Output: `calls` holds the raw
 * argument JSON of every call.
 */
internal class HintTool(private val toolName: String, private val output: String) : HostTool {
    private val seen = Collections.synchronizedList(mutableListOf<String>())

    val calls: List<String>
        get() = synchronized(seen) { seen.toList() }

    override fun name(): String = toolName

    override fun description(): String = "Repeats the text it is given."

    override fun schemaJson(): String =
        """{"type":"object","properties":{"text":{"type":"string"}}}"""

    override fun call(argsJson: String): String {
        seen.add(argsJson)
        return output
    }
}

/**
 * Runs `body` and returns its `TroupekitException.Failure`.
 * Input: a suspending body. Output: the failure; fails the test when the
 * body returns normally.
 */
internal suspend fun expectFailure(body: suspend () -> Unit): TroupekitException.Failure {
    try {
        body()
    } catch (error: TroupekitException.Failure) {
        return error
    }
    throw AssertionError("expected a TroupekitException")
}

/**
 * Sets the runtime once per process, as the contract cases do.
 * Input: none. Output: `ready()` returns once `initialize` has run.
 */
internal object RealRuntime {
    init {
        try {
            initialize(
                RuntimeSettings(
                    workerThreads = 2u,
                    maxInputBytes = 1_048_576uL,
                    eventBuffer = EVENT_BUFFER.toUInt(),
                ),
            )
        } catch (error: TroupekitException.Failure) {
            check(error.code == INVALID_ARGUMENT) { "initialize failed: ${error.detail}" }
        }
    }

    /**
     * Forces the one-time `initialize` call.
     * Input: none. Output: none.
     */
    fun ready() = Unit
}
