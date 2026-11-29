#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera
# SPDX-FileCopyrightText: 2026 Guy Dahan
"""Character kit pipeline for Project Quack / Home Companion.

Handles:
  - Normalizing generated pose PNGs to exact 1024x1024 RGB on flat #03050d
  - Checking & aligning secondary poses to idle.png (<=2% height, <=1.5% feet)
  - Computing crop, optional crop_override, & mouth hitboxes automatically
  - Generating character.toml and validating against crates/character + rig rules
  - Installing validated BYOC kits to custom staging dirs (or allowlisted built-ins)
"""

from __future__ import annotations

import argparse
import json
import shutil
import sys
import tomllib
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple

import numpy as np
from PIL import Image

BG_HEX = "#03050d"
BG_RGB = np.array([3, 5, 13], dtype=np.uint8)
TARGET_SIZE = 1024
REQUIRED_POSES = ("idle", "listening", "thinking", "speaking", "error")
OPTIONAL_POSES = ("offline", "muted", "timer_finished", "sleeping", "music_pose")
RETIRED_PROPS = ("dnd", "music")
BUILTIN_CHARACTER_IDS = frozenset({"alfred", "bramble", "truffle", "tumble"})
VALID_LICENSES = ("CC0-1.0", "CC-BY-4.0", "CC-BY-SA-4.0")

PRESENCE_RANGES = {
    "adult": (140, 210, 180),
    "child": (50, 150, 72),
    "pet": (25, 160, 105),
    "extra": (100, 280, 195),
}


def repo_root() -> Path:
    return Path(__file__).resolve().parent.parent


def load_spec_member(spec_path: Optional[Path], char_id: str) -> Dict[str, Any]:
    """Load optional per-character metadata overrides from a JSON spec file."""
    if spec_path is None:
        return {}
    data = json.loads(spec_path.read_text(encoding="utf-8"))
    members = data.get("members") if isinstance(data, dict) else None
    if isinstance(members, dict) and isinstance(members.get(char_id), dict):
        return dict(members[char_id])
    return {}


def read_existing_toml(char_dir: Path) -> Dict[str, Any]:
    toml_path = char_dir / "character.toml"
    if not toml_path.is_file():
        return {}
    try:
        with toml_path.open("rb") as stream:
            return tomllib.load(stream)
    except (OSError, tomllib.TOMLDecodeError) as exc:
        raise ValueError(f"Cannot read existing character.toml: {exc}") from exc


def presence_defaults(
    char_dir: Path,
    role: Optional[str],
    height_cm: Optional[int],
    spec_member: Optional[Dict[str, Any]] = None,
) -> Tuple[str, int, Optional[float]]:
    """Resolve role, stage height, and any authored Sleep calibration."""
    existing_doc = read_existing_toml(char_dir)
    existing = existing_doc.get("presence", {}) if isinstance(existing_doc.get("presence"), dict) else {}
    spec = spec_member or {}

    resolved_role = role or spec.get("role") or existing.get("role", "adult")
    if not isinstance(resolved_role, str) or resolved_role not in PRESENCE_RANGES:
        raise ValueError("role must be one of: adult, child, pet, extra")
    low, high, default = PRESENCE_RANGES[resolved_role]

    if height_cm is None:
        cand = spec.get("height_cm") if "height_cm" in spec else existing.get("height_cm")
        resolved_height = (
            cand
            if isinstance(cand, int) and not isinstance(cand, bool) and low <= cand <= high
            else default
        )
    else:
        resolved_height = height_cm
    if isinstance(resolved_height, bool) or not isinstance(resolved_height, int) or not low <= resolved_height <= high:
        raise ValueError(f"height_cm for role '{resolved_role}' must be an integer from {low} to {high}")

    sleep_scale = spec.get("sleep_scale") if "sleep_scale" in spec else existing.get("sleep_scale")
    if sleep_scale is not None and (
        isinstance(sleep_scale, bool) or not isinstance(sleep_scale, (float, int)) or not 0 < sleep_scale <= 1
    ):
        raise ValueError("sleep_scale must be greater than zero and at most one")
    return resolved_role, resolved_height, None if sleep_scale is None else float(sleep_scale)


def load_rgb(path: Path) -> np.ndarray:
    img = Image.open(path)
    if img.mode == "RGBA":
        bg = Image.new("RGB", img.size, tuple(int(c) for c in BG_RGB))
        bg.paste(img, mask=img.split()[3])
        img = bg
    else:
        img = img.convert("RGB")
    if img.size != (TARGET_SIZE, TARGET_SIZE):
        img = img.resize((TARGET_SIZE, TARGET_SIZE), Image.Resampling.LANCZOS)
    return np.array(img, dtype=np.uint8)


def background_mask(arr: np.ndarray, tol: int = 18) -> np.ndarray:
    """Return boolean mask of foreground pixels (True = figure, False = bg)."""
    corners = np.concatenate(
        [
            arr[:24, :24].reshape(-1, 3),
            arr[:24, -24:].reshape(-1, 3),
            arr[-24:, :24].reshape(-1, 3),
            arr[-24:, -24:].reshape(-1, 3),
        ],
        axis=0,
    )
    corner_bg = np.median(corners, axis=0)

    dist_corner = np.max(np.abs(arr.astype(np.int16) - corner_bg.astype(np.int16)), axis=2)
    dist_target = np.max(np.abs(arr.astype(np.int16) - BG_RGB.astype(np.int16)), axis=2)
    is_bg = (dist_corner <= tol) | (dist_target <= tol)

    # Flood-fill from image borders so dark interior clothing is preserved.
    h, w = is_bg.shape
    visited = np.zeros((h, w), dtype=bool)
    stack: List[Tuple[int, int]] = []
    for x in range(w):
        if is_bg[0, x]:
            visited[0, x] = True
            stack.append((0, x))
        if is_bg[h - 1, x]:
            visited[h - 1, x] = True
            stack.append((h - 1, x))
    for y in range(h):
        if is_bg[y, 0] and not visited[y, 0]:
            visited[y, 0] = True
            stack.append((y, 0))
        if is_bg[y, w - 1] and not visited[y, w - 1]:
            visited[y, w - 1] = True
            stack.append((y, w - 1))

    while stack:
        cy, cx = stack.pop()
        for ny, nx in ((cy - 1, cx), (cy + 1, cx), (cy, cx - 1), (cy, cx + 1)):
            if 0 <= ny < h and 0 <= nx < w and not visited[ny, nx] and is_bg[ny, nx]:
                visited[ny, nx] = True
                stack.append((ny, nx))

    return ~visited


def snap_background(arr: np.ndarray, tol: int = 18) -> Tuple[np.ndarray, np.ndarray]:
    fg = background_mask(arr, tol=tol)
    out = arr.copy()
    out[~fg] = BG_RGB
    return out, fg


def figure_metrics(arr: np.ndarray, threshold: int = 24) -> Dict[str, float]:
    """Match crates/character/src/lib.rs::figure() exactly (threshold=24, lowest 12% midpoint)."""
    diff = np.max(np.abs(arr.astype(np.int16) - BG_RGB.astype(np.int16)), axis=2)
    mask = diff > threshold
    ys, xs = np.where(mask)
    if len(ys) == 0:
        raise ValueError("No foreground pixels detected")
    y0, y1 = int(ys.min()), int(ys.max())
    x0, x1 = int(xs.min()), int(xs.max())
    feet_from = y1 - (y1 - y0) * 12 // 100
    foot_xs = xs[ys >= feet_from]
    feet_x = (int(foot_xs.min()) + int(foot_xs.max())) / 2.0 if len(foot_xs) else (x0 + x1) / 2.0
    return {
        "x0": x0,
        "y0": y0,
        "x1": x1,
        "y1": y1,
        "width": x1 - x0 + 1,
        "height": y1 - y0,
        "feet_x": round(feet_x, 1),
        "feet_y": y1,
    }


def compute_crop(metrics: Dict[str, float], pad_x: int = 40) -> List[int]:
    x0 = max(0, int(metrics["x0"]) - pad_x)
    x1 = min(TARGET_SIZE, int(metrics["x1"]) + pad_x)
    min_w = 560
    if (x1 - x0) < min_w:
        mid = (x0 + x1) // 2
        x0 = max(0, mid - min_w // 2)
        x1 = min(TARGET_SIZE, x0 + min_w)
    return [x0, 0, x1, TARGET_SIZE]


def estimate_mouth_box(metrics: Dict[str, float], head_ratio: float = 0.14) -> List[int]:
    """Estimate default mouth double-tap hitbox (can be refined manually)."""
    cx = int((metrics["x0"] + metrics["x1"]) / 2)
    cy = int(metrics["y0"] + metrics["height"] * head_ratio)
    return [max(0, cx - 50), max(0, cy - 30), min(TARGET_SIZE, cx + 50), min(TARGET_SIZE, cy + 30)]


def align_pose_to_idle(
    pose_arr: np.ndarray,
    idle_metrics: Dict[str, float],
) -> np.ndarray:
    """Scale and translate a pose so its height and feet match idle.png exactly."""
    m = figure_metrics(pose_arr)
    scale = idle_metrics["height"] / max(1, m["height"])

    cropped = Image.fromarray(pose_arr[m["y0"] : m["y1"] + 1, m["x0"] : m["x1"] + 1])
    new_w = max(1, int(round(cropped.width * scale)))
    new_h = max(1, int(round(cropped.height * scale)))
    resized = cropped.resize((new_w, new_h), Image.Resampling.LANCZOS)

    rel_feet_x = (m["feet_x"] - m["x0"]) * scale
    dest_x = int(round(idle_metrics["feet_x"] - rel_feet_x))
    dest_y = int(round(idle_metrics["feet_y"] - new_h + 1))

    canvas = Image.new("RGB", (TARGET_SIZE, TARGET_SIZE), tuple(int(c) for c in BG_RGB))
    canvas.paste(resized, (dest_x, dest_y))
    return np.array(canvas, dtype=np.uint8)


def normalize_character(char_dir: Path, align_to_idle: bool = True) -> Dict[str, Any]:
    poses_dir = char_dir / "poses"
    report: Dict[str, Any] = {"character": char_dir.name, "poses": {}, "crop_override": {}}

    idle_raw = poses_dir / "idle_raw.png"
    idle_out = poses_dir / "idle.png"
    if idle_raw.exists():
        arr, _ = snap_background(load_rgb(idle_raw))
        Image.fromarray(arr).save(idle_out, format="PNG")
    elif idle_out.exists():
        arr, _ = snap_background(load_rgb(idle_out))
        Image.fromarray(arr).save(idle_out, format="PNG")
    else:
        raise FileNotFoundError(f"Missing idle.png or idle_raw.png in {poses_dir}")

    idle_metrics = figure_metrics(arr)
    report["poses"]["idle"] = idle_metrics
    idle_crop = compute_crop(idle_metrics)
    report["crop"] = idle_crop
    report["mouth"] = estimate_mouth_box(idle_metrics)

    for state in REQUIRED_POSES[1:] + OPTIONAL_POSES:
        raw_p = poses_dir / f"{state}_raw.png"
        out_p = poses_dir / f"{state}.png"
        src = raw_p if raw_p.exists() else (out_p if out_p.exists() else None)
        if src is None:
            continue
        arr, _ = snap_background(load_rgb(src))
        raw_m = figure_metrics(arr)
        is_different_scene = state == "offline" or (
            state in ("sleeping", "music_pose")
            and abs(raw_m["height"] / max(1, idle_metrics["height"]) - 1.0) > 0.15
        )
        if align_to_idle and not is_different_scene:
            arr = align_pose_to_idle(arr, idle_metrics)
            arr, _ = snap_background(arr)
        Image.fromarray(arr).save(out_p, format="PNG")
        m = figure_metrics(arr)
        # Wide stances (e.g. holding an instrument in music_pose) get a crop_override if they spill past idle crop.
        needs_crop_override = is_different_scene or (
            state == "music_pose" and (m["x0"] < idle_crop[0] or m["x1"] > idle_crop[2])
        )
        if needs_crop_override:
            report["crop_override"][state] = compute_crop(m)
        h_diff = abs(m["height"] - idle_metrics["height"]) / max(1, idle_metrics["height"]) * 100.0
        fx_diff = abs(m["feet_x"] - idle_metrics["feet_x"]) / TARGET_SIZE * 100.0
        fy_diff = abs(m["feet_y"] - idle_metrics["feet_y"]) / TARGET_SIZE * 100.0
        m["height_diff_pct"] = round(h_diff, 2)
        m["feet_x_diff_pct"] = round(fx_diff, 2)
        m["feet_y_diff_pct"] = round(fy_diff, 2)
        report["poses"][state] = m

    return report


def write_character_toml(
    char_dir: Path,
    char_id: str,
    name: str,
    crop: List[int],
    mouth: List[int],
    crop_override: Optional[Dict[str, List[int]]] = None,
    wake_word: Optional[str] = None,
    accent_idle: Optional[str] = None,
    voices: Optional[List[str]] = None,
    role: str = "adult",
    height_cm: int = 180,
    sleep_scale: Optional[float] = None,
    authors: Optional[List[str]] = None,
    license_id: str = "CC0-1.0",
    builtin: bool = False,
) -> Path:
    existing = read_existing_toml(char_dir)
    existing_colors = existing.get("colors", {}) if isinstance(existing.get("colors"), dict) else {}
    existing_voice = existing.get("voice", {}) if isinstance(existing.get("voice"), dict) else {}

    wake = wake_word or existing.get("wake_word") or f"Okay {name}"
    idle_col = accent_idle or existing_colors.get("idle") or "#5a6e8c"
    voice_list = voices or (existing_voice.get("prefer") if isinstance(existing_voice.get("prefer"), list) else None)
    resolved_authors = authors or (
        existing.get("authors")
        if isinstance(existing.get("authors"), list) and existing.get("authors")
        else (["Project Quack contributors"] if builtin else ["Custom"])
    )
    resolved_license = existing.get("license") if isinstance(existing.get("license"), str) else license_id
    if resolved_license not in VALID_LICENSES:
        resolved_license = "CC0-1.0"

    override_block = ""
    if crop_override:
        lines = ["", "[crop_override]"]
        for k, v in sorted(crop_override.items()):
            lines.append(f"{k} = {v}")
        override_block = "\n".join(lines) + "\n"

    voice_block = ""
    if voice_list:
        quoted = ", ".join(f'"{v}"' for v in voice_list)
        voice_block = f"\n[voice]\nprefer = [{quoted}]\n"

    authors_str = ", ".join(f'"{a}"' for a in resolved_authors)
    kind_label = "built-in" if builtin else "custom (BYOC)"
    toml_text = f"""# SPDX-License-Identifier: {resolved_license}
# Project Quack {kind_label} character kit: {name}

format = 1
id = "{char_id}"
name = "{name}"
license = "{resolved_license}"
authors = [{authors_str}]
languages = ["en"]
wake_word = "{wake}"

crop = {crop}
mouth = {mouth}
{override_block}
[colors]
background = "{BG_HEX}"
idle = "{idle_col}"
listening = "#28c8e6"
thinking = "#966ef0"
speaking = "#f5aa3c"
error = "#eb4646"

[phrases.en]
idle = "Say \\"{wake}\\""
listening = "I'm listening…"
thinking = "Let me think…"
error = "I didn't understand"
offline = "I'm on a break: I can't reach home"
{voice_block}
[presence]
role = "{role}"
height_cm = {height_cm}
"""
    if sleep_scale is not None:
        toml_text += f"sleep_scale = {sleep_scale}\n"
    out = char_dir / "character.toml"
    out.write_text(toml_text, encoding="utf-8")
    return out


def validate_character(char_dir: Path, *, installed: bool = False) -> Tuple[bool, List[str]]:
    errors: List[str] = []
    poses_dir = char_dir / "poses"
    for state in REQUIRED_POSES:
        p = poses_dir / f"{state}.png"
        if not p.exists():
            errors.append(f"Missing required pose: poses/{state}.png")

    toml_path = char_dir / "character.toml"
    doc: Dict[str, Any] = {}
    if not toml_path.exists():
        errors.append("Missing character.toml")
    else:
        try:
            with toml_path.open("rb") as f:
                doc = tomllib.load(f)
        except (OSError, tomllib.TOMLDecodeError) as exc:
            errors.append(f"Invalid character.toml: {exc}")

    if doc:
        if doc.get("format") != 1:
            errors.append(f"character.toml format must be 1, got {doc.get('format')!r}")
        if doc.get("id") != char_dir.name:
            errors.append(f"character.toml id {doc.get('id')!r} != dir {char_dir.name!r}")
        if doc.get("license") not in VALID_LICENSES:
            errors.append(f"character.toml license {doc.get('license')!r} not in {VALID_LICENSES}")
        pres = doc.get("presence")
        if not isinstance(pres, dict):
            errors.append("Missing [presence] table in character.toml")
        else:
            role = pres.get("role")
            height = pres.get("height_cm")
            if role not in PRESENCE_RANGES:
                errors.append(f"Invalid [presence].role: {role!r}")
            else:
                low, high, _ = PRESENCE_RANGES[role]
                if isinstance(height, bool) or not isinstance(height, int) or not low <= height <= high:
                    errors.append(f"Invalid [presence].height_cm for {role}: {height!r} (expected {low}..{high})")

    crop_overrides = set(doc.get("crop_override", {}).keys()) if isinstance(doc.get("crop_override"), dict) else set()

    idle_p = poses_dir / "idle.png"
    if idle_p.exists():
        idle_arr = load_rgb(idle_p)
        idle_m = figure_metrics(idle_arr)
        for state in REQUIRED_POSES[1:] + ("muted", "music_pose", "sleeping"):
            p = poses_dir / f"{state}.png"
            if not p.exists() or state in crop_overrides:
                continue
            arr = load_rgb(p)
            m = figure_metrics(arr)
            if abs(m["height"] - idle_m["height"]) / max(1, idle_m["height"]) > 0.02:
                errors.append(f"{state}: height diff > 2% ({m['height']} vs {idle_m['height']})")
            if abs(m["feet_x"] - idle_m["feet_x"]) / TARGET_SIZE > 0.015:
                errors.append(f"{state}: feet_x diff > 1.5%")
            if abs(m["feet_y"] - idle_m["feet_y"]) / TARGET_SIZE > 0.015:
                errors.append(f"{state}: feet_y diff > 1.5%")

    for prop in RETIRED_PROPS:
        if (poses_dir / f"{prop}.png").exists():
            errors.append(
                f"Retired floating prop poses/{prop}.png must be removed "
                f"(use poses/music_pose.png + rig/{{music,dnd}}.webp)"
            )

    if installed:
        raws = sorted(p.name for p in poses_dir.glob("*_raw.png")) if poses_dir.is_dir() else []
        if raws:
            errors.append(f"Unstripped raw source files in installed pack: {raws}")
        if (char_dir / "art").exists():
            errors.append("Unshipped art/ directory present in installed pack")
        legacy_personas = sorted(p.name for p in char_dir.glob("persona.*.md"))
        if legacy_personas:
            errors.append(
                f"Legacy localized persona files present in installed pack: {legacy_personas} "
                "(consolidate to a single persona.md with no language code)"
            )

    if (char_dir / "rig.json").is_file():
        import rig_character

        rig_ok, rig_errs = rig_character.validate_rig(char_dir)
        if not rig_ok:
            errors.extend(f"rig: {e}" for e in rig_errs)

    return (len(errors) == 0, errors)


def install_character(char_dir: Path, target_root: Path, *, builtin: bool = False) -> Path:
    char_id = char_dir.resolve().name
    oss_builtin_root = (repo_root() / "characters").resolve()
    resolved_target = oss_builtin_root if builtin else target_root.resolve()

    if resolved_target == oss_builtin_root and char_id not in BUILTIN_CHARACTER_IDS:
        raise ValueError(
            f"Refusing to install BYOC pack '{char_id}' into built-in OSS directory {oss_builtin_root}. "
            f"Allowed built-ins: {sorted(BUILTIN_CHARACTER_IDS)}. "
            "Install BYOC packs to a custom directory (e.g. --target-root out/characters or "
            "/var/lib/home-companion/packs/characters)."
        )

    ok, errs = validate_character(char_dir, installed=False)
    if not ok:
        raise ValueError("Validation failed:\n  " + "\n  ".join(errs))

    dest = resolved_target / char_id
    if dest.exists():
        shutil.rmtree(dest)
    dest.mkdir(parents=True)

    shutil.copy2(char_dir / "character.toml", dest / "character.toml")
    if (char_dir / "README.md").is_file():
        shutil.copy2(char_dir / "README.md", dest / "README.md")
    if (char_dir / "persona.md").is_file():
        shutil.copy2(char_dir / "persona.md", dest / "persona.md")
    elif (char_dir / "persona.en.md").is_file():
        shutil.copy2(char_dir / "persona.en.md", dest / "persona.md")

    (dest / "poses").mkdir()
    for p in sorted((char_dir / "poses").glob("*.png")):
        if p.name.endswith("_raw.png") or p.stem in RETIRED_PROPS:
            continue
        shutil.copy2(p, dest / "poses" / p.name)

    if (char_dir / "rig.json").is_file() and (char_dir / "rig").is_dir():
        shutil.copy2(char_dir / "rig.json", dest / "rig.json")
        shutil.copytree(char_dir / "rig", dest / "rig")

    ok_post, errs_post = validate_character(dest, installed=True)
    if not ok_post:
        raise ValueError("Post-install validation failed:\n  " + "\n  ".join(errs_post))
    return dest


def main() -> int:
    parser = argparse.ArgumentParser(description="Project Quack character kit builder & validator")
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_norm = sub.add_parser("normalize", help="Normalize raw poses to 1024x1024 #03050d and compute crop")
    p_norm.add_argument("char_dir", type=Path)
    p_norm.add_argument("--write-toml", action="store_true")
    p_norm.add_argument("--name", type=str, default=None)
    p_norm.add_argument("--role", choices=tuple(PRESENCE_RANGES), default=None)
    p_norm.add_argument("--height-cm", type=int, default=None)
    p_norm.add_argument("--wake-word", type=str, default=None)
    p_norm.add_argument("--accent-idle", type=str, default=None)
    p_norm.add_argument("--voices", type=str, default=None, help="Comma-separated preferred voice IDs")
    p_norm.add_argument("--author", action="append", default=None)
    p_norm.add_argument("--builtin", action="store_true", help="Write built-in OSS character.toml metadata")
    p_norm.add_argument("--spec", type=Path, default=None, help="Optional JSON spec with per-character metadata")

    p_rig = sub.add_parser("rig", help="Pack Streaming Transparent WebP & Animated WebP kit (rig.json + rig/*.webp)")
    p_rig.add_argument("char_dir", type=Path)
    p_rig.add_argument("--anim", action="append", default=[], help="Optional clip=source animation spec")
    p_rig.add_argument("--spec", type=Path, default=None, help="Optional JSON spec with stage_height overrides")
    p_rig.add_argument("--stage-height", type=int, default=None)
    p_rig.add_argument("--quality", type=int, default=88)
    p_rig.add_argument("--max-kb", type=int, default=280)

    p_val = sub.add_parser("validate", help="Validate a character kit against crates/character + rig rules")
    p_val.add_argument("char_dir", type=Path)
    p_val.add_argument("--installed", action="store_true", help="Also reject *_raw.png and unshipped art/ files")

    p_inst = sub.add_parser(
        "install",
        help="Install a validated character kit to a BYOC target root (default: out/characters) or --builtin",
    )
    p_inst.add_argument("char_dir", type=Path)
    p_inst.add_argument(
        "--target-root",
        type=Path,
        default=Path("out/characters"),
        help="Destination directory for BYOC packs (default: out/characters)",
    )
    p_inst.add_argument(
        "--builtin",
        action="store_true",
        help="Install into repo characters/ (allowlisted built-in OSS IDs only)",
    )

    args = parser.parse_args()

    if args.cmd == "rig":
        import rig_character

        rig_character.pack_rig(
            args.char_dir,
            anim_specs=args.anim,
            spec_path=args.spec,
            stage_height=args.stage_height,
            quality=args.quality,
            max_kb=args.max_kb,
        )
        ok, errs, st = rig_character.inspect_rig_stats(args.char_dir)
        if not ok:
            for e in errs:
                print(f"FAIL: {e}", file=sys.stderr)
            return 1
        disk_kb = st["total_disk_bytes"] / 1024.0
        ram_kb = st["est_active_ram_bytes"] / 1024.0
        print(
            f"OK: packed Streaming Transparent WebP rig for {args.char_dir.name} "
            f"({disk_kb:.1f} KB disk, {ram_kb:.1f} KB active RAM, {args.char_dir / 'rig.json'})"
        )
        return 0

    if args.cmd == "normalize":
        if (args.role is not None or args.height_cm is not None) and not args.write_toml:
            parser.error("--role and --height-cm require --write-toml")
        char_id = args.char_dir.resolve().name
        spec_member = load_spec_member(args.spec, char_id)
        presence = None
        if args.write_toml:
            try:
                presence = presence_defaults(args.char_dir, args.role, args.height_cm, spec_member)
            except ValueError as exc:
                parser.error(str(exc))
        report = normalize_character(args.char_dir)
        if args.write_toml:
            assert presence is not None
            name = args.name or spec_member.get("name") or char_id.capitalize()
            role, height_cm, sleep_scale = presence
            voices = (
                [v.strip() for v in args.voices.split(",") if v.strip()]
                if args.voices
                else spec_member.get("voices")
            )
            write_character_toml(
                args.char_dir,
                char_id=char_id,
                name=str(name),
                crop=report["crop"],
                mouth=report["mouth"],
                crop_override=report.get("crop_override") or None,
                wake_word=args.wake_word or spec_member.get("wake_word"),
                accent_idle=args.accent_idle or spec_member.get("accent_idle"),
                voices=voices,
                role=role,
                height_cm=height_cm,
                sleep_scale=sleep_scale,
                authors=args.author,
                builtin=args.builtin,
            )
        print(json.dumps(report, indent=2))
        return 0

    if args.cmd == "validate":
        ok, errs = validate_character(args.char_dir, installed=args.installed)
        if ok:
            print(f"OK: {args.char_dir.name} passes all checks")
            return 0
        for e in errs:
            print(f"FAIL: {e}", file=sys.stderr)
        return 1

    if args.cmd == "install":
        try:
            dest = install_character(args.char_dir, args.target_root, builtin=args.builtin)
        except ValueError as exc:
            print(f"FAIL: {exc}", file=sys.stderr)
            return 1
        print(f"Installed {args.char_dir.resolve().name} -> {dest}")
        return 0

    return 1


if __name__ == "__main__":
    raise SystemExit(main())
