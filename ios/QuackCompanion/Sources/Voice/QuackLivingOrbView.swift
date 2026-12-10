// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import QuackKit
import SwiftUI

/// GPU-driven living voice orb combining an animated iOS 18+/26+ `MeshGradient` aura,
/// Liquid Glass lens, and a 5-bar real-time audio spectrum synced to uplink mic RMS
/// and 24 kHz Gemini Live downlink PCM energy (0% GPU cost when idle or Reduce Motion).
struct QuackLivingOrbView: View {
    @Environment(\.quackPalette) private var palette
    @Environment(\.quackStill) private var isStill

    let phase: QuackVoicePhase
    let micLevel: Double
    let outputLevel: Double
    let accentColor: Color

    private var activeEnergy: Double {
        switch phase {
        case .listening: micLevel
        case .speaking: outputLevel
        case .thinking, .connecting: 0.35
        case .yielded: 0.45
        default: 0.0
        }
    }

    private var shouldAnimate: Bool {
        !isStill && (phase.isActive || phase == .yielded)
    }

    var body: some View {
        TimelineView(.animation(minimumInterval: 1.0 / 60.0, paused: !shouldAnimate)) { timeline in
            let t = shouldAnimate ? timeline.date.timeIntervalSinceReferenceDate : 0.0
            let breath = shouldAnimate ? (0.04 * sin(t * 2.4)) : 0.0
            let scale = 1.0 + activeEnergy * 0.16 + breath

            ZStack {
                // Soft ambient GPU halo
                orbMesh(time: t)
                    .frame(width: 214, height: 214)
                    .clipShape(Circle())
                    .blur(radius: phase.isActive ? 28 : 18)
                    .opacity(phase.isActive ? (0.48 + activeEnergy * 0.34) : 0.14)
                    .scaleEffect(scale)

                // Crisp fluid core inside Liquid Glass lens
                orbMesh(time: t * 1.35)
                    .frame(width: 136, height: 136)
                    .clipShape(Circle())
                    .opacity(phase.isActive ? 0.42 : 0.12)
                    .overlay {
                        Circle()
                            .strokeBorder(
                                accentColor.opacity(phase.isActive ? 0.85 : 0.35),
                                lineWidth: phase.isActive ? 2.2 : 1.1
                            )
                    }
                    .modifier(OrbGlassLensModifier(tint: accentColor.opacity(phase.isActive ? 0.24 : 0.08)))
                    .scaleEffect(1.0 + activeEnergy * 0.06)

                VStack(spacing: 8) {
                    QuackMonolithMark()
                        .fill(phase.isActive ? palette.inkWhite.color : accentColor)
                        .frame(width: 48, height: 48)
                        .shadow(color: accentColor.opacity(phase.isActive ? 0.55 : 0.0), radius: 10)
                        .offset(y: phase == .yielded ? -6 : 0)

                    if phase.isActive {
                        QuackSpectrumBars(
                            energy: activeEnergy,
                            time: t,
                            color: accentColor,
                            isStill: isStill
                        )
                    }
                }
            }
            .animation(.spring(duration: 0.24, bounce: 0.25), value: phase)
        }
    }

    @ViewBuilder
    private func orbMesh(time t: Double) -> some View {
        let colors = meshColors
        if #available(iOS 18.0, *) {
            let driftX = Float(0.5 + (shouldAnimate ? 0.18 * sin(t * 1.4) : 0.0))
            let driftY = Float(0.5 + (shouldAnimate ? 0.18 * cos(t * 1.1) : 0.0))
            let yieldShift = Float(phase == .yielded ? -0.18 : 0.0)
            MeshGradient(
                width: 3,
                height: 3,
                points: [
                    [0.0, 0.0], [0.5, 0.0], [1.0, 0.0],
                    [0.0, 0.5], [driftX, max(0.15, min(0.85, driftY + yieldShift))], [1.0, 0.5],
                    [0.0, 1.0], [0.5, 1.0], [1.0, 1.0],
                ],
                colors: colors
            )
        } else {
            RadialGradient(
                colors: [accentColor, accentColor.opacity(0.25), .clear],
                center: .center,
                startRadius: 8,
                endRadius: 96
            )
        }
    }

    private var meshColors: [Color] {
        let bg = palette.raisedBg.color
        let hi = accentColor
        let mid: Color = switch phase {
        case .listening: palette.orange.color.opacity(0.82)
        case .thinking, .connecting: palette.sky.color.opacity(0.90)
        case .speaking: palette.butter.color.opacity(0.85)
        case .yielded: palette.sky.color
        case .error: palette.orange.color
        case .idle: palette.butter.color.opacity(0.55)
        }
        return [
            bg, hi.opacity(0.75), bg,
            mid, hi, mid,
            bg, mid.opacity(0.65), bg,
        ]
    }
}

/// Compact 5-bar real-time audio spectrum (zero extra dependencies, 60 Hz when active).
struct QuackSpectrumBars: View {
    let energy: Double
    let time: Double
    let color: Color
    let isStill: Bool

    private static let weights: [Double] = [0.55, 0.85, 1.0, 0.85, 0.55]

    var body: some View {
        HStack(spacing: 4) {
            ForEach(0..<5, id: \.self) { idx in
                let wave = isStill ? 0.5 : (0.5 + 0.5 * sin(time * 7.5 + Double(idx) * 1.15))
                let height = 5.0 + (16.0 * Self.weights[idx] * max(0.18, energy * 0.85 + wave * 0.35))
                Capsule()
                    .fill(color)
                    .frame(width: 3.5, height: min(22, height))
            }
        }
        .frame(height: 22)
    }
}

private struct OrbGlassLensModifier: ViewModifier {
    let tint: Color

    func body(content: Content) -> some View {
        if #available(iOS 26.0, *) {
            content.glassEffect(.regular.tint(tint).interactive(), in: .circle)
        } else {
            content
        }
    }
}
