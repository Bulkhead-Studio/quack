// swift-tools-version: 6.0
// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import PackageDescription

let package = Package(
    name: "QuackKit",
    platforms: [
        .iOS(.v17),
        .macOS(.v14)
    ],
    products: [
        .library(
            name: "QuackKit",
            targets: ["QuackKit"]
        )
    ],
    targets: [
        .target(
            name: "QuackKit",
            path: "Packages/QuackKit/Sources/QuackKit"
        ),
        .testTarget(
            name: "QuackKitTests",
            dependencies: ["QuackKit"],
            path: "Packages/QuackKit/Tests/QuackKitTests"
        )
    ],
    swiftLanguageModes: [.v6]
)
