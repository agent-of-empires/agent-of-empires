import AppKit
import SwiftUI
import AoEMacCore

@MainActor
final class QuickCaptureController {
    static let shared = QuickCaptureController()
    private var window: NSWindow?

    func show(deskID: String?, binary: URL?) {
        let home = FileManager.default.homeDirectoryForCurrentUser
        let desks = DeskDirectory.list(homeDirectory: home)
        guard !desks.isEmpty else {
            let alert = NSAlert()
            alert.messageText = "No desks are set up."
            alert.informativeText = "Open the Desks page in the dashboard to add a desk, then try again."
            alert.runModal()
            return
        }
        let client = binary.map {
            DeskCaptureClient(
                binary: $0,
                dataDirectory: DeskPluginPaths.dataDirectory(homeDirectory: home)
            )
        }
        let model = DeskCaptureModel(desks: desks, selectedDeskID: deskID, client: client)
        let view = QuickCaptureView(model: model, onClose: { [weak self] in self?.close() })
        let window: NSWindow
        if let existing = self.window {
            window = existing
        } else {
            window = NSWindow(
                contentRect: NSRect(x: 0, y: 0, width: 420, height: 200),
                styleMask: [.titled, .closable],
                backing: .buffered,
                defer: false
            )
            window.title = "Add to Desk"
            window.isReleasedWhenClosed = false
            window.center()
            self.window = window
        }
        window.contentViewController = NSHostingController(rootView: view)
        NSApp.activate(ignoringOtherApps: true)
        window.makeKeyAndOrderFront(nil)
    }

    func close() {
        window?.close()
        window = nil
    }
}

@MainActor
final class AppDelegate: NSObject, NSApplicationDelegate {
    let model = AppModel()

    func applicationDockMenu(_ sender: NSApplication) -> NSMenu? {
        let menu = NSMenu()
        let desks = DeskDirectory.list(
            homeDirectory: FileManager.default.homeDirectoryForCurrentUser
        )
        if desks.isEmpty {
            let item = NSMenuItem(title: "No Desks Available", action: nil, keyEquivalent: "")
            item.isEnabled = false
            menu.addItem(item)
            return menu
        }
        for entry in DeskDockMenu.items(for: desks) {
            let item = NSMenuItem(
                title: entry.title,
                action: #selector(addToDesk(_:)),
                keyEquivalent: ""
            )
            item.target = self
            item.representedObject = entry.deskID
            menu.addItem(item)
        }
        return menu
    }

    @objc private func addToDesk(_ sender: NSMenuItem) {
        guard let deskID = sender.representedObject as? String else { return }
        QuickCaptureController.shared.show(deskID: deskID, binary: model.binaryURL)
    }

    func openQuickCapture() {
        QuickCaptureController.shared.show(deskID: nil, binary: model.binaryURL)
    }
}
