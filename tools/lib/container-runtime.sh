#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
#
# Portable host container runtime and macOS/Linux CLI compatibility helpers.
# Supports Docker, rootless Podman, and the Apple `container` CLI.
# Must remain compatible with macOS /bin/bash 3.2 as well as Linux bash 5+.

if [[ "$(uname -s)" == "Darwin" ]]; then
    for _quack_bin_dir in /opt/homebrew/bin /usr/local/bin; do
        if [[ -d "$_quack_bin_dir" && ":$PATH:" != *":$_quack_bin_dir:"* ]]; then
            PATH="$_quack_bin_dir:$PATH"
        fi
    done
    export PATH
    unset _quack_bin_dir
fi

quack_default_build_jobs() {
    local rt=${1:-}
    if [[ "$rt" == "container" ]]; then
        printf '%s\n' "${CARGO_BUILD_JOBS:-1}"
    else
        printf '%s\n' "${CARGO_BUILD_JOBS:-8}"
    fi
}

# Default Linux ARM64 builder VM memory for Apple `container`:
# - Compiling `crates/quack-ui` (~234k-line generated Slint crate) peaks around ~7.1 GiB RSS
#   and OOMs in a 6G VM, so full-workspace / `quack` / `quack-ui` / `exec` builds default to 8G.
# - Lightweight single-crate commands targeting only non-UI crates (e.g. `-p quack-agent`,
#   `-p audio`, `-p wakeword`) default to 6G; pure file/maintenance commands (`export-bins`,
#   `prune-target`, `cargo clean|metadata|tree`) default to 4G.
# - An explicit `QUACK_CONTAINER_MEM` environment variable always wins.
quack_default_container_mem() {
    if [[ -n "${QUACK_CONTAINER_MEM:-}" ]]; then
        printf '%s\n' "$QUACK_CONTAINER_MEM"
        return 0
    fi
    local cmd=${1:-heavy}
    shift || true
    case "$cmd" in
        heavy|build-device|test-all|exec)
            printf '8G\n'
            return 0
            ;;
        export-bins|prune-target)
            printf '4G\n'
            return 0
            ;;
        light)
            printf '6G\n'
            return 0
            ;;
        cargo)
            local subcmd=${1:-}
            case "$subcmd" in
                clean|metadata|tree)
                    printf '4G\n'
                    return 0
                    ;;
            esac
            local saw_pkg=0
            local needs_ui=0
            local arg pkg
            while (( $# > 0 )); do
                arg=$1
                shift
                case "$arg" in
                    --)
                        break
                        ;;
                    --workspace|--all)
                        needs_ui=1
                        ;;
                    -p|--package)
                        saw_pkg=1
                        if (( $# > 0 )); then
                            pkg=$1
                            shift
                            case "$pkg" in
                                quack|quack@*|quack-ui|quack-ui@*)
                                    needs_ui=1
                                    ;;
                            esac
                        else
                            needs_ui=1
                        fi
                        ;;
                    -p=*|--package=*)
                        saw_pkg=1
                        pkg=${arg#*=}
                        case "$pkg" in
                            quack|quack@*|quack-ui|quack-ui@*)
                                needs_ui=1
                                ;;
                        esac
                        ;;
                    -p*)
                        saw_pkg=1
                        pkg=${arg#-p}
                        case "$pkg" in
                            quack|quack@*|quack-ui|quack-ui@*)
                                needs_ui=1
                                ;;
                        esac
                        ;;
                esac
            done
            if (( saw_pkg == 1 && needs_ui == 0 )); then
                printf '6G\n'
            else
                printf '8G\n'
            fi
            return 0
            ;;
        *)
            printf '8G\n'
            return 0
            ;;
    esac
}

# Compute a deterministic SHA-256 digest of all inputs compiled into `crates/quack-ui`
# (`crates/quack-ui/**`, `crates/spike-ui/**`, plus any external `@image-url(...)` assets
# referenced from `.slint` sources, e.g. `brand/quack-mark-gold.svg`).
quack_ui_inputs_digest() {
    local work_dir=${1:-/work}
    python3 - "$work_dir" <<'PY'
import hashlib, pathlib, re, sys

work_dir = pathlib.Path(sys.argv[1]).resolve()
files: dict[str, pathlib.Path] = {}
skip_names = {".DS_Store"}
skip_parts = {"__pycache__", ".git", "target"}

def add_file(p: pathlib.Path) -> None:
    if not p.is_file():
        return
    try:
        rel = p.resolve().relative_to(work_dir).as_posix()
    except ValueError:
        return
    if any(part in skip_parts for part in pathlib.PurePosixPath(rel).parts):
        return
    if p.name in skip_names:
        return
    files[rel] = p.resolve()

for sub in ("crates/quack-ui", "crates/spike-ui"):
    base = work_dir / sub
    if base.is_dir():
        for p in sorted(base.rglob("*")):
            add_file(p)

img_re = re.compile(r'@image-url\(\s*"([^"]+)"\s*\)')
spike_ui = work_dir / "crates" / "spike-ui"
if spike_ui.is_dir():
    for slint_file in sorted(spike_ui.rglob("*.slint")):
        if not slint_file.is_file():
            continue
        text = slint_file.read_text(encoding="utf-8", errors="replace")
        for m in img_re.finditer(text):
            raw_ref = m.group(1).strip()
            if not raw_ref:
                continue
            target = (slint_file.parent / raw_ref).resolve()
            add_file(target)

h = hashlib.sha256()
for rel in sorted(files):
    fh = hashlib.sha256()
    with files[rel].open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            fh.update(chunk)
    h.update(rel.encode("utf-8"))
    h.update(b"\0")
    h.update(fh.hexdigest().encode("ascii"))
    h.update(b"\n")
print(h.hexdigest())
PY
}

# Reconcile a shared `/target` cache across worktrees without nuking the ~234k-line `quack-ui`
# Slint crate when its inputs did not change.
# INVARIANT: Non-UI workspace crate cleanup matches exact `<pkg>(-[0-9a-f]+)?` names so cleaning
# `quack` can NEVER glob-collide with `quack-ui-<hash>`.
quack_prepare_target_cache() {
    local work_dir=${1:-/work}
    local target_dir=${2:-/target}
    local work_root_id=${3:-}
    [[ -w "$target_dir" ]] || return 0
    local ui_digest
    ui_digest=$(quack_ui_inputs_digest "$work_dir")
    python3 - "$target_dir" "$work_root_id" "$ui_digest" <<'PY'
import pathlib, re, shutil, sys

target_dir = pathlib.Path(sys.argv[1])
work_root_id = sys.argv[2]
ui_digest = sys.argv[3]

PROFILES = ("debug", "release", "release-canary")
NON_UI_PKGS = (
    "audio",
    "character",
    "locale",
    "quack",
    "quack-agent",
    "quack-boot-splash",
    "quack-fw-loader",
    "quack-init",
    "quack-mobile-ffi",
    "wakeword",
    "webview-proto",
)
WATCH_NON_UI_PKGS = ("wakeword", "quack-agent", "quack", "audio")

stamp_file = target_dir / ".quack-last-work-stamp-v3"
root_file = target_dir / ".quack-last-work-root"
ui_digest_file = target_dir / ".quack-ui-inputs.sha256"

prev_root = root_file.read_text(encoding="utf-8", errors="replace").strip() if root_file.is_file() else ""
prev_ui_digest = ui_digest_file.read_text(encoding="utf-8", errors="replace").strip() if ui_digest_file.is_file() else ""
stamp_mtime_ns = stamp_file.stat().st_mtime_ns if stamp_file.is_file() else None

work_switched = (prev_root != work_root_id) or (stamp_mtime_ns is None)

pkg_re_cache = {
    pkg: re.compile(rf"^{re.escape(pkg)}(?:-[0-9a-f]+)?$")
    for pkg in (*NON_UI_PKGS, "quack-ui")
}
deps_re_cache = {
    pkg: re.compile(rf"^(?:lib)?{re.escape(pkg.replace('-', '_'))}-[0-9a-f]+(?:\..+)?$")
    for pkg in (*NON_UI_PKGS, "quack-ui")
}

def tree_has_newer(entry: pathlib.Path, threshold_ns: int) -> bool:
    try:
        if entry.stat().st_mtime_ns > threshold_ns:
            return True
    except OSError:
        return False
    if entry.is_dir():
        for child in entry.rglob("*"):
            try:
                if child.stat().st_mtime_ns > threshold_ns:
                    return True
            except OSError:
                continue
    return False

has_ui_artifacts = False
external_ui_write = False
external_non_ui_write = False

for prof in PROFILES:
    for sub in ("build", ".fingerprint"):
        base = target_dir / prof / sub
        if not base.is_dir():
            continue
        for entry in base.iterdir():
            name = entry.name
            if pkg_re_cache["quack-ui"].fullmatch(name):
                has_ui_artifacts = True
                if stamp_mtime_ns is not None and not external_ui_write:
                    if tree_has_newer(entry, stamp_mtime_ns):
                        external_ui_write = True
                continue
            if stamp_mtime_ns is not None and not external_non_ui_write:
                if any(pkg_re_cache[p].fullmatch(name) for p in WATCH_NON_UI_PKGS):
                    if tree_has_newer(entry, stamp_mtime_ns):
                        external_non_ui_write = True
    deps_dir = target_dir / prof / "deps"
    if not has_ui_artifacts and deps_dir.is_dir():
        for entry in deps_dir.iterdir():
            if deps_re_cache["quack-ui"].fullmatch(entry.name):
                has_ui_artifacts = True
                break

clean_non_ui = work_switched or external_non_ui_write
if prev_ui_digest and prev_ui_digest != ui_digest:
    clean_ui = True
elif external_ui_write:
    clean_ui = True
elif work_switched and not prev_ui_digest and has_ui_artifacts:
    clean_ui = True
else:
    clean_ui = False

pkgs_to_clean = list(NON_UI_PKGS) if clean_non_ui else []
if clean_ui:
    pkgs_to_clean.append("quack-ui")

def rm_path(p: pathlib.Path) -> None:
    try:
        if p.is_dir() and not p.is_symlink():
            shutil.rmtree(p, ignore_errors=True)
        else:
            p.unlink(missing_ok=True)
    except OSError:
        pass

if pkgs_to_clean:
    for prof in PROFILES:
        for sub in ("build", ".fingerprint"):
            base = target_dir / prof / sub
            if not base.is_dir():
                continue
            for entry in list(base.iterdir()):
                if any(pkg_re_cache[p].fullmatch(entry.name) for p in pkgs_to_clean):
                    rm_path(entry)
        deps_dir = target_dir / prof / "deps"
        if deps_dir.is_dir():
            for entry in list(deps_dir.iterdir()):
                if any(deps_re_cache[p].fullmatch(entry.name) for p in pkgs_to_clean):
                    rm_path(entry)
PY
}

quack_record_target_cache() {
    local work_dir=${1:-/work}
    local target_dir=${2:-/target}
    local work_root_id=${3:-}
    [[ -w "$target_dir" ]] || return 0
    local ui_digest
    ui_digest=$(quack_ui_inputs_digest "$work_dir" 2>/dev/null || true)
    printf '%s\n' "$work_root_id" > "$target_dir/.quack-last-work-root" 2>/dev/null || true
    if [[ -n "$ui_digest" ]]; then
        printf '%s\n' "$ui_digest" > "$target_dir/.quack-ui-inputs.sha256" 2>/dev/null || true
    fi
    python3 - "$target_dir" <<'PY' 2>/dev/null || touch "$target_dir/.quack-last-work-stamp-v3" 2>/dev/null || true
import os, pathlib, time, sys

target_dir = pathlib.Path(sys.argv[1])
stamp_file = target_dir / ".quack-last-work-stamp-v3"
stamp_file.touch()
max_ns = time.time_ns()
for prof in ("debug", "release", "release-canary"):
    for sub in ("build", ".fingerprint"):
        base = target_dir / prof / sub
        if not base.is_dir():
            continue
        for entry in base.iterdir():
            try:
                mt = entry.stat().st_mtime_ns
                if mt > max_ns:
                    max_ns = mt
            except OSError:
                continue
            if entry.is_dir():
                for child in entry.rglob("*"):
                    try:
                        mt = child.stat().st_mtime_ns
                        if mt > max_ns:
                            max_ns = mt
                    except OSError:
                        continue
os.utime(stamp_file, ns=(max_ns, max_ns))
PY
}

quack_detect_container_runtime() {
    local requested=${QUACK_CONTAINER_RUNTIME:-}
    if [[ -n "$requested" ]]; then
        case "$requested" in
            docker|podman|container)
                command -v "$requested" >/dev/null 2>&1 || {
                    printf 'Requested QUACK_CONTAINER_RUNTIME=%s not found in PATH\n' "$requested" >&2
                    return 1
                }
                printf '%s\n' "$requested"
                return 0
                ;;
            *)
                printf 'Invalid QUACK_CONTAINER_RUNTIME=%s (expected docker, podman or container)\n' "$requested" >&2
                return 2
                ;;
        esac
    fi

    if [[ "$(uname -s)" == "Darwin" ]] && command -v container >/dev/null 2>&1; then
        printf 'container\n'
        return 0
    fi

    # An installed Docker client may have no access to the daemon socket.
    local rt
    for rt in docker podman; do
        if command -v "$rt" >/dev/null 2>&1 && quack_runtime_info "$rt" >/dev/null 2>&1; then
            printf '%s\n' "$rt"
            return 0
        fi
    done
    # Preserve the native Docker error when no working alternative is available.
    for rt in docker container; do
        if command -v "$rt" >/dev/null 2>&1; then
            printf '%s\n' "$rt"
            return 0
        fi
    done

    printf 'No Docker, Podman or Apple container CLI available in PATH\n' >&2
    return 1
}

quack_runtime_info() {
    if command -v timeout >/dev/null 2>&1; then
        timeout 3 "$1" info
    else
        "$1" info
    fi
}

quack_realpath() {
    python3 -c 'import os, sys; print(os.path.realpath(sys.argv[1]))' "$1"
}

quack_realpath_e() {
    python3 -c 'import os, sys; p = os.path.realpath(sys.argv[1]); sys.exit(0 if os.path.exists(p) else 1);' "$1" || {
        printf 'Path does not exist: %s\n' "$1" >&2
        return 1
    }
    quack_realpath "$1"
}

quack_stat_size() {
    if stat -c '%s' "$1" >/dev/null 2>&1; then
        stat -c '%s' "$1"
    else
        stat -f '%z' "$1"
    fi
}

quack_stat_sig() {
    if stat -c '%i:%y:%s' "$1" >/dev/null 2>&1; then
        stat -c '%i:%y:%s' "$1"
    else
        stat -f '%i:%m:%z' "$1"
    fi
}

quack_flock_nb() {
    local fd=$1
    if command -v flock >/dev/null 2>&1; then
        flock -n "$fd"
    else
        python3 -c 'import fcntl, sys; fcntl.flock(int(sys.argv[1]), fcntl.LOCK_EX | fcntl.LOCK_NB)' "$fd"
    fi
}

quack_ensure_apple_volume() {
    local name=$1
    local size=$2
    if ! container volume inspect "$name" >/dev/null 2>&1; then
        container volume create -s "$size" "$name" >/dev/null
    fi
}

quack_ensure_apple_cache_volumes() {
    quack_ensure_apple_volume "${QUACK_CARGO_VOL:-quack-cargo}" "${QUACK_CARGO_VOL_SIZE:-4G}"
    quack_ensure_apple_volume "${QUACK_TARGET_VOL:-quack-target}" "${QUACK_TARGET_VOL_SIZE:-16G}"
    if [[ "${QUACK_NO_SCCACHE:-1}" != 1 ]]; then
        quack_ensure_apple_volume "${QUACK_SCCACHE_VOL:-quack-sccache}" "${QUACK_SCCACHE_VOL_SIZE:-4G}"
    fi
    quack_ensure_apple_volume "${QUACK_WEBRTC_VOL:-quack-webrtc}" "${QUACK_WEBRTC_VOL_SIZE:-512M}"
}

quack_prune_target_debug() {
    local all_debug=${1:-false}
    if [[ "$all_debug" == true ]]; then
        rm -rf /target/debug
    else
        rm -rf /target/debug/build/quack-* /target/debug/build/quack_* \
            /target/debug/build/quack*/*/out \
            /target/debug/incremental /target/debug/deps/libquack* \
            /target/debug/deps/quack* /target/debug/deps/quack_* \
            /target/debug/quack /target/debug/quackctl \
            /target/release-canary /target/quack-ui-qa
    fi
}

quack_ensure_apple_target_headroom() {
    local keep_profile=${1:-debug}
    local min_free_mib=${2:-${QUACK_TARGET_MIN_FREE_MIB:-4096}}
    case "$keep_profile" in
        debug|release-canary|release) ;;
        *) keep_profile=debug ;;
    esac
    if [[ ! "$min_free_mib" =~ ^[0-9]+$ ]]; then
        min_free_mib=4096
    fi
    local min_kib=$(( min_free_mib * 1024 ))
    local avail_kib
    avail_kib=$(df -Pk /target 2>/dev/null | awk 'NR==2 {print $4}')
    if [[ -n "${avail_kib:-}" ]] && (( avail_kib < min_kib )); then
        printf 'Pruning stale workspace debug artifacts on /target (%s MiB free < %s MiB)...\n' "$(( avail_kib / 1024 ))" "$min_free_mib" >&2
        quack_prune_target_debug false
        avail_kib=$(df -Pk /target 2>/dev/null | awk 'NR==2 {print $4}')
        if [[ "$keep_profile" != "debug" && -n "${avail_kib:-}" ]] && (( avail_kib < 3145728 )); then
            printf 'Pruning /target/debug (%s MiB free < 3072 MiB)...\n' "$(( avail_kib / 1024 ))" >&2
            quack_prune_target_debug true
            avail_kib=$(df -Pk /target 2>/dev/null | awk 'NR==2 {print $4}')
        fi
        if [[ "$keep_profile" == "release" && -n "${avail_kib:-}" ]] && (( avail_kib < 2097152 )); then
            printf 'Pruning /target/release-canary (%s MiB free < 2048 MiB)...\n' "$(( avail_kib / 1024 ))" >&2
            rm -rf /target/release-canary
        fi
    fi
}

quack_container_image_exists() {
    local rt=$1
    local image=$2
    "$rt" image inspect "$image" >/dev/null 2>&1
}

quack_container_rm_force() {
    local rt=$1
    local name=$2
    if [[ "$rt" == "container" ]]; then
        container delete --force "$name" >/dev/null 2>&1 || true
    else
        "$rt" rm -f "$name" >/dev/null 2>&1 || true
    fi
}

quack_container_logs() {
    local rt=$1
    local name=$2
    "$rt" logs "$name"
}

quack_container_ps_prefix() {
    local rt=$1
    local prefix=$2
    if [[ "$rt" == "container" ]]; then
        container ls 2>/dev/null | awk -v p="$prefix" 'NR == 1 || index($1, p) == 1'
    else
        "$rt" ps --filter "name=^/${prefix}"
    fi
}
