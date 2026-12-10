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
 *  `SessionManager`, paired voice claims, and active Gemini Live WebSocket. */
typedef struct QuackMobileHandle QuackMobileHandle;

/** Callback delivering UTF-8 JSON lifecycle events (`state`, `input_caption`,
 *  `output_caption`, `tool_call`, `tool_result`, `barge_in`, `turn_complete`,
 *  `error`) tagged with turn_id from Rust to Swift after activation. */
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

/** Reserve a phone turn before starting local audio. options_json accepts api_key, optional
 *  model/voice/trigger/initial_text, a fresh UUID claim_id, and paired peers (as in set_home_peer).
 *  Returns {"ok":true,"turn_id":N} when admitted, {"ok":true,"turn_id":null} when another
 *  device won or this attempt was cancelled, or {"ok":false,"error":"..."} on error.
 *  No provider connection, audio or callbacks occur before activation. */
char *quack_mobile_start_voice_turn(QuackMobileHandle *handle, const char *options_json);

/** After local audio is ready, activate only the reserved turn. Returns zero on success.
 *  A replacement awaits the preceding turn's in-flight callbacks and lease cleanup. */
int32_t quack_mobile_activate_voice_turn(QuackMobileHandle *handle, uint64_t turn_id);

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

/** Send text into the active phone turn. Starting a new text conversation uses the same admission as voice. */
char *quack_mobile_send_text_turn(QuackMobileHandle *handle, const char *text_utf8);

/** Interrupt model speech immediately (local barge-in / tap-to-interrupt). */
void quack_mobile_interrupt(QuackMobileHandle *handle);

/** Cancel this turn (including setup) and release its display claims. Zero cancels the current turn. */
void quack_mobile_stop_voice_turn(QuackMobileHandle *handle, uint64_t turn_id);

/** Configure the currently active paired home Quack peer (`{ "unit_id", "friendly_name", "base_url", "bearer_token", "is_lan" }` or `null` for standalone). */
char *quack_mobile_set_home_peer(QuackMobileHandle *handle, const char *peer_json);

/** Pull zero-secret `HouseholdShared` sync bundle (`GET /api/mobile/sync-bundle`) from the
 *  configured home peer and merge locale, HA entities, and household memory locally. */
char *quack_mobile_sync_from_home(QuackMobileHandle *handle);

/** Invoke a canonical Quack tool on the phone; paired home.* operations use the configured home adapter. */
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
