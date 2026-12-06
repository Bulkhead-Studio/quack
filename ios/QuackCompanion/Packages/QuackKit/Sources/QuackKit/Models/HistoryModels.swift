// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Foundation

// MARK: - Nest-Style Tap-to-Approve & QR Pairing DTOs

public struct PairRequestResponse: Codable, Hashable, Sendable {
    public let requestId: String
    public let verificationCode: String
    public let pollToken: String
    public let expiresAt: UInt64

    enum CodingKeys: String, CodingKey {
        case requestId = "request_id"
        case verificationCode = "verification_code"
        case pollToken = "poll_token"
        case expiresAt = "expires_at"
    }

    public init(requestId: String, verificationCode: String, pollToken: String, expiresAt: UInt64) {
        self.requestId = requestId
        self.verificationCode = verificationCode
        self.pollToken = pollToken
        self.expiresAt = expiresAt
    }

    /// Split a 6-digit code ("482 917" or "482917") into two 3-digit split-flap plates.
    public var splitFlapGroups: (String, String) {
        let digits = verificationCode.filter(\.isNumber)
        guard digits.count == 6 else {
            let parts = verificationCode.split(separator: " ")
            if parts.count == 2 {
                return (String(parts[0]), String(parts[1]))
            }
            return (verificationCode, "")
        }
        let mid = digits.index(digits.startIndex, offsetBy: 3)
        return (String(digits[..<mid]), String(digits[mid...]))
    }
}

public struct SuggestedLanguage: Codable, Hashable, Sendable {
    public let code: String
    public let label: String
}

public struct PairStatusResponse: Codable, Hashable, Sendable {
    public let status: String
    public let paired: Bool?
    public let token: String?
    public let expiresAt: UInt64?
    public let device: PairedDeviceSummary?
    public let suggestedLanguage: SuggestedLanguage?
    public let error: String?

    enum CodingKeys: String, CodingKey {
        case status, paired, token, device, error
        case expiresAt = "expires_at"
        case suggestedLanguage = "suggested_language"
    }

    public init(
        status: String,
        paired: Bool? = nil,
        token: String? = nil,
        expiresAt: UInt64? = nil,
        device: PairedDeviceSummary? = nil,
        suggestedLanguage: SuggestedLanguage? = nil,
        error: String? = nil
    ) {
        self.status = status
        self.paired = paired
        self.token = token
        self.expiresAt = expiresAt
        self.device = device
        self.suggestedLanguage = suggestedLanguage
        self.error = error
    }
}

public struct PairClaimResponse: Codable, Hashable, Sendable {
    public let paired: Bool?
    public let token: String?
    public let bearerToken: String?
    public let unitId: String?
    public let unitName: String?
    public let name: String?
    public let device: PairedDeviceSummary?
    public let suggestedLanguage: SuggestedLanguage?

    enum CodingKeys: String, CodingKey {
        case paired, token, name, device
        case bearerToken = "bearer_token"
        case unitId = "unit_id"
        case unitName = "unit_name"
        case suggestedLanguage = "suggested_language"
    }

    public var resolvedToken: String? {
        if let bearerToken, !bearerToken.isEmpty { return bearerToken }
        if let token, !token.isEmpty { return token }
        return nil
    }
}

// MARK: - Activity & Event History (`events.recent` -> EventBusSnapshot)

public enum QuackEventCategory: String, CaseIterable, Hashable, Sendable, Identifiable {
    case all
    case presence
    case weather
    case focus
    case screen
    case interaction

    public var id: String { rawValue }

    public var displayName: String {
        switch self {
        case .all: "All"
        case .presence: "Presence"
        case .weather: "Weather"
        case .focus: "Focus"
        case .screen: "Screen"
        case .interaction: "Touch"
        }
    }
}

public enum QuackEventPayload: Hashable, Sendable, Decodable {
    case presenceZoneChanged(from: String, to: String, source: String?, distanceM: Double?, localHour: Int?, localMinute: Int?, localDate: String?)
    case weatherUpdated(condition: String, temperatureC: Double, rainSoon: Bool, location: String)
    case focusModeChanged(from: String, to: String)
    case userInteracted(surface: String)
    case screenChanged(surface: String, summary: String)
    case custom(topic: String)
    case unknown(type: String)

    enum CodingKeys: String, CodingKey {
        case type, from, to, source, condition, location, surface, summary, topic
        case distanceM = "distance_m"
        case localHour = "local_hour"
        case localMinute = "local_minute"
        case localDate = "local_date"
        case temperatureC = "temperature_c"
        case rainSoon = "rain_soon"
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        let type = try c.decodeIfPresent(String.self, forKey: .type) ?? "unknown"
        switch type {
        case "presence_zone_changed":
            self = .presenceZoneChanged(
                from: try c.decodeIfPresent(String.self, forKey: .from) ?? "away",
                to: try c.decodeIfPresent(String.self, forKey: .to) ?? "near",
                source: try c.decodeIfPresent(String.self, forKey: .source),
                distanceM: try c.decodeIfPresent(Double.self, forKey: .distanceM),
                localHour: try c.decodeIfPresent(Int.self, forKey: .localHour),
                localMinute: try c.decodeIfPresent(Int.self, forKey: .localMinute),
                localDate: try c.decodeIfPresent(String.self, forKey: .localDate)
            )
        case "weather_updated":
            self = .weatherUpdated(
                condition: try c.decodeIfPresent(String.self, forKey: .condition) ?? "Clear",
                temperatureC: try c.decodeIfPresent(Double.self, forKey: .temperatureC) ?? 0,
                rainSoon: try c.decodeIfPresent(Bool.self, forKey: .rainSoon) ?? false,
                location: try c.decodeIfPresent(String.self, forKey: .location) ?? "Home"
            )
        case "focus_mode_changed":
            self = .focusModeChanged(
                from: try c.decodeIfPresent(String.self, forKey: .from) ?? "off",
                to: try c.decodeIfPresent(String.self, forKey: .to) ?? "off"
            )
        case "user_interacted":
            self = .userInteracted(
                surface: try c.decodeIfPresent(String.self, forKey: .surface) ?? "home"
            )
        case "screen_changed":
            self = .screenChanged(
                surface: try c.decodeIfPresent(String.self, forKey: .surface) ?? "clock",
                summary: try c.decodeIfPresent(String.self, forKey: .summary) ?? ""
            )
        case "custom":
            self = .custom(
                topic: try c.decodeIfPresent(String.self, forKey: .topic) ?? "event"
            )
        default:
            self = .unknown(type: type)
        }
    }

    public var category: QuackEventCategory {
        switch self {
        case .presenceZoneChanged: .presence
        case .weatherUpdated: .weather
        case .focusModeChanged: .focus
        case .screenChanged: .screen
        case .userInteracted, .custom, .unknown: .interaction
        }
    }

    public var title: String {
        switch self {
        case .presenceZoneChanged(_, let to, _, _, _, _, _):
            "Presence · \(to.capitalized)"
        case .weatherUpdated(let condition, _, _, let location):
            "\(location) · \(condition)"
        case .focusModeChanged(_, let to):
            "Focus → \(QuackFocusMode.parse(to).displayName)"
        case .userInteracted(let surface):
            "Touch · \(surface.capitalized)"
        case .screenChanged(let surface, let summary):
            summary.isEmpty ? "Screen · \(surface.capitalized)" : summary
        case .custom(let topic):
            topic.replacingOccurrences(of: "_", with: " ").capitalized
        case .unknown(let type):
            type.replacingOccurrences(of: "_", with: " ").capitalized
        }
    }

    public var badge: String {
        switch self {
        case .presenceZoneChanged(let from, let to, _, _, _, _, _):
            "\(from) → \(to)"
        case .weatherUpdated(_, let tempC, let rainSoon, _):
            rainSoon ? "\(Int(tempC.rounded()))° · Rain" : "\(Int(tempC.rounded()))°C"
        case .focusModeChanged(_, let to):
            QuackFocusMode.parse(to).displayName
        case .userInteracted:
            "Touch"
        case .screenChanged(let surface, _):
            surface.capitalized
        case .custom:
            "Event"
        case .unknown:
            "Info"
        }
    }
}

public struct EventEnvelope: Identifiable, Hashable, Sendable, Decodable {
    public let seq: UInt64
    public let timestampMs: UInt64
    public let event: QuackEventPayload

    public var id: UInt64 { seq }

    enum CodingKeys: String, CodingKey {
        case seq, event
        case timestampMs = "timestamp_ms"
    }

    public init(seq: UInt64, timestampMs: UInt64, event: QuackEventPayload) {
        self.seq = seq
        self.timestampMs = timestampMs
        self.event = event
    }

    public var timestamp: Date {
        Date(timeIntervalSince1970: Double(timestampMs) / 1000.0)
    }
}

public struct AmbientMomentSnapshot: Codable, Hashable, Sendable {
    public let id: String
    public let app: String
    public let silent: Bool
    public let reason: String
    public let engaged: Bool

    public init(id: String, app: String, silent: Bool = true, reason: String = "", engaged: Bool = false) {
        self.id = id
        self.app = app
        self.silent = silent
        self.reason = reason
        self.engaged = engaged
    }
}

public struct EventBusSnapshot: Hashable, Sendable, Decodable {
    public let totalPublished: UInt64
    public let recentEvents: [EventEnvelope]
    public let activeMoment: AmbientMomentSnapshot?
    public let lastMorningWeatherDate: String?

    enum CodingKeys: String, CodingKey {
        case totalPublished = "total_published"
        case recentEvents = "recent_events"
        case activeMoment = "active_moment"
        case lastMorningWeatherDate = "last_morning_weather_date"
    }

    public init(
        totalPublished: UInt64 = 0,
        recentEvents: [EventEnvelope] = [],
        activeMoment: AmbientMomentSnapshot? = nil,
        lastMorningWeatherDate: String? = nil
    ) {
        self.totalPublished = totalPublished
        self.recentEvents = recentEvents
        self.activeMoment = activeMoment
        self.lastMorningWeatherDate = lastMorningWeatherDate
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        totalPublished = try c.decodeIfPresent(UInt64.self, forKey: .totalPublished) ?? 0
        recentEvents = try c.decodeIfPresent([EventEnvelope].self, forKey: .recentEvents) ?? []
        activeMoment = try c.decodeIfPresent(AmbientMomentSnapshot.self, forKey: .activeMoment)
        lastMorningWeatherDate = try c.decodeIfPresent(String.self, forKey: .lastMorningWeatherDate)
    }
}
