// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Foundation
import Observation
import PhotosUI
import QuackKit
import UIKit

/// Central coordinator bridging `UnitStore`, `BonjourFlockDiscovery`, `QuackAPIClient`,
/// and Apple PhotoKit / EventKit / OAuth native bridges.
@MainActor
@Observable
final class FlockCoordinator {
    let unitStore: UnitStore
    let discovery: BonjourFlockDiscovery
    let haDiscovery: HomeAssistantDiscovery
    let apiClient: any QuackAPIClientProtocol
    let soundRequests: SoundRequestCenter
    let isDemoMode: Bool

    private(set) var statesByUnitId: [String: CompanionStateResponse] = [:]
    private(set) var eventsByUnitId: [String: EventBusSnapshot] = [:]
    private(set) var backupByUnitId: [String: BackupStatusSnapshot] = [:]
    private(set) var youtubePolicyByUnitId: [String: YouTubePolicySnapshot] = [:]
    private(set) var youtubeLoungeByUnitId: [String: YouTubeLoungeStatus] = [:]
    private(set) var pinnedMusicByUnitId: [String: PinnedMusicList] = [:]
    private(set) var aiProbeResultsByUnitId: [String: AiServerProbeResultSnapshot] = [:]
    private(set) var isProbingAIServer = false
    private(set) var loadingUnitIds: Set<String> = []
    private(set) var authExpiredUnitIds: Set<String> = []
    private(set) var activeSyncByUnitId: [String: SyncProgress] = [:]
    private(set) var activeMusicChallenge: MusicLinkChallenge?
    private(set) var activeVoiceDeviceChallenge: VoiceDeviceCodeChallenge?
    private(set) var activeVoiceDeviceChallengeUnitId: String?
    private(set) var voiceDeviceSignInStatus: String?
    private(set) var isStartingVoiceDeviceSignIn: VoiceDeviceAuthKind?
    private var voiceDeviceChallengeGeneration: UInt64 = 0

    func activeSyncProgress(for unitId: String) -> SyncProgress? {
        activeSyncByUnitId[unitId]
    }
    private var haStatusesByUnitId: [String: HomeAssistantStatusSnapshot] = [:]
    var statusNotice: String?
    var errorMessage: String?

    private let oauthBridge = OAuthSessionBridge()
    private let networkWatcher = NetworkPathWatcher()
    private let stateCache: UnitStateDiskCache
    private var refreshGenerations: [String: UInt64] = [:]
    private var haRefreshGenerations: [String: UInt64] = [:]
    private var discoveryDebounceTask: Task<Void, Never>?
    private var pathWakeupTask: Task<Void, Never>?
    private var didHydrateCache = false
    private var photoRepairs: [String: Task<SyncSummary, Error>] = [:]
    func isRepairingAlbums(for unitId: String) -> Bool { photoRepairs[unitId] != nil }
    @ObservationIgnored private var linkedAlbumAutoSync: LinkedAlbumAutoSyncCoordinator?
    @ObservationIgnored private var photoLibraryObserver: PhotoKitLinkedAlbumObserver?
    @ObservationIgnored private let photoAuthorizationProvider: @MainActor () -> PhotoLibraryAuthorizationState
    typealias PhotoAlbumExecutor = @MainActor (LinkedAlbum, String, URL, String, @escaping @Sendable (SyncProgress) -> Void) async throws -> SyncSummary
    @ObservationIgnored private let photoAlbumSyncExecutor: PhotoAlbumExecutor
    @ObservationIgnored private let repairSyncExecutor: PhotoAlbumExecutor?
    @ObservationIgnored private let linkedAlbumObserverHandler: (@MainActor (Set<String>) -> Void)?

    init(
        unitStore: UnitStore = UnitStore(),
        apiClient: any QuackAPIClientProtocol = QuackAPIClient.shared,
        stateCache: UnitStateDiskCache = .shared,
        isDemoMode: Bool = false,
        photoAuthorizationProvider: @escaping @MainActor () -> PhotoLibraryAuthorizationState = {
            PhotoKitSyncBridge.authorizationState()
        },
        photoAlbumSyncExecutor: PhotoAlbumExecutor? = nil,
        linkedAlbumObserverHandler: (@MainActor (Set<String>) -> Void)? = nil,
        photoChangeDebounceNanoseconds: UInt64 = 1_200_000_000,
        foregroundAntiBounceSeconds: TimeInterval = 3.0
    ) {
        self.unitStore = unitStore
        self.apiClient = apiClient
        self.soundRequests = SoundRequestCenter(api: isDemoMode ? nil : apiClient as? any SoundRequestAPI)
        self.stateCache = stateCache
        self.discovery = BonjourFlockDiscovery(apiClient: apiClient)
        self.haDiscovery = HomeAssistantDiscovery()
        self.isDemoMode = isDemoMode
        self.photoAuthorizationProvider = photoAuthorizationProvider
        self.repairSyncExecutor = photoAlbumSyncExecutor
        self.photoAlbumSyncExecutor = photoAlbumSyncExecutor ?? { album, unitId, url, token, progress in
            try await PhotoKitSyncBridge.shared.syncAlbum(
                album, unitId: unitId, baseURL: url, bearerToken: token, progressHandler: progress
            )
        }
        self.linkedAlbumObserverHandler = linkedAlbumObserverHandler
        if !isDemoMode {
            let observer = PhotoKitLinkedAlbumObserver { [weak self] changedIds in
                Task { @MainActor [weak self] in
                    self?.linkedAlbumAutoSync?.handlePhotoLibraryDidChange(changedAlbumIds: changedIds)
                }
            }
            self.photoLibraryObserver = observer
            self.linkedAlbumAutoSync = LinkedAlbumAutoSyncCoordinator(
                isDemoMode: false,
                authorizationStatus: photoAuthorizationProvider,
                currentTargets: { [weak self] in
                    self?.eligibleLinkedAlbumTargets() ?? []
                },
                observedAlbumIdsProvider: { [weak self] in
                    self?.allLinkedAlbumIds() ?? []
                },
                runSync: { [weak self] target, trigger in
                    guard let self else { return false }
                    return await self.runAutoLinkedAlbumSync(target: target, trigger: trigger)
                },
                onObservedAlbumIdsChanged: { [weak self] ids in
                    guard let self else { return }
                    if let customHandler = self.linkedAlbumObserverHandler {
                        customHandler(ids)
                    } else {
                        self.photoLibraryObserver?.updateTrackedAlbumIds(ids)
                    }
                },
                photoChangeDebounceNanoseconds: photoChangeDebounceNanoseconds,
                foregroundAntiBounceSeconds: foregroundAntiBounceSeconds,
                beginHandoff: { expire in
                    let app = UIApplication.shared
                    let id = app.beginBackgroundTask(withName: "Finish photo sync", expirationHandler: expire)
                    guard id != .invalid else { return nil }
                    return { app.endBackgroundTask(id) }
                }
            )
            Task { await self.hydrateDiskCache() }
        }
    }

    static func makeDemo(palette: QuackPaletteID? = nil) -> FlockCoordinator {
        let tokenStore = InMemoryTokenStore(initial: [
            DemoFlockData.kitchenUnitId: "tok-demo-k",
            DemoFlockData.livingRoomUnitId: "tok-demo-l"
        ])
        let defaults = UserDefaults(suiteName: "org.projectquack.demo.\(UUID().uuidString)")
        // Keep demo pairing and settings independent of the owner's device name.
        let deviceName = UIDevice.current.userInterfaceIdiom == .pad ? "My iPad" : "My iPhone"
        defaults?.set(deviceName, forKey: QuackSharedContainer.memberDeviceNameDefaultsKey)
        var homes = DemoFlockData.homes
        if let palette, let index = homes.firstIndex(where: { $0.id == QuackHome.defaultHomeId }) {
            homes[index].defaults.palette = palette
        }
        let store = UnitStore(
            defaults: defaults ?? .standard,
            tokenStore: tokenStore,
            preloadUnits: DemoFlockData.savedUnits,
            preloadHomes: homes
        )
        let api = DemoQuackAPIClient(paletteOverride: palette)
        let coordinator = FlockCoordinator(unitStore: store, apiClient: api, isDemoMode: true)
        coordinator.discovery.injectDemoUnits(DemoFlockData.discoveredUnits)
        coordinator.haDiscovery.injectDemoServers(DemoFlockData.discoveredHomeAssistantServers)
        coordinator.statesByUnitId[DemoFlockData.kitchenUnitId] = DemoFlockData.makeState(
            for: DemoFlockData.kitchenUnitId,
            paletteOverride: palette
        )
        coordinator.statesByUnitId[DemoFlockData.livingRoomUnitId] = DemoFlockData.makeState(
            for: DemoFlockData.livingRoomUnitId,
            paletteOverride: palette == .night ? .night : nil
        )
        if let kURL = URL(string: "http://192.0.2.10:8080/") {
            coordinator.unitStore.recordRouteSuccess(for: DemoFlockData.kitchenUnitId, url: kURL, latencyMs: 4)
        }
        if let lURL = URL(string: "http://192.0.2.11:8080/") {
            coordinator.unitStore.recordRouteSuccess(for: DemoFlockData.livingRoomUnitId, url: lURL, latencyMs: 6)
        }
        coordinator.eventsByUnitId[DemoFlockData.kitchenUnitId] = DemoFlockData.makeEvents()
        coordinator.eventsByUnitId[DemoFlockData.livingRoomUnitId] = DemoFlockData.makeEvents()
        coordinator.backupByUnitId[DemoFlockData.kitchenUnitId] = DemoFlockData.backupStatus
        coordinator.youtubePolicyByUnitId[DemoFlockData.kitchenUnitId] = DemoFlockData.makeYouTubePolicy(for: DemoFlockData.kitchenUnitId)
        coordinator.youtubePolicyByUnitId[DemoFlockData.livingRoomUnitId] = DemoFlockData.makeYouTubePolicy(for: DemoFlockData.livingRoomUnitId)
        coordinator.youtubeLoungeByUnitId[DemoFlockData.kitchenUnitId] = DemoFlockData.makeYouTubeLounge(for: DemoFlockData.kitchenUnitId)
        coordinator.youtubeLoungeByUnitId[DemoFlockData.livingRoomUnitId] = DemoFlockData.makeYouTubeLounge(for: DemoFlockData.livingRoomUnitId)
        coordinator.pinnedMusicByUnitId[DemoFlockData.kitchenUnitId] = DemoFlockData.pinnedMusic
        coordinator.pinnedMusicByUnitId[DemoFlockData.livingRoomUnitId] = DemoFlockData.pinnedMusic
        return coordinator
    }

    // MARK: - Connectivity, Cache Hydration & Deep Links

    func startConnectivity() {
        guard !isDemoMode else { return }
        discovery.start()
        networkWatcher.start { [weak self] in
            Task { @MainActor [weak self] in
                self?.scheduleNetworkWakeupRefresh()
            }
        }
        linkedAlbumAutoSync?.handleDidBecomeActive()
    }

    func stopConnectivity() {
        for repair in photoRepairs.values { repair.cancel() }
        discoveryDebounceTask?.cancel()
        pathWakeupTask?.cancel()
        discovery.stop()
        networkWatcher.stop()
        linkedAlbumAutoSync?.handleDidEnterBackground()
    }

    func scheduleDiscoveryRefresh(units: [DiscoveredUnit]) {
        guard !isDemoMode else { return }
        unitStore.refreshDiscoveredMatch(units)
        discoveryDebounceTask?.cancel()
        discoveryDebounceTask = Task { [weak self] in
            try? await Task.sleep(for: .milliseconds(250))
            guard !Task.isCancelled else { return }
            await self?.refreshFlock()
        }
    }

    private func scheduleNetworkWakeupRefresh() {
        pathWakeupTask?.cancel()
        pathWakeupTask = Task { [weak self] in
            try? await Task.sleep(for: .milliseconds(350))
            guard !Task.isCancelled, let self else { return }
            self.discovery.refresh()
            await self.refreshFlock()
        }
    }

    private func hydrateDiskCache() async {
        guard !didHydrateCache else { return }
        didHydrateCache = true
        let cached = await stateCache.loadAllStates()
        for (unitId, state) in cached where statesByUnitId[unitId] == nil {
            statesByUnitId[unitId] = state
        }
    }

    func handlePairingDeepLink(_ url: URL) async {
        guard !isDemoMode else { return }
        let helper = TapPairingController(apiClient: apiClient)
        do {
            let unit = try await helper.claimQRCode(
                rawPayload: url.absoluteString,
                deviceName: unitStore.memberDeviceName,
                unitStore: unitStore
            )
            statusNotice = "Paired \(unit.friendlyName)."
            await handleUnitPaired(unit)
        } catch {
            errorMessage = error.localizedDescription
        }
    }

    /// Reconciles coordinator state immediately after pairing or re-pairing a display so stale
    /// `401` expired flags and cached errors never block a freshly issued token.
    func handleUnitPaired(_ unit: SavedUnit) async {
        let validIds = Set(unitStore.savedUnits.map(\.id))
        authExpiredUnitIds = authExpiredUnitIds.intersection(validIds)
        authExpiredUnitIds.remove(unit.id)
        errorMessage = nil
        unitStore.activeUnitId = unit.id
        if !isDemoMode {
            await refreshUnit(unit, includeSecondary: true)
            _ = await autoLinkSameHomePeers(in: unit.homeId, surfaceNotice: false)
        }
    }

    /// Removes a saved display and clears all in-memory & cached state cleanly.
    func forgetUnit(id unitId: String) {
        photoRepairs[unitId]?.cancel()
        unitStore.removeUnit(id: unitId)
        statesByUnitId.removeValue(forKey: unitId)
        eventsByUnitId.removeValue(forKey: unitId)
        backupByUnitId.removeValue(forKey: unitId)
        youtubePolicyByUnitId.removeValue(forKey: unitId)
        youtubeLoungeByUnitId.removeValue(forKey: unitId)
        pinnedMusicByUnitId.removeValue(forKey: unitId)
        authExpiredUnitIds.remove(unitId)
        activeSyncByUnitId.removeValue(forKey: unitId)
        haStatusesByUnitId.removeValue(forKey: unitId)
        linkedAlbumAutoSync?.handleLinksChanged()
        if !isDemoMode {
            let snapshotToCache = statesByUnitId
            Task { await stateCache.saveStates(snapshotToCache) }
        }
    }

    /// True only during the initial cold load of a unit that has no cached/live snapshot yet.
    func isInitialLoading(unitId: String) -> Bool {
        loadingUnitIds.contains(unitId) && statesByUnitId[unitId] == nil
    }

    func activeRoute(for unit: SavedUnit) -> UnitRoute? {
        unitStore.activeRoute(for: unit.id) ?? unit.usableRoutes.first
    }

    func buildRedactedDiagnostics(for unit: SavedUnit) -> String {
        let appVer = Bundle.main.infoDictionary?["CFBundleShortVersionString"] as? String ?? "2.0"
        let buildNo = Bundle.main.infoDictionary?["CFBundleVersion"] as? String ?? "1"
        let active = activeRoute(for: unit)
        let routeSummary = active.map { route in
            let rtt = route.lastLatencyMs.map { "\($0)ms" } ?? "n/a"
            return "\(route.kind.shortLabel) (\(rtt))"
        } ?? "none"
        let routesList = unit.usableRoutes.map { route in
            let scheme = route.isHTTPS ? "https" : "http"
            let tag = route.isLearned ? "learned" : "paired"
            let rtt = route.lastLatencyMs.map { "\($0)ms" } ?? "-"
            return "\(route.kind.rawValue):\(scheme):\(tag):\(rtt)"
        }.joined(separator: ", ")
        return """
        Quack iOS \(appVer) (\(buildNo)) · iOS \(UIDevice.current.systemVersion)
        Display: \(unit.friendlyName) · fw v\(unit.lastKnownVersion ?? "unknown") · rev #\(statesByUnitId[unit.id]?.settings.settings.revision ?? 0)
        Active route: \(routeSummary) · Routes: [\(routesList)]
        Nearby displays: \(discovery.discoveredUnits.count) · Demo: \(isDemoMode)
        """
    }

    // MARK: - Helpers

    func connectionContext(for unit: SavedUnit) -> (baseURL: URL, token: String)? {
        guard let baseURL = unitStore.resolveConnectionURL(for: unit, discovered: discovery.discoveredUnits),
              let token = unitStore.token(for: unit.id) else {
            return nil
        }
        return (baseURL, token)
    }

    func soundRooms(in home: String) -> [SoundRoom] {
        unitStore.units(in: home).compactMap { unit -> SoundRoom? in
            guard let state = state(for: unit.id), state.isOwner, !authExpiredUnitIds.contains(unit.id)
            else { return nil }
            let access = connectionContext(for: unit)
            return SoundRoom(id: unit.id, home: unit.homeId, name: unit.friendlyName,
                             isOwner: state.isOwner, baseURL: access?.baseURL, token: access?.token)
        }
    }

    func state(for unitId: String) -> CompanionStateResponse? {
        statesByUnitId[unitId]
    }

    func events(for unitId: String) -> EventBusSnapshot {
        eventsByUnitId[unitId] ?? EventBusSnapshot()
    }

    func backup(for unitId: String) -> BackupStatusSnapshot? {
        backupByUnitId[unitId]
    }

    func youtubePolicy(for unitId: String) -> YouTubePolicySnapshot? {
        youtubePolicyByUnitId[unitId]
    }

    func youtubeLounge(for unitId: String) -> YouTubeLoungeStatus? {
        youtubeLoungeByUnitId[unitId]
    }

    func pinnedMusic(for unitId: String) -> PinnedMusicList? {
        pinnedMusicByUnitId[unitId]
    }

    func effectivePalette(for unit: SavedUnit) -> QuackPaletteID {
        if let state = statesByUnitId[unit.id] {
            return state.settings.settings.resolvedPalette
        }
        return unit.lastKnownPalette ?? .citrus
    }

    func clearMessages() {
        statusNotice = nil
        errorMessage = nil
    }

    private func handleError(_ error: Error, for unitId: String, surfaceError: Bool = true) {
        if error is CancellationError { return }
        if let apiError = error as? QuackAPIError, apiError == .unauthorized {
            authExpiredUnitIds.insert(unitId)
            return
        }
        if let photoError = error as? PhotoSyncError, case .unauthorized = photoError {
            authExpiredUnitIds.insert(unitId)
            return
        }
        if let calError = error as? CalendarSyncError, case .unauthorized = calError {
            authExpiredUnitIds.insert(unitId)
            return
        }
        if surfaceError {
            errorMessage = error.localizedDescription
        }
    }

    // MARK: - Flock & Unit Refresh

    func refreshFlock() async {
        if !isDemoMode {
            unitStore.refreshDiscoveredMatch(discovery.discoveredUnits)
        }
        let units = unitStore.savedUnits
        await withTaskGroup(of: Void.self) { group in
            for unit in units where unitStore.hasToken(for: unit.id) {
                group.addTask { [weak self] in
                    await self?.refreshUnit(unit, includeSecondary: false)
                }
            }
        }
    }

    func refreshUnit(_ unit: SavedUnit, includeSecondary: Bool = true, silent: Bool = false) async {
        let currentSaved = unitStore.savedUnits.first(where: { $0.id == unit.id }) ?? unit
        guard let token = unitStore.token(for: currentSaved.id) else { return }
        let candidates = unitStore.orderedCandidateRoutes(for: currentSaved)
        guard !candidates.isEmpty else { return }

        let initialRevision = statesByUnitId[unit.id]?.settings.settings.revision
        let nextGen = (refreshGenerations[unit.id] ?? 0) &+ 1
        refreshGenerations[unit.id] = nextGen
        if !silent {
            loadingUnitIds.insert(unit.id)
        }
        defer {
            if refreshGenerations[unit.id] == nextGen {
                loadingUnitIds.remove(unit.id)
            }
        }

        do {
            let otherSavedIds = Set(
                unitStore.savedUnits
                    .map(\.id)
                    .filter { $0 != currentSaved.id }
            )
            let outcome = try await UnitRouteRacer.fetchStateRacing(
                routes: candidates,
                expectedUnitId: currentSaved.id,
                otherSavedUnitIds: otherSavedIds,
                bearerToken: token,
                apiClient: apiClient
            )
            guard !Task.isCancelled, refreshGenerations[unit.id] == nextGen else { return }

            var state = outcome.state
            let winningURL = outcome.route.url ?? candidates.first!.url!
            let effectiveUnitId: String
            let effectiveGen: UInt64
            let effectiveUnit: SavedUnit
            if !state.unit.unitId.isEmpty,
               state.unit.unitId != currentSaved.id {
                // Re-check live unitStore synchronously on MainActor right before migrating so
                // an overlapping refresh that already claimed `state.unit.unitId` cannot merge
                // two distinct displays together.
                if unitStore.savedUnits.contains(where: { $0.id == state.unit.unitId && $0.id != currentSaved.id }) {
                    throw QuackAPIError.conflict("Connected endpoint reported a different Quack display ID.")
                }
                if let migrated = unitStore.migrateVerifiedUnitId(from: currentSaved.id, to: state.unit.unitId) {
                    migrateCoordinatorState(from: currentSaved.id, to: migrated.id)
                    effectiveUnitId = migrated.id
                    effectiveGen = (refreshGenerations[effectiveUnitId] ?? 0) &+ 1
                    refreshGenerations[effectiveUnitId] = effectiveGen
                    effectiveUnit = migrated
                } else {
                    effectiveUnitId = currentSaved.id
                    effectiveGen = nextGen
                    effectiveUnit = currentSaved
                }
            } else {
                effectiveUnitId = currentSaved.id
                effectiveGen = nextGen
                effectiveUnit = currentSaved
            }
            let effectiveToken = unitStore.token(for: effectiveUnitId) ?? token
            let effectiveURL: URL? = if effectiveUnit.pairedOverHTTPSOnly && winningURL.scheme?.lowercased() != "https" {
                effectiveUnit.remoteURL ?? effectiveUnit.usableRoutes.first(where: \.isHTTPS)?.url
            } else {
                winningURL
            }

            // A snapshot requested before a live event must not roll its controls back.
            if let current = statesByUnitId[effectiveUnitId],
               current.settings.settings.revision != initialRevision,
               current.settings.settings.revision > state.settings.settings.revision {
                state.settings.settings.volume = current.settings.settings.volume
                state.settings.settings.brightness = current.settings.settings.brightness
                state.settings.settings.muted = current.settings.settings.muted
                state.settings.settings.focusMode = current.settings.settings.focusMode
                state.settings.settings.nightMode = current.settings.settings.nightMode
                state.settings.settings.revision = current.settings.settings.revision
                state.device.volume = current.device.volume
                state.device.brightness = current.device.brightness
                state.device.muted = current.device.muted
                state.device.revision = current.device.revision
            }
            statesByUnitId[effectiveUnitId] = state
            if !effectiveUnit.pairedOverHTTPSOnly || winningURL.scheme?.lowercased() == "https" {
                unitStore.recordRouteSuccess(for: effectiveUnitId, url: winningURL, latencyMs: outcome.latencyMs)
            }
            if !state.unit.endpoints.isEmpty {
                unitStore.mergeLearnedRoutes(for: effectiveUnitId, reported: state.unit.endpoints)
            }
            if !state.isOwner {
                haStatusesByUnitId.removeValue(forKey: effectiveUnitId)
                youtubePolicyByUnitId.removeValue(forKey: effectiveUnitId)
                haRefreshGenerations[effectiveUnitId, default: 0] &+= 1
            }
            authExpiredUnitIds.remove(effectiveUnitId)
            if state.isOwner, !isDemoMode {
                Task { [weak self] in
                    guard let self, let room = self.soundRooms(in: effectiveUnit.homeId)
                        .first(where: { $0.id == effectiveUnitId }) else { return }
                    try? await self.soundRequests.resumeApproved(in: room)
                }
            }

            // Use embedded `unit.version` when available to skip an extra `/api/info` roundtrip.
            let version: String?
            if let embeddedVersion = state.unit.version, !embeddedVersion.isEmpty {
                version = embeddedVersion
            } else if currentSaved.lastKnownVersion == nil, let infoURL = effectiveURL {
                let info = try? await apiClient.fetchInfo(baseURL: infoURL, bearerToken: effectiveToken)
                if let endpoints = info?.endpoints, !endpoints.isEmpty {
                    unitStore.mergeLearnedRoutes(for: effectiveUnitId, reported: endpoints)
                }
                version = info?.version
            } else {
                version = currentSaved.lastKnownVersion
            }

            guard !Task.isCancelled, refreshGenerations[effectiveUnitId] == effectiveGen else { return }
            unitStore.updateUnitMetadata(
                unitId: effectiveUnitId,
                friendlyName: state.unit.name,
                version: version,
                palette: state.settings.settings.resolvedPalette
            )

            if !isDemoMode {
                let snapshotToCache = statesByUnitId
                Task { await stateCache.saveStates(snapshotToCache) }
                linkedAlbumAutoSync?.handleConnectivityUpdated(reachableUnitIds: [effectiveUnitId])
            }

            if includeSecondary, let secondaryURL = effectiveURL {
                let ctx = (baseURL: secondaryURL, token: effectiveToken)
                let owner = state.isOwner
                async let eventsTask: EventBusSnapshot? = try? apiClient.fetchRecentEvents(baseURL: ctx.baseURL, bearerToken: ctx.token)
                async let backupTask: BackupStatusSnapshot? = owner
                    ? (try? apiClient.fetchBackupStatus(baseURL: ctx.baseURL, bearerToken: ctx.token))
                    : nil
                async let ytPolicyTask: YouTubePolicySnapshot? = owner
                    ? (try? apiClient.fetchYouTubePolicy(baseURL: ctx.baseURL, bearerToken: ctx.token))
                    : nil
                async let ytLoungeTask: YouTubeLoungeStatus? = try? apiClient.fetchYouTubeLounge(
                    baseURL: ctx.baseURL,
                    bearerToken: ctx.token
                )
                async let pinnedTask: PinnedMusicList? = try? apiClient.fetchPinnedMusic(baseURL: ctx.baseURL, bearerToken: ctx.token)

                let (ev, bk, yt, lounge, pinned) = await (eventsTask, backupTask, ytPolicyTask, ytLoungeTask, pinnedTask)
                guard !Task.isCancelled, refreshGenerations[effectiveUnitId] == effectiveGen else { return }
                if let ev {
                    eventsByUnitId[effectiveUnitId] = ev
                }
                if let bk {
                    backupByUnitId[effectiveUnitId] = bk
                }
                if let yt {
                    youtubePolicyByUnitId[effectiveUnitId] = yt
                }
                if let lounge {
                    youtubeLoungeByUnitId[effectiveUnitId] = lounge
                }
                if let pinned {
                    pinnedMusicByUnitId[effectiveUnitId] = pinned
                }
            }
        } catch {
            guard !Task.isCancelled, refreshGenerations[unit.id] == nextGen else { return }
            handleError(error, for: unit.id, surfaceError: includeSecondary && !silent)
        }
    }

    private func migrateCoordinatorState(from oldId: String, to newId: String) {
        guard oldId != newId else { return }
        // Invalidate any overlapping pre-migration refresh tasks targeting either ID so a late
        // 401 from an older duplicate record cannot re-flag the newly migrated unit as expired.
        refreshGenerations[oldId, default: 0] &+= 1
        refreshGenerations[newId, default: 0] &+= 1
        loadingUnitIds.remove(oldId)
        loadingUnitIds.remove(newId)
        if let v = statesByUnitId.removeValue(forKey: oldId), statesByUnitId[newId] == nil {
            statesByUnitId[newId] = v
        }
        if let v = eventsByUnitId.removeValue(forKey: oldId), eventsByUnitId[newId] == nil {
            eventsByUnitId[newId] = v
        }
        if let v = backupByUnitId.removeValue(forKey: oldId), backupByUnitId[newId] == nil {
            backupByUnitId[newId] = v
        }
        if let v = youtubePolicyByUnitId.removeValue(forKey: oldId), youtubePolicyByUnitId[newId] == nil {
            youtubePolicyByUnitId[newId] = v
        }
        if let v = youtubeLoungeByUnitId.removeValue(forKey: oldId), youtubeLoungeByUnitId[newId] == nil {
            youtubeLoungeByUnitId[newId] = v
        }
        if let v = pinnedMusicByUnitId.removeValue(forKey: oldId), pinnedMusicByUnitId[newId] == nil {
            pinnedMusicByUnitId[newId] = v
        }
        if let v = haStatusesByUnitId.removeValue(forKey: oldId), haStatusesByUnitId[newId] == nil {
            haStatusesByUnitId[newId] = v
        }
        authExpiredUnitIds.remove(oldId)
        authExpiredUnitIds.remove(newId)
    }

    // MARK: - Optimistic Display & Settings Mutations

    private func applyOptimisticPatch(unitId: String, args: [String: JSONValue]) -> CompanionStateResponse? {
        guard var current = statesByUnitId[unitId] else { return nil }
        let previous = current
        if case .string(let v) = args["clock_face"] {
            current.settings.settings.clockFace = v
            current.device.clockFace = v
        }
        if case .string(let v) = args["palette"] ?? args["accent"] {
            current.settings.settings.accent = v
            current.device.accent = v
            current.device.palette = v
        }
        if case .int(let v) = args["brightness"] {
            current.settings.settings.brightness = v
            current.device.brightness = v
        }
        if case .int(let v) = args["volume"] {
            current.settings.settings.volume = v
            current.device.volume = v
        }
        if case .bool(let v) = args["muted"] {
            current.settings.settings.muted = v
            current.device.muted = v
        }
        if case .bool(let v) = args["screensaver_enabled"] {
            current.settings.settings.screensaverEnabled = v
            current.screensaver.enabled = v
        }
        if case .string(let v) = args["screensaver_album_mix"] {
            current.settings.settings.screensaverAlbumMix = v
            current.screensaver.albumMix = v
        }
        if case .string(let v) = args["screensaver_style"] {
            current.settings.settings.screensaverStyle = v
            current.screensaver.style = v
        }
        if case .int(let v) = args["screensaver_slide_seconds"] {
            current.settings.settings.screensaverSlideSeconds = v
            current.screensaver.slideSeconds = v
        }
        if case .int(let v) = args["screensaver_idle_seconds"] {
            current.settings.settings.screensaverIdleSeconds = v
            current.screensaver.idleSeconds = v
        }
        if case .bool(let v) = args["screensaver_show_clock"] {
            current.settings.settings.screensaverShowClock = v
            current.screensaver.showClock = v
        }
        if case .bool(let v) = args["screensaver_show_caption"] {
            current.settings.settings.screensaverShowCaption = v
            current.screensaver.showCaption = v
        }
        if case .bool(let v) = args["screensaver_on_this_day"] {
            current.settings.settings.screensaverOnThisDay = v
            current.screensaver.onThisDayPriority = v
        }
        if case .string(let v) = args["image_provider"] { current.settings.settings.imageProvider = v }
        if case .bool(let v) = args["presence_auto_wake"] { current.settings.settings.presenceAutoWake = v }
        if case .bool(let v) = args["presence_dark_sleep"] { current.settings.settings.presenceDarkSleep = v }
        if case .bool(let v) = args["presence_wave_gestures"] { current.settings.settings.presenceWaveGestures = v }
        if case .bool(let v) = args["morning_weather_enabled"] { current.settings.settings.morningWeatherEnabled = v }
        if case .string(let v) = args["wake_sensitivity"] { current.settings.settings.wakeSensitivity = v }
        if case .bool(let v) = args["wake_chime"] { current.settings.settings.wakeChime = v }
        if case .bool(let v) = args["thinking_chime"] { current.settings.settings.thinkingChime = v }
        if case .bool(let v) = args["conversation_end_chime"] { current.settings.settings.conversationEndChime = v }
        if case .string(let lang) = args["add_spoken_language"],
           !current.settings.settings.locale.spokenLanguages.contains(lang) {
            current.settings.settings.locale.spokenLanguages.append(lang)
        }
        if case .string(let lang) = args["remove_spoken_language"] {
            current.settings.settings.locale.spokenLanguages.removeAll { $0 == lang }
        }
        if case .array(let arr) = args["active_wake_words"] {
            let ids = arr.compactMap { if case .string(let s) = $0 { return s } else { return nil } }
            current.wake = WakeStatusSnapshot(
                models: current.wake.models.map {
                    WakeModelSummary(id: $0.id, phrase: $0.phrase, engine: $0.engine, languageHint: $0.languageHint, active: ids.contains($0.id))
                },
                active: ids,
                sensitivity: current.wake.sensitivity
            )
        }
        if case .array(let arr) = args["home_overrides"] {
            current.settings.settings.homeOverrides = arr.compactMap {
                if case .string(let s) = $0 { return s } else { return nil }
            }
        }
        statesByUnitId[unitId] = current
        return previous
    }

    @discardableResult
    func applyControls(_ patch: DeviceControlsPatch, unitId: String, after revision: UInt64?, dragging: Bool) -> Bool {
        guard !dragging, patch.advances(revision), var current = statesByUnitId[unitId],
              patch.revision >= current.settings.settings.revision else { return false }
        current.settings.settings.revision = patch.revision
        current.settings.settings.volume = patch.volume
        current.settings.settings.muted = patch.muted
        current.settings.settings.brightness = patch.brightness
        if let focusMode = patch.focusMode, !focusMode.isEmpty {
            current.settings.settings.focusMode = focusMode
            current.settings.settings.nightMode = (focusMode == "sleep")
        }
        current.device.revision = patch.revision
        current.device.volume = patch.volume
        current.device.muted = patch.muted
        current.device.brightness = patch.brightness
        statesByUnitId[unitId] = current
        return true
    }

    func observeControls(unit: SavedUnit, canApply: () -> Bool) async {
        guard !isDemoMode else { return }
        var polling = false
        var previousRevision: UInt64?
        while !Task.isCancelled {
            guard let saved = unitStore.savedUnits.first(where: { $0.id == unit.id }),
                  let ctx = connectionContext(for: saved) else { return }
            if polling {
                if canApply() { await refreshUnit(saved, includeSecondary: false, silent: true) }
            } else {
                do {
                    let info = try await apiClient.fetchInfo(baseURL: ctx.baseURL, bearerToken: ctx.token)
                    guard info.capabilities.stateStream else {
                        polling = true
                        continue
                    }
                    for try await patch in apiClient.streamStateUpdates(baseURL: ctx.baseURL, bearerToken: ctx.token) {
                        try Task.checkCancellation()
                        guard unitStore.token(for: unit.id) == ctx.token else { return }
                        let prev = statesByUnitId[unit.id]
                        let controlsUnchanged = prev.map {
                            $0.device.volume == patch.volume
                                && $0.device.muted == patch.muted
                                && $0.device.brightness == patch.brightness
                        } ?? false
                        let focusChanged = patch.focusMode.map {
                            !$0.isEmpty && $0 != prev?.settings.settings.focusMode
                        } ?? false
                        if applyControls(patch, unitId: unit.id, after: previousRevision, dragging: !canApply()) {
                            let skippedRevisions = previousRevision.map { patch.revision > $0 &+ 1 } ?? false
                            let hadPrevious = previousRevision != nil
                            previousRevision = patch.revision
                            if hadPrevious && (controlsUnchanged || focusChanged || skippedRevisions) && canApply() {
                                await refreshUnit(saved, includeSecondary: false, silent: true)
                            }
                        }
                    }
                } catch is CancellationError {
                    return
                } catch QuackAPIError.httpError(404, _), QuackAPIError.rateLimited {
                    polling = true
                } catch QuackAPIError.unauthorized {
                    handleError(QuackAPIError.unauthorized, for: unit.id)
                    return
                } catch {
                    guard !Task.isCancelled else { return }
                    // Re-race routes & refresh full state only when the live stream fails.
                    if canApply() {
                        await refreshUnit(saved, includeSecondary: false, silent: true)
                    }
                }
            }
            do { try await Task.sleep(for: .seconds(3)) } catch { return }
        }
    }

    @discardableResult
    func patchSettings(unit: SavedUnit, args: [String: JSONValue]) async -> Bool {
        guard let ctx = connectionContext(for: unit) else { return false }
        let rollback = applyOptimisticPatch(unitId: unit.id, args: args)
        do {
            _ = try await apiClient.invokeTool(baseURL: ctx.baseURL, bearerToken: ctx.token, tool: "settings.patch", args: args)
            await refreshUnit(unit, includeSecondary: false, silent: true)
            return true
        } catch {
            if let rollback { statesByUnitId[unit.id] = rollback }
            handleError(error, for: unit.id)
            return false
        }
    }

    /// Lightweight throttled patch for continuous slider drags — updates optimistic state and sends
    /// `settings.patch` without triggering a full state refresh until finger-lift commit.
    func patchSettingsLive(unit: SavedUnit, args: [String: JSONValue]) async {
        guard let ctx = connectionContext(for: unit) else { return }
        _ = applyOptimisticPatch(unitId: unit.id, args: args)
        _ = try? await apiClient.invokeTool(
            baseURL: ctx.baseURL,
            bearerToken: ctx.token,
            tool: "settings.patch",
            args: args
        )
    }

    func setFocus(unit: SavedUnit, mode: QuackFocusMode) async {
        guard let ctx = connectionContext(for: unit) else { return }
        let rollback = statesByUnitId[unit.id]
        if var optimistic = rollback {
            optimistic.settings.settings.focusMode = mode.rawValue
            optimistic.settings.settings.nightMode = (mode == .sleep)
            optimistic.device.focusMode = mode.rawValue
            optimistic.device.nightMode = (mode == .sleep)
            statesByUnitId[unit.id] = optimistic
        }
        do {
            _ = try await apiClient.invokeTool(baseURL: ctx.baseURL, bearerToken: ctx.token, tool: "focus.set", args: ["mode": .string(mode.rawValue)])
            await refreshUnit(unit, includeSecondary: false, silent: true)
        } catch {
            if let rollback { statesByUnitId[unit.id] = rollback }
            handleError(error, for: unit.id)
        }
    }

    func undoSettings(unit: SavedUnit) async {
        guard let ctx = connectionContext(for: unit) else { return }
        do {
            _ = try await apiClient.invokeTool(baseURL: ctx.baseURL, bearerToken: ctx.token, tool: "settings.undo", args: [:])
            statusNotice = "Reverted last change."
            await refreshUnit(unit, includeSecondary: true, silent: true)
        } catch {
            handleError(error, for: unit.id)
        }
    }

    func setWeatherLocation(unit: SavedUnit, location: String) async {
        guard let ctx = connectionContext(for: unit) else { return }
        let trimmed = location.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        do {
            _ = try await apiClient.invokeTool(
                baseURL: ctx.baseURL,
                bearerToken: ctx.token,
                tool: "weather.set_location",
                args: ["location": .string(trimmed)]
            )
            statusNotice = trimmed == "auto" ? "Weather reset to automatic location." : "Home weather set to \(trimmed)."
            await refreshUnit(unit, includeSecondary: false)
        } catch {
            handleError(error, for: unit.id)
        }
    }

    func toggleSpokenLanguage(unit: SavedUnit, code: String, enabled: Bool) async {
        let key = enabled ? "add_spoken_language" : "remove_spoken_language"
        await patchSettings(unit: unit, args: [key: .string(code)])
    }

    func toggleWakeWord(unit: SavedUnit, modelId: String, enabled: Bool) async {
        guard let state = statesByUnitId[unit.id] else { return }
        var activeIds = state.wake.active.isEmpty
            ? state.wake.models.filter(\.active).map(\.id)
            : state.wake.active

        if enabled {
            if !activeIds.contains(modelId) {
                if activeIds.count >= 4 {
                    errorMessage = "Up to 4 wake words can be active at once."
                    return
                }
                activeIds.append(modelId)
            }
        } else {
            if activeIds.count <= 1 && activeIds.contains(modelId) {
                statusNotice = "At least one wake word stays active while voice wake is enabled."
                return
            }
            activeIds.removeAll { $0 == modelId }
        }

        let revision = Int(state.settings.settings.revision)
        await patchSettings(unit: unit, args: [
            "active_wake_words": .array(activeIds.map { .string($0) }),
            "expected_revision": .int(revision)
        ])
    }

    // MARK: - Screensaver & Shared Albums

    @discardableResult
    func runScreensaverCommand(unit: SavedUnit, tool: String, args: [String: JSONValue] = [:]) async -> Bool {
        guard let ctx = connectionContext(for: unit) else { return false }
        let rollback = statesByUnitId[unit.id]
        if var optimistic = rollback {
            switch tool {
            case "screensaver.start":
                optimistic.screensaver.active = true
                optimistic.screensaver.paused = false
            case "screensaver.stop":
                optimistic.screensaver.active = false
            case "screensaver.restore_hidden":
                optimistic.screensaver.hiddenCount = 0
            default:
                break
            }
            statesByUnitId[unit.id] = optimistic
        }
        do {
            _ = try await apiClient.invokeTool(baseURL: ctx.baseURL, bearerToken: ctx.token, tool: tool, args: args)
            await refreshUnit(unit, includeSecondary: false, silent: true)
            return true
        } catch {
            if let rollback { statesByUnitId[unit.id] = rollback }
            handleError(error, for: unit.id)
            return false
        }
    }

    func toggleAlbumActive(unit: SavedUnit, albumId: String) async {
        photoRepairs[unit.id]?.cancel()
        guard let ctx = connectionContext(for: unit),
              let saver = statesByUnitId[unit.id]?.screensaver else { return }
        var selected = saver.selectedAlbums.isEmpty
            ? saver.albums.filter(\.enabled).map(\.id)
            : saver.selectedAlbums

        if let idx = selected.firstIndex(of: albumId) {
            selected.remove(at: idx)
        } else {
            selected.append(albumId)
        }

        let rollback = statesByUnitId[unit.id]
        if var optimistic = rollback {
            optimistic.screensaver.selectedAlbums = selected
            statesByUnitId[unit.id] = optimistic
        }

        do {
            _ = try await apiClient.invokeTool(
                baseURL: ctx.baseURL,
                bearerToken: ctx.token,
                tool: "screensaver.set_albums",
                args: ["album_ids": .array(selected.map { .string($0) })]
            )
            await refreshUnit(unit, includeSecondary: false, silent: true)
        } catch {
            if let rollback { statesByUnitId[unit.id] = rollback }
            handleError(error, for: unit.id)
        }
    }

    func addSharedAlbum(unit: SavedUnit, label: String, urlOrToken: String) async throws {
        struct Added: Decodable {
            struct Result: Decodable {
                struct Album: Decodable { let id: String }
                let album: Album
            }
            let result: Result
        }
        struct Synced: Decodable {
            struct Result: Decodable {
                let synced: [AlbumSummary]
            }
            let result: Result
        }
        guard let ctx = connectionContext(for: unit) else { throw QuackAPIError.invalidEndpoint }
        let cleanURL = urlOrToken.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !cleanURL.isEmpty else { throw QuackAPIError.conflict("Paste a shared album link.") }
        do {
            let data = try await apiClient.invokeTool(
                baseURL: ctx.baseURL, bearerToken: ctx.token, tool: "screensaver.add_album",
                args: [
                    "label": .string(label.trimmingCharacters(in: .whitespacesAndNewlines)),
                    "url_or_token": .string(cleanURL), "kind": .string("auto")
                ]
            )
            let id = try JSONDecoder().decode(Added.self, from: data).result.album.id
            guard !id.isEmpty else { throw QuackAPIError.decodingFailed("Missing album ID") }
            var selected: [String]
            if let cached = state(for: unit.id) {
                selected = cached.screensaver.selectedAlbums
            } else {
                let current = try await apiClient.fetchState(baseURL: ctx.baseURL, bearerToken: ctx.token)
                selected = current.screensaver.selectedAlbums
            }
            if !selected.isEmpty, !selected.contains(id) {
                selected.append(id)
                _ = try await apiClient.invokeTool(
                    baseURL: ctx.baseURL, bearerToken: ctx.token, tool: "screensaver.set_albums",
                    args: ["album_ids": .array(selected.map { .string($0) })]
                )
            }
            let receipt: Data
            do {
                receipt = try await apiClient.invokeTool(
                    baseURL: ctx.baseURL, bearerToken: ctx.token, tool: "screensaver.sync_now", args: ["album_id": .string(id)]
                )
            } catch QuackAPIError.transport {
                statusNotice = "Album added. Photos will appear after the next sync."
                await refreshUnit(unit, includeSecondary: false, silent: true)
                return
            }
            let synced = try JSONDecoder().decode(Synced.self, from: receipt).result.synced
            guard let album = synced.first(where: { $0.id == id }) else {
                throw QuackAPIError.conflict("The display couldn’t sync this album.")
            }
            if let message = album.lastError, !message.isEmpty { throw QuackAPIError.conflict(message) }
            statusNotice = "Shared album synced."
            await refreshUnit(unit, includeSecondary: false)
        } catch {
            await refreshUnit(unit, includeSecondary: false, silent: true)
            handleError(error, for: unit.id)
            throw error
        }
    }

    func removeAlbum(unit: SavedUnit, albumId: String) async {
        photoRepairs[unit.id]?.cancel()
        guard let ctx = connectionContext(for: unit) else { return }
        do {
            _ = try await apiClient.invokeTool(
                baseURL: ctx.baseURL,
                bearerToken: ctx.token,
                tool: "screensaver.remove_album",
                args: ["album_id": .string(albumId)]
            )
            unitStore.removeAlbum(albumId: albumId, from: unit.id)
            linkedAlbumAutoSync?.handleLinksChanged()
            await refreshUnit(unit, includeSecondary: false)
        } catch {
            handleError(error, for: unit.id)
        }
    }

    func setAlbumSharing(unit: SavedUnit, slug: String, enabled: Bool) async {
        guard let state = statesByUnitId[unit.id], state.isOwner,
              state.screensaver.albums.contains(where: { $0.companionSlug == slug }),
              state.family.sharedPhotoAlbums.contains(slug) != enabled,
              let ctx = connectionContext(for: unit) else { return }
        var shared = state.family.sharedPhotoAlbums.filter { $0 != slug }
        if enabled { shared.append(slug) }
        do {
            _ = try await apiClient.setSharedPhotoAlbums(baseURL: ctx.baseURL, bearerToken: ctx.token, albumSlugs: shared)
            statusNotice = "Shared albums updated."
            await refreshUnit(unit, includeSecondary: false)
        } catch {
            handleError(error, for: unit.id)
        }
    }

    private func upsertOptimisticAlbum(unitId: String, slug: String, label: String, photoCount: Int = 0) {
        guard var current = statesByUnitId[unitId] else { return }
        let albumId = "companion_\(slug)"
        if let idx = current.screensaver.albums.firstIndex(where: { $0.id == albumId || $0.companionSlug == slug }) {
            let existing = current.screensaver.albums[idx]
            let updatedCount = max(existing.photoCount, photoCount)
            current.screensaver.albums[idx] = AlbumSummary(
                id: existing.id,
                label: label,
                kind: existing.kind,
                enabled: true,
                priority: existing.priority,
                photoCount: updatedCount,
                cachedCount: max(existing.cachedCount, photoCount),
                lastSyncEpoch: existing.lastSyncEpoch,
                lastError: nil
            )
        } else {
            let optimistic = AlbumSummary(
                id: albumId,
                label: label,
                kind: "local_folder",
                enabled: true,
                priority: 10,
                photoCount: photoCount,
                cachedCount: photoCount,
                lastSyncEpoch: nil,
                lastError: nil
            )
            current.screensaver.albums.insert(optimistic, at: 0)
            if !current.screensaver.selectedAlbums.isEmpty,
               !current.screensaver.selectedAlbums.contains(albumId) {
                current.screensaver.selectedAlbums.append(albumId)
            }
        }
        if photoCount > 0 {
            current.screensaver.photoCount = current.screensaver.albums.reduce(0) { $0 + $1.photoCount }
        }
        statesByUnitId[unitId] = current
    }

    func frameUnlinkedAlbums(unit: SavedUnit, albums: [AlbumSummary]) async {
        guard !isDemoMode, !albums.isEmpty, let ctx = connectionContext(for: unit),
              let info = try? await apiClient.fetchInfo(baseURL: ctx.baseURL, bearerToken: ctx.token),
              info.capabilities.photoFocal, info.unitId == unit.id else { return }
        var changed = false
        for album in albums {
            guard !Task.isCancelled else { return }
            do {
                let count = try await PhotoKitSyncBridge.shared.frameDisplayPhotos(
                    unitId: unit.id, album: album, baseURL: ctx.baseURL, bearerToken: ctx.token
                ) { [weak self] in
                    guard let self, !self.isRepairingAlbums(for: unit.id),
                          let saved = self.unitStore.savedUnits.first(where: { $0.id == unit.id }),
                          self.unitStore.token(for: unit.id) == ctx.token,
                          !saved.linkedAlbums.contains(where: { $0.companionAlbumId == album.id }) else { return false }
                    return self.state(for: unit.id)?.screensaver.albums.contains(where: { $0.id == album.id && $0.enabled }) == true
                }
                changed = changed || count > 0
            } catch {
                handleError(error, for: unit.id, surfaceError: false)
                break
            }
        }
        if changed && !Task.isCancelled { await refreshUnit(unit, includeSecondary: false, silent: true) }
    }

    func linkAndSyncAppleAlbum(
        unit: SavedUnit, albumInfo: PhotoAlbumInfo, shareWithHome: Bool = false
    ) async {
        photoRepairs[unit.id]?.cancel()
        let slug = LinkedAlbum.makeSlug(label: albumInfo.title, identifier: albumInfo.id)
        let hadAlbumBefore = statesByUnitId[unit.id]?.screensaver.albums.contains {
            $0.id == "companion_\(slug)" || $0.companionSlug == slug
        } ?? false

        if isDemoMode {
            let linked = LinkedAlbum(
                id: albumInfo.id,
                slug: slug,
                label: albumInfo.title,
                lastSyncedAt: Date(),
                syncedCount: albumInfo.assetCount
            )
            unitStore.linkAlbum(linked, to: unit.id)
            upsertOptimisticAlbum(unitId: unit.id, slug: slug, label: albumInfo.title, photoCount: 0)
            let total = max(1, albumInfo.assetCount)
            let steps = [0, max(1, total / 3), max(1, (total * 2) / 3), total]
            for step in steps {
                activeSyncByUnitId[unit.id] = SyncProgress(
                    albumSlug: slug,
                    albumLabel: albumInfo.title,
                    phase: step >= total ? "done" : "uploading",
                    current: step,
                    total: total,
                    uploaded: step,
                    deleted: 0,
                    failed: 0,
                    message: nil
                )
                try? await Task.sleep(for: .milliseconds(250))
            }
            upsertOptimisticAlbum(unitId: unit.id, slug: slug, label: albumInfo.title, photoCount: albumInfo.assetCount)
            activeSyncByUnitId[unit.id] = nil
            return
        }

        guard let saved = unitStore.savedUnits.first(where: { $0.id == unit.id }),
              let ctx = connectionContext(for: saved) else { return }
        if saved.linkedAlbums.contains(where: { $0.id == albumInfo.id && $0.preserveExistingPhotos }) {
            statusNotice = "This album already has a restored link. Use Sync to add new photos."
            return
        }
        if !saved.linkedAlbums.contains(where: { $0.id == albumInfo.id && $0.slug == slug }) {
            do {
                let existing = try await apiClient.fetchSyncedManifest(baseURL: ctx.baseURL, bearerToken: ctx.token, albumSlug: slug)
                guard !Task.isCancelled, unitStore.token(for: saved.id) == ctx.token,
                      unitStore.savedUnits.first(where: { $0.id == saved.id })?.linkedAlbums == saved.linkedAlbums
                else { return }
                guard !hadAlbumBefore, existing.assets.isEmpty, existing.slug == slug,
                      existing.albumId == "companion_" + slug else {
                    errorMessage = "This album is already on the display. Use Restore iPhone Link to verify it."
                    return
                }
            } catch {
                handleError(error, for: saved.id)
                return
            }
        }
        let linked = LinkedAlbum(
            id: albumInfo.id,
            slug: slug,
            label: albumInfo.title,
            lastSyncedAt: nil,
            syncedCount: 0
        )
        unitStore.linkAlbum(linked, to: unit.id)
        linkedAlbumAutoSync?.handleLinksChanged()
        _ = PhotoKitSyncBridge.scheduleBackgroundSync()

        let syncKey = LinkedAlbumSyncKey(unitId: unit.id, albumId: linked.id)
        guard linkedAlbumAutoSync?.beginManualSync(for: syncKey) ?? true else { return }
        var manualSucceeded = false
        defer { linkedAlbumAutoSync?.endManualSync(for: syncKey, succeeded: manualSucceeded) }

        upsertOptimisticAlbum(unitId: unit.id, slug: slug, label: albumInfo.title, photoCount: 0)
        activeSyncByUnitId[unit.id] = SyncProgress(
            albumSlug: slug,
            albumLabel: albumInfo.title,
            phase: "preparing",
            current: 0,
            total: albumInfo.assetCount,
            uploaded: 0,
            deleted: 0,
            failed: 0,
            message: nil
        )

        do {
            let summary = try await photoAlbumSyncExecutor(
                linked,
                unit.id,
                ctx.baseURL,
                ctx.token
            ) { [weak self] progress in
                Task { @MainActor [weak self] in
                    self?.activeSyncByUnitId[unit.id] = progress
                }
            }
            upsertOptimisticAlbum(unitId: unit.id, slug: slug, label: summary.albumLabel, photoCount: summary.totalInAlbum)
            if summary.failed == 0 {
                manualSucceeded = true
                unitStore.updateAlbumSyncStats(unitId: unit.id, albumId: linked.id, syncedCount: summary.totalInAlbum)
            } else {
                errorMessage = "Partially synced \(summary.albumLabel): \(summary.uploaded) uploaded, \(summary.failed) failed."
            }
            await refreshUnit(unit, includeSecondary: true, silent: true)
            activeSyncByUnitId[unit.id] = nil
            if manualSucceeded, shareWithHome, !Task.isCancelled,
               unitStore.token(for: unit.id) == ctx.token,
               let current = unitStore.savedUnits.first(where: { $0.id == unit.id }),
               current.homeId == unit.homeId,
               current.linkedAlbums.contains(where: { $0.id == albumInfo.id && $0.slug == slug }) {
                await setAlbumSharing(unit: current, slug: slug, enabled: true)
            }
        } catch {
            activeSyncByUnitId[unit.id] = nil
            if !hadAlbumBefore {
                await refreshUnit(unit, includeSecondary: false, silent: true)
            }
            handleError(error, for: unit.id)
        }
    }

    func syncAllLinkedAppleAlbums(unit: SavedUnit) async {
        clearMessages()
        guard let saved = unitStore.savedUnits.first(where: { $0.id == unit.id }),
              !saved.linkedAlbums.isEmpty else {
            errorMessage = "No iPhone albums linked. Choose Album or restore a previous link."
            return
        }
        if isDemoMode {
            statusNotice = "Albums up to date on \(unit.friendlyName)."
            return
        }
        guard !isRepairingAlbums(for: saved.id),
              let ctx = connectionContext(for: saved) else {
            errorMessage = "Photo sync is unavailable right now."
            return
        }
        do {
            var totalUploaded = 0
            var totalFailed = 0
            for album in saved.linkedAlbums {
                try PhotoKitSyncBridge.checkLink(album, unitId: saved.id, token: ctx.token,
                                                 repairing: false, store: unitStore)
                let syncKey = LinkedAlbumSyncKey(unitId: unit.id, albumId: album.id)
                guard linkedAlbumAutoSync?.beginManualSync(for: syncKey) ?? true else {
                    errorMessage = "Photo sync is already running."
                    return
                }
                var albumSucceeded = false
                defer { linkedAlbumAutoSync?.endManualSync(for: syncKey, succeeded: albumSucceeded) }

                upsertOptimisticAlbum(unitId: unit.id, slug: album.slug, label: album.label, photoCount: album.syncedCount)
                activeSyncByUnitId[unit.id] = SyncProgress(
                    albumSlug: album.slug,
                    albumLabel: album.label,
                    phase: "preparing",
                    current: 0,
                    total: album.syncedCount,
                    uploaded: 0,
                    deleted: 0,
                    failed: 0,
                    message: nil
                )
                let summary = try await photoAlbumSyncExecutor(
                    album,
                    saved.id,
                    ctx.baseURL,
                    ctx.token
                ) { [weak self] progress in
                    Task { @MainActor [weak self] in
                        self?.activeSyncByUnitId[unit.id] = progress
                    }
                }
                try PhotoKitSyncBridge.checkLink(album, unitId: saved.id, token: ctx.token,
                                                 repairing: false, store: unitStore)
                if summary.failed == 0 {
                    albumSucceeded = true
                    unitStore.updateAlbumSyncStats(unitId: unit.id, albumId: album.id, syncedCount: summary.totalInAlbum)
                }
                totalUploaded += summary.uploaded
                totalFailed += summary.failed
            }
            if totalFailed > 0 {
                errorMessage = "Photo sync finished with \(totalFailed) failure(s) (\(totalUploaded) uploaded)."
            } else {
                statusNotice = "All albums up to date (\(totalUploaded) new)."
            }
            await refreshUnit(unit, includeSecondary: true, silent: true)
            activeSyncByUnitId[unit.id] = nil
        } catch {
            activeSyncByUnitId[unit.id] = nil
            handleError(error, for: unit.id)
        }
    }

    // MARK: - Automatic Linked Apple Album Catch-Up

    private func allLinkedAlbumIds() -> Set<String> {
        guard !isDemoMode else { return [] }
        var ids = Set<String>()
        for unit in unitStore.savedUnits where !authExpiredUnitIds.contains(unit.id) && unitStore.hasToken(for: unit.id) {
            for album in unit.linkedAlbums {
                ids.insert(album.id)
            }
        }
        return ids
    }

    private func eligibleLinkedAlbumTargets() -> [LinkedAlbumSyncTarget] {
        guard !isDemoMode else { return [] }
        var targets: [LinkedAlbumSyncTarget] = []
        for unit in unitStore.savedUnits where !unit.linkedAlbums.isEmpty {
            guard !authExpiredUnitIds.contains(unit.id),
                  connectionContext(for: unit) != nil else {
                continue
            }
            for album in unit.linkedAlbums {
                targets.append(LinkedAlbumSyncTarget(unitId: unit.id, album: album))
            }
        }
        return targets
    }

    private func runAutoLinkedAlbumSync(target: LinkedAlbumSyncTarget, trigger: LinkedAlbumSyncTrigger) async -> Bool {
        guard !isDemoMode,
              !Task.isCancelled,
              photoAuthorizationProvider().allowsAutomaticSync,
              !authExpiredUnitIds.contains(target.unitId),
              let freshUnit = unitStore.savedUnits.first(where: { $0.id == target.unitId }),
              let freshAlbum = freshUnit.linkedAlbums.first(where: { $0.id == target.album.id }),
              let ctx = connectionContext(for: freshUnit) else {
            return false
        }

        do {
            let summary = try await photoAlbumSyncExecutor(
                freshAlbum,
                target.unitId,
                ctx.baseURL,
                ctx.token
            ) { [weak self] progress in
                // Keep no-op scans completely quiet in the UI; only show progress when real
                // uploads, focal backfills, or revocations are actively running.
                guard progress.total > 0 else { return }
                Task { @MainActor [weak self] in
                    guard let self,
                          !self.isDemoMode,
                          self.unitStore.savedUnits
                              .first(where: { $0.id == target.unitId })?
                              .linkedAlbums
                              .contains(where: { $0.id == freshAlbum.id }) == true else {
                        return
                    }
                    self.activeSyncByUnitId[target.unitId] = progress
                }
            }

            if activeSyncByUnitId[target.unitId]?.albumSlug == freshAlbum.slug {
                activeSyncByUnitId[target.unitId] = nil
            }

            // Re-validate the link after the async sync completes so unlinking mid-sync never
            // resurrects stale stats or triggers a stray refresh.
            guard !Task.isCancelled,
                  let stillUnit = unitStore.savedUnits.first(where: { $0.id == target.unitId }),
                  stillUnit.linkedAlbums.contains(where: { $0.id == freshAlbum.id }) else {
                return false
            }

            if summary.failed == 0 {
                unitStore.updateAlbumSyncStats(
                    unitId: target.unitId,
                    albumId: freshAlbum.id,
                    syncedCount: summary.totalInAlbum
                )
            }
            if summary.uploaded > 0 || summary.deleted > 0 || summary.backfilledFocal > 0 || summary.backfilledLocation > 0 {
                await refreshUnit(stillUnit, includeSecondary: true, silent: true)
            }
            return summary.failed == 0
        } catch {
            if activeSyncByUnitId[target.unitId]?.albumSlug == freshAlbum.slug {
                activeSyncByUnitId[target.unitId] = nil
            }
            // Quiet UI policy: never pop intrusive error banners during automatic catch-up,
            // while still flagging actionable HTTP 401 session-expired displays.
            handleError(error, for: target.unitId, surfaceError: false)
            if authExpiredUnitIds.contains(target.unitId) {
                linkedAlbumAutoSync?.handleLinksChanged()
            }
            return false
        }
    }

    func simulatePhotoLibraryChangeForTesting(changedAlbumIds: Set<String>) {
        linkedAlbumAutoSync?.handlePhotoLibraryDidChange(changedAlbumIds: changedAlbumIds)
    }

    func waitForAutoLinkedAlbumSyncIdleForTesting() async {
        await linkedAlbumAutoSync?.waitForIdle()
    }

    func uploadPickedPhotos(unit: SavedUnit, results: PickerResultsBox, albumLabel: String) async {
        guard !results.items.isEmpty else { return }
        let cleanLabel = albumLabel.trimmingCharacters(in: .whitespacesAndNewlines)
        let effectiveLabel = cleanLabel.isEmpty ? "Shared from iPhone" : cleanLabel
        let slug = LinkedAlbum.makeSlug(label: effectiveLabel, identifier: "manual-picker")

        if isDemoMode {
            upsertOptimisticAlbum(unitId: unit.id, slug: slug, label: effectiveLabel, photoCount: results.items.count)
            statusNotice = "Uploaded \(results.items.count) photo(s) to \(effectiveLabel)."
            return
        }
        guard let ctx = connectionContext(for: unit) else { return }
        let syncKey = LinkedAlbumSyncKey(unitId: unit.id, albumId: slug)
        guard linkedAlbumAutoSync?.beginManualSync(for: syncKey) ?? true else { return }
        defer { linkedAlbumAutoSync?.endManualSync(for: syncKey) }
        upsertOptimisticAlbum(unitId: unit.id, slug: slug, label: effectiveLabel, photoCount: 0)
        activeSyncByUnitId[unit.id] = SyncProgress(
            albumSlug: slug,
            albumLabel: effectiveLabel,
            phase: "uploading",
            current: 0,
            total: results.items.count,
            uploaded: 0,
            deleted: 0,
            failed: 0,
            message: nil
        )
        do {
            let summary = try await PhotoKitSyncBridge.shared.uploadPickedPhotos(
                results,
                albumLabel: effectiveLabel,
                baseURL: ctx.baseURL,
                bearerToken: ctx.token,
                progressHandler: { [weak self] progress in
                    Task { @MainActor [weak self] in
                        self?.activeSyncByUnitId[unit.id] = progress
                    }
                }
            )
            upsertOptimisticAlbum(unitId: unit.id, slug: slug, label: summary.albumLabel, photoCount: summary.uploaded)
            if summary.failed > 0 {
                errorMessage = "Uploaded \(summary.uploaded) of \(summary.total) photos (\(summary.failed) failed)."
            }
            await refreshUnit(unit, includeSecondary: true, silent: true)
            activeSyncByUnitId[unit.id] = nil
        } catch {
            activeSyncByUnitId[unit.id] = nil
            await refreshUnit(unit, includeSecondary: false, silent: true)
            handleError(error, for: unit.id)
        }
    }

    // MARK: - Accounts, Music, Calendar, Voice Memory, Backup

    func saveAIProviderKey(unit: SavedUnit, providerId: String, apiKey: String) async -> Bool {
        guard let ctx = connectionContext(for: unit) else { return false }
        do {
            let updated = try await apiClient.saveAIProviderKey(baseURL: ctx.baseURL, bearerToken: ctx.token, provider: providerId, apiKey: apiKey)
            if var state = statesByUnitId[unit.id] {
                state.auth = updated
                statesByUnitId[unit.id] = state
            }
            var syncedSiblings = 0
            var skippedSiblings = 0
            for sibling in ownerSiblings(for: unit) {
                guard let sibCtx = connectionContext(for: sibling) else {
                    skippedSiblings += 1
                    continue
                }
                if let sibAuth = try? await apiClient.saveAIProviderKey(
                    baseURL: sibCtx.baseURL,
                    bearerToken: sibCtx.token,
                    provider: providerId,
                    apiKey: apiKey
                ) {
                    if var sibState = statesByUnitId[sibling.id] {
                        sibState.auth = sibAuth
                        statesByUnitId[sibling.id] = sibState
                    }
                    syncedSiblings += 1
                    await refreshUnit(sibling, includeSecondary: false, silent: true)
                } else {
                    skippedSiblings += 1
                }
            }
            if skippedSiblings > 0 {
                statusNotice = "Saved \(providerId.capitalized) key on \(syncedSiblings + 1) display\(syncedSiblings == 0 ? "" : "s") (\(skippedSiblings) offline)."
            } else if syncedSiblings > 0 {
                statusNotice = "Saved \(providerId.capitalized) key across \(syncedSiblings + 1) displays in \(unitStore.home(for: unit).name)."
            } else {
                statusNotice = "Saved \(providerId.capitalized) key directly on \(unit.friendlyName)."
            }
            await refreshUnit(unit, includeSecondary: false)
            return true
        } catch {
            handleError(error, for: unit.id)
            return false
        }
    }

    func disconnectAIProvider(unit: SavedUnit, providerId: String) async {
        guard let ctx = connectionContext(for: unit) else { return }
        do {
            let updated = try await apiClient.disconnectAIProvider(baseURL: ctx.baseURL, bearerToken: ctx.token, provider: providerId)
            if var state = statesByUnitId[unit.id] {
                state.auth = updated
                statesByUnitId[unit.id] = state
            }
            var syncedSiblings = 0
            var skippedSiblings = 0
            for sibling in ownerSiblings(for: unit) {
                guard let sibCtx = connectionContext(for: sibling) else {
                    skippedSiblings += 1
                    continue
                }
                if let sibAuth = try? await apiClient.disconnectAIProvider(
                    baseURL: sibCtx.baseURL,
                    bearerToken: sibCtx.token,
                    provider: providerId
                ) {
                    if var sibState = statesByUnitId[sibling.id] {
                        sibState.auth = sibAuth
                        statesByUnitId[sibling.id] = sibState
                    }
                    syncedSiblings += 1
                    await refreshUnit(sibling, includeSecondary: false, silent: true)
                } else {
                    skippedSiblings += 1
                }
            }
            let displayName = switch providerId.lowercased() {
            case "openai_codex": "ChatGPT"
            case "xai_oauth": "xAI Grok"
            case "gemini": "Google Gemini"
            default: providerId.capitalized
            }
            if skippedSiblings > 0 {
                statusNotice = "Disconnected \(displayName) on \(syncedSiblings + 1) display\(syncedSiblings == 0 ? "" : "s") (\(skippedSiblings) offline)."
            } else if syncedSiblings > 0 {
                statusNotice = "Disconnected \(displayName) across \(syncedSiblings + 1) displays in \(unitStore.home(for: unit).name)."
            } else {
                statusNotice = "Disconnected \(displayName)."
            }
            await refreshUnit(unit, includeSecondary: false)
        } catch {
            handleError(error, for: unit.id)
        }
    }

    func startVoiceDeviceSignIn(unit: SavedUnit, kind: VoiceDeviceAuthKind) async {
        guard let ctx = connectionContext(for: unit) else { return }
        voiceDeviceChallengeGeneration &+= 1
        let generation = voiceDeviceChallengeGeneration
        activeVoiceDeviceChallenge = nil
        activeVoiceDeviceChallengeUnitId = nil
        voiceDeviceSignInStatus = nil
        isStartingVoiceDeviceSignIn = kind
        errorMessage = nil
        defer {
            if isStartingVoiceDeviceSignIn == kind {
                isStartingVoiceDeviceSignIn = nil
            }
        }
        do {
            let challenge = try await apiClient.startVoiceDeviceSignIn(
                baseURL: ctx.baseURL,
                bearerToken: ctx.token,
                kind: kind
            )
            guard voiceDeviceChallengeGeneration == generation else { return }
            activeVoiceDeviceChallengeUnitId = unit.id
            activeVoiceDeviceChallenge = challenge
            voiceDeviceSignInStatus = "Waiting for sign-in..."
        } catch is CancellationError {
            return
        } catch {
            guard voiceDeviceChallengeGeneration == generation else { return }
            handleError(error, for: unit.id)
        }
    }

    func pollVoiceDeviceSignIn(
        unit: SavedUnit,
        challenge: VoiceDeviceCodeChallenge,
        pollImmediately: Bool = false
    ) async {
        guard let ctx = connectionContext(for: unit) else { return }
        let generation = voiceDeviceChallengeGeneration
        var intervalSeconds = challenge.safePollIntervalSeconds
        var isFirstTick = true
        while !Task.isCancelled,
              voiceDeviceChallengeGeneration == generation,
              activeVoiceDeviceChallenge == challenge {
            let nowEpoch = UInt64(Date().timeIntervalSince1970)
            if challenge.expiresAt > 0, nowEpoch >= challenge.expiresAt {
                dismissVoiceDeviceChallenge()
                errorMessage = "\(challenge.kind.displayTitle) sign-in code expired. Tap Sign In to get a fresh code."
                return
            }
            let immediateCheck = isFirstTick && pollImmediately
            if !immediateCheck {
                let sleepSeconds = isFirstTick ? min(intervalSeconds, 3) : intervalSeconds
                do {
                    try await Task.sleep(for: .seconds(sleepSeconds))
                } catch {
                    return
                }
            }
            isFirstTick = false
            guard !Task.isCancelled,
                  voiceDeviceChallengeGeneration == generation,
                  activeVoiceDeviceChallenge == challenge else {
                return
            }
            if immediateCheck {
                voiceDeviceSignInStatus = "Checking sign-in status..."
            }
            do {
                let poll = try await apiClient.pollVoiceDeviceSignIn(
                    baseURL: ctx.baseURL,
                    bearerToken: ctx.token,
                    kind: challenge.kind
                )
                guard !Task.isCancelled,
                      voiceDeviceChallengeGeneration == generation,
                      activeVoiceDeviceChallenge == challenge else {
                    return
                }
                switch poll.outcome {
                case .authorized(let auth):
                    if let auth, var state = statesByUnitId[unit.id] {
                        state.auth = auth
                        statesByUnitId[unit.id] = state
                    }
                    dismissVoiceDeviceChallenge()
                    statusNotice = "Connected \(challenge.kind.displayTitle) on \(unit.friendlyName)."
                    await refreshUnit(unit, includeSecondary: false)
                    return
                case .slowDown(let extraSecs):
                    intervalSeconds = min(60, intervalSeconds + extraSecs)
                    voiceDeviceSignInStatus = "Waiting for sign-in (checking every \(intervalSeconds)s)..."
                case .pending:
                    voiceDeviceSignInStatus = "Waiting for approval in browser..."
                }
            } catch is CancellationError {
                return
            } catch let apiError as QuackAPIError where apiError.isRetryableDuringDevicePoll {
                guard !Task.isCancelled,
                      voiceDeviceChallengeGeneration == generation,
                      activeVoiceDeviceChallenge == challenge else {
                    return
                }
                if case .rateLimited = apiError {
                    intervalSeconds = min(60, intervalSeconds + 5)
                    voiceDeviceSignInStatus = "Waiting for sign-in (checking every \(intervalSeconds)s)..."
                } else {
                    voiceDeviceSignInStatus = "Reconnecting to \(unit.friendlyName)..."
                }
                do {
                    try await Task.sleep(for: .seconds(2))
                } catch {
                    return
                }
            } catch QuackAPIError.expired {
                if voiceDeviceChallengeGeneration == generation, activeVoiceDeviceChallenge == challenge {
                    dismissVoiceDeviceChallenge()
                    errorMessage = "\(challenge.kind.displayTitle) sign-in code expired. Tap Sign In to get a fresh code."
                }
                return
            } catch {
                if voiceDeviceChallengeGeneration == generation, activeVoiceDeviceChallenge == challenge {
                    dismissVoiceDeviceChallenge()
                    handleError(error, for: unit.id)
                }
                return
            }
        }
    }

    func checkVoiceDeviceSignInNow(unit: SavedUnit, challenge: VoiceDeviceCodeChallenge) async {
        guard let ctx = connectionContext(for: unit) else { return }
        let generation = voiceDeviceChallengeGeneration
        voiceDeviceSignInStatus = "Checking sign-in status..."
        do {
            let poll = try await apiClient.pollVoiceDeviceSignIn(
                baseURL: ctx.baseURL,
                bearerToken: ctx.token,
                kind: challenge.kind
            )
            guard !Task.isCancelled,
                  voiceDeviceChallengeGeneration == generation,
                  activeVoiceDeviceChallenge == challenge else {
                return
            }
            switch poll.outcome {
            case .authorized(let auth):
                if let auth, var state = statesByUnitId[unit.id] {
                    state.auth = auth
                    statesByUnitId[unit.id] = state
                }
                dismissVoiceDeviceChallenge()
                statusNotice = "Connected \(challenge.kind.displayTitle) on \(unit.friendlyName)."
                await refreshUnit(unit, includeSecondary: false)
            case .slowDown(let extraSecs):
                voiceDeviceSignInStatus = "Still pending — will retry in \(max(5, challenge.safePollIntervalSeconds + extraSecs))s."
            case .pending:
                voiceDeviceSignInStatus = "Still waiting for approval — finish in Safari, then return here."
            }
        } catch is CancellationError {
            return
        } catch let apiError as QuackAPIError where apiError.isRetryableDuringDevicePoll {
            if voiceDeviceChallengeGeneration == generation, activeVoiceDeviceChallenge == challenge {
                voiceDeviceSignInStatus = "Reconnecting to \(unit.friendlyName)..."
            }
        } catch QuackAPIError.expired {
            if voiceDeviceChallengeGeneration == generation, activeVoiceDeviceChallenge == challenge {
                dismissVoiceDeviceChallenge()
                errorMessage = "\(challenge.kind.displayTitle) sign-in code expired. Tap Sign In to get a fresh code."
            }
        } catch {
            if voiceDeviceChallengeGeneration == generation, activeVoiceDeviceChallenge == challenge {
                dismissVoiceDeviceChallenge()
                handleError(error, for: unit.id)
            }
        }
    }

    func dismissVoiceDeviceChallenge() {
        voiceDeviceChallengeGeneration &+= 1
        activeVoiceDeviceChallenge = nil
        activeVoiceDeviceChallengeUnitId = nil
        voiceDeviceSignInStatus = nil
    }

    /// Evaluates whether a single display's live voice route is ready and matches its Home anchor.
    func voiceAudit(for unit: SavedUnit) -> DisplayVoiceAudit? {
        guard let unitState = statesByUnitId[unit.id] else { return nil }
        let anchor = primaryOwnerUnit(in: unit.homeId)
        let anchorState = (anchor != nil && anchor?.id != unit.id) ? statesByUnitId[anchor!.id] : nil
        return unitState.voiceAudit(against: anchorState)
    }

    /// Returns all displays in `homeId` whose live voice route is unconfigured or drifted from Home.
    func homeVoiceIssues(in homeId: String) -> [(unit: SavedUnit, audit: DisplayVoiceAudit)] {
        unitStore.units(in: homeId).compactMap { unit in
            guard let audit = voiceAudit(for: unit), audit.needsAttention else { return nil }
            return (unit, audit)
        }
    }

    /// Re-applies the Home anchor's Local AI Server, Voice route, and Brain config directly to one
    /// sibling display (works over LAN HTTP even when Tailscale HTTPS Flock sync is unavailable).
    @discardableResult
    func syncDisplayAIToHome(unit: SavedUnit) async -> Bool {
        guard let anchor = primaryOwnerUnit(in: unit.homeId),
              anchor.id != unit.id,
              let anchorState = statesByUnitId[anchor.id],
              let targetCtx = connectionContext(for: unit) else {
            return false
        }
        if let targetState = statesByUnitId[unit.id], !targetState.isOwner {
            errorMessage = "Owner permissions on \(unit.friendlyName) are required to sync AI settings."
            return false
        }

        let anchorSettings = anchorState.settings.settings
        let anchorAi = anchorState.aiConfig
        let followsVoice = statesByUnitId[unit.id]?.settings.settings.isFollowingHomeVoice ?? true
        var syncedAnything = false

        do {
            if let ls = anchorAi?.localServer,
               !ls.baseUrl.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                let updated = try await apiClient.saveLocalAIServer(
                    baseURL: targetCtx.baseURL,
                    bearerToken: targetCtx.token,
                    serverURL: ls.baseUrl,
                    apiKey: nil,
                    clearApiKey: false,
                    allowLanHttp: ls.allowLanHttp,
                    allowLoopback: ls.allowLoopback,
                    allowTailscale: ls.allowTailscale,
                    applyPreset: nil,
                    discoveredModels: nil,
                    voice: nil
                )
                if var st = statesByUnitId[unit.id] {
                    st.aiConfig = updated
                    statesByUnitId[unit.id] = st
                }
                syncedAnything = true
            }

            if followsVoice {
                let updated = try await apiClient.updateAIVoiceConfig(
                    baseURL: targetCtx.baseURL,
                    bearerToken: targetCtx.token,
                    voiceProvider: anchorSettings.voiceProvider,
                    codexVoice: anchorSettings.codexVoice,
                    xaiVoice: anchorSettings.xaiVoice,
                    geminiVoice: anchorAi?.geminiVoice,
                    localRealtime: anchorAi?.localRealtime,
                    localModular: anchorAi?.localModular,
                    roomOverride: false,
                    skipFlockBroadcast: true
                )
                if var st = statesByUnitId[unit.id] {
                    st.settings.settings.voiceProvider = anchorSettings.voiceProvider
                    st.settings.settings.codexVoice = anchorSettings.codexVoice
                    st.settings.settings.xaiVoice = anchorSettings.xaiVoice
                    st.aiConfig = updated
                    statesByUnitId[unit.id] = st
                }
                syncedAnything = true
            }

            if let s2 = anchorAi?.system2 {
                let updated = try await apiClient.updateAISystem2Config(
                    baseURL: targetCtx.baseURL,
                    bearerToken: targetCtx.token,
                    config: s2
                )
                if var st = statesByUnitId[unit.id] {
                    st.aiConfig = updated
                    statesByUnitId[unit.id] = st
                }
                syncedAnything = true
            }

            if syncedAnything {
                await refreshUnit(unit, includeSecondary: false, silent: true)
                let routeLabel = VoiceRoutingOption.parse(anchorSettings.voiceProvider).shortLabel
                statusNotice = "Synced \(unit.friendlyName) to \(unitStore.home(for: unit).name) AI (\(routeLabel))."
            }
            return syncedAnything
        } catch {
            handleError(error, for: unit.id)
            return false
        }
    }

    /// Pushes the Home anchor's AI configuration to every drifted sibling display in `homeId`.
    @discardableResult
    func syncHomeAI(in homeId: String) async -> Int {
        guard let anchor = primaryOwnerUnit(in: homeId) else { return 0 }
        let siblings = unitStore.units(in: homeId).filter { $0.id != anchor.id }
        var synced = 0
        var unreachable = 0
        for sibling in siblings {
            guard connectionContext(for: sibling) != nil else {
                unreachable += 1
                continue
            }
            if await syncDisplayAIToHome(unit: sibling) {
                synced += 1
            } else {
                unreachable += 1
            }
        }
        let homeName = unitStore.home(id: homeId)?.name ?? "Home"
        if unreachable > 0 {
            statusNotice = "Synced AI to \(synced) display\(synced == 1 ? "" : "s") in \(homeName) (\(unreachable) unreachable)."
        } else if synced > 0 {
            statusNotice = "Synced AI settings across all displays in \(homeName)."
        }
        return synced
    }

    /// Describe the same destinations the save actions will attempt, even
    /// when a sibling is temporarily unreachable and will need to be retried.
    func aiDisplayNames(for unit: SavedUnit, followingVoiceOnly: Bool = false) -> [String] {
        let siblings = ownerSiblings(for: unit).filter { sibling in
            !followingVoiceOnly || statesByUnitId[sibling.id]?.settings.settings.isFollowingHomeVoice != false
        }
        return ([unit] + siblings).map(\.friendlyName)
    }

    private func ownerSiblings(for unit: SavedUnit) -> [SavedUnit] {
        unitStore.units(in: unit.homeId).filter { sibling in
            guard sibling.id != unit.id else { return false }
            if let st = statesByUnitId[sibling.id], !st.isOwner { return false }
            return true
        }
    }

    func updateVoiceProviderPreferences(
        unit: SavedUnit,
        voiceProvider: String? = nil,
        codexVoice: String? = nil,
        xaiVoice: String? = nil
    ) async {
        guard let ctx = connectionContext(for: unit) else { return }
        let rollback = statesByUnitId[unit.id]
        if var optimistic = rollback {
            if let voiceProvider { optimistic.settings.settings.voiceProvider = voiceProvider }
            if let codexVoice { optimistic.settings.settings.codexVoice = codexVoice }
            if let xaiVoice { optimistic.settings.settings.xaiVoice = xaiVoice }
            statesByUnitId[unit.id] = optimistic
        }
        do {
            let updated = try await apiClient.updateVoiceProviderPreferences(
                baseURL: ctx.baseURL,
                bearerToken: ctx.token,
                voiceProvider: voiceProvider,
                codexVoice: codexVoice,
                xaiVoice: xaiVoice
            )
            if var state = statesByUnitId[unit.id] {
                state.settings.settings.voiceProvider = updated.voiceProvider
                state.settings.settings.codexVoice = updated.codexVoice
                state.settings.settings.xaiVoice = updated.xaiVoice
                statesByUnitId[unit.id] = state
            }
            var syncedSiblings = 0
            var skippedSiblings = 0
            for sibling in ownerSiblings(for: unit) {
                let followsVoice = statesByUnitId[sibling.id]?.settings.settings.isFollowingHomeVoice ?? true
                guard followsVoice else { continue }
                guard let sibCtx = connectionContext(for: sibling) else {
                    skippedSiblings += 1
                    continue
                }
                if let sibUpdated = try? await apiClient.updateVoiceProviderPreferences(
                    baseURL: sibCtx.baseURL,
                    bearerToken: sibCtx.token,
                    voiceProvider: voiceProvider,
                    codexVoice: codexVoice,
                    xaiVoice: xaiVoice
                ) {
                    if var sibState = statesByUnitId[sibling.id] {
                        sibState.settings.settings.voiceProvider = sibUpdated.voiceProvider
                        sibState.settings.settings.codexVoice = sibUpdated.codexVoice
                        sibState.settings.settings.xaiVoice = sibUpdated.xaiVoice
                        statesByUnitId[sibling.id] = sibState
                    }
                    syncedSiblings += 1
                    await refreshUnit(sibling, includeSecondary: false, silent: true)
                } else {
                    skippedSiblings += 1
                }
            }
            if skippedSiblings > 0 {
                statusNotice = "Updated live voice on \(syncedSiblings + 1) display\(syncedSiblings == 0 ? "" : "s") (\(skippedSiblings) offline)."
            } else if syncedSiblings > 0 {
                statusNotice = "Updated live voice across \(syncedSiblings + 1) displays in \(unitStore.home(for: unit).name)."
            } else {
                statusNotice = "Updated live voice settings on \(unit.friendlyName)."
            }
            await refreshUnit(unit, includeSecondary: false, silent: true)
        } catch {
            if let rollback { statesByUnitId[unit.id] = rollback }
            handleError(error, for: unit.id)
        }
    }

    func probeAIServer(
        unit: SavedUnit,
        serverURL: String? = nil,
        apiKey: String? = nil,
        allowLanHttp: Bool = true,
        allowLoopback: Bool = false,
        allowTailscale: Bool = true
    ) async -> AiServerProbeResultSnapshot? {
        guard let ctx = connectionContext(for: unit) else { return nil }
        isProbingAIServer = true
        defer { isProbingAIServer = false }
        do {
            let result = try await apiClient.probeAIServer(
                baseURL: ctx.baseURL,
                bearerToken: ctx.token,
                serverURL: serverURL,
                apiKey: apiKey,
                allowLanHttp: allowLanHttp,
                allowLoopback: allowLoopback,
                allowTailscale: allowTailscale
            )
            aiProbeResultsByUnitId[unit.id] = result
            if result.ok {
                statusNotice = "Connected to Local AI Server (\(result.latencyMs) ms · \(result.models.count) models)."
            } else if let err = result.error {
                errorMessage = err
            }
            return result
        } catch {
            handleError(error, for: unit.id)
            return nil
        }
    }

    static func normalizedAIServerRoot(_ raw: String) -> String {
        var trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        while trimmed.hasSuffix("/") {
            trimmed.removeLast()
        }
        if trimmed.hasSuffix("/v1") {
            trimmed.removeLast(3)
        }
        return trimmed
    }

    func saveLocalAIServer(
        unit: SavedUnit,
        serverURL: String,
        apiKey: String? = nil,
        clearApiKey: Bool = false,
        allowLanHttp: Bool = true,
        allowLoopback: Bool = false,
        allowTailscale: Bool = true,
        applyPreset: String? = nil,
        voice: String? = nil
    ) async -> Bool {
        guard let ctx = connectionContext(for: unit) else { return false }
        let discovered: RecommendedAiModelsSnapshot? = {
            guard let probe = aiProbeResultsByUnitId[unit.id],
                  probe.ok,
                  Self.normalizedAIServerRoot(probe.baseUrl) == Self.normalizedAIServerRoot(serverURL) else {
                return nil
            }
            return probe.recommended
        }()
        do {
            let updated = try await apiClient.saveLocalAIServer(
                baseURL: ctx.baseURL,
                bearerToken: ctx.token,
                serverURL: serverURL,
                apiKey: apiKey,
                clearApiKey: clearApiKey,
                allowLanHttp: allowLanHttp,
                allowLoopback: allowLoopback,
                allowTailscale: allowTailscale,
                applyPreset: applyPreset,
                discoveredModels: discovered,
                voice: voice
            )
            if var state = statesByUnitId[unit.id] {
                state.aiConfig = updated
                statesByUnitId[unit.id] = state
            }
            var syncedSiblings = 0
            var skippedSiblings = 0
            for sibling in ownerSiblings(for: unit) {
                guard let sibCtx = connectionContext(for: sibling) else {
                    skippedSiblings += 1
                    continue
                }
                let sibFollowsVoice = statesByUnitId[sibling.id]?.settings.settings.isFollowingHomeVoice ?? true
                let sibPreset = RuntimeAiConfigSnapshot.siblingLocalAIServerPreset(
                    anchorPreset: applyPreset,
                    siblingFollowsHomeVoice: sibFollowsVoice
                )
                if let sibUpdated = try? await apiClient.saveLocalAIServer(
                    baseURL: sibCtx.baseURL,
                    bearerToken: sibCtx.token,
                    serverURL: serverURL,
                    apiKey: apiKey,
                    clearApiKey: clearApiKey,
                    allowLanHttp: allowLanHttp,
                    allowLoopback: allowLoopback,
                    allowTailscale: allowTailscale,
                    applyPreset: sibPreset,
                    discoveredModels: discovered,
                    voice: voice
                ) {
                    if var sibState = statesByUnitId[sibling.id] {
                        sibState.aiConfig = sibUpdated
                        statesByUnitId[sibling.id] = sibState
                    }
                    syncedSiblings += 1
                    await refreshUnit(sibling, includeSecondary: false, silent: true)
                } else {
                    skippedSiblings += 1
                }
            }
            let verb = applyPreset != nil ? "Connected home AI" : "Saved home server"
            if skippedSiblings > 0 {
                statusNotice = "\(verb) on \(syncedSiblings + 1) display\(syncedSiblings == 0 ? "" : "s") (\(skippedSiblings) offline)."
            } else if syncedSiblings > 0 {
                statusNotice = "\(verb) across \(syncedSiblings + 1) displays in \(unitStore.home(for: unit).name)."
            } else {
                statusNotice = "\(verb) on \(unit.friendlyName)."
            }
            await refreshUnit(unit, includeSecondary: false, silent: true)
            return true
        } catch {
            handleError(error, for: unit.id)
            return false
        }
    }

    func updateAIVoiceConfig(
        unit: SavedUnit,
        voiceProvider: String? = nil,
        codexVoice: String? = nil,
        xaiVoice: String? = nil,
        geminiVoice: String? = nil,
        localRealtime: LocalRealtimeVoiceConfigSnapshot? = nil,
        localModular: LocalModularVoiceConfigSnapshot? = nil,
        roomOverride: Bool = false
    ) async -> Bool {
        guard let ctx = connectionContext(for: unit) else { return false }
        do {
            let updated = try await apiClient.updateAIVoiceConfig(
                baseURL: ctx.baseURL,
                bearerToken: ctx.token,
                voiceProvider: voiceProvider,
                codexVoice: codexVoice,
                xaiVoice: xaiVoice,
                geminiVoice: geminiVoice,
                localRealtime: localRealtime,
                localModular: localModular,
                roomOverride: roomOverride,
                skipFlockBroadcast: false
            )
            if var state = statesByUnitId[unit.id] {
                if let voiceProvider { state.settings.settings.voiceProvider = voiceProvider }
                if let codexVoice { state.settings.settings.codexVoice = codexVoice }
                if let xaiVoice { state.settings.settings.xaiVoice = xaiVoice }
                state.aiConfig = updated
                statesByUnitId[unit.id] = state
            }
            var syncedSiblings = 0
            var skippedSiblings = 0
            if !roomOverride {
                for sibling in ownerSiblings(for: unit) {
                    let followsVoice = statesByUnitId[sibling.id]?.settings.settings.isFollowingHomeVoice ?? true
                    guard followsVoice else { continue }
                    guard let sibCtx = connectionContext(for: sibling) else {
                        skippedSiblings += 1
                        continue
                    }
                    if let sibUpdated = try? await apiClient.updateAIVoiceConfig(
                        baseURL: sibCtx.baseURL,
                        bearerToken: sibCtx.token,
                        voiceProvider: voiceProvider,
                        codexVoice: codexVoice,
                        xaiVoice: xaiVoice,
                        geminiVoice: geminiVoice,
                        localRealtime: localRealtime,
                        localModular: localModular,
                        roomOverride: false,
                        skipFlockBroadcast: true
                    ) {
                        if var sibState = statesByUnitId[sibling.id] {
                            if let voiceProvider { sibState.settings.settings.voiceProvider = voiceProvider }
                            if let codexVoice { sibState.settings.settings.codexVoice = codexVoice }
                            if let xaiVoice { sibState.settings.settings.xaiVoice = xaiVoice }
                            sibState.aiConfig = sibUpdated
                            statesByUnitId[sibling.id] = sibState
                        }
                        syncedSiblings += 1
                        await refreshUnit(sibling, includeSecondary: false, silent: true)
                    } else {
                        skippedSiblings += 1
                    }
                }
            }
            if roomOverride {
                statusNotice = "Saved the voice for \(unit.friendlyName)."
            } else if skippedSiblings > 0 {
                statusNotice = "Updated voice on \(syncedSiblings + 1) display\(syncedSiblings == 0 ? "" : "s") (\(skippedSiblings) offline)."
            } else if syncedSiblings > 0 {
                statusNotice = "Updated voice across \(syncedSiblings + 1) displays in \(unitStore.home(for: unit).name)."
            } else {
                statusNotice = "Updated voice settings for \(unitStore.home(for: unit).name)."
            }
            await refreshUnit(unit, includeSecondary: false, silent: true)
            return true
        } catch {
            handleError(error, for: unit.id)
            return false
        }
    }

    func updateAISystem2Config(
        unit: SavedUnit,
        config: RuntimeSystem2ConfigSnapshot
    ) async -> Bool {
        guard let ctx = connectionContext(for: unit) else { return false }
        do {
            let updated = try await apiClient.updateAISystem2Config(
                baseURL: ctx.baseURL,
                bearerToken: ctx.token,
                config: config
            )
            if var state = statesByUnitId[unit.id] {
                state.aiConfig = updated
                statesByUnitId[unit.id] = state
            }
            var syncedSiblings = 0
            var skippedSiblings = 0
            for sibling in ownerSiblings(for: unit) {
                guard let sibCtx = connectionContext(for: sibling) else {
                    skippedSiblings += 1
                    continue
                }
                if let sibUpdated = try? await apiClient.updateAISystem2Config(
                    baseURL: sibCtx.baseURL,
                    bearerToken: sibCtx.token,
                    config: config
                ) {
                    if var sibState = statesByUnitId[sibling.id] {
                        sibState.aiConfig = sibUpdated
                        statesByUnitId[sibling.id] = sibState
                    }
                    syncedSiblings += 1
                    await refreshUnit(sibling, includeSecondary: false, silent: true)
                } else {
                    skippedSiblings += 1
                }
            }
            if skippedSiblings > 0 {
                statusNotice = "Updated AI settings on \(syncedSiblings + 1) display\(syncedSiblings == 0 ? "" : "s") (\(skippedSiblings) offline)."
            } else if syncedSiblings > 0 {
                statusNotice = "Updated AI settings across \(syncedSiblings + 1) displays in \(unitStore.home(for: unit).name)."
            } else {
                statusNotice = "Updated AI settings on \(unit.friendlyName)."
            }
            await refreshUnit(unit, includeSecondary: false, silent: true)
            return true
        } catch {
            handleError(error, for: unit.id)
            return false
        }
    }

    func updateApiUsageBudget(
        unit: SavedUnit,
        monthlyBudgetUsd: Double?,
        budgetResetDay: Int
    ) async -> Bool {
        guard let ctx = connectionContext(for: unit) else { return false }
        do {
            let updated = try await apiClient.updateApiUsageBudget(
                baseURL: ctx.baseURL,
                bearerToken: ctx.token,
                monthlyBudgetUsd: monthlyBudgetUsd,
                budgetResetDay: budgetResetDay
            )
            if var state = statesByUnitId[unit.id] {
                state.apiUsage = updated
                state.settings.settings.monthlyBudgetUsd = updated.monthlyBudgetUsd
                state.settings.settings.budgetResetDay = updated.budgetResetDay
                statesByUnitId[unit.id] = state
            }
            if let cap = monthlyBudgetUsd {
                statusNotice = "Monthly AI credit cap set to \(ApiUsageSnapshot.formatCompactCap(cap)) on \(unit.friendlyName)."
            } else {
                statusNotice = "Monthly AI credit cap cleared on \(unit.friendlyName)."
            }
            await refreshUnit(unit, includeSecondary: false)
            return true
        } catch {
            handleError(error, for: unit.id)
            return false
        }
    }

    func runNativeOAuth(unit: SavedUnit, providerId: String) async {
        if isDemoMode {
            _ = await saveAIProviderKey(unit: unit, providerId: providerId, apiKey: "demo-oauth")
            statusNotice = "Connected \(providerId.capitalized)."
            return
        }
        guard let ctx = connectionContext(for: unit) else { return }
        do {
            let started = try await apiClient.startOAuth(
                baseURL: ctx.baseURL,
                bearerToken: ctx.token,
                provider: providerId,
                redirectURI: "quack://oauth/callback"
            )
            let result = try await oauthBridge.startOAuth(
                authorizeURLString: started.authorizeUrl,
                provider: providerId,
                expectedState: started.state,
                callbackScheme: "quack",
                callbackHost: "oauth",
                callbackPath: "/callback"
            )
            try await apiClient.exchangeOAuth(
                baseURL: ctx.baseURL,
                bearerToken: ctx.token,
                provider: providerId,
                state: result.state,
                code: result.code
            )
            statusNotice = "Connected \(providerId.capitalized) via Safari."
            await refreshUnit(unit, includeSecondary: false)
        } catch OAuthSessionError.cancelled {
            return
        } catch {
            handleError(error, for: unit.id)
        }
    }

    // MARK: - Home Assistant Integration

    func homeAssistantStatus(for unitId: String) -> HomeAssistantStatusSnapshot? {
        let state = statesByUnitId[unitId]
        guard state?.isOwner != false else { return state?.homeAssistant }
        return haStatusesByUnitId[unitId] ?? state?.homeAssistant
    }

    func refreshHomeAssistantFlock(from unit: SavedUnit) async {
        guard let context = connectionContext(for: unit) else { return }
        let generation = (haRefreshGenerations[unit.id] ?? 0) &+ 1
        haRefreshGenerations[unit.id] = generation
        guard let status = try? await apiClient.fetchHomeAssistantStatus(baseURL: context.baseURL, bearerToken: context.token),
              !Task.isCancelled, haRefreshGenerations[unit.id] == generation else { return }
        haStatusesByUnitId[unit.id] = status

        let eligible = Set(status.flockPeers.filter(\.secure).map(\.id))
        let peers = unitStore.savedUnits.filter { eligible.contains($0.id) }
        await withTaskGroup(of: Void.self) { group in
            for peer in peers {
                guard let context = connectionContext(for: peer) else { continue }
                group.addTask { [apiClient, weak self] in
                    guard let snapshot = try? await apiClient.fetchHomeAssistantStatus(
                        baseURL: context.baseURL, bearerToken: context.token
                    ) else { return }
                    await self?.acceptFlockPeerStatus(snapshot, peerId: peer.id, sourceId: unit.id, generation: generation)
                }
            }
        }
    }

    private func acceptFlockPeerStatus(
        _ snapshot: HomeAssistantStatusSnapshot, peerId: String, sourceId: String, generation: UInt64
    ) {
        guard !Task.isCancelled, haRefreshGenerations[sourceId] == generation,
              statesByUnitId[peerId]?.isOwner != false else { return }
        if let incoming = snapshot.flockRevision,
           let current = haStatusesByUnitId[peerId]?.flockRevision,
           (incoming.timestampMs, incoming.unitId) < (current.timestampMs, current.unitId) {
            return
        }
        haStatusesByUnitId[peerId] = snapshot
    }

    func startHomeAssistantDiscovery() {
        if !isDemoMode {
            haDiscovery.start()
        }
    }

    func stopHomeAssistantDiscovery() {
        if !isDemoMode {
            haDiscovery.stop()
        }
    }

    func runHomeAssistantOAuth(unit: SavedUnit, hassURL: String) async -> Bool {
        let normalizedURL: URL
        do {
            normalizedURL = try OAuthValidator.normalizeHomeAssistantBaseURL(hassURL)
        } catch {
            errorMessage = "Enter a valid Home Assistant URL (http:// on home Wi-Fi or https:// remotely)."
            return false
        }

        if isDemoMode {
            statusNotice = "Connected \(unit.friendlyName) to Home Assistant via Safari."
            return true
        }

        guard let ctx = connectionContext(for: unit) else { return false }
        do {
            let started = try await apiClient.startHomeAssistantOAuth(
                baseURL: ctx.baseURL,
                bearerToken: ctx.token,
                hassURL: normalizedURL.absoluteString,
                redirectURI: "quack://ha/callback"
            )
            try await oauthBridge.startHomeAssistantOAuth(
                authorizeURLString: started.authorizeUrl,
                expectedBaseURL: normalizedURL,
                expectedState: started.state,
                callbackScheme: "quack",
                callbackHost: "ha",
                callbackPath: "/callback"
            )
            statusNotice = "Home Assistant connected."
            await refreshHomeAssistantFlock(from: unit)
            return true
        } catch OAuthSessionError.cancelled {
            return false
        } catch {
            handleError(error, for: unit.id)
            return false
        }
    }

    func connectHomeAssistantToken(unit: SavedUnit, hassURL: String, token: String) async -> Bool {
        let normalizedURL: URL
        do {
            normalizedURL = try OAuthValidator.normalizeHomeAssistantBaseURL(hassURL)
        } catch {
            errorMessage = "Enter a valid Home Assistant URL (http:// on home Wi-Fi or https:// remotely)."
            return false
        }
        let cleanedToken = token.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !cleanedToken.isEmpty else {
            errorMessage = "Paste a Home Assistant Long-Lived Access Token."
            return false
        }
        guard let ctx = connectionContext(for: unit) else { return false }
        do {
            let status = try await apiClient.connectHomeAssistantToken(
                baseURL: ctx.baseURL,
                bearerToken: ctx.token,
                hassURL: normalizedURL.absoluteString,
                token: cleanedToken
            )
            haStatusesByUnitId[unit.id] = status
            statusNotice = "Home Assistant connected."
            await refreshHomeAssistantFlock(from: unit)
            return true
        } catch {
            handleError(error, for: unit.id)
            return false
        }
    }

    func disconnectHomeAssistant(unit: SavedUnit) async {
        guard let ctx = connectionContext(for: unit) else { return }
        do {
            let status = try await apiClient.disconnectHomeAssistant(baseURL: ctx.baseURL, bearerToken: ctx.token)
            haStatusesByUnitId[unit.id] = status
            statusNotice = "Home Assistant disconnected."
            await refreshHomeAssistantFlock(from: unit)
        } catch {
            handleError(error, for: unit.id)
        }
    }

    func setDefaultMusicProvider(unit: SavedUnit, providerId: String) async {
        guard let ctx = connectionContext(for: unit) else { return }
        let rollback = statesByUnitId[unit.id]
        if var optimistic = rollback {
            let updated = optimistic.music.providers.map { p in
                MusicProviderSummary(id: p.id, name: p.name, isDefault: p.id == providerId, accounts: p.accounts, supportsAccountLink: p.supportsAccountLink)
            }
            optimistic.music = MusicStatusSnapshot(defaultProvider: providerId, defaultAccount: optimistic.music.defaultAccount, activeChallenge: optimistic.music.activeChallenge, providers: updated)
            statesByUnitId[unit.id] = optimistic
        }
        do {
            _ = try await apiClient.invokeTool(
                baseURL: ctx.baseURL,
                bearerToken: ctx.token,
                tool: "music.set_default",
                args: ["provider": .string(providerId)]
            )
            await refreshUnit(unit, includeSecondary: false, silent: true)
        } catch {
            if let rollback { statesByUnitId[unit.id] = rollback }
            handleError(error, for: unit.id)
        }
    }

    func startMusicAccountLink(unit: SavedUnit, providerId: String) async {
        guard let context = connectionContext(for: unit) else { return }
        do {
            activeMusicChallenge = try await apiClient.startMusicAccountLink(
                baseURL: context.baseURL, bearerToken: context.token, provider: providerId
            )
        } catch {
            handleError(error, for: unit.id)
        }
    }

    func finishSpotifyLink(unit: SavedUnit, challenge: MusicLinkChallenge) async {
        if isDemoMode {
            await musicAccountLinked(unit: unit, challenge: challenge)
            return
        }
        guard let context = connectionContext(for: unit),
              let rawURL = challenge.qrUrl, let id = challenge.challengeId else { return }
        do {
            _ = try OAuthValidator.validateMusicLinkURL(challenge)
            let callback = try await oauthBridge.startOAuth(
                authorizeURLString: rawURL, provider: "spotify", expectedState: id,
                callbackScheme: "quack-spotify", callbackHost: "oauth", callbackPath: "/callback"
            )
            let result = try await apiClient.finishMusicAccountLink(
                baseURL: context.baseURL, bearerToken: context.token, challengeId: id, code: callback.code
            )
            if result.status == .linked {
                await musicAccountLinked(unit: unit, challenge: challenge)
            }
        } catch OAuthSessionError.cancelled {
            return
        } catch {
            dismissMusicChallenge()
            handleError(error, for: unit.id)
        }
    }

    func pollYouTubeMusicLink(unit: SavedUnit, challenge: MusicLinkChallenge) async {
        guard let context = connectionContext(for: unit), let id = challenge.challengeId else { return }
        do {
            while !Task.isCancelled, activeMusicChallenge == challenge {
                let result = try await apiClient.finishMusicAccountLink(
                    baseURL: context.baseURL, bearerToken: context.token, challengeId: id, code: nil
                )
                if result.status == .linked {
                    await musicAccountLinked(unit: unit, challenge: challenge)
                    return
                }
                try await Task.sleep(for: .seconds(5))
            }
        } catch is CancellationError {
            return
        } catch {
            if activeMusicChallenge == challenge { dismissMusicChallenge() }
            handleError(error, for: unit.id)
        }
    }

    private func musicAccountLinked(unit: SavedUnit, challenge: MusicLinkChallenge) async {
        if activeMusicChallenge == challenge { dismissMusicChallenge() }
        statusNotice = "Music account linked to \(unit.friendlyName)."
        await refreshUnit(unit, includeSecondary: false)
    }

    func dismissMusicChallenge() {
        activeMusicChallenge = nil
    }

    func syncAppleCalendars(
        unit: SavedUnit,
        calendarIds: [String],
        shareWithLinked: Bool
    ) async -> Bool {
        guard !calendarIds.isEmpty else {
            errorMessage = CalendarSyncError.noCalendarsSelected.localizedDescription
            return false
        }
        guard let ctx = connectionContext(for: unit) else { return false }
        if isDemoMode {
            unitStore.updateCalendarSync(
                unitId: unit.id,
                enabled: true,
                calendarIds: calendarIds,
                shareWithLinked: shareWithLinked
            )
            statusNotice = "Synced \(calendarIds.count) selected iPhone calendar(s)."
            return true
        }
        do {
            let latestSaved = unitStore.savedUnits.first(where: { $0.id == unit.id }) ?? unit
            let pairedDeviceId = statesByUnitId[unit.id]?.currentDevice.id
            // Reuse the persisted per-unit source label so foreground and background calendar
            // syncs ALWAYS replace the exact same server namespace on the display.
            let sourceLabel = latestSaved.calendarSourceLabel
                ?? EventKitSyncBridge.deviceScopedSourceLabel(pairedDeviceId: pairedDeviceId)
            let summary = try await EventKitSyncBridge.shared.syncEvents(
                to: ctx.baseURL,
                bearerToken: ctx.token,
                calendarIds: calendarIds,
                shareWithLinked: shareWithLinked,
                sourceLabel: sourceLabel
            )
            unitStore.updateCalendarSync(
                unitId: unit.id,
                enabled: true,
                calendarIds: calendarIds,
                shareWithLinked: shareWithLinked,
                sourceLabel: sourceLabel
            )
            _ = EventKitSyncBridge.scheduleBackgroundSync()
            statusNotice = "Synced \(summary.syncedCount) events (\(summary.birthdayCount) birthdays) from \(summary.calendarCount) calendar(s)."
            await refreshUnit(unit, includeSecondary: false)
            return true
        } catch {
            handleError(error, for: unit.id)
            return false
        }
    }

    func updateVoiceMemory(unit: SavedUnit, action: String, requestId: String? = nil) async {
        guard let ctx = connectionContext(for: unit) else { return }
        let rollback = statesByUnitId[unit.id]
        if var optimistic = rollback {
            optimistic.voiceMemory = VoiceMemoryStatus(
                enabled: action == "enable" || action == "arm" || action == "confirm",
                roomListening: action == "room" || action == "enable",
                available: optimistic.voiceMemory.available,
                consent: (action == "erase" || action == "forget_me") ? "idle" : optimistic.voiceMemory.consent,
                privateRequest: (action == "allow_private" || action == "deny_private") ? nil : optimistic.voiceMemory.privateRequest
            )
            statesByUnitId[unit.id] = optimistic
        }
        do {
            _ = try await apiClient.updateVoiceMemory(
                baseURL: ctx.baseURL,
                bearerToken: ctx.token,
                action: action,
                requestId: requestId
            )
            await refreshUnit(unit, includeSecondary: false, silent: true)
        } catch {
            if let rollback { statesByUnitId[unit.id] = rollback }
            handleError(error, for: unit.id)
        }
    }

    func saveMemberName(_ value: String) async {
        guard !isDemoMode else { return }
        unitStore.memberDeviceName = value
        let name = unitStore.memberDeviceName
        clearMessages()
        await withTaskGroup(of: Void.self) { group in
            for unit in unitStore.savedUnits where unitStore.hasToken(for: unit.id) {
                group.addTask { [weak self] in
                    await self?.renameDevice(unit: unit, id: nil, name: name)
                }
            }
        }
    }

    func renameDevice(unit: SavedUnit, id: String?, name: String) async {
        guard !Task.isCancelled, id != nil || unitStore.memberDeviceName == name else { return }
        guard let ctx = connectionContext(for: unit) else {
            errorMessage = "Can’t reach \(unit.friendlyName) to update the name."
            return
        }
        do {
            try await apiClient.renameDevice(baseURL: ctx.baseURL, bearerToken: ctx.token, id: id, deviceName: name)
            await refreshUnit(unit, includeSecondary: false, silent: true)
        } catch {
            handleError(error, for: unit.id)
        }
    }

    func setDeviceRole(unit: SavedUnit, deviceId: String, role: DeviceRole) async {
        guard let ctx = connectionContext(for: unit) else { return }
        do {
            try await apiClient.setDeviceRole(baseURL: ctx.baseURL, bearerToken: ctx.token, deviceId: deviceId, role: role)
            await refreshUnit(unit, includeSecondary: false)
        } catch {
            handleError(error, for: unit.id)
        }
    }

    func revokeDevice(unit: SavedUnit, deviceId: String) async {
        guard let ctx = connectionContext(for: unit) else { return }
        do {
            let leaving = statesByUnitId[unit.id]?.currentDevice.id == deviceId
            try await apiClient.revokeDevice(baseURL: ctx.baseURL, bearerToken: ctx.token, deviceId: deviceId)
            if leaving {
                forgetUnit(id: unit.id)
            } else {
                await refreshUnit(unit, includeSecondary: false)
            }
        } catch {
            handleError(error, for: unit.id)
        }
    }

    private func backupRequest<T: Sendable>(
        unit: SavedUnit, refresh: Bool = true, operation: @MainActor (URL, String) async throws -> T
    ) async throws -> T {
        guard let ctx = connectionContext(for: unit) else { throw QuackAPIError.invalidEndpoint }
        do {
            let result = try await operation(ctx.baseURL, ctx.token)
            if refresh { await refreshUnit(unit, includeSecondary: true, silent: true) }
            return result
        } catch {
            handleError(error, for: unit.id, surfaceError: false)
            throw error
        }
    }

    func revealRecoveryKey(unit: SavedUnit) async throws -> String {
        try await backupRequest(unit: unit) { url, token in
            let response = try await apiClient.revealRecoveryKey(baseURL: url, bearerToken: token)
            guard let key = response.resolvedKey else {
                throw QuackAPIError.conflict(response.message ?? "The recovery key is unavailable.")
            }
            return key
        }
    }

    func rotateRecoveryKey(unit: SavedUnit, currentRecoveryKey: String) async throws -> String {
        try await backupRequest(unit: unit) { url, token in
            let response = try await apiClient.rotateRecoveryKey(
                baseURL: url, bearerToken: token, currentRecoveryKey: currentRecoveryKey
            )
            guard let key = response.resolvedKey else {
                throw QuackAPIError.conflict(response.message ?? "Couldn’t change the recovery key.")
            }
            return key
        }
    }

    func generatePullToken(unit: SavedUnit) async throws -> String {
        try await backupRequest(unit: unit) { url, token in
            let response = try await apiClient.generateBackupPullToken(baseURL: url, bearerToken: token)
            guard let token = response.resolvedToken else { throw QuackAPIError.conflict("No backup token returned.") }
            return token
        }
    }

    func downloadLatestBackup(unit: SavedUnit, includePacks: Bool = false) async throws -> Data {
        try await backupRequest(unit: unit, refresh: false) { url, token in
            try await apiClient.downloadLatestBackup(baseURL: url, bearerToken: token, includePacks: includePacks)
        }
    }

    func restoreBackup(unit: SavedUnit, archiveData: Data, recoveryKey: String) async throws -> BackupRestoreResponse {
        try await backupRequest(unit: unit) { url, token in
            let response = try await apiClient.restoreBackup(
                baseURL: url, bearerToken: token, archiveData: archiveData, recoveryKey: recoveryKey
            )
            guard response.ok else { throw QuackAPIError.conflict(response.error ?? "Backup restore failed.") }
            return response
        }
    }

    // MARK: - Home Entity, Auto-SameHome Linking & Defaults Fan-Out

    var activeHome: QuackHome {
        unitStore.activeHome
    }

    var activeHomeUnits: [SavedUnit] {
        unitStore.activeHomeUnits
    }

    /// Selects the authoritative anchor display for a Home (prefers online Owner units
    /// that already hold ready voice routing / configured AI accounts or local servers,
    /// with deterministic tie-breaking by unit ID).
    func primaryOwnerUnit(in homeId: String) -> SavedUnit? {
        let units = unitStore.units(in: homeId)
        guard !units.isEmpty else { return nil }
        return units.max { lhs, rhs in
            let lhsScore = anchorScore(for: lhs)
            let rhsScore = anchorScore(for: rhs)
            if lhsScore != rhsScore {
                return lhsScore < rhsScore
            }
            return lhs.id > rhs.id
        }
    }

    /// Diagnostic events belong to one home and require current owner access.
    func logDisplays(in homeId: String) -> [SavedUnit] {
        unitStore.units(in: homeId).filter { unit in
            !authExpiredUnitIds.contains(unit.id) && state(for: unit.id)?.isOwner == true
        }
    }

    private func anchorScore(for unit: SavedUnit) -> Int {
        var score = 0
        if unitStore.hasToken(for: unit.id) { score += 10 }
        if unitStore.isOnline(unit, discovered: discovery.discoveredUnits) { score += 20 }
        if let state = statesByUnitId[unit.id] {
            score += 30
            if state.isOwner { score += 40 }
            if state.auth.providers.contains(where: \.configured) { score += 50 }
            if state.isVoiceRoutingReady() { score += 60 }
            if !state.trimmedLocalAIServerUrl.isEmpty { score += 30 }
        }
        return score
    }

    /// Summarizes how many displays in `homeId` are linked via `same_home` peer sync with the Home anchor.
    func homeSyncSummary(for homeId: String) -> (total: Int, linked: Int, unlinked: [SavedUnit]) {
        let units = unitStore.units(in: homeId)
        guard units.count >= 2, let anchor = primaryOwnerUnit(in: homeId) else {
            return (units.count, units.count, [])
        }
        let anchorPeerUnitIds = Set(
            (statesByUnitId[anchor.id]?.family.peers ?? [])
                .filter { $0.scope == "same_home" }
                .flatMap { [$0.unitId, $0.id] }
        )
        let unlinked = units.filter { sibling in
            guard sibling.id != anchor.id else { return false }
            if anchorPeerUnitIds.contains(sibling.id) {
                return false
            }
            let siblingPeers = (statesByUnitId[sibling.id]?.family.peers ?? [])
                .filter { $0.scope == "same_home" }
            return !siblingPeers.contains { $0.unitId == anchor.id || $0.id == anchor.id }
        }
        return (units.count, units.count - unlinked.count, unlinked)
    }

    /// Brokers automatic `SameHome` peer linking across all reachable displays in `homeId`
    /// so AI credentials, AI runtime config, Home Assistant, Photos, and Events stay synced
    /// across the household without manual invite codes.
    @discardableResult
    func autoLinkSameHomePeers(in homeId: String, surfaceNotice: Bool = false) async -> Int {
        let homeName = unitStore.home(id: homeId)?.name ?? "Home"
        if isDemoMode {
            if surfaceNotice {
                statusNotice = "All displays in \(homeName) are linked and synced."
            }
            return 0
        }
        let summary = homeSyncSummary(for: homeId)
        guard summary.total >= 2,
              let anchor = primaryOwnerUnit(in: homeId),
              let anchorCtx = connectionContext(for: anchor) else {
            if surfaceNotice {
                statusNotice = "Add at least two reachable displays to sync \(homeName)."
            }
            return 0
        }
        if let anchorState = statesByUnitId[anchor.id], !anchorState.isOwner {
            if surfaceNotice {
                errorMessage = "Owner permissions on \(anchor.friendlyName) are required to link displays in \(homeName)."
            }
            return 0
        }
        guard !summary.unlinked.isEmpty else {
            if surfaceNotice {
                statusNotice = "All \(summary.total) displays in \(homeName) are already linked."
            }
            return 0
        }

        let anchorTailscaleHTTPS = anchor.usableRoutes.first(where: {
            $0.kind == .tailscale && $0.isHTTPS
        })?.url?.absoluteString
        let anchorLanURL = anchor.usableRoutes.first(where: { $0.kind == .lan })?.url?.absoluteString
        let fallbackPeerBaseURL = anchorLanURL ?? anchorCtx.baseURL.absoluteString
        var linkedCount = 0
        var linkedUnits: [SavedUnit] = []
        var firstError: Error?

        for sibling in summary.unlinked {
            guard let targetCtx = connectionContext(for: sibling) else { continue }
            let siblingHasTailscale = sibling.usableRoutes.contains { $0.kind == .tailscale }
            let peerBaseURL = (siblingHasTailscale ? anchorTailscaleHTTPS : nil) ?? fallbackPeerBaseURL
            do {
                let invite = try await apiClient.createLinkInvite(
                    baseURL: anchorCtx.baseURL,
                    bearerToken: anchorCtx.token,
                    scope: "same_home"
                )
                try await apiClient.joinLinkPeer(
                    baseURL: targetCtx.baseURL,
                    bearerToken: targetCtx.token,
                    peerURL: peerBaseURL,
                    inviteCode: invite.code,
                    peerName: anchor.friendlyName,
                    scope: "same_home"
                )
                linkedCount += 1
                linkedUnits.append(sibling)
            } catch {
                if firstError == nil {
                    firstError = error
                }
            }
        }

        if linkedCount > 0 {
            await refreshUnit(anchor, includeSecondary: false, silent: true)
            for sibling in linkedUnits {
                await refreshUnit(sibling, includeSecondary: false, silent: true)
            }
            statusNotice = "Linked & synced \(linkedCount) display\(linkedCount == 1 ? "" : "s") in \(homeName)."
        } else if surfaceNotice {
            if let firstError {
                handleError(firstError, for: anchor.id)
            } else {
                statusNotice = "No reachable unlinked displays found in \(homeName)."
            }
        }
        return linkedCount
    }

    /// Reassigns a display to a different `QuackHome`, cleanly unlinking `same_home` peers
    /// from its previous Home and automatically linking peers in the target Home.
    func moveUnit(_ unit: SavedUnit, toHome targetHomeId: String) async {
        guard unit.homeId != targetHomeId,
              let targetHome = unitStore.home(id: targetHomeId) else {
            return
        }
        let previousHomeId = unit.homeId
        let previousSiblingIds = Set(
            unitStore.units(in: previousHomeId)
                .map(\.id)
                .filter { $0 != unit.id }
        )

        if !isDemoMode, !previousSiblingIds.isEmpty {
            if let unitCtx = connectionContext(for: unit) {
                let unitPeers = statesByUnitId[unit.id]?.family.peers ?? []
                let oldPeers = unitPeers.filter {
                    $0.scope == "same_home" && (previousSiblingIds.contains($0.unitId) || previousSiblingIds.contains($0.id))
                }
                for peer in oldPeers {
                    try? await apiClient.unlinkPeer(baseURL: unitCtx.baseURL, bearerToken: unitCtx.token, peerId: peer.id)
                }
            }
            for sibling in unitStore.units(in: previousHomeId) where sibling.id != unit.id {
                if let siblingCtx = connectionContext(for: sibling) {
                    let siblingPeers = statesByUnitId[sibling.id]?.family.peers ?? []
                    let matchingPeers = siblingPeers.filter {
                        $0.scope == "same_home" && ($0.unitId == unit.id || $0.id == unit.id)
                    }
                    for peer in matchingPeers {
                        try? await apiClient.unlinkPeer(baseURL: siblingCtx.baseURL, bearerToken: siblingCtx.token, peerId: peer.id)
                    }
                }
            }
        }

        unitStore.assignUnit(unit.id, toHome: targetHomeId)
        let linked = await autoLinkSameHomePeers(in: targetHomeId, surfaceNotice: false)
        statusNotice = linked > 0
            ? "Moved \(unit.friendlyName) to \(targetHome.name) and synced Home accounts."
            : "Moved \(unit.friendlyName) to \(targetHome.name)."
    }

    /// Persists Home visual & screensaver defaults and fans them out to every reachable
    /// display in `homeId` that follows the Home for each respective key.
    func applyHomeDefaults(_ defaults: HomeDefaults, in homeId: String) async {
        unitStore.updateHomeDefaults(homeId: homeId, defaults: defaults)
        let homeName = unitStore.home(id: homeId)?.name ?? "Home"
        let units = unitStore.units(in: homeId)
        guard !units.isEmpty else {
            statusNotice = "Saved defaults for \(homeName)."
            return
        }

        var updatedCount = 0
        var skipped = [String]()
        for unit in units {
            guard let settings = statesByUnitId[unit.id]?.settings.settings else {
                skipped.append(unit.friendlyName)
                continue
            }
            let args = defaults.patch(for: settings)
            guard !args.isEmpty else { continue }
            if await patchSettings(unit: unit, args: args) {
                updatedCount += 1
            } else {
                skipped.append(unit.friendlyName)
            }
        }

        var notice = "Saved defaults for \(homeName). Updated \(updatedCount) display\(updatedCount == 1 ? "" : "s")."
        if !skipped.isEmpty {
            notice += " Still waiting for \(skipped.formatted(.list(type: .and)))."
        }
        statusNotice = notice
    }

    /// Toggles room-level override keys on a single display. When returning a key to
    /// `Follow Home` (`enabled == false`), immediately re-applies the Home's current default.
    func setRoomOverrides(unit: SavedUnit, keys: [HomeOverrideKey], enabled: Bool) async {
        let current = statesByUnitId[unit.id]?.settings.settings.homeOverrides ?? []
        var updated = Set(current)
        for key in keys {
            if enabled {
                updated.insert(key.rawValue)
            } else {
                updated.remove(key.rawValue)
            }
        }
        var args: [String: JSONValue] = [
            "home_overrides": .array(updated.sorted().map { .string($0) })
        ]
        let homeDefaults = unitStore.home(for: unit).defaults
        if !enabled {
            if keys.contains(.palette) {
                args["palette"] = .string(homeDefaults.palette.rawValue)
            }
            if keys.contains(.clockFace) {
                args["clock_face"] = .string(homeDefaults.clockFace.rawValue)
            }
            if keys.contains(.screensaver) {
                args["screensaver_enabled"] = .bool(homeDefaults.screensaverEnabled)
                args["screensaver_style"] = .string(homeDefaults.screensaverStyle)
                args["screensaver_idle_seconds"] = .int(homeDefaults.screensaverIdleSeconds)
                args["screensaver_slide_seconds"] = .int(homeDefaults.screensaverSlideSeconds)
                args["screensaver_show_clock"] = .bool(homeDefaults.screensaverShowClock)
                args["screensaver_show_caption"] = .bool(homeDefaults.screensaverShowCaption)
                args["screensaver_on_this_day"] = .bool(homeDefaults.screensaverOnThisDay)
            }
        }
        await patchSettings(unit: unit, args: args)

        if !enabled, keys.contains(.voiceProvider) {
            _ = await syncDisplayAIToHome(unit: unit)
        }
    }

    /// Pins a custom `voice_provider` on a single display without propagating it to other displays in the Home.
    func setRoomVoiceOverride(unit: SavedUnit, voiceProvider: String) async {
        let isAlreadyOverriding = statesByUnitId[unit.id]?.settings.settings.isOverridingHome(.voiceProvider) ?? false
        if !isAlreadyOverriding {
            await setRoomOverrides(unit: unit, keys: [.voiceProvider], enabled: true)
        }
        _ = await updateAIVoiceConfig(unit: unit, voiceProvider: voiceProvider, roomOverride: true)
    }

    @discardableResult
    func deleteHome(id homeId: String) async -> Bool {
        guard let fallbackId = unitStore.homes.first(where: { $0.id != homeId })?.id else {
            return false
        }
        let removedName = unitStore.home(id: homeId)?.name ?? "Home"
        guard unitStore.deleteHome(id: homeId) else { return false }
        _ = await autoLinkSameHomePeers(in: fallbackId, surfaceNotice: false)
        statusNotice = "Deleted \(removedName)."
        return true
    }

    // MARK: - 1-Tap Same-Wi-Fi Flock Linking

    func linkLocalFlockUnits(source: SavedUnit, target: SavedUnit) async -> Bool {
        guard let srcCtx = connectionContext(for: source),
              let dstCtx = connectionContext(for: target) else {
            errorMessage = "Both displays must be paired and reachable on Wi-Fi to link."
            return false
        }
        do {
            let invite = try await apiClient.createLinkInvite(
                baseURL: srcCtx.baseURL,
                bearerToken: srcCtx.token,
                scope: "same_home"
            )
            try await apiClient.joinLinkPeer(
                baseURL: dstCtx.baseURL,
                bearerToken: dstCtx.token,
                peerURL: srcCtx.baseURL.absoluteString,
                inviteCode: invite.code,
                peerName: source.friendlyName,
                scope: "same_home"
            )
            statusNotice = "Linked \(source.friendlyName) and \(target.friendlyName)."
            await refreshUnit(source, includeSecondary: false)
            await refreshUnit(target, includeSecondary: false)
            return true
        } catch {
            handleError(error, for: source.id)
            return false
        }
    }

    func syncFlockPeers(unit: SavedUnit) async {
        guard let ctx = connectionContext(for: unit) else { return }
        do {
            let response = try await apiClient.syncLinkedPeers(baseURL: ctx.baseURL, bearerToken: ctx.token, peerId: nil)
            let failed = response.failedReports
            if failed.isEmpty {
                statusNotice = "Synced \(response.reports.count) linked display(s)."
            } else {
                let names = failed.map { report in
                    if let err = report.error, !err.isEmpty {
                        return "\(report.peerName) (\(err))"
                    }
                    return report.peerName
                }.joined(separator: ", ")
                errorMessage = "Peer sync failed for: \(names)"
            }
            await refreshUnit(unit, includeSecondary: true)
        } catch {
            handleError(error, for: unit.id)
        }
    }

    func updatePeerCapabilities(unit: SavedUnit, peerId: String, capabilities: PeerCapabilities) async {
        guard let ctx = connectionContext(for: unit) else { return }
        do {
            try await apiClient.updateLinkPeer(baseURL: ctx.baseURL, bearerToken: ctx.token, peerId: peerId, capabilities: capabilities)
            await refreshUnit(unit, includeSecondary: false)
        } catch {
            handleError(error, for: unit.id)
        }
    }

    func unlinkPeer(unit: SavedUnit, peerId: String) async {
        guard let ctx = connectionContext(for: unit) else { return }
        do {
            try await apiClient.unlinkPeer(baseURL: ctx.baseURL, bearerToken: ctx.token, peerId: peerId)
            await refreshUnit(unit, includeSecondary: false)
        } catch {
            handleError(error, for: unit.id)
        }
    }

    // MARK: - YouTube Kids Mode Policy, Lounge TV Link & Pinned Music

    func refreshYouTubeLounge(unit: SavedUnit, surfaceError: Bool = false) async {
        guard let ctx = connectionContext(for: unit) else { return }
        do {
            let lounge = try await apiClient.fetchYouTubeLounge(
                baseURL: ctx.baseURL,
                bearerToken: ctx.token
            )
            guard !Task.isCancelled else { return }
            youtubeLoungeByUnitId[unit.id] = lounge
        } catch {
            if surfaceError {
                handleError(error, for: unit.id)
            }
        }
    }

    func refreshYouTubeAndPinnedMusic(unit: SavedUnit) async {
        guard let ctx = connectionContext(for: unit) else { return }
        let isOwner = statesByUnitId[unit.id]?.isOwner ?? false
        async let policyTask: YouTubePolicySnapshot? = isOwner
            ? (try? apiClient.fetchYouTubePolicy(baseURL: ctx.baseURL, bearerToken: ctx.token))
            : nil
        async let loungeTask: YouTubeLoungeStatus? = try? apiClient.fetchYouTubeLounge(
            baseURL: ctx.baseURL,
            bearerToken: ctx.token
        )
        async let pinnedTask: PinnedMusicList? = try? apiClient.fetchPinnedMusic(baseURL: ctx.baseURL, bearerToken: ctx.token)

        let (policy, lounge, pinned) = await (policyTask, loungeTask, pinnedTask)
        guard !Task.isCancelled else { return }
        if let policy {
            youtubePolicyByUnitId[unit.id] = policy
        }
        if let lounge {
            youtubeLoungeByUnitId[unit.id] = lounge
        }
        if let pinned {
            pinnedMusicByUnitId[unit.id] = pinned
        }
    }

    @discardableResult
    func updateYouTubePolicy(
        unit: SavedUnit,
        _ update: YouTubePolicyUpdate,
        notice: String? = nil
    ) async -> Bool {
        guard let ctx = connectionContext(for: unit) else { return false }
        do {
            let updated = try await apiClient.updateYouTubePolicy(
                baseURL: ctx.baseURL,
                bearerToken: ctx.token,
                update
            )
            youtubePolicyByUnitId[unit.id] = updated
            if let notice {
                statusNotice = notice
            }
            return true
        } catch {
            handleError(error, for: unit.id)
            return false
        }
    }

    @discardableResult
    func deletePinnedMusic(unit: SavedUnit, item: PinnedMusicItem) async -> Bool {
        guard let ctx = connectionContext(for: unit) else { return false }
        do {
            let removed = try await apiClient.deletePinnedMusic(
                baseURL: ctx.baseURL,
                bearerToken: ctx.token,
                id: item.id
            )
            if let refreshed = try? await apiClient.fetchPinnedMusic(baseURL: ctx.baseURL, bearerToken: ctx.token) {
                pinnedMusicByUnitId[unit.id] = refreshed
            } else if removed, let existing = pinnedMusicByUnitId[unit.id] {
                let remaining = existing.items.filter { $0.id != item.id }
                let total = remaining.reduce(UInt64(0)) { $0 + $1.sizeBytes }
                pinnedMusicByUnitId[unit.id] = PinnedMusicList(
                    totalBytes: total,
                    maxBytes: existing.maxBytes,
                    items: remaining
                )
            }
            if removed {
                statusNotice = "Unpinned \"\(item.title)\"."
            }
            return removed
        } catch {
            handleError(error, for: unit.id)
            return false
        }
    }

    // MARK: - Device Logs & Traces (Owner Diagnostics)

    func fetchDeviceLogs(
        unit: SavedUnit,
        severity: DeviceLogSeverityFilter = .all,
        type: DeviceLogTypeFilter = .all,
        timeframe: DeviceLogTimeframe = .hour24,
        search: String = "",
        limit: Int = 200
    ) async -> Result<DeviceLogsResponse, QuackAPIError> {
        if isDemoMode {
            let demo = DemoFlockData.makeDeviceLogs(
                for: unit.id,
                severity: severity,
                type: type,
                timeframe: timeframe,
                search: search.isEmpty ? nil : search,
                limit: limit
            )
            return .success(demo)
        }
        guard let ctx = connectionContext(for: unit) else {
            return .failure(.invalidEndpoint)
        }
        do {
            let response = try await apiClient.fetchDeviceLogs(
                baseURL: ctx.baseURL,
                bearerToken: ctx.token,
                severity: severity,
                type: type,
                timeframe: timeframe,
                search: search.isEmpty ? nil : search,
                limit: limit
            )
            return .success(response)
        } catch let apiError as QuackAPIError {
            if apiError == .unauthorized {
                authExpiredUnitIds.insert(unit.id)
            }
            return .failure(apiError)
        } catch {
            return .failure(.transport(error.localizedDescription))
        }
    }
}

// MARK: - Explicit Apple album repair

/// Foreground repairs cancel on backgrounding. Keep the screen awake across
/// overlapping repairs and between albums in one developer-approved batch.
@MainActor
enum PhotoRepairActivity {
    private static var activeCount = 0
    private static var previousIdleTimerDisabled = false

    static func keepingAwake<T>(_ operation: @MainActor () async -> T) async -> T {
        if activeCount == 0 {
            previousIdleTimerDisabled = UIApplication.shared.isIdleTimerDisabled
            UIApplication.shared.isIdleTimerDisabled = true
        }
        activeCount += 1
        defer {
            activeCount -= 1
            if activeCount == 0 {
                UIApplication.shared.isIdleTimerDisabled = previousIdleTimerDisabled
            }
        }
        return await operation()
    }
}

@MainActor
struct AlbumRepairReads {
    var state: (URL, String) async throws -> CompanionStateResponse
    var manifest: (URL, String, String) async throws -> SyncedAssetsManifest
    var collection: (AlbumSummary) async throws -> (LinkedAlbum, Set<String>)

    static func live(_ client: any QuackAPIClientProtocol) -> Self {
        Self(
            state: { try await client.fetchState(baseURL: $0, bearerToken: $1) },
            manifest: { try await client.fetchSyncedManifest(baseURL: $0, bearerToken: $1, albumSlug: $2) },
            collection: { try await PhotoKitSyncBridge.shared.recoveryCollection(for: $0) }
        )
    }
}

enum AlbumRepairFailure: String, Error {
    case permission, pairing, source, collection, evidence, receipt
}

extension FlockCoordinator {
    @discardableResult
    func repairAlbum(
        unitId: String, albumId: String, approvedManifest: SyncedAssetsManifest? = nil,
        reads: AlbumRepairReads? = nil
    ) async -> Result<SyncSummary, Error> {
        guard !isDemoMode, photoRepairs[unitId] == nil, !Task.isCancelled else {
            return .failure(CancellationError())
        }
        clearMessages()
        let task = Task {
            try await runAlbumRepair(unitId: unitId, albumId: albumId, approvedManifest: approvedManifest,
                                     reads: reads ?? .live(apiClient))
        }
        photoRepairs[unitId] = task
        defer {
            photoRepairs[unitId] = nil
            activeSyncByUnitId[unitId] = nil
        }
        let result = await PhotoRepairActivity.keepingAwake {
            await withTaskCancellationHandler {
                await task.result
            } onCancel: { task.cancel() }
        }
        switch result {
        case .success(let summary):
            statusNotice = "Album link restored. \(summary.totalInAlbum) iPhone photos verified."
        case .failure(let error):
            if error is CancellationError { break }
            handleError(error, for: unitId, surfaceError: false)
            if error as? AlbumRepairFailure == .permission {
                errorMessage = "Allow full Photos access in Settings to verify this album."
            } else {
                errorMessage = "Couldn’t verify the album on this iPhone and display. No link was saved."
            }
        }
        return result
    }

    private func runAlbumRepair(
        unitId: String, albumId: String, approvedManifest: SyncedAssetsManifest?, reads: AlbumRepairReads
    ) async throws -> SyncSummary {
        try Task.checkCancellation()
        guard photoAuthorizationProvider() == .authorized else { throw AlbumRepairFailure.permission }
        guard !authExpiredUnitIds.contains(unitId),
              let unit = unitStore.savedUnits.first(where: { $0.id == unitId }),
              let ctx = connectionContext(for: unit) else { throw AlbumRepairFailure.pairing }
        let state = try await reads.state(ctx.baseURL, ctx.token)
        guard let source = AlbumRecovery.source(in: state, unitId: unitId, albumId: albumId),
              let slug = source.companionSlug else { throw AlbumRepairFailure.source }
        try Task.checkCancellation()
        let (candidate, localIds) = try await reads.collection(source)
        let original = try await reads.manifest(ctx.baseURL, ctx.token, slug)
        guard approvedManifest == nil || approvedManifest == original,
              AlbumRecovery.verifies(candidate, manifest: original, localIds: localIds) else {
            throw AlbumRepairFailure.evidence
        }

        func checkCurrent() throws {
            try Task.checkCancellation()
            guard photoAuthorizationProvider() == .authorized,
                  !authExpiredUnitIds.contains(unitId), unitStore.token(for: unitId) == ctx.token,
                  let current = unitStore.savedUnits.first(where: { $0.id == unitId }),
                  current.homeId == unit.homeId,
                  !current.linkedAlbums.contains(where: { $0.id == candidate.id || $0.slug == slug })
            else { throw CancellationError() }
        }
        try checkCurrent()
        let key = LinkedAlbumSyncKey(unitId: unitId, albumId: candidate.id)
        guard linkedAlbumAutoSync?.beginManualSync(for: key) == true else { throw CancellationError() }
        var succeeded = false
        defer { linkedAlbumAutoSync?.endManualSync(for: key, succeeded: succeeded) }
        let sync: PhotoAlbumExecutor = repairSyncExecutor ?? { album, unitId, url, token, progress in
            try await PhotoKitSyncBridge.shared.syncAlbum(
                album, unitId: unitId, baseURL: url, bearerToken: token, repairManifest: original,
                progressHandler: progress
            )
        }
        let summary = try await sync(candidate, unitId, ctx.baseURL, ctx.token) { [weak self] progress in
            Task { @MainActor in
                guard let self, self.photoRepairs[unitId]?.isCancelled == false else { return }
                self.activeSyncByUnitId[unitId] = progress
            }
        }
        try checkCurrent()
        let receipt = try await reads.manifest(ctx.baseURL, ctx.token, slug)
        let fresh = try await reads.state(ctx.baseURL, ctx.token)
        let confirmed = Set(receipt.assets.map(\.assetId))
        guard summary.failed == 0, summary.deleted == 0, summary.albumSlug == slug,
              receipt.albumId == albumId, receipt.slug == slug,
              !confirmed.contains(""), confirmed.count == receipt.assets.count,
              localIds.isSubset(of: confirmed), AlbumRecovery.retains(original, in: receipt),
              fresh.currentDevice.id == state.currentDevice.id,
              let consumer = AlbumRecovery.source(in: fresh, unitId: unitId, albumId: albumId),
              AlbumRecovery.consumerMatches(consumer, receipt: receipt), summary.totalInAlbum == confirmed.count
        else { throw AlbumRepairFailure.receipt }
        try checkCurrent()
        var linked = candidate
        linked.syncedCount = confirmed.count
        linked.lastSyncedAt = Date()
        unitStore.linkAlbum(linked, to: unitId)
        statesByUnitId[unitId] = fresh
        linkedAlbumAutoSync?.handleLinksChanged()
        succeeded = true
        return summary
    }
}
