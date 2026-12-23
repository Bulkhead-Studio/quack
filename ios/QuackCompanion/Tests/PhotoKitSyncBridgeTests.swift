// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import BackgroundTasks
import Foundation
import QuackKit
import XCTest
@testable import QuackCompanion

final class PhotoKitSyncBridgeTests: XCTestCase {
    func testDeletionPreservesOpaqueAssetIdentifier() throws {
        let id = "asset+%2B/L0/001"
        let url = try PhotoKitSyncBridge.deletionURL(
            assetId: id, albumSlug: "family", baseURL: XCTUnwrap(URL(string: "https://quack.example"))
        )
        let query = try XCTUnwrap(URLComponents(url: url, resolvingAgainstBaseURL: false)?.percentEncodedQuery)
        // The display decodes form-style query items, including '+' as a space.
        XCTAssertEqual(query.replacingOccurrences(of: "+", with: " ").removingPercentEncoding,
                       "album=family&asset_id=\(id)")
    }
}

extension PhotoKitSyncBridgeTests {
    @MainActor
    func testQueuedWorkChecksCurrentLinkAtDispatchAndBeforeWrites() async throws {
        let unit = SavedUnit(id: "unit", friendlyName: "Display")
        let tokens = InMemoryTokenStore(initial: [unit.id: "test"])
        let defaults = UserDefaults(suiteName: UUID().uuidString)!
        let store = UnitStore(defaults: defaults, tokenStore: tokens, preloadUnits: [unit])
        let recovered = LinkedAlbum(id: "album", slug: "a", label: "A", preserveExistingPhotos: true)
        let regular = LinkedAlbum(id: "album", slug: "a", label: "A")
        func check(_ album: LinkedAlbum, repairing: Bool = false) throws {
            try PhotoKitSyncBridge.checkLink(album, unitId: unit.id, token: "test", repairing: repairing,
                                             store: UnitStore(defaults: defaults, tokenStore: tokens))
        }
        store.linkAlbum(recovered, to: unit.id)
        try check(recovered)
        store.updateAlbumSyncStats(unitId: unit.id, albumId: recovered.id, syncedCount: 3)
        try check(recovered)
        XCTAssertThrowsError(try check(regular))
        XCTAssertThrowsError(try check(recovered, repairing: true))
        store.removeAlbum(albumId: recovered.id, from: unit.id)
        XCTAssertThrowsError(try check(recovered))
        XCTAssertThrowsError(try check(regular, repairing: true))
        try check(recovered, repairing: true)
        store.removeUnit(id: unit.id)
        XCTAssertThrowsError(try check(recovered, repairing: true))
        XCTAssertThrowsError(try check(recovered))
    }
}

extension PhotoKitSyncBridgeTests {
    func testRecoveredUploadsWaitForSerialDisplayIndexing() {
        let recovered = LinkedAlbum(id: "album", slug: "a", label: "A", preserveExistingPhotos: true)
        let limits = PhotoKitSyncBridge.uploadLimits(for: recovered)
        XCTAssertEqual(limits.concurrency, 1)
        XCTAssertGreaterThanOrEqual(limits.timeout, 90)
        XCTAssertLessThanOrEqual(limits.timeout, 120)
        let regular = PhotoKitSyncBridge.uploadLimits(for: LinkedAlbum(id: "album", slug: "a", label: "A"))
        XCTAssertEqual(regular.concurrency, 3)
        XCTAssertEqual(regular.timeout, 30)
    }
}

extension PhotoKitSyncBridgeTests {
    func testForgottenUnitStopsBeforePhotoScan() async throws {
        let album = LinkedAlbum(id: "album", slug: "a", label: "A")
        let url = try XCTUnwrap(URL(string: "https://quack.example"))
        do {
            _ = try await PhotoKitSyncBridge().syncAlbum(
                album, unitId: UUID().uuidString, baseURL: url, bearerToken: "test"
            ) { _ in XCTFail("Forgotten unit started a photo scan") }
            XCTFail("Forgotten unit was accepted")
        } catch is CancellationError {}
    }
}

extension PhotoKitSyncBridgeTests {
    func testRefreshAndProcessingAreIndependentlyScheduled() throws {
        let now = Date(timeIntervalSince1970: 1_000)
        let refresh = try XCTUnwrap(PhotoKitSyncBridge.BackgroundSync.refresh.request(now: now, lowPower: true)
            as? BGAppRefreshTaskRequest)
        let full = try XCTUnwrap(PhotoKitSyncBridge.BackgroundSync.processing.request(now: now, lowPower: false)
            as? BGProcessingTaskRequest)
        XCTAssertTrue(refresh.identifier.hasSuffix(".photo-refresh"))
        XCTAssertTrue(full.identifier.hasSuffix(".photo-sync"))
        XCTAssertEqual(refresh.earliestBeginDate, now.addingTimeInterval(1800))
        XCTAssertEqual(full.earliestBeginDate, now.addingTimeInterval(3600))
        XCTAssertTrue(full.requiresNetworkConnectivity)
        XCTAssertFalse(full.requiresExternalPower)
        let low = try XCTUnwrap(PhotoKitSyncBridge.BackgroundSync.processing.request(now: now, lowPower: true)
            as? BGProcessingTaskRequest)
        XCTAssertTrue(low.requiresExternalPower)
    }

    @MainActor
    func testMissingSavedRoutesFallBackToPinnedOriginsOnly() throws {
        var unit = SavedUnit(id: "display", friendlyName: "Display", remoteURLString: "https://ha.example/",
                             lastKnownEndpointURLString: "http://192.0.2.10:8080/")
        unit.routes = [UnitRoute(urlString: "http://192.0.2.11:8080/", kind: .lan)]
        let store = UnitStore(defaults: UserDefaults(suiteName: UUID().uuidString)!,
                              tokenStore: InMemoryTokenStore(initial: [:]), preloadUnits: [unit])
        let routes = PhotoKitSyncBridge.backgroundRoutes(for: unit, store: store)
        XCTAssertEqual(routes.compactMap { $0.url?.host }, ["192.0.2.11", "192.0.2.10", "ha.example"])
        unit.pairedOverHTTPSOnly = true
        XCTAssertEqual(PhotoKitSyncBridge.backgroundRoutes(for: unit, store: store).compactMap { $0.url?.host }, ["ha.example"])
    }

    @MainActor
    func testBackgroundRaceRejectsWrongDisplayAndReachesSavedLANFallback() async throws {
        var unit = SavedUnit(id: DemoFlockData.kitchenUnitId, friendlyName: "Kitchen",
                             lastKnownEndpointURLString: "http://192.0.2.10:8080/")
        unit.routes = [UnitRoute(urlString: "http://192.0.2.11:8080/", kind: .lan)]
        let store = UnitStore(defaults: UserDefaults(suiteName: UUID().uuidString)!,
                              tokenStore: InMemoryTokenStore(initial: [:]), preloadUnits: [unit])
        let outcome = try await UnitRouteRacer.fetchStateRacing(
            routes: PhotoKitSyncBridge.backgroundRoutes(for: unit, store: store), expectedUnitId: unit.id,
            otherSavedUnitIds: [DemoFlockData.livingRoomUnitId], bearerToken: "test", apiClient: DemoQuackAPIClient()
        )
        XCTAssertEqual(outcome.route.url?.host, "192.0.2.10")
        XCTAssertEqual(outcome.state.unit.unitId, unit.id)
    }

    func testBoundedPlaceBackfillAdvancesPastUnresolvedPhotos() {
        let ids = (0..<25).map { String($0) }
        XCTAssertEqual(PhotoKitSyncBridge.placeBatch(ids, offset: 0), Array(ids.prefix(20)))
        XCTAssertEqual(PhotoKitSyncBridge.placeBatch(ids, offset: 20), Array(ids.suffix(5)) + Array(ids.prefix(15)))
        XCTAssertEqual(PhotoKitSyncBridge.placeBatch([], offset: 20), [])
    }
}
