#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
#
# Packages the Project Quack stock Sound Pack library (<pack_id>/pack.toml) into a
# deterministic, plain uncompressed tar archive suitable for a separate immutable
# GitHub Release (`sound-packs-<ver>`), plus an auto-generated `ATTRIBUTION.md`
# and `.sha256` checksum file.
#
# Usage:
#   tools/release/build-sound-packs-tar.sh \
#     [--src <dir>] [--version <ver>] [--out <dir>]
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
SRC_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/quack/sound-packs-v3.0"
VERSION="v3.0"
OUT_DIR="$ROOT/out/sound-packs"

usage() {
    cat <<'EOF'
usage: build-sound-packs-tar.sh [options]

  --src DIR       Source directory containing <pack_id>/pack.toml packs
                  (default: ${XDG_DATA_HOME:-$HOME/.local/share}/quack/sound-packs-v3.0)
  --version VER   Release version string, e.g. v3.0 (default: v3.0)
  --out DIR       Output directory for .tar and .tar.sha256 (default: out/sound-packs)
  -h, --help      Show this help
EOF
}

while [ $# -gt 0 ]; do
    case "$1" in
        --src)
            SRC_DIR=${2:?--src requires a directory}
            shift 2
            ;;
        --src=*)
            SRC_DIR=${1#*=}
            shift
            ;;
        --version)
            VERSION=${2:?--version requires a value}
            shift 2
            ;;
        --version=*)
            VERSION=${1#*=}
            shift
            ;;
        --out)
            OUT_DIR=${2:?--out requires a directory}
            shift 2
            ;;
        --out=*)
            OUT_DIR=${1#*=}
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "build-sound-packs-tar.sh: unknown option: $1" >&2
            usage >&2
            exit 2
            ;;
    esac
done

case "$VERSION" in
    "" | *[!0-9A-Za-z._+-]*)
        echo "error: invalid --version '$VERSION' (allowed: letters, digits, . _ + -)" >&2
        exit 2
        ;;
esac

if [ ! -d "$SRC_DIR" ] || [ -L "$SRC_DIR" ]; then
    echo "error: source directory does not exist or is a symlink: $SRC_DIR" >&2
    exit 1
fi

SRC_DIR=$(python3 -c 'import pathlib, sys; print(pathlib.Path(sys.argv[1]).resolve(strict=True))' "$SRC_DIR")
mkdir -p "$OUT_DIR"
OUT_DIR=$(python3 -c 'import pathlib, sys; print(pathlib.Path(sys.argv[1]).resolve(strict=True))' "$OUT_DIR")

TAR_NAME="quack-sound-packs-${VERSION}.tar"
OUT_TAR="$OUT_DIR/$TAR_NAME"
OUT_SHA="$OUT_DIR/${TAR_NAME}.sha256"

TMP_META=$(mktemp -d "${TMPDIR:-/tmp}/quack-sound-packs-meta.XXXXXX")
cleanup() {
    rm -rf "$TMP_META"
}
trap cleanup EXIT

PACK_LIST_FILE="$TMP_META/pack-ids.txt"
ATTRIBUTION_FILE="$TMP_META/ATTRIBUTION.md"

python3 -B - "$SRC_DIR" "$VERSION" "$ATTRIBUTION_FILE" "$PACK_LIST_FILE" "$ROOT" <<'PY'
from __future__ import annotations

import collections
import pathlib
import re
import sys
import tomllib

src_dir = pathlib.Path(sys.argv[1])
version = sys.argv[2]
attribution_path = pathlib.Path(sys.argv[3])
pack_list_path = pathlib.Path(sys.argv[4])
sys.path.insert(0, str(pathlib.Path(sys.argv[5]) / "tools/quack-pack-builder"))
from sound_source import spoken_recording

PACK_ID_RE = re.compile(r"^[a-z0-9_-]{1,64}$")

errors: list[str] = []
pack_ids: list[str] = []
attribution_rows: list[tuple[str, str, str, str, str, str]] = []
license_counts: collections.Counter[str] = collections.Counter()
source_counts: collections.Counter[str] = collections.Counter()

top_entries = sorted(src_dir.iterdir(), key=lambda p: p.name)
if not top_entries:
    sys.exit(f"error: source directory is empty: {src_dir}")

for entry in top_entries:
    name = entry.name
    if name == ".cache" and entry.is_dir() and not entry.is_symlink():
        # Skip the builder's download/QA cache directory so `--src` can point directly at `--out`.
        continue
    if name.startswith("."):
        errors.append(f"hidden top-level entry forbidden: {name}")
        continue
    if entry.is_symlink():
        errors.append(f"symlink top-level entry forbidden: {name}")
        continue
    if not entry.is_dir():
        errors.append(f"unexpected non-directory top-level entry: {name}")
        continue
    if not PACK_ID_RE.fullmatch(name):
        errors.append(f"unsafe pack directory id '{name}' (must match ^[a-z0-9_-]{{1,64}}$)")
        continue

    pack_toml = entry / "pack.toml"
    if not pack_toml.is_file() or pack_toml.is_symlink():
        errors.append(f"{name}: missing regular pack.toml")
        continue

    # Walk every descendant inside pack directory to forbid symlinks and hidden dotfiles/caches.
    for child in sorted(entry.rglob("*"), key=lambda p: p.as_posix()):
        rel = child.relative_to(src_dir)
        if any(part.startswith(".") for part in rel.parts):
            errors.append(f"{rel.as_posix()}: hidden dotfile/cache forbidden")
        if child.is_symlink():
            errors.append(f"{rel.as_posix()}: symlink forbidden")
        elif not (child.is_file() or child.is_dir()):
            errors.append(f"{rel.as_posix()}: special non-regular file forbidden")

    try:
        manifest = tomllib.loads(pack_toml.read_text(encoding="utf-8"))
    except Exception as exc:
        errors.append(f"{name}/pack.toml: failed to parse TOML: {exc}")
        continue

    canonical = manifest.get("canonical_id") or manifest.get("id") or name
    if canonical != name:
        errors.append(f"{name}/pack.toml: canonical_id '{canonical}' does not match directory '{name}'")

    if manifest.get("generated") is True:
        errors.append(f"{name}/pack.toml: stock release pack must not set generated = true")

    def is_safe_rel_pack_path(rel: str) -> bool:
        if not rel or rel.startswith("/") or rel.startswith("\\") or "\\" in rel:
            return False
        if any(part in ("", ".", "..") for part in rel.split("/")):
            return False
        p = pathlib.Path(rel)
        if p.is_absolute():
            return False
        return True

    thumb_rel = str(manifest.get("thumb") or manifest.get("thumb_file") or "").strip()
    if thumb_rel:
        if not is_safe_rel_pack_path(thumb_rel):
            errors.append(f"{name}/pack.toml: nonportable thumb path (must be relative inside pack dir): {thumb_rel}")
        else:
            thumb_target = (entry / thumb_rel).resolve()
            try:
                thumb_target.relative_to(entry.resolve())
            except ValueError:
                errors.append(f"{name}/pack.toml: thumb escapes pack dir: {thumb_rel}")
            else:
                if not thumb_target.is_file() or thumb_target.stat().st_size == 0:
                    errors.append(f"{name}/pack.toml: referenced thumb missing or empty on disk: {thumb_rel}")

    photos = manifest.get("photos") or manifest.get("images") or []
    takes = manifest.get("takes") or []
    if not photos:
        errors.append(f"{name}/pack.toml: missing [[photos]] entries")
    if not takes:
        errors.append(f"{name}/pack.toml: missing [[takes]] entries")

    declared_audio = {
        str(t.get("file") or t.get("path") or "") for t in takes if isinstance(t, dict)
    }
    for audio in entry.rglob("*"):
        if audio.is_file() and audio.suffix.lower() in {".wav", ".opus", ".ogg", ".oga", ".mp3", ".flac"}:
            if audio.relative_to(entry).as_posix() not in declared_audio:
                errors.append(f"{name}: undeclared audio file {audio.name}")

    for kind, items in (("photo", photos), ("take", takes)):
        for item in items:
            if not isinstance(item, dict):
                errors.append(f"{name}/pack.toml: non-table {kind} entry")
                continue
            rel_file = str(item.get("file") or item.get("path") or "").strip()
            if not rel_file:
                errors.append(f"{name}/pack.toml: {kind} entry missing file path")
            elif not is_safe_rel_pack_path(rel_file):
                errors.append(f"{name}/pack.toml: nonportable {kind} path (must be relative inside pack dir): {rel_file}")
            else:
                target = (entry / rel_file).resolve()
                try:
                    target.relative_to(entry.resolve())
                except ValueError:
                    errors.append(f"{name}/pack.toml: {kind} file escapes pack dir: {rel_file}")
                else:
                    if not target.is_file():
                        errors.append(f"{name}/pack.toml: referenced {kind} missing on disk: {rel_file}")
                    elif kind == "take" and spoken_recording(item, target):
                        errors.append(f"{name}/pack.toml: spoken recording in {rel_file}")

            lic = str(item.get("license") or "unknown").strip() or "unknown"
            author = " ".join(str(item.get("author") or "Unknown").split())
            source = " ".join(str(item.get("source") or "unknown").split())
            source_url = " ".join(str(item.get("source_url") or "").split())
            license_counts[lic] += 1
            source_counts[source] += 1
            attribution_rows.append((name, kind, rel_file, lic, author, f"{source}" + (f" ({source_url})" if source_url else "")))

    pack_ids.append(name)

if errors:
    for err in errors[:50]:
        print(f"error: {err}", file=sys.stderr)
    if len(errors) > 50:
        print(f"error: ... and {len(errors) - 50} more validation error(s)", file=sys.stderr)
    sys.exit(1)

if not pack_ids:
    sys.exit(f"error: no valid packs found in {src_dir}")

def md_cell(val: str) -> str:
    return val.replace("|", "\\|").replace("\r", " ").replace("\n", " ").strip()

lines = [
    f"# Project Quack Stock Sound Packs ({version}) — Asset Attribution",
    "",
    f"Auto-generated from `{len(pack_ids)}` Sound Pack manifests (`pack.toml`).",
    "All media assets retain their respective licenses listed below.",
    "",
    "## License Summary",
    "",
    "| License | Asset Count |",
    "| --- | ---: |",
]
for lic, count in sorted(license_counts.items()):
    lines.append(f"| {md_cell(lic)} | {count} |")

lines.extend([
    "",
    "## Source Summary",
    "",
    "| Source | Asset Count |",
    "| --- | ---: |",
])
for src, count in sorted(source_counts.items()):
    lines.append(f"| {md_cell(src)} | {count} |")

lines.extend([
    "",
    "## Per-Asset Attribution",
    "",
    "| Pack | Kind | File | License | Author | Source |",
    "| --- | --- | --- | --- | --- | --- |",
])
for pack_id, kind, rel_file, lic, author, source_desc in attribution_rows:
    lines.append(
        f"| {md_cell(pack_id)} | {md_cell(kind)} | {md_cell(rel_file)} | "
        f"{md_cell(lic)} | {md_cell(author)} | {md_cell(source_desc)} |"
    )
lines.append("")

attribution_path.write_text("\n".join(lines), encoding="utf-8")
pack_list_path.write_text("\n".join(pack_ids) + "\n", encoding="utf-8")
PY

PACK_COUNT=$(wc -l < "$PACK_LIST_FILE" | tr -d '[:space:]')

TMP_TAR="$OUT_DIR/.${TAR_NAME}.tmp.$$"
rm -f "$TMP_TAR"

# Build a deterministic GNU-format plain uncompressed tar directly in Python so the
# output is byte-identical across macOS (BSD tar) and Linux (GNU tar).
python3 - "$TMP_TAR" "$TMP_META/ATTRIBUTION.md" "$SRC_DIR" "$PACK_LIST_FILE" <<'PY'
from __future__ import annotations

import os
import pathlib
import sys
import tarfile

tmp_tar = pathlib.Path(sys.argv[1])
attribution_path = pathlib.Path(sys.argv[2])
src_dir = pathlib.Path(sys.argv[3])
pack_list_path = pathlib.Path(sys.argv[4])

FIXED_MTIME = 1767225600  # 2026-01-01T00:00:00Z
pack_ids = [line.strip() for line in pack_list_path.read_text(encoding="utf-8").splitlines() if line.strip()]

def add_deterministic(tf: tarfile.TarFile, disk_path: pathlib.Path, arcname: str) -> None:
    st = os.lstat(disk_path)
    if os.path.islink(disk_path):
        sys.exit(f"error: refusing to archive symlink: {disk_path}")
    ti = tarfile.TarInfo(name=arcname)
    ti.uid = 0
    ti.gid = 0
    ti.uname = ""
    ti.gname = ""
    ti.mtime = FIXED_MTIME
    if os.path.isdir(disk_path):
        ti.type = tarfile.DIRTYPE
        ti.mode = 0o755
        ti.size = 0
        tf.addfile(ti)
        for child in sorted(disk_path.iterdir(), key=lambda p: p.name):
            if child.name.startswith("."):
                continue
            add_deterministic(tf, child, f"{arcname}/{child.name}")
    elif os.path.isfile(disk_path):
        ti.type = tarfile.REGTYPE
        ti.mode = 0o644
        ti.size = st.st_size
        with disk_path.open("rb") as fh:
            tf.addfile(ti, fh)
    else:
        sys.exit(f"error: refusing to archive non-regular file: {disk_path}")

with tarfile.open(tmp_tar, "w:", format=tarfile.GNU_FORMAT) as tf:
    add_deterministic(tf, attribution_path, "ATTRIBUTION.md")
    for pack_id in sorted(pack_ids):
        add_deterministic(tf, src_dir / pack_id, pack_id)
PY

# Verify archive integrity, zero symlinks, zero '..' or hidden paths, and exact pack count.
python3 - "$TMP_TAR" "$PACK_COUNT" <<'PY'
from __future__ import annotations

import pathlib
import re
import sys
import tarfile

tar_path = pathlib.Path(sys.argv[1])
expected_packs = int(sys.argv[2])
PACK_ID_RE = re.compile(r"^[a-z0-9_-]{1,64}$")

seen_attribution = False
seen_pack_tomls: set[str] = set()
entry_count = 0

with tarfile.open(tar_path, "r:") as tf:
    for member in tf.getmembers():
        entry_count += 1
        name = member.name
        if not (member.isfile() or member.isdir()):
            sys.exit(f"error: forbidden non-regular/non-dir tar member: {name} (type={member.type!r})")
        if name.startswith("/") or "\x00" in name:
            sys.exit(f"error: unsafe absolute/NUL path in tar: {name!r}")
        parts = pathlib.PurePosixPath(name).parts
        if not parts:
            sys.exit("error: empty path in tar")
        for part in parts:
            if part in ("..", ".", "") or part.startswith("."):
                sys.exit(f"error: forbidden path component '{part}' in tar member: {name}")
        if name == "ATTRIBUTION.md":
            seen_attribution = True
            continue
        pack_id = parts[0]
        if not PACK_ID_RE.fullmatch(pack_id):
            sys.exit(f"error: invalid top-level pack id in tar: {name}")
        if len(parts) == 2 and parts[1] == "pack.toml" and member.isfile():
            seen_pack_tomls.add(pack_id)

if not seen_attribution:
    sys.exit("error: ATTRIBUTION.md missing from built tar archive")
if len(seen_pack_tomls) != expected_packs:
    sys.exit(f"error: expected {expected_packs} packs in tar, found {len(seen_pack_tomls)}")
print(f"verified: {entry_count} tar entries, {len(seen_pack_tomls)} packs, ATTRIBUTION.md present, 0 symlinks, 0 unsafe paths")
PY

mv -f "$TMP_TAR" "$OUT_TAR"
python3 - "$OUT_TAR" "$OUT_SHA" "$TAR_NAME" <<'PY'
from __future__ import annotations

import hashlib
import pathlib
import sys

tar_path = pathlib.Path(sys.argv[1])
sha_path = pathlib.Path(sys.argv[2])
tar_name = sys.argv[3]

h = hashlib.sha256()
with tar_path.open("rb") as fh:
    while True:
        chunk = fh.read(1024 * 1024)
        if not chunk:
            break
        h.update(chunk)
sha_path.write_text(f"{h.hexdigest()}  {tar_name}\n", encoding="utf-8")
PY

SHA256=$(awk '{print $1}' "$OUT_SHA")
SIZE_BYTES=$(python3 -c "import os, sys; print(os.path.getsize(sys.argv[1]))" "$OUT_TAR")
SIZE_MIB=$(python3 -c "print(f'{int($SIZE_BYTES) / (1024 * 1024):.2f}')")

cat <<EOF

Built deterministic stock Sound Packs archive:
  Archive:    $OUT_TAR
  Checksum:   $OUT_SHA
  Version:    $VERSION
  Packs:      $PACK_COUNT
  Size:       $SIZE_BYTES bytes ($SIZE_MIB MiB)
  SHA-256:    $SHA256

Publish immutable release (when ready):
  gh release create sound-packs-${VERSION} \\
    "$OUT_TAR" "$OUT_SHA" \\
    --repo Bulkhead-Studio/quack \\
    --title "Project Quack Stock Sound Packs ${VERSION}" \\
    --notes "Immutable stock Sound Packs archive (${PACK_COUNT} packs, plain uncompressed tar, SHA-256: ${SHA256})."
EOF
