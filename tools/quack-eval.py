#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera
# SPDX-FileCopyrightText: 2026 Guy Dahan
"""Unified agent-facing evaluation entrypoint for Project Quack."""

from __future__ import annotations

import argparse
import glob
import hashlib
import json
import json.decoder
import json.encoder
import math
import os
import platform
import re
import runpy
import shlex
import shutil
import subprocess
import sys
import tempfile
import time
import uuid
from collections.abc import Collection, Mapping
from dataclasses import dataclass, field, replace
from datetime import datetime, timedelta, timezone
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_BASELINE_PATH = REPO_ROOT / "eval" / "baseline.json"
DEFAULT_RECEIPT_PATH = REPO_ROOT / ".quack-eval-receipt.json"
DEFAULT_SIM_OUT = Path("/tmp/quack-sim-e2e")
DEFAULT_VOICE_LIVE_OUT = Path("/tmp/quack-voice-live-eval")
DEFAULT_VOICE_OFFLINE_OUT = Path("/tmp/quack-voice-eval")
DEFAULT_VOICE_CORPUS_DIR = Path.home() / ".cache" / "quack-voice-eval" / "corpus"
BUILDER_IMAGE_DEFAULT = "quack-gate2-builder:trixie"
MEDIA_E2E_REPRO = (
    "QUACK_0DB_QA=1 ./tools/quack-cargo.sh exec '"
    "unset QUACK_ALLOW_SPEAKER_AUDIO && mkdir -p /target/debug && "
    "cc -O2 -Wall -Wextra -Werror -DQUACK_VIDEO_PLAYER_TEST "
    "-o /target/debug/quack-video-player /work/tools/video/quack-video-player.c "
    "-lmpv -lgbm -lEGL -lGLESv2 -ldrm -lpthread -lm && "
    "/target/debug/quack-video-player --test-audio-prebuffer && "
    "QUACK_0DB_QA=1 QUACK_VIDEO_PLAYER_BIN=/target/debug/quack-video-player "
    "cargo test --locked --no-fail-fast -j \"${CARGO_BUILD_JOBS:-1}\" -p quack "
    "--test quack_media_playback_e2e --test quack_media_e2e --test quack_media_arbitration_eval "
    "--test media_quick_phrase_snr --test quack_media_ui_qa "
    "--no-default-features --features fbdev,gpu,qa,webrtc-system -- --nocapture'"
)
CORE_LIB_AGENT_MODULES: tuple[str, ...] = (
    "ai_config::",
    "ai_auth_store::",
    "system2::",
    "security::",
    "device_log::",
    "health::",
    "trace::",
    "asr_filter::",
    "eval::assistant_eval::",
    "music::selection::",
    "music::request::",
    "music_cache::",
    "music::tests::play_joins_an_already_started_prefetch",
    "music::tests::stalled_prefetch",
    "music::tests::music_radio_new_request_",
    "tools::tests::music_voice_open_request_",
    "voice_facade::tests::music_discovery_",
    "music::tests::ytm_plumbs_user_agent_loudness_web_remix_search_and_rdamvm_eof_autoplay",
    "youtube::tests::song_",
    "tools::tests::diagnostics_keep_timing_and_exclude_household_content",
    "voice::room::",
    "voice::lookup::",
    "voice::tool_speech::",
    "voice::activity::",
    "canvas::",
    "canvas_templates::",
    "tools::tests::image_provider_is_local_to_the_display_",
    "companion::tests::api_usage_state_diagnostics_and_owner_only_budget_controls",
    "cloud_media::xai::",
    "cloud_media::web_photo::",
    "cloud_media::visual_chain::explicit_openai_",
    "cloud_media::tests::gemini_",
    "cloud_media::tests::audio_source_",
    "state::tests::audio_source_",
    "family_link::tests::audio_source_",
    "sound_source::tests::",
    "cloud_media::tests::visual_critic",
    "cloud_media::tests::openai_images_",
    "voice::countdown::",
    "voice::timer_effects::",
    "voice::spoken::",
    "tools::tests::a_timer_mention_is_not",
    "tools::tests::cancellation_only_targets",
    "sounds_pipeline::credit_tests::",
    "cloud_media::credit_tests::",
    "voice_replay::",
    "voice_openai_codex::",
    "voice_xai_grok::",
    "voice_openai_realtime::",
    "voice_modular::",
    "youtube::",
)
CORE_LIB_AUDIO_FILTERS: tuple[str, ...] = (
    "mixer::tests::",
    "capture::tests::echo_windows_",
    "player::tests::clip_with_max_duration_",
    "player::tests::idle_feedback_",
)
ECHO_CANCELLER_FILTERS = ("aec_shadow::tests::", "vad::tests::", "capture::tests::capture_loop_",
                          "apm::tests::warm_thinking_chime_rejects_echo_and_preserves_stop")
ROOM_VOICE_PREFIXES = ("room_vad::", "quack_bridge::voice::capture_tests::kitchen_replay_",
                       "quack_bridge::voice::capture_tests::household_replay::",
                       "quack_bridge::voice::capture_tests::playback_tail_barge_in_vad_", "core::evening_regressions::",
                       "quack_bridge::canvas_ui::",
                       "quack_bridge::screensaver_ui::tests::automatic_focal_",
                       "quack_bridge::recording::",
                       "youtube_lounge::tests::",
                       "youtube_player::tests::eos_advance_handoff_",
                       "youtube_player::tests::late_first_frame_and_playing_",
                       "quack_bridge::prefetch::tests::")
# Each household feature must pass independently. Keep all case names in one place.
_CAPTURE = "quack_bridge::voice::capture_tests::"
_HOUSEHOLD = _CAPTURE + "household_replay::"
FAMILY_CASES = {
    "household": (
        _CAPTURE + "household_contract_no_unannounced_sound",
        _CAPTURE + "household_contract_announcement_timeout",
        _CAPTURE + "household_contract_stop_music_then_cow",
        _CAPTURE + "household_contract_cow_replaces_music",
        _CAPTURE + "household_contract_stop_only",
        _CAPTURE + "announced_sound_allows_pretranscript_replay_after_playback",
        "voice_replay::catalog::cow_fixture_selects_localized_take_without_digit_alias",
        "voice_replay::speech_scoring_measures_recognition_without_echoing_text_or_executing_commands",
        "voice_replay::spike_tests::cow_receipts_and_projected_music_require_committed_actions",
    ),
    "conversation": (
        "prompt::tests::hebrew_grammar_follows_the_selected_voice_and_keeps_listener_neutral",
        "voice_openai_codex::tests::normalizes_voice_catalog_and_builds_session_json",
        "voice::tests::gemini_hebrew_grammar_stays_with_the_voice_on_resume",
        _HOUSEHOLD + "short_followup_owns_the_mixer_even_when_released_at_turn_complete",
        _HOUSEHOLD + "a_delayed_drain_cannot_finish_the_next_speakers_stream",
        _HOUSEHOLD + "draining_question_interrupt_keeps_answer_invitation_without_admitting_asides",
        _HOUSEHOLD + "paired_interrupt_retires_buffered_speech_and_tools_without_releasing_them_on_new_words",
        _HOUSEHOLD + "tool_protocol_never_enters_the_mixer_or_captions_and_the_next_answer_survives",
        "voice_openai_codex::tests::ownership::user_final_cannot_repeat_the_already_streamed_reply",
        "voice_openai_codex::tests::ga_live_direct_reply_finalizes_within_bridge_deadline_and_recovers_after_barge_in",
        "voice::spoken::tests::spoken_stories_do_not_launch_the_subject_of_the_story",
        "tools::tests::conversation_end_clears_resume_token_clock_now_and_sounds_v2_tools",
    ),
    "voice-feedback": (
        "state::tests::voice_feedback_settings_load_legacy_defaults_and_persist_independently",
        "tools::tests::wake_tools_enforce_four_slot_cap_sensitivity_undo_and_language_hint",
        "quack_bridge::wake::tests::pending_voice_feedback_is_applied_once_and_rejects_unrelated_settings",
        "quack_bridge::tests::wave2_bridge_tests::wake_chime_touch_toggle_updates_settings_and_projects_back_to_screen",
        "cues::tests::voice_feedback_is_brief_quiet_and_distinct",
        "core::tests::thinking_chime_waits_for_silence_and_repeats_only_once",
        "core::tests::thinking_chime_fires_between_housekeeping_ticks",
        "core::tests::thinking_chime_catches_late_confirmation_while_still_waiting",
        "core::tests::thinking_chime_waits_out_an_isolated_speech_candidate",
        "core::tests::thinking_chime_tracks_mixer_completion_and_preemption",
        "core::tests::thinking_chime_skips_fast_replies_and_resumed_speech",
        "core::tests::thinking_chime_stays_silent_if_speech_begins_before_the_deadline",
        "core::tests::thinking_chime_keeps_the_entire_stop_command_on_the_uplink",
        "core::evening_regressions::in_flight_tool_in_thinking_holds_clinks_and_noise_locally_while_real_speech_barges_in_cleanly",
        "core::tests::voice_feedback_suppresses_quiet_modes_media_and_unconfirmed_wakes",
        "core::tests::conversation_end_chime_follows_the_last_listening_window_and_is_traced_separately",
        "core::tests::conversation_end_chime_recovers_after_a_local_only_followup_goes_quiet",
    ),
    "listening": (
        "core::tests::listening_gate_marks_local_vad_eos_after_100ms_before_350ms_server_vad",
        "core::tests::listening_gate_evidence_aware_post_speech_hold_fast_gates_noise_and_preserves_soft_tails",
        "quack_bridge::tests::voice_canvas_tests::cold_connect_defers_local_eos_commit_and_cancels_when_server_vad_ends_or_speech_resumes",
        "quack_bridge::tests::voice_canvas_tests::cold_connect_noise_revokes_eos_flushes_sub_batch_tail_and_clears_stale_backlog_eos",
        "wake_thread::tests::media_barge_in_guard_seeds_kitchen_floor_enforces_650ms_grace_and_freezes_playback_floor",
        "wake_thread::tests::media_barge_in_guard_rejects_agc_boosted_low_pre_agc_residual_and_passes_real_near_speech",
        "voice_xai_grok::tests::grok_cold_connect_burst_slices_into_40ms_append_frames_preserving_bytes",
        "voice_xai_grok::input::tests::same_item_progressive_extensions_are_accepted_while_duplicates_and_disjoint_commands_stay_rejected",
        _HOUSEHOLD + "unrecognized_followup_expires_without_cutting_off_the_previous_answer",
        _HOUSEHOLD + "post_sound_vad_without_transcript_blocks_four_repeated_turns_and_closes_bounded",
        _HOUSEHOLD + "post_sound_adjacent_double_talk_discards_aside_and_serves_following_command",
        _CAPTURE + "queued_stale_tool_call_across_local_barge_in_is_fenced_and_server_interrupted_does_not_double_rotate",
        "voice::room::tests::coo_segmentation_does_not_grant_a_followup_but_real_words_do",
        "duplex::tests::wake_no_speech_retract_expires_at_4_5s_and_two_stage_initial_deadline",
        "core::tests::wake_no_speech_retract_closes_quietly_at_5_5s_and_cancels_on_speech",
        "core::tests::listening_audio_gate_preserves_wake_preroll_and_quick_one_syllable_command",
        "core::tests::false_wake_button_shown_only_for_unconfirmed_whisper_wake_and_emits_rejected_fp",
        "core::tests::wake_chime_held_while_aec3_is_cold_and_reset_vad_prefers_post_agc_floor",
        "listening_gate::tests::wake_chime_warmup_blocks_stale_hangover_on_pause_and_preserves_continuous_speech",
        "listening_gate::tests::wake_chime_warmup_preserves_short_command_ending_inside_180ms_and_rejects_chime_residue",
        "listening_gate::tests::trim_wake_preroll_strips_wake_over_post_agc_room_floor_and_keeps_soft_3m_openings",
        "wake_thread::tests::post_agc_floor_tracker_tracks_idle_noise_and_ignores_subthreshold_speech",
        _CAPTURE + "input_transcript_revised_updates_caption_without_aborting_memory_playback",
        "voice_xai_grok::input::tests::same_item_in_place_asr_revision_after_real_completed_is_accepted_while_disjoint_stays_rejected",
    ),
    "sounds": (
        "sound_requests::tests::parent_question_requires_its_own_complete_reply",
        "sound_requests::tests::requests_bind_once_expire_merge_and_survive_restart",
        "sound_requests::tests::household_sound_creation_and_untrusted_answers_are_rejected",
        "companion::tests::sound_requests::companion_sound_packages_install_in_a_second_room_without_an_origin",
        "voice_xai_grok::tests::normalizes_voice_and_builds_session_update",
        "companion::tests::sound_requests::reviewed_pairs_extend_stock_and_resolve_exact_hebrew_subtypes",
        "companion::tests::sound_requests::reviewed_pairs_preserve_evicted_originals_when_adding_another_batch",
        "companion::tests::sound_requests::reviewed_pairs_are_never_evicted_when_the_archive_is_off",
        "companion::tests::sound_requests::reviewed_pairs_recover_after_full_cache_without_losing_the_only_good_copy",
        "companion::tests::sound_requests::legacy_wingbeat_without_translation_resolves_to_hebrew",
        "companion::tests::sound_requests::wing_flapping_subject_localizes_even_with_a_descriptive_english_title",
        "companion::tests::sound_requests::sound_requests_owner_decides_then_publishes_only_verified_pairs_quietly",
        "voice_xai_grok::receipt::tests::hebrew_speech_uses_only_reviewed_variants_and_points_the_bird_name",
        "tools::tests::sounds_play_resolves_rooster_qualifier_hebrew_and_different_on_single_take",
        _HOUSEHOLD + "spoken_sound_followups_preserve_same_take_and_switch_different_take_in_en_he_ru",
        _HOUSEHOLD + "post_sound_genuine_one_word_followups_succeed_in_en_he_ru",
        _HOUSEHOLD + "spoken_sound_correction_wins_before_an_early_call_claims_the_speaker",
        _CAPTURE + "shape_tool_response_for_voice_strips_sound_take_subtitle_and_unrequested_variant_label",
        "quack_bridge::media::tests::sound_pack_cap_preserves_a_natural_tail_and_bounds_long_clips",
        "quack_bridge::media::tests::only_the_drained_voice_presentation_gets_the_short_gap",
        "quack_bridge::tests::tests::sounds_different_keeps_fullbleed_active_without_exit_flash",
        "voice::spoken::tests::sound_questions_require_one_unqualified_known_subject",
        "voice_openai_codex::tests::ga_sound_lead_in_closes_in_300ms_despite_continuous_trailing_silent_opus_packets",
        "voice_openai_codex::tests::ownership::loopback_recovered_sound_late_caption_does_not_require_another_close",
        "voice_openai_codex::tests::ownership::streamed_sound_followup_and_matching_native_handoff_use_the_confirmed_take",
        "voice_replay::catalog::repeat_must_preserve_the_take_and_different_must_change_it",
        "voice_replay::catalog::qualify_the_sound_that_would_play_even_when_the_subject_looks_correct",
        "pack_index::tests::play_matches_whole_photo_labels_only_on_the_requested_pack",
        "tools::tests::sounds_play_cycles_requested_photos_and_never_drops_a_missing_breed",
        "tools::tests::sounds_remix_with_variant_subject_selects_matching_breed_photo",
        "sounds_pipeline::tests::sounds_create_for_variant_label_never_collides_onto_parent_pack",
        "cloud_media::tests::normalize_audio_to_nest_pcm16_wav_enforces_4_5s_cap_preserves_tractor_and_decodes_opus",
        "prompt::tests::default_voice_rules_use_wire_names_and_forbid_imitating_sounds",
    ),
    "games": (
        "canvas::quiz_tests::mixed_quiz_rotates_categories_and_deals_fresh_boards",
        "canvas::quiz_tests::voice_quiz_keeps_theme_and_redeals_on_restart_and_reopen",
        "canvas::quiz_tests::voice_switch_replaces_the_board_and_traces_only_theme_and_size",
        "canvas::quiz_tests::small_quiz_uses_the_fifth_picture_and_rechecks_installed_packs_on_restart",
        "canvas::quiz_tests::quiz_separates_confusable_choices",
        "canvas::quiz_tests::quiz_respects_sparse_and_unavailable_themes",
        "canvas::quiz_request::tests::quiz_titles_require_a_whole_named_game",
        "voice::activity::tests::sound_quiz_routes_named_launches_and_only_switches_a_visible_quiz",
        "voice_facade::tests::canvas_show_declares_and_forwards_sound_quiz_categories",
        "quack_bridge::canvas_ui::cue_audio::tests::quiz_rotates_take_on_a_new_question_and_keeps_it_across_replay_revisions",
        "quack_bridge::canvas_ui::tests::quiz_gallery_shuffles_all_photos_with_their_framing_and_preserves_replay",
        "quack_bridge::canvas_ui::tests::installed_sound_clue_plays_real_take_after_feedback_on_silent_headless_mixer",
        "quack_bridge::canvas_ui::tests::guess_the_sound_plays_clue_and_replay_during_live_listening_voice_session",
        _HOUSEHOLD + "game_spoken_choice_commits_during_draining_followup_reply_in_en_he_ru",
        _HOUSEHOLD + "game_speech_commits_only_the_visible_answer_in_en_he_ru",
        _HOUSEHOLD + "game_spoken_answer_cannot_spill_onto_a_new_question_after_touch",
        _HOUSEHOLD + "game_aside_cannot_bind_the_next_answer_to_a_retired_question",
        _HOUSEHOLD + "quoted_game_cues_never_act_on_appliances_or_start_a_countdown",
    ),
    "home": (
        _HOUSEHOLD + "home_retries_toggle_each_light_once_and_a_new_request_can_toggle_again",
        _HOUSEHOLD + "pending_home_change_is_neither_consent_nor_success",
        _CAPTURE + "same_room_chime_ack_suppresses_tts_and_closes_session_preserving_resume_token",
        "tools::tests::home_tools_enforce_allowlist_never_and_confirm_gates",
        "tools::tests::home_set_reports_pending_confirmation_until_observed",
    ),
    "timers-alarms": (
        _HOUSEHOLD + "corrected_timer_retries_preserve_the_countdown_until_a_fresh_request",
        _HOUSEHOLD + "parallel_extensions_by_label_and_id_apply_once",
        _HOUSEHOLD + "equivalent_alarm_writes_commit_once_per_request_and_distinct_targets_survive",
        "tools::tests::timer_pause_resume_add_and_alarm_crud_work_via_family_voice",
        "tools::tests::alarm_voice_followups_reject_ambiguity_and_honor_combined_multilingual_and_12h_targets",
        "core::tests::alarm_tool_backend_crud_updates_core_alarms",
        "voice_replay::catalog::timer_set_retries_ignore_label_case_and_whitespace_but_keep_word_boundaries",
        "trace::tests::timer_receipts_compare_effects_without_persisting_labels_or_ids",
        "health::tests::timer_incident_exports_only_comparisons_for_separate_creations",
        "voice_openai_codex::tests::ga_provisional_timer_correction_and_silent_replay_dedup_work_without_turn_done",
    ),
    "everyday-requests": (
        _HOUSEHOLD + "local_endpoint_can_read_the_clock_without_granting_other_actions",
        _HOUSEHOLD + "a_local_lookup_cannot_speak_after_a_correction_or_veto_a_new_handoff",
        "voice::room::tests::local_weather_needs_a_home_reading_for_the_unrevised_question",
        "voice_openai_codex::tests::ownership::a_question_mark_after_the_pause_preserves_only_the_same_words",
        "voice_openai_codex::tests::ownership::local_endpoint_rechecks_silence_when_the_reading_arrives",
        "voice_openai_codex::tests::ownership::local_endpoint_answers_only_a_settled_reading_once",
        "voice_openai_codex::tests::ownership::local_endpoint_yields_to_corrections_and_fresh_speech",
        "voice_openai_codex::tests::ownership::local_endpoint_yields_if_a_city_arrives_during_lookup",
        "voice_openai_codex::tests::ownership::local_endpoint_cannot_start_effects_or_finish_a_fragment",
        "voice_openai_codex::tests::ownership::local_endpoint_failure_waits_for_the_provider_without_asking_for_more_tools",
        "voice_replay::spike_tests::dialogue_silence_can_release_a_reading_without_a_provider_endpoint",
        "health::tests::numeric_temperature_units_do_not_switch_the_reply_language",
        "voice::lookup::tests::clock_boundaries_and_signed_temperatures_are_grounded",
        "weather::tests::geocode_place_uses_script_language_and_hebrew_locative_prefix_fallback",
        "web_search::tests::web_search_fails_over_from_depleted_gemini_to_xai_and_codex_and_strips_citations",
        "voice_openai_codex::tests::ownership::lookup_follows_the_speaker_through_corrections_and_late_handoffs",
        "voice_openai_codex::tests::timer::timer_retry_after_later_weather_reading_is_ignored",
        "voice_xai_grok::tests::clock_and_weather_always_use_live_grok_voice_with_zero_local_tts",
        "voice_xai_grok::tests::grok_pre_play_suppression_latch_blocks_trailing_pcm_after_buffered_sound_call",
        "health::tests::sound_intro_rejections_pre_play_leaks_and_stale_asr_drops_graduate_from_warn_to_hard_fail",
        "voice_xai_grok::tests::full_loopback_grok_websocket_audio_and_native_tool_call_roundtrip",
        "voice_openai_codex::tests::timer::a_settled_timer_cannot_run_again_inside_a_delegated_question",
        "voice_openai_codex::local_reply::settled_timer_accepts_digits_in_a_late_final_only_before_a_verified_question",
        "tools::tests::weather_and_events_tools_wire_and_enforce_voice_boundaries",
        "voice_facade::tests::speaker_volume_reports_acknowledged_state",
        _CAPTURE + "unvoiced_data_query_tool_rotation_speaks_unsuppressed_in_followup_turn",
        _CAPTURE + "kitchen_replay_cancelled_early_tool_is_never_replayed_when_asr_arrives",
    ),
    "privacy": (
        "policy::tests::family_voice_allowlist_denies_sensitive_tools",
        "policy::tests::validate_remix_reference_path_enforces_pack_dir_and_non_personal_provenance",
        "voice_memory::tests::plays_and_variety_never_disclose_personal_subset_without_phone_approval",
        "voice_memory::tests::guest_cannot_select_someone_elses_notebook_and_plays_do_not_train_favorites",
        "tools::tests::diagnostics_keep_timing_and_exclude_household_content",
        "cloud_media::web_photo::tests::openverse_hardcodes_mature_false_and_filters_mature_or_unsafe_items",
        "cloud_media::web_photo::tests::brave_hardcodes_safesearch_strict_blocks_strict_warning_and_prevents_key_redirect_leak",
        "cloud_media::web_photo::tests::wikimedia_rejects_nsfw_medical_gore_categories_and_preserves_dead_sea",
        "cloud_media::web_photo::tests::ssrf_private_ip_redirect_bad_content_type_and_oversize_body_rejected",
        "cloud_media::web_photo::tests::visual_critic_fail_closed_and_tier_policy_boundaries",
        "cloud_media::web_photo::tests::web_photo_full_failover_chain_openverse_wikimedia_inaturalist_pexels_brave_ai_fallback",
        "cloud_media::web_photo::tests::metadata_obfuscation_outbound_query_policy_and_search_402_isolation",
        "canvas::tests::canvas_show_photo_tier_routes_cleanly_ignores_null_args_and_blocks_conflicts",
    ),
    "music-media": (
        "duplex::tests::music_turn_closes_only_for_a_confirmed_start",
        "music::tests::spoken_collaborators_select_the_recording_and_preserve_the_current_song_on_a_miss",
        "music::selection::tests::only_catalog_credit_boundaries_can_join_performers",
        "music::selection::tests::artist_only_broad_requests_and_provider_order_survive",
        "music::tests::stale_local_playback_eof_ignored_after_preemption",
        "voice_replay::catalog::grade_the_selected_recording_not_the_presence_of_artist_words",
        _HOUSEHOLD + "music_ack_requires_a_started_dispatch_even_when_the_lookup_succeeded",
        _HOUSEHOLD + "music_candidate_pick_after_miss_stays_silent_and_preserves_resume_token",
    ),
}
VOICE_REGRESSIONS = {
    suite: tuple(name for cases in FAMILY_CASES.values() for name in cases
                 if name.startswith((_CAPTURE, "core::tests::", "core::evening_regressions::", "cues::tests::",
                                     "listening_gate::", "quack_bridge::", "wake_thread::")) == room)
    for suite, room in (("quack-agent-core-lib", False), ("room-voice-replays", True))
}
CORE_LIB_AGENT_MODULES += tuple(name for name in VOICE_REGRESSIONS["quack-agent-core-lib"]
                                if not name.startswith(CORE_LIB_AGENT_MODULES))
ROOM_VOICE_PREFIXES += tuple(name for name in VOICE_REGRESSIONS["room-voice-replays"]
                             if not name.startswith(ROOM_VOICE_PREFIXES))
ROOM_VOICE_ARGS = ["cargo", "test", "--locked", "-p", "quack", "--lib", "--no-default-features",
                   "--features", "fbdev,gpu,qa,webrtc-system", "--", *ROOM_VOICE_PREFIXES]
CORE_LIB_TESTS_REPRO = (
    "./tools/quack-cargo.sh cargo test --locked -p quack-agent --lib -- "
    + " ".join(CORE_LIB_AGENT_MODULES)
    + " && ./tools/quack-cargo.sh cargo test --locked -p quack-agent "
    + "--test ai_flock_security_eval --test device_logs_eval"
    + " && ./tools/quack-cargo.sh cargo test --locked -p audio --lib -- " + " ".join(CORE_LIB_AUDIO_FILTERS)
    + " && ./tools/quack-cargo.sh cargo test --locked -p wakeword --lib"
    + " && ./tools/quack-cargo.sh cargo test --locked -p audio --features webrtc-system --lib -- " + " ".join(ECHO_CANCELLER_FILTERS)
    + " && ./tools/quack-cargo.sh " + shlex.join(ROOM_VOICE_ARGS)
)
FAST_VOICE_REPRO = (
    "./tools/quack-cargo.sh cargo test --locked -p quack --test quack_voice_closed_loop_eval "
    "fast_ --no-default-features --features fbdev,gpu,qa,webrtc-system -- --test-threads=1 --nocapture"
)
STOP_TFLITE_REPRO = (
    "./tools/quack-cargo.sh cargo test --locked -p quack --test wake_thread "
    "--no-default-features --features fbdev,gpu,qa,webrtc-system -- --nocapture"
)
WAKE_BENCH_REPRO = "uv run --script tools/quack-wake-bench.py --neg-hours 1.6 --auto-compile --json"
DUPLEX_SCORECARD_REPRO = (
    "./tools/quack-cargo.sh cargo test --locked -p quack --test quack_voice_closed_loop_eval "
    "--test quack_voice_multiturn_e2e --no-default-features "
    "--features fbdev,gpu,qa,webrtc-system --no-fail-fast -- --test-threads=1 --nocapture"
)
SPATIAL_SCORECARD_REPRO = (
    "./tools/quack-cargo.sh cargo test --locked -p audio --features webrtc-system "
    "--test spatial_eval_scorecard -- --nocapture"
)
LAB_STANDIN_SPEC_PATH = REPO_ROOT / "eval" / "household-lab.json"
LAB_STANDIN_ROOM = "measured_sweep"  # The real display. The board's default preset has an echo 9.5 dB louder than measured.
LAB_STANDIN_REPRO = "QUACK_0DB_QA=1 python3 tools/quack-eval.py --gate lab-standin --json"
LAB_STANDIN_HARD_UX_BLOCKERS: frozenset[str] = frozenset({
    "hw_audio_leak",
    "voice_sound_overlap",
    "sound_withdrawn",
    "announcement_suppressed",
    "tool_speech_blocked",
    "tool_error",
})
VOICE_LIVE_REPRO = (
    "QUACK_VOICE_LIVE_EVAL=1 python3 tools/quack-eval.py --gate live --json"
)

VOICE_HEALTH_COUNTERS: dict[str, tuple[str, ...]] = {
    "audible_empty_said_reply_count": ("audible_empty_said_reply_count", "audible_empty_said_reply"),
    "pre_post_duplicate_audio_turns": ("pre_post_duplicate_audio_turns", "pre_post_duplicate_audio"),
    "duplicate_same_turn_tool_count": ("duplicate_same_turn_tool_count", "duplicate_same_turn_tool"),
    "sub2s_local_vad_barge_in_count": ("sub2s_local_vad_barge_in_count", "sub2s_local_vad_barge_in"),
}
REQUIRED_RELEASE_COUNTERS = ("hw_nonzero_samples", *VOICE_HEALTH_COUNTERS)

HARD_INVARIANT_ALIASES: dict[str, tuple[str, ...]] = {
    "hw_nonzero_samples": ("hw_nonzero_samples",),
    "voice_sound_overlap_ms": ("voice_sound_overlap_ms", "overlap_ms_max", "overlap_ms"),
    "pcm_dropped": ("pcm_dropped_total", "pcm_dropped", "pcm_dropped_frames", "pcm24k_zero_dropout"),
    "wedged_resume": ("wedged_resume", "wedged_resume_count", "wedged_resume_without_transcript"),
    "self_echo_count": ("self_echo_count", "self_echo", "self_barge_in_count"),
    "duplicate_tts_count": ("duplicate_tts_count", "duplicate_tts"),
    "ws_error": ("ws_error", "ws_error_count", "ws_errors"),
    **VOICE_HEALTH_COUNTERS,
}
SOAK_COUNTER_ALIASES = {
    "self_echo": ("self_echo_count", "self_echo"),
    "pcm24k_zero_dropout": ("pcm24k_zero_dropout_count", "pcm24k_zero_dropout"),
    "wedged_resume_without_transcript": ("wedged_resume_without_transcript_count", "wedged_resume_without_transcript"),
    "query_pre_post_speech_turns": ("query_pre_post_speech_turns", "query_pre_post_speech"),
    **VOICE_HEALTH_COUNTERS,
}
RELEASE_COUNT_METRICS = frozenset(HARD_INVARIANT_ALIASES) - {"voice_sound_overlap_ms"}
HEALTH_COUNT_FIELDS = frozenset(
    field for name in RELEASE_COUNT_METRICS for field in HARD_INVARIANT_ALIASES[name]
).union({"total_turns"}, *SOAK_COUNTER_ALIASES.values())

TRACKED_EOS_LANGUAGES: tuple[str, ...] = ("en", "he", "ru")
DEFAULT_MAX_EVAL_TOTAL_CPU_PCT = 25.0
DEFAULT_MAX_SOAK_WAKE_TOTAL_CPU_P95_PCT = 25.0
DEFAULT_MAX_SOAK_SUB2S_BARGE_IN = 3
DEFAULT_MAX_EOS_P95_MS = 2500.0
DEFAULT_MAX_HE_VS_EN_EOS_DRAG_RATIO = 2.0

LOWER_IS_BETTER_METRICS: frozenset[str] = frozenset({
    "faph",
    "frr",
    "eval_duty_pct",
    "eval_total_cpu_pct",
    "wake_total_cpu_p95_pct",
    "ttfa_p95_ms",
    "false_interrupt_retract_p95_ms",
    "end_of_speech_p50_ms_en",
    "end_of_speech_p95_ms_en",
    "end_of_speech_p50_ms_he",
    "end_of_speech_p95_ms_he",
    "end_of_speech_p50_ms_ru",
    "end_of_speech_p95_ms_ru",
    "he_vs_en_eos_p50_ratio",
    "he_vs_en_eos_p95_ratio",
})
HIGHER_IS_BETTER_METRICS: frozenset[str] = frozenset({
    "adapt_max_neg_margin",
    "pass_pow_3",
    "min_scenario_pass_at_3",
    "tool_accuracy_rate",
})


@dataclass
class GateResult:
    id: str
    status: str  # pass | canary-degraded | known | skip | fail | blocked. `known` is red on the household's build too.
    duration_ms: float
    details: str
    repro_cmd: str
    artifacts: list[str] = field(default_factory=list)
    subchecks: list[dict] | None = None
    shortfalls: list[str] = field(default_factory=list)  # Still short of the finished standard.
    fixed: list[str] = field(default_factory=list)  # Red on the household's build, passing here.
    voice: dict | None = None  # What a build has earned. Only `voice-promotion` sets it.
    wake_pack_sha256: str = ""  # The wake files that were measured. Displays install no others.

    def to_dict(self) -> dict:
        data = {
            "id": self.id,
            "status": self.status,
            "duration_ms": round(self.duration_ms, 2),
            "details": self.details,
            "repro_cmd": self.repro_cmd,
            "artifacts": self.artifacts,
        }
        if self.subchecks is not None:
            data["subchecks"] = self.subchecks
        data.update({k: v for k, v in (("shortfalls", self.shortfalls), ("fixed", self.fixed),
                                       ("voice", self.voice), ("wake_pack_sha256", self.wake_pack_sha256)) if v})
        return data


def _tail_line(text: str, fallback: str = "") -> str:
    # Cargo's final line names only the binary. Keep bounded test identifiers
    # from the failure summary, never assertion messages or captured speech.
    if "test result: FAILED." in text:
        _, section, summary = text.partition("test result: FAILED.")[0].rpartition("\nfailures:\n")
        if section:
            names = re.findall(r"^    ([a-z][a-z0-9_:]{0,190})$", summary, re.MULTILINE)
            if names:
                return "Failed Rust tests " + ", ".join(names[:6])
    lines = [line.strip() for line in text.splitlines() if line.strip()]
    return lines[-1] if lines else fallback


def _known_failures(output: str, known: Collection[str]) -> tuple[bool, list[str], list[str]]:
    """Split known failures into still red and fixed, and say whether they explain every failed test.

    INVARIANT: a crash, a missing summary or an unlisted name is never explained. An ignored test is not fixed.
    """
    summaries = list(re.finditer(r"^test result: (ok|FAILED)\. \d+ passed; (\d+) failed;", output, re.MULTILINE))
    explained = (0 < len(re.findall(r"^\s+Running ", output, re.MULTILINE)) == len(summaries)
                 and "(signal: " not in output)
    failed: set[str] = set()
    start = 0
    for summary in summaries:
        block, start = output[start:summary.start()], summary.end()
        if summary[1] == "FAILED":
            names = re.findall(r"^    ([\w:]+)$", block.rpartition("\nfailures:\n")[2], re.MULTILINE)
            explained = explained and len(names) == int(summary[2])
            failed.update(names)
    ran = set(re.findall(r"^test ([\w:]+) \.\.\.(?! ignored)", output, re.MULTILINE))
    return explained and failed <= set(known), sorted(failed & set(known)), sorted((ran & set(known)) - failed)


def _python_script_cmd(script_rel: str) -> list[str]:
    if shutil.which("uv") and "# /// script" in (REPO_ROOT / script_rel).read_text().splitlines():
        return ["uv", "run", "--script", script_rel]
    return [sys.executable, script_rel]


def run_simple_gate(gate_id: str, cmd: list[str], repro_cmd: str) -> GateResult:
    t0 = time.perf_counter()
    res = subprocess.run(
        cmd,
        cwd=REPO_ROOT,
        capture_output=True,
        text=True,
        check=False,
    )
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    combined = (res.stdout or "") + ("\n" + res.stderr if res.stderr else "")
    details = _tail_line(combined, f"exit {res.returncode}")
    if res.returncode == 0:
        return GateResult(
            id=gate_id,
            status="pass",
            duration_ms=elapsed_ms,
            details=_tail_line(res.stdout, details),
            repro_cmd=repro_cmd,
        )
    return GateResult(
        id=gate_id,
        status="fail",
        duration_ms=elapsed_ms,
        details=f"rc={res.returncode}: {details}",
        repro_cmd=repro_cmd,
    )


def _linux_host_script_cmd(
    script_rel: str,
    script_args: list[str],
    *,
    as_nobody: bool = False,
) -> tuple[list[str], str]:
    """Run Linux/Debian-targeted host checks in the ARM64 builder container on non-Linux hosts."""
    local_cmd = [*_python_script_cmd(script_rel), *script_args]
    local_repro = shlex.join(["uv", "run", "--script", script_rel, *script_args])
    if platform.system() == "Linux":
        return local_cmd, local_repro
    rt = _container_runtime()
    builder_image = os.environ.get("QUACK_BUILDER_IMAGE") or BUILDER_IMAGE_DEFAULT
    if not (rt and _container_image_present(builder_image, rt)):
        return local_cmd, local_repro
    inner_cmd = shlex.join(["python3", script_rel, *script_args])
    if as_nobody:
        inner_shell = f"HOME=/tmp su -s /bin/bash nobody -c {shlex.quote(inner_cmd)}"
    else:
        inner_shell = inner_cmd
    cmd = [
        rt,
        "run",
        "--rm",
        "--platform",
        "linux/arm64",
        "-v",
        f"{REPO_ROOT}:/work:ro",
        "-w",
        "/work",
        builder_image,
        "bash",
        "-c",
        inner_shell,
    ]
    return cmd, local_repro


def run_hygiene_gates() -> list[GateResult]:
    brand_cmd, brand_repro = _linux_host_script_cmd("tools/sync-brand-assets.py", ["--check"])
    return [
        run_simple_gate(
            "invariants-check",
            [sys.executable, "./tools/check-invariants.py"],
            "./tools/check-invariants.py",
        ),
        run_simple_gate(
            "invariants-selftest",
            [sys.executable, "./tools/check-invariants.py", "--self-test"],
            "./tools/check-invariants.py --self-test",
        ),
        run_simple_gate(
            "spdx-check",
            ["./tools/check-spdx.sh"],
            "./tools/check-spdx.sh",
        ),
        run_simple_gate(
            "private-check",
            ["./tools/check-private.sh"],
            "./tools/check-private.sh",
        ),
        run_simple_gate(
            "brand-assets-check",
            brand_cmd,
            brand_repro,
        ),
        run_simple_gate(
            "knowledge-stack",
            _python_script_cmd("tools/test-knowledge-stack.py"),
            "uv run --script tools/test-knowledge-stack.py",
        ),
    ]


def run_quackos_offline_gate(case_substr: str | None) -> GateResult:
    script_args = ["--json"]
    if case_substr:
        script_args.extend(["--case", case_substr])
    cmd, repro_cmd = _linux_host_script_cmd(
        "tools/test-quackos-offline.py",
        script_args,
        as_nobody=True,
    )

    t0 = time.perf_counter()
    res = subprocess.run(
        cmd,
        cwd=REPO_ROOT,
        capture_output=True,
        text=True,
        check=False,
    )
    elapsed_ms = (time.perf_counter() - t0) * 1000.0

    try:
        scorecard = _materialize_json_tree(_loads_strict_json(res.stdout))
        if not isinstance(scorecard, dict) or not isinstance(scorecard.get("checks"), list):
            raise ValueError("expected an object with a checks list")
        subchecks = scorecard["checks"]
        passed, skipped, failed = (
            _strict_nonneg_int(scorecard.get(k), k) for k in ("passed", "skipped", "failed")
        )
        if any(not isinstance(check, dict) for check in subchecks):
            raise ValueError("each check must be an object")
        statuses = [check.get("status") for check in subchecks]
        if (passed + skipped + failed != len(subchecks)
                or [passed, skipped, failed] != [statuses.count(s) for s in ("pass", "skip", "fail")]):
            raise ValueError("summary counts disagree with individual checks")
    except ValueError as exc:
        err_detail = _tail_line(res.stderr, str(exc))
        return GateResult(
            id="quackos-offline",
            status="fail",
            duration_ms=elapsed_ms,
            details=f"invalid OS scorecard (rc={res.returncode}): {err_detail}",
            repro_cmd=repro_cmd,
            subchecks=[],
        )

    status = "pass" if res.returncode == 0 and passed > 0 and failed == 0 else "fail"
    details = f"{passed} passed, {skipped} skipped, {failed} failed"
    return GateResult(
        id="quackos-offline",
        status=status,
        duration_ms=elapsed_ms,
        details=details,
        repro_cmd=repro_cmd,
        subchecks=subchecks,
    )


def _locate_quack_init() -> Path | None:
    target_cache = Path(
        os.environ.get("QUACK_TARGET_CACHE") or (Path.home() / ".cache" / "quack-target")
    )
    candidates = [
        target_cache / "release" / "quack-init",
        REPO_ROOT / "target" / "release" / "quack-init",
    ]
    for candidate in candidates:
        if candidate.is_file():
            return candidate
    return None


def _locate_arm64_kernel() -> Path | None:
    env_kernel = os.environ.get("QUACK_QEMU_KERNEL")
    if env_kernel:
        kp = Path(env_kernel)
        if kp.is_file() and os.access(kp, os.R_OK):
            return kp
        return None

    for pattern in ("/boot/vmlinuz-*-arm64", "/boot/vmlinuz*", "/boot/Image"):
        for match in sorted(glob.glob(pattern)):
            kp = Path(match)
            if kp.is_file() and os.access(kp, os.R_OK):
                return kp
    return None


def _container_runtime() -> str | None:
    if platform.system() == "Darwin":
        for d in ("/opt/homebrew/bin", "/usr/local/bin"):
            if d not in os.environ.get("PATH", "").split(os.pathsep) and os.path.isdir(d):
                os.environ["PATH"] = f"{d}{os.pathsep}{os.environ.get('PATH', '')}"
    # Share the wrapper's override handling, daemon probes and fallback order.
    result = subprocess.run(
        ["/bin/bash", "-c", 'source "$1" && quack_detect_container_runtime',
         "quack-eval", str(REPO_ROOT / "tools/lib/container-runtime.sh")],
        capture_output=True, text=True, check=False,
    )
    return result.stdout.strip() if result.returncode == 0 else None


def _container_image_present(image: str, rt: str | None = None) -> bool:
    rt = rt or _container_runtime()
    if not rt:
        return False
    res = subprocess.run(
        [rt, "image", "inspect", image],
        capture_output=True,
        check=False,
    )
    return res.returncode == 0


def _ensure_apple_volumes() -> None:
    vols = [
        (os.environ.get("QUACK_CARGO_VOL") or "quack-cargo", "4G"),
        (os.environ.get("QUACK_TARGET_VOL") or "quack-target", "16G"),
        (os.environ.get("QUACK_WEBRTC_VOL") or "quack-webrtc", "512M"),
    ]
    if (os.environ.get("QUACK_NO_SCCACHE") or "1") != "1":
        vols.append((os.environ.get("QUACK_SCCACHE_VOL") or "quack-sccache", "4G"))
    for vol, size in vols:
        chk = subprocess.run(["container", "volume", "inspect", vol], capture_output=True, check=False)
        if chk.returncode != 0:
            subprocess.run(["container", "volume", "create", "--size", size, vol], capture_output=True, check=False)


def run_quack_init_qemu_gate() -> GateResult:
    repro_cmd = "./tools/test-quack-init-qemu.sh"
    t0 = time.perf_counter()

    kernel_path = _locate_arm64_kernel()
    if kernel_path is None:
        return GateResult(
            id="quack-init-qemu",
            status="fail" if os.environ.get("QUACK_QEMU_KERNEL") else "skip",
            duration_ms=(time.perf_counter() - t0) * 1000.0,
            details="readable ARM64 kernel not found ($QUACK_QEMU_KERNEL or /boot)",
            repro_cmd=repro_cmd,
        )

    init_bin = _locate_quack_init()
    if init_bin is None:
        return GateResult(
            id="quack-init-qemu",
            status="fail",
            duration_ms=(time.perf_counter() - t0) * 1000.0,
            details="quack-init binary not found in release target cache",
            repro_cmd=repro_cmd,
        )

    qemu_image = os.environ.get("QUACK_QEMU_IMAGE") or "quack-thinksmart-qemu:trixie"
    if not shutil.which("qemu-system-aarch64") and not _container_image_present(qemu_image):
        return GateResult(
            id="quack-init-qemu",
            status="fail",
            duration_ms=(time.perf_counter() - t0) * 1000.0,
            details=f"neither qemu-system-aarch64 nor container image {qemu_image} is available",
            repro_cmd=repro_cmd,
        )

    res = subprocess.run(
        ["./tools/test-quack-init-qemu.sh", "--init-bin", str(init_bin)],
        cwd=REPO_ROOT,
        capture_output=True,
        text=True,
        check=False,
    )
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    combined = (res.stdout or "") + ("\n" + res.stderr if res.stderr else "")
    details = _tail_line(combined, f"exit {res.returncode}")
    if res.returncode == 0:
        return GateResult(
            id="quack-init-qemu",
            status="pass",
            duration_ms=elapsed_ms,
            details=details,
            repro_cmd=repro_cmd,
        )
    return GateResult(
        id="quack-init-qemu",
        status="fail",
        duration_ms=elapsed_ms,
        details=f"rc={res.returncode}: {details}",
        repro_cmd=repro_cmd,
    )


def run_gpu_gles3_gate() -> GateResult:
    repro_cmd = "./tools/test-gpu-gles3.sh"
    t0 = time.perf_counter()

    if not _container_image_present("quack-gate2-builder:trixie"):
        return GateResult(
            id="gpu-gles3",
            status="skip",
            duration_ms=(time.perf_counter() - t0) * 1000.0,
            details="builder image quack-gate2-builder:trixie not available",
            repro_cmd=repro_cmd,
        )

    env = os.environ.copy()
    env.setdefault(
        "QUACK_GLES3_TARGET_CACHE",
        str(Path.home() / ".cache" / "quack-target-gles3"),
    )
    env.setdefault("QUACK_GLES3_KEEP_TARGET", "0")

    res = subprocess.run(
        ["./tools/test-gpu-gles3.sh"],
        cwd=REPO_ROOT,
        env=env,
        capture_output=True,
        text=True,
        check=False,
    )
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    combined = (res.stdout or "") + ("\n" + res.stderr if res.stderr else "")
    details = _tail_line(combined, f"exit {res.returncode}")
    if res.returncode == 0:
        return GateResult(
            id="gpu-gles3",
            status="pass",
            duration_ms=elapsed_ms,
            details=details,
            repro_cmd=repro_cmd,
        )
    return GateResult(
        id="gpu-gles3",
        status="fail",
        duration_ms=elapsed_ms,
        details=f"rc={res.returncode}: {details}",
        repro_cmd=repro_cmd,
    )


def run_voice_bakeoff_selftest_gate() -> GateResult:
    cmd = [sys.executable, "tools/quack-voice-bakeoff.py", "--self-test", "--json"]
    repro_cmd = "python3 tools/quack-voice-bakeoff.py --self-test --json"
    t0 = time.perf_counter()
    res = subprocess.run(
        cmd,
        cwd=REPO_ROOT,
        capture_output=True,
        text=True,
        check=False,
    )
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    try:
        scorecard = json.loads(res.stdout)
    except json.JSONDecodeError as exc:
        err_detail = _tail_line(res.stderr or res.stdout, str(exc))
        return GateResult(
            id="voice-bakeoff-selftest",
            status="fail",
            duration_ms=elapsed_ms,
            details=f"invalid JSON from quack-voice-bakeoff.py --self-test (rc={res.returncode}): {err_detail}",
            repro_cmd=repro_cmd,
            subchecks=[],
        )

    passed = int(scorecard.get("passed", 0))
    skipped = int(scorecard.get("skipped", 0))
    failed = int(scorecard.get("failed", 0))
    subchecks = scorecard.get("gates", [])
    status = "pass" if res.returncode == 0 and failed == 0 else "fail"
    details = f"{passed} passed, {skipped} skipped, {failed} failed"
    return GateResult(
        id="voice-bakeoff-selftest",
        status=status,
        duration_ms=elapsed_ms,
        details=details,
        repro_cmd=repro_cmd,
        subchecks=subchecks,
    )


def run_quack_qa_selftest_gate() -> GateResult:
    cmd = [sys.executable, "tools/quack-qa.py", "--self-test", "--json"]
    repro_cmd = "python3 tools/quack-qa.py --self-test --json"
    t0 = time.perf_counter()
    res = subprocess.run(
        cmd,
        cwd=REPO_ROOT,
        capture_output=True,
        text=True,
        check=False,
    )
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    try:
        scorecard = json.loads(res.stdout)
    except json.JSONDecodeError as exc:
        err_detail = _tail_line(res.stderr or res.stdout, str(exc))
        return GateResult(
            id="quack-qa-selftest",
            status="fail",
            duration_ms=elapsed_ms,
            details=f"invalid JSON from quack-qa.py --self-test (rc={res.returncode}): {err_detail}",
            repro_cmd=repro_cmd,
            subchecks=[],
        )

    passed = int(scorecard.get("passed", 0))
    skipped = int(scorecard.get("skipped", 0))
    failed = int(scorecard.get("failed", 0))
    subchecks = scorecard.get("gates", [])
    status = "pass" if res.returncode == 0 and failed == 0 else "fail"
    details = f"{passed} passed, {skipped} skipped, {failed} failed"
    return GateResult(
        id="quack-qa-selftest",
        status=status,
        duration_ms=elapsed_ms,
        details=details,
        repro_cmd=repro_cmd,
        subchecks=subchecks,
    )


def _run_quackctl(
    quackctl_args: list[str],
    *,
    state_dir: Path | None = None,
) -> tuple[subprocess.CompletedProcess[str] | None, str, str | None]:
    # Use the same checkout and builder as the tests. An executable on PATH
    # or in a release cache may implement a different health contract.
    args = list(quackctl_args)
    host = _use_host_cargo()
    if state_dir is not None:
        state_dir = state_dir.resolve()
        args[1:1] = ["--state-dir", str(state_dir) if host else "/corpus"]
    cmd = ["cargo", "run", "--locked", "--quiet", "-p", "quack-agent", "--bin", "quackctl", "--", *args]
    result, reason = _run_quack_cargo(cmd, corpus_dir=state_dir)
    repro = ("python3 tools/quack-eval.py --gate fast --json" if state_dir is not None
             else shlex.join(cmd if host else ["./tools/quack-cargo.sh", *cmd]))
    return result, repro, reason


def run_voice_gate(require_runnable: bool = False) -> GateResult:
    t0 = time.perf_counter()
    unavailable_status = "fail" if require_runnable else "skip"
    res, repro_cmd, skip_reason = _run_quackctl(["eval"])
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    if res is None:
        return GateResult(
            id="voice-eval",
            status=unavailable_status,
            duration_ms=elapsed_ms,
            details=skip_reason or "quackctl unavailable",
            repro_cmd=repro_cmd,
        )

    status = "fail"
    try:
        report = _materialize_json_tree(_loads_strict_json(res.stdout))
        if not isinstance(report, dict):
            raise ValueError("expected a scorecard object")
        total, passed, failed = (
            _strict_nonneg_int(report.get(k), k) for k in ("total", "passed", "failed")
        )
        if total != passed + failed:
            raise ValueError("total disagrees with passed + failed")
        if "cases" in report:
            cases = report["cases"]
            if (not isinstance(cases, list) or len(cases) != total
                    or any(not isinstance(c, dict) or type(c.get("passed")) is not bool for c in cases)
                    or sum(c["passed"] for c in cases) != passed):
                raise ValueError("summary counts disagree with individual cases")
        details = f"{passed}/{total} passed, {failed} failed"
        if report.get("p95_latency_ms") is not None:
            details += f", p95={report['p95_latency_ms']}ms"
        if res.returncode == 0 and passed > 0 and failed == 0:
            status = "pass"
    except ValueError as exc:
        details = f"invalid voice scorecard: {exc}"
    if res.returncode:
        details += f" (rc={res.returncode})"
    return GateResult("voice-eval", status, elapsed_ms, details, repro_cmd)


def run_voice_facade_ab_gate(require_runnable: bool = False) -> GateResult:
    t0 = time.perf_counter()
    unavailable_status = "fail" if require_runnable else "skip"
    res, repro_cmd, skip_reason = _run_quackctl(["eval", "--compare-facade"])
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    if res is None:
        return GateResult(
            id="voice-facade-ab",
            status=unavailable_status,
            duration_ms=elapsed_ms,
            details=skip_reason or "quackctl unavailable",
            repro_cmd=repro_cmd,
        )

    combined = (res.stdout or "") + ("\n" + res.stderr if res.stderr else "")
    try:
        data = json.loads(res.stdout)
    except json.JSONDecodeError as exc:
        return GateResult(
            id="voice-facade-ab",
            status="fail",
            duration_ms=elapsed_ms,
            details=f"rc={res.returncode}: invalid JSON from quackctl eval --compare-facade ({exc}): {_tail_line(combined)}",
            repro_cmd=repro_cmd,
        )

    facade_metrics = data.get("facade_metrics") if isinstance(data, dict) else None
    schema_bytes = facade_metrics.get("schema_bytes") if isinstance(facade_metrics, dict) else None
    schema_ok = isinstance(schema_bytes, int) and schema_bytes <= 6800
    parity_ok = data.get("policy_parity_ok") is True
    failed_cnt = int(data.get("failed", 0))
    total_cnt = int(data.get("total", 0))
    granular_passed = int(data.get("granular_passed", 0))
    facade_passed = int(data.get("facade_passed", 0))
    saved_bytes = data.get("schema_bytes_saved", 0)
    reduction_pct = data.get("schema_reduction_pct", 0.0)
    p95_ms = data.get("p95_latency_ms")

    subchecks = [
        {
            "id": "facade-schema-budget",
            "status": "pass" if schema_ok else "fail",
            "details": f"facade_metrics.schema_bytes={schema_bytes} (limit <= 6800, saved={saved_bytes}, {reduction_pct}%)",
        },
        {
            "id": "facade-policy-parity",
            "status": "pass" if parity_ok else "fail",
            "details": f"policy_parity_ok={data.get('policy_parity_ok')}",
        },
        {
            "id": "facade-eval-cases",
            "status": "pass" if res.returncode == 0 and failed_cnt == 0 else "fail",
            "details": f"facade={facade_passed}/{total_cnt}, granular={granular_passed}/{total_cnt}, failed={failed_cnt}",
        },
    ]
    passed = res.returncode == 0 and failed_cnt == 0 and schema_ok and parity_ok
    p95_part = f", p95={p95_ms}ms" if p95_ms is not None else ""
    details = (
        f"facade={facade_passed}/{total_cnt}, granular={granular_passed}/{total_cnt}, "
        f"schema_bytes={schema_bytes}/6800, policy_parity_ok={parity_ok}{p95_part}"
    )
    return GateResult(
        id="voice-facade-ab",
        status="pass" if passed else "fail",
        duration_ms=elapsed_ms,
        details=details if passed else f"rc={res.returncode}: {details}",
        repro_cmd=repro_cmd,
        subchecks=subchecks,
    )


def _load_gemini_api_key_silent() -> str | None:
    """Read GEMINI_API_KEY from env or ~/.config/quack/secrets.env without logging it."""
    for env_name in ("GEMINI_API_KEY", "GOOGLE_API_KEY"):
        val = os.environ.get(env_name, "").strip()
        if val:
            return val
    secrets_file = Path.home() / ".config" / "quack" / "secrets.env"
    if not secrets_file.is_file():
        return None
    try:
        for raw_line in secrets_file.read_text(encoding="utf-8").splitlines():
            line = raw_line.strip()
            if not line or line.startswith("#"):
                continue
            if line.startswith("export "):
                line = line[len("export ") :].strip()
            if "=" not in line:
                continue
            key, val = line.split("=", 1)
            if key.strip() in ("GEMINI_API_KEY", "GOOGLE_API_KEY"):
                cleaned = val.strip().strip('"').strip("'").strip()
                if cleaned:
                    return cleaned
    except OSError:
        return None
    return None


def _locate_wakeword_third_party() -> Path | None:
    """Return local or primary-worktree crates/wakeword/third_party when tflite-micro is cached."""
    local_dir = REPO_ROOT / "crates" / "wakeword" / "third_party"
    if (local_dir / "tflite-micro").is_dir():
        return None  # Already inside REPO_ROOT mount.
    res = subprocess.run(
        ["git", "rev-parse", "--git-common-dir"],
        cwd=REPO_ROOT,
        capture_output=True,
        text=True,
        check=False,
    )
    if res.returncode != 0:
        return None
    common = Path(res.stdout.strip())
    if not common.is_absolute():
        common = (REPO_ROOT / common).resolve()
    primary_tp = common.parent / "crates" / "wakeword" / "third_party"
    if (primary_tp / "tflite-micro").is_dir():
        return primary_tp
    return None


def _redact_secret(text: str, secret: str | None) -> str:
    if not secret:
        return text
    return text.replace(secret, "[REDACTED]")


def _host_has_webrtc_system() -> bool:
    if not shutil.which("pkg-config"):
        return False
    res = subprocess.run(
        ["pkg-config", "--exists", "webrtc-audio-processing-2"],
        capture_output=True,
        check=False,
    )
    return res.returncode == 0


def _use_host_cargo() -> bool:
    if os.environ.get("QUACK_USE_CONTAINER", "").strip() == "1":
        return False
    if os.environ.get("QUACK_FORCE_HOST_CARGO", "").strip() == "1":
        return bool(shutil.which("cargo"))
    if not shutil.which("cargo") or platform.system() != "Linux":
        return False
    if _host_has_webrtc_system():
        return True
    builder_image = os.environ.get("QUACK_BUILDER_IMAGE") or BUILDER_IMAGE_DEFAULT
    rt = _container_runtime()
    if rt and _container_image_present(builder_image, rt):
        return False
    return True


def _run_quack_cargo(
    cargo_args: list[str],
    *,
    extra_env: dict[str, str] | None = None,
    out_mount: tuple[Path, str] | None = None,
    corpus_dir: Path | None = None,
    api_key: str | None = None,
) -> tuple[subprocess.CompletedProcess[str] | None, str | None]:
    """Run Cargo from this checkout on Linux or in the builder, always at 0 dB."""
    env_vars = dict(extra_env or {})
    env_vars.setdefault("QUACK_0DB_QA", "1")
    builder_image = os.environ.get("QUACK_BUILDER_IMAGE") or BUILDER_IMAGE_DEFAULT
    tmp_env_path: Path | None = None
    tmp_target_dir: Path | None = None

    try:
        if _use_host_cargo():
            env = os.environ.copy()
            env.pop("QUACK_ALLOW_SPEAKER_AUDIO", None)
            env.update(env_vars)
            if api_key:
                env["GEMINI_API_KEY"] = api_key
            res = subprocess.run(
                cargo_args,
                cwd=REPO_ROOT,
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            return res, None

        rt = _container_runtime()
        if not rt or not _container_image_present(builder_image, rt):
            return None, f"neither Linux host cargo nor container image {builder_image} is available"

        # Linked worktrees point outside /work. Match the SHA stamped by quack-cargo.sh.
        if (sha := _current_git_sha()) != "unknown":
            env_vars["QUACK_GIT_SHA"] = sha

        if api_key:
            fd, env_file = tempfile.mkstemp(prefix="quack-eval-", suffix=".env")
            tmp_env_path = Path(env_file)
            os.chmod(tmp_env_path, 0o600)
            with os.fdopen(fd, "w", encoding="utf-8") as fh:
                fh.write(f"GEMINI_API_KEY={api_key}\n")

        build_jobs = os.environ.get("CARGO_BUILD_JOBS") or ("1" if rt == "container" else "8")
        no_sccache = os.environ.get("QUACK_NO_SCCACHE") or ("1" if rt == "container" else "0")
        lock_path: Path | None = None
        if rt == "container":
            _ensure_apple_volumes()
            lock_path = Path(os.environ.get("QUACK_CARGO_LOCK") or "/tmp/quack-apple-container-cargo.lock")
            cmd = [
                "container",
                "run",
                "--rm",
                "--platform",
                "linux/arm64",
                "-c",
                os.environ.get("QUACK_CONTAINER_CPUS") or "6",
                "-m",
                os.environ.get("QUACK_CONTAINER_MEM") or "8G",
            ]
            if tmp_env_path is not None:
                cmd.extend(["--env-file", str(tmp_env_path)])
            mounts = [
                "-v",
                f"{REPO_ROOT}:/work:ro",
                "-v",
                f"{os.environ.get('QUACK_CARGO_VOL') or 'quack-cargo'}:/cargo",
                "-v",
                f"{os.environ.get('QUACK_TARGET_VOL') or 'quack-target'}:/target",
            ]
            if no_sccache != "1":
                mounts.extend(["-v", f"{os.environ.get('QUACK_SCCACHE_VOL') or 'quack-sccache'}:/sccache"])
            mounts.extend(["-v", f"{os.environ.get('QUACK_WEBRTC_VOL') or 'quack-webrtc'}:/webrtc-cache:ro"])
            cmd.extend(
                [
                    *mounts,
                    "-w",
                    "/work",
                    "-e",
                    "CARGO_HOME=/cargo",
                    "-e",
                    "CARGO_TARGET_DIR=/target",
                    "-e",
                    "SCCACHE_DIR=/sccache",
                    "-e",
                    f"CARGO_BUILD_JOBS={build_jobs}",
                    "-e",
                    f"CARGO_INCREMENTAL={os.environ.get('CARGO_INCREMENTAL', '0')}",
                    "-e",
                    f"QUACK_NO_SCCACHE={no_sccache}",
                    "-e",
                    "PKG_CONFIG_PATH=/webrtc-cache/prefix/lib/pkgconfig:/usr/lib/aarch64-linux-gnu/pkgconfig",
                    "-e",
                    "LD_LIBRARY_PATH=/webrtc-cache/prefix/lib",
                    "-e",
                    "CXXFLAGS=-I/webrtc-cache/prefix/include",
                    "-e",
                    "BINDGEN_EXTRA_CLANG_ARGS=-I/webrtc-cache/prefix/include",
                ]
            )
            cleanup_cmd = ""
        else:
            custom_target = os.environ.get("QUACK_VOICE_LIVE_TARGET_DIR") or os.environ.get("QUACK_TARGET_CACHE")
            default_target = Path.home() / ".cache" / "quack-target"
            if custom_target:
                target_dir = Path(custom_target).resolve()
                target_dir.mkdir(parents=True, exist_ok=True)
                cleanup_cmd = ""
            elif default_target.is_dir():
                target_dir = default_target
                cleanup_cmd = ""
            else:
                tmp_target_dir = Path(tempfile.mkdtemp(prefix="quack-target-eval-"))
                target_dir = tmp_target_dir
                cleanup_cmd = "; rc=$?; rm -rf /target/* /target/.[!.]* /target/..?* 2>/dev/null || true; exit $rc"

            cargo_cache = Path(os.environ.get("QUACK_CARGO_CACHE") or (Path.home() / ".cache" / "quack-cargo"))
            sccache_cache = Path(os.environ.get("QUACK_SCCACHE_CACHE") or (Path.home() / ".cache" / "quack-sccache"))
            cargo_cache.mkdir(parents=True, exist_ok=True)
            sccache_cache.mkdir(parents=True, exist_ok=True)
            webrtc_cache = Path(os.environ.get("QUACK_WEBRTC_CACHE") or (Path.home() / ".cache" / "quack-webrtc-aarch64"))
            lock_path = Path(os.environ.get("QUACK_CARGO_LOCK") or (target_dir / ".quack-cargo.lock"))
            cmd = [
                rt,
                "run",
                "--rm",
                "--platform",
                os.environ.get("QUACK_BUILDER_PLATFORM") or "linux/arm64",
            ]
            if tmp_env_path is not None:
                cmd.extend(["--env-file", str(tmp_env_path)])
            cmd.extend(
                [
                    "-v",
                    f"{REPO_ROOT}:/work:ro",
                    "-v",
                    f"{cargo_cache}:/cargo",
                    "-v",
                    f"{target_dir}:/target",
                    "-v",
                    f"{sccache_cache}:/sccache",
                    "-w",
                    "/work",
                    "-e",
                    "CARGO_HOME=/cargo",
                    "-e",
                    "CARGO_TARGET_DIR=/target",
                    "-e",
                    "SCCACHE_DIR=/sccache",
                    "-e",
                    f"CARGO_BUILD_JOBS={build_jobs}",
                    "-e",
                    f"QUACK_NO_SCCACHE={os.environ.get('QUACK_NO_SCCACHE', '0')}",
                ]
            )
            if webrtc_cache.is_dir():
                cmd.extend(
                    [
                        "-v",
                        f"{webrtc_cache}:/webrtc-cache:ro",
                        "-e",
                        "PKG_CONFIG_PATH=/webrtc-cache/prefix/lib/pkgconfig:/usr/lib/aarch64-linux-gnu/pkgconfig:/usr/lib/x86_64-linux-gnu/pkgconfig",
                        "-e",
                        "LD_LIBRARY_PATH=/webrtc-cache/prefix/lib",
                        "-e",
                        "CXXFLAGS=-I/webrtc-cache/prefix/include",
                        "-e",
                        "BINDGEN_EXTRA_CLANG_ARGS=-I/webrtc-cache/prefix/include",
                    ]
                )

        if out_mount is not None:
            host_dir, guest_dir = out_mount
            cmd.extend(["-v", f"{host_dir}:{guest_dir}"])
        if corpus_dir is not None and corpus_dir.is_dir():
            cmd.extend(["-v", f"{corpus_dir}:/corpus:ro"])
        for k, v in env_vars.items():
            cmd.extend(["-e", f"{k}={v}"])
        for passthrough in ("QUACK_VOICE_LIVE_CONCURRENCY", "QUACK_VOICE_LIVE_MODEL"):
            if os.environ.get(passthrough):
                cmd.extend(["-e", f"{passthrough}={os.environ[passthrough]}"])
        shared_wake_tp = _locate_wakeword_third_party()
        if shared_wake_tp is not None:
            local_tp = REPO_ROOT / "crates" / "wakeword" / "third_party"
            local_tp.mkdir(parents=True, exist_ok=True)
            cmd.extend(["-v", f"{shared_wake_tp}:/work/crates/wakeword/third_party:ro"])

        wake_bench_cache = Path(
            os.environ.get("QUACK_WAKE_BENCH_DIR") or (Path.home() / ".cache" / "quack-wake-bench")
        )
        wake_pack_dir = Path(
            os.environ.get("QUACK_WAKE_PACK_DIR") or (Path.home() / ".cache" / "quack-wake-pack")
        )
        resolved_wake_pack: Path | None = None
        if (wake_pack_dir / "tiny-encoder.int8.onnx").is_file():
            resolved_wake_pack = wake_pack_dir.resolve()
        elif not os.environ.get("QUACK_WAKE_PACK_DIR") and (REPO_ROOT / "out" / "whisper-wake" / "tiny-encoder.int8.onnx").is_file():
            resolved_wake_pack = (REPO_ROOT / "out" / "whisper-wake").resolve()
        elif (wake_bench_cache / "models" / "whisper-tiny" / "tiny-encoder.int8.onnx").is_file():
            (wake_pack_dir / "presets").mkdir(parents=True, exist_ok=True)
            shutil.copy2(
                wake_bench_cache / "models" / "whisper-tiny" / "tiny-encoder.int8.onnx",
                wake_pack_dir / "tiny-encoder.int8.onnx",
            )
            resolved_wake_pack = wake_pack_dir.resolve()
        if resolved_wake_pack is not None:
            cmd.extend(["-v", f"{resolved_wake_pack}:/wake-pack:ro"])

        ort_lib_dir = Path(
            os.environ.get("QUACK_ORT_LIB_DIR")
            or (
                wake_bench_cache
                / "ort-1.28.2"
                / "onnxruntime-linux-aarch64-glibc2_17-Release-1.28.2"
                / "lib"
            )
        )
        if not os.environ.get("QUACK_ORT_LIB_DIR") and not (ort_lib_dir / "libonnxruntime.so").is_file():
            speaker_ort_dir = Path.home() / ".cache" / "quack-speaker" / "lib"
            if (speaker_ort_dir / "libonnxruntime.so").is_file():
                ort_lib_dir = speaker_ort_dir
        if (ort_lib_dir / "libonnxruntime.so").is_file():
            cmd.extend(["-v", f"{ort_lib_dir.resolve()}:/ort-lib:ro"])

        inner_env = (
            (
                'source /work/tools/lib/container-runtime.sh && '
                'quack_ensure_apple_target_headroom debug; '
                if rt == "container"
                else ""
            )
            + 'if [[ "${QUACK_NO_SCCACHE:-0}" != 1 ]] && command -v sccache >/dev/null; then export RUSTC_WRAPPER=sccache; fi; '
            'if [[ -d /ort-lib ]]; then export LD_LIBRARY_PATH="/ort-lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"; '
            '[[ -f /ort-lib/libonnxruntime.so ]] && export QUACK_ORT_LIB=/ort-lib/libonnxruntime.so; fi; '
            'if [[ -f /wake-pack/tiny-encoder.int8.onnx ]]; then export QUACK_WHISPER_WAKE_PACK=/wake-pack; '
            'export QUACK_WHISPER_WAKE_DIR=/wake-pack; fi; '
            'if command -v mold >/dev/null; then export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-C link-arg=-fuse-ld=mold"; '
            'elif command -v ld.lld >/dev/null; then export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-C link-arg=-fuse-ld=lld"; fi; '
        )
        cmd.extend(
            [
                builder_image,
                "bash",
                "-c",
                f"{inner_env}{' '.join(shlex.quote(a) for a in cargo_args)}{cleanup_cmd}",
            ]
        )
        lock_fd = None
        try:
            if lock_path is not None:
                try:
                    import fcntl

                    lock_path.parent.mkdir(parents=True, exist_ok=True)
                    lock_fd = os.open(str(lock_path), os.O_CREAT | os.O_RDWR, 0o600)
                    fcntl.flock(lock_fd, fcntl.LOCK_EX)
                except OSError as exc:
                    if lock_fd is not None:
                        os.close(lock_fd)
                        lock_fd = None
                    return (
                        subprocess.CompletedProcess(
                            args=cmd,
                            returncode=1,
                            stdout="",
                            stderr=f"container cargo lock failed ({lock_path}): {exc}",
                        ),
                        None,
                    )
            res = subprocess.run(
                cmd,
                cwd=REPO_ROOT,
                capture_output=True,
                text=True,
                check=False,
            )
            return res, None
        finally:
            if lock_fd is not None:
                os.close(lock_fd)
    finally:
        if tmp_env_path is not None:
            try:
                tmp_env_path.unlink(missing_ok=True)
            except OSError:
                pass
        if tmp_target_dir is not None:
            shutil.rmtree(tmp_target_dir, ignore_errors=True)


def _fmt_percentile_summary(summary: object) -> str:
    if not isinstance(summary, dict):
        return "n=0"
    cnt = int(summary.get("count", 0))
    p50 = summary.get("p50_ms")
    p95 = summary.get("p95_ms")
    mx = summary.get("max_ms")
    if cnt == 0 or p50 is None or p95 is None:
        return f"n={cnt}"
    mx_s = f"{float(mx):.1f}" if mx is not None else "n/a"
    return f"p50={float(p50):.1f}/p95={float(p95):.1f}/max={mx_s}ms (n={cnt})"


OFFLINE_DUPLEX_SCENARIOS = {
    "mid_sentence_barge_in_and_followup",
    "rapid_double_barge_in_epoch_fencing",
    "short_transient_under_200ms_false_interruption_retract",
    "web_search_grounding_and_multilingual_switch",
}
OFFLINE_DUPLEX_COUNTS = {
    "wake_to_connect_ms": 4, "eos_to_first_tool_ms": 1, "eos_to_first_audio_ms": 1,
    "barge_in_cutoff_ms": 3, "false_interrupt_retract_ms": 1, "overlap_ms": 4,
}
OFFLINE_INTERRUPTIONS = 78  # Every echo phase from 22 to 60, in a quiet room and over kitchen noise.
# First interrupting word to silence, and how often the person is talked over. Repeated runs of the household's
# build give a [best, worst] range. The worst caps a canary, on the average as well, because one stop of 81 decides
# the 95th percentile. It never moves this finish line.
INTERRUPTION_DONE = {"p95_ms": 280.0, "missed": 0}
HOUSEHOLD_DONE = {key: [limit, limit] for key, limit in INTERRUPTION_DONE.items()}


def _complete_offline_duplex(sc: dict) -> bool:
    """Match the scenarios and sample counts actually emitted by the offline Rust harness."""
    try:
        scenarios = sc["scenarios"]
        if (sc["suite"] != "quack-duplex-scorecard" or sc["schema_version"] != 1 or sc["mode"] != "offline"
                or sc["gates_passed"] is not True or sc["failed_gates"] != []
                or len(scenarios) != len(OFFLINE_DUPLEX_SCENARIOS)
                or {s["name"] for s in scenarios} != OFFLINE_DUPLEX_SCENARIOS
                or any(s["passed"] is not True for s in scenarios)
                or any(type(row[k]) is not int or row[k] for row in [sc, *scenarios]
                       for k in ("self_barge_in_count", "hw_nonzero_samples"))
                or any(s["overlap_ms"] != 0 for s in scenarios)):
            return False
        sweep, _real = sweeps = sc["interruption_sweep"], sc["measured_room_sweep"]
        if ([s["attempted"] for s in sweeps] != [OFFLINE_INTERRUPTIONS, OFFLINE_INTERRUPTIONS // 2]
                or any(s["missed"] != len(s["missed_at"]) for s in sweeps)
                or sc["barge_in_cutoff_ms"]["count"] != 3 + sweep["attempted"] - sweep["missed"]):
            return False
        for key, minimum in OFFLINE_DUPLEX_COUNTS.items():
            metric = sc[key]
            samples = metric["samples_ms"]
            if (type(metric["count"]) is not int or not minimum <= metric["count"] == len(samples)
                    or not all(type(n) in (int, float) and math.isfinite(n) and n >= 0 for n in samples)
                    or samples != sorted(samples)):
                return False
            for label, p in (("p50_ms", .5), ("p95_ms", .95), ("max_ms", 1)):
                pos = (len(samples) - 1) * p
                lo, hi = math.floor(pos), math.ceil(pos)
                actual = samples[lo] + (samples[hi] - samples[lo]) * (pos - lo)
                if type(metric[label]) not in (int, float) or not math.isclose(actual, metric[label]):
                    return False
        return True
    except (TypeError, KeyError, OverflowError):
        return False


def _parse_duplex_scorecard_gate(
    gate_id: str,
    scorecard_path: Path,
    *,
    run_rc: int,
    duration_ms: float,
    run_tail: str,
    repro_cmd: str,
    household: dict[str, list[float]] = HOUSEHOLD_DONE,
) -> GateResult:
    if not scorecard_path.is_file():
        return GateResult(
            id=gate_id,
            status="fail",
            duration_ms=duration_ms,
            details=f"rc={run_rc}: missing duplex-scorecard.json at {scorecard_path} ({run_tail})",
            repro_cmd=repro_cmd,
        )
    try:
        sc = _materialize_json_tree(_loads_strict_json(scorecard_path.read_text(encoding="utf-8")))
        if gate_id == "voice-duplex-scorecard" and not _complete_offline_duplex(sc):
            raise ValueError("failed or incomplete offline scenarios or measurements")
    except (OSError, ValueError, RecursionError) as exc:
        return GateResult(
            id=gate_id,
            status="fail",
            duration_ms=duration_ms,
            details=f"invalid duplex-scorecard.json at {scorecard_path}: {exc}",
            repro_cmd=repro_cmd,
            artifacts=[str(scorecard_path)],
        )

    mode = str(sc.get("mode") or "unknown")
    hw_nonzero = int(sc.get("hw_nonzero_samples", -1))
    self_barge = int(sc.get("self_barge_in_count", -1))
    gates_passed = bool(sc.get("gates_passed"))
    failed_gates = list(sc.get("failed_gates") or [])
    scenarios = list(sc.get("scenarios") or [])

    metric_fields = (
        "wake_to_connect_ms",
        "eos_to_first_tool_ms",
        "eos_to_first_audio_ms",
        "barge_in_cutoff_ms",
        "barge_in_local_flush_ms",
        "false_interrupt_retract_ms",
        "overlap_ms",
    )
    subchecks: list[dict] = []
    for field_name in metric_fields:
        val = sc.get(field_name)
        if isinstance(val, dict):
            subchecks.append(
                {
                    "id": f"metric:{field_name}",
                    "status": "pass" if val.get("count", 0) > 0 else "skip",
                    "details": _fmt_percentile_summary(val),
                    "p50_ms": val.get("p50_ms"),
                    "p95_ms": val.get("p95_ms"),
                    "max_ms": val.get("max_ms"),
                    "count": val.get("count", 0),
                }
            )

    audio_p50 = (sc.get("eos_to_first_audio_ms") or {}).get("p50_ms")
    audio_p95 = (sc.get("eos_to_first_audio_ms") or {}).get("p95_ms")
    if mode == "live":
        # Live suite includes a live grounded `web_search` HTTPS round-trip (~3-4.3 s) in n~17
        # turns (so p95 lands on that outlier); enforce <= 2200 ms median AND <= 4500 ms p95.
        audio_ok = (
            type(audio_p50) in (int, float)
            and 0 <= audio_p50 <= 2200
            and type(audio_p95) in (int, float)
            and 0 <= audio_p95 <= 4500
        )
        audio_details = f"p50={audio_p50} ms (<=2200 ms), p95={audio_p95} ms (<=4500 ms)"
    else:
        audio_ok = type(audio_p95) in (int, float) and 0 <= audio_p95 <= 2200
        audio_details = f"p95={audio_p95} ms, ceiling=2200 ms (scripted provider: appliance overhead only)"
    subchecks.append({"id": "invariant:eos-to-first-audio-p95", "status": "pass" if audio_ok else "fail",
                      "details": audio_details})
    cutoff, local_flush, retract, overlap = (sc.get(key) or {} for key in (
        "barge_in_cutoff_ms", "barge_in_local_flush_ms", "false_interrupt_retract_ms", "overlap_ms"))
    barge_p95, flush_p95, retract_p95 = (metric.get("p95_ms") for metric in (cutoff, local_flush, retract))
    overlap_max = overlap.get("max_ms")

    shortfalls, fixed = [], []
    if mode == "offline":
        found = {"p95_ms": float(barge_p95), "missed": sc["interruption_sweep"]["missed"]}
        real = sc["measured_room_sweep"]  # The display's own acoustics. One run varies by about two misses.
        average, usual = sum(cutoff["samples_ms"]) / len(cutoff["samples_ms"]), max(household.get("mean_ms", [math.inf]))
        cutoff_ok = (average <= usual + 10 and all(found[key] <= max(*household[key], done) for key, done in INTERRUPTION_DONE.items())
                     and real["missed"] <= max(household.get("measured_missed", [0])) + 2)
        # Two 20 ms frames beyond the best run, or fewer misses than any run.
        if cutoff_ok and (found["p95_ms"] <= min(household["p95_ms"]) - 40 or found["missed"] < min(household["missed"])):
            fixed.append("interruptions")
        shortfalls = [text for wrong, text in (
            (found["p95_ms"] > INTERRUPTION_DONE["p95_ms"], f"interruption p95 {found['p95_ms']:.0f} ms (target {INTERRUPTION_DONE['p95_ms']:.0f} ms)"),
            (average > usual + 10, f"interruption average {average:.0f} ms (the household's build: {usual:.0f} ms)"),
            (found["missed"], f"{found['missed']} of {OFFLINE_INTERRUPTIONS} interruptions talked over"),
            (real["missed"], f"{real['missed']} of {real['attempted']} missed over kitchen noise in the display's own acoustics")) if wrong]
    else:
        cutoff_ok = any(p95 is not None and float(p95) <= 250.0 for p95 in (flush_p95, barge_p95))
    retract_ok = retract_p95 is not None and float(retract_p95) <= 200.0
    overlap_ok = overlap_max is not None and float(overlap_max) == 0.0
    all_scenarios_ok = bool(scenarios) and all(bool(s.get("passed")) for s in scenarios)

    subchecks.extend(
        [
            {
                "id": "invariant:zero-db-silence",
                "status": "pass" if hw_nonzero == 0 else "fail",
                "details": f"hw_nonzero_samples={hw_nonzero}",
            },
            {
                "id": "invariant:interruptions",
                "status": "fail" if not cutoff_ok else "known" if shortfalls else "pass",
                "details": f"cutoff={_fmt_percentile_summary(cutoff)}, local_flush={_fmt_percentile_summary(local_flush)}, "
                           f"missed={(sc.get('interruption_sweep') or {}).get('missed_at', 'n/a')}",
            },
            {
                "id": "invariant:false-interrupt-retract-under-200ms",
                "status": "pass" if retract_ok else "fail",
                "details": _fmt_percentile_summary(retract),
            },
            {
                "id": "invariant:zero-overlap-and-self-barge-in",
                "status": "pass" if overlap_ok and self_barge == 0 else "fail",
                "details": f"overlap={_fmt_percentile_summary(overlap)}, self_barge_in_count={self_barge}",
            },
        ]
    )
    for s in scenarios:
        s_name = str(s.get("name") or "unnamed")
        s_ok = bool(s.get("passed"))
        subchecks.append(
            {
                "id": f"scenario:{s_name}",
                "status": "pass" if s_ok else "fail",
                "details": str(s.get("details") or ("pass" if s_ok else "fail")),
            }
        )

    passed = (
        run_rc == 0
        and gates_passed
        and audio_ok
        and not failed_gates
        and hw_nonzero == 0
        and self_barge == 0
        and cutoff_ok
        and retract_ok
        and overlap_ok
        and all_scenarios_ok
    )
    scen_pass = sum(1 for s in scenarios if s.get("passed"))
    summary_parts = [
        f"mode={mode}",
        f"hw_nonzero={hw_nonzero}",
        f"barge_cutoff({_fmt_percentile_summary(cutoff)})",
        f"retract({_fmt_percentile_summary(retract)})",
        f"eos_audio({_fmt_percentile_summary(sc.get('eos_to_first_audio_ms'))})",
        f"scenarios={scen_pass}/{len(scenarios)}",
    ]
    if failed_gates:
        summary_parts.append(f"failed_gates={failed_gates}")
    details = ", ".join(summary_parts)
    if not passed and run_rc != 0:
        details = f"rc={run_rc}: {details} ({run_tail})"
    return GateResult(
        id=gate_id,
        status="fail" if not passed else "known" if shortfalls else "pass",
        duration_ms=duration_ms,
        details=details,
        repro_cmd=repro_cmd,
        artifacts=[str(scorecard_path)],
        subchecks=subchecks,
        shortfalls=shortfalls,
        fixed=fixed,
    )


def run_voice_duplex_scorecard_gate(require_runnable: bool = False, *, known: Collection[str] = (),
                                    household: dict[str, list[float]] = HOUSEHOLD_DONE) -> GateResult:
    """Run offline duplex scorecard harness and ingest duplex-scorecard.json."""
    t0 = time.perf_counter()
    unavailable_status = "fail" if require_runnable else "skip"
    raw_out = os.environ.get("QUACK_DUPLEX_SCORECARD_OUT", "").strip()
    if raw_out:
        candidate = Path(raw_out).resolve()
        scorecard_path = candidate if candidate.suffix == ".json" else candidate / "duplex-scorecard.json"
    else:
        scorecard_path = (DEFAULT_VOICE_OFFLINE_OUT / "duplex-scorecard.json").resolve()
    scorecard_path.parent.mkdir(parents=True, exist_ok=True)
    if scorecard_path.exists():
        scorecard_path.unlink()

    cargo_args = [
        "cargo",
        "test",
        "--locked",
        "-p",
        "quack",
        "--test",
        "quack_voice_closed_loop_eval",
        "--test",
        "quack_voice_multiturn_e2e",
        "--no-default-features",
        "--features",
        "fbdev,gpu,qa,webrtc-system",
        "--no-fail-fast",  # A known failure in the first binary must not hide the second.
        "--",
        "--test-threads=1",
        "--nocapture",
    ]
    container_out = f"/duplex-out/{scorecard_path.name}"
    host_out = str(scorecard_path)
    res, unavailable_reason = _run_quack_cargo(
        cargo_args,
        extra_env={
            "QUACK_DUPLEX_SCORECARD_OUT": host_out if _use_host_cargo() else container_out,
        },
        out_mount=(scorecard_path.parent, "/duplex-out"),
    )
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    if res is None:
        return GateResult(
            id="voice-duplex-scorecard",
            status=unavailable_status,
            duration_ms=elapsed_ms,
            details=unavailable_reason or "builder runtime unavailable",
            repro_cmd=DUPLEX_SCORECARD_REPRO,
        )

    combined = (res.stdout or "") + ("\n" + res.stderr if res.stderr else "")
    explained, red, fixed = _known_failures(combined, known)
    gate = _parse_duplex_scorecard_gate(
        "voice-duplex-scorecard",
        scorecard_path,
        run_rc=0 if explained and red else res.returncode,
        duration_ms=elapsed_ms,
        run_tail=_tail_line(combined, f"exit {res.returncode}"),
        repro_cmd=DUPLEX_SCORECARD_REPRO,
        household=household,
    )
    if red and gate.status == "pass":
        gate.status = "known"
    gate.shortfalls, gate.fixed = red + gate.shortfalls, fixed + gate.fixed
    if red:
        gate.details += f", known_failures={len(red)}"
    return gate


def _parse_spatial_scorecard_gate(
    gate_id: str,
    scorecard_path: Path,
    *,
    run_rc: int,
    duration_ms: float,
    run_tail: str,
    repro_cmd: str,
) -> GateResult:
    if not scorecard_path.is_file():
        return GateResult(
            id=gate_id,
            status="fail",
            duration_ms=duration_ms,
            details=f"rc={run_rc}: missing spatial-scorecard.json at {scorecard_path} ({run_tail})",
            repro_cmd=repro_cmd,
        )
    def _strict_json_float(raw: str) -> float:
        val = float(raw)
        if not math.isfinite(val):
            raise ValueError(f"non-finite float in scorecard JSON: {raw}")
        return val

    def _reject_json_constant(raw: str) -> None:
        raise ValueError(f"non-finite JSON constant in scorecard: {raw}")

    try:
        sc = json.loads(
            scorecard_path.read_text(encoding="utf-8"),
            parse_float=_strict_json_float,
            parse_constant=_reject_json_constant,
        )
    except (OSError, UnicodeDecodeError, ValueError, RecursionError) as exc:
        return GateResult(
            id=gate_id,
            status="fail",
            duration_ms=duration_ms,
            details=f"invalid spatial-scorecard.json at {scorecard_path}: {exc}",
            repro_cmd=repro_cmd,
            artifacts=[str(scorecard_path)],
        )

    if not isinstance(sc, dict):
        return GateResult(
            id=gate_id,
            status="fail",
            duration_ms=duration_ms,
            details=f"invalid spatial-scorecard.json root type at {scorecard_path}: expected object",
            repro_cmd=repro_cmd,
            artifacts=[str(scorecard_path)],
        )

    def _req_bool(obj: dict, key: str) -> tuple[bool, bool]:
        val = obj.get(key)
        return (val, True) if type(val) is bool else (False, False)

    def _req_int(obj: dict, key: str) -> tuple[int, bool]:
        val = obj.get(key)
        return (val, True) if type(val) is int else (-1, False)

    def _req_float(obj: dict, key: str) -> tuple[float, bool]:
        val = obj.get(key)
        if type(val) not in (int, float):
            return (-1.0, False)
        try:
            num = float(val)
        except (OverflowError, ValueError):
            return (-1.0, False)
        if not math.isfinite(num):
            return (-1.0, False)
        return (num, True)

    schema_ver, schema_type_ok = _req_int(sc, "schema_version")
    schema_ok = schema_type_ok and schema_ver == 1
    suite_val = sc.get("suite")
    suite_ok = type(suite_val) is str and suite_val == "quack-spatial-scorecard"

    hw_nonzero, hw_type_ok = _req_int(sc, "hw_nonzero_samples")
    webrtc_enabled, webrtc_type_ok = _req_bool(sc, "webrtc_enabled")
    gates_passed, gates_passed_type_ok = _req_bool(sc, "gates_passed")
    raw_failed = sc.get("failed_gates")
    failed_list_ok = isinstance(raw_failed, list) and all(isinstance(x, str) for x in raw_failed)
    failed_gates = list(raw_failed) if isinstance(raw_failed, list) else ["<invalid-failed_gates>"]
    latency_samples, ls_type_ok = _req_int(sc, "latency_samples")
    latency_ms, lm_type_ok = _req_float(sc, "latency_ms")
    cpu_ms_per_sec, cpu_type_ok = _req_float(sc, "cpu_ms_per_sec")
    idle_aec_ok, idle_type_ok = _req_bool(sc, "idle_aec_cpu_bypass_ok")
    raw_entries = sc.get("gates")
    entries_list_ok = isinstance(raw_entries, list)
    entries = list(raw_entries) if entries_list_ok else []

    expected_gate_ids = {
        "gate1_clean_and_off_axis",
        "gate2_directional_hood_mvdr_and_rollback",
        "gate3_reverberant_tiled_kitchen_cdr",
        "gate4_barge_in_aec3_first_vs_das",
        "gate4b_full_duplex_walking_triple_threat", "gate4b_measured_htf_triple_threat_separated_azimuth",
        "gate5_fault_failover_and_polarity",
        "gate6_latency_chunk_invariance_and_cpu",
    }
    valid_entry_dicts = (
        entries_list_ok
        and all(
            isinstance(e, dict)
            and isinstance(e.get("id"), str)
            and bool(e.get("id"))
            and type(e.get("passed")) is bool
            and isinstance(e.get("details"), str)
            and bool(e.get("details").strip())
            and isinstance(e.get("metrics"), dict)
            for e in entries
        )
    )
    observed_list = [e["id"] for e in entries if isinstance(e, dict) and isinstance(e.get("id"), str)]
    observed_ids = set(observed_list)
    missing_ids = sorted(expected_gate_ids - observed_ids)
    extra_ids = sorted(observed_ids - expected_gate_ids)
    has_duplicates = len(observed_list) != len(observed_ids)

    entry_by_id = {
        e["id"]: e
        for e in entries
        if isinstance(e, dict) and isinstance(e.get("id"), str)
    }
    g6 = entry_by_id.get("gate6_latency_chunk_invariance_and_cpu")
    g6m = g6.get("metrics") if isinstance(g6, dict) and isinstance(g6.get("metrics"), dict) else {}
    g6_meas, g6_meas_ok = _req_int(g6m, "measured_impulse_latency_samples")
    g6_ls, g6_ls_ok = _req_int(g6m, "latency_samples")
    g6_lm, g6_lm_ok = _req_float(g6m, "latency_ms")
    g6_chunk, g6_chunk_ok = _req_bool(g6m, "chunk_invariant_ok")
    g6_metrics_ok = (
        g6_meas_ok
        and g6_meas == 256
        and g6_ls_ok
        and g6_ls == 256
        and g6_lm_ok
        and abs(g6_lm - 16.0) <= 1e-3
        and g6_chunk_ok
        and g6_chunk is True
    )

    g4 = entry_by_id.get("gate4_barge_in_aec3_first_vs_das")
    g4m = g4.get("metrics") if isinstance(g4, dict) and isinstance(g4.get("metrics"), dict) else {}
    g4_idle, g4_idle_ok = _req_bool(g4m, "idle_aec_cpu_bypass_ok")
    g4_metrics_ok = g4_idle_ok and g4_idle is True

    latency_ok = (
        ls_type_ok
        and lm_type_ok
        and latency_samples == 256
        and abs(latency_ms - 16.0) <= 1e-3
        and g6_metrics_ok
    )
    cpu_ok = cpu_type_ok and 0.0 <= cpu_ms_per_sec < 500.0
    all_entries_ok = (
        valid_entry_dicts
        and len(entries) == len(expected_gate_ids)
        and not has_duplicates
        and not missing_ids
        and not extra_ids
        and all(e["passed"] is True for e in entries)
    )

    subchecks: list[dict] = [
        {
            "id": "invariant:schema-version-and-suite",
            "status": "pass" if (schema_ok and suite_ok) else "fail",
            "details": f"schema_version={sc.get('schema_version')!r}, suite={sc.get('suite')!r}",
        },
        {
            "id": "invariant:zero-db-silence",
            "status": "pass" if (hw_type_ok and hw_nonzero == 0) else "fail",
            "details": f"hw_nonzero_samples={sc.get('hw_nonzero_samples')!r}",
        },
        {
            "id": "invariant:webrtc-aec3-enabled",
            "status": "pass"
            if (webrtc_type_ok and idle_type_ok and webrtc_enabled and idle_aec_ok and g4_metrics_ok)
            else "fail",
            "details": f"webrtc_enabled={sc.get('webrtc_enabled')!r}, idle_aec_cpu_bypass_ok={sc.get('idle_aec_cpu_bypass_ok')!r}, g4_idle={g4m.get('idle_aec_cpu_bypass_ok')!r}",
        },
        {
            "id": "invariant:latency-16ms-exact",
            "status": "pass" if latency_ok else "fail",
            "details": f"latency_samples={sc.get('latency_samples')!r}, latency_ms={sc.get('latency_ms')!r}, g6_measured={g6m.get('measured_impulse_latency_samples')!r} (exact 256 / 16.0 ms +-1e-3)",
        },
        {
            "id": "invariant:steady-state-cpu-budget",
            "status": "pass" if cpu_ok else "fail",
            "details": f"cpu_ms_per_sec={sc.get('cpu_ms_per_sec')!r} ms (<500.0 ms debug budget)",
        },
    ]
    for e in entries:
        if not isinstance(e, dict):
            continue
        e_id = str(e.get("id") or "unnamed")
        e_ok = e.get("passed") is True
        subchecks.append(
            {
                "id": f"spatial:{e_id}",
                "status": "pass" if e_ok else "fail",
                "details": str(e.get("details") or ("pass" if e_ok else "fail")),
                "metrics": e.get("metrics"),
            }
        )
    if missing_ids or extra_ids or has_duplicates or not valid_entry_dicts:
        subchecks.append(
            {
                "id": "invariant:all-7-gates-present",
                "status": "fail",
                "details": (
                    f"entries={len(entries)}/{len(expected_gate_ids)}, "
                    f"missing={missing_ids}, extra={extra_ids}, duplicates={has_duplicates}, valid={valid_entry_dicts}"
                ),
            }
        )

    passed = (
        run_rc == 0
        and schema_ok
        and suite_ok
        and gates_passed_type_ok
        and gates_passed
        and failed_list_ok
        and not failed_gates
        and hw_type_ok
        and hw_nonzero == 0
        and webrtc_type_ok
        and webrtc_enabled
        and idle_type_ok
        and idle_aec_ok
        and g4_metrics_ok
        and latency_ok
        and cpu_ok
        and all_entries_ok
    )
    gate_pass_count = sum(1 for e in entries if isinstance(e, dict) and e.get("passed") is True)
    summary_parts = [
        f"hw_nonzero={hw_nonzero}",
        f"latency={latency_samples}samp/{latency_ms:.1f}ms",
        f"cpu={cpu_ms_per_sec:.2f}ms/s",
        f"aec_idle_0pct={idle_aec_ok}",
        f"gates={gate_pass_count}/{len(expected_gate_ids)}",
    ]
    if failed_gates:
        summary_parts.append(f"failed_gates={failed_gates}")
    if missing_ids:
        summary_parts.append(f"missing={missing_ids}")
    if extra_ids:
        summary_parts.append(f"extra={extra_ids}")
    if has_duplicates:
        summary_parts.append("duplicate_gate_ids=True")
    details = ", ".join(summary_parts)
    if not passed and run_rc != 0:
        details = f"rc={run_rc}: {details} ({run_tail})"
    return GateResult(
        id=gate_id,
        status="pass" if passed else "fail",
        duration_ms=duration_ms,
        details=details,
        repro_cmd=repro_cmd,
        artifacts=[str(scorecard_path)],
        subchecks=subchecks,
    )


def run_spatial_scorecard_gate(
    require_runnable: bool = False,
    out_dir_override: str | None = None,
) -> GateResult:
    """Run deterministic 0 dB Wave 2 dual-mic spatial scorecard harness and ingest spatial-scorecard.json."""
    t0 = time.perf_counter()
    unavailable_status = "fail" if require_runnable else "skip"
    raw_out = (out_dir_override or os.environ.get("QUACK_SPATIAL_SCORECARD_OUT") or "").strip()
    if raw_out:
        candidate = Path(raw_out).resolve()
        scorecard_path = candidate if candidate.suffix == ".json" else candidate / "spatial-scorecard.json"
    else:
        scorecard_path = (DEFAULT_VOICE_OFFLINE_OUT / "spatial-scorecard.json").resolve()
    scorecard_path.parent.mkdir(parents=True, exist_ok=True)
    run_path = scorecard_path.parent / f".spatial-scorecard.{os.getpid()}.{uuid.uuid4().hex}.json"

    cargo_args = [
        "cargo",
        "test",
        "--locked",
        "-p",
        "audio",
        "--features",
        "webrtc-system",
        "--test",
        "spatial_eval_scorecard",
        "--",
        "--nocapture",
    ]
    container_out = f"/spatial-out/{run_path.name}"
    host_out = str(run_path)
    try:
        res, unavailable_reason = _run_quack_cargo(
            cargo_args,
            extra_env={
                "QUACK_SPATIAL_SCORECARD_OUT": host_out if _use_host_cargo() else container_out,
            },
            out_mount=(scorecard_path.parent, "/spatial-out"),
        )
        elapsed_ms = (time.perf_counter() - t0) * 1000.0
        if res is None:
            return GateResult(
                id="spatial-acoustic-scorecard",
                status=unavailable_status,
                duration_ms=elapsed_ms,
                details=unavailable_reason or "builder runtime unavailable",
                repro_cmd=SPATIAL_SCORECARD_REPRO,
            )

        combined = (res.stdout or "") + ("\n" + res.stderr if res.stderr else "")
        parsed = _parse_spatial_scorecard_gate(
            "spatial-acoustic-scorecard",
            run_path,
            run_rc=res.returncode,
            duration_ms=elapsed_ms,
            run_tail=_tail_line(combined, f"exit {res.returncode}"),
            repro_cmd=SPATIAL_SCORECARD_REPRO,
        )
        if run_path.is_file():
            os.replace(run_path, scorecard_path)
            parsed.artifacts = [str(scorecard_path)]
        else:
            parsed.artifacts = []
        return parsed
    finally:
        try:
            run_path.unlink(missing_ok=True)
        except OSError:
            pass


MEDIA_TEST_TARGETS: tuple[str, ...] = (
    "quack_media_playback_e2e",
    "quack_media_e2e",
    "quack_media_arbitration_eval",
    "media_quick_phrase_snr",
    "quack_media_ui_qa",
)
_MEDIA_PREBUFFER_MARKER = "__QUACK_MEDIA_PREBUFFER_OK__"
_CARGO_RUNNING_TEST_RE = re.compile(r"^\s*Running\s+(?:.*?/)?([A-Za-z0-9_]+)\.rs\b")
_CARGO_TEST_RESULT_RE = re.compile(
    r"^test result:\s+(ok|FAILED)\.\s+(\d+)\s+passed;\s+(\d+)\s+failed;\s+"
    r"(\d+)\s+ignored;\s+(\d+)\s+measured;\s+(\d+)\s+filtered out\b"
)
_CARGO_TEST_PASS_LINE_RE = re.compile(r"^test\s+([A-Za-z0-9_:]+)\s+\.\.\.\s+ok\s*$")


def _build_media_gate_script(*, bin_path: str, src_path: str) -> str:
    q_bin = shlex.quote(bin_path)
    q_src = shlex.quote(src_path)
    q_dir = shlex.quote(str(Path(bin_path).parent))
    target_flags = " ".join(f"--test {t}" for t in MEDIA_TEST_TARGETS)
    return (
        "set -euo pipefail\n"
        "unset QUACK_ALLOW_SPEAKER_AUDIO\n"
        "export QUACK_0DB_QA=1\n"
        f"mkdir -p {q_dir}\n"
        f"cc -O2 -Wall -Wextra -Werror -DQUACK_VIDEO_PLAYER_TEST -o {q_bin} {q_src} "
        "-lmpv -lgbm -lEGL -lGLESv2 -ldrm -lpthread -lm\n"
        f"prebuf_out=$({q_bin} --test-audio-prebuffer </dev/null 2>&1)\n"
        'if [[ "$prebuf_out" == *\'"event":"ready"\'* ]]; then '
        'echo "quack-video-player --test-audio-prebuffer did not run C test harness" >&2; exit 1; fi\n'
        f"echo {_MEDIA_PREBUFFER_MARKER}\n"
        f"QUACK_0DB_QA=1 QUACK_VIDEO_PLAYER_BIN={q_bin} "
        'cargo test --locked --no-fail-fast -j "${CARGO_BUILD_JOBS:-1}" -p quack '
        f"{target_flags} "
        "--no-default-features --features fbdev,gpu,qa,webrtc-system -- --nocapture\n"
    )


def _parse_media_gate_output(output: str, returncode: int) -> tuple[bool, str, list[dict]]:
    lines = output.splitlines()
    prebuffer_ok = any(line.strip() == _MEDIA_PREBUFFER_MARKER for line in lines)

    current_target: str | None = None
    parsed_targets: dict[str, dict] = {}
    for raw_line in lines:
        m_run = _CARGO_RUNNING_TEST_RE.match(raw_line)
        if m_run and m_run.group(1) in MEDIA_TEST_TARGETS:
            current_target = m_run.group(1)
            continue
        if current_target is not None:
            stripped = raw_line.strip()
            m_res = _CARGO_TEST_RESULT_RE.match(stripped)
            if m_res:
                parsed_targets[current_target] = {
                    "outcome": m_res.group(1),
                    "passed": int(m_res.group(2)),
                    "failed": int(m_res.group(3)),
                    "ignored": int(m_res.group(4)),
                    "measured": int(m_res.group(5)),
                    "filtered": int(m_res.group(6)),
                    "line": stripped,
                }
                current_target = None

    tail = _tail_line(output, f"exit {returncode}")
    subchecks: list[dict] = [
        {
            "id": "quack-video-player-prebuffer",
            "status": "pass" if prebuffer_ok else "fail",
            "details": (
                "compiled quack-video-player.c (-Wall -Wextra -Werror) and passed --test-audio-prebuffer"
                if prebuffer_ok
                else f"quack-video-player compile or --test-audio-prebuffer failed ({tail})"
            ),
        }
    ]
    summary_parts = [f"prebuffer={'ok' if prebuffer_ok else 'fail'}"]
    for target in MEDIA_TEST_TARGETS:
        res = parsed_targets.get(target)
        if res is None:
            subchecks.append(
                {
                    "id": f"cargo-test:{target}",
                    "status": "fail",
                    "details": "missing test result (did not execute or aborted before summary)",
                }
            )
            summary_parts.append(f"{target}=missing")
            continue
        ok = (
            res["outcome"] == "ok"
            and res["passed"] > 0
            and res["failed"] == 0
            and res["ignored"] == 0
            and res["filtered"] == 0
        )
        subchecks.append(
            {
                "id": f"cargo-test:{target}",
                "status": "pass" if ok else "fail",
                "details": res["line"],
                "passed": res["passed"],
                "failed": res["failed"],
                "ignored": res["ignored"],
            }
        )
        summary_parts.append(
            f"{target}={res['passed']} passed/{res['failed']} failed/{res['ignored']} ignored"
        )

    passed = returncode == 0 and prebuffer_ok and all(sc["status"] == "pass" for sc in subchecks)
    details = ", ".join(summary_parts)
    if not passed and returncode != 0:
        details = f"rc={returncode}: {details} ({tail})"
    return passed, details, subchecks


def run_media_gate(require_runnable: bool = False) -> GateResult:
    """Run the full 0 dB media eval pyramid (C prebuffer + 3 Rust media suites) strictly silently."""
    t0 = time.perf_counter()
    unavailable_status = "fail" if require_runnable else "skip"
    builder_image = os.environ.get("QUACK_BUILDER_IMAGE") or BUILDER_IMAGE_DEFAULT
    quack_cargo_sh = REPO_ROOT / "tools" / "quack-cargo.sh"

    env = os.environ.copy()
    env.pop("QUACK_ALLOW_SPEAKER_AUDIO", None)
    env["QUACK_0DB_QA"] = "1"

    if _use_host_cargo():
        script = _build_media_gate_script(
            bin_path=str(REPO_ROOT / "target" / "debug" / "quack-video-player"),
            src_path=str(REPO_ROOT / "tools" / "video" / "quack-video-player.c"),
        )
        res = subprocess.run(
            ["bash", "-c", script],
            cwd=REPO_ROOT,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            check=False,
        )
    elif quack_cargo_sh.is_file() and _container_image_present(builder_image):
        script = _build_media_gate_script(
            bin_path="/target/debug/quack-video-player",
            src_path="/work/tools/video/quack-video-player.c",
        )
        res = subprocess.run(
            ["./tools/quack-cargo.sh", "exec", script],
            cwd=REPO_ROOT,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            check=False,
        )
    else:
        return GateResult(
            id="media-playback-e2e",
            status=unavailable_status,
            duration_ms=(time.perf_counter() - t0) * 1000.0,
            details=f"neither Linux host cargo nor container image {builder_image} is available",
            repro_cmd=MEDIA_E2E_REPRO,
            subchecks=[],
        )

    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    combined = (res.stdout or "") + ("\n" + res.stderr if res.stderr else "")
    passed, details, subchecks = _parse_media_gate_output(combined, res.returncode)
    return GateResult(
        id="media-playback-e2e",
        status="pass" if passed else "fail",
        duration_ms=elapsed_ms,
        details=details,
        repro_cmd=MEDIA_E2E_REPRO,
        subchecks=subchecks,
    )


REQUIRED_C1_GATE_IDS: tuple[str, ...] = (
    "c1-language-match",
    "c1-out-of-household-lang",
    "c1-naturalness-mos",
    "c1-timbre-fit",
    "c1-conciseness",
    "c1-groundedness-hallucinations",
    "c1-tool-accuracy",
    "c1-premature-turn-complete",
    "c1-audio-clipping",
    "c1-audio-truncation",
    "c1-ttfa-avg",
)


def _strict_nonneg_int(value: Any, field: str) -> int:
    if isinstance(value, _ExactJsonNumber):
        value = value.value
    if isinstance(value, bool) or not isinstance(value, int) or value < 0:
        raise ValueError(f"expected non-negative int for '{field}'")
    return value


def _strict_nonneg_finite_num(value: Any, field: str) -> float:
    if isinstance(value, _ExactJsonNumber):
        if value.canonical[0] < 0:
            raise ValueError(f"expected finite non-negative number for '{field}'")
        value = value.value
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        raise ValueError(f"expected finite non-negative number for '{field}'")
    num = float(value)
    if not math.isfinite(num) or num < 0:
        raise ValueError(f"expected finite non-negative number for '{field}'")
    return num


def _validate_nonempty_str(value: Any, field: str) -> str:
    if not isinstance(value, str) or not value.strip():
        raise ValueError(f"expected non-empty string for '{field}'")
    return value


def _validate_artifacts(value: Any, field: str) -> list[str]:
    if not isinstance(value, list):
        raise ValueError(f"expected list of strings for '{field}'")
    for idx, item in enumerate(value):
        _validate_nonempty_str(item, f"{field}[{idx}]")
    return value


class _ExactJsonNumber:
    __slots__ = ("canonical", "value")

    def __init__(self, canonical: tuple[int, str, int | str], value: int | float) -> None:
        self.canonical = canonical
        self.value = value


_JSON_WS_RE = re.compile(r"[ \t\n\r]*")
_JSON_NUM_RE = re.compile(r"(-?)(0|[1-9][0-9]*)(?:\.([0-9]+))?(?:[eE]([+-]?[0-9]+))?")
_EXP_INT_LIMIT = 10**100


def _canonical_json_exp(exp_str: str | None, delta: int) -> int | str:
    if exp_str is None:
        return delta
    exp_sign = -1 if exp_str.startswith("-") else 1
    exp_digits = exp_str.lstrip("+-").lstrip("0")
    if not exp_digits:
        return delta
    if len(exp_digits) <= 100:
        val = exp_sign * int(exp_digits) + delta
        return val if abs(val) < _EXP_INT_LIMIT else str(val)
    chars = [int(c) for c in exp_digits]
    carry = delta * exp_sign
    i = len(chars) - 1
    while carry != 0 and i >= 0:
        carry, digit = divmod(chars[i] + carry, 10)
        chars[i] = digit
        i -= 1
    prefix = str(carry) if carry > 0 else ""
    res_digits = f"{prefix}{''.join(str(d) for d in chars)}".lstrip("0") or "0"
    if len(res_digits) <= 100:
        return exp_sign * int(res_digits)
    return f"{'-' if exp_sign < 0 else ''}{res_digits}"


def _parse_exact_json_number(m: re.Match[str]) -> _ExactJsonNumber:
    raw = m.group(0)
    sign_str, int_part, frac_part, exp_str = m.groups()
    is_float = frac_part is not None or exp_str is not None
    if is_float:
        fval = float(raw)
        if not math.isfinite(fval):
            raise ValueError(f"non-finite JSON float {raw!r}")
        value: int | float = fval
    else:
        value = int(raw)
    digits = int_part if frac_part is None else f"{int_part}{frac_part}"
    stripped_l = digits.lstrip("0")
    if not stripped_l:
        canonical: tuple[int, str, int | str] = (0, "0", 0)
    else:
        sig = stripped_l.rstrip("0")
        trailing = len(stripped_l) - len(sig)
        frac_len = len(frac_part) if frac_part is not None else 0
        canonical = (
            -1 if sign_str == "-" else 1,
            sig,
            _canonical_json_exp(exp_str, trailing - frac_len),
        )
    return _ExactJsonNumber(canonical, value)


def _loads_strict_json(text: str) -> Any:
    """Iterative RFC-8259 JSON parser rejecting duplicate keys and non-finite floats
    with zero recursion depth limit and arbitrary-precision number canonicalization."""
    n = len(text)
    pos = 0
    stack: list[list[Any]] = []
    scanstring = json.decoder.scanstring
    while True:
        pos = _JSON_WS_RE.match(text, pos).end()
        if pos >= n:
            raise ValueError("unexpected end of JSON input")
        ch = text[pos]
        if ch == "{":
            pos = _JSON_WS_RE.match(text, pos + 1).end()
            if pos < n and text[pos] == "}":
                pos += 1
                val: Any = {}
            else:
                if pos >= n or text[pos] != '"':
                    raise ValueError(f"expected JSON object string key at index {pos}")
                key, pos = scanstring(text, pos + 1, True)
                pos = _JSON_WS_RE.match(text, pos).end()
                if pos >= n or text[pos] != ":":
                    raise ValueError(f"expected ':' after JSON object key at index {pos}")
                pos += 1
                stack.append(["object", {}, key])
                continue
        elif ch == "[":
            pos = _JSON_WS_RE.match(text, pos + 1).end()
            if pos < n and text[pos] == "]":
                pos += 1
                val = []
            else:
                stack.append(["array", []])
                continue
        elif ch == '"':
            val, pos = scanstring(text, pos + 1, True)
        elif ch == "t":
            if not text.startswith("true", pos):
                raise ValueError(f"invalid JSON token at index {pos}")
            val = True
            pos += 4
        elif ch == "f":
            if not text.startswith("false", pos):
                raise ValueError(f"invalid JSON token at index {pos}")
            val = False
            pos += 5
        elif ch == "n":
            if not text.startswith("null", pos):
                raise ValueError(f"invalid JSON token at index {pos}")
            val = None
            pos += 4
        elif ch == "-" or ("0" <= ch <= "9"):
            m = _JSON_NUM_RE.match(text, pos)
            if m is None:
                raise ValueError(f"invalid JSON number at index {pos}")
            end = m.end()
            if end < n and text[end] not in " \t\n\r,]}":
                raise ValueError(f"invalid JSON number at index {pos}")
            val = _parse_exact_json_number(m)
            pos = end
        else:
            raise ValueError(f"unexpected JSON token at index {pos}")

        while True:
            if not stack:
                pos = _JSON_WS_RE.match(text, pos).end()
                if pos != n:
                    raise ValueError(f"unexpected trailing JSON data at index {pos}")
                return val
            top = stack[-1]
            if top[0] == "array":
                top[1].append(val)
                pos = _JSON_WS_RE.match(text, pos).end()
                if pos >= n:
                    raise ValueError("unterminated JSON array")
                nxt = text[pos]
                if nxt == ",":
                    pos += 1
                    break
                if nxt == "]":
                    pos += 1
                    val = stack.pop()[1]
                    continue
                raise ValueError(f"expected ',' or ']' in JSON array at index {pos}")
            else:
                obj = top[1]
                cur_key = top[2]
                if cur_key in obj:
                    raise ValueError(f"duplicate JSON key {cur_key!r}")
                obj[cur_key] = val
                pos = _JSON_WS_RE.match(text, pos).end()
                if pos >= n:
                    raise ValueError("unterminated JSON object")
                nxt = text[pos]
                if nxt == ",":
                    pos = _JSON_WS_RE.match(text, pos + 1).end()
                    if pos >= n or text[pos] != '"':
                        raise ValueError(f"expected JSON object string key at index {pos}")
                    next_key, pos = scanstring(text, pos + 1, True)
                    if next_key in obj:
                        raise ValueError(f"duplicate JSON key {next_key!r}")
                    pos = _JSON_WS_RE.match(text, pos).end()
                    if pos >= n or text[pos] != ":":
                        raise ValueError(f"expected ':' after JSON object key at index {pos}")
                    pos += 1
                    top[2] = next_key
                    break
                if nxt == "}":
                    pos += 1
                    val = stack.pop()[1]
                    continue
                raise ValueError(f"expected ',' or '}}' in JSON object at index {pos}")


def _materialize_json_tree(root: Any, *, exact_counts: frozenset[str] = frozenset()) -> Any:
    if isinstance(root, _ExactJsonNumber):
        return root.value
    stack: list[Any] = [root]
    while stack:
        node = stack.pop()
        if isinstance(node, list):
            for idx, item in enumerate(node):
                if isinstance(item, _ExactJsonNumber):
                    node[idx] = item.value
                elif isinstance(item, (list, dict)):
                    stack.append(item)
        elif isinstance(node, dict):
            for key, item in node.items():
                if isinstance(item, _ExactJsonNumber):
                    if key in exact_counts:
                        sign, digits, exponent = item.canonical
                        if sign == 0:
                            node[key] = 0
                        elif sign > 0 and isinstance(exponent, int) and 0 <= exponent <= 20 - len(digits):
                            count = int(digits) * 10**exponent
                            node[key] = count if count < 2**64 else None
                        else:
                            node[key] = None
                    else:
                        node[key] = item.value
                elif isinstance(item, (list, dict)):
                    stack.append(item)
    return root


def _load_health_json(text: str) -> dict[str, Any]:
    data = _materialize_json_tree(_loads_strict_json(text), exact_counts=HEALTH_COUNT_FIELDS)
    if not isinstance(data, dict):
        raise ValueError("expected a health or trial JSON object")
    return data


def _format_json_scalar(val: Any) -> str:
    if val is None:
        return "null"
    if isinstance(val, bool):
        return "true" if val else "false"
    if isinstance(val, int):
        return str(val)
    if isinstance(val, float):
        if not math.isfinite(val):
            raise ValueError(f"non-finite float in JSON output: {val!r}")
        return repr(val)
    if isinstance(val, str):
        return json.encoder.encode_basestring_ascii(val)
    raise TypeError(f"Object of type {type(val).__name__} is not JSON serializable")


def _dumps_strict_json(root: Any, *, indent: int = 2) -> str:
    """Iterative JSON serializer matching `json.dumps(..., indent=2, allow_nan=False)`
    without Python recursion limits on deeply nested scorecards."""
    out: list[str] = []
    stack: list[tuple[Any, ...]] = [("value", root, 0)]
    while stack:
        op = stack.pop()
        if op[0] == "literal":
            out.append(op[1])
            continue
        _, val, depth = op
        if isinstance(val, dict):
            if not val:
                out.append("{}")
                continue
            pad = " " * (indent * (depth + 1))
            end_pad = " " * (indent * depth)
            items = list(val.items())
            out.append("{\n")
            stack.append(("literal", f"\n{end_pad}}}"))
            for idx in range(len(items) - 1, -1, -1):
                k, v = items[idx]
                if not isinstance(k, str):
                    raise TypeError(f"JSON object keys must be str, got {type(k).__name__}")
                if idx < len(items) - 1:
                    stack.append(("literal", ",\n"))
                stack.append(("value", v, depth + 1))
                stack.append(("literal", f"{pad}{json.encoder.encode_basestring_ascii(k)}: "))
        elif isinstance(val, (list, tuple)):
            if not val:
                out.append("[]")
                continue
            pad = " " * (indent * (depth + 1))
            end_pad = " " * (indent * depth)
            out.append("[\n")
            stack.append(("literal", f"\n{end_pad}]"))
            for idx in range(len(val) - 1, -1, -1):
                if idx < len(val) - 1:
                    stack.append(("literal", ",\n"))
                stack.append(("value", val[idx], depth + 1))
                stack.append(("literal", pad))
        else:
            out.append(_format_json_scalar(val))
    return "".join(out)


def _json_trees_equal(left: Any, right: Any) -> bool:
    stack: list[tuple[Any, Any]] = [(left, right)]
    while stack:
        a, b = stack.pop()
        if type(a) is bool or type(b) is bool:
            if a is not b:
                return False
            continue
        if isinstance(a, _ExactJsonNumber) and isinstance(b, _ExactJsonNumber):
            if a.canonical != b.canonical:
                return False
            continue
        if isinstance(a, _ExactJsonNumber) or isinstance(b, _ExactJsonNumber):
            return False
        if isinstance(a, (int, float)) and isinstance(b, (int, float)):
            if a != b:
                return False
            continue
        if type(a) is not type(b):
            return False
        if isinstance(a, dict):
            if a.keys() != b.keys():
                return False
            for key in a:
                stack.append((a[key], b[key]))
        elif isinstance(a, list):
            if len(a) != len(b):
                return False
            stack.extend(zip(a, b))
        elif a != b:
            return False
    return True


def _count_nested_skipped(subchecks: Any) -> int:
    if not isinstance(subchecks, list):
        return 0
    total = 0
    stack: list[Any] = list(subchecks)
    while stack:
        sc = stack.pop()
        if isinstance(sc, dict):
            if sc.get("status") == "skip":
                total += 1
            nested = sc.get("subchecks")
            if isinstance(nested, list):
                stack.extend(nested)
    return total


def _validate_c1_gates(
    raw_gates: Any,
) -> tuple[list[dict[str, Any]], int, int, int, int, int]:
    if not isinstance(raw_gates, list) or not raw_gates:
        raise ValueError("expected non-empty 'gates' list in scorecard")

    t_pass = t_skip = t_fail = all_skip = all_fail = 0
    seen_top_ids: set[str] = set()
    stack: list[tuple[Any, bool, set[str]]] = [
        (node, True, seen_top_ids) for node in reversed(raw_gates)
    ]
    while stack:
        node, top_level, sibling_ids = stack.pop()
        if not isinstance(node, dict):
            raise ValueError("expected JSON object entry in 'gates'/'subchecks'")
        gid = node.get("id")
        if not isinstance(gid, str) or not gid.strip():
            raise ValueError("gate/subcheck entry missing non-empty string 'id'")
        if gid in sibling_ids:
            kind = "top-level gate" if top_level else "nested subcheck"
            raise ValueError(f"duplicate {kind} id {gid!r}")
        sibling_ids.add(gid)
        status = node.get("status")
        if status not in ("pass", "skip", "fail"):
            raise ValueError(f"invalid gate status {status!r}")
        if top_level:
            if "duration_ms" not in node:
                raise ValueError(f"gate {gid!r} missing 'duration_ms'")
            _strict_nonneg_finite_num(node["duration_ms"], f"gates[{gid!r}].duration_ms")
            if not isinstance(node.get("details"), str):
                raise ValueError(f"gate {gid!r} missing string 'details'")
            if "repro_cmd" not in node:
                raise ValueError(f"gate {gid!r} missing 'repro_cmd'")
            _validate_nonempty_str(node["repro_cmd"], f"gates[{gid!r}].repro_cmd")
            if "artifacts" not in node:
                raise ValueError(f"gate {gid!r} missing 'artifacts'")
            _validate_artifacts(node["artifacts"], f"gates[{gid!r}].artifacts")
        else:
            if "duration_ms" in node:
                _strict_nonneg_finite_num(node["duration_ms"], f"subcheck[{gid!r}].duration_ms")
            if "details" in node and not isinstance(node["details"], str):
                raise ValueError(f"subcheck {gid!r} has non-string 'details'")
            if "repro_cmd" in node:
                _validate_nonempty_str(node["repro_cmd"], f"subcheck[{gid!r}].repro_cmd")
            if "artifacts" in node:
                _validate_artifacts(node["artifacts"], f"subcheck[{gid!r}].artifacts")
        if status == "pass" and top_level:
            t_pass += 1
        elif status == "skip":
            if top_level:
                t_skip += 1
            all_skip += 1
        elif status == "fail":
            if top_level:
                t_fail += 1
            all_fail += 1
        if "subchecks" in node:
            sub = node["subchecks"]
            if not isinstance(sub, list):
                raise ValueError("expected 'subchecks' list in gate")
            child_seen: set[str] = set()
            for child in reversed(sub):
                stack.append((child, False, child_seen))
    missing = [req_id for req_id in REQUIRED_C1_GATE_IDS if req_id not in seen_top_ids]
    if missing:
        raise ValueError(f"scorecard missing required C1 gates: {', '.join(missing)}")
    return raw_gates, t_pass, t_skip, t_fail, all_skip, all_fail


def _extract_validated_c1_scorecard(
    payload_text: str,
    *,
    require_summary_counts: bool = False,
) -> tuple[list[dict[str, Any]], int, int, int, int, int]:
    scorecard = _loads_strict_json(payload_text)
    if not isinstance(scorecard, dict):
        raise ValueError("expected JSON object scorecard")
    if "gates" not in scorecard:
        raise ValueError("missing 'gates' in scorecard")
    subchecks, top_passed, top_skipped, top_failed, all_skipped, all_failed = _validate_c1_gates(
        scorecard.get("gates")
    )
    if require_summary_counts:
        for key in ("passed", "skipped", "failed"):
            if key not in scorecard:
                raise ValueError(f"missing '{key}' summary count in scorecard")
    c1_passed = (
        _strict_nonneg_int(scorecard["passed"], "passed")
        if "passed" in scorecard
        else top_passed
    )
    c1_skipped = (
        _strict_nonneg_int(scorecard["skipped"], "skipped")
        if "skipped" in scorecard
        else top_skipped
    )
    c1_failed = (
        _strict_nonneg_int(scorecard["failed"], "failed")
        if "failed" in scorecard
        else top_failed
    )
    if (c1_passed, c1_skipped, c1_failed) != (top_passed, top_skipped, top_failed):
        raise ValueError("scorecard counts do not match 'gates' entries")
    return subchecks, c1_passed, c1_skipped, c1_failed, all_skipped, all_failed


def run_voice_live_gates(out_dir_override: str | None = None) -> list[GateResult]:
    """Run live Layer B closed-loop harness + duplex scorecard + Layer C1 --score-dir (opt-in)."""
    if os.environ.get("QUACK_VOICE_LIVE_EVAL", "").strip() != "1":
        return [
            GateResult(
                id="voice-live-closed-loop",
                status="skip",
                duration_ms=0.0,
                details="QUACK_VOICE_LIVE_EVAL=1 not set; skipping paid live Gemini API eval",
                repro_cmd=VOICE_LIVE_REPRO,
            )
        ]

    out_dir = Path(
        out_dir_override
        or os.environ.get("QUACK_VOICE_LIVE_OUT")
        or os.environ.get("QUACK_VOICE_LIVE_EVAL_OUT")
        or DEFAULT_VOICE_LIVE_OUT
    ).resolve()
    out_dir.mkdir(parents=True, exist_ok=True)
    for name in (
        "layer-b-report.json",
        "turns.json",
        "noisy-kitchen-eos.json",
        "duplex-scorecard.json",
        "c1-scores.json",
    ):
        (out_dir / name).unlink(missing_ok=True)
    corpus_dir = Path(
        os.environ.get("QUACK_VOICE_CORPUS_DIR") or DEFAULT_VOICE_CORPUS_DIR
    ).resolve()
    score_repro = f"python3 tools/quack-voice-bakeoff.py --score-dir {shlex.quote(str(out_dir))} --json"

    t0 = time.perf_counter()
    api_key = _load_gemini_api_key_silent()
    if not api_key:
        elapsed_ms = (time.perf_counter() - t0) * 1000.0
        return [
            GateResult(
                id="voice-live-closed-loop",
                status="fail",
                duration_ms=elapsed_ms,
                details="[BLOCKED: billing/auth] GEMINI_API_KEY not found in environment or ~/.config/quack/secrets.env",
                repro_cmd=VOICE_LIVE_REPRO,
            ),
            GateResult(
                id="voice-live-c1-score",
                status="fail",
                duration_ms=0.0,
                details="blocked: Layer B closed-loop harness did not run (missing GEMINI_API_KEY)",
                repro_cmd=score_repro,
            ),
        ]

    cargo_args = [
        "cargo",
        "test",
        "--locked",
        "-p",
        "quack",
        "--test",
        "quack_voice_closed_loop_eval",
        "--no-default-features",
        "--features",
        "fbdev,gpu,qa,webrtc-system",
        "--",
        "--ignored",
        "--skip",
        "live_native_duplex_v2_suite",
        "--nocapture",
        "--test-threads=1",
    ]
    use_host = _use_host_cargo()
    layer_b_res, unavailable_reason = _run_quack_cargo(
        cargo_args,
        extra_env={
            "QUACK_VOICE_LIVE_EVAL": "1",
            "QUACK_VOICE_LIVE_OUT": str(out_dir) if use_host else "/live-out",
            "QUACK_VOICE_LIVE_EVAL_OUT": str(out_dir) if use_host else "/live-out",
            "QUACK_DUPLEX_SCORECARD_OUT": (
                str(out_dir / "duplex-scorecard.json") if use_host else "/live-out/duplex-scorecard.json"
            ),
            "QUACK_VOICE_CORPUS_DIR": str(corpus_dir) if use_host else "/corpus",
        },
        out_mount=(out_dir, "/live-out"),
        corpus_dir=corpus_dir,
        api_key=api_key,
    )
    if layer_b_res is None:
        elapsed_ms = (time.perf_counter() - t0) * 1000.0
        return [
            GateResult(
                id="voice-live-closed-loop",
                status="fail",
                duration_ms=elapsed_ms,
                details=unavailable_reason or "builder runtime unavailable",
                repro_cmd=VOICE_LIVE_REPRO,
            ),
            GateResult(
                id="voice-live-c1-score",
                status="fail",
                duration_ms=0.0,
                details="blocked: Layer B closed-loop harness could not start",
                repro_cmd=score_repro,
            ),
        ]

    layer_b_ms = (time.perf_counter() - t0) * 1000.0
    combined_b = _redact_secret(
        (layer_b_res.stdout or "") + ("\n" + layer_b_res.stderr if layer_b_res.stderr else ""),
        api_key,
    )
    report_path = out_dir / "layer-b-report.json"
    scorecard_path = out_dir / "duplex-scorecard.json"
    turns_path = out_dir / "turns.json"
    noisy_kitchen_path = out_dir / "noisy-kitchen-eos.json"
    layer_b_artifacts = [
        str(p)
        for p in (report_path, scorecard_path, turns_path, noisy_kitchen_path)
        if p.is_file()
    ]
    tail_b = _tail_line(combined_b, f"exit {layer_b_res.returncode}")
    layer_b_details = tail_b
    if report_path.is_file():
        try:
            rep = json.loads(report_path.read_text(encoding="utf-8"))
            if rep.get("status") == "blocked" and rep.get("blocked_reason"):
                layer_b_details = f"[BLOCKED: {_redact_secret(str(rep['blocked_reason']), api_key)}]"
            elif rep.get("status") == "pass":
                layer_b_details = (
                    f"status=pass, turns={rep.get('turn_count', 0)}, "
                    f"model={rep.get('model')}, voice={rep.get('voice')}"
                )
                if layer_b_res.returncode != 0:
                    layer_b_details = f"{layer_b_details}; {tail_b}"
            elif rep.get("failures"):
                layer_b_details = _redact_secret("; ".join(map(str, rep["failures"])), api_key)
                if layer_b_res.returncode != 0 and tail_b not in layer_b_details:
                    layer_b_details = f"{layer_b_details}; {tail_b}"
        except (OSError, json.JSONDecodeError):
            pass

    noisy_kitchen_ok = True
    if noisy_kitchen_path.is_file():
        try:
            nk = json.loads(noisy_kitchen_path.read_text(encoding="utf-8"))
            max_eos = nk.get("max_end_of_speech_ms")
            nk_pass = bool(nk.get("pass"))
            if max_eos is not None:
                layer_b_details = f"{layer_b_details}, noisy_kitchen_eos_ms={max_eos}"
            if not nk_pass:
                noisy_kitchen_ok = False
        except (OSError, json.JSONDecodeError):
            noisy_kitchen_ok = False

    layer_b_passed = layer_b_res.returncode == 0 and noisy_kitchen_ok
    layer_b_gate = GateResult(
        id="voice-live-closed-loop",
        status="pass" if layer_b_passed else "fail",
        duration_ms=layer_b_ms,
        details=layer_b_details if layer_b_passed else f"rc={layer_b_res.returncode}: {layer_b_details}",
        repro_cmd=VOICE_LIVE_REPRO,
        artifacts=layer_b_artifacts,
    )
    duplex_gate = _parse_duplex_scorecard_gate(
        "voice-live-duplex-scorecard",
        scorecard_path,
        run_rc=layer_b_res.returncode,
        duration_ms=layer_b_ms,
        run_tail=tail_b,
        repro_cmd=VOICE_LIVE_REPRO,
    )

    if not turns_path.is_file():
        return [
            layer_b_gate,
            duplex_gate,
            GateResult(
                id="voice-live-c1-score",
                status="fail",
                duration_ms=0.0,
                details=f"blocked: Layer B did not produce {turns_path}",
                repro_cmd=score_repro,
                artifacts=layer_b_artifacts,
            ),
        ]

    t1 = time.perf_counter()
    c1_env = os.environ.copy()
    c1_env.pop("QUACK_ALLOW_SPEAKER_AUDIO", None)
    c1_env["QUACK_0DB_QA"] = "1"
    c1_env["GEMINI_API_KEY"] = api_key
    c1_res = subprocess.run(
        [sys.executable, "tools/quack-voice-bakeoff.py", "--score-dir", str(out_dir), "--json"],
        cwd=REPO_ROOT,
        env=c1_env,
        capture_output=True,
        text=True,
        check=False,
    )
    c1_ms = (time.perf_counter() - t1) * 1000.0
    c1_scores_path = out_dir / "c1-scores.json"
    c1_artifacts = [str(p) for p in (c1_scores_path, turns_path) if p.is_file()]
    try:
        if not c1_scores_path.is_file():
            raise ValueError("missing c1-scores.json report")
        (
            rep_subchecks,
            rep_passed,
            rep_skipped,
            rep_failed,
            rep_all_skipped,
            rep_all_failed,
        ) = _extract_validated_c1_scorecard(c1_scores_path.read_text(encoding="utf-8"))
        if (c1_res.stdout or "").strip():
            (
                c1_subchecks,
                c1_passed,
                c1_skipped,
                c1_failed,
                c1_all_skipped,
                c1_all_failed,
            ) = _extract_validated_c1_scorecard(
                c1_res.stdout,
                require_summary_counts=True,
            )
            if (c1_passed, c1_skipped, c1_failed, c1_all_skipped, c1_all_failed) != (
                rep_passed,
                rep_skipped,
                rep_failed,
                rep_all_skipped,
                rep_all_failed,
            ) or not _json_trees_equal(c1_subchecks, rep_subchecks):
                raise ValueError("stdout scorecard does not match c1-scores.json")
        else:
            c1_subchecks = rep_subchecks
            c1_passed = rep_passed
            c1_skipped = rep_skipped
            c1_failed = rep_failed
            c1_all_skipped = rep_all_skipped
            c1_all_failed = rep_all_failed
        c1_subchecks = _materialize_json_tree(c1_subchecks)
        c1_ok = (
            c1_res.returncode == 0
            and c1_failed == 0
            and c1_all_failed == 0
            and c1_skipped == 0
            and c1_all_skipped == 0
            and c1_passed > 0
        )
        c1_details = f"{c1_passed} passed, {c1_skipped} skipped, {c1_failed} failed"
        if c1_all_skipped > c1_skipped or c1_all_failed > c1_failed:
            c1_details += f" (nested: {c1_all_skipped} skipped, {c1_all_failed} failed)"
        c1_gate = GateResult(
            id="voice-live-c1-score",
            status="pass" if c1_ok else "fail",
            duration_ms=c1_ms,
            details=c1_details,
            repro_cmd=score_repro,
            artifacts=c1_artifacts,
            subchecks=c1_subchecks,
        )
    except (OSError, json.JSONDecodeError, TypeError, ValueError, OverflowError, RecursionError) as exc:
        err_msg = _redact_secret(str(exc), api_key)
        tail = _redact_secret(_tail_line(c1_res.stderr, ""), api_key)
        err_detail = f"{err_msg} ({tail})" if tail else err_msg
        c1_gate = GateResult(
            id="voice-live-c1-score",
            status="fail",
            duration_ms=c1_ms,
            details=f"invalid C1 scorecard from quack-voice-bakeoff.py --score-dir (rc={c1_res.returncode}): {err_detail}",
            repro_cmd=score_repro,
            artifacts=c1_artifacts,
            subchecks=[],
        )

    return [layer_b_gate, duplex_gate, c1_gate]


def run_board_gate() -> GateResult:
    """Replay the shared document, wire actions, timer, renderers and silent voice path."""
    cmd = [
        "./tools/quack-cargo.sh", "cargo", "test", "--locked", "-p", "quack-agent",
        "-p", "quack", "--lib", "--test", "quack_overlay_idle_return", "--no-default-features", "--features",
        "quack/fbdev,quack/gpu,quack/qa,quack/webrtc-system", "--", "--test-threads=1",
        "board_", "canvas_stay_on", "visible_screen", "live_screen_history",
    ]
    started = time.perf_counter()
    result = subprocess.run(cmd, cwd=REPO_ROOT, capture_output=True, text=True, check=False)
    required = (
        "board_steps_checklist_and_step_timer_work_end_to_end",
        "board_implicit_requests_never_default_to_quiz_or_change_behind_modal",
        "canvas_stay_on_survives_a_due_timer_and_returns_from_ringing",
        "canvas_stay_on_renews_on_touch_then_parks_at_45_minutes",
        "board_voice_receipts_and_diagnostics_never_invent_or_log_content",
        "board_controls_work_in_both_orientations",
        "board_projects_same_rows_and_steps_on_native_and_web",
        "board_helper_inherits_no_display_capabilities",
        "visible_screen_resumed_board_updates_silently_and_closes_mic_after_reply",
    )
    passed = re.findall(r"^test (.*) \.\.\. ok$", result.stdout, re.M)
    missing = [name for name in required if not any(test.split("::")[-1] == name for test in passed)]
    ok = result.returncode == 0 and not missing and any("canvas_stay_on" in test for test in passed)
    details = f"{len(passed)} tests passed, missing={missing}"
    if result.returncode:
        details += f", rc={result.returncode} " + _tail_line(result.stderr, "board test failed")
    return GateResult("board-replay", "pass" if ok else "fail",
                      (time.perf_counter() - started) * 1000, details, shlex.join(cmd))


def run_screen_regressions_gate() -> GateResult:
    """Run headless screen touch-navigation, idle-return, and transition regression suites."""
    cmd = ["./tools/quack-cargo.sh", "cargo", "test", "--locked", "-p", "quack",
           "--test", "quack_touch_navigation", "--test", "quack_overlay_idle_return",
           "--test", "quack_ui_transitions", "--no-default-features", "--features",
           "fbdev,gpu,qa,webrtc-system", "--", "--test-threads=1"]
    t0 = time.perf_counter()
    res = subprocess.run(cmd, cwd=REPO_ROOT, capture_output=True, text=True, check=False)
    combined = (res.stdout or "") + ("\n" + res.stderr if res.stderr else "")
    passed = len(re.findall(r"^test .* \.\.\. ok$", combined, re.M))
    ok = res.returncode == 0 and passed >= 30
    details = f"{passed} screen regression tests passed" if ok else f"rc={res.returncode} ({passed} passed): {_tail_line(combined, 'screen test failed')}"
    return GateResult("ui-screen-regressions", "pass" if ok else "fail", (time.perf_counter() - t0) * 1000.0, details, shlex.join(cmd))


def run_ui_gate() -> GateResult:
    out_dir = Path(os.environ.get("QUACK_SIM_OUT") or DEFAULT_SIM_OUT)
    cmd, repro_cmd, t0 = ["./tools/quack-sim.sh", "e2e", "--out", str(out_dir)], "./tools/quack-sim.sh e2e", time.perf_counter()
    res = subprocess.run(cmd, cwd=REPO_ROOT, capture_output=True, text=True, check=False)
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    artifacts = [str(out_dir / f) for f in ("workflow-contact-sheet.png", "motion-proof.mp4", "report.json") if (out_dir / f).is_file()]
    combined = (res.stdout or "") + ("\n" + res.stderr if res.stderr else "")
    details = _tail_line(combined, f"exit {res.returncode}")
    ok = res.returncode == 0
    return GateResult(id="ui-sim-e2e", status="pass" if ok else "fail", duration_ms=elapsed_ms,
                      details=details if ok else f"rc={res.returncode}: {details}", repro_cmd=repro_cmd, artifacts=artifacts)


def require_executed_gates(gates: list[GateResult]) -> None:
    for gate in gates:
        # The QEMU gate itself fails for every prerequisite except an absent kernel.
        if gate.status == "skip" and gate.id != "quack-init-qemu":
            gate.status = "fail"
            gate.details = f"Required gate skipped: {gate.details}"


def _current_git_sha() -> str:
    res = subprocess.run(
        ["git", "rev-parse", "--short=12", "HEAD"],
        cwd=REPO_ROOT,
        capture_output=True,
        text=True,
        check=False,
    )
    if res.returncode == 0 and res.stdout.strip():
        return res.stdout.strip()
    return "unknown"


def _dialogue_tool() -> dict[str, Any]:
    return runpy.run_path(str(REPO_ROOT / "tools/quack-dialogue-eval.py"))


def _uncommitted() -> bool:
    """A receipt names a commit, so it cannot cover edits that no commit holds."""
    res = subprocess.run(["git", "status", "--porcelain"], cwd=REPO_ROOT, capture_output=True, text=True, check=False)
    return res.returncode != 0 or bool(res.stdout.strip())


def load_baseline(path: Path = DEFAULT_BASELINE_PATH) -> dict[str, Any]:
    """Load and validate git-tracked eval/baseline.json monotonic contract."""
    raw = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(raw, dict):
        raise ValueError(f"{path}: baseline root must be a JSON object")
    required_keys = (
        "schema_version",
        "baseline_sha",
        "updated_utc",
        "hard_invariants",
        "audio_thresholds",
        "stochastic_thresholds",
        "measured_metrics",
        "voice_reference",
    )
    missing = [k for k in required_keys if k not in raw]
    if missing:
        raise ValueError(f"{path}: missing required baseline keys: {', '.join(missing)}")
    voice, targets = raw["voice_reference"], _dialogue_tool()["VOICE_TARGETS"]
    try:
        ranges = [voice["interruptions"][key] for key in INTERRUPTION_DONE]
        lab_known = voice.get("lab_standin_known_failures", {})
        lab_spec_scenes = {
            s["id"] for s in json.loads(LAB_STANDIN_SPEC_PATH.read_text(encoding="utf-8")).get("scenes", [])
            if isinstance(s, dict) and isinstance(s.get("id"), str)
        }
        valid = (all(re.fullmatch("[0-9a-f]{12}", voice[key]) for key in ("git_sha", "proofs_at"))
                 and isinstance(voice["known_failures"], dict)
                 and set(voice["known_failures"].values()) <= set(targets) - {"maintenance"}
                 and isinstance(lab_known, dict)
                 and set(lab_known.keys()) <= lab_spec_scenes
                 and set(lab_known.values()) <= set(targets) - {"maintenance"}
                 and all(len(pair) == 2 and 0 <= pair[0] <= pair[1] for pair in ranges))
    except (AttributeError, KeyError, TypeError, OSError, ValueError):
        valid = False
    if not valid:
        raise ValueError(f"{path}: voice_reference needs git_sha, proofs_at, [best, worst] interruptions, "
                         "valid lab_standin_known_failures, and the complaint behind each known failure")
    return raw


def compare_metrics_against_baseline(
    candidate_metrics: dict[str, float],
    baseline: dict[str, Any],
) -> tuple[dict[str, Any], list[str]]:
    """Compute candidate - baseline deltas and return monotonic regression violations."""
    base_measured = baseline.get("measured_metrics") or {}
    deltas: dict[str, Any] = {}
    regressions: list[str] = []
    for key, cand_val in sorted(candidate_metrics.items()):
        if not isinstance(cand_val, (int, float)) or isinstance(cand_val, bool) or not math.isfinite(float(cand_val)):
            continue
        cand_f = float(cand_val)
        base_raw = base_measured.get(key)
        if not isinstance(base_raw, (int, float)) or isinstance(base_raw, bool):
            deltas[key] = {"candidate": round(cand_f, 4), "baseline": None, "delta": None, "regressed": False}
            continue
        base_f = float(base_raw)
        delta = round(cand_f - base_f, 6)
        regressed = False
        if key in LOWER_IS_BETTER_METRICS and cand_f > base_f + 1e-9:
            regressed = True
            regressions.append(f"{key}={cand_f:.4f} regressed above baseline {base_f:.4f} (delta={delta:+.4f})")
        elif key in HIGHER_IS_BETTER_METRICS and cand_f < base_f - 1e-9:
            regressed = True
            regressions.append(f"{key}={cand_f:.4f} regressed below baseline {base_f:.4f} (delta={delta:+.4f})")
        deltas[key] = {
            "candidate": round(cand_f, 4),
            "baseline": round(base_f, 4),
            "delta": delta,
            "regressed": regressed,
        }
    return deltas, regressions


def _validate_promotion_evidence(gates: Any) -> tuple[Any, bool]:
    return runpy.run_path(str(REPO_ROOT / "tools/quack-promotion-eval.py"))["extract_promotion_evidence"](gates)


def write_eval_receipt(
    receipt_path: Path, payload: dict[str, Any], *, baseline_path: Path = DEFAULT_BASELINE_PATH
) -> Path:
    """Write a SHA-stamped release eval receipt for deploy-unit01.sh verification."""
    if payload["gate"] != "release" or payload.get("stochastic_rates"):
        raise ValueError("Only an offline release can issue a deployment receipt")
    if baseline_path.resolve() != DEFAULT_BASELINE_PATH.resolve():
        raise ValueError("Deployment receipts require the canonical eval/baseline.json")
    voice = payload.get("voice")
    voice_evidence, ev_has_fail = _validate_promotion_evidence(payload["gates"])
    if isinstance(voice, dict):
        voice_done_met = voice.get("done_met") is True
        voice_unmeasured = list(voice.get("unmeasured_models") or [])
        if payload["status"] == "pass" and (
            voice.get("tier") != "release" or not voice_done_met or voice_unmeasured or ev_has_fail
        ):
            raise ValueError("Refusing to stamp pass receipt when voice DONE targets are unmet, models are unmeasured, or voice_evidence failed")
        done_met, unmeasured_models = voice_done_met, voice_unmeasured
    else:
        if payload["status"] == "pass" and ev_has_fail:
            raise ValueError("Refusing to stamp pass receipt when voice_evidence failed")
        done_met, unmeasured_models = payload["status"] == "pass", []
    baseline_file_sha256 = hashlib.sha256(baseline_path.read_bytes()).hexdigest()
    receipt = {
        "schema_version": 4, "mode": "offline", "gate": "release", "status": payload["status"],
        "validation_mode": "tiered" if "validation" in payload else "complete",
        "done_met": done_met, "canary_allowed": bool(payload.get("canary_allowed", False)),
        "unmeasured_models": unmeasured_models, "git_sha": payload["git_sha"],
        "baseline_sha": payload["baseline_sha"], "baseline_file_sha256": baseline_file_sha256,
        "timestamp_utc": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "hard_failures": payload["hard_failures"],
        "checks": {g["id"]: g["status"] for g in payload["gates"]},
        "voice": payload.get("voice"), "voice_evidence": voice_evidence,
        "wake_pack_sha256": next((g.get("wake_pack_sha256") for g in payload["gates"] if g["id"] == "whisper-wake-bench"), None),
        "deltas_vs_baseline": payload["deltas_vs_baseline"],
    }
    for field_name in ("validation", "paid_plan"):
        if field_name in payload:
            receipt[field_name] = payload[field_name]
    receipt_path.parent.mkdir(parents=True, exist_ok=True)
    tmp = receipt_path.with_suffix(receipt_path.suffix + ".tmp")
    tmp.write_text(_dumps_strict_json(receipt, indent=2) + "\n", encoding="utf-8")
    os.replace(tmp, receipt_path)
    return receipt_path


def _locate_lab_standin_inputs(
    *,
    spec_path: Path = LAB_STANDIN_SPEC_PATH,
) -> tuple[Path | None, Path | None, Path | None, str | None]:
    """Resolve pinned deterministic fixtures, Sound Packs, and local Whisper ASR for `lab-standin`."""
    if not spec_path.is_file():
        return None, None, None, f"missing lab spec: {spec_path}"
    spec_sha = hashlib.sha256(spec_path.read_bytes()).hexdigest()

    env_packs = os.environ.get("QUACK_LAB_PACKS_DIR", "").strip()
    packs_dir = Path(env_packs).expanduser() if env_packs else (Path.home() / ".local/share/quack/sound-packs-v3.0")
    if not (packs_dir.is_dir() and (packs_dir / "cow/pack.toml").is_file()):
        return None, None, None, f"missing Sound Packs directory at {packs_dir} (set QUACK_LAB_PACKS_DIR)"

    env_fixtures = os.environ.get("QUACK_LAB_FIXTURES_DIR", "").strip()
    fixture_candidates = (
        [Path(env_fixtures).expanduser()]
        if env_fixtures
        else [
            Path.home() / ".cache/quack-voice-lab/fixtures-v2",
            Path.home() / ".cache/quack-voice-lab/fixtures",
        ]
    )
    fixtures_dir: Path | None = None
    for cand in fixture_candidates:
        manifest_path = cand / "manifest.json"
        if not manifest_path.is_file() or manifest_path.is_symlink():
            continue
        try:
            manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
        except (OSError, ValueError):
            continue
        if isinstance(manifest, dict) and manifest.get("spec_sha256") == spec_sha:
            fixtures_dir = cand
            break
    if fixtures_dir is None:
        return (
            None,
            None,
            None,
            "missing or stale lab fixtures matching eval/household-lab.json "
            "(prepare with: python3 tools/quack-lab-eval.py --prepare --fixtures ~/.cache/quack-voice-lab/fixtures-v2 --engine voxcpm2)",
        )

    dialogue = _dialogue_tool()
    asr_model_name = str(dialogue["ASR_MODEL"])
    asr_sha = str(dialogue["ASR_SHA"])
    env_asr = os.environ.get("QUACK_ASR_DIR", "").strip()
    asr_candidates: list[Path] = (
        [Path(env_asr).expanduser()]
        if env_asr
        else [
            Path.home() / ".cache/quack-voice-lab/asr",
            Path.home() / ".cache/quack-asr",
            *sorted((REPO_ROOT / "out/voice-validation").glob("*/asr"), reverse=True),
        ]
    )
    asr_dir: Path | None = None
    for cand in asr_candidates:
        if not (cand.is_dir() and (cand / "whisper-cli").is_file() and (cand / asr_model_name).is_file()):
            continue
        try:
            with (cand / asr_model_name).open("rb") as fh:
                if hashlib.file_digest(fh, "sha256").hexdigest() == asr_sha:
                    asr_dir = cand
                    break
        except OSError:
            continue
    if asr_dir is None:
        return None, None, None, f"missing pinned local Whisper ASR ({asr_model_name}, sha256={asr_sha[:12]}...; set QUACK_ASR_DIR)"
    return fixtures_dir.resolve(), packs_dir.resolve(), asr_dir.resolve(), None


def _parse_lab_standin_report(
    report: Any,
    *,
    spec_path: Path = LAB_STANDIN_SPEC_PATH,
    expected_asr_sha: str,
    known: Mapping[str, str] | Collection[str] = (),
    duration_ms: float = 0.0,
    artifacts: list[str] | None = None,
    repro_cmd: str = LAB_STANDIN_REPRO,
) -> GateResult:
    """Strictly grade a `quack-lab-eval.py --provider stand_in` JSON report."""
    known_scenes = set(known.keys()) if isinstance(known, dict) else set(known)
    try:
        if not isinstance(report, dict):
            raise ValueError("lab report must be a JSON object")
        spec = json.loads(spec_path.read_text(encoding="utf-8"))
        spec_sha = hashlib.sha256(spec_path.read_bytes()).hexdigest()
        expected_ids = [s["id"] for s in spec.get("scenes", []) if isinstance(s, dict) and isinstance(s.get("id"), str)]
        if report.get("suite") != "quack-household-lab":
            raise ValueError(f"unexpected suite={report.get('suite')!r}")
        if report.get("provider") != "stand_in":
            raise ValueError(f"lab-standin requires provider='stand_in', got {report.get('provider')!r}")
        if report.get("board_preset") != LAB_STANDIN_ROOM:
            raise ValueError(f"lab-standin requires the display's own room, got {report.get('board_preset')!r}")
        if report.get("spec_sha256") != spec_sha:
            raise ValueError("lab report spec_sha256 does not match eval/household-lab.json")
        if report.get("asr_sha256") != expected_asr_sha:
            raise ValueError("lab report missing pinned Whisper ASR verification (asr_sha256 mismatch)")
        scenes = report.get("scenes")
        if not isinstance(scenes, list) or not scenes:
            raise ValueError("lab report has no scenes")
        seen_ids: list[str] = []
        for s in scenes:
            if not isinstance(s, dict) or not isinstance(s.get("scene"), str) or s.get("status") not in ("pass", "fail"):
                raise ValueError("malformed scene row in lab report")
            seen_ids.append(s["scene"])
        if len(seen_ids) != len(set(seen_ids)) or set(seen_ids) != set(expected_ids):
            missing = sorted(set(expected_ids) - set(seen_ids))
            extra = sorted(set(seen_ids) - set(expected_ids))
            raise ValueError(f"incomplete or unexpected lab scenes (missing={missing}, extra={extra})")
        passed = _strict_nonneg_int(report.get("passed"), "passed")
        total = _strict_nonneg_int(report.get("total"), "total")
        actual_passed = sum(1 for s in scenes if s["status"] == "pass")
        if total != len(scenes) or passed != actual_passed:
            raise ValueError(f"lab report counts disagree with scenes ({passed}/{total} vs {actual_passed}/{len(scenes)})")
    except (OSError, ValueError, TypeError, KeyError) as exc:
        return GateResult(
            id="lab-standin",
            status="fail",
            duration_ms=duration_ms,
            details=f"invalid stand_in lab report: {exc}",
            repro_cmd=repro_cmd,
            artifacts=list(artifacts or []),
        )

    subchecks: list[dict[str, Any]] = []
    shortfalls: list[str] = []
    fixed: list[str] = []
    hard_ux_failures: list[str] = []
    unexpected_failures: list[str] = []
    for scene in scenes:
        sid = scene["scene"]
        issues = [str(i) for i in (scene.get("issues") or [])]
        overlap_ms = int(scene.get("state_overlap_ms") or 0)
        hard_hits = sorted(set(issues) & LAB_STANDIN_HARD_UX_BLOCKERS)
        if overlap_ms > 0 and "voice_sound_overlap" not in hard_hits:
            hard_hits.append("voice_sound_overlap")
        if scene["status"] == "pass" and not hard_hits:
            subchecks.append(dict(id=sid, status="pass", details="pass"))
            if sid in known_scenes:
                fixed.append(f"lab-standin:{sid}")
        elif hard_hits:
            hard_ux_failures.append(f"{sid} ({', '.join(hard_hits)})")
            subchecks.append(dict(id=sid, status="fail", details=f"hard_ux: {', '.join(hard_hits)}"))
        elif sid in known_scenes:
            desc = ", ".join(issues) or "known_failure"
            shortfalls.append(f"lab-standin: {sid} ({desc})")
            subchecks.append(dict(id=sid, status="known", details=desc))
        else:
            desc = ", ".join(issues) or "failed"
            unexpected_failures.append(f"{sid} ({desc})")
            subchecks.append(dict(id=sid, status="fail", details=desc))

    resp = report.get("response_ms") or {}
    intr = report.get("interrupt_ms") or {}
    summary = (
        f"provider=stand_in, passed={passed}/{total}, "
        f"response_ms(p50={resp.get('p50')}/p95={resp.get('p95')}/max={resp.get('max')}), "
        f"interrupt_ms(p95={intr.get('p95')})"
    )
    if hard_ux_failures:
        status = "fail"
        details = f"{summary}; hard_ux={'; '.join(hard_ux_failures)}"
    elif unexpected_failures:
        status = "fail"
        details = f"{summary}; failed={'; '.join(unexpected_failures)}"
    elif shortfalls:
        status = "known"
        details = f"{summary}; known_shortfalls={'; '.join(shortfalls)}"
    else:
        status = "pass"
        details = summary
    return GateResult(
        id="lab-standin",
        status=status,
        duration_ms=duration_ms,
        details=details,
        repro_cmd=repro_cmd,
        artifacts=list(artifacts or []),
        subchecks=subchecks,
        shortfalls=shortfalls,
        fixed=fixed,
    )


def run_lab_standin_gate(
    require_runnable: bool = True,
    *,
    out_dir_override: str | None = None,
    known: Mapping[str, str] | Collection[str] = (),
) -> GateResult:
    """Run the real `$0` `0 dB` full-path `household_lab` (`--provider stand_in`) with local Whisper ASR."""
    t0 = time.perf_counter()
    unavailable_status = "fail" if require_runnable else "skip"
    fixtures_dir, packs_dir, asr_dir, missing_reason = _locate_lab_standin_inputs()
    if missing_reason is not None or fixtures_dir is None or packs_dir is None or asr_dir is None:
        return GateResult(
            id="lab-standin",
            status=unavailable_status,
            duration_ms=(time.perf_counter() - t0) * 1000.0,
            details=missing_reason or "stand_in lab prerequisites unavailable",
            repro_cmd=LAB_STANDIN_REPRO,
        )

    out_dir = (
        (Path(out_dir_override).resolve() / "lab-standin")
        if out_dir_override
        else (DEFAULT_VOICE_OFFLINE_OUT / "lab-standin").resolve()
    )
    out_dir.mkdir(parents=True, exist_ok=True)
    report_path = out_dir / "lab-standin-report.json"

    cmd = [
        sys.executable,
        "tools/quack-lab-eval.py",
        "--run",
        "--provider", "stand_in",
        "--board-preset", LAB_STANDIN_ROOM,
        "--spec", str(LAB_STANDIN_SPEC_PATH),
        "--fixtures", str(fixtures_dir),
        "--out", str(out_dir),
        "--packs-dir", str(packs_dir),
        "--asr-dir",
        str(asr_dir),
        "--parallel",
        os.environ.get("QUACK_LAB_PARALLEL") or ("4" if platform.system() == "Linux" else "2"),
        "--json",
    ]
    env = {
        k: v
        for k, v in os.environ.items()
        if k not in ("QUACK_VOICE_LIVE_EVAL", "QUACK_ALLOW_SPEAKER_AUDIO", "QUACK_CARGO_MOUNT_SECRETS")
    }
    env["QUACK_0DB_QA"] = "1"
    if platform.system() == "Darwin":
        env.setdefault("CARGO_BUILD_JOBS", "1")
        env.setdefault("QUACK_CONTAINER_CPUS", "4")

    res = subprocess.run(
        cmd,
        cwd=REPO_ROOT,
        env=env,
        capture_output=True,
        text=True,
        timeout=1800,
        check=False,
    )
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    if res.returncode not in (0, 1):
        err = _tail_line((res.stderr or "") + "\n" + (res.stdout or ""), f"exit {res.returncode}")
        return GateResult(
            id="lab-standin",
            status="fail",
            duration_ms=elapsed_ms,
            details=f"quack-lab-eval.py --provider stand_in failed (rc={res.returncode}): {err}",
            repro_cmd=LAB_STANDIN_REPRO,
        )
    try:
        parsed = _materialize_json_tree(_loads_strict_json(res.stdout))
    except ValueError as exc:
        err = _tail_line((res.stderr or "") + "\n" + (res.stdout or ""), str(exc))
        return GateResult(
            id="lab-standin",
            status="fail",
            duration_ms=elapsed_ms,
            details=f"invalid JSON from quack-lab-eval.py --provider stand_in (rc={res.returncode}): {err}",
            repro_cmd=LAB_STANDIN_REPRO,
        )
    report_path.write_text(_dumps_strict_json(parsed, indent=2) + "\n", encoding="utf-8")
    return _parse_lab_standin_report(
        parsed,
        spec_path=LAB_STANDIN_SPEC_PATH,
        expected_asr_sha=str(_dialogue_tool()["ASR_SHA"]),
        known=known,
        duration_ms=elapsed_ms,
        artifacts=[str(report_path)],
        repro_cmd=LAB_STANDIN_REPRO,
    )


def run_wake_bench_selftest_gate() -> GateResult:
    cmd = [sys.executable, "tools/quack-wake-bench.py", "--self-test", "--json"]
    repro_cmd = "python3 tools/quack-wake-bench.py --self-test --json"
    t0 = time.perf_counter()
    res = subprocess.run(cmd, cwd=REPO_ROOT, capture_output=True, text=True, check=False)
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    try:
        sc = json.loads(res.stdout)
    except json.JSONDecodeError as exc:
        return GateResult(
            id="wake-bench-selftest",
            status="fail",
            duration_ms=elapsed_ms,
            details=f"invalid JSON from quack-wake-bench.py --self-test (rc={res.returncode}): {_tail_line(res.stderr or res.stdout, str(exc))}",
            repro_cmd=repro_cmd,
            subchecks=[],
        )
    passed = int(sc.get("passed", 0))
    failed = int(sc.get("failed", 0))
    return GateResult(
        id="wake-bench-selftest",
        status="pass" if res.returncode == 0 and failed == 0 and passed > 0 else "fail",
        duration_ms=elapsed_ms,
        details=f"{passed} passed, {failed} failed",
        repro_cmd=repro_cmd,
        subchecks=sc.get("gates", []),
    )


def run_voice_ownership_gate() -> GateResult:
    """Exercise the paired HTTP receiver and handset C entry point at zero speaker output."""
    start = time.perf_counter()
    cmd = ["cargo", "test", "--locked", "--lib", "-p", "quack-agent", "-p", "quack-mobile-ffi", "voice_claim"]
    run, unavailable = _run_quack_cargo(cmd)
    counts = [] if run is None else [
        int(n) for n in re.findall(r"^test result: ok\. (\d+) passed;", run.stdout, re.MULTILINE)
    ]
    passed = run is not None and run.returncode == 0 and len(counts) == 2 and all(counts)
    if passed:
        detail = f"{sum(counts)} ownership tests passed across the display and phone libraries"
    elif run is None:
        detail = unavailable or "Cargo unavailable"
    else:
        detail = _tail_line(run.stderr or run.stdout, "both ownership test suites must execute")
    return GateResult("voice-turn-ownership", "pass" if passed else "fail",
                      (time.perf_counter() - start) * 1000, detail, shlex.join(cmd))


def run_fast_voice_closed_loop_gate(require_runnable: bool = True) -> GateResult:
    """Run fast virtual-clock `fast_` tests in `quack_voice_closed_loop_eval` strictly at 0 dB."""
    t0 = time.perf_counter()
    unavailable_status = "fail" if require_runnable else "skip"
    cargo_args = [
        "cargo",
        "test",
        "--locked",
        "-p",
        "quack",
        "--test",
        "quack_voice_closed_loop_eval",
        "fast_",
        "--no-default-features",
        "--features",
        "fbdev,gpu,qa,webrtc-system",
        "--",
        "--test-threads=1",
        "--nocapture",
    ]
    res, unavailable_reason = _run_quack_cargo(cargo_args)
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    if res is None:
        return GateResult(
            id="voice-fast-closed-loop",
            status=unavailable_status,
            duration_ms=elapsed_ms,
            details=unavailable_reason or "builder runtime unavailable",
            repro_cmd=FAST_VOICE_REPRO,
        )
    combined = (res.stdout or "") + ("\n" + res.stderr if res.stderr else "")
    summary_line = next(
        (line.strip() for line in reversed(combined.splitlines()) if "test result:" in line),
        _tail_line(combined, f"exit {res.returncode}"),
    )
    ok = res.returncode == 0 and bool(re.search(r"test result: ok\. [1-9]\d* passed; 0 failed; 0 ignored;", summary_line))
    return GateResult(
        id="voice-fast-closed-loop",
        status="pass" if ok else "fail",
        duration_ms=elapsed_ms,
        details=summary_line if ok else f"rc={res.returncode}: {summary_line}",
        repro_cmd=FAST_VOICE_REPRO,
    )


def _parse_core_lib_test_output(
    output: str,
    returncode: int,
    required_prefixes: tuple[str, ...],
    required_cases: tuple[str, ...] = (),
) -> tuple[bool, int, int, list[str], str]:
    """Parse `cargo test --lib` output and fail closed on 0 passed or rotted module filters."""
    total_passed = 0
    total_failed = 0
    saw_summary = False
    summary_ok = True
    passed_names: list[str] = []
    for raw_line in output.splitlines():
        line = raw_line.strip()
        m_test = _CARGO_TEST_PASS_LINE_RE.match(line)
        if m_test:
            passed_names.append(m_test.group(1))
        m_res = _CARGO_TEST_RESULT_RE.match(line)
        if m_res:
            saw_summary = True
            if m_res.group(1) != "ok":
                summary_ok = False
            total_passed += int(m_res.group(2))
            total_failed += int(m_res.group(3))

    missing_prefixes = [
        prefix
        for prefix in required_prefixes
        if not any(name.startswith(prefix) for name in passed_names)
    ]
    missing_prefixes.extend(case for case in required_cases if case not in passed_names)
    required_count = len(required_prefixes) + len(required_cases)
    ok = (
        returncode == 0
        and saw_summary
        and summary_ok
        and total_passed > 0
        and total_failed == 0
        and not missing_prefixes
    )
    if ok:
        detail = f"{total_passed} passed, 0 failed ({required_count}/{required_count} filters hit)"
    elif not saw_summary:
        detail = f"missing cargo test summary (rc={returncode}): {_tail_line(output)}"
    elif total_passed == 0:
        detail = f"0 passed (filter rot or empty test run; rc={returncode})"
    elif missing_prefixes:
        detail = f"{total_passed} passed, {total_failed} failed; failed or missing: {', '.join(missing_prefixes)}"
    else:
        detail = f"rc={returncode}: {total_passed} passed, {total_failed} failed ({_tail_line(output)})"
    return ok, total_passed, total_failed, missing_prefixes, detail


def _focused_builder() -> dict[str, str]:
    """Use an existing native Linux dev cache without changing the release builder."""
    if platform.system() != "Linux" or platform.machine() != "x86_64":
        return {}
    cache = Path.home() / ".cache"
    webrtc = cache / "quack-webrtc-amd64"
    target = cache / "quack-target-amd64"
    image = BUILDER_IMAGE_DEFAULT + "-amd64"
    options = dict(QUACK_USE_CONTAINER="1", QUACK_BUILDER_PLATFORM="linux/amd64", QUACK_BUILDER_IMAGE=image,
                   QUACK_WEBRTC_CACHE=str(webrtc), QUACK_TARGET_CACHE=str(target))
    if (any(k in os.environ for k in (*options, "QUACK_FORCE_HOST_CARGO", "QUACK_VOICE_LIVE_TARGET_DIR",
                                      "QUACK_ORT_LIB_DIR")) or not target.is_dir()
            or not (webrtc / "prefix/lib/libwebrtc-audio-processing-2.so.1").is_file()):
        return {}
    runtimes = sorted((cache / "quack-ort").glob("onnxruntime-linux-x64-*/lib/libonnxruntime.so"))
    if len(runtimes) != 1 or _container_runtime() != "docker" or not _container_image_present(image, "docker"):
        return {}
    return dict(options, QUACK_ORT_LIB_DIR=str(runtimes[0].parent))


def _family_results(missing: set[str], known: Collection[str] = (), activities: Collection[str] = ()) -> list[dict]:
    results = []
    for area in activities or FAMILY_CASES:
        cases = FAMILY_CASES[area]
        absent = sorted(missing.intersection(cases))
        results.append(dict(id=area, status="pass" if not absent else "known" if set(absent) <= set(known) else "fail",
                            passed=len(cases)-len(absent), required=len(cases), failed_or_missing=absent))
    return results


def run_core_lib_tests_gate(require_runnable: bool = True, *, regressions_only: bool = False,
                            known: Collection[str] = (), activities: Collection[str] = ()) -> GateResult:
    """Run fast $0 sccache-warmed core unit tests across quack-agent and audio mixer."""
    t0 = time.perf_counter()
    gate_id = "voice-regressions" if regressions_only else "core-lib-tests"
    repro = "python3 tools/quack-eval.py --gate regressions --json" if regressions_only else CORE_LIB_TESTS_REPRO
    if activities and not regressions_only:
        raise ValueError("Only development regressions can select activities")
    activities = tuple(dict.fromkeys(activities))
    selected = {case for area in activities for case in FAMILY_CASES[area]}
    if activities:
        repro += "".join(f" --activity {area}" for area in activities)
    unavailable_status = "fail" if require_runnable else "skip"
    suites: tuple[tuple[str, list[str], tuple[str, ...]], ...] = (
        (
            "quack-agent-core-lib",
            ["cargo", "test", "--locked", "-p", "quack-agent", "--lib", "--", *CORE_LIB_AGENT_MODULES],
            CORE_LIB_AGENT_MODULES,
        ),
        *((f"quack-agent-{name.replace('_', '-')}", ["cargo", "test", "--locked", "-p", "quack-agent", "--test", name], ())
          for name in ("ai_flock_security_eval", "device_logs_eval")),
        ("wakeword-lib", ["cargo", "test", "--locked", "-p", "wakeword", "--lib"], ()),
        ("echo-canceller-lib", ["cargo", "test", "--locked", "-p", "audio", "--features", "webrtc-system", "--lib", "--",
                                *ECHO_CANCELLER_FILTERS], ECHO_CANCELLER_FILTERS),
        (
            "audio-mixer-lib",
            ["cargo", "test", "--locked", "-p", "audio", "--lib", "--", *CORE_LIB_AUDIO_FILTERS],
            CORE_LIB_AUDIO_FILTERS,
        ),
        ("room-voice-replays", ROOM_VOICE_ARGS, ROOM_VOICE_PREFIXES),
    )
    subchecks: list[dict[str, Any]] = []
    total_passed = 0
    total_failed = 0
    shortfalls: list[str] = []
    fixed: list[str] = []
    for suite_id, cargo_args, prefixes in suites:
        cases = VOICE_REGRESSIONS.get(suite_id, ())
        if regressions_only:
            if activities:
                cases = tuple(case for case in cases if case in selected)
            if not cases:
                continue
            cargo_args = cargo_args[:cargo_args.index("--")]
            if activities:
                cargo_args.append("--offline")
            cargo_args.extend(["--", "--exact", *cases])
            prefixes = ()
        res, unavailable_reason = _run_quack_cargo(cargo_args)
        if res is None:
            if activities:
                passed_cases = {case for result in subchecks for case in result["required_cases"]
                                if case not in result["missing_filters"]}
                subchecks = _family_results(selected - passed_cases, shortfalls, activities)
            return GateResult(
                id=gate_id,
                status=unavailable_status,
                duration_ms=(time.perf_counter() - t0) * 1000.0,
                details=unavailable_reason or "builder runtime unavailable",
                repro_cmd=repro,
                subchecks=subchecks,
            )
        combined = (res.stdout or "") + ("\n" + res.stderr if res.stderr else "")
        ok, passed, failed, missing, detail = _parse_core_lib_test_output(
            combined, res.returncode, prefixes, cases
        )
        total_passed += passed
        total_failed += failed
        explained, red, green = _known_failures(combined, known)
        shortfalls += red
        fixed += green
        accepted = not ok and explained and red and set(missing) <= set(red)
        subchecks.append(
            {
                "id": suite_id,
                "status": "pass" if ok else "known" if accepted else "fail",
                "details": detail,
                "passed": passed,
                "failed": failed,
                "missing_filters": missing,
                "required_cases": list(cases),
            }
        )
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    outcomes = {sc["status"] for sc in subchecks}
    status = "fail" if not subchecks or "fail" in outcomes else "known" if "known" in outcomes else "pass"
    details = (
        f"{total_passed} passed, {total_failed} failed across {len(subchecks)} core suites"
        if status == "pass"
        else "; ".join(f"{sc['id']}: {sc['details']}" for sc in subchecks if sc["status"] != "pass")
    )
    if regressions_only:
        missing_cases = {case for result in subchecks for case in result["missing_filters"]}
        subchecks = _family_results(missing_cases, shortfalls, activities)
    if activities:
        details = f"Focused on {', '.join(activities)}. {details}"
    return GateResult(
        id=gate_id,
        status=status,
        duration_ms=elapsed_ms,
        details=details,
        repro_cmd=repro,
        subchecks=subchecks,
        shortfalls=shortfalls,
        fixed=fixed,
    )


def _make_health_fixture_trace(
    turn_id: int,
    started_at_iso: str,
    *,
    voice_model_id: str = "gemini-live-2.5-flash-native-audio",
    status: str = "ok",
    error_kind: str | None = None,
    input_transcript_class: str | None = "en",
    output_transcript_class: str | None = "en",
    saw_input_transcript: bool = True,
    self_echo_ratio: float | None = 0.05,
    first_audio_ms: int | None = 420,
    audio_chunks_pre_tool: int = 0,
    audio_chunks_post_tool: int = 2,
) -> dict[str, Any]:
    trace: dict[str, Any] = {
        "turn_id": turn_id,
        "presentation_id": turn_id,
        "started_at": started_at_iso,
        "language_hint": "en",
        "wake_ms": 0,
        "ws_ready_ms": 110,
        "end_of_speech_ms": 340,
        "tool_call_ms": None,
        "tool_done_ms": None,
        "first_frame_ms": None,
        "first_audio_ms": first_audio_ms,
        "barge_in_ms": None,
        "total_ms": 1180,
        "audio_chunks_pre_tool": audio_chunks_pre_tool,
        "audio_chunks_post_tool": audio_chunks_post_tool,
        "status": status,
        "tools": [],
        "git_sha": "fixture0001",
        "voice_model_id": voice_model_id,
        "saw_input_transcript": saw_input_transcript,
        "turn_complete_seen": status == "ok",
    }
    if error_kind is not None:
        trace["error_kind"] = error_kind
    if input_transcript_class is not None:
        trace["input_transcript_class"] = input_transcript_class
    if output_transcript_class is not None:
        trace["output_transcript_class"] = output_transcript_class
    if self_echo_ratio is not None:
        trace["self_echo_ratio"] = self_echo_ratio
    return trace


def run_quackctl_health_selfcheck_gate(require_runnable: bool = True) -> GateResult:
    """Run `quackctl health --state-dir <tmp> --since 24h --json` deterministic fixture replay."""
    t0 = time.perf_counter()
    unavailable_status = "fail" if require_runnable else "skip"
    now = datetime.now(timezone.utc)
    ts = [
        (now - timedelta(minutes=10 - i)).strftime("%Y-%m-%dT%H:%M:%SZ")
        for i in range(6)
    ]

    cases: list[tuple[str, list[dict[str, Any]] | None, str, tuple[str, ...], bool]] = [
        ("empty-state-dir", None, "pass", (), False),
        (
            "positive-multi-provider",
            [
                _make_health_fixture_trace(1, ts[0], voice_model_id="gemini-live-2.5-flash-native-audio"),
                _make_health_fixture_trace(2, ts[1], voice_model_id="local-realtime/qwen2.5-omni"),
                _make_health_fixture_trace(3, ts[2], voice_model_id="local-modular/whisper+qwen+kokoro"),
            ],
            "pass",
            (),
            False,
        ),
        (
            "neg-billing-depleted",
            [
                _make_health_fixture_trace(
                    1,
                    ts[0],
                    status="connection_error",
                    error_kind="billing_depleted",
                    first_audio_ms=None,
                    audio_chunks_post_tool=0,
                    output_transcript_class=None,
                ),
            ],
            "fail",
            ("voice_billing_depleted",),
            False,
        ),
        (
            "neg-connection-error-streak",
            [
                _make_health_fixture_trace(
                    i + 1,
                    ts[i],
                    status="connection_error",
                    first_audio_ms=None,
                    audio_chunks_post_tool=0,
                    output_transcript_class=None,
                )
                for i in range(3)
            ],
            "fail",
            ("voice_connection_error_streak",),
            False,
        ),
        (
            "neg-audio-defects",
            [
                _make_health_fixture_trace(1, ts[0], self_echo_ratio=0.92),
                _make_health_fixture_trace(2, ts[1], error_kind="pcm24k_zero_dropout"),
                _make_health_fixture_trace(
                    3,
                    ts[2],
                    input_transcript_class="empty",
                    output_transcript_class="en",
                    saw_input_transcript=False,
                    first_audio_ms=390,
                    audio_chunks_pre_tool=3,
                ),
            ],
            "fail",
            ("self_echo", "pcm24k_zero_dropout", "empty_said_reply"),
            True,
        ),
    ]

    subchecks: list[dict[str, Any]] = []
    all_ok = True
    with tempfile.TemporaryDirectory(prefix="quack-health-replay-") as tmp_root:
        root_path = Path(tmp_root)
        for case_id, traces, expected_status, required_codes, require_audible_empty in cases:
            case_dir = root_path / case_id
            case_dir.mkdir(parents=True, exist_ok=True)
            if traces is not None:
                (case_dir / "voice-traces.jsonl").write_text(
                    "\n".join(json.dumps(t, separators=(",", ":")) for t in traces) + "\n",
                    encoding="utf-8",
                )
            res, repro_cmd, skip_reason = _run_quackctl(
                ["health", "--since", "24h", "--json"],
                state_dir=case_dir,
            )
            if res is None:
                return GateResult(
                    id="quackctl-health-selfcheck",
                    status=unavailable_status,
                    duration_ms=(time.perf_counter() - t0) * 1000.0,
                    details=skip_reason or "quackctl unavailable",
                    repro_cmd=repro_cmd,
                    subchecks=subchecks,
                )
            combined = (res.stdout or "") + ("\n" + res.stderr if res.stderr else "")
            try:
                payload = _materialize_json_tree(_loads_strict_json(res.stdout))
                if not isinstance(payload, dict):
                    raise ValueError("expected JSON object from quackctl health")
                got_status = str(payload.get("status") or "")
                hv_codes = {
                    str(v.get("code"))
                    for v in (payload.get("hard_violations") or [])
                    if isinstance(v, dict) and v.get("code")
                }
                missing_codes = [c for c in required_codes if c not in hv_codes]
                audible_empty_ok = (
                    not require_audible_empty
                    or int(payload.get("audible_empty_said_reply_count") or 0) >= 1
                )
                turns_ok = (
                    traces is None and int(payload.get("total_turns") or 0) == 0
                ) or (
                    traces is not None and int(payload.get("total_turns") or 0) == len(traces)
                )
                case_ok = (
                    res.returncode == 0
                    and got_status == expected_status
                    and not missing_codes
                    and audible_empty_ok
                    and turns_ok
                )
                case_detail = (
                    f"status={got_status}, turns={payload.get('total_turns')}, violations={sorted(hv_codes)}"
                    if case_ok
                    else (
                        f"expected status={expected_status} codes={list(required_codes)} "
                        f"audible_empty={require_audible_empty}, got rc={res.returncode} "
                        f"status={got_status} turns={payload.get('total_turns')} "
                        f"violations={sorted(hv_codes)} audible_empty_count={payload.get('audible_empty_said_reply_count')}"
                    )
                )
            except ValueError as exc:
                case_ok = False
                case_detail = f"invalid quackctl health JSON (rc={res.returncode}): {exc} ({_tail_line(combined)})"
            all_ok = all_ok and case_ok
            subchecks.append(
                {
                    "id": case_id,
                    "status": "pass" if case_ok else "fail",
                    "details": case_detail,
                }
            )

    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    passed_cnt = sum(1 for sc in subchecks if sc["status"] == "pass")
    details = (
        f"{passed_cnt}/{len(subchecks)} health replay controls passed "
        "(empty, multi-provider, billing_depleted, conn_streak, self_echo/pcm24k/audible_empty)"
        if all_ok
        else "; ".join(f"{sc['id']}: {sc['details']}" for sc in subchecks if sc["status"] != "pass")
    )
    return GateResult(
        id="quackctl-health-selfcheck",
        status="pass" if all_ok else "fail",
        duration_ms=elapsed_ms,
        details=details,
        repro_cmd="python3 tools/quack-eval.py --gate fast --json",
        subchecks=subchecks,
    )


def run_whisper_wake_bench_gate(
    out_dir_override: str | None = None,
    baseline: dict[str, Any] | None = None,
) -> tuple[GateResult, dict[str, float]]:
    """Run real WhisperWake streaming FAPH/FRR/CPU-duty/total-CPU + 50-step MAP drift benchmark ($0, 0 dB)."""
    import importlib.util

    t0 = time.perf_counter()
    out_dir = Path(out_dir_override or DEFAULT_VOICE_OFFLINE_OUT).resolve()
    out_dir.mkdir(parents=True, exist_ok=True)
    out_json = out_dir / "whisper-wake-bench.json"
    audio_cfg = (baseline or {}).get("audio_thresholds") or {}
    max_total_cpu_pct = float(audio_cfg.get("max_eval_total_cpu_pct", DEFAULT_MAX_EVAL_TOTAL_CPU_PCT))
    wb_spec = importlib.util.spec_from_file_location("quack_wb_eval_h", REPO_ROOT / "tools" / "lib" / "wake_bench_eval.py")
    assert wb_spec and wb_spec.loader
    wb_mod = importlib.util.module_from_spec(wb_spec)
    wb_spec.loader.exec_module(wb_mod)
    cmd = [
        *_python_script_cmd("tools/quack-wake-bench.py"),
        "--bench-cache", str(wb_mod.discover_bench_cache()), "--neg-hours", "1.6",
        "--auto-compile", *wb_mod.household_pack_args(baseline), "--out", str(out_json), "--json",
    ]
    res = subprocess.run(cmd, cwd=REPO_ROOT, capture_output=True, text=True, check=False)
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    metrics_out: dict[str, float] = {}
    try:
        sc = _materialize_json_tree(_loads_strict_json(res.stdout))
        if not isinstance(sc, dict):
            raise ValueError("expected JSON object from quack-wake-bench.py")
        m = sc.get("metrics") if isinstance(sc.get("metrics"), dict) else {}
        for k in ("faph", "frr", "eval_duty_pct", "eval_total_cpu_pct", "adapt_max_neg_margin"):
            if isinstance(m.get(k), (int, float)) and not isinstance(m.get(k), bool):
                metrics_out[k] = float(m[k])
        subchecks = sc.get("gates") if isinstance(sc.get("gates"), list) else []
        sc_status = str(sc.get("status") or "").strip().lower()
        failed_cnt, blocked_cnt = int(sc.get("failed", 1)), int(sc.get("blocked", 0))
        total_cpu = metrics_out.get("eval_total_cpu_pct")
        total_cpu_ok = total_cpu is not None and math.isfinite(total_cpu) and total_cpu <= max_total_cpu_pct
        is_blocked = (sc_status == "blocked" or blocked_cnt > 0) and failed_cnt == 0 and total_cpu_ok
        ok = (res.returncode == 0 and sc_status == "pass" and failed_cnt == 0 and blocked_cnt == 0 and bool(metrics_out)
              and total_cpu_ok and wb_mod.measured_on_unseen_audio(m))
        details = (
            f"faph={metrics_out.get('faph')}, frr={metrics_out.get('frr')}, "
            f"eval_duty_pct={metrics_out.get('eval_duty_pct')}%, "
            f"eval_total_cpu_pct={total_cpu}% (<={max_total_cpu_pct:.1f}%), "
            f"adapt_max_neg_margin={metrics_out.get('adapt_max_neg_margin')}"
        )
        known = total_cpu_ok and wb_mod.known_household_false_wakes(sc, baseline)
        status = "pass" if ok else "known" if known else "blocked" if is_blocked else "fail"
        if not ok:
            details = known or (f"blocked: {sc.get('blocked_reason') or details}" if is_blocked else f"rc={res.returncode}: {details}")
        return GateResult("whisper-wake-bench", status, elapsed_ms, details, WAKE_BENCH_REPRO, [str(out_json)] if out_json.is_file() else [],
                          subchecks, shortfalls=[known] if status == "known" else [], wake_pack_sha256=str(m.get("pack_sha256") or "")), metrics_out
    except ValueError as exc:
        err_tail = _tail_line((res.stderr or "") + "\n" + (res.stdout or ""), str(exc))
        return GateResult("whisper-wake-bench", "fail", elapsed_ms, f"invalid whisper-wake-bench JSON (rc={res.returncode}): {err_tail}", WAKE_BENCH_REPRO), metrics_out


def run_stop_tflite_recall_gate(require_runnable: bool = True) -> GateResult:
    """Run offline 0 dB SNR stop.tflite recall tests (`wake_thread`)."""
    t0 = time.perf_counter()
    unavailable_status = "fail" if require_runnable else "skip"
    cargo_args = [
        "cargo",
        "test",
        "--locked",
        "-p",
        "quack",
        "--test",
        "wake_thread",
        "--no-default-features",
        "--features",
        "fbdev,gpu,qa,webrtc-system",
        "--",
        "--nocapture",
    ]
    res, unavailable_reason = _run_quack_cargo(cargo_args)
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    if res is None:
        return GateResult(
            id="stop-tflite-0db-recall",
            status=unavailable_status,
            duration_ms=elapsed_ms,
            details=unavailable_reason or "builder runtime unavailable",
            repro_cmd=STOP_TFLITE_REPRO,
        )
    combined = (res.stdout or "") + ("\n" + res.stderr if res.stderr else "")
    summary_line = next(
        (line.strip() for line in reversed(combined.splitlines()) if "test result:" in line),
        _tail_line(combined, f"exit {res.returncode}"),
    )
    ok = res.returncode == 0
    return GateResult(
        id="stop-tflite-0db-recall",
        status="pass" if ok else "fail",
        duration_ms=elapsed_ms,
        details=summary_line if ok else f"rc={res.returncode}: {summary_line}",
        repro_cmd=STOP_TFLITE_REPRO,
    )


def _required_counter(sources: tuple[dict[str, Any], ...], aliases: tuple[str, ...]) -> int | None:
    values = [source[key] for source in sources for key in aliases if key in source]
    if not values or any(
        type(value) not in (int, float) or not 0 <= value < 2**64 or int(value) != value
        for value in values
    ):
        return None
    if any(value != values[0] for value in values):
        return None
    return int(values[0])


def _extract_hard_metric(report: dict[str, Any], canonical: str) -> float | None:
    metrics = report.get("metrics") if isinstance(report.get("metrics"), dict) else {}
    counters = report.get("counters") if isinstance(report.get("counters"), dict) else {}
    health = report.get("health") if isinstance(report.get("health"), dict) else {}
    sources = (report, metrics, counters, health)
    aliases = HARD_INVARIANT_ALIASES.get(canonical, (canonical,))
    if canonical in RELEASE_COUNT_METRICS:
        if canonical == "self_echo_count":
            groups = (SOAK_COUNTER_ALIASES["self_echo"], ("self_barge_in_count",))
        else:
            groups = (aliases,)
        counts = [
            _required_counter(sources, group)
            for group in groups
            if any(key in source for source in sources for key in group)
        ]
        if any(count is None for count in counts):
            return None
        if not counts:
            return None if canonical in HARD_INVARIANT_ALIASES else 0
        return max(count for count in counts if count is not None)
    observed: list[float] = []
    for alias in aliases:
        for src in sources:
            val = src.get(alias)
            if isinstance(val, dict) and isinstance(val.get("max_ms"), (int, float)):
                observed.append(float(val["max_ms"]))
            elif isinstance(val, (int, float)) and not isinstance(val, bool):
                observed.append(float(val))
    if not observed:
        return None if canonical in HARD_INVARIANT_ALIASES else 0.0
    if any(not math.isfinite(v) for v in observed):
        return float("nan")
    return max(observed)


def _percentile_nearest_rank(values: list[float], pct: float) -> float | None:
    """Nearest-rank percentile matching `crates/quack-agent/src/health.rs::percentile_u64`."""
    if not values:
        return None
    s = sorted(values)
    rank = math.ceil(pct * len(s))
    idx = min(len(s) - 1, max(0, rank - 1))
    return float(s[idx])


def extract_language_eos_stats(
    payloads: dict[str, Any] | list[dict[str, Any]], *, field: str = "end_of_speech",
) -> dict[str, Any]:
    """Extract per-language EOS timing percentiles and Hebrew-to-English ratios.

    Reads rollups in `by_input_language` and raw turns grouped by transcript class,
    language hint, or the language of a scripted fixture.
    """
    p50_key = f"{field}_p50_ms"
    p95_key = f"{field}_p95_ms"
    ratio_key = "he_vs_en_eos" if field == "end_of_speech" else "he_vs_en_eos_drag"
    items = [payloads] if isinstance(payloads, dict) else [p for p in payloads if isinstance(p, dict)]
    raw_samples: dict[str, list[float]] = {}
    preagg_p50: dict[str, list[float]] = {}
    preagg_p95: dict[str, list[float]] = {}
    preagg_turns: dict[str, int] = {}
    sample_key = f"{field}_ms"

    def _collect_turn(turn: Any) -> None:
        if not isinstance(turn, dict):
            return
        try:
            eos = _strict_nonneg_finite_num(turn.get(sample_key), sample_key)
        except (ValueError, OverflowError):
            return
        lang_raw = (
            turn.get("input_transcript_class")
            or turn.get("language_hint")
            or turn.get("language")
            or turn.get("expected_lang")
        )
        if not isinstance(lang_raw, str):
            return
        lang = lang_raw.strip().lower()
        if not lang:
            return
        raw_samples.setdefault(lang, []).append(eos)

    for payload in items:
        for list_key in ("turns", "traces"):
            seq = payload.get(list_key)
            if isinstance(seq, list):
                for t in seq:
                    _collect_turn(t)
        sessions = payload.get("sessions")
        if isinstance(sessions, list):
            for sess in sessions:
                if isinstance(sess, dict) and isinstance(sess.get("turns"), list):
                    for t in sess["turns"]:
                        _collect_turn(t)
        for container in (
            payload,
            payload.get("metrics") if isinstance(payload.get("metrics"), dict) else {},
            payload.get("health") if isinstance(payload.get("health"), dict) else {},
        ):
            by_lang = container.get("by_input_language")
            if not isinstance(by_lang, dict):
                continue
            for lang_k, entry in by_lang.items():
                if not isinstance(lang_k, str) or not isinstance(entry, dict):
                    continue
                lang = lang_k.strip().lower()
                if not lang:
                    continue
                p50 = entry.get(p50_key)
                p95 = entry.get(p95_key)
                if isinstance(p50, (int, float)) and not isinstance(p50, bool) and p50 >= 0 and math.isfinite(float(p50)):
                    preagg_p50.setdefault(lang, []).append(float(p50))
                if isinstance(p95, (int, float)) and not isinstance(p95, bool) and p95 >= 0 and math.isfinite(float(p95)):
                    preagg_p95.setdefault(lang, []).append(float(p95))
                tcnt = entry.get("turns" if field == "end_of_speech" else "eos_drag_sample_count")
                if isinstance(tcnt, int) and not isinstance(tcnt, bool) and tcnt >= 0:
                    preagg_turns[lang] = preagg_turns.get(lang, 0) + tcnt

    all_langs = sorted(set(raw_samples) | set(preagg_p50) | set(preagg_p95))
    by_language: dict[str, dict[str, Any]] = {}
    flat_metrics: dict[str, float] = {}
    for lang in all_langs:
        samples = raw_samples.get(lang) or []
        if samples:
            p50_val = _percentile_nearest_rank(samples, 0.50)
            p95_val = _percentile_nearest_rank(samples, 0.95)
            count = len(samples)
        else:
            p50_val = max(preagg_p50[lang]) if preagg_p50.get(lang) else None
            p95_val = max(preagg_p95[lang]) if preagg_p95.get(lang) else None
            count = preagg_turns.get(lang, 0)
        entry_out: dict[str, Any] = {"count": count}
        if p50_val is not None:
            entry_out[p50_key] = round(p50_val, 2)
        if p95_val is not None:
            entry_out[p95_key] = round(p95_val, 2)
        by_language[lang] = entry_out
        if lang in TRACKED_EOS_LANGUAGES:
            if p50_val is not None:
                flat_metrics[f"{p50_key}_{lang}"] = round(p50_val, 2)
            if p95_val is not None:
                flat_metrics[f"{p95_key}_{lang}"] = round(p95_val, 2)

    he_entry = by_language.get("he") or {}
    en_entry = by_language.get("en") or {}
    he_vs_en_p50: float | None = None
    he_vs_en_p95: float | None = None
    if (
        p50_key in he_entry and p50_key in en_entry and en_entry[p50_key] > 0.0
    ):
        he_vs_en_p50 = round(he_entry[p50_key] / en_entry[p50_key], 4)
        flat_metrics[f"{ratio_key}_p50_ratio"] = he_vs_en_p50
    if (
        p95_key in he_entry and p95_key in en_entry and en_entry[p95_key] > 0.0
    ):
        he_vs_en_p95 = round(he_entry[p95_key] / en_entry[p95_key], 4)
        flat_metrics[f"{ratio_key}_p95_ratio"] = he_vs_en_p95

    return {
        "by_language": by_language,
        "he_vs_en_p50_ratio": he_vs_en_p50,
        "he_vs_en_p95_ratio": he_vs_en_p95,
        "flat_metrics": flat_metrics,
    }


def check_language_eos_budgets(
    eos_stats: dict[str, Any],
    baseline: dict[str, Any],
    *,
    field: str = "end_of_speech",
) -> list[dict[str, Any]]:
    """Gate per-language endpoint delay and Hebrew-to-English delay ratios."""
    audio_cfg = baseline.get("audio_thresholds") or {}
    max_eos_p95 = float(audio_cfg.get("max_end_of_speech_p95_ms", DEFAULT_MAX_EOS_P95_MS))
    max_he_en_drag = float(audio_cfg.get("max_he_vs_en_eos_drag_ratio", DEFAULT_MAX_HE_VS_EN_EOS_DRAG_RATIO))
    failures: list[dict[str, Any]] = []
    by_lang = eos_stats.get("by_language") if isinstance(eos_stats.get("by_language"), dict) else {}
    for lang in TRACKED_EOS_LANGUAGES:
        entry = by_lang.get(lang)
        if not isinstance(entry, dict):
            continue
        p95_key = f"{field}_p95_ms"
        p95 = entry.get(p95_key)
        if isinstance(p95, (int, float)) and not isinstance(p95, bool):
            if not math.isfinite(float(p95)) or float(p95) > max_eos_p95:
                failures.append(
                    {
                        "invariant": f"{p95_key}_{lang}",
                        "observed": float(p95),
                        "expected": f"<={max_eos_p95}",
                        "details": f"{lang} {p95_key}={p95} exceeds {max_eos_p95}ms budget",
                    }
                )
    ratio_namespace = "he_vs_en_eos" if field == "end_of_speech" else "he_vs_en_eos_drag"
    for percentile in ("p50", "p95"):
        sample_key = f"{field}_{percentile}_ms"
        he_delay = (by_lang.get("he") or {}).get(sample_key)
        en_delay = (by_lang.get("en") or {}).get(sample_key)
        if he_delay is None or en_delay is None or he_delay <= en_delay * max_he_en_drag:
            continue
        metric_name = f"{ratio_namespace}_{percentile}_ratio"
        failures.append(
            {
                "invariant": metric_name,
                "observed": {"he_ms": he_delay, "en_ms": en_delay},
                "expected": f"<={max_he_en_drag}",
                "details": f"Hebrew {he_delay}ms exceeds {max_he_en_drag}× English {en_delay}ms",
            }
        )
    return failures


def release_eos_samples(
    report: dict[str, Any], manifest: dict[str, Any], trial: int,
) -> tuple[list[dict[str, Any]], list[dict[str, Any]]]:
    expected: dict[tuple[str, str], str | None] = {}
    sessions = manifest["sessions"] if isinstance(manifest.get("sessions"), list) else []
    for session in sessions:
        if not isinstance(session, dict) or not isinstance(session.get("id"), str):
            continue
        turns = session["turns"] if isinstance(session.get("turns"), list) else []
        for turn in turns:
            if not isinstance(turn, dict) or not isinstance(turn.get("id"), str):
                continue
            lang = turn.get("expected_lang")
            fixture = (session["id"], turn["id"])
            if fixture in expected:
                return [], [{"trial": trial, "invariant": "eos_trial_manifest", "details": "duplicate fixture turn"}]
            expected[fixture] = lang if turn.get("kind", "speech") == "speech" and lang in TRACKED_EOS_LANGUAGES else None
    expected_languages = {lang for lang in expected.values() if lang is not None}
    if not expected_languages:
        return [], [{"trial": trial, "invariant": "eos_trial_manifest", "details": "no scripted speech fixtures"}]

    turns = report["turns"] if isinstance(report.get("turns"), list) else []
    observed: dict[tuple[str, str], dict[str, Any]] = {}
    duplicates = 0
    for turn in turns:
        if not isinstance(turn, dict):
            continue
        session_id, turn_id = turn.get("session_id"), turn.get("turn_id")
        if not isinstance(session_id, str) or not isinstance(turn_id, str):
            continue
        fixture = (session_id, turn_id)
        if fixture not in expected:
            continue
        if fixture in observed:
            duplicates += 1
        observed[fixture] = turn
    missing = len(expected.keys() - observed.keys())
    if missing or duplicates:
        return [], [{
            "trial": trial,
            "invariant": "trial_turn_coverage",
            "expected": "one result per fixture turn",
            "observed": {"missing": missing, "duplicates": duplicates},
        }]

    samples: list[dict[str, Any]] = []
    measured: set[str] = set()
    failures: list[dict[str, Any]] = []
    for fixture, lang in expected.items():
        if lang is None:
            continue
        turn = observed[fixture]
        if lang != turn.get("expected_lang"):
            failures.append({"trial": trial, "invariant": "trial_turn_language", "expected": lang})
            continue
        try:
            elapsed = _strict_nonneg_finite_num(turn.get("end_of_speech_ms"), "end_of_speech_ms")
        except (ValueError, OverflowError):
            continue
        samples.append({"expected_lang": lang, "end_of_speech_ms": elapsed})
        measured.add(lang)
    failures.extend(
        {
            "trial": trial,
            "invariant": f"end_of_speech_samples_{lang}",
            "expected": ">=1",
            "observed": 0,
            "details": f"trial {trial} has {lang} speech but no EOS timing samples",
        }
        for lang in sorted(expected_languages - measured)
    )
    return samples, failures


def aggregate_stochastic_v2_trials(
    trial_reports: list[dict[str, Any]],
    *,
    baseline: dict[str, Any],
    trials: int,
    repro_cmd: str,
    trial_manifests: list[dict[str, Any]] | None = None,
) -> tuple[GateResult, list[dict[str, Any]], dict[str, Any], dict[str, float]]:
    """Aggregate k live V2 trials separating hard invariants (pass^k = 100%) from stochastic behavioral scenarios."""
    hard_failures: list[dict[str, Any]] = []
    scenario_outcomes: dict[str, list[bool]] = {}
    fixture_eos_samples: list[dict[str, Any]] = []
    ttfa_vals: list[float] = []
    tool_acc_vals: list[float] = []

    for t_idx, rep in enumerate(trial_reports, start=1):
        if isinstance(rep, dict) and str(rep.get("status") or "").strip().lower() == "blocked":
            reason = str(rep.get("blocked_reason") or "live V2 trial reported status=blocked").strip()
            gate = GateResult(
                id="voice-live-v2-trials",
                status="blocked",
                duration_ms=0.0,
                details=f"blocked on trial {t_idx}/{trials}: {reason}",
                repro_cmd=repro_cmd,
            )
            return (
                gate,
                [{"trial": t_idx, "invariant": "live_eval_blocked", "details": reason}],
                {
                    "blocked": True,
                    "blocked_reason": reason,
                    "trials": trials,
                    "trials_completed": t_idx,
                },
                {},
            )

    if not trial_reports or len(trial_reports) < trials:
        hard_failures.append(
            {
                "invariant": "trial_completeness",
                "expected": trials,
                "observed": len(trial_reports),
                "details": f"only {len(trial_reports)}/{trials} live V2 trials produced reports",
            }
        )

    for t_idx, rep in enumerate(trial_reports, start=1):
        # 1. Hard Invariants (pass^k = 100%: zero violations across every trial)
        for inv_name in HARD_INVARIANT_ALIASES:
            val = _extract_hard_metric(rep, inv_name)
            if val is None or not math.isfinite(val) or val != 0.0:
                hard_failures.append(
                    {
                        "trial": t_idx,
                        "invariant": inv_name,
                        "expected": 0,
                        "observed": val,
                        "details": f"trial {t_idx}: {inv_name}={val} (must be 0)",
                    }
                )
        expected_sessions = None
        if trial_manifests is not None:
            manifest = trial_manifests[t_idx - 1] if t_idx <= len(trial_manifests) else {}
            samples, failures = release_eos_samples(rep, manifest, t_idx)
            fixture_eos_samples.extend(samples)
            hard_failures.extend(failures)
            fixtures = manifest["sessions"] if isinstance(manifest.get("sessions"), list) else []
            expected_sessions = {
                session["id"] for session in fixtures
                if isinstance(session, dict) and isinstance(session.get("id"), str)
            }
        m = rep.get("metrics") if isinstance(rep.get("metrics"), dict) else rep
        if isinstance(m.get("ttfa_p95_ms"), (int, float)) and not isinstance(m.get("ttfa_p95_ms"), bool):
            ttfa_vals.append(float(m["ttfa_p95_ms"]))
        if isinstance(m.get("tool_accuracy_rate"), (int, float)) and not isinstance(m.get("tool_accuracy_rate"), bool):
            tool_acc_vals.append(float(m["tool_accuracy_rate"]))

        # 2. Per-scenario binary pass/fail outcomes
        sessions = rep.get("sessions") if isinstance(rep.get("sessions"), list) else []
        seen_sessions: set[str] = set()
        unexpected_sessions = 0
        for sess in sessions:
            if not isinstance(sess, dict):
                continue
            sid = str(sess.get("session_id") or sess.get("id") or sess.get("name") or "")
            if not sid:
                continue
            if expected_sessions is not None and (sid not in expected_sessions or sid in seen_sessions):
                unexpected_sessions += 1
                continue
            seen_sessions.add(sid)
            passed_flag = sess.get("passed")
            if expected_sessions is not None and not isinstance(passed_flag, bool):
                unexpected_sessions += 1
                passed_flag = False
            elif passed_flag is None:
                passed_flag = str(sess.get("status") or "").lower() == "pass"
            scenario_outcomes.setdefault(sid, []).append(bool(passed_flag))
        if expected_sessions is not None and (seen_sessions != expected_sessions or unexpected_sessions):
            missing_sessions = expected_sessions - seen_sessions
            for sid in missing_sessions:
                scenario_outcomes.setdefault(sid, []).append(False)
            hard_failures.append({
                "trial": t_idx,
                "invariant": "trial_scenario_coverage",
                "expected": "one result per fixture scenario",
                "observed": {"missing": len(missing_sessions), "invalid_or_unexpected": unexpected_sessions},
            })

    stoch_cfg = baseline.get("stochastic_thresholds") or {}
    min_pass_pow_k = float(stoch_cfg.get("min_pass_pow_k", 0.85))
    min_pass_at_k = float(stoch_cfg.get("min_pass_at_k_per_scenario", 1.0))

    per_scenario: dict[str, dict[str, Any]] = {}
    for sid, outcomes in sorted(scenario_outcomes.items()):
        n_obs = len(outcomes)
        c_pass = sum(1 for x in outcomes if x)
        all_k = (n_obs >= trials) and (c_pass == n_obs) and (n_obs > 0)
        any_k = c_pass >= 1
        p_hat = (c_pass / n_obs) if n_obs else 0.0
        per_scenario[sid] = {
            "passes": c_pass,
            "trials": n_obs,
            f"pass_pow_{trials}": 1.0 if all_k else 0.0,
            f"pass_pow_{trials}_binomial": round(p_hat ** trials, 4),
            f"pass_at_{trials}": 1.0 if any_k else 0.0,
        }

    if per_scenario:
        overall_pass_pow_k = round(
            sum(v[f"pass_pow_{trials}"] for v in per_scenario.values()) / len(per_scenario),
            4,
        )
        min_scen_pass_at_k = min(v[f"pass_at_{trials}"] for v in per_scenario.values())
        failed_pass_at_k = [sid for sid, v in per_scenario.items() if v[f"pass_at_{trials}"] < min_pass_at_k]
    else:
        overall_pass_pow_k = 0.0
        min_scen_pass_at_k = 0.0
        failed_pass_at_k = ["<no-scenarios>"]

    eos_stats = extract_language_eos_stats(
        trial_reports if trial_manifests is None else {"turns": fixture_eos_samples}
    )
    eos_failures = check_language_eos_budgets(eos_stats, baseline)
    hard_failures.extend(eos_failures)

    stochastic_rates = {
        "trials": trials,
        "scenario_count": len(per_scenario),
        "pass_pow_k": overall_pass_pow_k,
        f"pass_pow_{trials}": overall_pass_pow_k,
        "min_scenario_pass_at_k": min_scen_pass_at_k,
        "min_pass_pow_k_threshold": min_pass_pow_k,
        "min_pass_at_k_threshold": min_pass_at_k,
        "scenarios_failing_pass_at_k": failed_pass_at_k,
        "per_scenario": per_scenario,
        "end_of_speech_by_language": {
            "by_language": eos_stats["by_language"],
            "he_vs_en_p50_ratio": eos_stats["he_vs_en_p50_ratio"],
            "he_vs_en_p95_ratio": eos_stats["he_vs_en_p95_ratio"],
        },
    }

    cand_metrics: dict[str, float] = {
        "pass_pow_3": overall_pass_pow_k,
        "min_scenario_pass_at_3": min_scen_pass_at_k,
    }
    cand_metrics.update(eos_stats["flat_metrics"])
    if ttfa_vals:
        cand_metrics["ttfa_p95_ms"] = round(max(ttfa_vals), 2)
    if tool_acc_vals:
        cand_metrics["tool_accuracy_rate"] = round(min(tool_acc_vals), 4)

    ok = (
        not hard_failures
        and bool(per_scenario)
        and overall_pass_pow_k >= min_pass_pow_k
        and min_scen_pass_at_k >= min_pass_at_k
    )
    subchecks = [
        {
            "id": "hard-invariants-pass-pow-k-100pct",
            "status": "pass" if not hard_failures else "fail",
            "details": f"hard_failures={len(hard_failures)}",
        },
        {
            "id": f"stochastic-pass-pow-{trials}",
            "status": "pass" if overall_pass_pow_k >= min_pass_pow_k else "fail",
            "details": f"pass^{trials}={overall_pass_pow_k:.4f} (threshold >= {min_pass_pow_k:.2f})",
        },
        {
            "id": f"stochastic-pass-at-{trials}-every-scenario",
            "status": "pass" if (bool(per_scenario) and not failed_pass_at_k) else "fail",
            "details": f"min_pass@{trials}={min_scen_pass_at_k:.2f}, failing={failed_pass_at_k}",
        },
    ]
    if eos_stats["by_language"]:
        subchecks.append(
            {
                "id": "language-end-of-speech-latency",
                "status": "pass" if not eos_failures else "fail",
                "details": (
                    f"langs={sorted(eos_stats['by_language'].keys())}, "
                    f"he_vs_en_p50={eos_stats['he_vs_en_p50_ratio']}, "
                    f"he_vs_en_p95={eos_stats['he_vs_en_p95_ratio']}"
                ),
            }
        )
    gate = GateResult(
        id="voice-live-v2-trials",
        status="pass" if ok else "fail",
        duration_ms=0.0,
        details=(
            f"trials={len(trial_reports)}/{trials}, hard_failures={len(hard_failures)}, "
            f"pass^{trials}={overall_pass_pow_k:.4f} (>={min_pass_pow_k:.2f}), "
            f"min_pass@{trials}={min_scen_pass_at_k:.2f}"
        ),
        repro_cmd=repro_cmd,
        subchecks=subchecks,
    )
    return gate, hard_failures, stochastic_rates, cand_metrics


def run_live_v2_trials(
    trials: int,
    out_dir_override: str | None,
    baseline: dict[str, Any],
) -> tuple[list[GateResult], list[dict[str, Any]], dict[str, Any], dict[str, float]]:
    """Run k trials of the canonical WhisperWake live V2 duplex suite strictly at 0 dB."""
    repro = f"QUACK_VOICE_LIVE_EVAL=1 python3 tools/quack-eval.py --gate live --trials {trials} --json"
    t0 = time.perf_counter()
    if os.environ.get("QUACK_VOICE_LIVE_EVAL", "").strip() != "1":
        gate = GateResult(
            id="voice-live-v2-trials",
            status="fail",
            duration_ms=0.0,
            details="QUACK_VOICE_LIVE_EVAL=1 required for --gate live V2 duplex trials (strictly 0 dB)",
            repro_cmd=repro,
        )
        return [gate], [{"invariant": "live_eval_opt_in", "details": gate.details}], {}, {}

    api_key = _load_gemini_api_key_silent()
    if not api_key:
        reason = "GEMINI_API_KEY / GOOGLE_API_KEY missing in env and ~/.config/quack/secrets.env"
        gate = GateResult(
            id="voice-live-v2-trials",
            status="blocked",
            duration_ms=(time.perf_counter() - t0) * 1000.0,
            details=f"blocked: {reason}",
            repro_cmd=repro,
        )
        return (
            [gate],
            [{"invariant": "live_eval_blocked", "details": reason}],
            {
                "blocked": True,
                "blocked_reason": reason,
                "trials": trials,
                "trials_completed": 0,
            },
            {},
        )

    out_root = Path(out_dir_override or DEFAULT_VOICE_LIVE_OUT).resolve()
    out_root.mkdir(parents=True, exist_ok=True)
    trial_reports: list[dict[str, Any]] = []
    trial_manifests: list[dict[str, Any]] = []
    trial_gates: list[GateResult] = []
    deferred_failures: list[GateResult] = []

    for trial_idx in range(1, max(1, trials) + 1):
        trial_dir = out_root / f"trial-{trial_idx:02d}"
        trial_dir.mkdir(parents=True, exist_ok=True)
        report_path = trial_dir / "v2-report.json"
        manifest_paths = [trial_dir / name for name in ("manifest.container.json", "manifest.native.json")]
        report_path.unlink(missing_ok=True)
        for path in manifest_paths:
            path.unlink(missing_ok=True)
        cmd = [
            sys.executable,
            "tools/quack-qa.py",
            "voice-bench",
            "--provider",
            "gemini",
            "--out",
            str(trial_dir),
            "--json",
        ]
        env = os.environ.copy()
        env.pop("QUACK_ALLOW_SPEAKER_AUDIO", None)
        env["QUACK_0DB_QA"] = "1"
        env["QUACK_VOICE_LIVE_EVAL"] = "1"
        t_trial = time.perf_counter()
        res = subprocess.run(cmd, cwd=REPO_ROOT, env=env, capture_output=True, text=True, check=False)
        trial_ms = (time.perf_counter() - t_trial) * 1000.0
        trial_rep: dict[str, Any] | None = None
        invalid_trial_report = False
        if report_path.is_file():
            try:
                trial_rep = _load_health_json(report_path.read_text(encoding="utf-8"))
                trial_reports.append(trial_rep)
            except (OSError, ValueError):
                invalid_trial_report = True
        if trial_rep is not None and str(trial_rep.get("status") or "").strip().lower() == "blocked":
            reason = _redact_secret(
                str(trial_rep.get("blocked_reason") or "live V2 trial reported status=blocked").strip(),
                api_key,
            )
            if re.search(r"(?i)\b(?:HTTP 402|prepayment credits are depleted|insufficient[_ ](?:credits?|quota)|out of credits|billing depleted|credit balance is too low)\b", reason):
                # A complete series uses the stochastic policy below. If the
                # series stops here there is no aggregate to report any misses.
                for prior in deferred_failures:
                    prior.status = "fail"
                skipped = [
                    GateResult(id=gid, status="skip", duration_ms=duration,
                               details="skipped_depleted", repro_cmd=repro)
                    for gid, duration in (
                        (f"voice-v2-trial-{trial_idx}", trial_ms),
                        ("voice-live-v2-trials", (time.perf_counter() - t0) * 1000.0),
                    )
                ]
                return [*trial_gates, *skipped], [], {
                    "skip_reason": "skipped_depleted", "trials": trials, "trials_completed": trial_idx - 1,
                }, {}
            artifacts = [str(report_path)] if report_path.is_file() else []
            trial_gates.append(
                GateResult(
                    id=f"voice-v2-trial-{trial_idx}",
                    status="blocked",
                    duration_ms=trial_ms,
                    details=f"blocked: {reason}",
                    repro_cmd=shlex.join(cmd),
                    artifacts=artifacts,
                )
            )
            agg_gate = GateResult(
                id="voice-live-v2-trials",
                status="blocked",
                duration_ms=(time.perf_counter() - t0) * 1000.0,
                details=f"blocked on trial {trial_idx}/{trials}: {reason}",
                repro_cmd=repro,
                artifacts=artifacts,
            )
            return (
                [*trial_gates, agg_gate],
                [{"trial": trial_idx, "invariant": "live_eval_blocked", "details": reason}],
                {
                    "blocked": True,
                    "blocked_reason": reason,
                    "trials": trials,
                    "trials_completed": trial_idx,
                },
                {},
            )
        # A trial gate fails directly only on harness crash / missing report / hard-invariant
        # breach; per-scenario stochastic outcomes are aggregated across k trials by
        # `voice-live-v2-trials` (pass^k >= 0.85 and pass@k == 1.0 per scenario).
        trial_hard_bad: list[str] = []
        if trial_rep is None:
            trial_hard_bad.append("invalid v2-report.json" if invalid_trial_report else "missing v2-report.json")
        else:
            for inv_name in HARD_INVARIANT_ALIASES:
                val = _extract_hard_metric(trial_rep, inv_name)
                if val is None or not math.isfinite(val) or val != 0.0:
                    trial_hard_bad.append(f"{inv_name}={val}")
        qa_failed_hard_gates: list[str] = []
        qa_sc: dict[str, Any] = {}
        try:
            qa_sc = _load_health_json(res.stdout) if (res.stdout or "").strip().startswith("{") else {}
            for qg in qa_sc.get("gates") or []:
                if (
                    isinstance(qg, dict)
                    and qg.get("status") != "pass"
                    and qg.get("id")
                    in (
                        "v2-zero-db-silence",
                        "v2-resumption-stability",
                        "v2-no-self-barge-in",
                        "v2-zero-false-wakes",
                        "v2-voice-consistency",
                        "v2-ttfa-p95",
                        "v2-he-ttfa-p95",
                    )
                ):
                    qa_failed_hard_gates.append(f"{qg['id']}: {qg.get('details', 'fail')}")
        except ValueError:
            qa_failed_hard_gates.append("invalid voice-bench JSON")
        if trial_rep is not None:
            consumed = [path for path in manifest_paths if path.is_file()]
            try:
                manifest = json.loads(consumed[0].read_text(encoding="utf-8")) if len(consumed) == 1 else None
            except (OSError, ValueError):
                manifest = None
            trial_manifests.append(manifest if isinstance(manifest, dict) else {})
        trial_ok = (trial_rep is not None) and (not trial_hard_bad) and (not qa_failed_hard_gates)
        trial_sess = (trial_rep or {}).get("sessions") or []
        sess_passed = sum(1 for s in trial_sess if isinstance(s, dict) and s.get("passed"))
        trial_detail = (
            f"sessions={sess_passed}/{len(trial_sess)}, hard_breaches=0"
            if trial_ok
            else "; ".join([*trial_hard_bad, *qa_failed_hard_gates])
            or _tail_line((res.stderr or "") + "\n" + (res.stdout or ""), f"exit {res.returncode}")
        )
        trial_gates.append(
            GateResult(
                id=f"voice-v2-trial-{trial_idx}",
                status="pass" if trial_ok else "fail",
                duration_ms=trial_ms,
                details=trial_detail,
                repro_cmd=shlex.join(cmd),
                artifacts=[str(report_path)] if report_path.is_file() else [],
            )
        )
        if (res.returncode or not trial_sess or sess_passed != len(trial_sess)
                or str((trial_rep or {}).get("status", "")).lower() in ("fail", "failed", "error")):
            deferred_failures.append(trial_gates[-1])

    agg_gate, hard_failures, stochastic_rates, cand_metrics = aggregate_stochastic_v2_trials(
        trial_reports,
        baseline=baseline,
        trials=trials,
        repro_cmd=repro,
        trial_manifests=trial_manifests,
    )
    agg_gate.duration_ms = (time.perf_counter() - t0) * 1000.0
    return [*trial_gates, agg_gate], hard_failures, stochastic_rates, cand_metrics


def evaluate_soak_health_report(
    health_data: dict[str, Any],
    *,
    baseline: dict[str, Any],
    unit: str,
    since: str,
    repro_cmd: str,
) -> tuple[GateResult, list[dict[str, Any]], dict[str, Any]]:
    """Evaluate production `quackctl health --since <window> --json` output for hard violations and SHA regressions."""
    audio_cfg = baseline.get("audio_thresholds") or {}
    max_soak_duty = float(audio_cfg.get("max_soak_wake_eval_duty_p95_pct", 25.0))
    max_soak_total_cpu = float(
        audio_cfg.get("max_soak_wake_total_cpu_p95_pct", DEFAULT_MAX_SOAK_WAKE_TOTAL_CPU_P95_PCT)
    )
    max_soak_sub2s = int(
        audio_cfg.get("max_soak_sub2s_local_vad_barge_in_count", DEFAULT_MAX_SOAK_SUB2S_BARGE_IN)
    )
    counters = health_data.get("counters") if isinstance(health_data.get("counters"), dict) else health_data
    metrics_blk = health_data.get("metrics") if isinstance(health_data.get("metrics"), dict) else {}

    def _get_opt_num(src_obj: dict[str, Any], *keys: str) -> float | None:
        sources = (src_obj,)
        if src_obj is health_data:
            sources = (health_data, counters, metrics_blk)
        for key in keys:
            for src in sources:
                val = src.get(key)
                if isinstance(val, (int, float)) and not isinstance(val, bool):
                    return float(val)
        return None

    def _get_num(src_obj: dict[str, Any], *keys: str) -> float:
        found = _get_opt_num(src_obj, *keys)
        return found if found is not None else 0.0

    count_sources = (health_data, counters, metrics_blk)
    hard_failures: list[dict[str, Any]] = []

    def voice_window(report, prefix=""):
        # The report covers --since. Nested diagnostics counters span the process.
        turns = _required_counter((report,), ("total_turns",))
        if turns is None and (not prefix or "total_turns" in report):
            hard_failures.append({"invariant": prefix + "total_turns", "observed": None, "expected": "valid count"})
        warnings = report.get("warnings", [])
        if not isinstance(warnings, list) or any(
            not isinstance(w, dict) or not isinstance(w.get("code"), str) for w in warnings
        ):
            hard_failures.append({"invariant": prefix + "health_warnings", "observed": None, "expected": "warning list"})
        else:
            codes = {w["code"] for w in warnings}
            for code in ("local_ttfa_p95_slow", "ttfa_p95_slow"):
                if code in codes:
                    hard_failures.append({"invariant": prefix + code, "observed": True, "expected": False})
        return turns

    total_turns = voice_window(health_data)

    def _get_count(name: str, *, required: bool = False) -> int | None:
        aliases = SOAK_COUNTER_ALIASES[name]
        value = _required_counter(count_sources, aliases)
        if value is None and (required or any(key in src for src in count_sources for key in aliases)):
            hard_failures.append({"invariant": name, "observed": None, "expected": "consistent unsigned 64-bit count"})
        return value

    self_echo = _get_count("self_echo")
    pcm_drop = _get_count("pcm24k_zero_dropout")
    wake_duty_p95 = _get_num(health_data, "wake_eval_duty_p95_pct")
    wake_total_cpu_p95 = _get_opt_num(health_data, "wake_total_cpu_p95_pct", "eval_total_cpu_pct")
    wedged_resume = _get_count("wedged_resume_without_transcript")
    query_pre_post = _get_count("query_pre_post_speech_turns")

    if self_echo:
        hard_failures.append({"invariant": "self_echo", "observed": self_echo, "expected": 0})
    if pcm_drop:
        hard_failures.append({"invariant": "pcm24k_zero_dropout", "observed": pcm_drop, "expected": 0})
    if wake_duty_p95 > max_soak_duty:
        hard_failures.append(
            {"invariant": "wake_eval_duty_p95_pct", "observed": wake_duty_p95, "expected": f"<={max_soak_duty}"}
        )
    if wake_total_cpu_p95 is not None and (not math.isfinite(wake_total_cpu_p95) or wake_total_cpu_p95 > max_soak_total_cpu):
        hard_failures.append(
            {
                "invariant": "wake_total_cpu_p95_pct",
                "observed": wake_total_cpu_p95,
                "expected": f"<={max_soak_total_cpu}",
            }
        )
    if wedged_resume:
        hard_failures.append(
            {"invariant": "wedged_resume_without_transcript", "observed": wedged_resume, "expected": 0}
        )
    channel_limits = {
        "audible_empty_said_reply_count": 1,
        "pre_post_duplicate_audio_turns": 1,
        "duplicate_same_turn_tool_count": 1,
        "sub2s_local_vad_barge_in_count": max_soak_sub2s,
    }
    channel_counts: dict[str, int | None] = {}
    for name, limit in channel_limits.items():
        value = _get_count(name, required=True)
        channel_counts[name] = value
        if value is not None and value >= limit:
            hard_failures.append({"invariant": name, "observed": value, "expected": 0 if limit == 1 else f"<{limit}"})
    # `query_pre_post_speech_turns` is tracked as telemetry/warning (aligned with `health.rs`) so
    # substantive compound query turns do not false-fail hard release gates.
    aec_active_turns = _get_opt_num(health_data, "aec_active_turns")
    aec_active_missing_erle = _get_opt_num(health_data, "aec_active_missing_erle_turns")
    aec_erle_samples = _get_opt_num(health_data, "aec_erle_sample_count")
    if aec_active_missing_erle is not None and aec_active_missing_erle > 0:
        hard_failures.append(
            {
                "invariant": "aec_active_missing_erle_turns",
                "observed": aec_active_missing_erle,
                "expected": 0,
            }
        )
    elif (
        aec_active_turns is not None
        and aec_active_turns > 0
        and aec_erle_samples is not None
        and aec_erle_samples == 0
    ):
        hard_failures.append(
            {
                "invariant": "aec_erle_sample_count",
                "observed": 0,
                "expected": ">0 for active AEC turns",
            }
        )

    eos_stats = extract_language_eos_stats(health_data)
    # Trace EOS timestamps include the utterance. The latency budget applies to
    # the delay from local VAD's endpoint to the server endpoint.
    eos_drag_stats = extract_language_eos_stats(health_data, field="eos_drag")
    hard_failures.extend(check_language_eos_budgets(eos_drag_stats, baseline, field="eos_drag"))

    raw_hard_viols = health_data.get("hard_violations")
    if isinstance(raw_hard_viols, list):
        seen_invs = {f.get("invariant") for f in hard_failures}
        for viol in raw_hard_viols:
            if isinstance(viol, dict):
                code = str(viol.get("code") or "health_hard_violation")
                if code not in seen_invs:
                    hard_failures.append(
                        {
                            "invariant": code,
                            "observed": viol.get("count", 1),
                            "expected": 0,
                            "details": str(viol.get("message") or code),
                        }
                    )
                    seen_invs.add(code)
    if str(health_data.get("status") or "").lower() == "fail" and not hard_failures:
        hard_failures.append({"invariant": "quackctl_health_status", "observed": "fail", "expected": "pass"})

    # Multi-SHA candidate vs previous SHA diff when multiple SHAs are present in soak report.
    # NEVER order `by_git_sha` lexically (e.g. `7ddbc07d` < `d487b2f7` would invert history!).
    # Resolve order via: (1) explicit `previous_sha`/`candidate_sha`, (2) ordered list (`by_sha`),
    # (3) per-SHA timestamps (`latest_recorded_at` / `last_seen_at` / `generated_at`), or
    # (4) local `git merge-base --is-ancestor` ancestry. If order is ambiguous, emit telemetry
    # without hard-failing inverted diffs.
    sha_diff: dict[str, Any] = {}
    sha_entries: list[dict[str, Any]] = []
    sha_rollups: list[dict[str, Any]] = []
    sha_order_resolved = False
    by_git_sha = health_data.get("by_git_sha")
    if isinstance(by_git_sha, dict):
        raw_map: dict[str, dict[str, Any]] = {}
        for sha_key, entry in by_git_sha.items():
            if isinstance(entry, dict):
                sha_rollups.append(entry)
                sid = str(entry.get("git_sha") or sha_key)
                raw_map[sid] = {"git_sha": sid, **entry}
        exp_prev = health_data.get("previous_sha")
        exp_cand = health_data.get("candidate_sha")
        if (
            isinstance(exp_prev, str)
            and isinstance(exp_cand, str)
            and exp_prev in raw_map
            and exp_cand in raw_map
            and exp_prev != exp_cand
        ):
            sha_entries = [raw_map[exp_prev], raw_map[exp_cand]]
            sha_order_resolved = True
        elif len(raw_map) >= 2:
            _rfc3339_re = re.compile(
                r"\A([0-9]{4})-([0-9]{2})-([0-9]{2})[Tt ]([0-9]{2}):([0-9]{2}):([0-9]{2})(?:\.([0-9]+))?(?:([Zz])|([+-])([0-9]{2}):([0-9]{2}))\Z",
                re.ASCII,
            )
            _utc_epoch_naive = datetime(1970, 1, 1)

            def _parse_rfc3339_instant(raw_ts: str | None) -> tuple[int, str] | None:
                if not isinstance(raw_ts, str) or not raw_ts:
                    return None
                m = _rfc3339_re.match(raw_ts)
                if not m:
                    return None
                year, month, day, hour, minute, second = (int(m.group(i)) for i in range(1, 7))
                frac = m.group(7)
                if m.group(8) is not None:
                    offset_secs = 0
                else:
                    sign = 1 if m.group(9) == "+" else -1
                    off_h, off_m = int(m.group(10)), int(m.group(11))
                    if off_h > 23 or off_m > 59:
                        return None
                    offset_secs = sign * (off_h * 60 + off_m) * 60
                try:
                    dt_naive = datetime(year, month, day, hour, minute, second)
                except ValueError:
                    return None
                delta = dt_naive - _utc_epoch_naive
                whole_secs = delta.days * 86400 + delta.seconds - offset_secs
                return (whole_secs, frac.rstrip("0") if frac else "")

            def _has_sha_ts_field(item: dict[str, Any]) -> bool:
                return any(
                    item.get(k) is not None
                    for k in ("latest_recorded_at", "last_seen_at", "generated_at", "updated_at")
                )

            def _sha_ts_instant(item: dict[str, Any]) -> tuple[int, str] | None:
                for k in ("latest_recorded_at", "last_seen_at", "generated_at", "updated_at"):
                    v = item.get(k)
                    if v is not None:
                        return _parse_rfc3339_instant(v) if isinstance(v, str) else None
                return None

            def _resolve_git_commits(pool: list[dict[str, Any]]) -> list[tuple[str, dict[str, Any]]] | None:
                resolved: list[tuple[str, dict[str, Any]]] = []
                seen_commits: set[str] = set()
                for it in pool:
                    sha = str(it.get("git_sha") or "")
                    if not re.fullmatch(r"[0-9a-fA-F]{7,40}", sha):
                        return None
                    r = subprocess.run(
                        ["git", "rev-parse", "--verify", "--quiet", f"{sha}^{{commit}}"],
                        cwd=REPO_ROOT,
                        capture_output=True,
                        text=True,
                        check=False,
                    )
                    commit = r.stdout.strip()
                    if r.returncode != 0 or not commit or commit in seen_commits:
                        return None
                    seen_commits.add(commit)
                    resolved.append((commit, it))
                return resolved

            def _is_strict_ancestor(anc_commit: str, desc_commit: str) -> bool:
                if anc_commit == desc_commit:
                    return False
                r = subprocess.run(
                    ["git", "merge-base", "--is-ancestor", anc_commit, desc_commit],
                    cwd=REPO_ROOT,
                    capture_output=True,
                    check=False,
                )
                return r.returncode == 0

            def _unique_newest_commit(group: list[tuple[str, dict[str, Any]]]) -> tuple[str, dict[str, Any]] | None:
                best = group[0]
                for cand in group[1:]:
                    if _is_strict_ancestor(best[0], cand[0]):
                        best = cand
                for other in group:
                    if other[0] != best[0] and not _is_strict_ancestor(other[0], best[0]):
                        return None
                return best

            def _resolve_newest_one_by_ancestry(pool: list[dict[str, Any]]) -> dict[str, Any] | None:
                resolved = _resolve_git_commits(pool)
                if not resolved:
                    return None
                newest = _unique_newest_commit(resolved)
                return newest[1] if newest is not None else None

            def _resolve_newest_two_by_ancestry(pool: list[dict[str, Any]]) -> list[dict[str, Any]] | None:
                resolved = _resolve_git_commits(pool)
                if not resolved or len(resolved) < 2:
                    return None
                newest = _unique_newest_commit(resolved)
                if newest is None:
                    return None
                rest = [pair for pair in resolved if pair[0] != newest[0]]
                prev = _unique_newest_commit(rest)
                if prev is None:
                    return None
                return [prev[1], newest[1]]

            items = list(raw_map.values())
            ts_pairs = [(it, _sha_ts_instant(it)) for it in items]
            any_ts_field = any(_has_sha_ts_field(it) for it in items)
            if all(ts is not None for _, ts in ts_pairs):
                ts_pairs.sort(key=lambda pair: (pair[1], str(pair[0]["git_sha"])))  # type: ignore[arg-type]
                buckets: list[tuple[tuple[int, str], list[dict[str, Any]]]] = []
                for it, ts_val in ts_pairs:
                    assert ts_val is not None
                    if buckets and buckets[-1][0] == ts_val:
                        buckets[-1][1].append(it)
                    else:
                        buckets.append((ts_val, [it]))
                top_bucket = buckets[-1][1]
                if len(top_bucket) == 1:
                    prev_bucket = buckets[-2][1]
                    if len(prev_bucket) == 1:
                        sha_entries = [prev_bucket[0], top_bucket[0]]
                        sha_order_resolved = True
                    else:
                        prev_resolved = _resolve_newest_one_by_ancestry(prev_bucket)
                        if prev_resolved is not None:
                            sha_entries = [prev_resolved, top_bucket[0]]
                            sha_order_resolved = True
                        else:
                            sha_entries = [pair[0] for pair in ts_pairs]
                            sha_order_resolved = False
                else:
                    anc_pair = _resolve_newest_two_by_ancestry(top_bucket)
                    if anc_pair is not None:
                        sha_entries = anc_pair
                        sha_order_resolved = True
                    else:
                        sha_entries = [pair[0] for pair in ts_pairs]
                        sha_order_resolved = False
            elif not any_ts_field:
                anc_pair = _resolve_newest_two_by_ancestry(items)
                if anc_pair is not None:
                    sha_entries = anc_pair
                    sha_order_resolved = True
                else:
                    sha_entries = sorted(items, key=lambda it: str(it["git_sha"]))
                    sha_order_resolved = False
            else:
                # Partial or malformed timestamps: never discard known timestamps to run git
                # ancestry (which could invert a recorded rollback and claim order_resolved=True).
                untimestamped = sorted(
                    (it for it, ts in ts_pairs if ts is None),
                    key=lambda it: str(it["git_sha"]),
                )
                timestamped = sorted(
                    ((it, ts) for it, ts in ts_pairs if ts is not None),
                    key=lambda pair: (pair[1], str(pair[0]["git_sha"])),
                )
                sha_entries = untimestamped + [it for it, _ in timestamped]
                sha_order_resolved = False
    else:
        raw_list = health_data.get("by_sha") or health_data.get("shas") or health_data.get("versions")
        if isinstance(raw_list, list):
            sha_entries = [e for e in raw_list if isinstance(e, dict)]
            sha_rollups = sha_entries
            sha_order_resolved = len(sha_entries) >= 2
    for entry in sha_rollups:
        for name, aliases in SOAK_COUNTER_ALIASES.items():
            if any(key in entry for key in aliases) and _required_counter((entry,), aliases) is None:
                hard_failures.append({"invariant": f"sha_health_count:{name}", "observed": None, "expected": "consistent unsigned 64-bit count"})
    candidate_turns = None
    if len(sha_entries) >= 2:
        prev_sha = sha_entries[-2]
        cand_sha = sha_entries[-1]
        if sha_order_resolved:
            candidate_turns = voice_window(cand_sha, "candidate_")
        prev_id = str(prev_sha.get("git_sha") or prev_sha.get("sha") or "previous")
        cand_id = str(cand_sha.get("git_sha") or cand_sha.get("sha") or "candidate")
        metric_diffs: dict[str, Any] = {}
        warning_only_sha_metrics = frozenset({"query_pre_post_speech_turns"})
        for canonical_k, aliases in (
            ("self_echo", ("self_echo_count", "self_echo")),
            ("pcm24k_zero_dropout", ("pcm24k_zero_dropout_count", "pcm24k_zero_dropout")),
            ("wake_eval_duty_p95_pct", ("wake_eval_duty_p95_pct",)),
            ("wake_total_cpu_p95_pct", ("wake_total_cpu_p95_pct", "eval_total_cpu_pct")),
            (
                "wedged_resume_without_transcript",
                ("wedged_resume_without_transcript_count", "wedged_resume_without_transcript"),
            ),
            ("audible_empty_said_reply_count", ("audible_empty_said_reply_count", "audible_empty_said_reply")),
            ("pre_post_duplicate_audio_turns", ("pre_post_duplicate_audio_turns", "pre_post_duplicate_audio")),
            ("duplicate_same_turn_tool_count", ("duplicate_same_turn_tool_count", "duplicate_same_turn_tool")),
            ("sub2s_local_vad_barge_in_count", ("sub2s_local_vad_barge_in_count", "sub2s_local_vad_barge_in")),
            ("query_pre_post_speech_turns", ("query_pre_post_speech_turns", "query_pre_post_speech")),
        ):
            if canonical_k in SOAK_COUNTER_ALIASES:
                pv = _required_counter((prev_sha,), aliases)
                cv = _required_counter((cand_sha,), aliases)
            else:
                pv = _get_opt_num(prev_sha, *aliases)
                cv = _get_opt_num(cand_sha, *aliases)
            if pv is not None and cv is not None:
                d = round(cv - pv, 4)
                tol = 1.0 if canonical_k in ("wake_eval_duty_p95_pct", "wake_total_cpu_p95_pct") else 0
                regressed = cv > pv + tol
                metric_diffs[canonical_k] = {"previous": pv, "candidate": cv, "delta": d, "regressed": regressed}
                if regressed and sha_order_resolved and canonical_k not in warning_only_sha_metrics:
                    hard_failures.append(
                        {
                            "invariant": f"sha_regression:{canonical_k}",
                            "previous_sha": prev_id,
                            "candidate_sha": cand_id,
                            "observed": cv,
                            "previous": pv,
                        }
                    )
        prev_eos = extract_language_eos_stats(prev_sha, field="eos_drag")["flat_metrics"]
        cand_eos = extract_language_eos_stats(cand_sha, field="eos_drag")["flat_metrics"]
        for lang in TRACKED_EOS_LANGUAGES:
            ek = f"eos_drag_p95_ms_{lang}"
            pv = prev_eos.get(ek)
            cv = cand_eos.get(ek)
            if pv is not None and cv is not None:
                d = round(cv - pv, 4)
                regressed = cv > pv + 150.0
                metric_diffs[ek] = {"previous": pv, "candidate": cv, "delta": d, "regressed": regressed}
                if regressed and sha_order_resolved:
                    hard_failures.append(
                        {
                            "invariant": f"sha_regression:{ek}",
                            "previous_sha": prev_id,
                            "candidate_sha": cand_id,
                            "observed": cv,
                            "previous": pv,
                        }
                    )
        sha_diff = {
            "previous_sha": prev_id,
            "candidate_sha": cand_id,
            "order_resolved": sha_order_resolved,
            "metrics": metric_diffs,
        }

    soak_deltas = {
        "unit": unit,
        "since": since,
        "total_turns": total_turns,
        "candidate_turns": candidate_turns,
        "self_echo": self_echo,
        "pcm24k_zero_dropout": pcm_drop,
        "wake_eval_duty_p95_pct": wake_duty_p95,
        "wake_total_cpu_p95_pct": wake_total_cpu_p95,
        "wedged_resume_without_transcript": wedged_resume,
        **channel_counts,
        "query_pre_post_speech_turns": query_pre_post,
        "end_of_speech_by_language": {
            "by_language": eos_stats["by_language"],
            "he_vs_en_p50_ratio": eos_stats["he_vs_en_p50_ratio"],
            "he_vs_en_p95_ratio": eos_stats["he_vs_en_p95_ratio"],
        },
        "eos_drag_by_language": {
            "by_language": eos_drag_stats["by_language"],
            "he_vs_en_p50_ratio": eos_drag_stats["he_vs_en_p50_ratio"],
            "he_vs_en_p95_ratio": eos_drag_stats["he_vs_en_p95_ratio"],
        },
        "sha_diff": sha_diff,
    }
    ok = not hard_failures
    total_cpu_part = (
        f", wake_total_cpu_p95_pct={wake_total_cpu_p95}%"
        if wake_total_cpu_p95 is not None
        else ""
    )
    gate = GateResult(
        id="soak-production-health",
        status="fail" if not ok else "blocked" if 0 in (total_turns, candidate_turns) else "pass",
        duration_ms=0.0,
        details=(
            f"unit={unit}, since={since}, turns={total_turns}, candidate_turns={candidate_turns}, "
            f"self_echo={self_echo}, pcm24k_zero_dropout={pcm_drop}, "
            f"wake_eval_duty_p95_pct={wake_duty_p95}%{total_cpu_part}, "
            f"wedged_resume_without_transcript={wedged_resume}, "
            f"audible_empty={channel_counts['audible_empty_said_reply_count']}, "
            f"pre_post_dup={channel_counts['pre_post_duplicate_audio_turns']}, "
            f"dup_tool={channel_counts['duplicate_same_turn_tool_count']}, "
            f"sub2s_barge={channel_counts['sub2s_local_vad_barge_in_count']}, query_pre_post={query_pre_post}, "
            f"hard_failures={len(hard_failures)}"
        ),
        repro_cmd=repro_cmd,
    )
    return gate, hard_failures, soak_deltas


def _paired_runs(policy: dict, root: Path, reference_sha: str,
                 models: Collection[str] | None = None) -> list[dict]:
    """Score each model's recorded trials and prove which code produced them."""
    checks: list[dict] = []
    identity = None
    selected = tuple(dict.fromkeys(models)) if models else tuple(policy["D"]["MODELS"])

    def replayed(*span: str) -> bool:
        return any(policy["REPLAYED"].match(name) for name in policy["voice_changes"](REPO_ROOT, *span))

    for model in selected:
        try:
            sides = {side: next(iter(policy["read_runs"](root / model / side)))["git_sha"]
                     for side in ("reference", "candidate")}
            cmd = [sys.executable, "tools/quack-promotion-eval.py", "--json", "--git-sha", sides["candidate"],
                   "--client", str(root / "quackctl"), "--model", model,
                   "--reference", str(root / model / "reference"), "--candidate", str(root / model / "candidate")]
            proc = subprocess.run(cmd, cwd=REPO_ROOT, capture_output=True, timeout=90)
            data = _materialize_json_tree(_loads_strict_json(proc.stdout.decode()))
            if not isinstance(data.get("issues"), list) or not all(isinstance(s, str) for s in data["issues"]):
                raise ValueError
            invalid = []
            if "canary" not in data:
                invalid = data["issues"] or ["unreadable_comparison"]
            else:
                before = data["reference"]
                found = before["git_sha"], before["client_sha256"], data["fixtures"]
                if data["model"] != model or identity not in (None, found):
                    invalid.append("inconsistent_reference_or_fixtures")
                identity = found
                # Later commits that leave the replayed code alone do not expire a paid measurement.
                if replayed(sides["candidate"]):
                    invalid.append("measured_other_code")
                if replayed(reference_sha, sides["reference"]):
                    invalid.append("reference_is_not_the_household_build")
                if (not policy["same_lab"](REPO_ROOT, sides["reference"], sides["candidate"])
                        or not policy["same_lab"](REPO_ROOT, sides["candidate"], "HEAD")):
                    invalid.append("different_replay_instruments")
        # InvalidEvidence is defined by the policy module that runpy loaded.
        except (policy["InvalidEvidence"], StopIteration, AttributeError, KeyError, ValueError, TypeError,
                OSError, subprocess.TimeoutExpired):
            data, invalid = {"issues": ["unreadable_comparison"]}, ["unreadable_comparison"]
        checks.append(dict(id=model, invalid=invalid, comparison=data))
    return checks


def _deployment_context(args, head, reference):
    tiers = runpy.run_path(str(REPO_ROOT / "tools/lib/deploy_tiers.py"))
    policy = runpy.run_path(str(REPO_ROOT / "tools/quack-promotion-eval.py"))
    if _uncommitted():
        raise ValueError("commit changes before validating a deployment")
    level = args.deployment_tier
    bases = sorted({tiers["revision"](REPO_ROOT, base)[:12] for base in args.installed_build})
    ref = reference["git_sha"]
    try:
        tier, changes, replayed, errors = tiers["scope"](REPO_ROOT, policy, bases, head, ref, level)
    except policy["InvalidEvidence"] as exc:
        raise ValueError("unknown comparison revision") from exc
    if errors or tier > level:
        raise ValueError(", ".join(errors) or f"changes require at least Tier {tier}")
    models = list(dict.fromkeys(args.voice_model or policy["D"]["MODELS"]))
    validation = dict(tier=level, installed=bases, reused={}, with_os=args.with_os,
                      extra=tiers["additional_checks"](changes, level, args.with_os))
    budget = None
    if replayed or level == 4:
        if not args.voice_evidence:
            args.voice_evidence = tiers["discover"](REPO_ROOT, policy, models, head, args.voice_target)
        tiers["use_provenance"](args.voice_evidence)
        present, proposed, errors = tiers["inspect_pairs"](
            policy, _paired_runs, args.voice_evidence, ref, args.voice_target, models, level == 4)
        if errors:
            raise ValueError(", ".join(errors))
        if proposed["missing"]:
            if level < 3 or (level == 3 and not any(c["replayed"] for c in changes.values())):
                raise ValueError("missing prior measurements, reconcile the installed voice reference offline")
            budget = proposed
            # Never feed an absent model to the comparator as a failed attempt.
            args.voice_model = present or models
            if not present:
                args.voice_evidence = None
    else:
        args.voice_evidence = None
    return tiers, validation, models, budget


def _deployment_checks(context, head, run_checks):
    tiers, validation, _, _ = context
    level = validation["tier"]
    key = tiers["current_inputs"](REPO_ROOT, head, globals())
    record = tiers["cache_record"](REPO_ROOT, head, key)
    if record and (record["source"] == head or level == 1):
        validation.update(inputs=key, checksum=record["checksum"],
                          reused={name: record["source"] for name in tiers["REUSABLE"]})
        return [GateResult(**gate) for gate in record["gates"]]
    results = run_checks()
    if (key and all(g.status in ("pass", "known") for g in results) and not _uncommitted()
            and _current_git_sha() == head and key == tiers["current_inputs"](REPO_ROOT, head, globals())):
        tiers["save_checks"](head, key, [g.to_dict() for g in results])
    return results


def _mark_missing_pairs(promotion, context, gates):
    """Withhold authorization if a known failure already rules out the requested release."""
    _, validation, models, budget = context
    if not budget or not promotion.voice or promotion.status == "fail":
        return None
    if promotion.status == "blocked" and promotion.details != "Missing paired dialogue runs (--voice-evidence)":
        return None
    promotion.status = "blocked"
    promotion.voice.update(tier=None, done_met=False, models=models)
    if validation["tier"] == 4 and any(g.status != "pass" or g.shortfalls for g in gates):
        promotion.details = "Resolve offline shortfalls before spending on full qualification"
        return None
    promotion.details = "Missing paired evidence. Review the bounded trial plan before authorizing any calls."
    return budget


def run_promotion_gate(root: Path | None, *, reference: dict, target: str | None = None,
                       gates: Collection[GateResult] = (),
                       models: Collection[str] | None = None) -> GateResult:
    """Decide what this build has earned, offline and without credentials.

    `release` meets every agreed target across all configured voice models. `canary` fixes a declared
    complaint, or is declared maintenance, and loses nothing the household has. Restricting `models`
    explicitly caps the verdict at `canary` and records every unmeasured model as a shortfall. The fleet
    manifest names the displays that accept a canary, and the deployer checks that the display really
    runs the build this verdict compares with.
    """
    started = time.perf_counter()
    repro = ('python3 tools/quack-eval.py --gate household --voice-target "$complaint" '
             '--voice-evidence "$evidence" --json')
    policy = runpy.run_path(str(REPO_ROOT / "tools/quack-promotion-eval.py"))
    all_models = tuple(policy["D"]["MODELS"])
    selected_models = tuple(dict.fromkeys(models)) if models else all_models
    unknown_models = [m for m in selected_models if m not in all_models]
    omitted_models = [m for m in all_models if m not in selected_models]
    known, sha = reference["known_failures"], reference["git_sha"]
    shortfalls = sorted({item for gate in gates for item in gate.shortfalls}
                        | {f"{m} not measured" for m in omitted_models})
    fixed = sorted({name for gate in gates for name in gate.fixed} - set(shortfalls))
    problems = [f"known failure did not run: {name}" for name in sorted(set(known) - {*fixed, *shortfalls})]
    if unknown_models:
        problems.append(f"unknown voice model(s): {', '.join(unknown_models)}")
    try:
        changed = policy["voice_changes"](REPO_ROOT, sha)
        relabeled = policy["voice_changes"](REPO_ROOT, sha, reference["proofs_at"])
        edited = policy["edited_proofs"](REPO_ROOT, reference["proofs_at"], known)
    except policy["InvalidEvidence"]:
        return GateResult("voice-promotion", "blocked", 0, f"Household build {sha} or its proofs_at commit "
                          f"{reference['proofs_at']} is not in this checkout", repro)
    replayed = any(policy["REPLAYED"].match(name) for name in changed)
    pairs = _paired_runs(policy, root, sha, models=selected_models) if root is not None and not unknown_models else []
    for pair in pairs:
        if changed and not pair["invalid"] and pair["comparison"]["candidate"]["voice_target"] != target:
            pair["invalid"].append("measured_for_another_target")
    problems += [f"{pair['id']}: {', '.join(pair['invalid'])}" for pair in pairs if pair["invalid"]]
    if relabeled:
        problems.append(f"proofs_at has other voice code than {sha}")
    valid = pairs and not any(pair["invalid"] for pair in pairs)
    missing = False
    if (valid and not omitted_models and not shortfalls and not edited
            and all(pair["comparison"]["status"] == "pass" for pair in pairs)):
        tier, why = "release", "every agreed target met"
    elif not changed:
        tier, why = "canary", f"voice code unchanged since {sha}"
        if wrong := sorted(set(fixed) & set(known)):
            problems.append(f"Listed as failing on {sha}, yet passing on the same voice code: {', '.join(wrong)}")
    else:
        # The appliance replays prove a playback fix. Paired runs never execute that code, so a paired gain
        # there is noise. So is a gain from comparing a binary with itself.
        gains = {pair["id"]: pair["comparison"]["canary"]["improved"] for pair in pairs
                 if replayed and not pair["invalid"] and pair["comparison"]["comparison"] == "A/B"}
        lab_known = reference.get("lab_standin_known_failures") or {}
        proven = [name for name in fixed if name not in edited
                  and target == ("clunky" if name == "interruptions"
                                 else lab_known.get(name.removeprefix("lab-standin:"))
                                 if name.startswith("lab-standin:") else known.get(name))]
        where = [model for model, labels in gains.items() if target in labels] + proven
        tier, why = "canary", f"{target} improved over {sha}: {', '.join(where)}"
        missing = replayed and not pairs
        problems += [f"{pair['id']}: {', '.join(pair['comparison']['canary']['blockers'])}"
                     for pair in pairs if not pair["invalid"] and pair["comparison"]["canary"]["blockers"]]
        if unproven := sorted(set(shortfalls) & set(edited)):
            problems.append("Listed as failing on the household's build, but not recorded that way at proofs_at: "
                            + ", ".join(unproven))
        if target is None:
            problems.append("Declare what this voice change fixes (--voice-target), or that it is maintenance")
        elif target == "maintenance":
            why = f"maintenance, nothing lost since {sha}"
        elif not where and not missing:
            problems.append(f"{target} is no better than on {sha}" + (
                f". These replays changed since proofs_at and prove nothing: {', '.join(edited)}" if edited else ""))
        if missing:
            problems.append("Missing paired dialogue runs (--voice-evidence)")
    earned = None if problems else tier
    done_met = bool(
        earned == "release"
        and valid
        and not omitted_models
        and not shortfalls
        and not edited
        and all(
            pair["comparison"]["status"] == "pass" and pair["comparison"].get("done_met", True) is True
            for pair in pairs
        )
    )
    done_gaps: dict[str, Any] = {}
    if omitted_models:
        done_gaps["unmeasured_models"] = list(omitted_models)
    if shortfalls:
        done_gaps["shortfalls"] = list(shortfalls)
    if not pairs and not done_met:
        done_gaps["paired_evidence"] = "missing"
    model_gaps: dict[str, Any] = {}
    for pair in pairs:
        comp = pair["comparison"]
        if pair["invalid"]:
            model_gaps[pair["id"]] = {"invalid": list(pair["invalid"])}
        elif comp.get("status") != "pass" or comp.get("done_met", True) is not True:
            gaps = comp.get("done_gaps")
            model_gaps[pair["id"]] = (
                gaps if isinstance(gaps, dict) and gaps else {"issues": list(comp.get("issues") or [])}
            )
    if model_gaps:
        done_gaps["models"] = model_gaps

    checks = [
        dict(
            id=pair["id"],
            status=policy["pair_subcheck_status"](
                pair["comparison"], invalid=pair["invalid"], changed=bool(changed)
            ),
            done_met=(
                not pair["invalid"]
                and pair["comparison"].get("status") == "pass"
                and pair["comparison"].get("done_met", True) is True
            ),
            details=", ".join(pair["invalid"] or pair["comparison"]["issues"]) or "every agreed target met",
            comparison=pair["comparison"],
        )
        for pair in pairs
    ]
    gate_status = policy["promotion_verdict_status"](
        earned_tier=earned, done_met=done_met, unmeasured_models=omitted_models,
        problems=problems, missing=missing, voice_evidence=checks,
    )
    if problems:
        details = "; ".join(problems)
    elif gate_status == "pass":
        details = f"release: {why}"
    else:
        gap_parts: list[str] = []
        if omitted_models:
            gap_parts.append(f"unmeasured={','.join(omitted_models)}")
        for mid, mgap in model_gaps.items():
            keys = sorted(mgap.keys()) if isinstance(mgap, dict) else []
            gap_parts.append(f"{mid} unmet={','.join(keys)}")
        if not pairs:
            gap_parts.append("no paired DONE proof")
        non_unmeasured = [s for s in shortfalls if not s.endswith(" not measured")]
        if non_unmeasured:
            gap_parts.append("; ".join(non_unmeasured))
        details = f"canary-degraded: {why} [DONE unmet: {'; '.join(gap_parts) or 'targets unmet'}]"
    return GateResult(
        "voice-promotion", gate_status,
        (time.perf_counter() - started) * 1000, details, repro, subchecks=checks,
        voice=dict(tier=earned, done_met=done_met, reference=sha, target=target, changed=changed, replayed=replayed,
                   models=list(selected_models), unmeasured_models=omitted_models,
                   fixed=fixed, shortfalls=shortfalls, done_gaps=done_gaps))


def run_household_field_gate(unit: str, since: str) -> GateResult:
    """Stream the grader to the unit. Raw history and traces never cross SSH."""
    started = time.perf_counter()
    repro = f"python3 tools/quack-eval.py --gate soak --unit {shlex.quote(unit)} --since {shlex.quote(since)} --json"
    command = f"python3 -B - --household --state-dir /var/lib/quack --since {shlex.quote(since)} --json"
    grader = REPO_ROOT / "tools/quack-field-eval.py"
    expected = set(runpy.run_path(str(grader))["HOUSEHOLD_SIGNALS"])
    try:
        res = subprocess.run(["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "--", unit, command],
                             input=grader.read_bytes(),
                             capture_output=True, timeout=45)
        report = _materialize_json_tree(_loads_strict_json(res.stdout.decode()))
        signals = report["signals"]
        if (res.returncode not in (0, 1) or type(report["turns"]) is not int or report["turns"] <= 0
                or report["status"] not in ("clear", "fail", "blocked")
                or not isinstance(signals, dict) or set(signals) != expected
                or not all(type(n) is int and n >= 0 for n in signals.values())):
            raise ValueError
        passed = res.returncode == 0 and report["status"] == "clear" and not any(signals.values())
        status = "pass" if passed else "blocked" if report["status"] == "blocked" else "fail"
        details = f"{report['turns']} turns, " + (", ".join(f"{k}={v}" for k,v in signals.items() if v)
                                                   or report["status"])
    except (KeyError, OSError, ValueError, TypeError, subprocess.TimeoutExpired):
        status, details = "blocked", "Missing or invalid on-device household evidence"
    return GateResult("household-field", status, (time.perf_counter()-started)*1000, details, repro)


def run_soak_gate(
    unit: str,
    *,
    since: str,
    export_failures_dir: str | None,
    baseline: dict[str, Any],
) -> tuple[GateResult, list[dict[str, Any]], dict[str, Any]]:
    """Query remote `/opt/quack/quackctl health --since <since> --json` over read-only SSH."""
    t0 = time.perf_counter()
    repro = f"python3 tools/quack-eval.py --gate soak --unit {shlex.quote(unit)} --since {shlex.quote(since)} --json"
    remote_cmd = f"/opt/quack/quackctl health --since {shlex.quote(since)} --json"
    res = subprocess.run(
        ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "--", unit, remote_cmd],
        cwd=REPO_ROOT,
        capture_output=True,
        text=True,
        timeout=30,
        check=False,
    )
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    if res.returncode != 0:
        err = _tail_line((res.stderr or "") + "\n" + (res.stdout or ""), f"exit {res.returncode}")
        gate = GateResult(
            id="soak-production-health",
            status="fail",
            duration_ms=elapsed_ms,
            details=f"remote quackctl health failed (rc={res.returncode}): {err}",
            repro_cmd=repro,
        )
        return gate, [{"invariant": "soak_ssh_health", "details": gate.details}], {}

    try:
        health_data = _load_health_json(res.stdout)
    except ValueError as exc:
        gate = GateResult(
            id="soak-production-health",
            status="fail",
            duration_ms=elapsed_ms,
            details=f"invalid remote quackctl health JSON: {exc}",
            repro_cmd=repro,
        )
        return gate, [{"invariant": "soak_health_json", "details": gate.details}], {}

    gate, hard_failures, soak_deltas = evaluate_soak_health_report(
        health_data,
        baseline=baseline,
        unit=unit,
        since=since,
        repro_cmd=repro,
    )
    gate.duration_ms = elapsed_ms

    if export_failures_dir:
        out_dir = Path(export_failures_dir).resolve()
        out_dir.mkdir(parents=True, exist_ok=True)
        tmp_health = out_dir / ".soak-health-raw.json"
        tmp_health.write_text(_dumps_strict_json(health_data, indent=2) + "\n", encoding="utf-8")
        try:
            subprocess.run(
                [
                    sys.executable,
                    "tools/quack-qa.py",
                    "harvest",
                    "--health-file",
                    str(tmp_health),
                    "--since",
                    since,
                    "--out-dir",
                    str(out_dir),
                    "--json",
                ],
                cwd=REPO_ROOT,
                capture_output=True,
                text=True,
                check=False,
            )
            idx = out_dir / "failure-fixtures.json"
            if idx.is_file():
                gate.artifacts.append(str(idx))
        finally:
            tmp_health.unlink(missing_ok=True)
    return gate, hard_failures, soak_deltas


def build_eval_scorecard_v2(
    *,
    gate_label: str,
    scope_label: str | None,
    gates: list[GateResult],
    git_sha: str,
    baseline_sha: str,
    deltas_vs_baseline: dict[str, Any],
    hard_failures: list[dict[str, Any]],
    stochastic_rates: dict[str, Any],
    repro_cmd: str,
    total_ms: float,
    status_override: str | None = None,
    blocked_reason: str | None = None,
    canary_allowed: bool | None = None,
) -> dict[str, Any]:
    passed = sum(1 for g in gates if g.status == "pass")
    canary_degraded = sum(1 for g in gates if g.status == "canary-degraded")
    skipped = sum(1 for g in gates if g.status == "skip")
    failed = sum(1 for g in gates if g.status == "fail")
    blocked = sum(1 for g in gates if g.status == "blocked")
    known = sum(1 for g in gates if g.status == "known")
    voice = next((g.voice for g in gates if g.voice), None)
    _, promo_ev_failed = _validate_promotion_evidence(gates)
    voice_degraded = bool(
        canary_degraded > 0 or promo_ev_failed
        or (isinstance(voice, dict) and (voice.get("tier") != "release" or voice.get("done_met") is not True or bool(voice.get("unmeasured_models"))))
    )
    hard_ok = ((passed > 0 or canary_degraded > 0 or known > 0) and failed == 0 and blocked == 0 and not hard_failures)
    overall_ok = (passed > 0 and hard_ok and not voice_degraded)
    resolved_blocked_reason = blocked_reason
    if not resolved_blocked_reason and isinstance(stochastic_rates, dict):
        raw_br = stochastic_rates.get("blocked_reason")
        if isinstance(raw_br, str) and raw_br.strip():
            resolved_blocked_reason = raw_br.strip()
    if not resolved_blocked_reason:
        for g in gates:
            if g.status == "blocked":
                resolved_blocked_reason = g.details.removeprefix("blocked: ").strip()
                break
    non_block_hard_failures = any(
        not (isinstance(f, dict) and f.get("invariant") == "live_eval_blocked") for f in hard_failures
    )
    if status_override is not None:
        # Defense-in-depth: never emit top-level "pass" when voice DONE targets are unmet or models are unmeasured.
        status = "canary-degraded" if (status_override == "pass" and voice_degraded) else status_override
    else:
        status = (
            "pass"
            if overall_ok
            else (
                "canary-degraded"
                if hard_ok and voice_degraded
                else (
                    "known"
                    if hard_ok and known > 0 and passed == 0
                    else ("blocked" if blocked > 0 and failed == 0 and not non_block_hard_failures else "fail")
                )
            )
        )
    envelope: dict[str, Any] = {
        "schema_version": 2,
        "suite": "quack-eval",
        "gate": gate_label,
        "scope": scope_label or gate_label,
        "status": status,
        "git_sha": git_sha,
        "baseline_sha": baseline_sha,
        "deltas_vs_baseline": deltas_vs_baseline,
        "hard_failures": hard_failures,
        "stochastic_rates": stochastic_rates,
        "passed": passed,
        "canary_degraded": canary_degraded,
        "known": known,
        "skipped": skipped,
        "failed": failed,
        "blocked": blocked,
        "total_ms": round(total_ms, 2),
        "gates": [g.to_dict() for g in gates],
        "repro_cmd": repro_cmd,
    }
    if voice is not None:
        envelope["voice"] = voice
        envelope["done_met"] = voice.get("done_met") is True
    if canary_allowed is not None:
        envelope["canary_allowed"] = canary_allowed
    if resolved_blocked_reason:
        envelope["blocked_reason"] = resolved_blocked_reason
    return envelope


def run_verdict_selftest(as_json: bool = False) -> int:
    from unittest.mock import patch
    t_st = time.perf_counter()

    def metric(n, ms=0.):
        return dict(count=n, samples_ms=[ms] * n, p50_ms=ms, p95_ms=ms, max_ms=ms)

    quiet = dict(self_barge_in_count=0, hw_nonzero_samples=0)
    card = dict(**quiet, schema_version=1, suite="quack-duplex-scorecard", mode="offline",
                gates_passed=True, failed_gates=[],
                scenarios=[dict(**quiet, name=name, passed=True, overlap_ms=0)
                           for name in sorted(OFFLINE_DUPLEX_SCENARIOS)],
                **{key:metric(n) for key, n in OFFLINE_DUPLEX_COUNTS.items()})

    def interrupted(ms, missed=0, real=0):
        return dict(barge_in_cutoff_ms=metric(3 + OFFLINE_INTERRUPTIONS - missed, ms), interruption_sweep=dict(
            attempted=OFFLINE_INTERRUPTIONS, missed=missed, missed_at=["quiet:30"] * missed),
            measured_room_sweep=dict(attempted=39, missed=real, missed_at=["kitchen:30"] * real))

    card.update(interrupted(0.))
    with tempfile.TemporaryDirectory() as td:
        path = Path(td) / "duplex-scorecard.json"
        for change in ({}, dict(scenarios=card["scenarios"][1:]), dict(barge_in_cutoff_ms=metric(0)),
                       dict(eos_to_first_audio_ms=dict(metric(1), samples_ms=[5000.])), dict(mode="live")):
            path.write_text(json.dumps(dict(card, **change)))
            observed = _parse_duplex_scorecard_gate("voice-duplex-scorecard", path, run_rc=0,
                                                    duration_ms=0, run_tail="", repro_cmd="")
            if observed.status != ("fail" if change else "pass"):
                raise AssertionError(f"duplex scorecard coverage: {observed}")
        # The household's own interruptions cap a candidate. They never lower the target.
        def judge(household: dict[str, list[float]]) -> GateResult:
            return _parse_duplex_scorecard_gate("voice-duplex-scorecard", path, run_rc=0, duration_ms=0,
                                                run_tail="", repro_cmd="", household=household)

        slow, quick = {"p95_ms": [520., 580.], "missed": [1, 2], "measured_missed": [18, 19]}, {"p95_ms": [100., 100.], "missed": [0, 0]}
        for real, household, expected in ((21, slow, "known"), (22, slow, "fail"), (3, quick, "fail"), (0, slow, "pass")):
            path.write_text(json.dumps(dict(card, **interrupted(270., real=real))))
            if (got := judge(household)).status != expected:
                raise AssertionError(f"{real} missed in the measured room against {household}: {got}")
        near = {"p95_ms": [280., 300.], "missed": [0, 0]}
        for ms, missed, household, expected, better in (
                (280., 0, near, "pass", False), (300., 0, near, "known", False), (320., 0, near, "fail", False), (280., 1, near, "fail", False),
                (236., 0, {**near, "mean_ms": [223, 226]}, "pass", True), (241., 0, {**near, "mean_ms": [223, 226]}, "fail", False),
                (280., 0, HOUSEHOLD_DONE, "pass", False), (300., 0, HOUSEHOLD_DONE, "fail", False), (270., 0, quick, "pass", False), (580., 2, slow, "known", False), (500., 1, slow, "known", False),
                (480., 1, slow, "known", True), (580., 0, slow, "known", True), (600., 0, slow, "fail", False), (270., 3, slow, "fail", False), (270., 0, slow, "pass", True)):
            path.write_text(json.dumps(dict(card, **interrupted(ms, missed))))
            observed = judge(household)
            if (observed.status, observed.fixed) != (expected, ["interruptions"] if better else []) or (observed.status == "pass") != (not observed.shortfalls):
                raise AssertionError(f"interruptions {ms} ms, {missed} missed, against {household}: {observed}")
        for hidden in (dict(interruption_sweep=None), dict(barge_in_cutoff_ms=metric(3, 100.)), dict(interruption_sweep=dict(attempted=OFFLINE_INTERRUPTIONS, missed=0, missed_at=["quiet:30"]))):
            path.write_text(json.dumps(dict(card, **{**interrupted(100.), **hidden})))
            if judge({"p95_ms": [500., 500.], "missed": [9, 9]}).status != "fail":
                raise AssertionError(f"a missed interruption was hidden: {hidden}")

    # Only failures the household already lives with are tolerated, and only when every binary reported.
    def cargo(failed: tuple[str, ...], passed: tuple[str, ...] = ("a::green",), extra: str = "") -> str:
        lines = ["     Running unittests src/lib.rs (/target/debug/deps/quack-1)"]
        lines += [f"test {name} ... ok" for name in passed] + [f"test {name} ... FAILED" for name in failed]
        if failed:
            lines += ["", "failures:", "", f"---- {failed[0]} stdout ----", "    a::decoy", "", "failures:",
                      *(f"    {name}" for name in failed)]
        verdict = "FAILED" if failed else "ok"
        lines += ["", f"test result: {verdict}. {len(passed)} passed; {len(failed)} failed; 0 ignored; "
                      "0 measured; 0 filtered out; finished in 0.10s", extra]
        return "\n".join(lines)

    listed = {"a::red": "unannounced", "b::red": "compound"}
    for output, expected in (
        (cargo(("a::red",), ("b::red",)), (True, ["a::red"], ["b::red"])),
        (cargo((), ("a::red", "b::red")), (True, [], ["a::red", "b::red"])),
        (cargo(("a::red",)) + "\n" + cargo(("b::red",)), (True, ["a::red", "b::red"], [])),
        (cargo(("a::red", "a::new")), (False, ["a::red"], [])),
        (cargo(("a::red",)).replace("1 failed;", "2 failed;"), (False, ["a::red"], [])),
        (cargo(("a::red",), extra="     Running tests/b.rs (/target/debug/deps/b-1)"), (False, ["a::red"], [])),
        ("error: could not compile `quack`", (False, [], [])),
        (cargo(("a::red",), ("b::red",)).replace("b::red ... ok", "b::red ... ignored, too slow"), (True, ["a::red"], [])),
        (cargo(("a::red",)) + "\nprocess didn't exit successfully (signal: 11, SIGSEGV)", (False, ["a::red"], [])),
    ):
        if _known_failures(output, listed) != expected:
            raise AssertionError(f"known failures: {_known_failures(output, listed)}, expected {expected}")
    case = "quack_bridge::voice::capture_tests::household_contract_stop_music_then_cow"
    broken = cargo((case,), VOICE_REGRESSIONS["room-voice-replays"][3:])
    healthy = cargo((), VOICE_REGRESSIONS["quack-agent-core-lib"])
    for output, accepted, expected in ((broken, {case: "compound"}, "fail"), (broken, {}, "fail"),
                                       (cargo((case,), tuple(set(VOICE_REGRESSIONS["room-voice-replays"]) - {case})),
                                        {case: "compound"}, "known")):
        runs = [(subprocess.CompletedProcess([], int("FAILED" in text), text, ""), None) for text in (healthy, output)]
        with patch(__name__ + "._run_quack_cargo", side_effect=runs):
            gate = run_core_lib_tests_gate(regressions_only=True, known=accepted)
        if gate.status != expected or (expected == "known") != (gate.shortfalls == [case]
                                                                and {c["status"] for c in gate.subchecks} == {"pass", "known"}):
            raise AssertionError(f"regression gate with a known failure: {gate}")

    # A build ships as unchanged, as better than the household's build, as maintenance, or as finished.
    policy = runpy.run_path(str(REPO_ROOT / "tools/quack-promotion-eval.py"))
    household = dict(git_sha="a" * 12, proofs_at="b" * 12, known_failures=listed)
    red = GateResult("t", "known", 0, "", "", shortfalls=["a::red", "b::red", "interruption p95 400 ms"])
    half = GateResult("t", "known", 0, "", "", shortfalls=["b::red"], fixed=["a::red"])
    quicker = GateResult("t", "known", 0, "", "", shortfalls=["a::red", "b::red"], fixed=["interruptions"])
    green = GateResult("t", "pass", 0, "", "", fixed=["a::red", "b::red"])
    bridge, agent = "crates/quack/src/quack_bridge/voice.rs", "crates/quack-agent/src/voice.rs"

    def pair(status="fail", improved=(), blockers=(), invalid=(), kind="A/B", measured="slow"):
        issues = list(blockers) if status == "pass" else (list(blockers) or ["family_simple_completion"])
        return dict(id="model", invalid=list(invalid), comparison=dict(
            status=status, done_met=(status == "pass"),
            done_gaps={} if status == "pass" else {"family_simple_completion": {"actual": 0.73, "target": 0.98, "gap": 0.25}},
            issues=issues, comparison=kind, candidate=dict(voice_target=measured),
            canary=dict(improved=list(improved), blockers=list(blockers))))

    gain, upkeep = pair(improved=["slow"]), pair(measured="maintenance")
    for label, changed, gate, target, pairs, expected in (
        ("unchanged voice", [], red, None, None, ("canary-degraded", "canary")),
        ("unchanged voice ignores noisy pairs", [], red, None, [pair(blockers=["lost_case"])], ("canary-degraded", "canary")),
        ("a listed failure passes on unchanged voice", [], half, None, None, ("fail", None)),
        ("appliance fix proven by its replay", [bridge], half, "unannounced", None, ("canary-degraded", "canary")),
        ("appliance fix for something else", [bridge], half, "compound", None, ("fail", None)),
        ("quicker interruptions", [bridge], quicker, "clunky", None, ("canary-degraded", "canary")),
        ("voice change without a claim", [bridge], half, None, None, ("fail", None)),
        ("appliance maintenance", [bridge], red, "maintenance", None, ("canary-degraded", "canary")),
        ("a paired gain the pairs cannot see", [bridge], red, "slow", [gain], ("fail", None)),
        ("model change without paid evidence", [agent], half, "unannounced", None, ("blocked", None)),
        ("model maintenance without paid evidence", [agent], red, "maintenance", None, ("blocked", None)),
        ("model maintenance that loses nothing", [agent], red, "maintenance", [upkeep], ("canary-degraded", "canary")),
        ("model maintenance that loses a case", [agent], red, "maintenance",
         [pair(blockers=["lost_case"], measured="maintenance")], ("fail", None)),
        ("model change that helps", [agent], red, "slow", [gain], ("canary-degraded", "canary")),
        ("a binary compared with itself", [agent], red, "slow", [pair(improved=["slow"], kind="A/A")], ("fail", None)),
        ("one model gains, the other holds", [agent], red, "slow", [pair(), gain], ("canary-degraded", "canary")),
        ("one model gains, the other loses", [agent], red, "slow", [pair(blockers=["lost_case"]), gain], ("fail", None)),
        ("a claim made after measuring", [agent], red, "misheard", [pair(improved=["slow", "misheard"])], ("fail", None)),
        ("evidence from other code", [agent], red, "slow",
         [pair(improved=["slow"], invalid=["measured_other_code"])], ("fail", None)),
        ("every target met", [agent], green, "slow", [pair("pass")], ("pass", "release")),
        ("targets met with a red replay", [agent], half, "unannounced", [pair("pass", measured="unannounced")],
         ("canary-degraded", "canary")),
        ("a known failure that never ran", [], GateResult("t", "pass", 0, "", "", shortfalls=["a::red"]), None, None,
         ("fail", None)),
    ):
        with (patch("runpy.run_path", return_value={
                  **policy, "edited_proofs": lambda *_: [],
                  "voice_changes": lambda _, base, head=None, files=changed: [] if head else files}),
              patch(__name__ + "._paired_runs", return_value=json.loads(json.dumps(pairs or [])))):
            verdict = run_promotion_gate(Path("evidence") if pairs else None, reference=household,
                                         target=target, gates=[gate])
        if (verdict.status, verdict.voice["tier"]) != expected:
            raise AssertionError(f"{label}: {verdict}")
        if verdict.voice["done_met"] is not (expected == ("pass", "release")):
            raise AssertionError(f"{label}: unexpected done_met={verdict.voice['done_met']!r}")
        if label == "model maintenance that loses nothing":
            if not verdict.subchecks or verdict.subchecks[0]["status"] != "canary-degraded" or verdict.subchecks[0]["done_met"] is not False:
                raise AssertionError(f"unmet DONE subcheck must be canary-degraded, never pass: {verdict.subchecks}")
        if "without a claim" in label and "--voice-target" not in verdict.details:
            raise AssertionError(f"{label} must say how to declare one: {verdict.details}")
    # A replay relaxed together with the fix, or recorded on other voice code, proves nothing. Editing one
    # does not hold up a build that leaves the voice alone.
    for label, edited, files, recorded, gate, pairs, expected in (
        ("relaxed replay", ["a::red"], [bridge], [], half, None, None),
        ("relaxed replay in a finished build", ["a::red"], [agent], [], green, [pair("pass", measured="unannounced")],
         None),
        ("replay recorded on other voice code", [], [bridge], [bridge], half, None, None),
        ("replay edited on unchanged voice", ["a::red"], [], [], red, None, "canary"),
        ("a new failure added to the list", ["b::red"], [bridge], [], half, None, None),
    ):
        stub = {"edited_proofs": lambda *_, edited=edited: edited,
                "voice_changes": lambda _, base, head=None, files=files, recorded=recorded: recorded if head else files}
        with (patch("runpy.run_path", return_value={**policy, **stub}),
              patch(__name__ + "._paired_runs", return_value=json.loads(json.dumps(pairs or [])))):
            tier = run_promotion_gate(Path("evidence") if pairs else None, reference=household,
                                      target="unannounced", gates=[gate]).voice["tier"]
        if tier != expected:
            raise AssertionError(f"{label}: {tier}")
    if run_promotion_gate(None, reference=dict(household, git_sha="0" * 12)).status != "blocked":
        raise AssertionError("a build that is not in the checkout cannot be a reference")

    # lab-standin report parser: strict coverage, zero hard UX tolerance, and honest known-shortfall capping.
    lab_spec = json.loads(LAB_STANDIN_SPEC_PATH.read_text(encoding="utf-8"))
    lab_spec_sha = hashlib.sha256(LAB_STANDIN_SPEC_PATH.read_bytes()).hexdigest()
    asr_sha = str(_dialogue_tool()["ASR_SHA"])
    lab_all_pass = {
        "suite": "quack-household-lab",
        "provider": "stand_in", "board_preset": LAB_STANDIN_ROOM,
        "spec_sha256": lab_spec_sha,
        "asr_sha256": asr_sha,
        "passed": len(lab_spec["scenes"]),
        "total": len(lab_spec["scenes"]),
        "response_ms": {"n": 37, "p50": 810, "p95": 1120, "max": 2150},
        "interrupt_ms": {"n": 1, "p50": 320, "p95": 320, "max": 320},
        "scenes": [{"scene": s["id"], "status": "pass", "issues": [], "state_overlap_ms": 0} for s in lab_spec["scenes"]],
    }
    g_lab_ok = _parse_lab_standin_report(lab_all_pass, expected_asr_sha=asr_sha, known={"interrupt-en": "clunky"})
    if g_lab_ok.status != "pass" or g_lab_ok.shortfalls or g_lab_ok.fixed != ["lab-standin:interrupt-en"]:
        raise AssertionError(f"clean lab-standin report failed: {g_lab_ok}")
    lab_known_red = json.loads(json.dumps(lab_all_pass))
    for s in lab_known_red["scenes"]:
        if s["scene"] == "interrupt-en":
            s["status"], s["issues"] = "fail", ["slow_or_missed_interrupt"]
        elif s["scene"] == "wake-over-music-he":
            s["status"], s["issues"] = "fail", ["missed_wake", "music_not_stopped"]
    lab_known_red["passed"] = len(lab_spec["scenes"]) - 2
    g_lab_known = _parse_lab_standin_report(
        lab_known_red,
        expected_asr_sha=asr_sha,
        known={"interrupt-en": "clunky", "wake-over-music-he": "clunky"},
    )
    if (g_lab_known.status != "known" or len(g_lab_known.shortfalls) != 2
            or sum(1 for sc in (g_lab_known.subchecks or []) if sc["status"] == "known") != 2):
        raise AssertionError(f"known lab-standin shortfalls misclassified: {g_lab_known}")
    # Lab shortfall MUST cap voice-promotion at canary-degraded (cannot earn release/pass!).
    with (patch("runpy.run_path", return_value={
              **policy, "edited_proofs": lambda *_: [],
              "voice_changes": lambda _, base, head=None: [] if head else [agent]}),
          patch(__name__ + "._paired_runs", return_value=[pair("pass", measured="maintenance")])):
        lab_capped = run_promotion_gate(Path("evidence"), reference=household, target="maintenance",
                                        gates=[green, g_lab_known])
    if (lab_capped.status != "canary-degraded" or lab_capped.voice["tier"] != "canary"
            or lab_capped.voice["done_met"] is not False
            or not any("interrupt-en" in s for s in lab_capped.voice["shortfalls"])):
        raise AssertionError(f"lab-standin shortfall must prevent release/pass verdict: {lab_capped}")
    # Negative controls: hard UX hit on a known scene, unexpected scene failure, dropped scene, missing ASR, or wrong provider MUST fail.
    lab_hard_ux = json.loads(json.dumps(lab_known_red))
    next(s for s in lab_hard_ux["scenes"] if s["scene"] == "interrupt-en")["issues"].append("announcement_suppressed")
    lab_unexpected = json.loads(json.dumps(lab_all_pass))
    next(s for s in lab_unexpected["scenes"] if s["scene"] == "cow-he").update(status="fail", issues=["unannounced_sound"])
    lab_unexpected["passed"] -= 1
    lab_dropped = json.loads(json.dumps(lab_all_pass))
    lab_dropped["scenes"].pop()
    lab_dropped["passed"] -= 1
    lab_dropped["total"] -= 1
    for neg_label, neg_rep in (
        ("hard_ux_on_known", lab_hard_ux),
        ("unexpected_scene_fail", lab_unexpected),
        ("dropped_scene", lab_dropped),
        ("missing_asr", {**lab_all_pass, "asr_sha256": None}),
        ("wrong_provider", {**lab_all_pass, "provider": "xai_grok"}),
        ("other_room", {**lab_all_pass, "board_preset": "living_room_75pct"}),
        ("stale_spec", {**lab_all_pass, "spec_sha256": "0" * 64}),
    ):
        g_neg = _parse_lab_standin_report(
            neg_rep, expected_asr_sha=asr_sha, known={"interrupt-en": "clunky", "wake-over-music-he": "clunky"}
        )
        if g_neg.status != "fail":
            raise AssertionError(f"lab-standin negative control {neg_label} did not fail: {g_neg}")

    # Paid runs count only for the code, the reference build and the instrument they measured.
    comparison = dict(pair(improved=["slow"])["comparison"], fixtures={"family": "f"},
                      reference=dict(git_sha="b" * 12, client_sha256="2" * 64))
    for label, moved, lab, reply, expected in (
        ("clean", (), True, {}, []),
        ("candidate moved on", ("c" * 12,), True, {}, ["measured_other_code"]),
        ("some other reference", ("a" * 12,), True, {}, ["reference_is_not_the_household_build"]),
        ("instrument changed", (), False, {}, ["different_replay_instruments"]),
        ("rejected by the comparator", (), True, dict(issues=["wrong_build"], canary=None), ["wrong_build"]),
        ("unreadable", (), True, dict(issues="PRIVATE"), ["unreadable_comparison"]),
    ):
        stub = {**policy, "read_runs": lambda path: iter([dict(git_sha=("b" if path.name == "reference" else "c") * 12)]),
                "voice_changes": lambda _, base, *__, moved=moved: [agent] if base in moved else [bridge],
                "same_lab": lambda *_, lab=lab: lab}

        def answer(cmd, reply=reply, **_):
            data = {**comparison, **reply, "model": cmd[cmd.index("--model") + 1]}
            return subprocess.CompletedProcess(cmd, 1, json.dumps({k: v for k, v in data.items() if v is not None}).encode())

        with patch.object(subprocess, "run", side_effect=answer):
            found = {tuple(check["invalid"]) for check in _paired_runs(stub, Path("evidence"), "a" * 12)}
        if found != {tuple(expected)}:
            raise AssertionError(f"paired evidence, {label}: {found}")
    if any(c["invalid"] != ["unreadable_comparison"] for c in _paired_runs(policy, Path("/nonexistent"), "a" * 12)):
        raise AssertionError("missing trials were not rejected")
    # Explicit --voice-model restriction caps the verdict at canary-degraded and records every unmeasured model.
    single_model = policy["D"]["MODELS"][0]
    other_models = list(policy["D"]["MODELS"][1:])
    with (patch("runpy.run_path", return_value={
              **policy, "edited_proofs": lambda *_: [],
              "voice_changes": lambda _, base, head=None: [] if head else [agent]}),
          patch(__name__ + "._paired_runs", return_value=[pair("pass", measured="maintenance")])):
        capped = run_promotion_gate(Path("evidence"), reference=household, target="maintenance",
                                    gates=[green], models=[single_model])
    if (capped.status != "canary-degraded" or capped.voice["tier"] != "canary"
            or capped.voice["done_met"] is not False
            or capped.voice["models"] != [single_model]
            or capped.voice["unmeasured_models"] != other_models
            or any(f"{m} not measured" not in capped.voice["shortfalls"] for m in other_models)):
        raise AssertionError(f"single-model restriction must cap at canary-degraded with shortfalls: {capped}")
    with (patch("runpy.run_path", return_value={
              **policy, "edited_proofs": lambda *_: [],
              "voice_changes": lambda _, base, head=None: [] if head else [agent]}),
          patch(__name__ + "._paired_runs", return_value=[pair(blockers=["lost_case"], measured="maintenance")])):
        rejected = run_promotion_gate(Path("evidence"), reference=household, target="maintenance",
                                      gates=[red], models=[single_model])
    if (rejected.status, rejected.voice["tier"]) != ("fail", None):
        raise AssertionError(f"single-model restriction must still fail on blocker: {rejected}")
    with (patch("runpy.run_path", return_value={
              **policy, "edited_proofs": lambda *_: [],
              "voice_changes": lambda _, base, head=None: [] if head else [agent]})):
        bad_model = run_promotion_gate(Path("evidence"), reference=household, target="maintenance",
                                       gates=[red], models=["nonexistent-model"])
    if (bad_model.status, bad_model.voice["tier"]) != ("fail", None):
        raise AssertionError(f"unknown voice model must fail: {bad_model}")
    if [c["id"] for c in _paired_runs(policy, Path("/nonexistent"), "a" * 12, models=[single_model])] != [single_model]:
        raise AssertionError("explicit models filter was not honored by _paired_runs")

    signals = dict.fromkeys(runpy.run_path(str(REPO_ROOT / "tools/quack-field-eval.py"))["HOUSEHOLD_SIGNALS"], 0)
    for status, count, fields, expected in (
        ("clear", 1, signals, "pass"), ("clear", 0, signals, "blocked"),
        ("clear", 1, dict(signals, PRIVATE=1), "blocked"), ("blocked", 1, signals, "blocked"),
        ("clear", 1, dict(signals, sound_missing_voice=1), "fail"),
        ("fail", 1, dict(signals, compound_incomplete=1), "fail"),
    ):
        response = json.dumps(dict(status=status, turns=count, signals=fields)).encode()
        with patch("subprocess.run", return_value=subprocess.CompletedProcess([], int(status != "clear"), response)):
            field = run_household_field_gate("root@192.0.2.10", "6h")
        if field.status != expected or "PRIVATE" in field.details:
            raise AssertionError("incorrect household field verdict")

    # Exercise the actual shell selector without touching host daemons.
    with tempfile.TemporaryDirectory() as bindir:
        for name, body in {
            "uname": 'echo "$TEST_OS"',
            "container": "exit 0",
            "docker": '[ "$1" = info ] && exit "$DOCKER_RC"',
            "podman": '[ "$1" = info ] && exit "$PODMAN_RC"',
            "quackctl": """echo '{"total":1,"passed":1,"failed":0}'""",
            "cargo": """[ "$QUACK_0DB_QA" = 1 ] || exit 2
case "$*" in
  "run --locked "*"--bin quackctl -- eval") echo '{"total":1,"passed":0,"failed":1}' ;;
esac""",
        }.items():
            exe = Path(bindir) / name
            exe.write_text(f"#!/bin/sh\n{body}\n")
            exe.chmod(0o755)
        for system, override, docker_rc, podman_rc, expected in [
            ("Linux", "", 0, 0, "docker"),
            ("Linux", "", 1, 0, "podman"),
            ("Linux", "", 1, 1, "docker"),
            ("Linux", "podman", 0, 1, "podman"),
            ("Darwin", "", 0, 0, "container"),
        ]:
            with patch.dict(os.environ, PATH=f"{bindir}:/opt/homebrew/bin:/usr/local/bin",
                            TEST_OS=system, QUACK_CONTAINER_RUNTIME=override,
                            DOCKER_RC=str(docker_rc), PODMAN_RC=str(podman_rc)):
                actual = _container_runtime()
            if actual != expected:
                print(f"{system} runtime self-test expected {expected}, got {actual}", file=sys.stderr)
                return 1

        # An old executable on PATH must never pass a failing checkout.
        with patch.dict(os.environ, {"PATH": bindir, "QUACK_FORCE_HOST_CARGO": "1"}, clear=True):
            score = run_voice_gate()
            if score.status != "fail" or "0/1 passed" not in score.details:
                raise AssertionError("the offline voice verdict must come from this checkout")

        # A worktree's .git file points outside /work in the ARM builder.
        # Capture the compiler environment without running a container.
        with (
            patch.dict(os.environ, {"HOME": bindir, "QUACK_USE_CONTAINER": "1"}, clear=True),
            patch(__name__ + "._container_runtime", return_value="docker"),
            patch(__name__ + "._container_image_present", return_value=True),
            patch(__name__ + "._current_git_sha", return_value="abcdef123456"),
            patch(__name__ + "._locate_wakeword_third_party", return_value=None),
            patch.object(subprocess, "run") as run,
        ):
            _run_quack_cargo(["cargo", "test", "--locked", "-p", "quack-agent"])
            args = run.call_args.args[0]
            if "QUACK_GIT_SHA=abcdef123456" not in [v for k, v in zip(args, args[1:]) if k == "-e"]:
                raise AssertionError("offline regression binary must carry the checkout revision")

    os_pass = {"passed": 1, "skipped": 0, "failed": 0, "checks": [{"status": "pass"}]}
    voice_pass = {"total": 1, "passed": 1, "failed": 0}
    for suite, raw, expected in [
        ("os", "{}", "fail"),
        ("os", json.dumps(dict(os_pass, passed=0, skipped=1, checks=[{"status": "skip"}])), "fail"),
        ("os", json.dumps(dict(os_pass, passed=2)), "fail"),
        ("os", json.dumps(dict(os_pass, checks=[{"status": "fail"}])), "fail"),
        ("os", json.dumps(os_pass), "pass"),
        ("voice", "invalid text", "fail"),
        ("voice", '{"total":1,"passed":1,"failed":0,"p95_latency_ms":NaN}', "fail"),
        ("voice", "{}", "fail"),
        ("voice", json.dumps(dict(voice_pass, total=0, passed=0)), "fail"),
        ("voice", json.dumps(dict(voice_pass, total=2)), "fail"),
        ("voice", json.dumps(dict(voice_pass, passed=True)), "fail"),
        ("voice", json.dumps(dict(voice_pass, cases=[{"passed": False}])), "fail"),
        ("voice", json.dumps(voice_pass), "pass"),
    ]:
        res = subprocess.CompletedProcess([], 0, raw, "")
        if suite == "os":
            with patch.object(subprocess, "run", return_value=res), patch(__name__ + "._container_runtime", return_value=None):
                gate = run_quackos_offline_gate(None)
        else:
            with patch(__name__ + "._run_quackctl", return_value=(res, "quackctl eval", None)):
                gate = run_voice_gate()
        if gate.status != expected:
            print(f"{suite} verdict self-test failed for {raw}: {gate}", file=sys.stderr)
            return 1

    with patch(__name__ + "._container_runtime", return_value=None):
        gate = run_quackos_offline_gate("no-such-quackos-check")
    if gate.status != "fail" or not any(
        c.get("id") == "case-filter" and c.get("status") == "fail" for c in gate.subchecks or []
    ):
        print(f"unmatched case did not produce a failing check: {gate}", file=sys.stderr)
        return 1
    media_full_ok = "\n".join(
        [
            _MEDIA_PREBUFFER_MARKER,
            "     Running tests/media_quick_phrase_snr.rs (/target/debug/deps/media_quick_phrase_snr-1)",
            "test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.42s",
            "     Running tests/quack_media_e2e.rs (/target/debug/deps/quack_media_e2e-4)",
            "test result: ok. 6 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.35s",
            "     Running tests/quack_media_arbitration_eval.rs (/target/debug/deps/quack_media_arbitration_eval-5)",
            "test result: ok. 8 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.45s",
            "     Running tests/quack_media_playback_e2e.rs (/target/debug/deps/quack_media_playback_e2e-2)",
            "test result: ok. 11 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 1.25s",
            "     Running tests/quack_media_ui_qa.rs (/target/debug/deps/quack_media_ui_qa-3)",
            "test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.80s",
        ]
    )
    media_missing_ui = "\n".join(media_full_ok.splitlines()[:-2])
    media_missing_prebuf = "\n".join(media_full_ok.splitlines()[1:])
    media_ignored = media_full_ok.replace("0 ignored;", "1 ignored;", 1)
    media_zero_passed = media_full_ok.replace("4 passed;", "0 passed;", 1)
    for raw_out, rc, expected in [
        (media_full_ok, 0, True),
        (media_full_ok, 1, False),
        (media_missing_ui, 0, False),
        (media_missing_prebuf, 0, False),
        (media_ignored, 0, False),
        (media_zero_passed, 0, False),
    ]:
        ok, details, subchecks = _parse_media_gate_output(raw_out, rc)
        if ok != expected or len(subchecks) != len(MEDIA_TEST_TARGETS) + 1:
            print(
                f"media verdict self-test failed (rc={rc}, expected={expected}): "
                f"ok={ok}, details={details}, subchecks={subchecks}",
                file=sys.stderr,
            )
            return 1

    panic = ("thread 'case' panicked at PRIVATE\nfailures:\n\n    room::late_final\n"
             "    voice::interruption\n\ntest result: FAILED. 0 passed; 2 failed; 0 ignored\n"
             "error: test failed, to rerun pass `-p quack --lib`")
    if _tail_line(panic) != "Failed Rust tests room::late_final, voice::interruption":
        print("Rust failure identifiers were lost or included assertion text", file=sys.stderr)
        return 1

    # core-lib-tests filter-rot negative controls (0 passed or missing module prefix must fail)
    core_ok_out = "\n".join(
        [
            *[f"test {prefix}smoke ... ok" for prefix in CORE_LIB_AGENT_MODULES],
            f"test result: ok. {len(CORE_LIB_AGENT_MODULES)} passed; 0 failed; 0 ignored; 0 measured; 685 filtered out; finished in 0.10s",
        ]
    )
    core_zero_out = "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 788 filtered out; finished in 0.01s\n"
    core_missing_mod_out = "\n".join(
        [
            *[f"test {prefix}smoke ... ok" for prefix in CORE_LIB_AGENT_MODULES[1:]],
            f"test result: ok. {len(CORE_LIB_AGENT_MODULES) - 1} passed; 0 failed; 0 ignored; 0 measured; 686 filtered out; finished in 0.10s",
        ]
    )
    if not _parse_core_lib_test_output(core_ok_out, 0, CORE_LIB_AGENT_MODULES)[0]:
        print("core-lib-tests self-test rejected valid output", file=sys.stderr)
        return 1
    if _parse_core_lib_test_output(core_zero_out, 0, CORE_LIB_AGENT_MODULES)[0]:
        print("core-lib-tests self-test accepted 0 passed (filter rot)", file=sys.stderr)
        return 1
    if _parse_core_lib_test_output(core_missing_mod_out, 0, CORE_LIB_AGENT_MODULES)[0]:
        print("core-lib-tests self-test accepted missing module filter", file=sys.stderr)
        return 1
    for cases in VOICE_REGRESSIONS.values():
        output = "\n".join(f"test {case} ... ok" for case in cases)
        output += f"\ntest result: ok. {len(cases)} passed; 0 failed; 0 ignored; 0 measured; 0 filtered out"
        if not _parse_core_lib_test_output(output, 0, (), cases)[0]:
            return 1
        for case in cases:
            line = f"test {case} ... ok"
            for replacement in (f"test {case}_other ... ok", f"test {case} ... ignored"):
                ok, _, _, missing, _ = _parse_core_lib_test_output(output.replace(line, replacement), 0, (), cases)
                if ok or missing != [case]:
                    print("voice regression gate did not require the exact test", file=sys.stderr)
                    return 1
    for area, cases in FAMILY_CASES.items():
        if not cases:
            return 1
        for case in cases:
            results = _family_results({case})
            if ([r["id"] for r in results if r["status"] != "pass"] != [area]
                    or sum(suite.count(case) for suite in VOICE_REGRESSIONS.values()) != 1):
                print("a missing behavior did not fail its family feature", file=sys.stderr)
                return 1

    required = GateResult("media", "skip", 0, "unavailable", "")
    optional = GateResult("quack-init-qemu", "skip", 0, "no kernel", "")
    require_executed_gates([required, optional])
    if (required.status, optional.status) != ("fail", "skip"):
        return 1

    # Baseline loading & monotonic regression detection (including multi-thread wake CPU & per-language EOS)
    baseline = load_baseline(DEFAULT_BASELINE_PATH)
    for change in (dict(git_sha="HEAD"), dict(proofs_at=None), dict(known_failures={"a::red": "maintenance"}),
                   dict(known_failures={"a::red": "PRIVATE"}), dict(interruptions={"p95_ms": [480, 420], "missed": [1, 2]}),
                   dict(interruptions={"p95_ms": 480, "missed": 2})):
        with tempfile.TemporaryDirectory() as td:
            record = Path(td) / "baseline.json"
            record.write_text(json.dumps({**baseline, "voice_reference": {**baseline["voice_reference"], **change}}))
            try:
                load_baseline(record)
            except ValueError:
                continue
        raise AssertionError(f"accepted a malformed voice reference: {change}")
    extended_baseline = {
        **baseline,
        "measured_metrics": {
            **(baseline.get("measured_metrics") or {}),
            "eval_total_cpu_pct": 25.0,
            "wake_total_cpu_p95_pct": 25.0,
            "end_of_speech_p50_ms_he": 900.0,
            "end_of_speech_p95_ms_he": 1500.0,
            "he_vs_en_eos_p50_ratio": 1.4,
        },
    }
    clean_cand = {
        "faph": 0.25,
        "frr": 0.02,
        "eval_duty_pct": 11.0,
        "eval_total_cpu_pct": 16.5,
        "wake_total_cpu_p95_pct": 18.0,
        "end_of_speech_p50_ms_he": 720.0,
        "end_of_speech_p95_ms_he": 1200.0,
        "he_vs_en_eos_p50_ratio": 1.15,
        "adapt_max_neg_margin": 0.45,
        "pass_pow_3": 0.9333,
        "min_scenario_pass_at_3": 1.0,
    }
    deltas_ok, regs_ok = compare_metrics_against_baseline(clean_cand, extended_baseline)
    if regs_ok or deltas_ok["faph"]["regressed"] or deltas_ok["eval_total_cpu_pct"]["regressed"]:
        print(f"clean baseline comparison unexpectedly regressed: {regs_ok}", file=sys.stderr)
        return 1
    for bad_key, bad_val in (
        ("faph", extended_baseline["measured_metrics"]["faph"] + 0.05),
        ("frr", 0.08),
        ("eval_duty_pct", 18.0),
        ("eval_total_cpu_pct", 26.0),
        ("wake_total_cpu_p95_pct", 26.5),
        ("end_of_speech_p95_ms_he", 1650.0),
        ("he_vs_en_eos_p50_ratio", 1.65),
        ("adapt_max_neg_margin", 0.30),
        ("pass_pow_3", 0.80),
    ):
        _, regs_bad = compare_metrics_against_baseline({**clean_cand, bad_key: bad_val}, extended_baseline)
        if not regs_bad:
            print(f"baseline regression not caught for {bad_key}={bad_val}", file=sys.stderr)
            return 1

    # WhisperWake bench gate: --bench-cache wiring, the CPU ceiling, blocked corpora, and the household's known false wakes.
    wb_m = {"faph": 0.2, "frr": 0.01, "eval_duty_pct": 9.5, "eval_total_cpu_pct": 17.8, "adapt_max_neg_margin": 0.42,
            "leakage_audit": {"manifest_verified": False, "pinned_corpora": True}, "unique_audio_hours": 1.6, "requested_neg_hours": 1.6}
    wb_red = {**wb_m, "faph": 1.0, "pack_sha256": "c" * 64}
    wb_base = {**baseline, "measured_metrics": {**baseline["measured_metrics"], "faph": 1.0},
               "voice_reference": {**baseline["voice_reference"], "wake_pack_sha256": "c" * 64, "wake_unseen_corpora": {"new": "e" * 64}}}
    def _wb_red(**metrics: Any) -> dict[str, Any]:  # Every other way to be refused: quack-wake-bench.py --self-test.
        return dict(status="fail", failed=1, metrics={**wb_red, **metrics}, gates=[
            {"id": f"whisper-wake-{name}", "status": "fail" if name == "faph" else "pass"}
            for name in ("faph", "frr", "repo-model", "unseen-speakers", "eval-duty", "eval-total-cpu", "50step-map-drift")])
    with tempfile.TemporaryDirectory(prefix="quack-wb-selftest-") as wtd, patch.dict(os.environ, {"QUACK_EVAL_CACHE": f"{wtd}/custom"}):
        for label, changes, expected in (
            ("clean", {}, "pass"),
            ("over the CPU ceiling", dict(metrics={**wb_m, "eval_total_cpu_pct": 28.4}), "fail"),
            ("too little audio", dict(status="blocked", blocked=1, blocked_reason="under-hydrated negative corpus"), "blocked"),
            ("the household's own pack", _wb_red(), "known"),
            ("another pack", _wb_red(pack_sha256="d" * 64), "fail"),
            ("a pass on audio it may have trained on", dict(metrics={**wb_m, "leakage_audit": {"dedicated_holdout_only": True}}), "fail"),
            ("known pack over the CPU ceiling", _wb_red(eval_total_cpu_pct=28.4), "fail"),
        ):
            payload = json.dumps({"schema_version": 2, "status": "pass", "skipped": 0, "blocked": 0, "failed": 0, "metrics": wb_m, "gates": [], **changes})
            with patch.object(subprocess, "run", return_value=subprocess.CompletedProcess([], int(changes.get("status", "pass") != "pass"), payload, "")) as ran:
                got, _ = run_whisper_wake_bench_gate(out_dir_override=wtd, baseline=wb_base)
            sent = ran.call_args.args[0]
            if (got.status != expected or bool(got.shortfalls) != (expected == "known") or f"{wtd}/custom" not in sent or not {"c" * 64, "e" * 64} <= {*sent}
                    or expected == "blocked" and build_eval_scorecard_v2(
                        gate_label="release", scope_label="voice", gates=[got], git_sha="0" * 12, baseline_sha="0" * 12, deltas_vs_baseline={},
                        hard_failures=[], stochastic_rates={}, repro_cmd="", total_ms=1.0)["status"] != "blocked"):
                print(f"whisper-wake-bench {label}: expected {expected}, got {got} from {sent}", file=sys.stderr)
                return 1

    # Hard invariants (pass^3=100%) vs stochastic behavioral pass^3 / pass@3
    def _mk_trial(flaky_fail: set[str] | None = None, hard_override: dict[str, Any] | None = None) -> dict[str, Any]:
        flaky_fail = flaky_fail or set()
        rep: dict[str, Any] = {
            "hw_nonzero_samples": 0,
            "voice_sound_overlap_ms": 0,
            "pcm_dropped_total": 0,
            "wedged_resume_count": 0,
            "self_echo_count": 0,
            "duplicate_tts_count": 0,
            "ws_error": 0,
            "audible_empty_said_reply_count": 0,
            "pre_post_duplicate_audio_turns": 0,
            "duplicate_same_turn_tool_count": 0,
            "sub2s_local_vad_barge_in_count": 0,
            "query_pre_post_speech_turns": 0,
            "turns": [
                {"kind": "speech", "expected_lang": "en", "end_of_speech_ms": 500},
                {"kind": "speech", "expected_lang": "en", "end_of_speech_ms": 600},
                {"kind": "speech", "expected_lang": "he", "end_of_speech_ms": 620},
                {"kind": "speech", "expected_lang": "he", "end_of_speech_ms": 740},
                {"kind": "speech", "expected_lang": "ru", "end_of_speech_ms": 580},
            ],
            "metrics": {"ttfa_p95_ms": 1350.0, "tool_accuracy_rate": 0.96},
            "sessions": [{"session_id": f"s{i:02d}", "passed": f"s{i:02d}" not in flaky_fail} for i in range(1, 16)],
        }
        if hard_override:
            rep.update(hard_override)
        return rep

    # 14/15 pass 3/3, 1 passes 2/3 -> pass^3 = 14/15 = 0.9333 >= 0.85, all pass@3 == 1.0 -> PASS
    g_pass, hf_pass, sr_pass, cm_pass = aggregate_stochastic_v2_trials(
        [_mk_trial(), _mk_trial(), _mk_trial(flaky_fail={"s09"})],
        baseline=baseline,
        trials=3,
        repro_cmd="test",
    )
    if (
        g_pass.status != "pass"
        or hf_pass
        or sr_pass["pass_pow_3"] < 0.85
        or sr_pass["min_scenario_pass_at_k"] != 1.0
        or cm_pass.get("end_of_speech_p50_ms_en") != 500.0
        or cm_pass.get("end_of_speech_p95_ms_he") != 740.0
        or cm_pass.get("end_of_speech_p50_ms_ru") != 580.0
        or abs(cm_pass.get("he_vs_en_eos_p50_ratio", 0.0) - 1.24) > 1e-4
    ):
        print(f"clean 3-trial stochastic aggregation failed: {g_pass} {hf_pass} {sr_pass} {cm_pass}", file=sys.stderr)
        return 1

    fixture_runs = [_mk_trial() for _ in range(3)]
    speech_fixture = {
        "sessions": [{
            "id": "s01",
            "turns": [
                {"id": str(i), "kind": "speech", "expected_lang": turn["expected_lang"]}
                for i, turn in enumerate(fixture_runs[0]["turns"])
            ],
        }, *({"id": f"s{i:02d}", "turns": []} for i in range(2, 16))],
    }
    for run in fixture_runs:
        for i, turn in enumerate(run["turns"]):
            turn.update(session_id="s01", turn_id=str(i))
    g_bound, hf_bound, _, _ = aggregate_stochastic_v2_trials(
        fixture_runs, baseline=baseline, trials=3, repro_cmd="test", trial_manifests=[speech_fixture] * 3,
    )
    if g_bound.status != "pass" or hf_bound:
        print(f"complete manifest-bound release failed: {hf_bound}", file=sys.stderr)
        return 1
    for bad_rows in (
        fixture_runs[1]["turns"][1:],
        [{**fixture_runs[1]["turns"][0], "end_of_speech_ms": None}, *fixture_runs[1]["turns"]],
    ):
        changed = {**fixture_runs[1], "turns": bad_rows}
        g_bad_rows, hf_bad_rows, _, _ = aggregate_stochastic_v2_trials(
            [fixture_runs[0], changed, fixture_runs[2]],
            baseline=baseline, trials=3, repro_cmd="test", trial_manifests=[speech_fixture] * 3,
        )
        if g_bad_rows.status != "fail" or not any(
            f.get("invariant") == "trial_turn_coverage" for f in hf_bad_rows
        ):
            print("missing or duplicate EOS fixture row passed release", file=sys.stderr)
            return 1
    g_bad_scenarios, _, sr_bad_scenarios, _ = aggregate_stochastic_v2_trials(
        [{**run, "sessions": run["sessions"][:-1]} for run in fixture_runs],
        baseline=baseline, trials=3, repro_cmd="test", trial_manifests=[speech_fixture] * 3,
    )
    if (
        g_bad_scenarios.status != "fail"
        or sr_bad_scenarios["pass_pow_3"] != 0.9333
        or sr_bad_scenarios["min_scenario_pass_at_k"] != 0.0
    ):
        print("an omitted scenario inflated the release score", file=sys.stderr)
        return 1
    fixture_runs[1]["turns"] = [
        turn for turn in fixture_runs[1]["turns"] if turn["expected_lang"] != "he"
    ]
    fixture_runs[1]["turns"].append(
        {"session_id": "unknown", "turn_id": "2", "expected_lang": "he", "end_of_speech_ms": 620}
    )
    g_eos_missing, hf_eos_missing, _, _ = aggregate_stochastic_v2_trials(
        fixture_runs,
        baseline=baseline,
        trials=3,
        repro_cmd="test",
        trial_manifests=[speech_fixture] * 3,
    )
    if g_eos_missing.status != "fail" or not any(
        f.get("invariant") == "trial_turn_coverage" and f.get("trial") == 2
        for f in hf_eos_missing
    ):
        print("release trial with missing Hebrew EOS samples passed", file=sys.stderr)
        return 1

    slow_eos_tests = [_mk_trial() for _ in range(3)]
    for run in slow_eos_tests:
        for i, turn in enumerate(run["turns"]):
            turn.update(
                session_id="s01",
                turn_id=str(i),
                end_of_speech_ms=201 if turn["expected_lang"] == "he" else 100,
            )
        run["turns"].extend([
            {"session_id": "unknown", "turn_id": str(i), "expected_lang": "he", "end_of_speech_ms": 100}
            for i in range(3)
        ])
    g_unknown_eos, hf_unknown_eos, _, _ = aggregate_stochastic_v2_trials(
        slow_eos_tests,
        baseline=baseline,
        trials=3,
        repro_cmd="test",
        trial_manifests=[speech_fixture] * 3,
    )
    if g_unknown_eos.status != "fail" or not any(
        f.get("invariant") == "he_vs_en_eos_p50_ratio" for f in hf_unknown_eos
    ):
        print("an unknown turn ID changed the endpoint latency verdict", file=sys.stderr)
        return 1

    # Per-language end_of_speech_ms ceiling & Hebrew-vs-English drag ratio negative controls
    g_eos_slow, hf_eos_slow, _, _ = aggregate_stochastic_v2_trials(
        [
            _mk_trial(),
            _mk_trial(
                hard_override={
                    "turns": [
                        {"input_transcript_class": "en", "end_of_speech_ms": 500},
                        {"input_transcript_class": "he", "end_of_speech_ms": 2800},
                    ]
                }
            ),
            _mk_trial(),
        ],
        baseline=baseline,
        trials=3,
        repro_cmd="test",
    )
    if g_eos_slow.status != "fail" or not any(
        f.get("invariant") == "end_of_speech_p95_ms_he" for f in hf_eos_slow
    ):
        print(f"high Hebrew end_of_speech_p95_ms was not rejected: {g_eos_slow} {hf_eos_slow}", file=sys.stderr)
        return 1

    g_eos_drag, hf_eos_drag, _, _ = aggregate_stochastic_v2_trials(
        [
            _mk_trial(
                hard_override={
                    "turns": [
                        {"input_transcript_class": "en", "end_of_speech_ms": 400},
                        {"input_transcript_class": "he", "end_of_speech_ms": 1100},
                    ]
                }
            )
            for _ in range(3)
        ],
        baseline=baseline,
        trials=3,
        repro_cmd="test",
    )
    if g_eos_drag.status != "fail" or not any(
        f.get("invariant") == "he_vs_en_eos_p50_ratio" for f in hf_eos_drag
    ):
        print(f"high Hebrew-vs-English EOS drag ratio was not rejected: {g_eos_drag} {hf_eos_drag}", file=sys.stderr)
        return 1

    # 3/15 scenarios fail 1 trial -> pass^3 = 12/15 = 0.80 < 0.85 -> FAIL
    g_low_pow, _, _, _ = aggregate_stochastic_v2_trials(
        [_mk_trial(flaky_fail={"s01"}), _mk_trial(flaky_fail={"s02"}), _mk_trial(flaky_fail={"s03"})],
        baseline=baseline,
        trials=3,
        repro_cmd="test",
    )
    if g_low_pow.status != "fail":
        print("pass^3 < 0.85 was not rejected", file=sys.stderr)
        return 1

    # 1 scenario fails all 3 trials -> pass@3 == 0.0 -> FAIL
    g_zero_at, _, _, _ = aggregate_stochastic_v2_trials(
        [_mk_trial(flaky_fail={"s12"}), _mk_trial(flaky_fail={"s12"}), _mk_trial(flaky_fail={"s12"})],
        baseline=baseline,
        trials=3,
        repro_cmd="test",
    )
    if g_zero_at.status != "fail":
        print("pass@3 == 0.0 scenario was not rejected", file=sys.stderr)
        return 1

    # Any single hard invariant breach -> FAIL
    for h_key in HARD_INVARIANT_ALIASES:
        g_hard, hf_hard, _, _ = aggregate_stochastic_v2_trials(
            [_mk_trial(), _mk_trial(hard_override={h_key: 1}), _mk_trial()],
            baseline=baseline,
            trials=3,
            repro_cmd="test",
        )
        if g_hard.status != "fail" or not hf_hard:
            print(f"hard invariant violation {h_key}=1 was not rejected", file=sys.stderr)
            return 1

    # Fail-closed hard invariants: omitting ANY hard metric key (including self_echo_count, ws_error,
    # voice_sound_overlap_ms, etc.) must return None and fail aggregation — never default to 0.
    for channel, aliases in HARD_INVARIANT_ALIASES.items():
        missing = _mk_trial()
        for alias in aliases:
            missing.pop(alias, None)
        if _extract_hard_metric(missing, channel) is not None:
            print(f"_extract_hard_metric defaulted missing {channel} instead of returning None", file=sys.stderr)
            return 1
        gate, problems, _, _ = aggregate_stochastic_v2_trials(
            [_mk_trial(), missing, _mk_trial()], baseline=baseline, trials=3, repro_cmd="test"
        )
        if gate.status != "fail" or not any(problem["invariant"] == channel for problem in problems):
            print(f"release accepted missing {channel}", file=sys.stderr)
            return 1

    for channel in (*REQUIRED_RELEASE_COUNTERS, "self_echo_count", "ws_error"):
        for token in ("1e-400", "9" * 401):
            wire = json.dumps(_mk_trial()).replace(f'"{channel}": 0', f'"{channel}": {token}')
            if _extract_hard_metric(_load_health_json(wire), channel) is not None:
                print(f"release accepted invalid {channel}", file=sys.stderr)
                return 1

    # Blocked trial fail-fast negative control: 6-key fail_v2_blocked() stub + 15-session manifest
    blocked_stub = {
        "schema_version": 2,
        "status": "blocked",
        "blocked_reason": "HTTP 402 billing depleted on Gemini Live preflight",
        "model": "models/gemini-live-test",
        "voice": "Puck",
        "aec3_available": True,
    }
    g_blk, hf_blk, sr_blk, cm_blk = aggregate_stochastic_v2_trials(
        [blocked_stub],
        baseline=baseline,
        trials=3,
        repro_cmd="test",
        trial_manifests=[speech_fixture],
    )
    bogus_invariants = {
        f.get("invariant")
        for f in hf_blk
        if f.get("invariant") in ("trial_turn_coverage", "trial_scenario_coverage", "baseline_regression", *HARD_INVARIANT_ALIASES)
    }
    if (
        g_blk.status != "blocked"
        or sr_blk.get("blocked_reason") != blocked_stub["blocked_reason"]
        or cm_blk
        or bogus_invariants
    ):
        print(
            f"blocked 6-key stub was not fail-fast handled cleanly: gate={g_blk} hf={hf_blk} sr={sr_blk} cm={cm_blk}",
            file=sys.stderr,
        )
        return 1

    # Also verify run_live_v2_trials short-circuits after trial 1 blocked & fails fast on missing key
    with tempfile.TemporaryDirectory(prefix="quack-blocked-trial-") as btd:
        calls_seen = 0

        def _fake_blocked_trial(cmd: list[str], **_kwargs: Any) -> subprocess.CompletedProcess[str]:
            nonlocal calls_seen
            calls_seen += 1
            out_idx = cmd.index("--out") + 1
            trial_out = Path(cmd[out_idx])
            (trial_out / "v2-report.json").write_text(json.dumps(blocked_stub), encoding="utf-8")
            (trial_out / "manifest.container.json").write_text(json.dumps(speech_fixture), encoding="utf-8")
            return subprocess.CompletedProcess(cmd, 1, stdout="", stderr="[BLOCKED]")

        with (
            patch.dict(os.environ, {"QUACK_VOICE_LIVE_EVAL": "1"}, clear=False),
            patch(__name__ + "._load_gemini_api_key_silent", return_value="test-fixture-key"),
            patch.object(subprocess, "run", side_effect=_fake_blocked_trial),
        ):
            rel_gates, rel_hf, rel_sr, rel_cm = run_live_v2_trials(3, btd, baseline)
            if (calls_seen != 1 or rel_hf or rel_cm or rel_sr.get("skip_reason") != "skipped_depleted"
                    or [g.status for g in rel_gates] != ["skip", "skip"]):
                raise AssertionError("depleted credit must skip remaining live trials")
            for passed in (True, False):
                calls_seen = 0
                def _first_then_depleted(cmd: list[str], **kwargs: Any) -> subprocess.CompletedProcess[str]:
                    result = _fake_blocked_trial(cmd, **kwargs)
                    if calls_seen == 1:
                        report = _mk_trial()
                        for session in report["sessions"]:
                            session["passed"] = passed
                        report["status"] = "pass" if passed else "fail"
                        path = Path(cmd[cmd.index("--out")+1]) / "v2-report.json"
                        path.write_text(json.dumps(report), encoding="utf-8")
                        return subprocess.CompletedProcess(cmd, int(not passed), stdout="", stderr="")
                    return result
                with patch.object(subprocess, "run", side_effect=_first_then_depleted):
                    partial, _, rates, _ = run_live_v2_trials(3, btd, baseline)
                if (calls_seen != 2 or rates.get("trials_completed") != 1 or
                        [g.status for g in partial] != ["pass" if passed else "fail", "skip", "skip"]):
                    raise AssertionError("incomplete live series hid or invented a failure")
            blocked_stub["blocked_reason"] = "HTTP 401 unauthorized"
            calls_seen = 0
            rel_gates, rel_hf, rel_sr, rel_cm = run_live_v2_trials(3, btd, baseline)
        if (
            calls_seen != 1
            or not rel_gates
            or rel_gates[-1].status != "blocked"
            or rel_sr.get("blocked_reason") != blocked_stub["blocked_reason"]
            or rel_cm
            or any(f.get("invariant") in ("trial_turn_coverage", "trial_scenario_coverage", "baseline_regression") for f in rel_hf)
        ):
            print(
                f"run_live_v2_trials did not fail fast on blocked trial 1: calls={calls_seen} gates={rel_gates} hf={rel_hf}",
                file=sys.stderr,
            )
            return 1

        # An optional evaluation or substitute baseline can never produce a deployment receipt.
        try:
            write_eval_receipt(Path(btd) / "receipt.json", {"gate": "live"})
        except ValueError:
            pass
        else:
            raise AssertionError("live trial produced a release receipt")
        fake_baseline = Path(btd) / "fake-baseline.json"
        fake_baseline.write_text(DEFAULT_BASELINE_PATH.read_text(encoding="utf-8"), encoding="utf-8")
        try:
            write_eval_receipt(
                Path(btd) / "receipt.json",
                {"gate": "release", "status": "pass", "git_sha": "a" * 12, "baseline_sha": "55ea2ae",
                 "hard_failures": [], "gates": [], "deltas_vs_baseline": {}},
                baseline_path=fake_baseline,
            )
        except ValueError:
            pass
        else:
            raise AssertionError("substitute baseline produced a release receipt")
        good_receipt = write_eval_receipt(
            Path(btd) / "good-receipt.json",
            {"gate": "release", "status": "pass", "git_sha": "a" * 12, "baseline_sha": "55ea2ae",
             "hard_failures": [], "gates": [], "deltas_vs_baseline": {},
             "voice": {"tier": "release", "done_met": True, "unmeasured_models": []}},
        )
        if json.loads(good_receipt.read_text(encoding="utf-8")).get("baseline_file_sha256") != hashlib.sha256(
            DEFAULT_BASELINE_PATH.read_bytes()
        ).hexdigest():
            raise AssertionError("release receipt missing canonical baseline_file_sha256")
        # Negative controls: write_eval_receipt MUST refuse to stamp "pass" when DONE is unmet or models are unmeasured.
        dup_g = [{"id": "voice-promotion", "status": "pass", "subchecks": []}] * 2
        for bogus_payload in (
            *({"gate": "release", "status": "pass", "git_sha": "a" * 12, "baseline_sha": "55ea2ae",
               "hard_failures": [], "gates": [], "deltas_vs_baseline": {}, "voice": bv}
              for bv in ({"tier": "canary", "done_met": False, "unmeasured_models": []},
                         {"tier": "release", "done_met": False, "unmeasured_models": []},
                         {"tier": "release", "done_met": True, "unmeasured_models": ["gpt-live-1.2-codex"]})),
            {"gate": "release", "status": "pass", "git_sha": "a" * 12, "baseline_sha": "55ea2ae",
             "hard_failures": [], "gates": dup_g, "deltas_vs_baseline": {}},
        ):
            try:
                write_eval_receipt(Path(btd) / "bogus-receipt.json", bogus_payload)
            except ValueError:
                pass
            else:
                raise AssertionError(f"write_eval_receipt allowed invalid pass receipt: {bogus_payload}")

        # Preflight missing Gemini API key must fail fast with 0 subprocess calls
        calls_missing = 0

        def _should_not_run(*_args: Any, **_kwargs: Any) -> subprocess.CompletedProcess[str]:
            nonlocal calls_missing
            calls_missing += 1
            return subprocess.CompletedProcess([], 1, "", "")

        with (
            patch.dict(os.environ, {"QUACK_VOICE_LIVE_EVAL": "1"}, clear=False),
            patch(__name__ + "._load_gemini_api_key_silent", return_value=None),
            patch.object(subprocess, "run", side_effect=_should_not_run),
        ):
            pre_gates, _pre_hf, pre_sr, pre_cm = run_live_v2_trials(3, btd, baseline)
        if calls_missing != 0 or pre_gates[-1].status != "blocked" or not pre_sr.get("blocked_reason") or pre_cm:
            print(f"preflight missing key did not fail fast: calls={calls_missing} gates={pre_gates} sr={pre_sr}", file=sys.stderr)
            return 1
    for invalid_report in (
        '{"hw_nonzero_samples":1,"hw_nonzero_samples":0}',
        '{"hw_nonzero_samples":' + "9" * 4401 + "}",
    ):
        try:
            _load_health_json(invalid_report)
        except ValueError:
            pass
        else:
            print("release accepted malformed health JSON", file=sys.stderr)
            return 1

    # Soak gate evaluation + multi-SHA regression check (exact HealthScorecard wire schema)
    soak_clean = {
        "schema_version": 1,
        "status": "pass",
        "total_turns": 24,
        "self_echo_count": 0,
        "pcm24k_zero_dropout_count": 0,
        "wake_eval_duty_p95_pct": 12.5,
        "wake_total_cpu_p95_pct": 18.0,
        "wedged_resume_without_transcript_count": 0,
        "audible_empty_said_reply_count": 0,
        "pre_post_duplicate_audio_turns": 0,
        "duplicate_same_turn_tool_count": 0,
        "sub2s_local_vad_barge_in_count": 2,
        "query_pre_post_speech_turns": 0,
        "by_input_language": {
            "en": {"turns": 10, "end_of_speech_p50_ms": 500, "end_of_speech_p95_ms": 800},
            "he": {"turns": 10, "end_of_speech_p50_ms": 650, "end_of_speech_p95_ms": 1100},
            "ru": {"turns": 4, "end_of_speech_p50_ms": 550, "end_of_speech_p95_ms": 900},
        },
        "hard_violations": [],
        "by_git_sha": {
            "aaaa111": {
                "git_sha": "aaaa111",
                "latest_recorded_at": "2026-12-10T10:00:00Z",
                "self_echo_count": 0,
                "pcm24k_zero_dropout_count": 0,
                "wake_eval_duty_p95_pct": 13.0,
                "wake_total_cpu_p95_pct": 19.0,
                "wedged_resume_without_transcript_count": 0,
                "audible_empty_said_reply_count": 0,
                "pre_post_duplicate_audio_turns": 0,
                "duplicate_same_turn_tool_count": 0,
                "sub2s_local_vad_barge_in_count": 1,
                "query_pre_post_speech_turns": 0,
                "by_input_language": {
                    "en": {"turns": 5, "eos_drag_p50_ms": 500, "eos_drag_p95_ms": 800},
                    "he": {"turns": 5, "eos_drag_p50_ms": 650, "eos_drag_p95_ms": 1100},
                },
            },
            "bbbb222": {
                "git_sha": "bbbb222",
                "latest_recorded_at": "2026-12-10T11:00:00Z",
                "self_echo_count": 0,
                "pcm24k_zero_dropout_count": 0,
                "wake_eval_duty_p95_pct": 12.5,
                "wake_total_cpu_p95_pct": 18.0,
                "wedged_resume_without_transcript_count": 0,
                "audible_empty_said_reply_count": 0,
                "pre_post_duplicate_audio_turns": 0,
                "duplicate_same_turn_tool_count": 0,
                "sub2s_local_vad_barge_in_count": 1,
                "query_pre_post_speech_turns": 1,
                "by_input_language": {
                    "en": {"turns": 5, "eos_drag_p50_ms": 500, "eos_drag_p95_ms": 800},
                    "he": {"turns": 5, "eos_drag_p50_ms": 650, "eos_drag_p95_ms": 1120},
                },
            },
        },
    }
    gs_ok, hfs_ok, soak_d_ok = evaluate_soak_health_report(
        soak_clean, baseline=baseline, unit="quack@192.0.2.10", since="24h", repro_cmd="test"
    )
    if (
        gs_ok.status != "pass"
        or hfs_ok
        or soak_d_ok.get("wake_total_cpu_p95_pct") != 18.0
        or soak_d_ok["end_of_speech_by_language"]["he_vs_en_p50_ratio"] != 1.3
    ):
        print(f"clean soak failed: {gs_ok} {hfs_ok} {soak_d_ok}", file=sys.stderr)
        return 1

    for changes, expected in [
        ({"total_turns": 0}, "blocked"),
        ({"total_turns": 0, "counters": {"total_turns": 60}}, "blocked"),
        ({"total_turns": 2, "counters": {"total_turns": 60}}, "pass"),
        ({"total_turns": False}, "fail"),
        (_load_health_json('{"total_turns":1.00000000000000001}'), "fail"),
        ({"warnings": 1}, "fail"),
        ({"warnings": [None]}, "fail"),
        ({"warnings": {"code": "local_ttfa_p95_slow"}}, "fail"),
        ({"total_turns": 0, "self_echo_count": 1}, "fail"),
        ({"total_turns": 100, "status": "warn", "slow_reply_count": 100,
          "local_ttfa_p95_ms": 9900, "ttfa_p95_ms": 9800,
          "warnings": [{"code": "local_ttfa_p95_slow"}, {"code": "ttfa_p95_slow"}]}, "fail"),
        ({"status": "warn", "warnings": [{"code": "query_pre_post_speech"}]}, "pass"),
    ]:
        check, _, _ = evaluate_soak_health_report(
            {**soak_clean, **changes}, baseline=baseline, unit="synthetic", since="24h", repro_cmd="test"
        )
        if check.status != expected:
            print(f"soak expected {expected} for {changes}, got {check.status}", file=sys.stderr)
            return 1

    for candidate, expected in [
        ({"total_turns": 0}, "blocked"),
        ({"total_turns": -1}, "fail"),
        ({"total_turns": 5, "warnings": [{"code": "local_ttfa_p95_slow"}]}, "fail"),
        ({"total_turns": 5, "warnings": []}, "pass"),
    ]:
        rollups = dict(soak_clean["by_git_sha"])
        rollups["bbbb222"] = {**rollups["bbbb222"], **candidate}
        gate, _, _ = evaluate_soak_health_report(
            {**soak_clean, "by_git_sha": rollups}, baseline=baseline, unit="synthetic", since="24h", repro_cmd="test"
        )
        if gate.status != expected:
            print(f"previous build masked {candidate}: got {gate.status}", file=sys.stderr)
            return 1

    for channel, (_, alias) in VOICE_HEALTH_COUNTERS.items():
        for invalid in (None, -1, 0.5, False, "conflicting", "malformed_alias", 10**400):
            payload = dict(soak_clean)
            if invalid is None:
                del payload[channel]
            elif invalid == "conflicting":
                payload["counters"] = {channel: payload[channel] + 1}
            elif invalid == "malformed_alias":
                payload[channel] = False
                payload[alias] = 0
            else:
                payload[channel] = invalid
            gate, problems, deltas = evaluate_soak_health_report(
                payload, baseline=baseline, unit="quack@192.0.2.10", since="24h", repro_cmd="test"
            )
            if (
                gate.status != "fail"
                or not any(problem["invariant"] == channel for problem in problems)
                or deltas[channel] is not None
            ):
                print(f"soak accepted missing or invalid {channel}: {invalid!r}", file=sys.stderr)
                return 1

        for mutation in ({channel: 10**400}, {channel: 0, alias: 1}, {channel: False, alias: 0}):
            payload = {
                **soak_clean,
                "by_git_sha": {
                    **soak_clean["by_git_sha"],
                    "bbbb222": {**soak_clean["by_git_sha"]["bbbb222"], **mutation},
                },
            }
            gate, problems, _ = evaluate_soak_health_report(
                payload, baseline=baseline, unit="quack@192.0.2.10", since="24h", repro_cmd="test"
            )
            if gate.status != "fail" or not any(problem["invariant"] == f"sha_health_count:{channel}" for problem in problems):
                print(f"soak accepted invalid per-SHA {channel}", file=sys.stderr)
                return 1

    channel = "audible_empty_said_reply_count"
    sample_rollups = soak_clean["by_git_sha"]
    malformed = {channel: 0, "audible_empty_said_reply": 1, "latest_recorded_at": "2026-12-10T09:00:00Z"}
    for rollups in ({"dddd444": malformed}, {**sample_rollups, "dddd444": malformed}):
        gate, problems, _ = evaluate_soak_health_report(
            {**soak_clean, "by_git_sha": rollups}, baseline=baseline, unit="fixture", since="24h", repro_cmd="test"
        )
        if gate.status != "fail" or not any(problem["invariant"] == f"sha_health_count:{channel}" for problem in problems):
            print("soak ignored a malformed rollup outside the comparison pair", file=sys.stderr)
            return 1
    for previous, current, expected in ((2**53 + 1, 2**53 + 1, "pass"), (2**53 + 3, 2**53 + 4, "fail")):
        rollups = {
            "aaaa111": {**sample_rollups["aaaa111"], channel: previous},
            "bbbb222": {**sample_rollups["bbbb222"], channel: current},
        }
        gate, _, deltas = evaluate_soak_health_report(
            {**soak_clean, "by_git_sha": rollups}, baseline=baseline, unit="fixture", since="24h", repro_cmd="test"
        )
        if gate.status != expected or deltas["sha_diff"]["metrics"][channel]["delta"] != current - previous:
            print("soak rounded an unsigned per-SHA counter comparison", file=sys.stderr)
            return 1
    for cpu_metric in ("wake_eval_duty_p95_pct", "wake_total_cpu_p95_pct"):
        for previous, current, expected in ((1.2, 2.2, "pass"), (0.36, 1.36, "fail")):
            rollups = {
                "aaaa111": {**sample_rollups["aaaa111"], cpu_metric: previous},
                "bbbb222": {**sample_rollups["bbbb222"], cpu_metric: current},
            }
            gate, _, _ = evaluate_soak_health_report(
                {**soak_clean, "by_git_sha": rollups}, baseline=baseline, unit="fixture", since="24h", repro_cmd="test"
            )
            if gate.status != expected:
                print(f"soak changed the wake CPU tolerance for {cpu_metric}", file=sys.stderr)
                return 1
    for token in ("1e-400", "9" * 401):
        wire = json.dumps(soak_clean).replace('"self_echo_count": 0', f'"self_echo_count": {token}')
        gate, problems, _ = evaluate_soak_health_report(
            _load_health_json(wire), baseline=baseline, unit="fixture", since="24h", repro_cmd="test"
        )
        if gate.status != "fail" or not any(problem["invariant"] == "self_echo" for problem in problems):
            print("soak accepted an invalid self-echo count", file=sys.stderr)
            return 1

    # A long utterance can have a short, healthy local-to-server EOS delay.
    soak_long_utterance = {
        **soak_clean,
        "by_input_language": {
            "en": {
                "turns": 10,
                "end_of_speech_p50_ms": 5000,
                "end_of_speech_p95_ms": 6000,
                "eos_drag_p50_ms": 500,
                "eos_drag_p95_ms": 800,
            },
            "he": {
                "turns": 10,
                "end_of_speech_p50_ms": 8000,
                "end_of_speech_p95_ms": 9100,
                "eos_drag_p50_ms": 600,
                "eos_drag_p95_ms": 900,
            },
        },
    }
    gs_long, _, d_long = evaluate_soak_health_report(
        soak_long_utterance, baseline=baseline, unit="quack@192.0.2.10", since="24h", repro_cmd="test"
    )
    if (
        gs_long.status != "pass"
        or d_long["end_of_speech_by_language"]["by_language"]["he"]["end_of_speech_p95_ms"] != 9100
        or d_long["eos_drag_by_language"]["by_language"]["he"]["eos_drag_p95_ms"] != 900
    ):
        print("healthy endpoints failed soak because the utterance was long", file=sys.stderr)
        return 1
    soak_long_utterance["by_input_language"]["he"]["eos_drag_p95_ms"] = 3000
    gs_late, hfs_late, _ = evaluate_soak_health_report(
        soak_long_utterance, baseline=baseline, unit="quack@192.0.2.10", since="24h", repro_cmd="test"
    )
    if gs_late.status != "fail" or not any(f.get("invariant") == "eos_drag_p95_ms_he" for f in hfs_late):
        print("late local-to-server endpoint passed the soak gate", file=sys.stderr)
        return 1
    soak_long_utterance["by_input_language"]["en"]["eos_drag_p50_ms"] = 0
    soak_long_utterance["by_input_language"]["he"]["eos_drag_p95_ms"] = 900
    gs_zero, hfs_zero, _ = evaluate_soak_health_report(
        soak_long_utterance, baseline=baseline, unit="quack@192.0.2.10", since="24h", repro_cmd="test"
    )
    if gs_zero.status != "fail" or not any(f.get("invariant") == "he_vs_en_eos_drag_p50_ratio" for f in hfs_zero):
        print("measured zero English delay bypassed the Hebrew ratio gate", file=sys.stderr)
        return 1

    # Chronological SHA ordering test: lexically smaller candidate SHA (`1111aaa`) deployed AFTER
    # `ffff999` with an EOS p95 improvement (1000 -> 800 ms) must PASS, and reverse (800 -> 1000 ms) must FAIL.
    soak_improved_lex_rev = {
        **soak_clean,
        "by_git_sha": {
            "1111aaa": {
                "latest_recorded_at": "2026-12-10T12:00:00Z",
                "by_input_language": {"he": {"turns": 5, "eos_drag_p50_ms": 600, "eos_drag_p95_ms": 800}},
            },
            "ffff999": {
                "latest_recorded_at": "2026-12-10T11:00:00Z",
                "by_input_language": {"he": {"turns": 5, "eos_drag_p50_ms": 650, "eos_drag_p95_ms": 1000}},
            },
        },
    }
    gs_imp, hfs_imp, d_imp = evaluate_soak_health_report(
        soak_improved_lex_rev, baseline=baseline, unit="quack@192.0.2.10", since="24h", repro_cmd="test"
    )
    if gs_imp.status != "pass" or hfs_imp or d_imp["sha_diff"]["candidate_sha"] != "1111aaa":
        print(f"lexically smaller newer SHA improvement falsely failed: {gs_imp} {hfs_imp} {d_imp}", file=sys.stderr)
        return 1
    soak_regressed_lex_rev = {
        **soak_clean,
        "by_git_sha": {
            "1111aaa": {
                "latest_recorded_at": "2026-12-10T12:00:00Z",
                "by_input_language": {"he": {"turns": 5, "eos_drag_p50_ms": 650, "eos_drag_p95_ms": 1000}},
            },
            "ffff999": {
                "latest_recorded_at": "2026-12-10T11:00:00Z",
                "by_input_language": {"he": {"turns": 5, "eos_drag_p50_ms": 600, "eos_drag_p95_ms": 800}},
            },
        },
    }
    gs_reg, hfs_reg, _ = evaluate_soak_health_report(
        soak_regressed_lex_rev, baseline=baseline, unit="quack@192.0.2.10", since="24h", repro_cmd="test"
    )
    if gs_reg.status != "fail" or not hfs_reg:
        print(f"lexically smaller newer SHA regression was not caught: {gs_reg} {hfs_reg}", file=sys.stderr)
        return 1

    # Mixed RFC 3339 fractional precision test: `11:00:00.123456Z` is strictly AFTER `11:00:00Z`
    # even though `.` sorts before `Z` lexically. Verify regression fails and improvement passes.
    soak_frac_reg = {
        **soak_clean,
        "by_git_sha": {
            "aaaa111": {
                "latest_recorded_at": "2026-12-10T11:00:00Z",
                "by_input_language": {"he": {"turns": 5, "eos_drag_p50_ms": 600, "eos_drag_p95_ms": 800}},
            },
            "bbbb222": {
                "latest_recorded_at": "2026-12-10T11:00:00.123456Z",
                "by_input_language": {"he": {"turns": 5, "eos_drag_p50_ms": 650, "eos_drag_p95_ms": 1000}},
            },
        },
    }
    gs_fr, hfs_fr, d_fr = evaluate_soak_health_report(
        soak_frac_reg, baseline=baseline, unit="quack@192.0.2.10", since="24h", repro_cmd="test"
    )
    if gs_fr.status != "fail" or not hfs_fr or d_fr["sha_diff"]["candidate_sha"] != "bbbb222":
        print(f"mixed fractional RFC 3339 regression was missed: {gs_fr} {hfs_fr} {d_fr}", file=sys.stderr)
        return 1
    soak_frac_imp = {
        **soak_clean,
        "by_git_sha": {
            "aaaa111": {
                "latest_recorded_at": "2026-12-10T11:00:00Z",
                "by_input_language": {"he": {"turns": 5, "eos_drag_p50_ms": 650, "eos_drag_p95_ms": 1000}},
            },
            "bbbb222": {
                "latest_recorded_at": "2026-12-10T11:00:00.123456Z",
                "by_input_language": {"he": {"turns": 5, "eos_drag_p50_ms": 600, "eos_drag_p95_ms": 800}},
            },
        },
    }
    gs_fi, hfs_fi, d_fi = evaluate_soak_health_report(
        soak_frac_imp, baseline=baseline, unit="quack@192.0.2.10", since="24h", repro_cmd="test"
    )
    if gs_fi.status != "pass" or hfs_fi or d_fi["sha_diff"]["candidate_sha"] != "bbbb222":
        print(f"mixed fractional RFC 3339 improvement falsely failed: {gs_fi} {hfs_fi} {d_fi}", file=sys.stderr)
        return 1

    # Equal timestamps on synthetic SHAs must NOT claim order_resolved=True.
    soak_tied_ts = {
        **soak_clean,
        "by_git_sha": {
            "aaaa111": {
                "latest_recorded_at": "2026-12-10T11:00:00Z",
                "by_input_language": {"he": {"turns": 5, "eos_drag_p50_ms": 600, "eos_drag_p95_ms": 800}},
            },
            "bbbb222": {
                "latest_recorded_at": "2026-12-10T11:00:00.000000Z",
                "by_input_language": {"he": {"turns": 5, "eos_drag_p50_ms": 650, "eos_drag_p95_ms": 1000}},
            },
        },
    }
    gs_tie, hfs_tie, d_tie = evaluate_soak_health_report(
        soak_tied_ts, baseline=baseline, unit="quack@192.0.2.10", since="24h", repro_cmd="test"
    )
    if gs_tie.status != "pass" or hfs_tie or d_tie["sha_diff"]["order_resolved"] is not False:
        print(f"tied timestamps falsely resolved order: {gs_tie} {hfs_tie} {d_tie}", file=sys.stderr)
        return 1

    # 3-SHA timestamp-free ancestry resolution: derive a real 3-commit linear chain from HEAD~2 -> HEAD~1 -> HEAD.
    rev_chain = subprocess.run(
        ["git", "rev-list", "--max-count=3", "--first-parent", "HEAD"],
        cwd=REPO_ROOT,
        capture_output=True,
        text=True,
        check=False,
    )
    chain_shas = [line.strip()[:8] for line in rev_chain.stdout.splitlines() if line.strip()]
    if len(chain_shas) == 3 and len(set(chain_shas)) == 3:
        head_sha, prev_sha_git, old_sha_git = chain_shas[0], chain_shas[1], chain_shas[2]
        soak_3sha_reg = {
            **soak_clean,
            "by_git_sha": {
                old_sha_git: {
                    "by_input_language": {"he": {"turns": 5, "eos_drag_p50_ms": 600, "eos_drag_p95_ms": 900}},
                },
                prev_sha_git: {
                    "by_input_language": {"he": {"turns": 5, "eos_drag_p50_ms": 600, "eos_drag_p95_ms": 800}},
                },
                head_sha: {
                    "by_input_language": {"he": {"turns": 5, "eos_drag_p50_ms": 650, "eos_drag_p95_ms": 1000}},
                },
            },
        }
        gs_3r, hfs_3r, d_3r = evaluate_soak_health_report(
            soak_3sha_reg, baseline=baseline, unit="quack@192.0.2.10", since="24h", repro_cmd="test"
        )
        if (
            gs_3r.status != "fail"
            or not hfs_3r
            or d_3r["sha_diff"]["order_resolved"] is not True
            or d_3r["sha_diff"]["previous_sha"] != prev_sha_git
            or d_3r["sha_diff"]["candidate_sha"] != head_sha
        ):
            print(f"3-SHA ancestry regression was missed: {gs_3r} {hfs_3r} {d_3r}", file=sys.stderr)
            return 1

        # Partial timestamps with recorded rollback: oldest SHA lacks timestamp, while prev_sha_git
        # has a NEWER timestamp than head_sha. Must NOT discard timestamps or claim order_resolved=True
        # with an ancestry-inverted head_sha candidate.
        soak_partial_rb = {
            **soak_clean,
            "by_git_sha": {
                old_sha_git: {
                    "by_input_language": {"he": {"turns": 5, "eos_drag_p50_ms": 600, "eos_drag_p95_ms": 900}},
                },
                head_sha: {
                    "latest_recorded_at": "2026-12-10T11:00:00Z",
                    "by_input_language": {"he": {"turns": 5, "eos_drag_p50_ms": 600, "eos_drag_p95_ms": 800}},
                },
                prev_sha_git: {
                    "latest_recorded_at": "2026-12-10T12:00:00Z",
                    "by_input_language": {"he": {"turns": 5, "eos_drag_p50_ms": 650, "eos_drag_p95_ms": 1000}},
                },
            },
        }
        gs_prb, hfs_prb, d_prb = evaluate_soak_health_report(
            soak_partial_rb, baseline=baseline, unit="quack@192.0.2.10", since="24h", repro_cmd="test"
        )
        if (
            d_prb["sha_diff"]["order_resolved"] is not False
            or d_prb["sha_diff"]["candidate_sha"] != prev_sha_git
            or d_prb["sha_diff"]["previous_sha"] != head_sha
        ):
            print(f"partial-timestamp rollback was misordered by ancestry: {gs_prb} {hfs_prb} {d_prb}", file=sys.stderr)
            return 1

    # Boundary RFC 3339 timezone offsets (0001-01-01+00:01 and 9999-12-31-00:01) must never raise OverflowError.
    soak_extreme_tz = {
        **soak_clean,
        "by_git_sha": {
            "aaaa111": {
                "latest_recorded_at": "0001-01-01T00:00:00+00:01",
                "by_input_language": {"he": {"turns": 5, "eos_drag_p50_ms": 600, "eos_drag_p95_ms": 800}},
            },
            "bbbb222": {
                "latest_recorded_at": "9999-12-31T23:59:59-00:01",
                "by_input_language": {"he": {"turns": 5, "eos_drag_p50_ms": 650, "eos_drag_p95_ms": 1000}},
            },
        },
    }
    gs_etz, hfs_etz, d_etz = evaluate_soak_health_report(
        soak_extreme_tz, baseline=baseline, unit="quack@192.0.2.10", since="24h", repro_cmd="test"
    )
    if gs_etz.status != "fail" or not hfs_etz or d_etz["sha_diff"]["candidate_sha"] != "bbbb222":
        print(f"extreme RFC 3339 offsets failed to evaluate cleanly: {gs_etz} {hfs_etz} {d_etz}", file=sys.stderr)
        return 1

    # Blank timestamp strings ("", "   ") must NOT trigger git ancestry fallback, and non-ASCII
    # fractional digits (e.g. Arabic-Indic U+0661) must be rejected as malformed (order_resolved=False).
    if len(chain_shas) == 3 and len(set(chain_shas)) == 3:
        for blank_ts in ("", "   "):
            soak_blank_ts = {
                **soak_clean,
                "by_git_sha": {
                    prev_sha_git: {"wake_total_cpu_p95_pct": 10.0},
                    head_sha: {"latest_recorded_at": blank_ts, "wake_total_cpu_p95_pct": 15.0},
                },
            }
            gs_blk, hfs_blk, d_blk = evaluate_soak_health_report(
                soak_blank_ts, baseline=baseline, unit="quack@192.0.2.10", since="24h", repro_cmd="test"
            )
            if gs_blk.status != "pass" or hfs_blk or d_blk["sha_diff"]["order_resolved"] is not False:
                print(f"blank timestamp {blank_ts!r} triggered ancestry fallback: {gs_blk} {hfs_blk} {d_blk}", file=sys.stderr)
                return 1
    soak_nonascii_frac = {
        **soak_clean,
        "by_git_sha": {
            "aaaa111": {
                "latest_recorded_at": "2026-12-10T11:00:00.9Z",
                "by_input_language": {"he": {"turns": 5, "eos_drag_p50_ms": 600, "eos_drag_p95_ms": 800}},
            },
            "bbbb222": {
                "latest_recorded_at": "2026-12-10T11:00:00.\u0661Z",
                "by_input_language": {"he": {"turns": 5, "eos_drag_p50_ms": 650, "eos_drag_p95_ms": 1000}},
            },
        },
    }
    gs_na, hfs_na, d_na = evaluate_soak_health_report(
        soak_nonascii_frac, baseline=baseline, unit="quack@192.0.2.10", since="24h", repro_cmd="test"
    )
    if gs_na.status != "pass" or hfs_na or d_na["sha_diff"]["order_resolved"] is not False:
        print(f"non-ASCII fractional digit was accepted as valid RFC 3339: {gs_na} {hfs_na} {d_na}", file=sys.stderr)
        return 1

    for bad_soak in (
        {"self_echo_count": 1},
        {"pcm24k_zero_dropout_count": 2},
        {"wake_eval_duty_p95_pct": 25.5},
        {"wake_total_cpu_p95_pct": 25.5},
        {"wedged_resume_without_transcript_count": 1},
        {"audible_empty_said_reply_count": 1},
        {"pre_post_duplicate_audio_turns": 1},
        {"duplicate_same_turn_tool_count": 1},
        {"sub2s_local_vad_barge_in_count": 3},
        {
            "by_input_language": {
                "en": {"eos_drag_sample_count": 10, "eos_drag_p50_ms": 500, "eos_drag_p95_ms": 800},
                "he": {"eos_drag_sample_count": 10, "eos_drag_p50_ms": 1200, "eos_drag_p95_ms": 1600},
            }
        },
        {
            "by_input_language": {
                "en": {"eos_drag_sample_count": 10, "eos_drag_p50_ms": 500, "eos_drag_p95_ms": 800},
                "he": {"eos_drag_sample_count": 10, "eos_drag_p50_ms": 900, "eos_drag_p95_ms": 2700},
            }
        },
        {
            "by_git_sha": {
                "aaaa111": {**soak_clean["by_git_sha"]["aaaa111"]},
                "bbbb222": {
                    **soak_clean["by_git_sha"]["bbbb222"],
                    "wake_total_cpu_p95_pct": 22.5,
                },
            }
        },
        {
            "by_git_sha": {
                "aaaa111": {**soak_clean["by_git_sha"]["aaaa111"]},
                "bbbb222": {
                    **soak_clean["by_git_sha"]["bbbb222"],
                    "by_input_language": {
                        "en": {"turns": 5, "eos_drag_p50_ms": 500, "eos_drag_p95_ms": 800},
                        "he": {"turns": 5, "eos_drag_p50_ms": 700, "eos_drag_p95_ms": 1400},
                    },
                },
            }
        },
        {"aec_active_turns": 2, "aec_erle_sample_count": 0},
        {"aec_active_turns": 2, "aec_active_missing_erle_turns": 1, "aec_erle_sample_count": 1},
        {"hard_violations": [{"code": "voice_sound_overlap", "severity": "hard", "count": 1, "message": "overlap"}]},
    ):
        bad_payload = {**soak_clean, **bad_soak}
        gs_bad, hfs_bad, _ = evaluate_soak_health_report(
            bad_payload, baseline=baseline, unit="quack@192.0.2.10", since="24h", repro_cmd="test"
        )
        if gs_bad.status != "fail" or not hfs_bad:
            print(f"soak violation {bad_soak} was not rejected", file=sys.stderr)
            return 1

    # Exercise the actual CLI and on-disk receipt, without depending on host credentials.
    from contextlib import ExitStack, redirect_stderr, redirect_stdout
    from io import StringIO

    # A focused run covers exactly the selected activities, even across both crates.
    with (tempfile.TemporaryDirectory() as tmp, patch.dict(os.environ, {"HOME": tmp}, clear=True),
          patch.object(platform, "system", return_value="Linux"), patch.object(platform, "machine", return_value="x86_64"),
          patch(__name__ + "._container_runtime", return_value="docker"),
          patch(__name__ + "._container_image_present", return_value=True)):
        cache = Path(tmp) / ".cache"
        (cache / "quack-target-amd64").mkdir(parents=True)
        for dep in ("quack-webrtc-amd64/prefix/lib/libwebrtc-audio-processing-2.so.1",
                    "quack-ort/onnxruntime-linux-x64-local/lib/libonnxruntime.so"):
            if _focused_builder():
                raise AssertionError("incomplete native cache cannot select a builder")
            (cache / dep).parent.mkdir(parents=True)
            (cache / dep).touch()
        if _focused_builder().get("QUACK_BUILDER_PLATFORM") != "linux/amd64":
            raise AssertionError("existing native cache was missed")
        os.environ["QUACK_TARGET_CACHE"] = tmp
        if _focused_builder():
            raise AssertionError("focused runs must respect explicit builder options")

    wanted = ["music-media", "home"]
    argv = ["quack-eval.py", "--gate", "regressions", "--json",
            "--activity", "music-media", "--activity", "home", "--activity", "home"]
    seen = []

    def selected_cargo(cmd):
        cases = cmd[cmd.index("--exact") + 1:]
        if (not cases or "--offline" not in cmd[:cmd.index("--")] or os.environ.get("QUACK_0DB_QA") != "1"
                or "QUACK_ALLOW_SPEAKER_AUDIO" in os.environ or "QUACK_VOICE_LIVE_EVAL" in os.environ):
            raise AssertionError("focused activity must run silently and offline")
        seen.extend(cases)
        return subprocess.CompletedProcess(cmd, 0, cargo((), tuple(cases)), ""), None

    with (patch.object(sys, "argv", argv), redirect_stdout(StringIO()) as out,
          patch.dict(os.environ, QUACK_VOICE_LIVE_EVAL="1", QUACK_ALLOW_SPEAKER_AUDIO="1"),
          patch(__name__ + "._focused_builder", return_value={}),
          patch(__name__ + ".run_simple_gate", side_effect=AssertionError("unexpected grader")),
          patch(__name__ + "._run_quack_cargo", side_effect=selected_cargo)):
        if main() != 0:
            raise AssertionError("focused activities failed")
    focused = json.loads(out.getvalue())
    gate, = focused["gates"]
    if (focused["scope"] != "focused-regressions" or focused["activities"] != wanted
            or [c["id"] for c in gate["subchecks"]] != wanted
            or sorted(seen) != sorted(c for area in wanted for c in FAMILY_CASES[area])
            or gate["repro_cmd"] != focused["repro_cmd"] or shlex.split(gate["repro_cmd"])[2:] != argv[1:-2]):
        raise AssertionError("focused activity selection or repro did not match")
    case, *others = FAMILY_CASES["privacy"]  # One crate, so the other suite must be skipped.
    for failed, expected in (((case,), "known"), ((), "fail")):
        res = subprocess.CompletedProcess([], int(bool(failed)), cargo(failed, tuple(others)), "")
        with patch(__name__ + "._run_quack_cargo", side_effect=[(res, None)]):
            gate = run_core_lib_tests_gate(regressions_only=True, known=[case], activities=["privacy"])
        if gate.status != expected or gate.subchecks[0]["status"] != expected:
            raise AssertionError("a missing case is not a known failure")
    with patch(__name__ + "._run_quack_cargo", return_value=(None, "offline builder missing")):
        gate = run_core_lib_tests_gate(regressions_only=True, activities=wanted)
    if gate.status != "fail" or [c["id"] for c in gate.subchecks if c["status"] == "fail"] != wanted:
        raise AssertionError("unavailable builder must leave selected activities unverified")
    for invalid in (["--gate", "release"], ["--gate", "household"], ["--scope", "voice"]):
        with patch.object(sys, "argv", ["quack-eval.py", *invalid, "--activity", "home"]), redirect_stderr(StringIO()):
            try:
                main()
            except SystemExit as exc:
                if exc.code != 2:
                    raise
            else:
                raise AssertionError("activity filters escaped the development gate")

    with tempfile.TemporaryDirectory(prefix="offline-release-") as td, ExitStack() as stack:
        receipt = Path(td) / "receipt.json"
        for name in ("_load_gemini_api_key_silent", "run_live_v2_trials"):
            stack.enter_context(patch(f"{__name__}.{name}", side_effect=AssertionError(name)))
        stack.enter_context(patch.object(sys, "argv", [
            "quack-eval.py", "--gate", "release", "--write-receipt", str(receipt), "--json",
        ]))
        stack.enter_context(patch(__name__ + "._current_git_sha", return_value="abcd" * 3))
        edits = stack.enter_context(patch(__name__ + "._uncommitted", return_value=False))
        # Each grader's own self-test runs for real once. The loop below checks verdicts, not graders.
        real_gate, graded = run_simple_gate, {}

        def run_once(gate_id: str, *command: Any) -> GateResult:
            if gate_id not in graded:
                graded[gate_id] = real_gate(gate_id, *command)
            return replace(graded[gate_id])

        stack.enter_context(patch(__name__ + ".run_simple_gate", side_effect=run_once))
        stack.enter_context(patch.dict(os.environ, {}, clear=True))
        results = [GateResult(gid, "pass", 1, "fixture", "test") for gid in (
            "invariants-check", "invariants-selftest", "spdx-check",
            "private-check", "brand-assets-check", "knowledge-stack",
        )]
        stack.enter_context(patch(__name__ + ".run_hygiene_gates", return_value=results))
        missing_promotion = GateResult("voice-promotion", "blocked", 1, "", "",
                                       voice=dict(tier=None, done_met=False, unmeasured_models=[]))
        full_release_promotion = GateResult("voice-promotion", "pass", 1, "", "",
                                            voice=dict(tier="release", done_met=True, unmeasured_models=[], done_gaps={}))
        canary_degraded_promotion = GateResult(
            "voice-promotion", "canary-degraded", 1, "", "",
            subchecks=[dict(id="grok-voice-latest", status="canary-degraded", done_met=False, details="family_simple_completion")],
            voice=dict(tier="canary", done_met=False, unmeasured_models=["gpt-live-1.2-codex"],
                       done_gaps={"unmeasured_models": ["gpt-live-1.2-codex"], "models": {"grok-voice-latest": {"family_simple_completion": {"actual": 0.73, "target": 0.98}}}}),
        )
        compare_builds = stack.enter_context(patch(__name__ + ".run_promotion_gate", return_value=full_release_promotion))
        for runner, gid in [
            ("run_voice_bakeoff_selftest_gate", "voice-bakeoff-selftest"),
            ("run_quack_qa_selftest_gate", "quack-qa-selftest"),
            ("run_wake_bench_selftest_gate", "wake-bench-selftest"),
            ("run_core_lib_tests_gate", "core-lib-tests"),
            ("run_voice_gate", "voice-eval"),
            ("run_voice_facade_ab_gate", "voice-facade-ab"),
            ("run_fast_voice_closed_loop_gate", "voice-fast-closed-loop"),
            ("run_voice_duplex_scorecard_gate", "voice-duplex-scorecard"),
            ("run_lab_standin_gate", "lab-standin"),
            ("run_quackctl_health_selfcheck_gate", "quackctl-health-selfcheck"),
            ("run_spatial_scorecard_gate", "spatial-acoustic-scorecard"),
            ("run_stop_tflite_recall_gate", "stop-tflite-0db-recall"),
        ]:
            stack.enter_context(patch(f"{__name__}.{runner}", return_value=GateResult(gid, "pass", 1, "", "")))
        metrics = dict(faph=0.1, frr=0.01, eval_duty_pct=1.0, eval_total_cpu_pct=2.0, adapt_max_neg_margin=0.9)
        stack.enter_context(patch(__name__ + ".run_whisper_wake_bench_gate",
                                  return_value=(GateResult("whisper-wake-bench", "pass", 1, "", ""), metrics)))
        def release_status(extra_argv: list[str] | None = None) -> tuple[int, dict]:
            argv = ["quack-eval.py", "--gate", "release", "--write-receipt", str(receipt), "--json", *(extra_argv or [])]
            with patch.object(sys, "argv", argv), redirect_stdout(StringIO()):
                rc = main()
            return rc, json.loads(receipt.read_text())

        # Full DONE release (all models measured, DONE met) -> status="pass", rc=0.
        rc, data = release_status()
        if compare_builds.call_args.kwargs["models"] is not None:
            raise AssertionError("release must check all providers by default")
        if (rc or data.get("mode") != "offline" or data["status"] != "pass" or data["done_met"] is not True
                or data["unmeasured_models"] != [] or "stochastic_rates" in data
                or (data["schema_version"], data["voice"]["tier"]) != (4, "release")):
            raise AssertionError(f"full DONE release must produce a passing receipt: rc={rc} data={data}")
        # Negative control: bare --gate release with unmet DONE / unmeasured model FAILS CLOSED (rc=1) and NEVER stamps "pass".
        compare_builds.return_value = canary_degraded_promotion
        rc, data = release_status()
        if (rc == 0 or data["status"] != "canary-degraded" or data["done_met"] is not False
                or data["unmeasured_models"] != ["gpt-live-1.2-codex"]
                or data["checks"]["voice-promotion"] != "canary-degraded"):
            raise AssertionError(f"bare --gate release must fail closed as canary-degraded: rc={rc} data={data}")
        rc, data = release_status(["--skip-openai"])
        if (compare_builds.call_args.kwargs["models"] != ["grok-voice-latest"] or rc == 0
                or data["status"] != "canary-degraded" or data["canary_allowed"]):
            raise AssertionError("--skip-openai must require Grok evidence without opting into a canary")
        # Explicit canary downgrade (--voice-target maintenance or --allow-canary) exits 0 when canary.blockers==[],
        # while receipt STILL stamps "canary-degraded" and done_met=False — NEVER green-washed "pass".
        for canary_flags in (["--voice-target", "maintenance"], ["--allow-canary"],
                             ["--skip-openai", "--voice-target", "maintenance"]):
            rc, data = release_status(canary_flags)
            if (rc != 0 or data["status"] != "canary-degraded" or data["done_met"] is not False
                    or data["canary_allowed"] is not True or data["unmeasured_models"] != ["gpt-live-1.2-codex"]
                    or data["checks"]["voice-promotion"] != "canary-degraded"):
                raise AssertionError(f"explicit canary flags {canary_flags} must keep honest canary-degraded receipt: rc={rc} data={data}")
        with redirect_stderr(StringIO()):
            try:
                release_status(["--skip-openai", "--voice-model", "gpt-live-1.2-codex"])
            except SystemExit as exc:
                if exc.code != 2:
                    raise
            else:
                raise AssertionError("--skip-openai must conflict with --voice-model")
        # Negative control: write_eval_receipt refuses "pass" if voice_evidence comparison has status=="fail".
        bad_ev_payload = dict(data, status="pass", done_met=True,
                              voice=dict(tier="release", done_met=True, unmeasured_models=[]),
                              gates=[dict(id="voice-promotion", status="pass", subchecks=[dict(id="grok-voice-latest", status="pass", comparison=dict(status="fail", done_met=False))])])
        try:
            write_eval_receipt(receipt, bad_ev_payload)
            raise AssertionError("write_eval_receipt allowed pass with failing voice_evidence comparison")
        except ValueError:
            pass
        # A known failure stays visible in the receipt without blocking full release when voice DONE is met.
        compare_builds.return_value = full_release_promotion
        results[0].status = "known"
        results[0].subchecks = [{"id": "contract", "status": "known"}]
        rc, data = release_status()
        if rc or data["status"] != "pass" or data["checks"]["invariants-check"] != "known":
            raise AssertionError("a known failure must stay visible without blocking")
        results[0].status, results[0].subchecks = "pass", None
        edits.return_value = True
        if not release_status()[0]:
            raise AssertionError("a receipt covered uncommitted edits")
        edits.return_value = False
        compare_builds.return_value = missing_promotion
        rc, data = release_status()
        if not rc or data["status"] == "pass" or data["checks"]["voice-promotion"] != "blocked":
            raise AssertionError("missing provider evidence allowed promotion")
        compare_builds.return_value = GateResult("voice-promotion", "fail", 1, "", "",
                                                 voice=dict(tier=None, done_met=False, unmeasured_models=[]))
        rc, data = release_status(["--voice-target", "maintenance", "--allow-canary"])
        if not rc or data["status"] != "fail" or data["checks"]["voice-promotion"] != "fail":
            raise AssertionError("failed voice comparison allowed promotion even with canary flags")
        compare_builds.return_value = full_release_promotion
        os.environ["QUACK_VOICE_LIVE_EVAL"] = "1"
        if release_status()[0]:
            raise AssertionError("an inherited live opt-in must not change release behavior")
        results[0].subchecks = [{"id": "required", "status": "skip"}]
        if not release_status()[0]:
            raise AssertionError("nested skip accepted")
        results[0].subchecks = None
        metrics["frr"] = 1.0
        if not release_status()[0]:
            raise AssertionError("wake regression accepted")
        del metrics["frr"]
        if not release_status()[0]:
            raise AssertionError("missing deterministic metric accepted")
        metrics["frr"] = 0.01
        results.pop()
        if not release_status()[0]:
            raise AssertionError("missing gate accepted")

    # Schema v2 scorecard remains compatible with existing evaluation consumers.
    sc_v2 = build_eval_scorecard_v2(
        gate_label="live",
        scope_label=None,
        gates=[g_pass],
        git_sha="deadbeef1234",
        baseline_sha=str(baseline["baseline_sha"]),
        deltas_vs_baseline=deltas_ok,
        hard_failures=[],
        stochastic_rates=sr_pass,
        repro_cmd=VOICE_LIVE_REPRO,
        total_ms=12.5,
    )
    req_v2 = {
        "schema_version",
        "gate",
        "status",
        "git_sha",
        "baseline_sha",
        "deltas_vs_baseline",
        "hard_failures",
        "stochastic_rates",
        "gates",
        "repro_cmd",
    }
    if sc_v2["schema_version"] != 2 or not req_v2.issubset(sc_v2.keys()):
        print(f"schema v2 envelope incomplete: {sc_v2.keys()}", file=sys.stderr)
        return 1
    msg = (
        "quack-eval self-test: container runtime, OS, voice, media, baseline monotonicity, 3-trial pass^3/pass@3, "
        "hard-invariant separation (incl. 5 double-response/barge-in counters), per-language end_of_speech_ms, "
        "multi-thread wake CPU, soak violations, schema v2, voice tiers, and offline receipt v4 passed"
    )
    if as_json:
        print(
            _dumps_strict_json(
                {
                    "schema_version": 2,
                    "suite": "quack-eval",
                    "mode": "self-test",
                    "status": "pass",
                    "passed": 1,
                    "skipped": 0,
                    "failed": 0,
                    "total_ms": round((time.perf_counter() - t_st) * 1000.0, 2),
                    "details": msg,
                    "hard_invariant_count": len(HARD_INVARIANT_ALIASES),
                },
                indent=2,
            )
        )
    else:
        print(msg)
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--self-test", action="store_true", help="Test OS, voice, 3-gate baseline, stochastic pass^k, and soak verdicts")
    parser.add_argument(
        "--gate",
        choices=["fast", "regressions", "household", "audio", "lab-standin", "release", "live", "soak"],
        default=None,
        help="Household combines regressions, duplex and paired voice evidence. Lab-standin runs $0 0 dB full-path household_lab. Release requires fast, audio, duplex, lab-standin, and promotion checks. Soak scores field data on the unit.",
    )
    parser.add_argument(
        "--scope",
        choices=["hygiene", "docs", "os", "gpu", "spatial", "voice", "voice-ownership", "voice-live", "voice-v2", "media", "ui", "board", "qa-v2", "all"],
        default=None,
        help="Legacy scope selector (mapped cleanly onto gates; default: os when --gate is omitted)",
    )
    parser.add_argument(
        "--trials",
        type=int,
        default=None,
        help="Number of trials k for --gate live stochastic pass^k / pass@k evaluation (default: 3)",
    )
    parser.add_argument(
        "--unit",
        metavar="USER@HOST",
        default=None,
        help="SSH target (<user@host>) for --gate soak",
    )
    parser.add_argument(
        "--since",
        default="24h",
        help="Lookback window for --gate soak (default: 24h)",
    )
    parser.add_argument(
        "--export-failures-dir",
        metavar="DIR",
        default=None,
        help="Optional directory for anonymized failure fixture export during --gate soak",
    )
    parser.add_argument(
        "--baseline",
        type=Path,
        default=DEFAULT_BASELINE_PATH,
        help=f"Path to monotonic baseline JSON (default: {DEFAULT_BASELINE_PATH})",
    )
    parser.add_argument(
        "--write-receipt",
        type=Path,
        default=None,
        help="Optional SHA-stamped receipt output path (default on --gate release: .quack-eval-receipt.json)",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        help="Print ONLY a single valid schema_version=2 JSON scorecard to stdout",
    )
    parser.add_argument(
        "--case",
        metavar="SUBSTR",
        default=None,
        help="Forwarded to test-quackos-offline.py when running os/all",
    )
    parser.add_argument(
        "--out",
        metavar="DIR",
        default=None,
        help="Output directory override for voice/audio/release artifacts",
    )
    parser.add_argument("--voice-evidence", type=Path, metavar="DIR",
                        help="Candidate quackctl plus <model>/{reference,candidate} dialogue reports")
    parser.add_argument("--activity", action="append", choices=tuple(FAMILY_CASES),
                        help="Run only these offline activities with --gate regressions (repeatable, development only)")
    parser.add_argument("--deployment-tier", type=int, choices=(1, 2, 3, 4),
                        help="Verify deployment scope and record fresh or reused checks")
    parser.add_argument("--installed-build", action="append", help="Verified installed revision (repeatable)")
    parser.add_argument("--with-os", action="store_true", help="Require the offline OS checks for an overlay")
    parser.add_argument("--voice-target", choices=_dialogue_tool()["VOICE_TARGETS"],
                        help="The complaint a voice change fixes, or maintenance if it claims no improvement")
    models = parser.add_mutually_exclusive_group()
    models.add_argument("--voice-model", action="append", choices=_dialogue_tool()["MODELS"],
                        help="Restrict paired voice evidence to specific model(s) (repeatable; caps verdict at canary-degraded when any model is omitted)")
    models.add_argument("--skip-openai", dest="voice_model", action="store_const", const=["grok-voice-latest"],
                        help="Check only Grok paired evidence. OpenAI stays unmeasured and the best possible verdict is canary-degraded.")
    parser.add_argument(
        "--allow-canary",
        action="store_true",
        help="Allow exit 0 on a canary-degraded verdict (zero hard failures and zero canary blockers, while DONE voice targets remain unmet or models are unmeasured). Receipt still records status='canary-degraded', never 'pass'.",
    )
    args = parser.parse_args()
    if args.activity and (args.gate != "regressions" or args.self_test):
        parser.error("--activity requires --gate regressions and cannot qualify a release")
    if args.self_test:
        return run_verdict_selftest(as_json=args.json)

    if args.gate and args.scope:
        parser.error("Choose a gate or a scope")
    if args.deployment_tier or args.installed_build or args.with_os:
        if not (args.deployment_tier and args.installed_build and args.gate == "release" and args.voice_target):
            parser.error("tiered validation needs --gate release, --deployment-tier, --installed-build and --voice-target")
        if args.deployment_tier == 4 and (args.voice_model or args.allow_canary):
            parser.error("full qualification requires every model and cannot permit a canary")
    if (args.voice_evidence or args.voice_target or args.voice_model or args.allow_canary) and args.gate not in ("release", "household"):
        parser.error("--voice-evidence, --voice-target, --voice-model, --skip-openai and --allow-canary require --gate household or release")
    if args.write_receipt and args.gate != "release":
        parser.error("Only --gate release writes deployment receipts")
    if args.gate == "release" and args.baseline.resolve() != DEFAULT_BASELINE_PATH.resolve():
        parser.error("--gate release requires the canonical eval/baseline.json")
    if args.trials is not None and (args.gate != "live" or args.trials < 1):
        parser.error("--trials requires --gate live and a positive count")
    if args.gate in ("release", "household", "regressions", "lab-standin") or args.scope == "voice":
        # Child QA processes inherit the environment, including stale live opt-ins.
        for name in ("QUACK_VOICE_LIVE_EVAL", "QUACK_ALLOW_SPEAKER_AUDIO", "QUACK_CARGO_MOUNT_SECRETS"):
            os.environ.pop(name, None)
        os.environ["QUACK_0DB_QA"] = "1"

    if args.gate == "soak" and not args.unit:
        print("Error: --gate soak requires --unit <user@host>", file=sys.stderr)
        return 2

    t_start = time.perf_counter()
    git_sha = _current_git_sha()
    try:
        baseline = load_baseline(args.baseline)
        baseline_sha = str(baseline.get("baseline_sha") or "unknown")
    except (OSError, json.JSONDecodeError, ValueError) as exc:
        baseline = {"baseline_sha": "invalid", "measured_metrics": {}, "audio_thresholds": {}, "stochastic_thresholds": {}}
        baseline_sha = "invalid"
        baseline_err = str(exc)
    else:
        baseline_err = None

    gates: list[GateResult] = []
    household = baseline.get("voice_reference") or {"git_sha": "", "proofs_at": "", "known_failures": {},
                                                    "interruptions": HOUSEHOLD_DONE, "lab_standin_known_failures": {}}
    known, interruptions = household["known_failures"], household["interruptions"]
    lab_known = household.get("lab_standin_known_failures") or {}
    hard_failures: list[dict[str, Any]] = []
    stochastic_rates: dict[str, Any] = {}
    candidate_metrics: dict[str, float] = {}
    deltas_vs_baseline: dict[str, Any] = {}

    if baseline_err is not None:
        gates.append(
            GateResult(
                id="baseline-contract",
                status="fail",
                duration_ms=0.0,
                details=f"invalid baseline {args.baseline}: {baseline_err}",
                repro_cmd="python3 tools/check-invariants.py",
            )
        )
        hard_failures.append({"invariant": "baseline_contract", "details": baseline_err})

    def _voice_grader_checks() -> None:
        for name in ("field", "dialogue", "room", "promotion", "lab"):
            cmd = [sys.executable, f"tools/quack-{name}-eval.py", "--self-test", "--json"]
            gates.append(run_simple_gate(f"{name}-eval-selftest", cmd, shlex.join(cmd)))

    def _run_gate_fast() -> None:
        gates.extend(run_hygiene_gates())
        _voice_grader_checks()
        gates.append(run_voice_bakeoff_selftest_gate())
        gates.append(run_quack_qa_selftest_gate())
        gates.append(run_wake_bench_selftest_gate())
        gates.append(run_core_lib_tests_gate(require_runnable=True, known=known))
        gates.append(run_voice_gate(require_runnable=True))
        gates.append(run_voice_facade_ab_gate(require_runnable=True))
        gates.append(run_fast_voice_closed_loop_gate(require_runnable=True))
        gates.append(run_quackctl_health_selfcheck_gate(require_runnable=True))

    def _run_gate_audio() -> None:
        wb_gate, wb_metrics = run_whisper_wake_bench_gate(out_dir_override=args.out, baseline=baseline)
        gates.append(wb_gate)
        candidate_metrics.update(wb_metrics)
        gates.append(run_spatial_scorecard_gate(require_runnable=True, out_dir_override=args.out))
        gates.append(run_stop_tflite_recall_gate(require_runnable=True))

    effective_scope = args.scope or ("os" if args.gate is None else None)
    gate_label = args.gate or f"scope:{effective_scope}"
    context = paid_plan = None

    if args.activity:
        effective_scope = "focused-regressions"
        native = _focused_builder()
        os.environ.update(native)
        try:
            focused = run_core_lib_tests_gate(regressions_only=True, known=known, activities=args.activity)
        finally:
            for key in native:
                os.environ.pop(key, None)
        gates.append(focused)
        require_executed_gates(gates)
        repro_cmd = focused.repro_cmd
    elif args.gate in ("regressions", "household"):
        _voice_grader_checks()
        gates.append(run_core_lib_tests_gate(regressions_only=True, known=known))
        if args.gate == "household":
            gates.append(run_voice_duplex_scorecard_gate(True, known=known, household=interruptions))
            gates.append(run_promotion_gate(args.voice_evidence, reference=household,
                                            target=args.voice_target, gates=gates,
                                            models=args.voice_model))
        require_executed_gates(gates)
        repro_cmd = f"python3 tools/quack-eval.py --gate {args.gate} --json"
    elif args.gate == "fast":
        _run_gate_fast()
        require_executed_gates(gates)
        repro_cmd = "python3 tools/quack-eval.py --gate fast --json"
    elif args.gate == "audio":
        _run_gate_audio()
        require_executed_gates(gates)
        repro_cmd = "python3 tools/quack-eval.py --gate audio --json"
    elif args.gate == "lab-standin":
        gates.append(run_lab_standin_gate(require_runnable=True, out_dir_override=args.out, known=lab_known))
        require_executed_gates(gates)
        repro_cmd = LAB_STANDIN_REPRO
    elif args.gate == "release":
        def progress(stage):
            if args.deployment_tier:
                elapsed = time.perf_counter() - t_start
                print(f"[Tier {args.deployment_tier} · {elapsed:.1f}s] {stage}", file=sys.stderr, flush=True)

        if args.deployment_tier:
            progress(f"Checking {git_sha} against installed builds and saved evidence")
            try:
                context = _deployment_context(args, git_sha, household)
            except (OSError, ValueError, subprocess.SubprocessError) as exc:
                parser.error(str(exc))
            for name in context[1]["extra"]:
                progress("Checking both UI orientations" if name == "ui" else "Checking OS recovery")
                if name == "ui":
                    cmd = [sys.executable, "tools/quack-routine-ui.py", "--json"]
                    check = run_simple_gate("routine-ui", cmd, shlex.join(cmd))
                else:
                    check = run_quackos_offline_gate(None)
                context[1][name] = check.status
                if check.status != "pass":
                    hard_failures.append({"invariant": check.id, "details": check.details})
        progress("Running offline code and voice checks")
        _run_gate_fast()
        progress("Checking wake and room acoustics")
        _run_gate_audio()

        def acoustic_checks():
            progress("Testing interruptions")
            duplex = run_voice_duplex_scorecard_gate(True, known=known, household=interruptions)
            progress("Running the local voice lab")
            return [duplex, run_lab_standin_gate(require_runnable=True, out_dir_override=args.out, known=lab_known)]

        gates.extend(_deployment_checks(context, git_sha, acoustic_checks) if context else acoustic_checks())
        if context and context[1]["reused"]:
            progress("Reused " + ", ".join(context[1]["reused"]))
        progress("Checking promotion requirements offline")
        promotion = run_promotion_gate(args.voice_evidence, reference=household,
                                       target=args.voice_target, gates=gates, models=args.voice_model)
        if context:
            paid_plan = _mark_missing_pairs(promotion, context, gates)
        gates.append(promotion)
        require_executed_gates(gates)
        repro_cmd = "python3 tools/quack-eval.py --gate release --json"
    elif args.gate == "live":
        trials = args.trials or baseline["stochastic_thresholds"].get("default_trials", 3)
        rel_gates, rel_hard, rel_stoch, rel_metrics = run_live_v2_trials(
            trials=trials,
            out_dir_override=args.out,
            baseline=baseline,
        )
        gates.extend(rel_gates)
        hard_failures.extend(rel_hard)
        stochastic_rates.update(rel_stoch)
        candidate_metrics.update(rel_metrics)
        repro_cmd = f"QUACK_VOICE_LIVE_EVAL=1 python3 tools/quack-eval.py --gate live --trials {trials} --json"
    elif args.gate == "soak":
        soak_gate, soak_hard, soak_deltas = run_soak_gate(
            args.unit,
            since=args.since,
            export_failures_dir=args.export_failures_dir,
            baseline=baseline,
        )
        gates.append(soak_gate)
        gates.append(run_household_field_gate(args.unit, args.since))
        hard_failures.extend(soak_hard)
        deltas_vs_baseline.update(soak_deltas)
        repro_cmd = f"python3 tools/quack-eval.py --gate soak --unit {shlex.quote(args.unit)} --since {shlex.quote(args.since)} --json"
    else:
        assert effective_scope is not None
        repro_cmd = f"python3 tools/quack-eval.py --scope {effective_scope} --json"
        if effective_scope in ("hygiene", "docs", "os", "all"):
            gates.extend(run_hygiene_gates())

        if effective_scope in ("os", "all"):
            gates.append(run_quackos_offline_gate(args.case))
            gates.append(
                run_simple_gate(
                    "qemu-virt-dry-run",
                    ["./os/boards/qemu-virt/run-qemu-test.sh", "--dry-run"],
                    "./os/boards/qemu-virt/run-qemu-test.sh --dry-run",
                )
            )
            gates.append(run_quack_init_qemu_gate())

        if effective_scope in ("gpu", "all"):
            gates.append(run_gpu_gles3_gate())

        if effective_scope == "spatial":
            gates.append(
                run_spatial_scorecard_gate(
                    require_runnable=True,
                    out_dir_override=args.out,
                )
            )

        if effective_scope in ("voice-ownership", "voice", "all"):
            gates.append(run_voice_ownership_gate())

        if effective_scope in ("voice", "all"):
            _voice_grader_checks()
            gates.append(run_core_lib_tests_gate(regressions_only=True, known=known))
            gates.append(run_voice_bakeoff_selftest_gate())
            gates.append(run_quack_qa_selftest_gate())
            gates.append(run_wake_bench_selftest_gate())
            gates.append(run_voice_gate(require_runnable=effective_scope == "voice"))
            gates.append(run_voice_facade_ab_gate(require_runnable=effective_scope == "voice"))
            gates.append(run_spatial_scorecard_gate(require_runnable=effective_scope == "voice"))
            gates.append(run_voice_duplex_scorecard_gate(effective_scope == "voice", known=known,
                                                         household=interruptions))

        if effective_scope in ("media", "all"):
            gates.append(run_media_gate(require_runnable=effective_scope == "media"))

        if effective_scope == "voice-v2":
            cmd = [sys.executable, "tools/quack-qa.py", "voice-bench", "--provider", "gemini", "--json"]
            if os.environ.get("QUACK_VOICE_LIVE_EVAL") == "1":
                cmd.append("--critic")
            if args.out:
                cmd.extend(["--out", args.out])
            gates.append(run_simple_gate("voice-v2", cmd, shlex.join(cmd)))

        if effective_scope == "voice-live":
            gates.extend(run_voice_live_gates(args.out))

        if effective_scope == "qa-v2":
            gates.append(run_quack_qa_selftest_gate())

        if effective_scope in ("board", "ui", "all"):
            gates.append(run_board_gate())

        if effective_scope in ("ui", "all"):
            if effective_scope == "ui":
                gates.append(run_quack_qa_selftest_gate())
            gates.append(run_screen_regressions_gate())
            gates.append(run_ui_gate())

        if effective_scope in ("all", "voice", "media", "os"):
            require_executed_gates(gates)

    if candidate_metrics:
        metric_deltas, baseline_regs = compare_metrics_against_baseline(candidate_metrics, baseline)
        deltas_vs_baseline.update(metric_deltas)
        if baseline_regs:
            for reg in baseline_regs:
                hard_failures.append({"invariant": "baseline_regression", "details": reg})
        gates.append(
            GateResult(
                id="monotonic-baseline-lock",
                status="pass" if not baseline_regs else "fail",
                duration_ms=0.0,
                details=(
                    f"zero regressions vs baseline {baseline_sha} ({len(candidate_metrics)} metrics checked)"
                    if not baseline_regs
                    else "; ".join(baseline_regs)
                ),
                repro_cmd=repro_cmd,
                artifacts=[str(args.baseline)],
            )
        )

    if args.gate == "release":
        if _uncommitted() or (context and _current_git_sha() != git_sha):
            hard_failures.append({"invariant": "uncommitted_changes"})
        required = baseline.get("release_checks") or []
        if not required or sorted(g.id for g in gates) != sorted(required):
            hard_failures.append({"invariant": "release_check_coverage"})
        for metric in ("faph", "frr", "eval_duty_pct", "adapt_max_neg_margin", "eval_total_cpu_pct"):
            if metric not in deltas_vs_baseline:
                hard_failures.append({"invariant": "missing_release_metric", "metric": metric})
        for gate in gates:
            if args.deployment_tier == 4 and gate.status == "known":
                hard_failures.append({"invariant": "full_release_shortfall", "gate": gate.id})
            allowed_sub = ("pass", "known", "canary-degraded") if gate.id == "voice-promotion" else ("pass", "known")
            pending = list(gate.subchecks or [])
            while pending:
                check = pending.pop()
                if check.get("status") not in allowed_sub:
                    hard_failures.append({"invariant": "incomplete_subcheck", "gate": gate.id})
                    break
                pending.extend(check.get("subchecks") or [])

    total_ms = round((time.perf_counter() - t_start) * 1000.0, 2)
    passed = sum(1 for g in gates if g.status == "pass")
    canary_degraded = sum(1 for g in gates if g.status == "canary-degraded")
    known_count = sum(1 for g in gates if g.status == "known")
    skipped = sum(1 for g in gates if g.status == "skip")
    failed = sum(1 for g in gates if g.status == "fail")
    blocked = sum(1 for g in gates if g.status == "blocked")
    nested_skipped = sum(_count_nested_skipped(g.subchecks) for g in gates)

    voice_obj = next((g.voice for g in gates if g.voice), None)
    _, promo_ev_failed = _validate_promotion_evidence(gates)
    voice_incomplete = bool(
        canary_degraded > 0 or promo_ev_failed
        or (isinstance(voice_obj, dict) and (voice_obj.get("tier") != "release" or voice_obj.get("done_met") is not True or bool(voice_obj.get("unmeasured_models"))))
    )
    ok_hard = (
        (passed > 0 or canary_degraded > 0 or known_count > 0)
        and failed == 0
        and blocked == 0
        and not hard_failures
        and not ((skipped or nested_skipped) and (effective_scope == "voice-live" or args.gate == "household"))
    )
    non_block_hard_failures = any(
        not (isinstance(f, dict) and f.get("invariant") == "live_eval_blocked") for f in hard_failures
    )
    if ok_hard and passed > 0 and not voice_incomplete:
        overall_status = "pass"
    elif ok_hard and voice_incomplete:
        overall_status = "canary-degraded"
    elif ok_hard and known_count > 0 and passed == 0:
        overall_status = "known"
    elif blocked > 0 and failed == 0 and not non_block_hard_failures:
        overall_status = "blocked"
    else:
        overall_status = "fail"
    if (args.gate == "live" and stochastic_rates.get("skip_reason") == "skipped_depleted"
            and not failed and not hard_failures):
        overall_status = "skip"
    canary_allowed = args.deployment_tier != 4 and bool(args.allow_canary or args.voice_target == "maintenance")
    scorecard = build_eval_scorecard_v2(
        gate_label=gate_label,
        scope_label=effective_scope,
        gates=gates,
        git_sha=git_sha,
        baseline_sha=baseline_sha,
        deltas_vs_baseline=deltas_vs_baseline,
        hard_failures=hard_failures,
        stochastic_rates=stochastic_rates,
        repro_cmd=repro_cmd,
        total_ms=total_ms,
        status_override=overall_status,
        canary_allowed=canary_allowed if args.gate in ("release", "household") else None,
    )

    if args.activity:
        scorecard["activities"] = list(dict.fromkeys(args.activity))
    if context:
        validation = context[1]
        executed = [g for g in gates if g.id not in validation["reused"]]
        validation["executed"] = [g.id for g in executed]
        validation["total_ms"] = total_ms
        validation["slowest"] = {g.id: round(g.duration_ms, 2) for g in sorted(
            executed, key=lambda g: g.duration_ms, reverse=True)[:3]}
        validation["known_failures"] = [g.id for g in gates if g.status == "known"]
        scorecard["validation"] = validation
        if paid_plan and overall_status == "blocked" and blocked == 1 and not hard_failures:
            scorecard["paid_plan"] = paid_plan
    receipt_target = args.write_receipt or (DEFAULT_RECEIPT_PATH if args.gate == "release" else None)
    if receipt_target is not None:
        write_eval_receipt(receipt_target, scorecard, baseline_path=args.baseline)

    if args.json:
        print(_dumps_strict_json(scorecard, indent=2))
    else:
        print(f"\nQuack Unified Evaluation (gate={gate_label}, sha={git_sha}, baseline={baseline_sha})")
        print("=" * 96)
        print(f"{'Gate':<28} {'Status':<16} {'Time':>9}  Details")
        print("-" * 96)
        for g in gates:
            print(f"{g.id:<28} {g.status.upper():<16} {g.duration_ms:>7.1f}ms  {g.details}")
            if g.artifacts:
                print(f"  artifacts: {', '.join(g.artifacts)}")
            if g.subchecks:
                for sc in g.subchecks:
                    if sc.get("status") != "pass":
                        print(
                            f"  subcheck [{sc.get('status', '?').upper()}] "
                            f"{sc.get('name', sc.get('id'))}: {sc.get('details', '')}"
                        )
        print("=" * 96)
        print(
            f"Total ({total_ms:.1f}ms): {passed} passed, {canary_degraded} canary-degraded, "
            f"{scorecard['known']} known failures, {skipped} skipped, "
            f"{blocked} blocked, {failed} failed, hard_failures={len(hard_failures)} -> {scorecard['status'].upper()}"
        )
        if voice := scorecard.get("voice"):
            unmeasured = voice.get("unmeasured_models") or []
            print(
                f"Voice: {voice['tier'] or 'may not ship'} (done_met={voice.get('done_met')}, "
                f"unmeasured_models={unmeasured}). Short of finished: "
                + ("; ".join(voice["shortfalls"]) or "paired targets" if voice["tier"] != "release" else "nothing")
            )
            if overall_status == "canary-degraded" and not canary_allowed:
                print("Failing closed on canary-degraded verdict (pass --allow-canary or --voice-target maintenance for explicit canary deployment).")

    if overall_status in ("pass", "skip", "known"):
        return 0
    if overall_status == "canary-degraded" and canary_allowed:
        return 0
    return 1


if __name__ == "__main__":
    sys.exit(main())
