// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import QuackKit
import SwiftUI

/// One preview for New Home, Home Defaults and a single room. Selections stay local
/// until the parent commits them. Only the preview adopts the proposed palette.
struct ClockLookPicker: View {
    @Binding var face: QuackClockFace
    @Binding var colors: QuackPaletteID

    var body: some View {
        VStack(spacing: 10) {
            TimelineView(.everyMinute) { context in
                preview(at: context.date)
                    .accessibilityElement(children: .ignore)
                    .accessibilityLabel("\(face.displayName) clock, \(colors.displayName)")
                    .accessibilityValue(Text(context.date, style: .time))
            }
            QuackSegmentedTrack(
                items: QuackClockFace.allCases.map { QuackSegmentItem(id: $0, label: $0.displayName) },
                selection: face, tone: .butter
            ) { face = $0 }
            QuackSegmentedTrack(
                items: [
                    QuackSegmentItem(id: QuackPaletteID.citrus, label: "Citrus", swatch: QuackTokens.citrus.orange.color),
                    QuackSegmentItem(id: QuackPaletteID.alabaster, label: "Alabaster", swatch: QuackTokens.alabaster.cream.color),
                    QuackSegmentItem(id: QuackPaletteID.lagoon, label: "Lagoon", swatch: QuackTokens.lagoon.sky.color)
                ],
                selection: colors, tone: .butter
            ) { colors = $0 }
        }
    }

    private func preview(at date: Date) -> some View {
        let palette = QuackTokens.palette(face == .night ? .night : colors)
        let components = Calendar.current.dateComponents([.hour, .minute], from: date)
        let hour = components.hour ?? 0
        let minute = components.minute ?? 0
        let hh = String(format: "%02d", hour)
        let mm = String(format: "%02d", minute)
        return ZStack {
            switch face {
            case .flip, .night:
                HStack(spacing: 6) {
                    QuackFlapPlate(text: hh, ink: palette.clockCyan.color, size: 56)
                    QuackFlapPlate(text: mm, ink: palette.clockMin.color, size: 56)
                }
                .frame(maxWidth: 360)
            case .minimal:
                HStack(spacing: 0) {
                    Text(hh).foregroundStyle(palette.clockCyan.color)
                    Text(":").foregroundStyle(palette.clockMin.color.opacity(0.65))
                    Text(mm).foregroundStyle(palette.clockMin.color)
                }
                .font(QuackFont.tabular(48, bold: false))
                .lineLimit(1)
                .minimumScaleFactor(0.55)
                .padding(.horizontal, 16)
                .padding(.vertical, 6)
                .background(palette.minimalClockSurface.color,
                            in: RoundedRectangle(cornerRadius: QuackTokens.Radii.plate, style: .continuous))
            case .analog:
                ZStack {
                    Circle().fill(palette.plateUpper.color)
                        .overlay(Circle().strokeBorder(palette.plateBorder.color, lineWidth: 1))
                    ForEach(0..<12) { tick in
                        Capsule().fill(palette.clockMin.color.opacity(tick.isMultiple(of: 3) ? 1 : 0.55))
                            .frame(width: 2, height: 5)
                            .offset(y: -39)
                            .rotationEffect(.degrees(Double(tick * 30)))
                    }
                    Capsule().fill(palette.clockCyan.color)
                        .frame(width: 5, height: 25).offset(y: -11)
                        .rotationEffect(.degrees(Double(hour % 12) * 30 + Double(minute) / 2))
                    Capsule().fill(palette.clockMin.color)
                        .frame(width: 3, height: 35).offset(y: -16)
                        .rotationEffect(.degrees(Double(minute * 6)))
                    Circle().fill(palette.orange.color).frame(width: 6, height: 6)
                }
                .frame(width: 88, height: 88)
            }
        }
        .frame(maxWidth: .infinity, minHeight: 88)
        .padding(8)
        .background(palette.screenBg.color,
                    in: RoundedRectangle(cornerRadius: QuackTokens.Radii.plate, style: .continuous))
        .environment(\.quackPalette, palette)
        .environment(\.layoutDirection, .leftToRight)
    }
}
