// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2027 Guy Dahan

import Foundation
import Observation

/// Ephemeral access to an already paired room. Never stored in a draft.
public struct SoundRoom: Sendable, Identifiable {
    public let id: String
    public let home: String
    public let name: String
    public let isOwner: Bool
    public let baseURL: URL?
    public let token: String?

    public init(id: String, home: String, name: String, isOwner: Bool, baseURL: URL?, token: String?) {
        self.id = id
        self.home = home
        self.name = name
        self.isOwner = isOwner
        self.baseURL = isOwner ? baseURL : nil
        self.token = isOwner ? token : nil
    }
}

@MainActor @Observable
public final class SoundRequestCenter {
    public enum Source { case recordings, effects(String), files }
    public enum Problem: Error { case disconnected, unavailable, changed, invalid, busy }

    private let api: (any SoundRequestAPI)?
    private let vault: SoundDraftVault
    private let sources: SoundSources
    private var loaded = false
    private var deliveries: [String: [SoundRoom]] = [:]
    private var nextAutomaticTransfer: [String: ContinuousClock.Instant] = [:]
    private var inbox: [String: [SoundRequest]] = [:]
    public private(set) var offline: Set<String> = []
    public private(set) var drafts: [String: SoundDraft] = [:]
    public private(set) var busy: Set<String> = []

    public init(api: (any SoundRequestAPI)?, vault: SoundDraftVault = .init(), sources: SoundSources = .init()) {
        self.api = api
        self.vault = vault
        self.sources = sources
    }

    public func pending(rooms: [SoundRoom]) -> [SoundRequestGroup] {
        let ids = Set(rooms.filter(\.isOwner).map(\.id))
        let known = Set(drafts.values.flatMap { $0.origins.values.map(\.id) })
        return SoundRequestGroup.merge(inbox.filter { ids.contains($0.key) }
            .mapValues { $0.filter { !known.contains($0.id) } })
    }

    public func visible(home: String, rooms: [SoundRoom]) -> [SoundDraft] {
        let ids = Set(rooms.filter { $0.isOwner && $0.home == home }.map(\.id))
        return drafts.values.filter { draft in
            draft.homeID == home && (!ids.isDisjoint(with: draft.origins.keys)
                                    || !ids.isDisjoint(with: draft.destinations.keys))
        }.sorted { $0.request.key < $1.request.key }
    }

    private func load() async throws {
        guard !loaded else { return }
        let records = try await vault.load()
        guard !loaded else { return }
        drafts = Dictionary(uniqueKeysWithValues: records.map { ($0.id, $0) })
        loaded = true
    }

    private func store(_ draft: SoundDraft) async throws {
        try await vault.save(draft)
        drafts[draft.id] = draft
    }

    public func refresh(_ rooms: [SoundRoom]) async throws {
        guard let api else { throw Problem.unavailable }
        try await load()
        for room in rooms {
            guard room.isOwner else {
                inbox.removeValue(forKey: room.id)
                continue
            }
            guard let url = room.baseURL, let token = room.token else { offline.insert(room.id); continue }
            do {
                inbox[room.id] = try await api.soundRequests(baseURL: url, token: token)
                offline.remove(room.id)
            } catch {
                offline.insert(room.id)
                if let error = error as? QuackAPIError, error == .ownerRequired || error == .unauthorized {
                    inbox.removeValue(forKey: room.id)
                }
            }
        }
    }

    public func prepare(_ initial: SoundDraft, rooms: [SoundRoom], source: Source) async throws {
        guard let api else { throw Problem.unavailable }
        try await load()
        var draft = drafts[initial.id] ?? initial
        let id = draft.id
        guard draft.phase == .reserving,
              draft.origins.allSatisfy({ $0.value.draftID == nil || $0.value.draftID == id }),
              !drafts.values.contains(where: {
                  $0.id != id && $0.homeID == draft.homeID && $0.request.key == draft.request.key && $0.phase != .approved
              }) else { throw Problem.changed }
        if case .effects(let key) = source {
            guard draft.canGenerate, !key.isEmpty, key.count <= 256, !key.contains(where: \.isWhitespace)
            else { throw Problem.invalid }
        }
        guard busy.insert(id).inserted else { throw Problem.busy }
        defer { busy.remove(id) }
        try await store(draft)
        for (unitID, request) in draft.origins.sorted(by: { $0.key < $1.key }) {
            guard let room = rooms.first(where: { $0.id == unitID && $0.home == draft.homeID }),
                  let url = room.baseURL, let token = room.token else { throw Problem.disconnected }
            try await api.decideSoundRequest(baseURL: url, token: token, request: request.id, draft: id, prepare: true)
            draft.reserved.insert(unitID)
            try await store(draft)
        }
        guard draft.beginSourcing() else { throw Problem.changed }
        // Persist this boundary BEFORE any external request. A restart can
        // resume review and delivery, never a charge or an unfinished search.
        try await store(draft)
        let key: String?
        switch source {
        case .effects(let value): key = value
        case .recordings: key = nil
        case .files: return
        }
        try await sources.prepare(draft, key: key) { [weak self] pair in
            guard let self else { throw CancellationError() }
            try await self.append(pair, draftID: id)
        }
    }

    private func append(_ pair: SoundPair, draftID: String) async throws {
        guard var value = drafts[draftID], value.phase == .review,
              value.choices.count < 3 else { throw Problem.changed }
        value.choices.append(.init(pair: pair))
        try await store(value)
    }

    public func saveEdits(_ draft: SoundDraft) async throws {
        guard !busy.contains(draft.id), draft.phase == .review,
              drafts[draft.id]?.phase == .review else { throw Problem.changed }
        try await store(draft)
    }

    public func decline(_ initial: SoundDraft, rooms: [SoundRoom]) async throws {
        guard let api else { throw Problem.unavailable }
        try await load()
        var draft = drafts[initial.id] ?? initial
        guard draft.phase != .approved, busy.insert(draft.id).inserted else { throw Problem.busy }
        defer { busy.remove(draft.id) }
        draft.decline()
        try await store(draft)
        for (unitID, request) in draft.origins {
            guard let room = rooms.first(where: { $0.id == unitID && $0.home == draft.homeID }),
                  let url = room.baseURL, let token = room.token else { throw Problem.disconnected }
            let current = try await api.soundRequests(baseURL: url, token: token)
            if let row = current.first(where: { $0.id == request.id }) {
                // Another phone may have taken over since this sheet opened.
                // Discard our copy without dismissing the newer reservation.
                guard row.draftID == draft.id || row.draftID == request.draftID else {
                    inbox[unitID] = current
                    continue
                }
                try await api.decideSoundRequest(baseURL: url, token: token, request: row.id,
                                                 draft: row.draftID, prepare: false)
            }
            inbox[unitID]?.removeAll { $0.id == request.id }
        }
        try await vault.remove(id: draft.id)
        drafts.removeValue(forKey: draft.id)
    }

    public func approve(_ edited: SoundDraft, rooms: [SoundRoom]) async throws {
        var draft = edited
        guard drafts[draft.id]?.phase == .review, !busy.contains(draft.id),
              rooms.allSatisfy({ $0.isOwner && $0.home == draft.homeID }),
              draft.approve(rooms: Set(rooms.map(\.id))) else { throw Problem.invalid }
        guard busy.insert(draft.id).inserted else { throw Problem.busy }
        do { try await store(draft) } catch { busy.remove(draft.id); throw error }
        busy.remove(draft.id)
        try await deliver(draft.id, rooms: rooms)
    }

    public func resumeApproved(in room: SoundRoom) async throws {
        guard api != nil, room.isOwner else { return }
        try await load()
        let waiting = drafts.values.filter { $0.homeID == room.home && $0.destinations[room.id] == .pending }
        guard !waiting.isEmpty, let url = room.baseURL, room.token != nil else { return }
        // The normal display poll can run several times a minute. A full or
        // unreachable device must not cause a multi-megabyte upload per poll.
        // An explicit "Check again" bypasses this automatic transfer delay.
        let key = room.id + ":" + (url.host ?? "")
        let now = ContinuousClock.now
        if let next = nextAutomaticTransfer[key], now < next { return }
        nextAutomaticTransfer[key] = now.advanced(by: .seconds(60))
        for draft in waiting { try await deliver(draft.id, rooms: [room]) }
    }

    public func deliver(_ id: String, rooms: [SoundRoom]) async throws {
        guard let api, var draft = drafts[id], draft.phase == .approved else { return }
        let eligible = rooms.filter { $0.isOwner && $0.home == draft.homeID && draft.destinations[$0.id] == .pending }
        guard !eligible.isEmpty else { return }
        // Reconnecting rooms can refresh concurrently. Serialize per draft,
        // without losing the second room or retrying the first in a loop.
        if deliveries[id] != nil {
            deliveries[id]?.append(contentsOf: eligible)
            return
        }
        guard busy.insert(id).inserted else { return }
        deliveries[id] = eligible
        defer { busy.remove(id); deliveries.removeValue(forKey: id) }
        var attempted = Set<String>()
        while let room = deliveries[id]?.popLast() {
            guard let url = room.baseURL, let token = room.token,
                  attempted.insert(room.id).inserted else { continue }
            do {
                if draft.origins[room.id] == nil {
                    let pending = try await api.soundRequests(baseURL: url, token: token)
                    if let row = pending.first(where: { $0.key == draft.request.key }) {
                        guard draft.attach(row, in: room.id) else { throw Problem.changed }
                        try await store(draft)
                    }
                }
                if let row = draft.origins[room.id], !draft.reserved.contains(room.id) {
                    try await api.decideSoundRequest(baseURL: url, token: token, request: row.id,
                                                     draft: draft.id, prepare: true)
                    draft.reserved.insert(room.id)
                    try await store(draft)
                }
                guard let package = draft.publication(room: room.id, home: room.home, owner: room.isOwner)
                else { continue }
                try await api.publishSounds(baseURL: url, token: token, package: package)
                draft.record(room: room.id, status: .installed)
                inbox[room.id]?.removeAll { $0.id == package.requestID }
            } catch let error as QuackAPIError where error.isRetryableDuringDevicePoll {
                let issue = SoundDraft.DeliveryIssue(error)
                guard issue != draft.deliveryIssues[room.id] else { continue }
                draft.record(room: room.id, status: .pending, issue: issue)
            } catch is CancellationError {
                return
            } catch {
                // A semantic rejection, revoked owner role or stale request
                // requires attention. Retrying it on every refresh is unsafe.
                draft.record(room: room.id, status: .needsAttention, issue: SoundDraft.DeliveryIssue(error))
            }
            try await store(draft)
        }
    }

    public func reviewRejected(_ id: String) async throws -> SoundDraft {
        guard var draft = drafts[id], draft.reviewRejected(), busy.insert(id).inserted else {
            throw Problem.changed
        }
        defer { busy.remove(id) }
        try await store(draft)
        return draft
    }

    public func dismissReceipt(_ id: String) async throws {
        guard let draft = drafts[id], draft.phase == .approved, !busy.contains(id),
              !draft.destinations.values.contains(.pending) else { throw Problem.busy }
        try await vault.remove(id: id)
        drafts.removeValue(forKey: id)
    }
}
