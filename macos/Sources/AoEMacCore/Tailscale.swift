import Foundation

/// Finds the Tailscale command the Daemon uses for `--tailnet`.
public enum Tailscale {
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
