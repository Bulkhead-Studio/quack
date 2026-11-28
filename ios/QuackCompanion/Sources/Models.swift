// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

import Foundation
import Security
import SwiftUI

// MARK: - Obsidian & Gold Theme

enum QuackTheme {
    static let background = Color(red: 0x00 / 255.0, green: 0x00 / 255.0, blue: 0x00 / 255.0)
    static let surface = Color(red: 0x0e / 255.0, green: 0x10 / 255.0, blue: 0x16 / 255.0)
    static let border = Color(red: 0x26 / 255.0, green: 0x24 / 255.0, blue: 0x20 / 255.0)
    static let foreground = Color(red: 0xef / 255.0, green: 0xe9 / 255.0, blue: 0xdf / 255.0)
    static let mutedForeground = Color(red: 0xef / 255.0, green: 0xe9 / 255.0, blue: 0xdf / 255.0).opacity(0.62)
    static let gold = Color(red: 0xd4 / 255.0, green: 0xab / 255.0, blue: 0x63 / 255.0)
    static let danger = Color(red: 0xe0 / 255.0, green: 0x6c / 255.0, blue: 0x60 / 255.0)
    static let success = Color(red: 0x6d / 255.0, green: 0xc2 / 255.0, blue: 0x86 / 255.0)
}

// MARK: - Discovery & Unit Models

struct DiscoveredUnit: Identifiable, Hashable, Sendable {
    let id: String
    let serviceName: String
    let friendlyName: String
    let host: String
    let port: UInt16
    let basePath: String
    let protocolVersion: String
    let txtHost: String?

    var baseURL: URL? {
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
        // Strip brackets if already bracketed; URLComponents adds brackets for IPv6 hosts.
        if trimmed.hasPrefix("[") && trimmed.hasSuffix("]") {
            return String(trimmed.dropFirst().dropLast())
        }
        return trimmed
    }
}

struct LinkedAlbum: Codable, Identifiable, Hashable, Sendable {
    let id: String
    let slug: String
    let label: String
    var lastSyncedAt: Date?
    var syncedCount: Int

    init(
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

    static func makeSlug(label: String, identifier: String) -> String {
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

enum HomeGroup: String, Codable, Hashable, CaseIterable, Sendable {
    case myHome = "my_home"
    case linkedHome = "linked_home"

    var displayTitle: String {
        switch self {
        case .myHome:
            return "My Home"
        case .linkedHome:
            return "Linked Homes"
        }
    }
}

struct SavedUnit: Codable, Identifiable, Hashable, Sendable {
    let id: String
    var friendlyName: String
    var bonjourServiceName: String?
    var remoteURLString: String?
    var lastKnownEndpointURLString: String?
    var linkedAlbums: [LinkedAlbum]
    var lastConnectedAt: Date?
    var homeGroup: HomeGroup
    var calendarSyncEnabled: Bool
    var syncedCalendarIds: [String]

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
    }

    init(
        id: String,
        friendlyName: String,
        bonjourServiceName: String? = nil,
        remoteURLString: String? = nil,
        lastKnownEndpointURLString: String? = nil,
        linkedAlbums: [LinkedAlbum] = [],
        lastConnectedAt: Date? = nil,
        homeGroup: HomeGroup = .myHome,
        calendarSyncEnabled: Bool = false,
        syncedCalendarIds: [String] = []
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
    }

    init(from decoder: Decoder) throws {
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
    }

    var remoteURL: URL? {
        guard let remoteURLString, !remoteURLString.isEmpty else { return nil }
        return URL(string: remoteURLString)
    }

    var lastKnownEndpointURL: URL? {
        guard let lastKnownEndpointURLString, !lastKnownEndpointURLString.isEmpty else { return nil }
        return URL(string: lastKnownEndpointURLString)
    }
}

struct CalendarSourceInfo: Codable, Identifiable, Hashable, Sendable {
    let id: String
    let title: String
    let sourceTitle: String
    let isBirthdays: Bool
}

struct CalendarSyncSummary: Codable, Sendable {
    let syncedCount: Int
    let birthdayCount: Int
    let calendarCount: Int
}

struct PhotoAlbumInfo: Identifiable, Hashable, Sendable {
    let id: String
    let title: String
    let category: String
    let assetCount: Int
}

struct SyncProgress: Codable, Sendable {
    let albumSlug: String
    let albumLabel: String
    let phase: String
    let current: Int
    let total: Int
    let uploaded: Int
    let deleted: Int
    let failed: Int
    let message: String?
}

struct SyncSummary: Codable, Sendable {
    let albumSlug: String
    let albumLabel: String
    let uploaded: Int
    let deleted: Int
    let failed: Int
    let totalInAlbum: Int
}

struct PairClaimResponse: Decodable, Sendable {
    let token: String?
    let bearerToken: String?
    let unitId: String?
    let unitName: String?
    let name: String?

    enum CodingKeys: String, CodingKey {
        case token
        case bearerToken = "bearer_token"
        case unitId = "unit_id"
        case unitName = "unit_name"
        case name
    }

    var resolvedToken: String? {
        if let bearerToken, !bearerToken.isEmpty { return bearerToken }
        if let token, !token.isEmpty { return token }
        return nil
    }
}

// MARK: - Thread-Safe Once Flag

final class OnceFlag: @unchecked Sendable {
    private let lock = NSLock()
    private var triggered = false

    func tryTrigger() -> Bool {
        lock.lock()
        defer { lock.unlock() }
        if triggered { return false }
        triggered = true
        return true
    }
}

// MARK: - Keychain Token Storage

enum KeychainError: Error, LocalizedError {
    case encodingFailed
    case unexpectedStatus(OSStatus)

    var errorDescription: String? {
        switch self {
        case .encodingFailed:
            return "Unable to encode token for Keychain storage."
        case .unexpectedStatus(let status):
            if let message = SecCopyErrorMessageString(status, nil) as String? {
                return "Keychain error (\(status)): \(message)"
            }
            return "Keychain error (\(status))."
        }
    }
}

enum KeychainStore {
    private static let serviceName = "org.projectquack.companion.tokens"

    static func saveToken(_ token: String, for unitId: String) throws {
        guard let data = token.data(using: .utf8) else {
            throw KeychainError.encodingFailed
        }

        let query: [CFString: Any] = [
            kSecClass: kSecClassGenericPassword,
            kSecAttrService: serviceName,
            kSecAttrAccount: unitId
        ]

        let attributes: [CFString: Any] = [
            kSecValueData: data,
            kSecAttrAccessible: kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly
        ]

        let updateStatus = SecItemUpdate(query as CFDictionary, attributes as CFDictionary)
        if updateStatus == errSecSuccess {
            return
        }
        if updateStatus != errSecItemNotFound {
            throw KeychainError.unexpectedStatus(updateStatus)
        }

        var insertItem = query
        insertItem[kSecValueData] = data
        insertItem[kSecAttrAccessible] = kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly

        let addStatus = SecItemAdd(insertItem as CFDictionary, nil)
        guard addStatus == errSecSuccess else {
            throw KeychainError.unexpectedStatus(addStatus)
        }
    }

    static func loadToken(for unitId: String) -> String? {
        let query: [CFString: Any] = [
            kSecClass: kSecClassGenericPassword,
            kSecAttrService: serviceName,
            kSecAttrAccount: unitId,
            kSecReturnData: true,
            kSecMatchLimit: kSecMatchLimitOne
        ]

        var result: AnyObject?
        let status = SecItemCopyMatching(query as CFDictionary, &result)
        guard status == errSecSuccess,
              let data = result as? Data,
              let token = String(data: data, encoding: .utf8),
              !token.isEmpty else {
            return nil
        }
        return token
    }

    static func deleteToken(for unitId: String) {
        let query: [CFString: Any] = [
            kSecClass: kSecClassGenericPassword,
            kSecAttrService: serviceName,
            kSecAttrAccount: unitId
        ]
        SecItemDelete(query as CFDictionary)
    }
}

// MARK: - Persisted Unit Store

@MainActor
final class UnitStore: ObservableObject {
    @Published private(set) var savedUnits: [SavedUnit] = []
    @Published var activeUnitId: String? {
        didSet {
            if let activeUnitId {
                defaults.set(activeUnitId, forKey: activeUnitDefaultsKey)
            } else {
                defaults.removeObject(forKey: activeUnitDefaultsKey)
            }
        }
    }

    private let defaults: UserDefaults
    private let savedUnitsDefaultsKey = "org.projectquack.companion.savedUnits"
    private let activeUnitDefaultsKey = "org.projectquack.companion.activeUnitId"

    init(defaults: UserDefaults = .standard) {
        self.defaults = defaults
        load()
    }

    var activeUnit: SavedUnit? {
        guard let activeUnitId else { return nil }
        return savedUnits.first { $0.id == activeUnitId }
    }

    func token(for unitId: String) -> String? {
        KeychainStore.loadToken(for: unitId)
    }

    func hasToken(for unitId: String) -> Bool {
        KeychainStore.loadToken(for: unitId) != nil
    }

    func saveBearerToken(_ token: String, for unitId: String) throws {
        try KeychainStore.saveToken(token, for: unitId)
        objectWillChange.send()
    }

    @discardableResult
    func selectDiscoveredUnit(_ discovered: DiscoveredUnit) -> SavedUnit {
        let endpointString = discovered.baseURL?.absoluteString
        if let index = savedUnits.firstIndex(where: {
            $0.bonjourServiceName == discovered.serviceName || $0.id == discovered.id
        }) {
            savedUnits[index].friendlyName = discovered.friendlyName
            savedUnits[index].bonjourServiceName = discovered.serviceName
            savedUnits[index].lastKnownEndpointURLString = endpointString
            savedUnits[index].lastConnectedAt = Date()
            let updated = savedUnits[index]
            persist()
            activeUnitId = updated.id
            return updated
        }

        let created = SavedUnit(
            id: discovered.id,
            friendlyName: discovered.friendlyName,
            bonjourServiceName: discovered.serviceName,
            remoteURLString: nil,
            lastKnownEndpointURLString: endpointString,
            linkedAlbums: [],
            lastConnectedAt: Date()
        )
        savedUnits.append(created)
        persist()
        activeUnitId = created.id
        return created
    }

    @discardableResult
    func registerPairedUnit(
        unitId: String?,
        friendlyName: String,
        bonjourServiceName: String?,
        endpointURL: URL,
        bearerToken: String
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
            savedUnits[index].friendlyName = friendlyName.isEmpty ? savedUnits[index].friendlyName : friendlyName
            if let bonjourServiceName {
                savedUnits[index].bonjourServiceName = bonjourServiceName
            }
            if isHTTPSRemote {
                savedUnits[index].remoteURLString = endpointURL.absoluteString
            } else {
                savedUnits[index].lastKnownEndpointURLString = endpointURL.absoluteString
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
                lastConnectedAt: Date()
            )
            savedUnits.append(unit)
        }

        try KeychainStore.saveToken(bearerToken, for: unit.id)
        persist()
        activeUnitId = unit.id
        return unit
    }

    @discardableResult
    func addRemoteUnit(
        friendlyName: String,
        remoteURL: URL,
        bearerToken: String?,
        homeGroup: HomeGroup = .linkedHome
    ) throws -> SavedUnit {
        let cleanName = friendlyName.trimmingCharacters(in: .whitespacesAndNewlines)
        let id = "remote-\(UUID().uuidString.lowercased())"
        let unit = SavedUnit(
            id: id,
            friendlyName: cleanName.isEmpty ? "Remote Quack" : cleanName,
            bonjourServiceName: nil,
            remoteURLString: remoteURL.absoluteString,
            lastKnownEndpointURLString: nil,
            linkedAlbums: [],
            lastConnectedAt: Date(),
            homeGroup: homeGroup
        )
        if let bearerToken {
            let trimmed = bearerToken.trimmingCharacters(in: .whitespacesAndNewlines)
            if !trimmed.isEmpty {
                try KeychainStore.saveToken(trimmed, for: unit.id)
            }
        }
        savedUnits.append(unit)
        persist()
        activeUnitId = unit.id
        return unit
    }

    func setHomeGroup(_ group: HomeGroup, for unitId: String) {
        guard let index = savedUnits.firstIndex(where: { $0.id == unitId }) else { return }
        savedUnits[index].homeGroup = group
        persist()
    }

    func updateCalendarSync(unitId: String, enabled: Bool, calendarIds: [String]) {
        guard let index = savedUnits.firstIndex(where: { $0.id == unitId }) else { return }
        savedUnits[index].calendarSyncEnabled = enabled
        savedUnits[index].syncedCalendarIds = calendarIds
        persist()
    }

    func updateRemoteURL(_ remoteURL: URL?, for unitId: String) {
        guard let index = savedUnits.firstIndex(where: { $0.id == unitId }) else { return }
        savedUnits[index].remoteURLString = remoteURL?.absoluteString
        persist()
    }

    func linkAlbum(_ album: LinkedAlbum, to unitId: String) {
        guard let index = savedUnits.firstIndex(where: { $0.id == unitId }) else { return }
        if let existing = savedUnits[index].linkedAlbums.firstIndex(where: { $0.id == album.id }) {
            savedUnits[index].linkedAlbums[existing] = album
        } else {
            savedUnits[index].linkedAlbums.append(album)
        }
        persist()
    }

    func updateAlbumSyncStats(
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

    func removeAlbum(albumId: String, from unitId: String) {
        guard let index = savedUnits.firstIndex(where: { $0.id == unitId }) else { return }
        savedUnits[index].linkedAlbums.removeAll { $0.id == albumId }
        persist()
    }

    func removeUnit(id unitId: String) {
        savedUnits.removeAll { $0.id == unitId }
        KeychainStore.deleteToken(for: unitId)
        if activeUnitId == unitId {
            activeUnitId = nil
        }
        persist()
    }

    func clearActiveUnit() {
        activeUnitId = nil
    }

    func resolveConnectionURL(for unit: SavedUnit, discovered: [DiscoveredUnit]) -> URL? {
        if let live = discovered.first(where: {
            ($0.serviceName == unit.bonjourServiceName && unit.bonjourServiceName != nil) ||
            $0.id == unit.id ||
            $0.friendlyName == unit.friendlyName
        }), let url = live.baseURL {
            return url
        }
        if let cachedLocal = unit.lastKnownEndpointURL {
            return cachedLocal
        }
        return unit.remoteURL
    }

    func refreshDiscoveredMatch(_ discovered: [DiscoveredUnit]) {
        var changed = false
        for item in discovered {
            guard let urlString = item.baseURL?.absoluteString else { continue }
            if let index = savedUnits.firstIndex(where: {
                $0.bonjourServiceName == item.serviceName || $0.id == item.id
            }) {
                if savedUnits[index].lastKnownEndpointURLString != urlString ||
                    savedUnits[index].friendlyName != item.friendlyName {
                    savedUnits[index].lastKnownEndpointURLString = urlString
                    savedUnits[index].friendlyName = item.friendlyName
                    changed = true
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
