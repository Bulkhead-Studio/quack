// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Foundation
import Observation
import QuackKit
import UIKit

/// Single-owner iOS voice controller uniting the local Rust `quack-mobile-ffi` harness,
/// hardware-AEC `.voiceChat` audio I/O, live 24 kHz output metering, `CoreHaptics`,
/// opt-in 1 fps Gemini Live camera vision, `ActivityKit` Dynamic Island sync,
/// `SameHome` peer sync, and Siri-style nearby-display priority.
@MainActor
@Observable
final class QuackVoiceController {
    private static let wallHubDefaultsKey = "org.projectquack.ipad.wall_hub_mode"

    private(set) var phase: QuackVoicePhase = .idle
    private(set) var inputCaption: String = ""
    private(set) var outputCaption: String = ""
    private(set) var toolBadges: [VoiceToolBadge] = []
    private(set) var micLevel: Double = 0
    private(set) var outputLevel: Double = 0
    private(set) var yieldedByDisplayName: String?
    private(set) var lastSyncSnapshot: MobileSyncSnapshot?
    private(set) var lastSyncedAt: Date?
    private(set) var isSyncingHome = false
    private(set) var isCameraStreaming = false
    private(set) var isHoldToTalkActive = false
    private(set) var isWallHubMode: Bool
    private(set) var errorMessage: String?

    var proximity: MobileProximityState = MobileProximityState() {
        didSet {
            Task { await backend?.setProximity(proximity) }
            syncLiveActivity()
        }
    }

    let isDemoMode: Bool
    let visionCapture = QuackVisionCapture()
    private let keyStore: QuackVoiceKeyStore
    private let audioIO: AVAudioVoiceIO
    private let haptics = QuackVoiceHaptics()
    private let activityManager = QuackVoiceActivityManager()
    private var backend: (any QuackVoiceBackendProtocol)?
    private var connectedPeers: [HomePeerConnection] = []
    private var demoTask: Task<Void, Never>?
    private var resetOutputCaptionOnNextDelta = false

    var hasAPIKey: Bool {
        isDemoMode || keyStore.hasGeminiAPIKey
    }

    var isRustEngineLinked: Bool {
        backend != nil || isDemoMode
    }

    var isIPad: Bool {
        UIDevice.current.userInterfaceIdiom == .pad
    }

    init(
        isDemoMode: Bool = false,
        keyStore: QuackVoiceKeyStore = QuackVoiceKeyStore(),
        backend: (any QuackVoiceBackendProtocol)? = nil
    ) {
        self.isDemoMode = isDemoMode
        self.keyStore = keyStore
        self.audioIO = AVAudioVoiceIO()
        self.isWallHubMode = UIDevice.current.userInterfaceIdiom == .pad
            && UserDefaults.standard.bool(forKey: Self.wallHubDefaultsKey)
        self.proximity.audioRoute = AVAudioVoiceIO.currentAudioRoute()

        if isDemoMode {
            self.proximity.nearbyDisplay = NearbyDisplayInfo(
                unitId: DemoFlockData.kitchenUnitId,
                friendlyName: "Kitchen",
                isLAN: true,
                seenAgeMs: 400
            )
            self.lastSyncSnapshot = MobileSyncSnapshot(
                unitId: DemoFlockData.kitchenUnitId,
                friendlyName: "Kitchen",
                room: "Kitchen",
                uiLanguage: "en",
                spokenLanguages: ["en", "he", "ru"],
                voiceName: "Kore",
                homeAssistantConnected: true,
                homeEntities: [
                    SyncedHomeEntitySummary(entityId: "light.kitchen", friendlyName: "Kitchen", state: "on", areaName: "Kitchen"),
                    SyncedHomeEntitySummary(entityId: "light.living_room", friendlyName: "Living Room", state: "off", areaName: "Living Room"),
                ],
                householdMemoryFacts: ["Household uses Celsius"],
                activeTimers: [],
                wakePhase: "idle",
                syncedAtUnixMs: UInt64(Date().timeIntervalSince1970 * 1000)
            )
            self.lastSyncedAt = Date()
            return
        }

        if let injected = backend {
            self.backend = injected
            wireBackendAndAudio(injected)
        } else {
            let dir = Self.resolveStateDirectory()
            let deviceName = UIDevice.current.name
            let uid = Self.resolvePersistentMobileUnitId()
            if let rust = try? RustMobileVoiceBackend(
                dataDirURL: dir,
                unitId: uid,
                friendlyName: deviceName
            ) {
                self.backend = rust
                wireBackendAndAudio(rust)
            }
        }
        applyWallHubRole()
    }

    // MARK: - Keychain API Key

    func saveGeminiAPIKey(_ key: String) throws {
        try keyStore.saveGeminiAPIKey(key)
        errorMessage = nil
    }

    func clearGeminiAPIKey() {
        keyStore.clearGeminiAPIKey()
    }

    // MARK: - Flock, Proximity & Wall Hub Mode

    func updateFlockContext(from coordinator: FlockCoordinator) {
        guard !isDemoMode else { return }
        let tokenStore = KeychainTokenStore.shared
        var peers: [HomePeerConnection] = []
        var bestNearby: NearbyDisplayInfo?

        for unit in coordinator.unitStore.savedUnits where unit.homeGroup == .myHome {
            guard let token = tokenStore.loadToken(for: unit.id) else { continue }
            let route = coordinator.unitStore.activeRoute(for: unit.id)
                ?? coordinator.unitStore.orderedCandidateRoutes(for: unit).first
            guard let baseURLString = route?.url?.absoluteString
                ?? unit.lastKnownEndpointURLString
                ?? unit.remoteURLString,
                !baseURLString.isEmpty else {
                continue
            }
            let isLAN = route?.kind == .lan
            let peer = HomePeerConnection(
                unitId: unit.id,
                friendlyName: unit.friendlyName,
                baseURL: baseURLString,
                bearerToken: token,
                isLAN: isLAN
            )
            peers.append(peer)

            if isLAN, bestNearby == nil {
                let isLiveOnLAN = coordinator.statesByUnitId[unit.id] != nil
                let ageMs: UInt64 = isLiveOnLAN
                    ? 0
                    : UInt64(max(0, Date().timeIntervalSince(route?.lastSuccessAt ?? Date()) * 1000))
                bestNearby = NearbyDisplayInfo(
                    unitId: unit.id,
                    friendlyName: unit.friendlyName,
                    isLAN: true,
                    seenAgeMs: ageMs
                )
            }
        }

        connectedPeers = peers
        proximity.nearbyDisplay = bestNearby
        proximity.audioRoute = AVAudioVoiceIO.currentAudioRoute()

        let preferredPeer = peers.first(where: \.isLAN) ?? peers.first
        Task {
            await backend?.setHomePeer(preferredPeer)
            await backend?.setProximity(proximity)
        }
    }

    func syncFromHomeIfPaired() async {
        guard !isDemoMode, let backend, !connectedPeers.isEmpty else { return }
        isSyncingHome = true
        defer { isSyncingHome = false }
        do {
            let snap = try await backend.syncFromHome()
            lastSyncSnapshot = snap
            lastSyncedAt = Date()
        } catch {
            // Fail open: local iPhone harness continues standalone cleanly.
        }
    }

    func togglePreferNearbyDisplayForSound() {
        proximity.preferNearbyDisplayForSound.toggle()
        proximity.explicitLocalOverride = false
    }

    func toggleWallHubMode() {
        isWallHubMode.toggle()
        UserDefaults.standard.set(isWallHubMode, forKey: Self.wallHubDefaultsKey)
        if isWallHubMode {
            proximity.explicitLocalOverride = true
        } else {
            proximity.explicitLocalOverride = false
        }
        applyWallHubRole()
        haptics.playToolDone(succeeded: true)
    }

    private func applyWallHubRole() {
        UIApplication.shared.isIdleTimerDisabled = isWallHubMode
        let targetClass: MobileDeviceClass = isWallHubMode ? .fixedDisplay : (isIPad ? .tabletDisplay : .mobile)
        Task { await backend?.setDeviceClass(targetClass) }
    }

    // MARK: - Voice Turns, Walkie-Talkie PTT, Camera Vision & Undo

    func startTurn(trigger: String = "tap", initialText: String? = nil) async {
        errorMessage = nil
        yieldedByDisplayName = nil

        if isDemoMode {
            haptics.playWake()
            startDemoTurn(initialText: initialText)
            return
        }

        guard let backend else {
            errorMessage = RustVoiceBackendError.ffiUnavailable.localizedDescription
            phase = .error
            return
        }

        guard let apiKey = keyStore.loadGeminiAPIKey(), !apiKey.isEmpty else {
            errorMessage = "Add your Gemini API key to talk directly from iPhone."
            phase = .idle
            return
        }

        // For hands-free/ambient wakes on home LAN, yield to any nearby fixed Quack display
        // within 180 ms (Siri-style priority) before opening Gemini Live unless in Wall Hub mode.
        if trigger == "wake" && !isWallHubMode {
            let lanPeers = connectedPeers.filter(\.isLAN)
            if !lanPeers.isEmpty {
                let outcome = await backend.arbitrateWake(peers: lanPeers, acousticRMSdBFS: nil)
                if case .yieldToDisplay(_, let displayName, _) = outcome {
                    yieldedByDisplayName = displayName
                    phase = .yielded
                    haptics.playYielded()
                    syncLiveActivity()
                    return
                }
            }
        }

        let wantMic = initialText == nil
        let micGranted: Bool
        if wantMic {
            micGranted = await AVAudioVoiceIO.requestMicrophonePermission()
            guard micGranted else {
                errorMessage = "Microphone access is required for live voice conversations."
                phase = .error
                return
            }
        } else {
            micGranted = false
        }
        do {
            // Always start audio output so Gemini Live's 24 kHz spoken response plays on text turns too.
            try audioIO.start(enableMic: micGranted)
        } catch {
            errorMessage = "Audio session failed: \(error.localizedDescription)"
            phase = .error
            return
        }

        inputCaption = initialText ?? ""
        outputCaption = ""
        resetOutputCaptionOnNextDelta = false
        outputLevel = 0
        toolBadges = []
        phase = .connecting
        haptics.playWake()
        syncLiveActivity()

        do {
            let request = VoiceTurnStartRequest(
                apiKey: apiKey,
                voice: lastSyncSnapshot?.voiceName,
                trigger: trigger,
                initialText: initialText
            )
            _ = try await backend.startVoiceTurn(request)
        } catch {
            audioIO.stop()
            stopCameraVision()
            errorMessage = error.localizedDescription
            phase = .error
            syncLiveActivity()
        }
    }

    func beginWalkieTalkieHold() {
        guard !isHoldToTalkActive else { return }
        isHoldToTalkActive = true
        haptics.playHoldStart()
        if !phase.isActive {
            Task { await startTurn(trigger: "ptt") }
        }
    }

    func commitWalkieTalkieRelease() {
        guard isHoldToTalkActive else { return }
        isHoldToTalkActive = false
        haptics.playToolDone(succeeded: true)
        if !isDemoMode {
            backend?.commitAudio()
        }
    }

    func lockWalkieTalkieToHandsFree() {
        guard isHoldToTalkActive else { return }
        isHoldToTalkActive = false
        haptics.playHoldLock()
    }

    func cancelWalkieTalkie() {
        isHoldToTalkActive = false
        haptics.playCancel()
        stop()
    }

    func toggleCameraVision() async {
        if isCameraStreaming {
            stopCameraVision()
            return
        }
        if isDemoMode {
            isCameraStreaming = true
            haptics.playToolDone(succeeded: true)
            return
        }
        let granted = await QuackVisionCapture.requestCameraPermission()
        guard granted else {
            errorMessage = "Camera access is required for Live Vision."
            return
        }
        if !phase.isActive {
            await startTurn(trigger: "vision")
            guard phase.isActive else { return }
        }
        isCameraStreaming = true
        haptics.playToolDone(succeeded: true)
        let activeBackend = backend
        visionCapture.start { jpegData in
            _ = activeBackend?.pushVideoJPEG(jpegData)
        }
    }

    func stopCameraVision() {
        guard isCameraStreaming else { return }
        isCameraStreaming = false
        visionCapture.stop()
    }

    func undoToolBadge(_ badge: VoiceToolBadge) async {
        guard let undoPrompt = badge.undoPrompt, !badge.isUndone else { return }
        if let idx = toolBadges.firstIndex(where: { $0.id == badge.id }) {
            toolBadges[idx].isUndone = true
            toolBadges[idx].timerEndDate = nil
        }
        haptics.playCancel()
        syncLiveActivity()
        if isDemoMode {
            outputCaption = "Undone: \(badge.displayLabel)."
            return
        }
        await sendText(undoPrompt)
    }

    func sendText(_ text: String) async {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        if !phase.isActive {
            await startTurn(trigger: "text", initialText: trimmed)
            return
        }
        inputCaption = trimmed
        outputCaption = ""
        if isDemoMode {
            startDemoTurn(initialText: trimmed)
            return
        }
        do {
            try await backend?.sendTextTurn(trimmed)
        } catch {
            errorMessage = error.localizedDescription
        }
    }

    func interrupt() {
        audioIO.flushPlayback()
        outputLevel = 0
        haptics.playBargeIn()
        if isDemoMode {
            phase = .listening
            syncLiveActivity()
            return
        }
        backend?.interrupt()
    }

    func stop() {
        demoTask?.cancel()
        demoTask = nil
        isHoldToTalkActive = false
        stopCameraVision()
        audioIO.stop()
        backend?.stopVoiceTurn()
        phase = .idle
        micLevel = 0
        outputLevel = 0
        activityManager.end()
    }

    // MARK: - Wiring & Demo

    private func wireBackendAndAudio(_ backend: any QuackVoiceBackendProtocol) {
        let audio = self.audioIO
        backend.setAudioOutputHandler { samples in
            audio.enqueuePCM24k(samples)
        }
        backend.setEventHandler { [weak self] event in
            Task { @MainActor [weak self] in
                self?.handleEngineEvent(event)
            }
        }
        audio.setCallbacks(
            onMicFrame: { [weak self] samples, rmsDbfs in
                backend.pushMicPCM16(samples)
                let normalized = max(0.0, min(1.0, Double((rmsDbfs + 55.0) / 45.0)))
                Task { @MainActor [weak self] in
                    self?.micLevel = normalized
                }
            },
            onOutputLevel: { [weak self] rmsDbfs in
                let normalized = max(0.0, min(1.0, Double((rmsDbfs + 52.0) / 42.0)))
                Task { @MainActor [weak self] in
                    self?.outputLevel = normalized
                }
            },
            onRouteChanged: { [weak self] newRoute in
                Task { @MainActor [weak self] in
                    self?.proximity.audioRoute = newRoute
                }
            },
            onInterrupted: { [weak self] in
                Task { @MainActor [weak self] in
                    self?.stop()
                }
            }
        )
    }

    private func handleEngineEvent(_ event: QuackVoiceEngineEvent) {
        switch event {
        case .state(let newPhase, _):
            phase = newPhase
            if newPhase != .speaking {
                outputLevel = 0
            }
            if newPhase == .idle {
                audioIO.stop()
                stopCameraVision()
                micLevel = 0
                outputLevel = 0
                isHoldToTalkActive = false
            }
            syncLiveActivity()
        case .inputCaption(let text):
            inputCaption = text
            resetOutputCaptionOnNextDelta = true
            syncLiveActivity()
        case .outputCaption(let delta):
            if resetOutputCaptionOnNextDelta {
                outputCaption = ""
                resetOutputCaptionOnNextDelta = false
            }
            outputCaption += delta
            syncLiveActivity()
        case .toolCall(let callId, let tool, let delegated):
            toolBadges.append(VoiceToolBadge(id: callId, tool: tool, delegatedDisplayName: delegated))
            syncLiveActivity()
        case .toolResult(let callId, let tool, let ok, let timerSecs, let timerLabel):
            if let idx = toolBadges.firstIndex(where: { $0.id == callId }) {
                toolBadges[idx].isCompleted = true
                toolBadges[idx].succeeded = ok
                toolBadges[idx].timerLabel = timerLabel
                if let timerSecs, timerSecs > 0 {
                    toolBadges[idx].timerEndDate = Date().addingTimeInterval(timerSecs)
                }
                if ok {
                    toolBadges[idx].undoPrompt = VoiceToolBadge.defaultUndoPrompt(for: tool, timerLabel: timerLabel)
                }
            }
            haptics.playToolDone(succeeded: ok)
            syncLiveActivity()
        case .bargeIn:
            audioIO.flushPlayback()
            outputCaption = ""
            outputLevel = 0
            haptics.playBargeIn()
            syncLiveActivity()
        case .turnComplete(let closure):
            outputLevel = 0
            resetOutputCaptionOnNextDelta = true
            if closure == "close_mic" {
                audioIO.stop()
                stopCameraVision()
            }
            syncLiveActivity()
        case .yielded(_, let name, _):
            yieldedByDisplayName = name
            phase = .yielded
            audioIO.stop()
            stopCameraVision()
            haptics.playYielded()
            syncLiveActivity()
        case .error(let message):
            errorMessage = message
            phase = .error
            audioIO.stop()
            stopCameraVision()
            haptics.playToolDone(succeeded: false)
            syncLiveActivity()
        }
    }

    private func syncLiveActivity() {
        let activeTimer = toolBadges.last { $0.timerEndDate != nil && !$0.isUndone }
        let delegated = toolBadges.last { $0.delegatedDisplayName != nil && !$0.isUndone }?.delegatedDisplayName
        let routeText = proximity.audioRoute.isPersonalRoute
            ? proximity.audioRoute.shortLabel
            : (proximity.willYieldSoundToNearbyDisplay ? "Nearby Display" : "iPhone")
        activityManager.sync(
            phase: phase,
            caption: outputCaption.isEmpty ? inputCaption : outputCaption,
            routeLabel: routeText,
            delegatedDisplayName: delegated ?? yieldedByDisplayName,
            activeTimer: activeTimer
        )
    }

    private func startDemoTurn(initialText: String?) {
        demoTask?.cancel()
        inputCaption = initialText ?? "Set a 5-minute pasta timer and play rain sounds"
        outputCaption = ""
        toolBadges = []
        phase = .listening
        micLevel = 0.55
        outputLevel = 0
        demoTask = Task { @MainActor in
            try? await Task.sleep(for: .milliseconds(350))
            guard !Task.isCancelled else { return }
            micLevel = 0
            phase = .thinking
            let delegated = proximity.delegatedDisplayName(for: "sounds.play")
            toolBadges = [
                VoiceToolBadge(id: "demo-timer", tool: "timer.set"),
                VoiceToolBadge(id: "demo-sound", tool: "sounds.play", delegatedDisplayName: delegated),
            ]
            try? await Task.sleep(for: .milliseconds(450))
            guard !Task.isCancelled else { return }
            toolBadges[0].isCompleted = true
            toolBadges[0].succeeded = true
            toolBadges[0].timerLabel = "Pasta"
            toolBadges[0].timerEndDate = Date().addingTimeInterval(300)
            toolBadges[0].undoPrompt = VoiceToolBadge.defaultUndoPrompt(for: "timer.set", timerLabel: "Pasta")
            toolBadges[1].isCompleted = true
            toolBadges[1].succeeded = true
            toolBadges[1].undoPrompt = VoiceToolBadge.defaultUndoPrompt(for: "sounds.play", timerLabel: nil)
            haptics.playToolDone(succeeded: true)
            phase = .speaking
            outputLevel = 0.72
            if let delegated {
                outputCaption = "5-minute pasta timer set, and playing rain sounds on \(delegated)."
            } else {
                outputCaption = "5-minute pasta timer set, and playing gentle rain sounds on iPhone."
            }
        }
    }

    private static func resolveStateDirectory() -> URL {
        if let appGroupId = Bundle.main.object(forInfoDictionaryKey: "QuackAppGroupIdentifier") as? String,
           !appGroupId.isEmpty,
           let groupURL = FileManager.default.containerURL(forSecurityApplicationGroupIdentifier: appGroupId) {
            return groupURL.appendingPathComponent("quack-mobile-runtime", isDirectory: true)
        }
        let appSupport = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first
            ?? FileManager.default.temporaryDirectory
        return appSupport.appendingPathComponent("quack-mobile-runtime", isDirectory: true)
    }

    private static func resolvePersistentMobileUnitId() -> String {
        let key = "org.projectquack.mobile.unit_id"
        if let existing = UserDefaults.standard.string(forKey: key), !existing.isEmpty {
            return existing
        }
        let fresh = "ios-\(UUID().uuidString.prefix(12).lowercased())"
        UserDefaults.standard.set(fresh, forKey: key)
        return fresh
    }
}
