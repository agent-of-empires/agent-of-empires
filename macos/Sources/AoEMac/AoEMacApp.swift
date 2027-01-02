import SwiftUI
import AppKit
import AoEMacCore

@main
struct AoEMacApp: App {
    @StateObject private var model = AppModel()
    @NSApplicationDelegateAdaptor(AppIconDelegate.self) private var iconDelegate

    var body: some Scene {
        WindowGroup("Agent of Empires") {
            ContentView()
                .environmentObject(model)
        }
        .windowResizability(.contentMinSize)
    }
}

/// Applies the Dock icon for the system appearance for the app's lifetime,
/// including while no window is open.
@MainActor
final class AppIconDelegate: NSObject, NSApplicationDelegate {
    private var observation: NSKeyValueObservation?

    func applicationDidFinishLaunching(_ notification: Notification) {
        observation = NSApp.observe(\.effectiveAppearance, options: [.initial]) { [weak self] _, _ in
            Task { @MainActor in
                self?.applyIcon()
            }
        }
    }

    private func applyIcon() {
        AppIcon.apply(for: NSApp.effectiveAppearance)
    }
}
