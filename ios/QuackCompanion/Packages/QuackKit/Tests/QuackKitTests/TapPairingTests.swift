// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Foundation
import Testing
@testable import QuackKit

private actor FakePairingAPI: QuackAPIClientProtocol {
    var pollResponses: [Result<PairStatusResponse, Error>]
    var fetchInfoDelayNs: UInt64 = 0
    private var pollIndex = 0

    init(pollResponses: [Result<PairStatusResponse, Error>], fetchInfoDelayNs: UInt64 = 0) {
        self.pollResponses = pollResponses
        self.fetchInfoDelayNs = fetchInfoDelayNs
    }

    func fetchInfo(baseURL: URL, bearerToken: String?) async throws -> UnitInfoResponse {
        if fetchInfoDelayNs > 0 {
            try await Task.sleep(nanoseconds: fetchInfoDelayNs)
        }
        return UnitInfoResponse(name: "Bedroom", unitId: "unit-bedroom", friendlyUrl: baseURL.absoluteString, version: "0.3.2", paired: true, role: .owner)
    }

    func requestTapPairing(baseURL: URL, deviceName: String, preferredLanguages: [String], timeZone: String) async throws -> PairRequestResponse {
        PairRequestResponse(
            requestId: "req-1",
            verificationCode: "482 917",
            pollToken: "poll-1",
            expiresAt: UInt64(Date().addingTimeInterval(120).timeIntervalSince1970)
        )
    }

    func pollTapPairing(baseURL: URL, requestId: String, pollToken: String) async throws -> PairStatusResponse {
        let idx = min(pollIndex, pollResponses.count - 1)
        pollIndex += 1
        return try pollResponses[idx].get()
    }

    func claimQRPairing(baseURL: URL, code: String, deviceName: String, preferredLanguages: [String], timeZone: String) async throws -> PairClaimResponse {
        PairClaimResponse(paired: true, token: "tok-qr-1", bearerToken: nil, unitId: "unit-qr", unitName: "Office", name: "Office", device: nil, suggestedLanguage: nil)
    }

    func fetchState(baseURL: URL, bearerToken: String) async throws -> CompanionStateResponse { DemoFlockData.makeState(for: DemoFlockData.kitchenUnitId) }
    func invokeTool(baseURL: URL, bearerToken: String, tool: String, args: [String: JSONValue]) async throws -> Data { Data() }
    func fetchRecentEvents(baseURL: URL, bearerToken: String) async throws -> EventBusSnapshot { EventBusSnapshot() }
    func fetchPhotoThumb(baseURL: URL, bearerToken: String, albumSlug: String, filename: String) async throws -> Data { Data() }
    func fetchSyncedManifest(baseURL: URL, bearerToken: String, albumSlug: String) async throws -> SyncedAssetsManifest { SyncedAssetsManifest() }
    func updatePhotoFocalPoints(baseURL: URL, bearerToken: String, albumSlug: String, updates: [PhotoFocalUpdateItem]) async throws -> PhotoFocalBackfillResponse { PhotoFocalBackfillResponse() }
    func saveAIProviderKey(baseURL: URL, bearerToken: String, provider: String, apiKey: String) async throws -> AIAuthStatusSnapshot { AIAuthStatusSnapshot() }
    func disconnectAIProvider(baseURL: URL, bearerToken: String, provider: String) async throws -> AIAuthStatusSnapshot { AIAuthStatusSnapshot() }
    func startVoiceDeviceSignIn(baseURL: URL, bearerToken: String, kind: VoiceDeviceAuthKind) async throws -> VoiceDeviceCodeChallenge {
        VoiceDeviceCodeChallenge(kind: kind, userCode: "CODE-1234", verificationUrl: kind.defaultVerificationURL, intervalSecs: 5, expiresAt: 0)
    }
    func pollVoiceDeviceSignIn(baseURL: URL, bearerToken: String, kind: VoiceDeviceAuthKind) async throws -> VoiceDeviceCodePollResponse {
        VoiceDeviceCodePollResponse(ok: true, status: "pending")
    }
    func updateVoiceProviderPreferences(baseURL: URL, bearerToken: String, voiceProvider: String?, codexVoice: String?, xaiVoice: String?) async throws -> VoiceProviderPreferences {
        VoiceProviderPreferences(voiceProvider: voiceProvider ?? "auto", codexVoice: codexVoice ?? "sol", xaiVoice: xaiVoice ?? "ara")
    }
    func updateApiUsageBudget(baseURL: URL, bearerToken: String, monthlyBudgetUsd: Double?, budgetResetDay: Int?) async throws -> ApiUsageSnapshot { ApiUsageSnapshot(monthlyBudgetUsd: monthlyBudgetUsd, budgetResetDay: budgetResetDay ?? 1) }
    func startOAuth(baseURL: URL, bearerToken: String, provider: String, redirectURI: String) async throws -> OAuthStartResponse { OAuthStartResponse(provider: provider, authorizeUrl: "https://quack.example", state: "s", expiresAt: 0) }
    func exchangeOAuth(baseURL: URL, bearerToken: String, provider: String, state: String, code: String) async throws {}
    func updateVoiceMemory(baseURL: URL, bearerToken: String, action: String, requestId: String?) async throws -> VoiceMemoryStatus { VoiceMemoryStatus() }
    func setDeviceRole(baseURL: URL, bearerToken: String, deviceId: String, role: DeviceRole) async throws {}
    func revokeDevice(baseURL: URL, bearerToken: String, deviceId: String) async throws {}
    func createLinkInvite(baseURL: URL, bearerToken: String, scope: String) async throws -> LinkInviteResponse { LinkInviteResponse(code: "C", scope: scope, unitId: "u", unitName: "K", expiresAtUnix: 0, inviteUrl: nil) }
    func joinLinkPeer(baseURL: URL, bearerToken: String, peerURL: String, inviteCode: String, peerName: String?, scope: String) async throws {}
    func updateLinkPeer(baseURL: URL, bearerToken: String, peerId: String, capabilities: PeerCapabilities) async throws {}
    func syncLinkedPeers(baseURL: URL, bearerToken: String, peerId: String?) async throws -> LinkSyncResponse { LinkSyncResponse() }
    func unlinkPeer(baseURL: URL, bearerToken: String, peerId: String) async throws {}
    func setSharedPhotoAlbums(baseURL: URL, bearerToken: String, albumSlugs: [String]) async throws -> [String] { albumSlugs }
    func addFamilyEvent(baseURL: URL, bearerToken: String, title: String, kind: String, month: Int, day: Int, year: Int?, shareWithLinked: Bool) async throws {}
    func deleteFamilyEvent(baseURL: URL, bearerToken: String, id: String) async throws {}
    func sendFamilyNote(baseURL: URL, bearerToken: String, peerId: String, text: String, fromName: String?) async throws {}
    func dismissFamilyNote(baseURL: URL, bearerToken: String, id: String) async throws {}
    func fetchBackupStatus(baseURL: URL, bearerToken: String) async throws -> BackupStatusSnapshot { BackupStatusSnapshot() }
    func revealRecoveryKey(baseURL: URL, bearerToken: String) async throws -> RecoveryKeyRevealResponse { RecoveryKeyRevealResponse(revealed: false, locked: false) }
    func rotateRecoveryKey(baseURL: URL, bearerToken: String, currentRecoveryKey: String) async throws -> RecoveryKeyRevealResponse { RecoveryKeyRevealResponse(revealed: true, rotated: true, recoveryKey: "ROT-1") }
    func generateBackupPullToken(baseURL: URL, bearerToken: String) async throws -> PullTokenResponse { PullTokenResponse(token: nil, pullToken: nil, pullUrl: nil) }
    func downloadLatestBackup(baseURL: URL, bearerToken: String, includePacks: Bool) async throws -> Data { Data() }
    func restoreBackup(baseURL: URL, bearerToken: String, archiveData: Data, recoveryKey: String) async throws -> BackupRestoreResponse { BackupRestoreResponse(ok: true) }
    func startMusicAccountLink(baseURL: URL, bearerToken: String, provider: String) async throws -> MusicLinkChallenge { throw QuackAPIError.invalidEndpoint }
    func finishMusicAccountLink(baseURL: URL, bearerToken: String, challengeId: String, code: String?) async throws -> MusicLinkResult { throw QuackAPIError.invalidEndpoint }
    func fetchHomeAssistantStatus(baseURL: URL, bearerToken: String) async throws -> HomeAssistantStatusSnapshot { HomeAssistantStatusSnapshot() }
    func startHomeAssistantOAuth(baseURL: URL, bearerToken: String, hassURL: String, redirectURI: String) async throws -> HAOAuthStartResponse {
        HAOAuthStartResponse(hassUrl: hassURL, authorizeUrl: "\(hassURL)/auth/authorize", clientId: baseURL.absoluteString, state: "s", expiresAt: 0)
    }
    func connectHomeAssistantToken(baseURL: URL, bearerToken: String, hassURL: String, token: String) async throws -> HomeAssistantStatusSnapshot { HomeAssistantStatusSnapshot(configured: true, linked: true, source: "token", hassUrl: hassURL) }
    func disconnectHomeAssistant(baseURL: URL, bearerToken: String) async throws -> HomeAssistantStatusSnapshot { HomeAssistantStatusSnapshot() }
    func fetchYouTubePolicy(baseURL: URL, bearerToken: String) async throws -> YouTubePolicySnapshot { YouTubePolicySnapshot() }
    func updateYouTubePolicy(baseURL: URL, bearerToken: String, _ update: YouTubePolicyUpdate) async throws -> YouTubePolicySnapshot { YouTubePolicySnapshot() }
    func playYouTube(baseURL: URL, bearerToken: String, url: String, videoID: String?, positionSecs: UInt64?) async throws -> YouTubePlayResponse { YouTubePlayResponse(ok: true, videoID: videoID, title: "Test", status: "playing") }
    func fetchYouTubeLounge(baseURL: URL, bearerToken: String) async throws -> YouTubeLoungeStatus { YouTubeLoungeStatus(ok: true, dialName: "Quack", pairingCode: "123 456 789 012", connected: true) }
    func fetchPinnedMusic(baseURL: URL, bearerToken: String) async throws -> PinnedMusicList { PinnedMusicList() }
    func deletePinnedMusic(baseURL: URL, bearerToken: String, id: String) async throws -> Bool { true }
    func fetchDeviceLogs(baseURL: URL, bearerToken: String, severity: DeviceLogSeverityFilter, type: DeviceLogTypeFilter, timeframe: DeviceLogTimeframe, search: String?, limit: Int) async throws -> DeviceLogsResponse { DeviceLogsResponse() }
}

@Suite("Nest-Style Zero-QR Tap Pairing State Machine")
struct TapPairingTests {
    @Test("Splits 6-digit verification code into two 3-digit split-flap plates")
    func splitFlapFormatting() {
        let spaced = PairRequestResponse(requestId: "r", verificationCode: "482 917", pollToken: "p", expiresAt: 100)
        #expect(spaced.splitFlapGroups.0 == "482")
        #expect(spaced.splitFlapGroups.1 == "917")

        let compact = PairRequestResponse(requestId: "r", verificationCode: "019842", pollToken: "p", expiresAt: 100)
        #expect(compact.splitFlapGroups.0 == "019")
        #expect(compact.splitFlapGroups.1 == "842")
    }

    @Test("Pending then approved persists bearer token and registers paired unit")
    @MainActor
    func pendingToApprovedFlow() async throws {
        let tokenStore = InMemoryTokenStore()
        let suite = UserDefaults(suiteName: "quack.test.pair.\(UUID().uuidString)")!
        let unitStore = UnitStore(defaults: suite, tokenStore: tokenStore)

        let fakeAPI = FakePairingAPI(pollResponses: [
            .success(PairStatusResponse(status: "pending")),
            .success(PairStatusResponse(status: "approved", paired: true, token: "tok-live-1"))
        ])
        let controller = TapPairingController(apiClient: fakeAPI, pollIntervalNanoseconds: 10_000_000)
        let discovered = DiscoveredUnit(id: "bedroom-svc", serviceName: "Bedroom", friendlyName: "Bedroom", host: "192.0.2.12", port: 8080)

        controller.startPairing(unit: discovered, deviceName: "iPhone", unitStore: unitStore)

        for _ in 0..<40 {
            if case .approved = controller.phase { break }
            try await Task.sleep(nanoseconds: 20_000_000)
        }

        guard case .approved(let saved) = controller.phase else {
            Issue.record("Expected approved phase, got \(controller.phase)")
            return
        }
        #expect(saved.id == "unit-bedroom")
        #expect(saved.friendlyName == "Bedroom")
        #expect(saved.lastKnownVersion == "0.3.2")
        #expect(unitStore.token(for: saved.id) == "tok-live-1")
    }

    @Test("Denied pairing transitions cleanly to .denied without saving token")
    @MainActor
    func deniedFlow() async throws {
        let tokenStore = InMemoryTokenStore()
        let suite = UserDefaults(suiteName: "quack.test.deny.\(UUID().uuidString)")!
        let unitStore = UnitStore(defaults: suite, tokenStore: tokenStore)

        let fakeAPI = FakePairingAPI(pollResponses: [.failure(QuackAPIError.denied)])
        let controller = TapPairingController(apiClient: fakeAPI, pollIntervalNanoseconds: 10_000_000)
        let discovered = DiscoveredUnit(id: "bedroom-svc", serviceName: "Bedroom", friendlyName: "Bedroom", host: "192.0.2.12", port: 8080)

        controller.startPairing(unit: discovered, deviceName: "iPhone", unitStore: unitStore)

        for _ in 0..<30 {
            if controller.phase == .denied { break }
            try await Task.sleep(nanoseconds: 20_000_000)
        }
        #expect(controller.phase == .denied)
        #expect(unitStore.savedUnits.isEmpty)
    }

    @Test("Secondary QR URL parser accepts http/https pair links and rejects invalid links")
    func qrURLParser() {
        let valid = ParsedPairingQR.parse("http://192.0.2.42:8080/?pair=0123456789abcdef&name=Kitchen")
        #expect(valid?.code == "0123456789abcdef")
        #expect(valid?.unitName == "Kitchen")
        #expect(valid?.baseURL.absoluteString == "http://192.0.2.42:8080/")

        // Fragment-secret HTTP(S) link and `quack://pair` deep link (t3code pattern).
        let fragmentLink = ParsedPairingQR.parse("https://kitchen.tail999.ts.net/#code=deadbeef01&name=Kitchen")
        #expect(fragmentLink?.code == "deadbeef01")
        #expect(fragmentLink?.baseURL.absoluteString == "https://kitchen.tail999.ts.net/")

        let deepLink = ParsedPairingQR.parse("quack://pair?host=https://kitchen.tail999.ts.net&name=Kitchen#code=cafebabe22")
        #expect(deepLink?.code == "cafebabe22")
        #expect(deepLink?.unitName == "Kitchen")
        #expect(deepLink?.baseURL.absoluteString == "https://kitchen.tail999.ts.net/")

        #expect(ParsedPairingQR.parse("ftp://192.0.2.42/?pair=abc") == nil)
        #expect(ParsedPairingQR.parse("http://192.0.2.42:8080/") == nil)
        #expect(ParsedPairingQR.parse("quack://pair?host=ftp://evil.example#code=abc") == nil)
        #expect(ParsedPairingQR.parse("not-a-url") == nil)
    }

    @Test("Cancelling tap pairing during post-approval fetchInfo never persists bearer token")
    @MainActor
    func cancelDuringFetchInfoNeverPersistsToken() async throws {
        let tokenStore = InMemoryTokenStore()
        let suite = UserDefaults(suiteName: "quack.test.cancel.\(UUID().uuidString)")!
        let unitStore = UnitStore(defaults: suite, tokenStore: tokenStore)

        let fakeAPI = FakePairingAPI(
            pollResponses: [.success(PairStatusResponse(status: "approved", paired: true, token: "tok-cancel-1"))],
            fetchInfoDelayNs: 120_000_000
        )
        let controller = TapPairingController(apiClient: fakeAPI, pollIntervalNanoseconds: 10_000_000)
        let discovered = DiscoveredUnit(id: "bedroom-svc", serviceName: "Bedroom", friendlyName: "Bedroom", host: "192.0.2.12", port: 8080)

        controller.startPairing(unit: discovered, deviceName: "iPhone", unitStore: unitStore)
        try await Task.sleep(nanoseconds: 45_000_000)
        controller.cancel()
        try await Task.sleep(nanoseconds: 150_000_000)

        #expect(unitStore.savedUnits.isEmpty)
        #expect(tokenStore.loadToken(for: "unit-bedroom") == nil)
    }
}
