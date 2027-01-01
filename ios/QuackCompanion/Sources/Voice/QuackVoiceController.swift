// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Foundation
import Observation
import QuackKit
import UIKit

/// Single-owner iOS voice controller uniting the local Rust `quack-mobile-ffi` harness,
/// hardware-AEC `.voiceChat` audio I/O, live 24 kHz output metering, `CoreHaptics`,
/// opt-in 1 fps Gemini Live camera vision, `ActivityKit` Dynamic Island sync,
/// `SameHome` peer sync, and paired-display turn ownership.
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
    private(set) var lastSyncSnapshot: MobileSyncSnapshot?
    private(set) var lastSyncedAt: Date?
    private(set) var isSyncingHome = false
    private(set) var isCameraStreaming = false
    private(set) var isHoldToTalkActive = false
    private(set) var isWallHubMode: Bool
    private(set) var errorMessage: String?

    var hasHomePeer: Bool { isDemoMode || syncPeer != nil }

    private let admission = VoiceTurnAdmission()
    let isDemoMode: Bool
    let visionCapture = QuackVisionCapture()
    private let keyStore: QuackVoiceKeyStore
    private let audioIO: AVAudioVoiceIO
    private let haptics = QuackVoiceHaptics()
    private let activityManager = QuackVoiceActivityManager()
    private var backend: (any QuackVoiceBackendProtocol)?
    private var connectedPeers: [HomePeerConnection] = []
    private var syncPeer: HomePeerConnection?
    private var demoTask: Task<Void, Never>?
    private var resetOutputCaptionOnNextDelta = false
    private var visionUtteranceTrigger = VisionUtteranceFrameTrigger()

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
        memberDeviceName: String? = nil,
        keyStore: QuackVoiceKeyStore = QuackVoiceKeyStore(),
        backend: (any QuackVoiceBackendProtocol)? = nil
    ) {
        self.isDemoMode = isDemoMode
        self.keyStore = keyStore
        self.audioIO = AVAudioVoiceIO()
        self.isWallHubMode = UIDevice.current.userInterfaceIdiom == .pad
            && UserDefaults.standard.bool(forKey: Self.wallHubDefaultsKey)

        if isDemoMode {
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
            let deviceName = memberDeviceName ?? UnitStore().memberDeviceName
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

    // MARK: - Paired home and Wall Hub mode

    func updateFlockContext(from coordinator: FlockCoordinator) {
        guard !isDemoMode else { return }
        let tokenStore = KeychainTokenStore.shared
        var localPeers: [HomePeerConnection] = []
        var preferred: HomePeerConnection?
        let candidateUnits = coordinator.unitStore.activeHomeUnits.isEmpty
            ? coordinator.unitStore.savedUnits
            : coordinator.unitStore.activeHomeUnits
        for unit in candidateUnits {
            guard let token = tokenStore.loadToken(for: unit.id) else { continue }
            // Only paired or authenticated origins may receive this unit's bearer.
            let routes = coordinator.unitStore.orderedCandidateRoutes(for: unit)
            func connection(_ route: UnitRoute?) -> HomePeerConnection? {
                guard let route, let url = route.url else { return nil }
                return HomePeerConnection(
                    unitId: unit.id, friendlyName: unit.friendlyName, baseURL: url.absoluteString,
                    bearerToken: token, isLAN: route.kind == .lan
                )
            }
            if let lan = connection(routes.first { $0.kind == .lan }) { localPeers.append(lan) }
            if let winner = connection(routes.first), preferred == nil || (preferred?.isLAN == false && winner.isLAN) {
                preferred = winner
            }
        }
        connectedPeers = localPeers
        if syncPeer != preferred {
            syncPeer = preferred
            backend?.setHomePeer(preferred)
        }
    }

    func syncFromHomeIfPaired() async {
        guard !isDemoMode, !isSyncingHome, let backend, let homePeer = syncPeer else { return }
        isSyncingHome = true
        defer { isSyncingHome = false }
        do {
            let snap = try await backend.syncFromHome()
            guard syncPeer == homePeer else { return }
            lastSyncSnapshot = snap
            lastSyncedAt = Date()
        } catch {
            // Fail open: local iPhone harness continues standalone cleanly.
        }
    }

    func toggleWallHubMode() {
        isWallHubMode.toggle()
        UserDefaults.standard.set(isWallHubMode, forKey: Self.wallHubDefaultsKey)
        applyWallHubRole()
        haptics.playToolDone(succeeded: true)
    }

    private func applyWallHubRole() {
        UIApplication.shared.isIdleTimerDisabled = isWallHubMode
    }

    // MARK: - Voice Turns, Walkie-Talkie PTT, Camera Vision & Undo

    func startTurn(trigger: String = "tap", initialText: String? = nil) async {
        guard !admission.isBusy else {
            if let initialText, phase.isActive { await sendText(initialText) }
            return
        }
        errorMessage = nil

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

        let wantMic = initialText == nil
        do {
            let started = try await admission.start(
                authorize: {
                    if wantMic, !(await AVAudioVoiceIO.requestMicrophonePermission()) {
                        throw RustVoiceBackendError.engineError("Allow microphone access to talk to Quack.")
                    }
                },
                claim: { id in
                    try await backend.startVoiceTurn(VoiceTurnStartRequest(
                        apiKey: apiKey, claimID: id, peers: connectedPeers, voice: lastSyncSnapshot?.voiceName,
                        trigger: trigger, initialText: initialText
                    ))
                },
                open: { turnID in
                    try audioIO.start(enableMic: wantMic)
                    try backend.activateVoiceTurn(turnID)
                    inputCaption = initialText ?? ""
                    outputCaption = ""
                    resetOutputCaptionOnNextDelta = false
                    visionUtteranceTrigger.resetForNewSession()
                    outputLevel = 0
                    // An Undo from an idle screen opens a new turn. Retain its original card.
                    toolBadges.removeAll { !$0.isUndoRequested }
                    phase = .connecting
                    haptics.playWake()
                    syncLiveActivity()
                },
                release: { backend.stopVoiceTurn($0) }
            )
            if !started, !admission.isBusy {
                phase = .idle
                isHoldToTalkActive = false
            }
        } catch {
            audioIO.stop()
            stopCameraVision()
            isHoldToTalkActive = false
            errorMessage = error.localizedDescription
            phase = .error
            syncLiveActivity()
        }
    }

    func beginWalkieTalkieHold() {
        guard !isHoldToTalkActive else { return }
        isHoldToTalkActive = true
        if !phase.isActive {
            Task {
                guard isHoldToTalkActive else { return }
                await startTurn(trigger: "ptt")
            }
        }
    }

    func commitWalkieTalkieRelease() {
        guard isHoldToTalkActive else { return }
        isHoldToTalkActive = false
        guard phase.isActive else {
            stop()
            return
        }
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
        guard badge.canRequestUndo(in: toolBadges, at: .now),
              let undoPrompt = badge.undoPrompt, let index = toolBadges.firstIndex(of: badge) else { return }
        if isDemoMode {
            toolBadges[index].isUndone = true
            toolBadges[index].timerEndDate = nil
            outputCaption = badge.timerEndDate == nil ? "Undone" : "\(badge.displayLabel) timer canceled."
            haptics.playCancel()
            syncLiveActivity()
            return
        }
        var requested = badge
        requested.isUndoRequested = true
        toolBadges[index] = requested
        errorMessage = nil
        let failure = badge.tool == "timer.set" ? "Couldn’t send the cancellation. Try again." : "Couldn’t send Undo. Try again."
        await sendText(undoPrompt, failureMessage: failure)
        if errorMessage != nil || !phase.isActive, let current = toolBadges.firstIndex(of: requested) {
            toolBadges[current].isUndoRequested = false
        }
    }

    private func clearUndoRequests() {
        for index in toolBadges.indices where toolBadges[index].isUndoRequested {
            toolBadges[index].isUndoRequested = false
        }
    }

    func ensureLiveActivityOnForeground() {
        let now = Date()
        let hasLiveTimer = toolBadges.contains { !$0.isUndone && ($0.timerEndDate.map { $0 > now } ?? false) }
        guard phase.isActive || hasLiveTimer else {
            activityManager.end()
            return
        }
        activityManager.ensureActiveOnForeground()
    }

    func sendText(_ text: String, failureMessage: String? = nil) async {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        if isCameraStreaming {
            visionCapture.requestFreshFrame()
        }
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
            guard let backend else { throw RustVoiceBackendError.ffiUnavailable }
            try await backend.sendTextTurn(trimmed)
        } catch {
            errorMessage = failureMessage ?? error.localizedDescription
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

    func dismissNotice() {
        if phase == .error { stop() }
        errorMessage = nil
    }

    func stop() {
        clearUndoRequests()
        demoTask?.cancel()
        demoTask = nil
        isHoldToTalkActive = false
        stopCameraVision()
        audioIO.stop()
        if let id = admission.cancel() { backend?.stopVoiceTurn(id) }
        phase = .idle
        micLevel = 0
        outputLevel = 0
        activityManager.end()
    }

    // MARK: - Wiring & Demo

    private func wireBackendAndAudio(_ backend: any QuackVoiceBackendProtocol) {
        let audio = self.audioIO
        backend.setAudioOutputHandler { [weak audio] samples in
            audio?.enqueuePCM24k(samples)
        }
        backend.setEventHandler { [weak self] turnID, event in
            Task { @MainActor [weak self] in
                guard let self, self.admission.owns(turnID) else { return }
                self.handleEngineEvent(event)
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
            onInterrupted: { [weak self] in
                Task { @MainActor [weak self] in
                    self?.stop()
                }
            },
            onStalled: { [weak self] _ in
                Task { @MainActor [weak self] in
                    self?.handleAudioStall()
                }
            }
        )
    }

    private func handleAudioStall() {
        guard phase.isActive else { return }
        if let id = admission.cancel() { backend?.stopVoiceTurn(id) }
        isHoldToTalkActive = false
        stopCameraVision()
        micLevel = 0
        outputLevel = 0
        clearUndoRequests()
        errorMessage = "The microphone stopped responding."
        phase = .error
        haptics.playToolDone(succeeded: false)
        syncLiveActivity(urgent: true)
    }

    private func handleEngineEvent(_ event: QuackVoiceEngineEvent) {
        switch event {
        case .state(let newPhase):
            phase = newPhase
            if newPhase != .speaking {
                outputLevel = 0
            }
            if !newPhase.isActive { clearUndoRequests() }
            if newPhase == .idle {
                admission.cancel()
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
            if visionUtteranceTrigger.consumeInputCaptionFragment(), isCameraStreaming {
                visionCapture.requestFreshFrame()
            }
            syncLiveActivity()
        case .outputCaption(let delta):
            if resetOutputCaptionOnNextDelta {
                outputCaption = ""
                resetOutputCaptionOnNextDelta = false
            }
            visionUtteranceTrigger.markAssistantReplyOrTurnBoundary()
            outputCaption += delta
            syncLiveActivity()
        case .toolCall(let callId, let tool):
            toolBadges.append(VoiceToolBadge(id: callId, tool: tool))
            syncLiveActivity()
        case .toolResult(let callId, let tool, let ok, let timerSecs, let timerLabel, let timerID):
            if let idx = toolBadges.firstIndex(where: { $0.id == callId }) {
                toolBadges[idx].isCompleted = true
                toolBadges[idx].succeeded = ok
                toolBadges[idx].timerLabel = timerLabel
                if tool == "timer.set" { toolBadges[idx].timerID = timerID }
                if let timerSecs, timerSecs > 0 {
                    toolBadges[idx].timerEndDate = Date().addingTimeInterval(timerSecs)
                }
                if ok {
                    toolBadges[idx].undoPrompt = VoiceToolBadge.defaultUndoPrompt(for: tool, timerLabel: timerLabel)
                }
            }
            if tool == "timer.cancel", ok, let timerID,
               let original = toolBadges.lastIndex(where: { $0.tool == "timer.set" && $0.timerID == timerID }),
               toolBadges[original].confirmTimerCancellation(id: timerID) {
                // The original card now shows the outcome. Avoid a second generic cancellation row.
                toolBadges.removeAll { $0.id == callId && $0.tool == "timer.cancel" }
            }
            haptics.playToolDone(succeeded: ok)
            syncLiveActivity(urgent: true)
        case .bargeIn:
            clearUndoRequests()
            audioIO.flushPlayback()
            outputCaption = ""
            outputLevel = 0
            visionUtteranceTrigger.markAssistantReplyOrTurnBoundary()
            haptics.playBargeIn()
            syncLiveActivity(urgent: true)
        case .turnComplete(let closure):
            clearUndoRequests()
            outputLevel = 0
            resetOutputCaptionOnNextDelta = true
            visionUtteranceTrigger.markAssistantReplyOrTurnBoundary()
            if closure == "close_mic" {
                audioIO.stop()
                stopCameraVision()
            }
            syncLiveActivity(urgent: true)
        case .error(let message):
            clearUndoRequests()
            if let id = admission.cancel() { backend?.stopVoiceTurn(id) }
            isHoldToTalkActive = false
            errorMessage = message
            phase = .error
            audioIO.stop()
            stopCameraVision()
            haptics.playToolDone(succeeded: false)
            syncLiveActivity(urgent: true)
        }
    }

    private func syncLiveActivity(urgent: Bool = false) {
        let now = Date()
        let activeTimer = toolBadges.last { !$0.isUndone && ($0.timerEndDate.map { $0 > now } ?? false) }
        activityManager.sync(
            phase: phase,
            caption: outputCaption.isEmpty ? inputCaption : outputCaption,
            activeTimer: activeTimer,
            urgent: urgent
        )
    }

    private func startDemoTurn(initialText: String?) {
        demoTask?.cancel()
        inputCaption = initialText ?? "Set a 5-minute pasta timer"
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
            toolBadges = [VoiceToolBadge(id: "demo-timer", tool: "timer.set")]
            try? await Task.sleep(for: .milliseconds(450))
            guard !Task.isCancelled else { return }
            toolBadges[0].isCompleted = true
            toolBadges[0].succeeded = true
            toolBadges[0].timerLabel = "Pasta"
            toolBadges[0].timerEndDate = Date().addingTimeInterval(300)
            toolBadges[0].undoPrompt = VoiceToolBadge.defaultUndoPrompt(for: "timer.set", timerLabel: "Pasta")
            haptics.playToolDone(succeeded: true)
            phase = .speaking
            outputLevel = 0.72
            outputCaption = "Your five-minute pasta timer is set."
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
