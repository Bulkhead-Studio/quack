// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Foundation

/// Platform-neutral mirror of PhotoKit authorization status so automatic linked-album sync
/// policy can be verified deterministically without touching real user photo libraries.
public enum PhotoLibraryAuthorizationState: Equatable, Sendable {
    case notDetermined
    case restricted
    case denied
    case limited
    case authorized

    /// Only pre-granted `.authorized` or `.limited` access may observe PhotoKit or trigger
    /// automatic catch-up — never triggers a system permission prompt.
    public var allowsAutomaticSync: Bool {
        self == .authorized || self == .limited
    }
}

/// Reason an automatic or manual linked-album sync was requested.
public enum LinkedAlbumSyncTrigger: Equatable, Sendable {
    case foregroundActivation
    case connectivityRestored
    case photoLibraryChange(albumIds: Set<String>)
    case manual
}

/// Unique key identifying one linked Apple Photos album on one paired display.
public struct LinkedAlbumSyncKey: Hashable, Sendable {
    public let unitId: String
    public let albumId: String

    public init(unitId: String, albumId: String) {
        self.unitId = unitId
        self.albumId = albumId
    }
}

/// Concrete linked album target eligible for incremental delta synchronization.
public struct LinkedAlbumSyncTarget: Equatable, Sendable {
    public let unitId: String
    public let album: LinkedAlbum

    public var key: LinkedAlbumSyncKey {
        LinkedAlbumSyncKey(unitId: unitId, albumId: album.id)
    }

    public init(unitId: String, album: LinkedAlbum) {
        self.unitId = unitId
        self.album = album
    }
}

/// Deterministic foreground catch-up & PhotoKit change-triggered scheduler for linked Apple
/// Photos albums.
///
/// Guarantees:
/// - **Zero permission prompts:** only observes or runs when authorization is already granted.
/// - **Demo exclusion:** completely inert when `isDemoMode == true`.
/// - **Linked-scope strictness:** ignores any PhotoKit change outside currently linked albums.
/// - **Single-flight per `(unitId, albumId)`:** prevents duplicate or reentrant uploads across
///   foreground catch-up, PhotoKit change bursts, and manual syncs, while coalescing mid-sync
///   changes into one bounded follow-up delta pass.
/// - **Stale-link cancellation:** immediately cancels pending/in-flight auto-syncs and unregisters
///   observation when albums are unlinked, units are forgotten, or the app enters background.
@MainActor
public final class LinkedAlbumAutoSyncCoordinator {
    public typealias RunSyncHandler = @MainActor (LinkedAlbumSyncTarget, LinkedAlbumSyncTrigger) async -> Void

    private let isDemoMode: Bool
    private let authorizationStatus: @MainActor () -> PhotoLibraryAuthorizationState
    private let currentTargets: @MainActor () -> [LinkedAlbumSyncTarget]
    private let observedAlbumIdsProvider: @MainActor () -> Set<String>
    private let runSync: RunSyncHandler
    private let onObservedAlbumIdsChanged: @MainActor (Set<String>) -> Void
    private let now: @MainActor () -> Date
    private let photoChangeDebounceNanoseconds: UInt64
    private let foregroundAntiBounceSeconds: TimeInterval

    private(set) var isForegroundActive = false
    private var inFlightKeys: Set<LinkedAlbumSyncKey> = []
    private var manualKeys: Set<LinkedAlbumSyncKey> = []
    private var pendingRerunKeys: Set<LinkedAlbumSyncKey> = []
    private var activeAutoTasks: [LinkedAlbumSyncKey: (generation: UInt64, task: Task<Void, Never>)] = [:]
    private var nextTaskGeneration: UInt64 = 0
    private var photoChangeDebounceTask: Task<Void, Never>?
    private var pendingDebouncedAlbumIds: Set<String> = []
    private var lastForegroundCatchUpAt: Date?
    private var attemptedKeysInForegroundSession: Set<LinkedAlbumSyncKey> = []
    private var lastReportedObservedIds: Set<String> = []

    public init(
        isDemoMode: Bool,
        authorizationStatus: @escaping @MainActor () -> PhotoLibraryAuthorizationState,
        currentTargets: @escaping @MainActor () -> [LinkedAlbumSyncTarget],
        observedAlbumIdsProvider: (@MainActor () -> Set<String>)? = nil,
        runSync: @escaping RunSyncHandler,
        onObservedAlbumIdsChanged: @escaping @MainActor (Set<String>) -> Void,
        now: @escaping @MainActor () -> Date = Date.init,
        photoChangeDebounceNanoseconds: UInt64 = 1_200_000_000,
        foregroundAntiBounceSeconds: TimeInterval = 3.0
    ) {
        self.isDemoMode = isDemoMode
        self.authorizationStatus = authorizationStatus
        self.currentTargets = currentTargets
        self.observedAlbumIdsProvider = observedAlbumIdsProvider ?? { Set(currentTargets().map(\.album.id)) }
        self.runSync = runSync
        self.onObservedAlbumIdsChanged = onObservedAlbumIdsChanged
        self.now = now
        self.photoChangeDebounceNanoseconds = photoChangeDebounceNanoseconds
        self.foregroundAntiBounceSeconds = foregroundAntiBounceSeconds
    }

    public func isSyncInFlight(for key: LinkedAlbumSyncKey) -> Bool {
        inFlightKeys.contains(key)
    }

    /// Starts PhotoKit observation (if already authorized and linked albums exist) and triggers
    /// incremental catch-up across all currently reachable linked albums.
    public func handleDidBecomeActive() {
        guard !isDemoMode else {
            updateObserverIfNeeded([])
            return
        }
        isForegroundActive = true
        syncObserverRegistration()

        guard authorizationStatus().allowsAutomaticSync else { return }

        let currentTime = now()
        if let last = lastForegroundCatchUpAt,
           currentTime.timeIntervalSince(last) < foregroundAntiBounceSeconds {
            return
        }
        lastForegroundCatchUpAt = currentTime
        attemptedKeysInForegroundSession.removeAll()

        let targets = currentTargets()
        triggerTargets(targets, trigger: .foregroundActivation)
    }

    /// Cancels foreground auto-sync work and unregisters PhotoKit observation for 0%-idle
    /// background handoff (`BGProcessingTask` remains the background fallback).
    public func handleDidEnterBackground() {
        isForegroundActive = false
        lastForegroundCatchUpAt = nil
        attemptedKeysInForegroundSession.removeAll()
        photoChangeDebounceTask?.cancel()
        photoChangeDebounceTask = nil
        pendingDebouncedAlbumIds.removeAll()
        pendingRerunKeys.removeAll()

        let tasksToCancel = activeAutoTasks.values.map(\.task)
        activeAutoTasks.removeAll()
        for key in inFlightKeys where !manualKeys.contains(key) {
            inFlightKeys.remove(key)
        }
        for task in tasksToCancel {
            task.cancel()
        }
        updateObserverIfNeeded([])
    }

    /// Reconciles active observation and cancels any pending/in-flight automatic sync for albums
    /// that were unlinked or displays that were forgotten.
    public func handleLinksChanged() {
        guard !isDemoMode else {
            updateObserverIfNeeded([])
            return
        }
        let validKeys = Set(currentTargets().map(\.key))
        let validAlbumIds = Set(validKeys.map(\.albumId))

        pendingDebouncedAlbumIds.formIntersection(validAlbumIds)
        if pendingDebouncedAlbumIds.isEmpty {
            photoChangeDebounceTask?.cancel()
            photoChangeDebounceTask = nil
        }
        pendingRerunKeys.formIntersection(validKeys)
        attemptedKeysInForegroundSession.formIntersection(validKeys)

        for (key, entry) in activeAutoTasks where !validKeys.contains(key) {
            entry.task.cancel()
            activeAutoTasks.removeValue(forKey: key)
            if !manualKeys.contains(key) {
                inFlightKeys.remove(key)
            }
        }
        syncObserverRegistration()
    }

    /// Called when Bonjour / flock refresh resolves routes while the app is open: catches up
    /// linked albums on newly reachable units without re-syncing targets already checked in this
    /// foreground session.
    public func handleConnectivityUpdated() {
        handleLinksChanged()
        guard !isDemoMode, isForegroundActive, authorizationStatus().allowsAutomaticSync else {
            return
        }
        let newlyReachable = currentTargets().filter { !attemptedKeysInForegroundSession.contains($0.key) }
        guard !newlyReachable.isEmpty else { return }
        triggerTargets(newlyReachable, trigger: .connectivityRestored)
    }

    /// Coalesces PhotoKit change notifications strictly for currently linked album IDs while the
    /// app is open. Unlinked album IDs are discarded immediately.
    public func handlePhotoLibraryDidChange(changedAlbumIds: Set<String>) {
        guard !isDemoMode, isForegroundActive, authorizationStatus().allowsAutomaticSync else {
            return
        }
        let linkedIds = Set(currentTargets().map(\.album.id))
        let relevant = changedAlbumIds.intersection(linkedIds)
        guard !relevant.isEmpty else { return }

        pendingDebouncedAlbumIds.formUnion(relevant)
        photoChangeDebounceTask?.cancel()
        let debounceNs = photoChangeDebounceNanoseconds
        photoChangeDebounceTask = Task { @MainActor [weak self] in
            if debounceNs > 0 {
                try? await Task.sleep(nanoseconds: debounceNs)
            }
            guard !Task.isCancelled, let self else { return }
            self.photoChangeDebounceTask = nil
            self.flushDebouncedPhotoChanges()
        }
    }

    /// Claims exclusive single-flight ownership for a user-initiated manual sync on `key`.
    /// Cancels any background foreground-catchup task for the same key so manual progress owns UI.
    /// Returns `false` if another manual sync is already running for `key`.
    @discardableResult
    public func beginManualSync(for key: LinkedAlbumSyncKey) -> Bool {
        if manualKeys.contains(key) {
            return false
        }
        if let existingAuto = activeAutoTasks.removeValue(forKey: key) {
            existingAuto.task.cancel()
            inFlightKeys.remove(key)
        }
        manualKeys.insert(key)
        inFlightKeys.insert(key)
        attemptedKeysInForegroundSession.insert(key)
        return true
    }

    /// Releases manual sync ownership and runs one quiet follow-up delta pass if a PhotoKit
    /// change arrived while the manual sync was in progress.
    public func endManualSync(for key: LinkedAlbumSyncKey) {
        manualKeys.remove(key)
        inFlightKeys.remove(key)
        syncObserverRegistration()

        guard !isDemoMode,
              isForegroundActive,
              authorizationStatus().allowsAutomaticSync,
              pendingRerunKeys.remove(key) != nil,
              let freshTarget = currentTargets().first(where: { $0.key == key }) else {
            return
        }
        triggerTargets([freshTarget], trigger: .photoLibraryChange(albumIds: [key.albumId]))
    }

    /// Test helper: awaits all currently running automatic sync tasks (and any pending debounce).
    public func waitForIdle() async {
        while true {
            if let debounce = photoChangeDebounceTask {
                await debounce.value
                continue
            }
            let tasks = activeAutoTasks.values.map(\.task)
            if tasks.isEmpty {
                break
            }
            for task in tasks {
                await task.value
            }
        }
    }

    // MARK: - Internal Scheduling

    private func flushDebouncedPhotoChanges() {
        let flushedIds = pendingDebouncedAlbumIds
        pendingDebouncedAlbumIds.removeAll()
        guard !flushedIds.isEmpty,
              !isDemoMode,
              isForegroundActive,
              authorizationStatus().allowsAutomaticSync else {
            return
        }
        let matchingTargets = currentTargets().filter { flushedIds.contains($0.album.id) }
        guard !matchingTargets.isEmpty else { return }
        triggerTargets(matchingTargets, trigger: .photoLibraryChange(albumIds: flushedIds))
    }

    private func triggerTargets(_ targets: [LinkedAlbumSyncTarget], trigger: LinkedAlbumSyncTrigger) {
        guard !isDemoMode, isForegroundActive, authorizationStatus().allowsAutomaticSync else {
            return
        }
        for target in targets {
            let key = target.key
            attemptedKeysInForegroundSession.insert(key)
            if inFlightKeys.contains(key) {
                if case .photoLibraryChange = trigger {
                    pendingRerunKeys.insert(key)
                }
                continue
            }
            startAutoSyncTask(for: target, trigger: trigger)
        }
    }

    private func startAutoSyncTask(for target: LinkedAlbumSyncTarget, trigger: LinkedAlbumSyncTrigger) {
        let key = target.key
        nextTaskGeneration &+= 1
        let myGen = nextTaskGeneration
        inFlightKeys.insert(key)
        let task = Task { @MainActor [weak self] in
            guard let self else { return }
            defer {
                if self.activeAutoTasks[key]?.generation == myGen {
                    self.activeAutoTasks.removeValue(forKey: key)
                    if !self.manualKeys.contains(key) {
                        self.inFlightKeys.remove(key)
                    }
                    self.maybeScheduleCoalescedRerun(for: key)
                }
            }
            guard !Task.isCancelled,
                  !self.isDemoMode,
                  self.isForegroundActive,
                  self.authorizationStatus().allowsAutomaticSync,
                  let freshTarget = self.currentTargets().first(where: { $0.key == key }) else {
                return
            }
            await self.runSync(freshTarget, trigger)
        }
        activeAutoTasks[key] = (generation: myGen, task: task)
    }

    private func maybeScheduleCoalescedRerun(for key: LinkedAlbumSyncKey) {
        guard !isDemoMode,
              isForegroundActive,
              authorizationStatus().allowsAutomaticSync,
              !inFlightKeys.contains(key),
              pendingRerunKeys.remove(key) != nil,
              let freshTarget = currentTargets().first(where: { $0.key == key }) else {
            return
        }
        startAutoSyncTask(for: freshTarget, trigger: .photoLibraryChange(albumIds: [key.albumId]))
    }

    private func syncObserverRegistration() {
        guard !isDemoMode, isForegroundActive, authorizationStatus().allowsAutomaticSync else {
            updateObserverIfNeeded([])
            return
        }
        updateObserverIfNeeded(observedAlbumIdsProvider())
    }

    private func updateObserverIfNeeded(_ albumIds: Set<String>) {
        guard albumIds != lastReportedObservedIds else { return }
        lastReportedObservedIds = albumIds
        onObservedAlbumIdsChanged(albumIds)
    }
}
