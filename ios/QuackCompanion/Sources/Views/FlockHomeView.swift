// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import QuackKit
import SwiftUI

private enum HomeQuickRoute: String, Hashable, Identifiable {
    case ai
    case photos
    case sounds
    case defaults
    case manage
    case discover

    var id: String { rawValue }
}

struct FlockHomeView: View {
    @Environment(\.quackPalette) private var palette
    @Environment(\.dynamicTypeSize) private var typeSize
    @Environment(\.quackStill) private var isStill
    @Environment(\.locale) private var locale

    @Bindable var coordinator: FlockCoordinator
    var autoPresentDemoPairing: Bool = false
    var autoPresentDemoSounds: Bool = false
    var onToggleDemoMode: ((Bool) -> Void)? = nil

    @State private var displayToForget: SavedUnit?
    @State private var pairingTarget: DiscoveredUnit?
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

                if activeHomeUnits.count >= 2 && !syncSummary.unlinked.isEmpty {
                    homeSyncCallout
                        .listRowInsets(EdgeInsets(top: 6, leading: 18, bottom: 10, trailing: 18))
                        .listRowBackground(Color.clear)
                        .listRowSeparator(.hidden)
                }

                if !activeHomeUnits.isEmpty {
                    ForEach(activeHomeUnits) { saved in
                        flockUnitCard(saved)
                            .listRowInsets(EdgeInsets(top: 5, leading: 18, bottom: 5, trailing: 18))
                            .listRowBackground(Color.clear)
                            .listRowSeparator(.hidden)
                            .swipeActions(edge: .trailing, allowsFullSwipe: false) {
                                Button(role: .destructive) {
                                    displayToForget = saved
                                } label: {
                                    Label("Forget", systemImage: "trash")
                                }
                                .tint(.red)
                            }
                    }
                }

                if !activeHomeUnits.isEmpty {
                    homeSummaryStrip
                        .listRowInsets(EdgeInsets(top: 12, leading: 18, bottom: 10, trailing: 18))
                        .listRowBackground(Color.clear)
                        .listRowSeparator(.hidden)
                }

                if !unpairedNearby.isEmpty {
                    NearbyDisplays(home: activeHome, units: unpairedNearby) { pairingTarget = $0 }
                        .listRowInsets(EdgeInsets(top: 8, leading: 18, bottom: 10, trailing: 18))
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
            .quackReadingColumn()
            .refreshable {
                if !coordinator.isDemoMode {
                    coordinator.discovery.refresh()
                }
                await coordinator.refreshFlock()
            }
        }
        .toolbar(.hidden, for: .navigationBar)
        .confirmationDialog(
            "Forget \(displayToForget?.friendlyName ?? "display")?",
            isPresented: Binding(
                get: { displayToForget != nil },
                set: { if !$0 { displayToForget = nil } }
            ),
            titleVisibility: .visible, presenting: displayToForget
        ) { unit in
            Button("Forget \(unit.friendlyName)", role: .destructive) {
                coordinator.forgetUnit(id: unit.id)
            }
            Button("Keep display", role: .cancel) {}
        } message: { unit in
            Text("This iPhone will need to pair again to control \(unit.friendlyName).")
        }
        .navigationDestination(item: $quickRoute) { route in
            switch route {
            case .discover:
                AddDisplayView(coordinator: coordinator)
            case .ai:
                HomeAccountsDetailView(
                    coordinator: coordinator,
                    homeId: activeHome.id,
                    section: .ai,
                    title: "Voice & AI"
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
            case .sounds:
                SoundRequestsView(coordinator: coordinator, homeID: activeHome.id)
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
                ManageHomesView(coordinator: coordinator)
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
                quickRoute = nil
                Task { await coordinator.handleUnitPaired(paired) }
            } onCancel: {
                pairingTarget = nil
            }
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
            } else if autoPresentDemoSounds && !didAutoPresentDemo {
                didAutoPresentDemo = true
                quickRoute = .sounds
            } else if autoPresentDemoPairing && !didAutoPresentDemo,
                      let firstUnpaired = unpairedNearby.first {
                didAutoPresentDemo = true
                pairingTarget = pairingDestination(firstUnpaired, in: activeHome)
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
                .fill(palette.warmAccent.color)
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
                                .lineLimit(typeSize.isAccessibilitySize ? nil : 2)
                                .multilineTextAlignment(.leading)
                                .fixedSize(horizontal: false, vertical: true)
                            Image(systemName: "chevron.down")
                                .font(.system(size: 13, weight: .bold))
                                .foregroundStyle(palette.idleInk.color)
                        }
                        .frame(minHeight: 44)
                        .contentShape(Rectangle())
                    }
                    .accessibilityLabel("Switch Home, currently \(activeHome.name)")

                    if coordinator.isDemoMode && !typeSize.isAccessibilitySize {
                        QuackStampBadge(text: "Demo", color: palette.warmAccent.color)
                    }
                }
                Text(coordinator.isDemoMode && typeSize.isAccessibilitySize ? "Demo · " + flockSubtitle : flockSubtitle)
                    .font(QuackFont.caption())
                    .foregroundStyle(palette.idleInk.color)
                    .fixedSize(horizontal: false, vertical: true)
            }

            Spacer()

            Button {
                quickRoute = .discover
            } label: {
                Image(systemName: "plus")
                    .font(.system(size: 17, weight: .semibold))
                    .foregroundStyle(palette.warmAccent.color)
                    .frame(width: 44, height: 44)
                    .modifier(QuackCircularGlassButtonModifier(
                        fallbackBg: palette.raisedBg.color,
                        border: palette.ruleTop.color
                    ))
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityLabel("Add a display")
        }
        .padding(.bottom, 2)
    }

    private var flockSubtitle: String {
        let count = activeHomeUnits.count
        if count > 0 {
            let online = activeHomeUnits.filter { unit in
                !coordinator.authExpiredUnitIds.contains(unit.id) &&
                coordinator.unitStore.isOnline(unit, discovered: coordinator.discovery.discoveredUnits)
            }.count
            return "\(online) of \(count) \(count == 1 ? "display" : "displays") online"
        }
        if !unpairedNearby.isEmpty { return "\(unpairedNearby.count) nearby" }
        return coordinator.discovery.isScanning ? "Scanning…" : "No displays yet"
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
        let soundRooms = coordinator.soundRooms(in: activeHome.id)
        let requests = soundRooms.compactMap { coordinator.state(for: $0.id)?.soundRequestCount }.reduce(0, +)
        let hebrew = locale.prefersHebrewSounds
        let requestsTitle = hebrew ? "בקשות" : "Requests"
        let soundLabel = requests > 0 ? "\(requestsTitle) (\(requests))" : requestsTitle

        return VStack(alignment: .leading, spacing: 8) {
            QuackSectionEyebrow(title: "Shared at home")
            QuackBentoCard(role: .panel, padding: 14) {
                VStack(spacing: 0) {
                    Button { quickRoute = .ai } label: {
                        QuackDestinationRow(
                            title: "Voice & AI", systemImage: "waveform", iconTint: palette.warmAccent.color,
                            value: aiLabel, isWarning: !aiIssues.isEmpty
                        )
                    }
                    Divider().padding(.leading, 36)
                    Button { quickRoute = .photos } label: {
                        QuackDestinationRow(
                            title: "Photos", systemImage: "photo.on.rectangle.angled", iconTint: palette.warmAccent.color,
                            value: photoCount > 0 ? "\(photoCount) shared" : "Albums"
                        )
                    }
                    if !soundRooms.isEmpty {
                        Divider().padding(.leading, 36)
                        Button { quickRoute = .sounds } label: {
                            QuackDestinationRow(
                                title: hebrew ? "צלילים" : "Sounds", systemImage: "speaker.wave.2", iconTint: palette.warmAccent.color,
                                value: soundLabel
                            )
                        }
                        .accessibilityIdentifier("home.sound-requests")
                    }
                    Divider().padding(.leading, 36)
                    Button { quickRoute = .defaults } label: {
                        QuackDestinationRow(
                            title: "Defaults", systemImage: "slider.horizontal.3", iconTint: palette.warmAccent.color,
                            value: activeHome.defaults.palette.displayName
                        )
                    }
                }
                .buttonStyle(.plain)
            }
        }
    }

    // MARK: - Paired Display Cards

    private func discoveredTarget(for unit: SavedUnit) -> DiscoveredUnit? {
        if let live = coordinator.discovery.discoveredUnits.first(where: {
            UnitStore.strictlyMatches(unit, discovered: $0)
        }) {
            return pairingDestination(live, in: activeHome)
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
        let expired = coordinator.authExpiredUnitIds.contains(unit.id)
        let audit = coordinator.voiceAudit(for: unit)
        let summary = unitSummary(
            unit: unit,
            state: liveState,
            audit: audit,
            paletteId: unitPaletteId,
            isOnline: isOnline,
            expired: expired
        )

        let controls = liveState != nil && !expired && (isOnline || coordinator.isDemoMode)
        return QuackBentoCard(role: .panel, padding: 16) {
            if controls {
                RoomVolumeControl(coordinator: coordinator, unit: unit, compact: true) { level, muted in
                    roomHeading(unit, expired: false,
                                detail: summary.isWarning ? summary.text : (muted ? "Muted · \(level)%" : "Volume \(level)%"),
                                warning: summary.isWarning)
                }
            } else {
                roomHeading(unit, expired: expired, detail: summary.text, warning: expired || summary.isWarning)
            }
        }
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
                displayToForget = unit
            } label: {
                Label("Forget Display", systemImage: "trash")
            }
        }
    }

    private func roomHeading(
        _ unit: SavedUnit, expired: Bool, detail: String, warning: Bool
    ) -> some View {
        Button {
            if expired, let target = discoveredTarget(for: unit) {
                pairingTarget = target
            } else {
                coordinator.unitStore.activeUnitId = unit.id
            }
        } label: {
            HStack(spacing: 12) {
                QuackIconBadge(systemImage: warning ? "exclamationmark.triangle" : "display",
                               tint: warning ? QuackTokens.Semantic.warn.color : palette.warmAccent.color)
                VStack(alignment: .leading, spacing: 3) {
                    Text(unit.friendlyName)
                        .font(QuackFont.headline())
                        .foregroundStyle(palette.inkWhite.color)
                    Text(detail)
                        .font(QuackFont.subheadline())
                        .foregroundStyle(warning ? QuackTokens.Semantic.warn.color : palette.idleInk.color)
                }
                .multilineTextAlignment(.leading)
                .fixedSize(horizontal: false, vertical: true)
                Spacer(minLength: 4)
                Image(systemName: "chevron.right")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(palette.idleInk.color)
            }
            .frame(minHeight: 44)
            .contentShape(Rectangle())
        }
        .buttonStyle(QuackPressButtonStyle(isStill: isStill))
        .accessibilityHint(expired ? "Pair this display again" : "Open room controls")
    }

    private func unitSummary(
        unit: SavedUnit,
        state: CompanionStateResponse?,
        audit: DisplayVoiceAudit?,
        paletteId: QuackPaletteID,
        isOnline: Bool,
        expired: Bool
    ) -> (text: String, isWarning: Bool) {
        if expired {
            return ("Session expired · tap to pair", true)
        }
        if !isOnline && !coordinator.isDemoMode {
            return (unit.hasTailscaleRoute ? "Offline · Tailscale saved" : "Offline", false)
        }
        if let audit, audit.needsAttention {
            return (audit.hasDrift ? "AI out of sync" : "AI needs setup", true)
        }
        guard let state else {
            return ("Syncing…", false)
        }
        let focus = state.settings.settings.resolvedFocus
        if focus != .off {
            return (focus.displayName, false)
        }
        let clock = state.settings.settings.resolvedClockFace.displayName
        return ("\(clock) · \(paletteId.displayName)", false)
    }

    // MARK: - 1-Tap Home Sync Callout & Empty State

    private var homeSyncCallout: some View {
        QuackBentoCard(role: .panelAlt, padding: 14) {
            HStack(spacing: 12) {
                QuackIconBadge(systemImage: "link.badge.plus", tint: palette.warmAccent.color, size: 32)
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
                    .fill(palette.warmAccent.color)
                    .frame(width: 44, height: 44)

                Text("No displays in \(activeHome.name)")
                    .font(QuackFont.title())
                    .foregroundStyle(palette.inkWhite.color)

                Text("Keep your display on and connect this iPhone to the same Wi-Fi.")
                    .font(QuackFont.subheadline())
                    .foregroundStyle(palette.idleInk.color)
                    .multilineTextAlignment(.center)

                QuackActionButton(title: "Add a display", systemImage: "plus", tone: .butter, fullWidth: true) {
                    quickRoute = .discover
                }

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

private func pairingDestination(_ unit: DiscoveredUnit, in activeHome: QuackHome) -> DiscoveredUnit {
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

private struct NearbyDisplays: View {
    @Environment(\.quackPalette) private var palette
    let home: QuackHome
    let units: [DiscoveredUnit]
    let select: (DiscoveredUnit) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            QuackSectionEyebrow(title: "Nearby · \(home.name)")
            ForEach(units) { unit in
                QuackBentoCard(role: .panel, padding: 16) {
                    VStack(alignment: .leading, spacing: 14) {
                        HStack(spacing: 12) {
                            QuackIconBadge(systemImage: "display")
                            Text(unit.displayName)
                                .font(QuackFont.title())
                                .fixedSize(horizontal: false, vertical: true)
                            Spacer(minLength: 4)
                            Image(systemName: "wifi").foregroundStyle(palette.panelAccent.color)
                        }
                        Text("Check that this display belongs to \(home.name). You’ll compare codes on both screens.")
                            .font(QuackFont.subheadline())
                            .foregroundStyle(palette.idleInk.color)
                            .fixedSize(horizontal: false, vertical: true)
                        QuackActionButton(title: "Pair with \(unit.displayName)", tone: .butter, fullWidth: true) {
                            select(pairingDestination(unit, in: home))
                        }
                    }
                }
            }
        }
    }
}

struct AddDisplayView: View {
    @Environment(\.quackPalette) private var palette
    @Bindable var coordinator: FlockCoordinator
    @State private var pairingTarget: DiscoveredUnit?
    @State private var remoteTarget: DiscoveredUnit?
    @State private var showQRScanner = false
    @State private var showAddRemote = false

    private var unpairedNearby: [DiscoveredUnit] {
        coordinator.unitStore.unpairedDiscoveredUnits(from: coordinator.discovery.discoveredUnits)
    }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 18) {
                QuackCoordinatorNotices(coordinator: coordinator)
                if unpairedNearby.isEmpty {
                    QuackBentoCard(role: .panel) {
                        VStack(alignment: .leading, spacing: 10) {
                            QuackIconBadge(systemImage: "wifi")
                            Text("Find displays for \(coordinator.activeHome.name)").font(QuackFont.title())
                            Text("Connect to the same Wi-Fi and leave your display on.")
                                .font(QuackFont.body())
                                .foregroundStyle(palette.idleInk.color)
                        }
                    }
                } else {
                    NearbyDisplays(home: coordinator.activeHome, units: unpairedNearby) { pairingTarget = $0 }
                }
                pairingAlternatives
                QuackActionButton(title: "Scan again", systemImage: "arrow.clockwise", tone: .panel, fullWidth: true) {
                    if !coordinator.isDemoMode { coordinator.discovery.refresh() }
                    Task { await coordinator.refreshFlock() }
                }
            }
            .padding(18)
        }
        .background(palette.screenBg.color)
        .navigationTitle("Add a display")
        .navigationBarTitleDisplayMode(.inline)
        .toolbar(.visible, for: .navigationBar)
        .task {
            if !coordinator.isDemoMode { coordinator.discovery.refresh() }
        }
        .sheet(isPresented: $showQRScanner) {
            QRPairingFallbackSheet(coordinator: coordinator) { paired in
                showQRScanner = false
                Task { await coordinator.handleUnitPaired(paired) }
            } onCancel: {
                showQRScanner = false
            }
        }
        .sheet(isPresented: $showAddRemote, onDismiss: {
            pairingTarget = remoteTarget
            remoteTarget = nil
        }) {
            AddRemoteUnitSheet(coordinator: coordinator) { saved in
                showAddRemote = false
                coordinator.unitStore.activeUnitId = saved.id
                Task { _ = await coordinator.autoLinkSameHomePeers(in: saved.homeId, surfaceNotice: false) }
            } onNeedsPairing: { target in
                remoteTarget = target
                showAddRemote = false
            } onDismiss: {
                showAddRemote = false
            }
        }
        .sheet(item: $pairingTarget) { target in
            PairingSheetView(coordinator: coordinator, unit: target) { paired in
                pairingTarget = nil
                Task { await coordinator.handleUnitPaired(paired) }
            } onCancel: {
                pairingTarget = nil
            }
        }
    }

    private var pairingAlternatives: some View {
        QuackBentoCard(role: .panel, padding: 14) {
            VStack(spacing: 0) {
                Button { showQRScanner = true } label: {
                    QuackDestinationRow(title: "Scan pairing QR", systemImage: "qrcode.viewfinder")
                }
                Divider().padding(.leading, 36)
                Button { showAddRemote = true } label: {
                    QuackDestinationRow(title: "Tailscale / Remote", systemImage: "network")
                }
            }
            .buttonStyle(.plain)
        }
    }
}
