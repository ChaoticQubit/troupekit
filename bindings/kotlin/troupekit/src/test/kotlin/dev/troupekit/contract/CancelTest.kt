package dev.troupekit.contract

import dev.troupekit.HostModel
import dev.troupekit.HostModelCaps
import dev.troupekit.HostReply
import dev.troupekit.HostRequest
import dev.troupekit.RunStream
import dev.troupekit.TokenSink
import dev.troupekit.next
import dev.troupekit.result
import java.util.Collections
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test

/**
 * A host model whose first call blocks until released and records every
 * request. Input: the replies, one per call. Output: `calls` counts the
 * calls made, `entered` opens once the first call began.
 */
class GatedModel(private val replies: List<String>) : HostModel {
    private val seen = Collections.synchronizedList(mutableListOf<String>())
    val entered = CountDownLatch(1)
    val release = CountDownLatch(1)

    val calls: Int
        get() = seen.size

    override fun id(): String = "gated"

    override fun capabilities(): HostModelCaps =
        HostModelCaps(tools = false, jsonSchema = false, streaming = true, contextTokens = 4096u)

    override fun generate(request: HostRequest, sink: TokenSink): HostReply {
        val turn = seen.size
        seen.add(render(request))
        if (turn == 0) {
            entered.countDown()
            check(release.await(30, TimeUnit.SECONDS)) { "the test never released the model" }
        }
        val text = replies[minOf(turn, replies.size - 1)]
        sink.delta(text)
        return HostReply(text = text, inputTokens = 3uL, outputTokens = 1uL)
    }
}

/**
 * Cancelling a coroutine that awaits a stream through the supported
 * `dev.troupekit.next` and `result` entry points cancels the run, so no
 * further model call is made and billed.
 */
class CancelTest {
    @Before
    fun runtime() {
        ContractRuntime.ready()
    }

    private suspend fun gatedStream(): Pair<GatedModel, RunStream> {
        val model = GatedModel(listOf(toolReply("echo", mapOf("text" to "hi")), answerReply("done")))
        val agent = hostAgent(model, listOf(RecordingTool())).build()
        return model to agent.stream("echo hi")
    }

    private suspend fun assertRunCancelled(model: GatedModel, stream: RunStream) {
        model.release.countDown()
        val failure = withTimeout(30_000) { expectFailure { stream.result() } }
        assertEquals(CODES["Cancelled"], failure.code)
        assertEquals(1, model.calls)
    }

    @Test
    fun test_cancelled_next_cancels_the_run() = runBlocking<Unit> {
        val (model, stream) = gatedStream()
        val waiter = launch(Dispatchers.Default, start = CoroutineStart.UNDISPATCHED) {
            while (stream.next() != null) {
                continue
            }
        }
        assertTrue(model.entered.await(30, TimeUnit.SECONDS))
        waiter.cancel()
        waiter.join()
        assertRunCancelled(model, stream)
    }

    @Test
    fun test_cancelled_result_cancels_the_run() = runBlocking<Unit> {
        val (model, stream) = gatedStream()
        val waiter = launch(Dispatchers.Default, start = CoroutineStart.UNDISPATCHED) { stream.result() }
        assertTrue(model.entered.await(30, TimeUnit.SECONDS))
        waiter.cancel()
        waiter.join()
        assertRunCancelled(model, stream)
    }
}
