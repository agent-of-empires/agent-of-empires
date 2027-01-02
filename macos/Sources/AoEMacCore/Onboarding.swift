import Foundation
import Security

/// The three things a new Mac needs before a phone can use it.
public enum OnboardingStatus: String, Equatable, Sendable {
    case ready
    case needsSetup
    case unknown
}

public enum OnboardingAction: Equatable, Sendable {
    case installTmuxWithHomebrew
    case openURL(String)
    case openApplication(String)
    case openAgentSignIn(agent: String, command: String)
    case restartDaemon
    case retry
}

public struct OnboardingItem: Equatable, Sendable {
    public let id: String
    public let title: String
    public let detail: String
    public let status: OnboardingStatus
    public let actionTitle: String?
    public let action: OnboardingAction?

    public init(
        id: String,
        title: String,
        detail: String,
        status: OnboardingStatus,
        actionTitle: String? = nil,
        action: OnboardingAction? = nil
    ) {
        self.id = id
        self.title = title
        self.detail = detail
        self.status = status
        self.actionTitle = actionTitle
        self.action = action
    }
}

public struct OnboardingState: Equatable, Sendable {
    public let tmux: OnboardingItem
    public let agent: OnboardingItem
    public let tailscale: OnboardingItem

    public init(tmux: OnboardingItem, agent: OnboardingItem, tailscale: OnboardingItem) {
        self.tmux = tmux
        self.agent = agent
        self.tailscale = tailscale
    }

    public var items: [OnboardingItem] {
        [tmux, agent, tailscale]
    }

    public var allReady: Bool {
        items.allSatisfy { $0.status == .ready }
    }
}

/// One agent CLI the checklist looks for, from `aoe agents --json`.
public struct AgentCandidate: Equatable, Sendable, Decodable {
    public let id: String
    public let displayName: String
    public let command: String
    public let executable: String?
    public let installHint: String?
    public let signInCommand: String
    public let signInArgv: [String]
    public let credentialPaths: [String]
    public let keychainService: String?
    /// The default credential path is not exhaustive (keyring or an env override),
    /// so a missing file does not prove the Agent is signed out.
    public let authStateMayBeElsewhere: Bool

    enum CodingKeys: String, CodingKey {
        case id
        case displayName = "display_name"
        case command
        case executable
        case installHint = "install_hint"
        case signInCommand = "sign_in_command"
        case signInArgv = "sign_in_argv"
        case credentialPaths = "credential_paths"
        case keychainService = "keychain_service"
        case authStateMayBeElsewhere = "auth_state_may_be_elsewhere"
    }

    public init(
        id: String,
        displayName: String,
        command: String,
        executable: String? = nil,
        installHint: String? = nil,
        signInCommand: String,
        signInArgv: [String] = [],
        credentialPaths: [String],
        keychainService: String? = nil,
        authStateMayBeElsewhere: Bool = false
    ) {
        self.id = id
        self.displayName = displayName
        self.command = command
        self.executable = executable
        self.installHint = installHint
        self.signInCommand = signInCommand
        self.signInArgv = signInArgv
        self.credentialPaths = credentialPaths
        self.keychainService = keychainService
        self.authStateMayBeElsewhere = authStateMayBeElsewhere
    }

    public init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        id = try container.decode(String.self, forKey: .id)
        displayName = try container.decode(String.self, forKey: .displayName)
        command = try container.decode(String.self, forKey: .command)
        executable = try container.decodeIfPresent(String.self, forKey: .executable)
        installHint = try container.decodeIfPresent(String.self, forKey: .installHint)
        signInCommand = try container.decode(String.self, forKey: .signInCommand)
        signInArgv = try container.decodeIfPresent([String].self, forKey: .signInArgv) ?? []
        credentialPaths = try container.decodeIfPresent([String].self, forKey: .credentialPaths) ?? []
        keychainService = try container.decodeIfPresent(String.self, forKey: .keychainService)
        authStateMayBeElsewhere = try container.decodeIfPresent(
            Bool.self,
            forKey: .authStateMayBeElsewhere
        ) ?? false
    }
}

public enum TailscaleState: Equatable, Sendable {
    case notInstalled
    case connected(address: String?)
    case needsLogin
    case needsMachineAuth
    case unknown
}

public enum TailscaleStatusParser {
    public static func parse(_ output: String) -> TailscaleState {
        guard
            let data = output.data(using: .utf8),
            let object = try? JSONSerialization.jsonObject(with: data) as? [String: Any]
        else {
            return .unknown
        }
        let state = object["BackendState"] as? String
        switch state {
        case "Running":
            let selfNode = object["Self"] as? [String: Any]
            let dns = (selfNode?["DNSName"] as? String)?
                .trimmingCharacters(in: CharacterSet(charactersIn: "."))
            return .connected(address: dns?.isEmpty == false ? dns : nil)
        case "NeedsMachineAuth":
            return .needsMachineAuth
        case "NeedsLogin", "Stopped", "NoState":
            return .needsLogin
        default:
            return .unknown
        }
    }
}

public enum KeychainPresence {
    public static func hasGenericPassword(service: String) -> Bool {
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecMatchLimit as String: kSecMatchLimitOne,
        ]
        return SecItemCopyMatching(query as CFDictionary, nil) == errSecSuccess
    }
}

/// Detects tmux, a signed-in agent CLI and Tailscale for the checklist.
public struct OnboardingProbe: @unchecked Sendable {
    private let runner: CommandRunning
    private let bundleURL: URL?
    private let homeDirectory: URL
    private let pathEnvironment: String?
    private let fileExists: (String) -> Bool
    private let isExecutable: (String) -> Bool
    private let isRegularFile: (String) -> Bool
    private let fileContents: (String) -> Data?
    private let keychainHas: (String) -> Bool
    private let declaredAgents: [AgentCandidate]?

    public init(
        runner: CommandRunning = SystemCommandRunner(),
        bundleURL: URL? = Bundle.main.bundleURL,
        homeDirectory: URL = FileManager.default.homeDirectoryForCurrentUser,
        pathEnvironment: String? = ProcessInfo.processInfo.environment["PATH"],
        fileExists: @escaping (String) -> Bool = FileManager.default.fileExists(atPath:),
        isExecutable: @escaping (String) -> Bool = {
            FileManager.default.isExecutableFile(atPath: $0)
        },
        isRegularFile: @escaping (String) -> Bool = { path in
            var isDirectory: ObjCBool = false
            return FileManager.default.fileExists(atPath: path, isDirectory: &isDirectory)
                && !isDirectory.boolValue
        },
        fileContents: @escaping (String) -> Data? = { FileManager.default.contents(atPath: $0) },
        keychainHas: @escaping (String) -> Bool = KeychainPresence.hasGenericPassword,
        declaredAgents: [AgentCandidate]? = nil
    ) {
        self.runner = runner
        self.bundleURL = bundleURL
        self.homeDirectory = homeDirectory
        self.pathEnvironment = pathEnvironment
        self.fileExists = fileExists
        self.isExecutable = isExecutable
        self.isRegularFile = isRegularFile
        self.fileContents = fileContents
        self.keychainHas = keychainHas
        self.declaredAgents = declaredAgents
    }

    public func inspect(daemonStatus: DaemonStatus? = nil) -> OnboardingState {
        OnboardingState(
            tmux: tmuxItem(daemonStatus: daemonStatus),
            agent: agentItem(),
            tailscale: tailscaleItem(daemonStatus: daemonStatus)
        )
    }

    /// Matches the Daemon child `PATH` order in `ChildEnvironment.value`.
    private func extraDirectories() -> [String] {
        var directories = [
            "/opt/homebrew/bin",
            "/usr/local/bin",
            homeDirectory.appendingPathComponent(".local/bin").path,
            homeDirectory.appendingPathComponent(".opencode/bin").path,
        ]
        if let bundleURL {
            directories.append(
                bundleURL.appendingPathComponent("Contents/Resources/bin").path
            )
        }
        return directories
    }

    private func locate(_ tool: String, pathEnvironment override: String? = nil) -> URL? {
        let expanded: String
        if tool.hasPrefix("~/") {
            expanded = homeDirectory.appendingPathComponent(String(tool.dropFirst(2))).path
        } else {
            expanded = tool
        }
        if expanded.contains("/") {
            return fileExists(expanded) && isExecutable(expanded)
                ? URL(fileURLWithPath: expanded)
                : nil
        }
        // A declared PATH is authoritative: extra directories must not shadow
        // the Agent or sign-in helper that the declaration selects.
        return BinaryLocator.locate(
            tool: expanded,
            extraDirectories: override == nil ? extraDirectories() : [],
            pathEnvironment: override ?? pathEnvironment,
            fileExists: { self.fileExists($0) && self.isExecutable($0) },
            isExecutable: { _ in true },
            isRegularFile: self.isRegularFile
        )
    }

    /// Splits leading `KEY=VALUE` words from a declared command.
    private func splitAssignments(
        _ words: [String]
    ) -> (assignments: [(key: String, value: String)], words: [String]) {
        var assignments: [(key: String, value: String)] = []
        var index = 0
        while index < words.count {
            let parts = words[index].split(
                separator: "=",
                maxSplits: 1,
                omittingEmptySubsequences: false
            )
            guard parts.count == 2,
                  !parts[0].isEmpty,
                  parts[0].allSatisfy({ $0.isLetter || $0.isNumber || $0 == "_" }) else {
                break
            }
            assignments.append((String(parts[0]), String(parts[1])))
            index += 1
        }
        return (assignments, Array(words[index...]))
    }

    private func declaredWords(_ command: String) -> [String] {
        command.split(whereSeparator: { $0.isWhitespace }).map(String.init)
    }

    private func declaredPath(_ words: [String]) -> String? {
        splitAssignments(words).assignments.last(where: { $0.key == "PATH" })?.value
    }

    /// Resolves an Agent's executable with the declaration's own `PATH`.
    private func locateExecutable(_ candidate: AgentCandidate) -> URL? {
        locate(
            executableName(candidate),
            pathEnvironment: declaredPath(declaredWords(candidate.command))
        )
    }

    public func brewPath() -> URL? {
        locate("brew")
    }

    /// The app's own `aoe` binary, with the same precedence AppModel uses:
    /// bundled first, then installed copies.
    private func aoeBinary() -> URL? {
        BinaryLocator.locate(
            bundleURL: bundleURL,
            homeDirectory: homeDirectory,
            pathEnvironment: pathEnvironment,
            fileExists: fileExists,
            isExecutable: isExecutable,
            isRegularFile: isRegularFile
        ) ?? locate("aoe")
    }

    /// The `PATH` of a running Daemon, which may differ from the app's own.
    private func daemonPathEnvironment(pid: Int) -> String? {
        let result = try? runner.run(
            executable: URL(fileURLWithPath: "/bin/ps"),
            arguments: ["eww", "-p", "\(pid)"],
            stdin: nil,
            environment: ["PATH": "/bin:/usr/bin"],
            deadline: Self.probeDeadline
        )
        guard let result, result.exitCode == 0 else { return nil }
        for token in result.stdout.split(whereSeparator: { $0.isWhitespace }) {
            if token.hasPrefix("PATH=") {
                return String(token.dropFirst("PATH=".count))
            }
        }
        return nil
    }

    private func tmuxItem(daemonStatus: DaemonStatus?) -> OnboardingItem {
        let title = "tmux"
        // When attached to a running Daemon, only its own PATH decides whether
        // it can find tmux; the app's PATH and extra directories do not.
        var daemonPath: String?
        if let status = daemonStatus, status.running, let pid = status.pid {
            guard let path = daemonPathEnvironment(pid: pid) else {
                return OnboardingItem(
                    id: "tmux",
                    title: title,
                    detail: "Could not check whether the running Daemon can find tmux.",
                    status: .unknown,
                    actionTitle: "Retry",
                    action: .retry
                )
            }
            daemonPath = path
        }
        if let path = locate("tmux", pathEnvironment: daemonPath) {
            return OnboardingItem(
                id: "tmux",
                title: title,
                detail: "Found at \(path.path).",
                status: .ready
            )
        }
        if brewPath() != nil {
            return OnboardingItem(
                id: "tmux",
                title: title,
                detail: "tmux is needed to host Sessions.",
                status: .needsSetup,
                actionTitle: "Install with Homebrew",
                action: .installTmuxWithHomebrew
            )
        }
        return OnboardingItem(
            id: "tmux",
            title: title,
            detail: "tmux is needed to host Sessions. Install Homebrew or install tmux yourself.",
            status: .needsSetup,
            actionTitle: "Get tmux",
            action: .openURL("https://github.com/tmux/tmux/wiki")
        )
    }

    private enum AuthVerdict {
        case signedIn
        case signedOut
        case unknown
    }

    private func agentItem() -> OnboardingItem {
        let loaded: [AgentCandidate]
        if let declared = declaredAgents {
            loaded = declared
        } else if let live = loadDeclaredAgents() {
            loaded = live
        } else {
            return OnboardingItem(
                id: "agent",
                title: "Agent CLI",
                detail: "Could not read the supported Agent list from aoe. Update aoe or try again.",
                status: .unknown,
                actionTitle: "Retry",
                action: .retry
            )
        }
        let installed = loaded.compactMap { candidate -> (AgentCandidate, URL, AuthVerdict)? in
            guard let executable = locateExecutable(candidate) else { return nil }
            return (candidate, executable, authVerdict(candidate))
        }
        let signedIn = installed.filter { $0.2 == .signedIn }
        if !signedIn.isEmpty {
            let names = signedIn.map(\.0.displayName).joined(separator: ", ")
            return OnboardingItem(
                id: "agent",
                title: "Agent CLI",
                detail: "\(names) \(signedIn.count == 1 ? "is" : "are") signed in.",
                status: .ready
            )
        }
        if let (candidate, _, verdict) = installed.first {
            let detail: String
            switch verdict {
            case .unknown:
                detail = "\(candidate.displayName) is installed, but AoE could not verify whether it is signed in."
            case .signedOut:
                detail = "\(candidate.displayName) is installed but not signed in yet."
            case .signedIn:
                detail = "\(candidate.displayName) is signed in."
            }
            return OnboardingItem(
                id: "agent",
                title: "Agent CLI",
                detail: detail,
                status: verdict == .unknown ? .unknown : .needsSetup,
                actionTitle: "Sign in",
                action: .openAgentSignIn(
                    agent: candidate.displayName,
                    command: signInCommand(candidate)
                )
            )
        }
        return OnboardingItem(
            id: "agent",
            title: "Agent CLI",
            detail: "Install an Agent CLI and sign in, then check again.",
            status: .needsSetup,
            actionTitle: "Open setup guide",
            action: .openURL("https://docs.claude.com/en/docs/claude-code/setup")
        )
    }

    static let probeDeadline: TimeInterval = 5

    private func loadDeclaredAgents() -> [AgentCandidate]? {
        guard let aoe = aoeBinary() else { return nil }
        do {
            let result = try runner.run(
                executable: aoe,
                arguments: ["agents", "--json", "--internal-catalog"],
                stdin: nil,
                environment: ChildEnvironment.localValue(
                    current: ProcessInfo.processInfo.environment
                ),
                deadline: Self.probeDeadline
            )
            guard result.exitCode == 0,
                  let data = result.stdout.data(using: .utf8)
            else {
                return nil
            }
            return try JSONDecoder().decode([AgentCandidate].self, from: data)
        } catch {
            return nil
        }
    }

    private func executableName(_ candidate: AgentCandidate) -> String {
        if let executable = candidate.executable, !executable.isEmpty {
            return executable
        }
        let word = candidate.command.split(separator: " ")
            .map(String.init)
            .first(where: { !$0.contains("=") })
        return word ?? candidate.command
    }

    private func signInWords(_ candidate: AgentCandidate) -> [String] {
        if !candidate.signInArgv.isEmpty { return candidate.signInArgv }
        return candidate.signInCommand.split(separator: " ").map(String.init)
    }

    private func signInCommand(_ candidate: AgentCandidate) -> String {
        let words = signInWords(candidate)
        let (assignments, remaining) = splitAssignments(words)
        let prefix = assignments.map { "\($0.key)=\(shellQuote($0.value))" }
        let name = expandingHome(remaining.first ?? executableName(candidate))
        let args = remaining.dropFirst().map(expandingHome)
        let helperPath = declaredPath(words)
            ?? declaredPath(declaredWords(candidate.command))
        // Keep the declared helper name when it cannot be resolved: Terminal
        // then tries its own PATH, and a missing helper never runs the Agent.
        let commandWord = locate(name, pathEnvironment: helperPath)
            .map { shellQuote($0.path) } ?? shellQuote(name)
        var command = prefix + [commandWord]
        command.append(contentsOf: args.map(shellQuote))
        return command.joined(separator: " ")
    }

    /// Expands home-relative shell arguments before they are single-quoted, so
    /// a quoted declaration such as `"$HOME/.acme/config.json"` keeps its meaning.
    private func expandingHome(_ value: String) -> String {
        let home = homeDirectory.path
        var expanded = value
            .replacingOccurrences(of: "${HOME}", with: home)
            .replacingOccurrences(of: "$HOME", with: home)
        if expanded == "~" {
            expanded = home
        } else if expanded.hasPrefix("~/") {
            expanded = home + "/" + expanded.dropFirst(2)
        }
        return expanded
    }

    private func shellQuote(_ value: String) -> String {
        "'\(value.replacingOccurrences(of: "'", with: "'\\''"))'"
    }

    private func authVerdict(_ candidate: AgentCandidate) -> AuthVerdict {
        if let keychain = candidate.keychainService, keychainHas(keychain) {
            return .signedIn
        }
        if candidate.credentialPaths.isEmpty && candidate.keychainService == nil {
            return .unknown
        }
        var sawUnknown = false
        for relative in candidate.credentialPaths {
            let path = relative.hasPrefix("/")
                ? relative
                : homeDirectory.appendingPathComponent(relative).path
            guard fileExists(path) else {
                if candidate.authStateMayBeElsewhere {
                    sawUnknown = true
                }
                continue
            }
            guard let data = fileContents(path) else {
                sawUnknown = true
                continue
            }
            if let object = try? JSONSerialization.jsonObject(with: data) as? [String: Any] {
                if !object.isEmpty { return .signedIn }
            } else {
                sawUnknown = true
            }
        }
        return sawUnknown ? .unknown : .signedOut
    }

    private func tailscaleItem(daemonStatus: DaemonStatus?) -> OnboardingItem {
        let title = "Tailscale"
        let appPath = Tailscale.appPath(homeDirectory: homeDirectory, fileExists: fileExists)?.path
        guard let cli = locate("tailscale") else {
            if let appPath {
                return OnboardingItem(
                    id: "tailscale",
                    title: title,
                    detail: "Open Tailscale, then choose Settings > CLI integration > Install Now so the Daemon can use Tailscale.",
                    status: .needsSetup,
                    actionTitle: "Open Tailscale",
                    action: .openApplication(appPath)
                )
            }
            return OnboardingItem(
                id: "tailscale",
                title: title,
                detail: "Install Tailscale so your phone can reach this Mac.",
                status: .needsSetup,
                actionTitle: "Get Tailscale",
                action: .openURL("https://tailscale.com/download/mac")
            )
        }
        let state = statusState(cli: cli)
        switch state {
        case .connected(let address):
            return tailscaleConnectedItem(
                address: address,
                appPath: appPath,
                daemonStatus: daemonStatus
            )
        case .needsLogin:
            return tailscaleSignInItem(appPath: appPath, cli: cli)
        case .needsMachineAuth:
            return OnboardingItem(
                id: "tailscale",
                title: title,
                detail: "Signed in to Tailscale. A tailnet admin must approve this Mac before your phone can reach it.",
                status: .needsSetup,
                actionTitle: appPath != nil ? "Open Tailscale" : "Open admin console",
                action: appPath.map { .openApplication($0) }
                    ?? .openURL("https://login.tailscale.com/admin/machines")
            )
        case .unknown:
            return OnboardingItem(
                id: "tailscale",
                title: title,
                detail: "Could not check Tailscale. Make sure Tailscale is running, then try again.",
                status: .unknown,
                actionTitle: "Check again",
                action: .retry
            )
        case .notInstalled:
            return tailscaleSignInItem(appPath: appPath, cli: cli)
        }
    }

    private func tailscaleConnectedItem(
        address: String?,
        appPath: String?,
        daemonStatus: DaemonStatus?
    ) -> OnboardingItem {
        let title = "Tailscale"
        let connected = address.map { "Connected as \($0)." } ?? "Connected."
        guard let daemonStatus else {
            return OnboardingItem(
                id: "tailscale",
                title: title,
                detail: connected,
                status: .ready
            )
        }
        if daemonStatus.running {
            if let routeWarning = daemonStatus.warnings.first(where: {
                $0.contains("no longer routes to this dashboard")
            }) {
                return OnboardingItem(
                    id: "tailscale",
                    title: title,
                    detail: "\(connected) \(routeWarning)",
                    status: .needsSetup,
                    actionTitle: "Restart",
                    action: .restartDaemon
                )
            }
            let tailnetURL = daemonStatus.urls.first(where: {
                $0.label == "tailnet" || $0.label == "tailscale" || $0.url.contains(".ts.net")
            })?.url
            let tunnelURL = daemonStatus.urls.first(where: {
                let label = ($0.label ?? "").lowercased()
                return label == "tunnel" || label == "cloudflare"
                    || $0.url.contains(".trycloudflare.com")
            })?.url
            let mode = (daemonStatus.mode ?? "").lowercased()
            let remoteMode = mode.contains("tailnet") || mode.contains("tailscale")
                || mode.contains("funnel") || mode.contains("tunnel")
            if let url = tailnetURL ?? tunnelURL ?? (remoteMode ? daemonStatus.phoneURL : nil) {
                return OnboardingItem(
                    id: "tailscale",
                    title: title,
                    detail: "\(connected) Daemon reachable at \(url).",
                    status: .ready
                )
            }
            return OnboardingItem(
                id: "tailscale",
                title: title,
                detail: "\(connected) The Daemon is serving \(daemonStatus.mode ?? "local") mode, so your phone cannot reach it yet. Press Stop, then Start, to run it in tailnet mode. If the login service runs this Daemon, run `aoe service uninstall` first.",
                status: .needsSetup,
                actionTitle: "Check again",
                action: .retry
            )
        }
        if !daemonStatus.known {
            return OnboardingItem(
                id: "tailscale",
                title: title,
                detail: "\(connected) Could not check whether the Daemon is reachable from your tailnet.",
                status: .unknown,
                actionTitle: "Check again",
                action: .retry
            )
        }
        return OnboardingItem(
            id: "tailscale",
            title: title,
            detail: "\(connected) Press Start to run the Daemon in tailnet mode so your phone can reach this Mac.",
            status: .needsSetup,
            actionTitle: "Check again",
            action: .retry
        )
    }

    private func tailscaleSignInItem(appPath: String?, cli: URL) -> OnboardingItem {
        if let appPath {
            return OnboardingItem(
                id: "tailscale",
                title: "Tailscale",
                detail: "Open Tailscale and sign in.",
                status: .needsSetup,
                actionTitle: "Open Tailscale",
                action: .openApplication(appPath)
            )
        }
        return OnboardingItem(
            id: "tailscale",
            title: "Tailscale",
            detail: "Sign in to Tailscale from Terminal.",
            status: .needsSetup,
            actionTitle: "Sign in with Terminal",
            action: .openAgentSignIn(agent: "Tailscale", command: "\(shellQuote(cli.path)) up")
        )
    }

    private func statusState(cli: URL) -> TailscaleState {
        do {
            let result = try runner.run(
                executable: cli,
                arguments: ["status", "--json"],
                stdin: nil,
                environment: ChildEnvironment.value(
                    current: ProcessInfo.processInfo.environment
                ),
                deadline: Self.probeDeadline
            )
            guard result.exitCode == 0 else { return .unknown }
            return TailscaleStatusParser.parse(result.stdout)
        } catch {
            return .unknown
        }
    }
}
