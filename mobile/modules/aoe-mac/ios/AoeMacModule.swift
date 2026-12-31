import ExpoModulesCore
import UIKit

public class AoeMacModule: Module {
  public func definition() -> ModuleDefinition {
    Name("AoeMac")

    Constant("onMac") { ProcessInfo.processInfo.isiOSAppOnMac }

    // An earlier build has no such view (src/MacCamera.tsx).
    Constant("hasCamera") { true }

    // The first view here is the one that JavaScript gets without a name.
    View(MacCameraView.self) {
      Events("onCameras", "onScanned", "onFailed")
      Prop("camera") { (view: MacCameraView, id: String?) in view.camera = id }
    }

    // Nor this one (src/MacPanel.tsx).
    Constant("hasEscape") { true }

    View(EscapeView.self) { Events("onEscape") }

    // macOS shows it in the bar of the app's window.
    AsyncFunction("setWindowTitle") { (title: String) in
      for scene in UIApplication.shared.connectedScenes { scene.title = title }
    }.runOnQueue(.main)

    // Heard by modules/page-top/ios/PageSound.m, which records on a Mac.
    AsyncFunction("coverPages") { (covered: Bool) in
      NotificationCenter.default.post(name: Notification.Name("AoePagesCovered"), object: covered)
    }.runOnQueue(.main)

    // On every device. Says whether nothing is left.
    AsyncFunction("clearServer") { (origin: URL, others: [URL]) async -> Bool in
      await ServerData.clear(origin, others: others)
    }

    // The yes that modules/page-top/ios/PageTop.m keeps, on every device.
    AsyncFunction("forgetMicrophone") { (server: String) in
      let key = "microphone-servers"
      let allowed = UserDefaults.standard.stringArray(forKey: key) ?? []
      UserDefaults.standard.set(allowed.filter { $0 != server }, forKey: key)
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
