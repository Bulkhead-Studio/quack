// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import QuackKit
import SwiftUI

/// Shared home services, household management, then preferences for this phone.
struct QuackSettingsView: View {
    @Environment(\.quackPalette) private var palette
    @Environment(\.quackStill) private var isStill
    @Environment(\.horizontalSizeClass) private var horizontalSizeClass

    @Bindable var coordinator: FlockCoordinator
    @Bindable var voice: QuackVoiceController
    let onSyncHome: () -> Void
    let onToggleDemoMode: (Bool) -> Void

    @State private var nameDraft = ""
    @State private var savingName = false
    @State private var showAPIKeySheet = false
    @State private var showCreateHome = false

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

    private var deviceName: String { voice.isIPad ? "This iPad" : "This iPhone" }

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
                Section {
                    NavigationLink {
                        HomeAccountsDetailView(coordinator: coordinator, homeId: activeHome.id, section: .ai, title: "Voice & AI")
                    } label: {
                        let summary = homeAISummary(for: primaryHomeUnit)
                        QuackDestinationRow(
                            title: "Voice & AI", systemImage: "waveform", value: summary.badge,
                            isWarning: !summary.active && summary.badge != "Member" && summary.badge != "Empty",
                            showChevron: false
                        )
                        .accessibilityHint(summary.subtitle)
                    }
                    NavigationLink {
                        HomeAccountsDetailView(
                            coordinator: coordinator, homeId: activeHome.id,
                            section: .musicAndSmartHome, title: "Music & Smart Home"
                        )
                    } label: {
                        QuackDestinationRow(title: "Music & Smart Home", systemImage: "music.note.house", showChevron: false)
                            .accessibilityHint(smartHomeAndMusicSubtitle)
                    }
                    NavigationLink {
                        HomePhotosDetailView(coordinator: coordinator, homeId: activeHome.id)
                    } label: {
                        QuackDestinationRow(
                            title: "Photos & Albums", systemImage: "photo.on.rectangle",
                            value: primaryHomeUnit.flatMap { coordinator.state(for: $0.id)?.screensaver.photoCount }
                                .map { "\($0) photos" },
                            showChevron: false
                        )
                        .accessibilityHint(photosSubtitle)
                    }
                    NavigationLink {
                        HomeAccountsDetailView(
                            coordinator: coordinator, homeId: activeHome.id, section: .familyAndSecurity, title: "Family & access"
                        )
                    } label: {
                        QuackDestinationRow(title: "Family & access", systemImage: "person.2",
                                            showChevron: false)
                            .accessibilityHint("Calendar, voice memory, devices and backup")
                    }
                } header: {
                    HStack {
                        let count = coordinator.activeHomeUnits.count
                        Text("\(activeHome.name) · \(count) \(count == 1 ? "display" : "displays")")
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
                            .foregroundStyle(palette.warmAccent.color)
                            .textCase(nil)
                            .frame(minHeight: 44)
                            .contentShape(Rectangle())
                        }
                        .accessibilityLabel("Switch Home, currently \(activeHome.name)")
                    }
                }
                .listRowBackground(palette.panel.color)

                Section("Manage") {
                    NavigationLink {
                        ManageHomesView(coordinator: coordinator)
                    } label: {
                        QuackDestinationRow(title: "Homes & defaults", systemImage: "house", showChevron: false)
                    }
                    if let displayUnit = coordinator.logDisplays(in: activeHome.id).first {
                        NavigationLink {
                            DeviceLogsView(coordinator: coordinator, initialUnit: displayUnit, homeId: activeHome.id)
                        } label: {
                            QuackDestinationRow(title: "Activity Log", systemImage: "waveform.path.ecg", showChevron: false)
                        }
                    }
                    NavigationLink {
                        devicePreferences
                    } label: {
                        QuackDestinationRow(title: deviceName, systemImage: voice.isIPad ? "ipad" : "iphone", showChevron: false)
                    }
                }
                .listRowBackground(palette.panel.color)
            }
            .listStyle(.insetGrouped)
            .scrollContentBackground(.hidden)
            .quackReadingColumn()
        }
        .navigationTitle("Settings")
        .navigationBarTitleDisplayMode(horizontalSizeClass == .regular ? .inline : .large)
        .sheet(isPresented: $showCreateHome) {
            CreateHomeSheet(coordinator: coordinator) {
                showCreateHome = false
            }
            .environment(\.quackPalette, palette)
            .environment(\.quackStill, isStill)
        }
    }

    private var devicePreferences: some View {
        List {
            Section {
                VStack(spacing: 10) {
                    Image(systemName: voice.isIPad ? "ipad" : "iphone")
                        .font(.system(size: 32))
                        .foregroundStyle(palette.warmAccent.color)
                        .accessibilityHidden(true)
                    Text(coordinator.unitStore.memberDeviceName)
                        .font(QuackFont.title())
                    Text("The name appears on your paired displays. Your Talk key stays on this device.")
                        .font(QuackFont.subheadline())
                        .foregroundStyle(palette.idleInk.color)
                        .multilineTextAlignment(.center)
                }
                .frame(maxWidth: .infinity)
            }
            .listRowBackground(Color.clear)

            Section("Preferences") {
                HStack {
                    Text("Device name")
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
                    showAPIKeySheet = true
                } label: {
                    HStack(spacing: 12) {
                        Image(systemName: voice.hasAPIKey ? "key.fill" : "key")
                            .foregroundStyle(voice.hasAPIKey ? QuackTokens.Semantic.ok.color : palette.warmAccent.color)
                            .frame(width: 22)
                        VStack(alignment: .leading, spacing: 2) {
                            Text("Gemini API Key")
                                .foregroundStyle(palette.inkWhite.color)
                            Text(voice.isDemoMode ? "Demo" : voice.hasAPIKey ? "Saved in Keychain" : "Set up Talk on this device")
                                .font(QuackFont.caption())
                                .foregroundStyle(palette.idleInk.color)
                        }
                        Spacer()
                        QuackStampBadge(
                            text: voice.isDemoMode ? "Demo" : voice.hasAPIKey ? "Saved" : "Add",
                            color: voice.hasAPIKey ? QuackTokens.Semantic.ok.color : palette.warmAccent.color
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
                                .foregroundStyle(palette.warmAccent.color)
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
                    .tint(palette.warmAccent.color)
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
        .quackReadingColumn()
        .background(palette.screenBg.color.ignoresSafeArea())
        .navigationTitle(deviceName)
        .navigationBarTitleDisplayMode(.inline)
        .sheet(isPresented: $showAPIKeySheet) {
            LocalGeminiKeySheet(voice: voice)
        }
    }

    private var syncSubtitle: String {
        if let syncedAt = voice.lastSyncedAt {
            return "Synced \(syncedAt.formatted(date: .omitted, time: .shortened))"
        }
        return "Sync languages, voice & household memory"
    }
}
