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
