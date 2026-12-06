// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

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
}
