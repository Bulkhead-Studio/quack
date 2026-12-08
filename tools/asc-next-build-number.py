#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
"""Query App Store Connect for the next monotonic iOS build number.

Uses only Python 3 stdlib + `openssl` for ES256 (ECDSA P-256) JWT signing so
solo developers never need Fastlane, Ruby, or Node to ship TestFlight builds.
"""

from __future__ import annotations

import argparse
import base64
import json
import os
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path
from typing import Iterable


ASC_API_BASE = "https://api.appstoreconnect.apple.com/v1"


def b64url(data: bytes) -> str:
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode("ascii")


def der_ecdsa_to_p1363(der: bytes, size: int = 32) -> bytes:
    """Convert an ASN.1 DER ECDSA signature (`SEQUENCE { r INTEGER, s INTEGER }`)
    into raw fixed-width IEEE P1363 `(r || s)` required by JWS ES256 (RFC 7515).
    """
    if len(der) < 8 or der[0] != 0x30:
        raise ValueError("invalid DER signature header")
    idx = 1
    seq_len = der[idx]
    idx += 1
    if seq_len & 0x80:
        len_bytes = seq_len & 0x7F
        seq_len = int.from_bytes(der[idx : idx + len_bytes], "big")
        idx += len_bytes
    if idx + seq_len != len(der):
        raise ValueError("DER signature length mismatch")

    parts: list[bytes] = []
    for _ in range(2):
        if idx >= len(der) or der[idx] != 0x02:
            raise ValueError("expected ASN.1 INTEGER in ECDSA signature")
        idx += 1
        int_len = der[idx]
        idx += 1
        raw = der[idx : idx + int_len]
        idx += int_len
        stripped = raw.lstrip(b"\x00")
        if len(stripped) > size:
            raise ValueError("ECDSA integer exceeds curve coordinate width")
        parts.append(stripped.rjust(size, b"\x00"))
    if idx != len(der):
        raise ValueError("trailing bytes in DER signature")
    return parts[0] + parts[1]


def sign_es256_jwt(key_id: str, issuer_id: str, key_path: Path, now: int | None = None) -> str:
    issued_at = int(time.time()) if now is None else now
    header = {"alg": "ES256", "kid": key_id, "typ": "JWT"}
    payload = {
        "iss": issuer_id,
        "iat": issued_at,
        "exp": issued_at + 15 * 60,
        "aud": "appstoreconnect-v1",
    }
    signing_input = (
        f"{b64url(json.dumps(header, separators=(',', ':')).encode('utf-8'))}."
        f"{b64url(json.dumps(payload, separators=(',', ':')).encode('utf-8'))}"
    ).encode("ascii")

    proc = subprocess.run(
        ["openssl", "dgst", "-sha256", "-sign", str(key_path)],
        input=signing_input,
        capture_output=True,
        check=False,
    )
    if proc.returncode != 0 or not proc.stdout:
        err = proc.stderr.decode("utf-8", errors="replace").strip()
        raise RuntimeError(f"openssl ES256 signing failed: {err or 'empty signature'}")

    raw_sig = der_ecdsa_to_p1363(proc.stdout, size=32)
    return f"{signing_input.decode('ascii')}.{b64url(raw_sig)}"


def compute_next_build_number(remote_versions: Iterable[str], floor: int = 0) -> int:
    highest = max(0, int(floor))
    for version in remote_versions:
        text = str(version).strip()
        if text.isdigit():
            highest = max(highest, int(text))
    return highest + 1


def asc_get_json(url: str, jwt_token: str) -> dict:
    req = urllib.request.Request(
        url,
        headers={
            "Authorization": f"Bearer {jwt_token}",
            "Accept": "application/json",
        },
        method="GET",
    )
    try:
        with urllib.request.urlopen(req, timeout=20) as resp:
            return json.loads(resp.read().decode("utf-8"))
    except urllib.error.HTTPError as exc:
        body = exc.read().decode("utf-8", errors="replace").strip()
        raise RuntimeError(f"App Store Connect HTTP {exc.code}: {body[:280]}") from exc


def fetch_next_build_number(
    bundle_id: str,
    key_id: str,
    issuer_id: str,
    key_path: Path,
    floor: int = 0,
) -> int:
    token = sign_es256_jwt(key_id=key_id, issuer_id=issuer_id, key_path=key_path)
    app_query = urllib.parse.urlencode(
        {"filter[bundleId]": bundle_id, "fields[apps]": "bundleId", "limit": "1"}
    )
    app_data = asc_get_json(f"{ASC_API_BASE}/apps?{app_query}", token)
    apps = app_data.get("data") or []
    if not apps:
        raise RuntimeError(
            f"No App Store Connect app record found for bundle ID '{bundle_id}'. "
            "Create the app once in App Store Connect first."
        )
    app_id = apps[0]["id"]
    builds_query = urllib.parse.urlencode(
        {
            "filter[app]": app_id,
            "fields[builds]": "version",
            "sort": "-uploadedDate",
            "limit": "20",
        }
    )
    builds_data = asc_get_json(f"{ASC_API_BASE}/builds?{builds_query}", token)
    versions = [
        item.get("attributes", {}).get("version", "")
        for item in (builds_data.get("data") or [])
    ]
    return compute_next_build_number(versions, floor=floor)


def run_self_test() -> int:
    # 1. Monotonic build increment across numeric/non-numeric versions and floor.
    assert compute_next_build_number([], floor=0) == 1
    assert compute_next_build_number([], floor=4) == 5
    assert compute_next_build_number(["1", "12", "7", "1.2.3", ""], floor=5) == 13
    assert compute_next_build_number(["3", "9"], floor=20) == 21

    # 2. DER -> P1363 conversion with leading zero-padded sign byte on r and short s.
    r = b"\x00" + b"\x81" + bytes(range(1, 32))  # 33 bytes DER (leading 0x00 for positive sign)
    s = bytes(range(1, 31))  # 30 bytes DER (needs 2 leading zero bytes)
    body = bytes([0x02, len(r)]) + r + bytes([0x02, len(s)]) + s
    der = bytes([0x30, len(body)]) + body
    p1363 = der_ecdsa_to_p1363(der)
    assert len(p1363) == 64
    assert p1363[:32] == r[1:]
    assert p1363[32:] == b"\x00\x00" + s

    # 3. End-to-end ES256 JWT signing with an ephemeral P-256 key via openssl.
    with tempfile.TemporaryDirectory() as tmp:
        key_file = Path(tmp) / "ephemeral.p8"
        gen = subprocess.run(
            ["openssl", "ecparam", "-name", "prime256v1", "-genkey", "-noout", "-out", str(key_file)],
            capture_output=True,
            check=False,
        )
        assert gen.returncode == 0, gen.stderr.decode("utf-8", errors="replace")
        jwt = sign_es256_jwt(key_id="TESTKEY123", issuer_id="00000000-0000-0000-0000-000000000000", key_path=key_file, now=1_700_000_000)
        parts = jwt.split(".")
        assert len(parts) == 3
        header = json.loads(base64.urlsafe_b64decode(parts[0] + "=="))
        payload = json.loads(base64.urlsafe_b64decode(parts[1] + "=="))
        sig = base64.urlsafe_b64decode(parts[2] + "==")
        assert header == {"alg": "ES256", "kid": "TESTKEY123", "typ": "JWT"}
        assert payload["aud"] == "appstoreconnect-v1"
        assert payload["exp"] == payload["iat"] + 900
        assert len(sig) == 64

    print("asc-next-build-number self-test: PASS")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description="Compute next App Store Connect iOS build number.")
    parser.add_argument("--bundle-id", help="iOS app bundle identifier (e.g. org.projectquack.companion)")
    parser.add_argument("--key-id", default=os.environ.get("ASC_KEY_ID", ""), help="App Store Connect Key ID")
    parser.add_argument("--issuer-id", default=os.environ.get("ASC_ISSUER_ID", ""), help="App Store Connect Issuer ID")
    parser.add_argument("--key-path", default=os.environ.get("ASC_KEY_PATH", ""), help="Path to AuthKey_*.p8 file")
    parser.add_argument("--floor", type=int, default=1, help="Minimum existing build number floor")
    parser.add_argument("--self-test", action="store_true", help="Run offline unit tests and exit")
    args = parser.parse_args()

    if args.self_test:
        return run_self_test()

    if not args.bundle_id:
        print("error: --bundle-id is required", file=sys.stderr)
        return 2
    if not args.key_id or not args.issuer_id or not args.key_path:
        print("error: ASC_KEY_ID, ASC_ISSUER_ID, and ASC_KEY_PATH are required", file=sys.stderr)
        return 2

    key_path = Path(args.key_path).expanduser()
    if not key_path.is_file():
        print(f"error: App Store Connect key file not found: {key_path}", file=sys.stderr)
        return 2

    try:
        next_build = fetch_next_build_number(
            bundle_id=args.bundle_id,
            key_id=args.key_id,
            issuer_id=args.issuer_id,
            key_path=key_path,
            floor=args.floor,
        )
    except Exception as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1

    print(next_build)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
