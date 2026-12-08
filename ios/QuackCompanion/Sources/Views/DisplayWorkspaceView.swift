// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

import QuackKit
import SwiftUI

enum DisplayWorkspaceTab: String, CaseIterable, Hashable, Identifiable {
    case display
    case photos
    case accounts
    case history

    var id: String { rawValue }

    var label: String {
        switch self {
        case .display: "Display"
        case .photos: "Photos"
        case .accounts: "Accounts"
        case .history: "History"
        }
    }

    var systemImage: String {
        switch self {
        case .display: "dial.medium"
        case .photos: "photo.on.rectangle"
        case .accounts: "person.crop.circle"
        case .history: "clock.arrow.circlepath"
        }
    }

    var selectedSystemImage: String {
        switch self {
        case .display: "dial.medium.fill"
        case .photos: "photo.fill.on.rectangle.fill"
        case .accounts: "person.crop.circle.fill"
        case .history: "clock.arrow.circlepath"
        }
    }
}

struct DisplayWorkspaceView: View {
    @Environment(\.quackPalette) private var palette
    @Environment(\.quackStill) private var isStill

    @Bindable var coordinator: FlockCoordinator
    let unit: SavedUnit
    @State private var activeTab: DisplayWorkspaceTab
    @State private var repairTarget: DiscoveredUnit?

    init(
        coordinator: FlockCoordinator,
        unit: SavedUnit,
        initialTab: DisplayWorkspaceTab = .display
    ) {
        self.coordinator = coordinator
        self.unit = unit
        _activeTab = State(initialValue: initialTab)
    }

    var body: some View {
        ZStack {
            palette.screenBg.color
                .ignoresSafeArea()

            VStack(spacing: 0) {
                topBar

                if coordinator.authExpiredUnitIds.contains(unit.id) {
                    sessionExpiredBanner
                        .padding(.horizontal, 18)
                        .padding(.top, 12)
                }

                if let notice = coordinator.statusNotice {
                    QuackInlineNotice(message: notice) {
                        coordinator.statusNotice = nil
                    }
                    .padding(.horizontal, 18)
                    .padding(.top, 10)
                }

                if let error = coordinator.errorMessage {
                    QuackInlineNotice(message: error, isError: true) {
                        coordinator.errorMessage = nil
                    }
                    .padding(.horizontal, 18)
                    .padding(.top, 10)
                }

                TabView(selection: $activeTab) {
                    DisplayControlsTab(coordinator: coordinator, unit: currentUnit)
                        .background(palette.screenBg.color.ignoresSafeArea())
                        .tag(DisplayWorkspaceTab.display)
                        .tabItem {
                            Label(DisplayWorkspaceTab.display.label, systemImage: DisplayWorkspaceTab.display.systemImage)
                        }

                    ScreensaverAlbumsTab(coordinator: coordinator, unit: currentUnit)
                        .background(palette.screenBg.color.ignoresSafeArea())
                        .tag(DisplayWorkspaceTab.photos)
                        .tabItem {
                            Label(DisplayWorkspaceTab.photos.label, systemImage: DisplayWorkspaceTab.photos.systemImage)
                        }

                    AccountsSyncTab(coordinator: coordinator, unit: currentUnit)
                        .background(palette.screenBg.color.ignoresSafeArea())
                        .tag(DisplayWorkspaceTab.accounts)
                        .tabItem {
                            Label(DisplayWorkspaceTab.accounts.label, systemImage: DisplayWorkspaceTab.accounts.systemImage)
                        }

                    VersionHistoryTab(coordinator: coordinator, unit: currentUnit)
                        .background(palette.screenBg.color.ignoresSafeArea())
                        .tag(DisplayWorkspaceTab.history)
                        .tabItem {
                            Label(DisplayWorkspaceTab.history.label, systemImage: DisplayWorkspaceTab.history.systemImage)
                        }
                }
                .tint(palette.id.isLight ? palette.panelAccent.color : palette.butter.color)
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        }
        .sheet(item: $repairTarget) { target in
            PairingSheetView(coordinator: coordinator, unit: target) { _ in
                repairTarget = nil
                Task { await coordinator.refreshUnit(currentUnit, includeSecondary: true) }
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
    }

    private var currentUnit: SavedUnit {
        coordinator.unitStore.savedUnits.first(where: { $0.id == unit.id }) ?? unit
    }

    private var liveState: CompanionStateResponse? {
        coordinator.state(for: unit.id)
    }

    private var topBar: some View {
        VStack(spacing: 0) {
            HStack(spacing: 12) {
                Button {
                    coordinator.clearMessages()
                    coordinator.unitStore.clearActiveUnit()
                } label: {
                    Image(systemName: "chevron.left")
                        .font(.system(size: 15, weight: .bold))
                        .foregroundStyle(palette.inkWhite.color)
                        .frame(width: 38, height: 38)
                        .background(
                            palette.raisedBg.color,
                            in: RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous)
                        )
                        .overlay(
                            RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous)
                                .strokeBorder(palette.ruleTop.color, lineWidth: 1)
                        )
                }
                .buttonStyle(QuackPressButtonStyle(isStill: isStill))
                .accessibilityLabel("Back to Flock")

                VStack(alignment: .leading, spacing: 1) {
                    Text(currentUnit.friendlyName)
                        .font(QuackFont.title())
                        .tracking(-0.3)
                        .foregroundStyle(palette.inkWhite.color)
                        .lineLimit(1)

                    HStack(spacing: 6) {
                        QuackRouteBadge(route: coordinator.activeRoute(for: currentUnit))
                        if let ver = currentUnit.lastKnownVersion {
                            Text("v\(ver)")
                                .font(QuackFont.tabular(11.5, bold: true))
                        }
                        if let rev = liveState?.settings.settings.revision {
                            Text("· #\(rev)")
                                .font(QuackFont.tabular(11.5, bold: false))
                        } else if !isOnline {
                            Text("· Offline")
                                .font(QuackFont.caption())
                        }
                    }
                    .foregroundStyle(palette.idleInk.color)
                }

                Spacer()

                statusPill
            }
            .padding(.horizontal, 18)
            .padding(.vertical, 10)

            Rectangle()
                .fill(palette.ruleTop.color)
                .frame(height: 1)
        }
        .background(palette.screenBg.color)
    }

    private var statusPill: some View {
        let focus = liveState?.settings.settings.resolvedFocus ?? .off
        let isInitialLoad = coordinator.isInitialLoading(unitId: unit.id)
        let label: String
        let dotColor: Color
        if isInitialLoad {
            label = "Syncing"
            dotColor = palette.butter.color
        } else if !isOnline {
            label = "Offline"
            dotColor = palette.idleInk.color
        } else if focus != .off {
            label = focus.displayName
            dotColor = palette.orange.color
        } else {
            label = "Live"
            dotColor = QuackTokens.Semantic.ok.color
        }

        let shape = RoundedRectangle(cornerRadius: QuackTokens.Radii.stamp, style: .continuous)
        return HStack(spacing: 6) {
            if isInitialLoad {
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
        .frame(minWidth: 56)
        .padding(.horizontal, 9)
        .padding(.vertical, 5)
        .background(palette.trackBg.color, in: shape)
        .overlay(shape.strokeBorder(palette.trackBorder.color, lineWidth: 1))
        .transaction { txn in
            // Prevent jarring text crossfades/jumps on routine settings refreshes.
            txn.animation = nil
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
                            explicitBaseURL: url
                        )
                    }
                }
            }
        }
    }

    private var isOnline: Bool {
        coordinator.unitStore.isOnline(currentUnit, discovered: coordinator.discovery.discoveredUnits)
            || liveState != nil
    }
}
