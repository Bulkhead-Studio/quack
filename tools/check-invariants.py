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


def _peek_next_ident(src: str, pos: int) -> tuple[str, int]:
    """Return (ident, end_pos) skipping whitespace/comments from pos, or ('', pos)."""
    n = len(src)
    i = pos
    while i < n:
        ch = src[i]
        if ch.isspace():
            i += 1
        elif ch == "/" and i + 1 < n and src[i + 1] == "/":
            nl = src.find("\n", i + 2)
            i = n if nl < 0 else nl + 1
        elif ch == "/" and i + 1 < n and src[i + 1] == "*":
            i = _scan_rust_block_comment(src, i)
        else:
            break
    if i < n and (src[i].isalpha() or src[i] == "_"):
        j = i + 1
        while j < n and (src[j].isalnum() or src[j] == "_"):
            j += 1
        return src[i:j], j
    return "", i


def _skip_rust_outer_attrs_and_ws(src: str, pos: int) -> int:
    """Advance past whitespace, comments, and stacked #[...] outer attributes."""
    n = len(src)
    i = pos
    while i < n:
        ch = src[i]
        if ch.isspace():
            i += 1
        elif ch == "/" and i + 1 < n and src[i + 1] == "/":
            nl = src.find("\n", i + 2)
            i = n if nl < 0 else nl + 1
        elif ch == "/" and i + 1 < n and src[i + 1] == "*":
            i = _scan_rust_block_comment(src, i)
        elif ch == "#" and i + 1 < n and src[i + 1] == "[":
            depth = 1
            j = i + 2
            while j < n and depth > 0:
                cj = src[j]
                if cj == '"':
                    j = _scan_rust_string(src, j)
                    continue
                if cj == "[":
                    depth += 1
                elif cj == "]":
                    depth -= 1
                j += 1
            i = j
        else:
            break
    return i


def _classify_cfg_test_target(src: str, pos: int) -> str:
    """Return 'semicolon', 'item', or 'member' for the Rust syntax following #[cfg(test)]."""
    i = _skip_rust_outer_attrs_and_ws(src, pos)
    kw, after_kw = _peek_next_ident(src, i)
    if kw == "pub":
        k = _skip_rust_outer_attrs_and_ws(src, after_kw)
        if k < len(src) and src[k] == "(":
            pdepth = 1
            k += 1
            while k < len(src) and pdepth > 0:
                if src[k] == "(":
                    pdepth += 1
                elif src[k] == ")":
                    pdepth -= 1
                k += 1
        kw, after_kw = _peek_next_ident(src, k)
    if kw in ("use", "type", "static"):
        return "semicolon"
    if kw == "const":
        nxt, _ = _peek_next_ident(src, after_kw)
        return "item" if nxt in ("fn", "unsafe", "extern") else "semicolon"
    if kw in ("mod", "fn", "async", "unsafe", "extern", "trait", "impl", "macro_rules", "struct", "enum"):
        return "item"
    return "member"


def _strip_rust_tests(src: str) -> str:
    """Remove only `#[cfg(test)]`-annotated items, fields, variants, or `;` statements while preserving line numbers."""
    n = len(src)
    out: list[str] = []
    i = 0
    cfg_re = re.compile(r"#\[\s*cfg\s*\(\s*test\s*\)\s*\]")

    while i < n:
        ch = src[i]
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
                kind = _classify_cfg_test_target(src, j)
                j = _skip_rust_outer_attrs_and_ws(src, j)
                brace_depth = 0
                paren_depth = 0
                bracket_depth = 0
                angle_depth = 0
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
                    elif kind == "member" and brace_depth == 0 and paren_depth == 0 and bracket_depth == 0:
                        if cj == "<" and not (j + 1 < n and src[j + 1] in ("<", "=")):
                            angle_depth += 1
                        elif cj == ">" and angle_depth > 0 and not (j > 0 and src[j - 1] in ("-", "=")):
                            angle_depth -= 1
                        elif cj == "{":
                            seen_brace = True
                            brace_depth += 1
                        elif cj == "}":
                            # Unmatched `}` closes the enclosing struct/enum/block; stop BEFORE it.
                            break
                        elif cj in (",", ";") and angle_depth == 0:
                            j += 1
                            break
                    elif cj == "{":
                        if paren_depth == 0 and bracket_depth == 0:
                            seen_brace = True
                        brace_depth += 1
                    elif cj == "}":
                        if brace_depth > 0:
                            brace_depth -= 1
                            if (
                                kind == "item"
                                and seen_brace
                                and brace_depth == 0
                                and paren_depth == 0
                                and bracket_depth == 0
                            ):
                                j += 1
                                break
                        elif kind == "member":
                            break
                    elif cj == ";" and brace_depth == 0 and paren_depth == 0 and bracket_depth == 0:
                        if kind == "semicolon" or (kind == "item" and not seen_brace) or kind == "member":
                            j += 1
                            break
                    j += 1
                out.append(_blank_preserving_newlines(src[start:j]))
                i = j
                continue

        out.append(ch)
        i += 1
    return "".join(out)


_RUST_PROD_CACHE: dict[tuple[pathlib.Path, int, int], str] = {}


def _rust_prod_code(src: str) -> str:
    """Return Rust source with `#[cfg(test)]` items and comments removed, preserving line numbers."""
    return _strip_rust_comments(_strip_rust_tests(src))


def _read_rust_prod_code(path: pathlib.Path) -> str:
    st = path.stat()
    key = (path, st.st_mtime_ns, st.st_size)
    cached = _RUST_PROD_CACHE.get(key)
    if cached is not None:
        return cached
    stripped = _rust_prod_code(path.read_text(encoding="utf-8", errors="replace"))
    _RUST_PROD_CACHE[key] = stripped
    return stripped


def _line_of(text: str, pos: int) -> int:
    return text[:pos].count("\n") + 1


def _iter_rust_prod_files(root: pathlib.Path) -> list[pathlib.Path]:
    crates = root / "crates"
    if not crates.is_dir():
        return []
    out: list[pathlib.Path] = []
    for p in sorted(crates.rglob("*.rs")):
        rel = p.relative_to(root)
        if "third_party" in rel.parts or "tests" in rel.parts or "benches" in rel.parts or p.name == "tests.rs":
            continue
        out.append(p)
    return out


def check_no_swallowed_invoke_sync(root: pathlib.Path) -> list[str]:
    errs: list[str] = []
    pat = re.compile(r"let\s+_\s*=\s*[^\n;]*invoke_sync")
    for p in _iter_rust_prod_files(root):
        src = _read_rust_prod_code(p)
        for m in pat.finditer(src):
            errs.append(f"{p.relative_to(root)}:{_line_of(src, m.start())}: swallowed invoke_sync error with `let _ =`")
    return errs


def check_no_danger_accept_invalid_certs(root: pathlib.Path) -> list[str]:
    errs: list[str] = []
    pat = re.compile(r"\bdanger_accept_invalid_certs\s*\(")
    for p in _iter_rust_prod_files(root):
        src = _read_rust_prod_code(p)
        for m in pat.finditer(src):
            errs.append(f"{p.relative_to(root)}:{_line_of(src, m.start())}: forbidden danger_accept_invalid_certs()")
    return errs


def check_guarded_image_decode(root: pathlib.Path) -> list[str]:
    """Every production image::load_from_memory must follow a header-dimension bomb check in the same function."""
    errs: list[str] = []
    decode_pat = re.compile(r"\bimage::load_from_memory(?:_with_format)?\s*\(")
    fn_pat = re.compile(r"\bfn\s+[A-Za-z_][A-Za-z0-9_]*")
    guard_pat = re.compile(r"(?:\bcheck_image_header_bounds\s*\(|\.into_dimensions\s*\()")
    for p in _iter_rust_prod_files(root):
        src = _read_rust_prod_code(p)
        fn_starts = [m.start() for m in fn_pat.finditer(src)]
        for m in decode_pat.finditer(src):
            pos = m.start()
            fn_start = max((s for s in fn_starts if s <= pos), default=0)
            window = src[fn_start:pos]
            if not guard_pat.search(window):
                errs.append(
                    f"{p.relative_to(root)}:{_line_of(src, pos)}: unguarded image::load_from_memory() "
                    "(must invoke ImageReader::into_dimensions() or check_image_header_bounds() in the same function first)"
                )
    return errs


def check_subprocess_env_clear(root: pathlib.Path) -> list[str]:
    """Every production Command::new (outside self-re-exec & PID-1 quack-init) must sanitize its own command env."""
    errs: list[str] = []
    pat = re.compile(r"\bCommand::new\s*\(([^)]*)\)")
    helper_pat = re.compile(
        r"\.env_clear\s*\(|\bapply_(?:safe|allowlisted)(?:_tokio)?_subprocess_env\s*\("
    )
    for p in _iter_rust_prod_files(root):
        rel = p.relative_to(root).as_posix()
        if rel.startswith("crates/quack-init/"):
            continue
        src = _read_rust_prod_code(p)
        matches = list(pat.finditer(src))
        for idx, m in enumerate(matches):
            arg = m.group(1).strip()
            start = m.start()
            # Scan forward only up to the next Command::new or `.exec()`/`.status()`/`.output()`/`.spawn()` terminal call
            # (or 800 chars max), so unrelated later statements never satisfy an earlier Command::new.
            next_cmd = matches[idx + 1].start() if idx + 1 < len(matches) else len(src)
            chunk = src[start : min(next_cmd, start + 800)]
            if arg in ("exe", "&exe") and ".exec()" in chunk:
                continue
            # If Command::new(...) is immediately invoked inline (ends with `;` containing `.status`/`.output`/`.spawn`),
            # only inspect up to that statement `;`; otherwise allow variable binding + apply_*_subprocess_env up to invoke.
            semi = chunk.find(";")
            stmt = chunk[: semi + 1] if semi >= 0 else chunk
            if helper_pat.search(stmt):
                continue
            if semi >= 0 and re.search(r"\.(?:spawn|output|status|exec)\s*\(", stmt):
                errs.append(
                    f"{rel}:{_line_of(src, start)}: Command::new({arg}) without env_clear() / apply_safe_subprocess_env() "
                    "(leaks GEMINI_API_KEY/HA_TOKEN to child)"
                )
                continue
            tail = chunk
            term = re.search(r"\.(?:spawn|output|status|exec)\s*\([^;]*;", tail)
            if term:
                tail = tail[: term.end()]
            if not helper_pat.search(tail):
                errs.append(
                    f"{rel}:{_line_of(src, start)}: Command::new({arg}) without env_clear() / apply_safe_subprocess_env() "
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
            src = _read_rust_prod_code(p)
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
        src = _read_rust_prod_code(p)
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
    """Catch single- or multi-line `if let` / `while let` / `match` scrutinees holding `.borrow_mut()`."""
    errs: list[str] = []
    ui_src = root / "crates" / "quack" / "src" / "ui"
    if not ui_src.is_dir():
        return errs
    pat = re.compile(
        r"\b(?:if|while)\s+let\b[^;{=]*=\s*[^;{]*\.borrow_mut\s*\("
        r"|\bmatch\b[^{;]*\.borrow_mut\s*\(",
        re.DOTALL,
    )
    for p in sorted(ui_src.rglob("*.rs")):
        src = _read_rust_prod_code(p)
        for m in pat.finditer(src):
            errs.append(
                f"{p.relative_to(root)}:{_line_of(src, m.start())}: RefCell::borrow_mut() held in match/if-let scrutinee "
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
        if name == "quack.service":
            # WHY: the body spawns `quack-web --canvas`; WPE WebKit's bubblewrap sandbox needs namespaces.
            for ln in lines:
                if ln.startswith("RestrictNamespaces=") and ln.split("=", 1)[1].strip().lower() not in ("", "no", "false"):
                    errs.append(
                        "packaging/quack.service: `RestrictNamespaces=` kills the bubblewrap sandbox of "
                        "`quack-web --canvas` (omit it, as in quack-web.service)"
                    )

    web_unit = pkg / "quack-web.service"
    if web_unit.is_file():
        lines = {ln.strip() for ln in web_unit.read_text(encoding="utf-8", errors="replace").splitlines()}
        for req in ("NoNewPrivileges=yes", "ProtectSystem=strict", "ProtectHome=yes", "PrivateTmp=yes"):
            if req not in lines:
                errs.append(f"packaging/quack-web.service: missing hardening directive `{req}`")
    return errs


def check_airplay_firewall_ports(root: pathlib.Path) -> list[str]:
    """UxPlay `-p 6010 -hls 2` uses TCP 6010-6012 (6012 = HLS video); the LAN rules must open all three."""
    nft = root / "packaging" / "quack.nft"
    if not nft.is_file():
        return []
    text = nft.read_text(encoding="utf-8", errors="replace")
    errs: list[str] = []
    for family, lan in (("ip", "$LAN_V4"), ("ip6", "$LAN_V6")):
        if not re.search(rf"^\s*{family} saddr {re.escape(lan)} tcp dport 6010-6012 accept\b", text, re.M):
            errs.append(f"packaging/quack.nft: missing `{family} saddr {lan} tcp dport 6010-6012 accept` (AirPlay HLS on TCP 6012)")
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


def _strip_shell_functions(lines: list[str]) -> list[str]:
    """Return top-level shell lines with helper function bodies (`name() { ... }`) excluded."""
    out: list[str] = []
    in_fn = False
    depth = 0
    fn_start_re = re.compile(r"^\s*(?:function\s+)?[A-Za-z_][A-Za-z0-9_]*\s*(?:\(\s*\))?\s*\{\s*$")
    for raw in lines:
        code_part = raw.split("#", 1)[0]
        if not in_fn and fn_start_re.match(code_part):
            in_fn = True
            depth = code_part.count("{") - code_part.count("}")
            if depth <= 0:
                in_fn = False
                depth = 0
            continue
        if in_fn:
            depth += code_part.count("{") - code_part.count("}")
            if depth <= 0:
                in_fn = False
                depth = 0
            continue
        out.append(code_part)
    return out


def check_os_migrations_contract(root: pathlib.Path) -> list[str]:
    errs: list[str] = []
    mig_dir = root / "os" / "migrations"
    if not mig_dir.is_dir():
        return errs
    name_re = re.compile(r"^\d{4}-[a-z0-9][a-z0-9-]*\.sh$")
    uid_guard_re = re.compile(
        r"(?:\$\{?EUID\b|\$\(\s*id\s+-u\s*\)|`id\s+-u`)[^\n#]*(?:-ne\s+0|!=\s*\"?0\"?)"
    )
    pos1_root_assign_re = re.compile(
        r"^\s*(?:export\s+)?[A-Za-z_]*root[A-Za-z0-9_]*\s*=\s*\"?\$\{?1\b",
        re.IGNORECASE | re.MULTILINE,
    )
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
            if not uid_guard_re.search(code):
                errs.append(
                    f"{rel}: QUACK_TARGET_ROOT must be gated on an actual non-root UID check (`EUID`/`id -u` `-ne 0`)"
                )
        top_code = "\n".join(_strip_shell_functions(lines))
        for m in pos1_root_assign_re.finditer(top_code):
            prefix = top_code[: m.start()]
            has_abs_case = bool(re.search(r'case\s+"?\$1"?\s+in\b[\s\S]{0,200}/\*\)\s*$', prefix))
            has_dir_check = bool(re.search(r'\[\s+!\s+-d\s+"?\$1"?\s+\]|-d\s+"?\$1"?', prefix))
            if not (has_abs_case and has_dir_check):
                errs.append(
                    f"{rel}: unguarded positional `$1` root override is forbidden in migrations"
                )
        res = subprocess.run(["bash", "-n", str(p)], capture_output=True, text=True, check=False)
        if res.returncode != 0:
            errs.append(f"{rel}: bash -n syntax error: {res.stderr.strip()}")
    return errs


def check_brand_token_parity_and_pure_mark(root: pathlib.Path) -> list[str]:
    errs: list[str] = []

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

    # 2. Core quack-agent crate stays free of board-specific Linux GPIO/framebuffer paths.
    agent_src = root / "crates" / "quack-agent" / "src"
    if agent_src.is_dir():
        for p in sorted(agent_src.rglob("*.rs")):
            src = _read_rust_prod_code(p)
            for hw_path in ("/dev/gpiochip", "/sys/class/gpio", "/dev/fb0"):
                if hw_path in src:
                    errs.append(f"{p.relative_to(root)}: board-specific path `{hw_path}` forbidden in quack-agent")

    tokens_path = root / "brand" / "tokens.json"
    if tokens_path.is_file():
        tokens = json.loads(tokens_path.read_text(encoding="utf-8"))
        version = tokens.get("version", 1)
        if version < 2:
            errs.append(f"brand/tokens.json: expected version >= 2 for Quack OS v3 tokens, got {version}")
        colors: dict[str, str] = tokens.get("colors", {})
        palettes: dict[str, dict[str, str]] = tokens.get("palettes", {})
        radii: dict[str, Any] = tokens.get("radii", {})
        typography: dict[str, Any] = tokens.get("typography", {})
        motion: dict[str, Any] = tokens.get("motion", {})

        # 3a. Zero-Pill & Night/Sleep stillness gates in brand/tokens.json.
        if "pill" in radii:
            errs.append("brand/tokens.json: retired capsule pill radius (`radii.pill`) forbidden in Zero-Pill v2 tokens")
        for rkey, rval in radii.items():
            if isinstance(rval, (int, float)) and rval >= 999:
                errs.append(f"brand/tokens.json: retired capsule pill radius `radii.{rkey}: {rval}` (>= 999) forbidden")
        if motion.get("night_sleep_still") is False or motion.get("sleep_still") is False:
            errs.append("brand/tokens.json: Night/Sleep stillness (`motion.night_sleep_still` / `sleep_still`) must be true")
        if palettes:
            for req_pal in ("citrus", "alabaster", "lagoon", "night"):
                if req_pal not in palettes or not isinstance(palettes[req_pal], dict) or not palettes[req_pal]:
                    errs.append(f"brand/tokens.json: missing required v3 palette `{req_pal}`")

        # 3b. Slint tokens.slint parity with brand/tokens.json v2.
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
                "danger": "danger",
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

            # Every palette token in citrus / alabaster / lagoon / night must match its Slint property expression.
            for pal_name, pvals in palettes.items():
                if not isinstance(pvals, dict):
                    continue
                for pkey, hex_val in pvals.items():
                    sprop = pkey.replace("_", "-")
                    m = re.search(rf"property\s*<color>\s*{re.escape(sprop)}\s*:([^;]+);", slint, re.DOTALL)
                    if not m:
                        errs.append(f"tokens.slint: missing v3 palette property `{sprop}` (from palette `{pal_name}`)")
                    elif hex_val.lower() not in m.group(1).lower():
                        errs.append(
                            f"tokens.slint: `{sprop}` missing `{pal_name}` color {hex_val} from brand/tokens.json"
                        )

            for rkey in ("bezel", "screen", "card", "tile", "plate", "track", "control", "key", "stamp", "thumb"):
                if rkey not in radii:
                    continue
                sprop = f"{rkey}-radius"
                expected_px = f"{radii[rkey]}px"
                m = re.search(rf"property\s*<length>\s*{re.escape(sprop)}\s*:\s*(\d+px)", slint)
                if not m or m.group(1) != expected_px:
                    errs.append(f"tokens.slint: `{sprop}` does not match brand/tokens.json radii.{rkey} ({expected_px})")

            for mkey in ("orient_ms", "top_bar_enter_ms", "top_bar_exit_ms", "press_ms", "palette_morph_ms"):
                if mkey not in motion:
                    continue
                sprop = mkey.replace("_", "-")
                expected_ms = f"{motion[mkey]}ms"
                m = re.search(rf"property\s*<duration>\s*{re.escape(sprop)}\s*:\s*(\d+ms)", slint)
                if not m or m.group(1) != expected_ms:
                    errs.append(f"tokens.slint: `{sprop}` does not match brand/tokens.json motion.{mkey} ({expected_ms})")

        # 4. WPE Canvas quack-base.css parity with brand/tokens.json v2 (Citrus default + semantic reality).
        css_path = root / "crates" / "quack-agent" / "assets" / "canvas" / "quack-base.css"
        if css_path.is_file():
            css = css_path.read_text(encoding="utf-8", errors="replace")
            citrus = palettes.get("citrus", {})
            css_map = {
                "--bg": citrus.get("screen_bg", colors.get("obsidian", "")),
                "--surface": citrus.get("panel", colors.get("surface", "")),
                "--surface-hi": citrus.get("raised_bg", colors.get("surface_elevated", "")),
                "--track": citrus.get("track_bg", ""),
                "--hairline": citrus.get("rule_top", colors.get("hairline", "")),
                "--fg": citrus.get("ink_white", colors.get("ivory", "")),
                "--muted": citrus.get("idle_ink", colors.get("muted", "")),
                "--accent": citrus.get("panel_accent", colors.get("accent_default", "")),
                "--on-accent": citrus.get("sky_ink", ""),
                "--coral": colors.get("coral", ""),
                "--sage": colors.get("ok", ""),
                "--radius": f"{radii['card']}px" if "card" in radii else "",
                "--radius-lg": f"{radii['tile']}px" if "tile" in radii else "",
                "--radius-control": f"{radii['control']}px" if "control" in radii else "",
            }
            for var, expected in css_map.items():
                if not expected:
                    continue
                m = re.search(rf"{re.escape(var)}\s*:\s*([^;\n]+);", css)
                if not m or m.group(1).strip().lower() != expected.lower():
                    found = m.group(1).strip() if m else "<missing>"
                    errs.append(f"quack-base.css: `{var}` is {found} != brand/tokens.json ({expected})")
            sans_font = typography.get("sans", "")
            hebrew_font = typography.get("hebrew_fallback", "")
            m_font = re.search(r"--font-sans\s*:\s*([^;\n]+);", css)
            if sans_font and (not m_font or sans_font.lower() not in m_font.group(1).lower()):
                errs.append(f"quack-base.css: `--font-sans` missing brand/tokens.json typography.sans ({sans_font})")
            if hebrew_font and (not m_font or hebrew_font.lower() not in m_font.group(1).lower()):
                errs.append(
                    f"quack-base.css: `--font-sans` missing brand/tokens.json typography.hebrew_fallback ({hebrew_font})"
                )

    # 5. Zero-Pill throughout the shell, and Night/Sleep stillness on the primitives.
    ui_dir = root / "crates/spike-ui/ui"
    for path in sorted(ui_dir.rglob("*.slint")):
        src = _strip_rust_comments(path.read_text(encoding="utf-8"))
        src = re.sub(r'"(?:\\.|[^"\\])*"', lambda m: _blank_preserving_newlines(m[0]), src)
        radius = r"\bborder-(?:(?:top|bottom)-(?:left|right)-)?radius\s*:\s*(?:\(\s*)*(\d+(?:\.\d+)?)px\b"
        for match in re.finditer(radius, src):
            if float(match[1]) >= 999.0:
                errs.append(
                    f"{path.relative_to(root)}:{_line_of(src, match.start())}: zero-pill violation "
                    f"({match[1]}px). Use Theme.control-radius, Theme.key-radius, Theme.track-radius "
                    "or self.width / 2 for a circle."
                )

    primitives_path = ui_dir / "design/quack-primitives.slint"
    if primitives_path.is_file():
        prim = primitives_path.read_text(encoding="utf-8", errors="replace")
        for m_anim in re.finditer(r"animate\s+([a-zA-Z0-9_-]+)\s*\{([^}]*)\}", prim, re.DOTALL):
            prop_name = m_anim.group(1)
            body = m_anim.group(2)
            has_zero_ms = bool(re.search(r"\b0ms\b", body))
            has_night_or_still = bool(re.search(r"\b(?:is-night|still)\b", body))
            if not (has_zero_ms and has_night_or_still):
                line_no = _line_of(prim, m_anim.start())
                errs.append(
                    f"crates/spike-ui/ui/design/quack-primitives.slint:{line_no}: `animate {prop_name}` "
                    "must gate duration to 0ms in Night/Sleep/still"
                )

    return errs


def check_slint_words_nonempty_defaults(root: pathlib.Path) -> list[str]:
    ui = pathlib.Path("crates/spike-ui/ui")
    types = ui / "design/companion-types.slint"
    component = ui / "companion.slint"
    ident = r"[\w-]+"
    string = r'"(?:\\.|[^"\\])*"'
    # Match whole literals so braces, commas and apparent fields inside copy are inert.
    body = rf'((?:{string}|[^{{}}"])*)'
    blocks = []
    for path, pattern in [
        (types, r"\bexport\s+struct\s+Words\s*\{"),
        (component, r"\bin\s+property\s*<\s*Words\s*>\s+t\s*:\s*\{"),
    ]:
        if not (root / path).is_file():
            return [f"{path}: missing Slint source for Words defaults"]
        source = _strip_rust_comments((root / path).read_text(encoding="utf-8"))
        match = re.search(pattern + body + r"\}", source)
        if not match:
            return [f"{path}: cannot find Words declaration or default initializer"]
        blocks.append(match[1])

    fields = re.findall(rf"(?:^|,)\s*({ident})\s*:\s*string\b", blocks[0])
    if not fields:
        return [f"{types}: Words declares no string fields"]
    defaults = {}
    for entry in re.finditer(rf"({ident})\s*:\s*({string})|{string}", blocks[1]):
        if entry[1]:
            defaults[entry[1].replace("_", "-")] = entry[2][1:-1]
    errors = []
    for field in fields:
        key = field.replace("_", "-")
        if key not in defaults:
            errors.append(f"{component}: missing string default for Words.{key} in t")
        elif not re.sub(r"\\[nrt]", " ", defaults[key]).strip():
            errors.append(f"{component}: empty default for Words.{key} in t")
    return errors


def check_apple_container_build_jobs(root: pathlib.Path) -> list[str]:
    """Apple `container` runs inside an 8 GiB / 0-swap VM; default build jobs must be 1 to prevent OOM thrash."""
    errs: list[str] = []
    tools_dir = root / "tools"
    if not tools_dir.is_dir():
        return errs
    # Match shell `if ... container ... then` blocks assigning >=2 default build jobs, and Python ternaries.
    sh_bad = re.compile(
        r'if\b[^\n]*==\s*["\']?container["\']?[^\n]*\n(?:(?!\belse\b|\bfi\b).*\n)*?[^\n]*\b(?:CARGO_BUILD_JOBS|QUACK_CARGO_JOBS):-([2-9]|[1-9]\d+)\b'
    )
    py_bad = re.compile(
        r'["\']([2-9]|[1-9]\d+)["\']\s+if\s+\w+\s*==\s*["\']container["\']'
    )
    for p in sorted(tools_dir.glob("*")):
        if not p.is_file() or p.name == "check-invariants.py" or p.suffix not in {".sh", ".py"}:
            continue
        txt = p.read_text(encoding="utf-8", errors="replace")
        for pat in (sh_bad, py_bad):
            for m in pat.finditer(txt):
                errs.append(
                    f"{p.relative_to(root)}:{_line_of(txt, m.start())}: "
                    "Apple container default build jobs must be 1 (8 GiB / 0-swap VM OOM risk; use quack_default_build_jobs)"
                )
    return errs


def check_no_sudo_in_device_scripts(root: pathlib.Path) -> list[str]:
    """Minimal Debian appliance images do not ship `sudo`; device scripts must run as root or `runuser -u quack --`."""
    errs: list[str] = []
    sudo_re = re.compile(r"(?:^|[^A-Za-z0-9_./-])sudo\s+")
    candidates: list[pathlib.Path] = []
    for base in (root / "packaging", root / "os"):
        if base.is_dir():
            candidates.extend(sorted(base.rglob("*.sh")))
    for p in candidates:
        txt = p.read_text(encoding="utf-8", errors="replace")
        for idx, line in enumerate(txt.splitlines(), 1):
            stripped = line.lstrip()
            if stripped.startswith("#"):
                continue
            if sudo_re.search(line):
                errs.append(
                    f"{p.relative_to(root)}:{idx}: `sudo` forbidden in device-executed script (use root or `runuser -u quack --`)"
                )
    return errs


def check_no_retired_inter_font(root: pathlib.Path) -> list[str]:
    """Brand tokens specify DM Sans; prevent retired Inter font references from returning in UI/brand generators."""
    errs: list[str] = []
    inter_re = re.compile(r"""(?:Inter-(?:Regular|SemiBold|Bold|LICENSE)|['"]Inter['"]|font-family\s*[:=]\s*['"]?Inter\b)""")
    targets: list[pathlib.Path] = []
    for rel in (
        "tools/sync-brand-assets.py",
        "tools/build-knowledge.py",
    ):
        p = root / rel
        if p.is_file():
            targets.append(p)
    for base in (
        root / "brand",
        root / "crates/spike-ui/ui",
        root / "crates/quack-agent/src/companion_web",
    ):
        if base.is_dir():
            for p in sorted(base.rglob("*")):
                if p.is_file() and p.suffix in {".slint", ".svg", ".html", ".css", ".json", ".md"}:
                    targets.append(p)
    for p in targets:
        txt = p.read_text(encoding="utf-8", errors="replace")
        for m in inter_re.finditer(txt):
            errs.append(
                f"{p.relative_to(root)}:{_line_of(txt, m.start())}: retired Inter font reference (use DM Sans from brand/tokens.json)"
            )
    return errs


def check_no_legacy_wake_and_eval_relics(root: pathlib.Path) -> list[str]:
    """Ban re-introducing legacy OpenVocab, hey_quack.tflite, stop_alfred, legacy_stage_fixture, rustpotter_ref, or okay_nabu.json in voice evals."""
    errs: list[str] = []

    rust_banned: list[tuple[re.Pattern[str], str]] = [
        (re.compile(r"\bOpenVocab\b"), "retired `OpenVocab` wake engine (use WhisperWake)"),
        (re.compile(r"hey_quack\.tflite"), "retired `hey_quack.tflite` MWW wake model (use WhisperWake hey_quack.qwake)"),
        (re.compile(r"\bstop_alfred\b"), "retired `stop_alfred` stopword relic (use Apache-2.0 stop.tflite)"),
        (re.compile(r"\brustpotter_ref\b"), "retired `rustpotter_ref` module (use WhisperWake)"),
    ]
    for p in _iter_rust_prod_files(root):
        src = _read_rust_prod_code(p)
        rel = p.relative_to(root).as_posix()
        for pat, desc in rust_banned:
            for m in pat.finditer(src):
                errs.append(f"{rel}:{_line_of(src, m.start())}: forbidden {desc}")

    # Voice eval harnesses must use WhisperWake (`hey_quack.qwake`), never legacy `okay_nabu.json` or retired engines.
    voice_eval_targets = [
        root / "tools" / "quack-qa.py",
        root / "tools" / "quack-eval.py",
        root / "tools" / "quack-e2e-voice.py",
        root / "crates" / "quack" / "tests" / "quack_voice_closed_loop_eval.rs",
    ]
    voice_eval_banned: list[tuple[re.Pattern[str], str]] = [
        *rust_banned,
        (re.compile(r"\blegacy_stage_fixture\b"), "retired `legacy_stage_fixture` branch"),
        (re.compile(r"okay_nabu\.json"), "retired `okay_nabu.json` MWW fixture in voice evals (use WhisperWake hey_quack.qwake)"),
        (re.compile(r"\bopen_vocab_ort\b"), "retired `open_vocab_ort` naming (use whisper_wake_ort)"),
    ]
    for vp in voice_eval_targets:
        if not vp.is_file():
            continue
        raw = vp.read_text(encoding="utf-8", errors="replace")
        src = _strip_rust_comments(raw) if vp.suffix == ".rs" else raw
        rel = vp.relative_to(root).as_posix()
        for idx, line in enumerate(src.splitlines(), start=1):
            code_part = line if vp.suffix == ".rs" else line.split("#", 1)[0]
            for pat, desc in voice_eval_banned:
                if pat.search(code_part):
                    errs.append(f"{rel}:{idx}: forbidden {desc}")

    # Also ban `legacy_stage_fixture` and `open_vocab_ort` across all Python tools (except check-invariants.py).
    tools_dir = root / "tools"
    if tools_dir.is_dir():
        extra_py_banned = [
            (re.compile(r"\blegacy_stage_fixture\b"), "retired `legacy_stage_fixture` branch"),
            (re.compile(r"\bopen_vocab_ort\b"), "retired `open_vocab_ort` naming (use whisper_wake_ort)"),
        ]
        already = {p.resolve() for p in voice_eval_targets if p.is_file()}
        for tp in sorted(tools_dir.glob("*.py")):
            if tp.name == "check-invariants.py" or tp.resolve() in already:
                continue
            txt = tp.read_text(encoding="utf-8", errors="replace")
            rel = tp.relative_to(root).as_posix()
            for idx, line in enumerate(txt.splitlines(), start=1):
                code_part = line.split("#", 1)[0]
                for pat, desc in extra_py_banned:
                    if pat.search(code_part):
                        errs.append(f"{rel}:{idx}: forbidden {desc}")

    return errs


def check_unreplayed_backends(root: pathlib.Path) -> list[str]:
    """A backend may skip the paid voice comparison only if no voice session names it, even through a re-export."""
    policy, agent = root / "tools/quack-promotion-eval.py", root / "crates/quack-agent/src"
    listed = re.search(r"^UNREPLAYED = \(([^)]*)\)", policy.read_text(encoding="utf-8"), re.M) if policy.is_file() else None
    if listed is None:
        return ["tools/quack-promotion-eval.py: missing the UNREPLAYED backend list"]
    names = re.findall(r'"(\w+)"', listed[1])
    test_module = re.compile(r"^#\[cfg\(test\)\]\n(?:pub )?mod \w+ \{\n.*?^\}\n", re.M | re.S)

    def shipped(path: pathlib.Path) -> str:
        return re.sub(r"//[^\n]*", "", test_module.sub("", path.read_text(encoding="utf-8")))

    sources = {path.relative_to(root).as_posix(): shipped(path) for path in agent.rglob("*.rs")
               if re.match(r"(?:voice|prompt)", path.relative_to(agent).as_posix()) and "/tests" not in path.as_posix()}
    # The live prompt is assembled in tools/prompt_context.rs (or tools.rs), which otherwise wires every backend together.
    tools_candidates: list[pathlib.Path] = []
    if (agent / "tools.rs").is_file():
        tools_candidates.append(agent / "tools.rs")
    tools_dir = agent / "tools"
    if tools_dir.is_dir():
        tools_candidates.extend(
            p for p in sorted(tools_dir.rglob("*.rs")) if "/tests/" not in p.as_posix()
        )
    for tools_file in tools_candidates:
        if body := re.search(r"^    fn assemble_prompt\(.*?^    \}\n", shipped(tools_file), re.M | re.S):
            rel_tools = tools_file.relative_to(root).as_posix()
            sources[f"{rel_tools} assemble_prompt"] = body[0]
    library = shipped(agent / "lib.rs") if (agent / "lib.rs").is_file() else ""
    errs = []
    for name in names:
        exported = [item.strip().split(" as ")[-1] for group in re.findall(rf"pub use {name}::\{{([^}}]*)\}}", library, re.S)
                    for item in group.split(",") if item.strip()] + re.findall(rf"pub use {name}::(\w+);", library)
        used = rf"\b{name}(?:::|\.)|\buse [^;]*\b{name}\b" + "".join(rf"|\bcrate::{item}\b" for item in exported)
        errs += [f"{path}: names `{name}`, so remove it from UNREPLAYED in tools/quack-promotion-eval.py"
                 for path, text in sorted(sources.items()) if re.search(used, text)]
    return errs


def check_eval_baseline_contract(root: pathlib.Path) -> list[str]:
    """Verify git-tracked `eval/baseline.json` exists and parses cleanly with monotonic threshold fields."""
    errs: list[str] = []
    baseline_path = root / "eval" / "baseline.json"
    if not baseline_path.is_file():
        return ["eval/baseline.json: missing git-tracked monotonic eval baseline"]

    def _reject_const(tok: str) -> None:
        raise ValueError(f"non-finite JSON constant {tok!r}")

    try:
        data = json.loads(baseline_path.read_text(encoding="utf-8"), parse_constant=_reject_const)
    except (OSError, UnicodeDecodeError, ValueError) as exc:
        return [f"eval/baseline.json: invalid JSON ({exc})"]

    if not isinstance(data, dict):
        return ["eval/baseline.json: root must be a JSON object"]

    for req_key in (
        "schema_version",
        "baseline_sha",
        "updated_utc",
        "hard_invariants",
        "audio_thresholds",
        "stochastic_thresholds",
        "measured_metrics",
    ):
        if req_key not in data:
            errs.append(f"eval/baseline.json: missing required key `{req_key}`")

    if not isinstance(data.get("schema_version"), int) or isinstance(data.get("schema_version"), bool) or data.get("schema_version", 0) < 2:
        errs.append("eval/baseline.json: `schema_version` must be integer >= 2")
    if not isinstance(data.get("baseline_sha"), str) or not data["baseline_sha"].strip():
        errs.append("eval/baseline.json: `baseline_sha` must be a non-empty string")

    hard = data.get("hard_invariants")
    if not isinstance(hard, dict):
        errs.append("eval/baseline.json: `hard_invariants` must be an object")
    else:
        for hk in (
            "hw_nonzero_samples",
            "voice_sound_overlap_ms",
            "pcm_dropped",
            "wedged_resume",
            "self_echo_count",
            "duplicate_tts_count",
            "ws_error",
        ):
            val = hard.get(hk)
            if type(val) not in (int, float) or float(val) != 0.0:
                errs.append(f"eval/baseline.json: hard_invariants.{hk} must equal 0 (got {val!r})")

    audio = data.get("audio_thresholds")
    if not isinstance(audio, dict):
        errs.append("eval/baseline.json: `audio_thresholds` must be an object")
    else:
        bounds = (
            ("max_faph", lambda v: 0.0 < v <= 0.5, "<= 0.5"),
            ("max_frr", lambda v: 0.0 < v <= 0.05, "<= 0.05"),
            ("max_eval_duty_pct", lambda v: 0.0 < v <= 15.0, "<= 15.0"),
            ("min_adapt_max_neg_margin", lambda v: v >= 0.35, ">= 0.35"),
        )
        for ak, pred, desc in bounds:
            val = audio.get(ak)
            if type(val) not in (int, float) or not pred(float(val)):
                errs.append(f"eval/baseline.json: audio_thresholds.{ak} must satisfy {desc} (got {val!r})")

    stoch = data.get("stochastic_thresholds")
    if not isinstance(stoch, dict):
        errs.append("eval/baseline.json: `stochastic_thresholds` must be an object")
    else:
        trials = stoch.get("default_trials")
        if type(trials) is not int or trials < 3:
            errs.append(f"eval/baseline.json: stochastic_thresholds.default_trials must be int >= 3 (got {trials!r})")
        pk = stoch.get("min_pass_pow_k")
        if type(pk) not in (int, float) or not (0.85 <= float(pk) <= 1.0):
            errs.append(f"eval/baseline.json: stochastic_thresholds.min_pass_pow_k must be in [0.85, 1.0] (got {pk!r})")
        pak = stoch.get("min_pass_at_k_per_scenario")
        if type(pak) not in (int, float) or float(pak) != 1.0:
            errs.append(f"eval/baseline.json: stochastic_thresholds.min_pass_at_k_per_scenario must equal 1.0 (got {pak!r})")
        kappa = stoch.get("judge_min_kappa")
        if type(kappa) not in (int, float) or not (0.80 <= float(kappa) <= 1.0):
            errs.append(f"eval/baseline.json: stochastic_thresholds.judge_min_kappa must be in [0.80, 1.0] (got {kappa!r})")

    # What the household runs today. A stale test name would silently stop excusing or proving anything.
    # tools/quack-eval.py checks the rest of the record when it loads it.
    known = (data.get("voice_reference") or {}).get("known_failures")
    if not isinstance(known, dict):
        errs.append("eval/baseline.json: `voice_reference.known_failures` must be an object")
    else:
        tests = "".join(path.read_text(encoding="utf-8")
                        for crate in ("quack", "quack-agent") for path in (root / "crates" / crate).rglob("*.rs"))
        errs += [f"eval/baseline.json: known failure {name} is not a test in crates/quack or crates/quack-agent"
                 for name in known if not re.search(rf"\bfn {re.escape(name.rsplit('::', 1)[-1])}\(", tests)]
    lab_known = (data.get("voice_reference") or {}).get("lab_standin_known_failures")
    if lab_known is not None:
        if not isinstance(lab_known, dict):
            errs.append("eval/baseline.json: `voice_reference.lab_standin_known_failures` must be an object")
        else:
            lab_spec_path = root / "eval" / "household-lab.json"
            if lab_spec_path.is_file():
                lab_scenes = {
                    s["id"]
                    for s in json.loads(lab_spec_path.read_text(encoding="utf-8")).get("scenes", [])
                    if isinstance(s, dict) and isinstance(s.get("id"), str)
                }
                errs += [
                    f"eval/baseline.json: lab_standin_known_failures scene {name!r} is not in eval/household-lab.json"
                    for name in lab_known
                    if name not in lab_scenes
                ]

    measured = data.get("measured_metrics")
    if not isinstance(measured, dict):
        errs.append("eval/baseline.json: `measured_metrics` must be an object")
    else:
        for mk in ("faph", "frr", "eval_duty_pct", "adapt_max_neg_margin", "pass_pow_3", "min_scenario_pass_at_3"):
            val = measured.get(mk)
            if type(val) not in (int, float):
                errs.append(f"eval/baseline.json: measured_metrics.{mk} must be numeric (got {val!r})")

    return errs


def check_eval_harnesses_selftest(root: pathlib.Path) -> list[str]:
    """Verify `tools/quack-eval.py --self-test` and `tools/quack-qa.py --self-test` stay green."""
    errs: list[str] = []
    if os.environ.get("QUACK_SKIP_HARNESS_SELFTEST", "").strip() == "1":
        return errs
    eval_py = root / "tools" / "quack-eval.py"
    if eval_py.is_file():
        res = subprocess.run(
            [sys.executable, str(eval_py), "--self-test"],
            cwd=root,
            capture_output=True,
            text=True,
            timeout=60,
            check=False,
        )
        if res.returncode != 0:
            tail = ((res.stderr or "") + "\n" + (res.stdout or "")).strip().splitlines()
            errs.append(
                f"tools/quack-eval.py --self-test failed (rc={res.returncode}): {tail[-1] if tail else 'no output'}"
            )
    qa_py = root / "tools" / "quack-qa.py"
    if qa_py.is_file():
        res = subprocess.run(
            [sys.executable, str(qa_py), "--self-test", "--json"],
            cwd=root,
            capture_output=True,
            text=True,
            timeout=60,
            check=False,
        )
        if res.returncode != 0:
            tail = ((res.stderr or "") + "\n" + (res.stdout or "")).strip().splitlines()
            errs.append(
                f"tools/quack-qa.py --self-test failed (rc={res.returncode}): {tail[-1] if tail else 'no output'}"
            )
        else:
            try:
                sc = json.loads(res.stdout)
                if not isinstance(sc, dict) or int(sc.get("failed", 1)) != 0:
                    errs.append(f"tools/quack-qa.py --self-test reported failed={sc.get('failed') if isinstance(sc, dict) else 'invalid'}")
            except json.JSONDecodeError as exc:
                errs.append(f"tools/quack-qa.py --self-test returned invalid JSON: {exc}")
    judge_py = root / "tools" / "quack-audio-judge.py"
    if judge_py.is_file():
        res = subprocess.run(
            [sys.executable, str(judge_py), "--self-test", "--json"],
            cwd=root,
            capture_output=True,
            text=True,
            timeout=60,
            check=False,
        )
        if res.returncode != 0:
            tail = ((res.stderr or "") + "\n" + (res.stdout or "")).strip().splitlines()
            errs.append(
                f"tools/quack-audio-judge.py --self-test failed (rc={res.returncode}): {tail[-1] if tail else 'no output'}"
            )
        else:
            try:
                sc = json.loads(res.stdout)
                if not isinstance(sc, dict) or int(sc.get("failed", 1)) != 0:
                    errs.append(
                        f"tools/quack-audio-judge.py --self-test reported failed={sc.get('failed') if isinstance(sc, dict) else 'invalid'}"
                    )
            except json.JSONDecodeError as exc:
                errs.append(f"tools/quack-audio-judge.py --self-test returned invalid JSON: {exc}")
    audit_py = root / "tools" / "quack-pack-builder" / "audit_packs.py"
    if audit_py.is_file():
        res = subprocess.run(
            [sys.executable, str(audit_py), "--self-test"],
            cwd=root,
            capture_output=True,
            text=True,
            timeout=60,
            check=False,
        )
        if res.returncode != 0:
            tail = ((res.stderr or "") + "\n" + (res.stdout or "")).strip().splitlines()
            errs.append(
                f"tools/quack-pack-builder/audit_packs.py --self-test failed (rc={res.returncode}): {tail[-1] if tail else 'no output'}"
            )
    for tool_name in ("quack-promotion-eval.py", "quack-dialogue-eval.py", "quack-lab-eval.py"):
        tool_py = root / "tools" / tool_name
        if tool_py.is_file():
            res = subprocess.run(
                [sys.executable, str(tool_py), "--self-test", "--json"],
                cwd=root,
                capture_output=True,
                text=True,
                timeout=60,
                check=False,
            )
            if res.returncode != 0:
                tail = ((res.stderr or "") + "\n" + (res.stdout or "")).strip().splitlines()
                errs.append(
                    f"tools/{tool_name} --self-test failed (rc={res.returncode}): {tail[-1] if tail else 'no output'}"
                )
    cargo_sh = root / "tools" / "quack-cargo.sh"
    if cargo_sh.is_file():
        res = subprocess.run(
            ["bash", str(cargo_sh), "--self-test"],
            cwd=root,
            capture_output=True,
            text=True,
            timeout=60,
            check=False,
        )
        if res.returncode != 0:
            tail = ((res.stderr or "") + "\n" + (res.stdout or "")).strip().splitlines()
            errs.append(
                f"tools/quack-cargo.sh --self-test failed (rc={res.returncode}): {tail[-1] if tail else 'no output'}"
            )
    return errs


def check_release_gate_honesty(root: pathlib.Path) -> list[str]:
    """Enforce honest release gating: lab-standin in release_checks and zero green-washed pass verdicts."""
    errs: list[str] = []
    baseline_path = root / "eval" / "baseline.json"
    if baseline_path.is_file():
        try:
            data = json.loads(baseline_path.read_text(encoding="utf-8"))
        except (OSError, ValueError) as exc:
            errs.append(f"eval/baseline.json: invalid JSON ({exc})")
        else:
            checks = data.get("release_checks")
            if isinstance(checks, list):
                for req in ("lab-standin", "voice-promotion"):
                    if req not in checks:
                        errs.append(f"eval/baseline.json: release_checks must include {req!r}")
    promo_py = root / "tools" / "quack-promotion-eval.py"
    if promo_py.is_file():
        text = promo_py.read_text(encoding="utf-8")
        if "def promotion_verdict_status(" not in text or '"canary-degraded"' not in text:
            errs.append("tools/quack-promotion-eval.py: must define promotion_verdict_status() with 'canary-degraded'")
        else:
            try:
                import runpy as _runpy
                ns = _runpy.run_path(str(promo_py))
                verdict_fn = ns.get("promotion_verdict_status")
                if not callable(verdict_fn):
                    errs.append("tools/quack-promotion-eval.py: promotion_verdict_status is not callable")
                else:
                    if verdict_fn(earned_tier="canary", done_met=False, unmeasured_models=[], problems=[]) == "pass":
                        errs.append("tools/quack-promotion-eval.py: unmet DONE targets must never return 'pass'")
                    if verdict_fn(earned_tier="release", done_met=False, unmeasured_models=[], problems=[]) == "pass":
                        errs.append("tools/quack-promotion-eval.py: release with done_met=False must never return 'pass'")
                    if verdict_fn(earned_tier="release", done_met=True, unmeasured_models=["gpt-live-1.2-codex"], problems=[]) == "pass":
                        errs.append("tools/quack-promotion-eval.py: non-empty unmeasured_models must never return 'pass'")
            except Exception as exc:  # noqa: BLE001
                errs.append(f"tools/quack-promotion-eval.py: failed honesty check ({exc})")
    eval_py = root / "tools" / "quack-eval.py"
    if eval_py.is_file():
        text = eval_py.read_text(encoding="utf-8")
        if "Refusing to stamp pass receipt" not in text:
            errs.append("tools/quack-eval.py: write_eval_receipt must reject 'pass' when DONE is unmet or models are unmeasured")
        if '"canary-degraded"' not in text:
            errs.append("tools/quack-eval.py: must emit explicit 'canary-degraded' status for unmet DONE / unmeasured models")
    return errs


def check_no_legacy_characters_dir(root: pathlib.Path) -> list[str]:
    """Keep private household character assets out of public OSS repo main."""
    if (root / "characters").is_dir():
        return [
            "unexpected legacy characters/ directory in OSS repo -> keep private character kits in QuackHouse out of public main"
        ]
    return []


def check_no_embedded_tts_library(root: pathlib.Path) -> list[str]:
    """Forbid reintroducing pre-recorded local TTS clip banks (BlueV3 clips.bin / voice::prompts)."""
    errs: list[str] = []
    for rel in (
        "crates/quack-agent/assets/spoken",
        "crates/quack-agent/src/voice/prompts.rs",
        "tools/quack-spoken-library.py",
    ):
        if (root / rel).exists():
            errs.append(
                f"{rel}: retired local TTS clip library must not be reintroduced -> use live voice models and real SFX/recordings only"
            )
    return errs


def _strip_c_comments(src: str) -> str:
    """Remove C `//` and non-nested `/* ... */` comments outside string/char literals, preserving newlines."""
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
            close = src.find("*/", i + 2)
            end = n if close < 0 else close + 2
            out.append(_blank_preserving_newlines(src[i:end]))
            i = end
            continue
        if ch in ('"', "'"):
            quote = ch
            j = i + 1
            while j < n:
                cj = src[j]
                if cj == "\\":
                    j += 2
                    continue
                if cj == quote:
                    j += 1
                    break
                j += 1
            out.append(src[i:j])
            i = j
            continue
        out.append(ch)
        i += 1
    return "".join(out)


def _extract_rust_delimited_block(
    src: str, open_pos: int, open_ch: str, close_ch: str
) -> tuple[str, int] | None:
    """Given src[open_pos] == open_ch, return (inner_text, close_pos) respecting Rust strings and char literals."""
    n = len(src)
    if open_pos >= n or src[open_pos] != open_ch:
        return None
    depth = 1
    i = open_pos + 1
    while i < n and depth > 0:
        ch = src[i]
        if ch in ("r", "b", "c"):
            raw_end = _scan_rust_raw_string(src, i)
            if raw_end is not None:
                i = raw_end
                continue
        if ch == '"':
            i = _scan_rust_string(src, i)
            continue
        if ch == "'" and i + 2 < n:
            if src[i + 1] == "\\" and i + 3 < n and src[i + 3] == "'":
                i += 4
                continue
            if src[i + 1] != "'" and src[i + 2] == "'":
                i += 3
                continue
        if ch == open_ch:
            depth += 1
        elif ch == close_ch:
            depth -= 1
            if depth == 0:
                return src[open_pos + 1 : i], i
        i += 1
    return None


def _extract_rust_bracket_block(src: str, open_pos: int) -> tuple[str, int] | None:
    """Given src[open_pos] == '[', return (inner_text, close_pos) respecting Rust strings and char literals."""
    return _extract_rust_delimited_block(src, open_pos, "[", "]")


def _extract_rust_brace_block(src: str, open_pos: int) -> tuple[str, int] | None:
    """Given src[open_pos] == '{', return (inner_text, close_pos) respecting Rust strings and char literals."""
    return _extract_rust_delimited_block(src, open_pos, "{", "}")


def check_voice_facade_schema_cap(root: pathlib.Path) -> list[str]:
    """Enforce VoiceFacade `MAX_FACADE_SCHEMA_BYTES <= 6400` and `MAX_FACADE_TOOL_COUNT <= 20`."""
    errs: list[str] = []
    p = root / "crates" / "quack-agent" / "src" / "voice_facade.rs"
    if not p.is_file():
        return errs
    src = _read_rust_prod_code(p)
    int_pat = re.compile(r"^([0-9][0-9_]*)(?:_?(?:usize|u8|u16|u32|u64|u128|isize|i8|i16|i32|i64|i128))?$")

    for const_name, cap in (
        ("MAX_FACADE_SCHEMA_BYTES", 6400),
        ("MAX_FACADE_TOOL_COUNT", 20),
    ):
        pat = re.compile(rf"\bconst\s+{const_name}\s*:\s*[^=]+=\s*([^;]+);")
        matches = list(pat.finditer(src))
        if not matches:
            errs.append(
                f"crates/quack-agent/src/voice_facade.rs: missing `const {const_name}` ceiling (must be <= {cap})"
            )
            continue
        for m in matches:
            line_no = _line_of(src, m.start())
            raw_val = m.group(1).strip()
            im = int_pat.match(raw_val)
            if not im:
                errs.append(
                    f"crates/quack-agent/src/voice_facade.rs:{line_no}: {const_name} must be an integer literal <= {cap} "
                    f"(found `{raw_val}`)"
                )
                continue
            val = int(im.group(1).replace("_", ""))
            if val > cap:
                errs.append(
                    f"crates/quack-agent/src/voice_facade.rs:{line_no}: {const_name}={val} exceeds {cap} VoiceFacade ceiling "
                    "(consolidate onto screen_act/trim schemas instead of raising the cap)"
                )
    return errs


def check_external_mcp_least_privilege_and_second_opinion(root: pathlib.Path) -> list[str]:
    """Enforce ExternalMcp absence from `is_maintainer()`, read-only default scope, spoken-approval
    ban, and strictly asymmetric `SecondOpinion` non-override."""
    errs: list[str] = []
    p = root / "crates" / "quack-agent" / "src" / "policy.rs"
    if not p.is_file():
        return errs
    src = _read_rust_prod_code(p)

    # 1. `fn is_maintainer` must strictly allow ONLY `MaintainerCli` (no ExternalMcp, `!`, `|`, `_`).
    im_match = re.search(r"\bfn\s+is_maintainer\s*\([^)]*\)\s*->\s*bool\s*\{", src)
    if not im_match:
        errs.append("crates/quack-agent/src/policy.rs: missing `fn is_maintainer(&self) -> bool`")
    else:
        block = _extract_rust_brace_block(src, im_match.end() - 1)
        if block is None:
            errs.append(
                f"crates/quack-agent/src/policy.rs:{_line_of(src, im_match.start())}: "
                "unterminated `fn is_maintainer` block"
            )
        else:
            collapsed = re.sub(r"\s+", " ", block[0][1:-1]).strip()
            allowed_exact = {
                "matches!(self, Self::MaintainerCli)",
                "matches!(self, CallerPrincipal::MaintainerCli)",
                "matches!(*self, Self::MaintainerCli)",
                "matches!(*self, CallerPrincipal::MaintainerCli)",
            }
            if collapsed not in allowed_exact:
                errs.append(
                    f"crates/quack-agent/src/policy.rs:{_line_of(src, im_match.start())}: "
                    "CallerPrincipal::is_maintainer() must strictly equal `matches!(self, Self::MaintainerCli)` "
                    "(ExternalMcp must NEVER have maintainer privilege)"
                )

    # 2. `enum SecondOpinionVerdict` must not have an Allow/Approve override variant.
    enum_match = re.search(r"\benum\s+SecondOpinionVerdict\s*\{", src)
    if not enum_match:
        errs.append("crates/quack-agent/src/policy.rs: missing `enum SecondOpinionVerdict`")
    else:
        eblock = _extract_rust_brace_block(src, enum_match.end() - 1)
        if eblock is None:
            errs.append(
                f"crates/quack-agent/src/policy.rs:{_line_of(src, enum_match.start())}: "
                "unterminated `enum SecondOpinionVerdict` block"
            )
        elif re.search(r"\b(?:Allow|Approve|Bypass|Override)\b", eblock[0]):
            errs.append(
                f"crates/quack-agent/src/policy.rs:{_line_of(src, enum_match.start())}: "
                "SecondOpinionVerdict must be strictly asymmetric (cannot define Allow/Approve/Bypass)"
            )

    # 3. `combine_deterministic_gate_with_second_opinion` must preserve Gate::Never & Gate::Confirm
    #    and never produce Gate::Allow outside the `Gate::Allow` arm (blocks tuple arms & multi-line).
    comb_match = re.search(
        r"\bfn\s+combine_deterministic_gate_with_second_opinion\s*\([^)]*\)\s*->\s*Gate\s*\{",
        src,
    )
    if not comb_match:
        errs.append(
            "crates/quack-agent/src/policy.rs: missing `fn combine_deterministic_gate_with_second_opinion`"
        )
    else:
        cblock = _extract_rust_brace_block(src, comb_match.end() - 1)
        if cblock is None:
            errs.append(
                f"crates/quack-agent/src/policy.rs:{_line_of(src, comb_match.start())}: "
                "unterminated `fn combine_deterministic_gate_with_second_opinion` block"
            )
        else:
            body = cblock[0]
            inner_collapsed = re.sub(r"\s+", " ", body[1:-1]).strip()
            if not re.match(r"^match\s+[A-Za-z_][A-Za-z0-9_]*\s*\{", inner_collapsed):
                errs.append(
                    f"crates/quack-agent/src/policy.rs:{_line_of(src, comb_match.start())}: "
                    "combine_deterministic_gate_with_second_opinion body must start directly with `match <gate> {` "
                    "(no prelude `let`/`if`/`return` aliasing)"
                )
            if re.search(r"\b(?:let|use|return)\b", inner_collapsed):
                errs.append(
                    f"crates/quack-agent/src/policy.rs:{_line_of(src, comb_match.start())}: "
                    "combine_deterministic_gate_with_second_opinion must not use `let`/`use`/`return` aliases"
                )
            if not re.search(r"Gate::Never\s*=>\s*Gate::Never", body):
                errs.append(
                    f"crates/quack-agent/src/policy.rs:{_line_of(src, comb_match.start())}: "
                    "combine_deterministic_gate_with_second_opinion must preserve `Gate::Never => Gate::Never`"
                )
            if not re.search(r"Gate::Confirm\s*=>\s*Gate::Confirm", body):
                errs.append(
                    f"crates/quack-agent/src/policy.rs:{_line_of(src, comb_match.start())}: "
                    "combine_deterministic_gate_with_second_opinion must preserve `Gate::Confirm => Gate::Confirm`"
                )
            if re.search(r"Gate::(?:Confirm|Never)[\s\S]*?=>[\s\S]*?Gate::Allow", re.sub(r"Gate::Allow[\s\S]*", "", body)):
                errs.append(
                    f"crates/quack-agent/src/policy.rs:{_line_of(src, comb_match.start())}: "
                    "SecondOpinion cannot return Gate::Allow over Gate::Confirm or Gate::Never"
                )
            if len(re.findall(r"\bGate::Allow\b", body)) > 2:
                errs.append(
                    f"crates/quack-agent/src/policy.rs:{_line_of(src, comb_match.start())}: "
                    "SecondOpinion combiner may only mention Gate::Allow in the Gate::Allow arm"
                )

    # 4. `HardwareApprovalStore::grant` must unconditionally reject `ApprovalSource::SpokenVoice`.
    if "struct HardwareApprovalStore" in src or "enum ApprovalSource" in src:
        grant_match = re.search(r"\bfn\s+grant\s*\([^)]*\)\s*->[^{]+\{", src)
        if not grant_match:
            errs.append(
                "crates/quack-agent/src/policy.rs: HardwareApprovalStore missing `fn grant`"
            )
        else:
            gblock = _extract_rust_brace_block(src, grant_match.end() - 1)
            if gblock is None or not re.search(
                r"ApprovalSource::SpokenVoice[\s\S]{0,120}Err\s*\(", gblock[0]
            ):
                errs.append(
                    f"crates/quack-agent/src/policy.rs:{_line_of(src, grant_match.start())}: "
                    "HardwareApprovalStore::grant must reject ApprovalSource::SpokenVoice"
                )

    # 5. `McpClientScope::default()` must delegate to `Self::read_only()` with `read_only: true`.
    if "struct McpClientScope" in src:
        if not re.search(
            r"impl\s+Default\s+for\s+McpClientScope[\s\S]{0,140}Self::read_only\s*\(\s*\)", src
        ):
            errs.append(
                "crates/quack-agent/src/policy.rs: McpClientScope must implement Default via Self::read_only() (no #[derive(Default)])"
            )
        ro_match = re.search(r"\bfn\s+read_only\s*\(\s*\)\s*->\s*Self\s*\{", src)
        if not ro_match:
            errs.append("crates/quack-agent/src/policy.rs: McpClientScope missing `fn read_only() -> Self`")
        else:
            rblock = _extract_rust_brace_block(src, ro_match.end() - 1)
            if rblock is None or not re.search(r"\bread_only\s*:\s*true\b", rblock[0]):
                errs.append(
                    f"crates/quack-agent/src/policy.rs:{_line_of(src, ro_match.start())}: "
                    "McpClientScope::read_only() must set `read_only: true`"
                )
    return errs


def check_no_media_decoder_stderr_null(root: pathlib.Path) -> list[str]:
    """Media decoder helpers must pipe and URL-scrub stderr rather than discarding via Stdio::null()."""
    errs: list[str] = []
    null_pat = re.compile(r"\.stderr\s*\(\s*(?:(?:::)?(?:std::)?process::)?Stdio::null\s*\(\s*\)\s*\)")

    yt_player = root / "crates" / "quack" / "src" / "youtube_player.rs"
    if yt_player.is_file():
        src = _read_rust_prod_code(yt_player)
        for m in null_pat.finditer(src):
            errs.append(
                f"crates/quack/src/youtube_player.rs:{_line_of(src, m.start())}: forbidden `{m.group(0)}` in media decoder "
                "(use `Stdio::piped()` with bounded URL-scrubbed stderr logging)"
            )

    music_rs = root / "crates" / "quack" / "src" / "music.rs"
    if music_rs.is_file():
        src = _read_rust_prod_code(music_rs)
        marker = re.search(r"\b(?:enum\s+NativeAudioDecoder|struct\s+NativeAudioPlayer)\b", src)
        if marker is not None:
            start_pos = marker.start()
            tail = src[start_pos:]
            for m in null_pat.finditer(tail):
                errs.append(
                    f"crates/quack/src/music.rs:{_line_of(src, start_pos + m.start())}: forbidden `{m.group(0)}` in native audio decoder "
                    "(use `Stdio::piped()` with bounded URL-scrubbed stderr logging)"
                )
    return errs


def check_idle_gate_respects_music_paused(root: pathlib.Path) -> list[str]:
    """Ensure the idle-return gate in screen/mod.rs guards `music_playing` on `get_music_paused()`."""
    errs: list[str] = []
    screen_mod = root / "crates" / "quack" / "src" / "ui" / "screen" / "mod.rs"
    if not screen_mod.is_file():
        return errs
    src = _read_rust_prod_code(screen_mod)
    assign_pat = re.compile(r"\blet\s+(?:mut\s+)?music_playing\b(?:\s*:[^=;]+)?\s*=\s*([^;]+);", re.DOTALL)
    paused_pat = re.compile(r"\bget_music_paused\s*\(\s*\)")
    matches = list(assign_pat.finditer(src))
    if matches:
        for m in matches:
            rhs = m.group(1)
            if not paused_pat.search(rhs):
                errs.append(
                    f"crates/quack/src/ui/screen/mod.rs:{_line_of(src, m.start())}: `music_playing` idle gate must guard on "
                    "`!self.screen.get_music_paused()` (paused music otherwise blocks idle return to home)"
                )
    elif re.search(r"\bPAGE_IDLE\b", src):
        idle_if_pat = re.compile(r"\bif\b[^{]*\bPAGE_IDLE\b[^{]*\{", re.DOTALL)
        for m in idle_if_pat.finditer(src):
            cond = m.group(0)
            if re.search(r"\bget_music_active\s*\(\s*\)", cond) and not paused_pat.search(cond):
                errs.append(
                    f"crates/quack/src/ui/screen/mod.rs:{_line_of(src, m.start())}: idle gate uses `get_music_active()` without "
                    "`get_music_paused()` (paused music otherwise blocks idle return to home)"
                )
    return errs


def check_video_player_url_and_protocol_whitelist(root: pathlib.Path) -> list[str]:
    """Enforce URL scheme guard, FFmpeg protocol_whitelist, and retirement of --decode-audio in quack-video-player.c."""
    errs: list[str] = []
    c_path = root / "tools" / "video" / "quack-video-player.c"
    if not c_path.is_file():
        return errs
    code = _strip_c_comments(c_path.read_text(encoding="utf-8", errors="replace"))
    if not re.search(r"\bis_safe_http_url\s*\(", code):
        errs.append(
            "tools/video/quack-video-player.c: missing `is_safe_http_url` URL scheme/control-char guard in non-comment C code"
        )
    if "protocol_whitelist" not in code:
        errs.append(
            "tools/video/quack-video-player.c: missing FFmpeg `protocol_whitelist` restriction in non-comment C code"
        )
    for m in re.finditer(r"--decode-audio", code):
        errs.append(
            f"tools/video/quack-video-player.c:{_line_of(code, m.start())}: retired `--decode-audio` flag forbidden in non-comment C code "
            "(use interactive `--audio-only --audio-fd <fd>`)"
        )
    return errs


def check_innertube_no_retired_primary_video_clients(root: pathlib.Path) -> list[str]:
    """Ensure retired InnerTube primary video clients (ANDROID, IOS, ANDROID_VR) never return to INNERTUBE_PLAYER_PROFILES."""
    errs: list[str] = []
    yt_rs = root / "crates" / "quack-agent" / "src" / "youtube.rs"
    if not yt_rs.is_file():
        return errs
    src = _read_rust_prod_code(yt_rs)
    header = re.search(r"\bconst\s+INNERTUBE_PLAYER_PROFILES\b[^=]*=\s*&?\s*\[", src, re.DOTALL)
    if not header:
        errs.append("crates/quack-agent/src/youtube.rs: missing `const INNERTUBE_PLAYER_PROFILES` array block")
        return errs
    open_pos = header.end() - 1
    extracted = _extract_rust_bracket_block(src, open_pos)
    if extracted is None:
        errs.append(
            f"crates/quack-agent/src/youtube.rs:{_line_of(src, header.start())}: unterminated `INNERTUBE_PLAYER_PROFILES` array"
        )
        return errs
    body, _ = extracted
    retired = {"ANDROID", "IOS", "ANDROID_VR"}
    entry_pat = re.compile(r'\bclient_name\s*:\s*"([^"]+)"')
    for m in entry_pat.finditer(body):
        client_name = m.group(1)
        if client_name in retired:
            line_no = _line_of(src, open_pos + 1 + m.start())
            errs.append(
                f'crates/quack-agent/src/youtube.rs:{line_no}: retired InnerTube primary video client `"{client_name}"` '
                "forbidden in INNERTUBE_PLAYER_PROFILES (use VISIONOS / IOS_PRODUCER / ANDROID_KIDS; keep ANDROID_VR only in ANDROID_VR_CAPTION_PROFILE)"
            )
    return errs


def check_no_gemini_union_schema_type(root: pathlib.Path) -> list[str]:
    """Ban JSON schema array union types (`"type": [...]`) in quack-agent tool definitions (Gemini Live rejects them with WS 1007)."""
    errs: list[str] = []
    agent_src = root / "crates" / "quack-agent" / "src"
    if not agent_src.is_dir():
        return errs
    pat = re.compile(r'"type"\s*:\s*\[')
    for rs in sorted(agent_src.rglob("*.rs")):
        src = _read_rust_prod_code(rs)
        for m in pat.finditer(src):
            line_no = _line_of(src, m.start())
            rel = rs.relative_to(root).as_posix()
            errs.append(
                f"{rel}:{line_no}: Gemini-incompatible JSON schema union `\"type\": [...]` "
                '(use a single string type like `"type": "number"` and an optional sibling clear flag)'
            )
    return errs


def check_ai_http_clients_no_redirect_and_ssrf(root: pathlib.Path) -> list[str]:
    """Ensure AI provider HTTP clients disable redirects (Policy::none) and enforce centralized SSRF validation."""
    errs: list[str] = []
    targets: tuple[tuple[str, bool], ...] = (
        ("crates/quack-agent/src/system2.rs", True),
        ("crates/quack-agent/src/decisions.rs", True),
        ("crates/quack-agent/src/ai_config.rs", False),
        ("crates/quack-agent/src/voice_modular.rs", False),
    )
    builder_pat = re.compile(r"\breqwest::(?:Client::builder|ClientBuilder::new)\s*\(\s*\)")
    client_new_pat = re.compile(r"\breqwest::Client::(?:new|default)\s*\(\s*\)")
    redirect_none_pat = re.compile(
        r"\.redirect\s*\(\s*(?:reqwest::redirect::)?Policy::none\s*\(\s*\)\s*\)"
    )
    direct_ssrf_pat = re.compile(r"\bsecurity::(?:resolve_and_)?validate_[a-z0-9_]*ssrf_url\s*\(")
    delegated_ssrf_pat = re.compile(r"\bvalidate_provider_url(?:_with_policy)?\s*\(")

    for rel, require_direct_ssrf in targets:
        path = root / rel
        if not path.is_file():
            continue
        src = _read_rust_prod_code(path)
        for m in client_new_pat.finditer(src):
            errs.append(
                f"{rel}:{_line_of(src, m.start())}: outbound AI HTTP client must not use `{m.group(0)}` "
                "(use `reqwest::Client::builder().redirect(reqwest::redirect::Policy::none())`)"
            )
        builders = list(builder_pat.finditer(src))
        if not builders:
            errs.append(
                f"{rel}: expected `reqwest::Client::builder()` with `.redirect(reqwest::redirect::Policy::none())`"
            )
        for m in builders:
            tail = src[m.end() :]
            build_end = tail.find(".build(")
            semi_end = tail.find(";")
            candidates = [pos for pos in (build_end, semi_end) if pos != -1]
            chain = tail[: min(candidates)] if candidates else tail[:400]
            if not redirect_none_pat.search(chain):
                errs.append(
                    f"{rel}:{_line_of(src, m.start())}: `reqwest::Client::builder()` missing "
                    "`.redirect(reqwest::redirect::Policy::none())` (SSRF redirect bypass risk)"
                )
        has_ssrf = bool(direct_ssrf_pat.search(src)) or (
            not require_direct_ssrf and bool(delegated_ssrf_pat.search(src))
        )
        if not has_ssrf:
            expected_fn = (
                "security::validate_*ssrf_url"
                if require_direct_ssrf
                else "security::validate_*ssrf_url or validate_provider_url_with_policy"
            )
            errs.append(
                f"{rel}: missing outbound SSRF URL validation (`{expected_fn}`)"
            )
    return errs


def check_airplay_hls_v4l2_and_video_player_cache(root: pathlib.Path) -> list[str]:
    """Ensure UxPlay HLS disables v4l2h264dec (Venus seek deadlock) and quack-video-player bans cache-pause-initial."""
    errs: list[str] = []
    airplay_rs = root / "crates" / "quack" / "src" / "airplay.rs"
    if airplay_rs.is_file():
        src = _read_rust_prod_code(airplay_rs)
        const_m = re.search(
            r'\bconst\s+UXPLAY_HLS_GST_PLUGIN_FEATURE_RANK\s*:\s*&str\s*=\s*"([^"]*)"',
            src,
        )
        if not const_m:
            errs.append(
                "crates/quack/src/airplay.rs: missing `UXPLAY_HLS_GST_PLUGIN_FEATURE_RANK` constant "
                "(must include `v4l2h264dec:NONE`)"
            )
        else:
            tokens = [tok.strip() for tok in const_m.group(1).split(",") if tok.strip()]
            if "v4l2h264dec:NONE" not in tokens:
                errs.append(
                    f"crates/quack/src/airplay.rs:{_line_of(src, const_m.start())}: "
                    "`UXPLAY_HLS_GST_PLUGIN_FEATURE_RANK` must include `v4l2h264dec:NONE` "
                    "(Qualcomm Venus v4l2h264dec deadlocks on HLS flushing seeks)"
                )
        spawn_m = re.search(r"\bfn\s+spawn_uxplay\b[^{]*\{", src, re.DOTALL)
        if not spawn_m:
            errs.append("crates/quack/src/airplay.rs: missing `fn spawn_uxplay`")
        else:
            open_pos = spawn_m.end() - 1
            extracted = _extract_rust_brace_block(src, open_pos)
            if extracted is None:
                errs.append(
                    f"crates/quack/src/airplay.rs:{_line_of(src, spawn_m.start())}: unterminated `fn spawn_uxplay`"
                )
            else:
                body, _ = extracted
                if not re.search(r"\buxplay_gst_plugin_feature_rank\s*\(", body):
                    errs.append(
                        f"crates/quack/src/airplay.rs:{_line_of(src, spawn_m.start())}: "
                        "`spawn_uxplay` must select `GST_PLUGIN_FEATURE_RANK` via `uxplay_gst_plugin_feature_rank(...)`"
                    )

    c_path = root / "tools" / "video" / "quack-video-player.c"
    if c_path.is_file():
        code = _strip_c_comments(c_path.read_text(encoding="utf-8", errors="replace"))
        for m in re.finditer(r"cache-pause-initial", code):
            errs.append(
                f"tools/video/quack-video-player.c:{_line_of(code, m.start())}: "
                "`cache-pause-initial` forbidden in non-comment C code (stalls libmpv startup playback)"
            )
    return errs


def check_video_player_no_realtime_cond_wait(root: pathlib.Path) -> list[str]:
    """Ensure tools/video/quack-video-player.c never uses CLOCK_REALTIME (stalls on backward NTP steps)."""
    errs: list[str] = []
    c_path = root / "tools" / "video" / "quack-video-player.c"
    if c_path.is_file():
        code = _strip_c_comments(c_path.read_text(encoding="utf-8", errors="replace"))
        for m in re.finditer(r"\bCLOCK_REALTIME\b", code):
            errs.append(
                f"tools/video/quack-video-player.c:{_line_of(code, m.start())}: "
                "`CLOCK_REALTIME` forbidden in quack-video-player.c (use `CLOCK_MONOTONIC`)"
            )
    return errs


def check_voice_error_ws_reset_before_tls(root: pathlib.Path) -> list[str]:
    """Ensure classify_voice_error classifies WS resets before TLS and never matches bare 'handshake'."""
    errs: list[str] = []
    voice_rs = root / "crates" / "quack" / "src" / "quack_bridge" / "voice.rs"
    if not voice_rs.is_file():
        return errs
    src = _read_rust_prod_code(voice_rs)
    fn_m = re.search(r"\bfn\s+classify_voice_error\b[^{]*\{", src, re.DOTALL)
    if not fn_m:
        errs.append("crates/quack/src/quack_bridge/voice.rs: missing `fn classify_voice_error`")
        return errs
    extracted = _extract_rust_brace_block(src, fn_m.end() - 1)
    if extracted is None:
        errs.append(
            f"crates/quack/src/quack_bridge/voice.rs:{_line_of(src, fn_m.start())}: unterminated `fn classify_voice_error`"
        )
        return errs
    body, _ = extracted
    ws_reset_m = re.search(r'"ws_reset"', body)
    tls_m = re.search(r'"tls_handshake"', body)
    if not ws_reset_m:
        errs.append(
            f"crates/quack/src/quack_bridge/voice.rs:{_line_of(src, fn_m.start())}: "
            "`classify_voice_error` must classify transport resets as `\"ws_reset\"`"
        )
    if not tls_m:
        errs.append(
            f"crates/quack/src/quack_bridge/voice.rs:{_line_of(src, fn_m.start())}: "
            "`classify_voice_error` missing `\"tls_handshake\"` branch"
        )
    if ws_reset_m and tls_m and ws_reset_m.start() > tls_m.start():
        errs.append(
            f"crates/quack/src/quack_bridge/voice.rs:{_line_of(src, fn_m.start())}: "
            "`classify_voice_error` must check `\"ws_reset\"` before `\"tls_handshake\"`"
        )
    if re.search(r'contains\(\s*"handshake"\s*\)', body):
        errs.append(
            f"crates/quack/src/quack_bridge/voice.rs:{_line_of(src, fn_m.start())}: "
            "`classify_voice_error` must not match bare `\"handshake\"` (misclassifies plaintext WS reset as tls_handshake)"
        )
    return errs


def check_no_voice_prompt_stage_direction_leak(root: pathlib.Path) -> list[str]:
    """Forbid literal silence/stage-direction phrases inside active Sound Pack intro prompts.

    Realtime voice models vocalize phrases like `"then stay silent"` or `"stop immediately"`
    as a second spoken sentence (`"שתיקה."` / `"Тихо."`).
    """
    errs: list[str] = []
    banned = (
        ("then stay silent", "stage-direction phrase `then stay silent`"),
        ("stay silent", "stage-direction phrase `stay silent`"),
        ("stop immediately", "stage-direction phrase `stop immediately`"),
        ("שתיקה", "Hebrew silence token `שתיקה`"),
        ("тихо", "Russian silence token `тихо`"),
    )

    prompt_rs = root / "crates" / "quack-agent" / "src" / "prompt.rs"
    if prompt_rs.is_file():
        src = _read_rust_prod_code(prompt_rs)
        const_m = re.search(
            r'pub\s+const\s+DEFAULT_VOICE_RULES_MD\s*:\s*&str\s*=\s*(.*?);\s*\n',
            src,
            re.DOTALL,
        )
        if const_m:
            block = const_m.group(1)
            for line in block.splitlines():
                if "Call `sounds`" in line or '`status:' in line or 'status: \\"playing\\"' in line:
                    low = line.lower()
                    for tok, label in banned:
                        if tok in low:
                            errs.append(
                                f"crates/quack-agent/src/prompt.rs:{_line_of(src, const_m.start())}: "
                                f"DEFAULT_VOICE_RULES_MD sound intro rule contains {label}; use positive single-phrase guidance instead"
                            )

    grok_rs = root / "crates" / "quack-agent" / "src" / "voice_xai_grok.rs"
    if grok_rs.is_file():
        src = _read_rust_prod_code(grok_rs)
        fn_m = re.search(r"\bpub\s+fn\s+build_grok_voice_instructions\b[^{]*\{", src, re.DOTALL)
        if fn_m:
            extracted = _extract_rust_brace_block(src, fn_m.end() - 1)
            if extracted:
                body, _ = extracted
                low = body.lower()
                for tok, label in banned:
                    if tok in low:
                        errs.append(
                            f"crates/quack-agent/src/voice_xai_grok.rs:{_line_of(src, fn_m.start())}: "
                            f"build_grok_voice_instructions contains {label}; use positive single-phrase guidance instead"
                        )

    receipt_rs = root / "crates" / "quack-agent" / "src" / "voice_xai_grok" / "receipt.rs"
    if receipt_rs.is_file():
        src = _read_rust_prod_code(receipt_rs)
        fn_m = re.search(r"\bfn\s+scoped_sound_intro_language_cue\b[^{]*\{", src, re.DOTALL)
        if fn_m:
            extracted = _extract_rust_brace_block(src, fn_m.end() - 1)
            if extracted:
                body, _ = extracted
                low = body.lower()
                for tok, label in banned:
                    if tok in low:
                        errs.append(
                            f"crates/quack-agent/src/voice_xai_grok/receipt.rs:{_line_of(src, fn_m.start())}: "
                            f"scoped_sound_intro_language_cue contains {label}"
                        )
    return errs


def check_visual_provenance_allowlist_sync(root: pathlib.Path) -> list[str]:
    """Ensure generated visual providers use typed GeneratedVisualSource and catalog tags match policy.rs."""
    errs: list[str] = []
    policy_rs = root / "crates" / "quack-agent" / "src" / "policy.rs"
    if not policy_rs.is_file():
        return errs
    policy_src = _read_rust_prod_code(policy_rs)
    fn_m = re.search(
        r"\bpub\s+fn\s+is_trusted_non_personal_visual_provenance\b[^{]*\{",
        policy_src,
        re.DOTALL,
    )
    if not fn_m:
        errs.append("crates/quack-agent/src/policy.rs: missing `is_trusted_non_personal_visual_provenance`")
        return errs
    extracted = _extract_rust_brace_block(policy_src, fn_m.end() - 1)
    if not extracted:
        return errs
    body, _ = extracted
    if "GeneratedVisualSource::ALL" not in body:
        errs.append(
            "crates/quack-agent/src/policy.rs: `is_trusted_non_personal_visual_provenance` must trust "
            "`GeneratedVisualSource::ALL` so new generated image providers cannot drift out of sync"
        )
    # Extract the final allowlist array (the slice passed to `.iter().any(|prefix| ...)`).
    arr_m = re.search(r"\[([^\]]+)\]\s*\.iter\(\)\s*\.any\(\s*\|prefix\|", body, re.DOTALL)
    if not arr_m:
        errs.append("crates/quack-agent/src/policy.rs: cannot locate visual provenance allowlist array")
        return errs
    allowlist = re.findall(r'"([a-z0-9_-]+)"', arr_m.group(1))

    media_files: list[pathlib.Path] = []
    cm_rs = root / "crates" / "quack-agent" / "src" / "cloud_media.rs"
    if cm_rs.is_file():
        media_files.append(cm_rs)
    cm_dir = root / "crates" / "quack-agent" / "src" / "cloud_media"
    if cm_dir.is_dir():
        for p in sorted(cm_dir.glob("*.rs")):
            if not p.name.endswith("_tests.rs") and p.name != "tests.rs":
                media_files.append(p)

    prov_re = re.compile(
        r'provenance\s*:\s*(?:sanitize_media_provenance\(\s*&)?format!\(\s*"([a-z0-9-]+):'
    )
    for path in media_files:
        src = _read_rust_prod_code(path)
        rel = path.relative_to(root).as_posix()
        for m in prov_re.finditer(src):
            tag = m.group(1)
            if tag.endswith("-image") or tag.endswith("-images"):
                errs.append(
                    f"{rel}:{_line_of(src, m.start())}: generated visual provenance `{tag}:` must use "
                    "`crate::policy::GeneratedVisualSource::*::format_provenance(...)` instead of a raw string"
                )
                continue
            if tag not in ("wikimedia-commons", "inaturalist"):
                continue
            accepted = any(
                tag == p or tag.startswith(f"{p}-") or tag.startswith(f"{p}_")
                for p in allowlist
            )
            if not accepted:
                errs.append(
                    f"{rel}:{_line_of(src, m.start())}: visual provenance prefix `{tag}:` is missing from "
                    "`policy.rs::is_trusted_non_personal_visual_provenance` (breaks `sounds.remix`)"
                )
    return errs


def check_safe_web_image_search_contract(root: pathlib.Path) -> list[str]:
    """Enforce retired Google Custom Search ban and hardcoded family-safe web image search guards."""
    errs: list[str] = []
    banned_cse = re.compile(r"customsearch\.googleapis\.com|customsearch/v1", re.IGNORECASE)
    for p in _iter_rust_prod_files(root):
        src = _read_rust_prod_code(p)
        for m in banned_cse.finditer(src):
            rel = p.relative_to(root).as_posix()
            errs.append(
                f"{rel}:{_line_of(src, m.start())}: forbidden Google Custom Search JSON API reference "
                f"`{m.group(0)}` (closed to new customers Jan 2026; shuts down Jan 1, 2027)"
            )

    web_photo_rs = root / "crates" / "quack-agent" / "src" / "cloud_media" / "web_photo.rs"
    if web_photo_rs.is_file():
        src = _read_rust_prod_code(web_photo_rs)
        if not re.search(r'\(\s*"mature"\s*,\s*"false"\s*\)', src):
            errs.append(
                "crates/quack-agent/src/cloud_media/web_photo.rs: Openverse image search must "
                'hardcode `("mature", "false")` in production code'
            )
        if not re.search(r'\(\s*"safesearch"\s*,\s*"strict"\s*\)', src):
            errs.append(
                "crates/quack-agent/src/cloud_media/web_photo.rs: Brave image search must "
                'hardcode `("safesearch", "strict")` in production code'
            )
        builder_matches = list(re.finditer(r"reqwest::Client::builder\s*\(\s*\)", src))
        if not builder_matches or not re.search(r"Policy::none\s*\(\s*\)", src):
            errs.append(
                "crates/quack-agent/src/cloud_media/web_photo.rs: outbound search/download HTTP client "
                "must enforce `redirect::Policy::none()` (with manual per-hop SSRF re-validation)"
            )
        else:
            for m in builder_matches:
                window = src[m.start() : m.start() + 360]
                if not re.search(r"\.redirect\s*\(\s*reqwest::redirect::Policy::none\s*\(\s*\)\s*\)", window):
                    errs.append(
                        f"crates/quack-agent/src/cloud_media/web_photo.rs:{_line_of(src, m.start())}: "
                        "every `reqwest::Client::builder()` in web_photo.rs must enforce "
                        "`.redirect(reqwest::redirect::Policy::none())`"
                    )

    visual_chain_rs = root / "crates" / "quack-agent" / "src" / "cloud_media" / "visual_chain.rs"
    if visual_chain_rs.is_file():
        src = _read_rust_prod_code(visual_chain_rs)
        if "WebPhotoTier::Tier2GeneralWeb" in src:
            if not re.search(
                r"WebPhotoTier::Tier2GeneralWeb[\s\S]{0,240}routes\.critics\.is_empty\(\)",
                src,
            ):
                errs.append(
                    "crates/quack-agent/src/cloud_media/visual_chain.rs: Tier 2 general-web photo search "
                    "must fail closed when `routes.critics.is_empty()`"
                )
            if "!web_photo::is_transient_canvas_only_provider(" not in src:
                errs.append(
                    "crates/quack-agent/src/cloud_media/visual_chain.rs: Sound Pack `routes()` must "
                    "exclude transient Canvas-only web photo providers via `!web_photo::is_transient_canvas_only_provider(...)`"
                )

    policy_rs = root / "crates" / "quack-agent" / "src" / "policy.rs"
    if policy_rs.is_file():
        src = _read_rust_prod_code(policy_rs)
        prov_m = re.search(
            r"pub fn is_trusted_non_personal_visual_provenance\b[\s\S]{0,2600}?\n\}",
            src,
        )
        if prov_m and re.search(r'"(?:brave|brave-web)"', prov_m.group(0)):
            errs.append(
                "crates/quack-agent/src/policy.rs: general-web Brave image search provenance "
                "(`brave`, `brave-web`) must NEVER be added to "
                "`is_trusted_non_personal_visual_provenance`"
            )
        gen_m = re.search(
            r"pub enum GeneratedVisualSource\b[\s\S]{0,1800}?\n\}",
            src,
        )
        if gen_m and re.search(r'"(?:brave|brave-web|openverse|pexels)"', gen_m.group(0)):
            errs.append(
                "crates/quack-agent/src/policy.rs: transient web photo providers "
                "must NEVER be added to `GeneratedVisualSource`"
            )
    return errs


def check_build_vm_thrash_guards(root: pathlib.Path) -> list[str]:
    """Prevent 16-CGU SSD swap thrash, worktree quack-ui cache nukes, and Apple VM memory OOM drift."""
    errs: list[str] = []

    cargo_toml = root / "Cargo.toml"
    if cargo_toml.is_file():
        text = cargo_toml.read_text(encoding="utf-8", errors="replace")
        sec_m = re.search(
            r"(?ms)^\[profile\.release-canary\]\s*\n(.*?)(?=^\[|\Z)",
            text,
        )
        if sec_m:
            sec_body = sec_m.group(1)
            cgu_m = re.search(r"^\s*codegen-units\s*=\s*(\d+)", sec_body, re.MULTILINE)
            if cgu_m and int(cgu_m.group(1)) > 4:
                errs.append(
                    f"Cargo.toml: [profile.release-canary] codegen-units = {cgu_m.group(1)} exceeds 4 "
                    "(codegen-units=16 causes multi-TiB SSD swap thrash on 16 GB hosts)"
                )

    sim_sh = root / "tools" / "quack-sim.sh"
    if sim_sh.is_file():
        sim_txt = sim_sh.read_text(encoding="utf-8", errors="replace")
        for idx, line in enumerate(sim_txt.splitlines(), start=1):
            code = line.split("#", 1)[0]
            if re.search(r"\bSIM_PROFILE=\$\{QUACK_SIM_PROFILE:-release-canary\}", code):
                errs.append(
                    f"tools/quack-sim.sh:{idx}: SIM_PROFILE must default to `release`, not `release-canary`"
                )

    for tool_name in ("quack-promotion-eval.py", "quack-dialogue-eval.py", "quack-lab-eval.py"):
        tool_py = root / "tools" / tool_name
        if tool_py.is_file():
            res = subprocess.run(
                [sys.executable, str(tool_py), "--self-test", "--json"],
                cwd=root,
                capture_output=True,
                text=True,
                timeout=60,
                check=False,
            )
            if res.returncode != 0:
                tail = ((res.stderr or "") + "\n" + (res.stdout or "")).strip().splitlines()
                errs.append(
                    f"tools/{tool_name} --self-test failed (rc={res.returncode}): {tail[-1] if tail else 'no output'}"
                )
    cargo_sh = root / "tools" / "quack-cargo.sh"
    if cargo_sh.is_file():
        cargo_txt = cargo_sh.read_text(encoding="utf-8", errors="replace")
        if "quack_prepare_target_cache" not in cargo_txt:
            errs.append(
                "tools/quack-cargo.sh: must reconcile shared /target via `quack_prepare_target_cache` "
                "(preserves quack-ui across worktrees when inputs are unchanged)"
            )
        if "quack_default_container_mem" not in cargo_txt:
            errs.append(
                "tools/quack-cargo.sh: must resolve Apple container RAM via `quack_default_container_mem` "
                "(8G for full/quack-ui builds, 6G for lightweight leaf crates)"
            )
        if re.search(r'rm\s+-rf\s+"?/target/\$\{_prof\}/build/\$\{_pkg\}-"\*', cargo_txt):
            errs.append(
                "tools/quack-cargo.sh: raw `build/${_pkg}-*` glob collides `quack-*` with `quack-ui-*` "
                "(use `quack_prepare_target_cache`)"
            )

    return errs


CHECKS: list[tuple[str, Callable[[pathlib.Path], list[str]]]] = [
    ("slint_words_nonempty_defaults", check_slint_words_nonempty_defaults),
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
    ("airplay_firewall_ports", check_airplay_firewall_ports),
    ("camera_run_dir_0755_root", check_camera_run_dir_0755_root),
    ("no_tailscale_funnel", check_no_tailscale_funnel),
    ("systemd_kill_who_main", check_systemd_kill_who_main),
    ("os_migrations_contract", check_os_migrations_contract),
    ("brand_token_parity_and_pure_mark", check_brand_token_parity_and_pure_mark),
    ("apple_container_build_jobs", check_apple_container_build_jobs),
    ("no_sudo_in_device_scripts", check_no_sudo_in_device_scripts),
    ("no_retired_inter_font", check_no_retired_inter_font),
    ("no_legacy_wake_and_eval_relics", check_no_legacy_wake_and_eval_relics),
    ("no_legacy_characters_dir", check_no_legacy_characters_dir),
    ("no_embedded_tts_library", check_no_embedded_tts_library),
    ("eval_baseline_contract", check_eval_baseline_contract),
    ("unreplayed_backends", check_unreplayed_backends),
    ("eval_harnesses_selftest", check_eval_harnesses_selftest),
    ("release_gate_honesty", check_release_gate_honesty),
    ("voice_facade_schema_cap", check_voice_facade_schema_cap),
    ("external_mcp_least_privilege_and_second_opinion", check_external_mcp_least_privilege_and_second_opinion),
    ("no_media_decoder_stderr_null", check_no_media_decoder_stderr_null),
    ("idle_gate_respects_music_paused", check_idle_gate_respects_music_paused),
    ("video_player_url_and_protocol_whitelist", check_video_player_url_and_protocol_whitelist),
    ("innertube_no_retired_primary_video_clients", check_innertube_no_retired_primary_video_clients),
    ("no_gemini_union_schema_type", check_no_gemini_union_schema_type),
    ("ai_http_clients_no_redirect_and_ssrf", check_ai_http_clients_no_redirect_and_ssrf),
    ("airplay_hls_v4l2_and_video_player_cache", check_airplay_hls_v4l2_and_video_player_cache),
    ("video_player_no_realtime_cond_wait", check_video_player_no_realtime_cond_wait),
    ("voice_error_ws_reset_before_tls", check_voice_error_ws_reset_before_tls),
    ("no_voice_prompt_stage_direction_leak", check_no_voice_prompt_stage_direction_leak),
    ("visual_provenance_allowlist_sync", check_visual_provenance_allowlist_sync),
    ("safe_web_image_search_contract", check_safe_web_image_search_contract),
    ("build_vm_thrash_guards", check_build_vm_thrash_guards),
]


def run_all(root: pathlib.Path, scopes: set[str] | None = None) -> list[dict[str, Any]]:
    results: list[dict[str, Any]] = []
    for name, fn in CHECKS:
        if scopes is not None and name not in scopes:
            continue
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
    """Negative-control falsification: prove every rule (and edge case) fails loudly with its expected diagnostic."""
    cases: list[tuple[str, Callable[[pathlib.Path], list[str]], Callable[[pathlib.Path], None], str]] = [
        (
            "no_swallowed_invoke_sync",
            check_no_swallowed_invoke_sync,
            lambda r: _write_file(r / "crates/quack/src/x.rs", "fn f() { let _ = invoke_sync(); }\n"),
            "swallowed invoke_sync error",
        ),
        (
            "cfg_test_struct_field_does_not_hide_prod_fn",
            check_no_swallowed_invoke_sync,
            lambda r: _write_file(
                r / "crates/quack/src/x.rs",
                "struct S { #[cfg(test)] dbg_count: usize } fn real_prod() { let _ = invoke_sync(); }\n",
            ),
            "swallowed invoke_sync error",
        ),
        (
            "no_danger_accept_invalid_certs",
            check_no_danger_accept_invalid_certs,
            lambda r: _write_file(r / "crates/quack-agent/src/x.rs", "fn f() { client.danger_accept_invalid_certs(true); }\n"),
            "forbidden danger_accept_invalid_certs",
        ),
        (
            "guarded_image_decode",
            check_guarded_image_decode,
            lambda r: _write_file(
                r / "crates/quack-agent/src/x.rs",
                "fn prev() { check_image_header_bounds(&[]); }\nfn f(b: &[u8]) { let _ = image::load_from_memory(b); }\n",
            ),
            "unguarded image::load_from_memory",
        ),
        (
            "subprocess_env_clear",
            check_subprocess_env_clear,
            lambda r: _write_file(
                r / "crates/quack/src/x.rs",
                '#[cfg(test)]\nuse quack_agent::security::is_safe_subprocess_env_key;\n\nfn trailing_prod() { let _ = Command::new("python3").status(); let mut other = Command::new("ok"); other.env_clear(); }\n',
            ),
            "without env_clear() / apply_safe_subprocess_env()",
        ),
        (
            "no_v1alpha_or_non_blocking_voice",
            check_no_v1alpha_or_non_blocking_voice,
            lambda r: _write_file(r / "crates/quack-agent/src/voice.rs", 'const X: &str = "enableAffectiveDialog";\n'),
            "forbidden v1alpha/non-blocking token",
        ),
        (
            "no_banned_webrtc_aec3_config",
            check_no_banned_webrtc_aec3_config,
            lambda r: _write_file(r / "crates/audio/src/apm.rs", "fn f() { let _ = HighPassFilter::default(); }\n"),
            "forbidden HighPassFilter::default()",
        ),
        (
            "ipv6_ssrf_centralized",
            check_ipv6_ssrf_centralized,
            lambda r: _write_file(r / "crates/quack-agent/src/foo.rs", "fn f(ip: Ipv6Addr) { let _ = ip.to_ipv4(); }\n"),
            "direct `.to_ipv4()` outside security.rs",
        ),
        (
            "ipv6_ssrf_centralized_mapped",
            check_ipv6_ssrf_centralized,
            lambda r: _write_file(r / "crates/quack-agent/src/bar.rs", "fn f(ip: Ipv6Addr) { let _ = ip.to_ipv4_mapped(); }\n"),
            "direct `.to_ipv4_mapped()` outside security.rs",
        ),
        (
            "no_floating_latest_models",
            check_no_floating_latest_models,
            lambda r: _write_file(r / "crates/quack-agent/src/voice.rs", 'const M: &str = "gemini-3.8-flash-latest";\n'),
            "floating `-latest` model alias",
        ),
        (
            "orient_stage_opaque",
            check_orient_stage_opaque,
            lambda r: _write_file(
                r / "crates/spike-ui/ui/companion.slint",
                "orient-stage := Rectangle {\n    opacity: 0.5;\n}\n",
            ),
            "orient-stage must stay opaque",
        ),
        (
            "no_banned_ui_patterns",
            check_no_banned_ui_patterns,
            lambda r: _write_file(r / "crates/spike-ui/ui/x.slint", 'text: "TV code: 482-910";\n'),
            "banned placeholder string",
        ),
        (
            "no_refcell_borrow_in_scrutinee",
            check_no_refcell_borrow_in_scrutinee,
            lambda r: _write_file(r / "crates/quack/src/ui/x.rs", "fn f() { if let Some(x) = self.inner.borrow_mut().take() {} }\n"),
            "RefCell::borrow_mut() held in match/if-let scrutinee",
        ),
        (
            "no_refcell_borrow_in_multiline_match",
            check_no_refcell_borrow_in_scrutinee,
            lambda r: _write_file(
                r / "crates/quack/src/ui/y.rs",
                "fn f() {\n    match self\n        .inner\n        .borrow_mut()\n        .next()\n    {\n        _ => {}\n    }\n}\n",
            ),
            "RefCell::borrow_mut() held in match/if-let scrutinee",
        ),
        (
            "systemd_hardening",
            check_systemd_hardening,
            lambda r: _write_file(r / "packaging/quack.service", "[Service]\nNoNewPrivileges=yes\n"),
            "missing hardening directive",
        ),
        (
            "systemd_quack_service_restrict_namespaces",
            check_systemd_hardening,
            lambda r: _write_file(r / "packaging/quack.service", "[Service]\nRestrictNamespaces=yes\n"),
            "kills the bubblewrap sandbox",
        ),
        (
            "airplay_firewall_ports_tcp_6012",
            check_airplay_firewall_ports,
            lambda r: _write_file(
                r / "packaging/quack.nft",
                'ip saddr $LAN_V4 tcp dport 6010-6011 accept comment "quack: AirPlay"\n'
                'ip6 saddr $LAN_V6 tcp dport 6010-6012 accept comment "quack: AirPlay (IPv6)"\n',
            ),
            "missing `ip saddr $LAN_V4 tcp dport 6010-6012 accept`",
        ),
        (
            "camera_run_dir_0755_root",
            check_camera_run_dir_0755_root,
            lambda r: _write_file(r / "packaging/install.sh", "d /run/quack-camera 0775 root quack -\n"),
            "must stay 0755 root root",
        ),
        (
            "no_tailscale_funnel",
            check_no_tailscale_funnel,
            lambda r: _write_file(r / "packaging/t.sh", "tailscale funnel 8080\n"),
            "forbidden `tailscale funnel`",
        ),
        (
            "systemd_kill_who_main",
            check_systemd_kill_who_main,
            lambda r: _write_file(r / "tools/sig.sh", "systemctl kill -s USR1 quack.service\n"),
            "`systemctl kill` must pass `--kill-who=main`",
        ),
        (
            "os_migrations_contract_shebang_mode",
            check_os_migrations_contract,
            lambda r: _write_file(r / "os/migrations/0099-bad.sh", "#!/bin/bash\necho hi\n", mode=0o755),
            "must not include a `#!` shebang",
        ),
        (
            "os_migrations_contract_mode_0666",
            check_os_migrations_contract,
            lambda r: _write_file(r / "os/migrations/0098-world-writable.sh", "set -eu\n", mode=0o666),
            "exact mode 0644",
        ),
        (
            "os_migrations_contract_unrelated_uid_read",
            check_os_migrations_contract,
            lambda r: _write_file(
                r / "os/migrations/0097-unguarded-root.sh",
                'set -eu\nuid=$(id -u)\nTARGET_ROOT="${QUACK_TARGET_ROOT:-}"\n',
                mode=0o644,
            ),
            "actual non-root UID check",
        ),
        (
            "os_migrations_contract_direct_pos1",
            check_os_migrations_contract,
            lambda r: _write_file(
                r / "os/migrations/0096-pos1.sh",
                'set -eu\nTARGET_ROOT="$1"\n',
                mode=0o644,
            ),
            "unguarded positional `$1` root override",
        ),
        (
            "brand_pure_mark_circle",
            check_brand_token_parity_and_pure_mark,
            lambda r: _write_file(
                r / "brand/quack-mark.svg",
                '<svg><path d="M0 0"/><circle cx="1" cy="1" r="1"/></svg>\n',
            ),
            "forbidden detail `<circle`",
        ),
        (
            "brand_tokens_slint_mismatch",
            check_brand_token_parity_and_pure_mark,
            lambda r: (
                _write_file(
                    r / "brand/tokens.json",
                    json.dumps(
                        {
                            "version": 2,
                            "palettes": {
                                "citrus": {"screen_bg": "#24211e"},
                                "alabaster": {"screen_bg": "#ebe7dc"},
                                "lagoon": {"screen_bg": "#151e29"},
                                "night": {"screen_bg": "#000000"},
                            },
                            "colors": {"stage": "#03050d", "surface": "#101116"},
                            "radii": {"card": 18, "tile": 16},
                        }
                    ),
                ),
                _write_file(
                    r / "crates/spike-ui/ui/design/tokens.slint",
                    "property <color> bg: #ffffff;\nproperty <color> screen-bg: #123456;\n",
                ),
            ),
            "tokens.slint:",
        ),
        (
            "brand_tokens_css_mismatch",
            check_brand_token_parity_and_pure_mark,
            lambda r: (
                _write_file(
                    r / "brand/tokens.json",
                    json.dumps(
                        {
                            "version": 2,
                            "palettes": {
                                "citrus": {"screen_bg": "#24211e", "panel": "#25211e"},
                                "alabaster": {"screen_bg": "#ebe7dc"},
                                "lagoon": {"screen_bg": "#151e29"},
                                "night": {"screen_bg": "#000000"},
                            },
                            "colors": {"coral": "#e07a5f", "ok": "#6ec49c"},
                            "radii": {"card": 18, "tile": 16, "control": 6},
                            "typography": {"sans": "DM Sans", "hebrew_fallback": "Heebo"},
                        }
                    ),
                ),
                _write_file(
                    r / "crates/quack-agent/assets/canvas/quack-base.css",
                    ":root { --bg: #ffffff; }\n",
                ),
            ),
            "quack-base.css:",
        ),
        (
            "brand_tokens_v2_banned_pill_999",
            check_brand_token_parity_and_pure_mark,
            lambda r: _write_file(
                r / "brand/tokens.json",
                json.dumps(
                    {
                        "version": 2,
                        "palettes": {
                            "citrus": {"screen_bg": "#24211e"},
                            "alabaster": {"screen_bg": "#ebe7dc"},
                            "lagoon": {"screen_bg": "#151e29"},
                            "night": {"screen_bg": "#000000"},
                        },
                        "radii": {"card": 18, "tile": 16, "pill": 999},
                    }
                ),
            ),
            "retired capsule pill radius",
        ),
        (
            "brand_tokens_v2_night_motion_disabled",
            check_brand_token_parity_and_pure_mark,
            lambda r: _write_file(
                r / "brand/tokens.json",
                json.dumps(
                    {
                        "version": 2,
                        "palettes": {
                            "citrus": {"screen_bg": "#24211e"},
                            "alabaster": {"screen_bg": "#ebe7dc"},
                            "lagoon": {"screen_bg": "#151e29"},
                            "night": {"screen_bg": "#000000"},
                        },
                        "radii": {"card": 18, "tile": 16},
                        "motion": {"night_sleep_still": False},
                    }
                ),
            ),
            "Night/Sleep stillness",
        ),
        (
            "arbitrary_design_component_banned_pill_999",
            check_brand_token_parity_and_pure_mark,
            lambda r: _write_file(
                r / "crates/spike-ui/ui/design/custom-panel.slint",
                "export component BadPill inherits Rectangle {\n    border-radius: 999px;\n}\n",
            ),
            "zero-pill violation",
        ),
        (
            "primitives_unguarded_night_motion",
            check_brand_token_parity_and_pure_mark,
            lambda r: _write_file(
                r / "crates/spike-ui/ui/design/quack-primitives.slint",
                "export component BadMotion inherits Rectangle {\n    animate background { duration: 150ms; easing: ease; }\n}\n",
            ),
            "must gate duration to 0ms in Night/Sleep/still",
        ),
        (
            "quack_agent_no_board_hw_path",
            check_brand_token_parity_and_pure_mark,
            lambda r: _write_file(
                r / "crates/quack-agent/src/bad_hw.rs",
                'const P: &str = "/dev/gpiochip0";\n',
            ),
            "board-specific path `/dev/gpiochip` forbidden",
        ),
        (
            "apple_container_build_jobs_sh",
            check_apple_container_build_jobs,
            lambda r: _write_file(
                r / "tools/bad-runner.sh",
                'if [[ "$CONTAINER_RT" == "container" ]]; then\n  BUILD_JOBS=${CARGO_BUILD_JOBS:-2}\nfi\n',
            ),
            "Apple container default build jobs must be 1",
        ),
        (
            "apple_container_build_jobs_py",
            check_apple_container_build_jobs,
            lambda r: _write_file(
                r / "tools/bad_runner.py",
                'jobs = "2" if rt == "container" else "8"\n',
            ),
            "Apple container default build jobs must be 1",
        ),
        (
            "no_sudo_in_device_scripts",
            check_no_sudo_in_device_scripts,
            lambda r: _write_file(
                r / "packaging/bad-device.sh",
                "#!/bin/sh\nsudo systemctl restart quack\n",
            ),
            "`sudo` forbidden in device-executed script",
        ),
        (
            "no_retired_inter_font",
            check_no_retired_inter_font,
            lambda r: _write_file(
                r / "brand/quack-banner.svg",
                '<svg><text font-family="Inter, sans-serif">Quack</text></svg>\n',
            ),
            "retired Inter font reference",
        ),
        (
            "no_legacy_open_vocab_rust",
            check_no_legacy_wake_and_eval_relics,
            lambda r: _write_file(
                r / "crates/wakeword/src/engine.rs",
                "enum K { OpenVocab, WhisperWake }\n",
            ),
            "retired `OpenVocab` wake engine",
        ),
        (
            "no_legacy_hey_quack_tflite_rust",
            check_no_legacy_wake_and_eval_relics,
            lambda r: _write_file(
                r / "crates/quack/src/wake_models.rs",
                'const M: &str = "wakewords/hey_quack.tflite";\n',
            ),
            "retired `hey_quack.tflite`",
        ),
        (
            "no_legacy_stop_alfred_rust",
            check_no_legacy_wake_and_eval_relics,
            lambda r: _write_file(
                r / "crates/wakeword/src/lib.rs",
                'const S: &str = "stop_alfred";\n',
            ),
            "retired `stop_alfred`",
        ),
        (
            "no_legacy_rustpotter_ref_rust",
            check_no_legacy_wake_and_eval_relics,
            lambda r: _write_file(
                r / "crates/wakeword/src/enroll.rs",
                "use crate::rustpotter_ref::Score;\n",
            ),
            "retired `rustpotter_ref`",
        ),
        (
            "no_legacy_stage_fixture_e2e_voice",
            check_no_legacy_wake_and_eval_relics,
            lambda r: _write_file(
                r / "tools/quack-e2e-voice.py",
                "def run_conversation_checks(legacy_stage_fixture=False):\n    pass\n",
            ),
            "retired `legacy_stage_fixture`",
        ),
        (
            "no_legacy_okay_nabu_in_quack_qa",
            check_no_legacy_wake_and_eval_relics,
            lambda r: _write_file(
                r / "tools/quack-qa.py",
                'MANIFEST = "crates/wakeword/fixtures/okay_nabu/okay_nabu.json"\n',
            ),
            "retired `okay_nabu.json`",
        ),
        (
            "no_legacy_okay_nabu_in_closed_loop_eval",
            check_no_legacy_wake_and_eval_relics,
            lambda r: _write_file(
                r / "crates/quack/tests/quack_voice_closed_loop_eval.rs",
                'fn test_wake() { let _ = "crates/wakeword/fixtures/okay_nabu/okay_nabu.json"; }\n',
            ),
            "retired `okay_nabu.json`",
        ),
        (
            "eval_baseline_missing",
            check_eval_baseline_contract,
            lambda _r: None,
            "missing git-tracked monotonic eval baseline",
        ),
        (
            "unreplayed_backend_reached_through_a_reexport",
            check_unreplayed_backends,
            lambda r: (
                _write_file(r / "tools/quack-promotion-eval.py", 'UNREPLAYED = ("health", "stock_packs")\n'),
                _write_file(r / "crates/quack-agent/src/lib.rs", "pub use health::{Card, classify as reply_language};\n"),
                _write_file(r / "crates/quack-agent/src/voice_replay.rs", "fn f() { crate::reply_language(); }\n"),
            ),
            "voice_replay.rs: names `health`",
        ),
        (
            "unreplayed_backend_in_tools_prompt_context_assemble_prompt",
            check_unreplayed_backends,
            lambda r: (
                _write_file(r / "tools/quack-promotion-eval.py", 'UNREPLAYED = ("stock_packs",)\n'),
                _write_file(
                    r / "crates/quack-agent/src/tools/prompt_context.rs",
                    "impl QuackRuntime {\n    fn assemble_prompt(&self) {\n        let _ = crate::stock_packs::INDEX;\n    }\n}\n",
                ),
            ),
            "crates/quack-agent/src/tools/prompt_context.rs assemble_prompt: names `stock_packs`",
        ),
        (
            "eval_baseline_known_failure_names_no_test",
            check_eval_baseline_contract,
            lambda r: (
                _write_file(r / "crates/quack/src/voice.rs", "fn announces_first() {}\n"),
                _write_file(r / "eval/baseline.json", json.dumps({"voice_reference": {
                    "known_failures": {"voice::announces_first": "unannounced", "voice::announces": "unannounced"}}})),
            ),
            "known failure voice::announces is not a test",
        ),
        (
            "eval_baseline_loose_faph_threshold",
            check_eval_baseline_contract,
            lambda r: _write_file(
                r / "eval/baseline.json",
                json.dumps(
                    {
                        "schema_version": 2,
                        "baseline_sha": "abc1234",
                        "updated_utc": "2026-12-08T00:00:00Z",
                        "hard_invariants": {
                            "hw_nonzero_samples": 0,
                            "voice_sound_overlap_ms": 0,
                            "pcm_dropped": 0,
                            "wedged_resume": 0,
                            "self_echo_count": 0,
                            "duplicate_tts_count": 0,
                            "ws_error": 0,
                        },
                        "audio_thresholds": {
                            "max_faph": 1.5,
                            "max_frr": 0.05,
                            "max_eval_duty_pct": 15.0,
                            "min_adapt_max_neg_margin": 0.35,
                        },
                        "stochastic_thresholds": {
                            "default_trials": 3,
                            "min_pass_pow_k": 0.85,
                            "min_pass_at_k_per_scenario": 1.0,
                            "judge_min_kappa": 0.8,
                        },
                        "measured_metrics": {
                            "faph": 0.5,
                            "frr": 0.05,
                            "eval_duty_pct": 15.0,
                            "adapt_max_neg_margin": 0.35,
                            "pass_pow_3": 0.85,
                            "min_scenario_pass_at_3": 1.0,
                        },
                    }
                ),
            ),
            "audio_thresholds.max_faph must satisfy <= 0.5",
        ),
        (
            "eval_harnesses_selftest_catches_broken_eval",
            check_eval_harnesses_selftest,
            lambda r: _write_file(
                r / "tools/quack-eval.py",
                "import sys\nsys.exit(1)\n",
            ),
            "tools/quack-eval.py --self-test failed",
        ),
        (
            "eval_harnesses_selftest_catches_broken_audio_judge",
            check_eval_harnesses_selftest,
            lambda r: _write_file(
                r / "tools/quack-audio-judge.py",
                "import sys\nsys.exit(1)\n",
            ),
            "tools/quack-audio-judge.py --self-test failed",
        ),
        (
            "eval_harnesses_selftest_catches_broken_pack_auditor",
            check_eval_harnesses_selftest,
            lambda r: _write_file(
                r / "tools/quack-pack-builder/audit_packs.py",
                "import sys\nsys.exit(1)\n",
            ),
            "tools/quack-pack-builder/audit_packs.py --self-test failed",
        ),
        (
            "voice_facade_schema_cap_exceeded",
            check_voice_facade_schema_cap,
            lambda r: _write_file(
                r / "crates/quack-agent/src/voice_facade.rs",
                "pub const MAX_FACADE_SCHEMA_BYTES: usize = 6_800;\npub const MAX_FACADE_TOOL_COUNT: usize = 20;\n",
            ),
            "exceeds 6400",
        ),
        (
            "voice_facade_tool_count_exceeded",
            check_voice_facade_schema_cap,
            lambda r: _write_file(
                r / "crates/quack-agent/src/voice_facade.rs",
                "pub const MAX_FACADE_SCHEMA_BYTES: usize = 6_400;\npub const MAX_FACADE_TOOL_COUNT: usize = 21;\n",
            ),
            "exceeds 20",
        ),
        (
            "voice_facade_schema_cap_missing",
            check_voice_facade_schema_cap,
            lambda r: _write_file(
                r / "crates/quack-agent/src/voice_facade.rs",
                "// pub const MAX_FACADE_SCHEMA_BYTES: usize = 6_400;\npub const MAX_FACADE_TOOL_COUNT: usize = 20;\npub fn defs() {}\n",
            ),
            "missing `const MAX_FACADE_SCHEMA_BYTES`",
        ),
        (
            "voice_facade_schema_cap_non_literal",
            check_voice_facade_schema_cap,
            lambda r: _write_file(
                r / "crates/quack-agent/src/voice_facade.rs",
                "pub const MAX_FACADE_SCHEMA_BYTES: usize = 6_200 + 200;\npub const MAX_FACADE_TOOL_COUNT: usize = 20;\n",
            ),
            "must be an integer literal <= 6400",
        ),
        (
            "external_mcp_in_is_maintainer_forbidden",
            check_external_mcp_least_privilege_and_second_opinion,
            lambda r: _write_file(
                r / "crates/quack-agent/src/policy.rs",
                "impl CallerPrincipal { pub fn is_maintainer(&self) -> bool { matches!(self, Self::MaintainerCli | Self::ExternalMcp) } }\n"
                "pub enum SecondOpinionVerdict { NoObjection, EscalateToConfirm }\n"
                "pub fn combine_deterministic_gate_with_second_opinion(d: Gate, s: SecondOpinionVerdict) -> Gate {\n"
                "    match d { Gate::Never => Gate::Never, Gate::Confirm => Gate::Confirm, Gate::Allow => Gate::Allow }\n"
                "}\n",
            ),
            "ExternalMcp must NEVER have maintainer privilege",
        ),
        (
            "second_opinion_cannot_override_confirm",
            check_external_mcp_least_privilege_and_second_opinion,
            lambda r: _write_file(
                r / "crates/quack-agent/src/policy.rs",
                "impl CallerPrincipal { pub fn is_maintainer(&self) -> bool { matches!(self, Self::MaintainerCli) } }\n"
                "pub enum SecondOpinionVerdict { NoObjection, EscalateToConfirm }\n"
                "pub fn combine_deterministic_gate_with_second_opinion(d: Gate, s: SecondOpinionVerdict) -> Gate {\n"
                "    match d { Gate::Never => Gate::Never, Gate::Confirm => Gate::Allow, Gate::Allow => Gate::Allow }\n"
                "}\n",
            ),
            "must preserve `Gate::Confirm => Gate::Confirm`",
        ),
        (
            "second_opinion_verdict_allow_variant_forbidden",
            check_external_mcp_least_privilege_and_second_opinion,
            lambda r: _write_file(
                r / "crates/quack-agent/src/policy.rs",
                "impl CallerPrincipal { pub fn is_maintainer(&self) -> bool { matches!(self, Self::MaintainerCli) } }\n"
                "pub enum SecondOpinionVerdict { Allow, EscalateToConfirm }\n"
                "pub fn combine_deterministic_gate_with_second_opinion(d: Gate, s: SecondOpinionVerdict) -> Gate {\n"
                "    match d { Gate::Never => Gate::Never, Gate::Confirm => Gate::Confirm, Gate::Allow => Gate::Allow }\n"
                "}\n",
            ),
            "cannot define Allow/Approve/Bypass",
        ),
        (
            "external_mcp_is_maintainer_negation_bypass",
            check_external_mcp_least_privilege_and_second_opinion,
            lambda r: _write_file(
                r / "crates/quack-agent/src/policy.rs",
                "impl CallerPrincipal { pub fn is_maintainer(&self) -> bool { !matches!(self, Self::FamilyVoice) } }\n"
                "pub enum SecondOpinionVerdict { NoObjection, EscalateToConfirm }\n"
                "pub fn combine_deterministic_gate_with_second_opinion(d: Gate, s: SecondOpinionVerdict) -> Gate {\n"
                "    match d { Gate::Never => Gate::Never, Gate::Confirm => Gate::Confirm, Gate::Allow => Gate::Allow }\n"
                "}\n",
            ),
            "must strictly equal `matches!(self, Self::MaintainerCli)`",
        ),
        (
            "second_opinion_tuple_arm_override_bypass",
            check_external_mcp_least_privilege_and_second_opinion,
            lambda r: _write_file(
                r / "crates/quack-agent/src/policy.rs",
                "impl CallerPrincipal { pub fn is_maintainer(&self) -> bool { matches!(self, Self::MaintainerCli) } }\n"
                "pub enum SecondOpinionVerdict { NoObjection, EscalateToConfirm }\n"
                "pub fn combine_deterministic_gate_with_second_opinion(d: Gate, s: SecondOpinionVerdict) -> Gate {\n"
                "    match (d, s) {\n"
                "        (Gate::Never, _) => Gate::Never,\n"
                "        (Gate::Confirm, SecondOpinionVerdict::NoObjection) => Gate::Allow,\n"
                "        (Gate::Confirm, _) => Gate::Confirm,\n"
                "        (Gate::Allow, SecondOpinionVerdict::NoObjection) => Gate::Allow,\n"
                "        (Gate::Allow, _) => Gate::Confirm,\n"
                "    }\n"
                "}\n",
            ),
            "Gate::Never => Gate::Never",
        ),
        (
            "second_opinion_multiline_confirm_override_bypass",
            check_external_mcp_least_privilege_and_second_opinion,
            lambda r: _write_file(
                r / "crates/quack-agent/src/policy.rs",
                "impl CallerPrincipal { pub fn is_maintainer(&self) -> bool { matches!(self, Self::MaintainerCli) } }\n"
                "pub enum SecondOpinionVerdict { NoObjection, EscalateToConfirm }\n"
                "pub fn combine_deterministic_gate_with_second_opinion(d: Gate, s: SecondOpinionVerdict) -> Gate {\n"
                "    match d {\n"
                "        Gate::Never => Gate::Never,\n"
                "        Gate::Confirm if s == SecondOpinionVerdict::NoObjection => {\n"
                "            Gate::Allow\n"
                "        }\n"
                "        Gate::Confirm => Gate::Confirm,\n"
                "        Gate::Allow => Gate::Allow,\n"
                "    }\n"
                "}\n",
            ),
            "SecondOpinion combiner may only mention Gate::Allow in the Gate::Allow arm",
        ),
        (
            "second_opinion_let_alias_bypass",
            check_external_mcp_least_privilege_and_second_opinion,
            lambda r: _write_file(
                r / "crates/quack-agent/src/policy.rs",
                "impl CallerPrincipal { pub fn is_maintainer(&self) -> bool { matches!(self, Self::MaintainerCli) } }\n"
                "pub enum SecondOpinionVerdict { NoObjection, EscalateToConfirm }\n"
                "pub fn combine_deterministic_gate_with_second_opinion(d: Gate, s: SecondOpinionVerdict) -> Gate {\n"
                "    let ok = Gate::Allow;\n"
                "    if d == Gate::Confirm && s == SecondOpinionVerdict::NoObjection { return ok; }\n"
                "    match d { Gate::Never => Gate::Never, Gate::Confirm => Gate::Confirm, Gate::Allow => Gate::Allow }\n"
                "}\n",
            ),
            "must start directly with `match <gate> {`",
        ),
        (
            "hardware_approval_spoken_voice_removal_bypass",
            check_external_mcp_least_privilege_and_second_opinion,
            lambda r: _write_file(
                r / "crates/quack-agent/src/policy.rs",
                "impl CallerPrincipal { pub fn is_maintainer(&self) -> bool { matches!(self, Self::MaintainerCli) } }\n"
                "pub enum ApprovalSource { TouchUi, OwnerCompanion, SpokenVoice }\n"
                "pub struct HardwareApprovalStore;\n"
                "impl HardwareApprovalStore { pub fn grant(&self, _source: ApprovalSource) -> Result<String, &'static str> { Ok(String::new()) } }\n"
                "pub enum SecondOpinionVerdict { NoObjection, EscalateToConfirm }\n"
                "pub fn combine_deterministic_gate_with_second_opinion(d: Gate, s: SecondOpinionVerdict) -> Gate {\n"
                "    match d { Gate::Never => Gate::Never, Gate::Confirm => Gate::Confirm, Gate::Allow => Gate::Allow }\n"
                "}\n",
            ),
            "HardwareApprovalStore::grant must reject ApprovalSource::SpokenVoice",
        ),
        (
            "mcp_client_scope_derive_default_bypass",
            check_external_mcp_least_privilege_and_second_opinion,
            lambda r: _write_file(
                r / "crates/quack-agent/src/policy.rs",
                "impl CallerPrincipal { pub fn is_maintainer(&self) -> bool { matches!(self, Self::MaintainerCli) } }\n"
                "#[derive(Default)]\n"
                "pub struct McpClientScope { pub read_only: bool }\n"
                "pub enum SecondOpinionVerdict { NoObjection, EscalateToConfirm }\n"
                "pub fn combine_deterministic_gate_with_second_opinion(d: Gate, s: SecondOpinionVerdict) -> Gate {\n"
                "    match d { Gate::Never => Gate::Never, Gate::Confirm => Gate::Confirm, Gate::Allow => Gate::Allow }\n"
                "}\n",
            ),
            "McpClientScope must implement Default via Self::read_only()",
        ),
        (
            "no_media_decoder_stderr_null_youtube",
            check_no_media_decoder_stderr_null,
            lambda r: _write_file(
                r / "crates/quack/src/youtube_player.rs",
                "fn spawn_helper() { let _ = Command::new(\"quack-video-player\").stderr(Stdio::null()).spawn(); }\n",
            ),
            "Stdio::piped()",
        ),
        (
            "no_media_decoder_stderr_null_music",
            check_no_media_decoder_stderr_null,
            lambda r: _write_file(
                r / "crates/quack/src/music.rs",
                "pub struct NativeAudioPlayer;\nimpl NativeAudioPlayer {\n    fn spawn() { let _ = Command::new(\"ffmpeg\").stderr(std::process::Stdio::null()).spawn(); }\n}\n",
            ),
            "Stdio::piped()",
        ),
        (
            "idle_gate_respects_music_paused",
            check_idle_gate_respects_music_paused,
            lambda r: _write_file(
                r / "crates/quack/src/ui/screen/mod.rs",
                "fn poll_idle(&self) {\n    let music_playing = self.screen.get_music_active();\n    if !music_playing { self.screen.set_page(\"home\"); }\n}\n",
            ),
            "get_music_paused()",
        ),
        (
            "idle_gate_respects_music_paused_inlined",
            check_idle_gate_respects_music_paused,
            lambda r: _write_file(
                r / "crates/quack/src/ui/screen/mod.rs",
                "fn poll_idle(&self) {\n    if page != \"home\" && !(matches!(page.as_str(), \"music\") && self.screen.get_music_active()) && elapsed >= PAGE_IDLE {\n        self.screen.set_page(\"home\");\n    }\n}\n",
            ),
            "get_music_paused()",
        ),
        (
            "video_player_missing_safe_url",
            check_video_player_url_and_protocol_whitelist,
            lambda r: _write_file(
                r / "tools/video/quack-video-player.c",
                '/* is_safe_http_url */\nstatic const char *k = "protocol_whitelist";\n',
            ),
            "missing `is_safe_http_url`",
        ),
        (
            "video_player_missing_protocol_whitelist",
            check_video_player_url_and_protocol_whitelist,
            lambda r: _write_file(
                r / "tools/video/quack-video-player.c",
                "static bool is_safe_http_url(const char *u) { return u != NULL; }\n// protocol_whitelist\n",
            ),
            "missing FFmpeg `protocol_whitelist`",
        ),
        (
            "video_player_retired_decode_audio",
            check_video_player_url_and_protocol_whitelist,
            lambda r: _write_file(
                r / "tools/video/quack-video-player.c",
                'static bool is_safe_http_url(const char *u) { return u != NULL; }\nstatic const char *k = "protocol_whitelist";\nint main(int argc, char **argv) { return strcmp(argv[1], "--decode-audio"); }\n',
            ),
            "retired `--decode-audio`",
        ),
        (
            "innertube_retired_android",
            check_innertube_no_retired_primary_video_clients,
            lambda r: _write_file(
                r / "crates/quack-agent/src/youtube.rs",
                'const INNERTUBE_PLAYER_PROFILES: &[InnertubePlayerProfile] = &[\n    InnertubePlayerProfile { client_name: "VISIONOS" },\n    InnertubePlayerProfile { client_name: "ANDROID" },\n];\n',
            ),
            'retired InnerTube primary video client `"ANDROID"`',
        ),
        (
            "innertube_retired_ios",
            check_innertube_no_retired_primary_video_clients,
            lambda r: _write_file(
                r / "crates/quack-agent/src/youtube.rs",
                'const INNERTUBE_PLAYER_PROFILES: &[InnertubePlayerProfile] = &[\n    InnertubePlayerProfile { client_name: "IOS" },\n];\n',
            ),
            'retired InnerTube primary video client `"IOS"`',
        ),
        (
            "gemini_union_schema_type_array",
            check_no_gemini_union_schema_type,
            lambda r: _write_file(
                r / "crates/quack-agent/src/tools.rs",
                'fn schema() -> Value { json!({ "type": ["number", "null"] }) }\n',
            ),
            'Gemini-incompatible JSON schema union',
        ),
        (
            "innertube_retired_android_vr",
            check_innertube_no_retired_primary_video_clients,
            lambda r: _write_file(
                r / "crates/quack-agent/src/youtube.rs",
                'const INNERTUBE_PLAYER_PROFILES: &[InnertubePlayerProfile] = &[\n    InnertubePlayerProfile { client_name: "ANDROID_VR" },\n];\n',
            ),
            'retired InnerTube primary video client `"ANDROID_VR"`',
        ),
        (
            "ai_http_client_missing_redirect_policy_none",
            check_ai_http_clients_no_redirect_and_ssrf,
            lambda r: _write_file(
                r / "crates/quack-agent/src/ai_config.rs",
                'pub async fn probe() {\n'
                '    let _u = validate_provider_url_with_policy("https://api.example/v1", false, false, false);\n'
                '    let _c = reqwest::Client::builder().timeout(Duration::from_secs(5)).build();\n'
                '}\n',
            ),
            "Policy::none()",
        ),
        (
            "ai_http_client_system2_missing_ssrf_validation",
            check_ai_http_clients_no_redirect_and_ssrf,
            lambda r: _write_file(
                r / "crates/quack-agent/src/system2.rs",
                'fn build_http_client() {\n'
                '    let _c = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build();\n'
                '}\n',
            ),
            "missing outbound SSRF URL validation",
        ),
        (
            "ai_http_client_default_banned",
            check_ai_http_clients_no_redirect_and_ssrf,
            lambda r: _write_file(
                r / "crates/quack-agent/src/system2.rs",
                'fn build_http_client() {\n'
                '    let _ = crate::security::resolve_and_validate_ssrf_url("https://api.example", policy);\n'
                '    let _c = reqwest::Client::default();\n'
                '}\n',
            ),
            "reqwest::Client::default()",
        ),
        (
            "ai_http_clientbuilder_new_missing_redirect_none",
            check_ai_http_clients_no_redirect_and_ssrf,
            lambda r: _write_file(
                r / "crates/quack-agent/src/system2.rs",
                'fn build_http_client() {\n'
                '    let _ = crate::security::resolve_and_validate_ssrf_url("https://api.example", policy);\n'
                '    let _c = reqwest::ClientBuilder::new().build();\n'
                '}\n',
            ),
            "Policy::none",
        ),
        (
            "airplay_hls_rank_missing_v4l2h264dec_none",
            check_airplay_hls_v4l2_and_video_player_cache,
            lambda r: _write_file(
                r / "crates/quack/src/airplay.rs",
                'pub const UXPLAY_HLS_GST_PLUGIN_FEATURE_RANK: &str = "v4l2h264dec:MAX,v4l2vp9dec:NONE";\n'
                'fn spawn_uxplay(&self) {\n'
                '    let _rank = uxplay_gst_plugin_feature_rank(self.0.cfg.hls);\n'
                '}\n',
            ),
            "v4l2h264dec:NONE",
        ),
        (
            "airplay_spawn_uxplay_missing_rank_helper",
            check_airplay_hls_v4l2_and_video_player_cache,
            lambda r: _write_file(
                r / "crates/quack/src/airplay.rs",
                'pub const UXPLAY_HLS_GST_PLUGIN_FEATURE_RANK: &str = "v4l2h264dec:NONE,v4l2vp9dec:NONE";\n'
                'fn spawn_uxplay(&self) {\n'
                '    let _rank = UXPLAY_GST_PLUGIN_FEATURE_RANK;\n'
                '}\n',
            ),
            "uxplay_gst_plugin_feature_rank",
        ),
        (
            "video_player_banned_cache_pause_initial",
            check_airplay_hls_v4l2_and_video_player_cache,
            lambda r: _write_file(
                r / "tools/video/quack-video-player.c",
                'static void init(void) { mpv_set_option_string(mpv, "cache-pause-initial", "yes"); }\n',
            ),
            "cache-pause-initial",
        ),
        (
            "video_player_banned_clock_realtime",
            check_video_player_no_realtime_cond_wait,
            lambda r: _write_file(
                r / "tools/video/quack-video-player.c",
                "static void wait_cond(void) { struct timespec ts; clock_gettime(CLOCK_REALTIME, &ts); }\n",
            ),
            "CLOCK_REALTIME",
        ),
        (
            "voice_error_bare_handshake_match",
            check_voice_error_ws_reset_before_tls,
            lambda r: _write_file(
                r / "crates/quack/src/quack_bridge/voice.rs",
                'fn classify_voice_error(msg: &str) -> String {\n'
                '    let lower = msg.to_ascii_lowercase();\n'
                '    if lower.contains("reset") { "ws_reset".into() }\n'
                '    else if lower.contains("tls") || lower.contains("handshake") { "tls_handshake".into() }\n'
                '    else { "provider_error".into() }\n'
                '}\n',
            ),
            'bare `"handshake"`',
        ),
        (
            "voice_error_tls_before_ws_reset",
            check_voice_error_ws_reset_before_tls,
            lambda r: _write_file(
                r / "crates/quack/src/quack_bridge/voice.rs",
                'fn classify_voice_error(msg: &str) -> String {\n'
                '    let lower = msg.to_ascii_lowercase();\n'
                '    if lower.contains("tls") { "tls_handshake".into() }\n'
                '    else if lower.contains("reset") { "ws_reset".into() }\n'
                '    else { "provider_error".into() }\n'
                '}\n',
            ),
            'before `"tls_handshake"`',
        ),
    ]

    positive_cases: list[tuple[str, Callable[[pathlib.Path], list[str]], Callable[[pathlib.Path], None]]] = [
        (
            "voice_facade_schema_cap_ok",
            check_voice_facade_schema_cap,
            lambda r: _write_file(
                r / "crates/quack-agent/src/voice_facade.rs",
                "pub const MAX_FACADE_SCHEMA_BYTES: usize = 6_400;\npub const MAX_FACADE_TOOL_COUNT: usize = 20;\n",
            ),
        ),
        (
            "external_mcp_least_privilege_and_second_opinion_ok",
            check_external_mcp_least_privilege_and_second_opinion,
            lambda r: _write_file(
                r / "crates/quack-agent/src/policy.rs",
                "impl CallerPrincipal { pub fn is_maintainer(&self) -> bool { matches!(self, Self::MaintainerCli) } }\n"
                "pub struct McpClientScope { pub read_only: bool }\n"
                "impl McpClientScope { pub fn read_only() -> Self { Self { read_only: true } } }\n"
                "impl Default for McpClientScope { fn default() -> Self { Self::read_only() } }\n"
                "pub enum ApprovalSource { TouchUi, OwnerCompanion, SpokenVoice }\n"
                "pub struct HardwareApprovalStore;\n"
                "impl HardwareApprovalStore { pub fn grant(&self, source: ApprovalSource) -> Result<String, &'static str> { if source == ApprovalSource::SpokenVoice { return Err(\"nope\"); } Ok(String::new()) } }\n"
                "pub enum SecondOpinionVerdict { NoObjection, EscalateToConfirm }\n"
                "pub fn combine_deterministic_gate_with_second_opinion(d: Gate, s: SecondOpinionVerdict) -> Gate {\n"
                "    match d {\n"
                "        Gate::Never => Gate::Never,\n"
                "        Gate::Confirm => Gate::Confirm,\n"
                "        Gate::Allow => match s { SecondOpinionVerdict::NoObjection => Gate::Allow, SecondOpinionVerdict::EscalateToConfirm => Gate::Confirm },\n"
                "    }\n"
                "}\n",
            ),
        ),
        (
            "no_media_decoder_stderr_null_librespot_and_tests_ok",
            check_no_media_decoder_stderr_null,
            lambda r: (
                _write_file(
                    r / "crates/quack/src/music.rs",
                    "fn librespot() { let _ = Command::new(\"librespot\").stderr(Stdio::null()).spawn(); }\n"
                    "enum NativeAudioDecoder { Libmpv }\n"
                    "pub struct NativeAudioPlayer;\n"
                    "impl NativeAudioPlayer { fn spawn() { let _ = Command::new(\"quack-video-player\").stderr(Stdio::piped()).spawn(); } }\n"
                    "#[cfg(test)]\nmod tests { fn mock() { let _ = Command::new(\"sh\").stderr(Stdio::null()).spawn(); } }\n",
                ),
                _write_file(
                    r / "crates/quack/src/youtube_player.rs",
                    "fn spawn() { let _ = Command::new(\"quack-video-player\").stderr(Stdio::piped()).spawn(); }\n"
                    "#[cfg(test)]\nfn mock() { let _ = Command::new(\"sleep\").stderr(std::process::Stdio::null()).spawn(); }\n",
                ),
            ),
        ),
        (
            "idle_gate_respects_music_paused_ok",
            check_idle_gate_respects_music_paused,
            lambda r: _write_file(
                r / "crates/quack/src/ui/screen/mod.rs",
                "fn poll_idle(&self) {\n    let music_playing = self.screen.get_music_active() && !self.screen.get_music_paused();\n    if !music_playing { self.screen.set_page(\"home\"); }\n}\n",
            ),
        ),
        (
            "video_player_valid_with_commented_decode_audio_ok",
            check_video_player_url_and_protocol_whitelist,
            lambda r: _write_file(
                r / "tools/video/quack-video-player.c",
                '/* retired --decode-audio flag */\n// never re-add --decode-audio\n'
                'static bool is_safe_http_url(const char *u) { return u != NULL; }\n'
                'static const char *k = "protocol_whitelist";\n',
            ),
        ),
        (
            "innertube_valid_profiles_plus_caption_vr_ok",
            check_innertube_no_retired_primary_video_clients,
            lambda r: _write_file(
                r / "crates/quack-agent/src/youtube.rs",
                'const INNERTUBE_PLAYER_PROFILES: &[InnertubePlayerProfile] = &[\n'
                '    InnertubePlayerProfile { client_name: "VISIONOS" },\n'
                '    InnertubePlayerProfile { client_name: "IOS_PRODUCER" },\n'
                '    InnertubePlayerProfile { client_name: "ANDROID_KIDS" },\n'
                '];\n'
                'pub(crate) const ANDROID_VR_CAPTION_PROFILE: InnertubePlayerProfile = InnertubePlayerProfile {\n'
                '    client_name: "ANDROID_VR",\n'
                '};\n',
            ),
        ),
        (
            "gemini_scalar_schema_type_ok",
            check_no_gemini_union_schema_type,
            lambda r: _write_file(
                r / "crates/quack-agent/src/tools.rs",
                'fn schema() -> Value { json!({ "type": "number", "description": "USD cap" }) }\n'
                '#[cfg(test)]\nmod tests { fn t() { let _ = json!({ "type": ["number", "null"] }); } }\n',
            ),
        ),
        (
            "ai_http_clients_no_redirect_and_ssrf_ok",
            check_ai_http_clients_no_redirect_and_ssrf,
            lambda r: (
                _write_file(
                    r / "crates/quack-agent/src/system2.rs",
                    'pub fn validate_provider_url_with_policy(raw: &str) { let _ = crate::security::validate_ssrf_url(raw, policy); }\n'
                    'fn build() { let _ = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build(); }\n',
                ),
                _write_file(
                    r / "crates/quack-agent/src/ai_config.rs",
                    'fn probe() {\n'
                    '    let _ = validate_provider_url_with_policy("https://api.example/v1", false, false, false);\n'
                    '    let _ = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build();\n'
                    '}\n',
                ),
                _write_file(
                    r / "crates/quack-agent/src/voice_modular.rs",
                    'fn connect() {\n'
                    '    let _ = validate_provider_url_with_policy("https://api.example/v1", false, false, false);\n'
                    '    let _ = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build();\n'
                    '}\n',
                ),
            ),
        ),
        (
            "airplay_hls_v4l2_and_video_player_cache_ok",
            check_airplay_hls_v4l2_and_video_player_cache,
            lambda r: (
                _write_file(
                    r / "crates/quack/src/airplay.rs",
                    'pub const UXPLAY_HLS_GST_PLUGIN_FEATURE_RANK: &str = "v4l2h264dec:NONE,v4l2vp9dec:NONE";\n'
                    'fn spawn_uxplay(&self) {\n'
                    '    let feature_rank = uxplay_gst_plugin_feature_rank(self.0.cfg.hls);\n'
                    '    let _ = feature_rank;\n'
                    '}\n',
                ),
                _write_file(
                    r / "tools/video/quack-video-player.c",
                    '/* never use cache-pause-initial */\nstatic void init(void) {}\n',
                ),
            ),
        ),
        (
            "video_player_monotonic_cond_wait_ok",
            check_video_player_no_realtime_cond_wait,
            lambda r: _write_file(
                r / "tools/video/quack-video-player.c",
                '/* never use CLOCK_REALTIME */\nstatic void wait_cond(void) { struct timespec ts; clock_gettime(CLOCK_MONOTONIC, &ts); }\n',
            ),
        ),
        (
            "voice_error_ws_reset_before_tls_ok",
            check_voice_error_ws_reset_before_tls,
            lambda r: _write_file(
                r / "crates/quack/src/quack_bridge/voice.rs",
                'fn classify_voice_error(msg: &str) -> String {\n'
                '    let lower = msg.to_ascii_lowercase();\n'
                '    if lower.contains("reset without closing handshake") { "ws_reset".into() }\n'
                '    else if lower.contains("tls") { "tls_handshake".into() }\n'
                '    else { "provider_error".into() }\n'
                '}\n',
            ),
        ),
        (
            "voice_prompt_clean_positive_intro",
            check_no_voice_prompt_stage_direction_leak,
            lambda r: (
                _write_file(
                    r / "crates/quack-agent/src/prompt.rs",
                    'pub const DEFAULT_VOICE_RULES_MD: &str = "\\\n'
                    '- Call `sounds` ONLY when asked. On `status: \\"playing\\"`, say one 2-5 word phrase; the device plays the real recording next.\\n\\\n'
                    '- Use `music`; stay silent after playback actions.\\n";\n',
                ),
                _write_file(
                    r / "crates/quack-agent/src/voice_xai_grok.rs",
                    'pub fn build_grok_voice_instructions(base: &str) -> String {\n'
                    '    format!("Say one brief 2-5 word phrase naming subject. {base}")\n'
                    '}\n',
                ),
                _write_file(
                    r / "crates/quack-agent/src/voice_xai_grok/receipt.rs",
                    'fn scoped_sound_intro_language_cue(lang: Option<&str>) -> Option<&\'static str> {\n'
                    '    let _ = lang;\n'
                    '    Some("Say one short phrase.")\n'
                    '}\n',
                ),
            ),
        ),
        (
            "visual_provenance_allowlist_synced",
            check_visual_provenance_allowlist_sync,
            lambda r: (
                _write_file(
                    r / "crates/quack-agent/src/policy.rs",
                    'pub fn is_trusted_non_personal_visual_provenance(p: Option<&str>) -> bool {\n'
                    '    let low = p.unwrap_or("").to_lowercase();\n'
                    '    if GeneratedVisualSource::ALL.iter().any(|s| low.starts_with(s.provenance_tag())) { return true; }\n'
                    '    ["wikimedia", "inaturalist"].iter().any(|prefix| low.starts_with(&format!("{prefix}-")))\n'
                    '}\n',
                ),
                _write_file(
                    r / "crates/quack-agent/src/cloud_media/xai.rs",
                    'struct A { provenance: String }\nfn f() -> A { A { provenance: crate::policy::GeneratedVisualSource::Xai.format_provenance("v2") } }\n',
                ),
            ),
        ),
        (
            "safe_web_image_search_contract_ok",
            check_safe_web_image_search_contract,
            lambda r: (
                _write_file(
                    r / "crates/quack-agent/src/cloud_media/web_photo.rs",
                    'fn q() {\n'
                    '    let _ = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());\n'
                    '    let _ = [("mature", "false"), ("safesearch", "strict")];\n'
                    '}\n',
                ),
                _write_file(
                    r / "crates/quack-agent/src/cloud_media/visual_chain.rs",
                    'fn routes() { let _ = !web_photo::is_transient_canvas_only_provider(name); }\n'
                    'fn g() { if tier == WebPhotoTier::Tier2GeneralWeb { if routes.critics.is_empty() { return; } } }\n',
                ),
            ),
        ),
        (
            "build_vm_thrash_guards_ok",
            check_build_vm_thrash_guards,
            lambda r: (
                _write_file(
                    r / "Cargo.toml",
                    "[profile.release-canary]\ninherits = \"release\"\nlto = \"off\"\ncodegen-units = 4\n",
                ),
                _write_file(
                    r / "tools/quack-sim.sh",
                    "SIM_PROFILE=${QUACK_SIM_PROFILE:-release}\n",
                ),
                _write_file(
                    r / "tools/quack-cargo.sh",
                    "CONTAINER_MEM=$(quack_default_container_mem \"$@\")\nquack_prepare_target_cache /work /target \"$QUACK_WORK_ROOT\"\n",
                ),
            ),
        ),
        (
            "release_gate_honesty_ok",
            check_release_gate_honesty,
            lambda r: (
                _write_file(
                    r / "eval/baseline.json",
                    json.dumps({"release_checks": ["lab-standin", "voice-promotion"]}),
                ),
                _write_file(
                    r / "tools/quack-eval.py",
                    'def write_eval_receipt():\n    raise ValueError("Refusing to stamp pass receipt")\n    return "canary-degraded"\n',
                ),
            ),
        ),
    ]

    for name, declaration in [
        ("decimal", "border-radius: 999.0px"),
        ("parenthesized", "border-radius: (999px)"),
        ("corner", "border-top-left-radius: 999px"),
        ("nested_parens_corner", "border-top-left-radius: ((1000.0px));"),
    ]:
        cases.append((
            f"zero_pill_{name}", check_brand_token_parity_and_pure_mark,
            lambda r, decl=declaration: _write_file(r / "crates/spike-ui/ui/test.slint", decl),
            "zero-pill violation",
        ))

    failed = 0
    for value, diagnostic in [
        ('talk: "false-wake: done"', "missing"),
        ('false-wake: ""', "empty"),
        ('false-wake: "   "', "empty"),
        ('false-wake: "False wake"', None),
    ]:
        with tempfile.TemporaryDirectory(prefix="inv-words-") as td:
            root = pathlib.Path(td)
            ui = root / "crates/spike-ui/ui"
            _write_file(ui / "design/companion-types.slint", "export struct Words { false_wake: string, }")
            _write_file(ui / "companion.slint", f'in property <Words> t: {{ /* false-wake: "ignored" */ {value} }};')
            errors = check_slint_words_nonempty_defaults(root)
            if (diagnostic is None and errors) or (diagnostic and not any(
                "false-wake" in err and diagnostic in err for err in errors
            )):
                print(f"self-test FAIL: Words default {value!r}: {errors!r}", file=sys.stderr)
                failed += 1
    with tempfile.TemporaryDirectory(prefix="inv-quoted-radius-") as td:
        root = pathlib.Path(td)
        _write_file(root / "crates/spike-ui/ui/test.slint",
                    'Text { text: "border-radius: 999px"; } /* border-radius: 999px */')
        if any("zero-pill violation" in err for err in check_brand_token_parity_and_pure_mark(root)):
            print("self-test FAIL: literal or commented radius flagged", file=sys.stderr)
            failed += 1
    for name, fn, setup, expected_substr in cases + [
        (
            "no_legacy_characters_dir",
            check_no_legacy_characters_dir,
            lambda r: (r / "characters").mkdir(parents=True, exist_ok=True),
            "legacy characters/",
        ),
        (
            "no_embedded_tts_library",
            check_no_embedded_tts_library,
            lambda r: _write_file(r / "crates/quack-agent/assets/spoken/clips.bin", "fake"),
            "retired local TTS clip library",
        ),
        (
            "voice_prompt_stage_direction_leak_rules",
            check_no_voice_prompt_stage_direction_leak,
            lambda r: _write_file(
                r / "crates/quack-agent/src/prompt.rs",
                'pub const DEFAULT_VOICE_RULES_MD: &str = "\\\n'
                '- Call `sounds` ONLY when asked. On `status: \\"playing\\"`, give an intro, then stay silent.\\n";\n',
            ),
            "stage-direction phrase `then stay silent`",
        ),
        (
            "voice_prompt_stage_direction_leak_grok",
            check_no_voice_prompt_stage_direction_leak,
            lambda r: _write_file(
                r / "crates/quack-agent/src/voice_xai_grok.rs",
                'pub fn build_grok_voice_instructions(base: &str) -> String {\n'
                '    format!("Give an intro then stop immediately. {base}")\n'
                '}\n',
            ),
            "stage-direction phrase `stop immediately`",
        ),
        (
            "visual_provenance_raw_generated_string_forbidden",
            check_visual_provenance_allowlist_sync,
            lambda r: (
                _write_file(
                    r / "crates/quack-agent/src/policy.rs",
                    'pub fn is_trusted_non_personal_visual_provenance(p: Option<&str>) -> bool {\n'
                    '    let low = p.unwrap_or("").to_lowercase();\n'
                    '    if GeneratedVisualSource::ALL.iter().any(|s| low.starts_with(s.provenance_tag())) { return true; }\n'
                    '    ["wikimedia"].iter().any(|prefix| low.starts_with(&format!("{prefix}-")))\n'
                    '}\n',
                ),
                _write_file(
                    r / "crates/quack-agent/src/cloud_media/xai.rs",
                    'struct A { provenance: String }\nfn f() -> A { A { provenance: format!("xai-images:v2") } }\n',
                ),
            ),
            "must use `crate::policy::GeneratedVisualSource::*::format_provenance(...)`",
        ),
        (
            "visual_provenance_missing_typed_all_check",
            check_visual_provenance_allowlist_sync,
            lambda r: _write_file(
                r / "crates/quack-agent/src/policy.rs",
                'pub fn is_trusted_non_personal_visual_provenance(p: Option<&str>) -> bool {\n'
                '    let low = p.unwrap_or("").to_lowercase();\n'
                '    ["gemini"].iter().any(|prefix| low.starts_with(&format!("{prefix}-")))\n'
                '}\n',
            ),
            "must trust `GeneratedVisualSource::ALL`",
        ),
        (
            "safe_web_image_search_bans_google_cse",
            check_safe_web_image_search_contract,
            lambda r: _write_file(
                r / "crates/quack-agent/src/cloud_media/web_photo.rs",
                'const U: &str = "https://customsearch.googleapis.com/customsearch/v1";\n'
                'fn q() { let _ = [("mature", "false"), ("safesearch", "strict")]; let _ = Policy::none(); }\n',
            ),
            "forbidden Google Custom Search JSON API",
        ),
        (
            "safe_web_image_search_requires_mature_false",
            check_safe_web_image_search_contract,
            lambda r: _write_file(
                r / "crates/quack-agent/src/cloud_media/web_photo.rs",
                'fn q() { let _ = [("safesearch", "strict")]; let _ = Policy::none(); }\n',
            ),
            'hardcode `("mature", "false")`',
        ),
        (
            "safe_web_image_search_requires_safesearch_strict",
            check_safe_web_image_search_contract,
            lambda r: _write_file(
                r / "crates/quack-agent/src/cloud_media/web_photo.rs",
                'fn q() { let _ = [("mature", "false")]; let _ = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()); }\n',
            ),
            'hardcode `("safesearch", "strict")`',
        ),
        (
            "safe_web_image_search_requires_every_client_no_redirect",
            check_safe_web_image_search_contract,
            lambda r: _write_file(
                r / "crates/quack-agent/src/cloud_media/web_photo.rs",
                'fn q() {\n'
                '    let _ = [("mature", "false"), ("safesearch", "strict")];\n'
                '    let _ = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());\n'
                '    let _ = reqwest::Client::builder().build();\n'
                '}\n',
            ),
            "every `reqwest::Client::builder()` in web_photo.rs",
        ),
        (
            "safe_web_image_search_excludes_transient_from_sound_packs",
            check_safe_web_image_search_contract,
            lambda r: _write_file(
                r / "crates/quack-agent/src/cloud_media/visual_chain.rs",
                'fn g() { if tier == WebPhotoTier::Tier2GeneralWeb { if routes.critics.is_empty() { return; } } }\n',
            ),
            "exclude transient Canvas-only web photo providers",
        ),
        (
            "safe_web_image_search_forbids_brave_remix_provenance",
            check_safe_web_image_search_contract,
            lambda r: _write_file(
                r / "crates/quack-agent/src/policy.rs",
                'pub fn is_trusted_non_personal_visual_provenance(p: Option<&str>) -> bool {\n'
                '    ["brave-web"].iter().any(|x| p == Some(*x))\n'
                '}\n',
            ),
            "must NEVER be added to `is_trusted_non_personal_visual_provenance`",
        ),
        (
            "build_vm_thrash_release_canary_cgu_16",
            check_build_vm_thrash_guards,
            lambda r: _write_file(
                r / "Cargo.toml",
                "[profile.release-canary]\ninherits = \"release\"\nlto = \"off\"\ncodegen-units = 16\n",
            ),
            "codegen-units = 16 exceeds 4",
        ),
        (
            "build_vm_thrash_sim_profile_default_canary",
            check_build_vm_thrash_guards,
            lambda r: _write_file(
                r / "tools/quack-sim.sh",
                "SIM_PROFILE=${QUACK_SIM_PROFILE:-release-canary}\n",
            ),
            "SIM_PROFILE must default to `release`",
        ),
        (
            "build_vm_thrash_cargo_unconditional_ui_nuke",
            check_build_vm_thrash_guards,
            lambda r: _write_file(
                r / "tools/quack-cargo.sh",
                'rm -rf "/target/${_prof}/build/${_pkg}-"*\n',
            ),
            "quack_prepare_target_cache",
        ),
        (
            "eval_harnesses_selftest_catches_broken_quack_cargo",
            check_eval_harnesses_selftest,
            lambda r: _write_file(
                r / "tools/quack-cargo.sh",
                "#!/usr/bin/env bash\nexit 1\n",
            ),
            "tools/quack-cargo.sh --self-test failed",
        ),
        (
            "eval_harnesses_selftest_catches_broken_promotion_eval",
            check_eval_harnesses_selftest,
            lambda r: _write_file(
                r / "tools/quack-promotion-eval.py",
                "import sys\nsys.exit(1)\n",
            ),
            "tools/quack-promotion-eval.py --self-test failed",
        ),
        (
            "release_gate_honesty_missing_lab_standin",
            check_release_gate_honesty,
            lambda r: _write_file(
                r / "eval/baseline.json",
                json.dumps({"release_checks": ["lab-eval-selftest", "voice-promotion"]}),
            ),
            "release_checks must include 'lab-standin'",
        ),
        (
            "release_gate_honesty_greenwashed_unmet_done",
            check_release_gate_honesty,
            lambda r: _write_file(
                r / "tools/quack-promotion-eval.py",
                'def promotion_verdict_status(*, earned_tier, done_met, unmeasured_models, problems=(), missing=False):\n'
                '    _ = "canary-degraded"\n'
                '    return "pass"\n',
            ),
            "unmet DONE targets must never return 'pass'",
        ),
        (
            "release_gate_honesty_greenwashed_unmeasured_models",
            check_release_gate_honesty,
            lambda r: _write_file(
                r / "tools/quack-promotion-eval.py",
                'def promotion_verdict_status(*, earned_tier, done_met, unmeasured_models, problems=(), missing=False):\n'
                '    if not done_met:\n'
                '        return "canary-degraded"\n'
                '    return "pass"\n',
            ),
            "non-empty unmeasured_models must never return 'pass'",
        ),
        (
            "release_gate_honesty_missing_receipt_guard",
            check_release_gate_honesty,
            lambda r: _write_file(
                r / "tools/quack-eval.py",
                'def write_eval_receipt():\n    return "pass"\n',
            ),
            "write_eval_receipt must reject 'pass'",
        ),
    ]:
        with tempfile.TemporaryDirectory(prefix=f"inv-neg-{name}-") as td:
            root = pathlib.Path(td)
            setup(root)
            errs = fn(root)
            joined = "\n".join(errs)
            if not errs or expected_substr not in joined:
                print(
                    f"self-test FAIL: {name} expected {expected_substr!r}, got {errs!r}",
                    file=sys.stderr,
                )
                failed += 1
    for name, fn, setup in positive_cases:
        with tempfile.TemporaryDirectory(prefix=f"inv-pos-{name}-") as td:
            root = pathlib.Path(td)
            setup(root)
            errs = fn(root)
            if errs:
                print(
                    f"self-test FAIL: positive control {name} unexpectedly failed: {errs!r}",
                    file=sys.stderr,
                )
                failed += 1
    if failed:
        return 1
    print(
        f"check-invariants self-test: ok ({len(cases)+3}/{len(cases)+3} negative controls caught, "
        f"{len(positive_cases)+2}/{len(positive_cases)+2} positive controls accepted)"
    )
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=pathlib.Path, default=pathlib.Path(__file__).resolve().parent.parent)
    parser.add_argument("--json", action="store_true", help="Emit JSON scorecard")
    parser.add_argument("--self-test", action="store_true", help="Run negative-control falsification suite")
    parser.add_argument("--scope", action="append", default=[], help="Comma-separated/repeatable check IDs")
    args = parser.parse_args(argv)

    if args.self_test:
        return run_self_test()

    scopes: set[str] | None = None
    if args.scope:
        requested = [tok.strip() for raw in args.scope for tok in raw.split(",") if tok.strip()]
        if not requested:
            parser.error("--scope requires at least one non-empty check ID")
        available = {name for name, _ in CHECKS}
        unknown = sorted(set(requested) - available)
        if unknown:
            parser.error(f"unknown --scope check ID(s): {', '.join(unknown)}")
        scopes = set(requested)

    t0 = time.perf_counter()
    results = run_all(args.root.resolve(), scopes=scopes)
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
