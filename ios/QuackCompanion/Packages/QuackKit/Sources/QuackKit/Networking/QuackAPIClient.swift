// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Foundation

/// Structured errors from the local Quack Companion REST API.
public enum QuackAPIError: Error, LocalizedError, Equatable, Sendable {
    case invalidEndpoint
    case unauthorized
    case oauthStateInvalid(String)
    case invalidPairingCode(String)
    case ownerRequired
    case recoveryKeyAlreadyRevealed(locked: Bool, message: String)
    case conflict(String)
    case expired
    case denied
    case rateLimited(String)
    case httpError(statusCode: Int, message: String)
    case decodingFailed(String)
    case transport(String)

    public var errorDescription: String? {
        switch self {
        case .invalidEndpoint:
            return "Unable to reach this Quack display address."
        case .unauthorized:
            return "This phone is not paired with the display. Pair again to reconnect."
        case .oauthStateInvalid(let message):
            return message.isEmpty ? "OAuth sign-in session expired. Start sign-in again." : message
        case .invalidPairingCode(let message):
            return message.isEmpty ? "The pairing code was invalid or already used." : message
        case .ownerRequired:
            return "An Owner device is required for this setting."
        case .recoveryKeyAlreadyRevealed(_, let message):
            return message.isEmpty ? "Recovery key was already shown once. Provide your current key to rotate." : message
        case .conflict(let message):
            return message.isEmpty ? "The display state changed; refresh and try again." : message
        case .expired:
            return "The pairing request expired. Start pairing again."
        case .denied:
            return "Pairing was declined on the display."
        case .rateLimited(let message):
            return message.isEmpty ? "Too many attempts. Wait a moment and try again." : message
        case .httpError(let code, let message):
            return message.isEmpty ? "Display returned HTTP \(code)." : message
        case .decodingFailed(let detail):
            return "Unexpected response from display (\(detail))."
        case .transport(let detail):
            return detail
        }
    }

    /// Whether a transient error during OAuth device-code polling should keep the
    /// sign-in sheet open and retry (e.g., iOS background socket suspension while the
    /// user completes login in Safari) rather than aborting the challenge.
    public var isRetryableDuringDevicePoll: Bool {
        switch self {
        case .transport, .rateLimited:
            return true
        case .httpError(let statusCode, _):
            return statusCode == 408 || statusCode == 429 || statusCode == 502 || statusCode == 503 || statusCode == 504
        case .invalidEndpoint, .unauthorized, .oauthStateInvalid, .invalidPairingCode,
             .ownerRequired, .recoveryKeyAlreadyRevealed, .conflict, .expired,
             .denied, .decodingFailed:
            return false
        }
    }
}

/// Arbitrary JSON value wrapper for type-safe `POST /api/tool` arguments without losing `Sendable`.
public enum JSONValue: Codable, Hashable, Sendable {
    case string(String)
    case int(Int)
    case double(Double)
    case bool(Bool)
    case array([JSONValue])
    case object([String: JSONValue])
    case null

    public init(from decoder: Decoder) throws {
        let container = try decoder.singleValueContainer()
        if container.decodeNil() {
            self = .null
        } else if let b = try? container.decode(Bool.self) {
            self = .bool(b)
        } else if let i = try? container.decode(Int.self) {
            self = .int(i)
        } else if let d = try? container.decode(Double.self) {
            self = .double(d)
        } else if let s = try? container.decode(String.self) {
            self = .string(s)
        } else if let arr = try? container.decode([JSONValue].self) {
            self = .array(arr)
        } else if let obj = try? container.decode([String: JSONValue].self) {
            self = .object(obj)
        } else {
            self = .null
        }
    }

    public func encode(to encoder: Encoder) throws {
        var container = encoder.singleValueContainer()
        switch self {
        case .string(let v): try container.encode(v)
        case .int(let v): try container.encode(v)
        case .double(let v): try container.encode(v)
        case .bool(let v): try container.encode(v)
        case .array(let v): try container.encode(v)
        case .object(let v): try container.encode(v)
        case .null: try container.encodeNil()
        }
    }
}

public struct ToolInvokeResponse<ResultType: Decodable & Sendable>: Decodable, Sendable {
    public let ok: Bool
    public let tool: String?
    public let durationMs: UInt64?
    public let result: ResultType?
    public let error: String?

    enum CodingKeys: String, CodingKey {
        case ok, tool, result, error
        case durationMs = "duration_ms"
    }
}

public struct PeerSyncReport: Codable, Hashable, Sendable {
    public let peerId: String
    public let peerName: String
    public let ok: Bool
    public let eventsSynced: Int
    public let photosDownloaded: Int
    public let photosRemoved: Int
    public let error: String?

    enum CodingKeys: String, CodingKey {
        case ok, error
        case peerId = "peer_id"
        case peerName = "peer_name"
        case eventsSynced = "events_synced"
        case photosDownloaded = "photos_downloaded"
        case photosRemoved = "photos_removed"
    }

    public init(
        peerId: String,
        peerName: String,
        ok: Bool,
        eventsSynced: Int = 0,
        photosDownloaded: Int = 0,
        photosRemoved: Int = 0,
        error: String? = nil
    ) {
        self.peerId = peerId
        self.peerName = peerName
        self.ok = ok
        self.eventsSynced = eventsSynced
        self.photosDownloaded = photosDownloaded
        self.photosRemoved = photosRemoved
        self.error = error
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        peerId = try c.decodeIfPresent(String.self, forKey: .peerId) ?? ""
        peerName = try c.decodeIfPresent(String.self, forKey: .peerName) ?? "Peer"
        ok = try c.decodeIfPresent(Bool.self, forKey: .ok) ?? false
        eventsSynced = try c.decodeIfPresent(Int.self, forKey: .eventsSynced) ?? 0
        photosDownloaded = try c.decodeIfPresent(Int.self, forKey: .photosDownloaded) ?? 0
        photosRemoved = try c.decodeIfPresent(Int.self, forKey: .photosRemoved) ?? 0
        error = try c.decodeIfPresent(String.self, forKey: .error)
    }
}

public struct LinkSyncResponse: Codable, Hashable, Sendable {
    public let ok: Bool
    public let reports: [PeerSyncReport]

    public init(ok: Bool = true, reports: [PeerSyncReport] = []) {
        self.ok = ok
        self.reports = reports
    }

    public var failedReports: [PeerSyncReport] {
        reports.filter { !$0.ok }
    }
}

public struct BackupRestoreSummary: Codable, Hashable, Sendable {
    public let formatVersion: Int?
    public let createdAtUnix: UInt64?
    public let restoredFiles: Int?
    public let preservedDeviceLocalFiles: Int?
    public let includePacks: Bool?
    public let restartRecommended: Bool?

    enum CodingKeys: String, CodingKey {
        case formatVersion = "format_version"
        case createdAtUnix = "created_at_unix"
        case restoredFiles = "restored_files"
        case preservedDeviceLocalFiles = "preserved_device_local_files"
        case includePacks = "include_packs"
        case restartRecommended = "restart_recommended"
    }
}

public struct BackupRestoreResponse: Codable, Hashable, Sendable {
    public let ok: Bool
    public let error: String?

    public let summary: BackupRestoreSummary?
    public let policyDowngradeWarning: Bool?

    enum CodingKeys: String, CodingKey {
        case ok, error, summary
        case policyDowngradeWarning = "policy_downgrade_warning"
    }

    public init(ok: Bool = true, error: String? = nil, summary: BackupRestoreSummary? = nil,
                policyDowngradeWarning: Bool? = nil) {
        self.summary = summary
        self.policyDowngradeWarning = policyDowngradeWarning
        self.ok = ok
        self.error = error
    }
}

public struct RecoveryKeyRevealResponse: Codable, Hashable, Sendable {
    public let revealed: Bool?
    public let oneTimeReveal: Bool?
    public let rotated: Bool?
    public let locked: Bool?
    public let recoveryKey: String?
    public let key: String?
    public let message: String?

    enum CodingKeys: String, CodingKey {
        case revealed, rotated, locked, key, message
        case oneTimeReveal = "one_time_reveal"
        case recoveryKey = "recovery_key"
    }

    public init(
        revealed: Bool? = nil,
        oneTimeReveal: Bool? = nil,
        rotated: Bool? = nil,
        locked: Bool? = nil,
        recoveryKey: String? = nil,
        key: String? = nil,
        message: String? = nil
    ) {
        self.revealed = revealed
        self.oneTimeReveal = oneTimeReveal
        self.rotated = rotated
        self.locked = locked
        self.recoveryKey = recoveryKey
        self.key = key
        self.message = message
    }

    public var resolvedKey: String? {
        if let recoveryKey, !recoveryKey.isEmpty { return recoveryKey }
        if let key, !key.isEmpty { return key }
        return nil
    }
}

public struct PullTokenResponse: Codable, Hashable, Sendable {
    public let token: String?
    public let pullToken: String?
    public let pullUrl: String?

    enum CodingKeys: String, CodingKey {
        case token
        case pullToken = "pull_token"
        case pullUrl = "pull_url"
    }

    public var resolvedToken: String? {
        if let pullToken, !pullToken.isEmpty { return pullToken }
        if let token, !token.isEmpty { return token }
        return nil
    }
}

public struct PhotoMetadataUpdate: Encodable, Sendable {
    public let file: String
    public let city: String?
    public let country: String?

    public init(file: String, city: String?, country: String?) {
        self.file = file
        self.city = city
        self.country = country
    }
}

public struct DeviceControlsPatch: Decodable, Sendable, Equatable {
    public let revision: UInt64
    public let volume: Int
    public let muted: Bool
    public let brightness: Int
    public let focusMode: String?
    public let updatedAtUnix: UInt64

    public init(
        revision: UInt64,
        volume: Int,
        muted: Bool,
        brightness: Int,
        focusMode: String? = nil,
        updatedAtUnix: UInt64
    ) {
        self.revision = revision
        self.volume = volume
        self.muted = muted
        self.brightness = brightness
        self.focusMode = focusMode
        self.updatedAtUnix = updatedAtUnix
    }

    enum CodingKeys: String, CodingKey {
        case revision, volume, muted, brightness
        case focusMode = "focus_mode"
        case updatedAtUnix = "updated_at_unix"
    }

    public func advances(_ previous: UInt64?) -> Bool {
        previous.map { revision > $0 } ?? true
    }
}

/// A blank line dispatches a complete SSE event. Ignore comments and other event types.
struct SettingsEventParser {
    private var event = ""
    private var lines: [String] = []

    mutating func consume(_ line: String) -> DeviceControlsPatch? {
        if line.isEmpty {
            defer { event = ""; lines.removeAll(keepingCapacity: true) }
            guard event == "settings", !lines.isEmpty else { return nil }
            return try? JSONDecoder().decode(DeviceControlsPatch.self, from: Data(lines.joined(separator: "\n").utf8))
        }
        if line.hasPrefix("event:") { event = line.dropFirst(6).trimmingCharacters(in: .whitespaces) }
        if line.hasPrefix("data:") { lines.append(String(line.dropFirst(5))) }
        return nil
    }
}

public protocol QuackAPIClientProtocol: Sendable {
    func renameDevice(baseURL: URL, bearerToken: String, id: String?, deviceName: String) async throws
    func streamStateUpdates(baseURL: URL, bearerToken: String) -> AsyncThrowingStream<DeviceControlsPatch, Error>
    func fetchInfo(baseURL: URL, bearerToken: String?) async throws -> UnitInfoResponse
    func requestTapPairing(
        baseURL: URL,
        deviceName: String,
        preferredLanguages: [String],
        timeZone: String
    ) async throws -> PairRequestResponse
    func pollTapPairing(
        baseURL: URL,
        requestId: String,
        pollToken: String
    ) async throws -> PairStatusResponse
    func claimQRPairing(
        baseURL: URL,
        code: String,
        deviceName: String,
        preferredLanguages: [String],
        timeZone: String
    ) async throws -> PairClaimResponse
    func fetchState(baseURL: URL, bearerToken: String) async throws -> CompanionStateResponse
    func invokeTool(
        baseURL: URL,
        bearerToken: String,
        tool: String,
        args: [String: JSONValue]
    ) async throws -> Data
    func fetchRecentEvents(baseURL: URL, bearerToken: String) async throws -> EventBusSnapshot
    func fetchPhotoThumb(baseURL: URL, bearerToken: String, albumSlug: String, filename: String) async throws -> Data
    func fetchSyncedManifest(baseURL: URL, bearerToken: String, albumSlug: String) async throws -> SyncedAssetsManifest
    func updatePhotoFocalPoints(
        baseURL: URL,
        bearerToken: String,
        albumSlug: String,
        updates: [PhotoFocalUpdateItem]
    ) async throws -> PhotoFocalBackfillResponse
    func saveAIProviderKey(baseURL: URL, bearerToken: String, provider: String, apiKey: String) async throws -> AIAuthStatusSnapshot
    func disconnectAIProvider(baseURL: URL, bearerToken: String, provider: String) async throws -> AIAuthStatusSnapshot
    func startVoiceDeviceSignIn(baseURL: URL, bearerToken: String, kind: VoiceDeviceAuthKind) async throws -> VoiceDeviceCodeChallenge
    func pollVoiceDeviceSignIn(baseURL: URL, bearerToken: String, kind: VoiceDeviceAuthKind) async throws -> VoiceDeviceCodePollResponse
    func updateVoiceProviderPreferences(
        baseURL: URL,
        bearerToken: String,
        voiceProvider: String?,
        codexVoice: String?,
        xaiVoice: String?
    ) async throws -> VoiceProviderPreferences
    func probeAIServer(
        baseURL: URL,
        bearerToken: String,
        serverURL: String?,
        apiKey: String?,
        allowLanHttp: Bool,
        allowLoopback: Bool,
        allowTailscale: Bool
    ) async throws -> AiServerProbeResultSnapshot
    func saveLocalAIServer(
        baseURL: URL,
        bearerToken: String,
        serverURL: String,
        apiKey: String?,
        clearApiKey: Bool,
        allowLanHttp: Bool,
        allowLoopback: Bool,
        allowTailscale: Bool,
        applyPreset: String?,
        discoveredModels: RecommendedAiModelsSnapshot?,
        voice: String?
    ) async throws -> RuntimeAiConfigSnapshot
    func updateAIVoiceConfig(
        baseURL: URL,
        bearerToken: String,
        voiceProvider: String?,
        codexVoice: String?,
        xaiVoice: String?,
        geminiVoice: String?,
        localRealtime: LocalRealtimeVoiceConfigSnapshot?,
        localModular: LocalModularVoiceConfigSnapshot?,
        roomOverride: Bool,
        skipFlockBroadcast: Bool
    ) async throws -> RuntimeAiConfigSnapshot
    func updateAISystem2Config(
        baseURL: URL,
        bearerToken: String,
        config: RuntimeSystem2ConfigSnapshot
    ) async throws -> RuntimeAiConfigSnapshot
    func updateApiUsageBudget(baseURL: URL, bearerToken: String, monthlyBudgetUsd: Double?, budgetResetDay: Int?) async throws -> ApiUsageSnapshot
    func startOAuth(baseURL: URL, bearerToken: String, provider: String, redirectURI: String) async throws -> OAuthStartResponse
    func exchangeOAuth(baseURL: URL, bearerToken: String, provider: String, state: String, code: String) async throws
    func updateVoiceMemory(baseURL: URL, bearerToken: String, action: String, requestId: String?) async throws -> VoiceMemoryStatus
    func setDeviceRole(baseURL: URL, bearerToken: String, deviceId: String, role: DeviceRole) async throws
    func revokeDevice(baseURL: URL, bearerToken: String, deviceId: String) async throws
    func createLinkInvite(baseURL: URL, bearerToken: String, scope: String) async throws -> LinkInviteResponse
    func joinLinkPeer(baseURL: URL, bearerToken: String, peerURL: String, inviteCode: String, peerName: String?, scope: String) async throws
    func updateLinkPeer(baseURL: URL, bearerToken: String, peerId: String, capabilities: PeerCapabilities) async throws
    func syncLinkedPeers(baseURL: URL, bearerToken: String, peerId: String?) async throws -> LinkSyncResponse
    func unlinkPeer(baseURL: URL, bearerToken: String, peerId: String) async throws
    func setSharedPhotoAlbums(baseURL: URL, bearerToken: String, albumSlugs: [String]) async throws -> [String]
    func addFamilyEvent(baseURL: URL, bearerToken: String, title: String, kind: String, month: Int, day: Int, year: Int?, shareWithLinked: Bool) async throws
    func deleteFamilyEvent(baseURL: URL, bearerToken: String, id: String) async throws
    func sendFamilyNote(baseURL: URL, bearerToken: String, peerId: String, text: String, fromName: String?) async throws
    func dismissFamilyNote(baseURL: URL, bearerToken: String, id: String) async throws
    func fetchBackupStatus(baseURL: URL, bearerToken: String) async throws -> BackupStatusSnapshot
    func revealRecoveryKey(baseURL: URL, bearerToken: String) async throws -> RecoveryKeyRevealResponse
    func rotateRecoveryKey(baseURL: URL, bearerToken: String, currentRecoveryKey: String) async throws -> RecoveryKeyRevealResponse
    func generateBackupPullToken(baseURL: URL, bearerToken: String) async throws -> PullTokenResponse
    func downloadLatestBackup(baseURL: URL, bearerToken: String, includePacks: Bool) async throws -> Data
    func restoreBackup(baseURL: URL, bearerToken: String, archiveData: Data, recoveryKey: String) async throws -> BackupRestoreResponse
    func startMusicAccountLink(baseURL: URL, bearerToken: String, provider: String) async throws -> MusicLinkChallenge
    func finishMusicAccountLink(baseURL: URL, bearerToken: String, challengeId: String, code: String?) async throws -> MusicLinkResult

    func fetchHomeAssistantStatus(baseURL: URL, bearerToken: String) async throws -> HomeAssistantStatusSnapshot
    func startHomeAssistantOAuth(
        baseURL: URL,
        bearerToken: String,
        hassURL: String,
        redirectURI: String
    ) async throws -> HAOAuthStartResponse
    func connectHomeAssistantToken(
        baseURL: URL,
        bearerToken: String,
        hassURL: String,
        token: String
    ) async throws -> HomeAssistantStatusSnapshot
    func disconnectHomeAssistant(baseURL: URL, bearerToken: String) async throws -> HomeAssistantStatusSnapshot

    func fetchYouTubePolicy(baseURL: URL, bearerToken: String) async throws -> YouTubePolicySnapshot
    func updateYouTubePolicy(
        baseURL: URL,
        bearerToken: String,
        _ update: YouTubePolicyUpdate
    ) async throws -> YouTubePolicySnapshot
    func playYouTube(
        baseURL: URL,
        bearerToken: String,
        url: String,
        videoID: String?,
        positionSecs: UInt64?
    ) async throws -> YouTubePlayResponse
    func fetchYouTubeLounge(baseURL: URL, bearerToken: String) async throws -> YouTubeLoungeStatus
    func fetchPinnedMusic(baseURL: URL, bearerToken: String) async throws -> PinnedMusicList
    func deletePinnedMusic(baseURL: URL, bearerToken: String, id: String) async throws -> Bool
    func fetchDeviceLogs(
        baseURL: URL,
        bearerToken: String,
        severity: DeviceLogSeverityFilter,
        type: DeviceLogTypeFilter,
        timeframe: DeviceLogTimeframe,
        search: String?,
        limit: Int
    ) async throws -> DeviceLogsResponse
}

public extension QuackAPIClientProtocol {
    func renameDevice(baseURL: URL, bearerToken: String, id: String?, deviceName: String) async throws {
        throw QuackAPIError.httpError(statusCode: 404, message: "Renaming is unavailable.")
    }

    func streamStateUpdates(baseURL: URL, bearerToken: String) -> AsyncThrowingStream<DeviceControlsPatch, Error> {
        AsyncThrowingStream { $0.finish(throwing: QuackAPIError.httpError(statusCode: 404, message: "")) }
    }

    func playYouTube(
        baseURL: URL,
        bearerToken: String,
        url: String,
        videoID: String? = nil,
        positionSecs: UInt64? = nil
    ) async throws -> YouTubePlayResponse {
        try await playYouTube(
            baseURL: baseURL,
            bearerToken: bearerToken,
            url: url,
            videoID: videoID,
            positionSecs: positionSecs
        )
    }

    func fetchDeviceLogs(
        baseURL: URL,
        bearerToken: String,
        severity: DeviceLogSeverityFilter = .all,
        type: DeviceLogTypeFilter = .all,
        timeframe: DeviceLogTimeframe = .hour24,
        search: String? = nil,
        limit: Int = 200
    ) async throws -> DeviceLogsResponse {
        try await fetchDeviceLogs(
            baseURL: baseURL,
            bearerToken: bearerToken,
            severity: severity,
            type: type,
            timeframe: timeframe,
            search: search,
            limit: limit
        )
    }

    func probeAIServer(
        baseURL: URL,
        bearerToken: String,
        serverURL: String?,
        apiKey: String?,
        allowLanHttp: Bool,
        allowLoopback: Bool,
        allowTailscale: Bool
    ) async throws -> AiServerProbeResultSnapshot {
        AiServerProbeResultSnapshot(ok: false, baseUrl: serverURL ?? "")
    }

    func saveLocalAIServer(
        baseURL: URL,
        bearerToken: String,
        serverURL: String,
        apiKey: String?,
        clearApiKey: Bool,
        allowLanHttp: Bool,
        allowLoopback: Bool,
        allowTailscale: Bool,
        applyPreset: String?,
        discoveredModels: RecommendedAiModelsSnapshot?,
        voice: String?
    ) async throws -> RuntimeAiConfigSnapshot {
        RuntimeAiConfigSnapshot()
    }

    func updateAIVoiceConfig(
        baseURL: URL,
        bearerToken: String,
        voiceProvider: String?,
        codexVoice: String?,
        xaiVoice: String?,
        geminiVoice: String?,
        localRealtime: LocalRealtimeVoiceConfigSnapshot?,
        localModular: LocalModularVoiceConfigSnapshot?,
        roomOverride: Bool = false,
        skipFlockBroadcast: Bool = false
    ) async throws -> RuntimeAiConfigSnapshot {
        RuntimeAiConfigSnapshot()
    }

    func updateAISystem2Config(
        baseURL: URL,
        bearerToken: String,
        config: RuntimeSystem2ConfigSnapshot
    ) async throws -> RuntimeAiConfigSnapshot {
        RuntimeAiConfigSnapshot()
    }
}

public actor QuackAPIClient: QuackAPIClientProtocol {
    public static let shared = QuackAPIClient()

    private let session: URLSession
    private let decoder: JSONDecoder
    private let encoder: JSONEncoder

    public init(session: URLSession? = nil) {
        if let session {
            self.session = session
        } else {
            let config = URLSessionConfiguration.default
            config.timeoutIntervalForRequest = 12
            config.timeoutIntervalForResource = 30
            config.waitsForConnectivity = false
            config.httpCookieAcceptPolicy = .never
            config.httpShouldSetCookies = false
            self.session = URLSession(configuration: config)
        }
        self.decoder = JSONDecoder()
        self.encoder = JSONEncoder()
    }

    // MARK: - Public Discovery & Pairing

    public func fetchInfo(baseURL: URL, bearerToken: String? = nil) async throws -> UnitInfoResponse {
        try await sendJSON(
            method: "GET",
            url: try endpoint(baseURL, path: "api/info"),
            bearerToken: bearerToken,
            body: Optional<EmptyPayload>.none,
            timeout: 5
        )
    }

    public func requestTapPairing(
        baseURL: URL,
        deviceName: String,
        preferredLanguages: [String],
        timeZone: String
    ) async throws -> PairRequestResponse {
        struct Payload: Encodable {
            let device_name: String
            let client_kind: String
            let preferred_languages: [String]
            let time_zone: String
        }
        let body = Payload(
            device_name: deviceName,
            client_kind: "ios",
            preferred_languages: preferredLanguages,
            time_zone: timeZone
        )
        return try await sendJSON(
            method: "POST",
            url: try endpoint(baseURL, path: "api/pair/request"),
            bearerToken: nil,
            body: body
        )
    }

    public func pollTapPairing(
        baseURL: URL,
        requestId: String,
        pollToken: String
    ) async throws -> PairStatusResponse {
        let url = try endpoint(
            baseURL,
            path: "api/pair/status",
            query: [
                URLQueryItem(name: "id", value: requestId),
                URLQueryItem(name: "poll", value: pollToken)
            ]
        )
        return try await sendJSON(
            method: "GET",
            url: url,
            bearerToken: nil,
            body: Optional<EmptyPayload>.none,
            timeout: 8
        )
    }

    public func claimQRPairing(
        baseURL: URL,
        code: String,
        deviceName: String,
        preferredLanguages: [String],
        timeZone: String
    ) async throws -> PairClaimResponse {
        struct Payload: Encodable {
            let code: String
            let device_name: String
            let client_kind: String
            let platform: String
            let preferred_languages: [String]
            let time_zone: String
        }
        let body = Payload(
            code: code,
            device_name: deviceName,
            client_kind: "ios",
            platform: "ios",
            preferred_languages: preferredLanguages,
            time_zone: timeZone
        )
        return try await sendJSON(
            method: "POST",
            url: try endpoint(baseURL, path: "api/pair/claim"),
            bearerToken: nil,
            body: body
        )
    }

    // MARK: - Live State & Tools

    public nonisolated func streamStateUpdates(
        baseURL: URL, bearerToken: String
    ) -> AsyncThrowingStream<DeviceControlsPatch, Error> {
        AsyncThrowingStream(bufferingPolicy: .bufferingNewest(1)) { continuation in
            let reader = Task {
                do {
                    try await self.readSettings(baseURL: baseURL, token: bearerToken, into: continuation)
                    continuation.finish()
                } catch {
                    continuation.finish(throwing: error)
                }
            }
            continuation.onTermination = { _ in reader.cancel() }
        }
    }

    private func readSettings(baseURL: URL, token: String,
                              into continuation: AsyncThrowingStream<DeviceControlsPatch, Error>.Continuation) async throws {
        var request = URLRequest(url: try endpoint(baseURL, path: "api/state/stream"))
        request.setValue("text/event-stream", forHTTPHeaderField: "Accept")
        request.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
        request.setValue("ios-native", forHTTPHeaderField: "X-Quack-Client")
        request.timeoutInterval = 50
        // The normal session has a 30-second resource deadline, even while keepalives arrive.
        let config = session.configuration
        config.timeoutIntervalForResource = 86_400
        config.urlCache = nil
        let stream = URLSession(configuration: config)
        defer { stream.invalidateAndCancel() }
        try await withTaskCancellationHandler {
            let (bytes, response) = try await stream.bytes(for: request, delegate: RejectRedirects())
            guard let http = response as? HTTPURLResponse else { throw URLError(.badServerResponse) }
            guard http.statusCode == 200 else {
                throw mapHTTPError(statusCode: http.statusCode, data: Data(), url: baseURL)
            }
            var parser = SettingsEventParser()
            var line: [UInt8] = []
            var frameBytes = 0
            for try await byte in bytes {
                try Task.checkCancellation()
                frameBytes += 1
                guard frameBytes <= 16_384 else { throw URLError(.dataLengthExceedsMaximum) }
                if byte == 10 {
                    if line.last == 13 { line.removeLast() }
                    if line.isEmpty { frameBytes = 0 }
                    if let patch = parser.consume(String(decoding: line, as: UTF8.self)) { continuation.yield(patch) }
                    line.removeAll(keepingCapacity: true)
                } else {
                    line.append(byte)
                }
            }
        } onCancel: {
            stream.invalidateAndCancel()
        }
    }

    public func fetchState(baseURL: URL, bearerToken: String) async throws -> CompanionStateResponse {
        try await sendJSON(
            method: "GET",
            url: try endpoint(baseURL, path: "api/state"),
            bearerToken: bearerToken,
            body: Optional<EmptyPayload>.none
        )
    }

    public func invokeTool(
        baseURL: URL,
        bearerToken: String,
        tool: String,
        args: [String: JSONValue] = [:]
    ) async throws -> Data {
        struct Payload: Encodable {
            let tool: String
            let args: [String: JSONValue]
        }
        return try await sendRaw(
            method: "POST",
            url: try endpoint(baseURL, path: "api/tool"),
            bearerToken: bearerToken,
            body: Payload(tool: tool, args: args),
            timeout: tool == "screensaver.sync_now" ? 30 : 12
        )
    }

    public func fetchRecentEvents(baseURL: URL, bearerToken: String) async throws -> EventBusSnapshot {
        let data = try await invokeTool(baseURL: baseURL, bearerToken: bearerToken, tool: "events.recent", args: [:])
        let wrapped = try decode(ToolInvokeResponse<EventBusSnapshot>.self, from: data)
        if let result = wrapped.result {
            return result
        }
        return EventBusSnapshot()
    }

    // MARK: - Photos & Thumbs

    public func fetchPhotoThumb(
        baseURL: URL,
        bearerToken: String,
        albumSlug: String,
        filename: String
    ) async throws -> Data {
        let url = try endpoint(
            baseURL,
            path: "api/photos/thumb",
            query: [
                URLQueryItem(name: "album", value: albumSlug),
                URLQueryItem(name: "file", value: filename)
            ]
        )
        return try await sendRaw(method: "GET", url: url, bearerToken: bearerToken, body: Optional<EmptyPayload>.none)
    }

    public func fetchSyncedManifest(
        baseURL: URL,
        bearerToken: String,
        albumSlug: String
    ) async throws -> SyncedAssetsManifest {
        let url = try endpoint(
            baseURL,
            path: "api/photos/synced",
            query: [URLQueryItem(name: "album", value: albumSlug)]
        )
        return try await sendJSON(method: "GET", url: url, bearerToken: bearerToken, body: Optional<EmptyPayload>.none)
    }

    public func updatePhotoMetadata(baseURL: URL, bearerToken: String, albumSlug: String,
                                    updates: [PhotoMetadataUpdate]) async throws -> Int {
        struct Payload: Encodable {
            let album: String
            let updates: [PhotoMetadataUpdate]
        }
        struct Receipt: Decodable { let updated: Int }
        let receipt: Receipt = try await sendJSON(
            method: "POST", url: try endpoint(baseURL, path: "api/photos/metadata"), bearerToken: bearerToken,
            body: Payload(album: albumSlug, updates: updates), timeout: 30
        )
        return receipt.updated
    }

    public func updatePhotoFocalPoints(
        baseURL: URL,
        bearerToken: String,
        albumSlug: String,
        updates: [PhotoFocalUpdateItem]
    ) async throws -> PhotoFocalBackfillResponse {
        struct Payload: Encodable {
            let album: String
            let updates: [PhotoFocalUpdateItem]
        }
        let url = try endpoint(baseURL, path: "api/photos/focal")
        return try await sendJSON(
            method: "POST",
            url: url,
            bearerToken: bearerToken,
            body: Payload(album: albumSlug, updates: updates),
            timeout: 30
        )
    }

    // MARK: - AI Auth & OAuth

    public func saveAIProviderKey(
        baseURL: URL,
        bearerToken: String,
        provider: String,
        apiKey: String
    ) async throws -> AIAuthStatusSnapshot {
        struct Payload: Encodable {
            let provider: String
            let api_key: String
        }
        struct Wrapper: Decodable {
            let status: AIAuthStatusSnapshot
        }
        let resp: Wrapper = try await sendJSON(
            method: "POST",
            url: try endpoint(baseURL, path: "api/auth/provider"),
            bearerToken: bearerToken,
            body: Payload(provider: provider, api_key: apiKey)
        )
        return resp.status
    }

    public func disconnectAIProvider(
        baseURL: URL,
        bearerToken: String,
        provider: String
    ) async throws -> AIAuthStatusSnapshot {
        struct Payload: Encodable {
            let provider: String
            let disconnect: Bool
        }
        struct Wrapper: Decodable {
            let status: AIAuthStatusSnapshot
        }
        let resp: Wrapper = try await sendJSON(
            method: "POST",
            url: try endpoint(baseURL, path: "api/auth/provider"),
            bearerToken: bearerToken,
            body: Payload(provider: provider, disconnect: true)
        )
        return resp.status
    }

    public func startVoiceDeviceSignIn(
        baseURL: URL,
        bearerToken: String,
        kind: VoiceDeviceAuthKind
    ) async throws -> VoiceDeviceCodeChallenge {
        struct WireResponse: Decodable {
            let userCode: String
            let verificationUrl: String?
            let verificationUri: String?
            let intervalSecs: Int?
            let expiresAt: UInt64

            enum CodingKeys: String, CodingKey {
                case userCode = "user_code"
                case verificationUrl = "verification_url"
                case verificationUri = "verification_uri"
                case intervalSecs = "interval_secs"
                case expiresAt = "expires_at"
            }
        }
        let wire: WireResponse = try await sendJSON(
            method: "POST",
            url: try endpoint(baseURL, path: kind.startPath),
            bearerToken: bearerToken,
            body: EmptyPayload(),
            timeout: 20,
            allowRedirects: false
        )
        let challenge = VoiceDeviceCodeChallenge(
            kind: kind,
            userCode: wire.userCode.trimmingCharacters(in: .whitespacesAndNewlines),
            verificationUrl: wire.verificationUrl ?? wire.verificationUri ?? kind.defaultVerificationURL,
            verificationUri: wire.verificationUri,
            intervalSecs: wire.intervalSecs ?? 5,
            expiresAt: wire.expiresAt
        )
        guard !challenge.userCode.isEmpty else {
            throw QuackAPIError.decodingFailed("Missing device sign-in code.")
        }
        _ = try OAuthValidator.validateVoiceDeviceVerificationURL(
            challenge.preferredVerificationURLString,
            kind: kind
        )
        return challenge
    }

    public func pollVoiceDeviceSignIn(
        baseURL: URL,
        bearerToken: String,
        kind: VoiceDeviceAuthKind
    ) async throws -> VoiceDeviceCodePollResponse {
        try await sendJSON(
            method: "POST",
            url: try endpoint(baseURL, path: kind.pollPath),
            bearerToken: bearerToken,
            body: EmptyPayload(),
            timeout: 30,
            allowRedirects: false
        )
    }

    public func updateVoiceProviderPreferences(
        baseURL: URL,
        bearerToken: String,
        voiceProvider: String?,
        codexVoice: String?,
        xaiVoice: String?
    ) async throws -> VoiceProviderPreferences {
        struct Payload: Encodable {
            let voice_provider: String?
            let codex_voice: String?
            let xai_voice: String?

            func encode(to encoder: Encoder) throws {
                var c = encoder.container(keyedBy: CodingKeys.self)
                if let voice_provider { try c.encode(voice_provider, forKey: .voice_provider) }
                if let codex_voice { try c.encode(codex_voice, forKey: .codex_voice) }
                if let xai_voice { try c.encode(xai_voice, forKey: .xai_voice) }
            }

            enum CodingKeys: String, CodingKey {
                case voice_provider, codex_voice, xai_voice
            }
        }
        return try await sendJSON(
            method: "POST",
            url: try endpoint(baseURL, path: "api/auth/voice-provider"),
            bearerToken: bearerToken,
            body: Payload(
                voice_provider: voiceProvider,
                codex_voice: codexVoice,
                xai_voice: xaiVoice
            )
        )
    }

    public func probeAIServer(
        baseURL: URL,
        bearerToken: String,
        serverURL: String?,
        apiKey: String?,
        allowLanHttp: Bool,
        allowLoopback: Bool,
        allowTailscale: Bool
    ) async throws -> AiServerProbeResultSnapshot {
        struct Payload: Encodable {
            let base_url: String?
            let api_key: String?
            let allow_lan_http: Bool
            let allow_loopback: Bool
            let allow_tailscale: Bool
        }
        return try await sendJSON(
            method: "POST",
            url: try endpoint(baseURL, path: "api/ai/probe"),
            bearerToken: bearerToken,
            body: Payload(
                base_url: serverURL,
                api_key: apiKey,
                allow_lan_http: allowLanHttp,
                allow_loopback: allowLoopback,
                allow_tailscale: allowTailscale
            ),
            timeout: 10
        )
    }

    public func saveLocalAIServer(
        baseURL: URL,
        bearerToken: String,
        serverURL: String,
        apiKey: String?,
        clearApiKey: Bool,
        allowLanHttp: Bool,
        allowLoopback: Bool,
        allowTailscale: Bool,
        applyPreset: String?,
        discoveredModels: RecommendedAiModelsSnapshot?,
        voice: String?
    ) async throws -> RuntimeAiConfigSnapshot {
        struct Payload: Encodable {
            let base_url: String
            let api_key: String?
            let clear_api_key: Bool
            let allow_lan_http: Bool
            let allow_loopback: Bool
            let allow_tailscale: Bool
            let apply_preset: String?
            let discovered_models: RecommendedAiModelsSnapshot?
            let voice: String?
        }
        struct Response: Decodable {
            let ai_config: RuntimeAiConfigSnapshot
        }
        let resp: Response = try await sendJSON(
            method: "POST",
            url: try endpoint(baseURL, path: "api/ai/local-server"),
            bearerToken: bearerToken,
            body: Payload(
                base_url: serverURL,
                api_key: apiKey,
                clear_api_key: clearApiKey,
                allow_lan_http: allowLanHttp,
                allow_loopback: allowLoopback,
                allow_tailscale: allowTailscale,
                apply_preset: applyPreset,
                discovered_models: discoveredModels,
                voice: voice
            )
        )
        return resp.ai_config
    }

    public func updateAIVoiceConfig(
        baseURL: URL,
        bearerToken: String,
        voiceProvider: String?,
        codexVoice: String?,
        xaiVoice: String?,
        geminiVoice: String?,
        localRealtime: LocalRealtimeVoiceConfigSnapshot?,
        localModular: LocalModularVoiceConfigSnapshot?,
        roomOverride: Bool = false,
        skipFlockBroadcast: Bool = false
    ) async throws -> RuntimeAiConfigSnapshot {
        struct Payload: Encodable {
            let voice_provider: String?
            let codex_voice: String?
            let xai_voice: String?
            let gemini_voice: String?
            let local_realtime: LocalRealtimeVoiceConfigSnapshot?
            let local_modular: LocalModularVoiceConfigSnapshot?
            let room_override: Bool?
            let skip_flock_broadcast: Bool?
        }
        struct Response: Decodable {
            let ai_config: RuntimeAiConfigSnapshot
        }
        let resp: Response = try await sendJSON(
            method: "POST",
            url: try endpoint(baseURL, path: "api/ai/voice"),
            bearerToken: bearerToken,
            body: Payload(
                voice_provider: voiceProvider,
                codex_voice: codexVoice,
                xai_voice: xaiVoice,
                gemini_voice: geminiVoice,
                local_realtime: localRealtime,
                local_modular: localModular,
                room_override: roomOverride ? true : nil,
                skip_flock_broadcast: skipFlockBroadcast ? true : nil
            )
        )
        return resp.ai_config
    }

    public func updateAISystem2Config(
        baseURL: URL,
        bearerToken: String,
        config: RuntimeSystem2ConfigSnapshot
    ) async throws -> RuntimeAiConfigSnapshot {
        struct Response: Decodable {
            let ai_config: RuntimeAiConfigSnapshot
        }
        let resp: Response = try await sendJSON(
            method: "POST",
            url: try endpoint(baseURL, path: "api/ai/system2"),
            bearerToken: bearerToken,
            body: config
        )
        return resp.ai_config
    }

    public func updateApiUsageBudget(
        baseURL: URL,
        bearerToken: String,
        monthlyBudgetUsd: Double?,
        budgetResetDay: Int?
    ) async throws -> ApiUsageSnapshot {
        struct Payload: Encodable {
            let monthly_budget_usd: Double?
            let clear: Bool
            let budget_reset_day: Int?

            func encode(to encoder: Encoder) throws {
                var c = encoder.container(keyedBy: CodingKeys.self)
                if let monthly_budget_usd {
                    try c.encode(monthly_budget_usd, forKey: .monthly_budget_usd)
                } else {
                    try c.encodeNil(forKey: .monthly_budget_usd)
                    try c.encode(true, forKey: .clear)
                }
                if let budget_reset_day {
                    try c.encode(budget_reset_day, forKey: .budget_reset_day)
                }
            }

            enum CodingKeys: String, CodingKey {
                case monthly_budget_usd
                case clear
                case budget_reset_day
            }
        }
        struct Wrapper: Decodable {
            let api_usage: ApiUsageSnapshot
        }
        let resp: Wrapper = try await sendJSON(
            method: "POST",
            url: try endpoint(baseURL, path: "api/usage/budget"),
            bearerToken: bearerToken,
            body: Payload(
                monthly_budget_usd: monthlyBudgetUsd,
                clear: monthlyBudgetUsd == nil,
                budget_reset_day: budgetResetDay
            )
        )
        return resp.api_usage
    }

    public func startOAuth(
        baseURL: URL,
        bearerToken: String,
        provider: String,
        redirectURI: String = "quack://oauth/callback"
    ) async throws -> OAuthStartResponse {
        struct Payload: Encodable {
            let provider: String
            let redirect_uri: String
        }
        return try await sendJSON(
            method: "POST",
            url: try endpoint(baseURL, path: "api/auth/oauth/start"),
            bearerToken: bearerToken,
            body: Payload(provider: provider, redirect_uri: redirectURI)
        )
    }

    public func exchangeOAuth(
        baseURL: URL,
        bearerToken: String,
        provider: String,
        state: String,
        code: String
    ) async throws {
        struct Payload: Encodable {
            let provider: String
            let state: String
            let code: String
        }
        _ = try await sendRaw(
            method: "POST",
            url: try endpoint(baseURL, path: "api/auth/oauth/exchange"),
            bearerToken: bearerToken,
            body: Payload(provider: provider, state: state, code: code)
        )
    }

    // MARK: - Home Assistant

    public func startMusicAccountLink(
        baseURL: URL, bearerToken: String, provider: String
    ) async throws -> MusicLinkChallenge {
        struct Payload: Encodable { let provider: String }
        let challenge: MusicLinkChallenge = try await sendJSON(
            method: "POST", url: try endpoint(baseURL, path: "api/music/link/start"),
            bearerToken: bearerToken, body: Payload(provider: provider), allowRedirects: false
        )
        guard challenge.providerId == provider else { throw QuackAPIError.invalidEndpoint }
        _ = try OAuthValidator.validateMusicLinkURL(challenge)
        return challenge
    }

    public func finishMusicAccountLink(
        baseURL: URL, bearerToken: String, challengeId: String, code: String?
    ) async throws -> MusicLinkResult {
        struct Payload: Encodable {
            let challenge_id: String
            let code: String?
        }
        return try await sendJSON(
            method: "POST", url: try endpoint(baseURL, path: "api/music/link/finish"),
            bearerToken: bearerToken, body: Payload(challenge_id: challengeId, code: code),
            allowRedirects: false
        )
    }

    // MARK: - YouTube Kids Mode Policy & Pinned Music

    public func fetchYouTubePolicy(
        baseURL: URL,
        bearerToken: String
    ) async throws -> YouTubePolicySnapshot {
        try await sendJSON(
            method: "GET",
            url: try endpoint(baseURL, path: "api/youtube/policy"),
            bearerToken: bearerToken,
            body: Optional<EmptyPayload>.none
        )
    }

    public func updateYouTubePolicy(
        baseURL: URL,
        bearerToken: String,
        _ update: YouTubePolicyUpdate
    ) async throws -> YouTubePolicySnapshot {
        try await sendJSON(
            method: "POST",
            url: try endpoint(baseURL, path: "api/youtube/policy"),
            bearerToken: bearerToken,
            body: update
        )
    }

    public func playYouTube(
        baseURL: URL,
        bearerToken: String,
        url: String,
        videoID: String? = nil,
        positionSecs: UInt64? = nil
    ) async throws -> YouTubePlayResponse {
        let payload = YouTubePlayRequest(
            url: url,
            videoID: videoID,
            positionSecs: positionSecs
        )
        let response: YouTubePlayResponse = try await sendJSON(
            method: "POST",
            url: try endpoint(baseURL, path: "api/youtube/play"),
            bearerToken: bearerToken,
            body: payload,
            timeout: 10
        )
        guard response.ok else {
            let message = response.error?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            throw QuackAPIError.httpError(
                statusCode: 200,
                message: message.isEmpty ? "Display could not start YouTube playback." : message
            )
        }
        return response
    }

    public func fetchYouTubeLounge(
        baseURL: URL,
        bearerToken: String
    ) async throws -> YouTubeLoungeStatus {
        let response: YouTubeLoungeStatus = try await sendJSON(
            method: "GET",
            url: try endpoint(baseURL, path: "api/youtube/lounge"),
            bearerToken: bearerToken,
            body: Optional<EmptyPayload>.none,
            timeout: 8
        )
        guard response.ok else {
            let message = response.error?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            throw QuackAPIError.httpError(
                statusCode: 200,
                message: message.isEmpty ? "YouTube TV Link is unavailable on this display." : message
            )
        }
        return response
    }

    public func fetchPinnedMusic(
        baseURL: URL,
        bearerToken: String
    ) async throws -> PinnedMusicList {
        try await sendJSON(
            method: "GET",
            url: try endpoint(baseURL, path: "api/music/pinned"),
            bearerToken: bearerToken,
            body: Optional<EmptyPayload>.none
        )
    }

    public func fetchDeviceLogs(
        baseURL: URL,
        bearerToken: String,
        severity: DeviceLogSeverityFilter,
        type: DeviceLogTypeFilter,
        timeframe: DeviceLogTimeframe,
        search: String?,
        limit: Int
    ) async throws -> DeviceLogsResponse {
        var query: [URLQueryItem] = [
            URLQueryItem(name: "severity", value: severity.rawValue),
            URLQueryItem(name: "type", value: type.rawValue),
            URLQueryItem(name: "timeframe", value: timeframe.rawValue),
            URLQueryItem(name: "limit", value: String(max(1, min(limit, 500))))
        ]
        if let q = search?.trimmingCharacters(in: .whitespacesAndNewlines), !q.isEmpty {
            query.append(URLQueryItem(name: "q", value: q))
        }
        return try await sendJSON(
            method: "GET",
            url: try endpoint(baseURL, path: "api/logs", query: query),
            bearerToken: bearerToken,
            body: Optional<EmptyPayload>.none,
            timeout: 15
        )
    }

    public func deletePinnedMusic(
        baseURL: URL,
        bearerToken: String,
        id: String
    ) async throws -> Bool {
        struct Wrapper: Decodable {
            let removed: Bool
        }
        let url = try endpoint(
            baseURL,
            path: "api/music/pinned",
            query: [URLQueryItem(name: "id", value: id)]
        )
        let resp: Wrapper = try await sendJSON(
            method: "DELETE",
            url: url,
            bearerToken: bearerToken,
            body: Optional<EmptyPayload>.none
        )
        return resp.removed
    }

    public func fetchHomeAssistantStatus(
        baseURL: URL,
        bearerToken: String
    ) async throws -> HomeAssistantStatusSnapshot {
        try await sendJSON(
            method: "GET",
            url: try endpoint(baseURL, path: "api/ha/status"),
            bearerToken: bearerToken,
            body: Optional<EmptyPayload>.none
        )
    }

    public func startHomeAssistantOAuth(
        baseURL: URL,
        bearerToken: String,
        hassURL: String,
        redirectURI: String = "quack://ha/callback"
    ) async throws -> HAOAuthStartResponse {
        struct Payload: Encodable {
            let hass_url: String
            let redirect_uri: String
        }
        return try await sendJSON(
            method: "POST",
            url: try endpoint(baseURL, path: "api/ha/oauth/start"),
            bearerToken: bearerToken,
            body: Payload(hass_url: hassURL, redirect_uri: redirectURI)
        )
    }

    public func connectHomeAssistantToken(
        baseURL: URL,
        bearerToken: String,
        hassURL: String,
        token: String
    ) async throws -> HomeAssistantStatusSnapshot {
        struct Payload: Encodable {
            let hass_url: String
            let token: String
        }
        struct Wrapper: Decodable {
            let home_assistant: HomeAssistantStatusSnapshot
        }
        let resp: Wrapper = try await sendJSON(
            method: "POST",
            url: try endpoint(baseURL, path: "api/ha/connect"),
            bearerToken: bearerToken,
            body: Payload(hass_url: hassURL, token: token),
            timeout: 20
        )
        return resp.home_assistant
    }

    public func disconnectHomeAssistant(
        baseURL: URL,
        bearerToken: String
    ) async throws -> HomeAssistantStatusSnapshot {
        struct Wrapper: Decodable {
            let home_assistant: HomeAssistantStatusSnapshot
        }
        let resp: Wrapper = try await sendJSON(
            method: "POST",
            url: try endpoint(baseURL, path: "api/ha/disconnect"),
            bearerToken: bearerToken,
            body: EmptyPayload()
        )
        return resp.home_assistant
    }

    // MARK: - Voice Memory & Paired Devices

    public func updateVoiceMemory(
        baseURL: URL,
        bearerToken: String,
        action: String,
        requestId: String? = nil
    ) async throws -> VoiceMemoryStatus {
        struct Payload: Encodable {
            let action: String
            let request: String?
        }
        return try await sendJSON(
            method: "POST",
            url: try endpoint(baseURL, path: "api/voice-memory"),
            bearerToken: bearerToken,
            body: Payload(action: action, request: requestId)
        )
    }

    public func renameDevice(baseURL: URL, bearerToken: String, id: String?, deviceName: String) async throws {
        struct Payload: Encodable {
            let id: String?
            let device_name: String
        }
        let name = deviceName.trimmingCharacters(in: .whitespacesAndNewlines)
        guard (1...48).contains(name.unicodeScalars.count) else {
            throw QuackAPIError.conflict("Enter a name up to 48 characters.")
        }
        _ = try await sendRaw(method: "POST", url: try endpoint(baseURL, path: "api/pair/devices/name"),
                              bearerToken: bearerToken, body: Payload(id: id, device_name: name))
    }

    public func setDeviceRole(
        baseURL: URL,
        bearerToken: String,
        deviceId: String,
        role: DeviceRole
    ) async throws {
        struct Payload: Encodable {
            let id: String
            let role: DeviceRole
        }
        _ = try await sendRaw(
            method: "POST",
            url: try endpoint(baseURL, path: "api/pair/devices/role"),
            bearerToken: bearerToken,
            body: Payload(id: deviceId, role: role)
        )
    }

    public func revokeDevice(baseURL: URL, bearerToken: String, deviceId: String) async throws {
        let url = try endpoint(
            baseURL,
            path: "api/pair/devices",
            query: [URLQueryItem(name: "id", value: deviceId)]
        )
        _ = try await sendRaw(method: "DELETE", url: url, bearerToken: bearerToken, body: Optional<EmptyPayload>.none)
    }

    // MARK: - Flock / Family Link

    public func createLinkInvite(
        baseURL: URL,
        bearerToken: String,
        scope: String
    ) async throws -> LinkInviteResponse {
        struct Payload: Encodable {
            let scope: String
        }
        return try await sendJSON(
            method: "POST",
            url: try endpoint(baseURL, path: "api/link/invite"),
            bearerToken: bearerToken,
            body: Payload(scope: scope)
        )
    }

    public func joinLinkPeer(
        baseURL: URL,
        bearerToken: String,
        peerURL: String,
        inviteCode: String,
        peerName: String?,
        scope: String
    ) async throws {
        struct Payload: Encodable {
            let peer_url: String
            let invite_code: String
            let peer_name: String?
            let scope: String
        }
        _ = try await sendRaw(
            method: "POST",
            url: try endpoint(baseURL, path: "api/link/join"),
            bearerToken: bearerToken,
            body: Payload(peer_url: peerURL, invite_code: inviteCode, peer_name: peerName, scope: scope)
        )
    }

    public func updateLinkPeer(
        baseURL: URL,
        bearerToken: String,
        peerId: String,
        capabilities: PeerCapabilities
    ) async throws {
        struct Payload: Encodable {
            let peer_id: String
            let share_events: Bool
            let share_photos: Bool
            let share_notes: Bool
            let sync_focus: Bool
            let sync_media: Bool
        }
        _ = try await sendRaw(
            method: "POST",
            url: try endpoint(baseURL, path: "api/link/update"),
            bearerToken: bearerToken,
            body: Payload(
                peer_id: peerId,
                share_events: capabilities.shareEvents,
                share_photos: capabilities.sharePhotos,
                share_notes: capabilities.shareNotes,
                sync_focus: capabilities.syncFocus,
                sync_media: capabilities.syncMedia
            )
        )
    }

    public func syncLinkedPeers(baseURL: URL, bearerToken: String, peerId: String? = nil) async throws -> LinkSyncResponse {
        struct Payload: Encodable {
            let peer_id: String?
        }
        return try await sendJSON(
            method: "POST",
            url: try endpoint(baseURL, path: "api/link/sync"),
            bearerToken: bearerToken,
            body: Payload(peer_id: peerId),
            timeout: 30
        )
    }

    public func unlinkPeer(baseURL: URL, bearerToken: String, peerId: String) async throws {
        let url = try endpoint(
            baseURL,
            path: "api/link/peer",
            query: [URLQueryItem(name: "id", value: peerId)]
        )
        _ = try await sendRaw(method: "DELETE", url: url, bearerToken: bearerToken, body: Optional<EmptyPayload>.none)
    }

    public func setSharedPhotoAlbums(
        baseURL: URL,
        bearerToken: String,
        albumSlugs: [String]
    ) async throws -> [String] {
        struct Payload: Encodable {
            let albums: [String]
        }
        struct Wrapper: Decodable {
            let shared_photo_albums: [String]
        }
        let resp: Wrapper = try await sendJSON(
            method: "POST",
            url: try endpoint(baseURL, path: "api/link/shared-albums"),
            bearerToken: bearerToken,
            body: Payload(albums: albumSlugs)
        )
        return resp.shared_photo_albums
    }

    // MARK: - Family Events & Notes

    public func addFamilyEvent(
        baseURL: URL,
        bearerToken: String,
        title: String,
        kind: String,
        month: Int,
        day: Int,
        year: Int?,
        shareWithLinked: Bool
    ) async throws {
        struct Payload: Encodable {
            let title: String
            let kind: String
            let month: Int
            let day: Int
            let year: Int?
            let share_with_linked: Bool
        }
        _ = try await sendRaw(
            method: "POST",
            url: try endpoint(baseURL, path: "api/family/events"),
            bearerToken: bearerToken,
            body: Payload(
                title: title,
                kind: kind,
                month: month,
                day: day,
                year: year,
                share_with_linked: shareWithLinked
            )
        )
    }

    public func deleteFamilyEvent(baseURL: URL, bearerToken: String, id: String) async throws {
        let url = try endpoint(
            baseURL,
            path: "api/family/events",
            query: [URLQueryItem(name: "id", value: id)]
        )
        _ = try await sendRaw(method: "DELETE", url: url, bearerToken: bearerToken, body: Optional<EmptyPayload>.none)
    }

    public func sendFamilyNote(
        baseURL: URL,
        bearerToken: String,
        peerId: String,
        text: String,
        fromName: String?
    ) async throws {
        struct Payload: Encodable {
            let peer_id: String
            let text: String
            let from_name: String?
        }
        _ = try await sendRaw(
            method: "POST",
            url: try endpoint(baseURL, path: "api/family/notes/send"),
            bearerToken: bearerToken,
            body: Payload(peer_id: peerId, text: text, from_name: fromName)
        )
    }

    public func dismissFamilyNote(baseURL: URL, bearerToken: String, id: String) async throws {
        struct Payload: Encodable {
            let id: String
        }
        _ = try await sendRaw(
            method: "POST",
            url: try endpoint(baseURL, path: "api/family/notes/dismiss"),
            bearerToken: bearerToken,
            body: Payload(id: id)
        )
    }

    // MARK: - Encrypted Backup

    public func fetchBackupStatus(baseURL: URL, bearerToken: String) async throws -> BackupStatusSnapshot {
        try await sendJSON(
            method: "GET",
            url: try endpoint(baseURL, path: "api/backup/status"),
            bearerToken: bearerToken,
            body: Optional<EmptyPayload>.none
        )
    }

    public func revealRecoveryKey(baseURL: URL, bearerToken: String) async throws -> RecoveryKeyRevealResponse {
        try await sendJSON(
            method: "POST",
            url: try endpoint(baseURL, path: "api/backup/recovery-key"),
            bearerToken: bearerToken,
            body: EmptyPayload()
        )
    }

    public func rotateRecoveryKey(
        baseURL: URL,
        bearerToken: String,
        currentRecoveryKey: String
    ) async throws -> RecoveryKeyRevealResponse {
        struct Payload: Encodable {
            let rotate: Bool
            let current_recovery_key: String
        }
        return try await sendJSON(
            method: "POST",
            url: try endpoint(baseURL, path: "api/backup/recovery-key"),
            bearerToken: bearerToken,
            body: Payload(rotate: true, current_recovery_key: currentRecoveryKey)
        )
    }

    public func generateBackupPullToken(baseURL: URL, bearerToken: String) async throws -> PullTokenResponse {
        try await sendJSON(
            method: "POST",
            url: try endpoint(baseURL, path: "api/backup/pull-token"),
            bearerToken: bearerToken,
            body: EmptyPayload()
        )
    }

    public func downloadLatestBackup(
        baseURL: URL,
        bearerToken: String,
        includePacks: Bool = false
    ) async throws -> Data {
        let query = includePacks ? [URLQueryItem(name: "include_packs", value: "1")] : []
        return try await sendRaw(
            method: "GET",
            url: try endpoint(baseURL, path: "api/backup/latest", query: query),
            bearerToken: bearerToken,
            body: Optional<EmptyPayload>.none,
            accept: "application/octet-stream",
            timeout: 60
        )
    }

    public func restoreBackup(
        baseURL: URL,
        bearerToken: String,
        archiveData: Data,
        recoveryKey: String
    ) async throws -> BackupRestoreResponse {
        let url = try endpoint(baseURL, path: "api/backup/restore")
        var request = URLRequest(url: url)
        request.httpMethod = "POST"
        request.timeoutInterval = 60
        request.setValue("ios-native", forHTTPHeaderField: "X-Quack-Client")
        request.setValue("application/octet-stream", forHTTPHeaderField: "Content-Type")
        request.setValue("application/json", forHTTPHeaderField: "Accept")
        request.setValue("Bearer \(bearerToken)", forHTTPHeaderField: "Authorization")
        request.setValue(recoveryKey.trimmingCharacters(in: .whitespacesAndNewlines), forHTTPHeaderField: "X-Quack-Recovery-Key")
        request.httpBody = archiveData

        let (data, http) = try await executeRequest(request)
        if (200..<300).contains(http.statusCode) {
            return try decode(BackupRestoreResponse.self, from: data)
        }
        throw mapHTTPError(statusCode: http.statusCode, data: data, url: url)
    }

    // MARK: - Internal Transport

    private struct EmptyPayload: Encodable {}

    private struct APIErrorEnvelope: Decodable {
        let error: String?
        let status: String?
        let alreadyRevealed: Bool?
        let locked: Bool?

        enum CodingKeys: String, CodingKey {
            case error, status, locked
            case alreadyRevealed = "already_revealed"
        }
    }

    private func endpoint(_ baseURL: URL, path: String, query: [URLQueryItem] = []) throws -> URL {
        let target = baseURL.appendingPathComponent(path)
        guard var components = URLComponents(url: target, resolvingAgainstBaseURL: false) else {
            throw QuackAPIError.invalidEndpoint
        }
        if !query.isEmpty {
            components.queryItems = query
        }
        guard let url = components.url else {
            throw QuackAPIError.invalidEndpoint
        }
        return url
    }

    private func sendJSON<Body: Encodable, Response: Decodable>(
        method: String,
        url: URL,
        bearerToken: String?,
        body: Body?,
        timeout: TimeInterval = 12,
        allowRedirects: Bool = true
    ) async throws -> Response {
        let data = try await sendRaw(
            method: method,
            url: url,
            bearerToken: bearerToken,
            body: body,
            timeout: timeout,
            allowRedirects: allowRedirects
        )
        return try decode(Response.self, from: data)
    }

    private func sendRaw<Body: Encodable>(
        method: String,
        url: URL,
        bearerToken: String?,
        body: Body?,
        accept: String = "application/json",
        timeout: TimeInterval = 12,
        allowRedirects: Bool = true
    ) async throws -> Data {
        var request = URLRequest(url: url)
        request.httpMethod = method
        request.timeoutInterval = timeout
        request.setValue("ios-native", forHTTPHeaderField: "X-Quack-Client")
        request.setValue(accept, forHTTPHeaderField: "Accept")
        if let bearerToken, !bearerToken.isEmpty {
            request.setValue("Bearer \(bearerToken)", forHTTPHeaderField: "Authorization")
        }
        if let body {
            request.setValue("application/json", forHTTPHeaderField: "Content-Type")
            request.httpBody = try encoder.encode(body)
        }

        let (data, http) = try await executeRequest(request, allowRedirects: allowRedirects)
        if (200..<300).contains(http.statusCode) {
            return data
        }
        throw mapHTTPError(statusCode: http.statusCode, data: data, url: url)
    }

    final class RejectRedirects: NSObject, URLSessionTaskDelegate {
        func urlSession(
            _ session: URLSession,
            task: URLSessionTask,
            willPerformHTTPRedirection response: HTTPURLResponse,
            newRequest request: URLRequest,
            completionHandler: @escaping @Sendable (URLRequest?) -> Void
        ) {
            completionHandler(nil)
        }
    }

    private func executeRequest(_ request: URLRequest, allowRedirects: Bool = true) async throws -> (Data, HTTPURLResponse) {
        let data: Data
        let response: URLResponse
        do {
            (data, response) = try await session.data(for: request, delegate: allowRedirects ? nil : RejectRedirects())
        } catch is CancellationError {
            throw CancellationError()
        } catch let urlError as URLError where urlError.code == .cancelled {
            throw CancellationError()
        } catch {
            throw QuackAPIError.transport(error.localizedDescription)
        }

        guard let http = response as? HTTPURLResponse else {
            throw QuackAPIError.transport("Invalid HTTP response from display.")
        }
        return (data, http)
    }

    private func mapHTTPError(statusCode: Int, data: Data, url: URL) -> QuackAPIError {
        let envelope = try? decoder.decode(APIErrorEnvelope.self, from: data)
        let message = envelope?.error ?? String(data: data, encoding: .utf8)?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        let lowerPath = url.path.lowercased()
        let lowerMsg = message.lowercased()

        switch statusCode {
        case 401:
            if lowerPath.hasSuffix("/api/auth/oauth/exchange") || lowerMsg.contains("oauth state") {
                return .oauthStateInvalid(message)
            }
            if lowerPath.hasSuffix("/api/pair/claim") || lowerMsg.contains("pairing code") {
                return .invalidPairingCode(message)
            }
            return .unauthorized
        case 403:
            if envelope?.status == "denied" || lowerMsg.contains("denied") {
                return .denied
            }
            if lowerMsg.contains("owner") {
                return .ownerRequired
            }
            return .httpError(statusCode: 403, message: message)
        case 409:
            if envelope?.alreadyRevealed == true || lowerPath.hasSuffix("/api/backup/recovery-key") && (envelope?.locked != nil || lowerMsg.contains("already")) {
                return .recoveryKeyAlreadyRevealed(locked: envelope?.locked ?? false, message: message)
            }
            return .conflict(message)
        case 410:
            return .expired
        case 429:
            return .rateLimited(message)
        default:
            return .httpError(statusCode: statusCode, message: message)
        }
    }

    private func decode<T: Decodable>(_ type: T.Type, from data: Data) throws -> T {
        do {
            return try decoder.decode(type, from: data)
        } catch {
            throw QuackAPIError.decodingFailed(error.localizedDescription)
        }
    }
}

// MARK: - Parent-approved Sounds

public protocol SoundRequestAPI: Sendable {
    func soundRequests(baseURL: URL, token: String) async throws -> [SoundRequest]
    func decideSoundRequest(baseURL: URL, token: String, request: String,
                            draft: String?, prepare: Bool) async throws
    func publishSounds(baseURL: URL, token: String, package: SoundPackage) async throws
}

extension QuackAPIClient: SoundRequestAPI {
    private struct SoundAck: Decodable { let ok: Bool }

    public func soundRequests(baseURL: URL, token: String) async throws -> [SoundRequest] {
        struct Inbox: Decodable { let requests: [SoundRequest] }
        let inbox: Inbox = try await sendJSON(
            method: "GET", url: try endpoint(baseURL, path: "api/sounds/requests"),
            bearerToken: token, body: Optional<EmptyPayload>.none, allowRedirects: false)
        return inbox.requests
    }

    public func decideSoundRequest(baseURL: URL, token: String, request: String,
                                   draft: String?, prepare: Bool) async throws {
        struct Decision: Encodable {
            let id: String
            let draft_id: String?
            let action: String
        }
        let ack: SoundAck = try await sendJSON(
            method: "POST", url: try endpoint(baseURL, path: "api/sounds/requests/decision"),
            bearerToken: token, body: Decision(id: request, draft_id: draft, action: prepare ? "prepare" : "decline"),
            allowRedirects: false)
        guard ack.ok else { throw QuackAPIError.denied }
    }

    public func publishSounds(baseURL: URL, token: String, package: SoundPackage) async throws {
        let ack: SoundAck = try await sendJSON(
            method: "POST", url: try endpoint(baseURL, path: "api/sounds/publish"),
            bearerToken: token, body: package, timeout: 30, allowRedirects: false)
        guard ack.ok else { throw QuackAPIError.denied }
    }
}
