package dev.troupekit.contract

import dev.troupekit.AgentBuilder
import dev.troupekit.AgentHandle
import dev.troupekit.HostTool
import java.io.File
import kotlinx.coroutines.runBlocking

internal const val KEEPER = """
name = "keeper"
display_name = "Keeper"
role = "Reads the lockbox"
goal = "Report the lockbox code"
instructions = "Call lockbox once, then reply with the code it returns and nothing else."
model = "anthropic/claude-haiku-5-5"
max_turns = 4
max_tokens = 200

[budget]
run_usd = 0.05
"""

/**
 * Returns a fixed lockbox code. With `marker` set it writes the marker and
 * then blocks, so the test kills the process inside the tool call.
 * Input: the code and an optional marker file. Output: `calls` counts calls.
 */
internal class LockboxTool(private val code: String, private val marker: File? = null) : HostTool {
    @Volatile
    var calls = 0
        private set

    override fun name(): String = "lockbox"

    override fun description(): String = "Opens the lockbox and returns its code."

    override fun schemaJson(): String = """{"type":"object","properties":{}}"""

    override fun call(argsJson: String): String {
        calls += 1
        if (marker != null) {
            marker.writeText("inside")
            Thread.sleep(3_600_000)
        }
        return "The code is $code."
    }
}

/**
 * Builds the keeper agent on the SQLite file with `tool`.
 * Input: the database path and the tool. Output: the built agent.
 */
internal suspend fun keeper(database: String, tool: LockboxTool): AgentHandle =
    AgentBuilder.fromToml(KEEPER.trimIndent())
        .apiKeyEnv("ANTHROPIC_API_KEY")
        .sqlite(database)
        .leaseMs(1_000uL)
        .tool(tool)
        .build()

/**
 * The process `kotlinKilledRunResumesInANewProcess` kills: starts the run
 * on the SQLite file, saves its id and resumes it until the tool blocks.
 * Input: the database, marker and run id file paths. Output: none.
 */
fun main(args: Array<String>) = runBlocking {
    check(args.size == 3) { "usage: KillWorkerKt <database> <marker> <run id file>" }
    val (database, marker, idFile) = args
    ContractRuntime.ready()
    val agent = keeper(database, LockboxTool("unused", File(marker)))
    val runId = agent.start("Open the lockbox.")
    File(idFile).writeText(runId)
    agent.resume(runId)
    Unit
}
