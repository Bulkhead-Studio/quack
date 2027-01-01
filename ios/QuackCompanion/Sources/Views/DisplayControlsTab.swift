// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import QuackKit
import SwiftUI

// MARK: - Room controls

/// Home and a room share the same level, mute action and final slider commit.
struct RoomVolumeControl<Heading: View>: View {
    @Environment(\.quackPalette) private var palette
    @Bindable var coordinator: FlockCoordinator
    let unit: SavedUnit
    var compact = false
    var onEditingChanged: (Bool) -> Void = { _ in }
    @ViewBuilder var heading: (Int, Bool) -> Heading

    @State private var volume: Double?
    @State private var dragging = false

    var body: some View {
        if let settings = coordinator.state(for: unit.id)?.settings.settings {
            let level = Binding(
                get: { volume ?? Double(settings.volume) },
                set: { volume = $0 }
            )
            let muted = settings.muted
            VStack(alignment: .leading, spacing: 0) {
                HStack(spacing: 10) {
                    heading(Int(level.wrappedValue.rounded()), muted)
                        .frame(maxWidth: .infinity, alignment: .leading)
                    Button {
                        Task { await coordinator.patchSettings(unit: unit, args: ["muted": .bool(!muted)]) }
                    } label: {
                        Group {
                            if compact {
                                Image(systemName: muted ? "speaker.slash.fill" : "speaker.wave.2.fill")
                                    .font(.body.weight(.semibold))
                            } else {
                                Text(muted ? "Unmute" : "Mute")
                                    .font(QuackFont.keyLabel())
                                    .padding(.horizontal, 10)
                            }
                        }
                        .foregroundStyle(muted ? palette.butterInk.color : palette.inkWhite.color)
                        .frame(minWidth: 44, minHeight: 44)
                        .background(muted ? palette.butter.color : palette.raisedBg.color,
                                    in: RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous))
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel((muted ? "Unmute " : "Mute ") + unit.friendlyName)
                }
                QuackSliderRow(
                    label: muted ? "Volume · Muted" : "Volume",
                    systemImage: muted ? "speaker.slash.fill" : "speaker.wave.2.fill",
                    value: level, range: 0...100, tint: palette.coolAccent.color,
                    showsReadout: !compact, controlName: "Volume in \(unit.friendlyName)",
                    onLiveChange: { value in
                        Task { await coordinator.patchSettingsLive(unit: unit, args: ["volume": .int(value)]) }
                    },
                    onEditingChanged: { editing in
                        dragging = editing
                        onEditingChanged(editing)
                    }
                ) { value in
                    Task {
                        await coordinator.patchSettings(unit: unit, args: ["volume": .int(value)])
                        if !dragging, volume == Double(value) { volume = nil }
                    }
                }
            }
            .onChange(of: settings.volume) { _, _ in
                if !dragging { volume = nil }
            }
        }
    }
}

struct DisplayQuickControls: View {
    @Environment(\.quackPalette) private var palette
    @Environment(\.scenePhase) private var scenePhase
    @Bindable var coordinator: FlockCoordinator
    let unit: SavedUnit

    @State private var brightness: Double = 80
    @State private var isDraggingBrightness = false
    @State private var isDraggingVolume = false

    private var settings: DeviceSettingsSnapshot {
        coordinator.state(for: unit.id)?.settings.settings ?? DeviceSettingsSnapshot()
    }

    var body: some View {
        VStack(spacing: 14) {
            QuackBentoCard(role: .panel, padding: 16) {
                VStack(alignment: .leading, spacing: 12) {
                    RoomVolumeControl(coordinator: coordinator, unit: unit, onEditingChanged: { isDraggingVolume = $0 }) { _, _ in
                        Text("Sound & display").font(QuackFont.headline())
                    }
                    QuackSliderRow(
                        label: "Brightness", systemImage: "sun.max.fill",
                        value: $brightness, range: 5...100, tint: palette.warmAccent.color,
                        controlName: "Brightness in \(unit.friendlyName)",
                        onLiveChange: { live in
                            Task { await coordinator.patchSettingsLive(unit: unit, args: ["brightness": .int(live)]) }
                        },
                        onEditingChanged: { isDraggingBrightness = $0 }
                    ) { value in
                        Task { await coordinator.patchSettings(unit: unit, args: ["brightness": .int(value)]) }
                    }
                }
            }
            QuackBentoCard(role: .panel, padding: 16) {
                VStack(alignment: .leading, spacing: 8) {
                    Text("Focus").font(QuackFont.headline())
                    QuackSegmentedTrack(
                        items: QuackFocusMode.allCases.map { QuackSegmentItem(id: $0, label: $0.displayName) },
                        selection: settings.resolvedFocus, tone: .butter, keyHeight: 40
                    ) { mode in
                        Task { await coordinator.setFocus(unit: unit, mode: mode) }
                    }
                }
            }
        }
        .disabled(coordinator.state(for: unit.id) == nil || coordinator.authExpiredUnitIds.contains(unit.id))
        .onAppear { brightness = Double(settings.brightness) }
        .onChange(of: settings.brightness) { _, newValue in
            if !isDraggingBrightness { brightness = Double(newValue) }
        }
        .task(id: scenePhase == .active ? "\(unit.id):\(coordinator.unitStore.tokenVersion):\(coordinator.authExpiredUnitIds.contains(unit.id))" : nil) {
            guard scenePhase == .active else { return }
            await coordinator.observeControls(unit: unit) {
                !isDraggingBrightness && !isDraggingVolume
            }
        }
    }
}

// MARK: - Weather City Sheet

struct WeatherCitySheet: View {
    @Environment(\.quackPalette) private var palette
    let roomName: String
    @State private var city: String
    @State private var automatic: Bool
    let onSave: (String) -> Void
    let onResetAuto: () -> Void
    let onCancel: () -> Void

    init(roomName: String, currentCity: String, onSave: @escaping (String) -> Void, onResetAuto: @escaping () -> Void, onCancel: @escaping () -> Void) {
        self.roomName = roomName
        _city = State(initialValue: currentCity)
        _automatic = State(initialValue: currentCity.isEmpty)
        self.onSave = onSave
        self.onResetAuto = onResetAuto
        self.onCancel = onCancel
    }

    var body: some View {
        NavigationStack {
            ZStack {
                palette.screenBg.color.ignoresSafeArea()
                ScrollView {
                    VStack(spacing: 18) {
                        Image(systemName: "sun.max")
                            .font(.system(size: 32))
                            .foregroundStyle(palette.warmAccent.color)
                            .padding(14)
                            .background(palette.raisedBg.color, in: Circle())
                            .accessibilityHidden(true)
                        Text("Weather for \(roomName)")
                            .font(QuackFont.title())
                            .multilineTextAlignment(.center)
                        QuackBentoCard(role: .panel) {
                            VStack(alignment: .leading, spacing: 12) {
                                QuackSegmentedTrack(
                                    items: [
                                        QuackSegmentItem(id: true, label: "Automatic"),
                                        QuackSegmentItem(id: false, label: "Choose city")
                                    ],
                                    selection: automatic, tone: .butter
                                ) { automatic = $0 }
                                if automatic {
                                    Text("Use this display’s automatic location.")
                                        .font(QuackFont.subheadline())
                                        .foregroundStyle(palette.idleInk.color)
                                } else {
                                    TextField("City", text: $city)
                                        .accessibilityLabel("City")
                                        .textContentType(.addressCity)
                                        .textFieldStyle(.plain)
                                        .font(QuackFont.body())
                                        .padding(12)
                                        .background(palette.trackBg.color,
                                                    in: RoundedRectangle(cornerRadius: QuackTokens.Radii.control))
                                }
                            }
                        }
                        let selection = city.trimmingCharacters(in: .whitespacesAndNewlines)
                        QuackActionButton(
                            title: "Save for \(roomName)", tone: .butter, fullWidth: true,
                            isDisabled: !automatic && selection.isEmpty
                        ) {
                            if automatic { onResetAuto() } else { onSave(selection) }
                        }
                    }
                    .padding(18)
                }
            }
            .navigationTitle("Weather location")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) { Button("Cancel", action: onCancel) }
            }
        }
        .presentationDetents([.medium, .large])
        .presentationCornerRadius(QuackTokens.Radii.screen)
    }
}

// MARK: - Room Voice, Languages, Wake Words & Presence Detail (Pushed)

struct RoomVoiceSettingsView: View {
    @Environment(\.quackPalette) private var palette
    @Bindable var coordinator: FlockCoordinator
    let unit: SavedUnit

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

    private var home: QuackHome {
        coordinator.unitStore.home(for: unit)
    }

    private var voiceAudit: DisplayVoiceAudit? {
        coordinator.voiceAudit(for: unit)
    }

    var body: some View {
        QuackRoomPage(coordinator: coordinator) {
            QuackSectionEyebrow(title: "\(unit.friendlyName) only")

            // Spoken languages
            QuackBentoCard(role: .panel) {
                VStack(alignment: .leading, spacing: 10) {
                    QuackSectionEyebrow(title: "Spoken languages")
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
                    QuackSectionEyebrow(title: "Wake sensitivity")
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

                    Text("More sensitivity helps Quack hear quieter wake words.")
                        .font(QuackFont.caption())
                        .foregroundStyle(palette.idleInk.color)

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
                            .frame(minHeight: 44)
                            .contentShape(Rectangle())
                            .tint(palette.warmAccent.color)
                            .disabled(model.active && activeCount <= 1)
                        }
                    }
                }
            }
        } secondary: {
            QuackBentoCard(role: .panel) {
                VStack(alignment: .leading, spacing: 12) {
                    QuackSectionEyebrow(title: "Voice feedback")
                    feedbackToggle(
                        "Wake sound", detail: "When Quack hears the wake word",
                        isOn: binding(\.wakeChime, key: "wake_chime")
                    )
                    feedbackToggle(
                        "Thinking sound", detail: "When a reply takes a moment",
                        isOn: binding(\.thinkingChime, key: "thinking_chime")
                    )
                    feedbackToggle(
                        "Conversation ended", detail: "When Quack stops listening for a follow-up",
                        isOn: binding(\.conversationEndChime, key: "conversation_end_chime")
                    )
                }
                .tint(palette.warmAccent.color)
            }

            // Presence & Orientation
            QuackBentoCard(role: .panel) {
                VStack(alignment: .leading, spacing: 12) {
                    QuackSectionEyebrow(title: "Presence")
                    Toggle("Auto wake", isOn: binding(\.presenceAutoWake, key: "presence_auto_wake"))
                        .frame(minHeight: 44)
                    Toggle("Sleep when dark or empty", isOn: binding(\.presenceDarkSleep, key: "presence_dark_sleep"))
                        .frame(minHeight: 44)
                    Toggle("Wave to snooze", isOn: binding(\.presenceWaveGestures, key: "presence_wave_gestures"))
                        .frame(minHeight: 44)
                    Toggle("Morning weather", isOn: binding(\.morningWeatherEnabled, key: "morning_weather_enabled"))
                        .frame(minHeight: 44)
                }
                .font(QuackFont.body())
                .tint(palette.warmAccent.color)
            }

            if state?.isOwner == true {
                providerCards
            }
        }
        .refreshable {
            await coordinator.refreshUnit(unit, includeSecondary: true)
        }
        .navigationTitle("Voice & Presence")
        .navigationBarTitleDisplayMode(.inline)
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
                displayNames: coordinator.aiDisplayNames(for: unit),
                onSave: { key in
                    let ok = await coordinator.saveAIProviderKey(unit: unit, providerId: provider.id, apiKey: key)
                    if ok {
                        editingAIProvider = nil
                    }
                    return ok
                },
                onDisconnect: {
                    editingAIProvider = nil
                    Task { await coordinator.disconnectAIProvider(unit: unit, providerId: provider.id) }
                },
                onCancel: { editingAIProvider = nil }
            )
            .environment(\.quackPalette, palette)
        }
    }

    @ViewBuilder
    private var providerCards: some View {
        voiceRouteOverrideCard
        if let raw = settings.imageProvider, let current = ImageProviderOption(rawValue: raw) {
            QuackBentoCard(role: .panel) {
                ImageProviderPicker(current: current) { option in
                    Task { await coordinator.patchSettings(unit: unit, args: option.settingsPatch) }
                }
            }
        }
    }

    private var voiceRouteOverrideCard: some View {
        let followingVoice = settings.isFollowingHomeVoice
        let audit = voiceAudit
        return QuackBentoCard(role: .panel) {
            VStack(alignment: .leading, spacing: 12) {
                HStack {
                    QuackSectionEyebrow(title: "Voice Service")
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
                            color: followingVoice ? QuackTokens.Semantic.ok.color : palette.warmAccent.color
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
                                    ? "\(unit.friendlyName) uses \(audit.actualRoute.shortLabel). Sync to match \(home.name)."
                                    : (needsOAuthNote
                                        ? "Sign in to \(audit.actualRoute.shortLabel) on \(unit.friendlyName)."
                                        : "Connect \(audit.actualRoute.shortLabel) on \(unit.friendlyName).")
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
                                let localLabel = hasLocalRt ? "Live Voice" : "Custom Voice"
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
                            : "Choose a voice for \(unit.friendlyName)")
                            .font(QuackFont.caption())
                            .foregroundStyle(palette.idleInk.color)
                    }
                }
                .tint(palette.warmAccent.color)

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
                                        .foregroundStyle(selected ? palette.warmAccent.color : palette.idleInk.color)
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

    private func feedbackToggle(_ title: LocalizedStringKey, detail: LocalizedStringKey, isOn: Binding<Bool>) -> some View {
        Toggle(isOn: isOn) {
            VStack(alignment: .leading, spacing: 2) {
                Text(title).font(QuackFont.body())
                Text(detail)
                    .font(QuackFont.caption())
                    .foregroundStyle(palette.idleInk.color)
            }
        }
        .frame(minHeight: 44)
        .contentShape(Rectangle())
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

private struct ImageProviderPicker: View {
    @Environment(\.quackPalette) private var palette
    @Environment(\.locale) private var locale
    let current: ImageProviderOption
    let select: @MainActor @Sendable (ImageProviderOption) -> Void

    private var copy: (title: String, automatic: String, hint: String) {
        let title: String
        let automatic: String
        let hint: String
        switch locale.language.languageCode?.identifier {
        case "he":
            title = "יצירת תמונות"
            automatic = "אוטומטי"
            hint = switch current {
            case .auto: "הצג משתמש בשירותי התמונות שהוגדרו. כדי להשתמש ב־Grok Imagine יש לבחור בו כאן."
            case .gemini: "התמונות נוצרות באמצעות מפתח ה־API של Gemini בצג הזה."
            case .openai: "יצירת תמונות ובדיקת הבטיחות שלהן מחויבות דרך מפתח ה־API של OpenAI, בנפרד מ־ChatGPT Live."
            case .xai: "יצירת תמונות משתמשת במכסה של חשבון Grok המחובר לצג הזה. הקול לא ישתנה."
            }
        case "ru":
            title = "Изображения"
            automatic = "Авто"
            hint = switch current {
            case .auto: "Экран использует настроенные сервисы. Для Grok Imagine выберите его здесь."
            case .gemini: "Для изображений нужен ключ API Gemini на этом экране."
            case .openai: "Создание и проверка изображений оплачиваются через API OpenAI отдельно от ChatGPT Live."
            case .xai: "Используется лимит изображений подключённого аккаунта Grok. Голос не изменится."
            }
        case "it":
            title = "Immagini"
            automatic = "Auto"
            hint = switch current {
            case .auto: "Usa i servizi configurati su questo schermo. Seleziona Grok Imagine per usarlo."
            case .gemini: "Usa la chiave API Gemini di questo schermo per le immagini."
            case .openai: "La creazione e la verifica delle immagini richiedono una chiave API OpenAI con addebiti separati da ChatGPT Live."
            case .xai: "Usa la quota immagini dell’account Grok collegato a questo schermo. La voce non cambia."
            }
        default:
            title = "Images"
            automatic = "Auto"
            hint = switch current {
            case .auto: "Choose Grok Imagine to use your Grok allowance."
            case .gemini: "Uses this display’s Gemini API key for pictures."
            case .openai: "OpenAI bills images and safety checks separately from ChatGPT."
            case .xai: "Uses your Grok image allowance. Voice stays the same."
            }
        }
        return (title, automatic, hint)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            LabeledContent(copy.title) {
                Picker(copy.title, selection: Binding(get: { current }, set: select)) {
                    Text(copy.automatic).tag(ImageProviderOption.auto)
                    Text("Gemini").tag(ImageProviderOption.gemini)
                    Text("OpenAI").tag(ImageProviderOption.openai)
                    Text("Grok Imagine").tag(ImageProviderOption.xai)
                }
                .accessibilityIdentifier("image-provider")
                .labelsHidden()
                .pickerStyle(.menu)
                .tint(palette.warmAccent.color)
            }
            Text(copy.hint)
                .font(QuackFont.caption())
                .foregroundStyle(palette.idleInk.color)
                .fixedSize(horizontal: false, vertical: true)
        }
    }
}
