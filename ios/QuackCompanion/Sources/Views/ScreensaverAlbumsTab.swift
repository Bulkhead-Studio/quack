// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import PhotosUI
import QuackKit
import SwiftUI
import UIKit

struct ScreensaverAlbumsTab: View {
    @Environment(\.quackPalette) private var palette
    @Environment(\.scenePhase) private var scenePhase
    @Environment(\.quackStill) private var isStill

    @Bindable var coordinator: FlockCoordinator
    let unit: SavedUnit
    var embedded: Bool = false
    var showFrameSettings: Bool = true

    @State private var coverIDs: [String: String] = [:]
    @State private var pendingRepair: AlbumSummary?
    @State private var photoNotice: String?
    @State private var repairTask: Task<Void, Never>?
    @State private var showAppleAlbumPicker = false
    @State private var showPhotoPicker = false
    @State private var showSharedLinkSheet = false

    private var state: CompanionStateResponse? {
        coordinator.state(for: unit.id)
    }

    private var saver: ScreensaverStatusSnapshot {
        state?.screensaver ?? ScreensaverStatusSnapshot()
    }

    private var phoneLinks: [LinkedAlbum] {
        coordinator.unitStore.savedUnits.first(where: { $0.id == unit.id })?.linkedAlbums ?? []
    }

    private var home: QuackHome { coordinator.unitStore.home(for: unit) }

    private var previewAlbums: [AlbumSummary] {
        displayedAlbums.filter { album in
            album.photoCount > 0 && (saver.selectedAlbums.isEmpty ? album.enabled : saver.selectedAlbums.contains(album.id))
        }
    }

    private func cover(for album: AlbumSummary) -> String? {
        guard let link = phoneLinks.first(where: { $0.companionAlbumId == album.id }) else { return nil }
        return coverIDs[link.id]
    }

    private var unlinkedAlbums: [AlbumSummary] {
        guard scenePhase == .active, state?.isOwner == true, pendingRepair == nil, repairTask == nil else { return [] }
        let linked = Set(phoneLinks.map(\.companionAlbumId))
        return saver.albums.filter { $0.isCompanionUploaded && $0.enabled && !linked.contains($0.id) }
    }

    private var sharedFlockSlugs: Set<String> {
        Set(state?.family.sharedPhotoAlbums ?? [])
    }

    private var activeSync: SyncProgress? {
        coordinator.activeSyncProgress(for: unit.id)
    }

    private var displayedAlbums: [AlbumSummary] {
        var albums = saver.albums
        if let progress = activeSync,
           !albums.contains(where: { $0.companionSlug == progress.albumSlug || $0.id == "companion_\(progress.albumSlug)" }) {
            albums.insert(
                AlbumSummary(
                    id: "companion_\(progress.albumSlug)",
                    label: progress.albumLabel,
                    kind: "local_folder",
                    enabled: true,
                    priority: 10,
                    photoCount: progress.uploaded,
                    cachedCount: progress.uploaded
                ),
                at: 0
            )
        }
        return albums
    }

    var body: some View {
        Group {
            if embedded {
                contentStack
            } else {
                ScrollView {
                    contentStack
                        .padding(.horizontal, 18)
                        .padding(.top, 14)
                        .padding(.bottom, 20)
                        .quackReadingColumn()
                }
                .refreshable {
                    await coordinator.refreshUnit(unit, includeSecondary: true)
                }
            }
        }
        .task(id: scenePhase == .active ? phoneLinks.map(\.id) : []) {
            coverIDs = [:]
            guard !coordinator.isDemoMode, scenePhase == .active else { return }
            let covers = await PhotoKitSyncBridge.shared.authorizedCovers(for: Set(phoneLinks.map(\.id)))
            guard !Task.isCancelled else { return }
            coverIDs = covers
        }
        .task(id: unlinkedAlbums.map(\.id)) {
            await coordinator.frameUnlinkedAlbums(unit: unit, albums: unlinkedAlbums)
        }
        .onDisappear { repairTask?.cancel() }
        .confirmationDialog("Restore iPhone link?", isPresented: Binding(
            get: { pendingRepair != nil },
            set: { if !$0 { pendingRepair = nil } }
        ), titleVisibility: .visible, presenting: pendingRepair) { album in
            Button("Restore Link") {
                photoNotice = nil
                repairTask = Task {
                    defer { repairTask = nil }
                    await coordinator.repairAlbum(unitId: unit.id, albumId: album.id)
                    photoNotice = coordinator.errorMessage ?? coordinator.statusNotice
                }
            }
            Button("Cancel", role: .cancel) {}
        } message: { album in
            Text("If Photos matches “\(album.label)”, new photos will sync automatically to \(unit.friendlyName) and any displays already sharing it. Existing photos will stay.")
        }
        .sheet(isPresented: $showAppleAlbumPicker) {
            ApplePhotosAlbumPickerSheet(
                isDemoMode: coordinator.isDemoMode,
                destination: unit.friendlyName,
                homeName: home.name,
                canShare: state?.isOwner == true && !coordinator.isDemoMode,
                sharedSlugs: sharedFlockSlugs,
                onSelect: { album, shareWithHome in
                    showAppleAlbumPicker = false
                    Task {
                        await coordinator.linkAndSyncAppleAlbum(
                            unit: unit, albumInfo: album, shareWithHome: shareWithHome
                        )
                    }
                },
                onCancel: { showAppleAlbumPicker = false }
            )
            .environment(\.quackPalette, palette)
        }
        .sheet(isPresented: $showPhotoPicker) {
            NativePhotoPickerSheet { box in
                showPhotoPicker = false
                Task {
                    await coordinator.uploadPickedPhotos(unit: unit, results: box, albumLabel: "Shared from iPhone")
                }
            }
        }
        .sheet(isPresented: $showSharedLinkSheet) {
            AddSharedAlbumLinkSheet(
                destination: unit.friendlyName,
                onSubmit: { label, link in
                    try await coordinator.addSharedAlbum(unit: unit, label: label, urlOrToken: link)
                    showSharedLinkSheet = false
                },
                onCancel: { showSharedLinkSheet = false }
            )
            .environment(\.quackPalette, palette)
        }
    }

    private var contentStack: some View {
        VStack(alignment: .leading, spacing: 14) {
            if saver.photoCount > 0 || showFrameSettings {
                framePreview
            }
            if showFrameSettings {
                frameSettingsCard
            }
            albumsCard
        }
    }

    private var framePreview: some View {
        let layout = ScreensaverStyle(rawValue: saver.style) ?? .memories
        let albums = Array(previewAlbums.prefix(2))
        let split = layout == .diptych || (layout == .memories && albums.count > 1)
        return VStack(spacing: 10) {
            HStack(spacing: 3) {
                ForEach(0..<(split ? 2 : 1), id: \.self) { index in
                    let album = albums.indices.contains(index) ? albums[index] : nil
                    AlbumCover(assetId: album.flatMap { cover(for: $0) }, demoID: coordinator.isDemoMode ? album?.id : nil)
                        .overlay(alignment: .bottomLeading) {
                            if let album {
                                Text(album.label)
                                    .font(QuackFont.headline())
                                    .foregroundStyle(.white)
                                    .lineLimit(2)
                                    .padding(12)
                                    .frame(maxWidth: .infinity, alignment: .leading)
                                    .background(LinearGradient(colors: [.clear, .black.opacity(0.86)],
                                                               startPoint: .top, endPoint: .bottom))
                            }
                        }
                }
            }
            .frame(height: 172)
            .clipShape(RoundedRectangle(cornerRadius: QuackTokens.Radii.plate, style: .continuous))
            .accessibilityElement(children: .ignore)
            .accessibilityLabel("\(layout.displayName) layout for \(unit.friendlyName)")
            .privacySensitive()
            HStack {
                Text("Frame preview · \(unit.friendlyName)")
                    .font(QuackFont.subheadline())
                Spacer()
                Text(layout.displayName)
                    .font(QuackFont.caption())
                    .foregroundStyle(palette.idleInk.color)
            }
            HStack(spacing: 7) {
                if saver.photoCount > 0 || saver.active {
                    QuackActionButton(
                        title: saver.active ? "Stop on \(unit.friendlyName)" : "Show on \(unit.friendlyName)",
                        tone: saver.active ? .panel : .butter, fullWidth: true
                    ) {
                        let command = saver.active ? "screensaver.stop" : "screensaver.start"
                        Task { await coordinator.runScreensaverCommand(unit: unit, tool: command) }
                    }
                }
                if !showFrameSettings {
                    NavigationLink {
                        DisplayLookAndPhotosTab(coordinator: coordinator, unit: unit, frameOnly: true)
                    } label: {
                        Text("Frame settings")
                            .font(QuackFont.keyLabel())
                            .frame(maxWidth: .infinity, minHeight: 48)
                            .background(palette.raisedBg.color, in: RoundedRectangle(cornerRadius: QuackTokens.Radii.control))
                    }
                    .buttonStyle(.plain)
                }
            }
        }
    }

    // MARK: - Frame Style & Timing

    private var frameSettingsCard: some View {
        let currentStyle = ScreensaverStyle(rawValue: saver.style) ?? .memories
        let idleSeconds = state?.settings.settings.screensaverIdleSeconds ?? saver.idleSeconds

        return QuackBentoCard(role: .panel, padding: 16) {
            VStack(alignment: .leading, spacing: 14) {
                Toggle(isOn: Binding(
                    get: { saver.enabled },
                    set: { enabled in
                        Task {
                            await coordinator.patchSettings(unit: unit, args: ["screensaver_enabled": .bool(enabled)])
                        }
                    }
                )) {
                    VStack(alignment: .leading, spacing: 2) {
                        Text("Show photos when idle")
                            .font(QuackFont.headline())
                        Text("Photo frame on \(unit.friendlyName)")
                            .font(QuackFont.caption())
                            .foregroundStyle(palette.idleInk.color)
                    }
                }
                .tint(palette.warmAccent.color)

                VStack(alignment: .leading, spacing: 7) {
                    HStack {
                        QuackSectionEyebrow(title: "Layout")
                        Spacer()
                        Text(styleHint(currentStyle))
                            .font(QuackFont.caption())
                            .foregroundStyle(palette.idleInk.color)
                    }
                    QuackSegmentedTrack(
                        items: ScreensaverStyle.allCases.map { QuackSegmentItem(id: $0, label: $0.displayName) },
                        selection: currentStyle,
                        tone: .sky,
                        keyHeight: 38
                    ) { style in
                        Task {
                            await coordinator.patchSettings(unit: unit, args: ["screensaver_style": .string(style.rawValue)])
                        }
                    }
                }

                VStack(alignment: .leading, spacing: 7) {
                    QuackSectionEyebrow(title: "Time per slide")
                    QuackSegmentedTrack(
                        items: [
                            QuackSegmentItem(id: 10, label: "10s"),
                            QuackSegmentItem(id: 18, label: "18s"),
                            QuackSegmentItem(id: 30, label: "30s"),
                            QuackSegmentItem(id: 60, label: "60s")
                        ],
                        selection: nearestSlideOption(saver.slideSeconds),
                        tone: .butter,
                        keyHeight: 34
                    ) { secs in
                        Task {
                            await coordinator.patchSettings(unit: unit, args: ["screensaver_slide_seconds": .int(secs)])
                        }
                    }
                }

                VStack(alignment: .leading, spacing: 7) {
                    QuackSectionEyebrow(title: "Start after")
                    QuackSegmentedTrack(
                        items: [
                            QuackSegmentItem(id: 30, label: "30s"),
                            QuackSegmentItem(id: 60, label: "1m"),
                            QuackSegmentItem(id: 120, label: "2m"),
                            QuackSegmentItem(id: 300, label: "5m"),
                            QuackSegmentItem(id: 0, label: "Manual")
                        ],
                        selection: nearestIdleOption(idleSeconds),
                        tone: .butter,
                        keyHeight: 34
                    ) { secs in
                        Task {
                            await coordinator.patchSettings(unit: unit, args: ["screensaver_idle_seconds": .int(secs)])
                        }
                    }
                }

                VStack(alignment: .leading, spacing: 7) {
                    QuackSectionEyebrow(title: "Album order")
                    QuackSegmentedTrack(
                        items: [QuackSegmentItem(id: "alternate", label: "Alternate"),
                                QuackSegmentItem(id: "shuffle", label: "Shuffle")],
                        selection: saver.albumMix, tone: .butter
                    ) { order in
                        Task {
                            await coordinator.patchSettings(unit: unit, args: ["screensaver_album_mix": .string(order)])
                        }
                    }
                }

                Divider().overlay(palette.ruleTop.color)

                VStack(spacing: 10) {
                    Toggle("Show clock", isOn: Binding(
                        get: { saver.showClock },
                        set: { val in Task { await coordinator.patchSettings(unit: unit, args: ["screensaver_show_clock": .bool(val)]) } }
                    ))
                    Toggle("Show captions", isOn: Binding(
                        get: { saver.showCaption },
                        set: { val in Task { await coordinator.patchSettings(unit: unit, args: ["screensaver_show_caption": .bool(val)]) } }
                    ))
                    Toggle("On this day", isOn: Binding(
                        get: { saver.onThisDayPriority },
                        set: { val in Task { await coordinator.patchSettings(unit: unit, args: ["screensaver_on_this_day": .bool(val)]) } }
                    ))
                }
                .font(QuackFont.body())
                .tint(palette.warmAccent.color)

                if saver.hiddenCount > 0 {
                    Divider().overlay(palette.ruleTop.color)
                    HStack {
                        Text("\(saver.hiddenCount) hidden photos")
                            .font(QuackFont.caption())
                            .foregroundStyle(palette.idleInk.color)
                        Spacer()
                        QuackActionButton(title: "Restore All", tone: .panel, compact: true) {
                            Task { await coordinator.runScreensaverCommand(unit: unit, tool: "screensaver.restore_hidden") }
                        }
                    }
                }
            }
        }
    }

    // MARK: - Albums & Flock Sharing

    private var albumsCard: some View {
        QuackBentoCard(role: .panel, padding: 16) {
            VStack(alignment: .leading, spacing: 12) {
                HStack(alignment: .firstTextBaseline) {
                    QuackSectionEyebrow(title: "Albums")
                    if saver.photoCount > 0 {
                        Text(albumsCountSummary)
                            .font(QuackFont.caption())
                            .foregroundStyle(palette.idleInk.color)
                    }
                    Spacer()
                    if coordinator.isRepairingAlbums(for: unit.id) {
                        ProgressView()
                        Button("Cancel") { repairTask?.cancel() }
                    } else if !phoneLinks.isEmpty {
                        Button {
                            Task {
                                await coordinator.syncAllLinkedAppleAlbums(unit: unit)
                                photoNotice = coordinator.errorMessage ?? coordinator.statusNotice
                            }
                        } label: {
                            Label("Sync", systemImage: "arrow.triangle.2.circlepath")
                                .font(QuackFont.caption())
                                .foregroundStyle(palette.panelAccent.color)
                        }
                        .buttonStyle(.plain)
                        .disabled(activeSync != nil)
                    } else if saver.albums.contains(where: { !$0.isCompanionUploaded }) {
                        Button("Refresh Display") {
                            Task {
                                let ok = await coordinator.runScreensaverCommand(unit: unit, tool: "screensaver.sync_now")
                                photoNotice = ok ? "Display refresh requested." : "Couldn’t refresh the display."
                            }
                        }
                        .font(QuackFont.caption())
                    }
                }

                if phoneLinks.isEmpty {
                    Text("No iPhone albums linked. Choose Album or restore a previous link.")
                        .font(QuackFont.caption())
                        .foregroundStyle(palette.idleInk.color)
                }
                if let photoNotice {
                    Text(photoNotice)
                        .font(QuackFont.caption())
                        .foregroundStyle(palette.inkWhite.color)
                }

                HStack(spacing: 8) {
                    QuackActionButton(title: "Album", systemImage: "photo.on.rectangle.angled", tone: .butter, fullWidth: true, compact: true) {
                        openAppleAlbumPicker()
                    }
                    QuackActionButton(title: "Photos", systemImage: "plus", tone: .panel, compact: true) {
                        showPhotoPicker = true
                    }
                    QuackActionButton(title: "Link", systemImage: "link", tone: .panel, compact: true) {
                        showSharedLinkSheet = true
                    }
                }

                let albums = displayedAlbums
                if albums.isEmpty {
                    Text("Sync an iPhone album or paste an iCloud / Google Photos link.")
                        .font(QuackFont.subheadline())
                        .foregroundStyle(palette.idleInk.color)
                        .padding(.top, 4)
                } else {
                    VStack(spacing: 0) {
                        ForEach(Array(albums.enumerated()), id: \.element.id) { idx, album in
                            if idx > 0 {
                                Divider().overlay(palette.ruleTop.color).padding(.vertical, 10)
                            }
                            albumRow(album, syncProgress: syncProgress(for: album))
                        }
                    }
                    .padding(.top, 4)
                }
            }
        }
    }

    private func syncProgress(for album: AlbumSummary) -> SyncProgress? {
        guard let progress = activeSync else { return nil }
        if album.companionSlug == progress.albumSlug || album.id == "companion_\(progress.albumSlug)" {
            return progress
        }
        return nil
    }

    private func albumRow(_ album: AlbumSummary, syncProgress: SyncProgress?) -> some View {
        let isSelected = saver.selectedAlbums.isEmpty ? album.enabled : saver.selectedAlbums.contains(album.id)
        let slug = album.companionSlug
        let isFlockShared = slug.map { sharedFlockSlugs.contains($0) } ?? false
        let sourceIcon = album.isCompanionUploaded ? "iphone" : (album.sourceBadge.lowercased().contains("icloud") ? "icloud" : "photo.stack")

        return VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 12) {
                Button {
                    Task { await coordinator.toggleAlbumActive(unit: unit, albumId: album.id) }
                } label: {
                    Image(systemName: isSelected ? "checkmark.square.fill" : "square")
                        .font(.system(size: 20, weight: .semibold))
                        .foregroundStyle(isSelected ? palette.warmAccent.color : palette.idleInk.color)
                }
                .buttonStyle(.plain)
                .disabled(syncProgress != nil)
                .frame(minWidth: 44, minHeight: 44)
                .accessibilityLabel("Include \(album.label) in photo frame")
                .accessibilityValue(isSelected ? "On" : "Off")

                AlbumCover(assetId: cover(for: album), demoID: coordinator.isDemoMode ? album.id : nil)
                    .frame(width: 54, height: 54)
                    .clipShape(RoundedRectangle(cornerRadius: QuackTokens.Radii.control))
                    .privacySensitive()
                    .accessibilityHidden(true)

                VStack(alignment: .leading, spacing: 2) {
                    Text(album.label)
                        .font(QuackFont.body())
                        .foregroundStyle(palette.inkWhite.color)
                        .lineLimit(1)
                    if let error = album.lastError?.trimmingCharacters(in: .whitespacesAndNewlines), !error.isEmpty {
                        Label(error, systemImage: "exclamationmark.triangle")
                            .font(QuackFont.caption())
                            .foregroundStyle(.orange)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                    HStack(spacing: 5) {
                        Image(systemName: sourceIcon)
                            .font(.system(size: 10.5, weight: .semibold))
                            .foregroundStyle(palette.idleInk.color)
                        Text(album.sourceBadge)
                            .font(QuackFont.caption())
                            .foregroundStyle(palette.idleInk.color)
                        Text("·")
                            .foregroundStyle(palette.idleInk.color)
                        if let syncProgress {
                            Text(syncProgress.total > 0 ? "Syncing…" : "Preparing…")
                                .font(QuackFont.caption())
                                .foregroundStyle(palette.warmAccent.color)
                        } else {
                            Text("\(album.photoCount)")
                                .font(QuackFont.tabular(11.5, bold: false))
                                .foregroundStyle(palette.idleInk.color)
                        }
                    }
                }

                Spacer(minLength: 6)

                if let syncProgress {
                    if syncProgress.total > 0 {
                        Text("\(syncProgress.current)/\(syncProgress.total)")
                            .font(QuackFont.tabular(12, bold: true))
                            .foregroundStyle(palette.warmAccent.color)
                    } else {
                        ProgressView()
                            .controlSize(.mini)
                            .tint(palette.warmAccent.color)
                    }
                } else if let slug, state?.isOwner == true {
                    Button {
                        Task { await coordinator.setAlbumSharing(unit: unit, slug: slug, enabled: !isFlockShared) }
                    } label: {
                        QuackStampBadge(
                            text: isFlockShared ? "Shared" : "Local",
                            color: isFlockShared ? QuackTokens.Semantic.ok.color : nil
                        )
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel("Share \(album.label) with \(home.name)")
                    .accessibilityValue(isFlockShared ? "On" : "Off")
                }
            }

            if let state, !coordinator.isDemoMode,
               AlbumRecovery.source(in: state, unitId: unit.id, albumId: album.id) != nil,
               !phoneLinks.contains(where: { $0.companionAlbumId == album.id }) {
                Button {
                    pendingRepair = album
                } label: {
                    Label("Restore iPhone Link", systemImage: "link.badge.plus")
                        .font(QuackFont.caption())
                        .foregroundStyle(palette.panelAccent.color)
                }
                .buttonStyle(.plain)
                .padding(.leading, 32)
                .disabled(activeSync != nil || coordinator.isRepairingAlbums(for: unit.id))
            }

            if let syncProgress {
                ProgressView(value: syncProgress.fractionCompleted)
                    .tint(palette.warmAccent.color)
                    .padding(.leading, 32)
            }
        }
        .contextMenu {
            Button(role: .destructive) {
                Task { await coordinator.removeAlbum(unit: unit, albumId: album.id) }
            } label: {
                Label("Remove Album", systemImage: "trash")
            }
        }
    }

    private var albumsCountSummary: String {
        if saver.onThisDayCount > 0 {
            return "· \(saver.photoCount) photos · \(saver.onThisDayCount) On This Day"
        }
        return "· \(saver.photoCount) photos"
    }

    private func openAppleAlbumPicker() {
        showAppleAlbumPicker = true
    }

    private func nearestSlideOption(_ value: Int) -> Int {
        let options = [10, 18, 30, 60]
        return options.min(by: { abs($0 - value) < abs($1 - value) }) ?? 18
    }

    private func nearestIdleOption(_ value: Int) -> Int {
        if value <= 0 { return 0 }
        let options = [30, 60, 120, 300]
        return options.min(by: { abs($0 - value) < abs($1 - value) }) ?? 120
    }

    private func styleHint(_ style: ScreensaverStyle) -> String {
        switch style {
        case .memories: "Smart portrait pairs"
        case .classic: "1 photo full screen"
        case .diptych: "Always 2 side-by-side"
        }
    }
}

/// Show only covers from an existing local Photos link. A display-owned
/// album without local access gets a neutral symbol instead of a made-up cover.
private struct AlbumCover: View {
    @Environment(\.quackPalette) private var palette
    let assetId: String?
    let demoID: String?
    @State private var image: UIImage?

    var body: some View {
        palette.raisedBg.color
            .overlay {
                if let image {
                    Image(uiImage: image).resizable().scaledToFill()
                } else {
                    Image(systemName: "photo.on.rectangle")
                        .font(.system(size: 22))
                        .foregroundStyle(palette.idleInk.color)
                }
            }
            .clipped()
            .task(id: demoID ?? assetId) {
                image = nil
                if let demoID {
                    image = AlbumGridTile.makeNonSquareDemoCover(for: demoID)
                } else if let assetId {
                    let thumb = await PhotoKitSyncBridge.loadCoverThumbnail(
                        assetId: assetId, pixelSize: 540, allowNetwork: false
                    )
                    guard !Task.isCancelled else { return }
                    image = thumb
                }
            }
    }
}

// MARK: - Native Apple-Photos-Style Album Grid Picker

private struct ApplePhotosAlbumPickerSheet: View {
    @Environment(\.quackPalette) private var palette
    let isDemoMode: Bool
    let destination: String
    let homeName: String
    let canShare: Bool
    let sharedSlugs: Set<String>
    let onSelect: (PhotoAlbumInfo, Bool) -> Void
    let onCancel: () -> Void

    @State private var selection: PhotoAlbumInfo?
    @State private var albums: [PhotoAlbumInfo] = []
    @State private var isLoading = true
    @State private var errorMessage: String?
    @State private var searchText = ""

    private var filteredAlbums: [PhotoAlbumInfo] {
        let query = searchText.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !query.isEmpty else { return albums }
        return albums.filter { $0.title.localizedCaseInsensitiveContains(query) }
    }

    private var categories: [String] {
        var seen = Set<String>()
        return filteredAlbums.compactMap { seen.insert($0.category).inserted ? $0.category : nil }
    }

    private let columns = [
        GridItem(.flexible(), spacing: 12),
        GridItem(.flexible(), spacing: 12)
    ]

    var body: some View {
        NavigationStack {
            ZStack {
                palette.screenBg.color.ignoresSafeArea()
                if isLoading {
                    VStack(spacing: 12) {
                        ProgressView().tint(palette.warmAccent.color)
                        Text("Loading albums…")
                            .font(QuackFont.caption())
                            .foregroundStyle(palette.idleInk.color)
                    }
                } else if let errorMessage {
                    QuackBentoCard(role: .panel) {
                        VStack(spacing: 12) {
                            Text(errorMessage)
                                .font(QuackFont.subheadline())
                                .foregroundStyle(QuackTokens.Semantic.danger.color)
                            QuackActionButton(title: "Open Settings", tone: .butter) {
                                if let url = URL(string: UIApplication.openSettingsURLString) {
                                    UIApplication.shared.open(url)
                                }
                            }
                        }
                    }
                    .padding(18)
                } else {
                    ScrollView {
                        VStack(alignment: .leading, spacing: 18) {
                            HStack(spacing: 10) {
                                Image(systemName: "wifi")
                                    .font(.system(size: 13, weight: .semibold))
                                    .foregroundStyle(palette.panelAccent.color)
                                Text("Choose an album to review before syncing to \(destination).")
                                    .font(QuackFont.caption())
                                    .foregroundStyle(palette.idleInk.color)
                            }
                            .padding(.horizontal, 12)
                            .padding(.vertical, 10)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .background(
                                palette.panelAlt.color,
                                in: RoundedRectangle(cornerRadius: QuackTokens.Radii.track, style: .continuous)
                            )

                            if categories.isEmpty {
                                Text("No photo albums found.")
                                    .font(QuackFont.subheadline())
                                    .foregroundStyle(palette.idleInk.color)
                                    .frame(maxWidth: .infinity, alignment: .center)
                                    .padding(.top, 24)
                            } else {
                                ForEach(categories, id: \.self) { category in
                                    VStack(alignment: .leading, spacing: 10) {
                                        QuackSectionEyebrow(title: category)
                                        LazyVGrid(columns: columns, alignment: .leading, spacing: 14) {
                                            ForEach(filteredAlbums.filter { $0.category == category }) { album in
                                                AlbumGridTile(album: album, isDemoMode: isDemoMode) {
                                                    selection = album
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        .padding(18)
                    }
                }
            }
            .navigationDestination(item: $selection) { album in
                AppleAlbumReview(
                    album: album, destination: destination, homeName: homeName,
                    canShare: canShare, isDemoMode: isDemoMode,
                    alreadyShared: sharedSlugs.contains(LinkedAlbum.makeSlug(label: album.title, identifier: album.id)),
                    onSelect: onSelect
                )
            }
            .navigationTitle("Choose Album")
            .navigationBarTitleDisplayMode(.inline)
            .searchable(text: $searchText, placement: .navigationBarDrawer(displayMode: .always), prompt: "Search albums")
            .toolbar {
                ToolbarItem(placement: .cancellationAction) { Button("Cancel", action: onCancel) }
            }
            .task {
                if isDemoMode {
                    albums = [
                        PhotoAlbumInfo(id: "demo-favs", title: "Favorites", category: "Favorites", assetCount: 184),
                        PhotoAlbumInfo(id: "demo-fam", title: "Family 2026", category: "My Albums", assetCount: 96),
                        PhotoAlbumInfo(id: "demo-trip", title: "Summer Trip", category: "My Albums", assetCount: 52),
                        PhotoAlbumInfo(id: "demo-coast", title: "Mediterranean", category: "Shared Albums", assetCount: 41)
                    ]
                    isLoading = false
                    return
                }
                do {
                    albums = try await PhotoKitSyncBridge.shared.requestAuthorizationAndListAlbums()
                    isLoading = false
                } catch {
                    errorMessage = error.localizedDescription
                    isLoading = false
                }
            }
        }
        .presentationDetents([.large])
        .presentationCornerRadius(QuackTokens.Radii.screen)
    }
}

private struct AppleAlbumReview: View {
    @Environment(\.quackPalette) private var palette
    let album: PhotoAlbumInfo
    let destination: String
    let homeName: String
    let canShare: Bool
    let isDemoMode: Bool
    let alreadyShared: Bool
    let onSelect: (PhotoAlbumInfo, Bool) -> Void
    @State private var shareWithHome = false

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 14) {
                AlbumCover(assetId: album.coverAssetId, demoID: isDemoMode ? album.id : nil)
                    .frame(height: 186)
                    .clipShape(RoundedRectangle(cornerRadius: QuackTokens.Radii.plate))
                    .accessibilityHidden(true)
                    .privacySensitive()
                Text(album.title).font(QuackFont.title())
                Text("Photos are resized and copied without GPS metadata. New photos in this album will sync automatically.")
                    .font(QuackFont.subheadline())
                    .foregroundStyle(palette.idleInk.color)
                QuackBentoCard(role: .panel, padding: 14) {
                    VStack(spacing: 12) {
                        QuackDestinationRow(title: "Destination", systemImage: "display", value: destination, showChevron: false)
                        if alreadyShared {
                            Label("Already shared with \(homeName)", systemImage: "person.2")
                        } else if canShare {
                            Toggle("Share with \(homeName)", isOn: $shareWithHome).tint(palette.warmAccent.color)
                        } else {
                            Text("Only on \(destination)")
                        }
                    }
                }
                QuackActionButton(
                    title: "Sync \(album.assetCount) \(album.assetCount == 1 ? "photo" : "photos") to \(destination)",
                    tone: .butter, fullWidth: true, isDisabled: album.assetCount == 0
                ) {
                    onSelect(album, canShare && !alreadyShared && shareWithHome)
                }
            }
            .padding(18)
        }
        .background(palette.screenBg.color.ignoresSafeArea())
        .navigationTitle("Review album")
        .navigationBarTitleDisplayMode(.inline)
    }
}

private struct AlbumGridTile: View {
    @Environment(\.quackPalette) private var palette
    let album: PhotoAlbumInfo
    let isDemoMode: Bool
    let onTap: () -> Void

    @State private var coverImage: UIImage?

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: QuackTokens.Radii.track, style: .continuous)
        Button(action: onTap) {
            VStack(alignment: .leading, spacing: 6) {
                // Layout-owning 1:1 square: keeping `Image(...).scaledToFill()` strictly inside
                // `.overlay` prevents tall/wide real photos from expanding past the grid column.
                Color.clear
                    .aspectRatio(1, contentMode: .fit)
                    .frame(maxWidth: .infinity)
                    .background(palette.raisedBg.color)
                    .overlay {
                        if let coverImage {
                            Image(uiImage: coverImage)
                                .resizable()
                                .scaledToFill()
                        } else {
                            Image(systemName: album.category == "Favorites" ? "heart.fill" : "photo.on.rectangle")
                                .font(.system(size: 26, weight: .medium))
                                .foregroundStyle(palette.idleInk.color.opacity(0.6))
                        }
                    }
                    .clipped()
                    .clipShape(shape)
                    .overlay(shape.strokeBorder(palette.tileOutline.color, lineWidth: 1))

                Text(album.title)
                    .font(QuackFont.subheadline())
                    .fontWeight(.semibold)
                    .foregroundStyle(palette.inkWhite.color)
                    .lineLimit(1)

                Text("\(album.assetCount) photos")
                    .font(QuackFont.tabular(11.5, bold: false))
                    .foregroundStyle(palette.idleInk.color)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .task(id: album.coverAssetId ?? album.id) {
            guard coverImage == nil else { return }
            if isDemoMode {
                coverImage = Self.makeNonSquareDemoCover(for: album.id)
                return
            }
            guard let coverId = album.coverAssetId else { return }
            coverImage = await PhotoKitSyncBridge.loadCoverThumbnail(assetId: coverId, pixelSize: 360)
        }
    }

    /// Deliberately generates non-square (3:4 portrait and 16:9 landscape) demo covers so Simulator QA
    /// exercises the exact same `scaledToFill` square cropping path as real iPhone Photos.
    fileprivate static func makeNonSquareDemoCover(for id: String) -> UIImage {
        let spec: (size: CGSize, top: UIColor, bottom: UIColor) = switch id {
        case "demo-favs":
            (CGSize(width: 240, height: 360), UIColor(red: 0.85, green: 0.62, blue: 0.34, alpha: 1), UIColor(red: 0.24, green: 0.20, blue: 0.16, alpha: 1))
        case "demo-fam":
            (CGSize(width: 400, height: 225), UIColor(red: 0.28, green: 0.56, blue: 0.68, alpha: 1), UIColor(red: 0.12, green: 0.20, blue: 0.28, alpha: 1))
        case "demo-trip":
            (CGSize(width: 220, height: 390), UIColor(red: 0.36, green: 0.58, blue: 0.42, alpha: 1), UIColor(red: 0.14, green: 0.22, blue: 0.16, alpha: 1))
        default:
            (CGSize(width: 380, height: 240), UIColor(red: 0.72, green: 0.40, blue: 0.30, alpha: 1), UIColor(red: 0.18, green: 0.14, blue: 0.16, alpha: 1))
        }
        let renderer = UIGraphicsImageRenderer(size: spec.size)
        return renderer.image { ctx in
            let colors = [spec.top.cgColor, spec.bottom.cgColor] as CFArray
            if let gradient = CGGradient(colorsSpace: CGColorSpaceCreateDeviceRGB(), colors: colors, locations: [0, 1]) {
                ctx.cgContext.drawLinearGradient(
                    gradient,
                    start: .zero,
                    end: CGPoint(x: spec.size.width, y: spec.size.height),
                    options: []
                )
            }
        }
    }
}

// MARK: - Paste iCloud / Google Photos Shared Album Sheet

private struct AddSharedAlbumLinkSheet: View {
    @Environment(\.quackPalette) private var palette
    let destination: String
    let onSubmit: (String, String) async throws -> Void
    @State private var reviewing = false
    @State private var saving = false
    @State private var failure: String?
    let onCancel: () -> Void

    @State private var label = ""
    @State private var link = ""

    var body: some View {
        NavigationStack {
            ZStack {
                palette.screenBg.color.ignoresSafeArea()
                ScrollView {
                    VStack(alignment: .leading, spacing: 16) {
                        let cleanLabel = label.trimmingCharacters(in: .whitespacesAndNewlines)
                        let cleanLink = link.trimmingCharacters(in: .whitespacesAndNewlines)
                        if reviewing {
                            Text(cleanLabel.isEmpty ? "Shared album" : cleanLabel)
                                .font(QuackFont.title())
                            Text("The display will use the link to import this album. The photo count will be available after sync.")
                                .font(QuackFont.body())
                                .foregroundStyle(palette.idleInk.color)
                        } else {
                            Text("Add photos from a link").font(QuackFont.title())
                            Text("Use a shared album from iCloud or Google Photos.")
                                .font(QuackFont.body())
                                .foregroundStyle(palette.idleInk.color)
                            QuackBentoCard(role: .panel) {
                                VStack(alignment: .leading, spacing: 12) {
                                    QuackSectionEyebrow(title: "Shared link")
                                    TextField("Paste link or iCloud token", text: $link)
                                        .textInputAutocapitalization(.never)
                                        .autocorrectionDisabled()
                                        .privacySensitive()
                                        .keyboardType(.URL)
                                        .padding(12)
                                        .background(palette.trackBg.color, in: RoundedRectangle(cornerRadius: QuackTokens.Radii.control))
                                    TextField("Album name (optional)", text: $label)
                                        .padding(12)
                                        .background(palette.trackBg.color, in: RoundedRectangle(cornerRadius: QuackTokens.Radii.control))
                                }
                            }
                        }
                        QuackDestinationRow(title: "Destination", systemImage: "display", value: destination, showChevron: false)
                        if let failure {
                            QuackInlineNotice(message: failure, isError: true) { self.failure = nil }
                        }
                        if reviewing {
                            QuackActionButton(
                                title: saving ? "Syncing…" : "Sync to \(destination)",
                                tone: .butter, fullWidth: true, isLoading: saving
                            ) {
                                saving = true
                                failure = nil
                                Task {
                                    defer { saving = false }
                                    do { try await onSubmit(cleanLabel, cleanLink) }
                                    catch { failure = error.localizedDescription }
                                }
                            }
                            Button("Edit link") {
                                failure = nil
                                reviewing = false
                            }
                            .frame(maxWidth: .infinity, minHeight: 44)
                        } else {
                            QuackActionButton(title: "Review album", tone: .butter, fullWidth: true, isDisabled: cleanLink.isEmpty) {
                                reviewing = true
                            }
                        }
                    }
                    .padding(18)
                }
            }
            .disabled(saving)
            .interactiveDismissDisabled(saving)
            .navigationTitle(reviewing ? "Review album" : "Shared album")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) { Button("Cancel", action: onCancel).disabled(saving) }
            }
        }
        .presentationDetents([.medium, .large])
        .presentationCornerRadius(QuackTokens.Radii.screen)
    }
}

// MARK: - PHPicker Wrapper

private struct NativePhotoPickerSheet: UIViewControllerRepresentable {
    let onComplete: @MainActor (PickerResultsBox) -> Void

    func makeCoordinator() -> Coordinator { Coordinator(onComplete: onComplete) }

    func makeUIViewController(context: Context) -> PHPickerViewController {
        var config = PHPickerConfiguration(photoLibrary: .shared())
        config.filter = .images
        config.selectionLimit = 0
        let picker = PHPickerViewController(configuration: config)
        picker.delegate = context.coordinator
        return picker
    }

    func updateUIViewController(_ uiViewController: PHPickerViewController, context: Context) {}

    final class Coordinator: NSObject, PHPickerViewControllerDelegate {
        let onComplete: @MainActor (PickerResultsBox) -> Void
        init(onComplete: @escaping @MainActor (PickerResultsBox) -> Void) { self.onComplete = onComplete }
        func picker(_ picker: PHPickerViewController, didFinishPicking results: [PHPickerResult]) {
            let box = PickerResultsBox(results)
            Task { @MainActor in onComplete(box) }
        }
    }
}
