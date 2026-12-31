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
    public let installHint: String?
    public let signInCommand: String
    public let credentialPaths: [String]
    public let keychainService: String?

    enum CodingKeys: String, CodingKey {
        case id
        case displayName = "display_name"
        case command
        case installHint = "install_hint"
        case signInCommand = "sign_in_command"
        case credentialPaths = "credential_paths"
        case keychainService = "keychain_service"
    }

    public init(
        id: String,
        displayName: String,
        command: String,
        installHint: String? = nil,
        signInCommand: String,
        credentialPaths: [String],
        keychainService: String? = nil
    ) {
        self.id = id
        self.displayName = displayName
        self.command = command
        self.installHint = installHint
        self.signInCommand = signInCommand
        self.credentialPaths = credentialPaths
        self.keychainService = keychainService
    }
}

public enum TailscaleState: Equatable, Sendable {
    case notInstalled
    case connected(address: String?)
    case needsLogin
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
        case "NeedsLogin", "NeedsMachineAuth", "Stopped", "NoState":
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
    private let keychainHas: (String) -> Bool
    private let declaredAgents: [AgentCandidate]?

    public init(
        runner: CommandRunning = SystemCommandRunner(),
        bundleURL: URL? = Bundle.main.bundleURL,
        homeDirectory: URL = FileManager.default.homeDirectoryForCurrentUser,
        pathEnvironment: String? = ProcessInfo.processInfo.environment["PATH"],
        fileExists: @escaping (String) -> Bool = FileManager.default.fileExists(atPath:),
        keychainHas: @escaping (String) -> Bool = KeychainPresence.hasGenericPassword,
        declaredAgents: [AgentCandidate]? = nil
    ) {
        self.runner = runner
        self.bundleURL = bundleURL
        self.homeDirectory = homeDirectory
        self.pathEnvironment = pathEnvironment
        self.fileExists = fileExists
        self.keychainHas = keychainHas
        self.declaredAgents = declaredAgents
    }

    public func inspect() -> OnboardingState {
        OnboardingState(
            tmux: tmuxItem(),
            agent: agentItem(),
            tailscale: tailscaleItem()
        )
    }

    private func extraDirectories() -> [String] {
        var directories = [
            homeDirectory.appendingPathComponent(".local/bin").path,
            "/opt/homebrew/bin",
            "/usr/local/bin",
        ]
        if let bundleURL {
            directories.insert(
                bundleURL.appendingPathComponent("Contents/Resources/bin").path,
                at: 0
            )
        }
        return directories
    }

    private func locate(_ tool: String) -> URL? {
        BinaryLocator.locate(
            tool: tool,
            extraDirectories: extraDirectories(),
            pathEnvironment: pathEnvironment,
            fileExists: fileExists
        )
    }

    public func brewPath() -> URL? {
        locate("brew")
    }

    private func tmuxItem() -> OnboardingItem {
        let title = "tmux"
        if let path = locate("tmux") {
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

    private func agentItem() -> OnboardingItem {
        let candidates = declaredAgents ?? loadDeclaredAgents()
        let installed = candidates.compactMap { candidate -> (AgentCandidate, URL)? in
            guard let executable = locate(candidate.command) else { return nil }
            return (candidate, executable)
        }
        let signedIn = installed.filter { isSignedIn($0.0) }
        if !signedIn.isEmpty {
            let names = signedIn.map(\.0.displayName).joined(separator: ", ")
            return OnboardingItem(
                id: "agent",
                title: "Agent CLI",
                detail: "\(names) \(signedIn.count == 1 ? "is" : "are") signed in.",
                status: .ready
            )
        }
        if let (candidate, executable) = installed.first {
            return OnboardingItem(
                id: "agent",
                title: "Agent CLI",
                detail: "\(candidate.displayName) is installed but not signed in yet.",
                status: .needsSetup,
                actionTitle: "Sign in",
                action: .openAgentSignIn(
                    agent: candidate.displayName,
                    command: signInCommand(candidate, executable: executable)
                )
            )
        }
        return OnboardingItem(
            id: "agent",
            title: "Agent CLI",
            detail: "Install an agent CLI, then sign in here.",
            status: .needsSetup,
            actionTitle: "Open setup guide",
            action: .openURL("https://www.agent-of-empires.com/docs/quick-start/")
        )
    }

    private func loadDeclaredAgents() -> [AgentCandidate] {
        guard let aoe = locate("aoe") else { return [] }
        do {
            let result = try runner.run(
                executable: aoe,
                arguments: ["agents", "--json"],
                stdin: nil,
                environment: ChildEnvironment.localValue(
                    current: ProcessInfo.processInfo.environment
                )
            )
            guard result.exitCode == 0,
                  let data = result.stdout.data(using: .utf8)
            else {
                return []
            }
            return try JSONDecoder().decode([AgentCandidate].self, from: data)
        } catch {
            return []
        }
    }

    private func signInCommand(_ candidate: AgentCandidate, executable: URL) -> String {
        let parts = candidate.signInCommand.split(separator: " ").map(String.init)
        let arguments = parts.dropFirst().joined(separator: " ")
        let quoted = shellQuote(executable.path)
        return arguments.isEmpty ? quoted : "\(quoted) \(arguments)"
    }

    private func shellQuote(_ value: String) -> String {
        "'\(value.replacingOccurrences(of: "'", with: "'\\''"))'"
    }

    private func isSignedIn(_ candidate: AgentCandidate) -> Bool {
        let hasFile = candidate.credentialPaths.contains { relative in
            fileExists(homeDirectory.appendingPathComponent(relative).path)
        }
        if hasFile { return true }
        if let service = candidate.keychainService, keychainHas(service) {
            return true
        }
        return false
    }

    private func tailscaleItem() -> OnboardingItem {
        let title = "Tailscale"
        let hasApp = Tailscale.appInstalled(
            homeDirectory: homeDirectory,
            fileExists: fileExists
        )
        let cli = Tailscale.cliPath(
            pathEnvironment: pathEnvironment,
            fileExists: fileExists
        )
        guard let cli else {
            if hasApp {
                return OnboardingItem(
                    id: "tailscale",
                    title: title,
                    detail: "Tailscale is installed, but its `tailscale` command is not on PATH.",
                    status: .needsSetup,
                    actionTitle: "Open Tailscale",
                    action: .openApplication("Tailscale")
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
            return OnboardingItem(
                id: "tailscale",
                title: title,
                detail: address.map { "Connected as \($0)." } ?? "Connected.",
                status: .ready
            )
        case .needsLogin:
            return tailscaleSignInItem(hasApp: hasApp, cli: cli)
        case .unknown:
            return OnboardingItem(
                id: "tailscale",
                title: title,
                detail: hasApp
                    ? "Could not check Tailscale. Open Tailscale and sign in."
                    : "Could not check Tailscale. Run `tailscale up` in Terminal.",
                status: .needsSetup,
                actionTitle: hasApp ? "Open Tailscale" : "Sign in with Terminal",
                action: hasApp
                    ? .openApplication("Tailscale")
                    : .openAgentSignIn(agent: "Tailscale", command: "\(shellQuote(cli.path)) up")
            )
        case .notInstalled:
            return tailscaleSignInItem(hasApp: hasApp, cli: cli)
        }
    }

    private func tailscaleSignInItem(hasApp: Bool, cli: URL) -> OnboardingItem {
        if hasApp {
            return OnboardingItem(
                id: "tailscale",
                title: "Tailscale",
                detail: "Open Tailscale and sign in.",
                status: .needsSetup,
                actionTitle: "Open Tailscale",
                action: .openApplication("Tailscale")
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
                )
            )
            guard result.exitCode == 0 else { return .needsLogin }
            return TailscaleStatusParser.parse(result.stdout)
        } catch {
            return .unknown
        }
    }
}
