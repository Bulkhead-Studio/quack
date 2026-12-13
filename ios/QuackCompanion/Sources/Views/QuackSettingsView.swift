// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import QuackKit
import SwiftUI

/// Top-level iOS 26/27 Settings tab consolidating Voice API key, Home Sync,
/// iPad Wall Hub mode, display onboarding shortcuts, and OSS attribution.
struct QuackSettingsView: View {
    @Environment(\.quackPalette) private var palette
    @Environment(\.quackStill) private var isStill

    @Bindable var coordinator: FlockCoordinator
    @Bindable var voice: QuackVoiceController
    let onSyncHome: () -> Void
    let onOpenDisplayAccounts: (SavedUnit) -> Void
    let onToggleDemoMode: (Bool) -> Void

    private var primaryOwnerUnit: SavedUnit? {
        if let active = coordinator.unitStore.activeUnit,
           coordinator.state(for: active.id)?.isOwner ?? true {
            return active
        }
        return coordinator.unitStore.savedUnits.first {
            coordinator.state(for: $0.id)?.isOwner ?? true
        }
    }

    private func displayVoiceSummary(for unit: SavedUnit) -> (subtitle: String, active: Bool) {
        let providers = coordinator.state(for: unit.id)?.auth.providers ?? []
        let hasCodex = providers.first(where: { $0.id.lowercased() == "openai_codex" })?.configured ?? false
        let hasXai = providers.first(where: { $0.id.lowercased() == "xai_oauth" })?.configured ?? false
        switch (hasCodex, hasXai) {
        case (true, true):
            return ("ChatGPT & xAI connected · \(unit.friendlyName)", true)
        case (true, false):
            return ("ChatGPT connected · \(unit.friendlyName)", true)
        case (false, true):
            return ("xAI Grok connected · \(unit.friendlyName)", true)
        case (false, false):
            return ("Sign in with ChatGPT or xAI on \(unit.friendlyName)", false)
        }
    }

    @State private var showAPIKeySheet = false
    @State private var apiKeyDraft = ""
    @State private var apiKeySaveError: String?
    @State private var showQRScanner = false
    @State private var showAddRemote = false
    @State private var pairingTarget: DiscoveredUnit?

    private var appVersionLabel: String {
        let ver = Bundle.main.infoDictionary?["CFBundleShortVersionString"] as? String ?? "2.0.0"
        let build = Bundle.main.infoDictionary?["CFBundleVersion"] as? String ?? "3"
        return "\(ver) (\(build))"
    }

    var body: some View {
        ZStack {
            palette.screenBg.color
                .ignoresSafeArea()

            List {
                Section("Voice & AI") {
                    if let ownerUnit = primaryOwnerUnit {
                        let summary = displayVoiceSummary(for: ownerUnit)
                        Button {
                            onOpenDisplayAccounts(ownerUnit)
                        } label: {
                            HStack(spacing: 12) {
                                QuackBrandIcon(assetName: "brand-openai", size: 20)
                                    .frame(width: 22)
                                VStack(alignment: .leading, spacing: 2) {
                                    Text("Display Live Voice (ChatGPT & xAI)")
                                        .foregroundStyle(palette.inkWhite.color)
                                    Text(summary.subtitle)
                                        .font(QuackFont.caption())
                                        .foregroundStyle(palette.idleInk.color)
                                }
                                Spacer()
                                QuackStampBadge(
                                    text: summary.active ? "Active" : "Sign In",
                                    color: summary.active ? QuackTokens.Semantic.ok.color : palette.butter.color
                                )
                            }
                        }
                    }

                    Button {
                        apiKeyDraft = ""
                        apiKeySaveError = nil
                        showAPIKeySheet = true
                    } label: {
                        HStack(spacing: 12) {
                            Image(systemName: voice.hasAPIKey ? "key.fill" : "key")
                                .foregroundStyle(voice.hasAPIKey ? QuackTokens.Semantic.ok.color : palette.butter.color)
                                .frame(width: 22)
                            VStack(alignment: .leading, spacing: 2) {
                                Text("Gemini API Key (iPhone Talk)")
                                    .foregroundStyle(palette.inkWhite.color)
                                Text(voice.hasAPIKey ? "Saved in Keychain" : "Required for direct iPhone voice")
                                    .font(QuackFont.caption())
                                    .foregroundStyle(palette.idleInk.color)
                            }
                            Spacer()
                            QuackStampBadge(
                                text: voice.hasAPIKey ? "Active" : "Add",
                                color: voice.hasAPIKey ? QuackTokens.Semantic.ok.color : palette.butter.color
                            )
                        }
                    }

                    if voice.hasHomePeer {
                        Button(action: onSyncHome) {
                            HStack(spacing: 12) {
                                Image(systemName: "arrow.triangle.2.circlepath")
                                    .foregroundStyle(palette.panelAccent.color)
                                    .frame(width: 22)
                                VStack(alignment: .leading, spacing: 2) {
                                    Text("Home Voice Sync")
                                        .foregroundStyle(palette.inkWhite.color)
                                    Text(syncSubtitle)
                                        .font(QuackFont.caption())
                                        .foregroundStyle(palette.idleInk.color)
                                }
                                Spacer()
                                if voice.isSyncingHome {
                                    ProgressView().controlSize(.small)
                                }
                            }
                        }
                        .disabled(voice.isSyncingHome)
                    }

                    if voice.isIPad {
                        Toggle(isOn: Binding(
                            get: { voice.isWallHubMode },
                            set: { newValue in
                                if newValue != voice.isWallHubMode {
                                    voice.toggleWallHubMode()
                                }
                            }
                        )) {
                            HStack(spacing: 12) {
                                Image(systemName: "ipad.landscape")
                                    .foregroundStyle(palette.butter.color)
                                    .frame(width: 22)
                                VStack(alignment: .leading, spacing: 2) {
                                    Text("Wall Hub Mode")
                                        .foregroundStyle(palette.inkWhite.color)
                                    Text("Keep this iPad mounted as a fixed room hub")
                                        .font(QuackFont.caption())
                                        .foregroundStyle(palette.idleInk.color)
                                }
                            }
                        }
                        .tint(palette.butter.color)
                    }
                }
                .listRowBackground(palette.panel.color)

                Section("Displays") {
                    Button {
                        showQRScanner = true
                    } label: {
                        Label("Scan Display QR Code", systemImage: "qrcode.viewfinder")
                            .foregroundStyle(palette.inkWhite.color)
                    }

                    Button {
                        showAddRemote = true
                    } label: {
                        Label("Add Tailscale / Remote Display", systemImage: "network")
                            .foregroundStyle(palette.inkWhite.color)
                    }
                }
                .listRowBackground(palette.panel.color)

                Section("App") {
                    NavigationLink {
                        OpenSourceLicensesView(embeddedInNavigation: true)
                            .environment(\.quackPalette, palette)
                            .environment(\.quackStill, isStill)
                    } label: {
                        Label("Open Source Licenses", systemImage: "doc.text")
                            .foregroundStyle(palette.inkWhite.color)
                    }

                    Button {
                        onToggleDemoMode(!coordinator.isDemoMode)
                    } label: {
                        Label(
                            coordinator.isDemoMode ? "Exit Demo Mode" : "Try Demo Mode",
                            systemImage: coordinator.isDemoMode ? "xmark.circle" : "sparkles"
                        )
                        .foregroundStyle(palette.inkWhite.color)
                    }

                    HStack {
                        Text("Version")
                            .foregroundStyle(palette.inkWhite.color)
                        Spacer()
                        Text(appVersionLabel)
                            .font(QuackFont.tabular(13, bold: false))
                            .foregroundStyle(palette.idleInk.color)
                    }
                }
                .listRowBackground(palette.panel.color)
            }
            .listStyle(.insetGrouped)
            .scrollContentBackground(.hidden)
        }
        .navigationTitle("Settings")
        .navigationBarTitleDisplayMode(.large)
        .sheet(isPresented: $showAPIKeySheet) {
            apiKeySheet
                .environment(\.quackPalette, palette)
                .environment(\.quackStill, isStill)
        }
        .sheet(isPresented: $showQRScanner) {
            QRPairingFallbackSheet(coordinator: coordinator) { paired in
                showQRScanner = false
                Task { await coordinator.handleUnitPaired(paired) }
            } onCancel: {
                showQRScanner = false
            }
            .environment(\.quackPalette, palette)
            .environment(\.quackStill, isStill)
        }
        .sheet(isPresented: $showAddRemote) {
            AddRemoteUnitSheet(
                coordinator: coordinator,
                onAddedWithToken: { saved in
                    showAddRemote = false
                    coordinator.unitStore.activeUnitId = saved.id
                },
                onNeedsPairing: { remoteTarget in
                    showAddRemote = false
                    pairingTarget = remoteTarget
                },
                onDismiss: {
                    showAddRemote = false
                }
            )
            .environment(\.quackPalette, palette)
            .environment(\.quackStill, isStill)
        }
        .sheet(item: $pairingTarget) { target in
            PairingSheetView(coordinator: coordinator, unit: target) { paired in
                pairingTarget = nil
                Task { await coordinator.handleUnitPaired(paired) }
            } onCancel: {
                pairingTarget = nil
            }
            .environment(\.quackPalette, palette)
            .environment(\.quackStill, isStill)
        }
    }

    private var syncSubtitle: String {
        if let syncedAt = voice.lastSyncedAt {
            return "Synced \(syncedAt.formatted(date: .omitted, time: .shortened))"
        }
        return "Sync languages, voice & household memory"
    }

    private var apiKeySheet: some View {
        NavigationStack {
            ZStack {
                palette.screenBg.color.ignoresSafeArea()
                VStack(alignment: .leading, spacing: 16) {
                    QuackBentoCard(role: .panel) {
                        VStack(alignment: .leading, spacing: 12) {
                            QuackSectionEyebrow(title: "Direct Gemini Live Key")
                            Text("Stored only in this iPhone's Keychain. Used locally by the MIT Rust voice engine.")
                                .font(QuackFont.caption())
                                .foregroundStyle(palette.idleInk.color)

                            SecureField("AIza...", text: $apiKeyDraft)
                                .textInputAutocapitalization(.never)
                                .autocorrectionDisabled()
                                .padding(12)
                                .background(
                                    palette.raisedBg.color,
                                    in: RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous)
                                )
                                .foregroundStyle(palette.inkWhite.color)

                            if let apiKeySaveError {
                                Text(apiKeySaveError)
                                    .font(QuackFont.caption())
                                    .foregroundStyle(QuackTokens.Semantic.danger.color)
                            }
                        }
                    }

                    QuackActionButton(
                        title: "Save Key",
                        systemImage: "checkmark",
                        tone: .butter,
                        fullWidth: true,
                        isDisabled: apiKeyDraft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                    ) {
                        do {
                            try voice.saveGeminiAPIKey(apiKeyDraft)
                            apiKeyDraft = ""
                            apiKeySaveError = nil
                            showAPIKeySheet = false
                        } catch {
                            apiKeySaveError = error.localizedDescription
                        }
                    }

                    if voice.hasAPIKey {
                        QuackActionButton(
                            title: "Remove Saved Key",
                            systemImage: "trash",
                            tone: .danger,
                            fullWidth: true
                        ) {
                            voice.clearGeminiAPIKey()
                            showAPIKeySheet = false
                        }
                    }

                    Spacer()
                }
                .padding(18)
            }
            .navigationTitle("Gemini API Key")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Done") { showAPIKeySheet = false }
                }
            }
        }
    }
}
