import AppKit
import Foundation
import SwiftUI
import AoEMacCore

@MainActor
final class AppModel: ObservableObject {
    @Published private(set) var status: DaemonStatus = .stopped
    @Published private(set) var version: String?
    @Published private(set) var message: String?
    @Published private(set) var busy = false
    @Published private(set) var loginItemState: LoginItemState = .notRegistered
    @Published private(set) var binaryPath: String?
    @Published private(set) var onboarding: OnboardingState?
    @Published private(set) var onboardingBusy = false
    @Published private(set) var pairing: PairingPhase = .idle

    private let controller: DaemonController?
    private let loginItem: LoginItemControlling
    private let probe = OnboardingProbe()
    private var timer: Timer?
    private var monitoringWindows = 0
    private var didAutoStart = false
    private var refreshing = false
    private var onboardingRefreshing = false
    private var pairingTask: Task<Void, Never>?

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
        Task { @MainActor [weak self] in
            let result = await Task.detached(priority: .utility) { () -> Result<(DaemonStatus, String?), Error> in
                do {
                    return .success((try controller.status(), try? controller.version()))
                } catch {
                    return .failure(error)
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
            let state = await Task.detached(priority: .utility) {
                probe.inspect()
            }.value
            guard let self else { return }
            self.onboarding = state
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

    func startPairing() {
        guard let controller else {
            pairing = .failed("Could not find the aoe program. Reinstall Agent of Empires.")
            return
        }
        closeActivePairCode()
        pairingTask?.cancel()
        pairing = .loading
        let client = PairingClient(binary: controller.binary)
        pairingTask = Task { @MainActor [weak self] in
            let result = await Task.detached(priority: .userInitiated) { () -> Result<PairCode, Error> in
                do {
                    return .success(try client.create())
                } catch {
                    return .failure(error)
                }
            }.value
            guard let self, !Task.isCancelled else { return }
            switch result {
            case .failure(let error):
                self.pairing = .failed(error.localizedDescription)
            case .success(let code):
                self.pairing = .showing(code)
                await self.pollPairing(client: client, code: code)
            }
        }
    }

    private func pollPairing(client: PairingClient, code: PairCode) async {
        while !Task.isCancelled {
            try? await Task.sleep(nanoseconds: 1_000_000_000)
            if Task.isCancelled { return }
            let result = await Task.detached(priority: .utility) { () -> Result<DeviceCodeState, Error> in
                do {
                    return .success(try client.status(id: code.id))
                } catch {
                    return .failure(error)
                }
            }.value
            if Task.isCancelled { return }
            switch result {
            case .failure(let error):
                pairing = .failed(error.localizedDescription)
                return
            case .success(let state):
                switch state {
                case .open:
                    break
                case .claimed(let number, let device, let ip, _):
                    pairing = .claimed(code, number: number, device: device, ip: ip)
                case .allowed:
                    pairing = .allowed(code)
                case .signedIn:
                    pairing = .signedIn
                    return
                case .tooManyGuesses:
                    pairing = .ended("Too many wrong codes ended that code.")
                    return
                case .ended:
                    pairing = .ended("That code ended. Get a new code.")
                    return
                }
            }
        }
    }

    func allowPairing() {
        guard let controller, case .claimed(let code, _, _, _) = pairing else { return }
        let client = PairingClient(binary: controller.binary)
        Task { @MainActor [weak self] in
            let result = await Task.detached(priority: .userInitiated) { () -> Error? in
                do {
                    try client.allow(id: code.id)
                    return nil
                } catch {
                    return error
                }
            }.value
            guard let self else { return }
            if let result {
                self.pairing = .failed(result.localizedDescription)
            } else if case .claimed = self.pairing {
                self.pairing = .allowed(code)
            }
        }
    }

    func closePairing() {
        pairingTask?.cancel()
        pairingTask = nil
        closeActivePairCode()
        pairing = .ended("That code was closed. Get a new code.")
    }

    func denyPairing() {
        pairingTask?.cancel()
        pairingTask = nil
        closeActivePairCode()
        pairing = .ended("That device was refused. Get a new code.")
    }

    func clearPairing() {
        pairing = .idle
    }

    private func closeActivePairCode() {
        guard let controller, let id = pairing.codeID else { return }
        let client = PairingClient(binary: controller.binary)
        Task.detached(priority: .utility) {
            try? client.close(id: id)
        }
    }
}
