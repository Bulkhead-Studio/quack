// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Compiles the companion screen (`crates/spike-ui/ui/companion.slint`; its font imports
//! resolve to `crates/spike-ui/fixtures/fonts`, its icons to `crates/spike-ui/ui/design/icons`)
//! into an isolated leaf crate so Rust-only edits in `quack`, `quack-agent`, `audio`, or
//! `wakeword` never recompile the ~234k-line generated Slint Rust output.

use std::path::PathBuf;

use slint_build::{CompilerConfiguration, EmbedResourcesKind, compile_with_output_path};

fn main() {
    let manifest = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let ui = manifest.join("../spike-ui/ui/companion.slint");
    // WHY: `qa.ui_tree`, `qa.audit_layout`, `tools/quack-e2e.py`, and `tools/quack_feature_controls.py`
    // inspect Slint `ElementHandle::id()` and `ElementHandle::type_name()`, which Slint only emits when
    // `with_debug_info(true)` is enabled. Production non-`qa` builds leave this `false`.
    let qa_debug = std::env::var_os("CARGO_FEATURE_QA").is_some()
        || std::env::var_os("SLINT_EMIT_DEBUG_INFO").is_some();
    let config = CompilerConfiguration::new()
        .embed_resources(EmbedResourcesKind::EmbedFiles)
        .with_debug_info(qa_debug);
    println!("cargo:rerun-if-env-changed=CARGO_FEATURE_QA");
    println!("cargo:rerun-if-env-changed=SLINT_EMIT_DEBUG_INFO");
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
