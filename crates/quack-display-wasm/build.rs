// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Compiles Project Quack's canonical `crates/spike-ui/ui/companion.slint` (`CompanionWindow`)
//! for `wasm32-unknown-unknown` with embedded fonts, icons, and fixture artwork so Cast displays
//! and LAN browsers render the identical ThinkSmart View UI with zero `.slint` duplication.

use std::path::PathBuf;

use slint_build::{CompilerConfiguration, EmbedResourcesKind, compile_with_output_path};

fn main() {
    let manifest = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let ui = manifest.join("../spike-ui/ui/companion.slint");
    let config = CompilerConfiguration::new()
        .embed_resources(EmbedResourcesKind::EmbedFiles)
        .with_debug_info(false);
    let deps = compile_with_output_path(&ui, out.join("companion.rs"), config)
        .unwrap_or_else(|e| panic!("compiling {}: {e:?}", ui.display()));
    for d in deps {
        println!("cargo:rerun-if-changed={}", d.display());
    }
    println!("cargo:rerun-if-changed={}", ui.display());
    println!(
        "cargo:rerun-if-changed={}",
        manifest.join("../spike-ui/fixtures/fonts").display()
    );
}
