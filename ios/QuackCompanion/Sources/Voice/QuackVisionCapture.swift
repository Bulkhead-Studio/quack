// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

@preconcurrency import AVFoundation
import CoreImage
import SwiftUI
import UIKit

/// Opt-in 1 fps compact JPEG camera feeder for live multimodal Gemini Live questions.
/// Tears down `AVCaptureSession` immediately on stop (0% idle camera/battery cost).
final class QuackVisionCapture: NSObject, AVCaptureVideoDataOutputSampleBufferDelegate, @unchecked Sendable {
    private let sessionQueue = DispatchQueue(label: "org.projectquack.vision.capture", qos: .userInitiated)
    private let ciContext = CIContext(options: [.useSoftwareRenderer: false])
    private let lock = NSLock()

    let session = AVCaptureSession()
    private var isConfigured = false
    private var isRunning = false
    private var lastFrameTime: CFAbsoluteTime = 0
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
        lastFrameTime = 0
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

    func stop() {
        lock.lock()
        isRunning = false
        onJPEGFrame = nil
        lock.unlock()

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
        let now = CFAbsoluteTimeGetCurrent()
        lock.lock()
        let active = isRunning
        let cb = onJPEGFrame
        let elapsed = now - lastFrameTime
        if active && elapsed >= 1.0 {
            lastFrameTime = now
        }
        lock.unlock()

        guard active, let cb, elapsed >= 1.0,
              let pixelBuffer = CMSampleBufferGetImageBuffer(sampleBuffer) else {
            return
        }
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
