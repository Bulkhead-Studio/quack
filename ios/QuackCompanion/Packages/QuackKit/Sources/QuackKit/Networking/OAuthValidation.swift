// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Darwin
import Foundation

public struct ValidatedOAuthCallback: Codable, Hashable, Sendable {
    public let code: String
    public let state: String
    public let callbackUrl: String

    public init(code: String, state: String, callbackUrl: String) {
        self.code = code
        self.state = state
        self.callbackUrl = callbackUrl
    }
}

public enum OAuthValidationError: Error, LocalizedError, Equatable, Sendable {
    case invalidAuthorizeURL
    case unexpectedAuthorizeHost(String)
    case invalidCallbackScheme
    case unexpectedCallbackRoute
    case missingOrInvalidState
    case malformedCallback
    case providerError(String)

    public var errorDescription: String? {
        switch self {
        case .invalidAuthorizeURL: "Authorization URL must use HTTPS."
        case .unexpectedAuthorizeHost(let host): "Authorization host '\(host)' is not trusted for this provider."
        case .invalidCallbackScheme: "Invalid OAuth callback scheme."
        case .unexpectedCallbackRoute: "OAuth callback route did not match the expected redirect URI."
        case .missingOrInvalidState: "OAuth state verification failed. Start sign-in again."
        case .malformedCallback: "OAuth callback did not contain an authorization code."
        case .providerError(let message): "Authentication failed: \(message)"
        }
    }
}

/// Pure, testable OAuth origin & PKCE callback validator shared by `OAuthSessionBridge` and unit tests.
public enum OAuthValidator {
    public static func allowedHosts(forProvider provider: String) -> Set<String> {
        switch provider.lowercased() {
        case "openrouter":
            return ["openrouter.ai"]
        case "openai":
            return ["auth.openai.com"]
        case "openai_codex":
            return ["auth.openai.com", "chatgpt.com"]
        case "xai_oauth":
            return ["auth.x.ai", "accounts.x.ai", "x.ai", "grok.com", "www.grok.com"]
        case "spotify":
            return ["accounts.spotify.com"]
        default:
            return []
        }
    }

    public static func validateAuthorizeURL(
        _ rawURL: String,
        allowedHosts: Set<String>
    ) throws -> URL {
        let trimmed = rawURL.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let components = URLComponents(string: trimmed),
              components.scheme?.lowercased() == "https",
              components.user == nil,
              components.password == nil,
              let strictPort = UnitStore.parseStrictAuthorityPort(from: trimmed),
              strictPort == nil || strictPort == 443,
              let host = components.host?.lowercased(),
              !host.isEmpty,
              let url = components.url else {
            throw OAuthValidationError.invalidAuthorizeURL
        }
        guard !allowedHosts.isEmpty, allowedHosts.contains(host) else {
            throw OAuthValidationError.unexpectedAuthorizeHost(host)
        }
        return url
    }

    public static let spotifyRedirectURI = "quack-spotify://oauth/callback"

    public static func validateVoiceDeviceVerificationURL(
        _ rawURL: String,
        kind: VoiceDeviceAuthKind
    ) throws -> URL {
        let url = try validateAuthorizeURL(rawURL, allowedHosts: allowedHosts(forProvider: kind.rawValue))
        guard url.fragment == nil else {
            throw OAuthValidationError.invalidAuthorizeURL
        }
        return url
    }

    public static func validateMusicLinkURL(_ challenge: MusicLinkChallenge) throws -> URL? {
        switch challenge.authMethod {
        case .spotify:
            guard let raw = challenge.qrUrl, let state = challenge.challengeId, !state.isEmpty else {
                throw OAuthValidationError.invalidAuthorizeURL
            }
            let url = try validateAuthorizeURL(raw, allowedHosts: allowedHosts(forProvider: "spotify"))
            let components = URLComponents(url: url, resolvingAgainstBaseURL: false)
            let query = components?.queryItems ?? []
            func matches(_ name: String, _ expected: String) -> Bool {
                let values = query.filter { $0.name == name }
                return values.count == 1 && values.first?.value == expected
            }
            let verifiers = query.filter { $0.name == "code_challenge" }
            guard components?.percentEncodedPath == "/authorize", components?.fragment == nil,
                  matches("state", state), matches("redirect_uri", spotifyRedirectURI),
                  matches("response_type", "code"), matches("code_challenge_method", "S256"),
                  verifiers.count == 1, let verifier = verifiers.first?.value,
                  verifier.utf8.count == 43, verifier.utf8.allSatisfy({
                      (48...57).contains($0) || (65...90).contains($0) || (97...122).contains($0) || $0 == 45 || $0 == 95
                  }) else {
                throw OAuthValidationError.invalidAuthorizeURL
            }
            return url
        case .youtube:
            guard let raw = challenge.qrUrl, let id = challenge.challengeId, !id.isEmpty,
                  let code = challenge.userCode, !code.isEmpty else {
                throw OAuthValidationError.invalidAuthorizeURL
            }
            let url = try validateAuthorizeURL(raw, allowedHosts: ["google.com", "www.google.com", "accounts.google.com"])
            guard url.fragment == nil else { throw OAuthValidationError.invalidAuthorizeURL }
            return url
        case .airplay, .sameWifi:
            guard challenge.qrUrl == nil else { throw OAuthValidationError.invalidAuthorizeURL }
            return nil
        default:
            throw OAuthValidationError.invalidAuthorizeURL
        }
    }

    public static func validateCallback(
        url: URL,
        expectedScheme: String = "quack",
        expectedHost: String = "oauth",
        expectedPath: String = "/callback",
        expectedState: String
    ) throws -> ValidatedOAuthCallback {
        let rawString = url.absoluteString
        guard let components = URLComponents(url: url, resolvingAgainstBaseURL: false) else {
            throw OAuthValidationError.malformedCallback
        }
        guard let strictPort = UnitStore.parseStrictAuthorityPort(from: rawString),
              strictPort == nil,
              components.scheme?.lowercased() == expectedScheme.lowercased(),
              components.host?.lowercased() == expectedHost.lowercased(),
              components.user == nil,
              components.password == nil,
              components.path == expectedPath else {
            throw OAuthValidationError.unexpectedCallbackRoute
        }

        // Inspect raw percent-encoded query parameter names so percent-encoded lookalikes
        // (e.g. `st%61te`) are never conflated with canonical `state` / `code` parameters.
        let rawQueryItems = components.percentEncodedQueryItems ?? []
        let decodedQueryItems = components.queryItems ?? []

        if let errorCode = decodedQueryItems.first(where: { $0.name == "error" })?.value, !errorCode.isEmpty {
            let desc = decodedQueryItems.first(where: { $0.name == "error_description" })?.value
            throw OAuthValidationError.providerError(desc ?? errorCode)
        }

        let rawStateItems = rawQueryItems.filter { $0.name == "state" }
        let decodedStateItems = decodedQueryItems.filter { $0.name == "state" }
        guard rawStateItems.count == 1,
              decodedStateItems.count == 1,
              let stateValue = decodedStateItems[0].value,
              !expectedState.isEmpty,
              stateValue == expectedState else {
            throw OAuthValidationError.missingOrInvalidState
        }

        let rawCodeItems = rawQueryItems.filter { $0.name == "code" }
        let decodedCodeItems = decodedQueryItems.filter { $0.name == "code" }
        guard rawCodeItems.count == 1,
              decodedCodeItems.count == 1,
              let codeValue = decodedCodeItems[0].value,
              !codeValue.isEmpty else {
            throw OAuthValidationError.malformedCallback
        }

        return ValidatedOAuthCallback(
            code: codeValue,
            state: stateValue,
            callbackUrl: rawString
        )
    }

    // MARK: - Home Assistant IndieAuth OAuth2 Validation

    private static let mdnsTLD = "local"

    private static func isLocalOrLANHomeAssistantHost(_ host: String) -> Bool {
        let lower = host.trimmingCharacters(in: CharacterSet(charactersIn: ".")).lowercased()
        guard !lower.isEmpty else { return false }
        let stripped = lower.trimmingCharacters(in: CharacterSet(charactersIn: "[]"))

        var v4 = in_addr()
        if inet_pton(AF_INET, stripped, &v4) == 1 {
            let ip = UInt32(bigEndian: v4.s_addr)
            let a = (ip >> 24) & 0xff
            let b = (ip >> 16) & 0xff
            if a == 10 { return true }
            if a == 172 && (16...31).contains(b) { return true }
            if a == 192 && b == 168 { return true }
            if a == 100 && (64...127).contains(b) { return true }
            return false
        }

        var v6 = in6_addr()
        if inet_pton(AF_INET6, stripped, &v6) == 1 {
            let firstByte = withUnsafeBytes(of: v6) { $0[0] }
            return (firstByte & 0xfe) == 0xfc
        }

        if !lower.contains(".") { return true }
        return lower.hasSuffix(".\(mdnsTLD)")
            || lower.hasSuffix(".lan")
            || lower.hasSuffix(".home")
            || lower.hasSuffix(".home.arpa")
            || lower.hasSuffix(".internal")
            || lower.hasSuffix(".ts.net")
    }

    private static func isBlockedHomeAssistantHost(_ host: String) -> Bool {
        let lower = host.trimmingCharacters(in: CharacterSet(charactersIn: ".")).lowercased()
        let stripped = lower.trimmingCharacters(in: CharacterSet(charactersIn: "[]"))
        if lower == "localhost" || lower.hasSuffix(".localhost") { return true }

        var v4 = in_addr()
        if inet_pton(AF_INET, stripped, &v4) == 1 {
            let ip = UInt32(bigEndian: v4.s_addr)
            let a = (ip >> 24) & 0xff
            let b = (ip >> 16) & 0xff
            if a == 0 || a == 127 || (a == 169 && b == 254) || (a >= 224) {
                return true
            }
            return false
        }

        var v6 = in6_addr()
        if inet_pton(AF_INET6, stripped, &v6) == 1 {
            let bytes = withUnsafeBytes(of: v6) { Array($0) }
            let allZero = bytes.allSatisfy { $0 == 0 }
            let isLoopback = bytes.prefix(15).allSatisfy { $0 == 0 } && bytes[15] == 1
            let isLinkLocal = bytes[0] == 0xfe && (bytes[1] & 0xc0) == 0x80
            let isMulticast = bytes[0] == 0xff
            return allZero || isLoopback || isLinkLocal || isMulticast
        }
        return false
    }

    private static func canonicalizeHost(_ host: String) -> String {
        let trimmed = host.trimmingCharacters(in: CharacterSet(charactersIn: "[]")).lowercased()
        var v6 = in6_addr()
        if inet_pton(AF_INET6, trimmed, &v6) == 1 {
            var buf = [CChar](repeating: 0, count: Int(INET6_ADDRSTRLEN))
            if inet_ntop(AF_INET6, &v6, &buf, socklen_t(INET6_ADDRSTRLEN)) != nil {
                return String(decoding: buf.prefix { $0 != 0 }.map { UInt8(bitPattern: $0) }, as: UTF8.self).lowercased()
            }
        }
        return trimmed
    }

    /// Normalize and validate a user-entered or Bonjour-discovered Home Assistant origin URL.
    /// Allows `http://` on LAN/private/mDNS/Tailscale origins, requires `https://` for remote
    /// public hosts, and rejects credentials, subpaths, queries, fragments, and loopback/metadata.
    public static func normalizeHomeAssistantBaseURL(_ raw: String) throws -> URL {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty,
              trimmed.count <= 512,
              trimmed.unicodeScalars.allSatisfy({ $0.value >= 0x20 && $0.value != 0x7f && !CharacterSet.whitespacesAndNewlines.contains($0) }),
              let components = URLComponents(string: trimmed),
              let scheme = components.scheme?.lowercased(),
              scheme == "http" || scheme == "https",
              components.user == nil,
              components.password == nil,
              components.query == nil,
              components.fragment == nil,
              components.path.isEmpty || components.path == "/",
              let strictPort = UnitStore.parseStrictAuthorityPort(from: trimmed),
              let host = components.host,
              !host.isEmpty else {
            throw OAuthValidationError.invalidAuthorizeURL
        }

        if isBlockedHomeAssistantHost(host) {
            throw OAuthValidationError.unexpectedAuthorizeHost(host)
        }
        if scheme == "http" && !isLocalOrLANHomeAssistantHost(host) {
            throw OAuthValidationError.invalidAuthorizeURL
        }

        let canonicalHost = canonicalizeHost(host)
        let formattedHost = canonicalHost.contains(":") ? "[\(canonicalHost)]" : canonicalHost
        let defaultPort = (scheme == "https") ? 443 : 80
        let portSuffix: String
        if let port = strictPort, port != defaultPort {
            portSuffix = ":\(port)"
        } else {
            portSuffix = ""
        }
        guard let url = URL(string: "\(scheme)://\(formattedHost)\(portSuffix)") else {
            throw OAuthValidationError.invalidAuthorizeURL
        }
        return url
    }

    /// Verify that Quack's returned Home Assistant `authorize_url` points strictly to the
    /// user-selected Home Assistant origin (`/auth/authorize`) before opening Safari.
    public static func validateHomeAssistantAuthorizeURL(
        _ rawAuthorizeURL: String,
        expectedBaseURL: URL
    ) throws -> URL {
        let trimmed = rawAuthorizeURL.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let components = URLComponents(string: trimmed),
              let expected = URLComponents(url: expectedBaseURL, resolvingAgainstBaseURL: false),
              let scheme = components.scheme?.lowercased(),
              let expectedScheme = expected.scheme?.lowercased(),
              scheme == expectedScheme,
              components.user == nil,
              components.password == nil,
              let strictPort = UnitStore.parseStrictAuthorityPort(from: trimmed),
              let expectedPort = UnitStore.parseStrictAuthorityPort(from: expectedBaseURL.absoluteString),
              let host = components.host,
              let expectedHost = expected.host,
              canonicalizeHost(host) == canonicalizeHost(expectedHost),
              components.path == "/auth/authorize",
              let url = components.url else {
            throw OAuthValidationError.unexpectedAuthorizeHost(expectedBaseURL.host ?? "unknown")
        }
        let defaultPort = (scheme == "https") ? 443 : 80
        let actualEffectivePort = strictPort ?? defaultPort
        let expectedEffectivePort = expectedPort ?? defaultPort
        guard actualEffectivePort == expectedEffectivePort else {
            throw OAuthValidationError.unexpectedAuthorizeHost(host)
        }
        return url
    }

    /// Validate Quack's redirect callback (`quack://ha/callback?status=ok&state=...`) after
    /// Home Assistant OAuth completes on the display.
    public static func validateHomeAssistantCallback(
        url: URL,
        expectedScheme: String = "quack",
        expectedHost: String = "ha",
        expectedPath: String = "/callback",
        expectedState: String
    ) throws {
        let rawString = url.absoluteString
        guard let components = URLComponents(url: url, resolvingAgainstBaseURL: false) else {
            throw OAuthValidationError.malformedCallback
        }
        guard let strictPort = UnitStore.parseStrictAuthorityPort(from: rawString),
              strictPort == nil,
              components.scheme?.lowercased() == expectedScheme.lowercased(),
              components.host?.lowercased() == expectedHost.lowercased(),
              components.user == nil,
              components.password == nil,
              components.path == expectedPath else {
            throw OAuthValidationError.unexpectedCallbackRoute
        }

        let rawQueryItems = components.percentEncodedQueryItems ?? []
        let decodedQueryItems = components.queryItems ?? []

        let rawStateItems = rawQueryItems.filter { $0.name == "state" }
        let decodedStateItems = decodedQueryItems.filter { $0.name == "state" }
        guard rawStateItems.count == 1,
              decodedStateItems.count == 1,
              let stateValue = decodedStateItems[0].value,
              !expectedState.isEmpty,
              stateValue == expectedState else {
            throw OAuthValidationError.missingOrInvalidState
        }

        let rawStatusItems = rawQueryItems.filter { $0.name == "status" }
        let decodedStatusItems = decodedQueryItems.filter { $0.name == "status" }
        guard rawStatusItems.count == 1,
              decodedStatusItems.count == 1,
              let statusValue = decodedStatusItems[0].value else {
            throw OAuthValidationError.malformedCallback
        }

        switch statusValue {
        case "ok":
            return
        case "error":
            let reason = decodedQueryItems.first(where: { $0.name == "reason" })?.value
            throw OAuthValidationError.providerError(reason ?? "Home Assistant sign-in failed")
        default:
            throw OAuthValidationError.malformedCallback
        }
    }
}
