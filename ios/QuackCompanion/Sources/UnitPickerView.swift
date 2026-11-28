// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

import AVFoundation
import SwiftUI
import UIKit

@MainActor
struct UnitPickerView: View {
    @ObservedObject var unitStore: UnitStore
    @ObservedObject var discovery: BonjourDiscovery

    @State private var showQRScanner = false
    @State private var showAddRemote = false
    @State private var errorMessage: String?

    var body: some View {
        NavigationStack {
            ZStack {
                QuackTheme.background
                    .ignoresSafeArea()

                ScrollView {
                    VStack(alignment: .leading, spacing: 24) {
                        headerSection
                        qrPairBanner
                        myHomeSection
                        if !linkedHomeUnits.isEmpty {
                            linkedHomesSection
                        }
                        remoteActionsSection
                    }
                    .padding(.horizontal, 20)
                    .padding(.vertical, 24)
                }
            }
            .toolbarColorScheme(.dark, for: .navigationBar)
            .toolbar {
                ToolbarItem(placement: .topBarTrailing) {
                    Button {
                        discovery.refresh()
                    } label: {
                        Image(systemName: "arrow.clockwise")
                            .foregroundStyle(QuackTheme.gold)
                    }
                    .accessibilityLabel("Refresh nearby displays")
                }
            }
        }
        .sheet(isPresented: $showQRScanner) {
            QRPairingScannerSheet(unitStore: unitStore) {
                showQRScanner = false
            }
        }
        .sheet(isPresented: $showAddRemote) {
            AddRemoteUnitSheet(unitStore: unitStore) {
                showAddRemote = false
            }
        }
        .alert("Unable to Connect", isPresented: Binding(
            get: { errorMessage != nil },
            set: { if !$0 { errorMessage = nil } }
        )) {
            Button("OK", role: .cancel) { errorMessage = nil }
        } message: {
            Text(errorMessage ?? "")
        }
        .onAppear {
            discovery.start()
        }
        .onChange(of: discovery.discoveredUnits) { _, units in
            unitStore.refreshDiscoveredMatch(units)
        }
    }

    private var headerSection: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 10) {
                Circle()
                    .fill(QuackTheme.gold)
                    .frame(width: 10, height: 10)
                Text("QUACK COMPANION")
                    .font(.caption.weight(.semibold))
                    .tracking(1.6)
                    .foregroundStyle(QuackTheme.gold)
            }

            Text("Choose Your Display")
                .font(.largeTitle.bold())
                .foregroundStyle(QuackTheme.foreground)

            Text("Select a Quack unit on your home Wi-Fi or scan its pairing QR code.")
                .font(.subheadline)
                .foregroundStyle(QuackTheme.mutedForeground)
        }
    }

    private var qrPairBanner: some View {
        Button {
            showQRScanner = true
        } label: {
            HStack(spacing: 16) {
                ZStack {
                    RoundedRectangle(cornerRadius: 12, style: .continuous)
                        .fill(QuackTheme.gold.opacity(0.16))
                        .frame(width: 48, height: 48)
                    Image(systemName: "qrcode.viewfinder")
                        .font(.title2.weight(.medium))
                        .foregroundStyle(QuackTheme.gold)
                }

                VStack(alignment: .leading, spacing: 4) {
                    Text("Pair with QR Code")
                        .font(.headline)
                        .foregroundStyle(QuackTheme.foreground)
                    Text("Open Settings \u{2192} Phone Companion on your Quack display.")
                        .font(.caption)
                        .foregroundStyle(QuackTheme.mutedForeground)
                        .multilineTextAlignment(.leading)
                }

                Spacer()

                Image(systemName: "chevron.right")
                    .font(.footnote.weight(.semibold))
                    .foregroundStyle(QuackTheme.gold)
            }
            .padding(16)
            .background(QuackTheme.surface)
            .overlay(
                RoundedRectangle(cornerRadius: 16, style: .continuous)
                    .stroke(QuackTheme.gold.opacity(0.4), lineWidth: 1)
            )
            .clipShape(RoundedRectangle(cornerRadius: 16, style: .continuous))
        }
        .buttonStyle(.plain)
    }

    private var myHomeSection: some View {
        VStack(alignment: .leading, spacing: 16) {
            homeGroupHeader(title: HomeGroup.myHome.displayTitle, systemImage: "house.fill")
            nearbyUnitsSection
            if !myHomeSavedUnits.isEmpty {
                VStack(alignment: .leading, spacing: 12) {
                    Text("Saved Displays")
                        .font(.headline)
                        .foregroundStyle(QuackTheme.foreground)

                    ForEach(myHomeSavedUnits) { saved in
                        savedUnitRow(saved)
                    }
                }
            }
        }
    }

    private var linkedHomesSection: some View {
        VStack(alignment: .leading, spacing: 12) {
            homeGroupHeader(title: HomeGroup.linkedHome.displayTitle, systemImage: "person.2.fill")

            ForEach(linkedHomeUnits) { saved in
                savedUnitRow(saved)
            }
        }
    }

    private func homeGroupHeader(title: String, systemImage: String) -> some View {
        HStack(spacing: 8) {
            Image(systemName: systemImage)
                .font(.caption.weight(.semibold))
                .foregroundStyle(QuackTheme.gold)
            Text(title.uppercased())
                .font(.caption.weight(.semibold))
                .tracking(1.4)
                .foregroundStyle(QuackTheme.gold)
            Rectangle()
                .fill(QuackTheme.border)
                .frame(height: 1)
        }
    }

    private func savedUnitRow(_ saved: SavedUnit) -> some View {
        let isPaired = unitStore.hasToken(for: saved.id)
        let hasRemote = saved.remoteURL != nil

        return Button {
            unitStore.activeUnitId = saved.id
        } label: {
            UnitRowCard(
                friendlyName: saved.friendlyName,
                statusLabel: hasRemote ? "Remote Ready" : (isPaired ? "Saved" : "Not Paired"),
                statusColor: hasRemote ? QuackTheme.gold : QuackTheme.mutedForeground,
                albumCount: saved.linkedAlbums.count,
                hasRemoteBackup: hasRemote
            )
        }
        .buttonStyle(.plain)
        .contextMenu {
            Button {
                let target: HomeGroup = saved.homeGroup == .myHome ? .linkedHome : .myHome
                unitStore.setHomeGroup(target, for: saved.id)
            } label: {
                Label(
                    saved.homeGroup == .myHome ? "Move to Linked Homes" : "Move to My Home",
                    systemImage: saved.homeGroup == .myHome ? "person.2" : "house"
                )
            }

            Button(role: .destructive) {
                unitStore.removeUnit(id: saved.id)
            } label: {
                Label("Forget Display", systemImage: "trash")
            }
        }
    }

    private var nearbyUnitsSection: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack {
                Text("Nearby Displays")
                    .font(.headline)
                    .foregroundStyle(QuackTheme.foreground)
                Spacer()
                if discovery.isScanning {
                    HStack(spacing: 6) {
                        ProgressView()
                            .tint(QuackTheme.gold)
                            .scaleEffect(0.75)
                        Text("Searching")
                            .font(.caption)
                            .foregroundStyle(QuackTheme.mutedForeground)
                    }
                }
            }

            if discovery.discoveredUnits.isEmpty {
                VStack(alignment: .leading, spacing: 8) {
                    Text("Looking for displays on your Wi-Fi\u{2026}")
                        .font(.subheadline.weight(.medium))
                        .foregroundStyle(QuackTheme.foreground)
                    Text("Make sure your iPhone is on the same home network as your Quack unit, or connect via a remote Tailscale address below.")
                        .font(.caption)
                        .foregroundStyle(QuackTheme.mutedForeground)
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(16)
                .background(QuackTheme.surface)
                .overlay(
                    RoundedRectangle(cornerRadius: 16, style: .continuous)
                        .stroke(QuackTheme.border, lineWidth: 1)
                )
                .clipShape(RoundedRectangle(cornerRadius: 16, style: .continuous))
            } else {
                ForEach(discovery.discoveredUnits) { discovered in
                    let pairedUnit = matchingSavedUnit(for: discovered)
                    let isPaired = pairedUnit.map { unitStore.hasToken(for: $0.id) } ?? false

                    Button {
                        unitStore.selectDiscoveredUnit(discovered)
                    } label: {
                        UnitRowCard(
                            friendlyName: discovered.friendlyName,
                            statusLabel: isPaired ? "Nearby \u{00b7} Paired" : "Nearby",
                            statusColor: isPaired ? QuackTheme.success : QuackTheme.gold,
                            albumCount: pairedUnit?.linkedAlbums.count ?? 0,
                            hasRemoteBackup: pairedUnit?.remoteURL != nil
                        )
                    }
                    .buttonStyle(.plain)
                }
            }
        }
    }

    private var remoteActionsSection: some View {
        Button {
            showAddRemote = true
        } label: {
            HStack(spacing: 12) {
                Image(systemName: "network")
                    .foregroundStyle(QuackTheme.gold)
                Text("Add Remote / Tailscale Unit")
                    .font(.subheadline.weight(.medium))
                    .foregroundStyle(QuackTheme.foreground)
                Spacer()
                Image(systemName: "plus")
                    .font(.footnote.weight(.semibold))
                    .foregroundStyle(QuackTheme.gold)
            }
            .padding(16)
            .background(QuackTheme.surface)
            .overlay(
                RoundedRectangle(cornerRadius: 16, style: .continuous)
                    .stroke(QuackTheme.border, lineWidth: 1)
            )
            .clipShape(RoundedRectangle(cornerRadius: 16, style: .continuous))
        }
        .buttonStyle(.plain)
    }

    private var myHomeSavedUnits: [SavedUnit] {
        savedOnlyUnits.filter { $0.homeGroup == .myHome }
    }

    private var linkedHomeUnits: [SavedUnit] {
        savedOnlyUnits.filter { $0.homeGroup == .linkedHome }
    }

    private var savedOnlyUnits: [SavedUnit] {
        let nearbyNames = Set(discovery.discoveredUnits.map(\.serviceName))
        let nearbyIds = Set(discovery.discoveredUnits.map(\.id))
        return unitStore.savedUnits.filter { unit in
            if let bonjour = unit.bonjourServiceName, nearbyNames.contains(bonjour) {
                return false
            }
            return !nearbyIds.contains(unit.id)
        }
    }

    private func matchingSavedUnit(for discovered: DiscoveredUnit) -> SavedUnit? {
        unitStore.savedUnits.first {
            $0.bonjourServiceName == discovered.serviceName ||
            $0.id == discovered.id ||
            $0.friendlyName == discovered.friendlyName
        }
    }
}

private struct UnitRowCard: View {
    let friendlyName: String
    let statusLabel: String
    let statusColor: Color
    let albumCount: Int
    let hasRemoteBackup: Bool

    var body: some View {
        HStack(spacing: 14) {
            ZStack {
                RoundedRectangle(cornerRadius: 12, style: .continuous)
                    .fill(QuackTheme.border.opacity(0.65))
                    .frame(width: 44, height: 44)
                Image(systemName: "display")
                    .font(.title3)
                    .foregroundStyle(QuackTheme.gold)
            }

            VStack(alignment: .leading, spacing: 4) {
                Text(friendlyName)
                    .font(.headline)
                    .foregroundStyle(QuackTheme.foreground)

                HStack(spacing: 8) {
                    Text(statusLabel)
                        .font(.caption.weight(.medium))
                        .foregroundStyle(statusColor)

                    if albumCount > 0 {
                        Text("\u{00b7} \(albumCount) \(albumCount == 1 ? "album" : "albums")")
                            .font(.caption)
                            .foregroundStyle(QuackTheme.mutedForeground)
                    }
                    if hasRemoteBackup {
                        Image(systemName: "lock.shield")
                            .font(.caption2)
                            .foregroundStyle(QuackTheme.mutedForeground)
                    }
                }
            }

            Spacer()

            Image(systemName: "chevron.right")
                .font(.footnote.weight(.semibold))
                .foregroundStyle(QuackTheme.mutedForeground)
        }
        .padding(16)
        .background(QuackTheme.surface)
        .overlay(
            RoundedRectangle(cornerRadius: 16, style: .continuous)
                .stroke(QuackTheme.border, lineWidth: 1)
        )
        .clipShape(RoundedRectangle(cornerRadius: 16, style: .continuous))
    }
}

// MARK: - Add Remote / Tailscale Unit Sheet

private struct AddRemoteUnitSheet: View {
    @ObservedObject var unitStore: UnitStore
    let onDismiss: () -> Void

    @State private var friendlyName = ""
    @State private var urlString = ""
    @State private var bearerToken = ""
    @State private var homeGroup: HomeGroup = .linkedHome
    @State private var errorMessage: String?

    var body: some View {
        NavigationStack {
            ZStack {
                QuackTheme.background.ignoresSafeArea()

                Form {
                    Section {
                        TextField("Display Name (e.g. Kitchen)", text: $friendlyName)
                            .foregroundStyle(QuackTheme.foreground)
                        TextField("https://example.home", text: $urlString)
                            .keyboardType(.URL)
                            .textInputAutocapitalization(.never)
                            .autocorrectionDisabled()
                            .foregroundStyle(QuackTheme.foreground)
                        Picker("Group", selection: $homeGroup) {
                            Text("My Home").tag(HomeGroup.myHome)
                            Text("Linked Home").tag(HomeGroup.linkedHome)
                        }
                        .pickerStyle(.segmented)
                    } header: {
                        Text("Remote Display")
                    } footer: {
                        Text("Enter the Tailscale MagicDNS or HTTPS address of your Quack unit for away-from-home access.")
                    }
                    .listRowBackground(QuackTheme.surface)

                    Section {
                        SecureField("Optional Bearer Token", text: $bearerToken)
                            .textInputAutocapitalization(.never)
                            .autocorrectionDisabled()
                            .foregroundStyle(QuackTheme.foreground)
                    } header: {
                        Text("Pairing Token")
                    } footer: {
                        Text("Leave empty to pair in the browser after connecting.")
                    }
                    .listRowBackground(QuackTheme.surface)

                    if let errorMessage {
                        Section {
                            Text(errorMessage)
                                .foregroundStyle(QuackTheme.danger)
                        }
                        .listRowBackground(QuackTheme.surface)
                    }
                }
                .scrollContentBackground(.hidden)
            }
            .navigationTitle("Add Remote Unit")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel", action: onDismiss)
                        .foregroundStyle(QuackTheme.mutedForeground)
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button("Save") {
                        saveRemoteUnit()
                    }
                    .foregroundStyle(QuackTheme.gold)
                }
            }
        }
        .preferredColorScheme(.dark)
    }

    private func saveRemoteUnit() {
        let trimmedURL = urlString.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let url = URL(string: trimmedURL),
              let scheme = url.scheme?.lowercased(),
              scheme == "https" || scheme == "http",
              url.host?.isEmpty == false else {
            errorMessage = "Please enter a valid http:// or https:// URL."
            return
        }

        do {
            try unitStore.addRemoteUnit(
                friendlyName: friendlyName,
                remoteURL: url,
                bearerToken: bearerToken.isEmpty ? nil : bearerToken,
                homeGroup: homeGroup
            )
            onDismiss()
        } catch {
            errorMessage = error.localizedDescription
        }
    }
}

// MARK: - Native Camera QR Pairing Scanner

private struct QRPairingScannerSheet: View {
    @ObservedObject var unitStore: UnitStore
    let onDismiss: () -> Void

    @State private var authorizationStatus = AVCaptureDevice.authorizationStatus(for: .video)
    @State private var isClaiming = false
    @State private var errorMessage: String?

    var body: some View {
        NavigationStack {
            ZStack {
                QuackTheme.background.ignoresSafeArea()

                switch authorizationStatus {
                case .authorized:
                    QRScannerCameraView { scannedText in
                        handleScannedPayload(scannedText)
                    }
                    .ignoresSafeArea()

                    scannerOverlay
                case .notDetermined:
                    VStack(spacing: 16) {
                        ProgressView().tint(QuackTheme.gold)
                        Text("Requesting camera access\u{2026}")
                            .foregroundStyle(QuackTheme.foreground)
                    }
                    .task {
                        let granted = await AVCaptureDevice.requestAccess(for: .video)
                        authorizationStatus = granted ? .authorized : .denied
                    }
                default:
                    VStack(spacing: 16) {
                        Image(systemName: "camera.fill")
                            .font(.largeTitle)
                            .foregroundStyle(QuackTheme.gold)
                        Text("Camera Access Needed")
                            .font(.headline)
                            .foregroundStyle(QuackTheme.foreground)
                        Text("Enable camera permission in iOS Settings to scan the pairing QR code on your Quack display.")
                            .font(.subheadline)
                            .foregroundStyle(QuackTheme.mutedForeground)
                            .multilineTextAlignment(.center)
                            .padding(.horizontal, 24)
                        Button("Open Settings") {
                            if let settingsURL = URL(string: UIApplication.openSettingsURLString) {
                                UIApplication.shared.open(settingsURL)
                            }
                        }
                        .buttonStyle(.borderedProminent)
                        .tint(QuackTheme.gold)
                        .foregroundStyle(QuackTheme.background)
                    }
                }
            }
            .navigationTitle("Scan Pairing QR")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel", action: onDismiss)
                        .foregroundStyle(QuackTheme.foreground)
                }
            }
        }
        .preferredColorScheme(.dark)
    }

    private var scannerOverlay: some View {
        VStack {
            Spacer()

            RoundedRectangle(cornerRadius: 24, style: .continuous)
                .stroke(QuackTheme.gold, lineWidth: 3)
                .frame(width: 240, height: 240)
                .background(Color.clear)

            Spacer()

            VStack(spacing: 8) {
                if isClaiming {
                    ProgressView()
                        .tint(QuackTheme.gold)
                    Text("Pairing with display\u{2026}")
                        .font(.subheadline.weight(.medium))
                        .foregroundStyle(QuackTheme.foreground)
                } else if let errorMessage {
                    Text(errorMessage)
                        .font(.footnote)
                        .foregroundStyle(QuackTheme.danger)
                        .multilineTextAlignment(.center)
                } else {
                    Text("Point at the QR code on your Quack screen")
                        .font(.subheadline.weight(.medium))
                        .foregroundStyle(QuackTheme.foreground)
                }
            }
            .padding(16)
            .frame(maxWidth: .infinity)
            .background(QuackTheme.surface.opacity(0.92))
            .clipShape(RoundedRectangle(cornerRadius: 16, style: .continuous))
            .padding(20)
        }
    }

    private func handleScannedPayload(_ raw: String) {
        guard !isClaiming else { return }
        guard let parsed = parsePairingURL(raw) else {
            errorMessage = "That QR code is not a Quack pairing link."
            return
        }

        isClaiming = true
        errorMessage = nil

        Task {
            do {
                let claimResponse = try await claimPairingCode(
                    endpointBase: parsed.baseURL,
                    code: parsed.code
                )
                guard let token = claimResponse.resolvedToken else {
                    throw PairingError.missingToken
                }
                let friendlyName = claimResponse.unitName ?? claimResponse.name ?? parsed.unitName ?? "Quack Display"
                try unitStore.registerPairedUnit(
                    unitId: claimResponse.unitId,
                    friendlyName: friendlyName,
                    bonjourServiceName: nil,
                    endpointURL: parsed.baseURL,
                    bearerToken: token
                )
                onDismiss()
            } catch {
                isClaiming = false
                errorMessage = error.localizedDescription
            }
        }
    }

    private struct ParsedPairingQR {
        let baseURL: URL
        let code: String
        let unitName: String?
    }

    private enum PairingError: Error, LocalizedError {
        case missingToken
        case serverRejected(Int)

        var errorDescription: String? {
            switch self {
            case .missingToken:
                return "Pairing succeeded, but the display did not return a token."
            case .serverRejected(let code):
                return "Display rejected pairing code (HTTP \(code))."
            }
        }
    }

    private func parsePairingURL(_ raw: String) -> ParsedPairingQR? {
        guard let components = URLComponents(string: raw.trimmingCharacters(in: .whitespacesAndNewlines)),
              let scheme = components.scheme?.lowercased(),
              scheme == "http" || scheme == "https",
              let host = components.host, !host.isEmpty else {
            return nil
        }

        let queryItems = components.queryItems ?? []
        let code = queryItems.first(where: { $0.name == "pair" || $0.name == "code" })?.value
        guard let code, !code.isEmpty else {
            return nil
        }
        let unitName = queryItems.first(where: { $0.name == "name" })?.value

        var baseComponents = URLComponents()
        baseComponents.scheme = scheme
        baseComponents.host = host
        baseComponents.port = components.port
        baseComponents.path = "/"
        guard let baseURL = baseComponents.url else { return nil }

        return ParsedPairingQR(baseURL: baseURL, code: code, unitName: unitName)
    }

    private func claimPairingCode(endpointBase: URL, code: String) async throws -> PairClaimResponse {
        let claimURL = endpointBase.appendingPathComponent("api/pair/claim")
        var request = URLRequest(url: claimURL)
        request.httpMethod = "POST"
        request.timeoutInterval = 15
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        request.setValue("ios-native", forHTTPHeaderField: "X-Quack-Client")

        let payload: [String: String] = [
            "code": code,
            "device_name": UIDevice.current.name,
            "client_kind": "ios",
            "platform": "ios"
        ]
        request.httpBody = try JSONSerialization.data(withJSONObject: payload)

        let (data, response) = try await URLSession.shared.data(for: request)
        guard let http = response as? HTTPURLResponse else {
            throw PairingError.serverRejected(0)
        }
        guard (200..<300).contains(http.statusCode) else {
            throw PairingError.serverRejected(http.statusCode)
        }
        return try JSONDecoder().decode(PairClaimResponse.self, from: data)
    }
}

private struct QRScannerCameraView: UIViewRepresentable {
    let onCodeScanned: @MainActor @Sendable (String) -> Void

    func makeCoordinator() -> Coordinator {
        Coordinator(onCodeScanned: onCodeScanned)
    }

    func makeUIView(context: Context) -> CameraPreviewUIView {
        let view = CameraPreviewUIView()
        context.coordinator.startSession(in: view)
        return view
    }

    func updateUIView(_ uiView: CameraPreviewUIView, context: Context) {}

    static func dismantleUIView(_ uiView: CameraPreviewUIView, coordinator: Coordinator) {
        coordinator.stopSession()
    }

    final class CameraPreviewUIView: UIView {
        override class var layerClass: AnyClass { AVCaptureVideoPreviewLayer.self }

        var previewLayer: AVCaptureVideoPreviewLayer {
            layer as! AVCaptureVideoPreviewLayer
        }
    }

    final class Coordinator: NSObject, AVCaptureMetadataOutputObjectsDelegate, @unchecked Sendable {
        private let onCodeScanned: @MainActor @Sendable (String) -> Void
        private let sessionQueue = DispatchQueue(label: "org.projectquack.companion.qr")
        private var captureSession: AVCaptureSession?
        private var lastDeliveredCode: String?
        private var lastDeliveryTime: Date = .distantPast

        init(onCodeScanned: @escaping @MainActor @Sendable (String) -> Void) {
            self.onCodeScanned = onCodeScanned
        }

        @MainActor
        func startSession(in view: CameraPreviewUIView) {
            let session = AVCaptureSession()
            view.previewLayer.session = session
            view.previewLayer.videoGravity = .resizeAspectFill
            self.captureSession = session

            sessionQueue.async { [weak self] in
                guard let self, let activeSession = self.captureSession else { return }
                guard let videoDevice = AVCaptureDevice.default(for: .video),
                      let input = try? AVCaptureDeviceInput(device: videoDevice),
                      activeSession.canAddInput(input) else {
                    return
                }
                activeSession.beginConfiguration()
                activeSession.addInput(input)

                let metadataOutput = AVCaptureMetadataOutput()
                if activeSession.canAddOutput(metadataOutput) {
                    activeSession.addOutput(metadataOutput)
                    metadataOutput.setMetadataObjectsDelegate(self, queue: DispatchQueue.main)
                    metadataOutput.metadataObjectTypes = [.qr]
                }
                activeSession.commitConfiguration()
                activeSession.startRunning()
            }
        }

        @MainActor
        func stopSession() {
            sessionQueue.async { [weak self] in
                guard let self else { return }
                let session = self.captureSession
                self.captureSession = nil
                session?.stopRunning()
            }
        }

        func metadataOutput(
            _ output: AVCaptureMetadataOutput,
            didOutput metadataObjects: [AVMetadataObject],
            from connection: AVCaptureConnection
        ) {
            guard let readable = metadataObjects.first as? AVMetadataMachineReadableCodeObject,
                  let value = readable.stringValue, !value.isEmpty else {
                return
            }

            let now = Date()
            if value == lastDeliveredCode && now.timeIntervalSince(lastDeliveryTime) < 2.0 {
                return
            }
            lastDeliveredCode = value
            lastDeliveryTime = now
            Task { @MainActor in
                onCodeScanned(value)
            }
        }
    }
}
