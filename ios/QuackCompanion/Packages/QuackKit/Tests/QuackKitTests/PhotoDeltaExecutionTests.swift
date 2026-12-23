// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Foundation
import Testing
@testable import QuackKit

private let album = LinkedAlbum(id: "test-collection", slug: "family", label: "Family")

private func manifest(_ ids: [String], for target: LinkedAlbum = album) -> SyncedAssetsManifest {
    SyncedAssetsManifest(albumId: target.companionAlbumId, slug: target.slug, assets: ids.map {
        PhotoManifestEntry(assetId: $0, filename: "test.jpg", sha256: "test", uploadedAt: 1, focalSource: "vision_face")
    })
}

private actor Display {
    var ids: [String]
    var deleted: [String] = []
    var reads = 0

    init(_ ids: [String]) { self.ids = ids }

    func read() -> SyncedAssetsManifest {
        reads += 1
        return manifest(ids)
    }

    func remove(_ id: String) {
        deleted.append(id)
        ids.removeAll { $0 == id }
    }
}

@Suite("Linked album delta execution")
struct PhotoDeltaExecutionTests {
    private func pass(_ local: [String], _ remote: [String], limited: Bool = false) throws -> LinkedAlbumDelta {
        try LinkedAlbumDelta(album: album, localAssetIds: local, manifest: manifest(remote), allowDeletions: !limited)
    }

    @Test("Incomplete uploads keep old photos and retry only the missing IDs")
    func partialUploadAndRetry() async throws {
        let local = ["keep", "one", "two"]
        let first = try pass(local, ["keep", "old"])
        let display = Display(["keep", "old", "one"])
        let partial = try await first.finish(uploaded: 1, readManifest: { await display.read() }) { id, _ in
            await display.remove(id)
        }
        #expect(partial.failed == 1)
        #expect(partial.deleted == 0)
        #expect(await display.deleted == [])

        let retry = try pass(local, await display.ids)
        #expect(retry.plan.assetIdsToUpload == ["two"])
        let updated = Display(["keep", "old", "one", "two"])
        let complete = try await retry.finish(uploaded: 1, readManifest: { await updated.read() }) { id, _ in
            await updated.remove(id)
        }
        #expect(complete == SyncSummary(albumSlug: album.slug, albumLabel: album.label,
                                       uploaded: 1, deleted: 1, failed: 0, totalInAlbum: 3))
        #expect(await updated.ids == local)
        #expect(await updated.reads == 2)
    }

    @Test("Missing uploads or concurrent changes cannot authorize pruning", arguments: [["old"], ["old", "new", "other"]])
    func changedSnapshot(ids: [String]) async throws {
        let sync = try pass(["new"], ["old"])
        let display = Display(ids)
        await #expect(throws: QuackAPIError.self) {
            try await sync.finish(uploaded: 1, readManifest: { await display.read() }) { id, _ in
                await display.remove(id)
            }
        }
        #expect(await display.deleted == [])
    }

    @Test("Deletion must be visible on the display and the remaining IDs must match", arguments: [["keep", "old"], ["other"], []])
    func staleDeleteReceipt(ids: [String]) async throws {
        let sync = try pass(["keep"], ["keep", "old"])
        await #expect(throws: QuackAPIError.self) {
            try await sync.finish(uploaded: 0, readManifest: { manifest(ids) }) { _, _ in }
        }
    }

    @Test("Cancellation during any deletion prevents completion", arguments: [["a"], ["a", "b"]])
    func cancelledDeletion(ids: [String]) async throws {
        let sync = try pass([], ids)
        let display = Display(ids)
        let task = Task {
            try await sync.finish(uploaded: 0, readManifest: { await display.read() }) { id, _ in
                await display.remove(id)
                withUnsafeCurrentTask { $0?.cancel() }
            }
        }
        await #expect(throws: CancellationError.self) { try await task.value }
        #expect(await display.deleted == ["a"])
    }

    @Test("Limited access verifies visible photos and leaves other display photos alone")
    func limitedAccess() async throws {
        let sync = try pass(["visible"], ["hidden"], limited: true)
        let display = Display(["visible", "hidden"])
        let summary = try await sync.finish(uploaded: 1, readManifest: { await display.read() }) { id, _ in
            await display.remove(id)
        }
        #expect(summary.failed == 0)
        #expect(summary.totalInAlbum == 2)
        #expect(await display.deleted == [])
        await #expect(throws: QuackAPIError.self) {
            try await sync.finish(uploaded: 1, readManifest: { manifest(["hidden"]) }) { _, _ in }
        }
    }

    @Test("Recovery links keep existing photos even when Photos access is full")
    func recoveredAlbum() async throws {
        let recovered = LinkedAlbum(id: album.id, slug: album.slug, label: album.label, preserveExistingPhotos: true)
        let sync = try LinkedAlbumDelta(
            album: recovered, localAssetIds: ["new"], manifest: manifest(["old"]), allowDeletions: true
        )
        #expect(sync.plan.assetIdsToDelete.isEmpty)
        await #expect(throws: QuackAPIError.self) {
            try await sync.finish(uploaded: 1, readManifest: { manifest(["new"]) }) { _, _ in }
        }
        let changed = SyncedAssetsManifest(albumId: recovered.companionAlbumId, slug: recovered.slug,
                                             assets: ["old", "new"].map {
            PhotoManifestEntry(assetId: $0, filename: "test.jpg", sha256: "changed", uploadedAt: 1)
        })
        await #expect(throws: QuackAPIError.self) {
            try await sync.finish(uploaded: 1, readManifest: { changed }) { _, _ in }
        }
        let display = Display(["old", "new"])
        let summary = try await sync.finish(uploaded: 1, readManifest: { await display.read() }) { id, _ in
            await display.remove(id)
        }
        #expect(summary.failed == 0)
        #expect(summary.totalInAlbum == 2)
        #expect(await display.deleted == [])
        await #expect(throws: QuackAPIError.self) {
            try await sync.finish(uploaded: 1, readManifest: { manifest(["old"]) }) { _, _ in }
        }
    }

    @Test("No-op sync requires no extra requests")
    func upToDate() async throws {
        let sync = try pass(["a", "b"], ["b", "a"])
        let display = Display(["a", "b"])
        let summary = try await sync.finish(uploaded: 0, readManifest: { await display.read() }) { id, _ in
            await display.remove(id)
        }
        #expect(summary.failed == 0)
        #expect(summary.totalInAlbum == 2)
        #expect(await display.reads == 0)
        #expect(await display.deleted == [])
    }

    @Test("A manifest must identify the linked album and contain unique nonempty IDs")
    func invalidManifest() {
        for invalid in [
            SyncedAssetsManifest(albumId: "companion_other", slug: album.slug),
            SyncedAssetsManifest(albumId: album.companionAlbumId, slug: "other"),
            SyncedAssetsManifest(), manifest([""]), manifest(["a", "a"])
        ] {
            #expect(throws: QuackAPIError.self) {
                try LinkedAlbumDelta(album: album, localAssetIds: [], manifest: invalid, allowDeletions: true)
            }
        }
    }
}

extension PhotoDeltaExecutionTests {
    @Test("Only synced photos with coordinates and no caption need place updates")
    func missingPlaces() throws {
        let remote = try JSONDecoder().decode([PhotoManifestEntry].self, from: Data(#"""
        [
          {"asset_id":"located","filename":"1.jpg","sha256":"1","uploaded_at":1,"location_label":"  "},
          {"asset_id":"screen","filename":"2.jpg","sha256":"2","uploaded_at":2},
          {"asset_id":"done","filename":"3.jpg","sha256":"3","uploaded_at":3,"city":"Paris","country":"France","location_label":"Paris"},
          {"asset_id":"cityOnly","filename":"4.jpg","sha256":"4","uploaded_at":4,"city":"Kyoto"}
        ]
        """#.utf8))
        #expect(remote[2].city == "Paris" && remote[2].country == "France")
        #expect(remote.last?.city == "Kyoto" && remote.last?.locationLabel == nil)
        let plan = PhotoDeltaPlan.compute(localAssetIds: ["located", "located", "screen", "done", "cityOnly", "new"],
                                          remoteAssets: remote, assetIdsWithLocation: ["located", "done", "cityOnly", "new"])
        #expect(plan.assetIdsToBackfillLocation == ["located"])
        #expect(plan.assetIdsToUpload == ["new"])
        #expect(plan.totalOperations == 6)
    }

    @Test("Recovered links frame retained remote-only photos and preserve manual crops")
    func recoveredFocalBackfill() async throws {
        let recovered = LinkedAlbum(id: "source", slug: "family", label: "Family", preserveExistingPhotos: true)
        let original = SyncedAssetsManifest(albumId: recovered.companionAlbumId, slug: recovered.slug, assets: [
            .init(assetId: "local", filename: "a.jpg", sha256: "a", uploadedAt: 1),
            .init(assetId: "other", filename: "b.jpg", sha256: "b", uploadedAt: 1, focalSource: "saliency"),
            .init(assetId: "manual", filename: "c.jpg", sha256: "c", uploadedAt: 1, focalSource: "manual")
        ])
        let delta = try LinkedAlbumDelta(album: recovered, localAssetIds: ["local"], manifest: original,
                                         assetIdsWithLocation: ["local"], allowDeletions: true)
        #expect(delta.plan.assetIdsToBackfillFocal == ["local", "other"])
        #expect(delta.plan.assetIdsToDelete.isEmpty)
        let receipt = try await delta.finish(uploaded: 0, backfilledFocal: 2, backfilledLocation: 1,
                                             readManifest: { original }) { _, _ in Issue.record("Unexpected deletion") }
        #expect(receipt.backfilledFocal == 2 && receipt.backfilledLocation == 1)
        #expect(receipt.totalInAlbum == 3 && receipt.uploaded == 0)
    }
}
