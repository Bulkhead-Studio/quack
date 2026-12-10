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

# Auto-discover all tracked/new source, build, CI, and OS configuration files via git ls-files.
extensions = {
    ".rs", ".toml", ".slint", ".c", ".cc", ".cpp", ".h", ".hpp", ".sh", ".py",
    ".yml", ".yaml", ".conf", ".env", ".config", ".network", ".rules", ".swift", ".js",
    ".xcconfig",
}
# Post-fork MIT boundary (0% upstream home-companion code, App Store compatible).
mit_prefixes = (
    "crates/quack-agent/",
    "crates/quack-mobile-ffi/",
    "ios/",
)
gpl_license_line = re.compile(rb"(?:#|//|/\*|\*|<!--) SPDX-License-Identifier: GPL-3\.0-or-later(?: \*/| -->)?")
mit_license_line = re.compile(rb"(?:#|//|/\*|\*|<!--) SPDX-License-Identifier: MIT(?: \*/| -->)?")
holder_line = re.compile(rb"(?:#|//|/\*|\*|<!--) SPDX-FileCopyrightText: \d{4}(?:-\d{4})?\s+[^\s*].*")
upstream_holder_line = re.compile(rb"SPDX-FileCopyrightText:.*Andrea Mattera", re.IGNORECASE)

listed = subprocess.check_output(["git", "ls-files", "-coz", "--exclude-standard"])
checked = 0
errors = 0
for name in listed.split(b"\0"):
    if not name:
        continue
    rel_posix = os.fsdecode(name).replace("\\", "/")
    path = Path(rel_posix)
    if {"third_party", "out", ".build"}.intersection(path.parts):
        continue
    if path.suffix not in extensions and path.name != "Makefile" and path.parent not in (
        Path("os/common/bin"), Path("os/common/dpkg"),
    ):
        continue
    if not path.is_file():
        continue
    with path.open("rb") as source:
        header = [source.readline().strip() for _ in range(8)]
    checked += 1
    is_mit_zone = rel_posix.startswith(mit_prefixes)
    has_holder = any(holder_line.fullmatch(line) for line in header)
    if is_mit_zone:
        has_mit = any(mit_license_line.fullmatch(line) for line in header)
        has_gpl = any(gpl_license_line.fullmatch(line) for line in header)
        has_upstream = any(upstream_holder_line.search(line) for line in header)
        if not has_mit or not has_holder:
            print(f"MIT zone missing `SPDX-License-Identifier: MIT` or copyright header: {path}")
            errors += 1
        if has_gpl:
            print(f"MIT zone cannot carry GPL-3.0-or-later header (license firewall): {path}")
            errors += 1
        if has_upstream:
            print(f"MIT zone cannot carry upstream GPL copyright holder (move to GPL crate or clean-room): {path}")
            errors += 1
    else:
        has_gpl = any(gpl_license_line.fullmatch(line) for line in header)
        if not has_gpl or not has_holder:
            print(f"missing GPL-3.0-or-later SPDX header: {path}")
            errors += 1
if errors:
    sys.exit(1)
print(f"check-spdx: ok ({checked} files; MIT firewall enforced on {', '.join(mit_prefixes)})")
PY
