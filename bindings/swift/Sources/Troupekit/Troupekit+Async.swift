import Foundation

/// The events of a `RunStream` as an `AsyncSequence`, so a run reads as
/// `for try await event in stream.events { ... }`.
/// Input: the stream. Output: each event until the run ends; type sugar only.
public struct RunEvents: AsyncSequence, Sendable {
    public typealias Element = Event

    let stream: RunStream

    /// Pulls the next event from the stream on each `next()` call.
    /// Input: the stream. Output: the next event, or nil once the run ended.
    /// A `TroupekitError` from the stream is rethrown unchanged.
    public struct AsyncIterator: AsyncIteratorProtocol {
        let stream: RunStream

        public mutating func next() async throws -> Event? {
            try await stream.next()
        }
    }

    public func makeAsyncIterator() -> AsyncIterator {
        AsyncIterator(stream: stream)
    }
}

extension RunStream {
    /// The run's events as an `AsyncSequence` over `next()`.
    /// Input: none. Output: a `RunEvents` sequence for `for try await`.
    /// Pull and listener are exclusive, as in the neutral layer.
    public var events: RunEvents {
        RunEvents(stream: self)
    }
}

/// Runs one model-running call with a fresh `CancelToken` that a
/// cancelled awaiting `Task` sets, so the run stops after its step in
/// flight, which is billed. The wrappers below sit on the protocols only,
/// so class- and protocol-typed callers reach one definition per name.
/// Input: the call given its token. Output: its value, or `Cancelled`.
func untilTaskCancelled<T>(_ call: (CancelToken) async throws -> T) async throws -> T {
    let token = CancelToken()
    return try await withTaskCancellationHandler {
        try await call(token)
    } onCancel: {
        token.cancel()
    }
}

extension AgentHandleProtocol {
    /// Runs the agent; cancelling the awaiting `Task` stops the run.
    /// Input: the user text. Output: the answer text.
    public func run(input: String) async throws -> String {
        try await untilTaskCancelled { try await runCancellable(input: input, cancel: $0) }
    }

    /// Runs the agent; cancelling the awaiting `Task` stops the run.
    /// Input: the user text. Output: the `RunResult`.
    public func runOutcome(input: String) async throws -> RunResult {
        try await untilTaskCancelled { try await runOutcomeCancellable(input: input, cancel: $0) }
    }

    /// Resumes a run to its end; cancelling the awaiting `Task` stops it.
    /// Input: the run id. Output: the answer text.
    public func resume(runId: String) async throws -> String {
        try await untilTaskCancelled { try await resumeCancellable(runId: runId, cancel: $0) }
    }

    /// Resumes a run for one window; cancelling the awaiting `Task` stops it.
    /// Input: the run id and the budget in ms. Output: the `Progress`.
    public func resumeFor(runId: String, budgetMs: UInt64) async throws -> Progress {
        try await untilTaskCancelled {
            try await resumeForCancellable(runId: runId, budgetMs: budgetMs, cancel: $0)
        }
    }

    /// Continues a run from one of its messages as a new run; cancelling
    /// the awaiting `Task` stops the new run.
    /// Input: run id, message index, text. Output: the `RunResult`.
    public func continueFrom(runId: String, messageIndex: UInt64, input: String) async throws -> RunResult {
        try await untilTaskCancelled {
            try await continueFromCancellable(
                runId: runId, messageIndex: messageIndex, input: input, cancel: $0)
        }
    }
}

extension GraphHandleProtocol {
    /// Runs the graph; cancelling the awaiting `Task` stops the run.
    /// Input: the input text. Output: the output text.
    public func run(input: String) async throws -> String {
        try await untilTaskCancelled { try await runCancellable(input: input, cancel: $0) }
    }

    /// Runs the graph; cancelling the awaiting `Task` stops the run.
    /// Input: the input text. Output: the `GraphResult`.
    public func runResult(input: String) async throws -> GraphResult {
        try await untilTaskCancelled { try await runResultCancellable(input: input, cancel: $0) }
    }

    /// Resumes a run to its end; cancelling the awaiting `Task` stops it.
    /// Input: the run id. Output: the output text.
    public func resume(runId: String) async throws -> String {
        try await untilTaskCancelled { try await resumeCancellable(runId: runId, cancel: $0) }
    }

    /// Resumes a run for one window; cancelling the awaiting `Task` stops it.
    /// Input: the run id and the budget in ms. Output: the `Progress`.
    public func resumeFor(runId: String, budgetMs: UInt64) async throws -> Progress {
        try await untilTaskCancelled {
            try await resumeForCancellable(runId: runId, budgetMs: budgetMs, cancel: $0)
        }
    }

    /// Answers a paused human node and continues the run; cancelling the
    /// awaiting `Task` stops the run.
    /// Input: run id, node id, JSON text. Output: the output text.
    public func answer(runId: String, node: String, valueJson: String) async throws -> String {
        try await untilTaskCancelled {
            try await answerCancellable(runId: runId, node: node, valueJson: valueJson, cancel: $0)
        }
    }
}

extension RunStreamProtocol {
    /// Waits for the next event; cancelling the awaiting `Task` cancels
    /// the run, which stops after its step in flight.
    /// Input: none. Output: the next event, or nil once the run ended.
    public func next() async throws -> Event? {
        try await withTaskCancellationHandler {
            try await nextIgnoringCancel()
        } onCancel: {
            self.cancel()
        }
    }

    /// Waits for the run to end; cancelling the awaiting `Task` cancels
    /// the run, which stops after its step in flight.
    /// Input: none. Output: the `RunResult`.
    public func result() async throws -> RunResult {
        try await withTaskCancellationHandler {
            try await resultIgnoringCancel()
        } onCancel: {
            self.cancel()
        }
    }
}
