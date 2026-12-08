// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Foundation

/// Pure deterministic photo album delta planner guaranteeing incremental uploads,
/// idempotent metadata-only focal backfills, and strict revocation (removing assets deleted
/// from the user's Apple Photos album).
public struct PhotoDeltaPlan: Equatable, Sendable {
    public let assetIdsToUpload: [String]
    public let assetIdsToBackfillFocal: [String]
    public let assetIdsToDelete: [String]

    public init(
        assetIdsToUpload: [String],
        assetIdsToBackfillFocal: [String] = [],
        assetIdsToDelete: [String]
    ) {
        self.assetIdsToUpload = assetIdsToUpload
        self.assetIdsToBackfillFocal = assetIdsToBackfillFocal
        self.assetIdsToDelete = assetIdsToDelete
    }

    public var totalOperations: Int {
        assetIdsToUpload.count + assetIdsToBackfillFocal.count + assetIdsToDelete.count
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
        for id in localAssetIds where seenLocal.insert(id).inserted {
            if let existing = remoteById[id] {
                if !existing.hasAuthoritativeFocal {
                    toBackfill.append(id)
                }
            } else {
                toUpload.append(id)
            }
        }
        let toDelete = allowDeletions
            ? remoteById.keys.filter { !seenLocal.contains($0) }.sorted()
            : []
        return PhotoDeltaPlan(
            assetIdsToUpload: toUpload,
            assetIdsToBackfillFocal: toBackfill,
            assetIdsToDelete: toDelete
        )
    }
}
