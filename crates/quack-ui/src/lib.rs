// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Generated Slint UI module (`crates/spike-ui/ui/companion.slint`), isolated in its own
//! workspace crate so non-UI edits reuse the compiled `.rlib` without re-running `rustc`/LLVM
//! over the generated component tree.

#![allow(clippy::all)]
include!(concat!(env!("OUT_DIR"), "/companion.rs"));
