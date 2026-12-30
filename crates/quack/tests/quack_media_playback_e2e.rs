// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Layer-1 `0 dB` Media Playback & AirPlay E2E Verification Suite (`#4` / Track 5 + Wave 6A).
//!
//! Exercises deterministic, loopback-only E2E routing across external media services, the real
//! `quack-video-player` libmpv audio worker, VoiceFacade/prompt budgets, multilingual lyrics,
//! Kids Mode security boundaries, and the real `QuackRuntime` + `MixBus` + `AudioTap` + `qa.lease`
//! (`audible: false`) stack:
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
//! 7. **Real `quack-video-player` libmpv audio worker** (`--audio-only --audio-fd 3`) over loopback
//!    HTTP Range WAV streams verifying `0 dB` AudioTap PCM, live `seek_ms`, `pause`/`resume`,
//!    clean EOF -> `MusicService` autoplay advance -> empty queue idle -> `IdleReturnStateMachine`.
//! 8. **YouTube InnerTube failover & `BOT_WALL` backoff** verifying `VISIONOS` -> `IOS_PRODUCER`,
//!    `invalidate_stream_cache` client deprioritization, and cooldown backoff suppression.
//! 9. **VoiceFacade & prompt budgets** verifying 4-language worst-case schema (`<= 21`, `<= 6,800 B`),
//!    prompt `< 7,200` chars with `active_youtube_chapters`, `music.seek(0)` -> `seek_hook`, and
//!    multilingual EN/HE/RU `youtube.find_moment`.
//! 10. **LRCLIB 4 Kitchen tracks + multilingual dirty titles + plain-only fallback** verifying 4/4
//!     synced matches and zero fake timestamps on `plainLyrics`-only tracks.
//! 11. **Kids Mode security boundaries & `PinnedAudioCache`** verifying fail-closed YouTube
//!     search/browse/resolve/cast, Music bedtime/cache gates, `ExternalMcp` denial, monotonic daily
//!     budget cap, and `80 MiB` / valid Ogg/Opus enforcement.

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
    body: Vec<u8>,
}

impl MockHttpResponse {
    fn json(status: u16, payload: &Value) -> Self {
        Self {
            status,
            content_type: "application/json",
            body: payload.to_string().into_bytes(),
        }
    }

    fn bytes(status: u16, content_type: &'static str, body: Vec<u8>) -> Self {
        Self {
            status,
            content_type,
            body,
        }
    }

    fn text(status: u16, content_type: &'static str, body: impl Into<String>) -> Self {
        Self {
            status,
            content_type,
            body: body.into().into_bytes(),
        }
    }

    fn no_content() -> Self {
        Self {
            status: 204,
            content_type: "application/json",
            body: Vec::new(),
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
    let total = resp.body.len();
    let (status, content_range, payload): (u16, Option<String>, &[u8]) = if resp.status == 200
        && total > 0
        && let Some(range_hdr) = req.headers.get("range")
        && range_hdr.trim().starts_with("bytes=")
    {
        match parse_http_byte_range(range_hdr, total) {
            Some((start, end)) => (
                206,
                Some(format!("bytes {start}-{end}/{total}")),
                &resp.body[start..=end],
            ),
            None => (416, Some(format!("bytes */{total}")), &[]),
        }
    } else {
        (resp.status, None, resp.body.as_slice())
    };
    let reason = match status {
        200 => "OK",
        204 => "No Content",
        206 => "Partial Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        416 => "Range Not Satisfiable",
        _ => "OK",
    };
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {}\r\nAccept-Ranges: bytes\r\n",
        resp.content_type
    );
    if let Some(cr) = content_range {
        head.push_str(&format!("Content-Range: {cr}\r\n"));
    }
    head.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    ));
    let _ = stream.write_all(head.as_bytes()).await;
    if req.method != "HEAD" && !payload.is_empty() {
        let _ = stream.write_all(payload).await;
    }
    let _ = stream.flush().await;
}

fn parse_http_byte_range(header: &str, total: usize) -> Option<(usize, usize)> {
    let spec = header.trim().strip_prefix("bytes=")?.split(',').next()?.trim();
    let (start_s, end_s) = spec.split_once('-')?;
    if !start_s.is_empty() {
        let start = start_s.parse::<usize>().ok()?;
        if start >= total {
            return None;
        }
        let end = if end_s.is_empty() {
            total - 1
        } else {
            end_s.parse::<usize>().ok()?.min(total - 1)
        };
        (end >= start).then_some((start, end))
    } else {
        let suffix = end_s.parse::<usize>().ok()?;
        if suffix == 0 {
            return None;
        }
        Some((total.saturating_sub(suffix), total - 1))
    }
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
            let client_name = body["context"]["client"]["clientName"].as_str().unwrap_or("");
            assert!(
                matches!(client_name, "WEB" | "WEB_REMIX"),
                "expected WEB or WEB_REMIX Innertube search client, got {client_name:?}"
            );
            assert!(
                body["query"].as_str().is_some_and(|q| !q.trim().is_empty()),
                "expected non-empty Innertube query: {body}"
            );
            if client_name == "WEB_REMIX" {
                return MockHttpResponse::json(
                    200,
                    &json!({
                        "contents": {
                            "tabbedSearchResultsRenderer": {
                                "tabs": [{
                                    "tabRenderer": {
                                        "content": {
                                            "sectionListRenderer": {
                                                "contents": [{
                                                    "musicShelfRenderer": {
                                                        "contents": [{
                                                            "musicResponsiveListItemRenderer": {
                                                                "playlistItemData": { "videoId": "qUaCk012345" },
                                                                "flexColumns": [
                                                                    { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{ "text": "Midnight Counter Jazz" }] } } },
                                                                    { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{ "text": "Quack Quartet" }, { "text": " • " }, { "text": "3:42" }] } } }
                                                                ],
                                                                "thumbnail": { "musicThumbnailRenderer": { "thumbnail": { "thumbnails": [{ "url": "https://i.ytimg.com/vi/qUaCk012345/hqdefault.jpg", "width": 480, "height": 360 }] } } }
                                                            }
                                                        }]
                                                    }
                                                }]
                                            }
                                        }
                                    }
                                }]
                            }
                        }
                    }),
                );
            }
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

    // A partial title is useful for browsing but must not force a handoff.
    let partial = rt_handoff
        .invoke(
            CallerPrincipal::FamilyVoice,
            "music.play",
            json!({ "query": "Apple Orchard", "provider": "apple music" }),
        )
        .await;
    assert!(!partial.ok);
    assert_eq!(partial.output["code"], "no_confident_match");
    let play_handoff = rt_handoff
        .invoke(
            CallerPrincipal::FamilyVoice,
            "music.play",
            json!({ "query": "Apple Orchard Waltz", "provider": "apple music" }),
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
    let partial = rt_plugin
        .invoke(
            CallerPrincipal::FamilyVoice,
            "music.play",
            json!({ "query": "Apple Orchard", "provider": "apple_music" }),
        )
        .await;
    assert!(!partial.ok);
    assert_eq!(partial.output["code"], "no_confident_match");
    assert!(plugin.requests().is_empty());
    let play_plugin = rt_plugin
        .invoke(
            CallerPrincipal::FamilyVoice,
            "music.play",
            json!({ "query": "Apple Orchard Waltz by Quack Ensemble", "provider": "apple_music" }),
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

#[cfg(target_os = "linux")]
fn resolve_video_player_bin_or_panic() -> std::path::PathBuf {
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(env_bin) = std::env::var("QUACK_VIDEO_PLAYER_BIN") {
        let trimmed = env_bin.trim();
        if !trimmed.is_empty() {
            candidates.push(std::path::PathBuf::from(trimmed));
        }
    }
    candidates.push(std::path::PathBuf::from("/target/debug/quack-video-player"));
    candidates.push(std::path::PathBuf::from("target/debug/quack-video-player"));
    if let Some(repo_target) = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .map(|root| root.join("target/debug/quack-video-player"))
    {
        candidates.push(repo_target);
    }
    for path in &candidates {
        if path.is_file() {
            return path.clone();
        }
    }
    panic!(
        "quack-video-player binary missing on Linux (never skip!). Checked: {:?}",
        candidates
    );
}

#[cfg(target_os = "linux")]
fn build_wav_48k_stereo_sine(duration_ms: u64, freq_hz: f32, amp: f32) -> Vec<u8> {
    let sample_rate: u32 = 48_000;
    let channels: u16 = 2;
    let bits_per_sample: u16 = 16;
    let block_align: u16 = channels * (bits_per_sample / 8);
    let byte_rate: u32 = sample_rate * u32::from(block_align);
    let num_frames = ((u64::from(sample_rate) * duration_ms) / 1_000) as usize;
    let data_bytes = (num_frames * usize::from(block_align)) as u32;

    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36u32 + data_bytes).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits_per_sample.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());

    for i in 0..num_frames {
        let s = ((i as f32) * TAU * freq_hz / (sample_rate as f32)).sin();
        let pcm = (s * amp).round().clamp(-32_768.0, 32_767.0) as i16;
        out.extend_from_slice(&pcm.to_le_bytes());
        out.extend_from_slice(&pcm.to_le_bytes());
    }
    out
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn media_playback_e2e_real_libmpv_audio_worker_seek_eof_autoplay_and_idle_return() {
    use std::time::Instant;

    use quack::core::{
        ActiveMediaView, IdleObservation, IdlePolicy, IdleReturnStateMachine, IdleScreenState,
        IdleTransition,
    };
    use quack::music::NativeAudioPlayer;
    use quack_agent::music::{
        LocalPlayRequest, LocalPlaybackEvent, MusicTrack, ResolvedAudioStream,
        YouTubeAudioStreamResolver,
    };

    let bin_path = resolve_video_player_bin_or_panic();
    let track1_wav = Arc::new(build_wav_48k_stereo_sine(4_000, 440.0, 14_000.0));
    let track2_wav = Arc::new(build_wav_48k_stereo_sine(1_200, 880.0, 14_000.0));

    let t1_srv = Arc::clone(&track1_wav);
    let t2_srv = Arc::clone(&track2_wav);
    let media_srv = MockHttpServer::start(move |req| match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/youtubei/v1/search") => MockHttpResponse::json(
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
                                                        "videoId": "trkOne00001",
                                                        "title": { "runs": [{ "text": "Track One 440Hz" }] },
                                                        "ownerText": { "runs": [{ "text": "Quack Lab" }] },
                                                        "lengthText": { "simpleText": "0:02" }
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
        ),
        // Serve WAV payloads on extensionless paths so NativeAudioPlayer spawns the real
        // quack-video-player (--audio-only --audio-fd 3) libmpv worker instead of Symphonia.
        ("GET" | "HEAD", "/audio/track1") => {
            MockHttpResponse::bytes(200, "audio/wav", (*t1_srv).clone())
        }
        ("GET" | "HEAD", "/audio/track2") => {
            MockHttpResponse::bytes(200, "audio/wav", (*t2_srv).clone())
        }
        other => MockHttpResponse::json(404, &json!({ "unexpected": format!("{other:?}") })),
    })
    .await;

    let tmp = TempDir::new().unwrap();
    let mut cfg = QuackRuntimeConfig::new(tmp.path());
    cfg.allow_media_fixtures = false;
    cfg.music_config = MusicConfig {
        default_provider: Some("youtube_music".into()),
        default_account: None,
        idle_revert_minutes: 0,
        innertube_enabled: false,
        allow_fixture_fallback: false,
        sources: vec![MusicSourceConfig {
            innertube_base_url: Some(media_srv.base_url()),
            ..base_source("youtube_music", MusicProviderKind::YouTubeMusic, "YouTube Music", 10)
        }],
    };
    let rt = QuackRuntime::new(cfg).expect("build QuackRuntime for real libmpv E2E");

    struct LoopbackWavResolver {
        base_url: String,
    }
    #[async_trait::async_trait]
    impl YouTubeAudioStreamResolver for LoopbackWavResolver {
        async fn resolve_audio_stream(&self, video_id: &str) -> Result<ResolvedAudioStream, String> {
            let (path, dur) = match video_id {
                "trkOne00001" => ("/audio/track1", 2),
                "trkTwo00002" => ("/audio/track2", 2),
                other => return Err(format!("unexpected video_id {other}")),
            };
            Ok(ResolvedAudioStream {
                audio_url: format!("{}{path}", self.base_url),
                mime: Some("audio/wav".into()),
                duration_secs: Some(dur),
                user_agent: None,
                loudness_gain_milli: 1000,
            })
        }
    }
    rt.ctx
        .music
        .attach_youtube_audio_resolver(Arc::new(LoopbackWavResolver {
            base_url: media_srv.base_url(),
        }));

    let player = audio::Player::headless(48_000);
    player.set_silent_tap(true, 48_000 * 4);
    let native = Arc::new(
        NativeAudioPlayer::with_allow_loopback(player.clone(), true).with_bin_override(bin_path),
    );
    let (ev_tx, ev_rx) = mpsc::channel::<LocalPlaybackEvent>();
    native.set_event_callback(Arc::new(move |ev| {
        let _ = ev_tx.send(ev);
    }));

    let native_play = Arc::clone(&native);
    rt.ctx
        .music
        .attach_local_play_request_hook(Arc::new(move |req: &LocalPlayRequest| {
            native_play.play_request(req)
        }));
    rt.ctx.music.attach_local_control_hook(native.control_hook());
    rt.ctx.music.attach_local_seek_hook(native.seek_hook());

    let mut hw_nonzero_samples = 0usize;
    let render_step = |frames: usize, hw_nz: &mut usize| {
        let hw = player.render_frames(frames, 1);
        *hw_nz += hw.iter().filter(|&&s| s != 0).count();
    };

    assert!(matches!(
        rt.ctx.music.play("Track One", Some("youtube_music"), None).await,
        Err(quack_agent::music::MusicError::NoConfidentMatch)
    ));
    assert!(!native.is_active());
    // 1. Play the complete title through the real libmpv worker at 0 dB.
    let (_track1, dispatch1, np1) = rt
        .ctx
        .music
        .play("Track One 440Hz", Some("youtube_music"), None)
        .await
        .expect("Track 1 playback via real libmpv worker must start");
    assert!(dispatch1.started && dispatch1.mode == "native_audio");
    assert!(np1.playing && !np1.paused);
    assert_eq!(np1.track_id.as_deref(), Some("trkOne00001"));
    assert!(native.is_active());

    let ready_deadline = Instant::now() + Duration::from_secs(4);
    while player.tap_snapshot().nonzero_frames < 480 && Instant::now() < ready_deadline {
        render_step(480, &mut hw_nonzero_samples);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let tap1 = player.tap_snapshot();
    assert!(tap1.silent_gate_active, "0 dB silent gate must be active");
    assert!(tap1.tap_enabled, "AudioTap must be enabled");
    assert!(
        tap1.nonzero_frames >= 480 && tap1.rms_dbfs > -60.0,
        "expected audible 440 Hz PCM in AudioTap, got {tap1:?}"
    );
    assert_eq!(hw_nonzero_samples, 0, "0 dB violation during Track 1 start");

    // Enqueue Track 2 (1.2 s 880 Hz) before Track 1 ends so EOF advances automatically.
    rt.ctx.music.enqueue_up_next(vec![MusicTrack {
        track_id: "trkTwo00002".into(),
        provider_id: "youtube_music".into(),
        provider_kind: MusicProviderKind::YouTubeMusic,
        title: "Track Two 880Hz".into(),
        artist: "Quack Lab".into(),
        channel_id: None,
        album: None,
        duration_ms: Some(1_200),
        cover_url: None,
        play_uri: "https://music.youtube.com/watch?v=trkTwo00002".into(),
    }]);

    // 2. Verify real libmpv seek_ms(600) + seek_ms(0) ("start from beginning").
    native.seek_ms(600).expect("live libmpv seek_ms(600) must succeed");
    for _ in 0..12 {
        render_step(480, &mut hw_nonzero_samples);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    native
        .seek_ms(0)
        .expect("live libmpv seek_ms(0) start-from-beginning must succeed");
    for _ in 0..12 {
        render_step(480, &mut hw_nonzero_samples);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    player.clear_tap();
    let post_seek_deadline = Instant::now() + Duration::from_secs(3);
    while player.tap_snapshot().nonzero_frames < 240 && Instant::now() < post_seek_deadline {
        render_step(480, &mut hw_nonzero_samples);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        player.tap_snapshot().nonzero_frames >= 240,
        "expected non-zero PCM after seek_ms(0)"
    );

    // 3. Verify pause silences MixBus immediately and resume restores non-zero PCM.
    native.pause(true);
    for _ in 0..4 {
        render_step(480, &mut hw_nonzero_samples);
    }
    player.clear_tap();
    for _ in 0..2 {
        render_step(480, &mut hw_nonzero_samples);
    }
    assert_eq!(
        player.tap_snapshot().nonzero_frames,
        0,
        "pause must silence MixBus output"
    );

    native.pause(false);
    let resume_deadline = Instant::now() + Duration::from_secs(3);
    while player.tap_snapshot().nonzero_frames == 0 && Instant::now() < resume_deadline {
        render_step(480, &mut hw_nonzero_samples);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        player.tap_snapshot().nonzero_frames > 0,
        "resume must restore non-zero PCM in AudioTap"
    );

    // Jump near the tail of the 4.0 s Track 1 so real EOF drain + queued Track 2 auto-advance
    // runs deterministically without waiting 4 full seconds of wall-clock playback.
    native
        .seek_ms(3_100)
        .expect("live libmpv seek_ms(3100) near Track 1 tail must succeed");

    // 4. Wait for Track 1 clean EOF -> LocalPlaybackEvent::Eof -> advance to queued Track 2.
    let mut idle_sm = IdleReturnStateMachine::new(IdlePolicy {
        return_to_home: Duration::from_secs(45),
        home_to_full_screen_clock: Duration::from_secs(90),
        ..IdlePolicy::default()
    });
    let t0 = Instant::now();
    assert_eq!(
        idle_sm.evaluate(
            t0,
            &IdleObservation {
                active_app: "music".into(),
                voice_active: false,
                overlay_active: false,
                active_media: Some(ActiveMediaView::Music),
                photo_screensaver_active: false,
            },
        ),
        IdleTransition::None
    );
    assert_eq!(idle_sm.state(), IdleScreenState::MediaView(ActiveMediaView::Music));

    let eof1_deadline = Instant::now() + Duration::from_secs(10);
    let mut ev1 = None;
    while Instant::now() < eof1_deadline {
        render_step(960, &mut hw_nonzero_samples);
        if let Ok(ev) = ev_rx.try_recv() {
            ev1 = Some(ev);
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let ev1 = ev1.expect("timed out waiting for Track 1 LocalPlaybackEvent::Eof");
    let ep1 = match ev1 {
        LocalPlaybackEvent::Eof { local_playback_epoch } => local_playback_epoch,
        other => panic!("expected Track 1 Eof, got {other:?}"),
    };
    assert!(ep1 >= 1);

    assert!(
        rt.ctx.music.handle_local_playback_event(ev1).await,
        "Track 1 EOF must advance MusicService to queued Track 2"
    );
    let np2 = rt.ctx.music.now_playing();
    assert!(np2.playing && !np2.paused, "Track 2 must be playing: {np2:?}");
    assert_eq!(np2.track_id.as_deref(), Some("trkTwo00002"));
    assert!(rt.ctx.music.up_next_snapshot().is_empty());

    // 5. Pump Track 2 (1.2 s 880 Hz) through real libmpv to clean EOF -> empty queue -> idle.
    player.clear_tap();
    let mut track2_saw_pcm = false;
    let eof2_deadline = Instant::now() + Duration::from_secs(10);
    let mut ev2 = None;
    while Instant::now() < eof2_deadline {
        render_step(960, &mut hw_nonzero_samples);
        if player.tap_snapshot().nonzero_frames > 0 {
            track2_saw_pcm = true;
        }
        if let Ok(ev) = ev_rx.try_recv() {
            ev2 = Some(ev);
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(track2_saw_pcm, "expected non-zero 880 Hz PCM in AudioTap for Track 2");
    let ev2 = ev2.expect("timed out waiting for Track 2 LocalPlaybackEvent::Eof");
    let ep2 = match ev2 {
        LocalPlaybackEvent::Eof { local_playback_epoch } => local_playback_epoch,
        other => panic!("expected Track 2 Eof, got {other:?}"),
    };
    assert!(ep2 > ep1, "Track 2 epoch {ep2} must advance past Track 1 epoch {ep1}");

    assert!(
        rt.ctx.music.handle_local_playback_event(ev2).await,
        "Track 2 EOF with empty queue/autoplay must transition MusicService to idle"
    );
    let np_idle = rt.ctx.music.now_playing();
    assert!(!np_idle.playing && !np_idle.paused, "expected idle state: {np_idle:?}");

    // 6. IdleReturnStateMachine returns from Music -> Home -> FullScreenClock once playing == false.
    let obs_music_idle = IdleObservation {
        active_app: "music".into(),
        voice_active: false,
        overlay_active: false,
        active_media: None,
        photo_screensaver_active: false,
    };
    let obs_home_idle = IdleObservation {
        active_app: "clock".into(),
        voice_active: false,
        overlay_active: false,
        active_media: None,
        photo_screensaver_active: false,
    };
    let t_idle = t0 + Duration::from_secs(5);
    assert_eq!(idle_sm.evaluate(t_idle, &obs_music_idle), IdleTransition::None);
    assert_eq!(idle_sm.state(), IdleScreenState::ActiveApp);
    assert_eq!(
        idle_sm.evaluate(t_idle + Duration::from_secs(45), &obs_music_idle),
        IdleTransition::ReturnToHome
    );
    assert_eq!(idle_sm.state(), IdleScreenState::Home);
    assert_eq!(
        idle_sm.evaluate(t_idle + Duration::from_secs(45 + 90), &obs_home_idle),
        IdleTransition::EnterFullScreenClock
    );
    assert_eq!(idle_sm.state(), IdleScreenState::FullScreenClock);
    assert!(idle_sm.is_full_screen_clock());

    let reqs = media_srv.requests();
    assert!(
        reqs.iter().any(|r| r.path == "/audio/track1"),
        "expected loopback HTTP request for Track 1"
    );
    assert!(
        reqs.iter().any(|r| r.path == "/audio/track2"),
        "expected loopback HTTP request for Track 2"
    );
    assert_eq!(
        hw_nonzero_samples, 0,
        "0 dB silence violation: hardware output had {hw_nonzero_samples} non-zero samples"
    );
    native.stop();
}

#[tokio::test]
async fn media_playback_e2e_youtube_mid_stream_failover_and_bot_wall_backoff() {
    use std::sync::atomic::{AtomicU8, Ordering};

    const MODE_VISIONOS_BOT_WALL: u8 = 0;
    const MODE_ALL_HEALTHY: u8 = 1;
    const MODE_ALL_BOT_WALL: u8 = 2;

    let stream_srv = MockHttpServer::start(|_| {
        MockHttpResponse::bytes(200, "video/mp4", vec![0xAA; 64])
    })
    .await;
    let stream_base = stream_srv.base_url();

    let mode = Arc::new(AtomicU8::new(MODE_VISIONOS_BOT_WALL));
    let seen_calls: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));

    let mode_srv = Arc::clone(&mode);
    let seen_srv = Arc::clone(&seen_calls);
    let innertube = MockHttpServer::start(move |req| {
        if req.method != "POST" || req.path != "/youtubei/v1/player" {
            return MockHttpResponse::json(404, &json!({ "error": "unexpected path" }));
        }
        let body: Value = serde_json::from_str(&req.body).unwrap_or(Value::Null);
        let client = body["context"]["client"]["clientName"]
            .as_str()
            .unwrap_or("UNKNOWN")
            .to_string();
        let video_id = body["videoId"].as_str().unwrap_or("").to_string();
        seen_srv.lock().unwrap().push((video_id, client.clone()));

        let cur_mode = mode_srv.load(Ordering::Acquire);
        let hit_bot_wall = cur_mode == MODE_ALL_BOT_WALL
            || (cur_mode == MODE_VISIONOS_BOT_WALL && client == "VISIONOS");
        if hit_bot_wall {
            MockHttpResponse::json(
                200,
                &json!({
                    "responseContext": { "visitorData": "CgtE2eBotWallVis%3D%3D" },
                    "playabilityStatus": {
                        "status": "LOGIN_REQUIRED",
                        "reason": "Sign in to confirm you're not a bot"
                    }
                }),
            )
        } else {
            MockHttpResponse::json(
                200,
                &json!({
                    "responseContext": { "visitorData": "CgtE2eHealthyVis%3D%3D" },
                    "playabilityStatus": { "status": "OK" },
                    "videoDetails": {
                        "title": "Failover Recovery Video",
                        "lengthSeconds": "185"
                    },
                    "streamingData": {
                        "adaptiveFormats": [
                            {
                                "itag": 136,
                                "mimeType": "video/mp4; codecs=\"avc1.4d401f\"",
                                "height": 720,
                                "fps": 30,
                                "bitrate": 1_200_000,
                                "url": format!("{stream_base}/{client}-video")
                            },
                            {
                                "itag": 140,
                                "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                                "bitrate": 128_000,
                                "url": format!("{stream_base}/{client}-audio")
                            }
                        ]
                    }
                }),
            )
        }
    })
    .await;

    let tmp = TempDir::new().unwrap();
    let yt = YouTubeService::with_fixture()
        .with_state_dir(tmp.path().to_path_buf())
        .with_innertube_base_url(innertube.base_url())
        .expect("configure loopback innertube base URL");

    // 8a. VISIONOS returns LOGIN_REQUIRED (BOT_WALL) -> cleanly fails over to IOS_PRODUCER.
    let failover = yt
        .resolve_media_streams("fAiLoVr0001")
        .await
        .expect("failover to IOS_PRODUCER must succeed");
    assert_eq!(failover.client_name.as_deref(), Some("IOS_PRODUCER"));
    assert!(!yt.is_bot_wall_active());
    assert_eq!(
        *seen_calls.lock().unwrap(),
        vec![
            ("fAiLoVr0001".to_string(), "VISIONOS".to_string()),
            ("fAiLoVr0001".to_string(), "IOS_PRODUCER".to_string()),
        ]
    );

    // 8b. Mid-stream recovery: invalidate_stream_cache(vid, Some(failing_client)) evicts cache
    //     and deprioritizes failing clients on subsequent resolves.
    mode.store(MODE_ALL_HEALTHY, Ordering::Release);
    seen_calls.lock().unwrap().clear();
    let initial = yt
        .resolve_media_streams("rEcOvEr0001")
        .await
        .expect("healthy primary resolve must succeed");
    assert_eq!(initial.client_name.as_deref(), Some("VISIONOS"));

    seen_calls.lock().unwrap().clear();
    yt.invalidate_stream_cache("rEcOvEr0001", Some("VISIONOS"));
    let recovered = yt
        .resolve_media_streams("rEcOvEr0001")
        .await
        .expect("recovery resolve must skip deprioritized VISIONOS");
    assert_eq!(recovered.client_name.as_deref(), Some("IOS_PRODUCER"));
    assert_eq!(
        *seen_calls.lock().unwrap(),
        vec![("rEcOvEr0001".to_string(), "IOS_PRODUCER".to_string())]
    );

    // Deprioritizing IOS_PRODUCER as well advances to ANDROID_KIDS first.
    seen_calls.lock().unwrap().clear();
    yt.invalidate_stream_cache("rEcOvEr0001", Some("IOS_PRODUCER"));
    let third = yt
        .resolve_media_streams("rEcOvEr0001")
        .await
        .expect("second recovery must promote ANDROID_KIDS");
    assert_eq!(third.client_name.as_deref(), Some("ANDROID_KIDS"));
    assert_eq!(
        *seen_calls.lock().unwrap(),
        vec![("rEcOvEr0001".to_string(), "ANDROID_KIDS".to_string())]
    );

    // 8c. All-client BOT_WALL engages backoff and suppresses subsequent network hits.
    mode.store(MODE_ALL_BOT_WALL, Ordering::Release);
    seen_calls.lock().unwrap().clear();
    assert!(yt.resolve_media_streams("bOtWaLl0001").await.is_err());
    assert!(yt.is_bot_wall_active());
    assert!(!yt.prewarm_up_next_allowed());
    let hits_after_wall = seen_calls.lock().unwrap().len();
    assert!(hits_after_wall >= 1);

    assert!(yt.resolve_media_streams("bOtWaLl0002").await.is_err());
    assert_eq!(
        seen_calls.lock().unwrap().len(),
        hits_after_wall,
        "BOT_WALL cooldown must skip network requests on subsequent calls"
    );
}

#[tokio::test]
async fn media_playback_e2e_voice_facade_chapters_seek_and_budget_invariants() {
    use quack_agent::music::{ResolvedAudioStream, YouTubeAudioStreamResolver};
    use quack_agent::state::{LocaleConfig, MockHomeAdapter};
    use quack_agent::voice_facade::{
        MAX_FACADE_SCHEMA_BYTES, measure_tool_definitions, resolve_voice_facade_call,
        voice_facade_tool_definitions,
    };
    use quack_agent::web_search::FixtureWebSearchProvider;
    use quack_agent::youtube::YouTubeCaptionTrack;

    let vtt_body = "\
WEBVTT

00:01:30.000 --> 00:01:35.000
Add minced garlic to the warm olive oil

00:02:15.000 --> 00:02:20.000
Pour sparkling water into the pancake batter

00:03:10.000 --> 00:03:15.000
הוסיפו עגבניות מרוסקות וערבבו היטב

00:04:40.000 --> 00:04:45.000
Добавьте свежий базилик перед подачей
";

    let vtt_srv = MockHttpServer::start(move |req| match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/captions.vtt") => MockHttpResponse::text(200, "text/vtt; charset=utf-8", vtt_body),
        _ => MockHttpResponse::json(404, &json!({ "error": "not found" })),
    })
    .await;

    let tmp = TempDir::new().unwrap();
    let rt_dir = tmp.path().join("runtime");
    std::fs::create_dir_all(&rt_dir).unwrap();
    let consent_path = rt_dir.join("voice-learning-consent");
    std::fs::write(&consent_path, b"enabled").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&consent_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    let yt_service = Arc::new(
        YouTubeService::with_fixture()
            .with_innertube_base_url(vtt_srv.base_url())
            .expect("configure loopback VTT base URL"),
    );

    let mut cfg = QuackRuntimeConfig::new(&rt_dir);
    cfg.allow_media_fixtures = true;
    cfg.screensaver_demo_fixtures = true;
    cfg.home_adapter = Some(Arc::new(MockHomeAdapter::sample_household()));
    cfg.web_search_provider = Some(Arc::new(FixtureWebSearchProvider::single(
        "Mount Everest is 8,849 meters tall.",
        vec![],
    )));
    cfg.youtube_service = Some(yt_service);

    let rt = QuackRuntime::new(cfg).expect("build worst-case QuackRuntime");
    rt.ctx.set_locale(LocaleConfig {
        ui_language: "en".into(),
        spoken_languages: vec!["en".into(), "he".into(), "ru".into(), "ar".into()],
        follow_spoken_language: true,
    });

    // 9a. 4-language worst-case VoiceFacade budget: <= 21 tools and <= 6,800 wire bytes.
    let defs = voice_facade_tool_definitions(&rt);
    assert!(
        defs.len() <= 21 && defs.len() >= 19,
        "expected worst-case facade tool count in 19..=21, got {}",
        defs.len()
    );
    let metrics = measure_tool_definitions(&defs);
    assert!(
        metrics.schema_bytes <= MAX_FACADE_SCHEMA_BYTES,
        "4-language worst-case VoiceFacade schema {} B > {} B",
        metrics.schema_bytes,
        MAX_FACADE_SCHEMA_BYTES
    );

    // 9b. Populate active YouTube chapters + loopback EN/HE/RU WebVTT captions & verify prompt < 7,200 chars.
    let play_yt = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "youtube.play",
            json!({ "query": "pasta" }),
        )
        .await;
    assert!(play_yt.ok, "youtube.play failed: {:?}", play_yt.output);
    rt.ctx.youtube.set_sponsorblock_enabled(false);
    let vid = rt
        .ctx
        .youtube
        .playback_state()
        .video_id
        .expect("active video_id");
    rt.ctx.youtube.spawn_background_enrichment(
        vid,
        612,
        Some("0:00 Intro\n1:30 Garlic Prep\n3:10 רוטב עגבניות\n4:40 Свежий базилик".into()),
        vec![YouTubeCaptionTrack {
            lang_code: "en".into(),
            name: "Multilingual".into(),
            base_url: format!("{}/captions.vtt", vtt_srv.base_url()),
            is_auto: false,
        }],
    );

    let vtt_deadline = std::time::Instant::now() + Duration::from_secs(3);
    while rt.ctx.youtube.find_moment_secs("sparkling water").is_none()
        && std::time::Instant::now() < vtt_deadline
    {
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert!(
        rt.ctx.youtube.find_moment_secs("sparkling water").is_some(),
        "background enrichment did not load loopback WebVTT captions"
    );

    let prompt = rt.prompt_preview_cached(None);
    let chapter_line = prompt
        .lines()
        .find(|line| line.starts_with("- active_youtube_chapters: "))
        .unwrap_or_else(|| panic!("prompt missing active_youtube_chapters:\n{prompt}"));
    assert!(
        chapter_line.contains("Garlic Prep"),
        "active_youtube_chapters missing Garlic Prep: {chapter_line}"
    );
    let chapter_val = chapter_line
        .strip_prefix("- active_youtube_chapters: ")
        .unwrap();
    assert!(
        chapter_val.chars().count() <= 281,
        "active_youtube_chapters exceeded 280+ellipsis cap: {} chars",
        chapter_val.chars().count()
    );
    // Worst-case kitchen-sink runtime (4 langs + HA household + personal voice memory + web search + chapters).
    assert!(
        prompt.chars().count() < 8_200,
        "kitchen-sink prompt exceeded 8,200 char cap: {} chars",
        prompt.chars().count()
    );
    // Standard multilingual (EN/HE/RU) prompt with active_youtube_chapters stays strictly < 7,200 chars.
    {
        let std_dir = TempDir::new().unwrap();
        let std_assembler = quack_agent::prompt::PromptAssembler::new(std_dir.path());
        std_assembler.ensure_default_files().unwrap();
        let std_mem = quack_agent::prompt::HouseholdMemory::open_in_memory().unwrap();
        let std_snap = quack_agent::prompt::PromptContextSnapshot {
            room: Some("Kitchen".into()),
            local_time: "2026-12-08 10:00".into(),
            active_app: "youtube".into(),
            clock_face: "minimal".into(),
            active_youtube: Some("Pasta Guide — Everyday Kitchen (playing, 42s/612s)".into()),
            active_youtube_chapters: Some(chapter_val.to_string()),
            locale: LocaleConfig {
                ui_language: "en".into(),
                spoken_languages: vec!["en".into(), "he".into(), "ru".into()],
                follow_spoken_language: true,
            },
            ..Default::default()
        };
        let std_prompt = std_assembler.assemble(&std_snap, &std_mem, None);
        assert!(
            std_prompt.chars().count() < 7_200,
            "standard multilingual prompt with active_youtube_chapters exceeded 7,200 char budget: {} chars",
            std_prompt.chars().count()
        );
    }

    // 9c. youtube.find_moment matches EN/HE/RU chapters & WebVTT caption cues within +-2 s
    //     while YouTube is active (before music.play stops YouTube via single-owner arbitration).
    for (query, expected_secs) in [
        ("garlic prep", 90u64),
        ("sparkling water", 135u64),
        ("עגבניות", 190u64),
        ("базилик", 280u64),
    ] {
        let (fm_tool, fm_args) =
            resolve_voice_facade_call("youtube", json!({ "action": "find_moment", "query": query }))
                .expect("resolve youtube find_moment");
        let fm_res = rt
            .invoke(CallerPrincipal::FamilyVoice, &fm_tool, fm_args)
            .await;
        assert!(fm_res.ok, "find_moment({query}) failed: {:?}", fm_res.output);
        assert_eq!(fm_res.output["status"], "ok", "query={query}: {:?}", fm_res.output);
        let got_secs = fm_res.output["position_secs"]
            .as_u64()
            .expect("position_secs u64");
        assert!(
            got_secs.abs_diff(expected_secs) <= 2,
            "find_moment({query}) got {got_secs}s, expected {expected_secs}s +-2s"
        );
        assert_eq!(rt.ctx.youtube.playback_state().position_secs, got_secs);
    }

    // 9d. "start the song from the beginning" -> music.seek(position_secs=0) invokes seek_hook & resets position.
    struct DummyAudioResolver {
        base_url: String,
    }
    #[async_trait::async_trait]
    impl YouTubeAudioStreamResolver for DummyAudioResolver {
        async fn resolve_audio_stream(&self, video_id: &str) -> Result<ResolvedAudioStream, String> {
            Ok(ResolvedAudioStream {
                audio_url: format!("{}/stream/{video_id}", self.base_url),
                mime: Some("audio/ogg".into()),
                duration_secs: Some(210),
                user_agent: None,
                loudness_gain_milli: 1000,
            })
        }
    }
    rt.ctx
        .music
        .attach_youtube_audio_resolver(Arc::new(DummyAudioResolver {
            base_url: vtt_srv.base_url(),
        }));
    rt.ctx.music.attach_local_play_request_hook(Arc::new(|_| Ok(())));
    let seek_calls = Arc::new(Mutex::new(Vec::<u64>::new()));
    let seek_calls_hook = Arc::clone(&seek_calls);
    rt.ctx.music.attach_local_seek_hook(Arc::new(move |ms| {
        seek_calls_hook.lock().unwrap().push(ms);
        Ok(())
    }));

    let play_music = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "music.play",
            json!({ "query": "Cozy Kitchen Jazz", "provider": "youtube_music" }),
        )
        .await;
    assert!(play_music.ok, "music.play failed: {:?}", play_music.output);

    let (seek45_tool, seek45_args) =
        resolve_voice_facade_call("music", json!({ "action": "seek", "position_secs": 45 }))
            .expect("resolve music seek 45");
    let res45 = rt
        .invoke(CallerPrincipal::FamilyVoice, &seek45_tool, seek45_args)
        .await;
    assert!(res45.ok, "music seek 45 failed: {:?}", res45.output);
    let pos45 = rt.ctx.music.now_playing().position_ms;
    assert!(
        (44_800u64..=45_500u64).contains(&pos45),
        "expected ~45s position (accounting for MixBus output_latency_ms compensation), got {pos45}"
    );

    let (seek0_tool, seek0_args) =
        resolve_voice_facade_call("music", json!({ "action": "seek", "position_secs": 0 }))
            .expect("resolve music seek 0");
    assert_eq!(seek0_tool, "music.control");
    assert_eq!(seek0_args, json!({ "action": "seek", "position_secs": 0 }));
    let res0 = rt
        .invoke(CallerPrincipal::FamilyVoice, &seek0_tool, seek0_args)
        .await;
    assert!(res0.ok, "music seek 0 failed: {:?}", res0.output);
    assert_eq!(*seek_calls.lock().unwrap(), vec![45_000, 0]);
    assert_eq!(rt.ctx.music.now_playing().position_ms, 0);
}

#[tokio::test]
async fn media_playback_e2e_lrclib_four_kitchen_tracks_and_plain_lyrics() {
    use quack_agent::lyrics::{LyricWindow, fetch_best_lyrics_for};

    let lrclib = MockHttpServer::start(|req| match req.path.as_str() {
        "/api/get" => {
            let artist = query_param(&req.query, "artist_name").unwrap_or_default();
            let track = query_param(&req.query, "track_name").unwrap_or_default();
            match (artist.as_str(), track.as_str()) {
                ("Raffi", "Down By The Bay") => MockHttpResponse::json(
                    200,
                    &json!({
                        "artistName": "Raffi",
                        "trackName": "Down By The Bay",
                        "duration": 145.0,
                        "syncedLyrics": "[00:06.00]Down by the bay\n[00:09.00]Where the watermelons grow\n"
                    }),
                ),
                ("Imogen Heap", "The Happy Song") => MockHttpResponse::json(
                    200,
                    &json!({
                        "artistName": "Imogen Heap",
                        "trackName": "The Happy Song",
                        "duration": 156.0,
                        "syncedLyrics": "[00:04.00]Beeps, boops, and bubbles\n[00:08.50]Make the baby laugh\n"
                    }),
                ),
                ("עומר אדם", "תל אביב") => MockHttpResponse::json(
                    200,
                    &json!({
                        "artistName": "עומר אדם",
                        "trackName": "תל אביב",
                        "duration": 212.0,
                        "syncedLyrics": "[00:05.00]תל אביב יא חביבי תל אביב\n[00:11.00]לילה לבן בעיר\n"
                    }),
                ),
                ("КИНО", "Группа крови") | ("Кино", "Группа крови") => MockHttpResponse::json(
                    200,
                    &json!({
                        "artistName": "Кино",
                        "trackName": "Группа крови",
                        "duration": 285.0,
                        "syncedLyrics": "[00:07.00]Тёплое место, но улицы ждут\n[00:14.00]Отпечатков наших ног\n"
                    }),
                ),
                ("Quack Trio", "Lullaby For Rainy Evenings") => MockHttpResponse::json(
                    200,
                    &json!({
                        "artistName": "Quack Trio",
                        "trackName": "Lullaby For Rainy Evenings",
                        "duration": 190.0,
                        "syncedLyrics": null,
                        "plainLyrics": "Soft rain taps the window\n\nWarm tea on the table\n"
                    }),
                ),
                _ => MockHttpResponse::json(404, &json!({ "message": "Track not found" })),
            }
        }
        "/api/search" => {
            let artist = query_param(&req.query, "artist_name");
            let track = query_param(&req.query, "track_name").unwrap_or_default();
            if artist.as_deref() == Some("Cocomelon") && track == "Wheels on the Bus" {
                MockHttpResponse::json(
                    200,
                    &json!([
                        {
                            "artistName": "Cocomelon",
                            "trackName": "Wheels on the Bus",
                            "duration": 207.0,
                            "syncedLyrics": "[00:05.00]The wheels on the bus go round and round\n[00:10.00]All through the town\n"
                        }
                    ]),
                )
            } else if artist.is_none() && track == "Five Little Monkeys Jumping on the Bed" {
                MockHttpResponse::json(
                    200,
                    &json!([
                        {
                            "artistName": "Super Simple Songs",
                            "trackName": "Five Little Monkeys Jumping on the Bed",
                            "duration": 132.0,
                            "syncedLyrics": "[00:03.00]Five little monkeys jumping on the bed\n[00:08.00]One fell off and bumped his head\n"
                        }
                    ]),
                )
            } else {
                MockHttpResponse::json(200, &json!([]))
            }
        }
        _ => MockHttpResponse::json(404, &json!({ "message": "not found" })),
    })
    .await;

    let base = lrclib.base_url();

    // 10a. All 4 2026-12-08 Kitchen tracks + Hebrew & Russian dirty titles match synced LRC.
    let synced_cases = [
        (
            "Raffi",
            "Raffi - Down By The Bay (Official Audio)",
            146u64,
            "Down by the bay",
            7_000u64,
        ),
        (
            "Cocomelon - Nursery Rhymes",
            "Wheels on the Bus | @CoComelon Nursery Rhymes & Kids Songs",
            229u64,
            "The wheels on the bus go round and round",
            6_000u64,
        ),
        (
            "Kids' Songs, from BusSongs.com",
            "Five Little Monkeys Jumping on the Bed • Nursery Rhymes Song with Lyrics • Cartoon Kids Songs",
            135u64,
            "Five little monkeys jumping on the bed",
            4_000u64,
        ),
        (
            "Imogen Heap",
            "Imogen Heap - The Happy Song (Official Music Video)",
            158u64,
            "Beeps, boops, and bubbles",
            5_000u64,
        ),
        (
            "עומר אדם - הערוץ הרשמי",
            "עומר אדם - תל אביב (קליפ רשמי)",
            212u64,
            "תל אביב יא חביבי תל אביב",
            6_000u64,
        ),
        (
            "КИНО - Topic",
            "Кино - Группа крови (Official Video)",
            285u64,
            "Тёплое место, но улицы ждут",
            8_000u64,
        ),
    ];

    for (artist, title, dur, expected_line, sample_ms) in synced_cases {
        let got = fetch_best_lyrics_for(
            Some(&base),
            &LyricsQuery {
                artist,
                title,
                album: None,
                duration_secs: Some(dur),
            },
        )
        .await
        .unwrap_or_else(|e| panic!("lrclib fetch error for {title}: {e}"))
        .unwrap_or_else(|| panic!("expected synced lyrics for {title}"));
        assert!(got.synced, "expected synced==true for {title}");
        assert!(!got.lines.is_empty(), "expected non-empty LRC lines for {title}");
        let win = active_lyric_window(&got.lines, sample_ms);
        assert_eq!(
            win.current_line.as_deref(),
            Some(expected_line),
            "unexpected active lyric line for {title}"
        );
    }

    // 10b. plainLyrics-only track returns synced==false, lines.is_empty(), plain_text.is_some()
    //      with ZERO fake timestamps.
    let plain = fetch_best_lyrics_for(
        Some(&base),
        &LyricsQuery {
            artist: "Quack Trio",
            title: "Lullaby For Rainy Evenings (Official Video)",
            album: None,
            duration_secs: Some(190),
        },
    )
    .await
    .expect("plain-only fetch must not error")
    .expect("expected static plain fallback");
    assert!(!plain.synced);
    assert!(plain.lines.is_empty(), "plainLyrics must never synthesize fake LRC timestamps");
    assert_eq!(
        plain.plain_text.as_deref(),
        Some("Soft rain taps the window\nWarm tea on the table")
    );
    for ts in [0u64, 5_000, 30_000] {
        assert_eq!(active_lyric_window(&plain.lines, ts), LyricWindow::default());
    }

    let strict_plain = fetch_strict_synced_lyrics_for(
        Some(&base),
        &LyricsQuery {
            artist: "Quack Trio",
            title: "Lullaby For Rainy Evenings (Official Video)",
            album: None,
            duration_secs: Some(190),
        },
    )
    .await
    .expect("strict lookup on plain-only track must not error");
    assert!(strict_plain.is_none());
}

const TEST_OGG_CRC32_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = (i as u32) << 24;
        let mut bit = 0;
        while bit < 8 {
            if (crc & 0x8000_0000) != 0 {
                crc = (crc << 1) ^ 0x04C1_1DB7;
            } else {
                crc <<= 1;
            }
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

fn ogg_crc32_for_test(data: &[u8]) -> u32 {
    let mut crc: u32 = 0;
    for &byte in data {
        let idx = ((crc >> 24) ^ u32::from(byte)) as usize;
        crc = (crc << 8) ^ TEST_OGG_CRC32_TABLE[idx];
    }
    crc
}

fn append_ogg_page_for_test(
    out: &mut Vec<u8>,
    header_type: u8,
    granule: u64,
    seq: u32,
    seg_table: &[u8],
    payload: &[u8],
    compute_crc: bool,
) {
    let start = out.len();
    out.extend_from_slice(b"OggS");
    out.push(0); // version
    out.push(header_type);
    out.extend_from_slice(&granule.to_le_bytes());
    out.extend_from_slice(&0x5155_4143u32.to_le_bytes());
    out.extend_from_slice(&seq.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // CRC placeholder
    out.push(seg_table.len() as u8);
    out.extend_from_slice(seg_table);
    out.extend_from_slice(payload);
    if compute_crc {
        let crc = ogg_crc32_for_test(&out[start..]);
        out[start + 22..start + 26].copy_from_slice(&crc.to_le_bytes());
    }
}

fn build_valid_ogg_opus_fixture(extra_full_pages: usize, compute_crc: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(256 + extra_full_pages * 65_350);
    let mut head = Vec::with_capacity(19);
    head.extend_from_slice(b"OpusHead");
    head.push(1);
    head.push(2);
    head.extend_from_slice(&312u16.to_le_bytes());
    head.extend_from_slice(&48_000u32.to_le_bytes());
    head.extend_from_slice(&0i16.to_le_bytes());
    head.push(0);
    append_ogg_page_for_test(&mut out, 0x02, 0, 0, &[head.len() as u8], &head, compute_crc);

    let full_segs = [255u8; 255];
    let full_payload = vec![0xFCu8; 255 * 255];
    let mut seq = 1u32;
    let mut granule = 0u64;
    for _ in 0..extra_full_pages {
        granule += 960;
        append_ogg_page_for_test(
            &mut out,
            0x00,
            granule,
            seq,
            &full_segs,
            &full_payload,
            compute_crc,
        );
        seq += 1;
    }

    let eos_pkt = [0xFCu8, 0xFF, 0xFE];
    granule += 960;
    append_ogg_page_for_test(
        &mut out,
        0x04,
        granule,
        seq,
        &[eos_pkt.len() as u8],
        &eos_pkt,
        compute_crc,
    );
    out
}

#[tokio::test]
async fn media_playback_e2e_kids_mode_security_boundaries_and_pinned_budget() {
    use std::sync::atomic::{AtomicI32, AtomicU8, AtomicU32, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    use quack_agent::music::{MusicTrack, ResolvedAudioStream, YouTubeAudioStreamResolver};
    use quack_agent::music_pinned::{
        MAX_PINNED_CACHE_BYTES, MAX_PINNED_FILE_BYTES, PinnedAudioCache, ensure_ogg_opus_bytes,
    };
    use quack_agent::youtube::YouTubeVideo;
    use quack_agent::youtube_policy::{
        AllowedYouTubeChannel, RoomYouTubePolicy, YouTubePolicyUpdate,
    };

    // Loopback stream + InnerTube /youtubei/v1/player distinguishing allowlisted vs non-allowlisted channels (zero DNS).
    let kids_stream_srv = MockHttpServer::start(|_| {
        MockHttpResponse::bytes(200, "video/mp4", vec![0xBB; 64])
    })
    .await;
    let kids_stream_base = kids_stream_srv.base_url();

    let yt_srv = MockHttpServer::start(move |req| {
        if req.method != "POST" || req.path != "/youtubei/v1/player" {
            return MockHttpResponse::json(404, &json!({ "error": "not found" }));
        }
        let body: Value = serde_json::from_str(&req.body).unwrap_or(Value::Null);
        let vid = body["videoId"].as_str().unwrap_or("");
        let (title, channel_id) = match vid {
            "qkDuckSng01" => ("Five Little Ducks — Kids Sing-Along", "UCQuackFixture0000000002"),
            _ => ("Cozy Kitchen Jazz & Rain Ambience", "UCQuackFixture0000000001"),
        };
        MockHttpResponse::json(
            200,
            &json!({
                "playabilityStatus": { "status": "OK" },
                "videoDetails": {
                    "videoId": vid,
                    "title": title,
                    "lengthSeconds": "185",
                    "channelId": channel_id
                },
                "streamingData": {
                    "formats": [{
                        "url": format!("{kids_stream_base}/videoplayback?id={vid}"),
                        "mimeType": "video/mp4; codecs=\"avc1.42001E, mp4a.40.2\"",
                        "height": 360,
                        "bitrate": 500000
                    }]
                }
            }),
        )
    })
    .await;

    let tmp = TempDir::new().unwrap();
    let yt_service = Arc::new(
        YouTubeService::with_fixture()
            .with_innertube_base_url(yt_srv.base_url())
            .expect("configure loopback player server"),
    );

    let mut cfg = QuackRuntimeConfig::new(tmp.path().join("runtime"));
    cfg.allow_media_fixtures = true;
    cfg.youtube_service = Some(yt_service);
    let rt = QuackRuntime::new(cfg).expect("build QuackRuntime for Kids Mode E2E");

    let clock_year = Arc::new(AtomicI32::new(2026));
    let clock_ymd = Arc::new(AtomicU32::new(2026_1208));
    let clock_hour = Arc::new(AtomicU8::new(14));
    {
        let cy = Arc::clone(&clock_year);
        let cd = Arc::clone(&clock_ymd);
        let ch = Arc::clone(&clock_hour);
        rt.ctx.youtube_policy.set_clock(Arc::new(move || {
            (
                cy.load(Ordering::Acquire),
                cd.load(Ordering::Acquire),
                ch.load(Ordering::Acquire),
            )
        }));
    }

    // Enable Kids Mode: allowlist ONLY Little Pond Music (UCQuackFixture0000000002),
    // 1-minute daily cap, bedtime 20:00..07:00, bedtime music initially disabled.
    rt.ctx
        .youtube_policy
        .apply_owner_update(YouTubePolicyUpdate {
            household_allowlist: Some(vec![AllowedYouTubeChannel {
                channel_id: "UCQuackFixture0000000002".into(),
                name: "Little Pond Music".into(),
            }]),
            room: Some(RoomYouTubePolicy {
                kids_mode_enabled: true,
                daily_limit_mins: 1,
                bedtime_start_hour: 20,
                bedtime_end_hour: 7,
                allow_music_during_bedtime: false,
                block_external_receivers_in_kids_mode: true,
                ..Default::default()
            }),
            ..Default::default()
        })
        .expect("enable Kids Mode policy");

    // 11a. YouTubeService fail-closed across search / browse / resolve / cast / up_next.
    let search_hits = rt.ctx.youtube.search("", 12).await.unwrap();
    assert_eq!(search_hits.len(), 1);
    assert_eq!(search_hits[0].video_id, "qkDuckSng01");
    assert!(rt.ctx.youtube.search("Jazz", 12).await.unwrap().is_empty());

    let browse_hits = rt
        .ctx
        .youtube
        .search_category("", 12, Some("All"))
        .await
        .unwrap();
    assert_eq!(browse_hits.len(), 1);
    assert_eq!(browse_hits[0].video_id, "qkDuckSng01");
    let (snap_videos, _) = rt.ctx.youtube.browse_snapshot();
    assert_eq!(snap_videos.len(), 1);
    assert_eq!(snap_videos[0].video_id, "qkDuckSng01");

    assert!(rt.ctx.youtube.resolve_media_streams("qkDuckSng01").await.is_ok());
    assert!(rt.ctx.youtube.resolve_media_streams("dQw4w9WgXcQ").await.is_err());

    assert!(rt.ctx.youtube.play_cast_video("qkDuckSng01", 0).await.is_ok());
    assert!(rt.ctx.youtube.play_cast_video("dQw4w9WgXcQ", 0).await.is_err());
    assert!(rt.ctx.youtube.play_cast_video("zUnknownVid", 0).await.is_err());

    rt.ctx.youtube.set_up_next(vec![YouTubeVideo {
        category: "Music".into(),
        video_id: "dQw4w9WgXcQ".into(),
        title: "Blocked Jazz".into(),
        channel: "Quack Lounge".into(),
        channel_id: Some("UCQuackFixture0000000001".into()),
        duration_secs: 3600,
        thumb_url: "https://i.ytimg.com/vi/dQw4w9WgXcQ/hqdefault.jpg".into(),
    }]);
    assert!(rt.ctx.youtube.playback_state().up_next.is_empty());

    // 11b. MusicService: provider="youtube", unverified TrackMemoryCache, and bedtime music toggle.
    struct KidsTestResolver {
        base_url: String,
    }
    #[async_trait::async_trait]
    impl YouTubeAudioStreamResolver for KidsTestResolver {
        async fn resolve_audio_stream(&self, video_id: &str) -> Result<ResolvedAudioStream, String> {
            Ok(ResolvedAudioStream {
                audio_url: format!("{}/audio/{video_id}", self.base_url),
                mime: Some("audio/ogg".into()),
                duration_secs: Some(185),
                user_agent: None,
                loudness_gain_milli: 1000,
            })
        }
    }
    rt.ctx
        .music
        .attach_youtube_audio_resolver(Arc::new(KidsTestResolver {
            base_url: yt_srv.base_url(),
        }));
    rt.ctx.music.attach_local_play_request_hook(Arc::new(|_| Ok(())));

    let now_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let cache = rt.ctx.music.track_cache().expect("TrackMemoryCache");
    cache
        .record_play(
            "warm acoustic",
            &MusicTrack {
                track_id: "qkChillBeats01".into(),
                provider_id: "youtube_music".into(),
                provider_kind: MusicProviderKind::YouTubeMusic,
                title: "Warm Acoustic Chill Beats".into(),
                artist: "Evening Studio".into(),
                channel_id: None,
                album: None,
                duration_ms: Some(195_000),
                cover_url: None,
                play_uri: "https://music.youtube.com/watch?v=qkChillBeats01".into(),
            },
            now_epoch,
        )
        .unwrap();
    cache
        .record_play(
            "five little ducks",
            &MusicTrack {
                track_id: "qkDuckSng01".into(),
                provider_id: "youtube_music".into(),
                provider_kind: MusicProviderKind::YouTubeMusic,
                title: "Five Little Ducks".into(),
                artist: "Little Pond Music".into(),
                channel_id: Some("UCQuackFixture0000000002".into()),
                album: None,
                duration_ms: Some(185_000),
                cover_url: None,
                play_uri: "https://music.youtube.com/watch?v=qkDuckSng01".into(),
            },
            now_epoch,
        )
        .unwrap();

    // Unallowlisted provider="youtube" and unverified cached TrackMemoryCache entry both fail closed.
    let blocked_yt_music_provider = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "music.play",
            json!({ "query": "Cozy Kitchen Jazz", "provider": "youtube" }),
        )
        .await;
    assert!(!blocked_yt_music_provider.ok);

    let blocked_unverified_cache = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "music.play",
            json!({ "query": "warm acoustic", "provider": "youtube_music" }),
        )
        .await;
    assert!(!blocked_unverified_cache.ok);

    // During bedtime (21:00): allow_music_during_bedtime=false blocks even allowlisted cached music.
    clock_hour.store(21, Ordering::Release);
    let bedtime_music_blocked = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "music.play",
            json!({ "query": "five little ducks", "provider": "youtube_music" }),
        )
        .await;
    assert!(!bedtime_music_blocked.ok, "bedtime with music disabled must block cached allowlisted track");
    let bedtime_yt_blocked = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "music.play",
            json!({ "query": "five little ducks", "provider": "youtube" }),
        )
        .await;
    assert!(!bedtime_yt_blocked.ok);

    // Flip allow_music_during_bedtime=true -> allowlisted music audio succeeds while video stays blocked.
    rt.ctx
        .youtube_policy
        .apply_owner_update(YouTubePolicyUpdate {
            room: Some(RoomYouTubePolicy {
                kids_mode_enabled: true,
                daily_limit_mins: 1,
                bedtime_start_hour: 20,
                bedtime_end_hour: 7,
                allow_music_during_bedtime: true,
                block_external_receivers_in_kids_mode: true,
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
    let bedtime_music_allowed = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "music.play",
            json!({ "query": "five little ducks", "provider": "youtube_music" }),
        )
        .await;
    assert!(
        bedtime_music_allowed.ok,
        "bedtime with allow_music_during_bedtime=true must allow allowlisted music audio: {:?}",
        bedtime_music_allowed.output
    );
    let bedtime_video_still_blocked = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "music.play",
            json!({ "query": "five little ducks", "provider": "youtube" }),
        )
        .await;
    assert!(!bedtime_video_still_blocked.ok);

    // 11c. Even explicitly scoped CallerPrincipal::ExternalMcp cannot bypass Kids Mode.
    rt.ctx
        .set_mcp_scope(quack_agent::McpClientScope::with_domains(["youtube", "music"]));
    clock_hour.store(14, Ordering::Release);
    for (tool, args) in [
        ("youtube.play", json!({ "video_id": "dQw4w9WgXcQ" })),
        ("music.play", json!({ "query": "Cozy Kitchen Jazz", "provider": "youtube_music" })),
        ("music.play", json!({ "query": "Cozy Kitchen Jazz", "provider": "youtube" })),
    ] {
        let res = rt.invoke(CallerPrincipal::ExternalMcp, tool, args).await;
        assert!(!res.ok, "ExternalMcp {tool} must not bypass Kids Mode: {:?}", res.output);
    }

    // 11d. Monotonic daily watch-time budget cap + pre-NTP backwards clock immunity + next-day rollover.
    assert_eq!(rt.ctx.youtube_policy.record_monotonic_watch_secs(30, false), None);
    assert_eq!(rt.ctx.youtube_policy.snapshot().status.used_secs_today, 30);

    // Simulate pre-NTP cold boot (1970-01-01): usage MUST NOT reset.
    clock_year.store(1970, Ordering::Release);
    clock_ymd.store(1970_0101, Ordering::Release);
    assert_eq!(rt.ctx.youtube_policy.snapshot().status.used_secs_today, 30);

    clock_year.store(2026, Ordering::Release);
    clock_ymd.store(2026_1208, Ordering::Release);
    assert_eq!(
        rt.ctx.youtube_policy.record_monotonic_watch_secs(30, false).as_deref(),
        Some("daily_limit")
    );
    let at_cap = rt.ctx.youtube_policy.snapshot();
    assert_eq!(at_cap.status.used_secs_today, 60);
    assert_eq!(at_cap.status.remaining_secs_today, 0);
    let blocked_at_cap = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "youtube.play",
            json!({ "video_id": "qkDuckSng01" }),
        )
        .await;
    assert!(!blocked_at_cap.ok, "allowlisted video must block once daily watch cap is hit");

    // Forward next-day NTP-sane rollover resets daily cap cleanly.
    clock_ymd.store(2026_1209, Ordering::Release);
    assert_eq!(rt.ctx.youtube_policy.snapshot().status.used_secs_today, 0);
    let allowed_next_day = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "youtube.play",
            json!({ "video_id": "qkDuckSng01" }),
        )
        .await;
    assert!(
        allowed_next_day.ok,
        "next-day rollover must allow allowlisted video again: {:?}",
        allowed_next_day.output
    );

    // 11e. PinnedAudioCache: valid Ogg/Opus validation, 25 MiB per-file cap, and 80 MiB LRU cap.
    assert_eq!(MAX_PINNED_CACHE_BYTES, 80 * 1024 * 1024);
    assert_eq!(MAX_PINNED_FILE_BYTES, 25 * 1024 * 1024);

    let pinned_dir = TempDir::new().unwrap();
    let pinned = PinnedAudioCache::open(pinned_dir.path());

    // Reject non-Ogg containers, corrupt CRC-32, oversize > 25 MiB, and path traversal IDs.
    assert!(ensure_ogg_opus_bytes(b"RIFF\x24\x00\x00\x00WAVEfmt ").is_err());
    assert!(ensure_ogg_opus_bytes(b"ID3\x03\x00\x00\x00\x00\x00\x00").is_err());
    let valid_small = build_valid_ogg_opus_fixture(0, true);
    assert!(ensure_ogg_opus_bytes(&valid_small).is_ok());
    let mut bad_crc = valid_small.clone();
    let last_idx = bad_crc.len() - 1;
    bad_crc[last_idx] ^= 0xFF;
    assert!(ensure_ogg_opus_bytes(&bad_crc).is_err());
    assert!(
        pinned
            .pin_from_bytes("badOgg00001", "Bad", "Art", None, &bad_crc)
            .is_err()
    );
    assert!(pinned.resolve_local_ogg("../escape").is_none());
    assert!(pinned.unpin("../escape").is_err());
    let over_25mib = vec![0u8; MAX_PINNED_FILE_BYTES as usize + 1];
    assert!(
        pinned
            .pin_from_bytes("overCap0001", "Huge", "Art", None, &over_25mib)
            .is_err()
    );

    // Exercise actual 80 MiB total LRU eviction using 4 valid ~22.2 MiB Ogg/Opus fixtures.
    let big_ogg = build_valid_ogg_opus_fixture(340, true);
    assert!(
        (big_ogg.len() as u64) > 21 * 1024 * 1024
            && (big_ogg.len() as u64) < MAX_PINNED_FILE_BYTES,
        "expected ~22 MiB valid Ogg/Opus fixture, got {} bytes",
        big_ogg.len()
    );
    for (id, title) in [
        ("pinTrk00001", "Pin One"),
        ("pinTrk00002", "Pin Two"),
        ("pinTrk00003", "Pin Three"),
    ] {
        pinned
            .pin_from_bytes(id, title, "Quack", None, &big_ogg)
            .unwrap_or_else(|e| panic!("pin {id} failed: {e}"));
    }
    assert_eq!(pinned.list().len(), 3);
    assert!(pinned.total_bytes() <= MAX_PINNED_CACHE_BYTES);
    assert!(pinned.resolve_local_ogg("pinTrk00001").is_some());

    // 4th ~22.2 MiB track exceeds 80 MiB -> LRU evicts pinTrk00001 and enforces <= 80 MiB cap.
    pinned
        .pin_from_bytes("pinTrk00004", "Pin Four", "Quack", None, &big_ogg)
        .expect("pin 4th track must evict LRU track");
    assert_eq!(pinned.list().len(), 3);
    assert!(pinned.total_bytes() <= MAX_PINNED_CACHE_BYTES);
    assert!(pinned.resolve_local_ogg("pinTrk00001").is_none());
    assert!(!pinned.root_dir().join("pinTrk00001.ogg").exists());
    assert!(pinned.resolve_local_ogg("pinTrk00004").is_some());
}

#[test]
fn media_playback_e2e_frame_progression_detects_stalls_and_exempts_pause_startup_seek() {
    use quack::youtube_player::{PlaybackFrameWatchdog, YouTubePlayerEvent, parse_yt_event};

    // 1. Reproduce Kitchen's 218 -> 218 -> 218 -> 219 -> 219 -> 226 -> 252 active playback stall.
    let mut wd = PlaybackFrameWatchdog::default();
    let stall_samples = [
        (200u64, 25.0f64),
        (218, 17.0),
        (218, 0.0),
        (218, 0.0),
        (218, 0.0),
        (219, 1.0),
        (219, 0.0),
        (226, 6.7),
        (252, 25.8),
    ];
    let mut triggered_at = Vec::new();
    for (idx, (frames, fps)) in stall_samples.into_iter().enumerate() {
        if wd.observe(frames, fps, true, false, false) {
            triggered_at.push(idx);
        }
    }
    assert_eq!(
        wd.stall_count(),
        1,
        "sustained stagnant active playback must register exactly one stall event"
    );
    assert_eq!(triggered_at, vec![4], "3rd stagnant tick must declare stall");
    assert_eq!(wd.stalled_ticks(), 0, "25.8 fps recovery must clear stall streak");

    // 2. Negative controls: genuine pause, pre-first-frame startup, and measured seeking never
    //    falsely trigger a playback stall.
    let mut paused_wd = PlaybackFrameWatchdog::default();
    for (frames, fps) in [(200, 25.0), (218, 0.0), (218, 0.0), (218, 0.0), (218, 0.0)] {
        assert!(!paused_wd.observe(frames, fps, true, true, false));
    }
    assert_eq!(paused_wd.stall_count(), 0);

    // Two stagnant ticks before pause followed by reset on pause and one stagnant tick after
    // resume must NOT combine into a false 3-tick consecutive stall.
    let mut pause_reset_wd = PlaybackFrameWatchdog::default();
    assert!(!pause_reset_wd.observe(200, 25.0, true, false, false));
    assert!(!pause_reset_wd.observe(200, 0.0, true, false, false));
    assert!(!pause_reset_wd.observe(200, 0.0, true, false, false));
    assert_eq!(pause_reset_wd.stalled_ticks(), 2);
    pause_reset_wd.reset();
    assert!(!pause_reset_wd.observe(200, 0.0, true, false, false));
    assert_eq!(pause_reset_wd.stall_count(), 0);

    let mut startup_wd = PlaybackFrameWatchdog::default();
    for _ in 0..5 {
        assert!(!startup_wd.observe(0, 0.0, false, false, false));
    }
    assert_eq!(startup_wd.stall_count(), 0);

    let mut seek_wd = PlaybackFrameWatchdog::default();
    assert!(!seek_wd.observe(200, 25.0, true, false, false));
    for (frames, fps) in [(218, 0.0), (218, 0.0), (218, 0.0), (219, 1.0)] {
        assert!(!seek_wd.observe(frames, fps, true, false, true));
    }
    seek_wd.on_seek_done();
    for (frames, fps) in [(226, 6.7), (252, 25.8), (277, 25.0)] {
        assert!(!seek_wd.observe(frames, fps, true, false, false));
    }
    assert_eq!(seek_wd.stall_count(), 0);

    // 3. Verify wire parsing of `seeking` stats and `seek_done`.
    assert_eq!(
        parse_yt_event("@yt {\"event\":\"stats\",\"frames\":218,\"fps\":0.0,\"seeking\":true}"),
        Some(YouTubePlayerEvent::Stats {
            frames: 218,
            fps: 0.0,
            seeking: true,
        })
    );
    assert_eq!(
        parse_yt_event("@yt {\"event\":\"seek_done\",\"position\":125.0}"),
        Some(YouTubePlayerEvent::SeekDone {
            position_secs: 125.0,
        })
    );
}
