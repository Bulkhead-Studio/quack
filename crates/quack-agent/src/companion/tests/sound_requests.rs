// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2027 Guy Dahan

use super::*;
use crate::policy::CallerPrincipal;
use crate::sounds_pipeline::{encode_pcm16_wav, encode_solid_jpeg};
use base64::engine::general_purpose::STANDARD;

fn clip(n: u8) -> Value {
    let samples: Vec<i16> = (0..24_000)
        .map(|k| {
            if k % (10 + n as usize) == 0 {
                4000
            } else {
                -3000
            }
        })
        .collect();
    json!({"english":if n==1 {"Soft roar"} else {"Big roar"},
        "hebrew": if n==1 {"שאגה שקטה"} else {"שאגה גדולה"},
        "source":"elevenlabs","image_source":"import","subtype":false,
        "audio":STANDARD.encode(encode_pcm16_wav(&samples,24000,1)),
        "image":STANDARD.encode(encode_solid_jpeg(1280,800,[90,160,n*35],82).unwrap())})
}

#[tokio::test]
async fn sound_requests_owner_decides_then_publishes_only_verified_pairs_quietly() {
    let dir = tempdir().unwrap();
    let (rt, handle, dirty) = spawn_test_server(dir.path()).await;
    let client = reqwest::Client::new();
    let base = format!("http://{}/api/sounds", handle.local_addr());
    let owner = pair_via_qr(&handle, &client).await;
    let member = pair_via_qr(&handle, &client).await;
    for path in ["requests", "requests/decision", "publish"] {
        let url = format!("{base}/{path}");
        let call = || {
            if path == "requests" {
                client.get(&url)
            } else {
                client.post(&url).json(&json!({}))
            }
        };
        assert_eq!(call().send().await.unwrap().status(), 401);
        assert_eq!(
            call().bearer_auth(&member).send().await.unwrap().status(),
            403
        );
    }
    let play = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "sounds.play",
            json!({"subject":"dragon","lang":"he"}),
        )
        .await;
    assert_eq!(play.output["status"], "cache_miss");
    let pid = rt.ctx.sessions.current_presentation_id();
    let question = rt.ctx.sound_requests.prompt(pid).unwrap();
    assert!(!play.output.to_string().contains(&question.id.to_string()));
    let sent = rt
        .invoke(
            CallerPrincipal::TouchUi,
            "sounds.answer_request",
            json!({"offer":question.id.to_string(),"send":true}),
        )
        .await;
    assert_eq!(sent.output["status"], "requested", "{:?}", sent.output);
    let get = || client.get(format!("{base}/requests")).bearer_auth(&owner);
    let response = get().send().await.unwrap();
    assert_eq!(response.headers()["Cache-Control"], "no-store");
    let inbox: Value = response.json().await.unwrap();
    let request = &inbox["requests"][0];
    assert_eq!(request["name"], "dragon");
    let draft = uuid::Uuid::new_v4().to_string();
    let decide = |action: &str, id: Option<&str>| {
        client
            .post(format!("{base}/requests/decision"))
            .bearer_auth(&owner)
            .json(&json!({"action":action,"id":request["id"],"draft_id":id}))
    };
    let post = |data: &Value| {
        client
            .post(format!("{base}/publish"))
            .bearer_auth(&owner)
            .json(data)
    };
    let mut package = json!({"request_id":request["id"],"draft_id":draft,"english":"Dragon","hebrew":"דרקון",
        "name":"dragon","category":"fantasy","clips":[clip(1),clip(2)]});
    assert_eq!(post(&package).send().await.unwrap().status(), 409);
    assert_eq!(
        decide("decline", Some(&draft))
            .send()
            .await
            .unwrap()
            .status(),
        409
    );
    let bad = uuid::Uuid::nil().to_string();
    assert_eq!(
        decide("prepare", Some(&bad)).send().await.unwrap().status(),
        409
    );
    assert_eq!(
        decide("prepare", Some(&draft))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        decide("prepare", Some(&draft))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let other = uuid::Uuid::new_v4().to_string();
    assert_eq!(
        decide("prepare", Some(&other))
            .send()
            .await
            .unwrap()
            .status(),
        409
    );
    assert_eq!(
        decide("decline", Some(&other))
            .send()
            .await
            .unwrap()
            .status(),
        409
    );
    assert_eq!(decide("decline", None).send().await.unwrap().status(), 409);
    let mut partial = package.clone();
    partial["clips"].as_array_mut().unwrap().pop();
    assert_eq!(post(&partial).send().await.unwrap().status(), 422);
    let mut dup = package.clone();
    dup["clips"][1]["audio"] = package["clips"][0]["audio"].clone();
    assert_eq!(post(&dup).send().await.unwrap().status(), 422);
    let mut real = package.clone();
    real["category"] = json!("vehicles");
    assert_eq!(post(&real).send().await.unwrap().status(), 422);
    let mut unsafe_title = package.clone();
    unsafe_title["hebrew"] = json!("Dragon");
    assert_eq!(post(&unsafe_title).send().await.unwrap().status(), 422);
    assert!(rt.ctx.sounds.get_pack("dragon").is_none());
    dirty.store(false, Ordering::SeqCst);
    let response = post(&package).send().await.unwrap();
    let status = response.status();
    assert_eq!(status, 200, "{}", response.text().await.unwrap());
    assert!(dirty.load(Ordering::SeqCst));
    assert!(rt.ctx.sound_requests.list().unwrap().is_empty());
    assert!(rt.ctx.sounds.active().is_none());
    assert!(rt.ctx.jobs.list(None, None).jobs.is_empty());
    assert!(rt.ctx.sounds_pipeline.pop_ready_event().is_none());
    // Simulate losing the HTTP response and in-memory registration after the swap.
    rt.ctx.sounds.remove_pack("dragon");
    rt.ctx.pack_index.mark_evicted("dragon").unwrap();
    let retry: Value = post(&package).send().await.unwrap().json().await.unwrap();
    assert_eq!(rt.ctx.sounds.get_pack("dragon").unwrap().takes.len(), 2);
    assert!(
        rt.ctx
            .pack_index
            .get("dragon")
            .unwrap()
            .unwrap()
            .local_path
            .is_some()
    );
    assert_eq!(retry, json!({"ok":true,"installed":false}));
    assert_eq!(rt.ctx.sound_requests.diagnostics()["installed"], 1);
    package["clips"][0]["english"] = json!("Changed");
    assert_eq!(post(&package).send().await.unwrap().status(), 409);
    let root = rt.ctx.sounds_pipeline.installed_dir();
    assert!(
        crate::family_link::list_local_generated_sound_packs(&root)
            .unwrap()
            .is_empty()
    );
    let disk = crate::state::SoundPackEntry::from_pack_dir(&root.join("dragon")).unwrap();
    assert_eq!(disk.takes.len(), 2);
    assert_eq!(disk.title_for_lang("he"), "דרקון");
    let play = rt
        .invoke(
            CallerPrincipal::FamilyVoice,
            "sounds.play",
            json!({"subject":"דרקון","lang":"he"}),
        )
        .await;
    assert_eq!(play.output["status"], "playing", "{:?}", play.output);
    let first = rt.ctx.sounds.active().unwrap();
    for _ in 0..3 {
        let alt = rt
            .invoke(CallerPrincipal::TouchUi, "sounds.different", json!({}))
            .await;
        assert_eq!(alt.output["status"], "playing_alternate");
        let pres = rt.ctx.sounds.active().unwrap();
        assert_eq!(pres.title, "דרקון");
        assert_eq!(pres.image_index, pres.take_index);
        assert_eq!(pres.subtitle, disk.takes[pres.take_index].labels["he"]);
    }
    assert_ne!(first.take_id, rt.ctx.sounds.active().unwrap().take_id);
    handle.shutdown();
}

fn stock(root: &std::path::Path, id: &str, title: &str) -> std::path::PathBuf {
    let dir = root.join(id);
    std::fs::create_dir_all(&dir).unwrap();
    let original = clip(3);
    let mut thumbnail = std::io::Cursor::new(Vec::new());
    image::RgbImage::from_pixel(360, 225, image::Rgb([90, 160, 105]))
        .write_to(&mut thumbnail, image::ImageFormat::WebP)
        .unwrap();
    let bytes = thumbnail.into_inner();
    let hash = crate::security::sha256_hex(&bytes);
    std::fs::write(dir.join("thumb.webp"), bytes).unwrap();
    for (key, path) in [("audio", "original.wav"), ("image", "original.jpg")] {
        std::fs::write(
            dir.join(path),
            STANDARD.decode(original[key].as_str().unwrap()).unwrap(),
        )
        .unwrap();
    }
    std::fs::write(
        dir.join("pack.toml"),
        format!(
            r#"
schema_version = 2
canonical_id = "{id}"
pinned = true
category = "animals"
thumb = "thumb.webp"
thumb_sha256 = "{hash}"
[titles]
en = "{title}"
[[photos]]
file = "original.jpg"
author = "Stock contributor"
[[takes]]
file = "original.wav"
id = "stock-take"
source = "freesound"
source_url = "https://freesound.org/people/example/sounds/123/"
duration_ms = 1000
labels = {{ en = "Stock field note" }}
"#
        ),
    )
    .unwrap();
    dir
}

#[test]
fn wing_flapping_subject_localizes_even_with_a_descriptive_english_title() {
    let dir = tempdir().unwrap();
    let title = "Wing flapping by a bird in flight";
    let path = stock(dir.path(), "bird-in-flight", title).join("pack.toml");
    let original = std::fs::read_to_string(&path).unwrap();
    let manifest = format!("subject = \"wing flapping\"\n{original}");
    std::fs::write(&path, &manifest).unwrap();
    let index = crate::pack_index::PackIndex::open_in_memory().unwrap();
    let sounds = crate::state::SoundsCatalog::empty();
    assert_eq!(index.sync_disk_packs(dir.path(), &sounds).unwrap(), 1);
    for query in ["משק כנפיים", "נפנוף כנפיים"] {
        let hit = index
            .resolve_for_play_for_lang(query, None, Some("he"))
            .unwrap()
            .expect("find the recording by its Hebrew title or alias");
        let entry = sounds.get_pack(&hit.canonical_id).unwrap();
        assert_eq!(entry.title_for_lang("he"), "משק כנפיים");
        assert_eq!(entry.title_for_lang("en"), title);
    }
    assert_eq!(std::fs::read_to_string(path).unwrap(), manifest);
}

#[test]
fn legacy_wingbeat_without_translation_resolves_to_hebrew() {
    let dir = tempdir().unwrap();
    stock(dir.path(), "flap-of-wings", "Flap of wings");
    let index = crate::pack_index::PackIndex::open_in_memory().unwrap();
    let sounds = crate::state::SoundsCatalog::empty();
    assert_eq!(index.sync_disk_packs(dir.path(), &sounds).unwrap(), 1);
    let hit = index
        .resolve_for_play_for_lang("משק כנפיים", None, Some("he"))
        .unwrap()
        .unwrap();
    let entry = sounds.get_pack(&hit.canonical_id).unwrap();
    assert_eq!(entry.title_for_lang("he-IL"), "משק כנפיים");
    assert_eq!(entry.subtitle_for_take(0, "he"), "");
    assert_eq!(entry.title_for_lang("en"), "Flap of wings");
    assert_eq!(entry.subtitle_for_take(0, "en"), "Stock field note");
    let dir = stock(dir.path(), "toucan", "Toucan");
    let entry = crate::state::SoundPackEntry::from_pack_dir(&dir).unwrap();
    assert_eq!(entry.title_for_lang("he"), "טוקן");
    let file = dir.join("pack.toml");
    let local = std::fs::read_to_string(&file)
        .unwrap()
        .replace("[titles]", "[titles]\nhe = \"טוקן ענק\"");
    std::fs::write(file, local).unwrap();
    let entry = crate::state::SoundPackEntry::from_pack_dir(&dir).unwrap();
    assert_eq!(entry.title_for_lang("he"), "טוקן ענק");
}

#[tokio::test]
async fn reviewed_pairs_extend_stock_and_resolve_exact_hebrew_subtypes() {
    let dir = tempdir().unwrap();
    let (rt, handle, _) = spawn_test_server(dir.path()).await;
    let client = reqwest::Client::new();
    let owner = pair_via_qr(&handle, &client).await;
    let root = rt.ctx.sounds_pipeline.installed_dir();
    let bird = stock(&root, "bird", "Bird");
    let before = std::fs::read(bird.join("original.wav")).unwrap();
    let thumb = std::fs::read(bird.join("thumb.webp")).unwrap();
    rt.ctx
        .pack_index
        .sync_disk_packs(&root, &rt.ctx.sounds)
        .unwrap();
    let post = |data: &Value| {
        client
            .post(format!("http://{}/api/sounds/publish", handle.local_addr()))
            .bearer_auth(&owner)
            .json(data)
    };
    let mut pack = json!({"draft_id":uuid::Uuid::new_v4().to_string(), "pack_id":"bird",
        "name":"bird","english":"Bird","hebrew":"ציפור","category":"animals","clips":[clip(1),clip(2)]});
    let mut pretend = pack.clone();
    pretend["name"] = json!("helicopter");
    pretend["pack_id"] = json!("helicopter");
    pretend["category"] = json!("fantasy");
    assert_eq!(post(&pretend).send().await.unwrap().status(), 422);
    for (i, en, he) in [(0, "Crow", "עורב"), (1, "Owl", "ינשוף")] {
        let row = &mut pack["clips"][i];
        row["english"] = json!(en);
        row["hebrew"] = json!(he);
        row["subtype"] = json!(true);
        row["source"] = json!("import");
    }
    let mut banned = pack.clone();
    banned["clips"][0]["source"] = json!("freesound:724377");
    assert_eq!(post(&banned).send().await.unwrap().status(), 422);
    let mut reencoded = pack.clone();
    reencoded["clips"][0]["source"] = json!("freesound:123");
    let response = post(&reencoded).send().await.unwrap();
    assert_eq!(response.status(), 422);
    assert_eq!(
        response.json::<Value>().await.unwrap()["error"],
        "duplicate_clip"
    );
    let response = post(&pack).send().await.unwrap();
    assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
    let manifest = std::fs::read_to_string(bird.join("pack.toml")).unwrap();
    assert!(manifest.contains("Stock contributor"));
    assert_eq!(std::fs::read(bird.join("original.wav")).unwrap(), before);
    assert!(std::fs::read(bird.join("thumb.webp")).unwrap() == thumb);
    let missing_hash = manifest
        .lines()
        .filter(|l| !l.starts_with("thumb_sha256"))
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(bird.join("pack.toml"), missing_hash).unwrap();
    assert!(
        crate::sounds_pipeline::verify_staged_pack(&bird)
            .unwrap_err()
            .contains("thumbnail dimensions")
    );
    std::fs::write(bird.join("pack.toml"), manifest).unwrap();
    let entry = rt.ctx.sounds.get_pack("bird").unwrap();
    assert!(entry.pinned);
    assert_eq!(entry.takes.len(), 3);
    assert_eq!(entry.takes[0].id, "stock-take");
    assert_eq!(entry.subtitle_for_take(0, "he"), "");
    let mut named = 0;
    let mut generic = 0;
    for i in 0..9 {
        let (tool, args) = if i == 0 {
            ("sounds.play", json!({"subject":"bird","lang":"he"}))
        } else {
            ("sounds.different", json!({}))
        };
        let reply = rt.invoke(CallerPrincipal::TouchUi, tool, args).await;
        let pres = rt.ctx.sounds.active().unwrap();
        assert_eq!(pres.title, "ציפור", "{:?}", reply.output["status"]);
        assert_eq!(pres.take_index, pres.image_index);
        if let Some(name) = &pres.reviewed_title {
            assert_eq!(name, &pres.subtitle);
            assert!(matches!(name.as_str(), "עורב" | "ינשוף"));
            named += 1;
        } else if pres.take_index != 0 {
            generic += 1;
        }
    }
    assert!(named > 0 && generic > named);
    for (subject, lang, title) in [
        ("עורב", "he", "עורב"),
        ("Owl", "he", "ינשוף"),
        ("עורב", "en", "Crow"),
    ] {
        let play = rt
            .invoke(
                CallerPrincipal::FamilyVoice,
                "sounds.play",
                json!({"subject":subject,"lang":lang}),
            )
            .await;
        assert_eq!(play.output["status"], "playing");
        assert_eq!(play.output["matched_variant"], title);
        let first = rt.ctx.sounds.active().unwrap();
        assert_eq!(first.reviewed_title.as_deref(), Some(title));
        assert_eq!(first.take_index, first.image_index);
        assert_eq!(first.take_index, if subject == "Owl" { 2 } else { 1 });
        let replay = rt
            .invoke(CallerPrincipal::TouchUi, "sounds.replay", json!({}))
            .await;
        assert_eq!(replay.output["status"], "replaying");
        let repeated = rt.ctx.sounds.active().unwrap();
        assert_eq!(repeated.take_id, first.take_id);
        assert_eq!(repeated.visual_path, first.visual_path);
        assert_eq!(repeated.reviewed_title, first.reviewed_title);
        rt.ctx
            .pack_index
            .sync_disk_packs(&root, &rt.ctx.sounds)
            .unwrap();
    }
    // A valid JPEG with the right dimensions can still be the wrong bird.
    // Neither a lost acknowledgement nor archive verification may accept it.
    let photo = std::fs::read(&entry.images[1].path).unwrap();
    std::fs::copy(&entry.images[2].path, &entry.images[1].path).unwrap();
    assert!(crate::sounds_pipeline::verify_staged_pack(&bird).is_err());
    assert_eq!(post(&pack).send().await.unwrap().status(), 503);
    std::fs::write(&entry.images[1].path, photo).unwrap();
    let thumb = entry.images[2].thumb_path.as_ref().unwrap();
    let original = std::fs::read(thumb).unwrap();
    std::fs::write(thumb, b"truncated").unwrap();
    assert!(crate::sounds_pipeline::verify_staged_pack(&bird).is_err());
    std::fs::write(thumb, original).unwrap();
    assert!(crate::sounds_pipeline::verify_staged_pack(&bird).is_ok());
    std::fs::remove_file(&entry.images[1].path).unwrap();
    std::fs::remove_file(&entry.takes[2].path).unwrap();
    let safe = crate::state::SoundPackEntry::from_pack_dir(&bird).unwrap();
    assert_eq!(safe.takes.len(), 1);
    assert_eq!(safe.takes[0].id, "stock-take");
    assert_eq!(safe.images.len(), 1);
    // The release marker alone must never trigger a successful acknowledgement.
    assert_eq!(post(&pack).send().await.unwrap().status(), 503);
    handle.shutdown();
}

#[tokio::test]
async fn companion_sound_packages_install_in_a_second_room_without_an_origin() {
    let dir = tempdir().unwrap();
    let (rt, handle, _) = spawn_test_server(dir.path()).await;
    let client = reqwest::Client::new();
    let owner = pair_via_qr(&handle, &client).await;
    for (name, title, he, category) in [
        ("dragon", "Dragon", "דרקון", "fantasy"),
        ("helicopter", "Helicopter", "מסוק", "vehicles"),
    ] {
        // On a Mac + Linux interop run, consume the actual JSON bytes from
        // SoundMediaTests.batch. The regular offline gate needs no Apple SDK.
        let wire = if let Some(root) = std::env::var_os("QUACK_SOUND_WIRE_DIR") {
            std::fs::read(std::path::Path::new(&root).join(format!("{name}.json"))).unwrap()
        } else {
            let mut clips = vec![clip(1), clip(2), clip(3)];
            if category == "vehicles" {
                for (i, pair) in clips.iter_mut().enumerate() {
                    pair["source"] = json!(format!("freesound:{}", 5 + i));
                }
            }
            serde_json::to_vec(&json!({"draft_id":uuid::Uuid::new_v4().to_string(),
                "name":name, "english":title, "hebrew":he, "category":category, "clips":clips}))
            .unwrap()
        };
        let payload: Value = serde_json::from_slice(&wire).unwrap();
        assert!(payload.get("request_id").is_none());
        for first in [true, false] {
            let response = client
                .post(format!("http://{}/api/sounds/publish", handle.local_addr()))
                .bearer_auth(&owner)
                .header("Content-Type", "application/json")
                .body(wire.clone())
                .send()
                .await
                .unwrap();
            let status = response.status();
            let ack: Value = response.json().await.unwrap();
            assert_eq!(status, 200, "{name} rejected: {ack}");
            assert_eq!(ack, json!({"ok":true, "installed":first}));
        }
        let entry = rt.ctx.sounds.get_pack(name).unwrap();
        assert_eq!(entry.title_for_lang("he"), he);
        assert_eq!(entry.takes.len(), 3);
        assert_eq!(entry.images.len(), 3);
        for (i, take) in entry.takes.iter().enumerate() {
            assert_eq!(take.image_id.as_ref(), Some(&entry.images[i].id));
            assert_eq!(take.generated, category == "fantasy");
            assert_eq!(take.label_for_lang("he"), payload["clips"][i]["hebrew"]);
            assert_eq!(take.duration_ms, 1000);
            let audio = std::fs::read(&take.path).unwrap();
            assert_eq!(STANDARD.encode(audio), payload["clips"][i]["audio"]);
        }
    }
    assert_eq!(rt.ctx.sound_requests.diagnostics()["installed"], 2);
    assert!(rt.ctx.sounds.active().is_none());
    assert!(rt.ctx.sounds_pipeline.pop_ready_event().is_none());
    handle.shutdown();
}

#[tokio::test]
async fn reviewed_pairs_preserve_evicted_originals_when_adding_another_batch() {
    let dir = tempdir().unwrap();
    let mut cfg = QuackRuntimeConfig::new(dir.path().join("data"));
    let archive = dir.path().join("archive");
    cfg.archive_dir = Some(archive.clone());
    let rt = QuackRuntime::new(cfg).unwrap();
    let pipeline = &rt.ctx.sounds_pipeline;
    let pack = |n| {
        serde_json::from_value::<crate::sounds_pipeline::ReviewedPack>(
        json!({"draft_id": uuid::Uuid::new_v4().to_string(), "name":"dragon",
            "english":"Dragon", "hebrew":"דרקון", "category":"fantasy", "clips":[clip(n),clip(n+1)]})
    ).unwrap()
    };
    assert!(
        pipeline
            .install_reviewed(pack(1), vec![], vec![])
            .await
            .unwrap()
    );
    let old = rt.ctx.sounds.get_pack("dragon").unwrap();
    let original = std::fs::read(&old.takes[0].path).unwrap();
    let dest = pipeline.installed_dir().join("dragon");
    std::fs::remove_dir_all(&dest).unwrap();
    rt.ctx.pack_index.mark_evicted("dragon").unwrap();
    rt.ctx.sounds.remove_pack("dragon");
    assert!(
        pipeline
            .install_reviewed(pack(3), vec![], vec![])
            .await
            .unwrap()
    );
    assert_eq!(rt.ctx.sounds.get_pack("dragon").unwrap().takes.len(), 4);
    for dir in [archive.join("dragon"), dest] {
        let merged = crate::state::SoundPackEntry::from_pack_dir(&dir).unwrap();
        assert_eq!(merged.takes.len(), 4);
        assert_eq!(merged.takes[0].id, old.takes[0].id);
        assert!(std::fs::read(&merged.takes[0].path).unwrap() == original);
    }
}

#[tokio::test]
async fn reviewed_pairs_are_never_evicted_when_the_archive_is_off() {
    let dir = tempdir().unwrap();
    let mut cfg = QuackRuntimeConfig::new(dir.path().join("data"));
    cfg.pack_budget.installed_cap_bytes = 186_000;
    cfg.pack_budget.pinned_reserve_bytes = 0;
    let rt = QuackRuntime::new(cfg).unwrap();
    let pipeline = &rt.ctx.sounds_pipeline;
    let pack = |name, he| {
        serde_json::from_value::<crate::sounds_pipeline::ReviewedPack>(
            json!({"draft_id": uuid::Uuid::new_v4().to_string(), "name":name,
            "english":name, "hebrew":he, "category":"fantasy", "clips":[clip(1),clip(2)]}),
        )
        .unwrap()
    };
    assert!(
        pipeline
            .install_reviewed(pack("dragon", "דרקון"), vec![], vec![])
            .await
            .unwrap()
    );
    let second = pipeline
        .install_reviewed(pack("unicorn", "חד קרן"), vec![], vec![])
        .await;
    assert_eq!(second, Err("storage_unavailable"));
    assert!(rt.ctx.sounds.get_pack("unicorn").is_none());
    assert_eq!(rt.ctx.sounds.get_pack("dragon").unwrap().takes.len(), 2);
    assert!(
        crate::sounds_pipeline::verify_staged_pack(&pipeline.installed_dir().join("dragon"))
            .is_ok()
    );
}

#[tokio::test]
async fn reviewed_pairs_recover_after_full_cache_without_losing_the_only_good_copy() {
    let dir = tempdir().unwrap();
    let mut cfg = QuackRuntimeConfig::new(dir.path().join("data"));
    let archive = dir.path().join("archive");
    cfg.archive_dir = Some(archive.clone());
    cfg.pack_budget.installed_cap_bytes = 186_000;
    cfg.pack_budget.pinned_reserve_bytes = 0;
    let rt = QuackRuntime::new(cfg).unwrap();
    let pipeline = &rt.ctx.sounds_pipeline;
    let package = |name, hebrew| {
        json!({
            "draft_id":uuid::Uuid::new_v4().to_string(), "name":name, "english":name,
            "hebrew":hebrew, "category":"fantasy", "clips":[clip(1),clip(2)]
        })
    };
    let install = |body: &Value| {
        pipeline.install_reviewed(
            serde_json::from_value(body.clone()).unwrap(),
            vec![],
            vec![],
        )
    };
    let first = package("dragon", "דרקון");
    let next = package("unicorn", "חד קרן");
    assert_eq!(install(&first).await, Ok(true));
    let backup = crate::state::SoundPackEntry::from_pack_dir(&archive.join("dragon")).unwrap();
    let path = &backup.images[1].path;
    let bytes = std::fs::read(path).unwrap();
    std::fs::write(path, b"incomplete").unwrap();
    assert_eq!(install(&next).await, Err("storage_unavailable"));
    assert!(rt.ctx.sounds.get_pack("dragon").is_some());
    assert!(rt.ctx.pack_index.get("unicorn").unwrap().is_none());
    assert!(rt.ctx.sounds.get_pack("unicorn").is_none());

    // The approved package reached the archive but could not yet fit in
    // the local library. A different package must not replace that copy.
    assert_eq!(
        install(&package("unicorn", "חד קרן")).await,
        Err("storage_unavailable")
    );
    std::fs::write(path, bytes).unwrap();
    assert_eq!(install(&next).await, Ok(true));
    assert!(rt.ctx.sounds.get_pack("dragon").is_none());
    assert_eq!(rt.ctx.sounds.get_pack("unicorn").unwrap().takes.len(), 2);
    assert_eq!(install(&next).await, Ok(false));
    pipeline.rehydrate_from_archive("dragon").await.unwrap();
    assert_eq!(rt.ctx.sounds.get_pack("dragon").unwrap().takes.len(), 2);
}
