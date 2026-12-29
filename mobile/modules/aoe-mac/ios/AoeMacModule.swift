import ExpoModulesCore
import UIKit

public class AoeMacModule: Module {
  public func definition() -> ModuleDefinition {
    Name("AoeMac")

    Constant("onMac") { ProcessInfo.processInfo.isiOSAppOnMac }

    // macOS shows it in the bar of the app's window.
    AsyncFunction("setWindowTitle") { (title: String) in
      for scene in UIApplication.shared.connectedScenes { scene.title = title }
    }.runOnQueue(.main)

    // Heard by modules/page-top/ios/PageSound.m, which records on a Mac.
    AsyncFunction("coverPages") { (covered: Bool) in
      NotificationCenter.default.post(name: Notification.Name("AoePagesCovered"), object: covered)
    }.runOnQueue(.main)

    Events("onSize")

    AsyncFunction("showSizeMenu") { (larger: Bool, smaller: Bool) in
      MainActor.assumeIsolated {
        SizeMenu.onPick = { [weak self] by in self?.sendEvent("onSize", ["by": by]) }
        SizeMenu.show(larger: larger, smaller: smaller)
      }
    }.runOnQueue(.main)
  }
}
