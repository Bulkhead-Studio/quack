// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

import PhotosUI
import SwiftUI
import WebKit

@MainActor
struct CompanionWebView: View {
    @ObservedObject var unitStore: UnitStore
    @ObservedObject var discovery: BonjourDiscovery
    let unit: SavedUnit

    @StateObject private var bridge = CompanionWebBridge()
    @State private var loadError: String?
    @State private var attemptedRemoteFallback = false
    @State private var reloadTrigger = UUID()

    var body: some View {
        ZStack {
            QuackTheme.background.ignoresSafeArea()

            if let targetURL = currentTargetURL {
                QuackWKWebView(
                    url: targetURL,
                    bearerToken: unitStore.token(for: unit.id),
                    reloadTrigger: reloadTrigger,
                    bridge: bridge,
                    onLoadSucceeded: {
                        loadError = nil
                    },
                    onLoadFailed: { error in
                        handleNavigationFailure(error, failedURL: targetURL)
                    }
                )
                .ignoresSafeArea(edges: .bottom)
            } else {
                offlineOverlay(message: "Waiting for \(unit.friendlyName) on your Wi-Fi\u{2026}")
            }

            if let loadError {
                offlineOverlay(message: loadError)
            }
        }
        .safeAreaInset(edge: .top) {
            topStatusBar
        }
        .sheet(isPresented: $bridge.isPresentingPhotoPicker, onDismiss: {
            bridge.handlePhotoPickerDismissed()
        }) {
            PhotoPickerSheet { results in
                bridge.handlePickedPhotos(results)
            }
        }
        .sheet(isPresented: $bridge.isPresentingAlbumPicker, onDismiss: {
            bridge.handleAlbumPickerDismissed()
        }) {
            AlbumPickerSheet(
                albums: bridge.availableAlbums,
                isLoading: bridge.isLoadingAlbums,
                errorMessage: bridge.albumPickerError,
                onSelect: { album in
                    bridge.handleAlbumSelected(album)
                },
                onCancel: {
                    bridge.isPresentingAlbumPicker = false
                }
            )
        }
        .onAppear {
            discovery.start()
            bridge.configure(unitStore: unitStore, discovery: discovery, unitId: unit.id)
        }
        .onChange(of: unit.id) { _, newId in
            attemptedRemoteFallback = false
            loadError = nil
            bridge.configure(unitStore: unitStore, discovery: discovery, unitId: newId)
            reloadTrigger = UUID()
        }
        .onChange(of: discovery.discoveredUnits) { _, units in
            unitStore.refreshDiscoveredMatch(units)
        }
    }

    private var currentTargetURL: URL? {
        if attemptedRemoteFallback, let remote = unit.remoteURL {
            return remote
        }
        return unitStore.resolveConnectionURL(for: unit, discovered: discovery.discoveredUnits)
    }

    private var topStatusBar: some View {
        HStack(spacing: 12) {
            Button {
                unitStore.clearActiveUnit()
            } label: {
                HStack(spacing: 6) {
                    Image(systemName: "chevron.left")
                        .font(.caption.weight(.bold))
                    Text("Displays")
                        .font(.subheadline.weight(.medium))
                }
                .foregroundStyle(QuackTheme.gold)
                .padding(.horizontal, 12)
                .padding(.vertical, 6)
                .background(QuackTheme.surface)
                .overlay(
                    Capsule().stroke(QuackTheme.border, lineWidth: 1)
                )
                .clipShape(Capsule())
            }

            Spacer()

            HStack(spacing: 6) {
                Circle()
                    .fill(loadError == nil ? QuackTheme.success : QuackTheme.danger)
                    .frame(width: 7, height: 7)
                Text(currentUnitName)
                    .font(.subheadline.weight(.semibold))
                    .foregroundStyle(QuackTheme.foreground)
            }

            Spacer()

            Button {
                attemptedRemoteFallback = false
                loadError = nil
                reloadTrigger = UUID()
            } label: {
                Image(systemName: "arrow.clockwise")
                    .font(.subheadline)
                    .foregroundStyle(QuackTheme.mutedForeground)
                    .padding(8)
            }
            .accessibilityLabel("Reload display companion")
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 8)
        .background(QuackTheme.background.opacity(0.95))
    }

    private var currentUnitName: String {
        unitStore.savedUnits.first(where: { $0.id == unit.id })?.friendlyName ?? unit.friendlyName
    }

    private func offlineOverlay(message: String) -> some View {
        VStack(spacing: 16) {
            Image(systemName: "wifi.exclamationmark")
                .font(.largeTitle)
                .foregroundStyle(QuackTheme.gold)

            Text("\(currentUnitName) Unreachable")
                .font(.title3.bold())
                .foregroundStyle(QuackTheme.foreground)

            Text(message)
                .font(.subheadline)
                .foregroundStyle(QuackTheme.mutedForeground)
                .multilineTextAlignment(.center)
                .padding(.horizontal, 28)

            HStack(spacing: 12) {
                Button("Retry") {
                    attemptedRemoteFallback = false
                    loadError = nil
                    discovery.refresh()
                    reloadTrigger = UUID()
                }
                .buttonStyle(.borderedProminent)
                .tint(QuackTheme.gold)
                .foregroundStyle(QuackTheme.background)

                Button("Switch Display") {
                    unitStore.clearActiveUnit()
                }
                .buttonStyle(.bordered)
                .tint(QuackTheme.foreground)
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .background(QuackTheme.background.opacity(0.94))
    }

    private func handleNavigationFailure(_ error: Error, failedURL: URL) {
        if !attemptedRemoteFallback,
           let remote = unit.remoteURL,
           remote != failedURL {
            attemptedRemoteFallback = true
            loadError = nil
            reloadTrigger = UUID()
            return
        }
        loadError = error.localizedDescription
    }
}

// MARK: - JS Bridge Coordinator

@MainActor
final class CompanionWebBridge: NSObject, ObservableObject {
    @Published var isPresentingPhotoPicker = false
    @Published var isPresentingAlbumPicker = false
    @Published var availableAlbums: [PhotoAlbumInfo] = []
    @Published var isLoadingAlbums = false
    @Published var albumPickerError: String?

    private weak var webView: WKWebView?
    private weak var unitStore: UnitStore?
    private weak var discovery: BonjourDiscovery?
    private var unitId: String = ""

    private let oauthBridge = OAuthSessionBridge()
    private var pendingPhotoPickerCallId: Int?
    private var pendingPhotoPickerAlbumLabel: String = "Shared from iPhone"
    private var didSubmitPhotoPickerResults = false

    private var pendingAlbumPickerCallId: Int?
    private var didSelectAlbumInSheet = false

    func configure(unitStore: UnitStore, discovery: BonjourDiscovery, unitId: String) {
        self.unitStore = unitStore
        self.discovery = discovery
        self.unitId = unitId
    }

    func attach(webView: WKWebView) {
        self.webView = webView
    }

    // MARK: - Incoming JS Messages

    func handleScriptMessage(body: Any) {
        guard let dict = body as? [String: Any],
              let callId = dict["id"] as? Int,
              let method = dict["method"] as? String else {
            return
        }
        let args = dict["args"] as? [Any] ?? []

        switch method {
        case "getNativeInfo":
            resolveGetNativeInfo(callId: callId)

        case "pickPhotos":
            let albumLabel = (args.first as? String)?.trimmingCharacters(in: .whitespacesAndNewlines)
            pendingPhotoPickerCallId = callId
            pendingPhotoPickerAlbumLabel = (albumLabel?.isEmpty == false ? albumLabel! : "Shared from iPhone")
            didSubmitPhotoPickerResults = false
            isPresentingPhotoPicker = true

        case "pickPhotoAlbum":
            startAlbumPickerFlow(callId: callId)

        case "syncLinkedAlbums":
            Task { await runSyncLinkedAlbums(callId: callId) }

        case "listCalendars":
            Task { await handleListCalendars(callId: callId) }

        case "syncCalendarEvents":
            let syncRequest = parseCalendarSyncArgs(args)
            Task {
                await handleSyncCalendarEvents(
                    callId: callId,
                    calendarIds: syncRequest.calendarIds,
                    includeBirthdays: syncRequest.includeBirthdays
                )
            }

        case "startOAuth":
            Task { await handleStartOAuth(callId: callId, args: args) }

        case "switchUnit":
            unitStore?.clearActiveUnit()
            resolve(callId: callId, encodable: ["switched": true])

        case "storeBearerToken":
            handleStoreBearerToken(callId: callId, args: args)

        default:
            reject(callId: callId, message: "Unsupported QuackNative method: \(method)")
        }
    }

    // MARK: - Method Implementations

    private func resolveGetNativeInfo(callId: Int) {
        let unit = currentUnit
        let payload = NativeInfoPayload(
            platform: "ios",
            unitName: unit?.friendlyName ?? "Quack Display",
            unitId: unit?.id ?? unitId,
            homeGroup: unit?.homeGroup ?? .myHome,
            linkedAlbums: unit?.linkedAlbums ?? [],
            calendarSyncEnabled: unit?.calendarSyncEnabled ?? false,
            syncedCalendarIds: unit?.syncedCalendarIds ?? [],
            capabilities: NativeCapabilities(photos: true, calendars: true, oauth: true)
        )
        resolve(callId: callId, encodable: payload)
    }

    private func handleStoreBearerToken(callId: Int, args: [Any]) {
        let token: String?
        if let raw = args.first as? String {
            token = raw
        } else if let obj = args.first as? [String: Any] {
            token = obj["token"] as? String
        } else {
            token = nil
        }

        guard let cleanToken = token?.trimmingCharacters(in: .whitespacesAndNewlines),
              !cleanToken.isEmpty else {
            reject(callId: callId, message: "Bearer token cannot be empty.")
            return
        }

        guard let unitStore, !unitId.isEmpty else {
            reject(callId: callId, message: "No active Quack unit.")
            return
        }

        do {
            try unitStore.saveBearerToken(cleanToken, for: unitId)
            resolve(callId: callId, encodable: ["stored": true])
        } catch {
            reject(callId: callId, message: error.localizedDescription)
        }
    }

    private func handleStartOAuth(callId: Int, args: [Any]) async {
        // Support both startOAuth(authorizeUrl, callbackScheme) and
        // web companion's startOAuth(provider, authorizeUrl, state).
        let provider: String?
        let authorizeURLString: String
        let callbackScheme: String
        let expectedState: String?

        if args.count >= 2,
           let candidateURL = args[1] as? String,
           candidateURL.lowercased().hasPrefix("http") {
            provider = args[0] as? String
            authorizeURLString = candidateURL
            expectedState = args.dropFirst(2).first as? String
            callbackScheme = "quack"
        } else {
            provider = nil
            authorizeURLString = args.first as? String ?? ""
            expectedState = nil
            let rawScheme = (args.dropFirst().first as? String)?.trimmingCharacters(in: .whitespacesAndNewlines)
            callbackScheme = (rawScheme?.isEmpty == false ? rawScheme! : "quack")
        }

        do {
            let result = try await oauthBridge.startOAuth(
                authorizeURLString: authorizeURLString,
                callbackScheme: callbackScheme
            )

            if let provider, !provider.isEmpty,
               let context = activeConnectionContext() {
                try await exchangeOAuthCode(
                    provider: provider,
                    state: result.state ?? expectedState ?? "",
                    code: result.code,
                    baseURL: context.baseURL,
                    bearerToken: context.token
                )
                if let literal = encodeJSONLiteral(["provider": provider, "code": result.code]) {
                    let eventJS = """
                    window.dispatchEvent(new CustomEvent('quack-oauth-complete', { detail: \(literal) }));
                    """
                    webView?.evaluateJavaScript(eventJS, completionHandler: nil)
                }
            }

            resolve(callId: callId, encodable: result)
        } catch {
            reject(callId: callId, message: error.localizedDescription)
        }
    }

    private func exchangeOAuthCode(
        provider: String,
        state: String,
        code: String,
        baseURL: URL,
        bearerToken: String
    ) async throws {
        let url = baseURL.appendingPathComponent("api/auth/oauth/exchange")
        var request = URLRequest(url: url)
        request.httpMethod = "POST"
        request.timeoutInterval = 15
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        request.setValue("Bearer \(bearerToken)", forHTTPHeaderField: "Authorization")
        request.setValue("ios-native", forHTTPHeaderField: "X-Quack-Client")
        request.httpBody = try JSONSerialization.data(withJSONObject: [
            "provider": provider,
            "state": state,
            "code": code
        ])

        let (data, response) = try await URLSession.shared.data(for: request)
        guard let http = response as? HTTPURLResponse,
              (200..<300).contains(http.statusCode) else {
            let msg = String(data: data, encoding: .utf8) ?? ""
            throw PhotoSyncError.serverError(
                statusCode: (response as? HTTPURLResponse)?.statusCode ?? 0,
                message: msg
            )
        }
    }

    // MARK: - PHPicker Flow

    func handlePickedPhotos(_ results: [PHPickerResult]) {
        didSubmitPhotoPickerResults = true
        isPresentingPhotoPicker = false

        guard let callId = pendingPhotoPickerCallId else { return }
        pendingPhotoPickerCallId = nil

        if results.isEmpty {
            resolve(
                callId: callId,
                encodable: PickPhotosResult(
                    uploaded: 0,
                    failed: 0,
                    total: 0,
                    album: LinkedAlbum.makeSlug(label: pendingPhotoPickerAlbumLabel, identifier: "manual-picker"),
                    albumLabel: pendingPhotoPickerAlbumLabel
                )
            )
            return
        }

        guard let context = activeConnectionContext() else {
            reject(callId: callId, message: PhotoSyncError.missingConnectionInfo.localizedDescription)
            return
        }

        let label = pendingPhotoPickerAlbumLabel
        Task {
            do {
                let summary = try await PhotoKitSyncBridge.shared.uploadPickedPhotos(
                    results,
                    albumLabel: label,
                    baseURL: context.baseURL,
                    bearerToken: context.token,
                    progressHandler: { [weak self] progress in
                        Task { @MainActor [weak self] in
                            self?.dispatchSyncProgress(progress)
                        }
                    }
                )
                resolve(callId: callId, encodable: summary)
            } catch {
                reject(callId: callId, message: error.localizedDescription)
            }
        }
    }

    func handlePhotoPickerDismissed() {
        guard !didSubmitPhotoPickerResults, let callId = pendingPhotoPickerCallId else {
            return
        }
        pendingPhotoPickerCallId = nil
        resolve(
            callId: callId,
            encodable: PickPhotosResult(
                uploaded: 0,
                failed: 0,
                total: 0,
                album: LinkedAlbum.makeSlug(label: pendingPhotoPickerAlbumLabel, identifier: "manual-picker"),
                albumLabel: pendingPhotoPickerAlbumLabel
            )
        )
    }

    // MARK: - PHAssetCollection Album Picker Flow

    private func startAlbumPickerFlow(callId: Int) {
        pendingAlbumPickerCallId = callId
        didSelectAlbumInSheet = false
        albumPickerError = nil
        availableAlbums = []
        isLoadingAlbums = true
        isPresentingAlbumPicker = true

        Task {
            do {
                let albums = try await PhotoKitSyncBridge.shared.requestAuthorizationAndListAlbums()
                availableAlbums = albums
                isLoadingAlbums = false
            } catch {
                albumPickerError = error.localizedDescription
                isLoadingAlbums = false
            }
        }
    }

    func handleAlbumSelected(_ albumInfo: PhotoAlbumInfo) {
        didSelectAlbumInSheet = true
        isPresentingAlbumPicker = false

        guard let callId = pendingAlbumPickerCallId else { return }
        pendingAlbumPickerCallId = nil

        guard let unitStore, let context = activeConnectionContext() else {
            reject(callId: callId, message: PhotoSyncError.missingConnectionInfo.localizedDescription)
            return
        }

        let linked = LinkedAlbum(
            id: albumInfo.id,
            slug: LinkedAlbum.makeSlug(label: albumInfo.title, identifier: albumInfo.id),
            label: albumInfo.title,
            lastSyncedAt: nil,
            syncedCount: albumInfo.assetCount
        )
        unitStore.linkAlbum(linked, to: unitId)
        PhotoKitSyncBridge.scheduleBackgroundSync()

        Task {
            do {
                let summary = try await PhotoKitSyncBridge.shared.syncAlbum(
                    linked,
                    baseURL: context.baseURL,
                    bearerToken: context.token,
                    progressHandler: { [weak self] progress in
                        Task { @MainActor [weak self] in
                            self?.dispatchSyncProgress(progress)
                        }
                    }
                )
                unitStore.updateAlbumSyncStats(
                    unitId: unitId,
                    albumId: linked.id,
                    syncedCount: summary.totalInAlbum
                )
                let updatedAlbum = unitStore.savedUnits
                    .first(where: { $0.id == unitId })?
                    .linkedAlbums
                    .first(where: { $0.id == linked.id }) ?? linked

                resolve(
                    callId: callId,
                    encodable: PickAlbumResponse(
                        cancelled: false,
                        album: updatedAlbum,
                        syncResult: summary
                    )
                )
            } catch {
                reject(callId: callId, message: error.localizedDescription)
            }
        }
    }

    func handleAlbumPickerDismissed() {
        guard !didSelectAlbumInSheet, let callId = pendingAlbumPickerCallId else {
            return
        }
        pendingAlbumPickerCallId = nil
        resolve(callId: callId, encodable: ["cancelled": true])
    }

    private func runSyncLinkedAlbums(callId: Int) async {
        guard let unitStore, let context = activeConnectionContext() else {
            reject(callId: callId, message: PhotoSyncError.missingConnectionInfo.localizedDescription)
            return
        }

        let albums = currentUnit?.linkedAlbums ?? []
        var summaries: [SyncSummary] = []

        for album in albums {
            do {
                let summary = try await PhotoKitSyncBridge.shared.syncAlbum(
                    album,
                    baseURL: context.baseURL,
                    bearerToken: context.token,
                    progressHandler: { [weak self] progress in
                        Task { @MainActor [weak self] in
                            self?.dispatchSyncProgress(progress)
                        }
                    }
                )
                unitStore.updateAlbumSyncStats(
                    unitId: unitId,
                    albumId: album.id,
                    syncedCount: summary.totalInAlbum
                )
                summaries.append(summary)
            } catch {
                reject(callId: callId, message: error.localizedDescription)
                return
            }
        }

        resolve(callId: callId, encodable: SyncAllResponse(albums: summaries))
    }

    // MARK: - EventKit Calendar Sync

    private func parseCalendarSyncArgs(_ args: [Any]) -> (calendarIds: [String]?, includeBirthdays: Bool) {
        var calendarIds: [String]?
        var includeBirthdays = true

        if let dict = args.first as? [String: Any] {
            if let ids = dict["calendarIds"] as? [String] {
                calendarIds = ids
            }
            if let include = dict["includeBirthdays"] as? Bool {
                includeBirthdays = include
            }
        } else if let ids = args.first as? [String] {
            calendarIds = ids
            if args.count >= 2, let include = args[1] as? Bool {
                includeBirthdays = include
            }
        } else if let include = args.first as? Bool {
            includeBirthdays = include
        }

        return (calendarIds, includeBirthdays)
    }

    private func handleListCalendars(callId: Int) async {
        do {
            let calendars = try await EventKitSyncBridge.shared.availableCalendars()
            resolve(callId: callId, encodable: ListCalendarsResponse(calendars: calendars))
        } catch {
            reject(callId: callId, message: error.localizedDescription)
        }
    }

    private func handleSyncCalendarEvents(
        callId: Int,
        calendarIds: [String]?,
        includeBirthdays: Bool
    ) async {
        guard let unitStore, let context = activeConnectionContext() else {
            reject(callId: callId, message: CalendarSyncError.invalidEndpoint.localizedDescription)
            return
        }

        let storedIds = currentUnit?.syncedCalendarIds ?? []
        let effectiveIds: [String]?
        if let calendarIds {
            effectiveIds = calendarIds.isEmpty ? nil : calendarIds
        } else {
            effectiveIds = storedIds.isEmpty ? nil : storedIds
        }

        do {
            let granted = try await EventKitSyncBridge.shared.requestAccess()
            guard granted else {
                reject(callId: callId, message: CalendarSyncError.calendarAccessDenied.localizedDescription)
                return
            }

            let summary = try await EventKitSyncBridge.shared.syncEvents(
                to: context.baseURL,
                bearerToken: context.token,
                calendarIds: effectiveIds,
                includeBirthdays: includeBirthdays
            )

            unitStore.updateCalendarSync(
                unitId: unitId,
                enabled: true,
                calendarIds: effectiveIds ?? []
            )
            EventKitSyncBridge.scheduleBackgroundSync()

            resolve(
                callId: callId,
                encodable: SyncCalendarEventsResponse(
                    ok: true,
                    syncedCount: summary.syncedCount,
                    birthdayCount: summary.birthdayCount,
                    calendarCount: summary.calendarCount
                )
            )
        } catch {
            reject(callId: callId, message: error.localizedDescription)
        }
    }

    // MARK: - Helpers

    private var currentUnit: SavedUnit? {
        unitStore?.savedUnits.first { $0.id == unitId }
    }

    private func activeConnectionContext() -> (baseURL: URL, token: String)? {
        guard let unitStore,
              let unit = currentUnit,
              let discovery,
              let baseURL = unitStore.resolveConnectionURL(for: unit, discovered: discovery.discoveredUnits),
              let token = unitStore.token(for: unit.id) else {
            return nil
        }
        return (baseURL, token)
    }

    private func dispatchSyncProgress(_ progress: SyncProgress) {
        guard let jsonLiteral = encodeJSONLiteral(progress) else { return }
        let script = """
        window.dispatchEvent(new CustomEvent('quack-photo-sync-progress', { detail: \(jsonLiteral) }));
        """
        webView?.evaluateJavaScript(script, completionHandler: nil)
    }

    private func resolve<T: Encodable>(callId: Int, encodable value: T) {
        guard let jsonLiteral = encodeJSONLiteral(value) else {
            reject(callId: callId, message: "Failed to encode native response.")
            return
        }
        let script = "window.__quackResolve(\(callId), \(jsonLiteral));"
        webView?.evaluateJavaScript(script, completionHandler: nil)
    }

    private func reject(callId: Int, message: String) {
        let escaped = encodeJSONLiteral(message) ?? "\"Unknown error\""
        let script = "window.__quackReject(\(callId), \(escaped));"
        webView?.evaluateJavaScript(script, completionHandler: nil)
    }

    private func encodeJSONLiteral<T: Encodable>(_ value: T) -> String? {
        let encoder = JSONEncoder()
        encoder.dateEncodingStrategy = .iso8601
        guard let data = try? encoder.encode(value),
              let raw = String(data: data, encoding: .utf8) else {
            return nil
        }
        // Escape U+2028 / U+2029 so JSON is always valid inside JavaScript source.
        return raw
            .replacingOccurrences(of: "\u{2028}", with: "\\u2028")
            .replacingOccurrences(of: "\u{2029}", with: "\\u2029")
    }
}

private struct NativeCapabilities: Codable, Sendable {
    let photos: Bool
    let calendars: Bool
    let oauth: Bool
}

private struct NativeInfoPayload: Codable, Sendable {
    let platform: String
    let unitName: String
    let unitId: String
    let homeGroup: HomeGroup
    let linkedAlbums: [LinkedAlbum]
    let calendarSyncEnabled: Bool
    let syncedCalendarIds: [String]
    let capabilities: NativeCapabilities
}

private struct ListCalendarsResponse: Codable, Sendable {
    let calendars: [CalendarSourceInfo]
}

private struct SyncCalendarEventsResponse: Codable, Sendable {
    let ok: Bool
    let syncedCount: Int
    let birthdayCount: Int
    let calendarCount: Int
}

private struct PickAlbumResponse: Codable {
    let cancelled: Bool
    let album: LinkedAlbum
    let syncResult: SyncSummary
}

private struct SyncAllResponse: Codable {
    let albums: [SyncSummary]
}

// MARK: - WKWebView Wrapper

private struct QuackWKWebView: UIViewRepresentable {
    let url: URL
    let bearerToken: String?
    let reloadTrigger: UUID
    let bridge: CompanionWebBridge
    let onLoadSucceeded: @MainActor @Sendable () -> Void
    let onLoadFailed: @MainActor @Sendable (Error) -> Void

    func makeCoordinator() -> Coordinator {
        Coordinator(
            bridge: bridge,
            onLoadSucceeded: onLoadSucceeded,
            onLoadFailed: onLoadFailed
        )
    }

    func makeUIView(context: Context) -> WKWebView {
        let config = WKWebViewConfiguration()
        config.allowsInlineMediaPlayback = true
        config.applicationNameForUserAgent = "QuackCompanion-iOS/1.0"

        let userScript = WKUserScript(
            source: Self.bridgeUserScript,
            injectionTime: .atDocumentStart,
            forMainFrameOnly: true
        )
        config.userContentController.addUserScript(userScript)
        config.userContentController.add(
            WeakScriptMessageHandler(delegate: context.coordinator),
            name: "quackNative"
        )

        let webView = WKWebView(frame: .zero, configuration: config)
        webView.navigationDelegate = context.coordinator
        webView.isOpaque = false
        webView.backgroundColor = UIColor(red: 0, green: 0, blue: 0, alpha: 1)
        webView.scrollView.backgroundColor = UIColor(red: 0, green: 0, blue: 0, alpha: 1)

        bridge.attach(webView: webView)
        context.coordinator.load(url: url, token: bearerToken, trigger: reloadTrigger, in: webView)
        return webView
    }

    func updateUIView(_ webView: WKWebView, context: Context) {
        bridge.attach(webView: webView)
        context.coordinator.loadIfNeeded(url: url, token: bearerToken, trigger: reloadTrigger, in: webView)
    }

    static func dismantleUIView(_ webView: WKWebView, coordinator: Coordinator) {
        webView.configuration.userContentController.removeScriptMessageHandler(forName: "quackNative")
    }

    final class Coordinator: NSObject, WKNavigationDelegate, WKScriptMessageHandler {
        private let bridge: CompanionWebBridge
        private let onLoadSucceeded: @MainActor @Sendable () -> Void
        private let onLoadFailed: @MainActor @Sendable (Error) -> Void
        private var lastLoadedURL: URL?
        private var lastReloadTrigger: UUID?
        private var lastToken: String?

        init(
            bridge: CompanionWebBridge,
            onLoadSucceeded: @escaping @MainActor @Sendable () -> Void,
            onLoadFailed: @escaping @MainActor @Sendable (Error) -> Void
        ) {
            self.bridge = bridge
            self.onLoadSucceeded = onLoadSucceeded
            self.onLoadFailed = onLoadFailed
        }

        func load(url: URL, token: String?, trigger: UUID, in webView: WKWebView) {
            lastLoadedURL = url
            lastReloadTrigger = trigger
            lastToken = token

            var request = URLRequest(url: url)
            request.cachePolicy = .useProtocolCachePolicy
            request.timeoutInterval = 15
            request.setValue("ios-native", forHTTPHeaderField: "X-Quack-Client")
            if let token, !token.isEmpty {
                request.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
                if let host = url.host,
                   let cookie = HTTPCookie(properties: [
                       .name: "quack_companion",
                       .value: token,
                       .domain: host,
                       .path: "/",
                   ]) {
                    webView.configuration.websiteDataStore.httpCookieStore.setCookie(cookie) {
                        Task { @MainActor in
                            webView.load(request)
                        }
                    }
                    return
                }
            }
            webView.load(request)
        }

        func loadIfNeeded(url: URL, token: String?, trigger: UUID, in webView: WKWebView) {
            guard lastLoadedURL != url || lastReloadTrigger != trigger || lastToken != token else {
                return
            }
            load(url: url, token: token, trigger: trigger, in: webView)
        }

        func userContentController(
            _ userContentController: WKUserContentController,
            didReceive message: WKScriptMessage
        ) {
            guard message.name == "quackNative" else { return }
            MainActor.assumeIsolated {
                bridge.handleScriptMessage(body: message.body)
            }
        }

        func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) {
            MainActor.assumeIsolated {
                onLoadSucceeded()
            }
        }

        func webView(
            _ webView: WKWebView,
            didFailProvisionalNavigation navigation: WKNavigation!,
            withError error: Error
        ) {
            let nsError = error as NSError
            if nsError.domain == NSURLErrorDomain && nsError.code == NSURLErrorCancelled {
                return
            }
            MainActor.assumeIsolated {
                onLoadFailed(error)
            }
        }

        func webView(_ webView: WKWebView, didFail navigation: WKNavigation!, withError error: Error) {
            let nsError = error as NSError
            if nsError.domain == NSURLErrorDomain && nsError.code == NSURLErrorCancelled {
                return
            }
            MainActor.assumeIsolated {
                onLoadFailed(error)
            }
        }
    }

    private static let bridgeUserScript = #"""
    (() => {
      if (window.QuackNative && window.QuackNative.isNative) {
        return;
      }

      let nextCallId = 1;
      const pending = new Map();

      window.__quackResolve = (id, value) => {
        const entry = pending.get(id);
        if (!entry) return;
        pending.delete(id);
        entry.resolve(value);
      };

      window.__quackReject = (id, message) => {
        const entry = pending.get(id);
        if (!entry) return;
        pending.delete(id);
        entry.reject(new Error(typeof message === 'string' ? message : 'Native bridge error'));
      };

      function callNative(method, ...args) {
        return new Promise((resolve, reject) => {
          const id = nextCallId++;
          pending.set(id, { resolve, reject });
          try {
            window.webkit.messageHandlers.quackNative.postMessage({ id, method, args });
          } catch (err) {
            pending.delete(id);
            reject(err);
          }
        });
      }

      Object.defineProperty(window, 'QuackNative', {
        configurable: false,
        enumerable: true,
        writable: false,
        value: Object.freeze({
          isNative: true,
          getNativeInfo: () => callNative('getNativeInfo'),
          pickPhotos: (albumLabel) => callNative('pickPhotos', albumLabel ?? 'Shared from iPhone'),
          pickPhotoAlbum: () => callNative('pickPhotoAlbum'),
          syncLinkedAlbums: () => callNative('syncLinkedAlbums'),
          listCalendars: () => callNative('listCalendars'),
          syncCalendarEvents: (...args) => callNative('syncCalendarEvents', ...args),
          startOAuth: (...args) => callNative('startOAuth', ...args),
          switchUnit: () => callNative('switchUnit'),
          storeBearerToken: (token) => callNative('storeBearerToken', token)
        })
      });
    })();
    """#
}

private final class WeakScriptMessageHandler: NSObject, WKScriptMessageHandler {
    private weak var delegate: WKScriptMessageHandler?

    init(delegate: WKScriptMessageHandler) {
        self.delegate = delegate
    }

    func userContentController(
        _ userContentController: WKUserContentController,
        didReceive message: WKScriptMessage
    ) {
        delegate?.userContentController(userContentController, didReceive: message)
    }
}

// MARK: - Native Photo & Album Pickers

private struct PhotoPickerSheet: UIViewControllerRepresentable {
    let onFinish: ([PHPickerResult]) -> Void

    func makeCoordinator() -> Coordinator {
        Coordinator(onFinish: onFinish)
    }

    func makeUIViewController(context: Context) -> PHPickerViewController {
        var config = PHPickerConfiguration(photoLibrary: .shared())
        config.selectionLimit = 0
        config.filter = .images
        config.preferredAssetRepresentationMode = .current

        let controller = PHPickerViewController(configuration: config)
        controller.delegate = context.coordinator
        return controller
    }

    func updateUIViewController(_ uiViewController: PHPickerViewController, context: Context) {}

    final class Coordinator: NSObject, PHPickerViewControllerDelegate {
        private let onFinish: ([PHPickerResult]) -> Void

        init(onFinish: @escaping ([PHPickerResult]) -> Void) {
            self.onFinish = onFinish
        }

        func picker(_ picker: PHPickerViewController, didFinishPicking results: [PHPickerResult]) {
            onFinish(results)
        }
    }
}

private struct AlbumPickerSheet: View {
    let albums: [PhotoAlbumInfo]
    let isLoading: Bool
    let errorMessage: String?
    let onSelect: (PhotoAlbumInfo) -> Void
    let onCancel: () -> Void

    private var groupedCategories: [(category: String, items: [PhotoAlbumInfo])] {
        let order = ["Favorites", "My Albums", "Shared Albums", "Smart Albums"]
        let grouped = Dictionary(grouping: albums, by: \.category)
        return order.compactMap { category in
            guard let items = grouped[category], !items.isEmpty else { return nil }
            return (category, items)
        }
    }

    var body: some View {
        NavigationStack {
            ZStack {
                QuackTheme.background.ignoresSafeArea()

                if isLoading {
                    VStack(spacing: 12) {
                        ProgressView().tint(QuackTheme.gold)
                        Text("Loading iCloud & local albums\u{2026}")
                            .font(.subheadline)
                            .foregroundStyle(QuackTheme.mutedForeground)
                    }
                } else if let errorMessage {
                    VStack(spacing: 16) {
                        Image(systemName: "photo.on.rectangle.angled")
                            .font(.largeTitle)
                            .foregroundStyle(QuackTheme.gold)
                        Text(errorMessage)
                            .font(.subheadline)
                            .foregroundStyle(QuackTheme.foreground)
                            .multilineTextAlignment(.center)
                            .padding(.horizontal, 24)
                        Button("Open Settings") {
                            if let url = URL(string: UIApplication.openSettingsURLString) {
                                UIApplication.shared.open(url)
                            }
                        }
                        .buttonStyle(.borderedProminent)
                        .tint(QuackTheme.gold)
                        .foregroundStyle(QuackTheme.background)
                    }
                } else if albums.isEmpty {
                    Text("No photo albums with images were found.")
                        .font(.subheadline)
                        .foregroundStyle(QuackTheme.mutedForeground)
                } else {
                    List {
                        ForEach(groupedCategories, id: \.category) { group in
                            Section(group.category) {
                                ForEach(group.items) { album in
                                    Button {
                                        onSelect(album)
                                    } label: {
                                        HStack {
                                            VStack(alignment: .leading, spacing: 3) {
                                                Text(album.title)
                                                    .font(.body.weight(.medium))
                                                    .foregroundStyle(QuackTheme.foreground)
                                                Text("\(album.assetCount) \(album.assetCount == 1 ? "photo" : "photos")")
                                                    .font(.caption)
                                                    .foregroundStyle(QuackTheme.mutedForeground)
                                            }
                                            Spacer()
                                            Image(systemName: "chevron.right")
                                                .font(.caption.weight(.semibold))
                                                .foregroundStyle(QuackTheme.gold)
                                        }
                                    }
                                    .listRowBackground(QuackTheme.surface)
                                }
                            }
                        }
                    }
                    .scrollContentBackground(.hidden)
                }
            }
            .navigationTitle("Link Photo Album")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel", action: onCancel)
                        .foregroundStyle(QuackTheme.mutedForeground)
                }
            }
        }
        .preferredColorScheme(.dark)
    }
}
