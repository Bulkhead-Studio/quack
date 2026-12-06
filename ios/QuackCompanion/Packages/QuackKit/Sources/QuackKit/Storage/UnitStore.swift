// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan
// SPDX-FileCopyrightText: 2026 Andrea Mattera

import Foundation
import Observation

/// Persisted flock unit registry backed by `UserDefaults` + Keychain Bearer tokens.
@MainActor
@Observable
public final class UnitStore {
    public private(set) var savedUnits: [SavedUnit] = []
    public var activeUnitId: String? {
        didSet {
            if let activeUnitId {
                defaults.set(activeUnitId, forKey: activeUnitDefaultsKey)
            } else {
                defaults.removeObject(forKey: activeUnitDefaultsKey)
            }
        }
    }

    private let defaults: UserDefaults
    private let tokenStore: any TokenStoreProtocol
    private let savedUnitsDefaultsKey = "org.projectquack.companion.savedUnits"
    private let activeUnitDefaultsKey = "org.projectquack.companion.activeUnitId"
    private var tokenVersion: Int = 0

    public init(
        defaults: UserDefaults = .standard,
        tokenStore: any TokenStoreProtocol = KeychainTokenStore.shared,
        preloadUnits: [SavedUnit]? = nil
    ) {
        self.defaults = defaults
        self.tokenStore = tokenStore
        if let preloadUnits {
            self.savedUnits = preloadUnits
        } else {
            load()
        }
    }

    public var activeUnit: SavedUnit? {
        guard let activeUnitId else { return nil }
        return savedUnits.first { $0.id == activeUnitId }
    }

    public func token(for unitId: String) -> String? {
        _ = tokenVersion
        return tokenStore.loadToken(for: unitId)
    }

    public func hasToken(for unitId: String) -> Bool {
        _ = tokenVersion
        return tokenStore.loadToken(for: unitId) != nil
    }

    public func saveBearerToken(_ token: String, for unitId: String) throws {
        try tokenStore.saveToken(token, for: unitId)
        tokenVersion &+= 1
    }

    public func clearToken(for unitId: String) {
        tokenStore.deleteToken(for: unitId)
        tokenVersion &+= 1
    }

    /// Strict identity match between a Bonjour advertisement and a saved paired display.
    /// Never matches by display friendly name alone, preventing credential cross-routing
    /// between two displays that share a room name (e.g. "Kitchen").
    public nonisolated static func strictlyMatches(_ saved: SavedUnit, discovered: DiscoveredUnit) -> Bool {
        if let probedId = discovered.probedInfo?.unitId, !probedId.isEmpty {
            return saved.id == probedId
        }
        if let serviceName = saved.bonjourServiceName, !serviceName.isEmpty {
            return serviceName == discovered.serviceName
        }
        if saved.remoteURLString != nil && saved.lastKnownEndpointURLString == nil {
            // Remote-only HTTPS unit must match an authenticated/probed unit_id before routing over LAN.
            return false
        }
        return saved.id == discovered.id
    }

    /// Validates and normalizes a user-supplied remote/Tailscale display URL.
    /// Enforces HTTPS-only, explicit authority port validation (`1...65535`, rejecting
    /// empty or overflowing ports like `:65536` / `:999999999999` that `URLComponents`
    /// collapses to `port == nil`), and rejects embedded credentials, queries, and fragments.
    public nonisolated static func sanitizeRemoteURL(_ raw: String) -> URL? {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty,
              let components = URLComponents(string: trimmed),
              components.scheme?.lowercased() == "https",
              components.user == nil,
              components.password == nil,
              components.query == nil,
              components.fragment == nil,
              let host = components.host,
              !host.isEmpty else {
            return nil
        }
        guard let validatedPort = Self.parseStrictAuthorityPort(from: trimmed) else {
            return nil
        }
        var clean = URLComponents()
        clean.scheme = "https"
        clean.host = host.lowercased()
        clean.port = validatedPort
        clean.path = components.path.isEmpty ? "/" : components.path
        return clean.url
    }

    /// Parses the raw authority port from a URL string without relying on `URLComponents.port`
    /// silently collapsing empty (`https://host:/`) or overflowing (`https://host:99999999999999`)
    /// ports to `nil`. Returns `Optional<Int>.some(nil)` when no port delimiter is present,
    /// `Optional<Int>.some(port)` for valid `1...65535`, or `nil` when malformed/out-of-range.
    public nonisolated static func parseStrictAuthorityPort(from rawURL: String) -> Int?? {
        guard let schemeEnd = rawURL.range(of: "://") else { return nil }
        let afterScheme = rawURL[schemeEnd.upperBound...]
        let authorityEnd = afterScheme.firstIndex(where: { $0 == "/" || $0 == "?" || $0 == "#" }) ?? afterScheme.endIndex
        let authority = afterScheme[..<authorityEnd]
        guard !authority.isEmpty, !authority.contains("@") else { return nil }

        let portPart: Substring?
        if authority.hasPrefix("[") {
            guard let closeBracket = authority.firstIndex(of: "]") else { return nil }
            let afterBracket = authority[authority.index(after: closeBracket)...]
            if afterBracket.isEmpty {
                portPart = nil
            } else if afterBracket.hasPrefix(":") {
                portPart = afterBracket.dropFirst()
            } else {
                return nil
            }
        } else if let colon = authority.firstIndex(of: ":") {
            // Reject multiple colons outside brackets.
            let remainder = authority[authority.index(after: colon)...]
            if remainder.contains(":") { return nil }
            portPart = remainder
        } else {
            portPart = nil
        }

        guard let portPart else {
            return .some(nil)
        }
        guard !portPart.isEmpty,
              portPart.allSatisfy({ $0.isASCII && $0.isNumber }),
              let port = Int(portPart),
              (1...65535).contains(port) else {
            return nil
        }
        return .some(port)
    }

    public func matchingSavedUnit(for discovered: DiscoveredUnit) -> SavedUnit? {
        guard let discoveredURL = discovered.baseURL else {
            return savedUnits.first { Self.strictlyMatches($0, discovered: discovered) }
        }
        // Only treat a Bonjour advertisement as already paired if it matches BOTH the unit
        // identity AND the paired origin (so a moved DHCP IP or spoofed host surfaces for
        // explicit 6-digit tap-to-approve re-pairing instead of silently receiving credentials).
        return savedUnits.first { saved in
            Self.strictlyMatches(saved, discovered: discovered)
                && saved.lastKnownEndpointURL == discoveredURL
        }
    }

    /// Discovered units on the current Wi-Fi that are NOT yet paired with a stored bearer token.
    public func unpairedDiscoveredUnits(from discovered: [DiscoveredUnit]) -> [DiscoveredUnit] {
        discovered.filter { item in
            guard let match = matchingSavedUnit(for: item) else { return true }
            return !hasToken(for: match.id)
        }
    }

    @discardableResult
    public func registerPairedUnit(
        unitId: String?,
        friendlyName: String,
        bonjourServiceName: String?,
        endpointURL: URL,
        bearerToken: String,
        firmwareVersion: String? = nil,
        homeGroup: HomeGroup? = nil
    ) throws -> SavedUnit {
        let resolvedId = (unitId?.isEmpty == false ? unitId : nil)
            ?? bonjourServiceName
            ?? matchingUnitId(forEndpointURL: endpointURL)
            ?? UUID().uuidString

        let isHTTPSRemote = endpointURL.scheme?.lowercased() == "https"
        let index = savedUnits.firstIndex {
            $0.id == resolvedId ||
            (bonjourServiceName != nil && $0.bonjourServiceName == bonjourServiceName) ||
            $0.lastKnownEndpointURLString == endpointURL.absoluteString ||
            $0.remoteURLString == endpointURL.absoluteString
        }

        let unit: SavedUnit
        if let index {
            if !friendlyName.isEmpty {
                savedUnits[index].friendlyName = friendlyName
            }
            if let bonjourServiceName {
                savedUnits[index].bonjourServiceName = bonjourServiceName
            }
            if isHTTPSRemote {
                savedUnits[index].remoteURLString = endpointURL.absoluteString
            } else {
                savedUnits[index].lastKnownEndpointURLString = endpointURL.absoluteString
            }
            if let homeGroup {
                savedUnits[index].homeGroup = homeGroup
            }
            if let firmwareVersion, !firmwareVersion.isEmpty {
                savedUnits[index].lastKnownVersion = firmwareVersion
            }
            savedUnits[index].lastConnectedAt = Date()
            unit = savedUnits[index]
        } else {
            unit = SavedUnit(
                id: resolvedId,
                friendlyName: friendlyName.isEmpty ? "Quack Display" : friendlyName,
                bonjourServiceName: bonjourServiceName,
                remoteURLString: isHTTPSRemote ? endpointURL.absoluteString : nil,
                lastKnownEndpointURLString: isHTTPSRemote ? nil : endpointURL.absoluteString,
                linkedAlbums: [],
                lastConnectedAt: Date(),
                homeGroup: homeGroup ?? .myHome,
                lastKnownVersion: firmwareVersion
            )
            savedUnits.append(unit)
        }

        try saveBearerToken(bearerToken, for: unit.id)
        persist()
        return unit
    }

    @discardableResult
    public func addRemoteUnit(
        friendlyName: String,
        remoteURL: URL,
        bearerToken: String?,
        homeGroup: HomeGroup = .linkedHome
    ) throws -> SavedUnit {
        guard let sanitizedURL = Self.sanitizeRemoteURL(remoteURL.absoluteString) else {
            throw QuackAPIError.invalidEndpoint
        }
        let cleanName = friendlyName.trimmingCharacters(in: .whitespacesAndNewlines)
        let id = "remote-\(UUID().uuidString.lowercased())"
        let unit = SavedUnit(
            id: id,
            friendlyName: cleanName.isEmpty ? "Remote Quack" : cleanName,
            bonjourServiceName: nil,
            remoteURLString: sanitizedURL.absoluteString,
            lastKnownEndpointURLString: nil,
            linkedAlbums: [],
            lastConnectedAt: Date(),
            homeGroup: homeGroup
        )
        if let bearerToken {
            let trimmed = bearerToken.trimmingCharacters(in: .whitespacesAndNewlines)
            if !trimmed.isEmpty {
                try saveBearerToken(trimmed, for: unit.id)
            }
        }
        savedUnits.append(unit)
        persist()
        return unit
    }

    public func updateUnitMetadata(unitId: String, friendlyName: String? = nil, version: String? = nil, palette: QuackPaletteID? = nil) {
        guard let index = savedUnits.firstIndex(where: { $0.id == unitId }) else { return }
        var changed = false
        if let friendlyName, !friendlyName.isEmpty, savedUnits[index].friendlyName != friendlyName {
            savedUnits[index].friendlyName = friendlyName
            changed = true
        }
        if let version, !version.isEmpty, savedUnits[index].lastKnownVersion != version {
            savedUnits[index].lastKnownVersion = version
            changed = true
        }
        if let palette, savedUnits[index].lastKnownPalette != palette {
            savedUnits[index].lastKnownPalette = palette
            changed = true
        }
        if changed {
            savedUnits[index].lastConnectedAt = Date()
            persist()
        }
    }

    public func setHomeGroup(_ group: HomeGroup, for unitId: String) {
        guard let index = savedUnits.firstIndex(where: { $0.id == unitId }) else { return }
        savedUnits[index].homeGroup = group
        persist()
    }

    public func updateCalendarSync(
        unitId: String,
        enabled: Bool,
        calendarIds: [String],
        shareWithLinked: Bool? = nil,
        sourceLabel: String? = nil
    ) {
        guard let index = savedUnits.firstIndex(where: { $0.id == unitId }) else { return }
        savedUnits[index].calendarSyncEnabled = enabled
        savedUnits[index].syncedCalendarIds = calendarIds
        if let shareWithLinked {
            savedUnits[index].shareCalendarWithLinked = shareWithLinked
        }
        if let sourceLabel, !sourceLabel.isEmpty {
            savedUnits[index].calendarSourceLabel = sourceLabel
        }
        persist()
    }

    public func linkAlbum(_ album: LinkedAlbum, to unitId: String) {
        guard let index = savedUnits.firstIndex(where: { $0.id == unitId }) else { return }
        if let existing = savedUnits[index].linkedAlbums.firstIndex(where: { $0.id == album.id }) {
            savedUnits[index].linkedAlbums[existing] = album
        } else {
            savedUnits[index].linkedAlbums.append(album)
        }
        persist()
    }

    public func updateAlbumSyncStats(
        unitId: String,
        albumId: String,
        syncedCount: Int,
        syncedAt: Date = Date()
    ) {
        guard let unitIdx = savedUnits.firstIndex(where: { $0.id == unitId }),
              let albumIdx = savedUnits[unitIdx].linkedAlbums.firstIndex(where: { $0.id == albumId }) else {
            return
        }
        savedUnits[unitIdx].linkedAlbums[albumIdx].syncedCount = syncedCount
        savedUnits[unitIdx].linkedAlbums[albumIdx].lastSyncedAt = syncedAt
        persist()
    }

    public func removeAlbum(albumId: String, from unitId: String) {
        guard let index = savedUnits.firstIndex(where: { $0.id == unitId }) else { return }
        savedUnits[index].linkedAlbums.removeAll { $0.id == albumId || $0.companionAlbumId == albumId }
        persist()
    }

    public func removeUnit(id unitId: String) {
        savedUnits.removeAll { $0.id == unitId }
        clearToken(for: unitId)
        if activeUnitId == unitId {
            activeUnitId = nil
        }
        persist()
    }

    public func clearActiveUnit() {
        activeUnitId = nil
    }

    /// Resolves the pinned authenticated endpoint origin for a paired unit.
    ///
    /// Security invariant: credentials are bound strictly to the origin established during
    /// pairing (or explicit HTTPS remote configuration). Unauthenticated Bonjour probes can
    /// NEVER redirect a saved bearer token onto a different IP/port or downgrade an HTTPS
    /// remote unit to cleartext HTTP.
    public func resolveConnectionURL(for unit: SavedUnit, discovered: [DiscoveredUnit]) -> URL? {
        if let remote = unit.remoteURL {
            return remote
        }
        return unit.lastKnownEndpointURL
    }

    public func isOnline(_ unit: SavedUnit, discovered: [DiscoveredUnit]) -> Bool {
        // Remote-only HTTPS units never derive online presence from unauthenticated LAN Bonjour.
        guard unit.remoteURL == nil, let pinnedLocal = unit.lastKnownEndpointURL else {
            return false
        }
        return discovered.contains { item in
            Self.strictlyMatches(unit, discovered: item) && item.baseURL == pinnedLocal
        }
    }

    public func refreshDiscoveredMatch(_ discovered: [DiscoveredUnit]) {
        var changed = false
        for item in discovered {
            guard let discoveredURL = item.baseURL else { continue }
            // Refresh passive metadata ONLY when the advertisement matches BOTH identity AND
            // the pinned LAN origin established at pairing time. Never rewrite credentials'
            // target origin from an unauthenticated Bonjour probe.
            if let index = savedUnits.firstIndex(where: {
                Self.strictlyMatches($0, discovered: item)
                    && $0.remoteURLString == nil
                    && $0.lastKnownEndpointURL == discoveredURL
            }) {
                if item.probedInfo?.unitId == savedUnits[index].id {
                    if savedUnits[index].friendlyName != item.displayName {
                        savedUnits[index].friendlyName = item.displayName
                        changed = true
                    }
                    if let version = item.firmwareVersion, savedUnits[index].lastKnownVersion != version {
                        savedUnits[index].lastKnownVersion = version
                        changed = true
                    }
                }
            }
        }
        if changed {
            persist()
        }
    }

    private func matchingUnitId(forEndpointURL url: URL) -> String? {
        let candidate = url.absoluteString
        return savedUnits.first {
            $0.lastKnownEndpointURLString == candidate || $0.remoteURLString == candidate
        }?.id
    }

    private func load() {
        if let data = defaults.data(forKey: savedUnitsDefaultsKey),
           let decoded = try? JSONDecoder().decode([SavedUnit].self, from: data) {
            savedUnits = decoded
        }
        activeUnitId = defaults.string(forKey: activeUnitDefaultsKey)
        if let activeUnitId, !savedUnits.contains(where: { $0.id == activeUnitId }) {
            self.activeUnitId = nil
        }
    }

    private func persist() {
        if let data = try? JSONEncoder().encode(savedUnits) {
            defaults.set(data, forKey: savedUnitsDefaultsKey)
        }
    }
}
