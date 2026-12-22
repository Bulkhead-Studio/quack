// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Foundation
import UIKit
import XCTest
@testable import QuackCompanion
@testable import QuackKit

@MainActor
final class AlbumRecoveryTests: XCTestCase {
    func testBatchStaysAwakeBetweenAlbumsThenRestoresIdleTimer() async {
        let previous = UIApplication.shared.isIdleTimerDisabled
        defer { UIApplication.shared.isIdleTimerDisabled = previous }
        UIApplication.shared.isIdleTimerDisabled = false
        await PhotoRepairActivity.keepingAwake {
            await PhotoRepairActivity.keepingAwake { await Task.yield() }
            XCTAssertTrue(UIApplication.shared.isIdleTimerDisabled)
        }
        XCTAssertFalse(UIApplication.shared.isIdleTimerDisabled)
    }

    func testSyncWithNoLinksDoesNotClaimARefreshAsPhoneSync() async {
        let unit = SavedUnit(id: DemoFlockData.kitchenUnitId, friendlyName: "Display",
                             lastKnownEndpointURLString: "http://192.0.2.20:8080/")
        let store = UnitStore(defaults: UserDefaults(suiteName: UUID().uuidString)!,
                              tokenStore: InMemoryTokenStore(initial: [unit.id: "test"]), preloadUnits: [unit])
        let coordinator = FlockCoordinator(unitStore: store, apiClient: DemoQuackAPIClient(),
                                           photoAuthorizationProvider: { .authorized })
        await coordinator.syncAllLinkedAppleAlbums(unit: unit)
        XCTAssertNil(coordinator.statusNotice)
        XCTAssertTrue(coordinator.errorMessage?.contains("No iPhone albums") == true)
        XCTAssertTrue(store.savedUnits[0].linkedAlbums.isEmpty)
    }
}

extension AlbumRecoveryTests {
    func testRepairPersistsOnlyAfterLiveVerification() async throws {
        let beforeTests = UIApplication.shared.isIdleTimerDisabled
        defer { UIApplication.shared.isIdleTimerDisabled = beforeTests }
        for scenario in ["verified", "limited", "member", "wrong unit", "wrong album", "wrong assets",
                         "forgotten", "cancelled", "partial", "stale counter", "expired", "changed bytes"] {
            let alreadyAwake = scenario == "partial"
            UIApplication.shared.isIdleTimerDisabled = alreadyAwake
            let collection = PhotoAlbumInfo(id: "test-collection", title: "Test", category: "", assetCount: 3)
            let slug = LinkedAlbum.makeSlug(label: collection.title, identifier: collection.id)
            let unit = SavedUnit(id: DemoFlockData.kitchenUnitId, friendlyName: "Display",
                                 lastKnownEndpointURLString: "http://192.0.2.20:8080/")
            let defaults = UserDefaults(suiteName: UUID().uuidString)!
            let tokens = InMemoryTokenStore(initial: [unit.id: "test"])
            let store = UnitStore(defaults: defaults, tokenStore: tokens, preloadUnits: [unit])
            var state = DemoFlockData.makeState(for: scenario == "wrong unit" ? DemoFlockData.livingRoomUnitId : unit.id)
            state.currentDevice = CurrentDeviceIdentity(id: "owner", deviceName: "", role: scenario == "member" ? .member : .owner)
            let album = AlbumSummary(id: "companion_" + slug, label: "Test", kind: "local_folder",
                                     photoCount: 3, cachedCount: 1)
            state.screensaver.albums = [album]
            state.screensaver.selectedAlbums = []
            let manifest = SyncedAssetsManifest(albumId: scenario == "wrong album" ? "companion_other" : album.id,
                                                slug: slug, assets: ["a", "b", "c"].map {
                PhotoManifestEntry(assetId: $0, filename: $0 + ".jpg", sha256: $0, uploadedAt: 1)
            })
            var syncs = 0
            let reads = AlbumRepairReads(
                state: { _, _ in state },
                manifest: { _, _, _ in
                    guard scenario == "changed bytes", syncs > 0 else { return manifest }
                    return SyncedAssetsManifest(albumId: album.id, slug: slug, assets: manifest.assets.map {
                        PhotoManifestEntry(assetId: $0.assetId, filename: $0.filename, sha256: "other", uploadedAt: 1)
                    })
                },
                collection: { display in
                    let ids: Set<String> = scenario == "wrong assets" ? ["a", "b", "other"] : ["a", "b", "c"]
                    return (AlbumRecovery.candidate(display: display, collections: [collection])!, ids)
                }
            )
            let coordinator = FlockCoordinator(
                unitStore: store, apiClient: DemoQuackAPIClient(),
                photoAuthorizationProvider: { scenario == "limited" ? .limited : .authorized },
                photoAlbumSyncExecutor: { link, _, _, _, _ in
                    XCTAssertTrue(UIApplication.shared.isIdleTimerDisabled, "An active repair must not auto-lock")
                    syncs += 1
                    XCTAssertTrue(link.preserveExistingPhotos)
                    XCTAssertTrue(store.savedUnits[0].linkedAlbums.isEmpty || syncs > 1)
                    if scenario == "forgotten" { store.removeUnit(id: unit.id) }
                    if scenario == "expired" { store.clearToken(for: unit.id) }
                    if scenario == "cancelled" { withUnsafeCurrentTask { $0?.cancel() } }
                    if scenario == "stale counter" {
                        state.screensaver.albums = [AlbumSummary(id: album.id, label: "", kind: "local_folder", photoCount: 2)]
                    }
                    return SyncSummary(albumSlug: slug, albumLabel: "Test", uploaded: 0, deleted: 0,
                                       failed: scenario == "partial" ? 1 : 0, totalInAlbum: 3)
                }, linkedAlbumObserverHandler: { _ in }
            )
            await coordinator.repairAlbum(unitId: unit.id, albumId: album.id, reads: reads)
            XCTAssertEqual(UIApplication.shared.isIdleTimerDisabled, alreadyAwake, scenario)
            let saved = UnitStore(defaults: defaults, tokenStore: tokens).savedUnits.first?.linkedAlbums.first
            XCTAssertEqual(saved != nil, scenario == "verified", scenario)
            XCTAssertEqual(coordinator.statusNotice != nil, scenario == "verified", scenario)
            XCTAssertFalse(coordinator.isRepairingAlbums(for: unit.id))
            if ["member", "wrong unit", "wrong album", "wrong assets", "limited"].contains(scenario) {
                XCTAssertEqual(syncs, 0, scenario)
            } else {
                XCTAssertEqual(syncs, 1, scenario)
            }
            if scenario == "verified" {
                XCTAssertEqual(saved?.syncedCount, 3)
                XCTAssertEqual(saved?.preserveExistingPhotos, true)
                XCTAssertNotNil(saved?.lastSyncedAt)
                await coordinator.linkAndSyncAppleAlbum(unit: unit, albumInfo: collection)
                XCTAssertEqual(store.savedUnits.first?.linkedAlbums.first?.preserveExistingPhotos, true)
                XCTAssertEqual(syncs, 1)
            }
        }
    }
}

#if DEBUG
extension AlbumRecoveryTests {
    func testDeveloperApprovalIsShortLivedAndBoundToDisplayAndOriginalAssets() throws {
        let now = Date()
        let manifest = SyncedAssetsManifest(albumId: "companion_a", slug: "a", assets: ["c", "a", "b"].map {
            PhotoManifestEntry(assetId: $0, filename: $0 + ".jpg", sha256: $0, uploadedAt: 1)
        })
        let digest = PhotoRepairLaunch.digest(unitId: "unit", manifest: manifest)
        let launch = PhotoRepairLaunch(expires: now.timeIntervalSince1970 + 60, manifests: [digest])
        XCTAssertTrue(launch.approves(unitId: "unit", manifest: manifest, now: now))
        XCTAssertFalse(launch.approves(unitId: "other", manifest: manifest, now: now))
        XCTAssertFalse(launch.approves(unitId: "unit", manifest: manifest, now: now.addingTimeInterval(61)))
        XCTAssertFalse(launch.approves(unitId: "unit", manifest: manifest, now: now.addingTimeInterval(-3600)))
        XCTAssertFalse(launch.approves(unitId: "unit", manifest: SyncedAssetsManifest(albumId: "companion_a", slug: "a"), now: now))
    }
}
#endif
