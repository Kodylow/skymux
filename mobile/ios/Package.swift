// swift-tools-version: 5.9
import PackageDescription

// The app, the tunnel extension and these tests all compile the same files in Sources, whose folders
// use only the ones before them: Engine, State, Screens. PacketTunnelProvider.swift and
// SkyMuxCauseFinder.swift need the Rust library, SkyMuxApp.swift holds @main and ExpressAction
// exists only on iOS, so test-ios-validation.sh type-checks those against the iOS SDK instead.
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
            path: "Sources",
            exclude: ["PacketTunnel", "Screens/SkyMuxApp.swift"]
        ),
        .testTarget(
            name: "SkyMuxIOSCoreTests",
            dependencies: ["SkyMuxIOSCore"],
            path: "Tests/SkyMuxIOSCoreTests"
        ),
    ]
)
