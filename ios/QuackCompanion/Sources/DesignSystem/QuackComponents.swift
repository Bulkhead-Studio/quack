// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import QuackKit
import SwiftUI

// MARK: - Role-Typed Bento Card (mirrors crates/spike-ui/ui/design/quack-primitives.slint)

enum QuackBentoRole {
    case panel
    case panelAlt
    case raised
    case cream
    case butter
    case sky
    case orange
    case lime
    case ice

    func background(in p: QuackPaletteTokens) -> Color {
        switch self {
        case .panel: p.panel.color
        case .panelAlt: p.panelAlt.color
        case .raised: p.raisedBg.color
        case .cream: p.cream.color
        case .butter: p.butter.color
        case .sky: p.sky.color
        case .orange: p.orange.color
        case .lime: p.limeCream.color
        case .ice: p.iceBlue.color
        }
    }

    func foreground(in p: QuackPaletteTokens) -> Color {
        switch self {
        case .panel, .panelAlt, .raised: p.inkWhite.color
        case .cream: p.creamInk.color
        case .butter: p.butterInk.color
        case .sky: p.skyInk.color
        case .orange: p.orangeInk.color
        case .lime: p.limeInk.color
        case .ice: p.iceInk.color
        }
    }

    var isBordered: Bool {
        switch self {
        case .panel, .panelAlt, .raised: true
        default: false
        }
    }
}

struct QuackBentoCard<Content: View>: View {
    @Environment(\.quackPalette) private var palette
    @Environment(\.quackStill) private var isStill

    let role: QuackBentoRole
    var radius: CGFloat = QuackTokens.Radii.card
    var padding: CGFloat = 16
    @ViewBuilder let content: () -> Content

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: radius, style: .continuous)
        content()
            .foregroundStyle(role.foreground(in: palette))
            .padding(padding)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(role.background(in: palette), in: shape)
            .overlay {
                if role.isBordered {
                    shape.strokeBorder(palette.tileOutline.color, lineWidth: 1)
                }
            }
            .animation(QuackTokens.Motion.paletteMorph(isStill: isStill), value: palette.id)
    }
}

// MARK: - Zero-Pill Segmented Track

enum QuackTrackTone {
    case sky
    case butter
    case orange
    case cream

    func activeFill(in p: QuackPaletteTokens) -> Color {
        switch self {
        case .sky: p.sky.color
        case .butter: p.butter.color
        case .orange: p.orange.color
        case .cream: p.cream.color
        }
    }

    func activeInk(in p: QuackPaletteTokens) -> Color {
        switch self {
        case .sky: p.skyInk.color
        case .butter: p.butterInk.color
        case .orange: p.orangeInk.color
        case .cream: p.creamInk.color
        }
    }
}

struct QuackSegmentItem<ID: Hashable>: Identifiable {
    let id: ID
    let label: String
    var swatch: Color? = nil
    var systemImage: String? = nil
}

struct QuackSegmentedTrack<ID: Hashable>: View {
    @Environment(\.dynamicTypeSize) private var typeSize
    @Environment(\.quackPalette) private var palette
    @Environment(\.quackStill) private var isStill

    let items: [QuackSegmentItem<ID>]
    let selection: ID
    var tone: QuackTrackTone = .sky
    var keyHeight: CGFloat = 38
    let onSelect: (ID) -> Void

    var body: some View {
        let trackShape = RoundedRectangle(cornerRadius: QuackTokens.Radii.track, style: .continuous)
        let keyShape = RoundedRectangle(cornerRadius: QuackTokens.Radii.key, style: .continuous)

        let stacked = typeSize.isAccessibilitySize || (typeSize >= .xxLarge && items.count > 3)
        let layout = stacked ? AnyLayout(VStackLayout(spacing: 2)) : AnyLayout(HStackLayout(spacing: 2))
        layout {
            ForEach(items) { item in
                let isSelected = item.id == selection
                Button {
                    if !isSelected {
                        onSelect(item.id)
                    }
                } label: {
                    Group {
                        if let systemImage = item.systemImage {
                            VStack(spacing: 3) {
                                Image(systemName: systemImage)
                                    .font(.system(size: 14, weight: isSelected ? .bold : .medium))
                                Text(item.label)
                                    .font(QuackFont.eyebrow())
                                    .lineLimit(stacked ? nil : 2)
                                    .multilineTextAlignment(.center)
                                    .minimumScaleFactor(0.85)
                            }
                        } else {
                            HStack(spacing: 6) {
                                if let swatch = item.swatch {
                                    RoundedRectangle(cornerRadius: 2.5, style: .continuous)
                                        .fill(swatch)
                                        .frame(width: 10, height: 10)
                                        .overlay(
                                            RoundedRectangle(cornerRadius: 2.5, style: .continuous)
                                                .strokeBorder(
                                                    isSelected
                                                        ? tone.activeInk(in: palette).opacity(0.45)
                                                        : Color.black.opacity(0.28),
                                                    lineWidth: 1
                                                )
                                        )
                                }
                                Text(item.label)
                                    .font(QuackFont.keyLabel())
                                    .lineLimit(stacked ? nil : 2)
                                    .multilineTextAlignment(.center)
                                    .minimumScaleFactor(0.8)
                            }
                        }
                    }
                    .foregroundStyle(isSelected ? tone.activeInk(in: palette) : palette.idleInk.color)
                    .frame(maxWidth: .infinity)
                    .padding(.horizontal, 3)
                    .frame(minHeight: keyHeight)
                    .background(isSelected ? tone.activeFill(in: palette) : .clear, in: keyShape)
                    .overlay {
                        if isSelected && (palette.id == .night || palette.id.isLight) {
                            keyShape.strokeBorder(tone.activeInk(in: palette), lineWidth: 1.5)
                        }
                    }
                    .frame(minHeight: 44)
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityAddTraits(isSelected ? [.isSelected] : [])
            }
        }
        .padding(.horizontal, 3)
        .padding(.vertical, keyHeight >= 44 ? 3 : 0)
        .background(
            palette.trackBg.color
                .padding(.vertical, keyHeight >= 44 ? 0 : max(0, (44 - keyHeight) / 2 - 3))
                .clipShape(trackShape)
        )
        .overlay(
            trackShape
                .strokeBorder(palette.trackBorder.color, lineWidth: 1)
                .padding(.vertical, keyHeight >= 44 ? 0 : max(0, (44 - keyHeight) / 2 - 3))
        )
        .animation(QuackTokens.Motion.press(isStill: isStill), value: selection)
        .sensoryFeedback(.selection, trigger: selection)
    }
}

// MARK: - Tactile Zero-Pill Action Button

enum QuackButtonTone {
    case butter
    case sky
    case dark
    case panel
    case danger
}

struct QuackActionButton: View {
    @Environment(\.dynamicTypeSize) private var dynamicTypeSize
    @Environment(\.quackPalette) private var palette
    @Environment(\.quackStill) private var isStill

    let title: String
    var systemImage: String? = nil
    var tone: QuackButtonTone = .butter
    var fullWidth: Bool = false
    var compact: Bool = false
    var minWidth: CGFloat? = nil
    var isLoading: Bool = false
    var isDisabled: Bool = false
    let action: () -> Void

    var body: some View {
        Button(action: action) {
            HStack(spacing: title.isEmpty ? 0 : 6) {
                if isLoading {
                    ProgressView()
                        .controlSize(.small)
                        .tint(foregroundColor)
                } else if let systemImage {
                    Image(systemName: systemImage)
                        .font(.system(size: compact ? 13 : 14, weight: .semibold))
                }
                if !title.isEmpty {
                    Text(title)
                        .font(compact ? QuackFont.caption() : QuackFont.keyLabel())
                        .lineLimit(dynamicTypeSize.isAccessibilitySize ? nil : 2)
                        .multilineTextAlignment(.center)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
            .foregroundStyle(foregroundColor)
            .padding(.horizontal, title.isEmpty ? 11 : (compact ? 12 : 16))
            .frame(minWidth: minWidth ?? (title.isEmpty ? 44 : nil), minHeight: 44)
            .frame(maxWidth: fullWidth ? .infinity : nil)
            .background(backgroundColor, in: RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous))
            .overlay {
                if let border = borderColor {
                    RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous)
                        .strokeBorder(border, lineWidth: 1)
                }
            }
            .opacity(isDisabled ? 0.45 : 1.0)
            .frame(minWidth: max(44, minWidth ?? 0), minHeight: 44)
            .contentShape(Rectangle())
        }
        .buttonStyle(QuackPressButtonStyle(isStill: isStill))
        .disabled(isDisabled || isLoading)
    }

    private var backgroundColor: Color {
        switch tone {
        case .butter: palette.butter.color
        case .sky: palette.sky.color
        case .dark: palette.plateUpper.color
        case .panel: palette.raisedBg.color
        case .danger: QuackTokens.Semantic.danger.color.opacity(0.18)
        }
    }

    private var foregroundColor: Color {
        switch tone {
        case .butter: palette.butterInk.color
        case .sky: palette.skyInk.color
        case .dark: palette.id == .night ? palette.creamInk.color : palette.cream.color
        case .panel: palette.inkWhite.color
        case .danger: QuackTokens.Semantic.danger.color
        }
    }

    private var borderColor: Color? {
        switch tone {
        case .panel: palette.ruleTop.color
        case .dark: palette.plateBorder.color
        case .danger: QuackTokens.Semantic.danger.color.opacity(0.35)
        case .butter, .sky: palette.id == .night || palette.id.isLight ? foregroundColor : nil
        }
    }
}

struct QuackPressButtonStyle: ButtonStyle {
    let isStill: Bool

    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .scaleEffect(configuration.isPressed ? 0.975 : 1.0)
            .animation(QuackTokens.Motion.press(isStill: isStill), value: configuration.isPressed)
    }
}

// MARK: - Split-Flap Pairing Code Plate

struct QuackSplitFlapCode: View {
    @Environment(\.quackPalette) private var palette
    let leftGroup: String
    let rightGroup: String

    var body: some View {
        HStack(spacing: 12) {
            QuackFlapPlate(text: leftGroup, ink: palette.plateAccent.color)
            QuackFlapPlate(text: rightGroup, ink: palette.plateAccent.color)
        }
        .frame(maxWidth: 400)
        .environment(\.layoutDirection, .leftToRight)
        .accessibilityElement(children: .ignore)
        .accessibilityLabel("Verification code")
        .accessibilityValue((leftGroup + rightGroup).map(String.init).joined(separator: " "))
    }
}

struct QuackFlapPlate: View {
    @Environment(\.quackPalette) private var palette
    let text: String
    let ink: Color
    var size: CGFloat = 40

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: QuackTokens.Radii.plate, style: .continuous)
        return ZStack {
            VStack(spacing: 0) {
                palette.plateUpper.color
                palette.plateHinge.color.frame(height: 2)
                palette.plateLower.color
            }
            Text(text)
                .font(QuackFont.tabular(size, bold: true))
                .tracking(text.count > 2 ? 3.5 : 0)
                .lineLimit(1)
                .minimumScaleFactor(0.65)
                .foregroundStyle(ink)
            palette.plateHinge.color.frame(height: 1)
        }
        .frame(maxWidth: .infinity)
        .frame(height: 88)
        .clipShape(shape)
        .overlay(shape.strokeBorder(palette.plateBorder.color, lineWidth: 1))
    }
}

// MARK: - Stamp Badge & Helpers (Zero-Pill)

struct QuackStampBadge: View {
    @Environment(\.quackPalette) private var palette
    let text: String
    var color: Color? = nil

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: QuackTokens.Radii.stamp, style: .continuous)
        Text(text)
            .font(QuackFont.tabular(11, bold: true))
            .lineLimit(1)
            .fixedSize(horizontal: true, vertical: false)
            .foregroundStyle(color ?? palette.idleInk.color)
            .padding(.horizontal, 7)
            .padding(.vertical, 3.5)
            .background(palette.trackBg.color, in: shape)
            .overlay(shape.strokeBorder(palette.trackBorder.color, lineWidth: 1))
    }
}

struct QuackSectionEyebrow: View {
    @Environment(\.quackPalette) private var palette
    let title: String
    var color: Color? = nil

    var body: some View {
        Text(title.uppercased())
            .font(QuackFont.eyebrow())
            .tracking(0.9)
            .foregroundStyle(color ?? palette.idleInk.color)
    }
}

struct QuackLiveDot: View {
    let color: Color
    var size: CGFloat = 8

    var body: some View {
        Circle()
            .fill(color)
            .frame(width: size, height: size)
    }
}

struct QuackSliderRow: View {
    @Environment(\.quackPalette) private var palette

    let label: String
    let systemImage: String
    @Binding var value: Double
    let range: ClosedRange<Double>
    let tint: Color
    var showsReadout = true
    var controlName: String? = nil
    var onLiveChange: ((Int) -> Void)? = nil
    var onEditingChanged: ((Bool) -> Void)? = nil
    let onCommit: (Int) -> Void

    @State private var isDragging = false
    @State private var lastSentValue: Int?
    @State private var lastSentAt: Date = .distantPast

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            if showsReadout {
                HStack {
                    Label {
                        Text(label)
                            .font(QuackFont.eyebrow())
                            .tracking(0.8)
                            .foregroundStyle(palette.idleInk.color)
                    } icon: {
                        Image(systemName: systemImage)
                            .font(.system(size: 12, weight: .semibold))
                            .foregroundStyle(palette.idleInk.color)
                    }
                    Spacer()
                    Text("\(Int(value.rounded()))%")
                        .font(QuackFont.tabular(13, bold: true))
                        .foregroundStyle(palette.inkWhite.color)
                }
            }

            Slider(value: $value, in: range, step: 1) { editing in
                isDragging = editing
                onEditingChanged?(editing)
                if !editing {
                    let committed = Int(value.rounded())
                    lastSentValue = committed
                    lastSentAt = Date()
                    onCommit(committed)
                }
            }
            .tint(tint)
            .frame(minHeight: 44)
            .contentShape(Rectangle())
            .accessibilityLabel(controlName ?? label)
            .accessibilityValue("\(Int(value.rounded())) percent")
            .onChange(of: value) { _, newVal in
                guard isDragging, let onLiveChange else { return }
                let rounded = Int(newVal.rounded())
                let now = Date()
                if rounded != lastSentValue && now.timeIntervalSince(lastSentAt) >= 0.12 {
                    lastSentValue = rounded
                    lastSentAt = now
                    onLiveChange(rounded)
                }
            }
        }
    }
}

struct QuackInlineNotice: View {
    @Environment(\.quackPalette) private var palette
    let message: String
    var isError: Bool = false
    var onDismiss: (() -> Void)? = nil

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: QuackTokens.Radii.track, style: .continuous)
        let accent = isError ? QuackTokens.Semantic.danger.color : QuackTokens.Semantic.ok.color
        HStack(spacing: 10) {
            Image(systemName: isError ? "exclamationmark.triangle.fill" : "checkmark.circle.fill")
                .font(.system(size: 14, weight: .semibold))
                .foregroundStyle(accent)
            Text(message)
                .font(QuackFont.caption())
                .foregroundStyle(palette.inkWhite.color)
                .fixedSize(horizontal: false, vertical: true)
            Spacer(minLength: 4)
            if let onDismiss {
                Button {
                    onDismiss()
                } label: {
                    Image(systemName: "xmark")
                        .font(.system(size: 11, weight: .bold))
                        .foregroundStyle(palette.idleInk.color)
                        .padding(6)
                }
                .buttonStyle(.plain)
            }
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 10)
        .background(palette.raisedBg.color, in: shape)
        .overlay(shape.strokeBorder(accent.opacity(0.45), lineWidth: 1))
    }
}

/// Full-width progressive-disclosure row for unit workspace destinations.
/// Adapts cleanly to large accessibility Dynamic Type sizes by stacking value below title.
struct QuackDestinationRow: View {
    @Environment(\.quackPalette) private var palette
    @Environment(\.dynamicTypeSize) private var dynamicTypeSize

    let title: String
    let systemImage: String
    var iconTint: Color? = nil
    var value: String? = nil
    var isWarning: Bool = false
    var showChevron: Bool = true

    var body: some View {
        let content = Group {
            if dynamicTypeSize.isAccessibilitySize {
                VStack(alignment: .leading, spacing: 4) {
                    HStack(spacing: 12) {
                        rowIcon
                        Text(title)
                            .font(QuackFont.body())
                            .foregroundStyle(palette.inkWhite.color)
                        Spacer(minLength: 6)
                        if showChevron {
                            chevron
                        }
                    }
                    if let value, !value.isEmpty {
                        Text(value)
                            .font(QuackFont.caption())
                            .foregroundStyle(isWarning ? QuackTokens.Semantic.warn.color : palette.idleInk.color)
                            .padding(.leading, 36)
                    }
                }
            } else {
                HStack(spacing: 12) {
                    rowIcon
                    Text(title)
                        .font(QuackFont.body())
                        .foregroundStyle(palette.inkWhite.color)
                        .lineLimit(1)
                    Spacer(minLength: 8)
                    if let value, !value.isEmpty {
                        Text(value)
                            .font(QuackFont.caption())
                            .fontWeight(isWarning ? .semibold : .regular)
                            .foregroundStyle(isWarning ? QuackTokens.Semantic.warn.color : palette.idleInk.color)
                            .lineLimit(1)
                            .truncationMode(.tail)
                    }
                    if showChevron {
                        chevron
                    }
                }
            }
        }
        return content
            .padding(.vertical, dynamicTypeSize.isAccessibilitySize ? 9 : 0)
            .frame(minHeight: 48)
            .contentShape(Rectangle())
    }

    private var rowIcon: some View {
        Image(systemName: systemImage)
            .font(.system(size: 15, weight: .semibold))
            .foregroundStyle(isWarning ? QuackTokens.Semantic.warn.color : (iconTint ?? palette.panelAccent.color))
            .frame(width: 24, alignment: .center)
    }

    private var chevron: some View {
        Image(systemName: "chevron.right")
            .font(.system(size: 11, weight: .semibold))
            .foregroundStyle(palette.idleInk.color)
    }
}

extension View {
    /// Bound single-column lists and forms without narrowing the page background.
    func quackReadingColumn() -> some View {
        frame(maxWidth: 740).frame(maxWidth: .infinity)
    }
}

/// Keep labels near their controls on iPad. AnyLayout keeps edits in place on
/// rotation, in Split View and when larger text needs a single reading order.
struct QuackRoomPage<Primary: View, Secondary: View>: View {
    @Environment(\.quackPalette) private var palette
    @Environment(\.dynamicTypeSize) private var typeSize
    let coordinator: FlockCoordinator
    var showsPrimary = true
    @ViewBuilder let primary: () -> Primary
    @ViewBuilder let secondary: () -> Secondary

    var body: some View {
        GeometryReader { viewport in
            let wide = showsPrimary && viewport.size.width >= 860 && !typeSize.isAccessibilitySize
            let columns = wide
                ? AnyLayout(HStackLayout(alignment: .top, spacing: 18))
                : AnyLayout(VStackLayout(alignment: .leading, spacing: 14))
            ScrollView {
                VStack(alignment: .leading, spacing: 14) {
                    QuackCoordinatorNotices(coordinator: coordinator)
                    columns {
                        if showsPrimary {
                            VStack(alignment: .leading, spacing: 14, content: primary)
                                .frame(maxWidth: .infinity, alignment: .leading)
                        }
                        VStack(alignment: .leading, spacing: 14, content: secondary)
                            .frame(maxWidth: .infinity, alignment: .leading)
                    }
                }
                .frame(maxWidth: wide ? 1080 : 704)
                .padding(.horizontal, 18)
                .padding(.top, 14)
                .padding(.bottom, 24)
                .frame(maxWidth: .infinity)
            }
        }
        .background(palette.screenBg.color.ignoresSafeArea())
    }
}

/// Shared coordinator notice/error banner stack for pushed workspace detail views.
struct QuackCoordinatorNotices: View {
    @Bindable var coordinator: FlockCoordinator

    var body: some View {
        VStack(spacing: 8) {
            if let notice = coordinator.statusNotice {
                QuackInlineNotice(message: notice) {
                    coordinator.statusNotice = nil
                }
            }
            if let error = coordinator.errorMessage {
                QuackInlineNotice(message: error, isError: true) {
                    coordinator.errorMessage = nil
                }
            }
        }
    }
}

// MARK: - Vector Brand & Service Icons

struct QuackBrandIcon: View {
    @Environment(\.quackPalette) private var palette

    let assetName: String
    var size: CGFloat = 20
    var tint: Color? = nil
    var framed: Bool = false

    var body: some View {
        let icon = Image(assetName)
            .resizable()
            .scaledToFit()
            .frame(width: size, height: size)
            .foregroundStyle(tint ?? palette.inkWhite.color)

        if framed {
            let boxSize = max(size + 14, 34)
            let shape = RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous)
            ZStack {
                shape
                    .fill(palette.raisedBg.color)
                    .frame(width: boxSize, height: boxSize)
                icon
            }
            .overlay(shape.strokeBorder(palette.ruleTop.color, lineWidth: 1))
        } else {
            icon
        }
    }

    static func aiAssetName(for providerId: String) -> String? {
        switch providerId.lowercased() {
        case "gemini", "google", "google_gemini": "brand-gemini"
        case "openai", "openai_codex", "chatgpt": "brand-openai"
        case "xai", "xai_oauth", "xai_grok", "grok": "brand-grok"
        case "anthropic", "claude": "brand-anthropic"
        case "openrouter": "brand-openrouter"
        default: nil
        }
    }

    static func musicAssetName(for providerId: String) -> String? {
        switch providerId.lowercased() {
        case "spotify": "brand-spotify"
        case "youtube_music", "ytmusic": "brand-youtube-music"
        case "youtube": "brand-youtube"
        case "apple_music", "applemusic": "brand-apple-music"
        default: nil
        }
    }
}

struct QuackIconBadge: View {
    @Environment(\.quackPalette) private var palette

    let systemImage: String
    var tint: Color? = nil
    var size: CGFloat = 34

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: QuackTokens.Radii.control, style: .continuous)
        ZStack {
            shape
                .fill(palette.raisedBg.color)
                .frame(width: size, height: size)
            Image(systemName: systemImage)
                .font(.system(size: size * 0.44, weight: .semibold))
                .foregroundStyle(tint ?? palette.warmAccent.color)
        }
        .overlay(shape.strokeBorder(palette.ruleTop.color, lineWidth: 1))
    }
}

struct QuackRouteBadge: View {
    @Environment(\.quackPalette) private var palette

    let route: UnitRoute?
    var showLatency: Bool = false

    var body: some View {
        let kind = route?.kind ?? .lan
        HStack(spacing: 4) {
            if kind == .tailscale {
                QuackBrandIcon(assetName: "brand-tailscale", size: 11, tint: palette.panelAccent.color)
            } else {
                Image(systemName: kind == .lan ? "wifi" : "lock.fill")
                    .font(.system(size: 10.5, weight: .semibold))
                    .foregroundStyle(kind == .lan ? palette.idleInk.color : palette.panelAccent.color)
            }
            if showLatency, let ms = route?.lastLatencyMs {
                Text("\(ms)ms")
                    .font(QuackFont.tabular(10.5, bold: false))
                    .foregroundStyle(palette.idleInk.color)
            }
        }
        .accessibilityElement(children: .combine)
        .accessibilityLabel(kind.shortLabel)
    }
}

/// Circular iOS 26/27 Liquid Glass toolbar/header control with crisp circle fallback on iOS 17–25.
struct QuackCircularGlassButtonModifier: ViewModifier {
    let fallbackBg: Color
    let border: Color

    func body(content: Content) -> some View {
        if #available(iOS 26.0, *) {
            content
                .glassEffect(.regular.interactive(), in: Circle())
        } else {
            content
                .background(fallbackBg, in: Circle())
                .overlay(Circle().strokeBorder(border, lineWidth: 1))
        }
    }
}
