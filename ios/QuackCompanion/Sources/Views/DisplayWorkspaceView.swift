// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import QuackKit
import SwiftUI

/// Input contract for deep links and demo launch flags targeting a display workspace.
enum DisplayWorkspaceTab: String, CaseIterable, Hashable, Identifiable {
    case controls
    case look
    case activity
    case media
    case roomVoice = "room-voice"

    var id: String { rawValue }

    var initialDestination: DisplayDestination? {
        switch self {
        case .controls: nil
        case .look: .lookAndPhotos
        case .activity: .activity
        case .media: .media
        case .roomVoice: .roomVoice
        }
    }
}

/// Pushed destinations reachable directly from a single display workspace.
enum DisplayDestination: Hashable {
    case roomVoice
    case lookAndPhotos
    case media
    case activity
    case logs
}

/// Pure, testable trailing summary + warning precedence helpers for workspace rows.
struct DisplayWorkspaceRowSummary: Equatable {
    let text: String?
    let isWarning: Bool

    static func voice(
        state: CompanionStateResponse?,
        audit: DisplayVoiceAudit?,
        homeName: String,
        isLoading: Bool,
        isOnline: Bool
    ) -> DisplayWorkspaceRowSummary {
        guard let state else {
            return DisplayWorkspaceRowSummary(text: isLoading ? "Syncing…" : (isOnline ? "Loading…" : "Offline"), isWarning: false)
        }
        let settings = state.settings.settings
        if state.isOwner {
            let actual = VoiceRoutingOption.parse(settings.voiceProvider).shortLabel
            if let audit {
                if audit.hasDrift {
                    return DisplayWorkspaceRowSummary(text: "Out of sync", isWarning: true)
                }
                if !audit.isReady {
                    return DisplayWorkspaceRowSummary(text: "Needs setup", isWarning: true)
                }
            }
            let scope = settings.isFollowingHomeVoice ? homeName : "Custom"
            return DisplayWorkspaceRowSummary(text: "\(scope) · \(actual)", isWarning: false)
        }
        let langs = settings.locale.spokenLanguages.map { $0.uppercased() }.joined(separator: " · ")
        return DisplayWorkspaceRowSummary(text: langs.isEmpty ? "Default" : langs, isWarning: false)
    }

    static func weather(state: CompanionStateResponse?) -> DisplayWorkspaceRowSummary {
        let city = state?.settings.settings.weatherLocationName?.trimmingCharacters(in: .whitespacesAndNewlines)
        if let city, !city.isEmpty {
            return DisplayWorkspaceRowSummary(text: city, isWarning: false)
        }
        return DisplayWorkspaceRowSummary(text: "Automatic", isWarning: false)
    }

    static func look(
        state: CompanionStateResponse?,
        effectivePalette: QuackPaletteID,
        isLoading: Bool,
        isOnline: Bool
    ) -> DisplayWorkspaceRowSummary {
        guard let state else {
            return DisplayWorkspaceRowSummary(text: isLoading ? "Syncing…" : (isOnline ? "Loading…" : "Offline"), isWarning: false)
        }
        let settings = state.settings.settings
        let saver = state.screensaver
        if saver.active {
            return DisplayWorkspaceRowSummary(
                text: saver.photoCount > 0 ? "Frame on · \(saver.photoCount) photos" : "Frame on",
                isWarning: false
            )
        }
        let themeLabel = settings.isFollowingHomeLook
            ? effectivePalette.displayName
            : "Custom · \(effectivePalette.displayName)"
        if saver.photoCount > 0 {
            return DisplayWorkspaceRowSummary(text: "\(themeLabel) · \(saver.photoCount) photos", isWarning: false)
        }
        return DisplayWorkspaceRowSummary(text: themeLabel, isWarning: false)
    }

    static func media(
        state: CompanionStateResponse?,
        policy: YouTubePolicySnapshot?,
        lounge: YouTubeLoungeStatus?,
        isLoading: Bool,
        isOnline: Bool
    ) -> DisplayWorkspaceRowSummary {
        guard let state else {
            return DisplayWorkspaceRowSummary(text: isLoading ? "Syncing…" : (isOnline ? "Loading…" : "Offline"), isWarning: false)
        }
        if state.isOwner {
            guard let policy else {
                if let lounge {
                    return DisplayWorkspaceRowSummary(text: lounge.connected ? "TV Connected" : "Standard", isWarning: false)
                }
                return DisplayWorkspaceRowSummary(text: isLoading ? "Loading…" : "Standard", isWarning: false)
            }
            if let reason = policy.status.blockedReason, !reason.isEmpty {
                return DisplayWorkspaceRowSummary(text: YouTubeKidsModeSection.formatBlockedReason(reason), isWarning: true)
            }
            if policy.status.unlockedForToday {
                return DisplayWorkspaceRowSummary(text: "Unlocked today", isWarning: false)
            }
            if policy.room.kidsModeEnabled {
                if policy.room.dailyLimitMins <= 0 {
                    return DisplayWorkspaceRowSummary(text: "Kids · Unlimited", isWarning: false)
                }
                if let rem = policy.status.remainingMinutesToday {
                    return DisplayWorkspaceRowSummary(text: "\(rem) min left", isWarning: rem == 0)
                }
                return DisplayWorkspaceRowSummary(text: "Kids Mode", isWarning: false)
            }
            return DisplayWorkspaceRowSummary(text: "Standard", isWarning: false)
        }
        if let lounge {
            return DisplayWorkspaceRowSummary(text: lounge.connected ? "TV Connected" : "Ready", isWarning: false)
        }
        return DisplayWorkspaceRowSummary(text: "TV Link", isWarning: false)
    }

    static func activity(
        state: CompanionStateResponse?,
        events: EventBusSnapshot,
        isLoading: Bool,
        isOnline: Bool
    ) -> DisplayWorkspaceRowSummary {
        if let peers = state?.family.peers,
           peers.contains(where: { !($0.lastSyncError ?? "").isEmpty }) {
            return DisplayWorkspaceRowSummary(text: "Sync error", isWarning: true)
        }
        if state == nil {
            return DisplayWorkspaceRowSummary(text: isLoading ? "Syncing…" : (isOnline ? "Loading…" : "Offline"), isWarning: false)
        }
        if events.totalPublished > 0 {
            return DisplayWorkspaceRowSummary(text: "\(events.totalPublished) events", isWarning: false)
        }
        return DisplayWorkspaceRowSummary(text: "Up to date", isWarning: false)
    }
}

struct DisplayWorkspaceView: View {
    @Environment(\.quackPalette) private var palette
    @Environment(\.quackStill) private var isStill

    @Bindable var coordinator: FlockCoordinator
    let unit: SavedUnit
    let initialTab: DisplayWorkspaceTab
    let routeToken: Int

    @State private var activeDestination: DisplayDestination?
    @State private var appliedRouteSeedKey: String?
    @State private var showWeatherSheet = false
    @State private var repairTarget: DiscoveredUnit?

    init(
        coordinator: FlockCoordinator,
        unit: SavedUnit,
        initialTab: DisplayWorkspaceTab = .controls,
        routeToken: Int = 0
    ) {
        self.coordinator = coordinator
        self.unit = unit
        self.initialTab = initialTab
        self.routeToken = routeToken
    }

    private var routeSeedKey: String {
        "\(unit.id)-\(initialTab.rawValue)-\(routeToken)"
    }

    private var currentUnit: SavedUnit {
        coordinator.unitStore.savedUnits.first(where: { $0.id == unit.id }) ?? unit
    }

    private var owningHome: QuackHome {
        coordinator.unitStore.home(for: currentUnit)
    }

    private var liveState: CompanionStateResponse? {
        coordinator.state(for: unit.id)
    }

    private var settings: DeviceSettingsSnapshot {
        liveState?.settings.settings ?? DeviceSettingsSnapshot()
    }

    private var isOwner: Bool {
        liveState?.isOwner ?? false
    }

    private var isLoading: Bool {
        coordinator.isInitialLoading(unitId: unit.id)
    }

    private var isOnline: Bool {
        coordinator.unitStore.isOnline(currentUnit, discovered: coordinator.discovery.discoveredUnits)
            || liveState != nil
    }

    var body: some View {
        ZStack {
            palette.screenBg.color
                .ignoresSafeArea()

            ScrollView {
                VStack(alignment: .leading, spacing: 14) {
                    if coordinator.authExpiredUnitIds.contains(unit.id) {
                        sessionExpiredBanner
                    }

                    QuackCoordinatorNotices(coordinator: coordinator)

                    // Single unified daily controls panel (Focus + Brightness + Volume/Mute)
                    DisplayQuickControls(coordinator: coordinator, unit: currentUnit)

                    // Progressive-disclosure destinations (zero features removed)
                    destinationsCard
                }
                .padding(.horizontal, 18)
                .padding(.top, 14)
                .padding(.bottom, 24)
            }
            .refreshable {
                await coordinator.refreshUnit(currentUnit, includeSecondary: true)
            }
        }
        .navigationTitle(currentUnit.friendlyName)
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            ToolbarItem(placement: .topBarTrailing) {
                statusPill
            }
        }
        .navigationDestination(item: $activeDestination) { destination in
            switch destination {
            case .roomVoice:
                RoomVoiceSettingsView(coordinator: coordinator, unit: currentUnit)
                    .environment(\.quackPalette, palette)
                    .environment(\.quackStill, isStill)
            case .lookAndPhotos:
                DisplayLookAndPhotosTab(coordinator: coordinator, unit: currentUnit)
                    .environment(\.quackPalette, palette)
                    .environment(\.quackStill, isStill)
            case .media:
                YouTubeKidsModeSection(coordinator: coordinator, unit: currentUnit)
                    .environment(\.quackPalette, palette)
                    .environment(\.quackStill, isStill)
            case .activity:
                VersionHistoryTab(coordinator: coordinator, unit: currentUnit)
                    .environment(\.quackPalette, palette)
                    .environment(\.quackStill, isStill)
            case .logs:
                DeviceLogsView(
                    coordinator: coordinator,
                    initialUnit: currentUnit,
                    homeId: currentUnit.homeId
                )
                .environment(\.quackPalette, palette)
                .environment(\.quackStill, isStill)
            }
        }
        .sheet(isPresented: $showWeatherSheet) {
            WeatherCitySheet(
                currentCity: settings.weatherLocationName ?? "",
                onSave: { city in
                    showWeatherSheet = false
                    Task { await coordinator.setWeatherLocation(unit: currentUnit, location: city) }
                },
                onResetAuto: {
                    showWeatherSheet = false
                    Task { await coordinator.setWeatherLocation(unit: currentUnit, location: "auto") }
                },
                onCancel: { showWeatherSheet = false }
            )
            .environment(\.quackPalette, palette)
        }
        .sheet(item: $repairTarget) { target in
            PairingSheetView(coordinator: coordinator, unit: target) { paired in
                repairTarget = nil
                Task { await coordinator.handleUnitPaired(paired) }
            } onCancel: {
                repairTarget = nil
            }
            .environment(\.quackPalette, palette)
            .environment(\.quackStill, isStill)
        }
        .task(id: unit.id) {
            if !coordinator.isDemoMode {
                await coordinator.refreshUnit(currentUnit, includeSecondary: true)
            }
        }
        .onAppear {
            applyInitialDestinationIfNeeded()
        }
        .onChange(of: routeSeedKey) { _, _ in
            applyInitialDestinationIfNeeded()
        }
    }

    private func applyInitialDestinationIfNeeded() {
        guard appliedRouteSeedKey != routeSeedKey else { return }
        appliedRouteSeedKey = routeSeedKey
        activeDestination = initialTab.initialDestination
    }

    private var destinationsCard: some View {
        let voiceSummary = DisplayWorkspaceRowSummary.voice(
            state: liveState,
            audit: coordinator.voiceAudit(for: currentUnit),
            homeName: owningHome.name,
            isLoading: isLoading,
            isOnline: isOnline
        )
        let weatherSummary = DisplayWorkspaceRowSummary.weather(state: liveState)
        let lookSummary = DisplayWorkspaceRowSummary.look(
            state: liveState,
            effectivePalette: coordinator.effectivePalette(for: currentUnit),
            isLoading: isLoading,
            isOnline: isOnline
        )
        let mediaSummary = DisplayWorkspaceRowSummary.media(
            state: liveState,
            policy: coordinator.youtubePolicy(for: unit.id),
            lounge: coordinator.youtubeLounge(for: unit.id),
            isLoading: isLoading,
            isOnline: isOnline
        )
        let activitySummary = DisplayWorkspaceRowSummary.activity(
            state: liveState,
            events: coordinator.events(for: unit.id),
            isLoading: isLoading,
            isOnline: isOnline
        )

        return QuackBentoCard(role: .panel, padding: 14) {
            VStack(spacing: 0) {
                Button {
                    activeDestination = .roomVoice
                } label: {
                    QuackDestinationRow(
                        title: "Voice & Presence",
                        systemImage: "waveform",
                        value: voiceSummary.text,
                        isWarning: voiceSummary.isWarning
                    )
                }
                .buttonStyle(.plain)

                rowDivider

                Button {
                    showWeatherSheet = true
                } label: {
                    QuackDestinationRow(
                        title: "Weather",
                        systemImage: "cloud.sun.fill",
                        value: weatherSummary.text
                    )
                }
                .buttonStyle(.plain)

                rowDivider

                Button {
                    activeDestination = .lookAndPhotos
                } label: {
                    QuackDestinationRow(
                        title: "Look & Photos",
                        systemImage: "paintpalette.fill",
                        value: lookSummary.text
                    )
                }
                .buttonStyle(.plain)

                rowDivider

                Button {
                    activeDestination = .media
                } label: {
                    QuackDestinationRow(
                        title: isOwner ? "YouTube & Kids Mode" : "YouTube",
                        systemImage: "play.tv.fill",
                        value: mediaSummary.text,
                        isWarning: mediaSummary.isWarning
                    )
                }
                .buttonStyle(.plain)

                rowDivider

                Button {
                    activeDestination = .activity
                } label: {
                    QuackDestinationRow(
                        title: "Activity & Device",
                        systemImage: "waveform.path.ecg",
                        value: activitySummary.text,
                        isWarning: activitySummary.isWarning
                    )
                }
                .buttonStyle(.plain)

                rowDivider

                Button {
                    activeDestination = .logs
                } label: {
                    QuackDestinationRow(
                        title: "Logs & Voice Traces",
                        systemImage: "doc.text.magnifyingglass",
                        iconTint: QuackTokens.Semantic.cool.color
                    )
                }
                .buttonStyle(.plain)
            }
        }
    }

    private var rowDivider: some View {
        Rectangle()
            .fill(palette.ruleTop.color)
            .frame(height: 1)
            .padding(.leading, 36)
    }

    @ViewBuilder
    private var statusPill: some View {
        let (label, dotColor): (String, Color) = {
            if isLoading {
                return ("Syncing", palette.butter.color)
            } else if !isOnline {
                return ("Offline", palette.idleInk.color)
            } else {
                return ("Live", QuackTokens.Semantic.ok.color)
            }
        }()

        let content = HStack(spacing: 6) {
            if isLoading {
                ProgressView()
                    .controlSize(.mini)
                    .tint(palette.butter.color)
                    .frame(width: 7, height: 7)
            } else {
                QuackLiveDot(color: dotColor, size: 7)
            }
            Text(label)
                .font(QuackFont.tabular(11, bold: true))
                .foregroundStyle(palette.inkWhite.color)
                .lineLimit(1)
                .fixedSize(horizontal: true, vertical: false)
        }
        .transaction { txn in
            txn.animation = nil
        }

        if #available(iOS 26.0, *) {
            content
                .padding(.horizontal, 6)
        } else {
            let shape = RoundedRectangle(cornerRadius: QuackTokens.Radii.stamp, style: .continuous)
            content
                .frame(minWidth: 56)
                .padding(.horizontal, 9)
                .padding(.vertical, 5)
                .background(palette.trackBg.color, in: shape)
                .overlay(shape.strokeBorder(palette.trackBorder.color, lineWidth: 1))
        }
    }

    private var sessionExpiredBanner: some View {
        QuackBentoCard(role: .butter, padding: 14) {
            HStack(spacing: 12) {
                VStack(alignment: .leading, spacing: 2) {
                    Text("Session Expired")
                        .font(QuackFont.headline())
                    Text("Re-pair to resume control.")
                        .font(QuackFont.caption())
                        .opacity(0.85)
                }
                Spacer()
                QuackActionButton(title: "Pair", tone: .dark, compact: true) {
                    if let live = coordinator.discovery.discoveredUnits.first(where: {
                        UnitStore.strictlyMatches(currentUnit, discovered: $0)
                    }) {
                        repairTarget = live
                    } else if let url = coordinator.unitStore.resolveConnectionURL(
                        for: currentUnit,
                        discovered: coordinator.discovery.discoveredUnits
                    ) ?? currentUnit.lastKnownEndpointURL ?? currentUnit.remoteURL {
                        repairTarget = DiscoveredUnit(
                            id: currentUnit.id,
                            serviceName: currentUnit.bonjourServiceName ?? "",
                            friendlyName: currentUnit.friendlyName,
                            explicitBaseURL: url,
                            preferredHomeId: currentUnit.homeId
                        )
                    }
                }
            }
        }
    }
}
