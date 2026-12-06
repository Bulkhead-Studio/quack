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
}
