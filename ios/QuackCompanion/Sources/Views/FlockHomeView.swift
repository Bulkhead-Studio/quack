// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import QuackKit
import SwiftUI

private enum HomeQuickRoute: String, Hashable, Identifiable {
    case ai
    case photos
    case defaults
    case manage

    var id: String { rawValue }
}

struct FlockHomeView: View {
    @Environment(\.quackPalette) private var palette
    @Environment(\.quackStill) private var isStill

    @Bindable var coordinator: FlockCoordinator
    var autoPresentDemoPairing: Bool = false
    var onToggleDemoMode: ((Bool) -> Void)? = nil

    @State private var pairingTarget: DiscoveredUnit?
    @State private var showQRScanner = false
    @State private var showAddRemote = false
    @State private var showCreateHome = false
    @State private var quickRoute: HomeQuickRoute?
    @State private var isLinkingHomePeers = false
    @State private var didAutoPresentDemo = false

    private var activeHome: QuackHome {
        coordinator.activeHome
    }

    private var activeHomeUnits: [SavedUnit] {
        coordinator.activeHomeUnits
    }

    private var syncSummary: (total: Int, linked: Int, unlinked: [SavedUnit]) {
        coordinator.homeSyncSummary(for: activeHome.id)
    }

    var body: some View {
        ZStack {
            palette.screenBg.color
                .ignoresSafeArea()

            List {
                headerBar
                    .listRowInsets(EdgeInsets(top: 10, leading: 18, bottom: 8, trailing: 18))
                    .listRowBackground(Color.clear)
                    .listRowSeparator(.hidden)

                if let notice = coordinator.statusNotice {
                    QuackInlineNotice(message: notice) {
                        coordinator.statusNotice = nil
                    }
                    .listRowInsets(EdgeInsets(top: 4, leading: 18, bottom: 6, trailing: 18))
                    .listRowBackground(Color.clear)
                    .listRowSeparator(.hidden)
                }

                if let error = coordinator.errorMessage {
                    QuackInlineNotice(message: error, isError: true) {
                        coordinator.errorMessage = nil
                    }
                    .listRowInsets(EdgeInsets(top: 4, leading: 18, bottom: 6, trailing: 18))
                    .listRowBackground(Color.clear)
                    .listRowSeparator(.hidden)
                }

                // Compact Home Summary Strip (Home AI · Photos · Defaults)
                if !activeHomeUnits.isEmpty {
                    homeSummaryStrip
                        .listRowInsets(EdgeInsets(top: 4, leading: 18, bottom: 10, trailing: 18))
                        .listRowBackground(Color.clear)
                        .listRowSeparator(.hidden)
                }

                // Auto-detected unpaired Quack displays (zero-QR 1-tap pairing into active Home)
                if !unpairedNearby.isEmpty {
                    unpairedSection
                        .listRowInsets(EdgeInsets(top: 6, leading: 18, bottom: 10, trailing: 18))
                        .listRowBackground(Color.clear)
                        .listRowSeparator(.hidden)
                }

                if !activeHomeUnits.isEmpty {
                    QuackSectionEyebrow(title: "Displays")
                        .listRowInsets(EdgeInsets(top: 6, leading: 18, bottom: 4, trailing: 18))
                        .listRowBackground(Color.clear)
                        .listRowSeparator(.hidden)

                    ForEach(activeHomeUnits) { saved in
                        flockUnitCard(saved)
                            .listRowInsets(EdgeInsets(top: 5, leading: 18, bottom: 5, trailing: 18))
                            .listRowBackground(Color.clear)
                            .listRowSeparator(.hidden)
                            .swipeActions(edge: .trailing, allowsFullSwipe: true) {
                                Button(role: .destructive) {
                                    coordinator.forgetUnit(id: saved.id)
                                } label: {
                                    Label("Forget", systemImage: "trash")
                                }
                                .tint(.red)
                            }
                    }
                }

                if activeHomeUnits.count >= 2 && !syncSummary.unlinked.isEmpty {
                    homeSyncCallout
                        .listRowInsets(EdgeInsets(top: 10, leading: 18, bottom: 10, trailing: 18))
                        .listRowBackground(Color.clear)
                        .listRowSeparator(.hidden)
                }

                if unpairedNearby.isEmpty && activeHomeUnits.isEmpty {
                    emptyDiscoveryCard
                        .listRowInsets(EdgeInsets(top: 8, leading: 18, bottom: 12, trailing: 18))
                        .listRowBackground(Color.clear)
                        .listRowSeparator(.hidden)
                }
            }
            .listStyle(.plain)
            .scrollContentBackground(.hidden)
            .refreshable {
                if !coordinator.isDemoMode {
                    coordinator.discovery.refresh()
                }
                await coordinator.refreshFlock()
            }
        }
        .toolbar(.hidden, for: .navigationBar)
        .navigationDestination(item: $quickRoute) { route in
            switch route {
            case .ai:
                HomeAccountsDetailView(
                    coordinator: coordinator,
                    homeId: activeHome.id,
                    section: .ai,
                    title: "AI (Voice & Brain)"
                )
                .environment(\.quackPalette, palette)
                .environment(\.quackStill, isStill)
            case .photos:
                HomePhotosDetailView(
                    coordinator: coordinator,
                    homeId: activeHome.id
                )
                .environment(\.quackPalette, palette)
                .environment(\.quackStill, isStill)
            case .defaults:
                HomeDefaultsView(
                    coordinator: coordinator,
                    homeId: activeHome.id
                )
                .environment(\.quackPalette, palette)
                .environment(\.quackStill, isStill)
            case .manage:
                ManageHomesView(
                    coordinator: coordinator,
                    onOpenQRScanner: { showQRScanner = true },
                    onOpenAddRemote: { showAddRemote = true }
                )
                .environment(\.quackPalette, palette)
                .environment(\.quackStill, isStill)
            }
        }
        .sheet(item: $pairingTarget) { target in
            PairingSheetView(
                coordinator: coordinator,
                unit: target,
                demoAwaitingCode: autoPresentDemoPairing && coordinator.isDemoMode
            ) { paired in
                pairingTarget = nil
                Task { await coordinator.handleUnitPaired(paired) }
            } onCancel: {
                pairingTarget = nil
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
        .sheet(isPresented: $showCreateHome) {
            CreateHomeSheet(coordinator: coordinator) {
                showCreateHome = false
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
                pairingTarget = withActiveHome(firstUnpaired)
            }
        }
        .onChange(of: coordinator.discovery.discoveredUnits) { _, units in
            coordinator.scheduleDiscoveryRefresh(units: units)
        }
    }

    // MARK: - Header with Apple Home-style Home Switcher

    private var headerBar: some View {
        HStack(spacing: 12) {
            QuackMonolithMark()
                .fill(palette.butter.color)
                .frame(width: 28, height: 28)

            VStack(alignment: .leading, spacing: 1) {
                HStack(spacing: 8) {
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

                        Button {
                            showCreateHome = true
                        } label: {
                            Label("New Home", systemImage: "plus")
                        }

                        Button {
                            quickRoute = .manage
                        } label: {
                            Label("Manage Homes", systemImage: "house.and.flag")
                        }
                    } label: {
                        HStack(spacing: 6) {
                            Text(activeHome.name)
                                .font(QuackFont.largeTitle())
                                .tracking(-0.7)
                                .foregroundStyle(palette.inkWhite.color)
                                .lineLimit(1)
                            Image(systemName: "chevron.down")
                                .font(.system(size: 13, weight: .bold))
                                .foregroundStyle(palette.idleInk.color)
                        }
                    }
                    .accessibilityLabel("Switch Home, currently \(activeHome.name)")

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

                Divider()

                Button {
                    showCreateHome = true
                } label: {
                    Label("New Home", systemImage: "house.badge.plus")
                }
            } label: {
                Image(systemName: "plus")
                    .font(.system(size: 16, weight: .semibold))
                    .foregroundStyle(palette.inkWhite.color)
                    .frame(width: 40, height: 40)
                    .modifier(QuackCircularGlassButtonModifier(
                        fallbackBg: palette.raisedBg.color,
                        border: palette.ruleTop.color
                    ))
            }
            .accessibilityLabel("Add display or Home")
        }
        .padding(.bottom, 2)
    }

    private var flockSubtitle: String {
        let count = activeHomeUnits.count
        let nearbyCount = coordinator.discovery.discoveredUnits.count
        if count >= 2 {
            return "\(count) displays · \(syncSummary.linked)/\(syncSummary.total) synced"
        }
        if nearbyCount > 0 {
            return "\(nearbyCount) nearby"
        }
        return coordinator.discovery.isScanning ? "Scanning…" : (count == 1 ? "1 display" : "No displays yet")
    }

    // MARK: - Home Summary Strip

    private var homeSummaryStrip: some View {
        let anchor = coordinator.primaryOwnerUnit(in: activeHome.id)
        let anchorState = anchor.flatMap { coordinator.state(for: $0.id) }
        let aiIssues = coordinator.homeVoiceIssues(in: activeHome.id)
        let aiLabel: String = {
            guard let state = anchorState else { return "Set Up" }
            if !aiIssues.isEmpty {
                return aiIssues.contains(where: { $0.audit.hasDrift }) ? "Out of Sync" : "Needs Setup"
            }
            let routing = VoiceRoutingOption.parse(state.settings.settings.voiceProvider)
            let hasLocalRt = state.aiConfig?.hasLocalRealtime ?? false
            let hasLocalMod = state.aiConfig?.hasLocalModular ?? false
            let localReady = hasLocalRt || hasLocalMod
            if (routing == .localRealtime && hasLocalRt)
                || (routing == .localModular && hasLocalMod)
                || (routing == .auto && localReady)
            {
                return "Local"
            }
            if state.isVoiceRoutingReady(routing) {
                return routing.shortLabel
            }
            return "Set Up"
        }()
        let photoCount = anchorState?.screensaver.photoCount ?? 0

        return HStack(spacing: 8) {
            homeSummaryTile(
                icon: aiIssues.isEmpty ? "waveform.circle.fill" : "exclamationmark.triangle.fill",
                tint: !aiIssues.isEmpty
                    ? QuackTokens.Semantic.warn.color
                    : (aiLabel == "Set Up" ? palette.butter.color : QuackTokens.Semantic.ok.color),
                title: "Home AI",
                value: aiLabel
            ) {
                quickRoute = .ai
            }

            homeSummaryTile(
                icon: "photo.on.rectangle.angled",
                tint: palette.butter.color,
                title: "Photos",
                value: photoCount > 0 ? "\(photoCount) shared" : "Albums"
            ) {
                quickRoute = .photos
            }

            homeSummaryTile(
                icon: "paintpalette.fill",
                tint: palette.sky.color,
                title: "Defaults",
                value: activeHome.defaults.palette.displayName
            ) {
                quickRoute = .defaults
            }
        }
    }

    private func homeSummaryTile(
        icon: String,
        tint: Color,
        title: String,
        value: String,
        action: @escaping () -> Void
    ) -> some View {
        Button(action: action) {
            QuackBentoCard(role: .panel, padding: 11) {
                VStack(alignment: .leading, spacing: 5) {
                    Image(systemName: icon)
                        .font(.system(size: 14, weight: .semibold))
                        .foregroundStyle(tint)
                    Text(title)
                        .font(QuackFont.caption().weight(.semibold))
                        .foregroundStyle(palette.inkWhite.color)
                        .lineLimit(1)
                    Text(value)
                        .font(QuackFont.tabular(11, bold: false))
                        .foregroundStyle(palette.idleInk.color)
                        .lineLimit(1)
                }
                .frame(maxWidth: .infinity, alignment: .leading)
            }
        }
        .buttonStyle(QuackPressButtonStyle(isStill: isStill))
    }

    // MARK: - Auto-Detected Unpaired Displays

    private var unpairedSection: some View {
        VStack(alignment: .leading, spacing: 10) {
            ForEach(unpairedNearby) { unit in
                QuackBentoCard(role: .butter, padding: 16) {
                    HStack(spacing: 14) {
                        VStack(alignment: .leading, spacing: 4) {
                            Text("NEW DISPLAY · ADD TO \(activeHome.name.uppercased())")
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
                            pairingTarget = withActiveHome(unit)
                        }
                    }
                }
            }
        }
    }

    private func withActiveHome(_ unit: DiscoveredUnit) -> DiscoveredUnit {
        if let explicit = unit.explicitBaseURL {
            return DiscoveredUnit(
                id: unit.id,
                serviceName: unit.serviceName,
                friendlyName: unit.friendlyName,
                explicitBaseURL: explicit,
                preferredHomeGroup: activeHome.id == QuackHome.legacyLinkedHomeId ? .linkedHome : .myHome,
                preferredHomeId: activeHome.id,
                probedInfo: unit.probedInfo
            )
        }
        return DiscoveredUnit(
            id: unit.id,
            serviceName: unit.serviceName,
            friendlyName: unit.friendlyName,
            host: unit.host,
            port: unit.port,
            basePath: unit.basePath,
            protocolVersion: unit.protocolVersion,
            txtHost: unit.txtHost,
            explicitBaseURL: nil,
            preferredHomeGroup: activeHome.id == QuackHome.legacyLinkedHomeId ? .linkedHome : .myHome,
            preferredHomeId: activeHome.id,
            probedInfo: unit.probedInfo
        )
    }

    // MARK: - Paired Display Cards

    private func discoveredTarget(for unit: SavedUnit) -> DiscoveredUnit? {
        if let live = coordinator.discovery.discoveredUnits.first(where: {
            UnitStore.strictlyMatches(unit, discovered: $0)
        }) {
            return withActiveHome(live)
        }
        if let url = coordinator.unitStore.resolveConnectionURL(
            for: unit,
            discovered: coordinator.discovery.discoveredUnits
        ) ?? unit.lastKnownEndpointURL ?? unit.remoteURL {
            return DiscoveredUnit(
                id: unit.id,
                serviceName: unit.bonjourServiceName ?? "",
                friendlyName: unit.friendlyName,
                explicitBaseURL: url,
                preferredHomeId: unit.homeId
            )
        }
        return nil
    }

    private func flockUnitCard(_ unit: SavedUnit) -> some View {
        let isOnline = coordinator.unitStore.isOnline(unit, discovered: coordinator.discovery.discoveredUnits)
        let liveState = coordinator.state(for: unit.id)
        let unitPaletteId = coordinator.effectivePalette(for: unit)
        let unitPalette = QuackTokens.palette(unitPaletteId)
        let expired = coordinator.authExpiredUnitIds.contains(unit.id)
        let hasOverrides = !(liveState?.settings.settings.homeOverrides.isEmpty ?? true)

        return Button {
            if expired, let target = discoveredTarget(for: unit) {
                pairingTarget = target
            } else {
                coordinator.unitStore.activeUnitId = unit.id
            }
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
                                .foregroundStyle(expired ? QuackTokens.Semantic.warn.color : palette.idleInk.color)
                                .lineLimit(1)
                        }

                        Spacer(minLength: 8)

                        HStack(spacing: 6) {
                            if expired {
                                QuackStampBadge(text: "Re-pair", color: palette.butter.color)
                            } else {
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
                            }
                            Image(systemName: "chevron.right")
                                .font(.system(size: 12, weight: .semibold))
                                .foregroundStyle(palette.idleInk.color)
                        }
                    }

                    HStack(spacing: 8) {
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
                            let audit = coordinator.voiceAudit(for: unit)
                            QuackStampBadge(
                                text: focus == .off ? "Day" : focus.displayName,
                                color: focus == .off ? nil : palette.orange.color
                            )

                            if let audit, audit.needsAttention {
                                QuackStampBadge(
                                    text: audit.hasDrift ? "AI Out of Sync" : "AI Login Needed",
                                    color: QuackTokens.Semantic.warn.color
                                )
                            } else if hasOverrides {
                                QuackStampBadge(text: "Custom", color: palette.butter.color)
                            } else if liveState.screensaver.photoCount > 0 {
                                QuackStampBadge(text: "\(liveState.screensaver.photoCount) photos")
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
            if let target = discoveredTarget(for: unit) {
                Button {
                    pairingTarget = target
                } label: {
                    Label("Re-pair Display", systemImage: "arrow.triangle.2.circlepath")
                }
            }

            let otherHomes = coordinator.unitStore.homes.filter { $0.id != unit.homeId }
            if !otherHomes.isEmpty {
                Menu("Move to Home", systemImage: "house") {
                    ForEach(otherHomes) { target in
                        Button(target.name) {
                            Task {
                                await coordinator.moveUnit(unit, toHome: target.id)
                            }
                        }
                    }
                }
            }

            Button(role: .destructive) {
                coordinator.forgetUnit(id: unit.id)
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

    // MARK: - 1-Tap Home Sync Callout & Empty State

    private var homeSyncCallout: some View {
        QuackBentoCard(role: .panelAlt, padding: 14) {
            HStack(spacing: 12) {
                QuackIconBadge(systemImage: "link.badge.plus", tint: palette.butter.color, size: 32)
                VStack(alignment: .leading, spacing: 2) {
                    QuackSectionEyebrow(title: "Sync \(activeHome.name)")
                    Text("\(syncSummary.unlinked.count) display\(syncSummary.unlinked.count == 1 ? "" : "s") not linked yet · sync AI, photos & smart home")
                        .font(QuackFont.caption())
                        .foregroundStyle(palette.idleInk.color)
                }
                Spacer(minLength: 8)
                QuackActionButton(
                    title: isLinkingHomePeers ? "Linking" : "Sync",
                    tone: .butter,
                    compact: true,
                    isDisabled: isLinkingHomePeers
                ) {
                    isLinkingHomePeers = true
                    Task {
                        defer { isLinkingHomePeers = false }
                        _ = await coordinator.autoLinkSameHomePeers(in: activeHome.id, surfaceNotice: true)
                    }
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

                Text("No displays in \(activeHome.name)")
                    .font(QuackFont.title())
                    .foregroundStyle(palette.inkWhite.color)

                Text("Join the same Wi-Fi to pair in one tap, or switch Homes above.")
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
}
