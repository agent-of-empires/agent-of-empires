import XCTest
import ServiceManagement
import Darwin
@testable import AoEMacCore

private final class RunnerResultBox: @unchecked Sendable {
    private let lock = NSLock()
    private var value: Result<CommandResult, Error>?

    func set(_ result: Result<CommandResult, Error>) {
        lock.lock()
        value = result
        lock.unlock()
    }

    func get() -> Result<CommandResult, Error>? {
        lock.lock()
        defer { lock.unlock() }
        return value
    }
}

private final class ProbeCounter: @unchecked Sendable {
    private let lock = NSLock()
    private var count = 0

    func bump() {
        lock.lock()
        count += 1
        lock.unlock()
    }

    var calls: Int {
        lock.lock()
        defer { lock.unlock() }
        return count
    }
}

final class FakeRunner: CommandRunning, @unchecked Sendable {
    struct Invocation {
        let executable: URL
        let arguments: [String]
        let stdin: String?
        let environment: [String: String]?
    }

    private(set) var invocations: [Invocation] = []
    private(set) var deadlines: [TimeInterval] = []
    var supportsLifecycleCapabilities = true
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
        if arguments == ["serve", "--lifecycle-capabilities"] {
            if supportsLifecycleCapabilities {
                return CommandResult(
                    stdout: #"{"launch_report":true,"expected_pid":true,"daemon_identity":true}"#,
                    stderr: "",
                    exitCode: 0
                )
            }
            return CommandResult(
                stdout: "",
                stderr: "error: unexpected argument '--lifecycle-capabilities' found\n",
                exitCode: 2
            )
        }
        let result = try handler(invocation)
        if result.exitCode == 0,
           let index = arguments.firstIndex(of: "--launch-report"),
           arguments.indices.contains(index + 1) {
            try Data(#"{"outcome":"started","pid":77,"identity":"identity-77"}"#.utf8)
                .write(to: URL(fileURLWithPath: arguments[index + 1]))
        }
        return result
    }

    func run(
        executable: URL,
        arguments: [String],
        stdin: String?,
        environment: [String: String]?,
        deadline: TimeInterval
    ) throws -> CommandResult {
        deadlines.append(deadline)
        return try run(
            executable: executable,
            arguments: arguments,
            stdin: stdin,
            environment: environment
        )
    }
}

final class DaemonStatusParserTests: XCTestCase {
    func testParsesLocalTailnetStatus() {
        let output = """
        Daemon: running (PID 4242)
        Identity: birth-4242
        Mode:   tailnet
        URL:    https://mac.example.ts.net
                tailnet https://mac.example.ts.net
                localhost http://127.0.0.1:8080
        Log:    /Users/ada/.agent-of-empires/debug.log
        """
        let status = DaemonStatusParser.parse(output)
        XCTAssertTrue(status.running)
        XCTAssertEqual(status.pid, 4242)
        XCTAssertEqual(status.identity, "birth-4242")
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
        XCTAssertEqual(
            DaemonStatusParser.parse("Error: Daemon: not running\nStart one with: aoe serve"),
            .stopped
        )
        XCTAssertEqual(DaemonStatusParser.parse("Error: could not inspect state"), .unknown)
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
    private let binary = URL(fileURLWithPath: "/Applications/AoE.app/Contents/MacOS/aoe")
    private let runningStatus = CommandResult(
        stdout: "Daemon: running (PID 77)\nIdentity: identity-77\nMode:   local\nURL:    http://127.0.0.1:8080\n",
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
            && $0.arguments != ["serve", "--status"]
            && $0.arguments != ["serve", "--lifecycle-capabilities"] }))
        XCTAssertEqual(start.executable, binary)
        XCTAssertEqual(
            Array(start.arguments.prefix(7)),
            [
                "serve", "--no-open", "--attach-if-running", "--auth", "passphrase",
                "--passphrase-stdin", "--tailnet",
            ]
        )
        XCTAssertTrue(start.arguments.contains("--launch-report"))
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

    func testTailnetProbeRunsOnlyWhenLaunchingADaemon() throws {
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
        let probe = ProbeCounter()
        _ = try controller.start(tailnetProbe: { probe.bump(); return true })
        _ = try controller.restart(tailnetProbe: { probe.bump(); return true }, expectedPid: 77)
        XCTAssertEqual(probe.calls, 0)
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
            if invocation.arguments == ["service", "status", "--json"] {
                return CommandResult(
                    stdout: "{\"installed\":false,\"active\":false,\"supervised\":false}",
                    stderr: "",
                    exitCode: 0
                )
            }
            if let index = invocation.arguments.firstIndex(of: "--launch-report"),
               index + 1 < invocation.arguments.count {
                try? #"{"outcome":"started","pid":77,"identity":"identity-77"}"#.write(
                    toFile: invocation.arguments[index + 1],
                    atomically: true,
                    encoding: .utf8
                )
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
        let restarted = try controller.restart(
            tailnet: true,
            expectedPid: 77,
            expectedIdentity: "identity-77"
        )
        XCTAssertTrue(restarted.status.running)
        XCTAssertTrue(restarted.ownedByApp)
        XCTAssertTrue(runner.invocations.contains {
            $0.arguments.contains("--restart")
                && $0.arguments.contains("--expected-pid")
                && $0.arguments.contains("--expected-instance")
                && $0.arguments.contains("--launch-report")
        })
        XCTAssertFalse(runner.invocations.contains { $0.arguments.contains("serve")
            && $0.arguments.contains("--no-open") })
        XCTAssertThrowsError(try controller.stop(expectedPid: 9999)) { error in
            XCTAssertEqual(error.localizedDescription, "A different Daemon is running now. Refresh, then try again.")
        }
        XCTAssertThrowsError(
            try controller.stop(expectedPid: 77, expectedIdentity: "other-identity")
        ) { error in
            XCTAssertEqual(error.localizedDescription, "A different Daemon is running now. Refresh, then try again.")
        }
    }

    func testStopRefusesADaemonManagedByTheLoginService() throws {
        let runner = FakeRunner()
        runner.handler = { invocation in
            if invocation.arguments == ["serve", "--status"] {
                return self.runningStatus
            }
            if invocation.arguments == ["service", "status", "--json"] {
                return CommandResult(
                    stdout: "{\"installed\":false,\"active\":false,\"supervised\":true}",
                    stderr: "",
                    exitCode: 1
                )
            }
            return CommandResult(stdout: "", stderr: "", exitCode: 0)
        }
        let controller = DaemonController(
            binary: binary,
            vault: PassphraseVault(store: InMemorySecretStore()),
            runner: runner
        )
        XCTAssertThrowsError(try controller.stop()) { error in
            XCTAssertTrue(error.localizedDescription.contains("login service"))
        }
        XCTAssertFalse(runner.invocations.contains { $0.arguments == ["serve", "--stop"] })

        // An unreadable lookup refuses the stop instead of guessing.
        runner.handler = { invocation in
            if invocation.arguments == ["serve", "--status"] {
                return self.runningStatus
            }
            if invocation.arguments == ["service", "status", "--json"] {
                return CommandResult(stdout: "not json", stderr: "", exitCode: 1)
            }
            return CommandResult(stdout: "", stderr: "", exitCode: 0)
        }
        XCTAssertThrowsError(try controller.stop()) { error in
            XCTAssertTrue(error.localizedDescription.contains("Could not check"))
        }
        XCTAssertFalse(runner.invocations.contains { $0.arguments == ["serve", "--stop"] })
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
        XCTAssertTrue(restarted.status.running)
        XCTAssertTrue(restarted.ownedByApp)
        XCTAssertTrue(runner.invocations.contains { invocation in
            Array(invocation.arguments.prefix(6)) == [
                "serve", "--no-open", "--attach-if-running", "--auth", "passphrase",
                "--passphrase-stdin",
            ] && invocation.arguments.contains("--launch-report")
        })
    }

    func testFailedStatusProbeIsUnknownAndBlocksStartAndStop() throws {
        let runner = FakeRunner()
        runner.handler = { invocation in
            XCTAssertEqual(invocation.arguments, ["serve", "--status"])
            return CommandResult(stdout: "", stderr: "Error: could not read runtime state\n", exitCode: 1)
        }
        let controller = DaemonController(
            binary: binary,
            vault: PassphraseVault(store: InMemorySecretStore()),
            runner: runner
        )
        XCTAssertThrowsError(try controller.status()) { error in
            XCTAssertEqual(
                error.localizedDescription,
                "Could not read whether the Daemon is running. could not read runtime state"
            )
        }
        XCTAssertThrowsError(try controller.stop()) { error in
            XCTAssertTrue(error.localizedDescription.contains("Could not read whether the Daemon is running"))
        }
        XCTAssertThrowsError(try controller.start(tailnet: false)) { error in
            XCTAssertTrue(error.localizedDescription.contains("Could not read whether the Daemon is running"))
        }
        XCTAssertEqual(runner.invocations.map(\.arguments), [
            ["serve", "--status"], ["serve", "--status"], ["serve", "--status"],
        ])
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

final class SystemCommandRunnerTests: XCTestCase {
    func testDrainsStdoutAndStderrWithoutBlockingOnAFullPipe() throws {
        // Write more than the pipe buffer to stderr while stdout stays open.
        // A serial reader deadlocks here; the concurrent drain must return.
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("aoe-runner-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: directory) }
        let pidFile = directory.appendingPathComponent("pid").path
        let script = """
        open(my $fh, '>', $ARGV[0]) or die $!;
        print $fh $$;
        close $fh;
        $| = 1;
        print STDOUT "OUT";
        print STDERR ("E" x 200000);
        """
        let runner = SystemCommandRunner()
        let box = RunnerResultBox()
        let done = DispatchSemaphore(value: 0)
        DispatchQueue.global().async {
            defer { done.signal() }
            do {
                let result = try runner.run(
                    executable: URL(fileURLWithPath: "/usr/bin/perl"),
                    arguments: ["-e", script, pidFile],
                    stdin: nil,
                    environment: ["PATH": "/usr/bin:/bin"]
                )
                box.set(.success(result))
            } catch {
                box.set(.failure(error))
            }
        }
        if done.wait(timeout: .now() + 15) == .timedOut {
            if let text = try? String(contentsOfFile: pidFile),
               let pid = Int32(text.trimmingCharacters(in: .whitespacesAndNewlines))
            {
                kill(pid, SIGKILL)
            }
            _ = done.wait(timeout: .now() + 5)
            XCTFail("SystemCommandRunner did not finish while stderr filled its pipe")
            return
        }
        let result = try XCTUnwrap(box.get()).get()
        XCTAssertEqual(result.stdout, "OUT")
        XCTAssertEqual(result.stderr.count, 200000)
        XCTAssertEqual(result.exitCode, 0)
    }

    func testContinuousOutputOnBothPipesCannotStarveTheDeadline() throws {
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("aoe-runner-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: directory) }
        let pidFile = directory.appendingPathComponent("pid").path
        let script = """
        open(my $fh, '>', $ARGV[0]) or die $!;
        print $fh $$;
        close $fh;
        $| = 1;
        while (1) {
            print STDOUT ("O" x 65536);
            print STDERR ("E" x 65536);
        }
        """
        let start = Date()
        var thrown: Error?
        let done = DispatchSemaphore(value: 0)
        DispatchQueue.global().async {
            defer { done.signal() }
            do {
                _ = try SystemCommandRunner().run(
                    executable: URL(fileURLWithPath: "/usr/bin/perl"),
                    arguments: ["-e", script, pidFile],
                    stdin: nil,
                    environment: ["PATH": "/usr/bin:/bin"],
                    deadline: 0.2
                )
            } catch {
                thrown = error
            }
        }
        if done.wait(timeout: .now() + 10) == .timedOut {
            if let text = try? String(contentsOfFile: pidFile),
               let pid = Int32(text.trimmingCharacters(in: .whitespacesAndNewlines))
            {
                kill(pid, SIGKILL)
            }
            XCTFail("SystemCommandRunner did not stop at its deadline under continuous output")
            return
        }
        XCTAssertEqual(thrown as? CommandTimeoutError, CommandTimeoutError(seconds: 0.2))
        XCTAssertLessThan(Date().timeIntervalSince(start), 5)
    }

    func testPassesStdinToTheChild() throws {
        let runner = SystemCommandRunner()
        let result = try runner.run(
            executable: URL(fileURLWithPath: "/bin/cat"),
            arguments: [],
            stdin: "hello\n",
            environment: ["PATH": "/usr/bin:/bin"]
        )
        XCTAssertEqual(result.stdout, "hello\n")
        XCTAssertEqual(result.exitCode, 0)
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
            fileExists: fileExists,
            isExecutable: { _ in true },
            isRegularFile: { _ in true }
        )
        XCTAssertEqual(found?.path, "/Users/ada/.local/bin/aoe")

        let executable = BinaryLocator.locate(
            bundleURL: bundle,
            homeDirectory: home,
            pathEnvironment: "/usr/bin",
            fileExists: fileExists,
            isExecutable: { $0 != "/Users/ada/.local/bin/aoe" },
            isRegularFile: { _ in true }
        )
        XCTAssertEqual(executable?.path, "/usr/local/bin/aoe")

        let bundled = BinaryLocator.locate(
            bundleURL: bundle,
            homeDirectory: home,
            pathEnvironment: "/usr/bin",
            fileExists: { $0 == "/Applications/Agent of Empires.app/Contents/MacOS/aoe" },
            isExecutable: { _ in true },
            isRegularFile: { _ in true }
        )
        XCTAssertEqual(
            bundled?.path,
            "/Applications/Agent of Empires.app/Contents/MacOS/aoe"
        )

        // A searchable directory named aoe must not shadow a real executable.
        let regular = BinaryLocator.locate(
            tool: "aoe",
            extraDirectories: ["/tmp/bin"],
            pathEnvironment: "",
            fileExists: { _ in true },
            isExecutable: { _ in true },
            isRegularFile: { $0 == "/tmp/bin/aoe" ? false : true }
        )
        XCTAssertNil(regular)
    }

    func testTailnetIsUsableOnlyWhenTheTailscaleBackendRuns() {
        let runner = FakeRunner()
        runner.handler = { _ in
            CommandResult(stdout: "{\"BackendState\":\"Stopped\"}", stderr: "", exitCode: 0)
        }
        XCTAssertFalse(Tailscale.isUsable(
            pathEnvironment: "",
            fileExists: { $0 == "/opt/homebrew/bin/tailscale" },
            isExecutable: { _ in true },
            runner: runner
        ))
        runner.handler = { _ in
            CommandResult(stdout: "{\"BackendState\":\"Running\"}", stderr: "", exitCode: 0)
        }
        XCTAssertTrue(Tailscale.isUsable(
            pathEnvironment: "",
            fileExists: { $0 == "/opt/homebrew/bin/tailscale" },
            isExecutable: { _ in true },
            runner: runner
        ))
    }

    func testTailscaleProbePassesADeadlineAndTimeoutIsUnusable() {
        let runner = FakeRunner()
        runner.handler = { _ in
            CommandResult(stdout: "{\"BackendState\":\"Running\"}", stderr: "", exitCode: 0)
        }
        XCTAssertTrue(Tailscale.isUsable(
            pathEnvironment: "",
            fileExists: { $0 == "/opt/homebrew/bin/tailscale" },
            isExecutable: { _ in true },
            runner: runner
        ))
        XCTAssertEqual(runner.deadlines, [Tailscale.probeDeadline])

        runner.handler = { _ in throw CommandTimeoutError(seconds: Tailscale.probeDeadline) }
        XCTAssertFalse(Tailscale.isUsable(
            pathEnvironment: "",
            fileExists: { $0 == "/opt/homebrew/bin/tailscale" },
            isExecutable: { _ in true },
            runner: runner
        ))
    }

    func testSystemRunnerStopsACommandAtItsDeadline() {
        let start = Date()
        XCTAssertThrowsError(try SystemCommandRunner().run(
            executable: URL(fileURLWithPath: "/bin/sleep"),
            arguments: ["10"],
            stdin: nil,
            environment: nil,
            deadline: 0.2
        )) { error in
            XCTAssertEqual(error as? CommandTimeoutError, CommandTimeoutError(seconds: 0.2))
        }
        XCTAssertLessThan(Date().timeIntervalSince(start), 5)
    }

    func testTailscaleAndLoginItemDetection() {
        XCTAssertTrue(Tailscale.isInstalled(
            pathEnvironment: "",
            fileExists: { $0 == "/opt/homebrew/bin/tailscale" },
            isExecutable: { _ in true }
        ))
        XCTAssertFalse(Tailscale.isInstalled(
            pathEnvironment: "",
            fileExists: { $0 == "/opt/homebrew/bin/tailscale" },
            isExecutable: { _ in false }
        ))
        XCTAssertFalse(Tailscale.isInstalled(
            pathEnvironment: "",
            fileExists: { $0 == "/Applications/Tailscale.app/Contents/MacOS/Tailscale" },
            isExecutable: { _ in true }
        ))
        XCTAssertFalse(Tailscale.isInstalled(
            pathEnvironment: "",
            fileExists: { _ in false },
            isExecutable: { _ in true }
        ))
        XCTAssertTrue(Tailscale.appInstalled(fileExists: { $0 == "/Applications/Tailscale.app" }))
        XCTAssertEqual(LoginItemMapping.map(.enabled), .enabled)
        XCTAssertEqual(LoginItemMapping.map(.notRegistered), .notRegistered)
        XCTAssertEqual(LoginItemMapping.map(.requiresApproval), .requiresApproval)
        XCTAssertEqual(LoginItemMapping.map(.notFound), .notFound)
    }

}
