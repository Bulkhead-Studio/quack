// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! Headless experiment. A private local socket stands in for the Sounds tool.

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use character::{Sheet, State};
use serde::Deserialize;
use slint::{Color, Image, Rgba8Pixel, SharedPixelBuffer};

use super::Screen;
use super::anim::{Clip, Playhead};
use super::screen::{PLATE_TOLERANCE, load_pose};

#[derive(Deserialize)]
struct Manifest {
    gestures: BTreeMap<String, Gesture>,
    takes: BTreeMap<String, Take>,
}

#[derive(Deserialize)]
struct Gesture {
    alfred_animation: String,
    take_id: String,
}

#[derive(Deserialize)]
struct Take {
    file: PathBuf,
}

struct Presentation {
    head: Playhead,
    started: Instant,
    source: audio::SourceId,
}

pub struct Bench {
    root: PathBuf,
    socket: UnixDatagram,
    player: audio::Player,
    showing: Option<Presentation>,
}

impl Bench {
    pub fn open(root: PathBuf, player: audio::Player) -> Result<Self, String> {
        let address = root.join("control.sock");
        let socket =
            UnixDatagram::bind(&address).map_err(|e| format!("{}: {e}", address.display()))?;
        socket.set_nonblocking(true).map_err(|e| e.to_string())?;
        Ok(Self {
            root,
            socket,
            player,
            showing: None,
        })
    }

    pub fn poll(&mut self, screen: &impl Screen) {
        let mut message = [0; 256];
        match self.socket.recv(&mut message) {
            Ok(size) => {
                let command = String::from_utf8_lossy(&message[..size]);
                let words: Vec<_> = command.split_ascii_whitespace().collect();
                let result = match words.as_slice() {
                    ["play", pack, "quack"] => self.play(screen, pack, "quack"),
                    ["close"] => {
                        self.close(screen);
                        log::info!(event = "sounds_closed"; "Sounds returned to the clock");
                        Ok(())
                    }
                    _ => Err("expected play PACKAGE quack or close".into()),
                };
                if let Err(e) = result {
                    log::warn!(event = "sounds_rejected"; "Sounds rejected: {e}");
                }
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {}
            Err(e) => log::warn!("Sounds socket: {e}"),
        }

        if let Some(showing) = &mut self.showing {
            let clip = &showing.head.clip;
            let frame = (showing.started.elapsed().as_secs_f32() * clip.anim.fps) as u32;
            if showing.head.seek(frame) {
                screen.set_sounds_gesture(frame_image(&showing.head));
            }
        }
    }

    fn play(&mut self, screen: &impl Screen, pack: &str, action: &str) -> Result<(), String> {
        if pack.is_empty()
            || !pack
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err("invalid package id".into());
        }
        let dir = self
            .root
            .join(pack)
            .canonicalize()
            .map_err(|e| e.to_string())?;
        if dir.parent() != Some(self.root.as_path()) {
            return Err("package is outside the library".into());
        }

        let character = character::load(&dir).map_err(|errors| errors.join(", "))?;
        let manifest: Manifest = serde_json::from_slice(
            &std::fs::read(within(&dir, &dir.join("sounds.json"))?).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        let gesture = manifest.gestures.get(action).ok_or("gesture unavailable")?;
        let take = manifest
            .takes
            .get(&gesture.take_id)
            .ok_or("take unavailable")?;
        let animation = character
            .animation(&gesture.alfred_animation)
            .ok_or("animation unavailable")?
            .clone();
        let (path, crop) = character.pose(State::Idle);
        let pose = load_pose(&within(&dir, path)?, crop, character.background)?;
        let [x0, y0, x1, y1] = animation.rect;
        let width = crop.width() as f32;
        let height = crop.height() as f32;
        let scale = 620.0 / width.max(height);
        let rect = [
            (620.0 - width * scale) / 2.0 + (x0 - crop.x0 as f32) * scale,
            (620.0 - height * scale) / 2.0 + (y0 - crop.y0 as f32) * scale,
            (x1 - x0) * scale,
            (y1 - y0) * scale,
        ];
        let mut sheet = Sheet::load(&within(&dir, &animation.file)?, animation.size)?;
        sheet.flatten(character.background, PLATE_TOLERANCE);
        let head = Playhead::new(Arc::new(Clip::new(animation, Arc::new(sheet))));
        let sound = audio::Clip::from_wav(&within(&dir, &dir.join(&take.file))?)
            .map_err(|e| e.to_string())?;

        self.close(screen);
        let character::Rgb(r, g, b) = character.background;
        screen.set_sounds_view(&character.name, Color::from_rgb_u8(r, g, b), pose, rect);
        screen.set_sounds_gesture(frame_image(&head));
        if let Err(error) = screen.window().take_snapshot() {
            self.close(screen);
            return Err(format!("first headless frame: {error}"));
        }
        log::info!(event = "sounds_frame_ready", package = pack; "Sounds first frame: {pack}");
        let started = Instant::now();
        let source = self.player.play(&sound);
        log::info!(event = "sounds_audio_queued", package = pack, source = source.0,
            duration_ms = sound.duration().as_millis() as u64; "Sounds queued {action} from {pack}");
        self.showing = Some(Presentation {
            head,
            started,
            source,
        });
        Ok(())
    }

    fn close(&mut self, screen: &impl Screen) {
        if let Some(showing) = self.showing.take() {
            self.player.stop(showing.source);
        }
        screen.set_sounds_view("", Color::default(), Image::default(), [0.0; 4]);
        screen.set_sounds_gesture(Image::default());
    }
}

impl Drop for Bench {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.root.join("control.sock"));
    }
}

fn within(dir: &Path, path: &Path) -> Result<PathBuf, String> {
    let path = path.canonicalize().map_err(|e| e.to_string())?;
    if !path.starts_with(dir) {
        return Err("asset is outside its package".into());
    }
    Ok(path)
}

fn frame_image(head: &Playhead) -> Image {
    Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
        &head.pixels,
        head.clip.width(),
        head.clip.height(),
    ))
}
