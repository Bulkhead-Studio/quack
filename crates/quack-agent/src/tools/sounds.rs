// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

use std::collections::BTreeMap;
use std::sync::Arc;

use adk_core::Tool;
use adk_tool::FunctionTool;
use serde_json::{Value, json};

use super::context::RuntimeContext;
use super::schema::{FunctionToolSchemaExt, SchemaFunctionTool, tool_err};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::Instant;

use chrono::Utc;

use crate::pack_index::normalize_exact_phrase;
use crate::sounds_pipeline::{CreatePackMetadata, ReadyPreference};
use crate::state::{FocusMode, SoundPackEntry, SoundsCatalog, normalize_lang_tag};

fn variant_image_indices(entry: &SoundPackEntry, label: &str) -> Vec<usize> {
    let want = normalize_exact_phrase(label);
    entry
        .images
        .iter()
        .enumerate()
        .filter_map(|(i, img)| {
            let have = img.variant_label.as_deref()?;
            (!want.is_empty() && !img.path.trim().is_empty() && normalize_exact_phrase(have) == want)
                .then_some(i)
        })
        .collect()
}

pub(super) fn live_variant_labels_csv(entry: &SoundPackEntry, strict_disk: bool) -> String {
    let mut seen = Vec::new();
    for img in &entry.images {
        let Some(lbl) = img.variant_label.as_deref().map(str::trim).filter(|s| !s.is_empty())
        else {
            continue;
        };
        let path = Path::new(&img.path);
        if img.path.trim().is_empty() || ((strict_disk || path.is_absolute()) && !path.is_file()) {
            continue;
        }
        if !seen.iter().any(|s: &String| s.eq_ignore_ascii_case(lbl)) {
            seen.push(lbl.to_string());
        }
    }
    seen.join(", ")
}

/// Mirror `pack_index.rs:resolve_for_play_for_lang`: a qualified pack (`qualifier: Some(...)`)
/// never hijacks an unqualified or differently-qualified request unless the query explicitly
/// names its canonical ID or `"<subject> <qualifier>"`.
fn catalog_entry_satisfies_unqualified_or_exact(entry: &SoundPackEntry, query: &str) -> bool {
    let Some(rq) = entry
        .qualifier
        .as_deref()
        .map(str::trim)
        .filter(|q| !q.is_empty())
    else {
        return true;
    };
    let query_slug = crate::state::normalize_subject(query);
    if !query_slug.is_empty() && entry.id == query_slug {
        return true;
    }
    let full = format!(
        "{} {}",
        normalize_exact_phrase(&entry.subject),
        normalize_exact_phrase(rq)
    );
    normalize_exact_phrase(query) == full
}

fn catalog_sound_request<'a>(
    sounds: &SoundsCatalog,
    subject: &'a str,
    qualifier: Option<&'a str>,
) -> Option<(SoundPackEntry, Option<&'a str>)> {
    let Some(q) = qualifier else {
        // Dedicated unqualified pack names and aliases always outrank a photo variant inside another pack.
        return sounds
            .find_pack(subject, None)
            .filter(|entry| catalog_entry_satisfies_unqualified_or_exact(entry, subject))
            .map(|entry| (entry, None))
            .or_else(|| {
                sounds
                    .find_pack_by_variant_label(subject)
                    .map(|(entry, _)| (entry, Some(subject)))
            });
    };
    let want = normalize_exact_phrase(q);
    if want.is_empty() {
        return None;
    }
    let norm_sub = crate::state::normalize_subject(subject);
    let matches_subject = |entry: &SoundPackEntry| {
        !norm_sub.is_empty()
            && (entry.id == norm_sub
                || crate::state::normalize_subject(&entry.subject) == norm_sub
                || crate::state::normalize_subject(&entry.title) == norm_sub
                || entry
                    .titles
                    .values()
                    .any(|t| crate::state::normalize_subject(t) == norm_sub))
    };
    // 1. Exact `(subject, q)` qualified pack (never short-circuiting on a differently-qualified pack).
    if let Some(entry) = sounds.find_pack(subject, Some(q)).filter(|e| {
        matches_subject(e)
            && e.qualifier
                .as_deref()
                .is_some_and(|v| normalize_exact_phrase(v) == want)
    }) {
        return Some((entry, None));
    }
    // 2. Unqualified dedicated pack matching `q` alone (e.g. `("chicken", Some("rooster"))` -> `rooster`).
    if let Some(entry) = sounds
        .find_pack(q, None)
        .filter(|e| catalog_entry_satisfies_unqualified_or_exact(e, q))
    {
        return Some((entry, None));
    }
    // 3. Dedicated pack matching compound `"subject q"` / `"q subject"` (unqualified or exact-qualified).
    let base = normalize_exact_phrase(subject);
    if !base.is_empty() {
        for phrase in [format!("{base} {want}"), format!("{want} {base}")] {
            if let Some(entry) = sounds
                .find_pack(&phrase, None)
                .filter(|e| catalog_entry_satisfies_unqualified_or_exact(e, &phrase))
            {
                return Some((entry, None));
            }
        }
    }
    // 4. Unqualified pack matching `subject` that carries a photo with `variant_label == q`.
    if let Some(entry) = sounds.find_pack(subject, None).filter(|e| {
        e.qualifier
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_none()
            && !variant_image_indices(e, q).is_empty()
    }) {
        return Some((entry, Some(q)));
    }
    None
}

pub(super) fn register(tools: &mut BTreeMap<String, Arc<dyn Tool>>, ctx: &Arc<RuntimeContext>) {
    let mut add = |tool: SchemaFunctionTool| {
        tools.insert(tool.name().to_string(), Arc::new(tool));
    };

    // 16. sounds.play (resolves through SQLite FTS5 Pack index with strict exact matching;
    //     re-hydrates archived evicted Packs; NEVER fabricates phantom entries for missing files)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "sounds.play",
            "Play a sound and full-bleed picture for a subject via strict exact Pack lookup (local cache first, archive re-hydration if evicted, frame-before-audio; returns candidates/cache_miss when missing unless auto_create is explicitly true).",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let subject = args
                        .get("subject")
                        .and_then(Value::as_str)
                        .ok_or_else(|| tool_err("sounds.play requires subject"))?;
                    let qualifier = args.get("qualifier").and_then(Value::as_str)
                        .map(str::trim).filter(|q| !q.is_empty());
                    let ambient_bed = args
                        .get("ambient_bed")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    let attach_ambient_bed = |c: &RuntimeContext,
                                              pres: &mut crate::state::ActiveSoundPresentation| {
                        if let Some(bed_query) = ambient_bed {
                            let night_mode = c.settings.get().focus_mode == FocusMode::Sleep;
                            let now_ms = Utc::now().timestamp_millis().max(0) as u64;
                            let pid = pres.presentation_id;
                            // Atomically check presentation ownership BEFORE stopping any existing
                            // ambient source so a cancelled Sound Pack never kills an independent stream.
                            if let Ok(Some(st)) = c.ambient.start_owned_if(
                                bed_query,
                                None,
                                night_mode,
                                now_ms,
                                Some(pid),
                                || c.sounds.is_active_presentation(pid),
                            ) {
                                if c.sounds.set_active_ambient_bed(pid, st.preset_id.clone()) {
                                    pres.ambient_bed = st.preset_id;
                                } else {
                                    let _ = c.ambient.stop_if_owner(pid);
                                }
                            }
                        }
                    };
                    let lang = args
                        .get("lang")
                        .and_then(Value::as_str)
                        .map(normalize_lang_tag)
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| c.locale().ui_language);
                    let auto_create = args
                        .get("auto_create")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let cur_app = c.settings.get().active_app;
                    let parent_surface = args
                        .get("parent_surface")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                        .unwrap_or_else(|| {
                            if cur_app == "sounds" {
                                "sounds".to_string()
                            } else {
                                "clock".to_string()
                            }
                        });
                    let strict_disk = c.strict_disk_packs();
                    let presentation_id = c.sessions.begin_presentation();
                    let now_ts = Utc::now().timestamp().max(0) as u64;

                    enum PlayEntryOutcome {
                        Played(Value),
                        VariantPhotoMissing { pack_id: String, live_labels: String },
                    }
                    let play_entry = |entry: SoundPackEntry, variant: Option<&str>, rehydrated: bool, fenced: bool|
                        -> Result<PlayEntryOutcome, String> {
                        // Keep the full gallery so the path, crop, provenance and image index
                        // all describe the same catalog photo. A stale label is not a bad pack.
                        let indices = variant.map(|label| {
                            let mut indices = variant_image_indices(&entry, label);
                            indices.retain(|&i| {
                                let path = Path::new(&entry.images[i].path);
                                (!strict_disk && !path.is_absolute()) || path.is_file()
                            });
                            indices
                        });
                        if indices.as_ref().is_some_and(Vec::is_empty) {
                            log::warn!(event = "sounds_variant_photo_missing"; "no matching photo");
                            return Ok(PlayEntryOutcome::VariantPhotoMissing {
                                pack_id: entry.id.clone(),
                                live_labels: live_variant_labels_csv(&entry, strict_disk),
                            });
                        }
                        let result = c.commit_sound_over_youtube_opt(true, || {
                            // Read the previous image under the same lock as the commit so
                            // concurrent repeats advance once each, including wraparound.
                            let forced = indices.as_ref().map(|matches| {
                                c.sounds.active().filter(|p| p.pack_id == entry.id)
                                    .and_then(|p| matches.iter().copied().find(|&i| i > p.image_index))
                                    .unwrap_or(matches[0])
                            });
                            c.sounds.play_pack_entry_with_image_if(
                                presentation_id, entry, &lang, &parent_surface, strict_disk, forced,
                                || !(rehydrated || fenced) || (c.sessions.current_presentation_id() == presentation_id
                                    && !c.media_stop_requested.load(Ordering::Acquire)),
                            )
                        })?;
                        let Some(mut pres) = result else {
                            return Ok(PlayEntryOutcome::Played(json!({
                                "status": "superseded", "cache_hit": false, "rehydrated": rehydrated,
                                "regenerated": false, "reply_lang": lang,
                            })));
                        };
                        attach_ambient_bed(&c, &mut pres);
                        if !rehydrated {
                            let _ = c.pack_index.mark_played(&pres.pack_id, now_ts);
                        }
                        let mut receipt = json!({
                            "status": "playing", "cache_hit": !rehydrated, "rehydrated": rehydrated,
                            "regenerated": false, "reply_lang": lang, "ambient_bed": pres.ambient_bed,
                        });
                        if variant.is_some() && let Some(label) = pres.variant_label.as_deref() {
                            log::info!(event = "sounds_variant_matched", image_index = pres.image_index;
                                "selected requested sound photo");
                            receipt["variant_matched"] = json!(true);
                            receipt["matched_variant"] = json!(label);
                            receipt["variant"] = json!(label);
                            // Keep `pres.title` and `pres.titles` as the localized pack subject
                            // (so Grok receipts preserve localized subjects and never suffer
                            // cross-script drift), emitting `lead_in` only when script-safe.
                            if crate::voice::spoken_variant_label_for_lang(label, &lang) {
                                receipt["lead_in"] = json!(crate::voice::format_sound_lead_in(
                                    label,
                                    Some(&lang)
                                ));
                            }
                        }
                        receipt["presentation"] = json!(pres);
                        Ok(PlayEntryOutcome::Played(receipt))
                    };

                    let mut awaited_async = false;
                    for _ in 0..8 {
                        if awaited_async
                            && (c.sessions.current_presentation_id() != presentation_id
                                || c.media_stop_requested.load(Ordering::Acquire))
                        {
                            return Ok(json!({
                                "status": "superseded",
                                "cache_hit": false,
                                "rehydrated": true,
                                "regenerated": false,
                                "reply_lang": lang,
                            }));
                        }
                        let index_hit = c.pack_index
                            .resolve_sound_request(subject, qualifier, Some(&lang))
                            .map_err(tool_err)?;
                        let Some(hit) = index_hit else {
                            break;
                        };
                        // Dedicated catalog-only packs still outrank an indexed photo variant in
                        // another pack (e.g. catalog `"border-collie"` over indexed `"dog"` photo).
                        if hit.matched_variant.is_some()
                            && let Some((cat_entry, None)) =
                                catalog_sound_request(&c.sounds, subject, qualifier)
                        {
                            let cat_id = cat_entry.id.clone();
                            match play_entry(cat_entry, None, false, awaited_async) {
                                Ok(PlayEntryOutcome::Played(receipt)) => return Ok(receipt),
                                Ok(PlayEntryOutcome::VariantPhotoMissing { .. }) => {}
                                Err(_) => {
                                    c.sounds.remove_pack(&cat_id);
                                }
                            }
                        }
                        if hit.local_cached {
                            // Prefer registered catalog entry, else load ONLY if real files exist on disk!
                            let entry = c.sounds.get_pack(&hit.canonical_id).or_else(|| {
                                hit.local_path
                                    .as_deref()
                                    .and_then(|p| SoundPackEntry::from_pack_dir(Path::new(p)).ok())
                                    .or_else(|| {
                                        SoundPackEntry::from_pack_dir(
                                            &c.sounds_pipeline.installed_dir().join(&hit.canonical_id),
                                        )
                                        .ok()
                                    })
                            });

                            if let Some(entry) = entry {
                                match play_entry(
                                    entry,
                                    hit.matched_variant.as_deref(),
                                    false,
                                    awaited_async,
                                ) {
                                    Ok(PlayEntryOutcome::Played(receipt)) => return Ok(receipt),
                                    Ok(PlayEntryOutcome::VariantPhotoMissing { pack_id, live_labels }) => {
                                        // Heal stale index labels from disk truth and retry so sibling
                                        // packs or full cache_miss/candidates/auto_create can run cleanly.
                                        let _ = c.pack_index.set_variant_labels(&pack_id, &live_labels);
                                        continue;
                                    }
                                    Err(_) => {
                                        // Stale/phantom entry missing media on disk — purge and fall through to cache_miss!
                                        c.sounds.remove_pack(&hit.canonical_id);
                                        let _ = c.pack_index.delete(&hit.canonical_id);
                                        break;
                                    }
                                }
                            } else {
                                // Phantom DB row not backed by real disk files — purge instead of fabricating bytes!
                                let _ = c.pack_index.delete(&hit.canonical_id);
                                break;
                            }
                        } else if hit.archived {
                            // Evicted from local 112 MiB hot cache (`local_path IS NULL`).
                            let rehydrate_res = c
                                .sounds_pipeline
                                .rehydrate_from_archive(&hit.canonical_id)
                                .await;
                            awaited_async = true;
                            if c.sessions.current_presentation_id() != presentation_id
                                || c.media_stop_requested.load(Ordering::Acquire)
                            {
                                return Ok(json!({
                                    "status": "superseded",
                                    "cache_hit": false,
                                    "rehydrated": true,
                                    "regenerated": false,
                                    "reply_lang": lang,
                                }));
                            }
                            match rehydrate_res {
                                Ok(manifest) => {
                                    let dest = c.sounds_pipeline.installed_dir().join(&manifest.id);
                                    let entry = c
                                        .sounds
                                        .get_pack(&manifest.id)
                                        .or_else(|| SoundPackEntry::from_pack_dir(&dest).ok());
                                    if let Some(entry) = entry {
                                        match play_entry(
                                            entry,
                                            hit.matched_variant.as_deref(),
                                            true,
                                            awaited_async,
                                        ) {
                                            Ok(PlayEntryOutcome::Played(receipt)) => return Ok(receipt),
                                            Ok(PlayEntryOutcome::VariantPhotoMissing { pack_id, live_labels }) => {
                                                let _ = c.pack_index.set_variant_labels(&pack_id, &live_labels);
                                                continue;
                                            }
                                            Err(_) => {}
                                        }
                                    }
                                    return Ok(json!({
                                        "status": "cache_miss",
                                        "cache_hit": false,
                                        "rehydrated": false,
                                        "rehydrate_unavailable": true,
                                        "evicted_from_local_cache": true,
                                        "canonical_id": hit.canonical_id,
                                        "subject": subject,
                                        "qualifier": qualifier,
                                        "reply_lang": lang,
                                        "presentation_id": presentation_id,
                                        "hint": "Call sounds.create to regenerate this Pack asynchronously."
                                    }));
                                }
                                Err(err) => {
                                    return Ok(json!({
                                        "status": "cache_miss",
                                        "cache_hit": false,
                                        "rehydrated": false,
                                        "rehydrate_unavailable": true,
                                        "evicted_from_local_cache": true,
                                        "canonical_id": hit.canonical_id,
                                        "subject": subject,
                                        "qualifier": qualifier,
                                        "reply_lang": lang,
                                        "presentation_id": presentation_id,
                                        "reason": err,
                                        "hint": "Call sounds.create to regenerate this Pack asynchronously."
                                    }));
                                }
                            }
                        } else {
                            // Evicted AND unarchived/offline -> fall back cleanly without regenerating automatically.
                            return Ok(json!({
                                "status": "cache_miss",
                                "cache_hit": false,
                                "rehydrated": false,
                                "rehydrate_unavailable": true,
                                "evicted_from_local_cache": true,
                                "canonical_id": hit.canonical_id,
                                "subject": subject,
                                "qualifier": qualifier,
                                "reply_lang": lang,
                                "presentation_id": presentation_id,
                                "hint": "Pack was evicted from hot cache with no archive available; call sounds.create to regenerate."
                            }));
                        }
                    }

                    // Catalog-only entries may not yet be indexed. Never accept
                    // find_pack's bare-subject fallback for an unknown qualifier.
                    if awaited_async
                        && (c.sessions.current_presentation_id() != presentation_id
                            || c.media_stop_requested.load(Ordering::Acquire))
                    {
                        return Ok(json!({
                            "status": "superseded",
                            "cache_hit": false,
                            "rehydrated": true,
                            "regenerated": false,
                            "reply_lang": lang,
                        }));
                    }
                    if let Some((entry, variant)) = catalog_sound_request(&c.sounds, subject, qualifier) {
                        let pack_id = entry.id.clone();
                        match play_entry(entry, variant, false, awaited_async) {
                            Ok(PlayEntryOutcome::Played(receipt)) => return Ok(receipt),
                            Ok(PlayEntryOutcome::VariantPhotoMissing { .. }) => {}
                            Err(_) => {
                                c.sounds.remove_pack(&pack_id);
                            }
                        }
                    }

                    // 3. Model-first disambiguation via <2 ms SQLite FTS5:
                    //    - Build top-12 structured `candidates` so the voice model decides semantically.
                    //    - If close title/subject/alias candidates exist (e.g. "truck" -> dump-truck,
                    //      fire-truck) and no qualifier was forced, return `ambiguous_miss` WITHOUT
                    //      wasteful blind generation so the model can immediately play or ask or create.
                    //    - If ZERO close candidates exist (e.g. "cat" when only "lion" exists, or
                    //      "baby elephant"), return `cache_miss` (auto-creating only when
                    //      `auto_create: true` is explicitly passed).
                    let search_q = match qualifier.map(str::trim).filter(|q| !q.is_empty()) {
                        Some(q) => format!("{subject} {q}"),
                        None => subject.to_string(),
                    };
                    let (close_hits, partial_token_only) = if qualifier.is_none() {
                        c.pack_index
                            .find_close_candidates_classified(subject, 12)
                            .unwrap_or_default()
                    } else {
                        (Vec::new(), false)
                    };
                    let fts_hits = c
                        .pack_index
                        .search(&search_q, 12)
                        .map(|r| r.matches)
                        .unwrap_or_default();
                    let mut combined_hits = close_hits.clone();
                    for h in fts_hits {
                        if !combined_hits.iter().any(|x| x.canonical_id == h.canonical_id) {
                            combined_hits.push(h);
                        }
                        if combined_hits.len() >= 12 {
                            break;
                        }
                    }
                    let candidates: Vec<Value> = combined_hits
                        .iter()
                        .map(|h| {
                            let mut entry = json!({
                                "id": h.canonical_id,
                                "category": h.category,
                                "title": h.title,
                                "custom": h.generated,
                                "variant_labels": h.variant_labels,
                            });
                            if partial_token_only
                                && close_hits.iter().any(|c| c.canonical_id == h.canonical_id)
                            {
                                entry["match"] = json!("partial_token");
                            }
                            entry
                        })
                        .collect();

                    if let Some((reason, likely_pack_id)) =
                        crate::sounds_pipeline::non_sound_subject_hint(subject, Some(&lang))
                    {
                        if let Some(pid) = likely_pack_id
                            && !combined_hits.iter().any(|h| h.canonical_id == pid)
                            && let Ok(Some(hit)) =
                                c.pack_index.resolve_sound_request(pid, None, Some(&lang))
                            && hit.local_cached
                        {
                            combined_hits.insert(0, hit);
                        }
                        let candidates: Vec<Value> = combined_hits
                            .iter()
                            .map(|h| {
                                json!({
                                    "id": h.canonical_id,
                                    "category": h.category,
                                    "title": h.title,
                                    "custom": h.generated,
                                    "variant_labels": h.variant_labels,
                                })
                            })
                            .collect();
                        return Ok(json!({
                            "status": "non_sound_subject",
                            "reason": reason,
                            "cache_hit": false,
                            "rehydrated": false,
                            "rehydrate_unavailable": false,
                            "subject": subject,
                            "qualifier": qualifier,
                            "reply_lang": lang,
                            "presentation_id": presentation_id,
                            "create_job": Value::Null,
                            "candidates": candidates,
                            "hint": "This subject does not make a real-world sound and may be a speech-recognition slip (for example Hebrew 'ספרה' when the speaker said 'פרה'/cow). Do NOT call sounds.create. If `candidates` lists the obviously intended animal or object, ask briefly if they meant it (or play it directly when clearly intended); otherwise tell them briefly that it doesn't make a sound."
                        }));
                    }

                    if !close_hits.is_empty() && qualifier.is_none() && !partial_token_only {
                        return Ok(json!({
                            "status": "ambiguous_miss",
                            "cache_hit": false,
                            "rehydrated": false,
                            "rehydrate_unavailable": false,
                            "subject": subject,
                            "qualifier": qualifier,
                            "reply_lang": lang,
                            "presentation_id": presentation_id,
                            "create_job": Value::Null,
                            "candidates": candidates,
                            "hint": "No exact pack matches this broad subject, but close installed packs appear in `candidates`. Decide directly: call `sounds(action=\"play\")` for the best matching candidate right away (or ask briefly which one), OR call `sounds(action=\"create\")` if they want a brand-new pack."
                        }));
                    }

                    // Clean cache miss (or partial single-word token overlap on a multi-word
                    // request): only enqueue background `sounds.create` when explicitly opted in
                    // via `auto_create: true`.
                    let create_job = if auto_create {
                        c.sounds_pipeline
                            .enqueue_create_with_metadata(
                                subject,
                                qualifier,
                                false,
                                CreatePackMetadata {
                                    lang: Some(lang.clone()),
                                    spoken_languages: c.locale().spoken_languages,
                                    ..Default::default()
                                },
                            )
                            .ok()
                            .map(|(rec, coalesced)| json!({ "job": rec, "coalesced": coalesced }))
                    } else {
                        None
                    };

                    // Keep compact available_packs alongside structured top-12 candidates for compatibility.
                    let mut available_packs: Vec<String> = c
                        .sounds
                        .list_packs()
                        .into_iter()
                        .map(|p| p.id)
                        .collect();
                    available_packs.sort();
                    available_packs.dedup();
                    available_packs.truncate(300);

                    let hint = if create_job.is_some() {
                        "Exact subject not installed; background creation is already queued in create_job. Review `candidates` (and `available_packs`): if one is genuinely similar, briefly say you don't have the requested sound yet and are creating it, explain why that installed pack is similar, and call sounds(action=\"play\") for it; otherwise say sit tight while you create it and you'll tell them when it's done."
                    } else if partial_token_only {
                        "Exact subject not installed; `candidates` matched only one word of the multi-word request (for example 'sea lion' matching 'lion' or 'tiger gate' matching 'tiger'). NEVER auto-play a different animal or sound — briefly ask whether they meant one of these candidates or wanted a new pack created."
                    } else {
                        "Exact subject not installed (auto_create is off by default). Do NOT auto-create on uncertain or garbled requests. Review `candidates` (and `available_packs`): if an installed pack matches or is likely what the speaker meant, play it or ask briefly. Only call sounds.create explicitly when the user clearly asked for a specific real-world sound that is missing from the library."
                    };
                    Ok(json!({
                        "status": "cache_miss",
                        "cache_hit": false,
                        "rehydrated": false,
                        "rehydrate_unavailable": false,
                        "subject": subject,
                        "qualifier": qualifier,
                        "reply_lang": lang,
                        "presentation_id": presentation_id,
                        "create_job": create_job,
                        "candidates": candidates,
                        "available_packs": available_packs,
                        "hint": hint
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "subject": { "type": "string", "description": "Animal, vehicle, or object (e.g. duck, cat, dump truck)." },
                "qualifier": { "type": "string", "description": "Optional exact breed or variation (e.g. Golden Retriever for dog, in a cave, underwater)." },
                "lang": { "type": "string", "description": "Optional language tag for localized display title (e.g. en, he, ru)." },
                "ambient_bed": { "type": "string", "description": "Optional continuous ambient soundscape layered under the sound at -10 dB (e.g. rain, ocean, fireplace, brown_noise)." },
                "parent_surface": { "type": "string", "description": "Origin surface to restore on sounds.close (e.g. sounds, clock)." },
                "auto_create": { "type": "boolean", "description": "Auto-enqueue background sounds.create on cache miss (default false)." }
            },
            "required": ["subject"]
        })));
    }

    // 16b. sounds.search (SQLite FTS5 keyword search + category/source/sort filters across EN/HE/RU)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "sounds.search",
            "Search or browse the SQLite FTS5 Sounds Pack library across English, Hebrew, and Russian aliases, subjects, categories, and tags (<2 ms).",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let query = args
                        .get("query")
                        .or_else(|| args.get("subject"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && *s != "*")
                        .map(String::from);
                    let category = args
                        .get("category")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("all"))
                        .map(String::from);
                    let sort = args
                        .get("sort")
                        .and_then(Value::as_str)
                        .map(crate::pack_index::PackSort::parse)
                        .unwrap_or(crate::pack_index::PackSort::PinnedFirst);
                    let source = args
                        .get("source")
                        .and_then(Value::as_str)
                        .map(crate::pack_index::PackSourceFilter::parse)
                        .unwrap_or(crate::pack_index::PackSourceFilter::All);
                    let limit = args
                        .get("limit")
                        .and_then(Value::as_u64)
                        .unwrap_or(20)
                        .clamp(1, 200) as usize;
                    if category.is_none()
                        && sort == crate::pack_index::PackSort::PinnedFirst
                        && source == crate::pack_index::PackSourceFilter::All
                        && let Some(ref q) = query
                        && let Some(cached) =
                            c.voice_prefetch.take_pack_hit(q, limit, Instant::now())
                    {
                        return Ok(serde_json::to_value(cached).unwrap());
                    }
                    let resp = c
                        .pack_index
                        .query_library(&crate::pack_index::PackLibraryQuery {
                            sort,
                            source,
                            category,
                            query,
                            limit: Some(limit),
                        })
                        .map_err(tool_err)?;
                    Ok(serde_json::to_value(resp).unwrap())
                }
            },
        )
        .with_read_only(true)
        .with_concurrency_safe(true)
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "query": { "type": "string", "description": "Keyword query in EN/HE/RU (e.g. duck, ברווז, утка, truck), or omit for library browse." },
                "category": { "type": "string", "description": "Optional category filter: animals, vehicles, instruments, nature, everyday, fantasy, scenes." },
                "sort": { "type": "string", "description": "Optional sort: latest_heard, alpha, most_played, newest, pinned_first." },
                "source": { "type": "string", "description": "Optional origin filter: all, custom, built_in, pinned." },
                "limit": { "type": "integer", "description": "Maximum matches to return (1..200)." }
            }
        })));
    }

    // 16c. sounds.pin (protect/unprotect favorite Packs from 112 MiB LRU eviction)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "sounds.pin",
            "Pin or unpin a Sounds Pack favorite so it stays prioritized in the Grid Library and protected from 112 MiB LRU eviction.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let canonical_id = args
                        .get("canonical_id")
                        .or_else(|| args.get("id"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| tool_err("sounds.pin requires canonical_id"))?;
                    let pinned = args
                        .get("pinned")
                        .and_then(Value::as_bool)
                        .ok_or_else(|| tool_err("sounds.pin requires boolean pinned"))?;
                    let updated = c
                        .sounds_pipeline
                        .set_pinned(canonical_id, pinned)
                        .map_err(tool_err)?;
                    Ok(json!({
                        "canonical_id": updated.canonical_id,
                        "pinned": updated.pinned,
                        "local_cached": updated.local_path.is_some(),
                        "thumb_path": updated.thumb_path,
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "canonical_id": { "type": "string", "description": "Canonical Pack ID (e.g. duck, frog)." },
                "pinned": { "type": "boolean", "description": "True to pin favorite, false to unpin." }
            },
            "required": ["canonical_id", "pinned"]
        })));
    }


    // 17. sounds.replay
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "sounds.replay",
            "Replay the exact same active sound take and visual.",
            move |_tctx, _args| {
                let c = c.clone();
                async move {
                    let presentation_id = c.sessions.begin_presentation();
                    let pres = c
                        .commit_sound_over_youtube(false, || c.sounds.replay(presentation_id))
                        .map_err(tool_err)?;
                    Ok(json!({
                        "status": "replaying",
                        "presentation": pres,
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {}
        })));
    }

    // 18. sounds.different
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "sounds.different",
            "Play a genuinely different (take, image) pair of the current Sound subject, or automatically enqueue a background sounds.create new-take job when only one take exists or force_new is true.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let force_new = args
                        .get("force_new")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let lang = args
                        .get("lang")
                        .and_then(Value::as_str)
                        .map(normalize_lang_tag)
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| c.locale().ui_language);
                    let presentation_id = c.sessions.begin_presentation();
                    let (pres, needs_create) = c
                        .commit_sound_over_youtube(false, || {
                            c.sounds.different_with_options(presentation_id, force_new, &lang)
                        })
                        .map_err(tool_err)?;
                    let create_job = if needs_create {
                        let pack_meta = c.sounds.get_pack(&pres.pack_id);
                        let qualifier = pack_meta.as_ref().and_then(|p| p.qualifier.as_deref());
                        let pinned = pack_meta.as_ref().is_some_and(|p| p.pinned);
                        c.sounds_pipeline
                            .enqueue_create_new_take(&pres.subject, qualifier, pinned, Some(lang.clone()))
                            .ok()
                            .map(|(rec, coalesced)| json!({ "job": rec, "coalesced": coalesced }))
                    } else {
                        None
                    };
                    let status = if needs_create {
                        if create_job.is_some() {
                            "creating_different"
                        } else {
                            "needs_create"
                        }
                    } else {
                        "playing_alternate"
                    };
                    Ok(json!({
                        "status": status,
                        "needs_create": needs_create,
                        "creating_new_take": create_job.is_some(),
                        "create_job": create_job,
                        "reply_lang": lang,
                        "presentation": pres,
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "force_new": { "type": "boolean", "description": "Force generating a brand-new take in the background even if alternate takes exist." },
                "lang": { "type": "string", "description": "Optional language tag for localized title/subtitle." }
            }
        })));
    }

    // 18b. sounds.close
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "sounds.close",
            "Close the active Sound overlay and return cleanly to the parent surface (e.g. Sounds library if opened from Grid, never kicking out to Clock).",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let (stopped_sound, stopped_ambient, target_app, settings) = {
                        // Hold `sound_surface_lock` across fence advance, sounds close, ambient
                        // stop, and `set_active_app` so no in-flight remix can interleave.
                        let _surface_guard = c.sound_surface_lock.lock().unwrap();
                        let _ = c.sessions.begin_presentation();
                        let (stopped_sound, parent_surface) = c.sounds.close();
                        let stopped_ambient = c.ambient.stop();
                        let target_app =
                            if parent_surface == "sounds" || args["return_to_library"] == true {
                                "sounds"
                            } else {
                                "clock"
                            };
                        let settings = c.settings.set_active_app(target_app).map_err(tool_err)?;
                        (stopped_sound, stopped_ambient, target_app, settings)
                    };
                    Ok(json!({
                        "closed": true,
                        "stopped_sound": stopped_sound,
                        "stopped_ambient": stopped_ambient,
                        "return_surface": target_app,
                        "active_app": settings.active_app,
                        "active_sound_decoded_bytes": c.sounds.active_decoded_bytes(),
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "return_to_library": { "type": "boolean", "description": "Return to the Sounds library." }
            }
        })));
    }

    // 18c. sounds.ambient (continuous zero-disk sleep soundscapes with optional sleep_mins)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "sounds.ambient",
            "Start or stop continuous gapless ambient sleep soundscapes (rain, white_noise, pink_noise, brown_noise, ocean, fan, fireplace) with an optional silence sleep timer.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    if args.get("action").and_then(Value::as_str) == Some("stop") {
                        let stopped = c.ambient.stop();
                        return Ok(json!({
                            "status": "stopped",
                            "stopped": stopped,
                            "quiet_ack": true,
                        }));
                    }
                    let query = args
                        .get("sound")
                        .or_else(|| args.get("subject"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| tool_err("sounds.ambient requires sound or subject"))?;
                    let sleep_mins = args
                        .get("sleep_mins")
                        .and_then(|v| {
                            v.as_u64()
                                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
                        })
                        .filter(|&m| m > 0)
                        .map(|m| m.clamp(1, 720) as u32);
                    let night_mode = c.settings.get().focus_mode == FocusMode::Sleep;
                    let now_ms = Utc::now().timestamp_millis().max(0) as u64;
                    if crate::ambient::match_ambient_preset(query).is_none() && !night_mode {
                        return Err(tool_err(format!(
                            "unknown ambient sound '{}'; try rain, white_noise, pink_noise, brown_noise, ocean, fan, or fireplace",
                            query.trim()
                        )));
                    }
                    let mut ambient_outcome = None;
                    let _surface_guard = c.sound_surface_lock.lock().unwrap();
                    let _ = c.youtube.stop_if_current(|commit_yt| {
                        // Invalidate any active Sound Pack BEFORE starting standalone ambient so an
                        // older `sounds.play(ambient_bed=...)` cannot displace this standalone stream.
                        let _ = c.sessions.begin_presentation();
                        let _ = c.sounds.stop();
                        let res = c.ambient.start(query, sleep_mins, night_mode, now_ms);
                        if res.is_ok() {
                            commit_yt();
                            let _ = c.music.stop_local();
                        }
                        ambient_outcome = Some(res);
                    });
                    let st = ambient_outcome
                        .expect("stop_if_current always invokes closure")
                        .map_err(tool_err)?;
                    Ok(json!({
                        "status": "playing",
                        "mode": "ambient_loop",
                        "ambient_id": st.preset_id,
                        "label": st.label,
                        "continuous": st.continuous,
                        "sleep_mins": sleep_mins,
                        "quiet_ack": true,
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "subject": { "type": "string", "description": "Ambient sound name (rain, white_noise, pink_noise, brown_noise, ocean, fan, fireplace)." },
                "sound": { "type": "string" },
                "sleep_mins": { "type": "integer", "description": "Optional auto-silence sleep timer in minutes (continuous when omitted)." },
                "action": { "type": "string", "enum": ["play", "stop"] }
            }
        })));
    }

    // 19. sounds.create
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "sounds.create",
            "Asynchronously create, validate, and atomically install a new Sounds Pack with localized titles and aliases.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let subject = args
                        .get("subject")
                        .and_then(Value::as_str)
                        .ok_or_else(|| tool_err("sounds.create requires subject"))?;
                    let qualifier = args.get("qualifier").and_then(Value::as_str);
                    let pinned = args.get("pinned").and_then(Value::as_bool).unwrap_or(false);
                    let wait = args.get("wait").and_then(Value::as_bool).unwrap_or(false);
                    let add_take = args
                        .get("add_take")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let lang = args
                        .get("lang")
                        .and_then(Value::as_str)
                        .map(normalize_lang_tag)
                        .filter(|s| !s.is_empty())
                        .or_else(|| Some(c.locale().ui_language));

                    let mut titles = BTreeMap::new();
                    if let Some(obj) = args.get("titles").and_then(Value::as_object) {
                        for (k, v) in obj {
                            if let Some(s) = v.as_str().filter(|s| !s.trim().is_empty()) {
                                titles.insert(normalize_lang_tag(k), s.trim().to_string());
                            }
                        }
                    } else if let Some(arr) = args.get("titles").and_then(Value::as_array) {
                        for item in arr {
                            if let (Some(k), Some(v)) = (
                                item.get("lang").and_then(Value::as_str),
                                item.get("title")
                                    .or_else(|| item.get("value"))
                                    .and_then(Value::as_str),
                            ) && !v.trim().is_empty()
                            {
                                titles.insert(normalize_lang_tag(k), v.trim().to_string());
                            }
                        }
                    }
                    let mut aliases = BTreeMap::new();
                    if let Some(obj) = args.get("aliases").and_then(Value::as_object) {
                        for (k, v) in obj {
                            let tag = normalize_lang_tag(k);
                            if let Some(arr) = v.as_array() {
                                let items: Vec<String> = arr
                                    .iter()
                                    .filter_map(Value::as_str)
                                    .map(|s| s.trim().to_string())
                                    .filter(|s| !s.is_empty())
                                    .collect();
                                if !items.is_empty() {
                                    aliases.insert(tag, items);
                                }
                            } else if let Some(s) = v.as_str() {
                                let items: Vec<String> = s
                                    .split([',', ';'])
                                    .map(|p| p.trim().to_string())
                                    .filter(|p| !p.is_empty())
                                    .collect();
                                if !items.is_empty() {
                                    aliases.insert(tag, items);
                                }
                            }
                        }
                    } else if let Some(arr) = args.get("aliases").and_then(Value::as_array) {
                        for item in arr {
                            if let Some(k) = item.get("lang").and_then(Value::as_str) {
                                let tag = normalize_lang_tag(k);
                                if let Some(terms) = item
                                    .get("terms")
                                    .or_else(|| item.get("aliases"))
                                    .and_then(Value::as_array)
                                {
                                    let items: Vec<String> = terms
                                        .iter()
                                        .filter_map(Value::as_str)
                                        .map(|s| s.trim().to_string())
                                        .filter(|s| !s.is_empty())
                                        .collect();
                                    if !items.is_empty() {
                                        aliases.insert(tag, items);
                                    }
                                }
                            }
                        }
                    }
                    let ready_preference = match args.get("ready_preference") {
                        None => ReadyPreference::Default,
                        Some(value) => match value.as_str() {
                            Some("quiet") => ReadyPreference::Quiet,
                            Some("when_convenient") => ReadyPreference::WhenConvenient,
                            _ => return Err(tool_err("ready_preference must be quiet or when_convenient")),
                        },
                    };
                    let reply_lang = lang
                        .clone()
                        .unwrap_or_else(|| c.locale().ui_language);
                    let metadata = CreatePackMetadata {
                        titles,
                        aliases,
                        lang,
                        spoken_languages: c.locale().spoken_languages,
                        add_take,
                        ready_preference,
                    };

                    if wait {
                        let rec = c
                            .sounds_pipeline
                            .create_and_wait_with_metadata(subject, qualifier, pinned, metadata)
                            .await
                            .map_err(tool_err)?;
                        if matches!(rec.state, crate::sounds_pipeline::CreateJobState::Failed
                            | crate::sounds_pipeline::CreateJobState::Cancelled) {
                            let code=rec.failure_code.map(|f|f.code()).unwrap_or("creation_failed");
                            return Err(tool_err(code));
                        }
                        Ok(json!({ "job": rec, "coalesced": false, "reply_lang": reply_lang }))
                    } else {
                        let (rec, coalesced) = c
                            .sounds_pipeline
                            .enqueue_create_with_metadata(subject, qualifier, pinned, metadata)
                            .map_err(tool_err)?;
                        Ok(json!({ "job": rec, "coalesced": coalesced, "reply_lang": reply_lang }))
                    }
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "subject": { "type": "string", "description": "Subject to create (e.g. duck, cat, alien)." },
                "qualifier": { "type": "string", "description": "Optional scene or variation (e.g. in a cave)." },
                "titles": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "lang": { "type": "string", "description": "ISO-639-1 language code." },
                            "title": { "type": "string", "description": "Localized display title." }
                        },
                        "required": ["lang", "title"]
                    },
                    "description": "Optional localized display titles for configured spoken languages."
                },
                "aliases": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "lang": { "type": "string", "description": "ISO-639-1 language code." },
                            "terms": { "type": "array", "items": { "type": "string" }, "description": "Exact subject aliases in that language." }
                        },
                        "required": ["lang", "terms"]
                    },
                    "description": "Optional localized exact alias lists for configured spoken languages."
                },
                "lang": { "type": "string", "description": "Language of the requesting user for ready announcements." },
                "add_take": { "type": "boolean", "description": "Append a new take & photo to an existing Pack." },
                "pinned": { "type": "boolean", "description": "Pin the created Pack into the 32 MiB pinned reserve." },
                "wait": { "type": "boolean", "description": "Wait for async install completion before returning." },
                "ready_preference": {
                    "type": "string",
                    "enum": ["quiet", "when_convenient"],
                    "description": "Set quiet only when asked to keep the result in Jobs without a ready announcement. Set when_convenient when asked to use judgment about whether to announce. Omit for the usual ready announcement."
                }
            },
            "required": ["subject"]
        })));
    }

    // 19b. sounds.remix (live conversational image remixing on non-personal Sound Pack artwork)
    {
        let c = ctx.clone();
        add(FunctionTool::new(
            "sounds.remix",
            "Remix the active (or named) Sound Pack photograph with a playful family-safe edit instruction, saving the new photo into the Pack and crossfading live on screen. Strictly blocks personal photos and camera frames.",
            move |_tctx, args| {
                let c = c.clone();
                async move {
                    let instruction = args
                        .get("instruction")
                        .or_else(|| args.get("qualifier"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| tool_err("sounds.remix requires instruction"))?;
                    let lang = args
                        .get("lang")
                        .and_then(Value::as_str)
                        .map(normalize_lang_tag)
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| c.locale().ui_language);
                    let subject_arg = args
                        .get("subject")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());

                    let (pack, ref_image_idx, parent_surface) = if let Some(subj) = subject_arg {
                        let mut matched_variant: Option<String> = None;
                        let resolved = if let Ok(Some(hit)) = c
                            .pack_index
                            .resolve_for_play_for_lang(subj, None, Some(&lang))
                        {
                            // A dedicated unqualified catalog-only pack outranks an indexed photo variant.
                            if hit.matched_variant.is_some()
                                && let Some(dedicated) = c
                                    .sounds
                                    .find_pack(subj, None)
                                    .filter(|e| catalog_entry_satisfies_unqualified_or_exact(e, subj))
                            {
                                Some(dedicated)
                            } else {
                                let loaded = c.sounds.get_pack(&hit.canonical_id).or_else(|| {
                                    hit.local_path
                                        .as_deref()
                                        .and_then(|p| SoundPackEntry::from_pack_dir(Path::new(p)).ok())
                                });
                                if loaded.is_some() {
                                    matched_variant = hit.matched_variant;
                                }
                                loaded
                            }
                        } else {
                            None
                        }
                        .or_else(|| {
                            matched_variant = None;
                            c.sounds
                                .find_pack(subj, None)
                                .filter(|e| catalog_entry_satisfies_unqualified_or_exact(e, subj))
                                .or_else(|| {
                                    c.sounds.find_pack_by_variant_label(subj).map(|(entry, _)| {
                                        matched_variant = Some(subj.to_string());
                                        entry
                                    })
                                })
                        });
                        let pack = resolved.ok_or_else(|| {
                            tool_err(format!("no installed sound pack matching '{subj}' to remix"))
                        })?;
                        let active = c.sounds.active();
                        let active_parent = active
                            .as_ref()
                            .map(|p| p.parent_surface.clone())
                            .unwrap_or_else(|| "clock".to_string());
                        let strict_disk = c.strict_disk_packs();
                        let ref_idx = if let Some(label) = matched_variant.as_deref() {
                            let mut indices = variant_image_indices(&pack, label);
                            indices.retain(|&i| {
                                let path = Path::new(&pack.images[i].path);
                                (!strict_disk && !path.is_absolute()) || path.is_file()
                            });
                            if indices.is_empty() {
                                return Err(tool_err(format!(
                                    "no installed photo matching variant '{label}' in sound pack '{}' to remix",
                                    pack.id
                                )));
                            }
                            active
                                .as_ref()
                                .filter(|p| p.pack_id == pack.id && indices.contains(&p.image_index))
                                .map(|p| p.image_index)
                                .unwrap_or(indices[0])
                        } else {
                            0usize
                        };
                        (pack, ref_idx, active_parent)
                    } else if let Some(active) = c.sounds.active() {
                        let pack = c.sounds.get_pack(&active.pack_id).or_else(|| {
                            SoundPackEntry::from_pack_dir(
                                &c.sounds_pipeline.installed_dir().join(&active.pack_id),
                            )
                            .ok()
                        })
                        .ok_or_else(|| {
                            tool_err(format!(
                                "active sound pack '{}' is not installed on disk",
                                active.pack_id
                            ))
                        })?;
                        (pack, active.image_index, active.parent_surface)
                    } else {
                        return Err(tool_err(
                            "no active sound pack to remix; play a sound or specify subject",
                        ));
                    };

                    let blocked_pii = c.private_visual_terms();

                    // Fence presentation ownership BEFORE the async cloud edit call so a slow remix
                    // can NEVER restart playback after Stop, barge-in, or navigation.
                    let presentation_id = c.sessions.begin_presentation();
                    let origin_turn_id = c.sessions.current_turn_id();

                    // Disk JPEG, lossless `pack.toml`, live catalog registration, and FTS5
                    // variant-label indexing are all committed atomically under `pack_manifest_lock`
                    // inside `remix_pack_visual`.
                    let remix = c
                        .sounds_pipeline
                        .remix_pack_visual(&pack, ref_image_idx, instruction, &blocked_pii)
                        .await
                        .map_err(tool_err)?;

                    let variant_label = remix.safe_variant_label.clone();
                    let new_image_id = remix.image_id.clone();
                    let new_img_idx = remix.image_index;
                    let updated_pack = remix.updated_pack.clone();

                    // Atomically verify ownership INSIDE `sound_surface_lock` + `YouTubeService::playback`
                    // + `SoundsCatalog::active` locks right at publication time (zero TOCTOU between
                    // check and live commit, navigation, close, or Voice Stop).
                    let strict_disk = c.strict_disk_packs();
                    let check_owner = || {
                        c.sessions.current_presentation_id() == presentation_id
                            && c.sessions.current_turn_id() == origin_turn_id
                            && !c.media_stop_requested.load(Ordering::Acquire)
                    };
                    let committed = c
                        .commit_sound_over_youtube_opt(true, || {
                            c.sounds.play_pack_entry_with_image_if(
                                presentation_id,
                                updated_pack,
                                &lang,
                                &parent_surface,
                                strict_disk,
                                Some(new_img_idx),
                                check_owner,
                            )
                        })
                        .map_err(tool_err)?;
                    let Some(pres) = committed else {
                        return Ok(json!({
                            "status": "remixed_superseded",
                            "pack_id": pack.id,
                            "image_id": new_image_id,
                            "image_index": new_img_idx,
                            "visual_path": remix.path.display().to_string(),
                            "variant_label": variant_label,
                            "reply_lang": lang,
                        }));
                    };
                    let now_ts = Utc::now().timestamp().max(0) as u64;
                    let _ = c.pack_index.mark_played(&pack.id, now_ts);

                    Ok(json!({
                        "status": "remixed",
                        "pack_id": pack.id,
                        "image_id": new_image_id,
                        "image_index": new_img_idx,
                        "visual_path": remix.path.display().to_string(),
                        "variant_label": variant_label,
                        "reply_lang": lang,
                        "presentation": pres,
                    }))
                }
            },
        )
        .with_parameters_schema_value(json!({
            "type": "object",
            "properties": {
                "instruction": { "type": "string", "description": "Playful family-safe edit instruction (e.g. 'put a birthday hat on it')." },
                "subject": { "type": "string", "description": "Optional Sound Pack subject to remix (defaults to the currently active Sound Pack)." },
                "lang": { "type": "string", "description": "Optional language tag for display title (e.g. en, he, ru)." }
            },
            "required": ["instruction"]
        })));
    }

}
