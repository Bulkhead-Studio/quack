// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Emits compile-time gathering cap configuration for `crates/quack`.
//! Slint UI compilation lives in the isolated `crates/quack-ui` crate so Rust-only edits never
//! recompile the generated `companion.rs` component tree.

fn main() {
    println!("cargo:rerun-if-env-changed=QUACK_DEFAULT_MAX_GATHERING");
    let max_gathering = std::env::var("QUACK_DEFAULT_MAX_GATHERING")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(6)
        .clamp(1, 12);
    println!("cargo:rustc-env=QUACK_DEFAULT_MAX_GATHERING={max_gathering}");
}
