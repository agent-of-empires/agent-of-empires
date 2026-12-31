import Foundation

/// Finds the Tailscale command the Daemon uses for `--tailnet`.
public enum Tailscale {
    /// Tailscale's command line tool, from the app bundle or a package manager.
    public static func cliPath(
        homeDirectory: URL = FileManager.default.homeDirectoryForCurrentUser,
        pathEnvironment: String? = ProcessInfo.processInfo.environment["PATH"],
        fileExists: (String) -> Bool = FileManager.default.fileExists(atPath:)
    ) -> URL? {
        var candidates = [
            "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
            "/usr/local/bin/tailscale",
            "/opt/homebrew/bin/tailscale",
            homeDirectory.appendingPathComponent(".local/bin/tailscale").path,
        ]
        for entry in (pathEnvironment ?? "").split(separator: ":") {
            let directory = String(entry)
            if !directory.isEmpty {
                candidates.append(
                    URL(fileURLWithPath: directory).appendingPathComponent("tailscale").path
                )
            }
        }
        for candidate in candidates where fileExists(candidate) {
            return URL(fileURLWithPath: candidate)
        }
        return nil
    }

    public static func isInstalled(
        homeDirectory: URL = FileManager.default.homeDirectoryForCurrentUser,
        pathEnvironment: String? = ProcessInfo.processInfo.environment["PATH"],
        fileExists: (String) -> Bool = FileManager.default.fileExists(atPath:)
    ) -> Bool {
        cliPath(
            homeDirectory: homeDirectory,
            pathEnvironment: pathEnvironment,
            fileExists: fileExists
        ) != nil
    }
}
