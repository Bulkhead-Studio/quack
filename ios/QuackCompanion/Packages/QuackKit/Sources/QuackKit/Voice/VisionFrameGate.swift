// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Foundation

/// Compact 16×12 Rec.601 luma grid sampled directly from a `32BGRA` pixel buffer
/// before `CIContext` / JPEG encoding so static scenes cost near-zero GPU/CPU/tokens.
public struct VisionFrameFingerprint: Equatable, Sendable {
    public static let gridColumns = 16
    public static let gridRows = 12
    public static let sampleCount = gridColumns * gridRows

    public let lumaSamples: [UInt8]

    public init(lumaSamples: [UInt8]) {
        self.lumaSamples = lumaSamples
    }

    /// Samples a 16×12 luma grid across the inner 88% of a `32BGRA` buffer (ignoring edge vignette).
    public static func sampleBGRA(
        baseAddress: UnsafeRawPointer,
        width: Int,
        height: Int,
        bytesPerRow: Int
    ) -> VisionFrameFingerprint? {
        guard width >= gridColumns,
              height >= gridRows,
              bytesPerRow >= width * 4 else {
            return nil
        }

        let bytes = baseAddress.assumingMemoryBound(to: UInt8.self)
        let xMargin = width / 16
        let yMargin = height / 16
        let spanX = max(1, (width - 1) - xMargin * 2)
        let spanY = max(1, (height - 1) - yMargin * 2)

        var samples = [UInt8]()
        samples.reserveCapacity(sampleCount)

        for row in 0..<gridRows {
            let y = min(height - 1, yMargin + (row * spanY) / (gridRows - 1))
            let rowOffset = y * bytesPerRow
            for col in 0..<gridColumns {
                let x = min(width - 1, xMargin + (col * spanX) / (gridColumns - 1))
                let px = rowOffset + x * 4
                let b = Int(bytes[px])
                let g = Int(bytes[px + 1])
                let r = Int(bytes[px + 2])
                let luma = (77 * r + 150 * g + 29 * b) >> 8
                samples.append(UInt8(clamping: luma))
            }
        }
        return VisionFrameFingerprint(lumaSamples: samples)
    }

    public func diffMetrics(
        against other: VisionFrameFingerprint,
        cellThreshold: Int
    ) -> (changedCells: Int, meanAbsDelta: Double) {
        let count = min(lumaSamples.count, other.lumaSamples.count)
        guard count > 0 else { return (0, 0) }
        var changed = 0
        var totalDelta = 0
        for idx in 0..<count {
            let delta = abs(Int(lumaSamples[idx]) - Int(other.lumaSamples[idx]))
            totalDelta += delta
            if delta > cellThreshold {
                changed += 1
            }
        }
        return (changed, Double(totalDelta) / Double(count))
    }
}

/// Paces and deduplicates live camera frames sent to Gemini Live.
///
/// Static scenes (even with real camera sensor shot noise) skip `CIImage` + JPEG encoding
/// until motion occurs, the user asks a new question (`requestFreshFrame()`), or the
/// periodic `heartbeatInterval` elapses.
public struct VisionFrameGate: Sendable {
    public enum SendReason: String, Equatable, Sendable {
        case initial
        case forced
        case motion
        case heartbeat
    }

    public enum Decision: Equatable, Sendable {
        case send(reason: SendReason)
        case skipPacing
        case skipStatic
    }

    public let minInterval: TimeInterval
    public let urgentInterval: TimeInterval
    public let heartbeatInterval: TimeInterval
    public let cellLumaThreshold: Int
    public let minChangedCells: Int
    public let meanDeltaThreshold: Double

    public private(set) var sentCount = 0
    public private(set) var skippedStaticCount = 0
    public private(set) var skippedPacingCount = 0

    private var lastSentAt: TimeInterval = -.infinity
    private var lastEvaluatedAt: TimeInterval = -.infinity
    private var lastSentFingerprint: VisionFrameFingerprint?
    private var freshFrameRequested = false

    public init(
        minInterval: TimeInterval = 1.0,
        urgentInterval: TimeInterval = 0.35,
        heartbeatInterval: TimeInterval = 8.0,
        cellLumaThreshold: Int = 18,
        minChangedCells: Int = 10,
        meanDeltaThreshold: Double = 8.0
    ) {
        self.minInterval = minInterval
        self.urgentInterval = urgentInterval
        self.heartbeatInterval = heartbeatInterval
        self.cellLumaThreshold = cellLumaThreshold
        self.minChangedCells = minChangedCells
        self.meanDeltaThreshold = meanDeltaThreshold
    }

    public mutating func reset() {
        lastSentAt = -.infinity
        lastEvaluatedAt = -.infinity
        lastSentFingerprint = nil
        freshFrameRequested = false
        sentCount = 0
        skippedStaticCount = 0
        skippedPacingCount = 0
    }

    /// Forces the next eligible frame to upload regardless of visual delta (e.g. new user question).
    public mutating func requestFreshFrame() {
        freshFrameRequested = true
    }

    /// Records a paced fallback send when a frame could not be fingerprinted (e.g. buffer lock failure)
    /// so upload cadence stays strictly capped at `minInterval` instead of running at camera FPS.
    public mutating func recordFallbackSend(at now: TimeInterval) {
        lastEvaluatedAt = now
        lastSentAt = now
        freshFrameRequested = false
        sentCount += 1
    }

    /// Cheap pre-lock check so 30 fps camera callbacks skip pixel-buffer locking between 1 Hz checks.
    public func shouldSample(at now: TimeInterval) -> Bool {
        guard lastSentFingerprint != nil || lastSentAt.isFinite else { return true }
        if freshFrameRequested {
            return (now - lastSentAt) >= urgentInterval
        }
        return (now - lastEvaluatedAt) >= minInterval
    }

    public mutating func evaluate(_ fingerprint: VisionFrameFingerprint, at now: TimeInterval) -> Decision {
        guard shouldSample(at: now) else {
            skippedPacingCount += 1
            return .skipPacing
        }

        lastEvaluatedAt = now

        guard let previous = lastSentFingerprint else {
            commit(fingerprint, at: now)
            return .send(reason: .initial)
        }

        if freshFrameRequested {
            commit(fingerprint, at: now)
            return .send(reason: .forced)
        }

        if (now - lastSentAt) >= heartbeatInterval {
            commit(fingerprint, at: now)
            return .send(reason: .heartbeat)
        }

        let (changedCells, meanDelta) = fingerprint.diffMetrics(
            against: previous,
            cellThreshold: cellLumaThreshold
        )
        if changedCells >= minChangedCells || meanDelta >= meanDeltaThreshold {
            commit(fingerprint, at: now)
            return .send(reason: .motion)
        }

        skippedStaticCount += 1
        return .skipStatic
    }

    private mutating func commit(_ fingerprint: VisionFrameFingerprint, at now: TimeInterval) {
        lastSentFingerprint = fingerprint
        lastSentAt = now
        freshFrameRequested = false
        sentCount += 1
    }
}

/// Tracks whether the next `.inputCaption` fragment opens a fresh user utterance so Live Vision
/// forces exactly one fresh camera frame per spoken question across multi-turn `follow_up` sessions
/// (including audio-only replies with no output caption).
public struct VisionUtteranceFrameTrigger: Sendable {
    public private(set) var awaitingNextUtterance = true

    public init() {}

    public mutating func resetForNewSession() {
        awaitingNextUtterance = true
    }

    public mutating func markAssistantReplyOrTurnBoundary() {
        awaitingNextUtterance = true
    }

    /// Returns `true` on the first `.inputCaption` fragment of each user utterance, then `false`
    /// for subsequent streaming transcript fragments of the same utterance.
    public mutating func consumeInputCaptionFragment() -> Bool {
        guard awaitingNextUtterance else { return false }
        awaitingNextUtterance = false
        return true
    }
}
