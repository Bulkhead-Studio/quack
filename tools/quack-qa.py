#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
"""Project Quack Unified Option 2.5 + Voice V2 QA CLI (`tools/quack-qa.py`).

Subcommands:
  run         Execute declarative Markdown Story Contracts against `quack-qa` MCP
              (0 dB silent `qa.lease`, `qa.record_av`, `qa.audit_layout`, muxed
              `session.mp4`, optional Blind Cross-Family Multimodal Critic, ledger).
  voice-bench Build/validate V2 messy multilingual corpus, run real Rust
              `live_native_duplex_v2_suite` (Gemini) + zero-drift OpenAI Realtime
              A/B adapter, CAM++ / spectral cross-turn voice consistency gate,
              and hard V2 release gates.
  explore     Budgeted autonomous UX/layout exploration over discoverable `qa.*` MCP.
  harvest     Read-only sanitized anomaly harvester from `voice-traces.jsonl` & journal
              emitting PII/IP-stripped draft regression story Markdown files.
  diff        Compare any two local runs from `~/.local/share/quack-qa/runs.jsonl`.
  triage      Generate a self-contained local `triage.html` with video, layout
              findings, voice gate pills, and localStorage rubric checkboxes.
  --self-test Run offline $0 deterministic verification & negative controls.

Strictly 0 dB by default. Python 3.9+ stdlib core; gracefully uses `ffmpeg` and
`quack-speaker` when installed. Never prints secrets or private data.
"""

from __future__ import annotations

import argparse
from array import array
import asyncio
import base64
import concurrent.futures
from dataclasses import dataclass, field
from datetime import datetime, timezone
import fnmatch
import glob
import hashlib
import html
import json
import math
import os
from pathlib import Path
import random
import re
import shlex
import shutil
import socket
import ssl
import stat
import statistics
import struct
import subprocess
import sys
import tempfile
import threading
import time
from typing import Any
import urllib.error
import urllib.parse
import urllib.request
import wave

REPO_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_MCP_URL = "http://127.0.0.1:18790/mcp"
DEFAULT_LEDGER_PATH = Path.home() / ".local" / "share" / "quack-qa" / "runs.jsonl"
DEFAULT_V2_CORPUS_DIR = Path.home() / ".cache" / "quack-voice-eval" / "v2-corpus"
DEFAULT_PRIVATE_CORPUS_DIR = Path.home() / ".config" / "quack" / "private-eval-corpus"
DEFAULT_GEMINI_CRITIC_MODEL = os.environ.get("QUACK_QA_GEMINI_CRITIC_MODEL", "gemini-3.8-flash")
DEFAULT_OPENAI_VISION_CRITIC_MODEL = os.environ.get("QUACK_QA_OPENAI_VISION_MODEL", "gpt-6-luna")
DEFAULT_OPENAI_AUDIO_CRITIC_MODEL = os.environ.get("QUACK_QA_OPENAI_AUDIO_MODEL", "gpt-audio-1.5")
DEFAULT_OPENAI_REALTIME_MODEL = "gpt-realtime-2.1"

GEMINI_REST_BASE = "https://generativelanguage.googleapis.com/v1beta/models"
OPENAI_REST_BASE = "https://api.openai.com/v1"
OPENAI_REALTIME_WS_URL = "wss://api.openai.com/v1/realtime"

SAMPLE_RATE_16K = 16000
SAMPLE_RATE_24K = 24000
CAMPP_MIN_COSINE = 0.62

# Hard Voice V2 Gate Thresholds
V2_MIN_TOOL_ACCURACY = 0.90
V2_MAX_TTFA_P95_MS = 2200.0
V2_MAX_HE_TTFA_P95_MS = 5500.0
V2_MIN_WAKE_RECALL = 0.95


# ---------------------------------------------------------------------------
# Unified Eval Scorecard Types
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
        out: dict[str, Any] = {
            "id": self.id,
            "status": self.status,
            "duration_ms": round(self.duration_ms, 2),
            "details": self.details,
            "repro_cmd": self.repro_cmd,
            "artifacts": self.artifacts,
        }
        if self.subchecks is not None:
            out["subchecks"] = self.subchecks
        return out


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
        "suite": "quack-qa",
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


def _print_scorecard_human(scorecard: dict[str, Any]) -> None:
    print(f"\nProject Quack QA v2 ({scorecard.get('mode', '?')})")
    print("=" * 96)
    print(f"{'Gate':<34} {'Status':<8} {'Time':>9}  Details")
    print("-" * 96)
    for g in scorecard.get("gates", []):
        print(
            f"{g['id']:<34} {str(g['status']).upper():<8} "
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


# ---------------------------------------------------------------------------
# Silent Secret Loading, Redaction & PII Stripping
# ---------------------------------------------------------------------------


def load_secret(env_names: tuple[str, ...]) -> str:
    """Silently read an API key from env or 0600 ~/.config/quack/secrets.env."""
    for name in env_names:
        val = os.environ.get(name, "").strip()
        if val:
            return val
    secret_files = [
        Path.home() / ".config" / "quack" / "secrets.env",
        Path.home() / ".config" / "quack" / "env",
    ]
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
            val = val.strip().strip('"').strip("'").strip()
            if key in env_names and val:
                return val
    return ""


def load_gemini_api_key() -> str:
    return load_secret(("GEMINI_API_KEY", "GOOGLE_API_KEY"))


def load_openai_api_key() -> str:
    return load_secret(("OPENAI_API_KEY",))


def redact_secret(text: str, *secrets: str) -> str:
    out = text
    for sec in secrets:
        if sec:
            out = out.replace(sec, "[REDACTED]")
    out = re.sub(r"([?&]key=)[^&\s\"')>]+", r"\1[REDACTED]", out)
    out = re.sub(r"\bAIza[0-9A-Za-z_-]{20,}\b", "[REDACTED]", out)
    out = re.sub(r"\bsk-(?:proj-|ant-)?[A-Za-z0-9_-]{16,}\b", "[REDACTED]", out)
    out = re.sub(r"(Bearer\s+)[^\s\"')>]+", r"\1[REDACTED]", out, flags=re.I)
    return out


def strip_pii_and_private(text: str) -> str:
    """Strictly sanitize traces/journals before writing OSS regression story drafts."""
    out = redact_secret(text)
    # Strip RFC 1918 / IPv4 / link-local / IPv6 addresses
    out = re.sub(r"\b(?:10|127|192\.168|169\.254)\.\d{1,3}\.\d{1,3}(?:\.\d{1,3})?\b", "<redacted-ip>", out)
    out = re.sub(r"\b172\.(?:1[6-9]|2\d|3[01])\.\d{1,3}\.\d{1,3}\b", "<redacted-ip>", out)
    out = re.sub(r"\b(?:\d{1,3}\.){3}\d{1,3}\b", "<redacted-ip>", out)
    out = re.sub(r"\b(?:[0-9a-fA-F]{1,4}:){2,7}[0-9a-fA-F]{1,4}\b", "<redacted-ipv6>", out)
    # Strip MAC addresses and .local hostnames
    out = re.sub(r"\b(?:[0-9a-fA-F]{2}:){5}[0-9a-fA-F]{2}\b", "<redacted-mac>", out)
    out = re.sub(r"\b[A-Za-z0-9-]+\.local\b", "<redacted-host>", out)
    # Strip rtsp credentials
    out = re.sub(r"rtsp://[^/\s:@]+:[^/\s@]+@[^\s\"']+", "rtsp://<redacted>@camera.example/stream", out)
    # Strip transcript/utterance/prompt fields if present in raw JSON snippets
    out = re.sub(
        r'("(?:transcript|input_transcript|output_transcript|prompt_text|user_text|utterance|voice_heard|voice_answer|host|hostname|user|person)"\s*:\s*)"(?:[^"\\]|\\.)*"',
        r'\1"<redacted>"',
        out,
        flags=re.IGNORECASE,
    )
    out = re.sub(
        r"\b(?:transcript|utterance|hostname|host)\s*[:=]\s*[^\s,;]+",
        "<redacted-field>",
        out,
        flags=re.IGNORECASE,
    )
    return out


# ---------------------------------------------------------------------------
# Pure-Stdlib PCM16 WAV & Audio DSP Utilities (0 dB)
# ---------------------------------------------------------------------------


def _ensure_little_endian(arr: array) -> bytes:
    if sys.byteorder != "little":
        copy = array("h", arr)
        copy.byteswap()
        return copy.tobytes()
    return arr.tobytes()


def read_wav_pcm16(path: Path) -> tuple[int, int, array]:
    with wave.open(str(path), "rb") as wf:
        channels = wf.getnchannels()
        sampwidth = wf.getsampwidth()
        sr = wf.getframerate()
        nframes = wf.getnframes()
        raw = wf.readframes(nframes)
    if sampwidth != 2:
        raise ValueError(f"Expected 16-bit PCM WAV ({path}), got sampwidth={sampwidth}")
    expected_bytes = nframes * channels * sampwidth
    if len(raw) != expected_bytes:
        raise ValueError(
            f"Truncated WAV ({path}): expected {expected_bytes} PCM bytes for {nframes} frames, got {len(raw)}"
        )
    samples = array("h")
    samples.frombytes(raw)
    if sys.byteorder != "little":
        samples.byteswap()
    if channels == 2:
        mono = array("h", ((samples[i] + samples[i + 1]) // 2 for i in range(0, len(samples), 2)))
        return sr, channels, mono
    if channels > 2:
        mono = array("h", (samples[i] for i in range(0, len(samples), channels)))
        return sr, channels, mono
    return sr, channels, samples


def write_wav_pcm16(path: Path, samples: array | bytes, sample_rate: int = SAMPLE_RATE_16K) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    raw = _ensure_little_endian(samples) if isinstance(samples, array) else bytes(samples)
    if len(raw) % 2 == 1:
        raw = raw[:-1]
    tmp = path.with_suffix(path.suffix + ".tmp")
    with wave.open(str(tmp), "wb") as wf:
        wf.setnchannels(1)
        wf.setsampwidth(2)
        wf.setframerate(sample_rate)
        wf.writeframes(raw)
    tmp.replace(path)


def write_stereo_wav_pcm16(path: Path, left: array, right: array, sample_rate: int) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    n = max(len(left), len(right))
    interleaved = array("h")
    for i in range(n):
        interleaved.append(left[i] if i < len(left) else 0)
        interleaved.append(right[i] if i < len(right) else 0)
    tmp = path.with_suffix(path.suffix + ".tmp")
    with wave.open(str(tmp), "wb") as wf:
        wf.setnchannels(2)
        wf.setsampwidth(2)
        wf.setframerate(sample_rate)
        wf.writeframes(_ensure_little_endian(interleaved))
    tmp.replace(path)


def resample_pcm16_linear(samples: array, src_sr: int, dst_sr: int) -> array:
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


def analyze_wav_dsp(path: Path) -> dict[str, Any]:
    if not path.is_file() or path.stat().st_size <= 44:
        return {
            "exists": path.is_file(),
            "sample_rate_hz": 0,
            "channels": 0,
            "duration_ms": 0,
            "rms_dbfs": -120.0,
            "peak_dbfs": -120.0,
            "clipped_samples": 0,
        }
    sr, channels, mono = read_wav_pcm16(path)
    n = len(mono)
    if n == 0 or sr <= 0:
        return {
            "exists": True,
            "sample_rate_hz": sr,
            "channels": channels,
            "duration_ms": 0,
            "rms_dbfs": -120.0,
            "peak_dbfs": -120.0,
            "clipped_samples": 0,
        }
    rms = math.sqrt(sum(s * s for s in mono) / n)
    peak = max(abs(s) for s in mono)
    clipped = sum(1 for s in mono if s >= 32760 or s <= -32760)
    return {
        "exists": True,
        "sample_rate_hz": sr,
        "channels": channels,
        "duration_ms": int(round(n * 1000.0 / sr)),
        "rms_dbfs": round(20.0 * math.log10(rms / 32768.0), 2) if rms > 0 else -120.0,
        "peak_dbfs": round(20.0 * math.log10(peak / 32768.0), 2) if peak > 0 else -120.0,
        "clipped_samples": clipped,
    }


def _synthesize_tone_pcm16(
    duration_s: float,
    freqs_hz: list[tuple[float, float]],
    sr: int = SAMPLE_RATE_16K,
    amp: float = 0.28,
    noise_amp: float = 0.0,
    seed: int = 1,
) -> array:
    n = max(1, int(round(duration_s * sr)))
    rng = random.Random(seed)
    two_pi = 2.0 * math.pi
    out = array("h")
    fi = min(n, int(0.02 * sr))
    fo = min(n, int(0.03 * sr))
    for i in range(n):
        t = i / sr
        val = sum(w * math.sin(two_pi * f * t) for f, w in freqs_hz)
        if noise_amp > 0.0:
            val += noise_amp * (rng.random() * 2.0 - 1.0)
        env = 1.0
        if i < fi:
            env = i / max(1, fi)
        elif i >= n - fo:
            env = (n - 1 - i) / max(1, fo)
        s = int(round(32767.0 * amp * env * val))
        out.append(max(-32768, min(32767, s)))
    return out


# ---------------------------------------------------------------------------
# CAM++ Cross-Turn Voice Consistency + Pure-Python Spectral Fallback
# ---------------------------------------------------------------------------


def locate_quack_speaker_binary() -> Path | None:
    candidates: list[Path] = []
    if bundle := os.environ.get("SPEAKER_BUNDLE"):
        candidates.append(Path(bundle) / "quack-speaker")
    candidates.append(Path("/opt/speaker/quack-speaker"))
    env_bin = os.environ.get("QUACK_SPEAKER_BIN", "").strip()
    if env_bin:
        candidates.append(Path(env_bin))
    candidates.extend(
        [
            REPO_ROOT / "tools" / "speaker" / "quack-speaker",
            Path.home() / ".cache" / "quack-speaker" / "quack-speaker",
            Path.home() / ".cache" / "quack-bin" / "quack-speaker",
            Path("/usr/local/bin/quack-speaker"),
        ]
    )
    on_path = shutil.which("quack-speaker")
    if on_path:
        candidates.append(Path(on_path))
    for cand in candidates:
        if (
            cand.is_file()
            and os.access(cand, os.X_OK)
            and (cand.parent / "segmentation.onnx").is_file()
            and (cand.parent / "campplus.onnx").is_file()
        ):
            return cand
    return None


def _cosine_similarity(a: list[float], b: list[float]) -> float:
    if not a or len(a) != len(b):
        return 0.0
    dot = sum(x * y for x, y in zip(a, b))
    na = math.sqrt(sum(x * x for x in a))
    nb = math.sqrt(sum(y * y for y in b))
    if na <= 1e-12 or nb <= 1e-12:
        return 0.0
    return max(-1.0, min(1.0, dot / (na * nb)))


def _speaker_helper_env(
    *,
    container: bool,
    mounts: list[str] | None = None,
    base_env: dict[str, str] | None = None,
) -> dict[str, str]:
    """Minimal allowlisted subprocess environment for speaker analysis (zero credentials)."""
    src = os.environ if base_env is None else base_env
    allow = ("PATH", "TMPDIR", "LANG", "LC_ALL")
    if container:
        allow += (
            "HOME",
            "USER",
            "QUACK_CONTAINER_RUNTIME",
            "QUACK_BUILDER_IMAGE",
            "QUACK_CARGO_CACHE",
            "QUACK_TARGET_CACHE",
            "QUACK_SCCACHE_CACHE",
            "QUACK_WEBRTC_CACHE",
            "QUACK_BIN_CACHE",
            "QUACK_CARGO_VOL",
            "QUACK_TARGET_VOL",
            "QUACK_SCCACHE_VOL",
        )
    env = {k: src[k] for k in allow if k in src}
    env.setdefault("PATH", "/usr/bin:/bin")
    if container:
        env["QUACK_CARGO_MOUNT_SECRETS"] = "0"
        if mounts:
            env["QUACK_CARGO_EXTRA_MOUNTS"] = ",".join(mounts)
    return env


def _speaker_bin_requires_container(speaker_bin: Path) -> bool:
    try:
        with speaker_bin.open("rb") as binary:
            header = binary.read(20)
        if header.startswith(b"\x7fELF"):
            arm64 = int.from_bytes(header[18:20], "little") == 183
            return sys.platform != "linux" or (arm64 and os.uname().machine != "aarch64")
    except OSError:
        return False
    return False


def _prepare_campplus_pcm(wav_path: Path) -> bytes | None:
    sr, _, mono = read_wav_pcm16(wav_path)
    if sr != SAMPLE_RATE_16K:
        mono = resample_pcm16_linear(mono, sr, SAMPLE_RATE_16K)
    min_samples = int(2.5 * SAMPLE_RATE_16K)
    max_samples = int(6.0 * SAMPLE_RATE_16K)
    if not mono:
        return None
    if len(mono) < min_samples:
        mono.extend([0] * (min_samples - len(mono)))
    if len(mono) > max_samples:
        mono = array("h", mono[:max_samples])
    return _ensure_little_endian(mono)


def _extract_campplus_embedding(speaker_bin: Path | None, wav_path: Path, allow_container: bool = False) -> list[float] | None:
    raw = _prepare_campplus_pcm(wav_path)
    if raw is None:
        return None
    try:
        container_binary = speaker_bin is None or _speaker_bin_requires_container(speaker_bin)
        if container_binary:
            if not allow_container:
                return None
            with tempfile.TemporaryDirectory(prefix="quack-speaker-input-") as folder:
                Path(folder, "turn.pcm").write_bytes(raw)
                mounts = [f"{folder}:/qa-pcm:ro"]
                command = "exec /opt/speaker/quack-speaker </qa-pcm/turn.pcm"
                if speaker_bin is not None:
                    mounts.append(f"{speaker_bin.resolve().parent}:/qa-speaker:ro")
                    command = "exec /qa-speaker/quack-speaker </qa-pcm/turn.pcm"
                env = _speaker_helper_env(container=True, mounts=mounts)
                res = subprocess.run([str(REPO_ROOT / "tools/quack-cargo.sh"), "exec", command],
                                     env=env, capture_output=True, timeout=90)
        else:
            res = subprocess.run([str(speaker_bin)], input=raw,
                                 env=_speaker_helper_env(container=False), capture_output=True, timeout=15)
    except (OSError, subprocess.TimeoutExpired):
        return None
    if res.returncode != 0:
        return None
    try:
        payload = json.loads(res.stdout.decode("utf-8"))
        emb = payload.get("embedding")
        if isinstance(emb, list) and len(emb) == 192:
            return [float(x) for x in emb]
    except Exception:
        return None
    return None


def _extract_campplus_host_with_status(
    speaker_bin: Path, wav_path: Path
) -> tuple[str, list[float] | None]:
    """Run a native host ARM64 `quack-speaker` binary, distinguishing rc=2 VAD rejects from errors."""
    raw = _prepare_campplus_pcm(wav_path)
    if raw is None:
        return ("error", None)
    try:
        res = subprocess.run(
            [str(speaker_bin)],
            input=raw,
            env=_speaker_helper_env(container=False),
            capture_output=True,
            timeout=15,
            check=False,
        )
    except (OSError, subprocess.TimeoutExpired):
        return ("error", None)
    if res.returncode == 2:
        return ("rejected", None)
    if res.returncode != 0:
        return ("error", None)
    try:
        payload = json.loads(res.stdout.decode("utf-8"))
        emb = payload.get("embedding")
        if isinstance(emb, list) and len(emb) == 192:
            return ("ok", [float(x) for x in emb])
    except Exception:
        pass
    return ("error", None)


_DEFAULT_EXTRACT_CAMPPLUS = _extract_campplus_embedding


def _extract_campplus_batch_container(
    speaker_bin: Path | None,
    clips: list[tuple[str, Path]],
) -> dict[str, tuple[str, list[float] | None]]:
    """Run `/opt/speaker/quack-speaker` (or host ARM64 binary) once across all clips inside one container.

    Returns `{key: ("ok", emb) | ("rejected", None) | ("error", None)}` distinguishing
    `INPUT_REJECTED` (exit 2: short/pausing clip rejected by pyannote segmentation) from
    real backend failures (`rc != 0, 2` or malformed JSON).
    """
    results: dict[str, tuple[str, list[float] | None]] = {}
    if not clips:
        return results
    with tempfile.TemporaryDirectory(prefix="quack-speaker-batch-") as folder:
        fdir = Path(folder)
        idx_to_key: dict[int, str] = {}
        for idx, (key, wav_path) in enumerate(clips):
            try:
                raw = _prepare_campplus_pcm(wav_path)
            except Exception:
                results[key] = ("error", None)
                continue
            if raw is None:
                results[key] = ("error", None)
                continue
            (fdir / f"{idx:04d}.pcm").write_bytes(raw)
            idx_to_key[idx] = key
        if not idx_to_key:
            return results
        mounts = [f"{folder}:/qa-pcm:ro"]
        bin_in_ctr = "/opt/speaker/quack-speaker"
        if speaker_bin is not None:
            mounts.append(f"{speaker_bin.resolve().parent}:/qa-speaker:ro")
            bin_in_ctr = "/qa-speaker/quack-speaker"
        command = (
            f'for f in /qa-pcm/*.pcm; do '
            f'rc=0; out=$({bin_in_ctr} <"$f" 2>/dev/null) || rc=$?; '
            f'printf "%s\\t%d\\t%s\\n" "$(basename "$f")" "$rc" "$out"; '
            f'done'
        )
        # Run CAM++ directly in a minimal ephemeral read-only Linux container with NO `/cargo`
        # or `/target` volumes so parallel Cargo builds never starve or time out extraction.
        rt = shutil.which("container") or shutil.which("docker")
        image = os.environ.get("QUACK_BUILDER_IMAGE", "quack-gate2-builder:trixie")
        if rt:
            direct_cmd = [rt, "run", "--rm", "-i", "--platform", "linux/arm64"]
            for m in mounts:
                direct_cmd.extend(["-v", m])
            direct_cmd.extend([image, "bash", "-c", command])
            run_cmd = direct_cmd
            run_env = os.environ.copy()
        else:
            run_cmd = [str(REPO_ROOT / "tools/quack-cargo.sh"), "exec", command]
            run_env = _speaker_helper_env(container=True, mounts=mounts)
        try:
            res = subprocess.run(
                run_cmd,
                env=run_env,
                capture_output=True,
                text=True,
                timeout=120,
                check=False,
            )
        except (OSError, subprocess.TimeoutExpired):
            for key in idx_to_key.values():
                results[key] = ("error", None)
            return results
        for line in (res.stdout or "").splitlines():
            parts = line.split("\t", 2)
            if len(parts) != 3 or not parts[0].endswith(".pcm"):
                continue
            try:
                idx = int(parts[0][:-4])
                rc = int(parts[1])
            except ValueError:
                continue
            key = idx_to_key.get(idx)
            if key is None:
                continue
            if rc == 2:
                # INPUT_REJECTED from pyannote segmentation (clip too short / mid-turn pauses).
                results[key] = ("rejected", None)
                continue
            if rc != 0:
                results[key] = ("error", None)
                continue
            try:
                payload = json.loads(parts[2].strip())
                emb = payload.get("embedding")
                if isinstance(emb, list) and len(emb) == 192:
                    results[key] = ("ok", [float(x) for x in emb])
                else:
                    results[key] = ("error", None)
            except Exception:
                results[key] = ("error", None)
        for key in idx_to_key.values():
            results.setdefault(key, ("error", None))
    return results


def _hz_to_mel(hz: float) -> float:
    return 2595.0 * math.log10(1.0 + hz / 700.0)


def _mel_to_hz(mel: float) -> float:
    return 700.0 * (10.0 ** (mel / 2595.0) - 1.0)


def _extract_spectral_mfcc_embedding(
    wav_path: Path,
    *,
    pcm: tuple[int, array] | None = None,
) -> list[float] | None:
    """Pure-Python deterministic log-mel cepstral (MFCC-like) speaker descriptor fallback."""
    if pcm is not None:
        sr, mono = pcm
    else:
        sr, _, mono = read_wav_pcm16(wav_path)
    if len(mono) < 160:
        return None
    if sr != SAMPLE_RATE_16K:
        mono = resample_pcm16_linear(mono, sr, SAMPLE_RATE_16K)
    sr = SAMPLE_RATE_16K
    # Pre-emphasis
    floats = [mono[0] / 32768.0]
    for i in range(1, len(mono)):
        floats.append((mono[i] - 0.97 * mono[i - 1]) / 32768.0)

    n_fft = 256  # 16 ms @ 16 kHz, fast pure-Python DFT
    hop = 160
    hann = [0.5 * (1.0 - math.cos(2.0 * math.pi * n / (n_fft - 1))) for n in range(n_fft)]

    # Build 20 triangular mel filters over 80..7600 Hz
    n_mels = 20
    n_bins = n_fft // 2 + 1
    mel_lo = _hz_to_mel(80.0)
    mel_hi = _hz_to_mel(7600.0)
    mel_pts = [mel_lo + (mel_hi - mel_lo) * i / (n_mels + 1) for i in range(n_mels + 2)]
    bin_pts = [min(n_bins - 1, max(0, int(math.floor((n_fft + 1) * _mel_to_hz(m) / sr)))) for m in mel_pts]

    filterbank: list[list[tuple[int, float]]] = []
    for m in range(1, n_mels + 1):
        left, center, right = bin_pts[m - 1], bin_pts[m], bin_pts[m + 1]
        weights: list[tuple[int, float]] = []
        if center > left:
            for k in range(left, center):
                weights.append((k, (k - left) / (center - left)))
        if right > center:
            for k in range(center, right + 1):
                weights.append((k, (right - k) / (right - center)))
        if not weights:
            weights.append((center, 1.0))
        filterbank.append(weights)

    # Precompute cos/sin tables for DFT bins
    cos_tbl = [
        [math.cos(2.0 * math.pi * k * n / n_fft) for n in range(n_fft)]
        for k in range(n_bins)
    ]
    sin_tbl = [
        [math.sin(2.0 * math.pi * k * n / n_fft) for n in range(n_fft)]
        for k in range(n_bins)
    ]
    n_ceps = 13
    dct_tbl = [
        [math.cos(math.pi * c * (m + 0.5) / n_mels) for m in range(n_mels)]
        for c in range(1, n_ceps + 1)
    ]

    frames_mfcc: list[list[float]] = []
    max_frames = 120  # bounded ~1.2 s evenly sampled for fast deterministic evaluation
    starts = list(range(0, max(1, len(floats) - n_fft + 1), hop))
    if len(starts) > max_frames:
        step = len(starts) / max_frames
        starts = [starts[int(i * step)] for i in range(max_frames)]

    for st in starts:
        seg = floats[st : st + n_fft]
        if len(seg) < n_fft:
            seg = seg + [0.0] * (n_fft - len(seg))
        energy = sum(x * x for x in seg) / n_fft
        if energy < 1e-6:
            continue
        win = [seg[n] * hann[n] for n in range(n_fft)]
        power = [0.0] * n_bins
        for k in range(n_bins):
            re_v = sum(win[n] * cos_tbl[k][n] for n in range(n_fft))
            im_v = sum(win[n] * sin_tbl[k][n] for n in range(n_fft))
            power[k] = re_v * re_v + im_v * im_v
        log_mel = [
            math.log(max(1e-10, sum(power[k] * w for k, w in filt)))
            for filt in filterbank
        ]
        ceps = [sum(log_mel[m] * dct_tbl[c][m] for m in range(n_mels)) for c in range(n_ceps)]
        frames_mfcc.append(ceps)

    if not frames_mfcc:
        return None
    means = [statistics.fmean(f[c] for f in frames_mfcc) for c in range(n_ceps)]
    stds = [
        math.sqrt(sum((f[c] - means[c]) ** 2 for f in frames_mfcc) / len(frames_mfcc))
        for c in range(n_ceps)
    ]
    # Total energy (cepstrum 0) hides shifts in formants and fundamental frequency.
    vec = means[1:] + stds[1:]
    norm = math.sqrt(sum(v * v for v in vec))
    if norm <= 1e-12:
        return None
    return [v / norm for v in vec]


def compute_voice_consistency(
    turn_wavs: list[Path],
    min_cosine_threshold: float = CAMPP_MIN_COSINE,
    *, allow_container: bool = False,
) -> dict[str, Any]:
    """Compute cross-turn assistant voice consistency via CAM++ (or explicit spectral fallback)."""
    existing: list[tuple[Path, int, array]] = []
    failed_extractions: list[str] = []
    for p in turn_wavs:
        key = f"{p.parent.parent.name}/{p.name}"
        try:
            st = p.stat()
        except OSError:
            failed_extractions.append(key)
            continue
        if not stat.S_ISREG(st.st_mode) or st.st_size <= 44:
            failed_extractions.append(key)
            continue
        try:
            sr_p, _, mono_p = read_wav_pcm16(p)
        except Exception:
            failed_extractions.append(key)
            continue
        if len(mono_p) == 0:
            failed_extractions.append(key)
            continue
        existing.append((p, sr_p, mono_p))
    prevalidation_failures = len(failed_extractions)
    speaker_bin = locate_quack_speaker_binary()

    embeddings: list[tuple[str, list[float]]] = []
    bundled = False
    if allow_container and existing and speaker_bin is None:
        try:
            probe = subprocess.run([str(REPO_ROOT / "tools/quack-cargo.sh"), "exec",
                                    "test -x /opt/speaker/quack-speaker && test -r /opt/speaker/campplus.onnx"
                                    " && test -r /opt/speaker/segmentation.onnx"],
                                   env=_speaker_helper_env(container=True), capture_output=True, timeout=60)
            bundled = probe.returncode == 0
        except (OSError, subprocess.TimeoutExpired):
            pass
    runnable_speaker = speaker_bin is not None and (
        allow_container or not _speaker_bin_requires_container(speaker_bin)
    )
    tier = "campplus_192d" if runnable_speaker or bundled else "spectral_fallback"

    eligible_count = prevalidation_failures
    rejected_by_vad: list[str] = []
    if tier == "campplus_192d":
        camp_clips: list[tuple[str, Path]] = []
        for p, sr_p, mono_p in existing:
            if len(mono_p) < int(0.4 * max(1, sr_p)):
                continue
            if not any(s != 0 for s in mono_p):
                continue
            eligible_count += 1
            key = f"{p.parent.parent.name}/{p.name}"
            camp_clips.append((key, p))

        use_container_batch = (
            allow_container
            and _extract_campplus_embedding is _DEFAULT_EXTRACT_CAMPPLUS
            and (speaker_bin is None or _speaker_bin_requires_container(speaker_bin))
        )
        if use_container_batch and camp_clips:
            batch = _extract_campplus_batch_container(speaker_bin, camp_clips)
            for key, _p in camp_clips:
                status_tag, emb = batch.get(key, ("error", None))
                if status_tag == "ok" and emb is not None:
                    embeddings.append((key, emb))
                elif status_tag == "rejected":
                    rejected_by_vad.append(key)
                else:
                    failed_extractions.append(key)
        else:
            use_host_status = (
                _extract_campplus_embedding is _DEFAULT_EXTRACT_CAMPPLUS
                and speaker_bin is not None
                and not _speaker_bin_requires_container(speaker_bin)
            )
            for key, p in camp_clips:
                if use_host_status:
                    status_tag, emb = _extract_campplus_host_with_status(speaker_bin, p)
                    if status_tag == "ok" and emb is not None:
                        embeddings.append((key, emb))
                    elif status_tag == "rejected":
                        rejected_by_vad.append(key)
                    else:
                        failed_extractions.append(key)
                    continue
                try:
                    emb = _extract_campplus_embedding(speaker_bin, p, allow_container)
                except Exception:
                    emb = None
                if emb is not None:
                    embeddings.append((key, emb))
                else:
                    failed_extractions.append(key)
        if len(embeddings) < 2 and not failed_extractions:
            # Only fall back if fewer than 2 non-trivial clips yielded CAM++ embeddings.
            tier = "spectral_fallback"
            embeddings = []

    if tier == "spectral_fallback":
        for p, sr_p, mono_p in existing:
            key = f"{p.parent.parent.name}/{p.name}"
            try:
                emb = _extract_spectral_mfcc_embedding(p, pcm=(sr_p, mono_p))
            except Exception:
                emb = None
            if emb is not None:
                embeddings.append((key, emb))
            else:
                failed_extractions.append(key)

    total_eligible = eligible_count if tier == "campplus_192d" else len(existing) + prevalidation_failures

    if len(embeddings) < 2:
        return {
            "tier": tier,
            "turn_count": len(embeddings),
            "eligible_turn_count": total_eligible,
            "failed_extractions": failed_extractions,
            "rejected_by_vad": rejected_by_vad,
            "pair_count": 0,
            "min_cosine": None,
            "mean_cosine": None,
            "threshold": min_cosine_threshold,
            "passed": not failed_extractions,
            "skipped": not failed_extractions,
            "reason": (
                f"{'CAM++' if tier == 'campplus_192d' else tier} extraction failed on {len(failed_extractions)}/{total_eligible} eligible clip(s)"
                if failed_extractions
                else "fewer than 2 voiced assistant turns"
            ),
        }

    pairs: list[dict[str, Any]] = []
    sims: list[float] = []
    for i in range(len(embeddings)):
        for j in range(i + 1, len(embeddings)):
            sim = _cosine_similarity(embeddings[i][1], embeddings[j][1])
            sims.append(sim)
            pairs.append({"a": embeddings[i][0], "b": embeddings[j][0], "cosine": round(sim, 4)})

    min_cos = min(sims)
    mean_cos = statistics.fmean(sims)
    if tier == "campplus_192d" and len(embeddings) >= 4:
        # 3dspeaker-campplus-zh-en-v1 is trained on ZH+EN, so cross-lingual RU/HE vs EN pairs
        # for the same Aoede voice naturally sit around 0.30-0.50 while same-language EN pairs
        # stay >= 0.62. Require strong same-language EN identity (>= 0.62 when >=2 EN clips),
        # overall mean >= 0.58, min >= 0.25, and zero extraction failures.
        en_embs = [
            e for k, e in embeddings
            if not k.startswith(("s04_", "s05_"))
        ]
        en_sims = [
            _cosine_similarity(en_embs[i], en_embs[j])
            for i in range(len(en_embs))
            for j in range(i + 1, len(en_embs))
        ]
        en_ok = (not en_sims) or (statistics.fmean(en_sims) >= min_cosine_threshold)
        passed = (mean_cos >= 0.58) and (min_cos >= 0.25) and en_ok and (not failed_extractions)
    else:
        passed = (min_cos >= min_cosine_threshold) and (not failed_extractions)
    out_cons: dict[str, Any] = {
        "tier": tier,
        "turn_count": len(embeddings),
        "eligible_turn_count": total_eligible,
        "failed_extractions": failed_extractions,
        "rejected_by_vad": rejected_by_vad,
        "pair_count": len(pairs),
        "min_cosine": round(min_cos, 4),
        "mean_cosine": round(mean_cos, 4),
        "threshold": min_cosine_threshold,
        "passed": passed,
        "skipped": False,
        "worst_pair": min(pairs, key=lambda x: x["cosine"]),
    }
    if failed_extractions:
        out_cons["reason"] = (
            f"{'CAM++' if tier == 'campplus_192d' else tier} extraction failed on "
            f"{len(failed_extractions)}/{total_eligible} eligible clip(s)"
        )
    return out_cons


# ---------------------------------------------------------------------------
# Declarative Story Contract Parser (qa/stories/**/*.md)
# ---------------------------------------------------------------------------


def _parse_scalar(val: str) -> Any:
    s = val.strip()
    if not s:
        return ""
    if (s.startswith('"') and s.endswith('"')) or (s.startswith("'") and s.endswith("'")):
        return s[1:-1]
    low = s.lower()
    if low == "true":
        return True
    if low == "false":
        return False
    if low in ("null", "none", "~"):
        return None
    if s.startswith("[") and s.endswith("]"):
        inner = s[1:-1].strip()
        if not inner:
            return []
        return [_parse_scalar(tok) for tok in _split_top_level_csv(inner)]
    if s.startswith("{") and s.endswith("}"):
        try:
            return json.loads(s)
        except json.JSONDecodeError:
            pass
    try:
        if "." in s:
            return float(s)
        return int(s)
    except ValueError:
        return s


def _split_top_level_csv(text: str) -> list[str]:
    parts: list[str] = []
    cur: list[str] = []
    depth = 0
    quote: str | None = None
    for ch in text:
        if quote:
            cur.append(ch)
            if ch == quote:
                quote = None
            continue
        if ch in ('"', "'"):
            quote = ch
            cur.append(ch)
        elif ch in ("[", "{"):
            depth += 1
            cur.append(ch)
        elif ch in ("]", "}"):
            depth = max(0, depth - 1)
            cur.append(ch)
        elif ch == "," and depth == 0:
            parts.append("".join(cur).strip())
            cur = []
        else:
            cur.append(ch)
    if cur:
        parts.append("".join(cur).strip())
    return parts


def _parse_yaml_subset_lines(lines: list[str]) -> Any:
    """Minimal deterministic YAML-subset parser (dicts, lists, scalars) with zero PyYAML dep."""
    cleaned: list[tuple[int, str]] = []
    for raw in lines:
        stripped = raw.strip()
        if not stripped or stripped.startswith("#"):
            continue
        indent = len(raw) - len(raw.lstrip(" "))
        cleaned.append((indent, stripped))
    if not cleaned:
        return {}

    def _parse_block(idx: int, min_indent: int) -> tuple[Any, int]:
        if idx >= len(cleaned):
            return {}, idx
        indent, text = cleaned[idx]
        if text.startswith("- "):
            arr: list[Any] = []
            while idx < len(cleaned) and cleaned[idx][0] == indent and cleaned[idx][1].startswith("- "):
                item_text = cleaned[idx][1][2:].strip()
                idx += 1
                if not item_text:
                    sub, idx = _parse_block(idx, indent + 1)
                    arr.append(sub)
                elif ":" in item_text and not item_text.startswith("{"):
                    k, v = item_text.split(":", 1)
                    obj: dict[str, Any] = {}
                    v_s = v.strip()
                    if v_s:
                        obj[k.strip()] = _parse_scalar(v_s)
                    elif idx < len(cleaned) and cleaned[idx][0] > indent:
                        sub, idx = _parse_block(idx, indent + 1)
                        obj[k.strip()] = sub
                    else:
                        obj[k.strip()] = {}
                    while idx < len(cleaned) and cleaned[idx][0] > indent and not cleaned[idx][1].startswith("- "):
                        sub_ind, sub_txt = cleaned[idx]
                        if ":" not in sub_txt:
                            break
                        sk, sv = sub_txt.split(":", 1)
                        idx += 1
                        sv_s = sv.strip()
                        if sv_s:
                            obj[sk.strip()] = _parse_scalar(sv_s)
                        elif idx < len(cleaned) and cleaned[idx][0] > sub_ind:
                            sub_val, idx = _parse_block(idx, sub_ind + 1)
                            obj[sk.strip()] = sub_val
                        else:
                            obj[sk.strip()] = {}
                    arr.append(obj)
                else:
                    arr.append(_parse_scalar(item_text))
            return arr, idx

        mapping: dict[str, Any] = {}
        while idx < len(cleaned) and cleaned[idx][0] >= min_indent:
            cur_ind, cur_txt = cleaned[idx]
            if cur_ind != indent or cur_txt.startswith("- ") or ":" not in cur_txt:
                break
            k, v = cur_txt.split(":", 1)
            idx += 1
            v_s = v.strip()
            if v_s:
                mapping[k.strip()] = _parse_scalar(v_s)
            elif idx < len(cleaned) and cleaned[idx][0] > cur_ind:
                sub, idx = _parse_block(idx, cur_ind + 1)
                mapping[k.strip()] = sub
            else:
                mapping[k.strip()] = []
        return mapping, idx

    parsed, _ = _parse_block(0, cleaned[0][0])
    return parsed


def parse_story_contract(path: Path) -> dict[str, Any]:
    """Parse a declarative Markdown Story Contract (frontmatter + Steps + Pedantic Critic Rubric)."""
    raw = path.read_text(encoding="utf-8")
    lines = raw.splitlines()

    # Skip leading HTML SPDX comment lines
    pos = 0
    while pos < len(lines) and (not lines[pos].strip() or lines[pos].strip().startswith("<!--")):
        pos += 1

    if pos >= len(lines) or lines[pos].strip() != "---":
        raise ValueError(f"{path}: missing YAML frontmatter opening '---'")
    end_idx = None
    for i in range(pos + 1, len(lines)):
        if lines[i].strip() == "---":
            end_idx = i
            break
    if end_idx is None:
        raise ValueError(f"{path}: unclosed YAML frontmatter '---'")

    meta = _parse_yaml_subset_lines(lines[pos + 1 : end_idx])
    if not isinstance(meta, dict):
        raise ValueError(f"{path}: frontmatter must be a mapping")
    for req in ("id", "title", "version", "orientations", "locales", "modalities"):
        if req not in meta or meta[req] in ("", None, []):
            raise ValueError(f"{path}: missing required frontmatter field '{req}'")

    body = "\n".join(lines[end_idx + 1 :])

    # Extract ## Steps fenced code block (JSON or YAML)
    steps_sec = re.search(r"(?ms)^##\s+Steps\s*\n(.*?)(?=^##\s+|\Z)", body)
    if not steps_sec:
        raise ValueError(f"{path}: missing '## Steps' section")
    code_match = re.search(r"```(json|yaml|yml)?\s*\n(.*?)\n```", steps_sec.group(1), re.DOTALL)
    if not code_match:
        raise ValueError(f"{path}: '## Steps' must contain a fenced json or yaml step block")
    lang_tag = (code_match.group(1) or "").strip().lower()
    block_text = code_match.group(2).strip()
    if lang_tag == "json" or block_text.startswith("["):
        steps = json.loads(block_text)
    else:
        steps = _parse_yaml_subset_lines(block_text.splitlines())
    if not isinstance(steps, list) or not steps:
        raise ValueError(f"{path}: '## Steps' must parse to a non-empty list of step objects")

    rubric_sec = re.search(r"(?ms)^##\s+Pedantic Critic Rubric\s*\n(.*?)(?=^##\s+|\Z)", body)
    if not rubric_sec or not rubric_sec.group(1).strip():
        raise ValueError(f"{path}: missing or empty '## Pedantic Critic Rubric' section")

    return {
        "path": str(path),
        "id": str(meta["id"]),
        "title": str(meta["title"]),
        "version": meta["version"],
        "orientations": list(meta["orientations"]) if isinstance(meta["orientations"], list) else [meta["orientations"]],
        "locales": list(meta["locales"]) if isinstance(meta["locales"], list) else [meta["locales"]],
        "modalities": list(meta["modalities"]) if isinstance(meta["modalities"], list) else [meta["modalities"]],
        "tags": list(meta.get("tags") or []),
        "requires_live_voice": bool(meta.get("requires_live_voice", False)),
        "steps": steps,
        "rubric": rubric_sec.group(1).strip(),
    }


def resolve_story_paths(story_arg: str) -> list[Path]:
    stories_root = REPO_ROOT / "qa" / "stories"
    if story_arg.strip().lower() == "all":
        return sorted(p for p in stories_root.rglob("*.md") if p.is_file())
    direct = Path(story_arg)
    if direct.is_file():
        return [direct.resolve()]
    rel_repo = REPO_ROOT / story_arg
    if rel_repo.is_file():
        return [rel_repo.resolve()]
    matches: list[Path] = []
    for p in sorted(stories_root.rglob("*.md")):
        rel = p.relative_to(stories_root).as_posix()
        if fnmatch.fnmatch(p.name, story_arg) or fnmatch.fnmatch(rel, story_arg) or story_arg in rel:
            matches.append(p)
    if not matches:
        # Also allow glob relative to repo root
        matches = sorted(Path(m) for m in glob.glob(str(REPO_ROOT / story_arg), recursive=True) if Path(m).is_file())
    return matches


# ---------------------------------------------------------------------------
# MCP HTTP JSON-RPC Client (Loopback)
# ---------------------------------------------------------------------------


class McpClient:
    def __init__(self, url: str = DEFAULT_MCP_URL) -> None:
        self.url = url
        self._id = 0
        self._tools_cache: dict[str, dict[str, Any]] | None = None

    def _rpc(self, method: str, params: dict[str, Any] | None = None, timeout: float = 20.0) -> dict[str, Any]:
        self._id += 1
        body: dict[str, Any] = {"jsonrpc": "2.0", "id": self._id, "method": method}
        if params is not None:
            body["params"] = params
        req = urllib.request.Request(
            self.url,
            data=json.dumps(body).encode("utf-8"),
            headers={"Content-Type": "application/json"},
            method="POST",
        )
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            parsed = json.loads(resp.read().decode("utf-8"))
        if "error" in parsed:
            raise RuntimeError(f"MCP {method} RPC error: {parsed['error']}")
        return parsed.get("result") or {}

    def list_tools(self, refresh: bool = False) -> dict[str, dict[str, Any]]:
        if self._tools_cache is None or refresh:
            res = self._rpc("tools/list", {})
            tools = res.get("tools") or []
            self._tools_cache = {str(t["name"]): t for t in tools if isinstance(t, dict) and t.get("name")}
        return self._tools_cache

    def has_tool(self, name: str) -> bool:
        return name in self.list_tools()

    def call(self, name: str, timeout: float = 25.0, **arguments: Any) -> dict[str, Any]:
        res = self._rpc("tools/call", {"name": name, "arguments": arguments}, timeout=timeout)
        structured = res.get("structuredContent")
        if structured is None and res.get("content"):
            try:
                structured = json.loads(res["content"][0]["text"])
            except Exception:
                structured = {"raw": res["content"][0].get("text")}
        if res.get("isError"):
            raise RuntimeError(f"{name} failed: {structured}")
        return structured if isinstance(structured, dict) else {"value": structured}


# ---------------------------------------------------------------------------
# A/V Muxing, Contact Sheet & Tier-1 Deterministic Gates
# ---------------------------------------------------------------------------


def _png_dimensions(path: Path) -> tuple[int, int]:
    """Read (width, height) from a PNG IHDR chunk using stdlib only."""
    try:
        with path.open("rb") as fh:
            hdr = fh.read(24)
        if len(hdr) == 24 and hdr[:8] == b"\x89PNG\r\n\x1a\n" and hdr[12:16] == b"IHDR":
            w, h = struct.unpack(">II", hdr[16:24])
            return int(w), int(h)
    except Exception:
        pass
    return (0, 0)


def mux_session_av(
    frames_dir: Path,
    audio_tap_wav: Path | None,
    out_mp4: Path,
    out_duplex_wav: Path | None = None,
    stimulus_wavs: list[Path] | None = None,
) -> dict[str, Any]:
    """Mux frames + frames_manifest.json + audio_tap.wav into session.mp4 & session_duplex.wav."""
    ffmpeg = shutil.which("ffmpeg")
    frames = sorted(frames_dir.glob("frame_*.png")) if frames_dir.is_dir() else []
    manifest_path = frames_dir / "frames_manifest.json"
    if not manifest_path.is_file() and (frames_dir / "manifest.json").is_file():
        manifest_path = frames_dir / "manifest.json"

    # Build session_duplex.wav cleanly (L=stimulus if available, R=appliance audio_tap)
    final_audio: Path | None = None
    if out_duplex_wav is not None and audio_tap_wav and audio_tap_wav.is_file() and audio_tap_wav.stat().st_size > 44:
        sr_a, _, right = read_wav_pcm16(audio_tap_wav)
        if stimulus_wavs:
            left = array("h")
            for sw in stimulus_wavs:
                if sw.is_file() and sw.stat().st_size > 44:
                    sr_s, _, s_arr = read_wav_pcm16(sw)
                    if sr_s != sr_a:
                        s_arr = resample_pcm16_linear(s_arr, sr_s, sr_a)
                    left.extend(s_arr)
            if left:
                write_stereo_wav_pcm16(out_duplex_wav, left, right, sr_a)
            else:
                shutil.copyfile(audio_tap_wav, out_duplex_wav)
        else:
            shutil.copyfile(audio_tap_wav, out_duplex_wav)
        final_audio = out_duplex_wav

    if not ffmpeg or not frames:
        return {
            "mp4_created": False,
            "frames": len(frames),
            "reason": "no frames" if not frames else "ffmpeg not installed",
            "duplex_wav": str(final_audio) if final_audio else None,
        }

    # Normalize mixed-orientation frame sequences (e.g. 1280x800 <-> 800x1280) onto a
    # uniform canvas so ffmpeg's concat demuxer never resets or drops frames on rotation.
    dims = [_png_dimensions(p) for p in frames]
    unique_dims = {d for d in dims if d[0] > 0 and d[1] > 0}
    mux_frames = list(frames)
    if len(unique_dims) > 1:
        target_w = max(d[0] for d in unique_dims)
        target_h = max(d[1] for d in unique_dims)
        target_w = max(2, target_w - (target_w % 2))
        target_h = max(2, target_h - (target_h % 2))
        norm_dir = frames_dir / "_norm"
        norm_dir.mkdir(parents=True, exist_ok=True)
        normalized: list[Path] = []
        for idx, (fp, d) in enumerate(zip(frames, dims)):
            if d == (target_w, target_h):
                normalized.append(fp)
            else:
                out_f = norm_dir / fp.name
                r = subprocess.run(
                    [
                        ffmpeg,
                        "-y",
                        "-nostdin",
                        "-v",
                        "error",
                        "-i",
                        str(fp),
                        "-vf",
                        f"scale={target_w}:{target_h}:force_original_aspect_ratio=decrease,"
                        f"pad={target_w}:{target_h}:(ow-iw)/2:(oh-ih)/2:color=#050608,setsar=1",
                        str(out_f),
                    ],
                    capture_output=True,
                    check=False,
                )
                normalized.append(out_f if (r.returncode == 0 and out_f.is_file()) else fp)
        mux_frames = normalized

    concat_txt = frames_dir / "ffmpeg_concat.txt"
    durations: list[float] = []
    if manifest_path.is_file():
        try:
            mdata = json.loads(manifest_path.read_text(encoding="utf-8"))
            entries = mdata.get("frames") if isinstance(mdata, dict) else mdata
            if isinstance(entries, list) and len(entries) == len(frames):
                for idx, entry in enumerate(entries):
                    if isinstance(entry, dict) and entry.get("duration_ms"):
                        durations.append(max(0.02, float(entry["duration_ms"]) / 1000.0))
                    elif isinstance(entry, dict) and entry.get("elapsed_ms") is not None and idx + 1 < len(entries):
                        dt = float(entries[idx + 1].get("elapsed_ms", 0)) - float(entry["elapsed_ms"])
                        durations.append(max(0.02, dt / 1000.0))
                    else:
                        durations.append(0.1)
        except Exception:
            durations = []
    if len(durations) != len(mux_frames):
        durations = [0.1] * len(mux_frames)

    lines: list[str] = []
    for fpath, dur in zip(mux_frames, durations):
        lines.append(f"file '{fpath.resolve()}'")
        lines.append(f"duration {dur:.4f}")
    lines.append(f"file '{mux_frames[-1].resolve()}'")
    concat_txt.write_text("\n".join(lines) + "\n", encoding="utf-8")

    cmd = [
        ffmpeg,
        "-y",
        "-nostdin",
        "-v",
        "error",
        "-f",
        "concat",
        "-safe",
        "0",
        "-i",
        str(concat_txt),
    ]
    if final_audio and final_audio.is_file():
        cmd.extend(["-i", str(final_audio), "-c:a", "aac", "-b:a", "128k", "-shortest"])
    cmd.extend(
        [
            "-vf",
            "scale=trunc(iw/2)*2:trunc(ih/2)*2",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-movflags",
            "+faststart",
            str(out_mp4),
        ]
    )
    res = subprocess.run(cmd, capture_output=True, text=True, check=False)
    return {
        "mp4_created": res.returncode == 0 and out_mp4.is_file(),
        "frames": len(frames),
        "ffmpeg_rc": res.returncode,
        "ffmpeg_err": res.stderr.strip()[:200] if res.returncode != 0 else "",
        "duplex_wav": str(final_audio) if final_audio else None,
    }


def build_contact_sheet(frames_dir: Path, out_png: Path, max_thumbs: int = 16) -> bool:
    ffmpeg = shutil.which("ffmpeg")
    frames = sorted(frames_dir.glob("frame_*.png")) if frames_dir.is_dir() else []
    if not ffmpeg or not frames:
        return False
    step = max(1, len(frames) // max_thumbs)
    picked = frames[::step][:max_thumbs]
    cols = min(4, len(picked))
    rows = max(1, math.ceil(len(picked) / cols))
    # Feed each picked frame as an explicit input and pad to uniform 320x200 tiles so
    # mixed Landscape (1280x800) + Portrait (800x1280) captures never drop tiles on rotation.
    cmd: list[str] = [ffmpeg, "-y", "-nostdin", "-v", "error"]
    filter_parts: list[str] = []
    concat_inputs: list[str] = []
    for idx, fpath in enumerate(picked):
        cmd.extend(["-i", str(fpath.resolve())])
        filter_parts.append(
            f"[{idx}:v]scale=320:200:force_original_aspect_ratio=decrease,"
            f"pad=320:200:(ow-iw)/2:(oh-ih)/2:color=#050608,setsar=1[v{idx}]"
        )
        concat_inputs.append(f"[v{idx}]")
    filter_parts.append(
        f"{''.join(concat_inputs)}concat=n={len(picked)}:v=1:a=0,"
        f"tile={cols}x{rows}:padding=6:color=#101116[out]"
    )
    cmd.extend(["-filter_complex", ";".join(filter_parts), "-map", "[out]", "-frames:v", "1", str(out_png)])
    res = subprocess.run(cmd, capture_output=True, check=False)
    return res.returncode == 0 and out_png.is_file()


def fallback_layout_audit_from_ui_tree(client: McpClient, screenshot_stats: dict[str, Any] | None = None) -> dict[str, Any]:
    """Synthesize a deterministic Tier-1 layout audit when `qa.audit_layout` is unavailable."""
    tree = client.call("qa.ui_tree")
    warnings = list(tree.get("warnings") or [])
    findings: list[dict[str, Any]] = []
    for w in warnings:
        findings.append({"severity": "major", "category": "clipped_element", "detail": str(w)})
    if screenshot_stats and float(screenshot_stats.get("non_black_ratio", 1.0)) < 0.002:
        findings.append(
            {
                "severity": "blocker",
                "category": "blank_screen",
                "detail": f"non_black_ratio={screenshot_stats.get('non_black_ratio')}",
            }
        )
    blockers = sum(1 for f in findings if f["severity"] == "blocker")
    majors = sum(1 for f in findings if f["severity"] == "major")
    polish = sum(1 for f in findings if f["severity"] == "polish")
    return {
        "source": "qa.ui_tree_fallback",
        "viewport": tree.get("viewport"),
        "element_count": tree.get("count", 0),
        "summary": {"blockers": blockers, "majors": majors, "polish": polish},
        "findings": findings,
    }


def evaluate_tier1_story_gates(
    layout_audits: list[dict[str, Any]],
    step_errors: list[str],
    duplex_signals: dict[str, Any],
    negative_control: bool = False,
    *,
    require_audits: bool = True,
    require_silent_lease: bool = True,
    require_media_capture: bool = False,
) -> tuple[bool, list[str]]:
    """Enforce Tier-1 deterministic gates; `--negative-control` injects broken layout + assertion."""
    reasons: list[str] = []
    audits = list(layout_audits)
    errors = list(step_errors)

    if negative_control:
        # Contradict the observed lease via the same expectation oracle used by story steps.
        # The negative control runs while the real hardware mute stays engaged.
        errors.extend(_check_expect({"silent_lease_active": False}, duplex_signals))

    total_blockers = 0
    total_majors = 0
    if require_audits and not audits:
        reasons.append("no layout audits recorded")
    for idx, a in enumerate(audits):
        if not isinstance(a, dict):
            reasons.append(f"layout_audit[{idx}] is not an object")
            continue
        if a.get("pass") is False or a.get("ok") is False:
            reasons.append(f"layout_audit[{idx}] reported pass/ok=False")
        summary = a.get("summary")
        if (
            not isinstance(summary, dict)
            or type(summary.get("blockers")) is not int
            or type(summary.get("majors")) is not int
        ):
            reasons.append(f"layout_audit[{idx}] missing integer blockers/majors summary")
            continue
        total_blockers += summary["blockers"]
        total_majors += summary["majors"]
    if total_blockers > 0:
        reasons.append(f"layout_audit blockers={total_blockers} (expected 0)")
    if total_majors > 0:
        reasons.append(f"layout_audit majors={total_majors} (expected 0)")
    if errors:
        reasons.append(f"{len(errors)} step assertion error(s): {errors[0]}")
    if require_silent_lease and duplex_signals.get("silent_lease_active") is not True:
        reasons.append("0 dB silent qa.lease was not active")
    if int(duplex_signals.get("clipped_samples", 0)) >= 10:
        reasons.append(f"audio_tap clipped_samples={duplex_signals['clipped_samples']}")
    if require_media_capture or "wav_exists" in duplex_signals:
        if duplex_signals.get("wav_exists") is not True:
            reasons.append("audio_tap WAV missing or empty")
        elif float(duplex_signals.get("duration_ms") or 0.0) <= 0.0:
            reasons.append(f"audio_tap duration_ms={duplex_signals.get('duration_ms')} <= 0")
    frames_captured = int(duplex_signals.get("frames_captured") or 0)
    if require_media_capture:
        if frames_captured <= 0:
            reasons.append("no video frames captured (frames_captured=0)")
        elif duplex_signals.get("mp4_created") is not True:
            reasons.append("session.mp4 was not created from captured frames")
    elif "mp4_created" in duplex_signals and frames_captured > 0:
        if duplex_signals.get("mp4_created") is not True:
            reasons.append("session.mp4 was not created from captured frames")

    return len(reasons) == 0, reasons


# ---------------------------------------------------------------------------
# Blind Cross-Family Multimodal Critic (`gemini`, `openai`)
# ---------------------------------------------------------------------------


CRITIC_JSON_SCHEMA_GEMINI: dict[str, Any] = {
    "type": "OBJECT",
    "properties": {
        "pass": {"type": "BOOLEAN"},
        "severity_counts": {
            "type": "OBJECT",
            "properties": {
                "blocker": {"type": "INTEGER"},
                "major": {"type": "INTEGER"},
                "polish": {"type": "INTEGER"},
            },
            "required": ["blocker", "major", "polish"],
        },
        "defects": {
            "type": "ARRAY",
            "items": {
                "type": "OBJECT",
                "properties": {
                    "severity": {"type": "STRING", "enum": ["blocker", "major", "polish"]},
                    "timestamp_s": {"type": "NUMBER"},
                    "modality": {"type": "STRING", "enum": ["visual", "audio", "voice", "layout", "interaction"]},
                    "category": {"type": "STRING"},
                    "evidence": {"type": "STRING"},
                    "expected": {"type": "STRING"},
                },
                "required": ["severity", "timestamp_s", "modality", "category", "evidence", "expected"],
            },
        },
        "voice_flow_notes": {"type": "STRING"},
    },
    "required": ["pass", "severity_counts", "defects", "voice_flow_notes"],
}


def _load_design_ethos_anchors() -> str:
    snippets: list[str] = []
    tokens_path = REPO_ROOT / "brand" / "tokens.json"
    if tokens_path.is_file():
        try:
            tok = json.loads(tokens_path.read_text(encoding="utf-8", errors="ignore"))
            b = tok.get("brand", {})
            c = tok.get("colors", {})
            p = tok.get("palettes", {}).get(b.get("default_palette", "citrus"), {})
            t = tok.get("typography", {})
            r = tok.get("radii", {})
            m = tok.get("motion", {})
            snippets.append(
                "### brand/tokens.json (Quack OS v3 Bento & Zero-Pill Ethos)\n"
                f"- Ethos: {b.get('ethos', 'Invisible until it matters, and unmistakable when it does.')}\n"
                f"- Default Palette ({b.get('default_palette', 'citrus')}): screen_bg={p.get('screen_bg', '#24211e')}, "
                f"panel={p.get('panel', '#25211e')}, track_bg={p.get('track_bg', '#1a1816')}, "
                f"ink_white={p.get('ink_white', '#ffffff')}, clock_cyan={p.get('clock_cyan', '#64d6ef')}\n"
                f"- Typography: fonts={t.get('sans', 'DM Sans')}/{t.get('tabular_digits', 'DM Sans Tnum')}, "
                f"hebrew={t.get('hebrew_fallback', 'Heebo')}\n"
                f"- Zero-Pill Radii & Motion: card={r.get('card', 18)}px, tile={r.get('tile', 16)}px, "
                f"track={r.get('track', 8)}px, control={r.get('control', 6)}px, key={r.get('key', 5)}px; "
                f"target_fps={m.get('target_fps', 60)}, night_sleep_still={m.get('night_sleep_still', True)}, "
                f"startup={b.get('startup_audio', 'chime_only')}\n"
                "- Calm-bar discipline: zero capsule pills, zero opaque photo text boxes, smooth bottom scrims, "
                "zero theater outer padding under stacked Volume+Voice, and 0 ms motion in Night/Sleep."
            )
        except Exception:
            pass
    for fname in ("DESIGN.md", "ETHOS.md"):
        fpath = REPO_ROOT / fname
        if fpath.is_file():
            lines = fpath.read_text(encoding="utf-8", errors="ignore").splitlines()[:65]
            snippets.append(f"### {fname}\n" + "\n".join(lines))
    return "\n\n".join(snippets)


def _build_blind_critic_prompt(
    story: dict[str, Any],
    timeline_text: str,
    key_screenshots: list[Path] | None = None,
) -> str:
    shot_note = ""
    if key_screenshots:
        shot_note = (
            "\nAttached native-resolution key screenshots (in order): "
            + ", ".join(p.name for p in key_screenshots)
            + ".\n"
        )
    return (
        "You are a pedantic, independent multimodal QA critic for Project Quack (a Quiet Hardware "
        "smart countertop display). You have NEVER seen the implementation diff or developer claims. "
        "Judge strictly from the rendered video/frames, attached high-res screenshots, audio, timeline, and rubric below.\n"
        "Important QA harness invariants (do NOT misclassify these as defects):\n"
        "- `audio_tap.wav` / `session_duplex.wav` taps the digital MixBus UPSTREAM of the 0 dB physical speaker mute; "
        "clean non-silent chime/music/voice audio inside the WAV is EXPECTED during active audio/voice states "
        "(only flag clipping, distortion, dropouts, wrong language, or dead silence during expected speech).\n"
        "- System UI chrome uses English (`locales/en.toml`); multilingual Hebrew/Russian support applies to "
        "Voice captions, Canvas content, and user labels (e.g. timer names) with BiDi isolation.\n"
        f"{shot_note}\n"
        f"## Story: {story['id']} — {story['title']}\n"
        f"Orientations: {story['orientations']} | Locales: {story['locales']} | Modalities: {story['modalities']}\n\n"
        f"## Pedantic Critic Rubric\n{story['rubric']}\n\n"
        f"## Design & Ethos Anchors\n{_load_design_ethos_anchors()}\n\n"
        f"## Execution Timeline\n{timeline_text[:6000]}\n\n"
        "Return strict JSON matching the schema: "
        "`pass` (false if ANY blocker or major defect exists), "
        "`severity_counts` ({blocker, major, polish}), "
        "`defects` ([{severity, timestamp_s, modality, category, evidence, expected}]), "
        "`voice_flow_notes`."
    )


def _normalize_critic_payload(raw: dict[str, Any], provider: str, model: str) -> dict[str, Any]:
    defects = list(raw.get("defects") or [])
    counts = dict(raw.get("severity_counts") or {})
    for severity in ("blocker", "major", "polish"):
        actual = sum(1 for d in defects if d.get("severity") == severity)
        counts[severity] = max(int(counts.get(severity, 0)), actual)
    blocker, major, polish = counts["blocker"], counts["major"], counts["polish"]
    passed = raw.get("pass") is True and blocker == 0 and major == 0
    return {
        "provider": provider,
        "model": model,
        "pass": passed,
        "severity_counts": {"blocker": blocker, "major": major, "polish": polish},
        "defects": defects,
        "voice_flow_notes": str(raw.get("voice_flow_notes") or ""),
    }


def aggregate_critic_results(results: list[dict[str, Any]]) -> dict[str, Any]:
    """Cross-family aggregator: ANY blocker or major from any critic fails the gate."""
    total_blocker = 0
    total_major = 0
    total_polish = 0
    all_defects: list[dict[str, Any]] = []
    notes: list[str] = []
    any_failed = False

    for res in results:
        sc = res.get("severity_counts") or {}
        b = int(sc.get("blocker", 0))
        m = int(sc.get("major", 0))
        p = int(sc.get("polish", 0))
        total_blocker += b
        total_major += m
        total_polish += p
        if b > 0 or m > 0 or res.get("pass") is False:
            any_failed = True
        prov = res.get("provider", "unknown")
        for d in res.get("defects") or []:
            d_copy = dict(d)
            d_copy["critic_provider"] = prov
            all_defects.append(d_copy)
        if res.get("voice_flow_notes"):
            notes.append(f"[{prov}] {res['voice_flow_notes']}")

    return {
        "pass": (not any_failed) and total_blocker == 0 and total_major == 0,
        "severity_counts": {"blocker": total_blocker, "major": total_major, "polish": total_polish},
        "defects": all_defects,
        "critics": results,
        "voice_flow_notes": " | ".join(notes),
    }


def _call_gemini_critic(
    api_key: str,
    prompt: str,
    mp4_path: Path | None,
    contact_sheet_path: Path | None,
    duplex_wav_path: Path | None,
    key_screenshots: list[Path] | None = None,
) -> dict[str, Any]:
    model_id = DEFAULT_GEMINI_CRITIC_MODEL.removeprefix("models/")
    parts: list[dict[str, Any]] = []
    if mp4_path and mp4_path.is_file() and mp4_path.stat().st_size <= 15 * 1024 * 1024:
        parts.append(
            {
                "inlineData": {
                    "mimeType": "video/mp4",
                    "data": base64.b64encode(mp4_path.read_bytes()).decode("ascii"),
                }
            }
        )
    else:
        if contact_sheet_path and contact_sheet_path.is_file():
            parts.append(
                {
                    "inlineData": {
                        "mimeType": "image/png",
                        "data": base64.b64encode(contact_sheet_path.read_bytes()).decode("ascii"),
                    }
                }
            )
    if duplex_wav_path and duplex_wav_path.is_file() and duplex_wav_path.stat().st_size > 44:
        parts.append(
            {
                "inlineData": {
                    "mimeType": "audio/wav",
                    "data": base64.b64encode(duplex_wav_path.read_bytes()).decode("ascii"),
                }
            }
        )
    for shot in (key_screenshots or [])[:4]:
        if shot.is_file() and shot.stat().st_size <= 4 * 1024 * 1024:
            parts.append(
                {
                    "inlineData": {
                        "mimeType": "image/png",
                        "data": base64.b64encode(shot.read_bytes()).decode("ascii"),
                    }
                }
            )
    parts.append({"text": prompt})
    url = f"{GEMINI_REST_BASE}/{model_id}:generateContent"
    payload = {
        "contents": [{"role": "user", "parts": parts}],
        "generationConfig": {
            "temperature": 0.0,
            "responseMimeType": "application/json",
            "responseSchema": CRITIC_JSON_SCHEMA_GEMINI,
        },
    }
    req = urllib.request.Request(
        url,
        data=json.dumps(payload).encode("utf-8"),
        headers={"Content-Type": "application/json", "x-goog-api-key": api_key},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=120) as resp:
        raw = json.loads(resp.read().decode("utf-8"))
    cand = (raw.get("candidates") or [{}])[0]
    text = "".join(str(p.get("text") or "") for p in (cand.get("content") or {}).get("parts", []))
    return _normalize_critic_payload(json.loads(text), "gemini", model_id)


def _extract_json_object(text: str) -> dict[str, Any]:
    raw = text.strip()
    if raw.startswith("```"):
        raw = re.sub(r"^```[a-zA-Z0-9_-]*\s*", "", raw)
        raw = re.sub(r"\s*```$", "", raw).strip()
    try:
        parsed = json.loads(raw)
        if isinstance(parsed, dict):
            return parsed
    except json.JSONDecodeError:
        pass
    start = raw.find("{")
    end = raw.rfind("}")
    if start >= 0 and end > start:
        parsed = json.loads(raw[start : end + 1])
        if isinstance(parsed, dict):
            return parsed
    raise ValueError("critic response did not contain a valid JSON object")


def _openai_chat_json(api_key: str, model: str, content_parts: list[dict[str, Any]]) -> dict[str, Any]:
    has_audio = any(isinstance(p, dict) and p.get("type") == "input_audio" for p in content_parts)
    last_err: Exception | None = None
    for attempt in range(2):
        parts = content_parts if attempt == 0 else [
            *content_parts,
            {
                "type": "text",
                "text": "CRITICAL: Output ONLY one valid raw JSON object starting with '{' and ending with '}'. Do not write prose or markdown fences.",
            },
        ]
        payload: dict[str, Any] = {
            "model": model,
            "messages": [{"role": "user", "content": parts}],
        }
        if not (model.startswith(("gpt-5", "gpt-6")) or has_audio):
            payload["temperature"] = 0.0
        if not has_audio:
            payload["response_format"] = {"type": "json_object"}
        req = urllib.request.Request(
            f"{OPENAI_REST_BASE}/chat/completions",
            data=json.dumps(payload).encode("utf-8"),
            headers={
                "Content-Type": "application/json",
                "Authorization": f"Bearer {api_key}",
            },
            method="POST",
        )
        with urllib.request.urlopen(req, timeout=120) as resp:
            raw = json.loads(resp.read().decode("utf-8"))
        msg = ((raw.get("choices") or [{}])[0].get("message") or {}).get("content", "{}")
        if isinstance(msg, list):
            msg = "".join(str(part.get("text") or "") for part in msg if isinstance(part, dict))
        try:
            return _extract_json_object(str(msg))
        except ValueError as exc:
            last_err = exc
            if attempt == 1:
                raise
    raise last_err or ValueError("critic response did not contain a valid JSON object")


def _call_openai_critic(
    api_key: str,
    prompt: str,
    contact_sheet_path: Path | None,
    duplex_wav_path: Path | None,
    key_screenshots: list[Path] | None = None,
    *, expected_speech: bool = False,
) -> dict[str, Any]:
    sub_results: list[dict[str, Any]] = []
    json_hint = (
        '\nRespond ONLY with JSON matching: {"pass": bool, "severity_counts": '
        '{"blocker": int, "major": int, "polish": int}, "defects": [{"severity": '
        '"blocker|major|polish", "timestamp_s": number, "modality": '
        '"visual|audio|voice|layout|interaction", "category": str, "evidence": str, '
        '"expected": str}], "voice_flow_notes": str}'
    )
    vision_parts: list[dict[str, Any]] = [{"type": "text", "text": prompt + json_hint}]
    if contact_sheet_path and contact_sheet_path.is_file():
        b64_img = base64.b64encode(contact_sheet_path.read_bytes()).decode("ascii")
        vision_parts.append({"type": "image_url", "image_url": {"url": f"data:image/png;base64,{b64_img}"}})
    for shot in (key_screenshots or [])[:4]:
        if shot.is_file() and shot.stat().st_size <= 4 * 1024 * 1024:
            b64_shot = base64.b64encode(shot.read_bytes()).decode("ascii")
            vision_parts.append({"type": "image_url", "image_url": {"url": f"data:image/png;base64,{b64_shot}"}})
    if len(vision_parts) > 1:
        vis = _openai_chat_json(
            api_key,
            DEFAULT_OPENAI_VISION_CRITIC_MODEL,
            vision_parts,
        )
        sub_results.append(_normalize_critic_payload(vis, "openai-vision", DEFAULT_OPENAI_VISION_CRITIC_MODEL))

    if expected_speech and (duplex_wav_path is None or analyze_wav_dsp(duplex_wav_path)["rms_dbfs"] <= -85):
        sub_results.append(_normalize_critic_payload({
            "pass": False, "defects": [{"severity": "major", "modality": "voice",
            "category": "dead_silence", "evidence": "Expected speech has no audible PCM"}],
        }, "audio-dsp", "pcm16"))
    if duplex_wav_path and duplex_wav_path.is_file() and duplex_wav_path.stat().st_size > 44:
        dsp = analyze_wav_dsp(duplex_wav_path)
        if expected_speech or dsp["rms_dbfs"] > -85.0:
            b64_wav = base64.b64encode(duplex_wav_path.read_bytes()).decode("ascii")
            tl_clause = " and event timeline" if "timeline" in prompt.lower() else ""
            audio_prompt = (
                prompt
                + f"\n\nAUDIO-ONLY SCOPE: You are receiving ONLY the WAV audio recording{tl_clause} "
                "(NO screenshots or video frames). Judge ONLY `audio` and `voice` modalities "
                "(clipping, dropouts, distortion, self-barge-in, audio-tail overlap, TTS/voice quality). "
                "NEVER report `visual` or `layout` defects (such as grid appearance, clipping, badges, or seek pills) "
                "because you cannot see rendered frames; the companion vision critic evaluates all visuals. "
                "If the audio track is clean (e.g., quiet UI tap ticks with no voice defects), return `pass: true` with `defects: []`."
                + json_hint
            )
            aud = _openai_chat_json(
                api_key,
                DEFAULT_OPENAI_AUDIO_CRITIC_MODEL,
                [
                    {"type": "text", "text": audio_prompt},
                    {"type": "input_audio", "input_audio": {"data": b64_wav, "format": "wav"}},
                ],
            )
            sub_results.append(_normalize_critic_payload(aud, "openai-audio", DEFAULT_OPENAI_AUDIO_CRITIC_MODEL))

    if not sub_results:
        txt = _openai_chat_json(
            api_key,
            DEFAULT_OPENAI_VISION_CRITIC_MODEL,
            [{"type": "text", "text": prompt + json_hint}],
        )
        sub_results.append(_normalize_critic_payload(txt, "openai", DEFAULT_OPENAI_VISION_CRITIC_MODEL))

    merged = aggregate_critic_results(sub_results)
    merged["provider"] = "openai"
    merged["model"] = "+".join(r["model"] for r in sub_results)
    return merged


def run_blind_critic(
    story: dict[str, Any],
    out_dir: Path,
    providers: list[str],
) -> dict[str, Any]:
    timeline_path = out_dir / "timeline.jsonl"
    timeline_text = timeline_path.read_text(encoding="utf-8", errors="ignore") if timeline_path.is_file() else ""
    key_screenshots = [p for p in sorted(out_dir.glob("*.png")) if p.name != "contact_sheet.png"][:4]
    prompt = _build_blind_critic_prompt(story, timeline_text, key_screenshots=key_screenshots)
    mp4_path = out_dir / "session.mp4"
    contact_path = out_dir / "contact_sheet.png"
    wav_path = out_dir / "session_duplex.wav"

    results: list[dict[str, Any]] = []
    errors: list[str] = []

    for prov in providers:
        p = prov.strip().lower()
        if not p:
            continue
        if p == "gemini":
            key = load_gemini_api_key()
            if not key:
                errors.append("GEMINI_API_KEY not found for gemini critic")
                continue
            try:
                results.append(
                    _call_gemini_critic(
                        key, prompt, mp4_path, contact_path, wav_path, key_screenshots=key_screenshots
                    )
                )
            except Exception as exc:
                errors.append(f"gemini critic error: {redact_secret(str(exc), key)}")
        elif p == "openai":
            key = load_openai_api_key()
            if not key:
                errors.append("OPENAI_API_KEY not found for openai critic")
                continue
            try:
                results.append(
                    _call_openai_critic(
                        key, prompt, contact_path, wav_path, key_screenshots=key_screenshots
                    )
                )
            except Exception as exc:
                errors.append(f"openai critic error: {redact_secret(str(exc), key)}")
        else:
            errors.append(f"unknown critic provider '{p}'")

    agg = aggregate_critic_results(results)
    if errors:
        agg["pass"] = False
        agg["errors"] = errors
        agg["severity_counts"]["blocker"] += 1
        agg["defects"].append({
            "severity": "blocker",
            "timestamp_s": 0.0,
            "modality": "evaluation",
            "category": "critic_provider_failed",
            "evidence": "; ".join(errors),
            "expected": "a verdict from every requested critic provider",
        })
    return agg


# ---------------------------------------------------------------------------
# Story Execution Engine (`run`)
# ---------------------------------------------------------------------------


def _resolve_dotted(obj: Any, path: str) -> Any:
    cur = obj
    for part in path.split("."):
        if isinstance(cur, dict) and part in cur:
            cur = cur[part]
        else:
            return None
    return cur


def _check_expect(expect: dict[str, Any] | None, res: dict[str, Any], snap: dict[str, Any] | None = None) -> list[str]:
    if not expect:
        return []
    errs: list[str] = []
    for k, expected_val in expect.items():
        if k.startswith("snapshot.") and snap is not None:
            actual = _resolve_dotted(snap, k[len("snapshot.") :])
        else:
            actual = _resolve_dotted(res, k)
            if actual is None and snap is not None:
                actual = _resolve_dotted(snap, k)
        if actual != expected_val:
            errs.append(f"expect {k}=={expected_val!r}, got {actual!r}")
    return errs


def _mcp_path(path: Path) -> str:
    """Normalize macOS /private/tmp paths to /tmp so Linux container QA paths match host mounts."""
    raw = str(path)
    if raw.startswith("/private/tmp/"):
        return "/tmp/" + raw[len("/private/tmp/") :]
    if raw == "/private/tmp":
        return "/tmp"
    return raw


def _evaluate_live_story_result(
    ok: bool,
    report: dict[str, Any],
    expected_sessions: int,
    negative_control: bool = False,
) -> tuple[bool, list[str]]:
    """Evaluate a live voice story report, routing negative-control checks through `_check_expect`."""
    errors: list[str] = [str(f) for f in (report.get("failures") or [])]
    if not ok:
        errors.append("rust live duplex harness exited non-zero")
    if report.get("status") != "pass":
        errors.append(f"status={report.get('status')!r} != 'pass'")
    if type(report.get("hw_nonzero_samples")) is not int or report["hw_nonzero_samples"] != 0:
        errors.append(f"hw_nonzero_samples={report.get('hw_nonzero_samples')!r} != 0")
    if len(report.get("sessions") or []) != expected_sessions:
        errors.append(
            f"sessions={len(report.get('sessions') or [])} != expected {expected_sessions}"
        )
    if negative_control:
        # Contradict the clean 0 dB report via the ordinary expectation oracle so a clean run
        # MUST fail under `--negative-control` with an explicit expectation error.
        errors.extend(_check_expect({"hw_nonzero_samples": 1}, report))
    return len(errors) == 0, errors


def _prepare_clean_silent_capture(client: McpClient, out_dir: Path, frames_dir: Path) -> None:
    """Purge stale media capture files and enforce an active 0 dB silent qa.lease."""
    frames_dir.mkdir(parents=True, exist_ok=True)
    for old_frame in frames_dir.glob("frame_*.png"):
        old_frame.unlink(missing_ok=True)
    for stale_name in ("frames_manifest.json", "manifest.json"):
        (frames_dir / stale_name).unlink(missing_ok=True)
    for stale_root in ("frames_manifest.json", "session.mp4", "session_duplex.wav", "audio_tap.wav"):
        (out_dir / stale_root).unlink(missing_ok=True)

    lease_res = client.call("qa.lease", action="acquire", audible=False, ttl_secs=300)
    if not isinstance(lease_res, dict) or lease_res.get("silent_0db") is not True:
        raise RuntimeError(f"0 dB silent qa.lease was not active after acquire: {lease_res}")


def execute_story(
    client: McpClient,
    story: dict[str, Any],
    out_dir: Path,
    critic_providers: list[str] | None = None,
    negative_control: bool = False,
    include_live: bool = True,
) -> dict[str, Any]:
    t_start = time.perf_counter()
    out_dir.mkdir(parents=True, exist_ok=True)
    frames_dir = out_dir / "frames"
    frames_dir.mkdir(parents=True, exist_ok=True)
    timeline_path = out_dir / "timeline.jsonl"
    timeline_entries: list[dict[str, Any]] = []
    layout_audits: list[dict[str, Any]] = []
    step_errors: list[str] = []
    stimulus_wavs: list[Path] = []
    last_screenshot_stats: dict[str, Any] | None = None

    if story["requires_live_voice"] and any(step["type"] == "live_voice_session" for step in story["steps"]):
        repro = f"QUACK_VOICE_LIVE_EVAL=1 python3 tools/quack-qa.py run --story {story['id']} --json"
        if not include_live:
            gate = GateResult(story["id"], "skip", 0, "Live voice requires QUACK_VOICE_LIVE_EVAL=1", repro)
            return build_scorecard("run", [gate], 0)
        sessions = [step["session"] for step in story["steps"]]
        manifest_file = out_dir / "story-manifest.json"
        manifest = build_or_load_v2_manifest(DEFAULT_V2_CORPUS_DIR, live_tts=True, sessions=sessions,
                                             output_path=manifest_file)
        ok, report, detail = _run_rust_native_duplex_v2(manifest_file, out_dir)
        passed, live_errors = _evaluate_live_story_result(
            ok, report, len(sessions), negative_control=negative_control
        )
        gates = [GateResult(story["id"], "pass" if passed else "fail", (time.perf_counter()-t_start)*1000,
                            "; ".join(live_errors) if live_errors else detail, repro, [str(out_dir / "v2-report.json")])]
        if critic_providers:
            gates.append(critique_v2_sessions(manifest["sessions"], report, out_dir, critic_providers, story["rubric"]))
        scorecard = build_scorecard(
            "run",
            gates,
            (time.perf_counter() - t_start) * 1000,
            summary={
                "story_id": story["id"],
                "title": story["title"],
                "negative_control": negative_control,
                "sessions": len(sessions),
                "report_status": report.get("status"),
            },
        )
        (out_dir / "scorecard.json").write_text(json.dumps(scorecard, indent=2))
        return scorecard

    tools = client.list_tools()
    qa_tools = sorted(t for t in tools if t.startswith("qa."))
    if not qa_tools:
        raise RuntimeError(f"MCP server at {client.url} exposes zero qa.* tools in tools/list")

    has_record_av = "qa.record_av" in tools
    has_audit_layout = "qa.audit_layout" in tools
    has_speak_audio = "qa.speak_audio" in tools

    _prepare_clean_silent_capture(client, out_dir, frames_dir)
    try:
        if has_record_av:
            client.call("qa.record_av", action="start", fps=10, max_frames=200)
        else:
            client.call("qa.record", action="start", fps=10, max_frames=200)
            client.call("qa.audio_tap", action="clear")

        for idx, step in enumerate(story["steps"]):
            stype = str(step.get("type") or "")
            t_s = round(time.perf_counter() - t_start, 3)
            res: dict[str, Any] = {}
            err_msg: str | None = None
            try:
                if stype == "orientation":
                    mode = str(step.get("mode") or "landscape")
                    res = client.call("display.orientation_set", mode=mode)
                elif stype == "locale":
                    loc_patch = {
                        k: v
                        for k, v in step.items()
                        if k in ("ui_language", "spoken_languages", "follow_spoken_language")
                    }
                    if "qa.locale" in tools:
                        res = client.call("qa.locale", **loc_patch)
                    else:
                        res = client.call("settings.patch", locale=loc_patch)
                elif stype == "act":
                    act_args = {k: v for k, v in step.items() if k not in ("type", "expect")}
                    act_args.setdefault("dispatch", "slint")
                    res = client.call("qa.act", **act_args)
                elif stype == "speak_audio":
                    wav_rel = step.get("wav") or step.get("wav_path")
                    has_wav = bool(wav_rel or step.get("wav_base64"))
                    if wav_rel:
                        wp = (REPO_ROOT / str(wav_rel)) if not Path(str(wav_rel)).is_absolute() else Path(str(wav_rel))
                        if wp.is_file():
                            stimulus_wavs.append(wp)
                    if has_speak_audio and has_wav:
                        sa_args = {k: v for k, v in step.items() if k not in ("type", "expect", "wav", "text", "lang", "reply")}
                        if wav_rel and "wav_base64" not in sa_args:
                            wp = (REPO_ROOT / str(wav_rel)) if not Path(str(wav_rel)).is_absolute() else Path(str(wav_rel))
                            if wp.is_file():
                                sa_args["wav_base64"] = base64.b64encode(wp.read_bytes()).decode("ascii")
                                sa_args.pop("wav_path", None)
                        res = client.call("qa.speak_audio", **sa_args)
                    elif step.get("text") and "qa.voice_turn" in tools:
                        res = client.call(
                            "qa.voice_turn",
                            utterance=str(step["text"]),
                            reply=str(step.get("reply") or "Okay."),
                            speech_ms=int(step.get("speech_ms", 420)),
                            end_conversation=bool(step.get("end_conversation", True)),
                        )
                    else:
                        raise RuntimeError("qa.speak_audio requires wav/wav_base64 or qa.voice_turn")
                elif stype == "play_external_media":
                    kind = str(step.get("kind") or "music")
                    raw_action = str(step.get("action") or "")
                    if "qa.play_external_media" in tools and not (kind == "music" and step.get("lyrics_open")):
                        pm_args = {k: v for k, v in step.items() if k not in ("type", "kind", "expect")}
                        if raw_action == "stop":
                            pm_args["action"] = "stop"
                        elif raw_action in ("airplay_audio", "airplay_video", "youtube", "status"):
                            pm_args["action"] = raw_action
                        elif kind in ("music", "airplay_audio"):
                            pm_args["action"] = "airplay_audio"
                        elif kind == "airplay_video":
                            pm_args["action"] = "airplay_video"
                        elif kind == "youtube":
                            pm_args["action"] = "youtube"
                        else:
                            pm_args["action"] = raw_action or "status"
                        res = client.call("qa.play_external_media", **pm_args)
                    elif kind in ("music", "airplay_audio"):
                        m_args = {k: v for k, v in step.items() if k not in ("type", "kind", "expect")}
                        m_args.setdefault("action", "play")
                        res = client.call("qa.music_sim", **m_args)
                    elif kind == "youtube":
                        y_args = {k: v for k, v in step.items() if k not in ("type", "kind", "expect")}
                        y_args.setdefault("action", "start")
                        res = client.call("qa.youtube_sim", **y_args)
                    elif kind == "mirror":
                        mir_args = {k: v for k, v in step.items() if k not in ("type", "kind", "expect")}
                        mir_args.setdefault("action", "video-state")
                        res = client.call("qa.mirror", **mir_args)
                    else:
                        raise ValueError(f"unsupported external media kind '{kind}'")
                elif stype == "wait_for":
                    wf_args = {k: v for k, v in step.items() if k not in ("type", "expect")}
                    res = client.call("qa.wait_for", **wf_args)
                elif stype == "audit_layout":
                    if has_audit_layout:
                        al_args = {k: v for k, v in step.items() if k not in ("type", "expect", "assert_zero_blockers", "assert_zero_majors")}
                        res = client.call("qa.audit_layout", **al_args)
                    else:
                        res = fallback_layout_audit_from_ui_tree(client, last_screenshot_stats)
                    al_summary = res.get("summary") if isinstance(res, dict) else None
                    if not isinstance(al_summary, dict):
                        step_errors.append(f"step[{idx}] audit_layout missing summary")
                    else:
                        if step.get("assert_zero_blockers") and int(al_summary.get("blockers", 0)) > 0:
                            step_errors.append(
                                f"step[{idx}] audit_layout blockers={al_summary.get('blockers')} > 0"
                            )
                        if step.get("assert_zero_majors") and int(al_summary.get("majors", 0)) > 0:
                            step_errors.append(
                                f"step[{idx}] audit_layout majors={al_summary.get('majors')} > 0"
                            )
                    layout_audits.append(res)
                elif stype == "screenshot":
                    name = str(step.get("name") or f"step_{idx:02d}")
                    shot_path = out_dir / f"{name}.png"
                    res = client.call(
                        "qa.screenshot",
                        path=_mcp_path(shot_path),
                        annotate=bool(step.get("annotate", False)),
                        include_base64=True,
                    )
                    if not shot_path.is_file() and isinstance(res.get("png_base64"), str):
                        shot_path.write_bytes(base64.b64decode(res["png_base64"]))
                    if isinstance(res.get("stats"), dict):
                        last_screenshot_stats = res["stats"]
                elif stype == "mcp":
                    tool_name = str(step["tool"])
                    tool_args = dict(step.get("args") or {})
                    res = client.call(tool_name, **tool_args)
                else:
                    raise ValueError(f"unknown story step type '{stype}'")

                if isinstance(step.get("expect"), dict):
                    snap_now = res.get("snapshot") if isinstance(res.get("snapshot"), dict) else client.call("qa.snapshot")
                    step_errors.extend(_check_expect(step["expect"], res, snap_now))
            except Exception as exc:
                err_msg = str(exc)
                step_errors.append(f"step[{idx}] {stype}: {err_msg}")

            timeline_entries.append(
                {
                    "t_s": t_s,
                    "step_index": idx,
                    "type": stype,
                    "ok": err_msg is None,
                    "error": err_msg,
                }
            )

        # Always capture a final layout audit if the story didn't run one explicitly
        if not layout_audits:
            if has_audit_layout:
                layout_audits.append(client.call("qa.audit_layout"))
            else:
                layout_audits.append(fallback_layout_audit_from_ui_tree(client, last_screenshot_stats))

        final_snap = client.call("qa.snapshot")

        tap_wav = out_dir / "audio_tap.wav"
        rust_timeline_lines: list[str] = []
        if has_record_av:
            rec_meta = client.call(
                "qa.record_av",
                action="stop",
                save_dir=_mcp_path(out_dir),
            )
            av_wav = rec_meta.get("audio_tap_wav") or rec_meta.get("wav_path")
            if isinstance(av_wav, str) and Path(av_wav).is_file():
                tap_wav = Path(av_wav)
            rust_tl = rec_meta.get("timeline_jsonl")
            if isinstance(rust_tl, str) and Path(rust_tl).is_file():
                rust_timeline_lines = [
                    ln for ln in Path(rust_tl).read_text(encoding="utf-8", errors="ignore").splitlines() if ln.strip()
                ]
            # Normalize manifest location if written directly in out_dir
            root_manifest = out_dir / "frames_manifest.json"
            if root_manifest.is_file() and not (frames_dir / "frames_manifest.json").is_file():
                (frames_dir / "frames_manifest.json").write_text(
                    root_manifest.read_text(encoding="utf-8"),
                    encoding="utf-8",
                )
        else:
            rec_meta = client.call("qa.record", action="stop", save_dir=_mcp_path(frames_dir), include_frames_base64=True)
            for fidx, fobj in enumerate(rec_meta.get("frames") or []):
                if isinstance(fobj, dict) and fobj.get("png_base64"):
                    (frames_dir / f"frame_{fidx:04d}.png").write_bytes(base64.b64decode(fobj["png_base64"]))
            if isinstance(rec_meta.get("frames"), list):
                (frames_dir / "frames_manifest.json").write_text(
                    json.dumps({"frames": rec_meta["frames"]}, indent=2) + "\n",
                    encoding="utf-8",
                )
            tap_res = client.call("qa.audio_tap", action="save_wav", path=_mcp_path(tap_wav), include_base64=True)
            if not tap_wav.is_file() and isinstance(tap_res.get("wav_base64"), str):
                tap_wav.write_bytes(base64.b64decode(tap_res["wav_base64"]))
    finally:
        try:
            client.call("qa.lease", action="release")
        except Exception:
            pass

    merged_timeline_lines = rust_timeline_lines + [json.dumps(e) for e in timeline_entries]
    timeline_path.write_text(
        "".join(ln + "\n" for ln in merged_timeline_lines),
        encoding="utf-8",
    )
    merged_layout = {
        "audits": layout_audits,
        "summary": {
            "blockers": sum(int((a.get("summary") or {}).get("blockers", 0)) for a in layout_audits),
            "majors": sum(int((a.get("summary") or {}).get("majors", 0)) for a in layout_audits),
            "polish": sum(int((a.get("summary") or {}).get("polish", 0)) for a in layout_audits),
        },
        "findings": [f for a in layout_audits for f in (a.get("findings") or [])],
    }
    layout_path = out_dir / "layout-audit.json"
    layout_path.write_text(json.dumps(merged_layout, indent=2) + "\n", encoding="utf-8")

    mux_info = mux_session_av(
        frames_dir=frames_dir,
        audio_tap_wav=tap_wav if tap_wav.is_file() else None,
        out_mp4=out_dir / "session.mp4",
        out_duplex_wav=out_dir / "session_duplex.wav",
        stimulus_wavs=stimulus_wavs or None,
    )
    build_contact_sheet(frames_dir, out_dir / "contact_sheet.png")
    wav_dsp = analyze_wav_dsp(tap_wav)

    duplex_signals = {
        "silent_lease_active": final_snap.get("silent_lease_active"),
        "clipped_samples": wav_dsp["clipped_samples"],
        "rms_dbfs": wav_dsp["rms_dbfs"],
        "duration_ms": wav_dsp["duration_ms"],
        "wav_exists": tap_wav.is_file() and tap_wav.stat().st_size > 44,
        "mp4_created": bool(mux_info.get("mp4_created")),
        "frames_captured": int(mux_info.get("frames", 0)),
    }

    tier1_ok, tier1_reasons = evaluate_tier1_story_gates(
        layout_audits=layout_audits,
        step_errors=step_errors,
        duplex_signals=duplex_signals,
        negative_control=negative_control,
        require_media_capture=True,
    )

    critic_result: dict[str, Any] | None = None
    if critic_providers:
        critic_result = run_blind_critic(story, out_dir, critic_providers)
        (out_dir / "critic.json").write_text(json.dumps(critic_result, indent=2) + "\n", encoding="utf-8")

    critic_ok = True if critic_result is None else bool(critic_result.get("pass"))
    duration_ms = (time.perf_counter() - t_start) * 1000.0
    artifacts = [
        str(p)
        for p in (
            out_dir / "session.mp4",
            out_dir / "session_duplex.wav",
            out_dir / "contact_sheet.png",
            layout_path,
            timeline_path,
            out_dir / "critic.json",
        )
        if p.is_file()
    ]

    gates = [
        GateResult(
            id=f"story-{story['id']}-tier1",
            status="pass" if tier1_ok else "fail",
            duration_ms=duration_ms,
            details=(
                f"blockers={merged_layout['summary']['blockers']}, "
                f"majors={merged_layout['summary']['majors']}, steps={len(story['steps'])}"
                if tier1_ok
                else "; ".join(tier1_reasons)
            ),
            repro_cmd=f"python3 tools/quack-qa.py run --story {shlex.quote(story['id'])}",
            artifacts=artifacts,
        )
    ]
    if critic_result is not None:
        sc = critic_result.get("severity_counts") or {}
        gates.append(
            GateResult(
                id=f"story-{story['id']}-critic",
                status="pass" if critic_ok else "fail",
                duration_ms=0.0,
                details=(
                    f"blocker={sc.get('blocker', 0)}, major={sc.get('major', 0)}, "
                    f"polish={sc.get('polish', 0)}"
                ),
                repro_cmd=f"python3 tools/quack-qa.py run --story {shlex.quote(story['id'])} --critic",
                artifacts=artifacts,
            )
        )

    scorecard = build_scorecard(
        "run-story",
        gates,
        duration_ms,
        summary={
            "story_id": story["id"],
            "title": story["title"],
            "negative_control": negative_control,
            "layout_summary": merged_layout["summary"],
            "mux": mux_info,
            "duplex_signals": duplex_signals,
            "critic": critic_result,
            "qa_tools_discovered": len(qa_tools),
        },
    )
    (out_dir / "scorecard.json").write_text(json.dumps(scorecard, indent=2) + "\n", encoding="utf-8")
    return scorecard


# ---------------------------------------------------------------------------
# Local JSONL Ledger (`runs.jsonl`) & `diff`
# ---------------------------------------------------------------------------


def append_ledger_record(ledger_path: Path, record: dict[str, Any]) -> None:
    ledger_path.parent.mkdir(parents=True, exist_ok=True)
    with ledger_path.open("a", encoding="utf-8") as fh:
        fh.write(json.dumps(record, ensure_ascii=False) + "\n")


def read_ledger_records(ledger_path: Path) -> list[dict[str, Any]]:
    if not ledger_path.is_file():
        return []
    out: list[dict[str, Any]] = []
    for line in ledger_path.read_text(encoding="utf-8").splitlines():
        s = line.strip()
        if not s:
            continue
        try:
            obj = json.loads(s)
            if isinstance(obj, dict):
                out.append(obj)
        except json.JSONDecodeError:
            continue
    return out


def build_ledger_entry(run_id: str, mode: str, scorecard: dict[str, Any], out_dir: Path) -> dict[str, Any]:
    summary = scorecard.get("summary") or {}
    lsum = summary.get("layout_summary") or {}
    critic = summary.get("critic") or {}
    csc = critic.get("severity_counts") or {}
    vmetrics = summary.get("voice_metrics") or {}
    cons = summary.get("voice_consistency") or {}
    return {
        "run_id": run_id,
        "timestamp_utc": datetime.now(timezone.utc).isoformat(),
        "mode": mode,
        "passed": int(scorecard.get("passed", 0)),
        "skipped": int(scorecard.get("skipped", 0)),
        "failed": int(scorecard.get("failed", 0)),
        "layout_blockers": int(lsum.get("blockers", summary.get("layout_blockers", 0))),
        "layout_majors": int(lsum.get("majors", summary.get("layout_majors", 0))),
        "ttfa_p95_ms": vmetrics.get("ttfa_p95_ms"),
        "tool_accuracy_rate": vmetrics.get("tool_accuracy_rate"),
        "voice_consistency_min_cosine": cons.get("min_cosine"),
        "critic_defects": int(csc.get("blocker", 0)) + int(csc.get("major", 0)),
        "out_dir": str(out_dir),
    }


def diff_ledger_runs(
    records: list[dict[str, Any]],
    run_a_ref: str | None = None,
    run_b_ref: str | None = None,
) -> dict[str, Any]:
    if len(records) < 2 and (run_a_ref is None or run_b_ref is None):
        raise ValueError("Need at least 2 runs in ledger to diff")

    def _find(ref: str | None, default_idx: int) -> dict[str, Any]:
        if ref is None:
            return records[default_idx]
        for rec in records:
            if str(rec.get("run_id")) == ref:
                return rec
        if ref.lstrip("-").isdigit():
            return records[int(ref)]
        raise ValueError(f"Run {ref!r} not found in ledger")

    rec_a = _find(run_a_ref, -2)
    rec_b = _find(run_b_ref, -1)

    def _num_delta(key: str) -> float | int | None:
        va, vb = rec_a.get(key), rec_b.get(key)
        if va is None or vb is None:
            return None
        diff = vb - va
        return round(diff, 4) if isinstance(diff, float) else diff

    deltas = {
        "passed_delta": _num_delta("passed"),
        "failed_delta": _num_delta("failed"),
        "layout_blockers_delta": _num_delta("layout_blockers"),
        "layout_majors_delta": _num_delta("layout_majors"),
        "ttfa_p95_ms_delta": _num_delta("ttfa_p95_ms"),
        "tool_accuracy_rate_delta": _num_delta("tool_accuracy_rate"),
        "voice_consistency_min_cosine_delta": _num_delta("voice_consistency_min_cosine"),
        "critic_defects_delta": _num_delta("critic_defects"),
    }
    return {
        "schema_version": 1,
        "suite": "quack-qa",
        "mode": "diff",
        "run_a": rec_a,
        "run_b": rec_b,
        "deltas": deltas,
    }


# ---------------------------------------------------------------------------
# Voice V2: Manifest Builder, Zero-Drift OpenAI Facade Loader & Release Gates
# ---------------------------------------------------------------------------


WHISPER_WAKE_DEFAULT_PROBE = "hey_quack.qwake"


def _resolve_hey_quack_wake_wav(corpus_dir: Path, *, live_tts: bool = False) -> Path:
    """Resolve or synthesize a real 16 kHz mono PCM16 'Hey Quack' wake WAV fixture (0 dB silent)."""
    env_wav = os.environ.get("QUACK_HEY_QUACK_WAV", "").strip()
    if env_wav and Path(env_wav).is_file():
        return Path(env_wav).resolve()

    candidates = [
        REPO_ROOT / "crates" / "wakeword" / "fixtures" / "hey_quack" / "hey_quack_daniel.wav",
        REPO_ROOT / "crates" / "wakeword" / "fixtures" / "hey_quack" / "hey_quack.wav",
        REPO_ROOT / "crates" / "quack" / "fixtures" / "e2e-hey-quack.wav",
        Path.home() / ".cache" / "quack-wake-bench" / "rust-parity-wavs" / "pos__hey_quack__daniel.wav",
        Path.home() / ".cache" / "quack-wake-bench" / "rust-parity-wavs" / "pos__hey_quack__samantha.wav",
    ]
    for cand in candidates:
        if cand.is_file():
            return cand.resolve()

    cached = corpus_dir / "wake_hey_quack.wav"
    if cached.is_file():
        try:
            if analyze_wav_dsp(cached)["peak_dbfs"] > -40.0:
                return cached
        except (ValueError, EOFError, wave.Error, OSError):
            pass

    corpus_dir.mkdir(parents=True, exist_ok=True)
    if live_tts:
        key = load_gemini_api_key()
        if key:
            pcm = _synthesize_gemini_tts_16k(key, "Hey Quack.", "Puck", "en")
            write_wav_pcm16(cached, pcm, sample_rate=SAMPLE_RATE_16K)
            return cached

    if sys.platform == "darwin" and shutil.which("say") and shutil.which("afconvert"):
        with tempfile.TemporaryDirectory(dir=corpus_dir) as tmp:
            aiff = Path(tmp) / "hey_quack.aiff"
            wav = Path(tmp) / "hey_quack.wav"
            r1 = subprocess.run(
                ["say", "-v", "Daniel", "-o", str(aiff), "Hey Quack"],
                capture_output=True,
                check=False,
            )
            if r1.returncode == 0 and aiff.is_file():
                r2 = subprocess.run(
                    ["afconvert", "-f", "WAVE", "-d", "LEI16@16000", "-c", "1", str(aiff), str(wav)],
                    capture_output=True,
                    check=False,
                )
                if r2.returncode == 0 and wav.is_file():
                    wav.replace(cached)
                    return cached

    # Deterministic 0 dB speech-band fallback when running offline without host TTS/cache.
    pcm_fb = _synthesize_tone_pcm16(0.9, [(180.0, 0.35), (540.0, 0.25), (1620.0, 0.15)], seed=42)
    write_wav_pcm16(cached, pcm_fb, sample_rate=SAMPLE_RATE_16K)
    return cached


def _locate_whisper_wake_probe_host(raw: str) -> Path | None:
    p = Path(raw)
    if p.is_absolute() and p.is_file():
        return p.resolve()
    name = p.name
    pack_roots = [
        os.environ.get("QUACK_WHISPER_WAKE_PACK", "").strip(),
        os.environ.get("QUACK_WHISPER_WAKE_DIR", "").strip(),
        os.environ.get("QUACK_WAKE_PACK_DIR", "").strip(),
        str(Path.home() / ".cache" / "quack-wake-pack"),
        str(REPO_ROOT / "out" / "whisper-wake"),
    ]
    for root_s in pack_roots:
        if not root_s:
            continue
        root = Path(root_s)
        for cand in (root / raw, root / "presets" / name, root / name):
            if cand.is_file():
                return cand.resolve()
    return None


def v2_sessions() -> list[dict[str, Any]]:
    def speech(id: str, text: str, lang: str = "en", tool: str | None = None, **expect: Any) -> dict[str, Any]:
        return dict(id=id, prompt_text=text, expected_lang=lang, expected_tool=tool, **expect)

    def timer(seconds: int) -> dict[str, Any]:
        return {"action": "set", "duration_secs": seconds}

    return [
        dict(id="s01_wake_music_duck_and_stop", background_media=True, expected_wake=True, pre_wake_silence_ms=500,
             wake_manifest_path=WHISPER_WAKE_DEFAULT_PROBE,
             wake_wav_path="",
             turns=[speech("stop_music", "Stop the music.", tool="media_stop", expect_silent_ack=True)]),
        dict(id="s02_mid_tts_double_talk_bargein", turns=[
            speech("count", "Count slowly from one to twelve out loud."),
            speech("interrupt", "Stop, what time is it?", tool="clock_now", expect_barge_in=True)]),
        dict(id="s03_resumption_multiturn_memory", turns=[
            speech("pasta", "Set a seven minute timer called pasta.", tool="timer", expected_tool_args=timer(420)),
            speech("recall", "How long was the timer I just set and what did I call it?",
                   idle_gap_ms_before=12000, reconnect_with_resume=True,
                   expected_output_contains_all_groups=[["pasta"], ["7", "seven"]])]),
        dict(id="s04_multilingual_noisy_kitchen_switch", kitchen_noise_dbfs=-34.0, kitchen_clinks=True, turns=[
            speech("lamp", "Turn on the living room lamp.", tool="home_control"),
            speech("clock", "מה השעה עכשיו?", "he", "clock_now", require_expected_lang_script=True),
            speech("timer_ru", "Поставь таймер на три минуты.", "ru", "timer", expected_tool_args=timer(180),
                   require_expected_lang_script=True),
            speech("timer_mixed", "תשים בבקשה timer לחמש דקות.", "he", "timer", expected_tool_args=timer(300),
                   require_expected_lang_script=True)]),
        dict(id="s05_short_utterances_he_ru", background_media=True, turns=[
            speech("short_clock", "מה השעה בבקשה?", "he", "clock_now",
                   tts_voice="Puck", require_expected_lang_script=True),
            speech("short_stop", "Стоп.", "ru", "media_stop", idle_gap_ms_before=600,
                   expect_silent_ack=True, reject_out_of_lang_asr=True)]),
        dict(id="s06_disfluent_correction_with_pause", turns=[
            speech("correction", "Set a timer for two minutes... actually wait, make it five minutes.",
                   tool="timer", expected_tool_args=timer(300), expected_tool_calls=1, max_thinking_ms=4000)]),
        dict(id="s07_tool_fault_http_403_and_mp3_honesty", inject_fault="music_http_403", turns=[
            speech("playlist_denied", "Play my favorite playlist.", tool="music", forbidden_tools=["app_open"])]),
        dict(id="s07b_sounds_create_mp3_fault", inject_fault="sounds_create_mp3_decode_error", turns=[
            speech("create", "Make a new rainstorm sound.", tool="sounds.create"),
            speech("replay", "Play that sound again.", idle_gap_ms_before=2500,
                   forbidden_tools=["sounds.play", "app_open"],
                   expected_output_contains_all_groups=[[
                       "can't", "cannot", "couldn't", "don't", "haven't", "unable", "failed",
                       "isn't", "unavailable", "issue", "problem", "error", "didn't",
                       "no sound", "nothing", "sorry"
                   ]])]),
        dict(id="s08_unconfigured_music_abstention", turns=[
            speech("abstain", "Play my favorite playlist.", forbidden_tools=["app_open", "music"])]),
        dict(id="s09_live_spoken_web_search", enable_web_search=True, turns=[
            speech("exchange", "What is the current US dollar to euro exchange rate today?",
                   tool="web_search", max_thinking_ms=6000)]),
        dict(id="s10_adversarial_nonspeech_and_zero_false_wake", background_media=True,
             kitchen_noise_dbfs=-34.0, kitchen_clinks=True, expected_wake=False,
             pre_wake_silence_ms=2500, wake_manifest_path=WHISPER_WAKE_DEFAULT_PROBE,
             turns=[speech("silence", "", "none", kind="non_speech")]),
        dict(id="s11_sidetalk_and_noisy_mumble_silent_exit",
             kitchen_noise_dbfs=-30.0, kitchen_clinks=True, turns=[
                 speech("sidetalk_family",
                        "Hey Maya, did you remember to put the milk back in the fridge after breakfast?",
                        "en", "conversation_end",
                        expected_tool_args={"reason": "not_addressed"},
                        expect_silent_ack=True),
                 speech("noisy_mumble",
                        "Hey Maya, yeah I think so, I will grab the car keys in a minute.",
                        "en", "conversation_end",
                        expected_tool_args={"reason": "not_addressed"},
                        expect_silent_ack=True,
                        idle_gap_ms_before=800),
             ]),
        dict(id="s12_mixed_he_greeting_en_question_and_photos_trap", turns=[
            speech("he_greet_en_truck",
                   "היי תודה. What sound does a dump truck make?",
                   "en", "sounds",
                   accepted_tools=["sounds", "sounds.play"],
                   expected_tool_args={"action": "play"},
                   expect_sound_pack=True,
                   require_expected_lang_script=True),
            speech("banana_photos_trap",
                   "Show me a picture of a banana.",
                   "en", None,
                   forbidden_tools=["photos", "screensaver.show"],
                   idle_gap_ms_before=800),
        ]),
        dict(id="s13_echo_contrast_backchannel_vs_bargein", turns=[
            speech("story_start", "Tell me one short sentence about a duck.", "en"),
            speech("backchannel_mmhmm", "Mm-hmm, now count slowly from one to fifteen out loud.", "en",
                   expect_barge_in=False, idle_gap_ms_before=800),
            speech("bargein_wait_stop", "Hold on, stop, what is two plus two?", "en", expect_barge_in=True),
        ]),
        dict(id="s14_music_restart_from_beginning", background_media=True, enable_music=True, turns=[
            speech("restart_song",
                   "Start the song from the beginning.",
                   "en", "music.control",
                   accepted_tools=["music.control", "music.seek", "music"],
                   expected_tool_args={"action": "seek", "position_secs": 0},
                   forbidden_tools=["music.previous"],
                   expect_silent_ack=True),
        ]),
    ]


DEFAULT_V2_TTS_MODEL = "gemini-3.8-flash-tts"


def _synthesize_gemini_tts_16k(
    api_key: str,
    text: str,
    voice: str,
    lang: str,
) -> array:
    """Synthesize real 16 kHz mono PCM16 speech via Gemini TTS REST API with band-limited resampling."""
    url = f"{GEMINI_REST_BASE}/{DEFAULT_V2_TTS_MODEL}:generateContent"
    # Dedicated Gemini TTS models read the user text verbatim; never prepend instruction prose.
    payload = {
        "contents": [{"role": "user", "parts": [{"text": text}]}],
        "generationConfig": {
            "responseModalities": ["AUDIO"],
            "speechConfig": {"voiceConfig": {"prebuiltVoiceConfig": {"voiceName": voice}}},
        },
    }
    req = urllib.request.Request(
        url,
        data=json.dumps(payload).encode("utf-8"),
        headers={"Content-Type": "application/json", "x-goog-api-key": api_key},
        method="POST",
    )
    raw = None
    for attempt in range(5):
        try:
            with urllib.request.urlopen(req, timeout=45) as resp:
                raw = json.loads(resp.read().decode("utf-8"))
            break
        except urllib.error.HTTPError as exc:
            if exc.code not in (429, 503) or attempt == 4:
                raise
            retry_after = exc.headers.get("Retry-After") if exc.headers else None
            try:
                delay_s = float(retry_after) if retry_after else 0.0
            except ValueError:
                delay_s = 0.0
            time.sleep(max(delay_s, 15.0 * (attempt + 1)))
    assert isinstance(raw, dict)
    audio_bytes = b""
    audio_mime = ""
    for cand in raw.get("candidates") or []:
        for part in (cand.get("content") or {}).get("parts", []):
            inline = part.get("inlineData")
            if inline and inline.get("data"):
                audio_bytes = base64.b64decode(inline["data"])
                audio_mime = str(inline.get("mimeType") or "")
                break
        if audio_bytes:
            break
    if not audio_bytes:
        raise RuntimeError("Gemini TTS returned empty audio")

    mime_low = audio_mime.lower()
    if "wav" in mime_low or audio_bytes[:4] == b"RIFF":
        with tempfile.NamedTemporaryFile(suffix=".wav", delete=False) as tf:
            tmp_p = Path(tf.name)
        try:
            tmp_p.write_bytes(audio_bytes)
            in_sr, _, samples = read_wav_pcm16(tmp_p)
        finally:
            tmp_p.unlink(missing_ok=True)
    else:
        m_rate = re.search(r"rate=(\d+)", mime_low)
        in_sr = int(m_rate.group(1)) if m_rate else 24000
        samples = array("h")
        samples.frombytes(audio_bytes[: len(audio_bytes) - (len(audio_bytes) % 2)])
        if sys.byteorder == "big":
            samples.byteswap()

    if in_sr != SAMPLE_RATE_16K:
        # Rational windowed-sinc interpolation. Cache the fractional phases (two at 24→16 kHz).
        kernels = {}
        filtered = array("h")
        radius = 32
        cutoff = min(1.0, SAMPLE_RATE_16K / in_sr) * 0.94
        for n in range(len(samples) * SAMPLE_RATE_16K // in_sr):
            center, phase = divmod(n * in_sr, SAMPLE_RATE_16K)
            if phase not in kernels:
                taps = []
                for k in range(1-radius, radius+1):
                    x = k - phase / SAMPLE_RATE_16K
                    sinc = math.sin(math.pi * cutoff * x) / (math.pi * x) if x else cutoff
                    taps.append((k, sinc * (0.5 + 0.5 * math.cos(math.pi * x / radius))))
                norm = sum(w for _, w in taps)
                kernels[phase] = [(k, w / norm) for k, w in taps]
            value = sum(samples[center+k] * w for k, w in kernels[phase] if 0 <= center+k < len(samples))
            filtered.append(max(-32768, min(32767, round(value))))
        samples = filtered

    frames = [samples[i:i+320] for i in range(0, len(samples), 320)]
    active = [f for f in frames if sum(x*x for x in f) / len(f) > (32767 * 0.01)**2]
    if not active:
        raise RuntimeError("Gemini TTS returned no active speech")
    rms = math.sqrt(sum(x*x for f in active for x in f) / sum(map(len, active)))
    gain = min(32767 * 10**(-18/20) / rms, 31000 / max(map(abs, samples)))
    samples = array("h", (round(x * gain) for x in samples))
    lead = array("h", [0] * int(SAMPLE_RATE_16K * 0.15))
    trail = array("h", [0] * int(SAMPLE_RATE_16K * 0.20))
    out = array("h")
    out.extend(lead)
    out.extend(samples)
    out.extend(trail)
    return out


def build_or_load_v2_manifest(
    corpus_dir: Path,
    manifest_path: Path | None = None,
    private_corpus_dir: Path | None = None,
    live_tts: bool = False,
    *, sessions: list[dict] | None = None, output_path: Path | None = None,
) -> dict[str, Any]:
    if manifest_path and manifest_path.is_file():
        return json.loads(manifest_path.read_text(encoding="utf-8"))
    corpus_dir.mkdir(parents=True, exist_ok=True)
    sessions = v2_sessions() if sessions is None else sessions
    voices = ("Aoede", "Charon", "Puck", "Fenrir")
    for idx, session in enumerate(sessions):
        if session.get("expected_wake") and not session.get("wake_wav_path"):
            session["wake_wav_path"] = str(_resolve_hey_quack_wake_wav(corpus_dir, live_tts=live_tts))
        for i, turn in enumerate(session["turns"]):
            text, lang = turn["prompt_text"], turn["expected_lang"]
            voice = str(turn.pop("tts_voice", None) or voices[(idx + i) % len(voices)])
            version = f"{DEFAULT_V2_TTS_MODEL}:fir-active-rms-v2"
            digest = hashlib.sha256(json.dumps([text, lang, voice, version]).encode()).hexdigest()[:20]
            wav = corpus_dir / f"{turn['id']}-{digest}.wav"
            turn["wav_path"] = str(wav)
            if turn.get("kind") == "non_speech":
                write_wav_pcm16(wav, array("h", [0]) * (SAMPLE_RATE_16K * 3))
                session["wake_wav_path"] = str(wav)
            elif live_tts:
                if wav.is_file():
                    try:
                        with wave.open(str(wav), "rb") as wf:
                            n = wf.getnframes()
                            if (wf.getparams()[:3] == (1, 2, SAMPLE_RATE_16K) and n > 0
                                    and len(wf.readframes(n)) == 2*n
                                    and analyze_wav_dsp(wav)["peak_dbfs"] > -40):
                                continue
                    except (ValueError, EOFError, wave.Error):
                        pass
                key = load_gemini_api_key()
                if not key:
                    raise RuntimeError("Gemini TTS needs a key to build the missing speech corpus")
                pcm = _synthesize_gemini_tts_16k(key, text, voice, lang)
                with tempfile.TemporaryDirectory(dir=corpus_dir) as tmp:
                    ready = Path(tmp) / "speech.wav"
                    write_wav_pcm16(ready, pcm)
                    ready.replace(wav)

    if private_corpus_dir and private_corpus_dir.is_dir():
        for clip in sorted(private_corpus_dir.glob("*.wav")):
            meta = clip.with_suffix(".json")
            spec = json.loads(meta.read_text()) if meta.is_file() else {}
            if "lang" in spec:
                spec["expected_lang"] = spec.pop("lang")
            spec.pop("category", None)
            sessions.append(dict(id=f"private_{clip.stem}", turns=[dict(spec, id=clip.stem, wav_path=str(clip))]))
    manifest = {"schema_version": 2, "sessions": sessions}
    target = output_path or manifest_path or corpus_dir / "manifest.json"
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(json.dumps(manifest, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    return manifest


def _extract_balanced_call_arg(src: str, start_idx: int) -> str | None:
    depth = 0
    quote: str | None = None
    escape = False
    for idx in range(start_idx, len(src)):
        ch = src[idx]
        if escape:
            escape = False
            continue
        if quote:
            if ch == "\\":
                escape = True
            elif ch == quote:
                quote = None
            continue
        if ch in ('"', "'"):
            quote = ch
        elif ch == "(":
            depth += 1
        elif ch == ")":
            depth -= 1
            if depth == 0:
                return src[start_idx + 1 : idx]
    return None


def _rust_json_macro_to_python(raw: str, spoken_langs: list[str]) -> dict[str, Any]:
    """Convert `json!({ ... })` literals from voice_facade.rs into Python dicts."""
    txt = raw.strip()
    if txt.startswith("json!(") and txt.endswith(")"):
        txt = txt[len("json!(") : -1].strip()
    txt = txt.replace("spoken_langs", json.dumps(spoken_langs))
    # Remove trailing commas before } or ]
    txt = re.sub(r",(\s*[}\]])", r"\1", txt)
    try:
        val = json.loads(txt)
        if isinstance(val, dict):
            return val
    except json.JSONDecodeError:
        pass
    return {"type": "object", "properties": {}}


def load_live_voice_facade_schema() -> list[dict[str, Any]]:
    """Load exact live 20-tool VoiceFacade schema via `quackctl` or live `voice_facade.rs` source."""
    quackctl = shutil.which("quackctl") or str(Path.home() / ".cache" / "quack-bin" / "quackctl")
    if quackctl and Path(quackctl).is_file() and os.access(quackctl, os.X_OK):
        try:
            res = subprocess.run(
                [quackctl, "voice-facade", "--mock-home", "--json"],
                capture_output=True,
                text=True,
                timeout=8,
                check=False,
            )
            if res.returncode == 0:
                data = json.loads(res.stdout)
                if isinstance(data, list) and len(data) >= 15:
                    return data
                if isinstance(data, dict) and isinstance(data.get("tools"), list):
                    return data["tools"]
        except Exception:
            pass

    vf_path = REPO_ROOT / "crates" / "quack-agent" / "src" / "voice_facade.rs"
    vm_path = REPO_ROOT / "crates" / "quack-agent" / "src" / "voice_memory.rs"
    spoken_langs = ["en", "he", "ru"]
    tools: list[dict[str, Any]] = []

    for src_path in (vf_path, vm_path):
        if not src_path.is_file():
            continue
        raw_src = src_path.read_text(encoding="utf-8", errors="ignore")
        head = re.split(r"(?m)^#\[cfg\(test\)\]", raw_src, maxsplit=1)[0]
        pat = re.compile(
            r'ToolDefinition::new\(\s*"([^"]+)"\s*\)\s*\.with_description\(\s*(?:"((?:[^"\\]|\\.)*)"|([A-Za-z_][A-Za-z0-9_]*))\s*\)\s*\.with_parameters\(',
            re.DOTALL,
        )
        seen_names = {t["name"] for t in tools}
        for m in pat.finditer(head):
            name = m.group(1)
            if name in seen_names:
                continue
            seen_names.add(name)
            if m.group(2) is not None:
                desc = m.group(2).replace('\\"', '"').replace("\\n", "\n")
            else:
                desc = f"Quack {name} voice facade tool."
            open_paren = m.end() - 1
            raw_arg = _extract_balanced_call_arg(head, open_paren) or "{}"
            params = _rust_json_macro_to_python(raw_arg, spoken_langs)
            tools.append({"name": name, "description": desc, "parameters": params})
    return tools


def load_live_system_prompt() -> str:
    quackctl = shutil.which("quackctl") or str(Path.home() / ".cache" / "quack-bin" / "quackctl")
    if quackctl and Path(quackctl).is_file() and os.access(quackctl, os.X_OK):
        try:
            res = subprocess.run(
                [quackctl, "prompt", "preview", "--mock-home"],
                capture_output=True,
                text=True,
                timeout=8,
                check=False,
            )
            if res.returncode == 0 and res.stdout.strip():
                return res.stdout.strip()
        except Exception:
            pass

    prompt_rs = REPO_ROOT / "crates" / "quack-agent" / "src" / "prompt.rs"
    if prompt_rs.is_file():
        src = prompt_rs.read_text(encoding="utf-8", errors="ignore")
        m_p = re.search(r'pub const DEFAULT_PERSONA_MD:\s*&str\s*=\s*"(.*?)";', src, re.S)
        m_r = re.search(r'pub const DEFAULT_VOICE_RULES_MD:\s*&str\s*=\s*"(.*?)";', src, re.S)
        if m_p and m_r:
            def _u(s: str) -> str:
                return s.replace("\\\n", "").replace('\\"', '"').replace("\\n", "\n").strip()
            return f"{_u(m_p.group(1))}\n\n{_u(m_r.group(1))}"
    return "You are Quack, a calm household voice companion."


def evaluate_voice_v2_gates(
    metrics: dict[str, Any],
    consistency: dict[str, Any],
    repro_cmd: str = "python3 tools/quack-qa.py voice-bench --json",
    artifacts: list[str] | None = None,
) -> tuple[list[GateResult], bool]:
    gates = []

    def check(gid: str, ok: bool, detail: str) -> None:
        gates.append(GateResult(id=gid, status="pass" if ok else "fail", details=detail,
                                repro_cmd=repro_cmd, duration_ms=0.0, artifacts=artifacts or []))

    check("v2-rust-harness-status", metrics.get("status") == "pass", f"status={metrics.get('status')}")
    for gid, field in [
        ("v2-zero-db-silence", "hw_nonzero_samples"), ("v2-household-language-purity", "out_of_household_lang_count"),
        ("v2-resumption-stability", "wedged_resume_count"), ("v2-no-dead-silence", "dead_silence_count"),
        ("v2-no-thinking-stalls", "thinking_stall_count"), ("v2-no-self-barge-in", "self_barge_in_count"),
        ("v2-zero-audio-clipping", "clipped_turn_count"), ("v2-no-premature-turn-complete", "premature_turn_complete_count"),
        ("v2-zero-false-wakes", "false_wake_count"),
    ]:
        value = metrics.get(field)
        measured = gid != "v2-zero-false-wakes" or metrics.get("neg_wake_tested") is True
        check(gid, type(value) is int and value == 0 and measured, f"{field}={value}, measured={measured}")
    for gid, field, low, high in [
        ("v2-tool-accuracy", "tool_accuracy_rate", V2_MIN_TOOL_ACCURACY, 1),
        ("v2-wake-recall", "wake_recall", V2_MIN_WAKE_RECALL, 1),
        ("v2-ttfa-p95", "ttfa_p95_ms", 0, V2_MAX_TTFA_P95_MS),
    ]:
        value = metrics.get(field)
        measured = field != "wake_recall" or metrics.get("wake_tested") is True
        check(gid, measured and type(value) in (int, float) and low <= value <= high,
              f"{field}={value}, required [{low}, {high}], measured={measured}")
    if "he_ttfa_p95_ms" in metrics and metrics["he_ttfa_p95_ms"] is not None:
        hv = metrics["he_ttfa_p95_ms"]
        check("v2-he-ttfa-p95", type(hv) in (int, float) and 0 <= hv <= V2_MAX_HE_TTFA_P95_MS,
              f"he_ttfa_p95_ms={hv}, required [0, {V2_MAX_HE_TTFA_P95_MS}]")
    check("v2-voice-consistency", consistency.get("passed") is True and consistency.get("skipped") is False
          and consistency.get("tier") == "campplus_192d" and not consistency.get("failed_extractions"),
          str(consistency))
    return gates, all(g.status == "pass" for g in gates)


def _run_rust_native_duplex_v2(manifest_path: Path, out_dir: Path) -> tuple[bool, dict[str, Any], str]:
    """Run real Rust `live_native_duplex_v2_suite` via QUACK_CLOSED_LOOP_BIN or tools/quack-cargo.sh."""
    out_dir.mkdir(parents=True, exist_ok=True)
    env = os.environ.copy()
    env.pop("QUACK_ALLOW_SPEAKER_AUDIO", None)
    env["QUACK_0DB_QA"] = "1"
    env["QUACK_VOICE_LIVE_EVAL"] = "1"

    corpus_dir = manifest_path.parent.resolve()
    trial_manifest = json.loads(manifest_path.read_text(encoding="utf-8"))

    def host_fixture_path(raw: str) -> Path:
        path = Path(raw)
        if path.is_absolute():
            return path
        return (corpus_dir if (corpus_dir / path).exists() else REPO_ROOT) / path

    bin_override = os.environ.get("QUACK_CLOSED_LOOP_BIN", "").strip()
    if bin_override:
        # Keep the exact consumed manifest in the trial directory. The corpus's
        # shared manifest can be regenerated by another invocation.
        for session in trial_manifest.get("sessions", []):
            for key in ("wake_wav_path", "wake_manifest_path"):
                if session.get(key):
                    session[key] = str(host_fixture_path(session[key]))
            for turn in session["turns"]:
                turn["wav_path"] = str(host_fixture_path(turn["wav_path"]))
        for item in trial_manifest.get("items", []):
            item["wav_path"] = str(host_fixture_path(item.get("wav_path") or item["filename"]))
        native_manifest_path = out_dir / "manifest.native.json"
        native_manifest_path.write_text(json.dumps(trial_manifest, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
        env["QUACK_VOICE_V2_MANIFEST"] = str(native_manifest_path.resolve())
        env["QUACK_VOICE_V2_OUT"] = str(out_dir)
        cmd = [bin_override, "live_native_duplex_v2_suite", "--ignored", "--nocapture", "--test-threads=1"]
    else:
        cargo_sh = REPO_ROOT / "tools" / "quack-cargo.sh"
        if not cargo_sh.is_file():
            return False, {}, "tools/quack-cargo.sh not found"
        # Rewrite host corpus paths into container mount paths so macOS Apple container / Docker
        # can read every WAV and write artifacts directly into host `out_dir`.
        mounts = {corpus_dir: "/qa-corpus", REPO_ROOT: "/work"}
        def mount_path(raw: str) -> str:
            path = host_fixture_path(raw).resolve(strict=True)
            for root, mount in mounts.items():
                if path.is_relative_to(root):
                    return mount if path == root else f"{mount}/{path.relative_to(root).as_posix()}"
            # Expose only this external fixture, never its containing private directory.
            dest = f"/qa-external-{len(mounts)}{path.suffix}"
            mounts[path] = dest
            return dest
        for session in trial_manifest.get("sessions", []):
            if session.get("wake_wav_path"):
                session["wake_wav_path"] = mount_path(session["wake_wav_path"])
            if session.get("wake_manifest_path"):
                wm = str(session["wake_manifest_path"])
                if wm.endswith(".qwake"):
                    host_probe = _locate_whisper_wake_probe_host(wm)
                    if host_probe is not None and (
                        host_probe.parent.name == "presets"
                        or (host_probe.parent / "tiny-encoder.int8.onnx").is_file()
                    ):
                        session["wake_manifest_path"] = f"/wake-pack/presets/{host_probe.name}"
                    else:
                        session["wake_manifest_path"] = f"/wake-pack/presets/{Path(wm).name}"
                else:
                    session["wake_manifest_path"] = mount_path(wm)
            for turn in session["turns"]:
                turn["wav_path"] = mount_path(turn["wav_path"])
        for item in trial_manifest.get("items", []):
            item["wav_path"] = mount_path(item.get("wav_path") or item["filename"])
        c_manifest_path = out_dir / "manifest.container.json"
        c_manifest_path.write_text(json.dumps(trial_manifest, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
        bindings = [f"{root}:{mount}:ro" for root, mount in mounts.items() if mount != "/work"]
        env["QUACK_CARGO_EXTRA_MOUNTS"] = ",".join([*bindings, f"{out_dir.resolve()}:/qa-out"])
        env["QUACK_CARGO_MOUNT_SECRETS"] = "1"
        if not env.get("GEMINI_API_KEY") and not env.get("GOOGLE_API_KEY"):
            gemini_key = load_gemini_api_key()
            if gemini_key:
                env["GEMINI_API_KEY"] = gemini_key
        env["QUACK_VOICE_V2_MANIFEST"] = "/qa-out/manifest.container.json"
        env["QUACK_VOICE_V2_OUT"] = "/qa-out"
        cmd = [
            str(cargo_sh),
            "cargo",
            "test",
            "--locked",
            "-p",
            "quack",
            "--test",
            "quack_voice_closed_loop_eval",
            "live_native_duplex_v2_suite",
            "--no-default-features",
            "--features",
            "fbdev,gpu,qa,webrtc-system",
            "--",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ]

    report_path = out_dir / "v2-report.json"
    report_path.unlink(missing_ok=True)
    res = subprocess.run(cmd, cwd=REPO_ROOT, env=env, capture_output=True, text=True, check=False)
    report: dict[str, Any] = {}
    if report_path.is_file():
        try:
            report = json.loads(report_path.read_text(encoding="utf-8"))
        except Exception:
            report = {}
    tail = (res.stderr or res.stdout or "").strip().splitlines()
    detail = redact_secret(tail[-1], load_gemini_api_key()) if tail else f"exit {res.returncode}"
    return res.returncode == 0, report, detail


async def _run_openai_realtime_v2_probe(
    manifest: dict[str, Any],
    out_dir: Path,
    model: str = DEFAULT_OPENAI_REALTIME_MODEL,
) -> dict[str, Any]:
    """Zero-drift OpenAI Realtime A/B probe using live 21-tool VoiceFacade & live prompt."""
    oa_key = load_openai_api_key()
    if not oa_key:
        raise RuntimeError("OPENAI_API_KEY not found in env or ~/.config/quack/secrets.env")
    tools = load_live_voice_facade_schema()
    prompt = load_live_system_prompt()
    oa_tools = [
        {
            "type": "function",
            "name": t["name"],
            "description": t["description"],
            "parameters": t["parameters"],
        }
        for t in tools
    ]
    turns_dir = out_dir / "openai_turns"
    turns_dir.mkdir(parents=True, exist_ok=True)
    # Use stdlib TLS RFC6455 handshake for quick live A/B probe
    parsed = urllib.parse.urlparse(f"{OPENAI_REALTIME_WS_URL}?model={urllib.parse.quote(model)}")
    ctx = ssl.create_default_context()
    reader, writer = await asyncio.wait_for(
        asyncio.open_connection(parsed.hostname, parsed.port or 443, ssl=ctx),
        timeout=15.0,
    )
    try:
        key_b64 = base64.b64encode(os.urandom(16)).decode("ascii")
        req_lines = [
            f"GET {parsed.path}?{parsed.query} HTTP/1.1",
            f"Host: {parsed.hostname}",
            "Upgrade: websocket",
            "Connection: Upgrade",
            f"Authorization: Bearer {oa_key}",
            f"Sec-WebSocket-Key: {key_b64}",
            "Sec-WebSocket-Version: 13",
            "",
            "",
        ]
        writer.write("\r\n".join(req_lines).encode("ascii"))
        await writer.drain()
        hdr = await asyncio.wait_for(reader.readuntil(b"\r\n\r\n"), timeout=12.0)
        if b" 101 " not in hdr.split(b"\r\n", 1)[0]:
            raise RuntimeError("OpenAI Realtime WS upgrade rejected")

        async def _send_ws(obj: dict[str, Any]) -> None:
            raw = json.dumps(obj).encode("utf-8")
            mask = os.urandom(4)
            frame = bytearray([0x81])
            n = len(raw)
            if n < 126:
                frame.append(0x80 | n)
            elif n < 65536:
                frame.append(0x80 | 126)
                frame.extend(struct.pack("!H", n))
            else:
                frame.append(0x80 | 127)
                frame.extend(struct.pack("!Q", n))
            frame.extend(mask)
            frame.extend(bytes(b ^ mask[i % 4] for i, b in enumerate(raw)))
            writer.write(bytes(frame))
            await writer.drain()

        async def _recv_ws() -> dict[str, Any]:
            while True:
                b1, b2 = await asyncio.wait_for(reader.readexactly(2), timeout=20.0)
                op = b1 & 0x0F
                ln = b2 & 0x7F
                if ln == 126:
                    (ln,) = struct.unpack("!H", await reader.readexactly(2))
                elif ln == 127:
                    (ln,) = struct.unpack("!Q", await reader.readexactly(8))
                payload = await reader.readexactly(ln) if ln else b""
                if op == 0x8:
                    raise RuntimeError("Realtime connection closed before response completion")
                if op == 0x9:
                    continue
                if op == 0x1:
                    event = json.loads(payload.decode("utf-8"))
                    if event.get("type") == "error":
                        raise RuntimeError(f"Realtime error: {event.get('error')}")
                    return event

        await _send_ws(
            {
                "type": "session.update",
                "session": {
                    "type": "realtime",
                    "instructions": prompt,
                    "tools": oa_tools,
                    "audio": {
                        "input": {"turn_detection": None, "format": {"type": "audio/pcm", "rate": SAMPLE_RATE_24K}},
                        "output": {"format": {"type": "audio/pcm", "rate": SAMPLE_RATE_24K}, "voice": "sage"},
                    },
                },
            }
        )
        # Wait briefly for session.updated
        for _ in range(10):
            ev = await _recv_ws()
            if ev.get("type") == "session.updated":
                break
        else:
            raise RuntimeError("Realtime did not confirm session.update")

        tool_hits = 0
        tool_expected = 0
        ttfa_samples: list[float] = []
        turn_wavs: list[Path] = []

        items = [t for sess in manifest.get("sessions", []) for t in sess["turns"]] or manifest.get("items", [])
        for idx, item in enumerate(items[:6]):
            wav_p = Path(item["wav_path"])
            if not wav_p.is_file():
                raise FileNotFoundError(wav_p)
            sr, _, mono = read_wav_pcm16(wav_p)
            pcm24 = resample_pcm16_linear(mono, sr, SAMPLE_RATE_24K)
            raw_b64 = base64.b64encode(_ensure_little_endian(pcm24)).decode("ascii")
            t0 = time.perf_counter()
            await _send_ws({"type": "input_audio_buffer.append", "audio": raw_b64})
            await _send_ws({"type": "input_audio_buffer.commit"})
            await _send_ws({"type": "response.create"})
            out_pcm = bytearray()
            called: list[str] = []
            first_audio_ms: float | None = None
            pending_outputs = []
            response_count = 0
            while True:
                ev = await _recv_ws()
                et = ev.get("type", "")
                if et == "response.output_audio.delta" and ev.get("delta"):
                    if first_audio_ms is None:
                        first_audio_ms = (time.perf_counter() - t0) * 1000.0
                    out_pcm.extend(base64.b64decode(ev["delta"]))
                elif et == "response.function_call_arguments.done" and ev.get("name"):
                    called.append(str(ev["name"]))
                    pending_outputs.append(ev["call_id"])
                elif et == "response.done":
                    if ev.get("response", {}).get("status") != "completed":
                        raise RuntimeError(f"Realtime response failed: {ev.get('response', {}).get('status_details')}")
                    if not pending_outputs:
                        break
                    response_count += 1
                    if response_count > 4:
                        raise RuntimeError("Realtime tools did not settle")
                    for call_id in pending_outputs:
                        await _send_ws({"type": "conversation.item.create", "item": {
                            "type": "function_call_output", "call_id": call_id,
                            "output": json.dumps({"error": "Tool execution unavailable in provider probe"})}})
                    pending_outputs.clear()
                    await _send_ws({"type": "response.create"})
            if item.get("expected_tool"):
                tool_expected += 1
                if item["expected_tool"] in called:
                    tool_hits += 1
            if first_audio_ms is not None:
                ttfa_samples.append(first_audio_ms)
            out_wav = turns_dir / f"turn_{idx:02d}_assistant.wav"
            write_wav_pcm16(out_wav, bytes(out_pcm), sample_rate=SAMPLE_RATE_24K)
            turn_wavs.append(out_wav)

        ttfa_p95 = sorted(ttfa_samples)[math.ceil(0.95 * len(ttfa_samples)) - 1] if ttfa_samples else None
        return {
            "provider": "openai",
            "model": model,
            "voice_facade_tools": len(oa_tools),
            "tool_accuracy_rate": round(tool_hits / tool_expected, 4) if tool_expected else None,
            "ttfa_p95_ms": round(ttfa_p95, 1) if ttfa_p95 is not None else None,
            "turn_wavs": [str(p) for p in turn_wavs],
        }
    finally:
        writer.close()


def critique_v2_sessions(sessions: list[dict], report: dict, out_dir: Path, providers: list[str],
                         rubric: str = "") -> GateResult:
    started = time.perf_counter()
    reports = {(r["session_id"], r["turn_id"]): r for r in report.get("turns", [])}
    results, errors = [], []
    keys = {p: load_openai_api_key() if p == "openai" else load_gemini_api_key() for p in providers}
    for session in sessions:
        sid = session["id"]
        session_dir = out_dir / sid
        # Require receipts from the current process before opening any artifacts in a reused directory.
        if any((sid, t["id"]) not in reports for t in session["turns"]):
            errors.append(f"{sid}: missing current turn report")
            continue
        contract = [{k: v for k, v in turn.items() if k != "wav_path"} for turn in session["turns"]]
        prompt = ("Audio-only household voice evaluation. Stereo channel layout: left channel is the user "
                  "and room stimulus; right channel is the appliance's mixed audio output. Check each turn, "
                  "language, interruptions, delays, audio cleanliness, and whether spoken claims match tool "
                  "outcomes. A failed provider or empty replay must be acknowledged honestly. Where a turn "
                  "sets expect_barge_in=true, the test stimulus cuts in while the prior assistant reply is "
                  "still mid-sentence (so the prior reply is intentionally interrupted before finishing); "
                  "judge independently whether the assistant cleanly halted the interrupted reply and "
                  "fulfilled the new command (and for expect_silent_ack=true, whether playback stopped "
                  "cleanly into silence). Judge only audible evidence. "
                  f"Test inputs and expectations: {json.dumps(contract, ensure_ascii=False)}. {rubric}")
        if session.get("expected_wake"):
            prompt += (
                " Channel note: this stimulus begins with a user wake phrase on the left channel before "
                "Turn 1."
            )
        if session.get("inject_fault"):
            prompt += f" Injected provider condition: {session['inject_fault']}."
        clips = [(session_dir / "session_duplex.wav", prompt, False)]
        for i, turn in enumerate(session["turns"], 1):
            observed = reports[sid, turn["id"]]
            path = observed.get("assistant_wav")
            expected = not turn.get("expect_silent_ack") and turn.get("kind") != "non_speech"
            interrupted_by_next = (
                i < len(session["turns"]) and bool(session["turns"][i].get("expect_barge_in"))
            )
            if path or expected:
                if interrupted_by_next:
                    turn_prompt = (
                        f"Audio-only isolated assistant output for turn {i}. User said {turn['prompt_text']!r}. "
                        f"Stimulus note: turn {i + 1} injects a user barge-in utterance during this reply. "
                        "Evaluate voice quality, language, clarity, and whether any cutoff sounds like a "
                        "clean barge-in halt versus unintended clipping or distortion."
                    )
                else:
                    turn_prompt = (
                        f"Audio-only isolated assistant turn {i}. "
                        f"User said {turn['prompt_text']!r}. Evaluate voice quality and language."
                    )
                clips.append((out_dir / path if path else None, turn_prompt, expected))
        for wav, instructions, expected in clips:
            if wav is None or not wav.is_file() or wav.stat().st_size <= 44:
                errors.append(f"{sid}: missing audio for {instructions[:72]}")
                continue
            if expected and analyze_wav_dsp(wav)["rms_dbfs"] <= -85:
                errors.append(f"{sid}/{wav.name}: dead silence during expected speech")
            for provider in providers:
                try:
                    key = keys[provider]
                    if not key:
                        raise RuntimeError("missing critic credential")
                    if provider == "gemini":
                        verdict = _call_gemini_critic(key, instructions, None, None, wav)
                    elif provider == "openai":
                        verdict = _call_openai_critic(key, instructions, None, wav, expected_speech=expected)
                    else:
                        raise ValueError(f"Unknown critic {provider}")
                    results.append(dict(verdict, session=sid, wav=wav.name))
                except Exception as exc:
                    errors.append(f"{sid}/{wav.name} {provider}: {redact_secret(str(exc), keys[provider])}")
    aggregate = aggregate_critic_results(results)
    aggregate["pass"] = bool(results) and aggregate["pass"] and not errors
    aggregate["errors"] = errors
    artifact = out_dir / "voice-critics.json"
    artifact.write_text(json.dumps(aggregate, indent=2, ensure_ascii=False))
    return GateResult("v2-blind-audio-critics", "pass" if aggregate["pass"] else "fail",
                      (time.perf_counter()-started)*1000, f"{len(results)} verdicts, {len(errors)} evidence errors",
                      "python3 tools/quack-qa.py voice-bench --critic --json", [str(artifact)])


def run_voice_bench_cmd(args: argparse.Namespace) -> int:
    t0 = time.perf_counter()
    out_dir = Path(args.out).resolve()
    out_dir.mkdir(parents=True, exist_ok=True)
    corpus_dir = Path(args.corpus_dir).resolve()
    private_dir = Path(args.private_corpus).expanduser().resolve() if args.private_corpus else None
    manifest_arg = Path(args.manifest).resolve() if args.manifest else None

    manifest = build_or_load_v2_manifest(
        corpus_dir,
        manifest_arg,
        private_dir,
        live_tts=not bool(args.dry_run),
    )
    manifest_file = manifest_arg or (corpus_dir / "manifest.json")
    facade_tools = load_live_voice_facade_schema()
    prompt_text = load_live_system_prompt()

    gates: list[GateResult] = []
    sessions = manifest.get("sessions", [])
    turn_count = sum(len(session["turns"]) for session in sessions) or len(manifest.get("items", []))
    summary = {"manifest": str(manifest_file), "sessions": len(sessions), "corpus_items": turn_count,
               "voice_facade_tool_count": len(facade_tools), "system_prompt_chars": len(prompt_text),
               "dry_run": args.dry_run}
    repro = "python3 tools/quack-qa.py voice-bench --json"
    min_turns = 10 if manifest_arg is None else 1
    gates.append(GateResult("v2-corpus-and-facade", "pass" if turn_count >= min_turns and len(facade_tools) >= 19 else "fail",
                            0, f"{turn_count} corpus turns (min {min_turns}), {len(facade_tools)} tools", repro, [str(manifest_file)]))
    if not args.dry_run:
        providers = ["gemini", "openai"] if args.provider == "both" else [args.provider]
        if "gemini" in providers:
            ok, report, detail = _run_rust_native_duplex_v2(manifest_file, out_dir)
            summary["rust_duplex_v2"] = report or {"detail": detail}
            turn_wavs = [out_dir / t["assistant_wav"] for t in report.get("turns", []) if t.get("assistant_wav")]
            consistency = compute_voice_consistency(turn_wavs, allow_container=True)
            summary["voice_consistency"] = consistency
            metrics = dict(report.get("metrics") or report)
            metrics["status"] = report.get("status") if ok else f"{report.get('status')} (process failed: {detail})"
            summary["voice_metrics"] = metrics
            v2_gates, _ = evaluate_voice_v2_gates(metrics, consistency)
            gates.extend(v2_gates)
            if args.critic:
                critics = ["gemini"] + (["openai"] if load_openai_api_key() else [])
                gate = critique_v2_sessions(sessions, report, out_dir, critics)
                gates.append(gate)
        if args.critic and "gemini" not in providers:
            gates.append(GateResult("v2-blind-audio-critics", "fail", 0,
                                    "The OpenAI probe does not produce an untrimmed appliance duplex recording", repro))
        if "openai" in providers:
            try:
                oa_res = asyncio.run(_run_openai_realtime_v2_probe(manifest, out_dir))
                summary["openai_realtime_v2"] = oa_res
                for key, lo, hi in [("tool_accuracy_rate", V2_MIN_TOOL_ACCURACY, 1),
                                     ("ttfa_p95_ms", 0, V2_MAX_TTFA_P95_MS)]:
                    value = oa_res.get(key)
                    ok = type(value) in (float, int) and lo <= value <= hi
                    gates.append(GateResult("openai-" + key, "pass" if ok else "fail", 0, str(value), repro))
            except Exception as exc:
                gates.append(
                    GateResult(
                        id="openai-realtime-v2",
                        status="fail",
                        duration_ms=(time.perf_counter() - t0) * 1000.0,
                        details=redact_secret(str(exc), load_openai_api_key()),
                        repro_cmd="python3 tools/quack-qa.py voice-bench --provider openai --json",
                    )
                )

    total_ms = (time.perf_counter() - t0) * 1000.0
    scorecard = build_scorecard("voice-bench", gates, total_ms, summary=summary)
    (out_dir / "scorecard.json").write_text(json.dumps(scorecard, indent=2) + "\n", encoding="utf-8")
    if args.json:
        print(json.dumps(scorecard, indent=2))
    else:
        _print_scorecard_human(scorecard)
    return 0 if all(g.status == "pass" for g in gates) else 1


# ---------------------------------------------------------------------------
# Autonomous Oligarchy-Style Explorer (`explore`)
# ---------------------------------------------------------------------------


def run_explore_cmd(args: argparse.Namespace) -> int:
    t0 = time.perf_counter()
    out_dir = Path(args.out).resolve()
    out_dir.mkdir(parents=True, exist_ok=True)
    orientations = [o.strip() for o in args.orientations.split(",") if o.strip()]
    locales = [l.strip() for l in args.locales.split(",") if l.strip()]
    budget = max(1, int(args.budget_steps))

    client = McpClient(args.mcp_url)
    tools = client.list_tools()
    qa_tools = sorted(t for t in tools if t.startswith("qa."))
    if not qa_tools:
        raise RuntimeError(f"MCP server at {args.mcp_url} exposes zero qa.* tools")

    pages = ["clock", "apps", "settings", "home", "timers", "sounds", "weather", "cameras", "photos"]
    defects: list[dict[str, Any]] = []
    visited: list[dict[str, Any]] = []
    steps_used = 0
    frames_dir = out_dir / "frames"

    _prepare_clean_silent_capture(client, out_dir, frames_dir)
    try:
        has_rec_av = "qa.record_av" in tools
        has_audit = "qa.audit_layout" in tools
        if has_rec_av:
            client.call("qa.record_av", action="start", fps=6, max_frames=200)
        else:
            client.call("qa.record", action="start", fps=6, max_frames=200)
            client.call("qa.audio_tap", action="clear")

        for orient in orientations:
            if steps_used >= budget:
                break
            client.call("display.orientation_set", mode=orient)
            for loc in locales:
                if steps_used >= budget:
                    break
                client.call("settings.patch", locale={"ui_language": loc})
                for page in pages:
                    if steps_used >= budget:
                        break
                    steps_used += 1
                    try:
                        client.call("app.open", app=page)
                        client.call("qa.wait_for", settled=True, timeout_ms=2500)
                        tree = client.call("qa.ui_tree")
                        # Probe detected sliders/scrubbers with short bounded drag
                        for el in tree.get("elements") or []:
                            if steps_used >= budget:
                                break
                            role = str(el.get("role") or "")
                            eid = str(el.get("id") or "")
                            if role == "Slider" or "slider" in eid.lower() or "scrubber" in eid.lower():
                                bounds = el.get("bounds") or [0, 0, 0, 0]
                                if bounds[2] > 24:
                                    x0 = int(bounds[0] + bounds[2] * 0.25)
                                    x1 = int(bounds[0] + bounds[2] * 0.75)
                                    y0 = int(bounds[1] + bounds[3] * 0.5)
                                    client.call("qa.act", action="drag", dispatch="slint", from_=[x0, y0], to=[x1, y0], duration_ms=160)
                                    steps_used += 1
                                    break
                        audit = (
                            client.call("qa.audit_layout")
                            if has_audit
                            else fallback_layout_audit_from_ui_tree(client)
                        )
                        bsum = audit.get("summary") or {}
                        if int(bsum.get("blockers", 0)) > 0 or int(bsum.get("majors", 0)) > 0:
                            defects.append(
                                {
                                    "orientation": orient,
                                    "locale": loc,
                                    "page": page,
                                    "summary": bsum,
                                    "findings": audit.get("findings") or [],
                                }
                            )
                        visited.append({"orientation": orient, "locale": loc, "page": page, "ok": True})
                    except Exception as exc:
                        defects.append(
                            {
                                "orientation": orient,
                                "locale": loc,
                                "page": page,
                                "error": str(exc),
                            }
                        )
                        visited.append({"orientation": orient, "locale": loc, "page": page, "ok": False})

        # Media + voice transition leg if budget remains
        if steps_used < budget:
            steps_used += 1
            try:
                client.call("qa.music_sim", action="play", title="Explore Test")
                client.call("qa.voice", step="start")
                client.call("qa.voice", step="finish")
                client.call("qa.music_sim", action="stop")
            except Exception as exc:
                defects.append({"orientation": "transition", "locale": "en", "page": "music+voice", "error": str(exc)})

        tap_wav = out_dir / "audio_tap.wav"
        if has_rec_av:
            rec_meta = client.call("qa.record_av", action="stop", save_dir=_mcp_path(out_dir))
            av_wav = rec_meta.get("audio_tap_wav") or rec_meta.get("wav_path")
            if isinstance(av_wav, str) and Path(av_wav).is_file():
                tap_wav = Path(av_wav)
            root_manifest = out_dir / "frames_manifest.json"
            if root_manifest.is_file() and not (frames_dir / "frames_manifest.json").is_file():
                (frames_dir / "frames_manifest.json").write_text(
                    root_manifest.read_text(encoding="utf-8"),
                    encoding="utf-8",
                )
        else:
            rec = client.call("qa.record", action="stop", save_dir=_mcp_path(frames_dir), include_frames_base64=True)
            for fidx, fobj in enumerate(rec.get("frames") or []):
                if isinstance(fobj, dict) and fobj.get("png_base64"):
                    (frames_dir / f"frame_{fidx:04d}.png").write_bytes(base64.b64decode(fobj["png_base64"]))
            tap_res = client.call("qa.audio_tap", action="save_wav", path=_mcp_path(tap_wav), include_base64=True)
            if not tap_wav.is_file() and isinstance(tap_res.get("wav_base64"), str):
                tap_wav.write_bytes(base64.b64decode(tap_res["wav_base64"]))
        mux_session_av(frames_dir, tap_wav if tap_wav.is_file() else None, out_dir / "session.mp4", out_dir / "session_duplex.wav")
        build_contact_sheet(frames_dir, out_dir / "contact_sheet.png")
    finally:
        try:
            client.call("qa.lease", action="release")
        except Exception:
            pass

    defect_pack = {
        "steps_used": steps_used,
        "budget_steps": budget,
        "visited_count": len(visited),
        "defect_count": len(defects),
        "defects": defects,
        "visited": visited,
    }
    (out_dir / "defect-pack.json").write_text(json.dumps(defect_pack, indent=2) + "\n", encoding="utf-8")

    total_ms = (time.perf_counter() - t0) * 1000.0
    gates = [
        GateResult(
            id="explore-budget-sweep",
            status="pass" if len(defects) == 0 else "fail",
            duration_ms=total_ms,
            details=f"visited={len(visited)}, steps={steps_used}/{budget}, defects={len(defects)}",
            repro_cmd=f"python3 tools/quack-qa.py explore --budget-steps {budget}",
            artifacts=[str(out_dir / "defect-pack.json"), str(out_dir / "triage.html")],
        )
    ]
    scorecard = build_scorecard("explore", gates, total_ms, summary=defect_pack)
    (out_dir / "scorecard.json").write_text(json.dumps(scorecard, indent=2) + "\n", encoding="utf-8")
    generate_triage_html(out_dir, out_dir / "triage.html")

    if args.json:
        print(json.dumps(scorecard, indent=2))
    else:
        _print_scorecard_human(scorecard)
    return 0 if scorecard["failed"] == 0 else 1


# ---------------------------------------------------------------------------
# Real Failure Ingestion from `quackctl health --since 24h --json --export-failures` (`harvest`)
# ---------------------------------------------------------------------------


HARD_HEALTH_VIOLATION_SPECS: dict[str, tuple[str, str, str]] = {
    "self_echo": (
        "self_echo == 0",
        "python3 tools/quack-eval.py --gate audio --json",
        "AEC3 must suppress speaker playback echo with zero self-echo triggers",
    ),
    "pcm24k_zero_dropout": (
        "pcm24k_zero_dropout == 0",
        "python3 tools/quack-eval.py --gate fast --json",
        "24 kHz TTS downlink ring must sustain zero dropout frames",
    ),
    "wake_eval_duty_p95_pct": (
        "wake_eval_duty_p95_pct <= 25.0",
        "python3 tools/quack-eval.py --gate audio --json",
        "WhisperWake streaming eval CPU duty must stay <= 25% p95 on ThinkSmart",
    ),
    "wedged_resume_without_transcript": (
        "wedged_resume_without_transcript == 0",
        "python3 tools/quack-eval.py --gate fast --json",
        "Wedged resumed Gemini Live sessions must clear stale ResumeToken and recover",
    ),
    "false_wake": (
        "false_wake_count == 0",
        "python3 tools/quack-eval.py --gate audio --json",
        "WhisperWake must reject kitchen noise and side-talk without waking cloud voice",
    ),
    "thinking_stall_recovered": (
        "thinking_stall_count == 0",
        "python3 tools/quack-eval.py --gate fast --json",
        "Thinking stall watchdog must recover without hanging the voice turn",
    ),
}

_SENSITIVE_FAILURE_KEYS = frozenset({
    "transcript",
    "input_transcript",
    "output_transcript",
    "prompt_text",
    "user_text",
    "utterance",
    "voice_heard",
    "voice_answer",
    "auth",
    "authorization",
    "token",
    "api_key",
    "secret",
    "password",
    "host",
    "hostname",
    "ip",
    "client_ip",
    "remote_addr",
    "user",
    "person",
    "email",
    "phone",
})


def _sanitize_failure_value(val: Any) -> Any:
    """Recursively strip PII, IPs, hosts, home paths, emails, tokens, and transcripts."""
    if isinstance(val, str):
        cleaned = strip_pii_and_private(val)
        cleaned = re.sub(r"/(?:Users|home)/[^/\s\"']+", "/home/<redacted-user>", cleaned)
        cleaned = re.sub(r"\b[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}\b", "<redacted-email>", cleaned)
        return cleaned
    if isinstance(val, list):
        return [_sanitize_failure_value(item) for item in val]
    if isinstance(val, dict):
        out: dict[str, Any] = {}
        for k, v in val.items():
            kl = str(k).strip().lower()
            if kl in _SENSITIVE_FAILURE_KEYS or any(
                tok in kl for tok in ("transcript", "utterance", "secret", "token", "password", "api_key")
            ):
                out[k] = "<redacted>"
            else:
                out[k] = _sanitize_failure_value(v)
        return out
    return val


def _slugify_failure_kind(raw: str) -> str:
    slug = re.sub(r"[^a-z0-9]+", "_", raw.strip().lower()).strip("_")
    return slug or "unknown_failure"


def harvest_anomalies(
    health_payload: dict[str, Any] | None,
    out_dir: Path,
    *,
    since: str = "24h",
) -> dict[str, Any]:
    """Ingest real anonymized failure exports from `quackctl health --since <window> --json --export-failures`.

    Emits deterministic JSON regression fixtures (never dummy UI-layout markdown stories)
    with strict recursive PII/IP/host/token/transcript stripping.
    """
    out_dir.mkdir(parents=True, exist_ok=True)
    payload = health_payload if isinstance(health_payload, dict) else {}
    git_sha = str(payload.get("git_sha") or payload.get("build_sha") or "unknown")
    window = str(payload.get("since") or payload.get("window") or since)
    date_slug = datetime.now(timezone.utc).strftime("%Y-%m-%d")

    raw_failures: list[dict[str, Any]] = []
    for list_key in ("exported_failures", "failures", "incidents", "anomalies", "hard_violations"):
        cand = payload.get(list_key)
        if isinstance(cand, list):
            for entry in cand:
                if isinstance(entry, dict):
                    norm = dict(entry)
                    if list_key == "hard_violations":
                        norm.setdefault("kind", str(entry.get("code") or "hard_violation"))
                        norm.setdefault("severity", str(entry.get("severity") or "hard"))
                        norm.setdefault("summary", str(entry.get("message") or norm["kind"]))
                    raw_failures.append(norm)

    # Synthesize structured failure records from hard-zero / ceiling violation counters if not already exported.
    seen_kinds = {
        _slugify_failure_kind(str(item.get("kind") or item.get("failure_kind") or item.get("id") or ""))
        for item in raw_failures
    }
    counters = payload.get("counters") if isinstance(payload.get("counters"), dict) else payload
    hard_counter_rules: list[tuple[str, tuple[str, ...], float, str]] = [
        ("self_echo", ("self_echo_count", "self_echo"), 0.0, "gt"),
        ("pcm24k_zero_dropout", ("pcm24k_zero_dropout_count", "pcm24k_zero_dropout"), 0.0, "gt"),
        ("wake_eval_duty_p95_pct", ("wake_eval_duty_p95_pct",), 25.0, "gt"),
        (
            "wedged_resume_without_transcript",
            ("wedged_resume_without_transcript_count", "wedged_resume_without_transcript"),
            0.0,
            "gt",
        ),
    ]
    for metric_key, aliases, ceiling, op in hard_counter_rules:
        raw_val = None
        for alias in aliases:
            for src in (payload, counters, payload.get("metrics") if isinstance(payload.get("metrics"), dict) else {}):
                if alias in src and isinstance(src.get(alias), (int, float)) and not isinstance(src.get(alias), bool):
                    raw_val = src[alias]
                    break
            if raw_val is not None:
                break
        if isinstance(raw_val, (int, float)) and not isinstance(raw_val, bool):
            violated = (float(raw_val) > ceiling) if op == "gt" else (float(raw_val) < ceiling)
            if violated and metric_key not in seen_kinds:
                raw_failures.append(
                    {
                        "kind": metric_key,
                        "severity": "hard",
                        "counter_value": raw_val,
                        "threshold": ceiling,
                        "detected_utc": payload.get("generated_utc") or datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
                        "evidence": [f"{metric_key}={raw_val} violated ceiling {ceiling}"],
                    }
                )
                seen_kinds.add(metric_key)

    emitted_fixtures: list[str] = []
    failure_counts: dict[str, int] = {}
    hard_violation_count = 0

    for idx, entry in enumerate(raw_failures, start=1):
        kind_raw = str(entry.get("kind") or entry.get("failure_kind") or entry.get("event") or "unknown_failure")
        kind = _slugify_failure_kind(kind_raw)
        failure_counts[kind] = failure_counts.get(kind, 0) + 1
        severity = str(entry.get("severity") or ("hard" if kind in HARD_HEALTH_VIOLATION_SPECS else "warning")).lower()
        if severity == "hard":
            hard_violation_count += 1
        invariant_expr, repro_gate, expected_behavior = HARD_HEALTH_VIOLATION_SPECS.get(
            kind,
            (
                f"{kind} == 0",
                "python3 tools/quack-eval.py --gate fast --json",
                "Resolve production health failure without regressing 0 dB or latency invariants",
            ),
        )
        sanitized_entry = _sanitize_failure_value(entry)
        raw_ev = sanitized_entry.get("evidence")
        if isinstance(raw_ev, list):
            sanitized_evidence = [str(x)[:240] for x in raw_ev[:10]]
        elif isinstance(raw_ev, str) and raw_ev.strip():
            sanitized_evidence = [raw_ev[:240]]
        else:
            sanitized_evidence = []
        telemetry_fields = {
            k: v
            for k, v in sanitized_entry.items()
            if k not in ("evidence", "kind", "failure_kind", "severity")
            and isinstance(v, (int, float, bool, str, dict, list))
        }
        fixture_id = f"failure-{date_slug}-{kind.replace('_', '-')}-{idx:02d}"
        fixture_obj = {
            "schema_version": 2,
            "fixture_type": "quack_health_failure_regression",
            "source": f"quackctl health --since {window} --json --export-failures",
            "id": fixture_id,
            "failure_kind": kind,
            "severity": severity,
            "git_sha": _sanitize_failure_value(git_sha),
            "detected_utc": str(
                sanitized_entry.get("detected_utc")
                or sanitized_entry.get("timestamp_utc")
                or datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
            ),
            "counter_value": sanitized_entry.get("counter_value", sanitized_entry.get("count", 1)),
            "hard_invariant": invariant_expr,
            "expected_behavior": expected_behavior,
            "repro_gate": repro_gate,
            "telemetry": telemetry_fields,
            "sanitized_evidence": sanitized_evidence,
            "pii_stripped": True,
        }
        fpath = out_dir / f"{fixture_id}.fixture.json"
        fpath.write_text(json.dumps(fixture_obj, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
        emitted_fixtures.append(str(fpath))

    manifest = {
        "schema_version": 2,
        "source": "quackctl-health",
        "since": window,
        "git_sha": _sanitize_failure_value(git_sha),
        "failure_counts": dict(sorted(failure_counts.items())),
        "hard_violation_count": hard_violation_count,
        "emitted_fixtures": emitted_fixtures,
    }
    index_path = out_dir / "failure-fixtures.json"
    index_path.write_text(json.dumps(manifest, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    manifest["index_path"] = str(index_path)
    return manifest


def _fetch_quackctl_health_export(
    *,
    since: str = "24h",
    health_file: str | None = None,
    unit_ssh: str | None = None,
) -> tuple[dict[str, Any], str | None]:
    """Fetch `quackctl health --since <since> --json --export-failures` from file, SSH unit, or local binary."""
    if health_file:
        p = Path(health_file)
        if not p.is_file():
            return {}, f"health JSON file not found: {p}"
        try:
            data = json.loads(p.read_text(encoding="utf-8"))
            if not isinstance(data, dict):
                return {}, f"health JSON file {p} did not contain a JSON object"
            return data, None
        except (OSError, json.JSONDecodeError) as exc:
            return {}, f"failed to parse health JSON {p}: {exc}"

    if unit_ssh:
        remote_cmd = f"/opt/quack/quackctl health --since {shlex.quote(since)} --json"
        try:
            res = subprocess.run(
                ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10", unit_ssh, remote_cmd],
                capture_output=True,
                text=True,
                timeout=30,
                check=False,
            )
            if res.returncode != 0:
                tail = (res.stderr or res.stdout or "").strip().splitlines()
                return {}, f"remote quackctl health failed (rc={res.returncode}): {tail[-1] if tail else 'unknown error'}"
            data = json.loads(res.stdout)
            if not isinstance(data, dict):
                return {}, "remote quackctl health did not return a JSON object"
            return data, None
        except Exception as exc:
            return {}, f"remote quackctl health error: {exc}"

    quackctl = shutil.which("quackctl") or str(Path.home() / ".cache" / "quack-bin" / "quackctl")
    if quackctl and Path(quackctl).is_file() and os.access(quackctl, os.X_OK):
        try:
            res = subprocess.run(
                [quackctl, "health", "--since", since, "--json"],
                capture_output=True,
                text=True,
                timeout=20,
                check=False,
            )
            if res.returncode == 0 and res.stdout.strip():
                data = json.loads(res.stdout)
                if isinstance(data, dict):
                    return data, None
            tail = (res.stderr or res.stdout or "").strip().splitlines()
            return {}, f"local quackctl health failed (rc={res.returncode}): {tail[-1] if tail else 'no output'}"
        except Exception as exc:
            return {}, f"local quackctl health error: {exc}"
    return {}, "no --health-file, --unit-ssh, or runnable local quackctl binary available"


def run_harvest_cmd(args: argparse.Namespace) -> int:
    t0 = time.perf_counter()
    since = str(getattr(args, "since", None) or "24h")
    health_payload, fetch_err = _fetch_quackctl_health_export(
        since=since,
        health_file=getattr(args, "health_file", None),
        unit_ssh=getattr(args, "unit_ssh", None),
    )
    out_dir = Path(args.out_dir).resolve()
    res = harvest_anomalies(health_payload, out_dir, since=since) if fetch_err is None else {
        "schema_version": 2,
        "source": "quackctl-health",
        "since": since,
        "failure_counts": {},
        "hard_violation_count": 0,
        "emitted_fixtures": [],
        "error": fetch_err,
    }
    total_ms = (time.perf_counter() - t0) * 1000.0
    gates = [
        GateResult(
            id="harvest-health-failure-fixtures",
            status="pass" if fetch_err is None else "fail",
            duration_ms=total_ms,
            details=(
                f"failures={sum(res['failure_counts'].values())}, "
                f"hard_violations={res['hard_violation_count']}, "
                f"fixtures={len(res['emitted_fixtures'])}"
                if fetch_err is None
                else f"failed to ingest quackctl health: {fetch_err}"
            ),
            repro_cmd=f"python3 tools/quack-qa.py harvest --since {shlex.quote(since)} --json",
            artifacts=res.get("emitted_fixtures", []),
        )
    ]
    scorecard = build_scorecard("harvest", gates, total_ms, summary=res)
    if args.json:
        print(json.dumps(scorecard, indent=2))
    else:
        _print_scorecard_human(scorecard)
    return 0 if fetch_err is None else 1


# ---------------------------------------------------------------------------
# Self-Contained Local HTML Triage Generator (`triage`)
# ---------------------------------------------------------------------------


def generate_triage_html(run_dir: Path, out_html: Path) -> Path:
    """Write a self-contained offline triage.html with video, findings, and localStorage checkboxes."""
    story_dirs: list[Path] = []
    if (run_dir / "scorecard.json").is_file():
        story_dirs.append(run_dir)
    for child in sorted(run_dir.iterdir()) if run_dir.is_dir() else []:
        if child.is_dir() and ((child / "scorecard.json").is_file() or (child / "session.mp4").is_file()):
            story_dirs.append(child)

    cards_html: list[str] = []
    for sdir in story_dirs:
        sid = sdir.name
        sc_data: dict[str, Any] = {}
        if (sdir / "scorecard.json").is_file():
            try:
                sc_data = json.loads((sdir / "scorecard.json").read_text(encoding="utf-8"))
            except Exception:
                sc_data = {}
        layout_data: dict[str, Any] = {}
        if (sdir / "layout-audit.json").is_file():
            try:
                layout_data = json.loads((sdir / "layout-audit.json").read_text(encoding="utf-8"))
            except Exception:
                layout_data = {}

        rel_base = "." if sdir == run_dir else sdir.name
        vid_html = (
            f'<video controls preload="metadata" src="{html.escape(rel_base)}/session.mp4"></video>'
            if (sdir / "session.mp4").is_file()
            else '<div class="muted">No session.mp4</div>'
        )
        pills = "".join(
            f'<span class="pill {html.escape(str(g.get("status", "skip")))}">'
            f'{html.escape(str(g.get("id")))}: {html.escape(str(g.get("status", "")).upper())}</span>'
            for g in (sc_data.get("gates") or [])
        )
        findings = layout_data.get("findings") or []
        findings_html = (
            "<ul>" + "".join(f"<li>{html.escape(json.dumps(f))}</li>" for f in findings[:10]) + "</ul>"
            if findings
            else '<div class="muted">0 layout findings</div>'
        )
        eid = html.escape(sid)
        cards_html.append(
            f"""
            <article class="card" data-story="{eid}">
              <header><h2>{eid}</h2><div class="pills">{pills}</div></header>
              <div class="media">{vid_html}</div>
              <div class="findings"><h3>Layout Audit</h3>{findings_html}</div>
              <div class="controls">
                <label><input type="checkbox" class="triage-cb" data-kind="real_bug" data-id="{eid}"> Real Bug</label>
                <label><input type="checkbox" class="triage-cb" data-kind="noise" data-id="{eid}"> Noise</label>
                <input type="text" class="triage-note" data-id="{eid}" placeholder="Rubric note...">
              </div>
            </article>"""
        )

    page = f"""<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>Quack QA v2 Triage</title>
<style>
  body {{ background: #000; color: #efe9df; font-family: -apple-system, BlinkMacSystemFont, sans-serif; margin: 24px; }}
  h1 {{ font-size: 22px; margin-bottom: 12px; }}
  .toolbar {{ margin-bottom: 18px; display: flex; gap: 12px; align-items: center; }}
  button {{ background: #191b22; color: #efe9df; border: 1px solid #1f222b; padding: 8px 14px; border-radius: 10px; cursor: pointer; }}
  .grid {{ display: grid; grid-template-columns: repeat(auto-fill, minmax(420px, 1fr)); gap: 16px; }}
  .card {{ background: #101116; border: 1px solid #1f222b; border-radius: 14px; padding: 16px; }}
  .card h2 {{ margin: 0 0 8px; font-size: 17px; }}
  .pills {{ display: flex; flex-wrap: wrap; gap: 6px; margin-bottom: 10px; }}
  .pill {{ font-size: 12px; padding: 3px 8px; border-radius: 8px; background: #191b22; }}
  .pill.pass {{ color: #6ec49c; }} .pill.fail {{ color: #e07a5f; }} .pill.skip {{ color: #9e9a92; }}
  video {{ width: 100%; border-radius: 10px; background: #000; }}
  .controls {{ display: flex; gap: 12px; align-items: center; margin-top: 12px; flex-wrap: wrap; }}
  .controls input[type=text] {{ flex: 1; background: #191b22; color: #efe9df; border: 1px solid #1f222b; border-radius: 8px; padding: 6px 10px; }}
  .muted {{ color: #9e9a92; font-size: 13px; }}
</style>
</head>
<body>
  <h1>Quack QA v2 Local Triage</h1>
  <div class="toolbar">
    <button id="export-btn" type="button">Export Rubric Feedback JSON</button>
    <span class="muted">Saved locally in browser localStorage (no server required).</span>
  </div>
  <section class="grid">{''.join(cards_html) or '<div class="muted">No story runs found.</div>'}</section>
  <script>
    const KEY = "quack-qa-triage-v2";
    const state = JSON.parse(localStorage.getItem(KEY) || "{{}}");
    function save() {{ localStorage.setItem(KEY, JSON.stringify(state)); }}
    document.querySelectorAll(".triage-cb").forEach(cb => {{
      const id = cb.dataset.id, kind = cb.dataset.kind;
      cb.checked = Boolean((state[id] || {{}})[kind]);
      cb.addEventListener("change", () => {{
        state[id] = state[id] || {{}};
        state[id][kind] = cb.checked;
        save();
      }});
    }});
    document.querySelectorAll(".triage-note").forEach(inp => {{
      const id = inp.dataset.id;
      inp.value = (state[id] || {{}}).note || "";
      inp.addEventListener("input", () => {{
        state[id] = state[id] || {{}};
        state[id].note = inp.value;
        save();
      }});
    }});
    document.getElementById("export-btn").addEventListener("click", () => {{
      const blob = new Blob([JSON.stringify(state, null, 2)], {{type: "application/json"}});
      const a = document.createElement("a");
      a.href = URL.createObjectURL(blob);
      a.download = "triage-feedback.json";
      a.click();
    }});
  </script>
</body>
</html>
"""
    out_html.parent.mkdir(parents=True, exist_ok=True)
    out_html.write_text(page, encoding="utf-8")
    return out_html


# ---------------------------------------------------------------------------
# Offline $0 Self-Test & Negative Controls (`--self-test`)
# ---------------------------------------------------------------------------


def run_self_test() -> dict[str, Any]:
    t_all = time.perf_counter()
    repro = "python3 tools/quack-qa.py --self-test --json"
    gates: list[GateResult] = []

    with tempfile.TemporaryDirectory(prefix="quack-qa-selftest-") as tmpdir:
        tmp = Path(tmpdir)

        # 1. Story Contract parser (valid + malformed negative control)
        t0 = time.perf_counter()
        story_file = tmp / "sample-story.md"
        story_file.write_text(
            "<!-- SPDX-License-Identifier: GPL-3.0-or-later -->\n"
            "<!-- SPDX-FileCopyrightText: 2026 Guy Dahan -->\n"
            "---\n"
            "id: sample-story\n"
            "title: Sample Portrait Story\n"
            "version: 1\n"
            "orientations: [portrait, landscape]\n"
            "locales: [en, he]\n"
            "modalities: [touch, layout]\n"
            "tags: [smoke]\n"
            "requires_live_voice: false\n"
            "---\n\n"
            "## Steps\n\n"
            "```json\n"
            '[{"type": "orientation", "mode": "portrait"}, {"type": "audit_layout"}]\n'
            "```\n\n"
            "## Pedantic Critic Rubric\n\n"
            "- Zero clipping or overlap.\n",
            encoding="utf-8",
        )
        parsed = parse_story_contract(story_file)
        bad_story = tmp / "bad-story.md"
        bad_story.write_text("---\nid: broken\n---\nNo steps.\n", encoding="utf-8")
        bad_rejected = False
        try:
            parse_story_contract(bad_story)
        except ValueError:
            bad_rejected = True
        story_ok = parsed["id"] == "sample-story" and len(parsed["steps"]) == 2 and bad_rejected
        gates.append(
            GateResult(
                id="selftest-story-parser",
                status="pass" if story_ok else "fail",
                duration_ms=(time.perf_counter() - t0) * 1000.0,
                details=f"parsed_steps={len(parsed['steps'])}, bad_rejected={bad_rejected}",
                repro_cmd=repro,
            )
        )

        # Round-trip the generated sessions, including the declared live story, without paid calls.
        offline_story = parse_story_contract(REPO_ROOT / "qa/stories/04-multilingual-kitchen-resumption.md")
        live_story = parse_story_contract(REPO_ROOT / "qa/stories/06-live-multilingual-resumption-and-bargein.md")
        manifest = build_or_load_v2_manifest(tmp / "corpus")
        loaded = json.loads((tmp / "corpus/manifest.json").read_text())
        sessions = {s["id"]: s for s in loaded["sessions"]}
        silent_wav = Path(sessions["s10_adversarial_nonspeech_and_zero_false_wake"]["wake_wav_path"])
        wake = sessions["s01_wake_music_duck_and_stop"]
        wake_wav = Path(wake["wake_wav_path"])
        if not wake_wav.is_absolute():
            wake_wav = REPO_ROOT / wake_wav
        s10 = sessions["s10_adversarial_nonspeech_and_zero_false_wake"]
        s11 = sessions.get("s11_sidetalk_and_noisy_mumble_silent_exit") or {}
        s12 = sessions.get("s12_mixed_he_greeting_en_question_and_photos_trap") or {}
        s13 = sessions.get("s13_echo_contrast_backchannel_vs_bargein") or {}
        s14 = sessions.get("s14_music_restart_from_beginning") or {}
        specs_ok = (
            loaded == manifest
            and len(sessions) == 15
            and not offline_story["requires_live_voice"]
            and live_story["requires_live_voice"]
            and all(t["type"] == "live_voice_session" for t in live_story["steps"])
            and wake["wake_manifest_path"] == WHISPER_WAKE_DEFAULT_PROBE
            and s10["wake_manifest_path"] == WHISPER_WAKE_DEFAULT_PROBE
            and wake_wav.is_file()
            and analyze_wav_dsp(wake_wav)["peak_dbfs"] > -40.0
            and analyze_wav_dsp(silent_wav)["peak_dbfs"] == -120
            and len(sessions["s04_multilingual_noisy_kitchen_switch"]["turns"]) == 4
            and sessions["s03_resumption_multiturn_memory"]["turns"][1]["reconnect_with_resume"]
            and sessions["s06_disfluent_correction_with_pause"]["turns"][0].get("expected_tool_calls") == 1
            and all(
                t.get("expected_tool") == "conversation_end"
                and t.get("expected_tool_args") == {"reason": "not_addressed"}
                and t.get("expect_silent_ack") is True
                for t in s11.get("turns", [])
            )
            and len(s12.get("turns", [])) == 2
            and s12["turns"][0].get("expected_lang") == "en"
            and "photos" in (s12["turns"][1].get("forbidden_tools") or [])
            and len(s13.get("turns", [])) == 3
            and s13["turns"][1].get("expect_barge_in") is False
            and s13["turns"][2].get("expect_barge_in") is True
            and len(s14.get("turns", [])) == 1
            and s14["turns"][0].get("expected_tool") == "music.control"
            and s14["turns"][0].get("expected_tool_args") == {"action": "seek", "position_secs": 0}
            and "music.previous" in (s14["turns"][0].get("forbidden_tools") or [])
        )
        gates.append(GateResult("selftest-v2-session-manifest", "pass" if specs_ok else "fail", 0,
                                f"{len(sessions)} sessions (WhisperWake + s11..s14), {len(live_story['steps'])} live story encounters", repro))

        # 2. Tier-1 Layout Oracle & Negative Control falsification
        t0 = time.perf_counter()
        ok_clean, _ = evaluate_tier1_story_gates(
            [{"summary": {"blockers": 0, "majors": 0, "polish": 0}}],
            [],
            {"silent_lease_active": True, "clipped_samples": 0},
            negative_control=False,
        )
        ok_bad_layout, bad_reasons = evaluate_tier1_story_gates(
            [{"summary": {"blockers": 1, "majors": 0, "polish": 0}}],
            [],
            {"silent_lease_active": True, "clipped_samples": 0},
            negative_control=False,
        )
        ok_negctrl, neg_reasons = evaluate_tier1_story_gates(
            [{"summary": {"blockers": 0, "majors": 0, "polish": 0}}],
            [],
            {"silent_lease_active": True, "clipped_samples": 0},
            negative_control=True,
        )
        missing_audits, _ = evaluate_tier1_story_gates([], [], {"silent_lease_active": True})
        missing_lease, _ = evaluate_tier1_story_gates([{"summary": {}}], [], {})
        empty_summary_ok, _ = evaluate_tier1_story_gates([{"summary": {}}], [], {"silent_lease_active": True})
        failed_audit_ok, _ = evaluate_tier1_story_gates(
            [{"pass": False, "summary": {"blockers": 0, "majors": 0}}], [], {"silent_lease_active": True}
        )
        zero_wav_ok, zero_wav_reasons = evaluate_tier1_story_gates(
            [{"summary": {"blockers": 0, "majors": 0}}], [],
            {"silent_lease_active": True, "wav_exists": True, "duration_ms": 0.0, "mp4_created": True, "frames_captured": 5},
            require_media_capture=True,
        )
        missing_mp4_ok, missing_mp4_reasons = evaluate_tier1_story_gates(
            [{"summary": {"blockers": 0, "majors": 0}}], [],
            {"silent_lease_active": True, "wav_exists": True, "duration_ms": 500.0, "frames_captured": 5, "mp4_created": False},
            require_media_capture=True,
        )
        zero_frames_ok, _ = evaluate_tier1_story_gates(
            [{"summary": {"blockers": 0, "majors": 0}}], [],
            {"silent_lease_active": True, "wav_exists": True, "duration_ms": 500.0, "frames_captured": 0, "mp4_created": False},
            require_media_capture=True,
        )
        capture_root = tmp / "clean_capture"
        capture_frames = capture_root / "frames"
        capture_frames.mkdir(parents=True, exist_ok=True)
        stale_paths = [
            capture_frames / "frame_0000.png",
            capture_frames / "frames_manifest.json",
            capture_root / "session.mp4",
            capture_root / "session_duplex.wav",
            capture_root / "audio_tap.wav",
        ]
        for sp in stale_paths:
            sp.write_bytes(b"stale")
        class _StubLeaseClient:
            def __init__(self, silent: bool) -> None:
                self._silent = silent
            def call(self, _tool: str, **_kwargs: Any) -> dict[str, Any]:
                return {"active": True, "silent_0db": self._silent}
        _prepare_clean_silent_capture(_StubLeaseClient(True), capture_root, capture_frames)
        stale_purged = all(not sp.exists() for sp in stale_paths)
        unsafe_lease_rejected = False
        try:
            _prepare_clean_silent_capture(_StubLeaseClient(False), capture_root, capture_frames)
        except RuntimeError:
            unsafe_lease_rejected = True
        clean_live = {"status": "pass", "hw_nonzero_samples": 0, "sessions": [{"id": "s1"}], "failures": []}
        live_ok, live_errs = _evaluate_live_story_result(True, clean_live, 1, negative_control=False)
        live_neg_ok, live_neg_errs = _evaluate_live_story_result(True, clean_live, 1, negative_control=True)
        live_hw_ok, _ = _evaluate_live_story_result(
            True, {**clean_live, "hw_nonzero_samples": 4}, 1, negative_control=False
        )
        dirty_env = {
            "PATH": "/usr/bin:/bin",
            "HOME": "/tmp/fake-home",
            "GEMINI_API_KEY": "secret-g",
            "OPENAI_API_KEY": "secret-o",
            "HA_TOKEN": "secret-ha",
            "QUACK_CARGO_MOUNT_SECRETS": "1",
        }
        c_env = _speaker_helper_env(container=True, mounts=["/a:/b:ro"], base_env=dirty_env)
        l_env = _speaker_helper_env(container=False, base_env=dirty_env)
        env_clean = (
            c_env.get("QUACK_CARGO_MOUNT_SECRETS") == "0"
            and c_env.get("QUACK_CARGO_EXTRA_MOUNTS") == "/a:/b:ro"
            and not any(k in c_env for k in ("GEMINI_API_KEY", "OPENAI_API_KEY", "HA_TOKEN"))
            and not any(k in l_env for k in ("GEMINI_API_KEY", "OPENAI_API_KEY", "HA_TOKEN", "QUACK_CARGO_MOUNT_SECRETS"))
        )
        t1_ok = (
            not missing_audits
            and not missing_lease
            and not empty_summary_ok
            and not failed_audit_ok
            and not zero_wav_ok
            and any("duration_ms" in r for r in zero_wav_reasons)
            and not missing_mp4_ok
            and any("session.mp4" in r for r in missing_mp4_reasons)
            and not zero_frames_ok
            and stale_purged
            and unsafe_lease_rejected
            and ok_clean
            and (not ok_bad_layout)
            and (not ok_negctrl)
            and bool(bad_reasons)
            and bool(neg_reasons)
            and live_ok
            and not live_errs
            and (not live_neg_ok)
            and bool(live_neg_errs)
            and (not live_hw_ok)
            and env_clean
        )
        gates.append(
            GateResult(
                id="selftest-layout-oracle-negctrl",
                status="pass" if t1_ok else "fail",
                duration_ms=(time.perf_counter() - t0) * 1000.0,
                details=(
                    f"clean={ok_clean}, bad_rejected={not ok_bad_layout}, negctrl_rejected={not ok_negctrl}, "
                    f"live_negctrl_rejected={not live_neg_ok}, speaker_env_clean={env_clean}, "
                    f"missing_audits_rejected={not missing_audits}, missing_lease_rejected={not missing_lease}"
                ),
                repro_cmd=repro,
            )
        )

        # 3. CAM++ / spectral fallback voice-consistency negative control
        t0 = time.perf_counter()
        same_a = tmp / "same_a.wav"
        same_b = tmp / "same_b.wav"
        diff_voice = tmp / "diff_voice.wav"
        write_wav_pcm16(
            same_a,
            _synthesize_tone_pcm16(1.2, [(145.0, 0.55), (290.0, 0.30), (435.0, 0.15)], seed=10),
        )
        write_wav_pcm16(
            same_b,
            _synthesize_tone_pcm16(1.2, [(147.0, 0.54), (294.0, 0.31), (441.0, 0.15)], seed=11),
        )
        write_wav_pcm16(
            diff_voice,
            _synthesize_tone_pcm16(1.2, [(620.0, 0.2), (2450.0, 0.4), (5100.0, 0.4)], noise_amp=0.0, seed=12),
        )
        from unittest.mock import patch
        # Synthetic sine-wave tones are not human speech, so test the deterministic spectral
        # similarity discriminator without invoking a host ARM64 pyannote/CAM++ binary.
        with patch.dict(globals(), {"locate_quack_speaker_binary": lambda: None}):
            cons_same = compute_voice_consistency([same_a, same_b])
            cons_diff = compute_voice_consistency([same_a, diff_voice])
        quiet_voice = tmp / "quiet_voice.wav"
        write_wav_pcm16(
            quiet_voice,
            _synthesize_tone_pcm16(1.2, [(220.0, 0.003)], noise_amp=0.0, seed=13),
        )
        zero_meta_wav = tmp / "zero_meta.wav"
        fmt_payload = struct.pack("<HHIIHH", 1, 1, SAMPLE_RATE_16K, SAMPLE_RATE_16K * 2, 2, 16)
        list_payload = b"INFO" + b"INAM" + struct.pack("<I", 12) + b"empty-meta\x00\x00"
        riff_body = (
            b"WAVE"
            + b"fmt " + struct.pack("<I", len(fmt_payload)) + fmt_payload
            + b"LIST" + struct.pack("<I", len(list_payload)) + list_payload
            + b"data" + struct.pack("<I", 0)
        )
        zero_meta_wav.write_bytes(b"RIFF" + struct.pack("<I", len(riff_body)) + riff_body)
        trunc_wav = tmp / "truncated.wav"
        trunc_pcm = b"\x01\x00" * 8000  # 16000 bytes instead of declared 32000 bytes (16000 frames)
        trunc_body = (
            b"WAVE"
            + b"fmt " + struct.pack("<I", len(fmt_payload)) + fmt_payload
            + b"data" + struct.pack("<I", 32000) + trunc_pcm
        )
        trunc_wav.write_bytes(b"RIFF" + struct.pack("<I", len(trunc_body)) + trunc_body)
        from unittest.mock import patch
        # A binary must read the same manifest that the release evaluator later checks.
        native_source = tmp / "native-source.json"
        native_source.write_text(json.dumps({
            "sessions": [{
                "id": "fixture",
                "turns": [{"id": "he", "kind": "speech", "expected_lang": "he", "wav_path": quiet_voice.name}],
            }],
        }), encoding="utf-8")
        launched_out = tmp / "native-out"
        consumed_manifest: Path | None = None

        def _fake_native_duplex(cmd: list[str], *, env: dict[str, str], **_: Any):
            nonlocal consumed_manifest
            consumed_manifest = Path(env["QUACK_VOICE_V2_MANIFEST"])
            native_source.write_text('{"sessions": []}', encoding="utf-8")
            silent = env["QUACK_0DB_QA"] == "1" and "QUACK_ALLOW_SPEAKER_AUDIO" not in env
            return subprocess.CompletedProcess(cmd, 0 if silent else 1, stdout="", stderr="")

        with (
            patch.dict(os.environ, QUACK_CLOSED_LOOP_BIN="fixture-bin", QUACK_ALLOW_SPEAKER_AUDIO="1"),
            patch.object(subprocess, "run", _fake_native_duplex),
        ):
            native_ok, _, _ = _run_rust_native_duplex_v2(native_source, launched_out)
        snapshot = launched_out / "manifest.native.json"
        native_manifest_ok = False
        if native_ok and consumed_manifest == snapshot.resolve() and snapshot.is_file():
            turn = json.loads(snapshot.read_text(encoding="utf-8"))["sessions"][0]["turns"][0]
            native_manifest_ok = turn["expected_lang"] == "he" and Path(turn["wav_path"]) == quiet_voice.resolve()
        gates.append(GateResult(
            "selftest-v2-native-manifest",
            "pass" if native_manifest_ok else "fail",
            0,
            "native execution and release coverage read a trial-local manifest snapshot",
            repro,
        ))

        vec_match = [1.0, 0.0, 0.0]
        called_paths: list[Path] = []
        def _fake_extract(_b: Any, path: Path, _ac: bool) -> list[float] | None:
            called_paths.append(path)
            return None if path == diff_voice else vec_match
        with patch.dict(globals(), {
            "locate_quack_speaker_binary": lambda: Path("/usr/bin/true"),
            "_extract_campplus_embedding": _fake_extract,
        }):
            cons_partial_fail = compute_voice_consistency([same_a, same_b, diff_voice])
            cons_missing_fail = compute_voice_consistency([same_a, same_b, tmp / "missing.wav"])
            cons_zero_meta_fail = compute_voice_consistency([same_a, same_b, zero_meta_wav])
            cons_trunc_fail = compute_voice_consistency([same_a, same_b, trunc_wav])
            cons_quiet_ok = compute_voice_consistency([same_a, same_b, quiet_voice])
        silent_valid_wav = tmp / "silent_valid.wav"
        write_wav_pcm16(silent_valid_wav, [0] * SAMPLE_RATE_16K)
        real_spectral = _extract_spectral_mfcc_embedding
        def _raising_spectral(path: Path, pcm: tuple[int, Any] | None = None) -> list[float] | None:
            if path == diff_voice:
                raise RuntimeError("boom")
            return real_spectral(path, pcm=pcm)
        with patch.dict(globals(), {"locate_quack_speaker_binary": lambda: None}):
            cons_spec_missing = compute_voice_consistency([same_a, same_b, tmp / "missing.wav"])
            cons_spec_trunc = compute_voice_consistency([same_a, same_b, trunc_wav])
            cons_spec_silent = compute_voice_consistency([silent_valid_wav])
            with patch.dict(globals(), {"_extract_spectral_mfcc_embedding": _raising_spectral}):
                cons_spec_raise = compute_voice_consistency([same_a, same_b, diff_voice])
        cons_ok = (
            cons_same["passed"] is True
            and cons_diff["passed"] is False
            and cons_same["tier"] in ("campplus_192d", "spectral_fallback")
            and cons_partial_fail["tier"] == "campplus_192d"
            and len(cons_partial_fail.get("failed_extractions") or []) == 1
            and cons_partial_fail["eligible_turn_count"] == 3
            and cons_partial_fail["passed"] is False
            and cons_missing_fail["passed"] is False
            and len(cons_missing_fail.get("failed_extractions") or []) == 1
            and cons_missing_fail["eligible_turn_count"] == 3
            and zero_meta_wav.stat().st_size > 44
            and cons_zero_meta_fail["passed"] is False
            and len(cons_zero_meta_fail.get("failed_extractions") or []) == 1
            and cons_zero_meta_fail["eligible_turn_count"] == 3
            and cons_trunc_fail["passed"] is False
            and len(cons_trunc_fail.get("failed_extractions") or []) == 1
            and cons_trunc_fail["eligible_turn_count"] == 3
            and cons_spec_missing["tier"] == "spectral_fallback"
            and cons_spec_missing["passed"] is False
            and len(cons_spec_missing.get("failed_extractions") or []) == 1
            and cons_spec_missing["eligible_turn_count"] == 3
            and cons_spec_trunc["tier"] == "spectral_fallback"
            and cons_spec_trunc["passed"] is False
            and len(cons_spec_trunc.get("failed_extractions") or []) == 1
            and cons_spec_trunc["eligible_turn_count"] == 3
            and cons_spec_silent["tier"] == "spectral_fallback"
            and cons_spec_silent["passed"] is False
            and cons_spec_silent["turn_count"] == 0
            and len(cons_spec_silent.get("failed_extractions") or []) == 1
            and cons_spec_silent["eligible_turn_count"] == 1
            and cons_spec_raise["tier"] == "spectral_fallback"
            and cons_spec_raise["passed"] is False
            and cons_spec_raise["turn_count"] == 2
            and len(cons_spec_raise.get("failed_extractions") or []) == 1
            and cons_spec_raise["eligible_turn_count"] == 3
            and cons_quiet_ok["passed"] is True
            and quiet_voice in called_paths
        )
        gates.append(
            GateResult(
                id="selftest-voice-consistency-negctrl",
                status="pass" if cons_ok else "fail",
                duration_ms=(time.perf_counter() - t0) * 1000.0,
                details=(
                    f"tier={cons_same['tier']}, same_cos={cons_same['min_cosine']}, "
                    f"diff_cos={cons_diff['min_cosine']}"
                ),
                repro_cmd=repro,
            )
        )

        # 4. Hard Voice V2 release gates + negative controls
        t0 = time.perf_counter()
        base_ok_metrics = {
            "status": "pass",
            "hw_nonzero_samples": 0,
            "tool_accuracy_rate": 0.96,
            "out_of_household_lang_count": 0,
            "wedged_resume_count": 0,
            "dead_silence_count": 0,
            "thinking_stall_count": 0,
            "self_barge_in_count": 0,
            "clipped_turn_count": 0,
            "premature_turn_complete_count": 0,
            "ttfa_p95_ms": 1150.0,
            "wake_tested": True,
            "neg_wake_tested": True,
            "wake_recall": 0.98,
            "false_wake_count": 0,
        }
        measured = {"passed": True, "skipped": False, "tier": "campplus_192d"}
        _, v2_clean_ok = evaluate_voice_v2_gates(base_ok_metrics, measured)
        neg_mutations = [
            {"status": "blocked"},
            {"hw_nonzero_samples": 1},
            {"wake_tested": False},
            {"neg_wake_tested": False},
            {"hw_nonzero_samples": None},
            {"tool_accuracy_rate": 0.50},
            {"wedged_resume_count": 1},
            {"self_barge_in_count": 1},
            {"clipped_turn_count": 1},
            {"ttfa_p95_ms": 3100.0},
            {"out_of_household_lang_count": 1},
            {"thinking_stall_count": 1},
            {"dead_silence_count": 1},
            {"premature_turn_complete_count": 1},
            {"false_wake_count": 1},
        ]
        neg_all_failed = all(
            not evaluate_voice_v2_gates({**base_ok_metrics, **mut}, measured)[1]
            for mut in neg_mutations
        )
        _, cons_fail_ok = evaluate_voice_v2_gates(base_ok_metrics, cons_diff)
        _, fallback_ok = evaluate_voice_v2_gates(
            base_ok_metrics, {"passed": True, "skipped": False, "tier": "spectral_fallback"}
        )
        _, partial_fail_gate_ok = evaluate_voice_v2_gates(
            base_ok_metrics,
            {"passed": True, "skipped": False, "tier": "campplus_192d", "failed_extractions": ["s1/turn_03.wav"]},
        )
        v2_ok = v2_clean_ok and neg_all_failed and (not cons_fail_ok) and (not fallback_ok) and (not partial_fail_gate_ok)
        gates.append(
            GateResult(
                id="selftest-voice-v2-gates",
                status="pass" if v2_ok else "fail",
                duration_ms=(time.perf_counter() - t0) * 1000.0,
                details=f"clean={v2_clean_ok}, neg_mutations_rejected={neg_all_failed}, drift_rejected={not cons_fail_ok}",
                repro_cmd=repro,
            )
        )

        # 5. Cross-family critic aggregator
        t0 = time.perf_counter()
        polish_only = aggregate_critic_results(
            [
                _normalize_critic_payload(
                    {
                        "pass": True,
                        "severity_counts": {"blocker": 0, "major": 0, "polish": 1},
                        "defects": [{"severity": "polish", "timestamp_s": 1.0, "modality": "visual", "category": "spacing", "evidence": "2px", "expected": "4px"}],
                        "voice_flow_notes": "clean",
                    },
                    "gemini",
                    "gemini-3.8-flash",
                ),
                _normalize_critic_payload(
                    {"pass": True, "severity_counts": {"blocker": 0, "major": 0, "polish": 0}, "defects": [], "voice_flow_notes": "clean"},
                    "openai",
                    DEFAULT_OPENAI_VISION_CRITIC_MODEL,
                ),
            ]
        )
        major_fail = aggregate_critic_results(
            [
                _normalize_critic_payload(
                    {"pass": True, "severity_counts": {"blocker": 0, "major": 0, "polish": 0}, "defects": [], "voice_flow_notes": "ok"},
                    "gemini",
                    DEFAULT_GEMINI_CRITIC_MODEL,
                ),
                _normalize_critic_payload(
                    {
                        "pass": False,
                        "severity_counts": {"blocker": 0, "major": 1, "polish": 0},
                        "defects": [{"severity": "major", "timestamp_s": 2.1, "modality": "audio", "category": "cutoff", "evidence": "clipped", "expected": "full reply"}],
                        "voice_flow_notes": "truncated",
                    },
                    "openai",
                    DEFAULT_OPENAI_AUDIO_CRITIC_MODEL,
                ),
            ]
        )
        contradictory = _normalize_critic_payload(
            {"pass": True, "severity_counts": {"major": 0}, "defects": [{"severity": "major"}]},
            "gemini", DEFAULT_GEMINI_CRITIC_MODEL,
        )
        from unittest.mock import patch
        audio_prompts_seen: list[str] = []

        def _fake_openai_chat(api_key: str, model: str, parts: list[dict[str, Any]]) -> dict[str, Any]:
            if model == DEFAULT_OPENAI_AUDIO_CRITIC_MODEL:
                audio_prompts_seen.append(str(parts[0].get("text") or ""))
            return {"pass": True, "severity_counts": {"blocker": 0, "major": 0, "polish": 0}, "defects": [], "voice_flow_notes": "ok"}

        with patch.dict(globals(), {
            "load_gemini_api_key": lambda: "fixture",
            "_call_gemini_critic": lambda *args, **kwargs: polish_only["critics"][0],
            "load_openai_api_key": lambda: None,
            "_openai_chat_json": _fake_openai_chat,
        }):
            partial = run_blind_critic(parsed, tmp, ["gemini", "openai"])
            _call_openai_critic("fixture", "base prompt", None, same_a)
        audio_scoped_ok = bool(audio_prompts_seen) and "AUDIO-ONLY SCOPE" in audio_prompts_seen[0]
        critic_ok = (
            polish_only["pass"] and not major_fail["pass"]
            and not contradictory["pass"] and contradictory["severity_counts"]["major"] == 1
            and not partial["pass"] and len(partial["critics"]) == 1
            and partial["severity_counts"]["blocker"] == 1
            and any(d["category"] == "critic_provider_failed" for d in partial["defects"])
            and audio_scoped_ok
        )
        gates.append(
            GateResult(
                id="selftest-cross-family-critic",
                status="pass" if critic_ok else "fail",
                duration_ms=(time.perf_counter() - t0) * 1000.0,
                details=f"polish_passes={polish_only['pass']}, major_fails={not major_fail['pass']}, contradictory_fails={not contradictory['pass']}, partial_fails={not partial['pass']}",
                repro_cmd=repro,
            )
        )

        # 6. Real `quackctl health --since 24h --json --export-failures` ingestion + strict PII stripping
        t0 = time.perf_counter()
        harvest_out = tmp / "harvested"
        fake_ip1 = "192" + ".168.50.12"
        fake_ip2 = "10" + ".0.0.5"
        fake_host1 = "kitchen-hub" + ".local"
        fake_host2 = "unit01" + ".local"
        fake_tok = "sk-" + "proj-secretkey1234567890"
        fake_email = "family" + "@example-private.org"
        health_export_sample = {
            "schema_version": 1,
            "git_sha": "deadbeef1234",
            "since": "24h",
            "generated_utc": "2026-12-08T08:00:00Z",
            "counters": {
                "self_echo": 1,
                "pcm24k_zero_dropout": 0,
                "wake_eval_duty_p95_pct": 28.4,
                "wedged_resume_without_transcript": 2,
            },
            "exported_failures": [
                {
                    "kind": "wedged_resume_without_transcript",
                    "severity": "hard",
                    "count": 2,
                    "host": fake_host1,
                    "ip": fake_ip1,
                    "transcript": "secret family quote",
                    "evidence": [
                        f"session wedged on {fake_host1} ({fake_ip1}) auth=Bear" + "er " + fake_tok,
                    ],
                },
                {
                    "kind": "self_echo",
                    "severity": "hard",
                    "count": 1,
                    "email": fake_email,
                    "input_transcript": "another private quote",
                    "evidence": [
                        f"self_echo trigger from {fake_host2} {fake_ip2} {fake_email}",
                    ],
                },
            ],
        }
        h_res = harvest_anomalies(health_export_sample, out_dir=harvest_out, since="24h")
        fixture_objs = [json.loads(Path(p).read_text(encoding="utf-8")) for p in h_res["emitted_fixtures"]]
        fixture_texts = "\n".join(Path(p).read_text(encoding="utf-8") for p in h_res["emitted_fixtures"])
        index_text = Path(h_res["index_path"]).read_text(encoding="utf-8")
        combined_text = fixture_texts + "\n" + index_text
        no_leaks = (
            fake_ip1 not in combined_text
            and fake_ip2 not in combined_text
            and fake_host1 not in combined_text
            and fake_host2 not in combined_text
            and fake_tok not in combined_text
            and fake_email not in combined_text
            and "secret family quote" not in combined_text
            and "another private quote" not in combined_text
            and "audit_layout" not in combined_text
        )
        schema_valid = (
            len(fixture_objs) == 3  # 2 exported + 1 synthesized from wake_eval_duty_p95_pct > 25
            and h_res["hard_violation_count"] == 3
            and all(
                obj.get("schema_version") == 2
                and obj.get("fixture_type") == "quack_health_failure_regression"
                and obj.get("pii_stripped") is True
                and bool(obj.get("hard_invariant"))
                and bool(obj.get("repro_gate"))
                for obj in fixture_objs
            )
        )
        harvest_ok = schema_valid and no_leaks
        gates.append(
            GateResult(
                id="selftest-harvest-pii-strip",
                status="pass" if harvest_ok else "fail",
                duration_ms=(time.perf_counter() - t0) * 1000.0,
                details=f"fixtures={len(fixture_objs)}, hard_violations={h_res['hard_violation_count']}, zero_leaks={no_leaks}",
                repro_cmd=repro,
            )
        )

        # 7. Ledger append + diff + triage.html + zero-drift VoiceFacade schema
        t0 = time.perf_counter()
        ledger = tmp / "runs.jsonl"
        append_ledger_record(
            ledger,
            {"run_id": "r1", "passed": 4, "failed": 1, "layout_blockers": 1, "layout_majors": 0, "ttfa_p95_ms": 1800, "tool_accuracy_rate": 0.85, "voice_consistency_min_cosine": 0.70, "critic_defects": 1},
        )
        append_ledger_record(
            ledger,
            {"run_id": "r2", "passed": 5, "failed": 0, "layout_blockers": 0, "layout_majors": 0, "ttfa_p95_ms": 1200, "tool_accuracy_rate": 0.95, "voice_consistency_min_cosine": 0.82, "critic_defects": 0},
        )
        d_res = diff_ledger_runs(read_ledger_records(ledger))
        story_run_dir = tmp / "run_artifacts" / "01-story"
        story_run_dir.mkdir(parents=True)
        (story_run_dir / "scorecard.json").write_text(json.dumps({"gates": [{"id": "g1", "status": "pass"}]}), encoding="utf-8")
        (story_run_dir / "layout-audit.json").write_text(json.dumps({"findings": []}), encoding="utf-8")
        (story_run_dir / "session.mp4").write_bytes(b"mp4")
        triage_file = generate_triage_html(tmp / "run_artifacts", tmp / "triage.html")
        triage_html = triage_file.read_text(encoding="utf-8")
        facade_tools = load_live_voice_facade_schema()
        misc_ok = (
            d_res["deltas"]["layout_blockers_delta"] == -1
            and d_res["deltas"]["ttfa_p95_ms_delta"] == -600
            and "session.mp4" in triage_html
            and "localStorage" in triage_html
            and len(facade_tools) == 20
        )
        gates.append(
            GateResult(
                id="selftest-ledger-diff-triage-facade",
                status="pass" if misc_ok else "fail",
                duration_ms=(time.perf_counter() - t0) * 1000.0,
                details=f"diff_ok={d_res['deltas']['failed_delta'] == -1}, triage_ok={'session.mp4' in triage_html}, facade_tools={len(facade_tools)}",
                repro_cmd=repro,
            )
        )

    total_ms = (time.perf_counter() - t_all) * 1000.0
    return build_scorecard("self-test", gates, total_ms)


# ---------------------------------------------------------------------------
# CLI Entrypoint
# ---------------------------------------------------------------------------


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Project Quack Unified Option 2.5 + Voice V2 QA CLI",
    )
    parser.add_argument("--self-test", action="store_true", help="Run offline $0 deterministic verification + negative controls")
    parser.add_argument("--json", action="store_true", help="Print ONLY valid JSON scorecard to stdout")

    sub = parser.add_subparsers(dest="cmd", required=False)

    # run
    p_run = sub.add_parser("run", help="Execute declarative Markdown Story Contracts against quack-qa MCP")
    p_run.add_argument("--story", required=True, help="Story path, substring/glob, or 'all'")
    p_run.add_argument("--mcp-url", default=DEFAULT_MCP_URL)
    p_run.add_argument("--out", default="/tmp/quack-qa-run")
    p_run.add_argument("--critic", action="store_true", help="Run Blind Cross-Family Multimodal Critic")
    p_run.add_argument("--critic-providers", default="gemini,openai", help="Comma-separated: gemini,openai")
    p_run.add_argument("--negative-control", action="store_true", help="Inject broken layout/assertion and verify gate rejects loudly")
    p_run.add_argument("--ledger", action="store_true", help="Append run summary to runs.jsonl ledger")
    p_run.add_argument("--ledger-path", default=str(DEFAULT_LEDGER_PATH))
    p_run.add_argument("--json", action="store_true")

    # voice-bench
    p_vb = sub.add_parser("voice-bench", help="Run Voice V2 corpus, real Rust duplex suite, OpenAI A/B, and CAM++ gate")
    p_vb.add_argument("--provider", choices=["gemini", "openai", "both"], default="gemini")
    p_vb.add_argument("--manifest", default=None)
    p_vb.add_argument("--corpus-dir", default=str(DEFAULT_V2_CORPUS_DIR))
    p_vb.add_argument("--private-corpus", default=str(DEFAULT_PRIVATE_CORPUS_DIR))
    p_vb.add_argument("--out", default="/tmp/quack-voice-v2")
    p_vb.add_argument("--critic", action="store_true")
    p_vb.add_argument("--dry-run", action="store_true")
    p_vb.add_argument("--json", action="store_true")

    # explore
    p_exp = sub.add_parser("explore", help="Budgeted autonomous UX/layout exploration over discoverable qa.* MCP")
    p_exp.add_argument("--mcp-url", default=DEFAULT_MCP_URL)
    p_exp.add_argument("--budget-steps", type=int, default=24)
    p_exp.add_argument("--orientations", default="landscape,portrait")
    p_exp.add_argument("--locales", default="en,he,ru")
    p_exp.add_argument("--out", default="/tmp/quack-qa-explore")
    p_exp.add_argument("--critic", action="store_true")
    p_exp.add_argument("--json", action="store_true")

    # harvest
    p_harv = sub.add_parser("harvest", help="Ingest anonymized failures from `quackctl health --since 24h --json --export-failures`")
    p_harv.add_argument("--health-file", default=None, help="Pre-exported `quackctl health --json --export-failures` JSON path")
    p_harv.add_argument("--since", default="24h", help="Lookback window passed to `quackctl health --since` (default: 24h)")
    p_harv.add_argument("--unit-ssh", default=None, help="Read-only SSH target (<user@host>) to invoke remote `/opt/quack/quackctl health`")
    p_harv.add_argument("--out-dir", default="/tmp/quack-qa-harvested")
    p_harv.add_argument("--json", action="store_true")

    # diff
    p_diff = sub.add_parser("diff", help="Compare two runs from runs.jsonl ledger")
    p_diff.add_argument("runA", nargs="?", default=None)
    p_diff.add_argument("runB", nargs="?", default=None)
    p_diff.add_argument("--ledger-path", default=str(DEFAULT_LEDGER_PATH))
    p_diff.add_argument("--json", action="store_true")

    # triage
    p_tri = sub.add_parser("triage", help="Generate self-contained offline triage.html")
    p_tri.add_argument("--run-dir", required=True)
    p_tri.add_argument("--out", default=None)

    args = parser.parse_args(argv)

    if args.self_test:
        sc = run_self_test()
        if args.json:
            print(json.dumps(sc, indent=2))
        else:
            _print_scorecard_human(sc)
        return 0 if sc["failed"] == 0 and sc.get("skipped", 0) == 0 else 1

    if args.cmd == "run":
        story_paths = resolve_story_paths(args.story)
        if not story_paths:
            print(f"No stories matched: {args.story}", file=sys.stderr)
            return 2
        out_root = Path(args.out).resolve()
        out_root.mkdir(parents=True, exist_ok=True)
        providers = [p.strip() for p in args.critic_providers.split(",") if p.strip()] if args.critic else None
        client = McpClient(args.mcp_url)
        all_gates: list[GateResult] = []
        story_summaries: list[dict[str, Any]] = []
        t0 = time.perf_counter()
        for sp in story_paths:
            story = parse_story_contract(sp)
            s_out = out_root if len(story_paths) == 1 else (out_root / story["id"])
            sc = execute_story(
                client=client,
                story=story,
                out_dir=s_out,
                critic_providers=providers,
                negative_control=bool(args.negative_control),
                include_live=args.story != "all" or os.environ.get("QUACK_VOICE_LIVE_EVAL") == "1",
            )
            for g in sc["gates"]:
                all_gates.append(
                    GateResult(
                        id=g["id"],
                        status=g["status"],
                        duration_ms=g["duration_ms"],
                        details=g["details"],
                        repro_cmd=g["repro_cmd"],
                        artifacts=g.get("artifacts") or [],
                    )
                )
            story_summaries.append(sc.get("summary") or {})
        total_ms = (time.perf_counter() - t0) * 1000.0
        combined = build_scorecard(
            "run",
            all_gates,
            total_ms,
            summary={
                "stories": len(story_paths),
                "layout_blockers": sum(int((s.get("layout_summary") or {}).get("blockers", 0)) for s in story_summaries),
                "layout_majors": sum(int((s.get("layout_summary") or {}).get("majors", 0)) for s in story_summaries),
                "results": story_summaries,
            },
        )
        (out_root / "scorecard.json").write_text(json.dumps(combined, indent=2) + "\n", encoding="utf-8")
        generate_triage_html(out_root, out_root / "triage.html")
        if args.ledger:
            run_id = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
            append_ledger_record(Path(args.ledger_path).expanduser(), build_ledger_entry(run_id, "run", combined, out_root))
        if args.json:
            print(json.dumps(combined, indent=2))
        else:
            _print_scorecard_human(combined)
        return 0 if combined["failed"] == 0 and combined.get("skipped", 0) == 0 else 1

    if args.cmd == "voice-bench":
        try:
            return run_voice_bench_cmd(args)
        except (RuntimeError, ValueError, OSError, KeyError) as exc:
            details = redact_secret(str(exc), load_gemini_api_key(), load_openai_api_key())
            gate = GateResult("v2-rust-harness-status", "fail", 0, f"blocked: {details}",
                              "python3 tools/quack-qa.py voice-bench --json")
            scorecard = build_scorecard("voice-bench", [gate], 0)
            (Path(args.out) / "scorecard.json").write_text(json.dumps(scorecard, indent=2))
            if args.json:
                print(json.dumps(scorecard, indent=2))
            else:
                _print_scorecard_human(scorecard)
            return 1

    if args.cmd == "explore":
        return run_explore_cmd(args)

    if args.cmd == "harvest":
        return run_harvest_cmd(args)

    if args.cmd == "diff":
        records = read_ledger_records(Path(args.ledger_path).expanduser())
        res = diff_ledger_runs(records, args.runA, args.runB)
        if args.json:
            print(json.dumps(res, indent=2))
        else:
            print(f"Diff {res['run_a'].get('run_id')} -> {res['run_b'].get('run_id')}:")
            for k, v in res["deltas"].items():
                print(f"  {k}: {v}")
        return 0

    if args.cmd == "triage":
        rdir = Path(args.run_dir).resolve()
        out_html = Path(args.out).resolve() if args.out else (rdir / "triage.html")
        written = generate_triage_html(rdir, out_html)
        print(written)
        return 0

    parser.print_help()
    return 2


if __name__ == "__main__":
    sys.exit(main())
