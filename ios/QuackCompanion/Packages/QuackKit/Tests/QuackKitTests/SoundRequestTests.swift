// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2027 Guy Dahan

import Foundation
import Testing
@testable import QuackKit

private actor OwnerAPI: SoundRequestAPI {
    private(set) var published: [String: [SoundPackage]] = [:]
    private(set) var paid = 0
    private(set) var deliveries: [String: Int] = [:]
    var failing = "192.0.2.2"
    private var rejecting = ""
    func rejectSecondRoom() { failing = ""; rejecting = "192.0.2.2" }
    private var rows: [SoundRequest] = [.init(id: "q1", name: "dragon")]
    private var late: [SoundRequest] = []
    private(set) var reservations: [String] = []
    func lateRequest() { late = [.init(id: "q2", name: "Dragon")] }

    func soundRequests(baseURL: URL, token: String) async throws -> [SoundRequest] {
        baseURL.host == "192.0.2.1" ? rows : late
    }

    func decideSoundRequest(baseURL: URL, token: String, request: String,
                            draft: String?, prepare: Bool) async throws {
        let first = baseURL.host == "192.0.2.1"
        guard let row = (first ? rows : late).first, row.id == request,
              row.draftID == nil || row.draftID == draft else { throw QuackAPIError.conflict("Closed") }
        if prepare { reservations.append(row.id) }
        let updated: [SoundRequest] = prepare ? [.init(id: request, name: "dragon", draftID: draft)] : []
        if first { rows = updated } else { late = updated }
    }

    func publishSounds(baseURL: URL, token: String, package: SoundPackage) async throws {
        let host = baseURL.host!
        deliveries[host, default: 0] += 1
        if host == failing { throw QuackAPIError.transport("offline") }
        if host == rejecting { throw QuackAPIError.httpError(statusCode: 422, message: "duplicate_clip") }
        published[host, default: []].append(package)
        if package.requestID == "q1" { rows = [] }
        if package.requestID == "q2" { late = [] }
    }

    func reconnect() { failing = ""; rejecting = "" }
    func failFirstEffect(_ request: URLRequest) throws -> Data {
        guard request.url?.host == "api.elevenlabs.io" else { return Data(#"{"results":[]}"#.utf8) }
        paid += 1
        #expect(request.httpMethod == "POST")
        #expect(request.value(forHTTPHeaderField: "Authorization") == nil)
        #expect(request.value(forHTTPHeaderField: "xi-api-key") == "test-only")
        let body = try JSONSerialization.jsonObject(with: request.httpBody!) as! [String: Any]
        #expect(body["duration_seconds"] as? Int == 4)
        #expect(body["model_id"] as? String == "eleven_text_to_sound_v3")
        #expect(!(body["text"] as! String).contains("Kitchen"))
        throw URLError(.userAuthenticationRequired)
    }
}

@Suite("Sound requests, private sourcing and quiet delivery")
@MainActor
struct SoundRequestTests {
    let rooms = [
        SoundRoom(id: "a", home: "home", name: "Kitchen", isOwner: true, baseURL: URL(string: "https://192.0.2.1"), token: "local-a"),
        SoundRoom(id: "b", home: "home", name: "Office", isOwner: true, baseURL: URL(string: "https://192.0.2.2"), token: "local-b")
    ]

    private func choice(_ n: UInt8) -> SoundChoice {
        var value = SoundChoice(pair: SoundPair(english: "Roar", hebrew: "שאגה", audio: Data([n]), image: Data([n + 10])))
        value.selected = true
        value.auditioned = true
        return value
    }

    @Test("Several rooms share one draft and only reviewed, distinct and bilingual pairs qualify")
    func review() throws {
        let groups = SoundRequestGroup.merge([
            "a": [.init(id: "1", name: "Dragon")], "b": [.init(id: "2", name: "dragon")]])
        #expect(groups.count == 1)
        var draft = SoundDraft(homeID: "home", group: groups[0])
        let premature = draft.beginSourcing()
        #expect(!premature)
        draft.reserved = ["a","b"]
        let reserved = draft.beginSourcing()
        #expect(reserved)
        let repeated = draft.beginSourcing()
        #expect(!repeated)
        draft.choices = [choice(1)]
        #expect(!draft.canApprove)
        draft.choices.append(choice(1))
        #expect(!draft.canApprove)
        draft.choices[1] = choice(2)
        draft.choices[1].auditioned = false
        #expect(!draft.canApprove)
        draft.choices[1].auditioned = true
        draft.choices[1].pair.hebrew = "English"
        #expect(!draft.canApprove)
        draft.choices[1].pair.hebrew = "נהמה"
        #expect(draft.canApprove)
        let partial = draft.approve(rooms: ["a"])
        #expect(!partial)
        let complete = draft.approve(rooms: ["a","b"])
        #expect(complete)
        #expect(draft.publication(room: "a", home: "other", owner: true) == nil)
        #expect(draft.publication(room: "a", home: "home", owner: false) == nil)
        #expect(draft.publication(room: "c", home: "home", owner: true) == nil)
        let payload = try #require(draft.publication(room: "a", home: "home", owner: true))
        let json = try JSONSerialization.jsonObject(with: JSONEncoder().encode(payload)) as! [String: Any]
        #expect(json["request_id"] as? String == "1")
        #expect(json["draft_id"] as? String == draft.id)
        let pairs = try #require(json["clips"] as? [[String:Any]])
        #expect(pairs.count == 2)
        #expect(pairs[0]["image_source"] as? String == "import")
        #expect(pairs[0]["audio"] as? String == Data([1]).base64EncodedString())
    }

    @Test("Partial delivery survives a restart without sending previews or re-publishing the first room")
    func delivery() async throws {
        let dir = URL.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: dir) }
        let api = OwnerAPI()
        let vault = SoundDraftVault(directory: dir)
        let center = SoundRequestCenter(api: api, vault: vault)
        try await center.refresh(rooms)
        let group = try #require(center.pending(rooms: rooms).first)
        let draft = SoundDraft(homeID: "home", group: group)
        try await center.prepare(draft, rooms: rooms, source: .files)
        var review = try #require(center.drafts[draft.id])
        review.choices = [choice(1),choice(2),choice(3)]
        review.choices[2].selected = false
        try await center.saveEdits(review)
        try await center.resumeApproved(in: rooms[0])
        #expect(await api.published.isEmpty)
        try await center.approve(review, rooms: rooms)
        let saved = try #require(try await vault.load().first)
        #expect(saved.choices.count == 2)
        #expect(saved.destinations == ["a":.installed, "b":.pending])
        let again = SoundRequestCenter(api: api, vault: vault)
        await api.reconnect()
        let moved = SoundRoom(id: "b", home: "other", name: "Other", isOwner: true, baseURL: rooms[1].baseURL, token: "other")
        try await again.resumeApproved(in: moved)
        #expect(await api.published.count == 1)
        for room in rooms + rooms { try await again.resumeApproved(in: room) }
        let history = await api.published
        #expect(history["192.0.2.1"]?.count == 1)
        #expect(history["192.0.2.2"]?.count == 1)
        #expect(history["192.0.2.1"]?.first?.requestID == "q1")
        #expect(history["192.0.2.2"]?.first?.requestID == nil)
        #expect(history["192.0.2.2"]?.first?.clips.map(\.audio) == [Data([1]),Data([2])])
        #expect(await api.paid == 0)
        try await again.dismissReceipt(draft.id)
        #expect(try await vault.load().isEmpty)
    }

    @Test("A second room can reconnect with its own matching request and a revoked owner cannot publish")
    func lateRequest() async throws {
        let directory = URL.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let api = OwnerAPI()
        let vault = SoundDraftVault(directory: directory)
        let center = SoundRequestCenter(api: api, vault: vault)
        try await center.refresh(rooms)
        let group = try #require(center.pending(rooms: rooms).first)
        let draft = SoundDraft(homeID: "home", group: group)
        try await center.prepare(draft, rooms: rooms, source: .files)
        var review = try #require(center.drafts[draft.id])
        review.choices = [choice(1), choice(2)]
        try await center.approve(review, rooms: rooms)
        await api.lateRequest()
        await api.reconnect()
        let member = SoundRoom(id: "b", home: "home", name: "Office", isOwner: false,
                               baseURL: rooms[1].baseURL, token: "member")
        try await center.resumeApproved(in: member)
        #expect(member.token == nil)
        #expect(await api.published.count == 1)
        try await center.resumeApproved(in: rooms[1])
        let receipt = try #require(try await vault.load().first)
        #expect(receipt.destinations == ["a":.installed, "b":.installed])
        #expect(receipt.choices.isEmpty)
        #expect(await api.reservations == ["q1","q2"])
        #expect(await api.published["192.0.2.2"]?.first?.requestID == "q2")
        #expect(await api.published["192.0.2.2"]?.first?.draftID == draft.id)
        #expect(await api.paid == 0)
    }

    @Test("Polling cannot flood an unavailable room, and a manual reconnect sends only approved pairs")
    func pendingTransfers() async throws {
        let dir = URL.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: dir) }
        let api = OwnerAPI()
        let center = SoundRequestCenter(api: api, vault: SoundDraftVault(directory: dir))
        try await center.refresh(rooms)
        let initial = SoundDraft(homeID: "home", group: center.pending(rooms: rooms)[0])
        try await center.prepare(initial, rooms: rooms, source: .files)
        var review = try #require(center.drafts[initial.id])
        review.choices = [choice(1), choice(2)]
        try await center.approve(review, rooms: rooms)
        for _ in 0..<10 { try await center.resumeApproved(in: rooms[1]) }
        #expect(await api.deliveries == ["192.0.2.1": 1, "192.0.2.2": 2])
        await api.reconnect()
        try await center.deliver(initial.id, rooms: rooms)
        #expect(await api.deliveries == ["192.0.2.1": 1, "192.0.2.2": 3])
        #expect(center.drafts[initial.id]?.destinations == ["a": .installed, "b": .installed])
        #expect(await api.paid == 0)
    }

    @Test("Rejected pairs reopen only for the affected rooms and need a fresh approval")
    func correctRejected() async throws {
        let dir = URL.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: dir) }
        let api = OwnerAPI()
        await api.rejectSecondRoom()
        let vault = SoundDraftVault(directory: dir)
        let center = SoundRequestCenter(api: api, vault: vault)
        try await center.refresh(rooms)
        let initial = SoundDraft(homeID: "home", group: center.pending(rooms: rooms)[0])
        try await center.prepare(initial, rooms: rooms, source: .files)
        var original = try #require(center.drafts[initial.id])
        original.choices = [choice(1), choice(2)]
        try await center.approve(original, rooms: rooms)
        let rejected = try #require(center.drafts[initial.id])
        #expect(rejected.destinations == ["a":.installed, "b":.needsAttention])
        #expect(rejected.deliveryIssues == ["b": .duplicate])
        await api.reconnect()
        try await center.resumeApproved(in: rooms[1])
        #expect(await api.published.count == 1)
        var correction = try await center.reviewRejected(initial.id)
        #expect(correction.rejectedRooms == ["b"])
        #expect(correction.phase == .review)
        #expect(correction.choices.count == 2)
        let restart = SoundRequestCenter(api: api, vault: vault)
        try await restart.refresh(rooms)
        #expect(restart.drafts[initial.id]?.deliveryIssues == ["b": .duplicate])
        try await restart.resumeApproved(in: rooms[1])
        #expect(await api.published.count == 1)
        correction.choices[1] = choice(3)
        do {
            try await restart.approve(correction, rooms: rooms)
            Issue.record("Installed rooms may not be included in the correction")
        } catch SoundRequestCenter.Problem.invalid {}
        try await restart.approve(correction, rooms: [rooms[1]])
        let receipt = try #require(restart.drafts[initial.id])
        #expect(receipt.deliveryIssues.isEmpty)
        #expect(receipt.destinations == ["a":.installed, "b":.installed])
        #expect(receipt.choices.isEmpty)
        #expect(await api.published["192.0.2.1"]?.count == 1)
        #expect(await api.published["192.0.2.2"]?.first?.clips.last?.audio == Data([3]))
        #expect(await api.paid == 0)
    }

    @Test("A missing sound in Hebrew keeps its name while awaiting the English label")
    func names() throws {
        let group = try #require(SoundRequestGroup.merge(["a": [.init(id: "q", name: "צפרדע")]]).first)
        let draft = SoundDraft(homeID: "home", group: group)
        #expect(draft.english.isEmpty)
        #expect(draft.hebrew == "צפרדע")
        #expect(draft.displayName(hebrew: false) == "צפרדע")
        #expect(draft.displayName(hebrew: true) == "צפרדע")
    }

    @Test("Saving a stale decline cannot close a newer reservation")
    func declineAfterAnotherOwner() async throws {
        let directory = URL.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let api = OwnerAPI()
        let vault = SoundDraftVault(directory: directory)
        let center = SoundRequestCenter(api: api, vault: vault)
        try await center.refresh(rooms)
        let group = try #require(center.pending(rooms: rooms).first)
        let draft = SoundDraft(homeID: "home", group: group)
        try await api.decideSoundRequest(baseURL: rooms[0].baseURL!, token: "other",
                                          request: "q1", draft: "other-owner", prepare: true)
        try await center.decline(draft, rooms: rooms)
        #expect(try await vault.load().isEmpty)
        #expect(center.pending(rooms: rooms).first?.request.draftID == "other-owner")
        #expect(await api.published.isEmpty)
    }

    @Test("Explicit effects approval stops at the first failure and never retries on restart")
    func stopAfterFailure() async throws {
        let dir = URL.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: dir) }
        let api = OwnerAPI()
        let vault = SoundDraftVault(directory: dir)
        let sources = SoundSources { request, _ in try await api.failFirstEffect(request) }
        let center = SoundRequestCenter(api: api, vault: vault, sources: sources)
        try await center.refresh(rooms)
        let initial = SoundDraft(homeID: "home", group: center.pending(rooms: rooms)[0])
        #expect(SoundSources.estimatedCredits == 480)
        #expect(await api.paid == 0)
        do {
            try await center.prepare(initial, rooms: rooms, source: .effects("test-only"))
            Issue.record("Expected simulated provider refusal")
        } catch SoundSources.Failure.providerStopped {}
        #expect(await api.paid == 1)
        let persisted = try #require(try await vault.load().first)
        #expect(persisted.phase == .review && persisted.choices.isEmpty)
        let raw = String(decoding: try JSONEncoder().encode(persisted), as: UTF8.self)
        #expect(!raw.contains("test-only") && !raw.contains("local-a"))
        let again = SoundRequestCenter(api: api, vault: vault, sources: sources)
        try await again.resumeApproved(in: rooms[0])
        do {
            try await again.prepare(initial, rooms: rooms, source: .effects("test-only"))
            Issue.record("A persisted draft must never source again")
        } catch SoundRequestCenter.Problem.changed {}
        try await again.decline(persisted, rooms: rooms)
        #expect(await api.paid == 1)
        #expect(try await vault.load().isEmpty)
        #expect(await api.published.isEmpty)
    }

    @Test("Display errors give actionable reasons without saving service messages")
    func displayIssues() {
        let errors: [(QuackAPIError, SoundDraft.DeliveryIssue?)] = [
            (.httpError(statusCode: 503, message: "storage_unavailable"), .storage),
            (.httpError(statusCode: 422, message: "duplicate_photo"), .picture),
            (.httpError(statusCode: 422, message: "invalid_recording_source"), .recording),
            (.httpError(statusCode: 422, message: "invalid_titles"), .titles),
            (.httpError(statusCode: 422, message: "pack_full"), .full),
            (.httpError(statusCode: 422, message: "unrecognized error"), nil),
            (.unauthorized, .access), (.conflict("untrusted response"), .changed),
            (.transport("offline"), nil)
        ]
        for (error, expected) in errors {
            #expect(SoundDraft.DeliveryIssue(error) == expected)
        }
    }

    @Test("Real recording search rejects imitations, unrelated subjects, retired sources and private URLs")
    func search() async throws {
        let rows: [[String:Any]] = [
            ["id":"a", "title":"Helicopter hover", "url":"https://cdn.freesound.org/previews/1/123_4-hq.mp3"],
            ["id":"b", "title":"Helicopter synth", "url":"https://cdn.freesound.org/previews/1/222_3.mp3"],
            ["id":"c", "title":"Helicopter", "url":"https://192.0.2.1/previews/1/234.mp3"],
            ["id":"d", "title":"Helicopter", "url":"https://cdn.freesound.org/previews/1/413655.mp3"],
            ["id":"e", "title":"Jet departure", "url":"https://cdn.freesound.org/previews/1/125.mp3"],
            ["id":"f", "title":"Helicopter", "url":"https://cdn.freesound.org/previews/1/123_4-lq.mp3"]
        ]
        let data = try JSONSerialization.data(withJSONObject: ["results":rows.map {
            $0.merging(["source":"freesound","license":"cc0"]) { _, new in new }
        }])
        let search = SoundSources { request, _ in
            #expect(request.url?.host == "api.openverse.org")
            #expect(request.value(forHTTPHeaderField: "xi-api-key") == nil)
            return data
        }
        let results = try await search.find("helicopter", photos: false)
        #expect(results.map(\.1) == ["freesound:123"])
        let group = SoundRequestGroup.merge(["a":[.init(id:"r",name:"helicopter")]])[0]
        var draft = SoundDraft(homeID: "home", group: group)
        draft.category = "fantasy"
        #expect(!draft.canGenerate)
    }
}
