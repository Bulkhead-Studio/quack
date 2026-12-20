// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

@preconcurrency import AVFoundation
import CoreImage
import os
import QuackKit
import SwiftUI
import UIKit

/// Opt-in 1 fps compact JPEG camera feeder for live multimodal Gemini Live questions.
/// Deduplicates static scenes via `VisionFrameGate` before `CIContext`/JPEG encoding,
/// supports instant fresh-frame refresh on new user questions, and tears down
/// `AVCaptureSession` immediately on stop (0% idle camera/battery cost).
final class QuackVisionCapture: NSObject, AVCaptureVideoDataOutputSampleBufferDelegate, @unchecked Sendable {
    private static let logger = Logger(subsystem: "org.projectquack.companion", category: "vision-capture")

    private let sessionQueue = DispatchQueue(label: "org.projectquack.vision.capture", qos: .userInitiated)
    private let ciContext = CIContext(options: [.useSoftwareRenderer: false])
    private let lock = NSLock()

    let session = AVCaptureSession()
    private var isConfigured = false
    private var isRunning = false
    private var frameGate = VisionFrameGate()
    private var onJPEGFrame: (@Sendable (Data) -> Void)?

    static func requestCameraPermission() async -> Bool {
        switch AVCaptureDevice.authorizationStatus(for: .video) {
        case .authorized:
            return true
        case .notDetermined:
            return await AVCaptureDevice.requestAccess(for: .video)
        default:
            return false
        }
    }

    func start(onJPEGFrame: @escaping @Sendable (Data) -> Void) {
        lock.lock()
        self.onJPEGFrame = onJPEGFrame
        if isRunning {
            lock.unlock()
            return
        }
        isRunning = true
        frameGate.reset()
        lock.unlock()

        sessionQueue.async { [weak self] in
            guard let self else { return }
            if !self.isConfigured {
                self.configureSession()
            }
            if !self.session.isRunning {
                self.session.startRunning()
            }
        }
    }

    /// Bypasses static-scene deduplication on the next eligible frame (e.g. user spoke a new prompt).
    func requestFreshFrame() {
        lock.lock()
        if isRunning {
            frameGate.requestFreshFrame()
        }
        lock.unlock()
    }

    func stop() {
        let stats: (sent: Int, skippedStatic: Int)? = {
            lock.lock()
            defer { lock.unlock() }
            guard isRunning else { return nil }
            let summary = (frameGate.sentCount, frameGate.skippedStaticCount)
            isRunning = false
            onJPEGFrame = nil
            frameGate.reset()
            return summary
        }()

        if let stats {
            Self.logger.info(
                "vision_capture_stop sent=\(stats.sent, privacy: .public) skipped_static=\(stats.skippedStatic, privacy: .public)"
            )
        }

        sessionQueue.async { [weak self] in
            guard let self else { return }
            if self.session.isRunning {
                self.session.stopRunning()
            }
        }
    }

    private func configureSession() {
        session.beginConfiguration()
        defer {
            session.commitConfiguration()
            isConfigured = true
        }
        session.sessionPreset = .vga640x480
        guard let device = AVCaptureDevice.default(.builtInWideAngleCamera, for: .video, position: .back),
              let input = try? AVCaptureDeviceInput(device: device),
              session.canAddInput(input) else {
            return
        }
        session.addInput(input)

        let output = AVCaptureVideoDataOutput()
        output.alwaysDiscardsLateVideoFrames = true
        output.videoSettings = [kCVPixelBufferPixelFormatTypeKey as String: kCVPixelFormatType_32BGRA]
        output.setSampleBufferDelegate(self, queue: sessionQueue)
        if session.canAddOutput(output) {
            session.addOutput(output)
        }
    }

    func captureOutput(
        _ output: AVCaptureOutput,
        didOutput sampleBuffer: CMSampleBuffer,
        from connection: AVCaptureConnection
    ) {
        let now = ProcessInfo.processInfo.systemUptime
        let precheck: (cb: (@Sendable (Data) -> Void)?, shouldSample: Bool) = {
            lock.lock()
            defer { lock.unlock() }
            guard isRunning, let cb = onJPEGFrame else { return (nil, false) }
            return (cb, frameGate.shouldSample(at: now))
        }()

        guard precheck.shouldSample, let cb = precheck.cb,
              let pixelBuffer = CMSampleBufferGetImageBuffer(sampleBuffer) else {
            return
        }

        let fingerprint: VisionFrameFingerprint? = {
            guard CVPixelBufferLockBaseAddress(pixelBuffer, .readOnly) == kCVReturnSuccess else {
                return nil
            }
            defer { CVPixelBufferUnlockBaseAddress(pixelBuffer, .readOnly) }
            guard let base = CVPixelBufferGetBaseAddress(pixelBuffer) else { return nil }
            return VisionFrameFingerprint.sampleBGRA(
                baseAddress: base,
                width: CVPixelBufferGetWidth(pixelBuffer),
                height: CVPixelBufferGetHeight(pixelBuffer),
                bytesPerRow: CVPixelBufferGetBytesPerRow(pixelBuffer)
            )
        }()

        let shouldEncode: Bool = {
            lock.lock()
            defer { lock.unlock() }
            guard isRunning else { return false }
            guard let fingerprint else {
                frameGate.recordFallbackSend(at: now)
                return true
            }
            if case .send = frameGate.evaluate(fingerprint, at: now) {
                return true
            }
            return false
        }()

        guard shouldEncode else { return }

        let ciImage = CIImage(cvPixelBuffer: pixelBuffer).oriented(.right)
        guard let cgImage = ciContext.createCGImage(ciImage, from: ciImage.extent) else {
            return
        }
        let uiImage = UIImage(cgImage: cgImage)
        guard let jpeg = uiImage.jpegData(compressionQuality: 0.58), jpeg.count <= 180 * 1024 else {
            return
        }
        cb(jpeg)
    }
}

/// Zero-overhead `AVCaptureVideoPreviewLayer` container for the active vision strip.
struct QuackCameraPreviewView: UIViewRepresentable {
    let session: AVCaptureSession

    final class PreviewHostView: UIView {
        override class var layerClass: AnyClass { AVCaptureVideoPreviewLayer.self }
        var previewLayer: AVCaptureVideoPreviewLayer { layer as! AVCaptureVideoPreviewLayer }
    }

    func makeUIView(context: Context) -> PreviewHostView {
        let view = PreviewHostView()
        view.previewLayer.videoGravity = .resizeAspectFill
        view.previewLayer.session = session
        return view
    }

    func updateUIView(_ uiView: PreviewHostView, context: Context) {
        if uiView.previewLayer.session !== session {
            uiView.previewLayer.session = session
        }
    }
}
