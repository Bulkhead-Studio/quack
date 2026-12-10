// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import AppIntents
import Foundation

/// Notification bridge delivering Action Button / Siri / Control Center launch intents
/// directly to the active `QuackCompanionApp` SwiftUI scene.
enum QuackVoiceLaunchBridge {
    static let launchNotification = Notification.Name("org.projectquack.voice.launch")
    static let triggerUserInfoKey = "trigger"
    static let promptUserInfoKey = "prompt"

    @MainActor
    static func requestVoiceLaunch(trigger: String, prompt: String? = nil) {
        var info: [String: String] = [triggerUserInfoKey: trigger]
        if let prompt, !prompt.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            info[promptUserInfoKey] = prompt
        }
        NotificationCenter.default.post(name: launchNotification, object: nil, userInfo: info)
    }
}

/// Bind to iPhone Action Button, Lock Screen, Control Center, Back Tap, or Siri
/// (`"Hey Siri, talk to Quack"`) for instant 0%-idle voice invocation.
struct TalkToQuackIntent: AppIntent {
    static let title: LocalizedStringResource = "Talk to Quack"
    static let description = IntentDescription(
        "Opens Quack directly into a live multilingual voice conversation using your local Quack harness."
    )
    static let openAppWhenRun: Bool = true

    @MainActor
    func perform() async throws -> some IntentResult {
        QuackVoiceLaunchBridge.requestVoiceLaunch(trigger: "action_button")
        return .result()
    }
}

/// Hands a spoken Siri query directly into Quack's local Rust voice & tool harness.
struct AskQuackIntent: AppIntent {
    static let title: LocalizedStringResource = "Ask Quack"
    static let description = IntentDescription(
        "Sends a question or home command directly to Quack's local voice harness."
    )
    static let openAppWhenRun: Bool = true

    @Parameter(title: "Question")
    var question: String

    @MainActor
    func perform() async throws -> some IntentResult {
        QuackVoiceLaunchBridge.requestVoiceLaunch(trigger: "siri", prompt: question)
        return .result()
    }
}

struct QuackAppShortcuts: AppShortcutsProvider {
    static var appShortcuts: [AppShortcut] {
        AppShortcut(
            intent: TalkToQuackIntent(),
            phrases: [
                "Talk to \(.applicationName)",
                "Start \(.applicationName)",
                "Hey \(.applicationName)"
            ],
            shortTitle: "Talk to Quack",
            systemImageName: "waveform.circle.fill"
        )
        AppShortcut(
            intent: AskQuackIntent(),
            phrases: [
                "Ask \(.applicationName)",
                "Ask \(.applicationName) something"
            ],
            shortTitle: "Ask Quack",
            systemImageName: "bubble.left.and.waveform.fill"
        )
    }
}
