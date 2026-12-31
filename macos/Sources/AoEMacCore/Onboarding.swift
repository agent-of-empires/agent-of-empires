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

/// One agent CLI the checklist looks for.
public struct AgentCandidate: Equatable, Sendable {
    public let id: String
    public let displayName: String
    public let command: String
    public let credentialPaths: [String]
    public let keychainService: String?
    public let signInCommand: String

    public init(
        id: String,
        displayName: String,
        command: String,
        credentialPaths: [String],
        keychainService: String? = nil,
        signInCommand: String
    ) {
        self.id = id
        self.displayName = displayName
        self.command = command
        self.credentialPaths = credentialPaths
        self.keychainService = keychainService
        self.signInCommand = signInCommand
    }
}

public enum OnboardingAgents {
    public static let candidates: [AgentCandidate] = [
        AgentCandidate(
            id: "claude",
            displayName: "Claude Code",
            command: "claude",
            credentialPaths: [".claude/.credentials.json"],
            keychainService: "Claude Code-credentials",
            signInCommand: "claude"
        ),
        AgentCandidate(
            id: "codex",
            displayName: "Codex",
            command: "codex",
            credentialPaths: [".codex/auth.json"],
            signInCommand: "codex login"
        ),
        AgentCandidate(
            id: "opencode",
            displayName: "OpenCode",
            command: "opencode",
            credentialPaths: [
                ".local/share/opencode/auth.json",
                ".config/opencode/auth.json",
            ],
            signInCommand: "opencode auth login"
        ),
        AgentCandidate(
            id: "omp",
            displayName: "OMP",
            command: "omp",
            credentialPaths: [".omp/auth.json", ".config/omp/auth.json"],
            signInCommand: "omp"
        ),
        AgentCandidate(
            id: "pi",
            displayName: "Pi",
            command: "pi",
            credentialPaths: [".pi/auth.json"],
            signInCommand: "pi"
        ),
        AgentCandidate(
            id: "gemini",
            displayName: "Gemini CLI",
            command: "gemini",
            credentialPaths: [".gemini/oauth_creds.json"],
            signInCommand: "gemini"
        ),
    ]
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

    public init(
        runner: CommandRunning = SystemCommandRunner(),
        bundleURL: URL? = Bundle.main.bundleURL,
        homeDirectory: URL = FileManager.default.homeDirectoryForCurrentUser,
        pathEnvironment: String? = ProcessInfo.processInfo.environment["PATH"],
        fileExists: @escaping (String) -> Bool = FileManager.default.fileExists(atPath:),
        keychainHas: @escaping (String) -> Bool = KeychainPresence.hasGenericPassword
    ) {
        self.runner = runner
        self.bundleURL = bundleURL
        self.homeDirectory = homeDirectory
        self.pathEnvironment = pathEnvironment
        self.fileExists = fileExists
        self.keychainHas = keychainHas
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
        let installed = OnboardingAgents.candidates.filter { locate($0.command) != nil }
        let signedIn = installed.filter { isSignedIn($0) }
        if !signedIn.isEmpty {
            let names = signedIn.map(\.displayName).joined(separator: ", ")
            return OnboardingItem(
                id: "agent",
                title: "Agent CLI",
                detail: "\(names) \(signedIn.count == 1 ? "is" : "are") signed in.",
                status: .ready
            )
        }
        if let first = installed.first {
            return OnboardingItem(
                id: "agent",
                title: "Agent CLI",
                detail: "\(first.displayName) is installed but not signed in yet.",
                status: .needsSetup,
                actionTitle: "Sign in",
                action: .openAgentSignIn(agent: first.displayName, command: first.signInCommand)
            )
        }
        return OnboardingItem(
            id: "agent",
            title: "Agent CLI",
            detail: "Install Claude Code, Codex, OpenCode or OMP, then sign in here.",
            status: .needsSetup
        )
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
        let cli = Tailscale.cliPath(
            homeDirectory: homeDirectory,
            pathEnvironment: pathEnvironment,
            fileExists: fileExists
        )
        guard let cli else {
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
            return OnboardingItem(
                id: "tailscale",
                title: title,
                detail: "Open Tailscale and sign in.",
                status: .needsSetup,
                actionTitle: "Open Tailscale",
                action: .openApplication("Tailscale")
            )
        case .unknown:
            return OnboardingItem(
                id: "tailscale",
                title: title,
                detail: "Could not check Tailscale. Open Tailscale and sign in.",
                status: .needsSetup,
                actionTitle: "Open Tailscale",
                action: .openApplication("Tailscale")
            )
        case .notInstalled:
            return OnboardingItem(
                id: "tailscale",
                title: title,
                detail: "Install Tailscale so your phone can reach this Mac.",
                status: .needsSetup,
                actionTitle: "Get Tailscale",
                action: .openURL("https://tailscale.com/download/mac")
            )
        }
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
