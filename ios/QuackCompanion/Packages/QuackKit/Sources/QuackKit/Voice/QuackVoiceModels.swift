// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Foundation

/// Live lifecycle phase of the local on-device Quack voice harness.
public enum QuackVoicePhase: String, Codable, Hashable, Sendable {
    case idle
    case connecting
    case listening
    case thinking
    case speaking
    case error

    public var stageLabel: String {
        switch self {
        case .idle: "Ready"
        case .connecting: "Connecting"
        case .listening: "Listening"
        case .thinking: "Thinking"
        case .speaking: "Speaking"
        case .error: "Couldn’t connect"
        }
    }

    public var actionLabel: String {
        switch self {
        case .idle: "Start talking"
        case .connecting: "Cancel connection"
        case .listening: "Stop listening"
        case .thinking: "Stop request"
        case .speaking: "Interrupt"
        case .error: "Try again"
        }
    }

    public var isActive: Bool {
        switch self {
        case .connecting, .listening, .thinking, .speaking:
            return true
        case .idle, .error:
            return false
        }
    }
}

/// Paired home peer connection descriptor passed to Rust `quack_mobile_set_home_peer`.
public struct HomePeerConnection: Codable, Hashable, Sendable {
    public let unitId: String
    public let friendlyName: String
    public let baseURL: String
    public let bearerToken: String
    public let isLAN: Bool

    enum CodingKeys: String, CodingKey {
        case unitId = "unit_id"
        case friendlyName = "friendly_name"
        case baseURL = "base_url"
        case bearerToken = "bearer_token"
        case isLAN = "is_lan"
    }

    public init(
        unitId: String,
        friendlyName: String,
        baseURL: String,
        bearerToken: String,
        isLAN: Bool
    ) {
        self.unitId = unitId
        self.friendlyName = friendlyName
        self.baseURL = baseURL
        self.bearerToken = bearerToken
        self.isLAN = isLAN
    }
}

/// Zero-secret `HouseholdShared` snapshot returned by `GET /api/mobile/sync-bundle`.
public struct MobileSyncSnapshot: Codable, Hashable, Sendable {
    public let schemaVersion: Int
    public let unitId: String
    public let friendlyName: String
    public let room: String?
    public let uiLanguage: String
    public let spokenLanguages: [String]
    public let voiceName: String
    public let homeAssistantConnected: Bool
    public let homeEntities: [SyncedHomeEntitySummary]
    public let householdMemoryFacts: [String]
    public let activeTimers: [SyncedTimerItem]
    public let wakePhase: String
    public let syncedAtUnixMs: UInt64

    enum CodingKeys: String, CodingKey {
        case schemaVersion = "schema_version"
        case unitId = "unit_id"
        case friendlyName = "friendly_name"
        case room
        case uiLanguage = "ui_language"
        case spokenLanguages = "spoken_languages"
        case voiceName = "voice_name"
        case homeAssistantConnected = "home_assistant_connected"
        case homeEntities = "home_entities"
        case householdMemoryFacts = "household_memory_facts"
        case activeTimers = "active_timers"
        case wakePhase = "wake_phase"
        case syncedAtUnixMs = "synced_at_unix_ms"
    }

    public init(
        schemaVersion: Int = 1,
        unitId: String,
        friendlyName: String,
        room: String? = nil,
        uiLanguage: String = "en",
        spokenLanguages: [String] = ["en"],
        voiceName: String = "Kore",
        homeAssistantConnected: Bool = false,
        homeEntities: [SyncedHomeEntitySummary] = [],
        householdMemoryFacts: [String] = [],
        activeTimers: [SyncedTimerItem] = [],
        wakePhase: String = "idle",
        syncedAtUnixMs: UInt64 = 0
    ) {
        self.schemaVersion = schemaVersion
        self.unitId = unitId
        self.friendlyName = friendlyName
        self.room = room
        self.uiLanguage = uiLanguage
        self.spokenLanguages = spokenLanguages
        self.voiceName = voiceName
        self.homeAssistantConnected = homeAssistantConnected
        self.homeEntities = homeEntities
        self.householdMemoryFacts = householdMemoryFacts
        self.activeTimers = activeTimers
        self.wakePhase = wakePhase
        self.syncedAtUnixMs = syncedAtUnixMs
    }
}

public struct SyncedHomeEntitySummary: Codable, Hashable, Sendable, Identifiable {
    public let entityId: String
    public let friendlyName: String
    public let state: String
    public let areaName: String?

    public var id: String { entityId }

    enum CodingKeys: String, CodingKey {
        case entityId = "entity_id"
        case friendlyName = "friendly_name"
        case state
        case areaName = "area_name"
    }

    public init(entityId: String, friendlyName: String, state: String, areaName: String? = nil) {
        self.entityId = entityId
        self.friendlyName = friendlyName
        self.state = state
        self.areaName = areaName
    }
}

public struct SyncedTimerItem: Codable, Hashable, Sendable, Identifiable {
    public let id: String
    public let label: String
    public let remainingSecs: UInt64
    public let paused: Bool

    enum CodingKeys: String, CodingKey {
        case id, label, paused
        case remainingSecs = "remaining_secs"
    }

    public init(id: String, label: String, remainingSecs: UInt64, paused: Bool) {
        self.id = id
        self.label = label
        self.remainingSecs = remainingSecs
        self.paused = paused
    }
}

/// Live tool execution badge shown in the voice UI during and after a voice turn.
public struct VoiceToolBadge: Hashable, Sendable, Identifiable {
    public let id: String
    public let tool: String
    public var isCompleted: Bool
    public var succeeded: Bool
    public var timerID: String?
    public var timerEndDate: Date?
    public var timerLabel: String?
    public var undoPrompt: String?
    public var isUndoRequested = false
    public var isUndone: Bool

    public init(
        id: String,
        tool: String,
        isCompleted: Bool = false,
        succeeded: Bool = true,
        timerEndDate: Date? = nil,
        timerLabel: String? = nil,
        undoPrompt: String? = nil,
        isUndone: Bool = false
    ) {
        self.id = id
        self.tool = tool
        self.isCompleted = isCompleted
        self.succeeded = succeeded
        self.timerEndDate = timerEndDate
        self.timerLabel = timerLabel
        self.undoPrompt = undoPrompt
        self.isUndone = isUndone
    }

    public var displayLabel: String {
        if let timerLabel, !timerLabel.isEmpty {
            return timerLabel
        }
        return tool.replacingOccurrences(of: ".", with: " ").capitalized
    }

    /// A request such as "undo the last change" belongs to just one card.
    /// Check the live list at release as well as when drawing the action.
    public func canRequestUndo(in badges: [Self], at now: Date) -> Bool {
        guard isCompleted, succeeded, !isUndone, !isUndoRequested, let undoPrompt, !undoPrompt.isEmpty else { return false }
        if let timerEndDate, timerEndDate <= now { return false }
        let unnamedTimer = tool == "timer.set" && (timerLabel ?? "").isEmpty
        return badges.last { other in
            guard other.isCompleted && other.succeeded else { return false }
            if tool == "home.set" || tool == "home.control", other.tool == "home.scene" { return true }
            return unnamedTimer ? other.tool == tool : other.undoPrompt == undoPrompt
        } == self
    }

    /// A successful send only queues a request. The actual tool receipt identifies the timer.
    @discardableResult
    public mutating func confirmTimerCancellation(id: String) -> Bool {
        guard tool == "timer.set", !id.isEmpty, timerID == id, !isUndone else { return false }
        isUndoRequested = false
        isUndone = true
        timerEndDate = nil
        return true
    }

    /// Deterministic 1-tap undo instruction for reversible home, sound, media, and timer actions.
    public static func defaultUndoPrompt(for tool: String, timerLabel: String?) -> String? {
        switch tool {
        case "timer.set":
            if let timerLabel, !timerLabel.isEmpty {
                return "Cancel the \(timerLabel) timer."
            }
            return "Cancel the timer I just set."
        case "sounds.play", "ambient.start":
            return "Stop playing sounds."
        case "music.play", "youtube.play":
            return "Stop playback."
        case "home.set", "home.control":
            return "Undo the last smart home change you just made."
        default:
            return nil
        }
    }
}

/// Decoded lifecycle event emitted by the local Rust `quack-mobile-ffi` harness.
public enum QuackVoiceEngineEvent: Equatable, Sendable {
    case state(QuackVoicePhase)
    case inputCaption(String)
    case outputCaption(String)
    case toolCall(callId: String, tool: String)
    case toolResult(callId: String, tool: String, ok: Bool, timerSeconds: TimeInterval? = nil,
                    timerLabel: String? = nil, timerID: String? = nil)
    case bargeIn
    case turnComplete(closure: String)
    case error(String)

    public static func decode(fromJSONString raw: String) -> (turnID: UInt64, event: Self)? {
        guard let data = raw.data(using: .utf8),
              let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
              let turnID = (obj["turn_id"] as? NSNumber)?.uint64Value, turnID != 0,
              let kind = obj["type"] as? String,
              let event = Self.decode(kind, fields: obj) else {
            return nil
        }
        return (turnID, event)
    }

    private static func decode(_ kind: String, fields obj: [String: Any]) -> Self? {
        switch kind {
        case "state":
            guard let raw = obj["state"] as? String, let phase = QuackVoicePhase(rawValue: raw) else { return nil }
            return .state(phase)
        case "input_caption":
            guard let text = obj["text"] as? String, !text.isEmpty else { return nil }
            return .inputCaption(text)
        case "output_caption":
            guard let text = obj["text"] as? String, !text.isEmpty else { return nil }
            return .outputCaption(text)
        case "tool_call":
            let callId = (obj["call_id"] as? String) ?? UUID().uuidString
            let tool = (obj["tool"] as? String) ?? "tool"
            return .toolCall(callId: callId, tool: tool)
        case "tool_result":
            let callId = (obj["call_id"] as? String) ?? ""
            let tool = (obj["tool"] as? String) ?? "tool"
            let ok = (obj["ok"] as? Bool) ?? false
            var timerSecs: TimeInterval?
            var timerLabel: String?
            var timerID: String?
            if tool == "timer.set", ok, let output = obj["output"] as? [String: Any] {
                let timerObj = (output["timer"] as? [String: Any]) ?? output
                timerID = timerObj["id"] as? String
                if let secs = (timerObj["remaining_secs"] as? NSNumber)?.doubleValue
                    ?? (timerObj["duration_secs"] as? NSNumber)?.doubleValue
                    ?? (timerObj["seconds"] as? NSNumber)?.doubleValue,
                   secs > 0 {
                    timerSecs = secs
                }
                if let lbl = timerObj["label"] as? String, !lbl.isEmpty {
                    timerLabel = lbl
                }
            } else if tool == "timer.cancel", ok, let output = obj["output"] as? [String: Any],
                      let cancelled = output["cancelled"] as? [String: Any] {
                timerID = cancelled["id"] as? String
            }
            return .toolResult(callId: callId, tool: tool, ok: ok, timerSeconds: timerSecs,
                               timerLabel: timerLabel, timerID: timerID)
        case "barge_in":
            return .bargeIn
        case "turn_complete":
            return .turnComplete(closure: (obj["closure"] as? String) ?? "follow_up")
        case "error":
            return .error((obj["message"] as? String) ?? "Voice session error.")
        default:
            return nil
        }
    }
}

/// Start parameters for a local Gemini Live voice turn.
public struct VoiceTurnStartRequest: Sendable, Hashable {
    public let apiKey: String
    public let claimID: UUID
    public let peers: [HomePeerConnection]
    public let model: String?
    public let voice: String?
    public let trigger: String
    public let initialText: String?

    public init(
        apiKey: String,
        claimID: UUID,
        peers: [HomePeerConnection],
        model: String? = nil,
        voice: String? = nil,
        trigger: String = "tap",
        initialText: String? = nil
    ) {
        self.apiKey = apiKey
        self.claimID = claimID
        self.peers = peers.filter(\.isLAN)
        self.model = model
        self.voice = voice
        self.trigger = trigger
        self.initialText = initialText
    }
}

/// Protocol abstracting the local Rust `QuackMobileHandle` for deterministic SwiftPM testing.
public protocol QuackVoiceBackendProtocol: Sendable {
    func setEventHandler(_ handler: @escaping @Sendable (UInt64, QuackVoiceEngineEvent) -> Void)
    func setAudioOutputHandler(_ handler: @escaping @Sendable ([Int16]) -> Void)
    func startVoiceTurn(_ request: VoiceTurnStartRequest) async throws -> UInt64?
    func activateVoiceTurn(_ turnID: UInt64) throws
    func pushMicPCM16(_ samples: [Int16])
    func pushVideoJPEG(_ jpegData: Data) -> Bool
    func commitAudio()
    func sendTextTurn(_ text: String) async throws
    func interrupt()
    func stopVoiceTurn(_ turnID: UInt64)
    func setHomePeer(_ peer: HomePeerConnection?)
    func syncFromHome() async throws -> MobileSyncSnapshot
    func recentTracesJSON(limit: Int) async -> String
}

public extension QuackVoiceBackendProtocol {
    func pushVideoJPEG(_ jpegData: Data) -> Bool { false }
    func commitAudio() {}
}

/// Secure Keychain accessor for the user's standalone/direct Gemini API key on iOS.
public struct QuackVoiceKeyStore: Sendable {
    public static let geminiAccountKey = "quack.ios.gemini_api_key"
    private let tokenStore: any TokenStoreProtocol

    public init(tokenStore: any TokenStoreProtocol = KeychainTokenStore.shared) {
        self.tokenStore = tokenStore
    }

    public func loadGeminiAPIKey() -> String? {
        tokenStore.loadToken(for: Self.geminiAccountKey)?
            .trimmingCharacters(in: .whitespacesAndNewlines)
    }

    public var hasGeminiAPIKey: Bool {
        guard let key = loadGeminiAPIKey() else { return false }
        return !key.isEmpty
    }

    public func saveGeminiAPIKey(_ rawKey: String) throws {
        let cleaned = rawKey.trimmingCharacters(in: .whitespacesAndNewlines)
        if cleaned.isEmpty {
            tokenStore.deleteToken(for: Self.geminiAccountKey)
            return
        }
        try tokenStore.saveToken(cleaned, for: Self.geminiAccountKey)
    }

    public func clearGeminiAPIKey() {
        tokenStore.deleteToken(for: Self.geminiAccountKey)
    }
}

/// Open-source attribution metadata surfaced in the in-app Open Source Licenses view.
public struct OpenSourceAttributionItem: Hashable, Sendable, Identifiable {
    public let id: String
    public let name: String
    public let license: String
    public let authors: String
    public let role: String
    public let url: String

    public init(
        id: String,
        name: String,
        license: String,
        authors: String,
        role: String,
        url: String
    ) {
        self.id = id
        self.name = name
        self.license = license
        self.authors = authors
        self.role = role
        self.url = url
    }
}

public enum OpenSourceAttributionCatalog {
    public static let items: [OpenSourceAttributionItem] = [
        OpenSourceAttributionItem(
            id: "quack-ios-core",
            name: "Project Quack — Core Agent & iOS",
            license: "MIT",
            authors: "Guy Dahan",
            role: "Local Rust voice harness (quack-agent, quack-mobile-ffi) and native SwiftUI iOS app.",
            url: "https://github.com/Bulkhead-Studio/quack"
        ),
        OpenSourceAttributionItem(
            id: "home-companion",
            name: "m0s4ik/home-companion",
            license: "GPL-3.0-or-later",
            authors: "Andrea Mattera & contributors",
            role: "Original Linux appliance lineage that inspired Project Quack's ThinkSmart View display firmware (kept strictly in the GPL-3.0-or-later Linux appliance crates).",
            url: "https://github.com/m0s4ik/home-companion"
        ),
        OpenSourceAttributionItem(
            id: "thinksmart-view-debian",
            name: "thinksmart-view-debian",
            license: "Open Source",
            authors: "Andrea Mattera & ThinkSmart View community",
            role: "Debian 13 ARM64 board support for Lenovo ThinkSmart View home displays.",
            url: "https://github.com/m0s4ik/thinksmart-view-debian"
        ),
        OpenSourceAttributionItem(
            id: "slint",
            name: "Slint UI (Linux Appliance)",
            license: "GPL-3.0-only",
            authors: "SixtyFPS GmbH",
            role: "60 fps UI toolkit powering the GPL-3.0 Linux touchscreen display (not linked into the iOS binary).",
            url: "https://slint.dev"
        ),
        OpenSourceAttributionItem(
            id: "symphonia",
            name: "Symphonia",
            license: "MPL-2.0",
            authors: "Project Symphonia Developers",
            role: "Pure-Rust Ogg/Vorbis/Opus audio decoding inside quack-agent.",
            url: "https://github.com/pdeljanov/Symphonia"
        ),
        OpenSourceAttributionItem(
            id: "adk-rust",
            name: "adk-rust (adk-core, adk-tool, adk-plugin)",
            license: "Apache-2.0",
            authors: "adk-rust Contributors",
            role: "Modular tool schema and plugin execution framework powering QuackRuntime.",
            url: "https://crates.io/crates/adk-core"
        ),
        OpenSourceAttributionItem(
            id: "rust-net-crypto",
            name: "tokio, rustls, ring, reqwest, tokio-tungstenite, rusqlite",
            license: "MIT / Apache-2.0 / ISC / CDLA-Permissive-2.0",
            authors: "Rust OSS Community",
            role: "Async runtime, TLS 1.3 resumption, WebSockets, HTTP, and local SQLite memory storage.",
            url: "https://crates.io"
        ),
        OpenSourceAttributionItem(
            id: "fonts",
            name: "DM Sans & Heebo",
            license: "SIL OFL 1.1",
            authors: "Colophon Foundry / Oded Ezer",
            role: "Latin, tabular numeral, and Hebrew typography.",
            url: "https://fonts.google.com"
        ),
    ]
}
