// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Foundation
import Observation
#if canImport(UIKit)
import UIKit
#endif

/// Persisted flock unit registry backed by `UserDefaults` + Keychain Bearer tokens.
@MainActor
@Observable
public final class UnitStore {
    private var customMemberName: String?

    public var memberDeviceName: String {
        get {
            if let customMemberName { return customMemberName }
            #if canImport(UIKit)
            return Self.cleanName(UIDevice.current.name) ?? "iPhone"
            #else
            return "iPhone"
            #endif
        }
        set {
            customMemberName = Self.cleanName(newValue)
            defaults.set(customMemberName, forKey: QuackSharedContainer.memberDeviceNameDefaultsKey)
        }
    }

    private static func cleanName(_ value: String?) -> String? {
        guard let value else { return nil }
        var name = String(value.trimmingCharacters(in: .whitespacesAndNewlines).prefix(48))
        while name.unicodeScalars.count > 48 { name.removeLast() }
        name = name.trimmingCharacters(in: .whitespacesAndNewlines)
        return name.isEmpty ? nil : name
    }

    public private(set) var savedUnits: [SavedUnit] = []
    public private(set) var homes: [QuackHome] = [QuackHome.makeDefault()]
    public private(set) var activeRouteByUnitId: [String: UnitRoute] = [:]
    public var activeHomeId: String = QuackHome.defaultHomeId {
        didSet {
            defaults.set(activeHomeId, forKey: activeHomeDefaultsKey)
        }
    }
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
    private let savedUnitsDefaultsKey = QuackSharedContainer.savedUnitsDefaultsKey
    private let savedHomesDefaultsKey = QuackSharedContainer.savedHomesDefaultsKey
    private let activeHomeDefaultsKey = QuackSharedContainer.activeHomeDefaultsKey
    private let activeUnitDefaultsKey = QuackSharedContainer.activeUnitDefaultsKey
    private let lastShareUnitDefaultsKey = QuackSharedContainer.lastShareUnitDefaultsKey
    public private(set) var tokenVersion: Int = 0
    /// In-memory cache of loaded Keychain bearer tokens so SwiftUI body evaluation
    /// never performs synchronous `SecItemCopyMatching` IPC on the main thread.
    @ObservationIgnored private var tokenCache: [String: String?] = [:]

    public init(
        defaults: UserDefaults? = nil,
        legacyDefaults: UserDefaults? = nil,
        tokenStore: any TokenStoreProtocol = KeychainTokenStore.shared,
        preloadUnits: [SavedUnit]? = nil,
        preloadHomes: [QuackHome]? = nil
    ) {
        let resolvedDefaults = defaults ?? QuackSharedContainer.sharedUserDefaults()
        let migrationSource = legacyDefaults ?? (defaults == nil ? UserDefaults.standard : nil)
        if let migrationSource {
            QuackSharedContainer.migrateDefaultsIfNeeded(from: migrationSource, to: resolvedDefaults)
        }
        self.defaults = resolvedDefaults
        self.tokenStore = tokenStore
        self.customMemberName = Self.cleanName(resolvedDefaults.string(forKey: QuackSharedContainer.memberDeviceNameDefaultsKey))
        if let preloadUnits {
            self.savedUnits = preloadUnits
            if let preloadHomes, !preloadHomes.isEmpty {
                self.homes = preloadHomes
            }
            reconcileHomesAndUnits(persistIfChanged: false)
        } else {
            load()
        }
    }

    public var activeHome: QuackHome {
        homes.first { $0.id == activeHomeId } ?? homes.first ?? QuackHome.makeDefault()
    }

    public var activeHomeUnits: [SavedUnit] {
        units(in: activeHome.id)
    }

    public func units(in homeId: String) -> [SavedUnit] {
        savedUnits.filter { $0.homeId == homeId }
    }

    public func home(id homeId: String) -> QuackHome? {
        homes.first { $0.id == homeId }
    }

    public func home(for unit: SavedUnit) -> QuackHome {
        home(id: unit.homeId) ?? activeHome
    }

    @discardableResult
    public func createHome(name: String, defaults homeDefaults: HomeDefaults = HomeDefaults()) -> QuackHome {
        let trimmed = name.trimmingCharacters(in: .whitespacesAndNewlines)
        let effectiveName = trimmed.isEmpty ? "Home \(homes.count + 1)" : trimmed
        let created = QuackHome(name: effectiveName, defaults: homeDefaults)
        homes.append(created)
        persistHomes()
        return created
    }

    public func renameHome(id homeId: String, name: String) {
        let trimmed = name.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty,
              let idx = homes.firstIndex(where: { $0.id == homeId }) else { return }
        homes[idx].name = trimmed
        persistHomes()
    }

    public func updateHomeDefaults(homeId: String, defaults homeDefaults: HomeDefaults) {
        guard let idx = homes.firstIndex(where: { $0.id == homeId }) else { return }
        homes[idx].defaults = homeDefaults
        persistHomes()
    }

    @discardableResult
    public func deleteHome(id homeId: String) -> Bool {
        guard homes.count > 1,
              let removeIdx = homes.firstIndex(where: { $0.id == homeId }) else {
            return false
        }
        homes.remove(at: removeIdx)
        let fallback = homes.first ?? QuackHome.makeDefault()
        if homes.isEmpty {
            homes = [fallback]
        }
        var unitsChanged = false
        for i in savedUnits.indices where savedUnits[i].homeId == homeId {
            savedUnits[i].homeId = fallback.id
            savedUnits[i].homeGroup = fallback.id == QuackHome.legacyLinkedHomeId ? .linkedHome : .myHome
            unitsChanged = true
        }
        if activeHomeId == homeId {
            activeHomeId = fallback.id
        }
        persistHomes()
        if unitsChanged {
            persist()
        }
        return true
    }

    public func assignUnit(_ unitId: String, toHome homeId: String) {
        guard homes.contains(where: { $0.id == homeId }),
              let idx = savedUnits.firstIndex(where: { $0.id == unitId }) else { return }
        savedUnits[idx].homeId = homeId
        savedUnits[idx].homeGroup = homeId == QuackHome.legacyLinkedHomeId ? .linkedHome : .myHome
        persist()
    }

    private func ensureLegacyLinkedHomeIfNeeded() {
        if !homes.contains(where: { $0.id == QuackHome.legacyLinkedHomeId }) {
            homes.append(QuackHome.makeLegacyLinked())
            persistHomes()
        }
    }

    public var activeUnit: SavedUnit? {
        guard let activeUnitId else { return nil }
        return savedUnits.first { $0.id == activeUnitId }
    }

    public func token(for unitId: String) -> String? {
        _ = tokenVersion
        if let cached = tokenCache[unitId] {
            return cached
        }
        let loaded = tokenStore.loadToken(for: unitId)
        tokenCache[unitId] = loaded
        return loaded
    }

    public func hasToken(for unitId: String) -> Bool {
        token(for: unitId) != nil
    }

    public func saveBearerToken(_ token: String, for unitId: String) throws {
        try tokenStore.saveToken(token, for: unitId)
        tokenCache[unitId] = token
        tokenVersion &+= 1
    }

    public func clearToken(for unitId: String) {
        tokenStore.deleteToken(for: unitId)
        tokenCache[unitId] = .some(nil)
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
        // Match when BOTH identity and a pinned/authenticated route match (normalized across
        // trailing slashes and server-learned `.local`/LAN routes so DHCP renewals do not
        // spuriously prompt re-pairing while unauthenticated spoofed IPs still fail closed).
        return savedUnits.first { saved in
            Self.strictlyMatches(saved, discovered: discovered)
                && (saved.matchesRouteURL(discoveredURL)
                    || (discovered.txtHostURL.map { saved.matchesRouteURL($0) } ?? false))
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
        homeGroup: HomeGroup? = nil,
        homeId: String? = nil
    ) throws -> SavedUnit {
        let hasAuthoritativeUnitId = unitId?.isEmpty == false
        let resolvedId = (hasAuthoritativeUnitId ? unitId : nil)
            ?? bonjourServiceName
            ?? matchingUnitId(forEndpointURL: endpointURL)
            ?? UUID().uuidString

        let isHTTPSRemote = endpointURL.scheme?.lowercased() == "https"
        let normalizedEndpoint = UnitRoute.normalize(endpointURL.absoluteString)
        let newRoute = UnitRoute(
            urlString: normalizedEndpoint,
            kind: UnitRouteKind.classify(url: endpointURL),
            isLearned: false,
            lastSuccessAt: Date()
        )
        let matchingIndices = savedUnits.indices.filter { idx in
            let existing = savedUnits[idx]
            return existing.id == resolvedId ||
                (bonjourServiceName != nil && existing.bonjourServiceName == bonjourServiceName) ||
                existing.lastKnownEndpointURLString == endpointURL.absoluteString ||
                existing.remoteURLString == endpointURL.absoluteString ||
                existing.routes.contains { $0.urlString == normalizedEndpoint }
        }

        let unit: SavedUnit
        if let primaryIndex = matchingIndices.first {
            let existing = savedUnits[primaryIndex]
            let targetId = hasAuthoritativeUnitId ? resolvedId : existing.id
            var mergedRoutes = existing.routes
            var mergedAlbums = existing.linkedAlbums
            var mergedRemote = isHTTPSRemote ? endpointURL.absoluteString : existing.remoteURLString
            var mergedLastKnown = isHTTPSRemote ? existing.lastKnownEndpointURLString : endpointURL.absoluteString
            let mergedHTTPSOnly = isHTTPSRemote ? existing.pairedOverHTTPSOnly : false

            for extraIdx in matchingIndices.dropFirst() {
                let extra = savedUnits[extraIdx]
                for route in extra.routes {
                    Self.upsertRoute(route, into: &mergedRoutes, preserveExplicit: true)
                }
                for album in extra.linkedAlbums where !mergedAlbums.contains(where: { $0.id == album.id }) {
                    mergedAlbums.append(album)
                }
                if mergedRemote == nil { mergedRemote = extra.remoteURLString }
                if mergedLastKnown == nil { mergedLastKnown = extra.lastKnownEndpointURLString }
            }
            Self.upsertRoute(newRoute, into: &mergedRoutes, preserveExplicit: false)

            let resolvedHomeId: String
            let resolvedHomeGroup: HomeGroup
            if let explicitHomeId = homeId, homes.contains(where: { $0.id == explicitHomeId }) {
                resolvedHomeId = explicitHomeId
                resolvedHomeGroup = explicitHomeId == QuackHome.legacyLinkedHomeId ? .linkedHome : .myHome
            } else if let explicitGroup = homeGroup {
                resolvedHomeGroup = explicitGroup
                if explicitGroup == .linkedHome {
                    ensureLegacyLinkedHomeIfNeeded()
                    resolvedHomeId = QuackHome.legacyLinkedHomeId
                } else {
                    resolvedHomeId = existing.homeId == QuackHome.legacyLinkedHomeId ? activeHome.id : existing.homeId
                }
            } else {
                resolvedHomeId = existing.homeId
                resolvedHomeGroup = existing.homeGroup
            }

            let updated = SavedUnit(
                id: targetId,
                friendlyName: friendlyName.isEmpty ? existing.friendlyName : friendlyName,
                bonjourServiceName: bonjourServiceName ?? existing.bonjourServiceName,
                remoteURLString: mergedRemote,
                lastKnownEndpointURLString: mergedLastKnown,
                routes: mergedRoutes,
                pairedOverHTTPSOnly: mergedHTTPSOnly,
                linkedAlbums: mergedAlbums,
                lastConnectedAt: Date(),
                homeGroup: resolvedHomeGroup,
                homeId: resolvedHomeId,
                calendarSyncEnabled: existing.calendarSyncEnabled,
                syncedCalendarIds: existing.syncedCalendarIds,
                shareCalendarWithLinked: existing.shareCalendarWithLinked,
                calendarSourceLabel: existing.calendarSourceLabel,
                lastKnownVersion: (firmwareVersion?.isEmpty == false ? firmwareVersion : nil) ?? existing.lastKnownVersion,
                lastKnownPalette: existing.lastKnownPalette
            )

            // Clean up any migrated old ID or duplicate records so re-pairing never leaves stale entries.
            var staleIds: [String] = []
            if existing.id != targetId {
                staleIds.append(existing.id)
            }
            for extraIdx in matchingIndices.dropFirst().reversed() {
                let extraId = savedUnits[extraIdx].id
                if extraId != targetId {
                    staleIds.append(extraId)
                }
                savedUnits.remove(at: extraIdx)
            }
            savedUnits[primaryIndex] = updated
            for staleId in staleIds {
                activeRouteByUnitId.removeValue(forKey: staleId)
                clearToken(for: staleId)
                if activeUnitId == staleId {
                    activeUnitId = targetId
                }
            }
            unit = updated
        } else {
            let resolvedHomeId: String
            let resolvedHomeGroup: HomeGroup
            if let explicitHomeId = homeId, homes.contains(where: { $0.id == explicitHomeId }) {
                resolvedHomeId = explicitHomeId
                resolvedHomeGroup = explicitHomeId == QuackHome.legacyLinkedHomeId ? .linkedHome : .myHome
            } else if let explicitGroup = homeGroup {
                resolvedHomeGroup = explicitGroup
                if explicitGroup == .linkedHome {
                    ensureLegacyLinkedHomeIfNeeded()
                    resolvedHomeId = QuackHome.legacyLinkedHomeId
                } else {
                    resolvedHomeId = activeHome.id
                }
            } else {
                resolvedHomeId = activeHome.id
                resolvedHomeGroup = resolvedHomeId == QuackHome.legacyLinkedHomeId ? .linkedHome : .myHome
            }

            unit = SavedUnit(
                id: resolvedId,
                friendlyName: friendlyName.isEmpty ? "Quack Display" : friendlyName,
                bonjourServiceName: bonjourServiceName,
                remoteURLString: isHTTPSRemote ? endpointURL.absoluteString : nil,
                lastKnownEndpointURLString: isHTTPSRemote ? nil : endpointURL.absoluteString,
                routes: [newRoute],
                pairedOverHTTPSOnly: isHTTPSRemote,
                linkedAlbums: [],
                lastConnectedAt: Date(),
                homeGroup: resolvedHomeGroup,
                homeId: resolvedHomeId,
                lastKnownVersion: firmwareVersion
            )
            savedUnits.append(unit)
        }

        activeRouteByUnitId[unit.id] = newRoute
        try saveBearerToken(bearerToken, for: unit.id)
        persist()
        return unit
    }

    @discardableResult
    public func addRemoteUnit(
        friendlyName: String,
        remoteURL: URL,
        bearerToken: String?,
        homeGroup: HomeGroup = .linkedHome,
        homeId: String? = nil
    ) throws -> SavedUnit {
        guard let sanitizedURL = Self.sanitizeRemoteURL(remoteURL.absoluteString) else {
            throw QuackAPIError.invalidEndpoint
        }
        let cleanName = friendlyName.trimmingCharacters(in: .whitespacesAndNewlines)
        let id = "remote-\(UUID().uuidString.lowercased())"
        let resolvedHomeId: String
        let resolvedHomeGroup: HomeGroup
        if let explicitHomeId = homeId, homes.contains(where: { $0.id == explicitHomeId }) {
            resolvedHomeId = explicitHomeId
            resolvedHomeGroup = explicitHomeId == QuackHome.legacyLinkedHomeId ? .linkedHome : .myHome
        } else if homeGroup == .linkedHome {
            ensureLegacyLinkedHomeIfNeeded()
            resolvedHomeId = QuackHome.legacyLinkedHomeId
            resolvedHomeGroup = .linkedHome
        } else {
            resolvedHomeId = activeHome.id
            resolvedHomeGroup = .myHome
        }
        let unit = SavedUnit(
            id: id,
            friendlyName: cleanName.isEmpty ? "Remote Quack" : cleanName,
            bonjourServiceName: nil,
            remoteURLString: sanitizedURL.absoluteString,
            lastKnownEndpointURLString: nil,
            linkedAlbums: [],
            lastConnectedAt: Date(),
            homeGroup: resolvedHomeGroup,
            homeId: resolvedHomeId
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
        if group == .linkedHome {
            ensureLegacyLinkedHomeIfNeeded()
            savedUnits[index].homeId = QuackHome.legacyLinkedHomeId
        } else {
            let primaryId = homes.first(where: { $0.id != QuackHome.legacyLinkedHomeId })?.id ?? QuackHome.defaultHomeId
            savedUnits[index].homeId = primaryId
        }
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
        activeRouteByUnitId.removeValue(forKey: unitId)
        clearToken(for: unitId)
        if activeUnitId == unitId {
            activeUnitId = nil
        }
        if defaults.string(forKey: lastShareUnitDefaultsKey) == unitId {
            defaults.removeObject(forKey: lastShareUnitDefaultsKey)
        }
        persist()
    }

    public func clearActiveUnit() {
        activeUnitId = nil
    }

    /// Merges server-advertised direct endpoints (`lan`, `tailnet`) learned from an authenticated
    /// `/api/info` or `/api/state` response onto the unified `SavedUnit` (t3code `mergeLearnedRoutes`).
    ///
    /// Security invariants:
    /// - Never learns loopback hosts (`localhost`, `127.x.x.x`, `::1`).
    /// - Never adds cleartext `http://` routes onto an HTTPS-only paired unit.
    /// - Preserves explicit user-paired routes and sorts LAN -> Tailscale -> HTTPS.
    /// Atomically migrates a legacy non-UUID `SavedUnit` (paired before server UUIDs were stored)
    /// to its server-verified `unit_id` after an authenticated `/api/state` response succeeds,
    /// preserving Keychain bearer tokens, HTTPS-only policy, linked albums, routes, and active selection.
    @discardableResult
    public func migrateVerifiedUnitId(from oldId: String, to verifiedUnitId: String) -> SavedUnit? {
        let trimmedNew = verifiedUnitId.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmedNew.isEmpty,
              oldId != trimmedNew,
              let oldIndex = savedUnits.firstIndex(where: { $0.id == oldId }) else {
            return savedUnits.first(where: { $0.id == trimmedNew || $0.id == oldId })
        }

        let oldUnit = savedUnits[oldIndex]
        let targetExisting = savedUnits.first(where: { $0.id == trimmedNew })
        let targetAlreadyHasToken = targetExisting != nil && hasToken(for: trimmedNew)

        // Never overwrite an existing canonical UUID's credential, and never weaken an
        // adopted HTTPS-only token onto cleartext HTTP routes.
        let adoptedOldToken: Bool
        if targetAlreadyHasToken {
            adoptedOldToken = false
        } else if let existingToken = token(for: oldId) {
            do {
                try saveBearerToken(existingToken, for: trimmedNew)
                adoptedOldToken = true
            } catch {
                return nil
            }
        } else {
            adoptedOldToken = false
        }

        let mergedHTTPSOnly: Bool
        if let targetExisting, targetAlreadyHasToken {
            mergedHTTPSOnly = targetExisting.pairedOverHTTPSOnly
        } else if adoptedOldToken {
            mergedHTTPSOnly = oldUnit.pairedOverHTTPSOnly
        } else {
            mergedHTTPSOnly = (targetExisting?.pairedOverHTTPSOnly ?? oldUnit.pairedOverHTTPSOnly)
        }

        var mergedRoutes = targetExisting?.routes ?? []
        for route in oldUnit.routes {
            Self.upsertRoute(route, into: &mergedRoutes, preserveExplicit: true)
        }
        if mergedHTTPSOnly {
            mergedRoutes = mergedRoutes.filter(\.isHTTPS)
        }
        var mergedAlbums = targetExisting?.linkedAlbums ?? []
        for album in oldUnit.linkedAlbums where !mergedAlbums.contains(where: { $0.id == album.id }) {
            mergedAlbums.append(album)
        }
        let mergedLastKnown = mergedHTTPSOnly
            ? nil
            : (targetExisting?.lastKnownEndpointURLString ?? oldUnit.lastKnownEndpointURLString)

        let merged = SavedUnit(
            id: trimmedNew,
            friendlyName: targetExisting?.friendlyName.isEmpty == false ? targetExisting!.friendlyName : oldUnit.friendlyName,
            bonjourServiceName: targetExisting?.bonjourServiceName ?? oldUnit.bonjourServiceName,
            remoteURLString: targetExisting?.remoteURLString ?? oldUnit.remoteURLString,
            lastKnownEndpointURLString: mergedLastKnown,
            routes: mergedRoutes,
            pairedOverHTTPSOnly: mergedHTTPSOnly,
            linkedAlbums: mergedAlbums,
            lastConnectedAt: max(targetExisting?.lastConnectedAt ?? .distantPast, oldUnit.lastConnectedAt ?? Date()),
            homeGroup: targetExisting?.homeGroup ?? oldUnit.homeGroup,
            homeId: targetExisting?.homeId ?? oldUnit.homeId,
            calendarSyncEnabled: (targetExisting?.calendarSyncEnabled ?? false) || oldUnit.calendarSyncEnabled,
            syncedCalendarIds: targetExisting?.syncedCalendarIds.isEmpty == false ? targetExisting!.syncedCalendarIds : oldUnit.syncedCalendarIds,
            shareCalendarWithLinked: (targetExisting?.shareCalendarWithLinked ?? false) || oldUnit.shareCalendarWithLinked,
            calendarSourceLabel: targetExisting?.calendarSourceLabel ?? oldUnit.calendarSourceLabel,
            lastKnownVersion: targetExisting?.lastKnownVersion ?? oldUnit.lastKnownVersion,
            lastKnownPalette: targetExisting?.lastKnownPalette ?? oldUnit.lastKnownPalette
        )

        if let existingIdx = savedUnits.firstIndex(where: { $0.id == trimmedNew }) {
            savedUnits[existingIdx] = merged
            savedUnits.removeAll { $0.id == oldId }
        } else {
            savedUnits[oldIndex] = merged
        }

        if let oldActiveRoute = activeRouteByUnitId.removeValue(forKey: oldId),
           activeRouteByUnitId[trimmedNew] == nil,
           (!mergedHTTPSOnly || oldActiveRoute.isHTTPS) {
            activeRouteByUnitId[trimmedNew] = oldActiveRoute
        }
        if activeUnitId == oldId {
            activeUnitId = trimmedNew
        }
        if defaults.string(forKey: lastShareUnitDefaultsKey) == oldId {
            defaults.set(trimmedNew, forKey: lastShareUnitDefaultsKey)
        }
        // Persist the migrated unit record BEFORE deleting the legacy Keychain entry so a crash
        // between steps never strands a saved record without a token.
        persist()
        clearToken(for: oldId)
        return merged
    }

    public func mergeLearnedRoutes(for unitId: String, reported: [DirectEndpointSummary]) {
        guard !reported.isEmpty,
              let index = savedUnits.firstIndex(where: { $0.id == unitId }) else { return }

        let allowPlainHTTP = !savedUnits[index].pairedOverHTTPSOnly
        var routes = savedUnits[index].routes
        var changed = false

        for endpoint in reported {
            let trimmed = endpoint.url.trimmingCharacters(in: .whitespacesAndNewlines)
            guard let url = URL(string: trimmed),
                  let scheme = url.scheme?.lowercased(),
                  scheme == "http" || scheme == "https",
                  let host = url.host?.lowercased(),
                  !host.isEmpty,
                  !Self.isLoopbackHost(host) else {
                continue
            }
            if scheme == "http" && !allowPlainHTTP {
                continue
            }
            if scheme == "https" && Self.sanitizeRemoteURL(trimmed) == nil {
                continue
            }
            let kind = UnitRouteKind.classify(url: url, hintedKind: endpoint.kind.lowercased())
            let candidate = UnitRoute(
                urlString: UnitRoute.normalize(trimmed),
                kind: kind,
                isLearned: true
            )
            if Self.upsertRoute(candidate, into: &routes, preserveExplicit: true) {
                changed = true
            }
            if scheme == "http" && allowPlainHTTP && kind == .lan && !host.hasSuffix(".local") {
                if savedUnits[index].lastKnownEndpointURLString.map(UnitRoute.normalize) != candidate.urlString {
                    savedUnits[index].lastKnownEndpointURLString = candidate.urlString
                    changed = true
                }
            }
            if scheme == "https" && savedUnits[index].remoteURLString == nil {
                savedUnits[index].remoteURLString = candidate.urlString
                changed = true
            }
        }

        if changed {
            savedUnits[index].routes = routes
            persist()
        }
    }

    /// Attaches an explicit HTTPS remote / Tailscale route onto an existing display (preventing duplicates).
    public func attachRemoteRoute(to unitId: String, remoteURL: URL) throws {
        guard let sanitized = Self.sanitizeRemoteURL(remoteURL.absoluteString),
              let index = savedUnits.firstIndex(where: { $0.id == unitId }) else {
            throw QuackAPIError.invalidEndpoint
        }
        let route = UnitRoute(
            urlString: UnitRoute.normalize(sanitized.absoluteString),
            kind: UnitRouteKind.classify(url: sanitized),
            isLearned: false
        )
        Self.upsertRoute(route, into: &savedUnits[index].routes, preserveExplicit: false)
        savedUnits[index].remoteURLString = route.urlString
        persist()
    }

    public func activeRoute(for unitId: String) -> UnitRoute? {
        activeRouteByUnitId[unitId]
    }

    /// Records the winning route and RTT after a successful authenticated response.
    public func recordRouteSuccess(for unitId: String, url: URL, latencyMs: Int?) {
        let normalized = UnitRoute.normalize(url.absoluteString)
        guard let index = savedUnits.firstIndex(where: { $0.id == unitId }) else { return }

        let now = Date()
        if let routeIdx = savedUnits[index].routes.firstIndex(where: { $0.urlString == normalized }) {
            savedUnits[index].routes[routeIdx].lastLatencyMs = latencyMs
            savedUnits[index].routes[routeIdx].lastSuccessAt = now
            activeRouteByUnitId[unitId] = savedUnits[index].routes[routeIdx]
        } else {
            let route = UnitRoute(
                urlString: normalized,
                kind: UnitRouteKind.classify(url: url),
                isLearned: false,
                lastLatencyMs: latencyMs,
                lastSuccessAt: now
            )
            if !savedUnits[index].pairedOverHTTPSOnly || route.isHTTPS {
                Self.upsertRoute(route, into: &savedUnits[index].routes, preserveExplicit: true)
                activeRouteByUnitId[unitId] = route
            }
        }
    }

    /// Returns candidate routes ordered for responsive racing: sticky winner first (when valid),
    /// then LAN -> Tailscale HTTPS -> Remote HTTPS. Never downgrades HTTPS-only units to HTTP.
    public func orderedCandidateRoutes(for unit: SavedUnit) -> [UnitRoute] {
        var candidates = unit.usableRoutes
        if let active = activeRouteByUnitId[unit.id],
           let idx = candidates.firstIndex(where: { $0.urlString == active.urlString }) {
            let winning = candidates.remove(at: idx)
            candidates.insert(winning, at: 0)
        }
        return candidates
    }

    /// Resolves the best pinned authenticated endpoint origin for a paired unit.
    ///
    /// Security invariant: credentials are bound strictly to paired or server-verified origins.
    /// Unauthenticated Bonjour probes can NEVER redirect a saved bearer token onto a different
    /// IP/port or downgrade an HTTPS-only remote unit to cleartext HTTP.
    public func resolveConnectionURL(for unit: SavedUnit, discovered: [DiscoveredUnit]) -> URL? {
        if unit.pairedOverHTTPSOnly {
            if let active = activeRouteByUnitId[unit.id], active.isHTTPS, let url = active.url {
                return url
            }
            return unit.remoteURL ?? unit.usableRoutes.first(where: \.isHTTPS)?.url
        }
        if let active = activeRouteByUnitId[unit.id], let url = active.url {
            return url
        }
        if let lan = unit.lastKnownEndpointURL {
            return lan
        }
        if let remote = unit.remoteURL {
            return remote
        }
        return unit.usableRoutes.first?.url
    }

    public func isOnline(_ unit: SavedUnit, discovered: [DiscoveredUnit]) -> Bool {
        if activeRouteByUnitId[unit.id]?.lastSuccessAt != nil {
            return true
        }
        // Remote-only HTTPS units never derive online presence from unauthenticated LAN Bonjour.
        guard !unit.pairedOverHTTPSOnly else {
            return false
        }
        return discovered.contains { item in
            guard Self.strictlyMatches(unit, discovered: item),
                  let baseURL = item.baseURL else {
                return false
            }
            return unit.matchesRouteURL(baseURL)
                || (item.txtHostURL.map { unit.matchesRouteURL($0) } ?? false)
        }
    }

    @discardableResult
    private nonisolated static func upsertRoute(
        _ route: UnitRoute,
        into routes: inout [UnitRoute],
        preserveExplicit: Bool = false
    ) -> Bool {
        if let idx = routes.firstIndex(where: { $0.urlString == route.urlString }) {
            let existing = routes[idx]
            if preserveExplicit && !existing.isLearned && route.isLearned {
                return false
            }
            let merged = UnitRoute(
                urlString: route.urlString,
                kind: route.kind,
                isLearned: existing.isLearned && route.isLearned,
                lastLatencyMs: route.lastLatencyMs ?? existing.lastLatencyMs,
                lastSuccessAt: route.lastSuccessAt ?? existing.lastSuccessAt
            )
            if merged != existing {
                routes[idx] = merged
                sortRoutes(&routes)
                return true
            }
            return false
        }
        routes.append(route)
        sortRoutes(&routes)
        return true
    }

    private nonisolated static func sortRoutes(_ routes: inout [UnitRoute]) {
        routes.sort { lhs, rhs in
            if lhs.kind.priorityRank != rhs.kind.priorityRank {
                return lhs.kind.priorityRank < rhs.kind.priorityRank
            }
            if lhs.isLearned != rhs.isLearned {
                return !lhs.isLearned
            }
            return lhs.urlString < rhs.urlString
        }
    }

    private nonisolated static func isLoopbackHost(_ host: String) -> Bool {
        let lower = host.lowercased().trimmingCharacters(in: CharacterSet(charactersIn: "[]"))
        return lower == "localhost"
            || lower == "::1"
            || lower == "127.0.0.1"
            || lower.hasPrefix("127.")
    }

    public func refreshDiscoveredMatch(_ discovered: [DiscoveredUnit]) {
        var changed = false
        for item in discovered {
            guard let discoveredURL = item.baseURL else { continue }
            // Refresh passive metadata ONLY when the advertisement matches BOTH identity AND
            // the pinned LAN origin established at pairing time. Never rewrite credentials'
            // target origin from an unauthenticated Bonjour probe.
            if let index = savedUnits.firstIndex(where: { saved in
                Self.strictlyMatches(saved, discovered: item)
                    && saved.remoteURLString == nil
                    && (saved.matchesRouteURL(discoveredURL)
                        || (item.txtHostURL.map { saved.matchesRouteURL($0) } ?? false))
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
        if let data = defaults.data(forKey: savedHomesDefaultsKey),
           let decodedHomes = try? JSONDecoder().decode([QuackHome].self, from: data),
           !decodedHomes.isEmpty {
            homes = decodedHomes
        } else {
            homes = [QuackHome.makeDefault()]
        }
        if let storedHomeId = defaults.string(forKey: activeHomeDefaultsKey), !storedHomeId.isEmpty {
            activeHomeId = storedHomeId
        }
        reconcileHomesAndUnits(persistIfChanged: true)
        activeUnitId = defaults.string(forKey: activeUnitDefaultsKey)
        if let activeUnitId, !savedUnits.contains(where: { $0.id == activeUnitId }) {
            self.activeUnitId = nil
        }
    }

    /// Ensures at least one Home exists, migrates any legacy `.linkedHome` units into a
    /// dedicated `"Linked Home"` entity, repairs orphaned `homeId` references, and ensures
    /// `activeHomeId` points to an existing Home.
    private func reconcileHomesAndUnits(persistIfChanged: Bool) {
        var homesChanged = false
        var unitsChanged = false

        if homes.isEmpty {
            homes = [QuackHome.makeDefault()]
            homesChanged = true
        }
        if savedUnits.contains(where: { $0.homeId == QuackHome.legacyLinkedHomeId || $0.homeGroup == .linkedHome }),
           !homes.contains(where: { $0.id == QuackHome.legacyLinkedHomeId }) {
            homes.append(QuackHome.makeLegacyLinked())
            homesChanged = true
        }
        let validIds = Set(homes.map(\.id))
        let fallbackHomeId = homes.first?.id ?? QuackHome.defaultHomeId
        for idx in savedUnits.indices {
            if !validIds.contains(savedUnits[idx].homeId) {
                savedUnits[idx].homeId = savedUnits[idx].homeGroup == .linkedHome && validIds.contains(QuackHome.legacyLinkedHomeId)
                    ? QuackHome.legacyLinkedHomeId
                    : fallbackHomeId
                unitsChanged = true
            }
        }
        if !validIds.contains(activeHomeId) {
            activeHomeId = fallbackHomeId
        }
        if persistIfChanged {
            if homesChanged || defaults.data(forKey: savedHomesDefaultsKey) == nil {
                persistHomes()
            }
            if unitsChanged {
                persist()
            }
        }
    }

    private func persist() {
        if let data = try? JSONEncoder().encode(savedUnits) {
            defaults.set(data, forKey: savedUnitsDefaultsKey)
        }
    }

    private func persistHomes() {
        if let data = try? JSONEncoder().encode(homes) {
            defaults.set(data, forKey: savedHomesDefaultsKey)
        }
    }
}
