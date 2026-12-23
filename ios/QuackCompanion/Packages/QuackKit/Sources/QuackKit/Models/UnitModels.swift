// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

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
    public let preferredHomeId: String?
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
        preferredHomeId: String? = nil,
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
        self.preferredHomeId = preferredHomeId
        self.probedInfo = probedInfo
    }

    public init(
        id: String,
        serviceName: String,
        friendlyName: String,
        explicitBaseURL: URL,
        preferredHomeGroup: HomeGroup? = nil,
        preferredHomeId: String? = nil,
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
        self.preferredHomeId = preferredHomeId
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
        return Self.makeHTTPURL(host: normalizedHostForURL, port: port, basePath: basePath)
    }

    /// Optional mDNS `.local` URL advertised in the Bonjour TXT `host` record (survives DHCP IP rotation).
    public var txtHostURL: URL? {
        guard let txtHost = txtHost?.trimmingCharacters(in: .whitespacesAndNewlines),
              !txtHost.isEmpty else {
            return nil
        }
        return Self.makeHTTPURL(host: txtHost, port: port, basePath: basePath)
    }

    private static func makeHTTPURL(host: String, port: UInt16, basePath: String) -> URL? {
        var components = URLComponents()
        components.scheme = "http"
        components.host = host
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

/// Shared visual & screensaver defaults applied to every display in a `QuackHome`
/// unless that room opts into a local override via `DeviceSettingsSnapshot.homeOverrides`.
public struct HomeDefaults: Codable, Hashable, Sendable {
    public var palette: QuackPaletteID
    public var clockFace: QuackClockFace
    public var screensaverEnabled: Bool
    public var screensaverStyle: String
    public var screensaverIdleSeconds: Int
    public var screensaverSlideSeconds: Int
    public var screensaverShowClock: Bool
    public var screensaverShowCaption: Bool
    public var screensaverOnThisDay: Bool

    public init(
        palette: QuackPaletteID = .citrus,
        clockFace: QuackClockFace = .flip,
        screensaverEnabled: Bool = true,
        screensaverStyle: String = "memories",
        screensaverIdleSeconds: Int = 60,
        screensaverSlideSeconds: Int = 18,
        screensaverShowClock: Bool = true,
        screensaverShowCaption: Bool = true,
        screensaverOnThisDay: Bool = true
    ) {
        self.palette = palette
        self.clockFace = clockFace
        self.screensaverEnabled = screensaverEnabled
        self.screensaverStyle = screensaverStyle
        self.screensaverIdleSeconds = screensaverIdleSeconds
        self.screensaverSlideSeconds = screensaverSlideSeconds
        self.screensaverShowClock = screensaverShowClock
        self.screensaverShowCaption = screensaverShowCaption
        self.screensaverOnThisDay = screensaverOnThisDay
    }

    public static func from(settings: DeviceSettingsSnapshot) -> HomeDefaults {
        HomeDefaults(
            palette: settings.resolvedDayPalette,
            clockFace: settings.resolvedClockFace,
            screensaverEnabled: settings.screensaverEnabled,
            screensaverStyle: settings.screensaverStyle,
            screensaverIdleSeconds: settings.screensaverIdleSeconds,
            screensaverSlideSeconds: settings.screensaverSlideSeconds,
            screensaverShowClock: settings.screensaverShowClock,
            screensaverShowCaption: settings.screensaverShowCaption,
            screensaverOnThisDay: settings.screensaverOnThisDay
        )
    }
}

/// First-class Quack Home entity owning shared AI/Music/Smart Home accounts, shared photos,
/// SameHome peer syncing, and default display appearance across all displays in the household.
public struct QuackHome: Codable, Identifiable, Hashable, Sendable {
    public static let defaultHomeId = "home-default"
    public static let legacyLinkedHomeId = "home-linked"

    public let id: String
    public var name: String
    public var defaults: HomeDefaults
    public var createdAt: Date

    public init(
        id: String = "home-\(UUID().uuidString.lowercased())",
        name: String,
        defaults: HomeDefaults = HomeDefaults(),
        createdAt: Date = Date()
    ) {
        self.id = id
        let trimmed = name.trimmingCharacters(in: .whitespacesAndNewlines)
        self.name = trimmed.isEmpty ? "My Home" : trimmed
        self.defaults = defaults
        self.createdAt = createdAt
    }

    public static func makeDefault() -> QuackHome {
        QuackHome(id: defaultHomeId, name: "My Home")
    }

    public static func makeLegacyLinked() -> QuackHome {
        QuackHome(id: legacyLinkedHomeId, name: "Linked Home")
    }
}

public struct LinkedAlbum: Codable, Identifiable, Hashable, Sendable {
    public let id: String
    public let slug: String
    public let label: String
    public var lastSyncedAt: Date?
    public var syncedCount: Int
    /// Recovered links may add photos but have no authority to revoke older uploads.
    public let preserveExistingPhotos: Bool

    public init(
        id: String,
        slug: String,
        label: String,
        lastSyncedAt: Date? = nil,
        syncedCount: Int = 0,
        preserveExistingPhotos: Bool = false
    ) {
        self.id = id
        self.slug = slug
        self.label = label
        self.lastSyncedAt = lastSyncedAt
        self.syncedCount = syncedCount
        self.preserveExistingPhotos = preserveExistingPhotos
    }

    public init(from decoder: Decoder) throws {
        let values = try decoder.container(keyedBy: CodingKeys.self)
        try self.init(
            id: values.decode(String.self, forKey: .id),
            slug: values.decode(String.self, forKey: .slug),
            label: values.decode(String.self, forKey: .label),
            lastSyncedAt: values.decodeIfPresent(Date.self, forKey: .lastSyncedAt),
            syncedCount: values.decode(Int.self, forKey: .syncedCount),
            preserveExistingPhotos: values.decodeIfPresent(Bool.self, forKey: .preserveExistingPhotos) ?? false
        )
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

public enum UnitRouteKind: String, Codable, Hashable, CaseIterable, Sendable {
    case lan
    case tailscale
    case remoteHTTPS = "remote_https"

    /// Lower rank is preferred when racing or sorting candidate routes (LAN first, then Tailscale, then generic HTTPS).
    public var priorityRank: Int {
        switch self {
        case .lan: 0
        case .tailscale: 1
        case .remoteHTTPS: 2
        }
    }

    public var shortLabel: String {
        switch self {
        case .lan: "Wi-Fi"
        case .tailscale: "Tailscale"
        case .remoteHTTPS: "HTTPS"
        }
    }

    public static func classify(url: URL, hintedKind: String? = nil) -> UnitRouteKind {
        let host = (url.host ?? "").lowercased()
        if hintedKind == "tailnet" || host.hasSuffix(".ts.net") {
            return .tailscale
        }
        if url.scheme?.lowercased() == "https" {
            return .remoteHTTPS
        }
        return .lan
    }
}

/// A reachable route for a single `SavedUnit` (t3code-inspired identity-independent multi-route model).
public struct UnitRoute: Codable, Identifiable, Hashable, Sendable {
    public let urlString: String
    public let kind: UnitRouteKind
    public let isLearned: Bool
    public var lastLatencyMs: Int?
    public var lastSuccessAt: Date?

    public var id: String { urlString }

    public var url: URL? { URL(string: urlString) }

    public var isHTTPS: Bool {
        url?.scheme?.lowercased() == "https"
    }

    public init(
        urlString: String,
        kind: UnitRouteKind,
        isLearned: Bool = false,
        lastLatencyMs: Int? = nil,
        lastSuccessAt: Date? = nil
    ) {
        self.urlString = Self.normalize(urlString)
        self.kind = kind
        self.isLearned = isLearned
        self.lastLatencyMs = lastLatencyMs
        self.lastSuccessAt = lastSuccessAt
    }

    public static func normalize(_ raw: String) -> String {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let url = URL(string: trimmed),
              var comps = URLComponents(url: url, resolvingAgainstBaseURL: false) else {
            return trimmed
        }
        comps.scheme = comps.scheme?.lowercased()
        comps.host = comps.host?.lowercased()
        if comps.path.isEmpty {
            comps.path = "/"
        }
        return comps.url?.absoluteString ?? trimmed
    }
}

public struct SavedUnit: Codable, Identifiable, Hashable, Sendable {
    public let id: String
    public var friendlyName: String
    public var bonjourServiceName: String?
    public var remoteURLString: String?
    public var lastKnownEndpointURLString: String?
    public var routes: [UnitRoute]
    public var pairedOverHTTPSOnly: Bool
    public var linkedAlbums: [LinkedAlbum]
    public var lastConnectedAt: Date?
    public var homeGroup: HomeGroup
    public var homeId: String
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
        case routes
        case pairedOverHTTPSOnly
        case linkedAlbums
        case lastConnectedAt
        case homeGroup
        case homeId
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
        routes: [UnitRoute]? = nil,
        pairedOverHTTPSOnly: Bool? = nil,
        linkedAlbums: [LinkedAlbum] = [],
        lastConnectedAt: Date? = nil,
        homeGroup: HomeGroup = .myHome,
        homeId: String? = nil,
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
        self.pairedOverHTTPSOnly = pairedOverHTTPSOnly ?? (remoteURLString != nil && lastKnownEndpointURLString == nil)
        self.routes = Self.seedRoutes(
            explicit: routes,
            localURLString: lastKnownEndpointURLString,
            remoteURLString: remoteURLString
        )
        self.linkedAlbums = linkedAlbums
        self.lastConnectedAt = lastConnectedAt
        self.homeGroup = homeGroup
        let cleanedHomeId = homeId?.trimmingCharacters(in: .whitespacesAndNewlines)
        if let cleanedHomeId, !cleanedHomeId.isEmpty {
            self.homeId = cleanedHomeId
        } else {
            self.homeId = homeGroup == .linkedHome ? QuackHome.legacyLinkedHomeId : QuackHome.defaultHomeId
        }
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
        let decodedRoutes = try container.decodeIfPresent([UnitRoute].self, forKey: .routes)
        pairedOverHTTPSOnly = try container.decodeIfPresent(Bool.self, forKey: .pairedOverHTTPSOnly)
            ?? (remoteURLString != nil && lastKnownEndpointURLString == nil)
        routes = Self.seedRoutes(
            explicit: decodedRoutes,
            localURLString: lastKnownEndpointURLString,
            remoteURLString: remoteURLString
        )
        linkedAlbums = try container.decodeIfPresent([LinkedAlbum].self, forKey: .linkedAlbums) ?? []
        lastConnectedAt = try container.decodeIfPresent(Date.self, forKey: .lastConnectedAt)
        homeGroup = try container.decodeIfPresent(HomeGroup.self, forKey: .homeGroup) ?? .myHome
        let decodedHomeId = try container.decodeIfPresent(String.self, forKey: .homeId)?
            .trimmingCharacters(in: .whitespacesAndNewlines)
        if let decodedHomeId, !decodedHomeId.isEmpty {
            homeId = decodedHomeId
        } else {
            homeId = homeGroup == .linkedHome ? QuackHome.legacyLinkedHomeId : QuackHome.defaultHomeId
        }
        calendarSyncEnabled = try container.decodeIfPresent(Bool.self, forKey: .calendarSyncEnabled) ?? false
        syncedCalendarIds = try container.decodeIfPresent([String].self, forKey: .syncedCalendarIds) ?? []
        shareCalendarWithLinked = try container.decodeIfPresent(Bool.self, forKey: .shareCalendarWithLinked) ?? false
        calendarSourceLabel = try container.decodeIfPresent(String.self, forKey: .calendarSourceLabel)
        lastKnownVersion = try container.decodeIfPresent(String.self, forKey: .lastKnownVersion)
        lastKnownPalette = try container.decodeIfPresent(QuackPaletteID.self, forKey: .lastKnownPalette)
    }

    private static func seedRoutes(
        explicit: [UnitRoute]?,
        localURLString: String?,
        remoteURLString: String?
    ) -> [UnitRoute] {
        var result: [UnitRoute] = explicit ?? []
        var seen = Set(result.map(\.urlString))

        func appendIfMissing(_ raw: String?, isLearned: Bool = false) {
            guard let raw, !raw.isEmpty, let url = URL(string: raw) else { return }
            let normalized = UnitRoute.normalize(raw)
            guard !seen.contains(normalized) else { return }
            seen.insert(normalized)
            result.append(UnitRoute(urlString: normalized, kind: UnitRouteKind.classify(url: url), isLearned: isLearned))
        }

        appendIfMissing(localURLString)
        appendIfMissing(remoteURLString)
        return result.sorted { lhs, rhs in
            if lhs.kind.priorityRank != rhs.kind.priorityRank {
                return lhs.kind.priorityRank < rhs.kind.priorityRank
            }
            return lhs.isLearned == false && rhs.isLearned == true
        }
    }

    public var remoteURL: URL? {
        guard let remoteURLString, !remoteURLString.isEmpty else { return nil }
        return URL(string: remoteURLString)
    }

    public var lastKnownEndpointURL: URL? {
        guard let lastKnownEndpointURLString, !lastKnownEndpointURLString.isEmpty else { return nil }
        return URL(string: lastKnownEndpointURLString)
    }

    /// All usable routes sorted by priority (LAN -> Tailscale -> Remote HTTPS).
    /// Security invariant: a token paired exclusively over HTTPS never emits cleartext HTTP routes.
    public var usableRoutes: [UnitRoute] {
        let base = routes.isEmpty
            ? Self.seedRoutes(explicit: nil, localURLString: lastKnownEndpointURLString, remoteURLString: remoteURLString)
            : routes
        return base.filter { route in
            if pairedOverHTTPSOnly {
                return route.isHTTPS
            }
            return true
        }
    }

    public var hasTailscaleRoute: Bool {
        usableRoutes.contains { $0.kind == .tailscale }
    }

    /// True when `url` matches this unit's pinned origin or any authenticated/learned route
    /// (normalized for lowercase scheme/host and trailing slash).
    public func matchesRouteURL(_ url: URL) -> Bool {
        let normalized = UnitRoute.normalize(url.absoluteString)
        if let pinned = lastKnownEndpointURLString, UnitRoute.normalize(pinned) == normalized {
            return true
        }
        if let remote = remoteURLString, UnitRoute.normalize(remote) == normalized {
            return true
        }
        return usableRoutes.contains { $0.urlString == normalized }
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
    public let coverAssetId: String?

    public init(id: String, title: String, category: String, assetCount: Int, coverAssetId: String? = nil) {
        self.id = id
        self.title = title
        self.category = category
        self.assetCount = assetCount
        self.coverAssetId = coverAssetId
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
    public let backfilledFocal: Int
    public let backfilledLocation: Int

    public init(
        albumSlug: String,
        albumLabel: String,
        uploaded: Int,
        deleted: Int,
        failed: Int,
        totalInAlbum: Int,
        backfilledFocal: Int = 0,
        backfilledLocation: Int = 0
    ) {
        self.albumSlug = albumSlug
        self.albumLabel = albumLabel
        self.uploaded = uploaded
        self.deleted = deleted
        self.failed = failed
        self.totalInAlbum = totalInAlbum
        self.backfilledFocal = backfilledFocal
        self.backfilledLocation = backfilledLocation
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
