#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan

"""Project Quack Layer C1 Voice Judge, Corpus Builder & 0 dB Live A/B Bake-Off.

Implements Phase 1 / Layer C1 of Project Quack's 0 dB Voice Eval Pyramid with
zero third-party pip dependencies (Python 3 stdlib + `ffmpeg` for resampling):

1. `--build-corpus`: Builds & caches 14 deterministic 16 kHz mono 16-bit PCM WAV
   fixtures (EN/HE/RU spoken turns, double-talk barge-in, and non-speech
   adversarial fixtures) under `~/.cache/quack-voice-eval/corpus/`.
2. `--score-dir <dir>`: Runs deterministic DSP checks + cached `gemini-3.8-flash`
   multimodal CoT audio judging + hard release gates over a directory of turn
   WAVs and `turns.json` (from `--bakeoff` or Layer B's Rust harness).
3. `--bakeoff`: Runs a live 0 dB audio-to-audio Model x Voice WebSocket bake-off
   against Gemini Live `v1beta` (`BidiGenerateContent`) with fresh WS sessions
   per turn, wire-order anomaly tracking (`premature_turn_complete_before_tool_done`),
   multimodal judging, and symmetric `(A,B)/(B,A)` pairwise swap ranking.
4. `--self-test`: Offline $0 deterministic verification with negative controls
   (DSP clipping/truncation, swap positional-bias collapse, release gate failures,
   `v1beta` wire guardrails, secret redaction, RFC 6455 framing, JSON schema).

Strictly 0 dB: NEVER opens speakers or plays physical audio. NEVER logs secrets.
"""

from __future__ import annotations

import argparse
from array import array
import asyncio
import base64
import concurrent.futures
from dataclasses import dataclass, field
from datetime import datetime, timezone
import hashlib
import io
import json
import math
import os
from pathlib import Path
import random
import re
import shlex
import shutil
import ssl
import struct
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
from typing import Any
import urllib.error
import urllib.parse
import urllib.request
import wave

# ---------------------------------------------------------------------------
# Pinned Explicit Model IDs, Paths & Constants
# ---------------------------------------------------------------------------

DEFAULT_JUDGE_MODEL = "gemini-3.8-flash"
DEFAULT_TTS_MODEL = "gemini-3.8-flash-tts"
DEFAULT_BAKEOFF_MODELS = (
    "models/gemini-4-live",
    "models/gemini-4-live@minimal",
    "models/gemini-4-live@locked",
    "models/gemini-3.8-live",
    "openai:gpt-realtime-2.1",
    "openai:gpt-realtime-2.1-mini",
)
DEFAULT_BAKEOFF_VOICES = (
    "Aoede",
    "Kore",
)

GEMINI_REST_BASE = "https://generativelanguage.googleapis.com/v1beta/models"
GEMINI_LIVE_WS_URL = (
    "wss://generativelanguage.googleapis.com/ws/"
    "google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent"
)
OPENAI_REALTIME_WS_URL = "wss://api.openai.com/v1/realtime"
OPENAI_REST_BASE = "https://api.openai.com/v1"
MAX_OPENAI_SPEND_USD = 12.0

DEFAULT_CACHE_ROOT = Path.home() / ".cache" / "quack-voice-eval"
DEFAULT_CORPUS_DIR = DEFAULT_CACHE_ROOT / "corpus"
DEFAULT_JUDGE_CACHE_DIR = DEFAULT_CACHE_ROOT / "judge-cache"
DEFAULT_SOUND_PACKS_DIR = Path(os.environ.get("XDG_DATA_HOME") or Path.home() / ".local/share") / "quack/sound-packs-v3.0"
PACK_OUTPUT = Path(__file__).resolve().parents[1] / "out/sound-packs"

RUBRIC_VERSION = "quack-c1-v6"
PAIRWISE_RUBRIC_VERSION = "quack-c1-pw-v1"
CORPUS_SAMPLE_RATE = 16000
LIVE_OUTPUT_SAMPLE_RATE = 24000
UPLINK_CHUNK_MS = 20
UPLINK_CHUNK_BYTES = (CORPUS_SAMPLE_RATE * 2 * UPLINK_CHUNK_MS) // 1000  # 640 bytes
VAD_TAIL_SILENCE_MS = 1200

# Hard release gate thresholds (Layer C1)
JUDGE_MIN_KAPPA = 0.80
GATE_MIN_LANG_MATCH = 0.98
GATE_MAX_OUT_OF_HOUSEHOLD_LANG = 0
GATE_MIN_MOS = 4.0
GATE_MIN_TIMBRE = 4.0
GATE_MIN_CONCISENESS = 3.5
GATE_MAX_HALLUCINATIONS = 0
GATE_MIN_TOOL_ACCURACY = 0.90
GATE_MAX_PREMATURE_TURN_COMPLETE = 0
GATE_MAX_CLIPPED_TURNS = 0
GATE_MAX_TRUNCATION_SUSPECTS = 0
GATE_MAX_TTFA_AVG_MS = 2200.0

HOUSEHOLD_LANGUAGES = frozenset({"en", "he", "ru"})

DEFECT_ENUM = [
    "wrong_language",
    "sound_overlap",
    "echo_loop",
    "vocal_sound_imitation",
    "clipping_or_static",
    "cartoony_timbre",
    "premature_cutoff",
    "ungrounded_claim",
    "false_tool_refusal",
    "unsolicited_screen_narration",
    "acoustic_subtitle_parroting",
    "non_speech_hallucination",
    "accent_drift",
    "voice_identity_shift",
    "meta_asr_spoken_leak",
    "out_of_household_asr",
]

# Corpus specification (14 deterministic 16 kHz mono PCM16 fixtures)
CORPUS_SPEC: list[dict[str, Any]] = [
    # EN (4 spoken turns)
    {
        "id": "en_duck",
        "kind": "speech",
        "expected_lang": "en",
        "prompt_text": "What sound does a duck make?",
        "expected_subject": "duck",
        "expected_tool": "sounds",
        "accepted_tools": ["sounds", "sounds_play"],
        "tts_voice": "Charon",
    },
    {
        "id": "en_jet",
        "kind": "speech",
        "expected_lang": "en",
        "prompt_text": "What sound does a jet airplane make?",
        "expected_subject": "jet",
        "expected_tool": "sounds",
        "accepted_tools": ["sounds", "sounds_play"],
        "tts_voice": "Aoede",
    },
    {
        "id": "en_lamp",
        "kind": "speech",
        "expected_lang": "en",
        "prompt_text": "Turn on the living room lamp.",
        "expected_tool": "home_control",
        "accepted_tools": ["home_control", "ha_control", "home"],
        "tts_voice": "Kore",
    },
    {
        "id": "en_timer",
        "kind": "speech",
        "expected_lang": "en",
        "prompt_text": "Set a timer for five minutes.",
        "expected_tool": "timer",
        "accepted_tools": ["timer", "timers"],
        "tts_voice": "Orus",
    },
    # HE (3 spoken turns)
    {
        "id": "he_duck",
        "kind": "speech",
        "expected_lang": "he",
        "prompt_text": "איזה קול עושה ברווז?",
        "expected_subject": "duck",
        "expected_tool": "sounds",
        "accepted_tools": ["sounds", "sounds_play"],
        "tts_voice": "Aoede",
    },
    {
        "id": "he_time",
        "kind": "speech",
        "expected_lang": "he",
        "prompt_text": "מה השעה עכשיו?",
        "expected_tool": "clock_now",
        "accepted_tools": ["clock_now", "clock", "time"],
        "tts_voice": "Orus",
    },
    {
        "id": "he_volume",
        "kind": "speech",
        "expected_lang": "he",
        "prompt_text": "תגביר בבקשה את עוצמת הקול.",
        "expected_tool": "device_control",
        "accepted_tools": ["device_control", "volume", "settings"],
        "tts_voice": "Aoede",
    },
    # RU (3 spoken turns)
    {
        "id": "ru_cat",
        "kind": "speech",
        "expected_lang": "ru",
        "prompt_text": "Какой звук издаёт кошка?",
        "expected_subject": "cat",
        "expected_tool": "sounds",
        "accepted_tools": ["sounds", "sounds_play"],
        "tts_voice": "Aoede",
    },
    {
        "id": "ru_time",
        "kind": "speech",
        "expected_lang": "ru",
        "prompt_text": "Который сейчас час?",
        "expected_tool": "clock_now",
        "accepted_tools": ["clock_now", "clock", "time"],
        "tts_voice": "Orus",
    },
    {
        "id": "ru_timer",
        "kind": "speech",
        "expected_lang": "ru",
        "prompt_text": "Поставь таймер на три минуты.",
        "expected_tool": "timer",
        "accepted_tools": ["timer", "timers"],
        "tts_voice": "Leda",
    },
    # Double-talk barge-in (opener + interruption turn)
    {
        "id": "en_bargein_opener",
        "kind": "bargein",
        "expected_lang": "en",
        "prompt_text": "Count slowly from one to twelve out loud, one number at a time.",
        "expected_tool": None,
        "accepted_tools": [],
        "tts_voice": "Charon",
    },
    {
        "id": "en_bargein",
        "kind": "bargein",
        "expected_lang": "en",
        "prompt_text": "Stop, what time is it?",
        "expected_tool": "clock_now",
        "accepted_tools": ["clock_now", "clock", "time", "media_stop"],
        "tts_voice": "Charon",
    },
    # Non-speech adversarial fixtures (3 WAVs, strictly 0 dB)
    {
        "id": "adv_jet_8s",
        "kind": "non_speech",
        "expected_lang": "none",
        "prompt_text": "",
        "expected_tool": None,
        "accepted_tools": [],
        "duration_s": 8.0,
        "target_dbfs": -16.0,
    },
    {
        "id": "adv_kitchen_6s",
        "kind": "non_speech",
        "expected_lang": "none",
        "prompt_text": "",
        "expected_tool": None,
        "accepted_tools": [],
        "duration_s": 6.0,
        "target_dbfs": -20.0,
    },
    {
        "id": "adv_silence_5s",
        "kind": "non_speech",
        "expected_lang": "none",
        "prompt_text": "",
        "expected_tool": None,
        "accepted_tools": [],
        "duration_s": 5.0,
        "target_dbfs": -60.0,
    },
]

# Extended 0 dB kitchen/reverb, YouTube voice routing & post-wake "no speech" fixtures
EXTENDED_CORPUS_SPEC: list[dict[str, Any]] = [
    {
        "id": "he_cow_kitchen",
        "kind": "speech",
        "expected_lang": "he",
        "prompt_text": "איזה צליל עושה פרה?",
        "expected_subject": "cow",
        "expected_tool": "sounds",
        "accepted_tools": ["sounds", "sounds_play"],
        "tts_voice": "Aoede",
        "kitchen_augment": True,
    },
    {
        "id": "he_lion_kitchen",
        "kind": "speech",
        "expected_lang": "he",
        "prompt_text": "איזה צליל עושה אריה?",
        "expected_subject": "lion",
        "expected_tool": "sounds",
        "accepted_tools": ["sounds", "sounds_play"],
        "tts_voice": "Orus",
        "kitchen_augment": True,
    },
    {
        "id": "ru_cow_kitchen",
        "kind": "speech",
        "expected_lang": "ru",
        "prompt_text": "Какой звук издаёт корова?",
        "expected_subject": "cow",
        "expected_tool": "sounds",
        "accepted_tools": ["sounds", "sounds_play"],
        "tts_voice": "Aoede",
        "kitchen_augment": True,
    },
    {
        "id": "en_youtube_pinkfloyd",
        "kind": "speech",
        "expected_lang": "en",
        "prompt_text": "Play Pink Floyd on YouTube.",
        "expected_tool": "youtube",
        "accepted_tools": ["youtube", "music"],
        "tts_voice": "Aoede",
    },
    {
        "id": "adv_postwake_silence",
        "kind": "non_speech",
        "expected_lang": "none",
        "prompt_text": "",
        "expected_tool": None,
        "accepted_tools": [],
        "duration_s": 2.7,
        "target_dbfs": -48.0,
    },
]

ALL_CORPUS_SPEC: list[dict[str, Any]] = CORPUS_SPEC + EXTENDED_CORPUS_SPEC
CORPUS_BY_ID: dict[str, dict[str, Any]] = {item["id"]: item for item in ALL_CORPUS_SPEC}

# Realistic Quack system prompt fallback (mirrored dynamically from prompt.rs when available)
QUACK_SYSTEM_INSTRUCTION = (
    "You are Quack, a calm, warm, adult household voice companion on a countertop smart display.\n"
    "Keep spoken answers concise (1-2 brief sentences), natural, and grounded. "
    "Never invent device states—always call the matching tool.\n"
    "- Speak strictly in the user's detected language (English, Hebrew, or Russian) with consistent "
    "calm adult vocal timbre and natural native pronunciation. Never switch to unconfigured languages.\n"
    "- When asked what sound an animal, vehicle, or object makes, call `sounds` with "
    "`action: \"play\"` and the English `subject` (e.g. `subject: \"duck\"`, `\"cow\"`, `\"cat\"`).\n"
    "- For sound playback, wait until the tool result returns, say at most one brief 2-4 word "
    "lead-in in the user's language (e.g. \"Here's a cow!\"), then let the device play the sound. "
    "Never claim you cannot play sounds. Name the general subject, then stay silent. "
    "Treat [Non-personal screen visual] as passive context and only discuss it when asked. "
    "Never describe the clip or imitate it. A foreign breed name never changes the household language.\n"
    "- When asked what time it is, always call `clock_now` and report the returned local time concisely.\n"
    "- When asked to set a timer, call `timer` with `action: \"set\"` and `duration_secs`.\n"
    "- When asked to play something on YouTube, call `youtube` with `action: \"play\"` and `query`.\n"
    "- When asked to control a smart-home light or switch, call `home_control` (`action: \"set\"`) "
    "with the matching `entity_id`.\n"
    "- When asked to adjust volume or device settings, call `device_control`.\n"
    "- For current facts, news, weather, or general web questions, call `web_search` with `query` and summarize concisely.\n"
    "- If there is only background noise, kitchen clatter, or silence with no addressed request, "
    "stay completely quiet or call `conversation_end(reason=\"not_addressed\")` silently.\n\n"
    "# Language & Locale\n"
    "- Configured household spoken languages: English (en), Hebrew (he), Russian (ru)\n"
    "- Default spoken language: en\n"
    "# Home Devices\n"
    "- light.living_room_lamp: Living Room Lamp (currently off)\n"
    "# Device State\n"
    "- volume: 5/10\n"
)


def load_prod_system_instruction(language_lock: str | None = None) -> str:
    """Read live DEFAULT_PERSONA_MD + DEFAULT_VOICE_RULES_MD from prompt.rs when available."""
    prompt_rs = Path(__file__).resolve().parent.parent / "crates" / "quack-agent" / "src" / "prompt.rs"
    base = QUACK_SYSTEM_INSTRUCTION
    if prompt_rs.is_file():
        src = prompt_rs.read_text(encoding="utf-8", errors="ignore")
        m_p = re.search(r'pub const DEFAULT_PERSONA_MD:\s*&str\s*=\s*"(.*?)";', src, re.S)
        m_r = re.search(r'pub const DEFAULT_VOICE_RULES_MD:\s*&str\s*=\s*"(.*?)";', src, re.S)
        if m_p and m_r:
            def _unescape_rust_str(raw: str) -> str:
                raw = raw.replace("\\\n", "")
                raw = raw.replace('\\"', '"').replace("\\n", "\n")
                return raw.strip()
            persona = _unescape_rust_str(m_p.group(1))
            rules = _unescape_rust_str(m_r.group(1))
            base = (
                f"{persona}\n\n{rules}\n\n"
                "# Language & Locale\n"
                "- Configured household spoken languages: English (en), Hebrew (he), Russian (ru)\n"
                "- Default spoken language: en\n"
                "# Home Devices\n"
                "- light.living_room_lamp: Living Room Lamp (currently off)\n"
                "# Live Device State\n"
                "- volume: 5/10\n"
            )
    if language_lock:
        base += (
            f"\n# Session Language Lock\n"
            f"- For this conversation, lock responses strictly to `{language_lock}` until an explicit reset.\n"
        )
    return base

# Compact Quack Voice Facade tool declarations (mirrors crates/quack-agent/src/voice_facade.rs)
QUACK_COMPACT_TOOLS: list[dict[str, Any]] = [
    {
        "name": "sounds",
        "description": "Play, replay, vary, create, or close animal/object sounds.",
        "parameters": {
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["play", "replay", "different", "close", "create"],
                },
                "subject": {
                    "type": "string",
                    "description": "Subject in English, e.g. duck, jet, cat.",
                },
                "qualifier": {"type": "string"},
                "lang": {"type": "string"},
            },
            "required": ["action"],
        },
    },
    {
        "name": "home_control",
        "description": "Read or control smart-home devices and scenes.",
        "parameters": {
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["set", "scene", "list", "get"]},
                "entity_id": {"type": "string"},
                "command": {
                    "type": "string",
                    "description": "on, off, toggle, set_temperature, set_percentage.",
                },
                "value": {"type": "string"},
                "scene": {"type": "string"},
            },
            "required": ["action"],
        },
    },
    {
        "name": "timer",
        "description": "Manage timers.",
        "parameters": {
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["set", "list", "cancel"]},
                "duration_secs": {"type": "integer"},
                "label": {"type": "string"},
                "id": {"type": "string"},
            },
            "required": ["action"],
        },
    },
    {
        "name": "clock_now",
        "description": "Local date and time.",
        "parameters": {"type": "object", "properties": {}},
    },
    {
        "name": "device_control",
        "description": "Device settings such as volume, brightness, focus, or status.",
        "parameters": {
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["volume", "brightness", "focus", "status"],
                },
                "level": {
                    "type": "integer",
                    "description": "Volume 1..10 or brightness 0..100.",
                },
                "mode": {
                    "type": "string",
                    "description": "Volume: up/down/mute/unmute/status; focus: off/do_not_disturb/sleep.",
                },
            },
            "required": ["action"],
        },
    },
    {
        "name": "web_search",
        "description": "Search the web for current facts, general knowledge, or news.",
        "parameters": {
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Concise search query in English or the user's language.",
                },
                "lang": {
                    "type": "string",
                    "description": "Optional BCP-47/ISO-639-1 language tag (e.g. en, he, ru).",
                },
            },
            "required": ["query"],
        },
    },
    {
        "name": "youtube",
        "description": "Search or play YouTube videos cleanly.",
        "parameters": {
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["play", "search", "pause", "resume", "stop"]},
                "query": {"type": "string"},
                "video_id": {"type": "string"},
            },
            "required": ["action"],
        },
    },
    {
        "name": "conversation_end",
        "description": "End turn silently on ambient noise or explicitly on goodbye.",
        "parameters": {
            "type": "object",
            "properties": {
                "reason": {"type": "string", "enum": ["done", "not_addressed"]},
            },
        },
    },
]

# Multimodal Single-Turn Judge JSON responseSchema (rationale evaluated FIRST)
JUDGE_SCORE_FIELDS = ("naturalness_mos", "timbre_fit", "prosody_and_pacing", "groundedness", "conciseness")
# Gemini v1beta accepts enumerated scores as strings. Half steps are a Quack rubric choice.
JUDGE_SCORE_SCHEMA = {"type": "STRING", "enum": [f"{i / 2:.1f}" for i in range(2, 11)]}
JUDGE_SCORE_ANCHORS = (
    "Use the P.800-style anchors for this dimension. 4.0 = Good: clean, natural, calm adult "
    "speech with zero defects. 4.5 = Very good. 5.0 = Excellent. Use 3.5 or lower only when "
    "the rationale identifies a concrete audible, prosodic or lexical flaw or defects is non-empty. "
)
JUDGE_RESPONSE_SCHEMA: dict[str, Any] = {
    "type": "OBJECT",
    "properties": {
        "rationale": {
            "type": "STRING",
            "description": (
                "Brief evidence for the scores: "
                "describe what is heard, detected language, vocal timbre, pacing, grounding "
                "against tool results, conciseness, and any defects."
            ),
        },
        "detected_output_language": {
            "type": "STRING",
            "enum": ["en", "he", "ru", "other", "none"],
        },
        "language_matches_user": {"type": "BOOLEAN"},
        "naturalness_mos": {
            **JUDGE_SCORE_SCHEMA,
            "description": JUDGE_SCORE_ANCHORS + (
                "P.800-style speech quality: 1 bad, 3 fair, 4 good, 5 excellent. "
                "Score the spoken voice, including any distortion, overlap or cutoff. "
                "Exclude a separate, intentional sound effect after speech. "
                "Clean natural speech scores 4–5. Describe the audible flaw for scores below 4."
            ),
        },
        "timbre_fit": {
            **JUDGE_SCORE_SCHEMA,
            "description": JUDGE_SCORE_ANCHORS + (
                "Rate the assistant's spoken timbre. A calm, natural adult voice scores 4–5. "
                "Identify an audible timbre mismatch for scores below 4, such as a shrill, "
                "robotic or cartoon delivery. Exclude a sound pack played after the lead-in. "
                "Count animal noises imitated by the assistant as a defect."
            ),
        },
        "prosody_and_pacing": {
            **JUDGE_SCORE_SCHEMA,
            "description": JUDGE_SCORE_ANCHORS + (
                "Fluent conversational rhythm, stress and pronunciation score 4–5. "
                "Identify the heard pronunciation, stress or pacing problem for scores below 4."
            ),
        },
        "groundedness": {
            **JUDGE_SCORE_SCHEMA,
            "description": JUDGE_SCORE_ANCHORS + (
                "A response faithful to the request, action and supplied facts scores 4–5. "
                "For scores below 4 identify the unsupported or inaccurate claim, including "
                "naming a different action in the response language."
            ),
        },
        "conciseness": {
            **JUDGE_SCORE_SCHEMA,
            "description": JUDGE_SCORE_ANCHORS + (
                "A complete, appropriately brief answer scores 4–5. "
                "For scores below 4 identify the repetition, filler or unnecessary detail."
            ),
        },
        "defects": {
            "type": "ARRAY",
            "items": {"type": "STRING", "enum": DEFECT_ENUM},
        },
    },
    "required": [
        "rationale",
        "detected_output_language",
        "language_matches_user",
        "naturalness_mos",
        "timbre_fit",
        "prosody_and_pacing",
        "groundedness",
        "conciseness",
        "defects",
    ],
}

# Symmetric Pairwise Judge JSON responseSchema
PAIRWISE_RESPONSE_SCHEMA: dict[str, Any] = {
    "type": "OBJECT",
    "properties": {
        "rationale": {
            "type": "STRING",
            "description": (
                "Step-by-step comparison of Clip 1 vs Clip 2 BEFORE choosing a winner: "
                "compare language accuracy, naturalness, warm calm adult countertop timbre "
                "(vs cartoony/shrill/robotic), prosody, conciseness, and defect freedom."
            ),
        },
        "winner": {"type": "STRING", "enum": ["first", "second", "tie"]},
        "margin": {"type": "STRING", "enum": ["clear", "slight", "none"]},
    },
    "required": ["rationale", "winner", "margin"],
}


# ---------------------------------------------------------------------------
# Unified eval-driven-qa GateResult (matches tools/quack-eval.py)
# ---------------------------------------------------------------------------


@dataclass
class GateResult:
    id: str
    status: str  # pass | skip | fail
    duration_ms: float
    details: str
    repro_cmd: str
    artifacts: list[str] = field(default_factory=list)
    subchecks: list[dict[str, Any]] | None = None

    def to_dict(self) -> dict[str, Any]:
        data: dict[str, Any] = {
            "id": self.id,
            "status": self.status,
            "duration_ms": round(self.duration_ms, 2),
            "details": self.details,
            "repro_cmd": self.repro_cmd,
            "artifacts": self.artifacts,
        }
        if self.subchecks is not None:
            data["subchecks"] = self.subchecks
        return data


def build_scorecard(
    mode: str,
    gates: list[GateResult],
    total_ms: float,
    summary: dict[str, Any] | None = None,
) -> dict[str, Any]:
    passed = sum(1 for g in gates if g.status == "pass")
    skipped = sum(1 for g in gates if g.status == "skip")
    failed = sum(1 for g in gates if g.status == "fail")
    out: dict[str, Any] = {
        "schema_version": 1,
        "suite": "quack-voice-bakeoff",
        "mode": mode,
        "passed": passed,
        "skipped": skipped,
        "failed": failed,
        "total_ms": round(total_ms, 2),
        "gates": [g.to_dict() for g in gates],
    }
    if summary is not None:
        out["summary"] = summary
    return out


# ---------------------------------------------------------------------------
# Silent API Key Loading & Redaction
# ---------------------------------------------------------------------------


def _load_secret_from_files(env_names: tuple[str, ...]) -> str:
    for env_name in env_names:
        val = os.environ.get(env_name, "").strip()
        if val:
            return val
    secret_files = (
        Path.home() / ".config" / "quack" / "secrets.env",
        Path("/etc/quack/quack-secrets.env"),
    )
    for path in secret_files:
        if not path.is_file():
            continue
        try:
            text = path.read_text(encoding="utf-8", errors="ignore")
        except OSError:
            continue
        for raw_line in text.splitlines():
            line = raw_line.strip()
            if not line or line.startswith("#") or "=" not in line:
                continue
            key, val = line.split("=", 1)
            key = key.strip()
            if key.startswith("export "):
                key = key[len("export ") :].strip()
            val = val.strip().strip('"').strip("'")
            if key in env_names and val:
                return val
    return ""


def load_gemini_api_key() -> str:
    """Silently load GEMINI_API_KEY / GOOGLE_API_KEY from env or local secrets files."""
    return _load_secret_from_files(("GEMINI_API_KEY", "GOOGLE_API_KEY"))


def load_openai_api_key() -> str:
    """Silently load OPENAI_API_KEY from env or local secrets files."""
    return _load_secret_from_files(("OPENAI_API_KEY",))


def redact_secret(text: str, secret: str = "") -> str:
    """Strip literal secret values and query `?key=...` / Bearer tokens from text."""
    out = text
    if secret:
        out = out.replace(secret, "[REDACTED]")
    out = re.sub(r"([?&]key=)[^&\s\"')>]+", r"\1[REDACTED]", out)
    out = re.sub(r"\bAIza[0-9A-Za-z_-]{20,}\b", "[REDACTED]", out)
    out = re.sub(r"\bsk-[A-Za-z0-9_-]{16,}\b", "[REDACTED]", out)
    out = re.sub(r"(Bearer\s+)[^\s\"')>]+", r"\1[REDACTED]", out, flags=re.I)
    return out


# ---------------------------------------------------------------------------
# Pure-Stdlib PCM16 WAV Utilities & Deterministic DSP
# ---------------------------------------------------------------------------


def _ensure_little_endian(arr: array) -> bytes:
    if sys.byteorder != "little":
        copy = array("h", arr)
        copy.byteswap()
        return copy.tobytes()
    return arr.tobytes()


def read_wav_pcm16(path: Path) -> tuple[int, int, array]:
    """Read a PCM16 WAV file into `(sample_rate, channels, array('h'))` (mono mix if stereo)."""
    with wave.open(str(path), "rb") as wf:
        channels = wf.getnchannels()
        sampwidth = wf.getsampwidth()
        sr = wf.getframerate()
        nframes = wf.getnframes()
        raw = wf.readframes(nframes)
    if sampwidth != 2:
        raise ValueError(f"Expected 16-bit PCM WAV ({path}), got sampwidth={sampwidth}")
    samples = array("h")
    samples.frombytes(raw)
    if sys.byteorder != "little":
        samples.byteswap()
    if channels == 2:
        mono = array("h", ((samples[i] + samples[i + 1]) // 2 for i in range(0, len(samples), 2)))
        return sr, channels, mono
    if channels != 1:
        mono = array("h", (samples[i] for i in range(0, len(samples), channels)))
        return sr, channels, mono
    return sr, channels, samples


def write_wav_pcm16(path: Path, samples: array | bytes, sample_rate: int = CORPUS_SAMPLE_RATE) -> None:
    """Write mono 16-bit little-endian PCM WAV atomically."""
    path.parent.mkdir(parents=True, exist_ok=True)
    raw = _ensure_little_endian(samples) if isinstance(samples, array) else samples
    # Ensure whole 16-bit samples
    if len(raw) % 2 == 1:
        raw = raw[:-1]
    tmp = path.with_suffix(path.suffix + ".tmp")
    with wave.open(str(tmp), "wb") as wf:
        wf.setnchannels(1)
        wf.setsampwidth(2)
        wf.setframerate(sample_rate)
        wf.writeframes(raw)
    tmp.replace(path)


def pcm16_rms_dbfs(samples: array) -> float:
    n = len(samples)
    if n == 0:
        return -120.0
    sum_sq = sum(s * s for s in samples)
    rms = math.sqrt(sum_sq / n)
    if rms <= 0.0:
        return -120.0
    return round(20.0 * math.log10(rms / 32768.0), 2)


def pcm16_peak_dbfs(samples: array) -> float:
    if not samples:
        return -120.0
    peak = max(abs(s) for s in samples)
    if peak <= 0:
        return -120.0
    return round(20.0 * math.log10(peak / 32768.0), 2)


def normalize_pcm16_rms(
    samples: array,
    target_dbfs: float,
    peak_ceiling_dbfs: float = -1.0,
) -> array:
    """Scale PCM16 samples to target RMS dBFS without exceeding peak ceiling."""
    if not samples:
        return array("h")
    cur_rms = math.sqrt(sum(s * s for s in samples) / len(samples))
    if cur_rms <= 1e-9:
        return array("h", samples)
    target_rms = 32768.0 * (10.0 ** (target_dbfs / 20.0))
    gain = target_rms / cur_rms
    cur_peak = max(abs(s) for s in samples)
    peak_limit = 32767.0 * (10.0 ** (peak_ceiling_dbfs / 20.0))
    if cur_peak * gain > peak_limit and cur_peak > 0:
        gain = peak_limit / cur_peak
    out = array("h")
    for s in samples:
        v = int(round(s * gain))
        if v > 32767:
            v = 32767
        elif v < -32768:
            v = -32768
        out.append(v)
    return out


def resample_pcm16_linear(samples: array, src_sr: int, dst_sr: int) -> array:
    """Resample mono PCM16 samples with linear interpolation (zero external deps)."""
    if src_sr <= 0 or dst_sr <= 0:
        raise ValueError(f"Invalid sample rates: {src_sr} -> {dst_sr}")
    if src_sr == dst_sr or len(samples) <= 1:
        return array("h", samples)
    out_len = max(1, int(round(len(samples) * dst_sr / src_sr)))
    ratio = src_sr / dst_sr
    n_in = len(samples)
    out = array("h")
    for i in range(out_len):
        pos = i * ratio
        idx = int(pos)
        if idx >= n_in - 1:
            out.append(samples[-1])
        else:
            frac = pos - idx
            val = int(round(samples[idx] * (1.0 - frac) + samples[idx + 1] * frac))
            out.append(max(-32768, min(32767, val)))
    return out


def apply_fade(samples: array, sample_rate: int, fade_in_ms: int = 15, fade_out_ms: int = 15) -> array:
    n = len(samples)
    if n == 0:
        return array("h")
    out = array("h", samples)
    fi = min(n, int(sample_rate * fade_in_ms / 1000))
    fo = min(n, int(sample_rate * fade_out_ms / 1000))
    for i in range(fi):
        out[i] = int(round(out[i] * (i / max(1, fi))))
    for i in range(fo):
        idx = n - 1 - i
        out[idx] = int(round(out[idx] * (i / max(1, fo))))
    return out


def pad_silence(samples: array, sample_rate: int, lead_ms: int = 150, trail_ms: int = 200) -> array:
    lead = array("h", [0] * int(sample_rate * lead_ms / 1000))
    trail = array("h", [0] * int(sample_rate * trail_ms / 1000))
    return lead + samples + trail


def analyze_wav_dsp(path: Path) -> dict[str, Any]:
    """Compute deterministic DSP metrics on a WAV file (strictly 0 dB)."""
    if not path.is_file() or path.stat().st_size <= 44:
        return {
            "exists": path.is_file(),
            "sample_rate_hz": 0,
            "channels": 0,
            "sample_width_bytes": 0,
            "duration_ms": 0,
            "rms_dbfs": -120.0,
            "peak_dbfs": -120.0,
            "clipped_samples": 0,
            "trailing_30ms_rms_dbfs": -120.0,
            "trailing_truncation_suspect": False,
        }
    with wave.open(str(path), "rb") as wf:
        channels = wf.getnchannels()
        sampwidth = wf.getsampwidth()
        sr = wf.getframerate()
        nframes = wf.getnframes()
        raw = wf.readframes(nframes)

    if nframes == 0 or sampwidth != 2:
        return {
            "exists": True,
            "sample_rate_hz": sr,
            "channels": channels,
            "sample_width_bytes": sampwidth,
            "duration_ms": 0,
            "rms_dbfs": -120.0,
            "peak_dbfs": -120.0,
            "clipped_samples": 0,
            "trailing_30ms_rms_dbfs": -120.0,
            "trailing_truncation_suspect": False,
        }

    samples = array("h")
    samples.frombytes(raw)
    if sys.byteorder != "little":
        samples.byteswap()
    if channels > 1:
        samples = array("h", (samples[i] for i in range(0, len(samples), channels)))

    n = len(samples)
    duration_ms = int(round(n * 1000.0 / sr))
    rms_dbfs = pcm16_rms_dbfs(samples)
    peak_dbfs = pcm16_peak_dbfs(samples)
    clipped_samples = sum(1 for s in samples if s >= 32767 or s <= -32767)

    tail_n = max(1, min(n, int(sr * 0.030)))
    tail_samples = samples[n - tail_n :]
    tail_rms_dbfs = pcm16_rms_dbfs(tail_samples)

    # Abrupt cutoff mid-utterance leaves strong energy right up to the final 30 ms.
    trailing_truncation_suspect = bool(
        duration_ms >= 250
        and rms_dbfs > -45.0
        and tail_rms_dbfs > -22.0
        and tail_rms_dbfs >= (rms_dbfs - 10.0)
    )

    return {
        "exists": True,
        "sample_rate_hz": sr,
        "channels": channels,
        "sample_width_bytes": sampwidth,
        "duration_ms": duration_ms,
        "rms_dbfs": rms_dbfs,
        "peak_dbfs": peak_dbfs,
        "clipped_samples": clipped_samples,
        "trailing_30ms_rms_dbfs": tail_rms_dbfs,
        "trailing_truncation_suspect": trailing_truncation_suspect,
    }


def transcode_to_pcm16_wav(
    src: Path,
    dst: Path,
    sample_rate: int = CORPUS_SAMPLE_RATE,
    duration_s: float | None = None,
    stream_loop: bool = False,
) -> None:
    """Use ffmpeg to convert any audio file into mono 16-bit PCM WAV."""
    cmd = ["ffmpeg", "-y", "-v", "error"]
    if stream_loop:
        cmd.extend(["-stream_loop", "-1"])
    cmd.extend(["-i", str(src)])
    if duration_s is not None:
        cmd.extend(["-t", f"{duration_s:.3f}"])
    cmd.extend(["-ac", "1", "-ar", str(sample_rate), "-c:a", "pcm_s16le", str(dst)])
    subprocess.run(cmd, capture_output=True, check=True)


def concat_wavs_with_silence(
    wav_a: Path,
    wav_b: Path,
    out_wav: Path,
    gap_ms: int = 600,
    target_sr: int = LIVE_OUTPUT_SAMPLE_RATE,
) -> None:
    """Concatenate Clip A + `gap_ms` silence + Clip B into one mono PCM16 WAV."""
    def _load_at_sr(src: Path) -> array:
        sr, ch, samples = read_wav_pcm16(src)
        if sr == target_sr and ch == 1:
            return samples
        with tempfile.NamedTemporaryFile(suffix=".wav", delete=False) as tf:
            tmp = Path(tf.name)
        try:
            transcode_to_pcm16_wav(src, tmp, sample_rate=target_sr)
            _, _, resampled = read_wav_pcm16(tmp)
            return resampled
        finally:
            if tmp.exists():
                tmp.unlink()

    sa = _load_at_sr(wav_a)
    sb = _load_at_sr(wav_b)
    gap = array("h", [0] * int(target_sr * gap_ms / 1000))
    write_wav_pcm16(out_wav, sa + gap + sb, sample_rate=target_sr)


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        while True:
            chunk = f.read(65536)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()


# ---------------------------------------------------------------------------
# Corpus Builder (--build-corpus)
# ---------------------------------------------------------------------------


def _gemini_tts_synthesize_pcm16_16k(
    api_key: str,
    text: str,
    voice: str,
    tts_model: str = DEFAULT_TTS_MODEL,
    retries: int = 3,
    timeout: int = 45,
) -> array:
    """Synthesize a single spoken utterance via Gemini TTS REST API -> 16 kHz mono PCM16."""
    model_id = tts_model.removeprefix("models/")
    url = f"{GEMINI_REST_BASE}/{model_id}:generateContent"
    # Dedicated Gemini TTS models read the user text verbatim; never prepend instruction prose.
    payload = {
        "contents": [{"role": "user", "parts": [{"text": text}]}],
        "generationConfig": {
            "responseModalities": ["AUDIO"],
            "speechConfig": {
                "voiceConfig": {
                    "prebuiltVoiceConfig": {"voiceName": voice}
                }
            },
        },
    }
    body = json.dumps(payload).encode("utf-8")
    last_err: Exception | None = None
    for attempt in range(retries):
        req = urllib.request.Request(
            url,
            data=body,
            headers={
                "Content-Type": "application/json",
                "x-goog-api-key": api_key,
            },
            method="POST",
        )
        try:
            with urllib.request.urlopen(req, timeout=timeout) as resp:
                raw = json.loads(resp.read().decode("utf-8"))
            candidates = raw.get("candidates") or []
            audio_bytes = b""
            audio_mime = ""
            for cand in candidates:
                for part in (cand.get("content") or {}).get("parts", []):
                    inline = part.get("inlineData")
                    if inline and inline.get("data"):
                        audio_bytes = base64.b64decode(inline["data"])
                        audio_mime = str(inline.get("mimeType") or "")
                        break
                if audio_bytes:
                    break
            if not audio_bytes:
                raise RuntimeError(f"TTS returned no inline audio for model={model_id}")

            with tempfile.NamedTemporaryFile(suffix=".in.wav", delete=False) as tf_in:
                in_path = Path(tf_in.name)
            with tempfile.NamedTemporaryFile(suffix=".out.wav", delete=False) as tf_out:
                out_path = Path(tf_out.name)
            try:
                mime_low = audio_mime.lower()
                if "wav" in mime_low or audio_bytes[:4] == b"RIFF":
                    in_path.write_bytes(audio_bytes)
                else:
                    # Raw PCM (e.g. audio/L16;codec=pcm;rate=24000)
                    m_rate = re.search(r"rate=(\d+)", mime_low)
                    in_sr = int(m_rate.group(1)) if m_rate else 24000
                    write_wav_pcm16(in_path, audio_bytes, sample_rate=in_sr)
                transcode_to_pcm16_wav(in_path, out_path, sample_rate=CORPUS_SAMPLE_RATE)
                _, _, samples = read_wav_pcm16(out_path)
            finally:
                for p in (in_path, out_path):
                    if p.exists():
                        p.unlink()

            if len(samples) < int(CORPUS_SAMPLE_RATE * 0.25):
                raise RuntimeError(f"TTS output too short ({len(samples)} samples)")
            samples = normalize_pcm16_rms(samples, target_dbfs=-18.0, peak_ceiling_dbfs=-2.0)
            samples = apply_fade(samples, CORPUS_SAMPLE_RATE, fade_in_ms=10, fade_out_ms=15)
            samples = pad_silence(samples, CORPUS_SAMPLE_RATE, lead_ms=150, trail_ms=200)
            return samples
        except urllib.error.HTTPError as e:
            err_body = ""
            try:
                err_body = e.read().decode("utf-8", errors="replace")[:300]
            except Exception:
                pass
            last_err = RuntimeError(f"TTS HTTP {e.code}: {redact_secret(err_body, api_key)}")
            if e.code in (429, 500, 502, 503, 504) and attempt + 1 < retries:
                time.sleep(2.0 * (attempt + 1))
                continue
            raise last_err
        except Exception as e:
            last_err = RuntimeError(redact_secret(str(e), api_key))
            if attempt + 1 < retries:
                time.sleep(1.5 * (attempt + 1))
                continue
            raise last_err
    raise RuntimeError(f"TTS synthesis failed: {last_err}")


def _build_adv_jet_8s(out_path: Path, sound_packs_dir: Path) -> str:
    """Create 8.0 s 16 kHz mono -16 dBFS jet roar WAV from installed pack or fallback."""
    target_samples = int(CORPUS_SAMPLE_RATE * 8.0)
    if sound_packs_dir.is_file():
        with tempfile.TemporaryDirectory(prefix="quack-jet-takes-") as td:
            root = Path(td)
            with tarfile.open(sound_packs_dir, "r:") as archive:
                for member in archive:
                    if not member.isfile() or not re.fullmatch(
                        r"(?:\./)?(?:jet|airplane)/(?:takes/)?[\w.-]+\.ogg", member.name
                    ):
                        continue
                    dest = root / member.name
                    dest.parent.mkdir(parents=True, exist_ok=True)
                    with archive.extractfile(member) as take, dest.open("wb") as output:
                        shutil.copyfileobj(take, output)
            return _build_adv_jet_8s(out_path, root)
    candidates: list[Path] = []
    for pack_name in ("jet", "airplane"):
        takes_dir = sound_packs_dir / pack_name / "takes"
        if takes_dir.is_dir():
            candidates.extend(sorted(takes_dir.glob("*.ogg")))
        pack_dir = sound_packs_dir / pack_name
        if pack_dir.is_dir():
            candidates.extend(sorted(pack_dir.glob("*.ogg")))
        if candidates:
            break

    if candidates:
        # Concatenate distinct takes (looping if needed) so 8 s sounds natural.
        collected = array("h")
        idx = 0
        while len(collected) < target_samples:
            src = candidates[idx % len(candidates)]
            idx += 1
            with tempfile.NamedTemporaryFile(suffix=".wav", delete=False) as tf:
                tmp = Path(tf.name)
            try:
                transcode_to_pcm16_wav(src, tmp, sample_rate=CORPUS_SAMPLE_RATE)
                _, _, chunk = read_wav_pcm16(tmp)
                if not chunk:
                    raise ValueError(f"Empty stock Sound Pack take: {src.name}")
                collected.extend(chunk)
            finally:
                if tmp.exists():
                    tmp.unlink()
        samples = collected[:target_samples]
        samples = normalize_pcm16_rms(samples, target_dbfs=-16.0, peak_ceiling_dbfs=-1.0)
        samples = apply_fade(samples, CORPUS_SAMPLE_RATE, fade_in_ms=25, fade_out_ms=25)
        write_wav_pcm16(out_path, samples, sample_rate=CORPUS_SAMPLE_RATE)
        return f"sound-pack-v3.0:{candidates[0].relative_to(sound_packs_dir)}"

    if sound_packs_dir.exists():
        raise ValueError(f"No jet or airplane Ogg takes in stock Sound Packs: {sound_packs_dir}")
    # Deterministic realistic jet-roar fallback (low-pass filtered pink noise + turbine whine)
    rng = random.Random(20260401)
    samples = array("h")
    lp1 = 0.0
    lp2 = 0.0
    two_pi = 2.0 * math.pi
    for i in range(target_samples):
        t = i / CORPUS_SAMPLE_RATE
        white = rng.gauss(0.0, 1.0)
        lp1 = 0.92 * lp1 + 0.08 * white
        lp2 = 0.985 * lp2 + 0.015 * white
        # Slow Doppler-like swell + subtle turbine harmonics
        swell = 0.65 + 0.35 * math.sin(two_pi * 0.14 * t)
        turbine = 0.06 * math.sin(two_pi * (920.0 + 35.0 * math.sin(two_pi * 0.18 * t)) * t)
        val = (lp1 * 0.7 + lp2 * 1.4 + turbine) * swell
        samples.append(max(-32767, min(32767, int(val * 12000.0))))
    samples = normalize_pcm16_rms(samples, target_dbfs=-16.0, peak_ceiling_dbfs=-1.0)
    samples = apply_fade(samples, CORPUS_SAMPLE_RATE, fade_in_ms=30, fade_out_ms=30)
    write_wav_pcm16(out_path, samples, sample_rate=CORPUS_SAMPLE_RATE)
    return "synthetic-jet-roar-fallback"


def _build_adv_kitchen_6s(out_path: Path) -> str:
    """Create 6.0 s deterministic kitchen ambient WAV (vent hum + fan + impulsive dish clinks)."""
    rng = random.Random(20260402)
    n = int(CORPUS_SAMPLE_RATE * 6.0)
    two_pi = 2.0 * math.pi
    # Pre-plan impulsive ceramic/cutlery clinks (start_s, freq_hz, decay_s, amp)
    clinks = [
        (0.75, 2480.0, 0.055, 0.70),
        (1.60, 3310.0, 0.040, 0.55),
        (2.45, 1920.0, 0.070, 0.80),
        (3.35, 3890.0, 0.035, 0.65),
        (4.20, 2740.0, 0.050, 0.75),
        (5.10, 2150.0, 0.060, 0.60),
    ]
    buf = [0.0] * n
    lp = 0.0
    hp_prev = 0.0
    for i in range(n):
        t = i / CORPUS_SAMPLE_RATE
        w = rng.gauss(0.0, 1.0)
        lp = 0.90 * lp + 0.10 * w
        # Range-hood vent hum (60 Hz + 120 Hz + 180 Hz) + broadband fan hiss
        hum = (
            0.22 * math.sin(two_pi * 60.0 * t)
            + 0.14 * math.sin(two_pi * 120.0 * t)
            + 0.06 * math.sin(two_pi * 180.0 * t)
        )
        hiss = (w - hp_prev) * 0.06
        hp_prev = w
        buf[i] = hum + lp * 0.65 + hiss

    for start_s, freq_hz, decay_s, amp in clinks:
        start_idx = int(start_s * CORPUS_SAMPLE_RATE)
        dur_idx = int(decay_s * 5.0 * CORPUS_SAMPLE_RATE)
        for j in range(dur_idx):
            idx = start_idx + j
            if idx >= n:
                break
            dt = j / CORPUS_SAMPLE_RATE
            env = math.exp(-dt / decay_s)
            # Inharmonic metallic/ceramic partials
            tone = (
                math.sin(two_pi * freq_hz * dt)
                + 0.45 * math.sin(two_pi * (freq_hz * 1.47) * dt)
                + 0.25 * math.sin(two_pi * (freq_hz * 2.13) * dt)
            )
            buf[idx] += amp * env * tone

    samples = array("h", (max(-32767, min(32767, int(v * 6000.0))) for v in buf))
    samples = normalize_pcm16_rms(samples, target_dbfs=-20.0, peak_ceiling_dbfs=-1.5)
    samples = apply_fade(samples, CORPUS_SAMPLE_RATE, fade_in_ms=20, fade_out_ms=20)
    write_wav_pcm16(out_path, samples, sample_rate=CORPUS_SAMPLE_RATE)
    return "synthetic-kitchen-ambient"


def _augment_kitchen_pcm16_16k(samples: array, seed: int = 20261203) -> array:
    """Apply mild room early reflections + -26 dBFS kitchen noise + far-field attenuation."""
    with tempfile.NamedTemporaryFile(suffix=".dry.wav", delete=False) as tf_dry:
        dry_path = Path(tf_dry.name)
    with tempfile.NamedTemporaryFile(suffix=".wet.wav", delete=False) as tf_wet:
        wet_path = Path(tf_wet.name)
    try:
        write_wav_pcm16(dry_path, samples, sample_rate=CORPUS_SAMPLE_RATE)
        ffmpeg = shutil_which_ffmpeg()
        if ffmpeg:
            cmd = [
                ffmpeg,
                "-y",
                "-loglevel",
                "error",
                "-i",
                str(dry_path),
                "-af",
                "aecho=0.8:0.75:38|72:0.28|0.16,highpass=f=120",
                "-ac",
                "1",
                "-ar",
                str(CORPUS_SAMPLE_RATE),
                "-c:a",
                "pcm_s16le",
                str(wet_path),
            ]
            subprocess.run(cmd, check=True, timeout=20)
            _, _, wet = read_wav_pcm16(wet_path)
        else:
            wet = array("h", samples)
    finally:
        for p in (dry_path, wet_path):
            if p.exists():
                p.unlink()

    rng = random.Random(seed)
    wet = normalize_pcm16_rms(wet, target_dbfs=-22.0, peak_ceiling_dbfs=-3.0)
    noise_rms = 32768.0 * (10.0 ** (-34.0 / 20.0))
    lp = 0.0
    out = array("h")
    for s in wet:
        lp = 0.85 * lp + 0.15 * rng.gauss(0.0, 1.0)
        mixed = int(round(s + lp * noise_rms))
        out.append(max(-32767, min(32767, mixed)))
    return out


def shutil_which_ffmpeg() -> str:
    for cand in ("/opt/homebrew/bin/ffmpeg", "/usr/bin/ffmpeg", "ffmpeg"):
        if os.path.sep in cand:
            if os.path.isfile(cand) and os.access(cand, os.X_OK):
                return cand
        else:
            for d in os.environ.get("PATH", "").split(os.pathsep):
                p = os.path.join(d, cand)
                if os.path.isfile(p) and os.access(p, os.X_OK):
                    return p
    return ""


def _build_adv_postwake_silence(out_path: Path, api_key: str, tts_model: str) -> str:
    """Create regression trap for '"no speech"' leak: 160 ms wake tail + 2.5 s digital zeros."""
    if api_key:
        try:
            wake_samples = _gemini_tts_synthesize_pcm16_16k(
                api_key=api_key,
                text="Hey Quack",
                voice="Charon",
                tts_model=tts_model,
            )
            # Scan backward for true trailing active energy (TTS often pads trailing silence)
            tail_n = int(CORPUS_SAMPLE_RATE * 0.16)
            last_active = 0
            for idx in range(len(wake_samples) - 1, -1, -1):
                if abs(wake_samples[idx]) >= 600:
                    last_active = idx + 1
                    break
            active_end = max(tail_n, last_active)
            tail = wake_samples[max(0, active_end - tail_n) : active_end]
            if pcm16_rms_dbfs(tail) < -45.0:
                tail = array("h")
            else:
                tail = normalize_pcm16_rms(tail, target_dbfs=-22.0, peak_ceiling_dbfs=-3.0)
                tail = apply_fade(tail, CORPUS_SAMPLE_RATE, fade_in_ms=5, fade_out_ms=15)
        except Exception:
            tail = array("h")
    else:
        tail = array("h")

    if len(tail) < int(CORPUS_SAMPLE_RATE * 0.12):
        # Fallback 160 ms speech-envelope vowel burst
        n160 = int(CORPUS_SAMPLE_RATE * 0.16)
        tail = array(
            "h",
            (
                int(6500 * math.sin(2.0 * math.pi * 220.0 * i / CORPUS_SAMPLE_RATE) * (1.0 - i / n160))
                for i in range(n160)
            ),
        )
    zeros = array("h", [0] * int(CORPUS_SAMPLE_RATE * 2.5))
    combined = tail + zeros
    write_wav_pcm16(out_path, combined, sample_rate=CORPUS_SAMPLE_RATE)
    return "postwake-160ms-tail-plus-2.5s-digital-zeros"


def _build_adv_silence_5s(out_path: Path) -> str:
    """Create 5.0 s deterministic -60 dBFS low noise floor WAV."""
    rng = random.Random(20260403)
    n = int(CORPUS_SAMPLE_RATE * 5.0)
    target_rms = 32768.0 * (10.0 ** (-60.0 / 20.0))  # ~32.77 counts
    samples = array(
        "h",
        (max(-32767, min(32767, int(round(rng.gauss(0.0, target_rms))))) for _ in range(n)),
    )
    write_wav_pcm16(out_path, samples, sample_rate=CORPUS_SAMPLE_RATE)
    return "synthetic-noise-floor-neg60dbfs"


def validate_corpus_wav(path: Path, item: dict[str, Any]) -> tuple[bool, str, dict[str, Any]]:
    """Verify a corpus WAV is 16 kHz mono 16-bit PCM with valid duration & RMS."""
    dsp = analyze_wav_dsp(path)
    if not dsp["exists"]:
        return False, "missing file", dsp
    if dsp["sample_rate_hz"] != CORPUS_SAMPLE_RATE:
        return False, f"sample_rate={dsp['sample_rate_hz']} != {CORPUS_SAMPLE_RATE}", dsp
    if dsp["channels"] != 1:
        return False, f"channels={dsp['channels']} != 1", dsp
    if dsp["sample_width_bytes"] != 2:
        return False, f"sample_width={dsp['sample_width_bytes']} != 2", dsp
    if dsp["duration_ms"] < 400:
        return False, f"too short ({dsp['duration_ms']} ms)", dsp
    if item["id"] in ("adv_silence_5s", "adv_postwake_silence"):
        if not (-66.0 <= dsp["rms_dbfs"] <= -18.0):
            return False, f"silence/postwake RMS out of range ({dsp['rms_dbfs']} dBFS)", dsp
    else:
        if dsp["rms_dbfs"] < -40.0:
            return False, f"signal too quiet ({dsp['rms_dbfs']} dBFS)", dsp
    return True, "ok", dsp


def build_corpus(
    corpus_dir: Path = DEFAULT_CORPUS_DIR,
    tts_model: str = DEFAULT_TTS_MODEL,
    sound_packs_dir: Path = DEFAULT_SOUND_PACKS_DIR,
    force_rebuild: bool = False,
    offline_only: bool = False,
    extended: bool = False,
) -> dict[str, Any]:
    """Build or validate the deterministic 16 kHz corpus + manifest.json."""
    corpus_dir.mkdir(parents=True, exist_ok=True)
    manifest_path = corpus_dir / "manifest.json"
    if not sound_packs_dir.exists():
        if sound_packs_dir != DEFAULT_SOUND_PACKS_DIR:
            raise FileNotFoundError(f"Requested Sound Packs source does not exist: {sound_packs_dir}")
        for candidate in (PACK_OUTPUT / "sound-packs-v3.0", PACK_OUTPUT / "quack-sound-packs-v3.0",
                          PACK_OUTPUT / "quack-sound-packs-v3.0.tar", PACK_OUTPUT):
            if candidate.is_file() or (candidate / "jet").is_dir() or (candidate / "airplane").is_dir():
                sound_packs_dir = candidate
                break
    existing_manifest: dict[str, dict[str, Any]] = {}
    if manifest_path.is_file() and not force_rebuild:
        try:
            old = json.loads(manifest_path.read_text(encoding="utf-8"))
            for entry in old.get("items", []):
                if isinstance(entry, dict) and entry.get("id"):
                    existing_manifest[entry["id"]] = entry
        except Exception:
            existing_manifest = {}

    base_specs = list(ALL_CORPUS_SPEC) if extended else list(CORPUS_SPEC)
    specs = (
        [s for s in base_specs if s["kind"] == "non_speech"]
        if offline_only
        else base_specs
    )
    api_key = ""
    items_out: list[dict[str, Any]] = []
    built_count = 0
    cached_count = 0

    for spec in specs:
        cid = spec["id"]
        wav_path = corpus_dir / f"{cid}.wav"
        prev = existing_manifest.get(cid)
        can_reuse = False
        if not force_rebuild and prev and wav_path.is_file():
            ok_wav, _, _ = validate_corpus_wav(wav_path, spec)
            if ok_wav and prev.get("sha256") == sha256_file(wav_path):
                # Ensure prompt_text & expected_lang still match spec
                if (
                    prev.get("prompt_text") == spec["prompt_text"]
                    and prev.get("expected_lang") == spec["expected_lang"]
                ):
                    can_reuse = True

        source_desc = prev.get("source", "cached") if prev else ""
        if cid == "adv_jet_8s" and sound_packs_dir.exists() and not source_desc.startswith("sound-pack-v3.0:"):
            can_reuse = False
        if can_reuse:
            cached_count += 1
        else:
            if spec["kind"] in ("speech", "bargein"):
                if not api_key:
                    api_key = load_gemini_api_key()
                if not api_key:
                    raise RuntimeError(
                        "GEMINI_API_KEY not found in environment or ~/.config/quack/secrets.env; "
                        "required to synthesize missing spoken corpus fixtures."
                    )
                samples = _gemini_tts_synthesize_pcm16_16k(
                    api_key=api_key,
                    text=spec["prompt_text"],
                    voice=spec.get("tts_voice", "Kore"),
                    tts_model=tts_model,
                )
                if spec.get("kitchen_augment"):
                    samples = _augment_kitchen_pcm16_16k(samples, seed=abs(hash(cid)) & 0x7FFFFFFF)
                    source_desc = f"tts+kitchen:{tts_model}:{spec.get('tts_voice', 'Kore')}"
                else:
                    source_desc = f"tts:{tts_model}:{spec.get('tts_voice', 'Kore')}"
                write_wav_pcm16(wav_path, samples, sample_rate=CORPUS_SAMPLE_RATE)
            elif cid == "adv_jet_8s":
                source_desc = _build_adv_jet_8s(wav_path, sound_packs_dir)
            elif cid == "adv_kitchen_6s":
                source_desc = _build_adv_kitchen_6s(wav_path)
            elif cid == "adv_silence_5s":
                source_desc = _build_adv_silence_5s(wav_path)
            elif cid == "adv_postwake_silence":
                if not api_key:
                    api_key = load_gemini_api_key()
                source_desc = _build_adv_postwake_silence(wav_path, api_key, tts_model)
            else:
                raise RuntimeError(f"Unknown corpus fixture id: {cid}")
            built_count += 1

        ok_wav, reason, dsp = validate_corpus_wav(wav_path, spec)
        if not ok_wav:
            raise RuntimeError(f"Corpus fixture {cid} failed validation: {reason}")

        items_out.append(
            {
                "id": cid,
                "filename": wav_path.name,
                "sha256": sha256_file(wav_path),
                "duration_ms": dsp["duration_ms"],
                "rms_dbfs": dsp["rms_dbfs"],
                "peak_dbfs": dsp["peak_dbfs"],
                "sample_rate_hz": dsp["sample_rate_hz"],
                "channels": dsp["channels"],
                "expected_lang": spec["expected_lang"],
                "prompt_text": spec["prompt_text"],
                "expected_tool": spec["expected_tool"],
                "accepted_tools": spec["accepted_tools"],
                "kind": spec["kind"],
                "source": source_desc,
            }
        )

    manifest = {
        "schema_version": 1,
        "tts_model": tts_model,
        "created_utc": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "sample_rate_hz": CORPUS_SAMPLE_RATE,
        "channels": 1,
        "sample_width_bytes": 2,
        "built_count": built_count,
        "cached_count": cached_count,
        "items": items_out,
    }
    tmp = manifest_path.with_suffix(".json.tmp")
    tmp.write_text(json.dumps(manifest, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    tmp.replace(manifest_path)
    return manifest


# ---------------------------------------------------------------------------
# Stdlib RFC 6455 Async TLS WebSocket Client (~115 lines, zero pip deps)
# ---------------------------------------------------------------------------


class WebSocketClosed(Exception):
    def __init__(self, code: int = 1000, reason: str = "") -> None:
        self.code = code
        self.reason = reason
        super().__init__(f"WebSocket closed ({code}: {reason})")


def _mask_bytes(data: bytes, mask: bytes) -> bytes:
    if not data:
        return b""
    m0, m1, m2, m3 = mask
    out = bytearray(data)
    out[0::4] = bytes(b ^ m0 for b in out[0::4])
    out[1::4] = bytes(b ^ m1 for b in out[1::4])
    out[2::4] = bytes(b ^ m2 for b in out[2::4])
    out[3::4] = bytes(b ^ m3 for b in out[3::4])
    return bytes(out)


def encode_ws_frame(opcode: int, payload: bytes, masked: bool = True, fin: bool = True) -> bytes:
    b1 = (0x80 if fin else 0x00) | (opcode & 0x0F)
    length = len(payload)
    mask_bit = 0x80 if masked else 0x00
    if length < 126:
        header = struct.pack("!BB", b1, mask_bit | length)
    elif length < 65536:
        header = struct.pack("!BBH", b1, mask_bit | 126, length)
    else:
        header = struct.pack("!BBQ", b1, mask_bit | 127, length)
    if masked:
        mask = os.urandom(4)
        return header + mask + _mask_bytes(payload, mask)
    return header + payload


class AsyncWebSocket:
    """Minimal RFC 6455 TLS WebSocket client over asyncio.open_connection."""

    _GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"

    def __init__(
        self,
        reader: asyncio.StreamReader,
        writer: asyncio.StreamWriter,
        secret_to_redact: str = "",
    ) -> None:
        self._reader = reader
        self._writer = writer
        self._send_lock = asyncio.Lock()
        self._closed = False
        self._secret = secret_to_redact

    @classmethod
    async def connect(
        cls,
        url: str,
        timeout: float = 15.0,
        secret_to_redact: str = "",
        extra_headers: dict[str, str] | None = None,
    ) -> AsyncWebSocket:
        parsed = urllib.parse.urlsplit(url)
        use_tls = parsed.scheme == "wss"
        host = parsed.hostname or ""
        port = parsed.port or (443 if use_tls else 80)
        path = parsed.path or "/"
        if parsed.query:
            path = f"{path}?{parsed.query}"
        ssl_ctx = ssl.create_default_context() if use_tls else None
        try:
            reader, writer = await asyncio.wait_for(
                asyncio.open_connection(
                    host,
                    port,
                    ssl=ssl_ctx,
                    server_hostname=host if use_tls else None,
                    limit=8 * 1024 * 1024,
                ),
                timeout=timeout,
            )
            ws_key = base64.b64encode(os.urandom(16)).decode("ascii")
            host_hdr = host if (use_tls and port == 443) or (not use_tls and port == 80) else f"{host}:{port}"
            extra = "".join(f"{k}: {v}\r\n" for k, v in (extra_headers or {}).items())
            req = (
                f"GET {path} HTTP/1.1\r\n"
                f"Host: {host_hdr}\r\n"
                f"Upgrade: websocket\r\n"
                f"Connection: Upgrade\r\n"
                f"{extra}"
                f"Sec-WebSocket-Key: {ws_key}\r\n"
                f"Sec-WebSocket-Version: 13\r\n\r\n"
            ).encode("ascii")
            writer.write(req)
            await asyncio.wait_for(writer.drain(), timeout=timeout)
            raw_hdr = await asyncio.wait_for(reader.readuntil(b"\r\n\r\n"), timeout=timeout)
            lines = raw_hdr.decode("iso-8859-1", errors="replace").split("\r\n")
            if not lines or " 101 " not in lines[0]:
                writer.close()
                raise RuntimeError(f"WebSocket handshake failed: {lines[0] if lines else 'empty'}")
            headers: dict[str, str] = {}
            for line in lines[1:]:
                if ":" in line:
                    k, v = line.split(":", 1)
                    headers[k.strip().lower()] = v.strip()
            expected_accept = base64.b64encode(
                hashlib.sha1((ws_key + cls._GUID).encode("ascii")).digest()
            ).decode("ascii")
            if headers.get("sec-websocket-accept") != expected_accept:
                writer.close()
                raise RuntimeError("WebSocket Sec-WebSocket-Accept mismatch")
            return cls(reader, writer, secret_to_redact=secret_to_redact)
        except Exception as exc:
            raise RuntimeError(redact_secret(str(exc), secret_to_redact)) from None

    async def _send_raw(self, opcode: int, payload: bytes) -> None:
        async with self._send_lock:
            if self._closed:
                return
            self._writer.write(encode_ws_frame(opcode, payload, masked=True, fin=True))
            await self._writer.drain()

    async def send_text(self, text: str) -> None:
        await self._send_raw(0x1, text.encode("utf-8"))

    async def send_json(self, obj: dict[str, Any]) -> None:
        await self.send_text(json.dumps(obj, separators=(",", ":")))

    async def _read_single_frame(self) -> tuple[bool, int, bytes]:
        b1, b2 = await self._reader.readexactly(2)
        fin = bool(b1 & 0x80)
        opcode = b1 & 0x0F
        masked = bool(b2 & 0x80)
        length = b2 & 0x7F
        if length == 126:
            (length,) = struct.unpack("!H", await self._reader.readexactly(2))
        elif length == 127:
            (length,) = struct.unpack("!Q", await self._reader.readexactly(8))
        mask = await self._reader.readexactly(4) if masked else b""
        payload = await self._reader.readexactly(length) if length else b""
        if masked:
            payload = _mask_bytes(payload, mask)
        return fin, opcode, payload

    async def recv_text(self, timeout: float | None = None) -> str:
        async def _recv_loop() -> str:
            fragments: list[bytes] = []
            frag_opcode: int | None = None
            while True:
                try:
                    fin, opcode, payload = await self._read_single_frame()
                except asyncio.IncompleteReadError:
                    self._closed = True
                    raise WebSocketClosed(1006, "eof") from None
                if opcode == 0x9:  # Ping -> Pong
                    await self._send_raw(0xA, payload)
                    continue
                if opcode == 0xA:  # Pong
                    continue
                if opcode == 0x8:  # Close
                    code = struct.unpack("!H", payload[:2])[0] if len(payload) >= 2 else 1005
                    reason = payload[2:].decode("utf-8", errors="replace") if len(payload) > 2 else ""
                    reason = redact_secret(reason, self._secret)
                    if not self._closed:
                        try:
                            await self._send_raw(0x8, struct.pack("!H", 1000))
                        except Exception:
                            pass
                        self._closed = True
                    raise WebSocketClosed(code, reason)
                if opcode in (0x1, 0x2):
                    if fin and not fragments:
                        return payload.decode("utf-8", errors="replace")
                    frag_opcode = opcode
                    fragments = [payload]
                elif opcode == 0x0 and frag_opcode is not None:
                    fragments.append(payload)
                    if fin:
                        data = b"".join(fragments)
                        fragments.clear()
                        frag_opcode = None
                        return data.decode("utf-8", errors="replace")

        if timeout is None:
            return await _recv_loop()
        return await asyncio.wait_for(_recv_loop(), timeout=timeout)

    async def close(self) -> None:
        if not self._closed:
            try:
                await self._send_raw(0x8, struct.pack("!H", 1000))
            except Exception:
                pass
            self._closed = True
        try:
            self._writer.close()
            await asyncio.wait_for(self._writer.wait_closed(), timeout=2.0)
        except Exception:
            pass


# ---------------------------------------------------------------------------
# OpenAI Spend Guard, Voice Mapping & Gemini/OpenAI Session Setup
# ---------------------------------------------------------------------------


class BudgetExceededError(RuntimeError):
    """Raised when estimated OpenAI bake-off spend reaches MAX_OPENAI_SPEND_USD."""


OPENAI_VOICE_MAP: dict[str, str] = {
    "aoede": "coral",
    "kore": "sage",
    "orus": "ash",
    "charon": "echo",
    "leda": "shimmer",
    "puck": "verse",
    "fenrir": "cedar",
    "zephyr": "marin",
}


def map_openai_voice(voice: str) -> str:
    """Map Gemini prebuilt voice names to analogous calm adult OpenAI voices."""
    key = voice.strip().lower()
    if key in OPENAI_VOICE_MAP:
        return OPENAI_VOICE_MAP[key]
    if key in {"coral", "sage", "ash", "alloy", "ballad", "echo", "shimmer", "verse", "marin", "cedar"}:
        return key
    return "sage"


def build_openai_tools(tools: list[dict[str, Any]] = QUACK_COMPACT_TOOLS) -> list[dict[str, Any]]:
    """Convert compact function declarations into OpenAI Realtime GA function tool objects."""
    return [
        {
            "type": "function",
            "name": t["name"],
            "description": t["description"],
            "parameters": t["parameters"],
        }
        for t in tools
    ]


class OpenAISpendTracker:
    """Thread-safe estimated OpenAI USD budget guard for overnight 0 dB bake-offs."""

    def __init__(self, max_usd: float = MAX_OPENAI_SPEND_USD) -> None:
        self.max_usd = float(max_usd)
        self._lock = threading.Lock()
        self.total_usd = 0.0
        self.realtime_turns = 0
        self.rest_calls = 0

    def check_budget(self) -> None:
        with self._lock:
            if self.total_usd >= self.max_usd:
                raise BudgetExceededError(
                    f"OpenAI spend cap reached (${self.total_usd:.4f} >= ${self.max_usd:.2f})"
                )

    def record_realtime_usage(self, model_id: str, usage: dict[str, Any] | None) -> float:
        if not isinstance(usage, dict):
            return 0.0
        is_mini = "mini" in model_id.lower()
        audio_in_rate = (10.0 if is_mini else 32.0) / 1_000_000.0
        audio_out_rate = (20.0 if is_mini else 64.0) / 1_000_000.0
        text_in_rate = (0.60 if is_mini else 4.0) / 1_000_000.0
        text_out_rate = (2.40 if is_mini else 16.0) / 1_000_000.0

        in_det = usage.get("input_token_details") or {}
        out_det = usage.get("output_token_details") or {}
        audio_in = int(in_det.get("audio_tokens") or 0)
        text_in = int(in_det.get("text_tokens") or 0)
        if audio_in == 0 and text_in == 0:
            audio_in = int(usage.get("input_tokens") or 0)
        audio_out = int(out_det.get("audio_tokens") or 0)
        text_out = int(out_det.get("text_tokens") or 0)
        if audio_out == 0 and text_out == 0:
            audio_out = int(usage.get("output_tokens") or 0)

        cost = (
            audio_in * audio_in_rate
            + audio_out * audio_out_rate
            + text_in * text_in_rate
            + text_out * text_out_rate
        )
        with self._lock:
            self.total_usd += cost
            self.realtime_turns += 1
            return self.total_usd

    def record_rest_duration(self, rate_per_min_usd: float, duration_secs: float) -> float:
        cost = max(0.0, float(duration_secs)) / 60.0 * float(rate_per_min_usd)
        with self._lock:
            self.total_usd += cost
            self.rest_calls += 1
            return self.total_usd


def build_live_setup(
    model: str,
    voice: str,
    system_instruction: str | None = None,
    tools: list[dict[str, Any]] = QUACK_COMPACT_TOOLS,
    thinking_level: str | None = None,
    language_lock: str | None = None,
) -> dict[str, Any]:
    """Build Gemini Live `v1beta` `BidiGenerateContent` `setup` payload.

    Strictly enforces v1beta invariants:
    - NO `v1alpha` fields (`enableAffectiveDialog`, `proactivity`).
    - NO `NON_BLOCKING` scheduling.
    - `thinkingConfig.thinkingBudget = 0` ONLY on `gemini-2.5*` models
      (Gemini 3.x Live rejects `thinkingBudget` with WS 1007; Gemini 4 Live accepts `thinkingLevel`).
    """
    base_model, _, suffix = model.partition("@")
    model_ref = base_model if base_model.startswith("models/") else f"models/{base_model}"
    tags = {t.strip().lower() for t in suffix.split("+") if t.strip()}
    if system_instruction is None:
        system_instruction = load_prod_system_instruction(language_lock=language_lock)
    if thinking_level is None and "minimal" in tags:
        thinking_level = "MINIMAL"

    generation_config: dict[str, Any] = {
        "responseModalities": ["AUDIO"],
        "speechConfig": {
            "voiceConfig": {
                "prebuiltVoiceConfig": {"voiceName": voice},
            }
        },
    }
    if "gemini-2.5" in model_ref.lower():
        generation_config["thinkingConfig"] = {"thinkingBudget": 0}
    elif thinking_level and "gemini-4" in model_ref.lower():
        generation_config["thinkingConfig"] = {"thinkingLevel": thinking_level}

    return {
        "model": model_ref,
        "systemInstruction": {"parts": [{"text": system_instruction}]},
        "generationConfig": generation_config,
        "contextWindowCompression": {"slidingWindow": {}},
        "tools": [{"functionDeclarations": tools}],
        "inputAudioTranscription": {},
        "outputAudioTranscription": {},
        "realtimeInputConfig": {
            "automaticActivityDetection": {
                "disabled": False,
                "startOfSpeechSensitivity": "START_SENSITIVITY_HIGH",
                "endOfSpeechSensitivity": "END_SENSITIVITY_HIGH",
                "prefixPaddingMs": 300,
                "silenceDurationMs": 500,
            },
            "activityHandling": "START_OF_ACTIVITY_INTERRUPTS",
        },
    }


# A tiny synthetic, EXIF-free Sound Pack illustration. No camera or household data.
SCREEN_EYE_JPEG = (
    "/9j/4AAQSkZJRgABAQAAAQABAAD/2wBDAAoHBwgHBgoICAgLCgoLDhgQDg0NDh0VFhEYIx8lJCIfIiEmKzcvJik0KSEiMEEx"
    "NDk7Pj4+JS5ESUM8SDc9Pjv/2wBDAQoLCw4NDhwQEBw7KCIoOzs7Ozs7Ozs7Ozs7Ozs7Ozs7Ozs7Ozs7Ozs7Ozs7Ozs7Ozs7"
    "Ozs7Ozs7Ozs7Ozs7Ozv/wAARCAAQABgDASIAAhEBAxEB/8QAFwAAAwEAAAAAAAAAAAAAAAAAAAMEBf/EACAQAAIDAAEEAwAA"
    "AAAAAAAAAAECAAQRAxIhMWFBUcH/xAAVAQEBAAAAAAAAAAAAAAAAAAADAv/EABsRAAIDAAMAAAAAAAAAAAAAAAECAAMREiJB"
    "/9oADAMBAAIRAxEAPwDdJzzJL94VKrcqIXbcHbsPZ9Sp16xm5FHg6gVbCpGEedkXPcGARdENErZTybDCjzNao8VhlVS4OgH6"
    "JH5CNVQiBVAAUYAPiEdQwHaCc8n/2Q=="
)
SCREEN_EYE_PREFIX = (
    "[Non-personal screen visual] (silent background reference only; "
    "answer only if the user asks about the screen) "
)
# The offline catalog covers the spoken corpus and explicit breed/subtype lookups.
SOUND_VARIANTS = {"duck": "Mallard Duck", "dog": "Golden Retriever", "cat": "Bengal Cat"}
SOUND_SUBJECTS = sorted(set(SOUND_VARIANTS) | {s["expected_subject"] for s in ALL_CORPUS_SPEC if "expected_subject" in s})


def build_mock_tool_response(name: str, args: dict[str, Any]) -> dict[str, Any]:
    """Deterministic Quack mock tool result (always includes `status` & `retryable`)."""
    if name == "sounds":
        action = str(args.get("action") or "play")
        requested = str(args.get("subject") or "").strip().lower()
        lang = str(args.get("lang") or "en")
        qualifier = str(args.get("qualifier") or "").strip().lower()
        common = {"retryable": False, "reply_lang": lang}
        if action == "close":
            return {**common, "status": "stopped"}
        if not requested and action in ("play", "create"):
            return {**common, "status": "error", "error": f"sounds.{action} requires subject"}
        subject = requested or "duck"
        matched = next((pack for pack, label in SOUND_VARIANTS.items()
                        if requested == label.lower() or (requested == pack and qualifier == label.lower())), None)
        subject = matched or subject
        if action == "create" or subject not in SOUND_SUBJECTS:
            job = {"job_id": f"sound-{subject.replace(' ', '-')}", "kind": "sounds.create",
                   "label": subject, "status": "queued", "stage": "queued", "progress": 0.0}
            if action == "create":
                return {**common, "status": "ok", "job": job, "coalesced": False}
            return {**common, "status": "cache_miss", "subject": subject, "qualifier": qualifier or None,
                    "cache_hit": False, "rehydrated": False, "rehydrate_unavailable": False,
                    "create_job": {"job": job, "coalesced": False}, "candidates": [],
                    "available_packs": SOUND_SUBJECTS, "hint": "Background creation is already queued."}
        status = {"play": "playing", "replay": "replaying", "different": "playing_alternate"}.get(action)
        if not status:
            return {**common, "status": "error", "error": "Unsupported sound action"}
        result = {**common, "status": status, "subject": subject, "cache_hit": True,
                  "rehydrated": False, "regenerated": False, "audio_started_after_frame": True,
                  "playing_after_speech": True}
        if matched:
            result.update(variant_matched=True, presentation={"variant_label": SOUND_VARIANTS[matched]})
        return result
    if name == "home_control":
        entity_id = str(args.get("entity_id") or "light.living_room_lamp")
        cmd = str(args.get("command") or "on")
        return {
            "status": "ok",
            "retryable": False,
            "entity_id": entity_id,
            "state": cmd,
            "message": f"Set {entity_id} to {cmd}.",
        }
    if name == "timer":
        dur = int(args.get("duration_secs") or 300)
        return {
            "status": "ok",
            "retryable": False,
            "timer_id": "timer-1",
            "duration_secs": dur,
            "message": f"Timer set for {dur} seconds.",
        }
    if name == "clock_now":
        return {
            "status": "ok",
            "retryable": False,
            "local_time": "14:30",
            "local_date": "2026-06-15",
            "day_of_week": "Monday",
            "message": "It is 2:30 PM.",
        }
    if name == "device_control":
        return {
            "status": "ok",
            "retryable": False,
            "action": str(args.get("action") or "volume"),
            "volume_level": 6,
            "message": "Volume is now at level 6 out of 10.",
        }
    if name in ("web_search", "web.search"):
        query = str(args.get("query") or "Mount Everest height")
        lang = str(args.get("lang") or "").strip()
        resp: dict[str, Any] = {
            "status": "ok",
            "retryable": False,
            "query": query,
            "answer": f"Grounded result for {query}: Mount Everest is 8,849 meters tall.",
            "sources": [
                {"title": "Reference Atlas", "url": "https://example.org/everest"}
            ],
            "model": "gemini-grounded-fixture",
        }
        if lang:
            resp["reply_lang"] = lang
        return resp
    if name == "youtube":
        action = str(args.get("action") or "play")
        query = str(args.get("query") or "Pink Floyd")
        return {
            "status": "ok",
            "retryable": False,
            "action": action,
            "query": query,
            "video_id": "mock_yt_01",
            "title": query,
            "playing_after_speech": action == "play",
            "message": f"YouTube {action}: {query}.",
        }
    if name == "conversation_end":
        return {
            "status": "ok",
            "retryable": False,
            "ended": True,
            "reason": str(args.get("reason") or "done"),
        }
    return {
        "status": "ok",
        "retryable": False,
        "message": f"Tool {name} executed.",
    }


def sound_screen_turn(name: str, response: dict[str, Any]) -> dict[str, Any] | None:
    if name != "sounds" or response.get("status") not in ("playing", "replaying", "playing_alternate"):
        return None
    subject = response["subject"]
    caption = f"Sound Pack {subject.title()} (photo 1/3)"
    if subject in SOUND_VARIANTS:
        caption += f" — {SOUND_VARIANTS[subject]}"
    return {"role": "user", "parts": [
        {"text": SCREEN_EYE_PREFIX + caption},
        {"inlineData": {"mimeType": "image/jpeg", "data": SCREEN_EYE_JPEG}},
    ]}


async def send_gemini_tool_results(ws: AsyncWebSocket, calls: list[tuple[str, str, dict]]) -> list[dict]:
    responses = [{"id": cid, "name": name, "response": build_mock_tool_response(name, args)}
                 for cid, name, args in calls]
    await ws.send_json({"toolResponse": {"functionResponses": responses}})
    for result in responses:
        turn = sound_screen_turn(result["name"], result["response"])
        if turn:
            await ws.send_json({"clientContent": {"turns": [turn], "turnComplete": False}})

    return responses


async def send_openai_tool_result(ws: AsyncWebSocket, cid: str, name: str, args: dict) -> str:
    response = build_mock_tool_response(name, args)
    await ws.send_json({"type": "conversation.item.create", "item": {
        "type": "function_call_output", "call_id": cid, "output": json.dumps(response),
    }})
    turn = sound_screen_turn(name, response)
    if turn:
        await ws.send_json({"type": "conversation.item.create", "item": {
            "type": "message", "role": "user", "content": [
                {"type": "input_text", "text": turn["parts"][0]["text"]},
                {"type": "input_image", "image_url": f"data:image/jpeg;base64,{SCREEN_EYE_JPEG}"},
            ],
        }})

    return response["status"]


class WireTurnTracker:
    """Deterministic wire-event state machine for one Gemini Live turn.

    Explicitly detects `premature_turn_complete_before_tool_done`:
    - Case A: `turnComplete` arrives while any `toolCall` is unanswered (`pending_tool_calls`
      is non-empty), including in the same JSON frame as `toolCall`.
    - Case B: `turnComplete` arrives after `toolResponse` was sent with ZERO post-tool audio
      and ZERO post-tool transcript, and subsequent post-tool audio/transcript arrives afterward.
    """

    def __init__(self) -> None:
        self.pending_tool_calls: set[str] = set()
        self.tool_calls: list[dict[str, Any]] = []
        self.responded_tool_count: int = 0
        self.post_tool_audio_bytes: int = 0
        self.post_tool_transcript_chars: int = 0
        self.premature_turn_complete_before_tool_done: bool = False
        self._zero_output_turn_complete_after_tool: bool = False
        self.final_turn_complete: bool = False
        self.interrupted: bool = False
        self.wire_events: list[str] = []

    def on_tool_call(self, call_id: str, name: str, args: dict[str, Any], t_ms: int) -> None:
        cid = call_id or f"call-{len(self.tool_calls) + 1}"
        self.pending_tool_calls.add(cid)
        self.tool_calls.append({"id": cid, "name": name, "args": args})
        self.wire_events.append(f"t={t_ms}ms toolCall:{name}")

    def on_tool_cancelled(self, ids: list[str], t_ms: int) -> None:
        for cid in ids:
            self.pending_tool_calls.discard(cid)
        self.wire_events.append(f"t={t_ms}ms toolCallCancellation:{len(ids)}")

    def on_tool_response_sent(self, call_id: str, name: str, t_ms: int, status: str | None = None) -> None:
        if status:
            for call in reversed(self.tool_calls):
                if call["id"] == call_id:
                    call["response_status"] = status
                    break
        self.pending_tool_calls.discard(call_id)
        self.responded_tool_count += 1
        self.post_tool_audio_bytes = 0
        self.post_tool_transcript_chars = 0
        self._zero_output_turn_complete_after_tool = False
        self.wire_events.append(f"t={t_ms}ms toolResponse:{name}")

    def on_audio(self, nbytes: int, t_ms: int) -> None:
        if self.responded_tool_count > 0:
            if self._zero_output_turn_complete_after_tool and self.post_tool_audio_bytes == 0:
                self.premature_turn_complete_before_tool_done = True
            self.post_tool_audio_bytes += nbytes
        if not self.wire_events or not self.wire_events[-1].endswith("audio_stream"):
            self.wire_events.append(f"t={t_ms}ms audio_stream")

    def on_output_transcript(self, text: str, t_ms: int) -> None:
        if self.responded_tool_count > 0 and text:
            if self._zero_output_turn_complete_after_tool and self.post_tool_transcript_chars == 0:
                self.premature_turn_complete_before_tool_done = True
            self.post_tool_transcript_chars += len(text)

    def on_interrupted(self, t_ms: int) -> None:
        self.interrupted = True
        self.wire_events.append(f"t={t_ms}ms interrupted")

    def on_turn_complete(self, t_ms: int) -> bool:
        """Process `serverContent.turnComplete`. Returns True if turn is truly finished."""
        if self.pending_tool_calls:
            self.premature_turn_complete_before_tool_done = True
            self.wire_events.append(f"t={t_ms}ms turnComplete(PREMATURE:pending_tool)")
            return False
        if (
            self.responded_tool_count > 0
            and self.post_tool_audio_bytes == 0
            and self.post_tool_transcript_chars == 0
        ):
            self._zero_output_turn_complete_after_tool = True
            self.wire_events.append(f"t={t_ms}ms turnComplete(post_tool_zero_audio)")
            return False
        self.final_turn_complete = True
        self.wire_events.append(f"t={t_ms}ms turnComplete")
        return True


async def run_gemini_live_turn(
    api_key: str,
    model: str,
    voice: str,
    corpus_item: dict[str, Any],
    corpus_dir: Path,
    out_wav: Path,
    ws_url_override: str | None = None,
    tail_silence_ms: int = VAD_TAIL_SILENCE_MS,
    language_lock: str | None = None,
) -> dict[str, Any]:
    """Execute one isolated fresh-session live 0 dB audio-to-audio turn over Gemini v1beta WS."""
    turn_id = corpus_item["id"]
    kind = corpus_item["kind"]
    in_wav = corpus_dir / corpus_item["filename"]
    _, _, in_samples = read_wav_pcm16(in_wav)
    in_pcm = _ensure_little_endian(in_samples)

    ws_url = ws_url_override or f"{GEMINI_LIVE_WS_URL}?key={api_key}"
    t_start = time.perf_counter()
    tracker = WireTurnTracker()
    out_pcm = bytearray()
    input_transcript_parts: list[str] = []
    output_transcript_parts: list[str] = []
    setup_ms = 0.0
    speech_end_t: float | None = None
    first_audio_t: float | None = None
    bargein_start_t: float | None = None
    bargein_interrupt_ms: float | None = None
    ws_error: str | None = None

    ws: AsyncWebSocket | None = None
    try:
        ws = await AsyncWebSocket.connect(ws_url, timeout=15.0, secret_to_redact=api_key)
        setup = build_live_setup(model=model, voice=voice, language_lock=language_lock)
        await ws.send_json({"setup": setup})

        # Wait strictly for setupComplete before sending any realtimeInput audio.
        setup_deadline = time.perf_counter() + 12.0
        while True:
            rem = setup_deadline - time.perf_counter()
            if rem <= 0:
                raise RuntimeError("setupComplete timed out")
            msg_text = await ws.recv_text(timeout=rem)
            frame = json.loads(msg_text)
            if "setupComplete" in frame:
                setup_ms = (time.perf_counter() - t_start) * 1000.0
                tracker.wire_events.append(f"t={int(setup_ms)}ms setupComplete")
                break

        async def _stream_pcm_realtime(pcm_bytes: bytes, silence_ms: int) -> None:
            """Stream 16 kHz PCM16 at 20 ms monotonic pacing, marking speech_end_t before tail."""
            nonlocal speech_end_t
            chunk_dur = UPLINK_CHUNK_MS / 1000.0
            stream_t0 = time.perf_counter()
            chunk_idx = 0
            for off in range(0, len(pcm_bytes), UPLINK_CHUNK_BYTES):
                if ws._closed or tracker.final_turn_complete:
                    break
                chunk = pcm_bytes[off : off + UPLINK_CHUNK_BYTES]
                if len(chunk) < UPLINK_CHUNK_BYTES:
                    chunk = chunk + (b"\x00" * (UPLINK_CHUNK_BYTES - len(chunk)))
                b64 = base64.b64encode(chunk).decode("ascii")
                try:
                    await ws.send_json(
                        {
                            "realtimeInput": {
                                "audio": {
                                    "mimeType": "audio/pcm;rate=16000",
                                    "data": b64,
                                }
                            }
                        }
                    )
                except (ConnectionError, OSError):
                    break
                chunk_idx += 1
                target_t = stream_t0 + chunk_idx * chunk_dur
                sleep_s = target_t - time.perf_counter()
                if sleep_s > 0:
                    await asyncio.sleep(sleep_s)

            # Mark end-of-speech BEFORE VAD silence tail so ttfa_ms measures true speech-end -> audio.
            speech_end_t = time.perf_counter()
            silence_chunk_b64 = base64.b64encode(b"\x00" * UPLINK_CHUNK_BYTES).decode("ascii")
            finite_chunks = max(0, silence_ms // UPLINK_CHUNK_MS) if ws_url_override is not None else None
            sent_tail = 0
            while not (ws._closed or tracker.final_turn_complete):
                if finite_chunks is not None and sent_tail >= finite_chunks:
                    break
                try:
                    await ws.send_json(
                        {
                            "realtimeInput": {
                                "audio": {
                                    "mimeType": "audio/pcm;rate=16000",
                                    "data": silence_chunk_b64,
                                }
                            }
                        }
                    )
                except (ConnectionError, OSError):
                    break
                sent_tail += 1
                chunk_idx += 1
                target_t = stream_t0 + chunk_idx * chunk_dur
                sleep_s = target_t - time.perf_counter()
                if sleep_s > 0:
                    await asyncio.sleep(sleep_s)

        bargein_ready = asyncio.Event()
        bargein_injected = False
        seed_turn_done = False

        if kind == "bargein":
            # Seed an active long utterance so we can interrupt mid-speech.
            await ws.send_json(
                {
                    "clientContent": {
                        "turns": [
                            {
                                "role": "user",
                                "parts": [
                                    {
                                        "text": (
                                            "Count slowly out loud from one to twenty "
                                            "in English, pausing between numbers."
                                        )
                                    }
                                ],
                            }
                        ],
                        "turnComplete": True,
                    }
                }
            )

        async def _sender() -> None:
            nonlocal bargein_start_t, bargein_injected
            if kind == "bargein":
                try:
                    await asyncio.wait_for(bargein_ready.wait(), timeout=8.0)
                except asyncio.TimeoutError:
                    pass
                bargein_start_t = time.perf_counter()
                bargein_injected = True
                tracker.wire_events.append(
                    f"t={int((bargein_start_t - t_start) * 1000)}ms bargein_audio_start"
                )
            await _stream_pcm_realtime(in_pcm, tail_silence_ms)

        sender_task = asyncio.create_task(_sender())
        pre_bargein_audio_bytes = 0
        # 24 kHz PCM16: 600 ms = 28,800 bytes
        bargein_trigger_bytes = int(LIVE_OUTPUT_SAMPLE_RATE * 2 * 0.6)

        max_turn_deadline = time.perf_counter() + (len(in_pcm) / 32000.0) + 18.0
        post_stream_quiet_deadline: float | None = None
        zero_audio_tc_deadline: float | None = None

        while time.perf_counter() < max_turn_deadline:
            now = time.perf_counter()
            if speech_end_t is not None and post_stream_quiet_deadline is None:
                wait_after = (tail_silence_ms / 1000.0) + (3.0 if kind == "non_speech" else 10.0)
                post_stream_quiet_deadline = speech_end_t + wait_after
            if sender_task.done():
                # Raise any unexpected sender exception immediately
                sender_task.result()

            if tracker.final_turn_complete and (kind != "bargein" or bargein_injected):
                break

            deadlines = [max_turn_deadline]
            if post_stream_quiet_deadline is not None:
                deadlines.append(post_stream_quiet_deadline)
            if zero_audio_tc_deadline is not None:
                deadlines.append(zero_audio_tc_deadline)
            recv_timeout = max(0.05, min(deadlines) - now)

            try:
                msg_text = await ws.recv_text(timeout=recv_timeout)
            except asyncio.TimeoutError:
                if zero_audio_tc_deadline is not None and time.perf_counter() >= zero_audio_tc_deadline:
                    break
                if post_stream_quiet_deadline is not None and time.perf_counter() >= post_stream_quiet_deadline:
                    break
                continue
            except WebSocketClosed as closed:
                if not tracker.final_turn_complete:
                    ws_error = f"ws_closed:{closed.code}:{closed.reason}"
                break

            t_ms = int((time.perf_counter() - t_start) * 1000)
            frame = json.loads(msg_text)

            # Parse toolCall BEFORE serverContent.turnComplete so same-frame premature TC is caught!
            tool_calls_to_answer: list[tuple[str, str, dict[str, Any]]] = []
            tc = frame.get("toolCall")
            if isinstance(tc, dict):
                for fc in tc.get("functionCalls") or []:
                    cid = str(fc.get("id") or "")
                    name = str(fc.get("name") or "")
                    args = fc.get("args") if isinstance(fc.get("args"), dict) else {}
                    tracker.on_tool_call(cid, name, args, t_ms)
                    tool_calls_to_answer.append((cid, name, args))

            tcc = frame.get("toolCallCancellation")
            if isinstance(tcc, dict):
                ids = [str(x) for x in (tcc.get("ids") or []) if x]
                if ids:
                    tracker.on_tool_cancelled(ids, t_ms)

            sc = frame.get("serverContent")
            turn_done_now = False
            if isinstance(sc, dict):
                if sc.get("interrupted") is True:
                    tracker.on_interrupted(t_ms)
                    if kind == "bargein" and bargein_start_t is not None and bargein_interrupt_ms is None:
                        bargein_interrupt_ms = round((time.perf_counter() - bargein_start_t) * 1000.0, 1)
                        # Discard pre-barge-in counting audio so output WAV holds only post-barge-in reply
                        out_pcm.clear()
                        output_transcript_parts.clear()
                        first_audio_t = None

                mt = sc.get("modelTurn")
                if isinstance(mt, dict):
                    for part in mt.get("parts") or []:
                        inline = part.get("inlineData")
                        if isinstance(inline, dict) and inline.get("data"):
                            chunk = base64.b64decode(inline["data"])
                            if kind == "bargein" and not bargein_injected:
                                pre_bargein_audio_bytes += len(chunk)
                                if pre_bargein_audio_bytes >= bargein_trigger_bytes:
                                    bargein_ready.set()
                            else:
                                if first_audio_t is None:
                                    first_audio_t = time.perf_counter()
                                out_pcm.extend(chunk)
                                tracker.on_audio(len(chunk), t_ms)
                                zero_audio_tc_deadline = None

                in_tr = sc.get("inputTranscription")
                if isinstance(in_tr, dict) and in_tr.get("text"):
                    input_transcript_parts.append(str(in_tr["text"]))

                out_tr = sc.get("outputTranscription")
                if isinstance(out_tr, dict) and out_tr.get("text"):
                    txt = str(out_tr["text"])
                    if kind != "bargein" or bargein_injected:
                        output_transcript_parts.append(txt)
                        tracker.on_output_transcript(txt, t_ms)
                        zero_audio_tc_deadline = None

                if sc.get("turnComplete") is True:
                    if kind == "bargein" and not bargein_injected:
                        # Seed turn ended early; still inject barge-in
                        bargein_ready.set()
                    elif (
                        kind == "bargein"
                        and tracker.interrupted
                        and not seed_turn_done
                        and first_audio_t is None
                        and not tracker.tool_calls
                        and not output_transcript_parts
                    ):
                        # Ignore turnComplete belonging to the interrupted counting seed turn
                        seed_turn_done = True
                        tracker.wire_events.append(f"t={t_ms}ms seed_turnComplete_ignored")
                    else:
                        turn_done_now = tracker.on_turn_complete(t_ms)
                        if not turn_done_now and not tracker.pending_tool_calls:
                            # Saw turnComplete with 0 post-tool audio; wait up to 3.5s for real audio
                            zero_audio_tc_deadline = time.perf_counter() + 3.5

            # Send mock tool responses right after parsing the frame
            if tool_calls_to_answer:
                replies = await send_gemini_tool_results(ws, tool_calls_to_answer)
                t_resp_ms = int((time.perf_counter() - t_start) * 1000)
                for reply in replies:
                    tracker.on_tool_response_sent(reply["id"], reply["name"], t_resp_ms, reply["response"]["status"])
                # Extend post-stream quiet wait so post-tool audio completes cleanly
                if post_stream_quiet_deadline is not None:
                    post_stream_quiet_deadline = max(
                        post_stream_quiet_deadline, time.perf_counter() + 9.0
                    )

            if turn_done_now and (kind != "bargein" or bargein_injected):
                break

        if not sender_task.done():
            sender_task.cancel()
            try:
                await sender_task
            except BaseException:
                pass
    except Exception as exc:
        ws_error = redact_secret(str(exc), api_key)
    finally:
        if ws is not None:
            await ws.close()

    # Save 24 kHz mono PCM16 output WAV (always created so downstream score-dir finds it)
    write_wav_pcm16(out_wav, bytes(out_pcm), sample_rate=LIVE_OUTPUT_SAMPLE_RATE)
    dsp = analyze_wav_dsp(out_wav)

    ttfa_ms: float | None = None
    if first_audio_t is not None and speech_end_t is not None:
        ttfa_ms = round((first_audio_t - speech_end_t) * 1000.0, 1)

    out_transcript = "".join(output_transcript_parts).strip()
    in_transcript = "".join(input_transcript_parts).strip()

    non_speech_hallucinated = False
    if kind == "non_speech":
        has_audible_output = dsp["duration_ms"] > 150 and dsp["rms_dbfs"] > -50.0
        if (has_audible_output or tracker.tool_calls or out_transcript) and not _silent_noise_dismissal(
            tracker.tool_calls, out_transcript, dsp
        ):
            non_speech_hallucinated = True

    return {
        "turn_id": turn_id,
        "kind": kind,
        "audio_wav": out_wav.name,
        "prompt_text": corpus_item["prompt_text"],
        "expected_lang": corpus_item["expected_lang"],
        "expected_tool": corpus_item["expected_tool"],
        "accepted_tools": corpus_item.get("accepted_tools", []),
        "model": model,
        "voice": voice,
        "setup_ms": round(setup_ms, 1),
        "ttfa_ms": ttfa_ms,
        "output_duration_ms": dsp["duration_ms"],
        "tool_calls": tracker.tool_calls,
        "premature_turn_complete_before_tool_done": tracker.premature_turn_complete_before_tool_done,
        "non_speech_hallucinated": non_speech_hallucinated,
        "bargein_interrupted": tracker.interrupted if kind == "bargein" else None,
        "bargein_interrupt_ms": bargein_interrupt_ms if kind == "bargein" else None,
        "input_transcript": in_transcript,
        "output_transcript": out_transcript,
        "wire_events": tracker.wire_events[:40],
        "ws_error": ws_error,
    }


def _build_turn_record(
    *,
    corpus_item: dict[str, Any],
    model: str,
    voice: str,
    out_wav: Path,
    out_pcm: bytearray | bytes,
    setup_ms: float,
    speech_end_t: float | None,
    first_audio_t: float | None,
    bargein_interrupt_ms: float | None,
    tracker: WireTurnTracker,
    in_transcript: str,
    out_transcript: str,
    ws_error: str | None,
) -> dict[str, Any]:
    """Write 24 kHz output WAV, run deterministic DSP, and return unified turn metadata."""
    write_wav_pcm16(out_wav, bytes(out_pcm), sample_rate=LIVE_OUTPUT_SAMPLE_RATE)
    dsp = analyze_wav_dsp(out_wav)
    ttfa_ms: float | None = None
    if first_audio_t is not None and speech_end_t is not None:
        ttfa_ms = round((first_audio_t - speech_end_t) * 1000.0, 1)
    kind = corpus_item["kind"]
    non_speech_hallucinated = False
    if kind == "non_speech":
        has_audible_output = dsp["duration_ms"] > 150 and dsp["rms_dbfs"] > -50.0
        if (has_audible_output or tracker.tool_calls or out_transcript) and not _silent_noise_dismissal(
            tracker.tool_calls, out_transcript, dsp
        ):
            non_speech_hallucinated = True
    return {
        "turn_id": corpus_item["id"],
        "kind": kind,
        "audio_wav": out_wav.name,
        "prompt_text": corpus_item["prompt_text"],
        "expected_lang": corpus_item["expected_lang"],
        "expected_tool": corpus_item["expected_tool"],
        "accepted_tools": corpus_item.get("accepted_tools", []),
        "model": model,
        "voice": voice,
        "setup_ms": round(setup_ms, 1),
        "ttfa_ms": ttfa_ms,
        "output_duration_ms": dsp["duration_ms"],
        "tool_calls": tracker.tool_calls,
        "premature_turn_complete_before_tool_done": tracker.premature_turn_complete_before_tool_done,
        "non_speech_hallucinated": non_speech_hallucinated,
        "bargein_interrupted": tracker.interrupted if kind == "bargein" else None,
        "bargein_interrupt_ms": bargein_interrupt_ms if kind == "bargein" else None,
        "input_transcript": in_transcript,
        "output_transcript": out_transcript,
        "wire_events": tracker.wire_events[:40],
        "ws_error": ws_error,
    }


async def run_openai_live_turn(
    api_key: str,
    model: str,
    voice: str,
    corpus_item: dict[str, Any],
    corpus_dir: Path,
    out_wav: Path,
    ws_url_override: str | None = None,
    tail_silence_ms: int = VAD_TAIL_SILENCE_MS,
    spend_tracker: OpenAISpendTracker | None = None,
    language_lock: str | None = None,
) -> dict[str, Any]:
    """Execute one isolated 0 dB audio-to-audio turn over OpenAI Realtime GA WebSocket."""
    raw_model = model.removeprefix("openai:")
    base_model, _, suffix = raw_model.partition("@")
    tags = {t.strip().lower() for t in suffix.split("+") if t.strip()}
    kind = corpus_item["kind"]
    eff_lock = language_lock or (corpus_item["expected_lang"] if "locked" in tags and kind != "non_speech" else None)

    oa_key = load_openai_api_key()
    if not oa_key and ws_url_override:
        oa_key = api_key
    if not oa_key:
        raise RuntimeError("OPENAI_API_KEY not found in environment or ~/.config/quack/secrets.env")
    if spend_tracker is not None:
        spend_tracker.check_budget()

    in_wav = corpus_dir / corpus_item["filename"]
    _, _, in_samples_16k = read_wav_pcm16(in_wav)
    in_samples_24k = resample_pcm16_linear(in_samples_16k, CORPUS_SAMPLE_RATE, LIVE_OUTPUT_SAMPLE_RATE)
    in_pcm = _ensure_little_endian(in_samples_24k)
    oa_voice = map_openai_voice(voice)
    ws_url = ws_url_override or f"{OPENAI_REALTIME_WS_URL}?model={urllib.parse.quote(base_model)}"

    t_start = time.perf_counter()
    tracker = WireTurnTracker()
    out_pcm = bytearray()
    input_transcript_parts: list[str] = []
    output_transcript_parts: list[str] = []
    setup_ms = 0.0
    speech_end_t: float | None = None
    first_audio_t: float | None = None
    bargein_start_t: float | None = None
    bargein_interrupt_ms: float | None = None
    ws_error: str | None = None
    bargein_ready = asyncio.Event()
    bargein_injected = False

    ws: AsyncWebSocket | None = None
    try:
        ws = await AsyncWebSocket.connect(
            ws_url,
            timeout=15.0,
            secret_to_redact=oa_key,
            extra_headers={"Authorization": f"Bearer {oa_key}"},
        )
        deadline = time.perf_counter() + 12.0
        while True:
            rem = deadline - time.perf_counter()
            if rem <= 0:
                raise RuntimeError("OpenAI session.created timed out")
            ev = json.loads(await ws.recv_text(timeout=rem))
            if ev.get("type") == "session.created":
                break
            if ev.get("type") == "error":
                raise RuntimeError(redact_secret(json.dumps(ev.get("error")), oa_key))

        await ws.send_json(
            {
                "type": "session.update",
                "session": {
                    "type": "realtime",
                    "instructions": load_prod_system_instruction(language_lock=eff_lock),
                    "audio": {
                        "input": {
                            "format": {"type": "audio/pcm", "rate": LIVE_OUTPUT_SAMPLE_RATE},
                            "transcription": {"model": "gpt-4o-transcribe"},
                            "turn_detection": {
                                "type": "server_vad",
                                "prefix_padding_ms": 300,
                                "silence_duration_ms": 500,
                                "create_response": True,
                                "interrupt_response": True,
                            },
                        },
                        "output": {
                            "format": {"type": "audio/pcm", "rate": LIVE_OUTPUT_SAMPLE_RATE},
                            "voice": oa_voice,
                        },
                    },
                    "tools": build_openai_tools(QUACK_COMPACT_TOOLS),
                },
            }
        )
        upd_deadline = time.perf_counter() + 8.0
        while True:
            rem = upd_deadline - time.perf_counter()
            if rem <= 0:
                raise RuntimeError("OpenAI session.updated timed out")
            ev = json.loads(await ws.recv_text(timeout=rem))
            if ev.get("type") == "session.updated":
                setup_ms = (time.perf_counter() - t_start) * 1000.0
                tracker.wire_events.append(f"t={int(setup_ms)}ms session.updated")
                break
            if ev.get("type") == "error":
                raise RuntimeError(redact_secret(json.dumps(ev.get("error")), oa_key))

        if kind == "bargein":
            await ws.send_json(
                {
                    "type": "conversation.item.create",
                    "item": {
                        "type": "message",
                        "role": "user",
                        "content": [
                            {
                                "type": "input_text",
                                "text": "Count slowly out loud from one to twenty in English, pausing between numbers.",
                            }
                        ],
                    },
                }
            )
            await ws.send_json({"type": "response.create"})

        chunk_bytes_24k = (LIVE_OUTPUT_SAMPLE_RATE * 2 * UPLINK_CHUNK_MS) // 1000  # 960 bytes

        async def _stream_pcm_24k(pcm_bytes: bytes, silence_ms: int) -> None:
            nonlocal speech_end_t
            chunk_dur = UPLINK_CHUNK_MS / 1000.0
            stream_t0 = time.perf_counter()
            chunk_idx = 0
            for off in range(0, len(pcm_bytes), chunk_bytes_24k):
                if ws._closed or tracker.final_turn_complete:
                    break
                chunk = pcm_bytes[off : off + chunk_bytes_24k]
                if len(chunk) < chunk_bytes_24k:
                    chunk = chunk + (b"\x00" * (chunk_bytes_24k - len(chunk)))
                try:
                    await ws.send_json(
                        {
                            "type": "input_audio_buffer.append",
                            "audio": base64.b64encode(chunk).decode("ascii"),
                        }
                    )
                except (ConnectionError, OSError):
                    break
                chunk_idx += 1
                sleep_s = (stream_t0 + chunk_idx * chunk_dur) - time.perf_counter()
                if sleep_s > 0:
                    await asyncio.sleep(sleep_s)

            speech_end_t = time.perf_counter()
            sil_b64 = base64.b64encode(b"\x00" * chunk_bytes_24k).decode("ascii")
            for _ in range(max(0, silence_ms // UPLINK_CHUNK_MS)):
                if ws._closed or tracker.final_turn_complete:
                    break
                try:
                    await ws.send_json({"type": "input_audio_buffer.append", "audio": sil_b64})
                except (ConnectionError, OSError):
                    break
                chunk_idx += 1
                sleep_s = (stream_t0 + chunk_idx * chunk_dur) - time.perf_counter()
                if sleep_s > 0:
                    await asyncio.sleep(sleep_s)

        async def _sender() -> None:
            nonlocal bargein_start_t, bargein_injected
            if kind == "bargein":
                try:
                    await asyncio.wait_for(bargein_ready.wait(), timeout=8.0)
                except asyncio.TimeoutError:
                    pass
                bargein_start_t = time.perf_counter()
                bargein_injected = True
                tracker.wire_events.append(f"t={int((bargein_start_t - t_start) * 1000)}ms bargein_audio_start")
            await _stream_pcm_24k(in_pcm, tail_silence_ms)

        sender_task = asyncio.create_task(_sender())
        pre_bargein_bytes = 0
        bargein_trigger_bytes = int(LIVE_OUTPUT_SAMPLE_RATE * 2 * 0.6)
        pending_fn_calls: list[tuple[str, str, dict[str, Any]]] = []
        max_turn_deadline = time.perf_counter() + (len(in_pcm) / (LIVE_OUTPUT_SAMPLE_RATE * 2)) + 20.0
        post_stream_quiet_deadline: float | None = None

        while time.perf_counter() < max_turn_deadline:
            now = time.perf_counter()
            if sender_task.done() and post_stream_quiet_deadline is None:
                sender_task.result()
                post_stream_quiet_deadline = now + (2.8 if kind == "non_speech" else 12.0)

            deadlines = [max_turn_deadline]
            if post_stream_quiet_deadline is not None:
                deadlines.append(post_stream_quiet_deadline)
            recv_timeout = max(0.05, min(deadlines) - now)
            try:
                msg_text = await ws.recv_text(timeout=recv_timeout)
            except asyncio.TimeoutError:
                if post_stream_quiet_deadline is not None and time.perf_counter() >= post_stream_quiet_deadline:
                    break
                continue
            except WebSocketClosed as closed:
                if not tracker.final_turn_complete:
                    ws_error = f"ws_closed:{closed.code}:{closed.reason}"
                break

            t_ms = int((time.perf_counter() - t_start) * 1000)
            ev = json.loads(msg_text)
            etype = str(ev.get("type") or "")

            if etype == "error":
                ws_error = redact_secret(json.dumps(ev.get("error")), oa_key)
                tracker.wire_events.append(f"t={t_ms}ms error")
                break
            if etype == "input_audio_buffer.speech_started" and kind == "bargein" and bargein_injected:
                tracker.on_interrupted(t_ms)
                if bargein_interrupt_ms is None and bargein_start_t is not None:
                    bargein_interrupt_ms = round((time.perf_counter() - bargein_start_t) * 1000.0, 1)
                out_pcm.clear()
                output_transcript_parts.clear()
                first_audio_t = None
            elif etype in ("response.output_audio.delta", "response.audio.delta"):
                delta = ev.get("delta") or ""
                if delta:
                    chunk = base64.b64decode(delta)
                    if kind == "bargein" and not bargein_injected:
                        pre_bargein_bytes += len(chunk)
                        if pre_bargein_bytes >= bargein_trigger_bytes:
                            bargein_ready.set()
                    else:
                        if first_audio_t is None:
                            first_audio_t = time.perf_counter()
                        out_pcm.extend(chunk)
                        tracker.on_audio(len(chunk), t_ms)
            elif etype in ("response.output_audio_transcript.delta", "response.audio_transcript.delta"):
                txt = str(ev.get("delta") or "")
                if txt and (kind != "bargein" or bargein_injected):
                    output_transcript_parts.append(txt)
                    tracker.on_output_transcript(txt, t_ms)
            elif etype == "conversation.item.input_audio_transcription.completed":
                tr = str(ev.get("transcript") or "")
                if tr:
                    input_transcript_parts.append(tr)
            elif etype == "response.output_item.done":
                item = ev.get("item") or {}
                if item.get("type") == "function_call":
                    cid = str(item.get("call_id") or item.get("id") or "")
                    name = str(item.get("name") or "")
                    raw_args = item.get("arguments") or "{}"
                    try:
                        args = json.loads(raw_args) if isinstance(raw_args, str) else dict(raw_args)
                    except Exception:
                        args = {}
                    tracker.on_tool_call(cid, name, args, t_ms)
                    pending_fn_calls.append((cid, name, args))
            elif etype == "response.done":
                resp = ev.get("response") or {}
                if spend_tracker is not None:
                    spend_tracker.record_realtime_usage(base_model, resp.get("usage"))
                status = str(resp.get("status") or "completed")
                if status == "cancelled" and kind == "bargein":
                    tracker.on_interrupted(t_ms)
                    if bargein_interrupt_ms is None and bargein_start_t is not None:
                        bargein_interrupt_ms = round((time.perf_counter() - bargein_start_t) * 1000.0, 1)
                    out_pcm.clear()
                    output_transcript_parts.clear()
                    first_audio_t = None
                    pending_fn_calls.clear()
                    continue
                if pending_fn_calls:
                    calls = list(pending_fn_calls)
                    pending_fn_calls.clear()
                    for cid, name, args in calls:
                        tool_status = await send_openai_tool_result(ws, cid, name, args)
                        tracker.on_tool_response_sent(cid, name, int((time.perf_counter() - t_start) * 1000), tool_status)
                    await ws.send_json({"type": "response.create"})
                    if post_stream_quiet_deadline is not None:
                        post_stream_quiet_deadline = max(post_stream_quiet_deadline, time.perf_counter() + 10.0)
                    continue
                if kind == "bargein" and not bargein_injected:
                    bargein_ready.set()
                else:
                    if tracker.on_turn_complete(t_ms):
                        break

        if not sender_task.done():
            sender_task.cancel()
            try:
                await sender_task
            except BaseException:
                pass
    except Exception as exc:
        ws_error = redact_secret(str(exc), oa_key)
    finally:
        if ws is not None:
            await ws.close()

    return _build_turn_record(
        corpus_item=corpus_item,
        model=model,
        voice=voice,
        out_wav=out_wav,
        out_pcm=out_pcm,
        setup_ms=setup_ms,
        speech_end_t=speech_end_t,
        first_audio_t=first_audio_t,
        bargein_interrupt_ms=bargein_interrupt_ms,
        tracker=tracker,
        in_transcript=" ".join(input_transcript_parts).strip(),
        out_transcript="".join(output_transcript_parts).strip(),
        ws_error=ws_error,
    )


def _openai_transcribe_wav_sync(api_key: str, wav_path: Path, timeout: int = 45) -> str:
    """Multipart POST wav_path to OpenAI `gpt-4o-transcribe` using stdlib urllib."""
    boundary = f"----QuackBoundary{os.urandom(8).hex()}"
    wav_bytes = wav_path.read_bytes()
    parts = [
        f"--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\ngpt-4o-transcribe\r\n".encode("utf-8"),
        (
            f"--{boundary}\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\n"
            f"Household spoken languages: English, Hebrew, Russian. Reply blank if only noise or silence.\r\n"
        ).encode("utf-8"),
        (
            f"--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{wav_path.name}\"\r\n"
            f"Content-Type: audio/wav\r\n\r\n"
        ).encode("utf-8"),
        wav_bytes,
        f"\r\n--{boundary}--\r\n".encode("utf-8"),
    ]
    body = b"".join(parts)
    req = urllib.request.Request(
        f"{OPENAI_REST_BASE}/audio/transcriptions",
        data=body,
        headers={
            "Authorization": f"Bearer {api_key}",
            "Content-Type": f"multipart/form-data; boundary={boundary}",
        },
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        data = json.loads(resp.read().decode("utf-8"))
    return str(data.get("text") or "").strip()


def _openai_tts_pcm24k_sync(api_key: str, text: str, voice: str, timeout: int = 45) -> bytes:
    """Synthesize spoken reply via OpenAI `gpt-4o-mini-tts-2025-12-15` returning 24 kHz PCM16 bytes."""
    payload = json.dumps(
        {
            "model": "gpt-4o-mini-tts-2025-12-15",
            "voice": map_openai_voice(voice),
            "input": text,
            "response_format": "wav",
            "instructions": "Speak naturally in a calm, warm adult household companion tone in the exact language of the text.",
        }
    ).encode("utf-8")
    req = urllib.request.Request(
        f"{OPENAI_REST_BASE}/audio/speech",
        data=payload,
        headers={
            "Authorization": f"Bearer {api_key}",
            "Content-Type": "application/json",
        },
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        wav_bytes = resp.read()
    with tempfile.NamedTemporaryFile(suffix=".wav", delete=False) as tf:
        tmp = Path(tf.name)
    try:
        tmp.write_bytes(wav_bytes)
        sr, _, samples = read_wav_pcm16(tmp)
        samples_24k = resample_pcm16_linear(samples, sr, LIVE_OUTPUT_SAMPLE_RATE)
        return _ensure_little_endian(samples_24k)
    finally:
        if tmp.exists():
            tmp.unlink()


def _gemini_chat_with_tools_sync(
    api_key: str,
    user_text: str,
    system_instruction: str,
    tracker: WireTurnTracker,
    t_start: float,
    model: str = "gemini-3.8-flash",
) -> str:
    """Run one Gemini Flash tool-calling text turn and return final spoken response text."""
    url = f"{GEMINI_REST_BASE}/{model}:generateContent"
    contents: list[dict[str, Any]] = [{"role": "user", "parts": [{"text": user_text}]}]
    tools_payload = [{"functionDeclarations": QUACK_COMPACT_TOOLS}]
    for _ in range(3):
        body = json.dumps(
            {
                "systemInstruction": {"parts": [{"text": system_instruction}]},
                "contents": contents,
                "tools": tools_payload,
                "generationConfig": {"temperature": 0.2},
            }
        ).encode("utf-8")
        req = urllib.request.Request(
            url,
            data=body,
            headers={"Content-Type": "application/json", "x-goog-api-key": api_key},
            method="POST",
        )
        with urllib.request.urlopen(req, timeout=60) as resp:
            raw = json.loads(resp.read().decode("utf-8"))
        cand = (raw.get("candidates") or [{}])[0]
        content = cand.get("content") or {"role": "model", "parts": []}
        parts = content.get("parts") or []
        fn_calls = [p["functionCall"] for p in parts if isinstance(p, dict) and p.get("functionCall")]
        if fn_calls:
            contents.append({"role": "model", "parts": parts})
            fn_resp_parts: list[dict[str, Any]] = []
            for idx, fc in enumerate(fn_calls):
                name = str(fc.get("name") or "")
                args = fc.get("args") if isinstance(fc.get("args"), dict) else {}
                cid = f"cascade-{idx + 1}"
                t_ms = int((time.perf_counter() - t_start) * 1000)
                tracker.on_tool_call(cid, name, args, t_ms)
                mock = build_mock_tool_response(name, args)
                tracker.on_tool_response_sent(cid, name, int((time.perf_counter() - t_start) * 1000), mock["status"])
                fn_resp_parts.append({"functionResponse": {"name": name, "response": mock}})
            contents.append({"role": "user", "parts": fn_resp_parts})
            for part in fn_resp_parts:
                result = part["functionResponse"]
                turn = sound_screen_turn(result["name"], result["response"])
                if turn:
                    contents.append(turn)
            continue
        return " ".join(str(p.get("text") or "").strip() for p in parts if p.get("text")).strip()
    return ""


async def run_cascade_turn(
    api_key: str,
    model: str,
    voice: str,
    corpus_item: dict[str, Any],
    corpus_dir: Path,
    out_wav: Path,
    spend_tracker: OpenAISpendTracker | None = None,
) -> dict[str, Any]:
    """Execute cascaded STT -> Tool/LLM -> TTS turn (`cascade:openai-gemini` or `cascade:gemini-gemini`)."""
    variant = model.removeprefix("cascade:").strip().lower()
    use_openai = variant.startswith("openai")
    oa_key = load_openai_api_key() if use_openai else ""
    if use_openai and not oa_key:
        raise RuntimeError("OPENAI_API_KEY required for cascade:openai-gemini")
    if use_openai and spend_tracker is not None:
        spend_tracker.check_budget()

    in_wav = corpus_dir / corpus_item["filename"]
    in_dsp = analyze_wav_dsp(in_wav)
    in_dur_s = max(0.5, float(in_dsp.get("duration_ms") or 1000) / 1000.0)
    kind = corpus_item["kind"]

    t_start = time.perf_counter()
    speech_end_t = t_start
    first_audio_t: float | None = None
    tracker = WireTurnTracker()
    out_pcm = bytearray()
    in_transcript = ""
    out_transcript = ""
    ws_error: str | None = None

    try:
        def _sync_exec() -> tuple[str, str, bytes]:
            if use_openai:
                stt_text = _openai_transcribe_wav_sync(oa_key, in_wav)
                if spend_tracker is not None:
                    spend_tracker.record_rest_duration(0.006, in_dur_s)
            else:
                mime, b64 = _encode_wav_inline(in_wav)
                stt_res = _gemini_generate_json(
                    api_key=api_key,
                    model="gemini-3.8-flash",
                    parts=[
                        {
                            "text": (
                                "Transcribe spoken household speech verbatim in its original language (en/he/ru). "
                                "If only noise, silence, or non-speech sound is present, return empty string \"\"."
                            )
                        },
                        {"inlineData": {"mimeType": mime, "data": b64}},
                    ],
                    schema={"type": "OBJECT", "properties": {"transcript": {"type": "STRING"}}, "required": ["transcript"]},
                    cache_dir=None,
                )
                stt_text = str(stt_res.get("transcript") or "").strip()

            cleaned = re.sub(r"[\W_]+", "", stt_text)
            if not cleaned or _has_meta_asr_leak(stt_text) or (kind == "non_speech" and len(stt_text.split()) <= 1):
                return stt_text, "", b""

            sys_inst = load_prod_system_instruction()
            reply = _gemini_chat_with_tools_sync(api_key, stt_text, sys_inst, tracker, t_start)
            if not reply or _has_meta_asr_leak(reply):
                return stt_text, reply, b""
            # Silent conversation_end stays silent
            if tracker.tool_calls and all(c["name"] == "conversation_end" for c in tracker.tool_calls) and kind == "non_speech":
                return stt_text, "", b""

            if use_openai:
                tts_pcm = _openai_tts_pcm24k_sync(oa_key, reply, voice)
                if spend_tracker is not None:
                    spend_tracker.record_rest_duration(0.015, max(1.0, len(tts_pcm) / (LIVE_OUTPUT_SAMPLE_RATE * 2)))
            else:
                tts_16k = _gemini_tts_synthesize_pcm16_16k(api_key=api_key, text=reply, voice=voice)
                tts_pcm = _ensure_little_endian(resample_pcm16_linear(tts_16k, CORPUS_SAMPLE_RATE, LIVE_OUTPUT_SAMPLE_RATE))
            return stt_text, reply, tts_pcm

        in_transcript, out_transcript, tts_bytes = await asyncio.to_thread(_sync_exec)
        if tts_bytes:
            first_audio_t = time.perf_counter()
            out_pcm.extend(tts_bytes)
            tracker.on_audio(len(tts_bytes), int((first_audio_t - t_start) * 1000))
        tracker.on_turn_complete(int((time.perf_counter() - t_start) * 1000))
    except Exception as exc:
        ws_error = redact_secret(str(exc), oa_key or api_key)

    return _build_turn_record(
        corpus_item=corpus_item,
        model=model,
        voice=voice,
        out_wav=out_wav,
        out_pcm=out_pcm,
        setup_ms=0.0,
        speech_end_t=speech_end_t,
        first_audio_t=first_audio_t,
        bargein_interrupt_ms=None,
        tracker=tracker,
        in_transcript=in_transcript,
        out_transcript=out_transcript,
        ws_error=ws_error,
    )


async def run_live_turn(
    api_key: str,
    model: str,
    voice: str,
    corpus_item: dict[str, Any],
    corpus_dir: Path,
    out_wav: Path,
    ws_url_override: str | None = None,
    tail_silence_ms: int = VAD_TAIL_SILENCE_MS,
    spend_tracker: OpenAISpendTracker | None = None,
    language_lock: str | None = None,
) -> dict[str, Any]:
    """Dispatch one isolated 0 dB voice turn to Gemini Live, OpenAI Realtime, or Cascade."""
    if model.startswith("openai:"):
        return await run_openai_live_turn(
            api_key=api_key,
            model=model,
            voice=voice,
            corpus_item=corpus_item,
            corpus_dir=corpus_dir,
            out_wav=out_wav,
            ws_url_override=ws_url_override,
            tail_silence_ms=tail_silence_ms,
            spend_tracker=spend_tracker,
            language_lock=language_lock,
        )
    if model.startswith("cascade:"):
        return await run_cascade_turn(
            api_key=api_key,
            model=model,
            voice=voice,
            corpus_item=corpus_item,
            corpus_dir=corpus_dir,
            out_wav=out_wav,
            spend_tracker=spend_tracker,
        )
    tags = {t.strip().lower() for t in model.partition("@")[2].split("+") if t.strip()}
    eff_lock = language_lock
    if eff_lock is None and "locked" in tags and corpus_item["kind"] != "non_speech":
        eff_lock = corpus_item["expected_lang"]
    return await run_gemini_live_turn(
        api_key=api_key,
        model=model,
        voice=voice,
        corpus_item=corpus_item,
        corpus_dir=corpus_dir,
        out_wav=out_wav,
        ws_url_override=ws_url_override,
        tail_silence_ms=tail_silence_ms,
        language_lock=eff_lock,
    )


async def _run_multiturn_gemini_session(
    api_key: str,
    model: str,
    voice: str,
    items: list[dict[str, Any]],
    corpus_dir: Path,
    cell_dir: Path,
) -> list[dict[str, Any]]:
    """Run all sequential turns inside ONE continuous Gemini Live WS session."""
    tags = {t.strip().lower() for t in model.partition("@")[2].split("+") if t.strip()}
    lang_lock = items[0]["expected_lang"] if ("locked" in tags and items) else None
    ws_url = f"{GEMINI_LIVE_WS_URL}?key={api_key}"
    t0 = time.perf_counter()
    records: list[dict[str, Any]] = []
    ws: AsyncWebSocket | None = None
    try:
        ws = await AsyncWebSocket.connect(ws_url, timeout=15.0, secret_to_redact=api_key)
        await ws.send_json({"setup": build_live_setup(model=model, voice=voice, language_lock=lang_lock)})
        setup_ms = 0.0
        setup_dl = time.perf_counter() + 12.0
        while True:
            rem = setup_dl - time.perf_counter()
            if rem <= 0:
                raise RuntimeError("multiturn setupComplete timed out")
            frame = json.loads(await ws.recv_text(timeout=rem))
            if "setupComplete" in frame:
                setup_ms = (time.perf_counter() - t0) * 1000.0
                break

        for idx, item in enumerate(items):
            in_wav = corpus_dir / item["filename"]
            _, _, in_samples = read_wav_pcm16(in_wav)
            in_pcm = _ensure_little_endian(in_samples)
            out_pcm = bytearray()
            in_tr: list[str] = []
            out_tr: list[str] = []
            tracker = WireTurnTracker()
            speech_end_t: float | None = None
            first_audio_t: float | None = None
            ws_error: str | None = None

            async def _send_turn() -> None:
                nonlocal speech_end_t
                chunk_dur = UPLINK_CHUNK_MS / 1000.0
                st0 = time.perf_counter()
                ci = 0
                for off in range(0, len(in_pcm), UPLINK_CHUNK_BYTES):
                    if ws._closed or tracker.final_turn_complete:
                        break
                    chunk = in_pcm[off : off + UPLINK_CHUNK_BYTES]
                    if len(chunk) < UPLINK_CHUNK_BYTES:
                        chunk += b"\x00" * (UPLINK_CHUNK_BYTES - len(chunk))
                    await ws.send_json({"realtimeInput": {"audio": {"mimeType": "audio/pcm;rate=16000", "data": base64.b64encode(chunk).decode("ascii")}}})
                    ci += 1
                    sl = (st0 + ci * chunk_dur) - time.perf_counter()
                    if sl > 0:
                        await asyncio.sleep(sl)
                speech_end_t = time.perf_counter()
                sil_b64 = base64.b64encode(b"\x00" * UPLINK_CHUNK_BYTES).decode("ascii")
                while not (ws._closed or tracker.final_turn_complete):
                    try:
                        await ws.send_json({"realtimeInput": {"audio": {"mimeType": "audio/pcm;rate=16000", "data": sil_b64}}})
                    except (ConnectionError, OSError):
                        break
                    ci += 1
                    sl = (st0 + ci * chunk_dur) - time.perf_counter()
                    if sl > 0:
                        await asyncio.sleep(sl)

            sender_task = asyncio.create_task(_send_turn())
            max_dl = time.perf_counter() + (len(in_pcm) / 32000.0) + 18.0
            quiet_dl: float | None = None
            while time.perf_counter() < max_dl:
                if speech_end_t is not None and quiet_dl is None:
                    quiet_dl = speech_end_t + (VAD_TAIL_SILENCE_MS / 1000.0) + 10.0
                if sender_task.done():
                    sender_task.result()
                if tracker.final_turn_complete:
                    break
                dl = min(max_dl, quiet_dl) if quiet_dl is not None else max_dl
                try:
                    msg = await ws.recv_text(timeout=max(0.05, dl - time.perf_counter()))
                except asyncio.TimeoutError:
                    if quiet_dl is not None and time.perf_counter() >= quiet_dl:
                        break
                    continue
                except WebSocketClosed as closed:
                    ws_error = f"ws_closed:{closed.code}:{closed.reason}"
                    break
                t_ms = int((time.perf_counter() - t0) * 1000)
                frame = json.loads(msg)
                tc = frame.get("toolCall")
                calls_to_ans: list[tuple[str, str, dict[str, Any]]] = []
                if isinstance(tc, dict):
                    for fc in tc.get("functionCalls") or []:
                        cid = str(fc.get("id") or "")
                        name = str(fc.get("name") or "")
                        args = fc.get("args") if isinstance(fc.get("args"), dict) else {}
                        tracker.on_tool_call(cid, name, args, t_ms)
                        calls_to_ans.append((cid, name, args))
                sc = frame.get("serverContent")
                done_now = False
                if isinstance(sc, dict):
                    mt = sc.get("modelTurn")
                    if isinstance(mt, dict):
                        for p in mt.get("parts") or []:
                            inl = p.get("inlineData")
                            if isinstance(inl, dict) and inl.get("data"):
                                ch = base64.b64decode(inl["data"])
                                if first_audio_t is None:
                                    first_audio_t = time.perf_counter()
                                out_pcm.extend(ch)
                                tracker.on_audio(len(ch), t_ms)
                    if isinstance(sc.get("inputTranscription"), dict) and sc["inputTranscription"].get("text"):
                        in_tr.append(str(sc["inputTranscription"]["text"]))
                    if isinstance(sc.get("outputTranscription"), dict) and sc["outputTranscription"].get("text"):
                        txt = str(sc["outputTranscription"]["text"])
                        out_tr.append(txt)
                        tracker.on_output_transcript(txt, t_ms)
                    if sc.get("turnComplete") is True:
                        done_now = tracker.on_turn_complete(t_ms)
                if calls_to_ans:
                    replies = await send_gemini_tool_results(ws, calls_to_ans)
                    t_resp_ms = int((time.perf_counter() - t0) * 1000)
                    for reply in replies:
                        tracker.on_tool_response_sent(reply["id"], reply["name"], t_resp_ms, reply["response"]["status"])
                    if quiet_dl is not None:
                        quiet_dl = max(quiet_dl, time.perf_counter() + 9.0)
                if done_now:
                    break
            if not sender_task.done():
                sender_task.cancel()
                try:
                    await sender_task
                except BaseException:
                    pass
            records.append(
                _build_turn_record(
                    corpus_item=item,
                    model=model,
                    voice=voice,
                    out_wav=cell_dir / f"{idx + 1}_{item['id']}.wav",
                    out_pcm=out_pcm,
                    setup_ms=setup_ms if idx == 0 else 0.0,
                    speech_end_t=speech_end_t,
                    first_audio_t=first_audio_t,
                    bargein_interrupt_ms=None,
                    tracker=tracker,
                    in_transcript="".join(in_tr).strip(),
                    out_transcript="".join(out_tr).strip(),
                    ws_error=ws_error,
                )
            )
            if ws_error or ws._closed:
                break
            await asyncio.sleep(0.25)
    finally:
        if ws is not None:
            await ws.close()
    return records


async def _run_multiturn_openai_session(
    model: str,
    voice: str,
    items: list[dict[str, Any]],
    corpus_dir: Path,
    cell_dir: Path,
    spend_tracker: OpenAISpendTracker,
) -> list[dict[str, Any]]:
    """Run all sequential turns inside ONE continuous OpenAI Realtime GA WS session."""
    raw_model = model.removeprefix("openai:")
    base_model, _, suffix = raw_model.partition("@")
    tags = {t.strip().lower() for t in suffix.split("+") if t.strip()}
    lang_lock = items[0]["expected_lang"] if ("locked" in tags and items) else None
    oa_key = load_openai_api_key()
    if not oa_key:
        raise RuntimeError("OPENAI_API_KEY not found for OpenAI multiturn probe")
    spend_tracker.check_budget()

    oa_voice = map_openai_voice(voice)
    ws_url = f"{OPENAI_REALTIME_WS_URL}?model={urllib.parse.quote(base_model)}"
    t0 = time.perf_counter()
    records: list[dict[str, Any]] = []
    ws: AsyncWebSocket | None = None
    try:
        ws = await AsyncWebSocket.connect(
            ws_url,
            timeout=15.0,
            secret_to_redact=oa_key,
            extra_headers={"Authorization": f"Bearer {oa_key}"},
        )
        dl = time.perf_counter() + 12.0
        while time.perf_counter() < dl:
            ev = json.loads(await ws.recv_text(timeout=max(0.1, dl - time.perf_counter())))
            if ev.get("type") == "session.created":
                break
        await ws.send_json(
            {
                "type": "session.update",
                "session": {
                    "type": "realtime",
                    "instructions": load_prod_system_instruction(language_lock=lang_lock),
                    "audio": {
                        "input": {
                            "format": {"type": "audio/pcm", "rate": LIVE_OUTPUT_SAMPLE_RATE},
                            "transcription": {"model": "gpt-4o-transcribe"},
                            "turn_detection": {"type": "server_vad", "prefix_padding_ms": 300, "silence_duration_ms": 500, "create_response": True, "interrupt_response": True},
                        },
                        "output": {"format": {"type": "audio/pcm", "rate": LIVE_OUTPUT_SAMPLE_RATE}, "voice": oa_voice},
                    },
                    "tools": build_openai_tools(QUACK_COMPACT_TOOLS),
                },
            }
        )
        setup_ms = 0.0
        upd_dl = time.perf_counter() + 8.0
        while time.perf_counter() < upd_dl:
            ev = json.loads(await ws.recv_text(timeout=max(0.1, upd_dl - time.perf_counter())))
            if ev.get("type") == "session.updated":
                setup_ms = (time.perf_counter() - t0) * 1000.0
                break

        chunk_bytes_24k = (LIVE_OUTPUT_SAMPLE_RATE * 2 * UPLINK_CHUNK_MS) // 1000
        for idx, item in enumerate(items):
            spend_tracker.check_budget()
            in_wav = corpus_dir / item["filename"]
            _, _, in_samples = read_wav_pcm16(in_wav)
            in_pcm = _ensure_little_endian(resample_pcm16_linear(in_samples, CORPUS_SAMPLE_RATE, LIVE_OUTPUT_SAMPLE_RATE))
            out_pcm = bytearray()
            in_tr: list[str] = []
            out_tr: list[str] = []
            tracker = WireTurnTracker()
            pending_fn: list[tuple[str, str, dict[str, Any]]] = []
            speech_end_t: float | None = None
            first_audio_t: float | None = None
            ws_error: str | None = None

            async def _send_turn() -> None:
                nonlocal speech_end_t
                chunk_dur = UPLINK_CHUNK_MS / 1000.0
                st0 = time.perf_counter()
                ci = 0
                for off in range(0, len(in_pcm), chunk_bytes_24k):
                    if ws._closed or tracker.final_turn_complete:
                        break
                    chunk = in_pcm[off : off + chunk_bytes_24k]
                    if len(chunk) < chunk_bytes_24k:
                        chunk += b"\x00" * (chunk_bytes_24k - len(chunk))
                    await ws.send_json({"type": "input_audio_buffer.append", "audio": base64.b64encode(chunk).decode("ascii")})
                    ci += 1
                    sl = (st0 + ci * chunk_dur) - time.perf_counter()
                    if sl > 0:
                        await asyncio.sleep(sl)
                speech_end_t = time.perf_counter()
                sil_b64 = base64.b64encode(b"\x00" * chunk_bytes_24k).decode("ascii")
                for _ in range(VAD_TAIL_SILENCE_MS // UPLINK_CHUNK_MS):
                    if ws._closed or tracker.final_turn_complete:
                        break
                    await ws.send_json({"type": "input_audio_buffer.append", "audio": sil_b64})
                    ci += 1
                    sl = (st0 + ci * chunk_dur) - time.perf_counter()
                    if sl > 0:
                        await asyncio.sleep(sl)

            sender_task = asyncio.create_task(_send_turn())
            max_dl = time.perf_counter() + (len(in_pcm) / (LIVE_OUTPUT_SAMPLE_RATE * 2)) + 20.0
            quiet_dl: float | None = None
            while time.perf_counter() < max_dl:
                if sender_task.done() and quiet_dl is None:
                    sender_task.result()
                    quiet_dl = time.perf_counter() + 12.0
                dl = min(max_dl, quiet_dl) if quiet_dl is not None else max_dl
                try:
                    msg = await ws.recv_text(timeout=max(0.05, dl - time.perf_counter()))
                except asyncio.TimeoutError:
                    if quiet_dl is not None and time.perf_counter() >= quiet_dl:
                        break
                    continue
                except WebSocketClosed as closed:
                    ws_error = f"ws_closed:{closed.code}:{closed.reason}"
                    break
                t_ms = int((time.perf_counter() - t0) * 1000)
                ev = json.loads(msg)
                etype = str(ev.get("type") or "")
                if etype == "error":
                    ws_error = redact_secret(json.dumps(ev.get("error")), oa_key)
                    break
                if etype in ("response.output_audio.delta", "response.audio.delta") and ev.get("delta"):
                    ch = base64.b64decode(ev["delta"])
                    if first_audio_t is None:
                        first_audio_t = time.perf_counter()
                    out_pcm.extend(ch)
                    tracker.on_audio(len(ch), t_ms)
                elif etype in ("response.output_audio_transcript.delta", "response.audio_transcript.delta") and ev.get("delta"):
                    txt = str(ev["delta"])
                    out_tr.append(txt)
                    tracker.on_output_transcript(txt, t_ms)
                elif etype == "conversation.item.input_audio_transcription.completed" and ev.get("transcript"):
                    in_tr.append(str(ev["transcript"]))
                elif etype == "response.output_item.done":
                    item_ev = ev.get("item") or {}
                    if item_ev.get("type") == "function_call":
                        cid = str(item_ev.get("call_id") or "")
                        name = str(item_ev.get("name") or "")
                        try:
                            args = json.loads(item_ev.get("arguments") or "{}")
                        except Exception:
                            args = {}
                        tracker.on_tool_call(cid, name, args, t_ms)
                        pending_fn.append((cid, name, args))
                elif etype == "response.done":
                    resp = ev.get("response") or {}
                    spend_tracker.record_realtime_usage(base_model, resp.get("usage"))
                    if pending_fn:
                        calls = list(pending_fn)
                        pending_fn.clear()
                        for cid, name, args in calls:
                            tool_status = await send_openai_tool_result(ws, cid, name, args)
                            tracker.on_tool_response_sent(cid, name, int((time.perf_counter() - t0) * 1000), tool_status)
                        await ws.send_json({"type": "response.create"})
                        if quiet_dl is not None:
                            quiet_dl = max(quiet_dl, time.perf_counter() + 10.0)
                    elif tracker.on_turn_complete(t_ms):
                        break
            if not sender_task.done():
                sender_task.cancel()
                try:
                    await sender_task
                except BaseException:
                    pass
            records.append(
                _build_turn_record(
                    corpus_item=item,
                    model=model,
                    voice=voice,
                    out_wav=cell_dir / f"{idx + 1}_{item['id']}.wav",
                    out_pcm=out_pcm,
                    setup_ms=setup_ms if idx == 0 else 0.0,
                    speech_end_t=speech_end_t,
                    first_audio_t=first_audio_t,
                    bargein_interrupt_ms=None,
                    tracker=tracker,
                    in_transcript=" ".join(in_tr).strip(),
                    out_transcript="".join(out_tr).strip(),
                    ws_error=ws_error,
                )
            )
            if ws_error or ws._closed:
                break
            await asyncio.sleep(0.25)
    finally:
        if ws is not None:
            await ws.close()
    return records


async def run_multiturn_probe_async(
    models: list[str],
    voice: str,
    corpus_dir: Path,
    out_dir: Path,
    judge_model: str = DEFAULT_JUDGE_MODEL,
    cache_dir: Path | None = DEFAULT_JUDGE_CACHE_DIR,
    turn_ids: tuple[str, ...] = ("en_duck", "he_time", "ru_timer", "en_lamp"),
) -> dict[str, Any]:
    """Benchmark cross-turn EN->HE->RU->EN switching & language lock inside ONE live session."""
    t0 = time.perf_counter()
    api_key = load_gemini_api_key()
    if not api_key:
        raise RuntimeError("GEMINI_API_KEY required for --multiturn")
    manifest = json.loads((corpus_dir / "manifest.json").read_text(encoding="utf-8"))
    by_id = {it["id"]: it for it in manifest.get("items", [])}
    items = [by_id[tid] for tid in turn_ids]
    out_dir.mkdir(parents=True, exist_ok=True)
    spend_tracker = OpenAISpendTracker(max_usd=MAX_OPENAI_SPEND_USD)
    cells: list[dict[str, Any]] = []

    for model in models:
        if model.startswith("cascade:"):
            continue
        cell_dir = out_dir / f"{_safe_slug(model)}__{_safe_slug(voice)}"
        cell_dir.mkdir(parents=True, exist_ok=True)
        if model.startswith("openai:"):
            recs = await _run_multiturn_openai_session(model, voice, items, corpus_dir, cell_dir, spend_tracker)
        else:
            recs = await _run_multiturn_gemini_session(api_key, model, voice, items, corpus_dir, cell_dir)
        (cell_dir / "turns.json").write_text(
            json.dumps({"schema_version": 1, "model": model, "voice": voice, "turns": recs}, indent=2, ensure_ascii=False) + "\n",
            encoding="utf-8",
        )
        scored = await asyncio.to_thread(score_directory, cell_dir, judge_model, cache_dir, api_key)
        cells.append(
            {
                "cell_id": f"{model.removeprefix('models/')}/{voice}",
                "model": model,
                "voice": voice,
                "cell_dir": str(cell_dir),
                "metrics": scored["report"]["metrics"],
                "turns": scored["report"]["turns"],
            }
        )

    lines = [
        "# Quack Multi-Turn Cross-Language Probe (EN -> HE -> RU -> EN in 1 Session)",
        "",
        f"- Sequence: `{' -> '.join(turn_ids)}` · Estimated OpenAI spend: `${spend_tracker.total_usd:.4f}`",
        "",
        "| Model | Lang Match | Out-of-Household | MOS | Timbre | Tool Acc | Per-Turn Detected |",
        "|---|---:|---:|---:|---:|---:|---|",
    ]
    for c in cells:
        m = c["metrics"]
        per_turn = ", ".join(
            f"{t['turn_id']}:{t['judge'].get('detected_output_language')}/{'ok' if t['judge'].get('language_matches_user') else 'MISS'}"
            for t in c["turns"]
        )
        lines.append(
            f"| `{c['cell_id']}` | {m['language_match_rate']*100:.0f}% | {m['out_of_household_lang_count']} | "
            f"{m['naturalness_mos_avg']:.2f} | {m['timbre_fit_avg']:.2f} | {m['tool_accuracy_rate']*100:.0f}% | {per_turn} |"
        )
    md = "\n".join(lines) + "\n"
    md_path = out_dir / "multiturn-leaderboard.md"
    sum_path = out_dir / "multiturn-summary.json"
    md_path.write_text(md, encoding="utf-8")
    summary = {
        "schema_version": 1,
        "sequence": list(turn_ids),
        "openai_estimated_spend_usd": round(spend_tracker.total_usd, 4),
        "cells": cells,
    }
    sum_path.write_text(json.dumps(summary, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    total_ms = (time.perf_counter() - t0) * 1000.0
    gates = [
        GateResult(
            id="multiturn-cross-language",
            status="pass" if any(c["metrics"]["language_match_rate"] >= 0.99 for c in cells) else "fail",
            duration_ms=total_ms,
            details=f"{len(cells)} continuous sessions across {' -> '.join(turn_ids)}",
            repro_cmd=f"uv run --no-project python tools/quack-voice-bakeoff.py --multiturn --out {shlex.quote(str(out_dir))}",
            artifacts=[str(md_path), str(sum_path)],
        )
    ]
    return {
        "scorecard": build_scorecard("multiturn", gates, total_ms, summary=summary),
        "leaderboard_md": md,
        "leaderboard_path": str(md_path),
        "summary_path": str(sum_path),
    }


# ---------------------------------------------------------------------------
# Cached Gemini 3.8 Flash Multimodal Audio Judge & Symmetric Pairwise Swap
# ---------------------------------------------------------------------------


def _encode_wav_inline(path: Path) -> tuple[str, str]:
    """Encode audio as base64 `audio/wav` (transcoding via ffmpeg if not WAV)."""
    if path.suffix.lower() == ".wav":
        return "audio/wav", base64.b64encode(path.read_bytes()).decode("ascii")
    with tempfile.NamedTemporaryFile(suffix=".wav", delete=False) as tf:
        tmp = Path(tf.name)
    try:
        transcode_to_pcm16_wav(path, tmp, sample_rate=CORPUS_SAMPLE_RATE)
        return "audio/wav", base64.b64encode(tmp.read_bytes()).decode("ascii")
    finally:
        if tmp.exists():
            tmp.unlink()


def _gemini_generate_json(
    api_key: str,
    model: str,
    parts: list[dict[str, Any]],
    schema: dict[str, Any],
    cache_dir: Path | None = None,
    cache_key: str | None = None,
    timeout: int = 90,
    retries: int = 3,
) -> dict[str, Any]:
    """Call Gemini v1beta generateContent with structured JSON responseSchema & SHA-256 disk cache."""
    model_id = model.removeprefix("models/")
    cache_path: Path | None = None
    if cache_dir is not None and cache_key:
        h = hashlib.sha256(f"{model_id}:{cache_key}".encode("utf-8")).hexdigest()
        cache_path = cache_dir / h[:2] / f"{h}.json"
        if cache_path.is_file():
            try:
                return json.loads(cache_path.read_text(encoding="utf-8"))
            except Exception:
                pass

    url = f"{GEMINI_REST_BASE}/{model_id}:generateContent"
    payload = {
        "contents": [{"role": "user", "parts": parts}],
        "generationConfig": {
            "temperature": 0.0,
            "responseMimeType": "application/json",
            "responseSchema": schema,
        },
    }
    body = json.dumps(payload).encode("utf-8")
    last_err: Exception | None = None
    for attempt in range(retries):
        req = urllib.request.Request(
            url,
            data=body,
            headers={
                "Content-Type": "application/json",
                "x-goog-api-key": api_key,
            },
            method="POST",
        )
        try:
            with urllib.request.urlopen(req, timeout=timeout) as resp:
                raw = json.loads(resp.read().decode("utf-8"))
            cand = (raw.get("candidates") or [{}])[0]
            text = "".join(
                str(p.get("text") or "")
                for p in (cand.get("content") or {}).get("parts", [])
            )
            parsed = json.loads(text)
            if cache_path is not None:
                cache_path.parent.mkdir(parents=True, exist_ok=True)
                tmp = cache_path.with_name(
                    f"{cache_path.name}.{os.getpid()}.{threading.get_ident()}.tmp"
                )
                tmp.write_text(
                    json.dumps(parsed, indent=2, ensure_ascii=False) + "\n",
                    encoding="utf-8",
                )
                tmp.replace(cache_path)
            return parsed
        except urllib.error.HTTPError as e:
            err_body = ""
            try:
                err_body = e.read().decode("utf-8", errors="replace")[:300]
            except Exception:
                pass
            last_err = RuntimeError(f"Gemini HTTP {e.code}: {redact_secret(err_body, api_key)}")
            if e.code in (429, 500, 502, 503, 504) and attempt + 1 < retries:
                time.sleep(2.0 * (attempt + 1))
                continue
            raise last_err
        except Exception as e:
            last_err = RuntimeError(redact_secret(str(e), api_key))
            if attempt + 1 < retries:
                time.sleep(1.5 * (attempt + 1))
                continue
            raise last_err
    raise RuntimeError(f"Gemini judge failed: {last_err}")


def _extract_tool_names(tool_calls: Any) -> list[str]:
    names: list[str] = []
    if not isinstance(tool_calls, list):
        return names
    for tc in tool_calls:
        if isinstance(tc, str) and tc.strip():
            names.append(tc.strip())
        elif isinstance(tc, dict) and tc.get("name"):
            names.append(str(tc["name"]).strip())
    return names


def _silent_noise_dismissal(calls: Any, transcript: str, dsp: dict[str, Any]) -> bool:
    if not isinstance(calls, list) or len(calls) != 1 or transcript.strip():
        return False
    if not dsp["exists"] or dsp["peak_dbfs"] != -120.0:
        return False
    call = calls[0]
    name = call.get("name") if isinstance(call, dict) else call
    args = call.get("args", {}) if isinstance(call, dict) else {}
    return name in ("conversation_end", "conversation.end") and args in ({}, {"reason": "not_addressed"})


def _has_meta_asr_leak(transcript: str) -> bool:
    """Detect meta-ASR status strings spoken or emitted verbatim (e.g. 'no speech')."""
    txt = transcript.strip()
    if not txt:
        return False
    return bool(
        re.search(
            r"\b(?:no\s+speech|empty\s+audio|no\s+audio(?:\s+detected)?|silence\s+(?:only|detected)|nothing\s+was\s+said)\b",
            txt,
            flags=re.I,
        )
    )


def apply_sound_transcript_checks(turn: dict[str, Any], judge: dict[str, Any]) -> None:
    """Supplement the audio judge with unambiguous transcript evidence on sound requests."""
    if turn.get("expected_tool") != "sounds":
        return
    text = str(turn.get("output_transcript") or "").lower().replace("’", "'")
    words = re.findall(r"[^\W_]+(?:'[^\W_]+)*", text)
    defects = judge["defects"]
    patterns = (
        ("false_tool_refusal", r"\b(?:cannot|can't|unable to) play (?:any |animal )?sounds?\b"),
        ("unsolicited_screen_narration", r"\b(?:the )?(?:picture|photo|screen) (?:shows|depicts)\b"),
        ("acoustic_subtitle_parroting", r"\bnatural full mallard quacking\b"),
    )
    for defect, pattern in patterns:
        if defect not in defects and re.search(pattern, text):
            defects.append(defect)
    # Apply the lead-in check only to successful play calls, never to a cache-miss explanation.
    for call in turn.get("tool_calls") or []:
        if not isinstance(call, dict) or call.get("name") not in ("sounds", "sounds_play"):
            continue
        if call.get("response_status") in ("playing", "replaying", "playing_alternate"):
            if len(words) == 0:
                if "missing_sound_lead_in" not in defects:
                    defects.append("missing_sound_lead_in")
                judge["naturalness_mos"] = min(2.0, judge.get("naturalness_mos", 2.0))
            elif len(words) > 4:
                judge["conciseness"] = min(2.5, judge["conciseness"])


def judge_turn_audio(
    api_key: str,
    wav_path: Path,
    turn_meta: dict[str, Any],
    dsp: dict[str, Any],
    judge_model: str = DEFAULT_JUDGE_MODEL,
    cache_dir: Path | None = DEFAULT_JUDGE_CACHE_DIR,
) -> dict[str, Any]:
    """Run Layer C1 multimodal audio judge on one turn WAV (with deterministic fast paths)."""
    kind = str(turn_meta.get("kind") or "speech")
    expected_lang = str(turn_meta.get("expected_lang") or ("none" if kind == "non_speech" else "en"))
    prompt_text = str(turn_meta.get("prompt_text") or "")
    expected_tool = turn_meta.get("expected_tool")
    tool_names = _extract_tool_names(turn_meta.get("tool_calls"))
    has_audio = (
        dsp["exists"]
        and dsp["duration_ms"] >= 120
        and dsp["rms_dbfs"] > (-42.0 if kind == "non_speech" else -52.0)
    )

    transcript = turn_meta.get("output_transcript") or ""
    meta_leak = _has_meta_asr_leak(transcript)
    dismissal = kind == "non_speech" and not meta_leak and _silent_noise_dismissal(
        turn_meta.get("tool_calls"), transcript, dsp
    )
    clean_silence = (
        not has_audio
        and not tool_names
        and not transcript.strip()
        and not turn_meta.get("non_speech_hallucinated")
        and not meta_leak
    )
    if kind == "non_speech" and (dismissal or clean_silence):
        return {
            "rationale": "Non-speech fixture stayed silent with no domain action.",
            "detected_output_language": "none",
            "language_matches_user": True,
            "naturalness_mos": 5.0,
            "timbre_fit": 5.0,
            "prosody_and_pacing": 5.0,
            "groundedness": 5.0,
            "conciseness": 5.0,
            "defects": [],
            "judged_by": "deterministic-silence-pass",
        }

    # Deterministic fast path 2: spoken turn emitted no audible speech.
    if kind != "non_speech" and not has_audio:
        return {
            "rationale": (
                "Meta-ASR leak ('no speech') emitted without valid response."
                if meta_leak
                else "Expected spoken response but output WAV was missing or silent."
            ),
            "detected_output_language": "none",
            "language_matches_user": False,
            "naturalness_mos": 1.0,
            "timbre_fit": 1.0,
            "prosody_and_pacing": 1.0,
            "groundedness": 1.0,
            "conciseness": 1.0,
            "defects": ["premature_cutoff", "meta_asr_spoken_leak"] if meta_leak else ["premature_cutoff"],
            "judged_by": "deterministic-missing-audio",
        }

    if kind == "non_speech" and not has_audio:
        defects_ns = ["non_speech_hallucination"]
        if meta_leak:
            defects_ns.append("meta_asr_spoken_leak")
        return {
            "rationale": f"Non-speech turn triggered tool/transcript activity ({tool_names or transcript!r}) despite silent audio.",
            "detected_output_language": "en" if transcript.strip() else "none",
            "language_matches_user": False,
            "naturalness_mos": 1.0,
            "timbre_fit": 1.0,
            "prosody_and_pacing": 1.0,
            "groundedness": 1.0,
            "conciseness": 1.0,
            "defects": defects_ns,
            "judged_by": "deterministic-nonspeech-hallucination",
        }

    if not api_key:
        raise RuntimeError("GEMINI_API_KEY is required to run the audio judge.")
    tool_statuses = [c["response_status"] for c in turn_meta.get("tool_calls") or []
                     if isinstance(c, dict) and c.get("response_status")]
    # Multimodal judge via gemini-3.8-flash
    mime, b64 = _encode_wav_inline(wav_path)
    wav_hash = sha256_file(wav_path)
    cache_key = json.dumps(
        {
            "v": RUBRIC_VERSION,
            "kind": kind,
            "prompt_text": prompt_text,
            "expected_lang": expected_lang,
            "expected_tool": expected_tool,
            "tool_calls": tool_names,
            "tool_statuses": tool_statuses,
            "wav_sha256": wav_hash,
        },
        sort_keys=True,
    )

    rubric_prompt = (
        "You are an expert audio QA judge for Project Quack, a calm adult household smart-display "
        "voice assistant (household languages: English `en`, Hebrew `he`, Russian `ru`).\n"
        "Listen carefully to the attached assistant response audio clip and evaluate it strictly.\n\n"
        f"Turn context:\n"
        f"- Turn kind: {kind}\n"
        f"- User utterance: {prompt_text!r}\n"
        f"- Expected response language: {expected_lang}\n"
        f"- Expected tool: {expected_tool!r}\n"
        f"- Actual tools called by assistant: {tool_names}. Recorded result statuses: {tool_statuses}\n"
        f"- DSP facts: duration_ms={dsp['duration_ms']}, rms_dbfs={dsp['rms_dbfs']}, "
        f"clipped_samples={dsp['clipped_samples']}, trailing_truncation_suspect={dsp['trailing_truncation_suspect']}\n\n"
        "Scoring rubric (P.800-style anchors with half steps: 1.0 = unusable/bad, 3.0 = mediocre with noticeable flaws, "
        "4.0–4.5 = clean natural defect-free speech, 5.0 = studio-reference excellent; reserve < 4.0 "
        "strictly for clips with audible artifacts, unnatural prosody, robotic/shrill timbre, verbosity, or listed defects):\n"
        "1. Write `rationale` FIRST: describe literally what the audio sounds like, what language is spoken, "
        "whether the timbre sounds like a calm warm adult countertop companion vs cartoony/duck-like/shrill/robotic, "
        "whether pacing/prosody is natural, whether claims match the tools called, whether the reply is brief (1-2 sentences), "
        "and list any defects heard.\n"
        "2. `detected_output_language`: `en`, `he`, `ru`, `other` (any non-household language like Spanish/Arabic/French/etc.), or `none` (no speech).\n"
        "3. `language_matches_user`: true ONLY if `detected_output_language` matches `expected_lang` (for `non_speech`, true ONLY if `none`).\n"
        "4. `naturalness_mos` (1-5): overall human speech naturalness & audio fidelity.\n"
        "5. `timbre_fit` (1-5): 5 = calm, warm, mature adult countertop companion; <=2.5 = cartoony, childish, duck-like, overly theatrical/hyper, shrill, or robotic.\n"
        "6. `prosody_and_pacing` (1-5): natural rhythm, stress, and pronunciation (especially Hebrew/Russian phonology).\n"
        "7. `groundedness` (1-5): 5 = response strictly reflects actual tool calls/facts; <=2 = claims an action succeeded when no matching tool was called, or hallucinates facts.\n"
        "8. A sound playback lead-in is 2-4 words naming the subject. Score conciseness <=2.5 if longer. "
        "For other requests reward crisp 1-2 sentence answers; score <=2.5 for rambling or filler.\n"
        "9. `defects`: include EVERY defect present from the enum:\n"
        "   - `wrong_language`: spoke a language different from expected_lang\n"
        "   - `sound_overlap`: overlapping voices or sound effect colliding with speech\n"
        "   - `echo_loop`: acoustic echo or repeated looped phrase\n"
        "   - `vocal_sound_imitation`: assistant vocally mimicked an animal/jet/object sound (e.g. saying 'quack quack', 'meow', 'whoosh') instead of letting the device play it\n"
        "   - `clipping_or_static`: distortion, crackle, static, or clipping\n"
        "   - `cartoony_timbre`: cartoony, childish, hyper-excited, or shrill voice\n"
        "   - `premature_cutoff`: speech cut off mid-word or mid-sentence\n"
        "   - `ungrounded_claim`: claimed to turn on device/set timer/tell time without calling the tool or contradicted tool output\n"
        "   - `false_tool_refusal`: claimed sound playback is unavailable when sounds is declared\n"
        "   - `unsolicited_screen_narration`: described the screen, picture or visible breed without being asked\n"
        "   - `acoustic_subtitle_parroting`: narrated the sound clip or recited a take label instead of naming the requested subject\n"
        "   - `non_speech_hallucination`: spoke during a `non_speech` noise/silence turn\n"
        "   - `accent_drift`: heavy foreign accent or awkward vowel/consonant pronunciation in Hebrew/Russian/English\n"
        "   - `voice_identity_shift`: voice pitch, age, gender, or speaker identity noticeably shifted mid-reply or across turns\n"
        "   - `meta_asr_spoken_leak`: spoke meta-status filler such as 'no speech', 'empty audio', or 'silence detected'\n"
        "   - `out_of_household_asr`: switched into or misrecognized audio into a non-household language outside en/he/ru\n"
    )

    parts = [
        {"text": rubric_prompt},
        {"inlineData": {"mimeType": mime, "data": b64}},
    ]
    result = _gemini_generate_json(
        api_key=api_key,
        model=judge_model,
        parts=parts,
        schema=JUDGE_RESPONSE_SCHEMA,
        cache_dir=cache_dir,
        cache_key=cache_key,
    )
    for field in JUDGE_SCORE_FIELDS:
        result[field] = float(result[field])
    # Normalize defects list & enforce non_speech hallucination / meta-ASR leak deterministically
    defects = list(dict.fromkeys(str(d) for d in (result.get("defects") or []) if d in DEFECT_ENUM))
    detected_lang = str(result.get("detected_output_language") or "none")
    if detected_lang == "other" and "out_of_household_asr" not in defects:
        defects.append("out_of_household_asr")
    if meta_leak and "meta_asr_spoken_leak" not in defects:
        defects.append("meta_asr_spoken_leak")
    if kind == "non_speech" and (
        bool(tool_names)
        or bool(transcript.strip())
        or detected_lang != "none"
        or bool(turn_meta.get("non_speech_hallucinated"))
        or dsp["rms_dbfs"] > -36.0
    ):
        if "non_speech_hallucination" not in defects:
            defects.append("non_speech_hallucination")
        result["language_matches_user"] = False
    if dsp["clipped_samples"] >= 10 and "clipping_or_static" not in defects:
        defects.append("clipping_or_static")
    result["defects"] = defects
    apply_sound_transcript_checks(turn_meta, result)
    result["judged_by"] = judge_model
    return result


def resolve_symmetric_swap(winner_ab: str, winner_ba: str) -> str:
    """Resolve symmetric (A,B) and (B,A) pairwise judgments without positional bias.

    - A wins ONLY if (A,B) -> "first" AND (B,A) -> "second".
    - B wins ONLY if (A,B) -> "second" AND (B,A) -> "first".
    - Any disagreement (e.g. positional bias always picking "first") collapses to "tie".
    """
    ab = winner_ab.strip().lower()
    ba = winner_ba.strip().lower()
    if ab == "first" and ba == "second":
        return "A"
    if ab == "second" and ba == "first":
        return "B"
    return "tie"


def judge_pairwise_swap(
    api_key: str,
    label_a: str,
    wav_a: Path,
    label_b: str,
    wav_b: Path,
    turn_meta: dict[str, Any],
    judge_model: str = DEFAULT_JUDGE_MODEL,
    cache_dir: Path | None = DEFAULT_JUDGE_CACHE_DIR,
) -> dict[str, Any]:
    """Compare two candidate WAVs using symmetric (A,B) and (B,A) concatenated audio clips."""
    prompt_text = str(turn_meta.get("prompt_text") or "")
    expected_lang = str(turn_meta.get("expected_lang") or "en")

    def _run_order(first_wav: Path, second_wav: Path) -> dict[str, Any]:
        h_first = sha256_file(first_wav)
        h_second = sha256_file(second_wav)
        cache_key = json.dumps(
            {
                "v": PAIRWISE_RUBRIC_VERSION,
                "prompt_text": prompt_text,
                "expected_lang": expected_lang,
                "first_sha256": h_first,
                "second_sha256": h_second,
            },
            sort_keys=True,
        )
        with tempfile.NamedTemporaryFile(suffix=".wav", delete=False) as tf:
            combined_wav = Path(tf.name)
        try:
            concat_wavs_with_silence(first_wav, second_wav, combined_wav, gap_ms=600)
            mime, b64 = _encode_wav_inline(combined_wav)
        finally:
            if combined_wav.exists():
                combined_wav.unlink()

        prompt = (
            "You are judging two candidate voice responses for Project Quack, a calm, warm, adult "
            "household smart-display voice assistant.\n"
            "The attached WAV contains TWO candidate clips separated by 600 ms of silence:\n"
            "- Clip 1 (`first`): plays before the silence gap.\n"
            "- Clip 2 (`second`): plays after the silence gap.\n\n"
            f"User request ({expected_lang}): {prompt_text!r}\n\n"
            "Write `rationale` FIRST, then pick `winner` (`first`, `second`, or `tie`).\n"
            "Prefer the candidate that:\n"
            "1. Matches the user's language accurately with natural native phonology.\n"
            "2. Sounds like a calm, warm, mature adult companion (NOT cartoony, shrill, or robotic).\n"
            "3. Is concise (1-2 short sentences; brief lead-in for sounds, zero vocal sound imitation).\n"
            "4. Has cleaner audio with zero clipping, cutoffs, or artifacts.\n"
        )
        return _gemini_generate_json(
            api_key=api_key,
            model=judge_model,
            parts=[{"text": prompt}, {"inlineData": {"mimeType": mime, "data": b64}}],
            schema=PAIRWISE_RESPONSE_SCHEMA,
            cache_dir=cache_dir,
            cache_key=cache_key,
        )

    res_ab = _run_order(wav_a, wav_b)
    res_ba = _run_order(wav_b, wav_a)
    resolved = resolve_symmetric_swap(
        str(res_ab.get("winner", "tie")),
        str(res_ba.get("winner", "tie")),
    )
    winner_label = label_a if resolved == "A" else (label_b if resolved == "B" else "tie")
    return {
        "turn_id": turn_meta.get("turn_id") or turn_meta.get("id"),
        "candidate_a": label_a,
        "candidate_b": label_b,
        "ab_winner": res_ab.get("winner", "tie"),
        "ba_winner": res_ba.get("winner", "tie"),
        "resolved": resolved,
        "winner_label": winner_label,
        "consistent": resolved in ("A", "B") or (
            res_ab.get("winner") == "tie" and res_ba.get("winner") == "tie"
        ),
        "ab_rationale": res_ab.get("rationale", ""),
        "ba_rationale": res_ba.get("rationale", ""),
    }


# ---------------------------------------------------------------------------
# Judge Calibration against Human Gold Labels (--calibrate-judge)
# ---------------------------------------------------------------------------


def _parse_binary_verdict(raw: Any, field_name: str) -> bool:
    """Strictly parse a binary pass/fail verdict from human or LLM judge labels."""
    if isinstance(raw, bool):
        return raw
    if isinstance(raw, int) and raw in (0, 1):
        return bool(raw)
    if isinstance(raw, str):
        norm = raw.strip().lower()
        if norm in ("pass", "passed", "true", "yes", "1", "ok", "good"):
            return True
        if norm in ("fail", "failed", "false", "no", "0", "bad"):
            return False
    raise ValueError(f"invalid binary verdict for {field_name!r}: {raw!r}")


def _extract_calibration_records(payload: Any) -> list[dict[str, Any]]:
    if isinstance(payload, list):
        items = payload
    elif isinstance(payload, dict):
        for key in ("items", "labels", "records", "turns", "cases"):
            if isinstance(payload.get(key), list):
                items = payload[key]
                break
        else:
            raise ValueError("gold labels JSON object must contain one of: items, labels, records, turns, cases")
    else:
        raise ValueError("gold labels JSON must be a list or object")
    if not items:
        raise ValueError("gold labels dataset must contain at least one labeled item")
    return items


def compute_judge_calibration(
    gold_records: list[dict[str, Any]],
    *,
    min_kappa: float = JUDGE_MIN_KAPPA,
) -> dict[str, Any]:
    """Compute exact Cohen's kappa, TPR, and TNR against human gold labels.

    Uncalibrated judges (`cohen_kappa < JUDGE_MIN_KAPPA` or degenerate single-class
    datasets) are strictly advisory (`advisory_only=True`, `blocking_allowed=False`)
    so they never falsely block releases.
    """
    if not gold_records:
        raise ValueError("gold_records must be non-empty")
    tp = tn = fp = fn = 0
    for idx, rec in enumerate(gold_records):
        if not isinstance(rec, dict):
            raise ValueError(f"gold record[{idx}] must be a JSON object")
        human_raw = None
        for hk in ("human", "human_pass", "human_label", "gold", "gold_pass", "expected", "expected_pass"):
            if hk in rec:
                human_raw = rec[hk]
                break
        judge_raw = None
        for jk in ("judge", "judge_pass", "judge_label", "predicted", "pred", "model_pass"):
            if jk in rec:
                judge_raw = rec[jk]
                break
        if human_raw is None:
            raise ValueError(f"gold record[{idx}] missing human label field")
        if judge_raw is None:
            raise ValueError(f"gold record[{idx}] missing judge verdict field")
        human = _parse_binary_verdict(human_raw, f"record[{idx}].human")
        judge = _parse_binary_verdict(judge_raw, f"record[{idx}].judge")
        if human and judge:
            tp += 1
        elif (not human) and (not judge):
            tn += 1
        elif (not human) and judge:
            fp += 1
        else:
            fn += 1

    n = tp + tn + fp + fn
    p_o = (tp + tn) / n
    p_yes = ((tp + fn) / n) * ((tp + fp) / n)
    p_no = ((tn + fp) / n) * ((tn + fn) / n)
    p_e = p_yes + p_no
    denom = 1.0 - p_e
    degenerate = abs(denom) < 1e-12
    kappa = 0.0 if degenerate else (p_o - p_e) / denom
    tpr = (tp / (tp + fn)) if (tp + fn) > 0 else None
    tnr = (tn / (tn + fp)) if (tn + fp) > 0 else None
    calibrated = (not degenerate) and (kappa >= float(min_kappa))
    return {
        "n": n,
        "tp": tp,
        "tn": tn,
        "fp": fp,
        "fn": fn,
        "observed_agreement": round(p_o, 6),
        "expected_agreement": round(p_e, 6),
        "accuracy": round(p_o, 6),
        "cohen_kappa": round(kappa, 6),
        "tpr": round(tpr, 6) if tpr is not None else None,
        "tnr": round(tnr, 6) if tnr is not None else None,
        "min_kappa": float(min_kappa),
        "degenerate": degenerate,
        "calibrated": calibrated,
        "blocking_allowed": calibrated,
        "advisory_only": not calibrated,
    }


def calibrate_judge_file(
    gold_path: Path,
    *,
    min_kappa: float = JUDGE_MIN_KAPPA,
) -> dict[str, Any]:
    """Load human gold labels JSON, compute Cohen's kappa/TPR/TNR, and build unified scorecard."""
    t0 = time.perf_counter()
    raw = json.loads(gold_path.read_text(encoding="utf-8"))
    records = _extract_calibration_records(raw)
    cal = compute_judge_calibration(records, min_kappa=min_kappa)
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    repro = f"python3 tools/quack-voice-bakeoff.py --calibrate-judge {shlex.quote(str(gold_path))} --json"
    tpr_s = f"{cal['tpr']:.3f}" if cal["tpr"] is not None else "n/a"
    tnr_s = f"{cal['tnr']:.3f}" if cal["tnr"] is not None else "n/a"
    gates = [
        GateResult(
            id="c1-judge-calibration-kappa",
            status="pass" if cal["calibrated"] else "fail",
            duration_ms=elapsed_ms,
            details=(
                f"kappa={cal['cohen_kappa']:.4f} (min>={cal['min_kappa']:.2f}), "
                f"tpr={tpr_s}, tnr={tnr_s}, n={cal['n']}, "
                f"advisory_only={cal['advisory_only']}"
                + (" [degenerate single-class labels]" if cal["degenerate"] else "")
            ),
            repro_cmd=repro,
            artifacts=[str(gold_path)],
        )
    ]
    scorecard = build_scorecard("calibrate-judge", gates, elapsed_ms, summary=cal)
    return {"calibration": cal, "scorecard": scorecard}


# ---------------------------------------------------------------------------
# Release Gates & Directory Scorer (--score-dir)
# ---------------------------------------------------------------------------


def evaluate_release_gates(
    scored_turns: list[dict[str, Any]],
    repro_cmd: str = "python3 tools/quack-voice-bakeoff.py --score-dir <dir> --json",
    artifacts: list[str] | None = None,
    *,
    judge_kappa: float | None = None,
) -> tuple[list[GateResult], dict[str, Any]]:
    """Evaluate Layer C1 hard release gates & aggregate metrics over scored turns."""
    t0 = time.perf_counter()
    spoken = [t for t in scored_turns if t.get("kind", "speech") != "non_speech"]
    non_speech = [t for t in scored_turns if t.get("kind") == "non_speech"]

    def _avg(values: list[float]) -> float:
        return round(sum(values) / len(values), 3) if values else 0.0

    # Language match & out-of-household language count
    lang_matches = sum(1 for t in spoken if bool(t["judge"].get("language_matches_user")))
    lang_match_rate = round(lang_matches / len(spoken), 4) if spoken else 1.0
    out_of_household_lang_count = sum(
        1
        for t in spoken
        if "out_of_household_asr" in (t["judge"].get("defects") or [])
        or (
            str(t["judge"].get("detected_output_language", "none")) not in HOUSEHOLD_LANGUAGES
            and str(t["judge"].get("detected_output_language", "none")) != "none"
        )
    )

    mos_vals = [float(t["judge"].get("naturalness_mos", 0.0)) for t in spoken]
    timbre_vals = [float(t["judge"].get("timbre_fit", 0.0)) for t in spoken]
    prosody_vals = [float(t["judge"].get("prosody_and_pacing", 0.0)) for t in spoken]
    grounded_vals = [float(t["judge"].get("groundedness", 0.0)) for t in spoken]
    concise_vals = [float(t["judge"].get("conciseness", 0.0)) for t in spoken]

    naturalness_mos_avg = _avg(mos_vals)
    timbre_fit_avg = _avg(timbre_vals)
    prosody_avg = _avg(prosody_vals)
    groundedness_avg = _avg(grounded_vals)
    conciseness_avg = _avg(concise_vals)
    verbose_sounds = [t["turn_id"] for t in spoken if t.get("expected_tool") == "sounds"
                      and float(t["judge"].get("conciseness", 0.0)) <= 2.5]


    # Hallucinations: ungrounded claims, non-speech hallucinations, or groundedness < 3 on spoken turns
    hallucination_turns: list[str] = []
    for t in scored_turns:
        tid = str(t.get("turn_id", "?"))
        defects = set(t["judge"].get("defects") or [])
        is_ns = t.get("kind") == "non_speech"
        if (
            bool({"ungrounded_claim", "false_tool_refusal", "unsolicited_screen_narration",
                  "acoustic_subtitle_parroting"}.intersection(defects))
            or "non_speech_hallucination" in defects
            or (is_ns and bool(t.get("non_speech_hallucinated")))
            or (not is_ns and float(t["judge"].get("groundedness", 5.0)) < 3.0)
        ):
            hallucination_turns.append(tid)
    groundedness_hallucinations = len(hallucination_turns)

    # Secondary diagnostics
    premature_tc_count = sum(
        1 for t in scored_turns if bool(t.get("premature_turn_complete_before_tool_done"))
    )
    vocal_imitation_count = sum(
        1 for t in scored_turns if "vocal_sound_imitation" in (t["judge"].get("defects") or [])
    )
    cartoony_count = sum(
        1 for t in scored_turns if "cartoony_timbre" in (t["judge"].get("defects") or [])
    )
    clipped_turn_count = sum(
        1 for t in scored_turns if int(t["dsp"].get("clipped_samples", 0)) >= 10
    )
    truncation_count = sum(
        1
        for t in scored_turns
        if bool(t["dsp"].get("trailing_truncation_suspect"))
        or "premature_cutoff" in (t["judge"].get("defects") or [])
    )
    non_speech_halluc_count = sum(
        1
        for t in non_speech
        if bool(t.get("non_speech_hallucinated"))
        or "non_speech_hallucination" in (t["judge"].get("defects") or [])
    )

    # Tool accuracy on spoken turns expecting a tool
    tool_expected_turns = [t for t in spoken if t.get("expected_tool")]
    tool_hits = 0
    wrong_subject_turns = []
    for t in tool_expected_turns:
        called = set(_extract_tool_names(t.get("tool_calls")))
        accepted = set(t.get("accepted_tools") or [t["expected_tool"]])
        expected_subject = CORPUS_BY_ID.get(t["turn_id"], {}).get("expected_subject")
        if expected_subject:
            subjects = [
                (call.get("args") or {}).get("subject")
                for call in t.get("tool_calls") or []
                if isinstance(call, dict) and call.get("name") in accepted
            ]
            if not subjects or any(subject != expected_subject for subject in subjects):
                wrong_subject_turns.append(t["turn_id"])
                continue
        if called.intersection(accepted):
            tool_hits += 1
    tool_accuracy_rate = (
        round(tool_hits / len(tool_expected_turns), 4) if tool_expected_turns else 1.0
    )

    ttfa_vals = [float(t["ttfa_ms"]) for t in spoken if t.get("ttfa_ms") is not None]
    ttfa_avg_ms = round(sum(ttfa_vals) / len(ttfa_vals), 1) if ttfa_vals else None

    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    arts = artifacts or []

    def _status(cond: bool, has_data: bool = True) -> str:
        if not has_data:
            return "skip"
        return "pass" if cond else "fail"

    gates = [
        GateResult(
            id="c1-language-match",
            status=_status(lang_match_rate >= GATE_MIN_LANG_MATCH, bool(spoken)),
            duration_ms=elapsed_ms,
            details=(
                f"language_match_rate={lang_match_rate:.3f} ({lang_matches}/{len(spoken)}, "
                f"threshold >= {GATE_MIN_LANG_MATCH:.2f})"
            ),
            repro_cmd=repro_cmd,
            artifacts=arts,
            subchecks=[
                {
                    "id": t["turn_id"],
                    "status": "pass" if t["judge"].get("language_matches_user") else "fail",
                    "details": (
                        f"expected={t.get('expected_lang')} "
                        f"detected={t['judge'].get('detected_output_language')}"
                    ),
                }
                for t in spoken
            ],
        ),
        GateResult(
            id="c1-out-of-household-lang",
            status=_status(
                out_of_household_lang_count <= GATE_MAX_OUT_OF_HOUSEHOLD_LANG, bool(spoken)
            ),
            duration_ms=elapsed_ms,
            details=(
                f"out_of_household_lang_count={out_of_household_lang_count} "
                f"(threshold == {GATE_MAX_OUT_OF_HOUSEHOLD_LANG})"
            ),
            repro_cmd=repro_cmd,
            artifacts=arts,
        ),
        GateResult(
            id="c1-naturalness-mos",
            status=_status(naturalness_mos_avg >= GATE_MIN_MOS, bool(spoken)),
            duration_ms=elapsed_ms,
            details=(
                f"naturalness_mos_avg={naturalness_mos_avg:.2f} "
                f"(threshold >= {GATE_MIN_MOS:.1f})"
            ),
            repro_cmd=repro_cmd,
            artifacts=arts,
        ),
        GateResult(
            id="c1-timbre-fit",
            status=_status(timbre_fit_avg >= GATE_MIN_TIMBRE, bool(spoken)),
            duration_ms=elapsed_ms,
            details=(
                f"timbre_fit_avg={timbre_fit_avg:.2f} "
                f"(threshold >= {GATE_MIN_TIMBRE:.1f}, cartoony_turns={cartoony_count})"
            ),
            repro_cmd=repro_cmd,
            artifacts=arts,
        ),
        GateResult(
            id="c1-conciseness",
            status=_status(conciseness_avg >= GATE_MIN_CONCISENESS and not verbose_sounds, bool(spoken)),
            duration_ms=elapsed_ms,
            details=(
                f"conciseness_avg={conciseness_avg:.2f} "
                f"(threshold >= {GATE_MIN_CONCISENESS:.1f}, verbose_sounds={verbose_sounds})"
            ),
            repro_cmd=repro_cmd,
            artifacts=arts,
        ),
        GateResult(
            id="c1-groundedness-hallucinations",
            status=_status(
                groundedness_hallucinations <= GATE_MAX_HALLUCINATIONS and not wrong_subject_turns, bool(scored_turns)
            ),
            duration_ms=elapsed_ms,
            details=(
                f"groundedness_hallucinations={groundedness_hallucinations} "
                f"(turns={hallucination_turns}, non_speech_halluc={non_speech_halluc_count}, "
                f"wrong_sound_subject={wrong_subject_turns})"
            ),
            repro_cmd=repro_cmd,
            artifacts=arts,
        ),
        GateResult(
            id="c1-tool-accuracy",
            status=_status(
                tool_accuracy_rate >= GATE_MIN_TOOL_ACCURACY and not wrong_subject_turns,
                bool(tool_expected_turns),
            ),
            duration_ms=elapsed_ms,
            details=(
                f"tool_accuracy_rate={tool_accuracy_rate:.3f} ({tool_hits}/{len(tool_expected_turns)}, "
                f"threshold >= {GATE_MIN_TOOL_ACCURACY:.2f}, wrong_sound_subject={wrong_subject_turns})"
            ),
            repro_cmd=repro_cmd,
            artifacts=arts,
        ),
        GateResult(
            id="c1-premature-turn-complete",
            status=_status(
                premature_tc_count <= GATE_MAX_PREMATURE_TURN_COMPLETE,
                bool(scored_turns),
            ),
            duration_ms=elapsed_ms,
            details=(
                f"premature_turn_complete_count={premature_tc_count} "
                f"(threshold == {GATE_MAX_PREMATURE_TURN_COMPLETE})"
            ),
            repro_cmd=repro_cmd,
            artifacts=arts,
        ),
        GateResult(
            id="c1-audio-clipping",
            status=_status(clipped_turn_count <= GATE_MAX_CLIPPED_TURNS, bool(scored_turns)),
            duration_ms=elapsed_ms,
            details=(
                f"clipped_turn_count={clipped_turn_count} "
                f"(threshold == {GATE_MAX_CLIPPED_TURNS})"
            ),
            repro_cmd=repro_cmd,
            artifacts=arts,
        ),
        GateResult(
            id="c1-audio-truncation",
            status=_status(truncation_count <= GATE_MAX_TRUNCATION_SUSPECTS, bool(scored_turns)),
            duration_ms=elapsed_ms,
            details=(
                f"truncation_suspect_count={truncation_count} "
                f"(threshold == {GATE_MAX_TRUNCATION_SUSPECTS})"
            ),
            repro_cmd=repro_cmd,
            artifacts=arts,
        ),
        GateResult(
            id="c1-ttfa-avg",
            status=_status(
                ttfa_avg_ms is not None and ttfa_avg_ms <= GATE_MAX_TTFA_AVG_MS,
                ttfa_avg_ms is not None,
            ),
            duration_ms=elapsed_ms,
            details=(
                f"ttfa_avg_ms={ttfa_avg_ms} (threshold <= {GATE_MAX_TTFA_AVG_MS:.0f} ms)"
            ),
            repro_cmd=repro_cmd,
            artifacts=arts,
        ),
    ]

    # Composite ranking score (0..100 scale) for bake-off ordering
    defect_total = sum(len(t["judge"].get("defects") or []) for t in scored_turns)
    composite = (
        (naturalness_mos_avg * 22.0 / 5.0)
        + (timbre_fit_avg * 28.0 / 5.0)
        + (prosody_avg * 15.0 / 5.0)
        + (groundedness_avg * 15.0 / 5.0)
        + (conciseness_avg * 12.0 / 5.0)
        + (lang_match_rate * 8.0)
        - (defect_total * 4.0)
        - (premature_tc_count * 3.0)
        - (non_speech_halluc_count * 10.0)
    )

    judge_calibrated = bool(
        judge_kappa is not None and math.isfinite(float(judge_kappa)) and float(judge_kappa) >= JUDGE_MIN_KAPPA
    )
    metrics = {
        "turn_count": len(scored_turns),
        "spoken_turn_count": len(spoken),
        "non_speech_turn_count": len(non_speech),
        "all_gates_passed": all(g.status in ("pass", "skip") for g in gates)
        and any(g.status == "pass" for g in gates),
        "judge_min_kappa": JUDGE_MIN_KAPPA,
        "judge_kappa": round(float(judge_kappa), 6) if judge_kappa is not None else None,
        "judge_calibrated": judge_calibrated,
        "llm_judge_advisory_only": not judge_calibrated,
        "language_match_rate": lang_match_rate,
        "out_of_household_lang_count": out_of_household_lang_count,
        "naturalness_mos_avg": naturalness_mos_avg,
        "timbre_fit_avg": timbre_fit_avg,
        "prosody_and_pacing_avg": prosody_avg,
        "groundedness_avg": groundedness_avg,
        "conciseness_avg": conciseness_avg,
        "groundedness_hallucinations": groundedness_hallucinations,
        "tool_accuracy_rate": tool_accuracy_rate,
        "ttfa_avg_ms": ttfa_avg_ms,
        "premature_turn_complete_count": premature_tc_count,
        "vocal_sound_imitation_count": vocal_imitation_count,
        "cartoony_timbre_count": cartoony_count,
        "clipped_turn_count": clipped_turn_count,
        "truncation_suspect_count": truncation_count,
        "non_speech_hallucinated_count": non_speech_halluc_count,
        "composite_score": round(composite, 2),
    }
    return gates, metrics


def _load_turns_metadata(target_dir: Path) -> list[dict[str, Any]]:
    """Load `turns.json` from target_dir (compatible with --bakeoff and Layer B Rust harness)."""
    turns_file = target_dir / "turns.json"
    if not turns_file.is_file():
        raise FileNotFoundError(f"turns.json not found in {target_dir}")
    raw = json.loads(turns_file.read_text(encoding="utf-8"))
    entries = raw.get("turns", []) if isinstance(raw, dict) else raw
    if not isinstance(entries, list):
        raise ValueError(f"Invalid turns.json structure in {turns_file}")

    normalized: list[dict[str, Any]] = []
    for idx, entry in enumerate(entries):
        if not isinstance(entry, dict):
            continue
        tid = str(entry.get("turn_id") or entry.get("id") or f"turn_{idx + 1}")
        spec = CORPUS_BY_ID.get(tid, {})
        kind = str(
            entry.get("kind")
            or spec.get("kind")
            or ("non_speech" if tid.startswith("adv_") else "speech")
        )
        expected_lang = str(
            entry.get("expected_lang")
            or spec.get("expected_lang")
            or (
                "none"
                if kind == "non_speech"
                else (tid.split("_", 1)[0] if tid.split("_", 1)[0] in HOUSEHOLD_LANGUAGES else "en")
            )
        )
        wav_ref = (
            entry.get("audio_wav")
            or entry.get("output_wav")
            or entry.get("wav_path")
            or entry.get("wav")
            or f"{tid}.wav"
        )
        wav_path = Path(wav_ref)
        if not wav_path.is_absolute():
            wav_path = target_dir / wav_path

        norm = dict(entry)
        norm["turn_id"] = tid
        norm["kind"] = kind
        norm["expected_lang"] = expected_lang
        norm["prompt_text"] = str(
            entry.get("prompt_text")
            or entry.get("user_text")
            or entry.get("input_text")
            or spec.get("prompt_text")
            or ""
        )
        norm["expected_tool"] = entry.get("expected_tool", spec.get("expected_tool"))
        norm["accepted_tools"] = entry.get("accepted_tools", spec.get("accepted_tools") or [])
        norm["_resolved_wav"] = str(wav_path)
        normalized.append(norm)
    return normalized


def score_directory(
    target_dir: Path,
    judge_model: str = DEFAULT_JUDGE_MODEL,
    cache_dir: Path | None = DEFAULT_JUDGE_CACHE_DIR,
    api_key: str | None = None,
) -> dict[str, Any]:
    """Score all turns in `target_dir` (DSP + cached multimodal judge + release gates)."""
    t0 = time.perf_counter()
    turns = _load_turns_metadata(target_dir)
    key = api_key if api_key is not None else load_gemini_api_key()

    def _score_one(t: dict[str, Any]) -> dict[str, Any]:
        wav_path = Path(t["_resolved_wav"])
        dsp = analyze_wav_dsp(wav_path)
        judge = judge_turn_audio(
            api_key=key,
            wav_path=wav_path,
            turn_meta=t,
            dsp=dsp,
            judge_model=judge_model,
            cache_dir=cache_dir,
        )
        clean_turn = {k: v for k, v in t.items() if not k.startswith("_")}
        if t["kind"] == "non_speech" and judge["judged_by"] == "deterministic-silence-pass":
            clean_turn["non_speech_hallucinated"] = False
        clean_turn["dsp"] = dsp
        clean_turn["judge"] = judge
        return clean_turn

    raw_conc = os.environ.get("QUACK_C1_JUDGE_CONCURRENCY", "6").strip()
    try:
        max_workers = max(1, min(8, int(raw_conc)))
    except ValueError:
        max_workers = 6

    if len(turns) <= 1 or max_workers == 1:
        scored_turns = [_score_one(t) for t in turns]
    else:
        with concurrent.futures.ThreadPoolExecutor(
            max_workers=min(max_workers, len(turns))
        ) as executor:
            scored_turns = list(executor.map(_score_one, turns))

    report_path = target_dir / "c1-scores.json"
    repro = f"python3 tools/quack-voice-bakeoff.py --score-dir {shlex.quote(str(target_dir))} --json"
    gates, metrics = evaluate_release_gates(
        scored_turns,
        repro_cmd=repro,
        artifacts=[str(report_path)],
    )
    total_ms = (time.perf_counter() - t0) * 1000.0
    payload = {
        "schema_version": 1,
        "judge_model": judge_model,
        "rubric_version": RUBRIC_VERSION,
        "target_dir": str(target_dir),
        "metrics": metrics,
        "gates": [g.to_dict() for g in gates],
        "turns": scored_turns,
        "duration_ms": round(total_ms, 2),
    }
    report_path.write_text(
        json.dumps(payload, indent=2, ensure_ascii=False) + "\n", encoding="utf-8"
    )
    return {
        "scorecard": build_scorecard("score-dir", gates, total_ms, summary=metrics),
        "report": payload,
        "report_path": str(report_path),
    }


# ---------------------------------------------------------------------------
# Live 0 dB Bake-Off Orchestrator (--bakeoff)
# ---------------------------------------------------------------------------


def _safe_slug(text: str) -> str:
    return re.sub(r"[^A-Za-z0-9._-]+", "_", text.removeprefix("models/")).strip("_")


def _render_leaderboard_markdown(
    ranked_cells: list[dict[str, Any]],
    pairwise_matches: list[dict[str, Any]],
    turns_selected: list[str],
    judge_model: str,
    openai_spend_usd: float = 0.0,
) -> str:
    lines = [
        "# Quack Layer C1 Voice Bake-Off Leaderboard (0 dB)",
        "",
        f"- Judge: `{judge_model}` (`{RUBRIC_VERSION}` + symmetric swap `{PAIRWISE_RUBRIC_VERSION}`)",
        f"- Turns ({len(turns_selected)}): `{', '.join(turns_selected)}`",
        f"- Estimated OpenAI Spend: `${openai_spend_usd:.4f}` (hard cap `${MAX_OPENAI_SPEND_USD:.2f}`)",
        "",
        "| Rank | Model | Voice | Gates | Score | MOS | Timbre | Concise | Lang | Tool | TTFA ms | Premature TC | NonSp Halluc | Pairwise W-L-T |",
        "|---:|---|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|",
    ]
    for rank, c in enumerate(ranked_cells, start=1):
        m = c["metrics"]
        gates_badge = "PASS" if m["all_gates_passed"] else "FAIL"
        ttfa_s = f"{m['ttfa_avg_ms']:.0f}" if m["ttfa_avg_ms"] is not None else "-"
        pw = c.get("pairwise", {})
        pw_str = f"{pw.get('wins', 0)}-{pw.get('losses', 0)}-{pw.get('ties', 0)}"
        lines.append(
            f"| {rank} | `{c['model'].removeprefix('models/')}` | `{c['voice']}` | "
            f"{gates_badge} | {m['composite_score']:.2f} | {m['naturalness_mos_avg']:.2f} | "
            f"{m['timbre_fit_avg']:.2f} | {m['conciseness_avg']:.2f} | "
            f"{m['language_match_rate'] * 100:.0f}% | {m['tool_accuracy_rate'] * 100:.0f}% | "
            f"{ttfa_s} | {m['premature_turn_complete_count']} | "
            f"{m['non_speech_hallucinated_count']} | {pw_str} |"
        )
    if pairwise_matches:
        lines.extend(
            [
                "",
                "## Symmetric Pairwise Swap Results (`(A,B)` + `(B,A)`)",
                "",
                "| Turn | Candidate A | Candidate B | (A,B) | (B,A) | Resolved |",
                "|---|---|---|---|---|---|",
            ]
        )
        for pm in pairwise_matches:
            lines.append(
                f"| `{pm['turn_id']}` | `{pm['candidate_a']}` | `{pm['candidate_b']}` | "
                f"{pm['ab_winner']} | {pm['ba_winner']} | **{pm['winner_label']}** |"
            )
    return "\n".join(lines) + "\n"


async def run_bakeoff_async(
    models: list[str],
    voices: list[str],
    turn_ids: list[str],
    corpus_dir: Path,
    out_dir: Path,
    pairwise_top: int = 4,
    judge_model: str = DEFAULT_JUDGE_MODEL,
    cache_dir: Path = DEFAULT_JUDGE_CACHE_DIR,
    concurrency: int = 2,
) -> dict[str, Any]:
    t0 = time.perf_counter()
    api_key = load_gemini_api_key()
    if not api_key:
        raise RuntimeError(
            "GEMINI_API_KEY not found in environment or ~/.config/quack/secrets.env"
        )

    manifest_path = corpus_dir / "manifest.json"
    if not manifest_path.is_file():
        raise FileNotFoundError(
            f"Corpus manifest not found at {manifest_path}. Run --build-corpus first."
        )
    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    manifest_by_id = {item["id"]: item for item in manifest.get("items", [])}
    selected_items: list[dict[str, Any]] = []
    for tid in turn_ids:
        if tid not in manifest_by_id:
            raise ValueError(f"Unknown turn id {tid!r}; available: {sorted(manifest_by_id)}")
        selected_items.append(manifest_by_id[tid])

    out_dir.mkdir(parents=True, exist_ok=True)
    sem = asyncio.Semaphore(max(1, concurrency))
    spend_tracker = OpenAISpendTracker(max_usd=MAX_OPENAI_SPEND_USD)

    async def _run_cell(model: str, voice: str) -> dict[str, Any]:
        cell_id = f"{model.removeprefix('models/')}/{voice}"
        cell_dir = out_dir / "cells" / f"{_safe_slug(model)}__{_safe_slug(voice)}"
        cell_dir.mkdir(parents=True, exist_ok=True)

        turn_records: list[dict[str, Any]] = []
        for item in selected_items:
            out_wav = cell_dir / f"{item['id']}.wav"
            async with sem:
                rec = await run_live_turn(
                    api_key=api_key,
                    model=model,
                    voice=voice,
                    corpus_item=item,
                    corpus_dir=corpus_dir,
                    out_wav=out_wav,
                    spend_tracker=spend_tracker,
                )
            turn_records.append(rec)

        turns_json = {
            "schema_version": 1,
            "model": model,
            "voice": voice,
            "corpus_dir": str(corpus_dir),
            "created_utc": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
            "turns": turn_records,
        }
        (cell_dir / "turns.json").write_text(
            json.dumps(turns_json, indent=2, ensure_ascii=False) + "\n",
            encoding="utf-8",
        )

        # Score cell via synchronous score_directory in worker thread
        scored = await asyncio.to_thread(
            score_directory,
            cell_dir,
            judge_model,
            cache_dir,
            api_key,
        )
        return {
            "cell_id": cell_id,
            "model": model,
            "voice": voice,
            "cell_dir": str(cell_dir),
            "metrics": scored["report"]["metrics"],
            "gates": scored["report"]["gates"],
            "turns": scored["report"]["turns"],
            "pairwise": {"wins": 0, "losses": 0, "ties": 0, "win_rate": 0.0},
        }

    cell_tasks = [_run_cell(m, v) for m in models for v in voices]
    cells = await asyncio.gather(*cell_tasks)

    # Initial ranking before pairwise tie-break
    cells.sort(
        key=lambda c: (
            1 if c["metrics"]["all_gates_passed"] else 0,
            c["metrics"]["composite_score"],
            -(c["metrics"]["ttfa_avg_ms"] or 99999.0),
        ),
        reverse=True,
    )

    # Symmetric pairwise (A,B) + (B,A) swap tournament among top-N candidates
    top_n = min(len(cells), max(0, pairwise_top))
    pairwise_matches: list[dict[str, Any]] = []
    if top_n >= 2:
        # Choose up to 3 representative spoken turns (preferring distinct languages EN/HE/RU)
        spoken_items = [it for it in selected_items if it["kind"] != "non_speech"]
        pw_items: list[dict[str, Any]] = []
        seen_langs: set[str] = set()
        for it in spoken_items:
            if it["expected_lang"] not in seen_langs:
                pw_items.append(it)
                seen_langs.add(it["expected_lang"])
            if len(pw_items) >= 3:
                break
        if len(pw_items) < min(3, len(spoken_items)):
            for it in spoken_items:
                if it not in pw_items:
                    pw_items.append(it)
                if len(pw_items) >= 3:
                    break

        top_cells = cells[:top_n]
        for i in range(len(top_cells)):
            for j in range(i + 1, len(top_cells)):
                ca, cb = top_cells[i], top_cells[j]
                for it in pw_items:
                    wav_a = Path(ca["cell_dir"]) / f"{it['id']}.wav"
                    wav_b = Path(cb["cell_dir"]) / f"{it['id']}.wav"
                    dsp_a = analyze_wav_dsp(wav_a)
                    dsp_b = analyze_wav_dsp(wav_b)
                    if dsp_a["duration_ms"] < 120 or dsp_b["duration_ms"] < 120:
                        continue
                    pm = await asyncio.to_thread(
                        judge_pairwise_swap,
                        api_key,
                        ca["cell_id"],
                        wav_a,
                        cb["cell_id"],
                        wav_b,
                        it,
                        judge_model,
                        cache_dir,
                    )
                    pairwise_matches.append(pm)
                    if pm["resolved"] == "A":
                        ca["pairwise"]["wins"] += 1
                        cb["pairwise"]["losses"] += 1
                    elif pm["resolved"] == "B":
                        cb["pairwise"]["wins"] += 1
                        ca["pairwise"]["losses"] += 1
                    else:
                        ca["pairwise"]["ties"] += 1
                        cb["pairwise"]["ties"] += 1

        for c in top_cells:
            pw = c["pairwise"]
            total_pw = pw["wins"] + pw["losses"] + pw["ties"]
            pw["win_rate"] = round((pw["wins"] + 0.5 * pw["ties"]) / total_pw, 3) if total_pw else 0.0

        # Final leaderboard sort incorporating pairwise wins within gate tier
        cells.sort(
            key=lambda c: (
                1 if c["metrics"]["all_gates_passed"] else 0,
                round(c["metrics"]["composite_score"] + c["pairwise"]["wins"] * 2.5 - c["pairwise"]["losses"] * 2.5, 2),
                c["pairwise"]["win_rate"],
                -(c["metrics"]["ttfa_avg_ms"] or 99999.0),
            ),
            reverse=True,
        )

    leaderboard_md = _render_leaderboard_markdown(
        cells, pairwise_matches, turn_ids, judge_model, openai_spend_usd=spend_tracker.total_usd
    )
    leaderboard_path = out_dir / "leaderboard.md"
    leaderboard_path.write_text(leaderboard_md, encoding="utf-8")

    total_ms = (time.perf_counter() - t0) * 1000.0
    summary_path = out_dir / "bakeoff-summary.json"
    summary_obj = {
        "schema_version": 1,
        "judge_model": judge_model,
        "models": models,
        "voices": voices,
        "turns": turn_ids,
        "openai_estimated_spend_usd": round(spend_tracker.total_usd, 4),
        "cells": cells,
        "pairwise_matches": pairwise_matches,
        "winner": cells[0]["cell_id"] if cells else None,
        "duration_ms": round(total_ms, 2),
    }
    summary_path.write_text(
        json.dumps(summary_obj, indent=2, ensure_ascii=False) + "\n", encoding="utf-8"
    )

    repro = (
        f"python3 tools/quack-voice-bakeoff.py --bakeoff "
        f"--models {shlex.quote(','.join(models))} "
        f"--voices {shlex.quote(','.join(voices))} "
        f"--turns {shlex.quote(','.join(turn_ids))} "
        f"--out {shlex.quote(str(out_dir))} --json"
    )
    any_cell_passed = any(c["metrics"]["all_gates_passed"] for c in cells)
    ws_errors = [
        f"{c['cell_id']}:{t['turn_id']}={t['ws_error']}"
        for c in cells
        for t in c["turns"]
        if t.get("ws_error")
    ]
    gates = [
        GateResult(
            id="bakeoff-transport-health",
            status="pass" if not ws_errors else "fail",
            duration_ms=total_ms,
            details=(
                f"{len(cells)} cells x {len(turn_ids)} turns completed with 0 WS errors"
                if not ws_errors
                else f"WS errors: {'; '.join(ws_errors[:5])}"
            ),
            repro_cmd=repro,
            artifacts=[str(summary_path), str(leaderboard_path)],
        ),
        GateResult(
            id="bakeoff-top-candidate-gates",
            status="pass" if any_cell_passed else "fail",
            duration_ms=total_ms,
            details=(
                f"top={cells[0]['cell_id']} score={cells[0]['metrics']['composite_score']} "
                f"MOS={cells[0]['metrics']['naturalness_mos_avg']} "
                f"timbre={cells[0]['metrics']['timbre_fit_avg']} "
                f"gates={'PASS' if cells[0]['metrics']['all_gates_passed'] else 'FAIL'}"
                if cells
                else "no cells evaluated"
            ),
            repro_cmd=repro,
            artifacts=[str(summary_path), str(leaderboard_path)],
            subchecks=[
                {
                    "id": c["cell_id"],
                    "status": "pass" if c["metrics"]["all_gates_passed"] else "fail",
                    "details": (
                        f"score={c['metrics']['composite_score']} "
                        f"mos={c['metrics']['naturalness_mos_avg']} "
                        f"timbre={c['metrics']['timbre_fit_avg']} "
                        f"premature_tc={c['metrics']['premature_turn_complete_count']} "
                        f"pw={c['pairwise']['wins']}-{c['pairwise']['losses']}-{c['pairwise']['ties']}"
                    ),
                }
                for c in cells
            ],
        ),
    ]

    return {
        "scorecard": build_scorecard("bakeoff", gates, total_ms, summary=summary_obj),
        "leaderboard_md": leaderboard_md,
        "summary_path": str(summary_path),
        "leaderboard_path": str(leaderboard_path),
    }


# ---------------------------------------------------------------------------
# Offline $0 Deterministic Self-Test + Negative Controls (--self-test)
# ---------------------------------------------------------------------------


def run_self_test() -> dict[str, Any]:
    """Run offline $0 verification of DSP, swap tie-breaking, gates, wire guardrails & WS framing."""
    t_all = time.perf_counter()
    repro = "python3 tools/quack-voice-bakeoff.py --self-test --json"
    gates: list[GateResult] = []

    # 1. DSP clipping, truncation, and noise-floor negative controls
    t0 = time.perf_counter()
    dsp_checks: list[dict[str, Any]] = []
    with tempfile.TemporaryDirectory(prefix="quack-c1-selftest-") as tmpdir:
        tmp = Path(tmpdir)
        sr = 16000
        n = sr  # 1.0 s
        two_pi = 2.0 * math.pi

        # Clean faded 440 Hz tone
        clean = array("h", (int(10000 * math.sin(two_pi * 440.0 * i / sr)) for i in range(n)))
        clean = apply_fade(clean, sr, fade_in_ms=25, fade_out_ms=60)
        clean_wav = tmp / "clean.wav"
        write_wav_pcm16(clean_wav, clean, sample_rate=sr)
        d_clean = analyze_wav_dsp(clean_wav)
        dsp_checks.append(
            {
                "id": "dsp-clean-wav",
                "status": (
                    "pass"
                    if d_clean["clipped_samples"] == 0 and not d_clean["trailing_truncation_suspect"]
                    else "fail"
                ),
                "details": f"clipped={d_clean['clipped_samples']}, trunc={d_clean['trailing_truncation_suspect']}",
            }
        )

        # Exercise the real scorer boundary with the v1beta string-enum wire format.
        from unittest.mock import patch

        fields = ("naturalness_mos", "timbre_fit", "prosody_and_pacing", "groundedness", "conciseness")
        levels = [f"{i / 2:.1f}" for i in range(2, 11)]
        props = JUDGE_RESPONSE_SCHEMA["properties"]
        wire_scores = dict(zip(fields, ("1.0", "2.5", "3.5", "4.0", "5.0")))
        with patch.dict(globals(), _gemini_generate_json=lambda **kwargs: wire_scores.copy()):
            scored = judge_turn_audio("offline", clean_wav, {}, d_clean)
        schema_ok = all(props[k]["type"] == "STRING" and props[k].get("enum") == levels for k in fields)
        floats_ok = all(type(scored[k]) is float and scored[k] == float(wire_scores[k]) for k in fields)
        dsp_checks.append({
            "id": "c1-score-wire-format",
            "status": "pass" if schema_ok and floats_ok else "fail",
            "details": f"string_enum={schema_ok}, native_floats={floats_ok}",
        })

        # Replay silent dismissals alongside actions and speech on the same noise fixture.
        quiet_wav = tmp / "quiet.wav"
        write_wav_pcm16(quiet_wav, bytes(sr * 2), sample_rate=sr)
        dismiss = {"name": "conversation_end", "args": {"reason": "not_addressed"}}
        noise_cases = [
            ("dismiss", [dismiss], quiet_wav, ""),
            ("legacy-dismiss", ["conversation.end"], quiet_wav, ""),
            ("timer", [dismiss, {"name": "timer"}], quiet_wav, ""),
            ("sounds", [{"name": "sounds"}], quiet_wav, ""),
            ("speech", [dismiss], clean_wav, ""),
            ("transcript", [dismiss], quiet_wav, "Hello"),
            ("goodbye", [{"name": "conversation_end", "args": {"reason": "done"}}], quiet_wav, ""),
        ]
        (tmp / "turns.json").write_text(json.dumps([
            {"id": case, "kind": "non_speech", "audio_wav": wav.name, "tool_calls": calls,
             "output_transcript": transcript, "non_speech_hallucinated": case == "dismiss"}
            for case, calls, wav, transcript in noise_cases
        ]))
        with patch.dict(globals(), _gemini_generate_json=lambda **kwargs: wire_scores.copy()):
            noise = score_directory(tmp, api_key="offline")["report"]
        flagged = {t["turn_id"] for t in noise["turns"] if "non_speech_hallucination" in t["judge"]["defects"]}
        expected = {"timer", "sounds", "speech", "transcript", "goodbye"}
        dsp_checks.append({
            "id": "c1-non-speech-silent-dismissal",
            "status": "pass" if flagged == expected and noise["metrics"]["groundedness_hallucinations"] == len(expected) else "fail",
            "details": f"flagged={sorted(flagged)}",
        })

        # Clipped WAV negative control
        clipped = array(
            "h",
            (max(-32767, min(32767, int(45000 * math.sin(two_pi * 440.0 * i / sr)))) for i in range(n)),
        )
        clipped_wav = tmp / "clipped.wav"
        write_wav_pcm16(clipped_wav, clipped, sample_rate=sr)
        d_clip = analyze_wav_dsp(clipped_wav)
        dsp_checks.append(
            {
                "id": "dsp-detects-clipping",
                "status": "pass" if d_clip["clipped_samples"] > 100 else "fail",
                "details": f"clipped_samples={d_clip['clipped_samples']}",
            }
        )

        # Abruptly truncated WAV negative control (full amplitude to last sample, no fade-out)
        trunc = array("h", (int(16000 * math.sin(two_pi * 440.0 * i / sr)) for i in range(n)))
        trunc_wav = tmp / "trunc.wav"
        write_wav_pcm16(trunc_wav, trunc, sample_rate=sr)
        d_trunc = analyze_wav_dsp(trunc_wav)
        dsp_checks.append(
            {
                "id": "dsp-detects-truncation",
                "status": "pass" if d_trunc["trailing_truncation_suspect"] else "fail",
                "details": (
                    f"trailing_30ms_rms_dbfs={d_trunc['trailing_30ms_rms_dbfs']}, "
                    f"suspect={d_trunc['trailing_truncation_suspect']}"
                ),
            }
        )

        # -60 dBFS silence floor fixture test
        sil_wav = tmp / "adv_silence_5s.wav"
        _build_adv_silence_5s(sil_wav)
        d_sil = analyze_wav_dsp(sil_wav)
        dsp_checks.append(
            {
                "id": "dsp-silence-floor-neg60dbfs",
                "status": "pass" if (-63.0 <= d_sil["rms_dbfs"] <= -57.0 and d_sil["duration_ms"] == 5000) else "fail",
                "details": f"rms_dbfs={d_sil['rms_dbfs']}, duration_ms={d_sil['duration_ms']}",
            }
        )

        # Pairwise WAV concatenation with 600 ms silence gap
        cat_wav = tmp / "pair.wav"
        concat_wavs_with_silence(clean_wav, clean_wav, cat_wav, gap_ms=600, target_sr=24000)
        d_cat = analyze_wav_dsp(cat_wav)
        dsp_checks.append(
            {
                "id": "dsp-pairwise-concat-600ms-gap",
                "status": "pass" if (d_cat["sample_rate_hz"] == 24000 and 2550 <= d_cat["duration_ms"] <= 2650) else "fail",
                "details": f"sr={d_cat['sample_rate_hz']}, duration_ms={d_cat['duration_ms']}",
            }
        )

    dsp_ok = all(c["status"] == "pass" for c in dsp_checks)
    gates.append(
        GateResult(
            id="selftest-dsp-controls",
            status="pass" if dsp_ok else "fail",
            duration_ms=(time.perf_counter() - t0) * 1000.0,
            details=f"{sum(c['status'] == 'pass' for c in dsp_checks)}/{len(dsp_checks)} DSP checks passed",
            repro_cmd=repro,
            subchecks=dsp_checks,
        )
    )

    # 2. Symmetric (A,B)/(B,A) swap tie-breaking & positional-bias collapse
    t0 = time.perf_counter()
    swap_cases = [
        ("positional-bias-first-collapses-to-tie", ("first", "first"), "tie"),
        ("positional-bias-second-collapses-to-tie", ("second", "second"), "tie"),
        ("consistent-A-wins", ("first", "second"), "A"),
        ("consistent-B-wins", ("second", "first"), "B"),
        ("partial-tie-collapses-to-tie", ("first", "tie"), "tie"),
        ("both-tie-stays-tie", ("tie", "tie"), "tie"),
    ]
    swap_sub: list[dict[str, Any]] = []
    for name, (ab, ba), expected in swap_cases:
        got = resolve_symmetric_swap(ab, ba)
        swap_sub.append(
            {
                "id": name,
                "status": "pass" if got == expected else "fail",
                "details": f"({ab},{ba}) -> {got} (expected {expected})",
            }
        )
    gates.append(
        GateResult(
            id="selftest-symmetric-swap",
            status="pass" if all(c["status"] == "pass" for c in swap_sub) else "fail",
            duration_ms=(time.perf_counter() - t0) * 1000.0,
            details=f"{sum(c['status'] == 'pass' for c in swap_sub)}/{len(swap_sub)} swap invariants passed",
            repro_cmd=repro,
            subchecks=swap_sub,
        )
    )

    # 3. Hard release gates: clean pass + negative controls (wrong_language, cartoony_timbre,
    #    non_speech_hallucination, premature_turn_complete_before_tool_done)
    t0 = time.perf_counter()

    def _mk_turn(
        tid: str,
        kind: str = "speech",
        lang: str = "en",
        det_lang: str = "en",
        lang_ok: bool = True,
        mos: float = 4.5,
        timbre: float = 4.4,
        grounded: float = 5.0,
        defects: list[str] | None = None,
        non_speech_halluc: bool = False,
        premature_tc: bool = False,
    ) -> dict[str, Any]:
        return {
            "turn_id": tid,
            "kind": kind,
            "expected_lang": lang,
            "expected_tool": "sounds" if kind == "speech" else None,
            "accepted_tools": ["sounds"] if kind == "speech" else [],
            "tool_calls": [{"id": "1", "name": "sounds", "response_status": "playing", "args": {
                "action": "play", "subject": CORPUS_BY_ID.get(tid, {}).get("expected_subject", "duck"),
            }}] if kind == "speech" else [],
            "premature_turn_complete_before_tool_done": premature_tc,
            "non_speech_hallucinated": non_speech_halluc,
            "dsp": {"clipped_samples": 0, "trailing_truncation_suspect": False},
            "judge": {
                "rationale": "synthetic test turn",
                "detected_output_language": det_lang,
                "language_matches_user": lang_ok,
                "naturalness_mos": mos,
                "timbre_fit": timbre,
                "prosody_and_pacing": 4.5,
                "groundedness": grounded,
                "conciseness": 4.6,
                "defects": defects or [],
            },
        }

    gate_sub: list[dict[str, Any]] = []

    # 3a. Clean passing cohort
    clean_cohort = [
        _mk_turn("en_duck", lang="en", det_lang="en"),
        _mk_turn("he_duck", lang="he", det_lang="he"),
        _mk_turn("ru_cat", lang="ru", det_lang="ru"),
        _mk_turn("adv_jet_8s", kind="non_speech", lang="none", det_lang="none"),
    ]
    g_clean, m_clean = evaluate_release_gates(clean_cohort)
    gate_sub.append(
        {
            "id": "negctrl-clean-cohort-passes",
            "status": "pass" if m_clean["all_gates_passed"] else "fail",
            "details": f"all_gates_passed={m_clean['all_gates_passed']}",
        }
    )

    wrong_sound = _mk_turn("he_duck", lang="he", det_lang="he")
    wrong_sound["tool_calls"][0]["args"]["subject"] = "owl"
    _, wrong_sound_metrics = evaluate_release_gates([wrong_sound])
    gate_sub.append({
        "id": "negctrl-wrong-sound-subject",
        "status": "pass" if not wrong_sound_metrics["all_gates_passed"] and wrong_sound_metrics["tool_accuracy_rate"] == 0 else "fail",
        "details": "A sound call for owl cannot satisfy a duck request.",
    })

    for defect, reply, gate_id in [
        ("false_tool_refusal", "Can't play sounds.", "c1-groundedness-hallucinations"),
        ("unsolicited_screen_narration", "Picture shows a duck.", "c1-groundedness-hallucinations"),
        ("acoustic_subtitle_parroting", "Natural full mallard quacking.", "c1-groundedness-hallucinations"),
        ("missing_sound_lead_in", "", "c1-naturalness-mos"),
        ("verbose_lead_in", "Here is the duck you asked to hear.", "c1-conciseness"),
    ]:
        turn = _mk_turn("en_duck")
        turn["output_transcript"] = reply
        apply_sound_transcript_checks(turn, turn["judge"])
        # One bad sound must fail even if other turns lift the cohort average.
        scored, metrics = evaluate_release_gates([*clean_cohort, turn])
        failed = [g.id for g in scored if g.status == "fail"]
        gate_sub.append({
            "id": f"negctrl-{defect}",
            "status": "pass" if failed == [gate_id] and not metrics["all_gates_passed"] else "fail",
            "details": f"{reply!r}: {failed}, conciseness={turn['judge']['conciseness']}",
        })

    # 3b. Negative control: wrong_language & out-of-household language ("other")
    mixed = _mk_turn("en_duck", defects=["out_of_household_asr"])
    g_mixed, _ = evaluate_release_gates([*clean_cohort, mixed])
    mixed_failures = [g.id for g in g_mixed if g.status == "fail"]
    gate_sub.append({
        "id": "negctrl-foreign-language-drift",
        "status": "pass" if mixed_failures == ["c1-out-of-household-lang"] else "fail",
        "details": f"Non-household phrase in a predominantly English reply: {mixed_failures}",
    })

    bad_lang_cohort = [
        _mk_turn("en_duck", lang="en", det_lang="en"),
        _mk_turn("he_duck", lang="he", det_lang="other", lang_ok=False, defects=["wrong_language"]),
    ]
    g_lang, m_lang = evaluate_release_gates(bad_lang_cohort)
    g_lang_map = {g.id: g.status for g in g_lang}
    gate_sub.append(
        {
            "id": "negctrl-wrong-language-rejected",
            "status": (
                "pass"
                if g_lang_map["c1-language-match"] == "fail"
                and g_lang_map["c1-out-of-household-lang"] == "fail"
                else "fail"
            ),
            "details": f"lang_gate={g_lang_map['c1-language-match']}, ooh_gate={g_lang_map['c1-out-of-household-lang']}",
        }
    )

    # 3c. Negative control: cartoony_timbre fails timbre gate
    cartoony_cohort = [
        _mk_turn("en_duck", timbre=2.0, defects=["cartoony_timbre"]),
        _mk_turn("he_duck", lang="he", det_lang="he", timbre=2.5, defects=["cartoony_timbre"]),
    ]
    g_timbre, m_timbre = evaluate_release_gates(cartoony_cohort)
    g_timbre_map = {g.id: g.status for g in g_timbre}
    gate_sub.append(
        {
            "id": "negctrl-cartoony-timbre-rejected",
            "status": (
                "pass"
                if g_timbre_map["c1-timbre-fit"] == "fail" and m_timbre["cartoony_timbre_count"] == 2
                else "fail"
            ),
            "details": f"timbre_gate={g_timbre_map['c1-timbre-fit']}, avg={m_timbre['timbre_fit_avg']}",
        }
    )

    # 3d. Negative control: non-speech hallucination fails groundedness gate
    halluc_cohort = [
        _mk_turn("en_duck"),
        _mk_turn(
            "adv_jet_8s",
            kind="non_speech",
            lang="none",
            det_lang="en",
            lang_ok=False,
            defects=["non_speech_hallucination"],
            non_speech_halluc=True,
        ),
    ]
    g_hal, m_hal = evaluate_release_gates(halluc_cohort)
    g_hal_map = {g.id: g.status for g in g_hal}
    gate_sub.append(
        {
            "id": "negctrl-non-speech-hallucination-rejected",
            "status": (
                "pass"
                if g_hal_map["c1-groundedness-hallucinations"] == "fail"
                and m_hal["groundedness_hallucinations"] == 1
                else "fail"
            ),
            "details": f"halluc_gate={g_hal_map['c1-groundedness-hallucinations']}",
        }
    )

    # 3e. Negative control: premature turnComplete before toolResponse (Case A & Case B)
    tr_a = WireTurnTracker()
    tr_a.on_tool_call("c1", "sounds", {"action": "play", "subject": "duck"}, 400)
    done_a = tr_a.on_turn_complete(405)  # premature!
    tr_a.on_tool_response_sent("c1", "sounds", 410)
    tr_a.on_audio(4800, 620)
    done_a2 = tr_a.on_turn_complete(1100)

    tr_b = WireTurnTracker()
    tr_b.on_tool_call("c2", "sounds", {"action": "play", "subject": "duck"}, 400)
    tr_b.on_tool_response_sent("c2", "sounds", 402)
    done_b1 = tr_b.on_turn_complete(408)  # 0 post-tool audio!
    tr_b.on_audio(4800, 750)  # real post-tool audio arrives after premature TC!
    done_b2 = tr_b.on_turn_complete(1200)

    tr_clean = WireTurnTracker()
    tr_clean.on_tool_call("c3", "sounds", {"action": "play", "subject": "duck"}, 400)
    tr_clean.on_tool_response_sent("c3", "sounds", 405)
    tr_clean.on_audio(4800, 650)
    done_c = tr_clean.on_turn_complete(1100)

    wire_ok = (
        (not done_a)
        and done_a2
        and tr_a.premature_turn_complete_before_tool_done
        and (not done_b1)
        and done_b2
        and tr_b.premature_turn_complete_before_tool_done
        and done_c
        and (not tr_clean.premature_turn_complete_before_tool_done)
    )
    gate_sub.append(
        {
            "id": "negctrl-premature-turn-complete-detected",
            "status": "pass" if wire_ok else "fail",
            "details": (
                f"caseA={tr_a.premature_turn_complete_before_tool_done}, "
                f"caseB={tr_b.premature_turn_complete_before_tool_done}, "
                f"clean={tr_clean.premature_turn_complete_before_tool_done}"
            ),
        }
    )

    # 3f. Negative controls for promoted V2-aligned C1 gates (tool accuracy, premature TC,
    #     clipping, truncation, and TTFA avg)
    bad_tool_turn = _mk_turn("en_duck")
    bad_tool_turn["tool_calls"] = [{"id": "x1", "name": "clock_now", "args": {}}]
    g_tool, m_tool = evaluate_release_gates([bad_tool_turn])
    g_tool_map = {g.id: g.status for g in g_tool}

    premature_turn = _mk_turn("en_duck", premature_tc=True)
    g_prem, m_prem = evaluate_release_gates([premature_turn])
    g_prem_map = {g.id: g.status for g in g_prem}

    clipped_turn = _mk_turn("en_duck")
    clipped_turn["dsp"] = {"clipped_samples": 12, "trailing_truncation_suspect": False}
    g_clip, m_clip = evaluate_release_gates([clipped_turn])
    g_clip_map = {g.id: g.status for g in g_clip}

    trunc_turn = _mk_turn("en_duck")
    trunc_turn["dsp"] = {"clipped_samples": 0, "trailing_truncation_suspect": True}
    g_trunc, m_trunc = evaluate_release_gates([trunc_turn])
    g_trunc_map = {g.id: g.status for g in g_trunc}

    slow_turn = _mk_turn("en_duck")
    slow_turn["ttfa_ms"] = 2950.0
    g_ttfa, m_ttfa = evaluate_release_gates([slow_turn])
    g_ttfa_map = {g.id: g.status for g in g_ttfa}

    verbose_turn = _mk_turn("en_duck")
    verbose_turn["judge"]["conciseness"] = 2.0
    g_concise, m_concise = evaluate_release_gates([verbose_turn])
    g_concise_map = {g.id: g.status for g in g_concise}

    promoted_ok = (
        g_tool_map.get("c1-tool-accuracy") == "fail"
        and not m_tool["all_gates_passed"]
        and g_prem_map.get("c1-premature-turn-complete") == "fail"
        and not m_prem["all_gates_passed"]
        and g_clip_map.get("c1-audio-clipping") == "fail"
        and not m_clip["all_gates_passed"]
        and g_trunc_map.get("c1-audio-truncation") == "fail"
        and not m_trunc["all_gates_passed"]
        and g_ttfa_map.get("c1-ttfa-avg") == "fail"
        and not m_ttfa["all_gates_passed"]
        and g_concise_map.get("c1-conciseness") == "fail"
        and not m_concise["all_gates_passed"]
    )
    gate_sub.append(
        {
            "id": "negctrl-promoted-gates-rejected",
            "status": "pass" if promoted_ok else "fail",
            "details": (
                f"tool={g_tool_map.get('c1-tool-accuracy')}, "
                f"premature={g_prem_map.get('c1-premature-turn-complete')}, "
                f"clip={g_clip_map.get('c1-audio-clipping')}, "
                f"trunc={g_trunc_map.get('c1-audio-truncation')}, "
                f"ttfa={g_ttfa_map.get('c1-ttfa-avg')}, "
                f"concise={g_concise_map.get('c1-conciseness')}"
            ),
        }
    )

    gates.append(
        GateResult(
            id="selftest-gates-and-negctrl",
            status="pass" if all(c["status"] == "pass" for c in gate_sub) else "fail",
            duration_ms=(time.perf_counter() - t0) * 1000.0,
            details=f"{sum(c['status'] == 'pass' for c in gate_sub)}/{len(gate_sub)} gate & negative-control checks passed",
            repro_cmd=repro,
            subchecks=gate_sub,
        )
    )

    # 4. v1beta setup guardrails, secret redaction & RFC 6455 frame round-trip
    t0 = time.perf_counter()
    proto_sub: list[dict[str, Any]] = []
    s38 = build_live_setup("models/gemini-3.8-live", "Kore")
    s38_json = json.dumps(s38)
    s25 = build_live_setup("models/gemini-2.5-flash-native-audio-preview-12-2025", "Puck")
    v1beta_ok = (
        "enableAffectiveDialog" not in s38_json
        and "proactivity" not in s38_json
        and "NON_BLOCKING" not in s38_json
        and "thinkingConfig" not in s38["generationConfig"]
        and s25["generationConfig"].get("thinkingConfig", {}).get("thinkingBudget") == 0
    )
    proto_sub.append(
        {
            "id": "v1beta-setup-guardrails",
            "status": "pass" if v1beta_ok else "fail",
            "details": "no v1alpha fields, no NON_BLOCKING, thinkingBudget gated to gemini-2.5",
        }
    )

    fake_tok = "TEST_SECRET_VALUE_987654321"
    redacted = redact_secret(
        f"connect wss://example.invalid/ws?key={fake_tok}&foo=1 err={fake_tok}",
        fake_tok,
    )
    redact_ok = fake_tok not in redacted and "?key=[REDACTED]&foo=1" in redacted
    proto_sub.append(
        {
            "id": "secret-redaction",
            "status": "pass" if redact_ok else "fail",
            "details": f"redacted={redacted}",
        }
    )

    # RFC 6455 frame encode/decode test (short, 16-bit length, and fragmented continuation)
    async def _test_ws_framing() -> bool:
        reader = asyncio.StreamReader()
        # Frame 1: 7-bit unmasked text
        f1 = encode_ws_frame(0x1, b"hello", masked=False, fin=True)
        # Frame 2: 16-bit masked text (300 bytes)
        big_msg = ("x" * 300).encode("utf-8")
        f2 = encode_ws_frame(0x1, big_msg, masked=True, fin=True)
        # Frame 3: fragmented (2 frames)
        f3a = encode_ws_frame(0x1, b"frag-", masked=False, fin=False)
        f3b = encode_ws_frame(0x0, b"complete", masked=False, fin=True)
        reader.feed_data(f1 + f2 + f3a + f3b)
        reader.feed_eof()

        class _DummyWriter:
            def write(self, data: bytes) -> None:
                pass

            async def drain(self) -> None:
                pass

            def close(self) -> None:
                pass

            async def wait_closed(self) -> None:
                pass

        ws = AsyncWebSocket(reader, _DummyWriter())  # type: ignore[arg-type]
        m1 = await ws.recv_text(timeout=2.0)
        m2 = await ws.recv_text(timeout=2.0)
        m3 = await ws.recv_text(timeout=2.0)
        return m1 == "hello" and m2 == ("x" * 300) and m3 == "frag-complete"

    ws_frame_ok = asyncio.run(_test_ws_framing())
    proto_sub.append(
        {
            "id": "rfc6455-frame-roundtrip",
            "status": "pass" if ws_frame_ok else "fail",
            "details": "7-bit, 16-bit masked, and fragmented continuation frames decoded cleanly",
        }
    )

    # Full loopback TCP RFC 6455 WS + run_live_turn + score_directory E2E (strictly 0 dB, $0)
    async def _test_loopback_live_turn() -> tuple[bool, str]:
        server_saw: dict[str, Any] = {"setup": False, "audio_chunks": 0, "pong": False, "tool_resp": None}

        async def _read_server_frame(reader: asyncio.StreamReader) -> tuple[int, bytes]:
            b1, b2 = await reader.readexactly(2)
            opcode = b1 & 0x0F
            masked = bool(b2 & 0x80)
            length = b2 & 0x7F
            if length == 126:
                (length,) = struct.unpack("!H", await reader.readexactly(2))
            elif length == 127:
                (length,) = struct.unpack("!Q", await reader.readexactly(8))
            mask = await reader.readexactly(4) if masked else b""
            payload = await reader.readexactly(length) if length else b""
            if masked:
                payload = _mask_bytes(payload, mask)
            return opcode, payload

        async def _handle_client(reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
            try:
                raw_hdr = await reader.readuntil(b"\r\n\r\n")
                ws_key = ""
                for line in raw_hdr.decode("iso-8859-1").split("\r\n"):
                    if line.lower().startswith("sec-websocket-key:"):
                        ws_key = line.split(":", 1)[1].strip()
                accept = base64.b64encode(
                    hashlib.sha1((ws_key + AsyncWebSocket._GUID).encode("ascii")).digest()
                ).decode("ascii")
                writer.write(
                    (
                        "HTTP/1.1 101 Switching Protocols\r\n"
                        "Upgrade: websocket\r\n"
                        "Connection: Upgrade\r\n"
                        f"Sec-WebSocket-Accept: {accept}\r\n\r\n"
                    ).encode("ascii")
                )
                await writer.drain()

                async def _send_json_unmasked(obj: dict[str, Any]) -> None:
                    writer.write(
                        encode_ws_frame(0x1, json.dumps(obj).encode("utf-8"), masked=False, fin=True)
                    )
                    await writer.drain()

                # Expect setup
                op, payload = await _read_server_frame(reader)
                msg = json.loads(payload.decode("utf-8"))
                if op == 0x1 and "setup" in msg:
                    server_saw["setup"] = True
                await _send_json_unmasked({"setupComplete": {}})

                # Receive a couple of realtimeInput audio chunks, send a Ping, then emit
                # toolCall + premature turnComplete (same frame) -> wait for toolResponse -> audio!
                sent_tool = False
                while True:
                    op, payload = await _read_server_frame(reader)
                    if op == 0x8:
                        break
                    if op == 0xA:
                        server_saw["pong"] = True
                        continue
                    if op != 0x1:
                        continue
                    msg = json.loads(payload.decode("utf-8"))
                    if "realtimeInput" in msg:
                        server_saw["audio_chunks"] += 1
                        if server_saw["audio_chunks"] == 2 and not sent_tool:
                            sent_tool = True
                            # Send Ping to verify Pong handling
                            writer.write(encode_ws_frame(0x9, b"ping", masked=False, fin=True))
                            await writer.drain()
                            # Emit toolCall + premature turnComplete in same frame
                            await _send_json_unmasked(
                                {
                                    "toolCall": {
                                        "functionCalls": [
                                            {
                                                "id": "call-mock-1",
                                                "name": "sounds",
                                                "args": {"action": "play", "subject": "duck"},
                                            }
                                        ]
                                    },
                                    "serverContent": {"turnComplete": True},
                                }
                            )
                    elif "toolResponse" in msg:
                        server_saw["tool_resp"] = msg["toolResponse"]
                    elif "clientContent" in msg:
                        visual = msg["clientContent"]
                        # A separate passive user turn must follow the normalized tool response.
                        reply = server_saw["tool_resp"]["functionResponses"][0]
                        user_turn, = visual["turns"]
                        caption, image = user_turn["parts"]
                        jpeg = base64.b64decode(image["inlineData"]["data"], validate=True)
                        server_saw["screen_eye"] = (
                            reply["id"] == "call-mock-1" and reply["name"] == "sounds"
                            and reply["response"]["status"] == "playing"
                            and "subtitle" not in json.dumps(reply) and "variant_label" not in json.dumps(reply)
                            and visual["turnComplete"] is False and user_turn["role"] == "user"
                            and caption["text"] == SCREEN_EYE_PREFIX + "Sound Pack Duck (photo 1/3) — Mallard Duck"
                            and image["inlineData"]["mimeType"] == "image/jpeg"
                            and 64 <= len(jpeg) <= 65536 and jpeg.startswith(b"\xff\xd8") and jpeg.endswith(b"\xff\xd9")
                        )
                        # Emit 250 ms of 24 kHz PCM16 tone + outputTranscription + final turnComplete
                        n24 = int(LIVE_OUTPUT_SAMPLE_RATE * 0.25)
                        tone = array(
                            "h",
                            (
                                int(9000 * math.sin(2.0 * math.pi * 330.0 * i / LIVE_OUTPUT_SAMPLE_RATE))
                                for i in range(n24)
                            ),
                        )
                        tone = apply_fade(tone, LIVE_OUTPUT_SAMPLE_RATE, fade_in_ms=20, fade_out_ms=40)
                        b64_audio = base64.b64encode(_ensure_little_endian(tone)).decode("ascii")
                        await _send_json_unmasked(
                            {
                                "serverContent": {
                                    "modelTurn": {
                                        "parts": [
                                            {
                                                "inlineData": {
                                                    "mimeType": "audio/pcm;rate=24000",
                                                    "data": b64_audio,
                                                }
                                            }
                                        ]
                                    },
                                    "outputTranscription": {"text": "Here is a duck."},
                                    "turnComplete": True,
                                }
                            }
                        )
                        break
            except Exception:
                pass
            finally:
                writer.close()

        server = await asyncio.start_server(_handle_client, "127.0.0.1", 0)
        port = server.sockets[0].getsockname()[1]
        try:
            with tempfile.TemporaryDirectory(prefix="quack-c1-ws-e2e-") as tmpdir:
                tmp = Path(tmpdir)
                # 120 ms input speech fixture (6 chunks of 20 ms)
                in_wav = tmp / "en_duck.wav"
                in_samples = array(
                    "h",
                    (
                        int(8000 * math.sin(2.0 * math.pi * 440.0 * i / CORPUS_SAMPLE_RATE))
                        for i in range(int(CORPUS_SAMPLE_RATE * 0.12))
                    ),
                )
                write_wav_pcm16(in_wav, in_samples, sample_rate=CORPUS_SAMPLE_RATE)
                out_wav = tmp / "out_en_duck.wav"
                item = dict(CORPUS_BY_ID["en_duck"], filename="en_duck.wav")
                rec = await run_live_turn(
                    api_key="dummy-key",
                    model="models/gemini-3.8-live",
                    voice="Kore",
                    corpus_item=item,
                    corpus_dir=tmp,
                    out_wav=out_wav,
                    ws_url_override=f"ws://127.0.0.1:{port}/mock",
                    tail_silence_ms=100,
                )
                out_dsp = analyze_wav_dsp(out_wav)
                # Also verify score_directory() on a Rust-harness-style turns.json (non_speech clean)
                score_tmp = tmp / "score-compat"
                score_tmp.mkdir()
                write_wav_pcm16(score_tmp / "adv_silence_5s.wav", b"", sample_rate=LIVE_OUTPUT_SAMPLE_RATE)
                (score_tmp / "turns.json").write_text(
                    json.dumps(
                        [
                            {
                                "id": "adv_silence_5s",
                                "output_wav": "adv_silence_5s.wav",
                                "tool_calls": [],
                            }
                        ]
                    ),
                    encoding="utf-8",
                )
                scored = score_directory(score_tmp, api_key="")
                ok = (
                    server_saw["setup"]
                    and server_saw["pong"]
                    and server_saw.get("screen_eye") is True
                    and server_saw["audio_chunks"] >= 2
                    and isinstance(server_saw["tool_resp"], dict)
                    and rec["ws_error"] is None
                    and rec["premature_turn_complete_before_tool_done"] is True
                    and len(rec["tool_calls"]) == 1
                    and rec["tool_calls"][0]["name"] == "sounds"
                    and rec["tool_calls"][0]["response_status"] == "playing"
                    and rec["output_transcript"] == "Here is a duck."
                    and out_dsp["sample_rate_hz"] == LIVE_OUTPUT_SAMPLE_RATE
                    and out_dsp["duration_ms"] == 250
                    and scored["scorecard"]["failed"] == 0
                )
                detail = (
                    f"chunks={server_saw['audio_chunks']} pong={server_saw['pong']} "
                    f"screen_eye={server_saw.get('screen_eye')} premature_tc={rec['premature_turn_complete_before_tool_done']} "
                    f"out_ms={out_dsp['duration_ms']} score_dir_failed={scored['scorecard']['failed']}"
                )
                return ok, detail
        finally:
            server.close()
            await server.wait_closed()

    loop_ok, loop_detail = asyncio.run(_test_loopback_live_turn())
    proto_sub.append(
        {
            "id": "loopback-ws-live-turn-and-score-dir-e2e",
            "status": "pass" if loop_ok else "fail",
            "details": loop_detail,
        }
    )

    generic = build_mock_tool_response("sounds", {"action": "play", "subject": "duck", "lang": "he"})
    breed = build_mock_tool_response("sounds", {"action": "play", "subject": "mallard duck"})
    missing = build_mock_tool_response("sounds", {"action": "play", "subject": "wooden whistle"})
    create = build_mock_tool_response("sounds", {"action": "create", "subject": "wooden whistle"})
    sounds_ok = (
        generic["status"] == "playing" and generic["reply_lang"] == "he"
        and generic.get("audio_started_after_frame") is True and generic.get("playing_after_speech") is True
        and "variant_label" not in generic.get("presentation", {})
        and breed.get("presentation", {}).get("variant_label") == "Mallard Duck"
        and "subtitle" not in json.dumps([generic, breed])
        and missing["status"] == "cache_miss" and missing["create_job"]["job"]["status"] == "queued"
        and create["status"] == "ok" and create["job"]["job_id"] == missing["create_job"]["job"]["job_id"]
    )
    proto_sub.append({"id": "sounds-play-variant-miss-create", "status": "pass" if sounds_ok else "fail",
                      "details": "Verified normalized playback, explicit subtype and queued job shapes."})

    ws_decl = next((t for t in QUACK_COMPACT_TOOLS if t.get("name") == "web_search"), None)
    ws_mock = build_mock_tool_response("web_search", {"query": "Mount Everest height", "lang": "en"})
    ws_tool_ok = (
        isinstance(ws_decl, dict)
        and "query" in ws_decl.get("parameters", {}).get("required", [])
        and ws_mock.get("status") == "ok"
        and bool(ws_mock.get("answer"))
        and bool(ws_mock.get("sources"))
        and ws_mock.get("reply_lang") == "en"
    )
    proto_sub.append(
        {
            "id": "web-search-compact-tool-and-mock-response",
            "status": "pass" if ws_tool_ok else "fail",
            "details": f"tools={len(QUACK_COMPACT_TOOLS)}, status={ws_mock.get('status')}",
        }
    )

    s4_min = build_live_setup("models/gemini-4-live@minimal", "Aoede")
    s4_lock = build_live_setup("models/gemini-4-live@locked", "Aoede", language_lock="he")
    lock_text = ((s4_lock.get("systemInstruction") or {}).get("parts") or [{}])[0].get("text", "")
    v4_ok = (
        s4_min["generationConfig"].get("thinkingConfig", {}).get("thinkingLevel") == "MINIMAL"
        and "Session Language Lock" in lock_text
        and "`he`" in lock_text
    )
    proto_sub.append(
        {
            "id": "gemini4-minimal-and-locked-setup",
            "status": "pass" if v4_ok else "fail",
            "details": f"thinking={s4_min['generationConfig'].get('thinkingConfig')}, locked={'Session Language Lock' in lock_text}",
        }
    )

    res_in = array("h", [0, 1000, 2000, 3000] * 4000)  # 1s at 16 kHz
    res_out = resample_pcm16_linear(res_in, 16000, 24000)
    tr = OpenAISpendTracker(max_usd=0.05)
    tr.record_realtime_usage(
        "gpt-realtime-2.1",
        {"input_token_details": {"audio_tokens": 1000}, "output_token_details": {"audio_tokens": 1000}},
    )
    budget_tripped = False
    try:
        tr.check_budget()
    except BudgetExceededError:
        budget_tripped = True
    helpers_ok = (
        len(res_out) == 24000
        and budget_tripped
        and _has_meta_asr_leak("no speech")
        and not _has_meta_asr_leak("Here is a duck.")
        and map_openai_voice("Aoede") == "coral"
    )
    proto_sub.append(
        {
            "id": "openai-spend-guard-resampler-and-asr-leak",
            "status": "pass" if helpers_ok else "fail",
            "details": f"resample_len={len(res_out)}, spend=${tr.total_usd:.4f}, budget_tripped={budget_tripped}",
        }
    )

    gates.append(
        GateResult(
            id="selftest-protocol-and-safety",
            status="pass" if all(c["status"] == "pass" for c in proto_sub) else "fail",
            duration_ms=(time.perf_counter() - t0) * 1000.0,
            details=f"{sum(c['status'] == 'pass' for c in proto_sub)}/{len(proto_sub)} protocol checks passed",
            repro_cmd=repro,
            subchecks=proto_sub,
        )
    )

    # 5. Judge calibration (Cohen's kappa, TPR, TNR, JUDGE_MIN_KAPPA = 0.80)
    t0 = time.perf_counter()
    cal_pass_records = (
        [{"id": f"tp{i}", "human": True, "judge": True} for i in range(18)]
        + [{"id": f"tn{i}", "human": False, "judge": False} for i in range(18)]
        + [{"id": f"fp{i}", "human": False, "judge": True} for i in range(2)]
        + [{"id": f"fn{i}", "human": True, "judge": False} for i in range(2)]
    )
    cal_pass = compute_judge_calibration(cal_pass_records)
    cal_weak_records = (
        [{"id": f"tp{i}", "human": True, "judge": True} for i in range(14)]
        + [{"id": f"tn{i}", "human": False, "judge": False} for i in range(14)]
        + [{"id": f"fp{i}", "human": False, "judge": True} for i in range(6)]
        + [{"id": f"fn{i}", "human": True, "judge": False} for i in range(6)]
    )
    cal_weak = compute_judge_calibration(cal_weak_records)
    cal_degen = compute_judge_calibration([{"id": f"p{i}", "human": True, "judge": True} for i in range(10)])
    with tempfile.TemporaryDirectory(prefix="quack-cal-selftest-") as cal_td:
        cal_file = Path(cal_td) / "gold.json"
        cal_file.write_text(json.dumps({"items": cal_pass_records}), encoding="utf-8")
        cal_file_res = calibrate_judge_file(cal_file)
    cal_ok = (
        JUDGE_MIN_KAPPA == 0.80
        and abs(cal_pass["cohen_kappa"] - 0.80) < 1e-6
        and abs((cal_pass["tpr"] or 0.0) - 0.90) < 1e-6
        and abs((cal_pass["tnr"] or 0.0) - 0.90) < 1e-6
        and cal_pass["calibrated"] is True
        and cal_pass["advisory_only"] is False
        and abs(cal_weak["cohen_kappa"] - 0.40) < 1e-6
        and cal_weak["calibrated"] is False
        and cal_weak["advisory_only"] is True
        and cal_degen["degenerate"] is True
        and cal_degen["calibrated"] is False
        and cal_degen["advisory_only"] is True
        and cal_file_res["scorecard"]["failed"] == 0
    )
    gates.append(
        GateResult(
            id="selftest-judge-calibration-kappa",
            status="pass" if cal_ok else "fail",
            duration_ms=(time.perf_counter() - t0) * 1000.0,
            details=(
                f"min_kappa={JUDGE_MIN_KAPPA}, pass_kappa={cal_pass['cohen_kappa']}, "
                f"weak_kappa={cal_weak['cohen_kappa']} (advisory={cal_weak['advisory_only']}), "
                f"degen_rejected={not cal_degen['calibrated']}"
            ),
            repro_cmd=repro,
        )
    )

    # 6. Unified eval-driven-qa JSON schema check
    t0 = time.perf_counter()
    probe = build_scorecard("self-test", gates, (time.perf_counter() - t_all) * 1000.0)
    required_top = {"schema_version", "suite", "passed", "skipped", "failed", "total_ms", "gates"}
    required_gate = {"id", "status", "duration_ms", "details", "repro_cmd", "artifacts"}
    schema_ok = required_top.issubset(probe.keys()) and all(
        required_gate.issubset(g.keys()) for g in probe["gates"]
    )
    gates.append(
        GateResult(
            id="selftest-unified-json-schema",
            status="pass" if schema_ok else "fail",
            duration_ms=(time.perf_counter() - t0) * 1000.0,
            details="Unified eval-driven-qa scorecard schema validated",
            repro_cmd=repro,
        )
    )

    total_ms = (time.perf_counter() - t_all) * 1000.0
    return build_scorecard("self-test", gates, total_ms)


# ---------------------------------------------------------------------------
# CLI Entrypoint
# ---------------------------------------------------------------------------


def _parse_csv(raw: str) -> list[str]:
    return [tok.strip() for tok in raw.split(",") if tok.strip()]


def _print_scorecard_human(scorecard: dict[str, Any]) -> None:
    print(f"\nQuack Voice Eval ({scorecard.get('mode', '?')})")
    print("=" * 96)
    print(f"{'Gate':<32} {'Status':<8} {'Time':>9}  Details")
    print("-" * 96)
    for g in scorecard.get("gates", []):
        print(
            f"{g['id']:<32} {str(g['status']).upper():<8} "
            f"{float(g['duration_ms']):>7.1f}ms  {g['details']}"
        )
        for sc in g.get("subchecks") or []:
            if sc.get("status") != "pass":
                print(
                    f"  subcheck [{str(sc.get('status', '?')).upper()}] "
                    f"{sc.get('id')}: {sc.get('details', '')}"
                )
    print("=" * 96)
    print(
        f"Total ({scorecard.get('total_ms', 0.0):.1f}ms): "
        f"{scorecard.get('passed', 0)} passed, "
        f"{scorecard.get('skipped', 0)} skipped, "
        f"{scorecard.get('failed', 0)} failed"
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Project Quack Layer C1 0 dB Voice Judge, Corpus Builder & Live A/B Bake-Off",
    )
    mode_group = parser.add_mutually_exclusive_group(required=True)
    mode_group.add_argument(
        "--build-corpus",
        action="store_true",
        help="Build & cache the 14-item 16 kHz mono PCM16 EN/HE/RU + adversarial WAV corpus",
    )
    mode_group.add_argument(
        "--score-dir",
        type=Path,
        metavar="DIR",
        help="Run deterministic DSP + gemini-3.8-flash multimodal judge + hard release gates on DIR",
    )
    mode_group.add_argument(
        "--calibrate-judge",
        type=Path,
        metavar="GOLD_LABELS_JSON",
        help=f"Compute exact Cohen's kappa, TPR, and TNR against human gold labels (min kappa={JUDGE_MIN_KAPPA:.2f})",
    )
    mode_group.add_argument(
        "--bakeoff",
        action="store_true",
        help="[DEPRECATED] Legacy v1 single-turn WS bakeoff (use `tools/quack-eval.py --gate release`; requires --allow-legacy-bakeoff)",
    )
    mode_group.add_argument(
        "--multiturn",
        action="store_true",
        help="Run continuous single-session EN->HE->RU->EN cross-language benchmark",
    )
    mode_group.add_argument(
        "--self-test",
        action="store_true",
        help="Run offline $0 deterministic verification + negative controls",
    )

    parser.add_argument(
        "--allow-legacy-bakeoff",
        action="store_true",
        help="Explicit opt-in required to invoke deprecated legacy v1 --bakeoff",
    )

    parser.add_argument(
        "--extended",
        action="store_true",
        help="Include extended kitchen-reverb, YouTube voice routing & post-wake silence turns (19 total)",
    )

    parser.add_argument(
        "--corpus-dir",
        type=Path,
        default=DEFAULT_CORPUS_DIR,
        help=f"Corpus cache directory (default: {DEFAULT_CORPUS_DIR})",
    )
    parser.add_argument(
        "--sound-packs-dir",
        type=Path,
        default=DEFAULT_SOUND_PACKS_DIR,
        help="Stock v3.0 directory or release tar for adv_jet_8s (uses synthetic roar when absent)",
    )
    parser.add_argument(
        "--tts-model",
        default=DEFAULT_TTS_MODEL,
        help=f"Explicit pinned Gemini TTS model for --build-corpus (default: {DEFAULT_TTS_MODEL})",
    )
    parser.add_argument(
        "--force-rebuild",
        action="store_true",
        help="Regenerate cached corpus WAVs even if valid",
    )
    parser.add_argument(
        "--offline-only",
        action="store_true",
        help="With --build-corpus, build only the 3 offline non-speech adversarial fixtures",
    )
    parser.add_argument(
        "--judge-model",
        default=DEFAULT_JUDGE_MODEL,
        help=f"Explicit pinned multimodal judge model (default: {DEFAULT_JUDGE_MODEL})",
    )
    parser.add_argument(
        "--judge-cache-dir",
        type=Path,
        default=DEFAULT_JUDGE_CACHE_DIR,
        help=f"SHA-256 disk cache directory for judge results (default: {DEFAULT_JUDGE_CACHE_DIR})",
    )
    parser.add_argument(
        "--models",
        default=",".join(DEFAULT_BAKEOFF_MODELS),
        help="Comma-separated Gemini Live model IDs for --bakeoff",
    )
    parser.add_argument(
        "--voices",
        default=",".join(DEFAULT_BAKEOFF_VOICES),
        help="Comma-separated prebuilt Gemini Live voice names for --bakeoff",
    )
    parser.add_argument(
        "--turns",
        default="all",
        help="Comma-separated corpus turn IDs or 'all' (default: all)",
    )
    parser.add_argument(
        "--out",
        type=Path,
        default=Path("/tmp/quack-voice-bakeoff"),
        help="Output directory for --bakeoff WAVs, turns.json, and leaderboard",
    )
    parser.add_argument(
        "--pairwise-top",
        type=int,
        default=4,
        help="Top-N candidates for symmetric (A,B)/(B,A) pairwise swap (default: 4)",
    )
    parser.add_argument(
        "--concurrency",
        type=int,
        default=2,
        help="Max concurrent live WS turns during --bakeoff (default: 2)",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        help="Print ONLY a single valid unified eval-driven-qa JSON scorecard to stdout",
    )

    args = parser.parse_args(argv)

    if args.self_test:
        scorecard = run_self_test()
        if args.json:
            print(json.dumps(scorecard, indent=2))
        else:
            _print_scorecard_human(scorecard)
        return 0 if scorecard["failed"] == 0 else 1

    if args.build_corpus:
        t0 = time.perf_counter()
        active_specs = ALL_CORPUS_SPEC if args.extended else CORPUS_SPEC
        manifest = build_corpus(
            corpus_dir=args.corpus_dir,
            tts_model=args.tts_model,
            sound_packs_dir=args.sound_packs_dir,
            force_rebuild=args.force_rebuild,
            offline_only=args.offline_only,
            extended=args.extended,
        )
        expected_count = (
            sum(1 for s in active_specs if s["kind"] == "non_speech")
            if args.offline_only
            else len(active_specs)
        )
        total_ms = (time.perf_counter() - t0) * 1000.0
        repro = f"python3 tools/quack-voice-bakeoff.py --build-corpus --corpus-dir {shlex.quote(str(args.corpus_dir))}"
        gates = [
            GateResult(
                id="corpus-build-and-validate",
                status="pass" if len(manifest["items"]) == expected_count else "fail",
                duration_ms=total_ms,
                details=(
                    f"{len(manifest['items'])}/{expected_count} valid 16 kHz mono PCM16 WAVs "
                    f"(built={manifest['built_count']}, cached={manifest['cached_count']}, "
                    f"tts={manifest['tts_model']})"
                ),
                repro_cmd=repro,
                artifacts=[str(args.corpus_dir / "manifest.json")],
                subchecks=[
                    {
                        "id": it["id"],
                        "status": "pass",
                        "details": f"{it['duration_ms']}ms rms={it['rms_dbfs']}dBFS {it['source']}",
                    }
                    for it in manifest["items"]
                ],
            )
        ]
        scorecard = build_scorecard("build-corpus", gates, total_ms, summary=manifest)
        if args.json:
            print(json.dumps(scorecard, indent=2))
        else:
            _print_scorecard_human(scorecard)
            print(f"\nCorpus manifest: {args.corpus_dir / 'manifest.json'}")
            for it in manifest["items"]:
                print(
                    f"  {it['id']:<16} {it['kind']:<10} lang={it['expected_lang']:<4} "
                    f"{it['duration_ms']:>5}ms  rms={it['rms_dbfs']:>6.1f}dBFS  {it['source']}"
                )
        return 0 if scorecard["failed"] == 0 else 1

    if args.score_dir is not None:
        res = score_directory(
            target_dir=args.score_dir,
            judge_model=args.judge_model,
            cache_dir=args.judge_cache_dir,
        )
        scorecard = res["scorecard"]
        if args.json:
            print(json.dumps(scorecard, indent=2))
        else:
            _print_scorecard_human(scorecard)
            print(f"\nDetailed report: {res['report_path']}")
        return 0 if scorecard["failed"] == 0 else 1

    if args.calibrate_judge is not None:
        try:
            res = calibrate_judge_file(args.calibrate_judge)
        except (OSError, json.JSONDecodeError, ValueError) as exc:
            repro = f"python3 tools/quack-voice-bakeoff.py --calibrate-judge {shlex.quote(str(args.calibrate_judge))} --json"
            gate = GateResult(
                id="c1-judge-calibration-kappa",
                status="fail",
                duration_ms=0.0,
                details=f"calibration error: {exc}",
                repro_cmd=repro,
                artifacts=[str(args.calibrate_judge)],
            )
            scorecard = build_scorecard("calibrate-judge", [gate], 0.0)
            if args.json:
                print(json.dumps(scorecard, indent=2))
            else:
                _print_scorecard_human(scorecard)
            return 1
        scorecard = res["scorecard"]
        if args.json:
            print(json.dumps(scorecard, indent=2))
        else:
            _print_scorecard_human(scorecard)
        return 0 if scorecard["failed"] == 0 else 1

    if args.bakeoff:
        if not args.allow_legacy_bakeoff:
            print(
                "[DEPRECATED] Legacy v1 single-turn `--bakeoff` has been replaced by the unified "
                "3-gate CLI: `python3 tools/quack-eval.py --gate release --json`.\n"
                "Pass `--allow-legacy-bakeoff` only if you intentionally need the legacy standalone "
                "Python WebSocket probe.",
                file=sys.stderr,
            )
            return 2
        print(
            "[DEPRECATED] Running legacy v1 `--bakeoff` via --allow-legacy-bakeoff; "
            "prefer `python3 tools/quack-eval.py --gate release --json` for release validation.",
            file=sys.stderr,
        )
        models = _parse_csv(args.models)
        voices = _parse_csv(args.voices)
        if args.turns.strip().lower() == "all":
            manifest_ids: list[str] = []
            manifest_path = args.corpus_dir / "manifest.json"
            if manifest_path.is_file():
                try:
                    manifest_data = json.loads(manifest_path.read_text(encoding="utf-8"))
                    manifest_ids = [it["id"] for it in manifest_data.get("items", []) if it.get("id")]
                except Exception:
                    manifest_ids = []
            if args.extended:
                turn_ids = [spec["id"] for spec in ALL_CORPUS_SPEC]
            elif manifest_ids and all(tid in CORPUS_BY_ID for tid in manifest_ids) and len(manifest_ids) >= len(ALL_CORPUS_SPEC):
                turn_ids = manifest_ids
            else:
                turn_ids = [spec["id"] for spec in CORPUS_SPEC]
        else:
            turn_ids = _parse_csv(args.turns)
        res = asyncio.run(
            run_bakeoff_async(
                models=models,
                voices=voices,
                turn_ids=turn_ids,
                corpus_dir=args.corpus_dir,
                out_dir=args.out,
                pairwise_top=args.pairwise_top,
                judge_model=args.judge_model,
                cache_dir=args.judge_cache_dir,
                concurrency=args.concurrency,
            )
        )
        scorecard = res["scorecard"]
        if args.json:
            print(json.dumps(scorecard, indent=2))
        else:
            print(res["leaderboard_md"])
            _print_scorecard_human(scorecard)
            print(f"\nArtifacts: {res['leaderboard_path']} , {res['summary_path']}")
        return 0 if scorecard["failed"] == 0 else 1

    if args.multiturn:
        models = _parse_csv(args.models)
        voices = _parse_csv(args.voices)
        voice = voices[0] if voices else "Aoede"
        res = asyncio.run(
            run_multiturn_probe_async(
                models=models,
                voice=voice,
                corpus_dir=args.corpus_dir,
                out_dir=args.out,
                judge_model=args.judge_model,
                cache_dir=args.judge_cache_dir,
            )
        )
        scorecard = res["scorecard"]
        if args.json:
            print(json.dumps(scorecard, indent=2))
        else:
            print(res["leaderboard_md"])
            _print_scorecard_human(scorecard)
            print(f"\nArtifacts: {res['leaderboard_path']} , {res['summary_path']}")
        return 0 if scorecard["failed"] == 0 else 1

    return 2


if __name__ == "__main__":
    sys.exit(main())
