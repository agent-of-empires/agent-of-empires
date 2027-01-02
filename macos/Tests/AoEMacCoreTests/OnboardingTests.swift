import XCTest
@testable import AoEMacCore

final class OnboardingTests: XCTestCase {
    private let home = URL(fileURLWithPath: "/Users/ada")
    private let bundle = URL(fileURLWithPath: "/Applications/Agent of Empires.app")
    private let agents: [AgentCandidate] = [
        AgentCandidate(
            id: "claude",
            displayName: "Claude Code",
            command: "claude",
            signInCommand: "claude",
            credentialPaths: [".claude/.credentials.json"],
            keychainService: "Claude Code-credentials"
        ),
        AgentCandidate(
            id: "codex",
            displayName: "Codex",
            command: "codex",
            signInCommand: "codex login",
            credentialPaths: [".codex/auth.json"],
            authStateMayBeElsewhere: true
        ),
        AgentCandidate(
            id: "omp",
            displayName: "OMP",
            command: "omp",
            signInCommand: "omp",
            credentialPaths: []
        ),
        AgentCandidate(
            id: "pi",
            displayName: "Pi",
            command: "pi",
            signInCommand: "pi",
            credentialPaths: [".pi/agent/auth.json", ".pi/auth.json"]
        ),
    ]

    private func makeProbe(
        files: Set<String>,
        keychain: Set<String> = [],
        runner: FakeRunner = FakeRunner(),
        declaredAgents: [AgentCandidate]? = nil
    ) -> OnboardingProbe {
        OnboardingProbe(
            runner: runner,
            bundleURL: bundle,
            homeDirectory: home,
            pathEnvironment: "/usr/bin",
            fileExists: { files.contains($0) },
            isExecutable: { files.contains($0) },
            isRegularFile: { files.contains($0) },
            fileContents: { path in
                files.contains(path) ? Data("{\"token\":\"x\"}".utf8) : nil
            },
            keychainHas: { keychain.contains($0) },
            declaredAgents: declaredAgents ?? agents
        )
    }

    func testTailscaleStatusParser() {
        let connected = """
        {"BackendState":"Running","Self":{"DNSName":"mac.example.ts.net."}}
        """
        XCTAssertEqual(
            TailscaleStatusParser.parse(connected),
            .connected(address: "mac.example.ts.net")
        )
        XCTAssertEqual(
            TailscaleStatusParser.parse(#"{"BackendState":"NeedsLogin"}"#),
            .needsLogin
        )
        XCTAssertEqual(
            TailscaleStatusParser.parse(#"{"BackendState":"NeedsMachineAuth"}"#),
            .needsMachineAuth
        )
        XCTAssertEqual(TailscaleStatusParser.parse("not json"), .unknown)
    }

    func testTmuxUsesHomebrewWhenAvailableAndBundledFirst() {
        let withBrew = makeProbe(files: ["/opt/homebrew/bin/brew"])
        let item = withBrew.inspect().tmux
        XCTAssertEqual(item.status, .needsSetup)
        XCTAssertEqual(item.action, .installTmuxWithHomebrew)

        let bundled = makeProbe(files: [
            bundle.appendingPathComponent("Contents/Resources/bin/tmux").path,
        ])
        let ready = bundled.inspect().tmux
        XCTAssertEqual(ready.status, .ready)
        XCTAssertNil(ready.action)

        let withoutBrew = makeProbe(files: [])
        XCTAssertEqual(
            withoutBrew.inspect().tmux.action,
            .openURL("https://github.com/tmux/tmux/wiki")
        )

        let nonExecutable = OnboardingProbe(
            bundleURL: bundle,
            homeDirectory: home,
            pathEnvironment: "/usr/bin",
            fileExists: { $0 == "/Users/ada/.local/bin/tmux" },
            isExecutable: { _ in false },
            isRegularFile: { _ in true }
        ).inspect().tmux
        XCTAssertEqual(nonExecutable.status, .needsSetup)
    }

    func testSignInCommandQuotesAssignmentValues() {
        let candidate = AgentCandidate(
            id: "claude",
            displayName: "Claude Code",
            command: "claude",
            signInCommand: "PROFILE=Team A claude",
            signInArgv: ["PROFILE=Team A", "claude"],
            credentialPaths: [".claude/.credentials.json"]
        )
        let command = OnboardingProbe(
            bundleURL: bundle,
            homeDirectory: home,
            pathEnvironment: "/usr/bin",
            fileExists: { $0 == "/opt/homebrew/bin/claude" },
            isExecutable: { $0 == "/opt/homebrew/bin/claude" },
            isRegularFile: { _ in true },
            declaredAgents: [candidate]
        ).inspect().agent.action
        XCTAssertEqual(
            command,
            .openAgentSignIn(
                agent: "Claude Code",
                command: "PROFILE='Team A' '/opt/homebrew/bin/claude'"
            )
        )
    }

    func testSignInCommandExpandsAQuotedHomeArgument() {
        let candidate = AgentCandidate(
            id: "acme",
            displayName: "Acme",
            command: "PATH=/opt/agents/auth acme-auth",
            executable: "acme-auth",
            signInCommand: "PATH=/opt/agents/auth acme-auth login --config \"$HOME/.acme/config.json\"",
            signInArgv: [
                "PATH=/opt/agents/auth",
                "acme-auth",
                "login",
                "--config",
                "$HOME/.acme/config.json",
            ],
            credentialPaths: [".acme/auth.json"]
        )
        let declared = ["/opt/agents/auth/acme-auth"]
        let item = OnboardingProbe(
            bundleURL: bundle,
            homeDirectory: home,
            pathEnvironment: "/usr/bin",
            fileExists: { declared.contains($0) },
            isExecutable: { declared.contains($0) },
            isRegularFile: { _ in true },
            declaredAgents: [candidate]
        ).inspect().agent
        XCTAssertEqual(
            item.action,
            .openAgentSignIn(
                agent: "Acme",
                command: "PATH='/opt/agents/auth' '/opt/agents/auth/acme-auth' 'login' '--config' '/Users/ada/.acme/config.json'"
            )
        )
    }

    func testCustomOnlyAgentIsUnknownRatherThanMissing() {
        let candidate = AgentCandidate(
            id: "acme",
            displayName: "Acme",
            command: "PATH=/opt/acme/bin acme-agent",
            executable: "acme-agent",
            signInCommand: "PATH=/opt/acme/bin acme-agent",
            signInArgv: ["PATH=/opt/acme/bin", "acme-agent"],
            credentialPaths: []
        )
        let declared = ["/opt/acme/bin/acme-agent"]
        let item = OnboardingProbe(
            bundleURL: bundle,
            homeDirectory: home,
            pathEnvironment: "/usr/bin",
            fileExists: { declared.contains($0) },
            isExecutable: { declared.contains($0) },
            isRegularFile: { _ in true },
            declaredAgents: [candidate]
        ).inspect().agent
        XCTAssertEqual(item.status, .unknown)
        XCTAssertEqual(
            item.detail,
            "Acme is installed, but AoE could not verify whether it is signed in."
        )
        XCTAssertEqual(
            item.action,
            .openAgentSignIn(
                agent: "Acme",
                command: "PATH='/opt/acme/bin' '/opt/acme/bin/acme-agent'"
            )
        )
    }

    func testAttachedDaemonsTmuxReadinessUsesTheDaemonEnvironment() {
        let runner = FakeRunner()
        let daemonTmux = "/daemon/bin/tmux"
        runner.handler = { invocation in
            guard invocation.executable.path == "/bin/ps" else {
                return CommandResult(stdout: "", stderr: "", exitCode: 0)
            }
            return CommandResult(
                stdout: "  PID TTY COMMAND\n  77 ?? aoe serve PATH=/daemon/bin:/usr/bin HOME=/Users/ada\n",
                stderr: "",
                exitCode: 0
            )
        }
        let status = DaemonStatus(running: true, pid: 77)
        let appHasTmuxOnly = makeProbe(
            files: [home.appendingPathComponent(".local/bin/tmux").path],
            runner: runner
        )
        let needsSetup = appHasTmuxOnly.inspect(daemonStatus: status).tmux
        XCTAssertEqual(needsSetup.status, .needsSetup)

        let daemonHasTmux = makeProbe(files: [daemonTmux], runner: runner)
        let ready = daemonHasTmux.inspect(daemonStatus: status).tmux
        XCTAssertEqual(ready.status, .ready)
        XCTAssertEqual(ready.detail, "Found at \(daemonTmux).")
    }

    func testAgentDetectionNeedsASignedInAgent() {
        let installedOnly = makeProbe(files: ["/opt/homebrew/bin/claude"])
        let notSignedIn = installedOnly.inspect().agent
        XCTAssertEqual(notSignedIn.status, .needsSetup)
        XCTAssertEqual(
            notSignedIn.action,
            .openAgentSignIn(agent: "Claude Code", command: "'/opt/homebrew/bin/claude'")
        )

        let credentials = home.appendingPathComponent(".claude/.credentials.json").path
        let fileSignedIn = makeProbe(files: ["/opt/homebrew/bin/claude", credentials])
        XCTAssertEqual(fileSignedIn.inspect().agent.status, .ready)

        let keychainSignedIn = makeProbe(
            files: ["/opt/homebrew/bin/codex", "/opt/homebrew/bin/claude"],
            keychain: ["Claude Code-credentials"]
        )
        let ready = keychainSignedIn.inspect().agent
        XCTAssertEqual(ready.status, .ready)
        XCTAssertTrue(ready.detail.contains("Claude Code"))

        let ompInstalled = makeProbe(files: ["/opt/homebrew/bin/omp"])
        XCTAssertEqual(ompInstalled.inspect().agent.status, .unknown)

        let piAuth = makeProbe(files: [
            "/opt/homebrew/bin/pi",
            home.appendingPathComponent(".pi/agent/auth.json").path,
        ])
        XCTAssertEqual(piAuth.inspect().agent.status, .ready)

        let none = makeProbe(files: []).inspect().agent
        XCTAssertEqual(none.status, .needsSetup)
        XCTAssertEqual(none.action, .openURL("https://docs.claude.com/en/docs/claude-code/setup"))
    }

    func testCodexMissingDefaultAuthFileIsUnknownNotSignedOut() {
        let missing = makeProbe(files: ["/opt/homebrew/bin/codex"], declaredAgents: [
            AgentCandidate(
                id: "codex",
                displayName: "Codex",
                command: "codex",
                signInCommand: "codex login",
                credentialPaths: [".codex/auth.json"],
                authStateMayBeElsewhere: true
            ),
        ]).inspect().agent
        XCTAssertEqual(missing.status, .unknown)

        let auth = home.appendingPathComponent(".codex/auth.json").path
        let present = makeProbe(
            files: ["/opt/homebrew/bin/codex", auth],
            declaredAgents: [
                AgentCandidate(
                    id: "codex",
                    displayName: "Codex",
                    command: "codex",
                    signInCommand: "codex login",
                    credentialPaths: [".codex/auth.json"],
                    authStateMayBeElsewhere: true
                ),
            ]
        ).inspect().agent
        XCTAssertEqual(present.status, .ready)
    }

    func testDeclaredPathDoesNotFallBackToExtraDirectories() {
        let acme = AgentCandidate(
            id: "acme",
            displayName: "Acme",
            command: "PATH=/opt/agents/bin acmebot",
            executable: "acmebot",
            signInCommand: "acmebot login",
            credentialPaths: []
        )
        // A Homebrew copy in an extra directory must not shadow the declared PATH.
        let item = OnboardingProbe(
            bundleURL: bundle,
            homeDirectory: home,
            pathEnvironment: "/usr/bin",
            fileExists: { $0 == "/opt/homebrew/bin/acmebot" },
            isExecutable: { $0 == "/opt/homebrew/bin/acmebot" },
            isRegularFile: { _ in true },
            declaredAgents: [acme]
        ).inspect().agent
        XCTAssertEqual(item.status, .needsSetup)
        XCTAssertEqual(item.action, .openURL("https://docs.claude.com/en/docs/claude-code/setup"))
    }

    func testAgentDetectionAndSignInHonorTheDeclaredPaths() {
        let acme = AgentCandidate(
            id: "acme",
            displayName: "Acme",
            command: "PATH=/opt/agents/bin acmebot --flag",
            executable: "acmebot",
            signInCommand: "PATH=/opt/agents/auth acme-auth login",
            signInArgv: ["PATH=/opt/agents/auth", "acme-auth", "login"],
            credentialPaths: [".acme/auth.json"]
        )
        let declared = ["/opt/agents/bin/acmebot", "/opt/agents/auth/acme-auth"]
        let installed = OnboardingProbe(
            bundleURL: bundle,
            homeDirectory: home,
            pathEnvironment: "/usr/bin",
            fileExists: { declared.contains($0) },
            isExecutable: { declared.contains($0) },
            isRegularFile: { declared.contains($0) },
            fileContents: { _ in Data("{}".utf8) },
            keychainHas: { _ in false },
            declaredAgents: [acme]
        ).inspect().agent
        XCTAssertEqual(installed.status, .needsSetup)
        XCTAssertEqual(
            installed.action,
            .openAgentSignIn(
                agent: "Acme",
                command: "PATH='/opt/agents/auth' '/opt/agents/auth/acme-auth' 'login'"
            )
        )

        // A missing sign-in helper keeps its declared name and never runs the Agent.
        let missingHelper = AgentCandidate(
            id: "acme",
            displayName: "Acme",
            command: "acmebot",
            executable: "acmebot",
            signInCommand: "acme-auth login",
            signInArgv: ["acme-auth", "login"],
            credentialPaths: []
        )
        let missing = makeProbe(
            files: ["/opt/homebrew/bin/acmebot"],
            declaredAgents: [missingHelper]
        ).inspect().agent
        XCTAssertEqual(missing.status, .unknown)
        XCTAssertEqual(
            missing.action,
            .openAgentSignIn(agent: "Acme", command: "'acme-auth' 'login'")
        )
    }

    func testAgentListComesFromAoeAgentsJson() {
        let aoe = bundle.appendingPathComponent("Contents/Resources/bin/aoe").path
        let claude = "/opt/homebrew/bin/claude"
        let credentials = home.appendingPathComponent(".claude/.credentials.json").path
        let runner = FakeRunner()
        runner.handler = { invocation in
            XCTAssertEqual(invocation.arguments, ["agents", "--json", "--internal-catalog"])
            return CommandResult(
                stdout: """
                [{"id":"claude","display_name":"Claude Code","command":"claude",\
                "install_hint":"","sign_in_command":"claude auth login",\
                "credential_paths":[".claude/.credentials.json"],\
                "keychain_service":"Claude Code-credentials"}]
                """,
                stderr: "",
                exitCode: 0
            )
        }
        let probe = OnboardingProbe(
            runner: runner,
            bundleURL: bundle,
            homeDirectory: home,
            pathEnvironment: "/usr/bin",
            fileExists: { [aoe, claude, credentials].contains($0) },
            isExecutable: { [aoe, claude].contains($0) },
            isRegularFile: { [aoe, claude, credentials].contains($0) },
            fileContents: { path in
                path == credentials ? Data("{\"token\":\"x\"}".utf8) : nil
            },
            keychainHas: { _ in false }
        )
        XCTAssertEqual(probe.inspect().agent.status, .ready)
        XCTAssertEqual(runner.deadlines, [OnboardingProbe.probeDeadline])
    }

    func testTailscaleChecklistStates() {
        let cli = "/opt/homebrew/bin/tailscale"
        let app = "/Applications/Tailscale.app"
        let missing = makeProbe(files: []).inspect().tailscale
        XCTAssertEqual(missing.status, .needsSetup)
        XCTAssertEqual(missing.action, .openURL("https://tailscale.com/download/mac"))

        let runner = FakeRunner()
        runner.handler = { invocation in
            XCTAssertEqual(invocation.arguments, ["status", "--json"])
            return CommandResult(
                stdout: #"{"BackendState":"Running","Self":{"DNSName":"mac.example.ts.net."}}"#,
                stderr: "",
                exitCode: 0
            )
        }
        let connected = makeProbe(files: [cli], runner: runner).inspect().tailscale
        XCTAssertEqual(connected.status, .ready)
        XCTAssertTrue(connected.detail.contains("mac.example.ts.net"))
        XCTAssertEqual(runner.deadlines, [OnboardingProbe.probeDeadline])

        let loginRunner = FakeRunner()
        loginRunner.handler = { _ in
            CommandResult(stdout: #"{"BackendState":"NeedsLogin"}"#, stderr: "", exitCode: 0)
        }
        let appLogin = makeProbe(files: [cli, app], runner: loginRunner).inspect().tailscale
        XCTAssertEqual(appLogin.action, .openApplication("/Applications/Tailscale.app"))

        let cliLogin = makeProbe(files: [cli], runner: loginRunner).inspect().tailscale
        XCTAssertEqual(
            cliLogin.action,
            .openAgentSignIn(agent: "Tailscale", command: "'/opt/homebrew/bin/tailscale' up")
        )

        let failingRunner = FakeRunner()
        failingRunner.handler = { _ in
            CommandResult(stdout: "", stderr: "failed to connect to local tailscaled", exitCode: 1)
        }
        let unavailable = makeProbe(files: [cli], runner: failingRunner).inspect().tailscale
        XCTAssertEqual(unavailable.status, .unknown)
        XCTAssertEqual(unavailable.action, .retry)
    }

    func testCloudflareTunnelDaemonIsReadyWithItsPublishedURL() {
        let cli = "/opt/homebrew/bin/tailscale"
        let runner = FakeRunner()
        runner.handler = { _ in
            CommandResult(
                stdout: #"{"BackendState":"Running","Self":{"DNSName":"mac.example.ts.net."}}"#,
                stderr: "",
                exitCode: 0
            )
        }
        let url = "https://quiet-lake.trycloudflare.com"
        let status = DaemonStatus(
            running: true,
            mode: "tunnel",
            urls: [DaemonURL(label: nil, url: url)],
            known: true
        )
        let item = makeProbe(files: [cli], runner: runner)
            .inspect(daemonStatus: status)
            .tailscale
        XCTAssertEqual(item.status, .ready)
        XCTAssertTrue(item.detail.contains(url), item.detail)
        XCTAssertNil(item.action)
    }

    func testWithdrawnTailnetRouteOffersTheRestartAction() {
        let cli = "/opt/homebrew/bin/tailscale"
        let runner = FakeRunner()
        runner.handler = { _ in
            CommandResult(
                stdout: #"{"BackendState":"Running","Self":{"DNSName":"mac.example.ts.net."}}"#,
                stderr: "",
                exitCode: 0
            )
        }
        // The route warning comes without a tailnet URL and in local mode.
        let status = DaemonStatus(
            running: true,
            mode: "local",
            warnings: [
                "Tailscale Serve no longer routes to this dashboard. It is reachable from this machine only. Restart Remote Access to publish the tailnet link again."
            ],
            known: true
        )
        let item = makeProbe(files: [cli], runner: runner)
            .inspect(daemonStatus: status)
            .tailscale
        XCTAssertEqual(item.status, .needsSetup)
        XCTAssertEqual(item.actionTitle, "Restart")
        XCTAssertEqual(item.action, .restartDaemon)
        XCTAssertTrue(item.detail.contains("no longer routes"))
    }
}
