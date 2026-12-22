// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

#if DEBUG
import CryptoKit
import Foundation
import QuackKit

/// A signed developer launch can approve specific, independently inventoried
/// manifests. Never accept this authority from URLs, defaults or the display.
struct PhotoRepairLaunch: Decodable {
    let expires: TimeInterval
    let manifests: Set<String>

    static var requested: Self? {
        guard let value = ProcessInfo.processInfo.environment["QUACK_PHOTO_REPAIR"] else { return nil }
        return try? JSONDecoder().decode(Self.self, from: Data(value.utf8))
    }

    static func digest(unitId: String, manifest: SyncedAssetsManifest) -> String {
        let fields = [unitId, manifest.slug ?? ""] + manifest.assets.map(\.assetId).sorted()
        return SHA256.hash(data: Data(fields.joined(separator: "\n").utf8)).map { String(format: "%02x", $0) }.joined()
    }

    func approves(unitId: String, manifest: SyncedAssetsManifest, now: Date = .now) -> Bool {
        let remaining = expires - now.timeIntervalSince1970
        guard remaining > 0, remaining <= 600,
              !manifest.assets.contains(where: { $0.assetId.contains("\n") }) else { return false }
        return manifests.contains(Self.digest(unitId: unitId, manifest: manifest))
    }

    @MainActor
    func run(on coordinator: FlockCoordinator) async {
        var counts = ["expires": Int(expires), "verified": 0, "uploaded": 0]
        func record(_ key: String) {
            counts[key, default: 0] += 1
            let file = URL.cachesDirectory.appending(path: "PhotoRepair.json")
            try? JSONEncoder().encode(counts).write(to: file, options: [.atomic, .completeFileProtection])
        }
        record("started")
        defer { record("finished") }
        guard PhotoKitSyncBridge.authorizationState() == .authorized else { return record("permission") }
        let store = coordinator.unitStore
        for unit in store.savedUnits {
            guard !Task.isCancelled else { return }
            guard let token = store.token(for: unit.id) else { record("pairing"); continue }
            do {
                let live = try await UnitRouteRacer.fetchStateRacing(
                    routes: store.orderedCandidateRoutes(for: unit), expectedUnitId: unit.id,
                    bearerToken: token, apiClient: coordinator.apiClient
                )
                guard live.state.isOwner, live.state.unit.unitId == unit.id, let url = live.route.url else {
                    record("owner"); continue
                }
                store.recordRouteSuccess(for: unit.id, url: url, latencyMs: live.latencyMs)
                record("connected")
                for source in live.state.screensaver.albums {
                    guard !Task.isCancelled else { return }
                    guard AlbumRecovery.source(in: live.state, unitId: unit.id, albumId: source.id) != nil,
                          let slug = source.companionSlug,
                          !unit.linkedAlbums.contains(where: { $0.slug == slug }) else { continue }
                    let manifest = try await coordinator.apiClient.fetchSyncedManifest(
                        baseURL: url, bearerToken: token, albumSlug: slug
                    )
                    guard approves(unitId: unit.id, manifest: manifest) else { record("unapproved"); continue }
                    record("approved")
                    switch await coordinator.repairAlbum(unitId: unit.id, albumId: source.id, approvedManifest: manifest) {
                    case .success(let summary):
                        counts["uploaded", default: 0] += summary.uploaded
                        record("verified")
                    case .failure(let error):
                        record((error as? AlbumRepairFailure)?.rawValue ?? "failed")
                    }
                }
            } catch { record("connectionError") }
        }
    }
}
#endif
