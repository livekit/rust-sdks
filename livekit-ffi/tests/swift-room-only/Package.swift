// swift-tools-version: 6.0
import PackageDescription
import Foundation

let package = Package(
    name: "RoomOnlyConsumer",
    platforms: [.macOS(.v13)],
    dependencies: [.package(path: ProcessInfo.processInfo.environment["LIVEKIT_FFI_PACKAGE_PATH"] ?? "../../packages/swift/LiveKitFFI")],
    targets: [.testTarget(name: "RoomOnlyTests", dependencies: [.product(name: "LiveKitFFI", package: "LiveKitFFI")])],
    swiftLanguageModes: [.v6]
)
