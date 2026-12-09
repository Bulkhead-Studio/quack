// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Foundation

/// Sanitized display entry surfaced to the iOS Share Extension picker (zero secret material).
public struct PairedShareDisplay: Identifiable, Hashable, Sendable {
    public let id: String
    public let name: String
    public let routes: [UnitRoute]
    public let palette: QuackPaletteID
    public let isLastUsed: Bool

    public init(
        id: String,
        name: String,
        routes: [UnitRoute],
        palette: QuackPaletteID = .citrus,
        isLastUsed: Bool = false
    ) {
        self.id = id
        self.name = name
        self.routes = routes
        self.palette = palette
        self.isLastUsed = isLastUsed
    }

    public var primaryURL: URL? {
        routes.first?.url
    }

    public var routeSummaryLabel: String {
        routes.first?.kind.shortLabel ?? "LAN"
    }
}

/// Shared display registry and sender used by `QuackShareExtension` to read paired displays
/// from the App Group `UserDefaults` and authenticate with bearer tokens stored in the shared Keychain.
@MainActor
public final class SharedDisplayStore {
    private let defaults: UserDefaults
    private let tokenStore: any TokenStoreProtocol

    public init(
        defaults: UserDefaults? = nil,
        tokenStore: any TokenStoreProtocol = KeychainTokenStore.shared
    ) {
        self.defaults = defaults ?? QuackSharedContainer.sharedUserDefaults()
        self.tokenStore = tokenStore
    }

    public var lastUsedDisplayID: String? {
        defaults.string(forKey: QuackSharedContainer.lastShareUnitDefaultsKey)
    }

    public func rememberLastUsedDisplay(id: String) {
        defaults.set(id, forKey: QuackSharedContainer.lastShareUnitDefaultsKey)
    }

    /// Loads paired displays that have at least one usable route and a Keychain bearer token.
    /// Places the last-used share display (or currently active companion display) first.
    public func pairedDisplays() -> [PairedShareDisplay] {
        guard let data = defaults.data(forKey: QuackSharedContainer.savedUnitsDefaultsKey),
              let saved = try? JSONDecoder().decode([SavedUnit].self, from: data) else {
            return []
        }

        let lastShareId = defaults.string(forKey: QuackSharedContainer.lastShareUnitDefaultsKey)
        let activeUnitId = defaults.string(forKey: QuackSharedContainer.activeUnitDefaultsKey)

        let eligible: [SavedUnit] = saved.filter { unit in
            !unit.usableRoutes.isEmpty && tokenStore.loadToken(for: unit.id) != nil
        }

        let preferredId: String?
        if let lastShareId, eligible.contains(where: { $0.id == lastShareId }) {
            preferredId = lastShareId
        } else if let activeUnitId, eligible.contains(where: { $0.id == activeUnitId }) {
            preferredId = activeUnitId
        } else {
            preferredId = nil
        }

        let mapped = eligible.map { unit in
            PairedShareDisplay(
                id: unit.id,
                name: unit.friendlyName,
                routes: unit.usableRoutes,
                palette: unit.lastKnownPalette ?? .citrus,
                isLastUsed: unit.id == lastShareId
            )
        }

        guard let preferredId,
              let preferredIdx = mapped.firstIndex(where: { $0.id == preferredId }),
              preferredIdx > 0 else {
            return mapped
        }

        var ordered = mapped
        let preferred = ordered.remove(at: preferredIdx)
        ordered.insert(preferred, at: 0)
        return ordered
    }

    /// Sends a parsed YouTube target to the selected paired display over its usable routes
    /// (LAN first, automatically falling back to Tailscale / Remote HTTPS on transport failure).
    public func playYouTube(
        target: YouTubeShareTarget,
        on display: PairedShareDisplay,
        apiClient: any QuackAPIClientProtocol = QuackAPIClient.shared
    ) async throws -> YouTubePlayResponse {
        guard let bearerToken = tokenStore.loadToken(for: display.id), !bearerToken.isEmpty else {
            throw QuackAPIError.unauthorized
        }

        let urls = display.routes.compactMap(\.url)
        guard !urls.isEmpty else {
            throw QuackAPIError.invalidEndpoint
        }

        var lastError: Error = QuackAPIError.invalidEndpoint
        for url in urls {
            do {
                let response = try await apiClient.playYouTube(
                    baseURL: url,
                    bearerToken: bearerToken,
                    url: target.canonicalURL.absoluteString,
                    videoID: target.videoID,
                    positionSecs: target.positionSecs
                )
                rememberLastUsedDisplay(id: display.id)
                return response
            } catch is CancellationError {
                throw CancellationError()
            } catch let apiError as QuackAPIError {
                if Self.shouldStopRouteFallback(for: apiError) {
                    throw apiError
                }
                lastError = apiError
            } catch {
                lastError = error
            }
        }

        throw lastError
    }

    private static func shouldStopRouteFallback(for error: QuackAPIError) -> Bool {
        switch error {
        case .unauthorized, .ownerRequired, .denied, .rateLimited, .conflict, .expired, .oauthStateInvalid, .invalidPairingCode, .recoveryKeyAlreadyRevealed:
            return true
        case .httpError(let statusCode, _):
            // 200 (ok: false policy/validation error) and 4xx client errors come from the real display.
            return statusCode == 200 || (400..<500).contains(statusCode)
        case .invalidEndpoint, .decodingFailed, .transport:
            return false
        }
    }
}
