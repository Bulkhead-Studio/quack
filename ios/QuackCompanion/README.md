<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- SPDX-FileCopyrightText: 2026 Guy Dahan -->

# Quack Companion (Native iOS)

Pure Swift 6 / SwiftUI native iOS companion for Project Quack displays—auto-detecting your Wi-Fi flock via Bonjour (`_quack._tcp`), pairing in one tap with a 6-digit split-flap verification code (no QR glare, no `WKWebView`, no unsecured HTML), and styled verbatim from [`brand/tokens.json`](../../brand/tokens.json) v2 (**Citrus**, **Alabaster**, **Lagoon**, **Night**).

## Structure

- `Packages/QuackKit/` — Portable Swift 6 SPM core (tokens, Pure Monolith Duck mark, REST/tool client, Bonjour discovery + `/api/info` probe, 6-digit tap-pairing state machine, Keychain + `UnitStore`, PhotoKit delta planner, demo fixtures, and Swift Testing suite).
- `Sources/` — Native iOS SwiftUI app (`FlockHomeView`, `PairingSheetView`, `DisplayWorkspaceView`, `DisplayControlsTab`, `ScreensaverAlbumsTab`, `AccountsSyncTab`, `VersionHistoryTab`) + Apple PhotoKit, EventKit, and `ASWebAuthenticationSession` bridges.
- `Config/` — `Base.xcconfig`, `LocalSigning.xcconfig.example`, and `ExportOptions-TestFlight.plist` for Apple Developer Org signing and TestFlight distribution.

## Local Build, Tests & Simulator Captures

```sh
./tools/ios-companion.sh test              # SwiftPM host tests + iOS Simulator tests
./tools/ios-companion.sh build             # Generate Xcode project via xcodegen + build iOS Simulator
./tools/ios-companion.sh sim-screenshots   # Capture all core screens in Citrus/Alabaster/Night
```

## Shipping to TestFlight (Apple Developer Org)

1. Copy `ios/QuackCompanion/Config/LocalSigning.xcconfig.example` to `ios/QuackCompanion/Config/LocalSigning.xcconfig` (gitignored) and set `DEVELOPMENT_TEAM` and your `QUACK_BUNDLE_ID_PREFIX`.
2. Ensure an App Store Connect app record exists for `$(QUACK_BUNDLE_ID_PREFIX).companion`.
3. Archive and upload:

```sh
./tools/ios-companion.sh testflight
# Or non-interactive with App Store Connect API key:
ASC_KEY_PATH=~/.appstoreconnect/AuthKey_XXXX.p8 ASC_KEY_ID=XXXX ASC_ISSUER_ID=YYYY ./tools/ios-companion.sh testflight
```
