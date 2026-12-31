#if DEBUG
import Foundation
import Troupekit

/// Debug-only stand-in for a real model, used by the UI tests through `TROUPEKIT_SCRIPTED=1`.
/// Turn one asks for `search_knowledge`; once a tool result is in the request it holds for
/// `holdSeconds`, then streams a fixed answer in deltas `deltaGapSeconds` apart. It keeps no per-run
/// state, so a resumed run gets the same reply. Input: the host request. Output: a tool call or the streamed answer.
final class ScriptedModel: HostModel, @unchecked Sendable {
    let holdSeconds: TimeInterval
    let deltaGapSeconds: TimeInterval
    static let answerDeltas = [
        "Open Settings, ",
        "tap Account, ",
        "then Reset password. ",
        "We email you a link that works for one hour. ",
        "Source: account-password-reset.md",
    ]
    static let toolCall = #"[{"name":"search_knowledge","arguments":{"query":"reset password","limit":3}}]"#

    /// Creates the model. Input: the hold before the answer and the pause between deltas, in seconds,
    /// both bounded by `LaunchSettings`. Output: the model.
    init(holdSeconds: TimeInterval, deltaGapSeconds: TimeInterval) {
        assert(holdSeconds >= 0 && deltaGapSeconds >= 0)
        self.holdSeconds = holdSeconds
        self.deltaGapSeconds = deltaGapSeconds
    }

    func id() -> String {
        "scripted/support"
    }

    func capabilities() -> HostModelCaps {
        HostModelCaps(tools: true, jsonSchema: false, streaming: true, contextTokens: 8192)
    }

    func generate(request: HostRequest, sink: TokenSink) throws -> HostReply {
        let hasToolResult = request.messages.contains { $0.toolCallId != nil }
        guard hasToolResult else {
            return HostReply(text: "", inputTokens: 0, outputTokens: 0, toolCallsJson: Self.toolCall)
        }
        Thread.sleep(forTimeInterval: holdSeconds)
        for delta in Self.answerDeltas {
            sink.delta(text: delta)
            Thread.sleep(forTimeInterval: deltaGapSeconds)
        }
        let answer = Self.answerDeltas.joined()
        assert(answer.hasPrefix("Open Settings") && answer.contains("account-password-reset.md"))
        return HostReply(text: answer, inputTokens: 0, outputTokens: 0)
    }
}

/// Debug-only embedder that hashes lowercase words into a fixed-size unit vector.
/// Deterministic and offline, so scripted runs need no model files and no network.
/// Input: texts. Output: one `dims`-long vector per text.
final class HashEmbedder: HostEmbedder, @unchecked Sendable {
    static let size = 64

    func dims() -> UInt32 {
        UInt32(Self.size)
    }

    func embed(texts: [String]) throws -> [[Float]] {
        texts.map(Self.vector)
    }

    static func vector(_ text: String) -> [Float] {
        var vector = [Float](repeating: 0, count: size)
        let words = text.lowercased().split { !$0.isLetter && !$0.isNumber }
        for word in words {
            var hash: UInt32 = 2_166_136_261
            for byte in word.utf8 {
                hash = (hash ^ UInt32(byte)) &* 16_777_619
            }
            vector[Int(hash % UInt32(size))] += 1
        }
        let norm = vector.reduce(0) { $0 + $1 * $1 }.squareRoot()
        guard norm > 0 else {
            vector[0] = 1
            return vector
        }
        let unit = vector.map { $0 / norm }
        assert(unit.count == size)
        return unit
    }
}
#endif
