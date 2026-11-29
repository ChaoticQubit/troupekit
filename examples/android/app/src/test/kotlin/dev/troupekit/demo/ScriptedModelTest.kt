package dev.troupekit.demo

import dev.troupekit.HostMessage
import dev.troupekit.HostRequest
import dev.troupekit.NoHandle
import dev.troupekit.TokenSink
import kotlin.math.abs
import kotlin.math.sqrt
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertNull
import kotlin.test.assertTrue

/**
 * JVM tests of the debug-only scripted model and hash embedder the end-to-end tests rely on:
 * the first turn asks for `search_knowledge`, a turn with a tool result streams the answer whose
 * deltas join to the reply text, and the embedder returns deterministic unit vectors.
 */
class ScriptedModelTest {
    private class Collect : TokenSink(NoHandle) {
        val deltas = mutableListOf<String>()
        override fun delta(text: String) {
            deltas.add(text)
        }
    }

    private fun request(vararg messages: HostMessage) =
        HostRequest(system = null, messages = messages.toList(), toolsJson = null, schemaJson = null, maxTokens = 512u)

    private val question = HostMessage(role = "user", text = "How do I reset my password?", toolCallsJson = null, toolCallId = null)

    @Test
    fun firstTurnCallsSearchKnowledgeWithoutText() {
        val sink = Collect()
        val reply = ScriptedModel(holdMs = 0, gapMs = 0).generate(request(question), sink)
        assertEquals("", reply.text)
        assertTrue(reply.toolCallsJson!!.contains("\"search_knowledge\""))
        assertTrue(sink.deltas.isEmpty())
    }

    @Test
    fun turnWithToolResultStreamsTheCitedAnswer() {
        val call = HostMessage(role = "assistant", text = "", toolCallsJson = ScriptedModel.TOOL_CALL, toolCallId = null)
        val result = HostMessage(role = "tool", text = "account-password-reset.md: ...", toolCallsJson = null, toolCallId = "call_0")
        val sink = Collect()
        val reply = ScriptedModel(holdMs = 0, gapMs = 0).generate(request(question, call, result), sink)
        assertNull(reply.toolCallsJson)
        assertTrue(sink.deltas.size >= 2)
        assertEquals(reply.text, sink.deltas.joinToString(""))
        assertTrue(reply.text.startsWith("Open Settings"))
        assertTrue(reply.text.contains("account-password-reset.md"))
    }

    @Test
    fun hashEmbedderIsDeterministicAndUnitLength() {
        val embedder = HashEmbedder()
        val (a, b, empty) = embedder.embed(listOf("Reset your password", "Reset your password", ""))
        assertEquals(embedder.dims().toInt(), a.size)
        assertEquals(a, b)
        assertTrue(abs(sqrt(a.sumOf { (it * it).toDouble() }) - 1.0) < 1e-5)
        assertEquals(1f, empty[0])
    }
}
