import Foundation

/// Finds the Tailscale command the Daemon uses for `--tailnet`.
public enum Tailscale {
    /// How long the `tailscale status` probe may take before the client
    /// counts as unusable.
    public static let probeDeadline: TimeInterval = 5

    /// Tailscale's `tailscale` command on the PATH the child `aoe` process gets.
    public static func cliPath(
        pathEnvironment: String? = ProcessInfo.processInfo.environment["PATH"],
        fileExists: (String) -> Bool = FileManager.default.fileExists(atPath:),
        isExecutable: (String) -> Bool = FileManager.default.isExecutableFile(atPath:)
    ) -> URL? {
        let childPath = ChildEnvironment.localValue(
            current: ["PATH": pathEnvironment ?? ""]
        )["PATH"] ?? ""
        for entry in childPath.split(separator: ":") {
            let directory = String(entry)
            guard !directory.isEmpty else { continue }
            let candidate = URL(fileURLWithPath: directory)
                .appendingPathComponent("tailscale").path
            if fileExists(candidate), isExecutable(candidate) {
                return URL(fileURLWithPath: candidate)
            }
        }
        return nil
    }

    public static func isInstalled(
        pathEnvironment: String? = ProcessInfo.processInfo.environment["PATH"],
        fileExists: (String) -> Bool = FileManager.default.fileExists(atPath:),
        isExecutable: (String) -> Bool = FileManager.default.isExecutableFile(atPath:)
    ) -> Bool {
        cliPath(
            pathEnvironment: pathEnvironment,
            fileExists: fileExists,
            isExecutable: isExecutable
        ) != nil
    }

    /// Whether the Tailscale CLI exists and its backend is running, so
    /// `--tailnet` can publish this Mac. A stopped or signed-out client must
    /// not make every Daemon start fail.
    public static func isUsable(
        pathEnvironment: String? = ProcessInfo.processInfo.environment["PATH"],
        fileExists: (String) -> Bool = FileManager.default.fileExists(atPath:),
        isExecutable: (String) -> Bool = FileManager.default.isExecutableFile(atPath:),
        runner: CommandRunning = SystemCommandRunner()
    ) -> Bool {
        guard
            let cli = cliPath(
                pathEnvironment: pathEnvironment,
                fileExists: fileExists,
                isExecutable: isExecutable
            )
        else {
            return false
        }
        let environment = ChildEnvironment.localValue(
            current: ["PATH": pathEnvironment ?? ""]
        )
        guard
            let result = try? runner.run(
                executable: cli,
                arguments: ["status", "--json"],
                stdin: nil,
                environment: environment,
                deadline: probeDeadline
            ),
            result.exitCode == 0,
            let data = result.stdout.data(using: .utf8),
            let object = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
            let state = object["BackendState"] as? String
        else {
            return false
        }
        return state == "Running"
    }

    /// Whether the Tailscale app bundle is installed. The app bundle's
    /// `Tailscale` helper is not named `tailscale`, so it cannot serve the
    /// child's `--tailnet` lookup.
    public static func appPath(
        homeDirectory: URL = FileManager.default.homeDirectoryForCurrentUser,
        fileExists: (String) -> Bool = FileManager.default.fileExists(atPath:)
    ) -> URL? {
        let candidates = [
            "/Applications/Tailscale.app",
            homeDirectory.appendingPathComponent("Applications/Tailscale.app").path,
        ]
        return candidates.first(where: fileExists).map(URL.init(fileURLWithPath:))
    }

    public static func appInstalled(
        homeDirectory: URL = FileManager.default.homeDirectoryForCurrentUser,
        fileExists: (String) -> Bool = FileManager.default.fileExists(atPath:)
    ) -> Bool {
        appPath(homeDirectory: homeDirectory, fileExists: fileExists) != nil
    }
}
