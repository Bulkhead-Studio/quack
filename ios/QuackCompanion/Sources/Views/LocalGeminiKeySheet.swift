// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

import QuackKit
import SwiftUI

/// Talk and Settings edit the same local credential. A display key uses its
/// own screen and never passes through this form.
struct LocalGeminiKeySheet: View {
    @Environment(\.quackPalette) private var palette
    @Environment(\.dismiss) private var dismiss
    @Bindable var voice: QuackVoiceController
    @State private var draft = ""
    @State private var errorMessage: String?
    @State private var confirmRemove = false

    private var device: String { voice.isIPad ? "this iPad" : "this iPhone" }

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(alignment: .leading, spacing: 16) {
                    Text("Gemini key on \(device)")
                        .font(QuackFont.title())
                    Text("Talk connects directly to Gemini Live. This key stays in Keychain on \(device).")
                        .font(QuackFont.body())
                        .foregroundStyle(palette.idleInk.color)
                    if voice.isDemoMode {
                        Text("Key changes are unavailable in demo mode.")
                    } else {
                        SecureField("Gemini API key", text: $draft)
                            .textInputAutocapitalization(.never)
                            .autocorrectionDisabled()
                            .privacySensitive()
                            .padding(14)
                            .background(palette.raisedBg.color, in: RoundedRectangle(cornerRadius: QuackTokens.Radii.control))
                        if let errorMessage {
                            Text(errorMessage).foregroundStyle(QuackTokens.Semantic.danger.color)
                        }
                        let key = draft.trimmingCharacters(in: .whitespacesAndNewlines)
                        QuackActionButton(
                            title: "Save on \(device)", tone: .butter, fullWidth: true, isDisabled: key.isEmpty
                        ) {
                            do {
                                try voice.saveGeminiAPIKey(key)
                                dismiss()
                            } catch {
                                errorMessage = error.localizedDescription
                            }
                        }
                        if voice.hasAPIKey {
                            QuackActionButton(title: "Remove saved key", tone: .danger, fullWidth: true) {
                                confirmRemove = true
                            }
                            .confirmationDialog("Remove the key from \(device)?", isPresented: $confirmRemove, titleVisibility: .visible) {
                                Button("Remove key", role: .destructive) {
                                    voice.clearGeminiAPIKey()
                                    dismiss()
                                }
                                Button("Cancel", role: .cancel) {}
                            }
                        }
                    }
                }
                .frame(maxWidth: 520, alignment: .leading)
                .padding(18)
            }
            .background(palette.screenBg.color.ignoresSafeArea())
            .navigationTitle("Talk")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) { Button("Cancel") { dismiss() } }
            }
        }
        .presentationDetents([.medium, .large])
        .onDisappear { draft = "" }
    }
}
