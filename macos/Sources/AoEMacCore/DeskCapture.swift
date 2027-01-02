import CryptoKit
import Foundation

/// A desk from the Desks plugin that the app can add an item to.
public struct Desk: Equatable, Sendable, Identifiable {
    public let id: String
    public let title: String

    public init(id: String, title: String) {
        self.id = id
        self.title = title
    }
}

/// Where the Desks plugin keeps its data.
public enum DeskPluginPaths {
    public static let pluginID = "agent-of-empires.desks"

    public static func dataDirectory(homeDirectory: URL) -> URL {
        homeDirectory.appendingPathComponent(".agent-of-empires/plugin-data/\(pluginID)")
    }
}

/// Reads the desks the Desks plugin has set up.
public enum DeskDirectory {
    public static func list(homeDirectory: URL) -> [Desk] {
        let directory = DeskPluginPaths.dataDirectory(homeDirectory: homeDirectory)
        guard
            let data = try? Data(contentsOf: directory.appendingPathComponent("registry.json")),
            let registry = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
            let ids = registry["ids"] as? [String]
        else {
            return []
        }
        return ids.compactMap { id in
            guard let definitionData = try? Data(
                contentsOf: directory.appendingPathComponent("\(id)/definition.json")
            ), let definition = try? JSONSerialization.jsonObject(with: definitionData) as? [String: Any] else {
                return nil
            }
            if definition["enabled"] as? Bool == false {
                return nil
            }
            let title = (definition["title"] as? String)?
                .trimmingCharacters(in: .whitespacesAndNewlines)
            return Desk(id: id, title: title?.isEmpty == false ? title! : id)
        }
    }
}

/// One item in the Dock menu: the desk it adds to and its menu title.
public struct DeskMenuItem: Equatable, Sendable {
    public let deskID: String
    public let title: String

    public init(deskID: String, title: String) {
        self.deskID = deskID
        self.title = title
    }
}

public enum DeskDockMenu {
    public static func items(for desks: [Desk]) -> [DeskMenuItem] {
        desks.map { DeskMenuItem(deskID: $0.id, title: "Add to \($0.title)…") }
    }
}

/// Builds the signed `desks.act` parameters the Desks plugin's terminal view
/// uses to add a question to a desk. The plugin treats a valid signature as
/// the user's own action and creates an item at stage "asked".
public enum DeskCaptureSigner {
    public static func call(deskID: String, text: String, at: Date, once: String) -> String? {
        let object: [String: Any] = [
            "params": ["method": "ask", "desk": deskID, "text": text],
            "at": at.timeIntervalSince1970,
            "once": once,
        ]
        guard
            let data = try? JSONSerialization.data(withJSONObject: object, options: [.sortedKeys]),
            let string = String(data: data, encoding: .utf8)
        else {
            return nil
        }
        return string
    }

    public static func sign(call: String, key: String) -> String {
        let mac = HMAC<SHA256>.authenticationCode(
            for: Data(call.utf8),
            using: SymmetricKey(data: Data(key.utf8))
        )
        return mac.map { String(format: "%02x", $0) }.joined()
    }
}

public enum DeskCaptureError: Error, LocalizedError, Equatable {
    case emptyText
    case pluginNotRunning
    case commandFailed(detail: String)
    case refused(String)
    case unexpectedAnswer

    public var errorDescription: String? {
        switch self {
        case .emptyText:
            return "Type what you want to add first."
        case .pluginNotRunning:
            return "The Desks plugin is not running yet. Start the Daemon, then try again."
        case .commandFailed(let detail):
            return detail.isEmpty ? "Could not add the item." : "Could not add the item. \(detail)"
        case .refused(let message):
            return message.isEmpty ? "The desk did not take that." : message
        case .unexpectedAnswer:
            return "The Desks plugin answered with something this app did not understand."
        }
    }
}

/// Adds an item to a desk through `aoe plugin call`.
public struct DeskCaptureClient: Sendable {
    private let binary: URL
    private let runner: CommandRunning
    private let environment: [String: String]
    private let dataDirectory: URL
    private let now: @Sendable () -> Date
    private let nonce: @Sendable () -> String

    public init(
        binary: URL,
        runner: CommandRunning = SystemCommandRunner(),
        environment: [String: String] = ChildEnvironment.localValue(
            current: ProcessInfo.processInfo.environment
        ),
        dataDirectory: URL,
        now: @escaping @Sendable () -> Date = { Date() },
        nonce: @escaping @Sendable () -> String = {
            UUID().uuidString.replacingOccurrences(of: "-", with: "").lowercased()
        }
    ) {
        self.binary = binary
        self.runner = runner
        self.environment = environment
        self.dataDirectory = dataDirectory
        self.now = now
        self.nonce = nonce
    }

    public func add(deskID: String, text: String) throws {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else {
            throw DeskCaptureError.emptyText
        }
        let keyURL = dataDirectory.appendingPathComponent("terminal.key")
        guard
            let keyData = try? Data(contentsOf: keyURL),
            let key = String(data: keyData, encoding: .utf8)?
                .trimmingCharacters(in: .whitespacesAndNewlines),
            !key.isEmpty,
            let call = DeskCaptureSigner.call(
                deskID: deskID,
                text: trimmed,
                at: now(),
                once: nonce()
            )
        else {
            throw DeskCaptureError.pluginNotRunning
        }
        let sign = DeskCaptureSigner.sign(call: call, key: key)
        guard
            let paramsData = try? JSONSerialization.data(
                withJSONObject: ["call": call, "sign": sign],
                options: [.sortedKeys]
            ),
            let params = String(data: paramsData, encoding: .utf8)
        else {
            throw DeskCaptureError.unexpectedAnswer
        }
        let result: CommandResult
        do {
            result = try runner.run(
                executable: binary,
                arguments: [
                    "plugin", "call", DeskPluginPaths.pluginID, "desks.act", "--params", params,
                ],
                stdin: nil,
                environment: environment
            )
        } catch {
            throw DeskCaptureError.commandFailed(detail: error.localizedDescription)
        }
        guard result.exitCode == 0 else {
            throw DeskCaptureError.commandFailed(detail: Self.detail(result))
        }
        guard
            let data = result.stdout.data(using: .utf8),
            let object = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
            let ok = object["ok"] as? Bool
        else {
            throw DeskCaptureError.unexpectedAnswer
        }
        guard ok else {
            let message = (object["error"] as? String)?
                .trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            throw DeskCaptureError.refused(message)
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
