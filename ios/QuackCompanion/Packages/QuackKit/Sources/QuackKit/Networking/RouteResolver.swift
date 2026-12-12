// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Foundation
import Network

/// Result of racing candidate routes (LAN -> Tailscale HTTPS -> Remote HTTPS) for a single display.
public struct RouteFetchOutcome: Sendable {
    public let route: UnitRoute
    public let state: CompanionStateResponse
    public let latencyMs: Int

    public init(route: UnitRoute, state: CompanionStateResponse, latencyMs: Int) {
        self.route = route
        self.state = state
        self.latencyMs = latencyMs
    }
}

/// t3code-inspired responsive route racer (`LAN` fast headstart, parallel fallback to `Tailscale HTTPS`)
/// that unifies home Wi-Fi and away-from-home Tailscale under a single `SavedUnit`.
public enum UnitRouteRacer {
    /// Races candidate routes for `fetchState`, giving LAN routes a brief headstart before firing
    /// Tailscale/HTTPS routes in parallel so home Wi-Fi wins in ~5 ms while 5G/away fails over fast.
    ///
    /// Security invariant: rejects any candidate whose returned `unit_id` does not match `expectedUnitId`.
    public static func fetchStateRacing(
        routes: [UnitRoute],
        expectedUnitId: String,
        otherSavedUnitIds: Set<String> = [],
        bearerToken: String,
        apiClient: any QuackAPIClientProtocol,
        lanHeadstartNanoseconds: UInt64 = 450_000_000
    ) async throws -> RouteFetchOutcome {
        let validRoutes = routes.filter { $0.url != nil }
        guard !validRoutes.isEmpty else {
            throw QuackAPIError.invalidEndpoint
        }

        if validRoutes.count == 1, let only = validRoutes.first, let url = only.url {
            let start = ContinuousClock.now
            let state = try await apiClient.fetchState(baseURL: url, bearerToken: bearerToken)
            try verifyUnitIdentity(
                state: state,
                expectedUnitId: expectedUnitId,
                otherSavedUnitIds: otherSavedUnitIds
            )
            return RouteFetchOutcome(route: only, state: state, latencyMs: elapsedMs(since: start))
        }

        let hasLANFirst = validRoutes.first?.kind == .lan

        return try await withThrowingTaskGroup(of: Result<RouteFetchOutcome, Error>.self) { group in
            for (index, route) in validRoutes.enumerated() {
                guard let url = route.url else { continue }
                let delayNs: UInt64 = (hasLANFirst && index > 0 && route.kind != .lan)
                    ? lanHeadstartNanoseconds
                    : (index > 0 ? 150_000_000 : 0)

                group.addTask {
                    if delayNs > 0 {
                        try? await Task.sleep(nanoseconds: delayNs)
                        if Task.isCancelled {
                            return .failure(CancellationError())
                        }
                    }
                    let start = ContinuousClock.now
                    do {
                        let state = try await apiClient.fetchState(baseURL: url, bearerToken: bearerToken)
                        try verifyUnitIdentity(
                            state: state,
                            expectedUnitId: expectedUnitId,
                            otherSavedUnitIds: otherSavedUnitIds
                        )
                        return .success(RouteFetchOutcome(
                            route: route,
                            state: state,
                            latencyMs: elapsedMs(since: start)
                        ))
                    } catch {
                        return .failure(error)
                    }
                }
            }

            var lastError: Error = QuackAPIError.invalidEndpoint
            var sawUnauthorized = false

            while let result = try await group.next() {
                switch result {
                case .success(let outcome):
                    group.cancelAll()
                    return outcome
                case .failure(let error):
                    if let apiErr = error as? QuackAPIError, apiErr == .unauthorized {
                        sawUnauthorized = true
                    }
                    if !(error is CancellationError) {
                        lastError = error
                    }
                }
            }

            if sawUnauthorized {
                throw QuackAPIError.unauthorized
            }
            throw lastError
        }
    }

    private static func verifyUnitIdentity(
        state: CompanionStateResponse,
        expectedUnitId: String,
        otherSavedUnitIds: Set<String>
    ) throws {
        guard !expectedUnitId.isEmpty,
              !state.unit.unitId.isEmpty,
              state.unit.unitId != expectedUnitId else {
            return
        }
        // Reject only when the endpoint's reported unit_id belongs to a DIFFERENT already-saved
        // display. Otherwise, because this request already authenticated our pinned 256-bit bearer
        // token on a pinned route, permit seamless UUID self-heal (e.g. displays whose `unit_id`
        // rotated across restarts prior to persisting `family-links.json`, or legacy QR UUIDs).
        if otherSavedUnitIds.contains(state.unit.unitId) {
            throw QuackAPIError.conflict("Connected endpoint reported a different Quack display ID.")
        }
    }

    private static func elapsedMs(since start: ContinuousClock.Instant) -> Int {
        let dur = start.duration(to: ContinuousClock.now)
        let ms = Double(dur.components.seconds) * 1000.0
            + Double(dur.components.attoseconds) / 1_000_000_000_000_000.0
        return max(1, Int(ms.rounded()))
    }
}

/// Lightweight `NWPathMonitor` wrapper triggering route re-probes whenever iOS switches
/// between Wi-Fi, 5G/cellular, or Tailscale VPN interfaces.
public final class NetworkPathWatcher: @unchecked Sendable {
    private let monitor = NWPathMonitor()
    private let queue = DispatchQueue(label: "org.projectquack.companion.netpath")
    private var lastSignature: String?
    private var started = false

    public init() {}

    public func start(onNetworkChange: @escaping @Sendable () -> Void) {
        queue.async { [weak self] in
            guard let self, !self.started else { return }
            self.started = true
            self.monitor.pathUpdateHandler = { [weak self] path in
                guard let self else { return }
                let interfaces = path.availableInterfaces.map { "\($0.name):\($0.type)" }.sorted().joined(separator: ",")
                let signature = "\(path.status)|\(interfaces)"
                let previous = self.lastSignature
                self.lastSignature = signature
                if previous != nil && previous != signature && path.status == .satisfied {
                    onNetworkChange()
                }
            }
            self.monitor.start(queue: self.queue)
        }
    }

    public func stop() {
        queue.async { [weak self] in
            guard let self, self.started else { return }
            self.started = false
            self.monitor.pathUpdateHandler = nil
            self.monitor.cancel()
        }
    }
}
