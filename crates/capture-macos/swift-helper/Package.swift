// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "MeetingCaptureMacOSHelper",
    platforms: [
        .macOS("26.0"),
    ],
    products: [
        .executable(
            name: "meeting-capture-macos-helper",
            targets: ["MeetingCaptureMacOSHelper"]
        ),
    ],
    targets: [
        .executableTarget(
            name: "MeetingCaptureMacOSHelper",
            path: "Sources/MeetingCaptureMacOSHelper"
        ),
        .testTarget(
            name: "MeetingCaptureMacOSHelperTests",
            dependencies: ["MeetingCaptureMacOSHelper"],
            path: "Tests/MeetingCaptureMacOSHelperTests"
        ),
    ]
)
