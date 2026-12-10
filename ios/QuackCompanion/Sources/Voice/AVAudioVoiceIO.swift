// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

@preconcurrency import AVFAudio
import Foundation

/// Full-duplex iOS hardware-AEC voice audio engine (16 kHz mono PCM16 uplink,
/// 24 kHz mono PCM16 Gemini Live downlink with barge-in flush).
final class AVAudioVoiceIO: @unchecked Sendable {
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
                options: [.defaultToSpeaker, .allowBluetoothHFP, .allowBluetoothA2DP]
            )
        } else {
            try session.setCategory(
                .playback,
                mode: .spokenAudio,
                options: [.allowBluetoothA2DP]
            )
        }
        try session.setPreferredSampleRate(24_000)
        try session.setPreferredIOBufferDuration(0.020)
        try session.setActive(true, options: [])
        var started = false
        defer {
            if !started { try? session.setActive(false, options: [.notifyOthersOnDeactivation]) }
        }

        let engine = AVAudioEngine()
        let playerNode = AVAudioPlayerNode()
        engine.attach(playerNode)

        guard let targetMicFormat = AVAudioFormat(
            commonFormat: .pcmFormatInt16,
            sampleRate: 16_000,
            channels: 1,
            interleaved: true
        ), let outFormat = AVAudioFormat(
            commonFormat: .pcmFormatFloat32,
            sampleRate: 24_000,
            channels: 1,
            interleaved: false
        ) else {
            throw NSError(
                domain: "org.projectquack.voice",
                code: 1,
                userInfo: [NSLocalizedDescriptionKey: "Failed to construct 16 kHz / 24 kHz audio formats."]
            )
        }

        if enableMic {
            let inputNode = engine.inputNode
            try? inputNode.setVoiceProcessingEnabled(true)
            let hwInputFormat = inputNode.outputFormat(forBus: 0)
            let converter = AVAudioConverter(from: hwInputFormat, to: targetMicFormat)
            let micHandler: (@Sendable ([Int16], Float) -> Void)? = {
                lock.lock()
                defer { lock.unlock() }
                return onMicFrame
            }()

            let tapBufferFrames = AVAudioFrameCount(max(320, Int(hwInputFormat.sampleRate * 0.020)))
            inputNode.installTap(onBus: 0, bufferSize: tapBufferFrames, format: hwInputFormat) { buffer, _ in
                guard let converter else { return }
                let ratio = targetMicFormat.sampleRate / max(hwInputFormat.sampleRate, 1)
                let outCapacity = AVAudioFrameCount(max(160, Int(Double(buffer.frameLength) * ratio) + 32))
                guard let converted = AVAudioPCMBuffer(pcmFormat: targetMicFormat, frameCapacity: outCapacity) else {
                    return
                }

                nonisolated(unsafe) var provided = false
                var convErr: NSError?
                let status = converter.convert(to: converted, error: &convErr) { _, outStatus in
                    if provided {
                        outStatus.pointee = .noDataNow
                        return nil
                    }
                    provided = true
                    outStatus.pointee = .haveData
                    return buffer
                }

                guard status != .error, convErr == nil,
                      converted.frameLength > 0,
                      let chData = converted.int16ChannelData?[0] else {
                    return
                }
                let count = Int(converted.frameLength)
                var samples = [Int16](repeating: 0, count: count)
                var sumSq: Double = 0
                for i in 0..<count {
                    let s = chData[i]
                    samples[i] = s
                    let norm = Double(s) / 32768.0
                    sumSq += norm * norm
                }
                let rms = sqrt(sumSq / Double(max(count, 1)))
                let rmsDbfs = Float(rms > 1e-6 ? 20.0 * log10(rms) : -96.0)
                micHandler?(samples, rmsDbfs)
            }
        }

        engine.connect(playerNode, to: engine.mainMixerNode, format: outFormat)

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
