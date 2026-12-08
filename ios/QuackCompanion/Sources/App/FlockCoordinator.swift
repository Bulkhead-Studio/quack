// SPDX-License-Identifier: GPL-3.0-or-later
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
    let isDemoMode: Bool

    private(set) var statesByUnitId: [String: CompanionStateResponse] = [:]
    private(set) var eventsByUnitId: [String: EventBusSnapshot] = [:]
    private(set) var backupByUnitId: [String: BackupStatusSnapshot] = [:]
    private(set) var youtubePolicyByUnitId: [String: YouTubePolicySnapshot] = [:]
    private(set) var pinnedMusicByUnitId: [String: PinnedMusicList] = [:]
    private(set) var thumbDataByUnitId: [String: Data] = [:]
    private(set) var loadingUnitIds: Set<String> = []
    private(set) var authExpiredUnitIds: Set<String> = []
    private(set) var activeSyncProgress: SyncProgress?
    private(set) var activeMusicChallenge: MusicLinkChallenge?
    private var haStatusesByUnitId: [String: HomeAssistantStatusSnapshot] = [:]
    var statusNotice: String?
    var errorMessage: String?

    private let oauthBridge = OAuthSessionBridge()
    private var refreshGenerations: [String: UInt64] = [:]
    private var haRefreshGenerations: [String: UInt64] = [:]

    init(
        unitStore: UnitStore = UnitStore(),
        apiClient: any QuackAPIClientProtocol = QuackAPIClient.shared,
        isDemoMode: Bool = false
    ) {
        self.unitStore = unitStore
        self.apiClient = apiClient
        self.discovery = BonjourFlockDiscovery(apiClient: apiClient)
        self.haDiscovery = HomeAssistantDiscovery()
        self.isDemoMode = isDemoMode
    }

    static func makeDemo(palette: QuackPaletteID? = nil) -> FlockCoordinator {
        let tokenStore = InMemoryTokenStore(initial: [
            DemoFlockData.kitchenUnitId: "tok-demo-k",
            DemoFlockData.livingRoomUnitId: "tok-demo-l"
        ])
        let defaults = UserDefaults(suiteName: "org.projectquack.demo.\(UUID().uuidString)") ?? .standard
        let store = UnitStore(
            defaults: defaults,
            tokenStore: tokenStore,
            preloadUnits: DemoFlockData.savedUnits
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
        coordinator.eventsByUnitId[DemoFlockData.kitchenUnitId] = DemoFlockData.makeEvents()
        coordinator.eventsByUnitId[DemoFlockData.livingRoomUnitId] = DemoFlockData.makeEvents()
        coordinator.backupByUnitId[DemoFlockData.kitchenUnitId] = DemoFlockData.backupStatus
        coordinator.youtubePolicyByUnitId[DemoFlockData.kitchenUnitId] = DemoFlockData.makeYouTubePolicy(for: DemoFlockData.kitchenUnitId)
        coordinator.youtubePolicyByUnitId[DemoFlockData.livingRoomUnitId] = DemoFlockData.makeYouTubePolicy(for: DemoFlockData.livingRoomUnitId)
        coordinator.pinnedMusicByUnitId[DemoFlockData.kitchenUnitId] = DemoFlockData.pinnedMusic
        coordinator.pinnedMusicByUnitId[DemoFlockData.livingRoomUnitId] = DemoFlockData.pinnedMusic
        return coordinator
    }

    // MARK: - Helpers

    func connectionContext(for unit: SavedUnit) -> (baseURL: URL, token: String)? {
        guard let baseURL = unitStore.resolveConnectionURL(for: unit, discovered: discovery.discoveredUnits),
              let token = unitStore.token(for: unit.id) else {
            return nil
        }
        return (baseURL, token)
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

    func refreshUnit(_ unit: SavedUnit, includeSecondary: Bool = true) async {
        guard let ctx = connectionContext(for: unit) else { return }
        let nextGen = (refreshGenerations[unit.id] ?? 0) &+ 1
        refreshGenerations[unit.id] = nextGen
        loadingUnitIds.insert(unit.id)
        defer {
            if refreshGenerations[unit.id] == nextGen {
                loadingUnitIds.remove(unit.id)
            }
        }

        do {
            let state = try await apiClient.fetchState(baseURL: ctx.baseURL, bearerToken: ctx.token)
            guard !Task.isCancelled, refreshGenerations[unit.id] == nextGen else { return }
            statesByUnitId[unit.id] = state
            if !state.isOwner {
                haStatusesByUnitId.removeValue(forKey: unit.id)
                youtubePolicyByUnitId.removeValue(forKey: unit.id)
                haRefreshGenerations[unit.id, default: 0] &+= 1
            }
            authExpiredUnitIds.remove(unit.id)

            let info = try? await apiClient.fetchInfo(baseURL: ctx.baseURL, bearerToken: ctx.token)
            guard !Task.isCancelled, refreshGenerations[unit.id] == nextGen else { return }
            unitStore.updateUnitMetadata(
                unitId: unit.id,
                friendlyName: state.unit.name,
                version: info?.version,
                palette: state.settings.settings.resolvedPalette
            )

            if includeSecondary {
                async let eventsTask: EventBusSnapshot? = try? apiClient.fetchRecentEvents(baseURL: ctx.baseURL, bearerToken: ctx.token)
                async let backupTask: BackupStatusSnapshot? = state.isOwner
                    ? (try? apiClient.fetchBackupStatus(baseURL: ctx.baseURL, bearerToken: ctx.token))
                    : nil
                async let ytPolicyTask: YouTubePolicySnapshot? = state.isOwner
                    ? (try? apiClient.fetchYouTubePolicy(baseURL: ctx.baseURL, bearerToken: ctx.token))
                    : nil
                async let pinnedTask: PinnedMusicList? = try? apiClient.fetchPinnedMusic(baseURL: ctx.baseURL, bearerToken: ctx.token)

                let ev = await eventsTask
                let bk = await backupTask
                let yt = await ytPolicyTask
                let pinned = await pinnedTask
                guard !Task.isCancelled, refreshGenerations[unit.id] == nextGen else { return }
                if let ev {
                    eventsByUnitId[unit.id] = ev
                }
                if let bk {
                    backupByUnitId[unit.id] = bk
                }
                if let yt {
                    youtubePolicyByUnitId[unit.id] = yt
                }
                if let pinned {
                    pinnedMusicByUnitId[unit.id] = pinned
                }
                await loadPreviewThumbnailIfAvailable(unit: unit, state: state, ctx: ctx, generation: nextGen)
            }
        } catch {
            guard !Task.isCancelled, refreshGenerations[unit.id] == nextGen else { return }
            handleError(error, for: unit.id, surfaceError: includeSecondary)
        }
    }

    private func loadPreviewThumbnailIfAvailable(
        unit: SavedUnit,
        state: CompanionStateResponse,
        ctx: (baseURL: URL, token: String),
        generation: UInt64
    ) async {
        guard !isDemoMode else { return }
        guard let firstCompanion = state.screensaver.albums.first(where: \.isCompanionUploaded),
              let slug = firstCompanion.companionSlug else {
            return
        }
        if let manifest = try? await apiClient.fetchSyncedManifest(baseURL: ctx.baseURL, bearerToken: ctx.token, albumSlug: slug),
           let latest = manifest.assets.last,
           let jpeg = try? await apiClient.fetchPhotoThumb(baseURL: ctx.baseURL, bearerToken: ctx.token, albumSlug: slug, filename: latest.filename),
           !jpeg.isEmpty,
           !Task.isCancelled,
           refreshGenerations[unit.id] == generation {
            thumbDataByUnitId[unit.id] = jpeg
        }
    }

    // MARK: - Display & Settings Mutations

    func patchSettings(unit: SavedUnit, args: [String: JSONValue]) async {
        guard let ctx = connectionContext(for: unit) else { return }
        do {
            _ = try await apiClient.invokeTool(baseURL: ctx.baseURL, bearerToken: ctx.token, tool: "settings.patch", args: args)
            await refreshUnit(unit, includeSecondary: false)
        } catch {
            handleError(error, for: unit.id)
        }
    }

    func setFocus(unit: SavedUnit, mode: QuackFocusMode) async {
        guard let ctx = connectionContext(for: unit) else { return }
        do {
            _ = try await apiClient.invokeTool(baseURL: ctx.baseURL, bearerToken: ctx.token, tool: "focus.set", args: ["mode": .string(mode.rawValue)])
            await refreshUnit(unit, includeSecondary: false)
        } catch {
            handleError(error, for: unit.id)
        }
    }

    func undoSettings(unit: SavedUnit) async {
        guard let ctx = connectionContext(for: unit) else { return }
        do {
            _ = try await apiClient.invokeTool(baseURL: ctx.baseURL, bearerToken: ctx.token, tool: "settings.undo", args: [:])
            statusNotice = "Reverted the previous setting change."
            await refreshUnit(unit, includeSecondary: true)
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
        do {
            _ = try await apiClient.invokeTool(baseURL: ctx.baseURL, bearerToken: ctx.token, tool: tool, args: args)
            await refreshUnit(unit, includeSecondary: false)
            return true
        } catch {
            handleError(error, for: unit.id)
            return false
        }
    }

    func toggleAlbumActive(unit: SavedUnit, albumId: String) async {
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

        do {
            _ = try await apiClient.invokeTool(
                baseURL: ctx.baseURL,
                bearerToken: ctx.token,
                tool: "screensaver.set_albums",
                args: ["album_ids": .array(selected.map { .string($0) })]
            )
            await refreshUnit(unit, includeSecondary: false)
        } catch {
            handleError(error, for: unit.id)
        }
    }

    func addSharedAlbum(unit: SavedUnit, label: String, urlOrToken: String) async -> Bool {
        guard let ctx = connectionContext(for: unit) else { return false }
        let cleanURL = urlOrToken.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !cleanURL.isEmpty else { return false }
        let cleanLabel = label.trimmingCharacters(in: .whitespacesAndNewlines)
        let effectiveLabel = cleanLabel.isEmpty ? "Shared Album" : cleanLabel

        do {
            _ = try await apiClient.invokeTool(
                baseURL: ctx.baseURL,
                bearerToken: ctx.token,
                tool: "screensaver.add_album",
                args: [
                    "label": .string(effectiveLabel),
                    "url_or_token": .string(cleanURL),
                    "kind": .string("auto")
                ]
            )
            _ = try? await apiClient.invokeTool(baseURL: ctx.baseURL, bearerToken: ctx.token, tool: "screensaver.sync_now", args: [:])
            statusNotice = "Added \"\(effectiveLabel)\" and started syncing."
            await refreshUnit(unit, includeSecondary: false)
            return true
        } catch {
            handleError(error, for: unit.id)
            return false
        }
    }

    func removeAlbum(unit: SavedUnit, albumId: String) async {
        guard let ctx = connectionContext(for: unit) else { return }
        do {
            _ = try await apiClient.invokeTool(
                baseURL: ctx.baseURL,
                bearerToken: ctx.token,
                tool: "screensaver.remove_album",
                args: ["album_id": .string(albumId)]
            )
            unitStore.removeAlbum(albumId: albumId, from: unit.id)
            await refreshUnit(unit, includeSecondary: false)
        } catch {
            handleError(error, for: unit.id)
        }
    }

    func toggleFlockSharedAlbum(unit: SavedUnit, slug: String) async {
        guard let ctx = connectionContext(for: unit),
              let state = statesByUnitId[unit.id] else { return }
        var shared = state.family.sharedPhotoAlbums
        if let idx = shared.firstIndex(of: slug) {
            shared.remove(at: idx)
        } else {
            shared.append(slug)
        }
        do {
            _ = try await apiClient.setSharedPhotoAlbums(baseURL: ctx.baseURL, bearerToken: ctx.token, albumSlugs: shared)
            statusNotice = "Updated Flock shared albums."
            await refreshUnit(unit, includeSecondary: false)
        } catch {
            handleError(error, for: unit.id)
        }
    }

    func linkAndSyncAppleAlbum(unit: SavedUnit, albumInfo: PhotoAlbumInfo) async {
        guard let ctx = connectionContext(for: unit) else { return }
        let linked = LinkedAlbum(
            id: albumInfo.id,
            slug: LinkedAlbum.makeSlug(label: albumInfo.title, identifier: albumInfo.id),
            label: albumInfo.title,
            lastSyncedAt: nil,
            syncedCount: 0
        )
        unitStore.linkAlbum(linked, to: unit.id)
        _ = PhotoKitSyncBridge.scheduleBackgroundSync()

        do {
            let summary = try await PhotoKitSyncBridge.shared.syncAlbum(
                linked,
                baseURL: ctx.baseURL,
                bearerToken: ctx.token,
                progressHandler: { [weak self] progress in
                    Task { @MainActor [weak self] in
                        self?.activeSyncProgress = progress
                    }
                }
            )
            activeSyncProgress = nil
            if summary.failed == 0 {
                unitStore.updateAlbumSyncStats(unitId: unit.id, albumId: linked.id, syncedCount: summary.totalInAlbum)
                statusNotice = "Synced \(summary.albumLabel) (\(summary.uploaded) new, \(summary.deleted) removed)."
            } else {
                errorMessage = "Partially synced \(summary.albumLabel): \(summary.uploaded) uploaded, \(summary.failed) failed."
            }
            await refreshUnit(unit, includeSecondary: true)
        } catch {
            activeSyncProgress = nil
            handleError(error, for: unit.id)
        }
    }

    func syncAllLinkedAppleAlbums(unit: SavedUnit) async {
        guard let ctx = connectionContext(for: unit) else { return }
        let saved = unitStore.savedUnits.first(where: { $0.id == unit.id }) ?? unit
        guard !saved.linkedAlbums.isEmpty else {
            if await runScreensaverCommand(unit: unit, tool: "screensaver.sync_now") {
                let failedAlbums = (statesByUnitId[unit.id]?.screensaver.albums ?? [])
                    .filter { $0.enabled && ($0.lastError?.isEmpty == false) }
                if let firstErr = failedAlbums.first {
                    errorMessage = "Album refresh reported an error on \(firstErr.label): \(firstErr.lastError ?? "sync failed")"
                } else {
                    statusNotice = "Refreshed albums on \(unit.friendlyName)."
                }
            }
            return
        }
        do {
            var totalUploaded = 0
            var totalFailed = 0
            for album in saved.linkedAlbums {
                let summary = try await PhotoKitSyncBridge.shared.syncAlbum(
                    album,
                    baseURL: ctx.baseURL,
                    bearerToken: ctx.token,
                    progressHandler: { [weak self] progress in
                        Task { @MainActor [weak self] in
                            self?.activeSyncProgress = progress
                        }
                    }
                )
                if summary.failed == 0 {
                    unitStore.updateAlbumSyncStats(unitId: unit.id, albumId: album.id, syncedCount: summary.totalInAlbum)
                }
                totalUploaded += summary.uploaded
                totalFailed += summary.failed
            }
            activeSyncProgress = nil
            if totalFailed > 0 {
                errorMessage = "Photo sync finished with \(totalFailed) failure(s) (\(totalUploaded) uploaded)."
            } else {
                statusNotice = "All linked iPhone albums up to date (\(totalUploaded) uploaded)."
            }
            await refreshUnit(unit, includeSecondary: true)
        } catch {
            activeSyncProgress = nil
            handleError(error, for: unit.id)
        }
    }

    func uploadPickedPhotos(unit: SavedUnit, results: PickerResultsBox, albumLabel: String) async {
        guard !results.items.isEmpty, let ctx = connectionContext(for: unit) else { return }
        do {
            let summary = try await PhotoKitSyncBridge.shared.uploadPickedPhotos(
                results,
                albumLabel: albumLabel,
                baseURL: ctx.baseURL,
                bearerToken: ctx.token,
                progressHandler: { [weak self] progress in
                    Task { @MainActor [weak self] in
                        self?.activeSyncProgress = progress
                    }
                }
            )
            activeSyncProgress = nil
            if summary.failed > 0 {
                errorMessage = "Uploaded \(summary.uploaded) of \(summary.total) photos (\(summary.failed) failed)."
            } else {
                statusNotice = "Uploaded \(summary.uploaded) of \(summary.total) photos to \(summary.albumLabel)."
            }
            await refreshUnit(unit, includeSecondary: true)
        } catch {
            activeSyncProgress = nil
            handleError(error, for: unit.id)
        }
    }

    // MARK: - Accounts, Music, Calendar, Voice Memory, Backup

    func saveAIProviderKey(unit: SavedUnit, providerId: String, apiKey: String) async -> Bool {
        guard let ctx = connectionContext(for: unit) else { return false }
        do {
            _ = try await apiClient.saveAIProviderKey(baseURL: ctx.baseURL, bearerToken: ctx.token, provider: providerId, apiKey: apiKey)
            statusNotice = "Saved \(providerId.capitalized) key directly on \(unit.friendlyName)."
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
            _ = try await apiClient.disconnectAIProvider(baseURL: ctx.baseURL, bearerToken: ctx.token, provider: providerId)
            statusNotice = "Disconnected \(providerId.capitalized)."
            await refreshUnit(unit, includeSecondary: false)
        } catch {
            handleError(error, for: unit.id)
        }
    }

    func runNativeOAuth(unit: SavedUnit, providerId: String) async {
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
        do {
            _ = try await apiClient.invokeTool(
                baseURL: ctx.baseURL,
                bearerToken: ctx.token,
                tool: "music.set_default",
                args: ["provider": .string(providerId)]
            )
            await refreshUnit(unit, includeSecondary: false)
        } catch {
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
        do {
            _ = try await apiClient.updateVoiceMemory(
                baseURL: ctx.baseURL,
                bearerToken: ctx.token,
                action: action,
                requestId: requestId
            )
            await refreshUnit(unit, includeSecondary: false)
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
            try await apiClient.revokeDevice(baseURL: ctx.baseURL, bearerToken: ctx.token, deviceId: deviceId)
            await refreshUnit(unit, includeSecondary: false)
        } catch {
            handleError(error, for: unit.id)
        }
    }

    func revealRecoveryKey(unit: SavedUnit) async -> RecoveryKeyRevealResponse? {
        guard let ctx = connectionContext(for: unit) else { return nil }
        do {
            let res = try await apiClient.revealRecoveryKey(baseURL: ctx.baseURL, bearerToken: ctx.token)
            await refreshUnit(unit, includeSecondary: true)
            return res
        } catch QuackAPIError.recoveryKeyAlreadyRevealed(let locked, let message) {
            statusNotice = message.isEmpty
                ? (locked ? "Recovery key is locked after Unpair All. Rotate with your saved key." : "Recovery key was already shown once. Provide it to rotate.")
                : message
            return RecoveryKeyRevealResponse(revealed: false, locked: locked, message: message)
        } catch {
            handleError(error, for: unit.id)
            return nil
        }
    }

    func rotateRecoveryKey(unit: SavedUnit, currentRecoveryKey: String) async -> RecoveryKeyRevealResponse? {
        guard let ctx = connectionContext(for: unit) else { return nil }
        do {
            let res = try await apiClient.rotateRecoveryKey(
                baseURL: ctx.baseURL,
                bearerToken: ctx.token,
                currentRecoveryKey: currentRecoveryKey
            )
            statusNotice = "Rotated recovery key. Store the new key safely offline."
            await refreshUnit(unit, includeSecondary: true)
            return res
        } catch {
            handleError(error, for: unit.id)
            return nil
        }
    }

    func generatePullToken(unit: SavedUnit) async -> PullTokenResponse? {
        guard let ctx = connectionContext(for: unit) else { return nil }
        do {
            let res = try await apiClient.generateBackupPullToken(baseURL: ctx.baseURL, bearerToken: ctx.token)
            await refreshUnit(unit, includeSecondary: true)
            return res
        } catch {
            handleError(error, for: unit.id)
            return nil
        }
    }

    func downloadLatestBackup(unit: SavedUnit, includePacks: Bool = false) async -> Data? {
        guard let ctx = connectionContext(for: unit) else { return nil }
        do {
            return try await apiClient.downloadLatestBackup(
                baseURL: ctx.baseURL,
                bearerToken: ctx.token,
                includePacks: includePacks
            )
        } catch {
            handleError(error, for: unit.id)
            return nil
        }
    }

    func restoreBackup(unit: SavedUnit, archiveData: Data, recoveryKey: String) async -> Bool {
        guard let ctx = connectionContext(for: unit) else { return false }
        do {
            let res = try await apiClient.restoreBackup(
                baseURL: ctx.baseURL,
                bearerToken: ctx.token,
                archiveData: archiveData,
                recoveryKey: recoveryKey
            )
            if res.ok {
                statusNotice = "Restored encrypted backup onto \(unit.friendlyName)."
                await refreshUnit(unit, includeSecondary: true)
                return true
            } else {
                errorMessage = res.error ?? "Backup restore failed."
                return false
            }
        } catch {
            handleError(error, for: unit.id)
            return false
        }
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

    // MARK: - YouTube Kids Mode Policy & Pinned Music

    func refreshYouTubeAndPinnedMusic(unit: SavedUnit) async {
        guard let ctx = connectionContext(for: unit) else { return }
        let isOwner = statesByUnitId[unit.id]?.isOwner ?? false
        async let policyTask: YouTubePolicySnapshot? = isOwner
            ? (try? apiClient.fetchYouTubePolicy(baseURL: ctx.baseURL, bearerToken: ctx.token))
            : nil
        async let pinnedTask: PinnedMusicList? = try? apiClient.fetchPinnedMusic(baseURL: ctx.baseURL, bearerToken: ctx.token)

        let policy = await policyTask
        let pinned = await pinnedTask
        guard !Task.isCancelled else { return }
        if let policy {
            youtubePolicyByUnitId[unit.id] = policy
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
}
