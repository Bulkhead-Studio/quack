#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
"""Offline contract tests. No credentials, real replay client or network required."""

from contextlib import redirect_stderr, redirect_stdout
import fcntl
from io import StringIO
import json
import os
from pathlib import Path
import runpy
import subprocess
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

T = runpy.run_path(str(Path(__file__).with_name("quack-paired-trials.py")))["main"].__globals__
P, D = T["POLICY"], T["D"]
HEAD = "a" * 40
MODEL = D["MODELS"][0]


class PairedTrials(unittest.TestCase):
    def setUp(self):
        tmp = TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.addCleanup(os.umask, os.umask(0o077))
        self.root = Path(tmp.name)
        self.enterContext(patch.dict(T, clean_head=lambda: HEAD, revision=lambda s: s[:12],
                                     LEDGER=self.root / "ledger"))
        self.enterContext(patch.dict(P, voice_changes=lambda *_: [], same_lab=lambda *_: True))
        self.enterContext(patch.dict(D, check_asr=lambda *_: None))
        self.enterContext(patch.object(subprocess, "run", side_effect=self.fake))
        self.calls = []
        self.fault = {}
        self.base = T["load"](T["BASELINE"])
        self.reference = self.root / "reference"
        self.reference.write_text(self.base["voice_reference"]["git_sha"])
        self.reference.chmod(0o700)
        self.evidence_dir("first")
        (self.root / "ai-auth.json").touch()
        (self.root / "whisper-cli").touch(mode=0o700)
        for profile in P["PROFILES"]:
            self.fixtures(profile)
        self.plan()

    def evidence_dir(self, name):
        self.evidence = self.root / name
        self.evidence.mkdir()
        client = self.evidence / "quackctl"
        client.write_text(HEAD[:12])
        client.chmod(0o700)

    def fixtures(self, profile):
        path = self.root / profile
        path.mkdir()
        spec, _, cases = P["benchmark"](profile)
        files, turns = {}, []
        for scene, name, lang in cases:
            audio = path / f"{lang}-{name}.wav"
            audio.write_bytes(b"fixture")
            files[audio.name] = D["digest"](audio)
            turns.append(dict(scene=scene, id=name, lang=lang, intent_preserved=True))
        manifest = path / "manifest.json"
        manifest.write_text(json.dumps(dict(spec=spec, files=files)))
        audit = dict(suite="fixture-recognition", model_sha256=D["ASR_SHA"], turns=turns,
                     fixture_digest=D["digest"](manifest), grader_sha256=D["digest"](P["RUNNER"]))
        (path / "input-audit.json").write_text(json.dumps(audit))

    def plan(self, profiles=("family",), models=(MODEL,)):
        checks = dict.fromkeys(self.base["release_checks"], "pass")
        checks["voice-promotion"] = "blocked"
        voice = dict(models=models, target="maintenance", reference=self.reference.read_text(), replayed=True)
        missing = [dict(model=m, profile=p) for m in models for p in profiles]
        cap = sum(len(P["benchmark"](job["profile"])[2]) * 10 for job in missing)
        self.receipt = dict(schema_version=4, mode="offline", gate="release", git_sha=HEAD[:12],
                            validation=dict(tier=4 if "household" in profiles else 3),
                            hard_failures=[], checks=checks, voice=voice, timestamp_utc="2026-12-31T00:00:00Z",
                            baseline_file_sha256=D["digest"](T["BASELINE"]), status="blocked",
                            baseline_sha=self.base["baseline_sha"], paid_plan=dict(missing=missing, max_new_turns=cap))

    def cli(self, *args):
        preflight = self.root / "preflight.json"
        preflight.write_text(json.dumps(self.receipt))
        argv = ["controller", "--preflight", preflight, "--reference-client", self.reference,
                "--state-dir", self.root, "--evidence", self.evidence, "--asr-dir", self.root,
                "--family-fixtures", self.root / "family", "--household-fixtures", self.root / "household", *args]
        with patch.object(sys, "argv", list(map(str, argv))), redirect_stdout(StringIO()) as out, redirect_stderr(StringIO()):
            status = T["main"]()
            result = json.loads(out.getvalue())
            self.assertEqual(status, int(result["status"] == "blocked"))
            return result

    def approval(self, cap=390):
        result = self.cli()
        self.assertEqual(result["status"], "approval_required", result)
        self.assertEqual(result["spent"], 0)
        self.assertEqual(result["scope"]["max_new_turns"], cap)
        return ["--approve", result["digest"], "--max-new-turns", cap]

    @staticmethod
    def passing_row(scene, name, lang, case):
        actions = []
        if case.get("call"):
            actions.append(dict(name=case["call"], action=case.get("action", [None])[0],
                                sound_match=True, take="initial"))
        spoken = case["reply"] == "speech"
        return dict(scene=scene, id=name, lang=lang, status="passed", issues=[], projected_issues=[],
                    actions=actions, calls=len(actions), error=None, sound_intro_reject_reason=None,
                    device_prompt=False, sound_intro_rejected=False, pre_play_speech_suppressed=False,
                    held_back=False, audio_check="target_heard", output_class=lang, clipped_samples=0,
                    output_ms=300 if spoken else 0, voiced_ms=300 if spoken else 0,
                    words=int(spoken), peak=int(spoken), response_ms=600, projected_response_ms=600,
                    packet_ms=600, playout_ms=900, tool_ms=500, done_ms=900, selection="requested",
                    projected_music_before=case.get("music_before", False),
                    projected_music_after=case.get("music_after", False),
                    recognition=dict(contrast=case.get("contrast", "neither"), heard_stop=True,
                                     stop_before_cow=True))

    def fake(self, cmd, *, env, pass_fds, stdin, stdout, stderr):
        self.assertEqual(len(pass_fds), 1)
        self.assertEqual(stdin, subprocess.DEVNULL)
        self.assertEqual(set(env), {"QUACK_0DB_QA", "PATH"})
        self.assertEqual(env["QUACK_0DB_QA"], "1")
        self.assertIn("--live", cmd)
        self.assertEqual(cmd[1], str(P["RUNNER"]))
        client = cmd[cmd.index("--quackctl") + 1]
        profile = "family" if "--family" in cmd else "household"
        model = cmd[cmd.index("--model") + 1]
        spec, version, cases = P["benchmark"](profile)
        self.calls.append((model, profile, client.name, len(cases)))
        tick = len(self.calls)
        rows = [self.passing_row(*key, case) for key, case in cases.items()]
        data = dict(profile=profile, model=model, client_sha256=D["digest"](client), git_sha=client.read_text(),
                    suite="quack-dialogue", run_id=f"{tick:032x}", version=version, optimized=True,
                    spec_sha256=spec, fixture_digest=D["digest"](self.root / profile / "manifest.json"),
                    grader_sha256=D["digest"](P["RUNNER"]), audio_check_model=D["ASR_SHA"],
                    status="pass", counts={"passed": len(rows)}, turns=rows, started_at=tick,
                    voice_target=cmd[cmd.index("--voice-target") + 1])
        data.update(self.fault)
        stdout.write(json.dumps(data).encode())
        return subprocess.CompletedProcess(cmd, 0)

    def test_preview_exact_approval_and_scope(self):
        approve = self.approval()
        for args in (approve[:2], approve[2:], [*approve[:3], 389], [*approve[:3], 391]):
            self.assertEqual(self.cli(*args)["status"], "blocked")
        self.receipt["voice"]["target"] = "slow"
        self.assertEqual(self.cli(*approve)["status"], "blocked")
        self.assertFalse(self.calls)

    def test_preflight_and_lab_fail_closed(self):
        for change in [dict(git_sha="b"*12), dict(baseline_file_sha256="e"*64), dict(mode="live"),
                       dict(status="pass"), dict(hard_failures=["invalid"]), dict(checks={}),
                       dict(validation=dict(tier=2)), dict(validation=dict(tier=4)),
                       dict(voice={**self.receipt["voice"], "replayed": False}),
                       dict(checks={**self.receipt["checks"], "invariants-check": "blocked"}),
                       dict(paid_plan={**self.receipt["paid_plan"], "max_new_turns": 391})]:
            with patch.dict(self.receipt, change):
                self.assertEqual(self.cli()["status"], "blocked", change)
        with patch.dict(P, same_lab=lambda *_: False):
            self.assertEqual(self.cli()["reason"], "different_replay_code")
        with patch.dict(P, voice_changes=lambda *_: ["crates/quack-agent/src/main.rs"]):
            self.assertEqual(self.cli()["reason"], "different_replay_code")
        next((self.root / "family").glob("*.wav")).write_bytes(b"changed")
        self.assertEqual(self.cli()["reason"], "invalid_fixtures")
        self.assertFalse(self.calls)

    def test_exact_pairs_then_supplement_only_missing_profile(self):
        approve = self.approval()
        self.assertEqual(self.cli(*approve)["status"], "measured")
        self.assertEqual(self.calls, [(MODEL, "family", c, 39) for c in ("reference", "quackctl")] * 5)
        self.assertEqual(self.cli(*approve)["status"], "blocked")
        self.plan(P["PROFILES"], D["MODELS"])
        self.receipt["paid_plan"]["missing"].remove(dict(model=MODEL, profile="family"))
        self.receipt["paid_plan"]["max_new_turns"] = 2050
        self.assertEqual(self.cli(*self.approval(2050))["status"], "measured")
        self.assertEqual(len(list(self.evidence.rglob("*.json"))), 40)
        self.assertEqual(sum(c[3] for c in self.calls), 2440)
        self.evidence_dir("empty")
        self.assertEqual(self.cli()["status"], "blocked")

    def test_combined_rollout_one_cap(self):
        self.plan(P["PROFILES"], D["MODELS"])
        self.assertEqual(self.cli(*self.approval(2440))["status"], "measured")
        self.assertEqual(sum(call[3] for call in self.calls), 2440)
        self.assertEqual(len(self.calls), 40)

    def test_one_complete_provider_and_one_missing_household(self):
        self.plan(P["PROFILES"], D["MODELS"])
        self.assertEqual(self.cli(*self.approval(2440))["status"], "measured")
        complete = self.evidence
        self.evidence_dir("partial")
        for src in complete.rglob("*.json"):
            dst = src.relative_to(complete)
            if dst.parts[0] == MODEL and src.name.startswith("household-"):
                continue
            (self.evidence / dst.parent).mkdir(parents=True, exist_ok=True)
            (self.evidence / dst).write_bytes(src.read_bytes())
        self.receipt["paid_plan"] = dict(missing=[dict(model=MODEL, profile="household")], max_new_turns=830)
        self.assertEqual(self.cli(*self.approval(830))["status"], "measured")
        self.assertEqual(self.calls[40:], [(MODEL, "household", c, 83) for c in ("reference", "quackctl")] * 5)

    def test_abort_during_first_call_prevents_second_charge(self):
        approve = self.approval()
        with patch.object(subprocess, "run", side_effect=KeyboardInterrupt):
            with self.assertRaises(KeyboardInterrupt):
                self.cli(*approve)
        self.assertEqual(len(list(self.evidence.rglob("*.json"))), 1)
        self.evidence_dir("replacement")
        self.assertEqual(self.cli(*approve)["status"], "blocked")
        self.assertFalse(self.calls)

    def test_duplicate_trial_stops_immediately(self):
        self.fault = dict(run_id="e" * 32)
        self.assertEqual(self.cli(*self.approval())["reason"], "duplicate_run")
        self.assertEqual(len(self.calls), 2)

    def test_stop_on_invalid_report_and_prevent_replay_in_other_directory(self):
        for i, fault in enumerate([dict(optimized=False), dict(model="wrong"), dict(turns=[]),
                                   dict(counts={"rate_limited": 1}), dict(counts={"missing_credentials": 1})]):
            self.receipt.update(timestamp_utc=f"2026-12-31T00:01:0{i}Z")
            self.fault = fault
            approve = self.approval()
            self.assertEqual(self.cli(*approve)["status"], "blocked")
            self.assertEqual(len(list(self.evidence.rglob("*.json"))), 1)
            self.evidence_dir(f"replacement-{i}")
            self.assertEqual(self.cli(*approve)["status"], "blocked")
            self.assertEqual(len(self.calls), i + 1)

    def test_lock_and_missing_auth_never_launch(self):
        approve = self.approval()
        T["LEDGER"].mkdir()
        with (T["LEDGER"] / "controller.lock").open("a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            self.assertEqual(self.cli(*approve)["reason"], "controller_busy")
        (self.root / "ai-auth.json").unlink()
        self.assertEqual(self.cli(*approve)["reason"], "missing_lab_login")
        self.assertFalse(self.calls)


if __name__ == "__main__":
    unittest.main()
