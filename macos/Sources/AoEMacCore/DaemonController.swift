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
        // Start the clock before launch so a slow start consumes the same budget.
        let deadlineAt = deadline.map { DispatchTime.now() + $0 }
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
        if let stdin, let inPipe, let data = stdin.data(using: .utf8) {
            inPipe.fileHandleForWriting.write(data)
        }
        try? inPipe?.fileHandleForWriting.close()
        let outRead = outPipe.fileHandleForReading
        let errRead = errPipe.fileHandleForReading
        let outFD = outRead.fileDescriptor
        let errFD = errRead.fileDescriptor
        setNonBlocking(outFD)
        setNonBlocking(errFD)
        var outData = Data()
        var errData = Data()
        var outOpen = true
        var errOpen = true
        var timedOut = false
        var buffer = [UInt8](repeating: 0, count: 65536)
        while outOpen || errOpen || process.isRunning {
            // One clock sample decides both expiry and the poll timeout, so the
            // unsigned subtraction can never run past the deadline.
            let waitMilliseconds: Int32 = {
                let step: UInt64 = 10
                guard let deadlineAt else { return Int32(step) }
                let now = DispatchTime.now().uptimeNanoseconds
                let deadline = deadlineAt.uptimeNanoseconds
                guard now < deadline else { return 0 }
                return Int32(min(step, (deadline - now) / 1_000_000))
            }()
            if waitMilliseconds == 0 {
                timedOut = true
                break
            }
            if outOpen {
                outOpen = !drain(outFD, into: &outData, buffer: &buffer)
            }
            if errOpen {
                errOpen = !drain(errFD, into: &errData, buffer: &buffer)
            }
            if !outOpen && !errOpen && !process.isRunning {
                break
            }
            // Wait briefly for data or a child exit, but never past the deadline.
            var fds: [pollfd] = []
            if outOpen { fds.append(pollfd(fd: outFD, events: Int16(POLLIN), revents: 0)) }
            if errOpen { fds.append(pollfd(fd: errFD, events: Int16(POLLIN), revents: 0)) }
            if fds.isEmpty {
                Thread.sleep(forTimeInterval: 0.01)
            } else {
                _ = poll(&fds, nfds_t(fds.count), waitMilliseconds)
            }
        }
        let closePipes = {
            try? outRead.close()
            try? errRead.close()
        }
        if timedOut {
            if process.isRunning {
                process.terminate()
                let grace = DispatchTime.now() + 0.5
                while process.isRunning && DispatchTime.now() < grace {
                    Thread.sleep(forTimeInterval: 0.02)
                }
                if process.isRunning {
                    kill(process.processIdentifier, SIGKILL)
                }
            }
            closePipes()
            if process.isRunning {
                // Keep the reaping responsibility without holding the caller past
                // its deadline.
                DispatchQueue.global().async {
                    process.waitUntilExit()
                }
            } else {
                process.waitUntilExit()
            }
            throw CommandTimeoutError(seconds: deadline ?? 0)
        }
        process.waitUntilExit()
        closePipes()
        return CommandResult(
            stdout: String(decoding: outData, as: UTF8.self),
            stderr: String(decoding: errData, as: UTF8.self),
            exitCode: process.terminationStatus
        )
    }

    private func setNonBlocking(_ fd: Int32) {
        let flags = fcntl(fd, F_GETFL, 0)
        if flags >= 0 {
            _ = fcntl(fd, F_SETFL, flags | O_NONBLOCK)
        }
    }

    /// Reads up to `byteLimit` bytes, so continuous output cannot keep the
    /// probe past its deadline or starve the other pipe. Returns true at EOF or
    /// a closed fd.
    private func drain(
        _ fd: Int32,
        into data: inout Data,
        buffer: inout [UInt8],
        byteLimit: Int = 64 * 1024
    ) -> Bool {
        var remaining = byteLimit
        while remaining > 0 {
            let count = buffer.withUnsafeMutableBytes { bytes in
                read(fd, bytes.baseAddress, min(bytes.count, remaining))
            }
            if count > 0 {
                data.append(buffer, count: count)
                remaining -= count
                continue
            }
            if count == 0 {
                return true
            }
            if errno == EAGAIN || errno == EWOULDBLOCK {
                return false
            }
            if errno == EINTR {
                continue
            }
            return true
        }
        return false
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

    public func makePairingClient() -> PairingClient {
        PairingClient(binary: binary, runner: runner, environment: environment)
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
            if try serviceSupervised() {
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

    /// Whether a login service owns the shared Daemon lifecycle for this build.
    /// A failed or unreadable lookup refuses the stop instead of guessing.
    private func serviceSupervised() throws -> Bool {
        let result: CommandResult
        do {
            result = try run(["service", "status", "--json"], stdin: nil)
        } catch {
            throw DaemonControllerError.stopFailed(
                detail: "Could not check whether a login service manages the Daemon. The Daemon was left running. Try again."
            )
        }
        guard let data = result.stdout.data(using: .utf8),
              let object = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
              let supervised = object["supervised"] as? Bool
        else {
            throw DaemonControllerError.stopFailed(
                detail: "Could not check whether a login service manages the Daemon. The Daemon was left running. Check `aoe service status`, then try again."
            )
        }
        return supervised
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
