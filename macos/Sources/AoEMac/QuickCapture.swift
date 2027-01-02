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

struct QuickCaptureView: View {
    @ObservedObject var model: DeskCaptureModel
    let onClose: () -> Void
    @FocusState private var textFocused: Bool

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Picker("Desk", selection: $model.selectedDeskID) {
                ForEach(model.desks) { desk in
                    Text(desk.title).tag(desk.id)
                }
            }
            .pickerStyle(.menu)
            .disabled(model.busy)
            TextField("What do you want to add?", text: $model.text, axis: .vertical)
                .lineLimit(3...6)
                .textFieldStyle(.roundedBorder)
                .focused($textFocused)
                .disabled(model.busy)
                .accessibilityIdentifier("quick-capture-text")
            if let confirmation = model.confirmation {
                Text(confirmation)
                    .font(.callout)
                    .foregroundStyle(.green)
            }
            if let error = model.errorMessage {
                Text(error)
                    .font(.callout)
                    .foregroundStyle(.red)
                    .textSelection(.enabled)
            }
            HStack {
                if model.busy {
                    ProgressView()
                        .controlSize(.small)
                }
                Spacer()
                Button("Cancel", action: onClose)
                    .keyboardShortcut(.cancelAction)
                Button("Add") { model.add() }
                    .keyboardShortcut(.defaultAction)
                    .disabled(
                        model.busy
                            || model.text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                    )
                    .accessibilityIdentifier("quick-capture-add")
            }
        }
        .padding(20)
        .frame(width: 420, alignment: .leading)
        .onAppear {
            DispatchQueue.main.async { textFocused = true }
        }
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
        for desk in desks {
            let item = NSMenuItem(
                title: "Add to \(desk.title)…",
                action: #selector(addToDesk(_:)),
                keyEquivalent: ""
            )
            item.target = self
            item.representedObject = desk.id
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
