// SPDX-License-Identifier: MIT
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
                headerStrip

                if coordinator.authExpiredUnitIds.contains(unit.id) {
                    sessionExpiredBanner
                        .padding(.horizontal, 18)
                        .padding(.top, 10)
                }

                if let notice = coordinator.statusNotice {
                    QuackInlineNotice(message: notice) {
                        coordinator.statusNotice = nil
                    }
                    .padding(.horizontal, 18)
                    .padding(.top, 8)
                }

                if let error = coordinator.errorMessage {
                    QuackInlineNotice(message: error, isError: true) {
                        coordinator.errorMessage = nil
                    }
                    .padding(.horizontal, 18)
                    .padding(.top, 8)
                }

                Group {
                    switch activeTab {
                    case .display:
                        DisplayControlsTab(coordinator: coordinator, unit: currentUnit)
                    case .photos:
                        ScreensaverAlbumsTab(coordinator: coordinator, unit: currentUnit)
                    case .accounts:
                        AccountsSyncTab(coordinator: coordinator, unit: currentUnit)
                    case .history:
                        VersionHistoryTab(coordinator: coordinator, unit: currentUnit)
                    }
                }
                .background(palette.screenBg.color.ignoresSafeArea())
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        }
        .navigationTitle(currentUnit.friendlyName)
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            ToolbarItem(placement: .topBarTrailing) {
                statusPill
            }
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
    }

    private var currentUnit: SavedUnit {
        coordinator.unitStore.savedUnits.first(where: { $0.id == unit.id }) ?? unit
    }

    private var liveState: CompanionStateResponse? {
        coordinator.state(for: unit.id)
    }

    private var headerStrip: some View {
        VStack(spacing: 10) {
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
                Spacer()
            }
            .foregroundStyle(palette.idleInk.color)
            .padding(.horizontal, 18)

            Picker("Section", selection: $activeTab) {
                ForEach(DisplayWorkspaceTab.allCases) { tab in
                    Text(tab.label).tag(tab)
                }
            }
            .pickerStyle(.segmented)
            .padding(.horizontal, 18)
            .padding(.bottom, 10)

            Rectangle()
                .fill(palette.ruleTop.color)
                .frame(height: 1)
        }
        .padding(.top, 4)
        .background(palette.screenBg.color)
    }

    @ViewBuilder
    private var statusPill: some View {
        let focus = liveState?.settings.settings.resolvedFocus ?? .off
        let isInitialLoad = coordinator.isInitialLoading(unitId: unit.id)
        let (label, dotColor): (String, Color) = {
            if isInitialLoad {
                return ("Syncing", palette.butter.color)
            } else if !isOnline {
                return ("Offline", palette.idleInk.color)
            } else if focus != .off {
                return (focus.displayName, palette.orange.color)
            } else {
                return ("Live", QuackTokens.Semantic.ok.color)
            }
        }()

        let content = HStack(spacing: 6) {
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
        .transaction { txn in
            // Prevent jarring text crossfades/jumps on routine settings refreshes.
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
