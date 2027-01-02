import AppKit
import XCTest
@testable import AoEMacCore

final class AppIconTests: XCTestCase {
    func testVariantFollowsAppearance() throws {
        let aqua = try XCTUnwrap(NSAppearance(named: .aqua))
        let darkAqua = try XCTUnwrap(NSAppearance(named: .darkAqua))

        XCTAssertEqual(AppIcon.variant(for: aqua), .light)
        XCTAssertEqual(AppIcon.variant(for: darkAqua), .dark)
    }

    func testBundleShipsBothIconsAndInfoPlistNamesTheDefault() throws {
        let macos = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
        let icons = macos.appendingPathComponent("Supporting/AppIcons")

        var bytes: [AppIconVariant: Data] = [:]
        for variant in AppIconVariant.allCases {
            let url = icons.appendingPathComponent("\(variant.rawValue).icns")
            let data = try Data(contentsOf: url)
            XCTAssertFalse(data.isEmpty, "\(url.lastPathComponent) is empty")
            XCTAssertNotNil(NSImage(contentsOf: url), "\(url.lastPathComponent) is not a valid icon")
            bytes[variant] = data
        }
        XCTAssertNotEqual(bytes[.light], bytes[.dark], "dark icon must differ from the light icon")

        let plist = try XCTUnwrap(
            NSDictionary(contentsOf: macos.appendingPathComponent("Supporting/Info.plist"))
        )
        XCTAssertEqual(plist["CFBundleIconFile"] as? String, AppIconVariant.light.rawValue)
    }
}
