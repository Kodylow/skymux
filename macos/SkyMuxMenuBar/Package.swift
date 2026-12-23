// swift-tools-version: 5.9
import PackageDescription

// SkyMuxKit holds every rule the app follows and needs only Foundation, so its tests
// also run on Linux. The app itself needs AppKit and SwiftUI.
var targets: [Target] = [
    .target(name: "SkyMuxKit"),
    .testTarget(name: "SkyMuxKitTests", dependencies: ["SkyMuxKit"]),
]
var products: [Product] = []

#if os(macOS)
targets += [
    .executableTarget(name: "SkyMuxMenuBar", dependencies: ["SkyMuxKit"]),
    .testTarget(name: "SkyMuxMenuBarTests", dependencies: ["SkyMuxMenuBar", "SkyMuxKit"]),
]
products.append(.executable(name: "SkyMuxMenuBar", targets: ["SkyMuxMenuBar"]))
#endif

let package = Package(
    name: "SkyMuxMenuBar",
    platforms: [.macOS(.v13)],
    products: products,
    targets: targets
)
