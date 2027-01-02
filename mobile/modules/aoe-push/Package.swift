// swift-tools-version:5.9
// Only for `swift test` here: Xcode builds these files through CocoaPods and targets/aoe-push.
import PackageDescription

#if os(Linux)
let packages: [Package.Dependency] = [.package(url: "https://github.com/apple/swift-crypto.git", from: "3.0.0")]
let crypto: [Target.Dependency] = [.product(name: "Crypto", package: "swift-crypto")]
#else
let packages: [Package.Dependency] = []
let crypto: [Target.Dependency] = []
#endif

let package = Package(
  name: "AoePush",
  platforms: [.macOS(.v13), .iOS(.v16)],
  dependencies: packages,
  targets: [
    .target(
      name: "AoePush", dependencies: crypto, path: "ios",
      sources: ["PushKeys.swift", "PushCount.swift", "PushActions.swift"]),
    .testTarget(name: "AoePushTests", dependencies: ["AoePush"], path: "tests", resources: [.copy("message.json")]),
  ])
