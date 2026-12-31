package dev.troupekit.demo

import dev.troupekit.TroupekitException
import kotlinx.coroutines.delay

/**
 * Retries a resume while another worker still holds the run's lease, the refusal a relaunch right
 * after a kill gets until the 30 s lease ends. Any other error, and the last one at the deadline, is thrown.
 */
object LeaseRetry {
    const val DEADLINE_MS = 45_000L
    const val INTERVAL_MS = 1_000L
    const val CONFIG_CODE = 1u

    private val SECONDS_LEFT = Regex("about \\d+ s")

    /** The refusal's detail when it names a lease held elsewhere. Input: the error. Output: the detail, or null. */
    fun heldDetail(error: Throwable): String? =
        (error as? TroupekitException.Failure)
            ?.takeIf { it.code == CONFIG_CODE && it.detail.contains("held by another worker") }
            ?.detail

    /** The status line for a refusal, with the seconds it says are left. Input: the detail. Output: the label text. */
    fun status(detail: String): String {
        val left = SECONDS_LEFT.find(detail)?.value ?: return "Waiting for the previous run to release"
        return "Waiting for the previous run to release ($left)"
    }

    /**
     * Runs `attempt` until it succeeds, fails with a non-lease error, or the deadline passes.
     * Input: the attempt, a status callback, and an injectable clock and sleep. Output: the attempt's value.
     */
    suspend fun <T> run(
        deadlineMs: Long = DEADLINE_MS,
        intervalMs: Long = INTERVAL_MS,
        now: () -> Long = System::currentTimeMillis,
        sleep: suspend (Long) -> Unit = { delay(it) },
        held: (Throwable) -> String? = ::heldDetail,
        onWait: (String) -> Unit,
        attempt: suspend () -> T,
    ): T {
        val end = now() + deadlineMs
        while (true) {
            try {
                return attempt()
            } catch (error: Throwable) {
                val detail = held(error)
                if (detail == null || now() >= end) throw error
                onWait(status(detail))
                sleep(intervalMs)
            }
        }
    }
}
