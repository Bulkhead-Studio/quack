// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2027 Guy Dahan

//! Local validation of the exact pairs an owner chose. Network sourcing,
//! generation and auditions are deliberately absent from this path.

use super::*;
use crate::sound_requests::{SoundRequest, safe_name, valid_draft_id};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use std::collections::HashSet;
use std::fs;
use toml::{Table, Value};
use uuid::Uuid;

type Checked<T> = Result<T, &'static str>;
const INVALID: &str = "invalid_package";
const STORAGE: &str = "storage_unavailable";

/// A directory in the archive can be stale after a failed write. Keep
/// the last playable copy until its exact replacement passes verification.
pub(super) fn can_evict(dir: &Path, archive: Option<&Path>) -> bool {
    let path = dir.join("pack.toml");
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(e) => return e.kind() == std::io::ErrorKind::NotFound,
    };
    let Ok(pack) = toml::from_str::<SoundPackTomlManifest>(&raw) else {
        return false;
    };
    if !pack.tags.iter().any(|tag| tag == "companion-reviewed") {
        return true;
    }
    archive.is_some_and(|copy| {
        fs::symlink_metadata(copy).is_ok_and(|m| m.is_dir())
            && fs::read_to_string(copy.join("pack.toml")).is_ok_and(|s| s == raw)
            && verify_staged_pack(copy).is_ok()
    })
}

// The ordinary v2 verifier covers the primary photo and thumbnail. A parent
// approved each individual pairing, including secondary images. Pin the
// compacted files too, so retries and archive restores check exactly what
// was installed, even after an encoder upgrade.
pub(super) fn verify_assets(
    dir: &Path,
    raw: &str,
    pack: &SoundPackTomlManifest,
) -> Result<(), String> {
    #[derive(Deserialize)]
    struct Receipt {
        companion_files: BTreeMap<String, String>,
    }
    let Receipt {
        mut companion_files,
    } = toml::from_str(raw).map_err(|_| "missing approved sound checksums")?;
    if companion_files.is_empty() || pack.takes.len() > 32 {
        return Err("invalid approved sound checksums".into());
    }
    for take in pack.takes.iter().filter(|t| t.id.starts_with("reviewed-")) {
        let photo = pack
            .images
            .iter()
            .find(|i| Some(&i.id) == take.image_id.as_ref())
            .ok_or("missing approved sound photo")?;
        let thumb = photo
            .thumb_path
            .as_ref()
            .ok_or("missing approved sound thumbnail")?;
        for (path, suffix) in [
            (&take.path, ".wav"),
            (&photo.path, ".jpg"),
            (thumb, "-thumb.jpg"),
        ] {
            if path != &format!("{}{suffix}", take.id) {
                return Err("mismatched approved sound pair".into());
            }
            let checksum = companion_files
                .remove(path)
                .ok_or("missing approved sound checksum")?;
            let file = resolve_safe_stage_path(dir, path)?;
            let bytes = fs::read(file).map_err(|_| "missing approved sound file")?;
            if sha256_hex(&bytes) != checksum {
                return Err("approved sound checksum mismatch".into());
            }
        }
    }
    if !companion_files.is_empty() {
        return Err("incomplete approved sound package".into());
    }
    Ok(())
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReviewedPack {
    pub request_id: Option<String>,
    draft_id: String,
    pack_id: Option<String>,
    name: String,
    english: String,
    hebrew: String,
    category: String,
    clips: Vec<Pair>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Pair {
    english: String,
    hebrew: String,
    // Only explicit, reviewed noun phrases may replace a broad spoken subject.
    subtype: bool,
    source: String,
    image_source: String,
    audio: String,
    image: String,
}

fn localized(en: &str, he: &str, private: &[String]) -> Checked<()> {
    for (text, lang) in [(en, "en"), (he, "he")] {
        if safe_name(text, private).as_deref() != Some(text)
            || !crate::voice::spoken_variant_label_for_lang(text, lang)
        {
            return Err("invalid_titles");
        }
    }
    Ok(())
}

fn audio_source(source: &str, fantasy: bool) -> Checked<String> {
    match source {
        "elevenlabs" if fantasy => Ok("elevenlabs:effect".into()),
        "import" => Ok("owner:import".into()),
        _ => {
            let id = source
                .strip_prefix("freesound:")
                .and_then(|s| s.parse::<u64>().ok())
                .filter(|&v| {
                    v > 0
                        && !matches!(v, 724_377 | 350_420 | 413_655)
                        && !crate::sound_source::is_blocked_freesound_id(v)
                })
                .ok_or("invalid_recording_source")?;
            Ok(format!("freesound:https://freesound.org/s/{id}/"))
        }
    }
}

// Stock attribution uses the contributor URL. Companion saves the short
// permalink. Both can point at the same recording in different encodings.
fn freesound_id(source: &str) -> Option<u64> {
    let (_, path) = source.split_once("freesound.org/")?;
    let item = path
        .strip_prefix("s/")
        .or_else(|| path.split_once("/sounds/").map(|(_, rest)| rest))?;
    item.split(['/', '?', '#']).next()?.parse().ok()
}

// Canonical mono PCM with no metadata chunks. Compare the sample payload,
// never the encoded transport or the filename.
fn pcm(bytes: &[u8]) -> Checked<(u64, String)> {
    let info = validate_wav_bytes(bytes).map_err(|_| "invalid_audio")?;
    if info.sample_rate != 24_000
        || info.channels != 1
        || info.duration_ms < 500
        || info.data_bytes + 44 != bytes.len()
        || &bytes[12..16] != b"fmt "
        || &bytes[36..40] != b"data"
        || bytes[4..8] != ((bytes.len() - 8) as u32).to_le_bytes()
        || bytes[16..20] != 16u32.to_le_bytes()
        || bytes[28..32] != 48_000u32.to_le_bytes()
        || bytes[32..34] != 2u16.to_le_bytes()
    {
        return Err("invalid_audio");
    }
    let samples = &bytes[44..];
    let mut low = i16::MAX;
    let mut high = i16::MIN;
    for b in samples.chunks_exact(2) {
        let s = i16::from_le_bytes([b[0], b[1]]);
        low = low.min(s);
        high = high.max(s);
    }
    if i32::from(high) - i32::from(low) < 512 || crate::sound_source::known_spoken(bytes) {
        return Err("invalid_audio");
    }
    Ok((info.duration_ms, sha256_hex(samples)))
}

// Clean up failed and abandoned stages. Successful publication moves the
// directory to its final location under the same filesystem lock.
struct Stage(PathBuf);
impl Drop for Stage {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn table<'a>(doc: &'a mut Table, name: &str) -> Checked<&'a mut Table> {
    doc.entry(name.to_owned())
        .or_insert_with(|| Value::Table(Table::new()))
        .as_table_mut()
        .ok_or(INVALID)
}

fn array<'a>(doc: &'a mut Table, name: &str) -> Checked<&'a mut Vec<Value>> {
    doc.entry(name.to_owned())
        .or_insert_with(|| Value::Array(vec![]))
        .as_array_mut()
        .ok_or(INVALID)
}

impl ReviewedPack {
    fn id(&self, private: &[String]) -> Checked<String> {
        if !(2..=3).contains(&self.clips.len())
            || !valid_draft_id(&self.draft_id)
            || safe_name(&self.name, private).as_deref() != Some(&self.name)
            || normalize_pack_category(&self.category) != Some(self.category.as_str())
        {
            return Err(INVALID);
        }
        localized(&self.english, &self.hebrew, private)?;
        let id = self
            .pack_id
            .clone()
            .unwrap_or_else(|| normalize_subject(&self.name));
        if id.is_empty()
            || id.len() > 80
            || !id
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_'))
        {
            return Err(INVALID);
        }
        Ok(id)
    }

    fn check_inbox(&self, requests: &[SoundRequest]) -> Checked<()> {
        let matching = requests
            .iter()
            .find(|r| normalize_subject(&r.name) == normalize_subject(&self.name));
        match (self.request_id.as_deref(), matching) {
            (Some(id), Some(r))
                if r.id == id
                    && r.draft_id.as_ref() == Some(&self.draft_id)
                    && self.pack_id == r.pack_id =>
            {
                Ok(())
            }
            // The same owner can install in another room without inventing
            // a local request. Never override another owner's reservation.
            (None, None) => Ok(()),
            _ => Err("request_changed"),
        }
    }

    fn stage(
        self,
        root: PathBuf,
        id: String,
        interrupted_archive: Option<PathBuf>,
        requests: Vec<SoundRequest>,
        private: Vec<String>,
        cap: u64,
    ) -> Checked<(Option<Stage>, PackManifest, SoundPackTomlManifest)> {
        let digest = sha256_hex(&serde_json::to_vec(&self).map_err(|_| INVALID)?);
        let recovering = interrupted_archive.is_some();
        let dest = interrupted_archive.unwrap_or_else(|| root.join(&id));
        let staging = root.join(".staging");
        fs::create_dir_all(&staging).map_err(|_| STORAGE)?;
        let path = staging.join(format!("review-{}", Uuid::new_v4()));
        fs::create_dir(&path).map_err(|_| STORAGE)?;
        let stage = Stage(path);
        let mut existing_fantasy = false;
        let mut sources = HashSet::new();
        let mut doc = if fs::symlink_metadata(&dest).is_ok() {
            if dir_size_bytes(&staging).saturating_add(dir_size_bytes(&dest)) > cap {
                return Err(STORAGE);
            }
            copy_dir_files(&dest, &stage.0).map_err(|_| STORAGE)?;
            let raw =
                fs::read_to_string(stage.0.join("pack.toml")).map_err(|_| "unsupported_pack")?;
            let prior: SoundPackTomlManifest = toml::from_str(&raw).map_err(|_| INVALID)?;
            if prior.id != id || prior.takes.is_empty() || prior.images.is_empty() {
                return Err("unsupported_pack");
            }
            if recovering && !prior.tags.iter().any(|t| t == "companion-reviewed") {
                return Err(STORAGE);
            }
            sources.extend(
                prior
                    .takes
                    .iter()
                    .filter_map(|take| take.provenance.as_deref().and_then(freesound_id)),
            );
            let prior_subject = if prior.subject.trim().is_empty() {
                id.replace(['-', '_'], " ")
            } else {
                prior.subject
            };
            let combined = format!(
                "{} {}",
                prior_subject,
                prior.qualifier.as_deref().unwrap_or_default()
            );
            if ![&prior_subject, &combined, &id]
                .iter()
                .any(|name| normalize_subject(name) == normalize_subject(&self.name))
            {
                return Err("request_changed");
            }
            let category = prior.category.as_deref().and_then(normalize_pack_category);
            existing_fantasy = category == Some("fantasy");
            if self.category == "fantasy" && category.is_some() && !existing_fantasy {
                return Err("invalid_recording_source");
            }
            let mut table: Table = toml::from_str(&raw).map_err(|_| INVALID)?;
            table.insert("subject".into(), Value::String(prior_subject));
            table
        } else {
            // Never mint a fresh pack under an unrelated, caller-supplied
            // identifier when a second room lacks the original stock pack.
            if normalize_subject(&id) != normalize_subject(&self.name) {
                return Err("request_changed");
            }
            let mut table = Table::new();
            table.insert("id".into(), Value::String(id.clone()));
            table.insert("schema_version".into(), Value::Integer(2));
            table.insert("subject".into(), Value::String(self.name.clone()));
            table
        };
        if let Some(last) = table(&mut doc, "companion_releases")?.get(&self.draft_id) {
            if last.as_str() != Some(&digest) {
                return Err("draft_changed");
            }
            // A stored receipt alone does not mean every pair is still
            // playable. Never tell the phone to throw away the only good copy.
            let entry = SoundPackEntry::from_pack_dir(&dest).map_err(|_| STORAGE)?;
            for (i, clip) in self.clips.iter().enumerate() {
                let key = format!("reviewed-{}-{i}", self.draft_id);
                let take = entry.takes.iter().find(|t| t.id == key).ok_or(STORAGE)?;
                let photo = entry
                    .images
                    .iter()
                    .find(|img| Some(&img.id) == take.image_id.as_ref())
                    .ok_or(STORAGE)?;
                if photo.id != format!("{key}-photo")
                    || take.labels.get("en") != Some(&clip.english)
                    || take.labels.get("he") != Some(&clip.hebrew)
                    || photo.variant_label.as_ref() != clip.subtype.then_some(&clip.english)
                    || STANDARD.encode(fs::read(&take.path).map_err(|_| STORAGE)?) != clip.audio
                {
                    return Err(STORAGE);
                }
            }
            let mut manifest = verify_staged_pack(&dest).map_err(|_| STORAGE)?;
            manifest.total_bytes = dir_size_bytes(&dest);
            let pack = Value::Table(doc).try_into().map_err(|_| INVALID)?;
            // If only the archive survived, the verified stage still needs
            // to be published in the local library before acknowledging.
            return Ok((recovering.then_some(stage), manifest, pack));
        }
        if recovering {
            // A missing index is recoverable only for an exact retry.
            return Err(STORAGE);
        }
        self.check_inbox(&requests)?;
        table(&mut doc, "companion_releases")?.insert(self.draft_id.clone(), Value::String(digest));
        let tags = array(&mut doc, "tags")?;
        if !tags
            .iter()
            .any(|v| v.as_str() == Some("companion-reviewed"))
        {
            tags.push(Value::String("companion-reviewed".into()));
        }
        doc.insert("generated".into(), Value::Boolean(true)); // protect local edits from stock refresh
        doc.entry("category".to_string())
            .or_insert(Value::String(self.category.clone()));
        doc.insert("title".into(), Value::String(self.english.clone()));
        for (lang, title) in [("en", &self.english), ("he", &self.hebrew)] {
            table(&mut doc, "titles")?.insert(lang.into(), Value::String(title.clone()));
            let terms = array(table(&mut doc, "aliases")?, lang)?;
            if !terms.iter().any(|v| v.as_str() == Some(title)) {
                terms.push(Value::String(title.clone()));
            }
        }
        // For a new subject, the editable category alone is never authority
        // to treat a real-world request as a fictional effect.
        let effect_allowed = self.category == "fantasy"
            && (matches!(
                normalize_subject(&self.name).as_str(),
                "dragon"
                    | "unicorn"
                    | "alien"
                    | "wizard"
                    | "fairy"
                    | "monster"
                    | "spaceship"
                    | "dinosaur"
            ) || existing_fantasy);
        let mut seen = HashSet::new();
        let mut photos = HashSet::new();
        let photo_key = if doc.contains_key("photos") {
            "photos"
        } else {
            "images"
        };
        if array(&mut doc, "takes")?.len() + self.clips.len() > 32 {
            return Err("pack_full");
        }
        for row in array(&mut doc, "takes")? {
            if let Some(rel) = row
                .get("path")
                .or_else(|| row.get("file"))
                .and_then(Value::as_str)
                && let Ok(path) = resolve_safe_stage_path(&stage.0, rel)
                && let Ok(data) = fs::read(path)
                && let Ok((_, hash)) = pcm(&data)
            {
                seen.insert(hash);
            }
        }
        for (i, pair) in self.clips.into_iter().enumerate() {
            localized(&pair.english, &pair.hebrew, &private)?;
            let source = audio_source(&pair.source, effect_allowed)?;
            if freesound_id(&source).is_some_and(|id| !sources.insert(id)) {
                return Err("duplicate_clip");
            }
            if pair.image_source != "import"
                && !pair
                    .image_source
                    .strip_prefix("openverse:")
                    .is_some_and(|s| Uuid::parse_str(s).is_ok())
            {
                return Err("invalid_photo_source");
            }
            if pair.audio.len() > 380_000 || pair.image.len() > 2_800_000 {
                return Err(INVALID);
            }
            let audio = STANDARD.decode(&pair.audio).map_err(|_| INVALID)?;
            let (duration, hash) = pcm(&audio)?;
            if !seen.insert(hash) {
                return Err("duplicate_clip");
            }
            let image = STANDARD.decode(&pair.image).map_err(|_| INVALID)?;
            if image::guess_format(&image).ok() != Some(ImageFormat::Jpeg) {
                return Err("invalid_photo");
            }
            let image = strip_metadata_reencode_jpeg(&image).map_err(|_| "invalid_photo")?;
            if !photos.insert(sha256_hex(&image)) {
                return Err("duplicate_photo");
            }
            let (w, h, bytes, _, _, thumb) =
                validate_and_compact_visual_with_thumb(&image).map_err(|_| "invalid_photo")?;
            if (w, h) != (1280, 800) {
                return Err("invalid_photo");
            }
            let key = format!("reviewed-{}-{}", self.draft_id, i);
            let mut img = SoundImage::new(format!("{key}-photo"), format!("{key}.jpg"));
            img.provenance = Some(pair.image_source);
            if pair.subtype {
                img.variant_label = Some(pair.english.clone());
            }
            let thumb_name = format!("{key}-thumb.jpg");
            img.thumb_path = Some(thumb_name.clone());
            let mut take = SoundTake::new(key.clone(), format!("{key}.wav"));
            take.duration_ms = duration;
            take.image_id = Some(img.id.clone());
            take.generated = pair.source == "elevenlabs";
            take.provenance = Some(source);
            take.labels = BTreeMap::from([("en".into(), pair.english), ("he".into(), pair.hebrew)]);
            if !doc.contains_key("thumb") {
                doc.insert("thumb".into(), Value::String(thumb_name.clone()));
                doc.insert("thumb_sha256".into(), Value::String(sha256_hex(&thumb)));
            }
            let incoming = (bytes.len() + thumb.len() + audio.len()) as u64;
            if dir_size_bytes(&staging).saturating_add(incoming) > cap {
                return Err(STORAGE);
            }
            let checksums = table(&mut doc, "companion_files")?;
            for (file, contents) in [
                (&img.path, bytes),
                (&thumb_name, thumb),
                (&take.path, audio),
            ] {
                checksums.insert(file.clone(), Value::String(sha256_hex(&contents)));
                fs::write(stage.0.join(file), contents).map_err(|_| STORAGE)?;
            }
            array(&mut doc, photo_key)?.push(Value::try_from(img).map_err(|_| INVALID)?);
            array(&mut doc, "takes")?.push(Value::try_from(take).map_err(|_| INVALID)?);
        }
        drop_stale_legacy_manifest(&stage.0).map_err(|_| STORAGE)?;
        let raw = toml::to_string(&doc).map_err(|_| INVALID)?;
        let pack: SoundPackTomlManifest = toml::from_str(&raw).map_err(|_| INVALID)?;
        fs::write(stage.0.join("pack.toml"), raw).map_err(|_| STORAGE)?;
        let mut manifest = verify_staged_pack(&stage.0).map_err(|_| INVALID)?;
        manifest.total_bytes = dir_size_bytes(&stage.0);
        if dir_size_bytes(&staging) > cap {
            return Err(STORAGE);
        }
        Ok((Some(stage), manifest, pack))
    }
}

impl SoundsPipeline {
    pub(crate) async fn install_reviewed(
        &self,
        release: ReviewedPack,
        requests: Vec<SoundRequest>,
        private: Vec<String>,
    ) -> Checked<bool> {
        let (_guard, lock) = self
            .acquire_publication_locks()
            .await
            .map_err(|_| STORAGE)?;
        let root = self.installed_dir();
        let cap = self.budget.staging_cap_bytes;
        let id = release.id(&private)?;
        let dest = root.join(&id);
        let mut interrupted_archive = None;
        if !dest.try_exists().map_err(|_| STORAGE)? {
            let indexed = self.pack_index.get(&id).map_err(|_| STORAGE)?;
            let archive = self.archive_dir.as_ref().map(|d| d.join(&id));
            let archived = match &archive {
                Some(path) => path.try_exists().map_err(|_| STORAGE)?,
                None => false,
            };
            if indexed.is_none() && archived {
                // A full cache or power loss can interrupt publication
                // between the archive swap and the first index write.
                interrupted_archive = archive;
            } else if archived
                || indexed.is_some_and(|p| p.archive_uri.is_some() || p.local_path.is_some())
            {
                // An evicted original must be merged back into the pack.
                self.rehydrate_locked(&id, &lock)
                    .await
                    .map_err(|_| STORAGE)?;
            }
        }
        let (stage, manifest, pack) = tokio::task::spawn_blocking(move || {
            release.stage(root, id, interrupted_archive, requests, private, cap)
        })
        .await
        .map_err(|_| STORAGE)??;
        let Some(stage) = stage else {
            let archive_uri = self
                .archive_dir
                .as_ref()
                .map(|root| format!("file://{}", root.join(&manifest.id).display()));
            self.index_verified(&dest, &manifest, &pack, archive_uri)
                .map_err(|_| STORAGE)?;
            return Ok(false);
        };
        self.install_verified(&stage.0, &manifest, &pack, &lock)
            .await
            .map_err(|_| STORAGE)?;
        Ok(true)
    }
}
