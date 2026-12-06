// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

import PhotosUI
import QuackKit
import SwiftUI
import UIKit

struct ScreensaverAlbumsTab: View {
    @Environment(\.quackPalette) private var palette
    @Environment(\.quackStill) private var isStill

    @Bindable var coordinator: FlockCoordinator
    let unit: SavedUnit

    @State private var showAppleAlbumPicker = false
    @State private var showPhotoPicker = false
    @State private var showSharedLinkSheet = false
    @State private var availableAppleAlbums: [PhotoAlbumInfo] = []
    @State private var isLoadingAppleAlbums = false
    @State private var appleAlbumError: String?

    private var state: CompanionStateResponse? {
        coordinator.state(for: unit.id)
    }

    private var saver: ScreensaverStatusSnapshot {
        state?.screensaver ?? ScreensaverStatusSnapshot()
    }

    private var sharedFlockSlugs: Set<String> {
        Set(state?.family.sharedPhotoAlbums ?? [])
    }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 14) {
                photoFrameHero

                if let progress = coordinator.activeSyncProgress {
                    syncProgressCard(progress)
                }

                frameSettingsCard

                albumsCard
            }
            .padding(.horizontal, 18)
            .padding(.vertical, 16)
        }
        .refreshable {
            await coordinator.refreshUnit(unit, includeSecondary: true)
        }
        .sheet(isPresented: $showAppleAlbumPicker) {
            ApplePhotosAlbumPickerSheet(
                albums: availableAppleAlbums,
                isLoading: isLoadingAppleAlbums,
                errorMessage: appleAlbumError,
                onSelect: { album in
                    showAppleAlbumPicker = false
                    Task { await coordinator.linkAndSyncAppleAlbum(unit: unit, albumInfo: album) }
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
                onSubmit: { label, link in
                    Task {
                        let ok = await coordinator.addSharedAlbum(unit: unit, label: label, urlOrToken: link)
                        if ok { showSharedLinkSheet = false }
                    }
                },
                onCancel: { showSharedLinkSheet = false }
            )
            .environment(\.quackPalette, palette)
        }
    }

    // MARK: - Live Photo Frame Hero (68% Smooth Bottom Scrim)

    private var photoFrameHero: some View {
        let shape = RoundedRectangle(cornerRadius: QuackTokens.Radii.card, style: .continuous)
        return ZStack(alignment: .bottomLeading) {
            photoBackdrop
                .frame(height: 214)
                .frame(maxWidth: .infinity)
                .clipped()

            LinearGradient(
                stops: QuackTokens.photoBottomScrimStops,
                startPoint: .top,
                endPoint: .bottom
            )

            VStack(alignment: .leading, spacing: 10) {
                HStack {
                    VStack(alignment: .leading, spacing: 2) {
                        Text(heroEyebrow)
                            .font(QuackFont.eyebrow())
                            .tracking(0.9)
                            .foregroundStyle(Color.white.opacity(0.76))

                        Text(heroTitle)
                            .font(QuackFont.title())
                            .foregroundStyle(Color.white)
                            .lineLimit(2)
                            .fixedSize(horizontal: false, vertical: true)

                        Text(heroSubtitle)
                            .font(QuackFont.caption())
                            .foregroundStyle(Color.white.opacity(0.78))
                            .lineLimit(2)
                    }

                    Spacer(minLength: 8)

                    QuackStampBadge(
                        text: saver.active ? (saver.paused ? "Paused" : "Active") : (saver.enabled ? "Ready" : "Off"),
                        color: saver.active ? QuackTokens.Semantic.ok.color : nil
                    )
                }

                HStack(spacing: 8) {
                    if saver.active {
                        QuackActionButton(
                            title: saver.paused ? "Resume" : "Pause",
                            systemImage: saver.paused ? "play.fill" : "pause.fill",
                            tone: .butter,
                            compact: true
                        ) {
                            Task {
                                await coordinator.runScreensaverCommand(
                                    unit: unit,
                                    tool: "screensaver.pause",
                                    args: ["paused": .bool(!saver.paused)]
                                )
                            }
                        }

                        QuackActionButton(title: "", systemImage: "chevron.left", tone: .dark, compact: true) {
                            Task { await coordinator.runScreensaverCommand(unit: unit, tool: "screensaver.prev") }
                        }
                        .accessibilityLabel("Previous photo")

                        QuackActionButton(title: "", systemImage: "chevron.right", tone: .dark, compact: true) {
                            Task { await coordinator.runScreensaverCommand(unit: unit, tool: "screensaver.next") }
                        }
                        .accessibilityLabel("Next photo")

                        Spacer()

                        QuackActionButton(title: "Stop", tone: .dark, compact: true) {
                            Task { await coordinator.runScreensaverCommand(unit: unit, tool: "screensaver.stop") }
                        }
                    } else {
                        QuackActionButton(title: "Show Frame Now", systemImage: "play.fill", tone: .butter, compact: true) {
                            Task { await coordinator.runScreensaverCommand(unit: unit, tool: "screensaver.start") }
                        }
                        Spacer()
                    }
                }
            }
            .padding(16)
        }
        .frame(height: 214)
        .clipShape(shape)
        .overlay(shape.strokeBorder(palette.tileOutline.color, lineWidth: 1))
    }

    @ViewBuilder
    private var photoBackdrop: some View {
        if let data = coordinator.thumbDataByUnitId[unit.id], let uiImage = UIImage(data: data) {
            Image(uiImage: uiImage)
                .resizable()
                .scaledToFill()
                .opacity(palette.id == .night ? 0.42 : 1.0)
        } else {
            ZStack {
                LinearGradient(
                    colors: [
                        Color(red: 0.25, green: 0.34, blue: 0.42),
                        Color(red: 0.16, green: 0.20, blue: 0.25),
                        Color(red: 0.09, green: 0.08, blue: 0.07)
                    ],
                    startPoint: .topLeading,
                    endPoint: .bottomTrailing
                )
                Circle()
                    .fill(palette.butter.color.opacity(palette.id == .night ? 0.14 : 0.36))
                    .frame(width: 190, height: 190)
                    .blur(radius: 44)
                    .offset(x: -85, y: -42)
                Circle()
                    .fill(palette.sky.color.opacity(palette.id == .night ? 0.12 : 0.30))
                    .frame(width: 210, height: 210)
                    .blur(radius: 50)
                    .offset(x: 95, y: -24)
            }
        }
    }

    private var heroEyebrow: String {
        let styleName = (ScreensaverStyle(rawValue: saver.style)?.displayName ?? saver.style).uppercased()
        return saver.active ? "NOW SHOWING · \(styleName)" : "PHOTO FRAME · \(styleName)"
    }

    private var heroTitle: String {
        if let caption = saver.currentSlide?.primary?.caption, !caption.isEmpty {
            return caption
        }
        if let albumLabel = saver.currentSlide?.primary?.albumLabel, !albumLabel.isEmpty {
            return albumLabel
        }
        return saver.photoCount > 0 ? "Family Memories" : "Add an album to start"
    }

    private var heroSubtitle: String {
        var parts = ["\(saver.photoCount) photos"]
        if saver.onThisDayCount > 0 {
            parts.append("\(saver.onThisDayCount) On This Day")
        }
        if let loc = saver.currentSlide?.primary?.locationLabel, !loc.isEmpty {
            parts.append(loc)
        }
        return parts.joined(separator: " · ")
    }

    // MARK: - Sync Progress Card

    private func syncProgressCard(_ progress: SyncProgress) -> some View {
        QuackBentoCard(role: .raised, padding: 14) {
            VStack(alignment: .leading, spacing: 8) {
                HStack {
                    Text(progress.message ?? "Syncing \(progress.albumLabel)…")
                        .font(QuackFont.caption())
                    Spacer()
                    if progress.total > 0 {
                        Text("\(progress.current)/\(progress.total)")
                            .font(QuackFont.tabular(11.5, bold: true))
                            .foregroundStyle(palette.butter.color)
                    }
                }
                ProgressView(value: progress.fractionCompleted)
                    .tint(palette.butter.color)
            }
        }
    }

    // MARK: - Frame Style & Timing

    private var frameSettingsCard: some View {
        QuackBentoCard(role: .panel, padding: 16) {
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
                        Text("Ambient Photo Frame")
                            .font(QuackFont.headline())
                        Text("Starts automatically when display is idle")
                            .font(QuackFont.caption())
                            .foregroundStyle(palette.idleInk.color)
                    }
                }
                .tint(palette.butter.color)

                VStack(alignment: .leading, spacing: 7) {
                    QuackSectionEyebrow(title: "Presentation Style")
                    QuackSegmentedTrack(
                        items: ScreensaverStyle.allCases.map { QuackSegmentItem(id: $0, label: $0.displayName) },
                        selection: ScreensaverStyle(rawValue: saver.style) ?? .memories,
                        tone: .sky,
                        keyHeight: 38
                    ) { style in
                        Task {
                            await coordinator.patchSettings(unit: unit, args: ["screensaver_style": .string(style.rawValue)])
                        }
                    }
                }

                VStack(alignment: .leading, spacing: 7) {
                    QuackSectionEyebrow(title: "Slide Pace")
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

                Divider().overlay(palette.ruleTop.color)

                VStack(spacing: 10) {
                    Toggle("Show Clock Whisper", isOn: Binding(
                        get: { saver.showClock },
                        set: { val in Task { await coordinator.patchSettings(unit: unit, args: ["screensaver_show_clock": .bool(val)]) } }
                    ))
                    Toggle("Show Caption & Place", isOn: Binding(
                        get: { saver.showCaption },
                        set: { val in Task { await coordinator.patchSettings(unit: unit, args: ["screensaver_show_caption": .bool(val)]) } }
                    ))
                    Toggle("Prioritize “On This Day”", isOn: Binding(
                        get: { saver.onThisDayPriority },
                        set: { val in Task { await coordinator.patchSettings(unit: unit, args: ["screensaver_on_this_day": .bool(val)]) } }
                    ))
                }
                .font(QuackFont.body())
                .tint(palette.butter.color)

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
                HStack {
                    QuackSectionEyebrow(title: "Shared Albums")
                    Spacer()
                    Button {
                        Task { await coordinator.syncAllLinkedAppleAlbums(unit: unit) }
                    } label: {
                        Label("Sync", systemImage: "arrow.triangle.2.circlepath")
                            .font(QuackFont.caption())
                            .foregroundStyle(palette.panelAccent.color)
                    }
                    .buttonStyle(.plain)
                }

                HStack(spacing: 8) {
                    QuackActionButton(title: "iPhone Album", systemImage: "photo.on.rectangle.angled", tone: .butter, fullWidth: true, compact: true) {
                        openAppleAlbumPicker()
                    }
                    QuackActionButton(title: "Pick Photos", systemImage: "plus", tone: .panel, compact: true) {
                        showPhotoPicker = true
                    }
                    QuackActionButton(title: "Link", systemImage: "link", tone: .panel, compact: true) {
                        showSharedLinkSheet = true
                    }
                }

                if saver.albums.isEmpty {
                    Text("No albums linked yet. Sync an Apple Photos album directly from your iPhone or paste an iCloud / Google Photos shared link.")
                        .font(QuackFont.subheadline())
                        .foregroundStyle(palette.idleInk.color)
                        .padding(.top, 4)
                } else {
                    VStack(spacing: 0) {
                        ForEach(Array(saver.albums.enumerated()), id: \.element.id) { idx, album in
                            if idx > 0 {
                                Divider().overlay(palette.ruleTop.color).padding(.vertical, 10)
                            }
                            albumRow(album)
                        }
                    }
                    .padding(.top, 4)
                }
            }
        }
    }

    private func albumRow(_ album: AlbumSummary) -> some View {
        let isSelected = saver.selectedAlbums.isEmpty ? album.enabled : saver.selectedAlbums.contains(album.id)
        let slug = album.companionSlug
        let isFlockShared = slug.map { sharedFlockSlugs.contains($0) } ?? false

        return HStack(spacing: 12) {
            Button {
                Task { await coordinator.toggleAlbumActive(unit: unit, albumId: album.id) }
            } label: {
                Image(systemName: isSelected ? "checkmark.square.fill" : "square")
                    .font(.system(size: 20, weight: .semibold))
                    .foregroundStyle(isSelected ? palette.butter.color : palette.idleInk.color)
            }
            .buttonStyle(.plain)
            .accessibilityLabel("Toggle \(album.label) in Photo Frame")

            VStack(alignment: .leading, spacing: 2) {
                Text(album.label)
                    .font(QuackFont.body())
                    .foregroundStyle(palette.inkWhite.color)
                    .lineLimit(1)
                HStack(spacing: 6) {
                    Text(album.sourceBadge)
                        .font(QuackFont.caption())
                        .foregroundStyle(palette.idleInk.color)
                    Text("·")
                        .foregroundStyle(palette.idleInk.color)
                    Text("\(album.photoCount) photos")
                        .font(QuackFont.tabular(11.5, bold: false))
                        .foregroundStyle(palette.idleInk.color)
                }
            }

            Spacer(minLength: 6)

            if let slug, state?.isOwner == true {
                Button {
                    Task { await coordinator.toggleFlockSharedAlbum(unit: unit, slug: slug) }
                } label: {
                    QuackStampBadge(
                        text: isFlockShared ? "Flock" : "Local",
                        color: isFlockShared ? QuackTokens.Semantic.ok.color : nil
                    )
                }
                .buttonStyle(.plain)
                .accessibilityLabel("Toggle Flock sharing for \(album.label)")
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

    private func openAppleAlbumPicker() {
        appleAlbumError = nil
        availableAppleAlbums = []
        isLoadingAppleAlbums = true
        showAppleAlbumPicker = true

        Task {
            do {
                let albums = try await PhotoKitSyncBridge.shared.requestAuthorizationAndListAlbums()
                availableAppleAlbums = albums
                isLoadingAppleAlbums = false
            } catch {
                appleAlbumError = error.localizedDescription
                isLoadingAppleAlbums = false
            }
        }
    }

    private func nearestSlideOption(_ value: Int) -> Int {
        let options = [10, 18, 30, 60]
        return options.min(by: { abs($0 - value) < abs($1 - value) }) ?? 18
    }
}

// MARK: - Apple Photos Album Picker Sheet

private struct ApplePhotosAlbumPickerSheet: View {
    @Environment(\.quackPalette) private var palette
    let albums: [PhotoAlbumInfo]
    let isLoading: Bool
    let errorMessage: String?
    let onSelect: (PhotoAlbumInfo) -> Void
    let onCancel: () -> Void

    private var categories: [String] {
        var seen = Set<String>()
        return albums.compactMap { seen.insert($0.category).inserted ? $0.category : nil }
    }

    var body: some View {
        NavigationStack {
            ZStack {
                palette.screenBg.color.ignoresSafeArea()
                if isLoading {
                    ProgressView("Loading Apple Photos…").tint(palette.butter.color)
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
                    List {
                        ForEach(categories, id: \.self) { category in
                            Section(category) {
                                ForEach(albums.filter { $0.category == category }) { album in
                                    Button {
                                        onSelect(album)
                                    } label: {
                                        HStack {
                                            Text(album.title)
                                                .font(QuackFont.body())
                                                .foregroundStyle(palette.inkWhite.color)
                                            Spacer()
                                            Text("\(album.assetCount)")
                                                .font(QuackFont.tabular(13, bold: false))
                                                .foregroundStyle(palette.idleInk.color)
                                        }
                                    }
                                    .listRowBackground(palette.panel.color)
                                }
                            }
                        }
                    }
                    .scrollContentBackground(.hidden)
                }
            }
            .navigationTitle("Sync Apple Photos Album")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) { Button("Cancel", action: onCancel) }
            }
        }
        .presentationDetents([.large])
        .presentationCornerRadius(QuackTokens.Radii.screen)
    }
}

// MARK: - Paste iCloud / Google Photos Shared Album Sheet

private struct AddSharedAlbumLinkSheet: View {
    @Environment(\.quackPalette) private var palette
    let onSubmit: (String, String) -> Void
    let onCancel: () -> Void

    @State private var label = ""
    @State private var link = ""

    var body: some View {
        NavigationStack {
            ZStack {
                palette.screenBg.color.ignoresSafeArea()
                VStack(alignment: .leading, spacing: 14) {
                    QuackBentoCard(role: .panel) {
                        VStack(alignment: .leading, spacing: 12) {
                            QuackSectionEyebrow(title: "iCloud or Google Photos Link")
                            TextField("Paste shared album URL or iCloud token", text: $link)
                                .textInputAutocapitalization(.never)
                                .autocorrectionDisabled()
                                .keyboardType(.URL)
                                .padding(12)
                                .background(palette.trackBg.color, in: RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous))
                            TextField("Album name (optional)", text: $label)
                                .padding(12)
                                .background(palette.trackBg.color, in: RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous))
                            Text("Zero login required. Supports Apple iCloud Shared Albums (Public Website) and Google Photos share links.")
                                .font(QuackFont.caption())
                                .foregroundStyle(palette.idleInk.color)
                        }
                    }

                    QuackActionButton(
                        title: "Add & Sync Album",
                        tone: .butter,
                        fullWidth: true,
                        isDisabled: link.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                    ) {
                        onSubmit(label, link)
                    }

                    Spacer()
                }
                .padding(18)
            }
            .navigationTitle("Add Shared Album")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) { Button("Cancel", action: onCancel) }
            }
        }
        .presentationDetents([.medium])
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
