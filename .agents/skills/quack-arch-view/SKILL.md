---
name: quack-arch-view
description: >-
  Generate zero-drift architecture maps, crate dependency SVGs, Mermaid graphs,
  llms.txt, skills.json, and grounded Docs Agent / read-only MCP bundles
  directly from Project Quack git truth.
---

# Live Architecture Diagrams & Knowledge Projections

Use this skill whenever a human or agent needs an up-to-date architecture chart, crate map, tool inventory, `/llms.txt`, or a grounded read-only Docs MCP / Q&A endpoint. **Never hand-maintain static architecture diagrams or prose websites in Git.**

## 1. Compile Zero-Drift Projections From Git Truth

```sh
# Compiles llms.txt, llms-full.txt, knowledge.json, architecture.mmd,
# crates.svg, and skills.json into out/knowledge/
./tools/build-knowledge.py --out out/knowledge
```

What `tools/build-knowledge.py` extracts live from source:
- **Workspace crate graph:** Parsed directly from `Cargo.toml` and `crates/*/Cargo.toml` → emits `architecture.mmd` and `crates.svg`.
- **VoiceFacade & Canonical Tools:** Extracted with exact file + line numbers from `crates/quack-agent/src/voice_facade.rs` and `crates/quack-agent/src/tools.rs`.
- **Boards & OS Migrations:** Extracted from `os/boards/*/board.env` and `os/migrations/*.sh`.
- **Brand Tokens & Mark:** Pulled directly from `brand/tokens.json` and `brand/quack-mark.svg`.
- **Constitutional Docs & Skills:** Indexed with exact line ranges and pinned `git rev-parse HEAD` SHA.

## 2. Launch the Grounded Docs Agent / Read-Only Docs MCP

```sh
# Run as a stdio MCP server for Claude Code / Cursor / Codex / Antigravity
./tools/quack-docs-agent.py --bundle out/knowledge --mcp-stdio

# Or expose loopback JSON/MCP API (POST /api/ask, POST /mcp, GET /llms.txt, /crates.svg)
./tools/quack-docs-agent.py --bundle out/knowledge --bind 127.0.0.1 --port 8787
```

- **Zero-key grounded mode:** Works completely offline using BM25 + section retrieval with mandatory `path:L1-L2` citations pinned to commit SHA.
- **Optional LLM synthesis:** Set `GEMINI_API_KEY`, `OPENAI_API_KEY`, or `ANTHROPIC_API_KEY` (via env only) for conversational synthesis strictly grounded on retrieved chunks and citations.
- **Read-only MCP tools exposed:** `quack_docs_overview`, `quack_docs_search`, `quack_docs_read`, `quack_docs_skill`, `quack_docs_architecture`.

## 3. Render Custom On-Demand Subsystem Diagrams

When a user asks for a deep dive into a specific subsystem (e.g., `VoiceInbox`, `CameraAggregator`, `BoardProfile`, `QuackPolicyPlugin`):
1. Read the live Rust files directly (`crates/quack-agent/src/*.rs`, `crates/home-companion/src/*.rs`) plus `out/knowledge/knowledge.json`.
2. Render a fresh Mermaid or self-contained HTML/SVG chart directly in the conversation (or inspect `out/knowledge/crates.svg`).
3. Do **not** commit generated subsystem prose or static diagrams back into a `docs/` directory (blocked by `./tools/check-docs.sh`).

## 4. Verify the Knowledge Stack

```sh
./tools/test-knowledge-stack.py
./tools/quack-eval.py --scope hygiene --json
```
