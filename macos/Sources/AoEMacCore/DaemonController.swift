import Darwin
import Foundation

public struct CommandResult: Equatable, Sendable {
    public let stdout: String
    public let stderr: String
    public let exitCode: Int32

    public init(stdout: String, stderr: String, exitCode: Int32) {
        self.stdout = stdout
        self.stderr = stderr
        self.exitCode = exitCode
    }
}

/// The command did not finish before its deadline and was stopped.
public struct CommandTimeoutError: Error, Equatable, Sendable, LocalizedError {
    public let seconds: TimeInterval

    public init(seconds: TimeInterval) {
        self.seconds = seconds
    }

    public var errorDescription: String? {
        "The command did not finish in time."
    }
}

/// Runs the `aoe` executable. Tests pass a fake so no Daemon starts.
public protocol CommandRunning: Sendable {
    func run(
        executable: URL,
        arguments: [String],
        stdin: String?,
        environment: [String: String]?
    ) throws -> CommandResult
    /// Runs the command and stops it after `deadline` seconds.
    func run(
        executable: URL,
        arguments: [String],
        stdin: String?,
        environment: [String: String]?,
        deadline: TimeInterval
    ) throws -> CommandResult
}

public extension CommandRunning {
    /// Fakes that do not model a stall ignore the deadline.
    func run(
        executable: URL,
        arguments: [String],
        stdin: String?,
        environment: [String: String]?,
        deadline: TimeInterval
    ) throws -> CommandResult {
        try run(
            executable: executable,
            arguments: arguments,
            stdin: stdin,
            environment: environment
        )
    }
}

public struct SystemCommandRunner: CommandRunning {
    public init() {}

    public func run(
        executable: URL,
        arguments: [String],
        stdin: String?,
        environment: [String: String]?
    ) throws -> CommandResult {
        try execute(
            executable: executable,
            arguments: arguments,
            stdin: stdin,
            environment: environment,
            deadline: nil
        )
    }

    public func run(
        executable: URL,
        arguments: [String],
        stdin: String?,
        environment: [String: String]?,
        deadline: TimeInterval
    ) throws -> CommandResult {
        try execute(
            executable: executable,
            arguments: arguments,
            stdin: stdin,
            environment: environment,
            deadline: deadline
        )
    }

    private func execute(
        executable: URL,
        arguments: [String],
        stdin: String?,
        environment: [String: String]?,
        deadline: TimeInterval?
    ) throws -> CommandResult {
        let process = Process()
        process.executableURL = executable
        process.arguments = arguments
        if let environment {
            process.environment = environment
        }
        let outPipe = Pipe()
        let errPipe = Pipe()
        process.standardOutput = outPipe
        process.standardError = errPipe
        let inPipe: Pipe?
        if stdin != nil {
            inPipe = Pipe()
            process.standardInput = inPipe
        } else {
            inPipe = nil
            process.standardInput = FileHandle.nullDevice
        }
        try process.run()

        // Drain both streams concurrently so a child writing heavily to one
        // stream cannot fill that pipe's buffer and block before the other
        // stream is read to EOF.
        let outRead = outPipe.fileHandleForReading
        let errRead = errPipe.fileHandleForReading
        var outData = Data()
        var errData = Data()
        let drainQueue = DispatchQueue.global()
        let drainGroup = DispatchGroup()
        drainGroup.enter()
        drainQueue.async {
            outData = outRead.readDataToEndOfFile()
            drainGroup.leave()
        }
        drainGroup.enter()
        drainQueue.async {
            errData = errRead.readDataToEndOfFile()
            drainGroup.leave()
        }
        if let stdin, let inPipe, let data = stdin.data(using: .utf8) {
            inPipe.fileHandleForWriting.write(data)
        }
        try? inPipe?.fileHandleForWriting.close()
        let closePipes = {
            try? outRead.close()
            try? errRead.close()
        }
        if let deadline {
            let deadlineAt = DispatchTime.now() + deadline
            while process.isRunning && DispatchTime.now() < deadlineAt {
                Thread.sleep(forTimeInterval: 0.02)
            }
            if process.isRunning {
                process.terminate()
                let grace = Date().addingTimeInterval(0.5)
                while process.isRunning && Date() < grace {
                    Thread.sleep(forTimeInterval: 0.02)
                }
                if process.isRunning {
                    kill(process.processIdentifier, SIGKILL)
                }
                process.waitUntilExit()
                closePipes()
                _ = drainGroup.wait(timeout: .now() + 0.2)
                throw CommandTimeoutError(seconds: deadline)
            }
            process.waitUntilExit()
            // A descendant can keep the pipes open after the direct child exits.
            if drainGroup.wait(timeout: deadlineAt) == .timedOut {
                closePipes()
                _ = drainGroup.wait(timeout: .now() + 0.2)
                throw CommandTimeoutError(seconds: deadline)
            }
        } else {
            process.waitUntilExit()
            drainGroup.wait()
        }
        return CommandResult(
            stdout: String(decoding: outData, as: UTF8.self),
            stderr: String(decoding: errData, as: UTF8.self),
            exitCode: process.terminationStatus
        )
    }
}

public enum DaemonControllerError: Error, LocalizedError {
    case startFailed(detail: String)
    case stopFailed(detail: String)
    case restartFailed(detail: String)
    case statusUnavailable(detail: String)
    case commandFailed(program: String, detail: String)

    public var errorDescription: String? {
        switch self {
        case .startFailed(let detail):
            return detail.isEmpty
                ? "The Daemon did not start. Check the aoe log, then try again."
                : "The Daemon did not start. \(detail)"
        case .stopFailed(let detail):
            return detail.isEmpty
                ? "The Daemon did not stop. Try again."
                : "The Daemon did not stop. \(detail)"
        case .restartFailed(let detail):
            return detail.isEmpty
                ? "The Daemon did not restart. Try again."
                : "The Daemon did not restart. \(detail)"
        case .statusUnavailable(let detail):
            return detail.isEmpty
                ? "Could not read whether the Daemon is running."
                : "Could not read whether the Daemon is running. \(detail)"
        case .commandFailed(let program, let detail):
            return detail.isEmpty
                ? "Could not run \(program)."
                : "Could not run \(program). \(detail)"
        }
    }
}

/// Arguments for starting the local Daemon. The passphrase never appears in
/// argv: it goes over stdin through `--passphrase-stdin`.
public enum DaemonLaunch {
    public static func arguments(tailnet: Bool) -> [String] {
        var arguments = [
            "serve", "--no-open", "--attach-if-running", "--auth", "passphrase",
            "--passphrase-stdin",
        ]
        if tailnet {
            arguments.append("--tailnet")
        }
        return arguments
    }
}

/// Starts, stops and reads the local Daemon through the `aoe` CLI it bundles.
public final class DaemonController: @unchecked Sendable {
    public let binary: URL
    private let vault: PassphraseVault
    private let runner: CommandRunning
    private let environment: [String: String]
    private let startLock = NSLock()

    public init(
        binary: URL,
        vault: PassphraseVault,
        runner: CommandRunning = SystemCommandRunner(),
        environment: [String: String] = ChildEnvironment.localValue(
            current: ProcessInfo.processInfo.environment
        )
    ) {
        self.binary = binary
        self.vault = vault
        self.runner = runner
        self.environment = ChildEnvironment.localValue(current: environment)
    }

    /// Reads the Daemon's state without starting it. An existing Daemon that
    /// the CLI or TUI started is reported as running, so the app attaches to it.
    public func status() throws -> DaemonStatus {
        let result = try run(["serve", "--status"], stdin: nil)
        let parsed = DaemonStatusParser.parse(result.stdout + "\n" + result.stderr)
        guard parsed.running || parsed.known else {
            throw DaemonControllerError.statusUnavailable(detail: Self.detail(result))
        }
        return parsed
    }

    public func version() throws -> String? {
        let result = try run(["--version"], stdin: nil)
        guard result.exitCode == 0 else { return nil }
        return VersionParser.parse(result.stdout)
    }

    /// Starts the Daemon, or attaches to one that is already running.
    public func start(tailnet: Bool) throws -> DaemonStatus {
        try start(tailnetProbe: { tailnet })
    }

    /// Like `start(tailnet:)`, but the tailnet probe runs only when a fresh
    /// Daemon is launched, after the running check.
    public func start(tailnetProbe: @escaping @Sendable () -> Bool) throws -> DaemonStatus {
        // The CLI's --attach-if-running makes the decision under its lifecycle
        // lock: a Daemon started between this probe and the launch is attached
        // to unchanged instead of being given our authentication settings.
        try startLock.withLock {
            let current = try status()
            if current.running {
                return current
            }
            let passphrase = try vault.passphrase()
            let tailnet = tailnetProbe()
            let result = try run(DaemonLaunch.arguments(tailnet: tailnet), stdin: passphrase + "\n")
            guard result.exitCode == 0 else {
                throw DaemonControllerError.startFailed(detail: Self.detail(result))
            }
            let started = try status()
            guard started.running else {
                throw DaemonControllerError.startFailed(detail: Self.detail(result))
            }
            return started
        }
    }

    public func stop() throws {
        try startLock.withLock {
            let current = try status()
            guard current.running else { return }
            if serviceInstalled() {
                throw DaemonControllerError.stopFailed(
                    detail: "This Daemon is managed by the aoe login service. Check it with `aoe service status`, or remove it with `aoe service uninstall`."
                )
            }
            let result = try run(["serve", "--stop"], stdin: nil)
            guard result.exitCode == 0 else {
                throw DaemonControllerError.stopFailed(detail: Self.detail(result))
            }
        }
    }

    /// Whether a login service owns the Daemon lifecycle for this build. An
    /// older CLI without `service status` reports no installed service.
    private func serviceInstalled() -> Bool {
        guard let result = try? run(["service", "status", "--json"], stdin: nil),
              let data = result.stdout.data(using: .utf8),
              let object = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
              let installed = object["installed"] as? Bool
        else {
            return false
        }
        return installed
    }

    /// Restarts a running Daemon with its recorded launch options, or starts
    /// one when none is running.
    public func restart(tailnet: Bool) throws -> DaemonStatus {
        try restart(tailnetProbe: { tailnet })
    }

    /// Like `restart(tailnet:)`, but the tailnet probe runs only when no
    /// Daemon is running and this call must launch one.
    public func restart(tailnetProbe: @escaping @Sendable () -> Bool) throws -> DaemonStatus {
        let current = try status()
        guard current.running else {
            return try start(tailnetProbe: tailnetProbe)
        }
        let result = try run(["serve", "--restart"], stdin: nil)
        guard result.exitCode == 0 else {
            throw DaemonControllerError.restartFailed(detail: Self.detail(result))
        }
        let restarted = try status()
        guard restarted.running else {
            throw DaemonControllerError.restartFailed(detail: Self.detail(result))
        }
        return restarted
    }

    private func run(_ arguments: [String], stdin: String?) throws -> CommandResult {
        do {
            return try runner.run(
                executable: binary,
                arguments: arguments,
                stdin: stdin,
                environment: environment
            )
        } catch {
            throw DaemonControllerError.commandFailed(
                program: binary.path,
                detail: error.localizedDescription
            )
        }
    }

    private static func detail(_ result: CommandResult) -> String {
        let text = [result.stderr, result.stdout]
            .map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
            .first(where: { !$0.isEmpty }) ?? ""
        guard let line = text.split(separator: "\n").last.map(String.init) else {
            return ""
        }
        let cleaned = line.trimmingCharacters(in: .whitespaces)
        if cleaned.hasPrefix("Error: ") {
            return String(cleaned.dropFirst("Error: ".count))
        }
        return cleaned
    }
}
