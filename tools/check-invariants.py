#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
"""Executable repository invariant linter replacing unstructured prose guardrails.

Enforces security, Slint UI, voice/WebRTC, systemd hardening, OS migration,
and Quiet Hardware design-token parity invariants directly against source files.
Supports `--json` for unified eval scorecards and `--self-test` to prove every
rule fails loudly on synthetic negative-control violations.
"""

from __future__ import annotations

import argparse
import json
import os
import pathlib
import re
import stat
import subprocess
import sys
import tempfile
import time
from typing import Any, Callable


def _blank_preserving_newlines(text: str) -> str:
    return "".join("\n" if ch == "\n" else " " for ch in text)


def _scan_rust_raw_string(src: str, pos: int) -> int | None:
    """If src[pos:] starts a Rust raw string (`r#*"..."#*`, `br#*"..."#*`, `cr#*"..."#*`), return end index."""
    n = len(src)
    i = pos
    if i < n and src[i] in ("b", "c") and i + 1 < n and src[i + 1] == "r":
        i += 2
    elif i < n and src[i] == "r":
        i += 1
    else:
        return None
    hashes = 0
    while i < n and src[i] == "#":
        hashes += 1
        i += 1
    if i >= n or src[i] != '"':
        return None
    i += 1
    closing = '"' + ("#" * hashes)
    end = src.find(closing, i)
    return n if end < 0 else end + len(closing)


def _scan_rust_string(src: str, pos: int) -> int:
    """Scan a normal quoted string starting at src[pos] == '\"'; return end index."""
    n = len(src)
    i = pos + 1
    while i < n:
        ch = src[i]
        if ch == "\\":
            i += 2
            continue
        if ch == '"':
            return i + 1
        i += 1
    return n


def _scan_rust_block_comment(src: str, pos: int) -> int:
    """Scan a nested Rust /* ... */ block comment starting at pos; return end index."""
    n = len(src)
    depth = 1
    i = pos + 2
    while i < n and depth > 0:
        if i + 1 < n and src[i] == "/" and src[i + 1] == "*":
            depth += 1
            i += 2
        elif i + 1 < n and src[i] == "*" and src[i + 1] == "/":
            depth -= 1
            i += 2
        else:
            i += 1
    return i


def _strip_rust_comments(src: str) -> str:
    """Remove Rust line and nested block comments outside string literals, preserving newlines."""
    out: list[str] = []
    n = len(src)
    i = 0
    while i < n:
        ch = src[i]
        if ch == "/" and i + 1 < n and src[i + 1] == "/":
            nl = src.find("\n", i + 2)
            end = n if nl < 0 else nl
            out.append(" " * (end - i))
            i = end
            continue
        if ch == "/" and i + 1 < n and src[i + 1] == "*":
            end = _scan_rust_block_comment(src, i)
            out.append(_blank_preserving_newlines(src[i:end]))
            i = end
            continue
        if ch in ("r", "b", "c"):
            raw_end = _scan_rust_raw_string(src, i)
            if raw_end is not None:
                out.append(src[i:raw_end])
                i = raw_end
                continue
        if ch == '"':
            end = _scan_rust_string(src, i)
            out.append(src[i:end])
            i = end
            continue
        out.append(ch)
        i += 1
    return "".join(out)


def _strip_rust_tests(src: str) -> str:
    """Remove only `#[cfg(test)]`-annotated items (blocks or `;` items) while preserving all trailing production code and line numbers."""
    n = len(src)
    out: list[str] = []
    i = 0
    cfg_re = re.compile(r"#\[\s*cfg\s*\(\s*test\s*\)\s*\]")

    while i < n:
        ch = src[i]
        # Skip comments & strings verbatim so we never trigger on `#[cfg(test)]` inside them.
        if ch == "/" and i + 1 < n and src[i + 1] == "/":
            nl = src.find("\n", i + 2)
            end = n if nl < 0 else nl
            out.append(src[i:end])
            i = end
            continue
        if ch == "/" and i + 1 < n and src[i + 1] == "*":
            end = _scan_rust_block_comment(src, i)
            out.append(src[i:end])
            i = end
            continue
        if ch in ("r", "b", "c"):
            raw_end = _scan_rust_raw_string(src, i)
            if raw_end is not None:
                out.append(src[i:raw_end])
                i = raw_end
                continue
        if ch == '"':
            end = _scan_rust_string(src, i)
            out.append(src[i:end])
            i = end
            continue

        if ch == "#":
            m = cfg_re.match(src, i)
            if m:
                start = i
                j = m.end()
                # Consume any stacked outer attributes + the annotated item up to its matching `}` or `;`.
                brace_depth = 0
                paren_depth = 0
                bracket_depth = 0
                seen_brace = False
                while j < n:
                    cj = src[j]
                    if cj == "/" and j + 1 < n and src[j + 1] == "/":
                        nl = src.find("\n", j + 2)
                        j = n if nl < 0 else nl + 1
                        continue
                    if cj == "/" and j + 1 < n and src[j + 1] == "*":
                        j = _scan_rust_block_comment(src, j)
                        continue
                    if cj in ("r", "b", "c"):
                        raw_end = _scan_rust_raw_string(src, j)
                        if raw_end is not None:
                            j = raw_end
                            continue
                    if cj == '"':
                        j = _scan_rust_string(src, j)
                        continue
                    if cj == "'" and j + 2 < n:
                        if src[j + 1] == "\\" and j + 3 < n and src[j + 3] == "'":
                            j += 4
                            continue
                        if src[j + 1] != "'" and src[j + 2] == "'":
                            j += 3
                            continue
                    if cj == "(":
                        paren_depth += 1
                    elif cj == ")" and paren_depth > 0:
                        paren_depth -= 1
                    elif cj == "[":
                        bracket_depth += 1
                    elif cj == "]" and bracket_depth > 0:
                        bracket_depth -= 1
                    elif cj == "{":
                        if paren_depth == 0 and bracket_depth == 0:
                            seen_brace = True
                        brace_depth += 1
                    elif cj == "}":
                        if brace_depth > 0:
                            brace_depth -= 1
                            if seen_brace and brace_depth == 0 and paren_depth == 0 and bracket_depth == 0:
                                j += 1
                                break
                    elif cj == ";" and brace_depth == 0 and paren_depth == 0 and bracket_depth == 0 and not seen_brace:
                        j += 1
                        break
                    j += 1
                out.append(_blank_preserving_newlines(src[start:j]))
                i = j
                continue

        out.append(ch)
        i += 1
    return "".join(out)


def _rust_prod_code(src: str) -> str:
    """Return Rust source with `#[cfg(test)]` items and comments removed, preserving line numbers."""
    return _strip_rust_comments(_strip_rust_tests(src))


def _line_of(text: str, pos: int) -> int:
    return text[:pos].count("\n") + 1


def _iter_rust_prod_files(root: pathlib.Path) -> list[pathlib.Path]:
    crates = root / "crates"
    if not crates.is_dir():
        return []
    out: list[pathlib.Path] = []
    for p in sorted(crates.rglob("*.rs")):
        rel = p.relative_to(root)
        if "third_party" in rel.parts or "tests" in rel.parts or "benches" in rel.parts:
            continue
        out.append(p)
    return out


def check_no_swallowed_invoke_sync(root: pathlib.Path) -> list[str]:
    errs: list[str] = []
    pat = re.compile(r"let\s+_\s*=\s*[^\n;]*invoke_sync")
    for p in _iter_rust_prod_files(root):
        src = _rust_prod_code(p.read_text(encoding="utf-8", errors="replace"))
        for m in pat.finditer(src):
            errs.append(f"{p.relative_to(root)}:{_line_of(src, m.start())}: swallowed invoke_sync error with `let _ =`")
    return errs


def check_no_danger_accept_invalid_certs(root: pathlib.Path) -> list[str]:
    errs: list[str] = []
    pat = re.compile(r"\bdanger_accept_invalid_certs\s*\(")
    for p in _iter_rust_prod_files(root):
        src = _rust_prod_code(p.read_text(encoding="utf-8", errors="replace"))
        for m in pat.finditer(src):
            errs.append(f"{p.relative_to(root)}:{_line_of(src, m.start())}: forbidden danger_accept_invalid_certs()")
    return errs


def check_guarded_image_decode(root: pathlib.Path) -> list[str]:
    """Every production image::load_from_memory must follow a header-dimension bomb check."""
    errs: list[str] = []
    for p in _iter_rust_prod_files(root):
        src = _rust_prod_code(p.read_text(encoding="utf-8", errors="replace"))
        lines = src.splitlines()
        for idx, line in enumerate(lines):
            if "image::load_from_memory" not in line:
                continue
            window = "\n".join(lines[max(0, idx - 20) : idx + 1])
            if "check_image_header_bounds" not in window and "into_dimensions" not in window:
                errs.append(
                    f"{p.relative_to(root)}:{idx + 1}: unguarded image::load_from_memory() "
                    "(must check ImageReader::into_dimensions() or check_image_header_bounds() first)"
                )
    return errs


def check_subprocess_env_clear(root: pathlib.Path) -> list[str]:
    """Every production Command::new (outside self-re-exec & PID-1 quack-init) must sanitize env."""
    errs: list[str] = []
    pat = re.compile(r"\bCommand::new\s*\(([^)]*)\)")
    for p in _iter_rust_prod_files(root):
        rel = p.relative_to(root).as_posix()
        if rel.startswith("crates/quack-init/"):
            continue
        src = _rust_prod_code(p.read_text(encoding="utf-8", errors="replace"))
        lines = src.splitlines()
        for idx, line in enumerate(lines):
            m = pat.search(line)
            if not m:
                continue
            arg = m.group(1).strip()
            window = "\n".join(lines[idx : min(len(lines), idx + 10)])
            # Self re-exec (`Command::new(exe)...exec()`) preserves process env intentionally.
            if arg in ("exe", "&exe") and ".exec()" in window:
                continue
            if (
                "env_clear(" in window
                or "apply_safe_subprocess_env(" in window
                or "apply_safe_tokio_subprocess_env(" in window
                or "apply_allowlisted_subprocess_env(" in window
                or "apply_allowlisted_tokio_subprocess_env(" in window
            ):
                continue
            errs.append(
                f"{rel}:{idx + 1}: Command::new({arg}) without env_clear() / apply_safe_subprocess_env() "
                "(leaks GEMINI_API_KEY/HA_TOKEN to child)"
            )
    return errs


def check_no_v1alpha_or_non_blocking_voice(root: pathlib.Path) -> list[str]:
    errs: list[str] = []
    voice_rs = root / "crates" / "quack-agent" / "src" / "voice.rs"
    if not voice_rs.is_file():
        return errs
    src = _rust_prod_code(voice_rs.read_text(encoding="utf-8", errors="replace"))
    for token in ("enableAffectiveDialog", "proactivity", "NON_BLOCKING"):
        for idx, line in enumerate(src.splitlines(), start=1):
            if token in line:
                errs.append(f"crates/quack-agent/src/voice.rs:{idx}: forbidden v1alpha/non-blocking token `{token}`")
    return errs


def check_no_banned_webrtc_aec3_config(root: pathlib.Path) -> list[str]:
    errs: list[str] = []
    for cargo in sorted(root.glob("**/Cargo.toml")):
        rel = cargo.relative_to(root)
        if "third_party" in rel.parts or "target" in rel.parts:
            continue
        for idx, line in enumerate(cargo.read_text(encoding="utf-8", errors="replace").splitlines(), start=1):
            code_part = line.split("#", 1)[0]
            if "experimental-aec3-config" in code_part:
                errs.append(f"{rel}:{idx}: forbidden `experimental-aec3-config` feature (breaks webrtc-system)")
    audio_src = root / "crates" / "audio" / "src"
    if audio_src.is_dir():
        for p in sorted(audio_src.rglob("*.rs")):
            src = _rust_prod_code(p.read_text(encoding="utf-8", errors="replace"))
            for idx, line in enumerate(src.splitlines(), start=1):
                if "HighPassFilter::default()" in line:
                    errs.append(f"{p.relative_to(root)}:{idx}: forbidden HighPassFilter::default() in Aec3")
    return errs


def check_ipv6_ssrf_centralized(root: pathlib.Path) -> list[str]:
    """Prevent ad-hoc `.to_ipv4()` / `.to_ipv4_mapped()` calls outside crates/quack-agent/src/security.rs."""
    errs: list[str] = []
    pat = re.compile(r"\.to_ipv4(?:_mapped)?\s*\(\s*\)")
    for p in _iter_rust_prod_files(root):
        rel = p.relative_to(root).as_posix()
        if rel == "crates/quack-agent/src/security.rs":
            continue
        src = _rust_prod_code(p.read_text(encoding="utf-8", errors="replace"))
        for m in pat.finditer(src):
            errs.append(
                f"{rel}:{_line_of(src, m.start())}: direct `{m.group(0)}` outside security.rs "
                "(use quack_agent::security::{is_blocked_ip, is_loopback_ip} so ::1/:: are checked first)"
            )
    return errs


def check_no_floating_latest_models(root: pathlib.Path) -> list[str]:
    errs: list[str] = []
    pat = re.compile(r'"(?:models/)?(?:gemini|gpt|claude)-[a-z0-9._-]*-latest"')
    targets = _iter_rust_prod_files(root)
    docs_agent = root / "tools" / "quack-docs-agent.py"
    if docs_agent.is_file():
        targets.append(docs_agent)
    for p in targets:
        raw = p.read_text(encoding="utf-8", errors="replace")
        src = _rust_prod_code(raw) if p.suffix == ".rs" else raw
        for idx, line in enumerate(src.splitlines(), start=1):
            code_part = line if p.suffix == ".rs" else line.split("#", 1)[0]
            if pat.search(code_part):
                errs.append(f"{p.relative_to(root)}:{idx}: floating `-latest` model alias in production code")
    return errs


def check_orient_stage_opaque(root: pathlib.Path) -> list[str]:
    errs: list[str] = []
    comp = root / "crates" / "spike-ui" / "ui" / "companion.slint"
    if not comp.is_file():
        return errs
    lines = comp.read_text(encoding="utf-8", errors="replace").splitlines()
    for idx, line in enumerate(lines):
        if "orient-stage := Rectangle" in line:
            # Inspect top-level properties of orient-stage before its first child element.
            for j in range(idx + 1, min(len(lines), idx + 30)):
                s = lines[j].strip()
                if s.startswith(("if ", "for ")) or ":=" in s or (s.endswith("{") and not s.startswith("//")):
                    break
                if re.match(r"^opacity\s*:", s):
                    errs.append(
                        f"crates/spike-ui/ui/companion.slint:{j + 1}: orient-stage must stay opaque "
                        "(parent opacity ghosts children during rotation)"
                    )
            break
    return errs


def check_no_banned_ui_patterns(root: pathlib.Path) -> list[str]:
    errs: list[str] = []
    ui_dir = root / "crates" / "spike-ui" / "ui"
    if not ui_dir.is_dir():
        return errs
    for p in sorted(ui_dir.rglob("*.slint")):
        rel = p.relative_to(root).as_posix()
        for idx, line in enumerate(p.read_text(encoding="utf-8", errors="replace").splitlines(), start=1):
            code_part = line.split("//", 1)[0]
            if "TV code: 482-910" in code_part:
                errs.append(f"{rel}:{idx}: banned placeholder string `TV code: 482-910`")
            if rel.startswith("crates/spike-ui/ui/design/") and re.search(r"satellite:\s*true", code_part):
                errs.append(f"{rel}:{idx}: banned `satellite: true` in design layer")
    return errs


def check_no_refcell_borrow_in_scrutinee(root: pathlib.Path) -> list[str]:
    """Catch `if let ... .borrow_mut()` / `match ... .borrow_mut()` in UI code (panic=abort)."""
    errs: list[str] = []
    ui_src = root / "crates" / "quack" / "src" / "ui"
    if not ui_src.is_dir():
        return errs
    pat = re.compile(r"\b(?:if\s+let|while\s+let|match)\b[^\n{]*\.borrow_mut\s*\(")
    for p in sorted(ui_src.rglob("*.rs")):
        src = _rust_prod_code(p.read_text(encoding="utf-8", errors="replace"))
        for idx, line in enumerate(src.splitlines(), start=1):
            if pat.search(line):
                errs.append(
                    f"{p.relative_to(root)}:{idx}: RefCell::borrow_mut() held in match/if-let scrutinee "
                    "(extract via take_due_pending_with / inner block before callbacks)"
                )
    return errs


def check_systemd_hardening(root: pathlib.Path) -> list[str]:
    errs: list[str] = []
    pkg = root / "packaging"
    if not pkg.is_dir():
        return errs

    # No retired upstream self-updater resurrection.
    for p in sorted(pkg.glob("home-companion-update*")):
        errs.append(f"{p.relative_to(root)}: retired root self-updater must not be reintroduced")

    strict_units = (
        "quack.service",
        "quack-camera-gate.service",
        "quack-camera-publisher.service",
        "mediamtx.service",
        "quack-sound-packs.service",
    )
    strict_required = (
        "NoNewPrivileges=yes",
        "ProtectSystem=strict",
        "ProtectHome=yes",
        "PrivateTmp=yes",
        "LockPersonality=yes",
        "SystemCallArchitectures=native",
    )
    for name in strict_units:
        unit = pkg / name
        if not unit.is_file():
            continue
        lines = {ln.strip() for ln in unit.read_text(encoding="utf-8", errors="replace").splitlines()}
        for req in strict_required:
            if req not in lines:
                errs.append(f"packaging/{name}: missing hardening directive `{req}`")
        if name == "quack.service" and "UMask=0077" not in lines:
            errs.append("packaging/quack.service: missing `UMask=0077`")

    web_unit = pkg / "quack-web.service"
    if web_unit.is_file():
        lines = {ln.strip() for ln in web_unit.read_text(encoding="utf-8", errors="replace").splitlines()}
        for req in ("NoNewPrivileges=yes", "ProtectSystem=strict", "ProtectHome=yes", "PrivateTmp=yes"):
            if req not in lines:
                errs.append(f"packaging/quack-web.service: missing hardening directive `{req}`")
    return errs


def check_camera_run_dir_0755_root(root: pathlib.Path) -> list[str]:
    errs: list[str] = []
    files: list[pathlib.Path] = []
    install_sh = root / "packaging" / "install.sh"
    if install_sh.is_file():
        files.append(install_sh)
    mig_dir = root / "os" / "migrations"
    if mig_dir.is_dir():
        files.extend(sorted(mig_dir.glob("*.sh")))

    saw_strict_entry = False
    for p in files:
        rel = p.relative_to(root).as_posix()
        for idx, line in enumerate(p.read_text(encoding="utf-8", errors="replace").splitlines(), start=1):
            s = line.strip()
            if s.startswith("#"):
                continue
            if re.search(r"d\s+/run/quack-camera\s+0755\s+root\s+root\b", s):
                saw_strict_entry = True
            if re.search(r"/run/quack-camera\b", s) and re.search(r"\b0?(?:77[0-7]|7[57][2367])\b", s):
                errs.append(f"{rel}:{idx}: /run/quack-camera must stay 0755 root root (never group/world writable)")
            if re.search(r"d\s+/run/quack-camera\s+(?!0755\s+root\s+root\b)", s):
                errs.append(f"{rel}:{idx}: /run/quack-camera tmpfiles entry must be `0755 root root`")
    if install_sh.is_file() and not saw_strict_entry:
        errs.append("packaging/install.sh: missing `d /run/quack-camera 0755 root root -` tmpfiles entry")
    return errs


def check_no_tailscale_funnel(root: pathlib.Path) -> list[str]:
    errs: list[str] = []
    for base in ("packaging", "os", "tools", "crates"):
        d = root / base
        if not d.is_dir():
            continue
        for p in sorted(d.rglob("*")):
            if not p.is_file() or p.name == "check-invariants.py":
                continue
            if p.suffix not in (".sh", ".py", ".rs", ".service", "") or "third_party" in p.parts:
                continue
            try:
                text = p.read_text(encoding="utf-8")
            except UnicodeDecodeError:
                continue
            for idx, line in enumerate(text.splitlines(), start=1):
                s = line.lstrip()
                if s.startswith(("#", "//")):
                    continue
                code_part = line.split("#", 1)[0] if p.suffix in (".sh", ".py", "") else line.split("//", 1)[0]
                if re.search(r"\btailscale\s+funnel\b", code_part) and not re.search(
                    r"(?:echo|printf|log|warn|err|print)\b.*tailscale\s+funnel", code_part
                ):
                    errs.append(f"{p.relative_to(root)}:{idx}: forbidden `tailscale funnel` (public internet exposure)")
    return errs


def check_systemd_kill_who_main(root: pathlib.Path) -> list[str]:
    errs: list[str] = []
    for base in ("packaging", "os", "tools"):
        d = root / base
        if not d.is_dir():
            continue
        for p in sorted(d.rglob("*")):
            if not p.is_file() or p.name == "check-invariants.py":
                continue
            if p.suffix not in (".sh", ".py", ".service", ""):
                continue
            try:
                text = p.read_text(encoding="utf-8")
            except UnicodeDecodeError:
                continue
            for idx, line in enumerate(text.splitlines(), start=1):
                s = line.lstrip()
                if s.startswith("#"):
                    continue
                if re.search(r"\bsystemctl\s+kill\b", s) and "--kill-who=main" not in s:
                    errs.append(
                        f"{p.relative_to(root)}:{idx}: `systemctl kill` must pass `--kill-who=main` "
                        "(otherwise systemd kills uxplay)"
                    )
    return errs


def check_os_migrations_contract(root: pathlib.Path) -> list[str]:
    errs: list[str] = []
    mig_dir = root / "os" / "migrations"
    if not mig_dir.is_dir():
        return errs
    name_re = re.compile(r"^\d{4}-[a-z0-9][a-z0-9-]*\.sh$")
    for p in sorted(mig_dir.iterdir()):
        rel = p.relative_to(root).as_posix()
        if p.name.startswith("."):
            continue
        if p.is_symlink() or not p.is_file():
            errs.append(f"{rel}: migration must be a regular non-symlink file")
            continue
        if not name_re.match(p.name):
            errs.append(f"{rel}: migration filename must match NNNN-short-name.sh")
        mode = stat.S_IMODE(p.lstat().st_mode)
        if mode != 0o644:
            errs.append(f"{rel}: migration must have exact mode 0644 (found {oct(mode)})")
        text = p.read_text(encoding="utf-8", errors="replace")
        lines = text.splitlines()
        first_line = lines[0] if lines else ""
        if first_line.startswith("#!"):
            errs.append(f"{rel}:1: migration must not include a `#!` shebang (invoked via bash by quack-os-migrate)")
        code_lines = [ln.split("#", 1)[0] for ln in lines if not ln.lstrip().startswith("#")]
        code = "\n".join(code_lines)
        if "QUACK_TARGET_ROOT" in code:
            if not re.search(r"\bEUID\b|id\s+-u", code):
                errs.append(
                    f"{rel}: QUACK_TARGET_ROOT must be gated on non-root UID (`${{EUID:-$(id -u)}} -ne 0`)"
                )
        if re.search(r"\b(?:root|TARGET_ROOT)\s*=\s*\"?\$\{?1(?::-|})", code):
            errs.append(
                f"{rel}: unguarded positional `$1` root override is forbidden in migrations"
            )
        res = subprocess.run(["bash", "-n", str(p)], capture_output=True, text=True, check=False)
        if res.returncode != 0:
            errs.append(f"{rel}: bash -n syntax error: {res.stderr.strip()}")
    return errs


def check_brand_token_parity_and_pure_mark(root: pathlib.Path) -> list[str]:
    errs: list[str] = []
    tokens_path = root / "brand" / "tokens.json"
    if not tokens_path.is_file():
        return errs
    tokens = json.loads(tokens_path.read_text(encoding="utf-8"))
    colors: dict[str, str] = tokens.get("colors", {})
    presets: dict[str, dict[str, str]] = tokens.get("accent_presets", {})
    radii: dict[str, Any] = tokens.get("radii", {})

    # 1. Pure Monolith Duck SVG check (single <path>, flat solid fill, no gradients/eyes/strokes).
    for mark_name in ("quack-mark.svg", "quack-mark-gold.svg", "quack-mark-dark.svg"):
        mp = root / "brand" / mark_name
        if not mp.is_file():
            continue
        svg = mp.read_text(encoding="utf-8", errors="replace")
        if len(re.findall(r"<path\b", svg)) != 1:
            errs.append(f"brand/{mark_name}: monolith mark must contain exactly 1 <path>")
        for banned in ("<linearGradient", "<radialGradient", "<circle", "<ellipse", "stroke="):
            if banned in svg:
                errs.append(f"brand/{mark_name}: forbidden detail `{banned}` on flat monolith mark")

    # 2. Slint tokens.slint parity with brand/tokens.json.
    slint_path = root / "crates" / "spike-ui" / "ui" / "design" / "tokens.slint"
    if slint_path.is_file():
        slint = slint_path.read_text(encoding="utf-8", errors="replace")
        slint_color_map = {
            "bg": "stage",
            "surface": "surface",
            "surface-2": "surface_elevated",
            "surface-3": "surface_pressed",
            "line": "hairline",
            "text": "ivory",
            "text-2": "muted",
            "text-3": "dim",
            "lamp": "lamp",
            "cool": "cool",
            "heat": "heat",
            "ok": "ok",
            "warn": "warn",
            "night": "night",
        }
        for prop, tok_key in slint_color_map.items():
            expected = colors.get(tok_key, "").lower()
            if not expected:
                continue
            m = re.search(rf"property\s*<color>\s*{re.escape(prop)}\s*:\s*(#[0-9a-fA-F]{{6,8}})", slint)
            if not m:
                errs.append(f"tokens.slint: missing color property `{prop}`")
            elif m.group(1).lower() != expected:
                errs.append(f"tokens.slint: `{prop}` is {m.group(1)} != brand/tokens.json `{tok_key}` ({expected})")
        for preset_name, pvals in presets.items():
            for hex_val in pvals.values():
                if hex_val.lower() not in slint.lower():
                    errs.append(f"tokens.slint: missing preset `{preset_name}` color {hex_val} from brand/tokens.json")
        for sprop, rkey in (("card-radius", "card"), ("tile-radius", "tile")):
            expected_px = f"{radii.get(rkey)}px"
            m = re.search(rf"property\s*<length>\s*{re.escape(sprop)}\s*:\s*(\d+px)", slint)
            if not m or m.group(1) != expected_px:
                errs.append(f"tokens.slint: `{sprop}` does not match brand/tokens.json radii.{rkey} ({expected_px})")

    # 3. WPE Canvas quack-base.css parity with brand/tokens.json.
    css_path = root / "crates" / "quack-agent" / "assets" / "canvas" / "quack-base.css"
    if css_path.is_file():
        css = css_path.read_text(encoding="utf-8", errors="replace")
        css_map = {
            "--bg": colors.get("obsidian", ""),
            "--surface": colors.get("surface", ""),
            "--surface-hi": colors.get("surface_elevated", ""),
            "--hairline": colors.get("hairline", ""),
            "--fg": colors.get("ivory", ""),
            "--muted": colors.get("muted", ""),
            "--accent": colors.get("accent_default", ""),
            "--coral": colors.get("coral", ""),
            "--sage": colors.get("ok", ""),
            "--radius": f"{radii.get('card')}px",
            "--radius-lg": f"{radii.get('tile')}px",
        }
        for var, expected in css_map.items():
            if not expected:
                continue
            m = re.search(rf"{re.escape(var)}\s*:\s*([^;\n]+);", css)
            if not m or m.group(1).strip().lower() != expected.lower():
                found = m.group(1).strip() if m else "<missing>"
                errs.append(f"quack-base.css: `{var}` is {found} != brand/tokens.json ({expected})")

    # 4. Core quack-agent crate stays free of board-specific Linux GPIO/framebuffer paths.
    agent_src = root / "crates" / "quack-agent" / "src"
    if agent_src.is_dir():
        for p in sorted(agent_src.rglob("*.rs")):
            src = _rust_prod_code(p.read_text(encoding="utf-8", errors="replace"))
            for hw_path in ("/dev/gpiochip", "/sys/class/gpio", "/dev/fb0"):
                if hw_path in src:
                    errs.append(f"{p.relative_to(root)}: board-specific path `{hw_path}` forbidden in quack-agent")

    return errs


CHECKS: list[tuple[str, Callable[[pathlib.Path], list[str]]]] = [
    ("no_swallowed_invoke_sync", check_no_swallowed_invoke_sync),
    ("no_danger_accept_invalid_certs", check_no_danger_accept_invalid_certs),
    ("guarded_image_decode", check_guarded_image_decode),
    ("subprocess_env_clear", check_subprocess_env_clear),
    ("no_v1alpha_or_non_blocking_voice", check_no_v1alpha_or_non_blocking_voice),
    ("no_banned_webrtc_aec3_config", check_no_banned_webrtc_aec3_config),
    ("ipv6_ssrf_centralized", check_ipv6_ssrf_centralized),
    ("no_floating_latest_models", check_no_floating_latest_models),
    ("orient_stage_opaque", check_orient_stage_opaque),
    ("no_banned_ui_patterns", check_no_banned_ui_patterns),
    ("no_refcell_borrow_in_scrutinee", check_no_refcell_borrow_in_scrutinee),
    ("systemd_hardening", check_systemd_hardening),
    ("camera_run_dir_0755_root", check_camera_run_dir_0755_root),
    ("no_tailscale_funnel", check_no_tailscale_funnel),
    ("systemd_kill_who_main", check_systemd_kill_who_main),
    ("os_migrations_contract", check_os_migrations_contract),
    ("brand_token_parity_and_pure_mark", check_brand_token_parity_and_pure_mark),
]


def run_all(root: pathlib.Path) -> list[dict[str, Any]]:
    results: list[dict[str, Any]] = []
    for name, fn in CHECKS:
        t0 = time.perf_counter()
        errs = fn(root)
        elapsed_ms = round((time.perf_counter() - t0) * 1000.0, 2)
        results.append(
            {
                "id": name,
                "status": "pass" if not errs else "fail",
                "duration_ms": elapsed_ms,
                "errors": errs,
            }
        )
    return results


def _write_file(path: pathlib.Path, content: str, mode: int | None = None) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8")
    if mode is not None:
        os.chmod(path, mode)


def run_self_test() -> int:
    """Negative-control falsification: prove every rule catches a synthetic violation."""
    cases: list[tuple[str, Callable[[pathlib.Path], list[str]], Callable[[pathlib.Path], None]]] = [
        (
            "no_swallowed_invoke_sync",
            check_no_swallowed_invoke_sync,
            lambda r: _write_file(r / "crates/quack/src/x.rs", "fn f() { let _ = invoke_sync(); }\n"),
        ),
        (
            "no_danger_accept_invalid_certs",
            check_no_danger_accept_invalid_certs,
            lambda r: _write_file(r / "crates/quack-agent/src/x.rs", "fn f() { client.danger_accept_invalid_certs(true); }\n"),
        ),
        (
            "guarded_image_decode",
            check_guarded_image_decode,
            lambda r: _write_file(
                r / "crates/quack-agent/src/x.rs",
                "// check_image_header_bounds mentioned only in comment\nfn f(b: &[u8]) { let _ = image::load_from_memory(b); }\n",
            ),
        ),
        (
            "subprocess_env_clear",
            check_subprocess_env_clear,
            lambda r: _write_file(
                r / "crates/quack/src/x.rs",
                '#[cfg(test)]\nuse quack_agent::security::is_safe_subprocess_env_key;\n\nfn trailing_prod() { let _ = Command::new("python3").status(); }\n',
            ),
        ),
        (
            "no_v1alpha_or_non_blocking_voice",
            check_no_v1alpha_or_non_blocking_voice,
            lambda r: _write_file(r / "crates/quack-agent/src/voice.rs", 'const X: &str = "enableAffectiveDialog";\n'),
        ),
        (
            "no_banned_webrtc_aec3_config",
            check_no_banned_webrtc_aec3_config,
            lambda r: _write_file(r / "crates/audio/src/apm.rs", "fn f() { let _ = HighPassFilter::default(); }\n"),
        ),
        (
            "ipv6_ssrf_centralized",
            check_ipv6_ssrf_centralized,
            lambda r: _write_file(r / "crates/quack-agent/src/foo.rs", "fn f(ip: Ipv6Addr) { let _ = ip.to_ipv4(); }\n"),
        ),
        (
            "ipv6_ssrf_centralized_mapped",
            check_ipv6_ssrf_centralized,
            lambda r: _write_file(r / "crates/quack-agent/src/bar.rs", "fn f(ip: Ipv6Addr) { let _ = ip.to_ipv4_mapped(); }\n"),
        ),
        (
            "no_floating_latest_models",
            check_no_floating_latest_models,
            lambda r: _write_file(r / "crates/quack-agent/src/voice.rs", 'const M: &str = "gemini-3.8-flash-latest";\n'),
        ),
        (
            "orient_stage_opaque",
            check_orient_stage_opaque,
            lambda r: _write_file(
                r / "crates/spike-ui/ui/companion.slint",
                "orient-stage := Rectangle {\n    opacity: 0.5;\n}\n",
            ),
        ),
        (
            "no_banned_ui_patterns",
            check_no_banned_ui_patterns,
            lambda r: _write_file(r / "crates/spike-ui/ui/x.slint", 'text: "TV code: 482-910";\n'),
        ),
        (
            "no_refcell_borrow_in_scrutinee",
            check_no_refcell_borrow_in_scrutinee,
            lambda r: _write_file(r / "crates/quack/src/ui/x.rs", "fn f() { if let Some(x) = self.inner.borrow_mut().take() {} }\n"),
        ),
        (
            "systemd_hardening",
            check_systemd_hardening,
            lambda r: _write_file(r / "packaging/quack.service", "[Service]\nNoNewPrivileges=yes\n"),
        ),
        (
            "camera_run_dir_0755_root",
            check_camera_run_dir_0755_root,
            lambda r: _write_file(r / "packaging/install.sh", "d /run/quack-camera 0775 root quack -\n"),
        ),
        (
            "no_tailscale_funnel",
            check_no_tailscale_funnel,
            lambda r: _write_file(r / "packaging/t.sh", "tailscale funnel 8080\n"),
        ),
        (
            "systemd_kill_who_main",
            check_systemd_kill_who_main,
            lambda r: _write_file(r / "tools/sig.sh", "systemctl kill -s USR1 quack.service\n"),
        ),
        (
            "os_migrations_contract",
            check_os_migrations_contract,
            lambda r: _write_file(r / "os/migrations/0099-bad.sh", "#!/bin/bash\necho hi\n", mode=0o755),
        ),
        (
            "os_migrations_contract_mode_0666",
            check_os_migrations_contract,
            lambda r: _write_file(r / "os/migrations/0098-world-writable.sh", "set -eu\n", mode=0o666),
        ),
        (
            "os_migrations_contract_unguarded_target_root",
            check_os_migrations_contract,
            lambda r: _write_file(
                r / "os/migrations/0097-unguarded-root.sh",
                'set -eu\nTARGET_ROOT="${QUACK_TARGET_ROOT:-}"\n',
                mode=0o644,
            ),
        ),
        (
            "os_migrations_contract_unguarded_pos1",
            check_os_migrations_contract,
            lambda r: _write_file(
                r / "os/migrations/0096-pos1.sh",
                "set -eu\nroot=${1:-/}\n",
                mode=0o644,
            ),
        ),
        (
            "brand_token_parity_and_pure_mark",
            check_brand_token_parity_and_pure_mark,
            lambda r: (
                _write_file(
                    r / "brand/tokens.json",
                    json.dumps(
                        {
                            "colors": {"stage": "#03050d", "obsidian": "#000000", "surface": "#101116"},
                            "accent_presets": {},
                            "radii": {"card": 14, "tile": 16},
                        }
                    ),
                ),
                _write_file(
                    r / "brand/quack-mark.svg",
                    '<svg><path d="M0 0"/><circle cx="1" cy="1" r="1"/></svg>\n',
                ),
                _write_file(
                    r / "crates/spike-ui/ui/design/tokens.slint",
                    "out property <color> bg: #ffffff;\n",
                ),
            ),
        ),
    ]

    failed = 0
    for name, fn, setup in cases:
        with tempfile.TemporaryDirectory(prefix=f"inv-neg-{name}-") as td:
            root = pathlib.Path(td)
            setup(root)
            errs = fn(root)
            if not errs:
                print(f"self-test FAIL: {name} did NOT catch synthetic negative-control violation", file=sys.stderr)
                failed += 1
    if failed:
        return 1
    print(f"check-invariants self-test: ok ({len(cases)}/{len(cases)} negative controls caught)")
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=pathlib.Path, default=pathlib.Path(__file__).resolve().parent.parent)
    parser.add_argument("--json", action="store_true", help="Emit JSON scorecard")
    parser.add_argument("--self-test", action="store_true", help="Run negative-control falsification suite")
    args = parser.parse_args(argv)

    if args.self_test:
        return run_self_test()

    t0 = time.perf_counter()
    results = run_all(args.root.resolve())
    total_ms = round((time.perf_counter() - t0) * 1000.0, 2)
    passed = sum(1 for r in results if r["status"] == "pass")
    failed = sum(1 for r in results if r["status"] == "fail")

    if args.json:
        print(
            json.dumps(
                {
                    "schema_version": 1,
                    "suite": "invariants",
                    "passed": passed,
                    "failed": failed,
                    "total_ms": total_ms,
                    "checks": results,
                },
                indent=2,
            )
        )
    else:
        if failed == 0:
            print(f"check-invariants: ok ({passed}/{len(results)} invariant checks passed in {total_ms:.0f}ms)")
        else:
            for r in results:
                for err in r["errors"]:
                    print(f"check-invariants: FAIL [{r['id']}]: {err}", file=sys.stderr)
            print(
                f"check-invariants: FAIL ({failed}/{len(results)} checks failed)",
                file=sys.stderr,
            )
    return 0 if failed == 0 else 1


if __name__ == "__main__":
    raise SystemExit(main())
