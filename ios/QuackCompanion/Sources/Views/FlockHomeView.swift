// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

import QuackKit
import SwiftUI

struct FlockHomeView: View {
    @Environment(\.quackPalette) private var palette
    @Environment(\.quackStill) private var isStill

    @Bindable var coordinator: FlockCoordinator
    var autoPresentDemoPairing: Bool = false
    var onToggleDemoMode: ((Bool) -> Void)? = nil

    @State private var pairingTarget: DiscoveredUnit?
    @State private var showQRScanner = false
    @State private var showAddRemote = false
    @State private var showFlockLinkSheet = false
    @State private var didAutoPresentDemo = false

    var body: some View {
        NavigationStack {
            ZStack {
                palette.screenBg.color
                    .ignoresSafeArea()

                ScrollView {
                    VStack(alignment: .leading, spacing: 18) {
                        headerBar

                        if let notice = coordinator.statusNotice {
                            QuackInlineNotice(message: notice) {
                                coordinator.statusNotice = nil
                            }
                        }

                        if let error = coordinator.errorMessage {
                            QuackInlineNotice(message: error, isError: true) {
                                coordinator.errorMessage = nil
                            }
                        }

                        // Auto-detected unpaired Quack displays (Google Nest-style zero-QR invitation)
                        if !unpairedNearby.isEmpty {
                            unpairedSection
                        }

                        if !myHomeUnits.isEmpty {
                            myHomeSection
                        }

                        if !linkedHomeUnits.isEmpty {
                            linkedHomesSection
                        }

                        if myHomeUnits.count >= 2 {
                            flockSyncCallout
                        }

                        if unpairedNearby.isEmpty && myHomeUnits.isEmpty && linkedHomeUnits.isEmpty {
                            emptyDiscoveryCard
                        }
                    }
                    .padding(.horizontal, 18)
                    .padding(.top, 10)
                    .padding(.bottom, 32)
                }
                .refreshable {
                    if !coordinator.isDemoMode {
                        coordinator.discovery.refresh()
                    }
                    await coordinator.refreshFlock()
                }
            }
            .toolbar(.hidden, for: .navigationBar)
        }
        .sheet(item: $pairingTarget) { target in
            PairingSheetView(
                coordinator: coordinator,
                unit: target,
                demoAwaitingCode: autoPresentDemoPairing && coordinator.isDemoMode
            ) { paired in
                pairingTarget = nil
                coordinator.unitStore.activeUnitId = paired.id
            } onCancel: {
                pairingTarget = nil
            }
            .environment(\.quackPalette, palette)
            .environment(\.quackStill, isStill)
        }
        .sheet(isPresented: $showQRScanner) {
            QRPairingFallbackSheet(coordinator: coordinator) { paired in
                showQRScanner = false
                coordinator.unitStore.activeUnitId = paired.id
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
        .sheet(isPresented: $showFlockLinkSheet) {
            FlockLinkWizardSheet(coordinator: coordinator, units: myHomeUnits) {
                showFlockLinkSheet = false
            }
            .environment(\.quackPalette, palette)
            .environment(\.quackStill, isStill)
        }
        .task {
            if !coordinator.isDemoMode {
                coordinator.startConnectivity()
                await coordinator.refreshFlock()
            } else if autoPresentDemoPairing && !didAutoPresentDemo,
                      let firstUnpaired = unpairedNearby.first {
                didAutoPresentDemo = true
                pairingTarget = firstUnpaired
            }
        }
        .onChange(of: coordinator.discovery.discoveredUnits) { _, units in
            coordinator.scheduleDiscoveryRefresh(units: units)
        }
    }

    // MARK: - Header

    private var headerBar: some View {
        HStack(spacing: 12) {
            QuackMonolithMark()
                .fill(palette.butter.color)
                .frame(width: 28, height: 28)

            VStack(alignment: .leading, spacing: 1) {
                HStack(spacing: 8) {
                    Text("Quack")
                        .font(QuackFont.largeTitle())
                        .tracking(-0.7)
                        .foregroundStyle(palette.inkWhite.color)
                    if coordinator.isDemoMode {
                        QuackStampBadge(text: "Demo", color: palette.butter.color)
                    }
                }
                Text(flockSubtitle)
                    .font(QuackFont.caption())
                    .foregroundStyle(palette.idleInk.color)
            }

            Spacer()

            Menu {
                Button {
                    if !coordinator.isDemoMode {
                        coordinator.discovery.refresh()
                    }
                    Task { await coordinator.refreshFlock() }
                } label: {
                    Label("Refresh", systemImage: "arrow.clockwise")
                }

                Divider()

                Button {
                    showQRScanner = true
                } label: {
                    Label("Scan QR", systemImage: "qrcode.viewfinder")
                }

                Button {
                    showAddRemote = true
                } label: {
                    Label("Add Tailscale / Remote", systemImage: "network")
                }

                if let onToggleDemoMode {
                    Divider()
                    Button {
                        onToggleDemoMode(!coordinator.isDemoMode)
                    } label: {
                        Label(
                            coordinator.isDemoMode ? "Exit Demo" : "Try Demo",
                            systemImage: coordinator.isDemoMode ? "xmark.circle" : "sparkles"
                        )
                    }
                }
            } label: {
                Image(systemName: "plus")
                    .font(.system(size: 16, weight: .bold))
                    .foregroundStyle(palette.inkWhite.color)
                    .frame(width: 40, height: 40)
                    .background(
                        palette.raisedBg.color,
                        in: RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous)
                    )
                    .overlay(
                        RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous)
                            .strokeBorder(palette.ruleTop.color, lineWidth: 1)
                    )
            }
            .accessibilityLabel("Add or refresh displays")
        }
        .padding(.bottom, 4)
    }

    private var flockSubtitle: String {
        let nearbyCount = coordinator.discovery.discoveredUnits.count
        if nearbyCount > 0 {
            return "\(nearbyCount) nearby"
        }
        return coordinator.discovery.isScanning ? "Scanning…" : "Flock"
    }

    // MARK: - Auto-Detected Unpaired Displays

    private var unpairedSection: some View {
        VStack(alignment: .leading, spacing: 10) {
            ForEach(unpairedNearby) { unit in
                QuackBentoCard(role: .butter, padding: 16) {
                    HStack(spacing: 14) {
                        VStack(alignment: .leading, spacing: 4) {
                            Text("NEW DISPLAY")
                                .font(QuackFont.eyebrow())
                                .tracking(0.8)
                                .opacity(0.75)

                            Text(unit.displayName)
                                .font(QuackFont.title())
                                .tracking(-0.3)

                            HStack(spacing: 6) {
                                Image(systemName: "wifi")
                                    .font(.system(size: 11, weight: .semibold))
                                    .opacity(0.8)
                                if let version = unit.firmwareVersion {
                                    Text("v\(version)")
                                        .font(QuackFont.tabular(12, bold: true))
                                        .opacity(0.85)
                                }
                            }
                        }

                        Spacer(minLength: 8)

                        QuackActionButton(title: "Pair", tone: .dark, compact: true) {
                            pairingTarget = unit
                        }
                    }
                }
            }
        }
    }

    // MARK: - Paired Flock Sections

    private var myHomeSection: some View {
        VStack(alignment: .leading, spacing: 10) {
            QuackSectionEyebrow(title: HomeGroup.myHome.displayTitle)
            ForEach(myHomeUnits) { saved in
                flockUnitCard(saved)
            }
        }
    }

    private var linkedHomesSection: some View {
        VStack(alignment: .leading, spacing: 10) {
            QuackSectionEyebrow(title: HomeGroup.linkedHome.displayTitle)
            ForEach(linkedHomeUnits) { saved in
                flockUnitCard(saved)
            }
        }
    }

    private func flockUnitCard(_ unit: SavedUnit) -> some View {
        let isOnline = coordinator.unitStore.isOnline(unit, discovered: coordinator.discovery.discoveredUnits)
        let liveState = coordinator.state(for: unit.id)
        let unitPaletteId = coordinator.effectivePalette(for: unit)
        let unitPalette = QuackTokens.palette(unitPaletteId)
        let expired = coordinator.authExpiredUnitIds.contains(unit.id)

        return Button {
            coordinator.unitStore.activeUnitId = unit.id
        } label: {
            QuackBentoCard(role: .panel, padding: 16) {
                VStack(alignment: .leading, spacing: 12) {
                    HStack(alignment: .top, spacing: 10) {
                        VStack(alignment: .leading, spacing: 4) {
                            HStack(spacing: 8) {
                                QuackLiveDot(
                                    color: expired
                                        ? QuackTokens.Semantic.warn.color
                                        : (isOnline ? QuackTokens.Semantic.ok.color : palette.idleInk.color)
                                )
                                Text(unit.friendlyName)
                                    .font(QuackFont.headline())
                                    .foregroundStyle(palette.inkWhite.color)
                            }

                            Text(unitSummaryLine(unit: unit, state: liveState, paletteId: unitPaletteId, isOnline: isOnline, expired: expired))
                                .font(QuackFont.subheadline())
                                .foregroundStyle(palette.idleInk.color)
                                .lineLimit(1)
                        }

                        Spacer(minLength: 8)

                        HStack(spacing: 6) {
                            if unit.hasTailscaleRoute {
                                QuackBrandIcon(
                                    assetName: "brand-tailscale",
                                    size: 13,
                                    tint: palette.panelAccent.color
                                )
                            } else if isOnline {
                                Image(systemName: "wifi")
                                    .font(.system(size: 11, weight: .semibold))
                                    .foregroundStyle(palette.idleInk.color)
                            }
                            if let ver = unit.lastKnownVersion {
                                QuackStampBadge(text: "v\(ver)", color: isOnline ? QuackTokens.Semantic.ok.color : nil)
                            }
                            Image(systemName: "chevron.right")
                                .font(.system(size: 12, weight: .semibold))
                                .foregroundStyle(palette.idleInk.color)
                        }
                    }

                    HStack(spacing: 8) {
                        // Subtle 3-tone Bento palette bar reflecting this display's actual color theme
                        HStack(spacing: 2) {
                            unitPalette.cream.color
                            unitPalette.butter.color
                            unitPalette.sky.color
                        }
                        .frame(width: 28, height: 10)
                        .clipShape(RoundedRectangle(cornerRadius: 2.5, style: .continuous))
                        .overlay(
                            RoundedRectangle(cornerRadius: 2.5, style: .continuous)
                                .strokeBorder(palette.ruleTop.color, lineWidth: 0.75)
                        )

                        if let liveState {
                            let focus = liveState.settings.settings.resolvedFocus
                            QuackStampBadge(
                                text: focus == .off ? "Day" : focus.displayName,
                                color: focus == .off ? nil : palette.orange.color
                            )

                            if liveState.screensaver.photoCount > 0 {
                                QuackStampBadge(text: "\(liveState.screensaver.photoCount) photos")
                            }

                            if !liveState.family.peers.isEmpty {
                                QuackStampBadge(text: "\(liveState.family.peers.count) linked")
                            }
                        } else if !isOnline && unit.remoteURL != nil {
                            QuackStampBadge(text: "Remote")
                        }

                        Spacer()

                        if let liveState {
                            Text("\(liveState.settings.settings.brightness)%")
                                .font(QuackFont.tabular(11.5, bold: false))
                                .foregroundStyle(palette.idleInk.color)
                        }
                    }
                }
            }
        }
        .buttonStyle(QuackPressButtonStyle(isStill: isStill))
        .contextMenu {
            Button {
                let target: HomeGroup = unit.homeGroup == .myHome ? .linkedHome : .myHome
                coordinator.unitStore.setHomeGroup(target, for: unit.id)
            } label: {
                Label(
                    unit.homeGroup == .myHome ? "Move to Linked Homes" : "Move to My Home",
                    systemImage: unit.homeGroup == .myHome ? "person.2" : "house"
                )
            }

            Button(role: .destructive) {
                coordinator.unitStore.removeUnit(id: unit.id)
            } label: {
                Label("Forget Display", systemImage: "trash")
            }
        }
    }

    private func unitSummaryLine(
        unit: SavedUnit,
        state: CompanionStateResponse?,
        paletteId: QuackPaletteID,
        isOnline: Bool,
        expired: Bool
    ) -> String {
        if expired { return "Session expired · tap to pair" }
        guard let state else {
            return isOnline ? "Online" : (unit.hasTailscaleRoute ? "Tailscale saved" : "Offline")
        }
        let clock = state.settings.settings.resolvedClockFace.displayName
        return "\(clock) · \(paletteId.displayName)"
    }

    // MARK: - Flock Sync Callout & Empty State

    private var flockSyncCallout: some View {
        QuackBentoCard(role: .panelAlt, padding: 14) {
            HStack(spacing: 12) {
                QuackIconBadge(systemImage: "link", tint: palette.panelAccent.color, size: 32)
                VStack(alignment: .leading, spacing: 2) {
                    QuackSectionEyebrow(title: "Flock Sync")
                    Text("Share albums, birthdays & focus")
                        .font(QuackFont.caption())
                        .foregroundStyle(palette.idleInk.color)
                }
                Spacer(minLength: 8)
                QuackActionButton(title: "Link", tone: .panel, compact: true) {
                    showFlockLinkSheet = true
                }
            }
        }
    }

    private var emptyDiscoveryCard: some View {
        QuackBentoCard(role: .panel, padding: 24) {
            VStack(alignment: .center, spacing: 14) {
                QuackMonolithMark()
                    .fill(palette.butter.color)
                    .frame(width: 44, height: 44)

                Text("No displays nearby")
                    .font(QuackFont.title())
                    .foregroundStyle(palette.inkWhite.color)

                Text("Join the same Wi-Fi to pair in one tap.")
                    .font(QuackFont.subheadline())
                    .foregroundStyle(palette.idleInk.color)
                    .multilineTextAlignment(.center)

                HStack(spacing: 10) {
                    QuackActionButton(title: "Scan", systemImage: "arrow.clockwise", tone: .butter) {
                        coordinator.discovery.refresh()
                    }
                    QuackActionButton(title: "Tailscale", tone: .panel) {
                        showAddRemote = true
                    }
                }
                .padding(.top, 4)

                if let onToggleDemoMode, !coordinator.isDemoMode {
                    Button {
                        onToggleDemoMode(true)
                    } label: {
                        Label("Try Demo", systemImage: "sparkles")
                            .font(QuackFont.caption())
                            .foregroundStyle(palette.panelAccent.color)
                            .padding(.top, 4)
                    }
                    .buttonStyle(.plain)
                }
            }
            .frame(maxWidth: .infinity)
        }
    }

    // MARK: - Filtered Collections

    private var unpairedNearby: [DiscoveredUnit] {
        coordinator.unitStore.unpairedDiscoveredUnits(from: coordinator.discovery.discoveredUnits)
    }

    private var myHomeUnits: [SavedUnit] {
        coordinator.unitStore.savedUnits.filter { $0.homeGroup == .myHome }
    }

    private var linkedHomeUnits: [SavedUnit] {
        coordinator.unitStore.savedUnits.filter { $0.homeGroup == .linkedHome }
    }
}

// MARK: - 1-Tap Same-Wi-Fi Flock Linking Sheet

private struct FlockLinkWizardSheet: View {
    @Environment(\.quackPalette) private var palette
    @Bindable var coordinator: FlockCoordinator
    let units: [SavedUnit]
    let onDismiss: () -> Void

    @State private var sourceId: String = ""
    @State private var targetId: String = ""
    @State private var isLinking = false

    var body: some View {
        NavigationStack {
            ZStack {
                palette.screenBg.color.ignoresSafeArea()
                VStack(alignment: .leading, spacing: 16) {
                    QuackBentoCard(role: .panel) {
                        VStack(alignment: .leading, spacing: 14) {
                            QuackSectionEyebrow(title: "Local Flock Link")
                            Text("Syncs shared albums, birthdays, and focus over Wi-Fi.")
                                .font(QuackFont.subheadline())
                                .foregroundStyle(palette.idleInk.color)

                            Picker("Primary Display", selection: $sourceId) {
                                ForEach(units) { unit in
                                    Text(unit.friendlyName).tag(unit.id)
                                }
                            }
                            .pickerStyle(.menu)

                            Picker("Second Display", selection: $targetId) {
                                ForEach(units.filter { $0.id != sourceId }) { unit in
                                    Text(unit.friendlyName).tag(unit.id)
                                }
                            }
                            .pickerStyle(.menu)
                        }
                    }

                    QuackActionButton(
                        title: "Link Displays",
                        systemImage: "link",
                        tone: .butter,
                        fullWidth: true,
                        isLoading: isLinking,
                        isDisabled: sourceId.isEmpty || targetId.isEmpty || sourceId == targetId
                    ) {
                        guard let src = units.first(where: { $0.id == sourceId }),
                              let dst = units.first(where: { $0.id == targetId }) else { return }
                        isLinking = true
                        Task {
                            let ok = await coordinator.linkLocalFlockUnits(source: src, target: dst)
                            isLinking = false
                            if ok { onDismiss() }
                        }
                    }

                    Spacer()
                }
                .padding(18)
            }
            .navigationTitle("Flock Link")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Close", action: onDismiss)
                }
            }
            .onAppear {
                sourceId = units.first?.id ?? ""
                targetId = units.dropFirst().first?.id ?? ""
            }
        }
        .presentationDetents([.medium])
        .presentationCornerRadius(QuackTokens.Radii.screen)
    }
}
