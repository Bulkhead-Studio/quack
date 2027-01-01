// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import QuackKit
import SwiftUI
import UIKit

struct VersionHistoryTab: View {
    @Environment(\.quackPalette) private var palette
    @Environment(\.quackStill) private var isStill
    @Bindable var coordinator: FlockCoordinator
    let unit: SavedUnit

    @State private var selectedCategory: QuackEventCategory = .all

    private var state: CompanionStateResponse? {
        coordinator.state(for: unit.id)
    }

    private var eventsSnap: EventBusSnapshot {
        coordinator.events(for: unit.id)
    }

    private var filteredEvents: [EventEnvelope] {
        let ordered = eventsSnap.recentEvents.sorted {
            $0.timestamp == $1.timestamp ? $0.seq > $1.seq : $0.timestamp > $1.timestamp
        }
        guard selectedCategory != .all else { return ordered }
        return ordered.filter { $0.event.category == selectedCategory }
    }

    var body: some View {
        QuackRoomPage(coordinator: coordinator) {
            flockSyncHistoryCard
        } secondary: {
            recentActivityCard
            QuackBentoCard(role: .panel, padding: 16) {
                VStack(spacing: 12) {
                    DisclosureGroup {
                        versionIdentityCard
                    } label: {
                        Text("Device information")
                            .frame(maxWidth: .infinity, minHeight: 44, alignment: .leading)
                            .contentShape(Rectangle())
                    }
                    if state?.isOwner == true {
                        Divider().overlay(palette.ruleTop.color)
                        NavigationLink {
                            DeviceLogsView(coordinator: coordinator, initialUnit: unit, homeId: unit.homeId)
                        } label: {
                            QuackDestinationRow(title: "Activity Log", systemImage: "waveform.path.ecg")
                        }
                        .buttonStyle(.plain)
                    }
                }
            }
        }
        .refreshable {
            await coordinator.refreshUnit(unit, includeSecondary: true)
        }
        .navigationTitle("Activity & Device")
        .navigationBarTitleDisplayMode(.inline)
    }

    // MARK: - Current Version, Routes & Diagnostics Card

    private var versionIdentityCard: some View {
        let rev = state?.settings.settings.revision ?? 0
        let undoDepth = state?.settings.undoDepth ?? 0
        let activeRoute = coordinator.activeRoute(for: unit)
        let routes = unit.usableRoutes
        let homeName = coordinator.unitStore.home(for: unit).name
        let versionLabel = unit.lastKnownVersion.map { "v\($0)" } ?? "Unknown"

        return QuackBentoCard(role: .panel, padding: 16) {
            VStack(alignment: .leading, spacing: 12) {
                HStack(alignment: .top) {
                    VStack(alignment: .leading, spacing: 3) {
                        QuackSectionEyebrow(title: "Display & Connection")
                        HStack(alignment: .firstTextBaseline, spacing: 8) {
                            Text(versionLabel)
                                .font(QuackFont.tabular(26, bold: true))
                            if rev > 0 {
                                QuackStampBadge(text: "#\(rev)")
                            }
                        }
                    }

                    Spacer()

                    HStack(spacing: 6) {
                        if undoDepth > 0 {
                            QuackActionButton(title: "Undo", systemImage: "arrow.uturn.backward", tone: .panel, compact: true) {
                                Task { await coordinator.undoSettings(unit: unit) }
                            }
                        }
                        QuackActionButton(title: "", systemImage: "doc.on.doc", tone: .panel, compact: true) {
                            UIPasteboard.general.string = coordinator.buildRedactedDiagnostics(for: unit)
                            coordinator.statusNotice = "Diagnostics copied."
                        }
                        .accessibilityLabel("Copy Diagnostics")
                    }
                }

                Divider().overlay(palette.ruleTop.color)

                HStack {
                    Text("Active Route")
                        .font(QuackFont.caption())
                        .foregroundStyle(palette.idleInk.color)
                    Spacer()
                    HStack(spacing: 6) {
                        QuackRouteBadge(route: activeRoute, showLatency: true)
                        Text(activeRoute?.kind.shortLabel ?? "Offline")
                            .font(QuackFont.tabular(12.5, bold: true))
                            .foregroundStyle(palette.inkWhite.color)
                    }
                }

                if !routes.isEmpty {
                    HStack(alignment: .center, spacing: 8) {
                        Text("Routes")
                            .font(QuackFont.caption())
                            .foregroundStyle(palette.idleInk.color)
                        Spacer()
                        HStack(spacing: 6) {
                            ForEach(routes) { route in
                                let isCurrent = activeRoute?.urlString == route.urlString
                                HStack(spacing: 4) {
                                    if route.kind == .tailscale {
                                        QuackBrandIcon(
                                            assetName: "brand-tailscale",
                                            size: 11,
                                            tint: isCurrent ? QuackTokens.Semantic.ok.color : palette.idleInk.color
                                        )
                                    } else {
                                        Image(systemName: route.kind == .lan ? "wifi" : "lock.fill")
                                            .font(.system(size: 10, weight: .semibold))
                                            .foregroundStyle(isCurrent ? QuackTokens.Semantic.ok.color : palette.idleInk.color)
                                    }
                                    Text(route.kind.shortLabel)
                                        .font(QuackFont.tabular(11, bold: isCurrent))
                                        .foregroundStyle(isCurrent ? palette.inkWhite.color : palette.idleInk.color)
                                }
                                .padding(.horizontal, 7)
                                .padding(.vertical, 3.5)
                                .background(palette.trackBg.color, in: RoundedRectangle(cornerRadius: QuackTokens.Radii.stamp, style: .continuous))
                                .overlay(
                                    RoundedRectangle(cornerRadius: QuackTokens.Radii.stamp, style: .continuous)
                                        .strokeBorder(isCurrent ? QuackTokens.Semantic.ok.color.opacity(0.45) : palette.trackBorder.color, lineWidth: 1)
                                )
                            }
                        }
                    }
                }

                infoRow("Home", value: homeName)
                infoRow("Unit ID", value: state?.unit.unitId ?? unit.id)
                infoRow("Screen", value: (state?.device.activeApp ?? "clock").capitalized)
                infoRow("Role", value: (state?.currentDevice.role.rawValue ?? "member").capitalized)
                if let url = activeRoute?.url ?? coordinator.unitStore.resolveConnectionURL(for: unit, discovered: coordinator.discovery.discoveredUnits) {
                    infoRow("Host", value: url.host ?? url.absoluteString)
                }
                if let morningDate = eventsSnap.lastMorningWeatherDate {
                    infoRow("Morning Reveal", value: morningDate)
                }
            }
        }
    }

    private func infoRow(_ label: String, value: String) -> some View {
        HStack {
            Text(label)
                .font(QuackFont.caption())
                .foregroundStyle(palette.idleInk.color)
            Spacer()
            Text(value)
                .font(QuackFont.tabular(12.5, bold: false))
                .foregroundStyle(palette.inkWhite.color)
                .lineLimit(1)
                .truncationMode(.middle)
        }
    }

    // MARK: - Activity & Event History (`events.recent`)

    private var recentActivityCard: some View {
        QuackBentoCard(role: .panel, padding: 16) {
            VStack(alignment: .leading, spacing: 12) {
                HStack {
                    QuackSectionEyebrow(title: "Activity History")
                    Spacer()
                    QuackStampBadge(text: "\(eventsSnap.totalPublished) total")
                }

                QuackSegmentedTrack(
                    items: [
                        QuackSegmentItem(id: QuackEventCategory.all, label: "All"),
                        QuackSegmentItem(id: QuackEventCategory.presence, label: "Presence"),
                        QuackSegmentItem(id: QuackEventCategory.weather, label: "Weather"),
                        QuackSegmentItem(id: QuackEventCategory.focus, label: "Focus")
                    ],
                    selection: selectedCategory,
                    tone: .sky,
                    keyHeight: 34
                ) { cat in
                    selectedCategory = cat
                }

                if let moment = eventsSnap.activeMoment {
                    HStack(spacing: 8) {
                        QuackLiveDot(color: palette.warmAccent.color, size: 7)
                        Text("Active Moment · \(moment.app.capitalized)")
                            .font(QuackFont.caption())
                        Spacer()
                        QuackStampBadge(text: moment.engaged ? "Engaged" : "Silent")
                    }
                    .padding(10)
                    .background(palette.panelAlt.color, in: RoundedRectangle(cornerRadius: QuackTokens.Radii.track, style: .continuous))
                }

                if filteredEvents.isEmpty {
                    Text("No recent events in this category yet.")
                        .font(QuackFont.subheadline())
                        .foregroundStyle(palette.idleInk.color)
                        .padding(.vertical, 4)
                } else {
                    VStack(spacing: 0) {
                        ForEach(Array(filteredEvents.prefix(15).enumerated()), id: \.element.id) { idx, env in
                            if idx > 0 { Divider().overlay(palette.ruleTop.color).padding(.vertical, 8) }
                            HStack(spacing: 10) {
                                Text(Self.timeFormatter.string(from: env.timestamp))
                                    .font(QuackFont.tabular(12, bold: true))
                                    .foregroundStyle(palette.panelAccent.color)
                                    .frame(width: 44, alignment: .leading)

                                Text(env.event.title)
                                    .font(QuackFont.subheadline())
                                    .foregroundStyle(palette.inkWhite.color)
                                    .lineLimit(1)

                                Spacer(minLength: 6)

                                QuackStampBadge(text: env.event.badge)
                            }
                        }
                    }
                }
            }
        }
    }

    // MARK: - Flock Linked Peers & Sync History

    private var flockSyncHistoryCard: some View {
        let peers = state?.family.peers ?? []
        let online = coordinator.unitStore.isOnline(unit, discovered: coordinator.discovery.discoveredUnits)
        let route = coordinator.activeRoute(for: unit)?.kind.shortLabel
        return QuackBentoCard(role: .panel, padding: 16) {
            VStack(alignment: .leading, spacing: 12) {
                HStack {
                    VStack(alignment: .leading, spacing: 4) {
                        Label(unit.friendlyName, systemImage: "display")
                            .font(QuackFont.headline())
                        Text(online ? route.map { "Connected over \($0)" } ?? "Connected" : "Offline")
                            .font(QuackFont.subheadline())
                            .foregroundStyle(online ? QuackTokens.Semantic.ok.color : palette.idleInk.color)
                    }
                    Spacer()
                    if !peers.isEmpty {
                        QuackActionButton(title: "Sync Now", tone: .panel, compact: true) {
                            Task { await coordinator.syncFlockPeers(unit: unit) }
                        }
                    }
                }

                if state == nil {
                    Text("Waiting for sync status.")
                        .font(QuackFont.subheadline())
                        .foregroundStyle(palette.idleInk.color)
                } else if peers.isEmpty {
                    Text("No linked displays. Set up sync in Manage Homes.")
                        .font(QuackFont.subheadline())
                        .foregroundStyle(palette.idleInk.color)
                } else {
                    ForEach(Array(peers.enumerated()), id: \.element.id) { idx, peer in
                        if idx > 0 { Divider().overlay(palette.ruleTop.color) }
                        VStack(alignment: .leading, spacing: 6) {
                            HStack {
                                Text(peer.name).font(QuackFont.headline())
                                Spacer()
                                QuackStampBadge(
                                    text: peer.lastSyncError != nil ? "Check sync"
                                        : peer.lastSyncedAtUnix != nil ? "Synced" : "Waiting",
                                    color: peer.lastSyncError == nil ? QuackTokens.Semantic.ok.color : QuackTokens.Semantic.danger.color
                                )
                            }

                            HStack(spacing: 8) {
                                Text("\(peer.scope == "same_home" ? "Same home" : "Linked home") · \(peer.syncedPhotoCount) photos · \(peer.syncedEventCount) events")
                                    .font(QuackFont.tabular(12, bold: false))
                                    .foregroundStyle(palette.idleInk.color)
                                Spacer()
                                if let syncedUnix = peer.lastSyncedAtUnix {
                                    Text(relativeTime(from: syncedUnix))
                                        .font(QuackFont.caption())
                                        .foregroundStyle(palette.idleInk.color)
                                }
                            }

                            if let err = peer.lastSyncError, !err.isEmpty {
                                Text(err)
                                    .font(QuackFont.caption())
                                    .foregroundStyle(QuackTokens.Semantic.danger.color)
                            }
                        }
                        .contextMenu {
                            if state?.isOwner == true {
                                Button(role: .destructive) {
                                    Task { await coordinator.unlinkPeer(unit: unit, peerId: peer.id) }
                                } label: {
                                    Label("Unlink \(peer.name)", systemImage: "link.badge.minus")
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    private func relativeTime(from unix: UInt64) -> String {
        let date = Date(timeIntervalSince1970: TimeInterval(unix))
        return Self.relativeFormatter.localizedString(for: date, relativeTo: Date())
    }

    private static let timeFormatter: DateFormatter = {
        let f = DateFormatter()
        f.dateFormat = "HH:mm"
        return f
    }()

    private static let relativeFormatter: RelativeDateTimeFormatter = {
        let f = RelativeDateTimeFormatter()
        f.unitsStyle = .abbreviated
        return f
    }()
}
