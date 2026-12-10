// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

#if canImport(ActivityKit) && os(iOS)
@preconcurrency import ActivityKit
#endif
import Foundation
import QuackKit

/// Coordinates Dynamic Island & Lock Screen Live Activity updates directly over ActivityKit XPC.
/// Ends cleanly whenever the voice session returns to `.idle` (0% idle resource cost).
@MainActor
final class QuackVoiceActivityManager {
    #if canImport(ActivityKit) && os(iOS)
    private var currentActivity: Activity<QuackVoiceActivityAttributes>?
    #endif

    func sync(
        phase: QuackVoicePhase,
        caption: String,
        activeTimer: VoiceToolBadge?
    ) {
        #if canImport(ActivityKit) && os(iOS)
        guard ActivityAuthorizationInfo().areActivitiesEnabled else { return }

        let shouldBeLive = phase.isActive || activeTimer?.timerEndDate != nil
        guard shouldBeLive else {
            end()
            return
        }

        let transcript = caption.trimmingCharacters(in: .whitespacesAndNewlines)
        let state = QuackVoiceActivityAttributes.ContentState(
            phase: phase.rawValue,
            caption: transcript.isEmpty ? nil : String(transcript.prefix(96)),
            activeTimerLabel: activeTimer?.displayLabel,
            activeTimerEndDate: activeTimer?.timerEndDate
        )
        let content = ActivityContent(state: state, staleDate: Date().addingTimeInterval(180))

        if currentActivity != nil {
            Task { @MainActor [weak self] in
                await self?.currentActivity?.update(content)
            }
        } else {
            do {
                currentActivity = try Activity.request(
                    attributes: QuackVoiceActivityAttributes(sessionTitle: "Quack"),
                    content: content,
                    pushType: nil
                )
            } catch {
                // Live Activity is strictly additive; fail open cleanly.
            }
        }
        #endif
    }

    func end() {
        #if canImport(ActivityKit) && os(iOS)
        guard let existing = currentActivity else { return }
        currentActivity = nil
        nonisolated(unsafe) let activity = existing
        let finalState = QuackVoiceActivityAttributes.ContentState(phase: QuackVoicePhase.idle.rawValue)
        Task { @MainActor in
            await activity.end(
                ActivityContent(state: finalState, staleDate: nil),
                dismissalPolicy: .immediate
            )
        }
        #endif
    }
}
