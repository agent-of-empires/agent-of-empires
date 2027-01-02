import SwiftUI
import AoEMacCore

@main
struct AoEMacApp: App {
    @NSApplicationDelegateAdaptor(AppDelegate.self) private var appDelegate

    var body: some Scene {
        WindowGroup("Agent of Empires") {
            ContentView()
                .environmentObject(appDelegate.model)
        }
        .windowResizability(.contentMinSize)
        .commands {
            CommandGroup(after: .newItem) {
                Button("Add to Desk…") {
                    appDelegate.openQuickCapture()
                }
                .keyboardShortcut("n", modifiers: [.command, .shift])
            }
        }
    }
}
