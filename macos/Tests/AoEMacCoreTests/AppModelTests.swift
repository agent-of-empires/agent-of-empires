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
                stdout: "Daemon: running (PID 77)\nMode:   local\nURL:    http://127.0.0.1:8080\n",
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
        let secondStatusGate = DispatchSemaphore(value: 0)
        defer { secondStatusGate.signal() }
        runner.handler = { invocation in
            switch invocation.arguments {
            case ["pair", "create", "--json"]:
                return CommandResult(stdout: Self.createdCode, stderr: "", exitCode: 0)
            case ["pair", "status", "first", "--json"]:
                switch statusCalls.next() {
                case 1:
                    return CommandResult(stdout: "", stderr: "Daemon unavailable", exitCode: 1)
                case 2:
                    guard waitForGate(secondStatusGate) else {
                        return CommandResult(stdout: "", stderr: "Gate timed out", exitCode: 1)
                    }
                    return CommandResult(stdout: Self.claimedState, stderr: "", exitCode: 0)
                default:
                    return CommandResult(stdout: Self.claimedState, stderr: "", exitCode: 0)
                }
            case ["pair", "close", "first", "--json"]:
                return CommandResult(stdout: #"{"ok":true,"state":"closed"}"#, stderr: "", exitCode: 0)
            default:
                return CommandResult(stdout: "", stderr: "", exitCode: 1)
            }
        }
        let model = AppModel(
            controller: pairingController(runner),
            loginItem: FailingLoginItem()
        )
        model.startPairing()
        guard await waitUntil({
            if case .showing = model.pairing { return true }
            return false
        }) else { return }
        // Reaching the second status call proves the failure was processed
        // without the next answer arriving yet.
        guard await waitUntil({ statusCalls.calls >= 2 }) else { return }
        if case .showing = model.pairing {} else {
            XCTFail("A single status failure must keep the showing phase")
        }
        secondStatusGate.signal()
        guard await waitUntil({
            if case .claimed = model.pairing { return true }
            return false
        }) else { return }
        model.dismissPairing()
        guard await waitUntil({
            if case .ended = model.pairing { return true }
            return false
        }) else { return }
    }

    func testFailedAllowOnAClaimedDeviceRestoresTheClaimAndResumesPolling() async {
        let runner = FakeRunner()
        let statusCalls = LockedCounter()
        let allowGate = DispatchSemaphore(value: 0)
        let pollGate = DispatchSemaphore(value: 0)
        let reconcileGate = DispatchSemaphore(value: 0)
        let freshPollGate = DispatchSemaphore(value: 0)
        defer {
            allowGate.signal()
            pollGate.signal()
            reconcileGate.signal()
            freshPollGate.signal()
        }
        runner.handler = { invocation in
            switch invocation.arguments {
            case ["pair", "create", "--json"]:
                return CommandResult(stdout: Self.createdCode, stderr: "", exitCode: 0)
            case ["pair", "allow", "first", "--json"]:
                guard waitForGate(allowGate) else {
                    return CommandResult(stdout: "", stderr: "Gate timed out", exitCode: 1)
                }
                return CommandResult(stdout: "", stderr: "Allow timed out", exitCode: 1)
            case ["pair", "status", "first", "--json"]:
                switch statusCalls.next() {
                case 1:
                    return CommandResult(stdout: Self.claimedState, stderr: "", exitCode: 0)
                case 2:
                    // The old poller holds here until the claim is asserted.
                    guard waitForGate(pollGate) else {
                        return CommandResult(stdout: "", stderr: "Gate timed out", exitCode: 1)
                    }
                    return CommandResult(stdout: Self.claimedState, stderr: "", exitCode: 0)
                case 3:
                    // Reconciliation holds here until the test releases it.
                    guard waitForGate(reconcileGate) else {
                        return CommandResult(stdout: "", stderr: "Gate timed out", exitCode: 1)
                    }
                    return CommandResult(stdout: Self.claimedState, stderr: "", exitCode: 0)
                case 4:
                    // The fresh poller holds here until the restored claim is
                    // asserted so it cannot turn the phase into signed in.
                    guard waitForGate(freshPollGate) else {
                        return CommandResult(stdout: "", stderr: "Gate timed out", exitCode: 1)
                    }
                    return CommandResult(
                        stdout: #"{"state":"signed_in"}"#,
                        stderr: "",
                        exitCode: 0
                    )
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
        guard await waitUntil({
            if case .claimed = model.pairing { return true }
            return false
        }) else { return }
        guard await waitUntil({ statusCalls.calls >= 2 }) else { return }
        model.allowPairing()
        guard await waitUntil({
            runner.invocations.contains { $0.arguments.contains("allow") }
        }) else { return }
        model.denyPairing()
        XCTAssertFalse(runner.invocations.contains { $0.arguments.contains("close") })
        allowGate.signal()
        guard await waitUntil({ statusCalls.calls >= 3 }) else { return }
        reconcileGate.signal()
        guard await waitUntil({ model.pairingNotice != nil && statusCalls.calls >= 4 }) else {
            return
        }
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
        freshPollGate.signal()
        pollGate.signal()
        guard await waitUntil({ model.pairing == .signedIn }) else { return }
        XCTAssertFalse(runner.invocations.contains { $0.arguments.contains("close") })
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
                statusCalls.next()
                return CommandResult(stdout: "", stderr: "Daemon unavailable", exitCode: 1)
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
        guard await waitUntil({
            if case .unavailable = model.pairing { return true }
            return false
        }) else { return }
        XCTAssertEqual(statusCalls.calls, 3)
        XCTAssertFalse(runner.invocations.contains { $0.arguments.contains("allow") })
        model.dismissPairing()
        guard await waitUntil({
            if case .failed = model.pairing { return true }
            return false
        }) else { return }
        XCTAssertEqual(closeCalls.calls, 1)
        XCTAssertEqual(createCalls.calls, 1)
        model.startPairing()
        guard await waitUntil({
            guard closeCalls.calls == 2 else { return false }
            if case .failed = model.pairing { return true }
            return false
        }) else { return }
        XCTAssertEqual(closeCalls.calls, 2)
        XCTAssertEqual(createCalls.calls, 1)
        let closeIDs = runner.invocations
            .filter { $0.arguments.contains("close") }
            .map { $0.arguments.dropFirst(2).first }
        XCTAssertEqual(closeIDs, ["first", "first"])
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
            case ["pair", "close", "first", "--json"]:
                return CommandResult(stdout: #"{"ok":true,"state":"closed"}"#, stderr: "", exitCode: 0)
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
        guard await waitUntil({
            if case .claimed = model.pairing { return true }
            return false
        }) else { return }
        model.dismissPairing()
        guard await waitUntil({
            if case .ended = model.pairing { return true }
            return false
        }) else { return }
    }

    @discardableResult
    private func waitUntil(_ predicate: @escaping @MainActor () -> Bool) async -> Bool {
        let deadline = Date().addingTimeInterval(8)
        while Date() < deadline {
            if predicate() { return true }
            try? await Task.sleep(nanoseconds: 20_000_000)
        }
        XCTFail("Timed out waiting for the model to update")
        return false
    }
}

private func waitForGate(
    _ gate: DispatchSemaphore,
    timeout: TimeInterval = 5,
    file: StaticString = #filePath,
    line: UInt = #line
) -> Bool {
    if gate.wait(timeout: .now() + timeout) == .success { return true }
    XCTFail("Timed out waiting for a test gate", file: file, line: line)
    return false
}
