// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

#[tokio::test]
async fn media_stop_preserves_its_voice_turn_and_fences_an_external_stop() {
    let dir = tempdir().unwrap();
    let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();
    let turn = rt.ctx.sessions.begin_turn();
    assert!(!rt.ctx.take_media_stop_requested());
    let voice = rt.invoke(CallerPrincipal::FamilyVoice, "media_stop", json!({})).await;
    assert!(voice.ok, "{:?}", voice.output);
    assert_eq!(voice.output["new_turn_id"], turn);
    assert_eq!(rt.ctx.sessions.current_turn_id(), turn);
    assert!(rt.ctx.take_media_stop_requested());
    assert!(!rt.ctx.take_media_stop_requested());

    let touch = rt.invoke(CallerPrincipal::TouchUi, "media.stop", json!({})).await;
    assert!(touch.ok, "{:?}", touch.output);
    assert_eq!(touch.output["new_turn_id"], turn + 1);
    assert_eq!(rt.ctx.sessions.current_turn_id(), turn + 1);
    assert!(rt.ctx.take_media_stop_requested());
}


#[tokio::test]
async fn music_voice_open_request_dispatches_once_and_invalid_targets_leave_playback_alone() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = QuackRuntimeConfig::new(dir.path());
    cfg.allow_media_fixtures = true;
    let rt = QuackRuntime::new(cfg).unwrap();
    let mut args = json!({"action":"play"});
    crate::music::ground_song_query("music", &mut args, "Play music on Spotify");
    let started = rt.invoke(CallerPrincipal::FamilyVoice, "music", args).await;
    assert!(started.ok, "{}", started.output);
    assert_eq!(started.output["dispatch"]["started"], true);
    assert_eq!(started.output["track"]["provider_id"], "spotify");
    let epoch = rt.ctx.music.playback_session_epoch();
    for (tool, args) in [
        ("music", json!({"action":"play"})),
        ("music.play", json!({"query":" "})),
        ("music.play", json!({"discover":true,"query":42})),
    ] {
        assert!(!rt.invoke(CallerPrincipal::FamilyVoice, tool, args).await.ok);
        assert_eq!(rt.ctx.music.playback_session_epoch(), epoch);
    }
}


#[tokio::test]
async fn music_tools_and_voice_intents_work() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = QuackRuntimeConfig::new(dir.path());
    cfg.allow_media_fixtures = true;
    let rt = QuackRuntime::new(cfg).unwrap();

    // Voice intent routing for Spotify, YouTube Music, lyrics, and default player.
    let (t1, a1) = route_utterance_to_tool("play bohemian rhapsody on spotify", false).unwrap();
    assert_eq!(t1, "music.play");
    assert_eq!(a1["provider"], "spotify");
    assert_eq!(a1["query"], "bohemian rhapsody");

    let (t2, a2) = route_utterance_to_tool("play chill beats on youtube music", false).unwrap();
    assert_eq!(t2, "music.play");
    assert_eq!(a2["provider"], "youtube_music");
    assert_eq!(a2["query"], "chill beats");

    let (t3, a3) = route_utterance_to_tool("show lyrics", false).unwrap();
    assert_eq!(t3, "music.lyrics");
    assert_eq!(a3["action"], "show");

    let (t4, a4) =
        route_utterance_to_tool("set default music player to youtube music", false).unwrap();
    assert_eq!(t4, "music.set_default");
    assert_eq!(a4["provider"], "youtube_music");

    // End-to-end tool invocations via FamilyVoice wire names.
    let def = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "music_set_default",
            json!({ "provider": "youtube_music" }),
        )
        .await;
    assert!(def.ok, "{:?}", def.output);
    assert_eq!(def.output["default_provider"], "youtube_music");

    let play_default = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "music_play",
            json!({ "query": "chill beats" }),
        )
        .await;
    assert!(play_default.ok, "{:?}", play_default.output);
    assert_eq!(play_default.output["track"]["provider_id"], "youtube_music");

    let play_spotify = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "music_play",
            json!({ "query": "bohemian rhapsody", "provider": "spotify" }),
        )
        .await;
    assert!(play_spotify.ok, "{:?}", play_spotify.output);
    assert_eq!(play_spotify.output["track"]["provider_id"], "spotify");

    let lyrics = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "music_lyrics",
            json!({ "action": "show" }),
        )
        .await;
    assert!(lyrics.ok, "{:?}", lyrics.output);
    assert_eq!(lyrics.output["lyrics_visible"], true);

    let providers = rt
        .invoke(CallerPrincipal::TouchUi, "music.providers", json!({}))
        .await;
    assert!(providers.ok, "{:?}", providers.output);
    assert!(providers.output["providers"].as_array().unwrap().len() >= 4);

    let stop = rt
        .invoke(CallerPrincipal::FamilyVoice, "media_stop", json!({}))
        .await;
    assert!(stop.ok);
    assert_eq!(stop.output["stopped_music"], true);
}


#[tokio::test]
async fn unconfigured_runtime_youtube_and_music_fail_without_fixtures() {
    let dir = tempfile::tempdir().unwrap();
    let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();
    assert!(!rt.youtube_configured());
    assert!(!rt.music_configured());

    let yt_search = rt
        .invoke(CallerPrincipal::FamilyVoice, "youtube.search", json!({ "query": "ducks" }))
        .await;
    assert!(!yt_search.ok);
    let yt_play = rt
        .invoke(CallerPrincipal::FamilyVoice, "youtube.play", json!({ "query": "Five Little Ducks" }))
        .await;
    assert!(!yt_play.ok);
    let music_play = rt
        .invoke(CallerPrincipal::FamilyVoice, "music.play", json!({ "query": "jazz" }))
        .await;
    assert!(!music_play.ok);
    let music_spotify = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "music.play",
            json!({ "query": "Bohemian Rhapsody", "provider": "spotify" }),
        )
        .await;
    assert!(!music_spotify.ok);
}


#[tokio::test]
async fn music_play_trailing_stop_rechecks_epochs_under_youtube_playback_lock() {
    let dir = tempdir().unwrap();
    let mut rt_cfg = QuackRuntimeConfig::new(dir.path());
    rt_cfg.allow_media_fixtures = true;
    let youtube = Arc::new(crate::youtube::YouTubeService::with_fixture());
    youtube.set_viewer_ready(true);
    rt_cfg.youtube_service = Some(youtube);
    let rt = Arc::new(QuackRuntime::new(rt_cfg).unwrap());

    let (exp_l, exp_s) = (
        rt.ctx.youtube.launch_revision(),
        rt.ctx.youtube.stop_revision(),
    );
    let (in_lock_tx, in_lock_rx) = std::sync::mpsc::sync_channel::<()>(1);
    let (before_lock_tx, before_lock_rx) = std::sync::mpsc::sync_channel::<()>(1);

    let yt_for_dial = Arc::clone(&rt.ctx.youtube);
    let music_for_dial = Arc::clone(&rt.ctx.music);
    let settings_for_dial = Arc::clone(&rt.ctx.settings);
    let dial_thread = std::thread::spawn(move || {
        let local_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        local_rt.block_on(yt_for_dial.play_cast_video_if_unmodified_with_revisions(
            "qkDuckSng01",
            0,
            exp_l,
            exp_s,
            |commit| {
                in_lock_tx.send(()).unwrap();
                before_lock_rx
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .expect("music.play did not reach before_music_youtube_stop_lock_hook");
                std::thread::sleep(std::time::Duration::from_millis(20));
                commit();
                music_for_dial.stop_local();
                let _ = settings_for_dial.set_active_app("youtube");
            },
        ))
    });

    in_lock_rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap();
    rt.ctx.youtube.set_before_stop_lock_hook(move || {
        let _ = before_lock_tx.send(());
    });

    let music_res = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "music.play",
            json!({ "query": "chill beats" }),
        )
        .await;
    assert!(music_res.ok, "{:?}", music_res.output);
    let dial_res = dial_thread.join().unwrap().unwrap();
    assert!(dial_res.is_some(), "concurrent DIAL launch should commit");
    assert_eq!(
        music_res.output["superseded"], true,
        "trailing music.play stop waiting on YouTubeService::playback must abort once DIAL commit advances stop_fence_epoch"
    );
    assert_eq!(
        rt.ctx.youtube.playback_state().status,
        crate::youtube::YouTubeStatus::Playing,
        "trailing music.play stop must never stop replacement DIAL playback"
    );
    assert_eq!(
        rt.ctx.youtube.playback_state().video_id.as_deref(),
        Some("qkDuckSng01")
    );
    assert_eq!(rt.ctx.youtube.stop_revision(), exp_s);
    assert_eq!(
        rt.ctx.settings.get().active_app, "youtube",
        "superseded music.play must not overwrite active_app to airplay"
    );
}


#[tokio::test]
async fn youtube_play_and_open_under_lock_recheck_blocks_late_lookup_and_side_effects() {
    use crate::youtube::{YouTubeCatalogProvider, YouTubeService, YouTubeStatus, YouTubeVideo};

    struct GatedCatalogProvider {
        get_started: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        get_release: Arc<tokio::sync::Semaphore>,
        search_started: tokio::sync::mpsc::UnboundedSender<()>,
        search_release: Arc<tokio::sync::Semaphore>,
    }

    #[async_trait::async_trait]
    impl YouTubeCatalogProvider for GatedCatalogProvider {
        async fn search(
            &self,
            _query: &str,
            _limit: usize,
        ) -> Result<Vec<YouTubeVideo>, String> {
            let _ = self.search_started.send(());
            let permit = self.search_release.acquire().await.unwrap();
            permit.forget();
            Ok(vec![YouTubeVideo {
                category: String::new(),
                video_id: "qkDuckSng01".into(),
                title: "Slow Search Duck".into(),
                channel: "Quack".into(),
                channel_id: None,
                duration_secs: 60,
                thumb_url: "https://i.ytimg.com/vi/qkDuckSng01/hqdefault.jpg".into(),
            }])
        }

        async fn get_video(&self, video_id: &str) -> Result<Option<YouTubeVideo>, String> {
            if let Some(tx) = self.get_started.lock().unwrap().take() {
                let _ = tx.send(());
            }
            let permit = self.get_release.acquire().await.unwrap();
            permit.forget();
            Ok(Some(YouTubeVideo {
                category: String::new(),
                video_id: video_id.to_string(),
                title: "Slow Lookup Duck".into(),
                channel: "Quack".into(),
                channel_id: None,
                duration_secs: 60,
                thumb_url: format!("https://i.ytimg.com/vi/{video_id}/hqdefault.jpg"),
            }))
        }
    }

    let dir = tempdir().unwrap();
    let (get_started_tx, get_started_rx) = tokio::sync::oneshot::channel();
    let get_release = Arc::new(tokio::sync::Semaphore::new(0));
    let (search_started_tx, mut search_started_rx) = tokio::sync::mpsc::unbounded_channel();
    let search_release = Arc::new(tokio::sync::Semaphore::new(0));
    let provider = Arc::new(GatedCatalogProvider {
        get_started: std::sync::Mutex::new(Some(get_started_tx)),
        get_release: Arc::clone(&get_release),
        search_started: search_started_tx,
        search_release: Arc::clone(&search_release),
    });
    let youtube = Arc::new(YouTubeService::new(provider, None).unwrap());
    youtube.set_viewer_ready(true);

    let mut rt_cfg = QuackRuntimeConfig::new(dir.path());
    rt_cfg.youtube_service = Some(youtube);
    let rt = Arc::new(QuackRuntime::new(rt_cfg).unwrap());

    rt.ctx.sounds.register_pack(SoundPackEntry {
        id: "bell".into(),
        subject: "bell".into(),
        title: "Bell".into(),
        titles: BTreeMap::new(),
        qualifier: None,
        visual_path: "packs/bell/cover.jpg".into(),
        images: vec![],
        takes: vec![crate::state::SoundTake {
            id: "bell-take-1".into(),
            path: "packs/bell/take1.ogg".into(),
            labels: BTreeMap::new(),
            duration_ms: 800,
            generated: false,
            provenance: None,
            image_id: None,
        }],
        generated: false,
        pinned: false,
        ..Default::default()
    });

    // Part 1: `youtube.play` passes pre-lookup stop check, then stop advances `stop_revision`
    // and starts replacement sound + sets active_app = "clock" BEFORE `get_video` resolves.
    let play_task = tokio::spawn({
        let rt = Arc::clone(&rt);
        async move {
            rt.invoke(
                CallerPrincipal::TouchUi,
                "youtube.play",
                json!({ "video_id": "qkDuckSng01" }),
            )
            .await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), get_started_rx)
        .await
        .expect("get_video started after pre-lookup check")
        .unwrap();
    let sound_start = rt
        .invoke(CallerPrincipal::FamilyVoice, "sounds.play", json!({ "subject": "bell" }))
        .await;
    assert!(sound_start.ok, "{:?}", sound_start.output);
    let _ = rt.ctx.settings.set_active_app("clock");
    get_release.add_permits(1);

    let play_res = play_task.await.unwrap();
    assert!(play_res.ok, "{:?}", play_res.output);
    assert_eq!(play_res.output["status"], "superseded");
    assert_eq!(rt.ctx.youtube.playback_state().status, YouTubeStatus::Idle);
    assert!(
        rt.ctx.sounds.active().is_some_and(|s| s.playing),
        "superseded youtube.play must not stop replacement sound"
    );
    assert_eq!(
        rt.ctx.settings.get().active_app, "clock",
        "superseded youtube.play must not clobber active_app"
    );

    // Part 2: `youtube.open` passes initial `expected_stop_rev`, then stop advances
    // `stop_revision` and starts replacement sound + sets active_app = "clock" BEFORE `search` resolves.
    let open_task = tokio::spawn({
        let rt = Arc::clone(&rt);
        async move {
            rt.invoke(
                CallerPrincipal::TouchUi,
                "youtube.open",
                json!({ "query": "ducks" }),
            )
            .await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), search_started_rx.recv())
        .await
        .expect("search started after initial stop_revision sample")
        .unwrap();
    let sound_start_2 = rt
        .invoke(CallerPrincipal::FamilyVoice, "sounds.play", json!({ "subject": "bell" }))
        .await;
    assert!(sound_start_2.ok, "{:?}", sound_start_2.output);
    let _ = rt.ctx.settings.set_active_app("clock");
    search_release.add_permits(1);

    let open_res = open_task.await.unwrap();
    assert!(open_res.ok, "{:?}", open_res.output);
    assert_eq!(open_res.output["status"], "superseded");
    assert_eq!(rt.ctx.youtube.playback_state().status, YouTubeStatus::Idle);
    assert!(
        rt.ctx.youtube.last_results().is_empty(),
        "superseded youtube.open(query) must not populate browse results after stop"
    );
    assert!(
        rt.ctx.sounds.active().is_some_and(|s| s.playing),
        "superseded youtube.open must not stop replacement sound"
    );
    assert_eq!(
        rt.ctx.settings.get().active_app, "clock",
        "superseded youtube.open must not clobber active_app"
    );

    // Part 3: `youtube.search` passes initial `expected_stop_rev`, then stop advances
    // `stop_revision` BEFORE `search` resolves: must not flip Idle -> Browsing or mutate results/category.
    let search_task = tokio::spawn({
        let rt = Arc::clone(&rt);
        async move {
            rt.invoke(
                CallerPrincipal::TouchUi,
                "youtube.search",
                json!({ "query": "ducks", "category": "Music" }),
            )
            .await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), search_started_rx.recv())
        .await
        .expect("youtube.search started after initial stop_revision sample")
        .unwrap();
    let _ = rt.ctx.youtube.stop_with_revision();
    search_release.add_permits(1);

    let search_res = search_task.await.unwrap();
    assert!(search_res.ok, "{:?}", search_res.output);
    assert_eq!(search_res.output["status"], "superseded");
    assert_eq!(rt.ctx.youtube.playback_state().status, YouTubeStatus::Idle);
    assert!(
        rt.ctx.youtube.last_results().is_empty(),
        "superseded youtube.search must not populate last_results after stop"
    );
    assert_eq!(
        rt.ctx.youtube.browse_category(), "All",
        "superseded youtube.search must not change browse_category"
    );
}


#[test]
fn reconcile_music_youtube_stop_holds_lock_across_stop_now() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let dir = tempdir().unwrap();
    let youtube = Arc::new(crate::youtube::YouTubeService::with_fixture());
    youtube.set_viewer_ready(true);
    let mut rt_cfg = QuackRuntimeConfig::new(dir.path());
    rt_cfg.youtube_service = Some(youtube);
    let rt = Arc::new(QuackRuntime::new(rt_cfg).unwrap());

    rt.ctx.music.ingest_receiver_state(
        "spotify",
        crate::music::MusicProviderKind::Spotify,
        "Spotify",
        "Song Lock",
        "Artist",
        None,
        None,
        true,
        0,
        Some(180_000),
        0,
        crate::music::ClockConfidence::Exact,
        None,
    );
    let ep = rt.ctx.music.playback_session_epoch();
    let fence = rt.ctx.music.stop_fence_epoch();
    let s0 = rt.ctx.youtube.stop_revision();

    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel::<()>(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel::<()>(1);
    let rt_reconcile = Arc::clone(&rt);
    let reconcile_thread = std::thread::spawn(move || {
        rt_reconcile.ctx.reconcile_music_youtube_stop_for_epoch(
            ep,
            fence,
            |_ep, _fence| {
                assert!(
                    rt_reconcile.ctx.music_youtube_stop.try_lock().is_err(),
                    "music_youtube_stop lock must be held across StopNow commit"
                );
                entered_tx.send(()).unwrap();
                release_rx
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .expect("release timed out");
                Some(rt_reconcile.ctx.youtube.stop_with_revision().1)
            },
            |rev| rev,
        )
    });

    entered_rx
        .recv_timeout(std::time::Duration::from_secs(2))
        .unwrap();

    let barrier = Arc::new(std::sync::Barrier::new(2));
    let tool_stop_done = Arc::new(AtomicBool::new(false));
    let rt_tool = Arc::clone(&rt);
    let b_tool = Arc::clone(&barrier);
    let done_tool = Arc::clone(&tool_stop_done);
    let tool_thread = std::thread::spawn(move || {
        b_tool.wait();
        let res = rt_tool.ctx.stop_youtube_once_for_music_epoch(ep, fence);
        done_tool.store(true, Ordering::Release);
        res
    });

    barrier.wait();
    assert!(
        rt.ctx.music_youtube_stop.try_lock().is_err(),
        "music_youtube_stop must stay locked while StopNow is uncommitted"
    );
    assert!(
        !tool_stop_done.load(Ordering::Acquire),
        "stop_youtube_once_for_music_epoch must block until StopNow commits"
    );

    release_tx.send(()).unwrap();
    let rec_res = reconcile_thread.join().unwrap();
    let tool_res = tool_thread.join().unwrap();
    assert_eq!(rec_res, Some(s0 + 1));
    assert_eq!(tool_res, None);
    assert!(tool_stop_done.load(Ordering::Acquire));
    assert_eq!(rt.ctx.youtube.stop_revision(), s0 + 1);
}


#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn sounds_play_and_youtube_play_share_atomic_commit_boundary() {
    use crate::youtube::{YouTubeCatalogProvider, YouTubeService, YouTubeStatus, YouTubeVideo};

    struct GatedGetVideo {
        started: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        release: Arc<tokio::sync::Semaphore>,
    }
    #[async_trait::async_trait]
    impl YouTubeCatalogProvider for GatedGetVideo {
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
                title: "Racy Duck".into(),
                channel: "Quack".into(),
                channel_id: None,
                duration_secs: 60,
                thumb_url: format!("https://i.ytimg.com/vi/{video_id}/hqdefault.jpg"),
            }))
        }
    }

    let dir = tempdir().unwrap();
    let (get_started_tx, get_started_rx) = tokio::sync::oneshot::channel();
    let get_release = Arc::new(tokio::sync::Semaphore::new(0));
    let catalog = Arc::new(GatedGetVideo {
        started: std::sync::Mutex::new(Some(get_started_tx)),
        release: Arc::clone(&get_release),
    });
    let youtube = Arc::new(
        YouTubeService::new(Arc::clone(&catalog) as Arc<dyn YouTubeCatalogProvider>, None)
            .unwrap(),
    );
    youtube.set_viewer_ready(true);
    let mut rt_cfg = QuackRuntimeConfig::new(dir.path());
    rt_cfg.youtube_service = Some(youtube);
    let rt = Arc::new(QuackRuntime::new(rt_cfg).unwrap());
    rt.ctx.sounds.register_pack(SoundPackEntry {
        id: "bell".into(),
        subject: "bell".into(),
        title: "Bell".into(),
        titles: BTreeMap::new(),
        qualifier: None,
        visual_path: "packs/bell/cover.jpg".into(),
        images: vec![],
        takes: vec![crate::state::SoundTake {
            id: "bell-take-1".into(),
            path: "packs/bell/take1.ogg".into(),
            labels: BTreeMap::new(),
            duration_ms: 800,
            generated: false,
            provenance: None,
            image_id: None,
        }],
        generated: false,
        pinned: false,
        ..Default::default()
    });

    // Part A: Pause `youtube.play` at `before_commit_lock_hook`. While `sounds.play` is about
    // to acquire `YouTubeService::playback`, verify `sounds` has NOT published yet, release
    // `youtube.play` to commit under lock first, and confirm `sounds.play` then publishes
    // atomically and stops YouTube without leaving both silent.
    let (at_boundary_tx, at_boundary_rx) = tokio::sync::oneshot::channel();
    let (boundary_release_tx, boundary_release_rx) = std::sync::mpsc::sync_channel::<()>(1);
    rt.ctx.youtube.set_before_commit_lock_hook(move || {
        let _ = at_boundary_tx.send(());
        boundary_release_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("boundary release timed out");
    });

    let (yt_done_tx, yt_done_rx) = std::sync::mpsc::sync_channel::<()>(1);
    let yt_task_a = tokio::spawn({
        let rt = Arc::clone(&rt);
        async move {
            let res = rt
                .invoke(
                    CallerPrincipal::TouchUi,
                    "youtube.play",
                    json!({ "video_id": "qkDuckSng01" }),
                )
                .await;
            let _ = yt_done_tx.send(());
            res
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), get_started_rx)
        .await
        .unwrap()
        .unwrap();
    get_release.add_permits(1);
    tokio::time::timeout(std::time::Duration::from_secs(2), at_boundary_rx)
        .await
        .unwrap()
        .unwrap();

    let rt_hook = Arc::clone(&rt);
    rt.ctx.youtube.set_before_stop_lock_hook(move || {
        assert!(
            rt_hook.ctx.sounds.active().is_none(),
            "sounds.play must not publish active presentation before acquiring YouTube playback lock"
        );
        boundary_release_tx.send(()).unwrap();
        yt_done_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("youtube.play did not finish before sounds.play acquired playback lock");
    });

    let sound_res_a = rt
        .invoke(CallerPrincipal::FamilyVoice, "sounds.play", json!({ "subject": "bell" }))
        .await;
    assert!(sound_res_a.ok, "{:?}", sound_res_a.output);
    assert_eq!(sound_res_a.output["status"], "playing");
    let yt_res_a = yt_task_a.await.unwrap();
    assert!(yt_res_a.ok, "{:?}", yt_res_a.output);
    assert_eq!(yt_res_a.output["status"], "playing");
    assert!(
        rt.ctx.sounds.active().is_some_and(|s| s.playing),
        "atomic commit must not leave Sound Pack and YouTube both stopped"
    );
    assert_eq!(rt.ctx.youtube.playback_state().status, YouTubeStatus::Idle);
    assert_eq!(rt.ctx.settings.get().active_app, "sounds");

    // Part B: Reverse arrival order where `sounds.play` commits first while `youtube.play`
    // waits at `before_commit_lock_hook`; the older `youtube.play` must be superseded.
    let _ = rt.ctx.sounds.close();
    let _ = rt.ctx.youtube.stop();
    let (get_started_tx_b, get_started_rx_b) = tokio::sync::oneshot::channel();
    *catalog.started.lock().unwrap() = Some(get_started_tx_b);
    let (at_boundary_tx_b, at_boundary_rx_b) = tokio::sync::oneshot::channel();
    let (boundary_release_tx_b, boundary_release_rx_b) = std::sync::mpsc::sync_channel::<()>(1);
    rt.ctx.youtube.set_before_commit_lock_hook(move || {
        let _ = at_boundary_tx_b.send(());
        boundary_release_rx_b
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("boundary B release timed out");
    });

    let yt_task_b = tokio::spawn({
        let rt = Arc::clone(&rt);
        async move {
            rt.invoke(
                CallerPrincipal::TouchUi,
                "youtube.play",
                json!({ "video_id": "qkDuckSng01" }),
            )
            .await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), get_started_rx_b)
        .await
        .unwrap()
        .unwrap();
    get_release.add_permits(1);
    tokio::time::timeout(std::time::Duration::from_secs(2), at_boundary_rx_b)
        .await
        .unwrap()
        .unwrap();

    let sound_res_b = rt
        .invoke(CallerPrincipal::FamilyVoice, "sounds.play", json!({ "subject": "bell" }))
        .await;
    assert!(sound_res_b.ok, "{:?}", sound_res_b.output);
    assert_eq!(sound_res_b.output["status"], "playing");
    boundary_release_tx_b.send(()).unwrap();

    let yt_res_b = yt_task_b.await.unwrap();
    assert!(yt_res_b.ok, "{:?}", yt_res_b.output);
    assert_eq!(yt_res_b.output["status"], "superseded");
    assert!(
        rt.ctx.sounds.active().is_some_and(|s| s.playing),
        "published Sound Pack must never be silenced by an older youtube.play commit"
    );
    assert_eq!(rt.ctx.youtube.playback_state().status, YouTubeStatus::Idle);
    assert_eq!(rt.ctx.settings.get().active_app, "sounds");
}


#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catalog_commit_rechecks_stop_revision_under_playback_lock_across_check_to_lock_gap() {
    use crate::youtube::{YouTubeService, YouTubeStatus};

    let dir = tempdir().unwrap();
    let youtube = Arc::new(YouTubeService::with_fixture());
    youtube.set_viewer_ready(true);
    let mut rt_cfg = QuackRuntimeConfig::new(dir.path());
    rt_cfg.youtube_service = Some(youtube);
    let rt = Arc::new(QuackRuntime::new(rt_cfg).unwrap());

    for (tool, args, label) in [
        ("youtube.play", json!({ "video_id": "qkDuckSng01" }), "youtube.play"),
        ("youtube.play", json!({ "query": "ducks" }), "youtube.play(query)"),
        ("youtube.open", json!({ "query": "ducks" }), "youtube.open"),
        ("youtube.search", json!({ "query": "ducks", "category": "Music" }), "youtube.search"),
    ] {
        rt.ctx.youtube.seed_qa_state(Vec::new(), None, Vec::new());
        let _ = rt.ctx.youtube.stop();
        let _ = rt.ctx.settings.set_active_app("clock");
        let (in_lock_tx, in_lock_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (proceed_tx, proceed_rx) = std::sync::mpsc::sync_channel::<()>(1);

        let yt_thread = Arc::clone(&rt.ctx.youtube);
        let settings_thread = Arc::clone(&rt.ctx.settings);
        let stopper = std::thread::spawn(move || {
            yt_thread.stop_if_current(|commit| {
                in_lock_tx.send(()).unwrap();
                proceed_rx
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .expect("proceed signal timed out");
                std::thread::sleep(std::time::Duration::from_millis(20));
                commit();
                let _ = settings_thread.set_active_app("sounds");
            });
        });

        in_lock_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        rt.ctx.youtube.set_before_commit_lock_hook(move || {
            let _ = proceed_tx.send(());
        });

        let res = rt.invoke(CallerPrincipal::TouchUi, tool, args).await;
        stopper.join().unwrap();

        assert!(res.ok, "{label}: {:?}", res.output);
        assert_eq!(
            res.output["status"], "superseded",
            "{label} must reject commit when stop_revision bumps while waiting on playback lock"
        );
        assert_eq!(
            rt.ctx.youtube.playback_state().status,
            YouTubeStatus::Idle,
            "{label} must leave YouTube Idle"
        );
        assert!(
            rt.ctx.youtube.last_results().is_empty(),
            "{label} must not write last_results when superseded under lock"
        );
        assert_eq!(
            rt.ctx.settings.get().active_app, "sounds",
            "{label} must not clobber active_app"
        );
    }
}


#[tokio::test]
async fn youtube_control_audio_only_captions_find_moment_and_prompt_chapters() {
    let dir = tempdir().unwrap();
    let mut cfg = QuackRuntimeConfig::new(dir.path());
    cfg.allow_media_fixtures = true;
    let rt = QuackRuntime::new(cfg).unwrap();

    let play_res = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "youtube.play",
            json!({ "query": "pasta" }),
        )
        .await;
    assert!(play_res.ok, "{:?}", play_res.output);

    // Disable SponsorBlock network calls for offline test and inject description chapters.
    rt.ctx.youtube.set_sponsorblock_enabled(false);
    let vid = rt.ctx.youtube.playback_state().video_id.unwrap();
    rt.ctx.youtube.spawn_background_enrichment(
        vid,
        612,
        Some("0:00 Intro\n1:30 Garlic Prep\n4:00 Tomato Simmer".into()),
        vec![],
    );

    // Prompt preview exposes compact redacted active_youtube_chapters.
    let prompt = rt.prompt_preview_cached(None);
    assert!(
        prompt.contains("- active_youtube_chapters: 0:00 Intro | 1:30 Garlic Prep | 4:00 Tomato Simmer"),
        "missing active_youtube_chapters in prompt:\n{prompt}"
    );

    // audio_only toggle & explicit off/video.
    let a_on = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "youtube.control",
            json!({ "action": "audio_only" }),
        )
        .await;
    assert!(a_on.ok, "{:?}", a_on.output);
    assert_eq!(a_on.output["status"], "ok");
    assert_eq!(a_on.output["audio_only"], true);

    let a_off = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "youtube.control",
            json!({ "action": "audio_only", "query": "video" }),
        )
        .await;
    assert!(a_off.ok, "{:?}", a_off.output);
    assert_eq!(a_off.output["audio_only"], false);

    // captions language name normalization, off, and invalid rejection.
    let c_he = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "youtube.control",
            json!({ "action": "captions", "query": "Hebrew" }),
        )
        .await;
    assert!(c_he.ok, "{:?}", c_he.output);
    assert_eq!(c_he.output["status"], "ok");
    assert_eq!(c_he.output["captions_enabled"], true);
    assert_eq!(c_he.output["caption_lang"], "he");

    let c_off = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "youtube.control",
            json!({ "action": "captions", "query": "off" }),
        )
        .await;
    assert!(c_off.ok, "{:?}", c_off.output);
    assert_eq!(c_off.output["captions_enabled"], false);

    let c_bad = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "youtube.control",
            json!({ "action": "captions", "query": "en&evil=1" }),
        )
        .await;
    assert!(!c_bad.ok, "invalid caption lang must be rejected");

    // find_moment hit seeks playback and returns matched chapter; miss returns not_found.
    let hit = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "youtube.control",
            json!({ "action": "find_moment", "query": "garlic" }),
        )
        .await;
    assert!(hit.ok, "{:?}", hit.output);
    assert_eq!(hit.output["status"], "ok");
    assert_eq!(hit.output["position_secs"], 90);
    assert_eq!(hit.output["matched"], "Garlic Prep");
    assert_eq!(rt.ctx.youtube.playback_state().position_secs, 90);

    let miss = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "youtube.control",
            json!({ "action": "find_moment", "query": "quantum physics" }),
        )
        .await;
    assert!(miss.ok, "{:?}", miss.output);
    assert_eq!(miss.output["status"], "not_found");
}


#[tokio::test]
async fn kids_mode_blocks_music_play_youtube_and_external_mcp_and_continue_transfer_work() {
    use crate::family_link::{AcceptInviteRequest, LinkScope, MusicTransferPayload};
    use crate::youtube::YouTubeStatus;
    use crate::youtube_policy::{
        AllowedYouTubeChannel, RoomYouTubePolicy, YouTubeHistoryEntry, YouTubePolicyUpdate,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let dir = tempdir().unwrap();
    let mut cfg = QuackRuntimeConfig::new(dir.path().to_path_buf());
    cfg.allow_media_fixtures = true;
    cfg.allow_loopback_link_http = true;
    let rt = QuackRuntime::new(cfg).unwrap();

    // Pin deterministic daytime clock so tests are independent of host wall-clock hour.
    rt.ctx
        .youtube_policy
        .set_clock(Arc::new(|| (2026, 20261208, 14)));

    // Enable Kids Mode allowlisting ONLY Little Pond Music (qkDuckSng01 => UCQuackFixture0000000002).
    rt.ctx
        .youtube_policy
        .apply_owner_update(YouTubePolicyUpdate {
            household_allowlist: Some(vec![AllowedYouTubeChannel {
                channel_id: "UCQuackFixture0000000002".into(),
                name: "Little Pond Music".into(),
            }]),
            room: Some(RoomYouTubePolicy {
                kids_mode_enabled: true,
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();

    // 1. music.play(provider="youtube") is blocked fail-closed for unallowlisted channels.
    let blocked_music_yt = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "music.play",
            json!({ "query": "Cozy Kitchen Jazz", "provider": "youtube" }),
        )
        .await;
    assert!(
        !blocked_music_yt.ok,
        "music.play(provider=youtube) must fail closed in Kids Mode: {:?}",
        blocked_music_yt.output
    );

    // 2. Even explicitly scoped ExternalMcp cannot bypass Kids Mode on youtube.play or music.play.
    rt.ctx
        .set_mcp_scope(McpClientScope::with_domains(["youtube", "music"]));
    let mcp_yt_blocked = rt
        .invoke(
            CallerPrincipal::ExternalMcp,
            "youtube.play",
            json!({ "video_id": "dQw4w9WgXcQ" }),
        )
        .await;
    assert!(
        !mcp_yt_blocked.ok,
        "ExternalMcp youtube.play must fail closed in Kids Mode: {:?}",
        mcp_yt_blocked.output
    );
    let mcp_music_blocked = rt
        .invoke(
            CallerPrincipal::ExternalMcp,
            "music.play",
            json!({ "query": "Cozy Kitchen Jazz", "provider": "youtube_music" }),
        )
        .await;
    assert!(
        !mcp_music_blocked.ok,
        "ExternalMcp music.play(youtube_music) must fail closed in Kids Mode: {:?}",
        mcp_music_blocked.output
    );

    // 3. History continue is blocked in Kids Mode when latest history entry is unallowlisted.
    rt.ctx.youtube_history.record_position(YouTubeHistoryEntry {
        video_id: "dQw4w9WgXcQ".into(),
        title: "Blocked Jazz".into(),
        channel: "Quack Lounge".into(),
        channel_id: Some("UCQuackFixture0000000001".into()),
        position_secs: 88,
        duration_secs: 3600,
        audio_only: false,
        updated_at_epoch: 1_760_000_000,
    });
    let cont_blocked = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "youtube.control",
            json!({ "action": "continue" }),
        )
        .await;
    assert!(!cont_blocked.ok, "continue must fail closed on unallowlisted history");

    // 4. Allowlisted history entry resumes cleanly at saved position_secs and audio_only.
    rt.ctx.youtube_history.record_position(YouTubeHistoryEntry {
        video_id: "qkDuckSng01".into(),
        title: "Five Little Ducks — Kids Sing-Along".into(),
        channel: "Little Pond Music".into(),
        channel_id: Some("UCQuackFixture0000000002".into()),
        position_secs: 77,
        duration_secs: 185,
        audio_only: true,
        updated_at_epoch: 1_760_000_100,
    });
    let cont_ok = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "youtube.control",
            json!({ "action": "continue" }),
        )
        .await;
    assert!(cont_ok.ok, "{:?}", cont_ok.output);
    assert_eq!(cont_ok.output["status"], "playing");
    assert_eq!(cont_ok.output["playback"]["video_id"], "qkDuckSng01");
    assert_eq!(cont_ok.output["playback"]["position_secs"], 77);
    assert_eq!(cont_ok.output["playback"]["audio_only"], true);

    // 5. youtube.control(action="transfer") posts backward-compatible MusicTransferPayload to SameHome peer.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let peer_addr = listener.local_addr().unwrap();
    let captured_body = Arc::new(Mutex::new(String::new()));
    let captured_clone = Arc::clone(&captured_body);
    let peer_server = tokio::spawn(async move {
        if let Ok((mut sock, _)) = listener.accept().await {
            let mut raw = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut content_len: Option<usize> = None;
            let mut header_end: Option<usize> = None;
            while raw.len() < 32 * 1024 {
                let n = sock.read(&mut chunk).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&chunk[..n]);
                if header_end.is_none()
                    && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    header_end = Some(pos + 4);
                    let hdrs = String::from_utf8_lossy(&raw[..pos]);
                    content_len = hdrs.lines().find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        k.trim()
                            .eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())
                            .flatten()
                    });
                }
                if let Some(he) = header_end
                    && raw.len().saturating_sub(he) >= content_len.unwrap_or(0)
                {
                    break;
                }
            }
            if let Some(he) = header_end {
                *captured_clone.lock().unwrap() =
                    String::from_utf8_lossy(&raw[he..]).to_string();
            }
            let _ = sock
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}",
                )
                .await;
        }
    });

    let invite = rt
        .ctx
        .family_link
        .create_invite(LinkScope::SameHome, None, None)
        .unwrap();
    let peer_return_val = format!("peer-return-fixture-{}", 1);
    rt.ctx
        .family_link
        .accept_invite(AcceptInviteRequest {
            code: invite.code,
            peer_unit_id: "unit-living-room".into(),
            peer_name: "Living Room".into(),
            peer_url: Some(format!("http://{peer_addr}")),
            return_token: Some(peer_return_val),
            scope: Some(LinkScope::SameHome),
        })
        .unwrap();

    let xfer = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "youtube.control",
            json!({ "action": "transfer", "target_room": "Living Room" }),
        )
        .await;
    assert!(xfer.ok, "{:?}", xfer.output);
    assert_eq!(xfer.output["status"], "transferred");
    assert_eq!(rt.ctx.youtube.playback_state().status, YouTubeStatus::Idle);

    let _ = peer_server.await;
    let payload: MusicTransferPayload =
        serde_json::from_str(&captured_body.lock().unwrap()).expect("valid transfer payload");
    assert_eq!(payload.media_kind.as_deref(), Some("youtube"));
    assert_eq!(payload.video_id.as_deref(), Some("qkDuckSng01"));
    assert_eq!(payload.position_ms, 77_000);
    assert!(payload.audio_only);
    assert!(
        !payload.query.trim().is_empty(),
        "backward-compatible query field must be populated"
    );
}


#[tokio::test]
async fn youtube_control_traces_preserve_sanitized_action_and_error_category() {
    let dir = tempdir().unwrap();
    let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();

    // 1. Failing control with no active video records allowlisted action and `no_active_video`, never raw payload.
    let fail_res = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "youtube.control",
            json!({ "action": "pause" }),
        )
        .await;
    assert!(!fail_res.ok);
    let fail_entry = rt.voice_tool_trace(&fail_res, 120);
    assert_eq!(fail_entry.tool, "youtube.control");
    assert_eq!(fail_entry.action_summary.as_deref(), Some("pause"));
    assert_eq!(fail_entry.status.as_deref(), Some("no_active_video"));
    assert!(!fail_entry.ok);

    // 1b. Unlisted/free-text action is never leaked into `action_summary`.
    let unknown_res = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "youtube.control",
            json!({ "action": "some private phrase" }),
        )
        .await;
    assert!(!unknown_res.ok);
    let unknown_entry = rt.voice_tool_trace(&unknown_res, 130);
    assert_eq!(unknown_entry.action_summary, None);
    assert_eq!(unknown_entry.status.as_deref(), Some("invalid_action"));

    // 2. Missing action records `missing_action`.
    let missing_res = rt
        .invoke(CallerPrincipal::FamilyVoice, "youtube.control", json!({}))
        .await;
    assert!(!missing_res.ok);
    let missing_entry = rt.voice_tool_trace(&missing_res, 140);
    assert_eq!(missing_entry.status.as_deref(), Some("missing_action"));

    // 3. Successful control records whitelisted `action_summary` and `status = "ok"`.
    let ok_res = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "youtube.control",
            json!({ "action": "autoplay_off" }),
        )
        .await;
    assert!(ok_res.ok, "{}", ok_res.output);
    let ok_entry = rt.voice_tool_trace(&ok_res, 160);
    assert_eq!(ok_entry.tool, "youtube.control");
    assert_eq!(ok_entry.action_summary.as_deref(), Some("autoplay_off"));
    assert_eq!(ok_entry.status.as_deref(), Some("ok"));
    assert_eq!(ok_entry.error_code, None);
    assert!(ok_entry.ok);
}

#[tokio::test]
async fn youtube_audio_only_voice_and_play_route_away_from_youtube_screen() {
    let dir = tempdir().unwrap();
    let mut cfg = QuackRuntimeConfig::new(dir.path());
    cfg.allow_media_fixtures = true;
    let rt = QuackRuntime::new(cfg).unwrap();

    // Working neighbor: video playback opens the YouTube stage.
    let play_video = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "youtube.play",
            json!({ "query": "pasta" }),
        )
        .await;
    assert!(play_video.ok, "{:?}", play_video.output);
    assert_eq!(rt.ctx.settings.get().active_app, "youtube");
    assert!(!rt.ctx.youtube.playback_state().audio_only);

    // Kitchen field bug: asking for audio-only via voice while watching video must leave the
    // YouTube stage immediately for the Calm Clock instead of stranding on Listen-Only for 45 s.
    let a_on = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "youtube.control",
            json!({ "action": "audio_only" }),
        )
        .await;
    assert!(a_on.ok, "{:?}", a_on.output);
    assert_eq!(a_on.output["audio_only"], true);
    assert_eq!(
        rt.ctx.settings.get().active_app,
        "clock",
        "voice audio_only from YouTube video must immediately return to clock"
    );

    // Calling audio_only on an unrelated app must not hijack that app.
    rt.ctx.settings.set_active_app("weather").unwrap();
    let a_still_on = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "youtube.control",
            json!({ "action": "audio_only", "query": "on" }),
        )
        .await;
    assert!(a_still_on.ok, "{:?}", a_still_on.output);
    assert_eq!(rt.ctx.settings.get().active_app, "weather");

    // Restoring video by voice from Clock immediately brings YouTube back on screen.
    rt.ctx.settings.set_active_app("clock").unwrap();
    let a_off = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "youtube.control",
            json!({ "action": "audio_only", "query": "video" }),
        )
        .await;
    assert!(a_off.ok, "{:?}", a_off.output);
    assert_eq!(a_off.output["audio_only"], false);
    assert_eq!(
        rt.ctx.settings.get().active_app,
        "youtube",
        "restoring video via voice must reopen YouTube immediately"
    );

    // Direct audio-only youtube.play must route to clock instead of Listen-Only.
    let play_audio_only = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "youtube.play",
            json!({ "query": "lofi", "audio_only": true }),
        )
        .await;
    assert!(play_audio_only.ok, "{:?}", play_audio_only.output);
    assert!(rt.ctx.youtube.playback_state().audio_only);
    assert_eq!(
        rt.ctx.settings.get().active_app,
        "clock",
        "youtube.play(audio_only=true) must route to clock"
    );

    // Continuing an audio-only history entry routes to clock; continuing a video entry routes to youtube.
    let _ = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "youtube.control",
            json!({ "action": "stop" }),
        )
        .await;
    rt.ctx.settings.set_active_app("youtube").unwrap();
    rt.ctx.youtube_history.record_position(crate::YouTubeHistoryEntry {
        video_id: "qkDuckSng01".into(),
        title: "Five Little Ducks — Kids Sing-Along".into(),
        channel: "Little Pond Music".into(),
        channel_id: Some("UCQuackFixture0000000002".into()),
        position_secs: 42,
        duration_secs: 185,
        audio_only: true,
        updated_at_epoch: 1_760_000_200,
    });
    let cont_audio = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "youtube.control",
            json!({ "action": "continue" }),
        )
        .await;
    assert!(cont_audio.ok, "{:?}", cont_audio.output);
    assert_eq!(rt.ctx.settings.get().active_app, "clock");

    rt.ctx.youtube_history.record_position(crate::YouTubeHistoryEntry {
        video_id: "qkDuckSng01".into(),
        title: "Five Little Ducks — Kids Sing-Along".into(),
        channel: "Little Pond Music".into(),
        channel_id: Some("UCQuackFixture0000000002".into()),
        position_secs: 55,
        duration_secs: 185,
        audio_only: false,
        updated_at_epoch: 1_760_000_300,
    });
    let cont_video = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "youtube.control",
            json!({ "action": "continue" }),
        )
        .await;
    assert!(cont_video.ok, "{:?}", cont_video.output);
    assert_eq!(rt.ctx.settings.get().active_app, "youtube");
}

