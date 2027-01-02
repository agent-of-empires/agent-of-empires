import CryptoKit
import Foundation

/// Where the app keeps the `aoe` binary it installed and the record of the
/// Daemon it started.
public enum MacAppStorage {
    public static func supportDirectory(
        fileManager: FileManager = .default
    ) -> URL {
        let base = fileManager.urls(for: .applicationSupportDirectory, in: .userDomainMask).first
            ?? fileManager.homeDirectoryForCurrentUser.appendingPathComponent("Library/Application Support")
        return base.appendingPathComponent("Agent of Empires", isDirectory: true)
    }
}

/// Copies the `aoe` bundled inside the app to a stable writable location and
/// replaces that copy when an app update ships a different binary.
public enum BinaryInstaller {
    public static func install(bundled: URL, supportDirectory: URL) throws -> URL {
        let destinationDirectory = supportDirectory.appendingPathComponent("bin", isDirectory: true)
        let destination = destinationDirectory.appendingPathComponent("aoe")
        if bundled.standardizedFileURL.path == destination.standardizedFileURL.path {
            return destination
        }
        let fileManager = FileManager.default
        let destinationExists = fileManager.fileExists(atPath: destination.path)
        if destinationExists
            && fileManager.contentsEqual(atPath: bundled.path, andPath: destination.path)
        {
            return destination
        }
        try fileManager.createDirectory(
            at: destinationDirectory,
            withIntermediateDirectories: true
        )
        let temporary = destinationDirectory.appendingPathComponent("aoe.tmp")
        try? fileManager.removeItem(at: temporary)
        try fileManager.copyItem(at: bundled, to: temporary)
        if destinationExists {
            _ = try fileManager.replaceItemAt(destination, withItemAt: temporary)
        } else {
            try fileManager.moveItem(at: temporary, to: destination)
        }
        try fileManager.setAttributes(
            [.posixPermissions: 0o755],
            ofItemAtPath: destination.path
        )
        return destination
    }

    /// A content hash of the executable, so a changed build is noticed even
    /// when its version string is the same.
    public static func fingerprint(of url: URL) -> String? {
        guard let handle = try? FileHandle(forReadingFrom: url) else { return nil }
        defer { try? handle.close() }
        var hasher = SHA256()
        do {
            while let chunk = try handle.read(upToCount: 1 << 20), !chunk.isEmpty {
                hasher.update(data: chunk)
            }
        } catch {
            return nil
        }
        return hasher.finalize().map { String(format: "%02x", $0) }.joined()
    }
}

/// The Daemon this app started. Its presence with a different version tells a
/// new app version that the running Daemon still uses the old binary.
public struct OwnedDaemon: Codable, Equatable, Sendable {
    public let pid: Int
    public let version: String?
    /// The process incarnation token reported with the launch and by status.
    public let identity: String?
    /// Fingerprint of the installed binary that launched the Daemon.
    public let build: String?

    public init(pid: Int, version: String?, identity: String? = nil, build: String? = nil) {
        self.pid = pid
        self.version = version
        self.identity = identity
        self.build = build
    }

    public init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        pid = try container.decode(Int.self, forKey: .pid)
        version = try container.decodeIfPresent(String.self, forKey: .version)
        identity = try container.decodeIfPresent(String.self, forKey: .identity)
        build = try container.decodeIfPresent(String.self, forKey: .build)
    }
}

public enum DaemonMarker {
    public static func load(from url: URL) -> OwnedDaemon? {
        guard let data = try? Data(contentsOf: url) else { return nil }
        return try? JSONDecoder().decode(OwnedDaemon.self, from: data)
    }

    public static func save(_ marker: OwnedDaemon, to url: URL) throws {
        let data = try JSONEncoder().encode(marker)
        let directory = url.deletingLastPathComponent()
        try FileManager.default.createDirectory(
            at: directory,
            withIntermediateDirectories: true
        )
        try data.write(to: url, options: .atomic)
    }

    public static func clear(at url: URL) {
        try? FileManager.default.removeItem(at: url)
    }
}
