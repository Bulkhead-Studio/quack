// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import QuackKit
import SwiftUI

/// Native Quack iOS voice surface driven by the local Rust `quack-mobile-ffi` harness
/// and Apple's iOS 26/27 Liquid Glass design language.
struct QuackVoiceView: View {
    @Environment(\.quackPalette) private var palette
    @Environment(\.quackStill) private var isStill
    @Environment(\.dismiss) private var dismiss

    @Bindable var voice: QuackVoiceController
    let onSyncHome: () -> Void
    let onOpenLicenses: () -> Void

    @State private var textPrompt = ""
    @State private var showAPIKeySheet = false
    @State private var apiKeyDraft = ""
    @State private var apiKeySaveError: String?

    var body: some View {
        NavigationStack {
            ZStack {
                palette.screenBg.color
                    .ignoresSafeArea()

                VStack(spacing: 18) {
                    topStatusStrip

                    Spacer(minLength: 12)

                    orbStage

                    captionStage

                    if !voice.toolBadges.isEmpty {
                        toolBadgesRow
                    }

                    if let yielded = voice.yieldedByDisplayName {
                        yieldedBanner(displayName: yielded)
                    }

                    if let error = voice.errorMessage {
                        QuackInlineNotice(message: error, isError: true) {
                            voice.stop()
                        }
                        .padding(.horizontal, 18)
                    }

                    Spacer(minLength: 12)

                    bottomControls
                }
                .padding(.top, 10)
                .padding(.bottom, 16)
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
        .sensoryFeedback(.impact(weight: .medium), trigger: voice.phase)
    }

    // MARK: - Top Proximity & Sync Strip

    private var topStatusStrip: some View {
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
                .modifier(QuackGlassPillModifier(tint: proximityTint, fallbackBg: palette.raisedBg.color, border: palette.plateBorder.color))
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
                    .modifier(QuackGlassPillModifier(tint: nil, fallbackBg: palette.raisedBg.color, border: palette.plateBorder.color))
                }
                .buttonStyle(.plain)
            }
        }
        .padding(.horizontal, 18)
    }

    private var proximityIcon: String {
        if voice.proximity.audioRoute.isPersonalRoute {
            return voice.proximity.audioRoute == .bluetoothCar ? "car.fill" : "airpodspro"
        }
        if voice.proximity.willYieldSoundToNearbyDisplay {
            return "hifispeaker.fill"
        }
        return "iphone"
    }

    private var proximityLabel: String {
        if voice.proximity.audioRoute.isPersonalRoute {
            return "\(voice.proximity.audioRoute.shortLabel) · iPhone"
        }
        if let nearby = voice.proximity.nearbyDisplay, nearby.isLAN {
            if voice.proximity.preferNearbyDisplayForSound {
                return "Sounds → \(nearby.friendlyName)"
            }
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

    // MARK: - Reactive Duck / Voice Orb

    private var orbStage: some View {
        let pulse = isStill ? 1.0 : (1.0 + voice.micLevel * 0.14)
        return VStack(spacing: 14) {
            Button {
                handlePrimaryOrbTap()
            } label: {
                ZStack {
                    Circle()
                        .fill(orbGlowColor.opacity(voice.phase.isActive ? 0.24 : 0.08))
                        .frame(width: 176, height: 176)
                        .scaleEffect(pulse)
                        .animation(.spring(duration: 0.22, bounce: 0.25), value: pulse)

                    Circle()
                        .fill(palette.raisedBg.color)
                        .frame(width: 124, height: 124)
                        .overlay(
                            Circle()
                                .strokeBorder(orbGlowColor, lineWidth: voice.phase.isActive ? 2.5 : 1.2)
                        )
                        .modifier(QuackGlassCircleModifier(tint: orbGlowColor.opacity(0.22)))

                    QuackMonolithMark()
                        .fill(orbGlowColor)
                        .frame(width: 52, height: 52)
                        .symbolEffect(.pulse, isActive: !isStill && voice.phase.isActive)
                }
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
        switch voice.phase {
        case .idle:
            return voice.hasAPIKey ? "Tap to talk" : "Set Gemini API key"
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

    // MARK: - Live EN/HE/RU Captions & Tool Pills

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
        .frame(minHeight: 68)
    }

    private var toolBadgesRow: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 8) {
                ForEach(voice.toolBadges) { badge in
                    HStack(spacing: 6) {
                        Image(systemName: badge.isCompleted ? (badge.succeeded ? "checkmark.circle.fill" : "exclamationmark.circle.fill") : "gearshape.fill")
                            .font(.system(size: 12, weight: .semibold))
                            .foregroundStyle(badge.succeeded ? palette.limeCream.color : palette.orange.color)
                        Text(badge.displayLabel)
                            .font(QuackFont.caption())
                            .foregroundStyle(palette.inkWhite.color)
                    }
                    .padding(.horizontal, 12)
                    .padding(.vertical, 6)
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

    // MARK: - Bottom Prompt & Action Controls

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
                HStack(spacing: 10) {
                    TextField("Ask Quack…", text: $textPrompt)
                        .font(QuackFont.body())
                        .foregroundStyle(palette.inkWhite.color)
                        .submitLabel(.send)
                        .onSubmit { submitTextPrompt() }
                        .padding(.horizontal, 14)
                        .padding(.vertical, 11)
                        .background(palette.raisedBg.color, in: Capsule())
                        .overlay(Capsule().strokeBorder(palette.plateBorder.color, lineWidth: 1))

                    Button {
                        if !textPrompt.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                            submitTextPrompt()
                        } else if voice.phase.isActive {
                            voice.stop()
                        } else {
                            Task { await voice.startTurn(trigger: "tap") }
                        }
                    } label: {
                        Image(systemName: actionButtonSymbol)
                            .font(.system(size: 18, weight: .semibold))
                            .foregroundStyle(voice.phase.isActive ? palette.orangeInk.color : palette.butterInk.color)
                            .frame(width: 44, height: 44)
                    }
                    .modifier(QuackProminentButtonModifier(
                        accent: voice.phase.isActive ? palette.orange.color : palette.butter.color,
                        ink: voice.phase.isActive ? palette.orangeInk.color : palette.butterInk.color
                    ))
                    .accessibilityLabel(voice.phase.isActive ? "Stop" : "Send or Talk")
                }
                .padding(.horizontal, 18)
            }
        }
    }

    private var actionButtonSymbol: String {
        if !textPrompt.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            return "arrow.up"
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

// MARK: - iOS 26/27 Liquid Glass Modifiers (with clean iOS 17–25 fallback)

private struct QuackGlassPillModifier: ViewModifier {
    let tint: Color?
    let fallbackBg: Color
    let border: Color

    func body(content: Content) -> some View {
        if #available(iOS 26.0, *) {
            if let tint {
                content.glassEffect(.regular.tint(tint).interactive(), in: .capsule)
            } else {
                content.glassEffect(.regular.interactive(), in: .capsule)
            }
        } else {
            content
                .background(fallbackBg, in: Capsule())
                .overlay(Capsule().strokeBorder(border, lineWidth: 1))
        }
    }
}

private struct QuackGlassCircleModifier: ViewModifier {
    let tint: Color

    func body(content: Content) -> some View {
        if #available(iOS 26.0, *) {
            content.glassEffect(.regular.tint(tint).interactive(), in: .circle)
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
