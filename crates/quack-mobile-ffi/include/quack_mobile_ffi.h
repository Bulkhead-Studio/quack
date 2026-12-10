/* SPDX-License-Identifier: MIT */
/* SPDX-FileCopyrightText: 2026 Guy Dahan */

#ifndef QUACK_MOBILE_FFI_H
#define QUACK_MOBILE_FFI_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/** Opaque handle owning the local Rust `QuackRuntime`, `DuplexTurnController`,
 *  `SessionManager`, `WakeArbitrationTracker`, and active Gemini Live WebSocket. */
typedef struct QuackMobileHandle QuackMobileHandle;

/** Callback delivering UTF-8 JSON lifecycle events (`state`, `input_caption`,
 *  `output_caption`, `tool_call`, `tool_result`, `barge_in`, `turn_complete`,
 *  `yielded`, `error`) from the Rust Tokio runtime to Swift. */
typedef void (*QuackMobileEventCallback)(const char *event_json, void *user_data);

/** Callback delivering 24 kHz mono signed 16-bit PCM output chunks directly from
 *  Gemini Live to `AVAudioPlayerNode` with zero base64/JSON overhead. */
typedef void (*QuackMobileAudioCallback)(const int16_t *samples, size_t sample_count, void *user_data);

/** Create a local Quack mobile engine backed by `config_json` (`data_dir`, optional
 *  `unit_id`, `friendly_name`, `ui_language`, `spoken_languages`). Returns NULL on error. */
QuackMobileHandle *quack_mobile_create(
    const char *config_json,
    QuackMobileEventCallback event_cb,
    QuackMobileAudioCallback audio_cb,
    void *user_data
);

/** Tear down an active voice turn and release all Rust resources. */
void quack_mobile_destroy(QuackMobileHandle *handle);

/** Start or resume a live Gemini Live voice turn directly from the iPhone.
 *  `options_json`: `{ "api_key": "...", "model": "...", "voice": "...", "trigger": "action_button|tap|siri|wake", "initial_text": "..." }`.
 *  Returns a newly allocated UTF-8 JSON result string (`{ "ok": true, "turn_id": 1 }` or `{ "ok": false, "error": "..." }`). */
char *quack_mobile_start_voice_turn(QuackMobileHandle *handle, const char *options_json);

/** Stream 16 kHz mono PCM16 microphone frames from `AVAudioEngine` into the live voice uplink.
 *  Returns 0 on success, non-zero if no active turn is accepting uplink frames. */
int32_t quack_mobile_push_mic_pcm16(
    QuackMobileHandle *handle,
    const int16_t *samples,
    size_t sample_count
);

/** Stream a compact user-initiated camera JPEG (`<= 192 KB`) over the active Gemini Live session.
 *  Returns 0 on success, non-zero if no active turn or invalid frame. */
int32_t quack_mobile_push_video_jpeg(
    QuackMobileHandle *handle,
    const uint8_t *jpeg_bytes,
    size_t byte_len
);

/** Flush pending uplink audio and signal end-of-speech immediately (used on Walkie-Talkie PTT release). */
void quack_mobile_commit_audio(QuackMobileHandle *handle);

/** Switch mobile device class (`"mobile"` priority 10, `"tablet_display"` 60, or `"fixed_display"` 100 for iPad Wall Hub Mode). */
char *quack_mobile_set_device_class(QuackMobileHandle *handle, const char *device_class_utf8);

/** Send a text turn into an active live voice session (or open a session if needed). */
char *quack_mobile_send_text_turn(QuackMobileHandle *handle, const char *text_utf8);

/** Interrupt model speech immediately (local barge-in / tap-to-interrupt). */
void quack_mobile_interrupt(QuackMobileHandle *handle);

/** Close the active voice turn cleanly while preserving Gemini `ResumeToken`. */
void quack_mobile_stop_voice_turn(QuackMobileHandle *handle);

/** Update mobile proximity & audio-route context (`MobileProximityContext` JSON). */
char *quack_mobile_set_proximity(QuackMobileHandle *handle, const char *proximity_json);

/** Configure the currently active paired home Quack peer (`{ "unit_id", "friendly_name", "base_url", "bearer_token", "is_lan" }` or `null` for standalone). */
char *quack_mobile_set_home_peer(QuackMobileHandle *handle, const char *peer_json);

/** Run 180 ms LAN wake arbitration across paired home displays (`peers_json` array of
 *  `{ "unit_id", "friendly_name", "base_url", "bearer_token" }`). Returns `MobileWakeDecision` JSON. */
char *quack_mobile_arbitrate_wake(
    QuackMobileHandle *handle,
    const char *peers_json,
    float acoustic_rms_dbfs,
    uint8_t has_rms
);

/** Pull zero-secret `HouseholdShared` sync bundle (`GET /api/mobile/sync-bundle`) from the
 *  configured home peer and merge locale, HA entities, and household memory locally. */
char *quack_mobile_sync_from_home(QuackMobileHandle *handle);

/** Invoke a canonical Quack tool directly (respecting `route_mobile_tool_call` nearby-display priority). */
char *quack_mobile_invoke_tool(
    QuackMobileHandle *handle,
    const char *tool_name,
    const char *args_json
);

/** Return the most recent `TurnTrace` records as a JSON array for observability. */
char *quack_mobile_recent_traces(QuackMobileHandle *handle, uint32_t limit);

/** Free any UTF-8 JSON string returned by `quack_mobile_*`. */
void quack_mobile_string_free(char *ptr);

#ifdef __cplusplus
}
#endif

#endif /* QUACK_MOBILE_FFI_H */
