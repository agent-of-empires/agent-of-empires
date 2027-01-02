#if canImport(CryptoKit)
import CryptoKit
#else
import Crypto
#endif
import Foundation

/// What aoe puts into a notification, with the choices and text input a plugin notification offers.
struct PushText: Decodable, Equatable {
  let title: String
  let body: String
  let url: String?
  let actions: [PushTextAction]?

  /// Nil for a message that only brings a number (`PushCount`).
  init?(in content: Data) {
    guard let read = try? JSONDecoder().decode(Self.self, from: content) else { return nil }
    self = read
  }
}

struct PushTextAction: Decodable, Equatable {
  let action: String
  let title: String
  let token: String
  let input: Bool?
  let placeholder: String?
}

/// The key pair one computer encrypts this phone's notifications with (RFC 8291). The private part never leaves the
/// phone.
struct PushKeys: Codable {
  let privateKey: Data
  let auth: Data

  init() {
    privateKey = P256.KeyAgreement.PrivateKey().rawRepresentation
    auth = SymmetricKey(size: .bits128).withUnsafeBytes { Data($0) }
  }

  func p256dh() throws -> String { try Self.base64url(pair().publicKey.x963Representation) }
  func authText() -> String { Self.base64url(auth) }

  /// The name aoe calls these keys by: `device_id` in src/server/push.rs.
  func name() throws -> String {
    SHA256.hash(data: Data(try p256dh().utf8)).prefix(8).map { String(format: "%02x", $0) }.joined()
  }

  /// Opens the one record `encrypt_aes128gcm` in src/server/push_send.rs makes: salt, record size, length and bytes of
  /// the sender's key, content with its tag.
  func open(_ message: String) throws -> Data {
    guard let sealed = Self.data(base64url: message), sealed.count > 86 + 16, sealed[20] == 65 else {
      throw PushError.unreadable
    }
    let salt = sealed[0..<16]
    let sender = sealed[21..<86]
    let shared = try pair().sharedSecretFromKeyAgreement(with: P256.KeyAgreement.PublicKey(x963Representation: sender))
    let input = shared.hkdfDerivedSymmetricKey(
      using: SHA256.self, salt: auth,
      sharedInfo: Data("WebPush: info\0".utf8) + (try pair().publicKey.x963Representation) + sender,
      outputByteCount: 32)
    let key = HKDF<SHA256>.deriveKey(
      inputKeyMaterial: input, salt: salt, info: Data("Content-Encoding: aes128gcm\0".utf8), outputByteCount: 16)
    let nonce = HKDF<SHA256>.deriveKey(
      inputKeyMaterial: input, salt: salt, info: Data("Content-Encoding: nonce\0".utf8), outputByteCount: 12)
    let box = try AES.GCM.SealedBox(
      nonce: AES.GCM.Nonce(data: nonce.withUnsafeBytes { Data($0) }), ciphertext: sealed[86..<(sealed.count - 16)],
      tag: sealed.suffix(16))
    let padded = try AES.GCM.open(box, using: key)
    guard let end = padded.lastIndex(where: { $0 != 0 }), padded[end] == 2 else { throw PushError.unreadable }
    return Data(padded[..<end])
  }

  private func pair() throws -> P256.KeyAgreement.PrivateKey { try .init(rawRepresentation: privateKey) }

  private static func base64url(_ data: Data) -> String {
    data.base64EncodedString().replacingOccurrences(of: "+", with: "-").replacingOccurrences(of: "/", with: "_")
      .replacingOccurrences(of: "=", with: "")
  }

  private static func data(base64url text: String) -> Data? {
    let plain = text.replacingOccurrences(of: "-", with: "+").replacingOccurrences(of: "_", with: "/")
    return Data(base64Encoded: plain + String(repeating: "=", count: (4 - plain.count % 4) % 4))
  }
}

enum PushError: Error {
  case unreadable
  case storage(Int32)
}
