import Foundation

/// Retries a resume while another worker still holds the run's lease, the refusal a relaunch right
/// after a kill gets until the 30 s lease ends. Any other error, and the last one at the deadline, is thrown.
enum LeaseRetry {
    static let deadlineSeconds: TimeInterval = 45
    static let intervalNanoseconds: UInt64 = 1_000_000_000
    static let configCode: UInt32 = 1

    /// True for the Config refusal that names a lease held elsewhere.
    /// Input: the failure code and detail. Output: whether a retry can succeed.
    static func isHeld(code: UInt32, detail: String) -> Bool {
        code == configCode && detail.contains("held by another worker")
    }

    /// The status line for a refusal, with the seconds it says are left when it names them.
    /// Input: the refusal detail. Output: the text for the progress label.
    static func status(for detail: String) -> String {
        guard let range = detail.range(of: #"about \d+ s"#, options: .regularExpression) else {
            return "Waiting for the previous run to release"
        }
        return "Waiting for the previous run to release (\(detail[range]))"
    }

    /// Runs `attempt` until it succeeds, fails with a non-lease error, the deadline passes, or the task is cancelled.
    /// Input: the attempt, the lease test, a status callback and injectable clock and sleep. Output: the attempt's value.
    @MainActor
    static func run<T>(
        deadline: TimeInterval = deadlineSeconds,
        interval: UInt64 = intervalNanoseconds,
        now: () -> Date = Date.init,
        sleep: (UInt64) async throws -> Void = { try await Task.sleep(nanoseconds: $0) },
        isHeld: (Error) -> String?,
        onWait: (String) -> Void,
        attempt: () async throws -> T
    ) async throws -> T {
        let end = now().addingTimeInterval(deadline)
        while true {
            do {
                return try await attempt()
            } catch {
                guard let detail = isHeld(error), now() < end else { throw error }
                onWait(status(for: detail))
                try await sleep(interval)
            }
        }
    }
}
