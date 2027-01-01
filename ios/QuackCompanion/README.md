<!-- SPDX-License-Identifier: MIT -->
<!-- SPDX-FileCopyrightText: 2026 Guy Dahan -->

# Quack iOS (Native SwiftUI + Local Rust Harness · MIT)

MIT-licensed native Swift 6 / SwiftUI iOS app for Project Quack: runs the **same pure-Rust `quack-agent` voice harness** locally on iPhone (direct to Google Gemini Live via `QuackAgentFFI.xcframework` + `AVAudioEngine` `.voiceChat` hardware AEC + `AppIntents` for Action Button / Siri), configures Gemini Live, xAI Grok, ChatGPT Live, and Local Realtime/Modular plus `HouseholdShared` state on paired home displays via Bonjour (`_quack._tcp`) + Tailscale HTTPS (or works 100% standalone), and keeps a voice turn on the device that accepted it.

## Structure

- `Packages/QuackKit/` — Portable Swift 6 SPM core (tokens, Pure Monolith Duck mark, REST/tool client, Bonjour discovery, LAN + Tailscale route racer, Keychain token + Gemini key store, voice ownership and sync models, OSS attribution catalog, and Swift Testing suite).
- `Sources/Voice/` — `RustMobileVoiceBackend` (`QuackAgentFFI`), `AVAudioVoiceIO` (`.voiceChat` AEC), `QuackVoiceController`, and `AppIntents` (`TalkToQuackIntent`, `AskQuackIntent`).
- `Sources/Views/` — `QuackVoiceView` (iOS 26/27 Liquid Glass), `OpenSourceLicensesView`, `FlockHomeView`, pairing, display controls, photos, accounts, and history.
- `Config/` — `Base.xcconfig`, `LocalSigning.xcconfig.example`, and `ExportOptions-TestFlight.plist`.

## Sound requests

Open **Home → Shared at home → Sounds → Requests** on an owner phone. The display plays installed recordings immediately. “Again” repeats the same recording and picture. “Different” switches to an available recording. If a clear request is missing, or only one recording is available, the display offers to ask a parent. Ambiguous requests still need clarification.

Only **Send** or a clear answer to that specific spoken question saves a request. The question expires after 20 seconds. No, silence, a different screen and an old tap cannot submit it. Matching requests merge. The phone knows the room from its existing pairing and reads the short name, any matching pack metadata and review status. The request contains no microphone recording or conversation history.

### Review and publish

1. Choose a request. Declining closes it. Approving preparation reserves a private draft on this phone. For a request shared by several rooms, connect to those rooms before starting.
2. Choose the source. **Approve and search** looks for CC0 recordings on Freesound through Openverse. The app filters known imitations and checks the source and license. For supported fictional subjects, **Review generation cost** shows the estimate before a separate confirmation for three four-second ElevenLabs effects. Enter the key for this draft only. Both online paths use the sound name to search Openverse for public domain pictures. **Use my own files** skips both external services.
3. Check each picture and both the English and Hebrew names. Listen to the whole clip on the phone or wired headphones. A search match can still be wrong. Replace a recording or picture from Files if needed. Enable the spoken subtype option only when both assets match the exact breed or species. Descriptive captions such as “Hover” can stay on screen.
4. Select two or three distinct recording and picture pairs. **Approve and install** shares only those pairs with the listed displays in this home where this phone is an owner. Installed originals remain available. Nothing plays on installation.

Previews and incomplete work stay in the app’s protected storage, excluded from device backups. An interrupted generation stops the batch. Completed clips remain available for review and the app never resumes a paid operation on its own. If a request failed after submission, check the provider account before starting another one. The estimate follows [ElevenLabs sound effect pricing](https://elevenlabs.io/docs/overview/capabilities/sound-effects).

A disconnected destination stays **Pending**. Opening Companion and reconnecting to that display resumes the approved transfer. **Check again** also sends only the saved approval. If a display rejects the package, check the reason under its name. For example, replace a duplicate recording, correct the names or reconnect with owner access. **Review again** lets an owner correct the saved pairs and approve them for just the affected displays. It never regenerates effects or changes completed installations. Once all rooms confirm installation, the phone removes its media copies and keeps a dismissible receipt.

### Silent development checks

The demo route `--demo-mode --demo-screen sounds` shows a missing dragon and a request for another helicopter recording. All service and installation actions are disabled there. Swift tests use generated local fixtures and mock transports.

```sh
# From ios/QuackCompanion on macOS
swift test --filter Sound
# From the repository root
python3 tools/quack-eval.py --gate regressions --activity sounds --activity conversation
```

For a cross-platform wire check, point `QUACK_SOUND_WIRE_DIR` at an empty directory when running `swift test --filter SoundMediaTests`. Copy the two synthetic JSON files to the Linux builder. Set the variable there to the directory containing those files and run `cargo test --locked --offline -p quack-agent --lib -- companion_sound_packages_install_in_a_second_room_without_an_origin`. The test posts the unchanged bytes to a temporary local owner endpoint twice and verifies the persisted recordings, pictures, labels and receipt.

Display diagnostics expose request counts. The request list, preparation and publication endpoints require a paired owner. Household voice, touch and peer callers cannot create or remix packs. The maintainer CLI retains its separate offline tooling.

## Solo-Dev Local Workflow

```sh
./tools/build-ios-ffi.sh --debug --sim-only # Build MIT Rust XCFramework (Simulator)
./tools/build-ios-ffi.sh                    # Build full device + Simulator XCFramework
./tools/ios-companion.sh doctor             # Check Xcode, xcodegen, signing, Simulator & iPhone
./tools/ios-companion.sh test               # SwiftPM host tests + iOS Simulator unit tests
./tools/ios-companion.sh run                # Build & launch in Simulator (Demo Mode; --live for LAN)
./tools/ios-companion.sh device             # Build, install & launch wirelessly on your paired iPhone
./tools/ios-companion.sh testflight         # Auto-bump build #, archive & upload to TestFlight
```
