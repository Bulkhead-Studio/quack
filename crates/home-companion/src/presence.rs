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
//!   (`Single`, the existing `CharacterSwitcher` path) and a `FamilyGathering` of 2–12 members.
//! - [`layout_gathering`] composes up to twelve members in overlapping depth layers on the
//!   left of the 1280×800 screen, with the Flip Clock on the right.
//! - [`GatheringSpriteLoader`] decodes each member's mood pose off the UI thread, trims it to the
//!   figure, keys the background plate to transparent and preserves the stage drawing height
//!   when the source and per-sprite pixel budget allow it, with a byte-budgeted LRU so a
//!   gathering can never break ADR 0003's RAM discipline on Unit 01 (2 GB).
//!
//! Nothing here touches the Slint tree: `main.rs` / `quack_bridge.rs` wire it to
//! `QuackFamilyStage` (`crates/spike-ui/ui/design/quack-home-presence.slint`).

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::f32::consts::{PI, TAU};
use std::fs::{File, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::time::{Duration, Instant};

use character::{Crop, Rgb, State};
use serde_json::Value;
use sha2::{Digest, Sha256};
use slint::Image;

use crate::ui::character_switch::{CharacterPackMeta, downscale_box};
use crate::ui::screen::PLATE_TOLERANCE;
use crate::ui::sounds_bench::DecodedRgba;

// ---- Stage geometry -------------------------------------------------------------------------

/// The landscape screen.
pub const SCREEN_W: i32 = 1280;
pub const SCREEN_H: i32 = 800;

/// Most members shown together (more present members stay in the presence strip only).
pub const MAX_GATHERING_CEILING: usize = 12;
const fn parse_default_max_gathering() -> usize {
    let Some(raw) = option_env!("QUACK_DEFAULT_MAX_GATHERING") else {
        return 6;
    };
    let bytes = raw.as_bytes();
    if bytes.is_empty() {
        return 6;
    }
    let mut value = 0;
    let mut i = 0;
    while i < bytes.len() {
        if !bytes[i].is_ascii_digit() {
            return 6;
        }
        value = value * 10 + (bytes[i] - b'0') as usize;
        if value > MAX_GATHERING_CEILING {
            value = MAX_GATHERING_CEILING
        }
        i += 1;
    }
    if value == 0 { 1 } else { value }
}
pub const DEFAULT_MAX_GATHERING: usize = parse_default_max_gathering();
pub const MAX_GATHERING: usize = DEFAULT_MAX_GATHERING;

const STAGE_TOP: i32 = 40;
const STAGE_BOTTOM: i32 = SCREEN_H - 92;

/// Stage-left box for a gathering of 2–12 (x 16..624, y 40..708).
pub const GATHERING_STAGE: StageRect = StageRect {
    x: 16,
    y: STAGE_TOP,
    width: 608,
    height: STAGE_BOTTOM - STAGE_TOP,
};

/// Full-width portrait stage box for a gathering of 2–12 on an 800×1280 portrait screen:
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

/// Shared cache budget for figures and bust thumbnails.
pub const SPRITE_CACHE_BUDGET_BYTES: usize = 4 * 1024 * 1024;
const MAX_SPRITE_PIXELS: u32 = sprite_pixels(MAX_GATHERING);
const fn sprite_pixels(capacity: usize) -> u32 {
    (SPRITE_CACHE_BUDGET_BYTES / (capacity * 4) - 128 * 128) as u32
}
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
    Extra,
}

#[derive(Clone, Copy, Debug)]
pub struct MotionProfile {
    pub breath_amp: f32,
    pub breath_period_ms: u32,
    pub hop_height_px: f32,
    pub groove_bounce: f32,
    pub groove_sway_px: f32,
    pub prefers_zoomie: bool,
}
impl MemberRole {
    pub fn is_extra(self) -> bool {
        self == Self::Extra
    }
    fn human(self) -> bool {
        !matches!(self, Self::Pet | Self::Extra)
    }
    pub fn motion_profile(self) -> MotionProfile {
        let (breath_amp, breath_period_ms, hop_height_px, groove_bounce, groove_sway_px) =
            match self {
                Self::Adult | Self::Guest => (0.009, 4100, 22., 4., 3.),
                Self::Child => (0.014, 3000, 35., 7., 5.),
                Self::Pet => (0.018, 2200, 29., 5., 7.),
                Self::Extra => (0.012, 3500, 32., 6., 4.),
            };
        MotionProfile {
            breath_amp,
            breath_period_ms,
            hop_height_px,
            groove_bounce,
            groove_sway_px,
            prefers_zoomie: self == Self::Pet,
        }
    }

    /// Nominal drawing height in a multi-member Family Gathering (strictly proportional to adults).
    fn stage_height(self) -> i32 {
        match self {
            MemberRole::Adult | MemberRole::Guest => MAX_UNIT_HEIGHT,
            MemberRole::Child => 220,
            MemberRole::Extra => 490,
            MemberRole::Pet => 310,
        }
    }

    /// A consistent estimate for kits without an installation measurement.
    pub fn default_height_cm(self) -> f32 {
        self.stage_height() as f32 * 180.0 / MAX_UNIT_HEIGHT as f32
    }

    /// Graceful portrait scale when shown ALONE on the single-character Clock stage (no adult
    /// beside them, so shorter characters are framed closer instead of stranded in an empty void).
    pub fn single_stage_scale(self) -> f32 {
        match self {
            MemberRole::Adult | MemberRole::Guest => 1.0,
            MemberRole::Extra => 0.94,
            MemberRole::Pet => 0.80,
            MemberRole::Child => 0.74,
        }
    }

    /// Proportional height fraction inside Character Library portrait cards (bottom-anchored).
    pub fn card_portrait_scale(self) -> f32 {
        match self {
            MemberRole::Adult | MemberRole::Guest => 1.0,
            MemberRole::Extra => 0.92,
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
            MemberRole::Extra => 0.48,
            MemberRole::Pet => 0.66,
        }
    }

    /// Children and pets stand in the front row.
    pub fn is_front(self) -> bool {
        matches!(self, MemberRole::Child | MemberRole::Pet)
    }

    pub fn z_base(self) -> i32 {
        match self {
            MemberRole::Adult | MemberRole::Guest => 10,
            MemberRole::Child => 20,
            MemberRole::Extra => 15,
            MemberRole::Pet => 30,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            MemberRole::Adult => "adult",
            MemberRole::Child => "child",
            MemberRole::Extra => "extra",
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

/// Optional household mappings. Roles can also be declared in `character.toml`.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PresenceConfig {
    pub max_members: Option<usize>,
    pub order: Vec<String>,
    pub heartbeat_min_secs: Option<u32>,
    pub heartbeat_max_secs: Option<u32>,
    /// Enables the cropped greeting in the simulator fixture.
    pub arrival_animations: Option<bool>,
    /// Kit slug, entity ID or member slug → role. Unlabelled matched kits default to adult.
    pub roles: HashMap<String, MemberRole>,
    /// Measured heights in centimeters, keyed by entity ID, member slug, or kit slug.
    pub heights: HashMap<String, f32>,
    /// Explicit entity ID → kit slug.
    pub aliases: HashMap<String, String>,
    pub guest_entity: Option<String>,
    pub occupancy_entity: Option<String>,
    #[serde(default)]
    pub sources: Vec<crate::ui::auto_presence::AutoPresenceSourceCfg>,
}

impl PresenceConfig {
    pub fn effective_max_members(&self) -> usize {
        self.max_members
            .unwrap_or(DEFAULT_MAX_GATHERING)
            .clamp(1, MAX_GATHERING_CEILING)
    }
    pub fn heartbeat_window_secs(&self) -> (u32, u32) {
        let min = self.heartbeat_min_secs.unwrap_or(18).max(1);
        (min, self.heartbeat_max_secs.unwrap_or(40).max(min))
    }
    pub fn arrival_animations_enabled(&self) -> bool {
        self.arrival_animations.unwrap_or(false)
    }
    fn role_for_pack(&self, pack: &CharacterPackMeta, kit_role: Option<MemberRole>) -> MemberRole {
        self.roles
            .iter()
            .find(|(id, _)| id.trim().eq_ignore_ascii_case(&pack.id))
            .map(|(_, role)| *role)
            .or(kit_role)
            .unwrap_or(MemberRole::Adult)
    }

    pub fn height_cm_for(&self, key: &str) -> Option<f32> {
        self.heights.iter().find_map(|(id, &cm)| {
            (id.trim().eq_ignore_ascii_case(key.trim()) && cm.is_finite() && cm > 0.0)
                .then_some(cm)
        })
    }

    /// Declarative role lookup for an installed character kit slug (defaults to `Adult`).
    pub fn role_for_kit(&self, kit_id: &str) -> MemberRole {
        let needle = kit_id.trim().to_ascii_lowercase();
        self.roles
            .iter()
            .find(|(k, _)| k.trim().to_ascii_lowercase() == needle)
            .map(|(_, r)| *r)
            .unwrap_or(MemberRole::Adult)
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
    configured_height_cm: Option<f32>,
}

/// A present member with an installed kit: who stands on stage.
#[derive(Debug, Clone, PartialEq)]
pub struct GatheringMember {
    pub slug: String,
    pub name: String,
    pub entity_id: String,
    pub role: MemberRole,
    pub pack_dir: PathBuf,
}

/// What the stage-left area shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StageMode {
    /// Characters hidden: the pure `#000000` Flip Clock.
    Off,
    /// The classic single full-size character (`CharacterSwitcher`).
    Single,
    /// 2–12 present members as pre-scaled idle sprites (`QuackFamilyStage`).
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
    known: bool,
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
    kit_heights_cm: HashMap<String, f32>,
    kit_sleep_scales: HashMap<String, f32>,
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
        let mut kit_heights_cm = HashMap::new();
        let mut kit_sleep_scales = HashMap::new();
        let kit_roles: HashMap<&str, MemberRole> = kits.iter().map(|kit| {
            let manifest = std::fs::read_to_string(kit.dir.join("character.toml"))
                .ok().and_then(|text| text.parse::<toml::Table>().ok());
            let role = cfg.role_for_pack(kit, manifest.as_ref().and_then(manifest_role));
            if let Some(cm) = manifest.as_ref().and_then(manifest_height_cm) {
                kit_heights_cm.insert(kit.id.clone(), cm);
            }
            let sleep_scale = manifest.as_ref()
                .and_then(|table| table.get("presence")?.get("sleep_scale"))
                .and_then(positive_manifest_number)
                .filter(|&scale| scale <= 1.0);
            if let Some(scale) = sleep_scale {
                kit_sleep_scales.insert(kit.id.clone(), scale);
            }
            (kit.id.as_str(), role)
        }).collect();
        let mut roster = Self {
            guest_entity: cfg.guest_entity.clone(),
            occupancy_entity: cfg.occupancy_entity.clone(),
            kit_heights_cm,
            kit_sleep_scales,
            installed: kits
                .iter()
                .map(|kit| GatheringMember {
                    slug: kit.id.clone(),
                    name: kit.name.clone(),
                    entity_id: String::new(),
                    role: kit_roles[kit.id.as_str()],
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
                    if role.human() && !known {
                        roster.unknown_people.insert(e.entity_id.to_string());
                    }
                    let configured_height_cm = cfg
                        .height_cm_for(e.entity_id)
                        .or_else(|| cfg.height_cm_for(slug));
                    let next = entry(e, slug, source, home, kit, role, configured_height_cm);
                    let canonical_key = entry_canonical_key(&next, slug);
                    roster.raw_sources.push(RawPresenceSource {
                        entity_id: next.entity_id.clone(),
                        canonical_key: canonical_key.clone(),
                        source,
                        role,
                        home,
                        known,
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
                            if existing.role.human() {
                                existing.source = next.source;
                            }
                        }
                        if existing.slug.is_none() && next.slug.is_some() {
                            existing.slug = next.slug;
                            existing.pack_dir = next.pack_dir;
                        }
                        if existing.configured_height_cm.is_none() {
                            existing.configured_height_cm = next.configured_height_cm;
                        }
                        if existing.role.human() && !next.role.human() {
                            existing.role = next.role;
                            existing.source = PresenceSource::PetFlag;
                        }
                    } else {
                        roster.entries.push(next);
                    }
                }
            }
        }
        // A helper can supply the role for a person alias of the same kit.
        for source in &mut roster.raw_sources {
            if let Some(entry) = roster
                .entries
                .iter()
                .find(|e| entry_canonical_key(e, "") == source.canonical_key)
            {
                source.role = entry.role;
                if !entry.role.human() {
                    roster.unknown_people.remove(&source.entity_id);
                }
            }
        }
        roster.entries.sort_by(|a, b| {
            (!a.role.human(), &a.name, &a.entity_id).cmp(&(!b.role.human(), &b.name, &b.entity_id))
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
        let availability_changed = role.human()
            && if known {
                self.unknown_people.remove(entity_id)
            } else {
                self.unknown_people.insert(entity_id.to_string())
            };
        let changed = home != raw.home || availability_changed;
        raw.home = home;
        raw.known = known;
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

    pub fn installed_member(&self, id: &str) -> Option<&GatheringMember> {
        self.installed.iter().find(|member| member.slug == id)
    }

    pub fn configured_member_height_cm(&self, id: &str) -> Option<f32> {
        self.entries.iter()
            .find(|entry| entry.slug.as_deref() == Some(id))?
            .configured_height_cm
    }

    pub fn kit_height_cm(&self, id: &str) -> Option<f32> {
        self.kit_heights_cm.get(id).copied()
    }

    pub fn kit_sleep_scale(&self, id: &str) -> f32 {
        self.kit_sleep_scales.get(id).copied().unwrap_or(1.0)
    }

    /// IDs with a known away-to-home edge. Initial discovery and unavailable→home
    /// recovery are not arrivals.
    pub fn arrivals_since<'a>(&'a self, previous: &'a Self) -> impl Iterator<Item = &'a str> {
        self.entries.iter().filter_map(move |entry| {
            let id = entry.slug.as_deref()?;
            if !entry.home || entry.role.is_extra() {
                return None;
            }
            let mut sources = previous.raw_sources.iter().filter(|s| s.canonical_key.eq_ignore_ascii_case(id)).peekable();
            (sources.peek().is_some() && sources.all(|s| s.known && !s.home)).then_some(id)
        })
    }

    /// Tracked people at home, one row per kit when HA provides multiple presence sources.
    pub fn people_home(&self) -> impl Iterator<Item = &PresenceEntry> {
        let mut seen = HashSet::new();
        self.entries.iter().filter(move |e| {
            e.role.human() && e.home && seen.insert(e.slug.as_deref().unwrap_or(&e.entity_id))
        })
    }

    pub fn anyone_home(&self) -> bool {
        self.guest_mode || self.aggregate_home == Some(true) || self.people_home().next().is_some()
    }

    /// True when human occupancy is known and all tracked humans are away.
    pub fn everyone_left(&self) -> bool {
        (self.aggregate_home == Some(false) || self.entries.iter().any(|e| e.role.human()))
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
        self.gathering_with_options(auto_sync, custom, disabled, DEFAULT_MAX_GATHERING)
    }
    pub fn gathering_with_options(
        &self,
        auto_sync: bool,
        custom: &[String],
        disabled: &BTreeSet<String>,
        max_members: usize,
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
                    pack_dir: dir.clone(),
                })
            });
        pinned
            .chain(automatic)
            .filter(|member| seen.insert(member.slug.clone()))
            .take(max_members.clamp(1, MAX_GATHERING_CEILING))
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
    /// Gathering setting. A group of 2–12 members enters `FamilyGathering`; 1 member (or manual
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
    configured_height_cm: Option<f32>,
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
        configured_height_cm,
    }
}

fn manifest_height_cm(manifest: &toml::Table) -> Option<f32> {
    let value = manifest
        .get("presence")
        .and_then(|presence| presence.get("height_cm"))
        .or_else(|| manifest.get("height_cm"))?;
    positive_manifest_number(value)
}

fn positive_manifest_number(value: &toml::Value) -> Option<f32> {
    value
        .as_integer()
        .map(|number| number as f32)
        .or_else(|| value.as_float().map(|number| number as f32))
        .filter(|number| number.is_finite() && *number > 0.0)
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
        "extra" => Some(MemberRole::Extra),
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

/// Layout input: a member's role and its sprite's width / height (use
/// [`MemberRole::nominal_aspect`] until the sprite is decoded).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LayoutMember {
    pub height_cm: Option<f32>,
    pub role: MemberRole,
    pub aspect: f32,
    pub sleep_scale: f32,
}

impl LayoutMember {
    pub fn nominal(role: MemberRole) -> Self {
        Self {
            role,
            aspect: role.nominal_aspect(),
            height_cm: None,
            sleep_scale: 1.0,
        }
    }
}

/// Places up to [`MAX_GATHERING_CEILING`] members in explicit back-to-front order.
/// The entire cast uses the same scale to fit the stage.
pub fn layout_gathering(members: &[LayoutMember]) -> Vec<GatheringSlot> {
    layout_gathering_in(members, false)
}

pub fn default_depth_rank(role: MemberRole) -> u8 {
    match role {
        MemberRole::Adult | MemberRole::Guest => 0,
        MemberRole::Extra => 1,
        MemberRole::Child => 2,
        MemberRole::Pet => 3,
    }
}
pub fn effective_depth_order(
    ids: &[String],
    role_of: impl Fn(&str) -> MemberRole,
    heights: &HashMap<String, f32>,
    custom_order: &[String],
) -> Vec<String> {
    let mut ids = ids.to_vec();
    ids.sort_by(|a, b| {
        let position = |id: &String| {
            custom_order
                .iter()
                .position(|v| v == id)
                .unwrap_or(usize::MAX)
        };
        let height = |id: &String| {
            heights
                .get(id)
                .copied()
                .filter(|h| h.is_finite() && *h > 0.)
                .unwrap_or(0.)
        };
        position(a)
            .cmp(&position(b))
            .then_with(|| default_depth_rank(role_of(a)).cmp(&default_depth_rank(role_of(b))))
            .then_with(|| height(b).total_cmp(&height(a)))
            .then_with(|| a.cmp(b))
    });
    ids
}
pub fn sort_back_to_front(
    members: &mut [GatheringMember],
    depth_order: &[String],
    heights: &HashMap<String, f32>,
) {
    let ids = members.iter().map(|m| m.slug.clone()).collect::<Vec<_>>();
    let order = effective_depth_order(
        &ids,
        |id| members.iter().find(|m| m.slug == id).unwrap().role,
        heights,
        depth_order,
    );
    members.sort_by_key(|m| order.iter().position(|id| id == &m.slug));
}
pub fn layout_gathering_in(members: &[LayoutMember], portrait: bool) -> Vec<GatheringSlot> {
    layout_gathering_for_pose(members, portrait, State::Idle)
}

fn layout_gathering_for_pose(
    members: &[LayoutMember],
    portrait: bool,
    pose: State,
) -> Vec<GatheringSlot> {
    let n = members.len().min(MAX_GATHERING_CEILING);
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
    let figure_height_cm = |member: &LayoutMember| {
        member.height_cm.filter(|cm| cm.is_finite() && *cm > 0.0)
            .unwrap_or_else(|| member.role.default_height_cm())
    };
    let tallest_cm = members.iter().map(figure_height_cm).fold(180.0, f32::max);
    let overlap = (0.2 + 0.018 * (n - 1) as f32).min(0.38);
    let mut natural = Vec::with_capacity(n);
    let mut right = 0.;
    let mut previous_width = 0f32;
    for member in members {
        let mut body_scale = MAX_UNIT_HEIGHT as f32 * figure_height_cm(member) / tallest_cm;
        if pose == State::Sleeping {
            body_scale *= member.sleep_scale;
        }
        let aspect = if member.aspect.is_finite() && member.aspect > 0.0 {
            member.aspect
        } else {
            member.role.nominal_aspect()
        };
        // A reclining figure uses its longest axis for the same body scale as Idle.
        // Keep its native aspect so a wide sleeping sprite is neither enlarged nor squashed.
        let (width, height) = if pose == State::Sleeping && aspect > 1.0 {
            (body_scale, body_scale / aspect)
        } else {
            (body_scale * aspect.clamp(0.15, 1.6), body_scale)
        };
        let left = right - overlap * previous_width.min(width);
        natural.push((left, width, height));
        right = left + width;
        previous_width = width;
    }
    // Each figure can overlap two neighbours. Reserve the widest possible
    // arrangement so dragging a member forward never resizes the cast.
    let mut widths: Vec<_> = natural.iter().map(|&(_, width, _)| width).collect();
    widths.sort_by(f32::total_cmp);
    let minimum_overlap: f32 = (0..n - 1).map(|edge| widths[edge / 2]).sum();
    let reserved_width = widths.iter().sum::<f32>() - overlap * minimum_overlap;
    let scale = (area.width as f32 / reserved_width.max(right)).min(1.0);
    let origin = area.x + (area.width - (right * scale).round() as i32) / 2;
    natural
        .into_iter()
        .enumerate()
        .map(|(i, (left, w, h))| {
            let x = origin + (left * scale).round() as i32;
            let height = (h * scale).round().max(1.0) as i32;
            let feet = area.bottom()
                - if n == 1 {
                    0
                } else {
                    44 * (n - 1 - i) as i32 / (n - 1) as i32
                };
            GatheringSlot {
                x,
                y: feet - height,
                width: origin + ((left + w) * scale).round() as i32 - x,
                height,
                z_order: 10 + i as i32,
            }
        })
        .collect()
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
    layout_members_with_heights_in(members, portrait, State::Idle, aspect_of, |_| None, |_| 1.0)
}

pub fn layout_members_with_heights_in(
    members: &[GatheringMember],
    portrait: bool,
    pose: State,
    aspect_of: impl Fn(&GatheringMember) -> Option<f32>,
    height_of: impl Fn(&GatheringMember) -> Option<f32>,
    sleep_scale_of: impl Fn(&GatheringMember) -> f32,
) -> Vec<GatheringSlot> {
    let input: Vec<LayoutMember> = members
        .iter()
        .map(|m| LayoutMember {
            role: m.role,
            height_cm: height_of(m),
            aspect: aspect_of(m).unwrap_or_else(|| m.role.nominal_aspect()),
            sleep_scale: sleep_scale_of(m),
        })
        .collect();
    layout_gathering_for_pose(&input, portrait, pose)
}

// ---- RAM-safe pre-scaled idle sprites -------------------------------------------------------

/// Decodes the requested pose, trims it to the figure, scales it to `target_height` (never
/// up) and keys the background plate to transparent RGBA. Pure and `Send`: runs on the
/// `gathering-sprites` thread, never on the UI thread.
pub(crate) fn decode_pose_sprite(
    pack_dir: &Path,
    state: State,
    target_height: u32,
) -> Result<DecodedRgba, String> {
    decode_pose_bounded(pack_dir, state, target_height, MAX_SPRITE_PIXELS)
}
fn decode_pose_bounded(
    pack_dir: &Path,
    state: State,
    target_height: u32,
    max_pixels: u32,
) -> Result<DecodedRgba, String> {
    let character = character::load(pack_dir).map_err(|errs| errs.join("; "))?;
    check_stage_pose_size(&character)?;
    let (source, crop) = character.pose(state);
    let trimmed = if state == State::Idle {
        read_prepared_idle(source, crop, character.background)
    } else {
        None
    };
    let trimmed = match trimmed {
        Some(sprite) => sprite,
        None => {
            let file = File::open(source).map_err(|e| format!("{}: {e}", source.display()))?;
            let synthesized_sleep = state == State::Sleeping && !character.has_pose(State::Sleeping);
            decode_trimmed_pose(
                io::BufReader::new(file),
                crop,
                character.background,
                synthesized_sleep,
            )?
        }
    };
    // Retain one texture pixel per display pixel for typical portraits while bounding the
    // RGBA allocation even for unusually wide poses. Each cache entry reserves room for a bust thumbnail.
    let aspect = f64::from(trimmed.width) / f64::from(trimmed.height);
    let budget_height = (f64::from(max_pixels) / aspect).sqrt() as u32;
    let max_height = target_height.min(budget_height).max(1);
    let max_width = (max_pixels / max_height).min(GATHERING_STAGE.width as u32);
    Ok(downscale_box(&trimmed, max_width, max_height))
}

fn check_stage_pose_size(character: &character::Character) -> Result<(), String> {
    let (width, height) = character.pose_size;
    if u64::from(width) * u64::from(height) > MAX_SOURCE_BYTES as u64 / 4 {
        return Err("stage pose exceeds decoded size limit".into());
    }
    Ok(())
}

fn decode_trimmed_pose(
    source: impl io::BufRead + io::Seek,
    crop: Crop,
    bg: Rgb,
    synthesized_sleep: bool,
) -> Result<DecodedRgba, String> {
    let mut full = decode_cropped_rgb_as_rgba(source, crop)?;
    key_plate(&mut full, bg);
    if synthesized_sleep {
        for pixel in full.pixels.chunks_exact_mut(4) {
            for (c, b) in pixel[..3].iter_mut().zip([bg.0, bg.1, bg.2]) {
                *c = (b as f32 + (*c as f32 - b as f32) * 0.42).round() as u8;
            }
        }
    }
    Ok(trim_to_figure(full))
}

// Bump the version when the decoder, plate keying, or trim rules change the prepared pixels.
const PREPARED_IDLE_MAGIC: &[u8; 8] = b"QSTIDLE1";
// The file starts with the version, little-endian width and height, SHA-256, and pixel CRC-32.
const PREPARED_IDLE_HEADER_LEN: usize = 52;
const PREPARED_IDLE_NAME: &str = ".stage-idle.rgba";

/// Builds a disposable figure beside the source pose, without starting the body or warming RAM.
/// The original PNG and manifest remain the authority when the prepared image is missing or stale.
pub fn prepare_stage_idle(pack_dir: &Path) -> Result<(), String> {
    if !pack_dir.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
        return Err("character must be a real directory".into());
    }
    let canonical_pack = pack_dir.canonicalize().map_err(|err| err.to_string())?;
    let poses = canonical_pack.join("poses");
    let idle = poses.join("idle.png");
    if !poses.canonicalize().is_ok_and(|path| path == poses)
        || !idle.symlink_metadata().is_ok_and(|meta| meta.is_file())
    {
        return Err(
            "idle pose must be a regular file under the character's real poses directory".into(),
        );
    }
    let character = character::load(pack_dir).map_err(|errors| errors.join("; "))?;
    check_stage_pose_size(&character)?;
    let (source, crop) = character.pose(State::Idle);
    if !source.canonicalize().is_ok_and(|path| path == idle) {
        return Err("idle pose resolves outside the character's poses directory".into());
    }
    write_prepared_idle(&idle, crop, character.background).map_err(|err| err.to_string())
}

fn open_idle_file(path: &Path) -> io::Result<File> {
    // A malformed derived file must not stall the stage worker on a FIFO.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("idle image must be a regular file"));
    }
    Ok(file)
}

fn read_idle_source(source: &Path) -> io::Result<(Vec<u8>, Permissions)> {
    let file = open_idle_file(source)?;
    let metadata = file.metadata()?;
    if metadata.len() > MAX_SOURCE_BYTES as u64 {
        return Err(io::Error::other("idle source exceeds size limit"));
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_SOURCE_BYTES as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > MAX_SOURCE_BYTES {
        return Err(io::Error::other("idle source exceeds size limit"));
    }
    Ok((bytes, metadata.permissions()))
}

fn idle_digest(source: &[u8], crop: Crop, bg: Rgb, dimensions: &[u8], checksum: &[u8]) -> [u8; 32] {
    let mut digest = Sha256::new();
    digest.update(PREPARED_IDLE_MAGIC);
    for edge in [crop.x0, crop.y0, crop.x1, crop.y1] {
        digest.update(edge.to_le_bytes());
    }
    digest.update([bg.0, bg.1, bg.2]);
    digest.update(dimensions);
    digest.update(checksum);
    digest.update(source);
    digest.finalize().into()
}

fn write_prepared_idle(source: &Path, crop: Crop, bg: Rgb) -> io::Result<()> {
    let (bytes, permissions) = read_idle_source(source)?;
    let sprite =
        decode_trimmed_pose(io::Cursor::new(&bytes), crop, bg, false).map_err(io::Error::other)?;
    let mut header = [0; PREPARED_IDLE_HEADER_LEN];
    header[..8].copy_from_slice(PREPARED_IDLE_MAGIC);
    header[8..12].copy_from_slice(&sprite.width.to_le_bytes());
    header[12..16].copy_from_slice(&sprite.height.to_le_bytes());
    let checksum = crc32fast::hash(&sprite.pixels).to_le_bytes();
    let digest = idle_digest(&bytes, crop, bg, &header[8..16], &checksum);
    header[16..48].copy_from_slice(&digest);
    header[48..].copy_from_slice(&checksum);
    let destination = source.with_file_name(PREPARED_IDLE_NAME);
    let poses = destination.parent().expect("idle has a directory");
    let mut temporary = tempfile::NamedTempFile::new_in(poses)?;
    temporary.write_all(&header)?;
    temporary.write_all(&sprite.pixels)?;
    temporary.as_file().set_permissions(permissions)?;
    temporary.persist(destination)?;
    Ok(())
}

fn read_prepared_idle(source: &Path, crop: Crop, bg: Rgb) -> Option<DecodedRgba> {
    let mut file = open_idle_file(&source.with_file_name(PREPARED_IDLE_NAME)).ok()?;
    let mut header = [0; PREPARED_IDLE_HEADER_LEN];
    file.read_exact(&mut header).ok()?;
    if &header[..8] != PREPARED_IDLE_MAGIC {
        return None;
    }
    let width = u32::from_le_bytes(header[8..12].try_into().ok()?);
    let height = u32::from_le_bytes(header[12..16].try_into().ok()?);
    let count = u64::from(width) * u64::from(height);
    if width > crop.width()
        || height > crop.height()
        || count == 0
        || count > MAX_SOURCE_BYTES as u64 / 4
    {
        return None;
    }
    let length = count as usize * 4;
    if file.metadata().ok()?.len() != (PREPARED_IDLE_HEADER_LEN + length) as u64 {
        return None;
    }
    let mut pixels = vec![0; length];
    file.read_exact(&mut pixels).ok()?;
    let checksum = crc32fast::hash(&pixels).to_le_bytes();
    if checksum != header[48..] {
        return None;
    }
    let (bytes, _) = read_idle_source(source).ok()?;
    (idle_digest(&bytes, crop, bg, &header[8..16], &checksum) == header[16..48]).then_some(
        DecodedRgba {
            width,
            height,
            pixels,
        },
    )
}

const ARRIVAL_BUST_FRACTION: f32 = 0.44;

fn extract_bust_rgba(figure: &DecodedRgba) -> DecodedRgba {
    let rows = ((figure.height as f32 * ARRIVAL_BUST_FRACTION).round() as u32).clamp(1, figure.height);
    let crop = DecodedRgba {
        width: figure.width,
        height: rows,
        pixels: figure.pixels[..(rows * figure.width * 4) as usize].to_vec(),
    };
    downscale_box(&crop, 128, 128)
}
fn decode_cropped_rgb_as_rgba(
    source: impl io::BufRead + io::Seek,
    crop: Crop,
) -> Result<DecodedRgba, String> {
    let mut decoder = png::Decoder::new(source);
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().map_err(|e| e.to_string())?;
    let info = reader.info();
    if crop.x0 >= crop.x1 || crop.y0 >= crop.y1 || crop.x1 > info.width || crop.y1 > info.height {
        return Err("invalid pose crop".into());
    }
    let size = reader
        .output_buffer_size()
        .filter(|&n| n <= MAX_SOURCE_BYTES)
        .ok_or("idle pose exceeds decoded size limit")?;
    let mut data = vec![0; size];
    let frame = reader.next_frame(&mut data).map_err(|e| e.to_string())?;
    if crop.x1 > frame.width || crop.y1 > frame.height {
        return Err("crop exceeds PNG frame".into());
    }
    let channels = frame.color_type.samples();
    let mut pixels = Vec::with_capacity(crop.width() as usize * crop.height() as usize * 4);
    for y in crop.y0..crop.y1 {
        let offset = y as usize * frame.line_size;
        let row = &data[offset + crop.x0 as usize * channels..offset + crop.x1 as usize * channels];
        match channels {
            4 => pixels.extend_from_slice(row),
            3 => {
                for rgb in row.chunks_exact(3) {
                    pixels.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
                }
            }
            2 => {
                for gray_alpha in row.chunks_exact(2) {
                    pixels.extend_from_slice(&[gray_alpha[0], gray_alpha[0], gray_alpha[0], gray_alpha[1]]);
                }
            }
            1 => {
                for &gray in row {
                    pixels.extend_from_slice(&[gray, gray, gray, 255]);
                }
            }
            _ => return Err("unsupported PNG channels".into()),
        }
    }
    Ok(DecodedRgba {
        width: crop.width(),
        height: crop.height(),
        pixels,
    })
}

/// Crops `img` to the bounding box of its figure pixels (rows/columns with ≥ 2 of them, so a
/// stray speck never widens the box); unchanged when nothing is found.
fn trim_to_figure(img: DecodedRgba) -> DecodedRgba {
    let (w, h) = (img.width as usize, img.height as usize);
    let mut cols = vec![0u32; w];
    let mut rows = vec![0u32; h];
    for (y, row_count) in rows.iter_mut().enumerate() {
        for (x, col_count) in cols.iter_mut().enumerate() {
            let off = (y * w + x) * 4;
            if img.pixels[off + 3] > 16 {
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

fn max_channel_diff(px: &[u8], bg: Rgb) -> u8 {
    px[0]
        .abs_diff(bg.0)
        .max(px[1].abs_diff(bg.1))
        .max(px[2].abs_diff(bg.2))
}

fn is_plate_bg(px: &[u8], bg: Rgb, tol: u8) -> bool {
    max_channel_diff(px, bg) <= tol
}

fn key_plate(img: &mut DecodedRgba, bg: Rgb) {
    let (w, h) = (img.width as usize, img.height as usize);
    if w == 0 || h == 0 {
        return;
    }
    let tol = PLATE_TOLERANCE.max(8);
    // A false perimeter lets floods and edge checks use fixed offsets.
    // Avoid dividing by the image width for each visited background pixel.
    let stride = w + 2;
    let len = stride * (h + 2);
    let mut plate = vec![false; len];
    let mut candidates = vec![false; len];
    let mut keyed = vec![false; len];
    for (y, row) in img.pixels.chunks_exact(w * 4).enumerate() {
        let start = (y + 1) * stride + 1;
        for (x, pixel) in row.chunks_exact(4).enumerate() {
            let i = start + x;
            plate[i] = is_plate_bg(pixel, bg, tol);
            candidates[i] = plate[i] || pixel[3] == 0;
        }
    }

    let mut queue = VecDeque::new();
    let mut seed = |i: usize| {
        if candidates[i] && !keyed[i] {
            keyed[i] = true;
            queue.push_back(i);
        }
    };
    for x in 1..=w {
        seed(stride + x);
        seed(h * stride + x);
    }
    for y in 1..=h {
        seed(y * stride + 1);
        seed(y * stride + w);
    }
    let neighbors = |i: usize| [i - 1, i + 1, i - stride, i + stride];
    while let Some(i) = queue.pop_front() {
        for j in neighbors(i) {
            if !keyed[j] && candidates[j] {
                keyed[j] = true;
                queue.push_back(j);
            }
        }
    }

    let mut seen = candidates;
    seen.copy_from_slice(&keyed);
    let mut component = Vec::new();
    for start in stride + 1..h * stride + w + 1 {
        if seen[start] || !plate[start] {
            continue;
        }
        seen[start] = true;
        queue.push_back(start);
        component.clear();
        let mut core = 0;
        while let Some(i) = queue.pop_front() {
            component.push(i);
            if [
                i - stride - 1,
                i - stride,
                i - stride + 1,
                i - 1,
                i + 1,
                i + stride - 1,
                i + stride,
                i + stride + 1,
            ]
            .iter()
            .all(|&j| plate[j])
            {
                core += 1;
            }
            for j in neighbors(i) {
                if !seen[j] && plate[j] {
                    seen[j] = true;
                    queue.push_back(j);
                }
            }
        }
        if component.len() >= 180 && core >= 25 {
            for &i in &component {
                keyed[i] = true;
            }
        }
    }
    for (y, row) in img.pixels.chunks_exact_mut(w * 4).enumerate() {
        let start = (y + 1) * stride + 1;
        for (x, px) in row.chunks_exact_mut(4).enumerate() {
            let i = start + x;
            if keyed[i] {
                px.fill(0);
            } else if px[3] == 255 && neighbors(i).iter().any(|&j| keyed[j]) {
                let diff = max_channel_diff(px, bg);
                if diff <= tol.saturating_mul(2) {
                    px[3] = (u32::from(diff.saturating_sub(tol)) * 255 / u32::from(tol)).clamp(48, 255)
                        as u8;
                }
            }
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

    /// Returns a mutable reference to the value and marks it most recently used.
    pub fn get_mut(&mut self, k: &K) -> Option<&mut V> {
        if self.items.contains_key(k) {
            self.touch(k);
        }
        self.items.get_mut(k).map(|(v, _)| v)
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
    max_pixels: u32,
    pub state: State,
    pub pack_dir: PathBuf,
    pub height: u32,
}

impl SpriteKey {
    pub fn for_member(m: &GatheringMember) -> Self {
        Self::for_member_state(m, State::Idle)
    }
    pub fn for_member_state(m: &GatheringMember, state: State) -> Self {
        Self {
            max_pixels: MAX_SPRITE_PIXELS,
            state,
            pack_dir: m.pack_dir.clone(),
            height: m.role.stage_height() as u32,
        }
    }
}

/// A decoded, pre-scaled idle sprite ready for `QuackFamilyStage` (UI thread only).
#[derive(Clone)]
pub struct IdleSprite {
    pub bust: Image,
    pub bust_bytes: usize,
    pub image: Image,
    pub width: u32,
    pub height: u32,
    pub bytes: usize,
    #[cfg(feature = "qa")]
    pub(crate) decode_timing: SpriteDecodeTiming,
}

#[cfg(feature = "qa")]
#[derive(Clone, Copy)]
pub(crate) struct SpriteDecodeTiming {
    pub queued_at: Instant,
    pub started_at: Instant,
    pub finished_at: Instant,
}

impl IdleSprite {
    pub fn aspect(&self) -> f32 {
        self.width as f32 / self.height.max(1) as f32
    }
}

struct SpriteRequest {
    key: SpriteKey,
    #[cfg(feature = "qa")]
    queued_at: Instant,
}

struct SpriteResult {
    key: SpriteKey,
    outcome: Result<(DecodedRgba, DecodedRgba), String>,
    #[cfg(feature = "qa")]
    decode_timing: SpriteDecodeTiming,
}

/// Off-UI-thread idle sprite loader + LRU cache. The UI thread calls [`Self::request`] whenever
/// the gathering changes and [`Self::poll`] from its 20 ms drain timer; decoded RGBA becomes a
/// `slint::Image` exactly once and is then shared by reference.
pub struct GatheringSpriteLoader {
    tx: Sender<SpriteRequest>,
    rx: Receiver<SpriteResult>,
    cache: SpriteLru<SpriteKey, IdleSprite>,
    capacity: usize,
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
                    #[cfg(feature = "qa")]
                    let started_at = Instant::now();
                    let outcome = decode_pose_bounded(
                        &req.key.pack_dir,
                        req.key.state,
                        req.key.height,
                        req.key.max_pixels,
                    )
                    .map(|rgba| {
                        let bust = extract_bust_rgba(&rgba);
                        (rgba, bust)
                    });
                    if worker_tx
                        .send(SpriteResult {
                            key: req.key,
                            outcome,
                            #[cfg(feature = "qa")]
                            decode_timing: SpriteDecodeTiming {
                                queued_at: req.queued_at,
                                started_at,
                                finished_at: Instant::now(),
                            },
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
            capacity: DEFAULT_MAX_GATHERING,
            desired: Vec::new(),
            pending: VecDeque::new(),
            in_flight: None,
            discard_in_flight: false,
        })
    }

    fn key(&self, m: &GatheringMember, state: State) -> SpriteKey {
        SpriteKey {
            max_pixels: sprite_pixels(self.capacity),
            ..SpriteKey::for_member_state(m, state)
        }
    }
    /// Sets the desired gathering and starts decoding missing sprites in the background.
    pub fn request(&mut self, members: &[GatheringMember]) {
        self.request_with_state(members, State::Idle, DEFAULT_MAX_GATHERING)
    }
    pub fn request_with_state(
        &mut self,
        members: &[GatheringMember],
        state: State,
        max_members: usize,
    ) {
        self.capacity = max_members.clamp(1, MAX_GATHERING_CEILING);
        let mut desired = Vec::new();
        for member in members
            .iter()
            .take(max_members.clamp(1, MAX_GATHERING_CEILING))
        {
            let key = self.key(member, state);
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
            if self.tx.send(SpriteRequest {
                key: key.clone(),
                #[cfg(feature = "qa")]
                queued_at: Instant::now(),
            }).is_ok() {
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
            Ok((rgba, bust)) => {
                let bust_bytes = bust.pixels.len();
                let bytes = rgba.pixels.len() + bust_bytes;
                if bytes > self.cache.budget_bytes {
                    return false;
                }
                let sprite = IdleSprite {
                    bust: bust.into_image(),
                    bust_bytes,
                    width: rgba.width,
                    height: rgba.height,
                    bytes,
                    image: rgba.into_image(),
                    #[cfg(feature = "qa")]
                    decode_timing: res.decode_timing,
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
        self.cache.get(&self.key(m, State::Idle))
    }

    /// The member's sprite without touching the LRU order (for layout closures).
    pub fn peek(&self, m: &GatheringMember) -> Option<&IdleSprite> {
        self.peek_state(m, State::Idle)
    }
    pub fn bust(&self, m: &GatheringMember) -> Option<&Image> {
        self.desired
            .iter()
            .find(|k| k.pack_dir == m.pack_dir)
            .and_then(|k| self.cache.peek(k))
            .or_else(|| self.peek(m))
            .map(|s| &s.bust)
    }
    pub fn peek_state(&self, m: &GatheringMember, state: State) -> Option<&IdleSprite> {
        self.cache.peek(&self.key(m, state))
    }

    #[cfg(feature = "qa")]
    pub(crate) fn qa_has_idle_work(&self, member: &GatheringMember) -> bool {
        let key = self.key(member, State::Idle);
        self.cache.contains(&key) || self.in_flight.as_ref() == Some(&key) || self.pending.contains(&key)
    }

    /// Whether every requested member has settled. Use `peek` to select the sprites that
    /// decoded successfully, then lay out that subset.
    pub fn all_ready(&self, members: &[GatheringMember]) -> bool {
        self.all_ready_state(members, State::Idle, DEFAULT_MAX_GATHERING)
    }
    pub fn all_ready_state(
        &self,
        members: &[GatheringMember],
        state: State,
        max_members: usize,
    ) -> bool {
        members
            .iter()
            .take(max_members.clamp(1, MAX_GATHERING_CEILING))
            .all(|m| {
                let key = self.key(m, state);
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StageMood {
    Idle,
    Music,
    Dnd,
    Sleep,
    Voice,
}
impl StageMood {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Music => "music",
            Self::Dnd => "dnd",
            Self::Sleep => "sleep",
            Self::Voice => "voice",
        }
    }
    pub fn pose_state(self) -> State {
        match self {
            Self::Idle => State::Idle,
            Self::Music => State::Music,
            Self::Dnd => State::Muted,
            Self::Sleep => State::Sleeping,
            Self::Voice => State::Listening,
        }
    }
    fn still(self) -> bool {
        matches!(self, Self::Sleep | Self::Dnd)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SoloAction {
    SheetClip(String),
    HopWave,
    Wiggle,
    Zoomie,
    GrooveSolo,
    CornerPeek,
}
impl SoloAction {
    pub fn as_str(&self) -> &str {
        match self {
            Self::SheetClip(s) => s,
            Self::HopWave => "hop_wave",
            Self::Wiggle => "wiggle",
            Self::Zoomie => "zoomie",
            Self::GrooveSolo => "groove_solo",
            Self::CornerPeek => "corner_peek",
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MemberMotion {
    pub dx: f32,
    pub dy: f32,
    pub scale_x: f32,
    pub scale_y: f32,
    pub tilt_deg: f32,
    pub is_solo: bool,
}
impl Default for MemberMotion {
    fn default() -> Self {
        Self {
            dx: 0.,
            dy: 0.,
            scale_x: 1.,
            scale_y: 1.,
            tilt_deg: 0.,
            is_solo: false,
        }
    }
}
#[derive(Clone)]
pub struct ArrivalFrame {
    pub slug: String,
    pub name: String,
    pub greeting: String,
    pub bust: Image,
    pub progress: f32,
    pub peek_x: f32,
    pub peek_y: f32,
    pub peek_w: f32,
    pub peek_h: f32,
    pub peek_opacity: f32,
    pub greeting_opacity: f32,
}

struct Arrival {
    start: Instant,
    slug: String,
    name: String,
    bust: Image,
    slot: GatheringSlot,
}

impl Arrival {
    fn progress(&self, now: Instant) -> f32 {
        now.saturating_duration_since(self.start).as_secs_f32() / 3.0
    }
    fn frame(&self, now: Instant) -> Option<ArrivalFrame> {
        let t = self.progress(now);
        if t >= 1.0 {
            return None;
        }
        let ease = |x: f32| {
            let x = x.clamp(0.0, 1.0);
            x * x * (3.0 - 2.0 * x)
        };
        let peek = ease(t / 0.24) - ease((t - 0.75) / 0.25);
        let peek_w = self.slot.width as f32;
        Some(ArrivalFrame {
            slug: self.slug.clone(),
            name: self.name.clone(),
            greeting: format!("Hi everyone! · {}", self.name),
            bust: self.bust.clone(),
            progress: t,
            peek_x: -peek_w + (peek_w + 20.0) * peek,
            peek_y: 22.0 - 6.0 * (PI * 3.0 * t).sin().abs() * peek,
            peek_w,
            peek_h: self.slot.height as f32 * ARRIVAL_BUST_FRACTION,
            peek_opacity: peek,
            greeting_opacity: ease((t - 0.19) / 0.14) * (1.0 - ease((t - 0.72) / 0.24)),
        })
    }
}
struct Clip {
    sheet: character::Sheet,
    animation: character::Animation,
    bg: Rgb,
}
impl Clip {
    fn load(member: &GatheringMember, mood: StageMood, seed: u64) -> Option<Self> {
        let c = character::load(&member.pack_dir).ok()?;
        let anim = match mood {
            StageMood::Idle => {
                let v: Vec<_> = c
                    .animations()
                    .filter(|a| a.name.starts_with("vignette_"))
                    .collect();
                v.get(seed as usize % v.len().max(1)).copied()
            }
            StageMood::Music => c.animation("music"),
            StageMood::Voice => c.animation("speaking"),
            _ => None,
        }?
        .clone();
        let sheet = character::Sheet::load(&anim.file, anim.size).ok()?;
        if anim.end as usize > sheet.frames.len()
            || anim.first >= anim.end
            || !anim.fps.is_finite()
            || anim.fps <= 0.
        {
            return None;
        }
        Some(Self {
            sheet,
            animation: anim,
            bg: c.background,
        })
    }
    fn frame(&self, elapsed: f32) -> DecodedRgba {
        let a = &self.animation;
        let idx = a.first + ((elapsed * a.fps) as u32).min(a.frames() - 1);
        let mut frame = DecodedRgba {
            width: self.sheet.width,
            height: self.sheet.height,
            pixels: self.sheet.frame(idx as usize),
        };
        key_plate(&mut frame, self.bg);
        downscale_box(&trim_to_figure(frame), 320, 552)
    }
}
struct RigMemberRequest {
    slug: String,
    pack_dir: PathBuf,
    clip_name: String,
    fallback_aspect: f32,
    max_width: u32,
    max_height: u32,
    audio_rms: f32,
}

enum ClipCommand {
    Start(u64, GatheringMember, StageMood),
    Frame(u64, f32),
    RenderRigs {
        id: u64,
        elapsed_secs: f32,
        members: Vec<RigMemberRequest>,
    },
    Stop,
    ClearCache,
}

enum ClipReply {
    Legacy {
        id: u64,
        frame: Option<(String, f32, DecodedRgba)>,
    },
    Rigs {
        id: u64,
        frames: Vec<(String, DecodedRgba)>,
    },
}

fn rig_render_dimensions(aspect: f32, max_w: u32, max_h: u32) -> (u32, u32) {
    let aspect = if aspect.is_finite() && aspect > 0.05 {
        aspect.clamp(0.15, 3.0)
    } else {
        0.5
    };
    let box_aspect = max_w as f32 / max_h.max(1) as f32;
    if aspect <= box_aspect {
        let h = max_h.max(1);
        let w = ((h as f32 * aspect).round() as u32).clamp(32, max_w.max(32));
        (w, h)
    } else {
        let w = max_w.max(1);
        let h = ((w as f32 / aspect).round() as u32).clamp(32, max_h.max(32));
        (w, h)
    }
}

const RIG_CACHE_BUDGET_BYTES: usize = 12 * 1024 * 1024;

fn clip_worker(rx: Receiver<ClipCommand>, tx: Sender<ClipReply>) {
    let mut current = None;
    let mut rig_cache: SpriteLru<PathBuf, character::rig::RigPlayer> =
        SpriteLru::new(RIG_CACHE_BUDGET_BYTES);
    let mut failed_rigs: HashSet<PathBuf> = HashSet::new();
    let mut last_rendered: HashMap<PathBuf, (String, u32, u32, Option<(u64, u32)>)> =
        HashMap::new();
    for command in rx {
        match command {
            ClipCommand::Stop => {
                current = None;
                continue;
            }
            ClipCommand::ClearCache => {
                current = None;
                rig_cache.clear();
                failed_rigs.clear();
                last_rendered.clear();
                continue;
            }
            ClipCommand::Start(id, member, mood) => {
                drop(current.take());
                current = Clip::load(&member, mood, id).map(|clip| (id, clip));
                let frame = current
                    .as_ref()
                    .filter(|(key, _)| *key == id)
                    .map(|(_, clip)| {
                        (
                            clip.animation.name.clone(),
                            clip.animation.seconds(),
                            clip.frame(0.0),
                        )
                    });
                if tx.send(ClipReply::Legacy { id, frame }).is_err() {
                    break;
                }
            }
            ClipCommand::Frame(id, elapsed) => {
                let frame = current
                    .as_ref()
                    .filter(|(key, _)| *key == id)
                    .map(|(_, clip)| {
                        (
                            clip.animation.name.clone(),
                            clip.animation.seconds(),
                            clip.frame(elapsed),
                        )
                    });
                if tx.send(ClipReply::Legacy { id, frame }).is_err() {
                    break;
                }
            }
            ClipCommand::RenderRigs {
                id,
                elapsed_secs,
                members,
            } => {
                let mut frames = Vec::with_capacity(members.len());
                for req in members {
                    if !rig_cache.contains(&req.pack_dir) && !failed_rigs.contains(&req.pack_dir) {
                        last_rendered.remove(&req.pack_dir);
                        match character::rig::LoadedRig::load(&req.pack_dir) {
                            Ok(loaded) => {
                                let bytes = loaded.decoded_bytes().max(1);
                                let player = character::rig::RigPlayer::new(loaded);
                                rig_cache.insert(req.pack_dir.clone(), player, bytes);
                            }
                            Err(err) => {
                                log::warn!(
                                    event = "rig_load_failed",
                                    dir = req.pack_dir.to_string_lossy().as_ref();
                                    "Skipping invalid character rig: {err}"
                                );
                                failed_rigs.insert(req.pack_dir.clone());
                            }
                        }
                    }
                    if let Some(player) = rig_cache.get_mut(&req.pack_dir) {
                        let aspect = player.rig().content_aspect(&req.clip_name);
                        let eff_aspect = if aspect.is_finite() && aspect > 0.0 {
                            aspect
                        } else {
                            req.fallback_aspect
                        };
                        let (w, h) = rig_render_dimensions(eff_aspect, req.max_width, req.max_height);
                        player.set_clip(&req.clip_name, elapsed_secs);
                        let stream_tok = player.peek_stream_frame_key(elapsed_secs);
                        let key = (req.clip_name.clone(), w, h, stream_tok);
                        if stream_tok.is_some() && last_rendered.get(&req.pack_dir) == Some(&key) {
                            continue;
                        }
                        if let Ok(pixels) =
                            player.render_rgba(elapsed_secs, w, h, None, req.audio_rms)
                        {
                            if stream_tok.is_some() {
                                last_rendered.insert(req.pack_dir.clone(), key);
                            } else {
                                last_rendered.remove(&req.pack_dir);
                            }
                            frames.push((
                                req.slug,
                                DecodedRgba {
                                    width: w,
                                    height: h,
                                    pixels,
                                },
                            ));
                        } else {
                            last_rendered.remove(&req.pack_dir);
                        }
                    } else {
                        last_rendered.remove(&req.pack_dir);
                    }
                }
                last_rendered.retain(|dir, _| rig_cache.contains(dir));
                if tx.send(ClipReply::Rigs { id, frames }).is_err() {
                    break;
                }
            }
        }
    }
}
struct Solo {
    slug: String,
    action: SoloAction,
    start: Instant,
    duration: f32,
    image: Option<Image>,
    attempt: bool,
}
/// Owns choreography on the UI thread. Only the worker owns the decoded sheet and rig LRU cache.
/// A single outstanding request bounds frame memory even when the UI stalls.
pub struct StageDirector {
    mood: StageMood,
    voice_state: State,
    members: Vec<GatheringMember>,
    speaker: Option<String>,
    rotation: Vec<String>,
    solo: Option<Solo>,
    arrival: Option<Arrival>,
    motion_images: HashMap<String, Image>,
    tx: Sender<ClipCommand>,
    rx: Receiver<ClipReply>,
    busy: bool,
    generation: u64,
    rig_generation: u64,
    revision: u64,
    next: Instant,
    last_frame: Instant,
    rig_epoch: Instant,
    rig_last_frame: Instant,
    rig_audio_rms: f32,
    window: (u32, u32),
    rng: u64,
}
impl StageDirector {
    pub fn new(min_secs: u32, max_secs: u32) -> Result<Self, String> {
        let (tx, worker_rx) = mpsc::channel();
        let (worker_tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("stage-solo".into())
            .spawn(move || clip_worker(worker_rx, worker_tx))
            .map_err(|e| e.to_string())?;
        let now = Instant::now();
        let min = min_secs.max(1);
        let mut d = Self {
            mood: StageMood::Idle,
            voice_state: State::Speaking,
            members: vec![],
            speaker: None,
            rotation: vec![],
            solo: None,
            arrival: None,
            motion_images: HashMap::new(),
            tx,
            rx,
            busy: false,
            generation: 0,
            rig_generation: 0,
            revision: 0,
            next: now,
            last_frame: now,
            rig_epoch: now,
            rig_last_frame: now.checked_sub(Duration::from_secs(1)).unwrap_or(now),
            rig_audio_rms: 0.0,
            window: (min, max_secs.max(min)),
            rng: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos() as u64,
        };
        d.schedule(now);
        Ok(d)
    }
    pub fn set_voice_state(&mut self, state: State) {
        self.voice_state = state;
    }
    pub fn set_rig_audio_rms(&mut self, rms: f32) {
        self.rig_audio_rms = rms.clamp(0.0, 1.0);
    }
    pub fn member_motion_image(&self, slug: &str) -> Option<&Image> {
        if let Some(img) = self.motion_images.get(slug) {
            return Some(img);
        }
        self.solo
            .as_ref()
            .filter(|s| s.slug == slug)
            .and_then(|s| s.image.as_ref())
    }
    fn random(&mut self) -> u64 {
        self.rng = self.rng.wrapping_mul(6364136223846793005).wrapping_add(1);
        self.rng >> 16
    }
    fn schedule(&mut self, now: Instant) {
        let (a, b) = self.window;
        self.next =
            now + Duration::from_secs(u64::from(a) + self.random() % (1 + u64::from(b - a)));
    }
    fn stop(&mut self) {
        if self.solo.take().is_some() {
            self.generation += 1;
            let _ = self.tx.send(ClipCommand::Stop);
            self.revision += 1;
        }
    }
    pub fn clear(&mut self) {
        self.stop();
        if !self.motion_images.is_empty() {
            self.motion_images.clear();
        }
        self.rig_generation += 1;
        let _ = self.tx.send(ClipCommand::ClearCache);
        self.arrival = None;
        self.members.clear();
        self.rotation.clear();
        self.speaker = None;
        self.revision += 1;
    }
    pub fn sync(
        &mut self,
        now: Instant,
        mood: StageMood,
        members: &[GatheringMember],
        speaker_slug: Option<&str>,
    ) {
        let changed = mood != self.mood
            || (mood == StageMood::Voice && self.speaker.as_deref() != speaker_slug);
        if changed
            || self
                .solo
                .as_ref()
                .is_some_and(|s| !members.iter().any(|m| m.slug == s.slug))
        {
            self.stop();
            self.schedule(now);
        }
        if changed {
            self.revision += 1;
        }
        self.mood = mood;
        if self.members != members {
            self.members = members.to_vec();
            self.rotation.clear();
            self.rig_generation += 1;
            self.motion_images
                .retain(|slug, _| self.members.iter().any(|m| &m.slug == slug));
            self.revision += 1;
        }
        if self.speaker.as_deref() != speaker_slug {
            self.speaker = speaker_slug.map(str::to_owned);
        }
        if mood.still() {
            let cleared_rigs = !self.motion_images.is_empty();
            self.motion_images.clear();
            if changed || cleared_rigs {
                self.rig_generation += 1;
                let _ = self.tx.send(ClipCommand::ClearCache);
                self.revision += 1;
            }
            if self.arrival.take().is_some() {
                self.revision += 1;
            }
            return;
        }
        if changed && !mood.still() {
            self.rig_last_frame = now.checked_sub(Duration::from_secs(1)).unwrap_or(now);
        }
        if self.solo.is_none()
            && (mood == StageMood::Voice
                || now >= self.next
                || (changed && mood == StageMood::Music))
        {
            self.trigger_heartbeat_now(now);
        }
    }
    pub fn trigger_heartbeat_now(&mut self, now: Instant) -> Option<(String, String)> {
        if self.mood.still()
            || self.members.is_empty()
            || self.solo.is_some()
            || self.arrival.is_some()
        {
            return None;
        }
        let slug = if self.mood == StageMood::Voice {
            self.speaker.clone()?
        } else {
            if self.rotation.is_empty() {
                self.rotation = self.members.iter().map(|m| m.slug.clone()).collect();
                for i in (1..self.rotation.len()).rev() {
                    let j = self.random() as usize % (i + 1);
                    self.rotation.swap(i, j);
                }
            }
            self.rotation.pop()?
        };
        let m = self.members.iter().find(|m| m.slug == slug)?;
        let action = match (self.mood, m.role) {
            (StageMood::Music, _) => SoloAction::GrooveSolo,
            (_, MemberRole::Pet) => SoloAction::Zoomie,
            (_, MemberRole::Child) => SoloAction::Wiggle,
            _ => SoloAction::HopWave,
        };
        self.start_solo(now, slug, action)
    }

    /// Give the tapped member an immediate turn while preserving the current mood.
    pub fn tap_member_now(&mut self, now: Instant, slug: &str) -> Option<(String, String)> {
        if !matches!(self.mood, StageMood::Idle | StageMood::Music) || self.arrival.is_some() {
            return None;
        }
        let member = self.members.iter().find(|member| member.slug == slug)?;
        let role = member.role;
        let alternate = self.random() % 2 == 0;
        let action = match (self.mood, role, alternate) {
            (StageMood::Music, _, false) => SoloAction::GrooveSolo,
            (_, MemberRole::Pet, false) => SoloAction::Zoomie,
            (_, MemberRole::Child | MemberRole::Pet, true) => SoloAction::Wiggle,
            (_, _, false) => SoloAction::HopWave,
            (_, _, true) => SoloAction::Wiggle,
        };
        self.stop();
        self.start_solo(now, slug.to_owned(), action)
    }

    fn start_solo(&mut self, now: Instant, slug: String, action: SoloAction) -> Option<(String, String)> {
        let is_rigged = self
            .members
            .iter()
            .find(|m| m.slug == slug)
            .is_some_and(|m| character::has_rig(&m.pack_dir));
        let action = if is_rigged && self.mood == StageMood::Music {
            SoloAction::SheetClip("music".into())
        } else {
            action
        };
        let name = action.as_str().to_owned();
        self.generation += 1;
        self.solo = Some(Solo {
            slug: slug.clone(),
            action,
            start: now,
            duration: 2.4,
            image: None,
            attempt: !is_rigged,
        });
        self.revision += 1;
        self.schedule(now);
        self.dispatch(now);
        Some((slug, name))
    }
    fn has_rigged_member(&self) -> bool {
        self.members
            .iter()
            .any(|m| character::has_rig(&m.pack_dir))
    }
    fn rig_clip_for_member(&self, slug: &str) -> &'static str {
        match self.mood {
            StageMood::Music => "music",
            StageMood::Voice => {
                if self.speaker.as_deref() == Some(slug) {
                    match self.voice_state {
                        State::Listening => "listening",
                        State::Thinking => "thinking",
                        State::Error => "error",
                        _ => "speaking",
                    }
                } else {
                    "idle"
                }
            }
            StageMood::Idle => {
                if self.solo.as_ref().is_some_and(|s| s.slug == slug) {
                    "happy"
                } else {
                    "idle"
                }
            }
            StageMood::Dnd => "dnd",
            StageMood::Sleep => "sleep",
        }
    }
    fn dispatch(&mut self, now: Instant) {
        if self.busy || self.mood.still() {
            return;
        }
        if self.has_rigged_member() {
            if now.saturating_duration_since(self.rig_last_frame) < Duration::from_millis(33) {
                return;
            }
            let (max_width, max_height) = if self.members.len() > 2 {
                (220, 380)
            } else {
                (280, 480)
            };
            let members = self
                .members
                .iter()
                .filter(|m| character::has_rig(&m.pack_dir))
                .map(|m| {
                    let clip_name = self.rig_clip_for_member(&m.slug).to_string();
                    let is_speaker =
                        self.mood == StageMood::Voice && self.speaker.as_deref() == Some(m.slug.as_str());
                    RigMemberRequest {
                        slug: m.slug.clone(),
                        pack_dir: m.pack_dir.clone(),
                        clip_name,
                        fallback_aspect: m.role.nominal_aspect(),
                        max_width,
                        max_height,
                        audio_rms: if is_speaker { self.rig_audio_rms } else { 0.0 },
                    }
                })
                .collect();
            let elapsed_secs = now.saturating_duration_since(self.rig_epoch).as_secs_f32();
            self.busy = self
                .tx
                .send(ClipCommand::RenderRigs {
                    id: self.rig_generation,
                    elapsed_secs,
                    members,
                })
                .is_ok();
            self.rig_last_frame = now;
            return;
        }
        let Some(s) = &mut self.solo else { return };
        let command = if s.attempt {
            s.attempt = false;
            let Some(m) = self.members.iter().find(|m| m.slug == s.slug) else {
                return;
            };
            ClipCommand::Start(self.generation, m.clone(), self.mood)
        } else if s.image.is_some()
            && now.saturating_duration_since(self.last_frame) >= Duration::from_millis(63)
        {
            ClipCommand::Frame(
                self.generation,
                now.saturating_duration_since(s.start).as_secs_f32(),
            )
        } else {
            return;
        };
        self.busy = self.tx.send(command).is_ok();
        self.last_frame = now;
    }
    pub fn poll(&mut self, now: Instant) -> bool {
        let before = self.revision;
        while let Ok(reply) = self.rx.try_recv() {
            self.busy = false;
            if self.mood.still() {
                continue;
            }
            match reply {
                ClipReply::Legacy { id, frame } => {
                    if id == self.generation
                        && let Some(s) = &mut self.solo
                        && let Some((name, duration, frame)) = frame
                    {
                        if s.image.is_none() {
                            s.start = now;
                        }
                        s.action = SoloAction::SheetClip(name);
                        s.duration = duration;
                        s.image = Some(frame.into_image());
                        self.revision += 1;
                    }
                }
                ClipReply::Rigs { id, frames } => {
                    if id == self.rig_generation {
                        let before_len = self.motion_images.len();
                        self.motion_images
                            .retain(|slug, _| self.members.iter().any(|m| &m.slug == slug));
                        let removed = self.motion_images.len() != before_len;
                        let added = !frames.is_empty();
                        for (slug, rgba) in frames {
                            self.motion_images.insert(slug, rgba.into_image());
                        }
                        if added || removed {
                            self.revision += 1;
                        }
                    }
                }
            }
        }
        if self.mood.still() {
            return false;
        }
        if self
            .solo
            .as_ref()
            .is_some_and(|s| now.saturating_duration_since(s.start).as_secs_f32() >= s.duration)
        {
            self.stop();
            self.schedule(now);
        }
        if self.arrival.as_ref().is_some_and(|a| a.progress(now) >= 1.) {
            self.arrival = None;
            self.revision += 1;
        }
        if !self.mood.still() && (now >= self.next || self.mood == StageMood::Voice) {
            self.trigger_heartbeat_now(now);
        }
        self.dispatch(now);
        let legacy_solo_active = self.solo.as_ref().is_some_and(|s| {
            !self
                .members
                .iter()
                .any(|m| m.slug == s.slug && character::has_rig(&m.pack_dir))
        });
        if legacy_solo_active || self.arrival.is_some() {
            self.revision += 1;
        }
        self.revision != before
    }
    pub fn active_solo(&self) -> Option<(&str, &str, Option<&Image>, u64)> {
        let s = self.solo.as_ref()?;
        Some((&s.slug, s.action.as_str(), s.image.as_ref(), self.revision))
    }
    pub fn motion_revision(&self) -> u64 {
        self.revision
    }
    pub fn member_motion(
        &self,
        now: Instant,
        member: &GatheringMember,
        _index: usize,
    ) -> MemberMotion {
        let mut m = MemberMotion::default();
        if self.mood.still() || self.motion_images.contains_key(&member.slug) {
            return m;
        }
        let profile = member.role.motion_profile();
        if let Some(s) = self.solo.as_ref().filter(|s| s.slug == member.slug) {
            m.is_solo = true;
            let progress =
                (now.saturating_duration_since(s.start).as_secs_f32() / s.duration).clamp(0., 1.);
            let pulse = (progress * TAU * 3.).sin() * (PI * progress).sin();
            if !matches!(s.action, SoloAction::SheetClip(_)) {
                m.scale_y += pulse * (0.025 + profile.breath_amp);
                m.scale_x -= pulse * 0.023;
            }
            match s.action {
                SoloAction::HopWave => {
                    m.dy -= pulse.abs() * profile.hop_height_px;
                    m.tilt_deg += 4. * pulse;
                }
                SoloAction::Zoomie => {
                    m.dx += 50. * pulse;
                    m.dy -= 9. * pulse.abs();
                }
                SoloAction::Wiggle => {
                    m.tilt_deg += 9. * pulse;
                    m.dx += 5. * pulse;
                }
                SoloAction::GrooveSolo => {
                    m.dy -= (7. + profile.groove_bounce) * pulse.abs();
                    m.dx += (4. + profile.groove_sway_px) * pulse;
                    m.tilt_deg += 5. * pulse;
                }
                _ => {}
            }
        }
        m
    }
    pub fn trigger_arrival(
        &mut self,
        now: Instant,
        member: &GatheringMember,
        target_slot: GatheringSlot,
        bust: Image,
        mood: StageMood,
    ) -> bool {
        if mood.still() {
            self.stop();
            if self.arrival.take().is_some() || self.mood != mood {
                self.revision += 1;
            }
            self.mood = mood;
            return false;
        }
        self.stop();
        self.arrival = Some(Arrival {
            start: now,
            slug: member.slug.clone(),
            name: member.name.clone(),
            bust,
            slot: target_slot,
        });
        self.revision += 1;
        true
    }
    pub fn cancel_arrival(&mut self) {
        if self.arrival.take().is_some() {
            self.revision += 1;
        }
    }

    pub fn active_arrival(&self, now: Instant) -> Option<ArrivalFrame> {
        self.arrival.as_ref()?.frame(now)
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
            has_rig: false,
        }
    }

    #[test]
    fn extra_role_and_capacity() {
        let cfg: PresenceConfig = toml::from_str("max_members=30\n[roles]\necho='extra'").unwrap();
        assert_eq!(cfg.effective_max_members(), 12);
        if option_env!("QUACK_DEFAULT_MAX_GATHERING").is_none() {
            assert_eq!(DEFAULT_MAX_GATHERING, 6);
        }
        assert_eq!(
            manifest_role(&"[presence]\nrole='extra'".parse().unwrap()),
            Some(MemberRole::Extra)
        );
        let kits = [kit("echo", "Echo"), kit("atlas", "Atlas")];
        let states = json!([
            state("person.echo", "unknown", None),
            state("person.atlas", "away", None)
        ]);
        let mut roster = PresenceRoster::from_ha_states(&states, &kits, &cfg);
        assert!(roster.everyone_left());
        roster.apply_state("person.echo", "home");
        assert!(roster.everyone_left());
        assert_eq!(roster.people_home().count(), 0);
        assert_eq!(roster.gathering()[0].role, MemberRole::Extra);
        assert_eq!(
            roster
                .gathering_with_options(
                    false,
                    &["echo".into(), "atlas".into()],
                    &BTreeSet::new(),
                    1
                )
                .len(),
            1
        );
    }
    #[test]
    fn configured_depth_and_full_capacity_bounds() {
        let ids = [
            "pip", "atlas", "echo", "bark", "nova", "milo", "spark", "atlas-2",
        ];
        let roles = [
            MemberRole::Child,
            MemberRole::Adult,
            MemberRole::Extra,
            MemberRole::Pet,
            MemberRole::Adult,
            MemberRole::Pet,
            MemberRole::Extra,
            MemberRole::Adult,
        ];
        let mut cast: Vec<_> = ids
            .iter()
            .zip(roles)
            .map(|(id, role)| GatheringMember {
                slug: id.to_string(),
                name: id.to_string(),
                role,
                entity_id: String::new(),
                pack_dir: PathBuf::new(),
            })
            .collect();
        sort_back_to_front(&mut cast, &["bark".into()], &[("nova".into(), 185.)].into());
        assert_eq!(cast[0].slug, "bark");
        assert_eq!(cast[1].slug, "nova");
        for n in [6, 8, 12] {
            let layout: Vec<_> = cast
                .iter()
                .cycle()
                .take(n)
                .map(|m| LayoutMember::nominal(m.role))
                .collect();
            for portrait in [true, false] {
                let area = if portrait {
                    PORTRAIT_GATHERING_STAGE
                } else {
                    GATHERING_STAGE
                };
                let slots = layout_gathering_in(&layout, portrait);
                assert_eq!(slots.len(), n);
                for (i, slot) in slots.iter().enumerate() {
                    assert_eq!(slot.z_order, 10 + i as i32);
                    assert!(
                        slot.x >= area.x
                            && slot.right() <= area.right()
                            && slot.y >= area.y
                            && slot.bottom() <= area.bottom()
                    );
                }
            }
        }
    }
    #[test]
    fn bust_keeps_stage_aspect_and_excludes_lower_body() {
        let mut figure = DecodedRgba {
            width: 40,
            height: 100,
            pixels: vec![0; 40 * 100 * 4],
        };
        for y in 0..100 {
            for x in 10..30 {
                let i = (y * 40 + x) * 4;
                figure.pixels[i..i + 4].copy_from_slice(if y < 44 {
                    &[255, 0, 0, 255]
                } else {
                    &[0, 255, 0, 255]
                });
            }
        }
        let b = extract_bust_rgba(&figure);
        assert_eq!((b.width, b.height), (40, 44));
        assert!(b.pixels.chunks_exact(4).any(|p| p[0] == 255));
        assert!(b.pixels.chunks_exact(4).all(|p| p[1] == 0));
        assert_eq!(b.pixels[3], 0);
    }
    #[test]
    fn director_loads_a_vignette_and_discards_its_frame_on_sleep() {
        let kit = installed_kits()
            .into_iter()
            .find(|kit| kit.id == "ash")
            .unwrap();
        let root = std::env::temp_dir().join(format!("stage-sheet-{}", std::process::id()));
        let dir = root.join("atlas");
        std::fs::create_dir_all(dir.join("animations")).unwrap();
        std::os::unix::fs::symlink(kit.dir.join("poses"), dir.join("poses")).unwrap();
        let manifest = std::fs::read_to_string(kit.dir.join("character.toml"))
            .unwrap()
            .replace("id = \"alex\"", "id = \"atlas\"");
        std::fs::write(
            dir.join("character.toml"),
            manifest
                + r#"
[animations.vignette_spark]
file = "animations/spark.png"
size = [10, 10]
frames = [0, 2]
fps = 16
rect = [0, 0, 10, 10]
"#,
        )
        .unwrap();
        image::RgbaImage::from_fn(10, 20, |x, y| {
            if (2..8).contains(&x) && (1..9).contains(&(y % 10)) {
                image::Rgba([180, 100, 40, 255])
            } else {
                image::Rgba([3, 5, 13, 255])
            }
        })
        .save(dir.join("animations/spark.png"))
        .unwrap();
        let cast = [GatheringMember {
            slug: "atlas".into(),
            name: "Atlas".into(),
            role: MemberRole::Adult,
            entity_id: String::new(),
            pack_dir: dir,
        }];
        let now = Instant::now();
        let mut director = StageDirector::new(18, 40).unwrap();
        director.sync(now, StageMood::Idle, &cast, None);
        director.trigger_heartbeat_now(now).unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        while director.active_solo().unwrap().2.is_none() && Instant::now() < deadline {
            director.poll(now);
            std::thread::sleep(Duration::from_millis(10));
        }
        let (_, name, frame, _) = director.active_solo().unwrap();
        assert_eq!(name, "vignette_spark");
        assert_eq!(frame.unwrap().size().width, 6);
        director.sync(now, StageMood::Sleep, &cast, None);
        assert!(director.active_solo().is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn director_rotates_one_solo_and_freezes_arrivals() {
        let now = Instant::now();
        let members = ["atlas", "nova"].map(|id| GatheringMember {
            slug: id.into(),
            name: id.into(),
            role: MemberRole::Adult,
            entity_id: String::new(),
            pack_dir: PathBuf::from("/missing-kit"),
        });
        let mut d = StageDirector::new(18, 40).unwrap();
        d.sync(now, StageMood::Idle, &members, None);
        let first = d.trigger_heartbeat_now(now).unwrap();
        assert_eq!(first.1, SoloAction::HopWave.as_str());
        assert!(d.trigger_heartbeat_now(now).is_none());
        assert_eq!(
            members
                .iter()
                .filter(|m| d.member_motion(now, m, 0).is_solo)
                .count(),
            1
        );
        d.poll(now + Duration::from_secs(3));
        assert_ne!(
            first.0,
            d.trigger_heartbeat_now(now + Duration::from_secs(3))
                .unwrap()
                .0
        );
        for quiet in [StageMood::Dnd, StageMood::Sleep] {
            d.sync(now, StageMood::Idle, &members, None);
            let slot = layout_gathering(&[LayoutMember::nominal(members[0].role)])[0];
            assert!(d.trigger_arrival(now, &members[0], slot, Image::default(), StageMood::Idle));
            let start = d.active_arrival(now).unwrap();
            let mid = d.active_arrival(now + Duration::from_millis(1500)).unwrap();
            assert!(start.peek_x < 0.0 && mid.peek_x > 0.0);
            assert_eq!(mid.peek_w, slot.width as f32);
            assert_eq!(mid.peek_h, slot.height as f32 * ARRIVAL_BUST_FRACTION);
            assert_eq!(mid.greeting, "Hi everyone! · atlas");
            d.sync(now, quiet, &members, None);
            assert!(d.active_solo().is_none() && d.active_arrival(now).is_none());
            assert_eq!(d.member_motion(now, &members[0], 0), MemberMotion::default());
        }
        assert_eq!(StageMood::Music.pose_state(), State::Music);
        assert_eq!(StageMood::Dnd.pose_state(), State::Muted);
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

    #[test]
    fn key_plate_preserves_dark_interior_ink_and_clears_exterior_and_wide_leg_gap() {
        let mut img = DecodedRgba {
            width: 50,
            height: 50,
            pixels: vec![0; 50 * 50 * 4],
        };
        for y in 0..50 {
            for x in 0..50 {
                let figure = (3..47).contains(&x) && (3..47).contains(&y);
                let gap = (20..35).contains(&x) && (20..35).contains(&y);
                let ink = x == 8 && (6..44).contains(&y)
                    || (10..15).contains(&x) && (10..15).contains(&y);
                let value = if figure && !gap && !ink {
                    if x == 3 { 12 } else { 100 }
                } else {
                    0
                };
                img.pixels[(y * 50 + x) * 4..(y * 50 + x) * 4 + 4]
                    .copy_from_slice(&[value, value, value, 255]);
            }
        }
        key_plate(&mut img, Rgb(0, 0, 0));
        let alpha = |x: usize, y: usize| img.pixels[(y * 50 + x) * 4 + 3];
        assert_eq!(alpha(0, 0), 0);
        assert_eq!(alpha(25, 25), 0);
        assert_eq!(alpha(12, 12), 255);
        assert_eq!(alpha(8, 25), 255);
        assert_eq!(alpha(3, 25), 127);
    }

    #[test]
    fn layout_gathering_respects_height_cm_order_invariantly() {
        use MemberRole::*;
        let member = |role, cm| LayoutMember {
            height_cm: Some(cm),
            ..LayoutMember::nominal(role)
        };
        let atlas = member(Adult, 180.0);
        let nova = member(Adult, 155.0);
        let pip = member(Child, 105.0);
        let bark = member(Pet, 45.0);
        let ratio = |members: &[LayoutMember], taller: usize| {
            let slots = layout_gathering(members);
            let tall = slots[taller].height;
            let short = slots[1 - taller].height;
            assert!(slots[3].height < slots[2].height && slots[2].height < short && short < tall);
            let r = short as f32 / tall as f32;
            assert!((0.83..=0.89).contains(&r));
            r
        };
        let a = ratio(&[atlas, nova, pip, bark], 0);
        let b = ratio(&[nova, atlas, pip, bark], 1);
        assert!((a - b).abs() <= 0.01);
    }

    #[test]
    fn reclining_sleep_pose_preserves_body_scale() {
        let adult_member = LayoutMember {
            height_cm: Some(180.0),
            ..LayoutMember::nominal(MemberRole::Adult)
        };
        let pet_member = LayoutMember {
            aspect: 1.76,
            height_cm: Some(100.0),
            ..LayoutMember::nominal(MemberRole::Pet)
        };
        for portrait in [false, true] {
            let slots = layout_gathering_for_pose(&[adult_member, pet_member], portrait, State::Sleeping);
            let adult = slots[0];
            let pet = slots[1];
            let expected_length = adult.height as f32 * 100.0 / 180.0;
            assert!((pet.width as f32 - expected_length).abs() <= 2.0);
            assert!((pet.width as f32 / pet.height as f32 - 1.76).abs() <= 0.02);

            let calibrated = [adult_member, LayoutMember { sleep_scale: 0.60, ..pet_member }];
            let sleep = layout_gathering_for_pose(&calibrated, portrait, State::Sleeping);
            let expected_length = sleep[0].height as f32 * 100.0 / 180.0 * 0.60;
            assert!((sleep[1].width as f32 - expected_length).abs() <= 2.0);
            assert_eq!(
                layout_gathering_in(&calibrated, portrait),
                layout_gathering_in(&[adult_member, pet_member], portrait),
            );
        }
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
    fn tap_runs_the_selected_member_in_music_and_is_silent_in_focus() {
        let kits = family_kits();
        let roster = PresenceRoster::from_ha_states(
            &json!([state("person.ash", "home", None), state("person.maple", "home", None)]),
            &kits,
            &family_config(),
        );
        let members = roster.gathering();
        let now = Instant::now();
        let mut director = StageDirector::new(20, 40).unwrap();
        director.sync(now, StageMood::Music, &members, None);
        assert_eq!(director.tap_member_now(now, "ash").unwrap().0, "ash");
        assert!(director.member_motion(now, &members[0], 0).is_solo == (members[0].slug == "ash"));
        director.tap_member_now(now, "maple").unwrap();
        assert_eq!(director.active_solo().unwrap().0, "maple");
        director.poll(now + Duration::from_secs(3));
        assert!(director.active_solo().is_none());
        assert_eq!(director.mood, StageMood::Music);
        for mood in [StageMood::Dnd, StageMood::Sleep] {
            director.sync(now, mood, &members, None);
            assert!(director.tap_member_now(now, "ash").is_none());
        }
    }

    #[test]
    fn arrivals_require_a_known_away_to_home_transition() {
        let kits = family_kits();
        let cfg = family_config();
        let roster = |states| PresenceRoster::from_ha_states(&states, &kits, &cfg);
        let home = roster(json!([state("person.ash", "home", None)]));
        for initial in [json!([]), json!([state("person.ash", "unavailable", None)])] {
            assert_eq!(home.arrivals_since(&roster(initial)).count(), 0);
        }
        let away = roster(json!([state("person.ash", "not_home", None)]));
        assert_eq!(home.arrivals_since(&away).collect::<Vec<_>>(), ["ash"]);
        assert_eq!(home.arrivals_since(&home).count(), 0);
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
        let names: Vec<&str> = r
            .display_entries()
            .iter()
            .map(|e| e.name.as_str())
            .collect();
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
        for (i, slot) in slots.iter().enumerate() {
            assert_eq!(slot.z_order, 10 + i as i32);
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
                        aspect,
                        ..LayoutMember::nominal(*r)
                    })
                    .collect();
                assert_valid(&roles, &layout_gathering(&input));
            }
        }
        assert!(layout_gathering(&[]).is_empty());
        let six: Vec<LayoutMember> = (0..6)
            .map(|_| LayoutMember::nominal(MemberRole::Adult))
            .collect();
        assert_eq!(layout_gathering(&six).len(), 6);
    }

    #[test]
    fn group_photo_keeps_adults_large_and_places_child_and_pet_in_front() {
        use MemberRole::*;
        let input = [Adult, Adult, Child, Pet].map(LayoutMember::nominal);
        for n in 1..=input.len() {
            let slots = layout_gathering(&input[..n]);
            assert!(slots[0].height >= 500);
            if n >= 2 {
                let [left, right] = [slots[0], slots[1]];
                assert_eq!(right.height, left.height);
                let overlap = (left.right() - right.x) as f32 / left.width.min(right.width) as f32;
                assert!((0.18..=0.28).contains(&overlap));
            }
            if n >= 3 {
                let (right, child) = (slots[1], slots[2]);
                assert!(child.height <= 220);
                assert!((right.x..right.right()).contains(&child.x));
                assert!(child.z_order > right.z_order && child.bottom() > right.bottom());
            }
            if n == 4 {
                assert_eq!(slots[3].bottom(), GATHERING_STAGE.bottom());
            }
        }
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
    fn prepared_idle_matches_png_and_rejects_corrupt_or_stale_data() {
        let root = tempfile::tempdir().unwrap();
        let reference = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../characters");
        character_fixtures::install(root.path(), &reference);
        let pack = root.path().join("alex");
        let char = character::load(&pack).unwrap();
        let (source, crop) = char.pose(State::Idle);
        let prepared = source.with_file_name(PREPARED_IDLE_NAME);
        let draw_idle = || decode_pose_sprite(&pack, State::Idle, 380).unwrap();
        let original = draw_idle();
        prepare_stage_idle(&pack).unwrap();
        let valid = std::fs::read(&prepared).unwrap();
        assert!(read_prepared_idle(source, crop, char.background).is_some());
        assert!(draw_idle() == original);

        let mut corrupt = valid.clone();
        corrupt[PREPARED_IDLE_HEADER_LEN] ^= 0xff;
        std::fs::write(&prepared, corrupt).unwrap();
        assert!(read_prepared_idle(source, crop, char.background).is_none());
        assert!(draw_idle() == original);

        std::fs::write(&prepared, &valid).unwrap();
        let manifest = pack.join("character.toml");
        let initial_manifest = std::fs::read_to_string(&manifest).unwrap();
        std::fs::write(&manifest, initial_manifest.replace("crop = [0,", "crop = [1,")).unwrap();
        let changed = character::load(&pack).unwrap();
        assert!(read_prepared_idle(source, changed.pose(State::Idle).1, changed.background).is_none());
        assert!(draw_idle() == original); // The one removed column was transparent plate.
        std::fs::write(manifest, initial_manifest).unwrap();

        let mut changed = image::open(source).unwrap().to_rgba8();
        for y in 320..330 {
            for x in 220..230 {
                changed.put_pixel(x, y, image::Rgba([255, 0, 0, 255]));
            }
        }
        changed.save(source).unwrap();
        assert!(read_prepared_idle(source, crop, char.background).is_none());
        let updated = draw_idle();
        assert!(updated != original);
        prepare_stage_idle(&pack).unwrap();
        assert!(read_prepared_idle(source, crop, char.background).is_some());
        assert!(draw_idle() == updated);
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
            let s = decode_pose_sprite(&k.dir, State::Idle, target).unwrap();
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

    #[test]
    fn director_renders_rigged_member_and_freezes_at_zero_fps_on_sleep_or_dnd() {
        let root = std::env::temp_dir().join(format!("stage-rig-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join("rig-atlas");
        std::fs::create_dir_all(dir.join("rig")).unwrap();
        image::RgbaImage::from_fn(40, 60, |_x, _y| image::Rgba([210, 170, 90, 255]))
            .save(dir.join("rig/body.png"))
            .unwrap();
        let rig_json = serde_json::json!({
            "version": 1,
            "id": "rig-atlas",
            "archetype": "adult",
            "canvas": [120, 200],
            "content_box": [10.0, 10.0, 110.0, 190.0],
            "parts": {
                "body": { "file": "rig/body.png", "rect": [40.0, 60.0, 40.0, 120.0] }
            },
            "bones": [
                { "id": "torso", "parent": null, "pivot": [60.0, 180.0], "z": 10, "part": "body" }
            ],
            "clips": {
                "idle": { "fps_cap": 30, "duration": 4.0, "tracks": { "torso": { "dy_amp": 5.0, "dy_hz": 0.5 } } },
                "happy": { "fps_cap": 30, "duration": 2.0, "tracks": { "torso": { "rot_amp": 8.0, "rot_hz": 1.0 } } },
                "music": { "fps_cap": 30, "duration": 2.0, "tracks": { "torso": { "rot_amp": 10.0, "rot_hz": 1.0 } } },
                "speaking": { "fps_cap": 30, "duration": 2.0, "tracks": { "torso": { "audio_dy": -4.0 } } },
                "sleep": { "fps_cap": 0, "duration": 4.0, "tracks": {} },
                "dnd": { "fps_cap": 0, "duration": 4.0, "tracks": {} }
            }
        });
        std::fs::write(dir.join("rig.json"), serde_json::to_vec(&rig_json).unwrap()).unwrap();

        let cast = [GatheringMember {
            slug: "rig-atlas".into(),
            name: "Rig Atlas".into(),
            role: MemberRole::Adult,
            entity_id: String::new(),
            pack_dir: dir,
        }];
        let mut director = StageDirector::new(18, 40).unwrap();
        let mut now = Instant::now();
        director.sync(now, StageMood::Idle, &cast, None);

        let deadline = Instant::now() + Duration::from_secs(5);
        while director.member_motion_image("rig-atlas").is_none() && Instant::now() < deadline {
            now += Duration::from_millis(40);
            director.poll(now);
            std::thread::sleep(Duration::from_millis(10));
        }
        let img = director
            .member_motion_image("rig-atlas")
            .expect("rig frame rendered");
        assert!(img.size().width > 0 && img.size().height > 0);
        // Feet stay planted via MemberMotion::default() while the rig animates.
        assert_eq!(
            director.member_motion(now, &cast[0], 0),
            MemberMotion::default()
        );

        // Music & Voice modes work too.
        now += Duration::from_millis(40);
        director.set_voice_state(State::Listening);
        director.sync(now, StageMood::Voice, &cast, Some("rig-atlas"));
        assert!(director.poll(now + Duration::from_millis(40)) || director.member_motion_image("rig-atlas").is_some());

        // Sleep and DND must freeze at 0 fps: clear motion_images and poll() returns false.
        for quiet in [StageMood::Sleep, StageMood::Dnd] {
            director.sync(now, quiet, &cast, None);
            assert!(director.member_motion_image("rig-atlas").is_none());
            assert!(!director.poll(now + Duration::from_millis(100)));
        }

        let _ = std::fs::remove_dir_all(&root);
    }
}
