import UserNotifications

/// Runs when a message arrives, also with the app closed. It shows what was encrypted for this phone, and a neutral
/// text for anything else. Nothing of the content it gets is passed on.
final class NotificationService: UNNotificationServiceExtension {
  override func didReceive(
    _ request: UNNotificationRequest, withContentHandler show: @escaping (UNNotificationContent) -> Void
  ) {
    let content = UNMutableNotificationContent()
    content.title = "aoe"
    content.body = "You have a new notification"
    content.sound = .default
    // Expo passes `data` on as `body`.
    guard let message = PushStore.open(request.content.userInfo["body"] as? [String: Any]) else {
      return show(content)
    }
    // The app opens it once more after a tap.
    content.userInfo = request.content.userInfo
    if let text = message.text {
      content.title = text.title
      content.subtitle = message.record.name
      content.body = text.body
    }
    if let count = message.count {
      try? PushStore.setCount(count, origin: message.record.origin)
      content.badge = PushStore.total().map { NSNumber(value: $0) }
    }
    // The category must be registered before the notification is shown, or iOS hides its actions.
    if let text = message.text, let category = PushActions.category(for: text) {
      content.categoryIdentifier = category.identifier
      PushActions.register(category) { show(content) }
      return
    }
    show(content)
  }
}
