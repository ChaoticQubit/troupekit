import Foundation
import XCTest
@testable import Troupekit

let codes: [String: UInt32] = ["Config": 1, "Paused": 12]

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
