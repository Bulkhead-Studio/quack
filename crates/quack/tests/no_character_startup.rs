// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

use std::process::Command;

#[test]
fn boots_with_empty_catalog_and_deleted_legacy_pack() {
    for (legacy_dir, create_empty_dir, optional_ha) in [
        ("empty", true, ""),
        (
            "deleted",
            false,
            "[home_assistant]\nurl = \"http://127.0.0.1:1\"\n",
        ),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        if create_empty_dir {
            std::fs::create_dir(root.join(legacy_dir)).unwrap();
        }
        let locales = locale::repo_locales();
        let config = root.join("quack.toml");
        std::fs::write(
            &config,
            format!(
                r#"version = 1
[character]
dir = "{legacy_dir}"
language = "en"
[paths]
locales_dir = "{locales}"
state_dir = "state"
[ui]
renderer = "headless"
touch = ""
[audio]
backend = "null"
[screen]
backlight = ""
keys = false
[airplay]
enabled = false
[wake_word]
stop_model = "off"
[quack]
enabled = true
characters_dir = "empty-catalog"
{optional_ha}
"#,
                locales = locales.display()
            ),
        )
        .unwrap();

        let run = |args: &[&str]| {
            let output = Command::new(env!("CARGO_BIN_EXE_quack"))
                .args(["--config", config.to_str().unwrap()])
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{legacy_dir}: {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };

        run(&["check-config"]);
        let screenshot = root.join("home.png");
        run(&[
            "--exit-after",
            "1",
            "--screenshot",
            screenshot.to_str().unwrap(),
        ]);
        assert!(screenshot.is_file(), "{legacy_dir}: no boot screenshot");
    }
}
