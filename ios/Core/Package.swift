// swift-tools-version: 6.2
import PackageDescription

// Everything in TJ for iOS that needs no Apple framework, so `swift test` runs it on Linux.
let package = Package(
    name: "TJCore",
    platforms: [.iOS(.v26), .macOS(.v15)],
    products: [.library(name: "TJCore", targets: ["TJCore"])],
    targets: [
        .target(name: "TJCore"),
        .testTarget(name: "TJCoreTests", dependencies: ["TJCore"]),
    ]
)
