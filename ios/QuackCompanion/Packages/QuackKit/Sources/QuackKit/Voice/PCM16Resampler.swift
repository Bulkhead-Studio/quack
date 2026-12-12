// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Foundation

/// Deterministic pure-Swift mono resampler converting arbitrary hardware mic Float32 buffers
/// (e.g. 48 kHz / 44.1 kHz / 24 kHz / 16 kHz / 8 kHz, 1–9 VPIO channels) into 16 kHz mono Int16
/// frames without `AVAudioConverter` multi-channel VPIO failures or `.noDataNow` stalls.
public final class PCM16Resampler: @unchecked Sendable {
    public let targetSampleRate: Double
    private var phase: Double = 0
    private var lastSample: Float = 0
    private var hasLastSample = false

    public init(targetSampleRate: Double = 16_000) {
        self.targetSampleRate = targetSampleRate
    }

    public func reset() {
        phase = 0
        lastSample = 0
        hasLastSample = false
    }

    /// Resamples a mono Float32 buffer (`-1.0...1.0`) captured at `inputSampleRate` into
    /// 16 kHz Int16 samples plus its RMS level in dBFS.
    public func processFloatMono(
        _ input: UnsafeBufferPointer<Float>,
        inputSampleRate: Double
    ) -> (samples: [Int16], rmsDbfs: Float) {
        let n = input.count
        guard n > 0, inputSampleRate > 0 else { return ([], -96.0) }

        let step = inputSampleRate / targetSampleRate
        var out: [Int16] = []
        out.reserveCapacity(Int(Double(n) / max(step, 0.25)) + 4)

        var sumSq: Double = 0
        var pos = phase

        // Fast exact-rate path (e.g. 16 kHz AirPods HFP / VPIO).
        if abs(inputSampleRate - targetSampleRate) < 1.0 {
            for i in 0..<n {
                let s = max(-1.0, min(1.0, input[i]))
                let i16 = Int16(max(-32768.0, min(32767.0, Double(s) * 32767.0)))
                out.append(i16)
                sumSq += Double(s) * Double(s)
            }
            lastSample = input[n - 1]
            hasLastSample = true
            phase = 0
        } else {
            // Simple box-filter anti-aliasing for integer-like downsampling (>= 1.5x) + linear interpolation.
            let halfWindow = step >= 1.5 ? Int((step * 0.5).rounded(.down)) : 0
            while pos < Double(n) {
                let sample: Float
                if halfWindow > 0 {
                    let center = Int(pos)
                    let lo = max(0, center - halfWindow)
                    let hi = min(n - 1, center + halfWindow)
                    var acc: Float = 0
                    for idx in lo...hi {
                        acc += input[idx]
                    }
                    sample = acc / Float(hi - lo + 1)
                } else {
                    let i0 = Int(floor(pos))
                    let frac = Float(pos - Double(i0))
                    let s0: Float = if i0 < 0 {
                        hasLastSample ? lastSample : input[0]
                    } else {
                        input[min(i0, n - 1)]
                    }
                    let s1 = input[min(max(i0 + 1, 0), n - 1)]
                    sample = s0 + (s1 - s0) * frac
                }
                let clamped = max(-1.0, min(1.0, sample))
                let i16 = Int16(max(-32768.0, min(32767.0, Double(clamped) * 32767.0)))
                out.append(i16)
                sumSq += Double(clamped) * Double(clamped)
                pos += step
            }
            phase = pos - Double(n)
            lastSample = input[n - 1]
            hasLastSample = true
        }

        let rms = sqrt(sumSq / Double(max(out.count, 1)))
        let rmsDbfs = Float(rms > 1e-6 ? 20.0 * log10(rms) : -96.0)
        return (out, rmsDbfs)
    }

    /// Fallback for Int16 input buffers (rare on iOS `AVAudioEngine`, supported cleanly).
    public func processInt16Mono(
        _ input: UnsafeBufferPointer<Int16>,
        inputSampleRate: Double
    ) -> (samples: [Int16], rmsDbfs: Float) {
        let floats = input.map { Float($0) / 32768.0 }
        return floats.withUnsafeBufferPointer { buf in
            processFloatMono(buf, inputSampleRate: inputSampleRate)
        }
    }
}
