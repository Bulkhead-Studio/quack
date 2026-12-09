// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

import QuackKit
import SwiftUI

/// Minimal, high-speed SwiftUI sheet for sending a shared YouTube video straight to a paired Quack display.
struct ShareSheetView: View {
    private enum Phase {
        case loading
        case invalidURL
        case notPaired(YouTubeShareTarget)
        case picker(YouTubeShareTarget, [PairedShareDisplay])
        case sending(YouTubeShareTarget, PairedShareDisplay, [PairedShareDisplay])
        case succeeded(YouTubeShareTarget, PairedShareDisplay, YouTubePlayResponse)
        case failed(YouTubeShareTarget, PairedShareDisplay, [PairedShareDisplay], String)
    }

    let store: SharedDisplayStore
    let extractTarget: @MainActor () async -> YouTubeShareTarget?
    let onComplete: @MainActor () -> Void
    let onCancel: @MainActor () -> Void

    @State private var phase: Phase = .loading
    @State private var autoDismissTask: Task<Void, Never>?
    @State private var successTrigger = false
    @State private var errorTrigger = false

    private var palette: QuackPaletteTokens {
        switch phase {
        case .picker(_, let displays):
            if let first = displays.first {
                return QuackTokens.palette(first.palette)
            }
        case .sending(_, let display, _), .succeeded(_, let display, _), .failed(_, let display, _, _):
            return QuackTokens.palette(display.palette)
        default:
            break
        }
        return QuackTokens.citrus
    }

    var body: some View {
        ZStack {
            palette.screenBg.color.ignoresSafeArea()

            VStack(alignment: .leading, spacing: 14) {
                headerBar

                switch phase {
                case .loading:
                    loadingCard
                case .invalidURL:
                    invalidURLCard
                case .notPaired(let target):
                    notPairedCard(target: target)
                case .picker(let target, let displays):
                    targetPreviewCard(target: target)
                    displayPickerCard(target: target, displays: displays)
                case .sending(let target, let display, _):
                    targetPreviewCard(target: target)
                    sendingCard(display: display)
                case .succeeded(let target, let display, let response):
                    successCard(target: target, display: display, response: response)
                case .failed(let target, let display, let displays, let message):
                    targetPreviewCard(target: target)
                    errorCard(target: target, display: display, displays: displays, message: message)
                }

                Spacer(minLength: 0)
            }
            .padding(18)
        }
        .preferredColorScheme(palette.id.isLight ? .light : .dark)
        .tint(palette.id.isLight ? palette.panelAccent.color : palette.butter.color)
        .sensoryFeedback(.success, trigger: successTrigger)
        .sensoryFeedback(.error, trigger: errorTrigger)
        .task {
            await bootstrap()
        }
        .onDisappear {
            autoDismissTask?.cancel()
        }
    }

    // MARK: - Header

    private var headerBar: some View {
        HStack(spacing: 10) {
            ZStack {
                RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous)
                    .fill(palette.butter.color)
                QuackMonolithMark()
                    .fill(palette.butterInk.color)
                    .padding(6)
            }
            .frame(width: 34, height: 34)

            VStack(alignment: .leading, spacing: 1) {
                Text("Play on Quack")
                    .font(.system(size: 17, weight: .bold))
                    .foregroundStyle(palette.inkWhite.color)
                Text("YouTube")
                    .font(.system(size: 12, weight: .medium))
                    .foregroundStyle(palette.idleInk.color)
            }

            Spacer()

            Button {
                autoDismissTask?.cancel()
                if case .succeeded = phase {
                    onComplete()
                } else {
                    onCancel()
                }
            } label: {
                Image(systemName: "xmark")
                    .font(.system(size: 13, weight: .bold))
                    .foregroundStyle(palette.inkWhite.color)
                    .frame(width: 32, height: 32)
                    .background(
                        palette.raisedBg.color,
                        in: RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous)
                    )
                    .overlay(
                        RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous)
                            .strokeBorder(palette.ruleTop.color, lineWidth: 1)
                    )
            }
            .buttonStyle(.plain)
            .accessibilityLabel("Close")
        }
    }

    // MARK: - Cards

    private var loadingCard: some View {
        cardContainer {
            HStack(spacing: 12) {
                ProgressView()
                    .tint(palette.butter.color)
                Text("Reading YouTube link…")
                    .font(.system(size: 15, weight: .medium))
                    .foregroundStyle(palette.inkWhite.color)
                Spacer()
            }
            .padding(.vertical, 6)
        }
    }

    private func targetPreviewCard(target: YouTubeShareTarget) -> some View {
        cardContainer(background: palette.panelAlt.color) {
            HStack(spacing: 12) {
                ZStack {
                    RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous)
                        .fill(palette.orange.color.opacity(0.18))
                    Image(systemName: "play.rectangle.fill")
                        .font(.system(size: 18, weight: .semibold))
                        .foregroundStyle(palette.orange.color)
                }
                .frame(width: 40, height: 40)

                VStack(alignment: .leading, spacing: 3) {
                    Text(target.shareTitle ?? "YouTube Video")
                        .font(.system(size: 14, weight: .semibold))
                        .foregroundStyle(palette.inkWhite.color)
                        .lineLimit(2)

                    HStack(spacing: 6) {
                        Text(target.videoID)
                            .font(.system(size: 12, weight: .medium, design: .monospaced))
                            .foregroundStyle(palette.idleInk.color)

                        if let timestamp = target.formattedTimestamp {
                            stampBadge(text: "Starts at \(timestamp)", accent: palette.butter.color)
                        }
                    }
                }

                Spacer(minLength: 0)
            }
        }
    }

    private func displayPickerCard(target: YouTubeShareTarget, displays: [PairedShareDisplay]) -> some View {
        cardContainer {
            VStack(alignment: .leading, spacing: 10) {
                Text("CHOOSE DISPLAY")
                    .font(.system(size: 11, weight: .bold))
                    .tracking(0.9)
                    .foregroundStyle(palette.idleInk.color)

                ForEach(Array(displays.enumerated()), id: \.element.id) { idx, display in
                    if idx > 0 {
                        Divider().overlay(palette.ruleTop.color)
                    }

                    Button {
                        Task { await send(target: target, to: display, allDisplays: displays) }
                    } label: {
                        HStack(spacing: 12) {
                            let displayPalette = QuackTokens.palette(display.palette)
                            RoundedRectangle(cornerRadius: QuackTokens.Radii.stamp, style: .continuous)
                                .fill(displayPalette.butter.color)
                                .frame(width: 12, height: 28)

                            VStack(alignment: .leading, spacing: 2) {
                                HStack(spacing: 6) {
                                    Text(display.name)
                                        .font(.system(size: 15, weight: .semibold))
                                        .foregroundStyle(palette.inkWhite.color)
                                        .lineLimit(1)
                                    if display.isLastUsed {
                                        stampBadge(text: "Last used", accent: palette.butter.color)
                                    }
                                }
                                Text(display.routeSummaryLabel)
                                    .font(.system(size: 12, weight: .medium))
                                    .foregroundStyle(palette.idleInk.color)
                            }

                            Spacer()

                            Image(systemName: "play.fill")
                                .font(.system(size: 13, weight: .bold))
                                .foregroundStyle(palette.butterInk.color)
                                .frame(width: 34, height: 34)
                                .background(
                                    palette.butter.color,
                                    in: RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous)
                                )
                        }
                        .padding(.vertical, 4)
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel("Play on \(display.name)")
                }
            }
        }
    }

    private func sendingCard(display: PairedShareDisplay) -> some View {
        cardContainer {
            HStack(spacing: 12) {
                ProgressView()
                    .tint(palette.butter.color)
                VStack(alignment: .leading, spacing: 2) {
                    Text("Sending to \(display.name)…")
                        .font(.system(size: 15, weight: .semibold))
                        .foregroundStyle(palette.inkWhite.color)
                    Text(display.routeSummaryLabel)
                        .font(.system(size: 12, weight: .medium))
                        .foregroundStyle(palette.idleInk.color)
                }
                Spacer()
            }
            .padding(.vertical, 6)
        }
    }

    private func successCard(
        target: YouTubeShareTarget,
        display: PairedShareDisplay,
        response: YouTubePlayResponse
    ) -> some View {
        cardContainer {
            VStack(alignment: .leading, spacing: 12) {
                HStack(spacing: 12) {
                    ZStack {
                        RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous)
                            .fill(QuackTokens.Semantic.ok.color.opacity(0.18))
                        Image(systemName: "checkmark")
                            .font(.system(size: 16, weight: .bold))
                            .foregroundStyle(QuackTokens.Semantic.ok.color)
                    }
                    .frame(width: 40, height: 40)

                    VStack(alignment: .leading, spacing: 2) {
                        Text("Playing on \(display.name)")
                            .font(.system(size: 16, weight: .bold))
                            .foregroundStyle(palette.inkWhite.color)

                        let subtitle = response.title?.trimmingCharacters(in: .whitespacesAndNewlines)
                        if let subtitle, !subtitle.isEmpty {
                            Text(subtitle)
                                .font(.system(size: 13, weight: .medium))
                                .foregroundStyle(palette.idleInk.color)
                                .lineLimit(2)
                        } else if let title = target.shareTitle {
                            Text(title)
                                .font(.system(size: 13, weight: .medium))
                                .foregroundStyle(palette.idleInk.color)
                                .lineLimit(2)
                        } else {
                            Text(response.videoID ?? target.videoID)
                                .font(.system(size: 12, weight: .medium, design: .monospaced))
                                .foregroundStyle(palette.idleInk.color)
                        }
                    }

                    Spacer()
                }

                actionButton(title: "Done", tone: .butter) {
                    autoDismissTask?.cancel()
                    onComplete()
                }
            }
        }
    }

    private var invalidURLCard: some View {
        cardContainer {
            VStack(alignment: .leading, spacing: 12) {
                HStack(spacing: 10) {
                    Image(systemName: "link.badge.plus")
                        .font(.system(size: 18, weight: .semibold))
                        .foregroundStyle(QuackTokens.Semantic.warn.color)
                    Text("Not a YouTube Link")
                        .font(.system(size: 16, weight: .bold))
                        .foregroundStyle(palette.inkWhite.color)
                }

                Text("Share a YouTube video, Short, or Live URL from YouTube or Safari to play it on your Quack display.")
                    .font(.system(size: 13, weight: .regular))
                    .foregroundStyle(palette.idleInk.color)

                actionButton(title: "Close", tone: .panel) {
                    onCancel()
                }
            }
        }
    }

    private func notPairedCard(target: YouTubeShareTarget) -> some View {
        VStack(spacing: 14) {
            targetPreviewCard(target: target)

            cardContainer {
                VStack(alignment: .leading, spacing: 12) {
                    HStack(spacing: 10) {
                        Image(systemName: "tv.slash")
                            .font(.system(size: 18, weight: .semibold))
                            .foregroundStyle(QuackTokens.Semantic.warn.color)
                        Text("No Paired Quack Display")
                            .font(.system(size: 16, weight: .bold))
                            .foregroundStyle(palette.inkWhite.color)
                    }

                    Text("Open the Quack app once to pair your display, then share any YouTube link straight from the iOS Share Sheet.")
                        .font(.system(size: 13, weight: .regular))
                        .foregroundStyle(palette.idleInk.color)

                    actionButton(title: "Close", tone: .panel) {
                        onCancel()
                    }
                }
            }
        }
    }

    private func errorCard(
        target: YouTubeShareTarget,
        display: PairedShareDisplay,
        displays: [PairedShareDisplay],
        message: String
    ) -> some View {
        cardContainer {
            VStack(alignment: .leading, spacing: 12) {
                HStack(spacing: 10) {
                    Image(systemName: "exclamationmark.triangle.fill")
                        .font(.system(size: 16, weight: .semibold))
                        .foregroundStyle(QuackTokens.Semantic.danger.color)
                    Text("Couldn’t Play on \(display.name)")
                        .font(.system(size: 15, weight: .bold))
                        .foregroundStyle(palette.inkWhite.color)
                }

                Text(message)
                    .font(.system(size: 13, weight: .regular))
                    .foregroundStyle(palette.idleInk.color)

                HStack(spacing: 10) {
                    actionButton(title: "Retry", tone: .butter) {
                        Task { await send(target: target, to: display, allDisplays: displays) }
                    }
                    if displays.count > 1 {
                        actionButton(title: "Switch", tone: .panel) {
                            phase = .picker(target, displays)
                        }
                    } else {
                        actionButton(title: "Cancel", tone: .panel) {
                            onCancel()
                        }
                    }
                }
            }
        }
    }

    // MARK: - Primitives

    private enum ButtonTone {
        case butter
        case panel
    }

    private func cardContainer<Content: View>(
        background: Color? = nil,
        @ViewBuilder content: () -> Content
    ) -> some View {
        let shape = RoundedRectangle(cornerRadius: QuackTokens.Radii.card, style: .continuous)
        return content()
            .padding(16)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(background ?? palette.panel.color, in: shape)
            .overlay(shape.strokeBorder(palette.tileOutline.color, lineWidth: 1))
    }

    private func stampBadge(text: String, accent: Color) -> some View {
        let shape = RoundedRectangle(cornerRadius: QuackTokens.Radii.stamp, style: .continuous)
        return Text(text)
            .font(.system(size: 11, weight: .semibold))
            .foregroundStyle(accent)
            .padding(.horizontal, 7)
            .padding(.vertical, 3)
            .background(palette.trackBg.color, in: shape)
            .overlay(shape.strokeBorder(accent.opacity(0.45), lineWidth: 1))
    }

    private func actionButton(title: String, tone: ButtonTone, action: @escaping () -> Void) -> some View {
        let shape = RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous)
        let bg: Color = tone == .butter ? palette.butter.color : palette.raisedBg.color
        let fg: Color = tone == .butter ? palette.butterInk.color : palette.inkWhite.color
        return Button(action: action) {
            Text(title)
                .font(.system(size: 14, weight: .bold))
                .foregroundStyle(fg)
                .frame(maxWidth: .infinity)
                .frame(height: 44)
                .background(bg, in: shape)
                .overlay {
                    if tone == .panel {
                        shape.strokeBorder(palette.ruleTop.color, lineWidth: 1)
                    }
                }
        }
        .buttonStyle(.plain)
    }

    // MARK: - Flow

    private func bootstrap() async {
        guard let target = await extractTarget() else {
            phase = .invalidURL
            errorTrigger.toggle()
            return
        }

        let displays = store.pairedDisplays()
        guard !displays.isEmpty else {
            phase = .notPaired(target)
            return
        }

        if displays.count == 1, let onlyDisplay = displays.first {
            await send(target: target, to: onlyDisplay, allDisplays: displays)
        } else {
            phase = .picker(target, displays)
        }
    }

    private func send(
        target: YouTubeShareTarget,
        to display: PairedShareDisplay,
        allDisplays: [PairedShareDisplay]
    ) async {
        phase = .sending(target, display, allDisplays)
        do {
            let response = try await store.playYouTube(target: target, on: display)
            phase = .succeeded(target, display, response)
            successTrigger.toggle()
            autoDismissTask?.cancel()
            autoDismissTask = Task {
                try? await Task.sleep(for: .milliseconds(1100))
                guard !Task.isCancelled else { return }
                onComplete()
            }
        } catch is CancellationError {
            return
        } catch {
            phase = .failed(target, display, allDisplays, error.localizedDescription)
            errorTrigger.toggle()
        }
    }
}
