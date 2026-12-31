import UIKit

/// The size of everything, in the View menu of the Mac's menu bar. A page answers the same keys itself, so one press can
/// arrive from both; `src/size.ts` counts it once.
@MainActor
enum SizeMenu {
  static var onPick: ((Int) -> Void)?
  private static var shown = false
  private static var larger = true
  private static var smaller = true

  /// Puts the entries there, or greys out what can't go further.
  static func show(larger: Bool, smaller: Bool) {
    guard #available(iOS 26.0, *) else { return }
    if shown && larger == Self.larger && smaller == Self.smaller { return }
    (Self.larger, Self.smaller) = (larger, smaller)
    if shown { return UIMainMenuSystem.shared.setNeedsRebuild() }
    shown = true
    UIMainMenuSystem.shared.setBuildConfiguration(.init()) { builder in
      MainActor.assumeIsolated {
        // Format, Font has Bigger and Smaller with the same keys, and then neither gets them.
        builder.remove(menu: .textSize)
        builder.insertChild(menu(), atStartOfMenu: .view)
      }
    }
  }

  private static func menu() -> UIMenu {
    UIMenu(options: .displayInline, children: [
      entry("Make Text Bigger", "+", #selector(UIApplication.aoeLargerText), larger),
      entry("Make Text Normal Size", "0", #selector(UIApplication.aoeNormalText), true),
      entry("Make Text Smaller", "-", #selector(UIApplication.aoeSmallerText), smaller),
    ])
  }

  private static func entry(_ title: String, _ key: String, _ action: Selector, _ on: Bool) -> UIKeyCommand {
    UIKeyCommand(title: title, action: action, input: key, modifierFlags: .command, attributes: on ? [] : .disabled)
  }
}

/// The application is asked last, so the entries work whatever has the keyboard.
extension UIApplication {
  @objc fileprivate func aoeLargerText() { SizeMenu.onPick?(1) }
  @objc fileprivate func aoeNormalText() { SizeMenu.onPick?(0) }
  @objc fileprivate func aoeSmallerText() { SizeMenu.onPick?(-1) }
}
