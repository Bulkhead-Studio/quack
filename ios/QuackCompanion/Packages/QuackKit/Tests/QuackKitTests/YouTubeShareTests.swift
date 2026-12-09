// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Foundation
import Testing
@testable import QuackKit

private final class YouTubeShareMockURLProtocol: URLProtocol, @unchecked Sendable {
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

@Suite("YouTube Share Parser, Play/Lounge REST Contract & SharedDisplayStore", .serialized)
struct YouTubeShareTests {
    private let kitchenURL = URL(string: "http://192.0.2.10:8080/")!
    private let kitchenTailscaleURL = URL(string: "https://kitchen.quack-demo.ts.net/")!
    private let officeURL = URL(string: "http://192.0.2.11:8080/")!

    private func makeClient() -> QuackAPIClient {
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [YouTubeShareMockURLProtocol.self]
        return QuackAPIClient(session: URLSession(configuration: config))
    }

    private static func readBody(_ req: URLRequest) -> Data {
        if let body = req.httpBody {
            return body
        }
        guard let stream = req.httpBodyStream else { return Data() }
        stream.open()
        defer { stream.close() }
        var data = Data()
        var buffer = [UInt8](repeating: 0, count: 4096)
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

    // MARK: - YouTubeShareURLParser

    @Test("Parses all canonical YouTube URL shapes and extracts 11-char video IDs")
    func parsesAllSupportedYouTubeURLFormats() {
        let cases: [(String, String, UInt64?)] = [
            ("https://www.youtube.com/watch?v=dQw4w9WgXcQ", "dQw4w9WgXcQ", nil),
            ("https://youtube.com/watch?v=aB3_dE-6gH9&list=PL123", "aB3_dE-6gH9", nil),
            ("https://youtu.be/dQw4w9WgXcQ?si=sharetoken", "dQw4w9WgXcQ", nil),
            ("https://www.youtube.com/shorts/AbCdEfGhIjK?feature=share", "AbCdEfGhIjK", nil),
            ("https://m.youtube.com/watch?v=1234567890_", "1234567890_", nil),
            ("https://music.youtube.com/watch?v=zYxWvUtSrQp&si=music", "zYxWvUtSrQp", nil),
            ("https://www.youtube.com/live/LiveStream1?t=42", "LiveStream1", 42),
            ("https://www.youtube.com/embed/EmbedId_123?start=120", "EmbedId_123", 120),
            ("https://www.youtube-nocookie.com/embed/NoCookie_01?start=15", "NoCookie_01", 15),
            ("https://www.youtube.com/v/LegacyVid01", "LegacyVid01", nil),
            ("http://youtu.be/HttpLink_01/", "HttpLink_01", nil)
        ]

        for (raw, expectedID, expectedSecs) in cases {
            let parsed = YouTubeShareURLParser.parse(urlString: raw)
            #expect(parsed != nil, "Expected valid parse for \(raw)")
            #expect(parsed?.videoID == expectedID)
            #expect(parsed?.positionSecs == expectedSecs)
            #expect(parsed?.canonicalURL.absoluteString == "https://www.youtube.com/watch?v=\(expectedID)")
        }
    }

    @Test("Parses YouTube start timestamps across seconds, HMS, start=, and #t= fragments")
    func parsesTimestampsAndFormatting() {
        #expect(YouTubeShareURLParser.parseTimestamp("90") == 90)
        #expect(YouTubeShareURLParser.parseTimestamp("90s") == 90)
        #expect(YouTubeShareURLParser.parseTimestamp("0") == 0)
        #expect(YouTubeShareURLParser.parseTimestamp("1m30s") == 90)
        #expect(YouTubeShareURLParser.parseTimestamp("1h2m3s") == 3723)
        #expect(YouTubeShareURLParser.parseTimestamp("2H") == 7200)
        #expect(YouTubeShareURLParser.parseTimestamp("5m") == 300)
        #expect(YouTubeShareURLParser.parseTimestamp("1h30s") == 3630)

        // Invalid, negative, out-of-order, or overflowing timestamps return nil.
        for bad in ["", "-5", "+10", "abc", "1m2m", "30s1m", "1m30x", "99999999999999999999999999"] {
            #expect(YouTubeShareURLParser.parseTimestamp(bad) == nil, "Expected nil for \(bad)")
        }

        let hms = YouTubeShareURLParser.parse(urlString: "https://youtu.be/dQw4w9WgXcQ?t=1h2m3s")
        #expect(hms?.positionSecs == 3723)
        #expect(hms?.formattedTimestamp == "1:02:03")

        let ms = YouTubeShareURLParser.parse(urlString: "https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=1m30s")
        #expect(ms?.positionSecs == 90)
        #expect(ms?.formattedTimestamp == "1:30")

        let startParam = YouTubeShareURLParser.parse(urlString: "https://www.youtube.com/watch?v=dQw4w9WgXcQ&start=75")
        #expect(startParam?.positionSecs == 75)

        let fragment = YouTubeShareURLParser.parse(urlString: "https://www.youtube.com/watch?v=dQw4w9WgXcQ#t=2m10s")
        #expect(fragment?.positionSecs == 130)

        let zero = YouTubeShareURLParser.parse(urlString: "https://youtu.be/dQw4w9WgXcQ?t=0")
        #expect(zero?.positionSecs == 0)
        #expect(zero?.formattedTimestamp == nil)
    }

    @Test("Extracts YouTube URLs and clean titles from plain-text shares with trailing punctuation")
    func parsesPlainTextShares() {
        let iosShare = "Morning Coffee Jazz (Live) https://youtu.be/dQw4w9WgXcQ?si=abc&t=1m30s"
        let parsed = YouTubeShareURLParser.parse(text: iosShare)
        #expect(parsed?.videoID == "dQw4w9WgXcQ")
        #expect(parsed?.positionSecs == 90)
        #expect(parsed?.shareTitle == "Morning Coffee Jazz (Live)")

        let wrapped = "Watch this: (https://m.youtube.com/watch?v=AbCdEfGhIjK&t=45)."
        let wrappedParsed = YouTubeShareURLParser.parse(text: wrapped)
        #expect(wrappedParsed?.videoID == "AbCdEfGhIjK")
        #expect(wrappedParsed?.positionSecs == 45)

        let multiLink = "Docs https://example.com/info and video https://youtube.com/shorts/ShortVid_01?feature=share!"
        let multiParsed = YouTubeShareURLParser.parse(text: multiLink)
        #expect(multiParsed?.videoID == "ShortVid_01")

        let bareHost = YouTubeShareURLParser.parse(text: "youtu.be/dQw4w9WgXcQ?t=12")
        #expect(bareHost?.videoID == "dQw4w9WgXcQ")
        #expect(bareHost?.positionSecs == 12)
    }

    @Test("Rejects non-YouTube domains, lookalikes, invalid video IDs, credentials, XSS, and control characters")
    func rejectsUnsafeAndNonYouTubeInputs() {
        let rejected = [
            "https://vimeo.com/123456789",
            "https://example.com/watch?v=dQw4w9WgXcQ",
            "https://evil-youtube.com/watch?v=dQw4w9WgXcQ",
            "https://youtube.com.evil.example/watch?v=dQw4w9WgXcQ",
            "https://notyoutu.be/dQw4w9WgXcQ",
            "https://youtu.be.evil.example/dQw4w9WgXcQ",
            "https://fake.m.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://youtube.com@evil.example/watch?v=dQw4w9WgXcQ",
            "https://user:pass@www.youtube.com/watch?v=dQw4w9WgXcQ",
            "javascript:alert('https://youtu.be/dQw4w9WgXcQ')",
            "javascript://www.youtube.com/watch?v=dQw4w9WgXcQ",
            "data:text/html,<script>alert(1)</script>",
            "file:///youtube.com/watch?v=dQw4w9WgXcQ",
            "https://www.youtube.com/watch?v=short",
            "https://www.youtube.com/watch?v=toolong123456",
            "https://www.youtube.com/watch?v=bad<script>",
            "https://youtu.be/dQw4w9WgXcQ\r\nX-Injected: 1",
            "https://youtu.be/dQw4w9WgXcQ\u{0000}",
            "https://youtu.be/dQw4w9WgXcQ/extra",
            "https://www.youtube.com/channel/UC1234567890",
            "<script>alert(1)</script>"
        ]

        for input in rejected {
            #expect(YouTubeShareURLParser.parse(urlString: input) == nil, "urlString should reject \(input)")
        }

        // Plain-text scanner also rejects javascript: glued to a URL and embedded XSS/control payloads.
        #expect(YouTubeShareURLParser.parse(text: "javascript:https://youtu.be/dQw4w9WgXcQ") == nil)
        #expect(YouTubeShareURLParser.parse(text: "https://youtube.com.evil.example/watch?v=dQw4w9WgXcQ") == nil)
        #expect(YouTubeShareURLParser.parse(text: "https://youtu.be/bad<script>") == nil)

        // Control chars inside surrounding title text are stripped cleanly while keeping the valid ID.
        let controlTitle = YouTubeShareURLParser.parse(text: "Song\u{0007}\u{001B}Title https://youtu.be/dQw4w9WgXcQ")
        #expect(controlTitle?.videoID == "dQw4w9WgXcQ")
        #expect(controlTitle?.shareTitle == "Song Title")
    }

    // MARK: - QuackAPIClient REST Contract

    @Test("playYouTube and fetchYouTubeLounge match pinned REST contract, headers, and error mapping")
    func playYouTubeAndLoungeRESTContract() async throws {
        let authTok = "tok-yt-share"

        YouTubeShareMockURLProtocol.setHandler { req in
            #expect(req.value(forHTTPHeaderField: "X-Quack-Client") == "ios-native")
            #expect(req.value(forHTTPHeaderField: "Authorization") == "Bearer \(authTok)")

            switch (req.httpMethod, req.url?.path) {
            case ("POST", "/api/youtube/play"):
                #expect(req.value(forHTTPHeaderField: "Content-Type") == "application/json")
                let payload = try JSONDecoder().decode(YouTubePlayRequest.self, from: Self.readBody(req))
                if payload.videoID == "BlockedVid1" {
                    let body = Data(#"{"ok":false,"error":"Kids Mode bedtime is active"}"#.utf8)
                    return (HTTPURLResponse(url: req.url!, statusCode: 200, httpVersion: "HTTP/1.1", headerFields: nil)!, body)
                }
                if payload.videoID == "BadReqVid01" {
                    let body = Data(#"{"ok":false,"error":"Unsupported video URL"}"#.utf8)
                    return (HTTPURLResponse(url: req.url!, statusCode: 400, httpVersion: "HTTP/1.1", headerFields: nil)!, body)
                }
                #expect(payload.url == "https://www.youtube.com/watch?v=dQw4w9WgXcQ")
                #expect(payload.videoID == "dQw4w9WgXcQ")
                #expect(payload.positionSecs == 90)
                let body = Data(#"""
                {
                  "ok": true,
                  "video_id": "dQw4w9WgXcQ",
                  "title": "Never Gonna Give You Up",
                  "status": "playing"
                }
                """#.utf8)
                return (HTTPURLResponse(url: req.url!, statusCode: 200, httpVersion: "HTTP/1.1", headerFields: nil)!, body)

            case ("GET", "/api/youtube/lounge"):
                let body = Data(#"""
                {
                  "ok": true,
                  "dial_name": "QuackKitchen",
                  "screen_id": "screen-kitchen-42",
                  "pairing_code": "123456789012",
                  "connected": true
                }
                """#.utf8)
                return (HTTPURLResponse(url: req.url!, statusCode: 200, httpVersion: "HTTP/1.1", headerFields: nil)!, body)

            default:
                return (HTTPURLResponse(url: req.url!, statusCode: 404, httpVersion: "HTTP/1.1", headerFields: nil)!, Data())
            }
        }
        defer { YouTubeShareMockURLProtocol.setHandler(nil) }

        let client = makeClient()

        let playResp = try await client.playYouTube(
            baseURL: kitchenURL,
            bearerToken: authTok,
            url: "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            videoID: "dQw4w9WgXcQ",
            positionSecs: 90
        )
        #expect(playResp.ok == true)
        #expect(playResp.videoID == "dQw4w9WgXcQ")
        #expect(playResp.title == "Never Gonna Give You Up")
        #expect(playResp.status == "playing")

        let lounge = try await client.fetchYouTubeLounge(baseURL: kitchenURL, bearerToken: authTok)
        #expect(lounge.ok == true)
        #expect(lounge.dialName == "QuackKitchen")
        #expect(lounge.screenID == "screen-kitchen-42")
        #expect(lounge.connected == true)
        #expect(lounge.formattedPairingCode == "123 456 789 012")

        // Semantic ok:false on HTTP 200 surfaces structured error.
        await #expect(throws: QuackAPIError.httpError(statusCode: 200, message: "Kids Mode bedtime is active")) {
            _ = try await client.playYouTube(
                baseURL: kitchenURL,
                bearerToken: authTok,
                url: "https://www.youtube.com/watch?v=BlockedVid1",
                videoID: "BlockedVid1",
                positionSecs: nil
            )
        }

        // HTTP 400 surfaces structured error.
        await #expect(throws: QuackAPIError.httpError(statusCode: 400, message: "Unsupported video URL")) {
            _ = try await client.playYouTube(
                baseURL: kitchenURL,
                bearerToken: authTok,
                url: "https://www.youtube.com/watch?v=BadReqVid01",
                videoID: "BadReqVid01",
                positionSecs: nil
            )
        }
    }

    @Test("DemoQuackAPIClient supports playYouTube and fetchYouTubeLounge")
    func demoClientYouTubePlayAndLounge() async throws {
        let demo = DemoQuackAPIClient()
        let resp = try await demo.playYouTube(
            baseURL: kitchenURL,
            bearerToken: "tok-demo",
            url: "https://youtu.be/dQw4w9WgXcQ",
            videoID: "dQw4w9WgXcQ",
            positionSecs: 30
        )
        #expect(resp.ok == true)
        #expect(resp.videoID == "dQw4w9WgXcQ")
        #expect(resp.status == "playing")

        let kitchenLounge = try await demo.fetchYouTubeLounge(baseURL: kitchenURL, bearerToken: "tok-demo")
        #expect(kitchenLounge.dialName == "QuackKitchen")
        #expect(kitchenLounge.formattedPairingCode == "123 456 789 012")

        let livingLounge = try await demo.fetchYouTubeLounge(baseURL: officeURL, bearerToken: "tok-demo")
        #expect(livingLounge.dialName == "QuackLivingRoom")
        #expect(livingLounge.formattedPairingCode == "987 654 321 098")
    }

    // MARK: - SharedDisplayStore & App Group Migration

    @Test("SharedDisplayStore reads migrated App Group displays, never stores secrets in UserDefaults, and remembers last-used display")
    @MainActor
    func sharedDisplayStoreMigrationFilteringAndOrdering() throws {
        let legacySuiteName = "quack.test.legacy.\(UUID().uuidString)"
        let sharedSuiteName = "quack.test.shared.\(UUID().uuidString)"
        let legacyDefaults = UserDefaults(suiteName: legacySuiteName)!
        let sharedDefaults = UserDefaults(suiteName: sharedSuiteName)!
        defer {
            legacyDefaults.removePersistentDomain(forName: legacySuiteName)
            sharedDefaults.removePersistentDomain(forName: sharedSuiteName)
        }

        let tokenStore = InMemoryTokenStore()
        let kitchenTok = "tok-k-mig"
        let officeTok = "tok-o-mig"

        // Populate legacy store before migration (simulating an already-paired phone upgrading).
        let legacyUnitStore = UnitStore(defaults: legacyDefaults, tokenStore: tokenStore)
        let kitchen = try legacyUnitStore.registerPairedUnit(
            unitId: "u-kitchen",
            friendlyName: "QuackKitchen",
            bonjourServiceName: "QuackKitchen",
            endpointURL: kitchenURL,
            bearerToken: kitchenTok
        )
        let office = try legacyUnitStore.registerPairedUnit(
            unitId: "u-office",
            friendlyName: "QuackOffice",
            bonjourServiceName: "QuackOffice",
            endpointURL: officeURL,
            bearerToken: officeTok
        )
        // Add an unpaired/tokenless unit that must be hidden from the Share Extension picker.
        _ = try legacyUnitStore.addRemoteUnit(
            friendlyName: "Unpaired Guest",
            remoteURL: URL(string: "https://guest.quack.example/")!,
            bearerToken: nil
        )
        legacyUnitStore.activeUnitId = office.id

        // Opening UnitStore with sharedDefaults + legacyDefaults performs one-way metadata migration.
        _ = UnitStore(defaults: sharedDefaults, legacyDefaults: legacyDefaults, tokenStore: tokenStore)

        // Security invariant: bearer tokens NEVER appear anywhere in shared UserDefaults.
        let persistedJSON = String(
            data: sharedDefaults.data(forKey: QuackSharedContainer.savedUnitsDefaultsKey) ?? Data(),
            encoding: .utf8
        ) ?? ""
        #expect(!persistedJSON.contains(kitchenTok))
        #expect(!persistedJSON.contains(officeTok))

        let shareStore = SharedDisplayStore(defaults: sharedDefaults, tokenStore: tokenStore)
        let initialDisplays = shareStore.pairedDisplays()
        #expect(initialDisplays.count == 2)
        // Active companion display (Office) appears first until a share display is remembered.
        #expect(initialDisplays[0].id == office.id)
        #expect(initialDisplays[0].isLastUsed == false)
        #expect(initialDisplays[1].id == kitchen.id)

        // Remembering Kitchen moves it to the top with isLastUsed = true.
        shareStore.rememberLastUsedDisplay(id: kitchen.id)
        let afterRemember = shareStore.pairedDisplays()
        #expect(afterRemember.count == 2)
        #expect(afterRemember[0].id == kitchen.id)
        #expect(afterRemember[0].isLastUsed == true)
        #expect(afterRemember[1].id == office.id)
        #expect(afterRemember[1].isLastUsed == false)
    }

    @Test("SharedDisplayStore falls back from unreachable LAN route to Tailscale HTTPS and remembers winner")
    @MainActor
    func sharedDisplayStoreRouteFallbackAndMemory() async throws {
        let suiteName = "quack.test.fallback.\(UUID().uuidString)"
        let sharedDefaults = UserDefaults(suiteName: suiteName)!
        defer { sharedDefaults.removePersistentDomain(forName: suiteName) }

        let tokenStore = InMemoryTokenStore()
        let unitStore = UnitStore(defaults: sharedDefaults, tokenStore: tokenStore)
        let kitchen = try unitStore.registerPairedUnit(
            unitId: "u-kitchen",
            friendlyName: "QuackKitchen",
            bonjourServiceName: "QuackKitchen",
            endpointURL: kitchenURL,
            bearerToken: "tok-k-fallback"
        )
        unitStore.mergeLearnedRoutes(for: kitchen.id, reported: [
            DirectEndpointSummary(kind: "tailnet", url: kitchenTailscaleURL.absoluteString)
        ])

        final class HostLog: @unchecked Sendable {
            private let lock = NSLock()
            var hosts: [String] = []
            func append(_ host: String) {
                lock.lock(); hosts.append(host); lock.unlock()
            }
        }
        let hostLog = HostLog()

        YouTubeShareMockURLProtocol.setHandler { req in
            let host = req.url?.host ?? ""
            hostLog.append(host)
            if host == "192.0.2.10" {
                throw URLError(.cannotConnectToHost)
            }
            let body = Data(#"{"ok":true,"video_id":"dQw4w9WgXcQ","title":"Tailscale Playback","status":"playing"}"#.utf8)
            return (HTTPURLResponse(url: req.url!, statusCode: 200, httpVersion: "HTTP/1.1", headerFields: nil)!, body)
        }
        defer { YouTubeShareMockURLProtocol.setHandler(nil) }

        let shareStore = SharedDisplayStore(defaults: sharedDefaults, tokenStore: tokenStore)
        let display = try #require(shareStore.pairedDisplays().first)
        #expect(display.routes.count == 2)

        let target = try #require(YouTubeShareURLParser.parse(urlString: "https://youtu.be/dQw4w9WgXcQ?t=1m30s"))
        let response = try await shareStore.playYouTube(target: target, on: display, apiClient: makeClient())

        #expect(response.ok == true)
        #expect(response.title == "Tailscale Playback")
        #expect(hostLog.hosts == ["192.0.2.10", "kitchen.quack-demo.ts.net"])
        #expect(shareStore.lastUsedDisplayID == kitchen.id)
    }

    @Test("SharedDisplayStore stops immediately on 401 unauthorized without trying fallback routes")
    @MainActor
    func sharedDisplayStoreStopsOnUnauthorized() async throws {
        let suiteName = "quack.test.unauth.\(UUID().uuidString)"
        let sharedDefaults = UserDefaults(suiteName: suiteName)!
        defer { sharedDefaults.removePersistentDomain(forName: suiteName) }

        let tokenStore = InMemoryTokenStore()
        let unitStore = UnitStore(defaults: sharedDefaults, tokenStore: tokenStore)
        let kitchen = try unitStore.registerPairedUnit(
            unitId: "u-kitchen",
            friendlyName: "QuackKitchen",
            bonjourServiceName: "QuackKitchen",
            endpointURL: kitchenURL,
            bearerToken: "tok-expired"
        )
        unitStore.mergeLearnedRoutes(for: kitchen.id, reported: [
            DirectEndpointSummary(kind: "tailnet", url: kitchenTailscaleURL.absoluteString)
        ])

        final class AttemptCounter: @unchecked Sendable {
            private let lock = NSLock()
            var count = 0
            func inc() { lock.lock(); count += 1; lock.unlock() }
        }
        let attempts = AttemptCounter()

        YouTubeShareMockURLProtocol.setHandler { req in
            attempts.inc()
            let resp = HTTPURLResponse(url: req.url!, statusCode: 401, httpVersion: "HTTP/1.1", headerFields: nil)!
            return (resp, Data(#"{"error":"unauthorized"}"#.utf8))
        }
        defer { YouTubeShareMockURLProtocol.setHandler(nil) }

        let shareStore = SharedDisplayStore(defaults: sharedDefaults, tokenStore: tokenStore)
        let display = try #require(shareStore.pairedDisplays().first)
        let target = try #require(YouTubeShareURLParser.parse(urlString: "https://youtu.be/dQw4w9WgXcQ"))

        await #expect(throws: QuackAPIError.unauthorized) {
            _ = try await shareStore.playYouTube(target: target, on: display, apiClient: makeClient())
        }
        #expect(attempts.count == 1)
        #expect(shareStore.lastUsedDisplayID == nil)
    }

    @Test("YouTubeShareURLParser handles Unicode length-changing prefixes without hanging or crashing")
    func parsesURLAfterUnicodeLengthChangingPrefixes() throws {
        // U+1E9E (ẞ -> ß shrinks UTF-8 bytes) previously caused an infinite loop on MainActor.
        let german = try #require(
            YouTubeShareURLParser.parse(text: "STRAẞE https://youtu.be/dQw4w9WgXcQ")
        )
        #expect(german.videoID == "dQw4w9WgXcQ")

        // U+0130 (İ -> i\u{0307} grows UTF-8 bytes) previously truncated or trapped OOB.
        let turkish = try #require(
            YouTubeShareURLParser.parse(text: "İstanbul https://youtu.be/dQw4w9WgXcQ")
        )
        #expect(turkish.videoID == "dQw4w9WgXcQ")

        let repeatedTurkish = try #require(
            YouTubeShareURLParser.parse(text: String(repeating: "İ", count: 31) + " https://youtu.be/dQw4w9WgXcQ")
        )
        #expect(repeatedTurkish.videoID == "dQw4w9WgXcQ")

        let uppercaseScheme = try #require(
            YouTubeShareURLParser.parse(text: "Watch HTTPS://YOUTU.BE/dQw4w9WgXcQ now")
        )
        #expect(uppercaseScheme.videoID == "dQw4w9WgXcQ")
    }

    @Test("QuackSharedContainer parses signed TeamID keychain access groups and rejects unsigned placeholders")
    func parsesKeychainAccessGroupValidation() {
        #expect(
            QuackSharedContainer.parseKeychainAccessGroup("AB12CD34EF.org.projectquack.companion.shared")
                == "AB12CD34EF.org.projectquack.companion.shared"
        )
        #expect(QuackSharedContainer.parseKeychainAccessGroup(".org.projectquack.companion.shared") == nil)
        #expect(QuackSharedContainer.parseKeychainAccessGroup("org.projectquack.companion.shared") == nil)
        #expect(
            QuackSharedContainer.parseKeychainAccessGroup("$(DEVELOPMENT_TEAM).org.projectquack.companion.shared")
                == nil
        )
        #expect(QuackSharedContainer.parseKeychainAccessGroup(nil) == nil)
    }
}
