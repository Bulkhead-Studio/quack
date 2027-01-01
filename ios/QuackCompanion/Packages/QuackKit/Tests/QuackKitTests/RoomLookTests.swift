// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Testing
@testable import QuackKit

struct RoomLookTests {
    let home = HomeDefaults(palette: .lagoon, clockFace: .analog, screensaverSlideSeconds: 30)

    @Test func previewRespectsPartialOverridesAndCancellation() {
        let settings = DeviceSettingsSnapshot(clockFace: "mint_light", accent: "citrus", homeOverrides: ["clock_face"])
        var draft = RoomLook(settings: settings, defaults: home)
        #expect(draft.colors == .lagoon)
        #expect(draft.face == .minimal)
        #expect(!draft.followsHome)
        draft.face = .night
        #expect(RoomLook(settings: settings, defaults: home).face == .minimal)
        #expect(settings.homeOverrides == ["clock_face"])
    }

    @Test func applyKeepsUnrelatedChangesAndWritesScopeTogether() {
        var settings = DeviceSettingsSnapshot()
        var draft = RoomLook(settings: settings, defaults: home)
        #expect(draft.followsHome)
        draft.followsHome = false
        draft.colors = .alabaster
        draft.face = .minimal
        settings.homeOverrides = ["screensaver", "voice_provider"]
        let args = draft.patch(preserving: settings, defaults: home)
        #expect(args["clock_face"] == .string("mint_light"))
        #expect(args["palette"] == .string("alabaster"))
        #expect(args["home_overrides"] == .array(["clock_face", "palette", "screensaver", "voice_provider"].map(JSONValue.string)))
        #expect(args.count == 3)
        draft.followsHome = true
        settings.homeOverrides.append(contentsOf: ["clock_face", "palette"])
        let reset = draft.patch(preserving: settings, defaults: home)
        #expect(reset["palette"] == .string("lagoon"))
        #expect(reset["clock_face"] == .string("analog"))
        #expect(reset["home_overrides"] == .array([.string("screensaver"), .string("voice_provider")]))
    }

    @Test func homeApplySkipsUnknownAndCustomFields() {
        #expect(home.patch(for: nil).isEmpty)
        let custom = DeviceSettingsSnapshot(homeOverrides: ["screensaver", "clock_face"])
        #expect(home.patch(for: custom) == ["palette": .string("lagoon")])
        let all = DeviceSettingsSnapshot(homeOverrides: ["screensaver", "clock_face", "palette"])
        #expect(home.patch(for: all).isEmpty)
        let inherited = home.patch(for: DeviceSettingsSnapshot())
        #expect(inherited["screensaver_slide_seconds"] == .int(30))
        #expect(inherited["clock_face"] == .string("analog"))
        #expect(inherited["home_overrides"] == nil)
    }
}
