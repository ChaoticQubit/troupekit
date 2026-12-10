package dev.troupekit

import kotlin.coroutines.cancellation.CancellationException

/**
 * Waits for the next event; cancelling the awaiting coroutine cancels the
 * run, which stops after its step in flight. The supported entry point:
 * import `dev.troupekit.next`. The generated `nextIgnoringCancel` leaves
 * the run going, and billed, after the coroutine is cancelled.
 * Input: none. Output: the next event, or null once the run ended.
 */
suspend fun RunStreamInterface.next(): Event? =
    try {
        nextIgnoringCancel()
    } catch (e: CancellationException) {
        cancel()
        throw e
    }

/**
 * Waits for the run to end; cancelling the awaiting coroutine cancels the
 * run, which stops after its step in flight. The supported entry point:
 * import `dev.troupekit.result`. The generated `resultIgnoringCancel`
 * leaves the run going, and billed, after the coroutine is cancelled.
 * Input: none. Output: the `RunResult`.
 */
suspend fun RunStreamInterface.result(): RunResult =
    try {
        resultIgnoringCancel()
    } catch (e: CancellationException) {
        cancel()
        throw e
    }
