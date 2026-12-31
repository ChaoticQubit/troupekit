import Foundation
import XCTest
@testable import Troupekit

let realKeyEnv = "ANTHROPIC_API_KEY"
let realSource = "bindings/swift/TestsReal/TroupekitRealTests/RealModelTests.swift"
let huntTurns = 30

let greeterPersona = """
    name = "greeter"
    display_name = "Greeter"
    role = "Greets the user"
    goal = "Answer with one short greeting"
    instructions = "Greet the user by name in one short sentence."
    model = "anthropic/claude-haiku-5-5"
    max_turns = 2
    max_tokens = 200

    [budget]
    run_usd = 0.05
    """

let hunterPersona = """
    name = "hunter"
    display_name = "Hunter"
    role = "Follows hints"
    goal = "Keep calling the hint tool"
    instructions = "Call next_hint. Whenever it says not done, call it again. Never stop on your own."
    model = "anthropic/claude-haiku-5-5"
    max_turns = 30
    max_tokens = 2000

    [budget]
    run_usd = 0.0013
    """

/// Appends one result line when `E2E_RESULTS` names a file.
/// Input: the test name, its source line, the status and the start time.
/// Output: none.
func recordReal(_ test: String, _ line: Int, _ status: String, _ started: Date) {
    guard let path = ProcessInfo.processInfo.environment["E2E_RESULTS"] else { return }
    let ms = Int(Date().timeIntervalSince(started) * 1000)
    let row =
        "{\"feature\":\"bindings.swift\",\"test\":\"\(test)\",\"source\":\"\(realSource):\(line)\","
        + "\"mode\":\"online\",\"status\":\"\(status)\",\"duration_ms\":\(ms),\"cost_usd_micros\":null}\n"
    guard let handle = FileHandle(forWritingAtPath: path) else {
        FileManager.default.createFile(atPath: path, contents: Data(row.utf8))
        return
    }
    handle.seekToEndOfFile()
    handle.write(Data(row.utf8))
    handle.closeFile()
}

/// Skips without the key, or fails when `E2E_REQUIRE` lists anthropic.
/// Input: the test name, line and start time. Output: none; throws the
/// skip.
func needRealKey(_ test: String, _ line: Int, _ started: Date) throws {
    let env = ProcessInfo.processInfo.environment
    if let key = env[realKeyEnv], !key.trimmingCharacters(in: .whitespaces).isEmpty {
        return
    }
    if (env["E2E_REQUIRE"] ?? "").split(separator: ",").contains("anthropic") {
        recordReal(test, line, "fail", started)
        XCTFail("\(realKeyEnv) is required in this run and is not set")
        return
    }
    recordReal(test, line, "skip", started)
    throw XCTSkip("SKIP anthropic: \(realKeyEnv) is not set")
}

/// The Swift binding against the real Anthropic model: a TOML agent
/// answers by name, and the persona's run_usd stops a real tool loop
/// after it has spent. Skips without the key.
final class RealModelTests: XCTestCase {
    func testSwiftAgentAnswersFromTheRealModel() async throws {
        let test = "RealModelTests.testSwiftAgentAnswersFromTheRealModel"
        let line = #line
        let started = Date()
        try needRealKey(test, line, started)
        do {
            let agent = try await capped(AgentBuilder.fromToml(text: greeterPersona)
                .apiKeyEnv(name: realKeyEnv)).build()
            let answer = try await agent.run(input: "Hi, I am Ada.")
            XCTAssertTrue(answer.contains("Ada"), answer)
        } catch {
            recordReal(test, line, "fail", started)
            throw error
        }
        recordReal(test, line, "pass", started)
    }

    func testSwiftRunBudgetPausesAfterRealSpend() async throws {
        let test = "RealModelTests.testSwiftRunBudgetPausesAfterRealSpend"
        let line = #line
        let started = Date()
        try needRealKey(test, line, started)
        let tool = HintTool(name: "next_hint", output: "Not done yet, call next_hint again.")
        let agent = try await capped(AgentBuilder.fromToml(text: hunterPersona)
            .apiKeyEnv(name: realKeyEnv)).tool(tool: tool).build()
        let (code, message) = await expectFailure {
            _ = try await agent.run(input: "Start the hunt.")
        }
        let ok = code == codes["Paused"] && !tool.calls.isEmpty && tool.calls.count < huntTurns
        XCTAssertEqual(code, codes["Paused"], message)
        XCTAssertFalse(tool.calls.isEmpty, "paused before any real call")
        XCTAssertLessThan(tool.calls.count, huntTurns, "the turn limit ended the loop")
        recordReal(test, line, ok ? "pass" : "fail", started)
    }
}
