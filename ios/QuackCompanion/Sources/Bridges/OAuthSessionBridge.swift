// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan
// SPDX-FileCopyrightText: 2026 Andrea Mattera

import AuthenticationServices
import Foundation
import QuackKit
import UIKit

public enum OAuthSessionError: Error, LocalizedError, Sendable {
    case sessionAlreadyActive
    case failedToStart
    case cancelled
    case validation(OAuthValidationError)

    public var errorDescription: String? {
        switch self {
        case .sessionAlreadyActive: "A sign-in session is already open."
        case .failedToStart: "Unable to start authentication session."
        case .cancelled: "Sign-in was cancelled."
        case .validation(let err): err.localizedDescription
        }
    }
}

@MainActor
public final class OAuthSessionBridge: NSObject, ASWebAuthenticationPresentationContextProviding {
    private var activeSession: ASWebAuthenticationSession?
    private var activeSessionId: UUID?

    public func startOAuth(
        authorizeURLString: String,
        provider: String,
        expectedState: String,
        callbackScheme: String = "quack",
        callbackHost: String = "oauth",
        callbackPath: String = "/callback"
    ) async throws -> ValidatedOAuthCallback {
        guard activeSession == nil else {
            throw OAuthSessionError.sessionAlreadyActive
        }

        let authorizeURL: URL
        do {
            authorizeURL = try OAuthValidator.validateAuthorizeURL(
                authorizeURLString,
                allowedHosts: OAuthValidator.allowedHosts(forProvider: provider)
            )
        } catch let validationError as OAuthValidationError {
            throw OAuthSessionError.validation(validationError)
        }

        let trimmedScheme = callbackScheme.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmedScheme.isEmpty else {
            throw OAuthSessionError.validation(.invalidCallbackScheme)
        }

        let sessionId = UUID()
        return try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { continuation in
                let once = OnceFlag()
                let resumeOnce: @MainActor @Sendable (Result<ValidatedOAuthCallback, Error>) -> Void = { [weak self] result in
                    guard once.tryTrigger() else { return }
                    if self?.activeSessionId == sessionId {
                        self?.activeSession = nil
                        self?.activeSessionId = nil
                    }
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
                            resumeOnce(.failure(OAuthSessionError.validation(.malformedCallback)))
                            return
                        }

                        do {
                            let parsed = try OAuthValidator.validateCallback(
                                url: callbackURL,
                                expectedScheme: trimmedScheme,
                                expectedHost: callbackHost,
                                expectedPath: callbackPath,
                                expectedState: expectedState
                            )
                            resumeOnce(.success(parsed))
                        } catch let validationError as OAuthValidationError {
                            resumeOnce(.failure(OAuthSessionError.validation(validationError)))
                        } catch {
                            resumeOnce(.failure(error))
                        }
                    }
                }

                session.presentationContextProvider = self
                session.prefersEphemeralWebBrowserSession = false
                self.activeSession = session
                self.activeSessionId = sessionId

                if !session.start() {
                    resumeOnce(.failure(OAuthSessionError.failedToStart))
                }
            }
        } onCancel: { [weak self] in
            Task { @MainActor [weak self] in
                guard let self, self.activeSessionId == sessionId else { return }
                self.activeSession?.cancel()
                self.activeSession = nil
                self.activeSessionId = nil
            }
        }
    }

    public func cancelActiveSession() {
        activeSession?.cancel()
        activeSession = nil
        activeSessionId = nil
    }

    /// Launch Home Assistant IndieAuth OAuth2 in `ASWebAuthenticationSession`.
    /// Verifies the returned authorize URL strictly matches the user-selected Home Assistant origin,
    /// and validates Quack's final `quack://ha/callback?status=ok&state=...` redirect.
    public func startHomeAssistantOAuth(
        authorizeURLString: String,
        expectedBaseURL: URL,
        expectedState: String,
        callbackScheme: String = "quack",
        callbackHost: String = "ha",
        callbackPath: String = "/callback"
    ) async throws {
        guard activeSession == nil else {
            throw OAuthSessionError.sessionAlreadyActive
        }

        let authorizeURL: URL
        do {
            authorizeURL = try OAuthValidator.validateHomeAssistantAuthorizeURL(
                authorizeURLString,
                expectedBaseURL: expectedBaseURL
            )
        } catch let validationError as OAuthValidationError {
            throw OAuthSessionError.validation(validationError)
        }

        let trimmedScheme = callbackScheme.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmedScheme.isEmpty else {
            throw OAuthSessionError.validation(.invalidCallbackScheme)
        }

        let sessionId = UUID()
        try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Void, Error>) in
                let once = OnceFlag()
                let resumeOnce: @MainActor @Sendable (Result<Void, Error>) -> Void = { [weak self] result in
                    guard once.tryTrigger() else { return }
                    if self?.activeSessionId == sessionId {
                        self?.activeSession = nil
                        self?.activeSessionId = nil
                    }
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
                            resumeOnce(.failure(OAuthSessionError.validation(.malformedCallback)))
                            return
                        }

                        do {
                            try OAuthValidator.validateHomeAssistantCallback(
                                url: callbackURL,
                                expectedScheme: trimmedScheme,
                                expectedHost: callbackHost,
                                expectedPath: callbackPath,
                                expectedState: expectedState
                            )
                            resumeOnce(.success(()))
                        } catch let validationError as OAuthValidationError {
                            resumeOnce(.failure(OAuthSessionError.validation(validationError)))
                        } catch {
                            resumeOnce(.failure(error))
                        }
                    }
                }

                session.presentationContextProvider = self
                session.prefersEphemeralWebBrowserSession = false
                self.activeSession = session
                self.activeSessionId = sessionId

                if !session.start() {
                    resumeOnce(.failure(OAuthSessionError.failedToStart))
                }
            }
        } onCancel: { [weak self] in
            Task { @MainActor [weak self] in
                guard let self, self.activeSessionId == sessionId else { return }
                self.activeSession?.cancel()
                self.activeSession = nil
                self.activeSessionId = nil
            }
        }
    }

    public func presentationAnchor(for session: ASWebAuthenticationSession) -> ASPresentationAnchor {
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
}
