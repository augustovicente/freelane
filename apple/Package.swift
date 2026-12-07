// swift-tools-version: 6.2
import PackageDescription

let package = Package(
    name: "lanemux-apple",
    platforms: [
        .macOS(.v26),
    ],
    products: [
        .library(name: "LanemuxAppleCore", targets: ["LanemuxAppleCore"]),
        .executable(name: "lanemux-apple", targets: ["lanemux-apple"]),
    ],
    targets: [
        .target(name: "LanemuxAppleCore"),
        .executableTarget(
            name: "lanemux-apple",
            dependencies: ["LanemuxAppleCore"]
        ),
        .testTarget(
            name: "LanemuxAppleCoreTests",
            dependencies: ["LanemuxAppleCore"]
        ),
    ]
)
