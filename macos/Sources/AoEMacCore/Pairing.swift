import Foundation

/// A one-time code the Daemon made to add a device.
public struct PairCode: Equatable, Sendable, Decodable {
    public let id: String
    public let code: String
    public let address: String
    public let link: String
    public let qrSvg: String?
    public let expiresInSecs: Int

    enum CodingKeys: String, CodingKey {
        case id, code, address, link
        case qrSvg = "qr_svg"
        case expiresInSecs = "expires_in_secs"
    }

    public init(
        id: String,
        code: String,
        address: String,
        link: String,
        qrSvg: String? = nil,
        expiresInSecs: Int
    ) {
        self.id = id
        self.code = code
        self.address = address
        self.link = link
        self.qrSvg = qrSvg
        self.expiresInSecs = expiresInSecs
    }
}

/// What the device that made a code sees of it.
public enum DeviceCodeState: Equatable, Sendable {
    case open(expiresInSecs: Int)
    case claimed(number: Int, device: String, ip: String, expiresInSecs: Int)
    case allowed
    case signedIn
    case tooManyGuesses
    case ended

    public init?(json: String) {
        guard
            let data = json.data(using: .utf8),
            let object = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
            let state = object["state"] as? String
        else {
            return nil
        }
        switch state {
        case "open":
            self = .open(expiresInSecs: object["expires_in_secs"] as? Int ?? 0)
        case "claimed":
            self = .claimed(
                number: object["number"] as? Int ?? 0,
                device: object["user_agent"] as? String ?? "",
                ip: object["ip"] as? String ?? "",
                expiresInSecs: object["expires_in_secs"] as? Int ?? 0
            )
        case "allowed":
            self = .allowed
        case "signed_in":
            self = .signedIn
        case "too_many_guesses":
            self = .tooManyGuesses
        case "ended":
            self = .ended
        default:
            return nil
        }
    }
}

public enum PairCloseOutcome: Equatable, Sendable {
    case closed
    case alreadyEnded
    case alreadyApproved(DeviceCodeState)
}

public enum PairingError: Error, LocalizedError, Equatable {
    case commandFailed(detail: String)
    case unexpectedAnswer
    case timedOut

    public var errorDescription: String? {
        switch self {
        case .commandFailed(let detail):
            return detail.isEmpty ? "Could not make a pairing code." : detail
        case .unexpectedAnswer:
            return "The Daemon answered with something this app did not understand."
        case .timedOut:
            return "The Daemon did not answer in time. The result is unknown; try again."
        }
    }
}

/// Talks to the Daemon's one-time code endpoints through `aoe pair`.
public struct PairingClient: Sendable {
    // Each CLI request times out after 10 seconds; `create` makes two requests.
    private static let requestDeadline: TimeInterval = 15
    private static let twoRequestDeadline: TimeInterval = 25

    private let binary: URL
    private let runner: CommandRunning
    private let environment: [String: String]

    public init(
        binary: URL,
        runner: CommandRunning = SystemCommandRunner(),
        environment: [String: String] = ChildEnvironment.localValue(
            current: ProcessInfo.processInfo.environment
        )
    ) {
        self.binary = binary
        self.runner = runner
        self.environment = environment
    }

    public func create() throws -> PairCode {
        let result = try call(["pair", "create", "--json"], deadline: Self.twoRequestDeadline)
        guard result.exitCode == 0 else {
            throw PairingError.commandFailed(detail: Self.detail(result))
        }
        guard
            let data = result.stdout.data(using: .utf8),
            let code = try? JSONDecoder().decode(PairCode.self, from: data)
        else {
            throw PairingError.unexpectedAnswer
        }
        return code
    }

    public func status(id: String) throws -> DeviceCodeState {
        let result = try call(["pair", "status", id, "--json"], deadline: Self.requestDeadline)
        guard result.exitCode == 0 else {
            throw PairingError.commandFailed(detail: Self.detail(result))
        }
        guard let state = DeviceCodeState(json: result.stdout) else {
            throw PairingError.unexpectedAnswer
        }
        return state
    }

    public func allow(id: String) throws {
        let result = try call(["pair", "allow", id, "--json"], deadline: Self.requestDeadline)
        guard result.exitCode == 0 else {
            throw PairingError.commandFailed(detail: Self.detail(result))
        }
    }

    public func close(id: String) throws -> PairCloseOutcome {
        let result = try call(["pair", "close", id, "--json"], deadline: Self.twoRequestDeadline)
        guard result.exitCode == 0 else {
            throw PairingError.commandFailed(detail: Self.detail(result))
        }
        guard
            let data = result.stdout.data(using: .utf8),
            let object = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
            let ok = object["ok"] as? Bool
        else {
            throw PairingError.unexpectedAnswer
        }
        if ok {
            switch object["state"] as? String {
            case "ended": return .alreadyEnded
            case "closed": return .closed
            default: throw PairingError.unexpectedAnswer
            }
        }
        switch object["state"] as? String {
        case "allowed": return .alreadyApproved(.allowed)
        case "signed_in": return .alreadyApproved(.signedIn)
        default: throw PairingError.unexpectedAnswer
        }
    }

    private func call(_ arguments: [String], deadline: TimeInterval) throws -> CommandResult {
        do {
            return try runner.run(
                executable: binary,
                arguments: arguments,
                stdin: nil,
                environment: environment,
                deadline: deadline
            )
        } catch is CommandTimeoutError {
            throw PairingError.timedOut
        } catch {
            throw PairingError.commandFailed(detail: error.localizedDescription)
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
