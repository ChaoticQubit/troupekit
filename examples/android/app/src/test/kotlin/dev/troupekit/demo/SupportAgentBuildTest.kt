package dev.troupekit.demo

import dev.troupekit.next
import dev.troupekit.result
import java.io.File
import java.nio.file.Files
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import kotlin.coroutines.Continuation
import kotlin.coroutines.startCoroutine
import kotlin.test.Test
import kotlin.test.assertFailsWith
import kotlin.test.assertTrue
import kotlinx.coroutines.Dispatchers

/**
 * JVM tests of the agent build against the host troupekit library on the real support articles:
 * the cloud path builds offline, the scripted host model streams the cited answer end to end,
 * and a build with neither a model nor a key fails with a clear message.
 */
class SupportAgentBuildTest {
    private val support = File(checkNotNull(System.getProperty("troupekit.repo")), "crates/troupekit/examples/support")
    private val persona = File(support, "support.toml").readText()
    private val docs = File(support, "docs")

    private fun database(): String = Files.createTempDirectory("demo").resolve("troupekit.db").toString()

    private fun <T> await(block: suspend () -> T): T {
        val latch = CountDownLatch(1)
        var outcome: Result<T>? = null
        block.startCoroutine(Continuation(Dispatchers.Default) {
            outcome = it
            latch.countDown()
        })
        check(latch.await(60, TimeUnit.SECONDS)) { "build did not finish" }
        return checkNotNull(outcome).getOrThrow()
    }

    @Test
    fun cloudPathWithKeyBuilds() {
        val handle = await { SupportAgent.build(persona, docs, database(), model = null, apiKey = "test-key") }
        handle.close()
    }

    @Test
    fun scriptedPathStreamsTheAnswer() {
        val handle = await {
            SupportAgent.build(persona, docs, database(), model = ScriptedModel(holdMs = 0, gapMs = 0), apiKey = null)
        }
        val answer = await {
            val stream = handle.stream("How do I reset my password?")
            while (stream.next() != null) Unit
            stream.result().text
        }
        handle.close()
        assertTrue(answer.startsWith("Open Settings") && answer.contains("account-password-reset.md"), answer)
    }

    @Test
    fun neitherModelNorKeyFails() {
        val error = assertFailsWith<IllegalStateException> {
            await { SupportAgent.build(persona, docs, database(), model = null, apiKey = null) }
        }
        assertTrue(error.message!!.startsWith("No model available"))
    }
}
