import XCTest
@testable import AoEMacCore

final class PairingTests: XCTestCase {
    private let binary = URL(fileURLWithPath: "/Applications/AoE.app/Contents/Resources/bin/aoe")

    func testDeviceCodeStateParsesEveryState() {
        XCTAssertEqual(
            DeviceCodeState(json: #"{"state":"open","expires_in_secs":90}"#),
            .open(expiresInSecs: 90)
        )
        XCTAssertEqual(
            DeviceCodeState(
                json: #"{"state":"claimed","number":42,"user_agent":"aoe · iOS","ip":"100.64.0.2","expires_in_secs":60}"#
            ),
            .claimed(number: 42, device: "aoe · iOS", ip: "100.64.0.2", expiresInSecs: 60)
        )
        XCTAssertEqual(DeviceCodeState(json: #"{"state":"allowed"}"#), .allowed)
        XCTAssertEqual(DeviceCodeState(json: #"{"state":"signed_in"}"#), .signedIn)
        XCTAssertEqual(DeviceCodeState(json: #"{"state":"too_many_guesses"}"#), .tooManyGuesses)
        XCTAssertEqual(DeviceCodeState(json: #"{"state":"ended"}"#), .ended)
        XCTAssertNil(DeviceCodeState(json: "not json"))
        XCTAssertNil(DeviceCodeState(json: #"{"state":"surprise"}"#))
    }

    func testPairingClientDrivesPairCommands() throws {
        let runner = FakeRunner()
        var calls: [String] = []
        runner.handler = { invocation in
            calls.append(invocation.arguments.joined(separator: " "))
            switch invocation.arguments.dropFirst().first {
            case "create":
                return CommandResult(
                    stdout: #"{"id":"abc","code":"BCDF-GHJK","address":"https://mac.example.ts.net","link":"https://mac.example.ts.net/login#code=BCDF-GHJK","qr_svg":null,"expires_in_secs":120}"#,
                    stderr: "",
                    exitCode: 0
                )
            case "status":
                return CommandResult(stdout: #"{"state":"open","expires_in_secs":80}"#, stderr: "", exitCode: 0)
            case "close":
                return CommandResult(stdout: #"{"ok":true,"state":"closed"}"#, stderr: "", exitCode: 0)
            default:
                return CommandResult(stdout: #"{"ok":true}"#, stderr: "", exitCode: 0)
            }
        }
        let client = PairingClient(binary: binary, runner: runner)
        let code = try client.create()
        XCTAssertEqual(code.id, "abc")
        XCTAssertEqual(try client.status(id: "abc"), .open(expiresInSecs: 80))
        try client.allow(id: "abc")
        XCTAssertEqual(try client.close(id: "abc"), .closed)
        XCTAssertEqual(calls, [
            "pair create --json",
            "pair status abc --json",
            "pair allow abc --json",
            "pair close abc --json",
        ])
        XCTAssertEqual(runner.invocations.first?.executable, binary)
        XCTAssertEqual(runner.deadlines, [25, 15, 15, 15])
    }

    func testPairingClientReportsDaemonRefusalAndEndedCode() {
        let runner = FakeRunner()
        runner.handler = { invocation in
            if invocation.arguments.contains("status") {
                return CommandResult(
                    stdout: #"{"state":"ended"}"#,
                    stderr: "",
                    exitCode: 0
                )
            }
            return CommandResult(
                stdout: "",
                stderr: "Error: This dashboard's address only works on this computer.\n",
                exitCode: 1
            )
        }
        let client = PairingClient(binary: binary, runner: runner)
        XCTAssertEqual(try client.status(id: "abc"), .ended)
        XCTAssertThrowsError(try client.create()) { error in
            XCTAssertEqual(
                error.localizedDescription,
                "This dashboard's address only works on this computer."
            )
        }
    }

    func testPairingClientReportsATimeoutAsAnUnknownOutcome() {
        let runner = FakeRunner()
        runner.handler = { _ in throw CommandTimeoutError(seconds: 15) }
        let client = PairingClient(binary: binary, runner: runner)
        XCTAssertThrowsError(try client.allow(id: "abc")) { error in
            XCTAssertEqual(error as? PairingError, .timedOut)
            XCTAssertEqual(
                error.localizedDescription,
                "The Daemon did not answer in time. The result is unknown; try again."
            )
        }
        XCTAssertThrowsError(try client.close(id: "abc")) { error in
            XCTAssertEqual(error as? PairingError, .timedOut)
        }
        XCTAssertEqual(runner.deadlines, [15, 15])
    }

    func testPairingClientReportsCloseOutcome() throws {
        let runner = FakeRunner()
        runner.handler = { _ in
            CommandResult(
                stdout: #"{"ok":false,"state":"allowed"}"#,
                stderr: "",
                exitCode: 0
            )
        }
        let client = PairingClient(binary: binary, runner: runner)
        XCTAssertEqual(try client.close(id: "abc"), .alreadyApproved(.allowed))

        let endedRunner = FakeRunner()
        endedRunner.handler = { _ in
            CommandResult(
                stdout: #"{"ok":true,"state":"ended"}"#,
                stderr: "",
                exitCode: 0
            )
        }
        let endedClient = PairingClient(binary: binary, runner: endedRunner)
        XCTAssertEqual(try endedClient.close(id: "abc"), .alreadyEnded)
    }
}
