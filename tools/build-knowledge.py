#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera
# SPDX-FileCopyrightText: 2026 Guy Dahan

"""Compile Project Quack's live Git truth into deterministic knowledge projections."""

from __future__ import annotations

import argparse
import html
import json
import pathlib
import re
import subprocess
import sys
import tomllib
from typing import Any

CONSTITUTIONAL_DOCS = (
    "README.md",
    "AGENTS.md",
    "DECISIONS.md",
    "SECURITY.md",
)
INSTALL_DOC = "packaging/INSTALL.md"


def run_git(repo_root: pathlib.Path, *args: str) -> str:
    res = subprocess.run(
        ["git", "-C", str(repo_root), *args],
        check=True,
        capture_output=True,
        text=True,
    )
    return res.stdout.strip()


def derive_repo_slug(repo_url: str) -> str:
    cleaned = repo_url.rstrip("/")
    m = re.search(r"[:/]([^/]+/[^/]+?)(?:\.git)?$", cleaned)
    return m.group(1) if m else "Bulkhead-Studio/quack"


def read_text_lf(path: pathlib.Path) -> str:
    return path.read_text(encoding="utf-8").replace("\r\n", "\n")


def unescape_rust_string(raw: str) -> str:
    replacements = {
        '\\"': '"',
        "\\'": "'",
        "\\n": " ",
        "\\r": "",
        "\\t": " ",
        "\\\\": "\\",
    }
    out = raw
    for k, v in replacements.items():
        out = out.replace(k, v)
    return re.sub(r"\s+", " ", out).strip()


def parse_yaml_frontmatter(text: str) -> tuple[dict[str, str], int]:
    """Parse minimal YAML frontmatter from SKILL.md; return (fields, body_start_line_1based)."""
    lines = text.splitlines()
    if not lines or lines[0].strip() != "---":
        return {}, 1
    end_idx = None
    for idx in range(1, len(lines)):
        if lines[idx].strip() == "---":
            end_idx = idx
            break
    if end_idx is None:
        return {}, 1

    fields: dict[str, str] = {}
    fm_lines = lines[1:end_idx]
    i = 0
    while i < len(fm_lines):
        line = fm_lines[i]
        m = re.match(r"^([A-Za-z0-9_-]+):\s*(.*)$", line)
        if not m:
            i += 1
            continue
        key, val = m.group(1), m.group(2).strip()
        if val in (">-", ">", "|-", "|"):
            block: list[str] = []
            i += 1
            while i < len(fm_lines) and (fm_lines[i].startswith((" ", "\t")) or fm_lines[i].strip() == ""):
                if fm_lines[i].strip():
                    block.append(fm_lines[i].strip())
                i += 1
            fields[key] = " ".join(block).strip()
            continue
        if (val.startswith('"') and val.endswith('"')) or (val.startswith("'") and val.endswith("'")):
            val = val[1:-1]
        fields[key] = val
        i += 1

    return fields, end_idx + 2


def strip_md_inline(text: str) -> str:
    text = re.sub(r"`([^`]+)`", r"\1", text)
    text = re.sub(r"\[([^\]]+)\]\([^)]+\)", r"\1", text)
    text = re.sub(r"\*\*([^*]+)\*\*", r"\1", text)
    text = re.sub(r"\*([^*]+)\*", r"\1", text)
    return text.strip()


def extract_doc_title_and_desc(content: str, fallback_title: str) -> tuple[str, str]:
    lines = content.splitlines()
    title = fallback_title
    desc = ""
    in_fence = False
    in_comment = False
    skip_fm = lines[0].strip() == "---" if lines else False
    passed_fm = not skip_fm

    for idx, raw in enumerate(lines):
        s = raw.strip()
        if idx == 0 and skip_fm:
            continue
        if not passed_fm:
            if s == "---":
                passed_fm = True
            continue
        if s.startswith("<!--"):
            if "-->" not in s:
                in_comment = True
            continue
        if in_comment:
            if "-->" in s:
                in_comment = False
            continue
        if s.startswith(("```", "~~~")):
            in_fence = not in_fence
            continue
        if in_fence:
            continue
        if s.startswith("# ") and title == fallback_title:
            title = strip_md_inline(s[2:])
            continue
        if not s or s.startswith(("#", "<", "---", "|", "```")):
            continue
        desc = strip_md_inline(s)
        break

    return title, desc[:240]


def chunk_markdown(rel_path: str, kind: str, content: str, body_start_line: int = 1) -> list[dict[str, Any]]:
    """Split markdown into heading-scoped chunks with exact 1-based line numbers."""
    lines = content.splitlines()
    if not lines:
        return []

    headings: list[tuple[int, str]] = []
    in_fence = False
    fence_char = ""
    fence_len = 0

    for idx in range(body_start_line - 1, len(lines)):
        line = lines[idx]
        stripped = line.lstrip()
        fence_m = re.match(r"^([`~]{3,})", stripped)
        if fence_m:
            marker = fence_m.group(1)
            if not in_fence:
                in_fence = True
                fence_char = marker[0]
                fence_len = len(marker)
                continue
            if marker[0] == fence_char and len(marker) >= fence_len and stripped[len(marker):].strip() == "":
                in_fence = False
                fence_char = ""
                fence_len = 0
                continue
        if in_fence:
            continue

        hm = re.match(r"^(#{1,6})\s+(.+?)\s*$", line)
        if hm:
            headings.append((idx + 1, strip_md_inline(hm.group(2))))

    chunks: list[dict[str, Any]] = []

    def add_chunk(start: int, end: int, heading: str) -> None:
        while end > start and not lines[end - 1].strip():
            end -= 1
        while start < end and not lines[start - 1].strip():
            start += 1
        if start > end:
            return
        text = "\n".join(lines[start - 1 : end])
        if not text.strip():
            return
        chunks.append(
            {
                "id": f"{rel_path}#{start}-{end}",
                "path": rel_path,
                "kind": kind,
                "heading": heading,
                "start_line": start,
                "end_line": end,
                "text": text,
            }
        )

    if not headings:
        add_chunk(body_start_line, len(lines), rel_path)
        return chunks

    first_heading_line = headings[0][0]
    if first_heading_line > body_start_line:
        preamble_lines = [
            ln.strip()
            for ln in lines[body_start_line - 1 : first_heading_line - 1]
            if ln.strip() and not ln.strip().startswith(("<!--", "-->"))
        ]
        if preamble_lines:
            add_chunk(body_start_line, first_heading_line - 1, f"{headings[0][1]} (Overview)")

    for i, (h_line, h_title) in enumerate(headings):
        next_line = headings[i + 1][0] - 1 if i + 1 < len(headings) else len(lines)
        add_chunk(h_line, next_line, h_title)

    return chunks


def extract_crates(repo_root: pathlib.Path) -> list[dict[str, Any]]:
    crates_dir = repo_root / "crates"
    manifests = sorted(crates_dir.glob("*/Cargo.toml"), key=lambda p: p.parent.name)

    raw_entries: list[tuple[str, str, dict[str, Any]]] = []
    dir_to_name: dict[str, str] = {}
    known_names: set[str] = set()

    for manifest in manifests:
        with manifest.open("rb") as f:
            data = tomllib.load(f)
        pkg = data.get("package", {})
        dir_name = manifest.parent.name
        crate_name = pkg.get("name", dir_name)
        dir_to_name[dir_name] = crate_name
        known_names.add(crate_name)
        raw_entries.append((dir_name, f"crates/{dir_name}", data))

    crates: list[dict[str, Any]] = []
    for dir_name, rel_path, data in raw_entries:
        pkg = data.get("package", {})
        crate_name = pkg.get("name", dir_name)
        description = str(pkg.get("description", "")).strip()

        dep_tables: list[dict[str, Any]] = []
        for sec in ("dependencies", "dev-dependencies", "build-dependencies"):
            if isinstance(data.get(sec), dict):
                dep_tables.append(data[sec])
        for target_cfg in data.get("target", {}).values():
            if isinstance(target_cfg, dict):
                for sec in ("dependencies", "dev-dependencies", "build-dependencies"):
                    if isinstance(target_cfg.get(sec), dict):
                        dep_tables.append(target_cfg[sec])

        internal: set[str] = set()
        for table in dep_tables:
            for dep_key, dep_val in table.items():
                if isinstance(dep_val, dict):
                    dep_pkg = dep_val.get("package", dep_key)
                    dep_path = dep_val.get("path", "")
                    if dep_path:
                        resolved_dir = pathlib.PurePosixPath(dep_path).name
                        if resolved_dir in dir_to_name:
                            internal.add(dir_to_name[resolved_dir])
                            continue
                    if dep_pkg in known_names and dep_pkg != crate_name:
                        internal.add(dep_pkg)
                elif dep_key in known_names and dep_key != crate_name:
                    internal.add(dep_key)

        crates.append(
            {
                "name": crate_name,
                "path": rel_path,
                "description": description,
                "internal_deps": sorted(internal),
            }
        )

    return crates


_CFG_TEST_MOD_RE = re.compile(
    r"^#\[cfg\(test\)\]\s*\n(?:#\[[^\n]*\]\s*\n)*(?:pub(?:\([^)]*\))?\s+)?mod\s+\w+",
    re.MULTILINE,
)


def strip_cfg_test_mod(src: str) -> str:
    """Drop the trailing top-level `#[cfg(test)] mod ...` block without truncating on inline test helpers."""
    return _CFG_TEST_MOD_RE.split(src, maxsplit=1)[0]


def extract_voice_facade_tools(repo_root: pathlib.Path) -> list[dict[str, Any]]:
    rel_path = "crates/quack-agent/src/voice_facade.rs"
    src = read_text_lf(repo_root / rel_path)
    head = strip_cfg_test_mod(src)
    pat = re.compile(
        r'ToolDefinition::new\(\s*"([^"]+)"\s*\)\s*\.with_description\(\s*"((?:[^"\\]|\\.)*)"\s*\)',
        re.DOTALL,
    )
    tools: list[dict[str, Any]] = []
    for m in pat.finditer(head):
        line = head[: m.start(1)].count("\n") + 1
        tools.append(
            {
                "name": unescape_rust_string(m.group(1)),
                "description": unescape_rust_string(m.group(2)),
                "path": rel_path,
                "line": line,
            }
        )
    return tools


def extract_canonical_tools(repo_root: pathlib.Path) -> list[dict[str, Any]]:
    tools_dir = repo_root / "crates" / "quack-agent" / "src" / "tools"
    candidates: list[pathlib.Path] = []
    if tools_dir.is_dir():
        candidates.extend(
            p for p in sorted(tools_dir.rglob("*.rs")) if "tests" not in p.relative_to(tools_dir).parts
        )
    elif (repo_root / "crates" / "quack-agent" / "src" / "tools.rs").is_file():
        candidates.append(repo_root / "crates" / "quack-agent" / "src" / "tools.rs")
    pat = re.compile(
        r'FunctionTool::new\(\s*"([^"]+)"\s*,\s*"((?:[^"\\]|\\.)*)"',
        re.DOTALL,
    )
    tools: list[dict[str, Any]] = []
    for path in candidates:
        rel_path = path.relative_to(repo_root).as_posix()
        src = read_text_lf(path)
        head = strip_cfg_test_mod(src)
        for m in pat.finditer(head):
            line = head[: m.start(1)].count("\n") + 1
            tools.append(
                {
                    "name": unescape_rust_string(m.group(1)),
                    "description": unescape_rust_string(m.group(2)),
                    "path": rel_path,
                    "line": line,
                }
            )
    return tools


def extract_boards(repo_root: pathlib.Path) -> list[dict[str, Any]]:
    boards: list[dict[str, Any]] = []
    for env_path in sorted((repo_root / "os" / "boards").glob("*/board.env"), key=lambda p: p.parent.name):
        rel_path = env_path.relative_to(repo_root).as_posix()
        env: dict[str, str] = {}
        for line in read_text_lf(env_path).splitlines():
            s = line.strip()
            if not s or s.startswith("#") or "=" not in s:
                continue
            k, v = s.split("=", 1)
            v = v.strip()
            if len(v) >= 2 and ((v[0] == '"' and v[-1] == '"') or (v[0] == "'" and v[-1] == "'")):
                v = v[1:-1]
            env[k.strip()] = v
        boards.append(
            {
                "name": env.get("BOARD_NAME", env_path.parent.name),
                "path": rel_path,
                "env": env,
            }
        )
    return boards


def extract_migrations(repo_root: pathlib.Path) -> list[str]:
    mig_dir = repo_root / "os" / "migrations"
    if not mig_dir.is_dir():
        return []
    return sorted(p.name for p in mig_dir.glob("*.sh") if p.is_file())


def build_code_extracted_chunks(
    repo_root: pathlib.Path,
    crates: list[dict[str, Any]],
    voice_tools: list[dict[str, Any]],
    canonical_tools: list[dict[str, Any]],
    boards: list[dict[str, Any]],
    migrations: list[str],
) -> list[dict[str, Any]]:
    chunks: list[dict[str, Any]] = []

    cargo_lines = len(read_text_lf(repo_root / "Cargo.toml").splitlines())
    crate_summary_lines = [
        f"- {c['name']} ({c['path']}): {c['description']}"
        + (f" [deps: {', '.join(c['internal_deps'])}]" if c["internal_deps"] else "")
        for c in crates
    ]
    chunks.append(
        {
            "id": f"Cargo.toml#1-{cargo_lines}",
            "path": "Cargo.toml",
            "kind": "code-extracted",
            "heading": f"Workspace Crates ({len(crates)})",
            "start_line": 1,
            "end_line": cargo_lines,
            "text": "\n".join(crate_summary_lines),
        }
    )

    for c in crates:
        m_path = f"{c['path']}/Cargo.toml"
        m_lines = len(read_text_lf(repo_root / m_path).splitlines())
        deps_txt = ", ".join(c["internal_deps"]) if c["internal_deps"] else "none"
        chunks.append(
            {
                "id": f"{m_path}#1-{m_lines}",
                "path": m_path,
                "kind": "code-extracted",
                "heading": f"Crate {c['name']}",
                "start_line": 1,
                "end_line": m_lines,
                "text": f"{c['name']} ({c['path']}): {c['description']}\nInternal workspace dependencies: {deps_txt}",
            }
        )

    if voice_tools:
        vf_start = min(t["line"] for t in voice_tools)
        vf_end = max(t["line"] for t in voice_tools)
        vf_lines = [f"- {t['name']} (L{t['line']}): {t['description']}" for t in voice_tools]
        chunks.append(
            {
                "id": f"crates/quack-agent/src/voice_facade.rs#{vf_start}-{vf_end}",
                "path": "crates/quack-agent/src/voice_facade.rs",
                "kind": "code-extracted",
                "heading": f"VoiceFacade Tools ({len(voice_tools)})",
                "start_line": vf_start,
                "end_line": vf_end,
                "text": "\n".join(vf_lines),
            }
        )

    if canonical_tools:
        grouped: dict[str, list[dict[str, Any]]] = {}
        for t in canonical_tools:
            domain = t["name"].split(".", 1)[0]
            grouped.setdefault(domain, []).append(t)

        index_path = (
            "crates/quack-agent/src/tools/mod.rs"
            if (repo_root / "crates/quack-agent/src/tools/mod.rs").is_file()
            else "crates/quack-agent/src/tools.rs"
        )
        index_lines = len(read_text_lf(repo_root / index_path).splitlines())
        chunks.append(
            {
                "id": f"{index_path}#1-{index_lines}",
                "path": index_path,
                "kind": "code-extracted",
                "heading": f"Canonical QuackRuntime Tools Index ({len(canonical_tools)})",
                "start_line": 1,
                "end_line": index_lines,
                "text": ", ".join(t["name"] for t in canonical_tools),
            }
        )

        for domain, items in grouped.items():
            d_path = items[0]["path"]
            same_file_lines = [t["line"] for t in items if t["path"] == d_path]
            d_start = min(same_file_lines)
            d_end = max(same_file_lines)
            lines = [f"- {t['name']} (L{t['line']}): {t['description']}" for t in items]
            chunks.append(
                {
                    "id": f"{d_path}#{d_start}-{d_end}",
                    "path": d_path,
                    "kind": "code-extracted",
                    "heading": f"Canonical Tools: {domain}.* ({len(items)})",
                    "start_line": d_start,
                    "end_line": d_end,
                    "text": "\n".join(lines),
                }
            )

    for b in boards:
        b_lines = len(read_text_lf(repo_root / b["path"]).splitlines())
        env_txt = "\n".join(f"{k}={v}" for k, v in b["env"].items())
        chunks.append(
            {
                "id": f"{b['path']}#1-{b_lines}",
                "path": b["path"],
                "kind": "code-extracted",
                "heading": f"Board Profile: {b['name']}",
                "start_line": 1,
                "end_line": b_lines,
                "text": f"Board {b['name']} ({b['path']}):\n{env_txt}",
            }
        )

    if migrations and (repo_root / "os" / "common" / "bin" / "quack-os-migrate").is_file():
        mig_path = "os/common/bin/quack-os-migrate"
        mig_lines = min(30, len(read_text_lf(repo_root / mig_path).splitlines()))
        chunks.append(
            {
                "id": f"{mig_path}#1-{mig_lines}",
                "path": mig_path,
                "kind": "code-extracted",
                "heading": f"QuackOS Convergent Migrations ({len(migrations)})",
                "start_line": 1,
                "end_line": mig_lines,
                "text": "Convergent OS migrations in os/migrations/: " + ", ".join(migrations),
            }
        )

    cam_rel = "crates/quack-agent/src/cameras_providers.rs"
    cam_file = repo_root / cam_rel
    if cam_file.is_file():
        cam_lines = read_text_lf(cam_file).splitlines()
        marker_idx = next(
            (i for i, ln in enumerate(cam_lines) if "HttpPluginProvider" in ln and "Camera Plugin Protocol v1" in ln),
            None,
        )
        if marker_idx is not None:
            start_ln = marker_idx + 1
            end_ln = min(len(cam_lines), start_ln + 290)
            snippets = [
                "Quack Camera Plugin Protocol v1 (`HttpPluginProvider`, vendor-neutral HTTP+JSON):",
                "- Discovery: `GET v1/cameras` -> `{ cameras: [{ id, name, room, aliases, main_url, sub_url, snapshot_url, has_main_stream, has_sub_stream, has_snapshot, rtsp_transport, has_audio, always_on }] }`",
                "- Stream resolution: `POST v1/cameras/{external_id}/stream` `{ quality }` -> `{ transport, url, rtsp_transport, expires_in_seconds }` (`rtsp`, `rtsps`, `hls`, `http`, `https`)",
                "- Snapshots: `GET v1/cameras/{external_id}/snapshot` (SSRF-validated http/https target, rejects `${VAR}` literals and path traversal in `external_id`)",
            ]
            chunks.append(
                {
                    "id": f"{cam_rel}#{start_ln}-{end_ln}",
                    "path": cam_rel,
                    "kind": "code-extracted",
                    "heading": "Quack Camera Plugin Protocol v1 (HttpPluginProvider)",
                    "start_line": start_ln,
                    "end_line": end_ln,
                    "text": "\n".join(snippets),
                }
            )

    return chunks


def crate_column(name: str) -> int:
    if name == "quack" or name.startswith("quack-"):
        return 0
    if name.startswith("webview-"):
        return 2
    return 1


def mermaid_id(name: str) -> str:
    return re.sub(r"[^A-Za-z0-9_]", "_", name)


def generate_architecture_mermaid(crates: list[dict[str, Any]]) -> str:
    groups: dict[int, list[dict[str, Any]]] = {0: [], 1: [], 2: []}
    for c in crates:
        groups[crate_column(c["name"])].append(c)

    group_meta = (
        (0, "core_body", "Core Body & Agent"),
        (1, "subsystems", "Hardware, Audio, Media & UI"),
        (2, "helpers", "WPE WebView & UI Helpers"),
    )

    lines = ["flowchart LR"]
    for col, sg_id, sg_title in group_meta:
        lines.append(f'    subgraph {sg_id}["{sg_title}"]')
        lines.append("        direction TB")
        for c in groups[col]:
            nid = mermaid_id(c["name"])
            lines.append(f'        {nid}["{c["name"]}"]')
        lines.append("    end")

    for c in crates:
        src = mermaid_id(c["name"])
        for dep in c["internal_deps"]:
            dst = mermaid_id(dep)
            lines.append(f"    {src} --> {dst}")

    return "\n".join(lines) + "\n"


def truncate_text(text: str, max_chars: int) -> str:
    clean = re.sub(r"\s+", " ", text).strip()
    if len(clean) <= max_chars:
        return clean
    cut = clean[: max_chars - 1].rsplit(" ", 1)[0]
    return (cut if cut else clean[: max_chars - 1]) + "…"


def generate_crates_svg(
    crates: list[dict[str, Any]],
    brand_tokens: dict[str, Any],
    version: str,
    short_sha: str,
) -> str:
    colors = brand_tokens["colors"]
    obsidian = colors["obsidian"]
    surface = colors["surface"]
    hairline = colors["hairline"]
    ivory = colors["ivory"]
    muted = colors["muted"]
    dim = colors["dim"]
    layer_colors = {
        0: colors["cool"],
        1: colors["ok"],
        2: colors["gold"],
    }
    layer_titles = {
        0: "Orchestration & Agent",
        1: "Subsystems & Drivers",
        2: "Protocols & Helpers",
    }

    cols: dict[int, list[dict[str, Any]]] = {0: [], 1: [], 2: []}
    for c in crates:
        cols[crate_column(c["name"])].append(c)

    order_hint = {
        0: ["quack", "quack-agent", "quack-init", "quack-fw-loader", "quack-boot-splash"],
        1: ["quack-ui", "audio", "wakeword", "locale", "character"],
    }
    for col_idx, items in cols.items():
        hints = {name: i for i, name in enumerate(order_hint.get(col_idx, []))}
        items.sort(key=lambda c: (hints.get(c["name"], 999), c["name"]))

    card_w = 280
    card_h = 68
    v_gap = 18
    col_x = {0: 48, 1: 440, 2: 832}
    top_y = 148
    max_rows = max((len(v) for v in cols.values()), default=1)
    svg_w = 1160
    svg_h = top_y + max_rows * card_h + max(0, max_rows - 1) * v_gap + 56

    pos: dict[str, tuple[int, int, int]] = {}
    for col_idx, items in cols.items():
        for row_idx, c in enumerate(items):
            x = col_x[col_idx]
            y = top_y + row_idx * (card_h + v_gap)
            pos[c["name"]] = (col_idx, x, y)

    edge_count = sum(len(c["internal_deps"]) for c in crates)
    mark_path = brand_tokens["mark"]["path_d"]
    font_sans = html.escape(brand_tokens["typography"]["sans"])

    parts: list[str] = [
        f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {svg_w} {svg_h}" width="{svg_w}" height="{svg_h}" role="img" aria-label="Project Quack Workspace Crate Graph">',
        "<defs>",
        '  <marker id="arrow-cool" viewBox="0 0 10 10" refX="8" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse">',
        f'    <path d="M 1 1 L 9 5 L 1 9 z" fill="{layer_colors[0]}" opacity="0.8"/>',
        "  </marker>",
        '  <marker id="arrow-ok" viewBox="0 0 10 10" refX="8" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse">',
        f'    <path d="M 1 1 L 9 5 L 1 9 z" fill="{layer_colors[1]}" opacity="0.8"/>',
        "  </marker>",
        '  <marker id="arrow-gold" viewBox="0 0 10 10" refX="8" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse">',
        f'    <path d="M 1 1 L 9 5 L 1 9 z" fill="{layer_colors[2]}" opacity="0.8"/>',
        "  </marker>",
        "</defs>",
        f'<rect width="{svg_w}" height="{svg_h}" fill="{obsidian}"/>',
        f'<g transform="translate(48, 28) scale(0.145)"><path d="{mark_path}" fill="{ivory}"/></g>',
        f'<text x="98" y="45" fill="{ivory}" font-family="{font_sans},system-ui,sans-serif" font-size="20" font-weight="600" letter-spacing="-0.02em">Workspace Crate Architecture</text>',
        f'<text x="98" y="68" fill="{muted}" font-family="{font_sans},system-ui,sans-serif" font-size="13">Project Quack v{html.escape(version)} · {html.escape(short_sha)} · {len(crates)} crates · {edge_count} internal dependency edges</text>',
    ]

    legend_x = 670
    for col_idx in (0, 1, 2):
        lx = legend_x + col_idx * 155
        col_hex = layer_colors[col_idx]
        parts.append(f'<circle cx="{lx}" cy="44" r="4.5" fill="{col_hex}"/>')
        parts.append(
            f'<text x="{lx + 11}" y="48" fill="{muted}" font-family="{font_sans},system-ui,sans-serif" font-size="12">{html.escape(layer_titles[col_idx])}</text>'
        )

    parts.append(f'<line x1="48" y1="92" x2="{svg_w - 48}" y2="92" stroke="{hairline}" stroke-width="1"/>')

    for col_idx in (0, 1, 2):
        hx = col_x[col_idx]
        parts.append(
            f'<text x="{hx}" y="128" fill="{layer_colors[col_idx]}" font-family="{font_sans},system-ui,sans-serif" font-size="11" font-weight="600" letter-spacing="0.08em">{html.escape(layer_titles[col_idx].upper())}</text>'
        )

    marker_by_col = {0: "url(#arrow-cool)", 1: "url(#arrow-ok)", 2: "url(#arrow-gold)"}
    parts.append('<g fill="none" stroke-width="1.5" stroke-linecap="round">')
    skip_lane_idx = 0
    same_lane_idx = {0: 0, 1: 0, 2: 0}

    for c in crates:
        src_name = c["name"]
        sc, sx, sy = pos[src_name]
        stroke = layer_colors[sc]
        marker = marker_by_col[sc]
        scy = sy + card_h / 2

        for dep_idx, dep_name in enumerate(c["internal_deps"]):
            if dep_name not in pos:
                continue
            dc, dx, dy = pos[dep_name]
            dcy = dy + card_h / 2

            if sc == dc:
                lane = same_lane_idx[sc]
                same_lane_idx[sc] += 1
                if sc == 0:
                    x_exit = sx
                    x_bend = sx - 18 - lane * 8
                    y1 = sy + 22 + (dep_idx % 3) * 10
                    y2 = dy + 22 + (dep_idx % 3) * 10
                    d = f"M {x_exit} {y1} C {x_bend} {y1}, {x_bend} {y2}, {x_exit - 2} {y2}"
                else:
                    x_exit = sx + card_w
                    x_bend = x_exit + 18 + lane * 8
                    y1 = sy + 22 + (dep_idx % 3) * 10
                    y2 = dy + 22 + (dep_idx % 3) * 10
                    d = f"M {x_exit} {y1} C {x_bend} {y1}, {x_bend} {y2}, {x_exit + 2} {y2}"
            elif sc + 1 < dc:
                lane_y = top_y - 20 - skip_lane_idx * 10
                skip_lane_idx += 1
                x1 = sx + card_w
                y1 = sy + 14
                x2 = dx
                y2 = dy + 14
                d = f"M {x1} {y1} C {x1 + 90} {lane_y}, {x2 - 90} {lane_y}, {x2 - 2} {y2}"
            elif sc < dc:
                x1 = sx + card_w
                x2 = dx
                y1 = scy + ((dep_idx % 5) - 2) * 4
                y2 = dcy
                ctrl = (x2 - x1) * 0.52
                d = f"M {x1} {y1} C {x1 + ctrl:.1f} {y1}, {x2 - ctrl:.1f} {y2}, {x2 - 2} {y2}"
            else:
                x1 = sx
                x2 = dx + card_w
                ctrl = (x1 - x2) * 0.52
                d = f"M {x1} {scy} C {x1 - ctrl:.1f} {scy}, {x2 + ctrl:.1f} {dcy}, {x2 + 2} {dcy}"

            parts.append(f'  <path d="{d}" stroke="{stroke}" stroke-opacity="0.58" marker-end="{marker}"/>')
    parts.append("</g>")

    for c in crates:
        name = c["name"]
        col_idx, x, y = pos[name]
        accent = layer_colors[col_idx]
        desc = truncate_text(c["description"] or c["path"], 42)
        dep_n = len(c["internal_deps"])
        deps_badge = (f"{dep_n} dep" if dep_n == 1 else f"{dep_n} deps") if dep_n else "leaf"
        parts.extend(
            [
                f'<g>',
                f'  <rect x="{x}" y="{y}" width="{card_w}" height="{card_h}" rx="12" fill="{surface}" stroke="{hairline}" stroke-width="1"/>',
                f'  <rect x="{x}" y="{y + 14}" width="3" height="{card_h - 28}" rx="1.5" fill="{accent}"/>',
                f'  <text x="{x + 14}" y="{y + 25}" fill="{ivory}" font-family="{font_sans},system-ui,sans-serif" font-size="13.5" font-weight="600">{html.escape(name)}</text>',
                f'  <text x="{x + card_w - 14}" y="{y + 24}" text-anchor="end" fill="{dim}" font-family="ui-monospace,SFMono-Regular,Menlo,monospace" font-size="10.5">{html.escape(deps_badge)}</text>',
                f'  <text x="{x + 14}" y="{y + 47}" fill="{muted}" font-family="{font_sans},system-ui,sans-serif" font-size="11.2">{html.escape(desc)}</text>',
                f'</g>',
            ]
        )

    parts.append("</svg>")
    return "\n".join(parts) + "\n"


def generate_llms_txt(
    knowledge: dict[str, Any],
) -> str:
    repo_url = knowledge["repo_url"]
    sha = knowledge["commit_sha"]
    short_sha = knowledge["short_sha"]
    version = knowledge["version"]
    brand_info = knowledge["brand"]["brand"]
    tagline = brand_info.get("tagline", "Open-source family voice hub.")
    ethos = brand_info.get("ethos", "Invisible until it matters, and unmistakable when it does.")

    lines = [
        f"# {knowledge['project']}",
        "",
        f"> {tagline} {ethos}",
        "",
        f"- **Version:** `{version}`",
        f"- **Commit SHA:** `{sha}` (`{short_sha}`)",
        f"- **Repository:** {repo_url}",
        "",
        "## Constitutional Docs",
        "",
    ]

    for doc in knowledge["documents"]:
        if doc["kind"] in ("constitutional", "install"):
            desc = doc["description"] or doc["title"]
            lines.append(f"- [{doc['title']}]({repo_url}/blob/{sha}/{doc['path']}): {desc}")

    if knowledge["skills"]:
        lines.extend(["", "## Executable Skills (`npx skills add Bulkhead-Studio/quack`)", ""])
        for sk in knowledge["skills"]:
            lines.append(
                f"- [{sk['name']}]({repo_url}/blob/{sha}/{sk['path']}) (`{sk['audience']}`): {sk['description']}"
            )

    lines.extend(
        [
            "",
            "## Live Generated Surfaces",
            "",
            "- [llms-full.txt](llms-full.txt): Complete concatenated markdown corpus pinned to git commit SHA",
            "- [knowledge.json](knowledge.json): Structured machine-readable index with exact file:line citations",
            "- [architecture.mmd](architecture.mmd): Live Mermaid flowchart generated from workspace Cargo manifests",
            "- [crates.svg](crates.svg): Quiet Hardware vector diagram of all workspace crates and dependencies",
            "- [skills.json](skills.json): Agent-to-agent skill and MCP discovery manifest",
            "",
            f"## Workspace Crates ({len(knowledge['crates'])})",
            "",
        ]
    )

    for c in knowledge["crates"]:
        deps = f" (deps: {', '.join(c['internal_deps'])})" if c["internal_deps"] else ""
        lines.append(f"- [{c['name']}]({repo_url}/blob/{sha}/{c['path']}/Cargo.toml): {c['description']}{deps}")

    vf_tools = knowledge["voice_facade_tools"]
    canon_tools = knowledge["canonical_tools"]
    lines.extend(
        [
            "",
            f"## VoiceFacade & Canonical Tool Summary",
            "",
            f"- **VoiceFacade (`crates/quack-agent/src/voice_facade.rs`):** {len(vf_tools)} tools (`<= 6,800 B` wire ceiling): "
            + ", ".join(f"`{t['name']}`" for t in vf_tools),
            f"- **Canonical `QuackRuntime` (`crates/quack-agent/src/tools/`):** {len(canon_tools)} governed tools gated by `QuackPolicyPlugin`.",
            "",
            f"## Boards & OS Migrations",
            "",
        ]
    )

    for b in knowledge["boards"]:
        env = b["env"]
        lines.append(
            f"- [{b['name']}]({repo_url}/blob/{sha}/{b['path']}): arch `{env.get('BOARD_ARCH', '?')}`, "
            f"panel `{env.get('PANEL_W', '?')}x{env.get('PANEL_H', '?')}` rot `{env.get('LANDSCAPE_ROT', '0')}`, "
            f"splash `{env.get('SPLASH_FMT', '?')}`, fw_loader `{env.get('FW_LOADER', 'none')}`"
        )
    lines.append(
        f"- **Convergent OS Migrations (`os/migrations/`):** {len(knowledge['migrations'])} scripts ({', '.join(knowledge['migrations'])})"
    )
    lines.append("")
    return "\n".join(lines)


def generate_llms_full_txt(knowledge: dict[str, Any]) -> str:
    sha = knowledge["commit_sha"]
    lines = [
        f"# Project Quack — Full Knowledge Corpus",
        f"",
        f"- Repository: {knowledge['repo_url']}",
        f"- Version: {knowledge['version']}",
        f"- Commit SHA: {sha}",
        "",
        "---",
        "",
    ]

    for doc in knowledge["documents"]:
        lines.append(f"## Document: {doc['path']} ({doc['kind']}, {doc['lines']} lines)")
        lines.append("")
        lines.append(doc["content"].rstrip())
        lines.extend(["", "---", ""])

    lines.append(f"## Workspace Crates ({len(knowledge['crates'])})")
    lines.append("")
    for c in knowledge["crates"]:
        deps = ", ".join(c["internal_deps"]) if c["internal_deps"] else "none"
        lines.append(f"- **{c['name']}** (`{c['path']}`): {c['description']} | internal_deps: {deps}")
    lines.extend(["", "---", ""])

    lines.append(f"## VoiceFacade Tools ({len(knowledge['voice_facade_tools'])})")
    lines.append("")
    for t in knowledge["voice_facade_tools"]:
        lines.append(f"- `{t['name']}` (`{t['path']}#L{t['line']}`): {t['description']}")
    lines.extend(["", "---", ""])

    lines.append(f"## Canonical QuackRuntime Tools ({len(knowledge['canonical_tools'])})")
    lines.append("")
    for t in knowledge["canonical_tools"]:
        lines.append(f"- `{t['name']}` (`{t['path']}#L{t['line']}`): {t['description']}")
    lines.extend(["", "---", ""])

    lines.append(f"## Boards & OS Migrations")
    lines.append("")
    for b in knowledge["boards"]:
        lines.append(f"### Board: {b['name']} (`{b['path']}`)")
        for k, v in b["env"].items():
            lines.append(f"- `{k}={v}`")
        lines.append("")
    lines.append(f"### Migrations ({len(knowledge['migrations'])})")
    for m in knowledge["migrations"]:
        lines.append(f"- `os/migrations/{m}`")
    lines.append("")
    return "\n".join(lines)


def generate_skills_json(knowledge: dict[str, Any]) -> dict[str, Any]:
    return {
        "schema_version": 1,
        "project": knowledge["project"],
        "repo": knowledge["repo"],
        "repo_url": knowledge["repo_url"],
        "version": knowledge["version"],
        "commit_sha": knowledge["commit_sha"],
        "short_sha": knowledge["short_sha"],
        "install_hint": f"npx skills add {knowledge['repo']}",
        "mcp_tools": [
            {
                "name": "quack_docs_overview",
                "description": "Return Project Quack version, commit SHA, crate/tool counts, and constitutional links.",
            },
            {
                "name": "quack_docs_search",
                "description": "Search indexed constitutional docs, skills, crates, tools, and boards with exact file:line citations.",
            },
            {
                "name": "quack_docs_read",
                "description": "Read a specific file or line range from the compiled Git knowledge bundle.",
            },
            {
                "name": "quack_docs_skill",
                "description": "Retrieve full instructions for an installable Quack skill by name.",
            },
            {
                "name": "quack_docs_architecture",
                "description": "Return the live workspace crate graph, Mermaid topology, and dependency edges.",
            },
        ],
        "skills": knowledge["skills"],
    }


def write_deterministic(path: pathlib.Path, content: str) -> int:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8")
    return path.stat().st_size


def compile_knowledge(repo_root: pathlib.Path, out_dir: pathlib.Path, repo_url: str) -> dict[str, Any]:
    repo_url = repo_url.rstrip("/")
    repo_slug = derive_repo_slug(repo_url)
    commit_sha = run_git(repo_root, "rev-parse", "HEAD")
    short_sha = commit_sha[:7]

    with (repo_root / "Cargo.toml").open("rb") as f:
        root_cargo = tomllib.load(f)
    version = str(root_cargo["workspace"]["package"]["version"])

    brand_tokens = json.loads(read_text_lf(repo_root / "brand" / "tokens.json"))
    brand_svg_raw = read_text_lf(repo_root / "brand" / "quack-mark.svg").strip()
    brand_tokens["mark_svg"] = brand_svg_raw

    documents: list[dict[str, Any]] = []
    chunks: list[dict[str, Any]] = []
    skills: list[dict[str, Any]] = []

    for rel_path in (*CONSTITUTIONAL_DOCS, INSTALL_DOC):
        p = repo_root / rel_path
        if not p.is_file():
            continue
        content = read_text_lf(p)
        kind = "install" if rel_path == INSTALL_DOC else "constitutional"
        title, desc = extract_doc_title_and_desc(content, rel_path)
        documents.append(
            {
                "path": rel_path,
                "kind": kind,
                "title": title,
                "name": None,
                "description": desc,
                "lines": len(content.splitlines()),
                "content": content,
            }
        )
        chunks.extend(chunk_markdown(rel_path, kind, content, body_start_line=1))

    skill_paths = sorted((repo_root / ".agents" / "skills").glob("*/SKILL.md"), key=lambda p: p.parent.name)
    for sp in skill_paths:
        rel_path = sp.relative_to(repo_root).as_posix()
        content = read_text_lf(sp)
        fm, body_start = parse_yaml_frontmatter(content)
        skill_name = fm.get("name", sp.parent.name)
        skill_desc = fm.get("description", "")
        audience = fm.get("audience", "contributor")
        title, fallback_desc = extract_doc_title_and_desc(content, skill_name)
        documents.append(
            {
                "path": rel_path,
                "kind": "skill",
                "title": title,
                "name": skill_name,
                "description": skill_desc or fallback_desc,
                "lines": len(content.splitlines()),
                "content": content,
            }
        )
        skills.append(
            {
                "name": skill_name,
                "path": rel_path,
                "description": skill_desc or fallback_desc,
                "audience": audience,
            }
        )
        chunks.extend(chunk_markdown(rel_path, "skill", content, body_start_line=body_start))

    crates = extract_crates(repo_root)
    voice_tools = extract_voice_facade_tools(repo_root)
    canonical_tools = extract_canonical_tools(repo_root)
    boards = extract_boards(repo_root)
    migrations = extract_migrations(repo_root)

    chunks.extend(build_code_extracted_chunks(repo_root, crates, voice_tools, canonical_tools, boards, migrations))
    architecture_mermaid = generate_architecture_mermaid(crates)

    knowledge: dict[str, Any] = {
        "schema_version": 1,
        "project": "Project Quack",
        "repo": repo_slug,
        "repo_url": repo_url,
        "version": version,
        "commit_sha": commit_sha,
        "short_sha": short_sha,
        "generated_from_git": True,
        "brand": brand_tokens,
        "documents": documents,
        "chunks": chunks,
        "crates": crates,
        "voice_facade_tools": voice_tools,
        "canonical_tools": canonical_tools,
        "boards": boards,
        "migrations": migrations,
        "skills": skills,
        "architecture_mermaid": architecture_mermaid,
    }

    crates_svg = generate_crates_svg(crates, brand_tokens, version, short_sha)
    llms_txt = generate_llms_txt(knowledge)
    llms_full_txt = generate_llms_full_txt(knowledge)
    skills_manifest = generate_skills_json(knowledge)

    out_dir.mkdir(parents=True, exist_ok=True)
    artifacts = {
        "knowledge.json": json.dumps(knowledge, indent=2, ensure_ascii=False) + "\n",
        "llms.txt": llms_txt,
        "llms-full.txt": llms_full_txt,
        "architecture.mmd": architecture_mermaid,
        "crates.svg": crates_svg,
        "skills.json": json.dumps(skills_manifest, indent=2, ensure_ascii=False) + "\n",
    }

    files_written: list[dict[str, Any]] = []
    for fname, body in artifacts.items():
        size = write_deterministic(out_dir / fname, body)
        files_written.append({"file": fname, "bytes": size})

    return {
        "commit_sha": commit_sha,
        "short_sha": short_sha,
        "version": version,
        "out_dir": str(out_dir),
        "files_written": files_written,
        "counts": {
            "documents": len(documents),
            "chunks": len(chunks),
            "crates": len(crates),
            "voice_facade_tools": len(voice_tools),
            "canonical_tools": len(canonical_tools),
            "boards": len(boards),
            "migrations": len(migrations),
            "skills": len(skills),
        },
    }


def main(argv: list[str] | None = None) -> int:
    repo_root = pathlib.Path(__file__).resolve().parent.parent
    parser = argparse.ArgumentParser(description="Compile Project Quack's live Git truth into deterministic knowledge projections.")
    parser.add_argument("--out", default=str(repo_root / "out" / "knowledge"), help="Output directory (default: <repo>/out/knowledge)")
    parser.add_argument("--repo-url", default="https://github.com/Bulkhead-Studio/quack", help="Public repository URL")
    parser.add_argument("--json", action="store_true", help="Emit concise JSON summary")
    args = parser.parse_args(argv)

    summary = compile_knowledge(repo_root, pathlib.Path(args.out).resolve(), args.repo_url)
    if args.json:
        print(json.dumps(summary, indent=2, ensure_ascii=False))
    else:
        c = summary["counts"]
        print(
            f"build-knowledge: ok (v{summary['version']} @ {summary['short_sha']}, "
            f"{len(summary['files_written'])} files -> {summary['out_dir']}; "
            f"docs={c['documents']}, chunks={c['chunks']}, crates={c['crates']}, "
            f"voice_tools={c['voice_facade_tools']}, canonical_tools={c['canonical_tools']}, "
            f"boards={c['boards']}, migrations={c['migrations']}, skills={c['skills']})"
        )
    return 0


if __name__ == "__main__":
    sys.exit(main())
