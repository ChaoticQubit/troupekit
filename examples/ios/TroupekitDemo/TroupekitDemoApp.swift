import BackgroundTasks
import SwiftUI

/// Entry point of the iOS demo: one chat screen, the key sheet, and the background resume task.
/// The background task is registered in `init`, before launch ends, as `BGTaskScheduler` requires.
/// Input: none. Output: the app scene.
@main
struct TroupekitDemoApp: App {
    @StateObject private var model: ChatModel
    @State private var showingKey = false
    @Environment(\.scenePhase) private var scenePhase

    private let controller: AgentController

    init() {
        let model = ChatModel()
        let controller = AgentController(
            model: model,
            keychain: KeychainStore(service: "dev.troupekit.demo"),
            settings: LaunchSettings()
        )
        _model = StateObject(wrappedValue: model)
        self.controller = controller
        BGTaskScheduler.shared.register(forTaskWithIdentifier: AgentController.backgroundTaskId, using: .main) { task in
            guard let task = task as? BGProcessingTask else {
                task.setTaskCompleted(success: false)
                return
            }
            MainActor.assumeIsolated {
                controller.runBackgroundWindow(task)
            }
        }
    }

    var body: some Scene {
        WindowGroup {
            ChatView(
                model: model,
                onSend: { question in controller.send(question) },
                onKey: { showingKey = true }
            )
            .sheet(isPresented: $showingKey) {
                KeySheet(store: controller.keychain, onDone: {
                    showingKey = false
                    controller.keyChanged()
                })
            }
            .task {
                await controller.launch()
            }
        }
        .onChange(of: scenePhase) { phase in
            if phase == .background {
                controller.scheduleBackgroundWindow()
            }
        }
    }
}
