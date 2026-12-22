// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Foundation

/// Evidence for one explicitly requested repair. A slug carries only a 24-bit
/// identifier suffix, so it can narrow the search but cannot establish a link.
public enum AlbumRecovery {
    public static func isDirect(_ album: AlbumSummary) -> Bool {
        guard album.kind == "local_folder", album.enabled,
              let slug = album.companionSlug, !slug.isEmpty else { return false }
        let pickerSuffix = LinkedAlbum.makeSlug(label: "", identifier: "manual-picker").suffix(7)
        return !slug.hasSuffix(pickerSuffix)
    }

    public static func candidate(display: AlbumSummary, collections: [PhotoAlbumInfo]) -> LinkedAlbum? {
        guard isDirect(display), let slug = display.companionSlug else { return nil }
        let matches = collections.filter { LinkedAlbum.makeSlug(label: $0.title, identifier: $0.id) == slug }
        guard matches.count == 1, let collection = matches.first, !collection.id.isEmpty,
              collection.title == display.label else { return nil }
        return LinkedAlbum(id: collection.id, slug: slug, label: collection.title, preserveExistingPhotos: true)
    }

    public static func verifies(_ link: LinkedAlbum, manifest: SyncedAssetsManifest, localIds: Set<String>) -> Bool {
        guard manifest.albumId == link.companionAlbumId, manifest.slug == link.slug else { return false }
        let ids = Set(manifest.assets.map(\.assetId))
        guard ids.count == manifest.assets.count, !ids.contains("") else { return false }
        // Require at least three distinct witnesses and 90% of the original set.
        let overlap = ids.intersection(localIds).count
        return overlap >= 3 && overlap * 10 >= ids.count * 9
    }

    public static func retains(_ original: SyncedAssetsManifest, in receipt: SyncedAssetsManifest) -> Bool {
        let hashes = Dictionary(receipt.assets.map { ($0.assetId, $0.sha256) }, uniquingKeysWith: { first, _ in first })
        return original.albumId == receipt.albumId && original.slug == receipt.slug &&
            hashes.count == receipt.assets.count &&
            original.assets.allSatisfy { !$0.sha256.isEmpty && hashes[$0.assetId] == $0.sha256 }
    }

    /// Multiple PhotoKit IDs can refer to one content-addressed JPEG on the display.
    public static func consumerMatches(_ source: AlbumSummary, receipt: SyncedAssetsManifest) -> Bool {
        var files: [String: String] = [:]
        for asset in receipt.assets {
            guard !asset.filename.isEmpty, !asset.sha256.isEmpty,
                  files[asset.filename].map({ $0 == asset.sha256 }) ?? true else { return false }
            files[asset.filename] = asset.sha256
        }
        // The display indexes every original but evicts cached derivatives to stay within budget.
        return source.id == receipt.albumId && source.photoCount == files.count &&
            (0...files.count).contains(source.cachedCount) && source.lastError?.isEmpty != false
    }

    public static func source(in state: CompanionStateResponse, unitId: String, albumId: String) -> AlbumSummary? {
        guard state.unit.unitId == unitId, !unitId.isEmpty, state.isOwner,
              state.screensaver.selectedAlbums.isEmpty || state.screensaver.selectedAlbums.contains(albumId)
        else { return nil }
        let matches = state.screensaver.albums.filter { $0.id == albumId }
        guard matches.count == 1, let source = matches.first, isDirect(source) else { return nil }
        return source
    }
}
