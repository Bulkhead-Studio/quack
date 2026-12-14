// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Foundation

/// Normalized diagnostic severity matching `GET /api/logs`.
public enum DeviceLogSeverity: String, CaseIterable, Codable, Hashable, Identifiable, Sendable {
    case error
    case warn
    case info
    case debug

    public var id: String { rawValue }

    public var displayName: String {
        switch self {
        case .error: "Error"
        case .warn: "Warning"
        case .info: "Info"
        case .debug: "Debug"
        }
    }

    public var shortLabel: String {
        switch self {
        case .error: "ERR"
        case .warn: "WARN"
        case .info: "INFO"
        case .debug: "DBG"
        }
    }

    public var systemImage: String {
        switch self {
        case .error: "exclamationmark.octagon.fill"
        case .warn: "exclamationmark.triangle.fill"
        case .info: "info.circle.fill"
        case .debug: "ant.fill"
        }
    }

    public static func parse(_ raw: String?) -> DeviceLogSeverity {
        switch raw?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() {
        case "error", "err", "critical", "fatal": return .error
        case "warn", "warning": return .warn
        case "debug", "trace": return .debug
        default: return .info
        }
    }
}

/// Severity filter preset for `GET /api/logs?severity=...`.
public enum DeviceLogSeverityFilter: String, CaseIterable, Hashable, Identifiable, Sendable {
    case all
    case error
    case warnPlus = "warn_plus"
    case warn
    case info
    case debug

    public var id: String { rawValue }

    public var displayName: String {
        switch self {
        case .all: "All Severities"
        case .error: "Errors Only"
        case .warnPlus: "Warnings & Errors"
        case .warn: "Warnings Only"
        case .info: "Info"
        case .debug: "Debug"
        }
    }

    public var chipLabel: String {
        switch self {
        case .all: "Severity"
        case .error: "Errors"
        case .warnPlus: "Warn+"
        case .warn: "Warnings"
        case .info: "Info"
        case .debug: "Debug"
        }
    }

    public func matches(_ severity: DeviceLogSeverity) -> Bool {
        switch self {
        case .all: true
        case .error: severity == .error
        case .warnPlus: severity == .error || severity == .warn
        case .warn: severity == .warn
        case .info: severity == .info
        case .debug: severity == .debug
        }
    }
}

/// Stream type for unified device diagnostics (`log`, `trace`, `wake`).
public enum DeviceLogEntryType: String, CaseIterable, Codable, Hashable, Identifiable, Sendable {
    case log
    case trace
    case wake

    public var id: String { rawValue }

    public var displayName: String {
        switch self {
        case .log: "Logs"
        case .trace: "Traces"
        case .wake: "Wake"
        }
    }

    public var singularLabel: String {
        switch self {
        case .log: "Log"
        case .trace: "Trace"
        case .wake: "Wake"
        }
    }

    public var systemImage: String {
        switch self {
        case .log: "doc.text"
        case .trace: "waveform.path.ecg"
        case .wake: "ear.badge.waveform"
        }
    }
}

/// Type filter preset for `GET /api/logs?type=...`.
public enum DeviceLogTypeFilter: String, CaseIterable, Hashable, Identifiable, Sendable {
    case all
    case log
    case trace
    case wake

    public var id: String { rawValue }

    public var displayName: String {
        switch self {
        case .all: "All Types"
        case .log: "Daemon Logs"
        case .trace: "Voice Traces"
        case .wake: "Wake Events"
        }
    }

    public var chipLabel: String {
        switch self {
        case .all: "Type"
        case .log: "Logs"
        case .trace: "Traces"
        case .wake: "Wake"
        }
    }

    public var systemImage: String {
        switch self {
        case .all: "line.3.horizontal.decrease.circle"
        case .log: "doc.text"
        case .trace: "waveform.path.ecg"
        case .wake: "ear.badge.waveform"
        }
    }

    public func matches(_ entryType: DeviceLogEntryType) -> Bool {
        switch self {
        case .all: true
        case .log: entryType == .log
        case .trace: entryType == .trace
        case .wake: entryType == .wake
        }
    }
}

/// Timeframe selector for `GET /api/logs?timeframe=...`.
public enum DeviceLogTimeframe: String, CaseIterable, Hashable, Identifiable, Sendable {
    case min15 = "15m"
    case hour1 = "1h"
    case hour6 = "6h"
    case hour24 = "24h"
    case days7 = "7d"
    case all

    public var id: String { rawValue }

    public var displayName: String {
        switch self {
        case .min15: "Last 15 min"
        case .hour1: "Last Hour"
        case .hour6: "Last 6 Hours"
        case .hour24: "Last 24 Hours"
        case .days7: "Last 7 Days"
        case .all: "All Time"
        }
    }

    public var chipLabel: String {
        switch self {
        case .min15: "15m"
        case .hour1: "1h"
        case .hour6: "6h"
        case .hour24: "24h"
        case .days7: "7d"
        case .all: "All"
        }
    }

    public var intervalSeconds: TimeInterval? {
        switch self {
        case .min15: 15 * 60
        case .hour1: 60 * 60
        case .hour6: 6 * 60 * 60
        case .hour24: 24 * 60 * 60
        case .days7: 7 * 24 * 60 * 60
        case .all: nil
        }
    }
}

/// Facet counts returned alongside `GET /api/logs` items for the selected timeframe.
public struct DeviceLogsCounts: Codable, Hashable, Sendable {
    public let bySeverity: [String: Int]
    public let byType: [String: Int]

    enum CodingKeys: String, CodingKey {
        case bySeverity = "by_severity"
        case byType = "by_type"
    }

    public init(bySeverity: [String: Int] = [:], byType: [String: Int] = [:]) {
        self.bySeverity = bySeverity
        self.byType = byType
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        bySeverity = try c.decodeIfPresent([String: Int].self, forKey: .bySeverity) ?? [:]
        byType = try c.decodeIfPresent([String: Int].self, forKey: .byType) ?? [:]
    }

    public func count(for severity: DeviceLogSeverity) -> Int {
        bySeverity[severity.rawValue] ?? 0
    }

    public func count(for entryType: DeviceLogEntryType) -> Int {
        byType[entryType.rawValue] ?? 0
    }

    public var totalInTimeframe: Int {
        byType.values.reduce(0, +)
    }
}

/// Single timing milestone extracted from a voice `TurnTrace` detail payload.
public struct DeviceLogTimingMilestone: Hashable, Identifiable, Sendable {
    public let id: String
    public let label: String
    public let ms: Int

    public init(id: String, label: String, ms: Int) {
        self.id = id
        self.label = label
        self.ms = ms
    }

    public var formattedDuration: String {
        if ms >= 1000 {
            return String(format: "%.2fs", Double(ms) / 1000.0)
        }
        return "\(ms)ms"
    }
}

/// Formatted key-value detail row rendered in the native iOS log detail inspector.
public struct DeviceLogDetailRow: Hashable, Identifiable, Sendable {
    public let id: String
    public let key: String
    public let value: String
    public let isMultiline: Bool

    public init(key: String, value: String, isMultiline: Bool) {
        self.id = key
        self.key = key
        self.value = value
        self.isMultiline = isMultiline
    }
}

/// Single unified row in `GET /api/logs` covering daemon logs, voice traces, and wake telemetry.
public struct UnifiedDeviceLogItem: Codable, Hashable, Identifiable, Sendable {
    public let id: String
    public let timestamp: String
    public let severity: DeviceLogSeverity
    public let type: DeviceLogEntryType
    public let category: String
    public let event: String?
    public let title: String
    public let summary: String
    public let target: String
    public let message: String
    public let details: [String: JSONValue]

    public init(
        id: String,
        timestamp: String,
        severity: DeviceLogSeverity,
        type: DeviceLogEntryType,
        category: String = "system",
        event: String? = nil,
        title: String,
        summary: String,
        target: String = "",
        message: String,
        details: [String: JSONValue] = [:]
    ) {
        self.id = id
        self.timestamp = timestamp
        self.severity = severity
        self.type = type
        self.category = category
        self.event = event
        self.title = title
        self.summary = summary
        self.target = target
        self.message = message
        self.details = details
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(String.self, forKey: .id)
        timestamp = try c.decodeIfPresent(String.self, forKey: .timestamp) ?? ""
        let rawSev = try c.decodeIfPresent(String.self, forKey: .severity)
        severity = DeviceLogSeverity.parse(rawSev)
        type = try c.decodeIfPresent(DeviceLogEntryType.self, forKey: .type) ?? .log
        category = try c.decodeIfPresent(String.self, forKey: .category) ?? "system"
        event = try c.decodeIfPresent(String.self, forKey: .event)
        title = try c.decodeIfPresent(String.self, forKey: .title) ?? "Device Event"
        summary = try c.decodeIfPresent(String.self, forKey: .summary) ?? ""
        target = try c.decodeIfPresent(String.self, forKey: .target) ?? ""
        message = try c.decodeIfPresent(String.self, forKey: .message) ?? ""
        details = try c.decodeIfPresent([String: JSONValue].self, forKey: .details) ?? [:]
    }

    public var date: Date? {
        DeviceLogDateFormatting.parseISO8601(timestamp)
    }

    public var compactTimeLabel: String {
        guard let date else { return timestamp }
        return DeviceLogDateFormatting.compactLabel(for: date)
    }

    public var fullTimestampLabel: String {
        guard let date else { return timestamp }
        return DeviceLogDateFormatting.fullLabel(for: date)
    }

    /// Extracts ordered latency milestones for `trace` items so the detail screen can draw a
    /// clean visual waterfall.
    public var traceTimings: [DeviceLogTimingMilestone] {
        guard type == .trace else { return [] }
        let orderedKeys: [(key: String, label: String)] = [
            ("wake_ms", "Wake"),
            ("ws_ready_ms", "WS Ready"),
            ("local_vad_eos_ms", "Local VAD EOS"),
            ("server_vad_eos_ms", "Server VAD EOS"),
            ("end_of_speech_ms", "End of Speech"),
            ("tool_call_ms", "Tool Start"),
            ("tool_done_ms", "Tool Done"),
            ("first_frame_ms", "First Frame"),
            ("first_audio_ms", "First Audio (TTFA)"),
            ("barge_in_ms", "Barge-in"),
            ("total_ms", "Total Turn")
        ]
        return orderedKeys.compactMap { spec in
            guard let val = details[spec.key], let ms = Self.intValue(val), ms > 0 else {
                return nil
            }
            return DeviceLogTimingMilestone(id: spec.key, label: spec.label, ms: ms)
        }
    }

    /// Sorted structured detail rows formatted for native iOS detail inspection.
    public var sortedDetailRows: [DeviceLogDetailRow] {
        details.keys.sorted().map { key in
            let val = details[key] ?? .null
            let (formatted, multiline) = Self.formatJSONValue(val)
            return DeviceLogDetailRow(key: key, value: formatted, isMultiline: multiline)
        }
    }

    /// Pretty-printed JSON representation for Copy / Share actions.
    public var prettyJSON: String {
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
        guard let data = try? encoder.encode(self),
              let text = String(data: data, encoding: .utf8)
        else {
            return "\(timestamp) [\(severity.rawValue.uppercased())] \(title): \(message)"
        }
        return text
    }

    private static func intValue(_ val: JSONValue) -> Int? {
        switch val {
        case .int(let i): return i
        case .double(let d): return Int(d.rounded())
        default: return nil
        }
    }

    private static func formatJSONValue(_ value: JSONValue) -> (String, Bool) {
        switch value {
        case .string(let s):
            return (s, s.contains("\n") || s.count > 44)
        case .int(let i):
            return ("\(i)", false)
        case .double(let d):
            if d.rounded() == d && abs(d) < 1e9 {
                return ("\(Int(d))", false)
            }
            return (String(format: "%.3g", d), false)
        case .bool(let b):
            return (b ? "true" : "false", false)
        case .null:
            return ("null", false)
        case .array, .object:
            let encoder = JSONEncoder()
            encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
            if let data = try? encoder.encode(value),
               let text = String(data: data, encoding: .utf8) {
                return (text, true)
            }
            return ("…", false)
        }
    }
}

/// Complete response from `GET /api/logs`.
public struct DeviceLogsResponse: Codable, Hashable, Sendable {
    public let generatedAt: String
    public let unitName: String
    public let gitSha: String
    public let timeframe: String
    public let totalMatched: Int
    public let truncated: Bool
    public let counts: DeviceLogsCounts
    public let items: [UnifiedDeviceLogItem]

    enum CodingKeys: String, CodingKey {
        case generatedAt = "generated_at"
        case unitName = "unit_name"
        case gitSha = "git_sha"
        case timeframe
        case totalMatched = "total_matched"
        case truncated
        case counts
        case items
    }

    public init(
        generatedAt: String = "",
        unitName: String = "",
        gitSha: String = "",
        timeframe: String = "24h",
        totalMatched: Int = 0,
        truncated: Bool = false,
        counts: DeviceLogsCounts = DeviceLogsCounts(),
        items: [UnifiedDeviceLogItem] = []
    ) {
        self.generatedAt = generatedAt
        self.unitName = unitName
        self.gitSha = gitSha
        self.timeframe = timeframe
        self.totalMatched = totalMatched
        self.truncated = truncated
        self.counts = counts
        self.items = items
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        generatedAt = try c.decodeIfPresent(String.self, forKey: .generatedAt) ?? ""
        unitName = try c.decodeIfPresent(String.self, forKey: .unitName) ?? ""
        gitSha = try c.decodeIfPresent(String.self, forKey: .gitSha) ?? ""
        timeframe = try c.decodeIfPresent(String.self, forKey: .timeframe) ?? "24h"
        totalMatched = try c.decodeIfPresent(Int.self, forKey: .totalMatched) ?? 0
        truncated = try c.decodeIfPresent(Bool.self, forKey: .truncated) ?? false
        counts = try c.decodeIfPresent(DeviceLogsCounts.self, forKey: .counts) ?? DeviceLogsCounts()
        items = try c.decodeIfPresent([UnifiedDeviceLogItem].self, forKey: .items) ?? []
    }
}

private enum DeviceLogDateFormatting {
    static func parseISO8601(_ raw: String) -> Date? {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return nil }
        let withFrac = ISO8601DateFormatter()
        withFrac.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
        if let d = withFrac.date(from: trimmed) {
            return d
        }
        let plain = ISO8601DateFormatter()
        plain.formatOptions = [.withInternetDateTime]
        return plain.date(from: trimmed)
    }

    static func compactLabel(for date: Date) -> String {
        let cal = Calendar.current
        let fmt = DateFormatter()
        fmt.locale = Locale(identifier: "en_US_POSIX")
        if cal.isDateInToday(date) {
            fmt.dateFormat = "HH:mm:ss"
        } else {
            fmt.dateFormat = "MMM d, HH:mm"
        }
        return fmt.string(from: date)
    }

    static func fullLabel(for date: Date) -> String {
        let fmt = DateFormatter()
        fmt.locale = Locale(identifier: "en_US_POSIX")
        fmt.dateFormat = "yyyy-MM-dd HH:mm:ss.SSS ZZZZZ"
        return fmt.string(from: date)
    }
}
