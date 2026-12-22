// swift-tools-version: 6.0

import Foundation
import PackageDescription

let packageDir = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
let repoRoot = packageDir.deletingLastPathComponent().deletingLastPathComponent()
let rustLibDir: String = {
    if let override = ProcessInfo.processInfo.environment["MC_FFI_LIB_DIR"],
       !override.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    {
        return override
    }
    #if arch(x86_64)
    let hostTripleDir = repoRoot.appendingPathComponent("target/x86_64-apple-darwin/release").path
    #else
    let hostTripleDir = repoRoot.appendingPathComponent("target/aarch64-apple-darwin/release").path
    #endif
    let rustReleaseDir = repoRoot.appendingPathComponent("target/release").path
    let rustDebugDir = repoRoot.appendingPathComponent("target/debug").path
    for candidate in [hostTripleDir, rustReleaseDir, rustDebugDir] {
        if FileManager.default.fileExists(atPath: candidate + "/libmc_ffi.a") {
            return candidate
        }
    }
    return rustReleaseDir
}()

let package = Package(
    name: "MILocalConnect",
    platforms: [
        .macOS(.v14),
    ],
    products: [
        .library(name: "MILocalConnectCore", targets: ["MILocalConnectCore"]),
        .library(name: "MILocalConnectMirrorKit", targets: ["MILocalConnectMirrorKit"]),
        .executable(name: "MILocalConnect", targets: ["MILocalConnect"]),
        .executable(name: "MILocalConnectMirror", targets: ["MILocalConnectMirror"]),
    ],
    targets: [
        .target(
            name: "CMILocalConnectFFI",
            path: "Sources/CMILocalConnectFFI",
            publicHeadersPath: "include"
        ),
        .target(
            name: "MILocalConnectCore",
            dependencies: ["CMILocalConnectFFI"],
            path: "Sources/MILocalConnectCore",
            linkerSettings: [
                .unsafeFlags(["-L\(rustLibDir)", "-lmc_ffi"]),
                .linkedLibrary("resolv"),
                .linkedFramework("Security"),
                .linkedFramework("CoreFoundation"),
                .linkedFramework("SystemConfiguration"),
                .linkedFramework("AppKit"),
                .linkedFramework("CoreImage"),
                .linkedFramework("CoreBluetooth"),
                .linkedFramework("LocalAuthentication"),
                .linkedFramework("UserNotifications"),
            ]
        ),
        .target(
            name: "MILocalConnectMirrorKit",
            dependencies: ["MILocalConnectCore"],
            path: "Sources/MILocalConnectMirrorKit",
            linkerSettings: [
                .linkedFramework("AppKit"),
                .linkedFramework("AVFoundation"),
                .linkedFramework("CoreImage"),
                .linkedFramework("CoreMedia"),
                .linkedFramework("CoreMediaIO"),
                .linkedFramework("CoreVideo"),
                .linkedFramework("VideoToolbox"),
            ]
        ),
        .executableTarget(
            name: "MILocalConnect",
            dependencies: ["MILocalConnectCore"],
            path: "Sources/MILocalConnect"
        ),
        .executableTarget(
            name: "MILocalConnectMirror",
            dependencies: ["MILocalConnectCore", "MILocalConnectMirrorKit"],
            path: "Sources/MILocalConnectMirror"
        ),
        .testTarget(
            name: "MILocalConnectTests",
            dependencies: ["MILocalConnectCore", "MILocalConnectMirrorKit"],
            path: "Tests/MILocalConnectTests"
        ),
    ]
)
