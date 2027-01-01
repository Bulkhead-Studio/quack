// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import QuackKit
import SwiftUI

/// Talk keeps the display's waveform, phase and result hierarchy, with private
/// captions, a typing field and hold-to-talk controls on the phone.
struct QuackVoiceView: View {
    @Environment(\.quackPalette) private var palette
    @Environment(\.quackStill) private var isStill
    @Environment(\.dismiss) private var dismiss
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    @Bindable var voice: QuackVoiceController
    var showsDismissButton: Bool = true
    let onSyncHome: () -> Void
    let onOpenLicenses: () -> Void

    @Namespace private var topGlassNS
    @Namespace private var bottomGlassNS

    @State private var textPrompt = ""
    @State private var showAPIKeySheet = false
    @State private var pttHoldTask: Task<Void, Never>?
    @State private var pttDragOffset: CGSize = .zero
    @State private var pttGestureHandled = false

    var body: some View {
        NavigationStack {
            ZStack {
                palette.screenBg.color
                    .ignoresSafeArea()

                VStack(spacing: 10) {
                    GeometryReader { viewport in
                        // With the keyboard open the mic turns into Send. Keep Interrupt
                        // within reach even when captions and tool results need to scroll.
                        let compact = viewport.size.height < 450
                        VStack(spacing: 8) {
                            ScrollView {
                                VStack(spacing: compact ? 8 : 14) {
                                    if voice.hasHomePeer || voice.isIPad {
                                        homeControls
                                    }
                                    if voice.isCameraStreaming {
                                        liveVisionStrip
                                    }
                                    Spacer(minLength: 4)
                                    waveStage(compact: compact)
                                    captionStage
                                    if !voice.toolBadges.isEmpty {
                                        toolBadgesRow
                                    }
                                    if !compact { actionRow }
                                    Spacer(minLength: 4)
                                }
                                .frame(maxWidth: .infinity, minHeight: compact ? nil : viewport.size.height)
                            }
                            .scrollBounceBehavior(.basedOnSize)
                            .scrollDismissesKeyboard(.interactively)
                            if compact { actionRow }
                        }
                    }
                    if voice.hasAPIKey {
                        bottomControls
                    }
                }
                .padding(.top, 8)
                .padding(.bottom, 12)
                .animation(isStill || reduceMotion ? nil : .snappy(duration: 0.25), value: voice.phase)
                .animation(isStill || reduceMotion ? nil : .snappy(duration: 0.25), value: voice.isCameraStreaming)
            }
            .navigationTitle("Talk")
            .onDisappear {
                pttHoldTask?.cancel()
                pttHoldTask = nil
                pttDragOffset = .zero
                pttGestureHandled = false
                if voice.isHoldToTalkActive { voice.cancelWalkieTalkie() }
            }
            .toolbar {
                ToolbarItem(placement: .topBarLeading) {
                    Button {
                        showAPIKeySheet = true
                    } label: {
                        Image(systemName: voice.hasAPIKey ? "key.fill" : "key")
                            .foregroundStyle(voice.hasAPIKey ? palette.idleInk.color : palette.warmAccent.color)
                            .frame(minWidth: 44, minHeight: 44)
                            .contentShape(Rectangle())
                    }
                    .accessibilityLabel("Gemini API Key")
                }
                if showsDismissButton {
                    ToolbarItem(placement: .topBarTrailing) {
                        HStack(spacing: 10) {
                            Button {
                                onOpenLicenses()
                            } label: {
                                Image(systemName: "doc.text")
                            }
                            .accessibilityLabel("Open Source Licenses")

                            Button {
                                voice.stop()
                                dismiss()
                            } label: {
                                Image(systemName: "xmark")
                            }
                            .accessibilityLabel("Close")
                        }
                    }
                }
            }
            .navigationBarTitleDisplayMode(.inline)
        }
        .sheet(isPresented: $showAPIKeySheet) {
            LocalGeminiKeySheet(voice: voice)
        }
    }

    // MARK: - Home Sync & iPad Wall Hub

    private var homeControls: some View {
        QuackGlassCluster(spacing: 8) {
            HStack(spacing: 8) {
                if voice.hasHomePeer {
                    Button(action: onSyncHome) {
                        HStack(spacing: 5) {
                            if voice.isSyncingHome {
                                ProgressView()
                                    .controlSize(.mini)
                            } else {
                                Image(systemName: "arrow.triangle.2.circlepath")
                                    .font(.system(size: 11, weight: .semibold))
                            }
                            Text("Sync")
                                .font(QuackFont.caption())
                                .lineLimit(1)
                        }
                        .foregroundStyle(palette.idleInk.color)
                        .padding(.horizontal, 10)
                        .padding(.vertical, 7)
                        .modifier(QuackGlassPillModifier(
                            tint: nil,
                            fallbackBg: palette.raisedBg.color,
                            border: palette.plateBorder.color,
                            effectID: "sync",
                            namespace: topGlassNS
                        ))
                        .frame(minHeight: 44)
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel("Sync with home")
                    .disabled(voice.isSyncingHome)
                }

                if voice.isIPad {
                    Button {
                        voice.toggleWallHubMode()
                    } label: {
                        HStack(spacing: 5) {
                            Image(systemName: voice.isWallHubMode ? "ipad.landscape" : "ipad")
                                .font(.system(size: 11, weight: .semibold))
                            Text(voice.isWallHubMode ? "Wall Hub" : "Tablet")
                                .font(QuackFont.caption())
                                .lineLimit(1)
                        }
                        .foregroundStyle(voice.isWallHubMode ? palette.warmAccent.color : palette.idleInk.color)
                        .padding(.horizontal, 10)
                        .padding(.vertical, 7)
                        .modifier(QuackGlassPillModifier(
                            tint: voice.isWallHubMode ? palette.butter.color.opacity(0.22) : nil,
                            fallbackBg: palette.raisedBg.color,
                            border: palette.plateBorder.color,
                            effectID: "wallhub",
                            namespace: topGlassNS
                        ))
                        .frame(minHeight: 44)
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                }
            }
        }
        .padding(.horizontal, 18)
    }

    // MARK: - Opt-In Live Camera Vision Strip

    private var liveVisionStrip: some View {
        VStack(spacing: 10) {
            ZStack(alignment: .bottomLeading) {
                if voice.isDemoMode {
                    palette.raisedBg.color.overlay {
                        Image(systemName: "camera.viewfinder")
                            .font(.system(size: 28, weight: .medium))
                            .foregroundStyle(palette.warmAccent.color)
                    }
                } else {
                    QuackCameraPreviewView(session: voice.visionCapture.session)
                }
                LinearGradient(colors: [.clear, .black.opacity(0.85)], startPoint: .center, endPoint: .bottom)
                VStack(alignment: .leading, spacing: 3) {
                    Label("Camera on", systemImage: "video.fill").font(QuackFont.headline())
                    Text("Gemini Live · About 1 frame per second when the scene changes")
                        .font(QuackFont.caption())
                }
                .foregroundStyle(.white)
                .padding(12)
            }
            .frame(height: 144)
            .clipShape(RoundedRectangle(cornerRadius: QuackTokens.Radii.plate, style: .continuous))
            .privacySensitive()

            QuackActionButton(title: "Stop sharing camera", tone: .panel, fullWidth: true) {
                voice.stopCameraVision()
            }
        }
        .frame(maxWidth: 520)
        .padding(.horizontal, 18)
    }

    // MARK: - Waveform and current action

    private var actionRow: some View {
        primaryActions
            .frame(maxWidth: 520)
            .padding(.horizontal, 18)
    }

    private func waveStage(compact: Bool) -> some View {
        VStack(spacing: 4) {
            QuackTalkWaveform(phase: voice.phase, micLevel: voice.micLevel, outputLevel: voice.outputLevel)
                .frame(height: compact ? 52 : 116)
                .padding(.horizontal, 30)
                .contentShape(Rectangle())
                .onTapGesture {
                    if !voice.isHoldToTalkActive && voice.phase != .error { handlePrimaryTap() }
                }
            Text(phaseHeadline)
                .font(QuackFont.title())
                .foregroundStyle(palette.inkWhite.color)
                .multilineTextAlignment(.center)
                .accessibilityAddTraits(.isHeader)
        }
    }

    private var phaseHeadline: String {
        if voice.isHoldToTalkActive {
            return pttDragOffset.width < -60 ? "Release to cancel" : "Release to send"
        }
        if voice.phase == .idle && !voice.hasAPIKey { return "Set up Talk" }
        return voice.phase.stageLabel
    }

    @ViewBuilder
    private var primaryActions: some View {
        if voice.isHoldToTalkActive {
            HStack(spacing: 10) {
                QuackActionButton(title: "Cancel", systemImage: "arrow.left", tone: .panel, fullWidth: true) {
                    pttGestureHandled = true
                    voice.cancelWalkieTalkie()
                }
                QuackActionButton(title: "Lock mic", systemImage: "arrow.up", tone: .butter, fullWidth: true) {
                    pttGestureHandled = true
                    voice.lockWalkieTalkieToHandsFree()
                }
            }
        } else if voice.phase == .error {
            HStack(spacing: 10) {
                QuackActionButton(title: "Dismiss", tone: .panel, fullWidth: true) {
                    voice.dismissNotice()
                }
                QuackActionButton(title: voice.phase.actionLabel, tone: .butter, fullWidth: true) {
                    handlePrimaryTap()
                }
            }
        } else {
            QuackActionButton(
                title: voice.hasAPIKey ? voice.phase.actionLabel : "Add Gemini key on this device",
                tone: voice.phase.isActive ? .panel : .butter,
                fullWidth: true
            ) {
                handlePrimaryTap()
            }
        }
    }

    // MARK: - Live EN/HE/RU Captions & Interactive Undo/Timer Cards

    private var captionStage: some View {
        VStack(spacing: 8) {
            if let error = voice.errorMessage {
                if voice.phase == .error {
                    Text(error)
                        .font(QuackFont.body())
                        .foregroundStyle(palette.idleInk.color)
                        .multilineTextAlignment(.center)
                } else {
                    QuackInlineNotice(message: error, isError: true) { voice.dismissNotice() }
                }
            } else if voice.phase == .idle && voice.inputCaption.isEmpty && voice.outputCaption.isEmpty {
                Text(voice.hasAPIKey ? "Ask a question or type below." : "Talk uses Gemini Live. Your key stays in this device’s Keychain.")
                    .font(QuackFont.body())
                    .foregroundStyle(palette.idleInk.color)
                    .multilineTextAlignment(.center)
            }
            if !voice.inputCaption.isEmpty {
                Text(voice.inputCaption)
                    .font(QuackFont.body())
                    .foregroundStyle(palette.idleInk.color)
                    .multilineTextAlignment(.center)
                    .environment(\.layoutDirection, isRTL(voice.inputCaption) ? .rightToLeft : .leftToRight)
            }
            if !voice.outputCaption.isEmpty {
                Text(voice.outputCaption)
                    .font(QuackFont.headline())
                    .foregroundStyle(palette.inkWhite.color)
                    .multilineTextAlignment(.center)
                    .environment(\.layoutDirection, isRTL(voice.outputCaption) ? .rightToLeft : .leftToRight)
            }
        }
        .padding(.horizontal, 24)
        .frame(minHeight: 42)
        .privacySensitive()
    }

    private var toolBadgesRow: some View {
        let now = Date()
        // The system animates the countdown. Refresh the buttons only at expiry.
        let deadlines = voice.toolBadges.compactMap(\.timerEndDate).filter { $0 > now }.sorted()
        return TimelineView(.explicit([now] + deadlines)) { context in
            toolBadges(at: context.date)
        }
    }

    private func toolBadges(at now: Date) -> some View {
        VStack(spacing: 8) {
            ForEach(voice.toolBadges) { badge in
                QuackBentoCard(role: .panel, padding: 12) {
                    HStack(spacing: 10) {
                        if !badge.isCompleted || badge.isUndoRequested {
                            ProgressView().controlSize(.small)
                        } else {
                            Image(systemName: badge.isUndone ? "arrow.uturn.backward.circle.fill"
                                  : badge.succeeded ? "checkmark.circle.fill" : "exclamationmark.circle.fill")
                                .foregroundStyle(badge.isUndone ? palette.idleInk.color
                                    : badge.succeeded ? QuackTokens.Semantic.ok.color : palette.speechAccent.color)
                                .accessibilityLabel(badge.isUndone ? "Undone" : badge.succeeded ? "Complete" : "Failed")
                        }
                        VStack(alignment: .leading, spacing: 4) {
                            Text(badge.displayLabel)
                                .font(QuackFont.body())
                                .foregroundStyle(badge.isUndone ? palette.idleInk.color : palette.inkWhite.color)
                                .strikethrough(badge.isUndone)
                            if badge.isUndoRequested {
                                Text(badge.tool == "timer.set" ? "Cancel requested" : "Undo requested")
                                    .font(QuackFont.caption())
                                    .foregroundStyle(palette.idleInk.color)
                            }
                            if let end = badge.timerEndDate, !badge.isUndone, end > now {
                                Text(timerInterval: now...end, countsDown: true)
                                    .font(QuackFont.caption().monospacedDigit())
                                    .foregroundStyle(palette.warmAccent.color)
                            }
                        }
                        Spacer(minLength: 0)
                        if badge.canRequestUndo(in: voice.toolBadges, at: now) {
                            QuackActionButton(
                                title: badge.timerEndDate == nil ? "Undo" : "Cancel", tone: .panel, compact: true
                            ) {
                                Task { await voice.undoToolBadge(badge) }
                            }
                        }
                    }
                }
            }
        }
        .frame(maxWidth: 520)
        .padding(.horizontal, 18)
        .privacySensitive()
    }

    // MARK: - Bottom Liquid Glass Composer, Live Vision & Hold-to-Talk Bar

    private var bottomControls: some View {
        QuackGlassCluster(spacing: 10) {
            HStack(spacing: 10) {
                Button {
                    Task { await voice.toggleCameraVision() }
                } label: {
                    Image(systemName: voice.isCameraStreaming ? "video.fill" : "camera.viewfinder")
                        .font(.system(size: 17, weight: .semibold))
                        .foregroundStyle(voice.isCameraStreaming ? palette.warmAccent.color : palette.inkWhite.color)
                        .frame(width: 44, height: 44)
                        .modifier(QuackGlassPillModifier(
                            tint: voice.isCameraStreaming ? palette.butter.color.opacity(0.24) : nil,
                            fallbackBg: palette.raisedBg.color,
                            border: palette.plateBorder.color,
                            effectID: "camera",
                            namespace: bottomGlassNS
                        ))
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityLabel(voice.isCameraStreaming ? "Stop Live Vision" : "Start Live Vision")

                TextField("Ask Quack…", text: $textPrompt)
                    .font(QuackFont.body())
                    .foregroundStyle(palette.inkWhite.color)
                    .submitLabel(.send)
                    .onSubmit { submitTextPrompt() }
                    .accessibilityLabel("Ask Quack")
                    .padding(.horizontal, 14)
                    .frame(minHeight: 44)
                    .contentShape(Rectangle())
                    .modifier(QuackGlassPillModifier(
                        tint: nil,
                        fallbackBg: palette.raisedBg.color,
                        border: palette.plateBorder.color,
                        effectID: "prompt",
                        namespace: bottomGlassNS
                    ))

                primaryMicOrActionButton
            }
        }
        .frame(maxWidth: 640)
        .padding(.horizontal, 18)
    }

    private var primaryMicOrActionButton: some View {
        let hasText = !textPrompt.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        let accent = voice.phase.isActive && !hasText ? palette.orange.color : palette.butter.color
        let ink = voice.phase.isActive && !hasText ? palette.orangeInk.color : palette.butterInk.color

        return Image(systemName: actionButtonSymbol)
            .font(.system(size: 18, weight: .semibold))
            .foregroundStyle(ink)
            .frame(width: 44, height: 44)
            .background(accent, in: Circle())
            .scaleEffect(voice.isHoldToTalkActive ? 1.14 : 1.0)
            .modifier(QuackGlassIDModifier(id: "primary-action", namespace: bottomGlassNS))
            .contentShape(Circle())
            .gesture(
                DragGesture(minimumDistance: 0)
                    .onChanged { value in
                        handleMicDragChanged(value, hasText: hasText)
                    }
                    .onEnded { value in
                        handleMicDragEnded(value, hasText: hasText)
                    }
            )
            .accessibilityAddTraits(.isButton)
            .accessibilityIdentifier("talk.primaryAction")
            .accessibilityLabel(hasText ? "Send" : (voice.phase.isActive ? "Stop voice session" : "Hold to talk"))
            .accessibilityHint(hasText || voice.phase.isActive ? "" : "Slide left to cancel or up to lock the microphone.")
            .accessibilityAction {
                if hasText { submitTextPrompt() }
                else if voice.phase.isActive { voice.stop() }
                else { handlePrimaryTap() }
            }
    }

    private func handleMicDragChanged(_ value: DragGesture.Value, hasText: Bool) {
        if hasText || (voice.phase.isActive && !voice.isHoldToTalkActive) {
            return
        }
        pttDragOffset = value.translation
        if pttHoldTask == nil && !voice.isHoldToTalkActive && !pttGestureHandled {
            pttHoldTask = Task { @MainActor in
                try? await Task.sleep(for: .milliseconds(220))
                guard !Task.isCancelled else { return }
                voice.beginWalkieTalkieHold()
            }
        }
        if voice.isHoldToTalkActive && value.translation.height < -44 && !pttGestureHandled {
            pttGestureHandled = true
            voice.lockWalkieTalkieToHandsFree()
        }
    }

    private func handleMicDragEnded(_ value: DragGesture.Value, hasText: Bool) {
        pttHoldTask?.cancel()
        pttHoldTask = nil
        let translation = value.translation
        pttDragOffset = .zero

        if pttGestureHandled {
            pttGestureHandled = false
            return
        }
        if hasText {
            submitTextPrompt()
            return
        }
        if voice.isHoldToTalkActive {
            if translation.width < -60 {
                voice.cancelWalkieTalkie()
            } else {
                voice.commitWalkieTalkieRelease()
            }
            return
        }
        if voice.phase.isActive {
            voice.stop()
        } else {
            Task { await voice.startTurn(trigger: "tap") }
        }
    }

    private var actionButtonSymbol: String {
        if !textPrompt.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            return "arrow.up"
        }
        if voice.isHoldToTalkActive {
            return "waveform"
        }
        return voice.phase.isActive ? "stop.fill" : "mic.fill"
    }

    // MARK: - Helpers

    private func handlePrimaryTap() {
        if !voice.hasAPIKey {
            showAPIKeySheet = true
            return
        }
        switch voice.phase {
        case .speaking:
            voice.interrupt()
        case .listening, .thinking, .connecting:
            voice.stop()
        case .idle, .error:
            Task { await voice.startTurn(trigger: "tap") }
        }
    }

    private func submitTextPrompt() {
        let prompt = textPrompt.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !prompt.isEmpty else { return }
        textPrompt = ""
        Task { await voice.sendText(prompt) }
    }

    private func isRTL(_ text: String) -> Bool {
        text.unicodeScalars.contains { scalar in
            (0x0590...0x05FF).contains(scalar.value) || (0x0600...0x06FF).contains(scalar.value)
        }
    }
}

// MARK: - iOS 26/27 Liquid Glass Container & Morphing Modifiers

private struct QuackGlassCluster<Content: View>: View {
    let spacing: CGFloat
    @ViewBuilder let content: () -> Content

    var body: some View {
        if #available(iOS 26.0, *) {
            GlassEffectContainer(spacing: spacing) {
                content()
            }
        } else {
            content()
        }
    }
}

private struct QuackGlassPillModifier: ViewModifier {
    let tint: Color?
    let fallbackBg: Color
    let border: Color
    let effectID: String
    let namespace: Namespace.ID

    func body(content: Content) -> some View {
        if #available(iOS 26.0, *) {
            if let tint {
                content
                    .glassEffect(.regular.tint(tint).interactive(), in: .capsule)
                    .glassEffectID(effectID, in: namespace)
            } else {
                content
                    .glassEffect(.regular.interactive(), in: .capsule)
                    .glassEffectID(effectID, in: namespace)
            }
        } else {
            content
                .background(fallbackBg, in: Capsule())
                .overlay(Capsule().strokeBorder(border, lineWidth: 1))
        }
    }
}

private struct QuackGlassIDModifier: ViewModifier {
    let id: String
    let namespace: Namespace.ID

    func body(content: Content) -> some View {
        if #available(iOS 26.0, *) {
            content.glassEffectID(id, in: namespace)
        } else {
            content
        }
    }
}
