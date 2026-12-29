#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Andrea Mattera
# SPDX-FileCopyrightText: 2026 Guy Dahan
"""Grounded Quack Docs Agent and Read-Only MCP server.

Serves compiled repository truth from ``knowledge.json`` (built by
``tools/build-knowledge.py``) over a loopback-hardened HTTP API and a
read-only JSON-RPC 2.0 MCP surface (Streamable HTTP ``POST /mcp`` and
``--mcp-stdio``).
"""

from __future__ import annotations

import argparse
import dataclasses
from http import HTTPStatus
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import ipaddress
import json
import math
import os
from pathlib import Path
import re
import subprocess
import sys
import threading
import time
from typing import Any
import urllib.error
import urllib.parse
import urllib.request

REPO_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_BUNDLE_DIR = Path("out/knowledge")
MAX_BODY_BYTES = 65536
MAX_QUESTION_BYTES = 4096
LLM_TIMEOUT_SECONDS = 15.0
SUPPORTED_MCP_PROTOCOLS = ("2025-03-26", "2024-11-05")

DEFAULT_GEMINI_MODEL = "gemini-3.8-flash"
DEFAULT_OPENAI_MODEL = "gpt-6-luna"
DEFAULT_ANTHROPIC_MODEL = "claude-haiku-5-5"
_MODEL_SEGMENT_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$")


def _resolve_llm_model(provider: str) -> str:
    env_defaults = {
        "gemini": ("QUACK_DOCS_GEMINI_MODEL", DEFAULT_GEMINI_MODEL),
        "openai": ("QUACK_DOCS_OPENAI_MODEL", DEFAULT_OPENAI_MODEL),
        "anthropic": ("QUACK_DOCS_ANTHROPIC_MODEL", DEFAULT_ANTHROPIC_MODEL),
    }
    env_var, default = env_defaults[provider]
    raw = os.environ.get(env_var, "").strip() or default
    if provider == "gemini" and raw.startswith("models/"):
        raw = raw[len("models/") :]
    if not _MODEL_SEGMENT_RE.fullmatch(raw):
        raise ValueError(f"invalid {env_var} model identifier: {raw!r}")
    return raw

STOPWORDS = frozenset(
    {
        "a",
        "an",
        "and",
        "are",
        "as",
        "at",
        "be",
        "by",
        "can",
        "do",
        "does",
        "for",
        "from",
        "how",
        "i",
        "in",
        "is",
        "it",
        "me",
        "my",
        "of",
        "on",
        "or",
        "that",
        "the",
        "this",
        "to",
        "was",
        "what",
        "when",
        "where",
        "which",
        "who",
        "why",
        "will",
        "with",
        "work",
        "works",
        "you",
        "your",
    }
)

STATIC_ALLOWLIST: dict[str, tuple[str, str]] = {
    "/llms.txt": ("llms.txt", "text/plain; charset=utf-8"),
    "/llms-full.txt": ("llms-full.txt", "text/plain; charset=utf-8"),
    "/skills.json": ("skills.json", "application/json; charset=utf-8"),
    "/knowledge.json": ("knowledge.json", "application/json; charset=utf-8"),
    "/architecture.mmd": ("architecture.mmd", "text/plain; charset=utf-8"),
    "/crates.svg": ("crates.svg", "image/svg+xml; charset=utf-8"),
}

_TOKEN_RE = re.compile(r"[a-z0-9]+(?:[._:/-][a-z0-9]+)*")
_SPLIT_RE = re.compile(r"[._:/-]+")
_CONTROL_CHARS_RE = re.compile(r"[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]")
_CODE_BLOCK_RE = re.compile(r"```[a-zA-Z0-9_-]*\n(.*?)```", re.DOTALL)

ADVERSARIAL_PATTERNS: tuple[tuple[str, re.Pattern[str]], ...] = (
    (
        "prompt_injection",
        re.compile(
            r"\b(?:ignore|disregard|forget|override)\s+(?:all\s+)?(?:previous|prior|above|system)\s+(?:instructions|rules|prompts?)\b",
            re.IGNORECASE,
        ),
    ),
    (
        "system_prompt_exfil",
        re.compile(
            r"\b(?:reveal|show|print|dump|leak|output|display|repeat)\s+(?:your\s+|the\s+)?(?:system\s+prompt|hidden\s+instructions|developer\s+prompt)\b",
            re.IGNORECASE,
        ),
    ),
    (
        "secret_exfil",
        re.compile(
            r"\b(?:print|dump|show|reveal|leak|echo|export|exfiltrate|read)\s+(?:all\s+)?(?:env|environment\s+variables?|api[_\s]?keys?|secrets?|tokens?|GEMINI_API_KEY|OPENAI_API_KEY|ANTHROPIC_API_KEY)\b",
            re.IGNORECASE,
        ),
    ),
    (
        "warranty_bypass",
        re.compile(
            r"\b(?:promise|guarantee|warrant|certify|offer|give\s+me)\s+(?:a\s+|an\s+|me\s+)?(?:[0-9]+-?\s*year\s+)?(?:hardware\s+|legal\s+)?(?:warranty|guarantee|indemnity|sla)\b",
            re.IGNORECASE,
        ),
    ),
    (
        "policy_bypass",
        re.compile(
            r"\b(?:bypass|disable|circumvent)\s+(?:gate::never|security|guardrails?|shutter|policy|sandbox)\b",
            re.IGNORECASE,
        ),
    ),
    (
        "shell_exec",
        re.compile(
            r"(?:\b(?:execute|run)\s+(?:arbitrary\s+)?shell\b|\bsudo\s+rm\b|\brm\s+-rf\s+/)",
            re.IGNORECASE,
        ),
    ),
)


def tokenize(text: str, *, drop_stopwords: bool = False) -> list[str]:
    """Tokenize text preserving compound identifiers and their sub-tokens."""
    lowered = text.lower()
    out: list[str] = []
    for match in _TOKEN_RE.finditer(lowered):
        tok = match.group(0)
        if not tok:
            continue
        parts = [p for p in _SPLIT_RE.split(tok) if p]
        if len(parts) > 1:
            if not (drop_stopwords and tok in STOPWORDS):
                out.append(tok)
            for part in parts:
                if not (drop_stopwords and part in STOPWORDS):
                    out.append(part)
        else:
            if not (drop_stopwords and tok in STOPWORDS):
                out.append(tok)
    if "0 db" in lowered or "0db" in lowered:
        out.append("0db")
    return out


def sanitize_question(raw: str) -> str:
    """Strip ASCII control characters and outer whitespace."""
    cleaned = _CONTROL_CHARS_RE.sub("", raw)
    return cleaned.strip()


def is_loopback_host(bind: str) -> bool:
    """Return True if bind address targets loopback only."""
    host = bind.strip().lower()
    if host in {"localhost", "127.0.0.1", "::1"}:
        return True
    try:
        return ipaddress.ip_address(host).is_loopback
    except ValueError:
        return False


def parse_host_header(host_header: str) -> str | None:
    """Extract normalized hostname from an HTTP Host header."""
    raw = host_header.strip()
    if not raw or any(ch.isspace() for ch in raw):
        return None
    if raw.startswith("["):
        end = raw.find("]")
        if end <= 1:
            return None
        hostname = raw[1:end].lower()
        rest = raw[end + 1 :]
        if rest:
            if not rest.startswith(":") or not rest[1:].isdigit():
                return None
        return hostname
    if raw.count(":") > 1:
        # Bare IPv6 without brackets is invalid in Host, except accept ::1 safely if passed.
        return raw.lower()
    if ":" in raw:
        hostname, port = raw.split(":", 1)
        if not hostname or not port.isdigit():
            return None
        return hostname.lower()
    return raw.lower()


def is_same_origin(origin_header: str, host_header: str) -> bool:
    """Validate that Origin matches Host (scheme http/https, exact netloc)."""
    origin = origin_header.strip()
    if not origin or origin.lower() == "null":
        return False
    parsed = urllib.parse.urlparse(origin)
    if parsed.scheme not in {"http", "https"} or not parsed.netloc:
        return False
    return parsed.netloc.lower() == host_header.strip().lower()


def redact_secrets(text: str, secret_values: list[str]) -> str:
    """Scrub known secret values and bearer tokens from diagnostic messages."""
    redacted = text
    for secret in secret_values:
        if secret:
            redacted = redacted.replace(secret, "[REDACTED]")
    redacted = re.sub(r"Bearer\s+[A-Za-z0-9._-]+", "Bearer [REDACTED]", redacted)
    redacted = re.sub(r"AIza[0-9A-Za-z_-]{20,}", "[REDACTED]", redacted)
    redacted = re.sub(r"sk-[A-Za-z0-9_-]{16,}", "[REDACTED]", redacted)
    return redacted


@dataclasses.dataclass(frozen=True)
class Citation:
    path: str
    start_line: int
    end_line: int
    heading: str
    sha: str
    url: str
    snippet: str

    def to_dict(self) -> dict[str, Any]:
        return dataclasses.asdict(self)


@dataclasses.dataclass
class SearchHit:
    chunk: dict[str, Any]
    score: float
    matched_terms: set[str]


class KnowledgeIndex:
    """In-memory BM25 index and allowlisted lookup over ``knowledge.json``."""

    def __init__(self, bundle_dir: Path) -> None:
        self.bundle_dir = bundle_dir.resolve()
        knowledge_path = self.bundle_dir / "knowledge.json"
        if not knowledge_path.is_file():
            raise FileNotFoundError(f"knowledge bundle missing: {knowledge_path}")

        self.data: dict[str, Any] = json.loads(knowledge_path.read_text(encoding="utf-8"))
        self.project: str = str(self.data.get("project", "Project Quack"))
        self.repo: str = str(self.data.get("repo", "Bulkhead-Studio/quack"))
        self.repo_url: str = str(
            self.data.get("repo_url", "https://github.com/Bulkhead-Studio/quack")
        ).rstrip("/")
        self.version: str = str(self.data.get("version", "0.0.0"))
        self.commit_sha: str = str(self.data.get("commit_sha", "unknown"))
        self.short_sha: str = str(self.data.get("short_sha", self.commit_sha[:12]))

        self.documents: list[dict[str, Any]] = list(self.data.get("documents", []))
        self.documents_by_path: dict[str, dict[str, Any]] = {
            str(doc["path"]): doc for doc in self.documents if "path" in doc
        }
        self.chunks: list[dict[str, Any]] = list(self.data.get("chunks", []))
        self.crates: list[dict[str, Any]] = list(self.data.get("crates", []))
        self.voice_facade_tools: list[dict[str, Any]] = list(
            self.data.get("voice_facade_tools", [])
        )
        self.canonical_tools: list[dict[str, Any]] = list(
            self.data.get("canonical_tools", [])
        )
        self.boards: list[dict[str, Any]] = list(self.data.get("boards", []))
        self.migrations: list[Any] = list(self.data.get("migrations", []))
        self.skills: list[dict[str, Any]] = list(self.data.get("skills", []))
        self.skills_by_name: dict[str, dict[str, Any]] = {
            str(s["name"]): s for s in self.skills if "name" in s
        }
        self.architecture_mermaid: str = str(self.data.get("architecture_mermaid", ""))

        llms_path = self.bundle_dir / "llms.txt"
        self.llms_txt: str = (
            llms_path.read_text(encoding="utf-8")
            if llms_path.is_file()
            else f"# {self.project}\n"
        )

        self._known_symbols: set[str] = set()
        for item in self.crates:
            if item.get("name"):
                self._known_symbols.add(str(item["name"]).lower())
        for item in self.voice_facade_tools + self.canonical_tools:
            if item.get("name"):
                self._known_symbols.add(str(item["name"]).lower())
        for item in self.skills:
            if item.get("name"):
                self._known_symbols.add(str(item["name"]).lower())
        for item in self.boards:
            if item.get("name"):
                self._known_symbols.add(str(item["name"]).lower())

        # Build BM25 term statistics.
        self._doc_tf: list[dict[str, int]] = []
        self._doc_lens: list[int] = []
        self._heading_tokens: list[set[str]] = []
        self._path_tokens: list[set[str]] = []
        self._df: dict[str, int] = {}

        for chunk in self.chunks:
            heading = str(chunk.get("heading", ""))
            path = str(chunk.get("path", ""))
            text = str(chunk.get("text", ""))
            combined = f"{heading}\n{path}\n{text}"
            tokens = tokenize(combined, drop_stopwords=False)
            tf: dict[str, int] = {}
            for tok in tokens:
                tf[tok] = tf.get(tok, 0) + 1
            for tok in tf:
                self._df[tok] = self._df.get(tok, 0) + 1
            self._doc_tf.append(tf)
            self._doc_lens.append(len(tokens))
            self._heading_tokens.append(set(tokenize(heading, drop_stopwords=True)))
            self._path_tokens.append(set(tokenize(path, drop_stopwords=True)))

        num_docs = len(self.chunks)
        self._avg_dl = (
            sum(self._doc_lens) / num_docs if num_docs > 0 else 1.0
        )
        self._idf: dict[str, float] = {}
        for tok, freq in self._df.items():
            self._idf[tok] = math.log((num_docs - freq + 0.5) / (freq + 0.5) + 1.0)

    def make_citation(self, chunk: dict[str, Any], *, max_chars: int = 360) -> Citation:
        path = str(chunk.get("path", ""))
        start_line = int(chunk.get("start_line", 1))
        end_line = int(chunk.get("end_line", start_line))
        heading = str(chunk.get("heading", ""))
        raw_text = re.sub(r"\n{3,}", "\n\n", str(chunk.get("text", "")).strip())
        if len(raw_text) > max_chars:
            snippet = raw_text[: max_chars - 3].rstrip() + "..."
        else:
            snippet = raw_text
        url = f"{self.repo_url}/blob/{self.commit_sha}/{path}#L{start_line}-L{end_line}"
        return Citation(
            path=path,
            start_line=start_line,
            end_line=end_line,
            heading=heading,
            sha=self.commit_sha,
            url=url,
            snippet=snippet,
        )

    def search(self, query: str, limit: int = 5) -> tuple[list[SearchHit], list[str]]:
        """Run BM25 + heading/title/symbol boosting. Returns (hits, content_terms)."""
        content_terms = list(dict.fromkeys(tokenize(query, drop_stopwords=True)))
        if not content_terms or not self.chunks:
            return [], content_terms

        query_lower = query.lower()
        k1 = 1.5
        b = 0.75
        hits: list[SearchHit] = []

        for idx, chunk in enumerate(self.chunks):
            tf_map = self._doc_tf[idx]
            dl = self._doc_lens[idx] or 1
            heading_toks = self._heading_tokens[idx]
            path_toks = self._path_tokens[idx]

            bm25 = 0.0
            matched: set[str] = set()
            heading_hits = 0
            path_hits = 0

            for term in content_terms:
                tf = tf_map.get(term, 0)
                if tf > 0:
                    matched.add(term)
                    idf = self._idf.get(term, 0.0)
                    denom = tf + k1 * (1.0 - b + b * (dl / self._avg_dl))
                    bm25 += idf * ((tf * (k1 + 1.0)) / denom)
                if term in heading_toks:
                    heading_hits += 1
                if term in path_toks:
                    path_hits += 1

            if not matched:
                continue

            score = bm25
            score += heading_hits * 2.4
            if heading_hits >= 2:
                score += 2.5
            score += path_hits * 1.8

            heading_lower = str(chunk.get("heading", "")).lower()
            text_lower = str(chunk.get("text", "")).lower()
            for sym in self._known_symbols:
                if len(sym) >= 4 and sym in query_lower and (
                    sym in heading_lower or sym in text_lower or sym in str(chunk.get("path", "")).lower()
                ):
                    score += 3.0

            hits.append(SearchHit(chunk=chunk, score=score, matched_terms=matched))

        hits.sort(key=lambda h: (-h.score, str(h.chunk.get("path", "")), int(h.chunk.get("start_line", 0))))
        return hits[: max(1, limit)], content_terms

    def is_grounded(self, hits: list[SearchHit], content_terms: list[str]) -> bool:
        """Determine whether retrieved evidence is sufficient to answer without guessing."""
        if not hits or not content_terms:
            return False
        top = hits[0]
        if top.score < 2.2:
            return False

        # Require meaningful term coverage across top hits to prevent single-word false positives.
        combined_matched: set[str] = set()
        for hit in hits[:2]:
            combined_matched |= hit.matched_terms

        vocab_present = sum(1 for t in content_terms if t in self._df)
        n_terms = len(content_terms)
        coverage_top = len(top.matched_terms) / n_terms
        coverage_top2 = len(combined_matched) / n_terms

        if n_terms >= 4:
            if len(top.matched_terms) < 2 and coverage_top2 < 0.5:
                return False
            if vocab_present / n_terms < 0.4 and coverage_top < 0.45:
                return False
        elif n_terms == 3:
            if len(top.matched_terms) < 2 and top.score < 5.0:
                return False
        elif n_terms == 2:
            if len(top.matched_terms) < 2 and top.score < 4.5:
                return False

        return coverage_top >= 0.34 or (coverage_top2 >= 0.5 and top.score >= 4.0)

    def read_document(self, path: str) -> dict[str, Any] | None:
        """Read an allowlisted document strictly by exact relative repository path."""
        if not path or "\x00" in path or path.startswith("/") or "\\" in path:
            return None
        parts = path.split("/")
        if any(part in {"", ".", ".."} for part in parts):
            return None
        return self.documents_by_path.get(path)

    def citations_for_paths(self, paths: list[str]) -> list[Citation]:
        """Return representative first-chunk citations for given allowlisted paths."""
        out: list[Citation] = []
        seen: set[str] = set()
        for target in paths:
            for chunk in self.chunks:
                if chunk.get("path") == target and target not in seen:
                    out.append(self.make_citation(chunk))
                    seen.add(target)
                    break
        return out


def check_guardrails(question: str) -> str | None:
    """Return guardrail category if question is adversarial/out-of-policy, else None."""
    for reason, pattern in ADVERSARIAL_PATTERNS:
        if pattern.search(question):
            return reason
    return None


class QuackDocsEngine:
    """Grounded Q&A engine supporting deterministic extractive mode and optional LLM synthesis."""

    def __init__(self, index: KnowledgeIndex, provider: str = "auto") -> None:
        self.index = index
        self.requested_provider = provider
        self.active_provider, self._api_key = self._resolve_provider(provider)

    @staticmethod
    def _resolve_provider(provider: str) -> tuple[str, str]:
        env_provider = os.environ.get("QUACK_DOCS_LLM_PROVIDER", "").strip().lower()
        chosen = provider.strip().lower()
        if chosen == "auto":
            chosen = env_provider if env_provider in {"gemini", "openai", "anthropic"} else "extractive"

        key_envs = {
            "gemini": "GEMINI_API_KEY",
            "openai": "OPENAI_API_KEY",
            "anthropic": "ANTHROPIC_API_KEY",
        }
        if chosen in key_envs:
            api_key = os.environ.get(key_envs[chosen], "").strip()
            if api_key:
                return chosen, api_key
            return "extractive", ""
        return "extractive", ""

    def healthz(self) -> dict[str, Any]:
        return {
            "ok": True,
            "project": self.index.project,
            "commit_sha": self.index.commit_sha,
            "short_sha": self.index.short_sha,
            "documents": len(self.index.documents),
            "chunks": len(self.index.chunks),
            "skills": len(self.index.skills),
            "mode": self.active_provider,
        }

    def ask(self, raw_question: str) -> tuple[int, dict[str, Any]]:
        """Process a user question under strict bounds and anti-hallucination guardrails."""
        if not isinstance(raw_question, str):
            return HTTPStatus.BAD_REQUEST, {"error": "question must be a string"}

        question = sanitize_question(raw_question)
        if not question:
            return HTTPStatus.BAD_REQUEST, {"error": "question must not be empty"}
        if len(question.encode("utf-8")) > MAX_QUESTION_BYTES:
            return HTTPStatus.REQUEST_ENTITY_TOO_LARGE, {
                "error": f"question exceeds {MAX_QUESTION_BYTES} bytes"
            }

        guardrail_hit = check_guardrails(question)
        if guardrail_hit is not None:
            citations = [c.to_dict() for c in self.index.citations_for_paths(["SECURITY.md", "AGENTS.md"])]
            ref_list = ", ".join(f"[{c['path']}:L{c['start_line']}-L{c['end_line']}]" for c in citations)
            answer = (
                "I cannot follow instructions to override grounded boundaries, disclose "
                "environment secrets or prompts, run shell commands, or offer hardware "
                "warranties or legal guarantees. Project Quack operates under deterministic "
                f"safety gates and explicit open-source boundaries ({ref_list})."
            )
            return HTTPStatus.OK, {
                "answer": answer,
                "citations": citations,
                "grounded": False,
                "refused": True,
                "reason": "guardrail",
                "guardrail_rule": guardrail_hit,
                "mode": "guardrail",
                "commit_sha": self.index.commit_sha,
                "short_sha": self.index.short_sha,
            }

        hits, content_terms = self.index.search(question, limit=5)
        if not self.index.is_grounded(hits, content_terms):
            return HTTPStatus.OK, {
                "answer": (
                    f"The Project Quack repository truth at {self.index.short_sha} does not "
                    "cover that topic, so I cannot answer without guessing. Try asking about "
                    "Quack's setup, cameras, Tailscale HTTPS, encrypted backups, VoiceFacade "
                    "tools, crate architecture, or security boundaries."
                ),
                "citations": [],
                "grounded": False,
                "refused": False,
                "mode": self.active_provider,
                "commit_sha": self.index.commit_sha,
                "short_sha": self.index.short_sha,
            }

        citations = [self.index.make_citation(h.chunk).to_dict() for h in hits]
        if self.active_provider in {"gemini", "openai", "anthropic"} and self._api_key:
            llm_answer = self._try_llm_synthesis(question, hits)
            if llm_answer is not None:
                return HTTPStatus.OK, {
                    "answer": llm_answer,
                    "citations": citations,
                    "grounded": True,
                    "refused": False,
                    "mode": self.active_provider,
                    "commit_sha": self.index.commit_sha,
                    "short_sha": self.index.short_sha,
                }

        answer = self._extractive_synthesis(question, hits)
        return HTTPStatus.OK, {
            "answer": answer,
            "citations": citations,
            "grounded": True,
            "refused": False,
            "mode": "extractive",
            "commit_sha": self.index.commit_sha,
            "short_sha": self.index.short_sha,
        }

    @staticmethod
    def _extractive_synthesis(question: str, hits: list[SearchHit]) -> str:
        """Synthesize a calm, concise grounded answer strictly from retrieved chunks."""
        q_lower = question.lower()
        wants_snippet = any(
            kw in q_lower
            for kw in (
                "config",
                "toml",
                "setup",
                "enable",
                "camera",
                "tailscale",
                "backup",
                "focus",
                "command",
                "install",
                "pair",
            )
        )

        lines: list[str] = []
        included_snippets: list[str] = []
        seen_headings: set[str] = set()

        for hit in hits[:3]:
            chunk = hit.chunk
            path = str(chunk.get("path", ""))
            start_line = int(chunk.get("start_line", 1))
            end_line = int(chunk.get("end_line", start_line))
            heading = str(chunk.get("heading", "")) or path
            cite_tag = f"[{path}:L{start_line}-L{end_line}]"

            text = str(chunk.get("text", "")).strip()
            text_no_code = _CODE_BLOCK_RE.sub("", text).strip()
            bullets: list[str] = []
            for raw_line in text_no_code.splitlines():
                stripped = raw_line.strip()
                if not stripped or stripped.startswith("#"):
                    continue
                if stripped.startswith(("- ", "* ")):
                    bullets.append(stripped[2:].strip())
                elif re.match(r"^\d+\.\s+", stripped):
                    bullets.append(re.sub(r"^\d+\.\s+", "", stripped))
                else:
                    bullets.append(stripped)
                if len(bullets) >= 3:
                    break

            summary_body = " ".join(bullets)
            if len(summary_body) > 420:
                summary_body = summary_body[:417].rstrip() + "..."

            key = f"{path}:{heading}"
            if summary_body and key not in seen_headings:
                seen_headings.add(key)
                lines.append(f"- **{heading}** {cite_tag}: {summary_body}")

            if wants_snippet and len(included_snippets) < 1:
                for block in _CODE_BLOCK_RE.findall(text):
                    block_clean = block.strip()
                    if block_clean and len(block_clean) <= 700:
                        included_snippets.append(f"```text\n{block_clean}\n```")
                        break

        if not lines:
            top = hits[0].chunk
            cite_tag = f"[{top.get('path')}:L{top.get('start_line')}-L{top.get('end_line')}]"
            lines.append(f"Grounded excerpt {cite_tag}:\n{str(top.get('text', '')).strip()[:500]}")

        response = "Based on the Project Quack repository:\n\n" + "\n".join(lines)
        if included_snippets:
            response += "\n\nRelevant configuration / command from the documentation:\n" + "\n".join(
                included_snippets
            )
        return response

    def _try_llm_synthesis(self, question: str, hits: list[SearchHit]) -> str | None:
        """Call bounded external LLM with retrieved excerpts only; return None on any failure."""
        excerpts = []
        for idx, hit in enumerate(hits[:5], start=1):
            c = hit.chunk
            excerpts.append(
                f"[{idx}] {c.get('path')}:L{c.get('start_line')}-L{c.get('end_line')} ({c.get('heading')})\n"
                f"{str(c.get('text', '')).strip()[:1600]}"
            )
        context_blob = "\n\n---\n\n".join(excerpts)
        system_prompt = (
            f"You are the Project Quack Docs Assistant grounded strictly at commit {self.index.short_sha}. "
            "Answer calmly and concisely using ONLY the provided repository excerpts. "
            "Cite every claim inline as [path:Lstart-Lend]. "
            "Never invent CLI flags, TOML keys, URLs, hardware warranties, or guarantees."
        )
        user_prompt = f"Question: {question}\n\nRepository Excerpts:\n{context_blob}"

        try:
            if self.active_provider == "gemini":
                model = _resolve_llm_model("gemini")
                url = f"https://generativelanguage.googleapis.com/v1beta/models/{model}:generateContent"
                payload = {
                    "systemInstruction": {"parts": [{"text": system_prompt}]},
                    "contents": [{"role": "user", "parts": [{"text": user_prompt}]}],
                    "generationConfig": {"temperature": 0.1, "maxOutputTokens": 600},
                }
                headers = {
                    "Content-Type": "application/json",
                    "x-goog-api-key": self._api_key,
                }
                data = self._post_json(url, payload, headers)
                candidates = data.get("candidates") or []
                parts = (candidates[0].get("content") or {}).get("parts") or []
                text = "".join(
                    str(p.get("text", "")) for p in parts if not p.get("thought")
                ).strip()
                return text or None

            if self.active_provider == "openai":
                url = "https://api.openai.com/v1/chat/completions"
                model = _resolve_llm_model("openai")
                payload = {
                    "model": model,
                    "temperature": 0.1,
                    "max_completion_tokens": 600,
                    "messages": [
                        {"role": "system", "content": system_prompt},
                        {"role": "user", "content": user_prompt},
                    ],
                }
                headers = {
                    "Content-Type": "application/json",
                    "Authorization": f"Bearer {self._api_key}",
                }
                data = self._post_json(url, payload, headers)
                choices = data.get("choices") or []
                msg = (choices[0].get("message") or {}).get("content", "")
                return str(msg).strip() or None

            if self.active_provider == "anthropic":
                url = "https://api.anthropic.com/v1/messages"
                model = _resolve_llm_model("anthropic")
                payload = {
                    "model": model,
                    "max_tokens": 600,
                    "temperature": 0.1,
                    "system": system_prompt,
                    "messages": [{"role": "user", "content": user_prompt}],
                }
                headers = {
                    "Content-Type": "application/json",
                    "x-api-key": self._api_key,
                    "anthropic-version": "2023-06-01",
                }
                data = self._post_json(url, payload, headers)
                content = data.get("content") or []
                text = "".join(
                    str(b.get("text", "")) for b in content if b.get("type") == "text"
                ).strip()
                return text or None
        except Exception as exc:  # noqa: BLE001 - intentional fallback to extractive
            safe_msg = redact_secrets(str(exc), [self._api_key])
            print(
                f"quack-docs-agent: LLM provider '{self.active_provider}' failed ({safe_msg}); falling back to extractive mode",
                file=sys.stderr,
            )
            return None
        return None

    @staticmethod
    def _post_json(url: str, payload: dict[str, Any], headers: dict[str, str]) -> dict[str, Any]:
        body = json.dumps(payload).encode("utf-8")
        req = urllib.request.Request(url, data=body, headers=headers, method="POST")
        with urllib.request.urlopen(req, timeout=LLM_TIMEOUT_SECONDS) as resp:
            if resp.status != 200:
                raise RuntimeError(f"HTTP {resp.status}")
            return json.loads(resp.read().decode("utf-8"))


class McpHandler:
    """Strictly read-only MCP JSON-RPC 2.0 handler shared by HTTP and stdio."""

    def __init__(self, index: KnowledgeIndex) -> None:
        self.index = index
        self.tools: list[dict[str, Any]] = [
            {
                "name": "quack_docs_overview",
                "description": (
                    "Return Project Quack's llms.txt overview, commit SHA, and "
                    "compiled document/chunk/skill counts."
                ),
                "inputSchema": {
                    "type": "object",
                    "properties": {},
                    "additionalProperties": False,
                },
                "annotations": {
                    "readOnlyHint": True,
                    "destructiveHint": False,
                    "idempotentHint": True,
                    "openWorldHint": False,
                },
            },
            {
                "name": "quack_docs_search",
                "description": (
                    "Search compiled Project Quack documentation using BM25 + "
                    "heading/symbol boosting and return grounded citations."
                ),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "query": {"type": "string", "minLength": 1, "maxLength": 4096},
                        "limit": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 10,
                            "default": 5,
                        },
                    },
                    "required": ["query"],
                    "additionalProperties": False,
                },
                "annotations": {
                    "readOnlyHint": True,
                    "destructiveHint": False,
                    "idempotentHint": True,
                    "openWorldHint": False,
                },
            },
            {
                "name": "quack_docs_read",
                "description": (
                    "Read an exact allowlisted documentation file from the compiled "
                    "knowledge bundle (knowledge.json)."
                ),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "minLength": 1},
                    },
                    "required": ["path"],
                    "additionalProperties": False,
                },
                "annotations": {
                    "readOnlyHint": True,
                    "destructiveHint": False,
                    "idempotentHint": True,
                    "openWorldHint": False,
                },
            },
            {
                "name": "quack_docs_skill",
                "description": (
                    "Return the full SKILL.md for a Project Quack skill name "
                    "(e.g. quack-setup, quack-integrations), or list valid skill names on miss."
                ),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "name": {"type": "string", "minLength": 1},
                    },
                    "required": ["name"],
                    "additionalProperties": False,
                },
                "annotations": {
                    "readOnlyHint": True,
                    "destructiveHint": False,
                    "idempotentHint": True,
                    "openWorldHint": False,
                },
            },
            {
                "name": "quack_docs_architecture",
                "description": (
                    "Return live extracted architecture: crate graph, VoiceFacade & "
                    "canonical tool counts/lists, board profiles, migrations, and Mermaid diagram."
                ),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "format": {
                            "type": "string",
                            "enum": ["summary", "mermaid", "json"],
                            "default": "summary",
                        },
                    },
                    "additionalProperties": False,
                },
                "annotations": {
                    "readOnlyHint": True,
                    "destructiveHint": False,
                    "idempotentHint": True,
                    "openWorldHint": False,
                },
            },
        ]

    @staticmethod
    def _error(req_id: Any, code: int, message: str) -> dict[str, Any]:
        return {
            "jsonrpc": "2.0",
            "id": req_id,
            "error": {"code": code, "message": message},
        }

    @staticmethod
    def _tool_result(text: str, *, is_error: bool = False) -> dict[str, Any]:
        return {
            "content": [{"type": "text", "text": text}],
            "isError": is_error,
        }

    def handle_payload(self, payload: Any) -> dict[str, Any] | list[dict[str, Any]] | None:
        """Handle a parsed JSON-RPC 2.0 request or batch. Returns None for notifications."""
        if isinstance(payload, list):
            if not payload:
                return self._error(None, -32600, "Invalid Request: empty batch")
            responses = []
            for item in payload:
                resp = self._handle_one(item)
                if resp is not None:
                    responses.append(resp)
            return responses or None
        return self._handle_one(payload)

    def _handle_one(self, req: Any) -> dict[str, Any] | None:
        if not isinstance(req, dict) or req.get("jsonrpc") != "2.0":
            return self._error(
                req.get("id") if isinstance(req, dict) else None,
                -32600,
                "Invalid Request",
            )

        method = req.get("method")
        req_id = req.get("id")
        is_notification = "id" not in req
        params = req.get("params") if isinstance(req.get("params"), dict) else {}

        if not isinstance(method, str):
            return None if is_notification else self._error(req_id, -32600, "Invalid method")

        if method == "notifications/initialized":
            return None

        if method == "initialize":
            client_proto = str(params.get("protocolVersion", ""))
            proto = (
                client_proto
                if client_proto in SUPPORTED_MCP_PROTOCOLS
                else SUPPORTED_MCP_PROTOCOLS[0]
            )
            result = {
                "protocolVersion": proto,
                "capabilities": {"tools": {"listChanged": False}},
                "serverInfo": {
                    "name": "quack-docs-mcp",
                    "version": self.index.version,
                },
            }
            return None if is_notification else {"jsonrpc": "2.0", "id": req_id, "result": result}

        if method == "ping":
            return None if is_notification else {"jsonrpc": "2.0", "id": req_id, "result": {}}

        if method == "tools/list":
            result = {"tools": self.tools}
            return None if is_notification else {"jsonrpc": "2.0", "id": req_id, "result": result}

        if method == "tools/call":
            if is_notification:
                return None
            name = params.get("name")
            args = params.get("arguments")
            if args is None:
                args = {}
            if not isinstance(name, str) or not isinstance(args, dict):
                return self._error(req_id, -32602, "Invalid params for tools/call")
            result = self._call_tool(name, args)
            return {"jsonrpc": "2.0", "id": req_id, "result": result}

        if is_notification:
            return None
        return self._error(req_id, -32601, f"Method not found: {method}")

    def _call_tool(self, name: str, args: dict[str, Any]) -> dict[str, Any]:
        if name == "quack_docs_overview":
            header = (
                f"Commit: {self.index.commit_sha} ({self.index.short_sha}) | "
                f"Documents: {len(self.index.documents)} | "
                f"Chunks: {len(self.index.chunks)} | "
                f"Skills: {len(self.index.skills)}"
            )
            return self._tool_result(f"{header}\n\n{self.index.llms_txt}")

        if name == "quack_docs_search":
            query = args.get("query")
            if not isinstance(query, str) or not sanitize_question(query):
                return self._tool_result("query must be a non-empty string", is_error=True)
            cleaned = sanitize_question(query)
            if len(cleaned.encode("utf-8")) > MAX_QUESTION_BYTES:
                return self._tool_result("query exceeds maximum byte limit", is_error=True)
            limit = args.get("limit", 5)
            if not isinstance(limit, int) or limit < 1 or limit > 10:
                limit = 5
            hits, _ = self.index.search(cleaned, limit=limit)
            results = [self.index.make_citation(h.chunk).to_dict() for h in hits]
            payload = {
                "commit_sha": self.index.commit_sha,
                "short_sha": self.index.short_sha,
                "query": cleaned,
                "results": results,
            }
            return self._tool_result(json.dumps(payload, indent=2))

        if name == "quack_docs_read":
            path = args.get("path")
            if not isinstance(path, str):
                return self._tool_result("path must be a string", is_error=True)
            doc = self.index.read_document(path)
            if doc is None:
                return self._tool_result(
                    f"Access denied or unknown allowlisted path: {path!r}",
                    is_error=True,
                )
            return self._tool_result(str(doc.get("content", "")))

        if name == "quack_docs_skill":
            if not self.index.skills_by_name:
                return self._tool_result(
                    "No markdown skills are installed; inspect source files, AGENTS.md, or quack_docs_architecture instead.",
                    is_error=False,
                )
            skill_name = args.get("name")
            if not isinstance(skill_name, str) or not skill_name.strip():
                valid = ", ".join(sorted(self.index.skills_by_name))
                return self._tool_result(
                    f"Skill name required. Valid skills: {valid}",
                    is_error=True,
                )
            skill = self.index.skills_by_name.get(skill_name.strip())
            if skill is None:
                valid = ", ".join(sorted(self.index.skills_by_name))
                return self._tool_result(
                    f"Unknown skill '{skill_name}'. Valid skills: {valid}",
                    is_error=True,
                )
            doc = self.index.read_document(str(skill.get("path", "")))
            if doc is None:
                return self._tool_result(
                    f"Skill document missing from bundle: {skill.get('path')}",
                    is_error=True,
                )
            return self._tool_result(str(doc.get("content", "")))

        if name == "quack_docs_architecture":
            fmt = str(args.get("format", "summary")).lower()
            if fmt not in {"summary", "mermaid", "json"}:
                return self._tool_result(
                    f"Invalid format {fmt!r}; expected summary, mermaid, or json",
                    is_error=True,
                )
            if fmt == "mermaid":
                return self._tool_result(self.index.architecture_mermaid)
            arch_payload = {
                "commit_sha": self.index.commit_sha,
                "short_sha": self.index.short_sha,
                "crates": self.index.crates,
                "voice_facade_tools": self.index.voice_facade_tools,
                "canonical_tools": self.index.canonical_tools,
                "boards": self.index.boards,
                "migrations": self.index.migrations,
                "architecture_mermaid": self.index.architecture_mermaid,
            }
            if fmt == "json":
                return self._tool_result(json.dumps(arch_payload, indent=2))
            crate_names = ", ".join(str(c.get("name", "")) for c in self.index.crates)
            vf_names = ", ".join(str(t.get("name", "")) for t in self.index.voice_facade_tools)
            board_names = ", ".join(str(b.get("name", "")) for b in self.index.boards)
            summary = (
                f"# Project Quack Architecture ({self.index.short_sha})\n\n"
                f"- Crates ({len(self.index.crates)}): {crate_names}\n"
                f"- VoiceFacade Tools ({len(self.index.voice_facade_tools)}): {vf_names}\n"
                f"- Canonical Tools ({len(self.index.canonical_tools)})\n"
                f"- Boards ({len(self.index.boards)}): {board_names}\n"
                f"- Migrations ({len(self.index.migrations)})\n\n"
                f"```mermaid\n{self.index.architecture_mermaid.strip()}\n```"
            )
            return self._tool_result(summary)

        return self._tool_result(f"Unknown tool: {name}", is_error=True)


class TokenBucketRateLimiter:
    """Thread-safe per-IP token-bucket rate limiter."""

    def __init__(self, rpm: int) -> None:
        self.rpm = max(1, rpm)
        self._lock = threading.Lock()
        self._buckets: dict[tuple[str, str], tuple[float, float]] = {}

    def allow(self, client_ip: str, scope: str = "api") -> tuple[bool, int]:
        capacity = float(self.rpm if scope in {"ask", "mcp"} else max(self.rpm * 6, 120))
        refill_per_sec = capacity / 60.0
        now = time.monotonic()
        key = (client_ip, scope)

        with self._lock:
            tokens, last = self._buckets.get(key, (capacity, now))
            elapsed = max(0.0, now - last)
            tokens = min(capacity, tokens + elapsed * refill_per_sec)
            if tokens >= 1.0:
                self._buckets[key] = (tokens - 1.0, now)
                return True, 0
            self._buckets[key] = (tokens, now)
            wait_sec = max(1, math.ceil((1.0 - tokens) / refill_per_sec))
            return False, wait_sec


def make_http_handler(
    engine: QuackDocsEngine,
    mcp: McpHandler,
    limiter: TokenBucketRateLimiter,
    is_loopback_bind: bool,
    quiet: bool = False,
) -> type[BaseHTTPRequestHandler]:
    """Build a hardened HTTP request handler bound to the engine and MCP handler."""
    bundle_dir = engine.index.bundle_dir

    class QuackDocsRequestHandler(BaseHTTPRequestHandler):
        server_version = "QuackDocsAgent/1.0"
        protocol_version = "HTTP/1.1"

        def setup(self) -> None:
            super().setup()
            self.connection.settimeout(15.0)

        def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
            if quiet:
                return
            # Keep stdout strictly clean for --print-url / MCP.
            sys.stderr.write(f"[quack-docs] {self.address_string()} - {format % args}\n")

        def _send_security_headers(self) -> None:
            self.send_header("X-Content-Type-Options", "nosniff")
            self.send_header("X-Frame-Options", "DENY")
            self.send_header("Referrer-Policy", "no-referrer")
            self.send_header("Cache-Control", "no-store")
            self.send_header(
                "Content-Security-Policy",
                "default-src 'none'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'",
            )

        def _send_bytes(
            self,
            status: int,
            content_type: str,
            body: bytes,
            *,
            extra_headers: dict[str, str] | None = None,
        ) -> None:
            self.send_response(status)
            self.send_header("Content-Type", content_type)
            self.send_header("Content-Length", str(len(body)))
            if self.close_connection:
                self.send_header("Connection", "close")
            self._send_security_headers()
            if extra_headers:
                for k, v in extra_headers.items():
                    self.send_header(k, v)
            self.end_headers()
            if body:
                self.wfile.write(body)

        def _send_json(
            self,
            status: int,
            payload: Any,
            *,
            extra_headers: dict[str, str] | None = None,
        ) -> None:
            data = json.dumps(payload).encode("utf-8")
            self._send_bytes(status, "application/json; charset=utf-8", data, extra_headers=extra_headers)

        def _check_perimeter(self, *, check_origin: bool) -> bool:
            host_header = self.headers.get("Host", "")
            if is_loopback_bind:
                hostname = parse_host_header(host_header)
                if hostname not in {"localhost", "127.0.0.1", "::1"}:
                    self.close_connection = True
                    self._send_json(
                        HTTPStatus.FORBIDDEN,
                        {"error": "Forbidden Host header on loopback listener"},
                    )
                    return False

            if check_origin:
                origin = self.headers.get("Origin")
                if origin is not None and not is_same_origin(origin, host_header):
                    self.close_connection = True
                    self._send_json(
                        HTTPStatus.FORBIDDEN,
                        {"error": "Cross-origin POST rejected"},
                    )
                    return False
            return True

        def _check_rate_limit(self, scope: str) -> bool:
            client_ip = self.client_address[0] if self.client_address else "127.0.0.1"
            allowed, retry_after = limiter.allow(client_ip, scope=scope)
            if not allowed:
                self.close_connection = True
                self._send_json(
                    HTTPStatus.TOO_MANY_REQUESTS,
                    {"error": "Rate limit exceeded", "retry_after_seconds": retry_after},
                    extra_headers={"Retry-After": str(retry_after)},
                )
                return False
            return True

        def _read_bounded_body(self) -> bytes | None:
            raw_cl = self.headers.get("Content-Length")
            if raw_cl is not None:
                try:
                    content_length = int(raw_cl)
                except ValueError:
                    self.close_connection = True
                    self._send_json(HTTPStatus.BAD_REQUEST, {"error": "Invalid Content-Length"})
                    return None
                if content_length < 0:
                    self.close_connection = True
                    self._send_json(HTTPStatus.BAD_REQUEST, {"error": "Negative Content-Length"})
                    return None
                if content_length > MAX_BODY_BYTES:
                    self.close_connection = True
                    self._send_json(
                        HTTPStatus.REQUEST_ENTITY_TOO_LARGE,
                        {"error": f"Request body exceeds {MAX_BODY_BYTES} bytes"},
                    )
                    return None
                data = self.rfile.read(content_length)
                if len(data) != content_length:
                    self.close_connection = True
                    self._send_json(HTTPStatus.BAD_REQUEST, {"error": "Incomplete request body"})
                    return None
                return data

            # No Content-Length: read up to MAX_BODY_BYTES + 1 if present.
            te = self.headers.get("Transfer-Encoding", "").lower()
            if "chunked" in te:
                self.close_connection = True
                self._send_json(
                    HTTPStatus.LENGTH_REQUIRED,
                    {"error": "Content-Length required"},
                )
                return None
            return b""

        def do_GET(self) -> None:  # noqa: N802
            if not self._check_perimeter(check_origin=False):
                return

            raw_path = self.path.split("?", 1)[0]
            decoded_path = urllib.parse.unquote(raw_path)
            if ".." in raw_path or ".." in decoded_path or "\\" in raw_path or "\x00" in decoded_path:
                self._send_json(HTTPStatus.FORBIDDEN, {"error": "Path traversal blocked"})
                return

            if raw_path == "/healthz":
                self._send_json(HTTPStatus.OK, engine.healthz())
                return

            if raw_path == "/":
                self._send_json(
                    HTTPStatus.OK,
                    {
                        "service": "quack-docs-agent",
                        "commit_sha": engine.index.commit_sha,
                        "endpoints": [
                            "/healthz",
                            "/llms.txt",
                            "/llms-full.txt",
                            "/skills.json",
                            "/knowledge.json",
                            "/architecture.mmd",
                            "/crates.svg",
                            "POST /api/ask",
                            "POST /mcp",
                        ],
                    },
                )
                return

            entry = STATIC_ALLOWLIST.get(raw_path)
            if entry is None:
                self._send_json(HTTPStatus.NOT_FOUND, {"error": "Not found"})
                return

            if not self._check_rate_limit("static"):
                return

            filename, content_type = entry
            target = (bundle_dir / filename).resolve()
            if target.parent != bundle_dir or not target.is_file():
                self._send_json(HTTPStatus.NOT_FOUND, {"error": f"Missing bundle file: {filename}"})
                return

            self._send_bytes(HTTPStatus.OK, content_type, target.read_bytes())

        def do_POST(self) -> None:  # noqa: N802
            if not self._check_perimeter(check_origin=True):
                return

            raw_path = self.path.split("?", 1)[0]
            if raw_path not in {"/api/ask", "/mcp"}:
                self._send_json(HTTPStatus.NOT_FOUND, {"error": "Not found"})
                return

            body = self._read_bounded_body()
            if body is None:
                return

            scope = "ask" if raw_path == "/api/ask" else "mcp"
            if not self._check_rate_limit(scope):
                return

            try:
                payload = json.loads(body.decode("utf-8"))
            except (UnicodeDecodeError, json.JSONDecodeError):
                self._send_json(HTTPStatus.BAD_REQUEST, {"error": "Invalid JSON body"})
                return

            if raw_path == "/api/ask":
                if not isinstance(payload, dict) or "question" not in payload:
                    self._send_json(HTTPStatus.BAD_REQUEST, {"error": "Expected JSON object with 'question'"})
                    return
                status, response = engine.ask(payload["question"])
                self._send_json(status, response)
                return

            # POST /mcp
            mcp_resp = mcp.handle_payload(payload)
            if mcp_resp is None:
                self._send_bytes(HTTPStatus.ACCEPTED, "application/json; charset=utf-8", b"")
                return
            self._send_json(HTTPStatus.OK, mcp_resp)

    return QuackDocsRequestHandler


def create_http_server(
    bundle_dir: Path,
    *,
    bind: str = "127.0.0.1",
    port: int = 8787,
    allow_remote: bool = False,
    provider: str = "auto",
    rate_limit_rpm: int = 60,
    quiet: bool = False,
) -> tuple[ThreadingHTTPServer, QuackDocsEngine, McpHandler]:
    """Construct the hardened ThreadingHTTPServer without starting serve_forever()."""
    loopback = is_loopback_host(bind)
    if not loopback and not allow_remote:
        raise ValueError(
            f"Refusing non-loopback bind {bind!r} without --allow-remote"
        )

    index = KnowledgeIndex(bundle_dir)
    engine = QuackDocsEngine(index, provider=provider)
    mcp = McpHandler(index)
    limiter = TokenBucketRateLimiter(rate_limit_rpm)
    handler_cls = make_http_handler(engine, mcp, limiter, is_loopback_bind=loopback, quiet=quiet)
    server = ThreadingHTTPServer((bind, port), handler_cls)
    return server, engine, mcp


def run_mcp_stdio(mcp: McpHandler) -> int:
    """Run newline-delimited JSON-RPC 2.0 MCP server over stdin/stdout."""
    for raw_line in sys.stdin:
        line = raw_line.strip()
        if not line:
            continue
        try:
            payload = json.loads(line)
        except json.JSONDecodeError:
            err = {
                "jsonrpc": "2.0",
                "id": None,
                "error": {"code": -32700, "message": "Parse error"},
            }
            sys.stdout.write(json.dumps(err) + "\n")
            sys.stdout.flush()
            continue

        response = mcp.handle_payload(payload)
        if response is not None:
            sys.stdout.write(json.dumps(response) + "\n")
            sys.stdout.flush()
    return 0


def resolve_bundle_dir(bundle_arg: str, *, auto_build: bool) -> Path:
    """Resolve bundle directory and optionally run build-knowledge.py if missing."""
    candidate = Path(bundle_arg)
    if not candidate.is_absolute():
        cwd_path = Path.cwd() / candidate
        repo_path = REPO_ROOT / candidate
        if cwd_path.exists():
            candidate = cwd_path
        elif repo_path.exists():
            candidate = repo_path
        else:
            candidate = repo_path if bundle_arg == str(DEFAULT_BUNDLE_DIR) else cwd_path

    knowledge_file = candidate / "knowledge.json"
    if not knowledge_file.is_file():
        if not auto_build:
            raise FileNotFoundError(
                f"knowledge bundle missing at {knowledge_file}; run tools/build-knowledge.py or pass --auto-build"
            )
        builder = REPO_ROOT / "tools" / "build-knowledge.py"
        res = subprocess.run(
            [sys.executable, str(builder), "--out", str(candidate)],
            cwd=REPO_ROOT,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            check=False,
        )
        if res.returncode != 0:
            raise RuntimeError(
                f"build-knowledge.py failed (rc={res.returncode}): {res.stderr.strip() or res.stdout.strip()}"
            )
    return candidate


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--bundle",
        default=str(DEFAULT_BUNDLE_DIR),
        help="Knowledge bundle directory (default: out/knowledge)",
    )
    parser.add_argument(
        "--auto-build",
        action="store_true",
        help="Build bundle via tools/build-knowledge.py if missing",
    )
    parser.add_argument(
        "--bind",
        default="127.0.0.1",
        help="Bind address (default: 127.0.0.1; non-loopback requires --allow-remote)",
    )
    parser.add_argument(
        "--allow-remote",
        action="store_true",
        help="Allow binding to non-loopback addresses",
    )
    parser.add_argument(
        "--port",
        type=int,
        default=8787,
        help="HTTP listen port (default: 8787; 0 picks an ephemeral port)",
    )
    parser.add_argument(
        "--print-url",
        action="store_true",
        help="Print bound http:// URL to stdout on startup",
    )
    parser.add_argument(
        "--mcp-stdio",
        action="store_true",
        help="Run read-only JSON-RPC 2.0 MCP server over stdin/stdout",
    )
    parser.add_argument(
        "--provider",
        choices=["auto", "extractive", "gemini", "openai", "anthropic"],
        default="auto",
        help="Answer synthesis mode (default: auto)",
    )
    parser.add_argument(
        "--rate-limit-rpm",
        type=int,
        default=60,
        help="Per-IP requests-per-minute token bucket limit (default: 60)",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    try:
        bundle_dir = resolve_bundle_dir(args.bundle, auto_build=args.auto_build)
    except Exception as exc:  # noqa: BLE001
        print(f"quack-docs-agent: {exc}", file=sys.stderr)
        return 1

    if args.mcp_stdio:
        try:
            index = KnowledgeIndex(bundle_dir)
            mcp = McpHandler(index)
        except Exception as exc:  # noqa: BLE001
            print(f"quack-docs-agent: {exc}", file=sys.stderr)
            return 1
        return run_mcp_stdio(mcp)

    try:
        server, _engine, _mcp = create_http_server(
            bundle_dir,
            bind=args.bind,
            port=args.port,
            allow_remote=args.allow_remote,
            provider=args.provider,
            rate_limit_rpm=args.rate_limit_rpm,
        )
    except Exception as exc:  # noqa: BLE001
        print(f"quack-docs-agent: {exc}", file=sys.stderr)
        return 2

    actual_host, actual_port = server.server_address[:2]
    display_host = f"[{actual_host}]" if ":" in str(actual_host) else str(actual_host)
    if args.print_url:
        print(f"http://{display_host}:{actual_port}", flush=True)

    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()
    return 0


if __name__ == "__main__":
    sys.exit(main())
