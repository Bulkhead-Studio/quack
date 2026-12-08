#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera
# SPDX-FileCopyrightText: 2026 Guy Dahan
#
# No private data in the repository: private (RFC 1918) and link-local addresses, MAC
# addresses, tokens, `.local` host names. Documentation uses 192.0.2.x and example.home.
# Reports file:line ONLY (never echoes matched secret values to stdout).
# Pass --self-test to verify negative controls on synthetic violations.
set -eu
cd "$(dirname "$0")/.."

exec python3 - "$@" <<'PY'
import os
import pathlib
import re
import subprocess
import sys
import tempfile

PATTERN = re.compile(
    r"\b10\.[0-9]+\.[0-9]+\.[0-9]+\b"
    r"|\b192\.168\."
    r"|\b172\.(?:1[6-9]|2[0-9]|3[01])\.[0-9]+\.[0-9]+"
    r"|\b169\.254\."
    r"|\b(?:[0-9a-fA-F]{2}:){5}[0-9a-fA-F]{2}\b"
    r'|token\s*=\s*"[^"]{8,}'
    r"|Bearer [A-Za-z0-9._-]{16,}"
    r"|[A-Za-z0-9-]\.local\b"
    r"|\bAIza[0-9A-Za-z_-]{35}\b"
    r"|\bsk-(?:proj-|ant-)?[A-Za-z0-9_-]{20,}\b"
    r"|BEGIN [A-Z ]*PRIVATE KEY"
)
RTSP_PATTERN = re.compile(r"rtsp://[^/\s:@]+:[^/\s@]+@", re.IGNORECASE)
RTSP_ALLOW = re.compile(
    r"""rtsp://[^/\s:@]+:\$\{[A-Za-z0-9_]+\}@|@camera\.example(?:/|:|$|"|')""",
    re.IGNORECASE,
)


def is_binary(data: bytes) -> bool:
    return b"\x00" in data[:8192]


def scan_paths(paths: list[pathlib.Path], extra_patterns: list[re.Pattern[str]] | None = None) -> list[str]:
    hits: list[str] = []
    extras = extra_patterns or []
    for p in paths:
        if not p.is_file():
            continue
        raw = p.read_bytes()
        if is_binary(raw):
            continue
        text = raw.decode("utf-8", errors="replace")
        for idx, line in enumerate(text.splitlines(), 1):
            if PATTERN.search(line):
                hits.append(f"{p}:{idx} [private-pattern — redact or replace with 192.0.2.x / *.example / ${{ENV_VAR}}]")
            if RTSP_PATTERN.search(line) and not RTSP_ALLOW.search(line):
                hits.append(f"{p}:{idx} [rtsp-credentials — use ${{CAMERA_PASSWORD}} or @camera.example]")
            for ep in extras:
                if ep.search(line):
                    hits.append(f"{p}:{idx} [local-private-pattern — redact private household data]")
    return hits


if len(sys.argv) > 1 and sys.argv[1] == "--self-test":
    with tempfile.TemporaryDirectory(prefix="check-private-selftest-") as td:
        root = pathlib.Path(td)
        rfc = root / "rfc1918.toml"
        api = root / "apikey.txt"
        rtsp_bad = root / "rtsp.txt"
        rtsp_ok = root / "rtsp_ok.txt"
        rfc.write_text('host = "192.' + '168.1.42"\n', encoding="utf-8")
        api.write_text('key = "' + 'AIza' + '0123456789abcdefghijklmnopqrstuvwxy"\n', encoding="utf-8")
        rtsp_bad.write_text('url = "rtsp://admin:hunter2@198.51.100.9/live"\n', encoding="utf-8")
        rtsp_ok.write_text('url = "rtsp://admin:${CAM_PASS}@camera.example/live"\n', encoding="utf-8")

        h1 = "\n".join(scan_paths([rfc]))
        assert "rfc1918.toml:1" in h1 and "192.168" not in h1, f"rfc1918 check failed: {h1!r}"
        h2 = "\n".join(scan_paths([api]))
        assert "apikey.txt:1" in h2 and "AIza" not in h2, f"apikey check failed: {h2!r}"
        h3 = "\n".join(scan_paths([rtsp_bad]))
        assert "rtsp.txt:1" in h3 and "hunter2" not in h3, f"rtsp check failed: {h3!r}"
        h4 = scan_paths([rtsp_ok])
        assert not h4, f"false positive on placeholder RTSP URL: {h4!r}"
    print("check-private self-test: ok (3/3 violations caught with zero secret echo, 1/1 placeholder accepted)")
    sys.exit(0)

listed = subprocess.check_output(["git", "ls-files", "-coz", "--exclude-standard"])
paths: list[pathlib.Path] = []
for raw in listed.split(b"\0"):
    if not raw:
        continue
    rel = os.fsdecode(raw)
    p = pathlib.Path(rel)
    if (
        rel == "Cargo.lock"
        or rel == "tools/check-private.sh"
        or "target" in p.parts[:1]
        or "third_party" in p.parts
        or "out" in p.parts
    ):
        continue
    paths.append(p)

extras: list[re.Pattern[str]] = []
priv_file = pathlib.Path(".private-patterns")
if priv_file.is_file():
    for line in priv_file.read_text(encoding="utf-8", errors="replace").splitlines():
        if line:
            extras.append(re.compile(line, re.IGNORECASE))

hits = scan_paths(paths, extras)
if pathlib.Path("characters").is_dir():
    hits.append("unexpected legacy characters directory in OSS repo: characters/ (removed; keep character assets out of main)")

if hits:
    for hit in hits:
        print(hit)
    sys.exit(1)

print(f"check-private: ok ({len(paths)} files)")
PY
