import SwiftUI
import AoEMacCore

struct ContentView: View {
    @EnvironmentObject private var model: AppModel

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 20) {
                header
                onboardingSection
                Divider()
                daemonSection
                Divider()
                pairingSection
                Divider()
                loginSection
            }
            .padding(24)
            .frame(maxWidth: .infinity, alignment: .leading)
        }
        .frame(minWidth: 560, minHeight: 420)
        .onAppear { model.startMonitoring() }
        .onReceive(
            NotificationCenter.default.publisher(for: NSApplication.didBecomeActiveNotification)
        ) { _ in
            model.refreshLoginItemState()
        }
        .onDisappear { model.stopMonitoring() }
    }

    private var header: some View {
        VStack(alignment: .leading, spacing: 4) {
            Text("Agent of Empires")
                .font(.largeTitle.bold())
            Text("Your local Daemon runs the sessions your phone and browser reach.")
                .font(.callout)
                .foregroundStyle(.secondary)
        }
    }

    private var onboardingSection: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack {
                Text("Before you pair a phone")
                    .font(.title3.bold())
                Spacer()
                Button("Check again") { model.refreshOnboarding() }
                    .disabled(model.onboardingBusy)
                if model.onboardingBusy {
                    ProgressView()
                        .controlSize(.small)
                }
            }
            if let state = model.onboarding {
                ForEach(state.items, id: \.id) { item in
                    onboardingRow(item)
                }
            } else {
                Text("Checking tmux, an agent CLI and Tailscale...")
                    .font(.callout)
                    .foregroundStyle(.secondary)
            }
        }
    }

    private func onboardingRow(_ item: OnboardingItem) -> some View {
        HStack(alignment: .top, spacing: 10) {
            Image(systemName: item.status == .ready
                ? "checkmark.circle.fill"
                : (item.status == .unknown ? "questionmark.circle" : "circle"))
                .foregroundStyle(item.status == .ready ? Color.green : Color.secondary)
            VStack(alignment: .leading, spacing: 2) {
                Text(item.title)
                    .font(.headline)
                Text(item.detail)
                    .font(.callout)
                    .foregroundStyle(.secondary)
            }
            Spacer()
            if let actionTitle = item.actionTitle, let action = item.action {
                Button(actionTitle) { model.performOnboardingAction(action) }
                    .disabled(model.onboardingBusy)
            }
        }
    }

    private var daemonSection: some View {
        VStack(alignment: .leading, spacing: 14) {
            HStack(spacing: 10) {
                Circle()
                    .fill(model.status.running ? Color.green : Color.secondary)
                    .frame(width: 10, height: 10)
                Text(
                    model.status.running
                        ? "Daemon running"
                        : (model.status.known ? "Daemon stopped" : "Daemon status unavailable")
                )
                .font(.title2.bold())
                Spacer()
                if model.busy {
                    ProgressView()
                        .controlSize(.small)
                }
            }

            if model.binaryMissing {
                Text("Could not find the aoe program. Reinstall Agent of Empires.")
                    .foregroundStyle(.red)
            } else {
                Grid(alignment: .leading, horizontalSpacing: 16, verticalSpacing: 8) {
                    row("CLI version", model.version ?? "Not reported")
                    row("Daemon version", "Unknown")
                    if let pid = model.status.pid {
                        row("Process", String(pid))
                    }
                    row("Mode", modeLabel)
                    row("Address", model.status.primaryURL ?? "Not published")
                    if model.status.running {
                        row("Control", model.daemonOwnedByApp ? "This app" : "Started outside this app")
                    }
                }
            }

            if model.status.running && !model.daemonOwnedByApp {
                Text("This Daemon was started by another terminal or app. Use `aoe serve --stop` to stop it.")
                    .font(.callout)
                    .foregroundStyle(.secondary)
            }
            if model.upgradePending {
                Text("The Daemon is running an older version. It will restart when no session is running.")
                    .font(.callout)
                    .foregroundStyle(.secondary)
            }
            if !model.status.warnings.isEmpty {
                VStack(alignment: .leading, spacing: 4) {
                    ForEach(model.status.warnings, id: \.self) { warning in
                        Text(warning)
                            .font(.caption)
                            .foregroundStyle(.orange)
                            .textSelection(.enabled)
                    }
                }
            }

            HStack(spacing: 10) {
                Button("Start") { model.startDaemon() }
                    .disabled(!model.status.known || model.status.running || model.busy || model.binaryMissing)
                Button("Stop") { model.stopDaemon() }
                    .disabled(!model.status.running || !model.daemonOwnedByApp || model.busy)
                Button("Restart") { model.restartDaemon() }
                    .disabled(!model.status.known || model.busy || model.binaryMissing || (model.status.running && !model.daemonOwnedByApp))
                Spacer()
            }

            if let message = model.message {
                Text(message)
                    .foregroundStyle(.red)
                    .textSelection(.enabled)
            }
            if let probeError = model.probeError {
                Text(probeError)
                    .foregroundStyle(.red)
                    .textSelection(.enabled)
            }
            if let serviceNotice = model.serviceNotice {
                Text(serviceNotice)
                    .foregroundStyle(.orange)
                    .textSelection(.enabled)
            }
            if let installNotice = model.installNotice {
                Text(installNotice)
                    .foregroundStyle(.orange)
                    .textSelection(.enabled)
            }
            if let ownershipNotice = model.ownershipNotice {
                Text(ownershipNotice)
                    .foregroundStyle(.orange)
                    .textSelection(.enabled)
            }
        }
    }

    private var pairingSection: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text("Add an iPhone")
                .font(.title3.bold())
            switch model.pairing {
            case .idle:
                Text("Show a one-time code and scan it with the iPhone app. No passphrase is typed on the phone.")
                    .font(.callout)
                    .foregroundStyle(.secondary)
                Button("Show pairing code") { model.startPairing() }
                    .disabled(model.binaryMissing)
            case .loading:
                HStack(spacing: 8) {
                    ProgressView()
                        .controlSize(.small)
                    Text("Making a code...")
                        .foregroundStyle(.secondary)
                }
            case .showing(let code):
                HStack(alignment: .top, spacing: 20) {
                    qrImage(code.link)
                    VStack(alignment: .leading, spacing: 8) {
                        Text(code.code)
                            .font(.system(size: 28, weight: .bold, design: .monospaced))
                            .textSelection(.enabled)
                        Text("Scan this with the iPhone app. Scan within \(code.expiresInSecs) seconds of creating the code.")
                            .font(.callout)
                            .foregroundStyle(.secondary)
                        Text(code.link)
                            .font(.caption)
                            .textSelection(.enabled)
                            .foregroundStyle(.secondary)
                        HStack {
                            Button("New code") { model.startPairing() }
                            Button("Cancel") { model.closePairing() }
                        }
                    }
                }
            case .claimed(let code, let number, let device, let ip):
                VStack(alignment: .leading, spacing: 8) {
                    Text("Allow this device?")
                        .font(.headline)
                    Text(String(number))
                        .font(.system(size: 40, weight: .bold, design: .monospaced))
                    Text("Check that the iPhone shows \(number). \(device) (\(ip))")
                        .font(.callout)
                        .foregroundStyle(.secondary)
                    HStack {
                        Button("Allow") { model.allowPairing() }
                        Button("Deny") { model.denyPairing() }
                    }
                    if let notice = model.pairingNotice {
                        Text(notice)
                            .font(.callout)
                            .foregroundStyle(.secondary)
                    }
                    Text("Code: \(code.code)")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
            case .deciding(let code):
                HStack(spacing: 8) {
                    ProgressView()
                        .controlSize(.small)
                    Text("Allowing \(code.code)...")
                        .foregroundStyle(.secondary)
                }
            case .allowed:
                Text("Allowed. Waiting for the iPhone to finish signing in...")
                    .font(.callout)
            case .checking(let code):
                HStack(spacing: 8) {
                    ProgressView()
                        .controlSize(.small)
                    Text("Checking \(code.code)...")
                        .foregroundStyle(.secondary)
                }
            case .unavailable(_, let message):
                Text(message)
                    .foregroundStyle(.secondary)
                HStack {
                    Button("Check again") { model.recheckPairing() }
                    Button("Dismiss") { model.dismissPairing() }
                }
            case .signedIn:
                Text("The iPhone is signed in.")
                    .foregroundStyle(.green)
                Button("Show a new code") { model.startPairing() }
            case .closing(_, let message):
                HStack(spacing: 8) {
                    ProgressView()
                        .controlSize(.small)
                    Text(message)
                        .foregroundStyle(.secondary)
                }
            case .unconfirmed(_, let message):
                Text(message)
                    .foregroundStyle(.secondary)
                Button("Check again") { model.recheckPairing() }
            case .ended(let message), .failed(let message):
                Text(message)
                    .foregroundStyle(.secondary)
                HStack {
                    Button("New code") { model.startPairing() }
                        .disabled(model.binaryMissing)
                    Button("Close") { model.dismissPairing() }
                }
            }
        }
    }

    @ViewBuilder
    private func qrImage(_ link: String) -> some View {
        if let image = QRCode.image(from: link) {
            Image(nsImage: image)
                .interpolation(.none)
                .resizable()
                .frame(width: 190, height: 190)
        }
    }

    private var loginSection: some View {
        VStack(alignment: .leading, spacing: 8) {
            Toggle(
                "Open Agent of Empires at login",
                isOn: Binding(
                    get: { model.loginItemState == .enabled },
                    set: { model.setLoginItem($0) }
                )
            )
            .disabled(model.binaryMissing)
            if model.loginItemState == .requiresApproval {
                Text("Allow Agent of Empires in System Settings > General > Login Items.")
                    .font(.callout)
                    .foregroundStyle(.secondary)
            }
            Text("The app starts the local Daemon when none is running and attaches to one the CLI or TUI already started.")
                .font(.callout)
                .foregroundStyle(.secondary)
        }
    }

    private var modeLabel: String {
        guard let mode = model.status.mode, !mode.isEmpty else { return "Not reported" }
        return mode
    }

    private func row(_ label: String, _ value: String) -> some View {
        GridRow(alignment: .firstTextBaseline) {
            Text(label)
                .foregroundStyle(.secondary)
                .gridColumnAlignment(.trailing)
            Text(value)
                .textSelection(.enabled)
                .gridColumnAlignment(.leading)
        }
    }
}
