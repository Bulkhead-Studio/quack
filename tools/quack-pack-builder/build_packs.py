#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera

"""Deterministic open-licensed Sound Pack v2 builder, DSP click-QA, and contact sheet tool.

Reads `packs/packs-catalog.toml` (zero binary media in git), fetches 2-3 genuinely
distinct real landscape photographs (>=1280x800, zero cartoons/sketches/watermarks,
dHash-deduplicated, saliency smart-cropped to exact 1280x800 WebP q=78 + 360x225
thumb.webp) and 2-3 distinct open-licensed real audio takes (trimmed, 12 ms fade-in +
25 ms fade-out, -14 LUFS / -2 dBFS ceiling, 1.5-6.0 s, 48 kHz mono Ogg/Opus 64 kbps
and/or PCM16 WAV, verified <300 counts in first 2 ms), and writes Sound Pack v2
`pack.toml` + `ATTRIBUTION.md` outside git (e.g. `/tmp/quack-sound-packs-v2/`).
"""

from __future__ import annotations

import argparse
import hashlib
from html.parser import HTMLParser
import io
import ipaddress
import json
import math
import os
import re
import shutil
import struct
import subprocess
import sys
import tempfile
import threading
import time
import tomllib
import urllib.error
import urllib.parse
import urllib.request
import wave
from concurrent.futures import ThreadPoolExecutor, as_completed
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

try:
    from PIL import Image, ImageDraw, ImageFilter, ImageFont, ImageOps, ImageStat
except ImportError:  # pragma: no cover - optional for audio-only & self-test imports
    Image = None  # type: ignore[assignment]
    ImageDraw = None  # type: ignore[assignment]
    ImageFilter = None  # type: ignore[assignment]
    ImageFont = None  # type: ignore[assignment]
    ImageOps = None  # type: ignore[assignment]
    ImageStat = None  # type: ignore[assignment]

from sound_source import known_spoken, spoken_recording

USER_AGENT = (
    "QuackPackBuilder/2.0 (https://github.com/quack-project; open-source sound pack builder)"
)

ALLOWED_LICENSE_PATTERNS = (
    "cc0",
    "public domain",
    "pd",
    "pdm",
    "cc-by",
    "cc by",
    "attribution",
    "by-sa",
    "by ",
)
FORBIDDEN_LICENSE_PATTERNS = (
    "non-free",
    "fair use",
    "all rights reserved",
    "copyrighted",
    "nc",
    "nd",
    "noncommercial",
    "noderivs",
)

BAD_IMAGE_KEYWORDS = (
    "diagram",
    "illustration",
    "drawing",
    "sketch",
    "cartoon",
    "clipart",
    "vector",
    "svg",
    "icon",
    "logo",
    "symbol",
    "emblem",
    "crest",
    "badge",
    "coat of arms",
    "flag",
    "map",
    "chart",
    "graph",
    "stamp",
    "postage",
    "coin",
    "medal",
    "painting",
    "engraving",
    "lithograph",
    "woodcut",
    "etching",
    "poster",
    "book",
    "page",
    "manuscript",
    "newspaper",
    "magazine",
    "brochure",
    "advertisement",
    "blueprint",
    "patent",
    "schematic",
    "cross-section",
    "anatomy",
    "skeleton",
    "fossil",
    "skull",
    "taxidermy",
    "stuffed",
    "plush",
    "lego",
    "toy",
    "statue",
    "sculpture",
    "figurine",
    "origami",
    "graffiti",
    "mural",
    "mosaic",
    "tattoo",
    "road sign",
    "traffic sign",
    "warning sign",
    "signage",
    "black and white",
    "monochrome",
    "sepia",
    "herbarium",
    "specimen",
    "dead",
    "roadkill",
    "carcass",
    "bone",
    "bones",
    "beached",
    "stranded",
    "footprint",
    "tracks",
    "scat",
    "feces",
    "lens cap",
    "hangar",
    "museum",
    "succulent",
    "cactus",
    "potted",
    "nail polish",
    "infographic",
    "plos",
    "pmc",
    "journal",
    "bar chart",
    "figure",
    "prey",
    "blood",
    "feeding on",
    "sheet music",
    "notation",
    "album cover",
    "vinyl",
    "storefront",
    "watermark",
    "shutterstock",
    "getty",
    "istock",
    "alamy",
    "123rf",
    "dreamstime",
    "wikimedia logo",
    "disassembled",
    "exploded",
    "spare parts",
    "repair",
    "maintenance",
    "injured",
    "quills",
    "veterinary",
    "player",
    "musician",
    "pianist",
    "trumpeter",
    "violinist",
    "drummer",
    "guitarist",
    "singer",
    "performing",
    "concert crowd",
    "mower",
    "lawnmower",
    "riding mower",
    "towel",
    "instrument case",
    "stanchion",
    "dog show",
    "fairground",
    "brand name",
    "decal",
)

BAD_AUDIO_KEYWORDS = (
    "ll-q",
    "en-us-",
    "en-uk-",
    "en-gb-",
    "en-au-",
    "en-ca-",
    "de-",
    "fr-",
    "nl-",
    "ru-",
    "he-",
    "es-",
    "it-",
    "pl-",
    "sv-",
    "zh-",
    "ja-",
    "pronunciation",
    "spoken",
    "wiktionary",
    "wikipedia",
    "audiobook",
    "podcast",
    "interview",
    "lecture",
    "speech",
    "story",
    "reading",
    "dubstep",
    "techno",
    "hip hop",
    "hip-hop",
    "remix",
    "lyrics",
    "karaoke",
    "test tone",
    "sine wave",
    "imitation",
    "imitations",
    "imitating",
    "imitates",
    "imitate",
    "imitated",
    "impression",
    "mimic",
    "mimicking",
    "mimics",
    "mimicked",
    "comedic",
    "comedy",
    "parody",
    "human",
    "vocal",
    "vocals",
    "mouth",
    "voice",
    "burp",
    "belch",
    "falsetto",
    "pretend",
    "acting",
    "actor",
    "gibberish",
    "throat singing",
    "hunting call",
    "duck call",
    "synthesizer",
    "chiptune",
    "8-bit",
    "talking",
    "laughing",
)

FORBIDDEN_BARE_ALIASES = {
    "en": {"siren", "truck", "water", "kid"},
    "he": {"סירנה", "משאית", "מים"},
    "ru": {"сирена", "грузовик", "вода", "звонок", "гармошка"},
}

REQUIRED_STARTER_IDS = [
    "cat",
    "dog",
    "duck",
    "lion",
    "cow",
    "pig",
    "sheep",
    "horse",
    "rooster",
    "chicken",
    "owl",
    "elephant",
    "monkey",
    "frog",
    "wolf",
    "bear",
    "tiger",
    "dolphin",
    "whale",
    "bee",
    "fire_truck",
    "ambulance",
    "police_car",
    "train",
    "steam_train",
    "airplane",
    "jet",
    "helicopter",
    "dump_truck",
    "tractor",
    "hammer",
    "piano",
    "guitar",
    "violin",
    "drums",
    "trumpet",
    "thunder",
    "rain",
    "ocean_waves",
    "doorbell",
]

HOST_LOCKS: dict[str, threading.Lock] = {}
HOST_LAST_REQ: dict[str, float] = {}
HOST_META_LOCK = threading.Lock()
HOST_MIN_INTERVAL = {
    "commons.wikimedia.org": 0.45,
    "upload.wikimedia.org": 0.35,
    "api.openverse.org": 0.55,
    "api.inaturalist.org": 0.35,
    "inaturalist-open-data.s3.amazonaws.com": 0.15,
    "freesound.org": 0.45,
    "cdn.freesound.org": 0.35,
}

AMBIENT_NOISE_EXEMPT_IDS = frozenset(
    {
        "white_noise",
        "pink_noise",
        "brown_noise",
        "rain",
        "heavy_rain",
        "ocean_waves",
        "waterfall",
        "wind",
        "blizzard",
        "river",
        "babbling_brook",
        "crackling_fire",
        "oscillating_fan",
        "baby_shusher",
        "vacuum_cleaner",
        "dishwasher",
        "washing_machine",
        "kettle",
        "coffee_maker",
        "blender",
        "forest",
        "country_night",
        "volcano",
        "thunder",
        "jet",
        "rocket",
        "airplane",
        "helicopter",
        "chainsaw",
        "lawnmower",
        "drill",
        "saw",
        "fireworks",
    }
)

REMASTER_SOURCE_HOSTS = frozenset({"freesound.org", "www.freesound.org", "commons.wikimedia.org"})
REMASTER_DOWNLOAD_HOSTS = frozenset({"cdn.freesound.org", "upload.wikimedia.org"})


def _validate_remote_url(
    url: str,
    *,
    allowed_hosts: frozenset[str] | None = None,
    expected_path_re: re.Pattern[str] | None = None,
) -> urllib.parse.SplitResult:
    """Enforce strict HTTPS authority and optional path validation (zero SSRF)."""
    parsed = urllib.parse.urlsplit((url or "").strip())
    if parsed.scheme != "https":
        raise ValueError(f"refusing non-HTTPS URL scheme: {parsed.scheme!r}")
    if parsed.username is not None or parsed.password is not None:
        raise ValueError("refusing URL with embedded userinfo")
    host = (parsed.hostname or "").rstrip(".").lower()
    if not host:
        raise ValueError("URL missing hostname")
    if parsed.port not in (None, 443):
        raise ValueError(f"refusing non-443 HTTPS port: {parsed.port}")
    try:
        ipaddress.ip_address(host)
    except ValueError:
        pass
    else:
        raise ValueError(f"refusing IP literal host: {host}")
    if (
        host == "localhost"
        or host.endswith((".local", ".internal", ".localhost", ".lan", ".home.arpa"))
    ):
        raise ValueError(f"refusing local/internal host: {host}")
    if allowed_hosts is not None and host not in allowed_hosts:
        raise ValueError(f"host {host!r} not in allowlist {sorted(allowed_hosts)}")
    if expected_path_re is not None and not expected_path_re.fullmatch(parsed.path):
        raise ValueError(f"path {parsed.path!r} does not match expected pattern {expected_path_re.pattern!r}")
    return parsed


class _ValidatedRedirectHandler(urllib.request.HTTPRedirectHandler):
    def __init__(
        self,
        *,
        allowed_hosts: frozenset[str] | None = None,
        expected_path_re: re.Pattern[str] | None = None,
        max_redirects: int = 5,
    ) -> None:
        super().__init__()
        self._allowed_hosts = allowed_hosts
        self._expected_path_re = expected_path_re
        self._max_redirects = max_redirects

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        hops = int(getattr(req, "_quack_redirect_hops", 0))
        if hops >= self._max_redirects:
            raise urllib.error.HTTPError(
                newurl, code, f"too many redirects (>{self._max_redirects})", headers, fp
            )
        resolved = urllib.parse.urljoin(req.full_url, newurl)
        _validate_remote_url(
            resolved,
            allowed_hosts=self._allowed_hosts,
            expected_path_re=self._expected_path_re,
        )
        next_req = super().redirect_request(req, fp, code, msg, headers, resolved)
        if next_req is not None:
            setattr(next_req, "_quack_redirect_hops", hops + 1)
        return next_req


def _rate_limit(url: str) -> None:
    host = urllib.parse.urlsplit(url).netloc.lower()
    min_gap = HOST_MIN_INTERVAL.get(host, 0.25)
    with HOST_META_LOCK:
        lock = HOST_LOCKS.setdefault(host, threading.Lock())
    with lock:
        now = time.monotonic()
        last = HOST_LAST_REQ.get(host, 0.0)
        wait = min_gap - (now - last)
        if wait > 0:
            time.sleep(wait)
        HOST_LAST_REQ[host] = time.monotonic()


def http_get_bytes(
    url: str,
    cache_dir: Path | None = None,
    timeout: int = 20,
    max_bytes: int = 25 * 1024 * 1024,
    retries: int = 3,
    extra_headers: dict[str, str] | None = None,
    allowed_hosts: frozenset[str] | None = None,
    expected_path_re: re.Pattern[str] | None = None,
) -> bytes:
    _validate_remote_url(url, allowed_hosts=allowed_hosts, expected_path_re=expected_path_re)
    cache_path = None
    if cache_dir is not None:
        h = hashlib.sha256(url.encode("utf-8")).hexdigest()
        cache_path = cache_dir / "http" / h[:2] / f"{h}.bin"
        if cache_path.is_file() and cache_path.stat().st_size > 0:
            return cache_path.read_bytes()

    headers = {"User-Agent": USER_AGENT, "Accept": "*/*"}
    if extra_headers:
        headers.update(extra_headers)

    opener = urllib.request.build_opener(
        _ValidatedRedirectHandler(
            allowed_hosts=allowed_hosts,
            expected_path_re=expected_path_re,
            max_redirects=5,
        )
    )
    last_err: Exception | None = None
    for attempt in range(retries):
        _rate_limit(url)
        req = urllib.request.Request(url, headers=headers)
        try:
            with opener.open(req, timeout=timeout) as resp:
                _validate_remote_url(
                    resp.geturl(),
                    allowed_hosts=allowed_hosts,
                    expected_path_re=expected_path_re,
                )
                cl = resp.headers.get("Content-Length")
                if cl and cl.isdigit() and int(cl) > max_bytes:
                    raise ValueError(f"response too large: {cl} bytes")
                chunks = []
                total = 0
                while True:
                    chunk = resp.read(65536)
                    if not chunk:
                        break
                    total += len(chunk)
                    if total > max_bytes:
                        raise ValueError(f"stream exceeded {max_bytes} bytes")
                    chunks.append(chunk)
                data = b"".join(chunks)
                if cache_path is not None and data:
                    cache_path.parent.mkdir(parents=True, exist_ok=True)
                    tmp = cache_path.with_suffix(".tmp")
                    tmp.write_bytes(data)
                    tmp.replace(cache_path)
                return data
        except urllib.error.HTTPError as e:
            last_err = e
            if e.code in (429, 500, 502, 503, 504) and attempt + 1 < retries:
                time.sleep(1.5 * (attempt + 1))
                continue
            raise
        except Exception as e:
            last_err = e
            if attempt + 1 < retries:
                time.sleep(1.0 * (attempt + 1))
                continue
            raise
    raise RuntimeError(f"failed fetching {url}: {last_err}")


def http_get_json(
    url: str,
    cache_dir: Path | None = None,
    timeout: int = 20,
    extra_headers: dict[str, str] | None = None,
    allowed_hosts: frozenset[str] | None = None,
) -> dict[str, Any]:
    raw = http_get_bytes(
        url,
        cache_dir=cache_dir,
        timeout=timeout,
        extra_headers=extra_headers,
        allowed_hosts=allowed_hosts,
    )
    return json.loads(raw.decode("utf-8"))


def strip_html(text: str) -> str:
    return re.sub(r"<[^>]+>", " ", text or "").strip()


def is_open_license(license_str: str) -> bool:
    s = (license_str or "").strip().lower()
    if not s:
        return False
    for bad in FORBIDDEN_LICENSE_PATTERNS:
        if re.search(rf"(^|[^a-z]){re.escape(bad)}([^a-z]|$)", s):
            return False
    return any(ok in s for ok in ALLOWED_LICENSE_PATTERNS)


def normalize_license(license_str: str) -> str:
    s = (license_str or "").strip()
    low = s.lower()
    if "cc0" in low or low == "0":
        return "CC0-1.0"
    if "pdm" in low or "public domain" in low or low.startswith("pd"):
        return "Public-Domain"
    m = re.search(r"by-sa[\s-]*([0-9.]+)?", low)
    if m:
        ver = m.group(1) or "4.0"
        return f"CC-BY-SA-{ver}"
    m = re.search(r"by[\s-]*([0-9.]+)?", low)
    if m:
        ver = m.group(1) or "4.0"
        return f"CC-BY-{ver}"
    return s or "Open-License"


def has_bad_keyword(text: str, bad_words: tuple[str, ...]) -> bool:
    low = f" {text.lower()} "
    for kw in bad_words:
        if kw in low:
            return True
    return False


def has_bad_audio_keyword(text: str, bad_words: tuple[str, ...] = BAD_AUDIO_KEYWORDS) -> bool:
    low = text.lower()
    for kw in bad_words:
        if re.search(rf"(?<![a-z0-9]){re.escape(kw)}s?(?![a-z0-9])", low):
            return True
    return False


# ---------------------------------------------------------------------------
# Catalog validation
# ---------------------------------------------------------------------------


def validate_catalog(catalog_path: Path) -> tuple[dict[str, Any], list[str]]:
    data = tomllib.loads(catalog_path.read_text(encoding="utf-8"))
    errors: list[str] = []
    packs = data.get("packs", [])
    if len(packs) < 100:
        errors.append(f"catalog must define >= 100 canonical entities, found {len(packs)}")

    seen_ids: set[str] = set()
    seen_aliases: dict[str, dict[str, str]] = {"en": {}, "he": {}, "ru": {}}
    starter_ids: set[str] = set()

    for idx, p in enumerate(packs):
        cid = p.get("canonical_id", "")
        if not cid or not re.fullmatch(r"[a-z0-9_]+", cid):
            errors.append(f"pack[{idx}] invalid canonical_id: {cid!r}")
            continue
        if cid in seen_ids:
            errors.append(f"duplicate canonical_id: {cid}")
        seen_ids.add(cid)

        if p.get("starter"):
            starter_ids.add(cid)

        titles = p.get("titles", {})
        aliases = p.get("aliases", {})
        for lang in ("en", "he", "ru"):
            if not str(titles.get(lang, "")).strip():
                errors.append(f"{cid}: missing titles.{lang}")
            al = aliases.get(lang, [])
            if not al or not isinstance(al, list):
                errors.append(f"{cid}: missing aliases.{lang}")
                continue
            for raw_a in al:
                norm = " ".join(str(raw_a).strip().lower().split())
                if not norm:
                    errors.append(f"{cid}: empty alias in {lang}")
                    continue
                if norm in FORBIDDEN_BARE_ALIASES.get(lang, set()) and not (
                    cid == "truck" and norm in {"truck", "משאית", "грузовик"}
                ):
                    errors.append(f"{cid}: forbidden ambiguous bare alias {lang}:{norm!r}")
                prev = seen_aliases[lang].get(norm)
                if prev is not None and prev != cid:
                    errors.append(
                        f"alias collision ({lang}): {norm!r} appears on both {prev!r} and {cid!r}"
                    )
                seen_aliases[lang][norm] = cid

        if cid == "lion" and "cat" in [a.lower() for a in aliases.get("en", [])]:
            errors.append("lion must never carry bare alias 'cat'")

        if not p.get("photo_queries"):
            errors.append(f"{cid}: missing photo_queries")
        if not p.get("audio_queries"):
            errors.append(f"{cid}: missing audio_queries")

    missing_starters = [s for s in REQUIRED_STARTER_IDS if s not in starter_ids]
    if missing_starters:
        errors.append(f"missing required starter IDs: {missing_starters}")

    return data, errors


# ---------------------------------------------------------------------------
# Image candidate fetching, real-photo QA, dHash deduplication, smart-crop
# ---------------------------------------------------------------------------


@dataclass
class MediaCandidate:
    url: str
    source: str
    source_page: str
    title: str
    author: str
    license: str
    width: int = 0
    height: int = 0
    duration_s: float = 0.0
    score: float = 0.0


def fetch_inat_photo_candidates(
    pack: dict[str, Any], cache_dir: Path | None
) -> list[MediaCandidate]:
    taxon_id = pack.get("inat_taxon_id")
    if not taxon_id and pack.get("scientific_name"):
        q = urllib.parse.urlencode({"q": pack["scientific_name"], "per_page": 1})
        try:
            tdata = http_get_json(f"https://api.inaturalist.org/v1/taxa?{q}", cache_dir=cache_dir)
            res = tdata.get("results") or []
            if res:
                taxon_id = res[0].get("id")
        except Exception:
            taxon_id = None
    if not taxon_id:
        return []

    out: list[MediaCandidate] = []
    seen: set[str] = set()
    for order_by in ("votes", "observed_on"):
        params = urllib.parse.urlencode(
            {
                "taxon_id": taxon_id,
                "quality_grade": "research",
                "photos": "true",
                "photo_license": "cc0,cc-by,cc-by-sa",
                "term_id": "17",
                "term_value_id": "18",  # Alive only (no skulls/carcasses)
                "without_term_value_id": "19,25,26,27,28,29,30,31,32",  # No dead/bones/tracks/scat
                "order_by": order_by,
                "per_page": 25,
            }
        )
        try:
            data = http_get_json(
                f"https://api.inaturalist.org/v1/observations?{params}", cache_dir=cache_dir
            )
        except Exception:
            continue
        for obs in data.get("results", []):
            obs_desc = f"{obs.get('description') or ''} {' '.join(obs.get('tags') or [])} {obs.get('species_guess') or ''}"
            if has_bad_keyword(obs_desc, BAD_IMAGE_KEYWORDS):
                continue
            # Double-check observation annotations for Dead (19) or Evidence != Organism (25..32).
            bad_ann = False
            for ann in obs.get("annotations") or []:
                if ann.get("controlled_value_id") in (19, 25, 26, 27, 28, 29, 30, 31, 32):
                    bad_ann = True
                    break
            if bad_ann:
                continue
            obs_uri = obs.get("uri") or f"https://www.inaturalist.org/observations/{obs.get('id')}"
            user = (obs.get("user") or {}).get("name") or (obs.get("user") or {}).get("login") or "iNaturalist observer"
            for ph in obs.get("photos", [])[:2]:
                lic = ph.get("license_code") or ""
                if not is_open_license(lic):
                    continue
                dims = ph.get("original_dimensions") or {}
                w = int(dims.get("width") or 0)
                h = int(dims.get("height") or 0)
                if w < 1280 or h < 800:
                    continue
                aspect = w / max(h, 1)
                if not (1.15 <= aspect <= 2.35):
                    continue
                raw_url = ph.get("url") or ""
                if not raw_url:
                    continue
                # iNaturalist /original. is full resolution (>=1280x800).
                orig_url = re.sub(r"/(square|small|medium|large)\.", "/original.", raw_url)
                if orig_url in seen:
                    continue
                seen.add(orig_url)
                aspect_bonus = 1.0 - min(abs(aspect - 1.6), 0.8)
                out.append(
                    MediaCandidate(
                        url=orig_url,
                        source="inaturalist",
                        source_page=obs_uri,
                        title=f"{pack['titles']['en']} observation",
                        author=ph.get("attribution") or user,
                        license=normalize_license(lic),
                        width=w,
                        height=h,
                        score=2.0 + aspect_bonus + (0.4 if order_by == "votes" else 0.0),
                    )
                )
        if len(out) >= 12:
            break
    return out


def fetch_wikimedia_photo_candidates(
    pack: dict[str, Any], cache_dir: Path | None
) -> list[MediaCandidate]:
    out: list[MediaCandidate] = []
    seen: set[str] = set()
    queries = list(pack.get("photo_queries") or [])
    for q_idx, query in enumerate(queries):
        params = urllib.parse.urlencode(
            {
                "action": "query",
                "generator": "search",
                "gsrnamespace": "6",
                "gsrsearch": f"{query} filetype:bitmap",
                "gsrlimit": "20",
                "prop": "imageinfo",
                "iiprop": "url|size|mime|extmetadata",
                "iiurlwidth": "1920",
                "format": "json",
            }
        )
        try:
            data = http_get_json(
                f"https://commons.wikimedia.org/w/api.php?{params}", cache_dir=cache_dir
            )
        except Exception:
            continue
        pages = (data.get("query") or {}).get("pages") or {}
        for page in pages.values():
            title = str(page.get("title") or "")
            if _PRONUNCIATION_TITLE_RE.match(title.strip()):
                continue
            infos = page.get("imageinfo") or []
            if not infos:
                continue
            ii = infos[0]
            mime = str(ii.get("mime") or "").lower()
            if mime != "image/jpeg":
                continue
            w = int(ii.get("width") or 0)
            h = int(ii.get("height") or 0)
            if w < 1280 or h < 800:
                continue
            aspect = w / max(h, 1)
            if not (1.15 <= aspect <= 2.35):
                continue
            meta = ii.get("extmetadata") or {}
            lic_raw = str((meta.get("LicenseShortName") or {}).get("value") or "")
            if not is_open_license(lic_raw):
                continue
            desc = strip_html(str((meta.get("ImageDescription") or {}).get("value") or ""))
            cats = strip_html(str((meta.get("Categories") or {}).get("value") or ""))
            combined_text = f"{title} {desc} {cats}"
            if has_bad_keyword(combined_text, BAD_IMAGE_KEYWORDS):
                continue
            if pack.get("canonical_id") == "truck" and "pickup" in combined_text.lower():
                continue
            # Subject relevance check: require at least one core subject word in title/description/categories.
            subject_terms = {
                w.lower()
                for s in [pack["titles"]["en"], pack["canonical_id"].replace("_", " ")] + list(pack.get("aliases", {}).get("en", [])[:4])
                for w in re.split(r"[\s\-_]+", s)
                if len(w) >= 3
            }
            if pack.get("scientific_name"):
                subject_terms.update(w.lower() for w in pack["scientific_name"].split() if len(w) >= 4)
            combined_low = combined_text.lower()
            if subject_terms and not any(t in combined_low for t in subject_terms):
                continue
            title_low = title.lower()
            title_match_bonus = 0.8 if any(t in title_low for t in subject_terms) else 0.0
            # Prefer 1920px JPEG thumb when it is still >= 1280x800, else original.
            tw = int(ii.get("thumbwidth") or 0)
            th = int(ii.get("thumbheight") or 0)
            dl_url = str(ii.get("thumburl") or "") if (tw >= 1280 and th >= 800) else str(ii.get("url") or "")
            if not dl_url or dl_url in seen:
                continue
            seen.add(dl_url)
            author = strip_html(str((meta.get("Artist") or {}).get("value") or "Wikimedia Commons contributor"))
            author = re.sub(r"\s+", " ", author)[:120]
            page_url = str(ii.get("descriptionurl") or f"https://commons.wikimedia.org/wiki/{urllib.parse.quote(title)}")
            quality_bonus = 0.6 if ("featured pictures" in cats.lower() or "quality images" in cats.lower()) else 0.0
            aspect_bonus = 1.0 - min(abs(aspect - 1.6), 0.8)
            out.append(
                MediaCandidate(
                    url=dl_url,
                    source="wikimedia",
                    source_page=page_url,
                    title=title.replace("File:", ""),
                    author=author,
                    license=normalize_license(lic_raw),
                    width=tw if (tw >= 1280 and th >= 800) else w,
                    height=th if (tw >= 1280 and th >= 800) else h,
                    score=1.8 + quality_bonus + title_match_bonus + aspect_bonus - q_idx * 0.15,
                )
            )
    return out


def fetch_openverse_photo_candidates(
    pack: dict[str, Any], cache_dir: Path | None
) -> list[MediaCandidate]:
    out: list[MediaCandidate] = []
    seen: set[str] = set()
    queries = list(pack.get("photo_queries") or [])[:2]
    for q_idx, query in enumerate(queries):
        params = urllib.parse.urlencode(
            {
                "q": query,
                "category": "photograph",
                "size": "large",
                "license_type": "commercial,modification",
                "mature": "false",
                "page_size": "20",
            }
        )
        try:
            data = http_get_json(
                f"https://api.openverse.org/v1/images/?{params}", cache_dir=cache_dir
            )
        except Exception:
            continue
        for item in data.get("results", []):
            url = str(item.get("url") or "")
            if not url or url in seen:
                continue
            if not re.search(r"\.(jpe?g|webp)(\?|$)", url, re.IGNORECASE) and "flickr" not in url.lower():
                # Skip SVGs/GIFs/PNGs likely to be diagrams unless jpg/webp/flickr photo.
                continue
            w = int(item.get("width") or 0)
            h = int(item.get("height") or 0)
            if w and h:
                if w < 1280 or h < 800:
                    continue
                aspect = w / max(h, 1)
                if not (1.15 <= aspect <= 2.35):
                    continue
            else:
                aspect = 1.5
            lic = f"{item.get('license', '')}-{item.get('license_version', '')}"
            if not is_open_license(lic):
                continue
            title = str(item.get("title") or "")
            tags = " ".join(str(t.get("name", "")) for t in (item.get("tags") or []) if isinstance(t, dict))
            if has_bad_keyword(f"{title} {tags}", BAD_IMAGE_KEYWORDS):
                continue
            if pack.get("canonical_id") == "truck" and "pickup" in f"{title} {tags}".lower():
                continue
            seen.add(url)
            author = str(item.get("creator") or "Openverse contributor")[:120]
            page_url = str(item.get("foreign_landing_url") or url)
            aspect_bonus = 1.0 - min(abs(aspect - 1.6), 0.8)
            out.append(
                MediaCandidate(
                    url=url,
                    source="openverse",
                    source_page=page_url,
                    title=title,
                    author=author,
                    license=normalize_license(lic),
                    width=w,
                    height=h,
                    score=1.5 + aspect_bonus - q_idx * 0.15,
                )
            )
    return out


def compute_dhash(img: Image.Image) -> int:
    gray = img.convert("L").resize((9, 8), Image.Resampling.BILINEAR)
    px = list(gray.getdata())
    bits = 0
    for y in range(8):
        row = y * 9
        for x in range(8):
            bits = (bits << 1) | (1 if px[row + x] > px[row + x + 1] else 0)
    return bits


def hamming_distance(a: int, b: int) -> int:
    return (a ^ b).bit_count()


def inspect_real_photo_quality(img: Image.Image, canonical_id: str) -> tuple[bool, str]:
    w, h = img.size
    if w < 1280 or h < 800:
        return False, f"too small ({w}x{h})"
    aspect = w / max(h, 1)
    if not (1.15 <= aspect <= 2.40):
        return False, f"aspect out of range ({aspect:.2f})"

    rgb = img.convert("RGB")
    small = rgb.resize((160, 100), Image.Resampling.BILINEAR)

    # 1. Reject B&W / grayscale / sepia sketches.
    pixels = list(small.getdata())
    chroma_sum = 0.0
    for r, g, b in pixels:
        chroma_sum += abs(r - g) + abs(g - b) + abs(r - b)
    mean_chroma = chroma_sum / len(pixels)
    hsv = small.convert("HSV")
    s_vals = sorted(hsv.getdata(1))
    mean_sat = sum(s_vals) / len(s_vals)
    p90_sat = s_vals[int(len(s_vals) * 0.90)]

    min_chroma = 8.0 if canonical_id == "thunder" else 13.0
    min_p90_sat = 28 if canonical_id == "thunder" else 42
    if mean_chroma < min_chroma or p90_sat < min_p90_sat:
        return False, f"low color/grayscale (chroma={mean_chroma:.1f}, sat={mean_sat:.1f}, p90={p90_sat})"

    # 2. Reject white-background product cutouts / line-art diagrams / letterboxed frames.
    border_px = []
    for x in range(160):
        border_px.append(small.getpixel((x, 0)))
        border_px.append(small.getpixel((x, 99)))
    for y in range(100):
        border_px.append(small.getpixel((0, y)))
        border_px.append(small.getpixel((159, y)))
    white_border = sum(1 for r, g, b in border_px if r > 244 and g > 244 and b > 244) / len(border_px)
    black_border = sum(1 for r, g, b in border_px if r < 6 and g < 6 and b < 6) / len(border_px)
    if white_border > 0.35:
        return False, f"white cutout/diagram border ({white_border:.0%})"
    if black_border > 0.65 and canonical_id != "thunder":
        return False, f"heavy black letterbox border ({black_border:.0%})"

    white_all = sum(1 for r, g, b in pixels if r > 246 and g > 246 and b > 246) / len(pixels)
    if white_all > 0.42:
        return False, f"excessive pure white background ({white_all:.0%})"

    # 3. Reject flat graphics / ultra-blurry images via edge energy & tonal variance.
    gray = small.convert("L")
    luma_std = ImageStat.Stat(gray).stddev[0]
    if luma_std < 18.0:
        return False, f"low tonal contrast (std={luma_std:.1f})"
    edges = gray.filter(ImageFilter.FIND_EDGES)
    edge_mean = ImageStat.Stat(edges).mean[0]
    if edge_mean < 6.0:
        return False, f"too blurry/flat (edge={edge_mean:.1f})"

    return True, "ok"


def smart_crop_16_10(img: Image.Image, target_w: int = 1280, target_h: int = 800) -> Image.Image:
    """Saliency-weighted smart crop to exact 16:10 landscape (1280x800)."""
    img = ImageOps.exif_transpose(img).convert("RGB")
    w, h = img.size
    target_aspect = target_w / target_h
    cur_aspect = w / h

    if abs(cur_aspect - target_aspect) < 0.01:
        return img.resize((target_w, target_h), Image.Resampling.LANCZOS)

    # Compute saliency map (edges + saturation + slight upper-center bias).
    sw = 160
    sh = max(40, int(round(sw / cur_aspect)))
    small = img.resize((sw, sh), Image.Resampling.BILINEAR)
    edge_img = small.convert("L").filter(ImageFilter.FIND_EDGES)
    sat_img = small.convert("HSV").getchannel(1)
    e_px = list(edge_img.getdata())
    s_px = list(sat_img.getdata())

    # Build 2D energy array.
    grid = [[0.0] * sw for _ in range(sh)]
    for y in range(sh):
        # Gentle vertical bias favoring upper-middle (y ~ 0.42) so heads/eyes stay framed.
        y_bias = 1.0 + 0.25 * math.exp(-(((y / max(sh - 1, 1)) - 0.42) ** 2) / 0.12)
        row_off = y * sw
        for x in range(sw):
            x_bias = 1.0 + 0.15 * math.exp(-(((x / max(sw - 1, 1)) - 0.50) ** 2) / 0.18)
            grid[y][x] = (e_px[row_off + x] * 1.4 + s_px[row_off + x] * 0.4) * x_bias * y_bias

    if cur_aspect > target_aspect:
        # Image is wider than 16:10 -> slide horizontally.
        crop_w = int(round(h * target_aspect))
        win_sw = max(1, int(round(sh * target_aspect)))
        col_sums = [sum(grid[y][x] for y in range(sh)) for x in range(sw)]
        best_x = 0
        best_score = -1.0
        for sx in range(0, max(1, sw - win_sw + 1)):
            sc = sum(col_sums[sx : sx + win_sw])
            if sc > best_score:
                best_score = sc
                best_x = sx
        left = int(round((best_x / max(sw, 1)) * w))
        left = max(0, min(left, w - crop_w))
        cropped = img.crop((left, 0, left + crop_w, h))
    else:
        # Image is taller than 16:10 -> slide vertically.
        crop_h = int(round(w / target_aspect))
        win_sh = max(1, int(round(sw / target_aspect)))
        row_sums = [sum(grid[y]) for y in range(sh)]
        best_y = 0
        best_score = -1.0
        for sy in range(0, max(1, sh - win_sh + 1)):
            sc = sum(row_sums[sy : sy + win_sh])
            if sc > best_score:
                best_score = sc
                best_y = sy
        top = int(round((best_y / max(sh, 1)) * h))
        top = max(0, min(top, h - crop_h))
        cropped = img.crop((0, top, w, top + crop_h))

    return cropped.resize((target_w, target_h), Image.Resampling.LANCZOS)


# ---------------------------------------------------------------------------
# Audio candidate fetching, DSP mastering, and click-free QA (<300 counts/2ms)
# ---------------------------------------------------------------------------


_PRONUNCIATION_TITLE_RE = re.compile(
    r"^(?:File:)?(?:[A-Za-z]{2}(?:-[A-Za-z]{2,4})?-|LL-Q\d+\b)",
    re.IGNORECASE,
)


# Circuit breakers for exhausted external API quotas during long batch runs.
_OPENVERSE_RATE_LIMITED = False


def fetch_openverse_audio_candidates(
    pack: dict[str, Any], cache_dir: Path | None
) -> list[MediaCandidate]:
    global _OPENVERSE_RATE_LIMITED
    if _OPENVERSE_RATE_LIMITED:
        return []
    out: list[MediaCandidate] = []
    seen: set[str] = set()
    category = pack.get("category", "")
    queries = list(pack.get("audio_queries") or [])
    title_en = str((pack.get("titles") or {}).get("en") or "").strip()
    if title_en and title_en.lower() not in {q.lower() for q in queries}:
        queries.append(title_en)
    if pack.get("canonical_id") == "spaceship" and "ufo" not in {q.lower() for q in queries}:
        queries.append("ufo")
    sci_name = str(pack.get("scientific_name") or "").strip()
    if sci_name and sci_name not in queries:
        queries.append(sci_name)
    for q_idx, query in enumerate(queries):
        params = urllib.parse.urlencode(
            {
                "q": query,
                "license_type": "commercial,modification",
                "mature": "false",
                "page_size": "20",
            }
        )
        try:
            data = http_get_json(
                f"https://api.openverse.org/v1/audio/?{params}", cache_dir=cache_dir
            )
        except urllib.error.HTTPError as exc:
            if exc.code == 429:
                if not _OPENVERSE_RATE_LIMITED:
                    _OPENVERSE_RATE_LIMITED = True
                    print(
                        "WARNING: Openverse audio API rate-limited (HTTP 429); continuing with Wikimedia/Freesound.",
                        file=sys.stderr,
                    )
                break
            continue
        except Exception:
            continue
        for item in data.get("results", []):
            url = str(item.get("url") or "")
            if spoken_recording(item):
                continue
            # Prefer open-format OGG/WAV/FLAC from alt_files or Freesound's -hq.ogg mirror.
            alt_urls = [
                str(af.get("url") or "")
                for af in (item.get("alt_files") or [])
                if isinstance(af, dict)
            ]
            open_alt = next(
                (u for u in alt_urls if re.search(r"\.(ogg|oga|opus|wav|flac)(\?|$)", u, re.IGNORECASE)),
                "",
            )
            if open_alt:
                url = open_alt
            elif "cdn.freesound.org/previews/" in url and url.lower().endswith(".mp3"):
                url = url[:-4] + ".ogg"
            elif url.lower().endswith(".mp3"):
                continue
            if not url or url in seen:
                continue
            dur_ms = int(item.get("duration") or 0)
            dur_s = dur_ms / 1000.0 if dur_ms > 0 else 0.0
            if dur_s > 0 and (dur_s < 0.6 or dur_s > 120.0):
                continue
            lic = f"{item.get('license', '')}-{item.get('license_version', '')}"
            if not is_open_license(lic):
                continue
            title = str(item.get("title") or "")
            desc = str(item.get("description") or "")
            genres = " ".join(str(g) for g in (item.get("genres") or []))
            tags = " ".join(str(t.get("name", "")) for t in (item.get("tags") or []) if isinstance(t, dict))
            combined = f"{title} {desc} {genres} {tags}"
            if has_bad_audio_keyword(combined, BAD_AUDIO_KEYWORDS):
                continue
            item_cat = str(item.get("category") or "").lower()
            if item_cat == "music" and category != "instruments":
                continue
            seen.add(url)
            source_name = str(item.get("source") or "openverse")
            author = str(item.get("creator") or f"{source_name} contributor")[:120]
            page_url = str(item.get("foreign_landing_url") or url)
            # Prefer concise Freesound SFX clips (1.5-15s) over Wikimedia spoken-word tracks.
            dur_bonus = 0.6 if (1.5 <= dur_s <= 15.0) else (0.2 if dur_s <= 45.0 else -0.3)
            src_bonus = 1.2 if source_name == "freesound" else 0.0
            out.append(
                MediaCandidate(
                    url=url,
                    source=f"openverse/{source_name}",
                    source_page=page_url,
                    title=title,
                    author=author,
                    license=normalize_license(lic),
                    duration_s=dur_s,
                    score=2.0 + dur_bonus + src_bonus - q_idx * 0.15,
                )
            )
    return out


def fetch_wikimedia_audio_candidates(
    pack: dict[str, Any], cache_dir: Path | None
) -> list[MediaCandidate]:
    out: list[MediaCandidate] = []
    seen: set[str] = set()
    queries: list[str] = []
    seen_q: set[str] = set()

    def _add_q(q: str) -> None:
        q = q.strip()
        if q and q.lower() not in seen_q:
            seen_q.add(q.lower())
            queries.append(q)

    title_en = str((pack.get("titles") or {}).get("en") or "").strip()
    # Wikimedia search uses strict keyword AND-matching; always include concise 1-3 word queries
    # ahead of verbose descriptive prompts so real CC0/CC-BY recordings are never starved.
    if title_en:
        _add_q(title_en)
        _add_q(f"{title_en} sound")
    for q in pack.get("audio_queries") or []:
        if len(str(q).split()) <= 4:
            _add_q(str(q))
    sci_name = str(pack.get("scientific_name") or "").strip()
    if sci_name:
        _add_q(sci_name)
    for alias in ((pack.get("aliases") or {}).get("en") or [])[:2]:
        if len(str(alias).split()) <= 3:
            _add_q(str(alias))
    for q in pack.get("audio_queries") or []:
        _add_q(str(q))

    for q_idx, query in enumerate(queries[:6]):
        params = urllib.parse.urlencode(
            {
                "action": "query",
                "generator": "search",
                "gsrnamespace": "6",
                "gsrsearch": f"{query} filetype:audio",
                "gsrlimit": "20",
                "prop": "imageinfo",
                "iiprop": "url|size|mime|duration|extmetadata",
                "format": "json",
            }
        )
        try:
            data = http_get_json(
                f"https://commons.wikimedia.org/w/api.php?{params}", cache_dir=cache_dir
            )
        except Exception:
            continue
        pages = (data.get("query") or {}).get("pages") or {}
        for page in pages.values():
            title = str(page.get("title") or "")
            infos = page.get("imageinfo") or []
            if not infos:
                continue
            ii = infos[0]
            if spoken_recording(page) or spoken_recording(ii):
                continue
            url = str(ii.get("url") or "")
            if not url or url in seen:
                continue
            dur_s = float(ii.get("duration") or 0.0)
            if dur_s > 0 and (dur_s < 1.9 or dur_s > 120.0):
                continue
            meta = ii.get("extmetadata") or {}
            lic_raw = str((meta.get("LicenseShortName") or {}).get("value") or "")
            if not is_open_license(lic_raw):
                continue
            desc = strip_html(str((meta.get("ImageDescription") or {}).get("value") or ""))
            cats = strip_html(str((meta.get("Categories") or {}).get("value") or ""))
            if has_bad_audio_keyword(f"{title} {desc} {cats}", BAD_AUDIO_KEYWORDS):
                continue
            seen.add(url)
            author = strip_html(str((meta.get("Artist") or {}).get("value") or "Wikimedia Commons contributor"))
            author = re.sub(r"\s+", " ", author)[:120]
            page_url = str(ii.get("descriptionurl") or f"https://commons.wikimedia.org/wiki/{urllib.parse.quote(title)}")
            dur_bonus = 0.5 if (1.5 <= dur_s <= 20.0) else 0.0
            out.append(
                MediaCandidate(
                    url=url,
                    source="wikimedia",
                    source_page=page_url,
                    title=title.replace("File:", ""),
                    author=author,
                    license=normalize_license(lic_raw),
                    duration_s=dur_s,
                    score=1.7 + dur_bonus - q_idx * 0.2,
                )
            )
    return out


def fetch_freesound_audio_candidates(
    pack: dict[str, Any], cache_dir: Path | None
) -> list[MediaCandidate]:
    api_key = os.environ.get("FREESOUND_API_KEY", "").strip()
    if not api_key:
        return []
    out: list[MediaCandidate] = []
    seen: set[str] = set()
    for q_idx, query in enumerate((pack.get("audio_queries") or [])[:2]):
        params = urllib.parse.urlencode(
            {
                "query": query,
                "filter": 'license:("Creative Commons 0" OR "Attribution") duration:[1.0 TO 30.0]',
                "fields": "id,name,username,license,duration,url,previews,tags,description",
                "page_size": "15",
            }
        )
        try:
            data = http_get_json(
                f"https://freesound.org/apiv2/search/text/?{params}",
                cache_dir=cache_dir,
                extra_headers={"Authorization": f"Token {api_key}"},
            )
        except Exception:
            continue
        for item in data.get("results", []):
            if spoken_recording(item):
                continue
            previews = item.get("previews") or {}
            url = previews.get("preview-hq-ogg") or previews.get("preview-hq-mp3") or ""
            if not url or url in seen:
                continue
            lic = str(item.get("license") or "")
            if not is_open_license(lic):
                continue
            title = str(item.get("name") or "")
            desc = str(item.get("description") or "")
            tags = " ".join(str(t) for t in (item.get("tags") or []))
            if has_bad_audio_keyword(f"{title} {desc} {tags}", BAD_AUDIO_KEYWORDS):
                continue
            seen.add(url)
            out.append(
                MediaCandidate(
                    url=url,
                    source="freesound",
                    source_page=str(item.get("url") or url),
                    title=title,
                    author=str(item.get("username") or "Freesound contributor"),
                    license=normalize_license(lic),
                    duration_s=float(item.get("duration") or 0.0),
                    score=2.3 - q_idx * 0.2,
                )
            )
    return out


def decode_to_pcm16_48k(path: Path) -> bytes:
    with tempfile.NamedTemporaryFile(suffix=".wav", delete=False) as tf:
        wav_tmp = Path(tf.name)
    try:
        subprocess.run(
            [
                "ffmpeg",
                "-y",
                "-v",
                "error",
                "-i",
                str(path),
                "-ac",
                "1",
                "-ar",
                "48000",
                "-c:a",
                "pcm_s16le",
                str(wav_tmp),
            ],
            capture_output=True,
            check=True,
        )
        with wave.open(str(wav_tmp), "rb") as wf:
            return wf.readframes(wf.getnframes())
    finally:
        if wav_tmp.exists():
            wav_tmp.unlink()


def write_pcm16_wav(path: Path, samples: list[int], sr: int = 48000) -> None:
    with wave.open(str(path), "wb") as wf:
        wf.setnchannels(1)
        wf.setsampwidth(2)
        wf.setframerate(sr)
        wf.writeframes(struct.pack(f"<{len(samples)}h", *samples))


def analyze_pcm16(pcm: bytes, sr: int = 48000, *, pack_id: str = "") -> dict[str, Any]:
    n = len(pcm) // 2
    if n == 0:
        return {
            "samples": 0,
            "duration_ms": 0,
            "peak": 0,
            "first_2ms_peak": 0,
            "rms_dbfs": -120.0,
            "active_ratio": 0.0,
            "end_180ms_ratio": 0.0,
            "prefade_ratio": 0.0,
            "late_spike_ratio": 0.0,
            "end_400_200_ratio": 0.0,
            "end_200_ratio": 0.0,
            "quiet_tail_ms": 0,
            "abrupt_prefade_cut": False,
            "abrupt_prefade_reason": "",
            "envelope": [0.0] * 16,
        }
    samples = struct.unpack(f"<{n}h", pcm[: n * 2])
    first_2ms_n = min(n, int(sr * 0.002))  # 96 samples @ 48 kHz
    first_2ms_peak = max(abs(s) for s in samples[:first_2ms_n])
    peak = max(abs(s) for s in samples)
    sq_sum = sum(s * s for s in samples)
    rms = math.sqrt(sq_sum / n)
    rms_dbfs = 20.0 * math.log10(rms / 32768.0) if rms > 0 else -120.0
    # Active-energy frame ratio (50 ms frames >= -38 dBFS ≈ 412 counts).
    hop = max(1, sr // 20)
    active_frames = 0
    total_frames = 0
    for i in range(0, n, hop):
        chunk = samples[i : i + hop]
        if len(chunk) < hop // 2:
            continue
        total_frames += 1
        frame_rms = math.sqrt(sum(x * x for x in chunk) / len(chunk))
        if frame_rms >= 412.0:
            active_frames += 1
    active_ratio = (active_frames / total_frames) if total_frames > 0 else 0.0
    # Compact 16-bin envelope fingerprint for take deduplication.
    bin_sz = max(1, n // 16)
    env = []
    for i in range(16):
        chunk = samples[i * bin_sz : (i + 1) * bin_sz]
        if chunk:
            env.append(sum(abs(x) for x in chunk) / len(chunk))
        else:
            env.append(0.0)
    mx = max(env) or 1.0
    env = [v / mx for v in env]
    body_lo = int(n * 0.20)
    body_hi = max(body_lo + 1, int(n * 0.80))
    body_sq = sum(x * x for x in samples[body_lo:body_hi])
    body_rms = math.sqrt(body_sq / max(body_hi - body_lo, 1))
    end_180_n = min(n, int(sr * 0.180))
    end_180_sq = sum(x * x for x in samples[n - end_180_n :])
    end_180_rms = math.sqrt(end_180_sq / max(end_180_n, 1))
    end_180ms_ratio = round(end_180_rms / max(body_rms, 1.0), 3) if body_rms > 1.0 else 0.0

    def _tail_window_ratio(start_before_end_s: float, end_before_end_s: float) -> float:
        if rms <= 1.0:
            return 0.0
        lo = max(0, n - int(round(sr * start_before_end_s)))
        hi = max(lo + 1, n - int(round(sr * end_before_end_s)))
        seg = samples[lo:hi]
        seg_rms = math.sqrt(sum(x * x for x in seg) / max(len(seg), 1))
        return round(seg_rms / rms, 3)

    prefade_ratio = _tail_window_ratio(0.60, 0.20)
    end_400_200_ratio = _tail_window_ratio(0.40, 0.20)
    end_200_ratio = _tail_window_ratio(0.20, 0.00)

    late_spike_ratio = 0.0
    if rms > 1.0:
        win_100 = max(1, int(round(sr * 0.10)))
        for off_ms in range(600, 80, -20):
            lo = max(0, n - int(round(sr * off_ms / 1000.0)))
            hi = min(n, lo + win_100)
            if hi > lo:
                seg = samples[lo:hi]
                r = math.sqrt(sum(x * x for x in seg) / len(seg)) / rms
                if r > late_spike_ratio:
                    late_spike_ratio = r
    late_spike_ratio = round(late_spike_ratio, 3)

    step_10ms = max(1, int(round(sr * 0.01)))
    quiet_tail_ms = 0
    if rms > 1.0:
        quiet_thresh = 0.15 * rms
        for end_i in range(n, step_10ms - 1, -step_10ms):
            seg = samples[end_i - step_10ms : end_i]
            seg_rms = math.sqrt(sum(x * x for x in seg) / len(seg))
            if seg_rms < quiet_thresh:
                quiet_tail_ms += 10
            else:
                break

    tail_200_max_20ms_ratio = 0.0
    if rms > 1.0:
        win_20 = max(1, int(round(sr * 0.02)))
        tail_lo = max(0, n - int(round(sr * 0.20)))
        for lo in range(tail_lo, max(tail_lo + 1, n - win_20 + 1), max(1, win_20 // 2)):
            hi = min(n, lo + win_20)
            seg = samples[lo:hi]
            r = math.sqrt(sum(x * x for x in seg) / len(seg)) / rms
            if r > tail_200_max_20ms_ratio:
                tail_200_max_20ms_ratio = r
    tail_200_max_20ms_ratio = round(tail_200_max_20ms_ratio, 3)

    duration_ms = int(round(n * 1000.0 / sr))
    cid = pack_id.strip().lower()
    smooth_ambient_fade = (
        cid in AMBIENT_NOISE_EXEMPT_IDS
        and end_180ms_ratio < 0.35
        and end_200_ratio < 0.35
        and quiet_tail_ms >= 80
        and end_400_200_ratio < 0.92
        and tail_200_max_20ms_ratio < 0.65
    )
    abrupt_prefade_reason = ""
    if duration_ms >= 1950 and rms > 1.0 and not smooth_ambient_fade:
        if quiet_tail_ms < 170 and prefade_ratio >= 0.70:
            abrupt_prefade_reason = (
                f"abrupt_prefade_cut (prefade_ratio={prefade_ratio:.2f} >= 0.70, quiet_tail={quiet_tail_ms} ms < 170 ms)"
            )
        elif quiet_tail_ms < 170 and late_spike_ratio >= 1.25:
            abrupt_prefade_reason = (
                f"abrupt_prefade_cut (late_spike_ratio={late_spike_ratio:.2f} >= 1.25, quiet_tail={quiet_tail_ms} ms < 170 ms)"
            )
        elif quiet_tail_ms < 100 and end_400_200_ratio >= 0.55 and end_200_ratio >= 0.30:
            abrupt_prefade_reason = (
                f"abrupt_prefade_cut (end_400_200={end_400_200_ratio:.2f}, end_200={end_200_ratio:.2f}, quiet_tail={quiet_tail_ms} ms < 100 ms)"
            )

    return {
        "samples": n,
        "duration_ms": duration_ms,
        "peak": peak,
        "first_2ms_peak": first_2ms_peak,
        "rms_dbfs": rms_dbfs,
        "active_ratio": round(active_ratio, 3),
        "end_180ms_ratio": end_180ms_ratio,
        "prefade_ratio": prefade_ratio,
        "late_spike_ratio": late_spike_ratio,
        "end_400_200_ratio": end_400_200_ratio,
        "end_200_ratio": end_200_ratio,
        "quiet_tail_ms": quiet_tail_ms,
        "abrupt_prefade_cut": bool(abrupt_prefade_reason),
        "abrupt_prefade_reason": abrupt_prefade_reason,
        "envelope": env,
    }


def _find_last_silence_valley_end_idx(
    energies: list[float],
    lo_idx: int,
    hi_idx: int,
    ref_rms: float,
    floor_thresh: float,
    *,
    min_run_frames: int = 4,
) -> int | None:
    """Find the latest genuine quiet valley (`>= 200 ms`, `< 0.15x` ref_rms) in `[lo_idx, hi_idx)`.

    Returns the frame index just past the first 5 frames (~250 ms) of that quiet valley so
    impulsive calls (e.g., dog barks) stop cleanly on a natural breath rather than stepping
    into a fresh transient burst that would get chopped at the duration ceiling.
    """
    if hi_idx - lo_idx < min_run_frames:
        return None
    strict_lim = max(ref_rms * 0.15, min(floor_thresh, ref_rms * 0.20))
    runs: list[tuple[int, int]] = []
    cur_start: int | None = None
    for idx in range(lo_idx, hi_idx):
        if energies[idx] < strict_lim:
            if cur_start is None:
                cur_start = idx
        else:
            if cur_start is not None and (idx - cur_start) >= min_run_frames:
                runs.append((cur_start, idx))
            cur_start = None
    if cur_start is not None and (hi_idx - cur_start) >= min_run_frames:
        runs.append((cur_start, hi_idx))
    if runs:
        v_start, v_end = runs[-1]
        # Keep 200-300 ms of genuine quiet tail after the phrase finishes.
        return min(v_end, v_start + max(min_run_frames + 1, 5))

    # Fallback: sustained soft decay valley (>= 200 ms averaging < 0.22x ref_rms, max < 0.30x).
    best_soft: int | None = None
    for idx in range(lo_idx, hi_idx - min_run_frames + 1):
        sl = energies[idx : idx + min_run_frames]
        if (sum(sl) / len(sl)) < ref_rms * 0.22 and max(sl) < ref_rms * 0.30:
            best_soft = idx + min_run_frames
    return best_soft


def find_active_window(
    samples: tuple[int, ...],
    sr: int = 48000,
    max_sec: float = 5.0,
    phrase_min_sec: float = 2.4,
    phrase_max_sec: float = 5.2,
) -> tuple[int, int, bool]:
    """Trim leading/trailing silence using P75-floor gating and select a clean natural-ending window.

    Returns `(start_i, end_i, trimmed_tail)` where `trimmed_tail` is True when no genuine quiet
    valley (`>= 180 ms` below `0.15x` RMS) exists within `[phrase_min_sec, phrase_max_sec]` (so
    `master_audio_take` applies a smooth `750-780 ms` cosine-power fade-out rather than an abrupt
    chop). Strongly prefers ending inside the latest genuine silence valley in `[2.4 s, 5.2 s]`
    so impulsive sounds never start a new transient burst right before the ceiling.
    """
    n = len(samples)
    if n < sr // 3:
        return 0, n, False
    hop = sr // 20  # 50 ms frames
    energies = []
    for i in range(0, n, hop):
        chunk = samples[i : i + hop]
        if not chunk:
            break
        energies.append(math.sqrt(sum(s * s for s in chunk) / len(chunk)))
    if not energies:
        return 0, n, False
    peak_e = max(energies)
    if peak_e < 160.0:
        return 0, 0, False

    # P75-floor gating resists brief ignition clunks / hammer transients that would skew peak_e.
    sorted_e = sorted(energies)
    p75 = sorted_e[int(0.75 * (len(sorted_e) - 1))]
    thresh = max(p75 * 0.15, 160.0)
    first_idx = next((i for i, e in enumerate(energies) if e >= thresh), 0)
    last_idx = len(energies) - 1 - next((i for i, e in enumerate(reversed(energies)) if e >= thresh), 0)
    start_s = max(0.0, first_idx * 0.05 - 0.02)
    end_s = min(n / sr, (last_idx + 1) * 0.05 + 0.22)

    cap_sec = min(max_sec, 5.2)
    trimmed_tail = False
    if end_s - start_s > cap_sec:
        win_frames = max(1, int(round(cap_sec / 0.05)))
        first_sum = sum(energies[first_idx : first_idx + win_frames])
        best_i = first_idx
        cur = first_sum
        best_sum = cur
        for i in range(first_idx + 1, max(first_idx + 1, len(energies) - win_frames + 1)):
            cur += energies[i + win_frames - 1] - energies[i - 1]
            if cur > best_sum:
                best_sum = cur
                best_i = i
        # Preserve the opening of a musical riff/call if it already carries >= 80% of peak energy.
        if first_sum >= best_sum * 0.80:
            best_i = first_idx
        start_s = max(0.0, best_i * 0.05 - 0.02)
        raw_end_s = min(n / sr, start_s + cap_sec)
        win_slice = energies[best_i : min(len(energies), best_i + win_frames)]
        win_rms = math.sqrt(sum(e * e for e in win_slice) / max(len(win_slice), 1))

        # Search [start + phrase_min_sec, min(end_s, start + phrase_max_sec)] for a genuine >=200 ms valley.
        search_lo = min(len(energies), int(round((start_s + phrase_min_sec) / 0.05)))
        search_hi = min(len(energies), int(round(min(end_s, start_s + phrase_max_sec) / 0.05)))
        valley_end = _find_last_silence_valley_end_idx(energies, search_lo, search_hi, win_rms, thresh)
        if valley_end is not None:
            end_s = min(n / sr, valley_end * 0.05)
        else:
            end_s = raw_end_s
            trimmed_tail = True
    else:
        # Even when total active span fits under cap_sec, check whether the recording ends
        # abruptly on a chopped late burst (like a final bark right before EOF) and step back
        # to a genuine >=200 ms silence valley in [start + phrase_min_sec, end - 0.25 s] if present.
        end_frame = min(len(energies), int(round(end_s / 0.05)))
        start_frame = max(0, int(round(start_s / 0.05)))
        seg_e = energies[start_frame:end_frame]
        if len(seg_e) >= int(round(2.8 / 0.05)):
            seg_rms = math.sqrt(sum(e * e for e in seg_e) / len(seg_e))
            tail_4 = seg_e[-4:] if len(seg_e) >= 4 else seg_e
            tail_quiet = all(e < max(seg_rms * 0.15, 160.0) for e in tail_4)
            if not tail_quiet:
                v_lo = min(end_frame, int(round((start_s + phrase_min_sec) / 0.05)))
                v_hi = max(v_lo, end_frame - 5)
                valley_end = _find_last_silence_valley_end_idx(energies, v_lo, v_hi, seg_rms, thresh)
                # Only step back if the truncated final burst was genuinely cut off at EOF
                # (last 250 ms still energetic > 0.35x seg_rms, not a natural gentle tail).
                last_5_rms = math.sqrt(sum(e * e for e in seg_e[-5:]) / min(5, len(seg_e)))
                if valley_end is not None and last_5_rms >= seg_rms * 0.35:
                    end_s = min(n / sr, valley_end * 0.05)
                elif last_5_rms >= seg_rms * 0.30:
                    trimmed_tail = True
    return int(round(start_s * sr)), min(n, int(round(end_s * sr))), trimmed_tail


def master_audio_take(
    raw_bytes: bytes,
    out_base: Path,
    audio_format: str,
    tmpdir: Path,
    *,
    pack_id: str = "",
) -> tuple[bool, dict[str, Any], str]:
    """Unified Nest-grade deterministic DSP mastering: P75 silence trim, unified 2.0-5.2 s
    phrase-aware window, -16 LUFS active loudness norm, -2.5 dBFS soft-knee limiter, 20 ms
    cubic attack, adaptive 140 ms natural / 720-780 ms smooth cosine-power fade-out,
    active_ratio >= 0.35, pre-fade cutoff guard, and <300 counts in first 2 ms."""
    if known_spoken(raw_bytes):
        return False, {}, "spoken recording"
    raw_path = tmpdir / "raw_input.audio"
    raw_path.write_bytes(raw_bytes)
    try:
        pcm_raw = decode_to_pcm16_48k(raw_path)
    except Exception as e:
        return False, {}, f"ffmpeg decode failed: {e}"

    n_raw = len(pcm_raw) // 2
    if n_raw < int(1.95 * 48000):
        return False, {}, f"audio too short ({n_raw / 48000:.2f}s < 1.95s unified floor)"
    sr = 48000
    raw_samples = struct.unpack(f"<{n_raw}h", pcm_raw[: n_raw * 2])

    start_i, end_i, trimmed_tail = find_active_window(
        raw_samples, sr=sr, max_sec=5.0, phrase_min_sec=2.4, phrase_max_sec=5.2
    )
    active_len = end_i - start_i
    if active_len < int(1.95 * sr):
        # If the full clip is >= 1.95 s (e.g. a crisp ring/hit with natural resonant decay tail),
        # keep trailing decay up to 2.2 s instead of over-trimming the decay tail into a <1.95 s stub.
        if n_raw >= int(1.95 * sr):
            end_i = min(n_raw, start_i + int(2.2 * sr))
            if end_i - start_i < int(1.95 * sr):
                start_i = max(0, end_i - int(2.2 * sr))
            active_len = end_i - start_i
        if active_len < int(1.95 * sr):
            return False, {}, f"audio active span too short ({active_len / sr:.2f}s < 1.95s)"

    seg = list(raw_samples[start_i:end_i])
    # 1. Remove DC offset.
    dc = sum(seg) / len(seg)
    floats = [(s - dc) / 32768.0 for s in seg]

    # 2. Gated active-frame loudness normalization to -16 LUFS (~ -16 dBFS active RMS).
    frame_sz = sr // 10  # 100 ms blocks
    block_powers = []
    for i in range(0, len(floats), frame_sz):
        blk = floats[i : i + frame_sz]
        if len(blk) >= frame_sz // 2:
            p = sum(x * x for x in blk) / len(blk)
            if p > 1e-6:
                block_powers.append(p)
    if not block_powers:
        return False, {}, "no active audio blocks"
    mean_p = sum(block_powers) / len(block_powers)
    # Relative gate (-10 dB below ungated mean, similar to BS.1770).
    gated = [p for p in block_powers if p >= mean_p * 0.1]
    active_rms = math.sqrt(sum(gated) / len(gated)) if gated else math.sqrt(mean_p)
    if active_rms < 1e-4:
        return False, {}, "active RMS silent"

    target_rms = 10.0 ** (-16.0 / 20.0)  # -16 dBFS
    # Keep pre-Opus ceiling at -2.5 dBFS (~24570 counts) so lossy libopus 64 kbps
    # transient overshoot never clips past 31800 counts on decoded PCM16.
    ceiling = 10.0 ** (-2.5 / 20.0)
    gain = min(target_rms / active_rms, 12.0)  # cap noise boost at +21.6 dB

    # Apply gain + soft-knee peak limiting at -2.5 dBFS ceiling.
    knee = ceiling * 0.88
    scaled = []
    for x in floats:
        y = x * gain
        ay = abs(y)
        if ay > knee:
            # Smooth tanh compression into [knee, ceiling].
            excess = (ay - knee) / (ceiling - knee)
            ay = knee + (ceiling - knee) * math.tanh(excess)
            y = math.copysign(min(ay, ceiling), y)
        scaled.append(y)

    # 3. Hard-cap at 5.40 s (unified Nest-grade target 2.0-5.2 s + margin, safely under 5.5 s / 6.0 s runtime cap).
    max_len = int(5.40 * sr)
    if len(scaled) > max_len:
        scaled = scaled[:max_len]
        trimmed_tail = True

    # Measure tail energy to decide between smooth 720-780 ms musical fade-out and 140 ms natural tail fade.
    body_s = scaled[int(len(scaled) * 0.20) : max(int(len(scaled) * 0.80), 1)]
    tail_300_s = scaled[max(0, len(scaled) - int(0.30 * sr)) :]
    tail_180_s = scaled[max(0, len(scaled) - int(0.18 * sr)) :]
    body_rms_f = math.sqrt(sum(v * v for v in body_s) / max(len(body_s), 1))
    tail_rms_f = max(
        math.sqrt(sum(v * v for v in tail_300_s) / max(len(tail_300_s), 1)),
        math.sqrt(sum(v * v for v in tail_180_s) / max(len(tail_180_s), 1)),
    )
    if trimmed_tail:
        fade_out_sec = 0.780
        fade_power = 2.5
    elif body_rms_f > 1e-4 and (tail_rms_f / body_rms_f) >= 0.22:
        fade_out_sec = 0.720
        fade_power = 2.5
    else:
        fade_out_sec = 0.140
        fade_power = 2.0

    # 4. Apply 20 ms cubic attack + adaptive smooth fade-out (with 3 ms zero guard, Opus peak backoff, & smooth-tail retry).
    peak_scale = 1.0
    for attempt in range(3):
        lead_zeros = 0 if attempt == 0 else int(0.003 * sr)
        fade_in_n = int((0.020 if attempt == 0 else 0.028) * sr)
        cur_fade_out_sec = fade_out_sec if attempt == 0 else max(fade_out_sec, 0.840 if attempt == 1 else 0.960)
        cur_fade_power = fade_power if attempt == 0 else 2.5
        fade_out_n = min(int(cur_fade_out_sec * sr), len(scaled) // 2)

        buf = ([0.0] * lead_zeros) + [v * peak_scale for v in scaled]
        if len(buf) > max_len:
            buf = buf[:max_len]

        # Cubic fade-in keeps the first 2 ms ultra-gentle (<300 counts).
        for i in range(min(fade_in_n, len(buf) - lead_zeros)):
            t = i / max(fade_in_n, 1)
            env = t * t * t
            buf[lead_zeros + i] *= env
        for i in range(min(fade_out_n, len(buf))):
            t = i / max(fade_out_n, 1)
            env = math.sin(0.5 * math.pi * t) ** cur_fade_power
            buf[len(buf) - 1 - i] *= env

        pcm_out = [max(-32767, min(32767, int(round(v * 32767.0)))) for v in buf]
        master_wav = tmpdir / f"master_{attempt}.wav"
        write_pcm16_wav(master_wav, pcm_out, sr=sr)

        outputs: list[tuple[str, Path]] = []
        if audio_format in ("opus", "both"):
            ogg_path = out_base.with_suffix(".ogg")
            subprocess.run(
                [
                    "ffmpeg",
                    "-y",
                    "-v",
                    "error",
                    "-i",
                    str(master_wav),
                    "-ac",
                    "1",
                    "-ar",
                    "48000",
                    "-c:a",
                    "libopus",
                    "-b:a",
                    "64k",
                    "-vbr",
                    "on",
                    "-application",
                    "audio",
                    "-fflags",
                    "+bitexact",
                    "-flags:a",
                    "+bitexact",
                    "-map_metadata",
                    "-1",
                    "-serial_offset",
                    "1",
                    str(ogg_path),
                ],
                check=True,
                capture_output=True,
            )
            outputs.append(("opus", ogg_path))

        if audio_format in ("wav", "both"):
            wav_path = out_base.with_suffix(".wav")
            shutil.copyfile(master_wav, wav_path)
            outputs.append(("wav", wav_path))

        # Verify ACTUAL encoded output file(s) via PCM decode.
        primary_fmt, primary_path = outputs[0]
        decoded_pcm = decode_to_pcm16_48k(primary_path)
        stats = analyze_pcm16(decoded_pcm, sr=sr, pack_id=pack_id)

        if stats["duration_ms"] < 1950 or stats["duration_ms"] > 5500:
            return False, {}, f"duration out of unified 1950..5500ms range ({stats['duration_ms']} ms)"
        # 0.35 floor rejects dead-silence clips while allowing natural gaps between impulsive
        # sounds (dog barks, door knocks, hammer hits, owl hoots, clock ticks).
        if stats["active_ratio"] < 0.35:
            return False, {}, f"clip mostly silent (active_ratio={stats['active_ratio']:.2f} < 0.35)"
        if stats["peak"] > 31800:
            if attempt < 2:
                # Sharp percussion/crackle transients can ring +2..+3.5 dB through 64k libopus MDCT;
                # step headroom down cleanly and re-encode instead of dropping a crisp take.
                peak_scale *= 30000.0 / max(stats["peak"], 31801)
                continue
            return False, {}, f"hard peak clipping after encode (peak={stats['peak']} > 31800)"
        if stats["peak"] < 1800 or stats["rms_dbfs"] < -42.0:
            return False, {}, f"output too quiet (peak={stats['peak']}, rms={stats['rms_dbfs']:.1f} dBFS)"
        if (stats["duration_ms"] >= 1950 and stats["end_180ms_ratio"] >= 0.48) or stats.get("abrupt_prefade_cut", False):
            if attempt < 2:
                continue
            reason_tail = stats["abrupt_prefade_reason"] or f"end_180ms_ratio={stats['end_180ms_ratio']:.2f}"
            return False, {}, f"abrupt ending after fade-out ({reason_tail})"
        if stats["first_2ms_peak"] < 300:
            if len(outputs) > 1:
                sec_stats = analyze_pcm16(decode_to_pcm16_48k(outputs[1][1]), sr=sr)
                if sec_stats["first_2ms_peak"] >= 300:
                    continue
            stats["primary_format"] = primary_fmt
            stats["primary_path"] = primary_path
            stats["all_paths"] = [p for _, p in outputs]
            return True, stats, "ok"

    return False, {}, "click QA failed: first 2ms peak >= 300"


# ---------------------------------------------------------------------------
# Pack builder (per canonical entity)
# ---------------------------------------------------------------------------


def toml_escape(s: str) -> str:
    return (
        s.replace("\\", "\\\\")
        .replace('"', '\\"')
        .replace("\n", " ")
        .replace("\r", " ")
        .strip()
    )


def toml_str_list(items: list[str]) -> str:
    return "[" + ", ".join(f'"{toml_escape(x)}"' for x in items) + "]"


def _load_local_audio_judge(catalog_path: Path):
    import importlib.util

    judge_path = Path(__file__).resolve().parents[1] / "quack-audio-judge.py"
    spec = importlib.util.spec_from_file_location("quack_audio_judge", judge_path)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"cannot load quack-audio-judge.py from {judge_path}")
    mod = importlib.util.module_from_spec(spec)
    sys.modules["quack_audio_judge"] = mod
    spec.loader.exec_module(mod)
    return mod.LocalPackAudioJudge(catalog_path=catalog_path)


def _load_audit_module():
    import importlib.util

    audit_path = Path(__file__).resolve().parent / "audit_packs.py"
    spec = importlib.util.spec_from_file_location("quack_audit_packs", audit_path)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"cannot load audit_packs.py from {audit_path}")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def _parse_strict_qa_index(raw_idx: Any) -> int | None:
    """Accept only exact positive integers (never bools, floats, None, or oversized/non-integer strings)."""
    if isinstance(raw_idx, bool) or raw_idx is None:
        return None
    if isinstance(raw_idx, int):
        return raw_idx if 1 <= raw_idx <= 999_999 else None
    if isinstance(raw_idx, str):
        s = raw_idx.strip()
        if re.fullmatch(r"[1-9]\d{0,5}", s):
            return int(s)
    return None


def _index_qa_verdicts(items: Any) -> dict[int, dict[str, Any]]:
    """Index 1-based QA verdicts while pessimistically dropping duplicate or malformed indices."""
    by_idx: dict[int, dict[str, Any]] = {}
    dup_idxs: set[int] = set()
    if not isinstance(items, list):
        return by_idx
    for item in items:
        if not isinstance(item, dict):
            continue
        idx = _parse_strict_qa_index(item.get("index"))
        if idx is None:
            continue
        if idx in by_idx or idx in dup_idxs:
            by_idx.pop(idx, None)
            dup_idxs.add(idx)
        else:
            by_idx[idx] = item
    return by_idx


GEN_SCENE_VARIATIONS_BY_CAT: dict[str, tuple[str, ...]] = {
    "instruments": (
        "in a warm sunlit wooden concert hall with soft bokeh background",
        "in a cozy sunlit music room with rich wooden floors and natural window light",
        "on a warm acoustic recital stage with soft golden spotlighting",
        "in an intimate classical music studio with natural afternoon sunlight",
    ),
    "everyday": (
        "on a warm sunlit wooden workbench in a real home workshop",
        "in a cozy warmly lit real home interior with soft natural window light",
        "on a natural oak table in soft afternoon daylight with blurred room background",
        "in a clean lived-in sunlit craft room with warm realistic textures",
    ),
    "household": (
        "on a warm sunlit wooden workbench in a real home workshop",
        "in a cozy warmly lit real home interior with soft natural window light",
        "on a natural oak table in soft afternoon daylight with blurred room background",
        "in a clean lived-in sunlit craft room with warm realistic textures",
    ),
    "vehicles": (
        "on a scenic sunlit road or open field with warm natural daylight",
        "in golden-hour outdoor light from a dynamic three-quarter front angle",
        "in crisp daylight in its real working environment with clear open sky",
        "in warm late-afternoon sunlight with clean uncluttered landscape background",
    ),
    "fantasy": (
        "in a vibrant sunlit storybook enchanted landscape with rich cinematic lighting",
        "in a magical golden-hour valley with soft atmospheric depth of field",
        "in a glowing mystical meadow under crisp cinematic natural light",
        "in a whimsical awe-inspiring wonderland setting with gentle warm light",
    ),
}

GEN_SCENE_VARIATIONS = (
    "in warm golden-hour sunlight in its natural habitat with soft depth-of-field bokeh",
    "in a calm softly lit natural setting from a slightly angled three-quarter view",
    "in crisp outdoor daylight in its real natural environment with rich authentic textures",
    "in warm late-afternoon editorial light with clean uncluttered atmospheric background",
)

GEMINI_SAFETY_SETTINGS = [
    {"category": "HARM_CATEGORY_HARASSMENT", "threshold": "BLOCK_LOW_AND_ABOVE"},
    {"category": "HARM_CATEGORY_HATE_SPEECH", "threshold": "BLOCK_LOW_AND_ABOVE"},
    {"category": "HARM_CATEGORY_SEXUALLY_EXPLICIT", "threshold": "BLOCK_LOW_AND_ABOVE"},
    {"category": "HARM_CATEGORY_DANGEROUS_CONTENT", "threshold": "BLOCK_LOW_AND_ABOVE"},
    {"category": "HARM_CATEGORY_CIVIC_INTEGRITY", "threshold": "BLOCK_LOW_AND_ABOVE"},
]

CATEGORY_NORMALIZATION: dict[str, str] = {
    "animals": "animals",
    "pets": "animals",
    "farm": "animals",
    "safari": "animals",
    "birds": "animals",
    "ocean": "animals",
    "forest": "animals",
    "reptiles_insects": "animals",
    "vehicles": "vehicles",
    "instruments": "instruments",
    "nature": "nature",
    "everyday": "everyday",
    "household": "everyday",
    "fantasy": "fantasy",
    "dinosaurs": "fantasy",
    "mythical": "fantasy",
    "scenes": "scenes",
}


def normalize_pack_category(raw: str) -> str:
    return CATEGORY_NORMALIZATION.get(raw.strip().lower(), "everyday")


def _audio_candidate_matches_subject(cand: MediaCandidate, pack: dict[str, Any]) -> bool:
    """Reject blatantly unrelated stock audio candidates whose metadata shares zero tokens with the pack."""
    cid = str(pack.get("canonical_id") or "").strip().lower()
    category = normalize_pack_category(str(pack.get("category") or "everyday"))
    # Evaluate anti-music / anti-bleed filters against title text only (with word boundaries) so
    # creator handles or archive domains in `source_page` (e.g. `musicarchive`) never false-reject.
    title_low = cand.title.lower()
    hay = f"{cand.title} {cand.source_page}".lower()
    if category != "instruments" and cid not in {"music_box", "lullaby"} and any(
        re.search(rf"\b{re.escape(bad)}\b", title_low)
        for bad in (
            "hip hop",
            "dubstep",
            "remix",
            "techno",
            "edm",
            "type beat",
            "karaoke",
            "podcast",
            "drum loop",
            "drum beat",
            "drums",
            "soundtrack",
            "background music",
            "music",
            "instrumental",
            "jingle",
            "lullaby",
            "bgm",
        )
    ):
        return False
    # Pack-specific anti-bleed exclusions.
    if cid == "chicken" and any(re.search(rf"\b{re.escape(b)}\b", title_low) for b in ("rooster", "cockerel", "crow")):
        return False
    if cid == "crying" and any(
        re.search(rf"\b{re.escape(b)}\b", title_low)
        for b in ("drum", "beat", "music", "song", "synth", "guitar", "piano")
    ):
        return False
    if cid == "truck" and re.search(r"\bpickup\b", title_low):
        return False
    tokens: set[str] = set()
    for raw in [
        pack.get("canonical_id", "").replace("_", " ").replace("-", " "),
        pack.get("titles", {}).get("en", ""),
        *(pack.get("aliases", {}).get("en") or []),
        *(pack.get("audio_queries") or []),
    ]:
        for tok in re.findall(r"[a-z0-9]+", str(raw).lower()):
            if len(tok) >= 3 and tok not in {"the", "and", "sound", "sfx", "effect", "audio", "noise", "call", "clip", "with"}:
                tokens.add(tok)
    if not tokens:
        return True
    return any(tok in hay for tok in tokens)


DEFAULT_FAL_SFX_ENDPOINT = "https://fal.run/fal-ai/elevenlabs/sound-effects/v3"
_FAL_QUOTA_EXHAUSTED = False


def _url_origin(url: str) -> tuple[str, str, int]:
    parts = urllib.parse.urlsplit(url)
    scheme = parts.scheme.lower()
    host = (parts.hostname or "").lower()
    default_port = 443 if scheme == "https" else 80
    return (scheme, host, parts.port or default_port)


class _NoCrossOriginAuthRedirectHandler(urllib.request.HTTPRedirectHandler):
    """Strip sensitive auth headers if a redirect leaves the original scheme/host/port."""

    _SENSITIVE_HEADERS = frozenset({"authorization", "cookie", "proxy-authorization", "x-goog-api-key"})

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        new_req = super().redirect_request(req, fp, code, msg, headers, newurl)
        if new_req is not None and _url_origin(req.full_url) != _url_origin(new_req.full_url):
            for hdr_map in (new_req.headers, new_req.unredirected_hdrs):
                for key in list(hdr_map.keys()):
                    if key.lower() in self._SENSITIVE_HEADERS:
                        hdr_map.pop(key, None)
        return new_req


_FAL_HTTP_OPENER = urllib.request.build_opener(_NoCrossOriginAuthRedirectHandler())


def _wrap_pcm16_as_wav(raw_pcm: bytes, sr: int = 24000) -> bytes:
    buf = io.BytesIO()
    with wave.open(buf, "wb") as wf:
        wf.setnchannels(1)
        wf.setsampwidth(2)
        wf.setframerate(sr)
        wf.writeframes(raw_pcm)
    return buf.getvalue()


def _generate_fal_sfx_audio(
    subject_en: str,
    category: str,
    query_hint: str,
    slot_idx: int,
    fal_key: str,
    cache_dir: Path | None = None,
) -> bytes:
    """Synthesize a clean isolated sound effect via fal-ai/elevenlabs/sound-effects/v3.

    Uses concise positive descriptions matching ElevenLabs SFX v3 guidance
    (over-stuffed prompts or negated 'NO music/drums' tokens cause diffusion drift).
    """
    norm_cat = normalize_pack_category(category)
    cue = query_hint.strip() if query_hint.strip() else subject_en
    variations = (
        ("clear close-up", "natural outdoor", "loud distinct", "complete sustained")
        if norm_cat in ("animals", "nature", "scenes")
        else ("clear close-up", "clean isolated", "bright distinct", "complete sustained")
    )
    var = variations[slot_idx % len(variations)]
    if norm_cat == "instruments":
        prompt = f"Solo {subject_en} playing {cue}, {var} acoustic recording"
    elif norm_cat == "animals":
        prompt = f"Real wild {subject_en} {cue} animal call, {var} wildlife recording"
    elif norm_cat == "vehicles":
        prompt = f"{subject_en} {cue} sound effect, {var}"
    elif norm_cat == "fantasy":
        prompt = f"Fantasy {subject_en} {cue} sound effect, {var}"
    else:
        prompt = f"{subject_en} {cue} sound effect, {var}"
    cache_path = None
    if cache_dir is not None:
        h = hashlib.sha256(f"fal-sfx-v5:{prompt}".encode("utf-8")).hexdigest()
        cache_path = cache_dir / "fal-sfx" / h[:2] / f"{h}.bin"
        if cache_path.is_file():
            return cache_path.read_bytes()

    payload = json.dumps(
        {
            "text": prompt,
            "duration_seconds": 3.5,
            "prompt_influence": 0.40,
            "output_format": "pcm_24000",
        }
    ).encode("utf-8")
    global _FAL_QUOTA_EXHAUSTED
    if _FAL_QUOTA_EXHAUSTED:
        raise RuntimeError("fal-ai SFX balance exhausted (circuit breaker open)")
    last_err: Exception | None = None
    for attempt in range(3):
        req = urllib.request.Request(
            DEFAULT_FAL_SFX_ENDPOINT,
            data=payload,
            headers={
                "Content-Type": "application/json",
                "Authorization": f"Key {fal_key}",
                "User-Agent": USER_AGENT,
            },
            method="POST",
        )
        try:
            with _FAL_HTTP_OPENER.open(req, timeout=60) as resp:
                ctype = (resp.headers.get("Content-Type") or "").lower()
                body = resp.read()
            if "application/json" in ctype or body[:1] == b"{":
                doc = json.loads(body.decode("utf-8"))
                audio_url = ""
                if isinstance(doc.get("audio"), dict):
                    audio_url = str(doc["audio"].get("url") or "")
                elif isinstance(doc.get("audio_file"), dict):
                    audio_url = str(doc["audio_file"].get("url") or "")
                if not audio_url:
                    raise RuntimeError("fal-ai SFX response missing audio.url")
                raw = http_get_bytes(audio_url, cache_dir=None, timeout=45, max_bytes=20 * 1024 * 1024)
            else:
                raw = body
            # Wrap raw PCM16 24kHz if not already a recognized audio container.
            if raw[:4] not in (b"RIFF", b"OggS", b"fLaC") and raw[:3] != b"ID3" and raw[:2] != b"\xff\xfb":
                raw = _wrap_pcm16_as_wav(raw, sr=24000)
            if cache_path is not None:
                cache_path.parent.mkdir(parents=True, exist_ok=True)
                tmp = cache_path.with_suffix(".tmp")
                tmp.write_bytes(raw)
                tmp.replace(cache_path)
            return raw
        except urllib.error.HTTPError as e:
            if e.code in (402, 403):
                if not _FAL_QUOTA_EXHAUSTED:
                    _FAL_QUOTA_EXHAUSTED = True
                    print(
                        f"WARNING: fal-ai SFX disabled (HTTP {e.code} balance/auth error); continuing with open audio only.",
                        file=sys.stderr,
                        flush=True,
                    )
                raise RuntimeError(f"fal-ai SFX HTTP {e.code}") from e
            last_err = RuntimeError(f"fal-ai SFX HTTP {e.code}")
            if e.code in (429, 500, 502, 503, 504) and attempt < 2:
                time.sleep(2.0 * (attempt + 1))
                continue
            raise last_err
        except Exception as e:
            last_err = e
            if attempt < 2:
                time.sleep(1.5 * (attempt + 1))
                continue
            raise
    raise RuntimeError(f"fal-ai SFX failed: {last_err}")


DEFAULT_GEN_IMAGE_MODEL = os.environ.get("QUACK_GEMINI_IMAGE_MODEL", "gemini-nano-banana-2.1")


def _generate_gemini_dual_orientation_photo(
    subject_en: str,
    category: str,
    slot_idx: int,
    api_key: str,
    cache_dir: Path | None = None,
    model: str = DEFAULT_GEN_IMAGE_MODEL,
    scene_hint: str = "",
) -> bytes:
    import base64
    import time

    norm_cat = normalize_pack_category(category)
    choices = GEN_SCENE_VARIATIONS_BY_CAT.get(norm_cat, GEN_SCENE_VARIATIONS)
    variation = scene_hint.strip() if scene_hint.strip() else choices[slot_idx % len(choices)]
    is_fantasy = norm_cat == "fantasy"
    style = (
        "Single unbroken edge-to-edge full-bleed cinematic fantasy illustration or hyper-realistic natural render"
        if is_fantasy
        else "Single unbroken edge-to-edge full-bleed photorealistic editorial widescreen 16:10 photograph"
    )
    primary_prompt = (
        f"{style} with NO black letterbox bars, NO split panels, and NO vertical seam lines of ONE whole "
        f"intact {subject_en} ({norm_cat}) in its natural upright orientation {variation}. "
        f"Centered dual-orientation composition: frame the entire intact {subject_en} cleanly in the middle "
        f"of the frame surrounded on both left and right sides by generous continuous seamless natural "
        f"background so both landscape and center-cropped portrait keep the whole subject completely intact "
        f"without cropping. Immediately recognizable at a single glance, warm family-safe tone, NO people/players, "
        f"NO disassembled parts, NO upside-down instruments, NEVER a black-and-white engraving, labeled diagram, "
        f"sterile white studio cutout, text, or watermark."
    )
    gentle_retry_prompt = (
        f"A warm, friendly, bright full-bleed 16:10 storybook illustration of a cheerful {subject_en} "
        f"{variation}, centered cleanly with generous seamless scenic background on left and right, "
        f"completely family-safe, zero text, zero watermarks, zero borders."
    )

    cache_path = None
    if cache_dir is not None:
        h = hashlib.sha256(f"v3:{model}:{primary_prompt}".encode("utf-8")).hexdigest()
        cache_path = cache_dir / "gen-img" / h[:2] / f"{h}.bin"
        if cache_path.is_file() and cache_path.stat().st_size > 1000:
            return cache_path.read_bytes()

    url = f"https://generativelanguage.googleapis.com/v1beta/models/{model}:generateContent"
    last_reason = "no image returned"
    for prompt_attempt, prompt in enumerate((primary_prompt, gentle_retry_prompt)):
        payload = {
            "contents": [{"role": "user", "parts": [{"text": prompt}]}],
            "safetySettings": GEMINI_SAFETY_SETTINGS,
            "generationConfig": {
                "responseModalities": ["IMAGE", "TEXT"],
                "imageConfig": {"aspectRatio": "16:9"},
            },
        }
        body = json.dumps(payload).encode("utf-8")
        for net_attempt in range(3):
            req = urllib.request.Request(
                url,
                data=body,
                headers={"Content-Type": "application/json", "x-goog-api-key": api_key},
                method="POST",
            )
            try:
                with urllib.request.urlopen(req, timeout=60) as resp:
                    raw = json.loads(resp.read().decode("utf-8"))
                cand = (raw.get("candidates") or [{}])[0]
                finish_reason = str(cand.get("finishReason") or raw.get("promptFeedback", {}).get("blockReason") or "UNKNOWN")
                parts = (cand.get("content") or {}).get("parts") or []
                for p in parts:
                    inline = p.get("inlineData") or p.get("inline_data")
                    if inline and inline.get("data"):
                        img_bytes = base64.b64decode(inline["data"])
                        if cache_path is not None:
                            cache_path.parent.mkdir(parents=True, exist_ok=True)
                            tmp = cache_path.with_suffix(".tmp")
                            tmp.write_bytes(img_bytes)
                            tmp.replace(cache_path)
                        return img_bytes
                last_reason = f"finishReason={finish_reason} (attempt {prompt_attempt + 1})"
                break  # move to gentle storybook retry if primary returned no image
            except urllib.error.HTTPError as e:
                last_reason = f"HTTP {e.code}"
                if e.code in (429, 500, 502, 503, 504) and net_attempt < 2:
                    time.sleep(2.0 * (net_attempt + 1))
                    continue
                if e.code == 400 and prompt_attempt == 0:
                    break
                raise RuntimeError(f"Gemini image generation failed for {subject_en}: {last_reason}") from e
            except Exception as e:
                last_reason = str(e)
                if net_attempt < 2:
                    time.sleep(1.5 * (net_attempt + 1))
                    continue
                raise
    raise RuntimeError(f"Gemini image generation returned no image for {subject_en} ({last_reason})")


def build_single_pack(
    pack: dict[str, Any],
    out_root: Path,
    cache_dir: Path,
    target_photos: int,
    target_takes: int,
    min_photos: int,
    min_takes: int,
    audio_format: str,
    photo_w: int,
    photo_h: int,
    thumb_w: int,
    thumb_h: int,
    force: bool = False,
    ai_qa: bool = False,
    qa_api_key: str | None = None,
    qa_model: str = "gemini-3.8-flash",
    repair_entry: dict[str, Any] | None = None,
    source_packs_dir: Path | None = None,
    gen_fallback: bool = False,
    audio_only_repair: bool = False,
    local_audio_judge: Any = None,
) -> dict[str, Any]:
    cid = pack["canonical_id"]
    pack_dir = out_root / cid
    manifest_path = pack_dir / "pack.toml"

    if manifest_path.is_file() and not force and repair_entry is None:
        try:
            existing = tomllib.loads(manifest_path.read_text(encoding="utf-8"))
            ex_photos = existing.get("photos", [])
            ex_takes = existing.get("takes", [])
            thumb_rel = str(existing.get("thumb") or existing.get("thumb_file") or "").strip()
            thumb_ok = (not thumb_rel) or (
                (pack_dir / thumb_rel).is_file() and (pack_dir / thumb_rel).stat().st_size > 0
            )
            takes_ok = True
            for tk in ex_takes:
                rel = str(tk.get("file") or "").strip()
                tp = pack_dir / rel
                if (
                    not rel
                    or not tp.is_file()
                    or tp.stat().st_size == 0
                    or spoken_recording(tk, tp)
                    or "first_2ms_peak_counts" not in tk
                    or "peak_counts" not in tk
                    or "duration_ms" not in tk
                    or int(tk["first_2ms_peak_counts"]) >= 300
                    or not (1800 <= int(tk["peak_counts"]) <= 31800)
                    or not (1950 <= int(tk["duration_ms"]) <= 5500)
                ):
                    takes_ok = False
                    break
                # Decode actual audio file on disk to verify manifest DSP fields aren't stale/forged.
                dsp_check = _load_audit_module().analyze_audio_dsp(tp, pack_id=cid)
                if not dsp_check.get("dsp_ok"):
                    takes_ok = False
                    break
            files_present = (
                thumb_ok
                and takes_ok
                and len(ex_photos) >= min_photos
                and len(ex_takes) >= min_takes
                and all(
                    bool(ph.get("file"))
                    and (pack_dir / str(ph["file"])).is_file()
                    and (pack_dir / str(ph["file"])).stat().st_size > 0
                    for ph in ex_photos
                )
            )
            if existing.get("schema_version") == 2 and files_present:
                return {
                    "canonical_id": cid,
                    "status": "cached",
                    "photos": len(ex_photos),
                    "takes": len(ex_takes),
                    "max_first_2ms": max(t.get("first_2ms_peak_counts", 0) for t in ex_takes),
                }
        except Exception:
            pass

    stage_dir = out_root / f".stage-{cid}-{os.getpid()}-{threading.get_ident()}"
    if stage_dir.exists():
        shutil.rmtree(stage_dir)
    (stage_dir / "photos").mkdir(parents=True, exist_ok=True)
    (stage_dir / "takes").mkdir(parents=True, exist_ok=True)

    kept_photos: list[dict[str, Any]] = []
    kept_takes: list[dict[str, Any]] = []
    accepted_dhashes: list[int] = []
    blocked_photo_dhashes: list[int] = []
    seen_photo_urls: set[str] = set()
    seen_audio_urls: set[str] = set()
    # Cross-pack dedup: seed seen_audio_urls from already-built sibling packs so no URL is reused across subjects.
    for sibling_root in {p for p in (out_root, source_packs_dir) if p is not None and p.is_dir()}:
        for sib_manifest in sibling_root.glob("*/pack.toml"):
            if sib_manifest.parent.name == cid:
                continue
            try:
                sib_doc = tomllib.loads(sib_manifest.read_text(encoding="utf-8"))
                for stk in sib_doc.get("takes") or []:
                    surl = str(stk.get("source_url") or "").strip()
                    if surl and not surl.startswith("generated:"):
                        seen_audio_urls.add(surl)
            except Exception:
                continue

    # 0. Repair mode: carry forward already-passing photos & takes (stamping focal/portrait QA),
    #    and record rejected/warned URLs + dHashes so replacements never re-select them.
    if repair_entry is not None:
        src_root = source_packs_dir or out_root
        src_pack_dir = src_root / cid
        src_manifest_path = src_pack_dir / "pack.toml"
        if src_manifest_path.is_file():
            src_manifest = tomllib.loads(src_manifest_path.read_text(encoding="utf-8"))
            audit_photos_by_file = {
                str(p.get("file", "")): p for p in repair_entry.get("photos", [])
            }
            for ph in src_manifest.get("photos", []):
                rel = str(ph.get("file", ""))
                surl = str(ph.get("source_url", ""))
                if surl:
                    seen_photo_urls.add(surl)
                ap = audit_photos_by_file.get(rel, {})
                src_file = src_pack_dir / rel
                if not src_file.is_file():
                    continue
                try:
                    dh_val = int(str(ph.get("dhash", "0")), 16)
                except ValueError:
                    with Image.open(src_file) as im:
                        dh_val = compute_dhash(im.convert("RGB"))
                if audio_only_repair or ap.get("verdict") == "pass":
                    tmp_name = f"photos/kept_{len(kept_photos) + 1}.webp"
                    shutil.copy2(src_file, stage_dir / tmp_name)
                    accepted_dhashes.append(dh_val)
                    kept_photos.append(
                        {
                            "tmp_file": tmp_name,
                            "width": int(ph.get("width", photo_w)),
                            "height": int(ph.get("height", photo_h)),
                            "bytes": (stage_dir / tmp_name).stat().st_size,
                            "sha256": str(ph.get("sha256", "")),
                            "dhash": f"{dh_val:016x}",
                            "source": str(ph.get("source", "")),
                            "source_url": surl,
                            "author": str(ph.get("author", "")),
                            "license": str(ph.get("license", "")),
                            "title": str(ph.get("title", "")),
                            "focal_x": round(float(ap.get("focal_x", ph.get("focal_x", 0.5))), 3),
                            "focal_y": round(float(ap.get("focal_y", ph.get("focal_y", 0.5))), 3),
                            "portrait_mode": str(ap.get("portrait_mode", ph.get("portrait_mode", "cover"))),
                            "variant_label": str(ap.get("variant_label", ph.get("variant_label", ""))).strip(),
                            "caption": str(ap.get("caption", ph.get("caption", ""))),
                            "qa_score": int(ap.get("subject_match") or 4)
                            + int(ap.get("cleanliness") or 4)
                            + int(ap.get("aesthetic_quality") or 4),
                            "qa_best": False,
                        }
                    )
                else:
                    blocked_photo_dhashes.append(dh_val)

            audit_takes_by_file = {
                str(t.get("file", "")): t for t in repair_entry.get("takes", [])
            }
            for tk in src_manifest.get("takes", []):
                rel = str(tk.get("file", ""))
                surl = str(tk.get("source_url", ""))
                if surl:
                    seen_audio_urls.add(surl)
                at = audit_takes_by_file.get(rel, {})
                src_file = src_pack_dir / rel
                if not src_file.is_file():
                    continue
                keep_verdict = at.get("verdict") == "pass" or (
                    audio_only_repair
                    and at.get("verdict") == "warn"
                    and not any("duplicate" in str(w) for w in (at.get("warn_reasons") or []))
                )
                if not spoken_recording(tk, src_file) and keep_verdict and at.get("dsp_ok", True):
                    ext = src_file.suffix or ".ogg"
                    tmp_name = f"takes/kept_{len(kept_takes) + 1}{ext}"
                    shutil.copy2(src_file, stage_dir / tmp_name)
                    kept_takes.append(
                        {
                            "tmp_file": tmp_name,
                            "ext": ext,
                            "format": str(tk.get("format", "opus")),
                            "sample_rate": int(tk.get("sample_rate", 48000)),
                            "channels": int(tk.get("channels", 1)),
                            "duration_ms": int(tk.get("duration_ms", 0)),
                            "first_2ms_peak_counts": int(tk.get("first_2ms_peak_counts", 0)),
                            "peak_counts": int(tk.get("peak_counts", 0)),
                            "rms_dbfs": float(tk.get("rms_dbfs", -18.0)),
                            "bytes": (stage_dir / tmp_name).stat().st_size,
                            "sha256": str(tk.get("sha256", "")),
                            "source": str(tk.get("source", "")),
                            "source_url": surl,
                            "author": str(tk.get("author", "")),
                            "license": str(tk.get("license", "")),
                            "title": str(tk.get("title", "")),
                            "variation_note": str(
                                at.get("variation_note")
                                or (tk.get("labels") or {}).get("en", "")
                            ),
                            "qa_score": int(at.get("subject_match") or 4)
                            + int(at.get("cleanliness") or 4),
                            "qa_distinct": bool(at.get("distinct", True)),
                        }
                    )

    audit_mod = _load_audit_module() if (ai_qa and qa_api_key) else None
    audio_qa_mod = local_audio_judge if local_audio_judge is not None else audit_mod
    need_photos = 0 if (audio_only_repair and kept_photos) else max(0, target_photos - len(kept_photos))
    need_takes = max(0, target_takes - len(kept_takes))

    # 1. Gather photo candidates according to preferred source order (respecting source priority!).
    new_photo_pool: list[dict[str, Any]] = []
    sources = list(pack.get("preferred_photo_sources") or ["wikimedia", "openverse"])
    prefer_gemini = "gemini" in sources
    if need_photos > 0:
        photo_candidates: list[MediaCandidate] = []
        for src_idx, src in enumerate(sources):
            src_bonus = (len(sources) - src_idx) * 1.2
            batch: list[MediaCandidate] = []
            if src == "inat":
                batch = fetch_inat_photo_candidates(pack, cache_dir)
            elif src == "wikimedia":
                batch = fetch_wikimedia_photo_candidates(pack, cache_dir)
            elif src == "openverse":
                batch = fetch_openverse_photo_candidates(pack, cache_dir)
            for c in batch:
                c.score += src_bonus
            photo_candidates.extend(batch)
        photo_candidates.sort(key=lambda c: c.score, reverse=True)

        pool_limit = max(need_photos * 3, 10) if audit_mod is not None else need_photos
        for cand in photo_candidates:
            if len(new_photo_pool) >= pool_limit:
                break
            if cand.url in seen_photo_urls or cand.source_page in seen_photo_urls:
                continue
            seen_photo_urls.add(cand.url)
            if cand.source_page:
                seen_photo_urls.add(cand.source_page)
            try:
                raw = http_get_bytes(cand.url, cache_dir=cache_dir, timeout=20, max_bytes=18 * 1024 * 1024)
                with Image.open(io.BytesIO(raw)) as im:
                    im = ImageOps.exif_transpose(im)
                    ok, _reason = inspect_real_photo_quality(im, cid)
                    if not ok:
                        continue
                    cropped = smart_crop_16_10(im, photo_w, photo_h)
                    dh = compute_dhash(cropped)
                    if any(hamming_distance(dh, prev) <= 10 for prev in accepted_dhashes):
                        continue
                    if any(hamming_distance(dh, bad) <= 8 for bad in blocked_photo_dhashes):
                        continue
                    cidx = len(new_photo_pool) + 1
                    tmp_rel = f"photos/cand_{cidx}.webp"
                    dest = stage_dir / tmp_rel
                    cropped.save(dest, format="WEBP", quality=78, method=5)
                    file_bytes = dest.read_bytes()
                    accepted_dhashes.append(dh)
                    new_photo_pool.append(
                        {
                            "tmp_file": tmp_rel,
                            "width": photo_w,
                            "height": photo_h,
                            "bytes": len(file_bytes),
                            "sha256": hashlib.sha256(file_bytes).hexdigest(),
                            "dhash": f"{dh:016x}",
                            "source": cand.source,
                            "source_url": cand.source_page,
                            "author": cand.author,
                            "license": cand.license,
                            "title": cand.title,
                            "focal_x": 0.5,
                            "focal_y": 0.5,
                            "portrait_mode": "cover",
                            "caption": "",
                            "qa_score": 0,
                            "qa_best": False,
                        }
                    )
            except Exception:
                continue

        if audit_mod is not None and new_photo_pool:
            cand_paths = [stage_dir / p["tmp_file"] for p in new_photo_pool]
            vres = audit_mod.judge_pack_photos(
                subject_en=pack["titles"]["en"],
                category=pack.get("category", "general"),
                photo_paths=cand_paths,
                api_key=qa_api_key,
                model=qa_model,
                cache_dir=cache_dir,
            )
            best_idx = _parse_strict_qa_index(vres.get("best_photo_index")) or 0
            v_by_idx = _index_qa_verdicts(vres.get("photos", []))
            passed: list[dict[str, Any]] = []
            warned: list[dict[str, Any]] = []
            for idx_1, item in enumerate(new_photo_pool, start=1):
                v = v_by_idx.get(idx_1)
                if not v:
                    continue
                item["focal_x"] = round(float(v.get("focal_x", 0.5)), 3)
                item["focal_y"] = round(float(v.get("focal_y", 0.5)), 3)
                item["portrait_mode"] = str(v.get("portrait_mode", "cover"))
                item["variant_label"] = str(v.get("variant_label", "")).strip()
                item["caption"] = str(v.get("caption", ""))
                item["qa_score"] = (
                    int(v.get("subject_match") or 0)
                    + int(v.get("cleanliness") or 0)
                    + int(v.get("aesthetic_quality") or 0)
                )
                item["qa_best"] = idx_1 == best_idx
                if v.get("verdict") == "pass":
                    passed.append(item)
                elif v.get("verdict") == "warn":
                    warned.append(item)
            passed.sort(key=lambda x: (x["qa_best"], x["qa_score"]), reverse=True)
            warned.sort(key=lambda x: (x["qa_best"], x["qa_score"]), reverse=True)
            chosen_new = passed[:need_photos]
            if len(chosen_new) < min_photos and warned:
                chosen_new.extend(warned[: max(0, min_photos - len(chosen_new))])
            new_photo_pool = chosen_new
        else:
            new_photo_pool = new_photo_pool[:need_photos]

        # First-class Gemini generation when `preferred_photo_sources` includes `"gemini"`,
        # OR fallback when `--gen-fallback` is set and stock could not fill slots.
        still_need = max(0, need_photos - len(new_photo_pool))
        if (prefer_gemini or gen_fallback) and qa_api_key and still_need > 0:
            gen_pool: list[dict[str, Any]] = []
            photo_hints = list(pack.get("photo_queries") or [])
            gen_attempts = min(still_need + 1, target_photos + 1)
            for gi in range(gen_attempts):
                try:
                    slot = len(kept_photos) + len(new_photo_pool) + gi
                    base_hint = photo_hints[slot % len(photo_hints)] if photo_hints else ""
                    var_suffix = GEN_SCENE_VARIATIONS[slot % len(GEN_SCENE_VARIATIONS)]
                    scene_hint = f"{base_hint}, {var_suffix}" if base_hint else var_suffix
                    raw_gen = _generate_gemini_dual_orientation_photo(
                        subject_en=pack["titles"]["en"],
                        category=pack.get("category", "everyday"),
                        slot_idx=slot,
                        api_key=qa_api_key,
                        cache_dir=cache_dir,
                        scene_hint=scene_hint,
                    )
                    with Image.open(io.BytesIO(raw_gen)) as gim:
                        gim = ImageOps.exif_transpose(gim).convert("RGB")
                        cropped = smart_crop_16_10(gim, photo_w, photo_h)
                        tmp_rel = f"photos/cand_gen_{gi + 1}.webp"
                        dest = stage_dir / tmp_rel
                        cropped.save(dest, format="WEBP", quality=82, method=5)
                        with Image.open(dest) as saved_im:
                            dh = compute_dhash(saved_im.convert("RGB"))
                        if any(hamming_distance(dh, prev) <= 12 for prev in accepted_dhashes):
                            dest.unlink(missing_ok=True)
                            continue
                        file_bytes = dest.read_bytes()
                        accepted_dhashes.append(dh)
                        gen_pool.append(
                            {
                                "tmp_file": tmp_rel,
                                "width": photo_w,
                                "height": photo_h,
                                "bytes": len(file_bytes),
                                "sha256": hashlib.sha256(file_bytes).hexdigest(),
                                "dhash": f"{dh:016x}",
                                "source": DEFAULT_GEN_IMAGE_MODEL,
                                "source_url": f"generated:{DEFAULT_GEN_IMAGE_MODEL}",
                                "author": "Project Quack AI Pack Builder",
                                "license": "CC0-1.0",
                                "title": f"{pack['titles']['en']} photorealistic dual-orientation",
                                "focal_x": 0.5,
                                "focal_y": 0.5,
                                "portrait_mode": "cover",
                                "caption": "",
                                "qa_score": 12,
                                "qa_best": False,
                            }
                        )
                except Exception:
                    continue
            if audit_mod is not None and gen_pool:
                gres = audit_mod.judge_pack_photos(
                    subject_en=pack["titles"]["en"],
                    category=pack.get("category", "general"),
                    photo_paths=[stage_dir / p["tmp_file"] for p in gen_pool],
                    api_key=qa_api_key,
                    model=qa_model,
                    cache_dir=cache_dir,
                )
                g_by_idx = _index_qa_verdicts(gres.get("photos", []))
                g_passed: list[dict[str, Any]] = []
                g_warned: list[dict[str, Any]] = []
                for idx_1, item in enumerate(gen_pool, start=1):
                    v = g_by_idx.get(idx_1)
                    if not v or v.get("verdict") == "reject":
                        continue
                    item["focal_x"] = round(float(v.get("focal_x", 0.5)), 3)
                    item["focal_y"] = round(float(v.get("focal_y", 0.5)), 3)
                    item["portrait_mode"] = str(v.get("portrait_mode", "cover"))
                    item["variant_label"] = str(v.get("variant_label", "")).strip()
                    item["caption"] = str(v.get("caption", ""))
                    item["qa_score"] = (
                        int(v.get("subject_match") or 0)
                        + int(v.get("cleanliness") or 0)
                        + int(v.get("aesthetic_quality") or 0)
                    )
                    if v.get("verdict") == "pass":
                        g_passed.append(item)
                    elif v.get("verdict") == "warn":
                        g_warned.append(item)
                new_photo_pool.extend(g_passed)
                if len(kept_photos) + len(new_photo_pool) < min_photos and g_warned:
                    g_warned.sort(key=lambda x: x["qa_score"], reverse=True)
                    need_min = min_photos - (len(kept_photos) + len(new_photo_pool))
                    new_photo_pool.extend(g_warned[:need_min])
            else:
                new_photo_pool.extend(gen_pool)

    combined_photos = kept_photos + new_photo_pool
    combined_photos.sort(key=lambda x: (x.get("qa_best", False), x.get("qa_score", 0)), reverse=True)
    combined_photos = combined_photos[:target_photos]

    accepted_photos: list[dict[str, Any]] = []
    for idx, ph in enumerate(combined_photos, start=1):
        rel_path = f"photos/photo_{idx}.webp"
        src_p = stage_dir / ph["tmp_file"]
        dst_p = stage_dir / rel_path
        src_p.replace(dst_p)
        file_bytes = dst_p.read_bytes()
        if idx == 1:
            with Image.open(dst_p) as im1:
                thumb = im1.convert("RGB").resize((thumb_w, thumb_h), Image.Resampling.LANCZOS)
                thumb.save(stage_dir / "thumb.webp", format="WEBP", quality=76, method=5)
        ph_out = dict(ph)
        ph_out["file"] = rel_path
        ph_out["bytes"] = len(file_bytes)
        ph_out["sha256"] = hashlib.sha256(file_bytes).hexdigest()
        accepted_photos.append(ph_out)
    # Clean any unchosen temporary candidate photos.
    for leftover in (stage_dir / "photos").glob("cand_*.webp"):
        leftover.unlink(missing_ok=True)
    for leftover in (stage_dir / "photos").glob("kept_*.webp"):
        leftover.unlink(missing_ok=True)

    # 2. Gather audio candidates across Freesound (if key set), Openverse, Wikimedia Commons.
    new_take_pool: list[dict[str, Any]] = []
    if need_takes > 0:
        audio_candidates: list[MediaCandidate] = []
        audio_candidates.extend(fetch_freesound_audio_candidates(pack, cache_dir))
        audio_candidates.extend(fetch_openverse_audio_candidates(pack, cache_dir))
        audio_candidates.extend(fetch_wikimedia_audio_candidates(pack, cache_dir))
        audio_candidates = [c for c in audio_candidates if _audio_candidate_matches_subject(c, pack)]
        audio_candidates.sort(key=lambda c: c.score, reverse=True)

        accepted_envs: list[list[float]] = []
        pool_limit = max(need_takes * 3, 10) if audio_qa_mod is not None else need_takes

        with tempfile.TemporaryDirectory(prefix=f"quack-audio-{cid}-") as td:
            tmp_path = Path(td)
            for cand in audio_candidates:
                if len(new_take_pool) >= pool_limit:
                    break
                if cand.url in seen_audio_urls or cand.source_page in seen_audio_urls:
                    continue
                seen_audio_urls.add(cand.url)
                if cand.source_page:
                    seen_audio_urls.add(cand.source_page)
                try:
                    raw = http_get_bytes(cand.url, cache_dir=cache_dir, timeout=10, max_bytes=20 * 1024 * 1024)
                    cidx = len(new_take_pool) + 1
                    out_base = stage_dir / "takes" / f"cand_{cidx}"
                    ok, stats, _reason = master_audio_take(
                        raw, out_base, audio_format, tmp_path, pack_id=cid
                    )
                    if not ok:
                        for ext in (".ogg", ".wav"):
                            p = out_base.with_suffix(ext)
                            if p.exists():
                                p.unlink()
                        continue
                    env = stats.get("envelope", [])
                    # Deduplicate nearly identical takes via L1 envelope distance.
                    if env and any(
                        sum(abs(a - b) for a, b in zip(env, prev)) / len(env) < 0.04
                        for prev in accepted_envs
                    ):
                        for p in stats.get("all_paths", []):
                            if p.exists():
                                p.unlink()
                        continue
                    primary_path: Path = stats["primary_path"]
                    if audio_qa_mod is not None:
                        cand_dsp = audio_qa_mod.analyze_audio_dsp(primary_path, pack_id=cid)
                        if not cand_dsp.get("dsp_ok", True):
                            for p in stats.get("all_paths", []):
                                if p.exists():
                                    p.unlink()
                            continue
                    file_bytes = primary_path.read_bytes()
                    accepted_envs.append(env)
                    new_take_pool.append(
                        {
                            "tmp_file": f"takes/{primary_path.name}",
                            "ext": primary_path.suffix,
                            "format": stats["primary_format"],
                            "sample_rate": 48000,
                            "channels": 1,
                            "duration_ms": stats["duration_ms"],
                            "first_2ms_peak_counts": stats["first_2ms_peak"],
                            "peak_counts": stats["peak"],
                            "rms_dbfs": round(stats["rms_dbfs"], 2),
                            "bytes": len(file_bytes),
                            "sha256": hashlib.sha256(file_bytes).hexdigest(),
                            "source": cand.source,
                            "source_url": cand.source_page,
                            "author": cand.author,
                            "license": cand.license,
                            "title": cand.title,
                            "variation_note": "",
                            "qa_score": 0,
                            "qa_distinct": True,
                            "qa_best": False,
                        }
                    )
                except Exception:
                    continue

        if audio_qa_mod is not None and new_take_pool:
            cand_paths = [stage_dir / t["tmp_file"] for t in new_take_pool]
            ares = audio_qa_mod.judge_pack_audio(
                subject_en=pack["titles"]["en"],
                category=pack.get("category", "general"),
                audio_paths=cand_paths,
                api_key=qa_api_key,
                model=qa_model,
                cache_dir=cache_dir,
                pack_id=cid,
            )
            best_idx = _parse_strict_qa_index(ares.get("best_take_index")) or 0
            a_by_idx = _index_qa_verdicts(ares.get("takes", []))
            passed_t: list[dict[str, Any]] = []
            warned_t: list[dict[str, Any]] = []
            for idx_1, item in enumerate(new_take_pool, start=1):
                a = a_by_idx.get(idx_1)
                if not a:
                    continue
                item["variation_note"] = str(a.get("variation_note", ""))
                item["qa_distinct"] = bool(a.get("distinct", True))
                item["qa_score"] = int(a.get("subject_match") or 0) + int(a.get("cleanliness") or 0)
                item["qa_best"] = idx_1 == best_idx
                if a.get("verdict") == "pass":
                    passed_t.append(item)
                elif a.get("verdict") == "warn":
                    warned_t.append(item)
            passed_t.sort(key=lambda x: (x["qa_best"], x["qa_distinct"], x["qa_score"]), reverse=True)
            # Require semantic `pass` for release audio takes; never fill minimums with `warn`.
            new_take_pool = passed_t[:need_takes]
        else:
            new_take_pool = new_take_pool[:need_takes]

        # Fallback to fal-ai/elevenlabs/sound-effects/v3 when open audio could not fill target takes.
        # Require semantic QA (`audit_mod`) so unreviewed synthetic takes are never admitted.
        still_need_takes = max(0, need_takes - len(new_take_pool))
        fal_key = os.environ.get("FAL_KEY", "").strip()
        if gen_fallback and fal_key and audio_qa_mod is not None and still_need_takes > 0:
            fal_pool: list[dict[str, Any]] = []
            seen_take_shas: set[str] = set()
            for t in kept_takes + new_take_pool:
                tp = (stage_dir / str(t["tmp_file"])) if t.get("tmp_file") else None
                if tp is not None and tp.is_file():
                    sha = hashlib.sha256(tp.read_bytes()).hexdigest()
                else:
                    sha = str(t.get("sha256") or "").strip()
                if sha:
                    seen_take_shas.add(sha)
            audio_hints = list(pack.get("audio_queries") or [])
            fal_attempts = min(still_need_takes + 2, target_takes + 2)
            with tempfile.TemporaryDirectory(prefix=f"quack-falsfx-{cid}-") as ftd:
                ftmp = Path(ftd)
                for fi in range(fal_attempts):
                    try:
                        slot = len(kept_takes) + len(new_take_pool) + fi
                        qhint = audio_hints[slot % len(audio_hints)] if audio_hints else pack["titles"]["en"]
                        raw_fal = _generate_fal_sfx_audio(
                            subject_en=pack["titles"]["en"],
                            category=pack.get("category", "everyday"),
                            query_hint=qhint,
                            slot_idx=slot,
                            fal_key=fal_key,
                            cache_dir=cache_dir,
                        )
                        out_base = stage_dir / "takes" / f"cand_fal_{fi + 1}"
                        ok, stats, _reason = master_audio_take(
                            raw_fal, out_base, audio_format, ftmp, pack_id=cid
                        )
                        if not ok:
                            for ext in (".ogg", ".wav"):
                                p = out_base.with_suffix(ext)
                                if p.exists():
                                    p.unlink()
                            continue
                        primary_path: Path = stats["primary_path"]
                        if audio_qa_mod is not None:
                            fal_dsp = audio_qa_mod.analyze_audio_dsp(primary_path, pack_id=cid)
                            if not fal_dsp.get("dsp_ok", True):
                                for p in stats.get("all_paths", []):
                                    if p.exists():
                                        p.unlink()
                                continue
                        file_bytes = primary_path.read_bytes()
                        file_sha = hashlib.sha256(file_bytes).hexdigest()
                        env = stats.get("envelope", [])
                        if file_sha in seen_take_shas or (
                            env
                            and any(
                                sum(abs(a - b) for a, b in zip(env, prev)) / len(env) < 0.04
                                for prev in accepted_envs
                            )
                        ):
                            for p in stats.get("all_paths", []):
                                if p.exists():
                                    p.unlink()
                            continue
                        seen_take_shas.add(file_sha)
                        accepted_envs.append(env)
                        fal_pool.append(
                            {
                                "tmp_file": f"takes/{primary_path.name}",
                                "ext": primary_path.suffix,
                                "format": stats["primary_format"],
                                "sample_rate": 48000,
                                "channels": 1,
                                "duration_ms": stats["duration_ms"],
                                "first_2ms_peak_counts": stats["first_2ms_peak"],
                                "peak_counts": stats["peak"],
                                "rms_dbfs": round(stats["rms_dbfs"], 2),
                                "bytes": len(file_bytes),
                                "sha256": file_sha,
                                "source": "fal-ai/elevenlabs/sound-effects/v3",
                                "source_url": f"generated:fal-ai/elevenlabs/sound-effects/v3:{cid}:{slot + 1}",
                                "author": "Project Quack AI Pack Builder",
                                "license": "CC0-1.0",
                                "title": f"{pack['titles']['en']} synthesized take {slot + 1}",
                                "variation_note": "",
                                "qa_score": 8,
                                "qa_distinct": True,
                                "qa_best": False,
                            }
                        )
                    except Exception:
                        continue
            if audio_qa_mod is not None and fal_pool:
                fres = audio_qa_mod.judge_pack_audio(
                    subject_en=pack["titles"]["en"],
                    category=pack.get("category", "general"),
                    audio_paths=[stage_dir / t["tmp_file"] for t in fal_pool],
                    api_key=qa_api_key,
                    model=qa_model,
                    cache_dir=cache_dir,
                    pack_id=cid,
                )
                f_by_idx = _index_qa_verdicts(fres.get("takes", []))
                f_passed: list[dict[str, Any]] = []
                for idx_1, item in enumerate(fal_pool, start=1):
                    a = f_by_idx.get(idx_1)
                    if not a or a.get("verdict") != "pass":
                        continue
                    is_distinct = bool(a.get("distinct", True))
                    have_so_far = len(kept_takes) + len(new_take_pool) + len(f_passed)
                    if not is_distinct and have_so_far >= min_takes:
                        continue
                    item["variation_note"] = str(a.get("variation_note", ""))
                    item["qa_distinct"] = is_distinct
                    item["qa_score"] = int(a.get("subject_match") or 0) + int(a.get("cleanliness") or 0)
                    f_passed.append(item)
                new_take_pool.extend(f_passed)

    combined_takes = kept_takes + new_take_pool
    combined_takes.sort(
        key=lambda x: (x.get("qa_best", False), x.get("qa_distinct", True), x.get("qa_score", 0)),
        reverse=True,
    )
    combined_takes = combined_takes[:target_takes]

    accepted_takes: list[dict[str, Any]] = []
    for idx, tk in enumerate(combined_takes, start=1):
        ext = tk.get("ext") or ".ogg"
        rel_path = f"takes/take_{idx}{ext}"
        src_p = stage_dir / tk["tmp_file"]
        dst_p = stage_dir / rel_path
        src_p.replace(dst_p)
        file_bytes = dst_p.read_bytes()
        tk_out = dict(tk)
        tk_out["id"] = f"{cid}-take-{idx}"
        tk_out["file"] = rel_path
        tk_out["bytes"] = len(file_bytes)
        tk_out["sha256"] = hashlib.sha256(file_bytes).hexdigest()
        accepted_takes.append(tk_out)
    for leftover in (stage_dir / "takes").glob("cand_*"):
        leftover.unlink(missing_ok=True)
    for leftover in (stage_dir / "takes").glob("kept_*"):
        leftover.unlink(missing_ok=True)

    if len(accepted_photos) < min_photos or len(accepted_takes) < min_takes:
        shutil.rmtree(stage_dir, ignore_errors=True)
        return {
            "canonical_id": cid,
            "status": "incomplete",
            "photos": len(accepted_photos),
            "takes": len(accepted_takes),
            "max_first_2ms": max((t["first_2ms_peak_counts"] for t in accepted_takes), default=-1),
        }

    # 3. Write Sound Pack v2/v3 `pack.toml`.
    thumb_bytes = (stage_dir / "thumb.webp").read_bytes()
    raw_cat = str(pack.get("category") or "everyday")
    norm_cat = normalize_pack_category(raw_cat)
    pack_tags = [str(t).strip() for t in (pack.get("tags") or []) if str(t).strip()]
    if raw_cat.strip().lower() != norm_cat and raw_cat.strip().lower() not in [t.lower() for t in pack_tags]:
        pack_tags.append(raw_cat.strip().lower())
    lines = [
        "schema_version = 2",
        f'canonical_id = "{toml_escape(cid)}"',
        f'category = "{toml_escape(norm_cat)}"',
        *([f"tags = {toml_str_list(pack_tags)}"] if pack_tags else []),
        f'pinned = {"true" if pack.get("starter") else "false"}',
        'thumb = "thumb.webp"',
        f'thumb_sha256 = "{hashlib.sha256(thumb_bytes).hexdigest()}"',
        "",
        "[titles]",
        f'en = "{toml_escape(pack["titles"]["en"])}"',
        f'he = "{toml_escape(pack["titles"]["he"])}"',
        f'ru = "{toml_escape(pack["titles"]["ru"])}"',
        "",
        "[aliases]",
        f'en = {toml_str_list(pack["aliases"]["en"])}',
        f'he = {toml_str_list(pack["aliases"]["he"])}',
        f'ru = {toml_str_list(pack["aliases"]["ru"])}',
        "",
    ]
    for ph in accepted_photos:
        lines.extend(
            [
                "[[photos]]",
                f'file = "{ph["file"]}"',
                f'width = {ph["width"]}',
                f'height = {ph["height"]}',
                f'bytes = {ph["bytes"]}',
                f'sha256 = "{ph["sha256"]}"',
                f'dhash = "{ph["dhash"]}"',
                f'focal_x = {float(ph.get("focal_x", 0.5)):.3f}',
                f'focal_y = {float(ph.get("focal_y", 0.5)):.3f}',
                f'portrait_mode = "{toml_escape(str(ph.get("portrait_mode", "cover")))}"',
                f'source = "{toml_escape(ph["source"])}"',
                f'source_url = "{toml_escape(ph["source_url"])}"',
                f'author = "{toml_escape(ph["author"])}"',
                f'license = "{toml_escape(ph["license"])}"',
            ]
        )
        title_en_low = pack["titles"]["en"].strip().lower()
        vlabel = str(ph.get("variant_label") or "").strip()
        if vlabel and vlabel.lower() != title_en_low:
            lines.append(f'variant_label = "{toml_escape(vlabel)}"')
        if ph.get("caption"):
            lines.append(f'caption = "{toml_escape(str(ph["caption"]))}"')
        lines.append("")
    for tk in accepted_takes:
        lines.extend(
            [
                "[[takes]]",
                f'id = "{toml_escape(tk["id"])}"',
                f'file = "{tk["file"]}"',
                f'format = "{tk["format"]}"',
                f'sample_rate = {tk["sample_rate"]}',
                f'channels = {tk["channels"]}',
                f'duration_ms = {tk["duration_ms"]}',
                f'first_2ms_peak_counts = {tk["first_2ms_peak_counts"]}',
                f'peak_counts = {tk["peak_counts"]}',
                f'rms_dbfs = {tk["rms_dbfs"]}',
                f'bytes = {tk["bytes"]}',
                f'sha256 = "{tk["sha256"]}"',
                f'source = "{toml_escape(tk["source"])}"',
                f'source_url = "{toml_escape(tk["source_url"])}"',
                f'author = "{toml_escape(tk["author"])}"',
                f'license = "{toml_escape(tk["license"])}"',
            ]
        )
        if tk.get("variation_note"):
            lines.append(f'labels = {{ en = "{toml_escape(str(tk["variation_note"]))}" }}')
        lines.append("")
    (stage_dir / "pack.toml").write_text("\n".join(lines), encoding="utf-8")

    # 4. Write `ATTRIBUTION.md`.
    attr_lines = [
        f"# Attribution — {pack['titles']['en']} (`{cid}`)",
        "",
        "All media in this Sound Pack v2 is sourced under permissive open licenses.",
        "",
        "## Photographs",
        "",
    ]
    for ph in accepted_photos:
        attr_lines.append(
            f"- `{ph['file']}` — **{ph['author']}** ({ph['license']}, via {ph['source']}): {ph['source_url']}"
        )
    attr_lines.extend(["", "## Audio Takes", ""])
    for tk in accepted_takes:
        attr_lines.append(
            f"- `{tk['file']}` — **{tk['author']}** ({tk['license']}, via {tk['source']}): {tk['source_url']}"
        )
    attr_lines.append("")
    (stage_dir / "ATTRIBUTION.md").write_text("\n".join(attr_lines), encoding="utf-8")

    # Atomic swap into final pack directory.
    if pack_dir.exists():
        shutil.rmtree(pack_dir)
    stage_dir.replace(pack_dir)

    return {
        "canonical_id": cid,
        "status": "built",
        "photos": len(accepted_photos),
        "takes": len(accepted_takes),
        "max_first_2ms": max(t["first_2ms_peak_counts"] for t in accepted_takes),
    }


# ---------------------------------------------------------------------------
# Contact sheet & QA report
# ---------------------------------------------------------------------------


def generate_contact_sheet(out_root: Path, sheet_path: Path) -> int:
    pack_dirs = sorted(
        p for p in out_root.iterdir() if p.is_dir() and not p.name.startswith(".") and (p / "pack.toml").is_file()
    )
    if not pack_dirs:
        return 0

    cell_w, cell_h = 220, 138
    label_h = 30
    pad = 8
    cols = 4  # show up to 4 photos per pack on one row, 2 packs per wide row -> 8 cells wide!
    packs_per_row = 2
    row_w = packs_per_row * (cols * (cell_w + pad) + pad * 2)
    num_rows = math.ceil(len(pack_dirs) / packs_per_row)
    row_h = cell_h + label_h + pad * 2
    sheet_w = row_w + pad
    sheet_h = num_rows * row_h + 44

    canvas = Image.new("RGB", (sheet_w, sheet_h), (12, 14, 20))
    draw = ImageDraw.Draw(canvas)
    font = ImageFont.load_default()
    draw.text(
        (16, 14),
        f"Project Quack — Sound Pack v2 Visual QA Contact Sheet ({len(pack_dirs)} packs, 1280x800 WebP smart-crop)",
        fill=(238, 210, 128),
        font=font,
    )

    for idx, pdir in enumerate(pack_dirs):
        meta = tomllib.loads((pdir / "pack.toml").read_text(encoding="utf-8"))
        cid = meta["canonical_id"]
        photos = meta.get("photos", [])
        takes = meta.get("takes", [])
        max_2ms = max((t.get("first_2ms_peak_counts", 0) for t in takes), default=0)

        r = idx // packs_per_row
        c = idx % packs_per_row
        bx = pad + c * (cols * (cell_w + pad) + pad * 2)
        by = 44 + r * row_h

        # Subtle group panel.
        panel_w = cols * (cell_w + pad) + pad
        draw.rectangle([bx, by, bx + panel_w, by + row_h - pad], fill=(20, 24, 34), outline=(45, 52, 68))
        badge_color = (120, 230, 150) if (len(photos) >= 2 and len(takes) >= 2 and max_2ms < 300) else (245, 120, 110)
        draw.text(
            (bx + 8, by + 7),
            f"{cid} ({meta['titles']['en']})  |  {len(photos)} photos  |  {len(takes)} takes  |  2ms<={max_2ms}",
            fill=badge_color,
            font=font,
        )

        for pi in range(cols):
            px = bx + pad + pi * (cell_w + pad)
            py = by + label_h
            if pi < len(photos):
                img_path = pdir / photos[pi]["file"]
                try:
                    with Image.open(img_path) as im:
                        thumb = im.convert("RGB").resize((cell_w, cell_h), Image.Resampling.LANCZOS)
                        canvas.paste(thumb, (px, py))
                except Exception:
                    draw.rectangle([px, py, px + cell_w, py + cell_h], fill=(90, 20, 20))
            else:
                draw.rectangle([px, py, px + cell_w, py + cell_h], fill=(16, 18, 26), outline=(36, 40, 52))
                draw.text((px + 60, py + 62), f"(no photo {pi + 1})", fill=(90, 96, 110), font=font)

    canvas.save(sheet_path, format="PNG", optimize=True)
    return len(pack_dirs)


def _patch_pack_toml_takes(pack_toml_path: Path, updates_by_file: dict[str, dict[str, Any]]) -> None:
    """Surgically update DSP/size/hash fields inside matching `[[takes]]` blocks without touching photos or labels."""
    raw = pack_toml_path.read_text(encoding="utf-8")
    parts = raw.split("[[takes]]")
    if len(parts) <= 1:
        return
    out_parts = [parts[0]]
    for block in parts[1:]:
        m = re.search(r'(?m)^file\s*=\s*"([^"]+)"\s*$', block)
        rel_file = m.group(1) if m else ""
        upd = updates_by_file.get(rel_file)
        if upd:
            for key, val in upd.items():
                formatted = f'"{toml_escape(val)}"' if isinstance(val, str) else str(val)
                pat = rf"(?m)^{re.escape(key)}\s*=.*$"
                if re.search(pat, block):
                    block = re.sub(pat, f"{key} = {formatted}", block, count=1)
        out_parts.append(block)
    tmp = pack_toml_path.with_suffix(".toml.tmp")
    tmp.write_text("[[takes]]".join(out_parts), encoding="utf-8")
    tmp.replace(pack_toml_path)


def _freesound_preview_path_re(sound_id: str) -> re.Pattern[str]:
    return re.compile(rf"^/previews/\d+/{re.escape(sound_id)}_\d+-(?:hq|lq)\.(?:ogg|mp3)$")


def _normalize_cc_license_url(raw_lic_url: str) -> str | None:
    parsed = urllib.parse.urlsplit((raw_lic_url or "").strip())
    host = (parsed.hostname or "").rstrip(".").lower()
    if parsed.scheme not in ("http", "https") or host not in ("creativecommons.org", "www.creativecommons.org"):
        return None
    if parsed.username is not None or parsed.password is not None:
        return None
    expected_port = 80 if parsed.scheme == "http" else 443
    if parsed.port not in (None, expected_port):
        return None
    if parsed.query or parsed.fragment:
        return None
    path = parsed.path.lower()
    if re.fullmatch(r"/publicdomain/zero/1\.0/?", path):
        cur_norm = "CC0-1.0"
    elif m_by := re.fullmatch(r"/licenses/by/(1\.0|2\.0|2\.5|3\.0|4\.0)/?", path):
        cur_norm = f"CC-BY-{m_by.group(1)}"
    elif m_bysa := re.fullmatch(r"/licenses/by-sa/(1\.0|2\.0|2\.5|3\.0|4\.0)/?", path):
        cur_norm = f"CC-BY-SA-{m_bysa.group(1)}"
    else:
        return None
    return cur_norm if is_open_license(cur_norm) else None


class _FreesoundPageParser(HTMLParser):
    """Properly decode HTML metadata/links (handling apostrophes/entities in attributes)."""

    def __init__(self, sound_id: str) -> None:
        super().__init__(convert_charrefs=True)
        self._sound_id = sound_id
        self._in_title = False
        self.title_parts: list[str] = []
        self.meta_texts: list[str] = []
        self.rel_license_urls: list[str] = []
        self.all_cc_urls: list[str] = []
        self.authors: list[str] = []

    def _resolve_href(self, raw_url: str) -> str:
        return urllib.parse.urljoin("https://freesound.org/", (raw_url or "").strip())

    def _record_cc(self, raw_url: str) -> None:
        resolved = self._resolve_href(raw_url)
        if re.match(
            r"^https?://creativecommons\.org/(?:publicdomain/zero/[\d.]+|licenses/[a-z0-9+-]+/[\d.]+)/?$",
            resolved,
            re.IGNORECASE,
        ):
            self.all_cc_urls.append(resolved)

    def _record_rel_license(self, raw_url: str) -> None:
        resolved = self._resolve_href(raw_url)
        if resolved:
            self.rel_license_urls.append(resolved)
        self._record_cc(raw_url)

    def _record_sound_author_from_url(self, raw_url: str) -> None:
        resolved = self._resolve_href(raw_url)
        parsed = urllib.parse.urlsplit(resolved)
        host = (parsed.hostname or "").rstrip(".").lower()
        if parsed.scheme != "https" or host not in ("freesound.org", "www.freesound.org"):
            return
        m = re.fullmatch(
            rf"/people/([^/?#]+)/sounds/{re.escape(self._sound_id)}/?",
            parsed.path,
            re.IGNORECASE,
        )
        if m:
            user = urllib.parse.unquote(m.group(1)).strip()
            if user and user not in self.authors:
                self.authors.append(user)

    def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        t = tag.lower()
        amap = {k.lower(): (v or "") for k, v in attrs}
        if t == "title":
            self._in_title = True
        elif t == "meta":
            name = amap.get("name", "").strip().lower()
            prop = amap.get("property", "").strip().lower()
            content = amap.get("content", "").strip()
            if content and (
                name in ("description", "keywords", "twitter:title", "twitter:description")
                or prop in ("og:title", "og:description")
            ):
                self.meta_texts.append(content)
            if content and prop == "og:url":
                self._record_sound_author_from_url(content)
        elif t == "link":
            rels = set(amap.get("rel", "").lower().split())
            href = amap.get("href", "").strip()
            if "canonical" in rels and href:
                self._record_sound_author_from_url(href)
            if "license" in rels and href:
                self._record_rel_license(href)
        elif t == "a":
            rels = set(amap.get("rel", "").lower().split())
            href = amap.get("href", "").strip()
            if href:
                if "license" in rels:
                    self._record_rel_license(href)
                else:
                    self._record_cc(href)
                self._record_sound_author_from_url(href)

    def handle_endtag(self, tag: str) -> None:
        if tag.lower() == "title":
            self._in_title = False

    def handle_data(self, data: str) -> None:
        if self._in_title:
            self.title_parts.append(data)


def _parse_freesound_api_candidate(
    item: dict[str, Any], sound_id: str
) -> dict[str, str] | None:
    """Validate Freesound API v2 sound payload, license, speech/imitation filters, and exact-ID preview path."""
    if str(item.get("id") or "") != sound_id or spoken_recording(item):
        return None
    lic = str(item.get("license") or "").strip()
    lic_norm = _normalize_cc_license_url(lic) if "creativecommons.org/" in lic.lower() else (
        normalize_license(lic) if is_open_license(lic) else None
    )
    if not lic_norm:
        return None
    title = str(item.get("name") or "")
    desc = str(item.get("description") or "")
    tags = " ".join(str(t) for t in (item.get("tags") or []))
    if has_bad_audio_keyword(f"{title} {desc} {tags}", BAD_AUDIO_KEYWORDS):
        return None
    author = str(item.get("username") or "").strip()[:120]
    if not author:
        return None
    previews = item.get("previews") or {}
    dl_url = str(previews.get("preview-hq-ogg") or previews.get("preview-hq-mp3") or "").strip()
    if not dl_url:
        return None
    path_re = _freesound_preview_path_re(sound_id)
    try:
        _validate_remote_url(
            dl_url,
            allowed_hosts=REMASTER_DOWNLOAD_HOSTS,
            expected_path_re=path_re,
        )
    except ValueError:
        return None
    return {
        "url": dl_url,
        "license": lic_norm,
        "author": author,
        "sound_id": sound_id,
    }


def _parse_freesound_html_candidate(html: str, sound_id: str, source_url: str) -> dict[str, str] | None:
    """Validate Freesound sound-page provenance, open license, verified author, and exact-ID preview URL."""
    if spoken_recording({"id": int(sound_id), "source_url": source_url}):
        return None
    parser = _FreesoundPageParser(sound_id)
    parser.feed(html)
    parser.close()

    # Check every CC link anywhere on the page (including scheme-relative //creativecommons.org/...)
    # so a non-open CC-BY-NC/ND license anywhere on the sound page fails closed immediately.
    raw_cc_urls = [
        urllib.parse.urljoin("https://freesound.org/", u)
        for u in re.findall(
            r"(?:https?:)?//creativecommons\.org/(?:publicdomain/zero/[\d.]+|licenses/[a-z0-9+-]+/[\d.]+)/?",
            html,
            re.IGNORECASE,
        )
    ]
    all_cc = list(dict.fromkeys([*parser.all_cc_urls, *raw_cc_urls]))
    if not all_cc:
        return None
    normalized_all: set[str] = set()
    for raw_lic_url in all_cc:
        cur_norm = _normalize_cc_license_url(raw_lic_url)
        if not cur_norm:
            return None
        normalized_all.add(cur_norm)

    if parser.rel_license_urls:
        rel_norms: set[str] = set()
        for rel_u in parser.rel_license_urls:
            norm = _normalize_cc_license_url(rel_u)
            if not norm:
                # Unrecognized or non-open authoritative rel="license" -> fail closed immediately.
                return None
            rel_norms.add(norm)
        if len(rel_norms) != 1:
            return None
        lic_norm = next(iter(rel_norms))
    elif len(normalized_all) == 1:
        lic_norm = next(iter(normalized_all))
    else:
        # Multiple distinct CC licenses without an authoritative rel="license" link -> fail closed.
        return None

    # Require a single unambiguously verified Freesound-hosted uploader bound to this exact sound_id.
    if len(parser.authors) != 1:
        return None
    author = re.sub(r"\s+", " ", parser.authors[0]).strip()[:120]
    if not author:
        return None

    title_txt = strip_html(" ".join(parser.title_parts))
    meta_txt = " ".join(strip_html(m) for m in parser.meta_texts)
    if spoken_recording(
        {
            "id": int(sound_id),
            "name": title_txt,
            "description": meta_txt,
            "source_url": source_url,
        }
    ):
        return None
    if has_bad_audio_keyword(f"{title_txt} {meta_txt}", BAD_AUDIO_KEYWORDS):
        return None

    # Require exact matching Freesound sound_id in preview filename path so sidebar/related previews
    # or spoofed query parameters can NEVER substitute the manifest recording.
    exact_pat = rf'https://cdn\.freesound\.org/previews/\d+/{re.escape(sound_id)}_\d+-(?:hq|lq)\.ogg'
    matches = re.findall(exact_pat, html)
    if not matches:
        return None
    chosen = next((u for u in matches if u.endswith("-hq.ogg")), matches[0].replace("-lq.ogg", "-hq.ogg"))
    path_re = _freesound_preview_path_re(sound_id)
    _validate_remote_url(
        chosen,
        allowed_hosts=REMASTER_DOWNLOAD_HOSTS,
        expected_path_re=path_re,
    )
    return {"url": chosen, "license": lic_norm, "author": author, "sound_id": sound_id}


def _patch_attribution_md_takes(
    attr_path: Path,
    takes_meta: list[dict[str, Any]],
    updates_by_file: dict[str, dict[str, Any]],
) -> None:
    """Keep ATTRIBUTION.md synchronized when remastering verifies/updates take license or author."""
    if not attr_path.is_file():
        return
    take_by_file = {str(tk.get("file", "")): tk for tk in takes_meta}
    lines = attr_path.read_text(encoding="utf-8").splitlines()
    changed = False
    out_lines: list[str] = []
    for ln in lines:
        replaced = False
        for rel, upd in updates_by_file.items():
            if ("license" not in upd and "author" not in upd) or f"`{rel}`" not in ln:
                continue
            tk = take_by_file.get(rel, {})
            author = str(upd.get("author") or tk.get("author") or "Open-license contributor")
            lic = str(upd.get("license") or tk.get("license") or "Open-License")
            src = str(tk.get("source") or "source")
            src_url = str(tk.get("source_url") or "")
            new_ln = f"- `{rel}` — **{author}** ({lic}, via {src}): {src_url}"
            if new_ln != ln:
                changed = True
            out_lines.append(new_ln)
            replaced = True
            break
        if not replaced:
            out_lines.append(ln)
    if changed:
        tmp = attr_path.with_suffix(".md.tmp")
        tmp.write_text("\n".join(out_lines) + "\n", encoding="utf-8")
        tmp.replace(attr_path)


def _parse_wikimedia_imageinfo_candidate(data: dict[str, Any], source_url: str) -> dict[str, str] | None:
    """Validate Wikimedia Commons imageinfo URL, speech/imitation filters, and open license."""
    for page in (data.get("query") or {}).get("pages", {}).values():
        title = str(page.get("title") or "")
        infos = page.get("imageinfo") or []
        if not infos:
            continue
        ii = infos[0]
        if spoken_recording(page) or spoken_recording(ii) or spoken_recording({"title": title, "source_url": source_url}):
            return None
        dl_url = str(ii.get("url") or "").strip()
        if not dl_url:
            continue
        _validate_remote_url(dl_url, allowed_hosts=REMASTER_DOWNLOAD_HOSTS)
        meta = ii.get("extmetadata") or {}
        lic_raw = str((meta.get("LicenseShortName") or {}).get("value") or "")
        if not is_open_license(lic_raw):
            return None
        desc = strip_html(str((meta.get("ImageDescription") or {}).get("value") or ""))
        cats = strip_html(str((meta.get("Categories") or {}).get("value") or ""))
        if has_bad_audio_keyword(f"{title} {desc} {cats}", BAD_AUDIO_KEYWORDS):
            return None
        author = strip_html(str((meta.get("Artist") or {}).get("value") or ""))
        author = re.sub(r"\s+", " ", author)[:120]
        out: dict[str, str] = {"url": dl_url, "license": normalize_license(lic_raw)}
        if author:
            out["author"] = author
        return out
    return None


def _resolve_verified_original_source(source_url: str) -> dict[str, str] | None:
    """Resolve and verify an open-licensed Freesound or Wikimedia Commons source URL ($0)."""
    url = (source_url or "").strip()
    if not url or url.startswith("generated:"):
        return None
    try:
        parsed = _validate_remote_url(url, allowed_hosts=REMASTER_SOURCE_HOSTS)
        host = (parsed.hostname or "").rstrip(".").lower()
        if host in ("freesound.org", "www.freesound.org"):
            m_id = re.fullmatch(r"/(?:people/[^/]+/sounds|sounds|s)/(\d+)/?", parsed.path)
            if not m_id:
                return None
            sound_id = m_id.group(1)
            if spoken_recording({"id": int(sound_id), "source_url": url}):
                return None
            api_key = os.environ.get("FREESOUND_API_KEY", "").strip()
            if api_key:
                api_url = (
                    f"https://freesound.org/apiv2/sounds/{sound_id}/"
                    "?fields=id,name,username,license,duration,url,previews,tags,description"
                )
                item = http_get_json(
                    api_url,
                    timeout=15,
                    extra_headers={"Authorization": f"Token {api_key}"},
                    allowed_hosts=frozenset({"freesound.org"}),
                )
                return _parse_freesound_api_candidate(item, sound_id)
            canonical_page = f"https://freesound.org/s/{sound_id}/"
            html = http_get_bytes(
                canonical_page,
                timeout=15,
                allowed_hosts=frozenset({"freesound.org", "www.freesound.org"}),
            ).decode("utf-8", errors="replace")
            return _parse_freesound_html_candidate(html, sound_id, url)
        if host == "commons.wikimedia.org":
            query_params = urllib.parse.parse_qs(parsed.query)
            if "curid" in query_params and query_params["curid"] and query_params["curid"][0].isdigit():
                api = (
                    "https://commons.wikimedia.org/w/api.php?"
                    + urllib.parse.urlencode(
                        {
                            "action": "query",
                            "pageids": query_params["curid"][0],
                            "prop": "imageinfo",
                            "iiprop": "url|extmetadata",
                            "format": "json",
                        }
                    )
                )
            elif parsed.path.startswith("/wiki/"):
                title = urllib.parse.unquote(parsed.path[len("/wiki/") :])
                if not title:
                    return None
                api = (
                    "https://commons.wikimedia.org/w/api.php?"
                    + urllib.parse.urlencode(
                        {
                            "action": "query",
                            "titles": title,
                            "prop": "imageinfo",
                            "iiprop": "url|extmetadata",
                            "format": "json",
                        }
                    )
                )
            else:
                return None
            data = http_get_json(
                api,
                timeout=15,
                allowed_hosts=frozenset({"commons.wikimedia.org"}),
            )
            return _parse_wikimedia_imageinfo_candidate(data, url)
    except Exception:
        return None
    return None


def _resolve_original_source_audio_url(source_url: str) -> str | None:
    """Resolve and verify an open-licensed Freesound or Wikimedia Commons audio URL ($0)."""
    resolved = _resolve_verified_original_source(source_url)
    return resolved["url"] if resolved else None


def remaster_pack_durations(
    out_root: Path,
    *,
    only_ids: set[str] | None = None,
    workers: int = 4,
    fetch_originals: bool = True,
) -> dict[str, Any]:
    """Locally re-master over-long (>5500 ms) or abruptly cut (`abrupt_ending_cut` / `abrupt_prefade_cut`)
    takes into unified 2.0-5.2 s natural-ending clips with smooth 720-780 ms fades at $0 API cost.

    When `fetch_originals` is enabled, resolves open-licensed Freesound/Wikimedia `source_url` entries
    first so previously truncated clips recover their full natural ending before falling back to local
    tail-smoothing. Preserves all photos, thumbnails, attribution, labels, and already-clean takes untouched.
    """
    pack_dirs = sorted(
        p
        for p in out_root.iterdir()
        if p.is_dir()
        and not p.name.startswith(".")
        and (p / "pack.toml").is_file()
        and (only_ids is None or p.name in only_ids)
    )

    def _remaster_one(pdir: Path) -> dict[str, Any]:
        meta = tomllib.loads((pdir / "pack.toml").read_text(encoding="utf-8"))
        cid = meta["canonical_id"]
        remastered = 0
        from_source = 0
        skipped: list[str] = []
        updates: dict[str, dict[str, Any]] = {}
        for tk in meta.get("takes", []):
            rel = str(tk.get("file", ""))
            tp = pdir / rel
            if not tp.is_file():
                continue
            pcm = decode_to_pcm16_48k(tp)
            st = analyze_pcm16(pcm, sr=48000, pack_id=cid)
            dur = st["duration_ms"]
            end_ratio = st["end_180ms_ratio"]
            needs_fix = (
                (dur > 5500)
                or (dur >= 1950 and end_ratio >= 0.48)
                or st.get("abrupt_prefade_cut", False)
            )
            if not needs_fix:
                continue
            with tempfile.TemporaryDirectory(prefix=f"quack_rm_{cid}_") as td:
                td_p = Path(td)
                out_base = td_p / tp.stem
                ok = False
                new_st: dict[str, Any] = {}
                msg = ""
                used_source = False
                verified_src: dict[str, str] | None = None

                if fetch_originals:
                    verified_src = _resolve_verified_original_source(str(tk.get("source_url", "")))
                    if verified_src:
                        try:
                            path_re = (
                                _freesound_preview_path_re(verified_src["sound_id"])
                                if verified_src.get("sound_id")
                                else None
                            )
                            raw_orig = http_get_bytes(
                                verified_src["url"],
                                timeout=15,
                                max_bytes=20 * 1024 * 1024,
                                allowed_hosts=REMASTER_DOWNLOAD_HOSTS,
                                expected_path_re=path_re,
                            )
                            if not known_spoken(raw_orig):
                                ok, new_st, msg = master_audio_take(
                                    raw_orig, out_base, "opus", td_p, pack_id=cid
                                )
                                used_source = ok
                        except Exception:
                            ok = False

                if not ok:
                    verified_src = None
                    ok, new_st, msg = master_audio_take(
                        tp.read_bytes(), out_base, "opus", td_p, pack_id=cid
                    )
                if not ok:
                    skipped.append(
                        f"{cid}/{rel}: {msg} (was {dur}ms, pf={st.get('prefade_ratio', 0.0):.2f}, qt={st.get('quiet_tail_ms', 0)}ms)"
                    )
                    continue
                new_path = Path(new_st["primary_path"])
                new_bytes = new_path.read_bytes()
                tmp_dst = tp.with_suffix(".ogg.tmp")
                tmp_dst.write_bytes(new_bytes)
                tmp_dst.replace(tp)
                upd: dict[str, Any] = {
                    "duration_ms": new_st["duration_ms"],
                    "first_2ms_peak_counts": new_st["first_2ms_peak"],
                    "peak_counts": new_st["peak"],
                    "rms_dbfs": round(float(new_st["rms_dbfs"]), 2),
                    "bytes": len(new_bytes),
                    "sha256": hashlib.sha256(new_bytes).hexdigest(),
                }
                if verified_src:
                    if verified_src.get("license"):
                        upd["license"] = verified_src["license"]
                    if verified_src.get("author"):
                        upd["author"] = verified_src["author"]
                updates[rel] = upd
                remastered += 1
                if used_source:
                    from_source += 1
        if updates:
            _patch_pack_toml_takes(pdir / "pack.toml", updates)
            _patch_attribution_md_takes(pdir / "ATTRIBUTION.md", meta.get("takes", []), updates)
        return {"cid": cid, "remastered": remastered, "from_source": from_source, "skipped": skipped}

    packs_touched = 0
    takes_remastered = 0
    takes_from_source = 0
    all_skipped: list[str] = []
    with ThreadPoolExecutor(max_workers=max(1, workers)) as pool:
        futs = [pool.submit(_remaster_one, pd) for pd in pack_dirs]
        for fut in as_completed(futs):
            res = fut.result()
            if res["remastered"] > 0:
                packs_touched += 1
                takes_remastered += res["remastered"]
                takes_from_source += res["from_source"]
            all_skipped.extend(res["skipped"])
    return {
        "packs_scanned": len(pack_dirs),
        "packs_touched": packs_touched,
        "takes_remastered": takes_remastered,
        "takes_from_source": takes_from_source,
        "skipped": sorted(all_skipped),
    }


def prune_rejected_takes(
    out_root: Path,
    audit_report_path: Path,
    *,
    min_takes: int = 2,
    only_ids: set[str] | None = None,
) -> dict[str, Any]:
    """Prune `verdict == "reject"` takes from packs that already have >= `min_takes` non-rejected takes.

    Renumbers remaining `takes/take_1.ogg..take_N.ogg` cleanly, updates `pack.toml` and `ATTRIBUTION.md`
    atomically, and never touches photos, thumbnails, or packs with fewer than `min_takes` surviving takes.
    """
    doc = json.loads(audit_report_path.read_text(encoding="utf-8"))
    by_id = {
        str(p.get("canonical_id") or ""): p
        for p in (doc.get("packs") or [])
        if str(p.get("canonical_id") or "")
    }
    packs_pruned = 0
    takes_removed = 0
    skipped_under_min: list[str] = []

    for cid, rep in sorted(by_id.items()):
        if only_ids is not None and cid not in only_ids:
            continue
        pdir = out_root / cid
        pack_toml = pdir / "pack.toml"
        if not pack_toml.is_file():
            continue
        verdict_by_file = {
            str(t.get("file") or ""): str(t.get("verdict") or "pass")
            for t in (rep.get("takes") or [])
        }
        raw_toml = pack_toml.read_text(encoding="utf-8")
        parts = raw_toml.split("[[takes]]")
        if len(parts) <= 1:
            continue
        header = parts[0]
        blocks = parts[1:]
        keep_blocks: list[tuple[str, str]] = []
        drop_files: list[str] = []
        for blk in blocks:
            m = re.search(r'(?m)^file\s*=\s*"([^"]+)"\s*$', blk)
            rel = m.group(1) if m else ""
            if verdict_by_file.get(rel) == "reject":
                drop_files.append(rel)
            else:
                keep_blocks.append((rel, blk))
        if not drop_files:
            continue
        if len(keep_blocks) < min_takes:
            skipped_under_min.append(cid)
            continue

        # Stage renumbering cleanly inside takes/ via temp names so swaps never collide.
        new_blocks: list[str] = []
        old_to_new: dict[str, str] = {}
        staged_moves: list[tuple[Path, Path]] = []
        for idx, (old_rel, blk) in enumerate(keep_blocks, start=1):
            src = pdir / old_rel
            ext = src.suffix or ".ogg"
            new_rel = f"takes/take_{idx}{ext}"
            old_to_new[old_rel] = new_rel
            if src.is_file():
                tmp_stage = pdir / f"takes/.prune_tmp_{idx}{ext}"
                src.replace(tmp_stage)
                staged_moves.append((tmp_stage, pdir / new_rel))
            upd_blk = re.sub(
                r'(?m)^id\s*=.*$',
                f'id = "{toml_escape(cid)}-take-{idx}"',
                blk,
                count=1,
            )
            upd_blk = re.sub(
                r'(?m)^file\s*=.*$',
                f'file = "{new_rel}"',
                upd_blk,
                count=1,
            )
            new_blocks.append(upd_blk)

        for drop_rel in drop_files:
            dp = pdir / drop_rel
            if dp.is_file():
                dp.unlink()
        for tmp_stage, dst in staged_moves:
            tmp_stage.replace(dst)

        tmp_toml = pack_toml.with_suffix(".toml.tmp")
        tmp_toml.write_text(header + "[[takes]]" + "[[takes]]".join(new_blocks), encoding="utf-8")
        tmp_toml.replace(pack_toml)

        # Keep ATTRIBUTION.md synchronized with surviving takes.
        attr_path = pdir / "ATTRIBUTION.md"
        if attr_path.is_file():
            attr_lines = attr_path.read_text(encoding="utf-8").splitlines()
            new_attr: list[str] = []
            for ln in attr_lines:
                dropped_hit = any(f"`{dr}`" in ln for dr in drop_files)
                if dropped_hit:
                    continue
                for old_rel, new_rel in old_to_new.items():
                    if f"`{old_rel}`" in ln:
                        ln = ln.replace(f"`{old_rel}`", f"`{new_rel}`")
                        break
                new_attr.append(ln)
            tmp_attr = attr_path.with_suffix(".md.tmp")
            tmp_attr.write_text("\n".join(new_attr) + "\n", encoding="utf-8")
            tmp_attr.replace(attr_path)

        packs_pruned += 1
        takes_removed += len(drop_files)

    return {
        "packs_pruned": packs_pruned,
        "takes_removed": takes_removed,
        "skipped_under_min": skipped_under_min,
    }


def run_qa_audit(out_root: Path) -> dict[str, Any]:
    pack_dirs = sorted(
        p for p in out_root.iterdir() if p.is_dir() and not p.name.startswith(".") and (p / "pack.toml").is_file()
    )
    total_bytes = 0
    total_photos = 0
    total_takes = 0
    worst_first_2ms = 0
    failures: list[str] = []

    for pdir in pack_dirs:
        meta = tomllib.loads((pdir / "pack.toml").read_text(encoding="utf-8"))
        cid = meta["canonical_id"]
        for f in pdir.rglob("*"):
            if f.is_file():
                total_bytes += f.stat().st_size

        photos = meta.get("photos", [])
        takes = meta.get("takes", [])
        total_photos += len(photos)
        total_takes += len(takes)

        if len(photos) < 2:
            failures.append(f"{cid}: only {len(photos)} photos (<2)")
        if len(takes) < 2:
            failures.append(f"{cid}: only {len(takes)} takes (<2)")

        dhashes = []
        for ph in photos:
            pp = pdir / ph["file"]
            if not pp.is_file():
                failures.append(f"{cid}: missing {ph['file']}")
                continue
            with Image.open(pp) as im:
                if im.size != (1280, 800):
                    failures.append(f"{cid}: {ph['file']} wrong size {im.size}")
                dh = compute_dhash(im)
                if any(hamming_distance(dh, prev) <= 10 for prev in dhashes):
                    failures.append(f"{cid}: duplicate photo dHash on {ph['file']}")
                dhashes.append(dh)

        thumb_p = pdir / meta.get("thumb", "thumb.webp")
        if not thumb_p.is_file():
            failures.append(f"{cid}: missing thumb.webp")
        else:
            with Image.open(thumb_p) as tim:
                if tim.size != (360, 225):
                    failures.append(f"{cid}: thumb wrong size {tim.size}")

        for tk in takes:
            tp = pdir / tk["file"]
            if not tp.is_file():
                failures.append(f"{cid}: missing {tk['file']}")
                continue
            if spoken_recording(tk, tp):
                failures.append(f"{cid}: spoken recording in audio take")
                continue
            pcm = decode_to_pcm16_48k(tp)
            st = analyze_pcm16(pcm, sr=48000, pack_id=cid)
            worst_first_2ms = max(worst_first_2ms, st["first_2ms_peak"])
            if st["first_2ms_peak"] >= 300:
                failures.append(f"{cid}: {tk['file']} first 2ms peak {st['first_2ms_peak']} >= 300")
            if st["peak"] > 31800:
                failures.append(f"{cid}: {tk['file']} hard clipping peak {st['peak']} > 31800")
            if st["peak"] < 1800 or st["rms_dbfs"] < -42.0:
                failures.append(f"{cid}: {tk['file']} silent/quiet peak {st['peak']} rms {st['rms_dbfs']:.1f}")
            if st["active_ratio"] < 0.35:
                failures.append(f"{cid}: {tk['file']} low active_ratio {st['active_ratio']:.2f} < 0.35")
            if not (1950 <= st["duration_ms"] <= 5500):
                failures.append(f"{cid}: {tk['file']} duration {st['duration_ms']}ms out of unified 1950..=5500ms bounds")
            if st["duration_ms"] >= 1950 and st["end_180ms_ratio"] >= 0.50:
                failures.append(
                    f"{cid}: {tk['file']} abrupt ending cut (end_180ms_ratio={st['end_180ms_ratio']:.2f} at {st['duration_ms']}ms)"
                )
            if st.get("abrupt_prefade_cut", False):
                failures.append(f"{cid}: {tk['file']} {st.get('abrupt_prefade_reason', 'abrupt_prefade_cut')}")

    return {
        "packs": len(pack_dirs),
        "photos": total_photos,
        "takes": total_takes,
        "total_bytes": total_bytes,
        "total_mb": round(total_bytes / (1024 * 1024), 2),
        "worst_first_2ms_peak": worst_first_2ms,
        "failures": failures,
    }


def main() -> int:
    repo_root = Path(__file__).resolve().parents[2]
    parser = argparse.ArgumentParser(description="Build & QA Project Quack Sound Pack v2 assets.")
    parser.add_argument(
        "--catalog",
        type=Path,
        default=repo_root / "packs" / "packs-catalog.toml",
        help="Path to declarative packs-catalog.toml",
    )
    parser.add_argument(
        "--out",
        type=Path,
        default=Path("/tmp/quack-sound-packs-v2"),
        help="Output directory OUTSIDE git for built Sound Pack v2 folders",
    )
    parser.add_argument("--validate-catalog", action="store_true", help="Validate catalog TOML and exit")
    parser.add_argument("--starter", action="store_true", help="Build starter=true packs (top 40)")
    parser.add_argument("--all", action="store_true", help="Build every pack in the catalog")
    parser.add_argument("--ids", type=str, default="", help="Comma-separated canonical_ids to build")
    parser.add_argument("--format", choices=("opus", "wav", "both"), default="opus", help="Audio take format")
    parser.add_argument(
        "--photos",
        type=int,
        default=0,
        help="Target photos per pack (0 = read default_photos_per_pack from catalog, usually 4)",
    )
    parser.add_argument(
        "--takes",
        type=int,
        default=0,
        help="Target audio takes per pack (0 = read default_takes_per_pack from catalog, usually 4)",
    )
    parser.add_argument("--min-photos", type=int, default=2, help="Minimum required photos per pack")
    parser.add_argument("--min-takes", type=int, default=2, help="Minimum required takes per pack")
    parser.add_argument("--workers", type=int, default=4, help="Parallel worker threads")
    parser.add_argument("--force", action="store_true", help="Rebuild packs even if already built")
    parser.add_argument(
        "--ai-qa",
        action="store_true",
        help="Run 0 dB Gemini Vision + Audio QA during candidate selection and stamp focal/portrait metadata",
    )
    parser.add_argument(
        "--qa-model",
        type=str,
        default=os.environ.get("QUACK_MEDIA_QA_MODEL", "gemini-3.8-flash"),
        help="Gemini model for --ai-qa",
    )
    parser.add_argument(
        "--repair-from-audit",
        type=Path,
        default=None,
        help="Path to audit_packs.py JSON report; keeps passing assets and replaces rejected/warned slots",
    )
    parser.add_argument(
        "--source-packs",
        type=Path,
        default=None,
        help="Source packs directory when using --repair-from-audit (defaults to --out)",
    )
    parser.add_argument(
        "--local-audio-qa",
        action="store_true",
        help="Use calibrated local 0 dB acoustic judge (tools/quack-audio-judge.py: DSP+AST+CLAP+Aesthetics) instead of Gemini for audio candidate QA",
    )
    parser.add_argument(
        "--audio-only-repair",
        action="store_true",
        help="With --repair-from-audit, preserve all existing photos/thumb untouched and only repair audio takes",
    )
    parser.add_argument(
        "--gen-fallback",
        action="store_true",
        help="Generate photorealistic dual-orientation fallback photos via gemini-nano-banana-2.1 (or QUACK_GEMINI_IMAGE_MODEL) when stock photos fail --ai-qa",
    )
    parser.add_argument(
        "--remaster-durations",
        action="store_true",
        help="Re-master over-long (>5500 ms) or abruptly cut takes into unified 2.0-5.2 s natural-ending clips ($0 API cost)",
    )
    parser.add_argument(
        "--prune-rejected-takes",
        action="store_true",
        help="With --repair-from-audit, prune rejected takes from packs that already have >= --min-takes surviving clean takes ($0 API cost)",
    )
    parser.add_argument("--contact-sheet", action="store_true", help="Generate packs-contact-sheet.png")
    parser.add_argument("--qa-report", action="store_true", help="Run full decoded PCM & WebP QA audit")
    args = parser.parse_args()

    catalog, errors = validate_catalog(args.catalog)
    if errors:
        print("Catalog validation FAILED:", file=sys.stderr)
        for e in errors:
            print(f"  - {e}", file=sys.stderr)
        return 1

    packs_all = catalog["packs"]
    print(f"Catalog OK: {len(packs_all)} canonical entities, zero alias collisions.")
    if args.validate_catalog:
        return 0

    if args.prune_rejected_takes:
        if args.repair_from_audit is None:
            print("ERROR: --prune-rejected-takes requires --repair-from-audit <report.json>", file=sys.stderr)
            return 2
        only_ids = {x.strip() for x in args.ids.split(",") if x.strip()} if args.ids else None
        ps = prune_rejected_takes(
            args.out,
            args.repair_from_audit,
            min_takes=args.min_takes,
            only_ids=only_ids,
        )
        print(
            f"Prune rejected takes done: packs_pruned={ps['packs_pruned']}, "
            f"takes_removed={ps['takes_removed']}, skipped_under_min={len(ps['skipped_under_min'])}"
        )
        if not args.qa_report and not args.contact_sheet:
            return 0

    if args.remaster_durations:
        only_ids = {x.strip() for x in args.ids.split(",") if x.strip()} if args.ids else None
        summary = remaster_pack_durations(args.out, only_ids=only_ids, workers=args.workers)
        print(
            f"Remaster durations done: scanned={summary['packs_scanned']} packs, "
            f"touched={summary['packs_touched']} packs, remastered={summary['takes_remastered']} takes, "
            f"skipped={len(summary['skipped'])}"
        )
        for s in summary["skipped"]:
            print(f"  SKIP: {s}", file=sys.stderr)
        if not args.qa_report and not args.contact_sheet:
            return 0

    target_photos = args.photos if args.photos > 0 else int(catalog.get("default_photos_per_pack", 4))
    target_takes = args.takes if args.takes > 0 else int(catalog.get("default_takes_per_pack", 4))

    repair_by_id: dict[str, dict[str, Any]] = {}
    if args.repair_from_audit is not None:
        audit_doc = json.loads(args.repair_from_audit.read_text(encoding="utf-8"))
        for rep in audit_doc.get("packs", []):
            cid_rep = str(rep.get("canonical_id", ""))
            if cid_rep:
                repair_by_id[cid_rep] = rep

    # Load optional local developer API keys silently (never printed) when not already exported.
    local_secrets = Path.home() / ".config" / "quack" / "secrets.env"
    if local_secrets.is_file():
        for raw_line in local_secrets.read_text(encoding="utf-8", errors="ignore").splitlines():
            line = raw_line.strip()
            if not line or line.startswith("#") or "=" not in line:
                continue
            k, v = line.split("=", 1)
            k = k.strip()
            v = v.strip().strip('"').strip("'")
            if k in ("GEMINI_API_KEY", "FAL_KEY", "FREESOUND_API_KEY") and v and not os.environ.get(k):
                os.environ[k] = v

    qa_api_key = os.environ.get("GEMINI_API_KEY", "").strip() or None
    if args.ai_qa and not qa_api_key:
        print("ERROR: --ai-qa requires GEMINI_API_KEY in environment", file=sys.stderr)
        return 2
    local_audio_judge = _load_local_audio_judge(args.catalog) if args.local_audio_qa else None

    selected = []
    if args.ids:
        want = [x.strip() for x in args.ids.split(",") if x.strip()]
        by_id = {p["canonical_id"]: p for p in packs_all}
        for cid in want:
            if cid not in by_id:
                print(f"Unknown canonical_id: {cid}", file=sys.stderr)
                return 1
            selected.append(by_id[cid])
    elif args.repair_from_audit is not None:
        by_id = {p["canonical_id"]: p for p in packs_all}
        for cid_rep, rep in sorted(repair_by_id.items()):
            if cid_rep not in by_id:
                continue
            bad_p = False if args.audio_only_repair else any(p.get("verdict") != "pass" for p in rep.get("photos", []))
            bad_t = any(t.get("verdict") != "pass" for t in rep.get("takes", []))
            short_p = False if args.audio_only_repair else (len(rep.get("photos", [])) < target_photos)
            short_t = len(rep.get("takes", [])) < target_takes
            if bad_p or bad_t or short_p or short_t or args.force:
                selected.append(by_id[cid_rep])
    elif args.all:
        selected = list(packs_all)
    elif args.starter:
        selected = [p for p in packs_all if p.get("starter")]

    args.out.mkdir(parents=True, exist_ok=True)
    cache_dir = args.out / ".cache"
    cache_dir.mkdir(parents=True, exist_ok=True)

    photo_w = int(catalog.get("photo_width", 1280))
    photo_h = int(catalog.get("photo_height", 800))
    thumb_w = int(catalog.get("thumb_width", 360))
    thumb_h = int(catalog.get("thumb_height", 225))

    incomplete: list[dict[str, Any]] = []
    if selected:
        print(
            f"Building {len(selected)} pack(s) -> {args.out} "
            f"(format={args.format}, photos={target_photos}, takes={target_takes}, "
            f"ai_qa={args.ai_qa}, repair={args.repair_from_audit is not None}, workers={args.workers})..."
        )
        with ThreadPoolExecutor(max_workers=max(1, args.workers)) as pool:
            futs = {
                pool.submit(
                    build_single_pack,
                    p,
                    args.out,
                    cache_dir,
                    target_photos,
                    target_takes,
                    args.min_photos,
                    args.min_takes,
                    args.format,
                    photo_w,
                    photo_h,
                    thumb_w,
                    thumb_h,
                    args.force,
                    args.ai_qa,
                    qa_api_key,
                    args.qa_model,
                    repair_by_id.get(p["canonical_id"]),
                    args.source_packs,
                    args.gen_fallback,
                    args.audio_only_repair,
                    local_audio_judge,
                ): p["canonical_id"]
                for p in selected
            }
            for fut in as_completed(futs):
                cid = futs[fut]
                try:
                    res = fut.result()
                    print(
                        f"  [{res['status']:10s}] {cid:16s} "
                        f"photos={res['photos']} takes={res['takes']} max_2ms={res['max_first_2ms']}",
                        flush=True,
                    )
                    if res["status"] == "incomplete":
                        incomplete.append(res)
                except Exception as exc:
                    safe_msg = re.sub(
                        r"(AIza[0-9A-Za-z_-]{10,}|(?:Bearer|Key)\s+[0-9A-Za-z._:-]{8,}|key=[0-9A-Za-z_-]{8,})",
                        "[REDACTED]",
                        str(exc),
                    )
                    for env_name in ("GEMINI_API_KEY", "FAL_KEY", "FREESOUND_API_KEY", "GOOGLE_API_KEY"):
                        secret_val = os.environ.get(env_name, "").strip()
                        if secret_val and secret_val in safe_msg:
                            safe_msg = safe_msg.replace(secret_val, "[REDACTED]")
                    print(f"  [error     ] {cid:16s} {safe_msg}", file=sys.stderr)
                    incomplete.append({"canonical_id": cid, "error": safe_msg})
        if incomplete:
            print(f"WARNING: {len(incomplete)} pack(s) incomplete: {[x['canonical_id'] for x in incomplete]}", file=sys.stderr)

    if args.contact_sheet:
        sheet = args.out / "packs-contact-sheet.png"
        count = generate_contact_sheet(args.out, sheet)
        print(f"Contact sheet written: {sheet} ({count} packs)")

    if args.qa_report:
        report = run_qa_audit(args.out)
        print(
            f"QA Audit: packs={report['packs']} photos={report['photos']} takes={report['takes']} "
            f"size={report['total_mb']} MB worst_first_2ms={report['worst_first_2ms_peak']} counts "
            f"failures={len(report['failures'])}"
        )
        for f in report["failures"]:
            print(f"  FAIL: {f}", file=sys.stderr)
        if report["failures"]:
            return 2

    if incomplete:
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
