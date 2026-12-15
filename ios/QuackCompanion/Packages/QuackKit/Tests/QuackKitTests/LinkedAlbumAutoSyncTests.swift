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
                runSync: { item, _ in synced.append(item.key) },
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
                runSync: { item, trigger in synced.append((item.key, trigger)) },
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
            runSync: { _, _ in syncedCount += 1 },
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
            runSync: { item, trigger in syncedTriggers.append((item.key, trigger)) },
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
            runSync: { _, trigger in autoRuns.append(trigger) },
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
                } catch {
                    wasCancelled = true
                    cancelledGate?.resume()
                    cancelledGate = nil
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
            runSync: { _, trigger in runs.append(trigger) },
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
            runSync: { item, _ in syncedKeys.append(item.key) },
            onObservedAlbumIdsChanged: { _ in },
            photoChangeDebounceNanoseconds: 5_000_000
        )

        coordinator.handleDidBecomeActive()
        await coordinator.waitForIdle()
        #expect(syncedKeys == [target1.key])

        // Bonjour discovers u2 while app is open -> catches up ONLY target2.
        reachableTargets.value = [target1, target2]
        coordinator.handleConnectivityUpdated()
        await coordinator.waitForIdle()
        #expect(syncedKeys == [target1.key, target2.key])
    }
}
