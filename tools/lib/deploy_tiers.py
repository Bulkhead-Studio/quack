# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
"""Shared offline deployment rules. The installer recomputes eligibility from Git."""
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import sys

PROVIDERS = {"xai_grok": "grok-voice-latest", "openai_codex": "gpt-live-1.2-codex"}
REUSABLE = ("voice-duplex-scorecard", "lab-standin")
# A tool shipped in the image (speaker, media, packaging etc.) is device code.
CONTROLLER = re.compile(
    r"(?:[^/]+\.md$|LICENSE$|\.(?:agents|claude|github|githooks)/|ios/|qa/|eval/|"
    r"crates/[^/]+/(?:tests|benches)/|tools/(?:(?:check-|test-|qa-)[^/]+$|"
    r"quack-(?:[\w-]+-)?eval\.py$|quack-(?:deploy|e2e|e2e-voice|paired-trials|routine-ui|qa)\.py$|"
    r"lib/(?:deploy_tiers|invariants_gates|lab_forensics|wake_bench_eval)\.py$))"
)
UI = re.compile(r"crates/spike-ui/ui/(?:[\w-]+/)*[\w-]+\.(?:svg|png|slint)$")
# Changing callbacks, properties, conditionals or input handling requires full device tests.
STYLE = re.compile(r'\s*(?:(?:font-size|border-radius|border-width|spacing|padding(?:-\w+)?|'
                   r'width|height|x|y):\s*[0-9.]+px|(?:color|background|border-color):\s*#[0-9a-fA-F]+'
                   r'|text:\s*"[^"\\]*")\s*;\s*')


def git(repo, *args):
    return subprocess.check_output(["git", "-C", str(repo), *args], stderr=subprocess.PIPE)


def revision(repo, sha):
    if not isinstance(sha, str) or not re.fullmatch("[0-9a-f]{7,40}", sha):
        raise ValueError("expected a committed build id")
    return git(repo, "rev-parse", "--verify", sha + "^{commit}").decode().strip()


def changed(repo, base, head):
    base, head = revision(repo, base), revision(repo, head)
    return git(repo, "diff", "--no-renames", "--name-only", "-z", base, head).decode().split("\0")[:-1]


def working_changes(repo, base):
    """Compare the actual working tree, including untracked files, with an installed commit."""
    names = git(repo, "diff", "--no-renames", "--name-only", "-z", revision(repo, base), "--")
    names += git(repo, "ls-files", "--others", "--exclude-standard", "-z")
    return sorted(set(names.decode().split("\0")) - {""})


def presentation(repo, base, head, files):
    if not files or not all(UI.fullmatch(f) for f in files):
        return False
    for path in files:
        # Only regular files. Check both ends, including removed icons.
        for sha in (base, head):
            if sha is None:
                try:
                    mode = (repo/path).lstat().st_mode
                except FileNotFoundError:
                    continue
                if not stat.S_ISREG(mode) or mode & 0o111:
                    return False
                continue
            entry = git(repo, "ls-tree", sha, "--", path)
            if entry and not entry.startswith(b"100644 blob "):
                return False
        if path.endswith(".slint"):
            span = (base,) if head is None else (base, head)
            patch = git(repo, "diff", "--no-ext-diff", "--no-textconv", "-U0", *span, "--", path)
            lines = [line[1:] for line in patch.decode().splitlines()
                     if line.startswith(("+", "-")) and not line.startswith(("+++ ", "--- "))]
            if not lines or not all(STYLE.fullmatch(line) for line in lines):
                return False
    return True


def classify(repo, policy, installed, head, *, preview=False):
    files = working_changes(repo, installed) if preview else changed(repo, installed, head)
    if preview:
        head = None  # voice_changes and presentation compare against the working tree.
    shipped = [f for f in files if not CONTROLLER.match(f)]
    replay = [f for f in policy["voice_changes"](repo, installed, head) if policy["REPLAYED"].match(f)]
    unknown = [f for f in shipped if f.split("/")[0] not in {
        ".cargo", ".gitattributes", ".gitignore", "Cargo.lock", "Cargo.toml", "brand", "crates",
        "locales", "os", "packaging", "packs", "third_party", "tools", "wakewords", "web",
    } and not f.startswith("rust-toolchain")]
    if replay:
        tier, reason = 3, "provider replay code changed"
    elif not shipped:
        tier, reason = 0, "no device code changed"
    elif presentation(repo, installed, head, shipped):
        tier, reason = 1, "isolated visual changes"
    else:
        tier, reason = 2, "device behavior or build inputs changed"
    return dict(tier=tier, reason=reason, changes=shipped, replayed=replay, review=unknown)


def additional_checks(changes, level, with_os):
    paths = {f for c in changes.values() for f in c["changes"]}
    checks = []
    if level == 1 or any(f.startswith(("crates/spike-ui/ui/", "crates/quack-ui/")) for f in paths):
        checks.append("ui")
    if with_os or any(f.startswith(("os/", "packaging/", "crates/quack-init/")) for f in paths):
        checks.append("os")
    return checks


def estimate(policy, missing):
    # Count one comparison per provider/profile, irrespective of the number of rooms.
    counts = {profile: len(policy["benchmark"](profile)[2]) for profile in policy["PROFILES"]}
    return dict(missing=[dict(model=m, profile=p) for m, p in missing],
                max_new_turns=sum(counts[p] * 2 * policy["TRIALS"] for _, p in missing))


def scope(repo, policy, bases, head, reference, minimum=0, *, preview=False):
    changes = {base: classify(repo, policy, base, head, preview=preview) for base in dict.fromkeys(bases)}
    if not changes:
        raise ValueError("no verified installation")
    tier = max(minimum, *(c["tier"] for c in changes.values()))
    errors = []
    for base, change in changes.items():
        if change["review"]:
            errors.append(f"{base}: review unknown paths before deployment")
        # Keep the same invariant as the on-device canary check. A newly edited
        # reference is not proof of what an installed display would lose.
        if (0 < tier < 4 and policy["voice_changes"](repo, base, reference)
                and policy["voice_changes"](repo, base, None if preview else head)):
            errors.append(f"{base}: reconcile voice_reference with verified installed behavior first")
    replayed = any(policy["REPLAYED"].match(f)
                   for f in policy["voice_changes"](repo, reference, head)) if tier and not preview else False
    return tier, changes, replayed, errors


def discover(repo, policy, models, head, target):
    """Identify the comparison by inputs, never choose a folder based on its score."""
    state = Path(os.environ.get("XDG_STATE_HOME") or Path.home()/".local/state")
    matches = []
    for root in sorted((state/"quack/voice-tests").glob("*/evidence")):
        for model in models:
            folder = root/model/"candidate"
            if not (root/model).is_dir():
                continue
            if not folder.is_dir() and any((root/model).rglob("*.json")):
                matches.append(root)
                break
            if not folder.is_dir():
                continue
            try:
                report = next(policy["read_runs"](folder))
                if report["voice_target"] != target:
                    continue
                delta = policy["voice_changes"](repo, report["git_sha"], head)
                if any(policy["REPLAYED"].match(f) for f in delta):
                    continue
            except (policy["InvalidEvidence"], KeyError, StopIteration, TypeError, ValueError, OSError):
                # A partial run might represent a failure. Never silently retry it.
                pass
            matches.append(root)
            break
    if len(matches) > 1:
        raise ValueError("multiple comparison directories match, review them and supply --voice-evidence")
    return matches[0] if matches else None


def use_provenance(root):
    # Old trials may carry a Git comparison object with the same replay
    # instrument backported onto the reference. Never source a saved script.
    if root:
        objects = (root/"provenance/objects").resolve()
        if objects.is_dir() and os.pathsep not in str(objects):
            key = "GIT_ALTERNATE_OBJECT_DIRECTORIES"
            paths = os.environ.get(key, "").split(os.pathsep)
            if str(objects) not in paths:
                os.environ[key] = os.pathsep.join(filter(None, [str(objects), *paths]))


def digest(value):
    return hashlib.sha256(json.dumps(value, sort_keys=True, allow_nan=False).encode()).hexdigest()


def cache_root():
    return Path(os.environ.get("XDG_CACHE_HOME") or Path.home()/".cache") / "quack/release-checks"


def input_key(repo, head, lab_dirs, builder):
    """Cold run if any dependency cannot be identified. Never use mtimes as proof."""
    if not builder or not all(lab_dirs):
        return None
    # Include all tracked tools, test code, baseline, manifests and lockfiles.
    tree = [row.decode() for row in git(repo, "ls-tree", "-rz", head).split(b"\0")
            if row and not UI.fullmatch(row.split(b"\t", 1)[1].decode())]
    env = {k: v for k, v in os.environ.items() if k.startswith(("QUACK_", "CARGO_", "RUST"))
           and k not in ("QUACK_GIT_SHA", "QUACK_EVAL_RECEIPT", "QUACK_DUPLEX_SCORECARD_OUT",
                         "QUACK_UNIT_DIR", "QUACK_REQUIRE_ALFRED_ROLLBACK", "QUACK_E2E_EXPECT_NO_HA",
                         "QUACK_REPO", "QUACK_0DB_QA")
           and not any(x in k for x in ("KEY", "CREDENTIAL", "AUTH", "SECRET", "TOKEN"))}
    cache = Path.home()/".cache"
    ort = env.get("QUACK_ORT_LIB_DIR")
    if not ort:
        if env.get("QUACK_BUILDER_PLATFORM", "linux/arm64") != "linux/arm64":
            return None
        wake = Path(env.get("QUACK_WAKE_BENCH_DIR") or cache/"quack-wake-bench")
        ort = wake/"ort-1.28.2/onnxruntime-linux-aarch64-glibc2_17-Release-1.28.2/lib"
    if not (Path(ort)/"libonnxruntime.so").is_file():
        return None
    paths = [*lab_dirs, repo/"crates/wakeword/third_party",
             Path(env.get("QUACK_WAKE_PACK_DIR") or cache/"quack-wake-pack"),
             Path(env.get("QUACK_WEBRTC_CACHE") or cache/"quack-webrtc-aarch64")/"prefix",
             Path(ort)]
    h = hashlib.sha256(digest([tree, builder, env, sys.version]).encode())
    for folder in paths:
        if not folder.is_dir():
            return None
        for path in sorted(folder.rglob("*")):
            if path.is_symlink():
                h.update(os.fsencode(path) + b"\0" + os.fsencode(path.readlink()) + b"\0")
                if not path.is_file():
                    # In-tree aliases (e.g. the vendored FlatBuffers tests) point
                    # to content already covered by this traversal.
                    if not path.resolve().is_relative_to(folder.resolve()):
                        return None
                    continue
            if path.is_dir():
                continue
            if not path.is_file():
                return None
            h.update(os.fsencode(path) + b"\0")
            with path.open("rb") as f:
                h.update(hashlib.file_digest(f, "sha256").digest())
    return h.hexdigest()


def current_inputs(repo, head, evaluator):
    if evaluator["_use_host_cargo"]() or evaluator["_container_runtime"]() != "docker":
        return None
    try:
        image = os.environ.get("QUACK_BUILDER_IMAGE") or evaluator["BUILDER_IMAGE_DEFAULT"]
        builder = subprocess.check_output(
            ["docker", "image", "inspect", "--format", "{{.Id}}", image],
            stderr=subprocess.DEVNULL, timeout=10).decode().strip()
        fixtures, packs, asr, error = evaluator["_locate_lab_standin_inputs"]()
        return None if error else input_key(repo, head, [fixtures, packs, asr], builder)
    except (OSError, ValueError, subprocess.SubprocessError):
        return None


def cache_record(repo, head, key):
    if not key or not re.fullmatch("[0-9a-f]{64}", key):
        return None
    path = cache_root() / (key + ".json")
    try:
        if path.is_symlink() or not path.is_file():
            return None
        data = json.loads(path.read_bytes())
        if data["key"] != key or data["checksum"] != digest([key, data["source"], data["gates"]]):
            return None
        delta = changed(repo, data["source"], head)
        if delta and not presentation(repo, data["source"], head, delta):
            return None
        if [g["id"] for g in data["gates"]] != list(REUSABLE) or any(
                g["status"] not in ("pass", "known") or g.get("voice") for g in data["gates"]):
            return None
        return data
    except (ValueError, KeyError, OSError, TypeError, subprocess.CalledProcessError):
        return None


def save_checks(head, key, gates):
    import tempfile
    root = cache_root()
    root.mkdir(parents=True, exist_ok=True, mode=0o700)
    record = dict(key=key, source=head, gates=gates, checksum=digest([key, head, gates]))
    with tempfile.NamedTemporaryFile(mode="w", dir=root, delete=False) as f:
        json.dump(record, f, allow_nan=False)
    os.replace(f.name, root/(key + ".json"))


def inspect_pairs(policy, evaluate, root, reference, target, models, full):
    """Use the production comparator. Never treat partial, invalid or losing runs as missing."""
    present, missing, errors = [], [], []
    for model in models:
        folder = root / model if root else None
        if folder and folder.exists() and any(folder.rglob("*.json")):
            present.append(model)
        else:
            missing.append((model, "family"))
            if full:
                missing.append((model, "household"))
    pairs = evaluate(policy, root, reference, models=present) if present else []
    for pair in pairs:
        model, result = pair["id"], pair["comparison"]
        if pair["invalid"]:
            errors.extend(f"{model}: {e}" for e in pair["invalid"])
            continue
        if result["candidate"]["voice_target"] != target:
            errors.append(f"{model}: measured for another target")
        errors.extend(f"{model}: {b}" for b in result["canary"]["blockers"])
        if full:
            if "household" not in result["candidate"]["profiles"]:
                missing.append((model, "household"))
            errors.extend(f"{model}: {issue}" for issue in result["issues"]
                          if issue != "missing_household_profile")
    return present, estimate(policy, missing), errors


def verify_validation(repo, policy, receipt, evaluator):
    """Recompute the allowed paths and cached gates when the installer opens the receipt."""
    v = receipt["validation"]
    head, level = receipt["git_sha"], v["tier"]
    if type(level) is not int or level not in (1, 2, 3, 4):
        raise ValueError("unknown validation tier")
    if not isinstance(v["installed"], list) or not v["installed"]:
        raise ValueError("missing deployment bases")
    tier, changes, replayed, errors = scope(repo, policy, v["installed"], head, receipt["voice"]["reference"], level)
    if errors or tier > level or receipt["voice"]["replayed"] != replayed:
        raise ValueError("validation tier or comparison does not cover the installed builds")
    for name in additional_checks(changes, level, v.get("with_os")):
        if v.get(name) != "pass":
            raise ValueError(f"missing {name} checks")
    if level == 4 and (receipt.get("status") != "pass" or receipt.get("unmeasured_models")):
        raise ValueError("full qualification incomplete")
    if receipt.get("paid_plan") or receipt.get("hard_failures") != []:
        raise ValueError("unresolved checks")
    voice = receipt["voice"]
    if replayed or level == 4:
        selected = set(voice["models"])
        if (not selected or set(policy["D"]["MODELS"]) - selected != set(receipt["unmeasured_models"])
                or selected != {e["id"] for e in receipt["voice_evidence"]}):
            raise ValueError("provider coverage mismatch")
    cached = v["reused"]
    if not isinstance(cached, dict) or set(cached) - set(REUSABLE):
        raise ValueError("invalid reused checks")
    if sorted(v["executed"] + list(cached)) != sorted(receipt["checks"]):
        raise ValueError("check provenance incomplete")
    if cached:
        if current_inputs(repo, head, evaluator) != v["inputs"]:
            raise ValueError("local validation inputs changed")
        record = cache_record(repo, head, v["inputs"])
        if not record or record["checksum"] != v["checksum"]:
            raise ValueError("cannot verify cached results")
        if level != 1 and record["source"] != head:
            raise ValueError("only visual updates can reuse a different build")
        for g in record["gates"]:
            if cached.get(g["id"]) != record["source"] or receipt["checks"][g["id"]] != g["status"]:
                raise ValueError("cached check differs from original")
