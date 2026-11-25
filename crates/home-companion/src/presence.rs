// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Presence-driven "Family Gathering" stage engine.
//!
//! Home Assistant tells us who is home; this module turns that into what the stage shows:
//!
//! - [`PresenceRoster`] combines `person.*`, per-member `input_boolean.<slug>_home`,
//!   optional occupancy and guest helpers. Only matched household
//!   kits appear on stage, and pets do not contribute to human occupancy.
//! - [`StageMode`] decides between nothing (`Off`), the classic single full-size character
//!   (`Single`, the existing `CharacterSwitcher` path) and a `FamilyGathering` of 2–5 members.
//! - [`layout_gathering`] composes up to five members in overlapping depth layers on the
//!   left of the 1280×800 screen, with the Flip Clock on the right.
//! - [`GatheringSpriteLoader`] decodes each member's idle pose off the UI thread, trims it to the
//!   figure, keys the background plate to transparent and preserves the stage drawing height
//!   when the source and per-sprite pixel budget allow it, with a byte-budgeted LRU so a
//!   gathering can never break ADR 0003's RAM discipline on Unit 01 (2 GB).
//!
//! Nothing here touches the Slint tree: `main.rs` / `quack_bridge.rs` wire it to
//! `QuackFamilyStage` (`crates/spike-ui/ui/design/quack-home-presence.slint`).

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};

use character::{Rgb, State};
use serde_json::Value;
use slint::Image;

use crate::ui::character_switch::{CharacterPackMeta, decode_cropped_rgba, downscale_box};
use crate::ui::screen::PLATE_TOLERANCE;
use crate::ui::sounds_bench::DecodedRgba;

// ---- Stage geometry -------------------------------------------------------------------------

/// The landscape screen.
pub const SCREEN_W: i32 = 1280;
pub const SCREEN_H: i32 = 800;

/// Most members shown together (more present members stay in the presence strip only).
pub const MAX_GATHERING: usize = 5;

const STAGE_TOP: i32 = 40;
const STAGE_BOTTOM: i32 = SCREEN_H - 92;

/// Stage-left box for a gathering of 2–5 (x 16..624, y 40..708).
pub const GATHERING_STAGE: StageRect = StageRect {
    x: 16,
    y: STAGE_TOP,
    width: 608,
    height: STAGE_BOTTOM - STAGE_TOP,
};

/// Full-width portrait stage box for a gathering of 2–5 on an 800×1280 portrait screen:
/// sits cleanly centered between the compact top Flip Clock + date (y=84..338) and bottom dock (y=1106).
pub const PORTRAIT_GATHERING_STAGE: StageRect = StageRect {
    x: 24,
    y: 364,
    width: 752,
    height: 704,
};

/// Stage-left box for a lone member: the classic single stage (x 16..440, centre x 228, the
/// same centre as `companion.slint`'s `character-cx`), so 1 ⇄ 2 transitions never jump.
pub const SINGLE_STAGE: StageRect = StageRect {
    x: 16,
    y: STAGE_TOP,
    width: 424,
    height: STAGE_BOTTOM - STAGE_TOP,
};

/// Suggested Flip Clock centre (`desk-cx`) while a gathering is on stage: the compact clock
/// (452 px wide) then spans x 714..1166, clear of the gathering box by 90 px.
pub const GATHERING_DESK_CX: i32 = 940;
/// Width of the compact (`compact-stage`) `QuackFlipClock`: 2 × 210 + 32.
pub const COMPACT_CLOCK_WIDTH: i32 = 452;

/// Tallest an adult is drawn on stage, independent of the sprite's decoded resolution.
pub const MAX_UNIT_HEIGHT: i32 = 552;
const ROW_OVERLAP: f32 = 0.23;

/// Five sprites fit even at the maximum decoded width and height.
pub const SPRITE_CACHE_BUDGET_BYTES: usize = 3 * 1024 * 1024;
const MAX_SPRITE_PIXELS: u32 = (SPRITE_CACHE_BUDGET_BYTES / (MAX_GATHERING * 4)) as u32;
const MAX_SOURCE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StageRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl StageRect {
    pub fn right(&self) -> i32 {
        self.x + self.width
    }
    pub fn bottom(&self) -> i32 {
        self.y + self.height
    }
}

// ---- Household model ------------------------------------------------------------------------

/// How a member stands on stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemberRole {
    Adult,
    Child,
    Pet,
    Guest,
}

impl MemberRole {
    /// Nominal drawing height in a multi-member Family Gathering (strictly proportional to adults).
    fn stage_height(self) -> i32 {
        match self {
            MemberRole::Adult | MemberRole::Guest => MAX_UNIT_HEIGHT,
            MemberRole::Child => 220,
            MemberRole::Pet => 310,
        }
    }

    /// Graceful portrait scale when shown ALONE on the single-character Clock stage (no adult
    /// beside them, so shorter characters are framed closer instead of stranded in an empty void).
    pub fn single_stage_scale(self) -> f32 {
        match self {
            MemberRole::Adult | MemberRole::Guest => 1.0,
            MemberRole::Pet => 0.80,
            MemberRole::Child => 0.74,
        }
    }

    /// Proportional height fraction inside Character Library portrait cards (bottom-anchored).
    pub fn card_portrait_scale(self) -> f32 {
        match self {
            MemberRole::Adult | MemberRole::Guest => 1.0,
            MemberRole::Pet => 0.78,
            MemberRole::Child => 0.68,
        }
    }

    /// Width / height of a trimmed idle figure, used until the real sprite is decoded (estimated
    /// from the installed kits).
    pub fn nominal_aspect(self) -> f32 {
        match self {
            MemberRole::Adult | MemberRole::Guest => 0.32,
            MemberRole::Child => 0.45,
            MemberRole::Pet => 0.66,
        }
    }

    /// Children and pets stand in the front row.
    pub fn is_front(self) -> bool {
        matches!(self, MemberRole::Child | MemberRole::Pet)
    }

    fn z_base(self) -> i32 {
        match self {
            MemberRole::Adult | MemberRole::Guest => 10,
            MemberRole::Child => 20,
            MemberRole::Pet => 30,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            MemberRole::Adult => "adult",
            MemberRole::Child => "child",
            MemberRole::Pet => "pet",
            MemberRole::Guest => "guest",
        }
    }
}

/// Where a presence entry comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresenceSource {
    /// `person.*`, home when its state is `"home"`.
    Person,
    /// `input_boolean.<slug>_home` for a person, home when `"on"`.
    HomeFlag,
    /// `input_boolean.<slug>_home` for a pet, home when `"on"`.
    PetFlag,
}

/// Optional household mappings. Roles and real heights can also be declared in `character.toml`.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PresenceConfig {
    /// Kit slug, entity ID or member slug → role. Unlabelled matched kits default to adult.
    pub roles: HashMap<String, MemberRole>,
    /// Optional real-world height in cm per kit slug, entity ID, or member slug (e.g. `180`, `155`)
    /// so adults and family members stand in true relative proportions during a Family Gathering.
    pub heights: HashMap<String, u16>,
    /// Explicit entity ID → kit slug.
    pub aliases: HashMap<String, String>,
    pub guest_entity: Option<String>,
    pub occupancy_entity: Option<String>,
}

impl PresenceConfig {
    /// Declarative role lookup for an installed character kit slug (defaults to `Adult`).
    pub fn role_for_kit(&self, kit_id: &str) -> MemberRole {
        let needle = kit_id.trim().to_ascii_lowercase();
        self.roles
            .iter()
            .find(|(k, _)| k.trim().to_ascii_lowercase() == needle)
            .map(|(_, r)| *r)
            .unwrap_or(MemberRole::Adult)
    }

    /// Declarative height lookup in centimetres (case-insensitive key match).
    pub fn height_cm_for(&self, key: &str) -> Option<u16> {
        let needle = key.trim().to_ascii_lowercase();
        self.heights
            .iter()
            .find(|(k, _)| k.trim().to_ascii_lowercase() == needle)
            .map(|(_, h)| *h)
            .filter(|h| *h > 0)
    }
}

/// One HA entity state, borrowed from a `/api/states` array or a WebSocket `state_changed`.
#[derive(Debug, Clone, Copy)]
pub struct HaEntity<'a> {
    pub entity_id: &'a str,
    pub state: &'a str,
    pub friendly_name: Option<&'a str>,
}

impl<'a> HaEntity<'a> {
    /// Reads `{"entity_id", "state", "attributes": {"friendly_name"}}`.
    pub fn from_json(v: &'a Value) -> Option<Self> {
        Some(Self {
            entity_id: v.get("entity_id")?.as_str()?,
            state: v.get("state")?.as_str()?,
            friendly_name: v
                .get("attributes")
                .and_then(|a| a.get("friendly_name"))
                .and_then(Value::as_str),
        })
    }
}

/// A household presence row (everyone tracked, home or not): the Mint Home presence strip.
#[derive(Debug, Clone, PartialEq)]
pub struct PresenceEntry {
    pub entity_id: String,
    pub name: String,
    pub source: PresenceSource,
    pub home: bool,
    /// Matching installed kit, if any (members without a kit stay off stage).
    pub slug: Option<String>,
    pub pack_dir: Option<PathBuf>,
    pub role: MemberRole,
    pub height_cm: Option<u16>,
}

/// A present member with an installed kit: who stands on stage.
#[derive(Debug, Clone, PartialEq)]
pub struct GatheringMember {
    pub slug: String,
    pub name: String,
    pub entity_id: String,
    pub role: MemberRole,
    pub height_cm: Option<u16>,
    pub pack_dir: PathBuf,
}

/// What the stage-left area shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StageMode {
    /// Characters hidden: the pure `#000000` Flip Clock.
    Off,
    /// The classic single full-size character (`CharacterSwitcher`).
    Single,
    /// 2–5 present members as pre-scaled idle sprites (`QuackFamilyStage`).
    FamilyGathering,
}

impl StageMode {
    pub fn as_str(self) -> &'static str {
        match self {
            StageMode::Off => "off",
            StageMode::Single => "single",
            StageMode::FamilyGathering => "gathering",
        }
    }
}

/// One raw HA entity feeding a deduplicated [`PresenceEntry`].
#[derive(Debug, Clone, PartialEq)]
struct RawPresenceSource {
    entity_id: String,
    canonical_key: String,
    source: PresenceSource,
    role: MemberRole,
    home: bool,
}

/// Who is home, parsed from Home Assistant.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PresenceRoster {
    /// Tracked members, people first, deduplicated by household member/slug, in entity-ID order
    /// within each group.
    pub entries: Vec<PresenceEntry>,
    /// The configured guest helper is on.
    pub guest_mode: bool,
    aggregate_home: Option<bool>,
    unknown_people: HashSet<String>,
    raw_sources: Vec<RawPresenceSource>,
    installed: Vec<GatheringMember>,
    guest_entity: Option<String>,
    occupancy_entity: Option<String>,
}

impl PresenceRoster {
    /// Parses a `/api/states` JSON array (non-arrays give an empty roster).
    pub fn from_ha_states(
        states: &Value,
        kits: &[CharacterPackMeta],
        cfg: &PresenceConfig,
    ) -> Self {
        let entities = states
            .as_array()
            .map(|a| a.iter().filter_map(HaEntity::from_json).collect::<Vec<_>>())
            .unwrap_or_default();
        Self::from_entities(entities, kits, cfg)
    }

    /// Builds the roster from HA entity states and the installed kits.
    pub fn from_entities<'a>(
        entities: impl IntoIterator<Item = HaEntity<'a>>,
        kits: &[CharacterPackMeta],
        cfg: &PresenceConfig,
    ) -> Self {
        let kit_roles: HashMap<&str, MemberRole> = kits
            .iter()
            .filter_map(|kit| kit_role(&kit.dir).map(|role| (kit.id.as_str(), role)))
            .collect();
        let kit_heights: HashMap<&str, u16> = kits
            .iter()
            .filter_map(|kit| kit_height_cm(&kit.dir).map(|cm| (kit.id.as_str(), cm)))
            .collect();
        let mut roster = Self {
            guest_entity: cfg.guest_entity.clone(),
            occupancy_entity: cfg.occupancy_entity.clone(),
            installed: kits
                .iter()
                .map(|kit| GatheringMember {
                    slug: kit.id.clone(),
                    name: kit.name.clone(),
                    entity_id: String::new(),
                    role: cfg
                        .roles
                        .get(&kit.id)
                        .or_else(|| kit_roles.get(kit.id.as_str()))
                        .copied()
                        .unwrap_or(MemberRole::Adult),
                    height_cm: cfg
                        .height_cm_for(&kit.id)
                        .or_else(|| kit_heights.get(kit.id.as_str()).copied()),
                    pack_dir: kit.dir.clone(),
                })
                .collect(),
            ..Self::default()
        };
        for e in entities {
            match e.entity_id {
                id if cfg.guest_entity.as_deref() == Some(id) => roster.guest_mode = is_on(e.state),
                id if cfg.occupancy_entity.as_deref() == Some(id) => {
                    roster.aggregate_home = binary_state(e.state)
                }
                _ => {
                    let (slug, person) = if let Some(slug) = e.entity_id.strip_prefix("person.") {
                        (slug, true)
                    } else if let Some(slug) = e
                        .entity_id
                        .strip_prefix("input_boolean.")
                        .and_then(|name| name.strip_suffix("_home"))
                    {
                        (slug, false)
                    } else {
                        continue;
                    };
                    let kit = match cfg.aliases.get(e.entity_id) {
                        Some(alias) => find_kit(kits, alias),
                        None if person => person_kit(kits, slug, e.friendly_name),
                        None => find_kit(kits, slug).or_else(|| find_kit(kits, &slugify(slug))),
                    };
                    let role = cfg
                        .roles
                        .get(e.entity_id)
                        .or_else(|| cfg.roles.get(slug))
                        .or_else(|| kit.and_then(|k| cfg.roles.get(&k.id)))
                        .or_else(|| kit.and_then(|k| kit_roles.get(k.id.as_str())));
                    // A generic helper like `vacation_home` needs a kit match or an explicit role.
                    if !person && kit.is_none() && role.is_none() {
                        continue;
                    }
                    let role = role.copied().unwrap_or(MemberRole::Adult);
                    let source = match (person, role) {
                        (true, _) => PresenceSource::Person,
                        (false, MemberRole::Pet) => PresenceSource::PetFlag,
                        (false, _) => PresenceSource::HomeFlag,
                    };
                    let (home, known) = member_state(source, e.state);
                    if role != MemberRole::Pet && !known {
                        roster.unknown_people.insert(e.entity_id.to_string());
                    }
                    let height_cm = cfg
                        .height_cm_for(e.entity_id)
                        .or_else(|| cfg.height_cm_for(slug))
                        .or_else(|| kit.and_then(|k| cfg.height_cm_for(&k.id)))
                        .or_else(|| kit.and_then(|k| kit_heights.get(k.id.as_str()).copied()));
                    let next = entry(e, slug, source, home, kit, role, height_cm);
                    let canonical_key = entry_canonical_key(&next, slug);
                    roster.raw_sources.push(RawPresenceSource {
                        entity_id: next.entity_id.clone(),
                        canonical_key: canonical_key.clone(),
                        source,
                        role,
                        home,
                    });
                    if let Some(existing) = roster
                        .entries
                        .iter_mut()
                        .find(|existing| entry_canonical_key(existing, "") == canonical_key)
                    {
                        existing.home |= next.home;
                        // Prefer `person.*` metadata/entity_id over a companion `*_home` boolean
                        // while keeping `Pet` role and matched kit if either source has them.
                        if existing.source != PresenceSource::Person
                            && next.source == PresenceSource::Person
                        {
                            existing.entity_id = next.entity_id;
                            existing.name = next.name;
                            if existing.role != MemberRole::Pet {
                                existing.source = next.source;
                            }
                        }
                        if existing.slug.is_none() && next.slug.is_some() {
                            existing.slug = next.slug;
                            existing.pack_dir = next.pack_dir;
                        }
                        if existing.height_cm.is_none() && next.height_cm.is_some() {
                            existing.height_cm = next.height_cm;
                        }
                        if existing.role != MemberRole::Pet && next.role == MemberRole::Pet {
                            existing.role = MemberRole::Pet;
                            existing.source = PresenceSource::PetFlag;
                        }
                    } else {
                        roster.entries.push(next);
                    }
                }
            }
        }
        roster.entries.sort_by(|a, b| {
            (a.role == MemberRole::Pet, &a.name, &a.entity_id)
                .cmp(&(b.role == MemberRole::Pet, &b.name, &b.entity_id))
        });
        roster
    }

    /// Applies one WebSocket `state_changed`. New members need a fresh [`Self::from_entities`].
    pub fn apply_state(&mut self, entity_id: &str, state: &str) -> bool {
        match entity_id {
            id if self.guest_entity.as_deref() == Some(id) => {
                let on = is_on(state);
                return std::mem::replace(&mut self.guest_mode, on) != on;
            }
            id if self.occupancy_entity.as_deref() == Some(id) => {
                let home = binary_state(state);
                return std::mem::replace(&mut self.aggregate_home, home) != home;
            }
            _ => {}
        }
        let Some(raw) = self
            .raw_sources
            .iter_mut()
            .find(|s| s.entity_id == entity_id)
        else {
            return false;
        };
        let (home, known) = member_state(raw.source, state);
        let role = raw.role;
        let canonical_key = raw.canonical_key.clone();
        let availability_changed = role != MemberRole::Pet
            && if known {
                self.unknown_people.remove(entity_id)
            } else {
                self.unknown_people.insert(entity_id.to_string())
            };
        let changed = home != raw.home || availability_changed;
        raw.home = home;
        let combined_home = self
            .raw_sources
            .iter()
            .any(|s| s.canonical_key == canonical_key && s.home);
        if let Some(e) = self
            .entries
            .iter_mut()
            .find(|e| entry_canonical_key(e, "") == canonical_key)
        {
            e.home = combined_home;
        }
        changed
    }

    /// Deduplicated household entries ready for the "Who's home" presence strip.
    pub fn display_entries(&self) -> &[PresenceEntry] {
        &self.entries
    }

    /// Tracked people at home, one row per kit when HA provides multiple presence sources.
    pub fn people_home(&self) -> impl Iterator<Item = &PresenceEntry> {
        let mut seen = HashSet::new();
        self.entries.iter().filter(move |e| {
            e.role != MemberRole::Pet
                && e.home
                && seen.insert(e.slug.as_deref().unwrap_or(&e.entity_id))
        })
    }

    pub fn anyone_home(&self) -> bool {
        self.guest_mode || self.aggregate_home == Some(true) || self.people_home().next().is_some()
    }

    /// True when human occupancy is known and all tracked humans are away.
    pub fn everyone_left(&self) -> bool {
        (self.aggregate_home == Some(false)
            || self.entries.iter().any(|e| e.role != MemberRole::Pet))
            && self.unknown_people.is_empty()
            && !self.anyone_home()
    }

    /// Present household kits, people first, de-duplicated and capped at [`MAX_GATHERING`].
    pub fn gathering(&self) -> Vec<GatheringMember> {
        self.gathering_with_selection(true, &[], &BTreeSet::new())
    }

    /// Pinned kits take priority and work offline. Auto-sync fills empty slots with present kits.
    /// Explicitly disabled characters are always excluded from both pinned and automatic slots.
    pub fn gathering_with_selection(
        &self,
        auto_sync: bool,
        custom: &[String],
        disabled: &BTreeSet<String>,
    ) -> Vec<GatheringMember> {
        let mut seen = HashSet::new();
        let pinned = custom
            .iter()
            .filter(|id| !disabled.contains(*id))
            .filter_map(|id| self.installed.iter().find(|kit| kit.slug == *id).cloned());
        let automatic = self
            .entries
            .iter()
            .filter(|e| auto_sync && e.home)
            .filter_map(|e| {
                let (slug, dir) = (e.slug.as_ref()?, e.pack_dir.as_ref()?);
                if slug.eq_ignore_ascii_case("alfred") || disabled.contains(slug) {
                    return None;
                }
                Some(GatheringMember {
                    slug: slug.clone(),
                    name: e.name.clone(),
                    entity_id: e.entity_id.clone(),
                    role: e.role,
                    height_cm: e.height_cm,
                    pack_dir: dir.clone(),
                })
            });
        pinned
            .chain(automatic)
            .filter(|member| seen.insert(member.slug.clone()))
            .take(MAX_GATHERING)
            .collect()
    }

    /// The only present member with a kit, when exactly one is home (Wave 2 may make it the
    /// active `Single` character).
    pub fn single_member(&self) -> Option<GatheringMember> {
        let mut g = self.gathering();
        (g.len() == 1).then(|| g.remove(0))
    }

    /// The lone selected member under explicit auto-sync / pinned / disabled settings, so manual
    /// mode with 1 enabled character cleanly resolves to that single character on stage.
    pub fn single_member_with_selection(
        &self,
        auto_sync: bool,
        custom: &[String],
        disabled: &BTreeSet<String>,
    ) -> Option<GatheringMember> {
        let mut g = self.gathering_with_selection(auto_sync, custom, disabled);
        (g.len() == 1).then(|| g.remove(0))
    }
}

impl StageMode {
    /// `character_visible`: the household's Characters switch. `gathering_enabled`: the Family
    /// Gathering setting. A group of 2–5 members enters `FamilyGathering`; 1 member (or manual
    /// single-character fallback) stays on the classic `Single` stage.
    pub fn resolve(
        character_visible: bool,
        gathering_enabled: bool,
        members: &[GatheringMember],
    ) -> StageMode {
        if !character_visible {
            return StageMode::Off;
        }
        if gathering_enabled && members.len() >= 2 {
            StageMode::FamilyGathering
        } else {
            StageMode::Single
        }
    }
}

/// Strips a trailing `" Home"` / `" home"` suffix from HA helper names (`"Pup Home"` → `"Pup"`).
fn clean_display_name(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() > 5 && trimmed[trimmed.len() - 5..].eq_ignore_ascii_case(" home") {
        trimmed[..trimmed.len() - 5].trim_end().to_string()
    } else {
        trimmed.to_string()
    }
}

fn entry_canonical_key(entry: &PresenceEntry, fallback_slug: &str) -> String {
    if let Some(slug) = &entry.slug {
        return slug.to_ascii_lowercase();
    }
    let from_name = slugify(&clean_display_name(&entry.name));
    if !from_name.is_empty() {
        return from_name;
    }
    if !fallback_slug.is_empty() {
        return slugify(fallback_slug);
    }
    entry.entity_id.to_ascii_lowercase()
}

fn entry(
    e: HaEntity<'_>,
    slug: &str,
    source: PresenceSource,
    home: bool,
    kit: Option<&CharacterPackMeta>,
    role: MemberRole,
    height_cm: Option<u16>,
) -> PresenceEntry {
    let name = e
        .friendly_name
        .map(clean_display_name)
        .filter(|n| !n.is_empty())
        .or_else(|| kit.map(|k| k.name.clone()))
        .unwrap_or_else(|| title_case(slug));
    PresenceEntry {
        entity_id: e.entity_id.to_string(),
        name,
        source,
        home,
        slug: kit.map(|k| k.id.clone()),
        pack_dir: kit.map(|k| k.dir.clone()),
        role,
        height_cm,
    }
}

fn kit_role(pack_dir: &Path) -> Option<MemberRole> {
    let raw = std::fs::read_to_string(pack_dir.join("character.toml")).ok()?;
    let manifest: toml::Table = raw.parse().ok()?;
    manifest_role(&manifest)
}

fn kit_height_cm(pack_dir: &Path) -> Option<u16> {
    let raw = std::fs::read_to_string(pack_dir.join("character.toml")).ok()?;
    let manifest: toml::Table = raw.parse().ok()?;
    manifest_height_cm(&manifest)
}

fn manifest_height_cm(manifest: &toml::Table) -> Option<u16> {
    let cm = manifest
        .get("presence")
        .and_then(|presence| presence.get("height_cm"))
        .or_else(|| manifest.get("height_cm"))?
        .as_integer()?;
    u16::try_from(cm).ok().filter(|v| *v > 0)
}

fn manifest_role(manifest: &toml::Table) -> Option<MemberRole> {
    let role = manifest
        .get("presence")
        .and_then(|presence| presence.get("role"))
        .or_else(|| manifest.get("role"))?
        .as_str()?;
    match role.trim().to_ascii_lowercase().as_str() {
        "adult" => Some(MemberRole::Adult),
        "child" => Some(MemberRole::Child),
        "pet" => Some(MemberRole::Pet),
        "guest" => Some(MemberRole::Guest),
        _ => None,
    }
}

fn person_kit<'k>(
    kits: &'k [CharacterPackMeta],
    slug: &str,
    friendly_name: Option<&str>,
) -> Option<&'k CharacterPackMeta> {
    let friendly_slug = friendly_name.map(slugify);
    [
        Some(slug.to_string()),
        Some(slugify(slug)),
        friendly_slug,
        friendly_name
            .and_then(|name| name.split_whitespace().next())
            .map(slugify),
        slug.split_once('_').map(|(first, _)| first.to_string()),
    ]
    .into_iter()
    .flatten()
    .find_map(|candidate| find_kit(kits, &candidate))
}

fn member_state(source: PresenceSource, state: &str) -> (bool, bool) {
    if source == PresenceSource::Person {
        let unknown = state.is_empty()
            || state.eq_ignore_ascii_case("unknown")
            || state.eq_ignore_ascii_case("unavailable");
        (state.eq_ignore_ascii_case("home"), !unknown)
    } else {
        let home = binary_state(state);
        (home == Some(true), home.is_some())
    }
}

fn binary_state(state: &str) -> Option<bool> {
    if is_on(state) {
        Some(true)
    } else if state.eq_ignore_ascii_case("off") {
        Some(false)
    } else {
        None
    }
}

fn is_on(state: &str) -> bool {
    state.eq_ignore_ascii_case("on")
}

fn find_kit<'k>(kits: &'k [CharacterPackMeta], slug: &str) -> Option<&'k CharacterPackMeta> {
    if slug.is_empty() || slug.eq_ignore_ascii_case("alfred") {
        return None;
    }
    kits.iter().find(|k| k.id.eq_ignore_ascii_case(slug))
}

/// `"Alex Smith"` → `"alex-smith"` (kit IDs are lowercase ASCII slugs).
fn slugify(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_end_matches('-').to_string()
}

fn title_case(s: &str) -> String {
    s.split('_')
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut c = w.chars();
            c.next()
                .map(|f| f.to_uppercase().chain(c).collect::<String>())
                .unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

// ---- Layout ---------------------------------------------------------------------------------

/// One member's box on stage, in screen pixels (top-left origin). Higher `z_order` draws on top.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GatheringSlot {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub z_order: i32,
}

impl GatheringSlot {
    pub fn right(&self) -> i32 {
        self.x + self.width
    }
    pub fn bottom(&self) -> i32 {
        self.y + self.height
    }
}

/// Layout input: a member's role, optional real-world height in cm, and its sprite's width / height
/// (use [`MemberRole::nominal_aspect`] until the sprite is decoded).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LayoutMember {
    pub role: MemberRole,
    pub aspect: f32,
    pub height_cm: Option<u16>,
}

impl LayoutMember {
    pub fn nominal(role: MemberRole) -> Self {
        Self {
            role,
            aspect: role.nominal_aspect(),
            height_cm: None,
        }
    }

    pub fn with_height(role: MemberRole, height_cm: u16) -> Self {
        Self {
            role,
            aspect: role.nominal_aspect(),
            height_cm: Some(height_cm),
        }
    }
}

/// Places up to [`MAX_GATHERING`] members in three overlapping depth layers, in input order.
/// Each layer fits independently so a child or pet in front does not shrink the adults.
pub fn layout_gathering(members: &[LayoutMember]) -> Vec<GatheringSlot> {
    layout_gathering_in(members, false)
}

pub fn layout_gathering_in(members: &[LayoutMember], portrait: bool) -> Vec<GatheringSlot> {
    let n = members.len().min(MAX_GATHERING);
    if n == 0 {
        return Vec::new();
    }
    let members = &members[..n];
    let area = if portrait {
        PORTRAIT_GATHERING_STAGE
    } else if n == 1 {
        SINGLE_STAGE
    } else {
        GATHERING_STAGE
    };
    let back_row_feet = area.bottom() - 46;
    let child_row_feet = area.bottom() - 10;
    let center = area.x + area.width / 2;
    let mut slots = vec![
        GatheringSlot {
            x: 0,
            y: 0,
            width: 0,
            height: 0,
            z_order: 0
        };
        n
    ];

    let reference_cm = members
        .iter()
        .filter_map(|m| m.height_cm)
        .filter(|&cm| cm > 0)
        .max()
        .map(|cm| f32::from(cm.max(175)))
        .unwrap_or(180.0);

    let mut back_left = None;
    let mut back_right = None;
    let children_and_pets = members.iter().any(|m| m.role == MemberRole::Child)
        && members.iter().any(|m| m.role == MemberRole::Pet);
    for layer in [10, 20, 30] {
        let row: Vec<_> = members
            .iter()
            .enumerate()
            .filter(|(_, m)| m.role.z_base() == layer)
            .collect();
        if row.is_empty() {
            continue;
        }
        let mut natural = Vec::with_capacity(row.len());
        let mut right = 0.0;
        let mut previous_width = 0.0f32;
        for &(_, member) in &row {
            let height = match member.height_cm {
                Some(cm) if cm > 0 => (MAX_UNIT_HEIGHT as f32 * (f32::from(cm) / reference_cm))
                    .clamp(160.0, MAX_UNIT_HEIGHT as f32),
                _ => member.role.stage_height() as f32,
            };
            let aspect = if member.aspect.is_finite() && member.aspect > 0.0 {
                member.aspect.clamp(0.15, 1.6)
            } else {
                member.role.nominal_aspect()
            };
            let width = height * aspect;
            let left = right - ROW_OVERLAP * previous_width.min(width);
            natural.push((left, width, height));
            right = left + width;
            previous_width = width;
        }
        let scale = (area.width as f32 / right).min(1.0);
        let row_width = (right * scale).round() as i32;
        let row_left = match layer {
            20 => back_right
                .unwrap_or(center - row_width / 2 + if children_and_pets { 72 } else { 0 }),
            30 => back_left.map_or(
                center - row_width / 2 - if children_and_pets { 72 } else { 0 },
                |right| right - row_width,
            ),
            _ => center - row_width / 2,
        }
        .clamp(area.x, area.right() - row_width);

        for (rank, ((i, _), (left, width, height))) in row.into_iter().zip(natural).enumerate() {
            let x = row_left + (left * scale).round() as i32;
            let right = row_left + ((left + width) * scale).round() as i32;
            let height = (height * scale).round() as i32;
            let feet = match layer {
                20 => child_row_feet,
                30 => area.bottom(),
                _ => back_row_feet,
            };
            slots[i] = GatheringSlot {
                x,
                y: feet - height,
                width: right - x,
                height,
                z_order: layer + rank as i32,
            };
            if layer == 10 {
                // Leave the adults' faces and most of each silhouette visible behind the front.
                back_left.get_or_insert(x + (right - x) * 2 / 5);
                back_right = Some((x + right) / 2 + 8);
            }
        }
    }

    let left = slots.iter().map(|s| s.x).min().unwrap();
    let right = slots.iter().map(GatheringSlot::right).max().unwrap();
    let shift = center - (left + right) / 2;
    for slot in &mut slots {
        slot.x += shift;
    }
    slots
}

/// [`layout_gathering`] for gathering members with their decoded sprite aspects (members whose
/// sprite is not decoded yet use the role's nominal aspect).
pub fn layout_members(
    members: &[GatheringMember],
    aspect_of: impl Fn(&GatheringMember) -> Option<f32>,
) -> Vec<GatheringSlot> {
    layout_members_in(members, false, aspect_of)
}

pub fn layout_members_in(
    members: &[GatheringMember],
    portrait: bool,
    aspect_of: impl Fn(&GatheringMember) -> Option<f32>,
) -> Vec<GatheringSlot> {
    let input: Vec<LayoutMember> = members
        .iter()
        .map(|m| LayoutMember {
            role: m.role,
            aspect: aspect_of(m).unwrap_or_else(|| m.role.nominal_aspect()),
            height_cm: m.height_cm,
        })
        .collect();
    layout_gathering_in(&input, portrait)
}

// ---- RAM-safe pre-scaled idle sprites -------------------------------------------------------

/// Decodes `pack_dir`'s idle pose, trims it to the figure, scales it to `target_height` (never
/// up) and keys the background plate to transparent RGBA. Pure and `Send`: runs on the
/// `gathering-sprites` thread, never on the UI thread.
fn decode_idle_sprite(pack_dir: &Path, target_height: u32) -> Result<DecodedRgba, String> {
    let character = character::load(pack_dir).map_err(|errs| errs.join("; "))?;
    let (rel, crop) = character.pose(State::Idle);
    let bg = character.background;
    let (width, height) = character.pose_size;
    if u64::from(width) * u64::from(height) > MAX_SOURCE_BYTES as u64 / 4 {
        return Err("idle pose exceeds decoded size limit".into());
    }
    let mut full = decode_cropped_rgba(&pack_dir.join(rel), crop, bg, true)?;
    key_plate(&mut full, bg);
    let trimmed = trim_to_figure(full, bg);
    // Retain one texture pixel per display pixel for typical portraits while bounding the
    // RGBA allocation even for unusually wide poses. Five such textures fit in the cache.
    let aspect = f64::from(trimmed.width) / f64::from(trimmed.height);
    let budget_height = (f64::from(MAX_SPRITE_PIXELS) / aspect).sqrt() as u32;
    let max_height = target_height.min(budget_height).max(1);
    let max_width = (MAX_SPRITE_PIXELS / max_height).min(GATHERING_STAGE.width as u32);
    Ok(downscale_box(&trimmed, max_width, max_height))
}

fn is_figure(px: &[u8], bg: Rgb) -> bool {
    let t = PLATE_TOLERANCE.saturating_mul(2);
    px[3] > 16 && (px[0].abs_diff(bg.0) > t || px[1].abs_diff(bg.1) > t || px[2].abs_diff(bg.2) > t)
}

/// Crops `img` to the bounding box of its figure pixels (rows/columns with ≥ 2 of them, so a
/// stray speck never widens the box); unchanged when nothing is found.
fn trim_to_figure(img: DecodedRgba, bg: Rgb) -> DecodedRgba {
    let (w, h) = (img.width as usize, img.height as usize);
    let mut cols = vec![0u32; w];
    let mut rows = vec![0u32; h];
    for (y, row_count) in rows.iter_mut().enumerate() {
        for (x, col_count) in cols.iter_mut().enumerate() {
            let off = (y * w + x) * 4;
            if is_figure(&img.pixels[off..off + 4], bg) {
                *col_count += 1;
                *row_count += 1;
            }
        }
    }
    let span = |v: &[u32]| {
        let first = v.iter().position(|&c| c >= 2)?;
        let last = v.iter().rposition(|&c| c >= 2)?;
        Some((first, last + 1))
    };
    let (Some((x0, x1)), Some((y0, y1))) = (span(&cols), span(&rows)) else {
        return img;
    };
    let (tw, th) = (x1 - x0, y1 - y0);
    let mut pixels = Vec::with_capacity(tw * th * 4);
    for y in y0..y1 {
        let start = (y * w + x0) * 4;
        pixels.extend_from_slice(&img.pixels[start..start + tw * 4]);
    }
    DecodedRgba {
        width: tw as u32,
        height: th as u32,
        pixels,
    }
}

/// Background-plate pixels become fully transparent so sprites sit on any stage colour.
fn key_plate(img: &mut DecodedRgba, bg: Rgb) {
    let t = PLATE_TOLERANCE;
    for p in img.pixels.chunks_exact_mut(4) {
        if p[0].abs_diff(bg.0) <= t && p[1].abs_diff(bg.1) <= t && p[2].abs_diff(bg.2) <= t {
            p.copy_from_slice(&[0, 0, 0, 0]);
        }
    }
}

/// Byte-budgeted least-recently-used cache.
#[derive(Debug)]
pub struct SpriteLru<K, V> {
    budget_bytes: usize,
    used_bytes: usize,
    /// Front = least recently used.
    order: VecDeque<K>,
    items: HashMap<K, (V, usize)>,
}

impl<K: Clone + Eq + std::hash::Hash, V> SpriteLru<K, V> {
    pub fn new(budget_bytes: usize) -> Self {
        Self {
            budget_bytes,
            used_bytes: 0,
            order: VecDeque::new(),
            items: HashMap::new(),
        }
    }

    pub fn used_bytes(&self) -> usize {
        self.used_bytes
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn contains(&self, k: &K) -> bool {
        self.items.contains_key(k)
    }

    /// Returns the value without changing the recency order.
    pub fn peek(&self, k: &K) -> Option<&V> {
        self.items.get(k).map(|(v, _)| v)
    }

    /// Returns the value and marks it most recently used.
    pub fn get(&mut self, k: &K) -> Option<&V> {
        if self.items.contains_key(k) {
            self.touch(k);
        }
        self.items.get(k).map(|(v, _)| v)
    }

    /// Inserts `v`, evicting least recently used entries to stay in budget.
    pub fn insert(&mut self, k: K, v: V, bytes: usize) -> bool {
        if bytes > self.budget_bytes {
            return false;
        }
        self.remove(&k);
        while self.used_bytes > self.budget_bytes - bytes {
            let Some(old) = self.order.pop_front() else {
                break;
            };
            if let Some((_, b)) = self.items.remove(&old) {
                self.used_bytes -= b;
            }
        }
        self.used_bytes += bytes;
        self.order.push_back(k.clone());
        self.items.insert(k, (v, bytes));
        true
    }

    pub fn remove(&mut self, k: &K) -> Option<V> {
        let (v, b) = self.items.remove(k)?;
        self.used_bytes -= b;
        self.order.retain(|o| o != k);
        Some(v)
    }

    pub fn clear(&mut self) {
        self.items.clear();
        self.order.clear();
        self.used_bytes = 0;
    }

    fn touch(&mut self, k: &K) {
        if let Some(pos) = self.order.iter().position(|o| o == k) {
            if let Some(key) = self.order.remove(pos) {
                self.order.push_back(key);
            }
        }
    }
}

/// Cache key: the kit directory and the pre-scaled height.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SpriteKey {
    pub pack_dir: PathBuf,
    pub height: u32,
}

impl SpriteKey {
    pub fn for_member(m: &GatheringMember) -> Self {
        Self {
            pack_dir: m.pack_dir.clone(),
            height: m.role.stage_height() as u32,
        }
    }
}

/// A decoded, pre-scaled idle sprite ready for `QuackFamilyStage` (UI thread only).
#[derive(Clone)]
pub struct IdleSprite {
    pub image: Image,
    pub width: u32,
    pub height: u32,
    pub bytes: usize,
}

impl IdleSprite {
    pub fn aspect(&self) -> f32 {
        self.width as f32 / self.height.max(1) as f32
    }
}

struct SpriteRequest {
    key: SpriteKey,
}

struct SpriteResult {
    key: SpriteKey,
    outcome: Result<DecodedRgba, String>,
}

/// Off-UI-thread idle sprite loader + LRU cache. The UI thread calls [`Self::request`] whenever
/// the gathering changes and [`Self::poll`] from its 20 ms drain timer; decoded RGBA becomes a
/// `slint::Image` exactly once and is then shared by reference.
pub struct GatheringSpriteLoader {
    tx: Sender<SpriteRequest>,
    rx: Receiver<SpriteResult>,
    cache: SpriteLru<SpriteKey, IdleSprite>,
    desired: Vec<SpriteKey>,
    pending: VecDeque<SpriteKey>,
    in_flight: Option<SpriteKey>,
    discard_in_flight: bool,
}

impl GatheringSpriteLoader {
    /// Spawns the `gathering-sprites` worker with a cache of `budget_bytes`
    /// ([`SPRITE_CACHE_BUDGET_BYTES`] by default).
    pub fn new(budget_bytes: usize) -> Result<Self, String> {
        let (tx, worker_rx) = mpsc::channel::<SpriteRequest>();
        let (worker_tx, rx) = mpsc::channel::<SpriteResult>();
        std::thread::Builder::new()
            .name("gathering-sprites".into())
            .spawn(move || {
                while let Ok(req) = worker_rx.recv() {
                    let outcome = decode_idle_sprite(&req.key.pack_dir, req.key.height);
                    if worker_tx
                        .send(SpriteResult {
                            key: req.key,
                            outcome,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            })
            .map_err(|e| format!("gathering-sprites thread: {e}"))?;
        Ok(Self {
            tx,
            rx,
            cache: SpriteLru::new(budget_bytes),
            desired: Vec::new(),
            pending: VecDeque::new(),
            in_flight: None,
            discard_in_flight: false,
        })
    }

    /// Sets the desired gathering and starts decoding missing sprites in the background.
    pub fn request(&mut self, members: &[GatheringMember]) {
        let mut desired = Vec::with_capacity(MAX_GATHERING);
        for member in members.iter().take(MAX_GATHERING) {
            let key = SpriteKey::for_member(member);
            if !desired.contains(&key) {
                desired.push(key);
            }
        }
        if self.desired == desired {
            return;
        }
        self.pending = desired
            .iter()
            .filter(|key| {
                self.cache.get(key).is_none()
                    && (self.discard_in_flight || self.in_flight.as_ref() != Some(key))
            })
            .cloned()
            .collect();
        self.desired = desired;
        self.start_next();
    }

    fn start_next(&mut self) {
        // One outstanding decode bounds the size of the result channel even if the UI stalls.
        if self.in_flight.is_some() {
            return;
        }
        if let Some(key) = self.pending.pop_front() {
            if self.tx.send(SpriteRequest { key: key.clone() }).is_ok() {
                self.in_flight = Some(key);
            } else {
                self.pending.clear();
            }
        }
    }

    /// Drains a finished decode into the cache and starts the next one. Returns true if a
    /// new sprite is available to render.
    pub fn poll(&mut self) -> bool {
        let res = match self.rx.try_recv() {
            Ok(res) => res,
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => {
                self.pending.clear();
                self.in_flight = None;
                return false;
            }
        };
        self.in_flight = None;
        let discard = std::mem::take(&mut self.discard_in_flight);
        self.start_next();
        if discard || !self.desired.contains(&res.key) {
            return false;
        }
        match res.outcome {
            Ok(rgba) => {
                let bytes = rgba.pixels.len();
                if bytes > self.cache.budget_bytes {
                    return false;
                }
                let sprite = IdleSprite {
                    width: rgba.width,
                    height: rgba.height,
                    bytes,
                    image: rgba.into_image(),
                };
                self.cache.insert(res.key, sprite, bytes)
            }
            Err(e) => {
                log::warn!(
                    event = "gathering_sprite_failed",
                    dir = res.key.pack_dir.to_string_lossy().as_ref();
                    "Gathering sprite decode failed: {e}"
                );
                false
            }
        }
    }

    /// The member's sprite, if decoded (marks it recently used).
    pub fn sprite(&mut self, m: &GatheringMember) -> Option<&IdleSprite> {
        self.cache.get(&SpriteKey::for_member(m))
    }

    /// The member's sprite without touching the LRU order (for layout closures).
    pub fn peek(&self, m: &GatheringMember) -> Option<&IdleSprite> {
        self.cache.peek(&SpriteKey::for_member(m))
    }

    /// Whether every requested member has settled. Use `peek` to select the sprites that
    /// decoded successfully, then lay out that subset.
    pub fn all_ready(&self, members: &[GatheringMember]) -> bool {
        members.iter().take(MAX_GATHERING).all(|m| {
            let key = SpriteKey::for_member(m);
            self.cache.contains(&key)
                || (self.desired.contains(&key)
                    && self.in_flight.as_ref() != Some(&key)
                    && !self.pending.contains(&key))
        })
    }

    pub fn cached_bytes(&self) -> usize {
        self.cache.used_bytes()
    }

    /// Drops the cache and pending work. Discards any decode already running when it finishes.
    pub fn clear(&mut self) {
        self.cache.clear();
        self.desired.clear();
        self.pending.clear();
        self.discard_in_flight = self.in_flight.is_some();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const GUEST_MODE_ENTITY: &str = "input_boolean.example_guest";
    const ANYONE_HOME_ENTITY: &str = "binary_sensor.example_occupied";

    mod character_fixtures {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/support/character_fixtures.rs"
        ));
    }

    fn kit(id: &str, name: &str) -> CharacterPackMeta {
        CharacterPackMeta {
            id: id.to_string(),
            name: name.to_string(),
            dir: PathBuf::from(format!("/kits/{id}")),
            background: Rgb(3, 5, 13),
            has_animations: false,
        }
    }

    fn family_kits() -> Vec<CharacterPackMeta> {
        vec![
            kit("alfred", "Alfred"),
            kit("ash", "Ash"),
            kit("maple", "Maple"),
            kit("kit", "Kit"),
            kit("sprout", "Sprout"),
        ]
    }

    fn family_config() -> PresenceConfig {
        PresenceConfig {
            guest_entity: Some(GUEST_MODE_ENTITY.into()),
            occupancy_entity: Some(ANYONE_HOME_ENTITY.into()),
            roles: [
                ("kit".into(), MemberRole::Child),
                ("sprout".into(), MemberRole::Pet),
            ]
            .into(),
            ..PresenceConfig::default()
        }
    }

    fn state(id: &str, s: &str, name: Option<&str>) -> Value {
        match name {
            Some(n) => json!({"entity_id": id, "state": s, "attributes": {"friendly_name": n}}),
            None => json!({"entity_id": id, "state": s, "attributes": {}}),
        }
    }

    fn slugs(g: &[GatheringMember]) -> Vec<&str> {
        g.iter().map(|m| m.slug.as_str()).collect()
    }

    #[test]
    fn parses_people_sprout_flag_and_guest_mode() {
        let states = json!([
            state("person.ash", "home", Some("Ash")),
            state("person.maple", "not_home", Some("Maple")),
            state("person.kit", "home", Some("Kit")),
            state("input_boolean.sprout_home", "on", Some("Sprout home")),
            state(GUEST_MODE_ENTITY, "off", None),
            state("input_boolean.vacation_home", "on", None),
            state("light.kitchen", "on", Some("Kitchen")),
            state("person.grandma", "home", Some("Grandma June")),
        ]);
        let r = PresenceRoster::from_ha_states(&states, &family_kits(), &family_config());

        // vacation_home is not a pet flag; lights are ignored.
        assert_eq!(r.entries.len(), 5);
        assert!(!r.guest_mode);
        let sprout = r
            .entries
            .iter()
            .find(|e| e.entity_id == "input_boolean.sprout_home")
            .unwrap();
        assert_eq!(sprout.source, PresenceSource::PetFlag);
        assert_eq!(sprout.role, MemberRole::Pet);
        assert!(sprout.home);
        let kit = r
            .entries
            .iter()
            .find(|e| e.entity_id == "person.kit")
            .unwrap();
        assert_eq!(kit.role, MemberRole::Child);
        // Grandma is home but has no kit: presence strip only.
        let grandma = r
            .entries
            .iter()
            .find(|e| e.entity_id == "person.grandma")
            .unwrap();
        assert!(grandma.home && grandma.slug.is_none());

        // People first in entity order, then pets.
        assert_eq!(slugs(&r.gathering()), vec!["ash", "kit", "sprout"]);
        assert_eq!(r.people_home().count(), 3);
        assert!(!r.everyone_left());
        assert_eq!(
            StageMode::resolve(true, true, &r.gathering()),
            StageMode::FamilyGathering
        );
    }

    #[test]
    fn sprout_never_blocks_everyone_left() {
        let states = json!([
            state("person.ash", "not_home", None),
            state("person.maple", "work", None),
            state("input_boolean.sprout_home", "on", None),
        ]);
        let mut r = PresenceRoster::from_ha_states(&states, &family_kits(), &family_config());
        assert!(r.everyone_left());
        assert!(!r.anyone_home());
        // Sprout alone is one member: the classic single stage, never a gathering of one.
        assert_eq!(slugs(&r.gathering()), vec!["sprout"]);
        assert_eq!(r.single_member().unwrap().slug, "sprout");
        assert_eq!(
            StageMode::resolve(true, true, &r.gathering()),
            StageMode::Single
        );

        // Incremental WebSocket updates.
        assert!(r.apply_state("person.maple", "home"));
        assert!(!r.apply_state("person.maple", "home"));
        assert!(!r.everyone_left());
        assert!(r.apply_state("input_boolean.sprout_home", "off"));
        assert!(!r.apply_state("person.unknown", "home"));
        assert_eq!(slugs(&r.gathering()), vec!["maple"]);

        assert!(r.apply_state("person.maple", "unavailable"));
        assert!(!r.everyone_left());
        assert!(r.apply_state("person.maple", "not_home"));
        assert!(r.everyone_left());

        // No person tracked at all: never "everyone left".
        let none = PresenceRoster::from_entities([], &family_kits(), &family_config());
        assert!(!none.everyone_left());
    }

    #[test]
    fn guest_mode_and_aggregate_report_occupancy_without_adding_sprites() {
        let mut kits = family_kits();
        kits.push(kit("guest", "Guest"));
        let states = json!([
            state("person.unmapped", "home", None),
            state("person.alfred", "home", None),
            state(GUEST_MODE_ENTITY, "on", None),
            state(ANYONE_HOME_ENTITY, "on", None),
            state("input_boolean.sprout_home", "on", None),
        ]);
        let mut cfg = family_config();
        cfg.aliases
            .insert("person.unmapped".into(), "Alfred".into());
        let mut r = PresenceRoster::from_ha_states(&states, &kits, &cfg);
        assert!(r.guest_mode && r.anyone_home());
        assert_eq!(slugs(&r.gathering()), ["sprout"]);
        assert!(r.apply_state("person.unmapped", "not_home"));
        assert!(r.apply_state("person.alfred", "not_home"));
        assert!(r.apply_state(ANYONE_HOME_ENTITY, "off"));
        assert!(r.anyone_home());
        assert!(r.apply_state(GUEST_MODE_ENTITY, "off"));
        assert!(r.everyone_left());
        assert!(r.apply_state(ANYONE_HOME_ENTITY, "on"));
        assert!(r.anyone_home());
        assert!(!r.apply_state(ANYONE_HOME_ENTITY, "on"));
        assert!(r.apply_state(ANYONE_HOME_ENTITY, "unavailable"));
        assert!(r.everyone_left());
    }

    #[test]
    fn home_helpers_and_people_share_kits_without_counting_pets() {
        let kits = [
            kit("north-star", "North Star"),
            kit("sparrow", "Sparrow"),
            kit("moss", "Moss"),
        ];
        let cfg = PresenceConfig {
            occupancy_entity: Some(ANYONE_HOME_ENTITY.into()),
            roles: [
                ("sparrow".into(), MemberRole::Child),
                ("moss".into(), MemberRole::Pet),
            ]
            .into(),
            ..PresenceConfig::default()
        };
        let states = json!([
            state("input_boolean.north_star_home", "on", None),
            state("person.north_star", "home", None),
            state("input_boolean.sparrow_home", "on", None),
            state("input_boolean.moss_home", "on", None),
            state("person.moss", "home", None),
            state(ANYONE_HOME_ENTITY, "off", None),
        ]);
        let mut r = PresenceRoster::from_ha_states(&states, &kits, &cfg);
        assert_eq!(slugs(&r.gathering()), ["north-star", "sparrow", "moss"]);
        assert_eq!(r.gathering()[1].role, MemberRole::Child);
        assert_eq!(r.people_home().count(), 2);
        assert!(r.apply_state("person.north_star", "work"));
        assert!(r.apply_state("input_boolean.north_star_home", "off"));
        assert!(r.apply_state("input_boolean.sparrow_home", "unavailable"));
        assert!(!r.anyone_home() && !r.everyone_left());
        assert!(r.apply_state("input_boolean.sparrow_home", "off"));
        assert!(r.everyone_left());
        assert_eq!(slugs(&r.gathering()), ["moss"]);
    }

    #[test]
    fn manifests_declare_roles_with_graceful_fallback() {
        for (raw, role) in [
            ("role = 'child'", Some(MemberRole::Child)),
            ("[presence]\nrole = 'Pet'", Some(MemberRole::Pet)),
            ("role = 'adult'", Some(MemberRole::Adult)),
            ("role = 'other'", None),
            ("id = 'figure'", None),
        ] {
            assert_eq!(manifest_role(&raw.parse().unwrap()), role);
        }
    }

    #[test]
    fn maps_people_by_alias_friendly_name_and_object_id_prefix() {
        let mut cfg = PresenceConfig::default();
        cfg.aliases.insert("person.p1".into(), "maple".into());
        let states = json!([
            state("person.ash_example", "home", Some("Ash Example")),
            state("person.p1", "home", Some("Mum")),
            state("person.kid", "home", Some("Kit")),
        ]);
        let r = PresenceRoster::from_ha_states(&states, &family_kits(), &cfg);
        let by_entity: HashMap<&str, Option<&str>> = r
            .entries
            .iter()
            .map(|e| (e.entity_id.as_str(), e.slug.as_deref()))
            .collect();
        assert_eq!(by_entity["person.ash_example"], Some("ash"));
        assert_eq!(by_entity["person.p1"], Some("maple"));
        assert_eq!(by_entity["person.kid"], Some("kit"));
        assert_eq!(
            r.entries
                .iter()
                .find(|e| e.entity_id == "person.p1")
                .unwrap()
                .name,
            "Mum"
        );
    }

    #[test]
    fn pins_take_priority_and_work_without_presence() {
        let kits = family_kits();
        let cfg = family_config();
        let states = json!([
            state("person.ash", "home", None),
            state("person.maple", "home", None),
            state("person.kit", "not_home", None),
        ]);
        let pinned = ["kit", "missing", "kit", "sprout", "alfred"].map(String::from);
        let disabled = BTreeSet::from(["ash".to_string()]);
        let roster = PresenceRoster::from_ha_states(&states, &kits, &cfg);
        let merged = roster.gathering_with_selection(true, &pinned, &disabled);
        assert_eq!(slugs(&merged), ["kit", "sprout", "alfred", "maple"]);
        assert_eq!(merged[0].role, MemberRole::Child);
        assert_eq!(merged[1].role, MemberRole::Pet);
        let manual = roster.gathering_with_selection(false, &pinned, &disabled);
        assert_eq!(slugs(&manual), ["kit", "sprout", "alfred"]);
        let offline = PresenceRoster::from_entities([], &kits, &cfg);
        assert_eq!(
            offline.gathering_with_selection(true, &pinned, &disabled),
            manual
        );
        assert_eq!(
            StageMode::resolve(true, true, &manual),
            StageMode::FamilyGathering
        );

        // Disabled characters always filter pinned slots too.
        let disabled_pinned = BTreeSet::from(["ash".to_string(), "kit".to_string()]);
        let filtered = roster.gathering_with_selection(true, &pinned, &disabled_pinned);
        assert_eq!(slugs(&filtered), ["sprout", "alfred", "maple"]);
        let manual_single = roster.gathering_with_selection(
            false,
            &["kit".to_string(), "sprout".to_string()],
            &disabled_pinned,
        );
        assert_eq!(slugs(&manual_single), ["sprout"]);
        assert_eq!(
            StageMode::resolve(true, true, &manual_single),
            StageMode::Single
        );
        assert_eq!(
            roster
                .single_member_with_selection(
                    false,
                    &["kit".to_string(), "sprout".to_string()],
                    &disabled_pinned,
                )
                .unwrap()
                .slug,
            "sprout"
        );
    }

    #[test]
    fn deduplicates_whos_home_pills_and_strips_home_suffix() {
        let kits = [kit("alex", "Alex"), kit("sam", "Sam"), kit("pup", "Pup")];
        let cfg = PresenceConfig {
            roles: [("pup".into(), MemberRole::Pet)].into(),
            ..PresenceConfig::default()
        };
        let states = json!([
            state("person.alex", "home", Some("Alex")),
            state("person.sam", "home", Some("Sam")),
            state("input_boolean.alex_home", "on", Some("Alex Home")),
            state("input_boolean.pup_home", "on", Some("Pup Home")),
        ]);
        let r = PresenceRoster::from_ha_states(&states, &kits, &cfg);
        let names: Vec<&str> = r.display_entries().iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["Alex", "Sam", "Pup"]);
        assert_eq!(r.entries.len(), 3);
    }

    #[test]
    fn stage_mode_off_and_single_fallbacks() {
        let states = json!([
            state("person.ash", "home", None),
            state("person.maple", "home", None),
        ]);
        let r = PresenceRoster::from_ha_states(&states, &family_kits(), &family_config());
        assert_eq!(
            StageMode::resolve(false, true, &r.gathering()),
            StageMode::Off
        );
        assert_eq!(
            StageMode::resolve(true, false, &r.gathering()),
            StageMode::Single
        );
        assert_eq!(StageMode::resolve(true, true, &[]), StageMode::Single);
        assert_eq!(
            StageMode::resolve(true, true, &r.gathering()),
            StageMode::FamilyGathering
        );
        assert_eq!(
            StageMode::resolve(true, true, &r.gathering()).as_str(),
            "gathering"
        );
    }

    fn mixes() -> Vec<Vec<MemberRole>> {
        use MemberRole::*;
        vec![
            vec![Adult],
            vec![Pet],
            vec![Child],
            vec![Adult, Adult],
            vec![Adult, Pet],
            vec![Child, Pet],
            vec![Adult, Adult, Child],
            vec![Adult, Child, Pet],
            vec![Adult, Adult, Child, Pet],
            vec![Adult, Adult, Guest, Child],
            vec![Adult, Adult, Guest, Child, Pet],
            vec![Adult, Adult, Adult, Adult, Adult],
            vec![Pet, Pet, Pet, Pet, Pet],
        ]
    }

    fn assert_valid(roles: &[MemberRole], slots: &[GatheringSlot]) {
        let area = if roles.len() == 1 {
            SINGLE_STAGE
        } else {
            GATHERING_STAGE
        };
        let clock_left = GATHERING_DESK_CX - COMPACT_CLOCK_WIDTH / 2;
        assert_eq!(slots.len(), roles.len());
        for s in slots {
            assert!(s.width > 0 && s.height > 0, "{roles:?}: empty slot {s:?}");
            assert!(
                s.x >= area.x && s.right() <= area.right(),
                "{roles:?}: x out {s:?}"
            );
            assert!(
                s.y >= area.y && s.bottom() <= area.bottom(),
                "{roles:?}: y out {s:?}"
            );
            assert!(
                s.right() < 680 && s.right() < clock_left,
                "{roles:?}: reaches the clock {s:?}"
            );
            assert!(s.height <= MAX_UNIT_HEIGHT);
        }
        // Balanced: the row is centred in its area (±1 px of rounding).
        let left = slots.iter().map(|s| s.x).min().unwrap() - area.x;
        let right = area.right() - slots.iter().map(|s| s.right()).max().unwrap();
        assert!(
            (left - right).abs() <= 1,
            "{roles:?}: off-centre {left} vs {right}"
        );
        for (role, slot) in roles.iter().zip(slots) {
            assert!((role.z_base()..role.z_base() + MAX_GATHERING as i32).contains(&slot.z_order));
            match role {
                MemberRole::Adult | MemberRole::Guest => {
                    assert!((662..=670).contains(&slot.bottom()))
                }
                MemberRole::Child => assert_eq!(slot.bottom(), 698),
                MemberRole::Pet => assert_eq!(slot.bottom(), 708),
            }
        }
        // Unique stacking order, front rows above adults.
        let z: HashSet<i32> = slots.iter().map(|s| s.z_order).collect();
        assert_eq!(z.len(), slots.len());
    }

    #[test]
    fn layouts_for_one_to_five_are_in_bounds_and_balanced() {
        for roles in mixes() {
            let nominal: Vec<LayoutMember> =
                roles.iter().map(|r| LayoutMember::nominal(*r)).collect();
            assert_valid(&roles, &layout_gathering(&nominal));
            // Extreme real-world aspects (very wide pets, very slim adults) stay valid too.
            for aspect in [f32::NAN, 0.15, 0.3, 0.66, 1.2, 1.6] {
                let input: Vec<LayoutMember> = roles
                    .iter()
                    .map(|r| LayoutMember {
                        role: *r,
                        aspect,
                        height_cm: None,
                    })
                    .collect();
                assert_valid(&roles, &layout_gathering(&input));
            }
        }
        assert!(layout_gathering(&[]).is_empty());
        let six: Vec<LayoutMember> = (0..6)
            .map(|_| LayoutMember::nominal(MemberRole::Adult))
            .collect();
        assert_eq!(layout_gathering(&six).len(), MAX_GATHERING);
    }

    #[test]
    fn group_photo_keeps_adults_large_and_places_child_and_pet_in_front() {
        use MemberRole::*;
        let input = [Adult, Adult, Child, Pet].map(LayoutMember::nominal);
        for n in 1..=input.len() {
            let slots = layout_gathering(&input[..n]);
            assert_eq!(slots[0].height, 552);
            if n >= 2 {
                let [left, right] = [slots[0], slots[1]];
                assert_eq!(right.height, 552);
                let overlap = (left.right() - right.x) as f32 / left.width.min(right.width) as f32;
                assert!((0.18..=0.28).contains(&overlap));
            }
            if n >= 3 {
                let (right, child) = (slots[1], slots[2]);
                assert_eq!(child.height, 220);
                assert!((right.x..right.right()).contains(&child.x));
                assert!(child.z_order > right.z_order && child.bottom() > right.bottom());
            }
            if n == 4 {
                let (left, child, pet) = (slots[0], slots[2], slots[3]);
                assert_eq!(pet.height, 310);
                assert_eq!(SCREEN_H - pet.bottom(), 92);
                assert!(pet.x < left.x && (left.x..left.right()).contains(&pet.right()));
                assert!(pet.z_order > child.z_order && pet.bottom() > child.bottom());
            }
        }
    }

    #[test]
    fn real_height_cm_scales_adults_proportionally_regardless_of_order() {
        use MemberRole::*;
        // Shorter adult first, taller adult second (155 cm vs 180 cm) + child + pet.
        let order_a = [
            LayoutMember::with_height(Adult, 155),
            LayoutMember::with_height(Adult, 180),
            LayoutMember::nominal(Child),
            LayoutMember::nominal(Pet),
        ];
        let slots_a = layout_gathering(&order_a);
        assert_valid(&[Adult, Adult, Child, Pet], &slots_a);
        assert_eq!(slots_a[1].height, 552, "180 cm adult gets full height");
        assert_eq!(slots_a[0].height, 475, "155 cm adult scales to 155/180 of 552");
        assert!(
            slots_a[1].y < slots_a[0].y,
            "180 cm adult head must stand above 155 cm adult head"
        );
        assert_eq!(slots_a[0].bottom(), slots_a[1].bottom(), "same floor line");
        assert_eq!(slots_a[2].height, 220, "child visible in front row");
        assert_eq!(slots_a[3].height, 310, "pet visible in front row");

        // Reversed order produces the exact same heights for each person.
        let order_b = [order_a[1], order_a[0], order_a[2], order_a[3]];
        let slots_b = layout_gathering(&order_b);
        assert_eq!(slots_b[0].height, 552);
        assert_eq!(slots_b[1].height, 475);
    }

    /// Prints the reference slots (`cargo test -p home-companion --lib presence -- --nocapture`).
    #[test]
    fn reference_layouts() {
        use MemberRole::*;
        let cases: [&[MemberRole]; 5] = [
            &[Adult],
            &[Adult, Adult],
            &[Adult, Adult, Child],
            &[Adult, Adult, Child, Pet],
            &[Adult, Adult, Guest, Child, Pet],
        ];
        for roles in cases {
            let input: Vec<LayoutMember> =
                roles.iter().map(|r| LayoutMember::nominal(*r)).collect();
            let slots = layout_gathering(&input);
            assert_valid(roles, &slots);
            println!("{roles:?}");
            for (r, s) in roles.iter().zip(&slots) {
                println!(
                    "  {:<5} x={:>3} y={:>3} w={:>3} h={:>3} z={}",
                    r.as_str(),
                    s.x,
                    s.y,
                    s.width,
                    s.height,
                    s.z_order
                );
            }
        }
    }

    #[test]
    fn sprite_lru_respects_byte_budget() {
        let mut lru: SpriteLru<&str, u32> = SpriteLru::new(1000);
        lru.insert("ash", 1, 400);
        lru.insert("maple", 2, 400);
        assert_eq!(lru.used_bytes(), 800);
        assert_eq!(lru.get(&"ash"), Some(&1)); // ash now most recent
        lru.insert("kit", 3, 400); // evicts maple (LRU)
        assert!(lru.contains(&"ash") && lru.contains(&"kit") && !lru.contains(&"maple"));
        assert_eq!(lru.used_bytes(), 800);
        assert!(!lru.insert("big", 4, 5000));
        assert_eq!(lru.len(), 2);
        assert_eq!(lru.used_bytes(), 800);
        assert_eq!(lru.remove(&"ash"), Some(1));
        assert_eq!(lru.remove(&"kit"), Some(3));
        assert!(lru.is_empty());
        assert_eq!(lru.used_bytes(), 0);
    }

    fn installed_kits() -> Vec<CharacterPackMeta> {
        static ROOT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        let root = ROOT.get_or_init(|| {
            let root = std::env::temp_dir()
                .join(format!("quack-presence-fixtures-{}", std::process::id()));
            let reference = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../characters");
            character_fixtures::install(&root, &reference);
            root
        });
        let mut kits = crate::ui::character_switch::discover_character_packs(root);
        for (id, alias) in [
            ("alex", "ash"),
            ("sam", "maple"),
            ("kid", "kit"),
            ("pup", "sprout"),
        ] {
            let kit = kits.iter_mut().find(|kit| kit.id == id).unwrap();
            kit.id = alias.into();
        }
        kits
    }

    #[test]
    fn idle_sprites_of_installed_family_are_trimmed_prescaled_and_ram_safe() {
        let kits = installed_kits();
        let cfg = family_config();
        let mut total = 0usize;
        for slug in ["ash", "maple", "kit", "sprout", "alfred"] {
            let k = kits.iter().find(|k| k.id == slug).expect("installed kit");
            let role = cfg.roles.get(slug).copied().unwrap_or(MemberRole::Adult);
            let target = role.stage_height() as u32;
            let s = decode_idle_sprite(&k.dir, target).unwrap();
            // The synthetic adult poses are just under 490 px high. Keep their source
            // detail, and keep one-for-one pixels for the smaller roles.
            assert!((target.min(480)..=target).contains(&s.height), "{slug}");
            assert!(s.width * s.height <= MAX_SPRITE_PIXELS, "{slug}");
            assert_eq!(s.pixels.len(), (s.width * s.height * 4) as usize);
            let aspect = s.width as f32 / s.height as f32;
            assert!(
                (0.2..1.0).contains(&aspect),
                "{slug}: trimmed aspect {aspect}"
            );
            assert!(
                s.pixels.len() <= 640 * 1024,
                "{slug}: {} bytes",
                s.pixels.len()
            );
            // The plate is keyed out (a good share of the box is transparent), the figure opaque.
            let clear = s.pixels.chunks_exact(4).filter(|p| p[3] == 0).count();
            assert!(
                clear * 10 >= (s.width * s.height) as usize,
                "{slug}: plate not keyed"
            );
            assert!(s.pixels.chunks_exact(4).any(|p| p[3] == 255));
            total += s.pixels.len();
        }
        assert!(total <= 2 * 1024 * 1024, "five sprites take {total} bytes");
        println!("Installed idle sprites: {total} bytes across five kits");
    }

    #[test]
    fn loader_decodes_off_thread_into_lru_cache() {
        let kits = installed_kits();
        let states = json!([
            state("person.ash", "home", None),
            state("person.maple", "home", None),
            state("person.kit", "home", None),
            state("input_boolean.sprout_home", "on", None),
        ]);
        let r = PresenceRoster::from_ha_states(&states, &kits, &family_config());
        let members = r.gathering();
        assert_eq!(slugs(&members), vec!["ash", "kit", "maple", "sprout"]);

        let mut loader = GatheringSpriteLoader::new(SPRITE_CACHE_BUDGET_BYTES).unwrap();
        loader.request(&members);
        loader.request(&members); // idempotent while in flight
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !loader.all_ready(&members) && std::time::Instant::now() < deadline {
            loader.poll();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(loader.all_ready(&members));
        assert!(
            loader.cached_bytes() <= 2 * 1024 * 1024,
            "{}",
            loader.cached_bytes()
        );

        assert!(members.iter().all(|m| loader.peek(m).is_some()));
        let slots = layout_members(&members, |m| loader.peek(m).map(IdleSprite::aspect));
        let roles: Vec<MemberRole> = members.iter().map(|m| m.role).collect();
        assert_valid(&roles, &slots);

        loader.clear();
        assert_eq!(loader.cached_bytes(), 0);

        // Clear after a request and before draining its result. Late pixels must never revive
        // the cache, even if the decoder completed before the clear.
        loader.request(&members);
        assert!(loader.in_flight.is_some());
        loader.clear();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while loader.in_flight.is_some() && std::time::Instant::now() < deadline {
            assert!(!loader.poll());
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(loader.in_flight.is_none());
        assert_eq!(loader.cached_bytes(), 0);
    }
}
