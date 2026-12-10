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
        routeLabel: String,
        delegatedDisplayName: String?,
        activeTimer: VoiceToolBadge?
    ) {
        #if canImport(ActivityKit) && os(iOS)
        guard ActivityAuthorizationInfo().areActivitiesEnabled else { return }

        let shouldBeLive = phase.isActive || activeTimer?.timerEndDate != nil
        guard shouldBeLive else {
            end()
            return
        }

        let cleanSubtitle: String = {
            let trimmed = caption.trimmingCharacters(in: .whitespacesAndNewlines)
            if !trimmed.isEmpty {
                return String(trimmed.prefix(96))
            }
            if let delegated = delegatedDisplayName {
                return "Sounds → \(delegated)"
            }
            switch phase {
            case .connecting: return "Connecting to Gemini Live…"
            case .listening: return "Listening"
            case .thinking: return "Thinking"
            case .speaking: return "Speaking"
            case .yielded: return "Handled nearby"
            default: return routeLabel
            }
        }()

        let state = QuackVoiceActivityAttributes.ContentState(
            phase: phase.rawValue,
            subtitle: cleanSubtitle,
            routeLabel: routeLabel,
            delegatedDisplayName: delegatedDisplayName,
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
        let finalState = QuackVoiceActivityAttributes.ContentState(
            phase: QuackVoicePhase.idle.rawValue,
            subtitle: "Done",
            routeLabel: ""
        )
        Task { @MainActor in
            await activity.end(
                ActivityContent(state: finalState, staleDate: nil),
                dismissalPolicy: .immediate
            )
        }
        #endif
    }
}
