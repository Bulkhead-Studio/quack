// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Foundation
import Observation
import QuackKit
import UIKit

/// Single-owner iOS voice controller uniting the local Rust `quack-mobile-ffi` harness,
/// hardware-AEC `.voiceChat` audio I/O, Keychain Gemini API key, `SameHome` peer sync,
/// and Siri-style nearby-display wake/sound priority.
@MainActor
@Observable
final class QuackVoiceController {
    private(set) var phase: QuackVoicePhase = .idle
    private(set) var inputCaption: String = ""
    private(set) var outputCaption: String = ""
    private(set) var toolBadges: [VoiceToolBadge] = []
    private(set) var micLevel: Double = 0
    private(set) var yieldedByDisplayName: String?
    private(set) var lastSyncSnapshot: MobileSyncSnapshot?
    private(set) var lastSyncedAt: Date?
    private(set) var isSyncingHome = false
    private(set) var errorMessage: String?

    var proximity: MobileProximityState = MobileProximityState() {
        didSet {
            Task { await backend?.setProximity(proximity) }
        }
    }

    let isDemoMode: Bool
    private let keyStore: QuackVoiceKeyStore
    private let audioIO: AVAudioVoiceIO
    private var backend: (any QuackVoiceBackendProtocol)?
    private var connectedPeers: [HomePeerConnection] = []
    private var demoTask: Task<Void, Never>?

    var hasAPIKey: Bool {
        isDemoMode || keyStore.hasGeminiAPIKey
    }

    var isRustEngineLinked: Bool {
        backend != nil || isDemoMode
    }

    init(
        isDemoMode: Bool = false,
        keyStore: QuackVoiceKeyStore = QuackVoiceKeyStore(),
        backend: (any QuackVoiceBackendProtocol)? = nil
    ) {
        self.isDemoMode = isDemoMode
        self.keyStore = keyStore
        self.audioIO = AVAudioVoiceIO()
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
    }

    // MARK: - Keychain API Key

    func saveGeminiAPIKey(_ key: String) throws {
        try keyStore.saveGeminiAPIKey(key)
        errorMessage = nil
    }

    func clearGeminiAPIKey() {
        keyStore.clearGeminiAPIKey()
    }

    // MARK: - Flock & Proximity Binding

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
                let ageMs = UInt64(max(0, Date().timeIntervalSince(route?.lastSuccessAt ?? Date()) * 1000))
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

    // MARK: - Voice Turns, Wake Arbitration & Barge-In

    func startTurn(trigger: String = "tap", initialText: String? = nil) async {
        errorMessage = nil
        yieldedByDisplayName = nil

        if isDemoMode {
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
        // within 180 ms (Siri-style priority) before opening Gemini Live.
        if trigger == "wake" {
            let lanPeers = connectedPeers.filter(\.isLAN)
            if !lanPeers.isEmpty {
                let outcome = await backend.arbitrateWake(peers: lanPeers, acousticRMSdBFS: nil)
                if case .yieldToDisplay(_, let displayName, _) = outcome {
                    yieldedByDisplayName = displayName
                    phase = .yielded
                    return
                }
            }
        }

        if initialText == nil {
            let granted = await AVAudioVoiceIO.requestMicrophonePermission()
            guard granted else {
                errorMessage = "Microphone access is required for live voice conversations."
                phase = .error
                return
            }
            do {
                try audioIO.start()
            } catch {
                errorMessage = "Audio session failed: \(error.localizedDescription)"
                phase = .error
                return
            }
        }

        inputCaption = initialText ?? ""
        outputCaption = ""
        toolBadges = []
        phase = .connecting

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
            errorMessage = error.localizedDescription
            phase = .error
        }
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
        if isDemoMode {
            phase = .listening
            return
        }
        backend?.interrupt()
    }

    func stop() {
        demoTask?.cancel()
        demoTask = nil
        audioIO.stop()
        backend?.stopVoiceTurn()
        phase = .idle
        micLevel = 0
    }

    func togglePreferNearbyDisplayForSound() {
        proximity.preferNearbyDisplayForSound.toggle()
        proximity.explicitLocalOverride = false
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
            if newPhase == .idle {
                audioIO.stop()
                micLevel = 0
            }
        case .inputCaption(let text):
            inputCaption = text
        case .outputCaption(let delta):
            outputCaption += delta
        case .toolCall(let callId, let tool, let delegated):
            toolBadges.append(VoiceToolBadge(id: callId, tool: tool, delegatedDisplayName: delegated))
        case .toolResult(let callId, _, let ok):
            if let idx = toolBadges.firstIndex(where: { $0.id == callId }) {
                toolBadges[idx].isCompleted = true
                toolBadges[idx].succeeded = ok
            }
        case .bargeIn:
            audioIO.flushPlayback()
            outputCaption = ""
        case .turnComplete(let closure):
            if closure == "close_mic" {
                audioIO.stop()
            }
        case .yielded(_, let name, _):
            yieldedByDisplayName = name
            phase = .yielded
            audioIO.stop()
        case .error(let message):
            errorMessage = message
            phase = .error
            audioIO.stop()
        }
    }

    private func startDemoTurn(initialText: String?) {
        demoTask?.cancel()
        inputCaption = initialText ?? "Play gentle rain sounds"
        outputCaption = ""
        toolBadges = []
        phase = .listening
        demoTask = Task { @MainActor in
            try? await Task.sleep(for: .milliseconds(350))
            guard !Task.isCancelled else { return }
            phase = .thinking
            let delegated = proximity.delegatedDisplayName(for: "sounds.play")
            toolBadges = [VoiceToolBadge(id: "demo-1", tool: "sounds.play", delegatedDisplayName: delegated)]
            try? await Task.sleep(for: .milliseconds(450))
            guard !Task.isCancelled else { return }
            toolBadges[0].isCompleted = true
            toolBadges[0].succeeded = true
            phase = .speaking
            if let delegated {
                outputCaption = "Playing rain sounds on \(delegated)."
            } else {
                outputCaption = "Playing gentle rain sounds on iPhone."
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
