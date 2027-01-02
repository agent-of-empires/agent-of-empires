import Foundation

/// Finds the `aoe` executable the Mac app drives.
public enum BinaryLocator {
    /// A bundled binary wins, then the places installers put `aoe`, then `PATH`.
    public static func locate(
        bundleURL: URL?,
        homeDirectory: URL,
        pathEnvironment: String?,
        fileExists: (String) -> Bool = FileManager.default.fileExists(atPath:),
        isExecutable: (String) -> Bool = FileManager.default.isExecutableFile(atPath:),
        isRegularFile: (String) -> Bool = { path in
            var isDirectory: ObjCBool = false
            return FileManager.default.fileExists(atPath: path, isDirectory: &isDirectory)
                && !isDirectory.boolValue
        }
    ) -> URL? {
        var candidates: [String] = []
        if let bundleURL {
            candidates.append(
                bundleURL.appendingPathComponent("Contents/Resources/bin/aoe").path
            )
            candidates.append(
                bundleURL.appendingPathComponent("Contents/Resources/aoe").path
            )
        }
        candidates.append(homeDirectory.appendingPathComponent(".local/bin/aoe").path)
        candidates.append("/opt/homebrew/bin/aoe")
        candidates.append("/usr/local/bin/aoe")
        let pathEntries = (pathEnvironment ?? "")
            .split(separator: ":")
            .map(String.init)
            .filter { !$0.isEmpty }
        for entry in pathEntries {
            candidates.append(
                URL(fileURLWithPath: entry).appendingPathComponent("aoe").path
            )
        }
        for candidate in candidates where fileExists(candidate)
            && isExecutable(candidate) && isRegularFile(candidate) {
            return URL(fileURLWithPath: candidate)
        }
        return nil
    }

    /// Finds an executable by name in the candidate directories the Mac app
    /// searches, with the bundled directory first.
    public static func locate(
        tool name: String,
        extraDirectories: [String],
        pathEnvironment: String?,
        fileExists: (String) -> Bool = FileManager.default.fileExists(atPath:),
        isExecutable: (String) -> Bool = FileManager.default.isExecutableFile(atPath:),
        isRegularFile: (String) -> Bool = { path in
            var isDirectory: ObjCBool = false
            return FileManager.default.fileExists(atPath: path, isDirectory: &isDirectory)
                && !isDirectory.boolValue
        }
    ) -> URL? {
        if name.contains("/") {
            return fileExists(name) ? URL(fileURLWithPath: name) : nil
        }
        var directories = extraDirectories
        directories.append(contentsOf: (pathEnvironment ?? "")
            .split(separator: ":")
            .map(String.init)
            .filter { !$0.isEmpty })
        for directory in directories {
            let candidate = URL(fileURLWithPath: directory).appendingPathComponent(name).path
            if fileExists(candidate), isExecutable(candidate), isRegularFile(candidate) {
                return URL(fileURLWithPath: candidate)
            }
        }
        return nil
    }

}

/// The environment a child `aoe` gets: Finder-launched apps have a minimal
/// `PATH`, so Homebrew and user bin directories are added in front of it.
public enum ChildEnvironment {
    public static let extraPathEntries = ["/opt/homebrew/bin", "/usr/local/bin"]
    public static let daemonOverrideKeys = ["AOE_DAEMON_URL", "AOE_DAEMON_TOKEN"]

    public static func value(current: [String: String]) -> [String: String] {
        var environment = current
        let home = FileManager.default.homeDirectoryForCurrentUser
        let bundled = Bundle.main.bundleURL
            .appendingPathComponent("Contents/Resources/bin").path
        let userEntries = [
            home.appendingPathComponent(".local/bin").path,
            home.appendingPathComponent(".opencode/bin").path,
            bundled,
        ]
        let existing = (current["PATH"] ?? "")
            .split(separator: ":")
            .map(String.init)
            .filter { !$0.isEmpty }
        var merged: [String] = []
        for entry in extraPathEntries + userEntries + existing where !merged.contains(entry) {
            merged.append(entry)
        }
        environment["PATH"] = merged.joined(separator: ":")
        return environment
    }

    /// The child environment for local Daemon commands. A remote override in
    /// the app's environment must not make status talk to another machine
    /// while stop and restart act on the local Daemon.
    public static func localValue(current: [String: String]) -> [String: String] {
        var environment = value(current: current)
        for key in daemonOverrideKeys {
            environment.removeValue(forKey: key)
        }
        return environment
    }
}
