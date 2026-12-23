// swift-tools-version: 5.9
import PackageDescription

// The app, the tunnel extension and these tests all compile the same files in this folder.
// PacketTunnelProvider.swift needs the Rust library and SkyMuxApp.swift holds @main, so
// test-ios-validation.sh type-checks those two against the iOS SDK instead.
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
            path: ".",
            exclude: [
                "FFIModule",
                "HostApp-Info.plist",
                "HostApp.entitlements",
                "PacketTunnel.entitlements",
                "PacketTunnelProvider.swift",
                "SkyMuxApp.swift",
                "Tests",
                "build-ios-xcframework.sh",
                "check-screenshots.swift",
                "simulator-screenshots.sh",
                "test-ios-validation.sh",
            ],
            sources: [
                "SkyColor.swift",
                "SkyMuxCompanionViewModel.swift",
                "SkyMuxCredentialStore.swift",
                "SkyMuxExpress.swift",
                "SkyMuxHomeView.swift",
                "SkyMuxNetworkCheck.swift",
                "SkyMuxPairing.swift",
                "SkyMuxPresentation.swift",
                "SkyMuxPreview.swift",
                "SkyMuxSheets.swift",
                "SkyMuxTunnelManager.swift",
                "SkyMuxTunnelSettings.swift",
            ]
        ),
        .testTarget(
            name: "SkyMuxIOSCoreTests",
            dependencies: ["SkyMuxIOSCore"],
            path: "Tests/SkyMuxIOSCoreTests"
        ),
    ]
)
