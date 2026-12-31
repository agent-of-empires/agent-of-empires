import XCTest
@testable import AoEMacCore

final class OnboardingTests: XCTestCase {
    private let home = URL(fileURLWithPath: "/Users/ada")
    private let bundle = URL(fileURLWithPath: "/Applications/Agent of Empires.app")

    private func makeProbe(
        files: Set<String>,
        keychain: Set<String> = [],
        runner: FakeRunner = FakeRunner()
    ) -> OnboardingProbe {
        OnboardingProbe(
            runner: runner,
            bundleURL: bundle,
            homeDirectory: home,
            pathEnvironment: "/usr/bin",
            fileExists: { files.contains($0) },
            keychainHas: { keychain.contains($0) }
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
    }

    func testAgentDetectionNeedsASignedInAgent() {
        let installedOnly = makeProbe(files: ["/opt/homebrew/bin/claude"])
        let notSignedIn = installedOnly.inspect().agent
        XCTAssertEqual(notSignedIn.status, .needsSetup)
        XCTAssertEqual(
            notSignedIn.action,
            .openAgentSignIn(agent: "Claude Code", command: "claude")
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

        let none = makeProbe(files: []).inspect().agent
        XCTAssertEqual(none.status, .needsSetup)
        XCTAssertNil(none.action)
    }

    func testTailscaleChecklistStates() {
        let cli = "/Applications/Tailscale.app/Contents/MacOS/Tailscale"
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
        let needsLogin = makeProbe(files: [cli], runner: loginRunner).inspect().tailscale
        XCTAssertEqual(needsLogin.action, .openApplication("Tailscale"))
    }
}
