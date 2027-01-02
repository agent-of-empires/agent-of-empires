import AppKit
import SwiftUI
import XCTest
@testable import AoEMacCore

@MainActor
final class QuickCaptureRenderTests: XCTestCase {
    private let desks = [
        Desk(id: "work", title: "Work"),
        Desk(id: "personal", title: "Personal"),
        Desk(id: "aoe", title: "AoE"),
    ]

    func testRendersQuickCaptureAndDockMenuSnapshots() throws {
        _ = NSApplication.shared
        let directory = outputDirectory()
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)

        let empty = DeskCaptureModel(desks: desks, selectedDeskID: "work", client: nil)
        try writePNG(
            of: QuickCaptureView(model: empty, onClose: {}),
            to: directory.appendingPathComponent("demo-capture-empty.png")
        )

        let filled = DeskCaptureModel(desks: desks, selectedDeskID: "work", client: nil)
        filled.text = "Fix the flaky Dock menu test"
        try writePNG(
            of: QuickCaptureView(model: filled, onClose: {}),
            to: directory.appendingPathComponent("demo-capture-filled.png")
        )

        let items = DeskDockMenu.items(for: desks)
        XCTAssertEqual(
            items.map(\.title),
            ["Add to Work…", "Add to Personal…", "Add to AoE…"]
        )
        try writePNG(
            of: DockMenuPreview(items: items),
            to: directory.appendingPathComponent("demo-dock-menu.png")
        )
    }

    private func outputDirectory() -> URL {
        if let dir = ProcessInfo.processInfo.environment["AOE_DEMO_DIR"], !dir.isEmpty {
            return URL(fileURLWithPath: dir)
        }
        return FileManager.default.temporaryDirectory.appendingPathComponent("aoe-demo")
    }

    private func writePNG<Content: View>(of view: Content, to url: URL) throws {
        let hosting = NSHostingView(rootView: view)
        hosting.appearance = NSAppearance(named: .aqua)
        hosting.layoutSubtreeIfNeeded()
        let fitting = hosting.fittingSize
        let size = NSSize(
            width: max(fitting.width.rounded(.up), 420),
            height: max(fitting.height.rounded(.up), 120)
        )
        let window = NSWindow(
            contentRect: NSRect(origin: .zero, size: size),
            styleMask: [.borderless],
            backing: .buffered,
            defer: false
        )
        window.isReleasedWhenClosed = false
        window.appearance = NSAppearance(named: .aqua)
        hosting.frame = NSRect(origin: .zero, size: size)
        window.contentView = hosting
        hosting.layoutSubtreeIfNeeded()
        RunLoop.main.run(until: Date().addingTimeInterval(0.1))
        hosting.layoutSubtreeIfNeeded()

        let bounds = hosting.bounds
        let rep = try XCTUnwrap(hosting.bitmapImageRepForCachingDisplay(in: bounds))
        hosting.cacheDisplay(in: bounds, to: rep)
        let png = try XCTUnwrap(rep.representation(using: .png, properties: [:]))
        try png.write(to: url)
        XCTAssertGreaterThan(rep.pixelsWide, 300)
        XCTAssertGreaterThan(png.count, 2000)
        window.close()
    }
}

private struct DockMenuPreview: View {
    let items: [DeskMenuItem]

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Text("Dock menu (long-press app icon)")
                .font(.caption)
                .foregroundStyle(.secondary)
            VStack(alignment: .leading, spacing: 0) {
                ForEach(items, id: \.deskID) { item in
                    Text(item.title)
                        .padding(.vertical, 4)
                        .padding(.horizontal, 10)
                        .frame(maxWidth: .infinity, alignment: .leading)
                }
                Divider()
                HStack {
                    Text("File > Add to Desk…")
                    Spacer()
                    Text("⇧⌘N")
                        .foregroundStyle(.secondary)
                }
                .padding(.vertical, 4)
                .padding(.horizontal, 10)
            }
            .background(
                RoundedRectangle(cornerRadius: 8)
                    .fill(Color(nsColor: .controlBackgroundColor))
            )
            .overlay(
                RoundedRectangle(cornerRadius: 8)
                    .stroke(Color.secondary.opacity(0.3), lineWidth: 1)
            )
        }
        .padding(16)
        .frame(width: 320, alignment: .leading)
        .background(Color(nsColor: .windowBackgroundColor))
    }
}
