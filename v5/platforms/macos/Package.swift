// swift-tools-version: 5.9
import PackageDescription
import Foundation

let ffiLibDir = ProcessInfo.processInfo.environment["SW_FFI_LIB_DIR"]
    ?? "../../target/release"

let package = Package(
    name: "SilkWarpMac",
    platforms: [
        .macOS(.v13),
    ],
    products: [
        .library(name: "SilkWarpCore", targets: ["SilkWarpCore"]),
        .executable(name: "SilkWarpMacApp", targets: ["SilkWarpMacApp"]),
    ],
    targets: [
        .target(
            name: "CSilkWarp",
            path: "Sources/CSilkWarp",
            publicHeadersPath: "include"
        ),
        .target(
            name: "SilkWarpCore",
            dependencies: ["CSilkWarp"],
            path: "Sources/SilkWarpCore",
            linkerSettings: [
                .unsafeFlags(["-L\(ffiLibDir)"]),
                .linkedLibrary("sw_ffi"),
                .linkedFramework("VideoToolbox"),
                .linkedFramework("CoreMedia"),
                .linkedFramework("CoreVideo"),
                .linkedFramework("Metal"),
                .linkedFramework("MetalKit"),
                .linkedFramework("AVFoundation"),
                .linkedFramework("ScreenCaptureKit"),
                .linkedFramework("AppKit"),
            ]
        ),
        .executableTarget(
            name: "SilkWarpMacApp",
            dependencies: ["SilkWarpCore"],
            path: "Sources/SilkWarpMacApp"
        ),
    ]
)
