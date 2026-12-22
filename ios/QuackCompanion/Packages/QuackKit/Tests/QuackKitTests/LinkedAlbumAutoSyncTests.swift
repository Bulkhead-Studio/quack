// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Foundation
import Testing
@testable import QuackKit

@MainActor
private final class TestBox<T> {
    var value: T
    init(_ value: T) { self.value = value }
}

@Suite("Linked Apple Album Automatic Sync Scheduler")
@MainActor
struct LinkedAlbumAutoSyncTests {
    private func makeAlbum(id: String, slug: String, label: String, count: Int = 10) -> LinkedAlbum {
        LinkedAlbum(id: id, slug: slug, label: label, lastSyncedAt: nil, syncedCount: count)
    }

    @Test("Foreground activation catches up authorized and limited libraries without prompting unauthorized states")
    func foregroundActivationRespectsAuthorizationGate() async {
        for blockedStatus in [PhotoLibraryAuthorizationState.notDetermined, .denied, .restricted] {
            var synced: [LinkedAlbumSyncKey] = []
            var observedSets: [Set<String>] = []
            let album = makeAlbum(id: "alb-1", slug: "family", label: "Family")
            let target = LinkedAlbumSyncTarget(unitId: "u1", album: album)

            let coordinator = LinkedAlbumAutoSyncCoordinator(
                isDemoMode: false,
                authorizationStatus: { blockedStatus },
                currentTargets: { [target] },
                runSync: { item, _ in
                    synced.append(item.key)
                    return true
                },
                onObservedAlbumIdsChanged: { observedSets.append($0) },
                photoChangeDebounceNanoseconds: 10_000_000
            )

            coordinator.handleDidBecomeActive()
            coordinator.handlePhotoLibraryDidChange(changedAlbumIds: ["alb-1"])
            await coordinator.waitForIdle()

            #expect(synced.isEmpty)
            #expect(observedSets.isEmpty)
        }

        for allowedStatus in [PhotoLibraryAuthorizationState.authorized, .limited] {
            var synced: [(LinkedAlbumSyncKey, LinkedAlbumSyncTrigger)] = []
            var observedSets: [Set<String>] = []
            let album = makeAlbum(id: "alb-1", slug: "family", label: "Family")
            let target = LinkedAlbumSyncTarget(unitId: "u1", album: album)

            let coordinator = LinkedAlbumAutoSyncCoordinator(
                isDemoMode: false,
                authorizationStatus: { allowedStatus },
                currentTargets: { [target] },
                runSync: { item, trigger in
                    synced.append((item.key, trigger))
                    return true
                },
                onObservedAlbumIdsChanged: { observedSets.append($0) },
                photoChangeDebounceNanoseconds: 10_000_000
            )

            coordinator.handleDidBecomeActive()
            await coordinator.waitForIdle()

            #expect(observedSets == [Set(["alb-1"])])
            #expect(synced.count == 1)
            #expect(synced[0].0 == target.key)
            #expect(synced[0].1 == .foregroundActivation)
        }
    }

    @Test("Demo mode never observes PhotoKit or runs automatic catch-up")
    func demoModeExclusion() async {
        var syncedCount = 0
        var observedSets: [Set<String>] = []
        let target = LinkedAlbumSyncTarget(
            unitId: "u-demo",
            album: makeAlbum(id: "alb-demo", slug: "demo", label: "Demo")
        )

        let coordinator = LinkedAlbumAutoSyncCoordinator(
            isDemoMode: true,
            authorizationStatus: { .authorized },
            currentTargets: { [target] },
            runSync: { _, _ in
                syncedCount += 1
                return true
            },
            onObservedAlbumIdsChanged: { observedSets.append($0) },
            photoChangeDebounceNanoseconds: 5_000_000
        )

        coordinator.handleDidBecomeActive()
        coordinator.handleConnectivityUpdated()
        coordinator.handlePhotoLibraryDidChange(changedAlbumIds: ["alb-demo"])
        await coordinator.waitForIdle()

        #expect(syncedCount == 0)
        #expect(observedSets.isEmpty)
    }

    @Test("PhotoKit change observer debounces rapid bursts and filters strictly to linked albums")
    func photoChangeDebounceAndScopeFilter() async {
        var syncedTriggers: [(LinkedAlbumSyncKey, LinkedAlbumSyncTrigger)] = []
        let linkedA = LinkedAlbumSyncTarget(unitId: "u1", album: makeAlbum(id: "alb-a", slug: "a", label: "A"))
        let linkedB = LinkedAlbumSyncTarget(unitId: "u1", album: makeAlbum(id: "alb-b", slug: "b", label: "B"))

        let coordinator = LinkedAlbumAutoSyncCoordinator(
            isDemoMode: false,
            authorizationStatus: { .authorized },
            currentTargets: { [linkedA, linkedB] },
            runSync: { item, trigger in
                syncedTriggers.append((item.key, trigger))
                return true
            },
            onObservedAlbumIdsChanged: { _ in },
            photoChangeDebounceNanoseconds: 30_000_000
        )

        coordinator.handleDidBecomeActive()
        await coordinator.waitForIdle()
        syncedTriggers.removeAll()

        // Unlinked album IDs must never trigger a sync.
        coordinator.handlePhotoLibraryDidChange(changedAlbumIds: ["unlinked-1", "unlinked-2"])
        await coordinator.waitForIdle()
        #expect(syncedTriggers.isEmpty)

        // Rapid bursts affecting linkedA (plus noise from unlinked albums) coalesce into ONE sync of linkedA only.
        coordinator.handlePhotoLibraryDidChange(changedAlbumIds: ["alb-a", "unlinked-1"])
        coordinator.handlePhotoLibraryDidChange(changedAlbumIds: ["alb-a"])
        coordinator.handlePhotoLibraryDidChange(changedAlbumIds: ["alb-a", "unlinked-3"])
        await coordinator.waitForIdle()

        #expect(syncedTriggers.count == 1)
        #expect(syncedTriggers[0].0 == linkedA.key)
        #expect(syncedTriggers[0].1 == .photoLibraryChange(albumIds: ["alb-a"]))
    }

    @Test("Reentrancy guard prevents duplicate concurrent syncs and coalesces mid-sync PhotoKit changes into one follow-up pass")
    func reentrancyAndMidSyncCoalescing() async {
        let target = LinkedAlbumSyncTarget(unitId: "u1", album: makeAlbum(id: "alb-1", slug: "family", label: "Family"))
        var activeConcurrent = 0
        var maxConcurrent = 0
        var runs: [LinkedAlbumSyncTrigger] = []
        var firstRunGate: CheckedContinuation<Void, Never>?
        var firstRunEntered: CheckedContinuation<Void, Never>?

        let coordinator = LinkedAlbumAutoSyncCoordinator(
            isDemoMode: false,
            authorizationStatus: { .authorized },
            currentTargets: { [target] },
            runSync: { _, trigger in
                activeConcurrent += 1
                maxConcurrent = max(maxConcurrent, activeConcurrent)
                runs.append(trigger)
                if runs.count == 1 {
                    firstRunEntered?.resume()
                    firstRunEntered = nil
                    await withCheckedContinuation { cont in
                        firstRunGate = cont
                    }
                }
                activeConcurrent -= 1
                return true
            },
            onObservedAlbumIdsChanged: { _ in },
            photoChangeDebounceNanoseconds: 5_000_000
        )

        coordinator.handleDidBecomeActive()
        await withCheckedContinuation { cont in
            if !runs.isEmpty {
                cont.resume()
            } else {
                firstRunEntered = cont
            }
        }
        #expect(coordinator.isSyncInFlight(for: target.key))

        // Multiple PhotoKit changes arrive while the activation catch-up is mid-flight.
        coordinator.handlePhotoLibraryDidChange(changedAlbumIds: ["alb-1"])
        try? await Task.sleep(nanoseconds: 25_000_000)
        coordinator.handlePhotoLibraryDidChange(changedAlbumIds: ["alb-1"])
        try? await Task.sleep(nanoseconds: 25_000_000)

        // Still only 1 active sync in flight (no duplicate concurrent upload!).
        #expect(maxConcurrent == 1)
        #expect(runs.count == 1)

        // Release first sync -> exactly one coalesced follow-up delta pass runs.
        firstRunGate?.resume()
        firstRunGate = nil
        await coordinator.waitForIdle()

        #expect(maxConcurrent == 1)
        #expect(runs == [.foregroundActivation, .photoLibraryChange(albumIds: ["alb-1"])])
    }

    @Test("Manual sync claims exclusive single-flight ownership and triggers one follow-up if PhotoKit changes mid-manual-sync")
    func manualSyncExclusivity() async {
        let target = LinkedAlbumSyncTarget(unitId: "u1", album: makeAlbum(id: "alb-1", slug: "family", label: "Family"))
        var autoRuns: [LinkedAlbumSyncTrigger] = []

        let coordinator = LinkedAlbumAutoSyncCoordinator(
            isDemoMode: false,
            authorizationStatus: { .authorized },
            currentTargets: { [target] },
            runSync: { _, trigger in
                autoRuns.append(trigger)
                return true
            },
            onObservedAlbumIdsChanged: { _ in },
            photoChangeDebounceNanoseconds: 5_000_000
        )

        coordinator.handleDidBecomeActive()
        await coordinator.waitForIdle()
        autoRuns.removeAll()

        #expect(coordinator.beginManualSync(for: target.key) == true)
        #expect(coordinator.beginManualSync(for: target.key) == false)

        // PhotoKit change during manual sync must NOT start a concurrent auto-sync.
        coordinator.handlePhotoLibraryDidChange(changedAlbumIds: ["alb-1"])
        try? await Task.sleep(nanoseconds: 25_000_000)
        #expect(autoRuns.isEmpty)

        // Completing manual sync flushes the single coalesced follow-up pass.
        coordinator.endManualSync(for: target.key)
        await coordinator.waitForIdle()
        #expect(autoRuns == [.photoLibraryChange(albumIds: ["alb-1"])])
    }

    @Test("Unlinking an album cancels in-flight auto-sync, drops queued reruns, and unregisters observer")
    func staleLinkCancellationAndObserverTeardown() async {
        let targets = TestBox([
            LinkedAlbumSyncTarget(unitId: "u1", album: makeAlbum(id: "alb-1", slug: "family", label: "Family"))
        ])
        var observedHistory: [Set<String>] = []
        var wasCancelled = false
        var startedGate: CheckedContinuation<Void, Never>?
        var cancelledGate: CheckedContinuation<Void, Never>?

        let coordinator = LinkedAlbumAutoSyncCoordinator(
            isDemoMode: false,
            authorizationStatus: { .authorized },
            currentTargets: { targets.value },
            runSync: { _, _ in
                startedGate?.resume()
                startedGate = nil
                do {
                    try await Task.sleep(nanoseconds: 5_000_000_000)
                    return true
                } catch {
                    wasCancelled = true
                    cancelledGate?.resume()
                    cancelledGate = nil
                    return false
                }
            },
            onObservedAlbumIdsChanged: { observedHistory.append($0) },
            photoChangeDebounceNanoseconds: 5_000_000
        )

        coordinator.handleDidBecomeActive()
        await withCheckedContinuation { cont in
            startedGate = cont
        }

        // Unlink the album mid-sync.
        targets.value = []
        coordinator.handleLinksChanged()
        await withCheckedContinuation { cont in
            if wasCancelled {
                cont.resume()
            } else {
                cancelledGate = cont
            }
        }
        await coordinator.waitForIdle()

        #expect(wasCancelled == true)
        #expect(observedHistory == [Set(["alb-1"]), Set()])
    }

    @Test("Backgrounding resets foreground anti-bounce, unregisters observer, and returning catches up newly added photos immediately")
    func backgroundHandoffAndImmediateReturnCatchUp() async {
        var currentTime = Date(timeIntervalSince1970: 1_700_000_000)
        var runs: [LinkedAlbumSyncTrigger] = []
        var observedHistory: [Set<String>] = []
        let target = LinkedAlbumSyncTarget(unitId: "u1", album: makeAlbum(id: "alb-1", slug: "family", label: "Family"))

        let coordinator = LinkedAlbumAutoSyncCoordinator(
            isDemoMode: false,
            authorizationStatus: { .authorized },
            currentTargets: { [target] },
            runSync: { _, trigger in
                runs.append(trigger)
                return true
            },
            onObservedAlbumIdsChanged: { observedHistory.append($0) },
            now: { currentTime },
            photoChangeDebounceNanoseconds: 5_000_000,
            foregroundAntiBounceSeconds: 3.0
        )

        // Initial activation triggers catch-up.
        coordinator.handleDidBecomeActive()
        await coordinator.waitForIdle()
        #expect(runs.count == 1)

        // Rapid duplicate active signal (e.g., dismissing Control Center 1 s later without backgrounding) is debounced.
        currentTime = currentTime.addingTimeInterval(1.0)
        coordinator.handleDidBecomeActive()
        await coordinator.waitForIdle()
        #expect(runs.count == 1)

        // User switches to Apple Photos (background) and returns 2 seconds later -> MUST catch up immediately!
        coordinator.handleDidEnterBackground()
        #expect(observedHistory.last == Set())

        currentTime = currentTime.addingTimeInterval(2.0)
        coordinator.handleDidBecomeActive()
        await coordinator.waitForIdle()

        #expect(runs.count == 2)
        #expect(observedHistory == [Set(["alb-1"]), Set(), Set(["alb-1"])])
    }

    @Test("Connectivity refresh catches up newly reachable units without re-syncing already-checked units")
    func connectivityRefreshCatchesUpNewlyReachableUnitsOnly() async {
        let target1 = LinkedAlbumSyncTarget(unitId: "u1", album: makeAlbum(id: "alb-1", slug: "a1", label: "A1"))
        let target2 = LinkedAlbumSyncTarget(unitId: "u2", album: makeAlbum(id: "alb-2", slug: "a2", label: "A2"))
        let reachableTargets = TestBox([target1])
        var syncedKeys: [LinkedAlbumSyncKey] = []

        let coordinator = LinkedAlbumAutoSyncCoordinator(
            isDemoMode: false,
            authorizationStatus: { .authorized },
            currentTargets: { reachableTargets.value },
            observedAlbumIdsProvider: { Set(["alb-1", "alb-2"]) },
            runSync: { item, _ in
                syncedKeys.append(item.key)
                return true
            },
            onObservedAlbumIdsChanged: { _ in },
            photoChangeDebounceNanoseconds: 5_000_000
        )

        coordinator.handleDidBecomeActive()
        await coordinator.waitForIdle()
        #expect(syncedKeys == [target1.key])

        // Bonjour discovers u2 while app is open -> catches up ONLY target2.
        reachableTargets.value = [target1, target2]
        coordinator.handleConnectivityUpdated(reachableUnitIds: ["u1", "u2"])
        await coordinator.waitForIdle()
        #expect(syncedKeys == [target1.key, target2.key])
    }

    @Test("Offline unit with cached URL retries quietly once reachable while open, and normal refreshes never rescan completed albums")
    func offlineCachedUrlRetriesOnReconnectWithoutScanningHealthyRefreshes() async {
        let target = LinkedAlbumSyncTarget(unitId: "u1", album: makeAlbum(id: "alb-1", slug: "family", label: "Family"))
        let isOnline = TestBox(false)
        var attempts: [LinkedAlbumSyncTrigger] = []

        let coordinator = LinkedAlbumAutoSyncCoordinator(
            isDemoMode: false,
            authorizationStatus: { .authorized },
            currentTargets: { [target] },
            runSync: { _, trigger in
                attempts.append(trigger)
                return isOnline.value
            },
            onObservedAlbumIdsChanged: { _ in },
            photoChangeDebounceNanoseconds: 5_000_000
        )

        // 1. Activation while offline (cached URL exists) fails quietly and does NOT mark completed.
        coordinator.handleDidBecomeActive()
        await coordinator.waitForIdle()
        #expect(attempts == [.foregroundActivation])

        // 2. Refresh while u1 is still offline (not in reachableUnitIds) does NOT trigger a redundant retry.
        coordinator.handleConnectivityUpdated(reachableUnitIds: ["other-unit"])
        await coordinator.waitForIdle()
        #expect(attempts.count == 1)

        // 3. u1 comes back online with the exact same cached URL -> triggers ONE quiet catch-up retry!
        isOnline.value = true
        coordinator.handleConnectivityUpdated(reachableUnitIds: ["u1"])
        await coordinator.waitForIdle()
        #expect(attempts == [.foregroundActivation, .connectivityRestored])

        // 4. Subsequent normal refreshes while healthy MUST NOT rescan already-completed linked albums.
        coordinator.handleConnectivityUpdated(reachableUnitIds: ["u1"])
        coordinator.handleConnectivityUpdated(reachableUnitIds: ["u1"])
        await coordinator.waitForIdle()
        #expect(attempts.count == 2)
    }

    @Test("Reconnect during a failed pass retries once, but a successful pass needs no retry")
    func reconnectWhileSyncing() async {
        let target = LinkedAlbumSyncTarget(unitId: "display", album: makeAlbum(id: "a", slug: "pets", label: "Pets"))
        for success in [false, true] {
            var runs: [LinkedAlbumSyncTrigger] = []
            let coordinator = LinkedAlbumAutoSyncCoordinator(
                isDemoMode: false, authorizationStatus: { .authorized }, currentTargets: { [target] },
                runSync: { _, trigger in
                    runs.append(trigger)
                    return success || runs.count > 1
                },
                onObservedAlbumIdsChanged: { _ in }
            )
            coordinator.handleDidBecomeActive()
            coordinator.handleConnectivityUpdated(reachableUnitIds: ["display"])
            coordinator.handleConnectivityUpdated(reachableUnitIds: ["display"])
            await coordinator.waitForIdle()
            #expect(runs == (success ? [.foregroundActivation] : [.foregroundActivation, .connectivityRestored]))
        }
    }

    @Test("Returning during a manual sync picks up photos added after its snapshot")
    func activationDuringManualSync() async {
        let target = LinkedAlbumSyncTarget(unitId: "display", album: makeAlbum(id: "a", slug: "pets", label: "Pets"))
        var remote: Set<String> = ["first"]
        let coordinator = LinkedAlbumAutoSyncCoordinator(
            isDemoMode: false, authorizationStatus: { .authorized }, currentTargets: { [target] },
            runSync: { _, _ in
                let delta = PhotoDeltaPlan.compute(localAssetIds: ["first", "new"], remoteAssetIds: remote)
                remote.formUnion(delta.assetIdsToUpload)
                return true
            },
            onObservedAlbumIdsChanged: { _ in }
        )
        #expect(coordinator.beginManualSync(for: target.key))
        coordinator.handleDidEnterBackground()
        coordinator.handleDidBecomeActive()
        coordinator.handleConnectivityUpdated()
        coordinator.endManualSync(for: target.key)
        await coordinator.waitForIdle()
        #expect(remote == ["first", "new"])
    }

    @Test("Display indexing serializes different albums on one unit without blocking other displays")
    func displayPhotoLock() async throws {
        let gate = AlbumSyncFlightGate()
        let album = LinkedAlbumSyncKey(unitId: "first", albumId: "a")
        let sibling = LinkedAlbumSyncKey(unitId: "first", albumId: "b")
        let other = LinkedAlbumSyncKey(unitId: "second", albumId: "a")
        let token = try #require(await gate.acquire(key: album, mode: .waitForTurn))
        #expect(await gate.acquire(key: sibling, mode: .skipIfBusy) == nil)
        let independent = try #require(await gate.acquire(key: other, mode: .skipIfBusy))
        gate.release(key: other, token: independent)
        gate.release(key: album, token: token)
        let next = try #require(await gate.acquire(key: sibling, mode: .skipIfBusy))
        gate.release(key: sibling, token: next)
    }

    @Test("AlbumSyncFlightGate enforces atomic skipIfBusy for background, serialized foreground handoff, and token-checked release")
    func flightGateAtomicSingleFlightAndCancellationHandoff() async {
        let gate = AlbumSyncFlightGate()
        let keyA = LinkedAlbumSyncKey(unitId: "display", albumId: "family")
        let keyB = LinkedAlbumSyncKey(unitId: "display", albumId: "sibling")
        let other = LinkedAlbumSyncKey(unitId: "other", albumId: "family")
        #expect(keyA != other)

        // 1. Flight 1 acquires ownership.
        let token1 = await gate.acquire(key: keyA, mode: .waitForTurn)
        #expect(token1 != nil)
        #expect(gate.isActive(key: keyB))

        // 2. Concurrent BG task (`.skipIfBusy`) is rejected atomically with nil.
        let bgToken = await gate.acquire(key: keyB, mode: .skipIfBusy)
        #expect(bgToken == nil)
        #expect(gate.isActive(key: keyA))

        // 3. Foreground Flight 2 waits cleanly for Flight 1 to unwind and release.
        let flight2Acquired = TestBox<UInt64?>(nil)
        let flight2Task = Task {
            let tok = await gate.acquire(key: keyB, mode: .waitForTurn)
            await MainActor.run { flight2Acquired.value = tok }
        }
        try? await Task.sleep(nanoseconds: 20_000_000)
        #expect(flight2Acquired.value == nil, "Flight 2 must wait until Flight 1 releases")

        // 4. A third queued waiter cancelled before Flight 1 finishes returns nil cleanly without blocking Flight 2.
        let cancelledWaiterTask = Task {
            await gate.acquire(key: keyB, mode: .waitForTurn)
        }
        try? await Task.sleep(nanoseconds: 15_000_000)
        cancelledWaiterTask.cancel()
        let cancelledResult = await cancelledWaiterTask.value
        #expect(cancelledResult == nil)

        // 5. Flight 1 releases -> Flight 2 immediately receives a distinct token.
        gate.release(key: keyA, token: token1!)
        await flight2Task.value
        let token2 = flight2Acquired.value
        #expect(token2 != nil)
        #expect(token2 != token1)
        #expect(gate.isActive(key: keyA))

        // 6. Stale duplicate release with token1 MUST NOT clear Flight 2's active ownership!
        gate.release(key: keyA, token: token1!)
        #expect(gate.isActive(key: keyA))
        #expect(await gate.acquire(key: keyA, mode: .skipIfBusy) == nil)

        // 7. Flight 2 releases with its own token -> gate is now idle.
        gate.release(key: keyB, token: token2!)
        #expect(!gate.isActive(key: keyA))
    }
}
