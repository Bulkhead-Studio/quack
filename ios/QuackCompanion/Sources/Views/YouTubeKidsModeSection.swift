// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import QuackKit
import SwiftUI
import UIKit

struct YouTubeKidsModeSection: View {
    @Environment(\.quackPalette) private var palette
    @Environment(\.quackStill) private var isStill

    @Bindable var coordinator: FlockCoordinator
    let unit: SavedUnit

    @State private var showAddChannelSheet = false
    @State private var isLoadingInitial = false
    @State private var isLoadingLounge = false
    @State private var isUpdatingPolicy = false
    @State private var unpinningItemId: String?
    @State private var copiedTVCode = false
    @State private var copyFeedbackTrigger = false
    @State private var copyResetTask: Task<Void, Never>?

    private var state: CompanionStateResponse? {
        coordinator.state(for: unit.id)
    }

    private var isOwner: Bool {
        state?.isOwner ?? false
    }

    private var policy: YouTubePolicySnapshot? {
        coordinator.youtubePolicy(for: unit.id)
    }

    private var homeName: String { coordinator.unitStore.home(for: unit).name }

    private var receivingDisplays: String {
        let peers = state?.family.peers.filter { $0.scope == "same_home" }.map(\.name) ?? []
        return ([unit.friendlyName] + peers).formatted(.list(type: .and))
    }

    private var lounge: YouTubeLoungeStatus? {
        coordinator.youtubeLounge(for: unit.id)
    }

    private var pinnedMusic: PinnedMusicList {
        coordinator.pinnedMusic(for: unit.id) ?? PinnedMusicList()
    }

    var body: some View {
        QuackRoomPage(coordinator: coordinator, showsPrimary: isOwner) {
            roomControlsCard
        } secondary: {
            if isOwner {
                QuackSectionEyebrow(title: "Across \(homeName)")
                householdAllowlistCard
                QuackSectionEyebrow(title: "On \(unit.friendlyName)")
                pinnedFavoritesCard
            } else if state != nil {
                memberNoticeCard
            }
            youtubeTVLinkCard
        }
        .refreshable {
            await coordinator.refreshYouTubeLounge(unit: unit)
            if isOwner {
                await coordinator.refreshYouTubeAndPinnedMusic(unit: unit)
            }
        }
        .navigationTitle(isOwner ? "YouTube & Kids Mode" : "YouTube")
        .navigationBarTitleDisplayMode(.inline)
        .sensoryFeedback(.success, trigger: copyFeedbackTrigger)
        .task(id: unit.id) {
            if coordinator.youtubeLounge(for: unit.id) == nil {
                isLoadingLounge = true
                await coordinator.refreshYouTubeLounge(unit: unit)
                isLoadingLounge = false
            }
        }
        .task(id: "\(unit.id)-\(isOwner)") {
            guard isOwner else { return }
            if coordinator.youtubePolicy(for: unit.id) == nil || coordinator.pinnedMusic(for: unit.id) == nil {
                isLoadingInitial = true
                await coordinator.refreshYouTubeAndPinnedMusic(unit: unit)
                isLoadingInitial = false
            }
        }
        .onDisappear {
            copyResetTask?.cancel()
        }
        .sheet(isPresented: $showAddChannelSheet) {
            AddAllowedChannelSheet(
                homeName: homeName, receivingDisplays: receivingDisplays,
                onAdd: { channelId, name in
                    showAddChannelSheet = false
                    Task { await addAllowedChannel(channelId: channelId, name: name) }
                },
                onCancel: { showAddChannelSheet = false }
            )
            .environment(\.quackPalette, palette)
            .environment(\.quackStill, isStill)
        }
    }

    // MARK: - YouTube TV Link ("Link with TV code")

    private var youtubeTVLinkCard: some View {
        let plateShape = RoundedRectangle(cornerRadius: QuackTokens.Radii.track, style: .continuous)
        return QuackBentoCard(role: .panel, padding: 16) {
            VStack(alignment: .leading, spacing: 12) {
                HStack(spacing: 8) {
                    QuackSectionEyebrow(title: "Link with TV Code")
                    Spacer()
                    if let lounge {
                        QuackStampBadge(
                            text: lounge.connected ? "Connected" : "Ready",
                            color: lounge.connected ? QuackTokens.Semantic.ok.color : nil
                        )
                    } else if isLoadingLounge {
                        QuackStampBadge(text: "Loading")
                    } else {
                        QuackStampBadge(text: "YouTube")
                    }
                }

                if let lounge, let formattedCode = lounge.formattedPairingCode {
                    HStack(spacing: 12) {
                        QuackBrandIcon(assetName: "brand-youtube", size: 20, framed: true)
                        VStack(alignment: .leading, spacing: 2) {
                            Text(lounge.dialName)
                                .font(QuackFont.body())
                                .lineLimit(1)
                            Text("YouTube app → Watch on TV → Link with TV code")
                                .font(QuackFont.caption())
                                .foregroundStyle(palette.idleInk.color)
                                .lineLimit(2)
                        }
                        Spacer(minLength: 0)
                    }

                    VStack(alignment: .leading, spacing: 10) {
                        Text(formattedCode)
                            .font(QuackFont.tabular(22, bold: true))
                            .tracking(1.6)
                            .foregroundStyle(palette.inkWhite.color)
                            .textSelection(.enabled)
                            .frame(maxWidth: .infinity, alignment: .center)
                            .padding(.vertical, 6)

                        HStack(spacing: 8) {
                            QuackActionButton(
                                title: copiedTVCode ? "Copied" : "Copy TV Code",
                                systemImage: copiedTVCode ? "checkmark" : "doc.on.doc",
                                tone: .butter,
                                fullWidth: true,
                                compact: true
                            ) {
                                copyTVCode(formattedCode, dialName: lounge.dialName)
                            }

                            QuackActionButton(
                                title: "",
                                systemImage: "arrow.clockwise",
                                tone: .panel,
                                compact: true,
                                isLoading: isLoadingLounge
                            ) {
                                Task {
                                    isLoadingLounge = true
                                    await coordinator.refreshYouTubeLounge(unit: unit, surfaceError: true)
                                    isLoadingLounge = false
                                }
                            }
                            .accessibilityLabel("Refresh TV code")
                        }
                    }
                    .padding(12)
                    .background(palette.trackBg.color, in: plateShape)
                    .overlay(plateShape.strokeBorder(palette.trackBorder.color, lineWidth: 1))
                } else if isLoadingLounge {
                    HStack(spacing: 10) {
                        ProgressView()
                            .controlSize(.small)
                            .tint(palette.warmAccent.color)
                        Text("Fetching YouTube TV code…")
                            .font(QuackFont.caption())
                            .foregroundStyle(palette.idleInk.color)
                    }
                    .padding(.vertical, 4)
                } else {
                    HStack(spacing: 10) {
                        Text("TV link code isn’t active yet on \(unit.friendlyName).")
                            .font(QuackFont.caption())
                            .foregroundStyle(palette.idleInk.color)
                        Spacer()
                        QuackActionButton(
                            title: "Refresh",
                            systemImage: "arrow.clockwise",
                            tone: .panel,
                            compact: true,
                            isLoading: isLoadingLounge
                        ) {
                            Task {
                                isLoadingLounge = true
                                await coordinator.refreshYouTubeLounge(unit: unit, surfaceError: true)
                                isLoadingLounge = false
                            }
                        }
                    }
                }
            }
        }
    }

    private func copyTVCode(_ code: String, dialName: String) {
        UIPasteboard.general.string = code
        copiedTVCode = true
        copyFeedbackTrigger.toggle()
        coordinator.statusNotice = "Copied YouTube TV code for \(dialName)."
        copyResetTask?.cancel()
        copyResetTask = Task {
            try? await Task.sleep(for: .seconds(2))
            guard !Task.isCancelled else { return }
            copiedTVCode = false
        }
    }

    // MARK: - Member Read-Only Notice

    private var memberNoticeCard: some View {
        QuackBentoCard(role: .panelAlt, padding: 16) {
            VStack(alignment: .leading, spacing: 8) {
                HStack {
                    QuackSectionEyebrow(title: "YouTube & Kids Mode")
                    Spacer()
                    QuackStampBadge(text: "Owner only")
                }
                Text("Only an Owner device can manage Kids Mode limits, bedtime hours, the household channel allowlist, or pinned audio.")
                    .font(QuackFont.caption())
                    .foregroundStyle(palette.idleInk.color)
            }
        }
    }

    // MARK: - Room Controls Card

    private var roomControlsCard: some View {
        QuackBentoCard(role: .panel, padding: 16) {
            VStack(alignment: .leading, spacing: 14) {
                HStack {
                    QuackSectionEyebrow(title: unit.friendlyName)
                    Spacer()
                    statusBadge
                }

                if let policy {
                    liveTimeBanner(policy: policy)

                    Divider().overlay(palette.ruleTop.color)

                    VStack(alignment: .leading, spacing: 12) {
                        Toggle(isOn: roomBoolBinding(\.calmBrowse, in: policy)) {
                            VStack(alignment: .leading, spacing: 2) {
                                Text("Calm Browse")
                                    .font(QuackFont.body())
                                Text("Reduce distracting feeds and autoplay recommendations")
                                    .font(QuackFont.caption())
                                    .foregroundStyle(palette.idleInk.color)
                            }
                        }

                        Toggle(isOn: roomBoolBinding(\.kidsModeEnabled, in: policy)) {
                            VStack(alignment: .leading, spacing: 2) {
                                Text("Kids Mode")
                                    .font(QuackFont.body())
                                Text("Enforce allowlist-only channels, screen-time limit, and bedtime")
                                    .font(QuackFont.caption())
                                    .foregroundStyle(palette.idleInk.color)
                            }
                        }

                        Divider().overlay(palette.ruleTop.color)

                        dailyLimitRow(policy: policy)
                        bedtimeHoursRow(policy: policy)

                        Divider().overlay(palette.ruleTop.color)

                        Toggle("Block External Casting in Kids Mode", isOn: roomBoolBinding(\.blockExternalReceiversInKidsMode, in: policy))
                            .font(QuackFont.body())
                            .frame(minHeight: 44)

                        Toggle("Count Audio-Only Toward Limit", isOn: roomBoolBinding(\.countAudioOnlyTowardsLimit, in: policy))
                            .font(QuackFont.body())
                            .frame(minHeight: 44)

                        Toggle("Allow Music During Bedtime", isOn: roomBoolBinding(\.allowMusicDuringBedtime, in: policy))
                            .font(QuackFont.body())
                            .frame(minHeight: 44)
                    }
                    .tint(palette.warmAccent.color)
                } else if isLoadingInitial {
                    HStack(spacing: 10) {
                        ProgressView()
                            .controlSize(.small)
                            .tint(palette.warmAccent.color)
                        Text("Loading YouTube & Kids Mode policy…")
                            .font(QuackFont.caption())
                            .foregroundStyle(palette.idleInk.color)
                    }
                    .padding(.vertical, 6)
                } else {
                    HStack(spacing: 10) {
                        Text("YouTube policy is unavailable on \(unit.friendlyName).")
                            .font(QuackFont.caption())
                            .foregroundStyle(palette.idleInk.color)
                        Spacer()
                        QuackActionButton(title: "Retry", tone: .panel, compact: true) {
                            Task {
                                isLoadingInitial = true
                                await coordinator.refreshYouTubeAndPinnedMusic(unit: unit)
                                isLoadingInitial = false
                            }
                        }
                    }
                }
            }
        }
    }

    @ViewBuilder
    private var statusBadge: some View {
        if let policy {
            if let reason = policy.status.blockedReason, !reason.isEmpty {
                QuackStampBadge(
                    text: Self.formatBlockedReason(reason),
                    color: QuackTokens.Semantic.warn.color
                )
            } else if policy.status.unlockedForToday {
                QuackStampBadge(text: "Unlocked", color: QuackTokens.Semantic.ok.color)
            } else if policy.room.kidsModeEnabled {
                QuackStampBadge(text: "Kids Mode", color: palette.warmAccent.color)
            } else {
                QuackStampBadge(text: "Standard")
            }
        } else {
            QuackStampBadge(text: "Owner")
        }
    }

    private func liveTimeBanner(policy: YouTubePolicySnapshot) -> some View {
        let shape = RoundedRectangle(cornerRadius: QuackTokens.Radii.track, style: .continuous)
        let primaryText: String
        let primaryColor: Color

        if let reason = policy.status.blockedReason, !reason.isEmpty {
            primaryText = Self.formatBlockedReason(reason)
            primaryColor = QuackTokens.Semantic.warn.color
        } else if policy.status.unlockedForToday {
            primaryText = "Unlocked for today"
            primaryColor = QuackTokens.Semantic.ok.color
        } else if policy.room.dailyLimitMins <= 0 {
            primaryText = "Unlimited screen time"
            primaryColor = palette.inkWhite.color
        } else if let remainingMins = policy.status.remainingMinutesToday {
            primaryText = "\(remainingMins) min left"
            primaryColor = remainingMins == 0 ? QuackTokens.Semantic.warn.color : palette.inkWhite.color
        } else {
            primaryText = "\(policy.room.dailyLimitMins) min daily limit"
            primaryColor = palette.inkWhite.color
        }

        let limit = policy.room.dailyLimitMins
        let usage = policy.status.usedMinutesToday
        let secondaryText = limit > 0
            ? "\(usage) of \(limit) min used today"
            : "\(usage) min used today"

        return VStack(alignment: .leading, spacing: 10) {
            VStack(alignment: .leading, spacing: 3) {
                Text(primaryText)
                    .font(QuackFont.title())
                    .foregroundStyle(primaryColor)
                if limit > 0 && !policy.status.unlockedForToday {
                    ProgressView(value: min(1, max(0, Double(usage) / Double(limit))))
                        .tint(palette.warmAccent.color)
                        .padding(.vertical, 8)
                        .accessibilityLabel("Viewing time used")
                }
                Text(secondaryText)
                    .font(QuackFont.caption())
                    .foregroundStyle(palette.idleInk.color)
            }

            HStack(spacing: 8) {
                QuackActionButton(
                    title: policy.status.unlockedForToday ? "Re-lock" : "Unlock Today",
                    systemImage: policy.status.unlockedForToday ? "lock" : "lock.open",
                    tone: policy.status.unlockedForToday ? .panel : .butter,
                    compact: true,
                    isLoading: isUpdatingPolicy
                ) {
                    let nextUnlock = !policy.status.unlockedForToday
                    let notice = nextUnlock
                        ? "Unlocked YouTube on \(unit.friendlyName) for today."
                        : "Re-locked YouTube Kids Mode limits on \(unit.friendlyName)."
                    Task {
                        await applyPolicyUpdate(YouTubePolicyUpdate(unlockToday: nextUnlock), notice: notice)
                    }
                }

                if policy.status.usedSecsToday > 0 {
                    QuackActionButton(
                        title: "Reset Timer",
                        tone: .panel,
                        compact: true,
                        isDisabled: isUpdatingPolicy
                    ) {
                        Task {
                            await applyPolicyUpdate(
                                YouTubePolicyUpdate(resetUsedToday: true),
                                notice: "Reset today's YouTube usage on \(unit.friendlyName)."
                            )
                        }
                    }
                }

                Spacer()
            }
        }
        .padding(12)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(palette.trackBg.color, in: shape)
        .overlay(shape.strokeBorder(palette.trackBorder.color, lineWidth: 1))
    }

    private func dailyLimitRow(policy: YouTubePolicySnapshot) -> some View {
        let mins = min(180, max(0, policy.room.dailyLimitMins))
        let binding = Binding<Int>(
            get: { min(180, max(0, policy.room.dailyLimitMins)) },
            set: { nextValue in
                let clamped = min(180, max(0, nextValue))
                guard clamped != policy.room.dailyLimitMins else { return }
                var updatedRoom = policy.room
                updatedRoom.dailyLimitMins = clamped
                Task {
                    await applyPolicyUpdate(YouTubePolicyUpdate(room: updatedRoom))
                }
            }
        )

        let amount = mins == 0 ? "Unlimited" : "\(mins) min"
        let stepper = Stepper("Daily screen time", value: binding, in: 0...180, step: 5)
            .labelsHidden()
            .frame(minHeight: 44)
            .accessibilityValue(amount)
        let title = Text("Daily screen time").font(QuackFont.body())
        let badge = QuackStampBadge(text: amount, color: mins == 0 ? nil : palette.inkWhite.color)
        return VStack(alignment: .leading, spacing: 3) {
            ViewThatFits(in: .horizontal) {
                HStack(spacing: 8) {
                    title.fixedSize()
                    badge.fixedSize()
                    Spacer(minLength: 0)
                    stepper
                }
                VStack(alignment: .leading, spacing: 6) {
                    title
                    HStack {
                        badge
                        Spacer()
                        stepper
                    }
                }
            }
            Text("Set to 0 for unlimited time.")
                .font(QuackFont.caption())
                .foregroundStyle(palette.idleInk.color)
        }
    }

    private func bedtimeHoursRow(policy: YouTubePolicySnapshot) -> some View {
        let startBinding = Binding<Int>(
            get: { Self.normalizedHour(policy.room.bedtimeStartHour) },
            set: { nextHour in
                let clamped = Self.normalizedHour(nextHour)
                guard clamped != policy.room.bedtimeStartHour else { return }
                var updatedRoom = policy.room
                updatedRoom.bedtimeStartHour = clamped
                Task {
                    await applyPolicyUpdate(YouTubePolicyUpdate(room: updatedRoom))
                }
            }
        )

        let endBinding = Binding<Int>(
            get: { Self.normalizedHour(policy.room.bedtimeEndHour) },
            set: { nextHour in
                let clamped = Self.normalizedHour(nextHour)
                guard clamped != policy.room.bedtimeEndHour else { return }
                var updatedRoom = policy.room
                updatedRoom.bedtimeEndHour = clamped
                Task {
                    await applyPolicyUpdate(YouTubePolicyUpdate(room: updatedRoom))
                }
            }
        )

        let hours = HStack(spacing: 6) {
            hourMenuPicker(label: "Start", selection: startBinding)
            Text("–").foregroundStyle(palette.idleInk.color)
            hourMenuPicker(label: "End", selection: endBinding)
        }
        return ViewThatFits(in: .horizontal) {
            HStack(spacing: 10) {
                Text("Bedtime").font(QuackFont.body()).fixedSize()
                Spacer(minLength: 0)
                hours.fixedSize()
            }
            VStack(alignment: .leading, spacing: 6) {
                Text("Bedtime").font(QuackFont.body())
                hours
            }
        }
    }

    private func hourMenuPicker(label: String, selection: Binding<Int>) -> some View {
        let shape = RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous)
        return Picker(label, selection: selection) {
            ForEach(0..<24, id: \.self) { hour in
                Text(Self.formatHour(hour)).tag(hour)
            }
        }
        .pickerStyle(.menu)
        .labelsHidden()
        .tint(palette.inkWhite.color)
        .padding(.horizontal, 6)
        .frame(minHeight: 44)
        .contentShape(Rectangle())
        .background(palette.trackBg.color, in: shape)
        .overlay(shape.strokeBorder(palette.trackBorder.color, lineWidth: 1))
        .accessibilityLabel("\(label) bedtime hour")
    }

    // MARK: - Household Shared Allowlist Card

    private var householdAllowlistCard: some View {
        let channels = policy?.householdAllowlist ?? []
        return QuackBentoCard(role: .panel, padding: 16) {
            VStack(alignment: .leading, spacing: 12) {
                HStack(alignment: .center, spacing: 10) {
                    VStack(alignment: .leading, spacing: 2) {
                        QuackSectionEyebrow(title: "Allowed Channels")
                        Text(receivingDisplays)
                            .font(QuackFont.caption())
                            .foregroundStyle(palette.idleInk.color)
                    }
                    Spacer()
                    QuackActionButton(
                        title: "Add",
                        systemImage: "plus",
                        tone: .butter,
                        compact: true,
                        isDisabled: policy == nil || isUpdatingPolicy
                    ) {
                        showAddChannelSheet = true
                    }
                }

                if channels.isEmpty {
                    Text("No allowlisted channels yet. Add trusted channels to unlock them in Kids Mode.")
                        .font(QuackFont.caption())
                        .foregroundStyle(palette.idleInk.color)
                } else {
                    ForEach(Array(channels.enumerated()), id: \.element.id) { idx, channel in
                        if idx > 0 {
                            Divider().overlay(palette.ruleTop.color)
                        }
                        HStack(spacing: 10) {
                            VStack(alignment: .leading, spacing: 2) {
                                Text(channel.name)
                                    .font(QuackFont.body())
                                    .lineLimit(1)
                                Text(channel.channelId)
                                    .font(QuackFont.tabular(11.5, bold: false))
                                    .foregroundStyle(palette.idleInk.color)
                                    .lineLimit(1)
                                    .truncationMode(.middle)
                            }
                            Spacer()
                            QuackActionButton(
                                title: "",
                                systemImage: "trash",
                                tone: .danger,
                                compact: true,
                                isDisabled: isUpdatingPolicy
                            ) {
                                Task { await removeAllowedChannel(channel) }
                            }
                            .accessibilityLabel("Remove \(channel.name)")
                        }
                        .contextMenu {
                            Button(role: .destructive) {
                                Task { await removeAllowedChannel(channel) }
                            } label: {
                                Label("Remove Channel", systemImage: "trash")
                            }
                        }
                    }
                }
            }
        }
    }

    // MARK: - Pinned Morning Favorites Card

    private var pinnedFavoritesCard: some View {
        let list = pinnedMusic
        let isNearLimit = list.usageFraction >= 0.85

        return QuackBentoCard(role: .panel, padding: 16) {
            VStack(alignment: .leading, spacing: 12) {
                HStack {
                    QuackSectionEyebrow(title: "Pinned Morning Favorites")
                    Spacer()
                    QuackStampBadge(
                        text: list.formattedUsageSummary,
                        color: isNearLimit ? QuackTokens.Semantic.warn.color : nil
                    )
                }

                storageUsageBar(fraction: list.usageFraction, isNearLimit: isNearLimit)

                if list.items.isEmpty {
                    Text("No pinned audio tracks yet. Pin morning favorites from \(unit.friendlyName) for instant offline playback.")
                        .font(QuackFont.caption())
                        .foregroundStyle(palette.idleInk.color)
                } else {
                    ForEach(Array(list.items.enumerated()), id: \.element.id) { idx, item in
                        if idx > 0 {
                            Divider().overlay(palette.ruleTop.color)
                        }
                        HStack(spacing: 10) {
                            VStack(alignment: .leading, spacing: 2) {
                                Text(item.title)
                                    .font(QuackFont.body())
                                    .lineLimit(1)
                                Text("\(item.artist.isEmpty ? "Pinned Audio" : item.artist) · \(item.formattedSize)")
                                    .font(QuackFont.caption())
                                    .foregroundStyle(palette.idleInk.color)
                                    .lineLimit(1)
                            }
                            Spacer()
                            QuackActionButton(
                                title: "Unpin",
                                systemImage: "pin.slash",
                                tone: .danger,
                                compact: true,
                                isLoading: unpinningItemId == item.id,
                                isDisabled: unpinningItemId != nil && unpinningItemId != item.id
                            ) {
                                Task {
                                    unpinningItemId = item.id
                                    _ = await coordinator.deletePinnedMusic(unit: unit, item: item)
                                    unpinningItemId = nil
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    private func storageUsageBar(fraction: Double, isNearLimit: Bool) -> some View {
        let barShape = RoundedRectangle(cornerRadius: QuackTokens.Radii.stamp, style: .continuous)
        return GeometryReader { geo in
            let fillWidth = max(fraction > 0 ? 6 : 0, geo.size.width * CGFloat(min(1.0, max(0.0, fraction))))
            ZStack(alignment: .leading) {
                barShape
                    .fill(palette.trackBg.color)
                barShape
                    .fill(isNearLimit ? QuackTokens.Semantic.warn.color : palette.coolAccent.color)
                    .frame(width: fillWidth)
            }
            .overlay(barShape.strokeBorder(palette.trackBorder.color, lineWidth: 1))
        }
        .frame(height: 8)
    }

    // MARK: - Policy Mutation Helpers

    private func roomBoolBinding(
        _ keyPath: WritableKeyPath<RoomYouTubePolicy, Bool>,
        in policy: YouTubePolicySnapshot
    ) -> Binding<Bool> {
        Binding(
            get: { policy.room[keyPath: keyPath] },
            set: { newValue in
                guard newValue != policy.room[keyPath: keyPath] else { return }
                var updatedRoom = policy.room
                updatedRoom[keyPath: keyPath] = newValue
                Task {
                    await applyPolicyUpdate(YouTubePolicyUpdate(room: updatedRoom))
                }
            }
        )
    }

    private func applyPolicyUpdate(_ update: YouTubePolicyUpdate, notice: String? = nil) async {
        isUpdatingPolicy = true
        _ = await coordinator.updateYouTubePolicy(unit: unit, update, notice: notice)
        isUpdatingPolicy = false
    }

    private func addAllowedChannel(channelId: String, name: String) async {
        let cleanId = channelId.trimmingCharacters(in: .whitespacesAndNewlines)
        let cleanName = name.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !cleanId.isEmpty, !cleanName.isEmpty else { return }

        guard isOwner, let policy else { return }
        var nextList = policy.householdAllowlist
        if let existingIndex = nextList.firstIndex(where: { $0.channelId.caseInsensitiveCompare(cleanId) == .orderedSame }) {
            nextList[existingIndex] = AllowedYouTubeChannel(channelId: cleanId, name: cleanName)
        } else {
            nextList.append(AllowedYouTubeChannel(channelId: cleanId, name: cleanName))
        }
        await applyPolicyUpdate(
            YouTubePolicyUpdate(householdAllowlist: nextList),
            notice: "Added \"\(cleanName)\" to the shared list for \(homeName)."
        )
    }

    private func removeAllowedChannel(_ channel: AllowedYouTubeChannel) async {
        guard isOwner, let policy else { return }
        let nextList = policy.householdAllowlist.filter { $0.channelId != channel.channelId }
        await applyPolicyUpdate(
            YouTubePolicyUpdate(householdAllowlist: nextList),
            notice: "Removed \"\(channel.name)\" from the shared list for \(homeName)."
        )
    }

    // MARK: - Formatting Helpers

    private static func normalizedHour(_ hour: Int) -> Int {
        ((hour % 24) + 24) % 24
    }

    private static func formatHour(_ hour: Int) -> String {
        String(format: "%02d:00", normalizedHour(hour))
    }

    nonisolated static func formatBlockedReason(_ reason: String) -> String {
        switch reason.lowercased() {
        case "bedtime":
            return "Bedtime"
        case "daily_limit", "daily_limit_reached", "limit_reached":
            return "Daily limit"
        case "not_allowlisted", "channel_not_allowed":
            return "Allowlist only"
        default:
            return reason.replacingOccurrences(of: "_", with: " ").capitalized
        }
    }
}

// MARK: - Add Allowed Channel Sheet

private struct AddAllowedChannelSheet: View {
    @Environment(\.quackPalette) private var palette
    @State private var channelName = ""
    @State private var channelId = ""

    let homeName: String
    let receivingDisplays: String
    let onAdd: (String, String) -> Void
    let onCancel: () -> Void

    private var canSave: Bool {
        !channelName.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            && !channelId.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    var body: some View {
        NavigationStack {
            ZStack {
                palette.screenBg.color.ignoresSafeArea()
                ScrollView {
                    VStack(alignment: .leading, spacing: 14) {
                        Text("Available across \(homeName)")
                            .font(QuackFont.title())
                        Text("This changes the shared list for \(receivingDisplays).")
                            .font(QuackFont.body())
                            .foregroundStyle(palette.idleInk.color)
                        QuackBentoCard(role: .panel) {
                            VStack(alignment: .leading, spacing: 12) {
                                VStack(alignment: .leading, spacing: 6) {
                                    Text("Channel Name")
                                        .font(QuackFont.caption())
                                        .foregroundStyle(palette.idleInk.color)
                                    TextField("e.g. Raffi", text: $channelName)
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

                                VStack(alignment: .leading, spacing: 6) {
                                    Text("YouTube Channel ID")
                                        .font(QuackFont.caption())
                                        .foregroundStyle(palette.idleInk.color)
                                    TextField("e.g. UC...", text: $channelId)
                                        .textFieldStyle(.plain)
                                        .textInputAutocapitalization(.never)
                                        .autocorrectionDisabled()
                                        .font(QuackFont.tabular(14, bold: false))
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
                        }

                        QuackActionButton(
                            title: "Add to \(homeName) shared list",
                            systemImage: "plus",
                            tone: .butter,
                            fullWidth: true,
                            isDisabled: !canSave
                        ) {
                            onAdd(channelId, channelName)
                        }
                    }
                    .padding(18)
                }
            }
            .navigationTitle("Allow a channel")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel", action: onCancel)
                }
            }
        }
        .presentationDetents([.medium, .large])
        .presentationCornerRadius(QuackTokens.Radii.screen)
    }
}
