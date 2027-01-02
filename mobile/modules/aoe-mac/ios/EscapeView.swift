import ExpoModulesCore
import UIKit

/// Hears Esc for the panel in it, also while something in it is typed. The page below no longer has the keyboard.
final class EscapeView: ExpoView {
  let onEscape = EventDispatcher()

  override var canBecomeFirstResponder: Bool { true }

  override var keyCommands: [UIKeyCommand]? {
    let escape = UIKeyCommand(input: UIKeyCommand.inputEscape, modifierFlags: [], action: #selector(leave))
    escape.wantsPriorityOverSystemBehavior = true
    return [escape]
  }

  override func didMoveToWindow() {
    super.didMoveToWindow()
    if window != nil { becomeFirstResponder() }
  }

  @objc private func leave() { onEscape() }
}
