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
    public static let shared = KeychainTokenStore()
    private let serviceName: String

    public init(serviceName: String = "org.projectquack.companion.tokens") {
        self.serviceName = serviceName
    }

    public func saveToken(_ token: String, for unitId: String) throws {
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

    public func loadToken(for unitId: String) -> String? {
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

    public func deleteToken(for unitId: String) {
        let query: [CFString: Any] = [
            kSecClass: kSecClassGenericPassword,
            kSecAttrService: serviceName,
            kSecAttrAccount: unitId
        ]
        SecItemDelete(query as CFDictionary)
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
