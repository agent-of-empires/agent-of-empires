import XCTest
@testable import AoEMacCore

private final class LockedCounter: @unchecked Sendable {
    private let lock = NSLock()
    private var value = 0

    func next() -> Int {
        lock.lock()
        defer { lock.unlock() }
        value += 1
        return value
    }

    var calls: Int {
        lock.lock()
        defer { lock.unlock() }
        return value
    }
}

private struct LoginItemFailure: LocalizedError {
    var errorDescription: String? { "Approval denied" }
}

private final class FailingLoginItem: LoginItemControlling {
    var state: LoginItemState { .notRegistered }
    func register() throws { throw LoginItemFailure() }
    func unregister() throws {}
}

@MainActor
final class AppModelTests: XCTestCase {
    func testDelayedLaunchdStartClearsServiceNoticeButKeepsLoginError() async throws {
        let binary = URL(fileURLWithPath: "/Applications/AoE.app/Contents/MacOS/aoe")
        let runner = FakeRunner()
        let statusCalls = LockedCounter()
        runner.handler = { invocation in
            guard invocation.arguments == ["serve", "--status"] else {
                return CommandResult(
                    stdout: "",
                    stderr: """
                    Error: The aoe login service is installed, so aoe did not start a \
                    separate Daemon. Its Daemon is not running; check `aoe service status` \
                    and `aoe logs`.

                    """,
                    exitCode: 1
                )
            }
            if statusCalls.next() == 1 {
                return CommandResult(stdout: "", stderr: "Daemon: not running\n", exitCode: 1)
            }
            return CommandResult(
                stdout: "Daemon: running (PID 77)\nIdentity: identity-77\nMode:   local\nURL:    http://127.0.0.1:8080\n",
                stderr: "",
                exitCode: 0
            )
        }
        let controller = DaemonController(
            binary: binary,
            vault: PassphraseVault(store: InMemorySecretStore()),
            runner: runner
        )
        let model = AppModel(controller: controller, loginItem: FailingLoginItem())

        model.startDaemon()
        await waitUntil { !model.busy && model.serviceNotice != nil }
        XCTAssertNil(model.status.pid)

        model.setLoginItem(true)
        XCTAssertNotNil(model.message)

        model.refresh()
        await waitUntil { model.status.pid == 77 && model.serviceNotice == nil }
        XCTAssertNil(model.serviceNotice)
        XCTAssertNotNil(model.message)
    }

    func testReplacingAnAcceptedPairingConfirmsSignedIn() async throws {
        let binary = URL(fileURLWithPath: "/Applications/AoE.app/Contents/MacOS/aoe")
        let runner = FakeRunner()
        runner.handler = { invocation in
            switch invocation.arguments {
            case ["pair", "create", "--json"]:
                return CommandResult(
                    stdout: #"{"id":"first","code":"123456","address":"http://127.0.0.1:8080","link":"http://example.test/pair","expires_in_secs":300}"#,
                    stderr: "",
                    exitCode: 0
                )
            case ["pair", "close", "first", "--json"]:
                return CommandResult(
                    stdout: #"{"ok":false,"state":"signed_in"}"#,
                    stderr: "",
                    exitCode: 0
                )
            default:
                return CommandResult(
                    stdout: #"{"state":"open","expires_in_secs":300}"#,
                    stderr: "",
                    exitCode: 0
                )
            }
        }
        let controller = DaemonController(
            binary: binary,
            vault: PassphraseVault(store: InMemorySecretStore()),
            runner: runner
        )
        let model = AppModel(controller: controller, loginItem: FailingLoginItem())

        model.startPairing()
        await waitUntil {
            if case .showing = model.pairing { return true }
            return false
        }
        model.startPairing()
        await waitUntil { model.pairing == .signedIn }
    }

    private func pairingController(_ runner: FakeRunner) -> DaemonController {
        let binary = URL(fileURLWithPath: "/Applications/AoE.app/Contents/MacOS/aoe")
        return DaemonController(
            binary: binary,
            vault: PassphraseVault(store: InMemorySecretStore()),
            runner: runner
        )
    }

    private static let createdCode = #"{"id":"first","code":"123456","address":"http://127.0.0.1:8080","link":"http://example.test/pair","expires_in_secs":300}"#
    private static let claimedState = #"{"state":"claimed","number":123456,"user_agent":"iPhone","ip":"192.168.1.9","expires_in_secs":300}"#

    func testTransientStatusFailureKeepsShowingAndRecovers() async {
        let runner = FakeRunner()
        let statusCalls = LockedCounter()
        runner.handler = { invocation in
            switch invocation.arguments {
            case ["pair", "create", "--json"]:
                return CommandResult(stdout: Self.createdCode, stderr: "", exitCode: 0)
            case ["pair", "status", "first", "--json"]:
                if statusCalls.next() == 1 {
                    return CommandResult(stdout: "", stderr: "Daemon unavailable", exitCode: 1)
                }
                return CommandResult(stdout: Self.claimedState, stderr: "", exitCode: 0)
            default:
                return CommandResult(stdout: "", stderr: "", exitCode: 1)
            }
        }
        let model = AppModel(
            controller: pairingController(runner),
            loginItem: FailingLoginItem()
        )
        model.startPairing()
        await waitUntil {
            if case .showing = model.pairing { return true }
            return false
        }
        await waitUntil { statusCalls.calls >= 1 }
        try? await Task.sleep(nanoseconds: 100_000_000)
        if case .showing = model.pairing {} else {
            XCTFail("A single status failure must keep the showing phase")
        }
        await waitUntil {
            if case .claimed = model.pairing { return true }
            return false
        }
    }

    func testFailedAllowOnAClaimedDeviceRestoresTheClaimAndResumesPolling() async {
        let runner = FakeRunner()
        let statusCalls = LockedCounter()
        let allowStarted = DispatchSemaphore(value: 0)
        let allowGate = DispatchSemaphore(value: 0)
        runner.handler = { invocation in
            switch invocation.arguments {
            case ["pair", "create", "--json"]:
                return CommandResult(stdout: Self.createdCode, stderr: "", exitCode: 0)
            case ["pair", "allow", "first", "--json"]:
                allowStarted.signal()
                allowGate.wait()
                return CommandResult(stdout: "", stderr: "Allow timed out", exitCode: 1)
            case ["pair", "status", "first", "--json"]:
                switch statusCalls.next() {
                case 1, 2:
                    return CommandResult(stdout: Self.claimedState, stderr: "", exitCode: 0)
                default:
                    return CommandResult(
                        stdout: #"{"state":"signed_in"}"#,
                        stderr: "",
                        exitCode: 0
                    )
                }
            default:
                return CommandResult(stdout: "", stderr: "", exitCode: 1)
            }
        }
        let model = AppModel(
            controller: pairingController(runner),
            loginItem: FailingLoginItem()
        )
        model.startPairing()
        await waitUntil {
            if case .claimed = model.pairing { return true }
            return false
        }
        model.allowPairing()
        await withCheckedContinuation { continuation in
            DispatchQueue.global().async {
                allowStarted.wait()
                continuation.resume()
            }
        }
        model.denyPairing()
        XCTAssertFalse(runner.invocations.contains { $0.arguments.contains("close") })
        allowGate.signal()
        await waitUntil { model.pairingNotice != nil }
        XCTAssertEqual(
            model.pairing,
            .claimed(
                PairCode(
                    id: "first",
                    code: "123456",
                    address: "http://127.0.0.1:8080",
                    link: "http://example.test/pair",
                    expiresInSecs: 300
                ),
                number: 123456,
                device: "iPhone",
                ip: "192.168.1.9"
            )
        )
        await waitUntil { model.pairing == .signedIn }
        XCTAssertEqual(
            runner.invocations.filter { $0.arguments.contains("allow") }.count,
            1
        )
    }

    func testDismissingAnUnapprovedUnavailableCodeClosesItBeforeMintingAnother() async {
        let runner = FakeRunner()
        let statusCalls = LockedCounter()
        let createCalls = LockedCounter()
        let closeCalls = LockedCounter()
        runner.handler = { invocation in
            switch invocation.arguments {
            case ["pair", "create", "--json"]:
                createCalls.next()
                return CommandResult(stdout: Self.createdCode, stderr: "", exitCode: 0)
            case ["pair", "status", "first", "--json"]:
                if statusCalls.next() == 1 {
                    return CommandResult(stdout: Self.claimedState, stderr: "", exitCode: 0)
                }
                return CommandResult(stdout: #"{"state":"open"}"#, stderr: "", exitCode: 0)
            case ["pair", "allow", "first", "--json"]:
                return CommandResult(stdout: "", stderr: "Allow failed", exitCode: 1)
            case ["pair", "close", "first", "--json"]:
                closeCalls.next()
                return CommandResult(
                    stdout: "",
                    stderr: "Could not close the code.",
                    exitCode: 1
                )
            default:
                return CommandResult(stdout: "", stderr: "", exitCode: 1)
            }
        }
        let model = AppModel(
            controller: pairingController(runner),
            loginItem: FailingLoginItem()
        )
        model.startPairing()
        await waitUntil {
            if case .claimed = model.pairing { return true }
            return false
        }
        model.allowPairing()
        await waitUntil {
            if case .unavailable = model.pairing { return true }
            return false
        }
        model.dismissPairing()
        await waitUntil {
            if case .failed = model.pairing { return true }
            return false
        }
        XCTAssertEqual(closeCalls.calls, 1)
        XCTAssertEqual(createCalls.calls, 1)
        model.startPairing()
        await waitUntil {
            if case .failed = model.pairing { return true }
            return false
        }
        XCTAssertEqual(closeCalls.calls, 2)
        XCTAssertEqual(createCalls.calls, 1)
        if case .failed = model.pairing {} else {
            XCTFail("A new code must not be minted while the previous close is unknown")
        }
    }

    func testAllowTimeoutIsReportedAsUnknownWithoutReplayingAllow() async {
        let runner = FakeRunner()
        let statusCalls = LockedCounter()
        let allowCalls = LockedCounter()
        let closeCalls = LockedCounter()
        runner.handler = { invocation in
            switch invocation.arguments {
            case ["pair", "create", "--json"]:
                return CommandResult(stdout: Self.createdCode, stderr: "", exitCode: 0)
            case ["pair", "status", "first", "--json"]:
                if statusCalls.next() == 1 {
                    return CommandResult(stdout: Self.claimedState, stderr: "", exitCode: 0)
                }
                throw CommandTimeoutError(seconds: 15)
            case ["pair", "allow", "first", "--json"]:
                allowCalls.next()
                throw CommandTimeoutError(seconds: 15)
            case ["pair", "close", "first", "--json"]:
                closeCalls.next()
                return CommandResult(stdout: "", stderr: "", exitCode: 0)
            default:
                return CommandResult(stdout: "", stderr: "", exitCode: 1)
            }
        }
        let model = AppModel(
            controller: pairingController(runner),
            loginItem: FailingLoginItem()
        )
        model.startPairing()
        await waitUntil {
            if case .claimed = model.pairing { return true }
            return false
        }
        model.allowPairing()
        await waitUntil {
            if case .unconfirmed = model.pairing { return true }
            return false
        }
        XCTAssertEqual(allowCalls.calls, 1)
        XCTAssertEqual(closeCalls.calls, 0)
    }

    func testPersistentStatusFailuresOfferARecheckThatRestoresTheClaim() async {
        let runner = FakeRunner()
        let statusCalls = LockedCounter()
        runner.handler = { invocation in
            switch invocation.arguments {
            case ["pair", "create", "--json"]:
                return CommandResult(stdout: Self.createdCode, stderr: "", exitCode: 0)
            case ["pair", "status", "first", "--json"]:
                if statusCalls.next() <= 3 {
                    return CommandResult(stdout: "", stderr: "Daemon unavailable", exitCode: 1)
                }
                return CommandResult(stdout: Self.claimedState, stderr: "", exitCode: 0)
            default:
                return CommandResult(stdout: "", stderr: "", exitCode: 1)
            }
        }
        let model = AppModel(
            controller: pairingController(runner),
            loginItem: FailingLoginItem()
        )
        model.startPairing()
        await waitUntil {
            if case .unavailable = model.pairing { return true }
            return false
        }
        model.recheckPairing()
        await waitUntil {
            if case .claimed = model.pairing { return true }
            return false
        }
    }

    private func statusHandler(
        runner: FakeRunner,
        statusCalls: LockedCounter,
        first: CommandResult,
        later: CommandResult
    ) {
        runner.handler = { invocation in
            switch invocation.arguments {
            case ["serve", "--status"]:
                return statusCalls.next() == 1 ? first : later
            case ["--version"]:
                return CommandResult(stdout: "aoe 1.32.0\n", stderr: "", exitCode: 0)
            case ["list", "--json", "--all", "--state=live"]:
                return CommandResult(stdout: "[]", stderr: "", exitCode: 0)
            default:
                return CommandResult(stdout: "", stderr: "", exitCode: 0)
            }
        }
    }

    func testMarkerSaveFailureKeepsVerifiedOwnershipInMemory() async throws {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("aoe-marker-fail-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }
        let blocker = root.appendingPathComponent("not-a-directory")
        try Data("x".utf8).write(to: blocker)
        let markerURL = blocker.appendingPathComponent("daemon.json")

        let runner = FakeRunner()
        let statusCalls = LockedCounter()
        statusHandler(
            runner: runner,
            statusCalls: statusCalls,
            first: CommandResult(stdout: "", stderr: "Daemon: not running", exitCode: 1),
            later: CommandResult(
                stdout: "Daemon: running (PID 77)\nIdentity: identity-77\nMode: local\n",
                stderr: "",
                exitCode: 0
            )
        )
        let model = AppModel(
            controller: pairingController(runner),
            loginItem: FailingLoginItem(),
            markerURL: markerURL
        )
        model.startDaemon()
        await waitUntil { !model.busy && model.daemonOwnedByApp && model.ownershipNotice != nil }
        XCTAssertNil(model.message)
        model.refresh()
        await waitUntil { !model.busy && model.status.pid == 77 }
        try? await Task.sleep(nanoseconds: 100_000_000)
        XCTAssertTrue(model.daemonOwnedByApp)
        XCTAssertNotNil(model.ownershipNotice)
    }

    func testPendingLaunchRecoversOwnershipOnlyWhenStatusIdentityMatches() async throws {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("aoe-pending-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }
        let markerURL = root.appendingPathComponent("daemon.json")
        let runner = FakeRunner()
        let statusCalls = LockedCounter()
        let running = CommandResult(
            stdout: "Daemon: running (PID 77)\nIdentity: identity-77\nMode: local\n",
            stderr: "",
            exitCode: 0
        )
        runner.handler = { invocation in
            switch invocation.arguments {
            case ["serve", "--status"]:
                switch statusCalls.next() {
                case 1:
                    return CommandResult(stdout: "", stderr: "Daemon: not running", exitCode: 1)
                case 2:
                    return CommandResult(stdout: "", stderr: "Daemon unavailable", exitCode: 1)
                default:
                    return running
                }
            case ["--version"]:
                return CommandResult(stdout: "aoe 1.32.0\n", stderr: "", exitCode: 0)
            default:
                return CommandResult(stdout: "", stderr: "", exitCode: 0)
            }
        }
        let model = AppModel(
            controller: pairingController(runner),
            loginItem: FailingLoginItem(),
            markerURL: markerURL
        )
        model.startDaemon()
        await waitUntil { !model.busy && model.message != nil }
        XCTAssertFalse(model.daemonOwnedByApp)
        XCTAssertNil(DaemonMarker.load(from: markerURL))
        model.refresh()
        await waitUntil { model.daemonOwnedByApp }
        XCTAssertEqual(DaemonMarker.load(from: markerURL)?.identity, "identity-77")
        XCTAssertNil(model.message)
    }

    func testRecycledPidDoesNotGrantOwnership() async throws {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("aoe-recycled-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }
        let markerURL = root.appendingPathComponent("daemon.json")
        try DaemonMarker.save(
            OwnedDaemon(pid: 77, version: "1.32.0", identity: "old-incarnation", build: "old"),
            to: markerURL
        )
        let runner = FakeRunner()
        let statusCalls = LockedCounter()
        statusHandler(
            runner: runner,
            statusCalls: statusCalls,
            first: CommandResult(
                stdout: "Daemon: running (PID 77)\nIdentity: new-incarnation\nMode: local\n",
                stderr: "",
                exitCode: 0
            ),
            later: CommandResult(
                stdout: "Daemon: running (PID 77)\nIdentity: new-incarnation\nMode: local\n",
                stderr: "",
                exitCode: 0
            )
        )
        let model = AppModel(
            controller: pairingController(runner),
            loginItem: FailingLoginItem(),
            markerURL: markerURL
        )
        model.refresh()
        await waitUntil { model.status.pid == 77 }
        try? await Task.sleep(nanoseconds: 100_000_000)
        XCTAssertFalse(model.daemonOwnedByApp)
        XCTAssertFalse(model.upgradePending)
    }

    func testChangedBuildWaitsForIdleThenRestartsOwnedDaemon() async throws {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("aoe-upgrade-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }
        let binary = root.appendingPathComponent("aoe")
        try Data("new build".utf8).write(to: binary)
        let build = try XCTUnwrap(BinaryInstaller.fingerprint(of: binary))
        let markerURL = root.appendingPathComponent("daemon.json")
        try DaemonMarker.save(
            OwnedDaemon(pid: 77, version: "1.32.0", identity: "identity-77", build: "old-build"),
            to: markerURL
        )
        let running = CommandResult(
            stdout: "Daemon: running (PID 77)\nIdentity: identity-77\nMode: local\n",
            stderr: "",
            exitCode: 0
        )
        let runner = FakeRunner()
        let listCalls = LockedCounter()
        runner.handler = { invocation in
            switch invocation.arguments {
            case ["serve", "--status"]:
                return running
            case ["--version"]:
                return CommandResult(stdout: "aoe 1.32.0\n", stderr: "", exitCode: 0)
            case ["list", "--json", "--all", "--state=live"]:
                let status = listCalls.next() == 1 ? "running" : "idle"
                return CommandResult(
                    stdout: "[{\"title\":\"one\",\"state\":\"live\",\"status\":\"\(status)\"}]",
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
        let model = AppModel(
            controller: controller,
            loginItem: FailingLoginItem(),
            markerURL: markerURL
        )
        model.refresh()
        await waitUntil { model.daemonOwnedByApp && model.upgradePending && !model.busy }
        XCTAssertFalse(runner.invocations.contains { $0.arguments.contains("--restart") })
        model.refresh()
        await waitUntil { !model.upgradePending && !model.busy && model.status.running }
        XCTAssertTrue(runner.invocations.contains {
            $0.arguments.contains("--restart")
                && $0.arguments.contains("--expected-instance")
                && $0.arguments.contains("--expected-pid")
        })
        XCTAssertEqual(DaemonMarker.load(from: markerURL)?.build, build)
    }

    private func waitUntil(_ predicate: @escaping @MainActor () -> Bool) async {
        let deadline = Date().addingTimeInterval(5)
        while Date() < deadline {
            if predicate() { return }
            try? await Task.sleep(nanoseconds: 20_000_000)
        }
        XCTFail("Timed out waiting for the model to update")
    }
}
