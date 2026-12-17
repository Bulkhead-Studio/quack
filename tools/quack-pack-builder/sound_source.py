# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera

"""Screen public recording metadata before retrieving, reusing, or packaging a take.
A preview can have a generic name even when the original is a dictionary entry.
Use only the standard library so release checks need no credentials or extra tools.
"""

import hashlib
from pathlib import Path
import re
from urllib.parse import unquote

_SOURCE = re.compile(
    r"pronunci|prononciation|wiktionary|lingua[-_ ]?libre|aussprache|произношен|uitspraak|הגייה"
    r"|spoken[-_ ](?:by|word)|human[-_ ]speech|voice[-_ ]?over|audiobook", re.I,
)
_HASHES = {line.split()[0] for line in (
    Path(__file__).resolve().parents[2] / "crates/quack-agent/assets/sounds/spoken.sha256"
).read_text().splitlines() if line}


_LANGUAGE = re.compile(
    r"^\s*(?:file:)?\s*(?!hi[-_]hat|lo[-_]fi|wi-fi|cc-by)(?:[a-z]{2}[-_](?!\d)|ll[-_]q)", re.I,
)


def pronunciation(value: str) -> bool:
    text = unquote(value).lower()
    if _SOURCE.search(text):
        return True
    path, *parts = re.split(r"[?#]", text)
    names = [segment.rsplit(":", 1)[-1] for segment in path.split("/")]
    if _LANGUAGE.match(names[-1]) or any(
        _LANGUAGE.match(n) for n in names if n.endswith((".ogg", ".opus", ".oga", ".wav", ".mp3", ".flac"))
    ):
        return True
    for part in parts:
        for param in part.split("&"):
            key, _, val = param.partition("=")
            if (key in {"title", "filename", "file"} or val.startswith("file:")) and _LANGUAGE.match(val):
                return True
    return False


def known_spoken(raw: bytes) -> bool:
    return len(raw) in (16141, 105884) and hashlib.sha256(raw).hexdigest() in _HASHES


def spoken_recording(item: dict, path: Path | None = None) -> bool:
    fields = [item.get(k) for k in (
        "name", "title", "url", "source_url", "foreign_landing_url", "descriptionurl",
        "description", "provenance", "file", "path", "source",
    )]
    fields.extend(alt.get("url") for alt in (item.get("alt_files") or []) if isinstance(alt, dict))
    if isinstance(item.get("previews"), dict):
        fields.extend(item["previews"].values())
    for tag in item.get("tags") or []:
        name = str(tag.get("name") if isinstance(tag, dict) else tag).strip()
        if name.lower() in ("spoken", "voice", "speech", "narration", "dictionary", "interview", "podcast"):
            return True
        fields.append(name)
    if any(pronunciation(v) for v in fields if isinstance(v, str)):
        return True
    if str(item.get("sha256", "")).lower() in _HASHES:
        return True
    return bool(path and path.is_file() and path.stat().st_size in (16141, 105884)
                and known_spoken(path.read_bytes()))
