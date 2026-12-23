// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Foundation

/// Pure deterministic photo album delta planner guaranteeing incremental uploads,
/// idempotent metadata-only focal backfills, and strict revocation (removing assets deleted
/// from the user's Apple Photos album).
public struct PhotoDeltaPlan: Equatable, Sendable {
    public let assetIdsToUpload: [String]
    public let assetIdsToBackfillFocal: [String]
    public let assetIdsToBackfillLocation: [String]
    public let assetIdsToDelete: [String]

    public init(
        assetIdsToUpload: [String],
        assetIdsToBackfillFocal: [String] = [],
        assetIdsToBackfillLocation: [String] = [],
        assetIdsToDelete: [String]
    ) {
        self.assetIdsToUpload = assetIdsToUpload
        self.assetIdsToBackfillFocal = assetIdsToBackfillFocal
        self.assetIdsToBackfillLocation = assetIdsToBackfillLocation
        self.assetIdsToDelete = assetIdsToDelete
    }

    public var totalOperations: Int {
        assetIdsToUpload.count + assetIdsToBackfillFocal.count + assetIdsToBackfillLocation.count + assetIdsToDelete.count
    }

    public var isUpToDate: Bool {
        totalOperations == 0
    }

    public static func compute(
        localAssetIds: [String],
        remoteAssetIds: Set<String>,
        allowDeletions: Bool = true
    ) -> PhotoDeltaPlan {
        var seenLocal = Set<String>()
        var toUpload: [String] = []
        for id in localAssetIds where seenLocal.insert(id).inserted {
            if !remoteAssetIds.contains(id) {
                toUpload.append(id)
            }
        }
        let toDelete = allowDeletions
            ? remoteAssetIds.filter { !seenLocal.contains($0) }.sorted()
            : []
        return PhotoDeltaPlan(
            assetIdsToUpload: toUpload,
            assetIdsToBackfillFocal: [],
            assetIdsToDelete: toDelete
        )
    }

    /// Manifest-aware delta plan: schedules new uploads, metadata-only Vision focal backfills for
    /// already-synced photos lacking authoritative focal metadata, and deletions.
    public static func compute(
        localAssetIds: [String],
        remoteAssets: [PhotoManifestEntry],
        assetIdsWithLocation: Set<String> = [],
        allowDeletions: Bool = true
    ) -> PhotoDeltaPlan {
        var remoteById: [String: PhotoManifestEntry] = [:]
        remoteById.reserveCapacity(remoteAssets.count)
        for entry in remoteAssets {
            remoteById[entry.assetId] = entry
        }

        var seenLocal = Set<String>()
        var toUpload: [String] = []
        var toBackfill: [String] = []
        var places: [String] = []
        for id in localAssetIds where seenLocal.insert(id).inserted {
            if let existing = remoteById[id] {
                let hasLocationMeta =
                    existing.locationLabel?.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty == false
                    || existing.city?.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty == false
                    || existing.country?.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty == false
                if assetIdsWithLocation.contains(id), !hasLocationMeta {
                    places.append(id)
                }
                if !existing.hasAuthoritativeFocal {
                    toBackfill.append(id)
                }
            } else {
                toUpload.append(id)
            }
        }
        // Retained remote-only photos can still be framed using display thumbnails.
        if !allowDeletions {
            for entry in remoteAssets where !seenLocal.contains(entry.assetId) && !entry.hasAuthoritativeFocal {
                toBackfill.append(entry.assetId)
            }
        }
        let toDelete = allowDeletions
            ? remoteById.keys.filter { !seenLocal.contains($0) }.sorted()
            : []
        return PhotoDeltaPlan(
            assetIdsToUpload: toUpload,
            assetIdsToBackfillFocal: toBackfill,
            assetIdsToBackfillLocation: places,
            assetIdsToDelete: toDelete
        )
    }
}

/// One PhotoKit scan paired with the display manifest used to plan its uploads.
/// Only confirmed replacements permit pruning. Limited scans and recovered links are additive.
public struct LinkedAlbumDelta: Sendable {
    public let plan: PhotoDeltaPlan
    private let album: LinkedAlbum
    private let localIds: Set<String>
    private let initialIds: Set<String>
    private let original: SyncedAssetsManifest
    private let allowDeletions: Bool

    public init(
        album: LinkedAlbum,
        localAssetIds: [String],
        manifest: SyncedAssetsManifest,
        assetIdsWithLocation: Set<String> = [],
        allowDeletions: Bool
    ) throws {
        self.album = album
        self.original = manifest
        self.localIds = Set(localAssetIds)
        self.initialIds = try Self.assetIds(in: manifest, for: album)
        self.allowDeletions = allowDeletions && !album.preserveExistingPhotos
        self.plan = PhotoDeltaPlan.compute(
            localAssetIds: localAssetIds, remoteAssets: manifest.assets,
            assetIdsWithLocation: assetIdsWithLocation, allowDeletions: self.allowDeletions
        )
    }

    private static func assetIds(in manifest: SyncedAssetsManifest, for album: LinkedAlbum) throws -> Set<String> {
        let ids = Set(manifest.assets.map(\.assetId))
        guard manifest.albumId == album.companionAlbumId, manifest.slug == album.slug,
              ids.count == manifest.assets.count, !ids.contains("") else {
            throw QuackAPIError.decodingFailed("invalid photo album manifest")
        }
        return ids
    }

    public func finish(
        uploaded: Int,
        backfilledFocal: Int = 0,
        backfilledLocation: Int = 0,
        readManifest: @Sendable () async throws -> SyncedAssetsManifest,
        delete: @Sendable (_ assetId: String, _ deleted: Int) async throws -> Void
    ) async throws -> SyncSummary {
        try Task.checkCancellation()
        var confirmed = initialIds
        if uploaded > 0 {
            let receipt = try await readManifest()
            guard !album.preserveExistingPhotos || AlbumRecovery.retains(original, in: receipt) else {
                throw QuackAPIError.conflict("Existing display photos changed during sync.")
            }
            confirmed = try Self.assetIds(in: receipt, for: album)
            try Task.checkCancellation()
        }
        let failed = plan.assetIdsToUpload.count - uploaded
        var deleted = 0
        if failed == 0 {
            let mismatch = QuackAPIError.conflict("The display's photos changed during sync. Try syncing again.")
            guard localIds.isSubset(of: confirmed),
                  !allowDeletions || confirmed.isSubset(of: initialIds.union(localIds)) else { throw mismatch }
            for id in plan.assetIdsToDelete where confirmed.contains(id) {
                try Task.checkCancellation()
                try await delete(id, deleted)
                try Task.checkCancellation()
                deleted += 1
            }
            if deleted > 0 {
                confirmed = try Self.assetIds(in: await readManifest(), for: album)
            }
            guard allowDeletions ? confirmed == localIds : localIds.isSubset(of: confirmed) else { throw mismatch }
        }
        try Task.checkCancellation()
        return SyncSummary(
            albumSlug: album.slug, albumLabel: album.label, uploaded: uploaded, deleted: deleted,
            failed: failed, totalInAlbum: confirmed.count,
            backfilledFocal: backfilledFocal, backfilledLocation: backfilledLocation
        )
    }
}
