import AppKit
import Foundation
import SwiftUI

@MainActor
public final class AppModel: ObservableObject {
    @Published public private(set) var status: DaemonStatus = .stopped
    @Published public private(set) var version: String?
    @Published public private(set) var message: String?
    @Published public private(set) var probeError: String?
    @Published public private(set) var serviceNotice: String?
    @Published public private(set) var busy = false
    @Published public private(set) var loginItemState: LoginItemState = .notRegistered
    @Published public private(set) var binaryPath: String?
    @Published public private(set) var onboarding: OnboardingState?
    @Published public private(set) var onboardingBusy = false

    private let controller: DaemonController?
    private let loginItem: LoginItemControlling
    private let probe = OnboardingProbe()
    private let tailnetProbe: @Sendable () -> Bool
    private var timer: Timer?
    private var monitoringWindows = 0
    private var didAutoStart = false
    private var refreshing = false
    private var onboardingRefreshing = false
    private var onboardingNeedsRefresh = false
    private var statusGeneration = 0
    private var lifecycleGeneration = 0

    public init(
        controller: DaemonController? = nil,
        loginItem: LoginItemControlling = SystemLoginItem(),
        tailnetProbe: @escaping @Sendable () -> Bool = { Tailscale.isUsable() }
    ) {
        self.tailnetProbe = tailnetProbe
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

    public var binaryMissing: Bool {
        controller == nil
    }

    public func startMonitoring() {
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

    public func stopMonitoring() {
        monitoringWindows = max(0, monitoringWindows - 1)
        guard monitoringWindows == 0 else { return }
        timer?.invalidate()
        timer = nil
    }

    public func refresh() {
        guard let controller, !busy, !refreshing else { return }
        refreshing = true
        let generation = lifecycleGeneration
        Task { @MainActor [weak self] in
            let result: Result<(DaemonStatus, String?), Error> = await Task.detached(
                priority: .utility
            ) {
                do {
                    return .success((try controller.status(), try? controller.version()))
                } catch {
                    return .failure(error)
                }
            }.value
            guard let self else { return }
            self.refreshing = false
            guard generation == self.lifecycleGeneration else { return }
            switch result {
            case .success(let (status, version)):
                let changed = self.status != status
                self.status = status
                if changed { self.statusGeneration += 1 }
                if let version { self.version = version }
                self.probeError = nil
                if status.running {
                    self.serviceNotice = nil
                }
            case .failure(let error):
                let changed = self.status != .unknown
                self.status = .unknown
                if changed { self.statusGeneration += 1 }
                self.probeError = error.localizedDescription
            }
            self.refreshOnboarding()
        }
    }

    public func startDaemon() {
        let tailnetProbe = tailnetProbe
        perform { controller in
            let status = try controller.start(tailnetProbe: tailnetProbe)
            return (status, try? controller.version())
        }
    }

    public func stopDaemon() {
        perform { controller in
            try controller.stop()
            return (try controller.status(), try? controller.version())
        }
    }

    public func restartDaemon() {
        let tailnetProbe = tailnetProbe
        perform { controller in
            let status = try controller.restart(tailnetProbe: tailnetProbe)
            return (status, try? controller.version())
        }
    }

    public func setLoginItem(_ enabled: Bool) {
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
    public func refreshLoginItemState() {
        loginItemState = loginItem.state
    }

    private func perform(
        _ action: @escaping @Sendable (DaemonController) throws -> (DaemonStatus, String?)
    ) {
        guard let controller, !busy else { return }
        busy = true
        message = nil
        lifecycleGeneration += 1
        Task { @MainActor [weak self] in
            let result: Result<(DaemonStatus, String?), Error> = await Task.detached(
                priority: .userInitiated
            ) {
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
                if self.status != status {
                    self.status = status
                    self.statusGeneration += 1
                }
                if let version { self.version = version }
                self.probeError = nil
                if status.running {
                    self.serviceNotice = nil
                }
                self.refreshOnboarding()
            case .failure(let error):
                let text = error.localizedDescription
                if case DaemonControllerError.statusUnavailable = error {
                    if self.status != .unknown {
                        self.status = .unknown
                        self.statusGeneration += 1
                    }
                    self.probeError = text
                } else if text.contains("login service is installed") {
                    self.serviceNotice = text
                } else {
                    self.message = text
                }
                self.refreshOnboarding()
            }
        }
    }

    public func refreshOnboarding() {
        if onboardingRefreshing {
            onboardingNeedsRefresh = true
            return
        }
        onboardingRefreshing = true
        let probe = self.probe
        let daemonStatus = self.status
        let generation = statusGeneration
        Task { @MainActor [weak self] in
            let probeState = await Task.detached(priority: .utility) {
                probe.inspect(daemonStatus: daemonStatus)
            }.value
            guard let self else { return }
            self.onboardingRefreshing = false
            if generation != self.statusGeneration {
                self.onboardingNeedsRefresh = false
                self.refreshOnboarding()
                return
            }
            self.onboarding = probeState
            if self.onboardingNeedsRefresh {
                self.onboardingNeedsRefresh = false
                self.refreshOnboarding()
            }
        }
    }

    public func performOnboardingAction(_ action: OnboardingAction) {
        switch action {
        case .installTmuxWithHomebrew:
            installTmux()
        case .openURL(let string):
            if let url = URL(string: string) {
                NSWorkspace.shared.open(url)
            }
        case .openApplication(let path):
            let url = URL(fileURLWithPath: path)
            if FileManager.default.fileExists(atPath: url.path) {
                NSWorkspace.shared.open(url)
            } else {
                message = "Could not find \(url.lastPathComponent). Open it yourself, then check again."
            }
        case .openAgentSignIn(_, let command):
            if let error = TerminalLauncher.run(command: command) {
                message = error
            }
        case .restartDaemon:
            restartDaemon()
        case .retry:
            refreshOnboarding()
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
