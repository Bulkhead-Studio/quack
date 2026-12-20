// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Foundation

/// Platform-neutral snapshot of the Dynamic Island & Lock Screen Live Activity state.
/// Mirrors `QuackVoiceActivityAttributes.ContentState` so scheduling and coalescing
/// can be verified deterministically on macOS without ActivityKit.
public struct VoiceActivitySnapshot: Equatable, Hashable, Sendable {
    public var phase: QuackVoicePhase
    public var caption: String?
    public var activeTimerLabel: String?
    public var activeTimerEndDate: Date?

    public init(
        phase: QuackVoicePhase,
        caption: String? = nil,
        activeTimerLabel: String? = nil,
        activeTimerEndDate: Date? = nil
    ) {
        self.phase = phase
        let trimmed = caption?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        self.caption = trimmed.isEmpty ? nil : String(trimmed.prefix(96))
        self.activeTimerLabel = activeTimerLabel
        self.activeTimerEndDate = activeTimerEndDate
    }

    public func isLive(at now: Date = Date()) -> Bool {
        phase.isActive || (activeTimerEndDate.map { $0 > now } ?? false)
    }

    public var isLive: Bool {
        isLive(at: Date())
    }

    /// ActivityKit relevance score prioritizing errors and active replies over routine states.
    public func relevanceScore(at now: Date = Date()) -> Double {
        switch phase {
        case .error:
            return 100
        case .speaking:
            return 80
        case .listening, .thinking, .connecting:
            return 60
        case .idle:
            return (activeTimerEndDate.map { $0 > now } ?? false) ? 40 : 0
        }
    }

    public var relevanceScore: Double {
        relevanceScore(at: Date())
    }
}

/// How launch-time orphan cleanup handles an existing Live Activity from a previous process.
public enum VoiceActivityOrphanDisposition: Equatable, Sendable {
    /// Idle activity with a still-running future countdown timer — leave intact.
    case keep
    /// Active voice turn crashed while a future timer is still running — clear active voice badge.
    case downgradeToIdleTimer
    /// No future timer remains — end immediately.
    case end
}

/// Single-flight, priority-aware ActivityKit dispatch state machine.
///
/// Guarantees at most one `Activity.update` XPC call is in flight at a time, coalesces
/// rapid streaming caption deltas behind `minRoutineInterval`, and lets phase/timer/error
/// transitions preempt any pending throttle sleep immediately.
public struct VoiceActivityDispatchState: Sendable {
    public enum EnqueueDecision: Equatable, Sendable {
        case noop
        case startLoop(generation: UInt64)
        case preemptThrottleAndStartLoop(generation: UInt64)
    }

    public enum LoopStep: Equatable, Sendable {
        case send(VoiceActivitySnapshot, relevanceScore: Double)
        case wait(TimeInterval)
        case done
    }

    public let minRoutineInterval: TimeInterval

    public private(set) var generation: UInt64 = 0
    public private(set) var inFlight = false
    public private(set) var waitingForThrottle = false
    public private(set) var lastSent: VoiceActivitySnapshot?
    private var latestDesired: VoiceActivitySnapshot?
    private var pendingUrgent = false
    private var lastSentAt: TimeInterval = -.infinity

    public init(minRoutineInterval: TimeInterval = 0.25) {
        self.minRoutineInterval = max(0, minRoutineInterval)
    }

    /// Decides whether an existing Live Activity found at app launch should be kept,
    /// downgraded to an idle countdown timer, or ended immediately.
    public static func orphanDisposition(
        phase: QuackVoicePhase?,
        activeTimerEndDate: Date?,
        now: Date = Date()
    ) -> VoiceActivityOrphanDisposition {
        guard let endDate = activeTimerEndDate, endDate > now else {
            return .end
        }
        return phase == .idle ? .keep : .downgradeToIdleTimer
    }

    public mutating func enqueue(
        _ snapshot: VoiceActivitySnapshot,
        now: TimeInterval,
        urgent: Bool = false
    ) -> EnqueueDecision {
        let isUrgent = urgent || isStructurallyUrgent(snapshot)

        if !inFlight && lastSent == snapshot {
            latestDesired = nil
            pendingUrgent = false
            return .noop
        }

        latestDesired = snapshot
        if isUrgent {
            pendingUrgent = true
        }

        if inFlight {
            if waitingForThrottle && pendingUrgent {
                generation &+= 1
                waitingForThrottle = false
                return .preemptThrottleAndStartLoop(generation: generation)
            }
            return .noop
        }

        generation &+= 1
        inFlight = true
        waitingForThrottle = false
        return .startLoop(generation: generation)
    }

    /// Called by the active single-flight loop for `generation` to decide its next action.
    public mutating func nextStep(now: TimeInterval, generation: UInt64) -> LoopStep {
        guard self.generation == generation, inFlight else {
            return .done
        }
        guard let desired = latestDesired, desired != lastSent else {
            latestDesired = nil
            pendingUrgent = false
            waitingForThrottle = false
            inFlight = false
            return .done
        }

        let urgent = pendingUrgent || isStructurallyUrgent(desired)
        if !urgent && minRoutineInterval > 0 {
            let elapsed = now - lastSentAt
            if elapsed < minRoutineInterval {
                waitingForThrottle = true
                return .wait(minRoutineInterval - elapsed)
            }
        }

        waitingForThrottle = false
        pendingUrgent = false
        return .send(desired, relevanceScore: desired.relevanceScore)
    }

    /// Records completion of an `Activity.update` call for `generation`.
    public mutating func didSend(
        _ snapshot: VoiceActivitySnapshot,
        now: TimeInterval,
        generation: UInt64
    ) {
        guard self.generation == generation else { return }
        lastSent = snapshot
        lastSentAt = now
        if latestDesired == snapshot {
            latestDesired = nil
        }
    }

    /// Records the initial snapshot published synchronously via `Activity.request`.
    public mutating func didRequestInitial(_ snapshot: VoiceActivitySnapshot, now: TimeInterval) {
        generation &+= 1
        inFlight = false
        waitingForThrottle = false
        latestDesired = nil
        pendingUrgent = false
        lastSent = snapshot
        lastSentAt = now
    }

    /// Resets all in-flight state when the Live Activity ends or is dismissed by the user.
    public mutating func reset() {
        generation &+= 1
        inFlight = false
        waitingForThrottle = false
        latestDesired = nil
        pendingUrgent = false
        lastSent = nil
        lastSentAt = -.infinity
    }

    private func isStructurallyUrgent(_ snapshot: VoiceActivitySnapshot) -> Bool {
        guard let lastSent else { return true }
        return lastSent.phase != snapshot.phase
            || lastSent.activeTimerEndDate != snapshot.activeTimerEndDate
            || lastSent.activeTimerLabel != snapshot.activeTimerLabel
    }
}
