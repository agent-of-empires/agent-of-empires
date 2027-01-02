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
    @Published public private(set) var pairing: PairingPhase = .idle
    /// A failure shown beside the Allow and Deny buttons of a restored claim.
    @Published public private(set) var pairingNotice: String?

    private let controller: DaemonController?
    private let loginItem: LoginItemControlling
    private let probe = OnboardingProbe()
    private let tailnetProbe: @Sendable () -> Bool
    private var timer: Timer?
    private var monitoringWindows = 0
    private var didAutoStart = false
    private var refreshing = false
    private var onboardingRefreshing = false
    private var pairingTask: Task<Void, Never>?
    private var pairTask: Task<Void, Never>?
    private var pairGeneration = 0
    private var activePairCode: PairCode?
    // True after Allow was sent and before the Daemon confirms the code is
    // still unapproved; Dismiss must not drop the code on an unknown outcome.
    private var allowOutcomePending = false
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

    public func startPairing() {
        guard let controller else {
            pairing = .failed("Could not find the aoe program. Reinstall Agent of Empires.")
            return
        }
        pairTask?.cancel()
        pairTask = nil
        pairGeneration += 1
        let generation = pairGeneration
        let client = controller.makePairingClient()
        let previous = activePairCode
        pairingNotice = nil
        pairing = .loading
        if previous == nil { allowOutcomePending = false }
        pairTask = Task { @MainActor [weak self] in
            if let previous {
                guard let self else { return }
                self.pairing = .closing(previous, message: "Closing the previous code...")
                let result = await Self.closeOutcome(client: client, id: previous.id)
                guard !Task.isCancelled, generation == self.pairGeneration else { return }
                if let error = result.error {
                    self.pairing = .failed("Could not close the previous code. \(error)")
                    return
                }
                guard let outcome = result.outcome else {
                    self.pairing = .failed("The Daemon did not confirm the close.")
                    return
                }
                switch outcome {
                case .closed, .alreadyEnded:
                    self.activePairCode = nil
                    self.allowOutcomePending = false
                    self.pairing = .loading
                case .alreadyApproved(let state):
                    switch state {
                    case .allowed:
                        self.allowOutcomePending = true
                        self.pairing = .allowed(previous)
                        self.pairTask = Task { @MainActor [weak self] in
                            await self?.pollPairing(
                                client: client,
                                code: previous,
                                generation: generation
                            )
                        }
                    case .signedIn:
                        self.activePairCode = nil
                        self.allowOutcomePending = false
                        self.pairing = .signedIn
                    default:
                        self.allowOutcomePending = true
                        self.pairing = .unconfirmed(
                            previous,
                            "The code was already approved and remains active; Close does not undo an approval."
                        )
                    }
                    return
                }
            }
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
                self.allowOutcomePending = false
                self.pairing = .showing(code)
                await self.pollPairing(client: client, code: code, generation: generation)
            }
        }
    }

    private func pollPairing(client: PairingClient, code: PairCode, generation: Int) async {
        var consecutiveFailures = 0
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
                // The Daemon decides approval; a status error must not
                // replace a decision that is still in flight.
                if case .deciding(let current) = pairing, current.id == code.id {
                    continue
                }
                if case .allowed(let current) = pairing, current.id == code.id {
                    pairTask = nil
                    allowOutcomePending = true
                    // The Daemon may have stopped after Allow. Keep the code
                    // so the screen can offer a recheck or dismissal.
                    pairing = .unavailable(
                        code,
                        "Could not check whether the iPhone signed in. Start the Daemon, then try again."
                    )
                    return
                }
                let waiting = isWaitingForClaim(phase: pairing, code: code)
                if waiting {
                    consecutiveFailures += 1
                    if consecutiveFailures < 3 {
                        continue
                    }
                    pairTask = nil
                    pairingNotice = nil
                    allowOutcomePending = false
                    pairing = .unavailable(
                        code,
                        "Could not check this pairing code. Start the Daemon, then try again."
                    )
                    return
                }
                pairTask = nil
                pairing = .failed(error.localizedDescription)
                return
            case .success(let state):
                consecutiveFailures = 0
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
                    pairingNotice = nil
                    allowOutcomePending = true
                    pairing = .allowed(code)
                case .signedIn:
                    activePairCode = nil
                    pairTask = nil
                    allowOutcomePending = false
                    pairing = .signedIn
                    return
                case .tooManyGuesses:
                    activePairCode = nil
                    pairTask = nil
                    allowOutcomePending = false
                    pairing = .ended("Too many wrong codes ended that code.")
                    return
                case .ended:
                    activePairCode = nil
                    pairTask = nil
                    allowOutcomePending = false
                    pairing = .ended("That code ended. Get a new code.")
                    return
                }
            }
        }
    }

    private func isWaitingForClaim(phase: PairingPhase, code: PairCode) -> Bool {
        switch phase {
        case .showing(let current) where current.id == code.id:
            return true
        case .claimed(let current, _, _, _) where current.id == code.id:
            return true
        default:
            return false
        }
    }

    public func allowPairing() {
        guard let controller, case .claimed(let code, _, _, _) = pairing,
              activePairCode?.id == code.id
        else { return }
        pairingNotice = nil
        allowOutcomePending = true
        // Enter the decision state before any command can run, so Allow and
        // Deny cannot both be dispatched for one claim.
        pairing = .deciding(code)
        let generation = pairGeneration
        let client = controller.makePairingClient()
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
            guard case .deciding(let current) = self.pairing, current.id == code.id else {
                return
            }
            if let result {
                await self.reconcile(
                    client: client,
                    code: code,
                    failureMessage: result.localizedDescription,
                    generation: generation
                )
            } else {
                self.pairing = .allowed(code)
            }
        }
    }

    public func recheckPairing() {
        guard let controller else { return }
        let generation = pairGeneration
        let client = controller.makePairingClient()
        switch pairing {
        case .unconfirmed(let code, _) where activePairCode?.id == code.id:
            pairing = .checking(code)
            Task { @MainActor [weak self] in
                await self?.reconcile(client: client, code: code, failureMessage: nil, generation: generation)
            }
        case .unavailable(let code, _) where activePairCode?.id == code.id:
            pairTask?.cancel()
            pairTask = nil
            pairing = .checking(code)
            Task { @MainActor [weak self] in
                await self?.recoverPairing(client: client, code: code, generation: generation)
            }
        default:
            return
        }
    }

    /// Rechecks a code after a status failure and restores its real phase.
    private func recoverPairing(
        client: PairingClient,
        code: PairCode,
        generation: Int
    ) async {
        let outcome = await Task.detached(priority: .utility) { () -> Result<DeviceCodeState, Error> in
            do {
                return .success(try client.status(id: code.id))
            } catch {
                return .failure(error)
            }
        }.value
        guard generation == pairGeneration else { return }
        switch outcome {
        case .failure:
            pairing = .unavailable(
                code,
                allowOutcomePending
                    ? "Could not check whether the iPhone signed in. Start the Daemon, then try again."
                    : "Could not check this pairing code. Start the Daemon, then try again."
            )
        case .success(let state):
            switch state {
            case .open:
                allowOutcomePending = false
                pairingNotice = nil
                pairing = .showing(code)
                pairTask = Task { @MainActor [weak self] in
                    await self?.pollPairing(client: client, code: code, generation: generation)
                }
            case .claimed(let number, let device, let ip, _):
                allowOutcomePending = false
                pairingNotice = nil
                pairing = .claimed(code, number: number, device: device, ip: ip)
                pairTask = Task { @MainActor [weak self] in
                    await self?.pollPairing(client: client, code: code, generation: generation)
                }
            case .allowed:
                allowOutcomePending = true
                pairingNotice = nil
                pairing = .allowed(code)
                pairTask = Task { @MainActor [weak self] in
                    await self?.pollPairing(client: client, code: code, generation: generation)
                }
            case .signedIn:
                activePairCode = nil
                allowOutcomePending = false
                pairing = .signedIn
            case .ended:
                activePairCode = nil
                allowOutcomePending = false
                pairing = .ended("That code ended. Get a new code.")
            case .tooManyGuesses:
                activePairCode = nil
                allowOutcomePending = false
                pairing = .ended("Too many wrong codes ended that code.")
            }
        }
    }

    /// Asks the Daemon what happened to an Allow whose reply was lost or failed.
    /// Only an unapproved code may be offered for closure.
    private func reconcile(
        client: PairingClient,
        code: PairCode,
        failureMessage: String?,
        generation: Int
    ) async {
        pairTask?.cancel()
        pairTask = nil
        let outcome = await Task.detached(priority: .utility) { () -> Result<DeviceCodeState, Error> in
            do {
                return .success(try client.status(id: code.id))
            } catch {
                return .failure(error)
            }
        }.value
        guard generation == pairGeneration else { return }
        switch outcome {
        case .failure:
            allowOutcomePending = true
            pairing = .unconfirmed(code, "Could not confirm whether the device was allowed.")
        case .success(let state):
            switch state {
            case .allowed:
                allowOutcomePending = true
                pairing = .allowed(code)
                pairTask = Task { @MainActor [weak self] in
                    await self?.pollPairing(client: client, code: code, generation: generation)
                }
            case .signedIn:
                activePairCode = nil
                allowOutcomePending = false
                pairing = .signedIn
            case .ended:
                activePairCode = nil
                allowOutcomePending = false
                pairing = .ended("That code ended. Get a new code.")
            case .tooManyGuesses:
                activePairCode = nil
                allowOutcomePending = false
                pairing = .ended("Too many wrong codes ended that code.")
            case .claimed(let number, let device, let ip, _):
                allowOutcomePending = false
                // Keep the claim so Allow and Deny stay available; the
                // failure sits beside them and polling resumes.
                pairing = .claimed(code, number: number, device: device, ip: ip)
                pairingNotice = failureMessage ?? "The device was not allowed. Try again or close the code."
                pairTask = Task { @MainActor [weak self] in
                    await self?.pollPairing(client: client, code: code, generation: generation)
                }
            case .open:
                allowOutcomePending = false
                pairingNotice = nil
                pairing = .unavailable(
                    code,
                    failureMessage ?? "The device was not allowed. Try again or close the code."
                )
            }
        }
    }

    public func closePairing() {
        finishPairing(pending: "Closing the code...", done: "That code was closed. Get a new code.")
    }

    public func denyPairing() {
        finishPairing(pending: "Refusing the device...", done: "That device was refused. Get a new code.")
    }

    public func dismissPairing() {
        pairingNotice = nil
        if case .unavailable = pairing, allowOutcomePending {
            // Post-approval dismissal: Close cannot undo an Allow, so drop the
            // screen; the Daemon still ends the code on its own.
            pairTask?.cancel()
            pairTask = nil
            pairGeneration += 1
            activePairCode = nil
            allowOutcomePending = false
            pairing = .idle
        } else if activePairCode != nil {
            closePairing()
        } else {
            pairTask?.cancel()
            pairTask = nil
            pairGeneration += 1
            allowOutcomePending = false
            pairing = .idle
        }
    }

    private func finishPairing(pending: String, done: String) {
        guard let controller else {
            pairing = .failed("Could not find the aoe program. Reinstall Agent of Empires.")
            return
        }
        guard let code = activePairCode else {
            pairGeneration += 1
            pairTask?.cancel()
            pairTask = nil
            pairing = .ended(done)
            return
        }
        // An approved or unresolved login is not a cancelled one; only a
        // confirmed unapproved code can be closed here.
        switch pairing {
        case .deciding, .allowed, .checking, .signedIn, .unconfirmed:
            return
        case .unavailable where allowOutcomePending:
            return
        default:
            break
        }
        pairGeneration += 1
        let generation = pairGeneration
        pairTask?.cancel()
        pairTask = nil
        pairingNotice = nil
        pairing = .closing(code, message: pending)
        let client = controller.makePairingClient()
        Task { @MainActor [weak self] in
            let result = await Self.closeOutcome(client: client, id: code.id)
            guard let self, generation == self.pairGeneration else { return }
            if let error = result.error {
                // Keep the code so Close can try again.
                self.pairing = .failed("Could not close the code. \(error)")
                return
            }
            switch result.outcome {
            case .closed:
                self.activePairCode = nil
                self.allowOutcomePending = false
                self.pairing = .ended(done)
            case .alreadyEnded:
                self.activePairCode = nil
                self.allowOutcomePending = false
                self.pairing = .ended("That code had already ended. Get a new code.")
            case .alreadyApproved(let state):
                switch state {
                case .allowed:
                    self.allowOutcomePending = true
                    self.pairing = .allowed(code)
                    self.pairTask = Task { @MainActor [weak self] in
                        await self?.pollPairing(
                            client: client,
                            code: code,
                            generation: generation
                        )
                    }
                case .signedIn:
                    self.activePairCode = nil
                    self.pairing = .signedIn
                default:
                    self.pairing = .unconfirmed(
                        code,
                        "The code was already approved and remains active; Close does not undo an approval."
                    )
                }
            case .none:
                self.pairing = .failed("Could not close the code.")
            }
        }
    }

    private static func closeOutcome(
        client: PairingClient,
        id: String
    ) async -> (outcome: PairCloseOutcome?, error: String?) {
        await Task.detached(priority: .utility) { () -> (PairCloseOutcome?, String?) in
            do {
                return (try client.close(id: id), nil)
            } catch {
                return (nil, error.localizedDescription)
            }
        }.value
    }

}
