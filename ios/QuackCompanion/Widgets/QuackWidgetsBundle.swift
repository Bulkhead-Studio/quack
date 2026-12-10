// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import ActivityKit
import AppIntents
import QuackKit
import SwiftUI
import WidgetKit

@main
struct QuackWidgetsBundle: WidgetBundle {
    var body: some Widget {
        QuackVoiceLiveActivity()
        if #available(iOS 18.0, *) {
            TalkToQuackControl()
        }
    }
}

// MARK: - Dynamic Island & Lock Screen Voice Live Activity

struct QuackVoiceLiveActivity: Widget {
    var body: some WidgetConfiguration {
        ActivityConfiguration(for: QuackVoiceActivityAttributes.self) { context in
            lockScreenBanner(state: context.state)
                .activityBackgroundTint(Color(red: 0.08, green: 0.08, blue: 0.10).opacity(0.92))
                .activitySystemActionForegroundColor(.white)
        } dynamicIsland: { context in
            DynamicIsland {
                DynamicIslandExpandedRegion(.leading) {
                    HStack(spacing: 6) {
                        Image(systemName: phaseSymbol(for: context.state.phase))
                            .font(.system(size: 16, weight: .semibold))
                            .foregroundStyle(phaseTint(for: context.state.phase))
                        Text(phaseLabel(for: context.state.phase))
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(.white)
                    }
                    .padding(.leading, 4)
                }

                DynamicIslandExpandedRegion(.trailing) {
                    if let endDate = context.state.activeTimerEndDate, endDate > Date() {
                        Text(timerInterval: Date()...endDate, countsDown: true)
                            .font(.caption.monospacedDigit().weight(.bold))
                            .foregroundStyle(Color(red: 0.96, green: 0.84, blue: 0.36))
                            .padding(.trailing, 4)
                    } else {
                        Text(context.state.delegatedDisplayName.map { "→ \($0)" } ?? context.state.routeLabel)
                            .font(.caption2.weight(.medium))
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                            .padding(.trailing, 4)
                    }
                }

                DynamicIslandExpandedRegion(.bottom) {
                    HStack(spacing: 10) {
                        Text(context.state.subtitle)
                            .font(.subheadline.weight(.medium))
                            .foregroundStyle(.white)
                            .lineLimit(2)
                            .frame(maxWidth: .infinity, alignment: .leading)

                        if let stopURL = URL(string: "quack://voice-stop") {
                            Link(destination: stopURL) {
                                Image(systemName: "stop.fill")
                                    .font(.system(size: 12, weight: .bold))
                                    .foregroundStyle(.black)
                                    .frame(width: 30, height: 30)
                                    .background(Color(red: 0.97, green: 0.48, blue: 0.25), in: Circle())
                            }
                        }
                    }
                    .padding(.horizontal, 6)
                    .padding(.top, 2)
                }
            } compactLeading: {
                Image(systemName: phaseSymbol(for: context.state.phase))
                    .font(.system(size: 13, weight: .semibold))
                    .foregroundStyle(phaseTint(for: context.state.phase))
            } compactTrailing: {
                if let endDate = context.state.activeTimerEndDate, endDate > Date() {
                    Text(timerInterval: Date()...endDate, countsDown: true)
                        .font(.caption2.monospacedDigit().weight(.bold))
                        .foregroundStyle(Color(red: 0.96, green: 0.84, blue: 0.36))
                        .frame(maxWidth: 44)
                } else {
                    Image(systemName: routeSymbol(for: context.state))
                        .font(.system(size: 12, weight: .semibold))
                        .foregroundStyle(.secondary)
                }
            } minimal: {
                Image(systemName: phaseSymbol(for: context.state.phase))
                    .font(.system(size: 12, weight: .semibold))
                    .foregroundStyle(phaseTint(for: context.state.phase))
            }
            .widgetURL(URL(string: "quack://voice?trigger=island"))
        }
    }

    private func lockScreenBanner(state: QuackVoiceActivityAttributes.ContentState) -> some View {
        HStack(spacing: 12) {
            ZStack {
                Circle()
                    .fill(phaseTint(for: state.phase).opacity(0.20))
                    .frame(width: 38, height: 38)
                Image(systemName: phaseSymbol(for: state.phase))
                    .font(.system(size: 16, weight: .semibold))
                    .foregroundStyle(phaseTint(for: state.phase))
            }

            VStack(alignment: .leading, spacing: 3) {
                HStack(spacing: 6) {
                    Text("Quack · \(phaseLabel(for: state.phase))")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(.secondary)
                    if let endDate = state.activeTimerEndDate, endDate > Date() {
                        Text(timerInterval: Date()...endDate, countsDown: true)
                            .font(.caption.monospacedDigit().weight(.bold))
                            .foregroundStyle(Color(red: 0.96, green: 0.84, blue: 0.36))
                    }
                }
                Text(state.subtitle)
                    .font(.subheadline.weight(.medium))
                    .foregroundStyle(.white)
                    .lineLimit(2)
            }
            .frame(maxWidth: .infinity, alignment: .leading)

            if let stopURL = URL(string: "quack://voice-stop") {
                Link(destination: stopURL) {
                    Image(systemName: "stop.fill")
                        .font(.system(size: 12, weight: .bold))
                        .foregroundStyle(.black)
                        .frame(width: 32, height: 32)
                        .background(Color(red: 0.97, green: 0.48, blue: 0.25), in: Circle())
                }
            }
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 12)
    }

    private func phaseSymbol(for phase: String) -> String {
        switch phase {
        case "listening": "waveform"
        case "thinking", "connecting": "sparkles"
        case "speaking": "speaker.wave.2.fill"
        case "yielded": "hifispeaker.2.fill"
        default: "waveform.circle.fill"
        }
    }

    private func phaseLabel(for phase: String) -> String {
        switch phase {
        case "listening": "Listening"
        case "thinking": "Thinking"
        case "connecting": "Connecting"
        case "speaking": "Speaking"
        case "yielded": "Nearby"
        default: "Active"
        }
    }

    private func phaseTint(for phase: String) -> Color {
        switch phase {
        case "listening": Color(red: 0.96, green: 0.84, blue: 0.36)
        case "thinking", "connecting", "yielded": Color(red: 0.45, green: 0.78, blue: 0.98)
        case "speaking": Color(red: 0.76, green: 0.94, blue: 0.56)
        default: Color(red: 0.97, green: 0.48, blue: 0.25)
        }
    }

    private func routeSymbol(for state: QuackVoiceActivityAttributes.ContentState) -> String {
        if state.delegatedDisplayName != nil { return "hifispeaker.fill" }
        if state.routeLabel == "Headphones" { return "airpodspro" }
        if state.routeLabel == "Car" { return "car.fill" }
        return "iphone"
    }
}

// MARK: - Control Center, Lock Screen Corner & Action Button ControlWidget (iOS 18+)

@available(iOS 18.0, *)
struct TalkToQuackControl: ControlWidget {
    var body: some ControlWidgetConfiguration {
        StaticControlConfiguration(kind: "org.projectquack.companion.control.talk") {
            ControlWidgetButton(action: OpenURLIntent(URL(string: "quack://voice?trigger=control_center")!)) {
                Label("Talk to Quack", systemImage: "waveform.circle.fill")
            }
        }
        .displayName("Talk to Quack")
        .description("Launch live voice conversation directly in Quack.")
    }
}
