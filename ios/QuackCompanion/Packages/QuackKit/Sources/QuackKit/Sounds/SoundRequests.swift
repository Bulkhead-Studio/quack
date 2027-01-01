// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2027 Guy Dahan

import Foundation

public struct SoundRequest: Codable, Sendable, Identifiable, Equatable {
    public let id: String
    public let name: String
    public let more: Bool
    public let packID: String?
    public let hebrew: String?
    public let category: String?
    public let draftID: String?
    enum CodingKeys: String, CodingKey {
        case id, name, more, hebrew, category
        case packID = "pack_id", draftID = "draft_id"
    }

    public init(id: String, name: String, more: Bool = false, packID: String? = nil,
                hebrew: String? = nil, category: String? = nil, draftID: String? = nil) {
        self.id = id
        self.name = name
        self.more = more
        self.packID = packID
        self.hebrew = hebrew
        self.category = category
        self.draftID = draftID
    }

    public var key: String {
        name.lowercased().split(whereSeparator: { !$0.isLetter && !$0.isNumber }).joined(separator: "-")
    }

    public var suggestedCategory: String {
        if let category { return category }
        switch key {
        case "dragon", "unicorn", "alien", "wizard", "fairy", "monster", "spaceship", "dinosaur": return "fantasy"
        case "helicopter", "airplane", "plane", "jet", "car", "truck", "train", "steam-train": return "vehicles"
        case "rhinoceros", "rhino", "cat", "dog", "bird", "toucan", "whale": return "animals"
        case "wing-flaps", "flap-of-wings", "wingbeats", "rain", "ocean": return "nature"
        default: return "everyday"
        }
    }

    public var suggestedHebrew: String {
        if let hebrew, SoundDraft.validLabel(hebrew, hebrew: true) { return hebrew }
        if SoundDraft.validLabel(name, hebrew: true) { return name }
        return ["dragon": "דרקון", "unicorn": "חד קרן", "alien": "חייזר", "dinosaur": "דינוזאור",
                "wizard": "קוסם", "fairy": "פיה", "monster": "מפלצת", "spaceship": "חללית",
                "dog": "כלב", "cat": "חתול", "bird": "ציפור", "rain": "גשם", "ocean": "אוקיינוס",
                "helicopter": "מסוק", "plane": "מטוס", "airplane": "מטוס", "train": "רכבת",
                "whale": "לווייתן", "rhinoceros": "קרנף", "rhino": "קרנף", "toucan": "טוקן",
                "wing-flaps": "משק כנפיים", "flap-of-wings": "משק כנפיים", "wingbeats": "משק כנפיים"][key] ?? ""
    }
}

public struct SoundRequestGroup: Identifiable, Sendable {
    public let id: String
    public let request: SoundRequest
    public let rooms: [String: SoundRequest]

    public static func merge(_ inbox: [String: [SoundRequest]]) -> [Self] {
        var byName: [String: [String: SoundRequest]] = [:]
        for (room, rows) in inbox {
            for row in rows { byName[row.key, default: [:]][room] = row }
        }
        return byName.keys.sorted().compactMap { key in
            guard let rooms = byName[key] else { return nil }
            let rows = rooms.sorted { $0.key < $1.key }.map(\.value)
            guard let first = rows.first(where: \.more) ?? rows.first else { return nil }
            return .init(id: key, request: first, rooms: rooms)
        }
    }
}

public struct SoundPair: Codable, Sendable, Equatable {
    public var english: String
    public var hebrew: String
    public var subtype: Bool
    public var source: String
    public var imageSource: String
    public var audio: Data
    public var image: Data

    public init(english: String, hebrew: String, subtype: Bool = false, source: String = "import",
                imageSource: String = "import", audio: Data = Data(), image: Data = Data()) {
        self.english = english
        self.hebrew = hebrew
        self.subtype = subtype
        self.source = source
        self.imageSource = imageSource
        self.audio = audio
        self.image = image
    }

    enum CodingKeys: String, CodingKey {
        case english, hebrew, subtype, source, audio, image
        case imageSource = "image_source"
    }
}

public struct SoundPackage: Encodable, Sendable {
    public let requestID: String?
    public let draftID: String
    public let packID: String?
    public let name: String
    public let english: String
    public let hebrew: String
    public let category: String
    public let clips: [SoundPair]

    enum CodingKeys: String, CodingKey {
        case requestID = "request_id", draftID = "draft_id", packID = "pack_id"
        case name, english, hebrew, category, clips
    }
}

public struct SoundChoice: Codable, Identifiable, Sendable {
    public let id: UUID
    public var pair: SoundPair
    public var auditioned: Bool = false
    public var selected: Bool = false

    public init(pair: SoundPair) {
        self.id = UUID()
        self.pair = pair
    }
}

public struct SoundDraft: Identifiable, Codable, Sendable {
    public enum Phase: String, Codable, Sendable {
        case reserving, review, approved, declining
    }
    public enum Delivery: String, Codable, Sendable {
        case pending, installed, needsAttention
    }

    /// Keep only known, actionable outcomes. Never persist raw response text.
    public enum DeliveryIssue: String, Codable, Sendable {
        case duplicate, recording, picture, titles, storage, full, access, changed

        init?(_ error: Error) {
            guard let error = error as? QuackAPIError else { return nil }
            switch error {
            case .httpError(422, "duplicate_clip"): self = .duplicate
            case .httpError(422, "invalid_recording_source"), .httpError(422, "invalid_audio"):
                self = .recording
            case .httpError(422, "duplicate_photo"), .httpError(422, "invalid_photo"),
                 .httpError(422, "invalid_photo_source"):
                self = .picture
            case .httpError(422, "invalid_titles"): self = .titles
            case .httpError(422, "pack_full"): self = .full
            case .httpError(503, "storage_unavailable"): self = .storage
            case .ownerRequired, .unauthorized, .denied, .httpError(403, _): self = .access
            case .conflict: self = .changed
            default: return nil
            }
        }
    }
    public let id: String
    public let homeID: String
    public let request: SoundRequest
    public private(set) var origins: [String: SoundRequest]
    public var reserved: Set<String> = []
    public private(set) var phase: Phase = .reserving
    public private(set) var destinations: [String: Delivery] = [:]
    public private(set) var deliveryIssues: [String: DeliveryIssue] = [:]
    public private(set) var sourcingStarted = false
    public var english: String
    public var hebrew: String
    public var category: String
    public var choices: [SoundChoice] = []

    public init(homeID: String, group: SoundRequestGroup) {
        id = UUID().uuidString.lowercased()
        self.homeID = homeID
        request = group.request
        origins = group.rooms
        english = Self.validLabel(request.name, hebrew: false) ? request.name.capitalized : ""
        hebrew = request.suggestedHebrew
        category = request.suggestedCategory
    }

    public func displayName(hebrew preferred: Bool) -> String {
        if preferred && !hebrew.isEmpty { return hebrew }
        return english.isEmpty ? request.name : english
    }

    public static func validLabel(_ value: String, hebrew: Bool) -> Bool {
        !value.isEmpty && value.count <= 32 && value.split(separator: " ").count <= 4
            && value.split(separator: " ").joined(separator: " ") == value
            && value.contains(where: \.isLetter)
            && value.allSatisfy { character in
                if " -'’׳".contains(character) { return true }
                return hebrew ? ("א"..."ת").contains(character) : character.isASCII && character.isLetter
            }
    }

    public var canGenerate: Bool {
        category == "fantasy" && request.suggestedCategory == "fantasy"
    }

    // Once persisted this flag survives a crash. A failed or uncertain paid
    // operation may never turn into another provider request on resume.
    public mutating func beginSourcing() -> Bool {
        guard phase == .reserving, !sourcingStarted, !origins.isEmpty,
              reserved == Set(origins.keys) else { return false }
        phase = .review
        sourcingStarted = true
        return true
    }

    public var selectedPairs: [SoundPair] { choices.filter(\.selected).map(\.pair) }
    public var canApprove: Bool {
        guard phase == .review, Self.validLabel(english, hebrew: false),
              Self.validLabel(hebrew, hebrew: true) else { return false }
        let selected = choices.filter(\.selected)
        guard (2...3).contains(selected.count),
              Set(selected.map(\.pair.audio)).count == selected.count,
              Set(selected.map(\.pair.image)).count == selected.count else { return false }
        return selected.allSatisfy { item in
            let p = item.pair
            return item.auditioned && !p.audio.isEmpty && !p.image.isEmpty
                && Self.validLabel(p.english, hebrew: false) && Self.validLabel(p.hebrew, hebrew: true)
                && (p.source != "elevenlabs" || canGenerate)
        }
    }

    public var rejectedRooms: Set<String> {
        Set(destinations.compactMap { $0.value == .needsAttention ? $0.key : nil })
    }

    /// A parent can correct a rejected package without paying for another
    /// batch. The correction never changes an already installed room.
    mutating func reviewRejected() -> Bool {
        guard phase == .approved, !choices.isEmpty, !rejectedRooms.isEmpty,
              !destinations.values.contains(.pending) else { return false }
        origins = origins.filter { destinations[$0.key] == .needsAttention }
        phase = .review
        return true
    }

    public mutating func approve(rooms: Set<String>) -> Bool {
        guard canApprove, !rooms.isEmpty, Set(origins.keys).isSubset(of: rooms),
              destinations.isEmpty || rooms == rejectedRooms else { return false }
        choices.removeAll { !$0.selected }
        for room in rooms {
            destinations[room] = .pending
            deliveryIssues[room] = nil
        }
        phase = .approved
        return true
    }

    public func publication(room: String, home: String, owner: Bool) -> SoundPackage? {
        guard owner, phase == .approved, home == homeID, destinations[room] == .pending else { return nil }
        return SoundPackage(requestID: origins[room]?.id, draftID: id,
                            packID: origins[room]?.packID ?? (origins[room] == nil ? request.packID : nil),
                            name: request.name, english: english, hebrew: hebrew,
                            category: category, clips: selectedPairs)
    }

    /// A display that was offline during review may have its own request for
    /// the same sound. Attach that exact row to this already approved delivery.
    mutating func attach(_ row: SoundRequest, in room: String) -> Bool {
        guard phase == .approved, destinations[room] == .pending, origins[room] == nil,
              row.key == request.key, row.draftID == nil || row.draftID == id else { return false }
        origins[room] = row
        return true
    }

    public mutating func record(room: String, status: Delivery, issue: DeliveryIssue? = nil) {
        guard phase == .approved, destinations[room] != nil, destinations[room] != .installed else { return }
        destinations[room] = status
        deliveryIssues[room] = status == .installed ? nil : issue
        if destinations.values.allSatisfy({ $0 == .installed }) {
            // The receipt needs only the names and per-room result.
            choices.removeAll()
        }
    }

    public mutating func decline() {
        guard phase != .approved else { return }
        choices.removeAll()
        phase = .declining
    }
}
