import Foundation
import SwiftUI
import AoEMacCore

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

    private let controller: DaemonController?
    private let loginItem: LoginItemControlling
    private let tailnetProbe: @Sendable () -> Bool
    private var timer: Timer?
    private var monitoringWindows = 0
    private var didAutoStart = false
    private var refreshing = false
    private var actionGeneration = 0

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
        let generation = actionGeneration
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
                // A lifecycle action started after this poll; its result is newer.
                guard generation == self.actionGeneration else { return }
                switch result {
                case .success(let (status, version)):
                    self.status = status
                    self.version = version
                    self.probeError = nil
                    if status.running {
                        self.serviceNotice = nil
                    }
                case .failure(let error):
                    self.status = .unknown
                    self.probeError = error.localizedDescription
                }
            }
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

    private func perform(_ action: @escaping @Sendable (DaemonController) throws -> (DaemonStatus, String?)) {
        guard let controller, !busy else { return }
        busy = true
        actionGeneration += 1
        message = nil
        Task.detached(priority: .userInitiated) { [weak self] in
            let result: Result<(DaemonStatus, String?), Error>
            do {
                result = .success(try action(controller))
            } catch {
                result = .failure(error)
            }
            await MainActor.run {
                guard let self else { return }
                self.busy = false
                switch result {
                case .success(let (status, version)):
                    self.status = status
                    if let version { self.version = version }
                    self.probeError = nil
                    if status.running {
                        self.serviceNotice = nil
                    }
                case .failure(let error):
                    let text = error.localizedDescription
                    if case DaemonControllerError.statusUnavailable = error {
                        self.status = .unknown
                        self.probeError = text
                    } else if text.contains("login service is installed") {
                        self.serviceNotice = text
                    } else {
                        self.message = text
                    }
                }
            }
        }
    }
}
