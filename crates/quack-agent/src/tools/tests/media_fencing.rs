// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn music_play_superseded_never_borrows_epoch_and_youtube_wpe_is_fenced() {
    use crate::music::{
        AccountLinkChallenge, AccountLinkPoll, ClockConfidence, DiscoveryAdvertisement,
        MusicAccount, MusicAccountStore, MusicCapabilities, MusicError, MusicProvider,
        MusicProviderKind, MusicService, MusicTrack, MusicTransportAction, PlaybackDispatch,
    };
    use crate::youtube::{YouTubeCatalogProvider, YouTubeService, YouTubeStatus, YouTubeVideo};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct GatedMusicProvider {
        id: &'static str,
        kind: MusicProviderKind,
        mode: &'static str,
        started_override: AtomicBool,
        play_calls: AtomicUsize,
        first_started: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        first_release: Arc<tokio::sync::Semaphore>,
    }

    #[async_trait::async_trait]
    impl MusicProvider for GatedMusicProvider {
        fn id(&self) -> &str {
            self.id
        }

        fn kind(&self) -> MusicProviderKind {
            self.kind
        }

        fn display_name(&self) -> &str {
            self.id
        }

        fn priority(&self) -> u8 {
            1
        }

        fn capabilities(&self) -> MusicCapabilities {
            MusicCapabilities {
                native_lan_discovery: false,
                same_wifi_zero_login: false,
                multi_account_qr: false,
                catalog_search: true,
                direct_playback: true,
                remote_transport: true,
                exact_lyrics_clock: false,
            }
        }

        fn discovery_info(&self) -> DiscoveryAdvertisement {
            DiscoveryAdvertisement {
                protocol: "mock".into(),
                service_type: "_mock._tcp".into(),
                port: None,
                active: false,
                same_wifi_hint: String::new(),
            }
        }

        fn has_usable_backend(&self, _account: Option<&MusicAccount>) -> bool {
            true
        }

        async fn search(
            &self,
            query: &str,
            _limit: usize,
            _account: Option<&MusicAccount>,
        ) -> Result<Vec<MusicTrack>, MusicError> {
            Ok(vec![MusicTrack {
                track_id: "qkDuckSng01".into(),
                provider_id: self.id.into(),
                provider_kind: self.kind,
                title: query.to_string(),
                artist: "Quack".into(),
                channel_id: None,
                album: None,
                duration_ms: Some(120_000),
                cover_url: None,
                play_uri: "mock://track".into(),
            }])
        }

        async fn play(
            &self,
            track: &MusicTrack,
            _account: Option<&MusicAccount>,
        ) -> Result<PlaybackDispatch, MusicError> {
            let idx = self.play_calls.fetch_add(1, Ordering::AcqRel);
            if idx == 0 {
                if let Some(tx) = self.first_started.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                let permit = self.first_release.acquire().await.unwrap();
                permit.forget();
            }
            Ok(PlaybackDispatch {
                started: self.started_override.load(Ordering::Acquire),
                mode: self.mode.into(),
                message: format!("playing {}", track.title),
                handoff_url: Some("http://192.0.2.10/song.ogg".into()),
            })
        }

        async fn control(
            &self,
            _action: MusicTransportAction,
            _account: Option<&MusicAccount>,
        ) -> Result<(), MusicError> {
            Ok(())
        }

        async fn start_account_link(
            &self,
            _label: Option<&str>,
            _lan_callback_url: Option<&str>,
        ) -> Result<AccountLinkChallenge, MusicError> {
            Err(MusicError::Backend("unused".into()))
        }

        async fn poll_account_link(
            &self,
            _challenge_id: &str,
        ) -> Result<AccountLinkPoll, MusicError> {
            Ok(AccountLinkPoll::Expired)
        }
    }

    // Part 1A: Superseded local `music.play` (call A replaced by call B -> epoch 0 -> 1) must
    // NOT borrow replacement's epoch or stop replacement YouTube started after B.
    let dir1 = tempdir().unwrap();
    let (p1_started_tx, p1_started_rx) = tokio::sync::oneshot::channel();
    let p1_release = Arc::new(tokio::sync::Semaphore::new(0));
    let provider_local = Arc::new(GatedMusicProvider {
        id: "mock_spotify",
        kind: MusicProviderKind::Spotify,
        mode: "native_audio",
        started_override: AtomicBool::new(true),
        play_calls: AtomicUsize::new(0),
        first_started: std::sync::Mutex::new(Some(p1_started_tx)),
        first_release: Arc::clone(&p1_release),
    });
    let accounts_1 = Arc::new(MusicAccountStore::open(dir1.path()).unwrap());
    let music_1 = Arc::new(MusicService::with_providers(
        vec![provider_local],
        accounts_1,
        Some("mock_spotify".into()),
        None,
    ));
    let yt_1 = Arc::new(YouTubeService::with_fixture());
    yt_1.set_viewer_ready(true);
    let mut rt_cfg_1 = QuackRuntimeConfig::new(dir1.path());
    rt_cfg_1.allow_media_fixtures = true;
    rt_cfg_1.music_service = Some(music_1);
    rt_cfg_1.youtube_service = Some(yt_1);
    let rt_1 = Arc::new(QuackRuntime::new(rt_cfg_1).unwrap());

    rt_1.ctx
        .youtube
        .play(Some("qkDuckSng01"), None)
        .await
        .unwrap();
    let _ = rt_1.ctx.settings.set_active_app("youtube");

    let task_a = tokio::spawn({
        let rt = Arc::clone(&rt_1);
        async move {
            rt.invoke(
                CallerPrincipal::FamilyVoice,
                "music.play",
                json!({ "query": "first song" }),
            )
            .await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), p1_started_rx)
        .await
        .expect("first music.play entered provider.play")
        .unwrap();

    let res_b = rt_1
        .invoke(
            CallerPrincipal::FamilyVoice,
            "music.play",
            json!({ "query": "replacement song" }),
        )
        .await;
    assert!(res_b.ok, "{:?}", res_b.output);
    let epoch_b = rt_1.ctx.music.playback_session_epoch();
    assert_eq!(epoch_b, 1);

    rt_1.ctx
        .youtube
        .play(Some("qkLullaby02"), None)
        .await
        .unwrap();
    let _ = rt_1.ctx.settings.set_active_app("youtube");
    let rev_before_a = rt_1.ctx.youtube.stop_revision();
    p1_release.add_permits(1);

    let res_a = task_a.await.unwrap();
    assert!(res_a.ok, "{:?}", res_a.output);
    assert_eq!(res_a.output["superseded"], true);
    assert_eq!(
        rt_1.ctx.youtube.playback_state().status,
        YouTubeStatus::Playing,
        "superseded music.play must not borrow replacement's epoch to stop YouTube"
    );
    assert_eq!(
        rt_1.ctx.youtube.playback_state().video_id.as_deref(),
        Some("qkLullaby02")
    );
    assert_eq!(rt_1.ctx.youtube.stop_revision(), rev_before_a);
    assert_eq!(rt_1.ctx.settings.get().active_app, "youtube");

    // Part 1B: Receiver takeover (`ingest_receiver_state`, leaving `music_youtube_stop == None`
    // and `stop_fence_epoch` unchanged) forces pre-fix code to stop replacement YouTube by
    // borrowing the receiver's newly bumped `playback_session_epoch`.
    let dir1b = tempdir().unwrap();
    let (p1b_started_tx, p1b_started_rx) = tokio::sync::oneshot::channel();
    let p1b_release = Arc::new(tokio::sync::Semaphore::new(0));
    let provider_local_1b = Arc::new(GatedMusicProvider {
        id: "mock_spotify",
        kind: MusicProviderKind::Spotify,
        mode: "native_audio",
        started_override: AtomicBool::new(true),
        play_calls: AtomicUsize::new(0),
        first_started: std::sync::Mutex::new(Some(p1b_started_tx)),
        first_release: Arc::clone(&p1b_release),
    });
    let accounts_1b = Arc::new(MusicAccountStore::open(dir1b.path()).unwrap());
    let music_1b = Arc::new(MusicService::with_providers(
        vec![provider_local_1b],
        accounts_1b,
        Some("mock_spotify".into()),
        None,
    ));
    let yt_1b = Arc::new(YouTubeService::with_fixture());
    yt_1b.set_viewer_ready(true);
    let mut rt_cfg_1b = QuackRuntimeConfig::new(dir1b.path());
    rt_cfg_1b.allow_media_fixtures = true;
    rt_cfg_1b.music_service = Some(music_1b);
    rt_cfg_1b.youtube_service = Some(yt_1b);
    let rt_1b = Arc::new(QuackRuntime::new(rt_cfg_1b).unwrap());

    let task_a2 = tokio::spawn({
        let rt = Arc::clone(&rt_1b);
        async move {
            rt.invoke(
                CallerPrincipal::FamilyVoice,
                "music.play",
                json!({ "query": "first song" }),
            )
            .await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), p1b_started_rx)
        .await
        .expect("part 1b music.play entered provider.play")
        .unwrap();

    rt_1b.ctx.music.ingest_receiver_state(
        "spotify_connect",
        MusicProviderKind::Spotify,
        "Spotify",
        "Receiver Song",
        "Receiver Artist",
        None,
        None,
        true,
        0,
        Some(180_000),
        0,
        ClockConfidence::Exact,
        None,
    );
    assert_eq!(rt_1b.ctx.music.playback_session_epoch(), 1);

    rt_1b
        .ctx
        .youtube
        .play(Some("qkLullaby02"), None)
        .await
        .unwrap();
    let _ = rt_1b.ctx.settings.set_active_app("youtube");
    let rev_before_a2 = rt_1b.ctx.youtube.stop_revision();
    p1b_release.add_permits(1);

    let res_a2 = task_a2.await.unwrap();
    assert!(res_a2.ok, "{:?}", res_a2.output);
    assert_eq!(res_a2.output["superseded"], true);
    assert_eq!(
        rt_1b.ctx.youtube.playback_state().status,
        YouTubeStatus::Playing,
        "superseded music.play must not borrow receiver epoch to stop replacement YouTube"
    );
    assert_eq!(
        rt_1b.ctx.youtube.playback_state().video_id.as_deref(),
        Some("qkLullaby02")
    );
    assert_eq!(rt_1b.ctx.youtube.stop_revision(), rev_before_a2);
    assert_eq!(rt_1b.ctx.settings.get().active_app, "youtube");

    // Part 1C: `MusicPlayOwnership::NotStarted` (`dispatch.started == false`) must NOT stop
    // active YouTube playback or clobber `active_app`.
    let dir1c = tempdir().unwrap();
    let provider_ns = Arc::new(GatedMusicProvider {
        id: "mock_spotify",
        kind: MusicProviderKind::Spotify,
        mode: "handoff",
        started_override: AtomicBool::new(false),
        play_calls: AtomicUsize::new(1),
        first_started: std::sync::Mutex::new(None),
        first_release: Arc::new(tokio::sync::Semaphore::new(0)),
    });
    let accounts_1c = Arc::new(MusicAccountStore::open(dir1c.path()).unwrap());
    let music_1c = Arc::new(MusicService::with_providers(
        vec![provider_ns],
        accounts_1c,
        Some("mock_spotify".into()),
        None,
    ));
    let yt_1c = Arc::new(YouTubeService::with_fixture());
    yt_1c.set_viewer_ready(true);
    let mut rt_cfg_1c = QuackRuntimeConfig::new(dir1c.path());
    rt_cfg_1c.allow_media_fixtures = true;
    rt_cfg_1c.music_service = Some(music_1c);
    rt_cfg_1c.youtube_service = Some(yt_1c);
    let rt_1c = Arc::new(QuackRuntime::new(rt_cfg_1c).unwrap());

    rt_1c
        .ctx
        .youtube
        .play(Some("qkLullaby02"), None)
        .await
        .unwrap();
    let _ = rt_1c.ctx.settings.set_active_app("youtube");
    let rev_before_ns = rt_1c.ctx.youtube.stop_revision();

    let res_ns = rt_1c
        .invoke(
            CallerPrincipal::FamilyVoice,
            "music.play",
            json!({ "query": "unstarted track" }),
        )
        .await;
    assert!(res_ns.ok, "{:?}", res_ns.output);
    assert_ne!(
        res_ns.output.get("superseded").and_then(|v| v.as_bool()),
        Some(true)
    );
    assert_eq!(res_ns.output["dispatch"]["started"], false);
    assert_eq!(
        rt_1c.ctx.youtube.playback_state().status,
        YouTubeStatus::Playing,
        "NotStarted music.play must not stop active YouTube"
    );
    assert_eq!(
        rt_1c.ctx.youtube.playback_state().video_id.as_deref(),
        Some("qkLullaby02")
    );
    assert_eq!(rt_1c.ctx.youtube.stop_revision(), rev_before_ns);
    assert_eq!(rt_1c.ctx.settings.get().active_app, "youtube");

    // Part 2A: `youtube_wpe` branch checks music fence before YouTube lookup; intervening
    // `media.stop` must prevent committing video or clobbering `active_app`.
    struct GatedWpeCatalog {
        started: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        release: Arc<tokio::sync::Semaphore>,
    }
    #[async_trait::async_trait]
    impl YouTubeCatalogProvider for GatedWpeCatalog {
        async fn search(&self, _: &str, _: usize) -> Result<Vec<YouTubeVideo>, String> {
            Ok(Vec::new())
        }
        async fn get_video(&self, video_id: &str) -> Result<Option<YouTubeVideo>, String> {
            if let Some(tx) = self.started.lock().unwrap().take() {
                let _ = tx.send(());
            }
            let permit = self.release.acquire().await.unwrap();
            permit.forget();
            Ok(Some(YouTubeVideo {
                category: String::new(),
                video_id: video_id.to_string(),
                title: "YT Music Track".into(),
                channel: "YouTube".into(),
                channel_id: None,
                duration_secs: 60,
                thumb_url: format!("https://i.ytimg.com/vi/{video_id}/hqdefault.jpg"),
            }))
        }
    }

    let dir2 = tempdir().unwrap();
    let (yt_started_tx, yt_started_rx) = tokio::sync::oneshot::channel();
    let yt_release = Arc::new(tokio::sync::Semaphore::new(0));
    let yt_2 = Arc::new(
        YouTubeService::new(
            Arc::new(GatedWpeCatalog {
                started: std::sync::Mutex::new(Some(yt_started_tx)),
                release: Arc::clone(&yt_release),
            }),
            None,
        )
        .unwrap(),
    );
    yt_2.set_viewer_ready(true);
    let provider_wpe = Arc::new(GatedMusicProvider {
        id: "youtube_music",
        kind: MusicProviderKind::YouTube,
        mode: "youtube_wpe",
        started_override: AtomicBool::new(true),
        play_calls: AtomicUsize::new(1), // skip gating in provider.play; gate on yt lookup instead
        first_started: std::sync::Mutex::new(None),
        first_release: Arc::new(tokio::sync::Semaphore::new(0)),
    });
    let accounts_2 = Arc::new(MusicAccountStore::open(dir2.path()).unwrap());
    let music_2 = Arc::new(MusicService::with_providers(
        vec![provider_wpe],
        accounts_2,
        Some("youtube_music".into()),
        None,
    ));
    let mut rt_cfg_2 = QuackRuntimeConfig::new(dir2.path());
    rt_cfg_2.allow_media_fixtures = true;
    rt_cfg_2.music_service = Some(music_2);
    rt_cfg_2.youtube_service = Some(yt_2);
    let rt_2 = Arc::new(QuackRuntime::new(rt_cfg_2).unwrap());

    let wpe_task = tokio::spawn({
        let rt = Arc::clone(&rt_2);
        async move {
            rt.invoke(
                CallerPrincipal::FamilyVoice,
                "music.play",
                json!({ "query": "duck video" }),
            )
            .await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), yt_started_rx)
        .await
        .expect("youtube_wpe lookup started")
        .unwrap();
    let stop_res = rt_2
        .invoke(CallerPrincipal::FamilyVoice, "media.stop", json!({}))
        .await;
    assert!(stop_res.ok, "{:?}", stop_res.output);
    let _ = rt_2.ctx.settings.set_active_app("clock");
    yt_release.add_permits(1);

    let wpe_res = wpe_task.await.unwrap();
    assert!(wpe_res.ok, "{:?}", wpe_res.output);
    assert_eq!(wpe_res.output["superseded"], true);
    assert_eq!(rt_2.ctx.youtube.playback_state().status, YouTubeStatus::Idle);
    assert_eq!(rt_2.ctx.settings.get().active_app, "clock");

    // Part 2B (Delegate 24 Finding #2): Receiver-only takeover (`ingest_receiver_state`,
    // holding `youtube.stop_revision()` strictly constant) while `youtube_wpe` waits at
    // `before_commit_lock_hook` must still reject the stale WPE commit under `now_playing`.
    let dir2b = tempdir().unwrap();
    let (yt_started_tx_2b, yt_started_rx_2b) = tokio::sync::oneshot::channel();
    let yt_release_2b = Arc::new(tokio::sync::Semaphore::new(0));
    let yt_2b = Arc::new(
        YouTubeService::new(
            Arc::new(GatedWpeCatalog {
                started: std::sync::Mutex::new(Some(yt_started_tx_2b)),
                release: Arc::clone(&yt_release_2b),
            }),
            None,
        )
        .unwrap(),
    );
    yt_2b.set_viewer_ready(true);
    let provider_wpe_2b = Arc::new(GatedMusicProvider {
        id: "youtube_music",
        kind: MusicProviderKind::YouTube,
        mode: "youtube_wpe",
        started_override: AtomicBool::new(true),
        play_calls: AtomicUsize::new(1),
        first_started: std::sync::Mutex::new(None),
        first_release: Arc::new(tokio::sync::Semaphore::new(0)),
    });
    let accounts_2b = Arc::new(MusicAccountStore::open(dir2b.path()).unwrap());
    let music_2b = Arc::new(MusicService::with_providers(
        vec![provider_wpe_2b],
        accounts_2b,
        Some("youtube_music".into()),
        None,
    ));
    let mut rt_cfg_2b = QuackRuntimeConfig::new(dir2b.path());
    rt_cfg_2b.allow_media_fixtures = true;
    rt_cfg_2b.music_service = Some(music_2b);
    rt_cfg_2b.youtube_service = Some(yt_2b);
    let rt_2b = Arc::new(QuackRuntime::new(rt_cfg_2b).unwrap());

    let _ = rt_2b.ctx.settings.set_active_app("airplay");
    let yt_rev_before_2b = rt_2b.ctx.youtube.stop_revision();
    let (wpe_boundary_tx, wpe_boundary_rx) = tokio::sync::oneshot::channel();
    let (wpe_release_tx, wpe_release_rx) = std::sync::mpsc::sync_channel::<()>(1);
    rt_2b.ctx.youtube.set_before_commit_lock_hook(move || {
        let _ = wpe_boundary_tx.send(());
        wpe_release_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("wpe boundary release timed out");
    });

    let wpe_task_2b = tokio::spawn({
        let rt = Arc::clone(&rt_2b);
        async move {
            rt.invoke(
                CallerPrincipal::FamilyVoice,
                "music.play",
                json!({ "query": "duck video" }),
            )
            .await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), yt_started_rx_2b)
        .await
        .expect("part 2b youtube_wpe lookup started")
        .unwrap();
    yt_release_2b.add_permits(1);
    tokio::time::timeout(std::time::Duration::from_secs(2), wpe_boundary_rx)
        .await
        .expect("part 2b youtube_wpe reached playback commit boundary")
        .unwrap();

    rt_2b.ctx.music.ingest_receiver_state(
        "spotify_connect",
        MusicProviderKind::Spotify,
        "Spotify",
        "Receiver Takeover",
        "Artist",
        None,
        None,
        true,
        0,
        Some(180_000),
        0,
        ClockConfidence::Exact,
        None,
    );
    assert_eq!(rt_2b.ctx.youtube.stop_revision(), yt_rev_before_2b);
    wpe_release_tx.send(()).unwrap();

    let wpe_res_2b = wpe_task_2b.await.unwrap();
    assert!(wpe_res_2b.ok, "{:?}", wpe_res_2b.output);
    assert_eq!(wpe_res_2b.output["superseded"], true);
    assert_eq!(rt_2b.ctx.youtube.playback_state().status, YouTubeStatus::Idle);
    assert_eq!(rt_2b.ctx.youtube.stop_revision(), yt_rev_before_2b);
    assert_eq!(rt_2b.ctx.settings.get().active_app, "airplay");

    // Part 2B-2 (Delegate 24/25): Zero-sleep deterministic proof that `youtube_wpe` holds
    // `MusicService::now_playing` while committing YouTube playback under `L2`, preventing
    // `ingest_receiver_state` from slipping between validation and the cross-service commit.
    let dir2b2 = tempdir().unwrap();
    let yt_2b2 = Arc::new(
        YouTubeService::new(
            Arc::new(GatedWpeCatalog {
                started: std::sync::Mutex::new(None),
                release: {
                    let s = Arc::new(tokio::sync::Semaphore::new(0));
                    s.add_permits(1);
                    s
                },
            }),
            None,
        )
        .unwrap(),
    );
    yt_2b2.set_viewer_ready(true);
    let provider_wpe_2b2 = Arc::new(GatedMusicProvider {
        id: "youtube_music",
        kind: MusicProviderKind::YouTube,
        mode: "youtube_wpe",
        started_override: AtomicBool::new(true),
        play_calls: AtomicUsize::new(1),
        first_started: std::sync::Mutex::new(None),
        first_release: Arc::new(tokio::sync::Semaphore::new(0)),
    });
    let accounts_2b2 = Arc::new(MusicAccountStore::open(dir2b2.path()).unwrap());
    let music_2b2 = Arc::new(MusicService::with_providers(
        vec![provider_wpe_2b2],
        accounts_2b2,
        Some("youtube_music".into()),
        None,
    ));
    let music_probe_2b2 = Arc::clone(&music_2b2);
    let mut rt_cfg_2b2 = QuackRuntimeConfig::new(dir2b2.path());
    rt_cfg_2b2.allow_media_fixtures = true;
    rt_cfg_2b2.music_service = Some(music_2b2);
    rt_cfg_2b2.youtube_service = Some(Arc::clone(&yt_2b2));
    let rt_2b2 = Arc::new(QuackRuntime::new(rt_cfg_2b2).unwrap());

    let hook_ran_2b2 = Arc::new(AtomicBool::new(false));
    let hook_ran_probe = Arc::clone(&hook_ran_2b2);
    yt_2b2.set_in_commit_hook(move || {
        assert!(
            music_probe_2b2.is_now_playing_locked(),
            "MusicService::now_playing must be held across youtube_wpe commit under L2"
        );
        hook_ran_probe.store(true, Ordering::Release);
    });
    let wpe_res_2b2 = rt_2b2
        .invoke(
            CallerPrincipal::FamilyVoice,
            "music.play",
            json!({ "query": "duck video" }),
        )
        .await;
    assert!(wpe_res_2b2.ok, "{:?}", wpe_res_2b2.output);
    assert!(hook_ran_2b2.load(Ordering::Acquire));
    assert_eq!(
        rt_2b2.ctx.youtube.playback_state().status,
        YouTubeStatus::Playing
    );
    assert_eq!(rt_2b2.ctx.settings.get().active_app, "youtube");
}


#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn music_play_failed_start_and_mid_hook_superseded_preserve_active_media() {
    use crate::music::{
        AccountLinkChallenge, AccountLinkPoll, ClockConfidence, DiscoveryAdvertisement,
        MusicAccount, MusicAccountStore, MusicCapabilities, MusicError, MusicProvider,
        MusicProviderKind, MusicService, MusicTrack, MusicTransportAction, PlaybackDispatch,
    };
    use crate::youtube::{YouTubeService, YouTubeStatus};

    struct NativeMockProvider;

    #[async_trait::async_trait]
    impl MusicProvider for NativeMockProvider {
        fn id(&self) -> &str {
            "mock_spotify"
        }

        fn kind(&self) -> MusicProviderKind {
            MusicProviderKind::Spotify
        }

        fn display_name(&self) -> &str {
            "Spotify"
        }

        fn priority(&self) -> u8 {
            1
        }

        fn capabilities(&self) -> MusicCapabilities {
            MusicCapabilities {
                native_lan_discovery: false,
                same_wifi_zero_login: false,
                multi_account_qr: false,
                catalog_search: true,
                direct_playback: true,
                remote_transport: true,
                exact_lyrics_clock: false,
            }
        }

        fn discovery_info(&self) -> DiscoveryAdvertisement {
            DiscoveryAdvertisement {
                protocol: "mock".into(),
                service_type: "_mock._tcp".into(),
                port: None,
                active: false,
                same_wifi_hint: String::new(),
            }
        }

        fn has_usable_backend(&self, _account: Option<&MusicAccount>) -> bool {
            true
        }

        async fn search(
            &self,
            query: &str,
            _limit: usize,
            _account: Option<&MusicAccount>,
        ) -> Result<Vec<MusicTrack>, MusicError> {
            Ok(vec![MusicTrack {
                track_id: format!("track-{query}"),
                provider_id: self.id().into(),
                provider_kind: self.kind(),
                title: query.to_string(),
                artist: "Quack".into(),
                channel_id: None,
                album: None,
                duration_ms: Some(180_000),
                cover_url: None,
                play_uri: "mock://track".into(),
            }])
        }

        async fn play(
            &self,
            track: &MusicTrack,
            _account: Option<&MusicAccount>,
        ) -> Result<PlaybackDispatch, MusicError> {
            Ok(PlaybackDispatch {
                started: true,
                mode: "native_audio".into(),
                message: format!("playing {}", track.title),
                handoff_url: Some("http://192.0.2.10/song.ogg".into()),
            })
        }

        async fn control(
            &self,
            _action: MusicTransportAction,
            _account: Option<&MusicAccount>,
        ) -> Result<(), MusicError> {
            Ok(())
        }

        async fn start_account_link(
            &self,
            _label: Option<&str>,
            _lan_callback_url: Option<&str>,
        ) -> Result<AccountLinkChallenge, MusicError> {
            Err(MusicError::Backend("unused".into()))
        }

        async fn poll_account_link(
            &self,
            _challenge_id: &str,
        ) -> Result<AccountLinkPoll, MusicError> {
            Ok(AccountLinkPoll::Expired)
        }
    }

    let dir = tempdir().unwrap();
    let accounts = Arc::new(MusicAccountStore::open(dir.path()).unwrap());
    let music = Arc::new(MusicService::with_providers(
        vec![Arc::new(NativeMockProvider)],
        accounts,
        Some("mock_spotify".into()),
        None,
    ));
    let youtube = Arc::new(YouTubeService::with_fixture());
    youtube.set_viewer_ready(true);
    let mut cfg = QuackRuntimeConfig::new(dir.path());
    cfg.music_service = Some(Arc::clone(&music));
    cfg.youtube_service = Some(Arc::clone(&youtube));
    let rt = Arc::new(QuackRuntime::new(cfg).unwrap());
    rt.ctx.sounds.register_pack(crate::state::SoundPackEntry {
        id: "bell".into(),
        subject: "bell".into(),
        title: "Bell".into(),
        titles: std::collections::BTreeMap::new(),
        qualifier: None,
        visual_path: "packs/bell/cover.jpg".into(),
        images: vec![],
        takes: vec![crate::state::SoundTake {
            id: "bell-take-1".into(),
            path: "packs/bell/take1.ogg".into(),
            labels: std::collections::BTreeMap::new(),
            duration_ms: 800,
            generated: false,
            provenance: None,
            image_id: None,
        }],
        generated: false,
        pinned: false,
        ..Default::default()
    });

    let seed_active_media = || {
        let rt_seed = Arc::clone(&rt);
        async move {
            rt_seed.ctx.youtube.play(Some("qkDuckSng01"), None).await.unwrap();
            assert!(
                rt_seed
                    .invoke(CallerPrincipal::FamilyVoice, "sounds.play", json!({ "subject": "bell" }))
                    .await
                    .ok
            );
            // Re-activate YouTube + ambient alongside Sounds to prove none are touched on failed/superseded start.
            rt_seed.ctx.youtube.play(Some("qkDuckSng01"), None).await.unwrap();
            let _ = rt_seed.ctx.ambient.start("rain", None, false, 0);
            let _ = rt_seed.ctx.settings.set_active_app("youtube");
        }
    };

    // Case 1 (Finding #4): Failed `local_play_hook` must leave YouTube, Sounds, Ambient, and `active_app` intact.
    seed_active_media().await;
    let stop_rev_before_fail = rt.ctx.youtube.stop_revision();
    music.attach_local_play_hook(Arc::new(|_| Err("blocked url".into())));
    let err_res = rt
        .invoke(CallerPrincipal::FamilyVoice, "music.play", json!({ "query": "bad-url" }))
        .await;
    assert!(!err_res.ok, "failed decoder hook must error: {:?}", err_res.output);
    assert_eq!(rt.ctx.youtube.playback_state().status, YouTubeStatus::Playing);
    assert_eq!(rt.ctx.youtube.stop_revision(), stop_rev_before_fail);
    assert!(rt.ctx.sounds.active().is_some_and(|s| s.playing));
    assert!(rt.ctx.ambient.state().active);
    assert_eq!(rt.ctx.settings.get().active_app, "youtube");
    assert!(!rt.ctx.music.now_playing().playing);
    assert!(rt.ctx.music.ready_playback_session_epoch().is_some());

    // Case 2A (Finding #3 Part 1): Non-WPE `music.play` superseded during `local_play_hook` by `music.control(stop)`
    // or `ingest_receiver_state` must return `superseded: true` and must NOT stop YouTube, Sounds, Ambient,
    // or change `active_app`.
    for mode in ["control_stop", "receiver_takeover"] {
        seed_active_media().await;
        let stop_rev_before = rt.ctx.youtube.stop_revision();
        let (hook_entered_tx, hook_entered_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (hook_release_tx, hook_release_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let entered_slot = std::sync::Mutex::new(Some(hook_entered_tx));
        let release_slot = std::sync::Mutex::new(Some(hook_release_rx));
        music.attach_local_play_hook(Arc::new(move |_| {
            if let Some(tx) = entered_slot.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = release_slot.lock().unwrap().take() {
                rx.recv_timeout(std::time::Duration::from_secs(5))
                    .expect("hook release timed out");
            }
            Ok(())
        }));

        let rt_play = Arc::clone(&rt);
        let play_task = tokio::spawn(async move {
            rt_play
                .invoke(
                    CallerPrincipal::FamilyVoice,
                    "music.play",
                    json!({ "query": mode }),
                )
                .await
        });
        hook_entered_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("music.play did not reach local_play_hook");
        assert!(
            rt.ctx.music.ready_playback_session_epoch().is_none(),
            "{mode}: pending handoff must be hidden from ready_playback_session_epoch mid-hook"
        );

        let (mutated_tx, mutated_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let mutated_slot = std::sync::Mutex::new(Some(mutated_tx));
        rt.ctx.music.set_on_epoch_mutation_hook(Some(Box::new(move || {
            if let Some(tx) = mutated_slot.lock().unwrap().take() {
                let _ = tx.send(());
            }
        })));

        let rt_supersede = Arc::clone(&rt);
        let mode_owned = mode.to_string();
        let supersede_task = tokio::spawn(async move {
            if mode_owned == "control_stop" {
                let _ = rt_supersede
                    .ctx
                    .music
                    .control(MusicTransportAction::Stop, None)
                    .await
                    .unwrap();
            } else {
                rt_supersede.ctx.music.ingest_receiver_state(
                    "spotify",
                    MusicProviderKind::Spotify,
                    "Spotify",
                    "Receiver Takeover",
                    "Artist",
                    None,
                    None,
                    true,
                    0,
                    Some(180_000),
                    0,
                    ClockConfidence::Exact,
                    None,
                );
            }
        });

        mutated_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("concurrent supersede did not commit epoch/fence mutation");
        hook_release_tx.send(()).unwrap();
        supersede_task.await.unwrap();
        rt.ctx.music.set_on_epoch_mutation_hook(None);

        let play_res = play_task.await.unwrap();
        assert!(play_res.ok, "{mode}: {:?}", play_res.output);
        assert_eq!(
            play_res.output["superseded"], true,
            "{mode}: mid-hook superseded music.play must return superseded"
        );
        assert_eq!(
            rt.ctx.youtube.playback_state().status,
            YouTubeStatus::Playing,
            "{mode}: superseded music.play must not stop YouTube"
        );
        assert_eq!(rt.ctx.youtube.stop_revision(), stop_rev_before);
        assert!(rt.ctx.sounds.active().is_some_and(|s| s.playing));
        assert!(rt.ctx.ambient.state().active);
        assert_eq!(rt.ctx.settings.get().active_app, "youtube");
        assert!(rt.ctx.music.ready_playback_session_epoch().is_some());
        if mode == "receiver_takeover" {
            assert_eq!(rt.ctx.music.now_playing().title, "Receiver Takeover");
        }
        let _ = rt.ctx.music.stop_local();
    }

    // Case 2B (Finding #3 Part 1 post-hook pre-after_install): Non-WPE `music.play` superseded
    // AFTER `local_play_hook` returns and releases `local_hook_mu`, BEFORE `after_install`
    // acquires `L2 -> music.now_playing`, must return `superseded: true`, stop its installed
    // native decoder once, and leave YouTube, Sounds, Ambient, and `active_app` untouched.
    for mode in ["after_hook_control_stop", "after_hook_receiver_takeover"] {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let _ = rt.ctx.music.stop_local();
        let stop_calls = Arc::new(AtomicUsize::new(0));
        let stop_calls_hook = Arc::clone(&stop_calls);
        music.attach_local_play_hook(Arc::new(|_| Ok(())));
        music.attach_local_control_hook(Arc::new(move |action| {
            if action == MusicTransportAction::Stop {
                stop_calls_hook.fetch_add(1, Ordering::AcqRel);
            }
        }));

        seed_active_media().await;
        let stop_rev_before = rt.ctx.youtube.stop_revision();
        let (before_handoff_tx, before_handoff_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (release_handoff_tx, release_handoff_rx) = std::sync::mpsc::sync_channel::<()>(1);
        rt.ctx.youtube.set_before_stop_lock_hook(move || {
            before_handoff_tx.send(()).unwrap();
            release_handoff_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("after_hook handoff release timed out");
        });

        let rt_play = Arc::clone(&rt);
        let play_task = tokio::spawn(async move {
            rt_play
                .invoke(
                    CallerPrincipal::FamilyVoice,
                    "music.play",
                    json!({ "query": mode }),
                )
                .await
        });
        before_handoff_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("music.play did not reach after_install YouTube stop");

        if mode == "after_hook_control_stop" {
            let _ = rt
                .ctx
                .music
                .control(MusicTransportAction::Stop, None)
                .await
                .unwrap();
        } else {
            rt.ctx.music.ingest_receiver_state(
                "spotify",
                MusicProviderKind::Spotify,
                "Spotify",
                "Receiver Takeover After Hook",
                "Artist",
                None,
                None,
                true,
                0,
                Some(180_000),
                0,
                ClockConfidence::Exact,
                None,
            );
        }
        assert_eq!(
            stop_calls.load(Ordering::Acquire),
            1,
            "{mode}: supersede must stop installed native decoder once before after_install resumes"
        );

        release_handoff_tx.send(()).unwrap();
        let play_res = play_task.await.unwrap();
        assert!(play_res.ok, "{mode}: {:?}", play_res.output);
        assert_eq!(
            play_res.output["superseded"], true,
            "{mode}: post-hook superseded music.play must return superseded"
        );
        assert_eq!(stop_calls.load(Ordering::Acquire), 1);
        assert_eq!(rt.ctx.youtube.playback_state().status, YouTubeStatus::Playing);
        assert_eq!(rt.ctx.youtube.stop_revision(), stop_rev_before);
        assert!(rt.ctx.sounds.active().is_some_and(|s| s.playing));
        assert!(rt.ctx.ambient.state().active);
        assert_eq!(rt.ctx.settings.get().active_app, "youtube");
        assert!(rt.ctx.music.ready_playback_session_epoch().is_some());
        if mode == "after_hook_receiver_takeover" {
            assert_eq!(
                rt.ctx.music.now_playing().title,
                "Receiver Takeover After Hook"
            );
        }
        let _ = rt.ctx.music.stop_local();
    }
}


#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn wpe_music_play_failure_cancellation_and_supersede_roll_back_provisional_music_state() {
    use crate::music::{
        AccountLinkChallenge, AccountLinkPoll, ClockConfidence, DiscoveryAdvertisement,
        ExternalPlaybackSummary, MusicAccount, MusicAccountStore, MusicCapabilities,
        MusicError, MusicProvider, MusicProviderKind, MusicService, MusicTrack,
        MusicTransportAction, PlaybackDispatch,
    };
    use crate::youtube::{YouTubeCatalogProvider, YouTubeService, YouTubeStatus, YouTubeVideo};
    use std::sync::atomic::{AtomicU8, Ordering};

    // mode: 0 = lookup Err, 1 = gated Wait (cancel/abort), 2 = gated Wait (dial stop / supersede)
    struct WpeModeCatalog {
        mode: AtomicU8,
        started: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        release: Arc<tokio::sync::Semaphore>,
    }
    #[async_trait::async_trait]
    impl YouTubeCatalogProvider for WpeModeCatalog {
        async fn search(&self, _: &str, _: usize) -> Result<Vec<YouTubeVideo>, String> {
            Ok(Vec::new())
        }
        async fn get_video(&self, video_id: &str) -> Result<Option<YouTubeVideo>, String> {
            if video_id == "qkSeedVid01" {
                return Ok(Some(YouTubeVideo {
                    category: String::new(),
                    video_id: video_id.to_string(),
                    title: "Existing Video".into(),
                    channel: "Quack".into(),
                    channel_id: None,
                    duration_secs: 60,
                    thumb_url: "https://i.ytimg.com/vi/qkSeedVid01/hqdefault.jpg".into(),
                }));
            }
            match self.mode.load(Ordering::Acquire) {
                0 => Err("simulated WPE YouTube lookup failure".into()),
                _ => {
                    if let Some(tx) = self.started.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    let permit = self.release.acquire().await.unwrap();
                    permit.forget();
                    Ok(Some(YouTubeVideo {
                        category: String::new(),
                        video_id: video_id.to_string(),
                        title: "WPE Song Video".into(),
                        channel: "YouTube Music".into(),
                        channel_id: None,
                        duration_secs: 90,
                        thumb_url: format!("https://i.ytimg.com/vi/{video_id}/hqdefault.jpg"),
                    }))
                }
            }
        }
    }

    struct WpeMusicProvider;
    #[async_trait::async_trait]
    impl MusicProvider for WpeMusicProvider {
        fn id(&self) -> &'static str {
            "youtube_music"
        }
        fn kind(&self) -> MusicProviderKind {
            MusicProviderKind::YouTube
        }
        fn display_name(&self) -> &'static str {
            "YouTube Music"
        }
        fn priority(&self) -> u8 {
            1
        }
        fn capabilities(&self) -> MusicCapabilities {
            MusicCapabilities {
                native_lan_discovery: false,
                same_wifi_zero_login: false,
                multi_account_qr: false,
                catalog_search: true,
                direct_playback: true,
                remote_transport: true,
                exact_lyrics_clock: false,
            }
        }
        fn discovery_info(&self) -> DiscoveryAdvertisement {
            DiscoveryAdvertisement {
                protocol: "mock".into(),
                service_type: "_mock._tcp".into(),
                port: None,
                active: false,
                same_wifi_hint: String::new(),
            }
        }
        fn has_usable_backend(&self, _: Option<&MusicAccount>) -> bool {
            true
        }
        async fn search(
            &self,
            q: &str,
            _: usize,
            _: Option<&MusicAccount>,
        ) -> Result<Vec<MusicTrack>, MusicError> {
            Ok(vec![MusicTrack {
                provider_id: self.id().into(),
                provider_kind: self.kind(),
                track_id: "qkWpeSong01".into(),
                title: q.to_string(),
                artist: "Quack".into(),
                channel_id: None,
                album: None,
                cover_url: None,
                duration_ms: Some(90_000),
                play_uri: "https://www.youtube.com/watch?v=qkWpeSong01".into(),
            }])
        }
        async fn play(
            &self,
            track: &MusicTrack,
            _: Option<&MusicAccount>,
        ) -> Result<PlaybackDispatch, MusicError> {
            Ok(PlaybackDispatch {
                started: true,
                mode: "youtube_wpe".into(),
                message: format!("playing {}", track.title),
                handoff_url: Some(format!(
                    "https://www.youtube.com/watch?v={}",
                    track.track_id
                )),
            })
        }
        async fn control(
            &self,
            _: MusicTransportAction,
            _: Option<&MusicAccount>,
        ) -> Result<(), MusicError> {
            Ok(())
        }
        async fn start_account_link(
            &self,
            _: Option<&str>,
            _: Option<&str>,
        ) -> Result<AccountLinkChallenge, MusicError> {
            Err(MusicError::Backend("unused".into()))
        }
        async fn poll_account_link(&self, _: &str) -> Result<AccountLinkPoll, MusicError> {
            Ok(AccountLinkPoll::Expired)
        }
    }

    let dir = tempdir().unwrap();
    let catalog = Arc::new(WpeModeCatalog {
        mode: AtomicU8::new(0),
        started: std::sync::Mutex::new(None),
        release: Arc::new(tokio::sync::Semaphore::new(0)),
    });
    let yt = Arc::new(YouTubeService::new(Arc::clone(&catalog) as Arc<dyn YouTubeCatalogProvider>, None).unwrap());
    yt.set_viewer_ready(true);
    let accounts = Arc::new(MusicAccountStore::open(dir.path()).unwrap());
    let music = Arc::new(MusicService::with_providers(
        vec![Arc::new(WpeMusicProvider)],
        Arc::clone(&accounts),
        Some("youtube_music".into()),
        None,
    ));
    let mut cfg = QuackRuntimeConfig::new(dir.path());
    cfg.allow_media_fixtures = true;
    cfg.youtube_service = Some(yt);
    cfg.music_service = Some(Arc::clone(&music));
    let rt = Arc::new(QuackRuntime::new(cfg).unwrap());
    rt.ctx.sounds.register_pack(crate::state::SoundPackEntry {
        id: "bell".into(),
        subject: "bell".into(),
        title: "Bell".into(),
        titles: std::collections::BTreeMap::new(),
        qualifier: None,
        visual_path: "packs/bell/cover.jpg".into(),
        images: vec![],
        takes: vec![crate::state::SoundTake {
            id: "bell-take-1".into(),
            path: "packs/bell/take1.ogg".into(),
            labels: std::collections::BTreeMap::new(),
            duration_ms: 800,
            generated: false,
            provenance: None,
            image_id: None,
        }],
        generated: false,
        pinned: false,
        ..Default::default()
    });

    let seed_active = || async {
        assert!(
            rt.invoke(
                CallerPrincipal::FamilyVoice,
                "sounds.play",
                json!({ "subject": "bell" }),
            )
            .await
            .ok
        );
        rt.ctx.youtube.play(Some("qkSeedVid01"), None).await.unwrap();
        let _ = rt.ctx.ambient.start("rain", None, false, 0);
        let _ = rt.ctx.settings.set_active_app("youtube");
    };

    // 1. Failed WPE lookup rolls back provisional `state.playing = false` and clears
    // `pending_handoff_session_epoch`, restoring external AirPlay visibility & active media.
    seed_active().await;
    rt.ctx.music.set_external_session(Some(ExternalPlaybackSummary {
        provider_id: "apple_music".into(),
        provider_kind: MusicProviderKind::AppleMusic,
        source_label: "AirPlay · Phone".into(),
        title: "AirPlay Safe".into(),
        artist: "Artist".into(),
        album: None,
        playing: true,
        paused: false,
        position_ms: 0,
        duration_ms: Some(180_000),
    }));
    let fail_res = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "music.play",
            json!({ "query": "fail" }),
        )
        .await;
    assert!(!fail_res.ok, "WPE lookup error must fail music.play");
    assert!(rt.ctx.music.ready_playback_session_epoch().is_some());
    let np_after_fail = rt.ctx.music.now_playing();
    assert_eq!(np_after_fail.title, "AirPlay Safe");
    assert_eq!(rt.ctx.youtube.playback_state().status, YouTubeStatus::Playing);
    assert!(rt.ctx.sounds.active().is_some_and(|s| s.playing));
    assert!(rt.ctx.ambient.state().active);
    assert_eq!(rt.ctx.settings.get().active_app, "youtube");
    rt.ctx.music.set_external_session(None);

    // 2. Cancelled/dropped WPE future mid-lookup rolls back provisional `state.playing = false`
    // (verified with idle background, so `now_playing().playing == false`).
    catalog.mode.store(1, Ordering::Release);
    let (tx_cancel, rx_cancel) = tokio::sync::oneshot::channel();
    *catalog.started.lock().unwrap() = Some(tx_cancel);
    let rt_cancel = Arc::clone(&rt);
    let cancel_task = tokio::spawn(async move {
        rt_cancel
            .invoke(
                CallerPrincipal::FamilyVoice,
                "music.play",
                json!({ "query": "cancel" }),
            )
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), rx_cancel)
        .await
        .unwrap()
        .unwrap();
    assert!(rt.ctx.music.ready_playback_session_epoch().is_none());
    cancel_task.abort();
    let _ = cancel_task.await;
    assert!(rt.ctx.music.ready_playback_session_epoch().is_some());
    let np_after_cancel = rt.ctx.music.now_playing();
    assert!(!np_after_cancel.playing && !np_after_cancel.paused);
    assert_eq!(rt.ctx.youtube.playback_state().status, YouTubeStatus::Playing);
    assert!(rt.ctx.sounds.active().is_some_and(|s| s.playing));
    assert!(rt.ctx.ambient.state().active);
    assert_eq!(rt.ctx.settings.get().active_app, "youtube");

    // 3. Superseded mid-WPE-lookup via external `youtube.stop()` (advancing YouTube stop_rev
    // without touching MusicService) returns superseded and rolls back `state.playing = false`.
    let (tx_sup, rx_sup) = tokio::sync::oneshot::channel();
    *catalog.started.lock().unwrap() = Some(tx_sup);
    let rt_sup = Arc::clone(&rt);
    let sup_task = tokio::spawn(async move {
        rt_sup
            .invoke(
                CallerPrincipal::FamilyVoice,
                "music.play",
                json!({ "query": "sup_yt_stop" }),
            )
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), rx_sup)
        .await
        .unwrap()
        .unwrap();
    let _ = rt.ctx.youtube.stop();
    catalog.release.add_permits(1);
    let sup_res = sup_task.await.unwrap();
    assert!(sup_res.ok, "{:?}", sup_res.output);
    assert_eq!(sup_res.output["superseded"], true);
    assert!(rt.ctx.music.ready_playback_session_epoch().is_some());
    let np_after_sup = rt.ctx.music.now_playing();
    assert!(
        !np_after_sup.playing && !np_after_sup.paused,
        "superseded WPE lookup must roll back provisional state.playing"
    );

    // 4. Receiver takeover mid-WPE-lookup supersedes WPE and `ClearPendingHandoffGuard`
    // rollback must NOT clobber the replacement receiver track.
    let (tx_rx, rx_rx) = tokio::sync::oneshot::channel();
    *catalog.started.lock().unwrap() = Some(tx_rx);
    let rt_rx = Arc::clone(&rt);
    let rx_task = tokio::spawn(async move {
        rt_rx
            .invoke(
                CallerPrincipal::FamilyVoice,
                "music.play",
                json!({ "query": "sup_receiver" }),
            )
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), rx_rx)
        .await
        .unwrap()
        .unwrap();
    rt.ctx.music.ingest_receiver_state(
        "spotify",
        MusicProviderKind::Spotify,
        "Spotify",
        "Receiver Takeover",
        "Artist",
        None,
        None,
        true,
        0,
        Some(180_000),
        0,
        ClockConfidence::Exact,
        None,
    );
    catalog.release.add_permits(1);
    let rx_res = rx_task.await.unwrap();
    assert!(rx_res.ok, "{:?}", rx_res.output);
    assert_eq!(rx_res.output["superseded"], true);
    let np_after_rx = rt.ctx.music.now_playing();
    assert!(np_after_rx.playing);
    assert_eq!(np_after_rx.title, "Receiver Takeover");

    // 5. External AirPlay takeover mid-WPE-lookup clears provisional `state.playing`,
    // exposes the AirPlay session immediately while lookup is suspended, and keeps AirPlay
    // active after WPE finishes as superseded.
    let (tx_ap, rx_ap) = tokio::sync::oneshot::channel();
    *catalog.started.lock().unwrap() = Some(tx_ap);
    let rt_ap = Arc::clone(&rt);
    let ap_task = tokio::spawn(async move {
        rt_ap
            .invoke(
                CallerPrincipal::FamilyVoice,
                "music.play",
                json!({ "query": "sup_airplay" }),
            )
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), rx_ap)
        .await
        .unwrap()
        .unwrap();
    assert!(rt
        .ctx
        .music
        .update_external_session_for_seq(
            42,
            true,
            || {
                Some(Some(ExternalPlaybackSummary {
                    provider_id: "apple_music".into(),
                    provider_kind: MusicProviderKind::AppleMusic,
                    source_label: "AirPlay · Phone".into(),
                    title: "AirPlay Takeover".into(),
                    artist: "Artist".into(),
                    album: None,
                    playing: true,
                    paused: false,
                    position_ms: 0,
                    duration_ms: Some(180_000),
                }))
            },
        )
        .is_some());
    assert!(rt.ctx.music.is_external_session_active_for_seq(42));
    assert!(rt.ctx.music.ready_playback_session_epoch().is_some());
    let np_during_wpe = rt.ctx.music.now_playing();
    assert!(np_during_wpe.playing);
    assert_eq!(np_during_wpe.title, "AirPlay Takeover");

    catalog.release.add_permits(1);
    let ap_res = ap_task.await.unwrap();
    assert!(ap_res.ok, "{:?}", ap_res.output);
    assert_eq!(ap_res.output["superseded"], true);
    let np_after_ap = rt.ctx.music.now_playing();
    assert!(np_after_ap.playing);
    assert_eq!(np_after_ap.title, "AirPlay Takeover");
}

