// swift-tools-version: 5.9
import PackageDescription

let package = Package(
    name: "SkyMuxIOSCore",
    platforms: [
        .iOS(.v15),
        .macOS(.v13),
    ],
    products: [
        .library(
            name: "SkyMuxIOSCore",
            targets: ["SkyMuxIOSCore"]
        ),
    ],
    targets: [
        .target(
            name: "SkyMuxIOSCore",
            path: "Sources/SkyMuxIOSCore"
        ),
        .testTarget(
            name: "SkyMuxIOSCoreTests",
            dependencies: ["SkyMuxIOSCore"],
            path: "Tests/SkyMuxIOSCoreTests"
        ),
    ]
)
