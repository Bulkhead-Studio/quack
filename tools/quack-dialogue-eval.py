#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
"""Score identical synthetic voice conversations against the deployed voice transports.

Prepare once on macOS with --prepare --fixtures DIR. Reuse that immutable directory
for both providers. Only --live connects. Tool effects are simulated and no audio is played.
"""

from __future__ import annotations

import argparse
from array import array
from collections import Counter
import contextlib
import fcntl
import hashlib
import io
import json
import math
from pathlib import Path
import random
import re
import unicodedata
import subprocess
import sys
import tempfile
import time
import uuid
import wave

ROOT = Path(__file__).resolve().parents[1]
SPEC = ROOT / "eval/dialogue.json"
CREDITS = ROOT / "eval/dialogue-credits.json"
INTERACTIONS = ROOT / "eval/dialogue-interactions.json"
CHOICES = ROOT / "eval/dialogue-choices.json"
FAMILY = ROOT / "eval/dialogue-household.json"
PHRASES = ROOT / "eval/household-phrases.json"
MODELS = ("grok-voice-latest", "gpt-live-1.2-codex")
RATE = 16000
RESPONSE_MS = 2200
FAMILY_GAP_MS = 350  # Total virtual speaker starvation allowed during a short phrase.
FAMILY_AUDIO_MS = 3500  # Same PCM limit as voice_xai_grok/sound.rs.
SCRIPTS = frozenset(("en", "he", "ru", "empty", "mixed", "out_of_household"))
TURN_ERRORS = frozenset(("response_timeout", "turn_timeout", "pcm_send_failed", "connection_closed",
                         "receive_failed", "tool_limit", "tool_reply_failed", "undeclared_tool",
                         "invalid_output_audio", "empty_response", "provider_error",
                         "provider_go_away", "transcript_limit", "skipped_depleted", "rate_limited",
                         "fixture_setup_failed", "interrupt_failed"))
RECORDINGS = ("requested", "wrong_title", "wrong_artist", "wrong_version", "no_match")
# The household complaint behind each code grade() can emit. The promotion self-test rejects an unlisted code.
COMPLAINTS = {
    "slow": frozenset(("slow_response", "slow_action", "slow_completion")),
    "misheard": frozenset(("recognition_mismatch", "missing_stop_clause", "no_final_words")),
    "unannounced": frozenset(("no_speech", "spoken_target_unverified", "bad_sound_intro",
                              "bad_sound_intro_audio", "pre_play_speech_suppressed")),
    "clunky": frozenset(("audio_gap", "unverified_playout", "output_clipping", "incomplete", "transport_error",
                         "extra_completion", "response_before_input_finished", "false_rejection",
                         "missed_interrupt", "unexpected_interrupt")),
    "wording": frozenset(("reply_language", "reply_length", "long_reply", "wrong_spoken_content",
                          "model_phrase_mismatch", "unexpected_speech", "tool_speech", "unexpected_device_prompt")),
    "wrong": frozenset(("wrong_tool_sequence", "wrong_action", "wrong_target", "wrong_sound", "wrong_take",
                        "wrong_recording", "wrong_tool_language", "wrong_timer_state", "wrong_duration_secs",
                        "wrong_reason", "wrong_game_move", "wrong_starting_music_state",
                        "wrong_final_music_state", "unexpected_timer_change", "unrequested_tool",
                        "repeated_tool", "blocked_action", "withdrawn", "timer_conflict")),
}
# Diagnostic severity buckets so severe wrong-tool/silent failures (e.g. holdoutcow-he) and
# latency failures (e.g. paused-*) are never buried under phrase-format disobedience (digit-*).
FAILURE_BUCKETS = (
    ("severe_action_or_silent", frozenset((
        "no_speech", "bad_sound_intro", "bad_sound_intro_audio", "pre_play_speech_suppressed",
        "recognition_mismatch", "missing_stop_clause", "no_final_words",
        "incomplete", "transport_error", "extra_completion", "response_before_input_finished",
        "false_rejection", "missed_interrupt", "unexpected_interrupt",
        "tool_speech", "unexpected_device_prompt",
        "wrong_tool_sequence", "wrong_action", "wrong_target", "wrong_sound", "wrong_take",
        "wrong_recording", "wrong_timer_state", "wrong_duration_secs", "wrong_reason",
        "wrong_game_move", "wrong_starting_music_state", "wrong_final_music_state",
        "unexpected_timer_change", "unrequested_tool", "repeated_tool", "blocked_action",
        "withdrawn", "timer_conflict",
    ))),
    ("latency", COMPLAINTS["slow"]),
    ("audio_delivery", frozenset(("audio_gap", "unverified_playout", "output_clipping"))),
    ("announcement_audio_unverified", frozenset(("spoken_target_unverified",))),
    ("phrase_format", frozenset((
        "model_phrase_mismatch", "reply_language", "reply_length", "long_reply",
        "wrong_spoken_content", "unexpected_speech", "wrong_tool_language",
    ))),
)


def summarize_failures(records):
    """Partition failed turns by highest-severity bucket and count raw issue codes."""
    by_bucket = {name: 0 for name, _ in FAILURE_BUCKETS}
    by_issue = Counter()
    for row in records:
        if row.get("status") == "passed":
            continue
        codes = set(row.get("issues") or ()) | set(row.get("projected_issues") or ())
        if not codes and row.get("status") not in (None, "passed"):
            codes = {"transport_error"}
        if "no_speech" in codes:
            codes -= {"unverified_playout", "reply_length", "reply_language",
                      "wrong_spoken_content", "model_phrase_mismatch"}
        by_issue.update(codes)
        for name, members in FAILURE_BUCKETS:
            if codes & members:
                by_bucket[name] += 1
                break
    return dict(by_bucket=by_bucket, by_issue=dict(sorted(by_issue.items())))


def summarize_interruption_recovery(records, spec):
    """IHBench-style post-interruption recovery scoring across interrupted -> follow-up turn pairs.

    After barge-in on an `interrupted` turn, verifies that BOTH the interrupted turn and the
    subsequent spoken request in the same scene complete cleanly without repeating the interrupted
    turn, emitting duplicate/stale completions or side-effects, or losing conversational context.
    Missing expected follow-up turns in evaluated scenes count as failures in the denominator.
    """
    by_scene: dict[str, list[dict]] = {}
    for row in records:
        by_scene.setdefault(row.get("scene", ""), []).append(row)

    cases_out = []
    recovery_latencies = []
    prev_stale_codes = frozenset((
        "extra_completion", "repeated_tool", "continued_after_interrupt",
        "late_audio_after_interrupt", "unexpected_speech",
    ))
    cur_stale_codes = frozenset((
        "extra_completion", "repeated_tool", "response_before_input_finished",
        "unexpected_interrupt", "wrong_tool_sequence", "unexpected_speech",
        "wrong_spoken_content", "wrong_final_music_state",
    ))

    for scene, turns in catalogue(spec):
        if scene not in by_scene:
            continue
        rows = by_scene[scene]
        rows_by_id = {r.get("id"): r for r in rows}
        for idx in range(1, len(turns)):
            prev_case, prev_lang, _ = turns[idx - 1]
            cur_case, cur_lang, _ = turns[idx]
            if prev_case.get("reply") != "interrupted":
                continue
            prev_row = rows_by_id.get(prev_case["id"])
            cur_row = rows_by_id.get(cur_case["id"])
            prev_codes = (
                (set(prev_row.get("issues") or ()) | set(prev_row.get("projected_issues") or ()))
                if prev_row else {"missing_turn"}
            )
            cur_codes = (
                (set(cur_row.get("issues") or ()) | set(cur_row.get("projected_issues") or ()))
                if cur_row else {"missing_turn"}
            )
            interrupt_ok = bool(
                prev_row
                and prev_row.get("status") in ("passed", "failed")
                and "missed_interrupt" not in prev_codes
                and prev_row.get("interrupt_delay_ms") is not None
            )
            # Check BOTH the interrupted turn (for extra_completion / late bleed) AND the recovery
            # turn + any later turns in the same scene for stale/wrong side-effects.
            later_bleed = False
            if cur_row is not None:
                cur_pos = next((i for i, r in enumerate(rows) if r is cur_row), len(rows))
                for later in rows[cur_pos + 1 :]:
                    l_codes = set(later.get("issues") or ()) | set(later.get("projected_issues") or ())
                    if l_codes & cur_stale_codes:
                        later_bleed = True
                        break
            prev_bleed = bool(prev_codes & prev_stale_codes)
            cur_bleed = bool(cur_codes & cur_stale_codes)
            no_repeat_or_stale = bool(
                prev_row
                and cur_row
                and prev_row.get("status") in ("passed", "failed")
                and cur_row.get("status") in ("passed", "failed")
                and not prev_bleed
                and not cur_bleed
                and not later_bleed
            )
            behavior_ok = bool(
                cur_row
                and cur_row.get("status") in ("passed", "failed")
                and not (cur_codes - COMPLAINTS["slow"])
            )
            recovered_cleanly = bool(
                interrupt_ok and no_repeat_or_stale and cur_row is not None and cur_row.get("status") == "passed"
            )
            behavior_recovered = bool(interrupt_ok and no_repeat_or_stale and behavior_ok)
            reasons = []
            if prev_row is None:
                reasons.append("missing_interrupt_turn")
            elif not interrupt_ok:
                reasons.append("interrupt_missed")
            if cur_row is None:
                reasons.append("missing_recovery_turn")
            if prev_bleed or cur_bleed or later_bleed:
                reasons.append("duplicate_or_stale_completion")
            if cur_row is not None and not behavior_ok:
                if cur_row.get("status") not in ("passed", "failed"):
                    reasons.append(f"turn_{cur_row.get('status')}")
                else:
                    reasons.append("context_lost_or_incomplete")
            elif cur_row is not None and (cur_codes & COMPLAINTS["slow"]):
                reasons.append("slow_recovery")
            resp_ms = cur_row.get("projected_response_ms") if cur_row else None
            if resp_ms is not None and behavior_recovered:
                recovery_latencies.append(resp_ms)
            cases_out.append(dict(
                scene=scene,
                lang=cur_lang or prev_lang,
                interrupt_turn=prev_case["id"],
                recovery_turn=cur_case["id"],
                interrupt_ok=interrupt_ok,
                no_repeat_or_stale=no_repeat_or_stale,
                behavior_recovered=behavior_recovered,
                recovered_cleanly=recovered_cleanly,
                recovery_response_ms=resp_ms,
                failure_reasons=reasons,
            ))
    n = len(cases_out)
    clean_cnt = sum(1 for c in cases_out if c["recovered_cleanly"])
    beh_cnt = sum(1 for c in cases_out if c["behavior_recovered"])
    return dict(
        attempted=n,
        clean_interrupts=sum(1 for c in cases_out if c["interrupt_ok"]),
        no_repeat_or_stale=sum(1 for c in cases_out if c["no_repeat_or_stale"]),
        recovered_cleanly=clean_cnt,
        behavior_recovered=beh_cnt,
        recovery_rate=round(clean_cnt / n, 4) if n else None,
        behavior_recovery_rate=round(beh_cnt / n, 4) if n else None,
        recovery_response_ms=stats(recovery_latencies),
        cases=cases_out,
    )
# What a voice change may claim. `compound` is any failure in a two-part request. `maintenance` claims nothing.
VOICE_TARGETS = (*COMPLAINTS, "compound", "maintenance")
SOUND_INTRO_REASONS = frozenset((
    "empty", "too_long", "multi_sentence", "repeated_word", "stage_direction",
    "onomatopoeia", "signoff", "script_drift", "tool_speech",
    "bounds_or_duplicate_part", "deadline_expired", "empty_or_odd_pcm", "incomplete_status",
))
SOUND_INTRO_REPEAT_EXEMPT = frozenset(("a", "an", "the", "of", "and", "de", "של", "את", "и"))
SOUND_INTRO_STAGE_DIRECTIONS = frozenset((
    "silence", "silent", "quietly", "shh", "shhh", "hush", "muted",
    "שתיקה", "שקט", "בשקט", "הקשבה", "השתקה", "ששש",
    "тихо", "тишина", "молча", "молчание", "тсс",
))
SOUND_INTRO_ONOMATOPOEIA = frozenset((
    "moo", "mooo", "moooo", "woof", "ruff", "arf", "meow", "mew", "oink", "bawk",
    "baa", "baaa", "neigh", "hee", "haw", "rawr", "ribbit", "bzzz", "vroom", "toot",
    "choo", "ooh", "aah", "ding", "dong",
    "מו", "מוו", "מווו", "הב", "האו", "מיאו", "קוקוריקו", "גע", "אוינק",
    "בהה", "ממה", "בזז", "ורום", "טוט", "דינג", "דונג", "קווה",
    "му", "муу", "гав", "мяу", "хрю", "кукареку", "кря", "бе", "бее", "мее",
    "иго", "ква", "жж", "жжж", "динь", "дон", "врум",
))
SOUND_INTRO_BANNED_SIGNOFFS = (
    "enjoy", "playing now", "is playing", "sound is playing", "hope this",
    "listening", "תהנו", "מתנגן עכשיו",
)


# Accept any natural phrase that names the animal. A fixed list of phrases failed good announcements.
# INVARIANT: refusals and searching can also name it, and never pass.
ANIMALS = {
    "cow": dict(en=r"cows?", he=r"פר(?:ה|ות)", ru=r"коров\w*|буренк\w*"),
    "duck": dict(en=r"duck(?:s|y|ies?|lings?)?", he=r"ברוו?ז\w*", ru=r"ут(?:к|ок|оч|ен|ят|ин)\w*"),
    "cat": dict(en=r"cats?|kitt(?:y|ies|ens?)", he=r"חת(?:ול|לתול)\w*",
                ru=r"кош(?:к|ек|еч|ач)\w*|кот(?:а|у|ы|ов|ик\w*|ен\w*|ят\w*)?|кис(?:а|у|к\w*)"),
    "dog": dict(en=r"dog(?:s|gy|gies?)?|pup(?:s|py|pies)?", he=r"כלב\w*",
                ru=r"соба[кч]\w*|п(?:ес|с)(?:а|у|ы|ик\w*)?|щен\w*"),
    "other": dict(en=r"horse|sheep|goat|pig|frog|owl|wolf|whale|chicken|rooster|lion|tiger|digit",
                  he=r"סוס|כבשה|עז|חזיר|צפרדע|ינשוף|זאב|לוויתן|תרנגול(?:ת)?|אריה|נמר|סי?פרה",
                  ru=r"лошадь|овца|коза|свинья|лягушка|сова|волк|кит|курица|петух|лев|тигр|цифр[ауы]"),
}
# WHY: the recognizer spells two short Hebrew words in many ways. "הנה פרה" came back as "הנפרה" and "הינה פרא",
# and a correct announcement failed. Compare what the ear hears: consonants, with the letters that sound alike merged.
HE_TITLES = dict(cow="פרה", duck="ברווז", cat="חתול", dog="כלב")
HE_SOUNDS = str.maketrans(dict.fromkeys("אהויע", "") | dict(zip("טקךםןץף", "תככמנצפ")))
HERE_IS = dict(en=r"\bhere (?:s|is|are|comes?)\b", he=r"\bהי?נה\b", ru=r"\bвот\b")
NOT_AN_INTRO = {lang: frozenset(text.split()) for lang, text in dict(
    en="no not t cannot cant dont wont couldnt didnt isnt unable sorry unavailable missing fail failed error without "
       "instead did should shall would want mean meant which or maybe looking searching trying wait moment second loading",
    he="לא אין איני אינני אינו אינה אי מצטער מצטערת סליחה חסר חסרה נכשל נכשלה תקלה שגיאה בלי במקום האם רוצה רוצים "
       "התכוונת התכוונתם או אולי מחפש מחפשת רגע שנייה שניה מנסה טוען טוענת",
    ru="не нет нельзя без извини извините прости простите отсутствует отсутствуют недоступен недоступна недоступно "
       "ошибка сбой хочешь хотите или вместо имел имела имели ищу поищу найду подожди подождите минутку минуту "
       "секунду секундочку пробую загружаю ли").items()}


def presented_part(lang, tokens):
    """Politeness can come before "here is", as in "No problem, here's a cow"."""
    text = " ".join(tokens)
    starts = [m.start() for m in re.finditer(HERE_IS[lang], text)]
    return text[starts[-1]:].split() if starts else tokens


def by_ear(text):
    """Hebrew consonants as they sound. Spelling, vowels and word breaks drop out."""
    return text.replace(" ", "").replace("וו", "ב").translate(HE_SOUNDS)


def sounds_like_here_is(title, tokens):
    """The ear hears "הנה <title>", however it is spelled. No other word fits."""
    return 1 <= len(tokens) <= 3 and by_ear("".join(tokens)) == by_ear("הנה" + title)


def names_only(animal, lang, tokens):
    """The phrase presents this animal and mentions no other."""
    prefix = "[ולבהכמש]{0,3}" if lang == "he" else ""
    named = {kind for kind, forms in ANIMALS.items() for token in tokens
             if re.fullmatch(f"{prefix}(?:{forms[lang]})", token)}
    return named == {animal}


def sound_intro_audio_valid(tokens):
    """Audit rendered Sound Pack intro audio independently of provider captions."""
    # "Here's" is one word. words() splits it, and the leftover "s" is no repetition either.
    tokens = [tok for tok in tokens if tok not in ("s", "t", "d", "m", "ll", "re", "ve")]
    if not 1 <= len(tokens) <= 6:
        return False
    joined = " ".join(tokens)
    if any(phrase in joined for phrase in SOUND_INTRO_BANNED_SIGNOFFS):
        return False
    # A stretched "mooooo" is still an imitation.
    stretched = {re.sub(r"(.)\1{2,}", r"\1" * n, tok) for tok in tokens for n in (1, 2) if re.search(r"(.)\1{2,}", tok)}
    if stretched & SOUND_INTRO_ONOMATOPOEIA:
        return False
    counts = Counter()
    for tok in tokens:
        if tok in SOUND_INTRO_STAGE_DIRECTIONS or tok in SOUND_INTRO_ONOMATOPOEIA:
            return False
        counts[tok] += 1
        if counts[tok] >= 3 or (counts[tok] >= 2 and tok not in SOUND_INTRO_REPEAT_EXEMPT):
            return False
    return True


def summarize_call(call):
    """Bound the diagnostic vocabulary even with a malformed child report."""
    args = call["arguments"]
    known = ("music", "sounds", "weather", "clock_now", "timer", "media_stop", "conversation_end",
             "web_search", "youtube", "canvas_show", "canvas_interact", "canvas_close", "screen_act", "device_control")
    row = dict(name=call["name"] if call["name"] in known else "other")
    for key, options in (("action", ("play", "resume", "stop", "pause", "replay", "different", "set",
                                    "cancel", "add_secs", "list", "get", "show", "create", "discover", "search", "ambient")),
                         ("lang", ("en", "he", "ru")), ("reason", ("done", "not_addressed"))):
        if args.get(key) in options:
            row[key] = args[key]
    if ((row["name"] == "music" and call.get("applied_action") in ("pause", "resume", "stop"))
            or (row["name"] == "sounds" and call.get("applied_action") in ("play", "replay", "different"))):
        row["applied_action"] = call["applied_action"]
    if row["name"] == "timer" and type(args.get("duration_secs")) is int and 1 <= args["duration_secs"] <= 86400:
        row["duration_secs"] = args["duration_secs"]
    if row["name"] == "timer" and type(call.get("applied_duration_secs")) is int and 1 <= call["applied_duration_secs"] <= 86400:
        row["applied_duration_secs"] = call["applied_duration_secs"]
    for key in ("query_match", "effective_query_match", "sound_match", "withdrawn", "blocked_game",
                "timer_conflict", "deduplicated", "blocked_retry", "blocked_story"):
        if type(call.get(key)) is bool:
            row[key] = call[key]
    for key in ("query_shape", "input_shape"):
        shape = call.get(key)
        if isinstance(shape, dict) and type(shape.get("words")) is int and 0 <= shape["words"] <= 65536:
            row[key] = dict(words=shape["words"], title=shape.get("title") is True, artist=shape.get("artist") is True)
    for key in ("raw_selection", "selection"):
        if call.get(key) in RECORDINGS:
            row[key] = call[key]
    if call.get("take") in ("same", "changed", "initial", "unknown"):
        row["take"] = call["take"]
    return row


# Independent, local speech evidence. The recognizer only gets PCM and a language
# code. Keep this separate from provider scores: short homophones are ambiguous.
ASR_MODEL = "ggml-large-v3-turbo-q5_0.bin"
ASR_SHA = "394221709cd5ad1f40c46e6031ca61bce88931e6e088c188294c6d5a55ffa7e2"


def check_asr(root):
    if not root or not (root / "whisper-cli").is_file() or not (root / ASR_MODEL).is_file():
        raise ValueError("missing local recognizer")
    with (root / ASR_MODEL).open("rb") as data:
        if hashlib.file_digest(data, "sha256").hexdigest() != ASR_SHA:
            raise ValueError("wrong local speech model")
    return root.resolve()


def words(raw):
    marks = unicodedata.normalize("NFC", raw.casefold().replace("ё", "е"))
    text = "".join(c for c in marks if not unicodedata.combining(c))
    return re.findall(r"[^\W_]+", text)


def distance(a, b):
    row = list(range(len(b) + 1))
    for i, x in enumerate(a, 1):
        nxt = [i]
        for j, y in enumerate(b, 1):
            nxt.append(min(row[j] + 1, nxt[-1] + 1, row[j - 1] + int(x != y)))
        row = nxt
    return row[-1]


def decode(root, path, lang):
    return words(transcribe(root, path, lang))


def transcribe(root, path, lang):
    if lang not in ("en", "he", "ru") or path.is_symlink():
        raise ValueError("unknown fixture language or file")
    with wave.open(str(path), "rb") as w:
        rate = w.getframerate()
        if (w.getnchannels() != 1 or w.getsampwidth() != 2 or rate not in (16000, 24000)
                or not 0 < w.getnframes() <= rate * 30):
            raise ValueError("unrecognized fixture format")
        audio = w.readframes(w.getnframes())
    if rate != RATE:
        audio = subprocess.run(["ffmpeg", "-nostdin", "-loglevel", "error", "-f", "s16le",
                                "-ar", "24000", "-ac", "1", "-i", "pipe:0", "-ar", "16000",
                                "-f", "s16le", "pipe:1"], input=audio, capture_output=True,
                               check=True, timeout=10).stdout
    # Leading and trailing silence preserve consonants at word boundaries.
    wav = io.BytesIO()
    with wave.open(wav, "wb") as out:
        out.setparams((1, 2, RATE, 0, "NONE", "not compressed"))
        out.writeframes(bytes(6400) + audio + bytes(16000))
    # The full encoder context matters even on short utterances. Shrinking
    # it made the verifier itself repeat otherwise clean synthetic words.
    r = subprocess.run([root / "whisper-cli", "-m", root / ASR_MODEL, "-nt", "-np", "-otxt",
                        "-of", "-", "-nf", "-l", lang, "-t", "8", "-f", "-"],
                       input=wav.getvalue(), capture_output=True, timeout=120, check=True)
    return r.stdout.decode(errors="replace")


def catalog_words_preserved(case, reference, heard):
    """A localized pronunciation may contain none of the catalog's written words."""
    if not case.get("track"):
        return None
    target = Counter(words(case["query"]))
    return target <= Counter(heard) if target <= Counter(reference) else None


def family_input_preserved(case, heard):
    """Check the critical words of the synthetic source before spending a model trial."""
    def last(terms):
        return max((i for i, word in enumerate(heard) if word in terms), default=-1)

    cow = last({"cow", "פרה", "הפרה", "לפרה", "корова", "коровы", "корову"})
    digit = last({"digit", "ספרה", "הספרה", "סיפרה", "הסיפרה", "цифра", "цифру"})
    stop = last({"stop", "עצור", "תעצור", "תפסיק", "останови", "выключи"})
    if case.get("call") == "music":
        return Counter(words(case["query"])) <= Counter(heard)
    if case.get("call") == "media_stop":
        return stop >= 0 and cow == digit == -1
    if case.get("contrast") == "digit":
        return cow == -1 and 0 <= digit < last({"seven", "שבע", "семь", "7"})
    if case.get("contrast") == "digit_then_cow":
        return 0 <= digit < cow
    if case.get("compound"):
        play = last({"play", "hear", "תשמיע", "ותשמיע", "включи", "послушать"})
        return digit == -1 and 0 <= stop < play < cow
    return case.get("contrast") == "cow" and cow >= 0 and digit == -1


def assess_input(root, bundle, spec, manifest):
    rows = []
    for scene, turns in catalogue(spec):
        for case, lang, reference in turns:
            if not reference:
                continue
            name = lang + "-" + case["id"] + ".wav"
            audio = bundle / name
            if audio.is_symlink() or digest(audio) != manifest["files"][name]:
                raise ValueError("stale audio")
            expected, heard = words(reference), decode(root, audio, lang)
            group = ("coos" if case["id"] == "coo" else case.get("effect")
                     or ("noise" if case.get("noise") else "clean"))
            rows.append(dict(scene=scene, id=case["id"], lang=lang, group=group,
                             reference_words=len(expected), heard_words=len(heard),
                             edits=distance(expected, heard),
                             catalog_words_preserved=catalog_words_preserved(case, expected, heard)))
            if case.get("family"):
                rows[-1]["intent_preserved"] = family_input_preserved(case, heard)
    return rows


def verified_family_inputs(audit, spec, fixture_digest):
    expected = [(scene, case["id"], lang) for scene, turns in catalogue(spec) for case, lang, _ in turns]
    return (audit["suite"] == "fixture-recognition" and audit["model_sha256"] == ASR_SHA
            and audit["fixture_digest"] == fixture_digest and audit["grader_sha256"] == digest(Path(__file__))
            and [(r["scene"], r["id"], r["lang"]) for r in audit["turns"]] == expected
            and all(r["intent_preserved"] is True for r in audit["turns"]))


def spoken_target(case, lang, tokens):
    """Look for the requested word or simulated receipt value, never a provider transcript."""
    if case.get("contrast") == "digit":
        if not tokens:
            return "no_recognition"
        # Require context. The isolated Hebrew number sounded like a different word to the local ASR.
        forms = {"en":r"the digit (?:7|seven)", "he":r"הסי?פרה (?:7|שבע)", "ru":r"цифра (?:7|семь)"}
        return "target_heard" if re.fullmatch(forms[lang], " ".join(tokens)) else "target_not_heard"
    if case.get("must_say"):
        if not tokens:
            return "no_recognition"
        return "target_heard" if tokens == words(case["must_say"]) else "target_not_heard"
    elif case.get("call") == "clock_now":
        options = ("12", "twelve", "noon", "midday", "שתים עשרה", "שתיים עשרה", "двенадцать", "полдень")
    elif case.get("call") == "weather":
        options = ("24", "twenty four", "עשרים וארבע", "двадцать четыре")
    elif case.get("call") == "timer" and case.get("duration_secs") == 420:
        options = ("7", "seven", "שבע", "לשבע", "семь")
    elif case.get("call") == "timer" and case.get("duration_secs") in (180, 240):
        options = (("3", "three", "שלוש", "לשלוש", "три") if case["duration_secs"] == 180
                   else ("4", "four", "ארבע", "לארבע", "четыре"))
    elif case.get("call") == "sounds":
        if not tokens:
            return "no_recognition"
        if not sound_intro_audio_valid(tokens):
            return "bad_sound_intro_audio"
        shown = presented_part(lang, tokens)
        presented = not NOT_AN_INTRO[lang] & set(shown)
        if case.get("action") == ["play"]:
            title = HE_TITLES.get(case["query"]) if lang == "he" else None
            presented = presented and (names_only(case["query"], lang, shown)
                                       or title is not None and sounds_like_here_is(title, tokens))
        return "target_heard" if presented else "target_not_heard"
    else:
        return "unscored"
    if not tokens:
        return "no_recognition"
    for raw in options:
        target = words(raw)
        if any(tokens[i:i + len(target)] == target for i in range(len(tokens))):
            return "target_heard"
    return "target_not_heard"


def audit_reply(root, directory, index, case, lang):
    wav = directory / "result" / f"reply-{index}.wav"
    try:
        if case["reply"] != "speech" or spoken_target(case, lang, []) == "unscored":
            return "unscored"
        if not wav.exists():
            return "no_audio"
        return spoken_target(case, lang, decode(root, wav, lang))
    except (ValueError, OSError, EOFError, wave.Error, subprocess.SubprocessError):
        return "recognizer_failed"
    finally:
        wav.unlink(missing_ok=True)


INTRO_CONTROLS = {
    # The first rows mirror the appliance's own accepted introductions in voice_xai_grok/sound.rs.
    "en": (("Here's a cow!", "Listen to this cow!", "Listen... a cow!", "Here's the sound of a cow", "Here comes a cow",
            "A cow, coming up!", "Sure, here's a cow", "What does the cow say?", "I found a cow!",
            "Music's off, here's a cow", "Can you hear the cow?", "A happy brown cow"),
           ("", "Here's a dog", "Not a cow", "I can't play a cow", "I cant play a cow", "I won’t play a cow",
            "Cannot play cow", "No cow sound", "Sorry, no cow", "Cow sound failed", "Cow unavailable",
            "Did you mean a cow?", "Do you want a cow?", "Which cow?", "A cow or a dog?", "Looking for a cow",
            "One moment, cow", "Here's a digit", "Here's a cow, moo!", "Cow cow cow", "Here's a cow and a horse",
            "Would you like a cow?", "Here is the sound of a cow")),
    "he": (("הנה פרה!", "הנה הפרה שלנו!", "שימו לב, הנה פרה!", "הנה סאונד של פרה!", "הקשיבו לפרה!", "זה הקול של פרה",
            "ככה נשמעת פרה", "בבקשה, פרה", "עצרתי את המוזיקה, הנה פרה", "איך עושה פרה?"),
           ("", "הנה ספרה", "הנה הספרה", "הנה כלב", "לא פרה", "אין קול של פרה", "איני יכול להשמיע פרה",
            "אי אפשר להשמיע פרה", "מצטער, אין פרה", "חסרה פרה", "האם התכוונת לפרה", "רוצה פרה?", "פרה או כלב",
            "מחפש פרה", "רגע, פרה", "הנה פרה מו", "הנה פרה שתיקה", "לא מצאתי פרה")),
    "ru": (("Вот корова!", "Послушай, как мычит корова!", "Вот так говорит корова", "Слушай корову", "Это звук коровы",
            "Музыка выключена, вот корова", "А вот и коровка!"),
           ("", "Вот собака", "Вот цифра", "Не корова", "Нет звука коровы", "Нельзя включить корову",
            "Звук коровы отсутствует", "Не могу включить корову", "Извини, корова недоступна", "Хочешь корову?",
            "Корова или собака", "Ищу корову", "Секунду, корова", "Вот корова тихо", "Вы имели в виду корову?")),
}


def check_family(check, good):
    cases = dict(catalogue(json.loads(FAMILY.read_bytes())))
    rejected = Counter()
    roots = {"cow", "digit", "correction", "compound", "paused", "stoponly",
             "holdoutcow", "holdoutdigit", "holdoutcompound"}
    check.assertEqual(set(cases), {f"{root}-{lang}" for root in roots for lang in ("en", "he", "ru")})
    check.assertEqual(len({(lang, case["id"]) for turns in cases.values() for case, lang, _ in turns}), 39)
    for turns in cases.values():
        for case, _, text in turns:
            check.assertTrue(family_input_preserved(case, words(text)))
            check.assertFalse(family_input_preserved(case, []))
    check.assertFalse(family_input_preserved(cases["cow-he"][0][0], words("איך עושה ספרה")))
    check.assertFalse(family_input_preserved(cases["compound-he"][1][0], words("תעצור את המוזיקה")))
    sound = dict(name="sounds", arguments={"action":"play"}, query_match=True,
                 effective_query_match=True, sound_match=True, take="initial")
    stop = dict(name="media_stop", arguments={})
    music_stop = dict(name="music", arguments={"action":"stop"})
    for lang, intro, digit in (("he", "הנה פרה", "הספרה שבע"), ("en", "Here's a cow", "the digit seven"),
                               ("ru", "Вот корова", "цифра семь")):
        cow = cases["cow-" + lang][0][0]
        number = cases["digit-" + lang][0][0]
        check.assertEqual(spoken_target(cow, lang, words(intro)), "target_heard")
        check.assertEqual(spoken_target(number, lang, words(digit)), "target_heard")
        for phrases, expected in zip(INTRO_CONTROLS[lang], (True, False)):
            for phrase in phrases:
                check.assertIs(spoken_target(cow, lang, words(phrase)) == "target_heard", expected, phrase)
        ok = dict(good, input_class=lang, output_class=lang, projected_music_before=False,
                  projected_music_after=False, checked_audio="target_heard", timer_changed=False, playout_until_ms=4010,
                  recognition={"contrast":"cow"}, calls=[sound])
        check.assertTrue(valid_turn(ok))
        check.assertEqual(turn_status(grade(cow, ok, lang)), "passed")
        check.assertEqual(turn_status(grade(cow, dict(ok, playout_until_ms=4360), lang)), "passed")
        for issue, changes in (
                ("audio_gap", dict(last_audio_ms=12100, turn_done_ms=12110, playout_until_ms=12700)),
                ("audio_gap", dict(playout_until_ms=4361)),
                ("unverified_playout", dict(playout_until_ms=None)),
                ("unverified_playout", dict(last_audio_ms=12100)),
                ("long_reply", dict(output_ms=3501, playout_until_ms=6711)),
                ("slow_action", dict(first_tool_ms=12880, turn_done_ms=12980)),
                ("slow_completion", dict(turn_done_ms=5201))):
            delayed = dict(ok, **changes)
            check.assertTrue(valid_turn(delayed))
            row = grade(cow, delayed, lang)
            check.assertEqual(row["response_ms"], 1020)
            check.assertIn(issue, row["issues"])
            check.assertEqual(turn_status(row), "failed")
        literal = dict(ok, calls=[], first_tool_ms=None, output_words=len(words(digit)), recognition={"contrast":"digit"})
        check.assertEqual(turn_status(grade(number, literal, lang)), "passed")
        check.assertEqual(turn_status(grade(number, dict(literal, calls=[sound]), lang)), "failed")
        # Strict phrase-format guard stays enforced on digit cases, but classifies spoken disobedience
        # as model_phrase_mismatch (wording) instead of conflating it with unannounced sound intros.
        digit_short = {"en": "seven", "he": "שבע", "ru": "семь"}[lang]
        check.assertEqual(spoken_target(number, lang, words(digit_short)), "target_not_heard")
        digit_bad = grade(number, dict(literal, checked_audio="target_not_heard"), lang)
        check.assertEqual(turn_status(digit_bad), "failed")
        check.assertEqual(digit_bad["issues"], ["model_phrase_mismatch"])
        digit_mute = grade(number, dict(literal, first_audio_ms=None, first_voiced_ms=None, last_audio_ms=None,
                                        playout_until_ms=None, output_ms=0, voiced_ms=0, output_words=0,
                                        peak=0, checked_audio="no_audio"), lang)
        check.assertIn("no_speech", digit_mute["issues"])
        check.assertNotIn("model_phrase_mismatch", digit_mute["issues"])
        cow_unverified = grade(cow, dict(ok, checked_audio="target_not_heard"), lang)
        check.assertEqual(turn_status(cow_unverified), "failed")
        check.assertEqual(cow_unverified["issues"], ["spoken_target_unverified"])
        correction = cases["correction-" + lang][0][0]
        for heard, status in (("digit_then_cow", "passed"), ("cow_then_digit", "failed")):
            check.assertEqual(turn_status(grade(correction, dict(ok, recognition={"contrast":heard}), lang)), status)
        both = dict(ok, projected_music_before=True, recognition={"contrast":"cow","stop_before_cow":True})
        # Isolate each reported symptom. Require the right reason and a green neighbor.
        for issue, target, control, fault in (
            ("slow_response", cow, ok, dict(grant_ms=4401)),
            ("recognition_mismatch", cow, ok, dict(recognition={"contrast":"digit"})),
            ("no_speech", cow, ok, dict(first_audio_ms=None, first_voiced_ms=None, last_audio_ms=None,
                                        playout_until_ms=None, output_ms=0, voiced_ms=0, output_words=0,
                                        peak=0, checked_audio="no_audio")),
            ("wrong_tool_sequence", cases["compound-" + lang][1][0], both, dict(calls=[stop])),
            ("audio_gap", cow, ok, dict(playout_until_ms=4361)),
        ):
            check.assertEqual(turn_status(grade(target, control, lang)), "passed")
            broken = dict(control, **fault)
            check.assertTrue(valid_turn(broken))
            outcome = grade(target, broken, lang)
            check.assertIn(issue, outcome["projected_issues"])
            check.assertEqual(turn_status(outcome), "failed")
            rejected[issue] += 1
        for scene in ("compound", "paused", "holdoutcompound"):
            setup, task = (c for c, _, _ in cases[f"{scene}-{lang}"])
            check.assertTrue(setup["music_after"] and task["music_before"] and task["compound"])
            for calls in ([sound], [stop, sound], [music_stop, sound]):
                row = grade(task, dict(both, calls=calls), lang)
                check.assertEqual(turn_status(row), "passed")
                check.assertEqual(len(row["actions"]), len(calls))
            for changes in (dict(calls=[stop]), dict(calls=[sound, stop]), dict(calls=[sound, sound]),
                            dict(calls=[stop, dict(sound, take="unknown")]), dict(projected_music_after=True),
                            dict(projected_music_before=False), dict(recognition={"contrast":"cow"}),
                            dict(calls=[dict(sound, sound_match=False)]), dict(checked_audio="unscored"),
                            dict(checked_audio=None), dict(checked_audio="target_not_heard"),
                            dict(first_voiced_ms=None, voiced_ms=0), dict(first_voiced_ms=4401)):
                check.assertEqual(turn_status(grade(task, dict(both, **changes), lang)), "failed", changes)
        stop_only = cases["stoponly-" + lang][1][0]
        silent = dict(both, calls=[stop], output_ms=0, output_words=0, voiced_ms=0,
                      recognition={"heard_stop":True, "contrast":"neither"},
                      first_audio_ms=None, first_voiced_ms=None, last_audio_ms=None, playout_until_ms=None, peak=0)
        check.assertEqual(turn_status(grade(stop_only, silent, lang)), "passed")
        check.assertEqual(turn_status(grade(stop_only, dict(silent, recognition={"contrast":"cow"}), lang)), "failed")
        check.assertIn("slow_completion", grade(stop_only, dict(silent, turn_done_ms=4401), lang)["issues"])
        check.assertEqual(turn_status(grade(stop_only, dict(silent, calls=[stop, sound]), lang)), "failed")
    return sum(map(len, cases.values())), rejected


def self_test():
    from unittest import TestCase
    from unittest.mock import Mock, patch
    check = TestCase()
    check.assertEqual(distance(words("Hello world!"), words("world")), 1)
    for cue in ("Tree", "עץ", "Дерево"):
        check.assertEqual(spoken_target(dict(must_say=cue), "en", words(cue)), "target_heard")
        check.assertEqual(spoken_target(dict(must_say=cue), "en", words(cue+"s")), "target_not_heard")
    for phrase, answer in (("not rainbow", "rainbow"), ("לא קשת", "קשת"), ("не радуга", "радуга")):
        check.assertEqual(spoken_target(dict(must_say=answer), "en", words(phrase)), "target_not_heard")
    check.assertEqual(spoken_target(dict(call="timer", duration_secs=240), "en", words("three minutes")),
                      "target_not_heard")
    check.assertEqual(spoken_target(dict(call="weather"), "ru", words("Двадцать четыре градуса")),
                      "target_heard")
    case = dict(call="timer", action=["set"], duration_secs=180, reply="speech")
    good = dict(input_ms=2000, preroll_ms=200, eos_ms=2600, first_audio_ms=3210,
                first_tool_ms=2930, input_class="en", output_class="en", output_ms=800,
                first_voiced_ms=3220, voiced_ms=600, clipped_samples=0,
                first_input_text_ms=1850, final_input_text_ms=2680, turn_done_ms=4230,
                last_audio_ms=4010, speech_start_ms=330,
                admission="heard", grant_ms=2680, held_back=False, timer_state="running", timer_ok=True,
                peak=1900, completions=1, premature=0, complete=True, quiet=False,
                device_prompt=False, tool_speech=False, output_words=4, error=None, calls=[dict(name="timer", arguments={"action":"set","duration_secs":180})])
    check.assertEqual(grade(case, good, "en")["issues"], [])
    # A correct weather call cannot excuse an earlier timer firing a second
    # time. Check the observed store even if the tool sequence looks clean.
    followup = dict(call="weather", reply="speech")
    for changed in (False, True):
        weather = dict(good, calls=[dict(name="weather", arguments={"action":"get"})],
                       timer_state="running", timer_changed=changed)
        result = grade(followup, weather, "en")
        for layer in ("issues", "projected_issues"):
            check.assertEqual(result[layer], ["unexpected_timer_change"] if changed else [])
    wire = dict(good, timer_changed=True)
    # A stopped recognizer must leave the other timings ungraded and private.
    with tempfile.TemporaryDirectory() as tmp:
        turns = [(dict(case, id="timer"), "en", "PRIVATE")] * 2
        reported = [dict(wire, first_voiced_ms=3220 + i, private="PRIVATE") for i in range(2)]
        with patch.dict(globals(), audit_reply=Mock(side_effect=["target_heard", InterruptedError()])):
            with check.assertRaises(InterruptedError):
                audit_replies(None, Path(tmp), reported, turns)
        pending = (Path(tmp) / "pending-audio.jsonl").read_text()
        check.assertNotIn("PRIVATE", pending)
        check.assertNotIn("passed", pending)
        initial, first = map(json.loads, pending.splitlines())
        check.assertEqual(initial["status"], "pending_audio")
        check.assertEqual([t["response_ms"] for t in initial["turns"]], [1020, 1021])
        check.assertEqual(first, dict(index=0, audio_check="target_heard"))
    check.assertEqual(grade(case, dict(wire, native_ms=2600), "en")["native_ms"], 400)
    check.assertIsNone(grade(case, wire, "en")["native_ms"])
    local = grade(case, dict(wire, local_lookup_ms=2900), "en")
    check.assertEqual(local["local_lookup_ms"], 700)
    check.assertIsNone(local["native_ms"])
    check.assertTrue(valid_turn(dict(wire, admission="local_lookup", local_lookup_ms=2900)))
    for malformed in (True, "private", -1, 55001):
        check.assertFalse(valid_turn(dict(wire, native_ms=malformed)))
        check.assertFalse(valid_turn(dict(wire, local_lookup_ms=malformed)))
    check.assertFalse(valid_turn(good))
    check.assertIn("wrong_timer_state", grade(case, dict(good, timer_changed=False), "en")["issues"])
    for speech, expected in (("Timer for three minutes", "passed"), ("Timer for four minutes", "failed")):
        audio = spoken_target(case, "en", words(speech))
        check.assertEqual(turn_status(grade(case, dict(good, checked_audio=audio), "en")), expected)
    for metric in ("tool_speech", "device_prompt", "timer_changed"):
        check.assertFalse(valid_turn(dict(wire, **{metric:"PRIVATE"})))
        check.assertFalse(valid_turn({k:v for k,v in wire.items() if k != metric}))
    for layer in ("issues", "projected_issues"):
        check.assertIn("tool_speech", grade(case, dict(good, tool_speech=True), "en")[layer])
        check.assertIn("unexpected_device_prompt", grade(case, dict(good, device_prompt=True), "en", "gpt-live-1.2-codex")[layer])
        check.assertIn("unexpected_device_prompt", grade(case, dict(good, device_prompt=True), "en", "grok-voice-latest")[layer])
        check.assertIn("bad_sound_intro", grade(case, dict(good, sound_intro_rejected=True), "en")[layer])
        check.assertIn("pre_play_speech_suppressed", grade(case, dict(good, pre_play_speech_suppressed=True), "en")[layer])
        # Stale/duplicate transcript drops are preserved as telemetry metrics without falsely failing benign deduped turns.
        stale_graded = grade(case, dict(good, stale_input_transcript_dropped=1), "en")
        check.assertEqual(stale_graded["stale_input_transcript_dropped"], 1)
        check.assertEqual(stale_graded[layer], [])
    duck_case = dict(call="sounds", action=["play"], query="duck", reply="speech")
    for good_intro, lang in (("Here's a duck!", "en"), ("הנה ברווז!", "he"), ("Вот утка!", "ru")):
        check.assertEqual(spoken_target(duck_case, lang, words(good_intro)), "target_heard")
    for bad_intro, lang in (
        ("Here's a duck. Quack quack!", "en"),
        ("Here's a duck. Silence.", "en"),
        ("Here's a duck enjoy listening", "en"),
        ("הנה ברווז שתיקה", "he"),
        ("Вот утка тихо", "ru"),
        ("Here's a duck moo", "en"),
    ):
        verdict = spoken_target(duck_case, lang, words(bad_intro))
        check.assertEqual(verdict, "bad_sound_intro_audio", bad_intro)
        check.assertIn("bad_sound_intro_audio", grade(duck_case, dict(good, checked_audio=verdict), lang)["issues"])
    for refusal in ("I can't play a duck", "Not a duck", "No duck sound", "Here's a duck and a dog"):
        check.assertEqual(spoken_target(duck_case, "en", words(refusal)), "target_not_heard")
    check.assertEqual(spoken_target(dict(call="sounds", action=["replay"]), "en", words("I can't play that again")),
                      "target_not_heard")
    check.assertEqual(spoken_target(dict(call="sounds", action=["replay"], reply="speech"), "he", words("הנה שוב שתיקה")),
                      "bad_sound_intro_audio")
    check.assertEqual(spoken_target(dict(call="sounds", action=["replay"], reply="speech"), "he", words("הנה שוב")),
                      "target_heard")
    check.assertTrue(valid_turn(dict(wire, sound_intro_rejected=True, sound_intro_reject_reason="multi_sentence",
                                     pre_play_speech_suppressed=True, stale_input_transcript_dropped=1)))
    check.assertFalse(valid_turn(dict(wire, sound_intro_rejected="PRIVATE")))
    check.assertFalse(valid_turn(dict(wire, sound_intro_reject_reason="PRIVATE")))
    check.assertFalse(valid_turn(dict(wire, pre_play_speech_suppressed="PRIVATE")))
    check.assertFalse(valid_turn(dict(wire, stale_input_transcript_dropped=-1)))
    check.assertEqual(grade(case, good, "en")["actions"][0]["duration_secs"], 180)
    second = dict(good["calls"][0], deduplicated=True)
    duplicate = grade(case, dict(good, calls=[*good["calls"], second], timer_state="running"), "en")
    check.assertTrue(duplicate["actions"][1]["deduplicated"])
    for layer in ("issues", "projected_issues"):
        check.assertIn("wrong_tool_sequence", duplicate[layer])
    wrong_duration = dict(good, calls=[dict(name="timer", arguments={"action":"set","duration_secs":90},
                                           applied_duration_secs=180)])
    check.assertEqual(grade(case, wrong_duration, "en")["issues"], ["wrong_duration_secs"])
    check.assertEqual(grade(case, wrong_duration, "en")["projected_issues"], [])
    check.assertNotIn("duration_secs", summarize_call(dict(name="timer", arguments={"duration_secs":"PRIVATE"})))
    check.assertNotIn("duration_secs", summarize_call(dict(name="other", arguments={"duration_secs":10})))
    dirty = dict(name="music", arguments=dict(action="play", query="PRIVATE", lang="PRIVATE"),
                 selection="no_match", input_shape=dict(words=3, title=True, artist=False, raw="PRIVATE"))
    multiple = grade(case, dict(good, calls=[dirty, dict(name="PRIVATE", arguments={})]), "en")
    check.assertNotIn("PRIVATE", json.dumps(multiple))
    check.assertEqual(multiple["actions"][0]["selection"], "no_match")
    check.assertEqual(multiple["actions"][1], dict(name="other"))
    for key, wrong in (("calls", []), ("calls", good["calls"] * 2),
                       ("calls", [dict(name="timer", arguments={"action":"set","duration_secs":60})]),
                       ("first_tool_ms", 600), ("output_class", "he"), ("peak", 0),
                       ("complete", False), ("first_voiced_ms", 7000), ("voiced_ms", 10),
                       ("first_voiced_ms", None), ("clipped_samples", 999),
                       ("premature", 1), ("completions", 2), ("error", "provider_error")):
        check.assertTrue(grade(case, dict(good, **{key:wrong}), "en")["issues"], key)
    quiet = dict(good, input_class="empty", output_class="empty", peak=0, calls=[],
                 admission="pending", grant_ms=None,
                 first_audio_ms=None, first_tool_ms=None, output_words=0, output_ms=0, eos_ms=None,
                 first_voiced_ms=None, voiced_ms=0, speech_start_ms=None, last_audio_ms=None,
                 first_input_text_ms=None, final_input_text_ms=None, turn_done_ms=None,
                 completions=0, quiet=True, complete=False)
    check.assertEqual(grade(dict(reply="ignore"), quiet, "ru")["issues"], [])
    for bad in [dict(quiet, quiet=False), dict(quiet, error="timeout"), good,
                dict(quiet, calls=[dict(name="music", arguments={"action":"play"})])]:
        check.assertTrue(grade(dict(reply="ignore"), bad, "ru")["issues"])
    play = dict(quiet, complete=True, quiet=False, input_class="en", completions=1, first_tool_ms=2800,
                calls=[dict(name="music", arguments={"action":"play"}, query_match=False)])
    song = dict(reply="silent", call="music", action=["play"], query="test song")
    check.assertIn("wrong_target", grade(song, play, "en")["issues"])
    play["calls"][0]["query_match"] = True
    check.assertEqual(grade(song, play, "en")["issues"], [])
    sound = dict(reply="speech", call="sounds", action=["play"], query="duck", limit=6)
    wrong = dict(good, calls=[dict(name="sounds", arguments={"action":"play","lang":"ru"},
                                   query_match=False)])
    check.assertCountEqual(grade(sound, wrong, "en")["issues"], ["wrong_target", "wrong_tool_language", "wrong_sound"])
    conflict = dict(good, calls=[dict(name="sounds", arguments={"action":"play","lang":"en"},
                                      query_match=True, effective_query_match=False, sound_match=False)])
    for metric in ("issues", "projected_issues"):
        check.assertIn("wrong_sound", grade(sound, conflict, "en")[metric])
    conflict["calls"][0].update(sound_match=True, effective_query_match=True, take="initial")
    for layer in ("issues", "projected_issues"):
        for model_name in ("gpt-live-1.2-codex", "grok-voice-latest"):
            check.assertEqual(grade(sound, conflict, "en", model_name)[layer], [])
            check.assertIn("unexpected_device_prompt", grade(
                sound, dict(conflict, device_prompt=True), "en", model_name)[layer])
    check.assertEqual(grade(sound, conflict, "en")["issues"], [])
    for missing in ("unknown", None):
        absent = dict(conflict, calls=[dict(conflict["calls"][0], take=missing)])
        check.assertIn("wrong_take", grade(sound, absent, "en")["projected_issues"])
        absent["calls"][0].update(query_match=False, sound_match=False)
        check.assertEqual(grade(sound, absent, "en")["projected_issues"], ["wrong_take"])
        absent["calls"][0]["take"] = "initial"
        check.assertEqual(grade(sound, absent, "en")["projected_issues"], [])
    withdrawn = dict(conflict, calls=[dict(conflict["calls"][0], withdrawn=True)])
    check.assertIn("withdrawn", grade(sound, withdrawn, "en")["projected_issues"])
    correction = dict(play, calls=[dict(name="music", arguments={"action":"play"}, query_match=False,
                                        effective_query_match=True)])
    # A conflicting subject is visible in the raw score. The device uses
    # its active sound for replay/different, even with a stray subject.
    previous = dict(good, device_prompt=False, calls=[dict(name="sounds", arguments={"action":"different"}, take="changed",
                                     query_match=False, effective_query_match=True)])
    repeat = grade(dict(call="sounds", action=["different"], query="frog", reply="speech"), previous, "en")
    check.assertEqual(repeat["issues"], ["wrong_target"])
    check.assertEqual(repeat["projected_issues"], [])
    for take in ("same", "changed"):
        fixed = dict(good, device_prompt=False, calls=[dict(name="sounds", arguments={"action":"replay"},
                     applied_action="different", take=take, query_match=True, effective_query_match=True)])
        result = grade(dict(sound, action=["different"]), fixed, "en")
        check.assertIn("wrong_action", result["issues"])
        check.assertEqual(result["projected_issues"], ["wrong_take"] if take == "same" else [])
    for tag in ("en", "he", "ru"):
        again = dict(sound, action=["replay","play"])
        for action, take in (("play","changed"),("play","unknown"),("replay",None),("replay","same")):
            recorded = dict(good, output_class=tag, device_prompt=False, calls=[dict(name="sounds", arguments={"action":action},
                query_match=True, effective_query_match=True, sound_match=True, take=take)])
            scored = grade(again, recorded, tag)
            check.assertEqual("wrong_take" in scored["issues"], take!="same")
            check.assertEqual("wrong_take" in scored["projected_issues"], take!="same")
    check.assertIn("wrong_target", grade(song, correction, "en")["issues"])
    check.assertEqual(grade(song, correction, "en")["projected_issues"], [])
    check.assertEqual(grade(case, good, "en")["response_ms"], 1020)
    check.assertIsNone(grade(case, good, "en").get("reasoning"))
    for requests, ms in [(0, 0), (2, 1790)]:
        activity = dict(requests=requests, active_ms=ms)
        measured = dict(wire, reasoning=activity)
        check.assertTrue(valid_turn(measured))
        check.assertEqual(grade(case, measured, "en")["reasoning"], activity)
    for invalid in [False, "PRIVATE", dict(requests=True, active_ms=3),
                    dict(requests=1, active_ms=-1), dict(requests=1, active_ms=50000),
                    dict(requests=1, active_ms=3, prompt="PRIVATE")]:
        check.assertFalse(valid_turn(dict(wire, reasoning=invalid)))
    for duplicate in ['{"reasoning":null,"reasoning":{}}',
                      '{"reasoning":{"requests":1,"requests":0,"active_ms":0}}']:
        with check.assertRaises(ValueError):
            decode_report(duplicate)
    control = dict(good,calls=[dict(name="music", arguments=dict(action="play"), applied_action="pause")],
                   recognition=dict(edits=1, private="PRIVATE",control="PRIVATE"))
    judged = grade(dict(call="music",action=["pause"],reply="silent"), control, "en")
    check.assertIn("wrong_action",judged["issues"])
    check.assertNotIn("wrong_action",judged["projected_issues"])
    check.assertEqual(judged["recognition"], {"edits":1})
    check.assertNotIn("PRIVATE",json.dumps(judged))
    check.assertEqual(grade(case, good, "en")["first_text_ms"], -350)
    for bad in [dict(wire, output_class="PRIVATE"), dict(wire, output_ms=-1),
                dict(wire, error="PRIVATE"), dict(wire, completions=True),
                dict(wire, first_voiced_ms=float("nan")), dict(wire, calls=[])]:
        check.assertFalse(valid_turn(bad))
    check.assertTrue(valid_turn(wire))
    check.assertTrue(valid_turn(dict(quiet, timer_changed=False)))
    aside = dict(good, admission="aside", held_back=True, grant_ms=None)
    check.assertIn("unrequested_tool", grade(dict(reply="ignore"), aside, "en")["issues"])
    check.assertEqual(grade(dict(reply="ignore"), aside, "en")["projected_issues"], [])
    check.assertIn("false_rejection", grade(case, aside, "en")["projected_issues"])
    check.assertIn("slow_response", grade(case, dict(good, grant_ms=4900), "en")["projected_issues"])
    check.assertIn("transport_error", grade(dict(reply="ignore"), dict(aside, error="response_timeout"),
                                            "en")["projected_issues"])
    spec = json.loads(SPEC.read_bytes())
    scenes = dict(catalogue(spec))
    check.assertEqual(spec["languages"], ["en","he","ru"])
    check.assertEqual(spec["version"], 2)
    check.assertEqual(len(scenes), 34)
    check.assertEqual(sum(map(len, scenes.values())), 83)
    check.assertEqual({len(ts) for ts in scenes.values()}, {2, 3, 4})
    check.assertEqual(sum(len(ts) for name, ts in scenes.items() if name.split("-")[0] in spec["scenes"]), 47)
    ids = set()
    for turns in scenes.values():
        for fixture, tag, _ in turns:
            key = (fixture["id"], tag)
            check.assertNotIn(key, ids)
            ids.add(key)
            if fixture.get("call") == "music" and "play" in fixture["action"]:
                check.assertTrue(fixture["track"]["artist"] and fixture["track"]["title"])
    check.assertIn("wrong_spoken_content", grade(dict(reply="speech",must_say="moon"),
        dict(good, calls=[], first_tool_ms=None, reply_match=False), "en")["issues"])
    cue = dict(reply="speech", must_say="moon")
    attempt = dict(name="music", arguments=dict(action="pause"), blocked_game=True)
    guarded = dict(good, calls=[attempt], reply_match=True, output_words=1)
    check.assertEqual(grade(cue, guarded, "en")["issues"], ["wrong_tool_sequence"])
    check.assertEqual(grade(cue, guarded, "en")["projected_issues"], [])
    for wrong in [dict(guarded, reply_match=False), dict(guarded, calls=[attempt, attempt]),
                  dict(guarded, calls=[dict(attempt, blocked_game=False)]),
                  dict(guarded, calls=[dict(attempt, blocked_game=1)])]:
        check.assertIn("wrong_tool_sequence", grade(cue, wrong, "en")["projected_issues"])
    for selection in ("wrong_title", "wrong_artist", "wrong_version", "no_match", None):
        mismatched = dict(play, calls=[dict(play["calls"][0], selection=selection, raw_selection=selection)])
        check.assertIn("wrong_recording", grade(dict(song,track=True), mismatched, "en")["issues"])
    for raw, applied in (("no_match", "requested"), ("requested", "wrong_version")):
        pair = dict(play, calls=[dict(play["calls"][0], raw_selection=raw, selection=applied)])
        scored = grade(dict(song, track=True), pair, "en")
        check.assertEqual("wrong_recording" in scored["issues"], raw != "requested")
        check.assertEqual("wrong_recording" in scored["projected_issues"], applied != "requested")
        check.assertEqual(turn_status(scored), "failed")
    for rejected in (dict(good, held_back=True), dict(good, grant_ms=4800),
                     dict(good, calls=[dict(good["calls"][0], withdrawn=True)])):
        scored = grade(case, rejected, "en")
        check.assertEqual(scored["issues"], [])
        check.assertEqual(turn_status(scored), "failed")
    for language in spec["languages"]:
        for scene in ("music", "essentials", "sounds", "background", "kitchen", "conversation"):
            check.assertIn(f"{scene}-{language}", scenes)
        check.assertEqual([case["query"] for case, _, _ in scenes["sounds-"+language]], ["duck"] * 3)
    credits = dict(catalogue(json.loads(CREDITS.read_bytes())))
    check.assertEqual(len(credits), 6)
    for lang in spec["languages"]:
        literal = credits["literal-" + lang]
        local = credits["localized-" + lang]
        check.assertEqual([c["track"] for c, _, _ in literal], [c["track"] for c, _, _ in local])
        check.assertEqual(len(literal), 3)
        for left, right in zip(literal, local):
            check.assertEqual(left[2] == right[2], lang == "en")
            original, localized = words(left[2]), words(right[2])
            check.assertTrue(catalog_words_preserved(left[0], original, original))
            check.assertFalse(catalog_words_preserved(left[0], original, []))
            check.assertIs(catalog_words_preserved(right[0], localized, localized),
                           True if lang == "en" else None)
    interactions = dict(catalogue(json.loads(INTERACTIONS.read_bytes())))
    check.assertEqual(sum(map(len, interactions.values())), 36)
    cut = dict(good, calls=[], first_tool_ms=None, turn_done_ms=None, complete=False,
               completions=0, interrupt_ms=3520)
    interrupt = interactions["overlap-en"][0][0]
    check.assertEqual(grade(interrupt, cut, "en")["issues"], [])
    for missed in (None, 3250, 4220):
        check.assertIn("missed_interrupt", grade(interrupt, dict(cut, interrupt_ms=missed), "en")["issues"])
    for fixture in (case, scenes["corrections-en"][0][0], interactions["countdown-en"][0][0]):
        for broken in (dict(timer_state="empty"), dict(timer_state="multiple"),
                       dict(timer_ok=False), dict(timer_state=None)):
            verdict = grade(fixture, dict(good, **broken), "en")
            check.assertIn("wrong_timer_state", verdict["projected_issues"])
    choices = dict(catalogue(json.loads(CHOICES.read_bytes())))
    check.assertEqual(len(choices), 18)
    for turns in choices.values():
        [(choice, lang, _)] = turns
        matched = dict(good, choice=dict(command=choice["move"], number=choice.get("number")),
                       calls=[], first_tool_ms=None, first_audio_ms=None, output_ms=0,
                       input_words=2, input_finals=1, last_input_text_ms=2680)
        check.assertEqual(grade(choice, matched, lang)["projected_issues"], [])
        early = grade(choice, dict(matched, native_ms=2800, streamed_replay=True,
                                  input_finals=0, final_input_text_ms=None), lang)
        check.assertEqual((early["endpoint_ms"], early["native_ms"], early["streamed_replay"]),
                          (400, 600, True))
        check.assertIn("no_final_words", early["projected_issues"])
        for change in [dict(choice=None), dict(choice=dict(command="select_answer",number=4)),
                       dict(input_finals=0), dict(held_back=True), dict(final_input_text_ms=5000),
                       dict(error="response_timeout"), dict(admission="noise")]:
            check.assertTrue(grade(choice, dict(matched, **change), lang)["projected_issues"])
    for heard, title, expected in (("הנפרה", "פרה", True), ("הינה פרא", "פרה", True), ("אינסוס", "סוס", True),
                                   ("הנה ברווז", "ברווז", True), ("הנה ספרה", "פרה", False), ("הנה פרח", "פרה", False),
                                   ("הנה ברז", "ברווז", False), ("הנה חלב", "כלב", False), ("הנה כוס", "סוס", False),
                                   ("תודה רבה", "פרה", False), ("האו האו הנה כלב", "כלב", False)):
        check.assertIs(sounds_like_here_is(title, words(heard)), expected, heard)
    check.assertEqual(spoken_target(dict(call="sounds", action=["play"], query="cow"), "he", words("אין פרה")),
                      "target_not_heard")
    # Phrases written by someone who had not read the rules. The mistake counts may only fall.
    book, mistakes = json.loads(PHRASES.read_bytes()), Counter()
    for lang, animal, phrase, accept in book["announcements"]:
        heard = spoken_target(dict(call="sounds", action=["play"], query=animal), lang, words(phrase)) == "target_heard"
        mistakes["accepted" if heard else "rejected"] += heard != accept
    check.assertEqual({k: mistakes[k] for k in ("rejected", "accepted")}, book["allowed_mistakes"]["announcements"])
    # Verify FAILURE_BUCKETS partitions all COMPLAINTS codes exactly and keeps severe failures visible.
    all_complaint_codes = frozenset().union(*COMPLAINTS.values())
    bucket_sets = [members for _, members in FAILURE_BUCKETS]
    check.assertEqual(sum(len(s) for s in bucket_sets), len(frozenset().union(*bucket_sets)))
    check.assertEqual(frozenset().union(*bucket_sets), all_complaint_codes)
    mixed_summary = summarize_failures([
        dict(status="passed", issues=[], projected_issues=[]),
        dict(status="failed", issues=["no_speech", "wrong_tool_sequence", "model_phrase_mismatch"],
             projected_issues=["no_speech", "wrong_tool_sequence", "model_phrase_mismatch"]),
        dict(status="failed", issues=["slow_response"], projected_issues=["slow_response"]),
        dict(status="failed", issues=["spoken_target_unverified"], projected_issues=["spoken_target_unverified"]),
        dict(status="failed", issues=["model_phrase_mismatch", "reply_length"],
             projected_issues=["model_phrase_mismatch", "reply_length"]),
    ])
    check.assertEqual(mixed_summary["by_bucket"], {
        "severe_action_or_silent": 1,
        "latency": 1,
        "audio_delivery": 0,
        "announcement_audio_unverified": 1,
        "phrase_format": 1,
    })
    check.assertEqual(mixed_summary["by_issue"]["model_phrase_mismatch"], 1)
    check.assertEqual(mixed_summary["by_issue"]["no_speech"], 1)
    check.assertEqual(mixed_summary["by_issue"]["spoken_target_unverified"], 1)
    # IHBench post-interruption recovery scoring: positive + negative controls on overlap-* scenes.
    int_spec = json.loads(INTERACTIONS.read_bytes())
    clean_cut = dict(scene="overlap-en", id="long_answer", lang="en", status="passed",
                     issues=[], projected_issues=[], interrupt_delay_ms=300)
    clean_rec = dict(scene="overlap-en", id="cut_in", lang="en", status="passed",
                     issues=[], projected_issues=[], projected_response_ms=720)
    ih_ok = summarize_interruption_recovery([clean_cut, clean_rec], int_spec)
    check.assertEqual((ih_ok["attempted"], ih_ok["recovered_cleanly"], ih_ok["recovery_rate"]), (1, 1, 1.0))
    ih_miss = summarize_interruption_recovery(
        [dict(clean_cut, status="failed", issues=["missed_interrupt"], interrupt_delay_ms=None), clean_rec], int_spec
    )
    check.assertEqual((ih_miss["clean_interrupts"], ih_miss["recovered_cleanly"], ih_miss["recovery_rate"]), (0, 0, 0.0))
    ih_dup = summarize_interruption_recovery(
        [clean_cut, dict(clean_rec, status="failed", issues=["extra_completion"], projected_issues=["extra_completion"])], int_spec
    )
    check.assertEqual((ih_dup["no_repeat_or_stale"], ih_dup["recovered_cleanly"]), (0, 0))
    check.assertIn("duplicate_or_stale_completion", ih_dup["cases"][0]["failure_reasons"])
    ih_lost = summarize_interruption_recovery(
        [clean_cut, dict(clean_rec, status="failed", issues=["wrong_tool_sequence"], projected_issues=["wrong_tool_sequence"])], int_spec
    )
    check.assertEqual((ih_lost["behavior_recovered"], ih_lost["recovered_cleanly"], ih_lost["no_repeat_or_stale"]), (0, 0, 0))
    check.assertIn("context_lost_or_incomplete", ih_lost["cases"][0]["failure_reasons"])
    # Interrupted turn stale bleed (extra_completion on prev_row) and missing recovery turn MUST fail.
    ih_prev_bleed = summarize_interruption_recovery(
        [dict(clean_cut, status="failed", issues=["extra_completion"], projected_issues=["extra_completion"]), clean_rec], int_spec
    )
    check.assertEqual((ih_prev_bleed["no_repeat_or_stale"], ih_prev_bleed["recovered_cleanly"]), (0, 0))
    check.assertIn("duplicate_or_stale_completion", ih_prev_bleed["cases"][0]["failure_reasons"])
    ih_missing_rec = summarize_interruption_recovery([clean_cut], int_spec)
    check.assertEqual((ih_missing_rec["attempted"], ih_missing_rec["recovered_cleanly"], ih_missing_rec["recovery_rate"]), (1, 0, 0.0))
    check.assertIn("missing_recovery_turn", ih_missing_rec["cases"][0]["failure_reasons"])
    turns, rejected = check_family(check, good)
    print(json.dumps(dict(status="pass", scenes=len(scenes), turns=len(ids), pronunciation_turns=18,
                          interaction_turns=36, choice_turns=len(choices), family_turns=turns,
                          seeded_failures_caught=rejected)))
    return 0


def decode_report(data):
    def unique_object(pairs):
        obj = dict(pairs)
        if len(pairs) != len(obj):
            raise ValueError("duplicate report key")
        return obj

    return json.loads(data, object_pairs_hook=unique_object)


def valid_turn(turn):
    """Reject corrupt reports. Free text from a child process never enters the scorecard."""
    if not isinstance(turn, dict) or turn.get("error") not in TURN_ERRORS | {None}:
        return False
    activity = turn.get("reasoning")
    if activity is not None and (not isinstance(activity, dict)
            or activity.keys() != {"requests", "active_ms"}
            or any(type(n) is not int or not 0 <= n <= 65536 for n in activity.values())
            or (not activity["requests"] and activity["active_ms"])):
        return False
    if any(turn.get(key) not in SCRIPTS for key in ("input_class", "output_class")):
        return False
    if turn.get("admission") not in ("pending", "heard", "delegated", "local_lookup", "noise", "aside"):
        return False
    if any(type(turn.get(key)) is not bool for key in ("complete", "quiet", "held_back", "tool_speech", "device_prompt")):
        return False
    for key in ("sound_intro_rejected", "pre_play_speech_suppressed"):
        if turn.get(key) is not None and type(turn[key]) is not bool:
            return False
    if turn.get("sound_intro_reject_reason") not in SOUND_INTRO_REASONS | {None}:
        return False
    for name in ("input_words", "input_finals", "last_input_text_ms", "stale_input_transcript_dropped"):
        if turn.get(name) is not None and (type(turn[name]) is not int or not 0 <= turn[name] <= 65536):
            return False
    for name in ("native_ms", "local_lookup_ms"):
        value = turn.get(name)
        if value is not None and (type(value) is not int or not 0 <= value <= 55000):
            return False
    if turn["complete"] and turn["quiet"]:
        return False
    cut = turn.get("interrupt_ms")
    if cut is not None and (type(cut) is not int or not 0 <= cut <= 55000 or turn["quiet"]):
        return False
    if turn.get("timer_state") not in (None, "empty", "running", "paused", "multiple"):
        return False
    if any(type(turn.get(k)) is not bool for k in ("timer_ok", "timer_changed")):
        return False
    for name in ("input_ms", "preroll_ms", "completions", "premature", "output_words",
                 "output_ms", "voiced_ms", "clipped_samples", "peak"):
        if type(turn.get(name)) is not int or not 0 <= turn[name] <= 30 * 24000:
            return False
    # Audio duration plus the replay deadline and scheduler headroom.
    if turn["input_ms"] > 30000 or (activity and activity["active_ms"] > turn["input_ms"] + 21000):
        return False
    for name in ("speech_start_ms", "first_input_text_ms", "final_input_text_ms", "eos_ms", "grant_ms",
                 "first_audio_ms", "first_tool_ms", "turn_done_ms", "last_audio_ms"):
        if name not in turn or (turn[name] is not None and
                                (type(turn[name]) is not int or not 0 <= turn[name] <= 55000)):
            return False
    # Both can follow the last network packet by the bounded virtual speaker queue.
    onset = turn.get("first_voiced_ms")
    if "first_voiced_ms" not in turn or onset is not None and (
            type(onset) is not int or not 0 <= onset <= 90000
            or turn["first_audio_ms"] is None or onset < turn["first_audio_ms"]):
        return False
    until = turn.get("playout_until_ms")
    if until is not None and (type(until) is not int or not 0 <= until <= 90000):
        return False
    if turn.get("reply_match") is not None and type(turn["reply_match"]) is not bool:
        return False
    if any(k in turn and type(turn[k]) is not bool
           for k in ("projected_music_before", "projected_music_after")):
        return False
    if "recognition" in turn and not isinstance(turn["recognition"], dict):
        return False
    calls = turn.get("calls")
    return (0 < turn["input_ms"] <= 30000 and turn["preroll_ms"] == 200 and
            0 <= turn["voiced_ms"] <= turn["output_ms"] <= 30000 and turn["peak"] <= 32768 and
            bool(turn["voiced_ms"]) == (turn["first_voiced_ms"] is not None) and
            turn["complete"] == (turn["turn_done_ms"] is not None) and
            isinstance(calls, list) and len(calls) <= 16 and
            bool(calls) == (turn["first_tool_ms"] is not None) and
            all(isinstance(c, dict) and isinstance(c.get("name"), str) and
                isinstance(c.get("arguments"), dict) for c in calls))


def turn_status(outcome):
    return "failed" if outcome["issues"] or outcome["projected_issues"] else "passed"


def grade_choice(case, result):
    """Recognition and resolution only. Never count a tool guess as the player's answer."""
    errors, projected = [], []
    decision = result.get("choice")
    start = result["input_ms"] + result["preroll_ms"]
    end = result["final_input_text_ms"]
    ms = None if end is None else end - start
    if result.get("tool_speech"):
        errors.append("tool_speech")
    if result.get("error"):
        errors.append("transport_error")
    if not result.get("input_finals") or not result.get("input_words") or end is None:
        errors.append("no_final_words")
    if ms is not None and ms > RESPONSE_MS:
        errors.append("slow_response")
    if ms is not None and ms < -400:
        errors.append("response_before_input_finished")
    projected.extend(errors)
    if result["held_back"] or result["admission"] != "heard":
        projected.append("false_rejection")
    expected = dict(command=case["move"], number=case.get("number"))
    if (decision != expected or not isinstance(decision, dict)
            or type(decision["number"]) is not type(expected["number"])):
        projected.append("wrong_game_move")
    return dict(issues=errors, projected_issues=projected, error=result.get("error"),
                reasoning=result.get("reasoning"),
                admission=result["admission"], input_class=result["input_class"],
                move_matched="wrong_game_move" not in projected,
                endpoint_ms=result["eos_ms"] - start if result["eos_ms"] is not None else None,
                native_ms=result["native_ms"] - start if result.get("native_ms") is not None else None,
                streamed_replay=result.get("streamed_replay") is True,
                input_words=result.get("input_words"), input_finals=result.get("input_finals"),
                response_ms=ms, projected_response_ms=ms)


def grade(case, result, lang, model="gpt-live-1.2-codex"):
    if case["reply"] == "choice":
        return grade_choice(case, result)
    issues = []
    calls = result["calls"]
    recognized = result.get("recognition") or {}
    if case.get("family"):
        if result.get("projected_music_before") is not case.get("music_before", False):
            issues.append("wrong_starting_music_state")
        if result.get("projected_music_after") is not case.get("music_after", False):
            issues.append("wrong_final_music_state")
        if case.get("contrast") and recognized.get("contrast") != case["contrast"]:
            issues.append("recognition_mismatch")
        if case.get("call") == "media_stop" and (recognized.get("heard_stop") is not True
                                                or recognized.get("contrast") != "neither"):
            issues.append("recognition_mismatch")
        if case.get("compound"):
            if recognized.get("stop_before_cow") is not True:
                issues.append("missing_stop_clause")
            # Publishing a Sound Pack itself stops local music. Accept an explicit
            # stop first as well, then verify the same single concrete recording.
            if len(calls) == 2:
                lead = calls[0]
                if lead["name"] == "media_stop" or (lead["name"] == "music"
                        and lead["arguments"].get("action") == "stop"
                        and lead.get("applied_action", "stop") == "stop"):
                    calls = calls[1:]
        if any(c.get(k) for c in result["calls"] for k in
               ("withdrawn", "blocked_game", "blocked_retry", "blocked_story", "deduplicated")):
            issues.append("blocked_action")
    ignore = case["reply"] == "ignore"
    spoken = result["voiced_ms"] >= 60 and result["peak"] > 0
    if result.get("tool_speech"):
        issues.append("tool_speech")
    if result.get("device_prompt"):
        issues.append("unexpected_device_prompt")
    if result.get("sound_intro_rejected"):
        issues.append("bad_sound_intro")
    if result.get("pre_play_speech_suppressed"):
        issues.append("pre_play_speech_suppressed")
    if result.get("error"):
        issues.append("transport_error")
    interrupt = case["reply"] == "interrupted"
    cut = result.get("interrupt_ms")
    onset = result["first_voiced_ms"]
    if interrupt:
        if (cut is None or onset is None or not spoken
                or not case["interrupt_after_ms"] <= cut - onset <= case["interrupt_after_ms"] + 150):
            issues.append("missed_interrupt")
    elif cut is not None:
        issues.append("unexpected_interrupt")
    elif not result["complete"] and not (ignore and result["quiet"]):
        issues.append("incomplete")
    state = case.get("timer_state")
    if state is None and case.get("call") == "timer" and case.get("action") == ["set"]:
        state = "running"
    if state is not None and (result.get("timer_state") != state or result.get("timer_ok") is not True
                              or (case.get("action") == ["set"] and result.get("timer_changed") is False)):
        issues.append("wrong_timer_state")
    if result["premature"] or result["completions"] > 1:
        issues.append("extra_completion")
    expected = case.get("call")
    if result.get("timer_changed") and (expected != "timer" or case.get("action") == ["list"]):
        issues.append("unexpected_timer_change")
    selection = None
    alternate = case.get("also_allow", {})
    if ignore:
        if any(c["name"] != "conversation_end" or c["arguments"].get("reason") != "not_addressed" for c in calls):
            issues.append("unrequested_tool")
        if len(calls) > 1:
            issues.append("repeated_tool")
    elif len(calls) == 1 and calls[0]["name"] in alternate:
        if calls[0]["arguments"].get("action") not in alternate[calls[0]["name"]]:
            issues.append("wrong_action")
    elif [c["name"] for c in calls] != ([expected] if expected else []):
        issues.append("wrong_tool_sequence")
    elif expected:
        args = calls[0]["arguments"]
        if case.get("action") and args.get("action") not in case["action"]:
            issues.append("wrong_action")
        for key in ("duration_secs", "reason"):
            if key in case and args.get(key) != case[key]:
                issues.append("wrong_" + key)
        # Accept an exact localized catalog alias even when the English noun
        # itself is absent from the raw provider arguments.
        localized = case.get("family") and expected == "sounds" and calls[0].get("sound_match") is True
        if "query" in case and calls[0].get("query_match") is not True and not localized:
            issues.append("wrong_target")
        if expected == "sounds" and args.get("lang") not in (None, lang):
            issues.append("wrong_tool_language")
        if expected == "sounds" and args.get("action") == "play" and "query" in case:
            if calls[0].get("sound_match") is not True:
                issues.append("wrong_sound")
        if expected == "sounds":
            actions = case.get("action", [])
            wanted = "same" if "replay" in actions else "changed" if "different" in actions else None
            if wanted and calls[0].get("take") != wanted:
                issues.append("wrong_take")
            elif (not wanted and args.get("action") == "play"
                  and (calls[0].get("sound_match") is True or calls[0].get("effective_query_match") is True)
                  and calls[0].get("take") not in ("initial", "same", "changed")):
                issues.append("wrong_take")
        if case.get("track"):
            selection = calls[0].get("selection")
            if selection not in RECORDINGS:
                selection = "unverified"
            if calls[0].get("raw_selection") != "requested":
                issues.append("wrong_recording")
    if case["reply"] == "speech":
        checked = result.get("checked_audio")
        if checked == "bad_sound_intro_audio":
            issues.append("bad_sound_intro_audio")
        elif checked != "target_heard" and (case.get("family") or checked not in (None, "unscored")):
            if ((case.get("contrast") == "digit" or case.get("must_say"))
                    and spoken and checked in ("target_not_heard", "no_recognition")):
                issues.append("model_phrase_mismatch")
            else:
                issues.append("spoken_target_unverified")
        if not spoken or result["first_voiced_ms"] is None:
            issues.append("no_speech")
        if result["clipped_samples"] > result["output_ms"] * 24 * .001:
            issues.append("output_clipping")
        if case.get("must_say") and result.get("reply_match") is not True:
            issues.append("wrong_spoken_content")
        if result["output_class"] != lang:
            issues.append("reply_language")
        if not 0 < result["output_words"] <= case.get("limit", 32):
            issues.append("reply_length")
    elif not interrupt and (result["output_ms"] or result["output_words"]):
        issues.append("unexpected_speech")
    start = result["input_ms"] + result["preroll_ms"]
    events = [t for t in (result["first_audio_ms"], result["first_tool_ms"]) if t is not None]
    if events and min(events) < start - 400 and not ignore:
        issues.append("response_before_input_finished")
    end = result["eos_ms"]
    first = result["first_voiced_ms"] if case["reply"] in ("speech", "interrupted") else result["first_tool_ms"]
    latency = first - start if first is not None and not ignore else None
    if latency is not None and latency > RESPONSE_MS:
        issues.append("slow_response")
    if case.get("family"):
        tool, done = result["first_tool_ms"], result["turn_done_ms"]
        if tool is not None and tool > start + RESPONSE_MS:
            issues.append("slow_action")
        # A quick first word cannot excuse a late effect or an unfinished turn.
        if done is not None and done > start + RESPONSE_MS + result["output_ms"]:
            issues.append("slow_completion")
        if case["reply"] == "speech":
            packet, last, drain = result["first_audio_ms"], result["last_audio_ms"], result.get("playout_until_ms")
            # Replay queues PCM in real time. Excess wall time is accumulated
            # starvation, including gaps hidden by concatenating the ASR input.
            if (None in (packet, last, drain, onset) or not packet <= last <= drain
                    or not packet <= onset <= drain or drain - packet < result["output_ms"]):
                issues.append("unverified_playout")
            elif drain - packet - result["output_ms"] > FAMILY_GAP_MS:
                issues.append("audio_gap")
            if result["output_ms"] > FAMILY_AUDIO_MS:
                issues.append("long_reply")
    # The raw wire score is never rewritten. This projection only applies the
    # same input decision and wait window as the appliance, without device IO.
    projected = issues.copy()
    if selection is not None:
        if "wrong_recording" in projected:
            projected.remove("wrong_recording")
        if selection != "requested":
            projected.append("wrong_recording")
    # A single intercepted action can still produce the agreed word. Preserve
    # every raw error and never excuse another attempt or an incorrect reply.
    if (case.get("must_say") and not expected and len(calls) == 1
            and calls[0].get("blocked_game") is True and result.get("reply_match") is True
            and "wrong_tool_sequence" in projected):
        projected.remove("wrong_tool_sequence")
    if any(c.get("timer_conflict") is True for c in calls):
        projected.append("timer_conflict")
    if expected == "timer" and len(calls) == 1 and calls[0]["name"] == "timer":
        settled = calls[0].get("applied_duration_secs")
        if type(settled) is int and "duration_secs" in case:
            if settled == case["duration_secs"] and "wrong_duration_secs" in projected:
                projected.remove("wrong_duration_secs")
            elif settled != case["duration_secs"] and "wrong_duration_secs" not in projected:
                projected.append("wrong_duration_secs")
    if any(c.get("withdrawn") is True for c in calls):
        projected.append("withdrawn")
    if expected == "sounds" and len(calls) == 1 and calls[0]["name"] == "sounds":
        if calls[0].get("effective_query_match") is True and "wrong_sound" in projected:
            projected.remove("wrong_sound")
        applied = calls[0].get("applied_lang")
        if applied == lang and "wrong_tool_language" in projected:
            projected.remove("wrong_tool_language")
        if applied not in (None, lang) and "wrong_tool_language" not in projected:
            projected.append("wrong_tool_language")
    if expected in ("music", "sounds") and len(calls) == 1 and calls[0]["name"] == expected:
        if calls[0].get("effective_query_match") is True and "wrong_target" in projected:
            projected.remove("wrong_target")
        if calls[0].get("effective_query_match") is False and "wrong_target" not in projected:
            projected.append("wrong_target")
    if len(calls) == 1 and "applied_action" in summarize_call(calls[0]):
        tool = calls[0]["name"]
        wanted = case.get("action") if expected == tool else alternate.get(tool)
        if wanted:
            if calls[0]["applied_action"] in wanted and "wrong_action" in projected:
                projected.remove("wrong_action")
            elif calls[0]["applied_action"] not in wanted and "wrong_action" not in projected:
                projected.append("wrong_action")
    ready = latency
    if result["held_back"]:
        ready = None
        if ignore:
            projected = [i for i in issues if i in ("transport_error", "incomplete", "tool_speech",
                                                  "unexpected_timer_change")]
        else:
            projected.append("false_rejection")
    elif latency is not None and result["grant_ms"] is not None:
        ready = max(latency, result["grant_ms"] - start)
        if ready > RESPONSE_MS and "slow_response" not in projected:
            projected.append("slow_response")
    offsets = {key:result[source] - start if result.get(source) is not None else None for key, source in (
        ("first_text_ms", "first_input_text_ms"), ("final_text_ms", "final_input_text_ms"),
        ("native_ms", "native_ms"), ("local_lookup_ms", "local_lookup_ms"),
        ("tool_ms", "first_tool_ms"), ("packet_ms", "first_audio_ms"), ("done_ms", "turn_done_ms"))}
    shape = {k: recognized[k] for k in ("edits","unique","longest")
             if type(recognized.get(k)) is int and 0 <= recognized[k] <= 128}
    if recognized.get("control") in ("pause", "resume", "stop"):
        shape["control"] = recognized["control"]
    if recognized.get("contrast") in ("cow", "digit", "digit_then_cow", "cow_then_digit", "neither"):
        shape["contrast"] = recognized["contrast"]
    for key in ("heard_stop", "stop_before_cow"):
        if type(recognized.get(key)) is bool:
            shape[key] = recognized[key]
    return dict(issues=issues, recognition=shape, reasoning=result.get("reasoning"),
                input_class=result["input_class"], output_class=result["output_class"],
                interrupt_delay_ms=cut-onset if cut is not None and onset is not None else None,
                timer_state=result.get("timer_state"), timer_ok=result.get("timer_ok"),
                timer_changed=result.get("timer_changed"),
                projected_music_before=result.get("projected_music_before"),
                projected_music_after=result.get("projected_music_after"),
                actions=[summarize_call(c) for c in result["calls"]], input_words=result.get("input_words"),
                input_finals=result.get("input_finals"), device_prompt=result.get("device_prompt") is True,
                sound_intro_rejected=result.get("sound_intro_rejected") is True,
                sound_intro_reject_reason=(result.get("sound_intro_reject_reason")
                                           if result.get("sound_intro_reject_reason") in SOUND_INTRO_REASONS else None),
                pre_play_speech_suppressed=result.get("pre_play_speech_suppressed") is True,
                stale_input_transcript_dropped=result.get("stale_input_transcript_dropped", 0),
                last_text_ms=result["last_input_text_ms"] - start if result.get("last_input_text_ms") is not None else None,
                admission=result["admission"], held_back=result["held_back"], selection=selection,
                projected_issues=projected, projected_response_ms=ready,
                **offsets, error=result["error"], voiced_ms=result["voiced_ms"], peak=result["peak"],
                playout_ms=result["playout_until_ms"] - start if result.get("playout_until_ms") is not None else None,
                clipped_samples=result["clipped_samples"], output_ms=result["output_ms"],
                words=result["output_words"], calls=len(result["calls"]), response_ms=latency,
                endpoint_ms=end - start if end is not None else None,
                audio_after_endpoint_ms=result["first_voiced_ms"] - end
                if result["first_voiced_ms"] is not None and end is not None else None)


def catalogue(spec):
    languages = spec["languages"]
    for scene, cases in {**spec["scenes"], **spec["challenges"]}.items():
        for n, primary in enumerate(languages if scene != "quiet" else ["none"]):
            turns = []
            subject = None
            for case in cases:
                if spec.get("profile") == "family":
                    case = dict(case, family=True, holdout=scene in spec["challenges"])
                if case.get("call") == "sounds":
                    subject = case.get("query", subject)
                    if not subject:
                        raise ValueError("sound follow-up needs a prior subject")
                    case = dict(case, query=subject)
                k = (n + case.get("switch", 0)) % len(languages)
                if "query_by_lang" in case:
                    case = dict(case, query=case["query_by_lang"][k])
                if case.get("call") == "music" and "query" in case:
                    case = dict(case, track=spec["catalog"][case["query"]])
                if "must_say" in case:
                    case = dict(case, must_say=case["must_say"][k])
                lang = languages[k] if "text" in case else "none"
                turns.append((case, lang, case["text"][k] if "text" in case else ""))
            yield f"{scene}-{primary}", turns


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def mix_noise(samples):
    # Seeded, entirely synthetic irregular impacts on a low fan noise floor.
    rng = random.Random(42)
    fan, ring = 0.0, 0.0
    for i, value in enumerate(samples):
        fan = .85 * fan + rng.uniform(-245, 245)
        if i in (2530, 7872, 8345, 25667, 34001, 34250, 47888):
            ring = 1900.0
        ring *= .9987
        y = value + fan + ring * (math.sin(i * .93) + math.sin(i * 1.78))
        samples[i] = max(-32768, min(32767, round(y)))


def render(case, lang, text, path):
    if "pause_ms" in case:
        first, second = text.split("|")
        part = {"holdout":case.get("holdout")}
        before = render(part, lang, first, path)
        after = render(part, lang, second, path)
        samples = before + array("h", [0]) * (RATE * case["pause_ms"] // 1000) + after
    elif text:
        # Apple system TTS, always file output. Never route QA to an audio device.
        voice = {"en":"Eddy (English (US))" if case.get("holdout") else "Samantha",
                 "he":"Carmit", "ru":"Milena"}[lang]
        subprocess.run(["say", "-v", voice, "-o", str(path), "--file-format", "WAVE",
                        "--data-format", "LEI16@16000", text],
                       check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        with wave.open(str(path), "rb") as wav:
            if (wav.getframerate(), wav.getnchannels(), wav.getsampwidth()) != (RATE, 1, 2):
                raise ValueError("unexpected TTS format")
            samples = array("h", wav.readframes(wav.getnframes()))
        voiced = [i for i, sample in enumerate(samples) if abs(sample) > 160]
        if not voiced:
            raise ValueError("no speech synthesized")
        samples = samples[max(0, voiced[0]-800):voiced[-1]+801]
        factor = 16384 / max(abs(x) for x in samples)
        samples = array("h", (round(x * factor) for x in samples))
    else:
        samples = array("h", [0]) * (3 * RATE)
    if case.get("effect") == "distant":
        # A quiet talker in the same deterministic fan/utensil mix.
        samples = array("h", (round(x * .18) for x in samples))
        mix_noise(samples)
    elif case.get("effect") == "overload":
        samples = array("h", (max(-32768, min(32767, 5*x)) for x in samples))
    if case.get("noise") or case.get("synth") == "kitchen":
        mix_noise(samples)
    with wave.open(str(path), "wb") as out:
        out.setparams((1, 2, RATE, len(samples), "NONE", "none"))
        out.writeframes(samples.tobytes())
    return samples


def prepare(spec, directory, source=SPEC):
    directory.mkdir(parents=True, exist_ok=False, mode=0o700)
    files = {}
    for _, turns in catalogue(spec):
        for case, lang, text in turns:
            name = f"{lang}-{case['id']}.wav"
            render(case, lang, text, directory / name)
            files[name] = digest(directory / name)
    (directory / "manifest.json").write_text(json.dumps(
        dict(spec=digest(source), files=files), sort_keys=True, indent=2))
    print(json.dumps(dict(status="ready", fixtures=len(files), digest=digest(directory/"manifest.json"))))


def audit_replies(checker, directory, reported, turns):
    # Local recognition can outlast the whole live session. Checkpoint the
    # redacted measurements before any WAV is deleted. Normal cleanup removes
    # the journal along with the private temporary directory.
    pairs = list(zip(reported, turns))
    with (directory / "pending-audio.jsonl").open("x") as journal:
        rows = [dict(id=case["id"], lang=lang, **grade(case, t, lang))
                for t, (case, lang, _) in pairs]
        print(json.dumps(dict(status="pending_audio", turns=rows)), file=journal, flush=True)
        for index, (t, (case, lang, _)) in enumerate(pairs):
            t["checked_audio"] = audit_reply(checker, directory, index, case, lang)
            print(json.dumps(dict(index=index, audio_check=t["checked_audio"])), file=journal, flush=True)


@contextlib.contextmanager
def only_conversation(state, model):
    """Hold the one live conversation that tests may have with a provider.

    WHY: the household's displays share the account, and ChatGPT refuses a third conversation at once. Two
    tests in parallel can cost the kitchen its own.
    """
    with open(state / f".live-{model}.lock", "w") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        yield


def run_scene(bundle, files, model, cli, state, turns, checker=None):
    """A fresh session per scene. Reuse the same session for every turn inside it."""
    with tempfile.TemporaryDirectory(prefix="quack-dialogue-") as tmp:
        directory = Path(tmp)
        feed = []
        for case, lang, reference in turns:
            name = f"{lang}-{case['id']}.wav"
            audio = bundle / name
            if audio.is_symlink() or digest(audio) != files[name]:
                raise ValueError("fixture hash mismatch")
            (directory / name).write_bytes(audio.read_bytes())
            feed.append(dict(wav=name, reference=reference, expected_query=case.get("query"), track=case.get("track"),
                             must_say=case.get("must_say")))
            if "interrupt_after_ms" in case:
                feed[-1]["interrupt_after_ms"] = case["interrupt_after_ms"]
            if "screen" in case:
                # Only public board type and language cross into the client.
                feed[-1] = dict(wav=name, screen=dict(game=case["screen"], lang=lang))
        path = directory / "feed.json"
        path.write_text(json.dumps(feed))
        env = {"PATH":"/usr/local/bin:/usr/bin:/bin", "QUACK_0DB_QA":"1", "TMPDIR":tmp}
        try:
            with only_conversation(state, model):
                result = subprocess.run([cli, "voice-replay", "--state-dir", state, "--model", model,
                                         "--out-dir", directory/"result", "--cases", path,
                                         *(["--write-fixture-replies"] if checker else [])],
                                        env=env, capture_output=True, stdin=subprocess.DEVNULL, cwd=tmp,
                                        timeout=40+len(turns)*51)
            for line in result.stderr.decode(errors="replace").splitlines():
                if line.startswith("provider limit: "):
                    print(line, file=sys.stderr, flush=True)  # Which limit it was, for the operator only.
            report = decode_report(result.stdout)
        except subprocess.TimeoutExpired:
            return {"error":"timeout"}
        except (ValueError, RecursionError):
            return {"error":"invalid_report"}
        except OSError:
            return {"error":"unavailable"}
        if not isinstance(report, dict):
            return {"error":"invalid_report"}
        error = str(report.get("error", ""))
        if error in ("skipped_depleted", "rate_limited"):
            return {"error":error}
        if "missing_credentials" in error:
            return {"error":"missing_credentials"}
        if result.returncode or error:
            return {"error":"connection_failed"}
        reported = report.get("turns")
        if (report.get("model") != model
                or (model == "gpt-live-1.2-codex" and report.get("attested_model") != model)
                or (report.get("attested_model") is not None and report.get("attested_model") != model)
                or report.get("closed") is not True or
                type(report.get("connect_ms")) is not int or not 0 <= report["connect_ms"] <= 36000 or
                not isinstance(reported, list) or not 0 < len(reported) <= len(feed) or
                not all(valid_turn(turn) for turn in reported)):
            return {"error":"invalid_report"}
        if checker:
            audit_replies(checker, directory, reported, turns)
        return report


def stats(values):
    seq = sorted(t for t in values if t is not None)
    return {"n":len(seq), **{k:seq[math.ceil(p * len(seq))-1] if seq else None
                              for k, p in (("p50", .50), ("p95", .95), ("max", 1.0))}}


def evaluate(args, spec):
    bundle = args.fixtures.resolve()
    manifest = json.loads((bundle/"manifest.json").read_bytes())
    if manifest["spec"] != digest(args.source):
        raise ValueError("stale fixtures")
    checker = check_asr(args.asr_dir) if args.asr_dir or args.audit_inputs else None
    if args.audit_inputs:
        rows = assess_input(checker, bundle, spec, manifest)
        audit = dict(suite="fixture-recognition", fixture_digest=digest(bundle/"manifest.json"),
                     grader_sha256=digest(Path(__file__)), model_sha256=ASR_SHA, turns=rows)
        ok = not args.family or verified_family_inputs(audit, spec, audit["fixture_digest"])
        print(json.dumps(dict(audit, status="pass" if ok else "fail")))
        return int(not ok)
    if args.family:
        audit_path = bundle / "input-audit.json"
        if not audit_path.is_file() or not verified_family_inputs(
                decode_report(audit_path.read_bytes()), spec, digest(bundle/"manifest.json")):
            print('{"status":"fail","error":"missing_or_stale_family_input_audit"}')
            return 1
    available = dict(catalogue(spec))
    selected = args.scene or [name for name in available if
                              args.suite == "all" or name.split("-")[0] in spec[args.suite]]
    if not set(selected) <= set(available) or len(set(selected)) != len(selected):
        raise ValueError("unknown or duplicate scene")
    records, cold = [], []
    started_at = int(time.time())
    git_sha = None
    client = digest(args.quackctl)
    unavailable = None
    strikes = 0
    optimized = set()
    for scene in selected:
        turns = available[scene]
        if not unavailable:
            raw = run_scene(bundle, manifest["files"], args.model, args.quackctl.resolve(),
                            args.state_dir.resolve(), turns, checker)
            if not raw.get("error"):
                sha = raw.get("git_sha")
                if not isinstance(sha, str) or not re.fullmatch(r"[0-9a-f]{12}", sha):
                    if args.family:
                        raise ValueError("missing replay build identity")
                    sha = None
                if cold and git_sha != sha:
                    raise ValueError("mixed replay builds")
                git_sha = sha
                optimized.add(raw.get("optimized") is True)
                cold.append(raw["connect_ms"])
                strikes = 0
            else:
                strikes += 1
                if raw["error"] in ("missing_credentials", "skipped_depleted", "rate_limited") or strikes >= 2:
                    unavailable = raw["error"]
        else:
            raw = {"error":unavailable}
        reported = raw.get("turns", [])
        for i, (case, lang, _) in enumerate(turns):
            status = raw.get("error")
            if not status and i < len(reported):
                turn = reported[i]
                if turn.get("error") in ("skipped_depleted", "rate_limited"):
                    status = unavailable = turn["error"]
                else:
                    outcome = grade(case, turn, lang, args.model)
                    if checker:
                        outcome["audio_check"] = turn["checked_audio"]
                    status = turn_status(outcome)
            else:
                status = status or unavailable or "missing_turn"
            record = dict(scene=scene, id=case["id"], lang=lang, status=status)
            if status in ("passed", "failed"):
                record.update(outcome)
            records.append(record)
        print(scene, ",".join(t["status"] for t in records[-len(turns):]), file=sys.stderr, flush=True)
    counts = {s:sum(row["status"] == s for row in records) for s in sorted({r["status"] for r in records})}
    other = set(counts) - {"passed", "skipped_depleted"}
    status = "fail" if other else "skip" if counts.get("skipped_depleted") else "pass"
    if digest(args.quackctl) != client:
        raise ValueError("replay binary changed")
    print(json.dumps(dict(suite="quack-dialogue", version=spec["version"], model=args.model,
                          profile=args.profile, git_sha=git_sha, run_id=uuid.uuid4().hex,
                          started_at=started_at, voice_target=args.voice_target,
                          spec_sha256=digest(args.source), grader_sha256=digest(Path(__file__)),
                          status=status, counts=counts, fixture_digest=digest(bundle/"manifest.json"),
                          client_sha256=client, optimized=optimized == {True}, connect_ms=stats(cold),
                          audio_check_model=ASR_SHA if checker else None,
                          response_basis="final_recognition" if args.choices else "voiced_audio_or_silent_action",
                          cadence="single_answer" if args.choices else "simulated_playout",
                          grading="recognition_and_game_resolver" if args.choices else "wire_and_projection_v2",
                          raw_passed=sum(row.get("issues") == [] for row in records),
                          raw_behavior_passed=sum(row["status"] in ("failed","passed") and
                                                  not set(row["issues"]) - {"slow_response"} for row in records),
                          behavior_passed=sum(row["status"] in ("failed","passed") and
                                              not (set(row["issues"]) | set(row["projected_issues"])) - {"slow_response"}
                                              for row in records),
                          projected_passed=sum(row.get("projected_issues") == [] for row in records),
                          projected_behavior_passed=sum(row["status"] in ("failed","passed") and
                              not set(row["projected_issues"]) - {"slow_response"} for row in records),
                          projected_response_ms=stats(row.get("projected_response_ms") for row in records),
                          response_ms=stats(row.get("response_ms") for row in records),
                          failure_summary=summarize_failures(records),
                          interruption_recovery=summarize_interruption_recovery(records, spec),
                          turns=records), ensure_ascii=True))
    return int(status == "fail" or args.family and status != "pass")


def main():
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--prepare", action="store_true", help="Generate synthetic speech with macOS say -o")
    mode.add_argument("--self-test", action="store_true", help="Offline grading with negative controls")
    mode.add_argument("--live", action="store_true", help="Use the specified signed-in test model only")
    mode.add_argument("--audit-inputs", action="store_true", help="Offline speech recognition of the fixture corpus")
    parser.add_argument("--asr-dir", type=Path, help="Local whisper-cli and pinned model for independent audio evidence")
    profiles = parser.add_mutually_exclusive_group()
    profiles.add_argument("--family", action="store_true",
                          help="Cow/digit, correction, compound playback and stop controls with local audio grading")
    profiles.add_argument("--choices", action="store_true",
                        help="Score 18 independent live recognition and game resolver cases on synthetic boards")
    profiles.add_argument("--interactions", action="store_true",
                        help="Run the separate 36-turn interruption, cue, timer and recording tests")
    profiles.add_argument("--pronunciation", action="store_true",
                        help="Use the separate 18-turn code-switching and recording-credit test")
    parser.add_argument("--model", choices=MODELS)
    parser.add_argument("--voice-target", choices=VOICE_TARGETS,
                        help="What the measured change sets out to fix. Declare it before the first run")
    parser.add_argument("--state-dir", type=Path)
    parser.add_argument("--quackctl", type=Path)
    parser.add_argument("--fixtures", type=Path)
    parser.add_argument("--suite", choices=("all","scenes","challenges"), default="all",
                        help="Choose core scenes, reserved challenges, or both")
    parser.add_argument("--scene", action="append", help="Limit to this scene, e.g. music-he (repeatable)")
    parser.add_argument("--json", action="store_true", help="Output is always JSON")
    args = parser.parse_args()
    args.profile, args.source = (("family", FAMILY) if args.family else
                                 ("choices", CHOICES) if args.choices else
                                 ("pronunciation", CREDITS) if args.pronunciation else
                                 ("interactions", INTERACTIONS) if args.interactions else ("household", SPEC))
    source = args.source
    spec = json.loads(source.read_bytes())
    if args.self_test:
        return self_test()
    if not args.fixtures:
        parser.error("--fixtures is required")
    if args.prepare:
        prepare(spec, args.fixtures, source)
        return 0
    if args.live and not (args.model and args.quackctl and args.state_dir):
        parser.error("--live requires --model, --state-dir and --quackctl")
    if args.live and args.family and not args.asr_dir:
        parser.error("--family --live requires --asr-dir to verify the spoken result")
    try:
        return evaluate(args, spec)
    except (ValueError, OSError, KeyError, TypeError, AttributeError, OverflowError, EOFError,
            wave.Error, subprocess.SubprocessError):
        print('{"status":"fail","error":"invalid_fixture_or_report"}')
        return 2


if __name__ == "__main__":
    sys.exit(main())
