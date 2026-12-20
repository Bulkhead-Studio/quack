// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Foundation
import Testing
@testable import QuackKit

@Suite("Voice ActivityKit single-flight dispatch & coalescing")
struct VoiceActivityDispatchTests {
    @Test("Identical snapshots are deduplicated and captions truncate cleanly to 96 chars")
    func deduplicationAndTruncation() {
        var dispatch = VoiceActivityDispatchState(minRoutineInterval: 0.25)
        let longCaption = "   " + String(repeating: "a", count: 120) + "   "
        let snap = VoiceActivitySnapshot(phase: .listening, caption: longCaption)
        #expect(snap.caption?.count == 96)
        #expect(snap.relevanceScore == 60)

        dispatch.didRequestInitial(snap, now: 10.0)
        #expect(dispatch.enqueue(snap, now: 10.1) == .noop)
        #expect(!dispatch.inFlight)
    }

    @Test("Rapid streaming caption deltas coalesce behind a single in-flight loop and throttle window")
    func streamingCaptionsCoalesce() {
        var dispatch = VoiceActivityDispatchState(minRoutineInterval: 0.25)
        let start = VoiceActivitySnapshot(phase: .speaking, caption: "One")
        dispatch.didRequestInitial(start, now: 1.0)

        // First delta within throttle window starts the loop, which asks to wait 0.20s.
        let d1 = dispatch.enqueue(VoiceActivitySnapshot(phase: .speaking, caption: "One two"), now: 1.05)
        guard case .startLoop(let gen) = d1 else {
            Issue.record("Expected startLoop, got \(d1)")
            return
        }
        guard case .wait(let delay) = dispatch.nextStep(now: 1.05, generation: gen) else {
            Issue.record("Expected throttle wait")
            return
        }
        #expect(abs(delay - 0.20) < 0.001)
        #expect(dispatch.waitingForThrottle)

        // Subsequent deltas during the throttle window coalesce without starting extra loops.
        #expect(dispatch.enqueue(VoiceActivitySnapshot(phase: .speaking, caption: "One two three"), now: 1.10) == .noop)
        let latest = VoiceActivitySnapshot(phase: .speaking, caption: "One two three four")
        #expect(dispatch.enqueue(latest, now: 1.15) == .noop)

        // Once the throttle window elapses, only the latest caption is sent.
        #expect(dispatch.nextStep(now: 1.25, generation: gen) == .send(latest, relevanceScore: 80))
        dispatch.didSend(latest, now: 1.26, generation: gen)
        #expect(dispatch.nextStep(now: 1.26, generation: gen) == .done)
        #expect(!dispatch.inFlight)
    }

    @Test("Urgent phase, timer, or error changes preempt throttle sleep immediately")
    func urgentChangePreemptsThrottle() {
        var dispatch = VoiceActivityDispatchState(minRoutineInterval: 0.25)
        dispatch.didRequestInitial(VoiceActivitySnapshot(phase: .speaking, caption: "Hi"), now: 5.0)

        guard case .startLoop(let gen1) = dispatch.enqueue(
            VoiceActivitySnapshot(phase: .speaking, caption: "Hi there"),
            now: 5.05
        ) else {
            Issue.record("Expected startLoop")
            return
        }
        guard case .wait = dispatch.nextStep(now: 5.05, generation: gen1) else {
            Issue.record("Expected throttle wait")
            return
        }

        let errSnap = VoiceActivitySnapshot(phase: .error, caption: "Mic stalled")
        let preempt = dispatch.enqueue(errSnap, now: 5.08)
        guard case .preemptThrottleAndStartLoop(let gen2) = preempt else {
            Issue.record("Expected preemptThrottleAndStartLoop, got \(preempt)")
            return
        }
        #expect(gen2 != gen1)
        // Old loop generation is invalidated.
        #expect(dispatch.nextStep(now: 5.30, generation: gen1) == .done)
        // New loop immediately dispatches with top relevance score.
        #expect(dispatch.nextStep(now: 5.08, generation: gen2) == .send(errSnap, relevanceScore: 100))
        dispatch.didSend(errSnap, now: 5.09, generation: gen2)
        #expect(dispatch.nextStep(now: 5.09, generation: gen2) == .done)
    }

    @Test("A->B->A transition during an in-flight XPC update never drops the return to A")
    func roundTripTransitionDuringInFlightUpdate() {
        var dispatch = VoiceActivityDispatchState(minRoutineInterval: 0.25)
        let a = VoiceActivitySnapshot(phase: .listening, caption: nil)
        let b = VoiceActivitySnapshot(phase: .thinking, caption: "Checking")
        dispatch.didRequestInitial(a, now: 1.0)

        guard case .startLoop(let gen) = dispatch.enqueue(b, now: 1.05) else {
            Issue.record("Expected startLoop")
            return
        }
        #expect(dispatch.nextStep(now: 1.05, generation: gen) == .send(b, relevanceScore: 60))

        // While B is in flight over XPC, state flips back to A.
        #expect(dispatch.enqueue(a, now: 1.08) == .noop)
        dispatch.didSend(b, now: 1.10, generation: gen)

        // Loop must immediately flush A (phase changed from B -> A, structurally urgent).
        #expect(dispatch.nextStep(now: 1.10, generation: gen) == .send(a, relevanceScore: 60))
        dispatch.didSend(a, now: 1.12, generation: gen)
        #expect(dispatch.nextStep(now: 1.12, generation: gen) == .done)
    }

    @Test("Reset invalidates stale in-flight completions cleanly")
    func resetInvalidatesStaleCompletions() {
        var dispatch = VoiceActivityDispatchState(minRoutineInterval: 0.25)
        let snap = VoiceActivitySnapshot(phase: .listening, caption: "Hello")
        guard case .startLoop(let gen) = dispatch.enqueue(snap, now: 1.0) else {
            Issue.record("Expected startLoop")
            return
        }
        #expect(dispatch.nextStep(now: 1.0, generation: gen) == .send(snap, relevanceScore: 60))
        dispatch.reset()
        // Stale completion from pre-reset task must not resurrect lastSent.
        dispatch.didSend(snap, now: 1.2, generation: gen)
        #expect(dispatch.lastSent == nil)
        #expect(!dispatch.inFlight)
    }

    @Test("Expired timers are not live and launch-time orphan cleanup preserves active future timers")
    func expiredTimersAndOrphanDisposition() {
        let now = Date(timeIntervalSince1970: 1_800_000_000)
        let expired = now.addingTimeInterval(-7_200)
        let future = now.addingTimeInterval(300)

        let expiredSnap = VoiceActivitySnapshot(phase: .idle, caption: "Done", activeTimerLabel: "Pasta", activeTimerEndDate: expired)
        #expect(!expiredSnap.isLive(at: now))
        #expect(expiredSnap.relevanceScore(at: now) == 0)

        let futureSnap = VoiceActivitySnapshot(phase: .idle, caption: "Done", activeTimerLabel: "Pasta", activeTimerEndDate: future)
        #expect(futureSnap.isLive(at: now))
        #expect(futureSnap.relevanceScore(at: now) == 40)

        // Launch-time orphan sweep preserves idle future timers, downgrades crashed active turns
        // carrying a running timer, and ends expired or timerless activities.
        #expect(VoiceActivityDispatchState.orphanDisposition(phase: .idle, activeTimerEndDate: future, now: now) == .keep)
        #expect(VoiceActivityDispatchState.orphanDisposition(phase: .listening, activeTimerEndDate: future, now: now) == .downgradeToIdleTimer)
        #expect(VoiceActivityDispatchState.orphanDisposition(phase: .idle, activeTimerEndDate: expired, now: now) == .end)
        #expect(VoiceActivityDispatchState.orphanDisposition(phase: .speaking, activeTimerEndDate: nil, now: now) == .end)
    }
}

@Suite("Voice audio health watchdog & digital-silence recovery")
struct VoiceAudioHealthTests {
    @Test("hasRawSignal safely handles Int16.min, digital zeros, and threshold boundaries")
    func rawSignalBounds() {
        #expect(!VoiceAudioHealthMonitor.hasRawSignal([]))
        #expect(!VoiceAudioHealthMonitor.hasRawSignal([0, 1, -1, 3, -3]))
        #expect(VoiceAudioHealthMonitor.hasRawSignal([0, 0, 4]))
        #expect(VoiceAudioHealthMonitor.hasRawSignal([0, -4]))
        #expect(VoiceAudioHealthMonitor.hasRawSignal([Int16.min]))
        #expect(VoiceAudioHealthMonitor.hasRawSignal([Int16.max]))
    }

    @Test("Digital silence triggers one restart, then settles to quiet until speech arrives")
    func digitalSilenceRestartsOnceThenQuiet() {
        var monitor = VoiceAudioHealthMonitor(now: 0)
        #expect(monitor.evaluate(.init(deliveredFrames: 8_000, hasNonZeroSignal: false), now: 0.5) == .pending)
        #expect(monitor.evaluate(.init(deliveredFrames: 32_000, hasNonZeroSignal: false), now: 2.0) == .restart(reason: .digitalSilence))
        #expect(monitor.restartCount == 1)

        // Post-restart advancing zeros: wait 2s then classify as quiet (no second restart).
        #expect(monitor.evaluate(.init(deliveredFrames: 48_000, hasNonZeroSignal: false), now: 3.0) == .pending)
        #expect(monitor.evaluate(.init(deliveredFrames: 64_000, hasNonZeroSignal: false), now: 4.0) == .quiet)
        #expect(monitor.restartCount == 1)

        // User starts speaking -> immediately flowing.
        #expect(monitor.evaluate(.init(deliveredFrames: 80_000, hasNonZeroSignal: true), now: 5.0) == .flowing)
    }

    @Test("Mid-session capture stall triggers one restart and escalates to stalled if callbacks never resume")
    func captureStallEscalatesAfterSingleRestart() {
        var monitor = VoiceAudioHealthMonitor(now: 0)
        #expect(monitor.evaluate(.init(deliveredFrames: 16_000, hasNonZeroSignal: true), now: 1.0) == .flowing)
        #expect(monitor.evaluate(.init(deliveredFrames: 16_000, hasNonZeroSignal: true), now: 3.5) == .flowing)
        #expect(monitor.evaluate(.init(deliveredFrames: 16_000, hasNonZeroSignal: true), now: 4.0) == .restart(reason: .captureStalled))

        // No callbacks ever arrive after restart -> startup timeout escalates to terminal stall.
        #expect(monitor.evaluate(.init(deliveredFrames: 16_000, hasNonZeroSignal: false), now: 7.5) == .pending)
        #expect(monitor.evaluate(.init(deliveredFrames: 16_000, hasNonZeroSignal: false), now: 8.0) == .stalled(reason: .startupTimeout))
    }

    @Test("Quiet room still detects a subsequent hardware capture stall")
    func quietRoomStillDetectsCaptureStall() {
        var monitor = VoiceAudioHealthMonitor(now: 0)
        #expect(monitor.evaluate(.init(deliveredFrames: 32_000, hasNonZeroSignal: false), now: 2.0) == .restart(reason: .digitalSilence))
        #expect(monitor.evaluate(.init(deliveredFrames: 64_000, hasNonZeroSignal: false), now: 4.0) == .quiet)
        // Callbacks freeze for 3 seconds while quiet.
        #expect(monitor.evaluate(.init(deliveredFrames: 64_000, hasNonZeroSignal: false), now: 7.0) == .stalled(reason: .captureStalled))
    }

    @Test("OS route rebuild resets timing windows without consuming the watchdog recovery budget")
    func routeRestartPreservesRecoveryBudget() {
        var monitor = VoiceAudioHealthMonitor(now: 0)
        #expect(monitor.evaluate(.init(deliveredFrames: 16_000, hasNonZeroSignal: true), now: 1.0) == .flowing)
        monitor.noteRouteRestart(now: 2.0, deliveredFrames: 16_000)
        // Immediately after AirPods switch, 1.5s without frames is still pending, not a false stall.
        #expect(monitor.evaluate(.init(deliveredFrames: 16_000, hasNonZeroSignal: false), now: 3.5) == .pending)
        // If callbacks actually stay dead past startupTimeout, watchdog still gets its 1 recovery attempt.
        #expect(monitor.evaluate(.init(deliveredFrames: 16_000, hasNonZeroSignal: false), now: 6.0) == .restart(reason: .startupTimeout))
    }
}

@Suite("Vision frame deduplication, sensor-noise tolerance & heartbeat pacing")
struct VisionFrameGateTests {
    private static func makeBGRABuffer(
        width: Int = 64,
        height: Int = 48,
        fillR: UInt8,
        fillG: UInt8,
        fillB: UInt8,
        noiseAmplitude: Int = 0,
        patchRect: (x: Range<Int>, y: Range<Int>, r: UInt8, g: UInt8, b: UInt8)? = nil
    ) -> [UInt8] {
        var bytes = [UInt8](repeating: 255, count: width * height * 4)
        for y in 0..<height {
            for x in 0..<width {
                let idx = (y * width + x) * 4
                let jitter = noiseAmplitude > 0 ? (((x * 13 + y * 7) % (noiseAmplitude * 2 + 1)) - noiseAmplitude) : 0
                var r = Int(fillR) + jitter
                var g = Int(fillG) + jitter
                var b = Int(fillB) + jitter
                if let patch = patchRect, patch.x.contains(x), patch.y.contains(y) {
                    r = Int(patch.r)
                    g = Int(patch.g)
                    b = Int(patch.b)
                }
                bytes[idx] = UInt8(clamping: b)
                bytes[idx + 1] = UInt8(clamping: g)
                bytes[idx + 2] = UInt8(clamping: r)
                bytes[idx + 3] = 255
            }
        }
        return bytes
    }

    private static func fingerprint(from bytes: [UInt8], width: Int = 64, height: Int = 48) throws -> VisionFrameFingerprint {
        try bytes.withUnsafeBytes { raw in
            let base = try #require(raw.baseAddress)
            return try #require(VisionFrameFingerprint.sampleBGRA(
                baseAddress: base,
                width: width,
                height: height,
                bytesPerRow: width * 4
            ))
        }
    }

    @Test("Static camera stream with realistic sensor noise skips encoding until heartbeat, while preserving 1 Hz evaluation pacing")
    func staticNoisyStreamSkipsUntilHeartbeat() throws {
        var gate = VisionFrameGate(minInterval: 1.0, urgentInterval: 0.35, heartbeatInterval: 8.0)
        let base = try Self.fingerprint(from: Self.makeBGRABuffer(fillR: 120, fillG: 120, fillB: 120))
        let noisy = try Self.fingerprint(from: Self.makeBGRABuffer(fillR: 120, fillG: 120, fillB: 120, noiseAmplitude: 6))

        #expect(gate.evaluate(base, at: 0.0) == .send(reason: .initial))

        // Simulate 30 fps camera callbacks over 7.9s of static noisy scene.
        var sampledCount = 0
        var sentReasons: [VisionFrameGate.SendReason] = []
        for step in 1...240 {
            let t = Double(step) / 30.0
            if gate.shouldSample(at: t) {
                sampledCount += 1
                if case .send(let reason) = gate.evaluate(noisy, at: t) {
                    sentReasons.append(reason)
                }
            }
        }
        // Only 1 Hz sampling (~8 checks over 8s) and only 1 heartbeat send at t=8.0s.
        #expect(sampledCount == 8)
        #expect(sentReasons == [.heartbeat])
        #expect(gate.sentCount == 2)
        #expect(gate.skippedStaticCount == 7)
    }

    @Test("Localized motion exceeding cell threshold uploads immediately on next 1 Hz tick")
    func localizedMotionUploads() throws {
        var gate = VisionFrameGate()
        let staticScene = try Self.fingerprint(from: Self.makeBGRABuffer(fillR: 90, fillG: 90, fillB: 90))
        // Bright object occupying ~15% of center frame.
        let movedScene = try Self.fingerprint(from: Self.makeBGRABuffer(
            fillR: 90, fillG: 90, fillB: 90,
            patchRect: (x: 16..<42, y: 12..<30, r: 240, g: 240, b: 240)
        ))

        #expect(gate.evaluate(staticScene, at: 0.0) == .send(reason: .initial))
        #expect(gate.evaluate(staticScene, at: 1.0) == .skipStatic)
        #expect(gate.evaluate(movedScene, at: 2.0) == .send(reason: .motion))
    }

    @Test("requestFreshFrame bypasses static dedup at urgentInterval when user asks a question")
    func forcedFreshFrameBypassesStaticDedup() throws {
        var gate = VisionFrameGate(minInterval: 1.0, urgentInterval: 0.35, heartbeatInterval: 8.0)
        let staticScene = try Self.fingerprint(from: Self.makeBGRABuffer(fillR: 110, fillG: 110, fillB: 110))

        #expect(gate.evaluate(staticScene, at: 0.0) == .send(reason: .initial))
        #expect(gate.evaluate(staticScene, at: 1.0) == .skipStatic)

        gate.requestFreshFrame()
        // At t=1.2s, lastSentAt was 0.0s (>= 0.35s urgentInterval), so fresh frame fires immediately!
        #expect(gate.shouldSample(at: 1.2))
        #expect(gate.evaluate(staticScene, at: 1.2) == .send(reason: .forced))
        // Immediately following at t=1.3s is paced normally again.
        #expect(!gate.shouldSample(at: 1.3))
    }

    @Test("Nil-fingerprint fallback sends remain strictly paced at minInterval instead of camera FPS")
    func fallbackSendPreservesPacing() {
        var gate = VisionFrameGate(minInterval: 1.0, urgentInterval: 0.35, heartbeatInterval: 8.0)
        var sends = 0
        for step in 0..<150 {
            let t = Double(step) / 30.0
            if gate.shouldSample(at: t) {
                gate.recordFallbackSend(at: t)
                sends += 1
            }
        }
        // Over 5.0 seconds at 30 fps, fallback sends stay capped at 1 Hz (5 frames), never 150.
        #expect(sends == 5)
        #expect(gate.sentCount == 5)
    }

    @Test("VisionUtteranceFrameTrigger fires once per utterance across multi-turn follow_up and audio-only replies")
    func utteranceTriggerFiresAcrossFollowUpTurns() {
        var trigger = VisionUtteranceFrameTrigger()
        var freshRequests = 0

        // Turn 1: three streaming partial transcript fragments -> exactly 1 fresh frame.
        for _ in 0..<3 {
            if trigger.consumeInputCaptionFragment() { freshRequests += 1 }
        }
        #expect(freshRequests == 1)

        // Assistant replies (output captions + turnComplete follow_up).
        trigger.markAssistantReplyOrTurnBoundary()

        // Turn 2: follow-up question with 4 partial fragments -> 1 more fresh frame.
        for _ in 0..<4 {
            if trigger.consumeInputCaptionFragment() { freshRequests += 1 }
        }
        #expect(freshRequests == 2)

        // Turn 3: audio-only reply (no outputCaption, only turnComplete) -> follow-up still fires!
        trigger.markAssistantReplyOrTurnBoundary()
        if trigger.consumeInputCaptionFragment() { freshRequests += 1 }
        if trigger.consumeInputCaptionFragment() { freshRequests += 1 }
        #expect(freshRequests == 3)
    }
}
