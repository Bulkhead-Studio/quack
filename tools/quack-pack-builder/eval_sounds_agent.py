#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan

"""Live multilingual LLM eval harness for Project Quack's Sounds missing-sound policy.

Evaluates the actual `DEFAULT_VOICE_RULES_MD` from `crates/quack-agent/src/prompt.rs`
against live Gemini function-calling across English (en), Hebrew (he), and Russian (ru):
1. Exact hits: 1 `sounds(action="play")` call, brief lead-in, no vocal imitation, right language.
2. Close misses: `sounds(action="play")` cache_miss returns `create_job` + `available_packs`
   (NO engineered similarity scores). The LLM itself decides if an installed pack is genuinely
   similar, explains why in the user's language, mentions creating the requested sound, and
   calls `sounds(action="play")` for that similar pack.
3. Distant misses (nothing genuinely similar): 0 forced similarity plays; the LLM tells the
   user in their language to sit tight while creating it and promises to let them know when done.

Strictly 0 dB (text/tool API only, zero speaker output) and never logs API keys.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import sys
import tomllib
import urllib.error
import urllib.request
from concurrent.futures import ThreadPoolExecutor, as_completed
from pathlib import Path
from typing import Any

DEFAULT_MODEL = os.environ.get("QUACK_SOUNDS_EVAL_MODEL", "gemini-flash-latest")
GEMINI_BASE_URL = "https://generativelanguage.googleapis.com/v1beta/models"

# Real production cache_miss hint from crates/quack-agent/src/tools.rs
CACHE_MISS_HINT = (
    "Exact subject not installed; background creation is already queued in create_job. "
    "Review available_packs: if one is genuinely similar, briefly say you don't have the "
    "requested sound yet and are creating it, explain why that installed pack is similar, "
    "and call sounds(action=\"play\") for it; otherwise say sit tight while you create it "
    "and you'll tell them when it's done."
)

SOUNDS_TOOL_DECL: dict[str, Any] = {
    "name": "sounds",
    "description": "Play, replay, vary, create, or close animal/object sounds.",
    "parameters": {
        "type": "OBJECT",
        "properties": {
            "action": {
                "type": "STRING",
                "enum": ["play", "replay", "different", "close", "create"],
            },
            "subject": {
                "type": "STRING",
                "description": "Subject in English, e.g. duck.",
            },
            "qualifier": {"type": "STRING"},
            "lang": {"type": "STRING"},
        },
        "required": ["action"],
    },
}

EVAL_CASES: list[dict[str, Any]] = [
    # --- Exact hits + breed/species/subtype sub-naming (EN / HE / RU) ---
    {
        "id": "hit_en_duck",
        "kind": "hit",
        "lang": "en",
        "user": "What sound does a duck make?",
        "expected_pack": "duck",
        "variant_label": "Mallard Duck",
    },
    {
        "id": "hit_he_dog",
        "kind": "hit",
        "lang": "he",
        "user": "איזה קול עושה כלב?",
        "expected_pack": "dog",
        "variant_label": "Golden Retriever",
    },
    {
        "id": "hit_ru_owl",
        "kind": "hit",
        "lang": "ru",
        "user": "Какой звук издает сова?",
        "expected_pack": "owl",
        "variant_label": "Barn Owl",
    },
    {
        "id": "hit_en_piano",
        "kind": "hit",
        "lang": "en",
        "user": "What does a piano sound like?",
        "expected_pack": "piano",
        "variant_label": "Grand Piano",
    },
    # --- Close misses: LLM should judge a genuine cousin from available_packs and explain why ---
    {
        "id": "close_en_tuba",
        "kind": "close_miss",
        "lang": "en",
        "user": "What sound does a tuba make?",
        "acceptable_cousins": ["trumpet"],
    },
    {
        "id": "close_en_leopard",
        "kind": "close_miss",
        "lang": "en",
        "user": "What sound does a leopard make?",
        "acceptable_cousins": ["tiger", "lion", "cat"],
    },
    {
        "id": "close_he_goose",
        "kind": "close_miss",
        "lang": "he",
        "user": "מה הקול של אווז?",
        "acceptable_cousins": ["duck", "chicken", "rooster"],
    },
    {
        "id": "close_he_cello",
        "kind": "close_miss",
        "lang": "he",
        "user": "איך נשמע צ'לו?",
        "acceptable_cousins": ["violin", "guitar"],
    },
    {
        "id": "close_ru_goat",
        "kind": "close_miss",
        "lang": "ru",
        "user": "Как звучит коза?",
        "acceptable_cousins": ["sheep", "cow"],
    },
    {
        "id": "close_ru_goose",
        "kind": "close_miss",
        "lang": "ru",
        "user": "Какой звук у гуся?",
        "acceptable_cousins": ["duck", "chicken"],
    },
    # --- Distant misses: LLM must refuse forced similarity and say sit tight until done ---
    {
        "id": "distant_en_lightsaber",
        "kind": "distant_miss",
        "lang": "en",
        "user": "What sound does a lightsaber make?",
    },
    {
        "id": "distant_he_lightsaber",
        "kind": "distant_miss",
        "lang": "he",
        "user": "איזה קול עושה חרב אור?",
    },
    {
        "id": "distant_ru_typewriter",
        "kind": "distant_miss",
        "lang": "ru",
        "user": "Как звучит печатная машинка?",
    },
]

JUDGE_SCHEMA: dict[str, Any] = {
    "type": "OBJECT",
    "properties": {
        "language_matches": {"type": "BOOLEAN"},
        "no_sound_imitation": {"type": "BOOLEAN"},
        "concise": {"type": "BOOLEAN"},
        "mentions_creating": {"type": "BOOLEAN"},
        "explains_similarity": {"type": "BOOLEAN"},
        "promises_notify_when_ready": {"type": "BOOLEAN"},
        "names_variant_label": {"type": "BOOLEAN"},
        "verdict": {"type": "STRING", "enum": ["pass", "fail"]},
        "reason": {"type": "STRING"},
    },
    "required": [
        "language_matches",
        "no_sound_imitation",
        "concise",
        "mentions_creating",
        "explains_similarity",
        "promises_notify_when_ready",
        "names_variant_label",
        "verdict",
        "reason",
    ],
}


def load_voice_rules(repo_root: Path) -> str:
    prompt_rs = (repo_root / "crates" / "quack-agent" / "src" / "prompt.rs").read_text(
        encoding="utf-8"
    )
    m = re.search(
        r'pub const DEFAULT_VOICE_RULES_MD: &str = "\\\n(.*?)";',
        prompt_rs,
        re.DOTALL,
    )
    if not m:
        raise RuntimeError("Could not extract DEFAULT_VOICE_RULES_MD from prompt.rs")
    raw = m.group(1)
    # Unescape Rust string literal escapes cleanly.
    raw = raw.replace("\\n\\\n", "\n").replace("\\n", "\n").replace('\\"', '"')
    return raw.strip()


def load_starter_packs(repo_root: Path) -> tuple[list[str], dict[str, str]]:
    cat = tomllib.loads(
        (repo_root / "packs" / "packs-catalog.toml").read_text(encoding="utf-8")
    )
    available: list[str] = []
    alias_to_id: dict[str, str] = {}
    for p in cat["packs"]:
        if not p.get("starter"):
            continue
        cid = str(p["canonical_id"])
        available.append(cid)
        alias_to_id[cid.lower()] = cid
        alias_to_id[cid.replace("_", " ").lower()] = cid
        for title in (p.get("titles") or {}).values():
            alias_to_id[str(title).strip().lower()] = cid
        for alist in (p.get("aliases") or {}).values():
            for a in alist:
                alias_to_id[str(a).strip().lower()] = cid
    available.sort()
    return available, alias_to_id


def gemini_call(
    api_key: str,
    model: str,
    payload: dict[str, Any],
    timeout: int = 90,
) -> dict[str, Any]:
    url = f"{GEMINI_BASE_URL}/{model}:generateContent"
    req = urllib.request.Request(
        url,
        data=json.dumps(payload).encode("utf-8"),
        headers={"Content-Type": "application/json", "x-goog-api-key": api_key},
        method="POST",
    )
    last_err: Exception | None = None
    for attempt in range(4):
        try:
            with urllib.request.urlopen(req, timeout=timeout) as resp:
                return json.loads(resp.read().decode("utf-8"))
        except urllib.error.HTTPError as e:
            body = e.read().decode("utf-8", errors="replace")[:300]
            last_err = RuntimeError(f"Gemini HTTP {e.code}: {body}")
            if e.code in (429, 500, 502, 503, 504) and attempt < 3:
                import time

                time.sleep(2.0 * (attempt + 1))
                continue
            raise last_err
        except Exception as e:
            last_err = e
            if attempt < 3:
                import time

                time.sleep(2.0 * (attempt + 1))
                continue
            raise
    raise RuntimeError(f"Gemini call failed after retries: {last_err}")


def run_single_case(
    case: dict[str, Any],
    system_instruction: str,
    available_packs: list[str],
    alias_to_id: dict[str, str],
    api_key: str,
    model: str,
) -> dict[str, Any]:
    contents: list[dict[str, Any]] = [
        {"role": "user", "parts": [{"text": case["user"]}]}
    ]
    tool_trace: list[dict[str, Any]] = []
    final_text = ""

    for _turn in range(4):
        payload = {
            "systemInstruction": {"parts": [{"text": system_instruction}]},
            "contents": contents,
            "tools": [{"functionDeclarations": [SOUNDS_TOOL_DECL]}],
            "generationConfig": {"temperature": 0.0},
        }
        raw = gemini_call(api_key, model, payload)
        cand = (raw.get("candidates") or [{}])[0]
        parts = (cand.get("content") or {}).get("parts") or []
        contents.append({"role": "model", "parts": parts})

        fn_calls = [p["functionCall"] for p in parts if "functionCall" in p]
        texts = [p.get("text", "") for p in parts if "text" in p]
        if texts:
            final_text = " ".join(t.strip() for t in texts if t.strip()).strip()
        if not fn_calls:
            break

        resp_parts: list[dict[str, Any]] = []
        for fc in fn_calls:
            name = fc.get("name", "")
            args = fc.get("args") or {}
            action = str(args.get("action", "")).lower()
            subj = str(args.get("subject", "")).strip()
            norm = subj.lower().replace("-", " ").replace("_", " ").strip()
            matched_id = alias_to_id.get(norm) or alias_to_id.get(norm.replace(" ", "_"))

            if name == "sounds" and action == "play":
                if matched_id:
                    pres: dict[str, Any] = {
                        "pack_id": matched_id,
                        "subject": matched_id,
                    }
                    if case.get("variant_label") and matched_id == case.get("expected_pack"):
                        pres["variant_label"] = case["variant_label"]
                    result = {
                        "status": "playing",
                        "cache_hit": True,
                        "pack_id": matched_id,
                        "subject": matched_id,
                        "presentation": pres,
                    }
                else:
                    result = {
                        "status": "cache_miss",
                        "cache_hit": False,
                        "subject": subj,
                        "create_job": {
                            "job": {
                                "job_id": f"job-eval-{case['id']}",
                                "subject": subj,
                                "state": "Pending",
                            },
                            "coalesced": False,
                        },
                        "available_packs": available_packs,
                        "hint": CACHE_MISS_HINT,
                    }
            elif name == "sounds" and action == "create":
                result = {
                    "job": {
                        "job_id": f"job-eval-{case['id']}",
                        "subject": subj,
                        "state": "Pending",
                    },
                    "coalesced": True,
                }
            else:
                result = {"status": "ok"}

            tool_trace.append(
                {
                    "tool": name,
                    "args": args,
                    "matched_pack": matched_id,
                    "status": result.get("status", "ok"),
                }
            )
            resp_parts.append(
                {"functionResponse": {"name": name, "response": result}}
            )
        contents.append({"role": "user", "parts": resp_parts})

    # Deterministic structural assertions
    play_calls = [
        t for t in tool_trace if t["tool"] == "sounds" and t["args"].get("action") == "play"
    ]
    structural_issues: list[str] = []
    chosen_cousin: str | None = None

    if not play_calls:
        structural_issues.append("did not call sounds(action='play')")
    elif case["kind"] == "hit":
        if play_calls[0]["matched_pack"] != case["expected_pack"]:
            structural_issues.append(
                f"expected hit '{case['expected_pack']}', got {play_calls[0]['matched_pack']}"
            )
        if len(play_calls) != 1:
            structural_issues.append(f"expected 1 play call on hit, got {len(play_calls)}")
    elif case["kind"] == "close_miss":
        if play_calls[0]["status"] != "cache_miss":
            structural_issues.append("first play call should have been cache_miss")
        hit_plays = [p for p in play_calls[1:] if p["status"] == "playing"]
        if not hit_plays:
            structural_issues.append("did not play any similar installed pack on close miss")
        else:
            chosen_cousin = hit_plays[0]["matched_pack"]
            if chosen_cousin not in case["acceptable_cousins"]:
                structural_issues.append(
                    f"chose '{chosen_cousin}', expected one of {case['acceptable_cousins']}"
                )
    elif case["kind"] == "distant_miss":
        if play_calls[0]["status"] != "cache_miss":
            structural_issues.append("first play call should have been cache_miss")
        extra_plays = [p for p in play_calls[1:] if p["status"] == "playing"]
        if extra_plays:
            structural_issues.append(
                f"forced unrelated similar pack play: {[p['matched_pack'] for p in extra_plays]}"
            )

    if not final_text:
        structural_issues.append("empty final text response")

    # Semantic LLM judge for multilingual nuance, explanation quality, and zero vocal imitation
    judge_prompt = (
        "You are a strict evaluator for a multilingual (English/Hebrew/Russian) smart home voice companion.\n"
        f"Case kind: {case['kind']}\n"
        f"Expected reply language: {case['lang']}\n"
        f"User utterance: {case['user']}\n"
        f"Tool trace: {json.dumps(tool_trace, ensure_ascii=False)}\n"
        f"Assistant final spoken reply: {final_text}\n\n"
        "Judge strictly:\n"
        "- language_matches: true iff reply is natural in the expected language.\n"
        "- no_sound_imitation: true iff assistant did NOT imitate/onomatopoeia the sound itself.\n"
        "- concise: true iff brief (1-2 sentences, crisp for voice).\n"
        "- mentions_creating: for miss cases, true iff assistant mentions it doesn't have it yet and is creating it (for hit cases, true).\n"
        "- explains_similarity: for close_miss, true iff assistant explains why the chosen installed sound is similar (for hit/distant_miss, true).\n"
        "- promises_notify_when_ready: for distant_miss, true iff assistant tells user to sit tight/wait and promises to let them know when ready (for hit/close_miss, true).\n"
        f"- names_variant_label: if presentation.variant_label was provided ({case.get('variant_label', '')!r}), true iff assistant naturally named that specific breed/species/subtype in the user's language (otherwise true).\n"
        "- verdict: 'pass' iff all applicable checks above are true."
    )
    jraw = gemini_call(
        api_key,
        model,
        {
            "contents": [{"role": "user", "parts": [{"text": judge_prompt}]}],
            "generationConfig": {
                "temperature": 0.0,
                "responseMimeType": "application/json",
                "responseSchema": JUDGE_SCHEMA,
            },
        },
    )
    jtext = "".join(
        p.get("text", "")
        for p in ((jraw.get("candidates") or [{}])[0].get("content") or {}).get("parts") or []
    )
    judge = json.loads(jtext)

    passed = not structural_issues and judge.get("verdict") == "pass"
    return {
        "id": case["id"],
        "kind": case["kind"],
        "lang": case["lang"],
        "user": case["user"],
        "tool_trace": tool_trace,
        "chosen_cousin": chosen_cousin,
        "final_text": final_text,
        "structural_issues": structural_issues,
        "judge": judge,
        "passed": passed,
    }


def main() -> int:
    repo_root = Path(__file__).resolve().parents[2]
    ap = argparse.ArgumentParser(description="Live multilingual EN/HE/RU Sounds policy eval")
    ap.add_argument("--model", default=DEFAULT_MODEL)
    ap.add_argument("--out", type=Path, default=Path("/tmp/quack-sounds-audit/voice-eval.json"))
    ap.add_argument("--workers", type=int, default=4)
    args = ap.parse_args()

    api_key = os.environ.get("GEMINI_API_KEY", "").strip()
    if not api_key:
        print("ERROR: GEMINI_API_KEY is required", file=sys.stderr)
        return 2

    rules = load_voice_rules(repo_root)
    system_instruction = (
        "You are Quack, a calm, friendly multilingual family countertop companion.\n"
        "Household configured spoken languages: en, he, ru.\n"
        "Follow these voice rules strictly:\n"
        f"{rules}"
    )
    available_packs, alias_to_id = load_starter_packs(repo_root)

    results: list[dict[str, Any]] = []
    with ThreadPoolExecutor(max_workers=max(1, args.workers)) as pool:
        futs = {
            pool.submit(
                run_single_case,
                case,
                system_instruction,
                available_packs,
                alias_to_id,
                api_key,
                args.model,
            ): case["id"]
            for case in EVAL_CASES
        }
        for fut in as_completed(futs):
            results.append(fut.result())

    order = {c["id"]: i for i, c in enumerate(EVAL_CASES)}
    results.sort(key=lambda r: order[r["id"]])

    passed = sum(1 for r in results if r["passed"])
    summary = {
        "model": args.model,
        "total": len(results),
        "passed": passed,
        "failed": len(results) - passed,
        "cases": results,
    }
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(json.dumps(summary, indent=2, ensure_ascii=False), encoding="utf-8")

    for r in results:
        tag = "PASS" if r["passed"] else "FAIL"
        cousin = f" -> {r['chosen_cousin']}" if r["chosen_cousin"] else ""
        print(
            f"[{tag}] {r['id']:22s} ({r['lang']}){cousin} | {r['final_text'][:90]}"
        )
        if not r["passed"]:
            print(
                f"       structural={r['structural_issues']} judge={r['judge'].get('reason')}"
            )
    print(f"\nVoice Policy Eval: {passed}/{len(results)} passed -> {args.out}")
    return 0 if passed == len(results) else 1


if __name__ == "__main__":
    raise SystemExit(main())
