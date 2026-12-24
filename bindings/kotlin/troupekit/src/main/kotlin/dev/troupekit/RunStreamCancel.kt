package dev.troupekit

import kotlin.coroutines.cancellation.CancellationException

/**
 * Waits for the next event; cancelling the awaiting coroutine cancels the
 * run, which stops after its step in flight. The supported entry point:
 * import `dev.troupekit.next`. The generated `nextIgnoringCancel` does
 * not cancel the run when the coroutine is cancelled.
 * Input: none. Output: the next event, or null once the run ended.
 */
suspend fun RunStreamInterface.next(): Event? =
    try {
        nextIgnoringCancel()
    } catch (e: CancellationException) {
        runCatching { cancel() }.exceptionOrNull()?.let(e::addSuppressed)
        throw e
    }

/**
 * Waits for the run to end; cancelling the awaiting coroutine cancels the
 * run, which stops after its step in flight. The supported entry point:
 * import `dev.troupekit.result`. The generated `resultIgnoringCancel`
 * does not cancel the run when the coroutine is cancelled.
 * Input: none. Output: the `RunResult`.
 */
suspend fun RunStreamInterface.result(): RunResult =
    try {
        resultIgnoringCancel()
    } catch (e: CancellationException) {
        runCatching { cancel() }.exceptionOrNull()?.let(e::addSuppressed)
        throw e
    }
