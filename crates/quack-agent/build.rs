// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Compile-time provenance helper emitting `QUACK_GIT_SHA` for zero-PII telemetry tagging.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Command;

fn sanitize_sha(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return None;
    }
    if trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        Some(trimmed.to_string())
    } else {
        None
    }
}

fn main() {
    println!("cargo:rerun-if-changed=../../.git/HEAD");
    println!("cargo:rerun-if-env-changed=QUACK_GIT_SHA");

    let manifest_dir = PathBuf::from(
        std::env::var_os("CARGO_MANIFEST_DIR").unwrap_or_else(|| OsString::from(".")),
    );
    let repo_root = manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .map(PathBuf::from)
        .unwrap_or_else(|| manifest_dir.join("../.."));

    // When `../../.git/HEAD` is a symbolic ref, also watch the pointed ref file so same-branch
    // commits refresh `QUACK_GIT_SHA`.
    let head_path = repo_root.join(".git/HEAD");
    if let Ok(head_contents) = std::fs::read_to_string(&head_path)
        && let Some(ref_rel) = head_contents.trim().strip_prefix("ref:")
    {
        let ref_rel = ref_rel.trim();
        let ref_path = repo_root.join(".git").join(ref_rel);
        if ref_path.is_file() {
            println!("cargo:rerun-if-changed=../../.git/{ref_rel}");
        }
        let packed_refs = repo_root.join(".git/packed-refs");
        if packed_refs.is_file() {
            println!("cargo:rerun-if-changed=../../.git/packed-refs");
        }
    }

    let safe_path = std::env::var_os("PATH")
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| OsString::from("/usr/local/bin:/usr/bin:/bin"));

    // Precedence: `QUACK_GIT_SHA` (tools/quack-cargo.sh passes the host commit: a worktree's `.git`
    // file does not resolve inside the build container), then a `.git-sha` stamp, then git.
    let sha_file = repo_root.join(".git-sha");
    if sha_file.is_file() {
        println!("cargo:rerun-if-changed=../../.git-sha");
    }
    let git_sha = std::env::var("QUACK_GIT_SHA")
        .ok()
        .and_then(|s| sanitize_sha(&s))
        .or_else(|| {
            std::fs::read_to_string(&sha_file)
                .ok()
                .and_then(|s| sanitize_sha(&s))
        })
        .or_else(|| {
            Command::new("git")
                .env_clear()
                .env("PATH", safe_path)
                .current_dir(&repo_root)
                .args(["-c", "safe.directory=*", "rev-parse", "--short=12", "HEAD"])
                .output()
                .ok()
                .filter(|out| out.status.success())
                .and_then(|out| String::from_utf8(out.stdout).ok())
                .and_then(|s| sanitize_sha(&s))
        })
        .unwrap_or_else(|| "unknown".to_string());

    println!("cargo:rustc-env=QUACK_GIT_SHA={git_sha}");
}
