// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import CoreHaptics
import Foundation

/// Minimal 0%-idle-battery `CoreHaptics` voice feedback engine (`isAutoShutdownEnabled = true`).
@MainActor
final class QuackVoiceHaptics {
    private var engine: CHHapticEngine?
    private let supported: Bool

    init() {
        supported = CHHapticEngine.capabilitiesForHardware().supportsHaptics
    }

    func playWake() {
        play([
            event(time: 0.0, intensity: 0.45, sharpness: 0.35),
            event(time: 0.065, intensity: 0.72, sharpness: 0.55),
        ])
    }

    func playBargeIn() {
        play([event(time: 0.0, intensity: 0.90, sharpness: 0.85)])
    }

    func playYielded() {
        play([
            event(time: 0.0, intensity: 0.55, sharpness: 0.45),
            event(time: 0.09, intensity: 0.25, sharpness: 0.20),
        ])
    }

    func playToolDone(succeeded: Bool) {
        if succeeded {
            play([event(time: 0.0, intensity: 0.55, sharpness: 0.70)])
        } else {
            play([
                event(time: 0.0, intensity: 0.65, sharpness: 0.50),
                event(time: 0.08, intensity: 0.65, sharpness: 0.40),
            ])
        }
    }

    func playHoldStart() {
        play([event(time: 0.0, intensity: 0.62, sharpness: 0.60)])
    }

    func playHoldLock() {
        play([
            event(time: 0.0, intensity: 0.55, sharpness: 0.75),
            event(time: 0.055, intensity: 0.85, sharpness: 0.90),
        ])
    }

    func playCancel() {
        play([event(time: 0.0, intensity: 0.38, sharpness: 0.25)])
    }

    private func event(time: TimeInterval, intensity: Float, sharpness: Float) -> CHHapticEvent {
        CHHapticEvent(
            eventType: .hapticTransient,
            parameters: [
                CHHapticEventParameter(parameterID: .hapticIntensity, value: intensity),
                CHHapticEventParameter(parameterID: .hapticSharpness, value: sharpness),
            ],
            relativeTime: time
        )
    }

    private func play(_ events: [CHHapticEvent]) {
        guard supported, !events.isEmpty else { return }
        do {
            let eng = try ensureEngine()
            try eng.start()
            let pattern = try CHHapticPattern(events: events, parameters: [])
            let player = try eng.makePlayer(with: pattern)
            try player.start(atTime: CHHapticTimeImmediate)
        } catch {
            // Haptics are strictly additive; never disrupt an active voice turn.
        }
    }

    private func ensureEngine() throws -> CHHapticEngine {
        if let engine { return engine }
        let fresh = try CHHapticEngine()
        fresh.isAutoShutdownEnabled = true
        fresh.resetHandler = { [weak self] in
            Task { @MainActor [weak self] in
                try? self?.engine?.start()
            }
        }
        engine = fresh
        return fresh
    }
}
