// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Foundation
import Testing
@testable import QuackKit

@Suite("Flock Discovery, UnitStore & Photo Delta Planner")
struct FlockDiscoveryAndStoreTests {
    @Test("UnitStore separates paired vs unpaired Wi-Fi displays and binds credentials strictly to verified unit IDs")
    @MainActor
    func unitStoreEndpointAndUnpairedDetection() throws {
        let tokenStore = InMemoryTokenStore()
        let suite = UserDefaults(suiteName: "quack.test.store.\(UUID().uuidString)")!
        let store = UnitStore(defaults: suite, tokenStore: tokenStore)

        let kitchen = try store.registerPairedUnit(
            unitId: "u-kitchen",
            friendlyName: "Kitchen",
            bonjourServiceName: "Kitchen",
            endpointURL: URL(string: "http://192.0.2.10:8080/")!,
            bearerToken: "tok-k-1",
            firmwareVersion: "0.3.2"
        )

        // Impostor display sharing the exact same room friendly name ("Kitchen") with a different unit_id.
        let impostorKitchen = DiscoveredUnit(
            id: "Kitchen-2",
            serviceName: "Kitchen-2",
            friendlyName: "Kitchen",
            host: "192.0.2.99",
            port: 8080,
            probedInfo: UnitInfoResponse(name: "Kitchen", unitId: "u-impostor", friendlyUrl: nil, version: "0.3.2", paired: false, role: nil)
        )
        // Unauthenticated Bonjour claiming the SAME unit_id on a DIFFERENT IP MUST NOT hijack credentials.
        let movedOrSpoofedKitchen = DiscoveredUnit(
            id: "Kitchen-new",
            serviceName: "Kitchen",
            friendlyName: "Kitchen",
            host: "192.0.2.20",
            port: 8080,
            probedInfo: UnitInfoResponse(name: "Kitchen", unitId: "u-kitchen", friendlyUrl: nil, version: "0.3.3", paired: true, role: .owner)
        )
        let matchingOriginKitchen = DiscoveredUnit(
            id: "Kitchen",
            serviceName: "Kitchen",
            friendlyName: "Kitchen",
            host: "192.0.2.10",
            port: 8080,
            probedInfo: UnitInfoResponse(name: "Kitchen Main", unitId: "u-kitchen", friendlyUrl: nil, version: "0.3.3", paired: true, role: .owner)
        )
        let bedroom = DiscoveredUnit(
            id: "Bedroom",
            serviceName: "Bedroom",
            friendlyName: "Bedroom",
            host: "192.0.2.21",
            port: 8080,
            probedInfo: UnitInfoResponse(name: "Bedroom", unitId: "u-bedroom", friendlyUrl: nil, version: "0.3.2", paired: false, role: nil)
        )

        // Credentials stay strictly pinned to the paired origin (192.0.2.10) even when impostor or moved IP advertises u-kitchen.
        #expect(store.resolveConnectionURL(for: kitchen, discovered: [impostorKitchen, movedOrSpoofedKitchen, bedroom])?.absoluteString == "http://192.0.2.10:8080/")
        #expect(store.matchingSavedUnit(for: impostorKitchen) == nil)
        #expect(store.matchingSavedUnit(for: movedOrSpoofedKitchen) == nil)

        // refreshDiscoveredMatch NEVER overwrites lastKnownEndpointURLString from unauthenticated Bonjour.
        store.refreshDiscoveredMatch([movedOrSpoofedKitchen])
        #expect(store.savedUnits.first?.lastKnownEndpointURLString == "http://192.0.2.10:8080/")

        // When the EXACT paired origin matches, passive metadata refreshes safely and it is recognized as paired.
        let discovered = [impostorKitchen, matchingOriginKitchen, bedroom]
        let unpaired = store.unpairedDiscoveredUnits(from: discovered)
        #expect(unpaired.count == 2)
        #expect(Set(unpaired.map(\.stableUnitId)) == ["u-impostor", "u-bedroom"])

        store.refreshDiscoveredMatch(discovered)
        #expect(store.savedUnits.first?.friendlyName == "Kitchen Main")
        #expect(store.savedUnits.first?.lastKnownVersion == "0.3.3")

        // Remote HTTPS unit NEVER downgrades to HTTP even after LAN discovery comes and goes.
        let remoteUnit = try store.addRemoteUnit(
            friendlyName: "Parents",
            remoteURL: URL(string: "https://parents.quack.example/sub")!,
            bearerToken: "tok-rem-1",
            homeGroup: .linkedHome
        )
        let lanSameId = DiscoveredUnit(
            id: remoteUnit.id,
            serviceName: "Parents",
            friendlyName: "Parents",
            host: "192.0.2.50",
            port: 8080,
            probedInfo: UnitInfoResponse(name: "Parents", unitId: remoteUnit.id, friendlyUrl: nil, version: "0.3.2", paired: true, role: .owner)
        )
        store.refreshDiscoveredMatch([lanSameId])
        #expect(store.resolveConnectionURL(for: remoteUnit, discovered: [lanSameId])?.absoluteString == "https://parents.quack.example/sub")
        #expect(store.resolveConnectionURL(for: remoteUnit, discovered: [])?.absoluteString == "https://parents.quack.example/sub")

        // Canonical calendar source label persists across foreground & background syncs.
        store.updateCalendarSync(
            unitId: kitchen.id,
            enabled: true,
            calendarIds: ["cal-1"],
            shareWithLinked: false,
            sourceLabel: "iPhone (dev-1)"
        )
        #expect(store.savedUnits.first(where: { $0.id == kitchen.id })?.calendarSourceLabel == "iPhone (dev-1)")
    }

    @Test("UnitStore.sanitizeRemoteURL enforces HTTPS-only, valid port bounds, and strips credentials/queries/fragments")
    func remoteURLSanitization() {
        #expect(UnitStore.sanitizeRemoteURL("https://quack.example")?.absoluteString == "https://quack.example/")
        #expect(UnitStore.sanitizeRemoteURL("https://quack.example:8443/home")?.absoluteString == "https://quack.example:8443/home")
        #expect(UnitStore.sanitizeRemoteURL("http://quack.example") == nil)
        #expect(UnitStore.sanitizeRemoteURL("https://quack.example:65536") == nil)
        #expect(UnitStore.sanitizeRemoteURL("https://quack.example:99999999999999999999") == nil)
        #expect(UnitStore.sanitizeRemoteURL("https://quack.example:/") == nil)
        #expect(UnitStore.sanitizeRemoteURL("https://quack.example:0") == nil)
        #expect(UnitStore.sanitizeRemoteURL("https://user:pass@quack.example") == nil)
        #expect(UnitStore.sanitizeRemoteURL("https://quack.example/?foo=bar") == nil)
        #expect(UnitStore.sanitizeRemoteURL("https://quack.example/#frag") == nil)

        // DiscoveredUnit(explicitBaseURL:) safely handles out-of-range ports without trapping.
        let weirdURL = URL(string: "https://quack.example:65536/path")!
        let safeDiscovered = DiscoveredUnit(id: "r1", serviceName: "", friendlyName: "R", explicitBaseURL: weirdURL)
        #expect(safeDiscovered.port == 443)
    }

    @Test("PhotoDeltaPlan uploads new assets, skips unchanged, revokes deleted assets, and protects limited access")
    func photoDeltaPlannerDiffsAccurately() {
        let plan = PhotoDeltaPlan.compute(
            localAssetIds: ["a1", "a2", "a3", "a2"], // includes duplicate local ID
            remoteAssetIds: ["a1", "stale-1", "stale-2"]
        )
        #expect(plan.assetIdsToUpload == ["a2", "a3"])
        #expect(plan.assetIdsToDelete == ["stale-1", "stale-2"])
        #expect(plan.totalOperations == 4)
        #expect(!plan.isUpToDate)

        // Under `.limited` PhotoKit access (allowDeletions == false), remote photos are NEVER deleted.
        let limitedPlan = PhotoDeltaPlan.compute(
            localAssetIds: ["a2"],
            remoteAssetIds: ["a1", "stale-1"],
            allowDeletions: false
        )
        #expect(limitedPlan.assetIdsToUpload == ["a2"])
        #expect(limitedPlan.assetIdsToDelete.isEmpty)

        let synced = PhotoDeltaPlan.compute(localAssetIds: ["a1", "a2"], remoteAssetIds: ["a1", "a2"])
        #expect(synced.isUpToDate)
    }

    @Test("LinkedAlbum slug generation is deterministic, ASCII-safe, and bounded")
    func albumSlugGeneration() {
        let slug = LinkedAlbum.makeSlug(label: "Summer Trip 2026!", identifier: "local-id-123")
        #expect(slug.hasPrefix("summer-trip-2026-"))
        #expect(slug.count <= 48)
        #expect(slug == LinkedAlbum.makeSlug(label: "Summer Trip 2026!", identifier: "local-id-123"))

        let hebrewSlug = LinkedAlbum.makeSlug(label: "חופשה משפחתית", identifier: "local-he-1")
        #expect(hebrewSlug.hasPrefix("album-"))
    }

    @Test("Unified multi-route learning merges Tailscale HTTPS onto LAN unit while blocking HTTP downgrade on HTTPS-only units")
    @MainActor
    func unifiedMultiRouteLearningAndSecurity() throws {
        final class CountingTokenStore: TokenStoreProtocol, @unchecked Sendable {
            private let lock = NSLock()
            private var backing: [String: String] = [:]
            var loadCount = 0

            func saveToken(_ token: String, for unitId: String) throws {
                lock.lock(); backing[unitId] = token; lock.unlock()
            }
            func loadToken(for unitId: String) -> String? {
                lock.lock(); defer { lock.unlock() }
                loadCount += 1
                return backing[unitId]
            }
            func deleteToken(for unitId: String) {
                lock.lock(); backing.removeValue(forKey: unitId); lock.unlock()
            }
        }

        let tokenStore = CountingTokenStore()
        let suite = UserDefaults(suiteName: "quack.test.routes.\(UUID().uuidString)")!
        let store = UnitStore(defaults: suite, tokenStore: tokenStore)

        let kitchen = try store.registerPairedUnit(
            unitId: "u-kitchen",
            friendlyName: "Kitchen",
            bonjourServiceName: "Kitchen",
            endpointURL: URL(string: "http://192.0.2.10:8080/")!,
            bearerToken: "tok-k-1"
        )

        // In-memory Keychain cache prevents repeated SecItemCopyMatching IPC on SwiftUI renders.
        let beforeLoads = tokenStore.loadCount
        _ = store.hasToken(for: kitchen.id)
        _ = store.token(for: kitchen.id)
        _ = store.hasToken(for: kitchen.id)
        #expect(tokenStore.loadCount == beforeLoads)

        // Authenticated /api/state advertises LAN + Tailscale HTTPS + loopback (loopback must be ignored).
        store.mergeLearnedRoutes(for: kitchen.id, reported: [
            DirectEndpointSummary(kind: "lan", url: "http://127.0.0.1:8080/"),
            DirectEndpointSummary(kind: "lan", url: "http://192.0.2.10:8080/"),
            DirectEndpointSummary(kind: "tailnet", url: "https://kitchen.tail999.ts.net/")
        ])

        let updated = try #require(store.savedUnits.first(where: { $0.id == kitchen.id }))
        #expect(updated.usableRoutes.count == 2)
        #expect(updated.usableRoutes[0].kind == .lan)
        #expect(updated.usableRoutes[1].kind == .tailscale)
        #expect(updated.hasTailscaleRoute)

        // Sticky winner promotes Tailscale when away from home, then switches back to LAN when home.
        store.recordRouteSuccess(for: kitchen.id, url: URL(string: "https://kitchen.tail999.ts.net/")!, latencyMs: 24)
        #expect(store.orderedCandidateRoutes(for: updated).first?.kind == .tailscale)
        #expect(store.activeRoute(for: kitchen.id)?.lastLatencyMs == 24)

        // HTTPS-only paired unit NEVER learns cleartext HTTP routes.
        let remoteOnly = try store.addRemoteUnit(
            friendlyName: "Cabin",
            remoteURL: URL(string: "https://cabin.tail999.ts.net/")!,
            bearerToken: "tok-cabin"
        )
        store.mergeLearnedRoutes(for: remoteOnly.id, reported: [
            DirectEndpointSummary(kind: "lan", url: "http://192.0.2.55:8080/"),
            DirectEndpointSummary(kind: "tailnet", url: "https://cabin-alt.tail999.ts.net/")
        ])
        let updatedRemote = try #require(store.savedUnits.first(where: { $0.id == remoteOnly.id }))
        let allHTTPS = updatedRemote.usableRoutes.allSatisfy(\.isHTTPS)
        #expect(allHTTPS)
        #expect(updatedRemote.usableRoutes.count == 2)
    }

    @Test("UnitStateDiskCache persists and reloads state snapshots and thumbnails atomically")
    func diskStateCacheRoundTrip() async throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("quack-cache-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: dir) }

        let cache = UnitStateDiskCache(directory: dir)
        let kitchenState = DemoFlockData.makeState(for: DemoFlockData.kitchenUnitId)
        await cache.saveStates([DemoFlockData.kitchenUnitId: kitchenState])
        await cache.saveThumbnail(Data([0xFF, 0xD8, 0xFF]), for: DemoFlockData.kitchenUnitId)

        let loaded = await cache.loadAllStates()
        #expect(loaded[DemoFlockData.kitchenUnitId]?.unit.name == "Kitchen")
        #expect(await cache.loadThumbnail(for: DemoFlockData.kitchenUnitId) == Data([0xFF, 0xD8, 0xFF]))
    }

    @Test("Re-pairing an already-saved display migrates verified unitId, overwrites token, and preserves linked albums without Forget")
    @MainActor
    func repairingMigratesUnitIdAndPreservesAlbums() throws {
        let suiteName = "quack-repair-\(UUID().uuidString)"
        let defaults = UserDefaults(suiteName: suiteName)!
        defer { defaults.removePersistentDomain(forName: suiteName) }
        let tokenStore = InMemoryTokenStore()
        let store = UnitStore(defaults: defaults, tokenStore: tokenStore)

        let oldUnit = try store.registerPairedUnit(
            unitId: nil,
            friendlyName: "QuackDev",
            bonjourServiceName: "QuackDev",
            endpointURL: URL(string: "http://192.0.2.10:8080/")!,
            bearerToken: "stale-old-token"
        )
        store.linkAlbum(
            LinkedAlbum(id: "alb-1", slug: "favorites", label: "Favorites", syncedCount: 42),
            to: oldUnit.id
        )
        store.activeUnitId = oldUnit.id

        let repaired = try store.registerPairedUnit(
            unitId: "unit-dev-verified-uuid",
            friendlyName: "QuackDev",
            bonjourServiceName: "QuackDev",
            endpointURL: URL(string: "http://192.0.2.10:8080/")!,
            bearerToken: "fresh-new-token",
            firmwareVersion: "0.3.2"
        )

        #expect(store.savedUnits.count == 1)
        #expect(repaired.id == "unit-dev-verified-uuid")
        #expect(repaired.linkedAlbums.count == 1)
        #expect(repaired.linkedAlbums.first?.label == "Favorites")
        #expect(store.token(for: repaired.id) == "fresh-new-token")
        #expect(store.token(for: oldUnit.id) == nil)
        #expect(store.activeUnitId == "unit-dev-verified-uuid")
    }
}
