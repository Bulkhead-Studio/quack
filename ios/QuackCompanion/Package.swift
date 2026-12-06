// swift-tools-version: 6.0
// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan
// SPDX-FileCopyrightText: 2026 Andrea Mattera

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
