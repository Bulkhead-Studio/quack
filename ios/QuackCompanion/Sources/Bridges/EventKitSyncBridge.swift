// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan
// SPDX-FileCopyrightText: 2026 Andrea Mattera

import BackgroundTasks
import EventKit
import Foundation
import os
import QuackKit
import UIKit

public enum CalendarSyncError: Error, LocalizedError, Sendable {
    case calendarAccessDenied
    case noCalendarsSelected
    case unauthorized
    case invalidEndpoint
    case invalidResponse
    case serverError(statusCode: Int, message: String)

    public var errorDescription: String? {
        switch self {
        case .calendarAccessDenied:
            return "Full calendar access is required to sync family calendars and birthdays."
        case .noCalendarsSelected:
            return "Choose at least one iPhone calendar before syncing."
        case .unauthorized:
            return "This phone is no longer paired with the display. Pair again to sync calendars."
        case .invalidEndpoint:
            return "Unable to reach the Quack display URL."
        case .invalidResponse:
            return "Unexpected response from Quack display."
        case .serverError(let code, let message):
            return message.isEmpty ? "Calendar sync failed (HTTP \(code))." : "Calendar sync failed (HTTP \(code)): \(message)"
        }
    }
}

private struct UncheckedSendableCalendarBGTask: @unchecked Sendable {
    let task: BGProcessingTask
}

private struct EventSyncPayload: Encodable, Sendable {
    let sourceLabel: String
    let events: [EventSyncItem]

    enum CodingKeys: String, CodingKey {
        case sourceLabel = "source_label"
        case events
    }
}

private struct EventSyncItem: Encodable, Sendable {
    let externalId: String
    let title: String
    let kind: String
    let month: Int
    let day: Int
    let year: Int?
    let recurringYearly: Bool
    let person: String?
    let shareWithLinked: Bool

    enum CodingKeys: String, CodingKey {
        case externalId = "external_id"
        case title
        case kind
        case month
        case day
        case year
        case recurringYearly = "recurring_yearly"
        case person
        case shareWithLinked = "share_with_linked"
    }
}

private struct EventSyncServerResponse: Decodable, Sendable {
    let syncedCount: Int
    let replacedCount: Int?

    enum CodingKeys: String, CodingKey {
        case syncedCount = "synced_count"
        case replacedCount = "replaced_count"
    }
}

private struct EventDedupKey: Hashable, Sendable {
    let title: String
    let month: Int
    let day: Int
    let kind: String
}

public actor EventKitSyncBridge {
    public static let shared = EventKitSyncBridge()

    private static let logger = Logger(subsystem: "org.projectquack.companion", category: "EventKitSync")

    public nonisolated static var backgroundTaskIdentifier: String {
        "\(Bundle.main.bundleIdentifier ?? "org.projectquack.companion").calendar-sync"
    }

    private static let maxSyncedEvents = 400
    private static let maxTitleLength = 96
    private static let deviceNamespaceDefaultsKey = "org.projectquack.companion.calendarSourceTag"

    private let eventStore = EKEventStore()
    private let session: URLSession

    public init() {
        let config = URLSessionConfiguration.default
        config.timeoutIntervalForRequest = 20
        config.timeoutIntervalForResource = 30
        config.waitsForConnectivity = false
        self.session = URLSession(configuration: config)
    }

    /// Stable, device-scoped source label so two paired phones in the same household
    /// never overwrite each other's synced calendar events on the display.
    public nonisolated static func deviceScopedSourceLabel(pairedDeviceId: String?) -> String {
        if let pairedDeviceId {
            let clean = pairedDeviceId.trimmingCharacters(in: .whitespacesAndNewlines)
            if !clean.isEmpty {
                let suffix = String(clean.prefix(12))
                return "iPhone (\(suffix))"
            }
        }
        let defaults = UserDefaults.standard
        if let existing = defaults.string(forKey: deviceNamespaceDefaultsKey), !existing.isEmpty {
            return "iPhone (\(existing))"
        }
        let generated = String(UUID().uuidString.replacingOccurrences(of: "-", with: "").lowercased().prefix(8))
        defaults.set(generated, forKey: deviceNamespaceDefaultsKey)
        return "iPhone (\(generated))"
    }

    // MARK: - Background Sync Registration & Scheduling

    public nonisolated static func hasFullAccess() -> Bool {
        EKEventStore.authorizationStatus(for: .event) == .fullAccess
    }

    @discardableResult
    public nonisolated static func registerBackgroundSync() -> Bool {
        let registered = BGTaskScheduler.shared.register(
            forTaskWithIdentifier: backgroundTaskIdentifier,
            using: nil
        ) { task in
            guard let processingTask = task as? BGProcessingTask else {
                task.setTaskCompleted(success: false)
                return
            }
            handleBackgroundSyncTask(processingTask)
        }
        if !registered {
            logger.error("Failed to register BGProcessingTask '\(backgroundTaskIdentifier, privacy: .public)'")
        }
        return registered
    }

    @discardableResult
    public nonisolated static func scheduleBackgroundSync() -> Bool {
        let request = BGProcessingTaskRequest(identifier: backgroundTaskIdentifier)
        request.requiresNetworkConnectivity = true
        request.requiresExternalPower = false
        request.earliestBeginDate = Date(timeIntervalSinceNow: 6 * 60 * 60)
        do {
            try BGTaskScheduler.shared.submit(request)
            return true
        } catch {
            logger.error("Failed to schedule calendar background sync '\(backgroundTaskIdentifier, privacy: .public)': \(error.localizedDescription, privacy: .public)")
            return false
        }
    }

    private nonisolated static func handleBackgroundSyncTask(_ task: BGProcessingTask) {
        _ = scheduleBackgroundSync()
        let wrappedTask = UncheckedSendableCalendarBGTask(task: task)

        let syncTask = Task {
            guard hasFullAccess() else {
                wrappedTask.task.setTaskCompleted(success: true)
                return
            }

            let jobs: [(unit: SavedUnit, baseURL: URL, token: String, sourceLabel: String)] = await MainActor.run {
                let store = UnitStore()
                return store.savedUnits.compactMap { unit in
                    guard unit.calendarSyncEnabled,
                          !unit.syncedCalendarIds.isEmpty,
                          let token = store.token(for: unit.id),
                          let url = unit.remoteURL ?? unit.lastKnownEndpointURL else {
                        return nil
                    }
                    let label: String
                    if let persistedLabel = unit.calendarSourceLabel, !persistedLabel.isEmpty {
                        label = persistedLabel
                    } else {
                        // Migrate pre-label records once so future foreground & background syncs
                        // always share the exact same persisted per-unit namespace.
                        label = deviceScopedSourceLabel(pairedDeviceId: nil)
                        store.updateCalendarSync(
                            unitId: unit.id,
                            enabled: unit.calendarSyncEnabled,
                            calendarIds: unit.syncedCalendarIds,
                            shareWithLinked: unit.shareCalendarWithLinked,
                            sourceLabel: label
                        )
                    }
                    return (unit, url, token, label)
                }
            }

            guard !jobs.isEmpty else {
                wrappedTask.task.setTaskCompleted(success: true)
                return
            }

            var allSucceeded = true
            for job in jobs {
                if Task.isCancelled {
                    allSucceeded = false
                    break
                }
                do {
                    _ = try await EventKitSyncBridge.shared.syncEvents(
                        to: job.baseURL,
                        bearerToken: job.token,
                        calendarIds: job.unit.syncedCalendarIds,
                        shareWithLinked: job.unit.shareCalendarWithLinked,
                        sourceLabel: job.sourceLabel
                    )
                } catch {
                    allSucceeded = false
                }
            }

            wrappedTask.task.setTaskCompleted(success: allSucceeded && !Task.isCancelled)
        }

        task.expirationHandler = {
            syncTask.cancel()
        }
    }

    // MARK: - EventKit Discovery & Sync

    public func requestAccess() async throws -> Bool {
        if EKEventStore.authorizationStatus(for: .event) == .fullAccess {
            return true
        }
        return try await eventStore.requestFullAccessToEvents()
    }

    public func availableCalendars() async throws -> [CalendarSourceInfo] {
        guard try await requestAccess() else {
            throw CalendarSyncError.calendarAccessDenied
        }

        let calendars = eventStore.calendars(for: .event)
        return calendars
            .map { cal in
                let rawTitle = cal.title.trimmingCharacters(in: .whitespacesAndNewlines)
                let rawSource = cal.source?.title.trimmingCharacters(in: .whitespacesAndNewlines)
                return CalendarSourceInfo(
                    id: cal.calendarIdentifier,
                    title: rawTitle.isEmpty ? "Calendar" : rawTitle,
                    sourceTitle: (rawSource?.isEmpty == false ? rawSource! : "Local"),
                    isBirthdays: Self.isBirthdayCalendar(cal)
                )
            }
            .sorted { lhs, rhs in
                if lhs.isBirthdays != rhs.isBirthdays {
                    return lhs.isBirthdays && !rhs.isBirthdays
                }
                let sourceOrder = lhs.sourceTitle.localizedCaseInsensitiveCompare(rhs.sourceTitle)
                if sourceOrder != .orderedSame {
                    return sourceOrder == .orderedAscending
                }
                return lhs.title.localizedCaseInsensitiveCompare(rhs.title) == .orderedAscending
            }
    }

    public func syncEvents(
        to endpointBase: URL,
        bearerToken: String,
        calendarIds: [String],
        shareWithLinked: Bool = false,
        sourceLabel: String
    ) async throws -> CalendarSyncSummary {
        let explicitIds = Set(calendarIds.map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }.filter { !$0.isEmpty })
        guard !explicitIds.isEmpty else {
            throw CalendarSyncError.noCalendarsSelected
        }

        guard try await requestAccess() else {
            throw CalendarSyncError.calendarAccessDenied
        }

        let allCalendars = eventStore.calendars(for: .event)
        let selectedCalendars = allCalendars.filter { explicitIds.contains($0.calendarIdentifier) }
        guard !selectedCalendars.isEmpty else {
            throw CalendarSyncError.noCalendarsSelected
        }

        let now = Date()
        let cal = Calendar.current
        let startDate = cal.date(byAdding: .day, value: -1, to: now) ?? now.addingTimeInterval(-86_400)
        let endDate = cal.date(byAdding: .day, value: 366, to: now) ?? now.addingTimeInterval(366 * 86_400)

        let predicate = eventStore.predicateForEvents(
            withStart: startDate,
            end: endDate,
            calendars: selectedCalendars
        )
        let rawEvents = eventStore.events(matching: predicate)
            .sorted { ($0.startDate ?? .distantFuture) < ($1.startDate ?? .distantFuture) }

        let mappedEvents = Self.mapAndDeduplicate(
            events: rawEvents,
            calendar: cal,
            shareWithLinked: shareWithLinked
        )

        let cleanSource = sourceLabel.trimmingCharacters(in: .whitespacesAndNewlines)
        let effectiveSource = cleanSource.isEmpty ? Self.deviceScopedSourceLabel(pairedDeviceId: nil) : cleanSource

        let payload = EventSyncPayload(sourceLabel: effectiveSource, events: mappedEvents)
        let url = endpointBase.appendingPathComponent("api/events/sync")
        var request = URLRequest(url: url)
        request.httpMethod = "POST"
        request.timeoutInterval = 20
        request.setValue("Bearer \(bearerToken)", forHTTPHeaderField: "Authorization")
        request.setValue("ios-native", forHTTPHeaderField: "X-Quack-Client")
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        request.httpBody = try JSONEncoder().encode(payload)

        let (data, response) = try await session.data(for: request)
        guard let http = response as? HTTPURLResponse else {
            throw CalendarSyncError.invalidResponse
        }
        if http.statusCode == 401 {
            throw CalendarSyncError.unauthorized
        }
        guard (200..<300).contains(http.statusCode) else {
            let msg = String(data: data, encoding: .utf8) ?? ""
            throw CalendarSyncError.serverError(statusCode: http.statusCode, message: msg)
        }

        let serverDecoded = try? JSONDecoder().decode(EventSyncServerResponse.self, from: data)
        let birthdayCount = mappedEvents.reduce(into: 0) { count, item in
            if item.kind == "birthday" { count += 1 }
        }
        return CalendarSyncSummary(
            syncedCount: serverDecoded?.syncedCount ?? mappedEvents.count,
            birthdayCount: birthdayCount,
            calendarCount: selectedCalendars.count
        )
    }

    // MARK: - Helpers

    private nonisolated static func isBirthdayCalendar(_ cal: EKCalendar) -> Bool {
        cal.type == .birthday || cal.source?.sourceType == .birthdays
    }

    private nonisolated static func mapAndDeduplicate(
        events: [EKEvent],
        calendar: Calendar,
        shareWithLinked: Bool
    ) -> [EventSyncItem] {
        var seenKeys = Set<EventDedupKey>()
        var result: [EventSyncItem] = []
        result.reserveCapacity(min(events.count, maxSyncedEvents))

        for ev in events {
            if result.count >= maxSyncedEvents { break }
            guard let startDate = ev.startDate else { continue }
            let rawTitle = (ev.title ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
            guard !rawTitle.isEmpty else { continue }

            let cleanTitle = String(rawTitle.prefix(maxTitleLength))
            let month = calendar.component(.month, from: startDate)
            let day = calendar.component(.day, from: startDate)
            let eventYear = calendar.component(.year, from: startDate)
            let isBirthdayCal = ev.calendar.map { isBirthdayCalendar($0) } ?? false
            let kind = inferKind(title: cleanTitle, isBirthdayCalendar: isBirthdayCal)

            let dedupKey = EventDedupKey(title: cleanTitle.lowercased(), month: month, day: day, kind: kind)
            guard seenKeys.insert(dedupKey).inserted else { continue }

            let person = (kind == "birthday") ? extractPersonName(from: cleanTitle) : nil
            let year: Int?
            let recurringYearly: Bool
            let allowLinkedShare: Bool

            switch kind {
            case "birthday", "anniversary":
                year = extractBirthYear(from: cleanTitle, notes: ev.notes, eventYear: eventYear)
                recurringYearly = true
                allowLinkedShare = shareWithLinked
            default:
                year = eventYear
                recurringYearly = ev.hasRecurrenceRules
                allowLinkedShare = false
            }

            let rawId = (ev.eventIdentifier ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
            let externalId = rawId.isEmpty
                ? stableHashId(title: cleanTitle, month: month, day: day, kind: kind)
                : String(rawId.prefix(128))

            result.append(
                EventSyncItem(
                    externalId: externalId,
                    title: cleanTitle,
                    kind: kind,
                    month: month,
                    day: day,
                    year: year,
                    recurringYearly: recurringYearly,
                    person: person,
                    shareWithLinked: allowLinkedShare
                )
            )
        }
        return result
    }

    private nonisolated static func inferKind(title: String, isBirthdayCalendar: Bool) -> String {
        if isBirthdayCalendar { return "birthday" }
        let lower = title.lowercased()
        if lower.contains("birthday") || lower.contains("b-day") || lower.contains("bday") { return "birthday" }
        if lower.contains("anniversary") { return "anniversary" }
        return "event"
    }

    private nonisolated static func extractPersonName(from title: String) -> String? {
        var cleaned = title.trimmingCharacters(in: .whitespacesAndNewlines)
        let suffixes = ["'s birthday", "\u{2019}s birthday", "'s bday", "\u{2019}s bday", " birthday", " bday"]
        let lower = cleaned.lowercased()
        for suffix in suffixes where lower.hasSuffix(suffix) {
            let endIdx = cleaned.index(cleaned.endIndex, offsetBy: -suffix.count)
            cleaned = String(cleaned[..<endIdx]).trimmingCharacters(in: .whitespacesAndNewlines)
            break
        }
        return cleaned.isEmpty ? nil : String(cleaned.prefix(64))
    }

    private nonisolated static func extractBirthYear(from title: String, notes: String?, eventYear: Int) -> Int? {
        for text in [title, notes ?? ""] where !text.isEmpty {
            let tokens = text.components(separatedBy: CharacterSet.decimalDigits.inverted)
            for token in tokens where token.count == 4 {
                if let parsed = Int(token), parsed >= 1900, parsed < eventYear {
                    return parsed
                }
            }
        }
        return nil
    }

    private nonisolated static func stableHashId(title: String, month: Int, day: Int, kind: String) -> String {
        let source = "\(kind)|\(month)|\(day)|\(title)"
        let hash = source.utf8.reduce(UInt64(14695981039346656037)) { state, byte in
            (state ^ UInt64(byte)) &* 1099511628211
        }
        return String(format: "ek-%016llx", hash)
    }
}
