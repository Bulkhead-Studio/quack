// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

import BackgroundTasks
import CoreLocation
import Foundation
import ImageIO
import Photos
import PhotosUI
import UniformTypeIdentifiers

enum PhotoSyncError: Error, LocalizedError {
    case photoLibraryDenied
    case missingConnectionInfo
    case invalidEndpoint
    case invalidResponse
    case serverError(statusCode: Int, message: String)

    var errorDescription: String? {
        switch self {
        case .photoLibraryDenied:
            return "Photo library permission is required to link an album."
        case .missingConnectionInfo:
            return "This display needs to be paired before syncing photos."
        case .invalidEndpoint:
            return "Unable to reach the Quack display URL."
        case .invalidResponse:
            return "Unexpected response from Quack display."
        case .serverError(let code, let message):
            return message.isEmpty ? "Upload failed (HTTP \(code))." : "Upload failed (HTTP \(code)): \(message)"
        }
    }
}

struct PickPhotosResult: Codable, Sendable {
    let uploaded: Int
    let failed: Int
    let total: Int
    let album: String
    let albumLabel: String
}

private struct PhotoAssetMetadata: Sendable {
    let localIdentifier: String
    let creationDate: Date?
    let latitude: Double?
    let longitude: Double?
}

private struct CoarseLocation: Sendable {
    let city: String?
    let country: String?
}

private actor GeocodeCache {
    private var cache: [String: CoarseLocation] = [:]

    func lookup(latitude: Double, longitude: Double) async -> CoarseLocation {
        // ~5 km grid key so we never leak exact coordinates or hammer CLGeocoder.
        let latBucket = Int((latitude / 0.05).rounded())
        let lonBucket = Int((longitude / 0.05).rounded())
        let key = "\(latBucket):\(lonBucket)"

        if let cached = cache[key] {
            return cached
        }

        let location = CLLocation(latitude: latitude, longitude: longitude)
        do {
            let placemarks = try await CLGeocoder().reverseGeocodeLocation(location)
            let first = placemarks.first
            let coarse = CoarseLocation(
                city: first?.locality ?? first?.subAdministrativeArea ?? first?.administrativeArea,
                country: first?.country
            )
            cache[key] = coarse
            return coarse
        } catch {
            let empty = CoarseLocation(city: nil, country: nil)
            cache[key] = empty
            return empty
        }
    }
}

actor PhotoKitSyncBridge {
    static let shared = PhotoKitSyncBridge()
    static let backgroundTaskIdentifier = "org.projectquack.companion.photosync"

    private static let maxLongEdgePixels = 1600
    private static let jpegQuality: CGFloat = 0.85

    private let geocodeCache = GeocodeCache()
    private let session: URLSession

    init() {
        let config = URLSessionConfiguration.default
        config.timeoutIntervalForRequest = 30
        config.timeoutIntervalForResource = 120
        config.waitsForConnectivity = false
        self.session = URLSession(configuration: config)
    }

    // MARK: - Background Sync Registration & Scheduling

    nonisolated static func registerBackgroundSync() {
        BGTaskScheduler.shared.register(
            forTaskWithIdentifier: backgroundTaskIdentifier,
            using: nil
        ) { task in
            guard let processingTask = task as? BGProcessingTask else {
                task.setTaskCompleted(success: false)
                return
            }
            handleBackgroundSyncTask(processingTask)
        }
    }

    nonisolated static func scheduleBackgroundSync() {
        let request = BGProcessingTaskRequest(identifier: backgroundTaskIdentifier)
        request.requiresNetworkConnectivity = true
        request.requiresExternalPower = true
        request.earliestBeginDate = Date(timeIntervalSinceNow: 4 * 60 * 60)
        try? BGTaskScheduler.shared.submit(request)
    }

    private nonisolated static func handleBackgroundSyncTask(_ task: BGProcessingTask) {
        scheduleBackgroundSync()

        let syncTask = Task {
            let jobs: [(unit: SavedUnit, baseURL: URL, token: String)] = await MainActor.run {
                let store = UnitStore()
                return store.savedUnits.compactMap { unit in
                    guard !unit.linkedAlbums.isEmpty,
                          let token = store.token(for: unit.id),
                          let url = unit.lastKnownEndpointURL ?? unit.remoteURL else {
                        return nil
                    }
                    return (unit, url, token)
                }
            }

            guard !jobs.isEmpty else {
                task.setTaskCompleted(success: true)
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
                        await MainActor.run {
                            let store = UnitStore()
                            store.updateAlbumSyncStats(
                                unitId: job.unit.id,
                                albumId: album.id,
                                syncedCount: summary.totalInAlbum
                            )
                        }
                    } catch {
                        allSucceeded = false
                    }
                }
            }

            task.setTaskCompleted(success: allSucceeded && !Task.isCancelled)
        }

        task.expirationHandler = {
            syncTask.cancel()
        }
    }

    // MARK: - Album Discovery (PHPhotoLibrary)

    func requestAuthorizationAndListAlbums() async throws -> [PhotoAlbumInfo] {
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

    func uploadPickedPhotos(
        _ results: [PHPickerResult],
        albumLabel: String,
        baseURL: URL,
        bearerToken: String,
        progressHandler: @escaping @Sendable (SyncProgress) -> Void
    ) async throws -> PickPhotosResult {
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
                    message: "Preparing photo \(index + 1) of \(total)..."
                )
            )

            do {
                let prepared = try await prepareJPEGFromPickerResult(result)
                try await uploadJPEG(
                    prepared.jpegData,
                    assetId: prepared.assetId,
                    takenAt: prepared.takenAt,
                    coarseLocation: prepared.location,
                    albumSlug: slug,
                    albumLabel: effectiveLabel,
                    baseURL: baseURL,
                    bearerToken: bearerToken
                )
                uploaded += 1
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
                message: "Uploaded \(uploaded) of \(total) photos."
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

    func syncAlbum(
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
                message: "Checking \(album.label)..."
            )
        )

        let localAssets = fetchImageMetadata(inCollectionId: album.id)
        let localIdSet = Set(localAssets.map(\.localIdentifier))

        let remoteAssetIds = try await fetchSyncedAssetIds(
            albumSlug: album.slug,
            baseURL: baseURL,
            bearerToken: bearerToken
        )

        let toUpload = localAssets.filter { !remoteAssetIds.contains($0.localIdentifier) }
        let toDelete = remoteAssetIds.filter { !localIdSet.contains($0) }.sorted()

        let totalWork = toUpload.count + toDelete.count
        var processed = 0
        var uploadedCount = 0
        var deletedCount = 0
        var failedCount = 0

        for asset in toUpload {
            if Task.isCancelled { break }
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
                    message: "Syncing \(album.label) (\(processed)/\(max(totalWork, 1)))..."
                )
            )

            do {
                let jpegData = try await loadDownscaledJPEG(forAssetId: asset.localIdentifier)
                let coarse: CoarseLocation?
                if let lat = asset.latitude, let lon = asset.longitude {
                    coarse = await geocodeCache.lookup(latitude: lat, longitude: lon)
                } else {
                    coarse = nil
                }

                try await uploadJPEG(
                    jpegData,
                    assetId: asset.localIdentifier,
                    takenAt: asset.creationDate,
                    coarseLocation: coarse,
                    albumSlug: album.slug,
                    albumLabel: album.label,
                    baseURL: baseURL,
                    bearerToken: bearerToken
                )
                uploadedCount += 1
            } catch {
                failedCount += 1
            }
        }

        for staleId in toDelete {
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
                    message: "Removing deleted photos from \(album.label)..."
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
                message: "\(album.label) up to date."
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
        guard var components = URLComponents(
            url: baseURL.appendingPathComponent("api/photos/synced"),
            resolvingAgainstBaseURL: false
        ) else {
            throw PhotoSyncError.invalidEndpoint
        }
        components.queryItems = [URLQueryItem(name: "album", value: albumSlug)]
        guard let url = components.url else {
            throw PhotoSyncError.invalidEndpoint
        }

        var request = URLRequest(url: url)
        request.httpMethod = "GET"
        request.setValue("Bearer \(bearerToken)", forHTTPHeaderField: "Authorization")
        request.setValue("ios-native", forHTTPHeaderField: "X-Quack-Client")

        let (data, response) = try await session.data(for: request)
        guard let http = response as? HTTPURLResponse else {
            throw PhotoSyncError.invalidResponse
        }
        guard (200..<300).contains(http.statusCode) else {
            let msg = String(data: data, encoding: .utf8) ?? ""
            throw PhotoSyncError.serverError(statusCode: http.statusCode, message: msg)
        }

        let decoder = JSONDecoder()
        if let decoded = try? decoder.decode(SyncedAssetsResponse.self, from: data) {
            return Set(decoded.resolvedAssetIds)
        }
        if let rawList = try? decoder.decode([String].self, from: data) {
            return Set(rawList)
        }
        return []
    }

    private func uploadJPEG(
        _ jpegData: Data,
        assetId: String,
        takenAt: Date?,
        coarseLocation: CoarseLocation?,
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
        request.setValue(sanitizeHeader(assetId), forHTTPHeaderField: "X-Quack-Asset-Id")

        if let takenAt {
            let epoch = Int(takenAt.timeIntervalSince1970)
            request.setValue(String(epoch), forHTTPHeaderField: "X-Quack-Taken-At")
        }
        if let city = coarseLocation?.city, !city.isEmpty {
            request.setValue(sanitizeHeader(city), forHTTPHeaderField: "X-Quack-City")
        }
        if let country = coarseLocation?.country, !country.isEmpty {
            request.setValue(sanitizeHeader(country), forHTTPHeaderField: "X-Quack-Country")
        }

        let (data, response) = try await session.data(for: request)
        guard let http = response as? HTTPURLResponse else {
            throw PhotoSyncError.invalidResponse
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
        guard (200..<300).contains(http.statusCode) || http.statusCode == 404 else {
            let msg = String(data: data, encoding: .utf8) ?? ""
            throw PhotoSyncError.serverError(statusCode: http.statusCode, message: msg)
        }
    }

    // MARK: - Memory-Safe ImageIO Downscaling

    private func fetchImageMetadata(inCollectionId collectionId: String) -> [PhotoAssetMetadata] {
        let collectionResult = PHAssetCollection.fetchAssetCollections(
            withLocalIdentifiers: [collectionId],
            options: nil
        )
        guard let collection = collectionResult.firstObject else {
            return []
        }

        let options = PHFetchOptions()
        options.predicate = NSPredicate(format: "mediaType == %d", PHAssetMediaType.image.rawValue)
        options.sortDescriptors = [NSSortDescriptor(key: "creationDate", ascending: false)]

        let assets = PHAsset.fetchAssets(in: collection, options: options)
        var list: [PhotoAssetMetadata] = []
        list.reserveCapacity(assets.count)
        assets.enumerateObjects { asset, _, _ in
            let coord = asset.location?.coordinate
            list.append(
                PhotoAssetMetadata(
                    localIdentifier: asset.localIdentifier,
                    creationDate: asset.creationDate,
                    latitude: coord?.latitude,
                    longitude: coord?.longitude
                )
            )
        }
        return list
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
                    if once.tryTrigger() {
                        continuation.resume(throwing: error)
                    }
                    return
                }
                if let cancelled = info?[PHImageCancelledKey] as? Bool, cancelled {
                    if once.tryTrigger() {
                        continuation.resume(throwing: CancellationError())
                    }
                    return
                }
                guard let data else {
                    if once.tryTrigger() {
                        continuation.resume(throwing: PhotoSyncError.invalidResponse)
                    }
                    return
                }
                if once.tryTrigger() {
                    continuation.resume(returning: data)
                }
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
        let location: CoarseLocation?
    }

    private func prepareJPEGFromPickerResult(_ result: PHPickerResult) async throws -> PreparedPickerUpload {
        let assetIdentifier = result.assetIdentifier
        var assetMetadata: PhotoAssetMetadata?
        if let assetIdentifier,
           let phAsset = PHAsset.fetchAssets(withLocalIdentifiers: [assetIdentifier], options: nil).firstObject {
            let coord = phAsset.location?.coordinate
            assetMetadata = PhotoAssetMetadata(
                localIdentifier: phAsset.localIdentifier,
                creationDate: phAsset.creationDate,
                latitude: coord?.latitude,
                longitude: coord?.longitude
            )
        }

        let provider = result.itemProvider
        let typeIdentifier = UTType.image.identifier

        let downscaled: (data: Data, exifDate: Date?) = try await withCheckedThrowingContinuation { continuation in
            let once = OnceFlag()

            _ = provider.loadFileRepresentation(forTypeIdentifier: typeIdentifier) { url, error in
                if let error {
                    if once.tryTrigger() {
                        continuation.resume(throwing: error)
                    }
                    return
                }
                guard let url,
                      let source = CGImageSourceCreateWithURL(url as CFURL, nil),
                      let jpeg = Self.downscaleImageSourceToJPEG(source) else {
                    if once.tryTrigger() {
                        continuation.resume(throwing: PhotoSyncError.invalidResponse)
                    }
                    return
                }
                let exifDate = Self.extractExifDate(from: source)
                if once.tryTrigger() {
                    continuation.resume(returning: (jpeg, exifDate))
                }
            }
        }

        let coarseLocation: CoarseLocation?
        if let lat = assetMetadata?.latitude, let lon = assetMetadata?.longitude {
            coarseLocation = await geocodeCache.lookup(latitude: lat, longitude: lon)
        } else {
            coarseLocation = nil
        }

        let stableId = assetMetadata?.localIdentifier ?? "picker-\(UUID().uuidString.lowercased())"
        let takenAt = assetMetadata?.creationDate ?? downscaled.exifDate ?? Date()

        return PreparedPickerUpload(
            assetId: stableId,
            jpegData: downscaled.data,
            takenAt: takenAt,
            location: coarseLocation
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

        // Write only pixel image + JPEG quality so sensitive EXIF/GPS tags are stripped.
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

private struct SyncedAssetsResponse: Decodable {
    let assets: [AssetEntry]?
    let ids: [String]?

    enum AssetEntry: Decodable {
        case string(String)
        case object(AssetObject)

        struct AssetObject: Decodable {
            let assetId: String?
            let id: String?

            enum CodingKeys: String, CodingKey {
                case assetId = "asset_id"
                case id
            }
        }

        init(from decoder: Decoder) throws {
            let container = try decoder.singleValueContainer()
            if let s = try? container.decode(String.self) {
                self = .string(s)
                return
            }
            let obj = try container.decode(AssetObject.self)
            self = .object(obj)
        }

        var identifier: String? {
            switch self {
            case .string(let s):
                return s.isEmpty ? nil : s
            case .object(let obj):
                if let assetId = obj.assetId, !assetId.isEmpty { return assetId }
                if let id = obj.id, !id.isEmpty { return id }
                return nil
            }
        }
    }

    var resolvedAssetIds: [String] {
        if let assets {
            return assets.compactMap(\.identifier)
        }
        return ids ?? []
    }
}
