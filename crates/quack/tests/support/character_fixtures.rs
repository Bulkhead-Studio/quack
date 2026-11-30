// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

use std::fs;
use std::path::Path;

use image::{Rgba, RgbaImage};

pub fn install(root: &Path, reference: &Path) {
    let alfred = root.join("alfred");
    fs::create_dir_all(root).unwrap();
    if !alfred.exists() {
        std::os::unix::fs::symlink(reference.join("alfred"), &alfred).unwrap();
    }
    for (id, name, role, color) in [
        ("alex", "Alex", "adult", [0x6b, 0x8e, 0x7b]),
        ("sam", "Sam", "adult", [0x8b, 0x7a, 0xa8]),
        ("kid", "Kid", "child", [0xe0, 0xc1, 0x58]),
        ("pup", "Pup", "pet", [0xe7, 0x90, 0x6c]),
    ] {
        let dir = root.join(id);
        let poses = dir.join("poses");
        fs::create_dir_all(&poses).unwrap();
        let [r, g, b] = color;
        fs::write(
            dir.join("character.toml"),
            format!(
                r##"
format = 1
id = "{id}"
name = "{name}"
role = "{role}"
license = "CC0-1.0"
languages = ["en"]
wake_word = "Hey Quack"
crop = [0, 0, 480, 640]
mouth = [220, 182, 260, 210]

[crop_override]
offline = [20, 0, 460, 640]

[colors]
background = "#03050d"
idle = "#{r:02x}{g:02x}{b:02x}"
listening = "#28c8e6"
thinking = "#966ef0"
speaking = "#f5aa3c"
error = "#eb4646"

[phrases.en]
idle = "Hey Quack"
listening = "Listening"
thinking = "Thinking"
error = "Please try again"
offline = "Offline"
"##
            ),
        )
        .unwrap();
        if poses.join("music.png").is_file() {
            continue;
        }
        let figure = RgbaImage::from_fn(480, 640, |x, y| {
            let dx = (x as f32 - 240.0) / if role == "pet" { 146.0 } else { 108.0 };
            let dy = (y as f32 - 368.0) / 244.0;
            if dx * dx + dy * dy < 1.0 {
                Rgba([r, g, b, 255])
            } else {
                Rgba([3, 5, 13, 255])
            }
        });
        figure.save(poses.join("idle.png")).unwrap();
        for pose in [
            "sleeping",
            "listening",
            "speaking",
            "thinking",
            "muted",
            "offline",
            "error",
        ] {
            fs::copy(poses.join("idle.png"), poses.join(format!("{pose}.png"))).unwrap();
        }
        let prop = RgbaImage::from_fn(96, 256, |x, y| {
            if (28..68).contains(&x) && (8..248).contains(&y) {
                Rgba([220, 170, 98, 255])
            } else {
                Rgba([0, 0, 0, 0])
            }
        });
        for pose in ["dnd", "music"] {
            prop.save(poses.join(format!("{pose}.png"))).unwrap();
        }
    }
}
