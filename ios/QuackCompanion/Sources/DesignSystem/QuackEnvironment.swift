// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

import QuackKit
import SwiftUI

private struct QuackPaletteKey: EnvironmentKey {
    static let defaultValue: QuackPaletteTokens = QuackTokens.citrus
}

private struct QuackStillKey: EnvironmentKey {
    static let defaultValue: Bool = false
}

extension EnvironmentValues {
    var quackPalette: QuackPaletteTokens {
        get { self[QuackPaletteKey.self] }
        set { self[QuackPaletteKey.self] = newValue }
    }

    var quackStill: Bool {
        get { self[QuackStillKey.self] }
        set { self[QuackStillKey.self] = newValue }
    }
}

/// Bundled Quack OS v3 typography (`DM Sans` + `DM Sans Tnum` tabular numerals + automatic Heebo/system fallback).
enum QuackFont {
    static func largeTitle() -> Font {
        .custom("DMSans-Bold", size: 28, relativeTo: .title)
    }

    static func title() -> Font {
        .custom("DMSans-Bold", size: 21, relativeTo: .title3)
    }

    static func headline() -> Font {
        .custom("DMSans-Bold", size: 16, relativeTo: .headline)
    }

    static func body() -> Font {
        .custom("DMSans-Medium", size: 15, relativeTo: .body)
    }

    static func subheadline() -> Font {
        .custom("DMSans-Regular", size: 13.5, relativeTo: .subheadline)
    }

    static func caption() -> Font {
        .custom("DMSans-Medium", size: 12, relativeTo: .caption)
    }

    static func eyebrow() -> Font {
        .custom("DMSans-Bold", size: 11, relativeTo: .caption2)
    }

    static func keyLabel() -> Font {
        .custom("DMSans-Bold", size: 13, relativeTo: .footnote)
    }

    static func tabular(_ size: CGFloat, bold: Bool = true) -> Font {
        .custom(bold ? "DMSansTnum-Bold" : "DMSansTnum-Medium", size: size)
            .monospacedDigit()
    }
}
