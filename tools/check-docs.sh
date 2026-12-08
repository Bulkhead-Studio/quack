#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera
# SPDX-FileCopyrightText: 2026 Guy Dahan
set -euo pipefail

cd "$(dirname "$0")/.."

python3 - <<'PY'
from __future__ import annotations

import os
import pathlib
import re
import subprocess
import sys

ROOT = pathlib.Path(".").resolve()
REQUIRED_ROOT_DOCS = (
    "AGENTS.md",
    "CLAUDE.md",
    "DECISIONS.md",
    "README.md",
    "SECURITY.md",
)
FORBIDDEN_ROOT_TASK_DOCS = (
    "FOLLOWUPS.md",
    "TODO.md",
)

errors: list[str] = []

docs_dir = ROOT / "docs"
if docs_dir.exists():
    errors.append("forbidden directory exists: docs/ (keep rules in code/tests or minimal root docs)")

for name in FORBIDDEN_ROOT_TASK_DOCS:
    if (ROOT / name).exists():
        errors.append(f"forbidden root task list exists: {name} (track roadmap/followups in GitHub Issues)")

for name in REQUIRED_ROOT_DOCS:
    if not (ROOT / name).is_file():
        errors.append(f"missing required root doc: {name}")

claude_path = ROOT / "CLAUDE.md"
if claude_path.is_file() and claude_path.read_text(encoding="utf-8").strip() != "@AGENTS.md":
    errors.append("CLAUDE.md must be a single '@AGENTS.md' pointer")

agents_path = ROOT / "AGENTS.md"
agents_lines = 0
if agents_path.is_file():
    agents_lines = len(agents_path.read_text(encoding="utf-8").splitlines())
    if agents_lines > 40:
        errors.append(f"AGENTS.md exceeds line budget: {agents_lines} > 40 lines")

skills_dir = ROOT / ".agents" / "skills"
skill_files = sorted(skills_dir.glob("*/SKILL.md")) if skills_dir.is_dir() else []

for skill_path in skill_files:
    rel = skill_path.relative_to(ROOT)
    text = skill_path.read_text(encoding="utf-8")
    lines = text.splitlines()
    if not lines or lines[0].strip() != "---":
        errors.append(f"{rel}: missing YAML frontmatter opening '---'")
        continue
    end_idx = None
    for idx in range(1, len(lines)):
        if lines[idx].strip() == "---":
            end_idx = idx
            break
    if end_idx is None:
        errors.append(f"{rel}: unclosed YAML frontmatter '---'")
        continue
    fm = "\n".join(lines[1:end_idx])
    if not re.search(r"^name:\s*\S+", fm, re.MULTILINE):
        errors.append(f"{rel}: YAML frontmatter missing 'name:'")
    if not re.search(r"^description:\s*\S+", fm, re.MULTILINE):
        errors.append(f"{rel}: YAML frontmatter missing 'description:'")

listed_md = subprocess.check_output(
    ["git", "ls-files", "-coz", "--exclude-standard", "--", "*.md"],
    cwd=ROOT,
)
md_files = sorted(
    (ROOT / os.fsdecode(raw))
    for raw in listed_md.split(b"\0")
    if raw
    and "third_party" not in pathlib.Path(os.fsdecode(raw)).parts
    and "out" not in pathlib.Path(os.fsdecode(raw)).parts
    and (ROOT / os.fsdecode(raw)).is_file()
)
broken_links = 0
fenced_re = re.compile(r"```.*?```|~~~.*?~~~", re.DOTALL)
inline_code_re = re.compile(r"`[^`\n]+`")
link_re = re.compile(r"(?<!!)\[[^\]]*\]\(([^)]+)\)")

for md_path in md_files:
    rel = md_path.relative_to(ROOT)
    raw = md_path.read_text(encoding="utf-8")
    stripped = fenced_re.sub("", raw)
    stripped = inline_code_re.sub("", stripped)
    for match in link_re.finditer(stripped):
        target = match.group(1).strip()
        if not target:
            continue
        if target.startswith("<") and target.endswith(">"):
            target = target[1:-1].strip()
        else:
            target = target.split()[0]
        if target.startswith(("http://", "https://", "mailto:", "#", "/", "quack://")):
            continue
        target_path = target.split("#", 1)[0]
        if not target_path:
            continue
        resolved = (md_path.parent / target_path).resolve()
        if not resolved.exists():
            errors.append(f"{rel}: broken relative link -> {target}")
            broken_links += 1

if errors:
    for err in errors:
        print(f"check-docs: error: {err}", file=sys.stderr)
    sys.exit(1)

print(
    f"check-docs: ok (AGENTS.md {agents_lines}L <= 40L, {len(md_files)} md files, {len(skill_files)} skills, 0 docs/, {broken_links} broken links)"
)
PY
