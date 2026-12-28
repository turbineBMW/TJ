// swift-tools-version: 6.2
import PackageDescription

// The linker on Linux stamps the deployment target as the SDK version, and iOS then gives the app
// its old look instead of Liquid Glass. scripts/ios passes the version of the SDK xtool builds with.
let sdkVersion: [String] = Context.environment["TJ_IOS_SDK_VERSION"].map {
    ["-platform_version", "ios", "26.0", $0].flatMap { ["-Xlinker", $0] }
} ?? []

let package = Package(
    name: "TJ",
    platforms: [.iOS(.v26)],
    products: [.library(name: "TJ", targets: ["TJ"])],
    dependencies: [.package(path: "Core")],
    targets: [
        .target(
            name: "TJ",
            dependencies: [.product(name: "TJCore", package: "Core")],
            path: "App",
            swiftSettings: [.defaultIsolation(MainActor.self)],
            linkerSettings: [.unsafeFlags(sdkVersion)]
        )
    ]
)
