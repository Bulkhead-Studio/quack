// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import Foundation
import QuackKit
#if canImport(QuackAgentFFI)
import QuackAgentFFI
#endif

public enum RustVoiceBackendError: Error, LocalizedError, Sendable {
    case ffiUnavailable
    case initializationFailed
    case engineError(String)

    public var errorDescription: String? {
        switch self {
        case .ffiUnavailable:
            return "Quack Rust voice framework is not linked in this build. Run ./tools/build-ios-ffi.sh."
        case .initializationFailed:
            return "Unable to initialize the local Quack Rust voice engine."
        case .engineError(let msg):
            return msg
        }
    }
}

#if canImport(QuackAgentFFI)
private struct SendableFFIHandle: @unchecked Sendable {
    let raw: OpaquePointer
}

private final class CallbackBox: @unchecked Sendable {
    private let lock = NSLock()
    var eventHandler: (@Sendable (QuackVoiceEngineEvent) -> Void)?
    var audioHandler: (@Sendable ([Int16]) -> Void)?

    func emitEventJSON(_ raw: String) {
        lock.lock()
        let handler = eventHandler
        lock.unlock()
        if let event = QuackVoiceEngineEvent.decode(fromJSONString: raw) {
            handler?(event)
        }
    }

    func emitAudio(_ samples: [Int16]) {
        lock.lock()
        let handler = audioHandler
        lock.unlock()
        handler?(samples)
    }
}

private func rustEventTrampoline(_ cStr: UnsafePointer<CChar>?, _ userData: UnsafeMutableRawPointer?) {
    guard let cStr, let userData else { return }
    let box = Unmanaged<CallbackBox>.fromOpaque(userData).takeUnretainedValue()
    box.emitEventJSON(String(cString: cStr))
}

private func rustAudioTrampoline(
    _ samplesPtr: UnsafePointer<Int16>?,
    _ count: Int,
    _ userData: UnsafeMutableRawPointer?
) {
    guard let samplesPtr, count > 0, let userData else { return }
    let box = Unmanaged<CallbackBox>.fromOpaque(userData).takeUnretainedValue()
    let buffer = UnsafeBufferPointer(start: samplesPtr, count: count)
    box.emitAudio(Array(buffer))
}
#endif

/// Live Swift 6 adapter owning the local MIT Rust `quack-mobile-ffi` harness on iPhone.
final class RustMobileVoiceBackend: QuackVoiceBackendProtocol, @unchecked Sendable {
    private let queue = DispatchQueue(label: "org.projectquack.mobile-ffi", qos: .userInitiated)
    #if canImport(QuackAgentFFI)
    private let handle: SendableFFIHandle
    private let callbackBox: CallbackBox
    private let retainedUserData: UnsafeMutableRawPointer
    #endif

    init(
        dataDirURL: URL,
        unitId: String,
        friendlyName: String,
        uiLanguage: String = "en",
        spokenLanguages: [String] = ["en", "he", "ru"]
    ) throws {
        #if canImport(QuackAgentFFI)
        try FileManager.default.createDirectory(at: dataDirURL, withIntermediateDirectories: true)
        let box = CallbackBox()
        let retained = Unmanaged.passRetained(box).toOpaque()

        let cfgObj: [String: Any] = [
            "data_dir": dataDirURL.path,
            "unit_id": unitId,
            "friendly_name": friendlyName,
            "ui_language": uiLanguage,
            "spoken_languages": spokenLanguages,
        ]
        let cfgData = try JSONSerialization.data(withJSONObject: cfgObj)
        let cfgStr = String(decoding: cfgData, as: UTF8.self)
        guard let rawHandle = cfgStr.withCString({ ptr in
            quack_mobile_create(ptr, rustEventTrampoline, rustAudioTrampoline, retained)
        }) else {
            Unmanaged<CallbackBox>.fromOpaque(retained).release()
            throw RustVoiceBackendError.initializationFailed
        }
        self.handle = SendableFFIHandle(raw: rawHandle)
        self.callbackBox = box
        self.retainedUserData = retained
        #else
        throw RustVoiceBackendError.ffiUnavailable
        #endif
    }

    deinit {
        #if canImport(QuackAgentFFI)
        quack_mobile_destroy(handle.raw)
        Unmanaged<CallbackBox>.fromOpaque(retainedUserData).release()
        #endif
    }

    func setEventHandler(_ handler: @escaping @Sendable (QuackVoiceEngineEvent) -> Void) {
        #if canImport(QuackAgentFFI)
        callbackBox.eventHandler = handler
        #endif
    }

    func setAudioOutputHandler(_ handler: @escaping @Sendable ([Int16]) -> Void) {
        #if canImport(QuackAgentFFI)
        callbackBox.audioHandler = handler
        #endif
    }

    func startVoiceTurn(_ request: VoiceTurnStartRequest) async throws -> UInt64 {
        #if canImport(QuackAgentFFI)
        var payload: [String: Any] = [
            "api_key": request.apiKey,
            "trigger": request.trigger,
        ]
        if let model = request.model { payload["model"] = model }
        if let voice = request.voice { payload["voice"] = voice }
        if let initialText = request.initialText { payload["initial_text"] = initialText }
        let jsonData = try JSONSerialization.data(withJSONObject: payload)
        let jsonStr = String(decoding: jsonData, as: UTF8.self)

        return try await withCheckedThrowingContinuation { continuation in
            queue.async { [handle] in
                let rawOut = jsonStr.withCString { quack_mobile_start_voice_turn(handle.raw, $0) }
                let resp = Self.consumeString(rawOut)
                guard let data = resp.data(using: .utf8),
                      let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else {
                    continuation.resume(throwing: RustVoiceBackendError.engineError("Invalid start response."))
                    return
                }
                if (obj["ok"] as? Bool) == true, let tid = (obj["turn_id"] as? NSNumber)?.uint64Value {
                    continuation.resume(returning: tid)
                } else {
                    let msg = (obj["error"] as? String) ?? "Failed to start voice turn."
                    continuation.resume(throwing: RustVoiceBackendError.engineError(msg))
                }
            }
        }
        #else
        throw RustVoiceBackendError.ffiUnavailable
        #endif
    }

    func pushMicPCM16(_ samples: [Int16]) {
        #if canImport(QuackAgentFFI)
        guard !samples.isEmpty else { return }
        samples.withUnsafeBufferPointer { buf in
            guard let base = buf.baseAddress else { return }
            _ = quack_mobile_push_mic_pcm16(handle.raw, base, buf.count)
        }
        #endif
    }

    func pushVideoJPEG(_ jpegData: Data) -> Bool {
        #if canImport(QuackAgentFFI)
        guard !jpegData.isEmpty else { return false }
        return jpegData.withUnsafeBytes { rawBuf in
            guard let base = rawBuf.bindMemory(to: UInt8.self).baseAddress else { return false }
            return quack_mobile_push_video_jpeg(handle.raw, base, rawBuf.count) == 0
        }
        #else
        return false
        #endif
    }

    func commitAudio() {
        #if canImport(QuackAgentFFI)
        quack_mobile_commit_audio(handle.raw)
        #endif
    }

    func sendTextTurn(_ text: String) async throws {
        #if canImport(QuackAgentFFI)
        try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Void, Error>) in
            queue.async { [handle] in
                let rawOut = text.withCString { quack_mobile_send_text_turn(handle.raw, $0) }
                let resp = Self.consumeString(rawOut)
                if let data = resp.data(using: .utf8),
                   let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
                   (obj["ok"] as? Bool) == true {
                    continuation.resume()
                } else {
                    continuation.resume(throwing: RustVoiceBackendError.engineError(resp))
                }
            }
        }
        #else
        throw RustVoiceBackendError.ffiUnavailable
        #endif
    }

    func interrupt() {
        #if canImport(QuackAgentFFI)
        quack_mobile_interrupt(handle.raw)
        #endif
    }

    func stopVoiceTurn() {
        #if canImport(QuackAgentFFI)
        quack_mobile_stop_voice_turn(handle.raw)
        #endif
    }

    func setProximity(_ proximity: MobileProximityState) async {
        #if canImport(QuackAgentFFI)
        guard let data = try? JSONEncoder().encode(proximity) else { return }
        let jsonStr = String(decoding: data, as: UTF8.self)
        await withCheckedContinuation { (continuation: CheckedContinuation<Void, Never>) in
            queue.async { [handle] in
                let rawOut = jsonStr.withCString { quack_mobile_set_proximity(handle.raw, $0) }
                _ = Self.consumeString(rawOut)
                continuation.resume()
            }
        }
        #endif
    }

    func setDeviceClass(_ deviceClass: MobileDeviceClass) async {
        #if canImport(QuackAgentFFI)
        let rawValue = deviceClass.rawValue
        await withCheckedContinuation { (continuation: CheckedContinuation<Void, Never>) in
            queue.async { [handle] in
                let rawOut = rawValue.withCString { quack_mobile_set_device_class(handle.raw, $0) }
                _ = Self.consumeString(rawOut)
                continuation.resume()
            }
        }
        #endif
    }

    func setHomePeer(_ peer: HomePeerConnection?) async {
        #if canImport(QuackAgentFFI)
        let jsonStr: String?
        if let peer, let data = try? JSONEncoder().encode(peer) {
            jsonStr = String(decoding: data, as: UTF8.self)
        } else {
            jsonStr = nil
        }
        await withCheckedContinuation { (continuation: CheckedContinuation<Void, Never>) in
            queue.async { [handle] in
                let rawOut: UnsafeMutablePointer<CChar>?
                if let jsonStr {
                    rawOut = jsonStr.withCString { quack_mobile_set_home_peer(handle.raw, $0) }
                } else {
                    rawOut = quack_mobile_set_home_peer(handle.raw, nil)
                }
                _ = Self.consumeString(rawOut)
                continuation.resume()
            }
        }
        #endif
    }

    func arbitrateWake(
        peers: [HomePeerConnection],
        acousticRMSdBFS: Float?
    ) async -> WakeArbitrationOutcome {
        #if canImport(QuackAgentFFI)
        guard !peers.isEmpty, let data = try? JSONEncoder().encode(peers) else {
            return .proceedLocal
        }
        let jsonStr = String(decoding: data, as: UTF8.self)
        return await withCheckedContinuation { continuation in
            queue.async { [handle] in
                let rawOut = jsonStr.withCString { ptr in
                    quack_mobile_arbitrate_wake(
                        handle.raw,
                        ptr,
                        acousticRMSdBFS ?? -96.0,
                        acousticRMSdBFS == nil ? 0 : 1
                    )
                }
                let text = Self.consumeString(rawOut)
                if let outData = text.data(using: .utf8),
                   let parsed = try? JSONDecoder().decode(WakeArbitrationOutcome.self, from: outData) {
                    continuation.resume(returning: parsed)
                } else {
                    continuation.resume(returning: .proceedLocal)
                }
            }
        }
        #else
        return .proceedLocal
        #endif
    }

    func syncFromHome() async throws -> MobileSyncSnapshot {
        #if canImport(QuackAgentFFI)
        return try await withCheckedThrowingContinuation { continuation in
            queue.async { [handle] in
                let rawOut = quack_mobile_sync_from_home(handle.raw)
                let text = Self.consumeString(rawOut)
                guard let data = text.data(using: .utf8),
                      let envelope = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else {
                    continuation.resume(throwing: RustVoiceBackendError.engineError("Invalid sync response."))
                    return
                }
                if (envelope["ok"] as? Bool) == true,
                   let bundleObj = envelope["bundle"],
                   let bundleData = try? JSONSerialization.data(withJSONObject: bundleObj),
                   let snapshot = try? JSONDecoder().decode(MobileSyncSnapshot.self, from: bundleData) {
                    continuation.resume(returning: snapshot)
                } else {
                    let msg = (envelope["error"] as? String) ?? "Home sync failed."
                    continuation.resume(throwing: RustVoiceBackendError.engineError(msg))
                }
            }
        }
        #else
        throw RustVoiceBackendError.ffiUnavailable
        #endif
    }

    func recentTracesJSON(limit: Int) async -> String {
        #if canImport(QuackAgentFFI)
        return await withCheckedContinuation { continuation in
            queue.async { [handle] in
                let rawOut = quack_mobile_recent_traces(handle.raw, UInt32(max(1, min(limit, 50))))
                continuation.resume(returning: Self.consumeString(rawOut))
            }
        }
        #else
        return "[]"
        #endif
    }

    #if canImport(QuackAgentFFI)
    private static func consumeString(_ ptr: UnsafeMutablePointer<CChar>?) -> String {
        guard let ptr else { return "" }
        defer { quack_mobile_string_free(ptr) }
        return String(cString: ptr)
    }
    #endif
}
