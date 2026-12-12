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

    @Test("PCM16Resampler converts 48k, 44.1k, 24k, 16k, and 8k mono buffers cleanly to 16 kHz Int16")
    func pcm16ResamplerCoversAllHardwareRates() {
        for sampleRate in [48_000.0, 44_100.0, 24_000.0, 16_000.0, 8_000.0] {
            let resampler = PCM16Resampler(targetSampleRate: 16_000)
            let totalFrames = Int(sampleRate * 0.1) // 100 ms of 440 Hz tone
            let input: [Float] = (0..<totalFrames).map { i in
                0.5 * sinf(Float(2.0 * Double.pi * 440.0 * Double(i) / sampleRate))
            }
            let (out, rmsDbfs) = input.withUnsafeBufferPointer {
                resampler.processFloatMono($0, inputSampleRate: sampleRate)
            }
            // 100 ms at 16 kHz = ~1600 samples (+/- 4 for fractional phase).
            #expect(abs(out.count - 1600) <= 4, "rate=\(sampleRate) got \(out.count)")
            #expect(rmsDbfs > -15.0 && rmsDbfs < -5.0, "rate=\(sampleRate) rms=\(rmsDbfs)")
        }
    }
}
