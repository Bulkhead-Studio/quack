// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Foundation
import Testing
@testable import QuackKit

@Suite("Quack voice ownership, sync and attribution")
struct QuackVoiceModelsTests {
    @MainActor
    @Test("An occupied display leaves phone audio, capture and feedback unopened")
    func occupiedDisplayStaysSilent() async throws {
        let admission = VoiceTurnAdmission()
        var opened = false
        let started = try await admission.start(
            authorize: {},
            claim: { _ in nil },
            open: { _ in opened = true },
            release: { _ in Issue.record("Released a turn the phone never owned") }
        )
        #expect(!started)
        #expect(!opened)
        #expect(!admission.isBusy)
    }

    @MainActor
    @Test("A stopped request cannot activate audio or release its successor")
    func staleAdmissionIsReleased() async throws {
        let admission = VoiceTurnAdmission()
        var opened: [UInt64] = []
        var released: [UInt64] = []
        let started = try await admission.start(
            authorize: {},
            claim: { _ in
                _ = admission.cancel()
                let next = try await admission.start(
                    authorize: {}, claim: { _ in 12 },
                    open: { opened.append($0) }, release: { released.append($0) }
                )
                #expect(next)
                return 11
            },
            open: { opened.append($0) },
            release: { released.append($0) }
        )
        #expect(!started)
        #expect(opened == [12])
        #expect(released == [11])
        #expect(admission.owns(12))
        #expect(!admission.owns(11))
    }

    @MainActor
    @Test("An audio startup failure releases the claim and permits another turn")
    func failedAudioReleases() async throws {
        let admission = VoiceTurnAdmission()
        enum AudioFailure: Error { case unavailable }
        var released: [UInt64] = []
        await #expect(throws: AudioFailure.self) {
            _ = try await admission.start(
                authorize: {}, claim: { _ in 31 }, open: { _ in throw AudioFailure.unavailable },
                release: { released.append($0) }
            )
        }
        #expect(released == [31])
        #expect(!admission.isBusy)
    }

    @Test("Rust events belong to one turn and tool cards never label a different speaker")
    func decodeEngineEvents() throws {
        let state = try #require(QuackVoiceEngineEvent.decode(
            fromJSONString: #"{"type":"state","state":"listening","turn_id":7}"#
        ))
        #expect(state.turnID == 7)
        #expect(state.event == .state(.listening))
        #expect(QuackVoiceEngineEvent.decode(fromJSONString: #"{"type":"state","state":"idle"}"#) == nil)

        let call = try #require(QuackVoiceEngineEvent.decode(
            fromJSONString: #"{"type":"tool_call","call_id":"c1","turn_id":7,"tool":"sounds.play"}"#
        ))
        #expect(call.event == .toolCall(callId: "c1", tool: "sounds.play"))

        let timer = try #require(QuackVoiceEngineEvent.decode(
            fromJSONString: #"{"type":"tool_result","call_id":"t1","turn_id":7,"tool":"timer.set","ok":true,"output":{"timer":{"label":"Pasta","duration_secs":300}}}"#
        ))
        #expect(timer.event == .toolResult(callId: "t1", tool: "timer.set", ok: true, timerSeconds: 300, timerLabel: "Pasta"))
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
