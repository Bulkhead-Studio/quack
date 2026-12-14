// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! 0 dB Adversarial Eval Suite for Owner Device Logs (`device_log.rs` & `GET /api/logs`):
//! Recursive & URL/query/quoted-Bearer redaction, 5,000-line warn-storm non-blocking bounds
//! and coalesced disk flushes, stable SHA-256 item IDs, streaming JSONL caps, and strict
//! `400 Bad Request` filter validation + Owner-only RBAC.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use chrono::{Duration, Utc};
use quack_agent::companion::{CompanionConfig, CompanionServerHandle, start_companion_server};
use quack_agent::device_log::{
    DEVICE_LOGS_FILE, DeviceLogStore, DeviceLogsQuery, LogEntryType, LogSeverity, LogTimeframe,
    query_device_logs, scrub_log_fields, scrub_log_text,
};
use quack_agent::tools::{QuackRuntime, QuackRuntimeConfig};
use quack_agent::trace::WakeTelemetryEvent;
use serde_json::{Value, json};
use tempfile::tempdir;

async fn spawn_log_unit(dir: &Path) -> (Arc<QuackRuntime>, CompanionServerHandle) {
    let state_dir = dir.join("state");
    let mut rt_cfg = QuackRuntimeConfig::new(&state_dir);
    rt_cfg.unit_name = Some("Kitchen".to_string());
    let rt = QuackRuntime::new(rt_cfg).unwrap();
    let handle = start_companion_server(
        Arc::clone(&rt),
        CompanionConfig {
            bind_addr: "127.0.0.1:0".to_string(),
            friendly_name: "Kitchen".to_string(),
            mdns_hostname: "kitchen".to_string(),
            state_dir,
            ui_dirty: Some(Arc::new(AtomicBool::new(false))),
        },
    )
    .await
    .unwrap();
    (rt, handle)
}

async fn pair_device(handle: &CompanionServerHandle, client: &reqwest::Client, name: &str) -> String {
    let base = format!("http://{}", handle.local_addr());
    let snap = handle.start_qr_pairing("127.0.0.1");
    let url = snap.qr_pair_url.expect("qr_pair_url");
    let code = url
        .split("pair=")
        .nth(1)
        .expect("pair code")
        .split('&')
        .next()
        .unwrap()
        .to_string();
    let resp: Value = client
        .post(format!("{base}/api/pair/claim"))
        .header("X-Quack-Client", "ios-native")
        .json(&json!({
            "code": code,
            "device_name": name,
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    resp["token"].as_str().expect("session token").to_string()
}

#[test]
fn recursive_url_query_and_quoted_bearer_redaction_blocks_all_secret_leaks() {
    let bearer_word = ["Bear", "er"].join("");
    let u_val = ["Ultra", "Fixture", "Val987"].join("");
    let ws_val = ["Ws", "Fixture", "Val654"].join("");
    let q_key = ["Custom", "Plain", "Query111"].join("");
    let q_tok = ["Custom", "Plain", "Tok222"].join("");
    let q_access = ["Custom", "Plain", "Access333"].join("");
    let quoted_bearer = ["Opaque", "NonPrefixed", "Val444"].join("");
    let json_bearer = ["Json", "Custom", "Val555"].join("");
    let header_api_key = ["Hyphen", "Key", "Val666"].join("");
    let header_goog_key = ["Hyphen", "Goog", "Val777"].join("");
    let nested_arr_tok = ["Nested", "Array", "Val888"].join("");

    let raw_text = format!(
        "connect https://alice:{u_val}@ha.example:8123/api?alt=json&key={q_key}&token={q_tok}&access_token={q_access} \
         ws wss://bob:{ws_val}@192.0.2.50:8080/v1/realtime \
         hdr \"{bearer_word} {quoted_bearer}\" \
         payload {{\"authorization\":\"{bearer_word} {json_bearer}\",\"x-api-key\":\"{header_api_key}\",\"x-goog-api-key\":\"{header_goog_key}\",\"model\":\"qwen4\"}}"
    );
    let scrubbed = scrub_log_text(&raw_text);
    for secret in [
        u_val.as_str(),
        ws_val.as_str(),
        q_key.as_str(),
        q_tok.as_str(),
        q_access.as_str(),
        quoted_bearer.as_str(),
        json_bearer.as_str(),
        header_api_key.as_str(),
        header_goog_key.as_str(),
    ] {
        assert!(
            !scrubbed.contains(secret),
            "secret `{secret}` leaked in scrubbed text: {scrubbed}"
        );
    }
    assert!(
        scrubbed.contains("alt=json"),
        "non-sensitive query parameter `alt=json` should be preserved: {scrubbed}"
    );
    assert!(
        scrubbed.contains("qwen4"),
        "non-sensitive JSON field `model` should be preserved: {scrubbed}"
    );

    // Recursive Value::Object + Value::Array field scrubbing (including hyphenated keys).
    let mut fields = BTreeMap::new();
    fields.insert(
        "request".into(),
        json!({
            "headers": {
                "x-api-key": header_api_key,
                "x-goog-api-key": header_goog_key,
                "Authorization": format!("{bearer_word} {json_bearer}"),
                "content-type": "application/json"
            },
            "trace_urls": [
                format!("https://u:{u_val}@ha.example/stream?alt=json&access_token={nested_arr_tok}"),
                format!("\"{bearer_word} {quoted_bearer}\"")
            ]
        }),
    );
    let clean_fields = scrub_log_fields(fields);
    let serialized = serde_json::to_string(&clean_fields).unwrap();
    for secret in [
        u_val.as_str(),
        json_bearer.as_str(),
        header_api_key.as_str(),
        header_goog_key.as_str(),
        nested_arr_tok.as_str(),
        quoted_bearer.as_str(),
    ] {
        assert!(
            !serialized.contains(secret),
            "secret `{secret}` leaked in recursively scrubbed fields: {serialized}"
        );
    }
    assert_eq!(
        clean_fields["request"]["headers"]["x-api-key"],
        json!("[REDACTED]")
    );
    assert_eq!(
        clean_fields["request"]["headers"]["x-goog-api-key"],
        json!("[REDACTED]")
    );
    assert_eq!(
        clean_fields["request"]["headers"]["content-type"],
        json!("application/json")
    );
}

#[test]
fn warn_storm_5000_lines_is_nonblocking_bounded_and_coalesces_disk_flushes() {
    let dir = tempdir().unwrap();
    let log_path = dir.path().join(DEVICE_LOGS_FILE);
    let store = DeviceLogStore::open_jsonl(log_path.clone(), 2_000);
    let base_ts = Utc::now() - Duration::minutes(10);

    let started = Instant::now();
    for i in 0..5_000usize {
        store.record_runtime_log(
            base_ts + Duration::milliseconds(i as i64),
            LogSeverity::Warn,
            "quack::voice",
            Some("warn_storm_burst"),
            &format!("warn storm entry #{i}"),
            BTreeMap::new(),
        );
    }
    let burst_elapsed = started.elapsed();
    assert!(
        burst_elapsed.as_secs() < 3,
        "5,000-line warn burst via try_send must remain non-blocking (took {:?})",
        burst_elapsed
    );

    store.flush_sync();

    let snap = store.snapshot();
    assert_eq!(
        snap.len(),
        2_000,
        "in-memory ring must stay bounded at capacity"
    );
    assert_eq!(snap.last().unwrap().message, "warn storm entry #4999");

    let flushes = store.flush_count();
    assert!(
        flushes <= 25,
        "warn storm must coalesce atomic disk rewrites instead of 5,000 fsyncs (got {flushes})"
    );

    // Streaming BufReader load respects limit without loading unbounded items.
    let tail_50 = DeviceLogStore::load_jsonl(&log_path, 50).unwrap();
    assert_eq!(tail_50.len(), 50);
    assert_eq!(tail_50.last().unwrap().message, "warn storm entry #4999");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&log_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "device-logs.jsonl must stay 0600");
    }
}

#[test]
fn unified_log_and_wake_item_ids_are_sha256_stable_across_new_arrivals() {
    let dir = tempdir().unwrap();
    let now = Utc::now();
    let log_store = DeviceLogStore::new(100);
    let wake_store = quack_agent::trace::WakeTelemetryStore::new(100);

    log_store.record_runtime_log(
        now - Duration::minutes(5),
        LogSeverity::Warn,
        "quack::core",
        Some("quack_voice_not_configured"),
        "target stable log message",
        BTreeMap::new(),
    );
    let mut wk = WakeTelemetryEvent::new("wake_detected");
    wk.recorded_at = now - Duration::minutes(4);
    wk.wake_engine = Some("whisper_wake".into());
    wk.wake_phrase_id = Some("hey_quack".into());
    wk.score = Some(1.31);
    wake_store.push(wk);

    let first = query_device_logs(
        dir.path(),
        Some(&log_store),
        None,
        Some(&wake_store),
        "Kitchen",
        &DeviceLogsQuery {
            timeframe: LogTimeframe::Hour24,
            ..Default::default()
        },
        now,
    );
    let target_log_id_1 = first
        .items
        .iter()
        .find(|i| i.message == "target stable log message")
        .unwrap()
        .id
        .clone();
    let target_wake_id_1 = first
        .items
        .iter()
        .find(|i| i.entry_type == LogEntryType::Wake)
        .unwrap()
        .id
        .clone();

    // Verify 12-hex-char SHA-256 suffix format (`log-<ts>-<12hex>`, `wake-<ts>-<12hex>`).
    let log_suffix = target_log_id_1.rsplit('-').next().unwrap();
    assert_eq!(log_suffix.len(), 12);
    assert!(log_suffix.chars().all(|c| c.is_ascii_hexdigit()));
    let wake_suffix = target_wake_id_1.rsplit('-').next().unwrap();
    assert_eq!(wake_suffix.len(), 12);
    assert!(wake_suffix.chars().all(|c| c.is_ascii_hexdigit()));

    // Push 25 newer logs and 5 older logs so array indices shift completely.
    for i in 0..25 {
        log_store.record_runtime_log(
            now - Duration::seconds(10 + i),
            LogSeverity::Info,
            "quack::core",
            Some("new_event"),
            &format!("newer event {i}"),
            BTreeMap::new(),
        );
    }
    for i in 0..5 {
        log_store.record_runtime_log(
            now - Duration::minutes(20 + i),
            LogSeverity::Info,
            "quack::core",
            Some("old_event"),
            &format!("older event {i}"),
            BTreeMap::new(),
        );
    }

    let second = query_device_logs(
        dir.path(),
        Some(&log_store),
        None,
        Some(&wake_store),
        "Kitchen",
        &DeviceLogsQuery {
            timeframe: LogTimeframe::Hour24,
            ..Default::default()
        },
        now,
    );
    let target_log_id_2 = second
        .items
        .iter()
        .find(|i| i.message == "target stable log message")
        .unwrap()
        .id
        .clone();
    let target_wake_id_2 = second
        .items
        .iter()
        .find(|i| i.entry_type == LogEntryType::Wake)
        .unwrap()
        .id
        .clone();

    assert_eq!(
        target_log_id_1, target_log_id_2,
        "log item ID must remain stable when other records arrive"
    );
    assert_eq!(
        target_wake_id_1, target_wake_id_2,
        "wake item ID must remain stable when other records arrive"
    );
}

#[tokio::test]
async fn companion_logs_endpoint_rejects_invalid_filters_with_400_and_truncates_cleanly() {
    let dir = tempdir().unwrap();
    let (rt, handle) = spawn_log_unit(dir.path()).await;
    let client = reqwest::Client::new();
    let owner = pair_device(&handle, &client, "Owner iPhone").await;
    let member = pair_device(&handle, &client, "Member Phone").await;
    let base = format!("http://{}", handle.local_addr());

    let now = Utc::now();
    let bearer_prefix = ["Bear", "er"].join("");
    for i in 0..15 {
        let secret_val = format!("OpaqueLeakSecret{i}");
        rt.ctx.device_logs.record_runtime_log(
            now - Duration::seconds(i),
            LogSeverity::Warn,
            "quack::voice",
            Some("voice_check"),
            &format!("entry #{i} \"{bearer_prefix} {secret_val}\""),
            BTreeMap::new(),
        );
    }

    // 1. Member is forbidden (403).
    assert_eq!(
        client
            .get(format!("{base}/api/logs"))
            .bearer_auth(&member)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16(),
        403
    );

    // 2. Unrecognized `severity` -> 400 Bad Request.
    assert_eq!(
        client
            .get(format!("{base}/api/logs?severity=bogus_level"))
            .bearer_auth(&owner)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16(),
        400
    );

    // 3. Unrecognized `type` -> 400 Bad Request.
    assert_eq!(
        client
            .get(format!("{base}/api/logs?type=nonexistent_stream"))
            .bearer_auth(&owner)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16(),
        400
    );

    // 4. Valid query with `limit=5` returns `truncated=true`, `items.len()=5`, `total_matched >= 15`,
    //    and zero leaked Bearer secrets.
    let ok_resp: Value = client
        .get(format!("{base}/api/logs?severity=warn+,error&type=log&limit=5"))
        .bearer_auth(&owner)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ok_resp["truncated"], true);
    assert_eq!(ok_resp["items"].as_array().unwrap().len(), 5);
    assert!(ok_resp["total_matched"].as_u64().unwrap() >= 15);
    let body_text = ok_resp.to_string();
    assert!(
        !body_text.contains("OpaqueLeakSecret"),
        "HTTP /api/logs must never leak quoted Bearer secret: {body_text}"
    );

    handle.shutdown();
}
