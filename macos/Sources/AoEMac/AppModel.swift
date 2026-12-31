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
    @Published private(set) var daemonOwnedByApp = false
    @Published private(set) var upgradePending = false

    private let controller: DaemonController?
    private let loginItem: LoginItemControlling
    private let probe = OnboardingProbe()
    private let markerURL: URL
    private var timer: Timer?
    private var monitoringWindows = 0
    private var didAutoStart = false
    private var refreshing = false
    private var onboardingRefreshing = false
    private var upgrading = false
    private var pairingTask: Task<Void, Never>?
    private var pairTask: Task<Void, Never>?
    private var pairGeneration = 0
    private var activePairCode: PairCode?

    init(
        controller: DaemonController? = nil,
        loginItem: LoginItemControlling = SystemLoginItem()
    ) {
        let supportDirectory = MacAppStorage.supportDirectory()
        self.markerURL = supportDirectory.appendingPathComponent("daemon.json")
        var installMessage: String?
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
                var binaryToUse = binary
                if binary.path.hasPrefix(bundleURL.path) {
                    do {
                        binaryToUse = try BinaryInstaller.install(
                            bundled: binary,
                            supportDirectory: supportDirectory
                        )
                    } catch {
                        installMessage = "Could not copy the bundled aoe program. The app will use the copy inside the app. \(error.localizedDescription)"
                    }
                }
                self.controller = DaemonController(
                    binary: binaryToUse,
                    vault: PassphraseVault(store: KeychainStore())
                )
            } else {
                self.controller = nil
            }
        }
        self.loginItem = loginItem
        self.binaryPath = self.controller?.binary.path
        self.loginItemState = loginItem.state
        self.message = installMessage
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
                self.syncOwnership(status: status, version: version)
                if status.running {
                    self.maybeAutoUpgrade()
                } else {
                    self.upgradePending = false
                }
            case .failure(let error):
                self.status = .stopped
                self.daemonOwnedByApp = false
                self.upgradePending = false
                self.message = error.localizedDescription
            }
        }
    }

    private func syncOwnership(status: DaemonStatus, version: String?) {
        guard status.running,
              let pid = status.pid,
              let marker = DaemonMarker.load(from: markerURL),
              marker.pid == pid
        else {
            daemonOwnedByApp = false
            upgradePending = false
            return
        }
        daemonOwnedByApp = true
        upgradePending = version != nil && marker.version != version
    }

    private func maybeAutoUpgrade() {
        guard upgradePending, daemonOwnedByApp, !busy, !upgrading, let controller else { return }
        upgrading = true
        Task { @MainActor [weak self] in
            let idle = await Task.detached(priority: .utility) { () -> Bool in
                (try? controller.isIdle()) ?? false
            }.value
            guard let self else { return }
            self.upgrading = false
            guard idle, self.upgradePending, self.daemonOwnedByApp, !self.busy else { return }
            self.restartOwnedDaemon()
        }
    }

    func startDaemon() {
        let tailnet = tailnetAvailable
        let markerURL = markerURL
        perform { controller in
            let start = try controller.startOrAttach(tailnet: tailnet)
            let version = try? controller.version()
            var owned = start.ownedByApp
            if let pid = start.status.pid {
                if start.ownedByApp {
                    DaemonMarker.save(OwnedDaemon(pid: pid, version: version), to: markerURL)
                } else if DaemonMarker.load(from: markerURL)?.pid == pid {
                    owned = true
                } else {
                    owned = false
                }
            }
            return (start.status, version, owned)
        }
    }

    func stopDaemon() {
        guard daemonOwnedByApp else {
            message = "This Daemon was started outside Agent of Empires. Stop it with `aoe serve --stop`."
            return
        }
        let markerURL = markerURL
        let expectedPid = DaemonMarker.load(from: markerURL)?.pid
        perform { controller in
            try controller.stop(expectedPid: expectedPid)
            DaemonMarker.clear(at: markerURL)
            return (try controller.status(), try? controller.version(), false)
        }
    }

    func restartDaemon() {
        guard !status.running || daemonOwnedByApp else {
            message = "This Daemon was started outside Agent of Empires. Use `aoe serve --stop` and start it again from this app."
            return
        }
        restartOwnedDaemon()
    }

    private func restartOwnedDaemon() {
        let tailnet = tailnetAvailable
        let markerURL = markerURL
        let expectedPid = DaemonMarker.load(from: markerURL)?.pid
        perform { controller in
            let status = try controller.restart(tailnet: tailnet, expectedPid: expectedPid)
            let version = try? controller.version()
            if let pid = status.pid {
                DaemonMarker.save(OwnedDaemon(pid: pid, version: version), to: markerURL)
            } else {
                DaemonMarker.clear(at: markerURL)
            }
            return (status, version, true)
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

    private func perform(_ action: @escaping @Sendable (DaemonController) throws -> (DaemonStatus, String?, Bool)) {
        guard let controller, !busy else { return }
        busy = true
        message = nil
        Task { @MainActor [weak self] in
            let result = await Task.detached(priority: .userInitiated) { () -> Result<(DaemonStatus, String?, Bool), Error> in
                do {
                    return .success(try action(controller))
                } catch {
                    return .failure(error)
                }
            }.value
            guard let self else { return }
            self.busy = false
            switch result {
            case .success(let (status, version, ownedByApp)):
                self.status = status
                if let version { self.version = version }
                self.daemonOwnedByApp = ownedByApp
                self.upgradePending = false
                if status.running {
                    self.syncOwnership(status: status, version: self.version)
                }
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
        if let previous = activePairCode {
            closeCodeBestEffort(previous, controller: controller)
        }
        activePairCode = nil
        pairTask?.cancel()
        pairTask = nil
        pairGeneration += 1
        let generation = pairGeneration
        pairing = .loading
        let client = PairingClient(binary: controller.binary)
        pairTask = Task { @MainActor [weak self] in
            let result = await Task.detached(priority: .userInitiated) { () -> Result<PairCode, Error> in
                do {
                    return .success(try client.create())
                } catch {
                    return .failure(error)
                }
            }.value
            guard let self, !Task.isCancelled, generation == self.pairGeneration else { return }
            switch result {
            case .failure(let error):
                self.pairing = .failed(error.localizedDescription)
            case .success(let code):
                self.activePairCode = code
                self.pairing = .showing(code)
                await self.pollPairing(client: client, code: code, generation: generation)
            }
        }
    }

    private func pollPairing(client: PairingClient, code: PairCode, generation: Int) async {
        while !Task.isCancelled {
            try? await Task.sleep(nanoseconds: 1_000_000_000)
            if Task.isCancelled || generation != pairGeneration { return }
            let result = await Task.detached(priority: .utility) { () -> Result<DeviceCodeState, Error> in
                do {
                    return .success(try client.status(id: code.id))
                } catch {
                    return .failure(error)
                }
            }.value
            if Task.isCancelled || generation != pairGeneration { return }
            switch result {
            case .failure(let error):
                // Stop polling but keep the code so Close can end it.
                pairTask = nil
                pairing = .failed(error.localizedDescription)
                return
            case .success(let state):
                switch state {
                case .open:
                    break
                case .claimed(let number, let device, let ip, _):
                    // Never replace a newer phase with a late claim result.
                    switch pairing {
                    case .showing(let current) where current.id == code.id:
                        pairing = .claimed(code, number: number, device: device, ip: ip)
                    case .claimed(let current, _, _, _) where current.id == code.id:
                        pairing = .claimed(code, number: number, device: device, ip: ip)
                    default:
                        break
                    }
                case .allowed:
                    if case .deciding(let current) = pairing, current.id == code.id {
                        break
                    }
                    pairing = .allowed(code)
                case .signedIn:
                    activePairCode = nil
                    pairTask = nil
                    pairing = .signedIn
                    return
                case .tooManyGuesses:
                    activePairCode = nil
                    pairTask = nil
                    pairing = .ended("Too many wrong codes ended that code.")
                    return
                case .ended:
                    activePairCode = nil
                    pairTask = nil
                    pairing = .ended("That code ended. Get a new code.")
                    return
                }
            }
        }
    }

    func allowPairing() {
        guard let controller, case .claimed(let code, _, _, _) = pairing,
              activePairCode?.id == code.id
        else { return }
        // Enter the decision state before any command can run, so Allow and
        // Deny cannot both be dispatched for one claim.
        pairing = .deciding(code)
        let generation = pairGeneration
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
            guard let self, generation == self.pairGeneration else { return }
            if let result {
                self.pairTask?.cancel()
                self.pairTask = nil
                self.pairing = .failed(result.localizedDescription)
            } else if case .deciding(let current) = self.pairing, current.id == code.id {
                self.pairing = .allowed(code)
            }
        }
    }

    func closePairing() {
        finishPairing(message: "That code was closed. Get a new code.")
    }

    func denyPairing() {
        finishPairing(message: "That device was refused. Get a new code.")
    }

    func dismissPairing() {
        if activePairCode != nil {
            closePairing()
        } else {
            pairingTask?.cancel()
            pairingTask = nil
            pairing = .idle
        }
    }

    private func finishPairing(message: String) {
        guard let controller, let code = activePairCode else {
            pairTask?.cancel()
            pairTask = nil
            pairGeneration += 1
            pairing = .ended(message)
            return
        }
        pairGeneration += 1
        let generation = pairGeneration
        pairTask?.cancel()
        pairTask = nil
        pairing = .closing(code, message: message)
        let client = PairingClient(binary: controller.binary)
        Task { @MainActor [weak self] in
            let error = await Task.detached(priority: .utility) { () -> String? in
                do {
                    try client.close(id: code.id)
                    return nil
                } catch {
                    return error.localizedDescription
                }
            }.value
            guard let self, generation == self.pairGeneration else { return }
            if let error {
                // Keep the code so Close can try again.
                self.pairing = .failed("Could not close the code. \(error)")
            } else {
                self.activePairCode = nil
                self.pairing = .ended(message)
            }
        }
    }

    private func closeCodeBestEffort(_ code: PairCode, controller: DaemonController) {
        let client = PairingClient(binary: controller.binary)
        Task.detached(priority: .utility) {
            try? client.close(id: code.id)
        }
    }
}
