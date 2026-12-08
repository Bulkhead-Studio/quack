<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- SPDX-FileCopyrightText: 2026 Guy Dahan -->

# Quack Companion (Native iOS)

Pure Swift 6 / SwiftUI native iOS companion for Project Quack displays—auto-detecting your Wi-Fi flock via Bonjour (`_quack._tcp`), auto-learning and racing LAN + Tailscale HTTPS routes seamlessly per display, pairing in one tap with a 6-digit split-flap code (no QR glare, no `WKWebView`, zero cloud), and styled verbatim from [`brand/tokens.json`](../../brand/tokens.json) v2 (**Citrus**, **Alabaster**, **Lagoon**, **Night**).

## Structure

- `Packages/QuackKit/` — Portable Swift 6 SPM core (tokens, Pure Monolith Duck mark, REST/tool client, Bonjour discovery, unified LAN + Tailscale route racer + `NWPathMonitor`, stale-while-revalidate disk cache, Keychain cache + `UnitStore`, 6-digit tap-pairing state machine, PhotoKit delta planner, demo fixtures, and Swift Testing suite).
- `Sources/` — Native iOS SwiftUI app (`FlockHomeView`, `PairingSheetView`, `DisplayWorkspaceView`, `DisplayControlsTab`, `ScreensaverAlbumsTab`, `AccountsSyncTab`, `VersionHistoryTab`) + PhotoKit, EventKit, and `ASWebAuthenticationSession` bridges.
- `Config/` — `Base.xcconfig`, `LocalSigning.xcconfig.example`, and `ExportOptions-TestFlight.plist` for Apple Developer signing and TestFlight distribution.

## Solo-Dev Local Workflow

```sh
./tools/ios-companion.sh doctor            # Check Xcode, xcodegen, signing, ASC key, Simulator & paired iPhone
./tools/ios-companion.sh test              # SwiftPM host tests + iOS Simulator unit tests
./tools/ios-companion.sh run               # Build & launch in Simulator (Demo Mode; add --live for LAN)
./tools/ios-companion.sh setup-signing     # 30s wizard writing gitignored Config/LocalSigning.xcconfig
./tools/ios-companion.sh device            # Build, install & launch wirelessly on your paired iPhone
```

## 1-Command Local TestFlight Upload

No Fastlane, Match, or manual `.p12` distribution certificates required—uses Apple Cloud-Managed Distribution signing and automatic build-number incrementing (`tools/asc-next-build-number.py`):

1. Run `./tools/ios-companion.sh setup-signing` once (writes gitignored `Config/LocalSigning.xcconfig`).
2. Create an App Store Connect API Key (*App Manager* role) and save the `.p8` file to `~/.appstoreconnect/AuthKey_<KEY_ID>.p8`.
3. Optionally store non-committed pointers in `~/.appstoreconnect/quack.env`:
   ```sh
   ASC_KEY_PATH=~/.appstoreconnect/AuthKey_XXXX.p8
   ASC_KEY_ID=XXXX
   ASC_ISSUER_ID=00000000-0000-0000-0000-000000000000
   ```
4. Ship a new build in one command:
   ```sh
   ./tools/ios-companion.sh testflight
   ```
