// swift-tools-version: 5.9
import PackageDescription

let package = Package(
    name: "SkyMuxMenuBar",
    platforms: [.macOS(.v13)],
    products: [
        .executable(name: "SkyMuxMenuBar", targets: ["SkyMuxMenuBar"]),
    ],
    targets: [
        .executableTarget(
            name: "SkyMuxMenuBar",
            path: "Sources/SkyMuxMenuBar"
        ),
    ]
)
