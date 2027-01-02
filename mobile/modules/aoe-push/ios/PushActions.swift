import Foundation
#if canImport(UserNotifications)
import UserNotifications

/// The choices and text input one notification offers. Each action set gets its own category, so an older
/// notification keeps the choices it was delivered with.
enum PushActions {
  private static let prefix = "aoe."

  static func category(for text: PushText) -> UNNotificationCategory? {
    guard let actions = text.actions, !actions.isEmpty else { return nil }
    let list: [UNNotificationAction] = actions.map { action in
      if action.input == true {
        return UNTextInputNotificationAction(
          identifier: action.action,
          title: action.title,
          options: [.foreground],
          textInputButtonTitle: "Send",
          textInputPlaceholder: action.placeholder ?? "Write a reply")
      }
      return UNNotificationAction(identifier: action.action, title: action.title, options: [.foreground])
    }
    return UNNotificationCategory(
      identifier: identifier(for: actions), actions: list, intentIdentifiers: [], options: [])
  }

  /// A stable short hash of the actions, within the length iOS allows a category identifier.
  static func identifier(for actions: [PushTextAction]) -> String {
    var hash: UInt64 = 0xcbf29ce484222325
    for action in actions {
      for part in [action.action, action.title, action.input == true ? "1" : "0", action.placeholder ?? ""] {
        for byte in part.utf8 {
          hash ^= UInt64(byte)
          hash = hash &* 0x100000001b3
        }
        hash ^= 0xff
        hash = hash &* 0x100000001b3
      }
    }
    return prefix + String(hash, radix: 16)
  }

  /// Adds this category beside the existing ones, then lets the notification be shown.
  static func register(_ category: UNNotificationCategory, completion: @escaping () -> Void) {
    let center = UNUserNotificationCenter.current()
    center.getNotificationCategories { categories in
      var merged = categories.filter { $0.identifier != category.identifier }
      merged.insert(category)
      center.setNotificationCategories(merged)
      completion()
    }
  }
}
#endif
