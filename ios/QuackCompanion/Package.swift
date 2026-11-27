// swift-tools-version: 5.9
// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

import PackageDescription

let package = Package(
    name: "QuackCompanion",
    platforms: [
        .iOS(.v17)
    ],
    products: [
        .library(
            name: "QuackCompanion",
            targets: ["QuackCompanion"]
        )
    ],
    targets: [
        .target(
            name: "QuackCompanion",
            path: "Sources"
        )
    ]
)
