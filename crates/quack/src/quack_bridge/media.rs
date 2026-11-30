// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Sound library, character/sound thumbnail decoding, music/lyrics, cameras, and YouTube projection.

use super::*;

#[derive(Clone, PartialEq, Eq)]
pub(super) enum MusicArtwork {
    AirPlay(PathBuf, Option<Instant>),
    Url { provider: String, url: String },
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct LyricsTrack {
    pub(super) owner: String,
    pub(super) title: String,
    pub(super) artist: String,
    pub(super) album: String,
}

struct MusicSnapshot {
    view: MusicView,
    paused: bool,
    target: String,
    artwork: Option<MusicArtwork>,
    lyrics_track: Option<LyricsTrack>,
    position: Option<u64>,
}

impl QuackApplianceController {
    pub(crate) fn set_airplay_music(&self, music: Option<crate::airplay::NowPlaying>) {
        *self.airplay_music.lock().unwrap() = music;
        self.mark_ui_dirty();
    }

    pub(crate) fn stop_local_music(&self) {
        self.runtime.ctx.music.stop_local();
        *self.active_lyrics.lock().unwrap() = None;
        self.mark_ui_dirty();
    }

    pub(crate) fn touch_music_provider(
        &self,
        provider_id: String,
        action: quack_agent::music::MusicTransportAction,
    ) {
        let music = Arc::clone(&self.runtime.ctx.music);
        let dirty = self.ui_dirty.clone();
        if action == quack_agent::music::MusicTransportAction::Stop {
            *self.active_lyrics.lock().unwrap() = None;
        }
        self.tokio_rt.spawn(async move {
            if let Err(err) = music.control_now_playing(&provider_id, action).await {
                log::debug!("music transport: {err}");
            }
            if action == quack_agent::music::MusicTransportAction::Stop {
                music.stop_local();
            }
            dirty.mark();
        });
    }

    pub(super) fn project_sound_library(
        screen: &impl Screen,
        packs: Vec<SoundPackEntry>,
        sound_thumbs: &HashMap<String, Image>,
        locale: &LocaleConfig,
    ) {
        let sound_tiles: Vec<SoundPackTileView> = packs
            .into_iter()
            .map(|p| {
                let thumb = sound_thumbs.get(&p.id).cloned().unwrap_or_default();
                let title = p.title_for_lang(&locale.ui_language);
                let subtitle = quack_agent::state::multilingual_subtitle(
                    &p.titles,
                    &title,
                    &locale.spoken_languages,
                    p.qualifier.as_deref().unwrap_or(""),
                );
                SoundPackTileView {
                    id: p.id,
                    title,
                    subtitle,
                    thumb,
                    pinned: p.pinned,
                    generated: p.generated,
                    generating: false,
                    stage: String::new(),
                    progress: 1.0,
                    just_settled: false,
                }
            })
            .collect();
        screen.set_sounds_library_packs(&sound_tiles);
    }
}

impl QuackUiDriver {
    pub(super) fn load_library_assets(&mut self, page: &str) {
        let characters = page == "character-library";
        let catalog = Arc::clone(&self.controller.runtime().ctx.characters);
        let root = self.controller.characters_dir().to_owned();
        let packs_dir = self.controller.packs_dir().to_owned();
        let sounds = Arc::clone(&self.controller.runtime().ctx.sounds);
        let presence_cfg = self.controller.presence_config.clone();
        let ui_dirty = self.controller.ui_dirty.clone();
        let cached: std::collections::HashSet<_> = if characters {
            self.char_thumbs.keys().cloned().collect()
        } else {
            self.sound_thumbs.keys().cloned().collect()
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.asset_rx = Some(rx);
        self.controller.tokio_handle().spawn_blocking(move || {
            let (character_packs, thumbnails) = if characters {
                catalog.refresh();
                let packs = discover_character_packs(&root);
                let images = decode_character_thumbnails(&packs, &cached, &presence_cfg);
                (Some(packs), images)
            } else {
                let images =
                    decode_sound_thumbnails(sounds.list_packs(), &packs_dir, &cached);
                (None, images)
            };
            let _ = tx.send(LibraryAssets {
                characters,
                character_packs,
                thumbnails,
            });
            ui_dirty.mark();
        });
    }

    pub(super) fn maybe_start_thumb_prewarm(&mut self, night: bool, phase: crate::core::Phase) {
        const PREWARM_DELAY: Duration = Duration::from_millis(1500);
        if self.thumb_prewarm_started
            || night
            || phase.in_conversation()
            || self.asset_rx.is_some()
            || self.boot_at.elapsed() < PREWARM_DELAY
        {
            return;
        }
        let need_chars = self.char_thumbs.is_empty();
        let need_sounds = self.sound_thumbs.is_empty();
        self.thumb_prewarm_started = true;
        if !need_chars && !need_sounds {
            return;
        }
        let char_packs = if need_chars {
            self.controller.discovered_character_packs()
        } else {
            Vec::new()
        };
        let cached_chars: std::collections::HashSet<_> =
            self.char_thumbs.keys().cloned().collect();
        let cached_sounds: std::collections::HashSet<_> =
            self.sound_thumbs.keys().cloned().collect();
        let packs_dir = self.controller.packs_dir().to_owned();
        let sounds = Arc::clone(&self.controller.runtime().ctx.sounds);
        let presence_cfg = self.controller.presence_config.clone();
        let ui_dirty = self.controller.ui_dirty.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.thumb_prewarm_rx = Some(rx);
        self.controller.tokio_handle().spawn_blocking(move || {
            let char_thumbnails = if need_chars && !char_packs.is_empty() {
                decode_character_thumbnails(&char_packs, &cached_chars, &presence_cfg)
            } else {
                Vec::new()
            };
            let sound_revision = sounds.packs_revision();
            let sound_thumbnails = if need_sounds {
                decode_sound_thumbnails(sounds.list_packs(), &packs_dir, &cached_sounds)
            } else {
                Vec::new()
            };
            let _ = tx.send(ThumbPrewarmResult {
                char_thumbnails,
                sound_thumbnails,
                sound_revision,
            });
            ui_dirty.mark();
        });
    }

    pub(super) fn project_sound_library_if_changed(&mut self, screen: &impl Screen) {
        let ctx = &self.controller.runtime.ctx;
        // Read the revision before cloning rows so a concurrent catalog update
        // invalidates this projection at the next visible tick.
        let revision = ctx.sounds.packs_revision();
        let projection = (revision, ctx.locale());
        if self.sound_library_projection.as_ref() != Some(&projection) {
            let packs = ctx.sounds.list_packs();
            self.sound_thumbs
                .retain(|id, _| packs.binary_search_by(|pack| pack.id.cmp(id)).is_ok());
            QuackApplianceController::project_sound_library(
                screen,
                packs,
                &self.sound_thumbs,
                &projection.1,
            );
            self.sound_library_projection = Some(projection);
        }
        if self.sound_assets_revision != Some(revision) && self.asset_rx.is_none() {
            self.load_library_assets("sounds-library");
            self.sound_assets_revision = Some(revision);
        }
    }

    pub(super) fn project_music(&mut self, screen: &impl Screen) {
        use quack_agent::music::MusicProviderKind;
        let airplay = self.controller.airplay_music.lock().unwrap().clone();
        let provider = self.controller.runtime.ctx.music.now_playing();
        let state = if let Some(airplay) =
            airplay.filter(|session| session.is_audio_session() && !screen.get_mirror_active())
        {
            let position = airplay.position_ms();
            let artwork = airplay
                .cover
                .map(|path| MusicArtwork::AirPlay(path, airplay.cover_at));
            let lyrics_track =
                if position.is_some() && !airplay.title.is_empty() && !airplay.artist.is_empty() {
                    Some(LyricsTrack {
                        owner: format!("airplay:{}", airplay.source),
                        title: airplay.title.clone(),
                        artist: airplay.artist.clone(),
                        album: airplay.album.clone(),
                    })
                } else {
                    None
                };
            Some(MusicSnapshot {
                view: MusicView {
                    title: if airplay.title.is_empty() {
                        "Now Playing".into()
                    } else {
                        airplay.title
                    },
                    artist: airplay.artist,
                    album: airplay.album,
                    source: if airplay.source.is_empty() {
                        "AirPlay".into()
                    } else {
                        format!("AirPlay · {}", airplay.source)
                    },
                },
                paused: !airplay.playing,
                target: "airplay".into(),
                artwork,
                lyrics_track,
                position,
            })
        } else if (provider.playing || provider.paused)
            && !provider.title.is_empty()
            && matches!(
                provider.provider_kind,
                Some(MusicProviderKind::Spotify | MusicProviderKind::HttpPlugin)
            )
        {
            let source = match provider
                .active_account_name
                .as_deref()
                .filter(|name| !name.is_empty())
            {
                Some(account) => format!("{} · {account}", provider.source_label),
                None => provider.source_label,
            };
            let album = provider.album.unwrap_or_default();
            let provider_id = provider.active_provider_id.unwrap_or_default();
            let target = if provider.provider_kind == Some(MusicProviderKind::HttpPlugin) {
                format!("provider:{provider_id}")
            } else {
                String::new()
            };
            let lyrics_track = Some(LyricsTrack {
                owner: format!("provider:{provider_id}"),
                title: provider.title.clone(),
                artist: provider.artist.clone(),
                album: album.clone(),
            });
            Some(MusicSnapshot {
                view: MusicView {
                    title: provider.title,
                    artist: provider.artist,
                    album,
                    source,
                },
                paused: provider.paused,
                target,
                artwork: provider.cover_url.map(|url| MusicArtwork::Url {
                    provider: provider_id,
                    url,
                }),
                lyrics_track,
                position: Some(provider.position_ms),
            })
        } else {
            None
        };
        let Some(MusicSnapshot {
            view,
            paused,
            target,
            artwork,
            lyrics_track,
            position,
        }) = state
        else {
            if self.quack_music_active {
                self.quack_music_active = false;
                self.last_music_key = None;
                self.last_music_artwork = None;
                self.music_cover = None;
                self.music_cover_rx = None;
                self.music_cover_dirty = false;
                self.last_lyrics_track = None;
                self.music_lyrics_rx = None;
                *self.controller.active_lyrics.lock().unwrap() = None;
                screen.set_music(None);
                screen.set_music_cover(None, false);
                screen.set_music_control_target("");
                screen.set_music_lyrics_open(false);
                screen.set_music_lyrics("", "", "", "");
            }
            return;
        };
        self.quack_music_active = true;
        if self.last_lyrics_track != lyrics_track {
            self.music_lyrics_rx = None;
            *self.controller.active_lyrics.lock().unwrap() = None;
            self.last_lyrics_track = lyrics_track;
            if let Some(LyricsTrack { title, artist, .. }) = self.last_lyrics_track.clone() {
                let (tx, rx) = tokio::sync::oneshot::channel();
                self.music_lyrics_rx = Some(rx);
                let dirty = self.controller.ui_dirty.clone();
                self.controller.tokio_rt.spawn(async move {
                    let lyrics = quack_agent::lyrics::fetch_synced_lyrics(None, &artist, &title)
                        .await
                        .ok()
                        .flatten();
                    if tx.send(lyrics).is_ok() {
                        dirty.mark();
                    }
                });
            }
        }
        if let Some(position_ms) = position {
            let mut current = self.controller.active_lyrics.lock().unwrap();
            if let Some(rx) = &mut self.music_lyrics_rx
                && let Ok(lyrics) = rx.try_recv()
            {
                self.music_lyrics_rx = None;
                *current = lyrics.map(|lyrics| ActiveLyricsState {
                    lyrics,
                    position_ms,
                });
            }
            if let Some(lyrics) = current.as_mut() {
                lyrics.position_ms = position_ms;
            }
        }

        if self.last_music_artwork != artwork {
            self.last_music_artwork = artwork.clone();
            self.music_cover = None;
            self.music_cover_rx = None;
            self.music_cover_dirty = true;
            if let Some(artwork) = artwork {
                let (tx, rx) = tokio::sync::oneshot::channel();
                self.music_cover_rx = Some(rx);
                let dirty = self.controller.ui_dirty.clone();
                self.controller.tokio_rt.spawn(async move {
                    let decoded = match artwork {
                        MusicArtwork::AirPlay(path, _) => tokio::task::spawn_blocking(move || {
                            decode_pack_image(&path, (320, 320))
                        }).await.ok().flatten(),
                        MusicArtwork::Url { url, .. } => {
                            match quack_agent::music::fetch_cover_art_bytes(&url).await {
                                Some(raw) => tokio::task::spawn_blocking(move || {
                                    decode_image_bytes(&raw, Some((320, 320)))
                                }).await.ok().flatten(),
                                None => None,
                            }
                        }
                    };
                    if tx.send(decoded).is_ok() {
                        dirty.mark();
                    }
                });
            }
        }

        let key = (view, paused, target);
        if self.last_music_key.as_ref() != Some(&key) || self.music_cover_dirty {
            self.music_cover_dirty = false;
            screen.set_music_layout(2);
            screen.set_music(Some(&key.0));
            screen.set_music_cover(self.music_cover.clone(), paused);
            screen.set_music_control_target(&key.2);
            self.last_music_key = Some(key);
        }
    }

    pub(super) fn project_cameras(&mut self, screen: &impl Screen, phase: crate::core::Phase) {
        let ctx = &self.controller.runtime.ctx;
        let mut state = ctx.cameras.lock().unwrap();
        screen.set_cameras_available(state.has_cameras());
        if self.camera_wall_open && screen.get_page() != "cameras" && state.is_open() {
            state.close();
        }
        let open = state.is_open();
        if open != self.camera_wall_open {
            self.camera_wall_open = open;
            if open {
                #[cfg(target_os = "linux")]
                screen.set_camera_wall(&crate::cameras::CameraWallView {
                    tiles: Vec::new(),
                    choices: Vec::new(),
                    presets: state.presets().to_vec(),
                    layout: state.layout().slots(),
                    constant_monitor: state.constant_monitor(),
                });
                screen.set_page("cameras");
            } else if screen.get_page() == "cameras" {
                screen.set_page("apps");
            }
        }
        #[cfg(target_os = "linux")]
        {
            if !open {
                self.camera_wall = None;
                return;
            }
            let local_allowed = self.controller.camera.as_ref().is_some_and(|camera| camera.snapshot().capture_allowed());
            let agg = ctx.camera_aggregator.read().unwrap().clone();
            let feed = self.camera_wall.get_or_insert_with(|| crate::cameras::CameraWallFeed::start(
                self.player.clone(), self.controller.tokio_handle(), agg,
            ));
            feed.sync(&state, local_allowed, phase);
            for (id, retry) in self.controller.camera_touch.lock().unwrap().drain() {
                feed.touch(id, retry);
            }
            if let Some(mut view) = feed.take_view() {
                for tile in &mut view.tiles {
                    if !local_allowed && state.cameras().any(|cam| {
                        cam.id == tile.id && cam.source == quack_agent::cameras::CameraSourceKind::LocalDevice
                    }) {
                        tile.frame = None;
                        tile.status = quack_agent::cameras::CameraStatus::ShutterClosed;
                    }
                    state.set_status(&tile.id, tile.status);
                }
                screen.set_camera_wall(&view);
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = phase;
    }

    pub(super) fn project_youtube(&mut self, screen: &impl Screen) {
        let youtube = &self.controller.runtime.ctx.youtube;
        let revision = youtube.stop_revision();
        if revision != self.last_youtube_stop_revision {
            self.last_youtube_stop_revision = revision;
            self.controller.stop_youtube_receiver();
        }
        let helper_online = youtube.viewer_backend() == YouTubeViewerBackend::WpeTv
            && crate::ui::webview::youtube_available();
        let dial = self.controller.dial.lock().unwrap();
        if let Some(server) = dial.as_ref().filter(|_| !helper_online) {
            server.mark_youtube_stopped();
        }
        screen.set_youtube_receiver_available(helper_online, dial.is_some() && helper_online);
        screen.set_youtube_receiver_active(crate::ui::webview::youtube_active());
    }

    pub(super) fn prepare_sound(&mut self) {
        let active = self
            .controller
            .runtime()
            .ctx
            .sounds
            .active()
            .filter(|sound| sound.playing);
        let presentation_id = active.as_ref().map(|sound| sound.presentation_id);
        if presentation_id == self.last_sound_presentation_id {
            return;
        }
        self.last_sound_presentation_id = presentation_id;
        if let Some(prev) = self.active_sound_source.take() {
            self.player.stop(prev);
        }
        self.pending_sound = None;
        self.sound_clip_rx = None;
        self.sound_quiet_at = None;

        let Some(active) = active else {
            self.sound_image = None;
            self.sound_image_pending_path = None;
            self.sound_image_rx = None;
            return;
        };
        let (clip_tx, clip_rx) = tokio::sync::oneshot::channel();
        self.sound_clip_rx = Some(clip_rx);
        let already_decoded = self
            .sound_image
            .as_ref()
            .is_some_and(|(path, img)| path == &active.visual_path && img.size().width > 0);
        let already_pending = self
            .sound_image_pending_path
            .as_deref()
            .is_some_and(|p| p == active.visual_path);
        if !already_decoded && !already_pending {
            let (tx, rx) = tokio::sync::oneshot::channel();
            self.sound_image_rx = Some(rx);
            self.sound_image_pending_path = Some(active.visual_path.clone());
            let path = active.visual_path.clone();
            self.controller.tokio_handle().spawn_blocking(move || {
                let _ = tx.send(decode_pack_image(Path::new(&path), SOUND_ARTWORK_BOUNDS));
            });
        }
        self.controller.tokio_handle().spawn_blocking(move || {
            let clip = Clip::from_file(Path::new(&active.audio_path))
                .map_err(|err| log::warn!("Sound Pack audio could not be loaded: {err}"))
                .ok();
            let _ = clip_tx.send(clip);
        });
    }

    pub(super) fn play_sound_when_quiet(&mut self) {
        // A newer Stop or presentation can arrive between projected frames.
        let active = self
            .controller
            .runtime()
            .ctx
            .sounds
            .active()
            .filter(|sound| sound.playing)
            .map(|sound| sound.presentation_id);
        if active != self.last_sound_presentation_id {
            return;
        }
        let boundary = self.controller.voice_sound_boundary.load(Ordering::Acquire);
        let voice_sound = boundary != 0 && Some(boundary) == active;
        if self.controller.is_voice_speaking() && !voice_sound {
            self.sound_quiet_at = None;
            if !self.active_sound_in_voice && let Some(source) = self.active_sound_source.take() {
                self.player.stop(source);
            }
            if boundary != 0 && self.controller.voice_sound_boundary.compare_exchange(
                boundary, 0, Ordering::AcqRel, Ordering::Acquire,
            ).is_ok() {
                let _ = self.core_tx.send(CoreEvent::QuackVoiceResumeListening);
            }
            return;
        }
        if self.sound_image_rx.is_some() || self.sound_clip_rx.is_some() {
            return;
        }
        if self.pending_sound.is_none() {
            if boundary != 0 && self.controller.voice_sound_boundary.compare_exchange(
                boundary, 0, Ordering::AcqRel, Ordering::Acquire,
            ).is_ok() {
                let _ = self.core_tx.send(CoreEvent::QuackVoiceResumeListening);
            }
            return;
        }
        let quiet_at = self.sound_quiet_at.get_or_insert_with(Instant::now);
        if quiet_at.elapsed() >= Duration::from_millis(150)
            && let Some(clip) = self.pending_sound.take()
        {
            if voice_sound && self.controller.voice_sound_boundary.compare_exchange(
                boundary, 0, Ordering::AcqRel, Ordering::Acquire,
            ).is_err() {
                return;
            }
            let source = self.player.play(&clip);
            self.active_sound_source = Some(source);
            self.active_sound_in_voice = voice_sound;
            let _ = self.core_tx.send(CoreEvent::QuackSoundStarted(source));
        }
    }
}

pub(super) struct LibraryAssets {
    pub(super) characters: bool,
    pub(super) character_packs: Option<Vec<crate::ui::character_switch::CharacterPackMeta>>,
    pub(super) thumbnails: Vec<(String, DecodedRgba)>,
}

pub(super) struct ThumbPrewarmResult {
    pub(super) char_thumbnails: Vec<(String, DecodedRgba)>,
    pub(super) sound_thumbnails: Vec<(String, DecodedRgba)>,
    pub(super) sound_revision: u64,
}

pub(super) fn decode_character_thumbnails(
    packs: &[CharacterPackMeta],
    cached: &std::collections::HashSet<String>,
    presence_cfg: &PresenceConfig,
) -> Vec<(String, DecodedRgba)> {
    packs
        .iter()
        .filter(|pack| !cached.contains(&pack.id))
        .filter_map(|pack| {
            let scale = presence_cfg.role_for_kit(&pack.id).card_portrait_scale();
            crate::ui::character_switch::decode_portrait_thumbnail_scaled(pack, 220, 260, scale)
                .ok()
                .map(|image| (pack.id.clone(), image))
        })
        .collect()
}

pub(super) fn decode_sound_thumbnails(
    packs: Vec<SoundPackEntry>,
    packs_dir: &Path,
    cached: &std::collections::HashSet<String>,
) -> Vec<(String, DecodedRgba)> {
    packs
        .into_iter()
        .filter(|pack| !cached.contains(&pack.id))
        .filter_map(|pack| {
            let dir = packs_dir.join(&pack.id);
            let image = [
                dir.join("thumb.webp"),
                dir.join("thumb.png"),
                dir.join("thumb.jpg"),
                PathBuf::from(pack.visual_path),
            ]
            .iter()
            .find_map(|path| decode_pack_image(path, (300, 188)))?;
            Some((pack.id, image))
        })
        .collect()
}

pub(super) fn is_sound_library_page(page: &str) -> bool {
    matches!(page, "sounds-library" | "quack-sounds")
}

pub(super) fn discover_local_sound_packs(packs_dir: &Path, runtime: &QuackRuntime) {
    if let Err(err) = runtime
        .ctx
        .pack_index
        .sync_disk_packs(packs_dir, &runtime.ctx.sounds)
    {
        log::warn!("quack: sync_disk_packs {}: {err}", packs_dir.display());
    }
}

pub(super) fn fmt_mmss(secs: u64) -> String {
    let mins = secs / 60;
    let rem = secs % 60;
    format!("{mins:02}:{rem:02}")
}

pub(super) fn parse_hex_rgb(hex: &str) -> Option<(u8, u8, u8)> {
    let clean = hex.trim().trim_start_matches('#');
    if clean.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&clean[0..2], 16).ok()?;
    let g = u8::from_str_radix(&clean[2..4], 16).ok()?;
    let b = u8::from_str_radix(&clean[4..6], 16).ok()?;
    Some((r, g, b))
}

// The two supported stances share a 1280px physical edge. Keep enough artwork
// for it without retaining the source-sized RGBA in Slint and the GPU.
pub(super) const SOUND_ARTWORK_BOUNDS: (u32, u32) = (1280, 1280);
pub(super) const MAX_DECODE_IMAGE_DIM: u32 = 12_000;
pub(super) const MAX_DECODE_IMAGE_PIXELS: u64 = 64_000_000;
pub(super) const MAX_PACK_IMAGE_FILE_BYTES: u64 = 32 * 1024 * 1024;

pub(super) fn image_dimensions_allowed(width: u32, height: u32) -> bool {
    width > 0
        && height > 0
        && width <= MAX_DECODE_IMAGE_DIM
        && height <= MAX_DECODE_IMAGE_DIM
        && u64::from(width) * u64::from(height) <= MAX_DECODE_IMAGE_PIXELS
}

pub(super) fn decode_pack_image(path: &Path, (width, height): (u32, u32)) -> Option<DecodedRgba> {
    use std::io::Read as _;

    let file = std::fs::File::open(path).ok()?;
    let capacity = match file.metadata() {
        Ok(meta) => {
            if meta.len() > MAX_PACK_IMAGE_FILE_BYTES {
                log::warn!(
                    "rejecting oversized pack image {} ({} bytes > {} bytes)",
                    path.display(),
                    meta.len(),
                    MAX_PACK_IMAGE_FILE_BYTES
                );
                return None;
            }
            meta.len() as usize
        }
        Err(_) => 0,
    };
    let mut bytes = Vec::with_capacity(capacity);
    file.take(MAX_PACK_IMAGE_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_PACK_IMAGE_FILE_BYTES {
        log::warn!(
            "rejecting oversized pack image {} (> {} bytes)",
            path.display(),
            MAX_PACK_IMAGE_FILE_BYTES
        );
        return None;
    }
    let mut reader = image::ImageReader::new(std::io::Cursor::new(&bytes))
        .with_guessed_format()
        .ok()?;
    if reader.format().is_none()
        && let Ok(fmt) = image::ImageFormat::from_path(path)
    {
        reader.set_format(fmt);
    }
    let format = reader.format()?;
    let (img_w, img_h) = reader.into_dimensions().ok()?;
    if !image_dimensions_allowed(img_w, img_h) {
        log::warn!(
            "rejecting oversized or empty pack image {} ({img_w}x{img_h})",
            path.display()
        );
        return None;
    }
    let mut decoder = image::ImageReader::new(std::io::Cursor::new(&bytes));
    decoder.set_format(format);
    let image = decoder.decode().ok()?;
    let rgba = if image.width() > width || image.height() > height {
        image.thumbnail(width, height).into_rgba8()
    } else {
        image.into_rgba8()
    };
    let (width, height) = rgba.dimensions();
    Some(DecodedRgba {
        width,
        height,
        pixels: rgba.into_raw(),
    })
}

pub(super) fn decode_image_bytes(bytes: &[u8], bounds: Option<(u32, u32)>) -> Option<DecodedRgba> {
    let (img_w, img_h) = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?
        .into_dimensions()
        .ok()?;
    if !image_dimensions_allowed(img_w, img_h) {
        log::warn!("rejecting oversized or empty image bytes ({img_w}x{img_h})");
        return None;
    }
    let image = image::load_from_memory(bytes).ok()?;
    let rgba = match bounds {
        Some((width, height)) => image.thumbnail(width, height).to_rgba8(),
        None => image.into_rgba8(),
    };
    let (width, height) = rgba.dimensions();
    Some(DecodedRgba {
        width,
        height,
        pixels: rgba.into_raw(),
    })
}
