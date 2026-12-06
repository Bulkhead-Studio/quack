// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

import AVFoundation
import QuackKit
import SwiftUI
import UIKit

/// Google-Nest-style zero-QR pairing sheet using Quack's 6-digit tap-to-approve protocol.
struct PairingSheetView: View {
    @Environment(\.quackPalette) private var palette
    @Environment(\.quackStill) private var isStill

    @Bindable var coordinator: FlockCoordinator
    let unit: DiscoveredUnit
    var demoAwaitingCode: Bool = false
    let onPaired: (SavedUnit) -> Void
    let onCancel: () -> Void

    @State private var controller: TapPairingController

    init(
        coordinator: FlockCoordinator,
        unit: DiscoveredUnit,
        demoAwaitingCode: Bool = false,
        onPaired: @escaping (SavedUnit) -> Void,
        onCancel: @escaping () -> Void
    ) {
        self.coordinator = coordinator
        self.unit = unit
        self.demoAwaitingCode = demoAwaitingCode
        self.onPaired = onPaired
        self.onCancel = onCancel
        _controller = State(initialValue: TapPairingController(apiClient: coordinator.apiClient))
    }

    var body: some View {
        NavigationStack {
            ZStack {
                palette.screenBg.color.ignoresSafeArea()

                ScrollView {
                    VStack(spacing: 18) {
                        headerCard

                        mainPhaseCard

                        QuackBentoCard(role: .panelAlt, padding: 14) {
                            VStack(alignment: .leading, spacing: 6) {
                                QuackSectionEyebrow(title: "Local & Private")
                                bullet("Stored as a 256-bit local token in iPhone Keychain")
                                bullet("Configures display language and timezone automatically")
                                bullet("Zero cloud account or QR glare required")
                            }
                        }
                    }
                    .padding(.horizontal, 18)
                    .padding(.top, 12)
                    .padding(.bottom, 24)
                }
            }
            .navigationTitle("Pair \(unit.displayName)")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") {
                        controller.cancel()
                        onCancel()
                    }
                    .foregroundStyle(palette.inkWhite.color)
                }
            }
        }
        .presentationDetents([.large])
        .presentationCornerRadius(QuackTokens.Radii.screen)
        .onAppear {
            if demoAwaitingCode {
                controller.injectDemoAwaitingApproval(code: "482 917", remainingSeconds: 108)
            } else {
                startRequest()
            }
        }
        .onDisappear {
            controller.cancel()
        }
        .onChange(of: controller.phase) { _, newPhase in
            if case .approved(let saved) = newPhase {
                onPaired(saved)
            }
        }
    }

    private var headerCard: some View {
        HStack(spacing: 12) {
            ZStack {
                RoundedRectangle(cornerRadius: QuackTokens.Radii.track, style: .continuous)
                    .fill(palette.butter.color)
                    .frame(width: 42, height: 42)
                QuackMonolithMark()
                    .fill(palette.butterInk.color)
                    .frame(width: 24, height: 24)
            }

            VStack(alignment: .leading, spacing: 2) {
                Text(unit.displayName)
                    .font(QuackFont.headline())
                    .foregroundStyle(palette.inkWhite.color)
                HStack(spacing: 6) {
                    if let version = unit.firmwareVersion {
                        Text("v\(version)")
                            .font(QuackFont.tabular(12, bold: true))
                            .foregroundStyle(palette.idleInk.color)
                        Text("·")
                            .foregroundStyle(palette.idleInk.color)
                    }
                    Text("Same Wi-Fi · Tap to Approve")
                        .font(QuackFont.caption())
                        .foregroundStyle(palette.idleInk.color)
                }
            }

            Spacer()
        }
    }

    @ViewBuilder
    private var mainPhaseCard: some View {
        switch controller.phase {
        case .idle, .requesting:
            QuackBentoCard(role: .panel, padding: 24) {
                VStack(spacing: 14) {
                    ProgressView()
                        .controlSize(.large)
                        .tint(palette.butter.color)
                    Text("Waking \(unit.displayName)…")
                        .font(QuackFont.headline())
                    Text("Sending a local pairing request over Wi-Fi.")
                        .font(QuackFont.subheadline())
                        .foregroundStyle(palette.idleInk.color)
                }
                .frame(maxWidth: .infinity)
            }

        case .awaitingApproval(let code, _):
            let groups = PairRequestResponse(requestId: "", verificationCode: code, pollToken: "", expiresAt: 0).splitFlapGroups
            let progress = min(1.0, max(0.0, Double(controller.remainingSeconds) / 120.0))

            QuackBentoCard(role: .panel, padding: 20) {
                VStack(spacing: 14) {
                    QuackSectionEyebrow(title: "Check \(unit.displayName)'s Screen", color: palette.panelAccent.color)

                    Text("Match this code & tap Approve")
                        .font(QuackFont.title())
                        .multilineTextAlignment(.center)
                        .fixedSize(horizontal: false, vertical: true)

                    QuackSplitFlapCode(leftGroup: groups.0, rightGroup: groups.1)
                        .padding(.vertical, 4)

                    HStack {
                        Text("Waiting for approval on display")
                            .font(QuackFont.caption())
                            .foregroundStyle(palette.idleInk.color)
                        Spacer()
                        Text(formatCountdown(controller.remainingSeconds))
                            .font(QuackFont.tabular(13, bold: true))
                            .foregroundStyle(palette.inkWhite.color)
                    }

                    GeometryReader { geo in
                        ZStack(alignment: .leading) {
                            RoundedRectangle(cornerRadius: QuackTokens.Radii.thumb, style: .continuous)
                                .fill(palette.trackBg.color)
                            RoundedRectangle(cornerRadius: QuackTokens.Radii.thumb, style: .continuous)
                                .fill(palette.butter.color)
                                .frame(width: geo.size.width * progress)
                        }
                    }
                    .frame(height: 6)
                }
            }

        case .approved(let saved):
            QuackBentoCard(role: .butter, padding: 22) {
                VStack(spacing: 10) {
                    Image(systemName: "checkmark.circle.fill")
                        .font(.system(size: 36, weight: .semibold))
                    Text("\(saved.friendlyName) Paired")
                        .font(QuackFont.title())
                }
                .frame(maxWidth: .infinity)
            }

        case .denied:
            failureCard(
                title: "Pairing Declined",
                message: "The pairing request was declined on \(unit.displayName)."
            )

        case .expired:
            failureCard(
                title: "Code Expired",
                message: "The 6-digit verification code timed out before it was approved."
            )

        case .failed(let message):
            failureCard(
                title: "Couldn't Pair",
                message: message
            )
        }
    }

    private func failureCard(title: String, message: String) -> some View {
        QuackBentoCard(role: .panel, padding: 20) {
            VStack(alignment: .leading, spacing: 12) {
                Text(title)
                    .font(QuackFont.headline())
                    .foregroundStyle(QuackTokens.Semantic.danger.color)
                Text(message)
                    .font(QuackFont.subheadline())
                    .foregroundStyle(palette.idleInk.color)
                QuackActionButton(title: "Try Again", systemImage: "arrow.clockwise", tone: .butter, fullWidth: true) {
                    startRequest()
                }
            }
        }
    }

    private func bullet(_ text: String) -> some View {
        HStack(alignment: .top, spacing: 8) {
            Text("·")
                .font(QuackFont.headline())
                .foregroundStyle(palette.butter.color)
            Text(text)
                .font(QuackFont.caption())
                .foregroundStyle(palette.idleInk.color)
        }
    }

    private func startRequest() {
        controller.startPairing(
            unit: unit,
            deviceName: UIDevice.current.name,
            unitStore: coordinator.unitStore
        )
    }

    private func formatCountdown(_ seconds: Int) -> String {
        let clamped = max(0, seconds)
        let mins = clamped / 60
        let secs = clamped % 60
        return String(format: "%02d:%02d", mins, secs)
    }
}

// MARK: - Secondary Fallback: Add Remote / Tailscale Unit

struct AddRemoteUnitSheet: View {
    @Environment(\.quackPalette) private var palette
    @Bindable var coordinator: FlockCoordinator
    let onAddedWithToken: (SavedUnit) -> Void
    let onNeedsPairing: (DiscoveredUnit) -> Void
    let onDismiss: () -> Void

    @State private var friendlyName = ""
    @State private var urlString = ""
    @State private var bearerToken = ""
    @State private var homeGroup: HomeGroup = .linkedHome
    @State private var errorMessage: String?

    var body: some View {
        NavigationStack {
            ZStack {
                palette.screenBg.color.ignoresSafeArea()
                Form {
                    Section {
                        TextField("Display Name (e.g. Parents Kitchen)", text: $friendlyName)
                        TextField("https://quack.example", text: $urlString)
                            .keyboardType(.URL)
                            .textInputAutocapitalization(.never)
                            .autocorrectionDisabled()
                        Picker("Group", selection: $homeGroup) {
                            Text("My Home").tag(HomeGroup.myHome)
                            Text("Linked Homes").tag(HomeGroup.linkedHome)
                        }
                        .pickerStyle(.segmented)
                    } header: {
                        Text("Remote / Tailscale Display")
                    } footer: {
                        Text("Remote displays require HTTPS (for example Tailscale Serve/Funnel). Leave Session Token blank to pair via 6-digit code.")
                    }
                    .listRowBackground(palette.panel.color)

                    Section {
                        SecureField("Optional Bearer Token", text: $bearerToken)
                            .textInputAutocapitalization(.never)
                            .autocorrectionDisabled()
                    } header: {
                        Text("Session Token")
                    }
                    .listRowBackground(palette.panel.color)

                    if let errorMessage {
                        Section {
                            Text(errorMessage)
                                .foregroundStyle(QuackTokens.Semantic.danger.color)
                        }
                        .listRowBackground(palette.panel.color)
                    }
                }
                .scrollContentBackground(.hidden)
            }
            .navigationTitle("Add Remote Unit")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel", action: onDismiss)
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button(bearerToken.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ? "Pair" : "Save", action: save)
                }
            }
        }
        .presentationDetents([.medium, .large])
        .presentationCornerRadius(QuackTokens.Radii.screen)
    }

    private func save() {
        guard let sanitizedURL = UnitStore.sanitizeRemoteURL(urlString) else {
            errorMessage = "Enter a valid https:// display address without query parameters or embedded credentials."
            return
        }
        let cleanToken = bearerToken.trimmingCharacters(in: .whitespacesAndNewlines)
        let cleanName = friendlyName.trimmingCharacters(in: .whitespacesAndNewlines)

        if cleanToken.isEmpty {
            let target = DiscoveredUnit(
                id: "remote-\(UUID().uuidString.lowercased())",
                serviceName: "",
                friendlyName: cleanName.isEmpty ? (sanitizedURL.host ?? "Remote Quack") : cleanName,
                explicitBaseURL: sanitizedURL,
                preferredHomeGroup: homeGroup
            )
            onNeedsPairing(target)
            return
        }

        do {
            let saved = try coordinator.unitStore.addRemoteUnit(
                friendlyName: cleanName,
                remoteURL: sanitizedURL,
                bearerToken: cleanToken,
                homeGroup: homeGroup
            )
            onAddedWithToken(saved)
        } catch {
            errorMessage = error.localizedDescription
        }
    }
}

// MARK: - Secondary Fallback: Optional QR Scanner

struct QRPairingFallbackSheet: View {
    @Environment(\.quackPalette) private var palette
    @Bindable var coordinator: FlockCoordinator
    let onPaired: (SavedUnit) -> Void
    let onCancel: () -> Void

    @State private var authStatus = AVCaptureDevice.authorizationStatus(for: .video)
    @State private var isClaiming = false
    @State private var isDismissed = false
    @State private var errorMessage: String?
    @State private var claimTask: Task<Void, Never>?

    var body: some View {
        NavigationStack {
            ZStack {
                palette.screenBg.color.ignoresSafeArea()

                switch authStatus {
                case .authorized:
                    QRScannerPreview { raw in
                        handleScan(raw)
                    }
                    .ignoresSafeArea()

                    VStack {
                        Spacer()
                        RoundedRectangle(cornerRadius: QuackTokens.Radii.card, style: .continuous)
                            .strokeBorder(palette.butter.color, lineWidth: 2.5)
                            .frame(width: 230, height: 230)
                        Spacer()
                        QuackBentoCard(role: .panel, padding: 14) {
                            if isClaiming {
                                HStack(spacing: 10) {
                                    ProgressView().tint(palette.butter.color)
                                    Text("Pairing with display…").font(QuackFont.body())
                                }
                            } else if let errorMessage {
                                Text(errorMessage)
                                    .font(QuackFont.caption())
                                    .foregroundStyle(QuackTokens.Semantic.danger.color)
                            } else {
                                Text("Tip: automatic Wi-Fi discovery works without scanning QR codes.")
                                    .font(QuackFont.caption())
                                    .foregroundStyle(palette.idleInk.color)
                            }
                        }
                        .padding(18)
                    }

                case .notDetermined:
                    ProgressView()
                        .tint(palette.butter.color)
                        .task {
                            let ok = await AVCaptureDevice.requestAccess(for: .video)
                            authStatus = ok ? .authorized : .denied
                        }

                default:
                    QuackBentoCard(role: .panel, padding: 22) {
                        VStack(spacing: 12) {
                            Image(systemName: "camera.fill")
                                .font(.title)
                                .foregroundStyle(palette.butter.color)
                            Text("Camera Permission Needed")
                                .font(QuackFont.headline())
                            Text("Or close this sheet and pair directly over Wi-Fi with a 6-digit code.")
                                .font(QuackFont.subheadline())
                                .foregroundStyle(palette.idleInk.color)
                                .multilineTextAlignment(.center)
                            QuackActionButton(title: "Open Settings", tone: .butter) {
                                if let url = URL(string: UIApplication.openSettingsURLString) {
                                    UIApplication.shared.open(url)
                                }
                            }
                        }
                        .frame(maxWidth: .infinity)
                    }
                    .padding(20)
                }
            }
            .navigationTitle("Scan Pairing QR")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") {
                        isDismissed = true
                        claimTask?.cancel()
                        claimTask = nil
                        onCancel()
                    }
                }
            }
            .onDisappear {
                isDismissed = true
                claimTask?.cancel()
                claimTask = nil
            }
        }
    }

    private func handleScan(_ raw: String) {
        guard !isDismissed, !isClaiming else { return }
        isClaiming = true
        errorMessage = nil
        let helper = TapPairingController(apiClient: coordinator.apiClient)
        claimTask?.cancel()
        claimTask = Task {
            do {
                let unit = try await helper.claimQRCode(
                    rawPayload: raw,
                    deviceName: UIDevice.current.name,
                    unitStore: coordinator.unitStore
                )
                guard !Task.isCancelled, !isDismissed else { return }
                claimTask = nil
                onPaired(unit)
            } catch is CancellationError {
                isClaiming = false
                claimTask = nil
            } catch {
                guard !Task.isCancelled, !isDismissed else { return }
                isClaiming = false
                claimTask = nil
                errorMessage = error.localizedDescription
            }
        }
    }
}

private struct QRScannerPreview: UIViewRepresentable {
    let onCodeScanned: @MainActor @Sendable (String) -> Void

    func makeCoordinator() -> Coordinator { Coordinator(onCodeScanned: onCodeScanned) }

    func makeUIView(context: Context) -> CameraView {
        let v = CameraView()
        context.coordinator.start(in: v)
        return v
    }

    func updateUIView(_ uiView: CameraView, context: Context) {}

    static func dismantleUIView(_ uiView: CameraView, coordinator: Coordinator) {
        coordinator.stop()
    }

    final class CameraView: UIView {
        override class var layerClass: AnyClass { AVCaptureVideoPreviewLayer.self }
        var previewLayer: AVCaptureVideoPreviewLayer { layer as! AVCaptureVideoPreviewLayer }
    }

    final class Coordinator: NSObject, AVCaptureMetadataOutputObjectsDelegate, @unchecked Sendable {
        private let onCodeScanned: @MainActor @Sendable (String) -> Void
        private let queue = DispatchQueue(label: "org.projectquack.companion.qr")
        private var session: AVCaptureSession?
        private var lastCode: String?
        private var lastTime: Date = .distantPast

        init(onCodeScanned: @escaping @MainActor @Sendable (String) -> Void) {
            self.onCodeScanned = onCodeScanned
        }

        @MainActor
        func start(in view: CameraView) {
            let s = AVCaptureSession()
            view.previewLayer.session = s
            view.previewLayer.videoGravity = .resizeAspectFill
            self.session = s
            queue.async { [weak self] in
                guard let self, let active = self.session,
                      let dev = AVCaptureDevice.default(for: .video),
                      let input = try? AVCaptureDeviceInput(device: dev),
                      active.canAddInput(input) else { return }
                active.beginConfiguration()
                active.addInput(input)
                let output = AVCaptureMetadataOutput()
                if active.canAddOutput(output) {
                    active.addOutput(output)
                    output.setMetadataObjectsDelegate(self, queue: .main)
                    output.metadataObjectTypes = [.qr]
                }
                active.commitConfiguration()
                active.startRunning()
            }
        }

        @MainActor
        func stop() {
            queue.async { [weak self] in
                let active = self?.session
                self?.session = nil
                active?.stopRunning()
            }
        }

        func metadataOutput(_ output: AVCaptureMetadataOutput, didOutput objects: [AVMetadataObject], from connection: AVCaptureConnection) {
            guard let readable = objects.first as? AVMetadataMachineReadableCodeObject,
                  let value = readable.stringValue, !value.isEmpty else { return }
            let now = Date()
            if value == lastCode && now.timeIntervalSince(lastTime) < 2.0 { return }
            lastCode = value
            lastTime = now
            Task { @MainActor in onCodeScanned(value) }
        }
    }
}
