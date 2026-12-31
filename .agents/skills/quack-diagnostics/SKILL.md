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

Always run the relevant scoped scorecard before and after fixes:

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

Compare `groups[].incidents` with `quality.activity_turns` for the same build and model. A turn may span several activities. Speech without a tool does not establish conversational success. Give the repair agent only the activity, symptom, language, count, build, model and comparison flags. An isolated skip or missing observation is insufficient evidence for a fix. Reproduce on synthetic data, keep a working neighboring case and run the offline regression gate before and after. Have a fresh reviewer check unseen variants against the same outcome. Never send household traces to a model.

Read the regression result by family activity in `voice-regressions.subchecks`. Check the actual state, screen and speaker for that activity. A scripted replay can verify what happens after a transcript arrives. Live recognition and subjective quality need separate evidence.

For latency, compare `quality.by_language` on the same build and model. Start with `local_end_to_audio_ms`, then check `tool_done_to_audio_ms` for provider speech after a single successful call. The bridge marks first audio on submission. Check rendered mixer blocks in [household replay](../../../crates/quack/src/quack_bridge/voice/household_replay.rs) for overlapping or missing playback. In synthetic dialogue, `native_ms` measures a reported handoff from the end of the clip.

For a signed-in synthetic test add `--live --quackctl "$ctl" --state-dir "$state" --dialogue-fixtures "$fixtures"` to field evaluation. It selects an affected model and scene from the counters. Report `skipped_depleted` separately, keep evaluating other models and never turn an unavailable test into a pass.

The [dialogue runner](../../../tools/quack-dialogue-eval.py) uses real transports, a virtual speaker and isolated tools. Prepare each profile once on macOS. Keep its manifest and WAV files together. Use different directories for the default suite, `--interactions`, `--pronunciation` and `--choices`. Apply the same profile flag when preparing, auditing and replaying. Only synthetic material belongs in these directories.

```sh
python3 tools/quack-dialogue-eval.py --prepare --fixtures "$fixtures"
python3 tools/quack-dialogue-eval.py --audit-inputs --fixtures "$fixtures" --asr-dir "$whisper" --json
python3 tools/quack-dialogue-eval.py --live --model "$model" --quackctl "$ctl" --state-dir "$state" --fixtures "$fixtures" --json
```

Use [`--choices`](../../../eval/dialogue-choices.json) to isolate spoken selections. A fresh connection sees only the numbered labels of the current synthetic frame. Score the first final transcript with the actual game resolver, including an unrelated timer request. Measure the time to final words separately from narration and playback, which the simulator verifies through its silent mixer.

By default, compare `grok-voice-latest` and `gpt-live-1.2-codex` on identical fixture digests. If the user asks to skip OpenAI, collect only Grok evidence and skip OpenAI sign-in and live probes. Inspect raw actions, projected outcomes, missing turns, actual timer state, selected recording and time from the last input sample to the first voiced frame or action. Add `--asr-dir` to check generated speech independently. A tool receipt alone cannot verify the result heard in a room.

Build the [room probe](../../../crates/quack/src/bin/room_probe.rs) with `./tools/quack-cargo.sh cargo build --locked -p quack --bin quack-room-probe --no-default-features --features fbdev,gpu,qa,webrtc-system`. Use [the room runner](../../../tools/quack-room-eval.py) with local public data. Compare `--earshot` and `--require-silero`. Repeat at several levels. The mixed conditions count unrelated activations on the noise-only twins separately.

```sh
python3 tools/quack-room-eval.py --probe "$probe" --esc "$esc" --fixtures "$fixtures" --level -24 --require-silero
python3 tools/quack-room-eval.py --probe "$probe" --esc "$esc" --fixtures "$fixtures" --mix-snr 5 --require-silero
uv run --script tools/quack-room-eval.py --probe "$probe" --fleurs "$wake_cache/data" --require-silero
```

The duplex scorecard interrupts a reply at every echo phase, in a quiet room and over kitchen noise. It times each one from the first interrupting frame and lists the phases where the person was talked over. It starts after the 650 ms in which the appliance ignores everyone. The `closed_loop_interruptions_at_echo_cancellation_boundaries` and `closed_loop_near_speech_still_interrupts_over_continuous_kitchen_noise` tests cover the rest of the exchange. Distinguish interruption candidates, local follow-up admission, wake scores, actual wake dispatches and addressed replies.

### Household validation

`voice_reference` in [the baseline](../../../eval/baseline.json) describes the build the family runs: its commit, the best and worst interruptions over repeated runs, and the tests it still fails. The [promotion policy](../../../tools/quack-promotion-eval.py) reads the diff from that commit and decides what a change must prove.

| The change touches | A canary needs |
|---|---|
| No voice code | Nothing more. Known failures stay listed as `known`. |
| Voice code a paired run cannot execute | A declared complaint whose known failure now passes, or `maintenance` |
| Voice code a paired run executes | The same, plus paired runs on every selected model with no lost case, slowdown or new unrequested action. A paired gain also proves the complaint |

For a Grok-only canary, add `--skip-openai` to `quack-eval.py --gate household` or `--gate release`. It is shorthand for `--voice-model grok-voice-latest`. Use one selector. The gate still checks every Grok pair, lists OpenAI as unmeasured and requires separate canary opt-in.

`release` (`"status": "pass"`) means finished: every agreed `DONE` target on both corpora, zero unmeasured models (`unmeasured_models == []`), and zero known shortfalls left. When hard checks and canary non-regression pass (`canary.blockers == []`) while `DONE` targets remain unmet or any model is unmeasured, the scorecard and receipt emit `"status": "canary-degraded"` (`done_met: false`) — never `"pass"`. Bare `--gate release` fails closed (`rc=1`) on `"canary-degraded"`; pass `--allow-canary` or `--voice-target maintenance` for explicitly-flagged canary deployment (`rc=0` while receipt still stamps `"canary-degraded"`). The deployer gives a canary only to a display that accepts one and runs the build it was compared with.

1. Run `python3 tools/quack-eval.py --gate soak --unit "$unit" --since 6h --json`. Only counters leave the unit. Corrections, repeated requests and half-done requests are leads to reproduce, not verdicts. Missing coverage cannot clear the window.
2. Reproduce each field symptom and a working neighbor. Run `python3 tools/quack-eval.py --gate household --json` for appliance playback, interruptions and the current verdict. List a new failing test under `known_failures` only if it fails on every run of the household's voice code, and set `proofs_at` to the commit that holds it. The fix must leave that test and its helpers unchanged.
3. Prepare a fresh [family corpus](../../../eval/dialogue-household.json) once. The local recognizer checks both the input fixtures and the rendered responses. Keep the same corpus and current grader for both builds.

```sh
python3 tools/quack-dialogue-eval.py --family --prepare --fixtures "$family"
python3 tools/quack-dialogue-eval.py --family --audit-inputs --fixtures "$family" --asr-dir "$whisper" --json > "$family/input-audit.json"
```

4. Declare the target first: `slow`, `misheard`, `unannounced`, `compound`, `clunky`, `wording`, `wrong` or `maintenance`. Only during an authorized provider benchmark, alternate reference and candidate for at least five full trials per model (both `quack-dialogue-eval.py` and `quack-lab-eval.py` serialize under per-model `flock` so tests hold at most one live conversation alongside Kitchen). The comparator rejects runs that did not take turns or used an unoptimized (`debug`) client. Use a fresh evidence directory. Keep every run, including failures. Save the `--release` candidate client at `$evidence/quackctl`. Build the `--release` reference from a commit whose voice code matches `voice_reference` and whose `voice_replay` matches the candidate's. Set `$ctl` to the matching binary for each `$side` (`reference` or `candidate`). If a single flaky case looks lost in 5 trials, settle it with 10 alternating single-scene runs per side under `$evidence/$model/$side/retry/` (confirmed lost only at `>= 3/10` worse). The following runs one trial. A finished build also needs the default corpus: repeat without `--family`.

```sh
mkdir -p "$evidence/$model/$side"
python3 tools/quack-dialogue-eval.py --family --live --voice-target "$complaint" --model "$model" --quackctl "$ctl" --state-dir "$state" --fixtures "$family" --asr-dir "$whisper" --json > "$evidence/$model/$side/$trial.json"
```

5. Commit, then run `python3 tools/quack-eval.py --gate release --voice-target "$complaint" --voice-evidence "$evidence" --json` offline (add `--allow-canary` when deploying a non-`maintenance` improvement canary before full `DONE` is reached). Later commits that leave the replayed code alone keep the evidence valid.
6. Check the same soak gate after deployment. Any new symptom becomes a failing replay before another change. Once the family keeps the canary, move the whole `voice_reference` to it in one commit.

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
