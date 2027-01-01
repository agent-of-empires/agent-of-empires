import AppKit
import Foundation
import SwiftUI
import AoEMacCore

@MainActor
final class AppModel: ObservableObject {
    @Published private(set) var status: DaemonStatus = .stopped
    @Published private(set) var version: String?
    @Published private(set) var message: String?
    @Published private(set) var probeError: String?
    @Published private(set) var busy = false
    @Published private(set) var loginItemState: LoginItemState = .notRegistered
    @Published private(set) var binaryPath: String?
    @Published private(set) var onboarding: OnboardingState?
    @Published private(set) var onboardingBusy = false

    private let controller: DaemonController?
    private let loginItem: LoginItemControlling
    private let probe = OnboardingProbe()
    private var timer: Timer?
    private var monitoringWindows = 0
    private var didAutoStart = false
    private var refreshing = false
    private var onboardingRefreshing = false

    init(
        controller: DaemonController? = nil,
        loginItem: LoginItemControlling = SystemLoginItem()
    ) {
        if let controller {
            self.controller = controller
        } else {
            let bundleURL = Bundle.main.bundleURL
            let home = FileManager.default.homeDirectoryForCurrentUser
            let pathEnvironment = ProcessInfo.processInfo.environment["PATH"]
            if let binary = BinaryLocator.locate(
                bundleURL: bundleURL,
                homeDirectory: home,
                pathEnvironment: pathEnvironment
            ) {
                self.controller = DaemonController(
                    binary: binary,
                    vault: PassphraseVault(store: KeychainStore())
                )
            } else {
                self.controller = nil
            }
        }
        self.loginItem = loginItem
        self.binaryPath = self.controller?.binary.path
        self.loginItemState = loginItem.state
    }

    var binaryMissing: Bool {
        controller == nil
    }

    var tailnetAvailable: Bool {
        Tailscale.isInstalled()
    }

    func startMonitoring() {
        monitoringWindows += 1
        guard timer == nil else { return }
        refresh()
        refreshOnboarding()
        // Start or attach once on launch. Later timer ticks only read status,
        // so an explicit Stop stays stopped.
        if !didAutoStart {
            didAutoStart = true
            startDaemon()
        }
        timer = Timer.scheduledTimer(withTimeInterval: 3, repeats: true) { [weak self] _ in
            Task { @MainActor in
                self?.refresh()
            }
        }
    }

    func stopMonitoring() {
        monitoringWindows = max(0, monitoringWindows - 1)
        guard monitoringWindows == 0 else { return }
        timer?.invalidate()
        timer = nil
    }

    func refresh() {
        guard let controller, !busy, !refreshing else { return }
        refreshing = true
        Task.detached(priority: .utility) { [weak self] in
            let result: Result<(DaemonStatus, String?), Error>
            do {
                result = .success((try controller.status(), try? controller.version()))
            } catch {
                result = .failure(error)
            }
            await MainActor.run {
                guard let self else { return }
                self.refreshing = false
                switch result {
                case .success(let (status, version)):
                    self.status = status
                    self.version = version
                    self.probeError = nil
                case .failure(let error):
                    self.status = .unknown
                    self.probeError = error.localizedDescription
                }
            }.value
            guard let self else { return }
            self.refreshing = false
            switch result {
            case .success(let (status, version)):
                self.status = status
                self.version = version
            case .failure(let error):
                self.status = .stopped
                self.message = error.localizedDescription
            }
        }
    }

    func startDaemon() {
        let tailnet = tailnetAvailable
        perform { controller in
            let status = try controller.start(tailnet: tailnet)
            return (status, try? controller.version())
        }
    }

    func stopDaemon() {
        perform { controller in
            try controller.stop()
            return (try controller.status(), try? controller.version())
        }
    }

    func restartDaemon() {
        let tailnet = tailnetAvailable
        perform { controller in
            let status = try controller.restart(tailnet: tailnet)
            return (status, try? controller.version())
        }
    }

    func setLoginItem(_ enabled: Bool) {
        do {
            if enabled {
                try loginItem.register()
            } else {
                try loginItem.unregister()
            }
            message = nil
        } catch {
            message = "Could not change the login item. \(error.localizedDescription)"
        }
        loginItemState = loginItem.state
    }
    
    /// Refreshes the login-item state when the app becomes active.
    func refreshLoginItemState() {
        loginItemState = loginItem.state
    }

    private func perform(_ action: @escaping @Sendable (DaemonController) throws -> (DaemonStatus, String?)) {
        guard let controller, !busy else { return }
        busy = true
        message = nil
        Task { @MainActor [weak self] in
            let result = await Task.detached(priority: .userInitiated) { () -> Result<(DaemonStatus, String?), Error> in
                do {
                    return .success(try action(controller))
                } catch {
                    return .failure(error)
                }
            }.value
            guard let self else { return }
            self.busy = false
            switch result {
            case .success(let (status, version)):
                self.status = status
                if let version { self.version = version }
                self.refreshOnboarding()
            case .failure(let error):
                self.message = error.localizedDescription
            }
        }
    }

    func refreshOnboarding() {
        guard !onboardingRefreshing else { return }
        onboardingRefreshing = true
        let probe = self.probe
        Task { @MainActor [weak self] in
            let daemonRunning: Bool
            if let controller = self?.controller {
                daemonRunning = (try? controller.status())?.running ?? false
            } else {
                daemonRunning = false
            }
            let probeState = await Task.detached(priority: .utility) {
                probe.inspect()
            }.value
            guard let self else { return }
            // Readiness should only be reported after the Daemon can use the
            // dependency (tmux, Agent CLI, Tailscale). If the Daemon is not
            // running, no item can be considered ready.
            let adjustedState: OnboardingState
            if daemonRunning {
                adjustedState = probeState
            } else {
                adjustedState = OnboardingState(
                    tmux: OnboardingItem(
                        id: "tmux",
                        title: "tmux",
                        detail: "Daemon not running; tmux status pending.",
                        status: .needsSetup
                    ),
                    agent: OnboardingItem(
                        id: "agent",
                        title: "Agent CLI",
                        detail: "Daemon not running; Agent status pending.",
                        status: .needsSetup
                    ),
                    tailscale: OnboardingItem(
                        id: "tailscale",
                        title: "Tailscale",
                        detail: "Daemon not running; Tailscale status pending.",
                        status: .needsSetup
                    )
                )
            }
            self.onboarding = adjustedState
            self.onboardingRefreshing = false
        }
    }

    func performOnboardingAction(_ action: OnboardingAction) {
        switch action {
        case .installTmuxWithHomebrew:
            installTmux()
        case .openURL(let string):
            if let url = URL(string: string) {
                NSWorkspace.shared.open(url)
            }
        case .openApplication(let name):
            let url = URL(fileURLWithPath: "/Applications/\(name).app")
            if FileManager.default.fileExists(atPath: url.path) {
                NSWorkspace.shared.open(url)
            } else {
                message = "Could not find \(name) in Applications."
            }
        case .openAgentSignIn(_, let command):
            TerminalLauncher.run(command: command)
        }
    }

    private func installTmux() {
        guard let brew = probe.brewPath() else {
            message = "Homebrew was not found. Install tmux yourself, then refresh."
            return
        }
        onboardingBusy = true
        message = nil
        let environment = ChildEnvironment.value(current: ProcessInfo.processInfo.environment)
        Task { @MainActor [weak self] in
            let errorText = await Task.detached(priority: .userInitiated) { () -> String? in
                do {
                    let result = try SystemCommandRunner().run(
                        executable: brew,
                        arguments: ["install", "tmux"],
                        stdin: nil,
                        environment: environment
                    )
                    if result.exitCode == 0 { return nil }
                    let detail = result.stderr.trimmingCharacters(in: .whitespacesAndNewlines)
                    return detail.isEmpty
                        ? "Homebrew could not install tmux."
                        : "Homebrew could not install tmux. \(detail)"
                } catch {
                    return "Homebrew could not install tmux. \(error.localizedDescription)"
                }
            }.value
            guard let self else { return }
            self.onboardingBusy = false
            if let errorText { self.message = errorText }
            self.refreshOnboarding()
        }
    }
}
