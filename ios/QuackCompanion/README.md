# Quack Companion for iOS

Thin native iOS 17+ companion app for **Project Quack**.

`QuackCompanion` discovers Quack units on your home network via Bonjour (`_quack._tcp`), presents the unit's embedded Web Companion inside a `WKWebView`, and bridges native Apple capabilities that browsers cannot provide:

- **Zero-URL household discovery & home grouping:** Units appear by friendly name (such as *Kitchen* or *Bedroom*) with no IP addresses exposed in the UI, organized cleanly into **My Home** (nearby Bonjour + saved local/home units) and **Linked Homes** (remote family displays with a long-press context menu to move units between groups).
- **Native QR & tap-to-approve pairing:** Scan the pairing QR code from Quack's *Settings → Phone Companion* screen (`POST /api/pair/claim`) and store the Bearer token securely in the iOS Keychain (`kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly`).
- **Away-from-home Tailscale fallback:** Optional HTTPS fallback URL per unit when away from the home Wi-Fi (see [../../docs/companion-tailscale.md](../../docs/companion-tailscale.md) for optional `tailscale serve` setup; Tailscale is never required for LAN use).
- **Native iCloud PhotoKit sync:** Select individual photos with `PHPickerViewController` (no full-library prompt) or link Private iCloud Albums, Favorites, Shared Albums, and Smart Albums (`PHAssetCollection`). Photos are downscaled on-phone via `ImageIO` (`<= 1600 px`, JPEG `0.85`, zero 48 MP bitmap spikes), incrementally synced, and deleted from Quack when removed from the iPhone album.
- **EventKit Birthdays & Shared Family Calendar sync:** Reads your chosen iOS EventKit calendars and Contact Birthdays (`requestFullAccessToEvents()`, `[now - 1d .. now + 366d]`, deduplicated and capped at 400 events) and pushes normalized event summaries to `POST /api/events/sync` without storing your Apple Account on the display. Normal events default to `share_with_linked: false` for household privacy, while birthdays and anniversaries default to `share_with_linked: true`.
- **Overnight background sync:** Registers `BGProcessingTask` handlers (`org.projectquack.companion.photosync` and `org.projectquack.companion.calendarsync`) to keep linked photo albums and enabled EventKit calendars fresh in the background.
- **Native OAuth PKCE bridge:** Uses `ASWebAuthenticationSession` (`quack://` callback scheme) so iOS Passkeys, Face ID, and Safari sessions work seamlessly.

## Requirements

- Xcode 15.0+ (iOS 17.0 SDK, Swift 5.9+)
- [XcodeGen](https://github.com/yonaskolb/XcodeGen) (optional, to generate `QuackCompanion.xcodeproj` from `project.yml`)
- Zero third-party Swift package dependencies (uses Apple system frameworks only: `SwiftUI`, `WebKit`, `Network`, `Photos`, `PhotosUI`, `ImageIO`, `CoreLocation`, `EventKit`, `AuthenticationServices`, `AVFoundation`, `BackgroundTasks`, `Security`)

## Generating the Xcode Project

```bash
cd ios/QuackCompanion
xcodegen generate
open QuackCompanion.xcodeproj
```

Or open `Package.swift` directly in Xcode for code browsing and static linting.

## JavaScript Bridge (`window.QuackNative`)

`CompanionWebView` injects `window.QuackNative` at document start on the active Quack unit's Web Companion:

| Member | Description |
| --- | --- |
| `isNative` | `true` |
| `getNativeInfo()` | Resolves `{ platform: "ios", unitName, unitId, homeGroup, linkedAlbums, calendarSyncEnabled, syncedCalendarIds, capabilities: { photos, calendars, oauth } }` |
| `pickPhotos(albumLabel)` | Opens `PHPickerViewController`, downscales, uploads via `POST /api/photos/upload` |
| `pickPhotoAlbum()` | Requests `PHPhotoLibrary` access, lets user link an album, and runs incremental sync |
| `syncLinkedAlbums()` | Runs incremental sync across all linked albums and dispatches `quack-photo-sync-progress` events |
| `listCalendars()` | Requests EventKit full access and resolves `{ calendars: [{ id, title, sourceTitle, isBirthdays }] }` |
| `syncCalendarEvents(options?)` | Syncs chosen EventKit calendars / Birthdays to `POST /api/events/sync`, enables background refresh, and resolves `{ ok, syncedCount, birthdayCount, calendarCount }` |
| `startOAuth(authorizeUrl, callbackScheme)` | Runs `ASWebAuthenticationSession` and resolves `{ code, state, callbackUrl }` |
| `switchUnit()` | Returns to the native unit picker |
| `storeBearerToken(token)` | Persists a Bearer token into the iOS Keychain for the active unit |

## HTTP Endpoints Used

- `POST /api/pair/claim` (header `X-Quack-Client: ios-native`)
- `GET /api/photos/synced?album=<slug>` (`Authorization: Bearer <token>`)
- `POST /api/photos/upload` (`Content-Type: image/jpeg`, `X-Quack-Album`, `X-Quack-Album-Label`, `X-Quack-Asset-Id`, `X-Quack-Taken-At`, optional `X-Quack-City`, `X-Quack-Country`)
- `DELETE /api/photos/upload?album=<slug>&asset_id=<id>`
- `POST /api/events/sync` (`Authorization: Bearer <token>`, `X-Quack-Client: ios-native`, JSON `{ source_label, events }`)

Example remote fallback URL format for documentation: `https://example.home` (or `http://192.0.2.10:8765`).
