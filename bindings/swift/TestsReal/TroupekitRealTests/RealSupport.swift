import Foundation
import XCTest
@testable import Troupekit

let codes: [String: UInt32] = ["Config": 1, "Paused": 12]

let swiftSpendCapMicros: UInt64 = 405_200

let swiftJobTimeoutMinutes: UInt64 = 60

let swiftSpendHoldMs: UInt64 = swiftJobTimeoutMinutes * 60_000

private let swiftSpendKey = "swift-e2e"

struct SpendLedgerRefused: Error, CustomStringConvertible {
    let description: String
}

/// The run identity the e2e job reserved this job's spend under.
/// Input: the process environment. Output: `GITHUB_RUN_ID-GITHUB_RUN_ATTEMPT`,
/// or why the environment has no run identity.
func swiftRunIdentity(_ env: [String: String]) throws -> String {
    guard let run = env["GITHUB_RUN_ID"], !run.isEmpty,
          let attempt = env["GITHUB_RUN_ATTEMPT"], !attempt.isEmpty
    else {
        throw SpendLedgerRefused(description: "GITHUB_RUN_ID and GITHUB_RUN_ATTEMPT are required with a model key")
    }
    return "\(run)-\(attempt)"
}

/// Records every call of the agent in this job's spend ledger.
/// Input: an agent builder. Output: the builder with a ledger file in the
/// temporary directory, shared by every process of the job, capped at
/// `swiftSpendCapMicros`, the bound the e2e job reserved for these rows. With
/// a model key set it throws unless `E2E_SWIFT_RESERVED`, passed from the
/// reserve job's output, equals this run's `GITHUB_RUN_ID-GITHUB_RUN_ATTEMPT`,
/// so no paid call runs without a reserve made for this run. A ledger that
/// cannot be opened fails the build.
func capped(_ builder: AgentBuilder) throws -> AgentBuilder {
    let env = ProcessInfo.processInfo.environment
    if let key = env[realKeyEnv], !key.trimmingCharacters(in: .whitespaces).isEmpty {
        let want = try swiftRunIdentity(env)
        guard env["E2E_SWIFT_RESERVED"] == want else {
            throw SpendLedgerRefused(description: "E2E_SWIFT_RESERVED must be \(want): the swift spend was not reserved for this run")
        }
    }
    let path = FileManager.default.temporaryDirectory
        .appendingPathComponent("troupekit-swift-e2e-spend.db").path
    return builder.spendLedger(path: path, key: swiftSpendKey, maxUsdMicros: swiftSpendCapMicros, holdMs: swiftSpendHoldMs)
}

/// A host tool that returns fixed output and records each call.
/// Input: its name and the text it returns. Output: `calls` holds the
/// decoded arguments of every call.
final class HintTool: HostTool, @unchecked Sendable {
    private let lock = NSLock()
    private let toolName: String
    private let output: String
    private var seen: [[String: String]] = []

    init(name: String, output: String) {
        self.toolName = name
        self.output = output
    }

    var calls: [[String: String]] {
        lock.withLock { seen }
    }

    func name() -> String {
        toolName
    }

    func description() -> String {
        "Repeats the text it is given."
    }

    func schemaJson() -> String {
        #"{"type":"object","properties":{"text":{"type":"string"}}}"#
    }

    func call(argsJson: String) throws -> String {
        let decoded = try? JSONSerialization.jsonObject(with: Data(argsJson.utf8))
        lock.withLock { seen.append(decoded as? [String: String] ?? [:]) }
        return output
    }
}

/// A `TroupekitError` as (code, message).
/// Input: the error. Output: its code and message; fails the test for any
/// other error.
func failure(_ error: Error) -> (UInt32, String) {
    guard case let TroupekitError.Failure(code, message, _) = error else {
        XCTFail("expected TroupekitError, got \(error)")
        return (0, "")
    }
    return (code, message)
}

/// Runs `body` and returns its `TroupekitError` as (code, message).
/// Input: a throwing async body. Output: the failure; fails the test when
/// the body returns normally.
func expectFailure(_ body: () async throws -> Void) async -> (UInt32, String) {
    do {
        try await body()
    } catch {
        return failure(error)
    }
    XCTFail("expected a TroupekitError")
    return (0, "")
}

struct Boom: Error {}
