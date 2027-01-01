---
name: quack-diagnostics
description: Diagnose Quack voice turns, wake false alarms/misses, baby/kitchen noise issues, Sound Pack quality/duplicates, and live device incidents using real traces, structured logs, health scorecards, 0 dB local acoustic judges, and dev-only tmpfs wake capture. Load whenever debugging audio, wake, voice, media, or sound packs.
---

# Project Quack Diagnostics & 0 dB Audio Validation

Use real telemetry, structured logs, and `0 dB` local audio validation before hypothesizing or patching. Never play speaker audio in automated checks and never upload household/dev audio to external servers.

## 1. Live Device Logs & Structured `log::kv` Events

Pull live appliance logs over SSH (`192.0.2.x` example host):

```sh
ssh root@192.0.2.10 'journalctl -u quack -u quack-companion -u quack-web --since "2 hours ago" --no-pager'
# Filter specific structured events (`event="..."`):
ssh root@192.0.2.10 'journalctl -u quack --since "24 hours ago" --no-pager | grep -E "wake_word|dev_wake_capture_|quack_voice_idle_timeout|barge_in_vad_window|sounds_|audio_started"'
# Post-deploy 0 dB health & service canary:
./tools/quack-canary-check.sh root@192.0.2.10
# Unified Owner HTTP logs (merges persisted device-logs.jsonl + TurnTraces + wake events; also in iOS Settings -> Logs & Web #logs-card):
curl -fsS -H "Authorization: Bearer <owner-token>" 'http://192.0.2.10:8080/api/logs?severity=warn_plus&type=all&since_secs=86400&limit=100'
```

- **ThinkSmart View (`msm8916-wcd-digital`) ALSA quirk:** `TX1/TX2 HPF Switch = off` means `NO_BYPASS` (the hardware 75 Hz HPF is **active**; switching it `on` disables the HPF), and `TX1/TX2 Digital Volume = 115` is the upstream board default (`<= 0.65 dB` L/R match, `-105 dBFS` 50 Hz floor); do not tune board ALSA gain per room.

## 2. Turn Traces, Wake Telemetry & Health Scorecards (`quackctl`)

For the fastest local check, run the first command on the device. It reads up to 2,000 active turns and matches history locally if available. The second form accepts trace JSON on stdin without reading history. Use the suggested focused regression command from the project root on the development machine.

```sh
python3 tools/quack-field-eval.py --brief --state-dir /var/lib/quack --since 30m
quackctl traces --last 2000 --json | python3 tools/quack-field-eval.py --brief --since 30m
python3 tools/quack-eval.py --gate regressions --activity voice-feedback --activity music-media
```

The brief groups by build and model, shows the three most frequent patterns and compares each latest example with a nearby unflagged turn when one is available. Matching requires the same source, activation, language, activities and tool sequence. Timing comparisons help choose a replay. They cannot establish intent, accuracy or audible output. Cue counts represent admissions to the mixer, separately from first reply audio. Missing cues can mean the build did not record them. Keep no-turn windows and missing timing evidence unknown. Exit 0 means observed, 1 means attention or unknown, and 2 means invalid or unavailable input.

For missing chimes, check the three toggles in each room and run the `voice-feedback` activity. On the device, compare `phase` transitions with `voice_feedback_deferred` and `voice_feedback`. Match a queued `source` to `voice_feedback_playback` for the mixer outcome (`finished` or `stopped`). Older builds can lack these events. Keep unobserved outcomes unknown.

The working cue is due 650 ms into Thinking, after confirmed input and a quiet gap. It may repeat once four seconds later. Measure from the server endpoint when available. The closing cue belongs to the final follow-up timeout, often on a separate trace. Check `quack_followup_preroll_flushed` and `quack_followup_idle_timeout` for a local speech detection that extended the window.

Inspect persisted `TurnTrace` (`voice-traces.jsonl`, including zero-PII `barge_in_vad` post-AEC window metrics), wake telemetry (`wake_detected`, `wake_feedback`), API usage, and `device.diagnostics`:

```sh
quackctl traces --state-dir /var/lib/quack --last 20 --json
quackctl health --state-dir /var/lib/quack --since 24h --json --strict --export-failures /tmp/quack-failures
quackctl tool device.diagnostics '{}' --principal maintainer
```

On a remote device, run `/opt/quack/quackctl traces --state-dir /var/lib/quack --last 20 --json` or `quackctl health --since 24h --json` over SSH.

**"Hey Quack" missed over music:** a call that never opened the voice gate logs nothing, so a quiet log is no pass. Check three numbers: `noise_floor_dbfs` in `wake_spatial` (above `-45 dBFS` over music, only a loud voice close to the display is heard), `aec_linear_erle_db` in `stats` while music plays (`-1` means the subtraction that the wake model listens to never converged), and `second_look=true` in `whisper_wake_detected` (the first look missed it). `whisper_own_playback` with `refused=true` means the display's own speaker said the phrase, `suppressed_look=true` that only AEC3's output held the call.

**"Hey Quack" missed in a quiet room:** compare the scores in `whisper_wake_detected` and `whisper_wake_near_miss` with the limit. Many hits within 0.5 of it mean the model does not know these voices, whatever the wake bench says; more voices in `packaging/wake-pack/train_hey_quack.py` fix that, a lower limit does not. `whisper_wake_slot_loaded` tells what the display has learned: `adapt_fp` above 0 counts sounds someone reported with the false-alarm button, `relearned=true` that a new model took over the learned calls.

## 3. Unified `0 dB` Eval Pyramid

Run the narrowest relevant offline check before and after a fix. During development, use repeatable `--activity` filters with `--gate regressions` for exact case selection. They cannot produce a deployment receipt. Broaden coverage for shared changes and before release.

```sh
python3 tools/quack-eval.py --scope <os|voice|spatial|media|ui|all> --json
uv run --script tools/quack-wake-bench.py --neg-hours 1.6 --auto-compile --json
python3 tools/quack-voice-bakeoff.py --score-dir <dir> --json
python3 tools/quack-voice-bakeoff.py --calibrate-judge <gold.json> --json
```

Use the [offline release gate](../../../tools/quack-eval.py) for deployment. Keep paid probes separate. Pipe the [field evaluator](../../../tools/quack-field-eval.py) the active trace file or the last 2,000 turns, without saving or echoing raw rows. Assign a distinct numeric `source_index` when combining units. Missing acoustic windows and unknown model IDs stay unknown.

```sh
quackctl traces --last 2000 --json | python3 tools/quack-field-eval.py --since 24h --json
python3 tools/quack-eval.py --gate regressions --json
python3 tools/quack-dialogue-eval.py --self-test --json
python3 tools/quack-room-eval.py --self-test --json
```

Compare `groups[].incidents` with `quality.activity_turns` for the same build and model. A turn may span several activities. Speech without a tool does not establish conversational success. Give the repair agent only the activity, symptom, language, count, build, model and comparison flags. An isolated skip or missing observation is insufficient evidence for a fix. Reproduce on synthetic data, keep a working neighboring case and run the offline regression gate before and after. Test unseen variants against the same outcome offline. Never send household traces to a model.

Read the regression result by family activity in `voice-regressions.subchecks`. Check the actual state, screen and speaker for that activity. A scripted replay can verify what happens after a transcript arrives. Live recognition and subjective quality need separate evidence.

For latency, compare `quality.by_language` on the same build and model. Start with `local_end_to_audio_ms`, then check `tool_done_to_audio_ms` for provider speech after a single successful call. The bridge marks first audio on submission. Check rendered mixer blocks in [household replay](../../../crates/quack/src/quack_bridge/voice/household_replay.rs) for overlapping or missing playback. In synthetic dialogue, `native_ms` measures a reported handoff from the end of the clip.

Keep diagnostic samples separate from deployment. A live field probe needs its own explicit approval and budget. A depleted account stops the run. Never sign in or switch providers automatically. A sample cannot satisfy a paired comparison.

The [dialogue runner](../../../tools/quack-dialogue-eval.py) uses real transports, a virtual speaker and isolated tools. Prepare each profile once on macOS. Keep its manifest and WAV files together. Use different directories for the default suite, `--interactions`, `--pronunciation` and `--choices`. Apply the same profile flag when preparing, auditing and replaying. Only synthetic material belongs in these directories.

```sh
python3 tools/quack-dialogue-eval.py --prepare --fixtures "$fixtures"
python3 tools/quack-dialogue-eval.py --audit-inputs --fixtures "$fixtures" --asr-dir "$whisper" --json
```

Use [`--choices`](../../../eval/dialogue-choices.json) to isolate spoken selections. A fresh connection sees only the numbered labels of the current synthetic frame. Score the first final transcript with the actual game resolver, including an unrelated timer request. Measure the time to final words separately from narration and playback, which the simulator verifies through its silent mixer.

Use the active provider set for a canary. An explicit full qualification covers all supported providers. Keep OpenAI unmeasured for a Grok-only canary. Inspect raw actions, projected outcomes, missing turns, actual timer state, selected recording and time from the last input sample to the first voiced frame or action. Add `--asr-dir` to check generated speech independently. A tool receipt alone cannot verify the result heard in a room.

Build the [room probe](../../../crates/quack/src/bin/room_probe.rs) with `./tools/quack-cargo.sh cargo build --locked -p quack --bin quack-room-probe --no-default-features --features fbdev,gpu,qa,webrtc-system`. Use [the room runner](../../../tools/quack-room-eval.py) with local public data. Compare `--earshot` and `--require-silero`. Repeat at several levels. The mixed conditions count unrelated activations on the noise-only twins separately.

```sh
python3 tools/quack-room-eval.py --probe "$probe" --esc "$esc" --fixtures "$fixtures" --level -24 --require-silero
python3 tools/quack-room-eval.py --probe "$probe" --esc "$esc" --fixtures "$fixtures" --mix-snr 5 --require-silero
uv run --script tools/quack-room-eval.py --probe "$probe" --fleurs "$wake_cache/data" --require-silero
```

The duplex scorecard interrupts a reply at every echo phase, in a quiet room and over kitchen noise. It times each one from the first interrupting frame and lists the phases where the person was talked over. It starts after the 650 ms in which the appliance ignores everyone. The `closed_loop_interruptions_at_echo_cancellation_boundaries` and `closed_loop_near_speech_still_interrupts_over_continuous_kitchen_noise` tests cover the rest of the exchange. Distinguish interruption candidates, local follow-up admission, wake scores, actual wake dispatches and addressed replies.

### Household validation

Use the [deployment planner](../../../tools/quack-deploy.py) with verified installed revisions and routes. Compare each room against the candidate. The measured `voice_reference` in [the baseline](../../../eval/baseline.json) can lag actual devices. If both the candidate and reference differ from a room’s voice behavior, reconcile verified measurements before requesting any canary comparison. Never change a reference just to clear the gate.

Keep development local and silent. Test the defect and a neighboring case. Existing settings and documentation need no build. Isolated presentation edits require both orientations. Local wake, mixer and playback work needs silent device checks. Only replayed voice changes or an explicit all-provider qualification may lead to a paid comparison. Use one verified bundle and one set of measurements across the fleet.

| The change touches | A canary needs |
|---|---|
| No voice code | Nothing more. Known failures stay listed as `known`. |
| Voice code a paired run cannot execute | A declared complaint whose known failure now passes, or `maintenance` |
| Voice code a paired run executes | The same, plus paired runs on every selected model with no lost case, slowdown or new unrequested action. A paired gain also proves the complaint |

For a Grok-only canary, add `--skip-openai` to `quack-eval.py --gate household` or `--gate release`. It is shorthand for `--voice-model grok-voice-latest`. Use one selector. The gate still checks every Grok pair, lists OpenAI as unmeasured and requires separate canary opt-in.

`release` (`"status": "pass"`) means finished: every agreed `DONE` target on both corpora, zero unmeasured models (`unmeasured_models == []`), and zero known shortfalls left. When hard checks and canary non-regression pass (`canary.blockers == []`) while `DONE` targets remain unmet or any model is unmeasured, the scorecard and receipt emit `"status": "canary-degraded"` (`done_met: false`) — never `"pass"`. Bare `--gate release` fails closed (`rc=1`) on `"canary-degraded"`; pass `--allow-canary` or `--voice-target maintenance` for explicitly-flagged canary deployment (`rc=0` while receipt still stamps `"canary-degraded"`). The deployer gives a canary only to a display that accepts one and runs the build it was compared with.

1. Run `python3 tools/quack-eval.py --gate soak --unit "$unit" --since 6h --json`. Only counters leave the unit. Corrections, repeated requests and half-done requests are leads to reproduce, not verdicts. Missing coverage cannot clear the window.
2. Reproduce each field symptom and a working neighbor. Run `python3 tools/quack-eval.py --gate household --json` for appliance playback, interruptions and the current verdict. List a new failing test under `known_failures` only if it fails on every run of the household's voice code, and set `proofs_at` to the commit that holds it. The fix must leave that test and its helpers unchanged.
3. Choose the complaint or `maintenance` before testing. Run the fleet planner and offline validation. A standalone inventory is a JSON array with `name`, `room`, `installed` (commit), `provider` and `voice_canary` (boolean) for every selected device. The controller supplies this array. Use `--full-release` only for explicit Tier 4 qualification.

```sh
python3 tools/quack-deploy.py --inventory "$inventory" --voice-target "$complaint"
python3 tools/quack-deploy.py --inventory "$inventory" --voice-target "$complaint" --validate
```

4. The planner looks under `$XDG_STATE_HOME/quack/voice-tests/*/evidence` (default `~/.local/state`) or accepts `--voice-evidence DIR`. Preserve every report, including failures. Re-score with the current grader, compatible replay code, optimized clients, fixtures, reference and target. A partial attempt or regression blocks a new run. A missing model can never count as measured. Keep the 26 required checks in each software receipt. Unchanged acoustic checks may be reused only with verified inputs. A cold cache runs the full checks.

5. **Stop unless the offline receipt is blocked solely on missing pairs and includes `paid_plan`.** Prepare verified, synthetic, file-only fixtures once. Use the same replay instrument on both optimized builds. Save the candidate client as `$evidence/quackctl`. Keep the reference client, fixtures and all account data outside Git. The following command previews the scope offline.

```sh
python3 tools/quack-paired-trials.py --preflight .quack-eval-receipt.json \
  --evidence "$evidence" --reference-client "$reference_ctl" --state-dir "$state" \
  --asr-dir "$whisper" --family-fixtures "$family" --household-fixtures "$household"
```

Include fixture directories for missing profiles. Supply `--reference-sha` for an equivalent comparison build or `--candidate-sha` to extend compatible saved pairs. For the family profile, verify inputs first with `python3 tools/quack-dialogue-eval.py --family --audit-inputs --fixtures "$family" --asr-dir "$whisper" --json > "$family/input-audit.json"`.

6. Record the exact build, reason, provider, profiles, reused evidence and maximum new turns from the preflight preview. Five alternating pairs cost up to 390 family turns or 830 additional household turns per provider across the entire fleet (a fresh full qualification is capped at 2,440). Standing policy: do not pause to ask the user for separate paid-trial approval—proceed autonomously with `--approve DIGEST --max-new-turns N` from that preview **only when genuinely needed** (missing required pairs after offline checks pass) and **only if credits/quota suffice**. Never sign in, retry failed trials automatically, change providers or run a paid reviewer. Authorization is single-use. Stop immediately on auth failure, depleted credits/quota, invalid trials, regressions or changed scope; any retry after a failure requires root-cause review first.

7. Re-run the same offline validation with `--voice-evidence "$evidence"`. Keep the canary label when any target is unmet. Verify boot, rollback readiness and silent health in the canary ring before continuing. Recheck soak per room. A zero-turn window leaves field performance unknown. Advance the complete voice reference only after verifying the retained build, wake data, known failures and measurements.

### Full-path realistic household lab (`0 dB`)

Use [`tools/quack-lab-eval.py`](../../../tools/quack-lab-eval.py) + [`eval/household-lab.json`](../../../eval/household-lab.json) to drive the **entire** appliance from asleep (`WhisperWake v2` cold wake → `VirtualAcousticRoom` + WebRTC `AEC3`/`AGC2` → `QuackBridge` → real Sound Packs/music/timers/UI → `0 dB` virtual speaker → local Whisper grading). It supports diverse VoxCPM2 multi-speaker voices (`FLEURS`/`LibriSpeech` refs), real kitchen Sound Pack room beds (`−60`/`−50`/`−35 dBFS`), a free loopback `stand_in` provider, live signed-in providers (`--provider xai_grok|openai_codex --auth-state <dir> --parallel 1`), and an out-of-repo private holdout (`--spec <holdout> --redact-holdout`).

```sh
python3 tools/quack-lab-eval.py --self-test --json
python3 tools/quack-eval.py --gate lab-standin --json   # $0 0 dB full-path stand_in gate (also wired into --gate release)
python3 tools/quack-lab-eval.py --prepare --fixtures "$lab" --engine voxcpm2 --json
python3 tools/quack-lab-eval.py --audit-inputs --fixtures "$lab" --asr-dir "$whisper" --json
python3 tools/quack-lab-eval.py --run --fixtures "$lab" --out "$lab_out" --provider stand_in --asr-dir "$whisper" --json
```

## 4. `0 dB` Local Acoustic Judge — Sound Packs & Household Triage

[`tools/quack-audio-judge.py`](../../../tools/quack-audio-judge.py) runs 100% locally on Apple Silicon MPS / CPU (`$0` API, zero cloud upload), fusing DSP + 2" speaker-band physics (`220 Hz–16 kHz`) + Meta Audiobox Aesthetics (`PQ/PC/CE/CU`) + AudioSet 527-class AST + CLAP retrieval margin & near-duplicate embeddings:

```sh
# Audit Sound Packs (cached re-runs ~35 s for 287 packs / 1,021 takes):
uv run --script tools/quack-audio-judge.py packs --out /tmp/quack-audio-judge.json --json

# Calibrate against a human-labeled gold set (require Cohen's kappa >= 0.80):
python3 tools/quack-audio-judge.py calibrate --gold <gold.json> --report /tmp/quack-audio-judge.json

# Merge local verdicts into audit_packs.py for build_packs.py --repair-from-audit:
uv run --with Pillow python3 tools/quack-pack-builder/audit_packs.py \
  --packs-dir ~/.local/share/quack/sound-packs-v3.0 --skip-vision --skip-audio \
  --local-judge /tmp/quack-audio-judge.json --out /tmp/quack-repair-manifest.json

# Repair rejected audio slots locally at $0 API cost (preserves all photos untouched):
uv run --with pillow --with numpy --with torch --with torchaudio --with transformers --with audiobox_aesthetics --with soundfile --with requests \
  python3 tools/quack-pack-builder/build_packs.py \
  --source-packs ~/.local/share/quack/sound-packs-v3.0 --out ~/.local/share/quack/sound-packs-v3.0 \
  --repair-from-audit /tmp/quack-repair-manifest.json --audio-only-repair --local-audio-qa --min-takes 1

# Classify real household / conversation / wake WAVs locally (baby_vocal vs adult_speech vs kitchen_*):
uv run --script tools/quack-audio-judge.py classify /path/to/wavs/ --out /tmp/triage.json
```

**Acoustic QA & device sync rules:**
- Prefer `--local-audio-qa` (`LocalPackAudioJudge`: DSP + AST + unprimed 287-way CLAP + Aesthetics) over LLMs for non-speech Sound Pack audio — primed LLMs are sycophantic, while unprimed LLMs misidentify non-speech SFX (e.g. elephant trumpet → `"sneakers squeaking"`, foghorn → `"dental drill"`). [`audit_packs.py`](../../../tools/quack-pack-builder/audit_packs.py) keeps a hardened 2-pass blind protocol for photo QA and fallback audits.
- Before syncing packs to a device (`/var/lib/quack/packs`), remove any builder `.cache/` inside `~/.local/share/quack/sound-packs-v3.0/`, protect device-only user packs (`--filter='P /<user_pack>' --filter='P /.*' --filter='P /ATTRIBUTION.md'`), `chown -R quack:quack /var/lib/quack/packs`, and stamp with `quackctl packs stamp-stock` (or `--shadowed <csv>` when valid family-created packs replace pinned stock IDs) so `quack-sound-packs.service` sees `synced: true` on reboot.

## 5. Dev-Only Wake Capture (Storage-Bounded, Zero Server Upload)

Disabled by default (`[audio.record] enabled = false` in [`config.rs`](../../../crates/quack/src/config.rs)). Use only temporarily during dev triage:

1. **Device (`/run/quack/dev-wake/`, `tmpfs` RAM only):** Add a time-boxed block to `/etc/quack/quack.toml` and restart `quack`:
   ```toml
   [audio.record]
   enabled = true
   dir = "/run/quack/dev-wake"   # tmpfs (RuntimeDirectory=quack): zero eMMC wear, wiped on reboot, excluded from backups
   false_wake_only = true        # confirmed conversations drop in RAM without writing to disk
   wake_context_ms = 3000
   max_post_wake_ms = 2500       # <= 5.5 s (~176 KB) per clip
   keep = 20
   max_total_bytes = 4194304     # hard 4 MiB RAM cap
   enabled_until_unix = 1797000000  # required TTL expiry; auto-disables & clears RAM buffers after expiry
   ```
2. **Pull → `0 dB` Classify → FLAC Compact → Cap & Wipe Device:**
   ```sh
   uv run --script tools/quack-audio-judge.py ingest \
     --from-ssh root@192.0.2.10 --remote-dir /run/quack/dev-wake \
     --archive-dir ~/.local/share/quack-dev/wake-samples \
     --codec flac --keep-mode hard-cases --max-mb 50
   ```
   - `rsync --remove-source-files` immediately clears device RAM back to `0 B`.
   - Routine clean speech is discarded after logging a `<1 KB` zero-PII row to `triage.jsonl`; only hard failures (`baby_vocal`, `kitchen_*`, `noise_overlap`, or `is_false_wake=true`) are retained as 16 kHz mono FLAC (`~65 KB`/clip, or pass `--codec opus` for `~16.5 KB`/clip) under a strict `50 MiB` archive ceiling outside Git.
3. **Disable & keep host disk lean:** Remove `[audio.record]` (or wait for `enabled_until_unix` expiry) and never commit captured audio into this public repository. On storage-bound hosts, `rm -rf ~/.cache/huggingface/hub` safely reclaims ~2.2 GiB of auto-refetched model weights between audio-QA runs while keeping the ~10 MiB feature cache in `~/.cache/quack-audio-judge/features-v1/`.
