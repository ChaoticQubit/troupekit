// swift-tools-version:5.9
import PackageDescription

let package = Package(
    name: "Troupekit",
    platforms: [.iOS(.v16), .macOS(.v13)],
    products: [
        .library(name: "Troupekit", targets: ["Troupekit"]),
        .library(name: "TroupekitApple", targets: ["TroupekitApple"]),
    ],
    targets: [
        .binaryTarget(
            name: "TroupekitFFI",
            url: "@URL@",
            checksum: "@CHECKSUM@"
        ),
        .target(name: "Troupekit", dependencies: ["TroupekitFFI"], path: "Sources/Troupekit"),
        .target(name: "TroupekitApple", dependencies: ["Troupekit"], path: "Sources/TroupekitApple"),
    ]
)
