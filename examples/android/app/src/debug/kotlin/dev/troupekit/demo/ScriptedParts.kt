package dev.troupekit.demo

import dev.troupekit.HostEmbedder
import dev.troupekit.HostModel
import dev.troupekit.HostModelCaps
import dev.troupekit.HostReply
import dev.troupekit.HostRequest
import dev.troupekit.TokenSink
import kotlin.math.sqrt

/**
 * Debug build: the scripted model and word-hash embedder the end-to-end tests run on.
 * The release build has the same object returning null, so neither ships.
 * Output: a new model or embedder per call.
 */
object ScriptedParts {
    fun model(): HostModel? = ScriptedModel()

    fun embedder(): HostEmbedder? = HashEmbedder()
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

/**
 * Embedder that hashes lowercase words into a `SIZE`-long unit vector: deterministic and offline.
 * A text with no words maps to the first basis vector. Input: texts. Output: one vector per text.
 */
class HashEmbedder : HostEmbedder {
    override fun dims(): UInt = SIZE.toUInt()

    override fun embed(texts: List<String>): List<List<Float>> = texts.map(::vector)

    companion object {
        const val SIZE = 64

        fun vector(text: String): List<Float> {
            val vector = FloatArray(SIZE)
            for (word in text.lowercase().split(Regex("[^\\p{L}\\p{N}]+"))) {
                if (word.isEmpty()) continue
                var hash = 2_166_136_261u
                for (byte in word.encodeToByteArray()) {
                    hash = (hash xor byte.toUByte().toUInt()) * 16_777_619u
                }
                vector[(hash % SIZE.toUInt()).toInt()] += 1f
            }
            val norm = sqrt(vector.sumOf { (it * it).toDouble() }).toFloat()
            if (norm == 0f) {
                vector[0] = 1f
                return vector.toList()
            }
            return vector.map { it / norm }.also { check(it.size == SIZE) }
        }
    }
}
