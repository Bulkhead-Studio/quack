// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

import AuthenticationServices
import Foundation
import UIKit

struct OAuthResult: Codable, Sendable {
    let code: String
    let state: String?
    let callbackUrl: String
}

enum OAuthSessionError: Error, LocalizedError {
    case invalidAuthorizeURL
    case invalidCallbackScheme
    case failedToStart
    case cancelled
    case malformedCallback
    case providerError(String)

    var errorDescription: String? {
        switch self {
        case .invalidAuthorizeURL:
            return "Invalid OAuth authorization URL."
        case .invalidCallbackScheme:
            return "Invalid OAuth callback scheme."
        case .failedToStart:
            return "Unable to start authentication session."
        case .cancelled:
            return "Sign-in was cancelled."
        case .malformedCallback:
            return "OAuth callback did not contain an authorization code."
        case .providerError(let message):
            return "Authentication failed: \(message)"
        }
    }
}

@MainActor
final class OAuthSessionBridge: NSObject, ASWebAuthenticationPresentationContextProviding {
    private var activeSession: ASWebAuthenticationSession?

    func startOAuth(authorizeURLString: String, callbackScheme: String = "quack") async throws -> OAuthResult {
        guard let authorizeURL = URL(string: authorizeURLString),
              let scheme = authorizeURL.scheme?.lowercased(),
              scheme == "https" || scheme == "http" else {
            throw OAuthSessionError.invalidAuthorizeURL
        }

        let trimmedScheme = callbackScheme.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmedScheme.isEmpty else {
            throw OAuthSessionError.invalidCallbackScheme
        }

        return try await withCheckedThrowingContinuation { continuation in
            let once = OnceFlag()
            let resumeOnce: @MainActor @Sendable (Result<OAuthResult, Error>) -> Void = { [weak self] result in
                guard once.tryTrigger() else { return }
                self?.activeSession = nil
                continuation.resume(with: result)
            }

            let session = ASWebAuthenticationSession(
                url: authorizeURL,
                callbackURLScheme: trimmedScheme
            ) { callbackURL, error in
                Task { @MainActor in
                    if let error {
                        let nsError = error as NSError
                        if nsError.domain == ASWebAuthenticationSessionErrorDomain &&
                            nsError.code == ASWebAuthenticationSessionError.canceledLogin.rawValue {
                            resumeOnce(.failure(OAuthSessionError.cancelled))
                        } else {
                            resumeOnce(.failure(error))
                        }
                        return
                    }

                    guard let callbackURL else {
                        resumeOnce(.failure(OAuthSessionError.malformedCallback))
                        return
                    }

                    do {
                        let parsed = try Self.parseCallback(url: callbackURL)
                        resumeOnce(.success(parsed))
                    } catch {
                        resumeOnce(.failure(error))
                    }
                }
            }

            session.presentationContextProvider = self
            // Allow Safari Keychain, Face ID, and Passkeys during family sign-in.
            session.prefersEphemeralWebBrowserSession = false
            self.activeSession = session

            if !session.start() {
                resumeOnce(.failure(OAuthSessionError.failedToStart))
            }
        }
    }

    func presentationAnchor(for session: ASWebAuthenticationSession) -> ASPresentationAnchor {
        let scenes = UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }
        if let activeKeyWindow = scenes
            .first(where: { $0.activationState == .foregroundActive })?
            .windows
            .first(where: { $0.isKeyWindow }) {
            return activeKeyWindow
        }
        if let anyWindow = scenes.flatMap(\.windows).first(where: { $0.isKeyWindow })
            ?? scenes.flatMap(\.windows).first {
            return anyWindow
        }
        return ASPresentationAnchor()
    }

    private static func parseCallback(url: URL) throws -> OAuthResult {
        guard let components = URLComponents(url: url, resolvingAgainstBaseURL: false) else {
            throw OAuthSessionError.malformedCallback
        }

        var items: [String: String] = [:]
        for item in components.queryItems ?? [] {
            if let value = item.value {
                items[item.name] = value
            }
        }

        if let errorCode = items["error"], !errorCode.isEmpty {
            let description = items["error_description"] ?? errorCode
            throw OAuthSessionError.providerError(description)
        }

        guard let code = items["code"], !code.isEmpty else {
            throw OAuthSessionError.malformedCallback
        }

        return OAuthResult(
            code: code,
            state: items["state"],
            callbackUrl: url.absoluteString
        )
    }
}
