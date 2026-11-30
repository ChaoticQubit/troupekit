package dev.troupekit.contract

import dev.troupekit.AgentBuilder
import java.io.File
import kotlinx.coroutines.runBlocking
import org.junit.Assert.assertTrue
import org.junit.Assert.fail
import org.junit.Assume.assumeTrue
import org.junit.Test

private const val KEY_ENV = "ANTHROPIC_API_KEY"

private const val SOURCE =
    "bindings/kotlin/troupekit/src/test/kotlin/dev/troupekit/contract/RealModelTest.kt"

private val PERSONA = """
    name = "greeter"
    display_name = "Greeter"
    role = "Greets the user"
    goal = "Answer with one short greeting"
    instructions = "Greet the user by name in one short sentence."
    model = "anthropic/claude-haiku-5-5"
    max_turns = 2
    max_tokens = 200

    [budget]
    run_usd = 0.05
""".trimIndent()

/**
 * Appends one result line for the public proof page when `E2E_RESULTS`
 * names a file. Input: the test name, its source line, the status and the
 * start time in ms. Output: none.
 */
private fun record(test: String, line: Int, status: String, startedMs: Long) {
    val path = System.getenv("E2E_RESULTS") ?: return
    val ms = System.currentTimeMillis() - startedMs
    File(path).appendText(
        "{\"feature\":\"bindings.kotlin\",\"test\":\"$test\",\"source\":\"$SOURCE:$line\"," +
            "\"mode\":\"online\",\"status\":\"$status\",\"duration_ms\":$ms,\"cost_usd_micros\":null}\n",
    )
}

/**
 * The Kotlin binding against the real model: a TOML agent keyed from the
 * environment answers by name. Skips without the key, and fails when
 * `E2E_REQUIRE` lists anthropic. Spend is capped by the persona's run_usd.
 */
class RealModelTest {
    @Test
    fun kotlinAgentAnswersFromTheRealModel() = runBlocking {
        val test = "RealModelTest.kotlinAgentAnswersFromTheRealModel"
        val line = Throwable().stackTrace[0].lineNumber
        val started = System.currentTimeMillis()
        if (System.getenv(KEY_ENV).isNullOrBlank()) {
            if ((System.getenv("E2E_REQUIRE") ?: "").split(",").contains("anthropic")) {
                record(test, line, "fail", started)
                fail("$KEY_ENV is required in this run and is not set")
            }
            record(test, line, "skip", started)
            assumeTrue("SKIP anthropic: $KEY_ENV is not set", false)
        }
        try {
            ContractRuntime.ready()
            val agent = AgentBuilder.fromToml(PERSONA).apiKeyEnv(KEY_ENV).build()
            val answer = agent.run("Hi, I am Ada.")
            assertTrue(answer, answer.contains("Ada"))
        } catch (e: Throwable) {
            record(test, line, "fail", started)
            throw e
        }
        record(test, line, "pass", started)
    }
}
