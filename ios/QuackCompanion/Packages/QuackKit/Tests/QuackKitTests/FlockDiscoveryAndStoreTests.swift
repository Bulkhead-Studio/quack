// SPDX-License-Identifier: MIT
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

    @Test("Legacy non-UUID paired unit self-heals on authenticated state and survives DHCP IP rotation without fake NEW DISPLAY")
    @MainActor
    func legacyUnitSelfHealsAndMatchesLearnedRoutesAcrossDHCP() async throws {
        let suiteName = "quack-selfheal-\(UUID().uuidString)"
        let defaults = UserDefaults(suiteName: suiteName)!
        defer { defaults.removePersistentDomain(forName: suiteName) }
        let tokenStore = InMemoryTokenStore()
        let store = UnitStore(defaults: defaults, tokenStore: tokenStore)

        // Legacy Dec-8 pairing saved under Bonjour service name ("QuackDev") before UUID unit_id persisted.
        let legacy = try store.registerPairedUnit(
            unitId: nil,
            friendlyName: "QuackDev",
            bonjourServiceName: "QuackDev",
            endpointURL: URL(string: "http://192.0.2.10:8080/")!,
            bearerToken: "tok-valid-256bit"
        )
        #expect(legacy.id == "QuackDev")
        store.linkAlbum(
            LinkedAlbum(id: "alb-1", slug: "favorites", label: "Favorites", syncedCount: 386),
            to: legacy.id
        )

        let verifiedUUID = "e7c04b0b-5e91-469d-b0c5-506cb7ff42ca"
        let migrated = try #require(store.migrateVerifiedUnitId(from: legacy.id, to: verifiedUUID))
        #expect(migrated.id == verifiedUUID)
        #expect(migrated.linkedAlbums.first?.syncedCount == 386)
        #expect(store.token(for: verifiedUUID) == "tok-valid-256bit")
        #expect(store.token(for: "QuackDev") == nil)

        // Authenticated /api/state reports both the new DHCP LAN IP and stable mDNS host route.
        let mdnsHost = "quack-dev." + "local"
        store.mergeLearnedRoutes(for: verifiedUUID, reported: [
            DirectEndpointSummary(kind: "lan", url: "http://192.0.2.148:8080/"),
            DirectEndpointSummary(kind: "lan", url: "http://\(mdnsHost):8080/")
        ])

        // Bonjour discovers the unit at the new DHCP IP (and mDNS TXT host) — must match as paired, NOT NEW DISPLAY.
        let discoveredNewIP = DiscoveredUnit(
            id: "QuackDev",
            serviceName: "QuackDev",
            friendlyName: "QuackDev",
            host: "192.0.2.148",
            port: 8080,
            txtHost: mdnsHost,
            probedInfo: UnitInfoResponse(name: "QuackDev", unitId: verifiedUUID, friendlyUrl: "http://\(mdnsHost):8080", version: "0.3.1", paired: false, role: nil)
        )
        #expect(store.matchingSavedUnit(for: discoveredNewIP)?.id == verifiedUUID)
        #expect(store.unpairedDiscoveredUnits(from: [discoveredNewIP]).isEmpty)
        #expect(store.isOnline(store.savedUnits[0], discovered: [discoveredNewIP]))

        // An unauthenticated rogue IP (NOT learned from authenticated state) still fails closed.
        let rogueIP = DiscoveredUnit(
            id: "QuackDev-spoof",
            serviceName: "QuackDev",
            friendlyName: "QuackDev",
            host: "192.0.2.250",
            port: 8080,
            txtHost: nil,
            probedInfo: UnitInfoResponse(name: "QuackDev", unitId: verifiedUUID, friendlyUrl: nil, version: "0.3.1", paired: false, role: nil)
        )
        #expect(store.matchingSavedUnit(for: rogueIP) == nil)

        // Route racer permits authenticated rotated UUID on the pinned route to self-heal,
        // while rejecting a collision with another already-saved unit's UUID as `.conflict`.
        let demoAPI = DemoQuackAPIClient()
        let demoRoute = UnitRoute(urlString: "http://192.0.2.10:8080/", kind: .lan)
        let rotatedUUID = "11111111-1111-4111-8111-111111111111"
        let healedOutcome = try await UnitRouteRacer.fetchStateRacing(
            routes: [demoRoute],
            expectedUnitId: rotatedUUID,
            otherSavedUnitIds: ["33333333-3333-4333-8333-333333333333"],
            bearerToken: "tok-valid-256bit",
            apiClient: demoAPI
        )
        #expect(healedOutcome.state.unit.unitId == DemoFlockData.kitchenUnitId)

        await #expect(throws: QuackAPIError.self) {
            _ = try await UnitRouteRacer.fetchStateRacing(
                routes: [demoRoute],
                expectedUnitId: rotatedUUID,
                otherSavedUnitIds: [DemoFlockData.kitchenUnitId],
                bearerToken: "tok-valid-256bit",
                apiClient: demoAPI
            )
        }

        // Merging a duplicate HTTPS-only remote record onto an existing canonical UUID preserves
        // the canonical token, while adopting an HTTPS-only token onto a tokenless UUID enforces HTTPS-only.
        let remoteDup = try store.addRemoteUnit(
            friendlyName: "QuackDev Remote",
            remoteURL: URL(string: "https://quackdev.tail999.ts.net/")!,
            bearerToken: "tok-remote-https-only",
            homeGroup: .myHome
        )
        let mergedExisting = try #require(store.migrateVerifiedUnitId(from: remoteDup.id, to: verifiedUUID))
        #expect(mergedExisting.id == verifiedUUID)
        #expect(store.token(for: verifiedUUID) == "tok-valid-256bit")
        #expect(store.token(for: remoteDup.id) == nil)
        #expect(mergedExisting.hasTailscaleRoute)

        let httpsOnlyRemote = try store.addRemoteUnit(
            friendlyName: "Cabin",
            remoteURL: URL(string: "https://cabin.tail999.ts.net/")!,
            bearerToken: "tok-cabin-https-only",
            homeGroup: .linkedHome
        )
        let cabinUUID = "22222222-2222-4222-8222-222222222222"
        let migratedCabin = try #require(store.migrateVerifiedUnitId(from: httpsOnlyRemote.id, to: cabinUUID))
        #expect(migratedCabin.pairedOverHTTPSOnly)
        let cabinAllHTTPS = migratedCabin.usableRoutes.allSatisfy(\.isHTTPS)
        #expect(cabinAllHTTPS)
        #expect(store.token(for: cabinUUID) == "tok-cabin-https-only")
    }

    @Test("Legacy SavedUnit decoding migrates homeGroup to QuackHome and persists multi-Home CRUD")
    @MainActor
    func multiHomeMigrationAndCRUD() throws {
        let suiteName = "org.projectquack.test.homes.\(UUID().uuidString)"
        let defaults = UserDefaults(suiteName: suiteName)!
        defer { defaults.removePersistentDomain(forName: suiteName) }

        // Simulate legacy UserDefaults payload saved before `homeId` / `savedHomes` existed.
        let legacyJSON = """
        [
          {
            "id": "unit-kitchen",
            "friendlyName": "Kitchen",
            "lastKnownEndpointURLString": "http://192.0.2.10:8080/",
            "homeGroup": "my_home"
          },
          {
            "id": "unit-parents",
            "friendlyName": "Parents Kitchen",
            "remoteURLString": "https://parents.quack.example/",
            "homeGroup": "linked_home"
          }
        ]
        """
        defaults.set(Data(legacyJSON.utf8), forKey: QuackSharedContainer.savedUnitsDefaultsKey)

        let store = UnitStore(defaults: defaults, tokenStore: InMemoryTokenStore())
        #expect(store.homes.count == 2)
        #expect(store.home(id: QuackHome.defaultHomeId)?.name == "My Home")
        #expect(store.home(id: QuackHome.legacyLinkedHomeId)?.name == "Linked Home")
        #expect(store.units(in: QuackHome.defaultHomeId).map(\.id) == ["unit-kitchen"])
        #expect(store.units(in: QuackHome.legacyLinkedHomeId).map(\.id) == ["unit-parents"])

        // Create a third home, customize defaults, assign unit, rename, and delete safely.
        let cabin = store.createHome(
            name: "Cabin",
            defaults: HomeDefaults(palette: .lagoon, clockFace: .minimal, screensaverEnabled: false)
        )
        #expect(store.homes.count == 3)
        store.renameHome(id: cabin.id, name: "Mountain Cabin")
        #expect(store.home(id: cabin.id)?.name == "Mountain Cabin")

        store.assignUnit("unit-kitchen", toHome: cabin.id)
        #expect(store.units(in: cabin.id).map(\.id) == ["unit-kitchen"])
        store.activeHomeId = cabin.id
        #expect(store.activeHome.id == cabin.id)

        // Reload from persisted defaults and verify state survives restart.
        let reloaded = UnitStore(defaults: defaults, tokenStore: InMemoryTokenStore())
        #expect(reloaded.homes.count == 3)
        #expect(reloaded.activeHome.id == cabin.id)
        #expect(reloaded.home(id: cabin.id)?.defaults.palette == .lagoon)
        #expect(reloaded.home(id: cabin.id)?.defaults.screensaverEnabled == false)
        #expect(reloaded.units(in: cabin.id).map(\.id) == ["unit-kitchen"])

        // Deleting active home reassigns its units to the surviving home and never removes the last home.
        #expect(reloaded.deleteHome(id: cabin.id) == true)
        #expect(reloaded.activeHome.id == QuackHome.defaultHomeId)
        #expect(reloaded.units(in: QuackHome.defaultHomeId).map(\.id) == ["unit-kitchen"])
        #expect(reloaded.deleteHome(id: QuackHome.legacyLinkedHomeId) == true)
        #expect(reloaded.deleteHome(id: QuackHome.defaultHomeId) == false)
        #expect(reloaded.homes.count == 1)
    }

    @Test("DeviceSettingsSnapshot decodes home_overrides and exposes Follow Home helpers")
    func homeOverridesSnapshotDecoding() throws {
        let json = """
        {
          "revision": 7,
          "clock_face": "flip",
          "accent": "citrus",
          "voice_provider": "local_realtime",
          "home_overrides": ["palette", "voice_provider"]
        }
        """
        let decoded = try JSONDecoder().decode(DeviceSettingsSnapshot.self, from: Data(json.utf8))
        #expect(decoded.homeOverrides == ["palette", "voice_provider"])
        #expect(decoded.isOverridingHome(.palette))
        #expect(decoded.isFollowingHome(.clockFace))
        #expect(!decoded.isFollowingHomeLook)
        #expect(decoded.isFollowingHomeScreensaver)
        #expect(!decoded.isFollowingHomeVoice)
    }
}
