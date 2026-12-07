// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

import AVKit
import QuackKit
import SwiftUI
import UIKit
import UniformTypeIdentifiers

struct AccountsSyncTab: View {
    @Environment(\.quackPalette) private var palette
    @Environment(\.openURL) private var openURL

    @Bindable var coordinator: FlockCoordinator
    let unit: SavedUnit

    @State private var editingAIProvider: AIProviderStatus?
    @State private var showHomeAssistantSheet = false
    @State private var showCalendarPicker = false
    @State private var showBackupSheet = false
    @State private var showEraseVoiceConfirm = false
    @State private var revealedKeyText: String?
    @State private var revealedPullToken: PullTokenResponse?

    private var state: CompanionStateResponse? {
        coordinator.state(for: unit.id)
    }

    private var isOwner: Bool {
        state?.isOwner ?? false
    }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 14) {
                homeAssistantCard
                aiProvidersCard
                musicServicesCard
                calendarCard
                voiceMemoryCard
                pairedDevicesCard
                if isOwner {
                    backupCard
                }
            }
            .padding(.horizontal, 18)
            .padding(.vertical, 16)
        }
        .refreshable {
            await coordinator.refreshUnit(unit, includeSecondary: true)
            if isOwner { await coordinator.refreshHomeAssistantFlock(from: unit) }
        }
        .task(id: isOwner) {
            guard isOwner else { return }
            while !Task.isCancelled {
                await coordinator.refreshHomeAssistantFlock(from: unit)
                do {
                    let status = coordinator.homeAssistantStatus(for: unit.id)
                    let pending = status?.flockPeers.contains {
                        $0.syncState(source: status?.flockRevision, peer: coordinator.homeAssistantStatus(for: $0.id)) == .pending
                    } ?? false
                    try await Task.sleep(for: .seconds(pending ? 5 : 20))
                } catch {
                    return
                }
            }
        }
        .sheet(isPresented: $showHomeAssistantSheet) {
            HomeAssistantConnectSheet(
                coordinator: coordinator,
                unit: unit,
                currentStatus: coordinator.homeAssistantStatus(for: unit.id) ?? HomeAssistantStatusSnapshot(),
                onDismiss: { showHomeAssistantSheet = false }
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
        .sheet(isPresented: $showCalendarPicker) {
            CalendarSyncPickerSheet(
                coordinator: coordinator,
                unit: unit,
                onDismiss: { showCalendarPicker = false }
            )
            .environment(\.quackPalette, palette)
        }
        .sheet(isPresented: $showBackupSheet) {
            BackupRecoverySheet(
                coordinator: coordinator,
                unit: unit,
                onKeyRotated: { newKey in
                    revealedKeyText = newKey
                },
                onDismiss: { showBackupSheet = false }
            )
            .environment(\.quackPalette, palette)
        }
        .sheet(item: Binding(
            get: { coordinator.activeMusicChallenge.map(IdentifiableMusicChallenge.init) },
            set: { if $0 == nil { coordinator.dismissMusicChallenge() } }
        )) { wrapped in
            MusicChallengeSheet(
                challenge: wrapped.challenge,
                onSpotifySignIn: { await coordinator.finishSpotifyLink(unit: unit, challenge: wrapped.challenge) },
                onYouTubePoll: { await coordinator.pollYouTubeMusicLink(unit: unit, challenge: wrapped.challenge) },
                onSetAppleMusicDefault: state?.music.defaultProvider == wrapped.challenge.providerId ? nil : {
                    await coordinator.setDefaultMusicProvider(unit: unit, providerId: wrapped.challenge.providerId)
                    coordinator.dismissMusicChallenge()
                },
                onDismiss: { coordinator.dismissMusicChallenge() }
            )
            .environment(\.quackPalette, palette)
        }
        .alert("Erase Household Voice Memory?", isPresented: $showEraseVoiceConfirm) {
            Button("Cancel", role: .cancel) {}
            Button("Erase All", role: .destructive) {
                Task { await coordinator.updateVoiceMemory(unit: unit, action: "erase") }
            }
        } message: {
            Text("Deletes all learned voiceprints, personal notes, and room listening history from \(unit.friendlyName).")
        }
    }

    // MARK: - Home Assistant

    private var homeAssistantCard: some View {
        let ha = coordinator.homeAssistantStatus(for: unit.id) ?? HomeAssistantStatusSnapshot()
        let synced = ha.flockPeers.filter {
            $0.syncState(source: ha.flockRevision, peer: coordinator.homeAssistantStatus(for: $0.id)) == .synced
        }.count
        return QuackBentoCard(role: .panel, padding: 16) {
            VStack(alignment: .leading, spacing: 12) {
                HStack {
                    QuackSectionEyebrow(title: "Home Assistant")
                    Spacer()
                    if ha.configured {
                        let badgeText: String = ha.refreshFailed
                            ? "Offline"
                            : (ha.entityCount > 0 ? "\(ha.entityCount) entities" : "Connected")
                        QuackStampBadge(
                            text: badgeText,
                            color: ha.refreshFailed ? QuackTokens.Semantic.warn.color : QuackTokens.Semantic.ok.color
                        )
                    } else {
                        QuackStampBadge(text: "Not linked")
                    }
                }

                HStack(spacing: 12) {
                    ZStack {
                        RoundedRectangle(cornerRadius: QuackTokens.Radii.track, style: .continuous)
                            .fill(palette.raisedBg.color)
                            .frame(width: 40, height: 40)
                        Image(systemName: ha.configured ? "house.fill" : "house")
                            .font(.system(size: 17, weight: .semibold))
                            .foregroundStyle(ha.configured ? QuackTokens.Semantic.ok.color : palette.butter.color)
                    }

                    VStack(alignment: .leading, spacing: 2) {
                        if ha.configured {
                            Text(ha.hassUrl ?? "Home Assistant")
                                .font(QuackFont.tabular(14, bold: true))
                                .lineLimit(1)
                            Text(ha.sourceLabel)
                                .font(QuackFont.caption())
                                .foregroundStyle(palette.idleInk.color)
                        } else {
                            Text("Smart Home & Presence")
                                .font(QuackFont.body())
                            Text("Auto-detect on Wi-Fi · 1-tap Safari sign-in")
                                .font(QuackFont.caption())
                                .foregroundStyle(palette.idleInk.color)
                        }
                    }

                    Spacer()

                    if isOwner {
                        QuackActionButton(
                            title: ha.configured ? "Manage" : "Connect",
                            tone: ha.configured ? .panel : .butter,
                            compact: true
                        ) {
                            showHomeAssistantSheet = true
                        }
                    }
                }

                if isOwner, !ha.flockPeers.isEmpty {
                    Divider().overlay(palette.ruleTop.color)
                    HStack {
                        QuackSectionEyebrow(title: "Flock Sync")
                        Spacer()
                        if ha.flockRevision != nil {
                            QuackStampBadge(text: "\(synced + 1)/\(ha.flockPeers.count + 1) synced")
                        }
                    }
                    ForEach(ha.flockPeers) { peer in
                        HStack {
                            Text(peer.name).font(QuackFont.body())
                            Spacer()
                            Text(peer.syncState(source: ha.flockRevision, peer: coordinator.homeAssistantStatus(for: peer.id)).label)
                                .font(QuackFont.caption())
                                .foregroundStyle(palette.idleInk.color)
                        }
                    }
                }
            }
        }
    }

    // MARK: - AI Providers

    private var aiProvidersCard: some View {
        QuackBentoCard(role: .panel, padding: 16) {
            VStack(alignment: .leading, spacing: 12) {
                HStack {
                    QuackSectionEyebrow(title: "AI Providers")
                    Spacer()
                    Text("Stored on display")
                        .font(QuackFont.caption())
                        .foregroundStyle(palette.idleInk.color)
                }

                let providers = state?.auth.providers ?? []
                if providers.isEmpty {
                    Text("Connect to \(unit.friendlyName) to manage AI keys.")
                        .font(QuackFont.subheadline())
                        .foregroundStyle(palette.idleInk.color)
                } else {
                    ForEach(Array(providers.enumerated()), id: \.element.id) { idx, provider in
                        if idx > 0 { Divider().overlay(palette.ruleTop.color) }
                        HStack(spacing: 10) {
                            VStack(alignment: .leading, spacing: 2) {
                                Text(provider.label)
                                    .font(QuackFont.body())
                                if provider.configured {
                                    Text(provider.hint ?? "Configured")
                                        .font(QuackFont.tabular(11.5, bold: false))
                                        .foregroundStyle(QuackTokens.Semantic.ok.color)
                                } else {
                                    Text("Not configured")
                                        .font(QuackFont.caption())
                                        .foregroundStyle(palette.idleInk.color)
                                }
                            }
                            Spacer()
                            if isOwner {
                                if provider.supportsOAuth && !provider.configured {
                                    QuackActionButton(title: "Sign in", tone: .sky, compact: true) {
                                        Task { await coordinator.runNativeOAuth(unit: unit, providerId: provider.id) }
                                    }
                                }
                                QuackActionButton(
                                    title: provider.configured ? "Edit" : "Key",
                                    tone: .panel,
                                    compact: true
                                ) {
                                    editingAIProvider = provider
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // MARK: - Music Services

    private var musicServicesCard: some View {
        QuackBentoCard(role: .panel, padding: 16) {
            VStack(alignment: .leading, spacing: 12) {
                HStack {
                    QuackSectionEyebrow(title: "Music Services")
                    Spacer()
                    if let def = state?.music.defaultProvider {
                        QuackStampBadge(text: def.replacingOccurrences(of: "_", with: " ").capitalized)
                    }
                }

                let providers = state?.music.providers ?? []
                if providers.isEmpty {
                    Text("No music providers available on this display.")
                        .font(QuackFont.subheadline())
                        .foregroundStyle(palette.idleInk.color)
                } else {
                    ForEach(Array(providers.enumerated()), id: \.element.id) { idx, provider in
                        if idx > 0 { Divider().overlay(palette.ruleTop.color) }
                        HStack(spacing: 10) {
                            VStack(alignment: .leading, spacing: 2) {
                                HStack(spacing: 6) {
                                    Text(provider.name).font(QuackFont.body())
                                    if provider.isDefault {
                                        QuackStampBadge(text: "Default", color: QuackTokens.Semantic.ok.color)
                                    }
                                }
                                let accountNames = provider.accounts.map(\.displayName).joined(separator: ", ")
                                Text(accountNames.isEmpty ? "Not linked" : accountNames)
                                    .font(QuackFont.caption())
                                    .foregroundStyle(palette.idleInk.color)
                                    .lineLimit(1)
                            }
                            Spacer()
                            if isOwner {
                                if !provider.isDefault {
                                    QuackActionButton(title: "Default", tone: .panel, compact: true) {
                                        Task { await coordinator.setDefaultMusicProvider(unit: unit, providerId: provider.id) }
                                    }
                                }
                                QuackActionButton(
                                    title: provider.id == "apple_music" ? "Set Up" : (provider.accounts.isEmpty ? "Link" : "Add"),
                                    tone: provider.accounts.isEmpty ? .butter : .panel,
                                    compact: true
                                ) {
                                    Task { await coordinator.startMusicAccountLink(unit: unit, providerId: provider.id) }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // MARK: - Apple Calendar & Birthdays

    private var calendarCard: some View {
        QuackBentoCard(role: .panel, padding: 16) {
            VStack(alignment: .leading, spacing: 12) {
                HStack {
                    QuackSectionEyebrow(title: "Apple Calendar & Birthdays")
                    Spacer()
                    let count = state?.family.events.count ?? 0
                    QuackStampBadge(text: "\(count) saved")
                }

                HStack(spacing: 12) {
                    VStack(alignment: .leading, spacing: 2) {
                        Text("iPhone Calendars")
                            .font(QuackFont.body())
                        Text(calendarSubtitle)
                            .font(QuackFont.caption())
                            .foregroundStyle(palette.idleInk.color)
                    }
                    Spacer()
                    QuackActionButton(title: "Choose", systemImage: "calendar", tone: .butter, compact: true) {
                        showCalendarPicker = true
                    }
                }

                if let events = state?.family.events.prefix(3), !events.isEmpty {
                    Divider().overlay(palette.ruleTop.color)
                    ForEach(Array(events)) { ev in
                        HStack {
                            Text(ev.title).font(QuackFont.subheadline())
                            Spacer()
                            QuackStampBadge(text: String(format: "%02d/%02d", ev.month, ev.day))
                        }
                    }
                }
            }
        }
    }

    private var calendarSubtitle: String {
        if unit.calendarSyncEnabled && !unit.syncedCalendarIds.isEmpty {
            let count = unit.syncedCalendarIds.count
            let suffix = unit.shareCalendarWithLinked ? " · shared with Flock" : " · this display only"
            return "\(count) calendar\(count == 1 ? "" : "s") selected\(suffix)"
        }
        return "Choose specific calendars to sync locally without signing in on the display."
    }

    // MARK: - Voice Memory Privacy

    private var voiceMemoryCard: some View {
        let vm = state?.voiceMemory ?? VoiceMemoryStatus()
        let selectedMode = vm.enabled ? "enable" : (vm.roomListening ? "room" : "pause")
        let consentLower = vm.consent.lowercased()

        return QuackBentoCard(role: .panel, padding: 16) {
            VStack(alignment: .leading, spacing: 12) {
                HStack {
                    QuackSectionEyebrow(title: "Voice Memory")
                    Spacer()
                    QuackStampBadge(text: vm.consent.capitalized)
                }

                if let requestId = vm.privateRequest, !requestId.isEmpty {
                    QuackBentoCard(role: .butter, radius: QuackTokens.Radii.track, padding: 12) {
                        VStack(alignment: .leading, spacing: 10) {
                            Text("Private Voice Memory Request")
                                .font(QuackFont.headline())
                            Text("Approve this private recall on \(unit.friendlyName) for your voice profile.")
                                .font(QuackFont.caption())
                                .opacity(0.85)
                            HStack(spacing: 8) {
                                QuackActionButton(title: "Allow", tone: .dark, compact: true) {
                                    Task {
                                        await coordinator.updateVoiceMemory(
                                            unit: unit,
                                            action: "allow_private",
                                            requestId: requestId
                                        )
                                    }
                                }
                                QuackActionButton(title: "Deny", tone: .panel, compact: true) {
                                    Task {
                                        await coordinator.updateVoiceMemory(
                                            unit: unit,
                                            action: "deny_private",
                                            requestId: requestId
                                        )
                                    }
                                }
                                Spacer()
                            }
                        }
                    }
                }

                QuackSegmentedTrack(
                    items: [
                        QuackSegmentItem(id: "pause", label: "Paused"),
                        QuackSegmentItem(id: "room", label: "Room"),
                        QuackSegmentItem(id: "enable", label: "Personal")
                    ],
                    selection: selectedMode,
                    tone: .sky,
                    keyHeight: 36
                ) { mode in
                    Task { await coordinator.updateVoiceMemory(unit: unit, action: mode) }
                }

                if vm.enabled {
                    if consentLower == "confirm" {
                        HStack(spacing: 8) {
                            QuackActionButton(title: "Confirm Voice", tone: .butter, compact: true) {
                                Task { await coordinator.updateVoiceMemory(unit: unit, action: "confirm") }
                            }
                            QuackActionButton(title: "Cancel", tone: .panel, compact: true) {
                                Task { await coordinator.updateVoiceMemory(unit: unit, action: "cancel") }
                            }
                            Spacer()
                        }
                    } else if consentLower == "armed" || consentLower == "listening" {
                        HStack(spacing: 10) {
                            Text("Speak to \(unit.friendlyName) to capture your voice sample.")
                                .font(QuackFont.caption())
                                .foregroundStyle(palette.idleInk.color)
                            Spacer()
                            QuackActionButton(title: "Cancel", tone: .panel, compact: true) {
                                Task { await coordinator.updateVoiceMemory(unit: unit, action: "cancel") }
                            }
                        }
                    } else if consentLower == "idle" {
                        HStack(spacing: 8) {
                            QuackActionButton(title: "Learn My Voice", tone: .butter, compact: true) {
                                Task { await coordinator.updateVoiceMemory(unit: unit, action: "arm") }
                            }
                            Spacer()
                        }
                    }
                }

                HStack(spacing: 8) {
                    QuackActionButton(title: "Forget Me", tone: .panel, compact: true) {
                        Task { await coordinator.updateVoiceMemory(unit: unit, action: "forget_me") }
                    }
                    if isOwner {
                        QuackActionButton(title: "Erase All", tone: .danger, compact: true) {
                            showEraseVoiceConfirm = true
                        }
                    }
                    Spacer()
                }
            }
        }
    }

    // MARK: - Paired Devices

    private var pairedDevicesCard: some View {
        let devices = state?.pairedDevices ?? []
        return QuackBentoCard(role: .panel, padding: 16) {
            VStack(alignment: .leading, spacing: 10) {
                HStack {
                    QuackSectionEyebrow(title: "Paired Devices")
                    Spacer()
                    if let role = state?.currentDevice.role {
                        QuackStampBadge(text: "You: \(role.rawValue.capitalized)")
                    }
                }

                ForEach(Array(devices.enumerated()), id: \.element.id) { idx, dev in
                    if idx > 0 { Divider().overlay(palette.ruleTop.color) }
                    HStack {
                        VStack(alignment: .leading, spacing: 2) {
                            Text(dev.deviceName).font(QuackFont.body())
                            Text(dev.clientKind.uppercased())
                                .font(QuackFont.caption())
                                .foregroundStyle(palette.idleInk.color)
                        }
                        Spacer()
                        QuackStampBadge(
                            text: dev.role.rawValue.capitalized,
                            color: dev.role == .owner ? palette.butter.color : nil
                        )
                    }
                    .contextMenu {
                        if isOwner && dev.id != state?.currentDevice.id {
                            Button {
                                let nextRole: DeviceRole = dev.role == .owner ? .member : .owner
                                Task { await coordinator.setDeviceRole(unit: unit, deviceId: dev.id, role: nextRole) }
                            } label: {
                                Label(
                                    dev.role == .owner ? "Change to Member" : "Promote to Owner",
                                    systemImage: "person.badge.key"
                                )
                            }
                            Button(role: .destructive) {
                                Task { await coordinator.revokeDevice(unit: unit, deviceId: dev.id) }
                            } label: {
                                Label("Revoke Device", systemImage: "trash")
                            }
                        }
                    }
                }
            }
        }
    }

    // MARK: - Encrypted Backup (Owner Only)

    private var backupCard: some View {
        let bk = coordinator.backup(for: unit.id)
        return QuackBentoCard(role: .panelAlt, padding: 16) {
            VStack(alignment: .leading, spacing: 10) {
                HStack {
                    QuackSectionEyebrow(title: "Encrypted Backup")
                    Spacer()
                    if let bk {
                        QuackStampBadge(text: "\(bk.trackedFiles) files")
                    }
                }

                Text(bk?.recoveryKeyLocked == true
                     ? "Recovery key is locked after Unpair All. Rotate with your saved key or run quackctl locally."
                     : (bk?.recoveryKeyInitialized == true
                        ? "AES-256-GCM household backup ready. Recovery key is shown once offline."
                        : "Initialize your recovery key to enable encrypted backups."))
                    .font(QuackFont.caption())
                    .foregroundStyle(palette.idleInk.color)

                if let key = revealedKeyText {
                    HStack {
                        Text(key)
                            .font(QuackFont.tabular(12, bold: true))
                            .textSelection(.enabled)
                        Spacer()
                        QuackActionButton(title: "Copy", tone: .butter, compact: true) {
                            UIPasteboard.general.string = key
                            coordinator.statusNotice = "Recovery key copied to clipboard."
                        }
                    }
                    .padding(10)
                    .background(palette.trackBg.color, in: RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous))
                }

                if let pull = revealedPullToken, let tok = pull.resolvedToken {
                    HStack {
                        Text(tok)
                            .font(QuackFont.tabular(11, bold: true))
                            .lineLimit(1)
                            .truncationMode(.middle)
                        Spacer()
                        QuackActionButton(title: "Copy", tone: .sky, compact: true) {
                            UIPasteboard.general.string = tok
                            coordinator.statusNotice = "Nightly backup pull token copied."
                        }
                    }
                    .padding(10)
                    .background(palette.trackBg.color, in: RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous))
                }

                HStack(spacing: 8) {
                    QuackActionButton(title: "Key", tone: .panel, compact: true) {
                        Task {
                            if let res = await coordinator.revealRecoveryKey(unit: unit),
                               let key = res.resolvedKey {
                                revealedKeyText = key
                            }
                        }
                    }
                    QuackActionButton(title: "Pull Token", tone: .panel, compact: true) {
                        Task {
                            if let res = await coordinator.generatePullToken(unit: unit) {
                                revealedPullToken = res
                            }
                        }
                    }
                    QuackActionButton(title: "Manage", tone: .butter, compact: true) {
                        showBackupSheet = true
                    }
                    Spacer()
                }
            }
        }
    }
}

// MARK: - Explicit Calendar Picker Sheet (Consent & Scope)

private struct CalendarSyncPickerSheet: View {
    @Environment(\.quackPalette) private var palette
    @Bindable var coordinator: FlockCoordinator
    let unit: SavedUnit
    let onDismiss: () -> Void

    @State private var calendars: [CalendarSourceInfo] = []
    @State private var selectedIds: Set<String> = []
    @State private var shareWithLinked: Bool = false
    @State private var isLoading = true
    @State private var isSyncing = false
    @State private var loadError: String?

    var body: some View {
        NavigationStack {
            ZStack {
                palette.screenBg.color.ignoresSafeArea()
                if isLoading {
                    ProgressView("Loading iPhone Calendars…").tint(palette.butter.color)
                } else if let loadError {
                    QuackBentoCard(role: .panel) {
                        VStack(spacing: 12) {
                            Text(loadError)
                                .font(QuackFont.subheadline())
                                .foregroundStyle(QuackTokens.Semantic.danger.color)
                                .multilineTextAlignment(.center)
                            QuackActionButton(title: "Open Settings", tone: .butter) {
                                if let url = URL(string: UIApplication.openSettingsURLString) {
                                    UIApplication.shared.open(url)
                                }
                            }
                        }
                    }
                    .padding(18)
                } else {
                    ScrollView {
                        VStack(alignment: .leading, spacing: 14) {
                            QuackBentoCard(role: .panel) {
                                VStack(alignment: .leading, spacing: 10) {
                                    QuackSectionEyebrow(title: "Select Calendars to Sync")
                                    Text("Only the calendars you check below are sent to \(unit.friendlyName). Each paired iPhone keeps its own separate calendar list.")
                                        .font(QuackFont.caption())
                                        .foregroundStyle(palette.idleInk.color)

                                    ForEach(Array(calendars.enumerated()), id: \.element.id) { idx, cal in
                                        if idx > 0 { Divider().overlay(palette.ruleTop.color) }
                                        let isChecked = selectedIds.contains(cal.id)
                                        Button {
                                            if isChecked {
                                                selectedIds.remove(cal.id)
                                            } else {
                                                selectedIds.insert(cal.id)
                                            }
                                        } label: {
                                            HStack(spacing: 12) {
                                                Image(systemName: isChecked ? "checkmark.square.fill" : "square")
                                                    .font(.system(size: 20, weight: .semibold))
                                                    .foregroundStyle(isChecked ? palette.butter.color : palette.idleInk.color)
                                                VStack(alignment: .leading, spacing: 2) {
                                                    Text(cal.title)
                                                        .font(QuackFont.body())
                                                        .foregroundStyle(palette.inkWhite.color)
                                                    Text(cal.sourceTitle)
                                                        .font(QuackFont.caption())
                                                        .foregroundStyle(palette.idleInk.color)
                                                }
                                                Spacer()
                                                if cal.isBirthdays {
                                                    QuackStampBadge(text: "Birthdays", color: palette.panelAccent.color)
                                                }
                                            }
                                            .frame(minHeight: 44)
                                            .contentShape(Rectangle())
                                        }
                                        .buttonStyle(.plain)
                                    }
                                }
                            }

                            QuackBentoCard(role: .panelAlt) {
                                Toggle(isOn: $shareWithLinked) {
                                    VStack(alignment: .leading, spacing: 2) {
                                        Text("Share Birthdays with Linked Displays")
                                            .font(QuackFont.body())
                                        Text("Off by default. When enabled, birthdays and anniversaries may sync to linked Flock displays.")
                                            .font(QuackFont.caption())
                                            .foregroundStyle(palette.idleInk.color)
                                    }
                                }
                                .tint(palette.butter.color)
                            }

                            QuackActionButton(
                                title: "Sync \(selectedIds.count) Selected Calendar\(selectedIds.count == 1 ? "" : "s")",
                                systemImage: "calendar.badge.checkmark",
                                tone: .butter,
                                fullWidth: true,
                                isLoading: isSyncing,
                                isDisabled: selectedIds.isEmpty
                            ) {
                                isSyncing = true
                                let ordered = calendars.filter { selectedIds.contains($0.id) }.map(\.id)
                                Task {
                                    let ok = await coordinator.syncAppleCalendars(
                                        unit: unit,
                                        calendarIds: ordered,
                                        shareWithLinked: shareWithLinked
                                    )
                                    isSyncing = false
                                    if ok { onDismiss() }
                                }
                            }
                        }
                        .padding(18)
                    }
                }
            }
            .navigationTitle("iPhone Calendars")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) { Button("Cancel", action: onDismiss) }
            }
            .task {
                shareWithLinked = unit.shareCalendarWithLinked
                if coordinator.isDemoMode {
                    calendars = [
                        CalendarSourceInfo(id: "demo-bdays", title: "Birthdays", sourceTitle: "Other", isBirthdays: true),
                        CalendarSourceInfo(id: "demo-family", title: "Family", sourceTitle: "iCloud", isBirthdays: false)
                    ]
                    selectedIds = unit.syncedCalendarIds.isEmpty ? ["demo-bdays"] : Set(unit.syncedCalendarIds)
                    isLoading = false
                    return
                }
                do {
                    let loaded = try await EventKitSyncBridge.shared.availableCalendars()
                    calendars = loaded
                    if !unit.syncedCalendarIds.isEmpty {
                        selectedIds = Set(unit.syncedCalendarIds).intersection(Set(loaded.map(\.id)))
                    } else if let birthdays = loaded.first(where: \.isBirthdays) {
                        selectedIds = [birthdays.id]
                    }
                    isLoading = false
                } catch {
                    loadError = error.localizedDescription
                    isLoading = false
                }
            }
        }
        .presentationDetents([.large])
        .presentationCornerRadius(QuackTokens.Radii.screen)
    }
}

// MARK: - Encrypted Backup Download, Rotate & Restore Sheet

private struct QuackBackupDocument: FileDocument {
    static var readableContentTypes: [UTType] { [.data] }
    var data: Data

    init(data: Data) {
        self.data = data
    }

    init(configuration: ReadConfiguration) throws {
        self.data = configuration.file.regularFileContents ?? Data()
    }

    func fileWrapper(configuration: WriteConfiguration) throws -> FileWrapper {
        FileWrapper(regularFileWithContents: data)
    }
}

private struct BackupRecoverySheet: View {
    @Environment(\.quackPalette) private var palette
    @Bindable var coordinator: FlockCoordinator
    let unit: SavedUnit
    let onKeyRotated: (String) -> Void
    let onDismiss: () -> Void

    @State private var currentKey = ""
    @State private var restoreKey = ""
    @State private var exportDoc: QuackBackupDocument?
    @State private var showExporter = false
    @State private var showImporter = false
    @State private var isWorking = false
    @State private var localNotice: String?
    @State private var localError: String?

    var body: some View {
        NavigationStack {
            ZStack {
                palette.screenBg.color.ignoresSafeArea()
                ScrollView {
                    VStack(alignment: .leading, spacing: 14) {
                        if let localNotice {
                            QuackInlineNotice(message: localNotice) { self.localNotice = nil }
                        }
                        if let localError {
                            QuackInlineNotice(message: localError, isError: true) { self.localError = nil }
                        }

                        // Download archive
                        QuackBentoCard(role: .panel) {
                            VStack(alignment: .leading, spacing: 10) {
                                QuackSectionEyebrow(title: "Download Archive")
                                Text("Exports an AES-256-GCM encrypted `.quack-backup` snapshot of \(unit.friendlyName) to iPhone Files or iCloud Drive.")
                                    .font(QuackFont.caption())
                                    .foregroundStyle(palette.idleInk.color)
                                QuackActionButton(
                                    title: "Download .quack-backup",
                                    systemImage: "arrow.down.doc",
                                    tone: .butter,
                                    fullWidth: true,
                                    isLoading: isWorking
                                ) {
                                    isWorking = true
                                    Task {
                                        if let data = await coordinator.downloadLatestBackup(unit: unit, includePacks: false) {
                                            exportDoc = QuackBackupDocument(data: data)
                                            showExporter = true
                                        }
                                        isWorking = false
                                    }
                                }
                            }
                        }

                        // Rotate recovery key
                        QuackBentoCard(role: .panel) {
                            VStack(alignment: .leading, spacing: 10) {
                                QuackSectionEyebrow(title: "Rotate Recovery Key")
                                SecureField("Current recovery key", text: $currentKey)
                                    .textInputAutocapitalization(.never)
                                    .autocorrectionDisabled()
                                    .padding(12)
                                    .background(palette.trackBg.color, in: RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous))
                                QuackActionButton(
                                    title: "Rotate Key",
                                    systemImage: "key.radiowaves.forward",
                                    tone: .sky,
                                    fullWidth: true,
                                    isDisabled: currentKey.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || isWorking
                                ) {
                                    isWorking = true
                                    Task {
                                        if let res = await coordinator.rotateRecoveryKey(unit: unit, currentRecoveryKey: currentKey),
                                           let key = res.resolvedKey {
                                            currentKey = ""
                                            onKeyRotated(key)
                                            localNotice = "Recovery key rotated. Save the new key safely offline."
                                        }
                                        isWorking = false
                                    }
                                }
                            }
                        }

                        // Restore archive
                        QuackBentoCard(role: .panel) {
                            VStack(alignment: .leading, spacing: 10) {
                                QuackSectionEyebrow(title: "Restore From Archive")
                                SecureField("Recovery key for backup file", text: $restoreKey)
                                    .textInputAutocapitalization(.never)
                                    .autocorrectionDisabled()
                                    .padding(12)
                                    .background(palette.trackBg.color, in: RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous))
                                QuackActionButton(
                                    title: "Choose .quack-backup to Restore",
                                    systemImage: "arrow.up.doc",
                                    tone: .panel,
                                    fullWidth: true,
                                    isDisabled: restoreKey.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || isWorking
                                ) {
                                    showImporter = true
                                }
                            }
                        }
                    }
                    .padding(18)
                }
            }
            .navigationTitle("Backup & Recovery")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .confirmationAction) { Button("Done", action: onDismiss) }
            }
            .fileExporter(
                isPresented: $showExporter,
                document: exportDoc,
                contentType: .data,
                defaultFilename: "quack-\(unit.friendlyName.lowercased().replacingOccurrences(of: " ", with: "-")).quack-backup"
            ) { result in
                if case .success = result {
                    localNotice = "Saved encrypted backup archive."
                } else if case .failure(let err) = result {
                    localError = err.localizedDescription
                }
            }
            .fileImporter(isPresented: $showImporter, allowedContentTypes: [.data]) { result in
                switch result {
                case .success(let fileURL):
                    let accessed = fileURL.startAccessingSecurityScopedResource()
                    defer { if accessed { fileURL.stopAccessingSecurityScopedResource() } }
                    guard let archiveData = try? Data(contentsOf: fileURL), !archiveData.isEmpty else {
                        localError = "Unable to read the selected backup file."
                        return
                    }
                    isWorking = true
                    Task {
                        let ok = await coordinator.restoreBackup(
                            unit: unit,
                            archiveData: archiveData,
                            recoveryKey: restoreKey
                        )
                        isWorking = false
                        if ok {
                            restoreKey = ""
                            localNotice = "Backup restored onto \(unit.friendlyName)."
                        }
                    }
                case .failure(let err):
                    localError = err.localizedDescription
                }
            }
        }
        .presentationDetents([.large])
        .presentationCornerRadius(QuackTokens.Radii.screen)
    }
}

// MARK: - Supporting Account Sheets

private struct IdentifiableMusicChallenge: Identifiable {
    let id: String
    let challenge: MusicLinkChallenge

    init(challenge: MusicLinkChallenge) {
        self.id = challenge.challengeId ?? challenge.providerId
        self.challenge = challenge
    }
}

private struct MusicAirPlayPicker: UIViewRepresentable {
    func makeUIView(context: Context) -> AVRoutePickerView {
        AVRoutePickerView()
    }

    func updateUIView(_ view: AVRoutePickerView, context: Context) {}
}

private struct MusicChallengeSheet: View {
    @Environment(\.quackPalette) private var palette
    @Environment(\.openURL) private var openURL
    @State private var signingIn = false
    let challenge: MusicLinkChallenge
    let onSpotifySignIn: () async -> Void
    let onYouTubePoll: () async -> Void
    let onSetAppleMusicDefault: (() async -> Void)?
    let onDismiss: () -> Void

    var body: some View {
        NavigationStack {
            ZStack {
                palette.screenBg.color.ignoresSafeArea()
                VStack(alignment: .leading, spacing: 16) {
                    QuackBentoCard(role: .panel) {
                        VStack(alignment: .leading, spacing: 12) {
                            QuackSectionEyebrow(title: "Link \(challenge.providerId.replacingOccurrences(of: "_", with: " ").capitalized)")
                            if let code = challenge.userCode, !code.isEmpty {
                                Text(code)
                                    .font(QuackFont.tabular(30, bold: true))
                                    .tracking(3)
                                    .frame(maxWidth: .infinity)
                                    .padding(.vertical, 12)
                                    .background(palette.trackBg.color, in: RoundedRectangle(cornerRadius: QuackTokens.Radii.track, style: .continuous))
                            }
                            if !challenge.instructions.isEmpty {
                                Text(challenge.instructions)
                                    .font(QuackFont.subheadline())
                                    .foregroundStyle(palette.idleInk.color)
                            }
                        }
                    }

                    HStack(spacing: 10) {
                        if let code = challenge.userCode, !code.isEmpty {
                            QuackActionButton(title: "Copy Code", tone: .panel, fullWidth: true) {
                                UIPasteboard.general.string = code
                            }
                        }
                        if challenge.authMethod == .spotify {
                            QuackActionButton(title: "Sign In", systemImage: "safari", tone: .butter, fullWidth: true) {
                                Task {
                                    signingIn = true
                                    defer { signingIn = false }
                                    await onSpotifySignIn()
                                }
                            }
                            .disabled(signingIn)
                        } else if let url = try? OAuthValidator.validateMusicLinkURL(challenge) {
                            QuackActionButton(title: "Open Sign-In", systemImage: "safari", tone: .butter, fullWidth: true) {
                                openURL(url)
                            }
                        }
                    }
                    if challenge.authMethod == .airplay {
                        HStack {
                            Text("Choose an AirPlay display").font(QuackFont.body())
                            Spacer()
                            MusicAirPlayPicker()
                                .frame(width: 44, height: 44)
                                .accessibilityLabel("Choose an AirPlay display")
                        }
                        if let onSetAppleMusicDefault {
                            QuackActionButton(title: "Use Apple Music by Default", tone: .panel, fullWidth: true) {
                                Task { await onSetAppleMusicDefault() }
                            }
                        }
                    }
                    Spacer()
                }
                .padding(18)
            }
            .navigationTitle(challenge.authMethod == .airplay ? "Set Up Apple Music" : "Link Music Account")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .confirmationAction) { Button("Done", action: onDismiss) }
            }
        }
        .task {
            if challenge.authMethod == .youtube { await onYouTubePoll() }
        }
        .presentationDetents([.medium])
        .presentationCornerRadius(QuackTokens.Radii.screen)
    }
}

private struct AIKeyEntrySheet: View {
    @Environment(\.quackPalette) private var palette
    let provider: AIProviderStatus
    let onSave: (String) -> Void
    let onDisconnect: () -> Void
    let onCancel: () -> Void

    @State private var apiKey = ""

    var body: some View {
        NavigationStack {
            ZStack {
                palette.screenBg.color.ignoresSafeArea()
                VStack(alignment: .leading, spacing: 14) {
                    QuackBentoCard(role: .panel) {
                        VStack(alignment: .leading, spacing: 10) {
                            QuackSectionEyebrow(title: provider.label)
                            SecureField("Paste API key", text: $apiKey)
                                .textInputAutocapitalization(.never)
                                .autocorrectionDisabled()
                                .padding(12)
                                .background(palette.trackBg.color, in: RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous))
                            Text("Sent directly over your LAN to the display's 0600 local vault. Never leaves your network.")
                                .font(QuackFont.caption())
                                .foregroundStyle(palette.idleInk.color)
                        }
                    }

                    QuackActionButton(
                        title: "Save on Display",
                        tone: .butter,
                        fullWidth: true,
                        isDisabled: apiKey.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                    ) {
                        onSave(apiKey)
                    }

                    if provider.configured {
                        QuackActionButton(title: "Disconnect \(provider.label)", tone: .danger, fullWidth: true, action: onDisconnect)
                    }

                    Spacer()
                }
                .padding(18)
            }
            .navigationTitle(provider.label)
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) { Button("Cancel", action: onCancel) }
            }
        }
        .presentationDetents([.medium])
        .presentationCornerRadius(QuackTokens.Radii.screen)
    }
}

private struct HomeAssistantConnectSheet: View {
    @Environment(\.quackPalette) private var palette
    @Bindable var coordinator: FlockCoordinator
    let unit: SavedUnit
    let currentStatus: HomeAssistantStatusSnapshot
    let onDismiss: () -> Void

    @State private var hassURL: String = ""
    @State private var showTokenFallback = false
    @State private var accessToken = ""
    @State private var isWorking = false
    @State private var showDisconnectConfirm = false

    var body: some View {
        NavigationStack {
            ZStack {
                palette.screenBg.color.ignoresSafeArea()
                ScrollView {
                    VStack(alignment: .leading, spacing: 14) {
                        if !coordinator.haDiscovery.servers.isEmpty {
                            QuackBentoCard(role: .panel) {
                                VStack(alignment: .leading, spacing: 10) {
                                    HStack {
                                        QuackSectionEyebrow(title: "Detected on Home Wi-Fi")
                                        Spacer()
                                        QuackStampBadge(text: "Bonjour", color: QuackTokens.Semantic.ok.color)
                                    }
                                    ForEach(coordinator.haDiscovery.servers) { server in
                                        let isSelected = hassURL.trimmingCharacters(in: .whitespacesAndNewlines)
                                            .caseInsensitiveCompare(server.url) == .orderedSame
                                        Button {
                                            hassURL = server.url
                                        } label: {
                                            HStack(spacing: 10) {
                                                Image(systemName: isSelected ? "checkmark.square.fill" : "house.fill")
                                                    .foregroundStyle(isSelected ? QuackTokens.Semantic.ok.color : palette.butter.color)
                                                VStack(alignment: .leading, spacing: 2) {
                                                    Text(server.name)
                                                        .font(QuackFont.body())
                                                        .foregroundStyle(palette.inkWhite.color)
                                                    Text(server.url)
                                                        .font(QuackFont.tabular(12, bold: false))
                                                        .foregroundStyle(palette.idleInk.color)
                                                        .lineLimit(1)
                                                }
                                                Spacer()
                                                if let version = server.version {
                                                    QuackStampBadge(text: "v\(version)")
                                                }
                                            }
                                            .padding(10)
                                            .frame(minHeight: 48)
                                            .background(
                                                (isSelected ? palette.raisedBg.color : palette.trackBg.color),
                                                in: RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous)
                                            )
                                        }
                                        .buttonStyle(.plain)
                                    }
                                }
                            }
                        }

                        QuackBentoCard(role: .panel) {
                            VStack(alignment: .leading, spacing: 10) {
                                QuackSectionEyebrow(title: "Home Assistant Address")
                                TextField("https://ha.example", text: $hassURL)
                                    .keyboardType(.URL)
                                    .textInputAutocapitalization(.never)
                                    .autocorrectionDisabled()
                                    .font(QuackFont.tabular(15, bold: false))
                                    .padding(12)
                                    .background(palette.trackBg.color, in: RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous))
                                Text("Sign in to Home Assistant in Safari. Quack saves the connection on this display and syncs it across secure same-home Flock links.")
                                    .font(QuackFont.caption())
                                    .foregroundStyle(palette.idleInk.color)
                            }
                        }

                        QuackActionButton(
                            title: isWorking ? "Signing in…" : "Sign in with Safari",
                            systemImage: "safari",
                            tone: .butter,
                            fullWidth: true,
                            isDisabled: isWorking || hassURL.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                        ) {
                            isWorking = true
                            Task {
                                let ok = await coordinator.runHomeAssistantOAuth(unit: unit, hassURL: hassURL)
                                isWorking = false
                                if ok { onDismiss() }
                            }
                        }

                        QuackBentoCard(role: .panel) {
                            VStack(alignment: .leading, spacing: 10) {
                                Button {
                                    showTokenFallback.toggle()
                                } label: {
                                    HStack {
                                        Text("Use Long-Lived Access Token instead")
                                            .font(QuackFont.subheadline())
                                            .foregroundStyle(palette.inkWhite.color)
                                        Spacer()
                                        Image(systemName: showTokenFallback ? "chevron.up" : "chevron.down")
                                            .font(.system(size: 13, weight: .semibold))
                                            .foregroundStyle(palette.idleInk.color)
                                    }
                                    .frame(minHeight: 44)
                                }
                                .buttonStyle(.plain)

                                if showTokenFallback {
                                    SecureField("Paste Long-Lived Access Token", text: $accessToken)
                                        .textInputAutocapitalization(.never)
                                        .autocorrectionDisabled()
                                        .padding(12)
                                        .background(palette.trackBg.color, in: RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous))

                                    QuackActionButton(
                                        title: isWorking ? "Verifying…" : "Verify & Connect Token",
                                        tone: .sky,
                                        fullWidth: true,
                                        isDisabled: isWorking
                                            || hassURL.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                                            || accessToken.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                                    ) {
                                        isWorking = true
                                        Task {
                                            let ok = await coordinator.connectHomeAssistantToken(
                                                unit: unit,
                                                hassURL: hassURL,
                                                token: accessToken
                                            )
                                            isWorking = false
                                            if ok { onDismiss() }
                                        }
                                    }
                                }
                            }
                        }

                        if currentStatus.configured {
                            QuackActionButton(
                                title: "Disconnect Home Assistant",
                                tone: .danger,
                                fullWidth: true,
                                isDisabled: isWorking
                            ) {
                                showDisconnectConfirm = true
                            }
                        }
                    }
                    .padding(18)
                }
            }
            .navigationTitle("Home Assistant")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Done", action: onDismiss)
                }
            }
            .onAppear {
                if hassURL.isEmpty {
                    hassURL = currentStatus.hassUrl ?? coordinator.haDiscovery.servers.first?.url ?? ""
                }
                coordinator.startHomeAssistantDiscovery()
            }
            .onDisappear {
                coordinator.stopHomeAssistantDiscovery()
            }
            .alert("Disconnect Home Assistant?", isPresented: $showDisconnectConfirm) {
                Button("Cancel", role: .cancel) {}
                Button("Disconnect", role: .destructive) {
                    isWorking = true
                    Task {
                        await coordinator.disconnectHomeAssistant(unit: unit)
                        isWorking = false
                        onDismiss()
                    }
                }
            } message: {
                Text("Smart Home controls turn off on this display immediately and on secure same-home Flock displays as they sync.")
            }
        }
        .presentationDetents([.large])
        .presentationCornerRadius(QuackTokens.Radii.screen)
    }
}
