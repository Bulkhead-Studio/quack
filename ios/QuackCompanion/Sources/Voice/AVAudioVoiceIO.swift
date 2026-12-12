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
/// drops mic audio inside `AVAudioConverter`.
final class AVAudioVoiceIO: @unchecked Sendable {
    private static let logger = Logger(subsystem: "org.projectquack.companion", category: "voice-audio")

    private let lock = NSLock()
    private var engine: AVAudioEngine?
    private var playerNode: AVAudioPlayerNode?
    private var playbackFormat: AVAudioFormat?
    private var isRunning = false
    private var hasMicTap = false
    private var onMicFrame: (@Sendable ([Int16], Float) -> Void)?
    private var onOutputLevel: (@Sendable (Float) -> Void)?
    private var onInterrupted: (@Sendable () -> Void)?
    private var interruptionObserver: NSObjectProtocol?

    init() {
        installNotifications()
    }

    deinit {
        stop()
        if let interruptionObserver {
            NotificationCenter.default.removeObserver(interruptionObserver)
        }
    }

    func setCallbacks(
        onMicFrame: @escaping @Sendable ([Int16], Float) -> Void,
        onOutputLevel: (@Sendable (Float) -> Void)? = nil,
        onInterrupted: @escaping @Sendable () -> Void
    ) {
        lock.lock()
        self.onMicFrame = onMicFrame
        self.onOutputLevel = onOutputLevel
        self.onInterrupted = onInterrupted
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
        lock.lock()
        if isRunning {
            lock.unlock()
            return
        }
        lock.unlock()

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
            // Ensure loudspeaker playback when no headphones/Bluetooth headset are connected
            // (VPIO `.voiceChat` can otherwise route quietly to the earpiece).
            let hasExternalOutput = session.currentRoute.outputs.contains { out in
                out.portType != .builtInReceiver && out.portType != .builtInSpeaker
            }
            if !hasExternalOutput {
                try? session.overrideOutputAudioPort(.speaker)
            }
        }

        var started = false
        defer {
            if !started { try? session.setActive(false, options: [.notifyOthersOnDeactivation]) }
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

        if enableMic {
            let inputNode = engine.inputNode
            try? inputNode.setVoiceProcessingEnabled(true)
            let hwInputFormat = inputNode.outputFormat(forBus: 0)
            Self.logger.info(
                "voice_audio_start sr=\(hwInputFormat.sampleRate, privacy: .public) ch=\(hwInputFormat.channelCount, privacy: .public) fmt=\(hwInputFormat.commonFormat.rawValue, privacy: .public)"
            )

            let micHandler: (@Sendable ([Int16], Float) -> Void)? = {
                lock.lock()
                defer { lock.unlock() }
                return onMicFrame
            }()
            let resampler = PCM16Resampler(targetSampleRate: 16_000)

            // Pass `format: nil` so AVAudioEngine delivers buffers in the node's live native format
            // (immune to VPIO multi-channel/sample-rate reconfigurations).
            let tapFrames: AVAudioFrameCount = hwInputFormat.sampleRate > 0
                ? AVAudioFrameCount(max(320, Int(hwInputFormat.sampleRate * 0.020)))
                : 1024
            inputNode.installTap(onBus: 0, bufferSize: tapFrames, format: nil) { buffer, _ in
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
                micHandler?(result.samples, result.rmsDbfs)
            }
        }

        engine.prepare()
        try engine.start()
        playerNode.play()

        lock.lock()
        self.engine = engine
        self.playerNode = playerNode
        self.playbackFormat = outFormat
        self.isRunning = true
        self.hasMicTap = enableMic
        started = true
        lock.unlock()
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
        lock.unlock()

        node?.stop()
        if hadTap {
            eng?.inputNode.removeTap(onBus: 0)
        }
        eng?.stop()
        try? AVAudioSession.sharedInstance().setActive(false, options: [.notifyOthersOnDeactivation])
    }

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
    }
}
