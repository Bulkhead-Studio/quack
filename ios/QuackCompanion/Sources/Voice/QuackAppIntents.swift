// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import AppIntents
import Foundation
import Observation

/// Keeps an invocation until the foreground scene can claim it, including a cold Siri launch.
@MainActor
@Observable
final class QuackVoiceLaunchBridge {
    struct Request {
        let id = UUID()
        let trigger: String
        let prompt: String?
    }

    static let shared = QuackVoiceLaunchBridge()
    private(set) var pending: Request?

    func request(_ trigger: String, prompt: String? = nil) {
        pending = Request(trigger: trigger, prompt: prompt)
    }

    func take() -> Request? {
        defer { pending = nil }
        return pending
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
        QuackVoiceLaunchBridge.shared.request("action_button")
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
        QuackVoiceLaunchBridge.shared.request("siri", prompt: question)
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
