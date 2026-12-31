#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
"""Group TurnTrace failures by recorded voice model and build, offline by default.

Pipe quackctl traces --last 2000 --json or voice-traces.jsonl into this command.
--brief shows recent incident patterns, timing comparisons and focused offline tests.
--household runs locally on a unit, returning only aggregate structural signals.
Only --live runs synthetic, silent spikes. Exit 1 for failures, 2 for bad input.
"""

import argparse
from collections import Counter, defaultdict
from datetime import datetime, timezone
import json
import math
import os
from pathlib import Path
import re
import signal
import subprocess
import sys
import tempfile


# Exact wire IDs from voice*.rs. Never pass arbitrary trace strings to a process or report.
SPIKES = {
    "grok-voice-latest": "xai-voice-spike",
    "gpt-live-1.2-codex": "codex-voice-spike",
    **{prefix + model: "live-spike" for prefix in ("", "models/") for model in (
        "gemini-4-live", "gemini-3.8-live", "gemini-3.1-flash-live-preview",
        "gemini-2.5-flash-native-audio", "gemini-2.5-flash-native-audio-latest",
        "gemini-2.5-flash-native-audio-preview-12-2025", "gemini-live-2.5-flash-native-audio",
    )},
}
# Retired model IDs kept only for historical trace attribution (never executed as live spikes).
HISTORICAL_MODELS = frozenset(("gpt-live-1.1-codex",))
NON_SPEECH = {"touch", "timer", "alarm", "system", "companion", "proactive", "agent_turn"}
SOUNDS = {"sounds.play", "sounds.replay", "sounds.different"}
HOUSEHOLD_SIGNALS = (
    "slow_spoken_reply", "request_repair", "repeated_request", "sound_missing_voice",
    "compound_incomplete", "rewake_after_partial_action",
    "sound_single_chunk", "sound_intro_rejected", "voice_sound_overlap",
    "pcm_dropped_total", "connection_error", "duplicate_tts_phrase",
    "duplicate_same_turn_tool", "unanswered_input", "slow_music_command",
)
LAUNCH = SOUNDS | {"sounds.create", "canvas.show", "canvas.close", "youtube.play", "music.play"}
UNAPPLIED = {"superseded", "cancelled", "not_started", "already_applied", "already_in_progress"}
QUERY = {
    "clock.now", "sounds.search", "weather.get", "calendar.next", "web.search", "home.list",
    "music.search", "youtube.search", "jobs.list", "timer.list", "device.status",
    "memory.search", "memory.list", "memory.plays", "memory.favorites", "memory.variety",
}
ERROR_KINDS = {
    "billing_depleted", "pcm24k_zero_dropout", "post_eos_timeout", "post_eos_no_response",
    "go_away_interrupted", "timeout", "ssrf_blocked", "ws_reset", "tls_handshake",
    "connect_failed", "ws_closed", "ws_1007", "ws_1011", "provider_error", "false_wake",
}


def duration(raw):
    match = re.fullmatch(r"([0-9]+(?:\.[0-9]+)?)([mhd]?)", raw.strip().lower())
    if not match:
        raise ValueError
    seconds = float(match[1]) * {"m": 60, "h": 3600, "": 3600, "d": 86400}[match[2]]
    if not 0 < seconds < math.inf:
        raise ValueError
    return seconds


def unique_object(pairs):
    obj = dict(pairs)
    if len(pairs) != len(obj):
        raise ValueError
    return obj


def traces(raw):
    if not raw.strip():
        raise ValueError
    try:
        data = json.loads(raw, object_pairs_hook=unique_object)
    except json.JSONDecodeError:
        return [json.loads(line, object_pairs_hook=unique_object)
                for line in raw.splitlines() if line.strip()]
    if isinstance(data, dict):
        if "traces" not in data:
            return [data]
        rows = data["traces"]
        if "count" in data and (type(data["count"]) is not int or data["count"] != len(rows)):
            raise ValueError
        data = rows
    if not isinstance(data, list):
        raise ValueError
    return data


HOUSEHOLD_SCRIPTS = {"en", "he", "ru"}
DIALOGUE_MODELS = {"grok-voice-latest", "gpt-live-1.2-codex"}
SLOW_REPLY_MS = 2200  # Same response budget as the spoken dialogue fixtures.
VOICE_CUES = ("wake", "thinking", "conversation_end")


def latency(t, start, stop="first_audio_ms"):
    # health.rs omits an endpoint inferred from the first PCM packet.
    # An independent server or local VAD at that same instant is valid.
    if start == "server_vad_eos_ms" and t.get(start) is None:
        start = ("local_vad_eos_ms" if t.get("first_audio_ms") is not None
                 and t.get("end_of_speech_ms") == t["first_audio_ms"] else "end_of_speech_ms")
    a, b = t.get(start), t.get(stop)
    if (t["status"] == "ok" and t.get("trigger") not in NON_SPEECH
            and t.get("saw_input_transcript") and None not in (a, b) and b >= a):
        return b - a
    return None


def slow_response(t, stop):
    # A late server endpoint can erase most of a long wait. Keep both
    # observations and count the turn once when either exceeds the budget.
    return any((latency(t, start, stop) or 0) > SLOW_REPLY_MS
               for start in ("local_vad_eos_ms", "server_vad_eos_ms"))


def spoken_pack(t):
    """Exclude intentional silence, games, cancellations and lookup misses."""
    return (t["status"] == "ok" and t.get("trigger") in {"live", "followup", "barge_in"}
            and not (t.get("canvas") or {}).get("game")
            and any(a["ok"] and a["tool"] in SOUNDS and
                    (a.get("status") or "").startswith(("play", "replay")) for a in t.get("tools", [])))


def recovered_music_miss_indices(tools):
    """Indices of music.play no_confident_match failures recovered by a later confirmed music.play with no intervening youtube.play."""
    recovered = set()
    for idx, call in enumerate(tools):
        if not (call.get("tool") == "music.play" and call.get("ok") is False
                and call.get("status") == "no_confident_match"):
            continue
        for later in tools[idx + 1:]:
            if later.get("tool") == "youtube.play":
                break
            if (later.get("tool") == "music.play" and later.get("ok") is True
                    and later.get("status") in ("ok", "started", "playing")):
                recovered.add(idx)
                break
    return recovered


def music_receipts(turns):
    """One observation per music request. Dispatch does not prove audible playback."""
    counts = Counter()
    for t in turns:
        calls = [c for c in t.get("tools", []) if c["tool"] == "music.play"]
        if not calls:
            continue
        accepted = [c for c in calls if c["ok"] and c.get("status") not in UNAPPLIED]
        if not accepted:
            cancelled = all(c.get("status") in ("superseded", "cancelled") for c in calls)
            counts["cancelled" if cancelled else "no_start"] += 1
        elif len(accepted) > 1:
            counts["multiple"] += 1
        else:
            timed = dict(t, receipt_ms=music_receipt_ms(t))
            if accepted[0].get("status") not in ("ok", "started", "playing"):
                counts["unmeasured"] += 1
            elif slow_response(timed, "receipt_ms"):
                counts["late"] += 1
            elif latency(timed, "local_vad_eos_ms", "receipt_ms") is None:
                counts["unmeasured"] += 1
            else:
                counts["on_time"] += 1
    return counts


def music_receipt_ms(t):
    """Completion of a playback command, distinct from dispatch or audible audio."""
    times = [c["started_ms"] + c["duration_ms"] for c in t.get("tools", [])
             if c["tool"] == "music.play" and c["ok"] and c.get("status") not in UNAPPLIED
             and c.get("started_ms") is not None and c.get("duration_ms") is not None]
    return min(times, default=None)


def distribution(values):
    values = sorted(x for x in values if x is not None)
    n = len(values)
    return {"n": n, **{key: values[math.ceil(n * pct / 100) - 1] if n else None
                       for key, pct in (("p50", 50), ("p95", 95), ("max", 100))}}


def room_quality(rows):
    """Count actual windows only. A missing microphone observation is unknown."""
    samples = []
    armed = scored = unknown = 0
    for _, turn, _ in rows:
        vad = turn.get("barge_in_vad")
        if vad is not None:
            duration, active = vad["armed_ms"], vad.get("silero_ms")
            if type(duration) is not int or not 0 <= duration < 2**32:
                raise ValueError
            if active is None:
                unknown += duration
            elif type(active) is int and 0 <= active <= duration:
                armed += duration
                scored += active
            else:
                raise ValueError
        window = (turn.get("spatial") or {}).get("acoustics")
        if window is None:
            continue
        clips = window["capture_clip_samples"]
        if not isinstance(clips, list) or len(clips) != 2 or any(
                type(v) is not int or not 0 <= v < 2**64
                for v in [*clips, window["processed_clip_samples"]]):
            raise ValueError
        db = window["peak_imbalance_db"]
        if type(db) not in (float, int) or not math.isfinite(db) or not 0 <= db <= 180:
            raise ValueError
        samples.append(window)
    return dict(
        interruption_ms=dict(silero=scored, earshot=armed-scored, unknown=unknown),
        measured_turns=len(samples), unmeasured_turns=len(rows)-len(samples),
        input_clip_turns=sum(any(s["capture_clip_samples"]) for s in samples),
        both_inputs_clip_turns=sum(all(s["capture_clip_samples"]) for s in samples),
        processed_clip_turns=sum(s["processed_clip_samples"] > 0 for s in samples),
        input_clip_samples=[sum(s["capture_clip_samples"][i] for s in samples) for i in (0, 1)],
        processed_clip_samples=sum(s["processed_clip_samples"] for s in samples),
        peak_imbalance_db=distribution(s["peak_imbalance_db"] for s in samples),
    )


# Activity tags describe evidence, never intent or satisfaction. One request may
# involve several features. Missing observations do not count as successes.
ACTIVITIES = {
    "sounds": "sounds", "home": "home", "timer": "timers-alarms", "alarm": "timers-alarms",
    "music": "music-media", "media": "music-media", "youtube": "music-media",
    "clock": "everyday-requests", "weather": "everyday-requests", "calendar": "everyday-requests",
    "web": "everyday-requests", "speaker": "everyday-requests", "memory": "privacy",
}


def activity_tags(turn):
    if turn.get("trigger") in NON_SPEECH:
        return ()
    tools = turn.get("tools", [])
    tags = {ACTIVITIES[domain] for call in tools
            if (domain := call["tool"].partition(".")[0]) in ACTIVITIES}
    if (turn.get("canvas") or {}).get("game") is True:
        tags.add("games")
    if not tags:
        tags.add("other" if tools else "speech-without-tool" if turn.get("saw_input_transcript") else "listening")
    return tuple(sorted(tags))


def feedback_counts(rows):
    # Older traces and turns without cues both omit the field. Neither proves
    # that a setting is disabled. Count mixer admissions separately from speech.
    counts = Counter()
    for _, turn, _ in rows:
        cues = turn.get("voice_cues", [])
        if not isinstance(cues, list) or any(c not in VOICE_CUES for c in cues):
            raise ValueError
        counts.update(cues)
    return {cue: counts[cue] for cue in VOICE_CUES} if counts else None


def quality(rows):
    # Never expose timestamps, transcript contents, session IDs or free-form class labels.
    by_lang = defaultdict(list)
    streaks = Counter()
    longest = 0
    for _, t, counters in sorted(rows, key=lambda item: item[0]):
        script = t.get("input_transcript_class")
        if script in HOUSEHOLD_SCRIPTS | {"mixed", "empty"}:
            by_lang[script].append(t)
        session = t.get("session_id")
        if type(session) is int:
            # Field exports can contain more than one display and reused session IDs.
            key = t.get("source_index", 0), session
            if type(key[0]) is not int:
                raise ValueError
            if t.get("trigger") == "live":
                streaks[key] = 0
            streaks[key] = streaks[key] + 1 if counters["audible_empty_said_reply"] else 0
            longest = max(longest, streaks[key])
    return {
        "voice_cues": feedback_counts(rows),
        "acoustics": room_quality(rows),
        "activity_turns": Counter(tag for _, t, _ in rows for tag in activity_tags(t)),
        "device_prompt_turns": sum(t.get("device_prompt", False) for _, t, _ in rows),
        "home_retries_blocked": sum(t.get("home_retry_blocked", False) for _, t, _ in rows),
        "sound_followups_corrected": sum(t.get("sound_followup_corrected", False) for _, t, _ in rows),
        "music_miss_recovered": sum(
            bool(recovered_music_miss_indices(t.get("tools", []))) for _, t, _ in rows
        ),
        # A quiet follow-up close is an observation, not a failed household request.
        "followup_idle_timeout": sum(t.get("trigger") == "followup" and t.get("status") == "idle_timeout"
                                     for _, t, _ in rows),
        "game_turns": sum((t.get("canvas") or {}).get("game") is True for _, t, _ in rows),
        "game_completed_turns": sum(
            (t.get("canvas") or {}).get("game") is True and (t.get("canvas") or {}).get("completed") is True
            for _, t, _ in rows
        ),
        "game_clue_preempted_count": sum(
            int((t.get("canvas") or {}).get("clue_preempted_count") or 0)
            for _, t, _ in rows
            if (t.get("canvas") or {}).get("game") is True
        ),
        "game_unsolicited_tts_count": sum(
            int((t.get("canvas") or {}).get("unsolicited_tts_count") or 0)
            for _, t, _ in rows
            if (t.get("canvas") or {}).get("game") is True
        ),
        "game_answer_sources": Counter(
            src for _, t, _ in rows
            if (t.get("canvas") or {}).get("game") is True
            and (src := (t.get("canvas") or {}).get("answer_source")) in ("touch", "qcmd", "wake_voice", "stage_mic")
        ),
        "picture_turns": sum((t.get("canvas") or {}).get("picture") is True for _, t, _ in rows),
        # A failed drawing can remain on screen across several turns. Count
        # observations separately from failed jobs in device.diagnostics.
        "picture_failure_turns": Counter(
            reason for _, t, _ in rows
            if (reason := (t.get("canvas") or {}).get("picture_failure")) in (
                "visual_credits_depleted", "visual_quota_exceeded", "visual_unconfigured",
                "visual_busy", "visual_unavailable", "visual_rejected", "policy_blocked",
                "timed_out", "rate_limited", "network_error")),
        "block_reasons": Counter(t.get("room_response_filter") for _, t, _ in rows
                                 if t.get("unrecognized_reply_blocked") and
                                 t.get("room_response_filter") in ("aside", "noise", "pending", "local_lookup")),
        "cold_connect_ms": distribution(t.get("ws_ready_ms") for _, t, _ in rows
                                        if t.get("trigger") == "live" and t.get("ws_ready_ms")),
        "recognition_wait_ms": distribution(t.get("recognition_wait_ms") for _, t, _ in rows),
        "unrecognized_reply_blocked": sum(t.get("unrecognized_reply_blocked", False) for _, t, _ in rows),
        "max_empty_reply_streak": longest,
        "by_language": {
            name: {
                "turns": len(turns),
                "local_lookup_turns": sum(t.get("local_lookup_ms") is not None for t in turns),
                "reasoning_measured_turns": sum(t.get("reasoning") is not None for t in turns),
                "reasoning_active_ms": distribution(t["reasoning"]["active_ms"] for t in turns
                                                    if t.get("reasoning") and t["reasoning"]["requests"]),
                "endpoint_to_audio_ms": distribution(latency(t, "server_vad_eos_ms") for t in turns),
                "local_end_to_audio_ms": distribution(latency(t, "local_vad_eos_ms") for t in turns),
                "endpoint_to_tool_ms": distribution(latency(t, "server_vad_eos_ms", "tool_call_ms") for t in turns),
                "local_end_to_tool_ms": distribution(latency(t, "local_vad_eos_ms", "tool_call_ms") for t in turns),
                # Only attribute a reply to one successful call. Older builds
                # without a recording marker cannot establish its source.
                "tool_done_to_audio_ms": {
                    path: distribution(latency(t, "tool_done_ms") for t in turns
                                       if t.get("device_prompt") is device and len(t.get("tools", [])) == 1
                                       and t["tools"][0]["ok"] and t["tools"][0].get("status") not in UNAPPLIED)
                    for path, device in (("device", True), ("provider", False))
                },
                "tool_buffer_wait_ms": distribution(t.get("tool_buffer_wait_ms") for t in turns),
                "endpoint_delay_ms": distribution(t.get("eos_drag_ms") for t in turns),
                "music_receipts": music_receipts(turns),
                "local_end_to_music_receipt_ms": distribution(
                    latency(dict(t, receipt_ms=music_receipt_ms(t)), "local_vad_eos_ms", "receipt_ms")
                    for t in turns),
                "music_tool_ms": distribution(call.get("duration_ms") for t in turns
                                              for call in t.get("tools", [])
                                              if call.get("tool") == "music.play" and call["ok"]
                                              and call.get("status") not in UNAPPLIED),
                "failed_music_tool_ms": distribution(call.get("duration_ms") for t in turns
                                                     for call in t.get("tools", [])
                                                     if call.get("tool") == "music.play" and not call["ok"]),
            }
            for name, turns in by_lang.items()
        },
    }


def issues(t):
    """Mirror the structural detectors in quack-agent/src/health.rs, excluding fenced PCM."""
    c = Counter()
    pair = t.get("timer_set_pair")
    if pair is not None:
        if (not isinstance(pair, dict)
                or pair.keys() != {"same_duration", "same_literal_label", "same_normalized_label",
                                   "distinct_receipt_targets"}
                or any(type(v) is not bool for v in pair.values())):
            raise ValueError
        if pair["same_duration"] and pair["same_normalized_label"] and pair["distinct_receipt_targets"]:
            c["duplicate_timer_set"] = 1
    status, kind = t["status"], t.get("error_kind")
    if not isinstance(status, str) or not status or (kind is not None and not isinstance(kind, str)):
        raise ValueError
    if status not in {"ok", "cancelled", "interrupted", "not_addressed", "idle_timeout"}:
        c[status if status in {"connection_error", "error", "self_echo"} else "other_status"] = 1
    if kind and not (status == "cancelled" and kind == "connect_preempted"):
        c[kind if kind in ERROR_KINDS else "other_error_kind"] = 1

    activity = t.get("reasoning")
    if activity is not None and (not isinstance(activity, dict)
            or activity.keys() != {"requests", "active_ms"}
            or any(type(activity.get(k)) is not int or not 0 <= activity[k] < 2**64
                   for k in ("requests", "active_ms"))
            or (not activity["requests"] and activity["active_ms"])):
        raise ValueError
    for key in ("dropped_pcm_frames", "premature_turn_complete_count", "audio_chunks_pre_tool",
                "audio_chunks_post_tool", "voice_sound_overlap_ms", "mic_open_during_sound_ms",
                "first_audio_ms", "tool_call_ms", "tool_done_ms", "tool_buffer_wait_ms", "barge_in_ms", "end_of_speech_ms",
                "local_vad_eos_ms", "server_vad_eos_ms", "eos_drag_ms", "ws_ready_ms", "recognition_wait_ms",
                "local_lookup_ms", "stale_input_transcript_dropped"):
        value = t.get(key)
        if value is not None and (type(value) is not int or not 0 <= value < 2**64):
            raise ValueError
    for key in ("local_barge_in_retracted", "repeated_unprompted_reply", "duplicate_tts_phrase", "wedged_resume_triggered",
                "saw_input_transcript", "unrecognized_reply_blocked", "device_prompt", "tool_speech_blocked",
                "sound_intro_rejected", "pre_play_speech_suppressed",
                "sound_pack_barge_in", "home_retry_blocked", "sound_followup_corrected"):
        if type(t.get(key, False)) is not bool:
            raise ValueError
    c["pcm_dropped_total"] = t.get("dropped_pcm_frames", 0)
    c["premature_turn_complete"] = t.get("premature_turn_complete_count", 0)
    c["stale_input_transcript_dropped"] = t.get("stale_input_transcript_dropped", 0)
    for key in ("voice_sound_overlap", "mic_open_during_sound"):
        if t.get(key + "_ms"):
            c[key] = 1
    for key in ("local_barge_in_retracted", "repeated_unprompted_reply", "duplicate_tts_phrase", "tool_speech_blocked",
                "sound_intro_rejected", "pre_play_speech_suppressed"):
        if t.get(key):
            c[key] = 1
    if t.get("wedged_resume_triggered") or "wedged" in (t.get("resume_fallback_reason") or "").lower():
        c["wedged_resume"] = 1
        if not t.get("saw_input_transcript"):
            c["wedged_resume_without_transcript"] = 1
    ratio = t.get("self_echo_ratio")
    if ratio is not None:
        if type(ratio) not in (int, float) or not math.isfinite(ratio):
            raise ValueError
        if ratio >= 0.5:
            c["self_echo"] = 1

    heard, reply = t.get("input_transcript_class"), t.get("output_transcript_class")
    if status == "ok" and heard in HOUSEHOLD_SCRIPTS and reply in HOUSEHOLD_SCRIPTS and heard != reply:
        c["reply_language_mismatch"] = 1
    if slow_response(t, "first_audio_ms"):
        c["slow_spoken_reply"] = 1
    if "out_of_household" in (heard, reply):
        c["out_of_household_asr"] = 1
    audio, barge = t.get("first_audio_ms"), t.get("barge_in_ms")
    if t.get("barge_in_source") == "local_vad" and None not in (audio, barge) and barge - audio < 2000:
        c["sub2s_local_vad_barge_in"] = 1
    if t.get("sound_pack_barge_in"):
        c["sound_pack_local_vad_barge_in"] = 1
    pre, post = t.get("audio_chunks_pre_tool"), t.get("audio_chunks_post_tool")
    audible = audio is not None or pre or post
    empty = heard == "empty" or (heard is None and not t.get("saw_input_transcript") and reply is not None)
    if status == "ok" and t.get("trigger") not in NON_SPEECH and empty:
        if audible or reply not in (None, "empty"):
            c["empty_said_reply"] = 1
        if audible:
            c["audible_empty_said_reply"] = 1

    if not isinstance(t.get("tools", []), list):
        raise ValueError
    names, applied = set(), []
    failed_play_ends, video_starts = [], []
    tools_list = t.get("tools", [])
    recovered_misses = recovered_music_miss_indices(tools_list)
    for idx, tool in enumerate(tools_list):
        name = tool.get("tool")
        if not isinstance(name, str):
            raise ValueError
        names.add(name)
        for ms in (tool.get("duration_ms"), tool.get("started_ms")):
            if ms is not None and (type(ms) is not int or not 0 <= ms < 2**64):
                raise ValueError
        if type(tool["ok"]) is not bool:
            raise ValueError
        if name == "music.play" and tool.get("status") in ("superseded", "cancelled"):
            continue
        if idx in recovered_misses:
            continue
        if not tool["ok"] and name == "web.search" and tool.get("status") == "credits_depleted":
            # Grounded search has a separate account from the speaking model.
            # Surface it below without spending money re-testing healthy voice.
            continue
        if not tool["ok"]:
            c["tool_errors"] += 1
            if name == "music.play":
                c["music_play_errors"] += 1
                if tool.get("status") == "no_confident_match":
                    c["music_no_confident_match"] += 1
                if tool.get("started_ms") is not None and tool.get("duration_ms") is not None:
                    failed_play_ends.append(tool["started_ms"] + tool["duration_ms"])
        elif tool.get("status") in UNAPPLIED:
            if name == "music.play" and tool["status"] == "not_started":
                c["music_not_started"] += 1
            continue
        elif name in SOUNDS:
            if (tool.get("status") or "").startswith(("play", "replay")):
                applied.append("sounds.play")
        elif name in LAUNCH:
            applied.append("media.play" if name in ("music.play", "youtube.play") else name)
            if (name == "youtube.play" and tool.get("status") in (None, "playing", "ok")
                    and tool.get("started_ms") is not None):
                video_starts.append(tool["started_ms"])
    # Report observed ordering only. Parallel calls can settle out of order
    # and older traces lack a specific reason for a failed music request.
    if failed_play_ends and video_starts and min(failed_play_ends) <= max(video_starts):
        c["music_error_then_video"] = 1
    c["duplicate_same_turn_tool"] = len(applied) - len(set(applied))
    if spoken_pack(t):
        if pre == post == 0 and "first_audio_ms" in t and audio is None:
            c["sound_missing_voice"] = 1
        elif pre is not None and post is not None and pre + post == 1:
            c["sound_single_chunk"] = 1
    if t.get("voice_model_id") == "grok-voice-latest" and t.get("device_prompt") and "sounds.play" in applied:
        c["grok_sound_voice_switch"] = 1
    # A search can precede the requested music action. Only a singleton
    # legacy record can safely use the first dispatch for this measurement.
    if not audible:
        tools = t.get("tools", [])
        # Traces can be in completion order. Score time to the first
        # successful command, excluding cancelled or displaced requests.
        dispatches = [call.get("started_ms") for call in tools
                      if call["ok"] and call["tool"] in ("music.play", "music.control")
                      and call.get("status") not in UNAPPLIED]
        if len(tools) == 1 and dispatches == [None]:
            dispatches = [t.get("tool_call_ms")]
        if dispatches and None not in dispatches and slow_response(dict(t, dispatch_ms=min(dispatches)), "dispatch_ms"):
            c["slow_music_command"] = 1
    if slow_response(dict(t, receipt_ms=music_receipt_ms(t)), "receipt_ms"):
        c["slow_music_receipt"] = 1
    if pre and post:
        if applied and names <= LAUNCH:
            c["pre_post_duplicate_audio"] = 1
        elif names & QUERY:
            c["query_pre_post_speech"] = 1
    return +c


def choose_scene(turn, counters):
    """A single synthetic scenario for the highest-impact recent symptom."""
    lang = turn.get("input_transcript_class")
    if lang not in HOUSEHOLD_SCRIPTS:
        lang = turn.get("output_transcript_class")
    if lang not in HOUSEHOLD_SCRIPTS:
        lang = "en"
    tools = {t.get("tool") for t in turn.get("tools", [])}
    if "false_wake" in counters:
        return 6, "quiet-none"
    if "duplicate_timer_set" in counters:
        return 5, f"corrections-{lang}"
    if counters.keys() & {"audible_empty_said_reply", "empty_said_reply", "repeated_unprompted_reply",
                           "wedged_resume_without_transcript", "self_echo"}:
        return 5, f"kitchen-{lang}"
    if "music.play" in tools:
        return 4, f"music-{lang}"
    if tools & SOUNDS or counters.keys() & {"duplicate_tts_phrase", "voice_sound_overlap",
                                           "sound_intro_rejected", "pre_play_speech_suppressed"}:
        return 4, f"sounds-{lang}"
    if "reply_language_mismatch" in counters:
        previous = {"he":"en", "ru":"he", "en":"ru"}
        return 3, f"conversation-{previous[lang]}"
    if "music.control" in tools:
        return 3, f"transport-{lang}"
    if counters.keys() & {"sub2s_local_vad_barge_in", "local_barge_in_retracted"}:
        return 2, f"corrections-{lang}"
    return 1, f"essentials-{lang}"


def unique_turns(rows):
    """Active and rotated files can overlap. Anonymous samples remain separate."""
    def window(vad):
        return (vad.get("armed_ms", 0) + vad.get("grace_blocked_ms", 0),
                vad.get("triggered", False), vad.get("silero_ms") is not None)

    seen = {}
    for i, row in enumerate(rows):
        if not isinstance(row, dict):
            raise ValueError
        if row.get("turn_id") is None:
            seen[i] = row
            continue
        key = (row.get("source_index", 0), row["turn_id"], row["started_at"],
               row.get("presentation_id"), row["status"], row.get("git_sha"), row.get("voice_model_id"))
        if key not in seen:
            seen[key] = row
            continue
        # Playback-tail telemetry may arrive separately. Never add overlapping windows.
        saved = seen[key]
        for flag in ("sound_pack_barge_in", "home_retry_blocked", "sound_followup_corrected"):
            if row.get(flag) is True:
                saved[flag] = True
        if window(row.get("barge_in_vad") or {}) > window(saved.get("barge_in_vad") or {}):
            saved["barge_in_vad"] = row["barge_in_vad"]
        if row.get("timer_set_pair") is not None:
            if saved.get("timer_set_pair") not in (None, row["timer_set_pair"]):
                raise ValueError
            saved["timer_set_pair"] = row["timer_set_pair"]
    return seen.values()


def incident_key(turn, flags):
    lang = turn.get("input_transcript_class")
    if lang not in HOUSEHOLD_SCRIPTS | {"mixed", "empty"}:
        lang = "unknown"
    pair = turn["timer_set_pair"] if "duplicate_timer_set" in flags else None
    return activity_tags(turn), tuple(sorted(flags)), lang, pair and pair["same_literal_label"]


def incidents(events):
    """Separate identical symptoms on different activities. Only emit typed evidence."""
    cases = {}
    for _, turn, flags in events:
        key = incident_key(turn, flags)
        activities, signals, lang, _ = key
        case = cases.setdefault(key, dict(activities=activities, signals=signals, language=lang, count=0))
        case["count"] += 1
        if "duplicate_timer_set" in flags:
            case["evidence"] = dict(same_request=True, **turn["timer_set_pair"])
    return sorted(cases.values(), key=lambda c: (-c["count"], c["language"], c["activities"], c["signals"],
                                                c.get("evidence", {}).get("same_literal_label")))


# What an utterance asks for, clause by clause, in the household's three languages. A clause runs from
# one of these openings to the next, so "stop the song and set a timer" holds two requests.
# Hebrew writes a final letter differently, so a feminine form is spelled out, never made optional.
SOUND_ASKED = (r"what (?:does|sound)|how does|איך (?:עוש|נשמע)\w*|איזה קול"
               r"|как (?:говорит|звучит|мычит|лает|мяукает|крякает)|что говорит")
VOLUME = (r"turn (?:it|the \w+|this) (?:up|down)|louder|quieter|ת?(?:גביר|נמיך|חליש)י?"
          r"|(?:по)?громче|(?:по)?тише")
PUT_ON = (r"put on|play|hear|לשמוע|תשמיעי?|השמע|להשמיע|ת?נג(?:ן|ני)|לנגן|ת?שי(?:ם|מי)|לשים|הפעל|להפעיל|תפעילי?"
          r"|включи(?:ть|те)?|постав(?:ь|ить|ьте)|проиграй|сыграй|послушать")
SWITCH_OFF = (r"stop|pause|(?:turn|switch|shut)(?: \w+){0,3}? off|ת?עצורי?|ת?עצרי|לעצור|תפסיקי?|הפסיקי?|הפסק|ת?כב[הי]"
              r"|לכבות|די|останови|стоп|выключи(?:ть|те)?|прекрати|хватит|погаси|потуши")
OPENING = re.compile(rf"\b[וש]?(?:{SOUND_ASKED}|{VOLUME}|{SWITCH_OFF}|{PUT_ON}"
                     r"|(?:turn|switch)(?: \w+){0,3}? on|set|start|wake me|what time|what(?: i|')?s the"
                     r"|תדליקי?|הדלק|להדליק|תעירי?|להעיר|מה השעה|מה מזג|כמה מעלות"
                     r"|засеки|зажги|разбуди|заведи|который час|сколько|какая)\b")
MEDIA = (r"music|song|\bit\b|that|sound|video|radio|מו[זס]יקה|שיר|צליל|סאונד|רעש|סרטון|רדיו|\bזה\b"
         r"|музык|песн|звук|видео|радио|\bэто\b")
NOISE = r"sound|noise|קול |צליל|סאונד|רעש|звук|голос"
PLEASE = r"please|now|it|already|quack|בבקשה|עכשיו|כבר|пожалуйста|уже|сейчас"
STARTED = ("sounds.play", "sounds.replay", "sounds.different", "sounds.create", "sounds.ambient")
PLAYED = ("music.play", "youtube.play", *STARTED)  # Starting something else also stops the music.
# First match wins inside a clause. No tools means a spoken answer can satisfy it unobserved.
ASKS = (
    ("sound", rf"^[וש]?(?:{SOUND_ASKED})|^[וש]?(?:{PUT_ON}).*(?:{NOISE})", STARTED),
    ("volume", rf"^[וש]?(?:{VOLUME})", ("speaker.volume", "music.control")),
    ("timer", r"timer|טיימר|таймер|засеки", ("timer.", "music.sleep_timer")),
    ("alarm", r"alarm|wake me|שעון מעורר|תעירי?|להעיר|будильник|разбуди", ("alarm.",)),
    ("home", r"\blights?\b|\blamps?\b|\bfan\b|heater|boiler|\bה?אור(?:ות)?\b|מנור|מזגן|\bה?דוד\b|מאוורר"
             r"|\bсвет|ламп|кондиционер", ("home.",)),
    ("lookup", r"^ו?(?:what|מה|כמה|который|сколько|какая)", ()),
    ("stop", rf"^[וש]?(?:{SWITCH_OFF})(?:\W+(?:{PLEASE}))?\W*$|^[וש]?(?:{SWITCH_OFF}).*?(?:{MEDIA})"
             rf"|^(?:turn|switch|shut) (?:\w+ )*?(?:{MEDIA})(?: \w+)*? off",
     ("media.stop", "music.control", "youtube.control", "youtube.close", "sounds.close", *PLAYED)),
    ("music", rf"^[וש]?(?:{PUT_ON})", PLAYED),
)
# "I can't hear you" and "go play outside" hold a request word and ask for nothing.
IDLE = re.compile(r"(?:n't|cannot|\bgo|\bאי אפשר|\bלא(?: \w+)?|\bне(?: \w+)?|невозможно|нельзя)\s+$")
DRESSING = re.compile(r"^[וש]?(?:put on|ת?שי(?:ם|מי)|לשים|постав(?:ь|ить|ьте))\b")
FILLER = frozenset("""
    hey ok okay please now already come on quack so just can could you i said again
    נו כבר בבקשה עכשיו קוואק הי היי אז אמרתי שוב ну уже пожалуйста сейчас квак эй же я сказал сказала наконец
""".split())

NOT = re.compile(r"\b(?:not|לא|не)\b|n't\b")
# "No, a duck" corrects. "No fair", "לא רוצה" and "не хочу" only start with a negative.
REFUSES = re.compile(r"^\W*(?:\w+\W+){0,2}?(?:(?:no|nope|לא)(?=\s*[,.!]|\s+(?:a|an|the|i|we)\b)|нет\b)")
CORRECTS = re.compile(r"\bi (?:said|meant|asked|wanted)\b|\b(?:אמרתי|התכוונתי|ביקשתי|רציתי)\b"
                      r"|\bя (?:сказал|просил|хотел|имел)а?\b")
MEANS = re.compile(r"\b(?:i|we) mean(?:t)?\b|\bש?התכוו?(?:נתי|נו)\b|\bמתכוו?(?:ן|נת|נים)\b|\b(?:я|мы) (?:имел|имею)\w*")
ASKED_FOR = re.compile(r"\b(?:i|we) (?:did(?:n't| not) )?(?:said|say|ask(?:ed)?|wanted)\b|\bש?(?:אמר|ביקש|רצי|שאל)(?:תי|נו)\b"
                       r"|\bאני אומר(?:ת)?\b|\b(?:я|мы)(?: \w+){0,3} (?:сказал|говорю|говорил|просил|попросил|спросил|спрашивал|хотел)\w*")
# Naming the mistake needs no other word of the request.
BLAMES = re.compile(r"\byou (?:misheard|misunderstood|got (?:it|that) wrong)|^\W*wrong\b|\bטעית\b|\bלא הבנת\b"
                    r"|\bне так понял|ослышал|^\W*неправильно\b|\bне та\b"
                    r"|^\W*(?:(?:that's|it's|זה) )?(?:not|לא|не) (?:that|this|it|זה|זאת|то|та|тот|это)(?: one)?\W*$")
SMALL_WORDS = frozenset("""
    a an the this that it is are do does did can could you me my i we to of for in on at and or then now more again one
    no not nope yes ok okay please thanks thank hey quack what how which who when some want said meant asked wanted
    another different other else enough bye goodbye nothing never mind all done something about
    stop pause play sound sounds noise song music hear make makes say says give tell let turn put set start
    לא כן תודה בבקשה עוד פעם שוב עכשיו רגע את של לי לנו זה זאת מה איך איזה כמה עם על גם אני אתה או די
    אחר אחרת אחרים מספיק ביי להתראות כלום משנה זהו משהו אחד אחת אמרתי התכוונתי ביקשתי רציתי
    תשמיע תנגן נגן תשים שים תעצור עצור תפסיק קול צליל שיר מוזיקה עושה עושים
    нет не да спасибо пожалуйста еще раз сейчас и а но или это как что какой мне нам я ты в на из у про
    другой другую другое другие пока ничего все нибудь один одну одно сказал сказала просил просила хотел хотела
    имел имела виду включи поставь останови выключи звук песня музыка говорит делает
""".split())


def variants(word):
    """Hebrew attaches short prefixes, so 'the cow' and 'cow' are one word."""
    return {word} | {word[n:] for n in (1, 2, 3) if len(word) - n >= 3 and not word[:n].strip("ולבהכמש")}


def shared_start(a, b):
    return next((n for n, (x, y) in enumerate(zip(a, b)) if x != y), min(len(a), len(b)))


def same_word(a, b):
    """Allow a different ending, as in Russian cases and plurals. Fifteen and fifty differ by more."""
    shared = shared_start(a, b)
    return bool(variants(a) & variants(b)) or (3 <= shared >= min(len(a), len(b)) - 1
                                               and max(len(a), len(b)) - shared <= 2)


def sounds_alike(a, b):
    """Different words one letter apart: digit and cow in Hebrew, goat and boat in English."""
    def one_edit(x, y):
        start = shared_start(x, y)
        return max(len(x), len(y)) - start - shared_start(x[start:][::-1], y[start:][::-1]) == 1
    return not same_word(a, b) and any(one_edit(x, y) for x in variants(a) for y in variants(b))


def plain(text):
    return re.sub(r"[\u0591-\u05c7]", "", text.casefold().replace("ё", "е").replace("’", "'"))


def content(said):
    """The words that carry the request. Digits are the point of a timer correction."""
    return {w for w in re.findall(r"\d+|[^\W\d_]{3,}", said) if w not in SMALL_WORDS and not OPENING.fullmatch(w)}


def same_request(a, b):
    """The same words, once impatience and politeness are gone."""
    a, b = ([w for w in re.findall(r"[^\W_]+", text) if w not in FILLER] for text in (a, b))
    return bool(a) and a == b


def undone(said, tools):
    """Requests in this utterance, and the ones no successful tool of the turn delivered."""
    openings = []
    for m in OPENING.finditer(said):
        # An opening right after another one is its title: "play Wake Me Up".
        titled = openings and not said[openings[-1].end():m.start()].strip()
        if not titled and not IDLE.search(said[:m.start()]):
            openings.append(m)
    asked, open_ = set(), set()
    for n, m in enumerate(openings):
        clause = said[m.start():openings[n + 1].start() if n + 1 < len(openings) else len(said)]
        found = next((ask for ask in ASKS if re.search(ask[1], clause)), None)
        if not found or n and found[0] == "music" and DRESSING.search(clause) and not re.search(MEDIA, clause):
            continue  # "...and put on your shoes" is for a child.
        asked.add(found[0])
        if found[2] and not any(tool.startswith(found[2]) for tool in tools):
            open_.add(found[0])
    return asked, open_


def corrected(before, answer, said):
    """The family is fixing what Quack understood. Declining, answering its question or moving on is not a fix."""
    if BLAMES.search(said):
        return True
    old, new, reply = content(before), content(said), content(answer)
    fresh = {w for w in new if not any(same_word(w, x) for x in old)}
    gone = {w for w in old if not any(same_word(w, x) for x in new)}
    kept = new - fresh
    claim = ASKED_FOR.search(said) or MEANS.search(said)
    if claim and not new and NOT.search(said[:claim.end()]):
        return True  # "That's not what I asked."
    # "I said duck" is about the request. "I said sit down and eat" is not.
    if new and CORRECTS.search(said) and (kept or len(fresh) <= 1 or MEANS.search(said)
                                          or any(sounds_alike(x, w) for x in old for w in fresh)):
        return True
    asked, denies = answer.rstrip().endswith("?"), NOT.search(said)
    # "No, a duck!" repeats a word of the request that Quack's answer left out.
    if reply and not asked and (REFUSES.search(said) or denies) and any(
            not any(same_word(w, x) for x in reply) for w in kept):
        return True
    if denies:
        # "A cow, not a digit" puts the word Quack heard beside the one it should have heard.
        words = [w for w in re.findall(r"[^\W_]+|[,.!?]", said) if w not in SMALL_WORDS or w in ("not", "לא", "не")]
        denied = {after for word, after in zip(words, words[1:]) if word in ("not", "לא", "не")}
        if (denied & kept or any(sounds_alike(x, w) for x in kept for w in fresh)
                or fresh and any(same_word(w, x) for w in denied for x in old | reply)):
            return True
    if fresh and REFUSES.search(said):
        # "No, the other song" answers "Which song?". It fixes a question about a word it then replaces.
        return not asked or any(same_word(w, x) for w in gone for x in reply)
    return len(fresh) == 1 and any(sounds_alike(x, w) for x in gone for w in fresh)


def repair_signals(events, history):
    """Join only unambiguous end times. History session IDs are independent of trace IDs."""
    ends = defaultdict(list)
    for start, t, _ in events:
        ms = t.get("total_ms")
        if type(ms) is int and ms >= 0:
            # History truncates finish time to seconds and may be written a tick later.
            end = start.timestamp() + ms / 1000
            for sec in {int(end), int(end + .1)}:
                ends[sec].append(t)
    matched = defaultdict(list)
    for x in history:
        if type(x["at"]) is not int or not isinstance(x["said"], str):
            raise ValueError
        choices = [t for t in ends.get(x["at"], ()) if x.get("turn_id") in (None, t.get("turn_id"))]
        if len(choices) == 1:
            matched[id(choices[0])].append(x)
    # History stays in this process. Never put text, IDs or timestamps in the report.
    joined = {k: plain(xs[0]["said"]) for k, xs in matched.items() if len(xs) == 1}
    answers = {k: plain(str(xs[0].get("answer") or "")) for k, xs in matched.items() if len(xs) == 1}
    previous = None
    for start, t, flags in sorted(events, key=lambda e: e[0]):
        said = joined.get(id(t), "")
        if t.get("trigger") in NON_SPEECH or not t.get("saw_input_transcript") or (t.get("canvas") or {}).get("game"):
            previous = None
            continue
        # A refused or superseded call cannot establish that a request was carried out.
        tools = {a["tool"] for a in t.get("tools", []) if a["ok"] and a.get("status") not in UNAPPLIED}
        asked, open_ = undone(said, tools)
        if t["status"] == "ok" and len(asked) > 1 and open_:
            flags["compound_incomplete"] = 1
        if (t["status"] == "ok" and not t.get("tools") and not t.get("unrecognized_reply_blocked")
                and "first_audio_ms" in t and t["first_audio_ms"] is None
                and t.get("audio_chunks_pre_tool") == t.get("audio_chunks_post_tool") == 0
                and t.get("output_transcript_class") == "empty"):
            flags["unanswered_input"] = 1
        if previous:
            prior, p, before, dropped = previous
            gap = (start - prior).total_seconds() - p["total_ms"] / 1000
            if (-.1 <= gap <= 12 and t.get("voice_model_id") == p.get("voice_model_id")
                    and t.get("git_sha") == p.get("git_sha")):
                old = joined.get(id(p), "")
                if (old and said and "conversation.end" not in tools
                        and corrected(old, answers.get(id(p), ""), said)):
                    before["request_repair"] = 1
                elif dropped and (content(old) and content(old) == content(said) or same_request(old, said)):
                    before["repeated_request"] = 1
                if t.get("trigger") == "live" and before["compound_incomplete"] and spoken_pack(t):
                    before["rewake_after_partial_action"] = 1
        previous = (start, t, flags, open_) if type(t.get("total_ms")) is int else None
    return set(joined)


def household_quality(events, joined):
    packs = [t for _, t, _ in events if spoken_pack(t)]
    outcomes = Counter()
    for t in packs:
        pre, post = t.get("audio_chunks_pre_tool"), t.get("audio_chunks_post_tool")
        if pre == post == 0 and "first_audio_ms" in t and t["first_audio_ms"] is None:
            outcomes["missing_voice"] += 1
        elif slow_response(t, "first_audio_ms"):
            outcomes["late"] += 1
        elif (pre is None or post is None or pre + post <= 1 or
              latency(t, "local_vad_eos_ms") is None or t.get("sound_intro_rejected")):
            outcomes["unverified"] += 1
        else:
            outcomes["timely_submission"] += 1
    return dict(plays=len(packs), outcomes=outcomes,
                joined_history=sum(id(t) in joined for _, t, _ in events),
                unmatched_requests=sum(1 for _, t, _ in events if id(t) not in joined
                                       and t["status"] == "ok" and t.get("saw_input_transcript")
                                       and t.get("trigger") not in NON_SPEECH),
                local_to_audio_ms=distribution(latency(t, "local_vad_eos_ms") for _, t, _ in events))


def summarize(raw, seconds, now, history=None, *, brief=False):
    groups = {}
    exhausted_search = 0
    evidence = defaultdict(list)
    for t in unique_turns(traces(raw)):
        start = datetime.fromisoformat(t["started_at"].replace("Z", "+00:00"))
        if not 0 <= (now - start).total_seconds() <= seconds:
            continue
        model, sha = t.get("voice_model_id"), t.get("git_sha")
        model = (
            model
            if isinstance(model, str) and (model in SPIKES or model in HISTORICAL_MODELS)
            else None
        )
        valid_sha = isinstance(sha, str) and re.fullmatch("[a-fA-F0-9]{7,40}|[a-fA-F0-9]{64}", sha)
        sha = sha.lower() if valid_sha else None
        group = groups.setdefault((model, sha), dict(
            voice_model_id=model, git_sha=sha, turns=0, affected_turns=0, counters=Counter()))
        counts = issues(t)
        exhausted_search += sum(not tool["ok"] and tool.get("tool") == "web.search"
                                and tool.get("status") == "credits_depleted"
                                for tool in t.get("tools", []))
        evidence[model, sha].append((start, t, counts))
        group["turns"] += 1

    choices = {}
    # A structurally unanswered turn is detectable even without local history.
    joined = (repair_signals([e for batch in evidence.values() for e in batch], history or [])
              if history is not None or brief else set())
    for (model, sha), events in evidence.items():
        group = groups[model, sha]
        for _, _, flags in events:
            group["counters"].update(flags)
        group["household"] = household_quality(events, joined)
        # A quick interruption can be deliberate. health.rs warns at three per window.
        repeated = group["counters"]["sub2s_local_vad_barge_in"] >= 3
        affected = [(start, turn, flags) for start, turn, flags in events
                    if flags and (repeated or flags.keys() != {"sub2s_local_vad_barge_in"})]
        group["affected_turns"] = len(affected)
        if brief:
            brief_group(group, events, affected)
            continue
        group["quality"] = quality(events)
        group["incidents"] = incidents(affected)
        if model not in DIALOGUE_MODELS:
            continue
        for started, turn, flags in affected:
            priority, scene = choose_scene(turn, flags)
            options = priority, started, scene
            if model not in choices or options > choices[model]:
                choices[model] = options
    rows = list(groups.values())
    if brief:
        report = dict(groups=rows, search_depleted=exhausted_search)
        report["status"] = brief_status(report)
        validate_brief(report)
        return report
    anonymous = [g for g in rows if g["voice_model_id"] is None]
    models = {
        g["voice_model_id"]
        for g in rows
        if g["voice_model_id"] in SPIKES and g["affected_turns"]
    }
    return dict(turns=sum(g["turns"] for g in rows), affected_turns=sum(g["affected_turns"] for g in rows),
                unattributed_turns=sum(g["turns"] for g in anonymous),
                unattributed_affected_turns=sum(g["affected_turns"] for g in anonymous),
                groups=rows, affected_models=sorted(models),
                dependencies={"gemini_grounded_search":{"status":"skipped_depleted",
                               "calls":exhausted_search}} if exhausted_search else {},
                recommended_scenes={m: v[2] for m, v in sorted(choices.items())}, live={})


# Only closed sets of labels and bounded numbers cross the device boundary.
BRIEF_SIGNALS = ERROR_KINDS | set(HOUSEHOLD_SIGNALS) | set("""
    duplicate_timer_set error self_echo other_status other_error_kind premature_turn_complete
    stale_input_transcript_dropped mic_open_during_sound local_barge_in_retracted repeated_unprompted_reply
    tool_speech_blocked pre_play_speech_suppressed wedged_resume wedged_resume_without_transcript
    reply_language_mismatch out_of_household_asr sub2s_local_vad_barge_in sound_pack_local_vad_barge_in
    empty_said_reply audible_empty_said_reply tool_errors music_play_errors music_no_confident_match
    music_not_started music_error_then_video grok_sound_voice_switch slow_music_receipt
    pre_post_duplicate_audio query_pre_post_speech
""".split())
BRIEF_ACTIVITIES = set(ACTIVITIES.values()) | {"games", "other", "speech-without-tool", "listening"}
TIMINGS = {
    "local_to_audio_ms": "Speech end to reply",
    "local_to_receipt_ms": "Speech end to music receipt",
    "local_to_tool_ms": "Speech end to tool",
    "tool_ms": "Tool duration",
    "tool_to_audio_ms": "Tool completion to reply",
    "endpoint_to_audio_ms": "Endpoint to reply",
}


def brief_timing(t):
    calls = t.get("tools", [])
    one = calls[0] if len(calls) == 1 else None
    completed = one and one["ok"] and one.get("status") not in UNAPPLIED
    return dict(local_to_tool_ms=latency(t, "local_vad_eos_ms", "tool_call_ms"),
                tool_ms=one.get("duration_ms") if one else None,
                tool_to_audio_ms=latency(t, "tool_done_ms") if completed else None,
                local_to_audio_ms=latency(t, "local_vad_eos_ms"),
                endpoint_to_audio_ms=latency(t, "server_vad_eos_ms"),
                local_to_receipt_ms=latency(dict(t, receipt_ms=music_receipt_ms(t)),
                                            "local_vad_eos_ms", "receipt_ms"))


def brief_group(group, events, affected):
    """Group symptoms by frequency and show the most recent example of each."""
    group.pop("counters")
    household = group.pop("household")
    group.update(replies=household["local_to_audio_ms"], joined=household["joined_history"],
                 voice_cues=feedback_counts(events), incidents=[])
    counts = Counter(incident_key(t, f) for _, t, f in sorted(affected, key=lambda e: e[0], reverse=True))
    for key, count in counts.most_common(3):
        activities, signals, lang, _ = key
        at, example, _ = max((e for e in affected if incident_key(e[1], e[2]) == key), key=lambda e: e[0])
        # Don't compare rooms, languages, tools or kinds of activation. An
        # unflagged observation is a timing reference, not proof of intent.
        def context(t):
            return (t.get("source_index", 0), t.get("trigger"), t.get("input_transcript_class"),
                    activity_tags(t), tuple(c["tool"] for c in t.get("tools", [])))
        nearby = None
        if group["voice_model_id"] and group["git_sha"] and lang in HOUSEHOLD_SCRIPTS and activities:
            expected = context(example)
            matching = [(abs(at - start), t) for start, t, flags in events
                        if not flags and t["status"] == "ok" and context(t) == expected
                        and t.get("saw_input_transcript") and all(
                            c["ok"] and c.get("status") not in UNAPPLIED for c in t.get("tools", []))
                        and (latency(t, "local_vad_eos_ms") is not None or music_receipt_ms(t) is not None)]
            if matching:
                nearby = brief_timing(min(matching, key=lambda x: x[0])[1])
        group["incidents"].append(dict(activities=list(activities), signals=list(signals), language=lang,
                                       count=count, latest=brief_timing(example), nearby=nearby))


def brief_status(data):
    groups = data["groups"]
    if data["search_depleted"] or any(g["affected_turns"] for g in groups):
        return "attention"
    if not groups or any(not g["git_sha"] or not g["voice_model_id"] or not g["replies"]["n"] for g in groups):
        return "unknown"
    return "observed"


def validate_brief(data):
    """Validate the entire wire format before rendering or forwarding a room's report."""
    def require(condition):
        if not condition:
            raise ValueError("invalid trace summary")

    def fields(row, names):
        require(isinstance(row, dict) and row.keys() == set(names))

    def count(n):
        return type(n) is int and 0 <= n < 2**64

    def labels(items, allowed):
        require(isinstance(items, list) and all(isinstance(v, str) and v in allowed for v in items)
                and len(items) == len(set(items)))

    fields(data, ("status", "groups", "search_depleted"))
    require(count(data["search_depleted"]) and isinstance(data["groups"], list))
    for g in data["groups"]:
        fields(g, ("voice_model_id", "git_sha", "turns", "affected_turns", "replies", "joined",
                   "voice_cues", "incidents"))
        model, sha = g["voice_model_id"], g["git_sha"]
        require(model is None or isinstance(model, str) and (model in SPIKES or model in HISTORICAL_MODELS))
        require(sha is None or isinstance(sha, str) and re.fullmatch("[a-f0-9]{7,40}|[a-f0-9]{64}", sha))
        require(count(g["turns"]) and g["turns"] > 0)
        require(all(count(g[k]) and g[k] <= g["turns"] for k in ("affected_turns", "joined")))
        if g["voice_cues"] is not None:
            fields(g["voice_cues"], VOICE_CUES)
            require(all(map(count, g["voice_cues"].values())))
        d = g["replies"]
        fields(d, ("n", "p50", "p95", "max"))
        require(count(d["n"]) and d["n"] <= g["turns"])
        require(all(count(d[k]) if d["n"] else d[k] is None for k in ("p50", "p95", "max")))
        require(isinstance(g["incidents"], list) and len(g["incidents"]) <= 3)
        for c in g["incidents"]:
            fields(c, ("activities", "signals", "language", "count", "latest", "nearby"))
            labels(c["activities"], BRIEF_ACTIVITIES)
            labels(c["signals"], BRIEF_SIGNALS)
            require(c["signals"] and count(c["count"]) and c["count"] > 0)
            require(isinstance(c["language"], str) and c["language"] in HOUSEHOLD_SCRIPTS | {"mixed", "empty", "unknown"})
            for name in ("latest", "nearby"):
                if name == "nearby" and c[name] is None:
                    continue
                fields(c[name], TIMINGS)
                require(all(n is None or count(n) for n in c[name].values()))
        shown = sum(c["count"] for c in g["incidents"])
        require(shown <= g["affected_turns"] and (shown == g["affected_turns"] or len(g["incidents"]) == 3))
    require(data["status"] == brief_status(data))


def format_brief(data):
    validate_brief(data)
    if not data["groups"]:
        return "No turns in this window. Voice performance is unknown."
    lines, checks = [], set()
    for g in data["groups"]:
        turns, affected, d = g["turns"], g["affected_turns"], g["replies"]
        lines.append(f"{g['git_sha'] or 'unknown build'} · {g['voice_model_id'] or 'unknown model'}"
                     f" · {affected}/{turns} turns flagged · {g['joined']} matched to history")
        lines.append(f"  Speech end to first reply audio · p50 {d['p50']} ms · p95 {d['p95']} ms"
                     f" · {d['n']} measured" if d["n"] else "  No measured speech-end to reply intervals")
        cues = g["voice_cues"]
        lines.append(f"  Mixer cues · wake {cues['wake']} · thinking {cues['thinking']} · end {cues['conversation_end']}"
                     if cues else "  No mixer cues recorded")
        for c in g["incidents"]:
            tags = c["activities"]
            labels = ", ".join(s.replace("_", " ") for s in c["signals"])
            lines.append(f"  {c['count']}× {' + '.join(tags) or 'other'} ({c['language']}) · {labels}")
            latest, nearby = c["latest"], c["nearby"]
            if nearby:
                lines.append(f"    {'Interval (ms)':28} {'Latest':>7} {'Nearby unflagged':>17} {'Diff':>8}")
                for k, name in TIMINGS.items():
                    a, b = latest[k], nearby[k]
                    if a is None and b is None:
                        continue
                    delta = "—" if None in (a, b) else f"{a - b:+d}" if a != b else "0"
                    lines.append(f"    {name:28} {a if a is not None else '—':>7} {b if b is not None else '—':>17} {delta:>8}")
            else:
                lines.extend(f"    {name} · {latest[k]} ms" for k, name in TIMINGS.items() if latest[k] is not None)
            for tag in tags:
                if tag != "other":
                    checks.add("conversation" if tag == "speech-without-tool" else tag)
        rest = affected - sum(c["count"] for c in g["incidents"])
        if rest:
            lines.append(f"  {rest} more flagged turns in other patterns")
    if data["search_depleted"]:
        lines.append(f"Search credits depleted on {data['search_depleted']} calls. Check the search account separately.")
    if checks:
        lines.append("Offline check from the Quack repo · python3 tools/quack-eval.py --gate regressions " +
                     " ".join("--activity " + tag for tag in sorted(checks)))
    return "\n".join(lines)


def spike_result(model, process):
    try:
        report = json.loads(process.stdout, object_pairs_hook=unique_object)
    except (ValueError, RecursionError):
        report = None
    if report is not None and (not isinstance(report, dict) or report.get("model") != model):
        return "invalid_report"
    # INVARIANT: only provider diagnostics can signal depletion. Ignore transcripts,
    # tool results, and the broad billing_depleted field label (which includes auth).
    errors = report.get("errors", []) if report else []
    if not isinstance(errors, list) or not all(isinstance(e, str) for e in errors):
        return "invalid_report"
    if process.returncode or errors:
        detail = " ".join([process.stderr.decode(errors="replace"), *errors]).lower()
        detail = re.sub(r"[_\s-]+", " ", detail)
        if re.search(r"credentials unavailable|missing credentials|api key (?:not set|missing)", detail):
            return "missing_credentials"
        if re.search(r"refused sign in|unauthorized|unauthenticated|forbidden|invalid api key|"
                     r"api key not valid|http (?:401|403)\b|permission denied", detail):
            return "failed"
        # The client prefixes any 429 diagnostic with "quota exhausted".
        # A rate limit alone is not evidence of unpaid or spent credits.
        detail = re.sub(r"quota exhausted \(http 429\)", "", detail)
        if re.search(r"\b(?:insufficient (?:quota|credits?)|out of credits|payment required|"
                     r"exceeded your (?:current )?quota|usage limit reached|billing depleted|"
                     r"(?:quota|credits?) (?:(?:are|is) )?(?:exhausted|depleted)|"
                     r"credit balance (?:is )?(?:too low|exhausted)|http 402)\b", detail):
            return "skipped_depleted"
        return "failed"
    if not report:
        return "invalid_report"
    if SPIKES[model] == "live-spike":
        turns = report.get("turns")
        if not isinstance(turns, list) or len(turns) != 3 or not all(isinstance(t, dict) for t in turns):
            return "invalid_report"
        ok = report.get("barge_in_passed") is True and all(t.get("passed") is True for t in turns)
        for turn in turns:
            calls = turn.get("tool_calls", [])
            if not isinstance(calls, list) or any(not isinstance(call, dict) or call.get("ok") is not True
                                                  for call in calls):
                return "failed"
    else:
        stats = report.get("audio_stats")
        samples = stats.get("sample_count") if isinstance(stats, dict) else None
        if type(samples) is not int or "errors" not in report:
            return "invalid_report"
        attested_ok = (
            model != "gpt-live-1.2-codex"
            or report.get("model_source") == "server_attested"
        )
        ok = report.get("connected") is True and samples > 0 and attested_ok
    return "passed" if ok else "failed"


def spike(model, quackctl, state_dir, environ):
    # quackctl's defaults use synthetic fixtures, no playback, and mock home tools.
    command = SPIKES[model]
    try:
        with tempfile.TemporaryDirectory(prefix="quack-field-") as scratch:
            argv = [os.path.abspath(quackctl), command, "--model", model, "--out-dir", scratch]
            env = {"PATH": os.defpath, "QUACK_0DB_QA": "1", "TMPDIR": scratch}
            if command == "live-spike":
                if "GEMINI_API_KEY" in environ:
                    env["GEMINI_API_KEY"] = environ["GEMINI_API_KEY"]
            else:
                argv += ["--state-dir", os.path.abspath(state_dir)]
            result = subprocess.run(argv, stdin=subprocess.DEVNULL, capture_output=True,
                                    cwd=scratch, env=env, timeout=150)
            return spike_result(model, result)
    except subprocess.TimeoutExpired:
        return "timeout"
    except OSError:
        return "unavailable"


def dialogue_probe(model, scene, quackctl, state_dir, fixtures):
    """Only a fixed model and synthetic scene cross the process boundary."""
    script = Path(__file__).resolve().with_name("quack-dialogue-eval.py")
    argv = [sys.executable, str(script), "--live", "--json", "--model", model,
            "--quackctl", str(Path(quackctl).resolve()), "--state-dir", str(Path(state_dir).resolve()),
            "--fixtures", str(Path(fixtures).resolve()), "--scene", scene]
    try:
        result = subprocess.run(argv, capture_output=True, stdin=subprocess.DEVNULL,
                                env={"QUACK_0DB_QA":"1", "PATH":"/usr/local/bin:/usr/bin:/bin"}, timeout=270)
        data = json.loads(result.stdout, object_pairs_hook=unique_object)
        if data.get("model") != model or data.get("suite") != "quack-dialogue":
            return "invalid_report"
        turns = data["turns"]
        if not 1 <= len(turns) <= 8 or any(t["scene"] != scene for t in turns):
            return "invalid_report"
        statuses = {t["status"] for t in turns}
        if any(t["status"] == "passed" and
               (t.get("issues") != [] or t.get("projected_issues") != []) for t in turns):
            return "failed"
        if data["status"] == "pass" and statuses == {"passed"} and not result.returncode:
            return "passed"
        if data["status"] == "skip" and statuses <= {"passed", "skipped_depleted"} and "skipped_depleted" in statuses:
            return "skipped_depleted"
        for unavailable in ("missing_credentials", "timeout", "unavailable"):
            if statuses == {unavailable}:
                return unavailable
        return "failed"
    except subprocess.TimeoutExpired:
        return "timeout"
    except OSError:
        return "unavailable"
    except (ValueError, KeyError, TypeError, AttributeError, RecursionError):
        return "invalid_report"


def run_live(report, quackctl, state_dir, environ, fixtures=None):
    results = report["live"]
    for model in report["affected_models"]:
        scene = report.get("recommended_scenes", {}).get(model)
        if fixtures and scene and model in DIALOGUE_MODELS:
            results[model] = dialogue_probe(model, scene, quackctl, state_dir, fixtures)
        else:
            results[model] = spike(model, quackctl, state_dir, environ)
    return int(any(status not in {"passed", "skipped_depleted"} for status in results.values()))


def read_input():
    def timeout(*_):
        raise TimeoutError

    signal.signal(signal.SIGALRM, timeout)
    signal.alarm(30)
    try:
        limit = 64 * 1024 * 1024
        data = sys.stdin.buffer.read(limit + 1)
        if len(data) > limit:
            raise ValueError
        return data.decode("utf-8")
    finally:
        signal.alarm(0)


def household_report(raw, history, seconds, now):
    if not isinstance(history, list) or now.utcoffset() is None:
        raise ValueError
    data = summarize(raw, seconds, now, history)
    groups = data["groups"]
    totals = sum((g["counters"] for g in groups), Counter())
    signals = {key: totals[key] for key in HOUSEHOLD_SIGNALS}
    joined = sum(g["household"]["joined_history"] for g in groups)
    unverified = sum(g["household"]["outcomes"]["unverified"] + g["household"]["unmatched_requests"]
                     for g in groups)
    # A clear window is observational. Only controlled replay can validate intent and PCM.
    unknown_build = any(not g["git_sha"] for g in groups)
    status = ("fail" if any(signals.values()) else
              "blocked" if not joined or unverified or unknown_build or data["unattributed_turns"] else "clear")
    return dict(status=status, turns=data["turns"], signals=signals,
                groups=[{k:g[k] for k in ("git_sha", "voice_model_id", "turns", "household", "counters")}
                        for g in groups])


# (what was said, tools that succeeded) per turn, four seconds apart. PLAY, HALT and TIMER are tool names.
PLAY, HALT, TIMER = "sounds.play", "music.control", "timer.set"
MISUNDERSTOOD = (
    (("איזה קול עושה הספרה",), ("פרה לא ספרה", PLAY)), (("איזה קול עושה הספרה",), ("פרה!", PLAY)),
    (("איזה קול עושה הספרה",), ("אמרתי פרה", PLAY)), (("איזה קול עושה הספרה",), ("לא, פרה", PLAY)),
    (("איזה קול עושה הספרה",), ("תשמיע לי קול של פרה", PLAY)), (("תשמיע לי כלב", PLAY), ("לא כלב, חתול", PLAY)),
    (("play a goat sound", PLAY), ("no I said a boat", PLAY)), (("what does a hat say",), ("cat", PLAY)),
    (("как звучит цифра",), ("нет, я имела в виду корову", PLAY)),
    (("איזה קול עושה הספרה",), ("זה לא קול של ספרה זה קול של פרה בבקשה", PLAY)),
    (("איזה קול עושה הספרה",), ("לא לא אנחנו רוצים לשמוע עכשיו פרה גדולה ולא איזו ספרה", PLAY)),
    (("включи звук кита", PLAY), ("не кита, а кота", PLAY)),
)
HALF_DONE = (
    ("תפסיק את המוזיקה ותשמיע קול של פרה", HALT), ("די עם המוזיקה, תשמיע פרה", HALT),
    ("תעצור את המוזיקה ותנגן שיר", HALT), ("תעצור את השיר ותשים טיימר לחמש דקות", HALT),
    ("stop the song and set a timer for five minutes", HALT),
    ("stop it and play a dog sound", HALT), ("turn off the lights and play some music", "home.set"),
    ("pause the music and tell me what time it is",), ("выключи музыку и поставь таймер на пять минут", "media.stop"),
    ("Please stop that song and let me hear a cow.", HALT), ("עצור את השיר ואז תשמיע לי צליל של פרה.", HALT),
    ("Выключи песню и дай послушать корову.", HALT), ("Stop the music and play a cow sound", "music.play", "media.stop"),
)
RETRIED = ((("תשמיע לי קול של חתול",), ("תשמיע לי קול של חתול", PLAY)),
           (("set a timer for ten minutes",), ("set a timer for ten minutes", TIMER)))
# Ordinary household talk. Children repeat themselves, change animals and decline offers.
ORDINARY = (
    (("תשמיע פרה", PLAY), ("עוד פעם", "sounds.replay")), (("play a cow sound", PLAY), ("play a cow sound", PLAY)),
    (("תשמיע פרה", PLAY), ("תשמיע כלב", PLAY)), (("what does a cow say", PLAY), ("what does a dog say", PLAY)),
    (("как говорит корова", PLAY), ("включи корову", PLAY)), (("איך עושה פרה", PLAY), ("תשמיע את הפרה", PLAY)),
    (("play a cow", PLAY), ("more cows", PLAY)), (("play a cow", PLAY), ("no",)),
    (("תשמיע פרה", PLAY), ("לא תודה",)), (("stop the music and play a cow sound", "media.stop", PLAY),),
    (("תפסיק את המוזיקה ותשמיע פרה", PLAY),), (("תעצור את המוזיקה", HALT),),
    (("stop the song and set a timer for five minutes", "media.stop", TIMER),),
    (("תנגן את השיר שביל של נחל ירוק", "music.play"),), (("play stop in the name of love", "music.play"),),
    (("turn off the kitchen light and the hallway light", "home.set"),),
    (("tell me a story about a duck and a fox",),),
    (("tell me a story about a duck",), ("tell me a story about a duck",)),
    (("מה הספרה אחרי שבע",), ("ומה הספרה אחרי שמונה",)),
    (("what time is it", "clock.now"), ("what's the weather", "weather.get")),
    (("תגביר קצת", "speaker.volume"), ("תנגן שיר", "music.play")),
)


def household_self_test(check, request, announced):
    def turn(s, **values):
        return dict(announced, started_at=f"2026-01-02T00:00:{s:02}Z", **values)

    base = datetime(2026, 1, 2, tzinfo=timezone.utc)
    def grade(rows, *said):
        history = [dict(at=int(base.timestamp()) + s, said=words) for s, words in said]
        result = household_report(json.dumps(rows), history, 60, base.replace(second=59))
        check.assertNotIn("PRIVATE", json.dumps(result))
        return result

    wrong = turn(0, tools=[], first_audio_ms=3201)
    correction = turn(4, trigger="followup")
    stop = turn(10, tools=[dict(tool="music.control", ok=True, status="ok")],
                first_audio_ms=None, audio_chunks_post_tool=0)
    wake = turn(16)
    missed = dict(request, started_at="2026-01-02T00:00:25Z")
    words = ((4, "איזה קול עושה הספרה"), (8, "פרה לא ספרה"),
             (14, "Stop the music and play a cow sound"), (20, "PRIVATE"))
    rows = [wrong, correction, stop, wake, missed]
    result = grade(rows, *words)
    check.assertEqual(result["status"], "fail")
    check.assertEqual({k:v for k,v in result["signals"].items() if v},
                      dict(slow_spoken_reply=1, request_repair=1, sound_missing_voice=1,
                           compound_incomplete=1, rewake_after_partial_action=1))
    check.assertEqual(grade([], *words)["status"], "blocked")
    check.assertEqual(grade([wake])["status"], "blocked")
    check.assertEqual(grade([dict(wake, git_sha=None)], (20, "PRIVATE"))["status"], "blocked")
    check.assertEqual(grade([stop, wake], (14, "Stop the music"), (20, "Play a cow sound"))["status"], "clear")
    check.assertEqual(grade([stop, wake], (15, words[2][1]), (20, "PRIVATE"))["status"], "blocked")
    duplicate = dict(wake, duplicate_tts_phrase=True, tools=wake["tools"] * 2)
    check.assertEqual(grade([duplicate], (20, "PRIVATE"))["status"], "fail")
    quiet = dict(stop, tools=[], output_transcript_class="empty")
    check.assertEqual(grade([quiet], (14, "PRIVATE"))["signals"]["unanswered_input"], 1)

    def talk(*turns, answer="", **last):
        rows = [turn(4 * n, trigger="followup" if n else "live", turn_id=n + 1,
                     tools=[dict(tool=name, ok=True, status="playing" if name in SOUNDS else "ok") for name in tools])
                for n, (_, *tools) in enumerate(turns)]
        rows[-1].update(last)
        history = [dict(at=int(base.timestamp()) + 4 * n + 4, said=said, answer=answer)
                   for n, (said, *_) in enumerate(turns)]
        signals = household_report(json.dumps(rows), history, 60, base.replace(second=59))["signals"]
        return {k for k in ("request_repair", "repeated_request", "compound_incomplete",
                            "rewake_after_partial_action") if signals[k]}

    for book, expected in ((MISUNDERSTOOD, {"request_repair"}), (RETRIED, {"repeated_request"}), (ORDINARY, set()),
                           ([(one,) for one in HALF_DONE], {"compound_incomplete"})):
        for turns in book:
            check.assertEqual(talk(*turns), expected, turns)
    # Phrases written by someone who had not read the rules. The mistake counts may only fall.
    book = json.loads((Path(__file__).resolve().parents[1] / "eval/household-phrases.json").read_bytes())
    mistakes = {name: Counter(missed=0, false_alarms=0) for name in ("corrections", "half_done", "repeated")}

    def judge(name, flagged, expected):
        mistakes[name]["missed" if expected else "false_alarms"] += flagged != expected

    for before, answer, said, expected in book["corrections"]:
        judge("corrections", corrected(plain(before), plain(answer), plain(said)), expected)
    for said, tools, expected in book["half_done"]:
        asked, open_ = undone(plain(said), set(tools))
        judge("half_done", len(asked) > 1 and bool(open_), expected)
    for (first, second), expected in book["repeated"]:
        flags = talk((first[0], *first[2]), (second[0], *second[2]), answer=first[1])
        judge("repeated", "repeated_request" in flags, expected)
    check.assertEqual({name: dict(counts) for name, counts in mistakes.items()},
                      {name: book["allowed_mistakes"][name] for name in mistakes})
    # "No" can answer a question. It is a fix when the question held a word the family never said.
    for before, answer, reply, expected in (
        ("play the yellow song", "Which singer do you want?", "no, the live version", set()),
        ("play the yellow song", "Playing the yellow song.", "no, the live version", {"request_repair"}),
        ("מה עושה הספרה", "התכוונת לספרה שבע?", "לא, כבשה", {"request_repair"}),
        ("play something by coldplay", "Which coldplay song?", "yellow", set()),
        ("play a cow", "Here's a cow.", "no, a different one", set()),
        ("play a goat for the baby", "Here's a goat.", "put the boat book near the bath", set())):
        check.assertEqual(talk((before, PLAY), (reply, PLAY), answer=answer), expected, (before, answer, reply))
    check.assertEqual(talk(MISUNDERSTOOD[3][0], ("לא, פרה", "conversation.end")), set())
    # The same words stop counting across builds, models, games and pauses, or when nobody was heard.
    fix = MISUNDERSTOOD[0]
    for change in (dict(git_sha="bbbbbbbb"), dict(voice_model_id="grok-voice-latest"), dict(canvas=dict(game=True)),
                   dict(started_at="2026-01-02T00:00:40Z"), dict(saw_input_transcript=False), dict(trigger="touch")):
        check.assertEqual(talk(*fix, **change), set(), change)
    # A call that was refused or superseded delivered nothing.
    for change in (dict(ok=False), dict(status="superseded")):
        calls = [dict(tool=HALT, ok=True, status="ok"), dict(dict(tool=PLAY, ok=True, status="playing"), **change)]
        check.assertEqual(talk((HALF_DONE[0][0],), tools=calls), {"compound_incomplete"})
    for other in (turn(40), dict(wake, git_sha="bbbbbbbb"), dict(wake, trigger="followup")):
        check.assertEqual(grade([stop, other], *words)["signals"]["rewake_after_partial_action"], 0)


def brief_self_test(check, now):
    from copy import deepcopy

    def brief(*rows, history=None):
        return summarize(json.dumps(rows), 600, now, history, brief=True)

    start = "2026-01-01T23:59:00Z"
    sample = dict(started_at=start, status="ok", turn_id=900001, trigger="live", source_index=1,
                  git_sha="abc1234", voice_model_id="grok-voice-latest", input_transcript_class="en",
                  saw_input_transcript=True, scrubbed_summary="PRIVATE", voice_cues=["wake"],
                  tools=[dict(tool="music.play", ok=True, started_ms=500, duration_ms=200,
                              action_summary="PRIVATE")], local_vad_eos_ms=400, tool_call_ms=500,
                  tool_done_ms=700, first_audio_ms=1000)
    late = dict(sample, started_at="2026-01-01T23:59:25Z", turn_id=900002,
                first_audio_ms=3500, voice_cues=["wake", "thinking", "thinking", "conversation_end"])
    other = dict(sample, started_at="2026-01-01T23:59:24Z", source_index=2, first_audio_ms=1100)
    result = brief(sample, late, late, other, dict(other, input_transcript_class="ru", turn_id=900003,
                                                 source_index=1, first_audio_ms=1200))
    check.assertEqual(result["status"], "attention")
    group, = result["groups"]
    check.assertEqual((group["turns"], group["affected_turns"]), (4, 1))
    check.assertEqual(group["voice_cues"], dict(wake=4, thinking=2, conversation_end=1))
    case, = group["incidents"]
    check.assertEqual(case["latest"], dict(local_to_audio_ms=3100, endpoint_to_audio_ms=None, tool_ms=200,
                                           local_to_tool_ms=100, tool_to_audio_ms=2800, local_to_receipt_ms=300))
    check.assertEqual(case["nearby"]["local_to_audio_ms"], 600)
    check.assertIn("--activity music-media", format_brief(result))
    check.assertIn("+2500", format_brief(result))
    for secret in ("PRIVATE", "900001", start):
        check.assertNotIn(secret, json.dumps(result) + format_brief(result))
    check.assertEqual(brief(sample)["status"], "observed")
    check.assertEqual(brief()["status"], "unknown")
    check.assertEqual(brief(dict(sample, voice_model_id="PRIVATE"))["status"], "unknown")
    cue = brief(dict(sample, first_audio_ms=None, voice_cues=["thinking"]))
    check.assertEqual(cue["groups"][0]["replies"]["n"], 0)
    check.assertEqual(cue["status"], "unknown")
    check.assertIsNone(brief(other, late)["groups"][0]["incidents"][0]["nearby"])
    check.assertEqual(brief(dict(sample, tools=[], first_audio_ms=None, audio_chunks_pre_tool=0,
                                 audio_chunks_post_tool=0, output_transcript_class="empty"))["status"], "attention")
    many = brief(*(dict(sample, turn_id=i, error_kind=code) for i, code in enumerate(sorted(ERROR_KINDS))))
    check.assertEqual(len(many["groups"][0]["incidents"]), 3)
    check.assertIn("more flagged turns", format_brief(many))
    # The controller revalidates every field before printing a remote summary.
    for field in ("raw", "git_sha", "voice_cues", "voice_model_id", "turns"):
        invalid = deepcopy(result)
        invalid["groups"][0][field] = "PRIVATE"
        with check.assertRaises(ValueError):
            validate_brief(invalid)
    for field in ("signals", "activities", "language", "latest", "nearby"):
        invalid = deepcopy(result)
        incident = invalid["groups"][0]["incidents"][0]
        incident[field] = ["PRIVATE"] if isinstance(incident[field], list) else {"raw": "PRIVATE"}
        with check.assertRaises(ValueError):
            format_brief(invalid)


def self_test():
    from unittest import TestCase
    from unittest.mock import patch

    check = TestCase()
    now = datetime(2026, 1, 2, tzinfo=timezone.utc)
    brief_self_test(check, now)
    pair = dict(same_duration=True, same_literal_label=False, same_normalized_label=True,
                distinct_receipt_targets=True)
    repeat = dict(started_at="2026-01-01T23:59:00Z", status="ok", turn_id=1,
                  input_transcript_class="he", timer_set_pair=pair, scrubbed_summary="PRIVATE",
                  tools=[dict(tool="timer.set", ok=True, action_summary="PRIVATE")] * 2)
    batch = [repeat, repeat, dict(repeat, turn_id=2), dict(repeat, source_index=1)]
    observed = summarize(json.dumps(batch), 600, now)
    check.assertEqual(observed["affected_turns"], 3)
    check.assertEqual(observed["groups"][0]["incidents"], [
        dict(activities=("timers-alarms",), signals=("duplicate_timer_set",), language="he", count=3,
             evidence=dict(same_request=True, **pair))])
    check.assertNotIn("PRIVATE", json.dumps(observed))
    partial = dict(repeat, timer_set_pair=None, barge_in_vad=dict(armed_ms=100))
    rich = dict(repeat, barge_in_vad=dict(armed_ms=300, silero_ms=200))
    check.assertEqual(summarize(json.dumps([rich, partial]), 600, now),
                      summarize(json.dumps([partial, rich]), 600, now))
    for change in (dict(same_duration=False), dict(same_normalized_label=False),
                   dict(distinct_receipt_targets=False)):
        check.assertFalse(issues(dict(repeat, timer_set_pair=dict(pair, **change))))
    for bad in (dict(pair, same_duration=1), dict(pair, label="PRIVATE"), {}):
        with check.assertRaises(ValueError):
            issues(dict(repeat, timer_set_pair=bad))
    check.assertFalse(issues(dict(repeat, timer_set_pair=None)))
    home = dict(repeat, timer_set_pair=None, home_retry_blocked=True, tools=[
        dict(tool="home.set", status="pending_confirmation", ok=True, entity_id="PRIVATE")])
    report = summarize(json.dumps([home]), 600, now)
    check.assertEqual(report["groups"][0]["quality"]["home_retries_blocked"], 1)
    check.assertEqual(report["affected_turns"], 0)
    check.assertNotIn("PRIVATE", json.dumps(report))
    for key in ("sound_followup_corrected", "home_retry_blocked"):
        with check.assertRaises(ValueError):
            issues(dict(home, **{key:"PRIVATE"}))
    # One symptom, five different activities. Retries count as one observed turn.
    marked = dict(home, status="error", turn_id=None)
    sound = dict(marked, tools=[dict(tool="sounds.replay", ok=True)] * 2, sound_followup_corrected=True)
    game = dict(marked, canvas=dict(game=True, completed=True, clue_preempted_count=0,
                                    unsolicited_tts_count=0, answer_source="touch"), tools=[])
    speech = dict(marked, saw_input_transcript=True, tools=[])
    unknown = dict(marked, tools=[dict(tool="PRIVATE", ok=True)])
    family = summarize(json.dumps([marked, sound, game, speech, unknown]), 600, now)["groups"][0]
    check.assertEqual(family["quality"]["activity_turns"],
                      {"home":1, "sounds":1, "games":1, "speech-without-tool":1, "other":1})
    check.assertEqual(family["quality"]["game_completed_turns"], 1)
    check.assertEqual(family["quality"]["game_clue_preempted_count"], 0)
    check.assertEqual(family["quality"]["game_answer_sources"], {"touch": 1})
    check.assertEqual(family["quality"]["sound_followups_corrected"], 1)
    check.assertEqual(len(family["incidents"]), 5)
    check.assertNotIn("PRIVATE", json.dumps(family))
    xai, codex, gemini = "grok-voice-latest", "gpt-live-1.2-codex", "models/gemini-4-live"
    clean = "models/gemini-3.8-live"
    base = dict(started_at="2026-01-02T01:00:00+02:00", status="ok", git_sha="ccc7dac",
                scrubbed_summary="PRIVATE")
    idle = dict(base, voice_model_id=xai, trigger="followup", status="idle_timeout")
    for turn, expected in ((idle, 1), (dict(idle, trigger="live"), 0), (dict(idle, status="ok"), 0)):
        group = summarize(json.dumps([turn]), 7200, now)["groups"][0]
        check.assertEqual(group["quality"]["followup_idle_timeout"], expected)
        check.assertEqual(group["incidents"], [])
        check.assertEqual(group["affected_turns"], 0)
    rows = [
        dict(base, voice_model_id=xai, dropped_pcm_frames=30, error_kind="pcm24k_zero_dropout"),
        dict(base, voice_model_id=xai, git_sha="abc1234", local_barge_in_retracted=True),
        dict(base, voice_model_id=codex, status="connection_error", error_kind="billing_depleted"),
        dict(base, voice_model_id=gemini, input_transcript_class="empty", first_audio_ms=0),
        dict(base, voice_model_id=clean, input_transcript_class="empty", suppressed_audio_chunks=2),
        dict(base, voice_model_id=clean, status="error", started_at="2026-01-01T17:59:00Z"),
        dict(base, voice_model_id="grok-voice-PRIVATE", git_sha="PRIVATE", error_kind="PRIVATE"),
        dict(base, model=clean, resume_fallback_reason="Wedged", tools=[dict(tool="PRIVATE", ok=False)]),
    ]
    report = summarize(json.dumps(dict(count=len(rows), traces=rows)), duration("6h"), now)
    check.assertEqual(report, summarize("\n".join(map(json.dumps, rows)), duration("360m"), now))
    check.assertEqual(report["affected_models"], sorted([xai, codex, gemini]))
    check.assertEqual((report["turns"], report["affected_turns"], report["unattributed_affected_turns"]),
                      (7, 6, 2))
    check.assertEqual(len(report["groups"]), 7)
    counters = sum((g["counters"] for g in report["groups"]), Counter())
    check.assertEqual(counters["pcm_dropped_total"], 30)
    for issue in ("pcm24k_zero_dropout", "local_barge_in_retracted", "connection_error",
                  "billing_depleted", "audible_empty_said_reply", "tool_errors", "wedged_resume"):
        check.assertEqual(counters[issue], 1)
    # A release with all tools marked OK can still repeat a reply and be slow.
    clean_turn = dict(base, voice_model_id=xai, session_id=7, input_transcript_class="he",
                      output_transcript_class="he", trigger="live", saw_input_transcript=True,
                      ws_ready_ms=1711, local_vad_eos_ms=970, end_of_speech_ms=1500,
                      first_audio_ms=1850)
    call = dict(tool="clock.now", ok=True)
    local = dict(clean_turn, tool_call_ms=1700, tool_done_ms=1825, device_prompt=True, tools=[call])
    remote = dict(local, device_prompt=False, first_audio_ms=2625)
    legacy = {k: v for k, v in local.items() if k != "device_prompt"}
    samples = [local, remote, legacy, dict(local, tools=[call, call]),
               dict(local, tools=[dict(call, ok=False)]), dict(local, first_audio_ms=1500),
               dict(local, tool_done_ms=None), dict(local, trigger="touch")]
    result = summarize(json.dumps(samples), 7200, now)["groups"][0]["quality"]
    check.assertEqual(result["by_language"]["he"]["tool_done_to_audio_ms"],
                      {"device": distribution([25]), "provider": distribution([800])})
    grouped = summarize(json.dumps([dict(local, local_lookup_ms=1660), local, remote]), 7200, now)
    check.assertEqual(grouped["groups"][0]["quality"]["by_language"]["he"]["local_lookup_turns"], 1)
    with check.assertRaises(ValueError):
        issues(dict(local, local_lookup_ms=True))
    with check.assertRaises(ValueError):
        issues(dict(local, tool_done_ms=True))
    for model in (xai, codex):
        tool_leak = dict(clean_turn, voice_model_id=model, tool_speech_blocked=True,
                         tools=[dict(tool="sounds.play", ok=True, duration_ms=140)])
        leak = summarize(json.dumps([tool_leak]), 7200, now)
        check.assertEqual(leak["affected_models"], [model])
        check.assertEqual(leak["recommended_scenes"], {model:"sounds-he"})
        check.assertEqual(leak["groups"][0]["counters"]["tool_speech_blocked"], 1)
    late = dict(clean_turn, input_transcript_class="ru", output_transcript_class="en",
                first_audio_ms=5100, trigger="followup", ws_ready_ms=0)
    empty = dict(base, voice_model_id=xai, trigger="followup", input_transcript_class="empty",
                 session_id=7, first_audio_ms=2600, local_vad_eos_ms=1100)
    blocked = dict(base, voice_model_id=xai, trigger="followup", session_id=7,
                   status="not_addressed", unrecognized_reply_blocked=True, recognition_wait_ms=800)
    plays = dict(base, voice_model_id=xai, session_id=9, input_transcript_class="en",
                 tools=[dict(tool="music.play", ok=True, duration_ms=2150)])
    batch = [clean_turn, empty, dict(empty, repeated_unprompted_reply=True), blocked, dict(empty, session_id=8), late, plays]
    for index, row in enumerate(batch):
        batch[index] = dict(row, started_at=f"2026-01-01T23:00:{index:02d}Z")
    stats = summarize(json.dumps(batch[::-1]), 7200, now)["groups"][0]
    check.assertEqual(stats["counters"]["audible_empty_said_reply"], 3)
    check.assertEqual(stats["counters"]["repeated_unprompted_reply"], 1)
    check.assertEqual(stats["counters"]["slow_spoken_reply"], 1)
    check.assertEqual(stats["counters"]["reply_language_mismatch"], 1)
    q = stats["quality"]
    check.assertEqual(q["max_empty_reply_streak"], 2)
    check.assertEqual(q["acoustics"]["measured_turns"], 0)
    check.assertEqual(q["acoustics"]["unmeasured_turns"], len(batch))
    check.assertIsNone(q["acoustics"]["peak_imbalance_db"]["p50"])
    acoustic = dict(capture_clip_samples=[18, 3], processed_clip_samples=7, peak_imbalance_db=15.0)
    grouped = [dict(empty, source_index=n) for n in [1, 2]]
    grouped.append(dict(blocked, room_response_filter="aside", spatial=dict(acoustics=acoustic)))
    grouped.append(dict(blocked, room_response_filter="local_lookup", local_lookup_ms=1600))
    grouped.append(dict(blocked, room_response_filter="PRIVATE"))
    observed = summarize(json.dumps(grouped), 7200, now)["groups"][0]["quality"]
    check.assertEqual(observed["max_empty_reply_streak"], 1)
    check.assertEqual(observed["block_reasons"], {"aside": 1, "local_lookup": 1})
    check.assertEqual(observed["acoustics"]["input_clip_samples"], [18, 3])
    check.assertEqual(observed["acoustics"]["measured_turns"], 1)
    check.assertEqual(observed["acoustics"]["both_inputs_clip_turns"], 1)
    check.assertEqual(observed["acoustics"]["processed_clip_samples"], 7)
    check.assertEqual(observed["acoustics"]["peak_imbalance_db"]["p50"], 15)
    check.assertNotIn("PRIVATE", json.dumps(observed))
    windows = [dict(empty, barge_in_vad=item) for item in
               [dict(armed_ms=100), dict(armed_ms=500, silero_ms=460), dict(armed_ms=40, silero_ms=0)]]
    measured = summarize(json.dumps(windows), 7200, now)["groups"][0]["quality"]
    check.assertEqual(measured["acoustics"]["interruption_ms"], dict(silero=460, earshot=80, unknown=100))
    for active in (True, -1, 61):
        with check.assertRaises(ValueError):
            summarize(json.dumps([dict(empty, barge_in_vad=dict(armed_ms=60, silero_ms=active))]), 7200, now)
    for bad in (dict(acoustic, processed_clip_samples=-1), dict(acoustic, capture_clip_samples=[0]),
                dict(acoustic, peak_imbalance_db=float("nan"))):
        with check.assertRaises(ValueError):
            summarize(json.dumps([dict(blocked, spatial=dict(acoustics=bad))]), 7200, now)
    check.assertEqual(q["unrecognized_reply_blocked"], 1)
    check.assertEqual(q["cold_connect_ms"]["n"], 1)
    check.assertEqual(q["by_language"]["he"]["endpoint_to_audio_ms"]["p50"], 350)
    check.assertEqual(q["by_language"]["ru"]["local_end_to_audio_ms"]["p95"], 4130)
    for action, status in (("play", "playing"), ("replay", "replaying"), ("different", "playing-alternate")):
        local_sound = dict(clean_turn, device_prompt=True, tools=[
            dict(tool=f"sounds.{action}", ok=True, status=status)])
        check.assertEqual(issues(local_sound), {"grok_sound_voice_switch": 1})
        check.assertFalse(issues(dict(local_sound, device_prompt=False)))
        check.assertFalse(issues(dict(local_sound, voice_model_id=codex)))
    # A completion fallback can stamp EOS from the first PCM packet itself.
    def endpoints(t):
        return quality([(now, t, issues(t))])["by_language"]["he"]["endpoint_to_audio_ms"]

    for ms in (123, 125):
        inferred = dict(clean_turn, local_vad_eos_ms=None, end_of_speech_ms=ms, first_audio_ms=ms)
        check.assertEqual(endpoints(inferred)["n"], 0)
        check.assertEqual(endpoints(dict(inferred, server_vad_eos_ms=ms))["p50"], 0)
        check.assertEqual(endpoints(dict(inferred, local_vad_eos_ms=ms-20))["p50"], 20)
        check.assertEqual(endpoints(dict(inferred, end_of_speech_ms=ms-1))["p50"], 1)
    # A late provider endpoint can hide most of the wait the speaker heard.
    drag = dict(clean_turn, voice_model_id=codex, local_vad_eos_ms=1100,
                end_of_speech_ms=2980, first_audio_ms=4130)
    control = dict(drag, voice_model_id=xai, first_audio_ms=3300)
    timing = summarize(json.dumps([drag, control]), 7200, now)
    check.assertEqual(timing["affected_models"], [codex])
    check.assertEqual(timing["recommended_scenes"], {codex: "essentials-he"})
    check.assertEqual(issues(drag), {"slow_spoken_reply": 1})
    check.assertFalse(issues(control))
    check.assertFalse(issues(dict(drag, local_vad_eos_ms=None)))
    check.assertFalse(issues(dict(drag, local_vad_eos_ms=5400)))
    check.assertFalse(issues(dict(drag, saw_input_transcript=False)))
    check.assertFalse(issues(dict(drag, trigger="proactive")))
    wire = dict(drag, server_vad_eos_ms=2980, end_of_speech_ms=1900, tool_call_ms=3500)
    spans = quality([(now, wire, issues(wire))])["by_language"]["he"]
    check.assertEqual(spans["endpoint_to_audio_ms"]["p50"], 1150)
    check.assertEqual(spans["endpoint_to_tool_ms"]["p50"], 520)
    check.assertFalse(issues(dict(wire, local_vad_eos_ms=None)))
    check.assertEqual(issues(dict(control, server_vad_eos_ms=0)), {"slow_spoken_reply": 1})
    with check.assertRaises(ValueError):
        issues(dict(wire, server_vad_eos_ms="PRIVATE"))
    # A successful silent playback command has no first audio from the assistant.
    silent = dict(drag, first_audio_ms=None, tool_call_ms=3500, tool_done_ms=3600,
                  tools=[dict(tool="music.control", ok=True)])
    check.assertEqual(issues(silent), {"slow_music_command": 1})
    check.assertFalse(issues(dict(silent, tool_call_ms=None)))
    check.assertFalse(issues(dict(silent, tool_call_ms=3300)))
    check.assertFalse(issues(dict(silent, tools=[dict(tool="clock.now", ok=True)])))
    check.assertFalse(issues(dict(silent, status="interrupted")))
    check.assertEqual(issues(dict(silent, first_audio_ms=4130)), {"slow_spoken_reply": 1})
    measured = summarize(json.dumps([silent]), 7200, now)
    check.assertEqual(measured["recommended_scenes"], {codex: "transport-he"})
    spans = measured["groups"][0]["quality"]["by_language"]["he"]
    check.assertEqual(spans["local_end_to_tool_ms"]["p50"], 2400)
    check.assertEqual(spans["endpoint_to_tool_ms"]["p50"], 520)
    check.assertEqual(spans["local_end_to_audio_ms"]["n"], 0)
    # A timely search cannot conceal a late dispatch of the requested recording.
    search = dict(tool="music.search", ok=True, started_ms=2000)
    play = dict(tool="music.play", ok=True, started_ms=4250)
    sourced = dict(silent, tool_call_ms=2000, tools=[search, play])
    check.assertEqual(issues(sourced), {"slow_music_command": 1})
    check.assertFalse(issues(dict(sourced, tools=[search, dict(play, started_ms=3100)])))
    check.assertFalse(issues(dict(sourced, tools=[search, dict(play, ok=False)]))["slow_music_command"])
    with check.assertRaises(ValueError):
        issues(dict(sourced, tools=[search, dict(play, started_ms=True)]))
    # An overall OK turn hid a failed lookup and a subsequent video launch.
    miss = dict(play, ok=False, status="no_confident_match", duration_ms=920)
    video = dict(tool="youtube.play", ok=True, started_ms=5407)
    failed = dict(sourced, tools=[video, miss])
    check.assertEqual(issues(failed), {"tool_errors": 1, "music_play_errors": 1,
                                      "music_no_confident_match": 1, "music_error_then_video": 1})
    check.assertEqual(issues(dict(failed, tools=[dict(miss, status="error"), video])),
                      {"tool_errors": 1, "music_play_errors": 1, "music_error_then_video": 1})
    for unrelated in (dict(video, started_ms=5169), dict(video, started_ms=None), dict(video, ok=False),
                      dict(video, status="superseded"), dict(video, status="unavailable")):
        check.assertFalse(issues(dict(failed, tools=[miss, unrelated]))["music_error_then_video"])
    early = dict(play, started_ms=1500)
    for calls in ([early, play], [play, early], [dict(play, status="superseded")]):
        check.assertFalse(issues(dict(sourced, tools=calls))["slow_music_command"])
    check.assertTrue(issues(dict(sourced, tools=[dict(early, status="not_started"), play]))["slow_music_command"])
    # A fast dispatch with a slow provider can still leave a silent gap.
    arriving = dict(early, started_ms=1914, duration_ms=2887)
    waited = dict(silent, tools=[arriving])
    check.assertEqual(issues(waited), {"slow_music_receipt": 1})
    # A quick spoken introduction cannot turn a late music receipt into a timely one.
    introduced = dict(waited, first_audio_ms=1500, audio_chunks_pre_tool=1)
    check.assertEqual(issues(introduced), {"slow_music_receipt": 1})
    check.assertFalse(issues(dict(introduced, tools=[dict(arriving, status="superseded")])))
    check.assertFalse(issues(dict(introduced, tools=[dict(arriving, duration_ms=100)])))
    # Count attempts by voice turn. A failed retry cannot disappear, and a
    # second receipt for the same request is never a second successful turn.
    quick = dict(arriving, duration_ms=100, status="ok")
    attempts = [dict(silent, tools=calls) for calls in (
        [quick], [miss], [dict(quick, status="not_started")], [miss, dict(arriving, status="ok")],
        [dict(quick, status="superseded")], [dict(quick, duration_ms=None)], [quick, quick],
        [dict(quick, status="unknown")], [search])]
    by_language = summarize(json.dumps(attempts), 7200, now)["groups"][0]["quality"]["by_language"]
    check.assertEqual(by_language["he"]["music_receipts"], {
        "on_time": 1, "late": 1, "no_start": 2, "unmeasured": 2, "multiple": 1, "cancelled": 1})
    # A strict miss recovered in the same turn by a started music.play counts in
    # music_miss_recovered without raising music failure incidents; an unrecovered miss still fails.
    recovered_turn = dict(silent, tools=[dict(quick, ok=False, status="no_confident_match"), quick])
    check.assertEqual(issues(recovered_turn), {})
    recovered_summary = summarize(json.dumps([recovered_turn]), 7200, now)
    check.assertEqual(recovered_summary["affected_turns"], 0)
    check.assertEqual(recovered_summary["groups"][0]["incidents"], [])
    check.assertEqual(recovered_summary["groups"][0]["quality"]["music_miss_recovered"], 1)
    check.assertEqual(recovered_summary["groups"][0]["quality"]["by_language"]["he"]["music_receipts"],
                      {"on_time": 1})
    unrecovered_turn = dict(silent, tools=[dict(quick, ok=False, status="no_confident_match")])
    check.assertEqual(issues(unrecovered_turn), {
        "tool_errors": 1, "music_play_errors": 1, "music_no_confident_match": 1})
    unrecovered_summary = summarize(json.dumps([unrecovered_turn]), 7200, now)
    check.assertEqual(unrecovered_summary["affected_turns"], 1)
    check.assertEqual(unrecovered_summary["groups"][0]["quality"]["music_miss_recovered"], 0)
    check.assertEqual(unrecovered_summary["groups"][0]["quality"]["by_language"]["he"]["music_receipts"],
                      {"no_start": 1})
    # Unstarted, unmeasured (missing status), intervening youtube.play, or reversed follow-ups do not count as recovered.
    for unrecovered_calls in ([dict(quick, ok=False, status="no_confident_match"),
                               dict(quick, status="not_started")],
                              [dict(quick, ok=False, status="no_confident_match"),
                               {k: v for k, v in quick.items() if k != "status"}],
                              [dict(quick, ok=False, status="no_confident_match"),
                               dict(tool="youtube.play", ok=True, status="playing"),
                               quick],
                              [quick, dict(quick, ok=False, status="no_confident_match")]):
        row = dict(silent, tools=unrecovered_calls)
        check.assertTrue(issues(row)["music_no_confident_match"])
        check.assertEqual(summarize(json.dumps([row]), 7200, now)["groups"][0]["quality"]["music_miss_recovered"], 0)
    for local in (2500, None):
        delayed = dict(silent, local_vad_eos_ms=local, server_vad_eos_ms=1000,
                       tools=[dict(quick, started_ms=2000, duration_ms=1500)])
        check.assertTrue(issues(delayed)["slow_music_receipt"])
        check.assertEqual(music_receipts([delayed]), {"late": 1})
    for status in ("superseded", "cancelled"):
        cancelled = dict(silent, tools=[dict(quick, status=status, ok=False)])
        check.assertEqual(music_receipts([cancelled]), {"cancelled": 1})
        check.assertFalse(issues(cancelled))
    spans = quality([(now, waited, issues(waited))])["by_language"]["he"]
    check.assertEqual(spans["local_end_to_music_receipt_ms"]["p50"], 3701)
    check.assertEqual(issues(dict(waited, tools=[dict(arriving, status="not_started")])),
                      {"music_not_started": 1})
    check.assertFalse(issues(dict(waited, tools=[dict(arriving, status="superseded")])))
    grouped = summarize(json.dumps([failed]), 7200, now)
    check.assertEqual(grouped["recommended_scenes"], {codex: "music-he"})
    spans = grouped["groups"][0]["quality"]["by_language"]["he"]
    check.assertEqual(spans["failed_music_tool_ms"]["p50"], 920)
    check.assertEqual(spans["music_tool_ms"]["n"], 0)
    reasoning = [dict(drag, reasoning=dict(requests=2, active_ms=1430)),
                 dict(control, voice_model_id=codex, reasoning=dict(requests=0, active_ms=0)),
                 dict(control, voice_model_id=codex)]
    grouped = summarize(json.dumps(reasoning), 7200, now)["groups"][0]
    spans = grouped["quality"]["by_language"]["he"]
    check.assertEqual(spans["reasoning_measured_turns"], 2)
    check.assertEqual(spans["reasoning_active_ms"]["n"], 1)
    check.assertEqual(spans["reasoning_active_ms"]["p50"], 1430)
    with check.assertRaises(ValueError):
        issues(dict(drag, reasoning=dict(requests=1, active_ms="PRIVATE")))
    with check.assertRaises(ValueError):
        issues(dict(silent, tool_call_ms=True))
    check.assertEqual(q["by_language"]["en"]["music_tool_ms"]["p50"], 2150)
    check.assertEqual(q["by_language"]["en"]["endpoint_to_audio_ms"]["n"], 0)
    check.assertNotIn("PRIVATE", json.dumps(q))
    check.assertEqual(summarize(json.dumps([blocked]), 7200, now)["affected_models"], [])
    check.assertEqual(summarize(json.dumps([late]), 7200, now)["affected_models"], [xai])
    pictures = [dict(clean_turn, device_prompt=True, canvas=dict(picture=True, picture_failure=code))
                for code in ("visual_credits_depleted", "PRIVATE")]
    evidence = summarize(json.dumps(pictures), 7200, now)
    check.assertEqual(evidence["affected_models"], [])
    q = evidence["groups"][0]["quality"]
    check.assertEqual(q["device_prompt_turns"], 2)
    check.assertEqual(q["picture_turns"], 2)
    check.assertEqual(q["picture_failure_turns"], {"visual_credits_depleted": 1})
    check.assertNotIn("PRIVATE", json.dumps(evidence))
    unpaid_search = dict(clean_turn, tools=[dict(tool="web.search", ok=False, status="credits_depleted")])
    isolated = summarize(json.dumps([unpaid_search]), 7200, now)
    check.assertEqual(isolated["affected_models"], [])
    check.assertEqual(isolated["dependencies"]["gemini_grounded_search"],
                      {"calls":1, "status":"skipped_depleted"})
    targeted = summarize(json.dumps([dict(empty, output_transcript_class="ru"),
        dict(plays, voice_model_id=codex, input_transcript_class="he", tools=[dict(tool="music.play",ok=False)]),
        dict(clean_turn, voice_model_id=gemini)]), 7200, now)
    check.assertEqual(targeted["recommended_scenes"], {xai:"kitchen-ru", codex:"music-he"})
    with patch("subprocess.run") as call:
        def fake(argv, **kwargs):
            model = argv[argv.index("--model")+1]
            scene = argv[argv.index("--scene")+1]
            check.assertEqual(targeted["recommended_scenes"][model], scene)
            check.assertNotIn("PRIVATE", str(argv))
            check.assertEqual(kwargs["env"]["QUACK_0DB_QA"], "1")
            depleted = model == codex
            return subprocess.CompletedProcess(argv, 0, json.dumps(dict(model=model, suite="quack-dialogue",
                status="skip" if depleted else "pass", turns=[dict(scene=scene, issues=[], projected_issues=[],
                status="skipped_depleted" if depleted else "passed")])).encode())
        call.side_effect = fake
        check.assertEqual(run_live(targeted, "stub", "profile", {}, "corpus"), 0)
        check.assertEqual(call.call_count, 2)
        check.assertEqual(targeted["live"], {codex:"skipped_depleted", xai:"passed"})
    rejected = dict(model=xai, suite="quack-dialogue", status="pass",
                    turns=[dict(scene="essentials-en", status="passed", issues=[], projected_issues=["false_rejection"])])
    with patch("subprocess.run", return_value=subprocess.CompletedProcess([], 0, json.dumps(rejected).encode())):
        check.assertEqual(dialogue_probe(xai, "essentials-en", "stub", "profile", "corpus"), "failed")
    spoken = dict(base, audio_chunks_pre_tool=2, audio_chunks_post_tool=1)
    sound = dict(tool="sounds.play", ok=True, status="playing")
    request = dict(base, voice_model_id=codex, session_id=12, trigger="live",
                   input_transcript_class="he", saw_input_transcript=True, total_ms=4000,
                   audio_chunks_pre_tool=0, audio_chunks_post_tool=0, first_audio_ms=None,
                   local_vad_eos_ms=1000, tools=[sound])
    check.assertEqual(issues(request), {"sound_missing_voice": 1})
    for mode in ("touch", "companion"):
        check.assertFalse(issues(dict(request, trigger=mode)))
    check.assertFalse(issues(dict(request, status="interrupted")))
    check.assertFalse(issues(dict(request, tools=[dict(sound, status="cache-miss")])))
    check.assertFalse(issues(dict(request, canvas={"game":True})))
    check.assertEqual(issues(dict(request, first_audio_ms=1800, audio_chunks_post_tool=1)),
                      {"sound_single_chunk": 1})
    announced = dict(request, first_audio_ms=1800, audio_chunks_post_tool=50)
    check.assertFalse(issues(announced))
    check.assertEqual(issues(dict(announced, first_audio_ms=3201)), {"slow_spoken_reply":1})
    check.assertFalse(issues(dict(announced, first_audio_ms=3200)))
    household_self_test(check, request, announced)
    check.assertEqual(issues(dict(spoken, tools=[sound, sound])),
                      {"pre_post_duplicate_audio": 1, "duplicate_same_turn_tool": 1})
    check.assertEqual(issues(dict(spoken, tools=[dict(sound, status="ambiguous-miss")])), {})
    check.assertEqual(issues(dict(spoken, tools=[dict(tool="clock.now", ok=True)])),
                      {"query_pre_post_speech": 1})
    intro_bad = dict(base, sound_intro_rejected=True, pre_play_speech_suppressed=True,
                     stale_input_transcript_dropped=2)
    check.assertEqual(issues(intro_bad), {
        "sound_intro_rejected": 1, "pre_play_speech_suppressed": 1, "stale_input_transcript_dropped": 2,
    })
    check.assertEqual(choose_scene(dict(intro_bad, input_transcript_class="he"), issues(intro_bad)),
                      (4, "sounds-he"))
    with check.assertRaises(ValueError):
        issues(dict(base, sound_intro_rejected="PRIVATE"))
    with check.assertRaises(ValueError):
        issues(dict(base, stale_input_transcript_dropped=-1))
    early = dict(base, voice_model_id=clean, status="interrupted", first_audio_ms=100,
                 barge_in_source="local_vad", barge_in_ms=2099)
    for n, expected in ((2, 0), (3, 3)):
        check.assertEqual(summarize(json.dumps([early] * n), 7200, now)["affected_turns"], expected)
    for bad in ("", "PRIVATE", '{"traces":[null]}', '{"traces":[],"count":2}',
                '{"status":"ok","status":"error"}', json.dumps(dict(base, started_at="invalid"))):
        with check.assertRaises((ValueError, TypeError)):
            summarize(bad, 3600, now)

    def result(code=0, error="", **data):
        return subprocess.CompletedProcess([], code, json.dumps(data).encode() if data else b"", error.encode())

    depleted = result(1, "ChatGPT Live voice quota exhausted (HTTP 429): insufficient_quota PRIVATE")
    check.assertEqual(spike_result(codex, result(1, "ChatGPT Live voice quota exhausted (HTTP 429): usage_limit_reached")),
                      "skipped_depleted")
    check.assertEqual(spike_result(codex, result(1, "credit_balance_exhausted")), "skipped_depleted")
    check.assertEqual(spike_result(codex, result(1, "HTTP 403 credit_balance_exhausted")), "failed")
    check.assertEqual(spike_result(xai, result(1, "Grok Voice quota exhausted (HTTP 429): rate limit")), "failed")
    passed = result(model=xai, connected=True, errors=[], audio_stats={"sample_count": 16},
                    output_transcript="PRIVATE")
    failed = result(1, "PRIVATE", model=gemini, turns=[dict(passed=False)] * 3,
                    barge_in_passed=True, transcript="quota exhausted")
    with patch("subprocess.run", side_effect=[depleted, passed, failed]) as stub:
        check.assertEqual(run_live(report, "quackctl", "state", {}), 1)
        check.assertEqual(report["live"], {codex: "skipped_depleted", xai: "passed", gemini: "failed"})
        check.assertEqual(stub.call_count, 3)
        for call, model in zip(stub.call_args_list, report["affected_models"]):
            scratch = call.kwargs["cwd"]
            check.assertFalse(os.path.exists(scratch))
            check.assertEqual(call.kwargs["stdin"], subprocess.DEVNULL)
            check.assertLessEqual(call.kwargs["timeout"], 150)
            state = [] if model == gemini else ["--state-dir", os.path.abspath("state")]
            check.assertEqual(call.args[0][1:], [SPIKES[model], "--model", model, "--out-dir", scratch, *state])
    check.assertNotIn("PRIVATE", json.dumps(report))
    check.assertEqual(spike_result(gemini, result(1, "GEMINI_API_KEY not set")), "missing_credentials")
    check.assertEqual(spike_result(codex, passed), "invalid_report")
    codex_unattested = result(model=codex, model_source="request", connected=True, errors=[],
                              audio_stats={"sample_count": 16})
    codex_attested = result(model=codex, model_source="server_attested", connected=True, errors=[],
                            audio_stats={"sample_count": 16})
    check.assertEqual(spike_result(codex, codex_unattested), "failed")
    check.assertEqual(spike_result(codex, codex_attested), "passed")
    check.assertEqual(spike_result(xai, result()), "invalid_report")
    check.assertEqual(spike_result(xai, result(1, "HTTP 403 quota exceeded")), "failed")
    check.assertEqual(spike_result(gemini, result(1, "HTTP 429 RESOURCE_EXHAUSTED rate limit")), "failed")
    check.assertEqual(spike_result(gemini, result(1, "Your prepayment credits are depleted")),
                      "skipped_depleted")
    good = result(model=gemini, turns=[dict(passed=True)] * 3, barge_in_passed=True)
    check.assertEqual(spike_result(gemini, good), "passed")
    with patch("subprocess.run", side_effect=subprocess.TimeoutExpired("stub", 150)):
        check.assertEqual(spike(codex, "stub", "state", {}), "timeout")
    with patch("subprocess.run", side_effect=[depleted, passed]):
        check.assertEqual(run_live(dict(affected_models=[codex, xai], live={}), "stub", "state", {}), 0)
    print('{"self_test":"passed","failed":0}')
    return 0


def main():
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--since", type=duration, default="24h", help="e.g. 6h, 30m, 7d (default 24h)")
    parser.add_argument("--json", action="store_true", help="compact JSON")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--brief", action="store_true",
                      help="summarize traces on stdin or read the active trace ring and optional local history with --state-dir")
    mode.add_argument("--live", action="store_true", help="probe each affected model once, silently")
    mode.add_argument("--self-test", action="store_true", help="run offline synthetic checks")
    mode.add_argument("--household", action="store_true",
                      help="read local traces and history in memory, emit aggregate signals only")
    parser.add_argument("--until", help="end of --household or --brief window, ISO 8601 with UTC offset")
    parser.add_argument("--quackctl", metavar="PATH")
    parser.add_argument("--state-dir", metavar="DIR", help="local state directory for --brief, --household or --live")
    parser.add_argument("--dialogue-fixtures", metavar="DIR",
                        help="replace Grok/GPT smoke probes with one affected synthetic scene each")
    args = parser.parse_args()
    if args.until and not (args.household or args.brief):
        parser.error("--until requires --household or --brief")
    if args.brief:
        if args.quackctl or args.dialogue_fixtures:
            parser.error("--brief is offline and cannot run probes")
        try:
            now = datetime.fromisoformat(args.until.replace("Z", "+00:00")) if args.until else datetime.now(timezone.utc)
            history = None
            if args.state_dir:
                root = Path(args.state_dir)
                raw = (root / "voice-traces.jsonl").read_text(encoding="utf8")
                if (root / "conversations.json").is_file():
                    history = json.loads((root / "conversations.json").read_bytes(), object_pairs_hook=unique_object)
                if not raw.strip():
                    raw = "[]"
            else:
                raw = read_input()
            if now.utcoffset() is None or history is not None and not isinstance(history, list):
                raise ValueError
            result = summarize(raw, args.since, now, history, brief=True)
        except (ValueError, TypeError, AttributeError, KeyError, OverflowError, OSError, RecursionError):
            print('{"error":"invalid_trace_input"}' if args.json else "Missing or invalid trace input.")
            return 2
        print(json.dumps(result, sort_keys=True) if args.json else format_brief(result))
        return int(result["status"] != "observed")
    if args.household:
        if not args.state_dir or args.quackctl or args.dialogue_fixtures:
            parser.error("--household requires only --state-dir for local input")
        try:
            now = datetime.fromisoformat(args.until.replace("Z", "+00:00")) if args.until else datetime.now(timezone.utc)
            root = Path(args.state_dir)
            raw = (root / "voice-traces.jsonl").read_text(encoding="utf8")
            history = json.loads((root / "conversations.json").read_bytes(), object_pairs_hook=unique_object)
            result = household_report(raw, history, args.since, now)
        except (ValueError, TypeError, AttributeError, KeyError, OverflowError, OSError, RecursionError):
            print('{"status":"blocked","error":"invalid_household_input"}')
            return 2
        print(json.dumps(result, indent=None if args.json else 2, sort_keys=True))
        return int(result["status"] != "clear")
    if args.live:
        if not args.quackctl or not args.state_dir:
            parser.error("--live requires --quackctl PATH and --state-dir DIR")
    elif args.quackctl is not None or args.state_dir is not None or args.dialogue_fixtures is not None:
        parser.error("--quackctl, --state-dir and --dialogue-fixtures require --live")
    if args.self_test:
        return self_test()
    try:
        report = summarize(read_input(), args.since, datetime.now(timezone.utc))
    except (ValueError, TypeError, AttributeError, KeyError, OverflowError, OSError, RecursionError):
        print('{"error":"invalid_input"}')
        return 2
    code = run_live(report, args.quackctl, args.state_dir, os.environ, args.dialogue_fixtures) if args.live else 0
    print(json.dumps(report, indent=None if args.json else 2, sort_keys=True))
    return code


if __name__ == "__main__":
    sys.exit(main())
