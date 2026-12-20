// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

#if canImport(ActivityKit) && os(iOS)
@preconcurrency import ActivityKit
#endif
import Foundation
import os
import QuackKit
#if canImport(UIKit)
import UIKit
#endif

/// Coordinates Dynamic Island & Lock Screen Live Activity updates over ActivityKit XPC.
/// Uses `VoiceActivityDispatchState` for single-flight, coalesced updates, sweeps orphaned
/// activities from crashed sessions, observes user dismissals, and drops to 0% idle on end.
@MainActor
final class QuackVoiceActivityManager {
    private static let logger = Logger(subsystem: "org.projectquack.companion", category: "voice-activity")

    #if canImport(ActivityKit) && os(iOS)
    private var currentActivity: Activity<QuackVoiceActivityAttributes>?
    private var dispatch = VoiceActivityDispatchState()
    private var lastDesiredSnapshot: VoiceActivitySnapshot?
    private var suppressRequestUntilForeground = false
    private var updateLoopTask: Task<Void, Never>?
    private var stateObserverTask: Task<Void, Never>?
    #endif

    /// Cleans up lingering Live Activities left behind by a terminated previous launch
    /// while preserving any still-running future countdown timers.
    static func clearOrphanedActivities() {
        #if canImport(ActivityKit) && os(iOS)
        let stale = Activity<QuackVoiceActivityAttributes>.activities
        guard !stale.isEmpty else { return }
        let now = Date()
        var endedCount = 0
        var downgradedCount = 0
        for activity in stale {
            let contentState = activity.content.state
            let disposition = VoiceActivityDispatchState.orphanDisposition(
                phase: QuackVoicePhase(rawValue: contentState.phase),
                activeTimerEndDate: contentState.activeTimerEndDate,
                now: now
            )
            nonisolated(unsafe) let target = activity
            switch disposition {
            case .keep:
                continue
            case .downgradeToIdleTimer:
                downgradedCount += 1
                var idleState = contentState
                idleState.phase = QuackVoicePhase.idle.rawValue
                Task {
                    await target.update(
                        ActivityContent(state: idleState, staleDate: idleState.activeTimerEndDate, relevanceScore: 40)
                    )
                }
            case .end:
                endedCount += 1
                Task {
                    await target.end(nil, dismissalPolicy: .immediate)
                }
            }
        }
        if endedCount > 0 || downgradedCount > 0 {
            Self.logger.info(
                "voice_activity_orphan_sweep ended=\(endedCount, privacy: .public) downgraded=\(downgradedCount, privacy: .public)"
            )
        }
        #endif
    }

    func sync(
        phase: QuackVoicePhase,
        caption: String,
        activeTimer: VoiceToolBadge?,
        urgent: Bool = false
    ) {
        #if canImport(ActivityKit) && os(iOS)
        guard ActivityAuthorizationInfo().areActivitiesEnabled else { return }

        let nowDate = Date()
        let snapshot = VoiceActivitySnapshot(
            phase: phase,
            caption: caption,
            activeTimerLabel: activeTimer?.displayLabel,
            activeTimerEndDate: activeTimer?.timerEndDate
        )
        guard snapshot.isLive(at: nowDate) else {
            end()
            return
        }

        lastDesiredSnapshot = snapshot

        if !Self.isLive(currentActivity) {
            if phase == .connecting && UIApplication.shared.applicationState == .active {
                suppressRequestUntilForeground = false
            }
            guard !suppressRequestUntilForeground else { return }
            detachDeadActivity()
            if !requestActivity(initial: snapshot, nowDate: nowDate) {
                suppressRequestUntilForeground = true
            }
            return
        }

        guard let activity = currentActivity else { return }
        let now = ProcessInfo.processInfo.systemUptime
        switch dispatch.enqueue(snapshot, now: now, urgent: urgent) {
        case .noop:
            break
        case .startLoop(let generation):
            startUpdateLoop(for: activity, generation: generation)
        case .preemptThrottleAndStartLoop(let generation):
            updateLoopTask?.cancel()
            startUpdateLoop(for: activity, generation: generation)
        }
        #endif
    }

    /// Re-establishes the Live Activity when returning to foreground if an active session's
    /// island was dismissed or failed to start while backgrounded.
    func ensureActiveOnForeground() {
        #if canImport(ActivityKit) && os(iOS)
        suppressRequestUntilForeground = false
        let nowDate = Date()
        guard ActivityAuthorizationInfo().areActivitiesEnabled,
              let snapshot = lastDesiredSnapshot,
              snapshot.isLive(at: nowDate),
              !Self.isLive(currentActivity) else {
            if let snapshot = lastDesiredSnapshot, !snapshot.isLive(at: nowDate) {
                lastDesiredSnapshot = nil
            }
            return
        }
        detachDeadActivity()
        _ = requestActivity(initial: snapshot, nowDate: nowDate)
        #endif
    }

    func end() {
        #if canImport(ActivityKit) && os(iOS)
        lastDesiredSnapshot = nil
        suppressRequestUntilForeground = false
        stateObserverTask?.cancel()
        stateObserverTask = nil
        updateLoopTask?.cancel()
        updateLoopTask = nil
        dispatch.reset()

        guard let existing = currentActivity else { return }
        currentActivity = nil
        nonisolated(unsafe) let activity = existing
        let finalState = QuackVoiceActivityAttributes.ContentState(phase: QuackVoicePhase.idle.rawValue)
        Task { @MainActor in
            await activity.end(
                ActivityContent(state: finalState, staleDate: nil, relevanceScore: 0),
                dismissalPolicy: .immediate
            )
        }
        #endif
    }

    #if canImport(ActivityKit) && os(iOS)
    private static func isLive(_ activity: Activity<QuackVoiceActivityAttributes>?) -> Bool {
        guard let activity else { return false }
        return activity.activityState == .active || activity.activityState == .stale
    }

    private static func makeContent(
        from snapshot: VoiceActivitySnapshot,
        relevanceScore: Double
    ) -> ActivityContent<QuackVoiceActivityAttributes.ContentState> {
        let state = QuackVoiceActivityAttributes.ContentState(
            phase: snapshot.phase.rawValue,
            caption: snapshot.caption,
            activeTimerLabel: snapshot.activeTimerLabel,
            activeTimerEndDate: snapshot.activeTimerEndDate
        )
        return ActivityContent(
            state: state,
            staleDate: Date().addingTimeInterval(180),
            relevanceScore: relevanceScore
        )
    }

    @discardableResult
    private func requestActivity(initial snapshot: VoiceActivitySnapshot, nowDate: Date) -> Bool {
        let stale = Activity<QuackVoiceActivityAttributes>.activities
        for old in stale {
            nonisolated(unsafe) let target = old
            Task {
                await target.end(nil, dismissalPolicy: .immediate)
            }
        }

        let content = Self.makeContent(from: snapshot, relevanceScore: snapshot.relevanceScore(at: nowDate))
        do {
            let created = try Activity.request(
                attributes: QuackVoiceActivityAttributes(sessionTitle: "Quack"),
                content: content,
                pushType: nil
            )
            currentActivity = created
            dispatch.didRequestInitial(snapshot, now: ProcessInfo.processInfo.systemUptime)
            observeState(of: created)
            return true
        } catch {
            Self.logger.warning("voice_activity_request_failed error_code=\((error as NSError).code, privacy: .public)")
            return false
        }
    }

    private func observeState(of activity: Activity<QuackVoiceActivityAttributes>) {
        stateObserverTask?.cancel()
        nonisolated(unsafe) let observed = activity
        stateObserverTask = Task { @MainActor [weak self] in
            for await activityState in observed.activityStateUpdates {
                guard !Task.isCancelled, let self, self.currentActivity === observed else { return }
                if activityState == .dismissed || activityState == .ended {
                    Self.logger.info("voice_activity_detached state=\(String(describing: activityState), privacy: .public)")
                    self.suppressRequestUntilForeground = true
                    self.detachDeadActivity()
                    return
                }
            }
        }
    }

    private func detachDeadActivity() {
        stateObserverTask?.cancel()
        stateObserverTask = nil
        updateLoopTask?.cancel()
        updateLoopTask = nil
        currentActivity = nil
        dispatch.reset()
    }

    private func startUpdateLoop(
        for activity: Activity<QuackVoiceActivityAttributes>,
        generation: UInt64
    ) {
        nonisolated(unsafe) let target = activity
        updateLoopTask = Task { @MainActor [weak self] in
            while !Task.isCancelled,
                  let self,
                  self.currentActivity === target,
                  self.dispatch.generation == generation {
                let step = self.dispatch.nextStep(
                    now: ProcessInfo.processInfo.systemUptime,
                    generation: generation
                )
                switch step {
                case .done:
                    if self.dispatch.generation == generation {
                        self.updateLoopTask = nil
                    }
                    return
                case .wait(let delay):
                    do {
                        try await Task.sleep(for: .seconds(delay), clock: .continuous)
                    } catch {
                        return
                    }
                case .send(let snapshot, let score):
                    let content = Self.makeContent(from: snapshot, relevanceScore: score)
                    await target.update(content)
                    guard !Task.isCancelled,
                          self.currentActivity === target,
                          self.dispatch.generation == generation else {
                        return
                    }
                    self.dispatch.didSend(
                        snapshot,
                        now: ProcessInfo.processInfo.systemUptime,
                        generation: generation
                    )
                }
            }
        }
    }
    #endif
}
