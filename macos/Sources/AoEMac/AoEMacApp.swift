import SwiftUI
import AoEMacCore

@main
struct AoEMacApp: App {
    @StateObject private var model = AppModel()

    var body: some Scene {
        WindowGroup("Agent of Empires") {
            ContentView()
                .environmentObject(model)
        }
        .windowResizability(.contentMinSize)
    }
}
