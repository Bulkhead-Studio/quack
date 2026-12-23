// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Foundation
import XCTest
@testable import QuackCompanion
@testable import QuackKit

@MainActor
final class LinkedAlbumAutoSyncIntegrationTests: XCTestCase {
    private func makeTestStore(unitId: String = "unit-auto-1", albumId: String = "ph-album-1") -> UnitStore {
        let suiteName = "org.projectquack.test.autosync.\(UUID().uuidString)"
        let defaults = UserDefaults(suiteName: suiteName)!
        defaults.removePersistentDomain(forName: suiteName)
        let unit = SavedUnit(
            id: unitId,
            friendlyName: "Kitchen",
            lastKnownEndpointURLString: "http://192.0.2.20:8080/",
            linkedAlbums: [
                LinkedAlbum(
                    id: albumId,
                    slug: "family",
                    label: "Family",
                    lastSyncedAt: nil,
                    syncedCount: 2
                )
            ],
            homeId: "home-1"
        )
        let store = UnitStore(
            defaults: defaults,
            tokenStore: InMemoryTokenStore(initial: [unitId: "tok-test-1"]),
            preloadUnits: [unit],
            preloadHomes: [QuackHome(id: "home-1", name: "My Home")]
        )
        return store
    }

    func testForegroundCatchUpUpdatesStatsQuietlyAndPhotoChangeTriggersDeltaSync() async {
        let store = makeTestStore()
        var syncCalls: [String] = []
        var observedUpdates: [Set<String>] = []

        let coordinator = FlockCoordinator(
            unitStore: store,
            apiClient: DemoQuackAPIClient(),
            isDemoMode: false,
            photoAuthorizationProvider: { .authorized },
            photoAlbumSyncExecutor: { album, _, _, _, progress in
                syncCalls.append(album.id)
                // Scanning progress (total == 0) must stay quiet in the UI.
                progress(SyncProgress(
                    albumSlug: album.slug,
                    albumLabel: album.label,
                    phase: "scanning",
                    current: 0,
                    total: 0,
                    uploaded: 0,
                    deleted: 0,
                    failed: 0,
                    message: "Checking…"
                ))
                return SyncSummary(
                    albumSlug: album.slug,
                    albumLabel: album.label,
                    uploaded: 0,
                    deleted: 0,
                    failed: 0,
                    totalInAlbum: 2
                )
            },
            linkedAlbumObserverHandler: { ids in
                observedUpdates.append(ids)
            },
            photoChangeDebounceNanoseconds: 15_000_000,
            foregroundAntiBounceSeconds: 3.0
        )

        coordinator.startConnectivity()
        await coordinator.waitForAutoLinkedAlbumSyncIdleForTesting()

        XCTAssertEqual(syncCalls, ["ph-album-1"])
        XCTAssertEqual(observedUpdates, [Set(["ph-album-1"])])
        XCTAssertNil(coordinator.statusNotice, "Auto catch-up must keep UI quiet without status notices")
        XCTAssertNil(coordinator.errorMessage, "Auto catch-up must not surface error banners on success")
        XCTAssertNil(coordinator.activeSyncProgress(for: "unit-auto-1"), "No-op scans must not leave progress spinners active")
        XCTAssertNotNil(store.savedUnits.first?.linkedAlbums.first?.lastSyncedAt)

        // PhotoKit change on linked album triggers incremental sync; unlinked album is ignored.
        coordinator.simulatePhotoLibraryChangeForTesting(changedAlbumIds: ["other-unlinked"])
        await coordinator.waitForAutoLinkedAlbumSyncIdleForTesting()
        XCTAssertEqual(syncCalls.count, 1)

        coordinator.simulatePhotoLibraryChangeForTesting(changedAlbumIds: ["ph-album-1"])
        await coordinator.waitForAutoLinkedAlbumSyncIdleForTesting()
        XCTAssertEqual(syncCalls, ["ph-album-1", "ph-album-1"])

        // Backgrounding unregisters observer cleanly.
        coordinator.stopConnectivity()
        XCTAssertEqual(observedUpdates.last, Set())
    }

    func testAutoSyncKeepsTransientErrorsQuietAndFlagsUnauthorized401() async {
        @MainActor final class FlagBox { var value = false }
        let store = makeTestStore()
        let shouldReturn401 = FlagBox()

        let coordinator = FlockCoordinator(
            unitStore: store,
            apiClient: DemoQuackAPIClient(),
            isDemoMode: false,
            photoAuthorizationProvider: { .authorized },
            photoAlbumSyncExecutor: { album, _, _, _, _ in
                if shouldReturn401.value {
                    throw PhotoSyncError.unauthorized
                }
                throw PhotoSyncError.albumUnavailable(album.label)
            },
            linkedAlbumObserverHandler: { _ in },
            photoChangeDebounceNanoseconds: 10_000_000
        )

        // Transient albumUnavailable stays completely quiet (no errorMessage banner, not marked 401).
        coordinator.startConnectivity()
        await coordinator.waitForAutoLinkedAlbumSyncIdleForTesting()
        XCTAssertNil(coordinator.errorMessage)
        XCTAssertFalse(coordinator.authExpiredUnitIds.contains("unit-auto-1"))

        // Actionable HTTP 401 marks authExpiredUnitIds without popping an error alert.
        shouldReturn401.value = true
        coordinator.simulatePhotoLibraryChangeForTesting(changedAlbumIds: ["ph-album-1"])
        await coordinator.waitForAutoLinkedAlbumSyncIdleForTesting()
        XCTAssertNil(coordinator.errorMessage)
        XCTAssertTrue(coordinator.authExpiredUnitIds.contains("unit-auto-1"))

        coordinator.stopConnectivity()
    }

    func testForgettingUnitUnregistersObserverAndPreventsStaleSync() async {
        let store = makeTestStore()
        var observedUpdates: [Set<String>] = []
        var syncCount = 0

        let coordinator = FlockCoordinator(
            unitStore: store,
            apiClient: DemoQuackAPIClient(),
            isDemoMode: false,
            photoAuthorizationProvider: { .authorized },
            photoAlbumSyncExecutor: { album, _, _, _, _ in
                syncCount += 1
                return SyncSummary(
                    albumSlug: album.slug,
                    albumLabel: album.label,
                    uploaded: 0,
                    deleted: 0,
                    failed: 0,
                    totalInAlbum: 2
                )
            },
            linkedAlbumObserverHandler: { ids in
                observedUpdates.append(ids)
            },
            photoChangeDebounceNanoseconds: 10_000_000
        )

        coordinator.startConnectivity()
        await coordinator.waitForAutoLinkedAlbumSyncIdleForTesting()
        XCTAssertEqual(syncCount, 1)
        XCTAssertEqual(observedUpdates.last, Set(["ph-album-1"]))

        coordinator.forgetUnit(id: "unit-auto-1")
        XCTAssertEqual(observedUpdates.last, Set())

        coordinator.simulatePhotoLibraryChangeForTesting(changedAlbumIds: ["ph-album-1"])
        await coordinator.waitForAutoLinkedAlbumSyncIdleForTesting()
        XCTAssertEqual(syncCount, 1, "Forgotten unit must never receive stale auto-syncs")
        coordinator.stopConnectivity()
    }

    func testDemoCoordinatorNeverObservesOrAutoSyncs() async {
        let demo = FlockCoordinator.makeDemo()
        demo.startConnectivity()
        demo.simulatePhotoLibraryChangeForTesting(changedAlbumIds: ["demo-album-1"])
        await demo.waitForAutoLinkedAlbumSyncIdleForTesting()
        XCTAssertNil(demo.errorMessage)
        XCTAssertNil(demo.statusNotice)
        demo.stopConnectivity()
    }

    func testOfflineCachedUrlRetriesQuietlyWhenUnitReconnectsWithoutScanningHealthyRefreshes() async {
        @MainActor final class OnlineBox { var isOnline = false }
        let store = makeTestStore(unitId: DemoFlockData.kitchenUnitId)
        let unit = store.savedUnits[0]
        let onlineBox = OnlineBox()
        var syncAttempts = 0

        let coordinator = FlockCoordinator(
            unitStore: store,
            apiClient: DemoQuackAPIClient(),
            isDemoMode: false,
            photoAuthorizationProvider: { .authorized },
            photoAlbumSyncExecutor: { album, _, _, _, _ in
                syncAttempts += 1
                if !onlineBox.isOnline {
                    throw URLError(.cannotConnectToHost)
                }
                return SyncSummary(
                    albumSlug: album.slug,
                    albumLabel: album.label,
                    uploaded: 1,
                    deleted: 0,
                    failed: 0,
                    totalInAlbum: 3
                )
            },
            linkedAlbumObserverHandler: { _ in },
            photoChangeDebounceNanoseconds: 10_000_000
        )

        // 1. Activation while offline (with cached URL) fails quietly without updating lastSyncedAt.
        coordinator.startConnectivity()
        await coordinator.waitForAutoLinkedAlbumSyncIdleForTesting()
        XCTAssertEqual(syncAttempts, 1)
        XCTAssertNil(coordinator.errorMessage)
        XCTAssertNil(store.savedUnits.first?.linkedAlbums.first?.lastSyncedAt)

        // 2. Display comes back online with the exact same cached URL -> refreshUnit proves reachability
        //    and triggers ONE quiet retry that uploads the new photo and updates stats!
        onlineBox.isOnline = true
        await coordinator.refreshUnit(unit, includeSecondary: false, silent: true)
        await coordinator.waitForAutoLinkedAlbumSyncIdleForTesting()
        XCTAssertEqual(syncAttempts, 2)
        XCTAssertEqual(store.savedUnits.first?.linkedAlbums.first?.syncedCount, 3)
        XCTAssertNotNil(store.savedUnits.first?.linkedAlbums.first?.lastSyncedAt)
        XCTAssertNil(coordinator.statusNotice)
        XCTAssertNil(coordinator.errorMessage)

        // 3. Subsequent normal refreshes while healthy MUST NOT rescan already-completed albums.
        await coordinator.refreshUnit(unit, includeSecondary: false, silent: true)
        await coordinator.refreshUnit(unit, includeSecondary: false, silent: true)
        await coordinator.waitForAutoLinkedAlbumSyncIdleForTesting()
        XCTAssertEqual(syncAttempts, 2, "Normal healthy refreshes must not re-scan completed linked albums")

        coordinator.stopConnectivity()
    }
}

extension LinkedAlbumAutoSyncIntegrationTests {
    func testBackgroundHandoffFinishesOrExpiresExactlyOnce() async {
        let target = LinkedAlbumSyncTarget(unitId: "display", album: LinkedAlbum(id: "source", slug: "a", label: "A"))
        for shouldExpire in [false, true] {
            var started = false
            var cancelled = false
            var ends = 0
            var expiration: (@MainActor @Sendable () -> Void)?
            var resume: CheckedContinuation<Void, Never>?
            let sync = LinkedAlbumAutoSyncCoordinator(
                isDemoMode: false, authorizationStatus: { .authorized }, currentTargets: { [target] },
                runSync: { _, _ in
                    started = true
                    await withCheckedContinuation { resume = $0 }
                    cancelled = Task.isCancelled
                    return !cancelled
                },
                onObservedAlbumIdsChanged: { _ in },
                beginHandoff: { expire in
                    expiration = expire
                    return { ends += 1 }
                }
            )
            sync.handleDidBecomeActive()
            for _ in 0..<100 where !started { await Task.yield() }
            XCTAssertTrue(started)
            sync.handleDidEnterBackground()
            XCTAssertNotNil(expiration)
            XCTAssertTrue(sync.isSyncInFlight(for: target.key))
            XCTAssertEqual(ends, 0)
            if shouldExpire { expiration?() }
            resume?.resume()
            await sync.waitForIdle()
            expiration?()
            XCTAssertEqual(ends, 1)
            XCTAssertEqual(cancelled, shouldExpire)
            XCTAssertFalse(sync.isSyncInFlight(for: target.key))
        }
    }

    func testManualHandoffReleasesOnReturnAndIgnoresStaleExpiration() {
        let key = LinkedAlbumSyncKey(unitId: "display", albumId: "source")
        var ends = 0
        var expiration: (@MainActor @Sendable () -> Void)?
        let sync = LinkedAlbumAutoSyncCoordinator(
            isDemoMode: false, authorizationStatus: { .authorized }, currentTargets: { [] },
            runSync: { _, _ in true }, onObservedAlbumIdsChanged: { _ in },
            beginHandoff: { expire in expiration = expire; return { ends += 1 } }
        )
        sync.handleDidBecomeActive()
        XCTAssertTrue(sync.beginManualSync(for: key))
        sync.handleDidEnterBackground()
        let stale = expiration
        sync.handleDidBecomeActive()
        XCTAssertEqual(ends, 1)
        sync.handleDidEnterBackground()
        stale?()
        XCTAssertEqual(ends, 1)
        sync.endManualSync(for: key)
        XCTAssertEqual(ends, 2)
    }

    func testMemberNamePersistsAndClearingRestoresDeviceDefault() {
        let defaults = UserDefaults(suiteName: UUID().uuidString)!
        let tokens = InMemoryTokenStore(initial: [:])
        let store = UnitStore(defaults: defaults, tokenStore: tokens)
        let fallback = store.memberDeviceName
        store.memberDeviceName = "  Alex \n"
        XCTAssertEqual(UnitStore(defaults: defaults, tokenStore: tokens).memberDeviceName, "Alex")
        store.memberDeviceName = String(repeating: "a", count: 50)
        XCTAssertEqual(store.memberDeviceName.count, 48)
        store.memberDeviceName = "  "
        XCTAssertEqual(UnitStore(defaults: defaults, tokenStore: tokens).memberDeviceName, fallback)
    }
}
