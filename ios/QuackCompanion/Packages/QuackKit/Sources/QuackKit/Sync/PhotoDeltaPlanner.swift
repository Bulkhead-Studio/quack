// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Foundation

/// Pure deterministic photo album delta planner guaranteeing incremental uploads
/// and strict revocation (removing assets deleted from the user's Apple Photos album).
public struct PhotoDeltaPlan: Equatable, Sendable {
    public let assetIdsToUpload: [String]
    public let assetIdsToDelete: [String]

    public init(assetIdsToUpload: [String], assetIdsToDelete: [String]) {
        self.assetIdsToUpload = assetIdsToUpload
        self.assetIdsToDelete = assetIdsToDelete
    }

    public var totalOperations: Int {
        assetIdsToUpload.count + assetIdsToDelete.count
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
        return PhotoDeltaPlan(assetIdsToUpload: toUpload, assetIdsToDelete: toDelete)
    }
}
