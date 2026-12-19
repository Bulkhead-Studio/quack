<!-- SPDX-License-Identifier: MIT -->
<!-- SPDX-FileCopyrightText: 2026 Guy Dahan -->

# Quack iOS (Native SwiftUI + Local Rust Harness · MIT)

MIT-licensed native Swift 6 / SwiftUI iOS app for Project Quack: runs the **same pure-Rust `quack-agent` voice harness** locally on iPhone (direct to Google Gemini Live via `QuackAgentFFI.xcframework` + `AVAudioEngine` `.voiceChat` hardware AEC + `AppIntents` for Action Button / Siri), configures Gemini Live, xAI Grok, ChatGPT Live, and Local Realtime/Modular plus `HouseholdShared` state on paired home displays via Bonjour (`_quack._tcp`) + Tailscale HTTPS (or works 100% standalone), and keeps a voice turn on the device that accepted it.

## Structure

- `Packages/QuackKit/` — Portable Swift 6 SPM core (tokens, Pure Monolith Duck mark, REST/tool client, Bonjour discovery, LAN + Tailscale route racer, Keychain token + Gemini key store, voice ownership and sync models, OSS attribution catalog, and Swift Testing suite).
- `Sources/Voice/` — `RustMobileVoiceBackend` (`QuackAgentFFI`), `AVAudioVoiceIO` (`.voiceChat` AEC), `QuackVoiceController`, and `AppIntents` (`TalkToQuackIntent`, `AskQuackIntent`).
- `Sources/Views/` — `QuackVoiceView` (iOS 26/27 Liquid Glass), `OpenSourceLicensesView`, `FlockHomeView`, pairing, display controls, photos, accounts, and history.
- `Config/` — `Base.xcconfig`, `LocalSigning.xcconfig.example`, and `ExportOptions-TestFlight.plist`.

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
