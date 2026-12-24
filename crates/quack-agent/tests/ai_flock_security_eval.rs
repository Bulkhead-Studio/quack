// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! 0 dB Adversarial Eval Suite for Wave 2:
//! AI Config, SameHome Flock CRDT, System 2 Hot-Reload & Billing, SSRF DNS-Rebind Pinning,
//! Origin-Scoped Local Key Isolation, and Companion Owner/Member RBAC.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{SystemTime, UNIX_EPOCH};

use quack_agent::ai_auth_store::{
    FlockMergeOutcome, StoredAuthCredential, build_flock_snapshot, merge_flock_update,
    read_ai_auth_readonly, save_provider_credential,
};
use quack_agent::ai_config::{
    RuntimeAiConfig, RuntimeSystem2Config, System2RoleOverride, load_ai_config_readonly,
    update_ai_config,
};
use quack_agent::api_usage::{ApiUsageEvent, ApiUsageStore, TurnTokenUsage, UsageModality};
use quack_agent::backup::{
    BackupOptions, ensure_recovery_key, export_encrypted_backup, restore_encrypted_backup,
};
use quack_agent::companion::{CompanionConfig, CompanionServerHandle, start_companion_server};
use quack_agent::family_link::{
    AiAuthFlockRevision, AiAuthFlockUpdate, SyncScope, classify_state_file,
};
use quack_agent::security::{
    HttpSchemePolicy, SsrfError, SsrfPolicy, resolve_and_validate_ssrf_url_with_resolver,
};
use quack_agent::system2::{
    System2Config, System2Request, System2Role, System2Router, System2SourceConfig,
    provider_ssrf_policy,
};
use quack_agent::tools::{QuackRuntime, QuackRuntimeConfig};
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Mutex as AsyncMutex;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

async fn spawn_unit(
    dir: &Path,
    friendly_name: &str,
    mdns_hostname: &str,
    system2_base: Option<System2Config>,
) -> (Arc<QuackRuntime>, CompanionServerHandle) {
    let state_dir = dir.join("state");
    let mut rt_cfg = QuackRuntimeConfig::new(&state_dir);
    rt_cfg.unit_name = Some(friendly_name.to_string());
    rt_cfg.allow_loopback_link_http = true;
    if let Some(s2) = system2_base {
        rt_cfg.system2_config = s2;
    }
    let rt = QuackRuntime::new(rt_cfg).unwrap();
    let dirty = Arc::new(AtomicBool::new(false));
    let handle = start_companion_server(
        Arc::clone(&rt),
        CompanionConfig {
            bind_addr: "127.0.0.1:0".to_string(),
            friendly_name: friendly_name.to_string(),
            mdns_hostname: mdns_hostname.to_string(),
            state_dir,
            ui_dirty: Some(dirty),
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

fn read_outbound_token(state_dir: &Path, peer_unit_id: &str) -> String {
    let raw = std::fs::read_to_string(state_dir.join("linked-units.json")).unwrap();
    let val: Value = serde_json::from_str(&raw).unwrap();
    val["peers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["unit_id"].as_str() == Some(peer_unit_id))
        .and_then(|p| p["outbound_token"].as_str())
        .expect("outbound_token for peer")
        .to_string()
}

async fn link_units(
    client: &reqwest::Client,
    anchor: &CompanionServerHandle,
    owner_anchor: &str,
    peer: &CompanionServerHandle,
    owner_peer: &str,
    scope: &str,
) {
    let base_a = format!("http://{}", anchor.local_addr());
    let base_p = format!("http://{}", peer.local_addr());
    let invite: Value = client
        .post(format!("{base_a}/api/link/invite"))
        .bearer_auth(owner_anchor)
        .json(&json!({ "scope": scope }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let res = client
        .post(format!("{base_p}/api/link/join"))
        .bearer_auth(owner_peer)
        .json(&json!({
            "peer_url": base_a,
            "self_url": base_p,
            "scope": scope,
            "invite_code": invite["code"],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 200);
}

#[test]
fn flock_ai_config_only_update_never_wipes_existing_cloud_credentials() {
    let dir = tempdir().unwrap();
    let unit_a = uuid::Uuid::new_v4().to_string();
    let unit_b = uuid::Uuid::new_v4().to_string();

    let gemini_tok = ["AIza", "FlockSurviveTestKey0001"].join("");
    let codex_tok = ["acc", "codex", "survive", "0001"].join("-");
    let xai_tok = ["acc", "xai", "survive", "0001"].join("-");

    for (prov, cred) in [
        ("gemini", gemini_tok.as_str()),
        ("openai_codex", codex_tok.as_str()),
        ("xai_oauth", xai_tok.as_str()),
    ] {
        save_provider_credential(
            dir.path(),
            prov,
            StoredAuthCredential {
                credential: cred.to_string(),
                refresh_token: None,
                source: "saved".into(),
                updated_at: 100,
                ..Default::default()
            },
            Some(&unit_b),
        )
        .unwrap();
    }

    let newer_ms = now_ms() + 5_000;
    let rev = AiAuthFlockRevision {
        timestamp_ms: newer_ms,
        unit_id: unit_a,
    };
    let mut inc_cfg = RuntimeAiConfig::default();
    inc_cfg.local_server.base_url = "https://192.0.2.50:8080".into();
    inc_cfg.system2.preset = "local_server".into();
    inc_cfg.revision = Some(rev.clone());

    let ai_cfg_only_update = AiAuthFlockUpdate {
        revision: rev,
        providers: BTreeMap::new(),
        tombstones: BTreeMap::new(),
        voice_prefs_revision: None,
        voice_provider: None,
        codex_voice: None,
        xai_voice: None,
        ai_config: Some(inc_cfg),
    };

    let outcome = merge_flock_update(dir.path(), &ai_cfg_only_update).unwrap();
    assert_eq!(
        outcome,
        FlockMergeOutcome::Applied {
            voice_prefs_updated: false,
            ai_config_updated: true,
            applied_providers: 0,
        }
    );

    let after = read_ai_auth_readonly(dir.path()).unwrap();
    assert_eq!(
        after.providers.get("gemini").map(|c| c.credential.as_str()),
        Some(gemini_tok.as_str()),
        "ai_config-only Flock update must NEVER wipe gemini key"
    );
    assert_eq!(
        after
            .providers
            .get("openai_codex")
            .map(|c| c.credential.as_str()),
        Some(codex_tok.as_str()),
        "ai_config-only Flock update must NEVER wipe openai_codex OAuth"
    );
    assert_eq!(
        after
            .providers
            .get("xai_oauth")
            .map(|c| c.credential.as_str()),
        Some(xai_tok.as_str()),
        "ai_config-only Flock update must NEVER wipe xai_oauth"
    );
    assert!(
        after.tombstones.is_empty(),
        "ai_config-only Flock update must NOT insert disconnect tombstones"
    );
    assert_eq!(
        after.max_revision().map(|r| r.timestamp_ms),
        Some(newer_ms),
        "PersistedAiAuth::max_revision() must include ai_config.revision"
    );
    assert_eq!(
        load_ai_config_readonly(dir.path()).local_server.base_url,
        "https://192.0.2.50:8080"
    );
}

#[tokio::test]
async fn flock_stale_voice_provider_never_clobbers_peer_and_rejects_family_home_and_bad_payloads() {
    let dir_a = tempdir().unwrap();
    let dir_b = tempdir().unwrap();
    let dir_c = tempdir().unwrap();
    let (rt_a, a) = spawn_unit(dir_a.path(), "Kitchen", "kitchen", None).await;
    let (rt_b, b) = spawn_unit(dir_b.path(), "Living Room", "living", None).await;
    let (_rt_c, c) = spawn_unit(dir_c.path(), "Second Home", "second-home", None).await;
    let client = reqwest::Client::new();

    let owner_a = pair_device(&a, &client, "Owner Phone A").await;
    let owner_b = pair_device(&b, &client, "Owner Phone B").await;
    let owner_c = pair_device(&c, &client, "Owner Phone C").await;

    link_units(&client, &a, &owner_a, &b, &owner_b, "same_home").await;
    link_units(&client, &a, &owner_a, &c, &owner_c, "family_home").await;

    let base_a = format!("http://{}", a.local_addr());
    let base_b = format!("http://{}", b.local_addr());

    // Step 1: Unit A sets Home voice_provider = "gemini" (earlier voice_prefs_revision).
    assert_eq!(
        client
            .post(format!("{base_a}/api/ai/voice"))
            .bearer_auth(&owner_a)
            .json(&json!({ "voice_provider": "gemini", "skip_flock_broadcast": true }))
            .send()
            .await
            .unwrap()
            .status()
            .as_u16(),
        200
    );
    let snap_a_voice = build_flock_snapshot(
        &dir_a.path().join("state"),
        &rt_a.ctx.family_link.unit_id(),
        &rt_a.ctx.settings.get(),
    )
    .unwrap()
    .unwrap();
    let old_voice_rev = snap_a_voice.voice_prefs_revision.clone().unwrap();

    // Step 2: Unit B moves to a strictly newer voice_prefs_revision ("local_realtime").
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    assert_eq!(
        client
            .post(format!("{base_b}/api/ai/voice"))
            .bearer_auth(&owner_b)
            .json(&json!({ "voice_provider": "local_realtime", "skip_flock_broadcast": true }))
            .send()
            .await
            .unwrap()
            .status()
            .as_u16(),
        200
    );
    assert_eq!(rt_b.ctx.settings.get().voice_provider, "local_realtime");

    // Step 3: Unit A updates ONLY ai_config (newer timestamp) while still carrying its older
    // `voice_prefs_revision` ("gemini"). Pushing to Unit B MUST apply `ai_config` without
    // clobbering Unit B's newer `voice_provider = "local_realtime"`.
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    let new_cfg_ms = now_ms() + 1_000;
    let mut newer_cfg = RuntimeAiConfig::default();
    newer_cfg.local_server.base_url = "https://192.0.2.77:8080".into();
    newer_cfg.system2.preset = "local_server".into();
    newer_cfg.revision = Some(AiAuthFlockRevision {
        timestamp_ms: new_cfg_ms,
        unit_id: rt_a.ctx.family_link.unit_id(),
    });
    let update = AiAuthFlockUpdate {
        revision: newer_cfg.revision.clone().unwrap(),
        providers: BTreeMap::new(),
        tombstones: BTreeMap::new(),
        voice_prefs_revision: Some(old_voice_rev),
        voice_provider: Some("gemini".into()),
        codex_voice: None,
        xai_voice: None,
        ai_config: Some(newer_cfg),
    };

    // Grab the trusted SameHome peer token from A -> B.
    let same_home_token =
        read_outbound_token(&dir_a.path().join("state"), &rt_b.ctx.family_link.unit_id());
    let resp = client
        .post(format!("{base_b}/api/link/ai-auth"))
        .bearer_auth(&same_home_token)
        .json(&update)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    assert_eq!(
        load_ai_config_readonly(&dir_b.path().join("state"))
            .local_server
            .base_url,
        "https://192.0.2.77:8080"
    );
    assert_eq!(
        rt_b.ctx.settings.get().voice_provider,
        "local_realtime",
        "stale voice_provider in an ai_config update must NEVER clobber peer's newer voice_provider"
    );

    // Negative control 1: FamilyHome peer C receives 403 Forbidden on /api/link/ai-auth.
    let family_token =
        read_outbound_token(&dir_c.path().join("state"), &rt_a.ctx.family_link.unit_id());
    let family_res = client
        .post(format!("{base_a}/api/link/ai-auth"))
        .bearer_auth(&family_token)
        .json(&update)
        .send()
        .await
        .unwrap();
    assert_eq!(
        family_res.status().as_u16(),
        403,
        "FamilyHome peer must be rejected on /api/link/ai-auth"
    );

    // Negative control 2: Poisoned u64::MAX revision in ai_config -> 400.
    let mut poisoned_rev = update.clone();
    poisoned_rev.ai_config.as_mut().unwrap().revision = Some(AiAuthFlockRevision {
        timestamp_ms: u64::MAX,
        unit_id: rt_a.ctx.family_link.unit_id(),
    });
    let r_max = client
        .post(format!("{base_b}/api/link/ai-auth"))
        .bearer_auth(&same_home_token)
        .json(&poisoned_rev)
        .send()
        .await
        .unwrap();
    assert_eq!(r_max.status().as_u16(), 400);

    // Negative control 3: SSRF cloud-metadata URL inside synced ai_config -> 400.
    let mut poisoned_ssrf = update.clone();
    let imds_ip = Ipv4Addr::new(169, 254, 169, 254);
    poisoned_ssrf.ai_config.as_mut().unwrap().local_server.base_url =
        format!("http://{imds_ip}/latest/meta-data");
    let r_ssrf = client
        .post(format!("{base_b}/api/link/ai-auth"))
        .bearer_auth(&same_home_token)
        .json(&poisoned_ssrf)
        .send()
        .await
        .unwrap();
    assert_eq!(r_ssrf.status().as_u16(), 400);

    // Negative control 4: Non-empty `api_key_env` injection in synced ai_config -> 400.
    let mut poisoned_env = update.clone();
    poisoned_env
        .ai_config
        .as_mut()
        .unwrap()
        .local_realtime
        .api_key_env = "GEMINI_API_KEY".into();
    let r_env = client
        .post(format!("{base_b}/api/link/ai-auth"))
        .bearer_auth(&same_home_token)
        .json(&poisoned_env)
        .send()
        .await
        .unwrap();
    assert_eq!(r_env.status().as_u16(), 400);

    a.shutdown();
    b.shutdown();
    c.shutdown();
}

#[tokio::test]
async fn room_override_voice_provider_explicit_and_settings_patch_sync() {
    let dir = tempdir().unwrap();
    let (rt, handle) = spawn_unit(dir.path(), "Bedroom", "bedroom", None).await;
    let client = reqwest::Client::new();
    let owner = pair_device(&handle, &client, "Owner iPhone").await;
    let base = format!("http://{}", handle.local_addr());

    // Initially voice_provider_explicit is false.
    assert!(!rt.ctx.settings.get().voice_provider_explicit);

    // 1. Seed a shared ai-config.json revision first.
    let seed = update_ai_config(
        &dir.path().join("state"),
        Some(&rt.ctx.family_link.unit_id()),
        |cfg| {
            cfg.local_server.base_url = "https://orin.example:8080".into();
            cfg.local_realtime.enabled = true;
            Ok(())
        },
    )
    .unwrap();
    let seed_rev = seed.revision.clone();

    // 2. Room override toggle to `local_realtime` adds `"voice_provider"` to `home_overrides`
    //    and does NOT bump shared `ai-config.json` revision.
    let r1 = client
        .post(format!("{base}/api/ai/voice"))
        .bearer_auth(&owner)
        .json(&json!({
            "voice_provider": "local_realtime",
            "room_override": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r1.status().as_u16(), 200);
    let s1 = rt.ctx.settings.get();
    assert!(s1.voice_provider_explicit);
    assert!(s1.home_overrides.contains("voice_provider"));
    assert_eq!(
        load_ai_config_readonly(&dir.path().join("state")).revision,
        seed_rev,
        "room_override voice toggle must not bump shared ai-config.json revision"
    );

    // 3. Clearing room_override (`room_override: false`, `skip_flock_broadcast: true`) with `"auto"`
    //    clears `"voice_provider"` from `home_overrides`, keeps `voice_provider_explicit == true`,
    //    and strips any supplied `api_key_env` on runtime local_realtime config.
    let r2: Value = client
        .post(format!("{base}/api/ai/voice"))
        .bearer_auth(&owner)
        .json(&json!({
            "voice_provider": "auto",
            "room_override": false,
            "skip_flock_broadcast": true,
            "local_realtime": {
                "enabled": true,
                "use_shared_server": true,
                "api_key_env": "SHOULD_BE_STRIPPED_ENV"
            }
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let s2 = rt.ctx.settings.get();
    assert_eq!(s2.voice_provider, "auto");
    assert!(s2.voice_provider_explicit);
    assert!(!s2.home_overrides.contains("voice_provider"));
    assert!(
        load_ai_config_readonly(&dir.path().join("state"))
            .local_realtime
            .api_key_env
            .is_empty(),
        "runtime /api/ai/voice must strip api_key_env"
    );
    assert_eq!(
        r2["ai_config"]["voice_runtime"]["effective_voice_provider"],
        "local_realtime"
    );

    // 4. Owner `settings.patch` via POST /api/tool modifying `codex_voice` bumps voice_prefs_revision.
    let rev_before = read_ai_auth_readonly(&dir.path().join("state"))
        .unwrap()
        .voice_prefs_revision;
    let r3 = client
        .post(format!("{base}/api/tool"))
        .bearer_auth(&owner)
        .json(&json!({
            "tool": "settings.patch",
            "args": { "voice_provider": "auto", "codex_voice": "breeze" }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r3.status().as_u16(), 200);
    let rev_after = read_ai_auth_readonly(&dir.path().join("state"))
        .unwrap()
        .voice_prefs_revision;
    assert!(
        rev_after > rev_before,
        "Owner settings.patch modifying voice prefs must advance voice_prefs_revision"
    );

    handle.shutdown();
}

#[tokio::test]
async fn dns_rebind_ssrf_is_blocked_for_metadata_loopback_and_public_cleartext() {
    let lan_policy = provider_ssrf_policy(false, true, true);

    // 1. Hostname resolving to link-local cloud metadata IMDS -> blocked!
    let imds = resolve_and_validate_ssrf_url_with_resolver(
        "https://rebind.example/v1/models",
        lan_policy,
        |_host, port| async move {
            Ok(vec![SocketAddr::new(
                IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
                port,
            )])
        },
    )
    .await;
    assert!(matches!(imds, Err(SsrfError::Blocked(_))));

    // 2. Hostname resolving to loopback `127.0.0.1` when `allow_loopback = false` -> blocked!
    let lo = resolve_and_validate_ssrf_url_with_resolver(
        "https://rebind.example/v1/models",
        lan_policy,
        |_host, port| async move {
            Ok(vec![SocketAddr::new(
                IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)),
                port,
            )])
        },
    )
    .await;
    assert!(matches!(lo, Err(SsrfError::Blocked(_))));

    // 3. Plain `http://` mDNS hostname rebinding to a public WAN IP -> blocked!
    let mdns_url = format!("http://{}:8080/v1/models", ["orin", "local"].join("."));
    let wan_cleartext = resolve_and_validate_ssrf_url_with_resolver(
        &mdns_url,
        lan_policy,
        |_host, port| async move {
            Ok(vec![SocketAddr::new(
                IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
                port,
            )])
        },
    )
    .await;
    assert!(matches!(wan_cleartext, Err(SsrfError::Blocked(_))));

    // 4. Positive control: mDNS local host resolving to RFC1918 LAN IP -> allowed & pinned!
    let ok = resolve_and_validate_ssrf_url_with_resolver(
        &mdns_url,
        lan_policy,
        |_host, port| async move {
            Ok(vec![SocketAddr::new(
                IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50)),
                port,
            )])
        },
    )
    .await
    .unwrap();
    assert_eq!(ok.1.len(), 1);
    assert_eq!(ok.1[0].ip(), IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50)));

    // 5. Strict HTTPS-only policy rejects private LAN resolution too.
    let strict = SsrfPolicy {
        scheme: HttpSchemePolicy::HttpsOnly,
        allow_loopback: false,
        allow_private_lan: false,
        allow_cgnat: false,
        allow_query_or_fragment: false,
        block_local_tld: true,
        block_internal_tld: true,
        block_env_placeholders: true,
    };
    let strict_lan = resolve_and_validate_ssrf_url_with_resolver(
        "https://rebind.example/api",
        strict,
        |_host, port| async move {
            Ok(vec![SocketAddr::new(
                IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5)),
                port,
            )])
        },
    )
    .await;
    assert!(matches!(strict_lan, Err(SsrfError::Blocked(_))));
}

async fn spawn_header_capturing_mock(
    body_json: Value,
) -> (SocketAddr, Arc<AsyncMutex<Vec<Option<String>>>>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen_auth = Arc::new(AsyncMutex::new(Vec::new()));
    let seen_clone = Arc::clone(&seen_auth);
    let body_str = body_json.to_string();

    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let mut buf = [0u8; 8192];
            let Ok(n) = sock.read(&mut buf).await else {
                continue;
            };
            if n == 0 {
                continue;
            }
            let req = String::from_utf8_lossy(&buf[..n]);
            let auth = req
                .lines()
                .find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    k.eq_ignore_ascii_case("authorization")
                        .then(|| v.trim().to_string())
                });
            seen_clone.lock().await.push(auth);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body_str.len(),
                body_str
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });
    (addr, seen_auth, handle)
}

#[tokio::test]
async fn probe_and_system2_isolate_local_server_api_key_by_origin() {
    let dir = tempdir().unwrap();
    let (_rt, handle) = spawn_unit(dir.path(), "Office", "office", None).await;
    let client = reqwest::Client::new();
    let owner = pair_device(&handle, &client, "Owner iPhone").await;
    let base = format!("http://{}", handle.local_addr());

    let (trusted_addr, trusted_auths, srv1) = spawn_header_capturing_mock(json!({
        "object": "list",
        "data": [{ "id": "qwen4-35b-a3b", "meta": { "role": "chat" } }],
        "choices": [{ "message": { "content": "ok-trusted" } }]
    }))
    .await;
    let (other_addr, other_auths, srv2) = spawn_header_capturing_mock(json!({
        "object": "list",
        "data": [{ "id": "other-model", "meta": { "role": "chat" } }],
        "choices": [{ "message": { "content": "ok-other" } }]
    }))
    .await;

    let local_secret = ["orin", "origin", "bound", "secret", "98765"].join("_");
    assert_eq!(
        client
            .post(format!("{base}/api/ai/local-server"))
            .bearer_auth(&owner)
            .json(&json!({
                "base_url": format!("http://{trusted_addr}"),
                "api_key": local_secret,
                "allow_loopback": true,
                "allow_lan_http": true,
                "allow_tailscale": true
            }))
            .send()
            .await
            .unwrap()
            .status()
            .as_u16(),
        200
    );

    // 1. Probing the saved local server origin attaches the saved Bearer key on /v1/models.
    let probe_same: Value = client
        .post(format!("{base}/api/ai/probe"))
        .bearer_auth(&owner)
        .json(&json!({
            "base_url": format!("http://{trusted_addr}"),
            "allow_loopback": true
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(probe_same["ok"], true);
    let expected_hdr = format!("Bearer {local_secret}");
    assert!(
        trusted_auths
            .lock()
            .await
            .iter()
            .any(|h| h.as_deref() == Some(expected_hdr.as_str())),
        "matching origin probe should receive saved local_server key"
    );

    // 2. Probing a DIFFERENT origin (different port) MUST NOT receive the saved local_server key!
    let probe_other: Value = client
        .post(format!("{base}/api/ai/probe"))
        .bearer_auth(&owner)
        .json(&json!({
            "base_url": format!("http://{other_addr}"),
            "allow_loopback": true
        }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(probe_other["ok"], true);
    assert!(
        other_auths.lock().await.iter().all(Option::is_none),
        "non-matching origin probe must NEVER receive saved local_server key"
    );

    // 3. System 2 `custom_openai` targeting `other_addr` MUST NOT receive the saved local_server key!
    other_auths.lock().await.clear();
    let mut cfg = load_ai_config_readonly(&dir.path().join("state"));
    cfg.system2.preset = "custom_openai".into();
    cfg.system2.custom_base_url = format!("http://{other_addr}");
    cfg.system2.allow_loopback = true;
    let s2_cfg = cfg.build_effective_system2_config(
        &System2Config::default(),
        &dir.path().join("state"),
        "GEMINI_API_KEY",
    );
    let router = System2Router::from_config_with_state_dir(&s2_cfg, Some(&dir.path().join("state")))
        .unwrap();
    let resp = router
        .generate(&System2Request::new(System2Role::Reasoning, "hello"))
        .await
        .unwrap();
    assert_eq!(resp.text, "ok-other");
    assert!(
        other_auths.lock().await.iter().all(Option::is_none),
        "custom_openai on a different origin must NEVER receive saved local_server key"
    );

    srv1.abort();
    srv2.abort();
    handle.shutdown();
}

#[tokio::test]
async fn system2_preset_switch_role_overrides_gemini_disconnect_and_backup_roundtrip() {
    let dir = tempdir().unwrap();
    let static_s2 = System2Config {
        enabled: true,
        max_concurrent_jobs: 2,
        default_timeout_secs: 20,
        sources: vec![System2SourceConfig {
            id: "static-gemini".into(),
            kind: "gemini".into(),
            model: "gemini-3.8-flash".into(),
            base_url: None,
            api_key_env: Some("QUACK_EVAL_UNSET_GEMINI_KEY_999".into()),
            roles: vec![System2Role::Reasoning, System2Role::FastTemplate],
            priority: 10,
            timeout_secs: Some(20),
            enabled: true,
            ..Default::default()
        }],
    };
    let (_rt, handle) = spawn_unit(dir.path(), "Studio", "studio", Some(static_s2)).await;
    let client = reqwest::Client::new();
    let owner = pair_device(&handle, &client, "Owner iPhone").await;
    let base = format!("http://{}", handle.local_addr());

    // Connect Gemini & OpenAI keys.
    let fake_gemini = ["AIza", "SyEvalSystem2Key123456789"].join("");
    let fake_openai = ["sk", "eval", "openai", "key1234567890"].join("-");
    for (prov, key) in [("gemini", fake_gemini), ("openai", fake_openai)] {
        assert_eq!(
            client
                .post(format!("{base}/api/auth/provider"))
                .bearer_auth(&owner)
                .json(&json!({ "provider": prov, "api_key": key }))
                .send()
                .await
                .unwrap()
                .status()
                .as_u16(),
            200
        );
    }

    // 1. Set System 2 preset = "openai", model = "gpt-6-luna".
    let s2_openai: Value = client
        .post(format!("{base}/api/ai/system2"))
        .bearer_auth(&owner)
        .json(&RuntimeSystem2Config {
            preset: "openai".into(),
            model: "gpt-6-luna".into(),
            boards_override: System2RoleOverride {
                enabled: true,
                provider: String::new(),
                model: String::new(),
                base_url: String::new(),
            },
            ..Default::default()
        })
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(s2_openai["ai_config"]["system2"]["preset"], "openai");
    assert_eq!(s2_openai["ai_config"]["system2"]["model"], "gpt-6-luna");
    assert_eq!(
        s2_openai["ai_config"]["system2"]["boards_override"]["enabled"], false,
        "blank enabled role override must auto-normalize to enabled=false"
    );

    // 2. Saving local server with discovered_models.chat MUST NOT overwrite cloud `system2.model`
    //    when apply_preset does not switch System 2 to local!
    assert_eq!(
        client
            .post(format!("{base}/api/ai/local-server"))
            .bearer_auth(&owner)
            .json(&json!({
                "base_url": "https://192.0.2.50:8080",
                "discovered_models": { "chat": "qwen4-35b-a3b" }
            }))
            .send()
            .await
            .unwrap()
            .status()
            .as_u16(),
        200
    );
    assert_eq!(
        load_ai_config_readonly(&dir.path().join("state"))
            .system2
            .model,
        "gpt-6-luna"
    );

    // 3. Invalid preset returns 400 and does NOT corrupt ai-config.json on disk.
    let bad_preset = client
        .post(format!("{base}/api/ai/system2"))
        .bearer_auth(&owner)
        .json(&json!({ "preset": "not_a_real_preset" }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_preset.status().as_u16(), 400);
    assert_eq!(
        load_ai_config_readonly(&dir.path().join("state"))
            .system2
            .preset,
        "openai"
    );

    // 4. Switching preset from "openai" -> "gemini" with stale model ("gpt-6-luna" or "qwen4-35b-a3b")
    //    clears `system2.model` cleanly!
    let switched: Value = client
        .post(format!("{base}/api/ai/system2"))
        .bearer_auth(&owner)
        .json(&RuntimeSystem2Config {
            preset: "gemini".into(),
            model: "qwen4-35b-a3b".into(),
            ..Default::default()
        })
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(switched["ai_config"]["system2"]["preset"], "gemini");
    assert_eq!(switched["ai_config"]["system2"]["model"], "");

    // 5. Single-role override for boards (`openai`) does NOT suppress `auto-openai` for Reasoning.
    let mut ov_cfg = load_ai_config_readonly(&dir.path().join("state"));
    ov_cfg.system2.preset = "auto".into();
    ov_cfg.local_server.base_url.clear();
    ov_cfg.system2.boards_override = System2RoleOverride {
        enabled: true,
        provider: "openai".into(),
        model: "gpt-6-luna".into(),
        base_url: String::new(),
    };
    let effective_ov = ov_cfg.build_effective_system2_config(
        &System2Config::default(),
        &dir.path().join("state"),
        "QUACK_EVAL_UNSET_GEMINI_KEY_999",
    );
    assert!(effective_ov.sources.iter().any(|s| s.id == "s2-override-boards"));
    assert!(
        effective_ov.sources.iter().any(|s| s.id == "auto-openai"),
        "single-role boards override must NOT suppress full-role auto-openai fallback"
    );

    // 6. Disconnect Gemini -> System 2 hot-reload MUST NOT wedge on static `toml_base` Gemini source,
    //    and `POST /api/ai/system2` continues returning 200 OK with Gemini gone from active slots!
    assert_eq!(
        client
            .post(format!("{base}/api/auth/provider"))
            .bearer_auth(&owner)
            .json(&json!({ "provider": "gemini", "disconnect": true }))
            .send()
            .await
            .unwrap()
            .status()
            .as_u16(),
        200
    );
    let after_disc: Value = client
        .post(format!("{base}/api/ai/system2"))
        .bearer_auth(&owner)
        .json(&RuntimeSystem2Config {
            preset: "auto".into(),
            ..Default::default()
        })
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let active_ids: Vec<&str> = after_disc["ai_config"]["system2_active"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["id"].as_str())
        .collect();
    assert!(
        !active_ids.iter().any(|id| id.contains("gemini")),
        "disconnected Gemini must be removed from live System 2 active slots: {active_ids:?}"
    );
    assert!(
        active_ids.iter().any(|id| id.contains("openai")),
        "connected OpenAI fallback must remain live: {active_ids:?}"
    );

    // 7. Backup & SyncScope include `ai-config.json` as HouseholdShared.
    assert_eq!(classify_state_file("ai-config.json"), SyncScope::HouseholdShared);
    let state_dir = dir.path().join("state");
    let key = ensure_recovery_key(&state_dir).unwrap();
    let exported = export_encrypted_backup(&state_dir, &BackupOptions::default()).unwrap();
    let restore_dir = tempdir().unwrap();
    restore_encrypted_backup(restore_dir.path(), &exported.bytes, &key, None).unwrap();
    assert_eq!(
        load_ai_config_readonly(restore_dir.path())
            .local_server
            .base_url,
        "https://192.0.2.50:8080"
    );

    handle.shutdown();
}

#[tokio::test]
async fn member_rbac_redacts_state_and_blocks_usage_and_home_overrides() {
    let dir = tempdir().unwrap();
    let (rt, handle) = spawn_unit(dir.path(), "Kitchen", "kitchen", None).await;
    let client = reqwest::Client::new();
    let owner = pair_device(&handle, &client, "Owner iPhone").await;
    let member = pair_device(&handle, &client, "Kid iPad").await;
    let base = format!("http://{}", handle.local_addr());

    let fake_gemini = ["AIza", "SyMemberHiddenKey99999999"].join("");
    assert_eq!(
        client
            .post(format!("{base}/api/auth/provider"))
            .bearer_auth(&owner)
            .json(&json!({ "provider": "gemini", "api_key": fake_gemini }))
            .send()
            .await
            .unwrap()
            .status()
            .as_u16(),
        200
    );
    assert_eq!(
        client
            .post(format!("{base}/api/ai/local-server"))
            .bearer_auth(&owner)
            .json(&json!({ "base_url": "https://192.0.2.55:8080" }))
            .send()
            .await
            .unwrap()
            .status()
            .as_u16(),
        200
    );
    rt.ctx.api_usage.record(ApiUsageEvent::new(
        "gemini",
        "gemini-3.8-flash",
        UsageModality::Reasoning,
        TurnTokenUsage {
            input_tokens: 1_000,
            output_tokens: 200,
            ..Default::default()
        },
        1,
        0,
    ));

    // Member receives 403 on GET /api/usage and settings.patch `home_overrides`.
    assert_eq!(
        client
            .get(format!("{base}/api/usage"))
            .bearer_auth(&member)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16(),
        403
    );
    assert_eq!(
        client
            .post(format!("{base}/api/tool"))
            .bearer_auth(&member)
            .json(&json!({
                "tool": "settings.patch",
                "args": { "home_overrides": ["voice_provider"] }
            }))
            .send()
            .await
            .unwrap()
            .status()
            .as_u16(),
        403
    );

    // Member GET /api/state redacts ai_config, api_usage, and auth hints.
    let member_state: Value = client
        .get(format!("{base}/api/state"))
        .bearer_auth(&member)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(member_state["ai_config"].is_null());
    assert!(member_state["api_usage"].is_null());
    for p in member_state["auth"]["providers"].as_array().unwrap() {
        assert!(p["hint"].is_null(), "member auth hint must be redacted");
        assert!(p["source"].is_null(), "member auth source must be redacted");
    }

    // Positive control: Owner sees full state and 200 on GET /api/usage.
    assert_eq!(
        client
            .get(format!("{base}/api/usage"))
            .bearer_auth(&owner)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16(),
        200
    );
    let owner_state: Value = client
        .get(format!("{base}/api/state"))
        .bearer_auth(&owner)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        owner_state["ai_config"]["local_server"]["base_url"],
        "https://192.0.2.55:8080"
    );
    assert!(owner_state["api_usage"].is_object());

    handle.shutdown();
}

#[tokio::test]
async fn local_openai_system2_is_billed_at_zero_dollars_while_cloud_openai_is_billed() {
    let dir = tempdir().unwrap();
    let (mock_addr, _auths, srv) = spawn_header_capturing_mock(json!({
        "choices": [{ "message": { "content": "local answer" } }],
        "usage": { "prompt_tokens": 50000, "completion_tokens": 10000 }
    }))
    .await;

    let usage_store = Arc::new(ApiUsageStore::open(dir.path()).unwrap());
    let cfg = System2Config {
        enabled: true,
        max_concurrent_jobs: 2,
        default_timeout_secs: 15,
        sources: vec![System2SourceConfig {
            id: "s2-primary-local_server".into(),
            kind: "local_openai".into(),
            model: "qwen4-35b-a3b".into(),
            base_url: Some(format!("http://{mock_addr}")),
            api_key_env: None,
            roles: vec![System2Role::Reasoning],
            priority: 10,
            timeout_secs: Some(15),
            enabled: true,
            allow_loopback: true,
            allow_lan_http: true,
            allow_tailscale: true,
        }],
    };

    let router = System2Router::from_config_with_state_dir(&cfg, Some(dir.path()))
        .unwrap()
        .with_api_usage(Arc::clone(&usage_store));

    let resp = router
        .generate(&System2Request::new(System2Role::Reasoning, "summarize"))
        .await
        .unwrap();
    assert_eq!(resp.text, "local answer");

    let summary = usage_store.summary();
    assert_eq!(summary.month.turns, 1);
    assert_eq!(
        summary.month_cost_usd, 0.0,
        "local_openai System 2 calls must be billed at $0.00"
    );
    assert!(
        summary
            .models
            .iter()
            .any(|m| m.provider == "local_openai" && m.estimated_cost_usd == 0.0)
    );

    // Negative control: cloud OpenAI usage IS billed > $0.00.
    let cloud_cost = quack_agent::api_usage::estimate_event_cost_usd(&ApiUsageEvent::new(
        "openai",
        "gpt-6-luna",
        UsageModality::Reasoning,
        TurnTokenUsage {
            input_tokens: 50_000,
            output_tokens: 10_000,
            ..Default::default()
        },
        1,
        0,
    ));
    assert!(cloud_cost > 0.0, "cloud openai must have positive cost");

    srv.abort();
}

#[tokio::test]
async fn system2_preset_switch_preserves_hf_slash_model_for_local_server_and_clears_for_cloud() {
    let dir = tempdir().unwrap();
    let (_rt, handle) = spawn_unit(dir.path(), "Office", "office", None).await;
    let client = reqwest::Client::new();
    let owner = pair_device(&handle, &client, "Owner iPhone").await;
    let base = format!("http://{}", handle.local_addr());

    // Configure local server + OpenAI key so both presets pass validation.
    let (mock_addr, _auths, srv) = spawn_header_capturing_mock(json!({
        "object": "list",
        "data": [{ "id": "Qwen/Qwen2.5-14B-Instruct", "meta": { "role": "chat" } }]
    }))
    .await;
    assert_eq!(
        client
            .post(format!("{base}/api/ai/local-server"))
            .bearer_auth(&owner)
            .json(&json!({
                "base_url": format!("http://{mock_addr}"),
                "allow_loopback": true,
                "allow_lan_http": true,
                "allow_tailscale": true
            }))
            .send()
            .await
            .unwrap()
            .status()
            .as_u16(),
        200
    );
    let openai_key = ["sk", "proj", "preset", "test", "999"].join("-");
    assert_eq!(
        client
            .post(format!("{base}/api/auth/provider"))
            .bearer_auth(&owner)
            .json(&json!({
                "provider": "openai",
                "api_key": openai_key
            }))
            .send()
            .await
            .unwrap()
            .status()
            .as_u16(),
        200
    );

    // 1. Set preset=local_server with HuggingFace org/model ID -> MUST be preserved!
    assert_eq!(
        client
            .post(format!("{base}/api/ai/system2"))
            .bearer_auth(&owner)
            .json(&json!({
                "preset": "local_server",
                "model": "Qwen/Qwen2.5-14B-Instruct"
            }))
            .send()
            .await
            .unwrap()
            .status()
            .as_u16(),
        200
    );
    let st_local: Value = client
        .get(format!("{base}/api/state"))
        .bearer_auth(&owner)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        st_local["ai_config"]["system2"]["model"].as_str(),
        Some("Qwen/Qwen2.5-14B-Instruct"),
        "HuggingFace org/model must be preserved on local_server preset"
    );

    // 2. Switch preset to cloud `openai` (even if client re-sends stale slash model) -> MUST clear!
    assert_eq!(
        client
            .post(format!("{base}/api/ai/system2"))
            .bearer_auth(&owner)
            .json(&json!({
                "preset": "openai",
                "model": "Qwen/Qwen2.5-14B-Instruct"
            }))
            .send()
            .await
            .unwrap()
            .status()
            .as_u16(),
        200
    );
    let st_cloud: Value = client
        .get(format!("{base}/api/state"))
        .bearer_auth(&owner)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        st_cloud["ai_config"]["system2"]["model"].as_str(),
        Some(""),
        "switching to cloud openai preset must clear incompatible HuggingFace/OpenRouter slash model"
    );

    srv.abort();
}

#[tokio::test]
async fn mcp_ai_status_and_configure_reflect_across_companion_and_enforce_policy() {
    use quack_agent::events::QuackEvent;
    use quack_agent::mcp_server::handle_payload;
    use quack_agent::policy::CallerPrincipal;

    let dir = tempdir().unwrap();
    let (rt, handle) = spawn_unit(dir.path(), "Kitchen", "quack-kitchen", None).await;
    let state_dir = dir.path().join("state");
    let client = reqwest::Client::new();
    let base = format!("http://{}", handle.local_addr());
    let owner = pair_device(&handle, &client, "OwnerPhone").await;

    // 1. Policy gate: FamilyVoice, TouchUi, and FamilyPeer MUST NOT see or call ai.status / ai.configure.
    for principal in [
        CallerPrincipal::FamilyVoice,
        CallerPrincipal::TouchUi,
        CallerPrincipal::FamilyPeer,
    ] {
        let names: Vec<String> = rt
            .list_tools(principal)
            .into_iter()
            .map(|t| t.name().to_string())
            .collect();
        assert!(
            !names.iter().any(|n| n == "ai.status" || n == "ai.configure"),
            "{principal:?} must not list maintainer AI tools"
        );
        let denied_status = rt.invoke(principal, "ai.status", json!({})).await;
        assert!(!denied_status.ok, "{principal:?} must be denied ai.status");
        let denied_cfg = rt
            .invoke(principal, "ai.configure", json!({ "voice_provider": "auto" }))
            .await;
        assert!(!denied_cfg.ok, "{principal:?} must be denied ai.configure");
    }

    // 2. Seed a realistic mismatch: display is on openai_codex (not signed in locally),
    //    while Local AI Server (with a secret key that must never leak) IS configured.
    let synthetic_local_key = format!("{}-fixture-token-7890", "local");
    save_provider_credential(
        &state_dir,
        "local_server",
        StoredAuthCredential {
            credential: synthetic_local_key.clone(),
            refresh_token: None,
            source: "saved".to_string(),
            updated_at: 1_700_000_000,
            ..Default::default()
        },
        Some("unit-a"),
    )
    .unwrap();
    let lan_base = format!("http://{}:8080/v1", Ipv4Addr::new(192, 168, 1, 50));
    update_ai_config(&state_dir, Some("unit-a"), |cfg| {
        cfg.local_server.base_url = lan_base.clone();
        cfg.local_server.allow_lan_http = true;
        cfg.local_realtime.enabled = false;
        cfg.local_realtime.use_shared_server = true;
        Ok(())
    })
    .unwrap();
    rt.ctx
        .settings
        .patch(quack_agent::state::SettingsPatch {
            voice_provider: Some("openai_codex".to_string()),
            ..Default::default()
        })
        .unwrap();

    // 3. Default ReadOnly ExternalMcp is denied maintainer AI tools; explicitly scoped
    //    ExternalMcp + physical TouchUi hardware approval (or MaintainerCli) exposes and runs them.
    let ro_list = handle_payload(
        &rt,
        CallerPrincipal::ExternalMcp,
        &json!({ "jsonrpc": "2.0", "id": 0, "method": "tools/list", "params": {} }),
    )
    .await
    .unwrap();
    let ro_tools = ro_list["result"]["tools"].as_array().unwrap();
    assert!(!ro_tools.iter().any(|t| t["name"] == "ai.configure"));

    rt.ctx.set_mcp_scope(quack_agent::McpClientScope::with_tools([
        "ai.status",
        "ai.configure",
    ]));
    let list_resp = handle_payload(
        &rt,
        CallerPrincipal::ExternalMcp,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} }),
    )
    .await
    .unwrap();
    let listed_tools = list_resp["result"]["tools"].as_array().unwrap();
    assert!(listed_tools.iter().any(|t| t["name"] == "ai.status"));
    assert!(listed_tools.iter().any(|t| t["name"] == "ai.configure"));

    let status_resp = handle_payload(
        &rt,
        CallerPrincipal::ExternalMcp,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "ai.status", "arguments": {} }
        }),
    )
    .await
    .unwrap();
    assert_eq!(status_resp["result"]["isError"], json!(false));
    let status_text = status_resp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        !status_text.contains(&synthetic_local_key),
        "ai.status must never leak raw API keys"
    );
    let status_json: Value = serde_json::from_str(status_text).unwrap();
    assert_eq!(status_json["voice_provider"], "openai_codex");
    assert_eq!(status_json["voice_ready"], false);
    assert_eq!(
        status_json["voice_unready_reason"],
        "openai_codex_not_connected"
    );
    assert_eq!(status_json["following_home_voice"], true);
    assert_eq!(status_json["local_server"]["api_key_hint"], "...7890");

    // 4. Reject raw api_key, api_key_env, and SSRF IMDS URL on ai.configure without partial mutation.
    let imds_url = format!(
        "http://{}/latest/meta-data",
        Ipv4Addr::new(169, 254, 169, 254)
    );
    for bad_args in [
        json!({ "api_key": "never-accepted" }),
        json!({ "api_key_env": "SECRET_ENV" }),
        json!({ "local_server_url": imds_url }),
    ] {
        let bad = rt
            .invoke(CallerPrincipal::MaintainerCli, "ai.configure", bad_args)
            .await;
        assert!(!bad.ok, "unsafe ai.configure payload must be rejected");
    }

    // 5. Scoped ExternalMcp without hardware touch approval is gated (`touch_confirmation_required`),
    //    and succeeds once a TouchUi hardware approval token is granted.
    let unapproved_resp = handle_payload(
        &rt,
        CallerPrincipal::ExternalMcp,
        &json!({
            "jsonrpc": "2.0",
            "id": 30,
            "method": "tools/call",
            "params": {
                "name": "ai.configure",
                "arguments": {
                    "voice_provider": "local_realtime",
                    "room_override": true,
                    "confirmed": true
                }
            }
        }),
    )
    .await
    .unwrap();
    let unapproved_json: Value = serde_json::from_str(
        unapproved_resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(unapproved_json["status"], "touch_confirmation_required");

    let shared_rev_before = load_ai_config_readonly(&state_dir).revision.clone();
    let mut rx = rt.ctx.events.subscribe();
    let hw_tok1 = rt
        .ctx
        .grant_hardware_approval(
            quack_agent::ApprovalSource::TouchUi,
            "ai.configure",
            std::time::Duration::from_secs(60),
        )
        .unwrap();
    let cfg_resp = handle_payload(
        &rt,
        CallerPrincipal::ExternalMcp,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "ai.configure",
                "arguments": {
                    "voice_provider": "local_realtime",
                    "room_override": true,
                    "approval_token": hw_tok1
                }
            }
        }),
    )
    .await
    .unwrap();
    let cfg_json: Value =
        serde_json::from_str(cfg_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(cfg_json["voice_provider"], "local_realtime");
    assert_eq!(cfg_json["effective_voice_provider"], "local_realtime");
    assert_eq!(cfg_json["voice_ready"], true);
    assert_eq!(cfg_json["voice_unready_reason"], Value::Null);
    assert_eq!(cfg_json["following_home_voice"], false);
    assert_eq!(cfg_json["home_overrides"], json!(["voice_provider"]));
    assert_eq!(
        load_ai_config_readonly(&state_dir).revision,
        shared_rev_before,
        "room_override via MCP must NOT bump shared ai-config.json revision"
    );

    // Confirm ai_config_changed event fired.
    let ev = tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
        .await
        .expect("ai_config_changed event")
        .unwrap();
    assert!(matches!(
        ev.event,
        QuackEvent::Custom { ref topic, .. } if topic == "ai_config_changed"
    ));

    // Confirm GET /api/state (Web + iOS wire payload) immediately reflects the MCP edit!
    let web_state: Value = client
        .get(format!("{base}/api/state"))
        .bearer_auth(&owner)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        web_state["settings"]["settings"]["voice_provider"],
        "local_realtime"
    );
    assert_eq!(
        web_state["settings"]["settings"]["home_overrides"],
        json!(["voice_provider"])
    );
    assert_eq!(
        web_state["ai_config"]["voice_runtime"]["effective_voice_provider"],
        "local_realtime"
    );
    assert_eq!(web_state["ai_config"]["voice_runtime"]["voice_ready"], true);

    // 6. Follow Home AI again + switch System 2 to local_server via MCP -> clears override,
    //    bumps shared ai-config + voice_prefs_revision, and reloads System 2.
    let voice_rev_before = read_ai_auth_readonly(&state_dir).unwrap().voice_prefs_revision;
    let s2_rev_before = rt.ctx.system2.config_revision();
    let hw_tok2 = rt
        .ctx
        .grant_hardware_approval(
            quack_agent::ApprovalSource::OwnerCompanion,
            "ai.configure",
            std::time::Duration::from_secs(60),
        )
        .unwrap();
    let follow_res = rt
        .invoke(
            CallerPrincipal::ExternalMcp,
            "ai.configure",
            json!({
                "voice_provider": "auto",
                "room_override": false,
                "system2_preset": "local_server",
                "approval_token": hw_tok2
            }),
        )
        .await;
    assert!(follow_res.ok, "follow_res failed: {:?}", follow_res.output);
    let follow_json = follow_res.output;
    assert_eq!(follow_json["voice_provider"], "auto");
    assert_eq!(follow_json["following_home_voice"], true);
    assert_eq!(follow_json["home_overrides"], json!([]));
    assert_eq!(follow_json["voice_ready"], true);
    assert_eq!(follow_json["system2"]["preset"], "local_server");
    assert_ne!(load_ai_config_readonly(&state_dir).revision, shared_rev_before);
    assert!(read_ai_auth_readonly(&state_dir).unwrap().voice_prefs_revision > voice_rev_before);
    assert!(rt.ctx.system2.config_revision() > s2_rev_before);

    handle.shutdown();
}
