// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Foundation
import SwiftUI

/// Curated Quack OS v3 palettes matching `brand/tokens.json` (version 2) verbatim.
public enum QuackPaletteID: String, Codable, CaseIterable, Hashable, Sendable, Identifiable {
    case citrus
    case alabaster
    case lagoon
    case night

    public var id: String { rawValue }

    /// Palettes selectable by the user in day mode (Night is governed by Sleep / Night focus).
    public static let dayPalettes: [QuackPaletteID] = [.citrus, .alabaster, .lagoon]

    public var displayName: String {
        switch self {
        case .citrus: "Citrus"
        case .alabaster: "Alabaster"
        case .lagoon: "Lagoon"
        case .night: "Night"
        }
    }

    public var isLight: Bool {
        self == .alabaster
    }

    /// Resolve any v3 palette ID or legacy v1 accent preset (`ivory`, `sage`, `glacier`, `amber`, `terracotta`).
    public static func resolve(fromBackend value: String?, isNight: Bool = false) -> QuackPaletteID {
        if isNight { return .night }
        switch (value ?? "").trimmingCharacters(in: .whitespacesAndNewlines).lowercased() {
        case "alabaster":
            return .alabaster
        case "lagoon", "sage", "glacier":
            return .lagoon
        case "night":
            return .night
        default:
            return .citrus
        }
    }
}

/// Exact RGB hex triplet stored as raw hex string for deterministic parity assertions against `brand/tokens.json`.
public struct QuackHexColor: Hashable, Sendable {
    public let hex: String
    public let red: Double
    public let green: Double
    public let blue: Double
    public let alpha: Double

    public init(_ hex: String) {
        self.hex = hex.lowercased()
        let cleaned = hex.trimmingCharacters(in: CharacterSet(charactersIn: "#"))
        var value: UInt64 = 0
        Scanner(string: cleaned).scanHexInt64(&value)
        if cleaned.count == 8 {
            self.red = Double((value >> 24) & 0xFF) / 255.0
            self.green = Double((value >> 16) & 0xFF) / 255.0
            self.blue = Double((value >> 8) & 0xFF) / 255.0
            self.alpha = Double(value & 0xFF) / 255.0
        } else {
            self.red = Double((value >> 16) & 0xFF) / 255.0
            self.green = Double((value >> 8) & 0xFF) / 255.0
            self.blue = Double(value & 0xFF) / 255.0
            self.alpha = 1.0
        }
    }

    public var color: Color {
        Color(.sRGB, red: red, green: green, blue: blue, opacity: alpha)
    }
}

/// Complete Quack OS v3 Bento color palette matching `brand/tokens.json` v2 `palettes.<id>`.
public struct QuackPaletteTokens: Hashable, Sendable {
    public let id: QuackPaletteID
    public let bezel: QuackHexColor
    public let screenBg: QuackHexColor
    public let inkWhite: QuackHexColor
    public let clockCyan: QuackHexColor
    public let clockMin: QuackHexColor
    public let plateUpper: QuackHexColor
    public let plateLower: QuackHexColor
    public let plateBorder: QuackHexColor
    public let plateHinge: QuackHexColor
    public let trackBg: QuackHexColor
    public let trackBorder: QuackHexColor
    public let idleInk: QuackHexColor
    public let raisedBg: QuackHexColor
    public let ruleTop: QuackHexColor
    public let ruleBottom: QuackHexColor
    public let tileOutline: QuackHexColor
    public let cream: QuackHexColor
    public let creamInk: QuackHexColor
    public let butter: QuackHexColor
    public let butterInk: QuackHexColor
    public let sky: QuackHexColor
    public let skyInk: QuackHexColor
    public let orange: QuackHexColor
    public let orangeInk: QuackHexColor
    public let micBg: QuackHexColor
    public let micRing: QuackHexColor
    public let waveform: QuackHexColor
    public let limeCream: QuackHexColor
    public let limeInk: QuackHexColor
    public let iceBlue: QuackHexColor
    public let iceInk: QuackHexColor
    public let panel: QuackHexColor
    public let panelAlt: QuackHexColor
    public let panelAccent: QuackHexColor

    /// Token map keyed by `brand/tokens.json` snake_case keys for automated parity verification.
    public var jsonKeyMap: [String: String] {
        [
            "bezel": bezel.hex,
            "screen_bg": screenBg.hex,
            "ink_white": inkWhite.hex,
            "clock_cyan": clockCyan.hex,
            "clock_min": clockMin.hex,
            "plate_upper": plateUpper.hex,
            "plate_lower": plateLower.hex,
            "plate_border": plateBorder.hex,
            "plate_hinge": plateHinge.hex,
            "track_bg": trackBg.hex,
            "track_border": trackBorder.hex,
            "idle_ink": idleInk.hex,
            "raised_bg": raisedBg.hex,
            "rule_top": ruleTop.hex,
            "rule_bottom": ruleBottom.hex,
            "tile_outline": tileOutline.hex,
            "cream": cream.hex,
            "cream_ink": creamInk.hex,
            "butter": butter.hex,
            "butter_ink": butterInk.hex,
            "sky": sky.hex,
            "sky_ink": skyInk.hex,
            "orange": orange.hex,
            "orange_ink": orangeInk.hex,
            "mic_bg": micBg.hex,
            "mic_ring": micRing.hex,
            "waveform": waveform.hex,
            "lime_cream": limeCream.hex,
            "lime_ink": limeInk.hex,
            "ice_blue": iceBlue.hex,
            "ice_ink": iceInk.hex,
            "panel": panel.hex,
            "panel_alt": panelAlt.hex,
            "panel_accent": panelAccent.hex
        ]
    }
}

/// Zero-Pill radii, semantic reality tokens, scrim stops, and motion timings from `brand/tokens.json` v2.
public enum QuackTokens {
    public static let citrus = QuackPaletteTokens(
        id: .citrus,
        bezel: .init("#151515"),
        screenBg: .init("#24211e"),
        inkWhite: .init("#ffffff"),
        clockCyan: .init("#64d6ef"),
        clockMin: .init("#ffffff"),
        plateUpper: .init("#1b1917"),
        plateLower: .init("#141210"),
        plateBorder: .init("#38342f"),
        plateHinge: .init("#0b0a09"),
        trackBg: .init("#1a1816"),
        trackBorder: .init("#383430"),
        idleInk: .init("#a69f96"),
        raisedBg: .init("#2d2925"),
        ruleTop: .init("#454545"),
        ruleBottom: .init("#555555"),
        tileOutline: .init("#444444"),
        cream: .init("#fff9dc"),
        creamInk: .init("#4c4940"),
        butter: .init("#ffda87"),
        butterInk: .init("#484437"),
        sky: .init("#63d7ef"),
        skyInk: .init("#263337"),
        orange: .init("#ff8100"),
        orangeInk: .init("#49301c"),
        micBg: .init("#25211e"),
        micRing: .init("#44403c"),
        waveform: .init("#49301c"),
        limeCream: .init("#faffdb"),
        limeInk: .init("#34372f"),
        iceBlue: .init("#9ee6ff"),
        iceInk: .init("#273b43"),
        panel: .init("#25211e"),
        panelAlt: .init("#2d2925"),
        panelAccent: .init("#64d6ef")
    )

    public static let alabaster = QuackPaletteTokens(
        id: .alabaster,
        bezel: .init("#d3cdc0"),
        screenBg: .init("#ebe7dc"),
        inkWhite: .init("#171513"),
        clockCyan: .init("#ffd447"),
        clockMin: .init("#faf6eb"),
        plateUpper: .init("#1d1b18"),
        plateLower: .init("#141210"),
        plateBorder: .init("#39352f"),
        plateHinge: .init("#0b0a09"),
        trackBg: .init("#ded9cc"),
        trackBorder: .init("#c7c0b0"),
        idleInk: .init("#57524a"),
        raisedBg: .init("#f7f4ec"),
        ruleTop: .init("#d3cdc0"),
        ruleBottom: .init("#c5bfb2"),
        tileOutline: .init("#d9d3c5"),
        cream: .init("#faf7ef"),
        creamInk: .init("#26231e"),
        butter: .init("#ffd859"),
        butterInk: .init("#2b2410"),
        sky: .init("#7fd4f5"),
        skyInk: .init("#112b36"),
        orange: .init("#c93e18"),
        orangeInk: .init("#ffffff"),
        micBg: .init("#1d1b18"),
        micRing: .init("#39352f"),
        waveform: .init("#fff9de"),
        limeCream: .init("#d2efd9"),
        limeInk: .init("#183322"),
        iceBlue: .init("#c6e5ff"),
        iceInk: .init("#122c42"),
        panel: .init("#f5f1e6"),
        panelAlt: .init("#e3ded1"),
        panelAccent: .init("#5a4307")
    )

    public static let lagoon = QuackPaletteTokens(
        id: .lagoon,
        bezel: .init("#0b121c"),
        screenBg: .init("#151e29"),
        inkWhite: .init("#f4f8fc"),
        clockCyan: .init("#ff9a76"),
        clockMin: .init("#f4f8fc"),
        plateUpper: .init("#0d131b"),
        plateLower: .init("#090d13"),
        plateBorder: .init("#243244"),
        plateHinge: .init("#06090e"),
        trackBg: .init("#0f161f"),
        trackBorder: .init("#29374a"),
        idleInk: .init("#93a4b8"),
        raisedBg: .init("#1e2a38"),
        ruleTop: .init("#304155"),
        ruleBottom: .init("#394d62"),
        tileOutline: .init("#324354"),
        cream: .init("#edf4ff"),
        creamInk: .init("#1a2838"),
        butter: .init("#8de4c4"),
        butterInk: .init("#0e2c22"),
        sky: .init("#89d6ff"),
        skyInk: .init("#0d2838"),
        orange: .init("#ff7a5c"),
        orangeInk: .init("#29100b"),
        micBg: .init("#0d131b"),
        micRing: .init("#29374a"),
        waveform: .init("#29100b"),
        limeCream: .init("#fff1bf"),
        limeInk: .init("#362d12"),
        iceBlue: .init("#cfcfff"),
        iceInk: .init("#1e1d3d"),
        panel: .init("#1e2a38"),
        panelAlt: .init("#172433"),
        panelAccent: .init("#ff9a76")
    )

    public static let night = QuackPaletteTokens(
        id: .night,
        bezel: .init("#0a0b0f"),
        screenBg: .init("#000000"),
        inkWhite: .init("#ececf0"),
        clockCyan: .init("#a5bbc7"),
        clockMin: .init("#ced1d8"),
        plateUpper: .init("#0c0e14"),
        plateLower: .init("#08090d"),
        plateBorder: .init("#252734"),
        plateHinge: .init("#050609"),
        trackBg: .init("#0d1017"),
        trackBorder: .init("#323643"),
        idleInk: .init("#bac1cc"),
        raisedBg: .init("#242832"),
        ruleTop: .init("#343640"),
        ruleBottom: .init("#373a45"),
        tileOutline: .init("#313540"),
        cream: .init("#242732"),
        creamInk: .init("#e2e0da"),
        butter: .init("#322d24"),
        butterInk: .init("#e8d9b8"),
        sky: .init("#1e2d35"),
        skyInk: .init("#ccdee5"),
        orange: .init("#543426"),
        orangeInk: .init("#ffe1cb"),
        micBg: .init("#14161c"),
        micRing: .init("#323643"),
        waveform: .init("#e8cfb5"),
        limeCream: .init("#252e2a"),
        limeInk: .init("#dbe5d9"),
        iceBlue: .init("#262b3b"),
        iceInk: .init("#dce1f2"),
        panel: .init("#11151d"),
        panelAlt: .init("#1b202a"),
        panelAccent: .init("#b6d1d9")
    )

    public static func palette(_ id: QuackPaletteID) -> QuackPaletteTokens {
        switch id {
        case .citrus: citrus
        case .alabaster: alabaster
        case .lagoon: lagoon
        case .night: night
        }
    }

    /// Invariant semantic reality tokens (`brand/tokens.json` v2 `colors`).
    public enum Semantic {
        public static let ok = QuackHexColor("#6ec49c")
        public static let warn = QuackHexColor("#e6c15a")
        public static let danger = QuackHexColor("#e07a5f")
        public static let lamp = QuackHexColor("#e5b869")
        public static let cool = QuackHexColor("#84b8e8")
        public static let heat = QuackHexColor("#e07a5f")
        public static let listeningCyan = QuackHexColor("#64d6ef")
    }

    /// Zero-Pill radii (`brand/tokens.json` v2 `radii`; never >= 999px capsule pills).
    public enum Radii {
        public static let bezel: CGFloat = 28
        public static let screen: CGFloat = 20
        public static let card: CGFloat = 18
        public static let tile: CGFloat = 16
        public static let plate: CGFloat = 15
        public static let track: CGFloat = 8
        public static let control: CGFloat = 6
        public static let key: CGFloat = 5
        public static let stamp: CGFloat = 4
        public static let thumb: CGFloat = 3

        public static var jsonKeyMap: [String: Int] {
            [
                "bezel": Int(bezel),
                "screen": Int(screen),
                "card": Int(card),
                "tile": Int(tile),
                "plate": Int(plate),
                "track": Int(track),
                "control": Int(control),
                "key": Int(key),
                "stamp": Int(stamp),
                "thumb": Int(thumb)
            ]
        }
    }

    /// Smooth 68% bottom photo scrim (`brand/tokens.json` v2 `scrims.photo_bottom`).
    public static let photoBottomScrimStops: [Gradient.Stop] = [
        .init(color: QuackHexColor("#08080800").color, location: 0.0),
        .init(color: QuackHexColor("#08080800").color, location: 0.32),
        .init(color: QuackHexColor("#0808082e").color, location: 0.42),
        .init(color: QuackHexColor("#0808089e").color, location: 0.56),
        .init(color: QuackHexColor("#080808d6").color, location: 0.74),
        .init(color: QuackHexColor("#080808eb").color, location: 1.0)
    ]

    /// Motion durations (`brand/tokens.json` v2 `motion`), always gated to nil/0ms in Night/Sleep/still.
    public enum Motion {
        public static let pressSeconds: Double = 0.13
        public static let paletteMorphSeconds: Double = 0.22
        public static let sheetEnterSeconds: Double = 0.195

        public static func press(isStill: Bool) -> Animation? {
            isStill ? nil : .timingCurve(0.2, 0.9, 0.3, 1.0, duration: pressSeconds)
        }

        public static func paletteMorph(isStill: Bool) -> Animation? {
            isStill ? nil : .easeInOut(duration: paletteMorphSeconds)
        }
    }
}

public extension QuackPaletteTokens {
    /// Text, strokes and rails sit on the panel. Tile fills keep their paired inks.
    var warmAccent: QuackHexColor {
        switch id {
        case .night: butterInk
        case .alabaster: panelAccent
        case .citrus, .lagoon: butter
        }
    }

    var coolAccent: QuackHexColor {
        id == .night || id.isLight ? skyInk : sky
    }

    var speechAccent: QuackHexColor {
        id == .night ? orangeInk : orange
    }

    /// The display puts the Minimal face on a dark plate in daylight Alabaster.
    var minimalClockSurface: QuackHexColor { id.isLight ? plateUpper : screenBg }

    /// The clock and code plates stay dark even on Alabaster.
    var plateAccent: QuackHexColor { id == .night ? butterInk : butter }

    /// Same phase colors on the room display, Talk, and the Live Activity.
    func voiceColor(for phase: QuackVoicePhase) -> Color {
        switch phase {
        case .listening: coolAccent.color
        case .speaking: speechAccent.color
        case .connecting, .thinking, .idle: warmAccent.color
        case .error: QuackTokens.Semantic.danger.color
        }
    }
}
