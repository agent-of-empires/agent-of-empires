import XCTest
import ServiceManagement
@testable import AoEMacCore

final class FakeRunner: CommandRunning, @unchecked Sendable {
    struct Invocation {
        let executable: URL
        let arguments: [String]
        let stdin: String?
        let environment: [String: String]?
    }

    private(set) var invocations: [Invocation] = []
    var handler: (Invocation) throws -> CommandResult = { _ in
        CommandResult(stdout: "", stderr: "", exitCode: 0)
    }

    func run(
        executable: URL,
        arguments: [String],
        stdin: String?,
        environment: [String: String]?
    ) throws -> CommandResult {
        let invocation = Invocation(
            executable: executable,
            arguments: arguments,
            stdin: stdin,
            environment: environment
        )
        invocations.append(invocation)
        return try handler(invocation)
    }
}

final class DaemonStatusParserTests: XCTestCase {
    func testParsesLocalTailnetStatus() {
        let output = """
        Daemon: running (PID 4242)
        Mode:   tailnet
        URL:    https://mac.example.ts.net
                tailnet https://mac.example.ts.net
                localhost http://127.0.0.1:8080
        Log:    /Users/ada/.agent-of-empires/debug.log
        """
        let status = DaemonStatusParser.parse(output)
        XCTAssertTrue(status.running)
        XCTAssertEqual(status.pid, 4242)
        XCTAssertEqual(status.mode, "tailnet")
        XCTAssertEqual(status.urls, [
            DaemonURL(label: nil, url: "https://mac.example.ts.net"),
            DaemonURL(label: "tailnet", url: "https://mac.example.ts.net"),
            DaemonURL(label: "localhost", url: "http://127.0.0.1:8080"),
        ])
        XCTAssertEqual(status.primaryURL, "https://mac.example.ts.net")
        XCTAssertEqual(status.logPath, "/Users/ada/.agent-of-empires/debug.log")
    }

    func testParsesNotRunningAndRemoteStatus() {
        XCTAssertEqual(DaemonStatusParser.parse("Daemon: not running"), .stopped)
        let remote = DaemonStatusParser.parse("Daemon: reachable (remote via AOE_DAEMON_URL)\nToken:  set")
        XCTAssertTrue(remote.running)
        XCTAssertNil(remote.pid)
        XCTAssertNil(remote.primaryURL)
    }

    func testParsesVersion() {
        XCTAssertEqual(VersionParser.parse("aoe 1.32.0\n"), "1.32.0")
        XCTAssertNil(VersionParser.parse(""))
    }
}

final class DaemonControllerTests: XCTestCase {
    private let binary = URL(fileURLWithPath: "/Applications/AoE.app/Contents/Resources/bin/aoe")
    private let runningStatus = CommandResult(
        stdout: "Daemon: running (PID 77)\nMode:   local\nURL:    http://127.0.0.1:8080\n",
        stderr: "",
        exitCode: 0
    )

    func testStartCreatesKeychainPassphraseAndFeedsItOnStdin() throws {
        let store = InMemorySecretStore()
        let vault = PassphraseVault(store: store)
        let runner = FakeRunner()
        var statusCalls = 0
        runner.handler = { invocation in
            if invocation.arguments == ["serve", "--status"] {
                statusCalls += 1
                if statusCalls == 1 {
                    return CommandResult(stdout: "", stderr: "Error: Daemon: not running", exitCode: 1)
                }
                return self.runningStatus
            }
            return CommandResult(stdout: "aoe is running in the background (PID 77).", stderr: "", exitCode: 0)
        }
        let controller = DaemonController(binary: binary, vault: vault, runner: runner)

        let status = try controller.start(tailnet: true)
        XCTAssertTrue(status.running)
        XCTAssertEqual(status.pid, 77)

        let start = try XCTUnwrap(runner.invocations.first(where: { $0.arguments.contains("serve")
            && $0.arguments != ["serve", "--status"] }))
        XCTAssertEqual(start.executable, binary)
        XCTAssertEqual(start.arguments, [
            "serve", "--no-open", "--auth", "passphrase", "--passphrase-stdin", "--tailnet",
        ])
        let passphrase = try XCTUnwrap(start.stdin)
        XCTAssertTrue(passphrase.hasSuffix("\n"))
        XCTAssertFalse(start.arguments.joined(separator: " ").contains(passphrase.trimmingCharacters(in: .newlines)))
        XCTAssertEqual(try store.read(account: PassphraseVault.account), passphrase.trimmingCharacters(in: .newlines))
    }

    func testStartAttachesToARunningDaemonWithoutStartingAnother() throws {
        let runner = FakeRunner()
        runner.handler = { invocation in
            if invocation.arguments == ["serve", "--status"] {
                return self.runningStatus
            }
            return CommandResult(stdout: "", stderr: "", exitCode: 0)
        }
        let controller = DaemonController(
            binary: binary,
            vault: PassphraseVault(store: InMemorySecretStore()),
            runner: runner
        )
        let status = try controller.start(tailnet: false)
        XCTAssertTrue(status.running)
        XCTAssertEqual(runner.invocations.map(\.arguments), [["serve", "--status"]])
    }

    func testStartFailureReportsTheDaemonMessage() throws {
        let runner = FakeRunner()
        runner.handler = { invocation in
            if invocation.arguments == ["serve", "--status"] {
                return CommandResult(stdout: "", stderr: "Daemon: not running", exitCode: 1)
            }
            return CommandResult(
                stdout: "",
                stderr: "Error: Tailscale is not installed. Install it and try again.\n",
                exitCode: 1
            )
        }
        let controller = DaemonController(
            binary: binary,
            vault: PassphraseVault(store: InMemorySecretStore()),
            runner: runner
        )
        XCTAssertThrowsError(try controller.start(tailnet: true)) { error in
            XCTAssertEqual(
                error.localizedDescription,
                "The Daemon did not start. Tailscale is not installed. Install it and try again."
            )
        }
    }

    func testStopAndRestartUseServeFlags() throws {
        let runner = FakeRunner()
        runner.handler = { invocation in
            if invocation.arguments == ["serve", "--status"] {
                return self.runningStatus
            }
            return CommandResult(stdout: "", stderr: "", exitCode: 0)
        }
        let controller = DaemonController(
            binary: binary,
            vault: PassphraseVault(store: InMemorySecretStore()),
            runner: runner
        )
        try controller.stop()
        XCTAssertTrue(runner.invocations.contains { $0.arguments == ["serve", "--stop"] })
        let restarted = try controller.restart(tailnet: true)
        XCTAssertTrue(restarted.running)
        XCTAssertTrue(runner.invocations.contains { $0.arguments == ["serve", "--restart"] })
        XCTAssertFalse(runner.invocations.contains { $0.arguments.contains("serve")
            && $0.arguments.contains("--no-open") })
        XCTAssertThrowsError(try controller.stop(expectedPid: 9999)) { error in
            XCTAssertEqual(error.localizedDescription, "A different Daemon is running now. Refresh, then try again.")
        }
    }

    func testRestartStartsDaemonWhenNoneIsRunning() throws {
        let runner = FakeRunner()
        var hasStarted = false
        runner.handler = { invocation in
            if invocation.arguments == ["serve", "--status"] {
                return hasStarted
                    ? self.runningStatus
                    : CommandResult(stdout: "", stderr: "Daemon: not running", exitCode: 1)
            }
            if invocation.arguments.contains("--no-open") {
                hasStarted = true
            }
            return CommandResult(stdout: "", stderr: "", exitCode: 0)
        }
        let controller = DaemonController(
            binary: binary,
            vault: PassphraseVault(store: InMemorySecretStore()),
            runner: runner
        )
        let restarted = try controller.restart(tailnet: false)
        XCTAssertTrue(restarted.running)
        XCTAssertTrue(runner.invocations.contains { $0.arguments == [
            "serve", "--no-open", "--auth", "passphrase", "--passphrase-stdin",
        ] })
    }

    func testVersionAndChildEnvironment() throws {
        let runner = FakeRunner()
        runner.handler = { invocation in
            if invocation.arguments == ["--version"] {
                return CommandResult(stdout: "aoe 1.32.0\n", stderr: "", exitCode: 0)
            }
            return CommandResult(stdout: "", stderr: "", exitCode: 1)
        }
        let controller = DaemonController(
            binary: binary,
            vault: PassphraseVault(store: InMemorySecretStore()),
            runner: runner,
            environment: [
                "PATH": "/usr/bin:/bin",
                "AOE_DAEMON_URL": "https://remote.example",
                "AOE_DAEMON_TOKEN": "secret",
            ]
        )
        XCTAssertEqual(try controller.version(), "1.32.0")
        let environment = try XCTUnwrap(runner.invocations.first?.environment)
        let path = try XCTUnwrap(environment["PATH"])
        XCTAssertTrue(path.hasPrefix("/opt/homebrew/bin:/usr/local/bin:"))
        XCTAssertTrue(path.hasSuffix("/usr/bin:/bin"))
        XCTAssertNil(environment["AOE_DAEMON_URL"])
        XCTAssertNil(environment["AOE_DAEMON_TOKEN"])
    }
}

final class StorageTests: XCTestCase {
    func testPassphraseUsesTheUnambiguousAlphabetAndIsReused() throws {
        let generated = Passphrase.generate()
        XCTAssertEqual(generated.count, 32)
        XCTAssertTrue(generated.allSatisfy { Passphrase.alphabet.contains($0) })
        XCTAssertNotEqual(generated, Passphrase.generate())

        let store = InMemorySecretStore()
        let vault = PassphraseVault(store: store)
        let first = try vault.passphrase()
        let second = try vault.passphrase()
        XCTAssertEqual(first, second)
        XCTAssertEqual(try store.read(account: PassphraseVault.account), first)
    }

    func testBinaryLocatorPrefersBundledThenInstalledThenPath() {
        let home = URL(fileURLWithPath: "/Users/ada")
        let bundle = URL(fileURLWithPath: "/Applications/Agent of Empires.app")
        let fileExists: (String) -> Bool = { path in
            path == "/usr/local/bin/aoe" || path == "/Users/ada/.local/bin/aoe"
        }
        let found = BinaryLocator.locate(
            bundleURL: bundle,
            homeDirectory: home,
            pathEnvironment: "/usr/bin",
            fileExists: fileExists
        )
        XCTAssertEqual(found?.path, "/Users/ada/.local/bin/aoe")

        let bundled = BinaryLocator.locate(
            bundleURL: bundle,
            homeDirectory: home,
            pathEnvironment: "/usr/bin",
            fileExists: { $0 == "/Applications/Agent of Empires.app/Contents/Resources/bin/aoe" }
        )
        XCTAssertEqual(
            bundled?.path,
            "/Applications/Agent of Empires.app/Contents/Resources/bin/aoe"
        )
    }

    func testTailscaleAndLoginItemDetection() {
        XCTAssertTrue(Tailscale.isInstalled(
            pathEnvironment: "",
            fileExists: { $0 == "/opt/homebrew/bin/tailscale" }
        ))
        XCTAssertFalse(Tailscale.isInstalled(
            pathEnvironment: "",
            fileExists: { $0 == "/Applications/Tailscale.app/Contents/MacOS/Tailscale" }
        ))
        XCTAssertFalse(Tailscale.isInstalled(
            pathEnvironment: "",
            fileExists: { _ in false }
        ))
        XCTAssertTrue(Tailscale.appInstalled(fileExists: { $0 == "/Applications/Tailscale.app" }))
        XCTAssertEqual(LoginItemMapping.map(.enabled), .enabled)
        XCTAssertEqual(LoginItemMapping.map(.notRegistered), .notRegistered)
        XCTAssertEqual(LoginItemMapping.map(.requiresApproval), .requiresApproval)
        XCTAssertEqual(LoginItemMapping.map(.notFound), .notFound)
    }

    func testInfoPlistUsesTheAgreedAppIdentity() throws {
        let plistURL = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .appendingPathComponent("Supporting/Info.plist")
        let data = try Data(contentsOf: plistURL)
        let plist = try XCTUnwrap(
            PropertyListSerialization.propertyList(from: data, format: nil) as? [String: Any]
        )
        XCTAssertEqual(plist["CFBundleIdentifier"] as? String, "com.agentofempires.mac")
        XCTAssertEqual(plist["CFBundleExecutable"] as? String, "AoEMac")
    }
}
