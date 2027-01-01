// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import AVFoundation
import QuackKit
import SwiftUI
import UIKit

/// Match the two code groups on this iPhone and the selected display.
struct PairingSheetView: View {
    @Environment(\.quackPalette) private var palette
    @Environment(\.quackStill) private var isStill

    @Bindable var coordinator: FlockCoordinator
    let unit: DiscoveredUnit
    var demoAwaitingCode: Bool = false
    let onPaired: (SavedUnit) -> Void
    let onCancel: () -> Void

    @State private var name = ""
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
        _name = State(initialValue: coordinator.unitStore.memberDeviceName)
        _controller = State(initialValue: TapPairingController(apiClient: coordinator.apiClient))
    }

    var body: some View {
        NavigationStack {
            ZStack {
                palette.screenBg.color.ignoresSafeArea()

                ScrollView {
                    VStack(spacing: 18) {
                        mainPhaseCard
                        if case .awaitingApproval = controller.phase {
                            DisclosureGroup {
                                TextField("Your name (optional)", text: $name)
                                    .textContentType(.name)
                                    .textFieldStyle(.roundedBorder)
                                    .accessibilityLabel("Your name")
                            } label: {
                                Text("Your name on this display")
                                    .frame(maxWidth: .infinity, minHeight: 44, alignment: .leading)
                                    .contentShape(Rectangle())
                            }
                            .font(QuackFont.body())
                            .tint(palette.panelAccent.color)
                            QuackActionButton(title: "Cancel pairing", tone: .panel, fullWidth: true) {
                                controller.cancel()
                                onCancel()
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
                let edited = name.trimmingCharacters(in: .whitespacesAndNewlines)
                if !edited.isEmpty, edited != coordinator.unitStore.memberDeviceName {
                    Task { await coordinator.saveMemberName(edited) }
                }
                onPaired(saved)
            }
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
                        .tint(palette.warmAccent.color)
                    Text("Waking \(unit.displayName)…")
                        .font(QuackFont.headline())
                    Text("Keep both screens in view.")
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
                    QuackIconBadge(systemImage: "display", size: 56)
                    Text("Check both screens")
                        .font(QuackFont.title())
                        .multilineTextAlignment(.center)
                    Text("Match the six digits on \(unit.displayName), then tap Approve on the display.")
                        .font(QuackFont.body())
                        .foregroundStyle(palette.idleInk.color)
                        .multilineTextAlignment(.center)
                        .fixedSize(horizontal: false, vertical: true)

                    QuackSplitFlapCode(leftGroup: groups.0, rightGroup: groups.1)
                        .padding(.vertical, 4)

                    ViewThatFits(in: .horizontal) {
                        HStack {
                            Text("Waiting for approval")
                            Spacer(minLength: 8)
                            Text(formatCountdown(controller.remainingSeconds)).monospacedDigit()
                        }
                        .fixedSize(horizontal: true, vertical: false)
                        VStack {
                            Text("Waiting for approval")
                            Text(formatCountdown(controller.remainingSeconds)).monospacedDigit()
                        }
                    }
                    .font(QuackFont.subheadline())
                    .foregroundStyle(palette.inkWhite.color)
                    .accessibilityElement(children: .combine)

                    GeometryReader { geo in
                        ZStack(alignment: .leading) {
                            RoundedRectangle(cornerRadius: QuackTokens.Radii.thumb, style: .continuous)
                                .fill(palette.trackBg.color)
                            RoundedRectangle(cornerRadius: QuackTokens.Radii.thumb, style: .continuous)
                                .fill(palette.warmAccent.color)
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
                title: "Pairing declined",
                message: "The pairing request was declined on \(unit.displayName)."
            )

        case .expired:
            failureCard(
                title: "That code has expired",
                message: "\(unit.displayName) is still selected. Request a new code when you’re near the display."
            )

        case .failed(let message):
            failureCard(
                title: "Couldn’t pair with \(unit.displayName)",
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
                QuackDestinationRow(title: unit.displayName, systemImage: "display", showChevron: false)
                QuackActionButton(title: "Request new code", systemImage: "arrow.clockwise", tone: .butter, fullWidth: true) {
                    startRequest()
                }
                QuackActionButton(title: "Choose another display", tone: .panel, fullWidth: true) {
                    controller.cancel()
                    onCancel()
                }
            }
        }
    }

    private func startRequest() {
        if demoAwaitingCode {
            controller.injectDemoAwaitingApproval()
            return
        }
        controller.startPairing(
            unit: unit,
            deviceName: coordinator.unitStore.memberDeviceName,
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
    @State private var selectedHomeId: String = ""
    @State private var attachToUnitId: String = ""
    @State private var useExistingDisplay = false
    @State private var useToken = false
    @State private var errorMessage: String?

    var body: some View {
        NavigationStack {
            ZStack {
                palette.screenBg.color.ignoresSafeArea()
                Form {
                    if !coordinator.unitStore.savedUnits.isEmpty {
                        Section {
                            Picker("Destination", selection: $useExistingDisplay) {
                                Text("New display").tag(false)
                                Text("Existing room").tag(true)
                            }
                            .pickerStyle(.segmented)
                            if useExistingDisplay {
                                Picker("Room", selection: $attachToUnitId) {
                                    Text("Choose a room").tag("")
                                    ForEach(coordinator.unitStore.savedUnits) { saved in
                                        Text("\(saved.friendlyName) · \(coordinator.unitStore.home(for: saved).name)").tag(saved.id)
                                    }
                                }
                            }
                        } header: {
                            Label("Connect over HTTPS", systemImage: "network")
                        } footer: {
                            Text("Choose an existing room to add remote access without creating a duplicate.")
                        }
                        .listRowBackground(palette.panel.color)
                    }

                    Section {
                        if !useExistingDisplay {
                            TextField("Display name", text: $friendlyName)
                            Picker("Home", selection: $selectedHomeId) {
                                ForEach(coordinator.unitStore.homes) { home in
                                    Text(home.name).tag(home.id)
                                }
                            }
                        }
                        TextField("https://display.example", text: $urlString)
                            .accessibilityLabel("Display address")
                            .keyboardType(.URL)
                            .textInputAutocapitalization(.never)
                            .autocorrectionDisabled()
                    } header: {
                        Text("Display address")
                    }
                    .listRowBackground(palette.panel.color)

                    if !useExistingDisplay {
                        Section {
                            Toggle("Use a session token", isOn: $useToken)
                            if useToken {
                                SecureField("Session token", text: $bearerToken)
                                    .textInputAutocapitalization(.never)
                                    .autocorrectionDisabled()
                            }
                        } footer: {
                            Text("You can pair using a six-digit code from your display.")
                        }
                        .listRowBackground(palette.panel.color)
                    }

                    Section {
                        QuackActionButton(
                            title: actionLabel, tone: .butter, fullWidth: true,
                            isDisabled: urlString.isEmpty || (useExistingDisplay && attachToUnitId.isEmpty)
                                || (useToken && bearerToken.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty),
                            action: save
                        )
                    }
                    .listRowBackground(Color.clear)
                    .listRowInsets(EdgeInsets())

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
            .navigationTitle("Remote display")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel", action: onDismiss)
                }
            }
            .onChange(of: useToken) { _, enabled in
                if !enabled { bearerToken = "" }
            }
            .onChange(of: useExistingDisplay) { _, _ in
                attachToUnitId = ""
                useToken = false
                bearerToken = ""
                errorMessage = nil
            }
        }
        .presentationDetents([.large])
        .presentationCornerRadius(QuackTokens.Radii.screen)
        .onAppear {
            if selectedHomeId.isEmpty {
                selectedHomeId = coordinator.activeHome.id
            }
        }
    }

    private var actionLabel: String {
        if useExistingDisplay {
            if let room = coordinator.unitStore.savedUnits.first(where: { $0.id == attachToUnitId }) {
                return "Add remote access to \(room.friendlyName)"
            }
            return "Add remote access"
        }
        return useToken ? "Save remote display" : "Pair with a code"
    }

    private func save() {
        guard let sanitizedURL = UnitStore.sanitizeRemoteURL(urlString) else {
            errorMessage = "Enter a valid https:// address without query parameters."
            return
        }
        if useExistingDisplay {
            guard !attachToUnitId.isEmpty else { return }
            do {
                try coordinator.unitStore.attachRemoteRoute(to: attachToUnitId, remoteURL: sanitizedURL)
                if let updated = coordinator.unitStore.savedUnits.first(where: { $0.id == attachToUnitId }) {
                    coordinator.statusNotice = "Attached route to \(updated.friendlyName)."
                    onAddedWithToken(updated)
                } else {
                    onDismiss()
                }
            } catch {
                errorMessage = error.localizedDescription
            }
            return
        }
        let cleanToken = useToken ? bearerToken.trimmingCharacters(in: .whitespacesAndNewlines) : ""
        let cleanName = friendlyName.trimmingCharacters(in: .whitespacesAndNewlines)

        let resolvedHomeId = selectedHomeId.isEmpty ? coordinator.activeHome.id : selectedHomeId
        let resolvedGroup: HomeGroup = resolvedHomeId == QuackHome.legacyLinkedHomeId ? .linkedHome : .myHome

        if cleanToken.isEmpty {
            let target = DiscoveredUnit(
                id: "remote-\(UUID().uuidString.lowercased())",
                serviceName: "",
                friendlyName: cleanName.isEmpty ? (sanitizedURL.host ?? "Remote Quack") : cleanName,
                explicitBaseURL: sanitizedURL,
                preferredHomeGroup: resolvedGroup,
                preferredHomeId: resolvedHomeId
            )
            onNeedsPairing(target)
            return
        }

        do {
            let saved = try coordinator.unitStore.addRemoteUnit(
                friendlyName: cleanName,
                remoteURL: sanitizedURL,
                bearerToken: cleanToken,
                homeGroup: resolvedGroup,
                homeId: resolvedHomeId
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

    @Environment(\.scenePhase) private var scenePhase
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
                            .strokeBorder(palette.warmAccent.color, lineWidth: 2.5)
                            .frame(width: 230, height: 230)
                        Spacer()
                        QuackBentoCard(role: .panel, padding: 14) {
                            if isClaiming {
                                HStack(spacing: 10) {
                                    ProgressView().tint(palette.warmAccent.color)
                                    Text("Pairing with display…").font(QuackFont.body())
                                }
                            } else if let errorMessage {
                                Text(errorMessage)
                                    .font(QuackFont.caption())
                                    .foregroundStyle(QuackTokens.Semantic.danger.color)
                            } else {
                                Text("Scan the QR from Pair a phone on your display.")
                                    .font(QuackFont.caption())
                                    .foregroundStyle(palette.idleInk.color)
                            }
                        }
                        .padding(18)
                    }

                case .notDetermined:
                    ProgressView()
                        .tint(palette.warmAccent.color)
                        .task {
                            let ok = await AVCaptureDevice.requestAccess(for: .video)
                            authStatus = ok ? .authorized : .denied
                        }

                default:
                    QuackBentoCard(role: .panel, padding: 22) {
                        VStack(spacing: 12) {
                            Image(systemName: "camera.fill")
                                .font(.title)
                                .foregroundStyle(palette.warmAccent.color)
                            Text("Camera access is off")
                                .font(QuackFont.headline())
                            Text("Pair on the same Wi-Fi without opening the camera.")
                                .font(QuackFont.subheadline())
                                .foregroundStyle(palette.idleInk.color)
                                .multilineTextAlignment(.center)
                            QuackActionButton(title: "Find nearby displays", systemImage: "wifi", tone: .butter, fullWidth: true) {
                                if !coordinator.isDemoMode { coordinator.discovery.refresh() }
                                onCancel()
                            }
                            QuackActionButton(title: "Open camera settings", tone: .panel, fullWidth: true) {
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
            .navigationTitle("Scan pairing QR")
            .onChange(of: scenePhase) { _, phase in
                if phase == .active { authStatus = AVCaptureDevice.authorizationStatus(for: .video) }
            }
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
                    deviceName: coordinator.unitStore.memberDeviceName,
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
