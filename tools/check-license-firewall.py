#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
"""Deterministic mixed-license firewall for Project Quack.

Enforces the MIT <-> GPL-3.0-or-later boundary across the workspace:
  1. MIT crates (`crates/quack-agent`, `crates/quack-mobile-ffi`) declare `license = "MIT"`
     and ship `LICENSE-MIT` (alongside `ios/QuackCompanion/LICENSE-MIT`).
  2. No MIT crate depends on any GPL workspace crate (`crates/quack`, `audio`, `wakeword`,
     `quack-ui`, `character`, `locale`, `webview-proto`, etc.).
  3. No MIT crate transitively links any GPL, AGPL, Slint, or LGPL-only third-party crate
     (verified via `cargo metadata` when `cargo` is present and Cargo.lock/manifest checks).

Run `./tools/check-license-firewall.py --self-test` to prove all negative controls catch violations.
"""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import tomllib
from typing import Any

MIT_CRATES = ("quack-agent", "quack-mobile-ffi")
REQUIRED_MIT_LICENSE_FILES = (
    "crates/quack-agent/LICENSE-MIT",
    "ios/QuackCompanion/LICENSE-MIT",
)
FORBIDDEN_MODEL_PATHS = (
    "wakewords/stopwords/basta.tflite",
    "wakewords/stopwords/basta.json",
    "wakewords/stopwords/stop_alfred.tflite",
    "wakewords/stopwords/stop_alfred.json",
)
OPEN_TRAINING_LICENCE_RE = re.compile(
    r"\b(?:CC0(?:\s+1\.0)?|CC\s+BY\s+(?:3\.0|4\.0)|Public\s+Domain|MIT|Apache-2\.0)\b",
    re.IGNORECASE,
)
FORBIDDEN_TRAINING_LICENCE_RE = re.compile(
    r"(?:non-?commercial|\bBY-NC(?:-[A-Z]+)?\b|\bNC-SA\b|\bNC-ND\b|\bApple\b|\bmacOS\b|\bAudioSet\b|\bYouTube\b|\bunknown\b|research-?only|\bproprietary\b)",
    re.IGNORECASE,
)
FORBIDDEN_SPDX_TOKENS = ("GPL", "AGPL", "SLINT")
PERMISSIVE_OR_WEAK_TOKENS = (
    "MIT",
    "APACHE-2.0",
    "BSD-2-CLAUSE",
    "BSD-3-CLAUSE",
    "BSD-0-CLAUSE",
    "0BSD",
    "ISC",
    "ZLIB",
    "UNLICENSE",
    "CC0-1.0",
    "UNICODE-3.0",
    "UNICODE-DFS-2016",
    "BSL-1.0",
    "CDLA-PERMISSIVE-2.0",
    "OPENSSL",
    "MPL-2.0",
    "BZIP2-1.0.6",
    "NCSA",
)


_SPDX_TOKEN_RE = re.compile(r"\(|\)|/|[^\s()/]+")
_SPDX_ID_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9.\-+]*$")


def _is_single_spdx_id_allowed(token: str) -> bool:
    upper = token.upper()
    if not upper or not _SPDX_ID_RE.match(token):
        return False
    if any(bad in upper for bad in (*FORBIDDEN_SPDX_TOKENS, "LGPL", "PROPRIETARY")):
        return False
    return any(upper == ok or upper.startswith(ok + "-") for ok in PERMISSIVE_OR_WEAK_TOKENS)


def _is_spdx_exception_allowed(token: str) -> bool:
    upper = token.upper()
    if not upper or not _SPDX_ID_RE.match(token):
        return False
    if any(bad in upper for bad in (*FORBIDDEN_SPDX_TOKENS, "LGPL", "PROPRIETARY")):
        return False
    return True


def is_license_allowed_for_mit_crate(expr: str | None) -> tuple[bool, str]:
    """Evaluate a Cargo SPDX license expression for App-Store-safe MIT crate compatibility.

    Returns `(allowed, reason)`. Evaluates the full parenthesized boolean expression (`OR`/`/`
    lowest precedence, `AND` higher precedence, `WITH` exception suffix) so expressions like
    `GPL-3.0-only AND (MIT OR Apache-2.0)` fail closed while `(GPL-3.0-only AND MIT) OR Apache-2.0`
    succeeds via the permissive `Apache-2.0` branch.
    """
    if not expr or not expr.strip():
        return False, "missing license expression"

    tokens = _SPDX_TOKEN_RE.findall(expr.strip())
    if not tokens:
        return False, "missing license expression"
    pos = 0

    def parse_or() -> bool:
        nonlocal pos
        val = parse_and()
        while pos < len(tokens) and (tokens[pos] == "/" or tokens[pos].upper() == "OR"):
            pos += 1
            rhs = parse_and()
            val = val or rhs
        return val

    def parse_and() -> bool:
        nonlocal pos
        val = parse_atom()
        while pos < len(tokens) and tokens[pos].upper() == "AND":
            pos += 1
            rhs = parse_atom()
            val = val and rhs
        return val

    def parse_atom() -> bool:
        nonlocal pos
        if pos >= len(tokens):
            raise ValueError("unexpected end of SPDX expression")
        tok = tokens[pos]
        if tok == "(":
            pos += 1
            val = parse_or()
            if pos >= len(tokens) or tokens[pos] != ")":
                raise ValueError("unclosed parenthesis in SPDX expression")
            pos += 1
            return val
        if tok in (")", "/") or tok.upper() in ("AND", "OR", "WITH"):
            raise ValueError(f"unexpected operator {tok!r} in SPDX expression")
        if not _SPDX_ID_RE.match(tok):
            raise ValueError(f"invalid SPDX license identifier {tok!r}")
        pos += 1
        allowed = _is_single_spdx_id_allowed(tok)
        if pos < len(tokens) and tokens[pos].upper() == "WITH":
            pos += 1
            if pos >= len(tokens) or tokens[pos] in ("(", ")", "/") or tokens[pos].upper() in ("AND", "OR", "WITH"):
                raise ValueError("missing exception after WITH in SPDX expression")
            exc = tokens[pos]
            if not _SPDX_ID_RE.match(exc):
                raise ValueError(f"invalid SPDX exception identifier {exc!r}")
            pos += 1
            allowed = allowed and _is_spdx_exception_allowed(exc)
        return allowed

    try:
        allowed = parse_or()
        if pos != len(tokens):
            raise ValueError(f"unexpected trailing token {tokens[pos]!r}")
    except ValueError as err:
        return False, f"malformed license expression {expr!r}: {err}"

    if allowed:
        return True, f"accepted expression: {expr.strip()}"
    return False, f"incompatible license expression for MIT crate: {expr!r}"


def _find_cargo() -> str | None:
    if c := shutil.which("cargo"):
        return c
    rustup = shutil.which("rustup")
    if rustup:
        res = subprocess.run([rustup, "which", "cargo"], capture_output=True, text=True, check=False)
        if res.returncode == 0 and res.stdout.strip() and Path(res.stdout.strip()).is_file():
            return res.stdout.strip()
    return None


def _load_workspace_manifests(root: Path) -> dict[str, tuple[Path, dict[str, Any]]]:
    manifests: dict[str, tuple[Path, dict[str, Any]]] = {}
    crates_dir = root / "crates"
    if not crates_dir.is_dir():
        return manifests
    for entry in sorted(crates_dir.iterdir()):
        cargo_toml = entry / "Cargo.toml"
        if cargo_toml.is_file():
            data = tomllib.loads(cargo_toml.read_text(encoding="utf-8"))
            pkg = data.get("package", {})
            name = pkg.get("name")
            if isinstance(name, str):
                manifests[name] = (cargo_toml, data)
    return manifests


def _collect_deps(manifest: dict[str, Any]) -> set[str]:
    names: set[str] = set()
    for sec in ("dependencies", "build-dependencies"):
        table = manifest.get(sec, {})
        if isinstance(table, dict):
            for k, v in table.items():
                pkg = v.get("package") if isinstance(v, dict) else None
                names.add(str(pkg or k))
    target_tbl = manifest.get("target", {})
    if isinstance(target_tbl, dict):
        for cfg_val in target_tbl.values():
            if isinstance(cfg_val, dict):
                for sec in ("dependencies", "build-dependencies"):
                    table = cfg_val.get(sec, {})
                    if isinstance(table, dict):
                        for k, v in table.items():
                            pkg = v.get("package") if isinstance(v, dict) else None
                            names.add(str(pkg or k))
    return names


def check_metadata_packages(
    metadata: dict[str, Any],
    mit_crate_names: tuple[str, ...],
) -> list[str]:
    """Audit resolved Cargo metadata graph for GPL/Slint/LGPL-only leakage into MIT crates."""
    errors: list[str] = []
    pkgs = {p["id"]: p for p in metadata.get("packages", [])}
    resolve_nodes = {n["id"]: n.get("deps", []) for n in metadata.get("resolve", {}).get("nodes", [])}

    for crate_name in mit_crate_names:
        roots = [p["id"] for p in metadata.get("packages", []) if p.get("name") == crate_name]
        if not roots:
            continue
        seen: set[str] = set()
        stack = [roots[0]]
        while stack:
            cur = stack.pop()
            if cur in seen:
                continue
            seen.add(cur)
            for dep in resolve_nodes.get(cur, []):
                # Skip dev-only dependencies when checking runtime binary licensing.
                dep_kinds = dep.get("dep_kinds") or []
                if dep_kinds and all(dk.get("kind") == "dev" for dk in dep_kinds):
                    continue
                stack.append(dep["pkg"])
        for pid in sorted(seen):
            pkg = pkgs.get(pid)
            if not pkg:
                continue
            pkg_name = pkg.get("name", pid)
            lic = pkg.get("license")
            if pkg.get("source") is None:
                # Workspace member reachable from MIT crate MUST itself be MIT.
                if lic != "MIT":
                    errors.append(
                        f"MIT crate `{crate_name}` depends on non-MIT workspace crate `{pkg_name}` "
                        f"(license={lic!r}) -> extract shared code into an MIT crate"
                    )
            else:
                ok, reason = is_license_allowed_for_mit_crate(lic)
                if not ok:
                    errors.append(
                        f"MIT crate `{crate_name}` transitively links `{pkg_name} {pkg.get('version', '')}`: "
                        f"{reason}"
                    )
    return errors


def _is_open_training_licence(licence: object) -> tuple[bool, str]:
    """Verify a wake-model training source carries an explicit commercial-safe open license."""
    if not isinstance(licence, str) or not licence.strip():
        return False, "missing licence string"
    bad = FORBIDDEN_TRAINING_LICENCE_RE.search(licence)
    if bad:
        return False, f"forbidden non-commercial/unverified token {bad.group(0)!r} in {licence!r}"
    if not OPEN_TRAINING_LICENCE_RE.search(licence):
        return False, f"licence {licence!r} is not an allowlisted commercial-safe open license (CC0 / CC BY 3.0 / CC BY 4.0 / Public Domain / MIT / Apache-2.0)"
    return True, "ok"


def check_open_model_assets(root: Path) -> list[str]:
    """Guard against re-introducing non-commercial stopword binaries or wake training corpora."""
    errors: list[str] = []
    for rel in FORBIDDEN_MODEL_PATHS:
        if (root / rel).exists():
            errors.append(
                f"{rel}: retired non-commercial stopword asset must not be re-introduced "
                "(keep Apache-2.0 wakewords/en/stop.tflite and CC0 wakewords/quickphrases/snooze.tflite)"
            )

    sources_path = root / "packaging/wake-pack/hey_quack.sources.json"
    if not sources_path.is_file():
        return errors

    try:
        data = json.loads(sources_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as exc:
        errors.append(f"packaging/wake-pack/hey_quack.sources.json: failed to parse JSON: {exc}")
        return errors

    if not isinstance(data, dict):
        errors.append("packaging/wake-pack/hey_quack.sources.json: root must be a JSON object")
        return errors

    def _audit_entry(section: str, name: str, entry: object) -> None:
        if not isinstance(entry, dict):
            errors.append(f"hey_quack.sources.json:{section}.{name}: expected object")
            return
        lic = entry.get("licence", entry.get("license"))
        ok, reason = _is_open_training_licence(lic)
        if not ok:
            errors.append(
                f"hey_quack.sources.json:{section}.{name}: {reason} -> move non-commercial voices to optional_eval_voices (test split only) or replace with CC0/CC-BY"
            )
        url = str(entry.get("url", ""))
        if "audioset" in name.lower() or "audioset" in url.lower():
            errors.append(
                f"hey_quack.sources.json:{section}.{name}: AudioSet YouTube clips are banned from training sources"
            )
        if section == "sound" and ("musan" in name.lower() or "musan" in url.lower()):
            allowed = entry.get("allowed_sources")
            if not isinstance(allowed, list) or not allowed:
                errors.append(
                    f"hey_quack.sources.json:{section}.{name}: MUSAN shard must specify explicit open `allowed_sources` (e.g. free-sound, sound-bible, rfm)"
                )

    if "encoder" in data:
        _audit_entry("encoder", "encoder", data["encoder"])
    for section in ("voices", "sound"):
        tbl = data.get(section)
        if not isinstance(tbl, dict):
            errors.append(f"hey_quack.sources.json:{section}: expected object")
            continue
        for name, entry in tbl.items():
            _audit_entry(section, name, entry)

    opt_eval = data.get("optional_eval_voices", {})
    if isinstance(opt_eval, dict):
        for name, entry in opt_eval.items():
            speakers = entry.get("speakers") if isinstance(entry, dict) else None
            if isinstance(speakers, dict) and any(k in speakers for k in ("train", "val")):
                errors.append(
                    f"hey_quack.sources.json:optional_eval_voices.{name}: optional eval voices must only declare `test` speakers, never `train`/`val`"
                )
    return errors


def audit_repo(root: Path, *, require_cargo_metadata: bool = False) -> tuple[dict[str, Any], int]:
    errors: list[str] = []
    manifests = _load_workspace_manifests(root)
    checked_mit: list[str] = []

    # 1. Verify required LICENSE-MIT files exist.
    for rel in REQUIRED_MIT_LICENSE_FILES:
        p = root / rel
        if not p.is_file() or "MIT License" not in p.read_text(encoding="utf-8", errors="replace"):
            errors.append(f"missing or invalid MIT license file: {rel}")

    # 2. Verify every present MIT crate declares license = "MIT", ships LICENSE-MIT, and only depends on MIT workspace crates.
    for crate_name in MIT_CRATES:
        if crate_name not in manifests:
            continue
        checked_mit.append(crate_name)
        cargo_toml, data = manifests[crate_name]
        pkg = data.get("package", {})
        if pkg.get("license") != "MIT":
            errors.append(
                f"{cargo_toml.relative_to(root)}: expected `license = \"MIT\"`, got {pkg.get('license')!r}"
            )
        lic_file = cargo_toml.parent / "LICENSE-MIT"
        if not lic_file.is_file():
            errors.append(f"{cargo_toml.parent.relative_to(root)}/LICENSE-MIT: missing MIT license text")

        for dep in sorted(_collect_deps(data)):
            if dep in manifests and dep not in MIT_CRATES:
                dep_lic = manifests[dep][1].get("package", {}).get("license", "workspace")
                errors.append(
                    f"{cargo_toml.relative_to(root)}: MIT crate `{crate_name}` cannot depend on "
                    f"non-MIT workspace crate `{dep}` (license={dep_lic!r})"
                )
            if "slint" in dep.lower():
                errors.append(
                    f"{cargo_toml.relative_to(root)}: MIT crate `{crate_name}` cannot depend on Slint crate `{dep}`"
                )

    # 3. Verify Cargo.lock does not wire any Slint or non-MIT workspace crate into MIT crates.
    lock_path = root / "Cargo.lock"
    if lock_path.is_file():
        lock = tomllib.loads(lock_path.read_text(encoding="utf-8"))
        by_name: dict[str, list[dict[str, Any]]] = {}
        for p in lock.get("package", []):
            by_name.setdefault(p["name"], []).append(p)
        for crate_name in checked_mit:
            seen: set[tuple[str, str]] = set()
            stack: list[tuple[str, str | None]] = [(crate_name, None)]
            while stack:
                n, v = stack.pop()
                for cand in by_name.get(n, []):
                    if v and cand.get("version") != v:
                        continue
                    key = (cand["name"], cand["version"])
                    if key in seen:
                        continue
                    seen.add(key)
                    if "slint" in cand["name"].lower():
                        errors.append(
                            f"Cargo.lock: MIT crate `{crate_name}` transitively reaches Slint crate `{cand['name']}`"
                        )
                    if cand["name"] in manifests and cand["name"] not in MIT_CRATES:
                        errors.append(
                            f"Cargo.lock: MIT crate `{crate_name}` transitively reaches non-MIT workspace crate `{cand['name']}`"
                        )
                    for d in cand.get("dependencies", []):
                        parts = d.split()
                        stack.append((parts[0], parts[1] if len(parts) > 1 else None))

    # 4. Enforce commercial-safe open licensing on bundled wake/stopword assets and training corpora.
    errors.extend(check_open_model_assets(root))

    # 5. Run full `cargo metadata` transitive SPDX check when cargo is available.
    metadata_checked = False
    cargo_bin = _find_cargo()
    if cargo_bin and (root / "Cargo.toml").is_file():
        cargo_env = dict(os.environ)
        cargo_dir = str(Path(cargo_bin).parent)
        cargo_env["PATH"] = f"{cargo_dir}{os.pathsep}{cargo_env.get('PATH', '')}"
        res = subprocess.run(
            [cargo_bin, "metadata", "--format-version", "1", "--locked", "--manifest-path", str(root / "Cargo.toml")],
            env=cargo_env,
            capture_output=True,
            text=True,
            check=False,
        )
        if res.returncode == 0 and res.stdout.strip():
            metadata_checked = True
            meta = json.loads(res.stdout)
            errors.extend(check_metadata_packages(meta, tuple(checked_mit)))
        elif require_cargo_metadata:
            errors.append(f"cargo metadata failed (rc={res.returncode}): {res.stderr.strip()}")
    elif require_cargo_metadata:
        errors.append("cargo binary not found for --require-cargo-metadata")

    report = {
        "ok": len(errors) == 0,
        "root": str(root),
        "mit_crates": checked_mit,
        "cargo_metadata_checked": metadata_checked,
        "errors": errors,
    }
    return report, (1 if errors else 0)


def run_self_test() -> int:
    failures: list[str] = []

    # Unit checks on SPDX evaluator.
    spdx_cases = (
        ("MIT", True),
        ("MIT OR Apache-2.0", True),
        ("MIT OR Apache-2.0 OR LGPL-2.1-or-later", True),
        ("MPL-2.0", True),
        ("CDLA-Permissive-2.0", True),
        ("BSD-3-Clause AND MIT", True),
        ("(GPL-3.0-only AND MIT) OR Apache-2.0", True),
        ("(MIT OR Apache-2.0) AND (BSD-3-Clause OR ISC)", True),
        ("Apache-2.0 WITH LLVM-exception", True),
        ("GPL-3.0-only AND (MIT OR Apache-2.0)", False),
        ("(MIT OR Apache-2.0) AND GPL-3.0-or-later", False),
        ("MIT WITH !!!", False),
        ("MIT OR invalid#license", False),
        ("((MIT)", False),
        ("GPL-3.0-or-later", False),
        ("GPL-3.0-only OR LicenseRef-Slint-Royalty-free-2.0", False),
        ("LGPL-2.1-only", False),
        ("AGPL-3.0-only", False),
        ("", False),
    )
    for expr, want in spdx_cases:
        got, _ = is_license_allowed_for_mit_crate(expr)
        if got != want:
            failures.append(f"spdx({expr!r}): expected {want}, got {got}")

    # Synthetic cargo metadata negative controls.
    clean_meta = {
        "packages": [
            {"id": "qa", "name": "quack-agent", "version": "0.3.1", "source": None, "license": "MIT"},
            {"id": "sym", "name": "symphonia", "version": "0.6.1", "source": "registry+crates.io", "license": "MPL-2.0"},
            {"id": "refi", "name": "r-efi", "version": "6.0.0", "source": "registry+crates.io", "license": "MIT OR Apache-2.0 OR LGPL-2.1-or-later"},
        ],
        "resolve": {
            "nodes": [
                {"id": "qa", "deps": [{"pkg": "sym", "dep_kinds": [{"kind": None}]}, {"pkg": "refi", "dep_kinds": [{"kind": None}]}]},
                {"id": "sym", "deps": []},
                {"id": "refi", "deps": []},
            ]
        },
    }
    if errs := check_metadata_packages(clean_meta, ("quack-agent",)):
        failures.append(f"clean metadata failed unexpectedly: {errs}")

    # Negative control 1: Slint crate sneaks into quack-agent.
    bad_slint = json.loads(json.dumps(clean_meta))
    bad_slint["packages"].append(
        {"id": "sl", "name": "slint", "version": "1.18.1", "source": "registry+crates.io", "license": "GPL-3.0-only OR LicenseRef-Slint-Royalty-free-2.0"}
    )
    bad_slint["resolve"]["nodes"][0]["deps"].append({"pkg": "sl", "dep_kinds": [{"kind": None}]})
    if not check_metadata_packages(bad_slint, ("quack-agent",)):
        failures.append("negative control missed Slint crate in quack-agent")

    # Negative control 2: GPL workspace crate linked by quack-agent.
    bad_ws = json.loads(json.dumps(clean_meta))
    bad_ws["packages"].append(
        {"id": "aud", "name": "audio", "version": "0.3.1", "source": None, "license": "GPL-3.0-or-later"}
    )
    bad_ws["resolve"]["nodes"][0]["deps"].append({"pkg": "aud", "dep_kinds": [{"kind": None}]})
    if not check_metadata_packages(bad_ws, ("quack-agent",)):
        failures.append("negative control missed GPL workspace crate in quack-agent")

    # Negative control 3: Temp repo with missing LICENSE-MIT + GPL dep in Cargo.toml.
    with tempfile.TemporaryDirectory() as td:
        p = Path(td)
        (p / "crates/quack-agent").mkdir(parents=True)
        (p / "crates/audio").mkdir(parents=True)
        (p / "ios/QuackCompanion").mkdir(parents=True)
        (p / "crates/audio/Cargo.toml").write_text('[package]\nname="audio"\nversion="0.1.0"\nlicense="GPL-3.0-or-later"\n')
        (p / "crates/quack-agent/Cargo.toml").write_text(
            '[package]\nname="quack-agent"\nversion="0.1.0"\nlicense="GPL-3.0-or-later"\n[dependencies]\naudio={path="../audio"}\n'
        )
        rep, rc = audit_repo(p)
        if rc == 0 or len(rep["errors"]) < 3:
            failures.append(f"temp repo negative control missed violations: {rep}")

    # Negative control 4: Non-commercial stopword + Apple/NC/AudioSet wake training sources fail closed.
    with tempfile.TemporaryDirectory() as td:
        p = Path(td)
        (p / "wakewords/stopwords").mkdir(parents=True)
        (p / "wakewords/stopwords/basta.tflite").write_bytes(b"fake")
        (p / "packaging/wake-pack").mkdir(parents=True)
        (p / "packaging/wake-pack/hey_quack.sources.json").write_text(
            json.dumps(
                {
                    "encoder": {"licence": "MIT"},
                    "voices": {
                        "apple-samantha": {"licence": "Apple macOS personal, non-commercial use"},
                        "l2arctic": {"licence": "CC BY-NC 4.0"},
                    },
                    "sound": {
                        "audioset-train-0": {"url": "https://example.invalid/audioset", "licence": "CC BY 4.0"},
                        "musan-unfiltered": {"url": "https://example.invalid/musan", "licence": "CC BY 3.0"},
                    },
                    "optional_eval_voices": {
                        "nc-eval": {"licence": "CC BY-NC 4.0", "speakers": {"train": [0, 1]}},
                    },
                }
            ),
            encoding="utf-8",
        )
        model_errs = check_open_model_assets(p)
        if len(model_errs) < 6:
            failures.append(f"open model negative control expected >=6 errors, got {len(model_errs)}: {model_errs}")

    if failures:
        for f in failures:
            print(f"FAIL: {f}", file=sys.stderr)
        return 1
    print(f"check-license-firewall: self-test ok ({len(spdx_cases)} SPDX cases + 4 negative controls + clean graph)")
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parent.parent)
    parser.add_argument("--json", action="store_true")
    parser.add_argument("--self-test", action="store_true")
    parser.add_argument("--require-cargo-metadata", action="store_true")
    args = parser.parse_args(argv)

    if args.self_test:
        return run_self_test()

    report, rc = audit_repo(args.root.resolve(), require_cargo_metadata=args.require_cargo_metadata)
    if args.json:
        print(json.dumps(report, indent=2))
    elif rc != 0:
        for err in report["errors"]:
            print(f"license-firewall: FAIL: {err}", file=sys.stderr)
    else:
        meta_note = " + cargo metadata" if report["cargo_metadata_checked"] else " (manifest + Cargo.lock)"
        print(f"check-license-firewall: ok (MIT crates: {', '.join(report['mit_crates'])}{meta_note})")
    return rc


if __name__ == "__main__":
    sys.exit(main())
