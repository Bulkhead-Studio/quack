// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import QuackKit
import SwiftUI

/// Mirrors QuackLiveWave on the room display. Only listening and speaking
/// respond to measured levels. Idle, errors and reduced motion stay still.
struct QuackTalkWaveform: View {
    @Environment(\.quackPalette) private var palette
    @Environment(\.quackStill) private var isStill
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    let phase: QuackVoicePhase
    let micLevel: Double
    let outputLevel: Double

    var body: some View {
        let frozen = isStill || reduceMotion || !phase.isActive || palette.id == .night
        let thinking = phase == .thinking || phase == .connecting
        let level = phase == .speaking ? outputLevel : micLevel
        let color = palette.voiceColor(for: phase)
        TimelineView(.animation(minimumInterval: 1.0 / 30, paused: frozen)) { context in
            let time = context.date.timeIntervalSinceReferenceDate
            let beat = frozen ? 0 : time * 2 * Double.pi / (thinking ? 1.4 : 0.9)
            Canvas { canvas, size in
                let step = size.width / 35
                let width = step * 0.62
                for index in 0..<35 {
                    let i = Double(index)
                    let envelope = 0.18 + 0.82 * sin((i + 0.5) / 35 * .pi)
                    let pulse = abs(sin(beat + i * (thinking ? 15 : 39) * .pi / 180))
                    let energy = frozen ? 0 : min(1, max(0, level))
                    let amplitude = thinking ? 0.18 * pulse : 0.35 * pulse + 0.53 * energy
                    let height = max(width, size.height * CGFloat(envelope * (0.12 + amplitude)))
                    let rect = CGRect(x: (CGFloat(index) + 0.19) * step, y: (size.height - height) / 2,
                                      width: width, height: height)
                    canvas.fill(Path(roundedRect: rect, cornerRadius: width / 2), with: .color(color))
                }
            }
        }
        .frame(maxWidth: 460)
        .accessibilityHidden(true)
    }
}
