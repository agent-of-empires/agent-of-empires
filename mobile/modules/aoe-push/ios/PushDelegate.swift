import ExpoModulesCore
import UserNotifications

/// The number on the app's icon: what waits on all servers together.
enum IconNumber {
  /// Leaves the icon alone when the numbers can't be read. Someone who switched badges off sees nothing.
  static func show(then done: @escaping () -> Void = {}) {
    guard let total = PushStore.total() else { return done() }
    UNUserNotificationCenter.current().setBadgeCount(total) { _ in done() }
  }
}

/// Hears a message without a text, by which a server corrects its number. iOS wakes the app for a moment, or starts it;
/// `App.tsx` loads nothing until someone opens it.
public class PushDelegate: ExpoAppDelegateSubscriber {
  public func applicationDidBecomeActive(_ application: UIApplication) { IconNumber.show() }

  public func application(
    _ application: UIApplication, didReceiveRemoteNotification userInfo: [AnyHashable: Any],
    fetchCompletionHandler done: @escaping (UIBackgroundFetchResult) -> Void
  ) {
    guard let message = PushStore.open(userInfo["body"] as? [String: Any]), let count = message.count else {
      return done(.noData)
    }
    try? PushStore.setCount(count, origin: message.record.origin)
    IconNumber.show { done(.newData) }
  }
}
