// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Foundation

/// Resolves the App Group `UserDefaults` container and shared Keychain access group
/// dynamically from bundle metadata so `QuackCompanion` and `QuackShareExtension` share
/// paired displays and Keychain bearer tokens across any custom `QUACK_BUNDLE_ID_PREFIX`.
public enum QuackSharedContainer {
    public static let appGroupInfoKey = "QuackAppGroupIdentifier"
    public static let keychainAccessGroupInfoKey = "QuackKeychainAccessGroup"

    public static let memberDeviceNameDefaultsKey = "org.projectquack.companion.memberDeviceName"
    public static let savedUnitsDefaultsKey = "org.projectquack.companion.savedUnits"
    public static let savedHomesDefaultsKey = "org.projectquack.companion.savedHomes"
    public static let activeHomeDefaultsKey = "org.projectquack.companion.activeHomeId"
    public static let activeUnitDefaultsKey = "org.projectquack.companion.activeUnitId"
    public static let lastShareUnitDefaultsKey = "org.projectquack.companion.lastShareUnitId"

    /// Resolves the configured App Group identifier (`group.<prefix>.companion`), returning `nil`
    /// when running outside a bundled app/extension (for example SwiftPM host unit tests).
    public static func resolveAppGroupIdentifier(bundle: Bundle = .main) -> String? {
        if let raw = bundle.object(forInfoDictionaryKey: appGroupInfoKey) as? String {
            let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
            if !trimmed.isEmpty, !trimmed.contains("$("), trimmed.hasPrefix("group.") {
                return trimmed
            }
        }
        guard let bundleID = bundle.bundleIdentifier?.trimmingCharacters(in: .whitespacesAndNewlines),
              !bundleID.isEmpty else {
            return nil
        }
        if bundleID.hasSuffix(".companion.share") {
            let hostBundleID = String(bundleID.dropLast(".share".count))
            return "group.\(hostBundleID)"
        }
        if bundleID.hasSuffix(".companion") {
            return "group.\(bundleID)"
        }
        return nil
    }

    /// Resolves the configured Keychain Access Group (`<TeamID>.<prefix>.companion.shared`),
    /// returning `nil` when unconfigured or unexpanded (unsigned/host builds).
    public static func resolveKeychainAccessGroup(bundle: Bundle = .main) -> String? {
        parseKeychainAccessGroup(bundle.object(forInfoDictionaryKey: keychainAccessGroupInfoKey) as? String)
    }

    /// Validates a raw Info.plist `QuackKeychainAccessGroup` value (`<10-char-TeamID>.<suffix>`).
    /// Signed Apple builds expand `$(DEVELOPMENT_TEAM).$(QUACK_KEYCHAIN_ACCESS_GROUP_SUFFIX)`
    /// during `ProcessInfoPlistFile`; unsigned/Simulator builds leave `DEVELOPMENT_TEAM` empty
    /// (producing `".<suffix>"`) and cleanly return `nil`.
    public static func parseKeychainAccessGroup(_ raw: String?) -> String? {
        guard let raw else {
            return nil
        }
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, !trimmed.contains("$(") else {
            return nil
        }
        guard let dotIndex = trimmed.firstIndex(of: ".") else {
            return nil
        }
        let prefix = trimmed[..<dotIndex]
        guard prefix.count == 10,
              prefix.allSatisfy({ $0.isASCII && ($0.isUppercase || $0.isNumber) }) else {
            return nil
        }
        return trimmed
    }

    /// Returns the shared App Group `UserDefaults` when the container entitlement is active,
    /// falling back to `UserDefaults.standard` on unsigned Simulator or macOS host runs.
    public static func sharedUserDefaults(
        bundle: Bundle = .main,
        fileManager: FileManager = .default
    ) -> UserDefaults {
        if let groupID = resolveAppGroupIdentifier(bundle: bundle),
           fileManager.containerURL(forSecurityApplicationGroupIdentifier: groupID) != nil,
           let suite = UserDefaults(suiteName: groupID) {
            return suite
        }
        return .standard
    }

    /// One-way migration of non-secret paired display metadata from legacy `UserDefaults.standard`
    /// into the shared App Group container so existing paired iPhones work with the Share Extension immediately.
    /// Bearer tokens remain exclusively in Keychain and are never written to `UserDefaults`.
    public static func migrateDefaultsIfNeeded(
        from legacy: UserDefaults,
        to shared: UserDefaults
    ) {
        guard legacy !== shared else { return }
        if shared.data(forKey: savedUnitsDefaultsKey) == nil,
           let legacyUnits = legacy.data(forKey: savedUnitsDefaultsKey) {
            shared.set(legacyUnits, forKey: savedUnitsDefaultsKey)
        }
        if shared.data(forKey: savedHomesDefaultsKey) == nil,
           let legacyHomes = legacy.data(forKey: savedHomesDefaultsKey) {
            shared.set(legacyHomes, forKey: savedHomesDefaultsKey)
        }
        if shared.string(forKey: activeHomeDefaultsKey) == nil,
           let legacyActiveHome = legacy.string(forKey: activeHomeDefaultsKey) {
            shared.set(legacyActiveHome, forKey: activeHomeDefaultsKey)
        }
        if shared.string(forKey: activeUnitDefaultsKey) == nil,
           let legacyActive = legacy.string(forKey: activeUnitDefaultsKey) {
            shared.set(legacyActive, forKey: activeUnitDefaultsKey)
        }
        if shared.string(forKey: lastShareUnitDefaultsKey) == nil,
           let legacyShare = legacy.string(forKey: lastShareUnitDefaultsKey) {
            shared.set(legacyShare, forKey: lastShareUnitDefaultsKey)
        }
    }
}
