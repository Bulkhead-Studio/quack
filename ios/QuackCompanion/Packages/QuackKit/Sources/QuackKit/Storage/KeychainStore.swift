// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan
// SPDX-FileCopyrightText: 2026 Andrea Mattera

import Foundation
import Security

public enum KeychainError: Error, LocalizedError, Sendable {
    case encodingFailed
    case unexpectedStatus(OSStatus)

    public var errorDescription: String? {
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

public protocol TokenStoreProtocol: Sendable {
    func saveToken(_ token: String, for unitId: String) throws
    func loadToken(for unitId: String) -> String?
    func deleteToken(for unitId: String)
}

public struct KeychainTokenStore: TokenStoreProtocol, Sendable {
    public static let shared = KeychainTokenStore(
        accessGroup: QuackSharedContainer.resolveKeychainAccessGroup()
    )
    private let serviceName: String
    public let accessGroup: String?

    public init(
        serviceName: String = "org.projectquack.companion.tokens",
        accessGroup: String? = nil
    ) {
        self.serviceName = serviceName
        let trimmed = accessGroup?.trimmingCharacters(in: .whitespacesAndNewlines)
        self.accessGroup = (trimmed?.isEmpty == false) ? trimmed : nil
    }

    public func saveToken(_ token: String, for unitId: String) throws {
        guard let data = token.data(using: .utf8) else {
            throw KeychainError.encodingFailed
        }

        if let accessGroup {
            do {
                try upsertTokenData(data, for: unitId, accessGroup: accessGroup)
                return
            } catch KeychainError.unexpectedStatus(errSecMissingEntitlement) {
                // Unsigned Simulator / macOS host fallback when shared Keychain entitlement is absent.
            }
        }

        try upsertTokenData(data, for: unitId, accessGroup: nil)
    }

    public func loadToken(for unitId: String) -> String? {
        if let accessGroup {
            let (status, token) = queryToken(for: unitId, accessGroup: accessGroup)
            if status == errSecSuccess, let token {
                return token
            }
            if status == errSecItemNotFound {
                // Migrate a legacy pre-App-Group token from the default app Keychain into the shared group.
                let (legacyStatus, legacyToken) = queryToken(for: unitId, accessGroup: nil)
                if legacyStatus == errSecSuccess, let legacyToken {
                    if let data = legacyToken.data(using: .utf8) {
                        try? upsertTokenData(data, for: unitId, accessGroup: accessGroup)
                    }
                    return legacyToken
                }
                return nil
            }
            // Fall back to default access group on errSecMissingEntitlement or other group-level errors.
        }

        let (_, token) = queryToken(for: unitId, accessGroup: nil)
        return token
    }

    public func deleteToken(for unitId: String) {
        if let accessGroup {
            var groupQuery = baseQuery(for: unitId, accessGroup: accessGroup)
            groupQuery[kSecAttrAccessGroup] = accessGroup
            SecItemDelete(groupQuery as CFDictionary)
        }
        // Also clear any legacy default-group entry so revoked units leave zero orphaned tokens.
        SecItemDelete(baseQuery(for: unitId, accessGroup: nil) as CFDictionary)
    }

    /// Promotes any pre-existing default-Keychain bearer tokens into the shared Keychain access group
    /// so `QuackShareExtension` can authenticate immediately after app upgrade.
    public func migrateLegacyTokens(for unitIds: [String]) {
        guard accessGroup != nil else { return }
        for unitId in unitIds {
            _ = loadToken(for: unitId)
        }
    }

    private func baseQuery(for unitId: String, accessGroup: String?) -> [CFString: Any] {
        var query: [CFString: Any] = [
            kSecClass: kSecClassGenericPassword,
            kSecAttrService: serviceName,
            kSecAttrAccount: unitId
        ]
        if let accessGroup {
            query[kSecAttrAccessGroup] = accessGroup
        }
        return query
    }

    private func upsertTokenData(_ data: Data, for unitId: String, accessGroup: String?) throws {
        let query = baseQuery(for: unitId, accessGroup: accessGroup)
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

    private func queryToken(for unitId: String, accessGroup: String?) -> (OSStatus, String?) {
        var query = baseQuery(for: unitId, accessGroup: accessGroup)
        query[kSecReturnData] = true
        query[kSecMatchLimit] = kSecMatchLimitOne

        var result: AnyObject?
        let status = SecItemCopyMatching(query as CFDictionary, &result)
        guard status == errSecSuccess,
              let data = result as? Data,
              let token = String(data: data, encoding: .utf8),
              !token.isEmpty else {
            return (status, nil)
        }
        return (status, token)
    }
}

/// Thread-safe in-memory token store for deterministic unit tests and SwiftUI Previews.
public final class InMemoryTokenStore: TokenStoreProtocol, @unchecked Sendable {
    private let lock = NSLock()
    private var tokens: [String: String] = [:]

    public init(initial: [String: String] = [:]) {
        self.tokens = initial
    }

    public func saveToken(_ token: String, for unitId: String) throws {
        lock.lock()
        tokens[unitId] = token
        lock.unlock()
    }

    public func loadToken(for unitId: String) -> String? {
        lock.lock()
        defer { lock.unlock() }
        return tokens[unitId]
    }

    public func deleteToken(for unitId: String) {
        lock.lock()
        tokens.removeValue(forKey: unitId)
        lock.unlock()
    }
}
