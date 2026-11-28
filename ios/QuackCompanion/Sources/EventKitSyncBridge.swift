// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

import BackgroundTasks
import EventKit
import Foundation

enum CalendarSyncError: Error, LocalizedError, Sendable {
    case calendarAccessDenied
    case invalidEndpoint
    case invalidResponse
    case serverError(statusCode: Int, message: String)

    var errorDescription: String? {
        switch self {
        case .calendarAccessDenied:
            return "Full calendar access is required to sync family calendars and birthdays."
        case .invalidEndpoint:
            return "Unable to reach the Quack display URL."
        case .invalidResponse:
            return "Unexpected response from Quack display."
        case .serverError(let code, let message):
            return message.isEmpty ? "Calendar sync failed (HTTP \(code))." : "Calendar sync failed (HTTP \(code)): \(message)"
        }
    }
}

private struct UncheckedSendableBGTask: @unchecked Sendable {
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

private struct EventDedupKey: Hashable, Sendable {
    let title: String
    let month: Int
    let day: Int
    let kind: String
}

actor EventKitSyncBridge {
    static let shared = EventKitSyncBridge()
    static let backgroundTaskIdentifier = "org.projectquack.companion.calendarsync"

    private static let maxSyncedEvents = 400
    private static let maxTitleLength = 96

    private let eventStore = EKEventStore()
    private let session: URLSession

    init() {
        let config = URLSessionConfiguration.default
        config.timeoutIntervalForRequest = 20
        config.timeoutIntervalForResource = 30
        config.waitsForConnectivity = false
        self.session = URLSession(configuration: config)
    }

    // MARK: - Background Sync Registration & Scheduling

    nonisolated static func hasFullAccess() -> Bool {
        EKEventStore.authorizationStatus(for: .event) == .fullAccess
    }

    nonisolated static func registerBackgroundSync() {
        BGTaskScheduler.shared.register(
            forTaskWithIdentifier: backgroundTaskIdentifier,
            using: nil
        ) { task in
            guard let processingTask = task as? BGProcessingTask else {
                task.setTaskCompleted(success: false)
                return
            }
            handleBackgroundSyncTask(processingTask)
        }
    }

    nonisolated static func scheduleBackgroundSync() {
        let request = BGProcessingTaskRequest(identifier: backgroundTaskIdentifier)
        request.requiresNetworkConnectivity = true
        request.requiresExternalPower = false
        request.earliestBeginDate = Date(timeIntervalSinceNow: 6 * 60 * 60)
        try? BGTaskScheduler.shared.submit(request)
    }

    private nonisolated static func handleBackgroundSyncTask(_ task: BGProcessingTask) {
        scheduleBackgroundSync()

        let wrappedTask = UncheckedSendableBGTask(task: task)
        let syncTask = Task {
            guard hasFullAccess() else {
                wrappedTask.task.setTaskCompleted(success: true)
                return
            }

            let jobs: [(unit: SavedUnit, baseURL: URL, token: String)] = await MainActor.run {
                let store = UnitStore()
                return store.savedUnits.compactMap { unit in
                    guard unit.calendarSyncEnabled,
                          let token = store.token(for: unit.id),
                          let url = unit.lastKnownEndpointURL ?? unit.remoteURL else {
                        return nil
                    }
                    return (unit, url, token)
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
                    let ids = job.unit.syncedCalendarIds.isEmpty ? nil : job.unit.syncedCalendarIds
                    _ = try await EventKitSyncBridge.shared.syncEvents(
                        to: job.baseURL,
                        bearerToken: job.token,
                        calendarIds: ids,
                        includeBirthdays: true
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

    // MARK: - EventKit Access & Discovery

    func requestAccess() async throws -> Bool {
        if EKEventStore.authorizationStatus(for: .event) == .fullAccess {
            return true
        }
        return try await eventStore.requestFullAccessToEvents()
    }

    func availableCalendars() async throws -> [CalendarSourceInfo] {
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

    // MARK: - Calendar Event Sync

    func syncEvents(
        to endpointBase: URL,
        bearerToken: String,
        calendarIds: [String]? = nil,
        includeBirthdays: Bool = true
    ) async throws -> CalendarSyncSummary {
        guard try await requestAccess() else {
            throw CalendarSyncError.calendarAccessDenied
        }

        let allCalendars = eventStore.calendars(for: .event)
        let selectedCalendars = Self.selectCalendars(
            from: allCalendars,
            requestedIds: calendarIds,
            includeBirthdays: includeBirthdays
        )

        let mappedEvents: [EventSyncItem]
        if selectedCalendars.isEmpty {
            mappedEvents = []
        } else {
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
                .sorted { lhs, rhs in
                    (lhs.startDate ?? .distantFuture) < (rhs.startDate ?? .distantFuture)
                }

            mappedEvents = Self.mapAndDeduplicate(events: rawEvents, calendar: cal)
        }

        let payload = EventSyncPayload(
            sourceLabel: "iPhone Calendars",
            events: mappedEvents
        )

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
        guard (200..<300).contains(http.statusCode) else {
            let msg = String(data: data, encoding: .utf8) ?? ""
            throw CalendarSyncError.serverError(statusCode: http.statusCode, message: msg)
        }

        let birthdayCount = mappedEvents.reduce(into: 0) { count, item in
            if item.kind == "birthday" {
                count += 1
            }
        }

        return CalendarSyncSummary(
            syncedCount: mappedEvents.count,
            birthdayCount: birthdayCount,
            calendarCount: selectedCalendars.count
        )
    }

    // MARK: - Selection & Mapping Helpers

    private nonisolated static func isBirthdayCalendar(_ cal: EKCalendar) -> Bool {
        cal.type == .birthday || cal.source?.sourceType == .birthdays
    }

    private nonisolated static func isSubscribedCalendar(_ cal: EKCalendar) -> Bool {
        cal.type == .subscription || cal.source?.sourceType == .subscribed
    }

    private nonisolated static func isSharedOrFamilyCalendar(_ cal: EKCalendar) -> Bool {
        guard !isSubscribedCalendar(cal) && !isBirthdayCalendar(cal) else {
            return false
        }
        let title = cal.title.lowercased()
        let sourceTitle = (cal.source?.title ?? "").lowercased()
        if title.contains("family") || title.contains("shared") || sourceTitle.contains("family") {
            return true
        }
        return cal.isImmutable && cal.type == .calDAV
    }

    private nonisolated static func selectCalendars(
        from allCalendars: [EKCalendar],
        requestedIds: [String]?,
        includeBirthdays: Bool
    ) -> [EKCalendar] {
        if let requestedIds, !requestedIds.isEmpty {
            let idSet = Set(requestedIds)
            return allCalendars.filter { cal in
                idSet.contains(cal.calendarIdentifier) && (includeBirthdays || !isBirthdayCalendar(cal))
            }
        }

        let birthdayCalendars = includeBirthdays ? allCalendars.filter { isBirthdayCalendar($0) } : []
        if !birthdayCalendars.isEmpty {
            let familyShared = allCalendars.filter { isSharedOrFamilyCalendar($0) }
            var seen = Set<String>()
            var combined: [EKCalendar] = []
            for cal in birthdayCalendars + familyShared {
                if seen.insert(cal.calendarIdentifier).inserted {
                    combined.append(cal)
                }
            }
            return combined
        }

        return allCalendars.filter { cal in
            !isSubscribedCalendar(cal) && (includeBirthdays || !isBirthdayCalendar(cal))
        }
    }

    private nonisolated static func mapAndDeduplicate(
        events: [EKEvent],
        calendar: Calendar
    ) -> [EventSyncItem] {
        var seenKeys = Set<EventDedupKey>()
        var result: [EventSyncItem] = []
        result.reserveCapacity(min(events.count, maxSyncedEvents))

        for ev in events {
            if result.count >= maxSyncedEvents {
                break
            }

            guard let startDate = ev.startDate else {
                continue
            }

            let rawTitle = (ev.title ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
            guard !rawTitle.isEmpty else {
                continue
            }

            let cleanTitle = String(rawTitle.prefix(maxTitleLength))
            let month = calendar.component(.month, from: startDate)
            let day = calendar.component(.day, from: startDate)
            let eventYear = calendar.component(.year, from: startDate)

            let isBirthdayCal = ev.calendar.map { isBirthdayCalendar($0) } ?? false
            let kind = inferKind(title: cleanTitle, isBirthdayCalendar: isBirthdayCal)

            let dedupKey = EventDedupKey(
                title: cleanTitle.lowercased(),
                month: month,
                day: day,
                kind: kind
            )
            guard seenKeys.insert(dedupKey).inserted else {
                continue
            }

            let person = (kind == "birthday") ? extractPersonName(from: cleanTitle) : nil
            let year: Int?
            let recurringYearly: Bool
            let shareWithLinked: Bool

            switch kind {
            case "birthday":
                year = extractBirthYear(from: cleanTitle, notes: ev.notes, eventYear: eventYear)
                recurringYearly = true
                shareWithLinked = true
            case "anniversary":
                year = extractBirthYear(from: cleanTitle, notes: ev.notes, eventYear: eventYear)
                recurringYearly = true
                shareWithLinked = true
            default:
                year = eventYear
                recurringYearly = ev.hasRecurrenceRules
                shareWithLinked = false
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
                    shareWithLinked: shareWithLinked
                )
            )
        }

        return result
    }

    private nonisolated static func inferKind(title: String, isBirthdayCalendar: Bool) -> String {
        if isBirthdayCalendar {
            return "birthday"
        }
        let lower = title.lowercased()
        if lower.contains("birthday") || lower.contains("b-day") || lower.contains("bday") || lower.contains("compleanno") {
            return "birthday"
        }
        if lower.contains("anniversary") || lower.contains("anniversario") {
            return "anniversary"
        }
        return "event"
    }

    private nonisolated static func extractPersonName(from title: String) -> String? {
        var cleaned = title.trimmingCharacters(in: .whitespacesAndNewlines)
        let suffixes = [
            "'s birthday",
            "\u{2019}s birthday",
            "'s bday",
            "\u{2019}s bday",
            " birthday",
            " bday"
        ]
        let lower = cleaned.lowercased()
        for suffix in suffixes {
            if lower.hasSuffix(suffix) {
                let endIdx = cleaned.index(cleaned.endIndex, offsetBy: -suffix.count)
                cleaned = String(cleaned[..<endIdx]).trimmingCharacters(in: .whitespacesAndNewlines)
                break
            }
        }

        let prefixes = [
            "birthday:",
            "birthday of ",
            "compleanno di ",
            "compleanno:"
        ]
        let lowerAfterSuffix = cleaned.lowercased()
        for prefix in prefixes {
            if lowerAfterSuffix.hasPrefix(prefix) {
                let startIdx = cleaned.index(cleaned.startIndex, offsetBy: prefix.count)
                cleaned = String(cleaned[startIdx...]).trimmingCharacters(in: .whitespacesAndNewlines)
                break
            }
        }

        if cleaned.isEmpty {
            return nil
        }
        return String(cleaned.prefix(64))
    }

    private nonisolated static func extractBirthYear(from title: String, notes: String?, eventYear: Int) -> Int? {
        let candidates = [title, notes ?? ""]
        for text in candidates where !text.isEmpty {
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
