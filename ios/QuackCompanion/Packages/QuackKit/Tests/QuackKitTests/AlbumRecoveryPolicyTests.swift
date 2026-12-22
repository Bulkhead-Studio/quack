// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Foundation
import Testing
@testable import QuackKit

struct AlbumRecoveryPolicyTests {
    @Test func additiveOnlySurvivesRestartAndLegacyLinksStillMirror() throws {
        let old = Data(#"{"id":"a","label":"A","slug":"a","syncedCount":2}"#.utf8)
        let legacy = try JSONDecoder().decode(LinkedAlbum.self, from: old)
        #expect(!legacy.preserveExistingPhotos)
        let restored = LinkedAlbum(id: "a", slug: "a", label: "A", preserveExistingPhotos: true)
        let saved = try JSONEncoder().encode(restored)
        #expect(try JSONDecoder().decode(LinkedAlbum.self, from: saved).preserveExistingPhotos)
    }
}

extension AlbumRecoveryPolicyTests {
    private var local: PhotoAlbumInfo { PhotoAlbumInfo(id: "collection", title: "Test", category: "Albums", assetCount: 12) }

    private func manifest(_ slug: String, _ ids: [String]) -> SyncedAssetsManifest {
        SyncedAssetsManifest(albumId: "companion_" + slug, slug: slug, assets: ids.map {
            PhotoManifestEntry(assetId: $0, filename: "test.jpg", sha256: "test", uploadedAt: 1)
        })
    }

    @Test func onlyUniqueDirectLinksWithStrongIdentityEvidence() throws {
        let slug = LinkedAlbum.makeSlug(label: local.title, identifier: local.id)
        let direct = AlbumSummary(id: "companion_" + slug, label: local.title, kind: "local_folder", photoCount: 10)
        let match = try #require(AlbumRecovery.candidate(display: direct, collections: [local]))
        #expect(match.preserveExistingPhotos)
        let mislabeled = AlbumSummary(id: direct.id, label: "Another album", kind: "local_folder")
        #expect(AlbumRecovery.candidate(display: mislabeled, collections: [local]) == nil)
        #expect(AlbumRecovery.candidate(display: direct, collections: [local, local]) == nil)
        let wrong = PhotoAlbumInfo(id: "different", title: local.title, category: "Albums", assetCount: 12)
        #expect(AlbumRecovery.candidate(display: direct, collections: [wrong]) == nil)
        for id in ["linked_" + slug, "companion_" + LinkedAlbum.makeSlug(label: local.title, identifier: "manual-picker")] {
            #expect(!AlbumRecovery.isDirect(AlbumSummary(id: id, label: local.title, kind: "local_folder", photoCount: 10)))
        }
        #expect(!AlbumRecovery.isDirect(AlbumSummary(id: direct.id, label: local.title, kind: "local_folder", enabled: false)))
        #expect(!AlbumRecovery.isDirect(AlbumSummary(id: direct.id, label: local.title, kind: "google_photos")))
        let ids = (0..<10).map(String.init)
        let photos = Set(ids + ["new"])
        #expect(AlbumRecovery.verifies(match, manifest: manifest(slug, ids), localIds: photos))
        #expect(AlbumRecovery.verifies(match, manifest: manifest(slug, ids), localIds: photos.subtracting(["1"])))
        for insufficient in [Set<String>(), ["1"], ["1", "2", "3"], photos.subtracting(["0", "1"])] {
            #expect(!AlbumRecovery.verifies(match, manifest: manifest(slug, ids), localIds: insufficient))
        }
        for bad in [manifest("wrong", ids), manifest(slug, []), manifest(slug, ["1", "2"]),
                    manifest(slug, ids + ["1"]), manifest(slug, ids + [""]),
                    SyncedAssetsManifest(assets: manifest(slug, ids).assets)] {
            #expect(!AlbumRecovery.verifies(match, manifest: bad, localIds: photos))
        }
    }
}

extension AlbumRecoveryPolicyTests {
    @Test func consumerCountsFilesWhileManifestCountsAssetIds() {
        let display = AlbumSummary(id: "companion_test", label: "Test", kind: "local_folder", photoCount: 2, cachedCount: 2)
        let receipt = SyncedAssetsManifest(albumId: display.id, slug: "test", assets: ["a", "b", "c"].map {
            let hash = $0 == "a" ? "first" : "second"
            return PhotoManifestEntry(assetId: $0, filename: hash + ".jpg", sha256: hash, uploadedAt: 1)
        })
        #expect(AlbumRecovery.consumerMatches(display, receipt: receipt))
        for cached in [0, 1, 2, -1, 3] {
            let indexed = AlbumSummary(id: display.id, label: "Test", kind: "local_folder",
                                       photoCount: 2, cachedCount: cached)
            #expect(AlbumRecovery.consumerMatches(indexed, receipt: receipt) == (0...2).contains(cached))
        }
        let failed = AlbumSummary(id: display.id, label: "Test", kind: "local_folder",
                                  photoCount: 2, cachedCount: 1, lastError: "Index unavailable")
        #expect(!AlbumRecovery.consumerMatches(failed, receipt: receipt))
        let stale = AlbumSummary(id: display.id, label: "Test", kind: "local_folder", photoCount: 3, cachedCount: 3)
        #expect(!AlbumRecovery.consumerMatches(stale, receipt: receipt))
    }
}
