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
            credentialPaths: [".codex/auth.json"]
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
            isExecutable: { _ in false }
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

    func testAgentListComesFromAoeAgentsJson() {
        let aoe = bundle.appendingPathComponent("Contents/Resources/bin/aoe").path
        let claude = "/opt/homebrew/bin/claude"
        let credentials = home.appendingPathComponent(".claude/.credentials.json").path
        let runner = FakeRunner()
        runner.handler = { invocation in
            XCTAssertEqual(invocation.arguments, ["agents", "--json"])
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
            fileContents: { path in
                path == credentials ? Data("{\"token\":\"x\"}".utf8) : nil
            },
            keychainHas: { _ in false }
        )
        XCTAssertEqual(probe.inspect().agent.status, .ready)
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
}
