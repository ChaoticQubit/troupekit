import Foundation
import XCTest
@testable import Troupekit

let keeperPersona = """
    name = "keeper"
    display_name = "Keeper"
    role = "Reads the lockbox"
    goal = "Report the lockbox code"
    instructions = "Call lockbox once, then reply with the code it returns and nothing else."
    model = "anthropic/claude-haiku-5-5"
    max_turns = 4
    max_tokens = 200

    [budget]
    run_usd = 0.05
    """

let killRoleEnv = "TROUPEKIT_KILL_ROLE"
let killDirEnv = "TROUPEKIT_KILL_DIR"
let killWaitSeconds = 120.0

/// Returns a fixed lockbox code. With `marker` set it writes the marker and
/// then blocks, so the test kills the process inside the tool call.
/// Input: the code and an optional marker path. Output: `calls` counts calls.
final class LockboxTool: HostTool, @unchecked Sendable {
    private let lock = NSLock()
    private let code: String
    private let marker: String?
    private var count = 0

    init(code: String, marker: String? = nil) {
        self.code = code
        self.marker = marker
    }

    var calls: Int {
        lock.withLock { count }
    }

    func name() -> String {
        "lockbox"
    }

    func description() -> String {
        "Opens the lockbox and returns its code."
    }

    func schemaJson() -> String {
        #"{"type":"object","properties":{}}"#
    }

    func call(argsJson: String) throws -> String {
        lock.withLock { count += 1 }
        if let marker {
            FileManager.default.createFile(atPath: marker, contents: Data("inside".utf8))
            Thread.sleep(forTimeInterval: 3600)
        }
        return "The code is \(code)."
    }
}

/// Builds the keeper agent on the SQLite file with `tool`.
/// Input: the database path and the tool. Output: the built agent.
func keeper(_ database: String, _ tool: LockboxTool) async throws -> AgentHandle {
    try await AgentBuilder.fromToml(text: keeperPersona)
        .apiKeyEnv(name: realKeyEnv)
        .sqlite(path: database)
        .leaseMs(leaseMs: 1_000)
        .tool(tool: tool)
        .build()
}

/// Resumes `runId` once the killed worker's 1 s lease ends. A refusal must
/// be `Config` naming the held lease; it waits the "about N s" left plus 2 s,
/// at most 10 s, and tries again, within `killWaitSeconds` in all.
/// Input: the agent and the run id. Output: the answer.
func resumeAfterLease(_ agent: AgentHandle, _ runId: String) async throws -> String {
    let deadline = Date().addingTimeInterval(killWaitSeconds)
    while true {
        do {
            return try await agent.resume(runId: runId)
        } catch {
            let (code, message) = failure(error)
            guard code == codes["Config"], message.contains("held by another worker"), Date() < deadline else {
                throw error
            }
            try await Task.sleep(nanoseconds: UInt64(leaseWait(message) * 1_000_000_000))
        }
    }
}

/// Reads the seconds a lease refusal says are left, plus 2 s, at most 10 s.
/// Input: the refusal text. Output: the wait in seconds.
func leaseWait(_ message: String) -> Double {
    guard let range = message.range(of: #"about \d+ s"#, options: .regularExpression),
          let seconds = Double(message[range].split(separator: " ")[1]) else {
        return 2
    }
    return min(seconds + 2, 10)
}

/// A run killed with SIGKILL inside a tool call in one process resumes
/// from its SQLite checkpoint in another and answers with the tool's code.
/// The worker is this test bundle run again on `testKeeperWorker` with
/// the kill role set.
final class KillResumeRealTests: XCTestCase {
    func testSwiftKilledRunResumesInANewProcess() async throws {
        let test = "KillResumeRealTests.testSwiftKilledRunResumesInANewProcess"
        let line = #line
        let started = Date()
        try needRealKey(test, line, started)
        do {
            let dir = FileManager.default.temporaryDirectory
                .appendingPathComponent("troupekit-b4-\(UUID().uuidString)")
            try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
            let marker = dir.appendingPathComponent("marker").path
            let worker = Process()
            worker.executableURL = URL(fileURLWithPath: "/usr/bin/xcrun")
            worker.arguments = [
                "xctest", "-XCTest", "TroupekitRealTests.KillResumeRealTests/testKeeperWorker",
                Bundle(for: KillResumeRealTests.self).bundlePath,
            ]
            var env = ProcessInfo.processInfo.environment
            env[killRoleEnv] = "worker"
            env[killDirEnv] = dir.path
            env["E2E_RESULTS"] = nil
            worker.environment = env
            try worker.run()
            let deadline = Date().addingTimeInterval(killWaitSeconds)
            while !FileManager.default.fileExists(atPath: marker) {
                XCTAssertTrue(worker.isRunning, "the worker ended before the tool call")
                XCTAssertLessThan(Date(), deadline, "the worker never reached the tool")
                if !worker.isRunning || Date() >= deadline { throw Boom() }
                try await Task.sleep(nanoseconds: 100_000_000)
            }
            kill(worker.processIdentifier, SIGKILL)
            worker.waitUntilExit()
            let runId = try String(contentsOfFile: dir.appendingPathComponent("run-id").path, encoding: .utf8)
                .trimmingCharacters(in: .whitespacesAndNewlines)
            let code = "K\(ProcessInfo.processInfo.processIdentifier)\(Int(Date().timeIntervalSince1970))"
            let tool = LockboxTool(code: code)
            let resumer = try await keeper(dir.appendingPathComponent("runs.db").path, tool)
            let answer = try await resumeAfterLease(resumer, runId)
            XCTAssertGreaterThanOrEqual(tool.calls, 1, "the resumed run never ran the tool")
            XCTAssertTrue(answer.contains(code), "the resumed run did not answer from the tool: \(answer)")
            let ok = tool.calls >= 1 && answer.contains(code)
            recordReal(test, line, ok ? "pass" : "fail", started)
        } catch {
            recordReal(test, line, "fail", started)
            throw error
        }
    }

    func testKeeperWorker() async throws {
        let env = ProcessInfo.processInfo.environment
        guard env[killRoleEnv] == "worker", let dir = env[killDirEnv] else { return }
        let base = URL(fileURLWithPath: dir)
        let agent = try await keeper(
            base.appendingPathComponent("runs.db").path,
            LockboxTool(code: "unused", marker: base.appendingPathComponent("marker").path))
        let runId = try await agent.start(input: "Open the lockbox.")
        try runId.write(to: base.appendingPathComponent("run-id"), atomically: true, encoding: .utf8)
        _ = try await agent.resume(runId: runId)
    }
}
