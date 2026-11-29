package dev.troupekit.demo

import java.io.File
import java.nio.file.Files
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import kotlin.coroutines.Continuation
import kotlin.coroutines.EmptyCoroutineContext
import kotlin.coroutines.startCoroutine
import kotlin.test.Test
import kotlin.test.assertFailsWith
import kotlin.test.assertTrue

/**
 * JVM tests of the non-scripted agent build against the host troupekit library: the cloud path
 * (persona model, a key, the platform transport and `HashEmbedder`) builds and ingests the real
 * support articles offline, and a build with neither a model nor a key fails with a clear message.
 */
class SupportAgentBuildTest {
    private val support = File(checkNotNull(System.getProperty("troupekit.repo")), "crates/troupekit/examples/support")
    private val persona = File(support, "support.toml").readText()
    private val docs = File(support, "docs")

    private fun database(): String = Files.createTempDirectory("demo").resolve("troupekit.db").toString()

    private fun <T> await(block: suspend () -> T): T {
        val latch = CountDownLatch(1)
        var outcome: Result<T>? = null
        block.startCoroutine(Continuation(EmptyCoroutineContext) {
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
    fun neitherModelNorKeyFails() {
        val error = assertFailsWith<IllegalStateException> {
            await { SupportAgent.build(persona, docs, database(), model = null, apiKey = null) }
        }
        assertTrue(error.message!!.startsWith("No model available"))
    }
}
