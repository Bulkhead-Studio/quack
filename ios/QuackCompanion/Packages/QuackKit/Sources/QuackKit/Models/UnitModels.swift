// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan
// SPDX-FileCopyrightText: 2026 Andrea Mattera

import Foundation

/// A Quack display discovered on the local Wi-Fi via Bonjour (`_quack._tcp`),
/// optionally enriched with public `GET /api/info` probe metadata.
public struct DiscoveredUnit: Identifiable, Hashable, Sendable {
    public let id: String
    public let serviceName: String
    public let friendlyName: String
    public let host: String
    public let port: UInt16
    public let basePath: String
    public let protocolVersion: String
    public let txtHost: String?
    public let explicitBaseURL: URL?
    public let preferredHomeGroup: HomeGroup?
    public var probedInfo: UnitInfoResponse?

    public init(
        id: String,
        serviceName: String,
        friendlyName: String,
        host: String,
        port: UInt16,
        basePath: String = "/",
        protocolVersion: String = "1",
        txtHost: String? = nil,
        explicitBaseURL: URL? = nil,
        preferredHomeGroup: HomeGroup? = nil,
        probedInfo: UnitInfoResponse? = nil
    ) {
        self.id = id
        self.serviceName = serviceName
        self.friendlyName = friendlyName
        self.host = host
        self.port = port
        self.basePath = basePath
        self.protocolVersion = protocolVersion
        self.txtHost = txtHost
        self.explicitBaseURL = explicitBaseURL
        self.preferredHomeGroup = preferredHomeGroup
        self.probedInfo = probedInfo
    }

    public init(
        id: String,
        serviceName: String,
        friendlyName: String,
        explicitBaseURL: URL,
        preferredHomeGroup: HomeGroup? = nil,
        probedInfo: UnitInfoResponse? = nil
    ) {
        self.id = id
        self.serviceName = serviceName
        self.friendlyName = friendlyName
        self.host = explicitBaseURL.host ?? ""
        let defaultPort: UInt16 = explicitBaseURL.scheme?.lowercased() == "https" ? 443 : 80
        self.port = explicitBaseURL.port.flatMap(UInt16.init(exactly:)) ?? defaultPort
        self.basePath = explicitBaseURL.path.isEmpty ? "/" : explicitBaseURL.path
        self.protocolVersion = "1"
        self.txtHost = nil
        self.explicitBaseURL = explicitBaseURL
        self.preferredHomeGroup = preferredHomeGroup
        self.probedInfo = probedInfo
    }

    public var displayName: String {
        if let name = probedInfo?.name.trimmingCharacters(in: .whitespacesAndNewlines), !name.isEmpty {
            return name
        }
        return friendlyName
    }

    public var firmwareVersion: String? {
        probedInfo?.version
    }

    public var stableUnitId: String {
        if let probedId = probedInfo?.unitId, !probedId.isEmpty {
            return probedId
        }
        return id
    }

    public var baseURL: URL? {
        if let explicitBaseURL {
            return explicitBaseURL
        }
        var components = URLComponents()
        components.scheme = "http"
        components.host = normalizedHostForURL
        if port > 0 && port != 80 {
            components.port = Int(port)
        }
        let cleanedPath = basePath.trimmingCharacters(in: .whitespacesAndNewlines)
        if cleanedPath.isEmpty || cleanedPath == "/" {
            components.path = "/"
        } else if cleanedPath.hasPrefix("/") {
            components.path = cleanedPath
        } else {
            components.path = "/" + cleanedPath
        }
        return components.url
    }

    private var normalizedHostForURL: String {
        let trimmed = host.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed.hasPrefix("[") && trimmed.hasSuffix("]") {
            return String(trimmed.dropFirst().dropLast())
        }
        return trimmed
    }
}

public enum HomeGroup: String, Codable, Hashable, CaseIterable, Sendable {
    case myHome = "my_home"
    case linkedHome = "linked_home"

    public var displayTitle: String {
        switch self {
        case .myHome: "My Home"
        case .linkedHome: "Linked Homes"
        }
    }
}

public struct LinkedAlbum: Codable, Identifiable, Hashable, Sendable {
    public let id: String
    public let slug: String
    public let label: String
    public var lastSyncedAt: Date?
    public var syncedCount: Int

    public init(
        id: String,
        slug: String,
        label: String,
        lastSyncedAt: Date? = nil,
        syncedCount: Int = 0
    ) {
        self.id = id
        self.slug = slug
        self.label = label
        self.lastSyncedAt = lastSyncedAt
        self.syncedCount = syncedCount
    }

    /// Backend album ID matching `companion_<slug>` in `crates/quack-agent/src/companion.rs`.
    public var companionAlbumId: String {
        "companion_\(slug)"
    }

    public static func makeSlug(label: String, identifier: String) -> String {
        let lower = label.lowercased()
        var slugChars: [Character] = []
        var lastWasDash = false
        for scalar in lower.unicodeScalars {
            if CharacterSet.alphanumerics.contains(scalar) && scalar.isASCII {
                slugChars.append(Character(scalar))
                lastWasDash = false
            } else if !lastWasDash && !slugChars.isEmpty {
                slugChars.append("-")
                lastWasDash = true
            }
        }
        while slugChars.last == "-" {
            slugChars.removeLast()
        }
        let prefix = slugChars.isEmpty ? "album" : String(slugChars.prefix(32))
        let suffixHash = identifier.utf8.reduce(UInt32(2166136261)) { hash, byte in
            (hash ^ UInt32(byte)) &* 16777619
        }
        let suffix = String(format: "%06x", suffixHash & 0xFFFFFF)
        return "\(prefix)-\(suffix)"
    }
}

public struct SavedUnit: Codable, Identifiable, Hashable, Sendable {
    public let id: String
    public var friendlyName: String
    public var bonjourServiceName: String?
    public var remoteURLString: String?
    public var lastKnownEndpointURLString: String?
    public var linkedAlbums: [LinkedAlbum]
    public var lastConnectedAt: Date?
    public var homeGroup: HomeGroup
    public var calendarSyncEnabled: Bool
    public var syncedCalendarIds: [String]
    public var shareCalendarWithLinked: Bool
    public var calendarSourceLabel: String?
    public var lastKnownVersion: String?
    public var lastKnownPalette: QuackPaletteID?

    enum CodingKeys: String, CodingKey {
        case id
        case friendlyName
        case bonjourServiceName
        case remoteURLString
        case lastKnownEndpointURLString
        case linkedAlbums
        case lastConnectedAt
        case homeGroup
        case calendarSyncEnabled
        case syncedCalendarIds
        case shareCalendarWithLinked
        case calendarSourceLabel
        case lastKnownVersion
        case lastKnownPalette
    }

    public init(
        id: String,
        friendlyName: String,
        bonjourServiceName: String? = nil,
        remoteURLString: String? = nil,
        lastKnownEndpointURLString: String? = nil,
        linkedAlbums: [LinkedAlbum] = [],
        lastConnectedAt: Date? = nil,
        homeGroup: HomeGroup = .myHome,
        calendarSyncEnabled: Bool = false,
        syncedCalendarIds: [String] = [],
        shareCalendarWithLinked: Bool = false,
        calendarSourceLabel: String? = nil,
        lastKnownVersion: String? = nil,
        lastKnownPalette: QuackPaletteID? = nil
    ) {
        self.id = id
        self.friendlyName = friendlyName
        self.bonjourServiceName = bonjourServiceName
        self.remoteURLString = remoteURLString
        self.lastKnownEndpointURLString = lastKnownEndpointURLString
        self.linkedAlbums = linkedAlbums
        self.lastConnectedAt = lastConnectedAt
        self.homeGroup = homeGroup
        self.calendarSyncEnabled = calendarSyncEnabled
        self.syncedCalendarIds = syncedCalendarIds
        self.shareCalendarWithLinked = shareCalendarWithLinked
        self.calendarSourceLabel = calendarSourceLabel
        self.lastKnownVersion = lastKnownVersion
        self.lastKnownPalette = lastKnownPalette
    }

    public init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        id = try container.decode(String.self, forKey: .id)
        friendlyName = try container.decode(String.self, forKey: .friendlyName)
        bonjourServiceName = try container.decodeIfPresent(String.self, forKey: .bonjourServiceName)
        remoteURLString = try container.decodeIfPresent(String.self, forKey: .remoteURLString)
        lastKnownEndpointURLString = try container.decodeIfPresent(String.self, forKey: .lastKnownEndpointURLString)
        linkedAlbums = try container.decodeIfPresent([LinkedAlbum].self, forKey: .linkedAlbums) ?? []
        lastConnectedAt = try container.decodeIfPresent(Date.self, forKey: .lastConnectedAt)
        homeGroup = try container.decodeIfPresent(HomeGroup.self, forKey: .homeGroup) ?? .myHome
        calendarSyncEnabled = try container.decodeIfPresent(Bool.self, forKey: .calendarSyncEnabled) ?? false
        syncedCalendarIds = try container.decodeIfPresent([String].self, forKey: .syncedCalendarIds) ?? []
        shareCalendarWithLinked = try container.decodeIfPresent(Bool.self, forKey: .shareCalendarWithLinked) ?? false
        calendarSourceLabel = try container.decodeIfPresent(String.self, forKey: .calendarSourceLabel)
        lastKnownVersion = try container.decodeIfPresent(String.self, forKey: .lastKnownVersion)
        lastKnownPalette = try container.decodeIfPresent(QuackPaletteID.self, forKey: .lastKnownPalette)
    }

    public var remoteURL: URL? {
        guard let remoteURLString, !remoteURLString.isEmpty else { return nil }
        return URL(string: remoteURLString)
    }

    public var lastKnownEndpointURL: URL? {
        guard let lastKnownEndpointURLString, !lastKnownEndpointURLString.isEmpty else { return nil }
        return URL(string: lastKnownEndpointURLString)
    }
}

public struct CalendarSourceInfo: Codable, Identifiable, Hashable, Sendable {
    public let id: String
    public let title: String
    public let sourceTitle: String
    public let isBirthdays: Bool

    public init(id: String, title: String, sourceTitle: String, isBirthdays: Bool) {
        self.id = id
        self.title = title
        self.sourceTitle = sourceTitle
        self.isBirthdays = isBirthdays
    }
}

public struct CalendarSyncSummary: Codable, Hashable, Sendable {
    public let syncedCount: Int
    public let birthdayCount: Int
    public let calendarCount: Int

    public init(syncedCount: Int, birthdayCount: Int, calendarCount: Int) {
        self.syncedCount = syncedCount
        self.birthdayCount = birthdayCount
        self.calendarCount = calendarCount
    }
}

public struct PhotoAlbumInfo: Identifiable, Hashable, Sendable {
    public let id: String
    public let title: String
    public let category: String
    public let assetCount: Int

    public init(id: String, title: String, category: String, assetCount: Int) {
        self.id = id
        self.title = title
        self.category = category
        self.assetCount = assetCount
    }
}

public struct SyncProgress: Codable, Hashable, Sendable {
    public let albumSlug: String
    public let albumLabel: String
    public let phase: String
    public let current: Int
    public let total: Int
    public let uploaded: Int
    public let deleted: Int
    public let failed: Int
    public let message: String?

    public init(
        albumSlug: String,
        albumLabel: String,
        phase: String,
        current: Int,
        total: Int,
        uploaded: Int,
        deleted: Int,
        failed: Int,
        message: String?
    ) {
        self.albumSlug = albumSlug
        self.albumLabel = albumLabel
        self.phase = phase
        self.current = current
        self.total = total
        self.uploaded = uploaded
        self.deleted = deleted
        self.failed = failed
        self.message = message
    }

    public var fractionCompleted: Double {
        guard total > 0 else { return phase == "done" ? 1.0 : 0.0 }
        return min(1.0, max(0.0, Double(current) / Double(total)))
    }
}

public struct SyncSummary: Codable, Hashable, Sendable {
    public let albumSlug: String
    public let albumLabel: String
    public let uploaded: Int
    public let deleted: Int
    public let failed: Int
    public let totalInAlbum: Int

    public init(
        albumSlug: String,
        albumLabel: String,
        uploaded: Int,
        deleted: Int,
        failed: Int,
        totalInAlbum: Int
    ) {
        self.albumSlug = albumSlug
        self.albumLabel = albumLabel
        self.uploaded = uploaded
        self.deleted = deleted
        self.failed = failed
        self.totalInAlbum = totalInAlbum
    }
}

/// Thread-safe one-shot trigger for callback-to-continuation bridges.
public final class OnceFlag: @unchecked Sendable {
    private let lock = NSLock()
    private var triggered = false

    public init() {}

    public func tryTrigger() -> Bool {
        lock.lock()
        defer { lock.unlock() }
        if triggered { return false }
        triggered = true
        return true
    }
}
