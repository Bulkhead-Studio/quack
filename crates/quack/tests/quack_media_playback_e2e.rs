// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Layer-1 `0 dB` Media Playback & AirPlay E2E Verification Suite (`#4` / Track 5).
//!
//! Exercises deterministic, loopback-only E2E routing across all 5 external media services and
//! the real `QuackRuntime` + `MixBus` + `AudioTap` + `qa.lease` (`audible: false`) stack:
//! 1. **YouTube Innertube** (`POST /youtubei/v1/search`, `GET /oembed`) via both
//!    `music.play` (`youtube_music` / `ytm`) and `youtube.play` (query + direct `video_id`).
//! 2. **iTunes Search API / Apple Music** (`GET /search`) verifying honest `airplay_handoff`
//!    without a plugin and real playback dispatch when `plugin_url` is configured.
//! 3. **Spotify Web API** (`GET /search`, `PUT /me/player/play`) verifying `AuthRequired` when
//!    unlinked and authenticated playback when a household `MusicAccount` bearer token is linked.
//! 4. **Quack Music HTTP Plugin** (`GET /v1/music/search`, `POST /v1/music/play`, `/v1/music/control`)
//!    verifying search, play, pause, resume (`play`), next, and stop against a stateful mock server.
//! 5. **LRCLIB Synced Lyrics** (`GET /api/get`, `GET /api/search`) verifying strict timestamped
//!    LRC matching (`active_lyric_window`) and clean `None` state on plain-only / missing tracks.
//! 6. **Real `Appliance` + `MixBus` + `AudioTap` + `airplay::Music`** verifying `0 dB` silence on
//!    hardware output (`hw_nonzero_samples == 0`), non-zero rendered PCM frames inside the MixBus
//!    tap, and AirPlay `parse_video_state` / `qa.mirror` HLS vs raw screen-mirror distinction.

#![cfg(feature = "qa")]

#[path = "support/appliance_harness.rs"]
mod appliance_harness;

use std::collections::BTreeMap;
use std::f32::consts::TAU;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use audio::TapStats;
use quack::airplay::{self, AIRPLAY_PCM, Event as AirplayEvent, MusicEvent, parse_video_state};
use quack_agent::lyrics::{
    LyricsQuery, active_lyric_window, fetch_strict_synced_lyrics_for, fetch_synced_lyrics_for,
};
use quack_agent::music::{
    AuthMethod, MusicAccount, MusicConfig, MusicProviderKind, MusicSourceConfig,
};
use quack_agent::policy::CallerPrincipal;
use quack_agent::tools::{QuackRuntime, QuackRuntimeConfig};
use quack_agent::youtube::{
    HttpYouTubeInnertubeProvider, YouTubeService, YouTubeViewerBackend,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

#[derive(Debug, Clone)]
struct RecordedHttpRequest {
    method: String,
    path: String,
    query: String,
    headers: BTreeMap<String, String>,
    body: String,
}

#[derive(Debug, Clone)]
struct MockHttpResponse {
    status: u16,
    content_type: &'static str,
    body: String,
}

impl MockHttpResponse {
    fn json(status: u16, payload: &Value) -> Self {
        Self {
            status,
            content_type: "application/json",
            body: payload.to_string(),
        }
    }

    fn no_content() -> Self {
        Self {
            status: 204,
            content_type: "application/json",
            body: String::new(),
        }
    }
}

struct MockHttpServer {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<RecordedHttpRequest>>>,
    task: JoinHandle<()>,
}

impl MockHttpServer {
    async fn start<F>(handler: F) -> Self
    where
        F: Fn(&RecordedHttpRequest) -> MockHttpResponse + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback mock server");
        let addr = listener.local_addr().expect("mock server local addr");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&requests);
        let handler = Arc::new(handler);

        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _peer)) = listener.accept().await else {
                    break;
                };
                let recorded = Arc::clone(&recorded);
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    handle_mock_connection(stream, recorded, handler).await;
                });
            }
        });

        Self {
            addr,
            requests,
            task,
        }
    }

    fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.addr.port())
    }

    fn requests(&self) -> Vec<RecordedHttpRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for MockHttpServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn handle_mock_connection<F>(
    mut stream: TcpStream,
    recorded: Arc<Mutex<Vec<RecordedHttpRequest>>>,
    handler: Arc<F>,
) where
    F: Fn(&RecordedHttpRequest) -> MockHttpResponse + Send + Sync + 'static,
{
    const MAX_REQ_BYTES: usize = 256 * 1024;
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 2048];

    let header_end = loop {
        match stream.read(&mut chunk).await {
            Ok(0) => return,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = find_double_crlf(&buf) {
                    break pos;
                }
                if buf.len() >= MAX_REQ_BYTES {
                    return;
                }
            }
            Err(_) => return,
        }
    };

    let header_text = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = header_text.split("\r\n");
    let Some(request_line) = lines.next() else {
        return;
    };
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_ascii_uppercase();
    let target = parts.next().unwrap_or("/");
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (target.to_string(), String::new()),
    };

    let mut headers = BTreeMap::new();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let key = name.trim().to_ascii_lowercase();
            let val = value.trim().to_string();
            if key == "content-length" {
                content_length = val.parse::<usize>().unwrap_or(0).min(MAX_REQ_BYTES);
            }
            headers.insert(key, val);
        }
    }

    let body_start = header_end + 4;
    while buf.len().saturating_sub(body_start) < content_length {
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.len() >= MAX_REQ_BYTES {
                    break;
                }
            }
        }
    }
    let body_end = (body_start + content_length).min(buf.len());
    let body = String::from_utf8_lossy(&buf[body_start..body_end]).into_owned();

    let req = RecordedHttpRequest {
        method,
        path,
        query,
        headers,
        body,
    };
    recorded.lock().unwrap().push(req.clone());

    let resp = handler(&req);
    let reason = match resp.status {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        _ => "OK",
    };
    let head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        resp.status,
        reason,
        resp.content_type,
        resp.body.len()
    );
    let _ = stream.write_all(head.as_bytes()).await;
    if !resp.body.is_empty() {
        let _ = stream.write_all(resp.body.as_bytes()).await;
    }
    let _ = stream.flush().await;
}

fn find_double_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn query_param(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if percent_decode(k) == key {
            return Some(percent_decode(v));
        }
    }
    None
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn base_source(id: &str, kind: MusicProviderKind, name: &str, priority: u8) -> MusicSourceConfig {
    MusicSourceConfig {
        id: id.into(),
        kind,
        name: name.into(),
        enabled: true,
        priority,
        ..Default::default()
    }
}

#[tokio::test]
async fn media_playback_e2e_innertube_youtube_music_and_youtube() {
    let innertube = MockHttpServer::start(|req| match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/youtubei/v1/search") => {
            let body: Value = serde_json::from_str(&req.body).unwrap_or(Value::Null);
            assert_eq!(body["context"]["client"]["clientName"], "WEB");
            assert!(
                body["query"].as_str().is_some_and(|q| !q.trim().is_empty()),
                "expected non-empty Innertube query: {body}"
            );
            MockHttpResponse::json(
                200,
                &json!({
                    "contents": {
                        "twoColumnSearchResultsRenderer": {
                            "primaryContents": {
                                "sectionListRenderer": {
                                    "contents": [
                                        {
                                            "itemSectionRenderer": {
                                                "contents": [
                                                    {
                                                        "videoRenderer": {
                                                            "videoId": "liveStrm001",
                                                            "title": { "runs": [{ "text": "24/7 Counter Radio" }] },
                                                            "ownerText": { "runs": [{ "text": "Live Bot" }] },
                                                            "thumbnailOverlays": [
                                                                {
                                                                    "thumbnailOverlayTimeStatusRenderer": {
                                                                        "style": "LIVE",
                                                                        "text": { "runs": [{ "text": "LIVE" }] }
                                                                    }
                                                                }
                                                            ]
                                                        }
                                                    },
                                                    {
                                                        "videoRenderer": {
                                                            "videoId": "qUaCk012345",
                                                            "title": { "runs": [{ "text": "Midnight Counter Jazz" }] },
                                                            "ownerText": { "runs": [{ "text": "Quack Quartet" }] },
                                                            "lengthText": { "simpleText": "3:42" },
                                                            "thumbnail": {
                                                                "thumbnails": [
                                                                    {
                                                                        "url": "https://i.ytimg.com/vi/qUaCk012345/hqdefault.jpg",
                                                                        "width": 480,
                                                                        "height": 360
                                                                    }
                                                                ]
                                                            },
                                                            "viewCountText": { "simpleText": "12,345 views" }
                                                        }
                                                    }
                                                ]
                                            }
                                        }
                                    ]
                                }
                            }
                        }
                    }
                }),
            )
        }
        ("GET", "/oembed") => MockHttpResponse::json(
            200,
            &json!({
                "title": "Quack Counter Assembly",
                "author_name": "Quack Workshop",
                "thumbnail_url": "https://i.ytimg.com/vi/qUaCkV1d678/hqdefault.jpg"
            }),
        ),
        other => MockHttpResponse::json(404, &json!({ "unexpected": format!("{other:?}") })),
    })
    .await;

    let tmp = TempDir::new().unwrap();
    let yt_provider = Arc::new(
        HttpYouTubeInnertubeProvider::new(innertube.base_url(), Some(Duration::from_secs(5)))
            .expect("build loopback Innertube provider"),
    );
    let yt_service =
        Arc::new(YouTubeService::with_backend(yt_provider, YouTubeViewerBackend::WpeTv, None).unwrap());

    let mut cfg = QuackRuntimeConfig::new(tmp.path());
    cfg.allow_media_fixtures = false;
    cfg.youtube_service = Some(yt_service);
    cfg.music_config = MusicConfig {
        default_provider: Some("youtube_music".into()),
        default_account: None,
        idle_revert_minutes: 0,
        innertube_enabled: false,
        allow_fixture_fallback: false,
        sources: vec![MusicSourceConfig {
            innertube_base_url: Some(innertube.base_url()),
            ..base_source("youtube_music", MusicProviderKind::YouTubeMusic, "YouTube Music", 10)
        }],
    };

    let rt = QuackRuntime::new(cfg).expect("build QuackRuntime");
    assert!(rt.music_configured());
    assert!(rt.youtube_configured());

    struct E2eYtmAudioResolver {
        base_url: String,
    }
    #[async_trait::async_trait]
    impl quack_agent::music::YouTubeAudioStreamResolver for E2eYtmAudioResolver {
        async fn resolve_audio_stream(
            &self,
            video_id: &str,
        ) -> Result<quack_agent::music::ResolvedAudioStream, String> {
            Ok(quack_agent::music::ResolvedAudioStream {
                audio_url: format!("{}/stream/{video_id}.ogg", self.base_url),
                mime: Some("audio/ogg".into()),
                duration_secs: Some(210),
                user_agent: None,
                loudness_gain_milli: 1000,
            })
        }
    }
    rt.ctx.music.attach_youtube_audio_resolver(Arc::new(E2eYtmAudioResolver {
        base_url: innertube.base_url(),
    }));

    // 1a. Alias resolution ("yt music" / "ytm") resolves deterministically.
    let (resolved_provider, _) = rt.ctx.music.resolve_target(Some("yt music"), None).unwrap();
    assert_eq!(resolved_provider.id(), "youtube_music");
    assert_eq!(resolved_provider.kind(), MusicProviderKind::YouTubeMusic);

    // 1b. music.play with provider="youtube_music" hits Innertube and dispatches audio-only native stream (never WPE TV).
    let ytm_play = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "music.play",
            json!({
                "query": "Midnight Counter Jazz",
                "provider": "youtube_music",
            }),
        )
        .await;
    assert!(ytm_play.ok, "music.play failed: {:?}", ytm_play.output);
    assert_eq!(ytm_play.output["track"]["track_id"], "qUaCk012345");
    assert_eq!(ytm_play.output["track"]["title"], "Midnight Counter Jazz");
    assert_eq!(ytm_play.output["track"]["artist"], "Quack Quartet");
    assert_eq!(ytm_play.output["track"]["provider_id"], "youtube_music");
    assert_eq!(ytm_play.output["dispatch"]["started"], true);
    assert_eq!(ytm_play.output["dispatch"]["mode"], "native_audio");
    assert_eq!(
        ytm_play.output["dispatch"]["handoff_url"],
        format!("{}/stream/qUaCk012345.ogg", innertube.base_url())
    );
    assert_eq!(ytm_play.output["now_playing"]["playing"], true);

    // 1c. music.play via short alias "ytm" also resolves cleanly.
    let ytm_alias = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "music.play",
            json!({
                "query": "Midnight Counter Jazz",
                "provider": "ytm",
            }),
        )
        .await;
    assert!(ytm_alias.ok, "ytm alias failed: {:?}", ytm_alias.output);
    assert_eq!(ytm_alias.output["track"]["track_id"], "qUaCk012345");

    // 1d. youtube.play by query calls Innertube /youtubei/v1/search and launches viewer URL.
    let yt_query = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "youtube.play",
            json!({ "query": "Midnight Counter Jazz" }),
        )
        .await;
    assert!(yt_query.ok, "youtube.play(query) failed: {:?}", yt_query.output);
    assert_eq!(yt_query.output["status"], "playing");
    assert_eq!(yt_query.output["playback"]["video_id"], "qUaCk012345");
    assert_eq!(
        yt_query.output["playback"]["viewer_url"],
        "https://www.youtube.com/tv?v=qUaCk012345"
    );

    // 1e. youtube.play by explicit video_id calls GET /oembed.
    let yt_id = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "youtube.play",
            json!({ "video_id": "qUaCkV1d678" }),
        )
        .await;
    assert!(yt_id.ok, "youtube.play(video_id) failed: {:?}", yt_id.output);
    assert_eq!(yt_id.output["playback"]["video_id"], "qUaCkV1d678");
    assert_eq!(yt_id.output["playback"]["title"], "Quack Counter Assembly");
    assert_eq!(yt_id.output["playback"]["channel"], "Quack Workshop");
    assert_eq!(
        yt_id.output["playback"]["viewer_url"],
        "https://www.youtube.com/tv?v=qUaCkV1d678"
    );

    let reqs = innertube.requests();
    let search_calls = reqs.iter().filter(|r| r.path == "/youtubei/v1/search").count();
    let oembed_calls = reqs.iter().filter(|r| r.path == "/oembed").count();
    // 1b calls /search (youtube_music), 1c ("ytm" alias) hits TrackMemoryCache (0 HTTP calls),
    // and 1d calls /search (youtube video): 2 Innertube /search calls total.
    assert!(search_calls >= 2, "expected Innertube /search calls, got {search_calls}");
    assert!(oembed_calls >= 1, "expected at least 1 /oembed call, got {oembed_calls}");
    assert!(
        reqs.iter().any(|r| {
            r.path == "/oembed"
                && query_param(&r.query, "url")
                    .as_deref()
                    .is_some_and(|u| u.contains("qUaCkV1d678"))
        }),
        "expected /oembed lookup for direct video_id qUaCkV1d678"
    );
}

#[tokio::test]
async fn media_playback_e2e_itunes_apple_music_handoff_and_plugin() {
    let itunes = MockHttpServer::start(|req| {
        assert_eq!(req.method, "GET");
        assert_eq!(req.path, "/search");
        assert_eq!(query_param(&req.query, "media").as_deref(), Some("music"));
        MockHttpResponse::json(
            200,
            &json!({
                "resultCount": 1,
                "results": [
                    {
                        "trackId": 42001,
                        "trackName": "Apple Orchard Waltz",
                        "artistName": "Quack Ensemble",
                        "collectionName": "Countertop Classics",
                        "trackTimeMillis": 205000,
                        "trackViewUrl": "https://music.apple.com/album/42001",
                        "artworkUrl100": "https://is1-ssl.mzstatic.com/image/thumb/100x100bb.jpg"
                    }
                ]
            }),
        )
    })
    .await;

    let plugin = MockHttpServer::start(|req| match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/v1/music/play") => {
            let body: Value = serde_json::from_str(&req.body).unwrap_or(Value::Null);
            assert_eq!(body["provider"], "apple_music");
            assert_eq!(body["title"], "Apple Orchard Waltz");
            MockHttpResponse::json(200, &json!({ "started": true, "message": "apple plugin ok" }))
        }
        _ => MockHttpResponse::json(404, &json!({ "error": "not found" })),
    })
    .await;

    // 2a. No plugin configured -> search returns iTunes catalog, play honestly returns airplay_handoff.
    let tmp_handoff = TempDir::new().unwrap();
    let mut cfg_handoff = QuackRuntimeConfig::new(tmp_handoff.path());
    cfg_handoff.allow_media_fixtures = false;
    cfg_handoff.music_config = MusicConfig {
        default_provider: Some("apple_music".into()),
        default_account: None,
        idle_revert_minutes: 0,
        innertube_enabled: false,
        allow_fixture_fallback: false,
        sources: vec![MusicSourceConfig {
            itunes_search_url: Some(format!("{}/search", itunes.base_url())),
            ..base_source("apple_music", MusicProviderKind::AppleMusic, "Apple Music", 10)
        }],
    };
    let rt_handoff = QuackRuntime::new(cfg_handoff).unwrap();

    let search = rt_handoff
        .invoke(
            CallerPrincipal::FamilyVoice,
            "music.search",
            json!({ "query": "Apple Orchard", "provider": "apple_music" }),
        )
        .await;
    assert!(search.ok, "apple search failed: {:?}", search.output);
    assert_eq!(search.output["tracks"][0]["title"], "Apple Orchard Waltz");
    assert_eq!(search.output["tracks"][0]["artist"], "Quack Ensemble");

    let play_handoff = rt_handoff
        .invoke(
            CallerPrincipal::FamilyVoice,
            "music.play",
            json!({ "query": "Apple Orchard", "provider": "apple music" }),
        )
        .await;
    assert!(play_handoff.ok, "apple play handoff failed: {:?}", play_handoff.output);
    assert_eq!(play_handoff.output["dispatch"]["started"], false);
    assert_eq!(play_handoff.output["dispatch"]["mode"], "airplay_handoff");
    assert_eq!(play_handoff.output["now_playing"]["playing"], false);
    assert_eq!(play_handoff.output["now_playing"]["paused"], false);

    // 2b. Plugin configured -> dispatches POST /v1/music/play and starts playback.
    let tmp_plugin = TempDir::new().unwrap();
    let mut cfg_plugin = QuackRuntimeConfig::new(tmp_plugin.path());
    cfg_plugin.allow_media_fixtures = false;
    cfg_plugin.music_config = MusicConfig {
        default_provider: Some("apple_music".into()),
        default_account: None,
        idle_revert_minutes: 0,
        innertube_enabled: false,
        allow_fixture_fallback: false,
        sources: vec![MusicSourceConfig {
            plugin_url: Some(plugin.base_url()),
            itunes_search_url: Some(format!("{}/search", itunes.base_url())),
            ..base_source("apple_music", MusicProviderKind::AppleMusic, "Apple Music", 10)
        }],
    };
    let rt_plugin = QuackRuntime::new(cfg_plugin).unwrap();
    let play_plugin = rt_plugin
        .invoke(
            CallerPrincipal::FamilyVoice,
            "music.play",
            json!({ "query": "Apple Orchard", "provider": "apple_music" }),
        )
        .await;
    assert!(play_plugin.ok, "apple plugin play failed: {:?}", play_plugin.output);
    assert_eq!(play_plugin.output["dispatch"]["started"], true);
    assert_eq!(play_plugin.output["dispatch"]["mode"], "apple_music_plugin");
    assert_eq!(play_plugin.output["now_playing"]["playing"], true);
    assert_eq!(plugin.requests().len(), 1);
}

#[tokio::test]
async fn media_playback_e2e_spotify_unlinked_vs_linked_web_api() {
    const TEST_TOKEN: &str = "spotify-mock";
    let spotify = MockHttpServer::start(|req| {
        let bearer = req
            .headers
            .get("authorization")
            .and_then(|v| v.strip_prefix("Bearer "));
        if bearer != Some(TEST_TOKEN) {
            return MockHttpResponse::json(401, &json!({ "error": { "status": 401, "message": "unauthorized" } }));
        }
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/search") => {
                assert_eq!(query_param(&req.query, "type").as_deref(), Some("track"));
                MockHttpResponse::json(
                    200,
                    &json!({
                        "tracks": {
                            "items": [
                                {
                                    "id": "spTrack001",
                                    "name": "Morning Espresso",
                                    "uri": "spotify:track:spTrack001",
                                    "duration_ms": 195000,
                                    "explicit": false,
                                    "artists": [{ "name": "Quack Roast" }],
                                    "album": {
                                        "name": "Counter Brew",
                                        "images": [{ "url": "https://i.scdn.co/image/spTrack001" }]
                                    },
                                    "external_urls": { "spotify": "https://open.spotify.com/track/spTrack001" }
                                }
                            ]
                        }
                    }),
                )
            }
            ("GET", "/me/player/devices") => MockHttpResponse::json(
                200,
                &json!({
                    "devices": [
                        {
                            "id": "dev-quack-e2e",
                            "name": "Quack Display",
                            "type": "Speaker",
                            "is_active": false
                        }
                    ]
                }),
            ),
            ("PUT", "/me/player/play") => {
                let body: Value = serde_json::from_str(&req.body).unwrap_or(Value::Null);
                assert_eq!(body["uris"][0], "spotify:track:spTrack001");
                MockHttpResponse::no_content()
            }
            _ => MockHttpResponse::json(404, &json!({ "error": "unexpected spotify endpoint" })),
        }
    })
    .await;

    let tmp = TempDir::new().unwrap();
    let mut cfg = QuackRuntimeConfig::new(tmp.path());
    cfg.allow_media_fixtures = false;
    cfg.music_config = MusicConfig {
        default_provider: Some("spotify".into()),
        default_account: None,
        idle_revert_minutes: 0,
        innertube_enabled: false,
        allow_fixture_fallback: false,
        sources: vec![MusicSourceConfig {
            api_base_url: Some(spotify.base_url()),
            ..base_source("spotify", MusicProviderKind::Spotify, "Spotify", 10)
        }],
    };
    let rt = QuackRuntime::new(cfg).unwrap();

    // 3a. Unlinked Spotify returns strict AuthRequired error with zero API calls.
    let direct_unlinked = rt
        .ctx
        .music
        .play("Morning Espresso", Some("spotify"), None)
        .await
        .unwrap_err();
    assert!(
        matches!(direct_unlinked, quack_agent::music::MusicError::AuthRequired(_)),
        "expected MusicError::AuthRequired, got: {direct_unlinked:?}"
    );
    let unlinked = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "music.play",
            json!({ "query": "Morning Espresso", "provider": "spotify" }),
        )
        .await;
    assert!(!unlinked.ok, "unlinked spotify must fail with AuthRequired");
    let err_msg = unlinked.output.to_string().to_ascii_lowercase();
    assert!(
        err_msg.contains("auth") || err_msg.contains("link") || err_msg.contains("account"),
        "expected AuthRequired guidance, got: {err_msg}"
    );
    assert!(
        spotify.requests().is_empty(),
        "unlinked spotify must not call mock Web API"
    );

    // 3b. Link household Spotify account with bearer token -> search & PUT /me/player/play succeed.
    rt.ctx
        .music
        .accounts()
        .upsert_and_activate(MusicAccount {
            account_id: "acct-spotify-1".into(),
            provider_id: "spotify".into(),
            provider_kind: MusicProviderKind::Spotify,
            display_name: "Kitchen Account".into(),
            handle: Some("kitchen".into()),
            auth_method: AuthMethod::PkceBounceQr,
            active: true,
            linked_at_epoch: 1_700_000_000,
            access_token: Some(TEST_TOKEN.into()),
            refresh_token: None,
            expires_at_epoch: None,
        })
        .expect("link spotify test account");

    let linked = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "music.play",
            json!({ "query": "Morning Espresso", "provider": "spotify" }),
        )
        .await;
    assert!(linked.ok, "linked spotify play failed: {:?}", linked.output);
    assert_eq!(linked.output["track"]["track_id"], "spTrack001");
    assert_eq!(linked.output["track"]["title"], "Morning Espresso");
    assert_eq!(linked.output["dispatch"]["started"], true);
    assert_eq!(linked.output["dispatch"]["mode"], "spotify_connect_api");
    assert_eq!(linked.output["now_playing"]["playing"], true);

    let reqs = spotify.requests();
    assert_eq!(reqs.len(), 3);
    assert_eq!((reqs[0].method.as_str(), reqs[0].path.as_str()), ("GET", "/search"));
    assert_eq!(
        (reqs[1].method.as_str(), reqs[1].path.as_str()),
        ("GET", "/me/player/devices")
    );
    assert_eq!(
        (reqs[2].method.as_str(), reqs[2].path.as_str()),
        ("PUT", "/me/player/play")
    );
    assert_eq!(query_param(&reqs[2].query, "device_id").as_deref(), Some("dev-quack-e2e"));
}

#[tokio::test]
async fn media_playback_e2e_http_plugin_search_play_and_controls() {
    let control_log = Arc::new(Mutex::new(Vec::<String>::new()));
    let control_log_srv = Arc::clone(&control_log);

    let plugin = MockHttpServer::start(move |req| match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/v1/music/search") => {
            assert!(
                query_param(&req.query, "q").is_some_and(|q| !q.trim().is_empty()),
                "expected query parameter q in plugin search: {}",
                req.query
            );
            MockHttpResponse::json(
                200,
                &json!({
                    "tracks": [
                        {
                            "track_id": "plg-001",
                            "title": "Plugin Counter Waltz",
                            "artist": "Quack Quartet",
                            "album": "Local Stream",
                            "play_uri": "quack://track/plg-001",
                            "duration_secs": 180
                        }
                    ]
                }),
            )
        }
        ("POST", "/v1/music/play") => {
            let body: Value = serde_json::from_str(&req.body).unwrap_or(Value::Null);
            assert_eq!(body["track_id"], "plg-001");
            assert_eq!(body["play_uri"], "quack://track/plg-001");
            MockHttpResponse::json(200, &json!({ "started": true, "message": "plugin playing" }))
        }
        ("POST", "/v1/music/control") => {
            let body: Value = serde_json::from_str(&req.body).unwrap_or(Value::Null);
            let action = body["action"].as_str().unwrap_or("").to_string();
            control_log_srv.lock().unwrap().push(action.clone());
            MockHttpResponse::json(
                200,
                &json!({ "ok": true, "message": format!("applied {action}") }),
            )
        }
        _ => MockHttpResponse::json(404, &json!({ "error": "unexpected plugin path" })),
    })
    .await;

    let tmp = TempDir::new().unwrap();
    let mut cfg = QuackRuntimeConfig::new(tmp.path());
    cfg.allow_media_fixtures = false;
    cfg.music_config = MusicConfig {
        default_provider: Some("http_plugin".into()),
        default_account: None,
        idle_revert_minutes: 0,
        innertube_enabled: false,
        allow_fixture_fallback: false,
        sources: vec![MusicSourceConfig {
            plugin_url: Some(plugin.base_url()),
            ..base_source("http_plugin", MusicProviderKind::HttpPlugin, "Local Bridge", 10)
        }],
    };
    let rt = QuackRuntime::new(cfg).unwrap();

    let searched = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "music.search",
            json!({ "query": "Plugin Counter Waltz", "provider": "http_plugin" }),
        )
        .await;
    assert!(searched.ok, "plugin search failed: {:?}", searched.output);
    assert_eq!(searched.output["tracks"][0]["track_id"], "plg-001");

    let played = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "music.play",
            json!({ "query": "Plugin Counter Waltz", "provider": "http_plugin" }),
        )
        .await;
    assert!(played.ok, "plugin play failed: {:?}", played.output);
    assert_eq!(played.output["dispatch"]["started"], true);
    assert_eq!(played.output["dispatch"]["mode"], "http_plugin");
    assert_eq!(played.output["now_playing"]["playing"], true);

    for (action, expected_playing, expected_paused) in [
        ("pause", false, true),
        ("resume", true, false),
        ("next", true, false),
        ("stop", false, false),
    ] {
        let res = rt
            .invoke(
                CallerPrincipal::FamilyVoice,
                "music.control",
                json!({ "action": action, "provider": "http_plugin" }),
            )
            .await;
        assert!(res.ok, "music.control({action}) failed: {:?}", res.output);
        assert_eq!(
            res.output["now_playing"]["playing"], expected_playing,
            "playing mismatch after {action}: {:?}",
            res.output
        );
        assert_eq!(
            res.output["now_playing"]["paused"], expected_paused,
            "paused mismatch after {action}: {:?}",
            res.output
        );
    }

    assert_eq!(
        *control_log.lock().unwrap(),
        vec!["pause", "play", "next", "stop"]
    );
}

#[tokio::test]
async fn media_playback_e2e_lrclib_strict_lrc_and_clean_empty_state() {
    let lrclib = MockHttpServer::start(|req| match req.path.as_str() {
        "/api/get" => match query_param(&req.query, "track_name").as_deref() {
            Some("Synced Song") => MockHttpResponse::json(
                200,
                &json!({
                    "id": 101,
                    "trackName": "Synced Song",
                    "artistName": "Quack Singers",
                    "albumName": "Vinyl Dawn",
                    "duration": 200.0,
                    "syncedLyrics": "[00:05.00] First line\n[00:12.50] Second line\n[00:25.00] Third line\n",
                    "plainLyrics": "First line\nSecond line\nThird line"
                }),
            ),
            Some("Plain Only Song") => MockHttpResponse::json(
                200,
                &json!({
                    "id": 102,
                    "trackName": "Plain Only Song",
                    "artistName": "Quack Singers",
                    "albumName": "Vinyl Dawn",
                    "duration": 180.0,
                    "syncedLyrics": null,
                    "plainLyrics": "Plain unsynced lyrics should be ignored by strict synced mode"
                }),
            ),
            _ => MockHttpResponse::json(404, &json!({ "message": "Track not found" })),
        },
        "/api/search" => match query_param(&req.query, "track_name").as_deref() {
            Some("Plain Only Song") => MockHttpResponse::json(
                200,
                &json!([
                    {
                        "id": 201,
                        "trackName": "Plain Only Song (Lo-Fi Remix)",
                        "artistName": "Different Artist",
                        "duration": 180.0,
                        "syncedLyrics": "[00:01.00] Wrong track mismatch",
                        "plainLyrics": "Wrong track"
                    }
                ]),
            ),
            _ => MockHttpResponse::json(200, &json!([])),
        },
        _ => MockHttpResponse::json(404, &json!({ "message": "not found" })),
    })
    .await;

    let base = lrclib.base_url();

    // 5a. Strict synced LRC matches current timestamp cleanly.
    let synced = fetch_strict_synced_lyrics_for(
        Some(&base),
        &LyricsQuery {
            artist: "Quack Singers",
            title: "Synced Song",
            album: Some("Vinyl Dawn"),
            duration_secs: Some(200),
        },
    )
    .await
    .expect("lrclib synced fetch")
    .expect("expected strict synced lyrics");
    assert!(synced.synced);
    assert_eq!(synced.lines.len(), 3);

    let before = active_lyric_window(&synced.lines, 2_000);
    assert_eq!(before.prev_line, None);
    assert_eq!(before.current_line, None);
    assert_eq!(before.next_line.as_deref(), Some("First line"));

    let mid = active_lyric_window(&synced.lines, 14_000);
    assert_eq!(mid.prev_line.as_deref(), Some("First line"));
    assert_eq!(mid.current_line.as_deref(), Some("Second line"));
    assert_eq!(mid.next_line.as_deref(), Some("Third line"));

    // 5b. Plain-only / mismatched / missing track produces clean empty state (Ok(None)).
    let plain_strict = fetch_strict_synced_lyrics_for(
        Some(&base),
        &LyricsQuery {
            artist: "Quack Singers",
            title: "Plain Only Song",
            album: None,
            duration_secs: Some(180),
        },
    )
    .await
    .expect("lrclib plain-only query must not error");
    assert!(
        plain_strict.is_none(),
        "strict LRC must reject plain-only and loose mismatch"
    );

    let missing = fetch_synced_lyrics_for(
        Some(&base),
        &LyricsQuery {
            artist: "Quack Singers",
            title: "Unknown Song",
            album: None,
            duration_secs: Some(150),
        },
    )
    .await
    .expect("lrclib 404 must return Ok(None)");
    assert!(missing.is_none());
}

#[test]
fn media_playback_e2e_zero_db_mixbus_audiotap_and_airplay_video_state() {
    // Sync #[test]: Appliance -> QuackApplianceController owns its own Tokio Runtime.
    let mut app = appliance_harness::Appliance::new(false);
    let mcp_addr = app.controller.start_mcp_http("127.0.0.1:0").unwrap();
    let mcp = |app: &mut appliance_harness::Appliance, name: &'static str, args: Value| -> Value {
        use std::io::{Read, Write};
        let response = std::thread::spawn(move || {
            let mut socket = std::net::TcpStream::connect(mcp_addr).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(4)))
                .unwrap();
            let body = json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": { "name": name, "arguments": args }
            })
            .to_string();
            write!(
                socket,
                "POST /mcp HTTP/1.1\r\nHost: {mcp_addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            let mut raw = String::new();
            socket.read_to_string(&mut raw).unwrap();
            serde_json::from_str::<Value>(raw.split_once("\r\n\r\n").unwrap().1).unwrap()
        });
        assert!(app.wait(Duration::from_secs(4), |_| response.is_finished()));
        let res = response.join().unwrap()["result"].clone();
        assert_eq!(res["isError"], false, "{name}: {res}");
        res["structuredContent"].clone()
    };

    let focus_res = app.controller.invoke_sync(
        CallerPrincipal::TouchUi,
        "focus.set",
        json!({ "mode": "off" }),
    );
    assert!(focus_res.ok, "focus.set failed: {:?}", focus_res.output);
    let vol_res = app.controller.invoke_sync(
        CallerPrincipal::TouchUi,
        "settings.patch",
        json!({ "volume": 60 }),
    );
    assert!(vol_res.ok, "settings.patch failed: {:?}", vol_res.output);
    assert!(app.controller.runtime().ctx.settings.get().volume >= 60);

    mcp(
        &mut app,
        "qa.lease",
        json!({ "action": "acquire", "audible": false, "ttl_secs": 120 }),
    );
    for _ in 0..3 {
        app.tick();
    }
    mcp(&mut app, "qa.audio_tap", json!({ "action": "clear" }));
    app.pcm.clear();

    let airplay_tmp = TempDir::new().unwrap();
    let (event_tx, event_rx) = mpsc::channel::<MusicEvent>();
    let (airplay_music, transport_key) = airplay::Music::new_headless_qa(
        "Quack Media E2E",
        airplay_tmp.path(),
        app.player.clone(),
        move |evt| {
            let _ = event_tx.send(evt);
        },
    )
    .expect("create headless QA airplay bridge");

    airplay_music.qa_push_line("@hc meta minm Midnight Espresso", &transport_key);
    airplay_music.qa_push_line("@hc meta asar Quack Ensemble", &transport_key);
    airplay_music.qa_push_line("@hc meta-end", &transport_key);

    // Pump 600 ms of 44.1 kHz stereo S16LE sine PCM into MixBus via airplay::Music and render
    // frames under audible=false QA lease.
    let chunk_frames = 882usize; // 20 ms @ 44.1 kHz stereo
    let mut phase = 0usize;
    for _ in 0..30 {
        let mut bytes = Vec::with_capacity(chunk_frames * AIRPLAY_PCM.channels as usize * 2);
        for _ in 0..chunk_frames {
            let sample_f = ((phase as f32) * TAU * 440.0 / (AIRPLAY_PCM.rate as f32)).sin();
            let sample = (sample_f * 14_000.0).round() as i16;
            bytes.extend_from_slice(&sample.to_le_bytes());
            bytes.extend_from_slice(&sample.to_le_bytes());
            phase += 1;
        }
        airplay_music.qa_push_pcm(&bytes);
        app.tick();
        app.tick();
    }
    for _ in 0..10 {
        app.tick();
    }

    // Pump mirror + video-state control lines and verify emitted MusicEvents.
    airplay_music.qa_push_line("@hc mirror start", &transport_key);
    airplay_music.qa_push_line(
        &format!("@hc video-state {transport_key} 1001 34.0 180.0 0.0 180.0 1"),
        &transport_key,
    );
    airplay_music.qa_push_line(
        &format!("@hc video-state {transport_key} 1001 34.0 180.0 0.0 0.0 1"),
        &transport_key,
    );
    airplay_music.qa_push_line(
        &format!("@hc video-state {transport_key} off"),
        &transport_key,
    );

    let mut active_now_seen = false;
    let mut seekable_seen = false;
    let mut nonseekable_seen = false;
    let mut off_seen = false;
    while let Ok(evt) = event_rx.try_recv() {
        match evt {
            MusicEvent::Now(now) if now.playing && now.is_audio_session() => {
                active_now_seen = true;
            }
            MusicEvent::MirrorTransport(Some(vt)) => {
                if vt.seekable && (vt.position - 34.0).abs() < 0.1 && (vt.duration - 180.0).abs() < 0.1 {
                    seekable_seen = true;
                } else if !vt.seekable {
                    nonseekable_seen = true;
                }
            }
            MusicEvent::MirrorTransport(None) => off_seen = true,
            _ => {}
        }
    }
    assert!(active_now_seen, "expected active MusicEvent::Now from AirPlay PCM");
    assert!(seekable_seen, "expected seekable HLS MirrorTransport event");
    assert!(nonseekable_seen, "expected non-seekable HLS MirrorTransport event");
    assert!(off_seen, "expected MirrorTransport(None) on video-state=off");

    // Assert MixBus rendered real audio frames internally inside AudioTap while hardware output is 0 dB silent.
    let tap_json = mcp(&mut app, "qa.audio_tap", json!({ "action": "status" }));
    let tap: TapStats = serde_json::from_value(tap_json.clone())
        .unwrap_or_else(|e| panic!("decode TapStats from {tap_json}: {e}"));
    assert!(tap.silent_gate_active, "qa.lease audible=false must engage silent gate");
    assert!(tap.tap_enabled, "qa.lease must enable AudioTap");
    assert!(
        tap.nonzero_frames > 0,
        "expected non-zero AirPlay audio in MixBus AudioTap, got {tap:?}"
    );
    assert!(
        tap.rms_dbfs > -60.0,
        "expected audible AirPlay MixBus signal in tap, got {tap:?}"
    );

    let hw_nonzero_samples = app.pcm.iter().filter(|&&s| s != 0).count();
    assert_eq!(
        hw_nonzero_samples, 0,
        "0 dB silence violation: hardware output had {hw_nonzero_samples} non-zero samples"
    );

    // Direct parser + qa.mirror checks distinguishing seekable HLS vs raw mirroring.
    let Some(AirplayEvent::MirrorTransport(Some(seekable_hls))) =
        parse_video_state("1001 34.0 180.0 0.0 180.0 1")
    else {
        panic!("expected seekable HLS VideoTransport");
    };
    assert!(seekable_hls.seekable);
    assert!((seekable_hls.position - 34.0).abs() < 0.01);
    assert!((seekable_hls.duration - 180.0).abs() < 0.01);

    let Some(AirplayEvent::MirrorTransport(Some(live_hls))) =
        parse_video_state("1001 34.0 180.0 0.0 0.0 1")
    else {
        panic!("expected non-seekable HLS VideoTransport");
    };
    assert!(!live_hls.seekable);

    assert_eq!(parse_video_state("off"), Some(AirplayEvent::MirrorTransport(None)));
    assert_eq!(parse_video_state("  off  "), Some(AirplayEvent::MirrorTransport(None)));

    let qa_seekable = mcp(
        &mut app,
        "qa.mirror",
        json!({ "action": "video-state", "state": "1001 34.0 180.0 0.0 180.0 1" }),
    );
    assert_eq!(qa_seekable["seekable"], true);

    let qa_raw = mcp(
        &mut app,
        "qa.mirror",
        json!({ "action": "video-state", "state": "off" }),
    );
    assert_eq!(qa_raw["seekable"], false);

    airplay_music.qa_close_stream();
    airplay_music.shutdown();
    mcp(&mut app, "qa.lease", json!({ "action": "release" }));
}
