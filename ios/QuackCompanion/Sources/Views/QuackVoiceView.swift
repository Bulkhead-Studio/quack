// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import QuackKit
import SwiftUI

/// Native Quack iOS voice surface uniting the local MIT Rust `quack-mobile-ffi` harness,
/// GPU `MeshGradient` living orb, iOS 26/27 `GlassEffectContainer` morphing chrome,
/// Walkie-Talkie Hold-to-Talk gestures, interactive Undo/Timer cards, and 1-tap Live Vision.
struct QuackVoiceView: View {
    @Environment(\.quackPalette) private var palette
    @Environment(\.quackStill) private var isStill
    @Environment(\.dismiss) private var dismiss

    @Bindable var voice: QuackVoiceController
    let onSyncHome: () -> Void
    let onOpenLicenses: () -> Void

    @Namespace private var topGlassNS
    @Namespace private var bottomGlassNS

    @State private var textPrompt = ""
    @State private var showAPIKeySheet = false
    @State private var apiKeyDraft = ""
    @State private var apiKeySaveError: String?
    @State private var pttHoldTask: Task<Void, Never>?
    @State private var pttDragOffset: CGSize = .zero
    @State private var pttGestureHandled = false

    var body: some View {
        NavigationStack {
            ZStack {
                palette.screenBg.color
                    .ignoresSafeArea()

                VStack(spacing: 16) {
                    topStatusStrip

                    if voice.isCameraStreaming {
                        liveVisionStrip
                            .transition(.scale(scale: 0.94).combined(with: .opacity))
                    }

                    Spacer(minLength: 8)

                    orbStage

                    captionStage

                    if !voice.toolBadges.isEmpty {
                        toolBadgesRow
                            .transition(.move(edge: .bottom).combined(with: .opacity))
                    }

                    if let yielded = voice.yieldedByDisplayName {
                        yieldedBanner(displayName: yielded)
                            .transition(.scale(scale: 0.92).combined(with: .opacity))
                    }

                    if let error = voice.errorMessage {
                        QuackInlineNotice(message: error, isError: true) {
                            voice.stop()
                        }
                        .padding(.horizontal, 18)
                    }

                    Spacer(minLength: 8)

                    if voice.isHoldToTalkActive {
                        pttHintStrip
                            .transition(.opacity.combined(with: .move(edge: .bottom)))
                    }

                    bottomControls
                }
                .padding(.top, 10)
                .padding(.bottom, 16)
                .animation(.snappy(duration: 0.28), value: voice.phase)
                .animation(.snappy(duration: 0.28), value: voice.isCameraStreaming)
                .animation(.snappy(duration: 0.22), value: voice.isHoldToTalkActive)
                .animation(.snappy(duration: 0.25), value: voice.toolBadges.count)
            }
            .toolbar {
                ToolbarItem(placement: .topBarLeading) {
                    Button {
                        showAPIKeySheet = true
                    } label: {
                        Image(systemName: voice.hasAPIKey ? "key.fill" : "key")
                    }
                    .accessibilityLabel("Gemini API Key")
                }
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
            .navigationBarTitleDisplayMode(.inline)
        }
        .sheet(isPresented: $showAPIKeySheet) {
            apiKeySheet
                .environment(\.quackPalette, palette)
                .environment(\.quackStill, isStill)
        }
    }

    // MARK: - Top Liquid Glass Proximity, Sync & iPad Wall Hub Strip

    private var topStatusStrip: some View {
        QuackGlassCluster(spacing: 8) {
            HStack(spacing: 8) {
                Button {
                    voice.togglePreferNearbyDisplayForSound()
                } label: {
                    HStack(spacing: 6) {
                        Image(systemName: proximityIcon)
                            .font(.system(size: 12, weight: .semibold))
                        Text(proximityLabel)
                            .font(QuackFont.caption())
                            .lineLimit(1)
                    }
                    .foregroundStyle(palette.inkWhite.color)
                    .padding(.horizontal, 12)
                    .padding(.vertical, 7)
                    .modifier(QuackGlassPillModifier(
                        tint: proximityTint,
                        fallbackBg: palette.raisedBg.color,
                        border: palette.plateBorder.color,
                        effectID: "proximity",
                        namespace: topGlassNS
                    ))
                }
                .buttonStyle(.plain)

                if voice.lastSyncSnapshot != nil || voice.proximity.nearbyDisplay != nil {
                    Button(action: onSyncHome) {
                        HStack(spacing: 5) {
                            if voice.isSyncingHome {
                                ProgressView()
                                    .controlSize(.mini)
                            } else {
                                Image(systemName: "arrow.triangle.2.circlepath")
                                    .font(.system(size: 11, weight: .semibold))
                            }
                            Text(syncChipLabel)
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
                    }
                    .buttonStyle(.plain)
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
                        .foregroundStyle(voice.isWallHubMode ? palette.butter.color : palette.idleInk.color)
                        .padding(.horizontal, 10)
                        .padding(.vertical, 7)
                        .modifier(QuackGlassPillModifier(
                            tint: voice.isWallHubMode ? palette.butter.color.opacity(0.22) : nil,
                            fallbackBg: palette.raisedBg.color,
                            border: palette.plateBorder.color,
                            effectID: "wallhub",
                            namespace: topGlassNS
                        ))
                    }
                    .buttonStyle(.plain)
                }
            }
        }
        .padding(.horizontal, 18)
    }

    private var proximityIcon: String {
        if voice.isWallHubMode {
            return "hifispeaker.2.fill"
        }
        if voice.proximity.audioRoute.isPersonalRoute {
            return voice.proximity.audioRoute == .bluetoothCar ? "car.fill" : "airpodspro"
        }
        if voice.proximity.willYieldSoundToNearbyDisplay {
            return "hifispeaker.fill"
        }
        return "iphone"
    }

    private var proximityLabel: String {
        if voice.isWallHubMode {
            return "Wall Hub · Priority 100"
        }
        if voice.proximity.audioRoute.isPersonalRoute {
            return "\(voice.proximity.audioRoute.shortLabel) · iPhone"
        }
        if voice.proximity.willYieldSoundToNearbyDisplay, let nearby = voice.proximity.nearbyDisplay {
            return "Sounds → \(nearby.friendlyName)"
        }
        if let nearby = voice.proximity.nearbyDisplay, nearby.isLAN {
            return "Sounds · iPhone"
        }
        return "Standalone · Gemini Live"
    }

    private var proximityTint: Color? {
        voice.proximity.willYieldSoundToNearbyDisplay ? palette.sky.color.opacity(0.28) : nil
    }

    private var syncChipLabel: String {
        if let snap = voice.lastSyncSnapshot {
            return snap.spokenLanguages.map { $0.uppercased() }.joined(separator: "/")
        }
        return "Sync"
    }

    // MARK: - Opt-In Live Camera Vision Strip

    private var liveVisionStrip: some View {
        ZStack(alignment: .topTrailing) {
            if voice.isDemoMode {
                RoundedRectangle(cornerRadius: 20, style: .continuous)
                    .fill(palette.raisedBg.color)
                    .overlay {
                        VStack(spacing: 6) {
                            Image(systemName: "camera.viewfinder")
                                .font(.system(size: 28, weight: .medium))
                                .foregroundStyle(palette.butter.color)
                            Text("Live Vision · 1 fps → Gemini Live")
                                .font(QuackFont.caption())
                                .foregroundStyle(palette.idleInk.color)
                        }
                    }
            } else {
                QuackCameraPreviewView(session: voice.visionCapture.session)
                    .clipShape(RoundedRectangle(cornerRadius: 20, style: .continuous))
            }

            HStack(spacing: 6) {
                Label("Live Vision", systemImage: "eye.fill")
                    .font(.system(size: 11, weight: .semibold))
                    .foregroundStyle(palette.inkWhite.color)
                    .padding(.horizontal, 9)
                    .padding(.vertical, 5)
                    .background(.ultraThinMaterial, in: Capsule())

                Button {
                    voice.stopCameraVision()
                } label: {
                    Image(systemName: "xmark")
                        .font(.system(size: 11, weight: .bold))
                        .foregroundStyle(palette.inkWhite.color)
                        .frame(width: 26, height: 26)
                        .background(.ultraThinMaterial, in: Circle())
                }
                .accessibilityLabel("Close Live Vision")
            }
            .padding(10)
        }
        .frame(height: 144)
        .overlay(
            RoundedRectangle(cornerRadius: 20, style: .continuous)
                .strokeBorder(palette.plateBorder.color, lineWidth: 1)
        )
        .padding(.horizontal, 20)
    }

    // MARK: - GPU Living Orb Stage

    private var orbStage: some View {
        VStack(spacing: 12) {
            Button {
                handlePrimaryOrbTap()
            } label: {
                QuackLivingOrbView(
                    phase: voice.phase,
                    micLevel: voice.micLevel,
                    outputLevel: voice.outputLevel,
                    accentColor: orbGlowColor
                )
            }
            .buttonStyle(.plain)
            .accessibilityLabel(orbAccessibilityLabel)

            Text(phaseHeadline)
                .font(QuackFont.title())
                .foregroundStyle(palette.inkWhite.color)
                .contentTransition(.opacity)
        }
    }

    private var orbGlowColor: Color {
        switch voice.phase {
        case .listening: palette.butter.color
        case .thinking, .connecting: palette.sky.color
        case .speaking: palette.limeCream.color
        case .yielded: palette.sky.color
        case .error: palette.orange.color
        case .idle: palette.butter.color
        }
    }

    private var phaseHeadline: String {
        if voice.isHoldToTalkActive {
            return "Release to send"
        }
        switch voice.phase {
        case .idle:
            return voice.hasAPIKey ? "Tap or hold to talk" : "Set Gemini API key"
        case .connecting:
            return "Connecting…"
        case .listening:
            return "Listening"
        case .thinking:
            return "Thinking"
        case .speaking:
            return "Speaking · Tap to interrupt"
        case .yielded:
            return "Handled nearby"
        case .error:
            return "Try again"
        }
    }

    private var orbAccessibilityLabel: String {
        switch voice.phase {
        case .speaking: "Interrupt Quack"
        case .listening, .thinking, .connecting: "Stop voice session"
        default: "Start talking to Quack"
        }
    }

    // MARK: - Live EN/HE/RU Captions & Interactive Undo/Timer Cards

    private var captionStage: some View {
        VStack(spacing: 8) {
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
        .frame(minHeight: 62)
    }

    private var toolBadgesRow: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 8) {
                ForEach(voice.toolBadges) { badge in
                    HStack(spacing: 7) {
                        if !badge.isCompleted {
                            ProgressView()
                                .controlSize(.mini)
                        } else {
                            Image(systemName: badge.isUndone
                                ? "arrow.uturn.backward.circle.fill"
                                : (badge.succeeded ? "checkmark.circle.fill" : "exclamationmark.circle.fill"))
                                .font(.system(size: 13, weight: .semibold))
                                .foregroundStyle(badge.isUndone
                                    ? palette.idleInk.color
                                    : (badge.succeeded ? palette.limeCream.color : palette.orange.color))
                        }

                        Text(badge.displayLabel)
                            .font(QuackFont.caption())
                            .foregroundStyle(badge.isUndone ? palette.idleInk.color : palette.inkWhite.color)
                            .strikethrough(badge.isUndone)

                        if let endDate = badge.timerEndDate, !badge.isUndone, endDate > Date() {
                            Text(timerInterval: Date()...endDate, countsDown: true)
                                .font(QuackFont.caption().monospacedDigit())
                                .foregroundStyle(palette.butter.color)
                                .contentTransition(.numericText(countsDown: true))
                        }

                        if badge.isCompleted && badge.succeeded && !badge.isUndone, badge.undoPrompt != nil {
                            Button {
                                Task { await voice.undoToolBadge(badge) }
                            } label: {
                                Text(badge.timerEndDate != nil ? "Cancel" : "Undo")
                                    .font(.system(size: 11, weight: .semibold))
                                    .foregroundStyle(palette.butter.color)
                                    .padding(.horizontal, 8)
                                    .padding(.vertical, 3)
                                    .background(palette.butter.color.opacity(0.16), in: Capsule())
                            }
                            .buttonStyle(.plain)
                        }
                    }
                    .padding(.horizontal, 12)
                    .padding(.vertical, 7)
                    .background(palette.raisedBg.color, in: Capsule())
                    .overlay(Capsule().strokeBorder(palette.plateBorder.color, lineWidth: 1))
                }
            }
            .padding(.horizontal, 18)
        }
    }

    private func yieldedBanner(displayName: String) -> some View {
        HStack(spacing: 8) {
            Image(systemName: "hifispeaker.2.fill")
                .foregroundStyle(palette.sky.color)
            Text("Yielded to \(displayName) display nearby")
                .font(QuackFont.caption())
                .foregroundStyle(palette.inkWhite.color)
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 8)
        .background(palette.raisedBg.color, in: Capsule())
        .overlay(Capsule().strokeBorder(palette.sky.color.opacity(0.5), lineWidth: 1))
    }

    private var pttHintStrip: some View {
        let locking = pttDragOffset.height < -44
        let canceling = pttDragOffset.width < -60
        return HStack(spacing: 12) {
            Label(locking ? "Locked!" : "Slide up to lock", systemImage: locking ? "lock.fill" : "arrow.up")
                .foregroundStyle(locking ? palette.limeCream.color : palette.idleInk.color)
            Text("·")
                .foregroundStyle(palette.plateBorder.color)
            Label(canceling ? "Release to cancel" : "Slide left to cancel", systemImage: "arrow.left")
                .foregroundStyle(canceling ? palette.orange.color : palette.idleInk.color)
        }
        .font(QuackFont.caption())
        .padding(.horizontal, 14)
        .padding(.vertical, 6)
        .background(palette.raisedBg.color, in: Capsule())
    }

    // MARK: - Bottom Liquid Glass Composer, Live Vision & Hold-to-Talk Bar

    private var bottomControls: some View {
        VStack(spacing: 10) {
            if !voice.hasAPIKey {
                Button {
                    showAPIKeySheet = true
                } label: {
                    Label("Add Gemini API Key (Keychain)", systemImage: "key.fill")
                        .font(QuackFont.headline())
                        .frame(maxWidth: .infinity)
                        .padding(.vertical, 12)
                }
                .modifier(QuackProminentButtonModifier(accent: palette.butter.color, ink: palette.butterInk.color))
                .padding(.horizontal, 18)
            } else {
                QuackGlassCluster(spacing: 10) {
                    HStack(spacing: 10) {
                        Button {
                            Task { await voice.toggleCameraVision() }
                        } label: {
                            Image(systemName: voice.isCameraStreaming ? "video.fill" : "camera.viewfinder")
                                .font(.system(size: 17, weight: .semibold))
                                .foregroundStyle(voice.isCameraStreaming ? palette.butter.color : palette.inkWhite.color)
                                .frame(width: 44, height: 44)
                                .modifier(QuackGlassPillModifier(
                                    tint: voice.isCameraStreaming ? palette.butter.color.opacity(0.24) : nil,
                                    fallbackBg: palette.raisedBg.color,
                                    border: palette.plateBorder.color,
                                    effectID: "camera",
                                    namespace: bottomGlassNS
                                ))
                        }
                        .buttonStyle(.plain)
                        .accessibilityLabel(voice.isCameraStreaming ? "Stop Live Vision" : "Start Live Vision")

                        TextField("Ask Quack…", text: $textPrompt)
                            .font(QuackFont.body())
                            .foregroundStyle(palette.inkWhite.color)
                            .submitLabel(.send)
                            .onSubmit { submitTextPrompt() }
                            .padding(.horizontal, 14)
                            .padding(.vertical, 11)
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
                .padding(.horizontal, 18)
            }
        }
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
            .accessibilityLabel(hasText ? "Send" : (voice.phase.isActive ? "Stop" : "Tap or hold to talk"))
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

    // MARK: - Keychain API Key Sheet

    private var apiKeySheet: some View {
        NavigationStack {
            Form {
                Section {
                    SecureField("Gemini API key", text: $apiKeyDraft)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                } header: {
                    Text("Direct Gemini Live API")
                } footer: {
                    Text("Stored only in iOS Keychain on this device. Connects directly from your iPhone to Google's Gemini Live API using the local Rust Quack harness.")
                }

                if let apiKeySaveError {
                    Section {
                        Text(apiKeySaveError)
                            .foregroundStyle(.red)
                    }
                }

                if voice.hasAPIKey && !voice.isDemoMode {
                    Section {
                        Button(role: .destructive) {
                            voice.clearGeminiAPIKey()
                            apiKeyDraft = ""
                            showAPIKeySheet = false
                        } label: {
                            Label("Remove Saved Key", systemImage: "trash")
                        }
                    }
                }
            }
            .navigationTitle("Gemini API Key")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") { showAPIKeySheet = false }
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button("Save") {
                        do {
                            try voice.saveGeminiAPIKey(apiKeyDraft)
                            apiKeySaveError = nil
                            showAPIKeySheet = false
                        } catch {
                            apiKeySaveError = error.localizedDescription
                        }
                    }
                    .disabled(apiKeyDraft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                }
            }
        }
    }

    // MARK: - Helpers

    private func handlePrimaryOrbTap() {
        if !voice.hasAPIKey {
            showAPIKeySheet = true
            return
        }
        switch voice.phase {
        case .speaking:
            voice.interrupt()
        case .listening, .thinking, .connecting:
            voice.stop()
        case .idle, .yielded, .error:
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

private struct QuackProminentButtonModifier: ViewModifier {
    let accent: Color
    let ink: Color

    func body(content: Content) -> some View {
        if #available(iOS 26.0, *) {
            content
                .buttonStyle(.glassProminent)
                .tint(accent)
        } else {
            content
                .foregroundStyle(ink)
                .background(accent, in: Capsule())
        }
    }
}
