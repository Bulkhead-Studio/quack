// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Foundation
import Testing
@testable import QuackKit

private final class MockURLProtocol: URLProtocol, @unchecked Sendable {
    private static let lock = NSLock()
    private nonisolated(unsafe) static var handler: (@Sendable (URLRequest) throws -> (HTTPURLResponse, Data))?

    static func setHandler(_ block: (@Sendable (URLRequest) throws -> (HTTPURLResponse, Data))?) {
        lock.lock()
        handler = block
        lock.unlock()
    }

    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }

    override func startLoading() {
        Self.lock.lock()
        let currentHandler = Self.handler
        Self.lock.unlock()
        guard let currentHandler else {
            client?.urlProtocol(self, didFailWithError: URLError(.badServerResponse))
            return
        }
        do {
            let (response, data) = try currentHandler(request)
            client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
            client?.urlProtocol(self, didLoad: data)
            client?.urlProtocolDidFinishLoading(self)
        } catch {
            client?.urlProtocol(self, didFailWithError: error)
        }
    }

    override func stopLoading() {}
}

@Suite("QuackAPIClient REST & Security Contract", .serialized)
struct APIClientTests {
    private func makeClient() -> QuackAPIClient {
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [MockURLProtocol.self]
        return QuackAPIClient(session: URLSession(configuration: config))
    }

    private let baseURL = URL(string: "http://192.0.2.10:8080/")!

    @Test("Sound requests reserve locally and publish only approved pairs with the display owner credential")
    func soundRequestWireFormat() async throws {
        let draftID = UUID().uuidString.lowercased()
        MockURLProtocol.setHandler { request in
            #expect(request.value(forHTTPHeaderField: "Authorization") == "Bearer owner-test")
            #expect(request.value(forHTTPHeaderField: "xi-api-key") == nil)
            let data: Data
            switch (request.httpMethod, request.url?.path) {
            case ("GET", "/api/sounds/requests"):
                data = Data(#"{"requests":[{"id":"q","pack_id":"bird","name":"bird","more":true,"hebrew":"ציפור","category":"animals","draft_id":null}]}"#.utf8)
            case ("POST", "/api/sounds/requests/decision"):
                let body = try JSONDecoder().decode([String: String].self, from: Self.readRequestBody(request))
                #expect(body == ["id":"q","action":"prepare","draft_id":draftID])
                data = Data(#"{"ok":true}"#.utf8)
            case ("POST", "/api/sounds/publish"):
                let body = try JSONSerialization.jsonObject(with: Self.readRequestBody(request)) as! [String:Any]
                #expect(Set(body.keys) == ["request_id","draft_id","pack_id","name","english","hebrew","category","clips"])
                #expect(body["draft_id"] as? String == draftID)
                #expect(body["request_id"] as? String == "q")
                #expect(body["pack_id"] as? String == "bird")
                let clips = try #require(body["clips"] as? [[String:Any]])
                #expect(clips.count == 2)
                #expect(clips[0]["image_source"] as? String == "import")
                #expect(clips[0]["audio"] as? String == "AQ==")
                #expect(clips[1]["hebrew"] as? String == "ינשוף")
                data = Data(#"{"ok":true,"installed":false}"#.utf8)
            default:
                throw URLError(.badURL)
            }
            return (HTTPURLResponse(url: request.url!, statusCode: 200, httpVersion: nil, headerFields: nil)!, data)
        }
        defer { MockURLProtocol.setHandler(nil) }
        let client = makeClient()
        let token = "owner-test"
        let rows = try await client.soundRequests(baseURL: baseURL, token: token)
        let row = try #require(rows.first)
        #expect(row.more && row.packID == "bird" && row.hebrew == "ציפור")
        try await client.decideSoundRequest(baseURL: baseURL, token: token, request: row.id,
                                           draft: draftID, prepare: true)
        let pairs = [
            SoundPair(english: "Crow", hebrew: "עורב", subtype: true, audio: Data([1]), image: Data([2])),
            SoundPair(english: "Owl", hebrew: "ינשוף", subtype: true, audio: Data([3]), image: Data([4]))
        ]
        let package = SoundPackage(requestID: row.id, draftID: draftID, packID: row.packID,
                                   name: row.name, english: "Bird", hebrew: "ציפור", category: "animals", clips: pairs)
        try await client.publishSounds(baseURL: baseURL, token: token, package: package)
    }

    @Test("Image provider is optional on older displays and round-trips separately from voice")
    func imageProviderCoding() throws {
        let decoder = JSONDecoder()
        let legacy = try decoder.decode(DeviceSettingsSnapshot.self, from: Data("{}".utf8))
        #expect(legacy.imageProvider == nil)
        let encoded = try JSONEncoder().encode(legacy)
        let fields = try decoder.decode([String: JSONValue].self, from: encoded)
        #expect(fields["image_provider"] == nil)

        let payload = Data(#"{"image_provider":"openai","voice_provider":"xai_grok"}"#.utf8)
        let settings = try decoder.decode(DeviceSettingsSnapshot.self, from: payload)
        #expect(settings.imageProvider == "openai")
        #expect(settings.voiceProvider == "xai_grok")
        let output = try decoder.decode([String: JSONValue].self, from: JSONEncoder().encode(settings))
        #expect(output["image_provider"] == .string("openai"))
    }

    @Test("Image patches leave voice, home overrides and other displays alone")
    func imageProviderPatch() async throws {
        let demo = DemoQuackAPIClient()
        let otherURL = URL(string: "http://192.0.2.11:8080/")!
        _ = try await demo.updateVoiceProviderPreferences(
            baseURL: baseURL, bearerToken: "demo", voiceProvider: "openai_codex",
            codexVoice: "arbor", xaiVoice: "eve"
        )
        var expected = try await demo.fetchState(baseURL: baseURL, bearerToken: "demo").settings.settings
        let other = try await demo.fetchState(baseURL: otherURL, bearerToken: "demo").settings.settings
        #expect(expected.imageProvider == "auto")
        #expect(ImageProviderOption.allCases.map(\.rawValue) == ["auto", "gemini", "openai", "xai"])
        for option in [ImageProviderOption.gemini, .openai, .xai, .auto] {
            #expect(option.settingsPatch == ["image_provider": .string(option.rawValue)])
            _ = try await demo.invokeTool(
                baseURL: baseURL, bearerToken: "demo", tool: "settings.patch", args: option.settingsPatch
            )
            expected.imageProvider = option.rawValue
            expected.revision += 1
            let updated = try await demo.fetchState(baseURL: baseURL, bearerToken: "demo")
            let sibling = try await demo.fetchState(baseURL: otherURL, bearerToken: "demo")
            #expect(updated.settings.settings == expected)
            #expect(sibling.settings.settings == other)
        }
    }

    @Test("Spotify links only with a trusted HTTPS PKCE challenge bound to the native redirect")
    func musicSpotifyOriginAndState() throws {
        let query = "response_type=code&code_challenge_method=S256&code_challenge=\(String(repeating: "a", count: 43))&state=abc&redirect_uri=quack-spotify%3A%2F%2Foauth%2Fcallback"
        func challenge(_ raw: String) -> MusicLinkChallenge {
            MusicLinkChallenge(challengeId: "abc", providerId: "spotify", authMethod: .spotify, qrUrl: raw)
        }
        let good = "https://accounts.spotify.com/authorize?\(query)"
        #expect(try OAuthValidator.validateMusicLinkURL(challenge(good))?.host == "accounts.spotify.com")
        for raw in [
            "http://accounts.spotify.com/authorize?\(query)",
            "https://accounts.spotify.com:8443/authorize?\(query)",
            "https://accounts.spotify.com.ha.example/authorize?\(query)",
            "https://user@accounts.spotify.com/authorize?\(query)",
            "https://accounts.spotify.com/other?\(query)",
            good + "&state=duplicate",
            good.replacingOccurrences(of: "quack-spotify", with: "another-app")
        ] {
            #expect(throws: OAuthValidationError.self) {
                try OAuthValidator.validateMusicLinkURL(challenge(raw))
            }
        }
    }

    @Test("Music link routes carry Owner credentials and keep the device code on the display")
    func musicLinkRequests() async throws {
        MockURLProtocol.setHandler { req in
            #expect(req.httpMethod == "POST")
            #expect(req.value(forHTTPHeaderField: "Authorization") == "Bearer owner-test")
            let data: Data
            switch req.url?.path {
            case "/api/music/link/start":
                data = Data(#"{"challenge_id":"session","provider_id":"youtube_music","auth_method":"device_code_qr","qr_url":"https://www.google.com/device","user_code":"ABCD-EFGH","instructions":"Enter your code."}"#.utf8)
            case "/api/music/link/finish":
                data = Data(#"{"status":"linked"}"#.utf8)
            default:
                throw URLError(.badURL)
            }
            return (HTTPURLResponse(url: req.url!, statusCode: 200, httpVersion: nil, headerFields: nil)!, data)
        }
        defer { MockURLProtocol.setHandler(nil) }
        let client = makeClient()
        let challenge = try await client.startMusicAccountLink(baseURL: baseURL, bearerToken: "owner-test", provider: "youtube_music")
        #expect(challenge.challengeId == "session")
        #expect(challenge.userCode == "ABCD-EFGH")
        let result = try await client.finishMusicAccountLink(baseURL: baseURL, bearerToken: "owner-test", challengeId: "session", code: nil)
        #expect(result.status == .linked)
    }

    @Test("Flock status decodes secure links and per-unit revision acknowledgement")
    func homeAssistantFlockStatus() throws {
        let data = Data(#"{"configured":true,"flock_revision":{"timestamp_ms":123,"unit_id":"source"},"flock_peers":[{"unit_id":"peer","name":"Living Room","secure":true,"synced":false},{"unit_id":"old","name":"Guest Room","secure":false,"synced":false}]}"#.utf8)
        let status = try JSONDecoder().decode(HomeAssistantStatusSnapshot.self, from: data)
        let revision = try #require(status.flockRevision)
        #expect(status.flockPeers[0].syncState(source: revision, peer: nil) == .pending)
        #expect(status.flockPeers[0].syncState(source: revision, peer: .init(configured: true, flockRevision: revision)) == .synced)
        #expect(status.flockPeers[1].syncState(source: revision, peer: nil) == .secureLinkNeeded)
        #expect(try JSONDecoder().decode(HomeAssistantStatusSnapshot.self, from: Data("{}".utf8)).flockPeers.isEmpty)
    }

    @Test("fetchInfo sends ios-native header and decodes version + capabilities")
    func fetchInfoDecodesRealPayload() async throws {
        MockURLProtocol.setHandler { req in
            #expect(req.value(forHTTPHeaderField: "X-Quack-Client") == "ios-native")
            #expect(req.url?.path == "/api/info")
            let body = Data(#"""
            {
              "name": "Kitchen",
              "unit_id": "u-kitchen-1",
              "friendly_url": "http://kitchen.quack.example:8080",
              "version": "0.3.2",
              "paired": false,
              "role": null,
              "capabilities": {
                "photos": true,
                "oauth": true,
                "tools": true,
                "backup": true,
                "family": true,
                "linked_units": true
              }
            }
            """#.utf8)
            let resp = HTTPURLResponse(url: req.url!, statusCode: 200, httpVersion: "HTTP/1.1", headerFields: nil)!
            return (resp, body)
        }
        defer { MockURLProtocol.setHandler(nil) }

        let client = makeClient()
        let info = try await client.fetchInfo(baseURL: baseURL)
        #expect(info.name == "Kitchen")
        #expect(info.unitId == "u-kitchen-1")
        #expect(info.version == "0.3.2")
        #expect(info.paired == false)
        #expect(info.capabilities.photos == true)
        #expect(info.capabilities.photoFocal == false)
        #expect(info.capabilities.linkedUnits == true)

        MockURLProtocol.setHandler { req in
            let body = Data(#"""
            {
              "name": "Kitchen",
              "version": "0.3.3",
              "paired": true,
              "capabilities": {
                "photos": true,
                "photo_focal": true,
                "linked_units": true
              }
            }
            """#.utf8)
            let resp = HTTPURLResponse(url: req.url!, statusCode: 200, httpVersion: "HTTP/1.1", headerFields: nil)!
            return (resp, body)
        }
        let modernInfo = try await client.fetchInfo(baseURL: baseURL)
        #expect(modernInfo.capabilities.photoFocal == true)
    }

    @Test("fetchState attaches Authorization Bearer token and decodes full state")
    func fetchStateDecodesCompanionState() async throws {
        let testTok = "tok-unit-1"
        MockURLProtocol.setHandler { req in
            #expect(req.value(forHTTPHeaderField: "Authorization") == "Bearer \(testTok)")
            #expect(req.value(forHTTPHeaderField: "X-Quack-Client") == "ios-native")
            let body = Data(#"""
            {
              "unit": {"name": "Kitchen", "unit_id": "u-1", "friendly_url": "http://kitchen.quack.example:8080"},
              "device": {"active_app": "photos", "clock_face": "flip", "accent": "citrus", "palette": "citrus", "volume": 65, "brightness": 80, "night_mode": false, "focus_mode": "off", "muted": false, "revision": 14, "active_timers": 0, "home_configured": true, "linked_units_count": 1},
              "settings": {"settings": {"revision": 14, "volume": 65, "brightness": 80, "night_mode": false, "focus_mode": "off", "clock_face": "flip", "accent": "citrus", "muted": false, "active_app": "photos", "orientation_mode": "auto", "locale": {"ui_language": "en", "spoken_languages": ["en", "he"], "follow_spoken_language": true}, "wake_sensitivity": "normal", "active_wake_words": ["hey_quack"], "screensaver_enabled": true, "screensaver_idle_seconds": 60, "screensaver_slide_seconds": 18, "screensaver_style": "memories", "screensaver_album_mix": "alternate", "screensaver_show_clock": true, "screensaver_show_caption": true, "screensaver_on_this_day": true, "presence_auto_wake": true, "presence_dark_sleep": false, "presence_wave_gestures": true, "morning_weather_enabled": true, "weather_location_name": "Tel Aviv"}, "undo_depth": 2},
              "screensaver": {"enabled": true, "active": true, "paused": false, "style": "memories", "slide_seconds": 18, "idle_seconds": 60, "album_mix": "alternate", "show_clock": true, "show_caption": true, "on_this_day_priority": true, "on_this_day_count": 3, "selected_albums": ["companion_fam"], "albums": [{"id": "companion_fam", "label": "Family", "kind": "local_folder", "enabled": true, "priority": 10, "photo_count": 12, "cached_count": 12}], "photo_count": 12, "hidden_count": 0, "hidden_people": []},
              "music": {"default_provider": "spotify", "providers": [{"id": "spotify", "name": "Spotify", "is_default": true, "accounts": []}]},
              "wake": {"models": [{"id": "hey_quack", "phrase": "Hey Quack", "engine": "mww", "active": true}], "active": ["hey_quack"], "sensitivity": "normal"},
              "auth": {"providers": [{"id": "gemini", "label": "Google Gemini", "configured": true, "source": "saved", "hint": "...abcd"}]},
              "current_device": {"id": "d-1", "device_name": "My iPhone", "role": "owner"},
              "paired_devices": [{"id": "d-1", "device_name": "My iPhone", "client_kind": "ios", "role": "owner", "paired_at": 100, "last_seen_at": 200}],
              "voice_memory": {"enabled": true, "room_listening": true, "available": true, "consent": "enrolled"},
              "family": {"unit_id": "u-1", "unit_name": "Kitchen", "events": [], "notes": [], "peers": [], "shared_photo_albums": ["fam"]}
            }
            """#.utf8)
            let resp = HTTPURLResponse(url: req.url!, statusCode: 200, httpVersion: "HTTP/1.1", headerFields: nil)!
            return (resp, body)
        }
        defer { MockURLProtocol.setHandler(nil) }

        let client = makeClient()
        let state = try await client.fetchState(baseURL: baseURL, bearerToken: testTok)
        #expect(state.unit.name == "Kitchen")
        #expect(state.settings.settings.revision == 14)
        #expect(state.settings.settings.wakeChime == true)
        #expect(state.settings.settings.resolvedPalette == .citrus)
        #expect(state.screensaver.albums.count == 1)
        #expect(state.screensaver.albums[0].companionSlug == "fam")
        #expect(state.isOwner == true)
    }

    @Test("Voice feedback settings preserve defaults on older displays and round-trip independently")
    func voiceFeedbackCoding() throws {
        let omitted = try JSONDecoder().decode(DeviceSettingsSnapshot.self, from: Data("{}".utf8))
        #expect(omitted.wakeChime == true)
        #expect(omitted.thinkingChime == true)
        #expect(omitted.conversationEndChime == false)

        let legacy = try JSONDecoder().decode(
            DeviceSettingsSnapshot.self,
            from: Data(#"{"wake_chime": false}"#.utf8)
        )
        #expect(legacy.wakeChime == false)
        #expect(legacy.thinkingChime == true)
        #expect(legacy.conversationEndChime == false)

        let settings = try JSONDecoder().decode(
            DeviceSettingsSnapshot.self,
            from: Data(#"{"wake_chime": true, "thinking_chime": false, "conversation_end_chime": true}"#.utf8)
        )
        #expect(settings.wakeChime == true)
        #expect(settings.thinkingChime == false)
        #expect(settings.conversationEndChime == true)
        let fields = try JSONDecoder().decode([String: JSONValue].self, from: JSONEncoder().encode(settings))
        #expect(fields["wake_chime"] == .bool(true))
        #expect(fields["thinking_chime"] == .bool(false))
        #expect(fields["conversation_end_chime"] == .bool(true))
    }

    @Test("Changing voice feedback on one display leaves its wake sound and other displays alone")
    func voiceFeedbackPatch() async throws {
        let demo = DemoQuackAPIClient()
        let otherURL = URL(string: "http://192.0.2.11:8080/")!
        var expected = try await demo.fetchState(baseURL: baseURL, bearerToken: "demo").settings.settings
        let other = try await demo.fetchState(baseURL: otherURL, bearerToken: "demo").settings.settings
        _ = try await demo.invokeTool(
            baseURL: baseURL, bearerToken: "demo", tool: "settings.patch",
            args: ["thinking_chime": .bool(false), "conversation_end_chime": .bool(true)]
        )
        expected.thinkingChime = false
        expected.conversationEndChime = true
        expected.revision += 1
        let updated = try await demo.fetchState(baseURL: baseURL, bearerToken: "demo")
        let sibling = try await demo.fetchState(baseURL: otherURL, bearerToken: "demo")
        #expect(updated.settings.settings == expected)
        #expect(sibling.settings.settings == other)
    }

    @Test("Music rows offer account linking only when the provider supports it")
    func musicProviderAccountLinkCapability() throws {
        let providers = try JSONDecoder().decode([MusicProviderSummary].self, from: Data(#"""
        [
          {"id":"youtube","supports_account_link":false},
          {"id":"youtube"},
          {"id":"spotify"},
          {"id":"custom-youtube-music","kind":"youtube_music"},
          {"id":"apple_music","supports_account_link":true},
          {"id":"spotify","supports_account_link":false}
        ]
        """#.utf8))
        #expect(providers.map(\.supportsAccountLink) == [false, false, true, true, true, false])
        #expect(providers.map(\.accountLinkTitle) == [nil, nil, "Link", "Link", "Set Up", nil])
        #expect(providers[0].accountStatusText == "Built in")
        #expect(providers[2].accountStatusText == "Not linked")
    }

    @Test("HTTP 401, 403 owner-only, and 429 map to structured QuackAPIError")
    func mapsErrorStatusesCleanly() async throws {
        let client = makeClient()

        MockURLProtocol.setHandler { req in
            let resp = HTTPURLResponse(url: req.url!, statusCode: 401, httpVersion: "HTTP/1.1", headerFields: nil)!
            return (resp, Data(#"{"error":"authentication required"}"#.utf8))
        }
        await #expect(throws: QuackAPIError.unauthorized) {
            _ = try await client.fetchState(baseURL: baseURL, bearerToken: "tok-bad")
        }

        MockURLProtocol.setHandler { req in
            let resp = HTTPURLResponse(url: req.url!, statusCode: 403, httpVersion: "HTTP/1.1", headerFields: nil)!
            return (resp, Data(#"{"error":"owner role required"}"#.utf8))
        }
        await #expect(throws: QuackAPIError.ownerRequired) {
            _ = try await client.fetchBackupStatus(baseURL: baseURL, bearerToken: "tok-mem")
        }

        MockURLProtocol.setHandler { req in
            let resp = HTTPURLResponse(url: req.url!, statusCode: 429, httpVersion: "HTTP/1.1", headerFields: nil)!
            return (resp, Data(#"{"error":"a pairing request is already pending on the display"}"#.utf8))
        }
        do {
            _ = try await client.requestTapPairing(baseURL: baseURL, deviceName: "iPhone", preferredLanguages: ["en"], timeZone: "UTC")
            Issue.record("Expected rateLimited error")
        } catch let error as QuackAPIError {
            if case .rateLimited(let msg) = error {
                #expect(msg.contains("already pending"))
            } else {
                Issue.record("Unexpected error: \(error)")
            }
        }
        MockURLProtocol.setHandler(nil)
    }

    @Test("Distinguishes OAuth state 401, pairing code 401, and backup 409 already_revealed from bearer expiry")
    func distinguishesSpecializedErrorResponses() async throws {
        let client = makeClient()

        MockURLProtocol.setHandler { req in
            let resp = HTTPURLResponse(url: req.url!, statusCode: 401, httpVersion: "HTTP/1.1", headerFields: nil)!
            return (resp, Data(#"{"error":"invalid or expired oauth state"}"#.utf8))
        }
        await #expect(throws: QuackAPIError.oauthStateInvalid("invalid or expired oauth state")) {
            try await client.exchangeOAuth(baseURL: baseURL, bearerToken: "tok-1", provider: "openai", state: "st-1", code: "cd-1")
        }

        MockURLProtocol.setHandler { req in
            let resp = HTTPURLResponse(url: req.url!, statusCode: 401, httpVersion: "HTTP/1.1", headerFields: nil)!
            return (resp, Data(#"{"error":"invalid pairing code"}"#.utf8))
        }
        await #expect(throws: QuackAPIError.invalidPairingCode("invalid pairing code")) {
            _ = try await client.claimQRPairing(baseURL: baseURL, code: "bad", deviceName: "iPhone", preferredLanguages: ["en"], timeZone: "UTC")
        }

        MockURLProtocol.setHandler { req in
            let resp = HTTPURLResponse(url: req.url!, statusCode: 409, httpVersion: "HTTP/1.1", headerFields: nil)!
            return (resp, Data(#"{"error":"Recovery key is locked","already_revealed":true,"locked":true}"#.utf8))
        }
        await #expect(throws: QuackAPIError.recoveryKeyAlreadyRevealed(locked: true, message: "Recovery key is locked")) {
            _ = try await client.revealRecoveryKey(baseURL: baseURL, bearerToken: "tok-1")
        }

        MockURLProtocol.setHandler { req in
            let resp = HTTPURLResponse(url: req.url!, statusCode: 200, httpVersion: "HTTP/1.1", headerFields: nil)!
            let body = Data(#"{"ok":true,"reports":[{"peer_id":"p1","peer_name":"Living Room","ok":true,"events_synced":4,"photos_downloaded":2,"photos_removed":0},{"peer_id":"p2","peer_name":"Bedroom","ok":false,"events_synced":0,"photos_downloaded":0,"photos_removed":0,"error":"connection refused"}]}"#.utf8)
            return (resp, body)
        }
        let syncResp = try await client.syncLinkedPeers(baseURL: baseURL, bearerToken: "tok-1")
        #expect(syncResp.reports.count == 2)
        #expect(syncResp.failedReports.count == 1)
        #expect(syncResp.failedReports.first?.peerName == "Bedroom")
        #expect(syncResp.failedReports.first?.error == "connection refused")

        MockURLProtocol.setHandler(nil)
    }

    @Test("OAuthValidator enforces HTTPS provider origin and exact single matching state")
    func oauthValidatorEnforcesOriginAndState() throws {
        let okURL = try OAuthValidator.validateAuthorizeURL(
            "https://auth.openai.com/oauth/authorize?client_id=abc",
            allowedHosts: OAuthValidator.allowedHosts(forProvider: "openai")
        )
        #expect(okURL.host == "auth.openai.com")

        #expect(throws: OAuthValidationError.invalidAuthorizeURL) {
            _ = try OAuthValidator.validateAuthorizeURL("http://auth.openai.com/oauth", allowedHosts: ["auth.openai.com"])
        }
        #expect(throws: OAuthValidationError.invalidAuthorizeURL) {
            _ = try OAuthValidator.validateAuthorizeURL("https://auth.openai.com:8443/oauth", allowedHosts: ["auth.openai.com"])
        }
        #expect(throws: OAuthValidationError.invalidAuthorizeURL) {
            _ = try OAuthValidator.validateAuthorizeURL("https://auth.openai.com:99999999999999/oauth", allowedHosts: ["auth.openai.com"])
        }
        #expect(throws: OAuthValidationError.invalidAuthorizeURL) {
            _ = try OAuthValidator.validateAuthorizeURL("https://auth.openai.com:/oauth", allowedHosts: ["auth.openai.com"])
        }
        #expect(throws: OAuthValidationError.unexpectedAuthorizeHost("evil.example")) {
            _ = try OAuthValidator.validateAuthorizeURL("https://evil.example/oauth", allowedHosts: ["auth.openai.com"])
        }

        let validCB = URL(string: "quack://oauth/callback?code=xyz&state=s123")!
        let parsed = try OAuthValidator.validateCallback(url: validCB, expectedState: "s123")
        #expect(parsed.code == "xyz")
        #expect(parsed.state == "s123")

        #expect(throws: OAuthValidationError.unexpectedCallbackRoute) {
            _ = try OAuthValidator.validateCallback(url: URL(string: "quack://other/path?code=xyz&state=s123")!, expectedState: "s123")
        }
        #expect(throws: OAuthValidationError.unexpectedCallbackRoute) {
            _ = try OAuthValidator.validateCallback(url: URL(string: "quack://oauth:8443/callback?code=xyz&state=s123")!, expectedState: "s123")
        }
        #expect(throws: OAuthValidationError.missingOrInvalidState) {
            _ = try OAuthValidator.validateCallback(url: URL(string: "quack://oauth/callback?code=xyz")!, expectedState: "s123")
        }
        #expect(throws: OAuthValidationError.missingOrInvalidState) {
            _ = try OAuthValidator.validateCallback(url: URL(string: "quack://oauth/callback?code=xyz&state=wrong")!, expectedState: "s123")
        }
        #expect(throws: OAuthValidationError.missingOrInvalidState) {
            _ = try OAuthValidator.validateCallback(url: URL(string: "quack://oauth/callback?code=xyz&state=s123&state=s123")!, expectedState: "s123")
        }
        #expect(throws: OAuthValidationError.missingOrInvalidState) {
            _ = try OAuthValidator.validateCallback(url: URL(string: "quack://oauth/callback?code=xyz&state=s123&state")!, expectedState: "s123")
        }
        #expect(throws: OAuthValidationError.missingOrInvalidState) {
            _ = try OAuthValidator.validateCallback(url: URL(string: "quack://oauth/callback?code=xyz&st%61te=s123")!, expectedState: "s123")
        }
        #expect(throws: OAuthValidationError.unexpectedCallbackRoute) {
            _ = try OAuthValidator.validateCallback(url: URL(string: "quack://oauth:99999999999999/callback?code=xyz&state=s123")!, expectedState: "s123")
        }
    }

    @Test("MusicAccountPublic decodes account_id cleanly for duplicate display names")
    func musicAccountDecodesAccountId() throws {
        let json = Data(#"""
        [
          {"account_id": "acc-1", "provider_id": "spotify", "display_name": "Family", "active": true},
          {"account_id": "acc-2", "provider_id": "spotify", "display_name": "Family", "active": false}
        ]
        """#.utf8)
        let accounts = try JSONDecoder().decode([MusicAccountPublic].self, from: json)
        #expect(accounts.count == 2)
        #expect(accounts[0].id == "acc-1")
        #expect(accounts[1].id == "acc-2")
        #expect(accounts[0].id != accounts[1].id)
    }

    @Test("Home Assistant URL, authorize origin, and callback validators enforce origin pinning and LAN/HTTPS rules")
    func homeAssistantOAuthValidationRules() throws {
        let lanHost = "\(10).0.0.42"
        let mdnsTld = "local"
        #expect(try OAuthValidator.normalizeHomeAssistantBaseURL("http://\(lanHost):8123/").absoluteString == "http://\(lanHost):8123")
        #expect(try OAuthValidator.normalizeHomeAssistantBaseURL("http://homeassistant.\(mdnsTld):8123").absoluteString == "http://homeassistant.\(mdnsTld):8123")
        #expect(try OAuthValidator.normalizeHomeAssistantBaseURL("https://ha.example/").absoluteString == "https://ha.example")

        #expect(throws: OAuthValidationError.invalidAuthorizeURL) {
            _ = try OAuthValidator.normalizeHomeAssistantBaseURL("http://ha.example:8123")
        }
        #expect(throws: OAuthValidationError.invalidAuthorizeURL) {
            _ = try OAuthValidator.normalizeHomeAssistantBaseURL("https://ha.example/subpath")
        }
        #expect(throws: OAuthValidationError.invalidAuthorizeURL) {
            _ = try OAuthValidator.normalizeHomeAssistantBaseURL("https://user:pass@ha.example")
        }
        #expect(throws: OAuthValidationError.unexpectedAuthorizeHost("127.0.0.1")) {
            _ = try OAuthValidator.normalizeHomeAssistantBaseURL("http://127.0.0.1:8123")
        }
        let metadataHost = "\(169).254.169.254"
        #expect(throws: OAuthValidationError.unexpectedAuthorizeHost(metadataHost)) {
            _ = try OAuthValidator.normalizeHomeAssistantBaseURL("https://\(metadataHost)")
        }

        let expectedBase = try OAuthValidator.normalizeHomeAssistantBaseURL("https://ha.example:8443")
        let validAuth = try OAuthValidator.validateHomeAssistantAuthorizeURL(
            "https://ha.example:8443/auth/authorize?response_type=code&state=s1",
            expectedBaseURL: expectedBase
        )
        #expect(validAuth.host == "ha.example")

        // Expanded IPv6 ULA normalizes to compressed RFC 5952 form and matches compressed authorize URL.
        let expandedULA = try OAuthValidator.normalizeHomeAssistantBaseURL(
            "http://[fd00:0000:0000:0000:0000:0000:0000:0001]:8123/"
        )
        #expect(expandedULA.absoluteString == "http://[fd00::1]:8123")
        let validIPv6Auth = try OAuthValidator.validateHomeAssistantAuthorizeURL(
            "http://[fd00::1]:8123/auth/authorize?response_type=code&state=s1",
            expectedBaseURL: expandedULA
        )
        #expect(validIPv6Auth.port == 8123)

        #expect(throws: OAuthValidationError.unexpectedAuthorizeHost("ha.example")) {
            _ = try OAuthValidator.validateHomeAssistantAuthorizeURL(
                "https://evil.example/auth/authorize?state=s1",
                expectedBaseURL: expectedBase
            )
        }
        #expect(throws: OAuthValidationError.unexpectedAuthorizeHost("ha.example")) {
            _ = try OAuthValidator.validateHomeAssistantAuthorizeURL(
                "https://ha.example:9999/auth/authorize?state=s1",
                expectedBaseURL: expectedBase
            )
        }

        try OAuthValidator.validateHomeAssistantCallback(
            url: URL(string: "quack://ha/callback?status=ok&state=ha-s1")!,
            expectedState: "ha-s1"
        )
        #expect(throws: OAuthValidationError.providerError("auth_refused")) {
            try OAuthValidator.validateHomeAssistantCallback(
                url: URL(string: "quack://ha/callback?status=error&state=ha-s1&reason=auth_refused")!,
                expectedState: "ha-s1"
            )
        }
        #expect(throws: OAuthValidationError.missingOrInvalidState) {
            try OAuthValidator.validateHomeAssistantCallback(
                url: URL(string: "quack://ha/callback?status=ok&state=wrong")!,
                expectedState: "ha-s1"
            )
        }
        #expect(throws: OAuthValidationError.missingOrInvalidState) {
            try OAuthValidator.validateHomeAssistantCallback(
                url: URL(string: "quack://ha/callback?status=ok&st%61te=ha-s1")!,
                expectedState: "ha-s1"
            )
        }
    }

    @Test("Home Assistant REST endpoints encode payloads and decode redacted status")
    func homeAssistantRESTContract() async throws {
        let testTok = "tok-ha-owner"
        MockURLProtocol.setHandler { req in
            #expect(req.value(forHTTPHeaderField: "Authorization") == "Bearer \(testTok)")
            switch req.url?.path {
            case "/api/ha/oauth/start":
                let body = Data(#"""
                {
                  "hass_url": "https://ha.example",
                  "authorize_url": "https://ha.example/auth/authorize?response_type=code&state=st-9",
                  "client_id": "http://192.0.2.10:8080/",
                  "state": "st-9",
                  "expires_at": 1796500600
                }
                """#.utf8)
                return (HTTPURLResponse(url: req.url!, statusCode: 200, httpVersion: "HTTP/1.1", headerFields: nil)!, body)
            case "/api/ha/connect":
                let body = Data(#"""
                {
                  "connected": true,
                  "home_assistant": {
                    "configured": true,
                    "linked": true,
                    "source": "token",
                    "hass_url": "https://ha.example",
                    "has_refresh_token": false,
                    "runtime_attached": true,
                    "refresh_failed": false,
                    "entity_count": 19
                  }
                }
                """#.utf8)
                return (HTTPURLResponse(url: req.url!, statusCode: 200, httpVersion: "HTTP/1.1", headerFields: nil)!, body)
            case "/api/ha/disconnect":
                let body = Data(#"""
                {
                  "disconnected": true,
                  "home_assistant": {
                    "configured": false,
                    "linked": false,
                    "source": "none",
                    "hass_url": null,
                    "has_refresh_token": false,
                    "runtime_attached": false,
                    "refresh_failed": false,
                    "entity_count": 0
                  }
                }
                """#.utf8)
                return (HTTPURLResponse(url: req.url!, statusCode: 200, httpVersion: "HTTP/1.1", headerFields: nil)!, body)
            default:
                return (HTTPURLResponse(url: req.url!, statusCode: 404, httpVersion: "HTTP/1.1", headerFields: nil)!, Data())
            }
        }
        defer { MockURLProtocol.setHandler(nil) }

        let client = makeClient()
        let started = try await client.startHomeAssistantOAuth(baseURL: baseURL, bearerToken: testTok, hassURL: "https://ha.example")
        #expect(started.state == "st-9")
        #expect(started.hassUrl == "https://ha.example")

        let connected = try await client.connectHomeAssistantToken(baseURL: baseURL, bearerToken: testTok, hassURL: "https://ha.example", token: "tok-llat-1")
        #expect(connected.configured == true)
        #expect(connected.source == "token")
        #expect(connected.entityCount == 19)

        let disconnected = try await client.disconnectHomeAssistant(baseURL: baseURL, bearerToken: testTok)
        #expect(disconnected.configured == false)
        #expect(disconnected.source == "none")

        #expect(HomeAssistantDiscovery.displayName(from: ["location_name": "Main House"], fallback: "ha") == "Main House")
        #expect(HomeAssistantDiscovery.preferredURL(from: ["internal_url": "https://ha.example", "external_url": "https://other.example"]) == "https://ha.example")
    }

    private static func readRequestBody(_ request: URLRequest) -> Data {
        if let body = request.httpBody {
            return body
        }
        guard let stream = request.httpBodyStream else {
            return Data()
        }
        stream.open()
        defer { stream.close() }
        var data = Data()
        var buffer = [UInt8](repeating: 0, count: 1024)
        while stream.hasBytesAvailable {
            let count = stream.read(&buffer, maxLength: buffer.count)
            if count > 0 {
                data.append(buffer, count: count)
            } else {
                break
            }
        }
        return data
    }

    @Test("YouTubePolicySnapshot, YouTubePolicyUpdate, and PinnedMusicList round-trip snake_case JSON cleanly")
    func youtubePolicyAndPinnedMusicJSONRoundTrip() throws {
        let policyJSON = Data(#"""
        {
          "revision": { "timestamp_ms": 1733600000000, "unit_id": "quack-abc" },
          "household_allowlist": [
            { "channel_id": "UCdemoChannelRaffi000001", "name": "Raffi" }
          ],
          "room": {
            "calm_browse": true,
            "kids_mode_enabled": false,
            "daily_limit_mins": 30,
            "bedtime_start_hour": 20,
            "bedtime_end_hour": 7,
            "count_audio_only_towards_limit": false,
            "allow_music_during_bedtime": false,
            "block_external_receivers_in_kids_mode": true
          },
          "status": {
            "used_secs_today": 420,
            "remaining_secs_today": 1380,
            "blocked_reason": null,
            "unlocked_for_today": false
          }
        }
        """#.utf8)

        let decoder = JSONDecoder()
        let encoder = JSONEncoder()

        let decodedPolicy = try decoder.decode(YouTubePolicySnapshot.self, from: policyJSON)
        #expect(decodedPolicy.revision == YouTubePolicyRevision(timestampMs: 1_733_600_000_000, unitId: "quack-abc"))
        #expect(decodedPolicy.householdAllowlist == [AllowedYouTubeChannel(channelId: "UCdemoChannelRaffi000001", name: "Raffi")])
        #expect(decodedPolicy.room.calmBrowse == true)
        #expect(decodedPolicy.room.kidsModeEnabled == false)
        #expect(decodedPolicy.room.dailyLimitMins == 30)
        #expect(decodedPolicy.room.bedtimeStartHour == 20)
        #expect(decodedPolicy.room.bedtimeEndHour == 7)
        #expect(decodedPolicy.room.countAudioOnlyTowardsLimit == false)
        #expect(decodedPolicy.room.allowMusicDuringBedtime == false)
        #expect(decodedPolicy.room.blockExternalReceiversInKidsMode == true)
        #expect(decodedPolicy.status.usedSecsToday == 420)
        #expect(decodedPolicy.status.remainingSecsToday == 1380)
        #expect(decodedPolicy.status.blockedReason == nil)
        #expect(decodedPolicy.status.unlockedForToday == false)
        #expect(decodedPolicy.status.usedMinutesToday == 7)
        #expect(decodedPolicy.status.remainingMinutesToday == 23)

        let reencodedPolicy = try encoder.encode(decodedPolicy)
        let roundTrippedPolicy = try decoder.decode(YouTubePolicySnapshot.self, from: reencodedPolicy)
        #expect(roundTrippedPolicy == decodedPolicy)

        let encodedPolicyDict = try #require(try JSONSerialization.jsonObject(with: reencodedPolicy) as? [String: Any])
        let encodedRoomDict = try #require(encodedPolicyDict["room"] as? [String: Any])
        #expect(encodedRoomDict["calm_browse"] as? Bool == true)
        #expect(encodedRoomDict["kids_mode_enabled"] as? Bool == false)
        #expect(encodedRoomDict["daily_limit_mins"] as? Int == 30)
        #expect(encodedRoomDict["bedtime_start_hour"] as? Int == 20)
        #expect(encodedRoomDict["bedtime_end_hour"] as? Int == 7)
        #expect(encodedRoomDict["count_audio_only_towards_limit"] as? Bool == false)
        #expect(encodedRoomDict["allow_music_during_bedtime"] as? Bool == false)
        #expect(encodedRoomDict["block_external_receivers_in_kids_mode"] as? Bool == true)

        // Status with null remaining_secs_today (unlimited) and blocked_reason
        let bedtimeStatus = try decoder.decode(
            YouTubePolicyStatus.self,
            from: Data(#"{"used_secs_today":45,"remaining_secs_today":null,"blocked_reason":"bedtime","unlocked_for_today":false}"#.utf8)
        )
        #expect(bedtimeStatus.remainingSecsToday == nil)
        #expect(bedtimeStatus.remainingMinutesToday == nil)
        #expect(bedtimeStatus.blockedReason == "bedtime")

        // Full and partial YouTubePolicyUpdate round-trip
        let fullUpdate = YouTubePolicyUpdate(
            householdAllowlist: [AllowedYouTubeChannel(channelId: "UCdemoChannelSci000002", name: "SciShow Kids")],
            room: RoomYouTubePolicy(
                calmBrowse: false,
                kidsModeEnabled: true,
                dailyLimitMins: 45,
                bedtimeStartHour: 19,
                bedtimeEndHour: 8,
                countAudioOnlyTowardsLimit: true,
                allowMusicDuringBedtime: true,
                blockExternalReceiversInKidsMode: false
            ),
            unlockToday: true,
            resetUsedToday: true
        )
        let encodedFullUpdate = try encoder.encode(fullUpdate)
        #expect(try decoder.decode(YouTubePolicyUpdate.self, from: encodedFullUpdate) == fullUpdate)

        let unlockOnly = YouTubePolicyUpdate(unlockToday: true)
        let unlockDict = try #require(try JSONSerialization.jsonObject(with: try encoder.encode(unlockOnly)) as? [String: Any])
        #expect(unlockDict.keys.sorted() == ["unlock_today"])
        #expect(unlockDict["unlock_today"] as? Bool == true)

        let clearAllowlist = YouTubePolicyUpdate(householdAllowlist: [])
        let clearDict = try #require(try JSONSerialization.jsonObject(with: try encoder.encode(clearAllowlist)) as? [String: Any])
        #expect(clearDict.keys.sorted() == ["household_allowlist"])
        #expect((clearDict["household_allowlist"] as? [Any])?.isEmpty == true)

        // PinnedMusicList contract decode + round-trip
        let pinnedJSON = Data(#"""
        {
          "total_bytes": 12345,
          "max_bytes": 83886080,
          "items": [
            {
              "id": "track-morning-1",
              "title": "Here Comes the Sun",
              "artist": "Acoustic Morning",
              "size_bytes": 12345,
              "pinned_at_epoch": 1733600000
            }
          ]
        }
        """#.utf8)

        let decodedPinned = try decoder.decode(PinnedMusicList.self, from: pinnedJSON)
        #expect(decodedPinned.totalBytes == 12_345)
        #expect(decodedPinned.maxBytes == 83_886_080)
        #expect(decodedPinned.items.count == 1)
        #expect(decodedPinned.items[0].id == "track-morning-1")
        #expect(decodedPinned.items[0].title == "Here Comes the Sun")
        #expect(decodedPinned.items[0].artist == "Acoustic Morning")
        #expect(decodedPinned.items[0].sizeBytes == 12_345)
        #expect(decodedPinned.items[0].pinnedAtEpoch == 1_733_600_000)
        #expect(decodedPinned.items[0].formattedSize == "12 KB")
        #expect(decodedPinned.formattedUsageSummary == "0.0 / 80 MB")

        let reencodedPinned = try encoder.encode(decodedPinned)
        #expect(try decoder.decode(PinnedMusicList.self, from: reencodedPinned) == decodedPinned)
    }

    @Test("YouTube policy and pinned music REST endpoints match pinned contract and enforce Owner auth")
    func youtubePolicyAndPinnedMusicRESTContract() async throws {
        let ownerTok = "tok-yt-owner"
        let memberTok = "tok-yt-mem"

        MockURLProtocol.setHandler { req in
            #expect(req.value(forHTTPHeaderField: "X-Quack-Client") == "ios-native")
            let auth = req.value(forHTTPHeaderField: "Authorization")
            if auth == "Bearer \(memberTok)" {
                let resp = HTTPURLResponse(url: req.url!, statusCode: 403, httpVersion: "HTTP/1.1", headerFields: nil)!
                return (resp, Data(#"{"error":"owner role required"}"#.utf8))
            }
            #expect(auth == "Bearer \(ownerTok)")

            switch (req.httpMethod, req.url?.path) {
            case ("GET", "/api/youtube/policy"):
                let body = Data(#"""
                {
                  "revision": { "timestamp_ms": 1733600000000, "unit_id": "quack-abc" },
                  "household_allowlist": [
                    { "channel_id": "UCdemoChannelRaffi000001", "name": "Raffi" }
                  ],
                  "room": {
                    "calm_browse": true,
                    "kids_mode_enabled": true,
                    "daily_limit_mins": 30,
                    "bedtime_start_hour": 20,
                    "bedtime_end_hour": 7,
                    "count_audio_only_towards_limit": false,
                    "allow_music_during_bedtime": false,
                    "block_external_receivers_in_kids_mode": true
                  },
                  "status": {
                    "used_secs_today": 420,
                    "remaining_secs_today": 1380,
                    "blocked_reason": null,
                    "unlocked_for_today": false
                  }
                }
                """#.utf8)
                return (HTTPURLResponse(url: req.url!, statusCode: 200, httpVersion: "HTTP/1.1", headerFields: nil)!, body)

            case ("POST", "/api/youtube/policy"):
                let reqBody = Self.readRequestBody(req)
                let decodedUpdate = try JSONDecoder().decode(YouTubePolicyUpdate.self, from: reqBody)
                #expect(decodedUpdate.unlockToday == true)
                #expect(decodedUpdate.room?.dailyLimitMins == 45)
                #expect(decodedUpdate.householdAllowlist?.count == 2)

                let body = Data(#"""
                {
                  "revision": { "timestamp_ms": 1733600005000, "unit_id": "quack-abc" },
                  "household_allowlist": [
                    { "channel_id": "UCdemoChannelRaffi000001", "name": "Raffi" },
                    { "channel_id": "UCdemoChannelSci000002", "name": "SciShow Kids" }
                  ],
                  "room": {
                    "calm_browse": true,
                    "kids_mode_enabled": true,
                    "daily_limit_mins": 45,
                    "bedtime_start_hour": 20,
                    "bedtime_end_hour": 7,
                    "count_audio_only_towards_limit": false,
                    "allow_music_during_bedtime": true,
                    "block_external_receivers_in_kids_mode": true
                  },
                  "status": {
                    "used_secs_today": 420,
                    "remaining_secs_today": 2280,
                    "blocked_reason": null,
                    "unlocked_for_today": true
                  }
                }
                """#.utf8)
                return (HTTPURLResponse(url: req.url!, statusCode: 200, httpVersion: "HTTP/1.1", headerFields: nil)!, body)

            case ("GET", "/api/music/pinned"):
                let body = Data(#"""
                {
                  "total_bytes": 5242880,
                  "max_bytes": 83886080,
                  "items": [
                    {
                      "id": "pin/morning 1",
                      "title": "Here Comes the Sun",
                      "artist": "Acoustic Morning",
                      "size_bytes": 5242880,
                      "pinned_at_epoch": 1733600000
                    }
                  ]
                }
                """#.utf8)
                return (HTTPURLResponse(url: req.url!, statusCode: 200, httpVersion: "HTTP/1.1", headerFields: nil)!, body)

            case ("DELETE", "/api/music/pinned"):
                let components = URLComponents(url: req.url!, resolvingAgainstBaseURL: false)
                let idParam = components?.queryItems?.first(where: { $0.name == "id" })?.value
                let removed = (idParam == "pin/morning 1")
                let body = Data(#"{"removed":\#(removed)}"#.utf8)
                return (HTTPURLResponse(url: req.url!, statusCode: 200, httpVersion: "HTTP/1.1", headerFields: nil)!, body)

            default:
                return (HTTPURLResponse(url: req.url!, statusCode: 404, httpVersion: "HTTP/1.1", headerFields: nil)!, Data())
            }
        }
        defer { MockURLProtocol.setHandler(nil) }

        let client = makeClient()

        let fetched = try await client.fetchYouTubePolicy(baseURL: baseURL, bearerToken: ownerTok)
        #expect(fetched.revision.unitId == "quack-abc")
        #expect(fetched.room.kidsModeEnabled == true)
        #expect(fetched.status.remainingSecsToday == 1380)

        var nextRoom = fetched.room
        nextRoom.dailyLimitMins = 45
        nextRoom.allowMusicDuringBedtime = true
        let updated = try await client.updateYouTubePolicy(
            baseURL: baseURL,
            bearerToken: ownerTok,
            YouTubePolicyUpdate(
                householdAllowlist: fetched.householdAllowlist + [
                    AllowedYouTubeChannel(channelId: "UCdemoChannelSci000002", name: "SciShow Kids")
                ],
                room: nextRoom,
                unlockToday: true
            )
        )
        #expect(updated.revision.timestampMs == 1_733_600_005_000)
        #expect(updated.householdAllowlist.count == 2)
        #expect(updated.room.dailyLimitMins == 45)
        #expect(updated.room.allowMusicDuringBedtime == true)
        #expect(updated.status.unlockedForToday == true)

        let pinned = try await client.fetchPinnedMusic(baseURL: baseURL, bearerToken: ownerTok)
        #expect(pinned.totalBytes == 5_242_880)
        #expect(pinned.formattedUsageSummary == "5.0 / 80 MB")
        #expect(pinned.items.first?.id == "pin/morning 1")
        #expect(pinned.items.first?.formattedSize == "5.0 MB")

        let removedHit = try await client.deletePinnedMusic(baseURL: baseURL, bearerToken: ownerTok, id: "pin/morning 1")
        #expect(removedHit == true)

        let removedMiss = try await client.deletePinnedMusic(baseURL: baseURL, bearerToken: ownerTok, id: "missing-id")
        #expect(removedMiss == false)

        // Member role receives structured ownerRequired error on Owner-only routes
        await #expect(throws: QuackAPIError.ownerRequired) {
            _ = try await client.fetchYouTubePolicy(baseURL: baseURL, bearerToken: memberTok)
        }
        await #expect(throws: QuackAPIError.ownerRequired) {
            _ = try await client.updateYouTubePolicy(baseURL: baseURL, bearerToken: memberTok, YouTubePolicyUpdate(unlockToday: true))
        }
        await #expect(throws: QuackAPIError.ownerRequired) {
            _ = try await client.deletePinnedMusic(baseURL: baseURL, bearerToken: memberTok, id: "pin/morning 1")
        }
    }

    @Test("DemoQuackAPIClient shares allowlist across Flock and updates pinned music totals")
    func demoClientYouTubePolicyAndPinnedMusicMutations() async throws {
        let demo = DemoQuackAPIClient()
        let kitchenURL = URL(string: "http://192.0.2.10:8080/")!
        let livingURL = URL(string: "http://192.0.2.11:8080/")!

        let newList = [AllowedYouTubeChannel(channelId: "UCdemoOnlyOne000000001", name: "Super Simple Songs")]
        let updatedKitchen = try await demo.updateYouTubePolicy(
            baseURL: kitchenURL,
            bearerToken: "tok-demo",
            YouTubePolicyUpdate(householdAllowlist: newList, unlockToday: true, resetUsedToday: true)
        )
        #expect(updatedKitchen.householdAllowlist == newList)
        #expect(updatedKitchen.status.unlockedForToday == true)
        #expect(updatedKitchen.status.usedSecsToday == 0)

        let livingPolicy = try await demo.fetchYouTubePolicy(baseURL: livingURL, bearerToken: "tok-demo")
        #expect(livingPolicy.householdAllowlist == newList)

        let beforePinned = try await demo.fetchPinnedMusic(baseURL: kitchenURL, bearerToken: "tok-demo")
        #expect(beforePinned.items.count == 2)
        let firstId = try #require(beforePinned.items.first?.id)
        #expect(try await demo.deletePinnedMusic(baseURL: kitchenURL, bearerToken: "tok-demo", id: firstId) == true)
        let afterPinned = try await demo.fetchPinnedMusic(baseURL: kitchenURL, bearerToken: "tok-demo")
        #expect(afterPinned.items.count == 1)
        #expect(afterPinned.totalBytes < beforePinned.totalBytes)
    }

    @Test("Synced manifest decodes focal metadata and updatePhotoFocalPoints posts idempotent backfill batch")
    func photoFocalSyncAndBackfillRESTContract() async throws {
        let testTok = "tok-photos-focal"
        MockURLProtocol.setHandler { req in
            #expect(req.value(forHTTPHeaderField: "Authorization") == "Bearer \(testTok)")
            #expect(req.value(forHTTPHeaderField: "X-Quack-Client") == "ios-native")
            switch req.url?.path {
            case "/api/photos/synced":
                let body = Data(#"""
                {
                  "album_id": "companion_favorites",
                  "slug": "favorites",
                  "assets": [
                    {
                      "asset_id": "a-1",
                      "filename": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.jpg",
                      "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                      "uploaded_at": 1733680000,
                      "focal_x": 0.22,
                      "focal_y": 0.16,
                      "focal_source": "vision_face"
                    },
                    {
                      "asset_id": "a-2",
                      "filename": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb.jpg",
                      "sha256": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                      "uploaded_at": 1733680001
                    }
                  ]
                }
                """#.utf8)
                return (HTTPURLResponse(url: req.url!, statusCode: 200, httpVersion: "HTTP/1.1", headerFields: nil)!, body)
            case "/api/photos/focal":
                #expect(req.httpMethod == "POST")
                #expect(req.timeoutInterval == 30)
                let body = Data(#"""
                {
                  "ok": true,
                  "album_id": "companion_favorites",
                  "updated": 1,
                  "unchanged": 0,
                  "skipped": 0
                }
                """#.utf8)
                return (HTTPURLResponse(url: req.url!, statusCode: 200, httpVersion: "HTTP/1.1", headerFields: nil)!, body)
            default:
                return (HTTPURLResponse(url: req.url!, statusCode: 404, httpVersion: "HTTP/1.1", headerFields: nil)!, Data())
            }
        }
        defer { MockURLProtocol.setHandler(nil) }

        let client = makeClient()
        let manifest = try await client.fetchSyncedManifest(baseURL: baseURL, bearerToken: testTok, albumSlug: "favorites")
        #expect(manifest.assets.count == 2)
        #expect(manifest.assets[0].hasAuthoritativeFocal == true)
        #expect(manifest.assets[0].focalSource == "vision_face")
        #expect(manifest.assets[1].hasAuthoritativeFocal == false)

        let resp = try await client.updatePhotoFocalPoints(
            baseURL: baseURL,
            bearerToken: testTok,
            albumSlug: "favorites",
            updates: [
                PhotoFocalUpdateItem(
                    assetId: "a-2",
                    focal: PhotoFocalPoint(x: 0.78, y: 0.21, source: .visionFace, faceCount: 1)
                )
            ]
        )
        #expect(resp.ok == true)
        #expect(resp.updated == 1)
        #expect(resp.skipped == 0)
    }

    @Test("ChatGPT and xAI device sign-in and voice preferences match Companion REST contract")
    func voiceDeviceSignInAndPreferencesRESTContract() async throws {
        final class AtomicCounter: @unchecked Sendable {
            private let lock = NSLock()
            private var value = 0
            func next() -> Int {
                lock.lock()
                defer { lock.unlock() }
                value += 1
                return value
            }
        }
        let ownerTok = "tok-voice-owner"
        let pollCounter = AtomicCounter()

        MockURLProtocol.setHandler { req in
            #expect(req.httpMethod == "POST")
            #expect(req.value(forHTTPHeaderField: "Authorization") == "Bearer \(ownerTok)")
            #expect(req.value(forHTTPHeaderField: "X-Quack-Client") == "ios-native")
            switch req.url?.path {
            case "/api/auth/codex/device/start":
                let body = Data(#"""
                {
                  "ok": true,
                  "user_code": "GPT-8421",
                  "verification_url": "https://auth.openai.com/codex/device",
                  "interval_secs": 5,
                  "expires_at": 1796550900
                }
                """#.utf8)
                return (HTTPURLResponse(url: req.url!, statusCode: 200, httpVersion: "HTTP/1.1", headerFields: nil)!, body)
            case "/api/auth/codex/device/poll":
                let body = Data(#"""
                {
                  "ok": true,
                  "status": "authorized",
                  "auth": {
                    "providers": [
                      {"id": "openai_codex", "label": "ChatGPT (Sign in with GPT)", "configured": true, "source": "oauth", "hint": "...abcd"}
                    ]
                  }
                }
                """#.utf8)
                return (HTTPURLResponse(url: req.url!, statusCode: 200, httpVersion: "HTTP/1.1", headerFields: nil)!, body)
            case "/api/auth/xai/device/start":
                let body = Data(#"""
                {
                  "ok": true,
                  "user_code": "XAI-9001",
                  "verification_url": "https://accounts.x.ai/device?user_code=XAI-9001",
                  "verification_uri": "https://accounts.x.ai/device",
                  "interval_secs": 5,
                  "expires_at": 1796550900
                }
                """#.utf8)
                return (HTTPURLResponse(url: req.url!, statusCode: 200, httpVersion: "HTTP/1.1", headerFields: nil)!, body)
            case "/api/auth/xai/device/poll":
                let callNum = pollCounter.next()
                let body: Data
                if callNum == 1 {
                    body = Data(#"{"ok":true,"status":"pending"}"#.utf8)
                } else {
                    body = Data(#"{"ok":true,"status":"slow_down","extra_secs":7}"#.utf8)
                }
                return (HTTPURLResponse(url: req.url!, statusCode: 200, httpVersion: "HTTP/1.1", headerFields: nil)!, body)
            case "/api/auth/voice-provider":
                let reqBody = Self.readRequestBody(req)
                let dict = try #require(try JSONSerialization.jsonObject(with: reqBody) as? [String: Any])
                #expect(dict["voice_provider"] as? String == "openai_codex")
                #expect(dict["codex_voice"] as? String == "arbor")
                #expect(dict["xai_voice"] == nil)
                let body = Data(#"""
                {
                  "ok": true,
                  "voice_provider": "openai_codex",
                  "codex_voice": "arbor",
                  "xai_voice": "ara"
                }
                """#.utf8)
                return (HTTPURLResponse(url: req.url!, statusCode: 200, httpVersion: "HTTP/1.1", headerFields: nil)!, body)
            default:
                return (HTTPURLResponse(url: req.url!, statusCode: 404, httpVersion: "HTTP/1.1", headerFields: nil)!, Data())
            }
        }
        defer { MockURLProtocol.setHandler(nil) }

        let client = makeClient()

        let codexStart = try await client.startVoiceDeviceSignIn(baseURL: baseURL, bearerToken: ownerTok, kind: .openaiCodex)
        #expect(codexStart.kind == .openaiCodex)
        #expect(codexStart.userCode == "GPT-8421")
        #expect(codexStart.preferredVerificationURLString == "https://auth.openai.com/codex/device")

        let codexPoll = try await client.pollVoiceDeviceSignIn(baseURL: baseURL, bearerToken: ownerTok, kind: .openaiCodex)
        if case .authorized(let auth) = codexPoll.outcome {
            #expect(auth?.providers.first?.id == "openai_codex")
            #expect(auth?.providers.first?.configured == true)
        } else {
            Issue.record("Expected authorized outcome, got \(codexPoll.outcome)")
        }

        let xaiStart = try await client.startVoiceDeviceSignIn(baseURL: baseURL, bearerToken: ownerTok, kind: .xaiOauth)
        #expect(xaiStart.kind == .xaiOauth)
        #expect(xaiStart.userCode == "XAI-9001")
        #expect(xaiStart.verificationUri == "https://accounts.x.ai/device")

        let xaiPending = try await client.pollVoiceDeviceSignIn(baseURL: baseURL, bearerToken: ownerTok, kind: .xaiOauth)
        #expect(xaiPending.outcome == .pending)

        let xaiSlowDown = try await client.pollVoiceDeviceSignIn(baseURL: baseURL, bearerToken: ownerTok, kind: .xaiOauth)
        #expect(xaiSlowDown.outcome == .slowDown(extraSecs: 7))

        let prefs = try await client.updateVoiceProviderPreferences(
            baseURL: baseURL,
            bearerToken: ownerTok,
            voiceProvider: "openai_codex",
            codexVoice: "arbor",
            xaiVoice: nil
        )
        #expect(prefs == VoiceProviderPreferences(voiceProvider: "openai_codex", codexVoice: "arbor", xaiVoice: "ara"))

        // Reject untrusted verification host on device sign-in start
        MockURLProtocol.setHandler { req in
            let body = Data(#"""
            {
              "ok": true,
              "user_code": "BAD-1234",
              "verification_url": "https://evil.example/device",
              "interval_secs": 5,
              "expires_at": 1796550900
            }
            """#.utf8)
            return (HTTPURLResponse(url: req.url!, statusCode: 200, httpVersion: "HTTP/1.1", headerFields: nil)!, body)
        }
        await #expect(throws: OAuthValidationError.unexpectedAuthorizeHost("evil.example")) {
            _ = try await client.startVoiceDeviceSignIn(baseURL: baseURL, bearerToken: ownerTok, kind: .openaiCodex)
        }

        // DeviceSettingsSnapshot decodes new voice routing fields and defaults gracefully on legacy payloads
        let modernSettings = try JSONDecoder().decode(
            DeviceSettingsSnapshot.self,
            from: Data(#"{"voice_provider":"xai_grok","codex_voice":"ember","xai_voice":"eve"}"#.utf8)
        )
        #expect(modernSettings.voiceProvider == "xai_grok")
        #expect(modernSettings.codexVoice == "ember")
        #expect(modernSettings.xaiVoice == "eve")

        let legacySettings = try JSONDecoder().decode(DeviceSettingsSnapshot.self, from: Data("{}".utf8))
        #expect(legacySettings.voiceProvider == "auto")
        #expect(legacySettings.codexVoice == "sol")
        #expect(legacySettings.xaiVoice == "ara")

        // Background/Safari round-trip timeouts & transient gateway errors must remain retryable during polling
        #expect(QuackAPIError.transport("The request timed out.").isRetryableDuringDevicePoll == true)
        #expect(QuackAPIError.rateLimited("slow down").isRetryableDuringDevicePoll == true)
        #expect(QuackAPIError.httpError(statusCode: 502, message: "bad gateway").isRetryableDuringDevicePoll == true)
        #expect(QuackAPIError.httpError(statusCode: 503, message: "unavailable").isRetryableDuringDevicePoll == true)
        #expect(QuackAPIError.httpError(statusCode: 504, message: "timeout").isRetryableDuringDevicePoll == true)
        #expect(QuackAPIError.expired.isRetryableDuringDevicePoll == false)
        #expect(QuackAPIError.unauthorized.isRetryableDuringDevicePoll == false)
        #expect(QuackAPIError.ownerRequired.isRetryableDuringDevicePoll == false)
        #expect(QuackAPIError.httpError(statusCode: 400, message: "no active challenge").isRetryableDuringDevicePoll == false)
    }

    @Test("Decodes local AI server probe, runtime AI config, and routing/System2 options")
    func decodesLocalAiServerProbeAndRuntimeConfig() async throws {
        let probeJSON = Data(#"""
        {
          "ok": true,
          "base_url": "http://192.0.2.50:8080",
          "latency_ms": 4,
          "health_status": "ok",
          "capabilities": { "chat": true, "realtime": true, "asr": true, "tts": true },
          "models": [
            { "id": "qwen4-35b-a3b", "role": "chat" },
            { "id": "orin-voice-trilingual", "role": "realtime" }
          ],
          "voices": ["serena", "ryan", "aiden", "vivian"],
          "languages": ["en", "he", "ru"],
          "recommended": {
            "realtime": "orin-voice-trilingual",
            "asr": "whisper-large-v3-turbo-trilingual",
            "chat": "qwen4-35b-a3b",
            "tts": "qwen3-tts-trilingual"
          },
          "tj_c": 48.9,
          "gpu_mhz": 1300.5
        }
        """#.utf8)
        let probe = try JSONDecoder().decode(AiServerProbeResultSnapshot.self, from: probeJSON)
        #expect(probe.ok == true)
        #expect(probe.capabilities.realtime == true)
        #expect(probe.models.count == 2)
        #expect(probe.recommended.realtime == "orin-voice-trilingual")
        #expect(probe.voices == ["serena", "ryan", "aiden", "vivian"])

        #expect(VoiceRoutingOption.parse("local_realtime") == .localRealtime)
        #expect(VoiceRoutingOption.parse("local_modular") == .localModular)
        #expect(System2PresetOption.parse("local_server") == .localServer)

        let demo = DemoQuackAPIClient()
        let saved = try await demo.saveLocalAIServer(
            baseURL: URL(string: "http://192.0.2.10:8080")!,
            bearerToken: "demo",
            serverURL: "http://192.0.2.50:8080",
            apiKey: "tok-local",
            clearApiKey: false,
            allowLanHttp: true,
            allowLoopback: false,
            allowTailscale: true,
            applyPreset: "voice_and_brain",
            discoveredModels: probe.recommended,
            voice: "serena"
        )
        #expect(saved.localServer.baseUrl == "http://192.0.2.50:8080")
        #expect(saved.localServer.hasApiKey == true)
        #expect(saved.localRealtime.enabled == true)
        #expect(saved.system2.preset == "local_server")
    }

    @Test("Voice audit flags sibling display drifted to unconfigured xAI while following Local AI Home")
    func voiceAuditDetectsDriftedAndUnconfiguredSiblingDisplay() async throws {
        let demo = DemoQuackAPIClient()
        let baseState = try await demo.fetchState(
            baseURL: URL(string: "http://192.0.2.10:8080")!,
            bearerToken: "demo"
        )

        var anchor = baseState
        anchor.settings.settings.voiceProvider = "local_realtime"
        anchor.settings.settings.homeOverrides = []
        anchor.aiConfig = RuntimeAiConfigSnapshot(
            localServer: LocalServerSnapshot(baseUrl: "http://192.0.2.50:8080"),
            localRealtime: LocalRealtimeVoiceConfigSnapshot(enabled: true, useSharedServer: true),
            localModular: LocalModularVoiceConfigSnapshot(enabled: true, useSharedServer: true)
        )
        anchor.auth = AIAuthStatusSnapshot(providers: [
            AIProviderStatus(id: "openai_codex", label: "ChatGPT", configured: true),
            AIProviderStatus(id: "xai_oauth", label: "xAI", configured: true),
            AIProviderStatus(id: "local_server", label: "Local AI Server", configured: true),
        ])

        var kitchen = anchor
        kitchen.settings.settings.voiceProvider = "xai_grok"
        kitchen.settings.settings.homeOverrides = [] // Supposedly following Home
        kitchen.auth = AIAuthStatusSnapshot(providers: [
            AIProviderStatus(id: "openai_codex", label: "ChatGPT", configured: false),
            AIProviderStatus(id: "xai_oauth", label: "xAI", configured: false),
            AIProviderStatus(id: "local_server", label: "Local AI Server", configured: true),
        ])

        let driftedAudit = kitchen.voiceAudit(against: anchor)
        #expect(driftedAudit.actualRoute == .xaiGrok)
        #expect(driftedAudit.homeRoute == .localRealtime)
        #expect(driftedAudit.followsHome == true)
        #expect(driftedAudit.isReady == false)
        #expect(driftedAudit.isRouteDrifted == true)
        #expect(driftedAudit.isLocalServerDrifted == false)
        #expect(driftedAudit.needsAttention == true)

        // Once Kitchen is synced to local_realtime, audit clears cleanly.
        kitchen.settings.settings.voiceProvider = "local_realtime"
        let syncedAudit = kitchen.voiceAudit(against: anchor)
        #expect(syncedAudit.isReady == true)
        #expect(syncedAudit.hasDrift == false)
        #expect(syncedAudit.needsAttention == false)

        // Explicit room override to a configured provider is NOT treated as Home drift.
        var bedroom = anchor
        bedroom.settings.settings.homeOverrides = ["voice_provider"]
        bedroom.settings.settings.voiceProvider = "openai_codex"
        let overrideAudit = bedroom.voiceAudit(against: anchor)
        #expect(overrideAudit.followsHome == false)
        #expect(overrideAudit.isRouteDrifted == false)
        #expect(overrideAudit.isReady == true)
        #expect(overrideAudit.needsAttention == false)

        // Preset adaptation preserves custom room voice overrides while syncing Local Brain.
        #expect(RuntimeAiConfigSnapshot.siblingLocalAIServerPreset(anchorPreset: "voice_and_brain", siblingFollowsHomeVoice: true) == "voice_and_brain")
        #expect(RuntimeAiConfigSnapshot.siblingLocalAIServerPreset(anchorPreset: "voice_and_brain", siblingFollowsHomeVoice: false) == "brain_only")
        #expect(RuntimeAiConfigSnapshot.siblingLocalAIServerPreset(anchorPreset: "voice_only", siblingFollowsHomeVoice: false) == nil)
        #expect(RuntimeAiConfigSnapshot.siblingLocalAIServerPreset(anchorPreset: "brain_only", siblingFollowsHomeVoice: false) == "brain_only")
    }

    @Test("Decodes unified /api/logs payload, trace timings, and filters demo device logs")
    func decodesAndFiltersUnifiedDeviceLogs() async throws {
        let payload = Data(#"""
        {
          "generated_at": "2026-12-14T06:40:00Z",
          "unit_name": "Kitchen",
          "git_sha": "78969a2",
          "timeframe": "24h",
          "total_matched": 2,
          "truncated": false,
          "counts": {
            "by_severity": { "error": 0, "warn": 1, "info": 1, "debug": 0 },
            "by_type": { "log": 1, "trace": 1, "wake": 0 }
          },
          "items": [
            {
              "id": "trace-1",
              "timestamp": "2026-12-14T06:39:00.123Z",
              "severity": "info",
              "type": "trace",
              "category": "voice",
              "event": "turn_trace",
              "title": "Voice Turn #14 · OK",
              "summary": "orin-voice-trilingual · TTFA 380ms",
              "target": "quack_agent::trace",
              "message": "Voice turn #14 completed",
              "details": {
                "ws_ready_ms": 92,
                "first_audio_ms": 380,
                "total_ms": 1420,
                "voice_model_id": "orin-voice-trilingual"
              }
            },
            {
              "id": "log-1",
              "timestamp": "2026-12-14T06:38:00Z",
              "severity": "warn",
              "type": "log",
              "category": "voice",
              "event": "quack_voice_not_configured",
              "title": "Voice Not Configured",
              "summary": "openai_codex · Sign in with ChatGPT is not connected",
              "target": "quack::core",
              "message": "Project Quack voice not configured",
              "details": {
                "provider": "openai_codex"
              }
            }
          ]
        }
        """#.utf8)
        let decoded = try JSONDecoder().decode(DeviceLogsResponse.self, from: payload)
        #expect(decoded.unitName == "Kitchen")
        #expect(decoded.totalMatched == 2)
        #expect(decoded.counts.count(for: .warn) == 1)
        #expect(decoded.counts.count(for: .trace) == 1)
        #expect(decoded.items.count == 2)
        #expect(decoded.items[0].traceTimings.map(\.id) == ["ws_ready_ms", "first_audio_ms", "total_ms"])
        #expect(decoded.items[0].sortedDetailRows.contains(where: { $0.key == "voice_model_id" && $0.value == "orin-voice-trilingual" }))
        #expect(decoded.items[1].severity == .warn)

        let demo = DemoQuackAPIClient()
        let warnPlus = try await demo.fetchDeviceLogs(
            baseURL: URL(string: "http://192.0.2.10:8080")!,
            bearerToken: "demo",
            severity: .warnPlus,
            type: .all,
            timeframe: .hour24,
            search: nil,
            limit: 100
        )
        #expect(warnPlus.items.allSatisfy { $0.severity == .warn || $0.severity == .error })
        #expect(warnPlus.items.count == 2)

        let tracesOnly = try await demo.fetchDeviceLogs(
            baseURL: URL(string: "http://192.0.2.10:8080")!,
            bearerToken: "demo",
            severity: .all,
            type: .trace,
            timeframe: .hour24,
            search: nil,
            limit: 100
        )
        #expect(tracesOnly.items.allSatisfy { $0.type == .trace })
        #expect(tracesOnly.items.count == 2)
    }

    @Test("Voice audit flags auto + local enablement parity drift and decodes effective_voice_provider")
    func voiceAuditAutoLocalEnablementDriftAndSkipFlockBroadcast() async throws {
        let demo = DemoQuackAPIClient()
        let baseState = try await demo.fetchState(
            baseURL: URL(string: "http://192.0.2.10:8080")!,
            bearerToken: "demo"
        )

        var anchor = baseState
        anchor.settings.settings.voiceProvider = "auto"
        anchor.settings.settings.homeOverrides = []
        anchor.aiConfig = RuntimeAiConfigSnapshot(
            localServer: LocalServerSnapshot(baseUrl: "http://192.0.2.50:8080"),
            localRealtime: LocalRealtimeVoiceConfigSnapshot(enabled: true, useSharedServer: true),
            localModular: LocalModularVoiceConfigSnapshot(enabled: false, useSharedServer: true)
        )

        // Sibling has the same URL and "auto" route, but localRealtime is disabled -> localDrifted must be true!
        var kitchen = anchor
        kitchen.aiConfig?.localRealtime.enabled = false
        let enablementAudit = kitchen.voiceAudit(against: anchor)
        #expect(enablementAudit.isRouteDrifted == false)
        #expect(enablementAudit.isLocalServerDrifted == true)
        #expect(enablementAudit.hasDrift == true)
        #expect(enablementAudit.needsAttention == true)

        // Once sibling enables localRealtime with matching URL, drift clears.
        kitchen.aiConfig?.localRealtime.enabled = true
        let alignedAudit = kitchen.voiceAudit(against: anchor)
        #expect(alignedAudit.hasDrift == false)
        #expect(alignedAudit.needsAttention == false)

        // Sibling on "auto" with mismatched Local Server URL also flags localDrifted.
        kitchen.aiConfig?.localServer.baseUrl = "http://192.0.2.99:8080"
        let urlAudit = kitchen.voiceAudit(against: anchor)
        #expect(urlAudit.isLocalServerDrifted == true)
        #expect(urlAudit.hasDrift == true)

        // VoiceRuntimeStatusSnapshot decodes effective_voice_provider and updateAIVoiceConfig sends skip_flock_broadcast.
        let runtimeJSON = Data(#"""
        {
          "active_provider": null,
          "active_model": null,
          "effective_voice_provider": "local_realtime",
          "cooldowns_until": {}
        }
        """#.utf8)
        let runtime = try JSONDecoder().decode(VoiceRuntimeStatusSnapshot.self, from: runtimeJSON)
        #expect(runtime.effectiveVoiceProvider == "local_realtime")

        MockURLProtocol.setHandler { req in
            #expect(req.url?.path == "/api/ai/voice")
            let body = Self.readRequestBody(req)
            let obj = try #require(JSONSerialization.jsonObject(with: body) as? [String: Any])
            #expect(obj["room_override"] == nil)
            #expect(obj["skip_flock_broadcast"] as? Bool == true)
            let resp = Data(#"{"ok":true,"ai_config":{"voice_runtime":{"effective_voice_provider":"local_realtime","voice_ready":true}}}"#.utf8)
            return (HTTPURLResponse(url: req.url!, statusCode: 200, httpVersion: "HTTP/1.1", headerFields: nil)!, resp)
        }
        defer { MockURLProtocol.setHandler(nil) }

        let client = makeClient()
        let updated = try await client.updateAIVoiceConfig(
            baseURL: URL(string: "http://192.0.2.11:8080")!,
            bearerToken: "tok-owner",
            voiceProvider: "local_realtime",
            codexVoice: nil,
            xaiVoice: nil,
            geminiVoice: nil,
            localRealtime: nil,
            localModular: nil,
            roomOverride: false,
            skipFlockBroadcast: true
        )
        #expect(updated.voiceRuntime.effectiveVoiceProvider == "local_realtime")
        #expect(updated.voiceRuntime.voiceReady == true)

        let unready = try JSONDecoder().decode(
            VoiceRuntimeStatusSnapshot.self,
            from: Data(#"{"effective_voice_provider":"openai_codex","voice_ready":false,"voice_unready_reason":"openai_codex_not_connected"}"#.utf8)
        )
        #expect(unready.voiceReady == false)
        #expect(unready.voiceUnreadyReason == "openai_codex_not_connected")
    }
}

extension APIClientTests {
    @Test("Backup export, key rotation, pull token and restore preserve binary data and warnings")
    func encryptedBackupLifecycle() async throws {
        let archive = Data("QBK1".utf8) + Data([0, 255, 42, 0])
        let token = UUID().uuidString
        let originalKey = UUID().uuidString
        let replacementKey = UUID().uuidString
        let pullValue = UUID().uuidString
        MockURLProtocol.setHandler { request in
            let url = try #require(request.url)
            #expect(request.value(forHTTPHeaderField: "Authorization") == "Bearer \(token)")
            let body = Self.readRequestBody(request)
            let response: Data
            var status = 200
            switch (request.httpMethod ?? "", url.path) {
            case ("GET", "/api/backup/status"):
                response = Data(#"{"recovery_key_initialized":true,"recovery_key_revealed":false,"recovery_key_locked":false,"pull_token_configured":false,"content_etag":"v1","tracked_files":3,"estimated_bytes":8}"#.utf8)
            case ("POST", "/api/backup/recovery-key"):
                let payload = try JSONDecoder().decode([String: JSONValue].self, from: body)
                if payload["rotate"] == .bool(true) {
                    #expect(payload["current_recovery_key"] == .string(originalKey))
                    response = Data(#"{"rotated":true,"recovery_key":"\#(replacementKey)"}"#.utf8)
                } else {
                    #expect(payload.isEmpty)
                    response = Data(#"{"revealed":true,"one_time_reveal":true,"recovery_key":"\#(originalKey)"}"#.utf8)
                }
            case ("POST", "/api/backup/pull-token"):
                response = Data(#"{"pull_token":"\#(pullValue)"}"#.utf8)
            case ("GET", "/api/backup/latest"):
                #expect(url.query == "include_packs=1")
                #expect(request.value(forHTTPHeaderField: "Accept") == "application/octet-stream")
                response = archive
            case ("POST", "/api/backup/restore"):
                #expect(body == archive)
                #expect(request.value(forHTTPHeaderField: "Content-Type") == "application/octet-stream")
                if request.value(forHTTPHeaderField: "X-Quack-Recovery-Key") == "wrong" {
                    status = 400
                    response = Data(#"{"error":"Wrong recovery key"}"#.utf8)
                } else {
                    #expect(request.value(forHTTPHeaderField: "X-Quack-Recovery-Key") == replacementKey)
                    response = Data(#"{"ok":true,"summary":{"format_version":1,"created_at_unix":123,"restored_files":3,"preserved_device_local_files":1,"include_packs":true,"restart_recommended":true},"policy_downgrade_warning":true}"#.utf8)
                }
            default: throw URLError(.badURL)
            }
            return (HTTPURLResponse(url: url, statusCode: status, httpVersion: nil, headerFields: nil)!, response)
        }
        defer { MockURLProtocol.setHandler(nil) }
        let client = makeClient()
        let status = try await client.fetchBackupStatus(baseURL: baseURL, bearerToken: token)
        #expect(status.recoveryKeyInitialized && !status.recoveryKeyRevealed)
        #expect(status.trackedFiles == 3)
        let reveal = try await client.revealRecoveryKey(baseURL: baseURL, bearerToken: token)
        let old = try #require(reveal.resolvedKey)
        #expect(reveal.oneTimeReveal == true)
        let rotated = try await client.rotateRecoveryKey(baseURL: baseURL, bearerToken: token, currentRecoveryKey: old)
        let key = try #require(rotated.resolvedKey)
        #expect(rotated.rotated == true && old != key)
        let pull = try await client.generateBackupPullToken(baseURL: baseURL, bearerToken: token)
        #expect(pull.resolvedToken == pullValue)
        let file = try await client.downloadLatestBackup(baseURL: baseURL, bearerToken: token, includePacks: true)
        #expect(file == archive)
        let result = try await client.restoreBackup(baseURL: baseURL, bearerToken: token, archiveData: file, recoveryKey: " \(key)\n")
        #expect(result.ok && result.policyDowngradeWarning == true)
        #expect(result.summary?.restoredFiles == 3)
        #expect(result.summary?.preservedDeviceLocalFiles == 1)
        #expect(result.summary?.restartRecommended == true)
        await #expect(throws: QuackAPIError.httpError(statusCode: 400, message: "Wrong recovery key")) {
            try await client.restoreBackup(baseURL: baseURL, bearerToken: token, archiveData: file, recoveryKey: "wrong")
        }
        let legacy = try JSONDecoder().decode(BackupRestoreResponse.self, from: Data(#"{"ok":true}"#.utf8))
        #expect(legacy.summary == nil && legacy.policyDowngradeWarning == nil)
    }

    @Test("Only complete settings events advance controls, including revisions above Int64.max")
    func settingsEvents() throws {
        var parser = SettingsEventParser()
        let lines = [
            ": keepalive", "", "event: other", "data: {}", "", "event: settings", "data: broken", "",
            "event: settings", #"data: {"revision":18446744073709551615,"volume":12,"#,
            #"data: "muted":true,"brightness":70,"focus_mode":"focus","updated_at_unix":123}"#, ": keepalive", ""
        ]
        let patches = lines.compactMap { parser.consume($0) }
        #expect(patches.count == 1)
        let patch = try #require(patches.first)
        #expect(patch.revision == UInt64.max)
        #expect(patch.muted && patch.volume == 12 && patch.brightness == 70 && patch.focusMode == "focus")
        #expect(patch.advances(nil))
        #expect(patch.advances(UInt64.max - 1))
        #expect(!patch.advances(UInt64.max))
        let older = DeviceControlsPatch(revision: 1, volume: 0, muted: false, brightness: 5, updatedAtUnix: 125)
        #expect(!older.advances(patch.revision))
    }

    @Test("Live controls use the authenticated SSE endpoint and preserve 404 for polling")
    func controlsStream() async throws {
        MockURLProtocol.setHandler { request in
            let url = try #require(request.url)
            #expect(url.path == "/api/state/stream")
            #expect(request.value(forHTTPHeaderField: "Accept") == "text/event-stream")
            let legacy = request.value(forHTTPHeaderField: "Authorization") == "Bearer legacy"
            let data = Data("event: settings\r\ndata: {\"revision\":8,\"volume\":13,\"muted\":false,\"brightness\":40,\"updated_at_unix\":100}\r\n\r\n".utf8)
            return (HTTPURLResponse(url: url, statusCode: legacy ? 404 : 200, httpVersion: nil,
                                    headerFields: ["Content-Type": "text/event-stream"])!, data)
        }
        defer { MockURLProtocol.setHandler(nil) }
        let client = makeClient()
        var revisions: [UInt64] = []
        for try await update in client.streamStateUpdates(baseURL: baseURL, bearerToken: "current") {
            revisions.append(update.revision)
        }
        #expect(revisions == [8])
        await #expect(throws: QuackAPIError.httpError(statusCode: 404, message: "")) {
            for try await _ in client.streamStateUpdates(baseURL: baseURL, bearerToken: "legacy") {}
        }
    }

    @Test("Music availability, per-account usage and Gemini spend preserve old firmware defaults")
    func capabilitiesAndUsage() throws {
        let decoder = JSONDecoder()
        let old = try decoder.decode(UnitCapabilities.self, from: Data("{}".utf8))
        #expect(!old.stateStream && !old.photoMetadata)
        let current = try decoder.decode(UnitCapabilities.self, from: Data(#"{"state_stream":true,"photo_metadata":true}"#.utf8))
        #expect(current.stateStream && current.photoMetadata)
        let spotify = try decoder.decode(MusicProviderSummary.self, from: Data(#"{"id":"spotify","available":false,"receiver_active":false,"oauth_configured":true}"#.utf8))
        #expect(spotify.available == false && spotify.receiverActive == false && spotify.oauthConfigured == true)
        #expect(spotify.accountLinkTitle == nil)
        #expect(spotify.accountStatusText == "Not installed on this display")
        let legacy = try decoder.decode(MusicProviderSummary.self, from: Data(#"{"id":"spotify"}"#.utf8))
        #expect(legacy.available == nil && legacy.accountLinkTitle == "Link")
        let payload = Data(#"""
        {"monthly_budget_usd":10,"month_cost_usd":13,"budget_spend_usd":3,
         "by_provider":{"openai_codex":{"turns":9,"audio_seconds":5.5,"billing_mode":"subscription_included"},
                        "xai_grok":{"turns":2,"estimated_usd":10,"billing_mode":"metered"},"gemini":{"estimated_usd":3}},
         "billing_alerts":{"gemini_credits_depleted":true,"cooldown_reason":"billing"}}
        """#.utf8)
        let usage = try decoder.decode(ApiUsageSnapshot.self, from: payload)
        #expect(usage.byProvider?["openai_codex"]?.billingLabel == "Included with account")
        #expect(usage.byProvider?["openai_codex"]?.audioSeconds == 5.5)
        #expect(usage.byProvider?["xai_grok"]?.turns == 2)
        #expect(usage.byProvider?["xai_grok"]?.billingLabel == "Metered · $10.00")
        #expect(!usage.isOverBudget && usage.clampedProgress == 0.3)
        #expect(usage.conciseUsageLine(canSetCap: true).contains("$3.00"))
        let runtime = try decoder.decode(VoiceRuntimeStatusSnapshot.self, from: payload)
        #expect(runtime.billingAlerts?.geminiCreditsDepleted == true)
        #expect(usage.billingAlerts?.cooldownReason == "billing")
    }

    @Test("Member rename omits the self ID and metadata sends only the file and coarse place")
    func memberAndPhotoMetadata() async throws {
        MockURLProtocol.setHandler { request in
            let url = try #require(request.url)
            let payload = try JSONDecoder().decode([String: JSONValue].self, from: Self.readRequestBody(request))
            #expect(request.httpMethod == "POST")
            #expect(request.value(forHTTPHeaderField: "Authorization") == "Bearer test")
            switch url.path {
            case "/api/pair/devices/name":
                if payload["device_name"] == .string("Sam") {
                    #expect(payload == ["device_name": .string("Sam")])
                } else {
                    #expect(payload == ["device_name": .string("Alex"), "id": .string("other")])
                }
            case "/api/photos/metadata":
                #expect(payload == ["album": .string("trip"), "updates": .array([
                    .object(["file": .string("1.jpg"), "city": .string("Paris")])
                ])])
            default: throw URLError(.badURL)
            }
            return (HTTPURLResponse(url: url, statusCode: 200, httpVersion: nil, headerFields: nil)!,
                    Data(#"{"ok":true,"updated":1}"#.utf8))
        }
        defer { MockURLProtocol.setHandler(nil) }
        let client = makeClient()
        try await client.renameDevice(baseURL: baseURL, bearerToken: "test", id: nil, deviceName: " Sam ")
        try await client.renameDevice(baseURL: baseURL, bearerToken: "test", id: "other", deviceName: "Alex")
        let count = try await client.updatePhotoMetadata(baseURL: baseURL, bearerToken: "test", albumSlug: "trip",
                                                         updates: [.init(file: "1.jpg", city: "Paris", country: nil)])
        #expect(count == 1)
    }
}
