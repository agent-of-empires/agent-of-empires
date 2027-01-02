// swift-tools-version: 5.9
import PackageDescription

let package = Package(
    name: "AoEMac",
    platforms: [.macOS(.v13)],
    products: [
        .library(name: "AoEMacCore", targets: ["AoEMacCore"]),
        .executable(name: "AoEMac", targets: ["AoEMac"]),
    ],
    targets: [
        .target(
            name: "AoEMacCore",
            linkerSettings: [
                .linkedFramework("Security"),
                .linkedFramework("ServiceManagement"),
            ]
        ),
        .executableTarget(name: "AoEMac", dependencies: ["AoEMacCore"]),
        .testTarget(name: "AoEMacCoreTests", dependencies: ["AoEMacCore"]),
    ]
)
