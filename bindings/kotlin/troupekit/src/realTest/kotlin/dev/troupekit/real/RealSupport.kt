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

/**
 * Records every call of the agent in the shared e2e spend ledger.
 * Input: an agent builder. Output: the builder with the ledger attached at
 * the 5 USD e2e cap. Fails, never skips, when a model key is set and
 * `E2E_SPEND_DB` or `E2E_RUN_KEY` is missing or empty; without a key it
 * returns the builder, as nothing can spend.
 */
internal fun capped(builder: AgentBuilder): AgentBuilder {
    if (System.getenv(MODEL_KEY_ENV).isNullOrBlank()) return builder
    val path = System.getenv("E2E_SPEND_DB")?.trim().orEmpty()
    val runKey = System.getenv("E2E_RUN_KEY")?.trim().orEmpty()
    check(path.isNotEmpty() && runKey.isNotEmpty()) {
        "E2E_SPEND_DB and E2E_RUN_KEY are required with a model key: a paid run must record in the e2e ledger"
    }
    return builder.spendLedger(path, runKey, LEDGER_CAP_USD_MICROS)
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
