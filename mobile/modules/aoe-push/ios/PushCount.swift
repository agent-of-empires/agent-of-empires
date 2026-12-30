import Foundation

/// How much waits for the user on one server, for the number on the app's icon. A server sends only its own.
struct PushCount: Codable, Equatable {
  let badge: Int
  /// The server's clock, in milliseconds.
  let badgeAt: Double

  /// From what a message holds. Nil for none and for a strange one, which then costs nothing else of the message.
  init?(in content: Data) {
    guard let read = try? JSONDecoder().decode(Self.self, from: content), (0...9_999).contains(read.badge),
      read.badgeAt > 0
    else { return nil }
    self = read
  }

  /// Messages can arrive in another order than they were sent. A server's clock that was ahead and was set right since
  /// must not hold its number for good.
  func replaces(_ old: PushCount?, now: Date = Date()) -> Bool {
    guard let old else { return true }
    let ahead = old.badgeAt > (now.timeIntervalSince1970 + 600) * 1000
    return ahead || badgeAt >= old.badgeAt
  }
}
