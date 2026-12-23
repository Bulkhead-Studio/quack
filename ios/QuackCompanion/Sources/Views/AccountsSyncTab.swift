// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import AVKit
import QuackKit
import SwiftUI
import UIKit
import UniformTypeIdentifiers

enum HomeAccountsSection: Hashable, Sendable {
    case all
    case ai
    case musicAndSmartHome
    case familyAndSecurity
}

struct AccountsSyncTab: View {
    @Environment(\.quackPalette) private var palette
    @Environment(\.openURL) private var openURL

    @Bindable var coordinator: FlockCoordinator
    let unit: SavedUnit
    var section: HomeAccountsSection = .all
    var home: QuackHome? = nil

    @State private var renameTarget: PairedDeviceSummary?
    @State private var renameDraft = ""
    @State private var editingAIProvider: AIProviderStatus?
    @State private var editingAIProviderUnit: SavedUnit?
    @State private var showLocalAIServerSheet = false
    @State private var showLocalVoiceConfigSheet = false
    @State private var showBrainSystem2Sheet = false
    @State private var brainSheetDraftOverride: RuntimeSystem2ConfigSnapshot?
    @State private var showUsageBudgetSheet = false
    @State private var showHomeAssistantSheet = false
    @State private var showCalendarPicker = false
    @State private var showBackupSheet = false
    @State private var showEraseVoiceConfirm = false
    @State private var isLinkingHomePeers = false
    @State private var revealedKeyText: String?

    private var state: CompanionStateResponse? {
        coordinator.state(for: unit.id)
    }

    private var isOwner: Bool {
        state?.isOwner ?? false
    }

    private var targetVoiceChallengeUnit: SavedUnit? {
        guard let activeId = coordinator.activeVoiceDeviceChallengeUnitId else { return nil }
        if activeId == unit.id { return unit }
        if let home {
            return coordinator.unitStore.units(in: home.id).first(where: { $0.id == activeId })
        }
        return nil
    }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 14) {
                QuackCoordinatorNotices(coordinator: coordinator)
                if let home {
                    homeSyncScopeBanner(for: home)
                }
                if section == .all || section == .musicAndSmartHome {
                    homeAssistantCard
                }
                if section == .all || section == .ai {
                    localAIServerCard
                    voiceSystem1Card
                    brainSystem2Card
                    aiProvidersCard
                }
                if section == .all || section == .musicAndSmartHome {
                    musicServicesCard
                }
                if section == .all || section == .familyAndSecurity {
                    calendarCard
                    voiceMemoryCard
                    pairedDevicesCard
                    if isOwner {
                        backupCard
                    }
                }
            }
            .padding(.horizontal, 18)
            .padding(.top, 14)
            .padding(.bottom, 20)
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
        .sheet(isPresented: $showLocalAIServerSheet) {
            LocalAIServerSheet(
                coordinator: coordinator,
                unit: unit,
                current: state?.aiConfig?.localServer ?? LocalServerSnapshot(),
                probe: coordinator.aiProbeResultsByUnitId[unit.id],
                onDismiss: { showLocalAIServerSheet = false }
            )
            .environment(\.quackPalette, palette)
        }
        .sheet(isPresented: $showLocalVoiceConfigSheet) {
            LocalVoiceConfigSheet(
                coordinator: coordinator,
                unit: unit,
                routing: VoiceRoutingOption.parse(state?.settings.settings.voiceProvider),
                aiConfig: state?.aiConfig ?? RuntimeAiConfigSnapshot(),
                probe: coordinator.aiProbeResultsByUnitId[unit.id],
                onDismiss: { showLocalVoiceConfigSheet = false }
            )
            .environment(\.quackPalette, palette)
        }
        .sheet(isPresented: $showBrainSystem2Sheet, onDismiss: { brainSheetDraftOverride = nil }) {
            BrainSystem2Sheet(
                coordinator: coordinator,
                unit: unit,
                current: brainSheetDraftOverride ?? state?.aiConfig?.system2 ?? RuntimeSystem2ConfigSnapshot(),
                probe: coordinator.aiProbeResultsByUnitId[unit.id],
                onDismiss: {
                    brainSheetDraftOverride = nil
                    showBrainSystem2Sheet = false
                }
            )
            .environment(\.quackPalette, palette)
        }
        .sheet(item: $editingAIProvider) { provider in
            let targetUnit = editingAIProviderUnit ?? unit
            AIKeyEntrySheet(
                provider: provider,
                onSave: { key in
                    Task {
                        let ok = await coordinator.saveAIProviderKey(unit: targetUnit, providerId: provider.id, apiKey: key)
                        if ok {
                            editingAIProvider = nil
                            editingAIProviderUnit = nil
                        }
                    }
                },
                onDisconnect: {
                    editingAIProvider = nil
                    editingAIProviderUnit = nil
                    Task { await coordinator.disconnectAIProvider(unit: targetUnit, providerId: provider.id) }
                },
                onCancel: {
                    editingAIProvider = nil
                    editingAIProviderUnit = nil
                }
            )
            .environment(\.quackPalette, palette)
        }
        .sheet(isPresented: $showUsageBudgetSheet) {
            ApiUsageBudgetSheet(
                unitName: unit.friendlyName,
                usage: state?.apiUsage ?? ApiUsageSnapshot(),
                onSave: { budget, resetDay in
                    coordinator.errorMessage = nil
                    let ok = await coordinator.updateApiUsageBudget(
                        unit: unit,
                        monthlyBudgetUsd: budget,
                        budgetResetDay: resetDay
                    )
                    if ok { showUsageBudgetSheet = false }
                    return ok
                },
                failureDetail: { coordinator.errorMessage },
                onDismiss: { showUsageBudgetSheet = false }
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
        .alert("Rename Device", isPresented: Binding(
            get: { renameTarget != nil }, set: { if !$0 { renameTarget = nil } }
        ), presenting: renameTarget) { device in
            TextField("Name", text: $renameDraft)
            Button("Cancel", role: .cancel) {}
            Button("Save") {
                let name = renameDraft.trimmingCharacters(in: .whitespacesAndNewlines)
                Task {
                    if device.id == state?.currentDevice.id {
                        await coordinator.saveMemberName(name)
                    } else {
                        await coordinator.renameDevice(unit: unit, id: device.id, name: name)
                    }
                }
            }
            .disabled(!(1...48).contains(renameDraft.trimmingCharacters(in: .whitespacesAndNewlines).unicodeScalars.count))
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
            get: {
                targetVoiceChallengeUnit != nil
                    ? coordinator.activeVoiceDeviceChallenge
                    : nil
            },
            set: { if $0 == nil { coordinator.dismissVoiceDeviceChallenge() } }
        )) { challenge in
            let targetUnit = targetVoiceChallengeUnit ?? unit
            VoiceDeviceSignInSheet(
                challenge: challenge,
                unitName: targetUnit.friendlyName,
                statusText: coordinator.voiceDeviceSignInStatus ?? "Waiting for sign-in...",
                onPoll: { pollImmediately in
                    await coordinator.pollVoiceDeviceSignIn(
                        unit: targetUnit,
                        challenge: challenge,
                        pollImmediately: pollImmediately
                    )
                },
                onCheckNow: {
                    await coordinator.checkVoiceDeviceSignInNow(unit: targetUnit, challenge: challenge)
                },
                onCancel: { coordinator.dismissVoiceDeviceChallenge() }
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

    @ViewBuilder
    private func homeSyncScopeBanner(for home: QuackHome) -> some View {
        let summary = coordinator.homeSyncSummary(for: home.id)
        let aiIssues = coordinator.homeVoiceIssues(in: home.id)
        let driftedIssues = aiIssues.filter { $0.audit.hasDrift }
        let allSynced = summary.unlinked.isEmpty && aiIssues.isEmpty
        QuackBentoCard(role: .panel, padding: 14) {
            VStack(alignment: .leading, spacing: 8) {
                HStack(spacing: 8) {
                    Image(systemName: aiIssues.isEmpty ? "house.fill" : "exclamationmark.triangle.fill")
                        .font(.system(size: 13, weight: .bold))
                        .foregroundStyle(aiIssues.isEmpty ? palette.butter.color : QuackTokens.Semantic.warn.color)
                    Text(home.name)
                        .font(QuackFont.headline())
                        .foregroundStyle(palette.inkWhite.color)
                    Spacer()
                    QuackStampBadge(
                        text: !aiIssues.isEmpty
                            ? "\(aiIssues.count) Out of Sync"
                            : (summary.total <= 1
                                ? "1 Display"
                                : (allSynced ? "\(summary.linked)/\(summary.total) Synced" : "\(summary.linked)/\(summary.total) Linked")),
                        color: !aiIssues.isEmpty
                            ? QuackTokens.Semantic.warn.color
                            : (allSynced ? QuackTokens.Semantic.ok.color : palette.butter.color)
                    )
                }

                Text(
                    summary.total <= 1
                        ? "Changes save to \(unit.friendlyName)."
                        : (summary.unlinked.isEmpty
                            ? "Linked displays in \(home.name) share these settings."
                            : "\(summary.unlinked.count) display\(summary.unlinked.count == 1 ? "" : "s") waiting to connect.")
                )
                .font(QuackFont.caption())
                .foregroundStyle(palette.idleInk.color)

                if !aiIssues.isEmpty {
                    VStack(alignment: .leading, spacing: 8) {
                        ForEach(aiIssues, id: \.unit.id) { item in
                            VStack(alignment: .leading, spacing: 6) {
                                Text(
                                    item.audit.hasDrift
                                        ? "• \(item.unit.friendlyName) is on \(item.audit.actualRoute.shortLabel)\(item.audit.isReady ? "" : " (not connected)") instead of \(item.audit.homeRoute?.shortLabel ?? "Home AI")"
                                        : "• \(item.unit.friendlyName) is on \(item.audit.actualRoute.shortLabel), which is not connected"
                                )
                                .font(QuackFont.caption())
                                .foregroundStyle(QuackTokens.Semantic.warn.color)

                                if !item.audit.isReady {
                                    if item.audit.actualRoute == .openaiCodex {
                                        QuackActionButton(
                                            title: "Sign in to ChatGPT on \(item.unit.friendlyName)",
                                            systemImage: "person.badge.key.fill",
                                            tone: .butter,
                                            fullWidth: true,
                                            compact: true,
                                            isDisabled: coordinator.isStartingVoiceDeviceSignIn != nil
                                        ) {
                                            Task {
                                                await coordinator.startVoiceDeviceSignIn(unit: item.unit, kind: .openaiCodex)
                                            }
                                        }
                                    } else if item.audit.actualRoute == .xaiGrok {
                                        QuackActionButton(
                                            title: "Sign in to xAI Grok on \(item.unit.friendlyName)",
                                            systemImage: "person.badge.key.fill",
                                            tone: .butter,
                                            fullWidth: true,
                                            compact: true,
                                            isDisabled: coordinator.isStartingVoiceDeviceSignIn != nil
                                        ) {
                                            Task {
                                                await coordinator.startVoiceDeviceSignIn(unit: item.unit, kind: .xaiOauth)
                                            }
                                        }
                                    } else if item.audit.actualRoute == .gemini {
                                        QuackActionButton(
                                            title: "Add Gemini Key for \(item.unit.friendlyName)",
                                            systemImage: "key.fill",
                                            tone: .butter,
                                            fullWidth: true,
                                            compact: true
                                        ) {
                                            editingAIProviderUnit = item.unit
                                            editingAIProvider = coordinator.state(for: item.unit.id)?.auth.providers.first(where: { $0.id.lowercased() == "gemini" })
                                                ?? AIProviderStatus(id: "gemini", label: "Google Gemini", configured: false, source: nil, hint: nil, updatedAt: nil)
                                        }
                                    }
                                }
                            }
                        }
                        if !driftedIssues.isEmpty {
                            QuackActionButton(
                                title: isLinkingHomePeers ? "Syncing Displays..." : "Sync \(home.name) AI to All Displays",
                                systemImage: "arrow.triangle.2.circlepath",
                                tone: .butter,
                                fullWidth: true,
                                compact: true,
                                isDisabled: isLinkingHomePeers
                            ) {
                                isLinkingHomePeers = true
                                Task {
                                    defer { isLinkingHomePeers = false }
                                    _ = await coordinator.syncHomeAI(in: home.id)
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

                if !summary.unlinked.isEmpty {
                    QuackActionButton(
                        title: isLinkingHomePeers ? "Linking Displays..." : "Link & Sync \(home.name)",
                        systemImage: "link.badge.plus",
                        tone: .butter,
                        fullWidth: true,
                        isDisabled: isLinkingHomePeers
                    ) {
                        isLinkingHomePeers = true
                        Task {
                            defer { isLinkingHomePeers = false }
                            _ = await coordinator.autoLinkSameHomePeers(in: home.id, surfaceNotice: true)
                        }
                    }
                }
            }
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
                    QuackBrandIcon(assetName: "brand-home-assistant", size: 22, framed: true)

                    VStack(alignment: .leading, spacing: 2) {
                        if ha.configured {
                            Text(ha.hassUrl ?? "Home Assistant")
                                .font(QuackFont.tabular(14, bold: true))
                                .lineLimit(1)
                            Text(ha.sourceLabel)
                                .font(QuackFont.caption())
                                .foregroundStyle(palette.idleInk.color)
                        } else {
                            Text("Smart Home")
                                .font(QuackFont.body())
                            Text("Wi-Fi auto-detect · Safari sign-in")
                                .font(QuackFont.caption())
                                .foregroundStyle(palette.idleInk.color)
                        }
                    }

                    Spacer()

                    if isOwner {
                        QuackActionButton(
                            title: ha.configured ? "Manage" : "Connect",
                            tone: ha.configured ? .panel : .butter,
                            compact: true,
                            minWidth: 76
                        ) {
                            showHomeAssistantSheet = true
                        }
                    }
                }

                if isOwner, !ha.flockPeers.isEmpty {
                    Divider().overlay(palette.ruleTop.color)
                    HStack {
                        QuackSectionEyebrow(title: "Display Sync")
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

    // MARK: - Card 1: Local AI Server (Orin / Custom OpenAI-Compatible)

    private var localAIServerCard: some View {
        let local = state?.aiConfig?.localServer ?? LocalServerSnapshot()
        let probe = coordinator.aiProbeResultsByUnitId[unit.id]
        let hasURL = !local.baseUrl.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty

        return QuackBentoCard(role: .panel, padding: 16) {
            VStack(alignment: .leading, spacing: 12) {
                HStack {
                    QuackSectionEyebrow(title: "Local AI Server")
                    Spacer()
                    if let probe {
                        QuackStampBadge(
                            text: probe.ok ? "Connected · \(probe.latencyMs)ms" : "Offline",
                            color: probe.ok ? QuackTokens.Semantic.ok.color : QuackTokens.Semantic.danger.color
                        )
                    } else {
                        QuackStampBadge(
                            text: hasURL ? "Configured" : "Not set",
                            color: hasURL ? QuackTokens.Semantic.ok.color : nil
                        )
                    }
                }

                VStack(alignment: .leading, spacing: 4) {
                    Text(hasURL ? local.baseUrl : "Use your own server at home")
                        .font(hasURL ? QuackFont.tabular(12.5, bold: true) : QuackFont.body())
                        .foregroundStyle(hasURL ? palette.inkWhite.color : palette.idleInk.color)
                        .lineLimit(1)
                    if let probe, probe.ok {
                        let caps = [
                            probe.capabilities.realtime ? "Live voice" : nil,
                            probe.capabilities.asr ? "Listening" : nil,
                            probe.capabilities.chat ? "Chat" : nil,
                            probe.capabilities.tts ? "Speech" : nil,
                        ].compactMap { $0 }
                        let tempSuffix = probe.tjC.map { String(format: " · %.1f°C", $0) } ?? ""
                        Text("\(caps.joined(separator: " · ")) · \(probe.models.count) models\(tempSuffix)")
                            .font(QuackFont.caption())
                            .foregroundStyle(QuackTokens.Semantic.ok.color)
                            .lineLimit(2)
                    } else if local.hasApiKey {
                        Text("Server key \(local.apiKeyHint ?? "saved")")
                            .font(QuackFont.caption())
                            .foregroundStyle(palette.idleInk.color)
                    } else {
                        Text("Check which voice and chat features are available.")
                            .font(QuackFont.caption())
                            .foregroundStyle(palette.idleInk.color)
                    }
                }

                if isOwner {
                    HStack(spacing: 8) {
                        QuackActionButton(
                            title: hasURL ? "Configure" : "Set Up Server",
                            tone: hasURL ? .panel : .butter,
                            fullWidth: !hasURL,
                            compact: true
                        ) {
                            showLocalAIServerSheet = true
                        }
                        if hasURL {
                            QuackActionButton(
                                title: coordinator.isProbingAIServer ? "Testing…" : "Test",
                                tone: .panel,
                                compact: true,
                                isDisabled: coordinator.isProbingAIServer
                            ) {
                                Task {
                                    _ = await coordinator.probeAIServer(
                                        unit: unit,
                                        serverURL: local.baseUrl,
                                        allowLanHttp: local.allowLanHttp,
                                        allowLoopback: local.allowLoopback,
                                        allowTailscale: local.allowTailscale
                                    )
                                }
                            }
                            QuackActionButton(
                                title: "Use All",
                                tone: .butter,
                                compact: true
                            ) {
                                Task {
                                    let preset = (probe?.capabilities.realtime == false && probe?.capabilities.asr == true)
                                        ? "voice_modular_and_brain"
                                        : "voice_and_brain"
                                    _ = await coordinator.saveLocalAIServer(
                                        unit: unit,
                                        serverURL: local.baseUrl,
                                        allowLanHttp: local.allowLanHttp,
                                        allowLoopback: local.allowLoopback,
                                        allowTailscale: local.allowTailscale,
                                        applyPreset: preset
                                    )
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // MARK: - Card 2: Voice Conversations (System 1)

    private var voiceSystem1Card: some View {
        let currentRouting = VoiceRoutingOption.parse(state?.settings.settings.voiceProvider)
        let aiConfig = state?.aiConfig ?? RuntimeAiConfigSnapshot()
        let activeRuntime = aiConfig.voiceRuntime
        let activeBadge: String = {
            if let active = activeRuntime.activeProvider, !active.isEmpty {
                return VoiceRoutingOption.parse(active).shortLabel
            }
            if let effective = activeRuntime.effectiveVoiceProvider, !effective.isEmpty {
                return VoiceRoutingOption.parse(effective).shortLabel
            }
            return currentRouting.shortLabel
        }()

        return QuackBentoCard(role: .panel, padding: 16) {
            VStack(alignment: .leading, spacing: 12) {
                HStack {
                    QuackSectionEyebrow(title: "Voice Conversations")
                    Spacer()
                    QuackStampBadge(
                        text: activeBadge,
                        color: activeRuntime.activeProvider != nil ? QuackTokens.Semantic.ok.color : nil
                    )
                }

                if activeRuntime.billingAlerts?.geminiCreditsDepleted == true ||
                    state?.apiUsage?.billingAlerts?.geminiCreditsDepleted == true {
                    Label("Gemini credits ran out. Add credits or choose another voice.", systemImage: "exclamationmark.triangle.fill")
                        .font(QuackFont.body())
                        .foregroundStyle(QuackTokens.Semantic.warn.color)
                        .padding(12)
                        .background(QuackTokens.Semantic.warn.color.opacity(0.12), in: RoundedRectangle(cornerRadius: 12))
                } else if !activeRuntime.cooldownsUntil.isEmpty {
                    let cooled = activeRuntime.cooldownsUntil.keys.sorted().map { VoiceRoutingOption.parse($0).shortLabel }.joined(separator: ", ")
                    Text("Temporarily unavailable · \(cooled)")
                        .font(QuackFont.caption())
                        .foregroundStyle(QuackTokens.Semantic.warn.color)
                }

                if isOwner {
                    liveVoiceRoutingStrip
                } else if state != nil {
                    Text("\(currentRouting.displayName) · Only owners can change this.")
                        .font(QuackFont.caption())
                        .foregroundStyle(palette.idleInk.color)
                }
            }
        }
    }

    // MARK: - Card 3: Creative Tasks (System 2)

    private var brainSystem2Card: some View {
        let aiConfig = state?.aiConfig ?? RuntimeAiConfigSnapshot()
        let s2 = aiConfig.system2
        let preset = System2PresetOption.parse(s2.preset)
        let primaryActive = aiConfig.system2Active.first(where: { !$0.id.hasPrefix("s2-override-") })
            ?? aiConfig.system2Active.first
        let activeFirst = primaryActive?.id
            .replacingOccurrences(of: "s2-primary-", with: "")
            .replacingOccurrences(of: "auto-", with: "")
        let badgeText = activeFirst.map { "\($0) · Live" } ?? preset.shortLabel
        let routingAccent = palette.id.isLight ? palette.panelAccent.color : palette.butter.color

        return QuackBentoCard(role: .panel, padding: 16) {
            VStack(alignment: .leading, spacing: 12) {
                HStack {
                    QuackSectionEyebrow(title: "Creative Tasks")
                    Spacer()
                    QuackStampBadge(
                        text: badgeText,
                        color: activeFirst != nil ? QuackTokens.Semantic.ok.color : nil
                    )
                }

                Text("Choose AI for boards, artwork and sounds.")
                    .font(QuackFont.caption())
                    .foregroundStyle(palette.idleInk.color)

                if isOwner {
                    HStack(spacing: 8) {
                        Menu {
                            ForEach(System2PresetOption.allCases) { option in
                                Button {
                                    var next = s2
                                    if option.rawValue != s2.preset {
                                        next.model = ""
                                    }
                                    next.preset = option.rawValue
                                    if option == .customOpenai
                                        && next.customBaseUrl.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                                    {
                                        brainSheetDraftOverride = next
                                        showBrainSystem2Sheet = true
                                    } else {
                                        Task { _ = await coordinator.updateAISystem2Config(unit: unit, config: next) }
                                    }
                                } label: {
                                    if option == preset {
                                        Label(option.displayName, systemImage: "checkmark")
                                    } else {
                                        Text(option.displayName)
                                    }
                                }
                            }
                        } label: {
                            HStack(spacing: 5) {
                                Text(preset.displayName)
                                    .font(QuackFont.tabular(12, bold: true))
                                    .lineLimit(1)
                                Spacer(minLength: 4)
                                Image(systemName: "chevron.up.chevron.down")
                                    .font(.system(size: 9, weight: .bold))
                            }
                            .foregroundStyle(routingAccent)
                            .padding(.horizontal, 10)
                            .frame(minHeight: 36)
                            .background(
                                RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous)
                                    .fill(palette.raisedBg.color)
                                    .overlay(
                                        RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous)
                                            .strokeBorder(routingAccent.opacity(0.45), lineWidth: 1)
                                    )
                            )
                        }

                        QuackActionButton(title: "Roles", tone: .panel, compact: true, minWidth: 74) {
                            showBrainSystem2Sheet = true
                        }
                    }

                    if !s2.model.isEmpty {
                        Text("Model: \(s2.model)")
                            .font(QuackFont.tabular(11.5, bold: false))
                            .foregroundStyle(palette.idleInk.color)
                    }
                }
            }
        }
    }

    // MARK: - Card 4: Cloud Accounts, API Keys & Usage

    private var aiProvidersCard: some View {
        let providers = (state?.auth.providers ?? []).filter { $0.id.lowercased() != "local_server" }
        let codex = providers.first(where: { $0.id.lowercased() == "openai_codex" })
            ?? AIProviderStatus(id: "openai_codex", label: "ChatGPT (Sign in with GPT)", configured: false)
        let xai = providers.first(where: { $0.id.lowercased() == "xai_oauth" })
            ?? AIProviderStatus(id: "xai_oauth", label: "xAI Grok (Sign in with xAI)", configured: false)
        let apiKeySpecs: [(id: String, title: String, icon: String, caps: String)] = [
            ("gemini", "Google Gemini", "brand-gemini", "Voice, chat, search and images"),
            ("openai", "OpenAI", "brand-openai", "Chat and voice"),
            ("anthropic", "Anthropic", "brand-anthropic", "Creative tasks"),
            ("openrouter", "OpenRouter", "brand-openrouter", "Creative tasks"),
        ]
        let anyConfigured = providers.contains(where: \.configured)

        return QuackBentoCard(role: .panel, padding: 16) {
            VStack(alignment: .leading, spacing: 12) {
                HStack {
                    QuackSectionEyebrow(title: "Cloud Accounts & Keys")
                    Spacer()
                    if state != nil && !isOwner {
                        QuackStampBadge(text: "Member", color: palette.idleInk.color)
                    } else {
                        QuackStampBadge(
                            text: anyConfigured ? "Connected" : "Optional",
                            color: anyConfigured ? QuackTokens.Semantic.ok.color : nil
                        )
                    }
                }

                voiceDeviceProviderRow(kind: .openaiCodex, status: codex)

                Divider().overlay(palette.ruleTop.color)

                voiceDeviceProviderRow(kind: .xaiOauth, status: xai)

                ForEach(apiKeySpecs, id: \.id) { spec in
                    let status = providers.first(where: { $0.id.lowercased() == spec.id })
                        ?? AIProviderStatus(id: spec.id, label: spec.title, configured: false)
                    Divider().overlay(palette.ruleTop.color)
                    HStack(spacing: 12) {
                        QuackBrandIcon(assetName: spec.icon, size: 20, framed: true)

                        VStack(alignment: .leading, spacing: 2) {
                            Text(spec.title)
                                .font(QuackFont.body())
                                .lineLimit(1)
                            Text(status.configured ? (status.hint.map { "Key \($0) · \(spec.caps)" } ?? "Saved · \(spec.caps)") : spec.caps)
                                .font(status.configured ? QuackFont.tabular(11, bold: false) : QuackFont.caption())
                                .foregroundStyle(status.configured ? QuackTokens.Semantic.ok.color : palette.idleInk.color)
                                .lineLimit(1)
                        }

                        Spacer(minLength: 8)

                        if isOwner {
                            QuackActionButton(
                                title: status.configured ? "Edit" : "Add Key",
                                tone: status.configured ? .panel : .butter,
                                compact: true,
                                minWidth: 84
                            ) {
                                editingAIProvider = status
                            }
                        }
                    }
                }

                if state != nil && !isOwner {
                    HStack(alignment: .top, spacing: 8) {
                        Image(systemName: "lock.fill")
                            .font(.system(size: 11, weight: .semibold))
                            .foregroundStyle(palette.id.isLight ? palette.panelAccent.color : palette.butter.color)
                            .padding(.top, 2)
                        Text("Only owners can change AI services.")
                            .font(QuackFont.caption())
                            .foregroundStyle(palette.idleInk.color)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                    .padding(10)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(
                        palette.trackBg.color,
                        in: RoundedRectangle(cornerRadius: QuackTokens.Radii.track, style: .continuous)
                    )
                    .overlay(
                        RoundedRectangle(cornerRadius: QuackTokens.Radii.track, style: .continuous)
                            .strokeBorder(palette.ruleTop.color, lineWidth: 1)
                    )
                }

                if let usage = state?.apiUsage {
                    Divider().overlay(palette.ruleTop.color)
                    apiUsageStrip(usage)
                }
                if let providers = state?.apiUsage?.byProvider ?? state?.aiConfig?.voiceRuntime.byProvider {
                    if let chat = providers["openai_codex"] ?? providers["chatgpt"] {
                        providerUsageRow("ChatGPT", usage: chat)
                    }
                    if let grok = providers["xai_grok"] ?? providers["grok"] {
                        providerUsageRow("Grok", usage: grok)
                    }
                }
            }
        }
    }

    @ViewBuilder
    private func voiceDeviceProviderRow(kind: VoiceDeviceAuthKind, status: AIProviderStatus) -> some View {
        let isStarting = coordinator.isStartingVoiceDeviceSignIn == kind
        let iconName = kind == .openaiCodex ? "brand-openai" : "brand-grok"
        let connectedSubtitle = kind == .openaiCodex ? "Signed in · Live Voice" : "Signed in · Grok Voice"
        let homeOwnerUnits: [SavedUnit] = {
            guard let home else { return [unit] }
            let owners = coordinator.unitStore.units(in: home.id).filter {
                coordinator.state(for: $0.id)?.isOwner == true
            }
            return owners.isEmpty ? [unit] : owners
        }()
        let missingUnits = homeOwnerUnits.filter { member in
            let configured = coordinator.state(for: member.id)?.auth.providers.first(where: {
                $0.id.lowercased() == kind.rawValue.lowercased()
            })?.configured ?? false
            return !configured
        }
        let connectedCount = max(0, homeOwnerUnits.count - missingUnits.count)
        let partialCoverage = status.configured && !missingUnits.isEmpty
        let subtitleText: String = {
            if partialCoverage {
                let names = missingUnits.map(\.friendlyName).joined(separator: ", ")
                return "Connected on \(connectedCount)/\(homeOwnerUnits.count) · Missing: \(names)"
            }
            return status.configured ? connectedSubtitle : kind.subtitle
        }()
        let subtitleColor: Color = {
            if partialCoverage { return QuackTokens.Semantic.warn.color }
            return status.configured ? QuackTokens.Semantic.ok.color : palette.idleInk.color
        }()

        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 12) {
                QuackBrandIcon(assetName: iconName, size: 20, framed: true)

                VStack(alignment: .leading, spacing: 2) {
                    Text(kind.displayTitle)
                        .font(QuackFont.body())
                        .lineLimit(1)
                    Text(subtitleText)
                        .font(QuackFont.caption())
                        .foregroundStyle(subtitleColor)
                        .lineLimit(2)
                }

                Spacer(minLength: 8)

                if isOwner {
                    if isStarting {
                        ProgressView()
                            .controlSize(.small)
                            .frame(minWidth: 84, minHeight: 36)
                    } else if status.configured {
                        Menu {
                            ForEach(missingUnits) { missing in
                                Button {
                                    Task { await coordinator.startVoiceDeviceSignIn(unit: missing, kind: kind) }
                                } label: {
                                    Label("Sign In on \(missing.friendlyName)", systemImage: "person.badge.key.fill")
                                }
                            }
                            Button {
                                Task { await coordinator.startVoiceDeviceSignIn(unit: unit, kind: kind) }
                            } label: {
                                Label("Sign In Again on \(unit.friendlyName)", systemImage: "arrow.clockwise")
                            }
                            Button(role: .destructive) {
                                Task { await coordinator.disconnectAIProvider(unit: unit, providerId: kind.rawValue) }
                            } label: {
                                Label("Disconnect \(kind.displayTitle)", systemImage: "trash")
                            }
                        } label: {
                            HStack(spacing: 5) {
                                Circle()
                                    .fill(partialCoverage ? QuackTokens.Semantic.warn.color : QuackTokens.Semantic.ok.color)
                                    .frame(width: 6, height: 6)
                                Text("Manage")
                                    .font(QuackFont.caption())
                                    .fontWeight(.semibold)
                                Image(systemName: "chevron.up.chevron.down")
                                    .font(.system(size: 9, weight: .bold))
                                    .foregroundStyle(palette.idleInk.color)
                            }
                            .foregroundStyle(palette.inkWhite.color)
                            .padding(.horizontal, 10)
                            .frame(minWidth: 84, minHeight: 36)
                            .background(
                                RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous)
                                    .fill(palette.raisedBg.color)
                                    .overlay(
                                        RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous)
                                            .strokeBorder(palette.ruleTop.color, lineWidth: 1)
                                    )
                            )
                            .frame(minHeight: 44)
                            .contentShape(Rectangle())
                        }
                        .accessibilityLabel("Manage \(kind.displayTitle)")
                    } else {
                        QuackActionButton(
                            title: "Sign In",
                            tone: .butter,
                            compact: true,
                            minWidth: 84,
                            isDisabled: coordinator.isStartingVoiceDeviceSignIn != nil
                        ) {
                            Task { await coordinator.startVoiceDeviceSignIn(unit: unit, kind: kind) }
                        }
                    }
                }
            }

            if isOwner && partialCoverage {
                ForEach(missingUnits) { missing in
                    QuackActionButton(
                        title: "Sign in to \(kind == .openaiCodex ? "ChatGPT" : "xAI Grok") on \(missing.friendlyName)",
                        systemImage: "person.badge.key.fill",
                        tone: .butter,
                        fullWidth: true,
                        compact: true,
                        isDisabled: coordinator.isStartingVoiceDeviceSignIn != nil
                    ) {
                        Task { await coordinator.startVoiceDeviceSignIn(unit: missing, kind: kind) }
                    }
                }
            }
        }
    }

    private var liveVoiceRoutingStrip: some View {
        let currentRouting = VoiceRoutingOption.parse(state?.settings.settings.voiceProvider)
        let currentCodexVoice = state?.settings.settings.codexVoice ?? "sol"
        let currentXaiVoice = state?.settings.settings.xaiVoice ?? "ara"
        let aiConfig = state?.aiConfig ?? RuntimeAiConfigSnapshot()
        let providers = state?.auth.providers ?? []
        let hasCodex = providers.first(where: { $0.id.lowercased() == "openai_codex" })?.configured ?? false
        let hasXai = providers.first(where: { $0.id.lowercased() == "xai_oauth" })?.configured ?? false
        let hasGemini = providers.first(where: { $0.id.lowercased() == "gemini" })?.configured ?? false
        let hasLocalRt = aiConfig.hasLocalRealtime
        let hasLocalMod = aiConfig.hasLocalModular
        let hasLocal = hasLocalRt || hasLocalMod
        let panelShape = RoundedRectangle(cornerRadius: QuackTokens.Radii.track, style: .continuous)
        let routingAccent = palette.id.isLight ? palette.panelAccent.color : palette.butter.color
        let isOptionReady: (VoiceRoutingOption) -> Bool = { opt in
            switch opt {
            case .auto: hasLocal || hasCodex || hasXai || hasGemini
            case .localRealtime: hasLocalRt
            case .localModular: hasLocalMod
            case .openaiCodex: hasCodex
            case .xaiGrok: hasXai
            case .gemini: hasGemini
            }
        }
        let unconfiguredHint: String? = {
            guard !isOptionReady(currentRouting) else { return nil }
            switch currentRouting {
            case .openaiCodex:
                return "Sign in to ChatGPT on \(unit.friendlyName)."
            case .xaiGrok:
                return "Sign in to Grok on \(unit.friendlyName)."
            case .gemini:
                return "Add a Gemini key for \(unit.friendlyName)."
            case .localRealtime, .localModular:
                return "Enter your home server address."
            case .auto:
                return "Choose a voice service to start."
            }
        }()

        return VStack(alignment: .leading, spacing: 10) {
            if let unconfiguredHint {
                HStack(alignment: .top, spacing: 8) {
                    Image(systemName: "exclamationmark.triangle.fill")
                        .font(.system(size: 13, weight: .semibold))
                        .foregroundStyle(QuackTokens.Semantic.warn.color)
                        .padding(.top, 1)
                    Text(unconfiguredHint)
                        .font(QuackFont.caption())
                        .foregroundStyle(QuackTokens.Semantic.warn.color)
                        .fixedSize(horizontal: false, vertical: true)
                }
                .padding(10)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(QuackTokens.Semantic.warn.color.opacity(0.12), in: panelShape)
                .overlay(panelShape.strokeBorder(QuackTokens.Semantic.warn.color.opacity(0.4), lineWidth: 1))
            }

            HStack(spacing: 8) {
                VStack(alignment: .leading, spacing: 2) {
                    Text("ROUTING MODE")
                        .font(QuackFont.eyebrow())
                        .tracking(0.8)
                        .foregroundStyle(palette.idleInk.color)
                    Text(currentRouting.displayName)
                        .font(QuackFont.caption())
                        .foregroundStyle(palette.idleInk.color)
                        .lineLimit(1)
                }
                Spacer(minLength: 8)
                Menu {
                    ForEach(VoiceRoutingOption.allCases) { option in
                        let ready = isOptionReady(option)
                        let labelText = ready || option == .auto
                            ? option.displayName
                            : "\(option.displayName) · Not connected"
                        Button {
                            Task {
                                _ = await coordinator.updateAIVoiceConfig(
                                    unit: unit,
                                    voiceProvider: option.rawValue
                                )
                            }
                        } label: {
                            if option == currentRouting {
                                Label(labelText, systemImage: "checkmark")
                            } else {
                                Text(labelText)
                            }
                        }
                    }
                } label: {
                    HStack(spacing: 5) {
                        Text(currentRouting.shortLabel)
                            .font(QuackFont.tabular(11.5, bold: true))
                        Image(systemName: "chevron.up.chevron.down")
                            .font(.system(size: 9, weight: .bold))
                    }
                    .foregroundStyle(routingAccent)
                    .padding(.horizontal, 10)
                    .frame(minHeight: 32)
                    .background(
                        RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous)
                            .fill(palette.raisedBg.color)
                            .overlay(
                                RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous)
                                    .strokeBorder(routingAccent.opacity(0.45), lineWidth: 1)
                            )
                    )
                }
                .accessibilityLabel("Live voice provider")
            }

            // Contextual Local Voice row (only when Local Realtime / Modular or Auto+Local)
            if currentRouting == .localRealtime || currentRouting == .localModular || (currentRouting == .auto && hasLocal) {
                HStack(spacing: 8) {
                    Menu {
                        ForEach(VoiceProviderPreferences.localCanonicalVoices, id: \.self) { voiceName in
                            Button {
                                var rt = aiConfig.localRealtime
                                var md = aiConfig.localModular
                                rt.voice = voiceName
                                md.ttsVoice = voiceName
                                Task {
                                    _ = await coordinator.updateAIVoiceConfig(
                                        unit: unit,
                                        localRealtime: rt,
                                        localModular: md
                                    )
                                }
                            } label: {
                                let activeVoice = currentRouting == .localModular ? aiConfig.localModular.ttsVoice : aiConfig.localRealtime.voice
                                if voiceName == activeVoice.lowercased() {
                                    Label(voiceName.capitalized, systemImage: "checkmark")
                                } else {
                                    Text(voiceName.capitalized)
                                }
                            }
                        }
                    } label: {
                        let activeVoice = currentRouting == .localModular ? aiConfig.localModular.ttsVoice : aiConfig.localRealtime.voice
                        HStack(spacing: 6) {
                            Image(systemName: "waveform")
                                .font(.system(size: 12, weight: .semibold))
                                .foregroundStyle(palette.idleInk.color)
                            Text("Local")
                                .font(QuackFont.caption())
                                .foregroundStyle(palette.idleInk.color)
                            Spacer(minLength: 4)
                            Text(activeVoice.capitalized)
                                .font(QuackFont.tabular(12, bold: true))
                                .foregroundStyle(palette.inkWhite.color)
                            Image(systemName: "chevron.up.chevron.down")
                                .font(.system(size: 9, weight: .bold))
                                .foregroundStyle(palette.idleInk.color)
                        }
                        .padding(.horizontal, 10)
                        .frame(maxWidth: .infinity, minHeight: 36)
                        .background(
                            RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous)
                                .fill(palette.raisedBg.color)
                                .overlay(
                                    RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous)
                                        .strokeBorder(palette.ruleTop.color, lineWidth: 1)
                                )
                        )
                    }

                    QuackActionButton(title: "Customize", tone: .panel, compact: true, minWidth: 82) {
                        showLocalVoiceConfigSheet = true
                    }
                }
            }

            // Contextual Cloud voice pickers (only shown for active/connected providers)
            let showCodex = currentRouting == .openaiCodex || (currentRouting == .auto && hasCodex)
            let showXai = currentRouting == .xaiGrok || (currentRouting == .auto && hasXai)
            let showGemini = currentRouting == .gemini || (currentRouting == .auto && hasGemini)
            if showCodex || showXai || showGemini {
                HStack(spacing: 8) {
                    if showCodex {
                        Menu {
                            ForEach(VoiceProviderPreferences.chatgptLiveVoices, id: \.self) { voiceName in
                                Button {
                                    Task {
                                        await coordinator.updateVoiceProviderPreferences(
                                            unit: unit,
                                            codexVoice: voiceName
                                        )
                                    }
                                } label: {
                                    if voiceName == currentCodexVoice.lowercased() {
                                        Label(voiceName.capitalized, systemImage: "checkmark")
                                    } else {
                                        Text(voiceName.capitalized)
                                    }
                                }
                            }
                        } label: {
                            voiceSelectorCell(
                                assetName: "brand-openai",
                                providerLabel: "GPT",
                                voiceName: currentCodexVoice.capitalized
                            )
                        }
                        .accessibilityLabel("ChatGPT voice")
                    }

                    if showXai {
                        Menu {
                            ForEach(VoiceProviderPreferences.xaiLiveVoices, id: \.self) { voiceName in
                                Button {
                                    Task {
                                        await coordinator.updateVoiceProviderPreferences(
                                            unit: unit,
                                            xaiVoice: voiceName
                                        )
                                    }
                                } label: {
                                    if voiceName == currentXaiVoice.lowercased() {
                                        Label(voiceName.capitalized, systemImage: "checkmark")
                                    } else {
                                        Text(voiceName.capitalized)
                                    }
                                }
                            }
                        } label: {
                            voiceSelectorCell(
                                assetName: "brand-grok",
                                providerLabel: "Grok",
                                voiceName: currentXaiVoice.capitalized
                            )
                        }
                        .accessibilityLabel("Grok voice")
                    }

                    if showGemini {
                        Menu {
                            ForEach(VoiceProviderPreferences.geminiLiveVoices, id: \.self) { voiceName in
                                Button {
                                    Task {
                                        _ = await coordinator.updateAIVoiceConfig(
                                            unit: unit,
                                            geminiVoice: voiceName
                                        )
                                    }
                                } label: {
                                    let activeGem = aiConfig.geminiVoice.isEmpty ? "Kore" : aiConfig.geminiVoice
                                    if voiceName.lowercased() == activeGem.lowercased() {
                                        Label(voiceName, systemImage: "checkmark")
                                    } else {
                                        Text(voiceName)
                                    }
                                }
                            }
                        } label: {
                            voiceSelectorCell(
                                assetName: "brand-gemini",
                                providerLabel: "Gemini",
                                voiceName: aiConfig.geminiVoice.isEmpty ? "Kore" : aiConfig.geminiVoice
                            )
                        }
                        .accessibilityLabel("Gemini voice")
                    }
                }
            }

            Text("Linked displays share voice and AI settings.")
                .font(QuackFont.caption())
                .foregroundStyle(palette.idleInk.color)
                .fixedSize(horizontal: false, vertical: true)
        }
        .padding(12)
        .background(palette.trackBg.color, in: panelShape)
        .overlay(panelShape.strokeBorder(palette.ruleTop.color, lineWidth: 1))
    }

    private func voiceSelectorCell(assetName: String, providerLabel: String, voiceName: String) -> some View {
        let cellShape = RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous)
        return HStack(spacing: 6) {
            QuackBrandIcon(assetName: assetName, size: 13, tint: palette.idleInk.color)
            Text(providerLabel)
                .font(QuackFont.caption())
                .foregroundStyle(palette.idleInk.color)
            Spacer(minLength: 4)
            Text(voiceName)
                .font(QuackFont.tabular(12, bold: true))
                .foregroundStyle(palette.inkWhite.color)
                .lineLimit(1)
            Image(systemName: "chevron.up.chevron.down")
                .font(.system(size: 9, weight: .bold))
                .foregroundStyle(palette.idleInk.color)
        }
        .padding(.horizontal, 10)
        .frame(maxWidth: .infinity, minHeight: 36)
        .background(palette.raisedBg.color, in: cellShape)
        .overlay(cellShape.strokeBorder(palette.ruleTop.color, lineWidth: 1))
    }

    private func providerUsageRow(_ name: String, usage: ProviderUsage) -> some View {
        VStack(alignment: .leading, spacing: 3) {
            Text("\(name) · \(usage.turns ?? 0) turns")
                .font(QuackFont.body())
            Text(usage.billingLabel)
                .font(QuackFont.caption())
                .foregroundStyle(palette.idleInk.color)
        }
    }

    private func apiUsageStrip(_ usage: ApiUsageSnapshot) -> some View {
        let hasBudget = (usage.monthlyBudgetUsd ?? 0) > 0
        let barColor: Color = usage.isOverBudget
            ? QuackTokens.Semantic.danger.color
            : (usage.clampedProgress >= 0.80 ? QuackTokens.Semantic.warn.color : palette.sky.color)
        let stripShape = RoundedRectangle(cornerRadius: QuackTokens.Radii.track, style: .continuous)
        let barShape = RoundedRectangle(cornerRadius: QuackTokens.Radii.thumb, style: .continuous)

        let imagesPart = usage.month.imageGenerations > 0
            ? " · \(usage.month.imageGenerations) img"
            : ""
        let resetPart = hasBudget ? " · Resets day \(usage.budgetResetDay)" : ""
        let detailLine = "Today ~\(ApiUsageSnapshot.formatUSD(usage.todayCostUsd)) · \(usage.month.turns) turns\(imagesPart)\(resetPart)"

        return VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 8) {
                Text(usage.byProvider == nil ? "Estimated usage" : "Gemini usage")
                    .font(QuackFont.eyebrow())
                    .tracking(0.8)
                    .foregroundStyle(palette.idleInk.color)
                QuackStampBadge(text: "Est.")
                Spacer()
                if isOwner {
                    QuackActionButton(
                        title: hasBudget ? "Cap" : "Set cap",
                        tone: hasBudget ? .panel : .butter,
                        compact: true
                    ) {
                        showUsageBudgetSheet = true
                    }
                }
            }

            Text(usage.conciseUsageLine(canSetCap: isOwner))
                .font(QuackFont.tabular(13.5, bold: true))
                .foregroundStyle(usage.isOverBudget ? QuackTokens.Semantic.danger.color : palette.inkWhite.color)
                .fixedSize(horizontal: false, vertical: true)

            if hasBudget {
                GeometryReader { geo in
                    ZStack(alignment: .leading) {
                        barShape
                            .fill(palette.raisedBg.color)
                            .frame(height: 6)
                        barShape
                            .fill(barColor)
                            .frame(
                                width: max(usage.clampedProgress > 0 ? 6 : 0, geo.size.width * usage.clampedProgress),
                                height: 6
                            )
                    }
                }
                .frame(height: 6)
            }

            Text(usage.byProvider == nil ? detailLine : "All services · " + detailLine)
                .font(QuackFont.caption())
                .foregroundStyle(palette.idleInk.color)
                .lineLimit(1)
        }
        .padding(12)
        .background(palette.trackBg.color, in: stripShape)
        .overlay(stripShape.strokeBorder(palette.trackBorder.color, lineWidth: 1))
        .contentShape(Rectangle())
        .onTapGesture {
            if isOwner {
                showUsageBudgetSheet = true
            }
        }
    }

    // MARK: - Music Services

    private var musicServicesCard: some View {
        QuackBentoCard(role: .panel, padding: 16) {
            VStack(alignment: .leading, spacing: 12) {
                HStack {
                    QuackSectionEyebrow(title: "Music")
                    Spacer()
                    if isOwner {
                        Text("DEFAULT")
                            .font(QuackFont.eyebrow())
                            .tracking(0.8)
                            .foregroundStyle(palette.idleInk.color)
                    }
                }

                let providers = (state?.music.providers ?? []).filter { $0.available != false || !$0.accounts.isEmpty }
                if providers.isEmpty {
                    Text("No music providers available.")
                        .font(QuackFont.subheadline())
                        .foregroundStyle(palette.idleInk.color)
                } else {
                    ForEach(Array(providers.enumerated()), id: \.element.id) { idx, provider in
                        if idx > 0 { Divider().overlay(palette.ruleTop.color) }
                        HStack(spacing: 12) {
                            if let asset = QuackBrandIcon.musicAssetName(for: provider.id) {
                                QuackBrandIcon(assetName: asset, size: 20, framed: true)
                            } else {
                                QuackIconBadge(systemImage: "music.note", tint: palette.sky.color)
                            }

                            VStack(alignment: .leading, spacing: 2) {
                                Text(provider.name)
                                    .font(QuackFont.body())
                                    .lineLimit(1)
                                Text(musicStatusSubtitle(for: provider))
                                    .font(QuackFont.caption())
                                    .foregroundStyle(provider.available == false ? QuackTokens.Semantic.warn.color :
                                        (provider.isDefault ? QuackTokens.Semantic.ok.color : palette.idleInk.color))
                                    .lineLimit(2)
                            }

                            Spacer(minLength: 8)

                            if isOwner && provider.available != false {
                                HStack(spacing: 8) {
                                    if let linkTitle = musicActionLabel(for: provider) {
                                        QuackActionButton(
                                            title: linkTitle,
                                            tone: provider.accounts.isEmpty && provider.id != "apple_music" ? .butter : .panel,
                                            compact: true,
                                            minWidth: 72
                                        ) {
                                            Task { await coordinator.startMusicAccountLink(unit: unit, providerId: provider.id) }
                                        }
                                    }

                                    Button {
                                        if !provider.isDefault {
                                            Task { await coordinator.setDefaultMusicProvider(unit: unit, providerId: provider.id) }
                                        }
                                    } label: {
                                        Image(systemName: provider.isDefault ? "checkmark.circle.fill" : "circle")
                                            .font(.system(size: 21, weight: .semibold))
                                            .foregroundStyle(provider.isDefault ? QuackTokens.Semantic.ok.color : palette.idleInk.color.opacity(0.55))
                                            .frame(width: 34, height: 34)
                                            .contentShape(Rectangle())
                                    }
                                    .buttonStyle(.plain)
                                    .accessibilityLabel(provider.isDefault ? "\(provider.name) is default" : "Set \(provider.name) as default")
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    private func musicStatusSubtitle(for provider: MusicProviderSummary) -> String {
        if provider.available == false { return provider.accountStatusText }
        if provider.id == "apple_music" && provider.accounts.isEmpty {
            return "AirPlay from iPhone"
        }
        return provider.accountStatusText
    }

    private func musicActionLabel(for provider: MusicProviderSummary) -> String? {
        guard let raw = provider.accountLinkTitle else { return nil }
        if provider.id == "apple_music" { return "AirPlay" }
        return raw
    }

    // MARK: - Apple Calendar & Birthdays

    private var calendarCard: some View {
        QuackBentoCard(role: .panel, padding: 16) {
            VStack(alignment: .leading, spacing: 12) {
                HStack {
                    QuackSectionEyebrow(title: "Calendar & Birthdays")
                    Spacer()
                    let count = state?.family.events.count ?? 0
                    QuackStampBadge(text: "\(count) saved")
                }

                HStack(spacing: 12) {
                    QuackIconBadge(systemImage: "calendar", tint: palette.orange.color)
                    VStack(alignment: .leading, spacing: 2) {
                        Text("iPhone Calendars")
                            .font(QuackFont.body())
                        Text(calendarSubtitle)
                            .font(QuackFont.caption())
                            .foregroundStyle(palette.idleInk.color)
                    }
                    Spacer()
                    QuackActionButton(title: "Choose", tone: .butter, compact: true, minWidth: 76) {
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
            let suffix = unit.shareCalendarWithLinked ? " · Shared" : " · Local"
            return "\(count) selected\(suffix)"
        }
        return "Local sync · no display sign-in"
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
                            Text("Private Recall Request")
                                .font(QuackFont.headline())
                            Text("Allow private recall on \(unit.friendlyName)?")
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
                            Text("Speak to \(unit.friendlyName) now.")
                                .font(QuackFont.caption())
                                .foregroundStyle(palette.idleInk.color)
                            Spacer()
                            QuackActionButton(title: "Cancel", tone: .panel, compact: true) {
                                Task { await coordinator.updateVoiceMemory(unit: unit, action: "cancel") }
                            }
                        }
                    } else if consentLower == "idle" {
                        HStack(spacing: 8) {
                            QuackActionButton(title: "Learn Voice", tone: .butter, compact: true) {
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
        let currentId = state?.currentDevice.id
        let ownerCount = devices.filter { $0.role == .owner }.count

        return QuackBentoCard(role: .panel, padding: 16) {
            VStack(alignment: .leading, spacing: 10) {
                HStack {
                    QuackSectionEyebrow(title: "Paired Devices")
                    Spacer()
                    QuackStampBadge(text: "\(devices.count) paired")
                }

                ForEach(Array(devices.enumerated()), id: \.element.id) { idx, dev in
                    let isSelf = dev.id == currentId
                    let canToggleRole = isOwner && !isSelf && !(dev.role == .owner && ownerCount <= 1)
                    let canRevoke = (isOwner && !isSelf) || (!isOwner && isSelf)

                    if idx > 0 { Divider().overlay(palette.ruleTop.color) }
                    HStack(spacing: 12) {
                        QuackIconBadge(
                            systemImage: deviceIcon(for: dev.clientKind),
                            tint: dev.role == .owner ? palette.butter.color : palette.idleInk.color,
                            size: 32
                        )
                        VStack(alignment: .leading, spacing: 2) {
                            Text(dev.deviceName)
                                .font(QuackFont.body())
                                .lineLimit(1)
                            Text(isSelf ? "This device · \(dev.clientKind.uppercased())" : dev.clientKind.uppercased())
                                .font(QuackFont.caption())
                                .foregroundStyle(isSelf ? palette.butter.color : palette.idleInk.color)
                                .lineLimit(1)
                        }
                        Spacer(minLength: 8)

                        if isOwner || isSelf {
                            Button("Rename") {
                                renameTarget = dev
                                renameDraft = dev.deviceName
                            }
                            .font(QuackFont.caption())
                            .disabled(coordinator.isDemoMode)
                        }
                        if canToggleRole || canRevoke {
                            Menu {
                                if canToggleRole {
                                    Button {
                                        let nextRole: DeviceRole = dev.role == .owner ? .member : .owner
                                        Task { await coordinator.setDeviceRole(unit: unit, deviceId: dev.id, role: nextRole) }
                                    } label: {
                                        Label(
                                            dev.role == .owner ? "Change to Member" : "Make Owner",
                                            systemImage: dev.role == .owner ? "person" : "person.badge.key"
                                        )
                                    }
                                }
                                if canRevoke {
                                    Button(role: .destructive) {
                                        Task {
                                            await coordinator.revokeDevice(unit: unit, deviceId: dev.id)
                                            if isSelf {
                                                coordinator.forgetUnit(id: unit.id)
                                            }
                                        }
                                    } label: {
                                        Label(isSelf ? "Leave Display" : "Remove Device", systemImage: "trash")
                                    }
                                }
                            } label: {
                                HStack(spacing: 4) {
                                    Text(dev.role == .owner ? "Owner" : "Member")
                                        .font(QuackFont.tabular(11, bold: true))
                                    Image(systemName: "chevron.up.chevron.down")
                                        .font(.system(size: 9, weight: .bold))
                                }
                                .foregroundStyle(dev.role == .owner ? palette.butter.color : palette.inkWhite.color)
                                .padding(.horizontal, 9)
                                .padding(.vertical, 5)
                                .background(
                                    RoundedRectangle(cornerRadius: QuackTokens.Radii.stamp, style: .continuous)
                                        .fill(palette.raisedBg.color)
                                        .overlay(
                                            RoundedRectangle(cornerRadius: QuackTokens.Radii.stamp, style: .continuous)
                                                .strokeBorder(
                                                    (dev.role == .owner ? palette.butter.color : palette.ruleTop.color).opacity(0.65),
                                                    lineWidth: 1
                                                )
                                        )
                                )
                            }
                            .accessibilityLabel("Manage access for \(dev.deviceName)")
                        } else {
                            QuackStampBadge(
                                text: isSelf ? "Owner (You)" : (dev.role == .owner ? "Owner" : "Member"),
                                color: dev.role == .owner ? palette.butter.color : nil
                            )
                        }
                    }
                    .contextMenu {
                        if canToggleRole {
                            Button {
                                let nextRole: DeviceRole = dev.role == .owner ? .member : .owner
                                Task { await coordinator.setDeviceRole(unit: unit, deviceId: dev.id, role: nextRole) }
                            } label: {
                                Label(
                                    dev.role == .owner ? "Change to Member" : "Make Owner",
                                    systemImage: dev.role == .owner ? "person" : "person.badge.key"
                                )
                            }
                        }
                        if canRevoke {
                            Button(role: .destructive) {
                                Task {
                                    await coordinator.revokeDevice(unit: unit, deviceId: dev.id)
                                    if isSelf {
                                        coordinator.forgetUnit(id: unit.id)
                                    }
                                }
                            } label: {
                                Label(isSelf ? "Leave Display" : "Remove Device", systemImage: "trash")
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
        let initialized = bk?.recoveryKeyInitialized == true
        return QuackBentoCard(role: .panelAlt, padding: 16) {
            VStack(alignment: .leading, spacing: 12) {
                HStack {
                    QuackSectionEyebrow(title: "Encrypted Backup")
                    Spacer()
                    if let bk, initialized {
                        QuackStampBadge(
                            text: bk.recoveryKeyLocked ? "Locked" : "\(bk.trackedFiles) files",
                            color: bk.recoveryKeyLocked ? QuackTokens.Semantic.warn.color : QuackTokens.Semantic.ok.color
                        )
                    } else {
                        QuackStampBadge(text: "Not set")
                    }
                }

                HStack(spacing: 12) {
                    QuackIconBadge(systemImage: "lock.shield.fill", tint: palette.panelAccent.color)
                    VStack(alignment: .leading, spacing: 2) {
                        Text("Encrypted backup")
                            .font(QuackFont.body())
                        Text(bk?.recoveryKeyLocked == true
                             ? "Key locked · rotate with saved key"
                             : (initialized
                                ? "Ready to export or restore"
                                : "Initialize recovery key to enable"))
                            .font(QuackFont.caption())
                            .foregroundStyle(palette.idleInk.color)
                            .lineLimit(1)
                    }
                    Spacer()
                    QuackActionButton(
                        title: initialized ? "Manage" : "Set Up",
                        tone: initialized ? .panel : .butter,
                        compact: true,
                        minWidth: 76
                    ) {
                        showBackupSheet = true
                    }
                }

                if let key = revealedKeyText {
                    HStack {
                        Text(key)
                            .font(QuackFont.tabular(12, bold: true))
                            .textSelection(.enabled)
                        Spacer()
                        QuackActionButton(title: "Copy", tone: .butter, compact: true) {
                            UIPasteboard.general.string = key
                            coordinator.statusNotice = "Recovery key copied."
                        }
                    }
                    .padding(10)
                    .background(palette.trackBg.color, in: RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous))
                }
            }
        }
    }

    private func deviceIcon(for clientKind: String) -> String {
        switch clientKind.lowercased() {
        case "ios", "iphone": "iphone"
        case "ipad": "ipad"
        case "macos", "mac": "laptopcomputer"
        case "web": "globe"
        default: "desktopcomputer"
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
                                    QuackSectionEyebrow(title: "Calendars")
                                    Text("Synced locally to \(unit.friendlyName).")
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
                                        Text("Share with Linked Displays")
                                            .font(QuackFont.body())
                                        Text("Share birthdays with linked displays.")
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
    @State private var revealedKey: String?
    @State private var pullToken: String?
    @State private var exportDoc: QuackBackupDocument?
    @State private var showExporter = false
    @State private var showImporter = false
    @State private var isWorking = false
    @State private var localNotice: String?
    @State private var localError: String?

    @State private var policyWarning = false

    private func perform(_ action: @escaping @MainActor () async throws -> Void) {
        guard !isWorking else { return }
        isWorking = true
        localError = nil
        localNotice = nil
        Task { @MainActor in
            defer { isWorking = false }
            do { try await action() }
            catch { localError = error.localizedDescription }
        }
    }

    var body: some View {
        NavigationStack {
            ZStack {
                palette.screenBg.color.ignoresSafeArea()
                ScrollView {
                    VStack(alignment: .leading, spacing: 14) {
                        // Recovery Key & Automated Backup Token
                        QuackBentoCard(role: .panel) {
                            VStack(alignment: .leading, spacing: 10) {
                                QuackSectionEyebrow(title: "Recovery Key & Backup Token")
                                Text("Save your key now. It’s only shown once.")
                                    .font(QuackFont.caption())
                                    .foregroundStyle(palette.idleInk.color)

                                if let revealedKey {
                                    HStack {
                                        Text(revealedKey)
                                            .font(QuackFont.tabular(12, bold: true))
                                            .textSelection(.enabled)
                                        Spacer()
                                        QuackActionButton(title: "Copy", tone: .butter, compact: true) {
                                            UIPasteboard.general.string = revealedKey
                                            localNotice = "Recovery key copied."
                                        }
                                    }
                                    .padding(10)
                                    .background(palette.trackBg.color, in: RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous))
                                }

                                if let pullToken {
                                    HStack {
                                        Text(pullToken)
                                            .font(QuackFont.tabular(11, bold: true))
                                            .lineLimit(1)
                                            .truncationMode(.middle)
                                        Spacer()
                                        QuackActionButton(title: "Copy", tone: .sky, compact: true) {
                                            UIPasteboard.general.string = pullToken
                                            localNotice = "Pull token copied."
                                        }
                                    }
                                    .padding(10)
                                    .background(palette.trackBg.color, in: RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous))
                                }

                                HStack(spacing: 8) {
                                    QuackActionButton(title: "Reveal Key", systemImage: "key.fill", tone: .butter, fullWidth: true, compact: true, isDisabled: isWorking) {
                                        perform {
                                            let key = try await coordinator.revealRecoveryKey(unit: unit)
                                            revealedKey = key
                                            onKeyRotated(key)
                                        }
                                    }
                                    QuackActionButton(title: "Backup Token", systemImage: "arrow.triangle.2.circlepath", tone: .panel, fullWidth: true, compact: true, isDisabled: isWorking) {
                                        perform {
                                            pullToken = try await coordinator.generatePullToken(unit: unit)
                                        }
                                    }
                                }
                            }
                        }

                        // Download archive
                        QuackBentoCard(role: .panel) {
                            VStack(alignment: .leading, spacing: 10) {
                                QuackSectionEyebrow(title: "Save a Backup")
                                Text("You’ll need your recovery key to restore it.")
                                    .font(QuackFont.caption())
                                    .foregroundStyle(palette.idleInk.color)
                                QuackActionButton(
                                    title: "Download Backup",
                                    systemImage: "arrow.down.doc",
                                    tone: .butter,
                                    fullWidth: true,
                                    isLoading: isWorking
                                ) {
                                    perform {
                                        let data = try await coordinator.downloadLatestBackup(unit: unit)
                                        exportDoc = QuackBackupDocument(data: data)
                                        showExporter = true
                                    }
                                }
                            }
                        }

                        // Rotate recovery key
                        QuackBentoCard(role: .panel) {
                            VStack(alignment: .leading, spacing: 10) {
                                QuackSectionEyebrow(title: "Change Recovery Key")
                                SecureField("Current recovery key", text: $currentKey)
                                    .textInputAutocapitalization(.never)
                                    .autocorrectionDisabled()
                                    .padding(12)
                                    .background(palette.trackBg.color, in: RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous))
                                QuackActionButton(
                                    title: "Change Key",
                                    systemImage: "key.radiowaves.forward",
                                    tone: .sky,
                                    fullWidth: true,
                                    isDisabled: currentKey.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || isWorking
                                ) {
                                    perform {
                                        let key = try await coordinator.rotateRecoveryKey(unit: unit, currentRecoveryKey: currentKey)
                                        currentKey = ""
                                        revealedKey = key
                                        onKeyRotated(key)
                                        localNotice = "Save your new recovery key somewhere safe."
                                    }
                                }
                            }
                        }

                        // Restore archive
                        QuackBentoCard(role: .panel) {
                            VStack(alignment: .leading, spacing: 10) {
                                QuackSectionEyebrow(title: "Restore a Backup")
                                SecureField("Recovery key for backup file", text: $restoreKey)
                                    .textInputAutocapitalization(.never)
                                    .autocorrectionDisabled()
                                    .padding(12)
                                    .background(palette.trackBg.color, in: RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous))
                                QuackActionButton(
                                    title: "Choose Backup File",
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
            .safeAreaInset(edge: .top) {
                VStack(spacing: 6) {
                    if policyWarning {
                        Label("This backup may allow more YouTube channels. Review Kids Mode.", systemImage: "exclamationmark.triangle.fill")
                            .font(QuackFont.body())
                            .foregroundStyle(QuackTokens.Semantic.warn.color)
                    }
                    if let localNotice {
                        QuackInlineNotice(message: localNotice) { self.localNotice = nil }
                    }
                    if let localError {
                        QuackInlineNotice(message: localError, isError: true) { self.localError = nil }
                    }
                }
                .padding(.horizontal, 18)
                .background(palette.screenBg.color)
            }
            .interactiveDismissDisabled(isWorking)
            .navigationTitle("Backup & Recovery")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .confirmationAction) { Button("Done", action: onDismiss).disabled(isWorking) }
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
                    perform {
                        let response = try await coordinator.restoreBackup(
                            unit: unit, archiveData: archiveData, recoveryKey: restoreKey
                        )
                        restoreKey = ""
                        policyWarning = response.policyDowngradeWarning == true
                        let restart = response.summary?.restartRecommended == true ? " Restart the display to apply changes." : ""
                        localNotice = "Backup restored on \(unit.friendlyName).\(restart)"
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

struct AIKeyEntrySheet: View {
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
                            Text("Saved locally on this display. Never leaves your network.")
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

struct VoiceDeviceSignInSheet: View {
    @Environment(\.quackPalette) private var palette
    @Environment(\.openURL) private var openURL
    @Environment(\.scenePhase) private var scenePhase

    let challenge: VoiceDeviceCodeChallenge
    var unitName: String? = nil
    let statusText: String
    let onPoll: (Bool) async -> Void
    let onCheckNow: () async -> Void
    let onCancel: () -> Void

    @State private var copiedCode = false
    @State private var openedBrowser = false
    @State private var isCheckingNow = false

    private var validatedURL: URL? {
        try? OAuthValidator.validateVoiceDeviceVerificationURL(
            challenge.preferredVerificationURLString,
            kind: challenge.kind
        )
    }

    private var verificationHostDisplay: String {
        validatedURL?.host ?? challenge.kind.defaultVerificationURL
    }

    var body: some View {
        NavigationStack {
            ZStack {
                palette.screenBg.color.ignoresSafeArea()
                VStack(alignment: .leading, spacing: 16) {
                    QuackBentoCard(role: .panel) {
                        VStack(alignment: .leading, spacing: 12) {
                            HStack(spacing: 10) {
                                QuackBrandIcon(
                                    assetName: challenge.kind == .openaiCodex ? "brand-openai" : "brand-grok",
                                    size: 20,
                                    framed: true
                                )
                                VStack(alignment: .leading, spacing: 2) {
                                    Text(
                                        unitName.map { "\(challenge.kind.signInTitle) · \($0)" }
                                            ?? challenge.kind.signInTitle
                                    )
                                        .font(QuackFont.body())
                                    Text(verificationHostDisplay)
                                        .font(QuackFont.caption())
                                        .foregroundStyle(palette.idleInk.color)
                                }
                                Spacer()
                                if copiedCode {
                                    QuackStampBadge(text: "Copied", color: QuackTokens.Semantic.ok.color)
                                }
                            }

                            Button {
                                UIPasteboard.general.string = challenge.userCode
                                copiedCode = true
                            } label: {
                                VStack(spacing: 4) {
                                    Text(copiedCode ? "CODE COPIED" : "TAP TO COPY CODE")
                                        .font(QuackFont.eyebrow())
                                        .tracking(0.8)
                                        .foregroundStyle(copiedCode ? QuackTokens.Semantic.ok.color : palette.idleInk.color)
                                    Text(challenge.userCode)
                                        .font(QuackFont.tabular(30, bold: true))
                                        .tracking(3)
                                        .foregroundStyle(palette.inkWhite.color)
                                }
                                .frame(maxWidth: .infinity)
                                .padding(.vertical, 14)
                                .background(
                                    palette.trackBg.color,
                                    in: RoundedRectangle(cornerRadius: QuackTokens.Radii.track, style: .continuous)
                                )
                                .overlay(
                                    RoundedRectangle(cornerRadius: QuackTokens.Radii.track, style: .continuous)
                                        .strokeBorder(palette.ruleTop.color, lineWidth: 1)
                                )
                            }
                            .buttonStyle(.plain)
                            .accessibilityLabel("Sign-in code \(challenge.userCode). Tap to copy.")

                            Text("Paste this code at \(verificationHostDisplay) to sign in.")
                                .font(QuackFont.subheadline())
                                .foregroundStyle(palette.idleInk.color)
                                .fixedSize(horizontal: false, vertical: true)
                        }
                    }

                    if let url = validatedURL {
                        QuackActionButton(
                            title: openedBrowser ? "Reopen Sign-In Page" : "Copy Code & Open Sign-In",
                            systemImage: "safari",
                            tone: openedBrowser ? .panel : .butter,
                            fullWidth: true
                        ) {
                            UIPasteboard.general.string = challenge.userCode
                            copiedCode = true
                            openedBrowser = true
                            openURL(url)
                        }
                    }

                    if openedBrowser {
                        QuackActionButton(
                            title: "I Approved — Finish Sign-In",
                            systemImage: "checkmark.circle",
                            tone: .butter,
                            fullWidth: true,
                            isLoading: isCheckingNow
                        ) {
                            Task {
                                isCheckingNow = true
                                defer { isCheckingNow = false }
                                await onCheckNow()
                            }
                        }
                    } else {
                        QuackActionButton(
                            title: copiedCode ? "Code Copied" : "Copy Code Only",
                            systemImage: copiedCode ? "checkmark" : "doc.on.doc",
                            tone: .panel,
                            fullWidth: true
                        ) {
                            UIPasteboard.general.string = challenge.userCode
                            copiedCode = true
                        }
                    }

                    HStack(spacing: 10) {
                        ProgressView()
                            .controlSize(.small)
                        Text(statusText)
                            .font(QuackFont.caption())
                            .foregroundStyle(palette.idleInk.color)
                    }
                    .padding(.horizontal, 4)

                    Spacer()
                }
                .padding(18)
            }
            .navigationTitle(challenge.kind.signInTitle)
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel", action: onCancel)
                }
            }
        }
        .task(id: "\(challenge.id)-\(scenePhase == .active ? "fg" : "bg")") {
            // Pause polling while backgrounded in Safari so iOS never freezes an in-flight
            // socket into NSURLErrorTimedOut; poll immediately on foreground return.
            guard scenePhase == .active else { return }
            await onPoll(openedBrowser)
        }
        .presentationDetents([.medium, .large])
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
                                        QuackStampBadge(text: "Nearby", color: QuackTokens.Semantic.ok.color)
                                    }
                                    ForEach(coordinator.haDiscovery.servers) { server in
                                        let isSelected = hassURL.trimmingCharacters(in: .whitespacesAndNewlines)
                                            .caseInsensitiveCompare(server.url) == .orderedSame
                                        Button {
                                            hassURL = server.url
                                        } label: {
                                            HStack(spacing: 10) {
                                                if isSelected {
                                                    Image(systemName: "checkmark.square.fill")
                                                        .foregroundStyle(QuackTokens.Semantic.ok.color)
                                                } else {
                                                    QuackBrandIcon(assetName: "brand-home-assistant", size: 18)
                                                }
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
                                Text("Sign in with Safari to connect your home.")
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
                Text("Linked displays lose smart home controls when they sync.")
            }
        }
        .presentationDetents([.large])
        .presentationCornerRadius(QuackTokens.Radii.screen)
    }
}

// MARK: - Monthly AI Credit Cap Sheet (Owner Only)

private struct ApiUsageBudgetSheet: View {
    @Environment(\.quackPalette) private var palette

    let unitName: String
    let usage: ApiUsageSnapshot
    let onSave: (Double?, Int) async -> Bool
    let failureDetail: () -> String?
    let onDismiss: () -> Void

    @State private var budgetText: String
    @State private var resetDay: Int
    @State private var isSaving = false
    @State private var validationError: String?
    @State private var saveError: String?

    private let quickPresets: [Double] = [5, 10, 25, 50]

    init(
        unitName: String,
        usage: ApiUsageSnapshot,
        onSave: @escaping (Double?, Int) async -> Bool,
        failureDetail: @escaping () -> String? = { nil },
        onDismiss: @escaping () -> Void
    ) {
        self.unitName = unitName
        self.usage = usage
        self.onSave = onSave
        self.failureDetail = failureDetail
        self.onDismiss = onDismiss
        if let cap = usage.monthlyBudgetUsd, cap > 0 {
            let formatted = abs(cap - cap.rounded()) < 0.005
                ? String(format: "%.0f", cap.rounded())
                : String(format: "%.2f", cap)
            _budgetText = State(initialValue: formatted)
        } else {
            _budgetText = State(initialValue: "10")
        }
        _resetDay = State(initialValue: max(1, min(28, usage.budgetResetDay)))
    }

    private var parsedBudget: Double? {
        ApiUsageSnapshot.parseMonthlyBudgetInput(budgetText)
    }

    var body: some View {
        NavigationStack {
            ZStack {
                palette.screenBg.color.ignoresSafeArea()
                ScrollView {
                    VStack(alignment: .leading, spacing: 14) {
                        QuackBentoCard(role: .panel) {
                            VStack(alignment: .leading, spacing: 12) {
                                HStack {
                                    QuackSectionEyebrow(title: "Monthly Credit Cap (USD)")
                                    Spacer()
                                    QuackStampBadge(text: "Estimated")
                                }

                                Text("Track monthly spending on \(unitName).")
                                    .font(QuackFont.caption())
                                    .foregroundStyle(palette.idleInk.color)

                                HStack(spacing: 6) {
                                    ForEach(quickPresets, id: \.self) { amount in
                                        let isPicked = parsedBudget.map { abs($0 - amount) < 0.01 } ?? false
                                        let keyShape = RoundedRectangle(cornerRadius: QuackTokens.Radii.key, style: .continuous)
                                        Button {
                                            budgetText = String(format: "%.0f", amount)
                                            validationError = nil
                                            saveError = nil
                                        } label: {
                                            Text(ApiUsageSnapshot.formatCompactCap(amount))
                                                .font(QuackFont.tabular(14, bold: true))
                                                .foregroundStyle(isPicked ? palette.butterInk.color : palette.inkWhite.color)
                                                .frame(maxWidth: .infinity)
                                                .frame(minHeight: 40)
                                                .background(
                                                    isPicked ? palette.butter.color : palette.trackBg.color,
                                                    in: keyShape
                                                )
                                                .overlay(
                                                    keyShape.strokeBorder(
                                                        isPicked ? .clear : palette.trackBorder.color,
                                                        lineWidth: 1
                                                    )
                                                )
                                        }
                                        .buttonStyle(.plain)
                                    }
                                }

                                HStack(spacing: 8) {
                                    Text("$")
                                        .font(QuackFont.tabular(18, bold: true))
                                        .foregroundStyle(palette.idleInk.color)
                                    TextField("10.00", text: $budgetText)
                                        .keyboardType(.decimalPad)
                                        .font(QuackFont.tabular(17, bold: true))
                                        .onChange(of: budgetText) { _, _ in
                                            validationError = nil
                                            saveError = nil
                                        }
                                }
                                .padding(12)
                                .background(
                                    palette.trackBg.color,
                                    in: RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous)
                                )
                                .overlay(
                                    RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous)
                                        .strokeBorder(palette.trackBorder.color, lineWidth: 1)
                                )

                                if let validationError {
                                    Text(validationError)
                                        .font(QuackFont.caption())
                                        .foregroundStyle(QuackTokens.Semantic.danger.color)
                                }

                                Divider().overlay(palette.ruleTop.color)

                                Stepper(value: $resetDay, in: 1...28) {
                                    VStack(alignment: .leading, spacing: 2) {
                                        Text("Cycle resets on day \(resetDay)")
                                            .font(QuackFont.body())
                                        Text("Window: \(usage.billingCycleStart) → \(usage.billingCycleEnd)")
                                            .font(QuackFont.caption())
                                            .foregroundStyle(palette.idleInk.color)
                                    }
                                }
                                .tint(palette.butter.color)
                                .onChange(of: resetDay) { _, _ in
                                    saveError = nil
                                }
                            }
                        }

                        if !usage.models.isEmpty {
                            QuackBentoCard(role: .panelAlt) {
                                VStack(alignment: .leading, spacing: 10) {
                                    HStack {
                                        QuackSectionEyebrow(title: "This Month by Model")
                                        Spacer()
                                        Text(ApiUsageSnapshot.formatUSD(usage.monthCostUsd))
                                            .font(QuackFont.tabular(13, bold: true))
                                            .foregroundStyle(palette.sky.color)
                                    }

                                    ForEach(Array(usage.models.enumerated()), id: \.element.id) { idx, item in
                                        if idx > 0 { Divider().overlay(palette.ruleTop.color) }
                                        HStack(spacing: 10) {
                                            VStack(alignment: .leading, spacing: 2) {
                                                Text(item.model)
                                                    .font(QuackFont.tabular(13, bold: true))
                                                    .lineLimit(1)
                                                let tokenTotal = item.inputTokens &+ item.outputTokens
                                                let counts = item.imageGenerations > 0
                                                    ? "\(item.imageGenerations) image\(item.imageGenerations == 1 ? "" : "s") · \(ApiUsageSnapshot.formatCompactTokens(tokenTotal)) tok"
                                                    : "\(item.turns) turn\(item.turns == 1 ? "" : "s") · \(ApiUsageSnapshot.formatCompactTokens(tokenTotal)) tok"
                                                Text("\(item.provider.capitalized) · \(counts)")
                                                    .font(QuackFont.caption())
                                                    .foregroundStyle(palette.idleInk.color)
                                            }
                                            Spacer()
                                            Text("~\(ApiUsageSnapshot.formatUSD(item.estimatedCostUsd))")
                                                .font(QuackFont.tabular(13, bold: true))
                                                .foregroundStyle(palette.inkWhite.color)
                                        }
                                    }
                                }
                            }
                        }

                        Text("Estimates may differ from your bill.")
                            .font(QuackFont.caption())
                            .foregroundStyle(palette.idleInk.color)

                        if let saveError {
                            HStack(alignment: .top, spacing: 8) {
                                Image(systemName: "exclamationmark.triangle.fill")
                                    .font(.system(size: 13, weight: .semibold))
                                    .foregroundStyle(QuackTokens.Semantic.danger.color)
                                Text(saveError)
                                    .font(QuackFont.caption())
                                    .foregroundStyle(QuackTokens.Semantic.danger.color)
                                    .fixedSize(horizontal: false, vertical: true)
                            }
                            .padding(10)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .background(
                                QuackTokens.Semantic.danger.color.opacity(0.12),
                                in: RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous)
                            )
                        }

                        QuackActionButton(
                            title: isSaving ? "Saving…" : "Save Credit Cap",
                            systemImage: "checkmark",
                            tone: .butter,
                            fullWidth: true,
                            isLoading: isSaving,
                            isDisabled: isSaving
                        ) {
                            guard let valid = parsedBudget else {
                                validationError = "Enter a valid USD amount ($0.01–$100,000)."
                                saveError = nil
                                return
                            }
                            validationError = nil
                            saveError = nil
                            isSaving = true
                            Task {
                                let ok = await onSave(valid, resetDay)
                                isSaving = false
                                if !ok {
                                    let detail = failureDetail()?.trimmingCharacters(in: .whitespacesAndNewlines)
                                    saveError = (detail?.isEmpty == false)
                                        ? detail
                                        : "Couldn't save credit cap to \(unitName). Check your connection and try again."
                                }
                            }
                        }

                        if usage.monthlyBudgetUsd != nil {
                            QuackActionButton(
                                title: "Clear Monthly Cap",
                                tone: .panel,
                                fullWidth: true,
                                isDisabled: isSaving
                            ) {
                                validationError = nil
                                saveError = nil
                                isSaving = true
                                Task {
                                    let ok = await onSave(nil, resetDay)
                                    isSaving = false
                                    if !ok {
                                        let detail = failureDetail()?.trimmingCharacters(in: .whitespacesAndNewlines)
                                        saveError = (detail?.isEmpty == false)
                                            ? detail
                                            : "Couldn't clear credit cap on \(unitName). Check your connection and try again."
                                    }
                                }
                            }
                        }
                    }
                    .padding(18)
                }
            }
            .navigationTitle("API Credit Cap")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel", action: onDismiss)
                }
            }
        }
        .presentationDetents([.large])
        .presentationCornerRadius(QuackTokens.Radii.screen)
    }
}

private struct LocalAIServerSheet: View {
    @Environment(\.quackPalette) private var palette
    @Bindable var coordinator: FlockCoordinator
    let unit: SavedUnit
    let current: LocalServerSnapshot
    let probe: AiServerProbeResultSnapshot?
    let onDismiss: () -> Void

    @State private var baseUrl: String
    @State private var apiKey: String = ""
    @State private var allowLanHttp: Bool
    @State private var allowTailscale: Bool
    @State private var allowLoopback: Bool
    @State private var isSaving = false

    init(
        coordinator: FlockCoordinator,
        unit: SavedUnit,
        current: LocalServerSnapshot,
        probe: AiServerProbeResultSnapshot?,
        onDismiss: @escaping () -> Void
    ) {
        self.coordinator = coordinator
        self.unit = unit
        self.current = current
        self.probe = probe
        self.onDismiss = onDismiss
        _baseUrl = State(initialValue: current.baseUrl)
        _allowLanHttp = State(initialValue: current.allowLanHttp)
        _allowTailscale = State(initialValue: current.allowTailscale)
        _allowLoopback = State(initialValue: current.allowLoopback)
    }

    var body: some View {
        let liveProbe = coordinator.aiProbeResultsByUnitId[unit.id] ?? probe
        NavigationStack {
            ZStack {
                palette.screenBg.color.ignoresSafeArea()
                ScrollView {
                    VStack(alignment: .leading, spacing: 14) {
                        QuackBentoCard(role: .panel) {
                            VStack(alignment: .leading, spacing: 10) {
                                QuackSectionEyebrow(title: "Server Endpoint")
                                TextField("http://192.0.2.50:8080", text: $baseUrl)
                                    .textInputAutocapitalization(.never)
                                    .autocorrectionDisabled()
                                    .keyboardType(.URL)
                                    .padding(12)
                                    .background(palette.trackBg.color, in: RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous))
                                SecureField(current.hasApiKey ? "Replace server key (\(current.apiKeyHint ?? "saved"))" : "Server key (optional)", text: $apiKey)
                                    .textInputAutocapitalization(.never)
                                    .autocorrectionDisabled()
                                    .padding(12)
                                    .background(palette.trackBg.color, in: RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous))
                                Toggle("Allow unencrypted home connections", isOn: $allowLanHttp).font(QuackFont.caption())
                                Toggle("Allow Tailscale (100.64/10)", isOn: $allowTailscale).font(QuackFont.caption())
                                Toggle("Allow connections on this display", isOn: $allowLoopback).font(QuackFont.caption())
                            }
                        }

                        if let liveProbe {
                            QuackBentoCard(role: .panel) {
                                VStack(alignment: .leading, spacing: 6) {
                                    HStack {
                                        QuackSectionEyebrow(title: "Discovery Result")
                                        Spacer()
                                        QuackStampBadge(
                                            text: liveProbe.ok ? "OK · \(liveProbe.latencyMs)ms" : "Failed",
                                            color: liveProbe.ok ? QuackTokens.Semantic.ok.color : QuackTokens.Semantic.danger.color
                                        )
                                    }
                                    if liveProbe.ok {
                                        ForEach(liveProbe.models) { model in
                                            HStack {
                                                Text(model.id).font(QuackFont.tabular(11.5, bold: true))
                                                Spacer()
                                                if let role = model.role {
                                                    QuackStampBadge(text: role.uppercased(), color: QuackTokens.Semantic.ok.color)
                                                }
                                            }
                                        }
                                    } else if let err = liveProbe.error {
                                        Text(err).font(QuackFont.caption()).foregroundStyle(QuackTokens.Semantic.danger.color)
                                    }
                                }
                            }
                        }

                        QuackActionButton(
                            title: coordinator.isProbingAIServer ? "Testing…" : "Test & Discover Models",
                            tone: .panel,
                            fullWidth: true,
                            isDisabled: baseUrl.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || coordinator.isProbingAIServer
                        ) {
                            Task {
                                _ = await coordinator.probeAIServer(
                                    unit: unit,
                                    serverURL: baseUrl.trimmingCharacters(in: .whitespacesAndNewlines),
                                    apiKey: apiKey.isEmpty ? nil : apiKey,
                                    allowLanHttp: allowLanHttp,
                                    allowLoopback: allowLoopback,
                                    allowTailscale: allowTailscale
                                )
                            }
                        }

                        QuackActionButton(
                            title: "Use for Voice and Chat",
                            tone: .butter,
                            fullWidth: true,
                            isDisabled: baseUrl.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || isSaving
                        ) {
                            isSaving = true
                            Task {
                                let preset = (liveProbe?.capabilities.realtime == false && liveProbe?.capabilities.asr == true)
                                    ? "voice_modular_and_brain"
                                    : "voice_and_brain"
                                let ok = await coordinator.saveLocalAIServer(
                                    unit: unit,
                                    serverURL: baseUrl.trimmingCharacters(in: .whitespacesAndNewlines),
                                    apiKey: apiKey.isEmpty ? nil : apiKey,
                                    allowLanHttp: allowLanHttp,
                                    allowLoopback: allowLoopback,
                                    allowTailscale: allowTailscale,
                                    applyPreset: preset
                                )
                                isSaving = false
                                if ok { onDismiss() }
                            }
                        }

                        QuackActionButton(
                            title: "Save Server Only",
                            tone: .panel,
                            fullWidth: true,
                            isDisabled: isSaving
                        ) {
                            isSaving = true
                            Task {
                                let ok = await coordinator.saveLocalAIServer(
                                    unit: unit,
                                    serverURL: baseUrl.trimmingCharacters(in: .whitespacesAndNewlines),
                                    apiKey: apiKey.isEmpty ? nil : apiKey,
                                    allowLanHttp: allowLanHttp,
                                    allowLoopback: allowLoopback,
                                    allowTailscale: allowTailscale
                                )
                                isSaving = false
                                if ok { onDismiss() }
                            }
                        }

                        if current.hasApiKey {
                            QuackActionButton(title: "Clear Saved Key", tone: .danger, fullWidth: true, isDisabled: isSaving) {
                                isSaving = true
                                Task {
                                    let ok = await coordinator.saveLocalAIServer(
                                        unit: unit,
                                        serverURL: baseUrl.trimmingCharacters(in: .whitespacesAndNewlines),
                                        clearApiKey: true,
                                        allowLanHttp: allowLanHttp,
                                        allowLoopback: allowLoopback,
                                        allowTailscale: allowTailscale
                                    )
                                    isSaving = false
                                    if ok { onDismiss() }
                                }
                            }
                        }
                    }
                    .padding(18)
                }
            }
            .navigationTitle("Local AI Server")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) { Button("Close", action: onDismiss) }
            }
        }
        .presentationDetents([.large])
        .presentationCornerRadius(QuackTokens.Radii.screen)
    }
}

private struct LocalVoiceConfigSheet: View {
    @Environment(\.quackPalette) private var palette
    @Bindable var coordinator: FlockCoordinator
    let unit: SavedUnit
    let routing: VoiceRoutingOption
    let aiConfig: RuntimeAiConfigSnapshot
    let probe: AiServerProbeResultSnapshot?
    let onDismiss: () -> Void

    @State private var rt: LocalRealtimeVoiceConfigSnapshot
    @State private var md: LocalModularVoiceConfigSnapshot
    @State private var isSaving = false

    init(
        coordinator: FlockCoordinator,
        unit: SavedUnit,
        routing: VoiceRoutingOption,
        aiConfig: RuntimeAiConfigSnapshot,
        probe: AiServerProbeResultSnapshot?,
        onDismiss: @escaping () -> Void
    ) {
        self.coordinator = coordinator
        self.unit = unit
        self.routing = routing
        self.aiConfig = aiConfig
        self.probe = probe
        self.onDismiss = onDismiss
        _rt = State(initialValue: aiConfig.localRealtime)
        _md = State(initialValue: aiConfig.localModular)
    }

    var body: some View {
        NavigationStack {
            ZStack {
                palette.screenBg.color.ignoresSafeArea()
                ScrollView {
                    VStack(alignment: .leading, spacing: 14) {
                        QuackBentoCard(role: .panel) {
                            VStack(alignment: .leading, spacing: 10) {
                                QuackSectionEyebrow(title: "Live Voice")
                                Toggle("Use live voice", isOn: $rt.enabled).font(QuackFont.caption())
                                Toggle("Use shared Local AI Server", isOn: $rt.useSharedServer).font(QuackFont.caption())
                                if !rt.useSharedServer {
                                    TextField("ws://192.0.2.50:8080/v1/realtime", text: $rt.baseUrl)
                                        .textInputAutocapitalization(.never)
                                        .autocorrectionDisabled()
                                        .padding(10)
                                        .background(palette.trackBg.color, in: RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous))
                                }
                                TextField("Live voice model", text: $rt.model)
                                    .textInputAutocapitalization(.never)
                                    .autocorrectionDisabled()
                                    .padding(10)
                                    .background(palette.trackBg.color, in: RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous))
                                Stepper("VAD Silence: \(rt.silenceDurationMs) ms", value: $rt.silenceDurationMs, in: 250...1200, step: 50)
                                    .font(QuackFont.caption())
                            }
                        }

                        QuackBentoCard(role: .panel) {
                            VStack(alignment: .leading, spacing: 10) {
                                QuackSectionEyebrow(title: "Custom Voice")
                                Toggle("Use custom voice", isOn: $md.enabled).font(QuackFont.caption())
                                Toggle("Use same local server for all 3 stages", isOn: $md.useSharedServer).font(QuackFont.caption())
                                TextField("Listening model", text: $md.asrModel)
                                    .textInputAutocapitalization(.never)
                                    .autocorrectionDisabled()
                                    .padding(10)
                                    .background(palette.trackBg.color, in: RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous))
                                if !md.useSharedServer {
                                    TextField("Listening server address", text: $md.asrBaseUrl)
                                        .textInputAutocapitalization(.never).autocorrectionDisabled()
                                        .padding(10)
                                        .background(palette.trackBg.color, in: RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous))
                                }
                                TextField("Chat model", text: $md.llmModel)
                                    .textInputAutocapitalization(.never)
                                    .autocorrectionDisabled()
                                    .padding(10)
                                    .background(palette.trackBg.color, in: RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous))
                                if !md.useSharedServer {
                                    TextField("Chat server address", text: $md.llmBaseUrl)
                                        .textInputAutocapitalization(.never).autocorrectionDisabled()
                                        .padding(10)
                                        .background(palette.trackBg.color, in: RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous))
                                }
                                TextField("Speech model", text: $md.ttsModel)
                                    .textInputAutocapitalization(.never)
                                    .autocorrectionDisabled()
                                    .padding(10)
                                    .background(palette.trackBg.color, in: RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous))
                                if !md.useSharedServer {
                                    TextField("Speech server address", text: $md.ttsBaseUrl)
                                        .textInputAutocapitalization(.never).autocorrectionDisabled()
                                        .padding(10)
                                        .background(palette.trackBg.color, in: RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous))
                                }
                                Picker("Tone Control", selection: $md.ttsStyleMode) {
                                    Text("Auto").tag("auto")
                                    Text("Instructions").tag("instructions")
                                    Text("Off").tag("off")
                                }
                                .pickerStyle(.segmented)
                            }
                        }

                        QuackActionButton(title: "Save Voice Settings", tone: .butter, fullWidth: true, isDisabled: isSaving) {
                            isSaving = true
                            Task {
                                let ok = await coordinator.updateAIVoiceConfig(
                                    unit: unit,
                                    localRealtime: rt,
                                    localModular: md
                                )
                                isSaving = false
                                if ok { onDismiss() }
                            }
                        }
                    }
                    .padding(18)
                }
            }
            .navigationTitle("Home Voice Settings")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) { Button("Close", action: onDismiss) }
            }
        }
        .presentationDetents([.large])
        .presentationCornerRadius(QuackTokens.Radii.screen)
    }
}

private struct BrainSystem2Sheet: View {
    @Environment(\.quackPalette) private var palette
    @Bindable var coordinator: FlockCoordinator
    let unit: SavedUnit
    let current: RuntimeSystem2ConfigSnapshot
    let probe: AiServerProbeResultSnapshot?
    let onDismiss: () -> Void

    @State private var draft: RuntimeSystem2ConfigSnapshot
    @State private var isSaving = false

    init(
        coordinator: FlockCoordinator,
        unit: SavedUnit,
        current: RuntimeSystem2ConfigSnapshot,
        probe: AiServerProbeResultSnapshot?,
        onDismiss: @escaping () -> Void
    ) {
        self.coordinator = coordinator
        self.unit = unit
        self.current = current
        self.probe = probe
        self.onDismiss = onDismiss
        _draft = State(initialValue: current)
    }

    var body: some View {
        NavigationStack {
            ZStack {
                palette.screenBg.color.ignoresSafeArea()
                ScrollView {
                    VStack(alignment: .leading, spacing: 14) {
                        QuackBentoCard(role: .panel) {
                            VStack(alignment: .leading, spacing: 10) {
                                QuackSectionEyebrow(title: "Default Model & Endpoint")
                                TextField("Default model (blank = auto)", text: $draft.model)
                                    .textInputAutocapitalization(.never)
                                    .autocorrectionDisabled()
                                    .padding(10)
                                    .background(palette.trackBg.color, in: RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous))
                                if draft.preset == "custom_openai" {
                                    TextField("http://192.0.2.50:8080/v1", text: $draft.customBaseUrl)
                                        .textInputAutocapitalization(.never)
                                        .autocorrectionDisabled()
                                        .padding(10)
                                        .background(palette.trackBg.color, in: RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous))
                                }
                            }
                        }

                        roleOverrideCard(title: "Boards & History Cleanup", override: $draft.boardsOverride)
                        roleOverrideCard(title: "Creative Canvas & Repair", override: $draft.canvasOverride)
                        roleOverrideCard(title: "Sound Packs & Reasoning", override: $draft.reasoningOverride)

                        QuackActionButton(title: "Save AI Settings", tone: .butter, fullWidth: true, isDisabled: isSaving) {
                            isSaving = true
                            Task {
                                let ok = await coordinator.updateAISystem2Config(unit: unit, config: draft)
                                isSaving = false
                                if ok { onDismiss() }
                            }
                        }
                    }
                    .padding(18)
                }
            }
            .navigationTitle("AI for Creative Tasks")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) { Button("Close", action: onDismiss) }
            }
        }
        .presentationDetents([.large])
        .presentationCornerRadius(QuackTokens.Radii.screen)
    }

    private func roleOverrideCard(title: String, override: Binding<System2RoleOverrideSnapshot>) -> some View {
        QuackBentoCard(role: .panel) {
            VStack(alignment: .leading, spacing: 8) {
                Toggle(title, isOn: override.enabled).font(QuackFont.body())
                if override.wrappedValue.enabled {
                    Picker("Provider", selection: override.provider) {
                        Text("Inherit Default").tag("")
                        Text("Local Server").tag("local_server")
                        Text("Google Gemini").tag("gemini")
                        Text("OpenAI").tag("openai")
                        Text("Anthropic").tag("anthropic")
                        Text("OpenRouter").tag("openrouter")
                    }
                    TextField("Model override", text: override.model)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                        .padding(10)
                        .background(palette.trackBg.color, in: RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous))
                }
            }
        }
    }
}
