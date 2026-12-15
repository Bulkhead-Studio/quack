// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import QuackKit
import SwiftUI

/// Room-level `Look & Photos` tab inside `DisplayWorkspaceView`.
/// Defaults to following the owning `QuackHome` for Theme/Clock and Screensaver/Photos;
/// toggling `Follow Home` off unlocks custom room-only overrides backed by `home_overrides`.
struct DisplayLookAndPhotosTab: View {
    @Environment(\.quackPalette) private var palette

    @Bindable var coordinator: FlockCoordinator
    let unit: SavedUnit

    private var home: QuackHome {
        coordinator.unitStore.home(for: unit)
    }

    private var state: CompanionStateResponse? {
        coordinator.state(for: unit.id)
    }

    private var settings: DeviceSettingsSnapshot {
        state?.settings.settings ?? DeviceSettingsSnapshot()
    }

    private var saver: ScreensaverStatusSnapshot {
        state?.screensaver ?? ScreensaverStatusSnapshot()
    }

    var body: some View {
        ZStack {
            palette.screenBg.color
                .ignoresSafeArea()

            ScrollView {
                VStack(alignment: .leading, spacing: 14) {
                    QuackCoordinatorNotices(coordinator: coordinator)
                    lookOverrideCard
                    screensaverOverrideCard
                }
                .padding(.horizontal, 18)
                .padding(.top, 14)
                .padding(.bottom, 20)
            }
            .refreshable {
                await coordinator.refreshUnit(unit, includeSecondary: true)
            }
        }
        .navigationTitle("Look & Photos")
        .navigationBarTitleDisplayMode(.inline)
    }

    // MARK: - Theme & Clock Override Card

    private var lookOverrideCard: some View {
        let followingLook = settings.isFollowingHomeLook
        let homePalette = QuackTokens.palette(home.defaults.palette)

        return QuackBentoCard(role: followingLook ? .panel : .cream, padding: 16) {
            VStack(alignment: .leading, spacing: 14) {
                Toggle(isOn: Binding(
                    get: { followingLook },
                    set: { follow in
                        Task {
                            await coordinator.setRoomOverrides(
                                unit: unit,
                                keys: [.palette, .clockFace],
                                enabled: !follow
                            )
                        }
                    }
                )) {
                    VStack(alignment: .leading, spacing: 2) {
                        Text("Follow \(home.name) Look")
                            .font(QuackFont.headline())
                            .foregroundStyle(followingLook ? palette.inkWhite.color : palette.creamInk.color)
                        Text(followingLook
                            ? "Uses \(home.name) default theme & clock face"
                            : "Custom theme & clock just for \(unit.friendlyName)")
                            .font(QuackFont.caption())
                            .foregroundStyle(followingLook ? palette.idleInk.color : palette.creamInk.color.opacity(0.75))
                    }
                }
                .tint(palette.butter.color)

                if followingLook {
                    HStack(spacing: 10) {
                        HStack(spacing: 2) {
                            homePalette.cream.color
                            homePalette.butter.color
                            homePalette.sky.color
                        }
                        .frame(width: 28, height: 12)
                        .clipShape(RoundedRectangle(cornerRadius: 3, style: .continuous))
                        .overlay(
                            RoundedRectangle(cornerRadius: 3, style: .continuous)
                                .strokeBorder(palette.ruleTop.color, lineWidth: 0.75)
                        )

                        Text("\(home.defaults.palette.displayName) · \(home.defaults.clockFace.displayName)")
                            .font(QuackFont.subheadline())
                            .foregroundStyle(palette.inkWhite.color)

                        Spacer()
                    }
                    .padding(12)
                    .background(
                        palette.raisedBg.color,
                        in: RoundedRectangle(cornerRadius: QuackTokens.Radii.track, style: .continuous)
                    )
                } else {
                    VStack(alignment: .leading, spacing: 10) {
                        HStack {
                            Text("CLOCK FACE")
                                .font(QuackFont.eyebrow())
                                .tracking(0.9)
                                .foregroundStyle(palette.creamInk.color.opacity(0.78))
                            Spacer()
                            Text(settings.resolvedClockFace.displayName)
                                .font(QuackFont.caption())
                                .foregroundStyle(palette.creamInk.color.opacity(0.72))
                        }

                        QuackSegmentedTrack(
                            items: QuackClockFace.allCases.map { QuackSegmentItem(id: $0, label: $0.displayName) },
                            selection: settings.resolvedClockFace,
                            tone: .sky,
                            keyHeight: 40
                        ) { face in
                            Task {
                                await coordinator.patchSettings(unit: unit, args: ["clock_face": .string(face.rawValue)])
                            }
                        }
                    }

                    VStack(alignment: .leading, spacing: 8) {
                        Text("PALETTE")
                            .font(QuackFont.eyebrow())
                            .tracking(0.9)
                            .foregroundStyle(palette.creamInk.color.opacity(0.78))

                        QuackSegmentedTrack(
                            items: [
                                QuackSegmentItem(id: QuackPaletteID.citrus, label: "Citrus", swatch: QuackTokens.citrus.orange.color),
                                QuackSegmentItem(id: QuackPaletteID.alabaster, label: "Alabaster", swatch: QuackTokens.alabaster.cream.color),
                                QuackSegmentItem(id: QuackPaletteID.lagoon, label: "Lagoon", swatch: QuackTokens.lagoon.sky.color)
                            ],
                            selection: settings.resolvedDayPalette,
                            tone: .butter,
                            keyHeight: 40
                        ) { pal in
                            Task {
                                await coordinator.patchSettings(unit: unit, args: ["palette": .string(pal.rawValue)])
                            }
                        }
                    }
                }
            }
        }
    }

    // MARK: - Screensaver & Photos Override Card

    private var screensaverOverrideCard: some View {
        let followingSaver = settings.isFollowingHomeScreensaver
        let styleLabel = ScreensaverStyle(rawValue: home.defaults.screensaverStyle)?.displayName ?? "Auto"

        return VStack(alignment: .leading, spacing: 14) {
            QuackBentoCard(role: .panel, padding: 16) {
                VStack(alignment: .leading, spacing: 12) {
                    Toggle(isOn: Binding(
                        get: { followingSaver },
                        set: { follow in
                            Task {
                                await coordinator.setRoomOverrides(
                                    unit: unit,
                                    keys: [.screensaver],
                                    enabled: !follow
                                )
                            }
                        }
                    )) {
                        VStack(alignment: .leading, spacing: 2) {
                            Text("Follow \(home.name) Screensaver")
                                .font(QuackFont.headline())
                                .foregroundStyle(palette.inkWhite.color)
                            Text(followingSaver
                                ? "Uses \(home.name) shared photos & frame timing"
                                : "Custom albums & screensaver timing on \(unit.friendlyName)")
                                .font(QuackFont.caption())
                                .foregroundStyle(palette.idleInk.color)
                        }
                    }
                    .tint(palette.butter.color)

                    if followingSaver {
                        HStack(spacing: 10) {
                            Image(systemName: "photo.on.rectangle.angled")
                                .font(.system(size: 14, weight: .semibold))
                                .foregroundStyle(palette.butter.color)
                            VStack(alignment: .leading, spacing: 2) {
                                Text(home.defaults.screensaverEnabled
                                    ? "\(styleLabel) · \(home.defaults.screensaverSlideSeconds)s pace · \(saver.photoCount) photos"
                                    : "Screensaver disabled in \(home.name)")
                                    .font(QuackFont.subheadline())
                                    .foregroundStyle(palette.inkWhite.color)
                                Text("Edit shared albums in Settings → Photos & Albums")
                                    .font(QuackFont.caption())
                                    .foregroundStyle(palette.idleInk.color)
                            }
                            Spacer()
                        }
                        .padding(12)
                        .background(
                            palette.raisedBg.color,
                            in: RoundedRectangle(cornerRadius: QuackTokens.Radii.track, style: .continuous)
                        )

                        if saver.enabled || home.defaults.screensaverEnabled {
                            HStack(spacing: 8) {
                                QuackActionButton(
                                    title: saver.active ? "Stop Frame" : "Start Frame",
                                    systemImage: saver.active ? "stop.fill" : "play.fill",
                                    tone: saver.active ? .panel : .butter,
                                    fullWidth: true,
                                    compact: true
                                ) {
                                    Task {
                                        await coordinator.runScreensaverCommand(
                                            unit: unit,
                                            tool: saver.active ? "screensaver.stop" : "screensaver.start"
                                        )
                                    }
                                }
                                if saver.active {
                                    QuackActionButton(
                                        title: "Next",
                                        systemImage: "forward.fill",
                                        tone: .panel,
                                        compact: true
                                    ) {
                                        Task {
                                            await coordinator.runScreensaverCommand(unit: unit, tool: "screensaver.next")
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            if !followingSaver {
                ScreensaverAlbumsTab(
                    coordinator: coordinator,
                    unit: unit,
                    embedded: true,
                    showFrameSettings: true
                )
            }
        }
    }
}
