// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Foundation
import Observation

/// Parsed secondary QR pairing URL (`http://.../ ?pair=<hex>` or `?code=<hex>`).
public struct ParsedPairingQR: Hashable, Sendable {
    public let baseURL: URL
    public let code: String
    public let unitName: String?

    public init(baseURL: URL, code: String, unitName: String?) {
        self.baseURL = baseURL
        self.code = code
        self.unitName = unitName
    }

    public static func parse(_ raw: String) -> ParsedPairingQR? {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let components = URLComponents(string: trimmed),
              let scheme = components.scheme?.lowercased() else {
            return nil
        }

        let queryItems = components.queryItems ?? []
        let fragmentItems: [URLQueryItem]
        if let fragment = components.fragment, !fragment.isEmpty {
            fragmentItems = URLComponents(string: "https://fragment.invalid/?\(fragment)")?.queryItems ?? []
        } else {
            fragmentItems = []
        }

        func firstParam(_ names: [String]) -> String? {
            for name in names {
                if let val = fragmentItems.first(where: { $0.name == name })?.value, !val.isEmpty {
                    return val
                }
                if let val = queryItems.first(where: { $0.name == name })?.value, !val.isEmpty {
                    return val
                }
            }
            return nil
        }

        // Native deep link format (t3code-inspired): `quack://pair?host=https://kitchen.ts.net#code=<hex>`
        if scheme == "quack" {
            guard components.host?.lowercased() == "pair",
                  let rawHost = firstParam(["host", "url"]),
                  let targetComponents = URLComponents(string: rawHost),
                  let targetScheme = targetComponents.scheme?.lowercased(),
                  targetScheme == "http" || targetScheme == "https",
                  let targetHost = targetComponents.host, !targetHost.isEmpty,
                  let code = firstParam(["code", "pair", "token"]) else {
                return nil
            }
            var baseComponents = URLComponents()
            baseComponents.scheme = targetScheme
            baseComponents.host = targetHost
            baseComponents.port = targetComponents.port
            baseComponents.path = "/"
            guard let baseURL = baseComponents.url else { return nil }
            return ParsedPairingQR(baseURL: baseURL, code: code, unitName: firstParam(["name"]))
        }

        guard (scheme == "http" || scheme == "https"),
              let host = components.host, !host.isEmpty,
              let code = firstParam(["pair", "code", "token"]) else {
            return nil
        }
        let unitName = firstParam(["name"])

        var baseComponents = URLComponents()
        baseComponents.scheme = scheme
        baseComponents.host = host
        baseComponents.port = components.port
        baseComponents.path = "/"
        guard let baseURL = baseComponents.url else { return nil }

        return ParsedPairingQR(baseURL: baseURL, code: code, unitName: unitName)
    }
}

/// Deterministic state machine for zero-QR Google-Nest-style 6-digit tap-to-approve pairing.
public enum TapPairingPhase: Equatable, Sendable {
    case idle
    case requesting
    case awaitingApproval(code: String, expiresAt: Date)
    case approved(SavedUnit)
    case denied
    case expired
    case failed(String)
}

@MainActor
@Observable
public final class TapPairingController {
    public private(set) var phase: TapPairingPhase = .idle
    public private(set) var remainingSeconds: Int = 0
    public private(set) var suggestedLanguage: SuggestedLanguage?

    private let apiClient: any QuackAPIClientProtocol
    private let pollIntervalNanoseconds: UInt64
    private var activeTask: Task<Void, Never>?
    private var generation: UInt64 = 0

    public init(
        apiClient: any QuackAPIClientProtocol = QuackAPIClient.shared,
        pollIntervalNanoseconds: UInt64 = 1_200_000_000
    ) {
        self.apiClient = apiClient
        self.pollIntervalNanoseconds = pollIntervalNanoseconds
    }

    public func injectDemoAwaitingApproval(code: String = "482 917", remainingSeconds: Int = 108) {
        cancel()
        self.remainingSeconds = remainingSeconds
        self.phase = .awaitingApproval(
            code: code,
            expiresAt: Date().addingTimeInterval(TimeInterval(remainingSeconds))
        )
    }

    public func startPairing(
        unit: DiscoveredUnit,
        deviceName: String,
        preferredLanguages: [String] = Locale.preferredLanguages,
        timeZone: String = TimeZone.current.identifier,
        unitStore: UnitStore
    ) {
        cancel()
        guard let baseURL = unit.baseURL else {
            phase = .failed("Unable to resolve a local address for \(unit.displayName).")
            return
        }

        generation &+= 1
        let myGeneration = generation
        phase = .requesting
        suggestedLanguage = nil

        activeTask = Task { [weak self] in
            guard let self else { return }
            do {
                let req = try await self.apiClient.requestTapPairing(
                    baseURL: baseURL,
                    deviceName: deviceName,
                    preferredLanguages: preferredLanguages,
                    timeZone: timeZone
                )
                guard !Task.isCancelled, self.generation == myGeneration else { return }
                let expiresAt = Date(timeIntervalSince1970: TimeInterval(req.expiresAt))
                self.remainingSeconds = max(0, Int(expiresAt.timeIntervalSinceNow.rounded(.up)))
                self.phase = .awaitingApproval(code: req.verificationCode, expiresAt: expiresAt)

                while !Task.isCancelled, self.generation == myGeneration {
                    let left = Int(expiresAt.timeIntervalSinceNow.rounded(.up))
                    self.remainingSeconds = max(0, left)
                    if left <= 0 {
                        self.phase = .expired
                        return
                    }

                    try await Task.sleep(nanoseconds: self.pollIntervalNanoseconds)
                    guard !Task.isCancelled, self.generation == myGeneration else { return }

                    do {
                        let poll = try await self.apiClient.pollTapPairing(
                            baseURL: baseURL,
                            requestId: req.requestId,
                            pollToken: req.pollToken
                        )
                        guard !Task.isCancelled, self.generation == myGeneration else { return }
                        switch poll.status {
                        case "pending":
                            if let updatedExpiry = poll.expiresAt {
                                let updatedDate = Date(timeIntervalSince1970: TimeInterval(updatedExpiry))
                                self.remainingSeconds = max(0, Int(updatedDate.timeIntervalSinceNow.rounded(.up)))
                            }
                        case "approved":
                            guard let token = poll.token, !token.isEmpty else {
                                self.phase = .failed("Pairing approved, but the display did not issue a session token.")
                                return
                            }
                            self.suggestedLanguage = poll.suggestedLanguage
                            let info = try? await self.apiClient.fetchInfo(baseURL: baseURL, bearerToken: token)
                            guard !Task.isCancelled, self.generation == myGeneration else { return }
                            let bonjourName: String? = (unit.explicitBaseURL == nil && !unit.serviceName.isEmpty) ? unit.serviceName : nil
                            let saved = try unitStore.registerPairedUnit(
                                unitId: info?.unitId ?? unit.probedInfo?.unitId ?? unit.id,
                                friendlyName: info?.name ?? unit.displayName,
                                bonjourServiceName: bonjourName,
                                endpointURL: baseURL,
                                bearerToken: token,
                                firmwareVersion: info?.version ?? unit.firmwareVersion,
                                homeGroup: unit.preferredHomeGroup,
                                homeId: unit.preferredHomeId
                            )
                            var learned = info?.endpoints ?? []
                            if let friendly = info?.friendlyUrl, !friendly.isEmpty {
                                learned.append(DirectEndpointSummary(kind: "lan", url: friendly))
                            }
                            if !learned.isEmpty {
                                unitStore.mergeLearnedRoutes(for: saved.id, reported: learned)
                            }
                            self.phase = .approved(saved)
                            return
                        case "denied":
                            self.phase = .denied
                            return
                        case "expired":
                            self.phase = .expired
                            return
                        default:
                            break
                        }
                    } catch QuackAPIError.denied {
                        guard self.generation == myGeneration else { return }
                        self.phase = .denied
                        return
                    } catch QuackAPIError.expired {
                        guard self.generation == myGeneration else { return }
                        self.phase = .expired
                        return
                    } catch is CancellationError {
                        return
                    } catch {
                        guard !Task.isCancelled, self.generation == myGeneration else { return }
                        self.phase = .failed(error.localizedDescription)
                        return
                    }
                }
            } catch is CancellationError {
                return
            } catch {
                guard !Task.isCancelled, self.generation == myGeneration else { return }
                self.phase = .failed(error.localizedDescription)
            }
        }
    }

    public func claimQRCode(
        rawPayload: String,
        deviceName: String,
        preferredLanguages: [String] = Locale.preferredLanguages,
        timeZone: String = TimeZone.current.identifier,
        unitStore: UnitStore
    ) async throws -> SavedUnit {
        guard let parsed = ParsedPairingQR.parse(rawPayload) else {
            throw QuackAPIError.invalidEndpoint
        }
        let response = try await apiClient.claimQRPairing(
            baseURL: parsed.baseURL,
            code: parsed.code,
            deviceName: deviceName,
            preferredLanguages: preferredLanguages,
            timeZone: timeZone
        )
        guard let token = response.resolvedToken else {
            throw QuackAPIError.decodingFailed("missing bearer token")
        }
        try Task.checkCancellation()
        let info = try? await apiClient.fetchInfo(baseURL: parsed.baseURL, bearerToken: token)
        try Task.checkCancellation()
        let friendlyName = info?.name ?? response.unitName ?? response.name ?? parsed.unitName ?? "Quack Display"
        let unitId = info?.unitId ?? response.unitId
        let saved = try unitStore.registerPairedUnit(
            unitId: unitId,
            friendlyName: friendlyName,
            bonjourServiceName: nil,
            endpointURL: parsed.baseURL,
            bearerToken: token,
            firmwareVersion: info?.version
        )
        var learned = info?.endpoints ?? []
        if let friendly = info?.friendlyUrl, !friendly.isEmpty {
            learned.append(DirectEndpointSummary(kind: "lan", url: friendly))
        }
        if !learned.isEmpty {
            unitStore.mergeLearnedRoutes(for: saved.id, reported: learned)
        }
        return saved
    }

    public func cancel() {
        generation &+= 1
        activeTask?.cancel()
        activeTask = nil
    }
}
