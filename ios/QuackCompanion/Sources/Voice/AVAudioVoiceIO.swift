// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

@preconcurrency import AVFAudio
import Foundation
import os
import QuackKit

/// Full-duplex iOS hardware-AEC voice audio engine (16 kHz mono PCM16 uplink,
/// 24 kHz mono PCM16 Gemini Live downlink with barge-in flush).
///
/// Uses `installTap(..., format: nil)` + pure-Swift `PCM16Resampler` directly on channel 0
/// so iPhone Pro multi-channel VPIO (48 kHz / 24 kHz / 16 kHz, 1–9 channels) never silently
/// drops mic audio inside `AVAudioConverter`. Includes a `VoiceAudioHealthMonitor` watchdog
/// for iOS digital-silence / capture-stall recovery and automatic route-change rebuilds.
final class AVAudioVoiceIO: @unchecked Sendable {
    private static let logger = Logger(subsystem: "org.projectquack.companion", category: "voice-audio")

    private let lock = NSLock()
    /// Serializes `AVAudioSession` category/activation transitions across `start`, `stop`, and
    /// `rebuildEngineOnQueue` so a losing rebuild can never clobber or deactivate a newer session.
    /// Lock order invariant: always acquire `audioSessionLock` BEFORE `lock`, never the reverse.
    private let audioSessionLock = NSLock()
    private let lifecycleQueue = DispatchQueue(label: "org.projectquack.voice.audio-lifecycle", qos: .userInitiated)

    private var engine: AVAudioEngine?
    private var playerNode: AVAudioPlayerNode?
    private var playbackFormat: AVAudioFormat?
    private var isRunning = false
    private var hasMicTap = false
    private var isRebuilding = false
    private var sessionGeneration: UInt64 = 0
    private var deliveredFrames: UInt64 = 0
    private var hasRawSignal = false
    private var activeInputSampleRate: Double = 0
    private var activeInputChannelCount: AVAudioChannelCount = 0

    private var onMicFrame: (@Sendable ([Int16], Float) -> Void)?
    private var onOutputLevel: (@Sendable (Float) -> Void)?
    private var onInterrupted: (@Sendable () -> Void)?
    private var onStalled: (@Sendable (VoiceAudioRestartReason) -> Void)?

    // Accessed strictly on `lifecycleQueue`.
    private var watchdogTimer: DispatchSourceTimer?
    private var healthMonitor: VoiceAudioHealthMonitor?
    private var lastLoggedHealth: VoiceAudioHealthAction?

    private var interruptionObserver: NSObjectProtocol?
    private var routeChangeObserver: NSObjectProtocol?
    private var engineConfigObserver: NSObjectProtocol?
    private var mediaResetObserver: NSObjectProtocol?

    init() {
        installNotifications()
    }

    deinit {
        stop()
        let nc = NotificationCenter.default
        if let interruptionObserver { nc.removeObserver(interruptionObserver) }
        if let routeChangeObserver { nc.removeObserver(routeChangeObserver) }
        if let engineConfigObserver { nc.removeObserver(engineConfigObserver) }
        if let mediaResetObserver { nc.removeObserver(mediaResetObserver) }
    }

    func setCallbacks(
        onMicFrame: @escaping @Sendable ([Int16], Float) -> Void,
        onOutputLevel: (@Sendable (Float) -> Void)? = nil,
        onInterrupted: @escaping @Sendable () -> Void,
        onStalled: (@Sendable (VoiceAudioRestartReason) -> Void)? = nil
    ) {
        lock.lock()
        self.onMicFrame = onMicFrame
        self.onOutputLevel = onOutputLevel
        self.onInterrupted = onInterrupted
        self.onStalled = onStalled
        lock.unlock()
    }

    static func requestMicrophonePermission() async -> Bool {
        await withCheckedContinuation { continuation in
            AVAudioApplication.requestRecordPermission { granted in
                continuation.resume(returning: granted)
            }
        }
    }

    func start(enableMic: Bool = true) throws {
        audioSessionLock.lock()
        defer { audioSessionLock.unlock() }

        let (alreadyRunning, sessionGen, micHandler): (Bool, UInt64, (@Sendable ([Int16], Float) -> Void)?) = {
            lock.lock()
            defer { lock.unlock() }
            if isRunning { return (true, sessionGeneration, nil) }
            sessionGeneration &+= 1
            deliveredFrames = 0
            hasRawSignal = false
            return (false, sessionGeneration, onMicFrame)
        }()
        if alreadyRunning { return }

        var started = false
        defer {
            if !started {
                try? AVAudioSession.sharedInstance().setActive(false, options: [.notifyOthersOnDeactivation])
            }
        }

        let built = try buildAndStartEngine(
            enableMic: enableMic,
            sessionGeneration: sessionGen,
            micHandler: micHandler
        )

        lock.lock()
        self.engine = built.engine
        self.playerNode = built.playerNode
        self.playbackFormat = built.playbackFormat
        self.activeInputSampleRate = built.inputSampleRate
        self.activeInputChannelCount = built.inputChannelCount
        self.isRunning = true
        self.hasMicTap = enableMic
        self.isRebuilding = false
        started = true
        lock.unlock()

        if enableMic {
            startWatchdog(forSession: sessionGen)
        }
    }

    func enqueuePCM24k(_ samples: [Int16]) {
        guard !samples.isEmpty else { return }
        lock.lock()
        let node = playerNode
        let format = playbackFormat
        let running = isRunning
        let outLevelCb = onOutputLevel
        lock.unlock()

        guard running, let node, let format else { return }
        guard let buffer = AVAudioPCMBuffer(
            pcmFormat: format,
            frameCapacity: AVAudioFrameCount(samples.count)
        ), let dst = buffer.floatChannelData?[0] else {
            return
        }
        buffer.frameLength = AVAudioFrameCount(samples.count)
        var sumSq: Double = 0
        for i in 0..<samples.count {
            let f = Float(samples[i]) / 32768.0
            dst[i] = f
            sumSq += Double(f * f)
        }
        if let outLevelCb {
            let rms = sqrt(sumSq / Double(max(samples.count, 1)))
            let dbfs = Float(rms > 1e-6 ? 20.0 * log10(rms) : -96.0)
            outLevelCb(dbfs)
        }
        if !node.isPlaying {
            node.play()
        }
        node.scheduleBuffer(buffer, completionHandler: nil)
    }

    /// Instant 0 ms local speaker flush on barge-in.
    func flushPlayback() {
        lock.lock()
        let node = playerNode
        let running = isRunning
        lock.unlock()
        guard running, let node else { return }
        node.stop()
        node.reset()
        node.play()
    }

    func stop() {
        audioSessionLock.lock()
        defer { audioSessionLock.unlock() }

        lock.lock()
        guard isRunning else {
            lock.unlock()
            return
        }
        let eng = engine
        let node = playerNode
        let hadTap = hasMicTap
        engine = nil
        playerNode = nil
        playbackFormat = nil
        isRunning = false
        hasMicTap = false
        isRebuilding = false
        activeInputSampleRate = 0
        activeInputChannelCount = 0
        sessionGeneration &+= 1
        lock.unlock()

        lifecycleQueue.async { [weak self] in
            self?.stopWatchdogOnQueue()
        }

        teardown(engine: eng, playerNode: node, hadTap: hadTap)
        try? AVAudioSession.sharedInstance().setActive(false, options: [.notifyOthersOnDeactivation])
    }

    // MARK: - Engine Construction & Recovery

    private struct BuiltEngine {
        let engine: AVAudioEngine
        let playerNode: AVAudioPlayerNode
        let playbackFormat: AVAudioFormat
        let inputSampleRate: Double
        let inputChannelCount: AVAudioChannelCount
    }

    private func buildAndStartEngine(
        enableMic: Bool,
        sessionGeneration expectedGen: UInt64,
        micHandler: (@Sendable ([Int16], Float) -> Void)?
    ) throws -> BuiltEngine {
        let session = AVAudioSession.sharedInstance()
        if enableMic {
            try session.setCategory(
                .playAndRecord,
                mode: .voiceChat,
                options: [.defaultToSpeaker, .allowBluetoothHFP]
            )
        } else {
            try session.setCategory(
                .playback,
                mode: .spokenAudio,
                options: [.allowBluetoothA2DP]
            )
        }
        try session.setPreferredIOBufferDuration(0.020)
        try session.setActive(true, options: [])
        if enableMic {
            applySpeakerOverrideIfNeeded(session)
        }

        let engine = AVAudioEngine()
        let playerNode = AVAudioPlayerNode()
        engine.attach(playerNode)

        guard let outFormat = AVAudioFormat(
            commonFormat: .pcmFormatFloat32,
            sampleRate: 24_000,
            channels: 1,
            interleaved: false
        ) else {
            throw NSError(
                domain: "org.projectquack.voice",
                code: 1,
                userInfo: [NSLocalizedDescriptionKey: "Failed to construct 24 kHz playback format."]
            )
        }

        // Connect playback graph BEFORE enabling VPIO so output & mixer negotiate cleanly.
        engine.connect(playerNode, to: engine.mainMixerNode, format: outFormat)
        engine.mainMixerNode.outputVolume = 1.0

        var inputSampleRate: Double = 0
        var inputChannelCount: AVAudioChannelCount = 0

        if enableMic {
            let inputNode = engine.inputNode
            try? inputNode.setVoiceProcessingEnabled(true)
            let hwInputFormat = inputNode.outputFormat(forBus: 0)
            inputSampleRate = hwInputFormat.sampleRate
            inputChannelCount = hwInputFormat.channelCount
            Self.logger.info(
                "voice_audio_start sr=\(hwInputFormat.sampleRate, privacy: .public) ch=\(hwInputFormat.channelCount, privacy: .public) fmt=\(hwInputFormat.commonFormat.rawValue, privacy: .public)"
            )

            let resampler = PCM16Resampler(targetSampleRate: 16_000)

            // Pass `format: nil` so AVAudioEngine delivers buffers in the node's live native format
            // (immune to VPIO multi-channel/sample-rate reconfigurations).
            let tapFrames: AVAudioFrameCount = hwInputFormat.sampleRate > 0
                ? AVAudioFrameCount(max(320, Int(hwInputFormat.sampleRate * 0.020)))
                : 1024
            inputNode.installTap(onBus: 0, bufferSize: tapFrames, format: nil) { [weak self] buffer, _ in
                guard let self else { return }
                let frameCount = Int(buffer.frameLength)
                guard frameCount > 0 else { return }
                let sr = buffer.format.sampleRate
                guard sr > 0 else { return }

                let result: (samples: [Int16], rmsDbfs: Float)
                if let ch0 = buffer.floatChannelData?[0] {
                    let stride = buffer.stride
                    if stride == 1 {
                        result = resampler.processFloatMono(
                            UnsafeBufferPointer(start: ch0, count: frameCount),
                            inputSampleRate: sr
                        )
                    } else {
                        var mono = [Float](repeating: 0, count: frameCount)
                        for i in 0..<frameCount {
                            mono[i] = ch0[i * stride]
                        }
                        result = mono.withUnsafeBufferPointer {
                            resampler.processFloatMono($0, inputSampleRate: sr)
                        }
                    }
                } else if let ch0 = buffer.int16ChannelData?[0] {
                    let stride = buffer.stride
                    if stride == 1 {
                        result = resampler.processInt16Mono(
                            UnsafeBufferPointer(start: ch0, count: frameCount),
                            inputSampleRate: sr
                        )
                    } else {
                        var mono = [Int16](repeating: 0, count: frameCount)
                        for i in 0..<frameCount {
                            mono[i] = ch0[i * stride]
                        }
                        result = mono.withUnsafeBufferPointer {
                            resampler.processInt16Mono($0, inputSampleRate: sr)
                        }
                    }
                } else {
                    return
                }

                guard !result.samples.isEmpty else { return }

                let rawSignal = VoiceAudioHealthMonitor.hasRawSignal(result.samples)
                self.lock.lock()
                let valid = self.isRunning && self.sessionGeneration == expectedGen
                if valid {
                    self.deliveredFrames &+= UInt64(result.samples.count)
                    if rawSignal {
                        self.hasRawSignal = true
                    }
                }
                self.lock.unlock()

                guard valid else { return }
                micHandler?(result.samples, result.rmsDbfs)
            }
        }

        engine.prepare()
        try engine.start()
        playerNode.play()

        return BuiltEngine(
            engine: engine,
            playerNode: playerNode,
            playbackFormat: outFormat,
            inputSampleRate: inputSampleRate,
            inputChannelCount: inputChannelCount
        )
    }

    private func teardown(engine: AVAudioEngine?, playerNode: AVAudioPlayerNode?, hadTap: Bool) {
        playerNode?.stop()
        if hadTap {
            engine?.inputNode.removeTap(onBus: 0)
        }
        engine?.stop()
    }

    private func applySpeakerOverrideIfNeeded(_ session: AVAudioSession) {
        // Ensure loudspeaker playback when no headphones/Bluetooth headset are connected
        // (VPIO `.voiceChat` can otherwise route quietly to the earpiece).
        let hasExternalOutput = session.currentRoute.outputs.contains { out in
            out.portType != .builtInReceiver && out.portType != .builtInSpeaker
        }
        if !hasExternalOutput {
            try? session.overrideOutputAudioPort(.speaker)
        }
    }

    private func scheduleEngineRebuild(forSession expectedGen: UInt64, reason: String, isRouteChange: Bool) {
        lifecycleQueue.async { [weak self] in
            self?.rebuildEngineOnQueue(forSession: expectedGen, reason: reason, isRouteChange: isRouteChange)
        }
    }

    private func rebuildEngineOnQueue(forSession expectedGen: UInt64, reason: String, isRouteChange: Bool) {
        audioSessionLock.lock()
        defer { audioSessionLock.unlock() }

        let snapshot: (engine: AVAudioEngine?, playerNode: AVAudioPlayerNode?, hadTap: Bool, micHandler: (@Sendable ([Int16], Float) -> Void)?, frames: UInt64)? = {
            lock.lock()
            defer { lock.unlock() }
            guard isRunning, sessionGeneration == expectedGen, !isRebuilding else { return nil }
            isRebuilding = true
            let old = (engine, playerNode, hasMicTap, onMicFrame, deliveredFrames)
            engine = nil
            playerNode = nil
            hasRawSignal = false
            return old
        }()

        guard let snapshot else { return }

        Self.logger.info("voice_audio_rebuild_start reason=\(reason, privacy: .public) mic=\(snapshot.hadTap, privacy: .public)")
        teardown(engine: snapshot.engine, playerNode: snapshot.playerNode, hadTap: snapshot.hadTap)

        do {
            let rebuilt = try buildAndStartEngine(
                enableMic: snapshot.hadTap,
                sessionGeneration: expectedGen,
                micHandler: snapshot.micHandler
            )

            let outcome: (committed: Bool, stillAnySessionRunning: Bool) = {
                lock.lock()
                defer { lock.unlock() }
                isRebuilding = false
                guard isRunning, sessionGeneration == expectedGen else {
                    return (false, isRunning)
                }
                engine = rebuilt.engine
                playerNode = rebuilt.playerNode
                playbackFormat = rebuilt.playbackFormat
                activeInputSampleRate = rebuilt.inputSampleRate
                activeInputChannelCount = rebuilt.inputChannelCount
                return (true, true)
            }()

            if outcome.committed {
                if isRouteChange {
                    healthMonitor?.noteRouteRestart(
                        now: ProcessInfo.processInfo.systemUptime,
                        deliveredFrames: snapshot.frames
                    )
                }
                Self.logger.info("voice_audio_rebuild_ok reason=\(reason, privacy: .public)")
            } else {
                // `stop()` raced while rebuilding; tear down the newly built graph cleanly
                // and only deactivate AVAudioSession if no newer session is active.
                teardown(engine: rebuilt.engine, playerNode: rebuilt.playerNode, hadTap: snapshot.hadTap)
                if !outcome.stillAnySessionRunning {
                    try? AVAudioSession.sharedInstance().setActive(false, options: [.notifyOthersOnDeactivation])
                }
            }
        } catch {
            lock.lock()
            isRebuilding = false
            lock.unlock()
            Self.logger.error("voice_audio_rebuild_failed reason=\(reason, privacy: .public) code=\((error as NSError).code, privacy: .public)")
        }
    }

    // MARK: - Watchdog (Active Only While Mic Capture Is Running)

    private func startWatchdog(forSession expectedGen: UInt64) {
        lifecycleQueue.async { [weak self] in
            guard let self else { return }
            self.stopWatchdogOnQueue()
            self.healthMonitor = VoiceAudioHealthMonitor(now: ProcessInfo.processInfo.systemUptime)
            self.lastLoggedHealth = nil

            let timer = DispatchSource.makeTimerSource(queue: self.lifecycleQueue)
            timer.schedule(deadline: .now() + .milliseconds(500), repeating: .milliseconds(500), leeway: .milliseconds(100))
            timer.setEventHandler { [weak self] in
                self?.pollHealthOnQueue(expectedSession: expectedGen)
            }
            self.watchdogTimer = timer
            timer.resume()
        }
    }

    private func stopWatchdogOnQueue() {
        watchdogTimer?.cancel()
        watchdogTimer = nil
        healthMonitor = nil
        lastLoggedHealth = nil
    }

    private func pollHealthOnQueue(expectedSession expectedGen: UInt64) {
        let state: (running: Bool, rebuilding: Bool, frames: UInt64, rawSignal: Bool, onStalled: (@Sendable (VoiceAudioRestartReason) -> Void)?) = {
            lock.lock()
            defer { lock.unlock() }
            let valid = isRunning && hasMicTap && sessionGeneration == expectedGen
            return (valid, isRebuilding, deliveredFrames, hasRawSignal, onStalled)
        }()

        guard state.running else {
            stopWatchdogOnQueue()
            return
        }
        guard !state.rebuilding, var monitor = healthMonitor else { return }

        let action = monitor.evaluate(
            VoiceAudioSampleStats(deliveredFrames: state.frames, hasNonZeroSignal: state.rawSignal),
            now: ProcessInfo.processInfo.systemUptime
        )
        healthMonitor = monitor

        switch action {
        case .pending:
            break
        case .flowing:
            if lastLoggedHealth != .flowing {
                if lastLoggedHealth != nil {
                    Self.logger.info("voice_audio_health action=flowing frames=\(state.frames, privacy: .public)")
                }
                lastLoggedHealth = .flowing
            }
        case .quiet:
            if lastLoggedHealth != .quiet {
                Self.logger.info("voice_audio_health action=quiet frames=\(state.frames, privacy: .public)")
                lastLoggedHealth = .quiet
            }
        case .restart(let reason):
            lastLoggedHealth = action
            Self.logger.warning("voice_audio_health action=restart reason=\(reason.rawValue, privacy: .public) frames=\(state.frames, privacy: .public)")
            rebuildEngineOnQueue(forSession: expectedGen, reason: reason.rawValue, isRouteChange: false)
        case .stalled(let reason):
            lastLoggedHealth = action
            Self.logger.error("voice_audio_health action=stalled reason=\(reason.rawValue, privacy: .public) frames=\(state.frames, privacy: .public)")
            stopWatchdogOnQueue()
            stop()
            state.onStalled?(reason)
        }
    }

    // MARK: - AVAudioSession & Engine Notifications

    private func installNotifications() {
        let nc = NotificationCenter.default

        interruptionObserver = nc.addObserver(
            forName: AVAudioSession.interruptionNotification,
            object: nil,
            queue: nil
        ) { [weak self] note in
            guard let self,
                  let rawType = note.userInfo?[AVAudioSessionInterruptionTypeKey] as? UInt,
                  let type = AVAudioSession.InterruptionType(rawValue: rawType),
                  type == .began else {
                return
            }
            self.stop()
            self.lock.lock()
            let cb = self.onInterrupted
            self.lock.unlock()
            cb?()
        }

        routeChangeObserver = nc.addObserver(
            forName: AVAudioSession.routeChangeNotification,
            object: nil,
            queue: nil
        ) { [weak self] note in
            guard let self,
                  let rawReason = note.userInfo?[AVAudioSessionRouteChangeReasonKey] as? UInt,
                  let reason = AVAudioSession.RouteChangeReason(rawValue: rawReason) else {
                return
            }
            self.handleRouteChange(reason)
        }

        engineConfigObserver = nc.addObserver(
            forName: .AVAudioEngineConfigurationChange,
            object: nil,
            queue: nil
        ) { [weak self] note in
            guard let self else { return }
            let matchGen: UInt64? = {
                self.lock.lock()
                defer { self.lock.unlock() }
                guard self.isRunning, !self.isRebuilding,
                      let eng = self.engine,
                      note.object as AnyObject? === eng else {
                    return nil
                }
                return self.sessionGeneration
            }()
            if let matchGen {
                self.scheduleEngineRebuild(forSession: matchGen, reason: "engine_config_change", isRouteChange: true)
            }
        }

        mediaResetObserver = nc.addObserver(
            forName: AVAudioSession.mediaServicesWereResetNotification,
            object: nil,
            queue: nil
        ) { [weak self] _ in
            guard let self else { return }
            Self.logger.error("voice_audio_media_services_reset")
            let wasRunning: Bool = {
                self.lock.lock()
                defer { self.lock.unlock() }
                return self.isRunning
            }()
            guard wasRunning else { return }
            self.stop()
            self.lock.lock()
            let cb = self.onInterrupted
            self.lock.unlock()
            cb?()
        }
    }

    private func handleRouteChange(_ reason: AVAudioSession.RouteChangeReason) {
        let info: (gen: UInt64, hasMic: Bool, engine: AVAudioEngine?, sampleRate: Double, channels: AVAudioChannelCount)? = {
            lock.lock()
            defer { lock.unlock() }
            guard isRunning, !isRebuilding else { return nil }
            return (sessionGeneration, hasMicTap, engine, activeInputSampleRate, activeInputChannelCount)
        }()
        guard let info else { return }

        // Avoid re-entering override on our own `.override` notification unless the engine actually stopped.
        if reason == .override {
            if info.engine?.isRunning != true {
                scheduleEngineRebuild(forSession: info.gen, reason: "route_override_stopped", isRouteChange: true)
            }
            return
        }

        switch reason {
        case .oldDeviceUnavailable, .newDeviceAvailable, .categoryChange, .routeConfigurationChange:
            if info.hasMic {
                applySpeakerOverrideIfNeeded(AVAudioSession.sharedInstance())
            }
            let engineStopped = info.engine?.isRunning != true
            let formatChanged: Bool = if info.hasMic, let eng = info.engine {
                {
                    let fmt = eng.inputNode.outputFormat(forBus: 0)
                    return fmt.sampleRate != info.sampleRate || fmt.channelCount != info.channels
                }()
            } else {
                false
            }
            if engineStopped || formatChanged || reason == .oldDeviceUnavailable || reason == .newDeviceAvailable {
                scheduleEngineRebuild(
                    forSession: info.gen,
                    reason: "route_\(reason.rawValue)",
                    isRouteChange: true
                )
            }
        default:
            break
        }
    }
}
