import Foundation

/// One address a running Daemon advertises.
public struct DaemonURL: Equatable, Sendable {
    public let label: String?
    public let url: String

    public init(label: String?, url: String) {
        self.label = label
        self.url = url
    }
}

/// What the Mac app knows about the local Daemon.
public struct DaemonStatus: Equatable, Sendable {
    public var running: Bool
    public var pid: Int?
    /// Opaque token for one process incarnation of the Daemon; a PID alone can be reused.
    public var identity: String?
    public var mode: String?
    public var urls: [DaemonURL]
    public var logPath: String?
    public var warnings: [String]
    /// False when the status probe failed without saying whether a Daemon runs.
    public var known: Bool

    public init(
        running: Bool,
        pid: Int? = nil,
        identity: String? = nil,
        mode: String? = nil,
        urls: [DaemonURL] = [],
        logPath: String? = nil,
        warnings: [String] = [],
        known: Bool = true
    ) {
        self.running = running
        self.pid = pid
        self.identity = identity
        self.mode = mode
        self.urls = urls
        self.logPath = logPath
        self.warnings = warnings
        self.known = known
    }

    public static let stopped = DaemonStatus(running: false)
    public static let unknown = DaemonStatus(running: false, known: false)

    /// The address a phone or another device should use: the published tailnet
    /// or tunnel address first, else the first advertised address.
    public var primaryURL: String? {
        urls.first(where: { $0.label == "tailscale" || $0.label == "tailnet" })?.url
            ?? urls.first?.url
    }

    /// The address a phone can reach: the published tailnet or tunnel address
    /// first, else the first non-loopback address.
    public var phoneURL: String? {
        let reachable = urls.filter { !Self.isLoopback($0.url) }
        return reachable.first(where: { $0.label == "tailscale" || $0.label == "tailnet" })?.url
            ?? reachable.first?.url
    }

    private static func isLoopback(_ url: String) -> Bool {
        guard let host = URL(string: url)?.host?.lowercased() else { return false }
        return host == "localhost" || host == "127.0.0.1" || host == "::1"
    }
}

/// Reads the text `aoe serve --status` prints, as `print_local_status` writes it.
public enum DaemonStatusParser {
    public static func parse(_ output: String) -> DaemonStatus {
        var status = DaemonStatus.unknown
        for rawLine in output.split(separator: "\n", omittingEmptySubsequences: false) {
            let line = String(rawLine)
            if let pid = pid(from: line) {
                status.running = true
                status.known = true
                status.pid = pid
            } else if line.hasPrefix("Daemon: reachable") {
                status.running = true
                status.known = true
            } else if isNotRunning(line) {
                status = .stopped
            } else if let value = value(after: "Identity:", in: line), !value.isEmpty {
                status.identity = value
            } else if let value = value(after: "Mode:", in: line), !value.isEmpty {
                status.mode = value
            } else if let value = value(after: "URL:", in: line), !value.isEmpty {
                if value != "(serve.url missing)" {
                    status.urls.append(DaemonURL(label: nil, url: value))
                }
            } else if let value = value(after: "Log:", in: line), !value.isEmpty {
                status.logPath = value
            } else if let warning = warning(from: line) {
                status.warnings.append(warning)
            } else if line.hasPrefix(" ") || line.hasPrefix("\t") {
                let parts = line.split(maxSplits: 1, whereSeparator: { $0 == " " || $0 == "\t" })
                guard parts.count == 2 else { continue }
                let url = String(parts[1]).trimmingCharacters(in: .whitespaces)
                guard url.contains("://") else { continue }
                status.urls.append(DaemonURL(label: String(parts[0]), url: url))
            }
        }
        return status
    }

    private static func isNotRunning(_ line: String) -> Bool {
        let trimmed = line.trimmingCharacters(in: .whitespaces)
        let message = trimmed.hasPrefix("Error: ") ? String(trimmed.dropFirst(7)) : trimmed
        return message.hasPrefix("Daemon: not running")
    }

    private static func pid(from line: String) -> Int? {
        let prefix = "Daemon: running (PID "
        guard line.hasPrefix(prefix), line.hasSuffix(")") else { return nil }
        let digits = line.dropFirst(prefix.count).dropLast()
        return Int(digits)
    }

    private static func value(after key: String, in line: String) -> String? {
        guard line.hasPrefix(key) else { return nil }
        return line.dropFirst(key.count).trimmingCharacters(in: .whitespaces)
    }

    /// Returns a warning string from a status line like "Serve: ..." or "Funnel: ..."
    /// or nil if the line does not contain a recognized warning.
    private static func warning(from line: String) -> String? {
        let trimmed = line.trimmingCharacters(in: .whitespaces)
        if trimmed.hasPrefix("Serve: ") {
            return String(trimmed.dropFirst(7))
        }
        if trimmed.hasPrefix("Funnel: ") {
            return String(trimmed.dropFirst(8))
        }
        return nil
    }
}

/// Reads the version from `aoe --version` (`aoe 1.32.0`).
public enum VersionParser {
    public static func parse(_ output: String) -> String? {
        let line = output.split(separator: "\n").first.map(String.init) ?? output
        let token = line.split(whereSeparator: { $0 == " " || $0 == "\t" }).last.map(String.init)
        guard let token, !token.isEmpty else { return nil }
        return token
    }
}

/// Reads `aoe list --json --all` and says whether every session row is a
/// live row with a quiet runtime `status`. `error` is not proof of exit, and
/// an archived row may retain an active pane, so neither counts as idle.
public enum SessionIdleParser {
    private static let idleStates: Set<String> = ["idle", "stopped"]

    public static func isIdle(json: String) -> Bool {
        guard let data = json.data(using: .utf8),
              let rows = try? JSONSerialization.jsonObject(with: data) as? [[String: Any]]
        else {
            return false
        }
        return rows.allSatisfy { row in
            guard let state = row["state"] as? String, state.lowercased() == "live",
                  let status = row["status"] as? String
            else {
                return false
            }
            return idleStates.contains(status.lowercased())
        }
    }
}
