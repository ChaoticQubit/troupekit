package dev.troupekit.demo

import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFailsWith
import kotlin.test.assertTrue
import kotlinx.coroutines.runBlocking

/** JVM tests of the lease retry with a fake clock and sleep: it retries only the lease refusal and stops at the deadline. */
class LeaseRetryTest {
    private class Held(val detail: String) : Exception(detail)

    private var clock = 0L
    private val waits = mutableListOf<String>()

    private fun held(error: Throwable): String? = (error as? Held)?.detail

    private suspend fun <T> retry(deadlineMs: Long = 45_000, attempt: suspend () -> T): T =
        LeaseRetry.run(
            deadlineMs = deadlineMs,
            now = { clock },
            sleep = { clock += it },
            held = ::held,
            onWait = { waits.add(it) },
            attempt = attempt,
        )

    @Test
    fun retriesUntilTheLeaseEnds() = runBlocking {
        var calls = 0
        val value = retry { if (++calls < 4) throw Held("held by another worker; about 29 s") else "ok" }
        assertEquals("ok", value)
        assertEquals(4, calls)
        assertEquals(3, waits.size)
        assertTrue(waits[0].contains("about 29 s"))
    }

    @Test
    fun otherErrorsAreNotRetried() = runBlocking {
        var calls = 0
        assertFailsWith<IllegalStateException> { retry<String> { calls++; throw IllegalStateException("boom") } }
        assertEquals(1, calls)
        assertTrue(waits.isEmpty())
    }

    @Test
    fun throwsTheLastRefusalAtTheDeadline() = runBlocking {
        var calls = 0
        assertFailsWith<Held> { retry<String>(deadlineMs = 5_000) { calls++; throw Held("held by another worker") } }
        assertEquals(6, calls)
    }
}
