// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Foundation
import Testing
@testable import QuackKit

struct TalkPresentationTests {
    @Test(arguments: QuackPaletteID.allCases)
    func controlAndClockContrast(_ id: QuackPaletteID) {
        let palette = QuackTokens.palette(id)
        func luminance(_ color: QuackHexColor) -> Double {
            func linear(_ component: Double) -> Double {
                component <= 0.04045 ? component / 12.92 : pow((component + 0.055) / 1.055, 2.4)
            }
            return 0.2126 * linear(color.red) + 0.7152 * linear(color.green) + 0.0722 * linear(color.blue)
        }
        func contrast(_ a: QuackHexColor, _ b: QuackHexColor) -> Double {
            let x = luminance(a)
            let y = luminance(b)
            return (max(x, y) + 0.05) / (min(x, y) + 0.05)
        }
        for background in [palette.panel, palette.screenBg, palette.trackBg] {
            #expect(contrast(palette.warmAccent, background) >= 4.5)
            #expect(contrast(palette.coolAccent, background) >= 4.5)
            // The speech waveform is a graphic, accompanied by a full-contrast text label.
            #expect(contrast(palette.speechAccent, background) >= 3)
        }
        for surface in [palette.plateUpper, palette.plateLower, palette.minimalClockSurface] {
            #expect(contrast(palette.clockCyan, surface) >= 4.5)
            #expect(contrast(palette.clockMin, surface) >= 4.5)
        }
        #expect(contrast(palette.plateAccent, palette.plateUpper) >= 4.5)
        #expect(contrast(palette.plateAccent, palette.plateLower) >= 4.5)
    }

    @Test func onlyCurrentActionsCanBeUndone() {
        let now = Date(timeIntervalSince1970: 1_800_000_000)
        func badge(_ id: String, _ tool: String, _ label: String? = nil) -> VoiceToolBadge {
            VoiceToolBadge(
                id: id, tool: tool, isCompleted: true,
                timerEndDate: tool == "timer.set" ? now.addingTimeInterval(30) : nil,
                timerLabel: label, undoPrompt: VoiceToolBadge.defaultUndoPrompt(for: tool, timerLabel: label)
            )
        }
        let lights = badge("one", "home.set")
        let fan = badge("two", "home.set")
        let unnamed = badge("three", "timer.set")
        let tea = badge("four", "timer.set", "Tea")
        let pasta = badge("five", "timer.set", "Pasta")
        var cards = [lights, fan, unnamed, tea, pasta]
        #expect(!lights.canRequestUndo(in: cards, at: now))
        #expect(fan.canRequestUndo(in: cards, at: now))
        #expect(!unnamed.canRequestUndo(in: cards, at: now))
        #expect(tea.canRequestUndo(in: cards, at: now))
        #expect(!tea.canRequestUndo(in: cards, at: now.addingTimeInterval(30)))
        cards[1].isUndone = true
        #expect(!fan.canRequestUndo(in: cards, at: now))
        #expect(!lights.canRequestUndo(in: cards, at: now))
        cards.removeLast()
        #expect(!pasta.canRequestUndo(in: cards, at: now))
    }

    @Test func onlyHomeChangesOfferUndo() {
        for tool in ["home.list", "home.get", "home.scene"] {
            #expect(VoiceToolBadge.defaultUndoPrompt(for: tool, timerLabel: nil) == nil)
        }
        let light = VoiceToolBadge(id: "light", tool: "home.set", isCompleted: true,
                                   undoPrompt: VoiceToolBadge.defaultUndoPrompt(for: "home.set", timerLabel: nil))
        let scene = VoiceToolBadge(id: "scene", tool: "home.scene", isCompleted: true)
        #expect(!light.canRequestUndo(in: [light, scene], at: .now))
    }

    @Test func cancellationNeedsTheMatchingTimerReceipt() throws {
        let started = try #require(QuackVoiceEngineEvent.decode(
            fromJSONString: #"{"type":"tool_result","turn_id":7,"call_id":"a","tool":"timer.set","ok":true,"output":{"timer":{"id":"first","label":"Tea","duration_secs":60}}}"#
        ))
        #expect(started.event == .toolResult(callId: "a", tool: "timer.set", ok: true,
                                              timerSeconds: 60, timerLabel: "Tea", timerID: "first"))
        let cancelled = try #require(QuackVoiceEngineEvent.decode(
            fromJSONString: #"{"type":"tool_result","turn_id":7,"call_id":"b","tool":"timer.cancel","ok":true,"output":{"cancelled":{"id":"second","label":"Tea"}}}"#
        ))
        #expect(cancelled.event == .toolResult(callId: "b", tool: "timer.cancel", ok: true, timerID: "second"))
        let failed = try #require(QuackVoiceEngineEvent.decode(
            fromJSONString: #"{"type":"tool_result","turn_id":7,"call_id":"c","tool":"timer.cancel","ok":false,"output":{"cancelled":{"id":"first"}}}"#
        ))
        #expect(failed.event == .toolResult(callId: "c", tool: "timer.cancel", ok: false))
        let end = Date.now.addingTimeInterval(60)
        var card = VoiceToolBadge(id: "a", tool: "timer.set", isCompleted: true, timerEndDate: end,
                                  timerLabel: "Tea", undoPrompt: "Cancel the Tea timer.")
        card.timerID = "first"
        card.isUndoRequested = true
        #expect(!card.canRequestUndo(in: [card], at: .now))
        let other = card.confirmTimerCancellation(id: "second")
        #expect(!other)
        #expect(card.timerEndDate == end)
        #expect(!card.isUndone)
        card.isUndoRequested = false
        #expect(card.canRequestUndo(in: [card], at: .now))
        let matched = card.confirmTimerCancellation(id: "first")
        #expect(matched)
        #expect(card.timerEndDate == nil)
        #expect(card.isUndone)
        #expect(!card.canRequestUndo(in: [card], at: .now))
    }

    @Test func phasesDistinguishStoppingFromInterrupting() {
        #expect(QuackVoicePhase.idle.actionLabel == "Start talking")
        #expect(QuackVoicePhase.connecting.actionLabel == "Cancel connection")
        #expect(QuackVoicePhase.listening.actionLabel == "Stop listening")
        #expect(QuackVoicePhase.thinking.actionLabel == "Stop request")
        #expect(QuackVoicePhase.speaking.actionLabel == "Interrupt")
        #expect(QuackVoicePhase.error.actionLabel == "Try again")
        #expect(!QuackVoicePhase.error.isActive)
        #expect(QuackVoicePhase.speaking.isActive)
        #expect(QuackVoicePhase.speaking.stageLabel == "Speaking")
        #expect(QuackVoicePhase.listening.stageLabel == "Listening")
        #expect(QuackVoicePhase.thinking.stageLabel == "Thinking")
    }
}
