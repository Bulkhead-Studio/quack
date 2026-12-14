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

## 2. Turn Traces, Wake Telemetry & Health Scorecards (`quackctl`)

Inspect persisted `TurnTrace` (`voice-traces.jsonl`, including zero-PII `barge_in_vad` post-AEC window metrics), wake telemetry (`wake_detected`, `wake_feedback`), API usage, and `device.diagnostics`:

```sh
quackctl traces --state-dir /var/lib/quack --last 20 --json
quackctl health --state-dir /var/lib/quack --since 24h --json --strict --export-failures /tmp/quack-failures
quackctl tool device.diagnostics '{}' --principal maintainer
```

On a remote device, run `/opt/quack/quackctl traces --state-dir /var/lib/quack --last 20 --json` or `quackctl health --since 24h --json` over SSH.

## 3. Unified `0 dB` Eval Pyramid

Always run the relevant scoped scorecard before and after fixes:

```sh
python3 tools/quack-eval.py --scope <os|voice|spatial|media|ui|all> --json
uv run --script tools/quack-wake-bench.py --neg-hours 1.6 --auto-compile --json
python3 tools/quack-voice-bakeoff.py --score-dir <dir> --json
python3 tools/quack-voice-bakeoff.py --calibrate-judge <gold.json> --json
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
