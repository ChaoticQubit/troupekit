package dev.troupekit.demo

import dev.troupekit.HostModel
import dev.troupekit.HostModelCaps
import dev.troupekit.HostReply
import dev.troupekit.HostRequest
import dev.troupekit.TokenSink

/**
 * Debug build: the scripted model the end-to-end tests run on.
 * The release build has the same object returning null, so it never ships.
 * Input: the pause between answer deltas, in milliseconds. Output: a new model per call.
 */
object ScriptedParts {
    fun model(gapMs: Long): HostModel? = ScriptedModel(gapMs = gapMs)
}

/**
 * Stand-in for a real model: turn one asks for `search_knowledge`; once a tool result is in the
 * request it holds `holdMs`, then streams a fixed answer, `gapMs` between deltas. It keeps no state,
 * so a resumed run gets the same reply. Input: the request. Output: a tool call or the answer.
 */
class ScriptedModel(private val holdMs: Long = 4_000, private val gapMs: Long = 800) : HostModel {
    init {
        require(holdMs >= 0 && gapMs >= 0) { "delays must not be negative" }
    }

    override fun id(): String = "scripted/support"

    override fun capabilities(): HostModelCaps =
        HostModelCaps(tools = true, jsonSchema = false, streaming = true, contextTokens = 8192u)

    override fun generate(request: HostRequest, sink: TokenSink): HostReply {
        if (request.messages.none { it.toolCallId != null }) {
            return HostReply(text = "", inputTokens = 0u, outputTokens = 0u, toolCallsJson = TOOL_CALL)
        }
        Thread.sleep(holdMs)
        for (delta in DELTAS) {
            sink.delta(delta)
            Thread.sleep(gapMs)
        }
        val answer = DELTAS.joinToString("")
        check(answer.startsWith("Open Settings") && answer.contains("account-password-reset.md"))
        return HostReply(text = answer, inputTokens = 0u, outputTokens = 0u)
    }

    companion object {
        const val TOOL_CALL = """[{"name":"search_knowledge","arguments":{"query":"reset password","limit":3}}]"""
        val DELTAS = listOf(
            "Open Settings, ",
            "tap Account, ",
            "then Reset password. ",
            "We email you a link that works for one hour. ",
            "Source: account-password-reset.md",
        )
    }
}
