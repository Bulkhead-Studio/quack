// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

import QuackKit
import SwiftUI

struct VersionHistoryTab: View {
    @Environment(\.quackPalette) private var palette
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
        let ordered = eventsSnap.recentEvents.sorted { $0.seq > $1.seq }
        guard selectedCategory != .all else { return ordered }
        return ordered.filter { $0.event.category == selectedCategory }
    }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 14) {
                versionIdentityCard
                recentActivityCard
                flockSyncHistoryCard
            }
            .padding(.horizontal, 18)
            .padding(.vertical, 16)
        }
        .refreshable {
            await coordinator.refreshUnit(unit, includeSecondary: true)
        }
    }

    // MARK: - Current Version & Identity Card

    private var versionIdentityCard: some View {
        let rev = state?.settings.settings.revision ?? 0
        let undoDepth = state?.settings.undoDepth ?? 0

        return QuackBentoCard(role: .panel, padding: 16) {
            VStack(alignment: .leading, spacing: 12) {
                HStack(alignment: .top) {
                    VStack(alignment: .leading, spacing: 3) {
                        QuackSectionEyebrow(title: "Current Version")
                        HStack(alignment: .firstTextBaseline, spacing: 8) {
                            Text("v\(unit.lastKnownVersion ?? "0.1.0")")
                                .font(QuackFont.tabular(26, bold: true))
                            if rev > 0 {
                                QuackStampBadge(text: "rev #\(rev)")
                            }
                        }
                    }

                    Spacer()

                    if undoDepth > 0 {
                        QuackActionButton(title: "Undo", systemImage: "arrow.uturn.backward", tone: .panel, compact: true) {
                            Task { await coordinator.undoSettings(unit: unit) }
                        }
                    }
                }

                Divider().overlay(palette.ruleTop.color)

                infoRow("Unit ID", value: state?.unit.unitId ?? unit.id)
                infoRow("Active Screen", value: (state?.device.activeApp ?? "clock").capitalized)
                infoRow("Access Tier", value: (state?.currentDevice.role.rawValue ?? "member").capitalized)
                if let url = coordinator.unitStore.resolveConnectionURL(for: unit, discovered: coordinator.discovery.discoveredUnits) {
                    infoRow("Endpoint", value: url.host ?? url.absoluteString)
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
                        QuackLiveDot(color: palette.butter.color, size: 7)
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
        return QuackBentoCard(role: .panel, padding: 16) {
            VStack(alignment: .leading, spacing: 12) {
                HStack {
                    QuackSectionEyebrow(title: "Flock Sync Peers")
                    Spacer()
                    if !peers.isEmpty {
                        QuackActionButton(title: "Sync Now", tone: .panel, compact: true) {
                            Task { await coordinator.syncFlockPeers(unit: unit) }
                        }
                    }
                }

                if peers.isEmpty {
                    Text("Not linked to other Quack displays yet. Use Flock Link on the home screen to connect displays on the same Wi-Fi.")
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
                                    text: peer.scope == "same_home" ? "Same Home" : "Linked Home",
                                    color: peer.lastSyncError == nil ? QuackTokens.Semantic.ok.color : QuackTokens.Semantic.danger.color
                                )
                            }

                            HStack(spacing: 8) {
                                Text("\(peer.syncedPhotoCount) photos · \(peer.syncedEventCount) events")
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
