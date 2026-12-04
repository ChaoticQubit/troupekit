package dev.troupekit.contract

import dev.troupekit.AgentBuilder
import dev.troupekit.AgentHandle
import dev.troupekit.TroupekitException
import java.io.File
import java.nio.file.Files
import java.util.UUID
import kotlinx.coroutines.runBlocking
import org.junit.Assert.assertEquals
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

private const val HUNT_TURNS = 30

private val HUNTER = """
    name = "hunter"
    display_name = "Hunter"
    role = "Follows hints"
    goal = "Keep calling the hint tool"
    instructions = "Call next_hint. Whenever it says not done, call it again. Never stop on your own."
    model = "anthropic/claude-haiku-5-5"
    max_turns = 30
    max_tokens = 2000

    [budget]
    run_usd = 0.0013
""".trimIndent()

/**
 * Skips the test without the key, or fails it when `E2E_REQUIRE` lists
 * anthropic. Input: the test name, its line and start time. Output: none.
 */
private fun needKey(test: String, line: Int, started: Long) {
    if (!System.getenv(KEY_ENV).isNullOrBlank()) return
    if ((System.getenv("E2E_REQUIRE") ?: "").split(",").contains("anthropic")) {
        record(test, line, "fail", started)
        fail("$KEY_ENV is required in this run and is not set")
    }
    record(test, line, "skip", started)
    assumeTrue("SKIP anthropic: $KEY_ENV is not set", false)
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
        needKey(test, line, started)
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

    @Test
    fun kotlinRunBudgetPausesAfterRealSpend() = runBlocking {
        val test = "RealModelTest.kotlinRunBudgetPausesAfterRealSpend"
        val line = Throwable().stackTrace[0].lineNumber
        val started = System.currentTimeMillis()
        needKey(test, line, started)
        try {
            ContractRuntime.ready()
            val tool = RecordingTool(
                toolName = "next_hint",
                behaviour = ToolBehaviour.Output("Not done yet, call next_hint again."),
            )
            val agent = AgentBuilder.fromToml(HUNTER).apiKeyEnv(KEY_ENV).tool(tool).build()
            val failure = expectFailure { agent.run("Start the hunt.") }
            assertEquals(failure.message, CODES["Paused"], failure.code)
            assertTrue("paused before any real call", tool.calls.isNotEmpty())
            assertTrue("the turn limit ended the loop", tool.calls.size < HUNT_TURNS)
        } catch (e: Throwable) {
            record(test, line, "fail", started)
            throw e
        }
        record(test, line, "pass", started)
    }

    @Test
    fun kotlinKilledRunResumesInANewProcess() = runBlocking {
        val test = "RealModelTest.kotlinKilledRunResumesInANewProcess"
        val line = Throwable().stackTrace[0].lineNumber
        val started = System.currentTimeMillis()
        needKey(test, line, started)
        try {
            ContractRuntime.ready()
            val dir = Files.createTempDirectory("troupekit-b4").toFile()
            val database = File(dir, "runs.db")
            val marker = File(dir, "marker")
            val idFile = File(dir, "run-id")
            val javaBin = File(System.getProperty("java.home"), "bin/java").path
            val worker = ProcessBuilder(
                javaBin,
                "-cp",
                System.getProperty("java.class.path"),
                "-Djna.library.path=" + System.getProperty("jna.library.path"),
                "-Dtroupekit.repo=" + System.getProperty("troupekit.repo"),
                "dev.troupekit.contract.KillWorkerKt",
                database.path,
                marker.path,
                idFile.path,
            ).inheritIO().start()
            val deadline = System.currentTimeMillis() + KILL_WAIT_MS
            while (!marker.exists()) {
                assertTrue("the worker ended before the tool call", worker.isAlive)
                assertTrue("the worker never reached the tool", System.currentTimeMillis() < deadline)
                Thread.sleep(100)
            }
            worker.destroyForcibly().waitFor()
            val code = "K" + UUID.randomUUID().toString().take(8)
            val tool = LockboxTool(code)
            val answer = resumeAfterLease(keeper(database.path, tool), idFile.readText().trim())
            assertTrue("the resumed run never ran the tool", tool.calls >= 1)
            assertTrue("the resumed run did not answer from the tool: $answer", answer.contains(code))
        } catch (e: Throwable) {
            record(test, line, "fail", started)
            throw e
        }
        record(test, line, "pass", started)
    }
}

private const val KILL_WAIT_MS = 120_000L

/**
 * Resumes `runId` once the killed worker's 1 s lease ends. A refusal must
 * be Config naming the held lease; it waits the "about N s" left plus 2 s,
 * at most 10 s, and tries again, within KILL_WAIT_MS in all.
 * Input: the agent and the run id. Output: the answer.
 */
private suspend fun resumeAfterLease(agent: AgentHandle, runId: String): String {
    val deadline = System.currentTimeMillis() + KILL_WAIT_MS
    while (true) {
        try {
            return agent.resume(runId)
        } catch (error: TroupekitException.Failure) {
            val held = error.code == 1u && error.detail.contains("held by another worker")
            if (!held || System.currentTimeMillis() >= deadline) throw error
            Thread.sleep(leaseWaitMs(error.detail))
        }
    }
}

/**
 * Reads the seconds a lease refusal says are left, plus 2 s, at most 10 s.
 * Input: the refusal text. Output: the wait in ms.
 */
private fun leaseWaitMs(message: String): Long {
    val seconds = Regex("""about (\d+) s""").find(message)?.groupValues?.get(1)?.toLongOrNull() ?: 0L
    return minOf(seconds + 2, 10L) * 1_000
}
