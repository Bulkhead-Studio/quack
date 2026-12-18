// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! YouTube Lounge / MDx screen receiver for direct mobile YouTube Cast.
//!
//! Registers and persists a device `screenId` + `loungeToken` under
//! `<state_dir>/youtube-lounge.json`, exposes `<screenId>` via `DialServer`
//! `GET /apps/YouTube`, handles direct `POST /apps/YouTube` launches, and
//! polls `/api/lounge/bc/bind` to dispatch mobile play/pause/seek/stop commands
//! directly to `YouTubeService` and `YouTubePlayer`.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use quack_agent::youtube::{
    LoungeStreamEnd, LoungeStreamEvent, LoungeStreamOpen, YouTubeLoungeBindSession,
    YouTubeLoungeCommand, YouTubeLoungePublicStatus, YouTubeLoungeScreenCredentials,
    YouTubeService, format_lounge_pairing_code, is_valid_lounge_screen_id_secret,
};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::dial::{DialLaunchParams, DialServer};
use crate::youtube_player::YouTubePlayer;

const LOUNGE_CREDS_FILE: &str = "youtube-lounge.json";
const TOKEN_REFRESH_MARGIN_MS: u64 = 5 * 60 * 1000;
const PAIRING_CODE_TTL_MS: u64 = 4 * 60 * 1000;
const BIND_STREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const BIND_STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(75);
const SCREEN_ID_RESET_COOLDOWN: Duration = Duration::from_secs(600);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoungeRefreshMode {
    UseCached,
    RefreshToken,
    ResetScreenIdentity,
}

/// Load persisted Lounge credentials if still fresh, or register/refresh via YouTube Lounge endpoints.
pub async fn load_or_register_credentials(
    state_dir: &Path,
    youtube: &YouTubeService,
) -> Result<YouTubeLoungeScreenCredentials, String> {
    load_or_register_credentials_for_screen(state_dir, youtube, "Quack").await
}

/// Load persisted Lounge credentials for `screen_name`, refreshing `lounge_token` and best-effort
/// fetching/refreshing the 12-digit `"Link with TV code"` (`pairing_code`).
pub async fn load_or_register_credentials_for_screen(
    state_dir: &Path,
    youtube: &YouTubeService,
    screen_name: &str,
) -> Result<YouTubeLoungeScreenCredentials, String> {
    load_lounge_credentials(state_dir, youtube, screen_name, LoungeRefreshMode::UseCached).await
}

async fn load_lounge_credentials(
    state_dir: &Path,
    youtube: &YouTubeService,
    screen_name: &str,
    refresh_mode: LoungeRefreshMode,
) -> Result<YouTubeLoungeScreenCredentials, String> {
    load_lounge_credentials_with_memory(state_dir, youtube, screen_name, refresh_mode, None).await
}

async fn load_lounge_credentials_with_memory(
    state_dir: &Path,
    youtube: &YouTubeService,
    screen_name: &str,
    refresh_mode: LoungeRefreshMode,
    in_memory_identity: Option<&Mutex<Option<YouTubeLoungeScreenCredentials>>>,
) -> Result<YouTubeLoungeScreenCredentials, String> {
    let path = state_dir.join(LOUNGE_CREDS_FILE);
    let now_ms = now_unix_ms();

    let disk_existing = fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str::<YouTubeLoungeScreenCredentials>(&raw).ok());
    let mem_pending = in_memory_identity.and_then(|m| m.lock().unwrap().clone());
    let mut pending_needs_persist = false;
    let existing = if refresh_mode != LoungeRefreshMode::ResetScreenIdentity {
        if let Some(mem) = mem_pending {
            let disk_matches = disk_existing
                .as_ref()
                .is_some_and(|d| d.screen_id == mem.screen_id && d.secret_negotiated);
            if !disk_matches {
                pending_needs_persist = true;
                Some(mem)
            } else {
                disk_existing
            }
        } else {
            disk_existing
        }
    } else {
        disk_existing
    };

    let existing_valid_secret = existing
        .as_ref()
        .and_then(|c| c.screen_id_secret.as_deref())
        .map(str::trim)
        .filter(|s| is_valid_lounge_screen_id_secret(s))
        .map(ToString::to_string);
    let needs_secret_migration = existing
        .as_ref()
        .is_some_and(|c| !c.secret_negotiated && existing_valid_secret.is_none());

    if refresh_mode == LoungeRefreshMode::UseCached
        && !needs_secret_migration
        && let Some(mut creds) = existing.clone()
    {
        let token_fresh = creds
            .expiration_unix_ms
            .map(|exp| exp > now_ms.saturating_add(TOKEN_REFRESH_MARGIN_MS))
            .unwrap_or(false);
        if !creds.screen_id.is_empty() && !creds.lounge_token.is_empty() && token_fresh {
            creds.screen_id_secret = existing_valid_secret.clone();
            creds.pairing_code = creds
                .pairing_code
                .as_deref()
                .and_then(format_lounge_pairing_code);
            let pairing_fresh = creds.pairing_code.is_some()
                && creds
                    .pairing_code_fetched_unix_ms
                    .is_some_and(|fetched| now_ms.saturating_sub(fetched) < PAIRING_CODE_TTL_MS);
            if !pairing_fresh {
                match youtube
                    .lounge_get_pairing_code_with_secret(
                        &creds.screen_id,
                        &creds.lounge_token,
                        screen_name,
                        creds.screen_id_secret.as_deref(),
                    )
                    .await
                {
                    Ok(code) => {
                        creds.pairing_code = Some(code);
                        creds.pairing_code_fetched_unix_ms = Some(now_ms);
                        let _ = persist_credentials(&path, &creds);
                    }
                    Err(err) if err.contains("screen_id_secret_invalid") => return Err(err),
                    Err(_) => {}
                }
            }
            return Ok(creds);
        }
    }

    // Legacy credentials without a `screen_id_secret` (or explicit identity reset after
    // `screen_id_secret_invalid` 403) must generate a fresh `{screenId, screenIdSecret}` pair.
    let (screen_id, screen_id_secret, reused_screen) =
        if refresh_mode != LoungeRefreshMode::ResetScreenIdentity
            && !needs_secret_migration
            && let Some(c) = existing.as_ref().filter(|c| !c.screen_id.is_empty())
        {
            if pending_needs_persist {
                persist_credentials(&path, c)?;
            }
            (c.screen_id.clone(), existing_valid_secret, true)
        } else {
            let (sid, sec) = youtube.lounge_generate_screen_id_with_secret().await?;
            // Retain and persist the freshly generated identity BEFORE requesting a token so
            // both token errors and unwritable-state persistence failures reuse this exact pair.
            let pending = YouTubeLoungeScreenCredentials {
                screen_id: sid.clone(),
                screen_id_secret: sec.clone(),
                secret_negotiated: true,
                lounge_token: String::new(),
                pairing_code: None,
                expiration_unix_ms: Some(0),
                pairing_code_fetched_unix_ms: None,
            };
            if let Some(slot) = in_memory_identity {
                *slot.lock().unwrap() = Some(pending.clone());
            }
            persist_credentials(&path, &pending)?;
            (sid, sec, false)
        };
    let (lounge_token, expiration_unix_ms) = youtube.lounge_get_lounge_token(&screen_id).await?;
    let (pairing_code, pairing_code_fetched_unix_ms) = match youtube
        .lounge_get_pairing_code_with_secret(
            &screen_id,
            &lounge_token,
            screen_name,
            screen_id_secret.as_deref(),
        )
        .await
    {
        Ok(code) => (Some(code), Some(now_ms)),
        Err(err) if err.contains("screen_id_secret_invalid") => return Err(err),
        Err(_) if reused_screen => (
            existing
                .as_ref()
                .and_then(|c| c.pairing_code.as_deref())
                .and_then(format_lounge_pairing_code),
            existing.as_ref().and_then(|c| c.pairing_code_fetched_unix_ms),
        ),
        Err(_) => (None, None),
    };
    let creds = YouTubeLoungeScreenCredentials {
        screen_id,
        screen_id_secret,
        secret_negotiated: true,
        lounge_token,
        pairing_code,
        expiration_unix_ms: expiration_unix_ms.or_else(|| Some(now_ms + 3_600_000)),
        pairing_code_fetched_unix_ms,
    };
    persist_credentials(&path, &creds)?;
    if let Some(slot) = in_memory_identity {
        *slot.lock().unwrap() = None;
    }
    Ok(creds)
}

fn persist_credentials(path: &Path, creds: &YouTubeLoungeScreenCredentials) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create lounge dir: {e}"))?;
    }
    let tmp = path.with_extension("json.tmp");
    let json = serde_json::to_vec_pretty(creds)
        .map_err(|e| format!("serialize lounge credentials: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| format!("open {}: {e}", tmp.display()))?;
        f.write_all(&json)
            .and_then(|_| f.sync_all())
            .map_err(|e| format!("write {}: {e}", tmp.display()))?;
    }
    #[cfg(not(unix))]
    {
        fs::write(&tmp, &json).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    }
    fs::rename(&tmp, path).map_err(|e| format!("rename {}: {e}", path.display()))?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn launch_player_for_revisions(
    player: Option<&YouTubePlayer>,
    youtube: &YouTubeService,
    video_id: &str,
    start_pos_secs: u64,
    launch_rev: u64,
    stop_rev: u64,
    dial: Option<&Arc<Mutex<Option<DialServer>>>>,
    ui_wake: &(dyn Fn() + Send + Sync),
) -> bool {
    let mark_running = || {
        if let Some(dial_lock) = dial
            && let Some(ref srv) = *dial_lock.lock().unwrap()
        {
            srv.mark_youtube_running_for_revisions(video_id, launch_rev, stop_rev);
        }
    };
    let launched = match player {
        Some(p) => p.play_for_revisions_with_on_commit(
            video_id.to_owned(),
            start_pos_secs,
            false,
            launch_rev,
            stop_rev,
            mark_running,
        ),
        None => youtube
            .run_if_revisions(Some(video_id), launch_rev, stop_rev, mark_running)
            .is_some(),
    };
    if launched {
        ui_wake();
    }
    launched
}

/// Predicate returning `true` when Kids Mode blocks external phone/LAN casting receivers.
pub type ExternalReceiverBlocker = Arc<dyn Fn() -> bool + Send + Sync>;

/// Callback handling YouTube Lounge remote volume queries/updates:
/// `(Some(vol), _)` sets exact volume `0..=100`, `(None, Some(delta))` adjusts relative volume,
/// and `(None, None)` reads the current `(volume_pct, muted)` state.
pub type LoungeVolumeHandler =
    Arc<dyn Fn(Option<u8>, Option<i8>, Option<bool>) -> (u8, bool) + Send + Sync>;

/// Apply one Lounge command cleanly to `YouTubeService`, `YouTubePlayer`, and `DialServer`.
pub async fn apply_lounge_command(
    cmd: YouTubeLoungeCommand,
    youtube: &YouTubeService,
    player: Option<&YouTubePlayer>,
    dial: Option<&Arc<Mutex<Option<DialServer>>>>,
    stop_competing: &(dyn Fn() + Send + Sync),
    ui_wake: &(dyn Fn() + Send + Sync),
) -> Option<bool> {
    apply_lounge_command_with_blocker(
        cmd,
        youtube,
        player,
        dial,
        stop_competing,
        ui_wake,
        &|| false,
    )
    .await
}

/// Apply one Lounge command while honoring Kids Mode external-receiver blocking.
#[allow(clippy::too_many_arguments)]
pub async fn apply_lounge_command_with_blocker(
    cmd: YouTubeLoungeCommand,
    youtube: &YouTubeService,
    player: Option<&YouTubePlayer>,
    dial: Option<&Arc<Mutex<Option<DialServer>>>>,
    stop_competing: &(dyn Fn() + Send + Sync),
    ui_wake: &(dyn Fn() + Send + Sync),
    kids_blocked: &(dyn Fn() -> bool + Send + Sync),
) -> Option<bool> {
    match cmd {
        YouTubeLoungeCommand::SetPlaylist {
            video_id,
            current_time_secs,
            playlist,
        } => {
            if kids_blocked() {
                log::info!(
                    event = "kids_external_receiver_blocked",
                    receiver = "youtube_lounge";
                    "blocked YouTube Lounge SetPlaylist due to Kids Mode"
                );
                return Some(false);
            }
            let start_revs = (youtube.launch_revision(), youtube.stop_revision());
            match youtube
                .play_cast_playlist_if_unmodified_with_revisions(
                    &video_id,
                    current_time_secs,
                    Some(playlist),
                    start_revs.0,
                    start_revs.1,
                    |commit| {
                        commit();
                        stop_competing();
                    },
                )
                .await
            {
                Ok(Some((pb, launch_rev, stop_rev))) => {
                    if launch_player_for_revisions(
                        player,
                        youtube,
                        &video_id,
                        pb.position_secs,
                        launch_rev,
                        stop_rev,
                        dial,
                        ui_wake,
                    ) {
                        return Some(true);
                    }
                    log::debug!(
                        event = "yt_lounge_player_launch_superseded",
                        video_id = video_id.as_str();
                        "YouTube Lounge player launch superseded by newer revision"
                    );
                }
                Ok(None) => {
                    log::debug!(
                        event = "yt_lounge_play_superseded",
                        video_id = video_id.as_str();
                        "YouTube Lounge SetPlaylist superseded before commit"
                    );
                }
                Err(err) => {
                    log::warn!(
                        event = "yt_lounge_play_failed",
                        video_id = video_id.as_str();
                        "YouTube Lounge SetPlaylist failed: {err}"
                    );
                }
            }
            Some(false)
        }
        YouTubeLoungeCommand::Play => {
            if kids_blocked() {
                log::info!(
                    event = "kids_external_receiver_blocked",
                    receiver = "youtube_lounge";
                    "blocked YouTube Lounge Play due to Kids Mode"
                );
                return Some(false);
            }
            if let Ok((_pb, launch_rev, stop_rev, control_rev, _seek_rev)) =
                youtube.control_with_all_revisions("resume", None)
            {
                if let Some(p) = player {
                    let _ = p.resume_for_revisions(launch_rev, stop_rev, control_rev);
                }
                ui_wake();
                return Some(true);
            }
            None
        }
        YouTubeLoungeCommand::Pause => {
            if let Ok((_pb, launch_rev, stop_rev, control_rev, _seek_rev)) =
                youtube.control_with_all_revisions("pause", None)
            {
                if let Some(p) = player {
                    let _ = p.pause_for_revisions(launch_rev, stop_rev, control_rev);
                }
                ui_wake();
                return Some(true);
            }
            None
        }
        YouTubeLoungeCommand::SeekTo { position_secs } => {
            if kids_blocked() {
                log::info!(
                    event = "kids_external_receiver_blocked",
                    receiver = "youtube_lounge";
                    "blocked YouTube Lounge SeekTo due to Kids Mode"
                );
                return Some(false);
            }
            if let Ok((pb, launch_rev, stop_rev, _control_rev, seek_rev)) =
                youtube.control_with_all_revisions("seek", Some(position_secs as i64))
            {
                if let Some(p) = player {
                    let _ = p.seek_for_revisions(pb.position_secs, launch_rev, stop_rev, seek_rev);
                }
                ui_wake();
                return Some(true);
            }
            None
        }
        YouTubeLoungeCommand::StopVideo => {
            let clear_dial_and_commit = |commit: &mut dyn FnMut()| {
                commit();
                let new_stop_rev = youtube.stop_revision();
                if let Some(dial_lock) = dial
                    && let Some(ref srv) = *dial_lock.lock().unwrap()
                {
                    srv.mark_youtube_stopped_for_stop_rev(new_stop_rev);
                }
            };
            match player {
                Some(p) => {
                    let _ = p.stop_if_current(clear_dial_and_commit);
                }
                None => {
                    let _ = youtube.stop_if_current(clear_dial_and_commit);
                }
            }
            ui_wake();
            Some(true)
        }
        YouTubeLoungeCommand::Next | YouTubeLoungeCommand::Previous => {
            if kids_blocked() {
                log::info!(
                    event = "kids_external_receiver_blocked",
                    receiver = "youtube_lounge";
                    "blocked YouTube Lounge track skip due to Kids Mode"
                );
                return Some(false);
            }
            let action = if matches!(cmd, YouTubeLoungeCommand::Next) {
                "next"
            } else {
                "previous"
            };
            if let Ok((pb, launch_rev, stop_rev)) = youtube.control_with_revisions(action, None) {
                if let Some(vid) = pb.video_id {
                    return launch_player_for_revisions(
                        player,
                        youtube,
                        &vid,
                        0,
                        launch_rev,
                        stop_rev,
                        dial,
                        ui_wake,
                    )
                    .then_some(true);
                }
                ui_wake();
                return Some(true);
            }
            None
        }
        YouTubeLoungeCommand::GetNowPlaying => Some(true),
        YouTubeLoungeCommand::SetVolume { .. }
        | YouTubeLoungeCommand::GetVolume
        | YouTubeLoungeCommand::SessionInit { .. }
        | YouTubeLoungeCommand::GSessionId { .. }
        | YouTubeLoungeCommand::Noop => None,
    }
}

#[derive(Clone, Default)]
struct LoungeRuntimeState {
    device_id: String,
    screen_name: String,
    screen_id: Option<String>,
    lounge_token: Option<String>,
    pairing_code: Option<String>,
    connected: bool,
    last_error_status: Option<u16>,
    failure_streak: u32,
    stopped: bool,
}

impl LoungeRuntimeState {
    fn public_status(&self) -> YouTubeLoungePublicStatus {
        let health = if self.connected {
            "connected"
        } else if self.failure_streak >= 2 {
            "unavailable"
        } else {
            "connecting"
        };
        YouTubeLoungePublicStatus {
            dial_name: Some(self.screen_name.clone()).filter(|s| !s.trim().is_empty()),
            screen_id: self.screen_id.clone(),
            pairing_code: self.pairing_code.clone(),
            connected: self.connected,
            health: Some(health.to_string()),
            last_error_status: if self.connected {
                None
            } else {
                self.last_error_status
            },
            failure_streak: if self.connected {
                0
            } else {
                self.failure_streak
            },
        }
    }
}

/// Active background YouTube Lounge receiver handle.
pub struct YouTubeLounge {
    runtime_state: Arc<Mutex<LoungeRuntimeState>>,
    youtube: Arc<YouTubeService>,
    stop: Arc<Notify>,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl YouTubeLounge {
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        state_dir: PathBuf,
        device_id: String,
        screen_name: String,
        tokio_rt: &tokio::runtime::Handle,
        youtube: Arc<YouTubeService>,
        player: YouTubePlayer,
        dial: Arc<Mutex<Option<DialServer>>>,
        stop_competing: Arc<dyn Fn() + Send + Sync>,
        ui_wake: Arc<dyn Fn() + Send + Sync>,
        kids_mode_blocker: Option<ExternalReceiverBlocker>,
    ) -> Arc<Self> {
        Self::start_with_volume(
            state_dir,
            device_id,
            screen_name,
            tokio_rt,
            youtube,
            player,
            dial,
            stop_competing,
            ui_wake,
            kids_mode_blocker,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn start_with_volume(
        state_dir: PathBuf,
        device_id: String,
        screen_name: String,
        tokio_rt: &tokio::runtime::Handle,
        youtube: Arc<YouTubeService>,
        player: YouTubePlayer,
        dial: Arc<Mutex<Option<DialServer>>>,
        stop_competing: Arc<dyn Fn() + Send + Sync>,
        ui_wake: Arc<dyn Fn() + Send + Sync>,
        kids_mode_blocker: Option<ExternalReceiverBlocker>,
        volume_handler: Option<LoungeVolumeHandler>,
    ) -> Arc<Self> {
        let cached = fs::read_to_string(state_dir.join(LOUNGE_CREDS_FILE))
            .ok()
            .and_then(|raw| serde_json::from_str::<YouTubeLoungeScreenCredentials>(&raw).ok());
        let initial_state = LoungeRuntimeState {
            device_id: device_id.clone(),
            screen_name: screen_name.clone(),
            screen_id: cached
                .as_ref()
                .map(|c| c.screen_id.clone())
                .filter(|s| !s.is_empty()),
            lounge_token: cached
                .as_ref()
                .map(|c| c.lounge_token.clone())
                .filter(|s| !s.is_empty()),
            pairing_code: cached
                .as_ref()
                .and_then(|c| c.pairing_code.as_deref())
                .and_then(format_lounge_pairing_code),
            connected: false,
            last_error_status: None,
            failure_streak: 0,
            stopped: false,
        };

        if let Some(ref srv) = *dial.lock().unwrap() {
            srv.set_lounge_info(
                initial_state.screen_id.clone(),
                initial_state.lounge_token.clone(),
                Some(initial_state.device_id.clone()),
            );
        }
        youtube.set_lounge_public_status(initial_state.public_status());

        let runtime_state = Arc::new(Mutex::new(initial_state));
        let stop = Arc::new(Notify::new());
        let handle = Arc::new(Self {
            runtime_state: Arc::clone(&runtime_state),
            youtube: Arc::clone(&youtube),
            stop: Arc::clone(&stop),
            task: Mutex::new(None),
        });

        let task = tokio_rt.spawn(run_lounge_loop(
            state_dir,
            device_id,
            screen_name,
            youtube,
            player,
            dial,
            runtime_state,
            stop_competing,
            ui_wake,
            kids_mode_blocker,
            volume_handler,
            stop,
        ));
        *handle.task.lock().unwrap() = Some(task);
        handle
    }

    pub fn screen_id(&self) -> Option<String> {
        self.runtime_state.lock().unwrap().screen_id.clone()
    }

    pub fn pairing_code(&self) -> Option<String> {
        self.runtime_state.lock().unwrap().pairing_code.clone()
    }

    /// Push current Lounge metadata (`screenId`, `loungeToken`, `deviceId`) onto a `DialServer`.
    pub fn sync_to_dial(&self, server: &DialServer) {
        let st = self.runtime_state.lock().unwrap();
        server.set_lounge_info(
            st.screen_id.clone(),
            st.lounge_token.clone(),
            Some(st.device_id.clone()).filter(|s| !s.trim().is_empty()),
        );
    }

    /// Dispatch a mobile DIAL `POST /apps/YouTube` request directly onto `youtube_player`.
    #[allow(clippy::too_many_arguments)]
    pub fn dispatch_dial_launch(
        dial_event: crate::dial::DialEvent,
        params: DialLaunchParams,
        expected_revs: (u64, u64),
        tokio_rt: &tokio::runtime::Handle,
        youtube: &Arc<YouTubeService>,
        player: &YouTubePlayer,
        dial: &Arc<Mutex<Option<DialServer>>>,
        stop_competing: Arc<dyn Fn() + Send + Sync>,
        ui_wake: Arc<dyn Fn() + Send + Sync>,
    ) -> tokio::task::JoinHandle<()> {
        Self::dispatch_dial_launch_with_blocker(
            dial_event,
            params,
            expected_revs,
            tokio_rt,
            youtube,
            player,
            dial,
            stop_competing,
            ui_wake,
            None,
        )
    }

    /// Dispatch a mobile DIAL `POST /apps/YouTube` request while enforcing Kids Mode external-receiver blocking.
    #[allow(clippy::too_many_arguments)]
    pub fn dispatch_dial_launch_with_blocker(
        dial_event: crate::dial::DialEvent,
        params: DialLaunchParams,
        expected_revs: (u64, u64),
        tokio_rt: &tokio::runtime::Handle,
        youtube: &Arc<YouTubeService>,
        player: &YouTubePlayer,
        dial: &Arc<Mutex<Option<DialServer>>>,
        stop_competing: Arc<dyn Fn() + Send + Sync>,
        ui_wake: Arc<dyn Fn() + Send + Sync>,
        kids_mode_blocker: Option<ExternalReceiverBlocker>,
    ) -> tokio::task::JoinHandle<()> {
        let youtube = Arc::clone(youtube);
        let player = player.clone();
        let dial = Arc::clone(dial);
        tokio_rt.spawn(async move {
            let is_dial_current = || {
                dial.lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|srv| srv.event_is_current(&dial_event))
            };
            let cancel_stale_or_failed_launch = || {
                if let Some(srv) = dial.lock().unwrap().as_ref() {
                    let _ = srv.cancel_launch_if_event_current(&dial_event);
                }
            };
            if kids_mode_blocker.as_ref().is_some_and(|f| f()) {
                log::info!(
                    event = "kids_external_receiver_blocked",
                    receiver = "dial";
                    "blocked DIAL YouTube launch due to Kids Mode"
                );
                cancel_stale_or_failed_launch();
                return;
            }
            let complete_non_video_launch = || {
                youtube.with_playback_locked(|_pb, cur_l, cur_s| {
                    let guard = dial.lock().unwrap();
                    let Some(srv) = guard.as_ref() else {
                        return;
                    };
                    if cur_s != expected_revs.1 {
                        let _ = srv.cancel_launch_if_event_current(&dial_event);
                    } else {
                        let _ = srv.consume_launch_at_revisions(&dial_event, || ((), (cur_l, cur_s)));
                    }
                });
            };
            if let Some(ref vid) = params.video_id {
                if !is_dial_current()
                    || youtube.launch_revision() != expected_revs.0
                    || youtube.stop_revision() != expected_revs.1
                {
                    cancel_stale_or_failed_launch();
                    return;
                }
                let (pb, launch_rev, stop_rev) = match youtube
                    .play_cast_video_if_unmodified_with_revisions(
                        vid,
                        params.position_secs,
                        expected_revs.0,
                        expected_revs.1,
                        |commit| {
                            let guard = dial.lock().unwrap();
                            if let Some(srv) = guard.as_ref() {
                                let _ = srv.consume_launch_at_revisions(&dial_event, || {
                                    commit();
                                    stop_competing();
                                    ((), (youtube.launch_revision(), expected_revs.1))
                                });
                            }
                        },
                    )
                    .await
                {
                    Ok(Some(res)) => res,
                    Ok(None) => {
                        cancel_stale_or_failed_launch();
                        return;
                    }
                    Err(err) => {
                        log::warn!(event = "dial_cast_play_failed", video_id = vid.as_str(); "{err}");
                        cancel_stale_or_failed_launch();
                        return;
                    }
                };
                if !is_dial_current() {
                    return;
                }
                let _ = launch_player_for_revisions(
                    Some(&player),
                    &youtube,
                    vid,
                    pb.position_secs,
                    launch_rev,
                    stop_rev,
                    None,
                    &*ui_wake,
                );
            } else if let Some(ref code) = params.pairing_code {
                if !is_dial_current() {
                    return;
                }
                if youtube.stop_revision() != expected_revs.1 {
                    cancel_stale_or_failed_launch();
                    return;
                }
                if let Ok(Some(sid)) = youtube.lounge_get_screen_by_pairing_code(code).await {
                    log::info!(
                        event = "dial_pairing_resolved",
                        screen_id = sid.as_str();
                        "DIAL pairingCode resolved via YouTube Lounge"
                    );
                }
                complete_non_video_launch();
            } else {
                complete_non_video_launch();
            }
        })
    }

    pub fn shutdown(&self) {
        {
            let mut st = self.runtime_state.lock().unwrap();
            st.stopped = true;
            st.connected = false;
            self.youtube.set_lounge_public_status(st.public_status());
        }
        self.stop.notify_waiters();
        if let Some(task) = self.task.lock().unwrap().take() {
            task.abort();
        }
    }
}

impl Drop for YouTubeLounge {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[derive(Default)]
struct LoungeBackoff {
    streak: u32,
    forced_refresh_done: bool,
    last_screen_reset_at: Option<tokio::time::Instant>,
    session_expired_streak: u32,
    post_denials: u32,
    post_refresh_requested: bool,
}

struct LoungeRetry {
    event: &'static str,
    status: Option<u16>,
    reason: &'static str,
    streak: u32,
    delay: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LoungeSessionExpiry {
    streak: u32,
    delay: Option<Duration>,
    force_token_refresh: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoungePostOutcome {
    NoPost,
    Acked,
    TransientError,
    SessionExpired(u16),
    InvalidScreenIdSecret,
}

impl LoungeBackoff {
    fn failed(&mut self, event: &'static str, error: &str) -> LoungeRetry {
        // The service returns strings. Keep only the numeric HTTP status for logging.
        let status = error
            .split_once(" HTTP ")
            .and_then(|(_, status)| status.split_ascii_whitespace().next())
            .and_then(|code| code.parse::<u16>().ok())
            .filter(|code| (100..=599).contains(code));
        let reason = if error.contains("screen_id_secret_invalid") {
            "screen_id_secret_invalid"
        } else if error.contains("missing loungeToken")
            || error.contains("invalid lounge screen_id")
            || error.contains("invalid lounge screenIdSecret")
        {
            "invalid_token_shape"
        } else if error.contains("youtube lounge stopped") {
            "stopped"
        } else if error.contains("create lounge dir")
            || error.contains("open ")
            || error.contains("write ")
            || error.contains("rename ")
        {
            "persist_error"
        } else if status.is_some() {
            "http_status"
        } else {
            "transport_or_parse"
        };
        let delay = Duration::from_secs((5u64 << self.streak.min(4)).min(60));
        self.streak = self.streak.saturating_add(1);
        LoungeRetry {
            event,
            status,
            reason,
            streak: self.streak,
            delay,
        }
    }

    fn session_expired(&mut self, status: u16, from_post_ack: bool) -> LoungeSessionExpiry {
        let mut force_token_refresh = matches!(status, 401 | 403);
        let failures = if from_post_ack {
            force_token_refresh &= !self.post_refresh_requested;
            self.post_refresh_requested |= force_token_refresh;
            &mut self.post_denials
        } else {
            &mut self.session_expired_streak
        };
        *failures = failures.saturating_add(1);
        let streak = *failures;
        let delay = (streak > 1).then(|| {
            Duration::from_secs(1u64 << (streak - 2).min(5))
                .min(Duration::from_secs(30))
        });
        LoungeSessionExpiry {
            streak,
            delay,
            force_token_refresh,
        }
    }

    fn stream_connected(&mut self) {
        // INVARIANT: a working receive stream proves nothing about outbound acknowledgments.
        self.streak = 0;
        self.forced_refresh_done = false;
        self.session_expired_streak = 0;
    }

    fn post_ack_succeeded(&mut self) {
        self.post_denials = 0;
        self.post_refresh_requested = false;
    }

    fn can_reset_screen_identity(&self) -> bool {
        self.last_screen_reset_at
            .is_none_or(|at| at.elapsed() >= SCREEN_ID_RESET_COOLDOWN)
    }

    #[cfg(test)]
    async fn bind_with_retry<C, B, Load, Open, Wait>(
        &mut self,
        session_denied: bool,
        mut load: impl FnMut(bool) -> Load,
        bind: impl FnMut(C) -> Open,
        wait: impl FnMut(LoungeRetry) -> Wait,
    ) -> B
    where
        Load: Future<Output = Result<C, String>>,
        Open: Future<Output = Result<B, String>>,
        Wait: Future<Output = ()>,
    {
        self.bind_with_retry_mode(
            session_denied,
            false,
            |mode| load(mode != LoungeRefreshMode::UseCached),
            bind,
            wait,
        )
        .await
    }

    async fn bind_with_retry_mode<C, B, Load, Open, Wait>(
        &mut self,
        session_denied: bool,
        reset_screen_identity: bool,
        mut load: impl FnMut(LoungeRefreshMode) -> Load,
        mut bind: impl FnMut(C) -> Open,
        mut wait: impl FnMut(LoungeRetry) -> Wait,
    ) -> B
    where
        Load: Future<Output = Result<C, String>>,
        Open: Future<Output = Result<B, String>>,
        Wait: Future<Output = ()>,
    {
        // INVARIANT: only a connected stream ends the failure streak. Allow one
        // successful forced token refresh per outage, and at most one screen-identity reset per
        // cooldown when YouTube explicitly rejects the screen_id_secret with HTTP 403.
        let mut mode = if reset_screen_identity && self.can_reset_screen_identity() {
            LoungeRefreshMode::ResetScreenIdentity
        } else if session_denied && !self.forced_refresh_done {
            LoungeRefreshMode::RefreshToken
        } else {
            LoungeRefreshMode::UseCached
        };
        loop {
            // Reserve the reset cooldown BEFORE generating a new screen identity so a downstream
            // token or persistence error never triggers repeated identity generation inside cooldown.
            if mode == LoungeRefreshMode::ResetScreenIdentity {
                self.last_screen_reset_at = Some(tokio::time::Instant::now());
            }
            let retry = match load(mode).await {
                Ok(creds) => {
                    match mode {
                        LoungeRefreshMode::RefreshToken
                        | LoungeRefreshMode::ResetScreenIdentity => {
                            self.forced_refresh_done = true;
                        }
                        LoungeRefreshMode::UseCached => {}
                    }
                    match bind(creds).await {
                        Ok(open) => return open,
                        Err(err) => {
                            let retry = self.failed("yt_lounge_bind_open_failed", &err);
                            mode = if retry.status == Some(403)
                                && err.contains("screen_id_secret_invalid")
                                && self.can_reset_screen_identity()
                            {
                                LoungeRefreshMode::ResetScreenIdentity
                            } else if !self.forced_refresh_done
                                && matches!(retry.status, Some(401 | 403))
                            {
                                LoungeRefreshMode::RefreshToken
                            } else {
                                LoungeRefreshMode::UseCached
                            };
                            retry
                        }
                    }
                }
                Err(err) => {
                    let retry = self.failed("yt_lounge_register_retry", &err);
                    if retry.status == Some(403)
                        && err.contains("screen_id_secret_invalid")
                        && self.can_reset_screen_identity()
                    {
                        mode = LoungeRefreshMode::ResetScreenIdentity;
                    } else if mode == LoungeRefreshMode::ResetScreenIdentity {
                        mode = LoungeRefreshMode::UseCached;
                    }
                    retry
                }
            };
            wait(retry).await;
        }
    }
}

async fn until_stopped<T>(stop: &Notify, work: impl Future<Output = T>) -> Option<T> {
    tokio::select! {
        biased;
        _ = stop.notified() => None,
        result = work => Some(result),
    }
}

fn set_lounge_connected(
    runtime_state: &Mutex<LoungeRuntimeState>,
    youtube: &YouTubeService,
    ui_wake: &(dyn Fn() + Send + Sync),
    connected: bool,
) -> bool {
    let changed = {
        let mut st = runtime_state.lock().unwrap();
        if st.stopped {
            return false;
        }
        let changed = st.connected != connected;
        st.connected = connected;
        if connected {
            st.last_error_status = None;
            st.failure_streak = 0;
        }
        youtube.set_lounge_public_status(st.public_status());
        changed
    };
    if changed {
        ui_wake();
    }
    changed
}

fn record_lounge_failure(
    runtime_state: &Mutex<LoungeRuntimeState>,
    youtube: &YouTubeService,
    ui_wake: &(dyn Fn() + Send + Sync),
    status: Option<u16>,
    streak: u32,
) {
    let changed = {
        let mut st = runtime_state.lock().unwrap();
        if st.stopped {
            return;
        }
        let prev = st.public_status();
        st.connected = false;
        if status.is_some() {
            st.last_error_status = status;
        }
        st.failure_streak = streak;
        let next = st.public_status();
        youtube.set_lounge_public_status(next.clone());
        prev != next
    };
    if changed {
        ui_wake();
    }
}

async fn wait_after_session_expired(
    expiry: LoungeSessionExpiry,
    status: u16,
    message: &str,
    runtime_state: &Mutex<LoungeRuntimeState>,
    youtube: &YouTubeService,
    ui_wake: &(dyn Fn() + Send + Sync),
    stop: &Notify,
) -> bool {
    log::info!(
        event = "yt_lounge_session_expired",
        status = status,
        streak = expiry.streak;
        "{message}"
    );
    record_lounge_failure(runtime_state, youtube, ui_wake, Some(status), expiry.streak);
    match expiry.delay {
        Some(delay) => until_stopped(stop, tokio::time::sleep(delay))
            .await
            .is_some(),
        None => true,
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_lounge_loop(
    state_dir: PathBuf,
    device_id: String,
    screen_name: String,
    youtube: Arc<YouTubeService>,
    player: YouTubePlayer,
    dial: Arc<Mutex<Option<DialServer>>>,
    runtime_state: Arc<Mutex<LoungeRuntimeState>>,
    stop_competing: Arc<dyn Fn() + Send + Sync>,
    ui_wake: Arc<dyn Fn() + Send + Sync>,
    kids_mode_blocker: Option<ExternalReceiverBlocker>,
    volume_handler: Option<LoungeVolumeHandler>,
    stop: Arc<Notify>,
) {
    let mut backoff = LoungeBackoff::default();
    let mut force_token_refresh = false;
    let mut reset_screen_identity = false;
    let open = |creds: YouTubeLoungeScreenCredentials| async {
        {
            let mut st = runtime_state.lock().unwrap();
            if st.stopped {
                return Err(String::from("youtube lounge stopped"));
            }
            st.screen_id = Some(creds.screen_id.clone());
            st.lounge_token = Some(creds.lounge_token.clone());
            st.pairing_code = creds.pairing_code.clone();
            youtube.set_lounge_public_status(st.public_status());
        }
        if let Some(ref srv) = *dial.lock().unwrap() {
            srv.set_lounge_info(
                Some(creds.screen_id.clone()),
                Some(creds.lounge_token.clone()),
                Some(device_id.clone()),
            );
        }
        ui_wake();

        let session = youtube
            .lounge_bind_open_with_secret(
                &creds.screen_id,
                &creds.lounge_token,
                &device_id,
                &screen_name,
                creds.screen_id_secret.as_deref(),
            )
            .await?;
        Ok((creds, session))
    };
    let wait = |retry: LoungeRetry| {
        record_lounge_failure(
            &runtime_state,
            &youtube,
            ui_wake.as_ref(),
            retry.status,
            retry.streak,
        );
        log::warn!(
            event = retry.event,
            status = retry.status,
            reason = retry.reason,
            streak = retry.streak,
            retry_secs = retry.delay.as_secs();
            "YouTube Lounge disconnected, retry scheduled"
        );
        tokio::time::sleep(retry.delay)
    };
    let pending_identity: Mutex<Option<YouTubeLoungeScreenCredentials>> = Mutex::new(None);
    loop {
        let attempt = backoff.bind_with_retry_mode(
            std::mem::take(&mut force_token_refresh),
            std::mem::take(&mut reset_screen_identity),
            |mode| {
                load_lounge_credentials_with_memory(
                    &state_dir,
                    &youtube,
                    &screen_name,
                    mode,
                    Some(&pending_identity),
                )
            },
            open,
            wait,
        );
        let Some((mut creds, (mut session, init_cmds))) = until_stopped(&stop, attempt).await
        else {
            return;
        };

        let mut sync_state = LoungePlaybackSyncState::default();
        let Some(init_outcome) = until_stopped(
            &stop,
            process_lounge_cmds(
                init_cmds,
                &youtube,
                &player,
                &dial,
                &mut session,
                &mut sync_state,
                &creds.lounge_token,
                creds.screen_id_secret.as_deref(),
                &device_id,
                &screen_name,
                stop_competing.as_ref(),
                ui_wake.as_ref(),
                kids_mode_blocker.as_ref(),
                volume_handler.as_ref(),
            ),
        )
        .await
        else {
            return;
        };
        if init_outcome == LoungePostOutcome::Acked {
            backoff.post_ack_succeeded();
        } else if let LoungePostOutcome::SessionExpired(status) = init_outcome {
            let expiry = backoff.session_expired(status, true);
            force_token_refresh |= expiry.force_token_refresh;
            if !wait_after_session_expired(
                expiry,
                status,
                "YouTube Lounge initial POST ack returned expired session status; re-opening BrowserChannel",
                &runtime_state,
                &youtube,
                ui_wake.as_ref(),
                &stop,
            )
            .await
            {
                return;
            }
            continue;
        } else if init_outcome == LoungePostOutcome::InvalidScreenIdSecret {
            let expiry = backoff.session_expired(403, true);
            reset_screen_identity = true;
            if !wait_after_session_expired(
                expiry,
                403,
                "YouTube Lounge initial POST ack rejected screenIdSecret; rotating identity under cooldown",
                &runtime_state,
                &youtube,
                ui_wake.as_ref(),
                &stop,
            )
            .await
            {
                return;
            }
            continue;
        }

        let mut sync_interval = tokio::time::interval(Duration::from_secs(1));
        sync_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut rapid_eof_count: u32 = 0;
        'session_loop: loop {
            let now_ms = now_unix_ms();
            if creds
                .expiration_unix_ms
                .is_some_and(|exp| exp <= now_ms.saturating_add(TOKEN_REFRESH_MARGIN_MS))
            {
                set_lounge_connected(&runtime_state, &youtube, ui_wake.as_ref(), false);
                break 'session_loop;
            }
            let pairing_stale = creds.pairing_code.is_none()
                || creds
                    .pairing_code_fetched_unix_ms
                    .is_none_or(|fetched| now_ms.saturating_sub(fetched) >= PAIRING_CODE_TTL_MS);
            if pairing_stale {
                let Some(pairing_res) = until_stopped(
                    &stop,
                    youtube.lounge_get_pairing_code_with_secret(
                        &creds.screen_id,
                        &creds.lounge_token,
                        &screen_name,
                        creds.screen_id_secret.as_deref(),
                    ),
                )
                .await
                else {
                    return;
                };
                match pairing_res {
                    Ok(code) => {
                        creds.pairing_code = Some(code.clone());
                        creds.pairing_code_fetched_unix_ms = Some(now_ms);
                        let _ = persist_credentials(&state_dir.join(LOUNGE_CREDS_FILE), &creds);
                        {
                            let mut st = runtime_state.lock().unwrap();
                            if st.stopped {
                                return;
                            }
                            st.pairing_code = Some(code);
                            youtube.set_lounge_public_status(st.public_status());
                        }
                        ui_wake();
                    }
                    Err(err) if err.contains("screen_id_secret_invalid") => {
                        let expiry = backoff.session_expired(403, false);
                        reset_screen_identity = true;
                        if !wait_after_session_expired(
                            expiry,
                            403,
                            "YouTube Lounge pairing code rejected screenIdSecret; rotating identity under cooldown",
                            &runtime_state,
                            &youtube,
                            ui_wake.as_ref(),
                            &stop,
                        )
                        .await
                        {
                            return;
                        }
                        break 'session_loop;
                    }
                    Err(_) => {}
                }
            }

            let stream_opened_at = tokio::time::Instant::now();
            let Some(stream_res) = until_stopped(
                &stop,
                youtube.lounge_bind_stream_open_with_secret(
                    &session,
                    &creds.lounge_token,
                    &device_id,
                    &screen_name,
                    creds.screen_id_secret.as_deref(),
                    BIND_STREAM_CONNECT_TIMEOUT,
                ),
            )
            .await
            else {
                return;
            };
            let mut stream = match stream_res {
                Ok(LoungeStreamOpen::Connected(s)) => {
                    backoff.stream_connected();
                    // INVARIANT: only report connected once the BrowserChannel GET stream
                    // itself connects, never on bind_open alone while stream_open can 403.
                    if set_lounge_connected(&runtime_state, &youtube, ui_wake.as_ref(), true) {
                        log::info!(
                            event = "yt_lounge_connected",
                            aid = session.next_aid;
                            "YouTube Lounge BrowserChannel session connected"
                        );
                    }
                    s
                }
                Ok(LoungeStreamOpen::InvalidScreenIdSecret) => {
                    let expiry = backoff.session_expired(403, false);
                    reset_screen_identity = true;
                    if !wait_after_session_expired(
                        expiry,
                        403,
                        "YouTube Lounge GET stream rejected screenIdSecret; rotating identity under cooldown",
                        &runtime_state,
                        &youtube,
                        ui_wake.as_ref(),
                        &stop,
                    )
                    .await
                    {
                        return;
                    }
                    break 'session_loop;
                }
                Ok(LoungeStreamOpen::SessionExpired(status)) => {
                    let expiry = backoff.session_expired(status, false);
                    force_token_refresh |= expiry.force_token_refresh;
                    if !wait_after_session_expired(
                        expiry,
                        status,
                        "YouTube Lounge session expired; re-opening BrowserChannel",
                        &runtime_state,
                        &youtube,
                        ui_wake.as_ref(),
                        &stop,
                    )
                    .await
                    {
                        return;
                    }
                    break 'session_loop;
                }
                Err(err) => {
                    let retry = backoff.failed("yt_lounge_stream_error", &err);
                    if until_stopped(&stop, wait(retry)).await.is_none() {
                        return;
                    }
                    break 'session_loop;
                }
            };

            let mut received_non_noop_frame = false;
            let mut last_stream_activity = tokio::time::Instant::now();
            loop {
                let remaining_idle =
                    BIND_STREAM_IDLE_TIMEOUT.saturating_sub(last_stream_activity.elapsed());
                if remaining_idle.is_zero() {
                    log::debug!(
                        event = "yt_lounge_stream_rebind",
                        reason = "idle_timeout",
                        aid = session.next_aid;
                        "YouTube Lounge stream ended; re-binding same SID"
                    );
                    break;
                }
                let ev_res = tokio::select! {
                    _ = stop.notified() => return,
                    _ = sync_interval.tick(), if sync_state.active => {
                        let Some(sync_outcome) = until_stopped(
                            &stop,
                            maybe_sync_lounge_playback(
                                &youtube,
                                &player,
                                &mut session,
                                &mut sync_state,
                                &creds.lounge_token,
                                creds.screen_id_secret.as_deref(),
                                &device_id,
                                &screen_name,
                            ),
                        )
                        .await
                        else {
                            return;
                        };
                        match sync_outcome {
                            LoungePostOutcome::InvalidScreenIdSecret => {
                                let expiry = backoff.session_expired(403, true);
                                reset_screen_identity = true;
                                if !wait_after_session_expired(
                                    expiry,
                                    403,
                                    "YouTube Lounge playback sync POST rejected screenIdSecret; rotating identity under cooldown",
                                    &runtime_state,
                                    &youtube,
                                    ui_wake.as_ref(),
                                    &stop,
                                )
                                .await
                                {
                                    return;
                                }
                                break 'session_loop;
                            }
                            LoungePostOutcome::SessionExpired(status) => {
                                let expiry = backoff.session_expired(status, true);
                                force_token_refresh |= expiry.force_token_refresh;
                                if !wait_after_session_expired(
                                    expiry,
                                    status,
                                    "YouTube Lounge playback sync POST returned expired session status; re-opening BrowserChannel",
                                    &runtime_state,
                                    &youtube,
                                    ui_wake.as_ref(),
                                    &stop,
                                )
                                .await
                                {
                                    return;
                                }
                                break 'session_loop;
                            }
                            LoungePostOutcome::Acked => {
                                backoff.post_ack_succeeded();
                            }
                            LoungePostOutcome::NoPost | LoungePostOutcome::TransientError => {}
                        }
                        continue;
                    }
                    res = stream.next_event(&mut session, remaining_idle) => res,
                };
                match ev_res {
                    Ok(LoungeStreamEvent::Commands(cmds)) => {
                        let has_substantive = cmds.iter().any(|cmd| {
                            !matches!(
                                cmd,
                                YouTubeLoungeCommand::Noop
                                    | YouTubeLoungeCommand::SessionInit { .. }
                                    | YouTubeLoungeCommand::GSessionId { .. }
                            )
                        });
                        if has_substantive {
                            received_non_noop_frame = true;
                            rapid_eof_count = 0;
                        }
                        last_stream_activity = tokio::time::Instant::now();
                        let Some(cmd_outcome) = until_stopped(
                            &stop,
                            process_lounge_cmds(
                                cmds,
                                &youtube,
                                &player,
                                &dial,
                                &mut session,
                                &mut sync_state,
                                &creds.lounge_token,
                                creds.screen_id_secret.as_deref(),
                                &device_id,
                                &screen_name,
                                stop_competing.as_ref(),
                                ui_wake.as_ref(),
                                kids_mode_blocker.as_ref(),
                                volume_handler.as_ref(),
                            ),
                        )
                        .await
                        else {
                            return;
                        };
                        match cmd_outcome {
                            LoungePostOutcome::InvalidScreenIdSecret => {
                                let expiry = backoff.session_expired(403, true);
                                reset_screen_identity = true;
                                if !wait_after_session_expired(
                                    expiry,
                                    403,
                                    "YouTube Lounge command POST ack rejected screenIdSecret; rotating identity under cooldown",
                                    &runtime_state,
                                    &youtube,
                                    ui_wake.as_ref(),
                                    &stop,
                                )
                                .await
                                {
                                    return;
                                }
                                break 'session_loop;
                            }
                            LoungePostOutcome::SessionExpired(status) => {
                                let expiry = backoff.session_expired(status, true);
                                force_token_refresh |= expiry.force_token_refresh;
                                if !wait_after_session_expired(
                                    expiry,
                                    status,
                                    "YouTube Lounge command POST ack returned expired session status; re-opening BrowserChannel",
                                    &runtime_state,
                                    &youtube,
                                    ui_wake.as_ref(),
                                    &stop,
                                )
                                .await
                                {
                                    return;
                                }
                                break 'session_loop;
                            }
                            LoungePostOutcome::Acked => {
                                backoff.post_ack_succeeded();
                            }
                            LoungePostOutcome::NoPost | LoungePostOutcome::TransientError => {}
                        }
                    }
                    Ok(LoungeStreamEvent::Ended(reason)) => {
                        let reason_str = match reason {
                            LoungeStreamEnd::Eof => "eof",
                            LoungeStreamEnd::IdleTimeout => "idle_timeout",
                        };
                        log::debug!(
                            event = "yt_lounge_stream_rebind",
                            reason = reason_str,
                            aid = session.next_aid;
                            "YouTube Lounge stream ended; re-binding same SID"
                        );
                        if matches!(reason, LoungeStreamEnd::Eof)
                            && stream_opened_at.elapsed() < Duration::from_secs(1)
                        {
                            if !received_non_noop_frame {
                                rapid_eof_count = rapid_eof_count.saturating_add(1);
                                if rapid_eof_count >= 3 {
                                    log::warn!(
                                        event = "yt_lounge_stream_rapid_eof";
                                        "YouTube Lounge stream closed rapidly 3 times; re-opening SID"
                                    );
                                    set_lounge_connected(
                                        &runtime_state,
                                        &youtube,
                                        ui_wake.as_ref(),
                                        false,
                                    );
                                    if until_stopped(&stop, tokio::time::sleep(Duration::from_secs(2)))
                                        .await
                                        .is_none()
                                    {
                                        return;
                                    }
                                    break 'session_loop;
                                }
                            }
                            if until_stopped(&stop, tokio::time::sleep(Duration::from_millis(250)))
                                .await
                                .is_none()
                            {
                                return;
                            }
                        } else {
                            rapid_eof_count = 0;
                        }
                        break;
                    }
                    Err(err) => {
                        log::warn!(event = "yt_lounge_stream_error"; "YouTube Lounge stream read ended: {err}");
                        set_lounge_connected(&runtime_state, &youtube, ui_wake.as_ref(), false);
                        break 'session_loop;
                    }
                }
            }
        }
    }
}

#[derive(Default)]
struct LoungePlaybackSyncState {
    active: bool,
    last_video_id: Option<String>,
    last_state_code: u8,
    last_pos_secs: u64,
    last_sent_at: Option<tokio::time::Instant>,
}

fn lounge_state_code(
    st: &quack_agent::youtube::YouTubePlaybackState,
    buffering: bool,
) -> u8 {
    match st.status {
        quack_agent::youtube::YouTubeStatus::Playing if buffering => 3,
        quack_agent::youtube::YouTubeStatus::Playing => 1,
        quack_agent::youtube::YouTubeStatus::Paused => 2,
        quack_agent::youtube::YouTubeStatus::Idle
        | quack_agent::youtube::YouTubeStatus::Browsing => 0,
    }
}

#[allow(clippy::too_many_arguments)]
async fn post_lounge_playback_state(
    youtube: &YouTubeService,
    player: &YouTubePlayer,
    session: &mut YouTubeLoungeBindSession,
    sync_state: &mut LoungePlaybackSyncState,
    lounge_token: &str,
    screen_id_secret: Option<&str>,
    device_id: &str,
    screen_name: &str,
) -> LoungePostOutcome {
    let st = youtube.playback_state();
    let buffering = matches!(st.status, quack_agent::youtube::YouTubeStatus::Playing)
        && !player.has_first_frame(st.video_id.as_deref());
    let code = lounge_state_code(&st, buffering);
    if let Err(err) = youtube
        .lounge_post_now_playing_state_with_secret(
            session,
            lounge_token,
            device_id,
            screen_name,
            screen_id_secret,
            &st,
            None,
            buffering,
        )
        .await
    {
        log::warn!(
            event = "yt_lounge_post_state_failed";
            "YouTube Lounge nowPlaying ack failed: {err}"
        );
        if err.is_invalid_screen_id_secret() {
            return LoungePostOutcome::InvalidScreenIdSecret;
        }
        return match err.is_session_expired().then(|| err.status_code()).flatten() {
            Some(status) => LoungePostOutcome::SessionExpired(status),
            None => LoungePostOutcome::TransientError,
        };
    }
    sync_state.last_video_id = st.video_id;
    sync_state.last_state_code = code;
    sync_state.last_pos_secs = st.position_secs;
    sync_state.last_sent_at = Some(tokio::time::Instant::now());
    if code == 0 {
        sync_state.active = false;
    }
    LoungePostOutcome::Acked
}

#[allow(clippy::too_many_arguments)]
async fn maybe_sync_lounge_playback(
    youtube: &YouTubeService,
    player: &YouTubePlayer,
    session: &mut YouTubeLoungeBindSession,
    sync_state: &mut LoungePlaybackSyncState,
    lounge_token: &str,
    screen_id_secret: Option<&str>,
    device_id: &str,
    screen_name: &str,
) -> LoungePostOutcome {
    let st = youtube.playback_state();
    let buffering = matches!(st.status, quack_agent::youtube::YouTubeStatus::Playing)
        && !player.has_first_frame(st.video_id.as_deref());
    let code = lounge_state_code(&st, buffering);
    let elapsed_secs = sync_state
        .last_sent_at
        .map_or(u64::MAX, |t| t.elapsed().as_secs());
    let expected_pos = if sync_state.last_state_code == 1 {
        sync_state.last_pos_secs.saturating_add(elapsed_secs)
    } else {
        sync_state.last_pos_secs
    };
    let drift = st.position_secs.abs_diff(expected_pos);
    let should_send = st.video_id != sync_state.last_video_id
        || code != sync_state.last_state_code
        || (code == 1 && (drift >= 3 || elapsed_secs >= 5));
    if should_send {
        return post_lounge_playback_state(
            youtube,
            player,
            session,
            sync_state,
            lounge_token,
            screen_id_secret,
            device_id,
            screen_name,
        )
        .await;
    }
    LoungePostOutcome::NoPost
}

#[allow(clippy::too_many_arguments)]
async fn process_lounge_cmds(
    cmds: Vec<YouTubeLoungeCommand>,
    youtube: &YouTubeService,
    player: &YouTubePlayer,
    dial: &Arc<Mutex<Option<DialServer>>>,
    session: &mut YouTubeLoungeBindSession,
    sync_state: &mut LoungePlaybackSyncState,
    lounge_token: &str,
    screen_id_secret: Option<&str>,
    device_id: &str,
    screen_name: &str,
    stop_competing: &(dyn Fn() + Send + Sync),
    ui_wake: &(dyn Fn() + Send + Sync),
    kids_mode_blocker: Option<&ExternalReceiverBlocker>,
    volume_handler: Option<&LoungeVolumeHandler>,
) -> LoungePostOutcome {
    let is_blocked = || kids_mode_blocker.is_some_and(|f| f());
    let mut should_post_state = false;
    let mut pending_volume_ack: Option<(u8, bool)> = None;
    for cmd in cmds {
        if !matches!(
            cmd,
            YouTubeLoungeCommand::Noop
                | YouTubeLoungeCommand::SessionInit { .. }
                | YouTubeLoungeCommand::GSessionId { .. }
        ) {
            log::info!(
                event = "yt_lounge_command",
                cmd = cmd.event_name();
                "received YouTube Lounge command"
            );
        }
        match &cmd {
            YouTubeLoungeCommand::SetPlaylist { .. }
            | YouTubeLoungeCommand::Play
            | YouTubeLoungeCommand::Pause
            | YouTubeLoungeCommand::SeekTo { .. }
            | YouTubeLoungeCommand::Next
            | YouTubeLoungeCommand::Previous => {
                sync_state.active = true;
            }
            YouTubeLoungeCommand::GetNowPlaying | YouTubeLoungeCommand::GetVolume => {
                if let Some(handler) = volume_handler {
                    pending_volume_ack = Some(handler(None, None, None));
                }
            }
            YouTubeLoungeCommand::SetVolume {
                volume,
                delta,
                muted,
            } => {
                if let Some(handler) = volume_handler {
                    if is_blocked() {
                        pending_volume_ack = Some(handler(None, None, None));
                    } else {
                        pending_volume_ack = Some(handler(*volume, *delta, *muted));
                    }
                }
            }
            _ => {}
        }
        if let Some(true) = apply_lounge_command_with_blocker(
            cmd,
            youtube,
            Some(player),
            Some(dial),
            stop_competing,
            ui_wake,
            &is_blocked,
        )
        .await
        {
            should_post_state = true;
        }
    }
    let mut outcome = LoungePostOutcome::NoPost;
    if should_post_state {
        outcome = post_lounge_playback_state(
            youtube,
            player,
            session,
            sync_state,
            lounge_token,
            screen_id_secret,
            device_id,
            screen_name,
        )
        .await;
    }
    if !matches!(
        outcome,
        LoungePostOutcome::SessionExpired(_) | LoungePostOutcome::InvalidScreenIdSecret
    ) && let Some((vol, muted)) = pending_volume_ack
    {
        match youtube
            .lounge_post_volume_with_secret(
                session,
                lounge_token,
                device_id,
                screen_name,
                screen_id_secret,
                vol,
                muted,
            )
            .await
        {
            Ok(()) => {
                if matches!(outcome, LoungePostOutcome::NoPost) {
                    outcome = LoungePostOutcome::Acked;
                }
            }
            Err(err) => {
                log::warn!(
                    event = "yt_lounge_post_volume_failed";
                    "YouTube Lounge onVolumeChanged ack failed: {err}"
                );
                outcome = if err.is_invalid_screen_id_secret() {
                    LoungePostOutcome::InvalidScreenIdSecret
                } else {
                    match err.is_session_expired().then(|| err.status_code()).flatten() {
                        Some(status) => LoungePostOutcome::SessionExpired(status),
                        None => LoungePostOutcome::TransientError,
                    }
                };
            }
        }
    }
    outcome
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use quack_agent::youtube::{FixtureYouTubeProvider, YouTubeStatus, YouTubeViewerBackend};
    use std::future::ready;
    use tempfile::TempDir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn native_next_cast_queue_beats_related_videos_until_exhausted() {
        let yt = YouTubeService::with_fixture();
        let (_, commands) = quack_agent::youtube::parse_lounge_payload(
            r#"[[1,["setPlaylist",{"videoIds":"qkHeKids004,qkDuckSng01,qkPasta0003,qkLullaby02","currentIndex":1}]]]"#,
        );
        let cmd = commands.into_iter().next().unwrap();
        assert_eq!(apply_lounge_command(cmd, &yt, None, None, &|| {}, &|| {}).await, Some(true));
        let (state, launch, stop) = yt.playback_with_revisions();
        assert_eq!(state.video_id.as_deref(), Some("qkDuckSng01"));
        let unrelated = FixtureYouTubeProvider::default_videos().remove(0);
        yt.set_up_next_if_revisions(state.video_id.as_deref(), launch, stop, vec![unrelated]);
        for expected in ["qkPasta0003", "qkLullaby02"] {
            assert_eq!(yt.peek_next_video().unwrap().video_id, expected);
            let applied = apply_lounge_command(
                YouTubeLoungeCommand::Next, &yt, None, None, &|| {}, &|| {}
            ).await;
            assert_eq!(applied, Some(true));
            assert_eq!(yt.playback_state().video_id.as_deref(), Some(expected));
        }
        assert!(yt.peek_next_video().is_none());
    }

    #[tokio::test]
    async fn lounge_bind_denials_back_off_across_successful_credentials() {
        let mut backoff = LoungeBackoff::default();
        let mut refreshes = Vec::new();
        let mut waits = Vec::new();
        let mut attempts = 0;
        let result = backoff
            .bind_with_retry(
                false,
                |refresh| {
                    refreshes.push(refresh);
                    ready(Ok(refreshes.len()))
                },
                |creds| {
                    attempts += 1;
                    assert_eq!(creds, attempts);
                    ready(if attempts <= 6 {
                        Err("lounge bc/bind open HTTP 403 Forbidden".into())
                    } else {
                        Ok(creds)
                    })
                },
                |retry| {
                    assert_eq!(retry.event, "yt_lounge_bind_open_failed");
                    assert_eq!(retry.status, Some(403));
                    waits.push((retry.streak, retry.delay.as_secs()));
                    ready(())
                },
            )
            .await;
        assert_eq!(result, 7);
        assert_eq!(waits, [(1, 5), (2, 10), (3, 20), (4, 40), (5, 60), (6, 60)]);
        assert_eq!(refreshes, [false, true, false, false, false, false, false]);

        // Another denial before the stream connects must not force another refresh.
        for expected in [false, true] {
            let refresh = backoff
                .bind_with_retry(
                    true,
                    |refresh| ready(Ok(refresh)),
                    |refresh| ready(Ok(refresh)),
                    |_| async { panic!("unexpected retry") },
                )
                .await;
            assert_eq!(refresh, expected);
            backoff.stream_connected();
        }
    }

    #[tokio::test]
    async fn lounge_bind_only_resets_after_stream_connects() {
        let mut backoff = LoungeBackoff::default();
        let mut loads = [Err("registration unavailable".into()), Ok(()), Ok(())].into_iter();
        let mut binds = [
            Err("lounge bc/bind open HTTP 503 Unavailable".into()),
            Ok(()),
        ]
        .into_iter();
        let mut retries = Vec::new();
        backoff
            .bind_with_retry(
                false,
                |refresh| {
                    assert!(!refresh);
                    ready(loads.next().unwrap())
                },
                |()| ready(binds.next().unwrap()),
                |retry| {
                    retries.push((retry.event, retry.status, retry.delay.as_secs()));
                    ready(())
                },
            )
            .await;
        assert_eq!(
            retries,
            [
                ("yt_lounge_register_retry", None, 5),
                ("yt_lounge_bind_open_failed", Some(503), 10),
            ]
        );
        let failure = backoff.failed("yt_lounge_stream_error", "timeout");
        assert_eq!(failure.delay, Duration::from_secs(20));
        backoff.stream_connected();
        let failure = backoff.failed("yt_lounge_stream_error", "timeout");
        assert_eq!(failure.delay, Duration::from_secs(5));
    }

    #[tokio::test]
    async fn lounge_bind_pending_retry_can_be_cancelled_without_reopening() {
        let stop = Notify::new();
        let mut backoff = LoungeBackoff {
            streak: u32::MAX,
            ..Default::default()
        };
        let mut attempts = 0;
        let attempt = backoff.bind_with_retry(
            false,
            |_| ready(Ok(())),
            |()| {
                attempts += 1;
                assert_eq!(attempts, 1);
                ready(Err::<(), _>(
                    "lounge bc/bind open HTTP 401 Unauthorized".into(),
                ))
            },
            |retry| {
                assert_eq!(retry.streak, u32::MAX);
                assert_eq!(retry.delay, Duration::from_secs(60));
                stop.notify_waiters();
                tokio::time::sleep(retry.delay)
            },
        );
        let result = tokio::time::timeout(Duration::from_secs(1), until_stopped(&stop, attempt))
            .await
            .expect("shutdown must interrupt the capped wait");
        assert_eq!(result, None);
        assert_eq!(attempts, 1);
    }

    #[tokio::test]
    async fn a_later_stream_denial_can_recover_after_an_idle_post_outage() {
        let mut backoff = LoungeBackoff::default();
        for is_post in [true, false] {
            backoff.stream_connected();
            let expiry = backoff.session_expired(403, is_post);
            let refreshed = backoff.bind_with_retry(
                expiry.force_token_refresh,
                |refresh| ready(Ok(refresh)),
                |refresh| ready(Ok(refresh)),
                |_| async { panic!("unexpected bind retry") },
            ).await;
            assert!(refreshed, "separate stream outage lost its refresh");
        }
    }

    #[tokio::test]
    async fn lounge_post_denials_preserve_backoff_and_refresh_cap_across_stream_reconnects() {
        let mut backoff = LoungeBackoff::default();
        let mut refreshes = Vec::new();
        let mut delays = Vec::new();
        let mut force_token_refresh = false;

        for _ in 0..8 {
            let refreshed = backoff
                .bind_with_retry(
                    std::mem::take(&mut force_token_refresh),
                    |refresh| {
                        refreshes.push(refresh);
                        ready(Ok(refresh))
                    },
                    |refresh| ready(Ok(refresh)),
                    |_| async { panic!("unexpected bind retry") },
                )
                .await;
            let _ = refreshed;
            // Re-opening the GET stream succeeds, but POST ack keeps returning 403.
            backoff.stream_connected();
            let expiry = backoff.session_expired(403, true);
            assert_eq!(expiry.force_token_refresh, delays.is_empty());
            force_token_refresh |= expiry.force_token_refresh;
            delays.push(expiry.delay.map(|d| d.as_secs()));
        }

        assert_eq!(
            refreshes,
            [false, true, false, false, false, false, false, false]
        );
        assert_eq!(
            delays,
            [
                None,
                Some(1),
                Some(2),
                Some(4),
                Some(8),
                Some(16),
                Some(30),
                Some(30),
            ]
        );

        // Once a POST ack actually succeeds, both the forced-refresh cap and expiry streak reset.
        backoff.post_ack_succeeded();
        let refreshed = backoff
            .bind_with_retry(
                true,
                |refresh| ready(Ok(refresh)),
                |refresh| ready(Ok(refresh)),
                |_| async { panic!("unexpected bind retry") },
            )
            .await;
        assert!(refreshed);
        let first_again = backoff.session_expired(403, false);
        assert_eq!(first_again.streak, 1);
        assert_eq!(first_again.delay, None);

        // A non-POST stream_open denial resets cleanly once stream_connected succeeds.
        backoff.stream_connected();
        let after_stream_recovery = backoff.session_expired(403, false);
        assert_eq!(after_stream_recovery.streak, 1);
        assert_eq!(after_stream_recovery.delay, None);

        // Saturated streak caps cleanly at 30 s without overflowing.
        backoff.post_denials = u32::MAX;
        let saturated = backoff.session_expired(403, true);
        assert_eq!(saturated.streak, u32::MAX);
        assert_eq!(saturated.delay, Some(Duration::from_secs(30)));
    }

    #[tokio::test]
    async fn lounge_persistent_bind_open_403_stays_disconnected_and_cancels_cleanly() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let _yt_lock = crate::youtube_player::NATIVE_YT_TEST_LOCK.lock().await;
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();
        let base_url = format!("http://{addr}");

        let token_fetches = Arc::new(AtomicUsize::new(0));
        let bind_denials = Arc::new(AtomicUsize::new(0));
        let first_denial = Arc::new(Notify::new());
        let token_fetches_srv = Arc::clone(&token_fetches);
        let bind_denials_srv = Arc::clone(&bind_denials);
        let first_denial_srv = Arc::clone(&first_denial);

        let srv_task = tokio::spawn(async move {
            while let Ok((mut sock, _)) = server.accept().await {
                let token_fetches = Arc::clone(&token_fetches_srv);
                let bind_denials = Arc::clone(&bind_denials_srv);
                let first_denial = Arc::clone(&first_denial_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    if first.starts_with("GET /api/lounge/pairing/generate_screen_id") {
                        let body = "screen-bind-403";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if first.starts_with("POST /api/lounge/pairing/get_lounge_token_batch")
                    {
                        token_fetches.fetch_add(1, Ordering::SeqCst);
                        let body = serde_json::json!({
                            "screens": [{
                                "screenId": "screen-bind-403",
                                "loungeToken": "lounge-tok-bind-403",
                                "expiration": 9_999_999_999_000u64
                            }]
                        })
                        .to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if first.starts_with("POST /api/lounge/pairing/get_pairing_code") {
                        let body = "111222333444";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if first.starts_with("POST /api/lounge/bc/bind") {
                        let resp =
                            "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.flush().await;
                        if bind_denials.fetch_add(1, Ordering::SeqCst) == 0 {
                            first_denial.notify_one();
                        }
                    }
                });
            }
        });

        let yt = Arc::new(
            YouTubeService::with_backend(
                Arc::new(FixtureYouTubeProvider::default()),
                YouTubeViewerBackend::NativeGStreamer,
                None,
            )
            .unwrap()
            .with_innertube_base_url(&base_url)
            .unwrap(),
        );
        let dir = TempDir::new().unwrap();
        let player = YouTubePlayer::new(
            dir.path().to_path_buf(),
            Arc::clone(&yt),
            None,
            tokio::runtime::Handle::current(),
            0.0,
            Arc::new(|| {}),
        );
        let dial = Arc::new(Mutex::new(None));
        let ever_connected = Arc::new(AtomicBool::new(false));
        let ever_connected_cb = Arc::clone(&ever_connected);
        let yt_cb = Arc::clone(&yt);
        let lounge = YouTubeLounge::start(
            dir.path().to_path_buf(),
            "dev-bind-403".into(),
            "QuackBind403".into(),
            &tokio::runtime::Handle::current(),
            Arc::clone(&yt),
            player.clone(),
            dial,
            Arc::new(|| {}),
            Arc::new(move || {
                if yt_cb.lounge_public_status().connected {
                    ever_connected_cb.store(true, Ordering::SeqCst);
                }
            }),
            None,
        );

        tokio::time::timeout(Duration::from_secs(3), first_denial.notified())
            .await
            .expect("expected initial bind_open HTTP 403");
        tokio::time::sleep(Duration::from_millis(50)).await;

        let pub_st = yt.lounge_public_status();
        assert!(!pub_st.connected);
        assert!(!ever_connected.load(Ordering::SeqCst));
        assert_eq!(pub_st.screen_id.as_deref(), Some("screen-bind-403"));
        assert_eq!(pub_st.pairing_code.as_deref(), Some("111 222 333 444"));
        assert_eq!(token_fetches.load(Ordering::SeqCst), 1);

        // Shut down during the 5 s retry sleep; no further bind attempts may occur.
        lounge.shutdown();
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(bind_denials.load(Ordering::SeqCst), 1);
        assert!(!yt.lounge_public_status().connected);

        srv_task.abort();
        player.shutdown();
    }

    #[tokio::test]
    async fn lounge_persistent_stream_open_403_never_reports_connected_and_cancels_cleanly() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let _yt_lock = crate::youtube_player::NATIVE_YT_TEST_LOCK.lock().await;
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();
        let base_url = format!("http://{addr}");

        let token_fetches = Arc::new(AtomicUsize::new(0));
        let stream_denials = Arc::new(AtomicUsize::new(0));
        let third_denial = Arc::new(Notify::new());
        let token_fetches_srv = Arc::clone(&token_fetches);
        let stream_denials_srv = Arc::clone(&stream_denials);
        let third_denial_srv = Arc::clone(&third_denial);

        let srv_task = tokio::spawn(async move {
            while let Ok((mut sock, _)) = server.accept().await {
                let token_fetches = Arc::clone(&token_fetches_srv);
                let stream_denials = Arc::clone(&stream_denials_srv);
                let third_denial = Arc::clone(&third_denial_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    if first.starts_with("GET /api/lounge/pairing/generate_screen_id") {
                        let body = "screen-stream-403";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if first.starts_with("POST /api/lounge/pairing/get_lounge_token_batch")
                    {
                        token_fetches.fetch_add(1, Ordering::SeqCst);
                        let body = serde_json::json!({
                            "screens": [{
                                "screenId": "screen-stream-403",
                                "loungeToken": "lounge-tok-stream-403",
                                "expiration": 9_999_999_999_000u64
                            }]
                        })
                        .to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if first.starts_with("POST /api/lounge/pairing/get_pairing_code") {
                        let body = "999888777666";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if first.starts_with("POST /api/lounge/bc/bind")
                        && !first.contains("SID=")
                    {
                        let frame =
                            "[[0,[\"c\",\"sid-stream-403\",\"\",8]],[1,[\"S\",\"gsess-403\"]]]";
                        let body = format!("{}\n{}", frame.len(), frame);
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if first.starts_with("GET /api/lounge/bc/bind") {
                        let resp =
                            "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.flush().await;
                        if stream_denials.fetch_add(1, Ordering::SeqCst) + 1 == 3 {
                            third_denial.notify_one();
                        }
                    }
                });
            }
        });

        let yt = Arc::new(
            YouTubeService::with_backend(
                Arc::new(FixtureYouTubeProvider::default()),
                YouTubeViewerBackend::NativeGStreamer,
                None,
            )
            .unwrap()
            .with_innertube_base_url(&base_url)
            .unwrap(),
        );
        let dir = TempDir::new().unwrap();
        let player = YouTubePlayer::new(
            dir.path().to_path_buf(),
            Arc::clone(&yt),
            None,
            tokio::runtime::Handle::current(),
            0.0,
            Arc::new(|| {}),
        );
        let dial = Arc::new(Mutex::new(None));
        let ever_connected = Arc::new(AtomicBool::new(false));
        let ever_connected_cb = Arc::clone(&ever_connected);
        let yt_cb = Arc::clone(&yt);
        let lounge = YouTubeLounge::start(
            dir.path().to_path_buf(),
            "dev-stream-403".into(),
            "QuackStream403".into(),
            &tokio::runtime::Handle::current(),
            Arc::clone(&yt),
            player.clone(),
            dial,
            Arc::new(|| {}),
            Arc::new(move || {
                if yt_cb.lounge_public_status().connected {
                    ever_connected_cb.store(true, Ordering::SeqCst);
                }
            }),
            None,
        );

        let yt_watch = Arc::clone(&yt);
        let ever_connected_watch = Arc::clone(&ever_connected);
        let watch_task = tokio::spawn(async move {
            loop {
                if yt_watch.lounge_public_status().connected {
                    ever_connected_watch.store(true, Ordering::SeqCst);
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });

        tokio::time::timeout(Duration::from_secs(5), third_denial.notified())
            .await
            .expect("expected 3 stream_open HTTP 403 denials");
        lounge.shutdown();
        watch_task.abort();

        let denials_at_shutdown = stream_denials.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(150)).await;

        assert!(
            !ever_connected.load(Ordering::SeqCst),
            "connected must stay false when GET /api/lounge/bc/bind persistently returns 403"
        );
        assert!(!yt.lounge_public_status().connected);
        assert_eq!(
            yt.lounge_public_status().screen_id.as_deref(),
            Some("screen-stream-403")
        );
        assert_eq!(
            yt.lounge_public_status().pairing_code.as_deref(),
            Some("999 888 777 666")
        );
        assert_eq!(
            token_fetches.load(Ordering::SeqCst),
            2,
            "must force at most one token refresh per outage (1 initial + 1 forced)"
        );
        assert_eq!(
            stream_denials.load(Ordering::SeqCst),
            denials_at_shutdown,
            "shutdown must cancel pending backoff without reopening"
        );

        srv_task.abort();
        player.shutdown();
    }

    #[tokio::test]
    async fn lounge_persistent_post_ack_403_backs_off_without_refresh_storm() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let _yt_lock = crate::youtube_player::NATIVE_YT_TEST_LOCK.lock().await;
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();
        let base_url = format!("http://{addr}");

        let token_fetches = Arc::new(AtomicUsize::new(0));
        let post_denials = Arc::new(AtomicUsize::new(0));
        let denial_times = Arc::new(Mutex::new(Vec::<tokio::time::Instant>::new()));
        let third_denial = Arc::new(Notify::new());
        let token_fetches_srv = Arc::clone(&token_fetches);
        let post_denials_srv = Arc::clone(&post_denials);
        let denial_times_srv = Arc::clone(&denial_times);
        let third_denial_srv = Arc::clone(&third_denial);

        let srv_task = tokio::spawn(async move {
            while let Ok((mut sock, _)) = server.accept().await {
                let token_fetches = Arc::clone(&token_fetches_srv);
                let post_denials = Arc::clone(&post_denials_srv);
                let denial_times = Arc::clone(&denial_times_srv);
                let third_denial = Arc::clone(&third_denial_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    if first.starts_with("GET /api/lounge/pairing/generate_screen_id") {
                        let body = "screen-post-403";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if first.starts_with("POST /api/lounge/pairing/get_lounge_token_batch")
                    {
                        token_fetches.fetch_add(1, Ordering::SeqCst);
                        let body = serde_json::json!({
                            "screens": [{
                                "screenId": "screen-post-403",
                                "loungeToken": "lounge-tok-post-403",
                                "expiration": 9_999_999_999_000u64
                            }]
                        })
                        .to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if first.starts_with("POST /api/lounge/pairing/get_pairing_code") {
                        let body = "555666777888";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if first.starts_with("POST /api/lounge/bc/bind")
                        && !first.contains("SID=")
                    {
                        let frame =
                            "[[0,[\"c\",\"sid-post-403\",\"\",8]],[1,[\"S\",\"gsess-post\"]]]";
                        let body = format!("{}\n{}", frame.len(), frame);
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if first.starts_with("GET /api/lounge/bc/bind") {
                        let frame = "[[2,[\"getVolume\"]]]";
                        let wire = format!("{}\n{frame}", frame.len());
                        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nTransfer-Encoding: chunked\r\n\r\n";
                        if sock.write_all(head.as_bytes()).await.is_err() {
                            return;
                        }
                        let chunk = format!("{:x}\r\n{wire}\r\n", wire.len());
                        if sock.write_all(chunk.as_bytes()).await.is_err() {
                            return;
                        }
                        let _ = sock.flush().await;
                        tokio::time::sleep(Duration::from_secs(5)).await;
                    } else if first.starts_with("POST /api/lounge/bc/bind") {
                        let resp =
                            "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.flush().await;
                        denial_times.lock().unwrap().push(tokio::time::Instant::now());
                        if post_denials.fetch_add(1, Ordering::SeqCst) + 1 == 3 {
                            third_denial.notify_one();
                        }
                    }
                });
            }
        });

        let yt = Arc::new(
            YouTubeService::with_backend(
                Arc::new(FixtureYouTubeProvider::default()),
                YouTubeViewerBackend::NativeGStreamer,
                None,
            )
            .unwrap()
            .with_innertube_base_url(&base_url)
            .unwrap(),
        );
        let dir = TempDir::new().unwrap();
        let player = YouTubePlayer::new(
            dir.path().to_path_buf(),
            Arc::clone(&yt),
            None,
            tokio::runtime::Handle::current(),
            0.0,
            Arc::new(|| {}),
        );
        let dial = Arc::new(Mutex::new(None));
        let lounge = YouTubeLounge::start_with_volume(
            dir.path().to_path_buf(),
            "dev-post-403".into(),
            "QuackPost403".into(),
            &tokio::runtime::Handle::current(),
            Arc::clone(&yt),
            player.clone(),
            dial,
            Arc::new(|| {}),
            Arc::new(|| {}),
            None,
            Some(Arc::new(|_, _, _| (50, false))),
        );

        tokio::time::timeout(Duration::from_secs(5), third_denial.notified())
            .await
            .expect("expected 3 POST ack HTTP 403 denials");
        lounge.shutdown();

        let denials_at_shutdown = post_denials.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(150)).await;

        assert_eq!(
            token_fetches.load(Ordering::SeqCst),
            2,
            "persistent POST 403 must not trigger a forced token refresh on every reconnect"
        );
        {
            let times = denial_times.lock().unwrap();
            assert!(times.len() >= 3);
            let gap = times[2].duration_since(times[1]);
            assert!(
                gap >= Duration::from_millis(800),
                "second POST 403 must back off >= 1 s before third attempt, got {gap:?}"
            );
        }
        assert_eq!(
            post_denials.load(Ordering::SeqCst),
            denials_at_shutdown,
            "shutdown must cancel pending POST expiry backoff without reopening"
        );
        assert!(!yt.lounge_public_status().connected);

        srv_task.abort();
        player.shutdown();
    }

    #[tokio::test]
    async fn registers_persists_with_0600_and_dispatches_set_playlist() {
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();
        let base_url = format!("http://{addr}");

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = server.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    let (status, ctype, body) = if first.starts_with("GET /api/lounge/pairing/generate_screen_id") {
                        ("200 OK", "text/plain", "screen-quack-01".to_string())
                    } else if first.starts_with("POST /api/lounge/pairing/get_lounge_token_batch") {
                        (
                            "200 OK",
                            "application/json",
                            serde_json::json!({
                                "screens": [{
                                    "screenId": "screen-quack-01",
                                    "loungeToken": "lounge-tok-abc",
                                    "expiration": 9_999_999_999_000u64
                                }]
                            })
                            .to_string(),
                        )
                    } else if first.starts_with("POST /api/lounge/bc/bind") && req.contains("count=0") {
                        let frame = "[[0,[\"c\",\"sid-1\",\"\",8]],[1,[\"S\",\"gsess-1\"]],[2,[\"setPlaylist\",{\"videoId\":\"dQw4w9WgXcQ\",\"currentTime\":25}]]]";
                        ("200 OK", "text/plain", format!("{}\n{}", frame.len(), frame))
                    } else {
                        ("200 OK", "text/plain", String::new())
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let yt = YouTubeService::with_backend(
            Arc::new(FixtureYouTubeProvider::default()),
            YouTubeViewerBackend::NativeGStreamer,
            None,
        )
        .unwrap()
        .with_innertube_base_url(&base_url)
        .unwrap();

        let dir = TempDir::new().unwrap();
        let creds = load_or_register_credentials(dir.path(), &yt).await.unwrap();
        assert_eq!(creds.screen_id, "screen-quack-01");
        assert_eq!(creds.lounge_token, "lounge-tok-abc");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dir.path().join(LOUNGE_CREDS_FILE))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Reloading from disk reuses cached fresh credentials without network changes.
        let reloaded = load_or_register_credentials(dir.path(), &yt).await.unwrap();
        assert_eq!(reloaded, creds);

        let (_session, cmds) = yt
            .lounge_bind_open(&creds.screen_id, &creds.lounge_token, "dev-1", "Quack")
            .await
            .unwrap();
        let mut stopped = false;
        for cmd in cmds {
            let _ = apply_lounge_command(
                cmd,
                &yt,
                None,
                None,
                &|| {},
                &|| {},
            )
            .await;
            stopped = true;
        }
        assert!(stopped);
        let st = yt.playback_state();
        assert_eq!(st.status, YouTubeStatus::Playing);
        assert_eq!(st.video_id.as_deref(), Some("dQw4w9WgXcQ"));
        assert_eq!(st.position_secs, 25);

        yt.set_up_next(vec![quack_agent::youtube::YouTubeVideo {
            category: String::new(),
            video_id: "qkLullaby02".into(),
            title: "Lullaby".into(),
            channel: "Quiet".into(),
            channel_id: None,
            duration_secs: 1800,
            thumb_url: "https://i.ytimg.com/vi/qkLullaby02/hqdefault.jpg".into(),
        }]);
        assert_eq!(
            apply_lounge_command(YouTubeLoungeCommand::Next, &yt, None, None, &|| {}, &|| {}).await,
            Some(true)
        );
        assert_eq!(yt.playback_state().video_id.as_deref(), Some("qkLullaby02"));

        assert_eq!(
            apply_lounge_command(YouTubeLoungeCommand::Previous, &yt, None, None, &|| {}, &|| {})
                .await,
            Some(true)
        );
        assert_eq!(yt.playback_state().video_id.as_deref(), Some("dQw4w9WgXcQ"));

        // Verify Lounge SetPlaylist / Next / Previous fence YouTubePlayer launches against revisions.
        let _yt_lock = crate::youtube_player::NATIVE_YT_TEST_LOCK.lock().await;
        let p_dir = std::env::temp_dir().join(format!(
            "quack-lounge-player-fence-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&p_dir);
        fs::create_dir_all(&p_dir).unwrap();
        let yt_arc = Arc::new(yt);
        let player = YouTubePlayer::new(
            p_dir.clone(),
            Arc::clone(&yt_arc),
            None,
            tokio::runtime::Handle::current(),
            0.35,
            Arc::new(|| {}),
        );
        yt_arc.set_up_next(vec![quack_agent::youtube::YouTubeVideo {
            category: String::new(),
            video_id: "qkLullaby02".into(),
            title: "Lullaby".into(),
            channel: "Quiet".into(),
            channel_id: None,
            duration_secs: 1800,
            thumb_url: "https://i.ytimg.com/vi/qkLullaby02/hqdefault.jpg".into(),
        }]);
        assert_eq!(
            apply_lounge_command(
                YouTubeLoungeCommand::SetPlaylist {
                    video_id: "qkDuckSng01".into(),
                    current_time_secs: 12,
                    playlist: Default::default(),
                },
                &yt_arc,
                Some(&player),
                None,
                &|| {},
                &|| {},
            )
            .await,
            Some(true)
        );
        assert_eq!(
            apply_lounge_command(
                YouTubeLoungeCommand::Next,
                &yt_arc,
                Some(&player),
                None,
                &|| {},
                &|| {},
            )
            .await,
            Some(true)
        );
        assert_eq!(yt_arc.playback_state().video_id.as_deref(), Some("qkLullaby02"));
        assert_eq!(
            apply_lounge_command(
                YouTubeLoungeCommand::Previous,
                &yt_arc,
                Some(&player),
                None,
                &|| {},
                &|| {},
            )
            .await,
            Some(true)
        );
        assert_eq!(yt_arc.playback_state().video_id.as_deref(), Some("qkDuckSng01"));
        player.shutdown();
        let _ = fs::remove_dir_all(&p_dir);
    }

    #[tokio::test]
    async fn superseded_dial_launch_and_lounge_playlist_never_commit_or_stop_competing() {
        use std::net::Ipv4Addr;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpStream;

        struct GateCatalog {
            gate_enabled: AtomicBool,
            entered: Arc<tokio::sync::Notify>,
            release: Arc<tokio::sync::Notify>,
        }

        #[async_trait::async_trait]
        impl quack_agent::youtube::YouTubeCatalogProvider for GateCatalog {
            async fn search(
                &self,
                _query: &str,
                _limit: usize,
            ) -> Result<Vec<quack_agent::youtube::YouTubeVideo>, String> {
                Ok(Vec::new())
            }

            async fn get_video(
                &self,
                video_id: &str,
            ) -> Result<Option<quack_agent::youtube::YouTubeVideo>, String> {
                if self.gate_enabled.load(Ordering::Acquire) {
                    self.entered.notify_one();
                    self.release.notified().await;
                }
                Ok(Some(quack_agent::youtube::YouTubeVideo {
                    category: String::new(),
                    video_id: video_id.to_string(),
                    title: "Gated Video".into(),
                    channel: "Cast".into(),
                    channel_id: None,
                    duration_secs: 60,
                    thumb_url: format!("https://i.ytimg.com/vi/{video_id}/hqdefault.jpg"),
                }))
            }
        }

        async fn send_dial_http(addr: std::net::SocketAddrV4, req: String) -> String {
            let mut client = TcpStream::connect(addr).await.unwrap();
            client.write_all(req.as_bytes()).await.unwrap();
            let mut buf = Vec::new();
            let _ = client.read_to_end(&mut buf).await.unwrap();
            String::from_utf8(buf).unwrap()
        }

        let _yt_lock = crate::youtube_player::NATIVE_YT_TEST_LOCK.lock().await;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_port = listener.local_addr().unwrap().port();
        drop(listener);
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let catalog = Arc::new(GateCatalog {
            gate_enabled: AtomicBool::new(true),
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        });
        let yt = Arc::new(
            YouTubeService::with_backend(
                catalog.clone(),
                YouTubeViewerBackend::NativeGStreamer,
                None,
            )
            .unwrap()
            .with_innertube_base_url(format!("http://127.0.0.1:{closed_port}"))
            .unwrap(),
        );
        yt.set_viewer_ready(true);

        let p_dir = std::env::temp_dir().join(format!(
            "quack-lounge-dial-race-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&p_dir);
        fs::create_dir_all(&p_dir).unwrap();
        let player = YouTubePlayer::new(
            p_dir.clone(),
            Arc::clone(&yt),
            None,
            tokio::runtime::Handle::current(),
            0.35,
            Arc::new(|| {}),
        );

        let (dial_srv, mut events) = DialServer::start(
            crate::dial::DialConfig {
                friendly_name: "Quack".into(),
                uuid: "11111111-1111-4111-8111-111111111111".into(),
                lan_ip: Ipv4Addr::LOCALHOST,
                port: 0,
            },
            tokio::sync::watch::channel(true).1,
        )
        .await
        .unwrap();
        let dial_addr = dial_srv.local_addr();
        let post_resp = send_dial_http(
            dial_addr,
            format!(
                "POST /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nContent-Type: text/plain\r\nContent-Length: 13\r\nConnection: close\r\n\r\nv=dQw4w9WgXcQ"
            ),
        )
        .await;
        assert!(post_resp.starts_with("HTTP/1.1 201"));
        let dial_event = events.try_recv().unwrap();
        let url = match dial_event {
            crate::dial::DialEvent::LaunchYouTube { ref url, .. } => url.clone(),
            crate::dial::DialEvent::StopYouTube { .. } => panic!("expected LaunchYouTube"),
        };
        let params = crate::dial::parse_launch_params(&url);
        let dial = Arc::new(Mutex::new(Some(dial_srv)));

        let stop_calls = Arc::new(AtomicUsize::new(0));
        let stop_calls_cb = Arc::clone(&stop_calls);
        let stop_competing: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            stop_calls_cb.fetch_add(1, Ordering::SeqCst);
        });
        let expected_revs = (yt.launch_revision(), yt.stop_revision());

        let _ = YouTubeLounge::dispatch_dial_launch(
            dial_event,
            params,
            expected_revs,
            &tokio::runtime::Handle::current(),
            &yt,
            &player,
            &dial,
            Arc::clone(&stop_competing),
            Arc::new(|| {}),
        );
        entered.notified().await;

        // Client sends DELETE /apps/YouTube/run while dispatch_dial_launch awaits get_video().
        let del_resp = send_dial_http(
            dial_addr,
            format!(
                "DELETE /apps/YouTube/run HTTP/1.1\r\nHost: {dial_addr}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(del_resp.starts_with("HTTP/1.1 200"));
        let stop_ev = events.try_recv().unwrap();
        assert!(matches!(stop_ev, crate::dial::DialEvent::StopYouTube { .. }));

        release.notify_one();
        tokio::time::sleep(Duration::from_millis(40)).await;

        assert_eq!(
            yt.playback_state().status,
            YouTubeStatus::Idle,
            "superseded DIAL launch must not commit after DELETE"
        );
        assert_eq!(
            stop_calls.load(Ordering::SeqCst),
            0,
            "superseded DIAL launch must not invoke stop_competing"
        );
        {
            let guard = dial.lock().unwrap();
            let srv = guard.as_ref().unwrap();
            srv.mark_youtube_running("dQw4w9WgXcQ");
            assert!(
                srv.event_is_current(&stop_ev),
                "StopYouTube must stay current while pending despite mark_youtube_running"
            );
            assert!(srv.consume_if_event_current(&stop_ev, || ()).is_some());
        }

        // Lounge SetPlaylist superseded by stop() during get_video() must not commit or call stop_competing().
        let yt_lounge = Arc::clone(&yt);
        let player_lounge = player.clone();
        let stop_calls_lounge = Arc::clone(&stop_calls);
        let lounge_task = tokio::spawn(async move {
            apply_lounge_command(
                YouTubeLoungeCommand::SetPlaylist {
                    video_id: "dQw4w9WgXcQ".into(),
                    current_time_secs: 9,
                    playlist: Default::default(),
                },
                &yt_lounge,
                Some(&player_lounge),
                None,
                &move || {
                    stop_calls_lounge.fetch_add(1, Ordering::SeqCst);
                },
                &|| {},
            )
            .await
        });
        entered.notified().await;
        let _ = yt.stop();
        release.notify_one();
        assert_eq!(lounge_task.await.unwrap(), Some(false));
        assert_eq!(
            stop_calls.load(Ordering::SeqCst),
            0,
            "superseded Lounge SetPlaylist must not invoke stop_competing"
        );
        assert_eq!(yt.playback_state().status, YouTubeStatus::Idle);

        // Live DIAL launch invokes `stop_competing` strictly while BOTH `yt.is_playback_locked()`
        // and `dial` + `DialServer::state` locks hold (zero post-release preemption window).
        let yt_preempt_dial = Arc::clone(&yt);
        let dial_preempt_chk = Arc::clone(&dial);
        let dial_state_locked_probe = dial.lock().unwrap().as_ref().unwrap().state_lock_probe();
        let dial_state_probe_live = Arc::clone(&dial_state_locked_probe);
        let locked_during_dial_preempt = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let locked_during_dial_preempt_cb = Arc::clone(&locked_during_dial_preempt);
        let stop_competing_dial_live: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let pb_locked = yt_preempt_dial.is_playback_locked();
            let dial_mutex_locked = dial_preempt_chk.try_lock().is_err();
            let dial_state_locked = dial_state_probe_live();
            if pb_locked && dial_mutex_locked && dial_state_locked {
                locked_during_dial_preempt_cb.store(true, Ordering::SeqCst);
            }
        });
        let post2 = send_dial_http(
            dial_addr,
            format!(
                "POST /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nContent-Type: text/plain\r\nContent-Length: 13\r\nConnection: close\r\n\r\nv=qkLullaby02"
            ),
        )
        .await;
        assert!(post2.starts_with("HTTP/1.1 201"));
        let ev_v2 = events.try_recv().unwrap();
        let params_v2 = match ev_v2 {
            crate::dial::DialEvent::LaunchYouTube { ref url, .. } => crate::dial::parse_launch_params(url),
            crate::dial::DialEvent::StopYouTube { .. } => panic!("expected LaunchYouTube"),
        };
        let rev_v2 = (yt.launch_revision(), yt.stop_revision());
        let _ = YouTubeLounge::dispatch_dial_launch(
            ev_v2,
            params_v2,
            rev_v2,
            &tokio::runtime::Handle::current(),
            &yt,
            &player,
            &dial,
            stop_competing_dial_live,
            Arc::new(|| {}),
        );
        entered.notified().await;
        release.notify_one();
        for _ in 0..40 {
            if locked_during_dial_preempt.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            locked_during_dial_preempt.load(Ordering::SeqCst),
            "DIAL stop_competing must execute atomically while holding both playback and DIAL state locks"
        );

        // Live Lounge SetPlaylist invokes `stop_competing` strictly while `yt.is_playback_locked()`.
        let locked_during_lounge_preempt = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let locked_during_lounge_cb = Arc::clone(&locked_during_lounge_preempt);
        let yt_preempt_lounge = Arc::clone(&yt);
        let yt_l2 = Arc::clone(&yt);
        let player_l2 = player.clone();
        let l2_task = tokio::spawn(async move {
            apply_lounge_command(
                YouTubeLoungeCommand::SetPlaylist {
                    video_id: "dQw4w9WgXcQ".into(),
                    current_time_secs: 3,
                    playlist: Default::default(),
                },
                &yt_l2,
                Some(&player_l2),
                None,
                &move || {
                    if yt_preempt_lounge.is_playback_locked() {
                        locked_during_lounge_cb.store(true, Ordering::SeqCst);
                    }
                },
                &|| {},
            )
            .await
        });
        entered.notified().await;
        release.notify_one();
        assert_eq!(l2_task.await.unwrap(), Some(true));
        assert!(
            locked_during_lounge_preempt.load(Ordering::SeqCst),
            "Lounge stop_competing must execute atomically while holding playback lock"
        );

        // Stale StopYouTube superseded by a newer POST must NOT stop replacement playback when checked
        // atomically through `player.stop_if_current` + `consume_if_event_current`.
        catalog.gate_enabled.store(false, Ordering::Release);
        let del2 = send_dial_http(
            dial_addr,
            format!(
                "DELETE /apps/YouTube/run HTTP/1.1\r\nHost: {dial_addr}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(del2.starts_with("HTTP/1.1 200"));
        let stale_stop_ev = events.try_recv().unwrap();
        let post3 = send_dial_http(
            dial_addr,
            format!(
                "POST /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nContent-Type: text/plain\r\nContent-Length: 13\r\nConnection: close\r\n\r\nv=qkDuckSng01"
            ),
        )
        .await;
        assert!(post3.starts_with("HTTP/1.1 201"));
        let _post3_ev = events.try_recv().unwrap();
        let _ = yt.play(Some("qkDuckSng01"), None).await.unwrap();
        let stale_stopped = player.stop_if_current(|commit_stop| {
            let guard = dial.lock().unwrap();
            if let Some(srv) = guard.as_ref() {
                let _ = srv.consume_if_event_current(&stale_stop_ev, commit_stop);
            }
        });
        assert!(!stale_stopped, "stale StopYouTube superseded by POST must not stop replacement");
        assert_eq!(yt.playback_state().video_id.as_deref(), Some("qkDuckSng01"));

        // Live DELETE StopYouTube stops service + player and clears pending_stop_seq atomically.
        let del3 = send_dial_http(
            dial_addr,
            format!(
                "DELETE /apps/YouTube/run HTTP/1.1\r\nHost: {dial_addr}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(del3.starts_with("HTTP/1.1 200"));
        let live_stop_ev = events.try_recv().unwrap();
        let live_stopped = player.stop_if_current(|commit_stop| {
            let guard = dial.lock().unwrap();
            if let Some(srv) = guard.as_ref() {
                let _ = srv.consume_if_event_current(&live_stop_ev, || {
                    assert!(yt.is_playback_locked());
                    assert!(dial_state_locked_probe());
                    commit_stop();
                });
            }
        });
        assert!(live_stopped, "live StopYouTube must stop service + player atomically");
        assert_eq!(yt.playback_state().status, YouTubeStatus::Idle);
        dial.lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .mark_youtube_running("qkDuckSng01");
        assert!(
            send_dial_http(
                dial_addr,
                format!("GET /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nConnection: close\r\n\r\n"),
            )
            .await
            .contains("<state>running</state>"),
            "consume_if_event_current must clear pending_stop_seq after StopYouTube completes"
        );

        player.shutdown();
        let _ = fs::remove_dir_all(&p_dir);
    }

    #[tokio::test]
    async fn lounge_stop_video_and_running_publication_respect_dial_and_stop_revisions() {
        use quack_agent::youtube::FixtureYouTubeProvider;
        use std::net::Ipv4Addr;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpStream;

        async fn send_dial_http(addr: std::net::SocketAddrV4, req: String) -> String {
            let mut client = TcpStream::connect(addr).await.unwrap();
            client.write_all(req.as_bytes()).await.unwrap();
            let mut buf = Vec::new();
            let _ = client.read_to_end(&mut buf).await.unwrap();
            String::from_utf8(buf).unwrap()
        }

        let _yt_lock = crate::youtube_player::NATIVE_YT_TEST_LOCK.lock().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let innertube_port = listener.local_addr().unwrap().port();
        let player_gate = Arc::new(tokio::sync::Notify::new());
        let gate_srv = Arc::clone(&player_gate);
        let innertube_task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let gate = Arc::clone(&gate_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 256];
                    let _ = stream.read(&mut buf).await;
                    gate.notified().await;
                    let _ = stream
                        .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                });
            }
        });

        let yt = Arc::new(
            YouTubeService::with_backend(
                Arc::new(FixtureYouTubeProvider::default()),
                YouTubeViewerBackend::NativeGStreamer,
                None,
            )
            .unwrap()
            .with_innertube_base_url(format!("http://127.0.0.1:{innertube_port}"))
            .unwrap(),
        );
        yt.set_viewer_ready(true);

        let p_dir = std::env::temp_dir().join(format!(
            "quack-lounge-dial-order-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&p_dir);
        fs::create_dir_all(&p_dir).unwrap();
        let player = YouTubePlayer::new(
            p_dir.clone(),
            Arc::clone(&yt),
            None,
            tokio::runtime::Handle::current(),
            0.35,
            Arc::new(|| {}),
        );

        let rev_src: crate::dial::DialRevisionSource = Arc::new({
            let yt = Arc::clone(&yt);
            move || (yt.launch_revision(), yt.stop_revision())
        });
        let (dial_srv, mut events) = crate::dial::DialServer::start_with_revisions(
            crate::dial::DialConfig {
                friendly_name: "Quack".into(),
                uuid: "33333333-3333-4333-8333-333333333333".into(),
                lan_ip: Ipv4Addr::LOCALHOST,
                port: 0,
            },
            tokio::sync::watch::channel(true).1,
            Some(rev_src),
        )
        .await
        .unwrap();
        let dial_addr = dial_srv.local_addr();
        let dial = Arc::new(Mutex::new(Some(dial_srv)));

        // 3A. StopVideo stops service + player + DIAL atomically, while preserving newer POSTs
        // whose pending_launch_revs.stop_rev >= new_stop_rev.
        let _ = yt.play(Some("qkLullaby02"), None).await.unwrap();
        let (l0, s0) = (yt.launch_revision(), yt.stop_revision());
        assert!(player.activate_for_test("qkLullaby02", l0, s0));
        assert!(crate::youtube_player::is_active());
        dial.lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .mark_youtube_running_for_revisions("qkLullaby02", l0, s0);
        assert!(
            send_dial_http(
                dial_addr,
                format!("GET /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nConnection: close\r\n\r\n"),
            )
            .await
            .contains("<state>running</state>")
        );

        assert_eq!(
            apply_lounge_command(
                YouTubeLoungeCommand::StopVideo,
                &yt,
                Some(&player),
                Some(&dial),
                &|| {},
                &|| {},
            )
            .await,
            Some(true)
        );
        assert_eq!(yt.playback_state().status, YouTubeStatus::Idle);
        assert!(!crate::youtube_player::is_active());
        assert!(
            send_dial_http(
                dial_addr,
                format!("GET /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nConnection: close\r\n\r\n"),
            )
            .await
            .contains("<state>stopped</state>")
        );

        let cur_stop = yt.stop_revision();
        let post_newer = send_dial_http(
            dial_addr,
            format!(
                "POST /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nContent-Type: text/plain\r\nContent-Length: 13\r\nConnection: close\r\n\r\nv=qkDuckSng01"
            ),
        )
        .await;
        assert!(post_newer.starts_with("HTTP/1.1 201"));
        let ev_newer = events.try_recv().unwrap();
        assert!(matches!(
            ev_newer,
            crate::dial::DialEvent::LaunchYouTube { expected_revs: Some((_, r)), .. } if r == cur_stop
        ));
        dial.lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .mark_youtube_stopped_for_stop_rev(cur_stop);
        assert!(dial.lock().unwrap().as_ref().unwrap().event_is_current(&ev_newer));
        assert!(
            send_dial_http(
                dial_addr,
                format!("GET /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nConnection: close\r\n\r\n"),
            )
            .await
            .contains("<state>running</state>")
        );
        assert!(
            dial.lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .consume_if_event_current(&ev_newer, || ())
                .is_some()
        );
        dial.lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .mark_youtube_stopped_for_stop_rev(cur_stop + 1);
        assert!(
            send_dial_http(
                dial_addr,
                format!("GET /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nConnection: close\r\n\r\n"),
            )
            .await
            .contains("<state>stopped</state>")
        );

        // 3B. launch_player_for_revisions with Some(&player) and None must never publish
        // <state>running</state> after an intervening stop, and must record stop_rev when live.
        for with_player in [true, false] {
            let target_player = with_player.then_some(&player);
            let _ = yt.play(Some("qkLullaby02"), None).await.unwrap();
            let (l_live, s_live) = (yt.launch_revision(), yt.stop_revision());
            assert!(yt.stop());
            let s_after = yt.stop_revision();
            assert!(s_after > s_live);
            dial.lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .mark_youtube_stopped_for_stop_rev(s_after);
            assert!(!launch_player_for_revisions(
                target_player,
                &yt,
                "qkLullaby02",
                0,
                l_live,
                s_live,
                Some(&dial),
                &|| {},
            ));
            assert!(
                send_dial_http(
                    dial_addr,
                    format!("GET /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nConnection: close\r\n\r\n"),
                )
                .await
                .contains("<state>stopped</state>")
            );

            let _ = yt.play(Some("qkLullaby02"), None).await.unwrap();
            let (l_ok, s_ok) = (yt.launch_revision(), yt.stop_revision());
            assert!(launch_player_for_revisions(
                target_player,
                &yt,
                "qkLullaby02",
                0,
                l_ok,
                s_ok,
                Some(&dial),
                &|| {},
            ));
            assert!(
                send_dial_http(
                    dial_addr,
                    format!("GET /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nConnection: close\r\n\r\n"),
                )
                .await
                .contains("<state>running</state>")
            );
            dial.lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .mark_youtube_stopped_for_stop_rev(s_ok);
            assert!(
                send_dial_http(
                    dial_addr,
                    format!("GET /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nConnection: close\r\n\r\n"),
                )
                .await
                .contains("<state>running</state>")
            );
            let _ = yt.stop();
            player.stop();
            dial.lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .mark_youtube_stopped_for_stop_rev(yt.stop_revision());
            assert!(
                send_dial_http(
                    dial_addr,
                    format!("GET /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nConnection: close\r\n\r\n"),
                )
                .await
                .contains("<state>stopped</state>")
            );
        }

        innertube_task.abort();
        player_gate.notify_waiters();
        player.shutdown();
        let _ = fs::remove_dir_all(&p_dir);
    }

    #[tokio::test]
    async fn kids_mode_blocker_rejects_lounge_set_playlist_and_dial_launch() {
        use std::net::Ipv4Addr;
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpStream;

        let _yt_lock = crate::youtube_player::NATIVE_YT_TEST_LOCK.lock().await;
        let yt = Arc::new(
            YouTubeService::with_backend(
                Arc::new(FixtureYouTubeProvider::default()),
                YouTubeViewerBackend::NativeGStreamer,
                None,
            )
            .unwrap(),
        );
        let p_dir = TempDir::new().unwrap();
        let player = YouTubePlayer::new(
            p_dir.path().to_path_buf(),
            Arc::clone(&yt),
            None,
            tokio::runtime::Handle::current(),
            0.35,
            Arc::new(|| {}),
        );

        // 1. Lounge SetPlaylist blocked when Kids Mode disables external receivers.
        let blocked = Arc::new(AtomicBool::new(true));
        let res = apply_lounge_command_with_blocker(
            YouTubeLoungeCommand::SetPlaylist {
                video_id: "dQw4w9WgXcQ".into(),
                current_time_secs: 10,
                playlist: Default::default(),
            },
            &yt,
            Some(&player),
            None,
            &|| {},
            &|| {},
            &|| blocked.load(Ordering::Acquire),
        )
        .await;
        assert_eq!(res, Some(false));
        assert_eq!(yt.playback_state().status, YouTubeStatus::Idle);
        assert!(yt.playback_state().video_id.is_none());

        // 2. DIAL launch blocked and pending launch cancelled cleanly when blocker is true.
        let (dial_srv, mut events) = DialServer::start(
            crate::dial::DialConfig {
                friendly_name: "Quack".into(),
                uuid: "22222222-2222-4222-8222-222222222222".into(),
                lan_ip: Ipv4Addr::LOCALHOST,
                port: 0,
            },
            tokio::sync::watch::channel(true).1,
        )
        .await
        .unwrap();
        let dial_addr = dial_srv.local_addr();
        let dial = Arc::new(Mutex::new(Some(dial_srv)));
        let mut client = TcpStream::connect(dial_addr).await.unwrap();
        client
            .write_all(
                format!(
                    "POST /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nContent-Type: text/plain\r\nContent-Length: 13\r\nConnection: close\r\n\r\nv=dQw4w9WgXcQ"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let mut resp = Vec::new();
        let _ = client.read_to_end(&mut resp).await;

        let ev = events.recv().await.expect("DIAL launch event");
        let params = match &ev {
            crate::dial::DialEvent::LaunchYouTube { url, .. } => {
                crate::dial::parse_launch_params(url)
            }
            _ => panic!("unexpected DIAL event"),
        };
        let expected_revs = (yt.launch_revision(), yt.stop_revision());
        let blocker_arc = Arc::clone(&blocked);
        let handle = YouTubeLounge::dispatch_dial_launch_with_blocker(
            ev,
            params,
            expected_revs,
            &tokio::runtime::Handle::current(),
            &yt,
            &player,
            &dial,
            Arc::new(|| {}),
            Arc::new(|| {}),
            Some(Arc::new(move || blocker_arc.load(Ordering::Acquire))),
        );
        handle.await.unwrap();
        assert_eq!(yt.playback_state().status, YouTubeStatus::Idle);
        assert!(yt.playback_state().video_id.is_none());

        // 3. Negative control: unblocking allows Lounge SetPlaylist cleanly.
        blocked.store(false, Ordering::Release);
        let allowed = apply_lounge_command_with_blocker(
            YouTubeLoungeCommand::SetPlaylist {
                video_id: "dQw4w9WgXcQ".into(),
                current_time_secs: 10,
                playlist: Default::default(),
            },
            &yt,
            Some(&player),
            None,
            &|| {},
            &|| {},
            &|| blocked.load(Ordering::Acquire),
        )
        .await;
        assert_eq!(allowed, Some(true));
        assert_eq!(yt.playback_state().video_id.as_deref(), Some("dQw4w9WgXcQ"));

        player.shutdown();
    }

    #[tokio::test]
    async fn lounge_fetches_tv_code_and_syncs_dial_v22_metadata_and_public_status() {
        use std::net::Ipv4Addr;
        use tokio::net::TcpStream;

        let _yt_lock = crate::youtube_player::NATIVE_YT_TEST_LOCK.lock().await;
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();
        let base_url = format!("http://{addr}");

        let mock_task = tokio::spawn(async move {
            while let Ok((mut sock, _)) = server.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    let (status, ctype, body) = if first
                        .starts_with("GET /api/lounge/pairing/generate_screen_id")
                    {
                        ("200 OK", "text/plain", "screen-quack-tv".to_string())
                    } else if first.starts_with("POST /api/lounge/pairing/get_lounge_token_batch") {
                        (
                            "200 OK",
                            "application/json",
                            serde_json::json!({
                                "screens": [{
                                    "screenId": "screen-quack-tv",
                                    "loungeToken": "lounge-tok-v22",
                                    "expiration": 9_999_999_999_000u64
                                }]
                            })
                            .to_string(),
                        )
                    } else if first.starts_with("POST /api/lounge/pairing/get_pairing_code") {
                        ("200 OK", "text/plain", "123456789012".to_string())
                    } else if first.starts_with("POST /api/lounge/bc/bind") && req.contains("count=0")
                    {
                        let frame = "[[0,[\"c\",\"sid-tv\",\"\",8]],[1,[\"S\",\"gsess-tv\"]]]";
                        ("200 OK", "text/plain", format!("{}\n{}", frame.len(), frame))
                    } else {
                        // Hold poll open briefly so connected=true stays observed cleanly.
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        ("200 OK", "text/plain", String::new())
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let yt = Arc::new(
            YouTubeService::with_backend(
                Arc::new(FixtureYouTubeProvider::default()),
                YouTubeViewerBackend::NativeGStreamer,
                None,
            )
            .unwrap()
            .with_innertube_base_url(&base_url)
            .unwrap(),
        );

        let dir = TempDir::new().unwrap();
        let creds = load_or_register_credentials_for_screen(dir.path(), &yt, "QuackKitchen")
            .await
            .unwrap();
        assert_eq!(creds.screen_id, "screen-quack-tv");
        assert_eq!(creds.lounge_token, "lounge-tok-v22");
        assert_eq!(creds.pairing_code.as_deref(), Some("123 456 789 012"));

        let (dial_srv, _events) = DialServer::start(
            crate::dial::DialConfig {
                friendly_name: "QuackKitchen".into(),
                uuid: "44444444-4444-4444-8444-444444444444".into(),
                lan_ip: Ipv4Addr::LOCALHOST,
                port: 0,
            },
            tokio::sync::watch::channel(true).1,
        )
        .await
        .unwrap();
        let dial_addr = dial_srv.local_addr();
        let dial = Arc::new(Mutex::new(Some(dial_srv)));

        let player = YouTubePlayer::new(
            dir.path().to_path_buf(),
            Arc::clone(&yt),
            None,
            tokio::runtime::Handle::current(),
            0.35,
            Arc::new(|| {}),
        );

        let lounge = YouTubeLounge::start(
            dir.path().to_path_buf(),
            "dev-kitchen-01".into(),
            "QuackKitchen".into(),
            &tokio::runtime::Handle::current(),
            Arc::clone(&yt),
            player.clone(),
            Arc::clone(&dial),
            Arc::new(|| {}),
            Arc::new(|| {}),
            None,
        );

        assert_eq!(lounge.pairing_code().as_deref(), Some("123 456 789 012"));

        // Wait briefly for run_lounge_loop to open bind session and mark connected=true.
        for _ in 0..40 {
            if yt.lounge_public_status().connected {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        let pub_st = yt.lounge_public_status();
        assert!(pub_st.connected);
        assert_eq!(pub_st.dial_name.as_deref(), Some("QuackKitchen"));
        assert_eq!(pub_st.screen_id.as_deref(), Some("screen-quack-tv"));
        assert_eq!(pub_st.pairing_code.as_deref(), Some("123 456 789 012"));

        // Verify DIAL GET /apps/YouTube advertises full v2.2.1 Lounge XML.
        let mut client = TcpStream::connect(dial_addr).await.unwrap();
        client
            .write_all(
                format!(
                    "GET /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let mut xml_bytes = Vec::new();
        let _ = client.read_to_end(&mut xml_bytes).await.unwrap();
        let xml = String::from_utf8(xml_bytes).unwrap();
        assert!(xml.contains(r#"dialVer="2.2.1""#));
        assert!(xml.contains("<screenId>screen-quack-tv</screenId>"));
        assert!(xml.contains("<theme>cl</theme>"));
        assert!(xml.contains("<deviceId>dev-kitchen-01</deviceId>"));
        assert!(xml.contains("<loungeToken>lounge-tok-v22</loungeToken>"));
        assert!(xml.contains("<loungeTokenRefreshIntervalMs>1500000</loungeTokenRefreshIntervalMs>"));

        lounge.shutdown();
        mock_task.abort();
        player.shutdown();
    }

    #[tokio::test]
    async fn persistent_chunked_lounge_stream_dispatches_commands_without_waiting_for_eof() {
        let _yt_lock = crate::youtube_player::NATIVE_YT_TEST_LOCK.lock().await;
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();
        let base_url = format!("http://{addr}");

        let (ack_tx, mut ack_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let (push_tx, push_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let push_rx = Arc::new(tokio::sync::Mutex::new(push_rx));
        let bind_open_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let bind_open_count_srv = Arc::clone(&bind_open_count);

        let srv_task = tokio::spawn(async move {
            while let Ok((mut sock, _)) = server.accept().await {
                let ack_tx = ack_tx.clone();
                let push_rx = Arc::clone(&push_rx);
                let bind_open_count_srv = Arc::clone(&bind_open_count_srv);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let first = req.lines().next().unwrap_or("");

                    if first.starts_with("GET /api/lounge/pairing/generate_screen_id") {
                        let body = "screen-stream-01";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if first.starts_with("POST /api/lounge/pairing/get_lounge_token_batch")
                    {
                        let body = serde_json::json!({
                            "screens": [{
                                "screenId": "screen-stream-01",
                                "loungeToken": "lounge-tok-stream",
                                "expiration": 9_999_999_999_000u64
                            }]
                        })
                        .to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if first.starts_with("POST /api/lounge/pairing/get_screen_availability")
                        || first.starts_with("POST /api/lounge/pairing/get_pairing_code")
                    {
                        let body = "123456789012";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if first.starts_with("POST /api/lounge/bc/bind")
                        && req.contains("count=0")
                    {
                        bind_open_count_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let frame = "[[0,[\"c\",\"sid-stream-1\",\"\",8]],[1,[\"S\",\"gsess-stream-1\"]]]";
                        let body = format!("{}\n{}", frame.len(), frame);
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if first.starts_with("POST /api/lounge/bc/bind") {
                        let post_body = req.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
                        let _ = ack_tx.send(post_body);
                        let resp = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if first.starts_with("GET /api/lounge/bc/bind") {
                        // True persistent HTTP/1.1 Transfer-Encoding: chunked stream: NEVER sends
                        // EOF after pushing frames, matching real YouTube Lounge behavior.
                        let headers = "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nTransfer-Encoding: chunked\r\n\r\n";
                        if sock.write_all(headers.as_bytes()).await.is_err() {
                            return;
                        }
                        let mut rx = push_rx.lock().await;
                        while let Some(frame) = rx.recv().await {
                            let wire = format!("{}\n{}", frame.len(), frame);
                            let chunk = format!("{:x}\r\n{}\r\n", wire.len(), wire);
                            if sock.write_all(chunk.as_bytes()).await.is_err() {
                                break;
                            }
                            let _ = sock.flush().await;
                        }
                    } else if first.starts_with("POST /youtubei/v1/player") {
                        // Keep background stream resolution pending so `YouTubePlayer` doesn't
                        // fail fast against this Lounge-only mock and reset state to Idle mid-test.
                        tokio::time::sleep(Duration::from_secs(10)).await;
                    }
                });
            }
        });

        let yt = Arc::new(
            YouTubeService::with_backend(
                Arc::new(FixtureYouTubeProvider::default()),
                YouTubeViewerBackend::NativeGStreamer,
                None,
            )
            .unwrap()
            .with_innertube_base_url(&base_url)
            .unwrap(),
        );
        let dir = TempDir::new().unwrap();
        let player = YouTubePlayer::new(
            dir.path().to_path_buf(),
            Arc::clone(&yt),
            None,
            tokio::runtime::Handle::current(),
            0.0,
            Arc::new(|| {}),
        );
        let dial = Arc::new(Mutex::new(None));
        let vol_state = Arc::new(Mutex::new((65u8, false)));
        let vol_state_cb = Arc::clone(&vol_state);
        let lounge = YouTubeLounge::start_with_volume(
            dir.path().to_path_buf(),
            "dev-stream-01".into(),
            "QuackKitchen".into(),
            &tokio::runtime::Handle::current(),
            Arc::clone(&yt),
            player.clone(),
            dial,
            Arc::new(|| {}),
            Arc::new(|| {}),
            None,
            Some(Arc::new(move |vol, delta, muted| {
                let mut cur = vol_state_cb.lock().unwrap();
                let keep_muted_on_nonpositive_delta = cur.1
                    && muted != Some(false)
                    && delta.is_some_and(|d| d < 0 || (d == 0 && vol.is_none()));
                let next_vol = if let Some(v) = vol {
                    Some(v.min(100))
                } else {
                    delta.map(|d| (cur.0 as i16 + d as i16).clamp(0, 100) as u8)
                };
                if keep_muted_on_nonpositive_delta {
                    cur.1 = true;
                } else {
                    match (next_vol, muted) {
                        (Some(0), _) | (_, Some(true)) => {
                            cur.1 = true;
                        }
                        (Some(v), _) => {
                            cur.0 = v;
                            cur.1 = false;
                        }
                        (None, Some(false)) => {
                            cur.1 = false;
                        }
                        (None, None) => {}
                    }
                }
                *cur
            })),
        );

        // 1. Push initial `getNowPlaying` on open chunked stream -> expect immediate `nowPlaying`
        // ack (`ofs=0`) followed by `onVolumeChanged` (`ofs=2`, `65%`) so iOS enables volume keys.
        push_tx
            .send("[[2,[\"getNowPlaying\"]]]".to_string())
            .unwrap();
        let ack1 = tokio::time::timeout(Duration::from_secs(3), ack_rx.recv())
            .await
            .expect("getNowPlaying ack timed out (stream waited for EOF!)")
            .unwrap();
        assert!(ack1.contains("ofs=0"), "ack1={ack1}");
        assert!(ack1.contains("req0__sc=nowPlaying"), "ack1={ack1}");
        let ack_vol_init = tokio::time::timeout(Duration::from_secs(3), ack_rx.recv())
            .await
            .expect("initial onVolumeChanged ack timed out")
            .unwrap();
        assert!(ack_vol_init.contains("ofs=2"), "ack_vol_init={ack_vol_init}");
        assert!(
            ack_vol_init.contains("req0__sc=onVolumeChanged"),
            "ack_vol_init={ack_vol_init}"
        );
        assert!(
            ack_vol_init.contains("req0_volume=65"),
            "ack_vol_init={ack_vol_init}"
        );

        // 2. Push `setPlaylist` (with `videoIds` + `currentIndex` + `listId`) on the SAME open
        // stream -> expect immediate playback transition and `nowPlaying`+`onStateChange` with `ofs=3`.
        push_tx
            .send(
                "[[3,[\"setPlaylist\",{\"videoIds\":\"ignored00001,dQw4w9WgXcQ\",\"currentIndex\":\"1\",\"currentTime\":\"242.5\",\"listId\":\"PL_LIVE\"}]]]"
                    .to_string(),
            )
            .unwrap();
        let ack2 = tokio::time::timeout(Duration::from_secs(3), ack_rx.recv())
            .await
            .expect("setPlaylist ack timed out")
            .unwrap();
        assert!(ack2.contains("ofs=3"), "ack2={ack2}");
        assert!(ack2.contains("req0__sc=nowPlaying"), "ack2={ack2}");
        assert!(ack2.contains("req0_videoId=dQw4w9WgXcQ"), "ack2={ack2}");
        assert!(ack2.contains("req0_listId=PL_LIVE"), "ack2={ack2}");
        // Before frame #1 renders, Lounge reports state=3 (Buffering) so iOS holds its scrubber.
        assert!(ack2.contains("req0_state=3"), "ack2={ack2}");
        assert!(ack2.contains("req1__sc=onStateChange"), "ack2={ack2}");

        let pb = yt.playback_state();
        assert_eq!(pb.status, YouTubeStatus::Playing);
        assert_eq!(pb.video_id.as_deref(), Some("dQw4w9WgXcQ"));
        assert_eq!(pb.position_secs, 242);

        // 3. Push `setVolume` on the SAME open stream -> expect volume handler update + `onVolumeChanged`.
        push_tx
            .send("[[4,[\"setVolume\",{\"volume\":\"40\"}]]]".to_string())
            .unwrap();
        let ack_vol = tokio::time::timeout(Duration::from_secs(3), ack_rx.recv())
            .await
            .expect("setVolume ack timed out")
            .unwrap();
        assert!(ack_vol.contains("ofs=5"), "ack_vol={ack_vol}");
        assert!(
            ack_vol.contains("req0__sc=onVolumeChanged"),
            "ack_vol={ack_vol}"
        );
        assert!(ack_vol.contains("req0_volume=40"), "ack_vol={ack_vol}");
        assert_eq!(*vol_state.lock().unwrap(), (40, false));

        // 4. Push `pause` on the SAME open stream -> expect `ofs=6` with `req0_state=2` and only
        // 1 `lounge_bind_open` call across the entire session.
        push_tx.send("[[5,[\"pause\"]]]".to_string()).unwrap();
        let ack3 = tokio::time::timeout(Duration::from_secs(3), ack_rx.recv())
            .await
            .expect("pause ack timed out")
            .unwrap();
        assert!(ack3.contains("ofs=6"), "ack3={ack3}");
        assert!(ack3.contains("req0_state=2"), "ack3={ack3}");
        assert_eq!(yt.playback_state().status, YouTubeStatus::Paused);
        assert_eq!(
            bind_open_count.load(std::sync::atomic::Ordering::SeqCst),
            1
        );

        lounge.shutdown();
        drop(push_tx);
        srv_task.abort();
        player.shutdown();
    }

    #[tokio::test]
    async fn legacy_credentials_without_secret_migrate_and_bind_with_encoded_secret() {
        let fixture_b64 = "Sec+Ret/Base64==";
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let gen_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let gen_calls_srv = Arc::clone(&gen_calls);
        let saw_encoded_bind = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_encoded_bind_srv = Arc::clone(&saw_encoded_bind);

        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let gen_calls_srv = Arc::clone(&gen_calls_srv);
                let saw_encoded_bind_srv = Arc::clone(&saw_encoded_bind_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 8192];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    let (status, ctype, body) =
                        if first.starts_with("GET /api/lounge/pairing/generate_screen_id") {
                            gen_calls_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            (
                                "200 OK",
                                "application/json",
                                serde_json::json!({
                                    "screenId": "screen-v2-fresh",
                                    "screenIdSecret": fixture_b64,
                                })
                                .to_string(),
                            )
                        } else if first.starts_with("POST /api/lounge/pairing/get_lounge_token_batch")
                        {
                            (
                                "200 OK",
                                "application/json",
                                serde_json::json!({
                                    "screens": [{
                                        "screenId": "screen-v2-fresh",
                                        "loungeToken": "tok-v2-fresh",
                                        "expiration": 9_999_999_999_000u64,
                                    }]
                                })
                                .to_string(),
                            )
                        } else if first.starts_with("POST /api/lounge/pairing/get_pairing_code") {
                            if req.contains("screenIdSecret=Sec%2BRet%2FBase64%3D%3D") {
                                ("200 OK", "text/plain", "222333444555".to_string())
                            } else {
                                ("403 Forbidden", "text/html", "Invalid or missing screen id secret.".to_string())
                            }
                        } else if first.starts_with("POST /api/lounge/bc/bind")
                            && req.contains("count=0")
                        {
                            if first.contains("screenIdSecret=Sec%2BRet%2FBase64%3D%3D")
                                && first.contains("enforce_screen_id_secret_validation=true")
                            {
                                saw_encoded_bind_srv
                                    .store(true, std::sync::atomic::Ordering::SeqCst);
                                let frame = "[[0,[\"c\",\"sid-v2\",\"\",8]],[1,[\"S\",\"gs-v2\"]]]";
                                ("200 OK", "text/plain", format!("{}\n{}", frame.len(), frame))
                            } else {
                                ("403 Forbidden", "text/html", "Invalid or missing screen id secret.".to_string())
                            }
                        } else {
                            ("200 OK", "text/plain", String::new())
                        };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let dir = TempDir::new().unwrap();
        // Write pre-Dec-2026 credentials lacking `screen_id_secret`.
        let legacy = serde_json::json!({
            "screen_id": "legacy-screen-no-secret",
            "lounge_token": "legacy-tok",
            "pairing_code": "111 222 333 444",
            "expiration_unix_ms": 9_999_999_999_000u64,
            "pairing_code_fetched_unix_ms": now_unix_ms(),
        });
        fs::write(
            dir.path().join(LOUNGE_CREDS_FILE),
            serde_json::to_vec_pretty(&legacy).unwrap(),
        )
        .unwrap();

        let yt = YouTubeService::with_backend(
            Arc::new(FixtureYouTubeProvider::default()),
            YouTubeViewerBackend::NativeGStreamer,
            None,
        )
        .unwrap()
        .with_innertube_base_url(&base_url)
        .unwrap();

        let migrated = load_or_register_credentials_for_screen(dir.path(), &yt, "QuackKitchen")
            .await
            .unwrap();
        assert_eq!(migrated.screen_id, "screen-v2-fresh");
        assert_eq!(migrated.screen_id_secret.as_deref(), Some(fixture_b64));
        assert_eq!(migrated.pairing_code.as_deref(), Some("222 333 444 555"));
        assert_eq!(gen_calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        // Reloading migrated credentials uses disk cache without regenerating.
        let reloaded = load_or_register_credentials_for_screen(dir.path(), &yt, "QuackKitchen")
            .await
            .unwrap();
        assert_eq!(reloaded, migrated);
        assert_eq!(gen_calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        let (session, _) = yt
            .lounge_bind_open_with_secret(
                &migrated.screen_id,
                &migrated.lounge_token,
                "dev-1",
                "QuackKitchen",
                migrated.screen_id_secret.as_deref(),
            )
            .await
            .unwrap();
        assert_eq!(session.sid, "sid-v2");
        assert!(saw_encoded_bind.load(std::sync::atomic::Ordering::SeqCst));
        srv.abort();
    }

    #[tokio::test]
    async fn screen_id_secret_403_resets_once_per_cooldown_and_sustained_denial_marks_unavailable() {
        let mut backoff = LoungeBackoff::default();
        let mut modes = Vec::new();
        let mut attempts = 0usize;
        let runtime_state = Mutex::new(LoungeRuntimeState {
            device_id: "dev-1".into(),
            screen_name: "QuackOffice".into(),
            screen_id: Some("scr-1".into()),
            ..Default::default()
        });
        let yt = YouTubeService::with_fixture();

        // Simulate a DIAL receiver staying discoverable while Lounge bind returns 403.
        let (dial, _dial_events) = DialServer::start(
            crate::dial::DialConfig {
                friendly_name: "QuackOffice".into(),
                uuid: "99999999-9999-4999-8999-999999999999".into(),
                lan_ip: std::net::Ipv4Addr::LOCALHOST,
                port: 0,
            },
            tokio::sync::watch::channel(true).1,
        )
        .await
        .unwrap();
        dial.set_lounge_info(Some("scr-1".into()), Some("tok-1".into()), Some("dev-1".into()));
        let dial_addr = dial.local_addr();
        let mut sock = tokio::net::TcpStream::connect(dial_addr).await.unwrap();
        let raw_req = format!(
            "GET /apps/YouTube HTTP/1.1\r\nHost: {dial_addr}\r\nConnection: close\r\n\r\n"
        );
        sock.write_all(raw_req.as_bytes()).await.unwrap();
        let mut dial_buf = Vec::new();
        sock.read_to_end(&mut dial_buf).await.unwrap();
        let dial_resp = String::from_utf8_lossy(&dial_buf);
        assert!(
            dial_resp.starts_with("HTTP/1.1 200") && dial_resp.contains("<screenId>scr-1</screenId>"),
            "negative control requires DIAL discovery succeeding: {dial_resp}"
        );

        let ok = backoff
            .bind_with_retry_mode(
                false,
                false,
                |mode| {
                    modes.push(mode);
                    ready(Ok(modes.len()))
                },
                |n| {
                    attempts += 1;
                    ready(if attempts <= 3 {
                        Err("lounge bc/bind open HTTP 403 Forbidden (screen_id_secret_invalid)".into())
                    } else {
                        Ok(n)
                    })
                },
                |retry| {
                    record_lounge_failure(&runtime_state, &yt, &|| {}, retry.status, retry.streak);
                    let pub_st = yt.lounge_public_status();
                    assert!(!pub_st.connected);
                    if retry.streak >= 2 {
                        assert_eq!(pub_st.health.as_deref(), Some("unavailable"));
                        assert_eq!(pub_st.last_error_status, Some(403));
                        assert_eq!(pub_st.failure_streak, retry.streak);
                    }
                    ready(())
                },
            )
            .await;
        assert_eq!(ok, 4);
        // Attempt 1 cached -> 403 invalid secret -> attempt 2 ResetScreenIdentity -> cooldown blocks
        // immediate repeat resets on attempts 3 and 4.
        assert_eq!(
            modes,
            [
                LoungeRefreshMode::UseCached,
                LoungeRefreshMode::ResetScreenIdentity,
                LoungeRefreshMode::UseCached,
                LoungeRefreshMode::UseCached,
            ]
        );
        // Even before GET stream connects, public status remains unavailable, never connected.
        assert!(!yt.lounge_public_status().connected);
        assert_eq!(yt.lounge_public_status().health.as_deref(), Some("unavailable"));
        // Only a real GET stream connection restores healthy connected state.
        set_lounge_connected(&runtime_state, &yt, &|| {}, true);
        let recovered = yt.lounge_public_status();
        assert!(recovered.connected);
        assert_eq!(recovered.health.as_deref(), Some("connected"));
        assert_eq!(recovered.last_error_status, None);
        assert_eq!(recovered.failure_streak, 0);
        drop(dial);
    }

    #[tokio::test]
    async fn failed_identity_reset_still_consumes_cooldown_and_retains_generated_identity() {
        let mut backoff = LoungeBackoff::default();
        let mut modes = Vec::new();
        let mut load_attempt = 0usize;
        let ok = backoff
            .bind_with_retry_mode(
                false,
                true,
                |mode| {
                    modes.push(mode);
                    load_attempt += 1;
                    ready(if load_attempt == 1 {
                        // Simulate generate_screen_id succeeding followed by get_lounge_token error.
                        Err("lounge get_lounge_token HTTP 503".into())
                    } else {
                        Ok(load_attempt)
                    })
                },
                |n| ready(Ok(n)),
                |_| ready(()),
            )
            .await;
        assert_eq!(ok, 2);
        // Attempt 1 consumed ResetScreenIdentity cooldown; attempt 2 must fall back to UseCached
        // rather than re-running ResetScreenIdentity within cooldown!
        assert_eq!(
            modes,
            [
                LoungeRefreshMode::ResetScreenIdentity,
                LoungeRefreshMode::UseCached,
            ]
        );

        // Also verify load_lounge_credentials persists the newly generated identity BEFORE
        // get_lounge_token so a retry reuses the same generated screen_id/secret!
        let gen_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let tok_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let gen_srv = Arc::clone(&gen_calls);
        let tok_srv = Arc::clone(&tok_calls);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let gen_srv = Arc::clone(&gen_srv);
                let tok_srv = Arc::clone(&tok_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    let (status, ctype, body) =
                        if first.starts_with("GET /api/lounge/pairing/generate_screen_id") {
                            let c = gen_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                            (
                                "200 OK",
                                "application/json",
                                serde_json::json!({
                                    "screenId": format!("scr-gen-{c}"),
                                    "screenIdSecret": "Fresh+Sec/Ret=="
                                })
                                .to_string(),
                            )
                        } else if first.starts_with("POST /api/lounge/pairing/get_lounge_token_batch")
                        {
                            let c = tok_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                            if c == 1 {
                                ("503 Service Unavailable", "text/plain", "temp".to_string())
                            } else {
                                (
                                    "200 OK",
                                    "application/json",
                                    serde_json::json!({
                                        "screens": [{
                                            "screenId": "scr-gen-1",
                                            "loungeToken": "tok-gen-1",
                                            "expiration": 9_999_999_999_000u64,
                                        }]
                                    })
                                    .to_string(),
                                )
                            }
                        } else {
                            ("200 OK", "text/plain", "123456789012".to_string())
                        };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        let dir = TempDir::new().unwrap();
        let yt = YouTubeService::with_backend(
            Arc::new(FixtureYouTubeProvider::default()),
            YouTubeViewerBackend::NativeGStreamer,
            None,
        )
        .unwrap()
        .with_innertube_base_url(format!("http://{addr}"))
        .unwrap();
        assert!(
            load_lounge_credentials(dir.path(), &yt, "Quack", LoungeRefreshMode::ResetScreenIdentity)
                .await
                .is_err()
        );
        let recovered =
            load_lounge_credentials(dir.path(), &yt, "Quack", LoungeRefreshMode::UseCached)
                .await
                .unwrap();
        assert_eq!(recovered.screen_id, "scr-gen-1");
        assert_eq!(recovered.lounge_token, "tok-gen-1");
        assert_eq!(gen_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        srv.abort();
    }

    #[tokio::test]
    async fn pairing_403_invalid_secret_propagates_and_unwritable_state_retains_in_memory_identity() {
        let gen_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let tok_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let pair_reject = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let gen_srv = Arc::clone(&gen_calls);
        let tok_srv = Arc::clone(&tok_calls);
        let pair_srv = Arc::clone(&pair_reject);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let gen_srv = Arc::clone(&gen_srv);
                let tok_srv = Arc::clone(&tok_srv);
                let pair_srv = Arc::clone(&pair_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    let (status, ctype, body) =
                        if first.starts_with("GET /api/lounge/pairing/generate_screen_id") {
                            let c = gen_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                            (
                                "200 OK",
                                "application/json",
                                serde_json::json!({
                                    "screenId": format!("scr-mem-{c}"),
                                    "screenIdSecret": "Mem+Pair/Val=="
                                })
                                .to_string(),
                            )
                        } else if first.starts_with("POST /api/lounge/pairing/get_lounge_token_batch")
                        {
                            tok_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            (
                                "200 OK",
                                "application/json",
                                serde_json::json!({
                                    "screens": [{
                                        "screenId": "scr-mem-1",
                                        "loungeToken": "tok-mem-1",
                                        "expiration": 9_999_999_999_000u64,
                                    }]
                                })
                                .to_string(),
                            )
                        } else if first.starts_with("POST /api/lounge/pairing/get_pairing_code") {
                            if pair_srv.load(std::sync::atomic::Ordering::SeqCst) {
                                (
                                    "403 Forbidden",
                                    "text/html",
                                    "<TITLE>Invalid or missing screen id secret.</TITLE>".to_string(),
                                )
                            } else {
                                ("200 OK", "text/plain", "123456789012".to_string())
                            }
                        } else {
                            ("404 Not Found", "text/plain", "nope".to_string())
                        };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let yt = YouTubeService::with_backend(
            Arc::new(FixtureYouTubeProvider::default()),
            YouTubeViewerBackend::NativeGStreamer,
            None,
        )
        .unwrap()
        .with_innertube_base_url(format!("http://{addr}"))
        .unwrap();

        // 1. Unwritable state path (regular file blocking directory creation) retains the generated
        //    identity in memory without generating again or calling get_lounge_token until writable.
        let parent = TempDir::new().unwrap();
        let blocked_state = parent.path().join("state");
        fs::write(&blocked_state, b"blocker").unwrap();
        let pending_identity: Mutex<Option<YouTubeLoungeScreenCredentials>> = Mutex::new(None);
        pair_reject.store(false, std::sync::atomic::Ordering::SeqCst);

        assert!(
            load_lounge_credentials_with_memory(
                &blocked_state,
                &yt,
                "Quack",
                LoungeRefreshMode::UseCached,
                Some(&pending_identity),
            )
            .await
            .is_err()
        );
        assert_eq!(gen_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(tok_calls.load(std::sync::atomic::Ordering::SeqCst), 0);

        // Second retry while still unwritable must NOT regenerate or fetch a token.
        assert!(
            load_lounge_credentials_with_memory(
                &blocked_state,
                &yt,
                "Quack",
                LoungeRefreshMode::UseCached,
                Some(&pending_identity),
            )
            .await
            .is_err()
        );
        assert_eq!(gen_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(tok_calls.load(std::sync::atomic::Ordering::SeqCst), 0);

        // Once writable, retry persists the retained identity and completes registration.
        fs::remove_file(&blocked_state).unwrap();
        fs::create_dir_all(&blocked_state).unwrap();
        let loaded = load_lounge_credentials_with_memory(
            &blocked_state,
            &yt,
            "Quack",
            LoungeRefreshMode::UseCached,
            Some(&pending_identity),
        )
        .await
        .unwrap();
        assert_eq!(loaded.screen_id, "scr-mem-1");
        assert_eq!(gen_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(tok_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(pending_identity.lock().unwrap().is_none());

        // 2. Both cached (stale pairing) and RefreshToken paths propagate pairing invalid-secret 403.
        let mut stale_pairing = loaded.clone();
        stale_pairing.pairing_code_fetched_unix_ms = Some(0);
        persist_credentials(&blocked_state.join(LOUNGE_CREDS_FILE), &stale_pairing).unwrap();
        pair_reject.store(true, std::sync::atomic::Ordering::SeqCst);

        let cached_err = load_lounge_credentials_with_memory(
            &blocked_state,
            &yt,
            "Quack",
            LoungeRefreshMode::UseCached,
            Some(&pending_identity),
        )
        .await
        .unwrap_err();
        assert!(cached_err.contains("screen_id_secret_invalid"), "{cached_err}");

        let refresh_err = load_lounge_credentials_with_memory(
            &blocked_state,
            &yt,
            "Quack",
            LoungeRefreshMode::RefreshToken,
            Some(&pending_identity),
        )
        .await
        .unwrap_err();
        assert!(refresh_err.contains("screen_id_secret_invalid"), "{refresh_err}");

        // 3. bind_with_retry_mode transitions UseCached -> ResetScreenIdentity on load pairing 403.
        let mut backoff = LoungeBackoff::default();
        let mut modes = Vec::new();
        let mut attempt = 0usize;
        let ok = backoff
            .bind_with_retry_mode(
                false,
                false,
                |mode| {
                    modes.push(mode);
                    attempt += 1;
                    ready(if attempt == 1 {
                        Err("lounge get_pairing_code HTTP 403 (screen_id_secret_invalid)".into())
                    } else {
                        Ok(attempt)
                    })
                },
                |n| ready(Ok(n)),
                |_| ready(()),
            )
            .await;
        assert_eq!(ok, 2);
        assert_eq!(
            modes,
            [
                LoungeRefreshMode::UseCached,
                LoungeRefreshMode::ResetScreenIdentity,
            ]
        );

        // 4. Transient load error (HTTP 503) during RefreshToken preserves RefreshToken on retry
        //    rather than downgrading back to the rejected cached token.
        let mut refresh_backoff = LoungeBackoff::default();
        let mut refresh_modes = Vec::new();
        let mut refresh_attempt = 0usize;
        let ok_refresh = refresh_backoff
            .bind_with_retry_mode(
                true,
                false,
                |mode| {
                    refresh_modes.push(mode);
                    refresh_attempt += 1;
                    ready(if refresh_attempt == 1 {
                        Err("lounge get_lounge_token HTTP 503".into())
                    } else {
                        Ok(refresh_attempt)
                    })
                },
                |n| ready(Ok(n)),
                |_| ready(()),
            )
            .await;
        assert_eq!(ok_refresh, 2);
        assert_eq!(
            refresh_modes,
            [
                LoungeRefreshMode::RefreshToken,
                LoungeRefreshMode::RefreshToken,
            ]
        );
        srv.abort();
    }
}
