#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera
# SPDX-FileCopyrightText: 2026 Guy Dahan
set -eu
cd "$(dirname "$0")/.."

exec python3 - <<'PY'
import os
from pathlib import Path
import re
import subprocess
import sys

roots = (
    "crates/quack", "crates/quack-ui", "crates/quack-agent", "crates/quack-init",
    "crates/quack-boot-splash", "crates/quack-fw-loader", "crates/audio",
    "crates/wakeword", "crates/character", "crates/locale", "crates/spike-ui",
    "crates/webview-proto", "web/protocol-test.c", "web/quack-web",
    ".github", "tools", "os",
)
# Native sources, build scripts, CI and OS configuration.
extensions = {
    ".rs", ".toml", ".slint", ".c", ".cc", ".cpp", ".h", ".hpp", ".sh", ".py",
    ".yml", ".yaml", ".conf", ".env", ".config", ".network", ".rules",
}
license_line = re.compile(rb"(?:#|//|/\*|\*) SPDX-License-Identifier: GPL-3\.0-or-later(?: \*/)?")
holder_line = re.compile(rb"(?:#|//|/\*|\*) SPDX-FileCopyrightText: \d{4}(?:-\d{4})?\s+[^\s*].*")
listed = subprocess.check_output(["git", "ls-files", "-coz", "--exclude-standard", "--", *roots])
checked = 0
missing = 0
for name in listed.split(b"\0"):
    path = Path(os.fsdecode(name))
    if {"third_party", "out"}.intersection(path.parts):
        continue
    if path.suffix not in extensions and path.name != "Makefile" and path.parent not in (
        Path("os/common/bin"), Path("os/common/dpkg"),
    ):
        continue
    if not path.is_file():
        continue
    with path.open("rb") as source:
        header = [source.readline().strip() for _ in range(6)]
    checked += 1
    if not all(any(tag.fullmatch(line) for line in header) for tag in (license_line, holder_line)):
        print(f"missing SPDX header: {path}")
        missing += 1
if missing:
    sys.exit(1)
print(f"check-spdx: ok ({checked} files)")
PY
