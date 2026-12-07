// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Foundation
import Testing
#if os(iOS) && canImport(UIKit)
import UIKit
#endif
@testable import QuackKit

@Suite("Design Token Parity Against brand/tokens.json")
struct TokenParityTests {
    private func repoBrandTokensURL() -> URL {
        // Packages/QuackKit/Tests/QuackKitTests/TokenParityTests.swift -> repo root (6 levels up)
        var url = URL(fileURLWithPath: #filePath)
        for _ in 0..<6 {
            url.deleteLastPathComponent()
        }
        return url.appendingPathComponent("brand/tokens.json")
    }

    @Test("Every v3 palette hex matches brand/tokens.json verbatim")
    func palettesMatchBrandTokens() throws {
        let tokensURL = repoBrandTokensURL()
        guard FileManager.default.fileExists(atPath: tokensURL.path) else {
            // In iOS Simulator sandbox the host repo path is outside the container; still assert internal invariants.
            for paletteId in QuackPaletteID.allCases {
                let map = QuackTokens.palette(paletteId).jsonKeyMap
                #expect(map.count == 34)
                for (_, hex) in map {
                    #expect(hex.hasPrefix("#") && (hex.count == 7 || hex.count == 9))
                }
            }
            return
        }

        let data = try Data(contentsOf: tokensURL)
        let root = try #require(try JSONSerialization.jsonObject(with: data) as? [String: Any])
        let palettes = try #require(root["palettes"] as? [String: [String: String]])

        for paletteId in QuackPaletteID.allCases {
            let expected = try #require(palettes[paletteId.rawValue], "Missing palette \(paletteId.rawValue) in brand/tokens.json")
            let actual = QuackTokens.palette(paletteId).jsonKeyMap
            for (key, expectedHex) in expected {
                #expect(
                    actual[key] == expectedHex.lowercased(),
                    "Mismatch for \(paletteId.rawValue).\(key): expected \(expectedHex), got \(actual[key] ?? "nil")"
                )
            }
        }
    }

    @Test("Zero-Pill radii match brand/tokens.json and never allow capsule 999px")
    func radiiMatchZeroPillContract() throws {
        for (key, radius) in QuackTokens.Radii.jsonKeyMap {
            #expect(radius < 999, "Zero-Pill violation on radii.\(key) = \(radius)")
        }

        let tokensURL = repoBrandTokensURL()
        guard FileManager.default.fileExists(atPath: tokensURL.path) else { return }

        let data = try Data(contentsOf: tokensURL)
        let root = try #require(try JSONSerialization.jsonObject(with: data) as? [String: Any])
        let radii = try #require(root["radii"] as? [String: Any])
        for (key, actualValue) in QuackTokens.Radii.jsonKeyMap {
            if let expectedValue = radii[key] as? Int {
                #expect(actualValue == expectedValue, "Mismatch for radii.\(key): expected \(expectedValue), got \(actualValue)")
            }
        }
    }

    @Test("Night and Sleep stillness disables motion animations")
    func nightStillnessDisablesAnimations() {
        #expect(QuackTokens.Motion.press(isStill: true) == nil)
        #expect(QuackTokens.Motion.paletteMorph(isStill: true) == nil)
        #expect(QuackTokens.Motion.press(isStill: false) != nil)
        #expect(QuackTokens.Motion.paletteMorph(isStill: false) != nil)
    }

    @Test("Legacy accent presets map cleanly onto Quack OS v3 palettes")
    func legacyAccentMapping() {
        #expect(QuackPaletteID.resolve(fromBackend: "citrus") == .citrus)
        #expect(QuackPaletteID.resolve(fromBackend: "alabaster") == .alabaster)
        #expect(QuackPaletteID.resolve(fromBackend: "lagoon") == .lagoon)
        #expect(QuackPaletteID.resolve(fromBackend: "sage") == .lagoon)
        #expect(QuackPaletteID.resolve(fromBackend: "glacier") == .lagoon)
        #expect(QuackPaletteID.resolve(fromBackend: "amber") == .citrus)
        #expect(QuackPaletteID.resolve(fromBackend: "alabaster", isNight: true) == .night)
    }

    #if os(iOS) && canImport(UIKit)
    @Test("iOS app bundle preserves LaunchScreen, Bonjour _quack._tcp, export compliance, and DM Sans fonts")
    func iosHostBundleIntegrity() throws {
        let info = try #require(Bundle.main.infoDictionary)
        #expect(info["UILaunchScreen"] != nil, "UILaunchScreen missing — app would run letterboxed in legacy mode")
        let bonjour = try #require(info["NSBonjourServices"] as? [String])
        #expect(bonjour.contains("_quack._tcp"))
        #expect(bonjour.contains("_home-assistant._tcp"))
        #expect((info["ITSAppUsesNonExemptEncryption"] as? Bool) == false)

        let urlTypes = try #require(info["CFBundleURLTypes"] as? [[String: Any]])
        let schemes = urlTypes.flatMap { $0["CFBundleURLSchemes"] as? [String] ?? [] }
        #expect(schemes.contains("quack"))

        let bundleId = try #require(Bundle.main.bundleIdentifier)
        let bgIds = try #require(info["BGTaskSchedulerPermittedIdentifiers"] as? [String])
        #expect(bgIds.contains("\(bundleId).photo-sync"))
        #expect(bgIds.contains("\(bundleId).calendar-sync"))

        #expect(UIFont(name: "DMSans-Bold", size: 16) != nil, "Bundled DMSans-Bold font failed to load")
        #expect(UIFont(name: "DMSansTnum-Bold", size: 16) != nil, "Bundled DMSansTnum-Bold font failed to load")
        #expect(UIFont(name: "Heebo-Bold", size: 16) != nil, "Bundled Heebo-Bold font failed to load")
    }
    #endif
}
