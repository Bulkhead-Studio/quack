<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- SPDX-FileCopyrightText: 2026 Guy Dahan -->

# Deferred Followups

Non-blocking edge cases and optional cleanups deferred out of the UxPlay `v1.73.7` transport stabilization series ([uxplay-1.73.7-transport.patch](tools/airplay/uxplay-1.73.7-transport.patch), covered by [test-uxplay-protocol.sh](tools/airplay/test-uxplay-protocol.sh)).

## AirPlay / UxPlay `v1.73.7`

1. **`select_master_playlist_language` non-YouTube variants and lone-CR endings:** Support `TYPE=AUDIO` media-group selection for non-YouTube HLS master playlists and normalize standalone lone-CR (`\r`) line endings alongside `\r\n` and `\n`.
2. **Binary plist `0x50` ASCII string strictness:** Add an optional `<= 0x7F` byte check inside `raop_bplist_strings_valid` for `0x50` ASCII string atoms (currently validates embedded NUL bytes and UTF-16BE `0x60` surrogates/bounds).
3. **`POST /action` `unhandledURLResponse` session header status:** Optionally return HTTP `400 Bad Request` on malformed `X-Apple-Session-ID` headers instead of silently ignoring the request.

## Release Consolidation (2026-12-07)

1. **Flock HA initiator redundant adapter rebuild:** Record `state.ha_flock_active` during `apply_ha_connected` on the initiating unit so a peer echoing back the same revision skips one redundant `HttpHomeAssistantAdapter` rebuild + push before converging.
2. **Offline bundled `install.sh` with shadowed user-generated stock packs:** Support `--shadowed` (or invoke `quackctl packs sync-stock --file`) during bundled `SOUND_PACKS_DIR` upgrades on units whose custom packs shadow stock pack IDs so re-stamping stays 100% offline.
