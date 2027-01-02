import ExpoModulesCore

public class AoePushModule: Module {
  public func definition() -> ModuleDefinition {
    Name("AoePush")

    // Set by app.config.ts together with the right to get notifications and the part that opens them.
    Constant("enabled") { Bundle.main.object(forInfoDictionaryKey: "AoePush") as? Bool ?? false }

    AsyncFunction("load") { (origin: String) -> [String: String]? in
      try PushStore.dropEarlierInstall()
      return try PushStore.record(origin: origin).map(AoePushModule.subscription)
    }

    AsyncFunction("create") { (origin: String, endpoint: String, name: String) -> [String: String] in
      try PushStore.dropEarlierInstall()
      let record = PushRecord(origin: origin, name: name, endpoint: endpoint, keys: PushKeys())
      // One that was left over would count again.
      try PushStore.clearCount(origin: origin)
      try PushStore.save(record)
      return try AoePushModule.subscription(record)
    }

    AsyncFunction("rename") { (origin: String, name: String) in try PushStore.rename(origin: origin, to: name) }

    // Without keys no message corrects the number any more, so it goes too.
    AsyncFunction("forget") { (origin: String) in
      try PushStore.forget(origin: origin)
      try PushStore.clearCount(origin: origin)
      IconNumber.show()
    }

    AsyncFunction("clearCount") { (origin: String) in
      try PushStore.clearCount(origin: origin)
      IconNumber.show()
    }

    // For a page that knows its server's number. The caller names the server, never the page.
    AsyncFunction("setCount") { (origin: String, badge: Int, badgeAt: Double) in
      let content = try JSONSerialization.data(withJSONObject: ["badge": badge, "badgeAt": badgeAt])
      guard let count = PushCount(in: content) else { return }
      try PushStore.setCount(count, origin: origin)
      IconNumber.show()
    }

    AsyncFunction("open") { (data: [String: Any]) -> [String: String]? in
      guard let message = PushStore.open(data) else { return nil }
      return ["origin": message.record.origin, "url": message.text?.url].compactMapValues { $0 }
    }

    // The signed capability for the choice the user pressed, read from the encrypted message.
    AsyncFunction("action") { (data: [String: Any], identifier: String) -> [String: String]? in
      guard let message = PushStore.open(data), let text = message.text,
        let action = text.actions?.first(where: { $0.action == identifier })
      else { return nil }
      return ["origin": message.record.origin, "url": text.url, "token": action.token].compactMapValues { $0 }
    }
  }

  private static func subscription(_ record: PushRecord) throws -> [String: String] {
    ["endpoint": record.endpoint, "p256dh": try record.keys.p256dh(), "auth": record.keys.authText()]
  }
}
