// SPDX-License-Identifier: GPL-3.0-or-later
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
        #expect(info.capabilities.linkedUnits == true)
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
        #expect(state.settings.settings.resolvedPalette == .citrus)
        #expect(state.screensaver.albums.count == 1)
        #expect(state.screensaver.albums[0].companionSlug == "fam")
        #expect(state.isOwner == true)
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
}
