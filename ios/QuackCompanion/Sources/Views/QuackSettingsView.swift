// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import QuackKit
import SwiftUI

/// Top-level iOS 26/27 Settings tab organized by clear scope boundaries:
/// Active Home (AI, Music & Smart Home, Photos, Family/Backup, Home Defaults, Manage Homes),
/// Diagnostics (Logs), This iPhone (Direct Gemini key, Home Sync, Wall Hub), and App.
struct QuackSettingsView: View {
    @Environment(\.quackPalette) private var palette
    @Environment(\.quackStill) private var isStill

    @Bindable var coordinator: FlockCoordinator
    @Bindable var voice: QuackVoiceController
    let onSyncHome: () -> Void
    let onToggleDemoMode: (Bool) -> Void

    @State private var nameDraft = ""
    @State private var savingName = false
    @State private var showAPIKeySheet = false
    @State private var apiKeyDraft = ""
    @State private var apiKeySaveError: String?
    @State private var showQRScanner = false
    @State private var showAddRemote = false
    @State private var showCreateHome = false
    @State private var pairingTarget: DiscoveredUnit?

    private func saveName() {
        guard !savingName, !coordinator.isDemoMode else { return }
        savingName = true
        Task {
            await coordinator.saveMemberName(nameDraft)
            nameDraft = coordinator.unitStore.memberDeviceName
            savingName = false
        }
    }

    private var activeHome: QuackHome {
        coordinator.activeHome
    }

    private var primaryHomeUnit: SavedUnit? {
        coordinator.primaryOwnerUnit(in: activeHome.id)
    }

    private func homeAISummary(for unit: SavedUnit?) -> (subtitle: String, badge: String, active: Bool) {
        guard let unit else {
            return ("Pair a display in \(activeHome.name) to configure", "Empty", false)
        }
        let state = coordinator.state(for: unit.id)
        if let state, !state.isOwner {
            return ("Member access · \(unit.friendlyName)", "Member", false)
        }
        let aiConfig = state?.aiConfig
        let routing = VoiceRoutingOption.parse(state?.settings.settings.voiceProvider)
        let hasLocalRt = aiConfig?.hasLocalRealtime ?? false
        let hasLocalMod = aiConfig?.hasLocalModular ?? false
        let providers = state?.auth.providers ?? []
        let hasCodex = providers.first(where: { $0.id.lowercased() == "openai_codex" })?.configured ?? false
        let hasXai = providers.first(where: { $0.id.lowercased() == "xai_oauth" })?.configured ?? false
        let hasGemini = providers.first(where: { $0.id.lowercased() == "gemini" })?.configured ?? false

        let aiIssues = coordinator.homeVoiceIssues(in: activeHome.id)
        if let firstIssue = aiIssues.first {
            let names = aiIssues.map { $0.unit.friendlyName }.joined(separator: ", ")
            if firstIssue.audit.hasDrift {
                return ("Sync voice settings for \(names)", "Sync", false)
            }
            return ("\(names) needs \(firstIssue.audit.actualRoute.shortLabel) setup", "Check", false)
        }

        let localActiveForRoute = (routing == .localRealtime && hasLocalRt)
            || (routing == .localModular && hasLocalMod)
            || (routing == .auto && (hasLocalRt || hasLocalMod))
        if localActiveForRoute {
            let modeLabel = (routing == .localModular || (routing == .auto && !hasLocalRt && hasLocalMod))
                ? "Custom voice"
                : "Live voice"
            return ("\(modeLabel) · \(activeHome.name)", "Local", true)
        }
        var activeNames: [String] = []
        if hasCodex { activeNames.append("ChatGPT") }
        if hasXai { activeNames.append("Grok") }
        if hasGemini { activeNames.append("Gemini") }
        if !activeNames.isEmpty {
            return ("\(activeNames.joined(separator: " · ")) · \(activeHome.name)", "Active", true)
        }
        return ("Choose a service · \(activeHome.name)", "Set Up", false)
    }

    private var smartHomeAndMusicSubtitle: String {
        guard let unit = primaryHomeUnit,
              let state = coordinator.state(for: unit.id) else {
            return "Home Assistant, Spotify, YouTube Music"
        }
        var parts: [String] = []
        if state.homeAssistant.linked || state.homeAssistant.configured {
            parts.append("Home Assistant")
        }
        if let music = state.music.providers.first(where: { $0.isDefault && $0.available != false }) {
            parts.append(music.name)
        }
        return parts.isEmpty ? "Home Assistant & Music services" : parts.joined(separator: " · ")
    }

    private var photosSubtitle: String {
        guard let unit = primaryHomeUnit,
              let saver = coordinator.state(for: unit.id)?.screensaver else {
            return "Shared family albums across \(activeHome.name)"
        }
        let activeCount = saver.selectedAlbums.isEmpty
            ? saver.albums.filter(\.enabled).count
            : saver.selectedAlbums.count
        if saver.photoCount > 0 {
            return "\(activeCount) album\(activeCount == 1 ? "" : "s") · \(saver.photoCount) photos"
        }
        return "Add Apple Photos or shared links"
    }

    private var defaultsSubtitle: String {
        let d = activeHome.defaults
        let saver = d.screensaverEnabled ? "Screensaver on" : "Screensaver off"
        return "\(d.palette.displayName) · \(d.clockFace.displayName) · \(saver)"
    }

    private var manageHomesSubtitle: String {
        let homeCount = coordinator.unitStore.homes.count
        let sync = coordinator.homeSyncSummary(for: activeHome.id)
        if sync.total <= 1 {
            return "\(homeCount) home\(homeCount == 1 ? "" : "s") · \(sync.total) display"
        }
        return "\(homeCount) home\(homeCount == 1 ? "" : "s") · \(sync.linked)/\(sync.total) synced"
    }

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
                // 1. Active Home Scope
                Section {
                    NavigationLink {
                        HomeAccountsDetailView(
                            coordinator: coordinator,
                            homeId: activeHome.id,
                            section: .ai,
                            title: "Voice & AI"
                        )
                        .environment(\.quackPalette, palette)
                        .environment(\.quackStill, isStill)
                    } label: {
                        let summary = homeAISummary(for: primaryHomeUnit)
                        HStack(spacing: 12) {
                            Image(systemName: summary.badge == "Local" ? "cpu" : "waveform.circle.fill")
                                .foregroundStyle(summary.active ? QuackTokens.Semantic.ok.color : palette.butter.color)
                                .frame(width: 22)
                            VStack(alignment: .leading, spacing: 2) {
                                Text("Voice & AI")
                                    .foregroundStyle(palette.inkWhite.color)
                                    .lineLimit(1)
                                Text(summary.subtitle)
                                    .font(QuackFont.caption())
                                    .foregroundStyle(palette.idleInk.color)
                                    .lineLimit(1)
                            }
                            Spacer()
                            QuackStampBadge(
                                text: summary.badge,
                                color: summary.active
                                    ? QuackTokens.Semantic.ok.color
                                    : ((summary.badge == "Member" || summary.badge == "Empty") ? palette.idleInk.color : palette.butter.color)
                            )
                        }
                    }

                    NavigationLink {
                        HomeAccountsDetailView(
                            coordinator: coordinator,
                            homeId: activeHome.id,
                            section: .musicAndSmartHome,
                            title: "Music & Smart Home"
                        )
                        .environment(\.quackPalette, palette)
                        .environment(\.quackStill, isStill)
                    } label: {
                        HStack(spacing: 12) {
                            Image(systemName: "music.note.house.fill")
                                .foregroundStyle(palette.sky.color)
                                .frame(width: 22)
                            VStack(alignment: .leading, spacing: 2) {
                                Text("Music & Smart Home")
                                    .foregroundStyle(palette.inkWhite.color)
                                Text(smartHomeAndMusicSubtitle)
                                    .font(QuackFont.caption())
                                    .foregroundStyle(palette.idleInk.color)
                                    .lineLimit(1)
                            }
                        }
                    }

                    NavigationLink {
                        HomePhotosDetailView(
                            coordinator: coordinator,
                            homeId: activeHome.id
                        )
                        .environment(\.quackPalette, palette)
                        .environment(\.quackStill, isStill)
                    } label: {
                        HStack(spacing: 12) {
                            Image(systemName: "photo.on.rectangle.angled")
                                .foregroundStyle(palette.butter.color)
                                .frame(width: 22)
                            VStack(alignment: .leading, spacing: 2) {
                                Text("Photos & Albums")
                                    .foregroundStyle(palette.inkWhite.color)
                                Text(photosSubtitle)
                                    .font(QuackFont.caption())
                                    .foregroundStyle(palette.idleInk.color)
                                    .lineLimit(1)
                            }
                        }
                    }

                    NavigationLink {
                        HomeAccountsDetailView(
                            coordinator: coordinator,
                            homeId: activeHome.id,
                            section: .familyAndSecurity,
                            title: "Family, Calendar & Backup"
                        )
                        .environment(\.quackPalette, palette)
                        .environment(\.quackStill, isStill)
                    } label: {
                        HStack(spacing: 12) {
                            Image(systemName: "person.2.fill")
                                .foregroundStyle(palette.panelAccent.color)
                                .frame(width: 22)
                            VStack(alignment: .leading, spacing: 2) {
                                Text("Family, Calendar & Backup")
                                    .foregroundStyle(palette.inkWhite.color)
                                Text("Calendar sync, voice memory, devices & backup")
                                    .font(QuackFont.caption())
                                    .foregroundStyle(palette.idleInk.color)
                                    .lineLimit(1)
                            }
                        }
                    }

                    NavigationLink {
                        HomeDefaultsView(
                            coordinator: coordinator,
                            homeId: activeHome.id
                        )
                        .environment(\.quackPalette, palette)
                        .environment(\.quackStill, isStill)
                    } label: {
                        HStack(spacing: 12) {
                            Image(systemName: "paintpalette.fill")
                                .foregroundStyle(palette.orange.color)
                                .frame(width: 22)
                            VStack(alignment: .leading, spacing: 2) {
                                Text("Home Defaults")
                                    .foregroundStyle(palette.inkWhite.color)
                                Text(defaultsSubtitle)
                                    .font(QuackFont.caption())
                                    .foregroundStyle(palette.idleInk.color)
                                    .lineLimit(1)
                            }
                        }
                    }

                    NavigationLink {
                        ManageHomesView(
                            coordinator: coordinator,
                            onOpenQRScanner: { showQRScanner = true },
                            onOpenAddRemote: { showAddRemote = true }
                        )
                        .environment(\.quackPalette, palette)
                        .environment(\.quackStill, isStill)
                    } label: {
                        HStack(spacing: 12) {
                            Image(systemName: "house.and.flag.fill")
                                .foregroundStyle(QuackTokens.Semantic.ok.color)
                                .frame(width: 22)
                            VStack(alignment: .leading, spacing: 2) {
                                Text("Manage Homes")
                                    .foregroundStyle(palette.inkWhite.color)
                                Text(manageHomesSubtitle)
                                    .font(QuackFont.caption())
                                    .foregroundStyle(palette.idleInk.color)
                                    .lineLimit(1)
                            }
                        }
                    }
                } header: {
                    HStack {
                        Text(activeHome.name)
                        Spacer()
                        Menu {
                            ForEach(coordinator.unitStore.homes) { home in
                                Button {
                                    coordinator.unitStore.activeHomeId = home.id
                                } label: {
                                    if home.id == activeHome.id {
                                        Label(home.name, systemImage: "checkmark")
                                    } else {
                                        Text(home.name)
                                    }
                                }
                            }
                            Divider()
                            Button("New Home", systemImage: "plus") {
                                showCreateHome = true
                            }
                        } label: {
                            HStack(spacing: 4) {
                                Text("Switch")
                                Image(systemName: "chevron.up.chevron.down")
                                    .font(.system(size: 10, weight: .bold))
                            }
                            .font(QuackFont.caption().weight(.semibold))
                            .foregroundStyle(palette.id.isLight ? palette.panelAccent.color : palette.butter.color)
                            .textCase(nil)
                        }
                    }
                }
                .listRowBackground(palette.panel.color)

                // 2. Diagnostics Scope
                Section("Diagnostics") {
                    if let displayUnit = primaryHomeUnit {
                        NavigationLink {
                            DeviceLogsView(
                                coordinator: coordinator,
                                initialUnit: displayUnit,
                                homeId: activeHome.id
                            )
                            .environment(\.quackPalette, palette)
                            .environment(\.quackStill, isStill)
                        } label: {
                            HStack(spacing: 12) {
                                Image(systemName: "doc.text.magnifyingglass")
                                    .foregroundStyle(QuackTokens.Semantic.cool.color)
                                    .frame(width: 22)
                                VStack(alignment: .leading, spacing: 2) {
                                    Text("Logs")
                                        .foregroundStyle(palette.inkWhite.color)
                                    Text("Traces, daemon logs & wake events · \(activeHome.name)")
                                        .font(QuackFont.caption())
                                        .foregroundStyle(palette.idleInk.color)
                                        .lineLimit(1)
                                }
                            }
                        }
                    } else {
                        Text("Pair a display in \(activeHome.name) to see activity.")
                            .font(QuackFont.caption())
                            .foregroundStyle(palette.idleInk.color)
                    }
                }
                .listRowBackground(palette.panel.color)

                // 3. This iPhone Scope
                Section("This iPhone") {
                    HStack {
                        Text("Your Name")
                        TextField("Device name", text: $nameDraft)
                            .multilineTextAlignment(.trailing)
                            .textContentType(.name)
                            .submitLabel(.done)
                            .onSubmit { saveName() }
                        if savingName {
                            ProgressView()
                        } else if nameDraft != coordinator.unitStore.memberDeviceName {
                            Button("Save", action: saveName).buttonStyle(.borderless)
                        }
                    }
                    .disabled(savingName || coordinator.isDemoMode)
                    .onAppear { nameDraft = coordinator.unitStore.memberDeviceName }
                    if let error = coordinator.errorMessage {
                        QuackInlineNotice(message: error, isError: true) { coordinator.errorMessage = nil }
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
                                Text("Gemini API Key")
                                    .foregroundStyle(palette.inkWhite.color)
                                Text(voice.hasAPIKey ? "Saved on this iPhone" : "Talk to Gemini on this iPhone")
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
                                    Text("Use this iPad as a room display")
                                        .font(QuackFont.caption())
                                        .foregroundStyle(palette.idleInk.color)
                                }
                            }
                        }
                        .tint(palette.butter.color)
                    }
                }
                .listRowBackground(palette.panel.color)

                // 4. App Scope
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
        .sheet(isPresented: $showCreateHome) {
            CreateHomeSheet(coordinator: coordinator) {
                showCreateHome = false
            }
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
                    Task { _ = await coordinator.autoLinkSameHomePeers(in: saved.homeId, surfaceNotice: false) }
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
                            Text("Your key stays on this iPhone.")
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
                    Button("Cancel") {
                        showAPIKeySheet = false
                    }
                }
            }
        }
        .presentationDetents([.medium])
        .presentationCornerRadius(QuackTokens.Radii.screen)
    }
}
