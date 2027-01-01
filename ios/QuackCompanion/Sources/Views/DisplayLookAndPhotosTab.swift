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
    var frameOnly = false
    @State private var lookDraft: RoomLook?
    @State private var applyingLook = false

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
        QuackRoomPage(coordinator: coordinator, showsPrimary: !frameOnly) {
            lookOverrideCard
        } secondary: {
            screensaverOverrideCard
        }
        .refreshable {
            await coordinator.refreshUnit(unit, includeSecondary: true)
        }
        .navigationTitle(frameOnly ? "Frame settings" : "Look & Photos")
        .navigationBarTitleDisplayMode(.inline)
    }

    // MARK: - Theme & Clock Override Card

    private var lookOverrideCard: some View {
        let original = RoomLook(settings: settings, defaults: home.defaults)
        let look = lookDraft ?? original

        return QuackBentoCard(role: .panel, padding: 16) {
            VStack(alignment: .leading, spacing: 14) {
                ClockLookPicker(
                    face: Binding(
                        get: { look.followsHome ? home.defaults.clockFace : look.face },
                        set: { face in
                            var next = look
                            next.face = face
                            next.followsHome = false
                            lookDraft = next
                        }
                    ),
                    colors: Binding(
                        get: { look.followsHome ? home.defaults.palette : look.colors },
                        set: { colors in
                            var next = look
                            next.colors = colors
                            next.followsHome = false
                            lookDraft = next
                        }
                    )
                )
                Toggle("Follow \(home.name) Look", isOn: Binding(
                    get: { look.followsHome },
                    set: { follow in
                        var next = look
                        next.followsHome = follow
                        if follow {
                            next.colors = home.defaults.palette
                            next.face = home.defaults.clockFace
                        }
                        lookDraft = next
                    }
                ))
                .font(QuackFont.body())
                .frame(minHeight: 44)
                .contentShape(Rectangle())
                .tint(palette.warmAccent.color)

                if look != original {
                    QuackActionButton(
                        title: "Apply to \(unit.friendlyName)", tone: .butter, fullWidth: true,
                        isLoading: applyingLook, isDisabled: state == nil
                    ) {
                        applyingLook = true
                        Task {
                            defer { applyingLook = false }
                            guard let current = state?.settings.settings else { return }
                            let args = look.patch(preserving: current, defaults: home.defaults)
                            if await coordinator.patchSettings(unit: unit, args: args) {
                                lookDraft = nil
                            }
                        }
                    }
                    Button {
                        lookDraft = nil
                    } label: {
                        Text("Cancel changes")
                            .frame(maxWidth: .infinity, minHeight: 44)
                            .contentShape(Rectangle())
                    }
                }
            }
            .disabled(applyingLook || state == nil)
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
                            Text("Follow \(home.name) photo frame")
                                .font(QuackFont.headline())
                                .foregroundStyle(palette.inkWhite.color)
                            Text(followingSaver
                                ? "Uses \(home.name) shared photos & frame timing"
                                : "Custom albums and timing on \(unit.friendlyName)")
                                .font(QuackFont.caption())
                                .foregroundStyle(palette.idleInk.color)
                        }
                    }
                    .frame(minHeight: 44)
                    .contentShape(Rectangle())
                    .tint(palette.warmAccent.color)

                    if followingSaver {
                        let summary = home.defaults.screensaverEnabled
                            ? "\(styleLabel) · \(home.defaults.screensaverSlideSeconds)s pace · \(saver.photoCount) photos"
                            : "Screensaver disabled in \(home.name)"
                        NavigationLink {
                            HomeDefaultsView(coordinator: coordinator, homeId: home.id)
                        } label: {
                            HStack(spacing: 10) {
                                Image(systemName: "photo.on.rectangle.angled")
                                    .font(.system(size: 14, weight: .semibold))
                                    .foregroundStyle(palette.warmAccent.color)
                                VStack(alignment: .leading, spacing: 2) {
                                    Text(summary)
                                        .font(QuackFont.subheadline())
                                        .foregroundStyle(palette.inkWhite.color)
                                    Text("Edit \(home.name) defaults")
                                        .font(QuackFont.caption())
                                        .foregroundStyle(palette.idleInk.color)
                                }
                                Spacer(minLength: 4)
                                Image(systemName: "chevron.forward")
                                    .font(.system(size: 11, weight: .semibold))
                                    .foregroundStyle(palette.idleInk.color)
                            }
                            .multilineTextAlignment(.leading)
                            .padding(12)
                            .background(
                                palette.raisedBg.color,
                                in: RoundedRectangle(cornerRadius: QuackTokens.Radii.track, style: .continuous)
                            )
                            .contentShape(Rectangle())
                        }
                        .buttonStyle(.plain)
                        .accessibilityLabel("Edit \(home.name) defaults")
                        .accessibilityValue(summary)

                        if saver.enabled || home.defaults.screensaverEnabled {
                            HStack(spacing: 8) {
                                QuackActionButton(
                                    title: saver.active ? "Stop on \(unit.friendlyName)" : "Show on \(unit.friendlyName)",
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
