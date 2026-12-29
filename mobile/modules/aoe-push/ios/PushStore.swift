import Foundation
import Security

/// One computer's keys and the phone's address it sends to, in the keychain both the app and its notification part can
/// read: the first group of `keychain-access-groups`, which iOS uses when none is named.
struct PushRecord: Codable {
  let origin: String
  /// The server's name in the app's list.
  var name: String
  let endpoint: String
  let keys: PushKeys
}

enum PushStore {
  static func record(origin: String) throws -> PushRecord? { try find(kSecAttrAccount, origin) }

  /// The keychain outlives the app: keys of an earlier install go before the first use of this one. Only for calls the
  /// app itself makes with the phone unlocked, as `UserDefaults` is empty until then.
  static func dropEarlierInstall() throws {
    let started = "aoe-push-started"
    if UserDefaults.standard.bool(forKey: started) { return }
    for service in [service, counts] { try delete([kSecClass: kSecClassGenericPassword, kSecAttrService: service]) }
    UserDefaults.standard.set(true, forKey: started)
  }

  static func save(_ record: PushRecord) throws {
    try forget(origin: record.origin)
    let item = [
      kSecClass: kSecClassGenericPassword,
      kSecAttrService: service,
      kSecAttrAccount: record.origin,
      kSecAttrLabel: try record.keys.name(),
      // A message can arrive while the phone is locked.
      kSecAttrAccessible: kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly,
      kSecValueData: try JSONEncoder().encode(record),
    ] as [CFString: Any]
    try check(SecItemAdd(item as CFDictionary, nil))
  }

  static func rename(origin: String, to name: String) throws {
    guard var record = try record(origin: origin) else { return }
    record.name = name
    // In place: a message can arrive at any moment and needs the keys.
    let new = [kSecValueData: try JSONEncoder().encode(record)]
    try check(SecItemUpdate(query(kSecAttrAccount, origin) as CFDictionary, new as CFDictionary))
  }

  static func forget(origin: String) throws { try delete(query(kSecAttrAccount, origin)) }

  /// The computer whose keys open a notification, and what is inside. Nil when none do. `data` is what aoe sends beside
  /// the neutral text: the name of the keys and the encrypted message.
  static func open(_ data: [String: Any]?) -> (record: PushRecord, text: PushText?, count: PushCount?)? {
    guard let name = data?["key"] as? String, let message = data?["message"] as? String,
      let record = try? find(kSecAttrLabel, name), let content = try? record.keys.open(message)
    else { return nil }
    return (record, PushText(in: content), PushCount(in: content))
  }

  /// Apart from the keys, so that a number can never cost them.
  static func setCount(_ count: PushCount, origin: String) throws {
    let item = countItem(origin)
    guard count.replaces(try stored(item).flatMap { try? JSONDecoder().decode(PushCount.self, from: $0) }) else { return }
    try delete(item)
    let new = [
      kSecAttrAccessible: kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly,
      kSecValueData: try JSONEncoder().encode(count),
    ] as [CFString: Any]
    try check(SecItemAdd(item.merging(new) { $1 } as CFDictionary, nil))
  }

  static func clearCount(origin: String) throws { try delete(countItem(origin)) }

  /// Of all servers with keys: a message that is opened while its server is removed can leave a number behind. Nil when
  /// the numbers can't be read, which is not the same as none.
  static func total() -> Int? {
    var found: CFTypeRef?
    let all = [
      kSecClass: kSecClassGenericPassword, kSecAttrService: counts, kSecMatchLimit: kSecMatchLimitAll,
      kSecReturnAttributes: true, kSecReturnData: true,
    ] as [CFString: Any]
    switch SecItemCopyMatching(all as CFDictionary, &found) {
    case errSecItemNotFound: return 0
    case errSecSuccess:
      return try? (found as? [[String: Any]])?.reduce(0) { sum, item in
        guard let origin = item[kSecAttrAccount as String] as? String, let data = item[kSecValueData as String] as? Data,
          try record(origin: origin) != nil, let count = try? JSONDecoder().decode(PushCount.self, from: data)
        else { return sum }
        return sum + count.badge
      }
    default: return nil
    }
  }

  private static let service = "aoe-push"
  private static let counts = "aoe-push-count"

  private static func countItem(_ origin: String) -> [CFString: Any] {
    [kSecClass: kSecClassGenericPassword, kSecAttrService: counts, kSecAttrAccount: origin]
  }

  private static func query(_ attribute: CFString, _ value: String) -> [CFString: Any] {
    [kSecClass: kSecClassGenericPassword, kSecAttrService: service, attribute: value]
  }

  private static func find(_ attribute: CFString, _ value: String) throws -> PushRecord? {
    try stored(query(attribute, value)).map { try JSONDecoder().decode(PushRecord.self, from: $0) }
  }

  private static func stored(_ item: [CFString: Any]) throws -> Data? {
    var found: CFTypeRef?
    let status = SecItemCopyMatching(item.merging([kSecReturnData: true]) { $1 } as CFDictionary, &found)
    if status == errSecItemNotFound { return nil }
    try check(status)
    return found as? Data
  }

  private static func delete(_ items: [CFString: Any]) throws {
    let status = SecItemDelete(items as CFDictionary)
    if status != errSecItemNotFound { try check(status) }
  }

  private static func check(_ status: OSStatus) throws {
    if status != errSecSuccess { throw PushError.storage(status) }
  }
}
