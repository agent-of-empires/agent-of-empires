import AppKit
import Foundation

/// Opens a command in a Terminal window for steps the app cannot do itself,
/// such as an agent's own sign-in.
enum TerminalLauncher {
    static func run(command: String) {
        let script = """
        #!/bin/zsh
        export PATH="/opt/homebrew/bin:/usr/local/bin:$PATH"
        \(command)
        """
        let url = FileManager.default.temporaryDirectory
            .appendingPathComponent("aoe-onboarding-\(UUID().uuidString).command")
        do {
            try script.write(to: url, atomically: true, encoding: .utf8)
            try FileManager.default.setAttributes(
                [.posixPermissions: 0o755],
                ofItemAtPath: url.path
            )
            NSWorkspace.shared.open(url)
        } catch {
            return
        }
    }
}
