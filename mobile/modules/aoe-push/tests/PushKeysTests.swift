import Foundation
import XCTest

@testable import AoePush

/// `message.json` was encrypted by aoe's own Rust code, for a key pair made for this test only.
private struct Sent: Decodable {
  let keys: PushKeys
  let p256dh: String
  let key: String
  let message: String
  let content: Text
}

private struct Text: Decodable {
  let title: String
  let body: String
  let url: String?
}

final class PushKeysTests: XCTestCase {
  func testAMessageFromAoeOpensOnlyWithItsOwnKeysAndUnchanged() throws {
    let file = try XCTUnwrap(Bundle.module.url(forResource: "message", withExtension: "json"))
    let sent = try JSONDecoder().decode(Sent.self, from: Data(contentsOf: file))
    XCTAssertEqual(try sent.keys.p256dh(), sent.p256dh)
    XCTAssertEqual(try sent.keys.name(), sent.key)
    let content = try sent.keys.open(sent.message)
    let text = try XCTUnwrap(PushText(in: content))
    XCTAssertEqual([text.title, text.body, text.url], [sent.content.title, sent.content.body, sent.content.url])
    XCTAssertNil(PushCount(in: content))

    XCTAssertThrowsError(try PushKeys().open(sent.message))
    for broken in ["", "AAAA", String(sent.message.dropLast(4)), "A" + sent.message.dropFirst()] {
      XCTAssertThrowsError(try sent.keys.open(broken), broken)
    }
  }

  func testAStrangeNumberCostsNeitherTheTextNorItself() throws {
    let text = #""title":"A card waits","body":"Merge it?","url":"https://mini.example.ts.net/""#
    func read(_ number: String) -> (PushText?, PushCount?) {
      let content = Data("{\(text)\(number)}".utf8)
      return (PushText(in: content), PushCount(in: content))
    }
    let (title, count) = read(#","badge":3,"badgeAt":1767000000000"#)
    XCTAssertEqual(title?.title, "A card waits")
    XCTAssertEqual(count?.badge, 3)
    for strange in [
      "", #","badge":3"#, #","badge":-1,"badgeAt":1"#, #","badge":10000,"badgeAt":1"#, #","badge":2.5,"badgeAt":1"#,
      #","badge":"3","badgeAt":1"#, #","badge":true,"badgeAt":1"#, #","badge":1e99,"badgeAt":1"#,
      #","badge":{"a":[]},"badgeAt":1"#, #","badge":3,"badgeAt":"now""#, #","badge":3,"badgeAt":-5"#,
    ] {
      let (title, count) = read(strange)
      XCTAssertEqual(title?.title, "A card waits", strange)
      XCTAssertNil(count, strange)
    }
  }

  func testAMessageCanBringOnlyANumber() throws {
    let content = Data(#"{"badge":0,"badgeAt":1767000000000}"#.utf8)
    XCTAssertNil(PushText(in: content))
    XCTAssertEqual(PushCount(in: content)?.badge, 0)
  }

  func testAnOlderNumberIsIgnoredUnlessTheClockWasWrong() throws {
    let now = Date(timeIntervalSince1970: 1_767_000_000)
    func count(_ badge: Int, minutes: Double) throws -> PushCount {
      let at = (now.timeIntervalSince1970 + minutes * 60) * 1000
      return try XCTUnwrap(PushCount(in: Data(#"{"badge":\#(badge),"badgeAt":\#(at)}"#.utf8)))
    }
    let last = try count(2, minutes: -1)
    XCTAssertTrue(last.replaces(nil, now: now))
    XCTAssertTrue(try count(1, minutes: 0).replaces(last, now: now))
    XCTAssertTrue(last.replaces(last, now: now))
    XCTAssertFalse(try count(3, minutes: -5).replaces(last, now: now))
    XCTAssertTrue(try count(1, minutes: 0).replaces(count(9, minutes: 24 * 60), now: now))
  }
}
