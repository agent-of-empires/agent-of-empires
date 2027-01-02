import XCTest
@testable import AoEMacCore

final class DeskCaptureTests: XCTestCase {
    private let binary = URL(fileURLWithPath: "/Applications/AoE.app/Contents/Resources/bin/aoe")

    private func makePluginDirectory() throws -> (root: URL, plugin: URL) {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("aoe-desks-\(UUID().uuidString)")
        let plugin = root.appendingPathComponent(".agent-of-empires/plugin-data/agent-of-empires.desks")
        try FileManager.default.createDirectory(at: plugin, withIntermediateDirectories: true)
        return (root, plugin)
    }

    private func write(_ text: String, to url: URL) throws {
        try FileManager.default.createDirectory(
            at: url.deletingLastPathComponent(),
            withIntermediateDirectories: true
        )
        try text.write(to: url, atomically: true, encoding: .utf8)
    }

    func testDeskDirectoryReadsRegistryOrderTitlesAndEnabledFlag() throws {
        let (root, plugin) = try makePluginDirectory()
        defer { try? FileManager.default.removeItem(at: root) }
        try write(#"{"v":1,"ids":["work","personal","off","missing"]}"#, to: plugin.appendingPathComponent("registry.json"))
        try write(#"{"id":"work","title":"Work","enabled":true}"#, to: plugin.appendingPathComponent("work/definition.json"))
        try write(#"{"id":"personal","title":"Personal"}"#, to: plugin.appendingPathComponent("personal/definition.json"))
        try write(#"{"id":"off","title":"Off","enabled":false}"#, to: plugin.appendingPathComponent("off/definition.json"))

        XCTAssertEqual(
            DeskDirectory.list(homeDirectory: root),
            [Desk(id: "work", title: "Work"), Desk(id: "personal", title: "Personal")]
        )
    }

    func testDeskDirectoryIsEmptyWithoutRegistry() throws {
        let (root, _) = try makePluginDirectory()
        defer { try? FileManager.default.removeItem(at: root) }
        XCTAssertEqual(DeskDirectory.list(homeDirectory: root), [])
    }

    func testSignMatchesIndependentHMACVector() {
        let expected = [
            "aa9e2e3575f5d709", "8b6caccd790888c3",
            "6d5fdb63342a73ba", "da2d6a51747a8494",
        ].joined()
        XCTAssertEqual(
            DeskCaptureSigner.sign(call: #"{"a":1}"#, key: "secret"),
            expected
        )
    }

    func testCallEncodesAskParams() throws {
        let call = try XCTUnwrap(
            DeskCaptureSigner.call(
                deskID: "work",
                text: "Check \"quotes\"",
                at: Date(timeIntervalSince1970: 1767225600),
                once: "abc123"
            )
        )
        let object = try XCTUnwrap(
            JSONSerialization.jsonObject(with: Data(call.utf8)) as? [String: Any]
        )
        let params = try XCTUnwrap(object["params"] as? [String: Any])
        XCTAssertEqual(params["method"] as? String, "ask")
        XCTAssertEqual(params["desk"] as? String, "work")
        XCTAssertEqual(params["text"] as? String, "Check \"quotes\"")
        XCTAssertEqual(object["at"] as? Double, 1767225600)
        XCTAssertEqual(object["once"] as? String, "abc123")
    }

    func testClientSignsAndCallsPluginDeskAction() throws {
        let (root, plugin) = try makePluginDirectory()
        defer { try? FileManager.default.removeItem(at: root) }
        try write("secret", to: plugin.appendingPathComponent("terminal.key"))
        let runner = FakeRunner()
        runner.handler = { _ in
            CommandResult(stdout: #"{"ok":true,"note":"Sent"}"#, stderr: "", exitCode: 0)
        }
        let fixed = Date(timeIntervalSince1970: 1767225600)
        let client = DeskCaptureClient(
            binary: binary,
            runner: runner,
            environment: [:],
            dataDirectory: plugin,
            now: { fixed },
            nonce: { "abc123" }
        )

        try client.add(deskID: "work", text: "  Ship it \n")

        XCTAssertEqual(runner.invocations.count, 1)
        let invocation = try XCTUnwrap(runner.invocations.first)
        XCTAssertEqual(invocation.executable, binary)
        let arguments = invocation.arguments
        XCTAssertEqual(
            Array(arguments.prefix(5)),
            ["plugin", "call", "agent-of-empires.desks", "desks.act", "--params"]
        )
        let paramsData = Data(arguments[5].utf8)
        let params = try XCTUnwrap(
            JSONSerialization.jsonObject(with: paramsData) as? [String: String]
        )
        let expectedCall = try XCTUnwrap(
            DeskCaptureSigner.call(deskID: "work", text: "Ship it", at: fixed, once: "abc123")
        )
        XCTAssertEqual(params["call"], expectedCall)
        XCTAssertEqual(params["sign"], DeskCaptureSigner.sign(call: expectedCall, key: "secret"))
    }

    func testClientReportsRefusalMissingKeyAndCommandFailure() throws {
        let (root, plugin) = try makePluginDirectory()
        defer { try? FileManager.default.removeItem(at: root) }
        let runner = FakeRunner()
        runner.handler = { _ in
            CommandResult(
                stdout: #"{"ok":false,"error":"The desk is paused: your question waits until you resume it."}"#,
                stderr: "",
                exitCode: 0
            )
        }
        let client = DeskCaptureClient(
            binary: binary,
            runner: runner,
            environment: [:],
            dataDirectory: plugin
        )

        XCTAssertThrowsError(try client.add(deskID: "work", text: "Hello")) { error in
            XCTAssertEqual(
                error.localizedDescription,
                "The Desks plugin is not running yet. Start the Daemon, then try again."
            )
        }
        XCTAssertThrowsError(try client.add(deskID: "work", text: "   ")) { error in
            XCTAssertEqual(error.localizedDescription, "Type what you want to add first.")
        }
        XCTAssertEqual(runner.invocations.count, 0)

        try write("secret", to: plugin.appendingPathComponent("terminal.key"))
        XCTAssertThrowsError(try client.add(deskID: "work", text: "Hello")) { error in
            XCTAssertEqual(
                error.localizedDescription,
                "The desk is paused: your question waits until you resume it."
            )
        }

        runner.handler = { _ in
            CommandResult(
                stdout: "",
                stderr: "Error: The Desks plugin is not installed.\n",
                exitCode: 1
            )
        }
        XCTAssertThrowsError(try client.add(deskID: "work", text: "Hello")) { error in
            XCTAssertEqual(
                error.localizedDescription,
                "Could not add the item. The Desks plugin is not installed."
            )
        }
    }

    @MainActor
    func testModelAddsClearsTextAndShowsConfirmation() async throws {
        let (root, plugin) = try makePluginDirectory()
        defer { try? FileManager.default.removeItem(at: root) }
        try write("secret", to: plugin.appendingPathComponent("terminal.key"))
        let runner = FakeRunner()
        runner.handler = { _ in
            CommandResult(stdout: #"{"ok":true}"#, stderr: "", exitCode: 0)
        }
        let client = DeskCaptureClient(
            binary: binary,
            runner: runner,
            environment: [:],
            dataDirectory: plugin
        )
        let model = DeskCaptureModel(
            desks: [Desk(id: "work", title: "Work"), Desk(id: "personal", title: "Personal")],
            selectedDeskID: "personal",
            client: client
        )
        model.text = " New idea "
        model.add()
        await waitUntil { !model.busy && model.confirmation != nil }
        XCTAssertEqual(model.confirmation, "Added to Personal.")
        XCTAssertEqual(model.text, "")
        XCTAssertNil(model.errorMessage)
        XCTAssertEqual(runner.invocations.count, 1)

        runner.handler = { _ in
            CommandResult(
                stdout: #"{"ok":false,"error":"The desk is paused: your question waits until you resume it."}"#,
                stderr: "",
                exitCode: 0
            )
        }
        model.text = "Another"
        model.add()
        await waitUntil { !model.busy && model.errorMessage != nil }
        XCTAssertEqual(
            model.errorMessage,
            "The desk is paused: your question waits until you resume it."
        )
        XCTAssertNil(model.confirmation)
    }

    @MainActor
    private func waitUntil(_ predicate: @escaping @MainActor () -> Bool) async {
        let deadline = Date().addingTimeInterval(5)
        while Date() < deadline {
            if predicate() { return }
            try? await Task.sleep(nanoseconds: 20_000_000)
        }
        XCTFail("Timed out waiting for the capture model to update")
    }
}
