import BackgroundTasks
import Foundation
import Troupekit
import TroupekitApple
#if canImport(FoundationModels)
import FoundationModels
#endif

/// Launch options read once from the process: scripted mode, state reset, the test budget,
/// the scripted model's hold before it answers (`-scriptedHoldSeconds`, 0 to 120, default 4),
/// and its pause between answer deltas (`-scriptedDeltaGapSeconds`, 0 to 10, default 0.8).
/// `resumeForBudgetMs` set means a send uses `start` plus one `resumeFor` window instead of `stream`.
/// Input: the process info. Output: the parsed options.
struct LaunchSettings {
    static let defaultHoldSeconds: TimeInterval = 4
    static let maxHoldSeconds: TimeInterval = 120
    static let defaultDeltaGapSeconds: TimeInterval = 0.8
    static let maxDeltaGapSeconds: TimeInterval = 10

    let scripted: Bool
    let resetState: Bool
    let resumeForBudgetMs: UInt64?
    let scriptedHoldSeconds: TimeInterval
    let scriptedDeltaGapSeconds: TimeInterval

    init(process: ProcessInfo = .processInfo) {
        let arguments = process.arguments
        #if DEBUG
        scripted = process.environment["TROUPEKIT_SCRIPTED"] == "1"
        #else
        scripted = false
        #endif
        resetState = arguments.contains("-resetState")
        if let flag = arguments.firstIndex(of: "-resumeForBudgetMs"), flag + 1 < arguments.count {
            resumeForBudgetMs = UInt64(arguments[flag + 1])
        } else {
            resumeForBudgetMs = nil
        }
        if let flag = arguments.firstIndex(of: "-scriptedHoldSeconds"), flag + 1 < arguments.count,
           let hold = TimeInterval(arguments[flag + 1]), (0...Self.maxHoldSeconds).contains(hold) {
            scriptedHoldSeconds = hold
        } else {
            scriptedHoldSeconds = Self.defaultHoldSeconds
        }
        if let flag = arguments.firstIndex(of: "-scriptedDeltaGapSeconds"), flag + 1 < arguments.count,
           let gap = TimeInterval(arguments[flag + 1]), (0...Self.maxDeltaGapSeconds).contains(gap) {
            scriptedDeltaGapSeconds = gap
        } else {
            scriptedDeltaGapSeconds = Self.defaultDeltaGapSeconds
        }
    }
}

/// A failure of the demo itself, before troupekit runs, shown to the user as its message.
/// Input: the message. Output: an error whose description is that message.
struct DemoError: LocalizedError {
    let message: String

    var errorDescription: String? { message }
}

/// Builds the support agent from the bundled persona and articles.
/// The model is the scripted one in debug test runs, Apple's on-device model when it is ready,
/// else the persona's cloud model with the Keychain key. Each embedder gets its own index.
/// Input: launch options and the key store. Output: the built agent handle.
enum SupportAgent {
    static let user = "demo-user"
    static let session = "demo-session"

    static func build(settings: LaunchSettings, keychain: KeychainStore) async throws -> AgentHandle {
        let bundle = Bundle.main
        guard let personaURL = bundle.url(forResource: "support", withExtension: "toml"),
              let docsURL = bundle.url(forResource: "docs", withExtension: nil)
        else { throw DemoError(message: "The support persona or its articles are missing from the app.") }
        let persona = try String(contentsOf: personaURL, encoding: .utf8)
        let database = try databasePath()
        var builder = AgentBuilder.fromToml(text: persona)
            .sqlite(path: database)
            .memory(config: MemoryConfig(user: user, session: session, sqlite: database, preamble: true))
        var embedder: HostEmbedder?
        var index: String
        if settings.scripted {
            #if DEBUG
            builder = builder.hostModel(model: ScriptedModel(holdSeconds: settings.scriptedHoldSeconds, deltaGapSeconds: settings.scriptedDeltaGapSeconds))
            embedder = HashEmbedder()
            #endif
            index = "docs_scripted"
        } else {
            if onDeviceModelReady() {
                builder = builder.hostModel(model: AppleFoundationModel())
            } else if let key = keychain.load() {
                builder = builder.apiKey(key: key).hostTransport(transport: URLSessionTransport())
            } else {
                throw DemoError(message: "No model available: tap Key and paste a cloud API key, or use a device with Apple Intelligence on.")
            }
            embedder = AppleEmbedder()
            index = embedder == nil ? "docs_cloud" : "docs_apple"
        }
        let knowledge = KnowledgeConfig(dir: docsURL.path, index: index, store: database, allowFailed: false)
        return try await builder.knowledge(config: knowledge, embedder: embedder).build()
    }

    static func onDeviceModelReady() -> Bool {
        #if canImport(FoundationModels)
        if #available(iOS 26, *) {
            return SystemLanguageModel.default.isAvailable
        }
        #endif
        return false
    }

    static func databasePath() throws -> String {
        let folder = try FileManager.default.url(for: .applicationSupportDirectory, in: .userDomainMask, appropriateFor: nil, create: true)
        return folder.appendingPathComponent("troupekit.db").path
    }
}

/// Drives the agent for the chat screen: send with streaming, resume after a relaunch,
/// and resume inside a background processing window. One run call is in flight at a time.
/// Input: the chat model, the key store and launch options. Output: state changes on the chat model.
@MainActor
final class AgentController {
    static let backgroundTaskId = "dev.troupekit.demo.resume"
    static let backgroundBudgetMs: UInt64 = 25_000

    let model: ChatModel
    let keychain: KeychainStore
    let settings: LaunchSettings
    private var agent: AgentHandle?
    private var busy = false
    private var keyStale = false

    init(model: ChatModel, keychain: KeychainStore, settings: LaunchSettings) {
        self.model = model
        self.keychain = keychain
        self.settings = settings
    }

    /// Applies the reset option, then resumes a run left by an earlier launch.
    /// Input: none. Output: none; the answer or failure lands on the chat model.
    func launch() async {
        if settings.resetState {
            model.reset()
        }
        guard !busy, let runId = model.pendingRunId else { return }
        busy = true
        defer { finishCall() }
        model.beginResume()
        do {
            let agent = try await handle()
            let answer = try await LeaseRetry.run(
                isHeld: Self.leaseDetail,
                onWait: { [model] status in model.waiting(status) },
                attempt: { try await agent.resume(runId: runId) }
            )
            model.finish(answer: answer)
        } catch is CancellationError {
            return
        } catch {
            report(error)
        }
    }

    /// Asks the agent one question: streams the answer, or with a test budget runs one window.
    /// Input: the question. Output: none; ignored while another run call is in flight.
    func send(_ question: String) {
        guard !busy else { return }
        busy = true
        Task {
            defer { finishCall() }
            do {
                let agent = try await handle()
                if let budget = settings.resumeForBudgetMs {
                    let runId = try await agent.start(input: question)
                    model.begin(question: question, runId: runId)
                    let progress = try await agent.resumeFor(runId: runId, budgetMs: budget)
                    apply(progress)
                } else {
                    try await stream(question, on: agent)
                }
            } catch {
                report(error)
            }
        }
    }

    /// Drops the built agent so the next call picks up a changed key.
    /// Input: none. Output: none; while a run call is in flight the agent is marked stale and dropped when it ends.
    func keyChanged() {
        if busy {
            keyStale = true
        } else {
            agent = nil
        }
    }

    /// Resumes the stored run for up to `backgroundBudgetMs` inside a background window.
    /// Input: the processing task. Output: none; the task is always completed, and rescheduled while pending.
    func runBackgroundWindow(_ task: BGProcessingTask) {
        guard !busy, let runId = model.pendingRunId else {
            task.setTaskCompleted(success: true)
            return
        }
        busy = true
        let work = Task {
            defer { finishCall() }
            do {
                let progress = try await handle().resumeFor(runId: runId, budgetMs: Self.backgroundBudgetMs)
                apply(progress)
                task.setTaskCompleted(success: true)
            } catch {
                report(error)
                task.setTaskCompleted(success: false)
            }
            scheduleBackgroundWindow()
        }
        task.expirationHandler = { work.cancel() }
    }

    /// Asks iOS for a background window while a run is unfinished.
    /// Input: none. Output: none; a refused request (the simulator refuses all) leaves the run for the next launch.
    func scheduleBackgroundWindow() {
        guard model.pendingRunId != nil else { return }
        let request = BGProcessingTaskRequest(identifier: Self.backgroundTaskId)
        request.requiresNetworkConnectivity = !settings.scripted && !SupportAgent.onDeviceModelReady()
        do {
            try BGTaskScheduler.shared.submit(request)
        } catch {
            return
        }
    }

    private func stream(_ question: String, on agent: AgentHandle) async throws {
        let stream = try await agent.stream(input: question)
        model.begin(question: question, runId: stream.runId())
        while let event = try await stream.next() {
            switch event.kind {
            case let .textDelta(text):
                model.apply(delta: text)
            case .stepFinished:
                model.stepFinished()
            default:
                break
            }
        }
        let result = try await stream.result()
        model.finish(answer: result.text)
    }

    private func handle() async throws -> AgentHandle {
        if let agent {
            return agent
        }
        let built = try await SupportAgent.build(settings: settings, keychain: keychain)
        agent = built
        if settings.scripted {
            model.agentBuilt()
        }
        return built
    }

    private func finishCall() {
        if keyStale {
            agent = nil
            keyStale = false
        }
        busy = false
    }

    private func apply(_ progress: Troupekit.Progress) {
        switch progress {
        case let .done(text):
            model.finish(answer: text)
        case .pending:
            model.pending()
        }
    }

    private nonisolated static func leaseDetail(_ error: Error) -> String? {
        guard let failure = error as? TroupekitError, case let .Failure(code, detail, _) = failure,
              LeaseRetry.isHeld(code: code, detail: detail) else { return nil }
        return detail
    }

    private func report(_ error: Error) {
        if let failure = error as? TroupekitError, case let .Failure(_, detail, runId) = failure {
            model.fail(message: detail, resumable: runId != nil || Self.leaseDetail(error) != nil)
        } else {
            model.fail(message: error.localizedDescription, resumable: model.pendingRunId != nil)
        }
    }
}
