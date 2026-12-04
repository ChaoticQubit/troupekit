import Foundation
import XCTest
@testable import Troupekit

/// A host model with native tools whose first call waits on `release`,
/// then calls `echo`; every later call answers `answer`. Each call reports
/// 3 input and 1 output token. Input: the later answer. Output: `calls`.
final class GatedEchoModel: HostModel, @unchecked Sendable {
    private let lock = NSLock()
    private var count = 0
    private let answer: String
    let release = DispatchSemaphore(value: 0)

    init(_ answer: String) {
        self.answer = answer
    }

    var calls: Int {
        lock.withLock { count }
    }

    func id() -> String {
        "gated"
    }

    func capabilities() -> HostModelCaps {
        HostModelCaps(tools: true, jsonSchema: false, streaming: true, contextTokens: 4096)
    }

    func generate(request: HostRequest, sink: TokenSink) throws -> HostReply {
        let first = lock.withLock { () -> Bool in
            count += 1
            return count == 1
        }
        guard first else {
            return HostReply(text: answer, inputTokens: 3, outputTokens: 1)
        }
        _ = release.wait(timeout: .now() + .seconds(10))
        let call = #"[{"id":"c1","name":"echo","arguments":{"text":"hi"}}]"#
        return HostReply(text: "", inputTokens: 3, outputTokens: 1, toolCallsJson: call)
    }
}

/// Builds an agent on a gated model with the echo tool.
/// Input: the agent name, the model and an optional SQLite path.
/// Output: the unbuilt `AgentBuilder`.
func gatedAgent(_ name: String, _ model: HostModel, _ database: String? = nil) -> AgentBuilder {
    var builder = AgentBuilder(name: name).instructions(text: "Use the echo tool, then answer.")
        .hostModel(model: model).tool(tool: RecordingTool()).maxTurns(turns: 4)
    if let database {
        builder = builder.sqlite(path: database)
    }
    return builder
}

/// Waits until the gated model's first call is waiting on its gate.
/// Input: the model. Output: none; fails the test after 5 seconds.
func waitForFirstCall(_ model: GatedEchoModel) async throws {
    for _ in 0..<500 where model.calls == 0 {
        try await Task.sleep(nanoseconds: 10_000_000)
    }
    XCTAssertEqual(model.calls, 1, "the first model call waits on its gate")
}

/// Asserts a finished task ended with `TroupekitError` `Cancelled`.
/// Input: the task's result. Output: none; fails the test on a value or
/// on another error.
func assertCancelled<T>(_ result: Result<T, Error>) {
    switch result {
    case .success(let value):
        XCTFail("expected Cancelled, the run went on and returned \(value)")
    case .failure(let error):
        XCTAssertEqual(failure(error).0, codes["Cancelled"])
    }
}

/// Reads the token usage of a run's latest checkpoint.
/// Input: its kept checkpoints. Output: (input tokens, output tokens).
func usage(_ history: [Checkpoint]) throws -> (Int, Int) {
    let last = try XCTUnwrap(history.last)
    let state = try JSONSerialization.jsonObject(with: Data(last.stateJson.utf8))
    let usage = try XCTUnwrap((state as? [String: Any])?["usage"] as? [String: Any])
    return (usage["input_tokens"] as? Int ?? -1, usage["output_tokens"] as? Int ?? -1)
}

/// A cancelled Swift `Task` stops its run after the model call in flight,
/// which is billed once and never sent again (LAND-M1, issue #236).
final class CancelTests: XCTestCase {
    func test_cancelled_run_task_makes_no_further_model_call() async throws {
        let model = GatedEchoModel("back")
        let agent = try await gatedAgent("helper", model).build()
        let task = Task { try await agent.run(input: "hi") }
        try await waitForFirstCall(model)
        task.cancel()
        assertCancelled(await task.result)
        model.release.signal()
        try await Task.sleep(nanoseconds: 500_000_000)
        XCTAssertEqual(model.calls, 1, "the run stopped after its call in flight")
    }

    func test_cancelled_continue_from_task_makes_no_further_model_call() async throws {
        let database = try scratch().appendingPathComponent("runs.db").path
        let model = GatedEchoModel("back")
        let agent = try await gatedAgent("helper", model, database).build()
        let runId = try await agent.start(input: "hi")
        let task = Task { try await agent.continueFrom(runId: runId, messageIndex: 1, input: "") }
        try await waitForFirstCall(model)
        task.cancel()
        assertCancelled(await task.result)
        model.release.signal()
        try await Task.sleep(nanoseconds: 500_000_000)
        XCTAssertEqual(model.calls, 1, "the new run stopped after its call in flight")
    }

    func test_cancelled_resume_task_bills_the_call_in_flight_once() async throws {
        let database = try scratch().appendingPathComponent("runs.db").path
        let model = GatedEchoModel("back")
        let agent = try await gatedAgent("helper", model, database).build()
        let runId = try await agent.start(input: "hi")
        let task = Task { try await agent.resume(runId: runId) }
        try await waitForFirstCall(model)
        task.cancel()
        assertCancelled(await task.result)
        model.release.signal()
        try await Task.sleep(nanoseconds: 500_000_000)
        XCTAssertEqual(model.calls, 1, "the run stopped after its call in flight")
        let answer = try await agent.resume(runId: runId)
        XCTAssertEqual(answer, "back")
        XCTAssertEqual(model.calls, 2, "the call in flight is never sent again")
        let (input, output) = try usage(try await agent.history(runId: runId))
        XCTAssertEqual(input, 6, "each model call billed once")
        XCTAssertEqual(output, 2, "each model call billed once")
    }

    func test_cancelled_answer_task_stops_before_the_next_node() async throws {
        let database = try scratch().appendingPathComponent("graph.db").path
        let writer = ScriptedModel(["draft"])
        let editor = GatedEchoModel("edited")
        let closer = ScriptedModel(["final"])
        let graph = try await GraphBuilder(name: "gate")
            .agent(id: "writer", agent: named("writer", writer))
            .approval(id: "ok", prompt: "Ship it?")
            .agent(id: "editor", agent: gatedAgent("editor", editor))
            .agent(id: "closer", agent: named("closer", closer))
            .edge(from: "writer", to: "ok")
            .edge(from: "ok", to: "editor")
            .edge(from: "editor", to: "closer")
            .sqlite(path: database)
            .build()
        let runId = try await pausedRun(graph)
        let task = Task { try await graph.answer(runId: runId, node: "ok", valueJson: "true") }
        try await waitForFirstCall(editor)
        task.cancel()
        assertCancelled(await task.result)
        editor.release.signal()
        let output = try await graph.resume(runId: runId)
        XCTAssertTrue(output.contains("final"), output)
        XCTAssertEqual(editor.calls, 2, "the editor's call in flight is never sent again")
        XCTAssertEqual(closer.requests.count, 1, "the closer runs once, after the resume")
        let (input, outputTokens) = try usage(try await graph.history(runId: runId))
        XCTAssertEqual(input, 12, "each of the four model calls billed once")
        XCTAssertEqual(outputTokens, 4, "each of the four model calls billed once")
    }

    func test_cancelled_stream_task_stops_the_run() async throws {
        let database = try scratch().appendingPathComponent("runs.db").path
        let model = GatedEchoModel("back")
        let agent = try await gatedAgent("helper", model, database).build()
        let stream = try await agent.stream(input: "hi")
        let runId = stream.runId()
        let task = Task { for try await _ in stream.events {} }
        try await waitForFirstCall(model)
        task.cancel()
        model.release.signal()
        _ = await task.result
        let (code, _) = await expectFailure { _ = try await stream.result() }
        XCTAssertEqual(code, codes["Cancelled"], "the stream's run ended cancelled")
        XCTAssertEqual(model.calls, 1, "the run stopped after its call in flight")
        let answer = try await agent.resume(runId: runId)
        XCTAssertEqual(answer, "back")
        XCTAssertEqual(model.calls, 2, "the call in flight is never sent again")
        let (input, output) = try usage(try await agent.history(runId: runId))
        XCTAssertEqual(input, 6, "each model call billed once")
        XCTAssertEqual(output, 2, "each model call billed once")
    }

    func test_protocol_typed_handles_keep_the_wrapper_names() async throws {
        let agent: AgentHandleProtocol = try await named("helper", ScriptedModel(["hello"])).build()
        let answer = try await agent.run(input: "hi")
        XCTAssertEqual(answer, "hello")
        let stream: RunStreamProtocol = try await agent.stream(input: "hi")
        while try await stream.next() != nil {}
        let result = try await stream.result()
        XCTAssertEqual(result.text, "hello")
        let graph: GraphHandleProtocol = try await parallelGraph().build()
        let output = try await graph.run(input: "go")
        XCTAssertTrue(output.contains("DRAFT:n5"), output)
    }
}
