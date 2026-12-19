// swift-tools-version: 6.2
import PackageDescription

let package = Package(
    name: "Tandem",
    platforms: [.macOS("26.0")],
    products: [
        .library(name: "TandemCore", targets: ["TandemCore"]),
        .library(name: "TandemVoice", targets: ["TandemVoice"]),
        .executable(name: "Tandem", targets: ["Tandem"]),
        .executable(name: "tandem-cli", targets: ["tandem-cli"]),
    ],
    targets: [
        // Pure Foundation: guard protocol, input arbiter, kill switch, task state, confirm queue.
        .target(name: "TandemCore"),
        // Speech, audio and the instant-command front end (lane m3-voice).
        .target(
            name: "TandemVoice",
            dependencies: ["TandemCore"],
            linkerSettings: [.linkedFramework("AVFoundation"), .linkedFramework("Speech")]
        ),
        // The menu-bar app: tap, guard client, overlay, pill.
        .executableTarget(
            name: "Tandem",
            dependencies: ["TandemCore", "TandemVoice"],
            linkerSettings: [
                .linkedFramework("AppKit"),
                .linkedFramework("ApplicationServices"),
                .linkedFramework("Carbon"),
            ]
        ),
        .executableTarget(name: "tandem-cli", dependencies: ["TandemCore", "TandemVoice"]),
        .testTarget(name: "TandemCoreTests", dependencies: ["TandemCore", "Tandem"]),
        .testTarget(name: "TandemVoiceTests", dependencies: ["TandemCore", "TandemVoice"]),
        .testTarget(name: "TandemAppTests", dependencies: ["TandemCore", "Tandem"]),
    ]
)
