// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Sound library and thumbnail decoding, music/lyrics, cameras, and YouTube projection.

use super::*;

/// Leave room for 5.5 s mastered tails. Longer recordings fade at the cap.
const SOUND_PACK_HARD_MAX_DURATION: Duration = Duration::from_millis(6_000);

#[derive(Debug)]
pub(super) enum SoundPlaybackPhase {
    Idle,
    Loading {
        clip: Option<Arc<Clip>>,
        clip_rx: Option<tokio::sync::oneshot::Receiver<Option<Arc<Clip>>>>,
        image_loading: bool,
    },
    WaitingForQuiet {
        clip: Arc<Clip>,
        quiet_since: Option<Instant>,
    },
    Playing {
        source: SourceId,
        in_voice: bool,
    },
    Settled,
}

pub(super) struct SoundPresentationState {
    pub(super) presentation_id: Option<u64>,
    pub(super) phase: SoundPlaybackPhase,
    pub(super) image: Option<(String, Image)>,
    pub(super) image_rx: Option<(u64, String, tokio::sync::oneshot::Receiver<Option<DecodedRgba>>)>,
    pub(super) idle_since: Option<Instant>,
    pub(super) activity_seq: u64,
}

impl SoundPresentationState {
    pub(super) fn new() -> Self {
        Self {
            presentation_id: None,
            phase: SoundPlaybackPhase::Idle,
            image: None,
            image_rx: None,
            idle_since: None,
            activity_seq: crate::ui::screen::user_activity_seq(),
        }
    }

    pub(super) fn image_ref(&self) -> Option<(&str, &Image)> {
        self.image.as_ref().map(|(path, image)| (path.as_str(), image))
    }

    pub(super) fn active_source(&self) -> Option<SourceId> {
        match self.phase {
            SoundPlaybackPhase::Playing { source, .. } => Some(source),
            _ => None,
        }
    }

    pub(super) fn is_playing(&self, player: &Player) -> bool {
        self.active_source().is_some_and(|id| player.is_active(id))
    }

    #[cfg(test)]
    pub(super) fn has_pending_clip(&self) -> bool {
        matches!(
            self.phase,
            SoundPlaybackPhase::Loading { clip: Some(_), .. }
                | SoundPlaybackPhase::WaitingForQuiet { .. }
        )
    }

    pub(super) fn stop_active(&mut self, player: &Player) {
        if let SoundPlaybackPhase::Playing { source, .. } =
            std::mem::replace(&mut self.phase, SoundPlaybackPhase::Idle)
        {
            player.stop(source);
        }
    }

    pub(super) fn stop_audio_only(&mut self, player: &Player) {
        if let SoundPlaybackPhase::Playing { source, .. } =
            std::mem::replace(&mut self.phase, SoundPlaybackPhase::Settled)
        {
            player.stop(source);
            return;
        }
        match &mut self.phase {
            SoundPlaybackPhase::Loading {
                clip,
                clip_rx,
                image_loading,
            } => {
                *clip = None;
                *clip_rx = None;
                if !*image_loading {
                    self.phase = SoundPlaybackPhase::Settled;
                }
            }
            SoundPlaybackPhase::WaitingForQuiet { .. } => {
                self.phase = SoundPlaybackPhase::Settled;
            }
            SoundPlaybackPhase::Idle | SoundPlaybackPhase::Playing { .. } | SoundPlaybackPhase::Settled => {}
        }
    }

    pub(super) fn clear(&mut self, player: &Player) -> bool {
        self.stop_active(player);
        self.presentation_id = None;
        self.idle_since = None;
        self.image_rx = None;
        self.image.take().is_some()
    }

    pub(super) fn is_busy(&self, active_id: Option<u64>, player: &Player) -> bool {
        active_id != self.presentation_id
            || self.image_rx.is_some()
            || matches!(
                self.phase,
                SoundPlaybackPhase::Loading { .. } | SoundPlaybackPhase::WaitingForQuiet { .. }
            )
            || self.is_playing(player)
    }

    pub(super) fn poll_pending_assets(&mut self) -> bool {
        use tokio::sync::oneshot::error::TryRecvError::Empty;

        let mut image_ready = false;
        if let Some((_, _, rx)) = &mut self.image_rx
            && let result = rx.try_recv()
            && !matches!(result, Err(Empty))
        {
            let Some((rx_id, path, _)) = self.image_rx.take() else {
                unreachable!();
            };
            let matches_current = self.presentation_id == Some(rx_id);
            if matches_current {
                match result {
                    Ok(Some(decoded)) => {
                        self.image = Some((path, decoded.into_image()));
                    }
                    _ => {
                        if self.image.as_ref().is_some_and(|(cur, _)| cur != &path) {
                            self.image = None;
                        }
                    }
                }
            }
            if let SoundPlaybackPhase::Loading {
                clip,
                clip_rx,
                image_loading,
            } = &mut self.phase
            {
                *image_loading = false;
                if matches_current && clip_rx.is_none() {
                    self.phase = match clip.take() {
                        Some(c) => SoundPlaybackPhase::WaitingForQuiet {
                            clip: c,
                            quiet_since: None,
                        },
                        None => SoundPlaybackPhase::Settled,
                    };
                }
            }
            image_ready = matches_current;
        }

        let next_phase = match &mut self.phase {
            SoundPlaybackPhase::Loading {
                clip,
                clip_rx,
                image_loading,
            } => {
                if let Some(rx) = clip_rx
                    && let result = rx.try_recv()
                    && !matches!(result, Err(Empty))
                {
                    *clip_rx = None;
                    *clip = result.ok().flatten();
                }
                if clip_rx.is_none() && !*image_loading {
                    Some(match clip.take() {
                        Some(c) => SoundPlaybackPhase::WaitingForQuiet {
                            clip: c,
                            quiet_since: None,
                        },
                        None => SoundPlaybackPhase::Settled,
                    })
                } else {
                    None
                }
            }
            _ => None,
        };
        if let Some(next) = next_phase {
            self.phase = next;
        }
        image_ready
    }
}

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

fn has_displayable_plain_lyrics(lyrics: &SyncedLyrics) -> bool {
    !lyrics.synced
        && lyrics
            .plain_text
            .as_deref()
            .is_some_and(|text| !text.trim().is_empty())
}

struct MusicSnapshot {
    view: MusicView,
    paused: bool,
    target: String,
    artwork: Option<MusicArtwork>,
    lyrics_track: Option<LyricsTrack>,
    position: Option<u64>,
    duration_secs: Option<u64>,
    duration_ms: Option<u64>,
    active_account: String,
}

impl QuackApplianceController {
    pub(crate) fn is_airplay_seq_cleared(&self, seq: u64) -> bool {
        seq != 0
            && (seq <= self.airplay_cleared_seq.load(Ordering::Acquire)
                || self.runtime.ctx.music.is_external_seq_cleared(seq))
    }

    pub(crate) fn set_airplay_music(&self, music: Option<crate::airplay::NowPlaying>) {
        let next_seq = {
            let cur = self.airplay_music.lock().unwrap();
            let prev_audio = cur.as_ref().is_some_and(|s| s.is_audio_session());
            let prev_source = cur.as_ref().map(|s| s.source.as_str());
            let prev_gen = cur.as_ref().map_or(0, |s| s.session_gen);
            let next_audio = music.as_ref().is_some_and(|s| s.is_audio_session());
            let next_source = music.as_ref().map(|s| s.source.as_str());
            let next_gen = music.as_ref().map_or(0, |s| s.session_gen);
            let cur_seq = self
                .airplay_session_seq
                .load(Ordering::Acquire)
                .max(self.airplay_cleared_seq.load(Ordering::Acquire));
            if prev_audio != next_audio
                || (prev_audio
                    && next_audio
                    && (prev_source != next_source || prev_gen != next_gen))
            {
                cur_seq.wrapping_add(1).max(1)
            } else {
                cur_seq
            }
        };
        self.set_airplay_music_with_seq(music, next_seq);
    }

    pub(crate) fn set_airplay_music_with_seq(
        &self,
        music: Option<crate::airplay::NowPlaying>,
        seq: u64,
    ) {
        let is_audio = music.as_ref().is_some_and(|s| s.is_audio_session());
        let is_playing = music
            .as_ref()
            .is_some_and(|s| s.is_audio_session() && s.playing);
        // Check cleared seqs BEFORE taking `airplay_music` to respect canonical lock order
        // (`now_playing -> external_session -> airplay_music`).
        if is_audio && self.runtime.ctx.youtube_policy.should_block_external_receivers() {
            log::info!(
                event = "kids_external_receiver_blocked",
                receiver = "airplay";
                "blocked AirPlay audio session due to Kids Mode"
            );
            return;
        }
        if is_audio && self.is_airplay_seq_cleared(seq) {
            return;
        }
        let (was_audio, was_playing, prev_seq) = {
            let cur = self.airplay_music.lock().unwrap();
            let cur_seq = self.airplay_session_seq.load(Ordering::Acquire);
            if seq != 0
                && ((is_audio && seq <= self.airplay_cleared_seq.load(Ordering::Acquire))
                    || seq < cur_seq)
            {
                return;
            }
            (
                cur.as_ref().is_some_and(|s| s.is_audio_session()),
                cur.as_ref().is_some_and(|s| s.is_audio_session() && s.playing),
                cur_seq,
            )
        };
        let ext = music
            .as_ref()
            .filter(|session| session.is_audio_session())
            .map(|session| quack_agent::music::ExternalPlaybackSummary {
                provider_id: "apple_music".into(),
                provider_kind: quack_agent::music::MusicProviderKind::AppleMusic,
                source_label: if session.source.is_empty() {
                    "AirPlay".into()
                } else {
                    format!("AirPlay · {}", session.source)
                },
                title: if session.title.is_empty() {
                    "Now Playing".into()
                } else {
                    session.title.clone()
                },
                artist: session.artist.clone(),
                album: (!session.album.is_empty()).then(|| session.album.clone()),
                playing: session.playing,
                paused: !session.playing,
                position_ms: session.position_ms().unwrap_or(0),
                duration_ms: session.duration_ms(),
            });
        let should_teardown = (!was_audio && is_audio)
            || (!was_playing && is_playing)
            || (is_audio && seq != 0 && prev_seq != 0 && seq != prev_seq);
        let Some((session_epoch, stop_fence)) =
            self.runtime.ctx.music.update_external_session_for_seq(seq, is_audio, || {
                let mut ap = self.airplay_music.lock().unwrap();
                let cur_seq = self.airplay_session_seq.load(Ordering::Acquire);
                if seq != 0
                    && ((is_audio && seq <= self.airplay_cleared_seq.load(Ordering::Acquire))
                        || seq < cur_seq)
                {
                    return None;
                }
                *ap = music;
                self.airplay_session_seq.store(seq, Ordering::Release);
                Some(ext)
            })
        else {
            return;
        };
        if should_teardown {
            #[cfg(test)]
            {
                let hook = self.before_airplay_teardown_hook.lock().unwrap().take();
                if let Some(cb) = hook {
                    cb();
                }
            }
            let _ = self.stop_youtube_receiver_with_guard(|commit_stop| {
                self.runtime
                    .ctx
                    .music
                    .with_external_session_locked_if_current(
                        seq,
                        session_epoch,
                        stop_fence,
                        || {
                            *self.active_lyrics.lock().unwrap() = None;
                            let new_stop_rev = commit_stop();
                            self.runtime.ctx.sounds.close();
                            self.runtime.ctx.ambient.stop();
                            self.runtime.ctx.screensaver.stop();
                            (new_stop_rev, ())
                        },
                    )
            });
        }
        self.mark_ui_dirty();
    }

    pub(crate) fn stop_local_music(&self) {
        self.runtime.ctx.music.stop_local();
        *self.active_lyrics.lock().unwrap() = None;
        self.mark_ui_dirty();
    }

    pub(crate) fn stop_local_music_if_epoch(&self, epoch: u64) -> bool {
        let stopped = self.runtime.ctx.music.stop_local_if_epoch(epoch);
        if stopped {
            *self.active_lyrics.lock().unwrap() = None;
            self.mark_ui_dirty();
        }
        stopped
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
            use quack_agent::music::MusicProviderKind;
            let np = music.now_playing();
            let is_http_plugin = np.provider_kind == Some(MusicProviderKind::HttpPlugin)
                && np.active_provider_id.as_deref() == Some(provider_id.as_str());
            let is_local_native = !is_http_plugin
                && ((matches!(
                    np.provider_kind,
                    Some(
                        MusicProviderKind::YouTubeMusic
                            | MusicProviderKind::YouTube
                            | MusicProviderKind::AppleMusic
                            | MusicProviderKind::Spotify
                    )
                ) && np.active_provider_id.as_deref() == Some(provider_id.as_str()))
                    || music.find_provider(&provider_id).is_ok_and(|p| {
                        matches!(
                            p.kind(),
                            MusicProviderKind::YouTubeMusic
                                | MusicProviderKind::YouTube
                                | MusicProviderKind::Spotify
                        )
                    }));
            if is_local_native {
                if let Err(err) = music.control(action, Some(&provider_id)).await {
                    log::debug!("music transport: {err}");
                }
            } else if let Err(err) = music.control_now_playing(&provider_id, action).await {
                log::debug!("music transport: {err}");
            }
            if action == quack_agent::music::MusicTransportAction::Stop {
                music.stop_local();
            }
            dirty.mark();
        });
    }

    pub(crate) fn sounds_library_query(&self) -> quack_agent::pack_index::PackLibraryQuery {
        self.sounds_library_query.lock().unwrap().clone()
    }

    pub(crate) fn sync_sounds_library_surface_context(&self, featured: Option<(u64, Vec<String>)>) {
        let mut q = self.sounds_library_query();
        if let Some((_, ids)) = &featured {
            q.limit = Some(ids.len());
        }
        let cat = q.category.as_deref().unwrap_or("all");
        let filter = format!(
            "category={cat}, source={}, sort={}",
            q.source.as_str(),
            q.sort.as_str()
        );
        // Capture `packs_revision` BEFORE querying SQLite so a concurrent pin/unpin/delete cannot
        // stamp stale query rows with the new catalog revision.
        let (observed_rev, visible_ids) = match featured {
            Some((revision, ids)) => (revision, Some(ids)),
            None => (self.runtime.ctx.sounds.packs_revision(), None),
        };
        let ids = visible_ids.unwrap_or_else(|| {
            let mut sql_q = q.clone();
            sql_q.limit = Some(6);
            self.runtime
                .ctx
                .pack_index
                .query_library(&sql_q)
                .map(|resp| {
                    resp.matches
                        .into_iter()
                        .take(6)
                        .map(|h| h.canonical_id)
                        .collect()
                })
                .unwrap_or_default()
        });
        self.runtime.ctx.set_sounds_library_surface_query(
            filter,
            Some(q),
            ids,
            observed_rev,
        );
    }

    pub(crate) fn sync_sounds_library_surface_context_if_stale(&self) {
        let cur_rev = self.runtime.ctx.sounds.packs_revision();
        let surface = self.runtime.ctx.live_surface_state();
        if surface.sounds_library_filter.is_none()
            || surface.sounds_library_packs_revision != Some(cur_rev)
        {
            self.sync_sounds_library_surface_context(None);
        }
    }

    pub(crate) fn set_sounds_category(&self, category: &str) {
        let trimmed = category.trim();
        let next = if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("all") {
            None
        } else {
            quack_agent::state::try_normalize_pack_category(trimmed).map(str::to_string)
        };
        let mut q = self.sounds_library_query.lock().unwrap();
        if q.category != next {
            q.category = next;
            drop(q);
            self.sync_sounds_library_surface_context(None);
            self.mark_ui_dirty();
        }
    }

    pub(crate) fn cycle_sounds_sort(&self) {
        let mut q = self.sounds_library_query.lock().unwrap();
        q.sort = q.sort.next();
        drop(q);
        self.sync_sounds_library_surface_context(None);
        self.mark_ui_dirty();
    }

    pub(crate) fn cycle_sounds_source(&self) {
        let mut q = self.sounds_library_query.lock().unwrap();
        q.source = q.source.next();
        drop(q);
        self.sync_sounds_library_surface_context(None);
        self.mark_ui_dirty();
    }

    pub(super) fn project_sound_library(
        screen: &impl Screen,
        packs: Vec<SoundPackEntry>,
        sound_thumbs: &HashMap<String, Image>,
        locale: &LocaleConfig,
        query: &quack_agent::pack_index::PackLibraryQuery,
    ) {
        Self::project_sound_library_with_thumbs(screen, &packs, locale, query, |id| {
            sound_thumbs.get(id).cloned().unwrap_or_default()
        });
    }

    fn project_sound_library_with_thumbs(
        screen: &impl Screen,
        packs: &[SoundPackEntry],
        locale: &LocaleConfig,
        query: &quack_agent::pack_index::PackLibraryQuery,
        thumbnail: impl Fn(&str) -> Image,
    ) {
        let active_category = query.category.as_deref().unwrap_or("all");
        let sort_label = format!("Sort: {}", query.sort.display_label());
        let source_label = match query.source {
            quack_agent::pack_index::PackSourceFilter::All => "All packs",
            other => other.display_label(),
        };
        screen.set_sounds_library_filters(active_category, &sort_label, source_label);
        let sound_tiles: Vec<SoundPackTileView> = packs
            .iter()
            .map(|p| {
                let thumb = thumbnail(&p.id);
                let title = p.title_for_lang(&locale.ui_language);
                let subtitle = quack_agent::state::multilingual_subtitle(
                    &p.titles,
                    &title,
                    &locale.spoken_languages,
                    p.qualifier.as_deref().unwrap_or(""),
                );
                let (focal, portrait_mode) = sound_cover_framing(p);
                SoundPackTileView {
                    focal,
                    portrait_mode,
                    category: p.category.clone().unwrap_or_default(),
                    id: p.id.clone(),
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
    fn load_sound_library_assets(&mut self, first_visible: usize, prewarm_first_page: bool) {
        let ordered = &self.sound_library_rows;
        // Touch the selected entries from lowest to highest priority so older viewports are evicted first.
        let priority: Vec<_> = sound_thumbnail_priority(ordered.len(), first_visible)
            .take(SOUND_THUMB_LIMIT)
            .collect();
        let mut missing: Vec<_> = priority
            .into_iter()
            .enumerate()
            .rev()
            .filter(|&(_, index)| self.sound_thumbs.get(&ordered[index].id).is_none())
            .collect();
        missing.reverse();
        self.asset_rx = None;
        if missing.is_empty() {
            return;
        }

        let packs_dir = self.controller.packs_dir().to_owned();
        if prewarm_first_page {
            let first_page = missing.partition_point(|&(rank, _)| rank < SOUND_THUMB_PAGE);
            for (_, index) in missing.drain(..first_page) {
                let pack = &ordered[index];
                if let Some(image) = sound_thumbnail_for_pack(pack, &packs_dir) {
                    self.sound_thumbs.insert(pack.id.clone(), image.into_image());
                }
            }
        }
        if missing.is_empty() {
            return;
        }

        let missing = missing
            .into_iter()
            .map(|(_, index)| ordered[index].clone())
            .collect();
        let ui_dirty = self.controller.ui_dirty.clone();
        let (tx, rx) = tokio::sync::mpsc::channel(2);
        self.asset_rx = Some(rx);
        self.controller.tokio_handle().spawn_blocking(move || {
            stream_sound_thumbnails(missing, &packs_dir, &tx, &ui_dirty);
        });
    }

    pub(super) fn pause_sound_library_assets(&mut self, screen: &impl Screen) {
        self.asset_rx = None;
        self.sound_asset_request = None;
        self.sound_feature_rx = None;
        self.sound_feature = None;
        self.sound_featured = false;
        if self.sound_library_projection.take().is_some() {
            screen.set_sounds_library_packs(&[]);
        }
    }

    pub(super) fn project_sound_library_if_changed(&mut self, screen: &impl Screen) {
        let ctx = &self.controller.runtime.ctx;
        // Read the revision before cloning rows so a concurrent catalog update
        // invalidates this projection at the next visible tick.
        let revision = ctx.sounds.packs_revision();
        let active_pres = ctx.sounds.active().map(|a| a.presentation_id);
        let query = self.controller.sounds_library_query();
        let projection = (revision, active_pres, ctx.locale(), query.clone());
        let first_visible = screen.sounds_first_visible();
        let asset_request = (revision, query.clone(), first_visible);
        let rows_changed = self.sound_library_projection.as_ref() != Some(&projection);
        if rows_changed {
            let all_packs = ctx.sounds.list_packs();
            self.sound_thumbs.entries
                .retain(|(id, _)| all_packs.binary_search_by(|pack| pack.id.cmp(id)).is_ok());
            let mut by_id: HashMap<String, SoundPackEntry> = all_packs
                .into_iter()
                .map(|p| (p.id.clone(), p))
                .collect();
            let mut sql_req = query.clone();
            sql_req.limit = Some(500);
            let mut ordered: Vec<SoundPackEntry> = Vec::with_capacity(by_id.len());
            if let Ok(resp) = ctx.pack_index.query_library(&sql_req) {
                for hit in resp.matches {
                    if let Some(pack) = by_id.remove(&hit.canonical_id) {
                        ordered.push(pack);
                    }
                }
            }
            // Keep any in-memory-only entries not present in SQLite (e.g. unit-test fixtures
            // registered directly into `SoundsCatalog`), applying the same category/origin filter.
            if !by_id.is_empty() {
                let indexed_ids: std::collections::HashSet<String> = ctx
                    .pack_index
                    .list_all_records()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|r| r.canonical_id)
                    .collect();
                let mut extra: Vec<SoundPackEntry> = by_id
                    .into_values()
                    .filter(|p| {
                        if indexed_ids.contains(&p.id) {
                            return false;
                        }
                        if let Some(cat) = query.category.as_deref()
                            && quack_agent::state::normalize_pack_category(
                                p.category.as_deref().unwrap_or("everyday"),
                            ) != cat
                        {
                            return false;
                        }
                        match query.source {
                            quack_agent::pack_index::PackSourceFilter::All => true,
                            quack_agent::pack_index::PackSourceFilter::Custom => p.generated,
                            quack_agent::pack_index::PackSourceFilter::BuiltIn => !p.generated,
                            quack_agent::pack_index::PackSourceFilter::Pinned => p.pinned,
                        }
                    })
                    .collect();
                extra.sort_by(|a, b| match query.sort {
                    quack_agent::pack_index::PackSort::Alpha => a
                        .title
                        .to_ascii_lowercase()
                        .cmp(&b.title.to_ascii_lowercase())
                        .then_with(|| a.id.cmp(&b.id)),
                    _ => b.pinned.cmp(&a.pinned).then_with(|| a.id.cmp(&b.id)),
                });
                ordered.extend(extra);
            }
            self.sound_library_rows = ordered;
        }
        if self.sound_asset_request.as_ref() != Some(&asset_request) {
            let opening_library = self.sound_library_projection.is_none();
            self.load_sound_library_assets(first_visible, opening_library);
            self.sound_asset_request = Some(asset_request);
        }
        // The large photo is decoded off-thread, separately from the bounded thumbnail LRU.
        // Changing the visible item drops the old receiver before any late reply can be used.
        let visible = screen.sounds_visible_count();
        let featured = visible <= 3 && first_visible == 0
            && !screen.is_sounds_overlay_active() && !self.sound_library_rows.is_empty();
        let feature_changed = featured != self.sound_featured;
        // Re-entry may restore a scrolled grid after leaving on a single photo.
        if feature_changed || (featured && rows_changed) || self.sound_library_projection.is_none() {
            self.sound_featured = featured;
            self.sound_feature = None;
            self.sound_feature_rx = None;
            if featured {
                let pack = &self.sound_library_rows[0];
                let path = PathBuf::from(&pack.visual_path);
                let (tx, rx) = tokio::sync::oneshot::channel();
                self.sound_feature_rx = Some(rx);
                let dirty = self.controller.ui_dirty.clone();
                self.controller.tokio_handle().spawn_blocking(move || {
                    if !tx.is_closed() && tx.send(decode_pack_image(&path, SOUND_ARTWORK_BOUNDS)).is_ok() {
                        dirty.mark();
                    }
                });
                let ids = self.sound_library_rows.iter().take(visible).map(|p| p.id.clone()).collect();
                self.controller.sync_sounds_library_surface_context(Some((revision, ids)));
            } else {
                self.controller.sync_sounds_library_surface_context(None);
            }
            log::debug!(
                event = "quack_sounds_library_view",
                featured = featured;
                "Sounds library viewport changed"
            );
        }
        let thumbnails_changed = std::mem::take(&mut self.sound_thumbs_changed);
        if rows_changed || thumbnails_changed || (feature_changed && !featured) {
            QuackApplianceController::project_sound_library_with_thumbs(
                screen,
                &self.sound_library_rows,
                &projection.2,
                &query,
                |id| {
                    if let Some(image) = &self.sound_feature
                        && self.sound_library_rows.first().is_some_and(|pack| pack.id == id)
                    {
                        return image.clone();
                    }
                    self.sound_thumbs.image(id)
                },
            );
            self.sound_library_projection = Some(projection);
        }
    }

    fn spawn_lyrics_fetch(&mut self, track: &LyricsTrack, duration_secs: Option<u64>) {
        let title = track.title.clone();
        let artist = track.artist.clone();
        let album = track.album.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.music_lyrics_rx = Some(rx);
        let dirty = self.controller.ui_dirty.clone();
        self.controller.tokio_rt.spawn(async move {
            let query = quack_agent::lyrics::LyricsQuery {
                artist: &artist,
                title: &title,
                album: (!album.is_empty()).then_some(album.as_str()),
                duration_secs,
            };
            let lyrics = quack_agent::lyrics::fetch_best_lyrics_for(None, &query)
                .await
                .ok()
                .flatten();
            if tx.send(lyrics).is_ok() {
                dirty.mark();
            }
        });
    }

    pub(super) fn project_music(&mut self, screen: &impl Screen) {
        use quack_agent::music::MusicProviderKind;

        let mirror_active = screen.get_mirror_active();
        let sampled_mirror_seq = self.controller.airplay_mirror_seq();
        let mirror_managed_by_core = self.controller.airplay_mirror_managed_by_core();
        if sampled_mirror_seq == 0 {
            self.last_mirror_stop_sent_seq = 0;
        }
        let ambient_active = self.controller.runtime.ctx.ambient.state().active;
        let ambient_just_started = ambient_active && !self.last_ambient_active;
        self.last_ambient_active = ambient_active;
        let active_sound_id = self
            .controller
            .runtime
            .ctx
            .sounds
            .active()
            .filter(|s| s.playing)
            .map(|s| s.presentation_id);
        let sound_just_started =
            active_sound_id.is_some() && active_sound_id != self.last_sound_mirror_stop_id;
        self.last_sound_mirror_stop_id = active_sound_id;

        if (self.controller.runtime.ctx.take_media_stop_requested()
            || ambient_just_started
            || sound_just_started)
            && (sampled_mirror_seq != 0 || (mirror_active && !mirror_managed_by_core))
        {
            if sampled_mirror_seq != 0 {
                if self.last_mirror_stop_sent_seq != sampled_mirror_seq {
                    self.last_mirror_stop_sent_seq = sampled_mirror_seq;
                    let _ = self.core_tx.send(CoreEvent::Ui(
                        crate::core::UiEvent::MirrorStopIfSeq(sampled_mirror_seq),
                    ));
                }
            } else if !mirror_managed_by_core {
                let _ = self
                    .core_tx
                    .send(CoreEvent::Ui(crate::core::UiEvent::MirrorStop));
            }
        }
        if mirror_active && !self.last_mirror_active {
            // AirPlay Mirror owns the display/audio path exclusively until torn down.
            if sampled_mirror_seq == 0 && !mirror_managed_by_core {
                self.controller.stop_local_music();
                if self.sound.clear(&self.player) {
                    trim_allocator_heap();
                }
                self.controller.runtime.ctx.sounds.close();
                self.controller.runtime.ctx.ambient.stop();
                if !std::mem::take(&mut self.mirror_youtube_stopped_by_close) {
                    let rev = self.controller.stop_youtube_receiver();
                    self.last_youtube_stop_revision = self.last_youtube_stop_revision.max(rev);
                }
            } else {
                // Core already stopped competing media inside `set_airplay_mirror_seq`; only clear
                // stale UI sound state if no newer sound started and dismiss screensaver.
                if self.controller.runtime.ctx.sounds.active().is_none()
                    && self.sound.clear(&self.player)
                {
                    trim_allocator_heap();
                }
                screen.set_screensaver_active(false);
                self.mirror_youtube_stopped_by_close = false;
            }
        } else if !mirror_active {
            self.mirror_youtube_stopped_by_close = false;
        }
        self.last_mirror_active = mirror_active;

        let pending_controls = self
            .controller
            .runtime
            .ctx
            .music
            .take_pending_external_controls_with_seq();
        if !pending_controls.is_empty() {
            let (mut ap_playing, mut cur_airplay_seq) = {
                let ap = self.controller.airplay_music.lock().unwrap();
                (
                    ap.as_ref().is_some_and(|s| s.playing),
                    self.controller.airplay_session_seq.load(Ordering::Acquire),
                )
            };
            for control in pending_controls {
                if control.action == quack_agent::music::MusicTransportAction::Stop {
                    if let Some(seq) = control.session_seq {
                        {
                            let mut ap = self.controller.airplay_music.lock().unwrap();
                            let live_seq =
                                self.controller.airplay_session_seq.load(Ordering::Acquire);
                            if seq != 0 && live_seq == seq {
                                self.controller
                                    .airplay_cleared_seq
                                    .fetch_max(seq, Ordering::AcqRel);
                                *ap = None;
                                ap_playing = false;
                                cur_airplay_seq = 0;
                            }
                        }
                        let _ = self.core_tx.send(CoreEvent::Ui(
                            crate::core::UiEvent::AirPlayStopIfSeq(seq),
                        ));
                    } else {
                        let _ = self.core_tx.send(CoreEvent::Ui(
                            crate::core::UiEvent::MusicTransport {
                                target: "airplay".into(),
                                action: quack_agent::music::MusicTransportAction::Stop,
                            },
                        ));
                    }
                    continue;
                }
                if let Some(expected_seq) = control.session_seq {
                    if expected_seq == 0 || expected_seq != cur_airplay_seq {
                        continue;
                    }
                    let versioned_action = match control.action {
                        quack_agent::music::MusicTransportAction::Pause => {
                            ap_playing = false;
                            Some(quack_agent::music::MusicTransportAction::Pause)
                        }
                        quack_agent::music::MusicTransportAction::Play => {
                            ap_playing = true;
                            Some(quack_agent::music::MusicTransportAction::Play)
                        }
                        quack_agent::music::MusicTransportAction::Toggle => {
                            ap_playing = !ap_playing;
                            Some(quack_agent::music::MusicTransportAction::Toggle)
                        }
                        other @ (quack_agent::music::MusicTransportAction::Next
                        | quack_agent::music::MusicTransportAction::Previous) => Some(other),
                        quack_agent::music::MusicTransportAction::Stop
                        | quack_agent::music::MusicTransportAction::Seek { .. } => None,
                    };
                    if let Some(action) = versioned_action {
                        let _ = self.core_tx.send(CoreEvent::Ui(
                            crate::core::UiEvent::AirPlayTransportIfSeq {
                                expected_seq,
                                action,
                            },
                        ));
                    }
                    continue;
                }
                let mapped = match control.action {
                    quack_agent::music::MusicTransportAction::Pause => {
                        if ap_playing {
                            ap_playing = false;
                            Some(quack_agent::music::MusicTransportAction::Pause)
                        } else {
                            None
                        }
                    }
                    quack_agent::music::MusicTransportAction::Play => {
                        if !ap_playing {
                            ap_playing = true;
                            Some(quack_agent::music::MusicTransportAction::Play)
                        } else {
                            None
                        }
                    }
                    quack_agent::music::MusicTransportAction::Toggle => {
                        ap_playing = !ap_playing;
                        Some(quack_agent::music::MusicTransportAction::Toggle)
                    }
                    other @ (quack_agent::music::MusicTransportAction::Next
                    | quack_agent::music::MusicTransportAction::Previous) => Some(other),
                    quack_agent::music::MusicTransportAction::Stop
                    | quack_agent::music::MusicTransportAction::Seek { .. } => None,
                };
                if let Some(mapped) = mapped {
                    let _ = self.core_tx.send(CoreEvent::Ui(
                        crate::core::UiEvent::MusicTransport {
                            target: "airplay".into(),
                            action: mapped,
                        },
                    ));
                }
            }
        }

        if let Some(native) = self.controller.music_native_player.lock().unwrap().clone()
            && self
                .controller
                .runtime
                .ctx
                .music
                .reconcile_stale_local_playback(native.is_active())
        {
            self.controller.mark_ui_dirty();
        }

        // Sample MusicService BEFORE AirPlay so an intervening AirPlay handoff clears
        // MusicService first rather than showing AirPlay UI over committed local music.
        let music = &self.controller.runtime.ctx.music;
        let sampled_stop_fence = music.stop_fence_epoch();
        let sampled_music_epoch = music.playback_session_epoch();
        let handoff_pending = music.is_session_handoff_pending(sampled_music_epoch);
        let provider = music.now_playing();
        let snapshot_current = !handoff_pending
            && music.stop_fence_epoch() == sampled_stop_fence
            && music.playback_session_epoch() == sampled_music_epoch
            && !music.is_session_handoff_pending(sampled_music_epoch);
        let is_airplay_shadow = provider.provider_kind == Some(MusicProviderKind::AppleMusic)
            && provider.active_provider_id.as_deref() == Some("apple_music")
            && (provider.source_label == "AirPlay"
                || provider.source_label.starts_with("AirPlay · "));
        let supported_local_kind = matches!(
            provider.provider_kind,
            Some(
                MusicProviderKind::Spotify
                    | MusicProviderKind::HttpPlugin
                    | MusicProviderKind::YouTubeMusic
                    | MusicProviderKind::AppleMusic
            )
        );
        let local_music_active = snapshot_current
            && !is_airplay_shadow
            && (provider.playing || provider.paused)
            && !provider.title.is_empty()
            && supported_local_kind;
        let local_music_playing = local_music_active && provider.playing;
        let local_just_started = (local_music_active && !self.last_local_music_active)
            || (local_music_playing && !self.last_local_music_playing);

        let (airplay, sampled_airplay_seq) = {
            let ap = self.controller.airplay_music.lock().unwrap();
            (
                ap.clone(),
                self.controller.airplay_session_seq.load(Ordering::Acquire),
            )
        };
        let airplay_bridge_active = !mirror_active
            && airplay
                .as_ref()
                .is_some_and(crate::airplay::NowPlaying::is_audio_session);

        let mut drop_airplay_for_local = false;
        let mut music_started_current = false;
        if local_just_started {
            #[cfg(test)]
            let mut before_stop_hook = self.before_music_reconcile_stop_hook.take();
            #[cfg(not(test))]
            let mut before_stop_hook: Option<Box<dyn FnOnce()>> = None;
            let mut run_stop_hook = || {
                if let Some(hook) = before_stop_hook.take() {
                    hook();
                }
            };
            let music_close_outcome = std::cell::Cell::new(None::<(bool, bool)>);
            if let Some(rev) = self
                .controller
                .runtime
                .ctx
                .reconcile_music_youtube_stop_for_epoch(
                    sampled_music_epoch,
                    sampled_stop_fence,
                    |ep, fence| {
                        run_stop_hook();
                        self.controller
                            .stop_youtube_receiver_if_music_current(ep, fence)
                            .map(|(rev, closed)| {
                                music_close_outcome.set(Some((true, closed)));
                                rev
                            })
                    },
                    |music_stop_rev| {
                        let (yt_state, yt_launch_rev, yt_stop_rev) = self
                            .controller
                            .runtime
                            .ctx
                            .youtube
                            .playback_with_revisions();
                        if matches!(yt_state.status, YouTubeStatus::Idle | YouTubeStatus::Browsing)
                            && yt_stop_rev == music_stop_rev
                        {
                            self.controller
                                .stop_youtube_receiver_for_idle_revision(yt_launch_rev, yt_stop_rev);
                        }
                        music_close_outcome.set(Some(
                            self.controller.close_sounds_and_ambient_if_music_current(
                                sampled_music_epoch,
                                sampled_stop_fence,
                            ),
                        ));
                        music_stop_rev
                    },
                )
            {
                self.last_youtube_stop_revision = self.last_youtube_stop_revision.max(rev);
            }
            let (music_current, closed_sound) = music_close_outcome.get().unwrap_or_else(|| {
                self.controller.close_sounds_and_ambient_if_music_current(
                    sampled_music_epoch,
                    sampled_stop_fence,
                )
            });
            if closed_sound
                || (music_current && self.controller.runtime.ctx.sounds.active().is_none())
            {
                if self.sound.clear(&self.player) {
                    trim_allocator_heap();
                }
            }
            music_started_current = music_current;
        }

        let local_music_active = local_music_active
            && music.stop_fence_epoch() == sampled_stop_fence
            && music.playback_session_epoch() == sampled_music_epoch
            && !music.is_session_handoff_pending(sampled_music_epoch);
        let should_clear_airplay_for_local = (local_just_started && music_started_current)
            || (!local_just_started && local_music_active);
        if should_clear_airplay_for_local {
            let cleared_airplay_seq = if airplay_bridge_active {
                music.clear_external_session_if_current(
                    sampled_music_epoch,
                    sampled_stop_fence,
                    || {
                        let mut ap = self.controller.airplay_music.lock().unwrap();
                        let cur_seq = self
                            .controller
                            .airplay_session_seq
                            .load(Ordering::Acquire);
                        if cur_seq == sampled_airplay_seq
                            && ap.as_ref().is_some_and(|s| s.is_audio_session())
                        {
                            self.controller
                                .airplay_cleared_seq
                                .fetch_max(cur_seq, Ordering::AcqRel);
                            *ap = None;
                            Some(cur_seq)
                        } else {
                            None
                        }
                    },
                )
            } else {
                None
            };
            if let Some(seq) = cleared_airplay_seq {
                let _ = self.core_tx.send(CoreEvent::Ui(
                    crate::core::UiEvent::AirPlayStopIfSeq(seq),
                ));
                drop_airplay_for_local = true;
            }
            if (sampled_mirror_seq != 0 || (mirror_active && !mirror_managed_by_core))
                && music
                    .with_session_locked_if_current(
                        sampled_music_epoch,
                        sampled_stop_fence,
                        || (),
                    )
                    .is_some()
            {
                if sampled_mirror_seq != 0 {
                    if self.last_mirror_stop_sent_seq != sampled_mirror_seq {
                        self.last_mirror_stop_sent_seq = sampled_mirror_seq;
                        let _ = self.core_tx.send(CoreEvent::Ui(
                            crate::core::UiEvent::MirrorStopIfSeq(sampled_mirror_seq),
                        ));
                    }
                } else if !mirror_managed_by_core {
                    let _ = self
                        .core_tx
                        .send(CoreEvent::Ui(crate::core::UiEvent::MirrorStop));
                }
            }
        }
        let local_music_active = local_music_active
            && music.stop_fence_epoch() == sampled_stop_fence
            && music.playback_session_epoch() == sampled_music_epoch
            && !music.is_session_handoff_pending(sampled_music_epoch);
        let local_music_playing = local_music_active && provider.playing;
        let airplay_ui_active = !local_music_active
            && !drop_airplay_for_local
            && airplay_bridge_active
            && self.controller.runtime.ctx.sounds.active().is_none()
            && music.is_external_session_active_for_seq(sampled_airplay_seq);
        if airplay_ui_active && !self.last_airplay_audio_active {
            if self.controller.runtime.ctx.sounds.active().is_none()
                && music.is_external_session_active_for_seq(sampled_airplay_seq)
            {
                if self.sound.clear(&self.player) {
                    trim_allocator_heap();
                }
                self.controller.runtime.ctx.screensaver.stop();
                screen.set_screensaver_active(false);
                let current_page = screen.get_page();
                let current_state = screen.get_state();
                let blocked_page = matches!(
                    current_page.as_str(),
                    "setup" | "ha" | "settings" | "quack-settings" | "wake-words"
                );
                let voice_or_ringing = matches!(
                    current_state.as_str(),
                    "ringing" | "listening" | "thinking" | "speaking"
                );
                if !blocked_page && !voice_or_ringing {
                    screen.set_page("airplay");
                }
            }
        }
        let airplay_ui_confirmed = airplay_ui_active
            && self.controller.runtime.ctx.sounds.active().is_none()
            && music.is_external_session_active_for_seq(sampled_airplay_seq);
        self.last_airplay_audio_active = airplay_ui_confirmed;
        self.last_local_music_active = local_music_active;
        self.last_local_music_playing = local_music_playing;

        let state = if mirror_active {
            None
        } else if airplay_ui_confirmed
            && let Some(airplay) = airplay.filter(|session| session.is_audio_session())
        {
            let position = airplay.position_ms();
            let raw_duration_ms = airplay.duration_ms().filter(|&ms| ms > 0);
            let duration_secs = raw_duration_ms.map(|ms| (ms + 500) / 1000);
            let artwork = airplay
                .cover
                .map(|path| MusicArtwork::AirPlay(path, airplay.cover_at));
            let lyrics_track = if !airplay.title.is_empty() && !airplay.artist.is_empty() {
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
                duration_secs,
                duration_ms: raw_duration_ms,
                active_account: String::new(),
            })
        } else if local_music_active {
            let active_account = provider.active_account_name.unwrap_or_default();
            let source = if !active_account.is_empty() {
                format!("{} · {active_account}", provider.source_label)
            } else {
                provider.source_label
            };
            let album = provider.album.unwrap_or_default();
            let provider_id = provider.active_provider_id.unwrap_or_default();
            let supports_remote_control = match provider.provider_kind {
                Some(
                    MusicProviderKind::HttpPlugin
                        | MusicProviderKind::YouTubeMusic
                        | MusicProviderKind::YouTube
                        | MusicProviderKind::AppleMusic,
                ) => true,
                // Linked Spotify Web API accounts support transport + seek; unlinked
                // Spotify Connect senders have no local command API.
                Some(MusicProviderKind::Spotify) => !active_account.is_empty(),
                None => false,
            };
            let target = if supports_remote_control && !provider_id.is_empty() {
                format!("provider:{provider_id}")
            } else {
                String::new()
            };
            let raw_duration_ms = provider.duration_ms.filter(|&ms| ms > 0);
            let duration_secs = raw_duration_ms.map(|ms| (ms + 500) / 1000);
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
                duration_secs,
                duration_ms: raw_duration_ms,
                active_account,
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
            duration_secs,
            duration_ms,
            active_account,
        }) = state
        else {
            if self.quack_music_active {
                self.quack_music_active = false;
                self.last_music_key = None;
                self.last_music_artwork = None;
                self.music_cover = None;
                self.music_cover_rx = None;
                self.music_cover_dirty = false;
                self.last_airplay_extended = None;
                self.last_lyrics_track = None;
                self.last_lyrics_duration_secs = None;
                self.music_lyrics_rx = None;
                *self.controller.active_lyrics.lock().unwrap() = None;
                screen.set_music(None);
                screen.set_music_cover(None, false);
                screen.set_music_control_target("");
                screen.set_airplay_extended(0, 0, "", 0, &[]);
                screen.set_music_lyrics_open(false);
                screen.set_music_lyrics_available(false);
                screen.set_music_lyrics_plain(false, "");
                screen.set_music_lyrics("", "", "", "");
            }
            return;
        };
        self.quack_music_active = true;
        if let Some(open) = self.controller.runtime.ctx.music.take_pending_lyrics_open() {
            screen.set_music_lyrics_open(open);
        }
        if self.last_lyrics_track != lyrics_track {
            self.music_lyrics_rx = None;
            *self.controller.active_lyrics.lock().unwrap() = None;
            self.last_lyrics_track = lyrics_track.clone();
            self.last_lyrics_duration_secs = duration_secs;
            if let Some(ref track) = lyrics_track {
                self.spawn_lyrics_fetch(track, duration_secs);
            }
        } else if self.last_lyrics_duration_secs.is_none()
            && let Some(d) = duration_secs
            && let Some(ref track) = lyrics_track
        {
            self.last_lyrics_duration_secs = Some(d);
            let needs_refetch = {
                let mut current = self.controller.active_lyrics.lock().unwrap();
                match current.as_ref() {
                    None => true,
                    Some(active) => match active.lyrics.duration_secs {
                        Some(lyr_dur)
                            if (lyr_dur as i64 - d as i64).abs()
                                > quack_agent::lyrics::MAX_SYNCED_DURATION_DELTA_SECS =>
                        {
                            *current = None;
                            true
                        }
                        None => true,
                        Some(_) => false,
                    },
                }
            };
            if needs_refetch {
                self.spawn_lyrics_fetch(track, Some(d));
            }
        }
        let has_lyrics = {
            let mut current = self.controller.active_lyrics.lock().unwrap();
            if let Some(rx) = &mut self.music_lyrics_rx
                && let Ok(lyrics) = rx.try_recv()
            {
                self.music_lyrics_rx = None;
                *current = match (lyrics, position) {
                    (Some(lyrics), Some(position_ms))
                        if lyrics.synced && !lyrics.lines.is_empty() =>
                    {
                        Some(ActiveLyricsState {
                            lyrics,
                            position_ms,
                        })
                    }
                    (Some(lyrics), _) if has_displayable_plain_lyrics(&lyrics) => {
                        Some(ActiveLyricsState {
                            lyrics,
                            position_ms: 0,
                        })
                    }
                    _ => None,
                };
            }
            if let Some(position_ms) = position {
                if let Some(active) = current.as_mut() {
                    if active.lyrics.synced {
                        active.position_ms = position_ms;
                    } else if !has_displayable_plain_lyrics(&active.lyrics) {
                        *current = None;
                    }
                }
            } else if current.as_ref().is_some_and(|active| active.lyrics.synced) {
                *current = None;
            }
            current.is_some()
        };
        screen.set_music_lyrics_available(has_lyrics);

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
        let sleep_end_ms = self.controller.runtime.ctx.ambient.state().sleep_end_ms;
        let now_ms = (crate::timers::now_unix() * 1000.0).round().max(0.0) as u64;
        let sleep_timer_mins = sleep_end_ms
            .filter(|&end_ms| end_ms > now_ms)
            .map(|end_ms| (end_ms - now_ms).div_ceil(60_000).min(720) as i32)
            .unwrap_or(0);
        let transfer_rooms: Vec<String> = self
            .controller
            .runtime
            .ctx
            .family_link
            .list_peers_redacted()
            .into_iter()
            .filter(|p| {
                p.scope == quack_agent::family_link::LinkScope::SameHome
                    && p.capabilities.sync_media
            })
            .map(|p| p.name)
            .collect();
        let ext_progress = position.unwrap_or(0).min(i32::MAX as u64) as i32;
        let ext_duration = duration_ms.unwrap_or(0).min(i32::MAX as u64) as i32;
        let now = Instant::now();
        let should_push_ext = match self.last_airplay_extended.as_ref() {
            None => true,
            Some((prev_prog, prev_dur, prev_acc, prev_sleep, prev_rooms)) => {
                *prev_dur != ext_duration
                    || *prev_acc != active_account
                    || *prev_sleep != sleep_timer_mins
                    || *prev_rooms != transfer_rooms
                    || (ext_progress - *prev_prog).abs() >= 250
                    || (*prev_prog != ext_progress
                        && now.saturating_duration_since(self.last_airplay_extended_at)
                            >= Duration::from_millis(500))
            }
        };
        if should_push_ext {
            screen.set_airplay_extended(
                ext_progress,
                ext_duration,
                &active_account,
                sleep_timer_mins,
                &transfer_rooms,
            );
            self.last_airplay_extended = Some((
                ext_progress,
                ext_duration,
                active_account,
                sleep_timer_mins,
                transfer_rooms,
            ));
            self.last_airplay_extended_at = now;
        }
    }

    pub(super) fn project_cameras(&mut self, screen: &impl Screen, phase: crate::core::Phase) {
        self.sync_native_youtube_fast(screen);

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
                screen.camera_wall_closed();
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
            for id in feed.take_preempted_audio() {
                let _ = state.set_audio(Some(&id), quack_agent::cameras::CameraAudioMode::Mute);
            }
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
}

const MAX_YT_THUMBS: usize = 48;
const YT_THUMB_TIMEOUT: Duration = Duration::from_secs(6);
const YT_THUMB_MAX_BYTES: usize = 512 * 1024;
const YT_THUMB_BOUNDS: (u32, u32) = (320, 180);

pub(super) fn is_valid_youtube_video_id(id: &str) -> bool {
    id.len() == 11
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

#[derive(Clone)]
pub(super) enum CachedThumbState {
    Pending,
    Ready(slint::SharedPixelBuffer<slint::Rgba8Pixel>),
    Failed(Instant),
}

#[derive(Default)]
pub(super) struct YouTubeThumbCache {
    entries: HashMap<String, CachedThumbState>,
    order: std::collections::VecDeque<String>,
    rev: u64,
}

impl YouTubeThumbCache {
    pub(super) fn rev(&self) -> u64 {
        self.rev
    }

    pub(super) fn contains(&self, video_id: &str) -> bool {
        match self.entries.get(video_id) {
            Some(CachedThumbState::Failed(at)) => at.elapsed() < Duration::from_secs(30),
            Some(_) => true,
            None => false,
        }
    }

    pub(super) fn get_image(&self, video_id: &str) -> Image {
        match self.entries.get(video_id) {
            Some(CachedThumbState::Ready(buf)) => Image::from_rgba8(buf.clone()),
            _ => Image::default(),
        }
    }

    pub(super) fn mark_pending(&mut self, video_id: String) -> bool {
        if self.contains(&video_id) {
            return false;
        }
        if let Some(state) = self.entries.get_mut(&video_id) {
            *state = CachedThumbState::Pending;
        } else {
            self.evict_if_full();
            self.order.push_back(video_id.clone());
            self.entries.insert(video_id, CachedThumbState::Pending);
        }
        true
    }

    pub(super) fn insert_state(&mut self, video_id: String, state: CachedThumbState) {
        if let Some(pos) = self.order.iter().position(|id| id == &video_id) {
            self.order.remove(pos);
        } else {
            self.evict_if_full();
        }
        self.order.push_back(video_id.clone());
        self.entries.insert(video_id, state);
        self.rev = self.rev.wrapping_add(1);
    }

    fn evict_if_full(&mut self) {
        while self.entries.len() >= MAX_YT_THUMBS {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            } else {
                break;
            }
        }
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }
}

async fn fetch_and_decode_yt_thumb(
    youtube: &quack_agent::YouTubeService,
    video_id: &str,
) -> Option<slint::SharedPixelBuffer<slint::Rgba8Pixel>> {
    let bytes = youtube
        .fetch_thumbnail_bytes(video_id, YT_THUMB_MAX_BYTES, YT_THUMB_TIMEOUT)
        .await?;
    tokio::task::spawn_blocking(move || {
        let decoded = decode_image_bytes(&bytes, Some(YT_THUMB_BOUNDS))?;
        Some(slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
            &decoded.pixels,
            decoded.width,
            decoded.height,
        ))
    })
    .await
    .ok()
    .flatten()
}

fn project_yt_rows(
    videos: Vec<quack_agent::youtube::YouTubeVideo>,
    cache: &YouTubeThumbCache,
) -> Vec<YouTubeVideoView> {
    videos
        .into_iter()
        .map(|v| {
            let thumb = cache.get_image(&v.video_id);
            YouTubeVideoView {
                category: v.category,
                id: v.video_id,
                title: v.title,
                channel: v.channel,
                duration: fmt_optional_duration(v.duration_secs),
                thumb,
            }
        })
        .collect()
}

#[derive(Default)]
pub(super) struct NativeYouTubeControls {
    control_rev: u64,
    seek_rev: u64,
    status: Option<YouTubeStatus>,
    revs: Option<(u64, u64)>,
}

impl NativeYouTubeControls {
    pub(super) fn pending_changes(
        &self,
        status: YouTubeStatus,
        control_rev: u64,
        seek_rev: u64,
        revs: (u64, u64),
    ) -> (Option<YouTubeStatus>, bool) {
        let session_changed = self.revs.is_some_and(|prev| prev != revs);
        let changed_status = (self.control_rev != control_rev
            || session_changed
            || (self.status.is_some() && self.status != Some(status))
            || (self.status.is_none()
                && matches!(status, YouTubeStatus::Playing | YouTubeStatus::Paused)))
        .then_some(status);
        let seek = self.seek_rev != seek_rev
            && matches!(status, YouTubeStatus::Playing | YouTubeStatus::Paused);
        (changed_status, seek)
    }

    pub(super) fn commit_status(
        &mut self,
        status: YouTubeStatus,
        control_rev: u64,
        revs: (u64, u64),
    ) {
        self.control_rev = control_rev;
        self.status = Some(status);
        self.revs = Some(revs);
    }

    pub(super) fn commit_seek(&mut self, seek_rev: u64) {
        self.seek_rev = seek_rev;
    }

    #[cfg(test)]
    pub(super) fn take_changes(
        &mut self,
        status: YouTubeStatus,
        control_rev: u64,
        seek_rev: u64,
    ) -> (Option<YouTubeStatus>, bool) {
        let revs = self.revs.unwrap_or((0, 0));
        let session_changed = self.revs.is_some_and(|prev| prev != revs);
        let changed_status = ((self.control_rev != control_rev || session_changed)
            && (session_changed || self.status != Some(status)))
            .then_some(status);
        let seek = self.seek_rev != seek_rev
            && matches!(status, YouTubeStatus::Playing | YouTubeStatus::Paused);
        self.commit_status(status, control_rev, revs);
        if seek || self.seek_rev != seek_rev {
            self.commit_seek(seek_rev);
        }
        (changed_status, seek)
    }
}

#[derive(Default)]
struct NativeYouTubeUiSync {
    video: Option<crate::youtube_player::UiYouTubeVideo>,
    controls: NativeYouTubeControls,
    thumbs: Arc<Mutex<YouTubeThumbCache>>,
    last_browse_sig: Option<(String, Vec<quack_agent::youtube::YouTubeVideo>, u64)>,
    last_up_next_sig: Option<(Vec<quack_agent::youtube::YouTubeVideo>, u64)>,
    last_ext_sig: Option<(i32, i32, bool, i32)>,
    last_meta_sig: Option<(Option<String>, bool, u64, u64)>,
    last_frame_revs: Option<(u64, u64)>,
    last_yt_playing: bool,
    last_thumb_rev: u64,
}

thread_local! {
    static NATIVE_YT_UI: std::cell::RefCell<NativeYouTubeUiSync> =
        std::cell::RefCell::new(NativeYouTubeUiSync::default());
}

#[cfg(test)]
pub(super) fn reset_native_youtube_ui_sync_for_test() {
    NATIVE_YT_UI.with(|cell| {
        *cell.borrow_mut() = NativeYouTubeUiSync::default();
    });
}

#[cfg(test)]
pub(super) fn native_youtube_controls_snapshot_for_test()
-> (Option<YouTubeStatus>, u64, u64, Option<(u64, u64)>) {
    NATIVE_YT_UI.with(|cell| {
        let c = &cell.borrow().controls;
        (c.status, c.control_rev, c.seek_rev, c.revs)
    })
}

impl QuackUiDriver {
    pub(super) fn sync_native_youtube_fast(&mut self, screen: &impl Screen) {
        let yt_player = self
            .controller
            .ensure_youtube_player(Some(self.player.clone()));
        // Rail-level voice ducking (`MixBus::voice_media_duck_gain`) uniformly ducks YouTube
        // alongside YouTube Music, Spotify, AirPlay, Ambient, and WPE without double-attenuating.
        let duck_media = self.controller.is_voice_in_conversation()
            || self.controller.is_voice_speaking();
        self.player.set_voice_media_duck_gain(if duck_media {
            crate::core::VOICE_MEDIA_DUCK_GAIN
        } else {
            1.0
        });

        let youtube = &self.controller.runtime.ctx.youtube;
        let mirror_entered = screen.get_mirror_active() && !self.last_mirror_active;
        if let Some(target_gen) = crate::youtube_player::take_stop_requested_generation()
            && let Some(new_stop_rev) = yt_player.stop_for_generation(target_gen, |commit| {
                let mut do_commit = || {
                    let rev = commit();
                    #[cfg(feature = "qa")]
                    crate::ui::webview::qa_set_youtube_active(false);
                    self.controller
                        .handled_youtube_stop_revision
                        .fetch_max(rev, Ordering::AcqRel);
                    rev
                };
                let dial_guard = self.controller.dial.lock().unwrap();
                if let Some(server) = dial_guard.as_ref() {
                    let _ = server.commit_stop_and_clear(do_commit);
                } else {
                    let _ = do_commit();
                }
            })
        {
            self.last_youtube_stop_revision = self.last_youtube_stop_revision.max(new_stop_rev);
            if mirror_entered {
                self.mirror_youtube_stopped_by_close = true;
            }
        }
        let (pb, control_rev, seek_rev, launch_rev, stop_rev) =
            youtube.playback_control_with_revisions();
        let on_youtube_page = screen.get_page() == "youtube";
        let yt_playing = matches!(pb.status, YouTubeStatus::Playing | YouTubeStatus::Paused);
        let (results, category) = youtube.browse_snapshot();
        let up_next = &pb.up_next;

        let keep_last_frame_for_eos = yt_playing && pb.eos_countdown_secs.is_some();
        #[cfg(feature = "qa")]
        let qa_frame = self.qa.youtube_frame.clone();
        #[cfg(not(feature = "qa"))]
        let qa_frame: Option<(Image, u32, u32)> = None;

        let sync_out = NATIVE_YT_UI.with(|cell| {
            let mut st = cell.borrow_mut();
            let revs = (launch_rev, stop_rev);
            let (status, seek) = st
                .controls
                .pending_changes(pb.status, control_rev, seek_rev, revs);
            let status_applied = match status {
                Some(YouTubeStatus::Paused) => {
                    yt_player.pause_for_revisions(launch_rev, stop_rev, control_rev)
                }
                Some(YouTubeStatus::Playing) => {
                    yt_player.resume_for_revisions(launch_rev, stop_rev, control_rev)
                }
                Some(YouTubeStatus::Idle | YouTubeStatus::Browsing) => {
                    yt_player.stop_player_if_service_idle(launch_rev, stop_rev, || ())
                }
                None => true,
            };
            if status_applied {
                st.controls.commit_status(pb.status, control_rev, revs);
            }
            if seek {
                if yt_player.seek_for_revisions(pb.position_secs, launch_rev, stop_rev, seek_rev) {
                    st.controls.commit_seek(seek_rev);
                }
            } else if !yt_playing {
                st.controls.commit_seek(seek_rev);
            }

            let video_changed = st.last_frame_revs != Some(revs)
                || st.last_meta_sig.as_ref().is_some_and(|(id, ..)| id != &pb.video_id);
            if video_changed {
                st.video = None;
                st.last_frame_revs = Some(revs);
            }
            let launch_projected = self.last_youtube_launch_revision == youtube.launch_revision();
            let video_sock = yt_player.video_sock();
            let frame = st
                .video
                .get_or_insert_with(|| crate::youtube_player::UiYouTubeVideo::new(video_sock))
                .poll_frame(
                    on_youtube_page && launch_projected && (crate::youtube_player::is_visible() || keep_last_frame_for_eos),
                    pb.status == YouTubeStatus::Paused || keep_last_frame_for_eos,
                )
                .or_else(|| yt_playing.then(|| qa_frame.clone()).flatten());

            let thumbs_arc = Arc::clone(&st.thumbs);
            let mut to_fetch = Vec::new();
            let thumb_rev = {
                let mut cache = thumbs_arc.lock().unwrap();
                let current_vid = yt_playing.then(|| pb.video_id.as_deref()).flatten();
                for vid in current_vid
                    .into_iter()
                    .chain(results.iter().chain(up_next.iter()).map(|v| v.video_id.as_str()))
                {
                    if !is_valid_youtube_video_id(vid) || cache.contains(vid) {
                        continue;
                    }
                    #[cfg(feature = "qa")]
                    if quack_agent::youtube::FixtureYouTubeProvider::is_fixture_video_id(vid) {
                        cache.insert_state(
                            vid.to_string(),
                            CachedThumbState::Ready(make_qa_youtube_thumb(vid)),
                        );
                        continue;
                    }
                    if cache.mark_pending(vid.to_string()) {
                        to_fetch.push(vid.to_string());
                    }
                }
                cache.rev()
            };
            let fallback_thumb = if yt_playing && frame.is_none() {
                pb.video_id.as_deref().and_then(|vid| {
                    let img = thumbs_arc.lock().unwrap().get_image(vid);
                    (img.size().width > 0).then_some(img)
                })
            } else {
                None
            };

            for vid in to_fetch {
                let yt_svc = Arc::clone(youtube);
                let cache = Arc::clone(&thumbs_arc);
                let dirty = self.controller.ui_dirty.clone();
                self.controller.tokio_rt.spawn(async move {
                    let state = match fetch_and_decode_yt_thumb(&yt_svc, &vid).await {
                        Some(buf) => CachedThumbState::Ready(buf),
                        None => CachedThumbState::Failed(Instant::now()),
                    };
                    cache.lock().unwrap().insert_state(vid, state);
                    dirty.mark();
                });
            }

            let browse_sig = (
                category.clone(),
                results.clone(),
                thumb_rev,
            );
            let browse_rows = if st.last_browse_sig.as_ref() != Some(&browse_sig) {
                st.last_browse_sig = Some(browse_sig);
                let cache = thumbs_arc.lock().unwrap();
                Some((project_yt_rows(results.clone(), &cache), category.clone()))
            } else {
                None
            };

            let up_next_rows = if st.last_up_next_sig.as_ref()
                .is_none_or(|(rows, rev)| rows != up_next || *rev != thumb_rev)
            {
                st.last_up_next_sig = Some((up_next.clone(), thumb_rev));
                let cache = thumbs_arc.lock().unwrap();
                Some(project_yt_rows(up_next.clone(), &cache))
            } else {
                None
            };

            let pos_secs = pb.position_secs.min(i32::MAX as u64) as i32;
            let dur_secs = pb.duration_secs.min(i32::MAX as u64) as i32;
            let autoplay_next = pb.autoplay_next;
            let eos_countdown = pb.eos_countdown_secs.map(i32::from).unwrap_or(0);
            let ext_sig = (pos_secs, dur_secs, autoplay_next, eos_countdown);
            let ext_update = if st.last_ext_sig != Some(ext_sig) {
                st.last_ext_sig = Some(ext_sig);
                Some(ext_sig)
            } else {
                None
            };

            let yt_paused = pb.status == YouTubeStatus::Paused;
            let meta_sig = (
                pb.video_id.clone(),
                yt_paused,
                pb.position_secs,
                pb.duration_secs,
            );
            let meta_changed =
                yt_playing && (video_changed || st.last_meta_sig.as_ref() != Some(&meta_sig));
            let thumb_arrived =
                frame.is_none() && fallback_thumb.is_some() && st.last_thumb_rev != thumb_rev;
            st.last_meta_sig = if yt_playing { Some(meta_sig) } else { None };
            st.last_thumb_rev = thumb_rev;

            let stopped_now = !yt_playing && st.last_yt_playing;
            st.last_yt_playing = yt_playing || frame.is_some();

            (
                frame,
                fallback_thumb,
                browse_rows,
                up_next_rows,
                ext_update,
                meta_changed,
                video_changed,
                thumb_arrived,
                stopped_now,
            )
        });

        let (
            frame,
            fallback_thumb,
            browse_rows,
            up_next_rows,
            ext_update,
            meta_changed,
            video_changed,
            thumb_arrived,
            stopped_now,
        ) = sync_out;

        if let Some((rows, category)) = browse_rows {
            screen.set_youtube_browse(&rows, &category);
        }
        if let Some(rows) = up_next_rows {
            screen.set_youtube_up_next(&rows);
        }
        if let Some((pos_secs, dur_secs, autoplay_next, eos_countdown)) = ext_update {
            screen.set_youtube_playback_ext(
                pos_secs,
                dur_secs,
                Some(autoplay_next),
                eos_countdown,
            );
        }

        let yt_paused = pb.status == YouTubeStatus::Paused;
        let yt_progress = if pb.duration_secs > 0 {
            (pb.position_secs as f32 / pb.duration_secs as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        if video_changed {
            screen.clear_youtube_frame();
        }
        if let Some((img, _, _)) = frame {
            screen.set_youtube_playback(
                yt_playing,
                img,
                pb.title.as_deref().unwrap_or(""),
                pb.channel.as_deref().unwrap_or(""),
                &fmt_mmss(pb.position_secs),
                &fmt_optional_duration(pb.duration_secs),
                yt_progress,
                yt_paused,
            );
        } else if meta_changed || thumb_arrived {
            screen.set_youtube_playback(
                true,
                Image::default(),
                pb.title.as_deref().unwrap_or(""),
                pb.channel.as_deref().unwrap_or(""),
                &fmt_mmss(pb.position_secs),
                &fmt_optional_duration(pb.duration_secs),
                yt_progress,
                yt_paused,
            );
            if let Some(poster) = fallback_thumb {
                screen.set_youtube_poster(poster);
            }
        } else if stopped_now {
            screen.set_youtube_playback(
                false,
                Image::default(),
                "",
                "",
                "00:00",
                "00:00",
                0.0,
                false,
            );
        }
    }

    pub(super) fn project_youtube(&mut self, screen: &impl Screen) {
        let sampled_music_epoch = self
            .controller
            .runtime
            .ctx
            .music
            .ready_playback_session_epoch();
        let sampled_airplay_seq = {
            let ap = self.controller.airplay_music.lock().unwrap();
            ap.as_ref()
                .is_some_and(|s| s.is_audio_session())
                .then(|| self.controller.airplay_session_seq.load(Ordering::Acquire))
        };
        let mirror_seq_now = self.controller.airplay_mirror_seq();
        let mirror_managed_by_core = self.controller.airplay_mirror_managed_by_core();
        let sampled_mirror_seq = if mirror_seq_now != 0 {
            Some(mirror_seq_now)
        } else if screen.get_mirror_active() && !mirror_managed_by_core {
            Some(0)
        } else {
            None
        };
        let youtube = &self.controller.runtime.ctx.youtube;
        let (state, launch_rev, stop_rev) = youtube.playback_with_revisions();
        let stopped_by_control = stop_rev != self.last_youtube_stop_revision;
        if stopped_by_control {
            self.last_youtube_stop_revision = stop_rev;
            if matches!(state.status, YouTubeStatus::Idle | YouTubeStatus::Browsing) {
                self.controller
                    .stop_youtube_receiver_for_idle_revision(launch_rev, stop_rev);
            }
        }

        let just_launched = launch_rev != self.last_youtube_launch_revision;
        if just_launched {
            self.last_youtube_launch_revision = launch_rev;
            if state.status != YouTubeStatus::Idle {
                #[cfg(test)]
                if let Some(hook) = self.before_youtube_launch_teardown_hook.take() {
                    hook();
                }
                let mut teardown_applied = false;
                let mut closed_sound = false;
                let mut cleared_airplay_seq = None;
                youtube.with_playback_locked(|pb, cur_l, cur_s| {
                    if cur_l == launch_rev && cur_s == stop_rev && pb.status != YouTubeStatus::Idle {
                        teardown_applied = true;
                        closed_sound = self.controller.runtime.ctx.sounds.close().0;
                        if self.controller.runtime.ctx.ambient.state().active {
                            self.controller.runtime.ctx.ambient.stop();
                        }
                        if let Some(ep) = sampled_music_epoch {
                            self.controller
                                .runtime
                                .ctx
                                .music
                                .stop_local_if_epoch(ep);
                        }
                        if let Some(expected_ap_seq) = sampled_airplay_seq {
                            cleared_airplay_seq = self
                                .controller
                                .runtime
                                .ctx
                                .music
                                .clear_external_session_with(|| {
                                    let mut ap = self.controller.airplay_music.lock().unwrap();
                                    let cur_seq = self
                                        .controller
                                        .airplay_session_seq
                                        .load(Ordering::Acquire);
                                    if cur_seq == expected_ap_seq
                                        && ap.as_ref().is_some_and(|s| s.is_audio_session())
                                    {
                                        self.controller
                                            .airplay_cleared_seq
                                            .fetch_max(cur_seq, Ordering::AcqRel);
                                        *ap = None;
                                        Some(cur_seq)
                                    } else {
                                        None
                                    }
                                });
                        }
                    }
                });
                if teardown_applied {
                    *self.controller.active_lyrics.lock().unwrap() = None;
                    self.controller.mark_ui_dirty();
                    if closed_sound || self.controller.runtime.ctx.sounds.active().is_none() {
                        if self.sound.clear(&self.player) {
                            trim_allocator_heap();
                        }
                    }
                    self.last_local_music_active = false;
                    self.last_local_music_playing = false;
                    if let Some(seq) = cleared_airplay_seq {
                        let _ = self.core_tx.send(CoreEvent::Ui(
                            crate::core::UiEvent::AirPlayStopIfSeq(seq),
                        ));
                        self.last_airplay_audio_active = false;
                    }
                    if let Some(mirror_seq) = sampled_mirror_seq {
                        if mirror_seq != 0 {
                            let _ = self.core_tx.send(CoreEvent::Ui(
                                crate::core::UiEvent::MirrorStopIfSeq(mirror_seq),
                            ));
                        } else {
                            let _ = self
                                .core_tx
                                .send(CoreEvent::Ui(crate::core::UiEvent::MirrorStop));
                        }
                    }
                    #[cfg(feature = "qa")]
                    let skip_native_launch = self.qa.youtube_frame.is_some();
                    #[cfg(not(feature = "qa"))]
                    let skip_native_launch = false;
                    if !skip_native_launch
                        && state.viewer_backend == YouTubeViewerBackend::NativeGStreamer
                        && matches!(state.status, YouTubeStatus::Playing | YouTubeStatus::Paused)
                        && let Some(ref vid) = state.video_id
                    {
                        let yt_player = self
                            .controller
                            .ensure_youtube_player(Some(self.player.clone()));
                        let _ = yt_player.play_for_revisions_with_on_commit(
                            vid.clone(),
                            state.position_secs,
                            false,
                            launch_rev,
                            stop_rev,
                            || {
                                if let Some(ref srv) = *self.controller.dial.lock().unwrap() {
                                    srv.mark_youtube_running_for_revisions(vid, launch_rev, stop_rev);
                                }
                            },
                        );
                    }
                }
            }
        }
        #[cfg(feature = "qa")]
        if self.qa.youtube_frame.is_some() {
            let qa_active = matches!(
                youtube.playback_state().status,
                YouTubeStatus::Playing | YouTubeStatus::Paused
            );
            crate::ui::webview::qa_set_youtube_active(qa_active);
        }
        let receiver_active = crate::ui::webview::youtube_active();
        if self.last_youtube_webview_active
            && !receiver_active
            && !just_launched
            && !stopped_by_control
            && let Some(after_stop_rev) = self
                .controller
                .stop_youtube_receiver_if_inactive_for_revisions(launch_rev, stop_rev)
        {
            self.last_youtube_stop_revision = after_stop_rev;
        }
        let receiver_active = crate::ui::webview::youtube_active();
        self.last_youtube_webview_active = receiver_active;
        let dial = self.controller.dial.lock().unwrap();
        screen.set_youtube_receiver_available(true, dial.is_some());
        screen.set_youtube_receiver_active(receiver_active);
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
        if presentation_id == self.sound.presentation_id {
            if active.as_ref().is_some_and(|sound| sound.audio_stopped) {
                self.sound.stop_audio_only(&self.player);
                if let Some(id) = presentation_id {
                    let _ = self
                        .controller
                        .voice_sound_boundary
                        .compare_exchange(id, 0, Ordering::AcqRel, Ordering::Acquire);
                }
            }
            return;
        }
        self.sound.stop_active(&self.player);
        self.sound.presentation_id = presentation_id;
        self.sound.idle_since = None;

        let Some(active) = active else {
            if self.sound.clear(&self.player) {
                trim_allocator_heap();
            }
            return;
        };
        log::debug!(
            event = "sound_photo_framing",
            matte_hint = active.portrait_mode == "matte",
            off_center_x = active.focal_x != 0.5;
            "preparing full-screen focal crop"
        );
        let (clip_tx, clip_rx) = tokio::sync::oneshot::channel();
        let already_decoded = self
            .sound
            .image
            .as_ref()
            .is_some_and(|(path, img)| path == &active.visual_path && img.size().width > 0);
        let image_loading = if already_decoded {
            // Drop any slow in-flight decode from a superseded presentation (A -> B -> A race)
            // so B's delayed image decode can never overwrite A's restored artwork.
            self.sound.image_rx = None;
            false
        } else if let Some((rx_id, pending_path, _)) = &mut self.sound.image_rx
            && *pending_path == active.visual_path
        {
            *rx_id = active.presentation_id;
            true
        } else {
            let (tx, rx) = tokio::sync::oneshot::channel();
            self.sound.image_rx = Some((active.presentation_id, active.visual_path.clone(), rx));
            let path = active.visual_path.clone();
            self.controller.tokio_handle().spawn_blocking(move || {
                let _ = tx.send(decode_pack_image(Path::new(&path), SOUND_ARTWORK_BOUNDS));
            });
            true
        };
        if active.audio_stopped {
            self.sound.phase = if image_loading {
                SoundPlaybackPhase::Loading {
                    clip: None,
                    clip_rx: None,
                    image_loading: true,
                }
            } else {
                SoundPlaybackPhase::Settled
            };
        } else {
            self.sound.phase = SoundPlaybackPhase::Loading {
                clip: None,
                clip_rx: Some(clip_rx),
                image_loading,
            };
            self.controller.tokio_handle().spawn_blocking(move || {
                let clip = super::recording::load(Path::new(&active.audio_path))
                    .map(|c| c.with_max_duration(SOUND_PACK_HARD_MAX_DURATION))
                    .map_err(|err| log::warn!("Sound Pack audio could not be loaded: {err}"))
                    .ok();
                let _ = clip_tx.send(clip);
            });
        }
    }

    pub(super) fn poll_sound(
        &mut self,
        screen: &impl Screen,
        phase: crate::core::Phase,
        now: Instant,
    ) {
        // A newer Stop or presentation can arrive between projected frames.
        let active_pres = self
            .controller
            .runtime()
            .ctx
            .sounds
            .active()
            .filter(|sound| sound.playing);
        let active = active_pres.as_ref().map(|sound| sound.presentation_id);
        let has_ambient_bed = active_pres
            .as_ref()
            .is_some_and(|sound| sound.ambient_bed.is_some());
        if active.is_none() {
            self.sound.idle_since = None;
        } else {
            let busy = self.sound.is_busy(active, &self.player);
            let hold = self.controller.overlay_has_activity(
                phase,
                &mut self.sound.activity_seq,
                busy,
                "sounds.create",
            );
            let since = self.sound.idle_since.get_or_insert(now);
            if hold {
                *since = now;
            } else if now.duration_since(*since) >= super::driver::SOUND_OVERLAY_IDLE_RETURN {
                self.controller.runtime.ctx.sounds.close();
                if has_ambient_bed {
                    let _ = self.controller.runtime.ctx.ambient.stop();
                }
                self.restore_sound_media_ducking();
                self.sync_clock_app();
                screen.clear_sounds_fullbleed();
                screen.set_page("home");
                self.prepare_sound();
                self.controller.mark_ui_dirty();
                return;
            }
        }
        self.play_sound_when_quiet(active, Instant::now());
        // Multi-layer MixBus Audio Director: duck continuous ambient bed on AudioRail::Media
        // by -10 dB (0.3162) via the orthogonal `media_duck_gain` multiplier while foreground
        // Sound Pack SFX plays on AudioRail::Earcon, preserving volume/sleep-fade rail gains.
        let should_duck_media = has_ambient_bed && self.sound.is_playing(&self.player);
        if should_duck_media && !self.sound_ducked_media_rail {
            const AMBIENT_BED_DUCK_GAIN: f32 = 0.316_227_76;
            self.player.set_media_duck_gain(AMBIENT_BED_DUCK_GAIN);
            self.sound_ducked_media_rail = true;
        } else if !should_duck_media && self.sound_ducked_media_rail {
            self.restore_sound_media_ducking();
        }
    }

    fn restore_sound_media_ducking(&mut self) {
        if self.sound_ducked_media_rail {
            self.player.set_media_duck_gain(1.0);
            self.sound_ducked_media_rail = false;
        }
    }

    fn play_sound_when_quiet(&mut self, active: Option<u64>, now: Instant) {
        if active != self.sound.presentation_id {
            return;
        }
        if let SoundPlaybackPhase::Playing { source, .. } = self.sound.phase
            && !self.player.is_active(source)
        {
            self.sound.phase = SoundPlaybackPhase::Settled;
            if let Some(id) = self.sound.presentation_id {
                self.controller.runtime.ctx.sounds.stop_audio_for_presentation(id);
            }
        }
        let boundary = self.controller.voice_sound_boundary.load(Ordering::Acquire);
        let voice_sound = boundary != 0 && Some(boundary) == active;
        if self.controller.is_voice_speaking() && !voice_sound {
            match &mut self.sound.phase {
                SoundPlaybackPhase::WaitingForQuiet { quiet_since, .. } => {
                    *quiet_since = None;
                }
                SoundPlaybackPhase::Playing {
                    source,
                    in_voice: false,
                } => {
                    let source = *source;
                    self.player.stop(source);
                    self.sound.phase = SoundPlaybackPhase::Settled;
                    if let Some(id) = self.sound.presentation_id {
                        self.controller.runtime.ctx.sounds.stop_audio_for_presentation(id);
                    }
                }
                _ => {}
            }
            if boundary != 0
                && self
                    .controller
                    .voice_sound_boundary
                    .compare_exchange(boundary, 0, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            {
                let _ = self.core_tx.send(CoreEvent::QuackVoiceResumeListening);
            }
            return;
        }
        match &mut self.sound.phase {
            SoundPlaybackPhase::Idle | SoundPlaybackPhase::Loading { .. } => {}
            SoundPlaybackPhase::Settled => {
                if boundary != 0
                    && self
                        .controller
                        .voice_sound_boundary
                        .compare_exchange(boundary, 0, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                {
                    let _ = self.core_tx.send(CoreEvent::QuackVoiceResumeListening);
                }
            }
            SoundPlaybackPhase::WaitingForQuiet { quiet_since, .. } => {
                // Only the matching voice boundary confirms the lead-in has drained.
                let gap = Duration::from_millis(if voice_sound { 60 } else { 150 });
                if now.saturating_duration_since(*quiet_since.get_or_insert(now)) >= gap {
                    if voice_sound
                        && self
                            .controller
                            .voice_sound_boundary
                            .compare_exchange(boundary, 0, Ordering::AcqRel, Ordering::Acquire)
                            .is_err()
                    {
                        return;
                    }
                    let SoundPlaybackPhase::WaitingForQuiet { clip, .. } =
                        std::mem::replace(&mut self.sound.phase, SoundPlaybackPhase::Settled)
                    else {
                        unreachable!();
                    };
                    let source = self.player.play(&clip);
                    self.sound.phase = SoundPlaybackPhase::Playing {
                        source,
                        in_voice: voice_sound,
                    };
                    let _ = self.core_tx.send(CoreEvent::QuackSoundStarted(source));
                }
            }
            SoundPlaybackPhase::Playing { source, .. } => {
                if !self.player.is_active(*source) {
                    self.sound.phase = SoundPlaybackPhase::Settled;
                    if let Some(id) = self.sound.presentation_id {
                        self.controller.runtime.ctx.sounds.stop_audio_for_presentation(id);
                    }
                }
            }
        }
    }
}

pub(super) fn trim_allocator_heap() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    unsafe {
        let _ = libc::malloc_trim(0);
    }
}

const SOUND_THUMB_SIZE: (u32, u32) = (360, 225);
const SOUND_THUMB_LIMIT: usize = 48;
const SOUND_THUMB_PAGE: usize = 6;

/// At most 48 decoded RGBA thumbnails (14.84 MiB at native tile resolution).
/// The front of the deque contains the least recently used thumbnail.
#[derive(Default)]
pub(super) struct SoundThumbCache {
    entries: std::collections::VecDeque<(String, Image)>,
}

impl SoundThumbCache {
    pub(super) fn insert(&mut self, id: String, image: Image) {
        self.remove(&id);
        if self.entries.len() == SOUND_THUMB_LIMIT {
            self.entries.pop_front();
        }
        self.entries.push_back((id, image));
    }

    fn remove(&mut self, id: &str) -> Option<(String, Image)> {
        let index = self.entries.iter().position(|(key, _)| key == id)?;
        self.entries.remove(index)
    }

    fn get(&mut self, id: &str) -> Option<&Image> {
        let entry = self.remove(id)?;
        self.entries.push_back(entry);
        self.entries.back().map(|(_, image)| image)
    }

    fn image(&self, id: &str) -> Image {
        self.entries.iter().find(|(key, _)| key == id)
            .map(|(_, image)| image.clone())
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub(super) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

fn sound_thumbnail_priority(count: usize, first_visible: usize) -> impl Iterator<Item = usize> {
    let first = if first_visible < count { first_visible } else { 0 };
    (first..count).chain((0..first).rev())
}

/// The first gallery image mirrors visual_path, including its per-photo framing.
fn sound_cover_framing(pack: &SoundPackEntry) -> ([f32; 2], String) {
    use quack_agent::state::{default_portrait_mode, normalize_portrait_mode, normalize_sound_focal};
    match pack.images.first() {
        Some(photo) => (
            normalize_sound_focal(Some([photo.focal_x, photo.focal_y])),
            normalize_portrait_mode(&photo.portrait_mode),
        ),
        None => (normalize_sound_focal(pack.focal), default_portrait_mode()),
    }
}

fn sound_thumbnail_for_pack(pack: &SoundPackEntry, packs_dir: &Path) -> Option<DecodedRgba> {
    let dir = packs_dir.join(&pack.id);
    let candidates = [
        dir.join("thumb.webp"),
        dir.join("thumb.png"),
        dir.join("thumb.jpg"),
        PathBuf::from(&pack.visual_path),
    ];
    choose_sound_thumbnail(&candidates)
}

/// Keep a bounded queue and wake the UI after each batch or a single first-row image.
fn stream_sound_thumbnails(
    packs: Vec<SoundPackEntry>,
    packs_dir: &Path,
    tx: &tokio::sync::mpsc::Sender<Vec<(String, DecodedRgba)>>,
    ui_dirty: &UiDirtyWake,
) {
    let mut batch = Vec::with_capacity(SOUND_THUMB_PAGE);
    for (index, pack) in packs.into_iter().enumerate() {
        if tx.is_closed() {
            return;
        }
        if let Some(image) = sound_thumbnail_for_pack(&pack, packs_dir) {
            batch.push((pack.id, image));
        }
        if !batch.is_empty() && (index < SOUND_THUMB_PAGE || batch.len() == SOUND_THUMB_PAGE) {
            if tx.blocking_send(std::mem::take(&mut batch)).is_err() {
                return;
            }
            ui_dirty.mark();
        }
    }
    if !batch.is_empty() && tx.blocking_send(batch).is_ok() {
        ui_dirty.mark();
    }
}

#[cfg(test)]
mod sound_thumbnail_tests {
    use super::*;

    #[test]
    fn retained_thumbnails_evict_the_least_recently_used_entry() {
        let mut cache = SoundThumbCache::default();
        for id in 0..SOUND_THUMB_LIMIT {
            cache.insert(id.to_string(), Image::default());
        }
        assert!(cache.get("0").is_some());
        cache.insert("next".into(), Image::default());
        assert!(cache.get("0").is_some());
        assert!(cache.get("1").is_none());
        assert!(cache.get("next").is_some());
        assert_eq!(cache.entries.len(), SOUND_THUMB_LIMIT);
    }

    #[test]
    fn library_uses_cover_photo_framing_and_falls_back_for_legacy_packs() {
        let mut pack = SoundPackEntry::default();
        let mut cover = quack_agent::state::SoundImage::new("one", "cover.webp");
        cover.focal_x = 0.29;
        cover.focal_y = 0.62;
        cover.portrait_mode = "matte".into();
        pack.images.push(cover);
        pack.images.push(quack_agent::state::SoundImage::new("two", "next.webp"));
        assert_eq!(sound_cover_framing(&pack), ([0.29, 0.62], "matte".into()));
        pack.focal = Some([1.2, 0.3]);
        assert_eq!(sound_cover_framing(&pack), ([0.29, 0.62], "matte".into()));
        pack.images.clear();
        assert_eq!(sound_cover_framing(&pack), ([1.0, 0.3], "cover".into()));
    }

    #[test]
    fn thumbnails_preserve_both_edges_without_enlarging_small_images() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("source.png");
        let tall = image::RgbaImage::from_fn(360, 450, |_, y| {
            if y < 225 { image::Rgba([255, 0, 0, 255]) } else { image::Rgba([0, 0, 255, 255]) }
        });
        tall.save(&path).unwrap();
        let thumb = choose_sound_thumbnail(std::slice::from_ref(&path)).unwrap();
        assert_eq!((thumb.width, thumb.height), (180, 225));
        assert_eq!(&thumb.pixels[..4], &[255, 0, 0, 255]);
        assert_eq!(&thumb.pixels[thumb.pixels.len() - 4..], &[0, 0, 255, 255]);

        image::RgbaImage::new(200, 125).save(&path).unwrap();
        let small = choose_sound_thumbnail(std::slice::from_ref(&path)).unwrap();
        assert_eq!((small.width, small.height), (200, 125));
        let visual = folder.path().join("full.png");
        tall.save(&visual).unwrap();
        let preferred = choose_sound_thumbnail(&[path, visual]).unwrap();
        assert_eq!((preferred.width, preferred.height), (180, 225));
    }

    #[test]
    fn visible_sorted_rows_precede_the_rest_after_a_scroll() {
        assert_eq!(
            sound_thumbnail_priority(15, 6).collect::<Vec<_>>(),
            vec![6, 7, 8, 9, 10, 11, 12, 13, 14, 5, 4, 3, 2, 1, 0]
        );
        assert_eq!(sound_thumbnail_priority(4, 9).collect::<Vec<_>>(), vec![0, 1, 2, 3]);
    }
}

pub(super) fn is_sound_library_page(page: &str) -> bool {
    matches!(page, "sounds-library" | "quack-sounds")
}

pub(super) type PacksDirFingerprint = (
    Option<std::time::SystemTime>,
    Option<std::time::SystemTime>,
    u64,
);

pub(super) fn packs_dir_fingerprint(packs_dir: &Path) -> Option<PacksDirFingerprint> {
    let dir_mtime = std::fs::metadata(packs_dir).ok()?.modified().ok();
    let stamp_meta = std::fs::metadata(
        packs_dir.join(quack_agent::stock_packs::STOCK_PACKS_STAMP_FILE),
    )
    .ok();
    let stamp_mtime = stamp_meta.as_ref().and_then(|m| m.modified().ok());
    let stamp_len = stamp_meta.map_or(0, |m| m.len());
    Some((dir_mtime, stamp_mtime, stamp_len))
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

/// Re-scans `packs_dir` off the UI thread only when the directory or stock-sync stamp changes.
/// Returns `true` when the pack catalog revision increased (new/updated packs discovered).
pub(super) fn resync_local_sound_packs_if_changed(
    packs_dir: &Path,
    runtime: &QuackRuntime,
    last_fp: &mut Option<PacksDirFingerprint>,
) -> bool {
    let current = packs_dir_fingerprint(packs_dir);
    if current.is_none() || current == *last_fp {
        return false;
    }
    *last_fp = current;
    let before = runtime.ctx.sounds.packs_revision();
    discover_local_sound_packs(packs_dir, runtime);
    runtime.ctx.sounds.packs_revision() != before
}

pub(super) fn fmt_mmss(secs: u64) -> String {
    let mins = secs / 60;
    let rem = secs % 60;
    format!("{mins:02}:{rem:02}")
}

pub(super) fn fmt_optional_duration(secs: u64) -> String {
    if secs > 0 {
        fmt_mmss(secs)
    } else {
        String::new()
    }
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

fn choose_sound_thumbnail(candidates: &[PathBuf]) -> Option<DecodedRgba> {
    // Home and the grid have different aspect ratios. Let the final card crop
    // once, in the same coordinate space as the full-resolution replacement.
    let mut small = None;
    for path in candidates {
        if let Some(image) = decode_pack_image(path, SOUND_THUMB_SIZE) {
            if image.width == SOUND_THUMB_SIZE.0 || image.height == SOUND_THUMB_SIZE.1 {
                return Some(image);
            }
            small.get_or_insert(image);
        }
    }
    small
}

pub(super) fn decode_focused_image(
    path: &Path,
    (target_w, target_h): (u32, u32),
    focal: [f32; 2],
) -> Option<DecodedRgba> {
    let image = read_pack_image(path)?;
    let (width, height) = (image.width(), image.height());
    let crop_w = width.min((height as u64 * target_w as u64 / target_h as u64) as u32).max(1);
    let crop_h = height.min((width as u64 * target_h as u64 / target_w as u64) as u32).max(1);
    let origin = |size: u32, crop: u32, focus: f32| {
        (size as f32 * focus - crop as f32 / 2.0).round().clamp(0.0, (size - crop) as f32) as u32
    };
    let crop = image.crop_imm(
        origin(width, crop_w, focal[0]),
        origin(height, crop_h, focal[1]),
        crop_w,
        crop_h,
    );
    Some(pack_image_rgba(crop, (target_w, target_h)))
}

pub(super) fn decode_pack_image(path: &Path, size: (u32, u32)) -> Option<DecodedRgba> {
    Some(pack_image_rgba(read_pack_image(path)?, size))
}

fn read_pack_image(path: &Path) -> Option<image::DynamicImage> {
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
    decoder.decode().ok()
}

fn pack_image_rgba(image: image::DynamicImage, (width, height): (u32, u32)) -> DecodedRgba {
    let rgba = if image.width() > width || image.height() > height {
        image.thumbnail(width, height).into_rgba8()
    } else {
        image.into_rgba8()
    };
    let (width, height) = rgba.dimensions();
    DecodedRgba {
        width,
        height,
        pixels: rgba.into_raw(),
    }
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

/// Generates a deterministic 16:9 gradient thumbnail for offline QA fixture IDs (`qk*`).
#[cfg(feature = "qa")]
fn make_qa_youtube_thumb(video_id: &str) -> slint::SharedPixelBuffer<slint::Rgba8Pixel> {
    const W: u32 = 320;
    const H: u32 = 180;
    let hash = video_id.bytes().fold(0x811c_9dc5_u32, |acc, b| {
        acc.wrapping_mul(0x0100_0193) ^ u32::from(b)
    });
    const PALETTES: [([u8; 3], [u8; 3]); 6] = [
        ([28, 72, 138], [84, 152, 224]),
        ([112, 42, 92], [214, 96, 128]),
        ([26, 94, 78], [66, 178, 132]),
        ([124, 68, 28], [224, 148, 62]),
        ([54, 52, 124], [128, 108, 212]),
        ([88, 38, 42], [192, 88, 74]),
    ];
    let (c0, c1) = PALETTES[(hash as usize) % PALETTES.len()];
    let cx = W as i32 / 2;
    let cy = H as i32 / 2;
    let mut buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(W, H);
    let pixels = buf.make_mut_slice();
    for y in 0..H {
        let fy = (y * 256 / H) as u32;
        for x in 0..W {
            let fx = (x * 256 / W) as u32;
            let mix = (fx + fy) / 2;
            let mut r = ((u32::from(c0[0]) * (256 - mix) + u32::from(c1[0]) * mix) >> 8) as u8;
            let mut g = ((u32::from(c0[1]) * (256 - mix) + u32::from(c1[1]) * mix) >> 8) as u8;
            let mut b = ((u32::from(c0[2]) * (256 - mix) + u32::from(c1[2]) * mix) >> 8) as u8;
            let dx = x as i32 - cx;
            let dy = y as i32 - cy;
            let dist_sq = dx * dx + dy * dy;
            if dist_sq <= 24 * 24 {
                // Dark translucent disc with centered white play triangle.
                let in_tri = dx >= -7 && dx <= 11 && dy.abs() * 18 <= (11 - dx) * 11;
                if in_tri {
                    r = 248;
                    g = 244;
                    b = 238;
                } else {
                    r = r / 3 + 12;
                    g = g / 3 + 12;
                    b = b / 3 + 16;
                }
            }
            pixels[(y * W + x) as usize] = slint::Rgba8Pixel { r, g, b, a: 255 };
        }
    }
    buf
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sound_pack_cap_preserves_a_natural_tail_and_bounds_long_clips() {
        let natural = Clip::silence(5_500);
        assert!(Arc::ptr_eq(
            &natural,
            &natural.with_max_duration(SOUND_PACK_HARD_MAX_DURATION)
        ));
        let limited = Clip::silence(6_500).with_max_duration(SOUND_PACK_HARD_MAX_DURATION);
        assert_eq!(limited.duration(), Duration::from_secs(6));
    }

    #[cfg(feature = "qa")]
    #[test]
    fn only_the_drained_voice_presentation_gets_the_short_gap() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        cfg.audio.backend = "null".into();
        let runtime = QuackRuntimeConfig::new(dir.path().to_path_buf());
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(runtime)).unwrap();
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let mut driver =
            QuackUiDriver::new(Arc::clone(&controller), Player::headless(48_000), core_tx);
        let active = Some(42);
        driver.sound.presentation_id = active;
        let now = Instant::now();
        for (boundary, gap_ms) in [(0, 150), (41, 150), (42, 60)] {
            driver.sound.phase = SoundPlaybackPhase::WaitingForQuiet {
                clip: Clip::silence(500),
                quiet_since: None,
            };
            controller.voice_speaking.store(true, Ordering::Release);
            driver.play_sound_when_quiet(active, now - Duration::from_secs(1));
            assert!(driver.sound.active_source().is_none());
            controller
                .voice_sound_boundary
                .store(boundary, Ordering::Release);
            controller
                .voice_speaking
                .store(boundary == 42, Ordering::Release);
            driver.play_sound_when_quiet(active, now);
            driver.play_sound_when_quiet(active, now + Duration::from_millis(gap_ms - 1));
            assert!(driver.sound.active_source().is_none());
            driver.play_sound_when_quiet(active, now + Duration::from_millis(gap_ms));
            assert!(matches!(driver.sound.phase,
                SoundPlaybackPhase::Playing { in_voice, .. } if in_voice == (boundary == 42)));
            assert_eq!(
                controller.voice_sound_boundary.load(Ordering::Acquire),
                if boundary == 42 { 0 } else { boundary }
            );
            driver.sound.stop_active(&driver.player);
        }
    }

    #[test]
    fn resync_local_sound_packs_hot_discovers_background_synced_packs() {
        let dir = tempfile::tempdir().unwrap();
        let packs_dir = dir.path().join("packs");
        std::fs::create_dir_all(&packs_dir).unwrap();
        let runtime = QuackRuntime::new(quack_agent::tools::QuackRuntimeConfig::new(
            dir.path().join("state"),
        ))
        .unwrap();

        let mut last_fp = packs_dir_fingerprint(&packs_dir);
        discover_local_sound_packs(&packs_dir, &runtime);
        assert!(!runtime
            .ctx
            .sounds
            .list_packs()
            .iter()
            .any(|pack| pack.id == "owl_hot_sync"));
        assert!(!resync_local_sound_packs_if_changed(
            &packs_dir,
            &runtime,
            &mut last_fp
        ));

        // Simulate `quack-sound-packs.service` installing a pack and writing the sync stamp
        // asynchronously after `quack.service` has already started.
        let pack_dir = packs_dir.join("owl_hot_sync");
        std::fs::create_dir_all(pack_dir.join("photos")).unwrap();
        std::fs::create_dir_all(pack_dir.join("takes")).unwrap();
        std::fs::write(pack_dir.join("photos/photo_1.webp"), b"RIFF0000WEBP").unwrap();
        std::fs::write(pack_dir.join("takes/take_1.ogg"), b"OggS").unwrap();
        std::fs::write(
            pack_dir.join("pack.toml"),
            r#"
schema_version = 2
canonical_id = "owl_hot_sync"
category = "nature"

[titles]
en = "Owl Hot Sync"

[[photos]]
file = "photos/photo_1.webp"

[[takes]]
file = "takes/take_1.ogg"
duration_ms = 1200
"#,
        )
        .unwrap();
        std::fs::write(
            packs_dir.join(quack_agent::stock_packs::STOCK_PACKS_STAMP_FILE),
            r#"{"version":"v2.5","sha256":"abc","pack_count":1,"synced_at":"2026-12-01T00:00:00Z"}"#,
        )
        .unwrap();

        assert!(resync_local_sound_packs_if_changed(
            &packs_dir,
            &runtime,
            &mut last_fp
        ));
        assert!(runtime
            .ctx
            .sounds
            .list_packs()
            .iter()
            .any(|pack| pack.id == "owl_hot_sync"));
        // Subsequent poll with unchanged stamp/dir must be a zero-scan no-op.
        assert!(!resync_local_sound_packs_if_changed(
            &packs_dir,
            &runtime,
            &mut last_fp
        ));
    }

    #[cfg(feature = "fbdev")]
    #[test]
    fn airplay_lyrics_strict_sync_and_duration_arrival_refetch() {
        use crate::airplay::{Event, NowPlaying, apply};
        use crate::ui::renderer::{Kind, prepare_fb};
        use quack_agent::lyrics::{LyricLine, LyricWindow, SyncedLyrics, active_lyric_window};

        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        cfg.audio.backend = "null".into();
        let mut rt_cfg = QuackRuntimeConfig::new(dir.path().to_path_buf());
        rt_cfg.allow_media_fixtures = true;
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();
        let audio = audio::Audio::start(&cfg.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, _) = std::sync::mpsc::channel();
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let mut driver = QuackUiDriver::new(Arc::clone(&controller), audio.player(), core_tx);

        // 1. AirPlay starts with Title/Artist before @hc progress (duration_secs = None, position = None).
        let mut ap = NowPlaying::default();
        ap.source = "Phone".into();
        ap.playing = true;
        apply(&mut ap, &Event::Title("Song One".into()));
        apply(&mut ap, &Event::Artist("Artist A".into()));
        controller.set_airplay_music(Some(ap.clone()));
        driver.project_music(&prepared.screen);
        assert_eq!(driver.last_lyrics_duration_secs, None);
        assert!(controller.active_lyrics.lock().unwrap().is_none());
        assert!(!prepared.screen.get_music_lyrics_open());

        // Inject static plain_text via music_lyrics_rx while position is None -> MUST be accepted
        // with synced == false, ZERO fake scrolling, and lyrics drawer staying closed by default!
        let (tx_plain, rx_plain) = tokio::sync::oneshot::channel();
        tx_plain
            .send(Some(SyncedLyrics {
                synced: false,
                duration_secs: None,
                lines: Vec::new(),
                plain_text: Some("Unsynced line\nSecond line".into()),
            }))
            .unwrap();
        driver.music_lyrics_rx = Some(rx_plain);
        driver.project_music(&prepared.screen);
        {
            let guard = controller.active_lyrics.lock().unwrap();
            let active = guard
                .as_ref()
                .expect("static plain_text lyrics must be accepted even when position is None");
            assert!(!active.lyrics.synced);
            assert!(active.lyrics.lines.is_empty());
            assert_eq!(
                active.lyrics.plain_text.as_deref(),
                Some("Unsynced line\nSecond line")
            );
            assert_eq!(
                active_lyric_window(&active.lyrics.lines, 12_000),
                LyricWindow::default(),
                "static plain lyrics must never auto-scroll"
            );
        }
        assert!(
            !prepared.screen.get_music_lyrics_open(),
            "music_lyrics_open must remain closed by default when lyrics arrive"
        );

        // Empty unsynced payload without plain_text is rejected cleanly.
        let (tx_empty_plain, rx_empty_plain) = tokio::sync::oneshot::channel();
        tx_empty_plain
            .send(Some(SyncedLyrics {
                synced: false,
                duration_secs: None,
                lines: vec![LyricLine {
                    at_ms: 0,
                    text: "Legacy zero-timed line".into(),
                }],
                plain_text: None,
            }))
            .unwrap();
        driver.music_lyrics_rx = Some(rx_empty_plain);
        driver.project_music(&prepared.screen);
        assert!(controller.active_lyrics.lock().unwrap().is_none());

        // Synced lyrics must NOT populate active_lyrics while position is None (prevents fake 0ms).
        let (tx_synced_nopos, rx_synced_nopos) = tokio::sync::oneshot::channel();
        tx_synced_nopos
            .send(Some(SyncedLyrics {
                synced: true,
                duration_secs: Some(150),
                lines: vec![LyricLine {
                    at_ms: 5_000,
                    text: "Synced line".into(),
                }],
                plain_text: None,
            }))
            .unwrap();
        driver.music_lyrics_rx = Some(rx_synced_nopos);
        driver.project_music(&prepared.screen);
        assert!(controller.active_lyrics.lock().unwrap().is_none());

        // 2. Simulate synced lyrics with mismatched duration (150s) stored once position arrives,
        //    then @hc progress arrives with 210s (delta 60s > MAX_SYNCED_DURATION_DELTA_SECS = 25s)
        //    -> clears stale mismatched lyrics & re-fetches!
        *controller.active_lyrics.lock().unwrap() = Some(ActiveLyricsState {
            lyrics: SyncedLyrics {
                synced: true,
                duration_secs: Some(150),
                lines: vec![LyricLine {
                    at_ms: 5_000,
                    text: "Wrong cut".into(),
                }],
                plain_text: None,
            },
            position_ms: 1_000,
        });
        apply(
            &mut ap,
            &Event::Progress {
                start: 100,
                position: 44_100,
                duration: 210 * 44_100,
            },
        );
        controller.set_airplay_music(Some(ap));
        driver.project_music(&prepared.screen);
        assert_eq!(driver.last_lyrics_duration_secs, Some(210));
        assert!(
            controller.active_lyrics.lock().unwrap().is_none(),
            "stale >25s mismatched lyrics must be cleared immediately on duration arrival"
        );
        assert!(
            driver.music_lyrics_rx.is_some(),
            "duration arrival must trigger a fresh LRCLIB lookup"
        );
        assert!(
            !prepared.screen.get_music_lyrics_open(),
            "music_lyrics_open must stay closed by default"
        );
    }

    #[test]
    fn youtube_video_id_validation_rejects_ssrf_and_traversal() {
        assert!(is_valid_youtube_video_id("dQw4w9WgXcQ"));
        assert!(is_valid_youtube_video_id("a_b-C123456"));
        assert!(!is_valid_youtube_video_id(""));
        assert!(!is_valid_youtube_video_id("../x"));
        assert!(!is_valid_youtube_video_id("../../etc/p"));
        assert!(!is_valid_youtube_video_id("short"));
        assert!(!is_valid_youtube_video_id("too_long_1234"));
        assert!(!is_valid_youtube_video_id("abc/defghij"));
        assert!(!is_valid_youtube_video_id("abc?defghij"));
        assert!(!is_valid_youtube_video_id("abc defghij"));
    }

    #[test]
    fn youtube_thumb_cache_evicts_oldest_at_48_entries() {
        let mut cache = YouTubeThumbCache::default();
        for i in 0..MAX_YT_THUMBS {
            let id = format!("vid{:08}", i);
            assert!(is_valid_youtube_video_id(&id));
            assert!(cache.mark_pending(id.clone()));
            cache.insert_state(
                id,
                CachedThumbState::Ready(slint::SharedPixelBuffer::new(4, 4)),
            );
        }
        assert_eq!(cache.len(), MAX_YT_THUMBS);
        assert!(cache.contains("vid00000000"));

        // Touching vid00000000 promotes it so vid00000001 becomes oldest and is evicted.
        cache.insert_state("vid00000000".into(), CachedThumbState::Failed(Instant::now()));
        assert!(cache.mark_pending("vid99999999".into()));
        assert_eq!(cache.len(), MAX_YT_THUMBS);
        assert!(cache.contains("vid00000000"));
        assert!(!cache.contains("vid00000001"));
        assert!(cache.contains("vid99999999"));

        let failed_id = "vid00000000";
        assert!(!cache.mark_pending(failed_id.into()));
        cache.insert_state(failed_id.into(), CachedThumbState::Failed(Instant::now() - Duration::from_secs(31)));
        assert!(cache.mark_pending(failed_id.into()));
        assert!(!cache.mark_pending(failed_id.into()));
        assert_eq!(cache.len(), MAX_YT_THUMBS);
    }

    #[cfg(feature = "fbdev")]
    #[test]
    fn airplay_auto_opens_page_on_fresh_session_and_respects_blocked_pages() {
        use crate::airplay::{Event, NowPlaying, apply};
        use crate::ui::renderer::{Kind, prepare_fb};

        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        cfg.audio.backend = "null".into();
        let mut rt_cfg = QuackRuntimeConfig::new(dir.path().to_path_buf());
        rt_cfg.allow_media_fixtures = true;
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();
        let audio = audio::Audio::start(&cfg.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, _) = std::sync::mpsc::channel();
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let mut driver = QuackUiDriver::new(Arc::clone(&controller), audio.player(), core_tx);

        // 1. Fresh AirPlay audio session closes active screensaver and navigates to "airplay".
        prepared.screen.set_screensaver_active(true);
        prepared.screen.set_page("home".into());
        let mut ap = NowPlaying::default();
        ap.source = "Phone".into();
        ap.playing = true;
        apply(&mut ap, &Event::Title("Song".into()));
        controller.set_airplay_music(Some(ap.clone()));
        driver.project_music(&prepared.screen);
        assert!(!prepared.screen.get_quack_screensaver_active());
        assert_eq!(prepared.screen.get_page(), "airplay");

        // 2. Navigating Back to "home" while AirPlay keeps playing does NOT re-open "airplay".
        prepared.screen.set_page("home".into());
        driver.project_music(&prepared.screen);
        assert_eq!(prepared.screen.get_page(), "home");

        // 3. Starting AirPlay while on a blocked page ("setup") or ringing does NOT hijack page.
        controller.set_airplay_music(None);
        driver.project_music(&prepared.screen);
        prepared.screen.set_page("setup".into());
        controller.set_airplay_music(Some(ap));
        driver.project_music(&prepared.screen);
        assert_eq!(prepared.screen.get_page(), "setup");
    }

    #[test]
    fn yt_rows_omit_unknown_zero_duration_pill() {
        assert_eq!(fmt_optional_duration(0), "");
        assert_eq!(fmt_optional_duration(134), "02:14");
        let cache = YouTubeThumbCache::default();
        let rows = project_yt_rows(
            vec![
                quack_agent::youtube::YouTubeVideo {
                    category: "Video".into(),
                    video_id: "dQw4w9WgXcQ".into(),
                    title: "Unknown length".into(),
                    channel: "Channel".into(),
                    channel_id: None,
                    duration_secs: 0,
                    thumb_url: String::new(),
                },
                quack_agent::youtube::YouTubeVideo {
                    category: "Video".into(),
                    video_id: "9bZkp7q19f0".into(),
                    title: "Known length".into(),
                    channel: "Channel".into(),
                    channel_id: None,
                    duration_secs: 134,
                    thumb_url: String::new(),
                },
            ],
            &cache,
        );
        assert_eq!(rows[0].duration, "");
        assert_eq!(rows[1].duration, "02:14");
    }

    #[cfg(feature = "fbdev")]
    #[test]
    fn ambient_and_sound_pack_preempt_active_airplay_mirror_and_lounge_stops_ambient() {
        use crate::ui::renderer::{Kind, prepare_fb};
        use quack_agent::state::SoundPackEntry;

        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.paths.state_dir = dir.path().display().to_string();
        cfg.audio.backend = "null".into();
        let mut rt_cfg = QuackRuntimeConfig::new(dir.path().to_path_buf());
        rt_cfg.allow_media_fixtures = true;
        let controller =
            QuackApplianceController::from_config_with_override(&cfg, Some(rt_cfg)).unwrap();
        let audio = audio::Audio::start(&cfg.audio_config(), Box::new(|_| {})).unwrap();
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let prepared = prepare_fb(Kind::Headless, Path::new(""), 0).unwrap();
        let mut driver = QuackUiDriver::new(Arc::clone(&controller), audio.player(), core_tx);

        // 1. AirPlay video/mirror active -> starting Ambient must emit MirrorStopIfSeq(seq).
        controller.set_airplay_mirror_seq(7);
        driver.project_music(&prepared.screen);
        let _ = core_rx.try_iter().count();

        let _ = controller
            .runtime
            .ctx
            .ambient
            .start("rain", None, false, 1_000)
            .unwrap();
        driver.project_music(&prepared.screen);
        let events: Vec<_> = core_rx.try_iter().collect();
        assert!(
            events
                .iter()
                .any(|ev| matches!(ev, CoreEvent::Ui(crate::core::UiEvent::MirrorStopIfSeq(7)))),
            "starting Ambient must stop active AirPlay mirror session 7"
        );

        // 2. YouTube Lounge/DIAL competing-media callback must stop active Ambient immediately.
        assert!(controller.runtime.ctx.ambient.state().active);
        let stop_cb = controller.stop_competing_media_callback();
        stop_cb();
        assert!(
            !controller.runtime.ctx.ambient.state().active,
            "YouTube competing-media callback must stop active Ambient"
        );

        // 3. New AirPlay video/mirror active -> starting Sound Pack must emit MirrorStopIfSeq(8).
        controller.set_airplay_mirror_seq(8);
        driver.project_music(&prepared.screen);
        let _ = core_rx.try_iter().count();

        controller.runtime.ctx.sounds.register_pack(SoundPackEntry {
            id: "bell".into(),
            subject: "bell".into(),
            title: "Bell".into(),
            visual_path: "packs/bell/cover.jpg".into(),
            takes: vec![quack_agent::state::SoundTake {
                id: "bell-take-1".into(),
                path: "packs/bell/take1.ogg".into(),
                labels: std::collections::BTreeMap::new(),
                duration_ms: 800,
                generated: false,
                provenance: None,
                image_id: None,
            }],
            ..Default::default()
        });
        assert!(
            controller
                .invoke_sync(
                    CallerPrincipal::FamilyVoice,
                    "sounds.play",
                    json!({ "subject": "bell" }),
                )
                .ok
        );
        driver.project_music(&prepared.screen);
        let events: Vec<_> = core_rx.try_iter().collect();
        assert!(
            events
                .iter()
                .any(|ev| matches!(ev, CoreEvent::Ui(crate::core::UiEvent::MirrorStopIfSeq(8)))),
            "starting Sound Pack must stop active AirPlay mirror session 8"
        );
    }
}
