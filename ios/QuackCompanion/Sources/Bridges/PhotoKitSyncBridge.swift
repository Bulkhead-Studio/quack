// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan
// SPDX-FileCopyrightText: 2026 Andrea Mattera

import BackgroundTasks
import Foundation
import ImageIO
import os
import Photos
import PhotosUI
import QuackKit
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
}

private enum CollectionScanResult: Sendable {
    case accessible(assets: [PhotoAssetMetadata], allowDeletions: Bool)
    case unavailable(reason: String)
}

private struct UncheckedSendableBGTask: @unchecked Sendable {
    let task: BGProcessingTask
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

    public init() {
        let config = URLSessionConfiguration.default
        config.timeoutIntervalForRequest = 30
        config.timeoutIntervalForResource = 120
        config.waitsForConnectivity = false
        self.session = URLSession(configuration: config)
    }

    // MARK: - Background Sync Registration & Scheduling

    @discardableResult
    public nonisolated static func registerBackgroundSync() -> Bool {
        let registered = BGTaskScheduler.shared.register(
            forTaskWithIdentifier: backgroundTaskIdentifier,
            using: nil
        ) { task in
            guard let processingTask = task as? BGProcessingTask else {
                task.setTaskCompleted(success: false)
                return
            }
            handleBackgroundSyncTask(processingTask)
        }
        if !registered {
            logger.error("Failed to register BGProcessingTask '\(backgroundTaskIdentifier, privacy: .public)'")
        }
        return registered
    }

    @discardableResult
    public nonisolated static func scheduleBackgroundSync() -> Bool {
        let request = BGProcessingTaskRequest(identifier: backgroundTaskIdentifier)
        request.requiresNetworkConnectivity = true
        request.requiresExternalPower = true
        request.earliestBeginDate = Date(timeIntervalSinceNow: 4 * 60 * 60)
        do {
            try BGTaskScheduler.shared.submit(request)
            return true
        } catch {
            logger.error("Failed to schedule photo background sync '\(backgroundTaskIdentifier, privacy: .public)': \(error.localizedDescription, privacy: .public)")
            return false
        }
    }

    private nonisolated static func handleBackgroundSyncTask(_ task: BGProcessingTask) {
        _ = scheduleBackgroundSync()
        let wrappedTask = UncheckedSendableBGTask(task: task)

        let syncTask = Task {
            let jobs: [(unit: SavedUnit, baseURL: URL, token: String)] = await MainActor.run {
                let store = UnitStore()
                return store.savedUnits.compactMap { unit in
                    guard !unit.linkedAlbums.isEmpty,
                          let token = store.token(for: unit.id),
                          let url = unit.remoteURL ?? unit.lastKnownEndpointURL else {
                        return nil
                    }
                    return (unit, url, token)
                }
            }

            guard !jobs.isEmpty else {
                wrappedTask.task.setTaskCompleted(success: true)
                return
            }

            var allSucceeded = true
            for job in jobs {
                if Task.isCancelled {
                    allSucceeded = false
                    break
                }
                for album in job.unit.linkedAlbums {
                    if Task.isCancelled {
                        allSucceeded = false
                        break
                    }
                    do {
                        let summary = try await PhotoKitSyncBridge.shared.syncAlbum(
                            album,
                            baseURL: job.baseURL,
                            bearerToken: job.token,
                            progressHandler: { _ in }
                        )
                        if summary.failed == 0 {
                            await MainActor.run {
                                let store = UnitStore()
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

    // MARK: - Album Discovery (PHPhotoLibrary)

    public func requestAuthorizationAndListAlbums() async throws -> [PhotoAlbumInfo] {
        let status = await PHPhotoLibrary.requestAuthorization(for: .readWrite)
        guard status == .authorized || status == .limited else {
            throw PhotoSyncError.photoLibraryDenied
        }
        return fetchAvailableAlbums()
    }

    private func fetchAvailableAlbums() -> [PhotoAlbumInfo] {
        var collected: [PhotoAlbumInfo] = []
        var seenIds = Set<String>()

        let imageFetchOptions = PHFetchOptions()
        imageFetchOptions.predicate = NSPredicate(format: "mediaType == %d", PHAssetMediaType.image.rawValue)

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
                let assets = PHAsset.fetchAssets(in: collection, options: imageFetchOptions)
                guard assets.count > 0 else { return }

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
                        assetCount: assets.count
                    )
                )
            }
        }

        let smartAlbums = PHAssetCollection.fetchAssetCollections(with: .smartAlbum, subtype: .any, options: nil)
        appendCollections(
            smartAlbums,
            categoryOverride: nil,
            allowedSubtypes: [
                .smartAlbumFavorites,
                .smartAlbumUserLibrary,
                .smartAlbumRecentlyAdded,
                .smartAlbumDepthEffect,
                .smartAlbumLivePhotos,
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
                try await uploadJPEG(
                    prepared.jpegData,
                    assetId: prepared.assetId,
                    takenAt: prepared.takenAt,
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

    public func syncAlbum(
        _ album: LinkedAlbum,
        baseURL: URL,
        bearerToken: String,
        progressHandler: @escaping @Sendable (SyncProgress) -> Void
    ) async throws -> SyncSummary {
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

        let localById = Dictionary(uniqueKeysWithValues: localAssets.map { ($0.localIdentifier, $0) })

        let remoteAssetIds = try await fetchSyncedAssetIds(
            albumSlug: album.slug,
            baseURL: baseURL,
            bearerToken: bearerToken
        )

        let plan = PhotoDeltaPlan.compute(
            localAssetIds: localAssets.map(\.localIdentifier),
            remoteAssetIds: remoteAssetIds,
            allowDeletions: allowDeletions
        )

        let totalWork = plan.totalOperations
        var processed = 0
        var uploadedCount = 0
        var deletedCount = 0
        var failedCount = 0

        for assetId in plan.assetIdsToUpload {
            if Task.isCancelled { break }
            guard let asset = localById[assetId] else { continue }
            processed += 1
            progressHandler(
                SyncProgress(
                    albumSlug: album.slug,
                    albumLabel: album.label,
                    phase: "uploading",
                    current: processed,
                    total: totalWork,
                    uploaded: uploadedCount,
                    deleted: deletedCount,
                    failed: failedCount,
                    message: "Syncing \(album.label) (\(processed)/\(max(totalWork, 1)))…"
                )
            )
            do {
                let jpegData = try await loadDownscaledJPEG(forAssetId: asset.localIdentifier)
                try await uploadJPEG(
                    jpegData,
                    assetId: asset.localIdentifier,
                    takenAt: asset.creationDate,
                    albumSlug: album.slug,
                    albumLabel: album.label,
                    baseURL: baseURL,
                    bearerToken: bearerToken
                )
                uploadedCount += 1
            } catch PhotoSyncError.unauthorized {
                throw PhotoSyncError.unauthorized
            } catch is CancellationError {
                throw CancellationError()
            } catch {
                failedCount += 1
            }
        }

        for staleId in plan.assetIdsToDelete {
            if Task.isCancelled { break }
            processed += 1
            progressHandler(
                SyncProgress(
                    albumSlug: album.slug,
                    albumLabel: album.label,
                    phase: "deleting",
                    current: processed,
                    total: totalWork,
                    uploaded: uploadedCount,
                    deleted: deletedCount,
                    failed: failedCount,
                    message: "Removing deleted photos from \(album.label)…"
                )
            )
            do {
                try await deleteRemoteAsset(
                    assetId: staleId,
                    albumSlug: album.slug,
                    baseURL: baseURL,
                    bearerToken: bearerToken
                )
                deletedCount += 1
            } catch PhotoSyncError.unauthorized {
                throw PhotoSyncError.unauthorized
            } catch is CancellationError {
                throw CancellationError()
            } catch {
                failedCount += 1
            }
        }

        progressHandler(
            SyncProgress(
                albumSlug: album.slug,
                albumLabel: album.label,
                phase: "done",
                current: totalWork,
                total: totalWork,
                uploaded: uploadedCount,
                deleted: deletedCount,
                failed: failedCount,
                message: failedCount > 0
                    ? "\(album.label): \(uploadedCount) synced, \(failedCount) failed."
                    : "\(album.label) up to date."
            )
        )

        return SyncSummary(
            albumSlug: album.slug,
            albumLabel: album.label,
            uploaded: uploadedCount,
            deleted: deletedCount,
            failed: failedCount,
            totalInAlbum: localAssets.count
        )
    }

    // MARK: - HTTP Sync API

    private func fetchSyncedAssetIds(
        albumSlug: String,
        baseURL: URL,
        bearerToken: String
    ) async throws -> Set<String> {
        do {
            let manifest = try await QuackAPIClient.shared.fetchSyncedManifest(
                baseURL: baseURL,
                bearerToken: bearerToken,
                albumSlug: albumSlug
            )
            return Set(manifest.assets.map(\.assetId))
        } catch QuackAPIError.unauthorized {
            throw PhotoSyncError.unauthorized
        }
    }

    private func uploadJPEG(
        _ jpegData: Data,
        assetId: String,
        takenAt: Date?,
        albumSlug: String,
        albumLabel: String,
        baseURL: URL,
        bearerToken: String
    ) async throws {
        let url = baseURL.appendingPathComponent("api/photos/upload")
        var request = URLRequest(url: url)
        request.httpMethod = "POST"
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

    private func deleteRemoteAsset(
        assetId: String,
        albumSlug: String,
        baseURL: URL,
        bearerToken: String
    ) async throws {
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
        guard let url = components.url else {
            throw PhotoSyncError.invalidEndpoint
        }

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

    // MARK: - Memory-Safe ImageIO Downscaling (Strict Zero-GPS / Zero-Network-Geocode)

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
                    creationDate: asset.creationDate
                )
            )
        }
        // Only perform remote deletions when the app has full Photo Library authorization;
        // `.limited` partial access must never delete unselected photos from the display.
        return .accessible(assets: list, allowDeletions: authStatus == .authorized)
    }

    private func loadDownscaledJPEG(forAssetId assetId: String) async throws -> Data {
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

        guard let source = CGImageSourceCreateWithData(imageData as CFData, nil),
              let jpeg = Self.downscaleImageSourceToJPEG(source) else {
            throw PhotoSyncError.invalidResponse
        }
        return jpeg
    }

    private struct PreparedPickerUpload: Sendable {
        let assetId: String
        let jpegData: Data
        let takenAt: Date?
    }

    private func prepareJPEGFromPickerResult(_ result: PHPickerResult) async throws -> PreparedPickerUpload {
        let assetIdentifier = result.assetIdentifier
        var assetMetadata: PhotoAssetMetadata?
        if let assetIdentifier,
           let phAsset = PHAsset.fetchAssets(withLocalIdentifiers: [assetIdentifier], options: nil).firstObject {
            assetMetadata = PhotoAssetMetadata(
                localIdentifier: phAsset.localIdentifier,
                creationDate: phAsset.creationDate
            )
        }

        let provider = result.itemProvider
        let typeIdentifier = UTType.image.identifier

        let downscaled: (data: Data, exifDate: Date?) = try await withCheckedThrowingContinuation { continuation in
            let once = OnceFlag()
            _ = provider.loadFileRepresentation(forTypeIdentifier: typeIdentifier) { url, error in
                if let error {
                    if once.tryTrigger() { continuation.resume(throwing: error) }
                    return
                }
                guard let url,
                      let source = CGImageSourceCreateWithURL(url as CFURL, nil),
                      let jpeg = Self.downscaleImageSourceToJPEG(source) else {
                    if once.tryTrigger() { continuation.resume(throwing: PhotoSyncError.invalidResponse) }
                    return
                }
                let exifDate = Self.extractExifDate(from: source)
                if once.tryTrigger() { continuation.resume(returning: (jpeg, exifDate)) }
            }
        }

        let stableId = assetMetadata?.localIdentifier ?? "picker-\(UUID().uuidString.lowercased())"
        let takenAt = assetMetadata?.creationDate ?? downscaled.exifDate ?? Date()

        return PreparedPickerUpload(
            assetId: stableId,
            jpegData: downscaled.data,
            takenAt: takenAt
        )
    }

    private nonisolated static func downscaleImageSourceToJPEG(_ source: CGImageSource) -> Data? {
        let thumbnailOptions: [CFString: Any] = [
            kCGImageSourceCreateThumbnailFromImageAlways: true,
            kCGImageSourceThumbnailMaxPixelSize: maxLongEdgePixels,
            kCGImageSourceCreateThumbnailWithTransform: true,
            kCGImageSourceShouldCacheImmediately: true
        ]
        guard let cgImage = CGImageSourceCreateThumbnailAtIndex(source, 0, thumbnailOptions as CFDictionary) else {
            return nil
        }

        let output = NSMutableData()
        guard let destination = CGImageDestinationCreateWithData(
            output as CFMutableData,
            UTType.jpeg.identifier as CFString,
            1,
            nil
        ) else {
            return nil
        }

        // Write only pixels + JPEG quality so EXIF/GPS tags are stripped completely on iPhone.
        let destinationOptions: [CFString: Any] = [
            kCGImageDestinationLossyCompressionQuality: jpegQuality
        ]
        CGImageDestinationAddImage(destination, cgImage, destinationOptions as CFDictionary)
        guard CGImageDestinationFinalize(destination) else {
            return nil
        }
        return output as Data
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

    private func sanitizeHeader(_ value: String) -> String {
        value
            .replacingOccurrences(of: "\r", with: " ")
            .replacingOccurrences(of: "\n", with: " ")
            .replacingOccurrences(of: "\0", with: "")
            .trimmingCharacters(in: .whitespacesAndNewlines)
    }
}
