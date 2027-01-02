import Foundation

/// Generates the Daemon login passphrase the Mac app keeps in the Keychain.
public enum Passphrase {
    /// Letters that do not look alike, so a passphrase can be read off a screen.
    public static let alphabet = Array(
        "ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789"
    )

    public static func generate(length: Int = 32) -> String {
        var generator = SystemRandomNumberGenerator()
        return String((0..<length).map { _ in
            alphabet[Int.random(in: 0..<alphabet.count, using: &generator)]
        })
    }
}
