// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import QuackKit
import SwiftUI

struct DisplayControlsTab: View {
    @Environment(\.quackPalette) private var palette
    @Bindable var coordinator: FlockCoordinator
    let unit: SavedUnit

    @State private var brightness: Double = 80
    @State private var volume: Double = 65
    @State private var isDraggingBrightness = false
    @State private var isDraggingVolume = false
    @State private var showWeatherSheet = false
    @State private var showRoomSheet = false

    private var home: QuackHome {
        coordinator.unitStore.home(for: unit)
    }

    private var settings: DeviceSettingsSnapshot {
        coordinator.state(for: unit.id)?.settings.settings ?? DeviceSettingsSnapshot()
    }

    private var voiceAudit: DisplayVoiceAudit? {
        coordinator.voiceAudit(for: unit)
    }

    private var voiceRouteBadgeText: String {
        let actual = VoiceRoutingOption.parse(settings.voiceProvider).shortLabel
        if let audit = voiceAudit {
            if audit.hasDrift {
                return "Out of sync · \(actual)"
            }
            if !audit.isReady {
                return "Not connected · \(actual)"
            }
        }
        if settings.isFollowingHomeVoice {
            return "\(home.name) · \(actual)"
        }
        return "Custom · \(actual)"
    }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 14) {
                // 1. Focus Mode — Cream Bento Hero (Day / Do Not Disturb / Sleep)
                QuackBentoCard(role: .cream, padding: 16) {
                    VStack(alignment: .leading, spacing: 10) {
                        HStack {
                            Text("FOCUS MODE")
                                .font(QuackFont.eyebrow())
                                .tracking(0.9)
                                .foregroundStyle(palette.creamInk.color.opacity(0.78))
                            Spacer()
                            Text(settings.resolvedFocus.displayName)
                                .font(QuackFont.caption())
                                .foregroundStyle(palette.creamInk.color.opacity(0.72))
                        }

                        QuackSegmentedTrack(
                            items: QuackFocusMode.allCases.map { QuackSegmentItem(id: $0, label: $0.displayName) },
                            selection: settings.resolvedFocus,
                            tone: .orange,
                            keyHeight: 40
                        ) { mode in
                            Task {
                                await coordinator.setFocus(unit: unit, mode: mode)
                            }
                        }
                    }
                }

                // 2. Brightness & Volume (live scrubbing + 1:1 hardware sync)
                QuackBentoCard(role: .panel, padding: 16) {
                    VStack(alignment: .leading, spacing: 14) {
                        QuackSliderRow(
                            label: "BRIGHTNESS",
                            systemImage: "sun.max.fill",
                            value: $brightness,
                            range: 5...100,
                            tint: palette.butter.color,
                            onLiveChange: { live in
                                Task {
                                    await coordinator.patchSettingsLive(unit: unit, args: ["brightness": .int(live)])
                                }
                            },
                            onEditingChanged: { editing in
                                isDraggingBrightness = editing
                            }
                        ) { committed in
                            Task {
                                await coordinator.patchSettings(unit: unit, args: ["brightness": .int(committed)])
                            }
                        }

                        Rectangle()
                            .fill(palette.ruleTop.color)
                            .frame(height: 1)

                        HStack(alignment: .center, spacing: 12) {
                            QuackSliderRow(
                                label: settings.muted ? "VOLUME · MUTED" : "VOLUME",
                                systemImage: settings.muted ? "speaker.slash.fill" : "speaker.wave.2.fill",
                                value: $volume,
                                range: 0...100,
                                tint: palette.sky.color,
                                onLiveChange: { live in
                                    Task {
                                        await coordinator.patchSettingsLive(unit: unit, args: ["volume": .int(live)])
                                    }
                                },
                                onEditingChanged: { editing in
                                    isDraggingVolume = editing
                                }
                            ) { committed in
                                Task {
                                    await coordinator.patchSettings(unit: unit, args: ["volume": .int(committed)])
                                }
                            }

                            QuackActionButton(
                                title: settings.muted ? "Unmute" : "Mute",
                                tone: settings.muted ? .butter : .panel,
                                compact: true,
                                minWidth: 74
                            ) {
                                Task {
                                    await coordinator.patchSettings(unit: unit, args: ["muted": .bool(!settings.muted)])
                                }
                            }
                        }
                    }
                }

                // 4. Compact Room, Weather & Voice Row
                QuackBentoCard(role: .panel, padding: 14) {
                    VStack(spacing: 0) {
                        compactRow(
                            title: "Weather",
                            value: settings.weatherLocationName ?? "Auto",
                            icon: "cloud.sun.fill"
                        ) {
                            showWeatherSheet = true
                        }

                        Divider().overlay(palette.ruleTop.color).padding(.vertical, 10)

                        compactRow(
                            title: "Voice & Presence",
                            value: settings.locale.spokenLanguages.map { $0.uppercased() }.joined(separator: " · "),
                            icon: "waveform"
                        ) {
                            showRoomSheet = true
                        }

                        if coordinator.state(for: unit.id)?.isOwner ?? false {
                            Divider().overlay(palette.ruleTop.color).padding(.vertical, 10)

                            compactRow(
                                title: "Voice AI Route",
                                value: voiceRouteBadgeText,
                                icon: settings.isFollowingHomeVoice ? "house.fill" : "cpu"
                            ) {
                                showRoomSheet = true
                            }
                        }
                    }
                }

                // 5. YouTube, Kids Mode & Pinned Morning Favorites (Owner-gated)
                YouTubeKidsModeSection(coordinator: coordinator, unit: unit)
            }
            .padding(.horizontal, 18)
            .padding(.top, 14)
            .padding(.bottom, 20)
        }
        .refreshable {
            await coordinator.refreshUnit(unit, includeSecondary: true)
        }
        .onAppear { syncSliders() }
        .onChange(of: settings.brightness) { _, newValue in
            if !isDraggingBrightness { brightness = Double(newValue) }
        }
        .onChange(of: settings.volume) { _, newValue in
            if !isDraggingVolume { volume = Double(newValue) }
        }
        .task(id: unit.id) {
            guard !coordinator.isDemoMode else { return }
            while !Task.isCancelled {
                try? await Task.sleep(for: .seconds(3))
                guard !Task.isCancelled else { return }
                if !isDraggingBrightness && !isDraggingVolume {
                    await coordinator.refreshUnit(unit, includeSecondary: false, silent: true)
                }
            }
        }
        .sheet(isPresented: $showWeatherSheet) {
            WeatherCitySheet(
                currentCity: settings.weatherLocationName ?? "",
                onSave: { city in
                    showWeatherSheet = false
                    Task { await coordinator.setWeatherLocation(unit: unit, location: city) }
                },
                onResetAuto: {
                    showWeatherSheet = false
                    Task { await coordinator.setWeatherLocation(unit: unit, location: "auto") }
                },
                onCancel: { showWeatherSheet = false }
            )
            .environment(\.quackPalette, palette)
        }
        .sheet(isPresented: $showRoomSheet) {
            RoomVoiceSettingsSheet(coordinator: coordinator, unit: unit) {
                showRoomSheet = false
            }
            .environment(\.quackPalette, palette)
        }
    }

    private func compactRow(title: String, value: String, icon: String, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            HStack(spacing: 12) {
                Image(systemName: icon)
                    .font(.system(size: 14, weight: .semibold))
                    .foregroundStyle(palette.panelAccent.color)
                    .frame(width: 24)
                Text(title)
                    .font(QuackFont.body())
                    .foregroundStyle(palette.inkWhite.color)
                Spacer()
                Text(value)
                    .font(QuackFont.caption())
                    .foregroundStyle(palette.idleInk.color)
                    .lineLimit(1)
                Image(systemName: "chevron.right")
                    .font(.system(size: 11, weight: .semibold))
                    .foregroundStyle(palette.idleInk.color)
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
    }

    private func syncSliders() {
        brightness = Double(settings.brightness)
        volume = Double(settings.volume)
    }
}

// MARK: - Weather City Sheet

private struct WeatherCitySheet: View {
    @Environment(\.quackPalette) private var palette
    @State var city: String
    let onSave: (String) -> Void
    let onResetAuto: () -> Void
    let onCancel: () -> Void

    init(currentCity: String, onSave: @escaping (String) -> Void, onResetAuto: @escaping () -> Void, onCancel: @escaping () -> Void) {
        _city = State(initialValue: currentCity)
        self.onSave = onSave
        self.onResetAuto = onResetAuto
        self.onCancel = onCancel
    }

    var body: some View {
        NavigationStack {
            ZStack {
                palette.screenBg.color.ignoresSafeArea()
                VStack(alignment: .leading, spacing: 14) {
                    QuackBentoCard(role: .panel) {
                        VStack(alignment: .leading, spacing: 10) {
                            QuackSectionEyebrow(title: "Home City")
                            TextField("Enter city (e.g. Tel Aviv, Zurich)", text: $city)
                                .textFieldStyle(.plain)
                                .font(QuackFont.body())
                                .padding(12)
                                .background(
                                    palette.trackBg.color,
                                    in: RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous)
                                )
                                .overlay(
                                    RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous)
                                        .strokeBorder(palette.trackBorder.color, lineWidth: 1)
                                )
                        }
                    }

                    HStack(spacing: 10) {
                        QuackActionButton(title: "Use Automatic", tone: .panel, fullWidth: true, action: onResetAuto)
                        QuackActionButton(
                            title: "Save City",
                            tone: .butter,
                            fullWidth: true,
                            isDisabled: city.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                        ) {
                            onSave(city)
                        }
                    }

                    Spacer()
                }
                .padding(18)
            }
            .navigationTitle("Weather Location")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) { Button("Cancel", action: onCancel) }
            }
        }
        .presentationDetents([.height(280)])
        .presentationCornerRadius(QuackTokens.Radii.screen)
    }
}

// MARK: - Room, Languages, Wake Words & Presence Sheet

private struct RoomVoiceSettingsSheet: View {
    @Environment(\.quackPalette) private var palette
    @Bindable var coordinator: FlockCoordinator
    let unit: SavedUnit
    let onDismiss: () -> Void

    @State private var editingAIProvider: AIProviderStatus?

    private let supportedLanguages: [(code: String, label: String)] = [
        ("en", "English"),
        ("he", "Hebrew"),
        ("ru", "Russian"),
        ("it", "Italian")
    ]

    private var state: CompanionStateResponse? {
        coordinator.state(for: unit.id)
    }

    private var settings: DeviceSettingsSnapshot {
        state?.settings.settings ?? DeviceSettingsSnapshot()
    }

    var body: some View {
        NavigationStack {
            ZStack {
                palette.screenBg.color.ignoresSafeArea()
                ScrollView {
                    VStack(alignment: .leading, spacing: 14) {
                        // Spoken languages
                        QuackBentoCard(role: .panel) {
                            VStack(alignment: .leading, spacing: 10) {
                                QuackSectionEyebrow(title: "Spoken Languages")
                                LazyVGrid(columns: [GridItem(.flexible()), GridItem(.flexible())], spacing: 8) {
                                    ForEach(supportedLanguages, id: \.code) { lang in
                                        let active = settings.locale.spokenLanguages.contains(lang.code)
                                        QuackActionButton(
                                            title: lang.label,
                                            systemImage: active ? "checkmark" : nil,
                                            tone: active ? .sky : .panel,
                                            fullWidth: true,
                                            compact: true
                                        ) {
                                            Task {
                                                await coordinator.toggleSpokenLanguage(unit: unit, code: lang.code, enabled: !active)
                                            }
                                        }
                                    }
                                }
                            }
                        }

                        // Wake words & sensitivity
                        QuackBentoCard(role: .panel) {
                            VStack(alignment: .leading, spacing: 12) {
                                QuackSectionEyebrow(title: "Wake Sensitivity")
                                QuackSegmentedTrack(
                                    items: [
                                        QuackSegmentItem(id: "less", label: "Less"),
                                        QuackSegmentItem(id: "normal", label: "Normal"),
                                        QuackSegmentItem(id: "more", label: "More")
                                    ],
                                    selection: settings.wakeSensitivity,
                                    tone: .butter,
                                    keyHeight: 36
                                ) { sens in
                                    Task {
                                        await coordinator.patchSettings(unit: unit, args: ["wake_sensitivity": .string(sens)])
                                    }
                                }

                                if let models = state?.wake.models, !models.isEmpty {
                                    let activeCount = models.filter(\.active).count
                                    Divider().overlay(palette.ruleTop.color)
                                    ForEach(models) { model in
                                        Toggle(isOn: Binding(
                                            get: { model.active },
                                            set: { enabled in
                                                Task { await coordinator.toggleWakeWord(unit: unit, modelId: model.id, enabled: enabled) }
                                            }
                                        )) {
                                            VStack(alignment: .leading, spacing: 2) {
                                                Text(model.phrase).font(QuackFont.body())
                                                Text(model.engine.uppercased())
                                                    .font(QuackFont.caption())
                                                    .foregroundStyle(palette.idleInk.color)
                                            }
                                        }
                                        .tint(palette.butter.color)
                                        .disabled(model.active && activeCount <= 1)
                                    }
                                }
                            }
                        }

                        // Presence & Orientation
                        QuackBentoCard(role: .panel) {
                            VStack(alignment: .leading, spacing: 12) {
                                QuackSectionEyebrow(title: "Presence")
                                Toggle("Wake on approach", isOn: binding(\.presenceAutoWake, key: "presence_auto_wake"))
                                Toggle("Dark room sleep", isOn: binding(\.presenceDarkSleep, key: "presence_dark_sleep"))
                                Toggle("Wave gestures", isOn: binding(\.presenceWaveGestures, key: "presence_wave_gestures"))
                                Toggle("Morning weather", isOn: binding(\.morningWeatherEnabled, key: "morning_weather_enabled"))
                            }
                            .font(QuackFont.body())
                            .tint(palette.butter.color)
                        }

                        // Room Voice Route Override (Owner only — tucked here so everyday displays follow Home AI)
                        if state?.isOwner ?? false {
                            let home = coordinator.unitStore.home(for: unit)
                            let followingVoice = settings.isFollowingHomeVoice
                            let audit = coordinator.voiceAudit(for: unit)
                            QuackBentoCard(role: .panel) {
                                VStack(alignment: .leading, spacing: 12) {
                                    HStack {
                                        QuackSectionEyebrow(title: "Voice AI Override")
                                        Spacer()
                                        if let audit, audit.hasDrift {
                                            QuackStampBadge(
                                                text: "Out of Sync",
                                                color: QuackTokens.Semantic.warn.color
                                            )
                                        } else if let audit, !audit.isReady {
                                            QuackStampBadge(
                                                text: "Needs Setup",
                                                color: QuackTokens.Semantic.warn.color
                                            )
                                        } else {
                                            QuackStampBadge(
                                                text: followingVoice ? "Follows Home" : "Room Override",
                                                color: followingVoice ? QuackTokens.Semantic.ok.color : palette.butter.color
                                            )
                                        }
                                    }

                                    if let audit, audit.needsAttention {
                                        let hasLocalRt = state?.aiConfig?.hasLocalRealtime ?? false
                                        let hasLocalMod = state?.aiConfig?.hasLocalModular ?? false
                                        let hasLocalReady = hasLocalRt || hasLocalMod
                                        let needsOAuthNote = !audit.isReady && (audit.actualRoute == .openaiCodex || audit.actualRoute == .xaiGrok)
                                        VStack(alignment: .leading, spacing: 8) {
                                            HStack(alignment: .top, spacing: 8) {
                                                Image(systemName: "exclamationmark.triangle.fill")
                                                    .font(.system(size: 13, weight: .semibold))
                                                    .foregroundStyle(QuackTokens.Semantic.warn.color)
                                                    .padding(.top, 1)
                                                Text(
                                                    audit.hasDrift
                                                        ? "\(unit.friendlyName) is actually on \(audit.actualRoute.shortLabel)\(audit.isReady ? "" : " (not connected)") instead of \(home.name)'s \(audit.homeRoute?.shortLabel ?? "Home AI")."
                                                        : (needsOAuthNote
                                                            ? "\(unit.friendlyName) is on \(audit.actualRoute.shortLabel), which isn't signed in on this display yet (cloud OAuth signs in per display unless Tailscale HTTPS sync is enabled)."
                                                            : "\(unit.friendlyName) is on \(audit.actualRoute.shortLabel), which is not connected on this display.")
                                                )
                                                .font(QuackFont.caption())
                                                .foregroundStyle(QuackTokens.Semantic.warn.color)
                                                .fixedSize(horizontal: false, vertical: true)
                                            }
                                            if audit.hasDrift, let homeRoute = audit.homeRoute {
                                                QuackActionButton(
                                                    title: "Sync to \(home.name) (\(homeRoute.shortLabel))",
                                                    systemImage: "arrow.triangle.2.circlepath",
                                                    tone: .butter,
                                                    fullWidth: true,
                                                    compact: true
                                                ) {
                                                    Task {
                                                        _ = await coordinator.syncDisplayAIToHome(unit: unit)
                                                    }
                                                }
                                            }
                                            if !audit.isReady {
                                                if audit.actualRoute == .openaiCodex || audit.actualRoute == .auto {
                                                    QuackActionButton(
                                                        title: coordinator.isStartingVoiceDeviceSignIn == .openaiCodex
                                                            ? "Starting ChatGPT Sign-In..."
                                                            : "Sign in to ChatGPT on \(unit.friendlyName)",
                                                        systemImage: "person.badge.key.fill",
                                                        tone: .butter,
                                                        fullWidth: true,
                                                        compact: true,
                                                        isDisabled: coordinator.isStartingVoiceDeviceSignIn != nil
                                                    ) {
                                                        Task {
                                                            await coordinator.startVoiceDeviceSignIn(unit: unit, kind: .openaiCodex)
                                                        }
                                                    }
                                                } else if audit.actualRoute == .xaiGrok {
                                                    QuackActionButton(
                                                        title: coordinator.isStartingVoiceDeviceSignIn == .xaiOauth
                                                            ? "Starting xAI Sign-In..."
                                                            : "Sign in to xAI Grok on \(unit.friendlyName)",
                                                        systemImage: "person.badge.key.fill",
                                                        tone: .butter,
                                                        fullWidth: true,
                                                        compact: true,
                                                        isDisabled: coordinator.isStartingVoiceDeviceSignIn != nil
                                                    ) {
                                                        Task {
                                                            await coordinator.startVoiceDeviceSignIn(unit: unit, kind: .xaiOauth)
                                                        }
                                                    }
                                                } else if audit.actualRoute == .gemini {
                                                    QuackActionButton(
                                                        title: "Add Gemini Key on \(unit.friendlyName)",
                                                        systemImage: "key.fill",
                                                        tone: .butter,
                                                        fullWidth: true,
                                                        compact: true
                                                    ) {
                                                        editingAIProvider = state?.auth.providers.first(where: { $0.id.lowercased() == "gemini" })
                                                            ?? AIProviderStatus(id: "gemini", label: "Google Gemini", configured: false, source: nil, hint: nil, updatedAt: nil)
                                                    }
                                                }

                                                if hasLocalReady && audit.actualRoute != .localRealtime && audit.actualRoute != .localModular {
                                                    let localMode = hasLocalRt ? "local_realtime" : "local_modular"
                                                    let localLabel = hasLocalRt ? "Local Realtime" : "Local Modular"
                                                    QuackActionButton(
                                                        title: "Use \(localLabel) on \(unit.friendlyName)",
                                                        systemImage: "desktopcomputer",
                                                        tone: .panel,
                                                        fullWidth: true,
                                                        compact: true
                                                    ) {
                                                        Task {
                                                            await coordinator.setRoomVoiceOverride(unit: unit, voiceProvider: localMode)
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                        .padding(10)
                                        .frame(maxWidth: .infinity, alignment: .leading)
                                        .background(
                                            QuackTokens.Semantic.warn.color.opacity(0.12),
                                            in: RoundedRectangle(cornerRadius: QuackTokens.Radii.track, style: .continuous)
                                        )
                                    }

                                    Toggle(isOn: Binding(
                                        get: { followingVoice },
                                        set: { follow in
                                            Task {
                                                await coordinator.setRoomOverrides(
                                                    unit: unit,
                                                    keys: [.voiceProvider],
                                                    enabled: !follow
                                                )
                                            }
                                        }
                                    )) {
                                        VStack(alignment: .leading, spacing: 2) {
                                            Text("Follow \(home.name) AI")
                                                .font(QuackFont.body())
                                            Text(followingVoice
                                                ? "Active on \(unit.friendlyName): \(VoiceRoutingOption.parse(settings.voiceProvider).shortLabel)"
                                                : "Pin a custom voice route just on \(unit.friendlyName)")
                                                .font(QuackFont.caption())
                                                .foregroundStyle(palette.idleInk.color)
                                        }
                                    }
                                    .tint(palette.butter.color)

                                    if !followingVoice {
                                        let currentRoute = VoiceRoutingOption.parse(settings.voiceProvider)
                                        VStack(alignment: .leading, spacing: 8) {
                                            ForEach(VoiceRoutingOption.allCases) { option in
                                                let selected = option == currentRoute
                                                Button {
                                                    Task {
                                                        await coordinator.setRoomVoiceOverride(unit: unit, voiceProvider: option.rawValue)
                                                    }
                                                } label: {
                                                    HStack(spacing: 10) {
                                                        Image(systemName: selected ? "checkmark.circle.fill" : "circle")
                                                            .foregroundStyle(selected ? palette.butter.color : palette.idleInk.color)
                                                        Text(option.displayName)
                                                            .font(QuackFont.subheadline())
                                                            .foregroundStyle(palette.inkWhite.color)
                                                            .multilineTextAlignment(.leading)
                                                        Spacer()
                                                    }
                                                    .padding(.vertical, 6)
                                                }
                                                .buttonStyle(.plain)
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    .padding(18)
                }
            }
            .navigationTitle("Room & Voice")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button("Done", action: onDismiss)
                }
            }
        }
        .sheet(item: Binding(
            get: {
                coordinator.activeVoiceDeviceChallengeUnitId == unit.id
                    ? coordinator.activeVoiceDeviceChallenge
                    : nil
            },
            set: { if $0 == nil { coordinator.dismissVoiceDeviceChallenge() } }
        )) { challenge in
            VoiceDeviceSignInSheet(
                challenge: challenge,
                unitName: unit.friendlyName,
                statusText: coordinator.voiceDeviceSignInStatus ?? "Waiting for sign-in...",
                onPoll: { pollImmediately in
                    await coordinator.pollVoiceDeviceSignIn(
                        unit: unit,
                        challenge: challenge,
                        pollImmediately: pollImmediately
                    )
                },
                onCheckNow: {
                    await coordinator.checkVoiceDeviceSignInNow(unit: unit, challenge: challenge)
                },
                onCancel: { coordinator.dismissVoiceDeviceChallenge() }
            )
            .environment(\.quackPalette, palette)
        }
        .sheet(item: $editingAIProvider) { provider in
            AIKeyEntrySheet(
                provider: provider,
                onSave: { key in
                    Task {
                        let ok = await coordinator.saveAIProviderKey(unit: unit, providerId: provider.id, apiKey: key)
                        if ok { editingAIProvider = nil }
                    }
                },
                onDisconnect: {
                    editingAIProvider = nil
                    Task { await coordinator.disconnectAIProvider(unit: unit, providerId: provider.id) }
                },
                onCancel: { editingAIProvider = nil }
            )
            .environment(\.quackPalette, palette)
        }
        .presentationDetents([.large])
        .presentationCornerRadius(QuackTokens.Radii.screen)
    }

    private func binding(_ keyPath: KeyPath<DeviceSettingsSnapshot, Bool>, key: String) -> Binding<Bool> {
        Binding(
            get: { settings[keyPath: keyPath] },
            set: { newVal in
                Task { await coordinator.patchSettings(unit: unit, args: [key: .bool(newVal)]) }
            }
        )
    }
}
