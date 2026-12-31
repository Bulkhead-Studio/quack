#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
"""Exercise tier selection and release receipts without a device, a build or live accounts."""
from argparse import Namespace
from contextlib import redirect_stderr, redirect_stdout
import io
import json
import os
from pathlib import Path
import runpy
import sys
import tempfile
import unittest
from unittest.mock import patch

from lib import deploy_tiers as tiers

PLAN = runpy.run_path(str(Path(__file__).with_name("quack-deploy.py")))["plan"].__globals__
E = PLAN["EVAL"]["main"].__globals__
P = PLAN["POLICY"]
MODELS = P["D"]["MODELS"]
GROK = tiers.PROVIDERS["xai_grok"]
UI = "crates/spike-ui/ui/casa.slint"
VOICE = "crates/quack-agent/src/voice.rs"
MIXER = "crates/quack/src/mixer.rs"


class Tiers(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.repo = self.root/"checkout"
        self.repo.mkdir()
        self.enterContext(patch.dict(os.environ, XDG_CACHE_HOME=temp.name, XDG_STATE_HOME=temp.name))
        tiers.git(self.repo, "init", "--quiet")
        self.base = self.commit({UI: 'text: "Hello";', VOICE: "fn tool_contract() {}", MIXER: "fn mix() {}"})
        self.head = self.base

    def commit(self, changes):
        for name, body in changes.items():
            path = self.repo/name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(body + "\n")
        tiers.git(self.repo, "add", ".")
        tiers.git(self.repo, "-c", "user.email=test@example.com", "-c", "user.name=Test",
                  "-c", "commit.gpgsign=false", "commit", "-qm", "Test input")
        self.head = tiers.git(self.repo, "rev-parse", "--short=12", "HEAD").decode().strip()
        return self.head

    def plan(self, installed=None, reference=None, providers=("xai_grok", "xai_grok"), **kw):
        rows = [dict(name=str(i), room=str(i), installed=installed or self.base, provider=provider,
                     voice_canary=True) for i, provider in enumerate(providers)]
        args = Namespace(**{**dict(full_release=False, voice_evidence=None, voice_target="maintenance",
                                   device=False, with_os=False, validate=False), **kw})
        evaluator = dict(PLAN["EVAL"],
                         load_baseline=lambda _: {"voice_reference": {"git_sha": reference or self.base}})
        with patch.dict(E, REPO_ROOT=self.repo), patch.dict(PLAN, ROOT=self.repo, EVAL=evaluator):
            return PLAN["plan"](rows, args)

    def test_preview_tracks_edits_relative_to_installed_build_without_spending(self):
        self.commit({UI: 'text: "Updated";'})
        (self.repo/MIXER).write_text("fn changed() {}\n")
        tiers.git(self.repo, "add", MIXER)
        before = tiers.git(self.repo, "diff", "--cached")
        result = self.plan()
        self.assertTrue(result["preview_only"])
        self.assertIsNone(result["candidate"])
        self.assertEqual(result["working_tree_base"], self.head)
        self.assertEqual(result["tier"], 2)
        self.assertCountEqual(result["rooms"][0]["changes"], [UI, MIXER])
        (self.repo/MIXER).write_text("fn mix() {}\n")
        self.assertEqual(self.plan()["tier"], 1)
        (self.repo/UI).write_text("clicked => { root.send(); }\n")
        self.assertEqual(self.plan()["tier"], 2)
        new_tool = (self.repo/VOICE).with_name("new_tool.rs")
        new_tool.write_text("fn schema() {}\n")
        with patch.object(tiers, "discover", side_effect=AssertionError), \
                patch.object(tiers, "inspect_pairs", side_effect=AssertionError):
            for full in (False, True):
                result = self.plan(full_release=full)
                self.assertEqual(result["tier"], 4 if full else 3)
                self.assertEqual(result["rooms"][0]["replayed"], [str(new_tool.relative_to(self.repo))])
                self.assertEqual((result["missing"], result["max_new_turns"]), ([], 0))
            with self.assertRaisesRegex(ValueError, "commit changes before validation"):
                self.plan(validate=True)
        self.assertEqual(tiers.git(self.repo, "diff", "--cached"), before)

    def test_preview_classifies_untracked_and_unsafe_files_conservatively(self):
        (self.repo/"README.md").write_text("note\n")
        self.assertEqual(self.plan()["tier"], 0)
        (self.repo/UI).write_text('text: "Local title";\n')
        self.assertEqual(self.plan()["tier"], 1)
        icon = (self.repo/UI).with_name("new.svg")
        icon.write_text("<svg/>\n")
        self.assertEqual(self.plan()["tier"], 1)
        icon.unlink()
        icon.symlink_to("casa.slint")
        self.assertEqual(self.plan()["tier"], 2)
        (self.repo/"unknown").write_text("review\n")
        self.assertTrue(self.plan()["blocked"])

    def test_simulator_assertions_do_not_change_device_scope(self):
        self.commit({"tools/quack-e2e-voice.py": "# voice assertions",
                     "tools/quack-e2e.py": "# touch assertions"})
        self.assertEqual(self.plan()["tier"], 0)
        self.commit({UI: 'if root.listening: Rectangle {}'})
        plan = self.plan()
        self.assertEqual(plan["tier"], 2)
        self.assertEqual(plan["rooms"][0]["changes"], [UI])
        self.assertIn("ui", plan["extra"])
        self.commit({MIXER: "fn device_change() {}"})
        self.assertIn(MIXER, self.plan()["rooms"][0]["changes"])

    def test_no_release_for_tooling_despite_reference_drift(self):
        installed = self.commit({VOICE: "fn newer() {}"})
        self.commit({"tools/quack-eval.py": "# CLI change", "AGENTS.md": "Notes"})
        result = self.plan(installed)
        self.assertEqual((result["tier"], result["max_new_turns"], result["blocked"]), (0, 0, []))
        self.commit({MIXER: "fn device_change() {}"})
        self.assertIn("reconcile", self.plan(installed)["blocked"][0])
        self.assertEqual(self.plan(installed)["max_new_turns"], 0)

    def test_routine_and_device(self):
        self.commit({UI: 'text: "Good morning";'})
        self.assertEqual(self.plan()["tier"], 1)
        self.commit({UI: "clicked => { root.send(); }"})
        self.assertEqual(self.plan()["tier"], 2)
        self.commit({MIXER: "fn offline() {}", "packaging/quack.service": "unit"})
        result = self.plan()
        self.assertEqual((result["tier"], result["extra"], result["max_new_turns"]), (2, ["ui", "os"], 0))
        self.assertEqual(self.plan(self.head, self.head, with_os=True)["tier"], 2)

    def test_voice_change_costs_once_per_active_provider(self):
        self.commit({"crates/quack-agent/src/tools/settings.rs": "pub fn schema() {}", UI: "width: 5px;"})
        result = self.plan()
        self.assertEqual((result["tier"], result["models"], result["max_new_turns"]), (3, [GROK], 390))
        self.assertEqual(result["extra"], ["ui"])
        self.assertEqual(self.plan(providers=("xai_grok", "openai_codex"))["max_new_turns"], 780)
        self.assertEqual(self.plan(full_release=True)["max_new_turns"], 2440)
        self.assertEqual(self.plan(providers=("auto",))["action"], "hold")
        self.commit({"unknown/opaque": "data"})
        self.assertEqual(self.plan()["max_new_turns"], 0)
        self.assertTrue(self.plan()["blocked"])

    def test_partial_and_failed_measurement_cannot_trigger_a_retry(self):
        self.commit({VOICE: "fn candidate() {}"})
        path = self.root/"quack/voice-tests/example/evidence"/GROK/"reference"
        path.mkdir(parents=True)
        (path/"incomplete.json").write_text("{}")
        result = self.plan()
        self.assertEqual(result["max_new_turns"], 0)
        self.assertTrue(result["blocked"])
        result = dict(candidate=dict(voice_target="maintenance", profiles=["family"]),
                      canary=dict(blockers=["lost_case"]), issues=[])
        _, budget, issues = tiers.inspect_pairs(
            P, lambda *a, **k: [dict(id=GROK, comparison=result, invalid=[])],
            path.parents[1], self.base, "maintenance", [GROK], True)
        self.assertIn("lost_case", issues[0])
        self.assertEqual(budget["max_new_turns"], 830)

    def test_cache_requires_origin_inputs_and_an_eligible_diff(self):
        key = "e"*64
        gates = [E["GateResult"](name, "pass", 1, "ok", "test").to_dict() for name in tiers.REUSABLE]
        tiers.save_checks(self.base, key, gates)
        self.commit({UI: 'text: "Updated";'})
        record = tiers.cache_record(self.repo, self.head, key)
        self.assertEqual(record["source"], self.base)
        checks = dict.fromkeys(tiers.REUSABLE, "pass")
        v = dict(installed=[self.base], tier=1, ui="pass", inputs=key, checksum=record["checksum"],
                 reused=dict.fromkeys(checks, self.base), executed=[])
        receipt = dict(git_sha=self.head, hard_failures=[], checks=checks, validation=v,
                       voice=dict(reference=self.base, replayed=False))
        with patch.object(tiers, "current_inputs", return_value=key):
            tiers.verify_validation(self.repo, P, receipt, {})
            v["ui"] = "fail"
            with self.assertRaises(ValueError):
                tiers.verify_validation(self.repo, P, receipt, {})
            v["ui"] = "pass"
        with patch.object(tiers, "current_inputs", return_value="f"*64), self.assertRaises(ValueError):
            tiers.verify_validation(self.repo, P, receipt, {})
        self.commit({UI: "visible: false;"})
        self.assertIsNone(tiers.cache_record(self.repo, self.head, key))
        path = tiers.cache_root()/(key+".json")
        path.write_text(path.read_text().replace('"pass"', '"known"'))
        self.assertIsNone(tiers.cache_record(self.repo, self.base, key))

    def test_metadata_cannot_weaken_a_voice_change(self):
        self.commit({VOICE: "fn behavior() {}"})
        v = dict(tier=1, installed=[self.base], ui="pass", reused={}, executed=[])
        r = dict(validation=v, git_sha=self.head, voice=dict(reference=self.base, replayed=True,
                 models=[GROK]), hard_failures=[], checks={}, voice_evidence=[],
                 unmeasured_models=list(set(MODELS)-{GROK}))
        with self.assertRaises(ValueError):
            tiers.verify_validation(self.repo, P, r, {})
        v["tier"] = 3
        with self.assertRaises(ValueError):
            tiers.verify_validation(self.repo, P, r, {})
        r["voice_evidence"] = [{"id": GROK}]
        tiers.verify_validation(self.repo, P, r, {})
        r["paid_plan"] = {"max_new_turns": 390}
        with self.assertRaises(ValueError):
            tiers.verify_validation(self.repo, P, r, {})

    def release(self, level, *, known=False, failed=False):
        # Drive the real release aggregator with fake local test outputs. Write
        # only into a disposable directory, never the deployer's receipt.
        def gate(name, status="pass"):
            return E["GateResult"](name, status, 1, "test", "test")
        base = E["load_baseline"](E["DEFAULT_BASELINE_PATH"])
        names = base["release_checks"]
        metrics = dict(base["measured_metrics"], eval_total_cpu_pct=0)
        checks = dict(_uncommitted=lambda: False, _current_git_sha=lambda: self.head,
                      run_hygiene_gates=lambda: [gate(n) for n in names[:6]],
                      run_simple_gate=lambda name, *_: gate(name),
                      run_whisper_wake_bench_gate=lambda **k: (gate("whisper-wake-bench"), metrics))
        for i, name in enumerate(("voice_bakeoff_selftest", "quack_qa_selftest", "wake_bench_selftest",
                                  "core_lib_tests", "voice", "voice_facade_ab", "fast_voice_closed_loop",
                                  "quackctl_health_selfcheck", "", "spatial_scorecard", "stop_tflite_recall",
                                  "voice_duplex_scorecard", "lab_standin"), 11):
            if name:
                status = "fail" if failed and i == 11 else "known" if known and i == 22 else "pass"
                checks["run_"+name+"_gate"] = lambda *a, n=names[i], s=status, **k: gate(n, s)
        def context(args, *a):
            models = args.voice_model or list(MODELS)
            pending = [(m, p) for m in models for p in (P["PROFILES"] if level == 4 else ["family"])]
            return dict(current_inputs=lambda *a: None, cache_record=lambda *a: None), dict(
                tier=level, installed=[self.base], reused={}, extra=[]), models, tiers.estimate(P, pending)
        checks["_deployment_context"] = context
        checks["run_promotion_gate"] = lambda *a, **k: E["GateResult"](
            "voice-promotion", "blocked", 1, "Missing paired dialogue runs (--voice-evidence)", "test",
            voice=dict(reference=base["voice_reference"]["git_sha"], replayed=True, done_met=False,
                       target="maintenance", tier=None, unmeasured_models=[]))
        path = self.root/"receipt.json"
        argv = ["quack-eval.py", "--gate", "release", "--deployment-tier", str(level), "--voice-target",
                "maintenance", "--installed-build", self.base, "--write-receipt", str(path), "--json"]
        if level == 3:
            argv.extend(["--voice-model", GROK])
        with (patch.dict(E, checks), patch.object(sys, "argv", argv),
              redirect_stdout(io.StringIO()) as output, redirect_stderr(io.StringIO()) as progress):
            self.assertEqual(E["main"](), 1)
        score = json.loads(output.getvalue())
        self.assertIn("Checking promotion requirements offline", progress.getvalue())
        self.assertEqual(score["validation"]["total_ms"], score["total_ms"])
        self.assertEqual(len(score["validation"]["slowest"]), 3)
        return json.loads(path.read_bytes())

    def test_blocked_gate_and_budget_runner_agree(self):
        runner = runpy.run_path(str(Path(__file__).with_name("quack-paired-trials.py")))
        for tier, cap in ((3, 390), (4, 2440)):
            receipt = self.release(tier)
            self.assertEqual(receipt["checks"]["voice-promotion"], "blocked")
            self.assertEqual(receipt["paid_plan"]["max_new_turns"], cap)
            self.assertTrue(runner["preflight"](receipt, self.head))
        incomplete = self.release(4, known=True)
        self.assertNotIn("paid_plan", incomplete)
        self.assertEqual(incomplete["validation"]["known_failures"], ["voice-duplex-scorecard"])
        self.assertNotIn("paid_plan", self.release(3, failed=True))

    def test_interrupted_validation_keeps_the_plan_and_cancels_budget(self):
        args = Namespace(write_receipt=self.root/"receipt", with_os=False)
        self.commit({VOICE: "fn changed() {}"})
        report = self.plan()
        self.assertEqual(report["max_new_turns"], 390)
        with patch.object(PLAN["subprocess"], "run", return_value=Namespace(stdout="", returncode=2)):
            result = PLAN["validate"](report, args)
        self.assertEqual(len(result["rooms"]), 2)
        self.assertEqual((result["action"], result["max_new_turns"]), ("hold", 0))
        self.assertIn("exited 2", result["blocked"][0])


if __name__ == "__main__":
    unittest.main()
