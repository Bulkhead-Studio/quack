// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Foundation

/// Minimal zero-PII audio capture counters sampled from the realtime mic tap.
public struct VoiceAudioSampleStats: Equatable, Sendable {
    public var deliveredFrames: UInt64
    public var hasNonZeroSignal: Bool

    public init(deliveredFrames: UInt64 = 0, hasNonZeroSignal: Bool = false) {
        self.deliveredFrames = deliveredFrames
        self.hasNonZeroSignal = hasNonZeroSignal
    }
}

/// Categorized trigger for an automatic audio route recovery or terminal stall.
public enum VoiceAudioRestartReason: String, Codable, Equatable, Sendable {
    case digitalSilence = "digital_silence"
    case captureStalled = "capture_stalled"
    case startupTimeout = "startup_timeout"
}

/// Deterministic decision emitted by `VoiceAudioHealthMonitor`.
public enum VoiceAudioHealthAction: Equatable, Sendable {
    case pending
    case flowing
    case quiet
    case restart(reason: VoiceAudioRestartReason)
    case stalled(reason: VoiceAudioRestartReason)
}

/// Pure-Swift watchdog that distinguishes normal speech, a genuinely quiet room,
/// iOS "digital silence" (advancing zero-filled VPIO buffers), and a stalled audio clock.
///
/// Permits at most one automatic audio-unit restart per voice turn so broken routes
/// self-heal without ever entering an infinite restart loop in a quiet room.
public struct VoiceAudioHealthMonitor: Sendable {
    public let startupTimeout: TimeInterval
    public let stallTimeout: TimeInterval
    public let digitalSilenceTimeout: TimeInterval

    public private(set) var restartCount = 0
    private var since: TimeInterval
    private var lastFramesAt: TimeInterval
    private var previousFrames: UInt64
    private var started = false
    private var signalSeen = false
    private var recovered = false

    public init(
        now: TimeInterval,
        initialFrames: UInt64 = 0,
        startupTimeout: TimeInterval = 4.0,
        stallTimeout: TimeInterval = 3.0,
        digitalSilenceTimeout: TimeInterval = 2.0
    ) {
        self.startupTimeout = startupTimeout
        self.stallTimeout = stallTimeout
        self.digitalSilenceTimeout = digitalSilenceTimeout
        self.since = now
        self.lastFramesAt = now
        self.previousFrames = initialFrames
    }

    /// Detects whether any PCM16 sample exceeds the digital-silence floor without overflowing `Int16.min`.
    public static func hasRawSignal(_ samples: [Int16], threshold: Int16 = 3) -> Bool {
        samples.withUnsafeBufferPointer { hasRawSignal($0, threshold: threshold) }
    }

    public static func hasRawSignal(_ samples: UnsafeBufferPointer<Int16>, threshold: Int16 = 3) -> Bool {
        let clamped = max(0, min(threshold, Int16.max - 1))
        let neg = -clamped
        for sample in samples {
            if sample > clamped || sample < neg {
                return true
            }
        }
        return false
    }

    /// Resets timing windows after an OS-driven route or engine-configuration rebuild
    /// without consuming the watchdog's single recovery attempt.
    public mutating func noteRouteRestart(now: TimeInterval, deliveredFrames: UInt64) {
        since = now
        lastFramesAt = now
        previousFrames = deliveredFrames
        started = false
        signalSeen = false
    }

    public mutating func evaluate(_ current: VoiceAudioSampleStats, now: TimeInterval) -> VoiceAudioHealthAction {
        let advanced: Bool
        if current.deliveredFrames < previousFrames {
            advanced = current.deliveredFrames > 0
        } else {
            advanced = current.deliveredFrames > previousFrames
        }
        if advanced {
            lastFramesAt = now
            started = true
        }
        previousFrames = current.deliveredFrames

        if current.hasNonZeroSignal {
            signalSeen = true
        }

        let stalledAfterStart = started && (now - lastFramesAt >= stallTimeout)
        let neverStarted = !started && (now - since >= startupTimeout)
        if stalledAfterStart || neverStarted {
            let reason: VoiceAudioRestartReason = stalledAfterStart ? .captureStalled : .startupTimeout
            if recovered {
                return .stalled(reason: reason)
            }
            recovered = true
            restartCount += 1
            started = false
            signalSeen = false
            since = now
            lastFramesAt = now
            return .restart(reason: reason)
        }

        let digitalSilence = started && !signalSeen && (now - since >= digitalSilenceTimeout)
        if digitalSilence {
            if !recovered {
                recovered = true
                restartCount += 1
                started = false
                signalSeen = false
                since = now
                lastFramesAt = now
                return .restart(reason: .digitalSilence)
            }
            return .quiet
        }

        if started && signalSeen {
            return .flowing
        }
        return .pending
    }
}
