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
        let binary = URL(fileURLWithPath: "/Applications/AoE.app/Contents/Resources/bin/aoe")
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

    private func waitUntil(_ predicate: @escaping @MainActor () -> Bool) async {
        let deadline = Date().addingTimeInterval(5)
        while Date() < deadline {
            if predicate() { return }
            try? await Task.sleep(nanoseconds: 20_000_000)
        }
        XCTFail("Timed out waiting for the model to update")
    }
}
