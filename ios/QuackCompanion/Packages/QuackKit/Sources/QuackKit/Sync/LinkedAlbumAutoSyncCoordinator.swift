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

/// Acquisition policy for [`AlbumSyncFlightGate`].
public enum AlbumSyncFlightMode: Equatable, Sendable {
    /// Background (`BGProcessingTask`) skips immediately if any sync for the same key is active.
    case skipIfBusy
    /// Foreground (auto or manual) waits for any cancelling or finishing prior flight on the
    /// same key before acquiring ownership, guaranteeing atomic single-flight handoff.
    case waitForTurn
}

/// Atomic single-flight gate shared across foreground auto-sync, manual sync, and
/// `BGProcessingTask` for the same `(display, album)` target.
///
/// Uses token-checked synchronous `release(key:token:)` (safe inside `defer`) so an older
/// cancelled flight can never clear a newer flight's ownership, and `.skipIfBusy` checks and
/// claims ownership inside one lock acquisition with zero TOCTOU gap.
public final class AlbumSyncFlightGate: @unchecked Sendable {
    private struct Waiter {
        let id: UInt64
        let continuation: CheckedContinuation<Bool, Never>
    }

    private let lock = NSLock()
    private var activeTokenByKey: [String: UInt64] = [:]
    private var waitersByKey: [String: [Waiter]] = [:]
    private var nextId: UInt64 = 0

    public init() {}

    /// Canonical key normalizing trailing slashes on the display base URL.
    public static func makeKey(baseURL: URL, albumSlug: String) -> String {
        let normalizedBase = baseURL.absoluteString.trimmingCharacters(in: CharacterSet(charactersIn: "/"))
        return "\(normalizedBase)#\(albumSlug)"
    }

    public func isActive(key: String) -> Bool {
        lock.withLock {
            activeTokenByKey[key] != nil
        }
    }

    private enum AcquireAttempt {
        case acquired(UInt64)
        case busySkip
        case wait(UInt64)
    }

    private func tryAcquireOrPrepareWait(key: String, mode: AlbumSyncFlightMode) -> AcquireAttempt {
        lock.withLock {
            if activeTokenByKey[key] == nil {
                nextId &+= 1
                let token = nextId
                activeTokenByKey[key] = token
                return .acquired(token)
            }
            if mode == .skipIfBusy {
                return .busySkip
            }
            nextId &+= 1
            return .wait(nextId)
        }
    }

    private func enqueueWaiterOrSignalReady(
        key: String,
        waiterId: UInt64,
        continuation: CheckedContinuation<Bool, Never>
    ) {
        let immediate: Bool? = lock.withLock {
            if Task.isCancelled {
                return false
            }
            if activeTokenByKey[key] == nil {
                return true
            }
            waitersByKey[key, default: []].append(Waiter(id: waiterId, continuation: continuation))
            return nil
        }
        if let immediate {
            continuation.resume(returning: immediate)
        }
    }

    /// Atomically acquires ownership for `key`, returning a unique ownership token or `nil`
    /// if busy under `.skipIfBusy` or if the calling task was cancelled while waiting.
    public func acquire(key: String, mode: AlbumSyncFlightMode) async -> UInt64? {
        while true {
            if Task.isCancelled {
                return nil
            }
            let waiterId: UInt64
            switch tryAcquireOrPrepareWait(key: key, mode: mode) {
            case .acquired(let token):
                return token
            case .busySkip:
                return nil
            case .wait(let id):
                waiterId = id
            }

            let resumedNormally = await withTaskCancellationHandler {
                await withCheckedContinuation { (continuation: CheckedContinuation<Bool, Never>) in
                    self.enqueueWaiterOrSignalReady(
                        key: key,
                        waiterId: waiterId,
                        continuation: continuation
                    )
                }
            } onCancel: {
                self.cancelWaiter(key: key, waiterId: waiterId)
            }

            if !resumedNormally || Task.isCancelled {
                return nil
            }
        }
    }

    /// Releases ownership strictly if `token` matches the active flight, then wakes the next
    /// queued waiter (if any). Safe to invoke synchronously inside `defer`.
    public func release(key: String, token: UInt64) {
        let nextWaiter: CheckedContinuation<Bool, Never>? = lock.withLock {
            guard activeTokenByKey[key] == token else {
                return nil
            }
            activeTokenByKey.removeValue(forKey: key)
            if var queue = waitersByKey[key], !queue.isEmpty {
                let first = queue.removeFirst()
                if queue.isEmpty {
                    waitersByKey.removeValue(forKey: key)
                } else {
                    waitersByKey[key] = queue
                }
                return first.continuation
            }
            return nil
        }
        nextWaiter?.resume(returning: true)
    }

    private func cancelWaiter(key: String, waiterId: UInt64) {
        let cancelled: CheckedContinuation<Bool, Never>? = lock.withLock {
            if var queue = waitersByKey[key], let idx = queue.firstIndex(where: { $0.id == waiterId }) {
                let entry = queue.remove(at: idx)
                if queue.isEmpty {
                    waitersByKey.removeValue(forKey: key)
                } else {
                    waitersByKey[key] = queue
                }
                return entry.continuation
            }
            return nil
        }
        cancelled?.resume(returning: false)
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
/// - **Offline -> reachable retry:** a target whose activation catch-up failed offline (even with
///   a cached URL) retries quietly once that unit proves reachable again, while already-completed
///   targets skip normal refreshes.
/// - **Stale-link cancellation:** immediately cancels pending/in-flight auto-syncs and unregisters
///   observation when albums are unlinked, units are forgotten, or the app enters background.
@MainActor
public final class LinkedAlbumAutoSyncCoordinator {
    /// Returns `true` when the sync completed cleanly, or `false` when it failed transiently
    /// (e.g. display offline) so a subsequent reconnect can quietly retry.
    public typealias RunSyncHandler = @MainActor (LinkedAlbumSyncTarget, LinkedAlbumSyncTrigger) async -> Bool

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
    private var completedKeysInForegroundSession: Set<LinkedAlbumSyncKey> = []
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
        completedKeysInForegroundSession.removeAll()

        let targets = currentTargets()
        triggerTargets(targets, trigger: .foregroundActivation)
    }

    /// Cancels foreground auto-sync work and unregisters PhotoKit observation for 0%-idle
    /// background handoff (`BGProcessingTask` remains the background fallback).
    public func handleDidEnterBackground() {
        isForegroundActive = false
        lastForegroundCatchUpAt = nil
        completedKeysInForegroundSession.removeAll()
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
        completedKeysInForegroundSession.formIntersection(validKeys)

        for (key, entry) in activeAutoTasks where !validKeys.contains(key) {
            entry.task.cancel()
            activeAutoTasks.removeValue(forKey: key)
            if !manualKeys.contains(key) {
                inFlightKeys.remove(key)
            }
        }
        syncObserverRegistration()
    }

    /// Called when one or more units prove reachable while the app is open: catches up linked
    /// albums on those reachable units that have NOT yet completed cleanly in this foreground
    /// session (covering both newly discovered units AND units with cached URLs whose initial
    /// catch-up failed while offline), without re-scanning already-completed units on normal
    /// refreshes.
    public func handleConnectivityUpdated(reachableUnitIds: Set<String>? = nil) {
        handleLinksChanged()
        guard !isDemoMode, isForegroundActive, authorizationStatus().allowsAutomaticSync else {
            return
        }
        let pendingForReachableUnits = currentTargets().filter { target in
            guard !completedKeysInForegroundSession.contains(target.key) else {
                return false
            }
            if let reachableUnitIds {
                return reachableUnitIds.contains(target.unitId)
            }
            return true
        }
        guard !pendingForReachableUnits.isEmpty else { return }
        triggerTargets(pendingForReachableUnits, trigger: .connectivityRestored)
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
        return true
    }

    /// Releases manual sync ownership and runs one quiet follow-up delta pass if a PhotoKit
    /// change arrived while the manual sync was in progress.
    public func endManualSync(for key: LinkedAlbumSyncKey, succeeded: Bool = true) {
        manualKeys.remove(key)
        inFlightKeys.remove(key)
        if succeeded {
            completedKeysInForegroundSession.insert(key)
        }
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
            let succeeded = await self.runSync(freshTarget, trigger)
            guard !Task.isCancelled, self.activeAutoTasks[key]?.generation == myGen else {
                return
            }
            if succeeded {
                self.completedKeysInForegroundSession.insert(key)
            } else {
                self.completedKeysInForegroundSession.remove(key)
            }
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
