import XCTest
@testable import AoEMacCore

final class BinaryUpgradeTests: XCTestCase {
    func testBinaryInstallerCopiesAndReplacesWhenTheBundledBinaryChanges() throws {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("aoe-binary-test-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: root) }
        let bundled = root.appendingPathComponent("bundle/aoe")
        try FileManager.default.createDirectory(
            at: bundled.deletingLastPathComponent(),
            withIntermediateDirectories: true
        )
        try Data("v1".utf8).write(to: bundled)
        let support = root.appendingPathComponent("support", isDirectory: true)

        let first = try BinaryInstaller.install(bundled: bundled, supportDirectory: support)
        XCTAssertEqual(first.path, support.appendingPathComponent("bin/aoe").path)
        XCTAssertEqual(try Data(contentsOf: first), Data("v1".utf8))
        let permissions = try FileManager.default
            .attributesOfItem(atPath: first.path)[.posixPermissions] as? Int
        XCTAssertNotNil(permissions)
        XCTAssertNotEqual((permissions ?? 0) & 0o111, 0)

        try Data("v2".utf8).write(to: bundled)
        let second = try BinaryInstaller.install(bundled: bundled, supportDirectory: support)
        XCTAssertEqual(second, first)
        XCTAssertEqual(try Data(contentsOf: second), Data("v2".utf8))
    }

    func testOwnedDaemonMarkerRoundTripsAndClears() throws {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("aoe-marker-test-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: root) }
        let url = root.appendingPathComponent("daemon.json")
        let marker = OwnedDaemon(
            pid: 4242,
            version: "1.32.0",
            identity: "identity-4242",
            build: "build-1"
        )
        try DaemonMarker.save(marker, to: url)
        XCTAssertEqual(DaemonMarker.load(from: url), marker)
        DaemonMarker.clear(at: url)
        XCTAssertNil(DaemonMarker.load(from: url))
    }

    func testSessionIdleParserReadsRuntimeStatusNotStorageState() {
        XCTAssertTrue(SessionIdleParser.isIdle(json: "[]"))
        XCTAssertTrue(SessionIdleParser.isIdle(
            json: #"[{"state":"live","status":"idle"},{"state":"live","status":"stopped"}]"#
        ))
        for status in ["running", "waiting", "starting", "creating", "deleting", "unknown", "error"] {
            XCTAssertFalse(SessionIdleParser.isIdle(
                json: #"[{"state":"live","status":"idle"},{"state":"live","status":"\#(status)"}]"#
            ))
        }
        XCTAssertFalse(SessionIdleParser.isIdle(
            json: #"[{"state":"live","status":"idle"},{"state":"archived","status":"idle"}]"#
        ))
        XCTAssertFalse(SessionIdleParser.isIdle(
            json: #"[{"state":"live","status":"idle"},{"title":"missing status"}]"#
        ))
        XCTAssertFalse(SessionIdleParser.isIdle(json: "not json"))
    }

    func testStartOrAttachReportsOwnershipAndIdleUsesTheSessionList() throws {
        let binary = URL(fileURLWithPath: "/Applications/AoE.app/Contents/Resources/bin/aoe")
        let running = CommandResult(
            stdout: "Daemon: running (PID 77)\nIdentity: identity-77\nMode:   local\nURL:    http://127.0.0.1:8080\n",
            stderr: "",
            exitCode: 0
        )
        let runner = FakeRunner()
        runner.handler = { invocation in
            switch invocation.arguments {
            case ["serve", "--status"]:
                return running
            case ["list", "--json", "--all", "--state=live"]:
                return CommandResult(
                    stdout: #"[{"title":"one","state":"live","status":"idle"}]"#,
                    stderr: "",
                    exitCode: 0
                )
            default:
                return CommandResult(stdout: "", stderr: "", exitCode: 0)
            }
        }
        let controller = DaemonController(
            binary: binary,
            vault: PassphraseVault(store: InMemorySecretStore()),
            runner: runner
        )
        let attached = try controller.startOrAttach(tailnet: false)
        XCTAssertFalse(attached.ownedByApp)
        XCTAssertTrue(attached.status.running)
        XCTAssertTrue(try controller.isIdle())
        XCTAssertTrue(runner.invocations.contains {
            $0.arguments == ["list", "--json", "--all", "--state=live"]
        })

        let startRunner = FakeRunner()
        var statusCalls = 0
        startRunner.handler = { invocation in
            if invocation.arguments == ["serve", "--status"] {
                statusCalls += 1
                return statusCalls == 1
                    ? CommandResult(stdout: "", stderr: "Daemon: not running", exitCode: 1)
                    : running
            }
            if invocation.arguments == ["list", "--json", "--all", "--state=live"] {
                return CommandResult(
                    stdout: #"[{"title":"one","state":"live","status":"running"}]"#,
                    stderr: "",
                    exitCode: 0
                )
            }
            return CommandResult(stdout: "", stderr: "", exitCode: 0)
        }
        let starting = DaemonController(
            binary: binary,
            vault: PassphraseVault(store: InMemorySecretStore()),
            runner: startRunner
        )
        let started = try starting.startOrAttach(tailnet: false)
        XCTAssertTrue(started.ownedByApp)
        XCTAssertFalse(try starting.isIdle())
    }

    func testAnOlderCliAttachesButRefusesAnOwnedStartOrRestart() throws {
        let binary = URL(fileURLWithPath: "/usr/local/bin/aoe")
        let running = CommandResult(
            stdout: "Daemon: running (PID 77)\nIdentity: identity-77\nMode:   local\nURL:    http://127.0.0.1:8080\n",
            stderr: "",
            exitCode: 0
        )
        let attachedRunner = FakeRunner()
        attachedRunner.supportsLifecycleCapabilities = false
        attachedRunner.handler = { invocation in
            if invocation.arguments == ["serve", "--status"] { return running }
            return CommandResult(stdout: "", stderr: "", exitCode: 0)
        }
        let attachedController = DaemonController(
            binary: binary,
            vault: PassphraseVault(store: InMemorySecretStore()),
            runner: attachedRunner
        )
        let attached = try attachedController.startOrAttach(tailnet: false)
        XCTAssertFalse(attached.ownedByApp)
        XCTAssertThrowsError(try attachedController.restart(tailnet: false, expectedPid: 77)) { error in
            XCTAssertTrue(error.localizedDescription.contains("older"), error.localizedDescription)
        }

        let stoppedRunner = FakeRunner()
        stoppedRunner.supportsLifecycleCapabilities = false
        stoppedRunner.handler = { invocation in
            if invocation.arguments == ["serve", "--status"] {
                return CommandResult(stdout: "", stderr: "Daemon: not running", exitCode: 1)
            }
            return CommandResult(stdout: "", stderr: "", exitCode: 0)
        }
        let stoppedController = DaemonController(
            binary: binary,
            vault: PassphraseVault(store: InMemorySecretStore()),
            runner: stoppedRunner
        )
        XCTAssertThrowsError(try stoppedController.startOrAttach(tailnet: false)) { error in
            XCTAssertTrue(error.localizedDescription.contains("Update aoe"), error.localizedDescription)
        }
        XCTAssertFalse(stoppedRunner.invocations.contains { $0.arguments.contains("--launch-report") })
        XCTAssertFalse(stoppedRunner.invocations.contains { $0.arguments == ["serve", "--stop"] })
    }
}
