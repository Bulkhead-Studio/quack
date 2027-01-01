// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import QuackKit
import SwiftUI
import Vision
import XCTest
@testable import QuackCompanion

@MainActor
final class DisplayWorkspacePresentationTests: XCTestCase {
    func testDemoScreenRouteResolvesAllAliases() {
        XCTAssertEqual(DemoScreenRoute.resolve("display").workspaceTab, .controls)
        XCTAssertEqual(DemoScreenRoute.resolve("controls").workspaceTab, .controls)
        XCTAssertEqual(DemoScreenRoute.resolve("photos").workspaceTab, .look)
        XCTAssertEqual(DemoScreenRoute.resolve("look").workspaceTab, .look)
        XCTAssertEqual(DemoScreenRoute.resolve("history").workspaceTab, .activity)
        XCTAssertEqual(DemoScreenRoute.resolve("activity").workspaceTab, .activity)
        XCTAssertEqual(DemoScreenRoute.resolve("media").workspaceTab, .media)
        XCTAssertEqual(DemoScreenRoute.resolve("room-voice").workspaceTab, .roomVoice)
        XCTAssertEqual(DemoScreenRoute.resolve("accounts").rootTab, .settings)
        XCTAssertEqual(DemoScreenRoute.resolve("settings").rootTab, .settings)
        XCTAssertEqual(DemoScreenRoute.resolve("voice").rootTab, .talk)
        XCTAssertTrue(DemoScreenRoute.resolve("licenses").showLicenses)
        XCTAssertNil(DemoScreenRoute.resolve("flock").activeUnitId)
    }

    func testWorkspaceSummaryPrecedence() {
        let offlineVoice = DisplayWorkspaceRowSummary.voice(
            state: nil,
            audit: nil,
            homeName: "My Home",
            isLoading: false,
            isOnline: false
        )
        XCTAssertEqual(offlineVoice, DisplayWorkspaceRowSummary(text: "Offline", isWarning: false))

        let syncingLook = DisplayWorkspaceRowSummary.look(
            state: nil,
            effectivePalette: .citrus,
            isLoading: true,
            isOnline: true
        )
        XCTAssertEqual(syncingLook, DisplayWorkspaceRowSummary(text: "Syncing…", isWarning: false))

        let autoWeather = DisplayWorkspaceRowSummary.weather(state: nil)
        XCTAssertEqual(autoWeather, DisplayWorkspaceRowSummary(text: "Automatic", isWarning: false))
    }

    func testSimplifiedDisplayWorkspaceRendersCleanlyWithoutTabsOrPairingCode() async throws {
        let window = try XCTUnwrap(
            UIApplication.shared.connectedScenes
                .compactMap { $0 as? UIWindowScene }
                .flatMap(\.windows)
                .first { $0.isKeyWindow }
        )
        let parent = try XCTUnwrap(window.rootViewController)
        let coordinator = FlockCoordinator.makeDemo(palette: .citrus)
        let unit = try XCTUnwrap(coordinator.unitStore.savedUnits.first)

        for size in [CGSize(width: 390, height: 844), CGSize(width: 800, height: 1280), CGSize(width: 1280, height: 800)] {
            let view = NavigationStack {
                DisplayWorkspaceView(coordinator: coordinator, unit: unit)
            }
            .environment(\.quackPalette, QuackTokens.citrus)
            .environment(\.quackStill, true)

            let host = UIHostingController(rootView: view)
            parent.addChild(host)
            parent.view.addSubview(host.view)
            host.view.frame = CGRect(origin: .zero, size: size)
            host.didMove(toParent: parent)
            defer {
                host.willMove(toParent: nil)
                host.view.removeFromSuperview()
                host.removeFromParent()
            }
            host.view.setNeedsLayout()
            host.view.layoutIfNeeded()
            await Task.yield()

            let format = UIGraphicsImageRendererFormat()
            format.scale = 1
            let image = UIGraphicsImageRenderer(size: size, format: format).image { _ in
                XCTAssertTrue(host.view.drawHierarchy(in: host.view.bounds, afterScreenUpdates: true))
            }

            let recognize = VNRecognizeTextRequest()
            recognize.recognitionLanguages = ["en-US"]
            let pixels = try XCTUnwrap(image.cgImage)
            try VNImageRequestHandler(cgImage: pixels).perform([recognize])
            let labels = (recognize.results ?? []).compactMap { $0.topCandidates(1).first?.string.lowercased() }

            XCTAssertTrue(labels.contains { $0.contains("focus") }, "\(size): \(labels)")
            XCTAssertTrue(labels.contains { $0.contains("voice & presence") }, "\(size): \(labels)")
            XCTAssertTrue(labels.contains { $0.contains("look & photos") }, "\(size): \(labels)")
            XCTAssertTrue(labels.contains { $0.contains("activity log") }, "\(size): \(labels)")
            // Clutter that used to live inline on the initial controls screen must be gone.
            XCTAssertFalse(labels.contains { $0.contains("link with tv code") || $0.contains("copy tv code") }, "\(size): \(labels)")
            XCTAssertFalse(labels.contains { $0.contains("allowed channels") || $0.contains("pinned morning") }, "\(size): \(labels)")
        }
    }
}

extension DisplayWorkspacePresentationTests {
    func testDemoPaletteCoversHomeAndTalkBeforeSelectingARoom() {
        for palette in QuackPaletteID.allCases {
            let coordinator = FlockCoordinator.makeDemo(palette: palette)
            XCTAssertEqual(coordinator.activeHome.defaults.palette, palette)
        }
    }

    func testActivityLogsStayInTheSelectedHome() throws {
        let coordinator = FlockCoordinator.makeDemo()
        let room = try XCTUnwrap(coordinator.unitStore.savedUnits.first)
        XCTAssertTrue(coordinator.logDisplays(in: room.homeId).contains { $0.id == room.id })
        XCTAssertTrue(coordinator.logDisplays(in: "missing-home").isEmpty)
    }

    func testControlsIgnoreOldFramesAndDragging() throws {
        let coordinator = FlockCoordinator.makeDemo()
        let id = DemoFlockData.kitchenUnitId
        let event = Data(#"{"revision":90000,"volume":22,"muted":true,"brightness":64,"focus_mode":"sleep","updated_at_unix":1}"#.utf8)
        let patch = try JSONDecoder().decode(DeviceControlsPatch.self, from: event)
        let before = coordinator.state(for: id)
        XCTAssertFalse(coordinator.applyControls(patch, unitId: id, after: nil, dragging: true))
        XCTAssertEqual(coordinator.state(for: id), before)
        XCTAssertTrue(coordinator.applyControls(patch, unitId: id, after: nil, dragging: false))
        XCTAssertEqual(coordinator.state(for: id)?.device.volume, 22)
        XCTAssertEqual(coordinator.state(for: id)?.settings.settings.brightness, 64)
        XCTAssertEqual(coordinator.state(for: id)?.settings.settings.muted, true)
        XCTAssertEqual(coordinator.state(for: id)?.settings.settings.focusMode, "sleep")
        XCTAssertEqual(coordinator.state(for: id)?.settings.settings.nightMode, true)
        XCTAssertFalse(coordinator.applyControls(patch, unitId: id, after: 90000, dragging: false))
        XCTAssertFalse(coordinator.applyControls(patch, unitId: id, after: 90001, dragging: false))
    }

    func testSharedLinksRetainExistingSelectionsAndUseProviderNames() async throws {
        let coordinator = FlockCoordinator.makeDemo()
        let unit = try XCTUnwrap(coordinator.unitStore.savedUnits.first { $0.id == DemoFlockData.kitchenUnitId })
        let before = try XCTUnwrap(coordinator.state(for: unit.id)?.screensaver.selectedAlbums)
        XCTAssertFalse(before.isEmpty)
        try await coordinator.addSharedAlbum(unit: unit, label: " ", urlOrToken: "https://ha.example/google")
        try await coordinator.addSharedAlbum(unit: unit, label: "", urlOrToken: "https://ha.example/icloud")
        let saver = try XCTUnwrap(coordinator.state(for: unit.id)?.screensaver)
        let added = saver.albums.suffix(2)
        XCTAssertEqual(added.map(\.label), ["Google Photos", "iCloud Photos"])
        XCTAssertEqual(saver.selectedAlbums, before + added.map(\.id))
    }

    func testAddSharedAlbumTreatsSyncTransportTimeoutAsStillSyncingAndSurfacesServerErrors() async throws {
        final class StubState: @unchecked Sendable {
            private let lock = NSLock()
            var selectedAlbums = ["existing-1"]
            var syncMode = "timeout"

            func withLock<T>(_ body: () -> T) -> T {
                lock.lock()
                defer { lock.unlock() }
                return body()
            }
        }
        let stubState = StubState()

        SharedAlbumSyncStubProtocol.handler = { request in
            guard let url = request.url else {
                throw URLError(.badURL)
            }
            let ok = HTTPURLResponse(url: url, statusCode: 200, httpVersion: nil, headerFields: ["Content-Type": "application/json"])!
            if url.path == "/api/state" {
                let currentSelected = stubState.withLock { stubState.selectedAlbums }
                var state = DemoFlockData.makeState(for: DemoFlockData.kitchenUnitId)
                state.screensaver.selectedAlbums = currentSelected
                let body = try JSONEncoder().encode(state)
                return (ok, body)
            }
            if url.path == "/api/tool" {
                let rawBody = Self.readBody(from: request)
                let payload = try JSONSerialization.jsonObject(with: rawBody) as? [String: Any]
                let tool = payload?["tool"] as? String ?? ""
                let args = payload?["args"] as? [String: Any] ?? [:]
                switch tool {
                case "screensaver.add_album":
                    let id = (args["label"] as? String == "Bad Album") ? "icloud-bad" : "icloud-big"
                    return (ok, Data(#"{"result":{"album":{"id":"\#(id)"}}}"#.utf8))
                case "screensaver.set_albums":
                    if let ids = args["album_ids"] as? [String] {
                        stubState.withLock { stubState.selectedAlbums = ids }
                    }
                    return (ok, Data(#"{"ok":true}"#.utf8))
                case "screensaver.sync_now":
                    let mode = stubState.withLock { stubState.syncMode }
                    if mode == "timeout" {
                        throw URLError(.timedOut)
                    }
                    if mode == "http_400" {
                        let bad = HTTPURLResponse(url: url, statusCode: 400, httpVersion: nil, headerFields: ["Content-Type": "application/json"])!
                        return (bad, Data(#"{"error":"Shared album URL unreachable"}"#.utf8))
                    }
                    return (ok, Data(#"{"result":{"synced":[{"id":"icloud-bad","label":"Bad Album","kind":"icloud","enabled":true,"cached_count":0,"last_error":"Album link expired"}]}}"#.utf8))
                default:
                    return (ok, Data(#"{"ok":true}"#.utf8))
                }
            }
            return (ok, Data(#"{}"#.utf8))
        }
        defer { SharedAlbumSyncStubProtocol.handler = nil }

        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [SharedAlbumSyncStubProtocol.self]
        let api = QuackAPIClient(session: URLSession(configuration: config))

        let suite = "org.projectquack.test.sharedsync.\(UUID().uuidString)"
        let defaults = UserDefaults(suiteName: suite)!
        defaults.removePersistentDomain(forName: suite)
        let unit = SavedUnit(
            id: DemoFlockData.kitchenUnitId,
            friendlyName: "Kitchen",
            lastKnownEndpointURLString: "http://192.0.2.10:8080/",
            homeId: QuackHome.defaultHomeId
        )
        let store = UnitStore(
            defaults: defaults,
            tokenStore: InMemoryTokenStore(initial: [unit.id: "tok-sync-test"]),
            preloadUnits: [unit],
            preloadHomes: [QuackHome.makeDefault()]
        )
        let coordinator = FlockCoordinator(unitStore: store, apiClient: api, isDemoMode: true)

        // 1. Transport timeout on screensaver.sync_now after add+select succeeds must NOT throw.
        try await coordinator.addSharedAlbum(unit: unit, label: "Big Family Album", urlOrToken: "https://ha.example/icloud-big")
        XCTAssertEqual(coordinator.statusNotice, "Album added. Photos will appear after the next sync.")
        XCTAssertEqual(coordinator.state(for: unit.id)?.screensaver.selectedAlbums, ["existing-1", "icloud-big"])

        // 2. Negative control: an explicit server sync error (`last_error`) must still throw.
        stubState.withLock { stubState.syncMode = "server_error" }
        do {
            try await coordinator.addSharedAlbum(unit: unit, label: "Bad Album", urlOrToken: "https://ha.example/icloud-bad")
            XCTFail("Expected explicit display sync error to throw")
        } catch QuackAPIError.conflict(let message) {
            XCTAssertEqual(message, "Album link expired")
        }

        // 3. Negative control: HTTP 400 from screensaver.sync_now must also surface and throw.
        stubState.withLock { stubState.syncMode = "http_400" }
        do {
            try await coordinator.addSharedAlbum(unit: unit, label: "Bad Album", urlOrToken: "https://ha.example/icloud-bad")
            XCTFail("Expected HTTP 400 tool failure to throw")
        } catch QuackAPIError.httpError(let code, _) {
            XCTAssertEqual(code, 400)
        }
    }

    private nonisolated static func readBody(from request: URLRequest) -> Data {
        if let body = request.httpBody { return body }
        guard let stream = request.httpBodyStream else { return Data() }
        stream.open()
        defer { stream.close() }
        var data = Data()
        var buffer = [UInt8](repeating: 0, count: 4096)
        while stream.hasBytesAvailable {
            let count = stream.read(&buffer, maxLength: buffer.count)
            if count <= 0 { break }
            data.append(buffer, count: count)
        }
        return data
    }
}

private final class SharedAlbumSyncStubProtocol: URLProtocol, @unchecked Sendable {
    nonisolated(unsafe) static var handler: (@Sendable (URLRequest) throws -> (HTTPURLResponse, Data))?

    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }

    override func startLoading() {
        guard let handler = Self.handler else {
            client?.urlProtocol(self, didFailWithError: URLError(.badServerResponse))
            return
        }
        do {
            let (response, data) = try handler(request)
            client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
            client?.urlProtocol(self, didLoad: data)
            client?.urlProtocolDidFinishLoading(self)
        } catch {
            client?.urlProtocol(self, didFailWithError: error)
        }
    }

    override func stopLoading() {}
}
