// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import QuackKit
import SwiftUI

/// Home-scoped wrapper for `AccountsSyncTab` so AI, Music/Smart Home, and Family/Backup
/// settings are owned by a `QuackHome` and synced across all displays in that Home.
struct HomeAccountsDetailView: View {
    @Environment(\.quackPalette) private var palette

    @Bindable var coordinator: FlockCoordinator
    let homeId: String
    let section: HomeAccountsSection
    let title: String

    private var home: QuackHome {
        coordinator.unitStore.home(id: homeId) ?? coordinator.activeHome
    }

    private var anchorUnit: SavedUnit? {
        coordinator.primaryOwnerUnit(in: home.id)
    }

    var body: some View {
        ZStack {
            palette.screenBg.color.ignoresSafeArea()

            if let anchorUnit {
                AccountsSyncTab(
                    coordinator: coordinator,
                    unit: anchorUnit,
                    section: section,
                    home: home
                )
            } else {
                HomeEmptyDisplayStateCard(
                    homeName: home.name,
                    subtitle: "Pair a display to set up \(home.name)."
                )
                .padding(18)
            }
        }
        .navigationTitle(title)
        .navigationBarTitleDisplayMode(.inline)
    }
}

/// Home-level shared photo albums view. Albums linked here sync across linked displays in the Home.
struct HomePhotosDetailView: View {
    @Environment(\.quackPalette) private var palette

    @Bindable var coordinator: FlockCoordinator
    let homeId: String

    @State private var isLinking = false

    private var home: QuackHome {
        coordinator.unitStore.home(id: homeId) ?? coordinator.activeHome
    }

    private var anchorUnit: SavedUnit? {
        coordinator.primaryOwnerUnit(in: home.id)
    }

    var body: some View {
        ZStack {
            palette.screenBg.color.ignoresSafeArea()

            if let anchorUnit {
                let summary = coordinator.homeSyncSummary(for: home.id)
                ScrollView {
                    VStack(alignment: .leading, spacing: 14) {
                        QuackCoordinatorNotices(coordinator: coordinator)
                        ScreensaverAlbumsTab(
                            coordinator: coordinator,
                            unit: anchorUnit,
                            embedded: true,
                            showFrameSettings: false
                        )
                        QuackBentoCard(role: .panel, padding: 14) {
                            VStack(alignment: .leading, spacing: 8) {
                                HStack(spacing: 8) {
                                    Image(systemName: "photo.on.rectangle.angled")
                                        .font(.system(size: 13, weight: .bold))
                                        .foregroundStyle(palette.warmAccent.color)
                                    Text("\(home.name) Photos")
                                        .font(QuackFont.headline())
                                        .foregroundStyle(palette.inkWhite.color)
                                    Spacer()
                                    QuackStampBadge(
                                        text: summary.total <= 1
                                            ? "1 Display"
                                            : "\(summary.linked)/\(summary.total) Synced",
                                        color: summary.unlinked.isEmpty ? QuackTokens.Semantic.ok.color : palette.warmAccent.color
                                    )
                                }

                                Text("Albums marked Shared are available to linked displays in \(home.name).")
                                    .font(QuackFont.caption())
                                    .foregroundStyle(palette.idleInk.color)

                                if !summary.unlinked.isEmpty {
                                    QuackActionButton(
                                        title: isLinking ? "Linking Displays..." : "Link & Sync \(home.name)",
                                        systemImage: "link.badge.plus",
                                        tone: .butter,
                                        fullWidth: true,
                                        isDisabled: isLinking
                                    ) {
                                        isLinking = true
                                        Task {
                                            defer { isLinking = false }
                                            _ = await coordinator.autoLinkSameHomePeers(in: home.id, surfaceNotice: true)
                                        }
                                    }
                                }
                            }
                        }
                    }
                    .padding(.horizontal, 18)
                    .padding(.top, 14)
                    .padding(.bottom, 20)
                    .quackReadingColumn()
                }
                .refreshable {
                    await coordinator.refreshUnit(anchorUnit, includeSecondary: true)
                }
            } else {
                HomeEmptyDisplayStateCard(
                    homeName: home.name,
                    subtitle: "Pair a display in \(home.name) to add shared photo albums."
                )
                .padding(18)
            }
        }
        .navigationTitle("Photos & Albums")
        .navigationBarTitleDisplayMode(.inline)
    }
}

/// Home-wide default Theme, Clock Face, and Screensaver editor with automatic fan-out
/// to every display in the Home that follows the Home defaults.
struct HomeDefaultsView: View {
    @Environment(\.quackPalette) private var palette

    @Bindable var coordinator: FlockCoordinator
    let homeId: String

    @State private var isApplying = false
    @State private var draft: HomeDefaults?
    @State private var confirmReset: SavedUnit?

    private var home: QuackHome {
        coordinator.unitStore.home(id: homeId) ?? coordinator.activeHome
    }

    private var homeUnits: [SavedUnit] {
        coordinator.unitStore.units(in: home.id)
    }

    private var defaults: HomeDefaults {
        draft ?? home.defaults
    }

    var body: some View {
        ZStack {
            palette.screenBg.color.ignoresSafeArea()

            ScrollView {
                VStack(alignment: .leading, spacing: 14) {
                    QuackCoordinatorNotices(coordinator: coordinator)
                    QuackBentoCard(role: .panel, padding: 16) {
                        ClockLookPicker(
                            face: Binding(
                                get: { defaults.clockFace },
                                set: { face in updateDefaults { $0.clockFace = face } }
                            ),
                            colors: Binding(
                                get: { defaults.palette },
                                set: { colors in updateDefaults { $0.palette = colors } }
                            )
                        )
                    }

                    // 2. Screensaver Defaults
                    QuackBentoCard(role: .panel, padding: 16) {
                        VStack(alignment: .leading, spacing: 14) {
                            DisclosureGroup {
                                VStack(alignment: .leading, spacing: 14) {
                                    Toggle(isOn: Binding(
                                        get: { defaults.screensaverEnabled },
                                        set: { enabled in updateDefaults { $0.screensaverEnabled = enabled } }
                                    )) {
                                        VStack(alignment: .leading, spacing: 2) {
                                            Text("Show photos")
                                                .font(QuackFont.headline())
                                                .foregroundStyle(palette.inkWhite.color)
                                            Text("Show shared memories when displays are idle")
                                                .font(QuackFont.caption())
                                                .foregroundStyle(palette.idleInk.color)
                                        }
                                    }
                                    .tint(palette.warmAccent.color)

                                    if defaults.screensaverEnabled {
                                        VStack(alignment: .leading, spacing: 8) {
                                            QuackSectionEyebrow(title: "Layout")
                                            let currentStyle = ScreensaverStyle(rawValue: defaults.screensaverStyle) ?? .memories
                                            QuackSegmentedTrack(
                                                items: ScreensaverStyle.allCases.map { QuackSegmentItem(id: $0, label: $0.displayName) },
                                                selection: currentStyle,
                                                tone: .butter,
                                                keyHeight: 38
                                            ) { style in
                                                updateDefaults { $0.screensaverStyle = style.rawValue }
                                            }
                                        }

                                        VStack(alignment: .leading, spacing: 8) {
                                            QuackSectionEyebrow(title: "Start after")
                                            QuackSegmentedTrack(
                                                items: [
                                                    QuackSegmentItem(id: 30, label: "30s"),
                                                    QuackSegmentItem(id: 60, label: "1m"),
                                                    QuackSegmentItem(id: 120, label: "2m"),
                                                    QuackSegmentItem(id: 300, label: "5m"),
                                                    QuackSegmentItem(id: 0, label: "Manual")
                                                ],
                                                selection: nearestChoice(defaults.screensaverIdleSeconds, choices: [0, 30, 60, 120, 300]),
                                                tone: .sky,
                                                keyHeight: 36
                                            ) { secs in
                                                updateDefaults { $0.screensaverIdleSeconds = secs }
                                            }
                                        }

                                        VStack(alignment: .leading, spacing: 8) {
                                            QuackSectionEyebrow(title: "Time per slide")
                                            QuackSegmentedTrack(
                                                items: [
                                                    QuackSegmentItem(id: 10, label: "10s"),
                                                    QuackSegmentItem(id: 18, label: "18s"),
                                                    QuackSegmentItem(id: 30, label: "30s"),
                                                    QuackSegmentItem(id: 60, label: "60s")
                                                ],
                                                selection: nearestChoice(defaults.screensaverSlideSeconds, choices: [10, 18, 30, 60]),
                                                tone: .sky,
                                                keyHeight: 36
                                            ) { secs in
                                                updateDefaults { $0.screensaverSlideSeconds = secs }
                                            }
                                        }

                                        Divider().overlay(palette.ruleTop.color)

                                        Toggle("Show clock", isOn: Binding(
                                            get: { defaults.screensaverShowClock },
                                            set: { val in updateDefaults { $0.screensaverShowClock = val } }
                                        ))
                                        .font(QuackFont.body())
                                        .foregroundStyle(palette.inkWhite.color)
                                        .tint(palette.warmAccent.color)

                                        Toggle("Show captions", isOn: Binding(
                                            get: { defaults.screensaverShowCaption },
                                            set: { val in updateDefaults { $0.screensaverShowCaption = val } }
                                        ))
                                        .font(QuackFont.body())
                                        .foregroundStyle(palette.inkWhite.color)
                                        .tint(palette.warmAccent.color)

                                        Toggle("On this day", isOn: Binding(
                                            get: { defaults.screensaverOnThisDay },
                                            set: { val in updateDefaults { $0.screensaverOnThisDay = val } }
                                        ))
                                        .font(QuackFont.body())
                                        .foregroundStyle(palette.inkWhite.color)
                                        .tint(palette.warmAccent.color)
                                    }
                                }
                                .padding(.top, 12)
                            } label: {
                                QuackDestinationRow(
                                    title: "Photo frame", systemImage: "photo.on.rectangle",
                                    value: frameSummary,
                                    showChevron: false
                                )
                            }
                        }
                    }

                    // 3. Per-Room Override Summary
                    if !homeUnits.isEmpty {
                        QuackBentoCard(role: .panel, padding: 16) {
                            VStack(alignment: .leading, spacing: 12) {
                                HStack {
                                    QuackSectionEyebrow(title: "Displays in \(home.name)")
                                    Spacer()
                                    if let primary = coordinator.primaryOwnerUnit(in: home.id),
                                       let primarySettings = coordinator.state(for: primary.id)?.settings.settings {
                                        Button("Adopt \(primary.friendlyName)") {
                                            let adopted = HomeDefaults.from(settings: primarySettings)
                                            updateDefaults { $0 = adopted }
                                        }
                                        .font(QuackFont.tabular(12, bold: true))
                                        .foregroundStyle(palette.warmAccent.color)
                                    }
                                }

                                ForEach(homeUnits) { unit in
                                    roomOverrideRow(for: unit)
                                    if unit.id != homeUnits.last?.id {
                                        Divider().overlay(palette.ruleTop.color)
                                    }
                                }
                            }
                        }
                    }
                    QuackActionButton(
                        title: homeUnits.isEmpty ? "Save for \(home.name)" : "Apply to following displays",
                        tone: .butter, fullWidth: true, isLoading: isApplying,
                        isDisabled: defaults == home.defaults
                    ) {
                        let proposed = defaults
                        let destination = home.id
                        isApplying = true
                        Task {
                            await coordinator.applyHomeDefaults(proposed, in: destination)
                            draft = nil
                            isApplying = false
                        }
                    }
                    if defaults != home.defaults {
                        Button("Cancel changes") { draft = nil }
                            .frame(maxWidth: .infinity, minHeight: 44)
                    }
                }
                .disabled(isApplying)
                .padding(.horizontal, 18)
                .padding(.top, 14)
                .padding(.bottom, 20)
                .quackReadingColumn()
            }
        }
        .confirmationDialog(
            "Reset \(confirmReset?.friendlyName ?? "display")?",
            isPresented: Binding(get: { confirmReset != nil }, set: { if !$0 { confirmReset = nil } }),
            titleVisibility: .visible, presenting: confirmReset
        ) { unit in
            Button("Use saved defaults", role: .destructive) {
                Task {
                    await coordinator.setRoomOverrides(
                        unit: unit, keys: [.palette, .clockFace, .screensaver], enabled: false
                    )
                }
            }
            Button("Cancel", role: .cancel) {}
        } message: { unit in
            Text("\(unit.friendlyName) will follow the saved clock, palette and photo frame for \(home.name).")
        }
        .navigationTitle("Home Defaults")
        .navigationBarTitleDisplayMode(.inline)
    }

    @ViewBuilder
    private func roomOverrideRow(for unit: SavedUnit) -> some View {
        let settings = coordinator.state(for: unit.id)?.settings.settings
        let customLabels: [String] = {
            guard let settings else { return [] }
            var items: [String] = []
            if !settings.isFollowingHomeLook { items.append("Look") }
            if !settings.isFollowingHomeScreensaver { items.append("Photo frame") }
            return items
        }()

        HStack(spacing: 10) {
            VStack(alignment: .leading, spacing: 2) {
                Text(unit.friendlyName)
                    .font(QuackFont.body().weight(.semibold))
                    .foregroundStyle(palette.inkWhite.color)
                Text(settings == nil ? "Waiting for settings" : customLabels.isEmpty
                    ? "Follows \(home.name)" : "Custom \(customLabels.joined(separator: ", "))")
                    .font(QuackFont.caption())
                    .foregroundStyle(palette.idleInk.color)
            }
            Spacer()
            if settings != nil && customLabels.isEmpty {
                Image(systemName: "checkmark").foregroundStyle(QuackTokens.Semantic.ok.color)
                    .accessibilityHidden(true)
            } else if !customLabels.isEmpty {
                QuackActionButton(title: "Reset", tone: .panel, compact: true) {
                    confirmReset = unit
                }
                .accessibilityLabel("Reset look and photo frame for \(unit.friendlyName)")
            }
        }
    }

    private func updateDefaults(_ mutate: (inout HomeDefaults) -> Void) {
        var next = defaults
        mutate(&next)
        draft = next
    }

    private var frameSummary: String {
        guard defaults.screensaverEnabled else { return "Off" }
        let seconds = defaults.screensaverIdleSeconds
        if seconds == 0 { return "Manual" }
        return seconds.isMultiple(of: 60) ? "After \(seconds / 60) min" : "After \(seconds)s"
    }

    private func nearestChoice(_ value: Int, choices: [Int]) -> Int {
        choices.min(by: { abs($0 - value) < abs($1 - value) }) ?? choices[0]
    }
}

/// Multi-Home management screen: switch active Home, create/rename/delete Homes,
/// move displays between Homes, and trigger Same-Home peer linking.
struct ManageHomesView: View {
    @Environment(\.quackPalette) private var palette
    @Environment(\.quackStill) private var isStill

    @Bindable var coordinator: FlockCoordinator

    @State private var showCreateHomeSheet = false
    @State private var renamingHome: QuackHome?
    @State private var renameDraft = ""
    @State private var deletingHome: QuackHome?
    @State private var isLinking = false

    private var activeHome: QuackHome {
        coordinator.activeHome
    }

    private var activeHomeUnits: [SavedUnit] {
        coordinator.activeHomeUnits
    }

    var body: some View {
        ZStack {
            palette.screenBg.color.ignoresSafeArea()

            List {
                Section("Your Homes") {
                    ForEach(coordinator.unitStore.homes) { home in
                        let units = coordinator.unitStore.units(in: home.id)
                        let summary = coordinator.homeSyncSummary(for: home.id)
                        let isActive = home.id == activeHome.id

                        HStack(spacing: 12) {
                            Button {
                                coordinator.unitStore.activeHomeId = home.id
                            } label: {
                                HStack(spacing: 12) {
                                    Image(systemName: isActive ? "house.fill" : "house")
                                        .foregroundStyle(isActive ? palette.warmAccent.color : palette.idleInk.color)
                                        .frame(width: 22)

                                    VStack(alignment: .leading, spacing: 2) {
                                        Text(home.name)
                                            .foregroundStyle(palette.inkWhite.color)
                                            .font(QuackFont.body().weight(isActive ? .semibold : .regular))
                                        Text(homeSubtitle(unitCount: units.count, summary: summary))
                                            .font(QuackFont.caption())
                                            .foregroundStyle(palette.idleInk.color)
                                    }
                                    Spacer()
                                    if isActive {
                                        QuackStampBadge(text: "Selected", color: QuackTokens.Semantic.ok.color)
                                    }
                                }
                            }
                            .buttonStyle(.plain)

                            Menu {
                                Button("Rename", systemImage: "pencil") {
                                    renameDraft = home.name
                                    renamingHome = home
                                }
                                if coordinator.unitStore.homes.count > 1 {
                                    Button("Delete Home", systemImage: "trash", role: .destructive) {
                                        deletingHome = home
                                    }
                                }
                            } label: {
                                Image(systemName: "ellipsis.circle")
                                    .foregroundStyle(palette.idleInk.color)
                                    .frame(width: 44, height: 44)
                                    .accessibilityLabel("Manage \(home.name)")
                            }
                        }
                    }

                    NavigationLink {
                        HomeDefaultsView(coordinator: coordinator, homeId: activeHome.id)
                    } label: {
                        QuackDestinationRow(title: "Home defaults", systemImage: "slider.horizontal.3",
                                            value: activeHome.defaults.palette.displayName, showChevron: false)
                    }
                }
                .listRowBackground(palette.panel.color)

                Section("Displays in \(activeHome.name)") {
                    if activeHomeUnits.isEmpty {
                        Text("No displays assigned to \(activeHome.name) yet.")
                            .font(QuackFont.caption())
                            .foregroundStyle(palette.idleInk.color)
                    } else {
                        ForEach(activeHomeUnits) { unit in
                            let online = coordinator.unitStore.isOnline(unit, discovered: coordinator.discovery.discoveredUnits)
                            HStack(spacing: 10) {
                                Circle()
                                    .fill(online ? QuackTokens.Semantic.ok.color : palette.idleInk.color.opacity(0.45))
                                    .frame(width: 8, height: 8)
                                VStack(alignment: .leading, spacing: 2) {
                                    Text(unit.friendlyName)
                                        .foregroundStyle(palette.inkWhite.color)
                                    Text(online ? "Online" : "Offline")
                                        .font(QuackFont.caption())
                                        .foregroundStyle(palette.idleInk.color)
                                }
                                Spacer()
                                if coordinator.unitStore.homes.count > 1 {
                                    Menu {
                                        ForEach(coordinator.unitStore.homes.filter { $0.id != activeHome.id }) { target in
                                            Button("Move to \(target.name)", systemImage: "arrow.right.circle") {
                                                Task {
                                                    await coordinator.moveUnit(unit, toHome: target.id)
                                                }
                                            }
                                        }
                                    } label: {
                                        Text("Move")
                                            .font(QuackFont.tabular(12, bold: true))
                                            .foregroundStyle(palette.warmAccent.color)
                                    }
                                }
                            }
                        }
                    }

                    if activeHomeUnits.count >= 2 {
                        let summary = coordinator.homeSyncSummary(for: activeHome.id)
                        Button {
                            isLinking = true
                            Task {
                                defer { isLinking = false }
                                _ = await coordinator.autoLinkSameHomePeers(in: activeHome.id, surfaceNotice: true)
                            }
                        } label: {
                            HStack(spacing: 10) {
                                Image(systemName: "arrow.triangle.2.circlepath")
                                    .foregroundStyle(palette.warmAccent.color)
                                VStack(alignment: .leading, spacing: 2) {
                                    Text(summary.unlinked.isEmpty ? "Check Display Sync" : "Link & Sync Displays in \(activeHome.name)")
                                        .foregroundStyle(palette.inkWhite.color)
                                    Text(summary.unlinked.isEmpty
                                        ? "All \(summary.total) displays share AI, Smart Home & Photos"
                                        : "\(summary.unlinked.count) display\(summary.unlinked.count == 1 ? "" : "s") waiting to connect")
                                        .font(QuackFont.caption())
                                        .foregroundStyle(palette.idleInk.color)
                                }
                                Spacer()
                                if isLinking {
                                    ProgressView().controlSize(.small)
                                }
                            }
                        }
                        .disabled(isLinking)
                    }
                }
                .listRowBackground(palette.panel.color)

                Section {
                    NavigationLink {
                        AddDisplayView(coordinator: coordinator)
                    } label: {
                        QuackDestinationRow(title: "Add a display", systemImage: "plus",
                                            value: activeHome.name, showChevron: false)
                    }
                }
                .listRowBackground(palette.panel.color)

                Section {
                    Button {
                        showCreateHomeSheet = true
                    } label: {
                        Label("Create another home", systemImage: "plus.circle.fill")
                            .foregroundStyle(palette.warmAccent.color)
                    }
                }
                .listRowBackground(palette.panel.color)
            }
            .listStyle(.insetGrouped)
            .scrollContentBackground(.hidden)
            .quackReadingColumn()
        }
        .navigationTitle("Manage Homes")
        .navigationBarTitleDisplayMode(.inline)
        .sheet(isPresented: $showCreateHomeSheet) {
            CreateHomeSheet(coordinator: coordinator) {
                showCreateHomeSheet = false
            }
            .environment(\.quackPalette, palette)
            .environment(\.quackStill, isStill)
        }
        .alert(
            "Rename Home",
            isPresented: Binding(
                get: { renamingHome != nil },
                set: { if !$0 { renamingHome = nil } }
            )
        ) {
            TextField("Home Name", text: $renameDraft)
            Button("Save") {
                if let target = renamingHome {
                    coordinator.unitStore.renameHome(id: target.id, name: renameDraft)
                }
                renamingHome = nil
            }
            Button("Cancel", role: .cancel) {
                renamingHome = nil
            }
        } message: {
            Text("Enter a new name for this Home.")
        }
        .confirmationDialog(
            "Delete \(deletingHome?.name ?? "Home")?",
            isPresented: Binding(
                get: { deletingHome != nil },
                set: { if !$0 { deletingHome = nil } }
            ),
            titleVisibility: .visible
        ) {
            Button("Delete Home", role: .destructive) {
                if let target = deletingHome {
                    Task { _ = await coordinator.deleteHome(id: target.id) }
                }
                deletingHome = nil
            }
            Button("Cancel", role: .cancel) {
                deletingHome = nil
            }
        } message: {
            Text("Displays in this Home will move to another Home and remain paired.")
        }
    }

    private func homeSubtitle(unitCount: Int, summary: (total: Int, linked: Int, unlinked: [SavedUnit])) -> String {
        if unitCount == 0 {
            return "No displays yet"
        }
        if unitCount == 1 {
            return "1 display"
        }
        return "\(unitCount) displays · \(summary.linked)/\(summary.total) synced"
    }
}

/// Modal sheet to create a new `QuackHome` with starter appearance defaults.
struct CreateHomeSheet: View {
    @Environment(\.quackPalette) private var palette

    @Bindable var coordinator: FlockCoordinator
    var switchOnCreate: Bool = true
    let onDismiss: () -> Void

    @State private var name = ""
    @State private var selectedPalette: QuackPaletteID = .citrus
    @State private var selectedClockFace: QuackClockFace = .flip

    var body: some View {
        NavigationStack {
            ZStack {
                palette.screenBg.color.ignoresSafeArea()
                ScrollView {
                    VStack(alignment: .leading, spacing: 16) {
                        QuackSectionEyebrow(title: "Home name")
                        TextField("Home name", text: $name)
                            .padding(12)
                            .background(palette.raisedBg.color, in: RoundedRectangle(cornerRadius: QuackTokens.Radii.control))
                            .foregroundStyle(palette.inkWhite.color)
                        QuackBentoCard(role: .panel, padding: 12) {
                            ClockLookPicker(face: $selectedClockFace, colors: $selectedPalette)
                        }
                        let trimmed = name.trimmingCharacters(in: .whitespacesAndNewlines)
                        Text("New displays in \(trimmed.isEmpty ? "this home" : trimmed) will start with these defaults.")
                            .font(QuackFont.subheadline())
                            .foregroundStyle(palette.idleInk.color)
                        QuackActionButton(
                            title: trimmed.isEmpty ? "Create home" : "Create \(trimmed)",
                            tone: .butter, fullWidth: true, isDisabled: trimmed.isEmpty
                        ) {
                            let created = coordinator.unitStore.createHome(
                                name: trimmed,
                                defaults: HomeDefaults(palette: selectedPalette, clockFace: selectedClockFace)
                            )
                            if switchOnCreate {
                                coordinator.unitStore.activeHomeId = created.id
                            }
                            onDismiss()
                        }
                    }
                    .padding(18)
                }
            }
            .navigationTitle("New Home")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel", action: onDismiss)
                }
            }
        }
        .presentationDetents([.large])
        .presentationCornerRadius(QuackTokens.Radii.screen)
    }
}

private struct HomeEmptyDisplayStateCard: View {
    @Environment(\.quackPalette) private var palette
    let homeName: String
    let subtitle: String

    var body: some View {
        QuackBentoCard(role: .panel, padding: 18) {
            VStack(alignment: .leading, spacing: 8) {
                Label("No Displays in \(homeName)", systemImage: "house")
                    .font(QuackFont.headline())
                    .foregroundStyle(palette.inkWhite.color)
                Text(subtitle)
                    .font(QuackFont.caption())
                    .foregroundStyle(palette.idleInk.color)
            }
        }
    }
}
