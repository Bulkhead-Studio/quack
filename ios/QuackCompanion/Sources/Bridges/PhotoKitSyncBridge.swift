// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import BackgroundTasks
import CoreLocation
import Foundation
import ImageIO
import os
import Photos
import PhotosUI
import QuackKit
import UIKit
import UniformTypeIdentifiers

public enum PhotoSyncError: Error, LocalizedError, Sendable {
    case photoLibraryDenied
    case albumUnavailable(String)
    case unauthorized
    case missingConnectionInfo
    case invalidEndpoint
    case invalidResponse
    case serverError(statusCode: Int, message: String)

    public var errorDescription: String? {
        switch self {
        case .photoLibraryDenied:
            return "Photo library permission is required to link an Apple Photos album."
        case .albumUnavailable(let label):
            return "Album \"\(label)\" is not accessible on this iPhone right now. Skipped sync to protect display photos."
        case .unauthorized:
            return "This phone is no longer paired with the display. Pair again to sync photos."
        case .missingConnectionInfo:
            return "Pair this display before syncing photos."
        case .invalidEndpoint:
            return "Unable to reach the Quack display URL."
        case .invalidResponse:
            return "Unexpected response from Quack display."
        case .serverError(let code, let message):
            return message.isEmpty ? "Upload failed (HTTP \(code))." : "Upload failed (HTTP \(code)): \(message)"
        }
    }
}

public struct PickerResultsBox: @unchecked Sendable {
    public let items: [PHPickerResult]
    public init(_ items: [PHPickerResult]) {
        self.items = items
    }
}

public struct PickPhotosResult: Codable, Hashable, Sendable {
    public let uploaded: Int
    public let failed: Int
    public let total: Int
    public let album: String
    public let albumLabel: String
}

private struct PhotoAssetMetadata: Sendable {
    let localIdentifier: String
    let creationDate: Date?
    let latitude: Double?
    let longitude: Double?
}

private struct CachedCoarsePlace: Sendable {
    let city: String?
    let country: String?
}

private enum CollectionScanResult: Sendable {
    case accessible(assets: [PhotoAssetMetadata], allowDeletions: Bool)
    case unavailable(reason: String)
}

private struct UncheckedSendableBGTask: @unchecked Sendable {
    let task: BGTask
}

private final class PhotoRequestCancelBox: @unchecked Sendable {
    private let lock = NSLock()
    private var requestID: PHImageRequestID = PHInvalidImageRequestID
    private var continuation: CheckedContinuation<UIImage?, Never>?
    private var pendingResult: (hasResult: Bool, image: UIImage?) = (false, nil)
    private var isCancelled = false
    private var finished = false

    func attachContinuation(_ cont: CheckedContinuation<UIImage?, Never>) {
        let immediate: (Bool, UIImage?)
        lock.lock()
        if finished {
            immediate = (true, nil)
        } else if isCancelled {
            finished = true
            immediate = (true, nil)
        } else if pendingResult.hasResult {
            finished = true
            immediate = (true, pendingResult.image)
        } else {
            continuation = cont
            immediate = (false, nil)
        }
        lock.unlock()
        if immediate.0 {
            cont.resume(returning: immediate.1)
        }
    }

    func setRequestID(_ id: PHImageRequestID) {
        let shouldCancel: Bool
        lock.lock()
        requestID = id
        shouldCancel = isCancelled && id != PHInvalidImageRequestID
        lock.unlock()
        if shouldCancel {
            PHImageManager.default().cancelImageRequest(id)
        }
    }

    func finish(with image: UIImage?) {
        let cont: CheckedContinuation<UIImage?, Never>?
        lock.lock()
        if finished {
            cont = nil
        } else if let existing = continuation {
            finished = true
            continuation = nil
            cont = existing
        } else {
            pendingResult = (true, image)
            cont = nil
        }
        lock.unlock()
        cont?.resume(returning: image)
    }

    func cancel() {
        let idToCancel: PHImageRequestID
        let cont: CheckedContinuation<UIImage?, Never>?
        lock.lock()
        isCancelled = true
        idToCancel = requestID
        if !finished, let existing = continuation {
            finished = true
            continuation = nil
            cont = existing
        } else {
            cont = nil
        }
        lock.unlock()
        if idToCancel != PHInvalidImageRequestID {
            PHImageManager.default().cancelImageRequest(idToCancel)
        }
        cont?.resume(returning: nil)
    }
}

public actor PhotoKitSyncBridge {
    public static let shared = PhotoKitSyncBridge()

    private static let logger = Logger(subsystem: "org.projectquack.companion", category: "PhotoKitSync")

    public nonisolated static var backgroundTaskIdentifier: String {
        "\(Bundle.main.bundleIdentifier ?? "org.projectquack.companion").photo-sync"
    }

    private static let maxLongEdgePixels = 1600
    private static let jpegQuality: CGFloat = 0.85
    private let session: URLSession
    private var cachedAlbums: (fetchedAt: Date, albums: [PhotoAlbumInfo])?
    private var placeCache: [String: CachedCoarsePlace] = [:]
    private var nextGeocode = ContinuousClock.now
    private var placeOffsets: [LinkedAlbumSyncKey: Int] = [:]
    private let flightGate = AlbumSyncFlightGate()

    /// Reads current Photo Library authorization state without ever prompting the user.
    public nonisolated static func authorizationState() -> PhotoLibraryAuthorizationState {
        switch PHPhotoLibrary.authorizationStatus(for: .readWrite) {
        case .authorized:
            return .authorized
        case .limited:
            return .limited
        case .denied:
            return .denied
        case .restricted:
            return .restricted
        case .notDetermined:
            return .notDetermined
        @unknown default:
            return .notDetermined
        }
    }

    public init() {
        let config = URLSessionConfiguration.default
        config.timeoutIntervalForRequest = 30
        config.timeoutIntervalForResource = 120
        config.waitsForConnectivity = false
        self.session = URLSession(configuration: config)
    }

    @MainActor
    static func checkLink(_ album: LinkedAlbum, unitId: String, token: String, repairing: Bool,
                          store: UnitStore = UnitStore()) throws {
        try Task.checkCancellation()
        guard let unit = store.savedUnits.first(where: { $0.id == unitId }),
              store.token(for: unitId) == token else { throw CancellationError() }
        let matching = unit.linkedAlbums.filter { $0.id == album.id || $0.slug == album.slug }
        if repairing {
            guard album.preserveExistingPhotos && matching.isEmpty else { throw CancellationError() }
        } else {
            guard matching.count == 1, let saved = matching.first,
                  saved.id == album.id, saved.slug == album.slug,
                  saved.preserveExistingPhotos == album.preserveExistingPhotos else { throw CancellationError() }
        }
    }

    // MARK: - Background Sync Registration & Scheduling

    enum BackgroundSync: CaseIterable, Sendable {
        case refresh, processing

        var identifier: String {
            let bundle = Bundle.main.bundleIdentifier ?? "org.projectquack.companion"
            return self == .refresh ? "\(bundle).photo-refresh" : PhotoKitSyncBridge.backgroundTaskIdentifier
        }

        func request(now: Date, lowPower: Bool) -> BGTaskRequest {
            switch self {
            case .refresh:
                let request = BGAppRefreshTaskRequest(identifier: identifier)
                request.earliestBeginDate = now.addingTimeInterval(30 * 60)
                return request
            case .processing:
                let request = BGProcessingTaskRequest(identifier: identifier)
                request.requiresNetworkConnectivity = true
                request.requiresExternalPower = lowPower
                request.earliestBeginDate = now.addingTimeInterval(60 * 60)
                return request
            }
        }

        func submit() -> Bool {
            do {
                try BGTaskScheduler.shared.submit(request(now: Date(), lowPower: ProcessInfo.processInfo.isLowPowerModeEnabled))
                return true
            } catch {
                PhotoKitSyncBridge.logger.error("Could not schedule photo sync: \(error.localizedDescription, privacy: .public)")
                return false
            }
        }
    }

    @discardableResult
    public nonisolated static func registerBackgroundSync() -> Bool {
        var success = true
        for mode in BackgroundSync.allCases {
            let registered = BGTaskScheduler.shared.register(forTaskWithIdentifier: mode.identifier, using: nil) { task in
                guard (mode == .refresh && task is BGAppRefreshTask) || (mode == .processing && task is BGProcessingTask) else {
                    task.setTaskCompleted(success: false)
                    return
                }
                handleBackgroundSyncTask(task, mode: mode)
            }
            if !registered { success = false }
        }
        return success
    }

    @discardableResult
    public nonisolated static func scheduleBackgroundSync() -> Bool {
        let refresh = BackgroundSync.refresh.submit()
        return BackgroundSync.processing.submit() && refresh
    }

    @MainActor
    static func backgroundRoutes(for unit: SavedUnit, store: UnitStore) -> [UnitRoute] {
        var routes = store.orderedCandidateRoutes(for: unit)
        for url in [unit.lastKnownEndpointURL, unit.remoteURL].compactMap({ $0 }) {
            let route = UnitRoute(urlString: UnitRoute.normalize(url.absoluteString), kind: UnitRouteKind.classify(url: url))
            if (!unit.pairedOverHTTPSOnly || route.isHTTPS) && !routes.contains(where: { $0.urlString == route.urlString }) {
                routes.append(route)
            }
        }
        return routes
    }

    private nonisolated static func handleBackgroundSyncTask(_ task: BGTask, mode: BackgroundSync) {
        let wrappedTask = UncheckedSendableBGTask(task: task)

        let syncTask = Task {
            guard authorizationState().allowsAutomaticSync else {
                wrappedTask.task.setTaskCompleted(success: true)
                return
            }

            let jobs: [(unit: SavedUnit, routes: [UnitRoute], others: Set<String>, token: String)] = await MainActor.run {
                let store = UnitStore()
                let ids = Set(store.savedUnits.map(\.id))
                return store.savedUnits.compactMap { unit in
                    guard !unit.linkedAlbums.isEmpty, let token = store.token(for: unit.id) else { return nil }
                    return (unit, backgroundRoutes(for: unit, store: store), ids.subtracting([unit.id]), token)
                }
            }

            guard !jobs.isEmpty else {
                wrappedTask.task.setTaskCompleted(success: true)
                return
            }

            // Resubmit only this job. Refresh must not postpone the less frequent full pass.
            _ = mode.submit()
            var allSucceeded = true
            for job in jobs {
                if Task.isCancelled {
                    allSucceeded = false
                    break
                }
                guard let outcome = try? await UnitRouteRacer.fetchStateRacing(
                    routes: job.routes, expectedUnitId: job.unit.id, otherSavedUnitIds: job.others,
                    bearerToken: job.token, apiClient: QuackAPIClient.shared
                ), outcome.state.unit.unitId == job.unit.id, let baseURL = outcome.route.url else {
                    allSucceeded = false
                    continue
                }
                for album in job.unit.linkedAlbums {
                    if Task.isCancelled {
                        allSucceeded = false
                        break
                    }
                    do {
                        try await checkLink(album, unitId: job.unit.id, token: job.token, repairing: false)
                        guard let summary = try await PhotoKitSyncBridge.shared.syncAlbumIfIdle(
                            album,
                            unitId: job.unit.id,
                            baseURL: baseURL,
                            bearerToken: job.token,
                            incremental: mode == .refresh,
                            progressHandler: { _ in }
                        ) else {
                            // Another foreground/manual sync already holds atomic single-flight ownership.
                            continue
                        }
                        if summary.failed == 0 {
                            try await MainActor.run {
                                let store = UnitStore()
                                try checkLink(album, unitId: job.unit.id, token: job.token, repairing: false, store: store)
                                store.updateAlbumSyncStats(
                                    unitId: job.unit.id,
                                    albumId: album.id,
                                    syncedCount: summary.totalInAlbum
                                )
                            }
                        } else {
                            allSucceeded = false
                        }
                    } catch {
                        allSucceeded = false
                    }
                }
            }

            wrappedTask.task.setTaskCompleted(success: allSucceeded && !Task.isCancelled)
        }

        task.expirationHandler = {
            syncTask.cancel()
        }
    }

    // MARK: - Album Discovery (O(1) Key-Asset Index for 70k+ iCloud Libraries)

    func recoveryCollection(for source: AlbumSummary) throws -> (LinkedAlbum, Set<String>) {
        try Task.checkCancellation()
        guard Self.authorizationState() == .authorized,
              let candidate = AlbumRecovery.candidate(display: source, collections: Self.fetchAvailableAlbumsFast()),
              case .accessible(let assets, true) = scanCollection(id: candidate.id)
        else { throw AlbumRepairFailure.collection }
        return (candidate, Set(assets.map(\.localIdentifier)))
    }

    /// Silently pre-warms the album index if Photos permission is already granted (never prompts).
    public func prewarmAlbumsIfAuthorized() async {
        let status = PHPhotoLibrary.authorizationStatus(for: .readWrite)
        guard status == .authorized || status == .limited else { return }
        if let cached = cachedAlbums, Date().timeIntervalSince(cached.fetchedAt) < 120 {
            return
        }
        let albums = await Task.detached(priority: .utility) {
            Self.fetchAvailableAlbumsFast()
        }.value
        cachedAlbums = (Date(), albums)
    }

    public func requestAuthorizationAndListAlbums(forceRefresh: Bool = false) async throws -> [PhotoAlbumInfo] {
        let status = await PHPhotoLibrary.requestAuthorization(for: .readWrite)
        guard status == .authorized || status == .limited else {
            throw PhotoSyncError.photoLibraryDenied
        }
        if !forceRefresh,
           let cached = cachedAlbums,
           Date().timeIntervalSince(cached.fetchedAt) < 120 {
            return cached.albums
        }
        let albums = await Task.detached(priority: .userInitiated) {
            Self.fetchAvailableAlbumsFast()
        }.value
        cachedAlbums = (Date(), albums)
        return albums
    }

    /// Album previews never request access or download a photo. The user can
    /// still grant Photos access explicitly from Choose Album.
    func authorizedCovers(for albumIds: Set<String>) async -> [String: String] {
        let status = PHPhotoLibrary.authorizationStatus(for: .readWrite)
        guard !albumIds.isEmpty, status == .authorized || status == .limited else { return [:] }
        await prewarmAlbumsIfAuthorized()
        var covers: [String: String] = [:]
        for album in cachedAlbums?.albums ?? [] where albumIds.contains(album.id) {
            covers[album.id] = album.coverAssetId
        }
        return covers
    }

    public nonisolated static func loadCoverThumbnail(
        assetId: String, pixelSize: CGFloat = 360, allowNetwork: Bool = true
    ) async -> UIImage? {
        guard let asset = PHAsset.fetchAssets(withLocalIdentifiers: [assetId], options: nil).firstObject else {
            return nil
        }
        let opts = PHImageRequestOptions()
        opts.isNetworkAccessAllowed = allowNetwork
        opts.deliveryMode = .highQualityFormat
        opts.resizeMode = .fast
        opts.isSynchronous = false

        let raw: UIImage? = await withCheckedContinuation { continuation in
            let once = OnceFlag()
            PHImageManager.default().requestImage(
                for: asset,
                targetSize: CGSize(width: pixelSize, height: pixelSize),
                contentMode: .aspectFill,
                options: opts
            ) { img, info in
                let isDegraded = (info?[PHImageResultIsDegradedKey] as? Bool) ?? false
                if isDegraded { return }
                if once.tryTrigger() {
                    continuation.resume(returning: img)
                }
            }
        }
        guard let raw else { return nil }
        return await Task.detached(priority: .utility) {
            raw.preparingForDisplay() ?? raw
        }.value
    }

    private nonisolated static func fetchAvailableAlbumsFast() -> [PhotoAlbumInfo] {
        var collected: [PhotoAlbumInfo] = []
        var seenIds = Set<String>()

        func appendCollections(
            _ result: PHFetchResult<PHAssetCollection>,
            categoryOverride: String? = nil,
            allowedSubtypes: Set<PHAssetCollectionSubtype>? = nil
        ) {
            result.enumerateObjects { collection, _, _ in
                if let allowedSubtypes, !allowedSubtypes.contains(collection.assetCollectionSubtype) {
                    return
                }
                guard !seenIds.contains(collection.localIdentifier) else { return }

                let estimated = collection.estimatedAssetCount
                if estimated == 0 { return }

                // O(1) indexed key asset lookup (identical to Apple Photos Albums tab; avoids
                // sorting or predicate-scanning 70k+ iCloud rows).
                let keyAsset = PHAsset.fetchKeyAssets(in: collection, options: nil)?.firstObject
                let count: Int
                if estimated != NSNotFound && estimated > 0 {
                    count = estimated
                } else {
                    // Unfiltered `options: nil` hits PhotoKit's O(1) SQLite collection count cache.
                    count = PHAsset.fetchAssets(in: collection, options: nil).count
                }
                guard count > 0 else { return }

                seenIds.insert(collection.localIdentifier)
                let title = collection.localizedTitle?.trimmingCharacters(in: .whitespacesAndNewlines)
                let category: String
                if let categoryOverride {
                    category = categoryOverride
                } else if collection.assetCollectionSubtype == .smartAlbumFavorites {
                    category = "Favorites"
                } else {
                    category = "Smart Albums"
                }
                collected.append(
                    PhotoAlbumInfo(
                        id: collection.localIdentifier,
                        title: (title?.isEmpty == false ? title! : "Untitled Album"),
                        category: category,
                        assetCount: count,
                        coverAssetId: keyAsset?.localIdentifier
                    )
                )
            }
        }

        // Skip All Photos / Live Photos smart albums (which duplicate 70k+ libraries and aren't
        // useful frame targets); keep Favorites + curated smart albums + user & shared albums.
        let smartAlbums = PHAssetCollection.fetchAssetCollections(with: .smartAlbum, subtype: .any, options: nil)
        appendCollections(
            smartAlbums,
            categoryOverride: nil,
            allowedSubtypes: [
                .smartAlbumFavorites,
                .smartAlbumRecentlyAdded,
                .smartAlbumDepthEffect,
                .smartAlbumSelfPortraits
            ]
        )

        let userAlbums = PHAssetCollection.fetchAssetCollections(with: .album, subtype: .albumRegular, options: nil)
        appendCollections(userAlbums, categoryOverride: "My Albums")

        let sharedAlbums = PHAssetCollection.fetchAssetCollections(with: .album, subtype: .albumCloudShared, options: nil)
        appendCollections(sharedAlbums, categoryOverride: "Shared Albums")

        let categoryRank: [String: Int] = [
            "Favorites": 0,
            "My Albums": 1,
            "Shared Albums": 2,
            "Smart Albums": 3
        ]

        return collected.sorted { lhs, rhs in
            let lRank = categoryRank[lhs.category] ?? 9
            let rRank = categoryRank[rhs.category] ?? 9
            if lRank != rRank { return lRank < rRank }
            return lhs.title.localizedCaseInsensitiveCompare(rhs.title) == .orderedAscending
        }
    }

    // MARK: - PHPicker Direct Upload

    public func uploadPickedPhotos(
        _ box: PickerResultsBox,
        albumLabel: String,
        baseURL: URL,
        bearerToken: String,
        progressHandler: @escaping @Sendable (SyncProgress) -> Void
    ) async throws -> PickPhotosResult {
        let results = box.items
        let cleanLabel = albumLabel.trimmingCharacters(in: .whitespacesAndNewlines)
        let effectiveLabel = cleanLabel.isEmpty ? "Shared from iPhone" : cleanLabel
        let slug = LinkedAlbum.makeSlug(label: effectiveLabel, identifier: "manual-picker")

        var uploaded = 0
        var failed = 0
        let total = results.count

        for (index, result) in results.enumerated() {
            if Task.isCancelled { break }
            progressHandler(
                SyncProgress(
                    albumSlug: slug,
                    albumLabel: effectiveLabel,
                    phase: "uploading",
                    current: index + 1,
                    total: total,
                    uploaded: uploaded,
                    deleted: 0,
                    failed: failed,
                    message: "Uploading photo \(index + 1) of \(total)…"
                )
            )
            do {
                let prepared = try await prepareJPEGFromPickerResult(result)
                let place = await resolveCoarsePlace(latitude: prepared.latitude, longitude: prepared.longitude)
                try await uploadJPEG(
                    prepared.jpegData,
                    assetId: prepared.assetId,
                    takenAt: prepared.takenAt,
                    city: place.city,
                    country: place.country,
                    focal: prepared.focal,
                    albumSlug: slug,
                    albumLabel: effectiveLabel,
                    baseURL: baseURL,
                    bearerToken: bearerToken
                )
                uploaded += 1
            } catch PhotoSyncError.unauthorized {
                throw PhotoSyncError.unauthorized
            } catch is CancellationError {
                throw CancellationError()
            } catch {
                failed += 1
            }
        }

        progressHandler(
            SyncProgress(
                albumSlug: slug,
                albumLabel: effectiveLabel,
                phase: "done",
                current: total,
                total: total,
                uploaded: uploaded,
                deleted: 0,
                failed: failed,
                message: failed > 0
                    ? "Uploaded \(uploaded) of \(total) photos (\(failed) failed)."
                    : "Uploaded \(uploaded) of \(total) photos."
            )
        )

        return PickPhotosResult(
            uploaded: uploaded,
            failed: failed,
            total: total,
            album: slug,
            albumLabel: effectiveLabel
        )
    }

    // MARK: - Incremental Delta & Revocation Sync

    /// Foreground (auto or manual) incremental delta sync with atomic single-flight handoff:
    /// waits for any cancelling or finishing prior flight on the same display
    /// before starting, guaranteeing zero overlapping uploads and token-checked release.
    public func syncAlbum(
        _ album: LinkedAlbum,
        unitId: String,
        baseURL: URL,
        bearerToken: String,
        repairManifest: SyncedAssetsManifest? = nil,
        progressHandler: @escaping @Sendable (SyncProgress) -> Void
    ) async throws -> SyncSummary {
        let flightKey = LinkedAlbumSyncKey(unitId: unitId, albumId: album.id)
        guard let token = await flightGate.acquire(key: flightKey, mode: .waitForTurn) else {
            throw CancellationError()
        }
        defer { flightGate.release(key: flightKey, token: token) }
        return try await syncAlbumLocked(
            album, unitId: unitId, repairManifest: repairManifest,
            baseURL: baseURL,
            bearerToken: bearerToken,
            progressHandler: progressHandler
        )
    }

    /// Background (`BGProcessingTask`) atomic single-flight entry: checks and claims ownership
    /// inside one lock turn and returns `nil` immediately if any foreground/manual/background
    /// sync already owns the display’s photo lock.
    public func syncAlbumIfIdle(
        _ album: LinkedAlbum,
        unitId: String,
        baseURL: URL,
        bearerToken: String,
        incremental: Bool = false,
        progressHandler: @escaping @Sendable (SyncProgress) -> Void
    ) async throws -> SyncSummary? {
        let flightKey = LinkedAlbumSyncKey(unitId: unitId, albumId: album.id)
        guard let token = await flightGate.acquire(key: flightKey, mode: .skipIfBusy) else {
            return nil
        }
        defer { flightGate.release(key: flightKey, token: token) }
        return try await syncAlbumLocked(
            album, unitId: unitId, repairManifest: nil,
            baseURL: baseURL,
            bearerToken: bearerToken,
            incremental: incremental,
            progressHandler: progressHandler
        )
    }

    static func uploadLimits(for album: LinkedAlbum) -> (concurrency: Int, timeout: TimeInterval) {
        // The display holds its photo lock through indexing. Queued uploads can
        // time out behind a single slow rescan before the receipt can be read.
        album.preserveExistingPhotos ? (1, 90) : (3, 30)
    }

    private func syncAlbumLocked(
        _ album: LinkedAlbum, unitId: String, repairManifest: SyncedAssetsManifest?,
        baseURL: URL,
        bearerToken: String,
        incremental: Bool = false,
        progressHandler: @escaping @Sendable (SyncProgress) -> Void
    ) async throws -> SyncSummary {
        // This album may have been unlinked while another album held the display.
        try await Self.checkLink(album, unitId: unitId, token: bearerToken, repairing: repairManifest != nil)
        progressHandler(
            SyncProgress(
                albumSlug: album.slug,
                albumLabel: album.label,
                phase: "scanning",
                current: 0,
                total: 0,
                uploaded: 0,
                deleted: 0,
                failed: 0,
                message: "Checking \(album.label)…"
            )
        )

        let scanResult = scanCollection(id: album.id)
        let localAssets: [PhotoAssetMetadata]
        let allowDeletions: Bool
        switch scanResult {
        case .accessible(let assets, let canDelete):
            localAssets = assets
            allowDeletions = canDelete
        case .unavailable:
            throw PhotoSyncError.albumUnavailable(album.label)
        }

        try Task.checkCancellation()
        let localById = Dictionary(localAssets.lazy.map { ($0.localIdentifier, $0) }, uniquingKeysWith: { first, _ in first })
        let readManifest: @Sendable () async throws -> SyncedAssetsManifest = {
            try await Self.checkLink(album, unitId: unitId, token: bearerToken, repairing: repairManifest != nil)
            do {
                return try await QuackAPIClient.shared.fetchSyncedManifest(
                    baseURL: baseURL, bearerToken: bearerToken, albumSlug: album.slug
                )
            } catch QuackAPIError.unauthorized {
                throw PhotoSyncError.unauthorized
            }
        }
        let manifest = try await readManifest()
        guard repairManifest == nil || repairManifest == manifest else { throw AlbumRepairFailure.evidence }
        try await Self.checkLink(album, unitId: unitId, token: bearerToken, repairing: repairManifest != nil)
        if album.preserveExistingPhotos {
            let state = try await QuackAPIClient.shared.fetchState(baseURL: baseURL, bearerToken: bearerToken)
            guard Self.authorizationState() == .authorized,
                  AlbumRecovery.source(in: state, unitId: unitId, albumId: album.companionAlbumId) != nil,
                  AlbumRecovery.verifies(album, manifest: manifest, localIds: Set(localById.keys))
            else { throw AlbumRepairFailure.evidence }
        }
        try Task.checkCancellation()
        let delta = try LinkedAlbumDelta(
            album: album,
            localAssetIds: localAssets.map(\.localIdentifier),
            manifest: manifest,
            assetIdsWithLocation: Set(localAssets.lazy.filter { $0.latitude != nil && $0.longitude != nil }.map(\.localIdentifier)),
            allowDeletions: allowDeletions
        )
        let plan = delta.plan
        let remote = Dictionary(uniqueKeysWithValues: manifest.assets.map { ($0.assetId, $0) })
        var backfillIds: [String] = []
        var placeIds: [String] = []
        var backfilledFocal = 0
        var backfilledLocation = 0
        // Refresh runs only the photo delta. The initial repair must leave original sidecars untouched.
        if !incremental, repairManifest == nil,
           !plan.assetIdsToBackfillFocal.isEmpty || !plan.assetIdsToBackfillLocation.isEmpty {
            let capabilities = try await backfillCapabilities(baseURL: baseURL, bearerToken: bearerToken)
            if capabilities?.photoFocal == true { backfillIds = plan.assetIdsToBackfillFocal }
            if capabilities?.photoMetadata == true {
                let key = LinkedAlbumSyncKey(unitId: unitId, albumId: album.id)
                placeIds = Self.placeBatch(plan.assetIdsToBackfillLocation, offset: placeOffsets[key] ?? 0)
                placeOffsets[key] = (placeOffsets[key] ?? 0) + placeIds.count
            }
        }
        let totalWork = plan.assetIdsToUpload.count + backfillIds.count + placeIds.count + plan.assetIdsToDelete.count
        var processed = 0
        var uploadedCount = 0
        var failedCount = 0

        let limits = Self.uploadLimits(for: album)
        var nextUploadIdx = 0
        let uploadsToRun = plan.assetIdsToUpload

        try await withThrowingTaskGroup(of: Result<Void, Error>.self) { group in
            func enqueueNext() {
                while nextUploadIdx < uploadsToRun.count {
                    let assetId = uploadsToRun[nextUploadIdx]
                    nextUploadIdx += 1
                    guard let asset = localById[assetId] else { continue }
                    group.addTask {
                        do {
                            async let photoTask = self.loadDownscaledPhoto(forAssetId: asset.localIdentifier)
                            async let placeTask = self.resolveCoarsePlace(latitude: asset.latitude, longitude: asset.longitude)
                            let prepared = try await photoTask
                            let place = await placeTask
                            try Task.checkCancellation()
                            if album.preserveExistingPhotos {
                                let fresh = try await QuackAPIClient.shared.fetchState(baseURL: baseURL, bearerToken: bearerToken)
                                guard Self.authorizationState() == .authorized,
                                      AlbumRecovery.source(in: fresh, unitId: unitId, albumId: album.companionAlbumId) != nil
                                else { throw CancellationError() }
                            }
                            try await Self.checkLink(album, unitId: unitId, token: bearerToken, repairing: repairManifest != nil)
                            try await self.uploadJPEG(
                                prepared.jpegData,
                                assetId: asset.localIdentifier,
                                takenAt: asset.creationDate,
                                city: place.city,
                                country: place.country,
                                focal: prepared.focal,
                                albumSlug: album.slug,
                                albumLabel: album.label,
                                timeout: limits.timeout,
                                baseURL: baseURL,
                                bearerToken: bearerToken
                            )
                            return .success(())
                        } catch {
                            return .failure(error)
                        }
                    }
                    break
                }
            }

            for _ in 0..<min(limits.concurrency, uploadsToRun.count) {
                enqueueNext()
            }

            while let outcome = try await group.next() {
                if Task.isCancelled {
                    group.cancelAll()
                    throw CancellationError()
                }
                processed += 1
                switch outcome {
                case .success:
                    uploadedCount += 1
                case .failure(PhotoSyncError.unauthorized):
                    group.cancelAll()
                    throw PhotoSyncError.unauthorized
                case .failure(let err) where err is CancellationError:
                    group.cancelAll()
                    throw CancellationError()
                case .failure:
                    failedCount += 1
                }
                progressHandler(
                    SyncProgress(
                        albumSlug: album.slug,
                        albumLabel: album.label,
                        phase: "uploading",
                        current: processed,
                        total: totalWork,
                        uploaded: uploadedCount,
                        deleted: 0,
                        failed: failedCount,
                        message: "Syncing \(album.label) (\(processed)/\(max(totalWork, 1)))…"
                    )
                )
                enqueueNext()
            }
        }

        // Metadata-only Apple Vision focal backfill for already-synced photos (zero raw JPEG re-upload).
        if !backfillIds.isEmpty {
            let batchSize = 40
            var pendingUpdates: [PhotoFocalUpdateItem] = []
            pendingUpdates.reserveCapacity(batchSize)
            var nextBackfillIdx = 0
            var continueBackfill = true

            try await withThrowingTaskGroup(of: PhotoFocalUpdateItem?.self) { group in
                func enqueueNextBackfill() {
                    guard continueBackfill, !Task.isCancelled else { return }
                    while nextBackfillIdx < backfillIds.count {
                        let assetId = backfillIds[nextBackfillIdx]
                        nextBackfillIdx += 1
                        group.addTask {
                            guard !Task.isCancelled else { return nil }
                            guard let entry = remote[assetId],
                                  let focal = await self.analyzeFocalForBackfill(
                                    entry: entry, albumSlug: album.slug, baseURL: baseURL, bearerToken: bearerToken
                                  ) else {
                                return nil
                            }
                            return PhotoFocalUpdateItem(assetId: assetId, focal: focal)
                        }
                        break
                    }
                }

                for _ in 0..<min(limits.concurrency, backfillIds.count) {
                    enqueueNextBackfill()
                }

                while let item = try await group.next() {
                    if Task.isCancelled {
                        group.cancelAll()
                        throw CancellationError()
                    }
                    processed += 1
                    if let item {
                        pendingUpdates.append(item)
                        if pendingUpdates.count >= batchSize {
                            let batch = pendingUpdates
                            pendingUpdates.removeAll(keepingCapacity: true)
                            try await Self.checkLink(album, unitId: unitId, token: bearerToken, repairing: false)
                            let updated = try await self.sendFocalBackfillBatch(
                                batch,
                                albumSlug: album.slug,
                                baseURL: baseURL,
                                bearerToken: bearerToken
                            )
                            continueBackfill = updated != nil
                            backfilledFocal += updated ?? 0
                            if !continueBackfill {
                                group.cancelAll()
                                break
                            }
                        }
                    }
                    progressHandler(
                        SyncProgress(
                            albumSlug: album.slug,
                            albumLabel: album.label,
                            phase: "framing",
                            current: processed,
                            total: totalWork,
                            uploaded: uploadedCount,
                            deleted: 0,
                            failed: failedCount,
                            message: "Framing \(album.label) (\(processed)/\(max(totalWork, 1)))…"
                        )
                    )
                    enqueueNextBackfill()
                }
            }
            if Task.isCancelled {
                throw CancellationError()
            }
            if continueBackfill && !pendingUpdates.isEmpty {
                try await Self.checkLink(album, unitId: unitId, token: bearerToken, repairing: false)
                backfilledFocal += try await sendFocalBackfillBatch(
                    pendingUpdates,
                    albumSlug: album.slug,
                    baseURL: baseURL,
                    bearerToken: bearerToken
                ) ?? 0
            }
        }

        var updates: [PhotoMetadataUpdate] = []
        for id in placeIds {
            try Task.checkCancellation()
            processed += 1
            guard let asset = localById[id], let entry = remote[id] else { continue }
            let place = await resolveCoarsePlace(latitude: asset.latitude, longitude: asset.longitude)
            if place.city != nil || place.country != nil {
                updates.append(PhotoMetadataUpdate(file: entry.filename, city: place.city, country: place.country))
            }
        }
        if !updates.isEmpty {
            try await Self.checkLink(album, unitId: unitId, token: bearerToken, repairing: false)
            do {
                backfilledLocation = try await QuackAPIClient.shared.updatePhotoMetadata(
                    baseURL: baseURL, bearerToken: bearerToken, albumSlug: album.slug, updates: updates
                )
            } catch QuackAPIError.unauthorized {
                throw PhotoSyncError.unauthorized
            } catch {
                try Task.checkCancellation()
                Self.logger.warning("Place updates deferred until next sync")
            }
        }

        let summary = try await delta.finish(
            uploaded: uploadedCount, backfilledFocal: backfilledFocal, backfilledLocation: backfilledLocation,
            readManifest: readManifest
        ) {
            [processed, uploadedCount] staleId, deleted in
            guard Self.authorizationState() == .authorized else {
                throw PhotoSyncError.albumUnavailable(album.label)
            }
            progressHandler(
                SyncProgress(
                    albumSlug: album.slug,
                    albumLabel: album.label,
                    phase: "deleting",
                    current: processed + deleted + 1,
                    total: totalWork,
                    uploaded: uploadedCount,
                    deleted: deleted,
                    failed: 0,
                    message: "Removing deleted photos from \(album.label)…"
                )
            )
            try await Self.checkLink(album, unitId: unitId, token: bearerToken, repairing: false)
            try await self.deleteRemoteAsset(
                assetId: staleId,
                albumSlug: album.slug,
                baseURL: baseURL,
                bearerToken: bearerToken
            )
        }

        try Task.checkCancellation()
        if album.preserveExistingPhotos, repairManifest == nil {
            let receipt = try await readManifest()
            let state = try await QuackAPIClient.shared.fetchState(baseURL: baseURL, bearerToken: bearerToken)
            guard let source = AlbumRecovery.source(in: state, unitId: unitId, albumId: album.companionAlbumId),
                  AlbumRecovery.retains(manifest, in: receipt),
                  AlbumRecovery.consumerMatches(source, receipt: receipt),
                  Set(localById.keys).isSubset(of: Set(receipt.assets.map(\.assetId))),
                  receipt.assets.count == summary.totalInAlbum else { throw AlbumRepairFailure.receipt }
        }
        try await Self.checkLink(album, unitId: unitId, token: bearerToken, repairing: repairManifest != nil)
        progressHandler(
            SyncProgress(
                albumSlug: album.slug,
                albumLabel: album.label,
                phase: "done",
                current: processed + summary.deleted,
                total: totalWork,
                uploaded: summary.uploaded,
                deleted: summary.deleted,
                failed: summary.failed,
                message: summary.failed > 0
                    ? "\(album.label): \(summary.uploaded) synced, \(summary.failed) failed."
                    : "\(album.label) up to date."
            )
        )

        return summary
    }

    // MARK: - HTTP Sync API

    // Rotate past unresolved locations so a persistent miss cannot block the rest of an album.
    nonisolated static func placeBatch(_ ids: [String], offset: Int) -> [String] {
        guard !ids.isEmpty else { return [] }
        return (0..<min(20, ids.count)).map { ids[(offset + $0) % ids.count] }
    }

    private func backfillCapabilities(baseURL: URL, bearerToken: String) async throws -> UnitCapabilities? {
        try Task.checkCancellation()
        do {
            return try await QuackAPIClient.shared.fetchInfo(baseURL: baseURL, bearerToken: bearerToken).capabilities
        } catch QuackAPIError.unauthorized {
            throw PhotoSyncError.unauthorized
        } catch {
            try Task.checkCancellation()
            return nil
        }
    }

    private func sendFocalBackfillBatch(
        _ batch: [PhotoFocalUpdateItem],
        albumSlug: String,
        baseURL: URL,
        bearerToken: String
    ) async throws -> Int? {
        guard !batch.isEmpty else { return 0 }
        if Task.isCancelled {
            throw CancellationError()
        }
        do {
            let receipt = try await QuackAPIClient.shared.updatePhotoFocalPoints(
                baseURL: baseURL,
                bearerToken: bearerToken,
                albumSlug: albumSlug,
                updates: batch
            )
            return receipt.ok ? receipt.updated : nil
        } catch is CancellationError {
            throw CancellationError()
        } catch let urlError as URLError where urlError.code == .cancelled {
            throw CancellationError()
        } catch QuackAPIError.unauthorized {
            throw PhotoSyncError.unauthorized
        } catch {
            Self.logger.warning("Photo framing deferred until next sync")
            return nil
        }
    }

    private func uploadJPEG(
        _ jpegData: Data,
        assetId: String,
        takenAt: Date?,
        city: String?,
        country: String?,
        focal: PhotoFocalPoint?,
        albumSlug: String,
        albumLabel: String,
        timeout: TimeInterval = 30,
        baseURL: URL,
        bearerToken: String
    ) async throws {
        let url = baseURL.appendingPathComponent("api/photos/upload")
        var request = URLRequest(url: url)
        request.httpMethod = "POST"
        request.timeoutInterval = timeout
        request.httpBody = jpegData

        request.setValue("Bearer \(bearerToken)", forHTTPHeaderField: "Authorization")
        request.setValue("ios-native", forHTTPHeaderField: "X-Quack-Client")
        request.setValue("image/jpeg", forHTTPHeaderField: "Content-Type")
        request.setValue(sanitizeHeader(albumSlug), forHTTPHeaderField: "X-Quack-Album")
        request.setValue(sanitizeHeader(albumLabel), forHTTPHeaderField: "X-Quack-Album-Label")
        if let encodedLabel = albumLabel.addingPercentEncoding(withAllowedCharacters: .urlQueryAllowed) {
            request.setValue(encodedLabel, forHTTPHeaderField: "X-Quack-Album-Label-Utf8")
        }
        request.setValue(sanitizeHeader(assetId), forHTTPHeaderField: "X-Quack-Asset-Id")

        if let takenAt {
            request.setValue(String(Int(takenAt.timeIntervalSince1970)), forHTTPHeaderField: "X-Quack-Taken-At")
        }
        if let city, !city.isEmpty {
            let safeCity = sanitizeASCIIHeader(city)
            if !safeCity.isEmpty {
                request.setValue(safeCity, forHTTPHeaderField: "X-Quack-City")
            }
        }
        if let country, !country.isEmpty {
            let safeCountry = sanitizeASCIIHeader(country)
            if !safeCountry.isEmpty {
                request.setValue(safeCountry, forHTTPHeaderField: "X-Quack-Country")
            }
        }
        if let focal {
            request.setValue(focal.headerX, forHTTPHeaderField: "X-Quack-Focal-X")
            request.setValue(focal.headerY, forHTTPHeaderField: "X-Quack-Focal-Y")
            request.setValue(focal.source.rawValue, forHTTPHeaderField: "X-Quack-Focal-Source")
        }

        let (data, response) = try await session.data(for: request)
        guard let http = response as? HTTPURLResponse else {
            throw PhotoSyncError.invalidResponse
        }
        if http.statusCode == 401 {
            throw PhotoSyncError.unauthorized
        }
        guard (200..<300).contains(http.statusCode) else {
            let msg = String(data: data, encoding: .utf8) ?? ""
            throw PhotoSyncError.serverError(statusCode: http.statusCode, message: msg)
        }
    }

    nonisolated static func deletionURL(
        assetId: String,
        albumSlug: String,
        baseURL: URL
    ) throws -> URL {
        guard var components = URLComponents(
            url: baseURL.appendingPathComponent("api/photos/upload"),
            resolvingAgainstBaseURL: false
        ) else {
            throw PhotoSyncError.invalidEndpoint
        }
        components.queryItems = [
            URLQueryItem(name: "album", value: albumSlug),
            URLQueryItem(name: "asset_id", value: assetId)
        ]
        // Rust's query decoder treats an unescaped '+' as a space.
        components.percentEncodedQuery = components.percentEncodedQuery?.replacingOccurrences(of: "+", with: "%2B")
        guard let url = components.url else {
            throw PhotoSyncError.invalidEndpoint
        }
        return url
    }

    private func deleteRemoteAsset(
        assetId: String,
        albumSlug: String,
        baseURL: URL,
        bearerToken: String
    ) async throws {
        try Task.checkCancellation()
        let url = try Self.deletionURL(assetId: assetId, albumSlug: albumSlug, baseURL: baseURL)
        var request = URLRequest(url: url)
        request.httpMethod = "DELETE"
        request.setValue("Bearer \(bearerToken)", forHTTPHeaderField: "Authorization")
        request.setValue("ios-native", forHTTPHeaderField: "X-Quack-Client")

        let (data, response) = try await session.data(for: request)
        guard let http = response as? HTTPURLResponse else {
            throw PhotoSyncError.invalidResponse
        }
        if http.statusCode == 401 {
            throw PhotoSyncError.unauthorized
        }
        guard (200..<300).contains(http.statusCode) || http.statusCode == 404 else {
            let msg = String(data: data, encoding: .utf8) ?? ""
            throw PhotoSyncError.serverError(statusCode: http.statusCode, message: msg)
        }
    }

    // MARK: - Privacy-Safe Coarse City/Country Geocoding (~5 km grid, never sends raw GPS)

    private func resolveCoarsePlace(latitude: Double?, longitude: Double?) async -> CachedCoarsePlace {
        guard let lat = latitude, let lon = longitude,
              lat.isFinite, lon.isFinite,
              (-90.0...90.0).contains(lat), (-180.0...180.0).contains(lon),
              !(abs(lat) < 0.0001 && abs(lon) < 0.0001) else {
            return CachedCoarsePlace(city: nil, country: nil)
        }
        // Round to ~5.5 km grid (0.05 deg) so home coordinates are never sent and cache hits >95%.
        let bucketLat = (lat * 20.0).rounded() / 20.0
        let bucketLon = (lon * 20.0).rounded() / 20.0
        let cacheKey = String(format: "%.2f,%.2f", bucketLat, bucketLon)
        if let hit = placeCache[cacheKey] {
            return hit
        }

        // Actor reentrancy means every sleeper must recheck the gate after waking.
        while ContinuousClock.now < nextGeocode {
            do { try await Task.sleep(until: nextGeocode, clock: .continuous) }
            catch { return CachedCoarsePlace(city: nil, country: nil) }
            if let hit = placeCache[cacheKey] { return hit }
        }
        guard !Task.isCancelled else { return CachedCoarsePlace(city: nil, country: nil) }
        nextGeocode = ContinuousClock.now.advanced(by: .milliseconds(1250))

        let coarseLocation = CLLocation(latitude: bucketLat, longitude: bucketLon)
        do {
            let placemarks = try await CLGeocoder().reverseGeocodeLocation(
                coarseLocation,
                preferredLocale: Locale(identifier: "en_US")
            )
            let pm = placemarks.first
            let city = pm?.locality ?? pm?.subAdministrativeArea ?? pm?.administrativeArea
            let country = pm?.country
            let resolved = CachedCoarsePlace(city: city, country: country)
            if city != nil || country != nil { placeCache[cacheKey] = resolved }
            return resolved
        } catch {
            return CachedCoarsePlace(city: nil, country: nil)
        }
    }

    // MARK: - Memory-Safe ImageIO Downscaling (Strips Raw EXIF/GPS From Pixels)

    private func scanCollection(id collectionId: String) -> CollectionScanResult {
        let authStatus = PHPhotoLibrary.authorizationStatus(for: .readWrite)
        guard authStatus == .authorized || authStatus == .limited else {
            return .unavailable(reason: "Photo library permission revoked")
        }

        let collectionResult = PHAssetCollection.fetchAssetCollections(
            withLocalIdentifiers: [collectionId],
            options: nil
        )
        guard let collection = collectionResult.firstObject else {
            return .unavailable(reason: "Album not found or inaccessible")
        }

        let options = PHFetchOptions()
        options.predicate = NSPredicate(format: "mediaType == %d", PHAssetMediaType.image.rawValue)
        options.sortDescriptors = [NSSortDescriptor(key: "creationDate", ascending: false)]

        let assets = PHAsset.fetchAssets(in: collection, options: options)
        var list: [PhotoAssetMetadata] = []
        list.reserveCapacity(assets.count)
        assets.enumerateObjects { asset, _, _ in
            list.append(
                PhotoAssetMetadata(
                    localIdentifier: asset.localIdentifier,
                    creationDate: asset.creationDate,
                    latitude: asset.location?.coordinate.latitude,
                    longitude: asset.location?.coordinate.longitude
                )
            )
        }
        // Only perform remote deletions when the app has full Photo Library authorization;
        // `.limited` partial access must never delete unselected photos from the display.
        return .accessible(assets: list, allowDeletions: authStatus == .authorized)
    }

    private struct DownscaledPhoto: Sendable {
        let jpegData: Data
        let focal: PhotoFocalPoint
    }

    private func loadDownscaledPhoto(forAssetId assetId: String) async throws -> DownscaledPhoto {
        guard !Task.isCancelled else {
            throw CancellationError()
        }
        guard let asset = PHAsset.fetchAssets(withLocalIdentifiers: [assetId], options: nil).firstObject else {
            throw PhotoSyncError.invalidResponse
        }

        let options = PHImageRequestOptions()
        options.isNetworkAccessAllowed = true
        options.deliveryMode = .highQualityFormat
        options.version = .current

        let imageData: Data = try await withCheckedThrowingContinuation { continuation in
            let once = OnceFlag()
            PHImageManager.default().requestImageDataAndOrientation(for: asset, options: options) { data, _, _, info in
                if let error = info?[PHImageErrorKey] as? Error {
                    if once.tryTrigger() { continuation.resume(throwing: error) }
                    return
                }
                if let cancelled = info?[PHImageCancelledKey] as? Bool, cancelled {
                    if once.tryTrigger() { continuation.resume(throwing: CancellationError()) }
                    return
                }
                guard let data else {
                    if once.tryTrigger() { continuation.resume(throwing: PhotoSyncError.invalidResponse) }
                    return
                }
                if once.tryTrigger() { continuation.resume(returning: data) }
            }
        }

        return try await Task.detached(priority: .utility) {
            guard let source = CGImageSourceCreateWithData(imageData as CFData, nil),
                  let analyzed = PhotoFocalDetector.downscaleAndAnalyze(
                    source,
                    maxLongEdgePixels: Self.maxLongEdgePixels,
                    jpegQuality: Self.jpegQuality
                  ) else {
                throw PhotoSyncError.invalidResponse
            }
            return DownscaledPhoto(jpegData: analyzed.jpegData, focal: analyzed.focal)
        }.value
    }

    /// Picker-only albums have no PhotoKit link. Never request library access or prune these files.
    func frameDisplayPhotos(unitId: String, album: AlbumSummary, baseURL: URL, bearerToken: String,
                            stillCurrent: @MainActor @Sendable () -> Bool) async throws -> Int {
        guard let slug = album.companionSlug, !slug.isEmpty, album.enabled, album.kind == "local_folder" else { return 0 }
        let key = LinkedAlbumSyncKey(unitId: unitId, albumId: album.id)
        guard let lease = await flightGate.acquire(key: key, mode: .skipIfBusy) else { return 0 }
        defer { flightGate.release(key: key, token: lease) }
        guard await stillCurrent() else { return 0 }
        let manifest = try await QuackAPIClient.shared.fetchSyncedManifest(
            baseURL: baseURL, bearerToken: bearerToken, albumSlug: slug
        )
        guard manifest.slug == slug, manifest.albumId == album.id else { return 0 }
        var updates: [PhotoFocalUpdateItem] = []
        for entry in manifest.assets.lazy.filter({ !$0.hasAuthoritativeFocal }).prefix(20) {
            try Task.checkCancellation()
            guard await stillCurrent() else { return 0 }
            if let focal = await Self.displayFocal(entry, albumSlug: slug, baseURL: baseURL, bearerToken: bearerToken) {
                updates.append(PhotoFocalUpdateItem(assetId: entry.assetId, focal: focal))
            }
        }
        guard await stillCurrent(), !updates.isEmpty else { return 0 }
        return try await sendFocalBackfillBatch(updates, albumSlug: slug, baseURL: baseURL, bearerToken: bearerToken) ?? 0
    }

    private static func displayFocal(_ entry: PhotoManifestEntry, albumSlug: String,
                                     baseURL: URL, bearerToken: String) async -> PhotoFocalPoint? {
        guard !Task.isCancelled, !entry.hasAuthoritativeFocal,
              let data = try? await QuackAPIClient.shared.fetchPhotoThumb(
                  baseURL: baseURL, bearerToken: bearerToken, albumSlug: albumSlug, filename: entry.filename
              ), !Task.isCancelled else { return nil }
        return await Task.detached(priority: .utility) { () -> PhotoFocalPoint? in
            guard let source = CGImageSourceCreateWithData(data as CFData, nil) else { return nil }
            return PhotoFocalDetector.detect(imageSource: source)
        }.value
    }

    /// Lightweight 640 px thumbnail fetch + on-device Vision analysis for metadata-only focal
    /// backfills of already-synced photos (avoids fetching/re-uploading full JPEGs).
    private func analyzeFocalForBackfill(
        entry: PhotoManifestEntry, albumSlug: String, baseURL: URL, bearerToken: String
    ) async -> PhotoFocalPoint? {
        guard !Task.isCancelled, !entry.hasAuthoritativeFocal else { return nil }
        let assetId = entry.assetId
        guard let asset = PHAsset.fetchAssets(withLocalIdentifiers: [assetId], options: nil).firstObject else {
            return await Self.displayFocal(entry, albumSlug: albumSlug, baseURL: baseURL, bearerToken: bearerToken)
        }
        let opts = PHImageRequestOptions()
        opts.isNetworkAccessAllowed = true
        opts.deliveryMode = .highQualityFormat
        opts.resizeMode = .fast
        opts.isSynchronous = false

        let cancelBox = PhotoRequestCancelBox()
        let thumb: UIImage? = await withTaskCancellationHandler {
            await withCheckedContinuation { continuation in
                cancelBox.attachContinuation(continuation)
                guard !Task.isCancelled else {
                    cancelBox.cancel()
                    return
                }
                let requestID = PHImageManager.default().requestImage(
                    for: asset,
                    targetSize: CGSize(width: 640, height: 640),
                    contentMode: .aspectFit,
                    options: opts
                ) { img, info in
                    let isCancelled = (info?[PHImageCancelledKey] as? Bool) ?? false
                    if isCancelled {
                        cancelBox.finish(with: nil)
                        return
                    }
                    let isDegraded = (info?[PHImageResultIsDegradedKey] as? Bool) ?? false
                    if isDegraded { return }
                    cancelBox.finish(with: img)
                }
                cancelBox.setRequestID(requestID)
            }
        } onCancel: {
            cancelBox.cancel()
        }

        guard !Task.isCancelled else { return nil }

        if let thumb, let cgImage = thumb.cgImage {
            let orientation = PhotoFocalDetector.cgImageOrientation(from: thumb.imageOrientation)
            let focal = await Task.detached(priority: .utility) {
                PhotoFocalDetector.detect(cgImage: cgImage, orientation: orientation)
            }.value
            guard !Task.isCancelled else { return nil }
            return focal
        }

        // Fallback if PhotoKit returned a CIImage-backed UIImage without cgImage.
        guard !Task.isCancelled else { return nil }
        guard let fallback = try? await loadDownscaledPhoto(forAssetId: assetId) else {
            return nil
        }
        return fallback.focal
    }

    private struct PreparedPickerUpload: Sendable {
        let assetId: String
        let jpegData: Data
        let focal: PhotoFocalPoint
        let takenAt: Date?
        let latitude: Double?
        let longitude: Double?
    }

    private func prepareJPEGFromPickerResult(_ result: PHPickerResult) async throws -> PreparedPickerUpload {
        let assetIdentifier = result.assetIdentifier
        var assetMetadata: PhotoAssetMetadata?
        if let assetIdentifier,
           let phAsset = PHAsset.fetchAssets(withLocalIdentifiers: [assetIdentifier], options: nil).firstObject {
            assetMetadata = PhotoAssetMetadata(
                localIdentifier: phAsset.localIdentifier,
                creationDate: phAsset.creationDate,
                latitude: phAsset.location?.coordinate.latitude,
                longitude: phAsset.location?.coordinate.longitude
            )
        }

        let provider = result.itemProvider
        let typeIdentifier = UTType.image.identifier

        let downscaled: (data: Data, focal: PhotoFocalPoint, exifDate: Date?, lat: Double?, lon: Double?) = try await withCheckedThrowingContinuation { continuation in
            let once = OnceFlag()
            _ = provider.loadFileRepresentation(forTypeIdentifier: typeIdentifier) { url, error in
                if let error {
                    if once.tryTrigger() { continuation.resume(throwing: error) }
                    return
                }
                guard let url,
                      let source = CGImageSourceCreateWithURL(url as CFURL, nil),
                      let analyzed = PhotoFocalDetector.downscaleAndAnalyze(
                        source,
                        maxLongEdgePixels: Self.maxLongEdgePixels,
                        jpegQuality: Self.jpegQuality
                      ) else {
                    if once.tryTrigger() { continuation.resume(throwing: PhotoSyncError.invalidResponse) }
                    return
                }
                let exifDate = Self.extractExifDate(from: source)
                let gps = Self.extractExifGPS(from: source)
                if once.tryTrigger() {
                    continuation.resume(returning: (analyzed.jpegData, analyzed.focal, exifDate, gps?.lat, gps?.lon))
                }
            }
        }

        let stableId = assetMetadata?.localIdentifier ?? "picker-\(UUID().uuidString.lowercased())"
        let takenAt = assetMetadata?.creationDate ?? downscaled.exifDate ?? Date()

        return PreparedPickerUpload(
            assetId: stableId,
            jpegData: downscaled.data,
            focal: downscaled.focal,
            takenAt: takenAt,
            latitude: assetMetadata?.latitude ?? downscaled.lat,
            longitude: assetMetadata?.longitude ?? downscaled.lon
        )
    }

    private nonisolated static func extractExifDate(from source: CGImageSource) -> Date? {
        guard let properties = CGImageSourceCopyPropertiesAtIndex(source, 0, nil) as? [CFString: Any],
              let exif = properties[kCGImagePropertyExifDictionary] as? [CFString: Any],
              let dateString = exif[kCGImagePropertyExifDateTimeOriginal] as? String else {
            return nil
        }
        let formatter = DateFormatter()
        formatter.locale = Locale(identifier: "en_US_POSIX")
        formatter.dateFormat = "yyyy:MM:dd HH:mm:ss"
        return formatter.date(from: dateString)
    }

    private nonisolated static func extractExifGPS(from source: CGImageSource) -> (lat: Double, lon: Double)? {
        guard let properties = CGImageSourceCopyPropertiesAtIndex(source, 0, nil) as? [CFString: Any],
              let gps = properties[kCGImagePropertyGPSDictionary] as? [CFString: Any],
              var lat = gps[kCGImagePropertyGPSLatitude] as? Double,
              var lon = gps[kCGImagePropertyGPSLongitude] as? Double else {
            return nil
        }
        if (gps[kCGImagePropertyGPSLatitudeRef] as? String)?.uppercased() == "S" { lat = -abs(lat) }
        if (gps[kCGImagePropertyGPSLongitudeRef] as? String)?.uppercased() == "W" { lon = -abs(lon) }
        return (lat, lon)
    }

    private func sanitizeHeader(_ value: String) -> String {
        value
            .replacingOccurrences(of: "\r", with: " ")
            .replacingOccurrences(of: "\n", with: " ")
            .replacingOccurrences(of: "\0", with: "")
            .trimmingCharacters(in: .whitespacesAndNewlines)
    }

    private func sanitizeASCIIHeader(_ value: String) -> String {
        let folded = value.folding(options: [.diacriticInsensitive, .widthInsensitive], locale: Locale(identifier: "en_US"))
        let cleaned = sanitizeHeader(folded)
        return String(cleaned.unicodeScalars.filter { $0.isASCII && $0.value >= 32 && $0.value <= 126 })
    }
}

/// Scoped `PHPhotoLibraryChangeObserver` that watches ONLY currently linked Apple Photos album
/// identifiers while the companion app is active and Photo Library access is already granted.
///
/// Guarantees:
/// - Never calls `PHPhotoLibrary.requestAuthorization` (zero permission prompts).
/// - Unregisters immediately when no linked albums remain, authorization is absent, or `stop()` runs.
/// - Emits only linked collection identifiers whose image membership changed; logs counts only.
final class PhotoKitLinkedAlbumObserver: NSObject, PHPhotoLibraryChangeObserver, @unchecked Sendable {
    private static let logger = Logger(subsystem: "org.projectquack.companion", category: "PhotoKitObserver")

    private struct TrackedCollection {
        var collection: PHAssetCollection
        var assets: PHFetchResult<PHAsset>
    }

    private let lock = NSLock()
    private let onLinkedAlbumsChanged: @Sendable (Set<String>) -> Void
    private var isRegistered = false
    private var trackedAlbumIds: Set<String> = []
    private var trackedCollections: [String: TrackedCollection] = [:]

    init(onLinkedAlbumsChanged: @escaping @Sendable (Set<String>) -> Void) {
        self.onLinkedAlbumsChanged = onLinkedAlbumsChanged
        super.init()
    }

    deinit {
        stop()
    }

    func updateTrackedAlbumIds(_ albumIds: Set<String>) {
        guard !albumIds.isEmpty, PhotoKitSyncBridge.authorizationState().allowsAutomaticSync else {
            stop()
            return
        }

        let idsToFetch: [String]
        let needsRegister: Bool
        lock.lock()
        trackedAlbumIds = albumIds
        for staleId in trackedCollections.keys where !albumIds.contains(staleId) {
            trackedCollections.removeValue(forKey: staleId)
        }
        idsToFetch = albumIds.filter { trackedCollections[$0] == nil }
        needsRegister = !isRegistered
        if needsRegister {
            isRegistered = true
        }
        lock.unlock()

        if !idsToFetch.isEmpty {
            let fetched = Self.fetchCollections(for: idsToFetch)
            lock.lock()
            for (id, entry) in fetched where trackedAlbumIds.contains(id) {
                trackedCollections[id] = entry
            }
            lock.unlock()
        }

        if needsRegister {
            PHPhotoLibrary.shared().register(self)
            Self.logger.info("Registered linked-album PhotoKit observer (albums=\(albumIds.count, privacy: .public))")
        }
    }

    func stop() {
        let shouldUnregister: Bool
        lock.lock()
        shouldUnregister = isRegistered
        isRegistered = false
        trackedAlbumIds.removeAll()
        trackedCollections.removeAll()
        lock.unlock()

        if shouldUnregister {
            PHPhotoLibrary.shared().unregisterChangeObserver(self)
            Self.logger.info("Unregistered linked-album PhotoKit observer")
        }
    }

    func photoLibraryDidChange(_ changeInstance: PHChange) {
        guard PhotoKitSyncBridge.authorizationState().allowsAutomaticSync else {
            stop()
            return
        }

        var changedIds = Set<String>()
        let missingIds: [String]

        lock.lock()
        guard isRegistered, !trackedAlbumIds.isEmpty else {
            lock.unlock()
            return
        }
        for (albumId, var entry) in trackedCollections {
            var albumChanged = false
            if let assetDetails = changeInstance.changeDetails(for: entry.assets) {
                entry.assets = assetDetails.fetchResultAfterChanges
                if !assetDetails.hasIncrementalChanges
                    || !assetDetails.insertedObjects.isEmpty
                    || !assetDetails.removedObjects.isEmpty
                    || !assetDetails.changedObjects.isEmpty {
                    albumChanged = true
                }
            }
            if let collectionDetails = changeInstance.changeDetails(for: entry.collection) {
                if let updated = collectionDetails.objectAfterChanges {
                    entry.collection = updated
                }
                if collectionDetails.objectWasDeleted || collectionDetails.assetContentChanged {
                    albumChanged = true
                }
            }
            trackedCollections[albumId] = entry
            if albumChanged {
                changedIds.insert(albumId)
            }
        }
        missingIds = trackedAlbumIds.filter { trackedCollections[$0] == nil }
        lock.unlock()

        if !missingIds.isEmpty {
            let newlyAccessible = Self.fetchCollections(for: missingIds)
            if !newlyAccessible.isEmpty {
                lock.lock()
                for (id, entry) in newlyAccessible where trackedAlbumIds.contains(id) {
                    trackedCollections[id] = entry
                    changedIds.insert(id)
                }
                lock.unlock()
            }
        }

        if !changedIds.isEmpty {
            Self.logger.info("Detected PhotoKit change in \(changedIds.count, privacy: .public) linked album(s)")
            onLinkedAlbumsChanged(changedIds)
        }
    }

    private static func fetchCollections(for ids: [String]) -> [String: TrackedCollection] {
        guard !ids.isEmpty else { return [:] }
        let collections = PHAssetCollection.fetchAssetCollections(withLocalIdentifiers: ids, options: nil)
        let imageOptions = PHFetchOptions()
        imageOptions.predicate = NSPredicate(format: "mediaType == %d", PHAssetMediaType.image.rawValue)

        var result: [String: TrackedCollection] = [:]
        result.reserveCapacity(collections.count)
        collections.enumerateObjects { collection, _, _ in
            let assets = PHAsset.fetchAssets(in: collection, options: imageOptions)
            result[collection.localIdentifier] = TrackedCollection(collection: collection, assets: assets)
        }
        return result
    }
}
