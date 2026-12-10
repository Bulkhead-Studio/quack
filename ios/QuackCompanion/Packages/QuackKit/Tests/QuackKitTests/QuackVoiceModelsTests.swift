// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Foundation
import Testing
@testable import QuackKit

@Suite("Quack Voice Priority, Sync & Attribution")
struct QuackVoiceModelsTests {
    @Test("Sound commands yield to nearby LAN display on built-in speaker, stay local on AirPods/remote")
    func soundCommandPriorityRouting() {
        let kitchen = NearbyDisplayInfo(unitId: "unit-k", friendlyName: "Kitchen", isLAN: true, seenAgeMs: 1_200)
        var state = MobileProximityState(
            nearbyDisplay: kitchen,
            audioRoute: .builtInSpeaker,
            preferNearbyDisplayForSound: true,
            explicitLocalOverride: false
        )

        #expect(state.willYieldSoundToNearbyDisplay)
        #expect(state.delegatedDisplayName(for: "sounds.play") == "Kitchen")
        #expect(state.delegatedDisplayName(for: "music.play") == "Kitchen")
        #expect(state.delegatedDisplayName(for: "weather.get") == nil)

        // Headphones keep audio in the user's ears.
        state.audioRoute = .headphones
        #expect(!state.willYieldSoundToNearbyDisplay)
        #expect(state.delegatedDisplayName(for: "music.play") == nil)

        // CarPlay keeps audio in the car.
        state.audioRoute = .bluetoothCar
        #expect(state.delegatedDisplayName(for: "sounds.play") == nil)

        // Remote (Tailscale only, not home LAN) stays local.
        state.audioRoute = .builtInSpeaker
        state.nearbyDisplay = NearbyDisplayInfo(unitId: "unit-k", friendlyName: "Kitchen", isLAN: false, seenAgeMs: 500)
        #expect(state.delegatedDisplayName(for: "sounds.play") == nil)

        // Explicit local override ("on my phone") stays local even next to Kitchen display.
        state.nearbyDisplay = kitchen
        state.explicitLocalOverride = true
        #expect(state.delegatedDisplayName(for: "sounds.play") == nil)
    }

    @Test("Decodes Rust FFI lifecycle, delegation, and wake-yield events cleanly")
    func decodeEngineEvents() throws {
        let stateEv = QuackVoiceEngineEvent.decode(
            fromJSONString: #"{"type":"state","state":"listening","turn_id":7}"#
        )
        #expect(stateEv == .state(.listening, turnId: 7))

        let delegatedTool = QuackVoiceEngineEvent.decode(
            fromJSONString: #"{"type":"tool_call","call_id":"c1","tool":"sounds.play","routing":{"route":"delegate_to_nearby_display","unit_id":"u1","friendly_name":"Kitchen","reason":"nearby_display_sound_priority"}}"#
        )
        #expect(delegatedTool == .toolCall(callId: "c1", tool: "sounds.play", delegatedDisplayName: "Kitchen"))

        let yieldEv = QuackVoiceEngineEvent.decode(
            fromJSONString: #"{"type":"yielded","unit_id":"u1","friendly_name":"Kitchen","reason":"active_session"}"#
        )
        #expect(yieldEv == .yielded(unitId: "u1", friendlyName: "Kitchen", reason: "active_session"))

        let outcomeData = Data(#"{"decision":"yield_to_display","unit_id":"u1","friendly_name":"Kitchen","reason":"higher_priority_simultaneous_wake"}"#.utf8)
        let outcome = try JSONDecoder().decode(WakeArbitrationOutcome.self, from: outcomeData)
        #expect(outcome == .yieldToDisplay(unitId: "u1", friendlyName: "Kitchen", reason: "higher_priority_simultaneous_wake"))

        let timerResult = QuackVoiceEngineEvent.decode(
            fromJSONString: #"{"type":"tool_result","call_id":"t1","tool":"timer.set","ok":true,"output":{"timer":{"id":"tm-1","label":"Pasta","duration_secs":300}}}"#
        )
        #expect(timerResult == .toolResult(callId: "t1", tool: "timer.set", ok: true, timerSeconds: 300, timerLabel: "Pasta"))
        #expect(VoiceToolBadge.defaultUndoPrompt(for: "timer.set", timerLabel: "Pasta") == "Cancel the Pasta timer.")
        #expect(VoiceToolBadge.defaultUndoPrompt(for: "sounds.play", timerLabel: nil) == "Stop playing sounds.")
        #expect(VoiceToolBadge.defaultUndoPrompt(for: "home.control", timerLabel: nil) != nil)
        #expect(VoiceToolBadge.defaultUndoPrompt(for: "weather.get", timerLabel: nil) == nil)
    }

    @Test("Keychain Gemini API key store trims and clears safely")
    func geminiKeyStoreRoundTrip() throws {
        let mem = InMemoryTokenStore()
        let store = QuackVoiceKeyStore(tokenStore: mem)
        #expect(!store.hasGeminiAPIKey)
        try store.saveGeminiAPIKey("  test-gemini-placeholder  ")
        #expect(store.hasGeminiAPIKey)
        #expect(store.loadGeminiAPIKey() == "test-gemini-placeholder")
        store.clearGeminiAPIKey()
        #expect(!store.hasGeminiAPIKey)
    }

    @Test("Open source attribution catalog credits upstream home-companion and MPL-2.0 symphonia")
    func attributionCatalogCompleteness() {
        let ids = Set(OpenSourceAttributionCatalog.items.map(\.id))
        #expect(ids.contains("quack-ios-core"))
        #expect(ids.contains("home-companion"))
        #expect(ids.contains("slint"))
        #expect(ids.contains("symphonia"))
        #expect(ids.contains("fonts"))
    }
}
