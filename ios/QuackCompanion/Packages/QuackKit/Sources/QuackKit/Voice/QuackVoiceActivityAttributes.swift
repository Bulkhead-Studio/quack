// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

#if canImport(ActivityKit) && os(iOS)
import ActivityKit
import Foundation

/// Shared Dynamic Island & Lock Screen Live Activity payload updated directly over ActivityKit XPC
/// (requires zero App Group container and drops to 0% idle when the voice session ends).
public struct QuackVoiceActivityAttributes: ActivityAttributes, Sendable {
    public struct ContentState: Codable, Hashable, Sendable {
        public var phase: String
        public var subtitle: String
        public var routeLabel: String
        public var delegatedDisplayName: String?
        public var activeTimerLabel: String?
        public var activeTimerEndDate: Date?

        public init(
            phase: String,
            subtitle: String,
            routeLabel: String,
            delegatedDisplayName: String? = nil,
            activeTimerLabel: String? = nil,
            activeTimerEndDate: Date? = nil
        ) {
            self.phase = phase
            self.subtitle = subtitle
            self.routeLabel = routeLabel
            self.delegatedDisplayName = delegatedDisplayName
            self.activeTimerLabel = activeTimerLabel
            self.activeTimerEndDate = activeTimerEndDate
        }
    }

    public var sessionTitle: String

    public init(sessionTitle: String = "Quack") {
        self.sessionTitle = sessionTitle
    }
}
#endif
