// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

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
