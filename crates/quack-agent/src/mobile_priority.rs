// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Multi-device wake arbitration, nearby-display sound command routing, and
//! zero-secret `HouseholdShared` mobile sync payloads for Quack iOS & Flock peers.
//!
//! Design invariants:
//! - Fixed home displays (`DeviceClass::FixedDisplay`, priority `100`) always outrank
//!   mobile handsets (`DeviceClass::Mobile`, priority `10`) when both hear a wake word
//!   within [`WAKE_CONFLICT_WINDOW_MS`] or when a fixed display is already active.
//! - Mobile wake arbitration fails open (`ProceedLocal`) when away from home, offline,
//!   or when LAN peers do not reply within [`MOBILE_ARBITRATION_TIMEOUT_MS`].
//! - Sound/media commands (`sounds.*`, `music.*`, `youtube.play`, `ambient.*`) yield to a
//!   nearby home Quack display on LAN when the iPhone is using its built-in speaker, while
//!   staying local on headphones/AirPods, CarPlay, away from home, or explicit override.

use std::sync::Mutex;

use serde::{Deserialize, Serialize};

/// Wake-conflict window across LAN peers (ms). Two wakes within this span are treated
/// as hearing the same human utterance.
pub const WAKE_CONFLICT_WINDOW_MS: u64 = 450;

/// Maximum time a mobile handset waits for LAN wake-arbitration responses before
/// flushing its local pre-roll PCM buffer into Gemini Live (ms).
pub const MOBILE_ARBITRATION_TIMEOUT_MS: u64 = 180;

/// Maximum staleness of a LAN proximity sighting before treating the home display as not nearby.
pub const NEARBY_DISPLAY_MAX_AGE_MS: u64 = 120_000;

/// Physical form factor determining default wake-arbitration priority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceClass {
    /// Dedicated wall/countertop appliance (ThinkSmart View, Nest Hub, etc.).
    FixedDisplay,
    /// Docked tablet running Quack in display mode.
    TabletDisplay,
    /// Personal phone handset (Quack iOS).
    Mobile,
}

impl DeviceClass {
    /// Deterministic default wake priority (higher wins).
    pub const fn default_priority(self) -> u8 {
        match self {
            Self::FixedDisplay => 100,
            Self::TabletDisplay => 60,
            Self::Mobile => 10,
        }
    }
}

/// Coarse voice/media lifecycle state advertised during LAN wake arbitration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WakePhaseSnapshot {
    #[default]
    Idle,
    Listening,
    Thinking,
    Speaking,
    MediaPlaying,
}

impl WakePhaseSnapshot {
    /// True when the unit is actively handling a live voice conversation turn.
    pub const fn is_voice_active(self) -> bool {
        matches!(self, Self::Listening | Self::Thinking | Self::Speaking)
    }
}

/// Outbound wake claim sent from a waking handset (or peer) to paired LAN displays.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WakeClaimRequest {
    pub unit_id: String,
    pub friendly_name: String,
    pub device_class: DeviceClass,
    pub priority: u8,
    /// Wall-clock UTC timestamp (milliseconds) when wake detection fired.
    pub wake_unix_ms: u64,
    /// Optional acoustic speech RMS energy in dBFS (used only as same-class tiebreaker).
    #[serde(default)]
    pub acoustic_rms_dbfs: Option<f32>,
}

/// Reply returned by a paired LAN display from `POST /api/wake/arbitrate`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WakeArbitrationReply {
    pub responder_unit_id: String,
    pub responder_name: String,
    pub responder_class: DeviceClass,
    pub responder_priority: u8,
    pub responder_phase: WakePhaseSnapshot,
    /// True when the caller should cancel its local wake and let this responder handle the turn.
    pub yield_to_responder: bool,
    pub reason: String,
    #[serde(default)]
    pub responder_last_wake_unix_ms: Option<u64>,
}

/// Final arbitration verdict evaluated on the mobile client after collecting peer replies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum MobileWakeDecision {
    /// No higher-priority nearby display claimed the wake — proceed locally.
    ProceedLocal,
    /// A higher-priority nearby display is handling this command — silently cancel local turn.
    YieldToDisplay {
        unit_id: String,
        friendly_name: String,
        reason: String,
    },
}

#[derive(Debug, Clone)]
struct ArbitrationState {
    unit_id: String,
    friendly_name: String,
    device_class: DeviceClass,
    priority: u8,
    phase: WakePhaseSnapshot,
    last_wake_unix_ms: Option<u64>,
    last_wake_rms_dbfs: Option<f32>,
}

/// Thread-safe tracker recording local wake timestamps and voice phase for LAN arbitration.
pub struct WakeArbitrationTracker {
    inner: Mutex<ArbitrationState>,
}

impl WakeArbitrationTracker {
    pub fn new(unit_id: impl Into<String>, friendly_name: impl Into<String>, device_class: DeviceClass) -> Self {
        Self {
            inner: Mutex::new(ArbitrationState {
                unit_id: unit_id.into(),
                friendly_name: friendly_name.into(),
                device_class,
                priority: device_class.default_priority(),
                phase: WakePhaseSnapshot::Idle,
                last_wake_unix_ms: None,
                last_wake_rms_dbfs: None,
            }),
        }
    }

    pub fn update_identity(&self, unit_id: impl Into<String>, friendly_name: impl Into<String>) {
        if let Ok(mut guard) = self.inner.lock() {
            let uid = unit_id.into();
            if !uid.trim().is_empty() {
                guard.unit_id = uid;
            }
            let name = friendly_name.into();
            if !name.trim().is_empty() {
                guard.friendly_name = name;
            }
        }
    }

    pub fn record_wake(&self, wake_unix_ms: u64, acoustic_rms_dbfs: Option<f32>) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.last_wake_unix_ms = Some(wake_unix_ms);
            guard.last_wake_rms_dbfs = acoustic_rms_dbfs;
            if guard.phase == WakePhaseSnapshot::Idle {
                guard.phase = WakePhaseSnapshot::Listening;
            }
        }
    }

    pub fn set_phase(&self, phase: WakePhaseSnapshot) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.phase = phase;
        }
    }

    pub fn snapshot(&self) -> (String, String, DeviceClass, u8, WakePhaseSnapshot, Option<u64>) {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        (
            guard.unit_id.clone(),
            guard.friendly_name.clone(),
            guard.device_class,
            guard.priority,
            guard.phase,
            guard.last_wake_unix_ms,
        )
    }

    /// Evaluate an incoming peer wake claim against this unit's live wake & phase state.
    pub fn evaluate_peer_claim(
        &self,
        claim: &WakeClaimRequest,
        now_unix_ms: u64,
    ) -> WakeArbitrationReply {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());

        // Never yield to self if a loopbacked probe hits our own endpoint.
        if !claim.unit_id.is_empty() && claim.unit_id == guard.unit_id {
            return WakeArbitrationReply {
                responder_unit_id: guard.unit_id.clone(),
                responder_name: guard.friendly_name.clone(),
                responder_class: guard.device_class,
                responder_priority: guard.priority,
                responder_phase: guard.phase,
                yield_to_responder: false,
                reason: "self".to_string(),
                responder_last_wake_unix_ms: guard.last_wake_unix_ms,
            };
        }

        // 1. If this unit is actively handling a voice turn and outranks the caller, caller yields.
        if guard.phase.is_voice_active() && guard.priority > claim.priority {
            return WakeArbitrationReply {
                responder_unit_id: guard.unit_id.clone(),
                responder_name: guard.friendly_name.clone(),
                responder_class: guard.device_class,
                responder_priority: guard.priority,
                responder_phase: guard.phase,
                yield_to_responder: true,
                reason: "active_session".to_string(),
                responder_last_wake_unix_ms: guard.last_wake_unix_ms,
            };
        }

        // 2. Simultaneous wake within WAKE_CONFLICT_WINDOW_MS (measured against claim or now).
        if let Some(local_wake) = guard.last_wake_unix_ms {
            let delta_claim = local_wake.abs_diff(claim.wake_unix_ms);
            let delta_now = local_wake.abs_diff(now_unix_ms);
            if delta_claim <= WAKE_CONFLICT_WINDOW_MS || delta_now <= WAKE_CONFLICT_WINDOW_MS {
                let local_wins = if guard.priority != claim.priority {
                    guard.priority > claim.priority
                } else {
                    match (guard.last_wake_rms_dbfs, claim.acoustic_rms_dbfs) {
                        (Some(a), Some(b)) if (a - b).abs() > 1.5 => a > b,
                        _ => guard.unit_id < claim.unit_id,
                    }
                };
                if local_wins {
                    return WakeArbitrationReply {
                        responder_unit_id: guard.unit_id.clone(),
                        responder_name: guard.friendly_name.clone(),
                        responder_class: guard.device_class,
                        responder_priority: guard.priority,
                        responder_phase: guard.phase,
                        yield_to_responder: true,
                        reason: "higher_priority_simultaneous_wake".to_string(),
                        responder_last_wake_unix_ms: guard.last_wake_unix_ms,
                    };
                }
            }
        }

        WakeArbitrationReply {
            responder_unit_id: guard.unit_id.clone(),
            responder_name: guard.friendly_name.clone(),
            responder_class: guard.device_class,
            responder_priority: guard.priority,
            responder_phase: guard.phase,
            yield_to_responder: false,
            reason: "no_conflict".to_string(),
            responder_last_wake_unix_ms: guard.last_wake_unix_ms,
        }
    }
}

/// Combine all peer arbitration responses collected within [`MOBILE_ARBITRATION_TIMEOUT_MS`].
/// Always fails open (`ProceedLocal`) if no peer claimed the wake.
pub fn decide_mobile_wake(
    local_claim: &WakeClaimRequest,
    replies: &[WakeArbitrationReply],
) -> MobileWakeDecision {
    let winner = replies
        .iter()
        .filter(|r| r.yield_to_responder && r.responder_unit_id != local_claim.unit_id)
        .max_by(|a, b| {
            a.responder_priority
                .cmp(&b.responder_priority)
                .then_with(|| b.responder_unit_id.cmp(&a.responder_unit_id))
        });

    match winner {
        Some(w) => MobileWakeDecision::YieldToDisplay {
            unit_id: w.responder_unit_id.clone(),
            friendly_name: w.responder_name.clone(),
            reason: w.reason.clone(),
        },
        None => MobileWakeDecision::ProceedLocal,
    }
}

/// Active iOS audio output route reported by `AVAudioSession.currentRoute`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MobileAudioRoute {
    /// Built-in iPhone/iPad speaker or receiver.
    #[default]
    BuiltInSpeaker,
    /// AirPods, Bluetooth headphones, or wired headphones (personal audio stays on phone).
    Headphones,
    /// CarPlay or Bluetooth hands-free vehicle audio (always local).
    BluetoothCar,
    /// AirPlay external speaker route.
    AirPlay,
}

/// Reachable home Quack display discovered on LAN / Flock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NearbyDisplayTarget {
    pub unit_id: String,
    pub friendly_name: String,
    /// True only when reachable over local home Wi-Fi LAN (not remote Tailscale/cellular).
    pub is_lan: bool,
    /// Optional BLE/Wi-Fi proximity age in milliseconds.
    #[serde(default)]
    pub seen_age_ms: u64,
}

/// Proximity and preference inputs evaluated before executing sound/media tools on mobile.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct MobileProximityContext {
    pub nearby_display: Option<NearbyDisplayTarget>,
    pub audio_route: MobileAudioRoute,
    /// User setting: yield room sound/media commands to a nearby home Quack display (default true).
    pub prefer_nearby_display_for_sound: bool,
    /// Per-utterance override (e.g., user explicitly asked to play "on my phone").
    pub explicit_local_override: bool,
}

/// Routing decision for a voice tool call originating on Quack iOS.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "route", rename_all = "snake_case")]
pub enum SoundRoutingDecision {
    /// Execute directly on the iPhone's local `QuackRuntime`.
    ExecuteLocal { reason: String },
    /// Delegate the sound/media command to the nearby home Quack display (`POST /api/tool`).
    DelegateToNearbyDisplay {
        unit_id: String,
        friendly_name: String,
        reason: String,
    },
}

/// Returns `true` for ambient/media/sound tools that should defer to a nearby home Quack
/// display's speakers when the user is on home Wi-Fi without headphones.
pub fn is_room_sound_tool(canonical_tool: &str) -> bool {
    matches!(
        canonical_tool,
        "sounds.play"
            | "sounds.close"
            | "music.play"
            | "music.control"
            | "music.sleep_timer"
            | "youtube.play"
            | "youtube.control"
            | "media.stop"
            | "ambient.start"
            | "ambient.stop"
            | "speaker.volume"
    )
}

/// Deterministically decide whether a tool call on Quack iOS should execute locally on the
/// handset or delegate to a nearby home Quack display.
pub fn route_mobile_tool_call(
    canonical_tool: &str,
    ctx: &MobileProximityContext,
) -> SoundRoutingDecision {
    if !is_room_sound_tool(canonical_tool) {
        return SoundRoutingDecision::ExecuteLocal {
            reason: "non_sound_tool".to_string(),
        };
    }
    if ctx.explicit_local_override {
        return SoundRoutingDecision::ExecuteLocal {
            reason: "explicit_local_override".to_string(),
        };
    }
    if !ctx.prefer_nearby_display_for_sound {
        return SoundRoutingDecision::ExecuteLocal {
            reason: "user_prefers_local".to_string(),
        };
    }
    if matches!(
        ctx.audio_route,
        MobileAudioRoute::Headphones | MobileAudioRoute::BluetoothCar
    ) {
        return SoundRoutingDecision::ExecuteLocal {
            reason: "personal_audio_route".to_string(),
        };
    }
    let Some(target) = ctx.nearby_display.as_ref() else {
        return SoundRoutingDecision::ExecuteLocal {
            reason: "no_nearby_display".to_string(),
        };
    };
    if !target.is_lan {
        return SoundRoutingDecision::ExecuteLocal {
            reason: "remote_not_nearby".to_string(),
        };
    }
    if target.seen_age_ms > NEARBY_DISPLAY_MAX_AGE_MS {
        return SoundRoutingDecision::ExecuteLocal {
            reason: "nearby_sighting_stale".to_string(),
        };
    }

    SoundRoutingDecision::DelegateToNearbyDisplay {
        unit_id: target.unit_id.clone(),
        friendly_name: target.friendly_name.clone(),
        reason: "nearby_display_sound_priority".to_string(),
    }
}

/// Compact, zero-secret Home Assistant entity summary synced to Quack iOS for local prompt context.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncedHomeEntity {
    pub entity_id: String,
    pub friendly_name: String,
    pub state: String,
    #[serde(default)]
    pub area_name: Option<String>,
}

/// Compact active timer summary synced across the household Flock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncedTimerSummary {
    pub id: String,
    pub label: String,
    pub remaining_secs: u64,
    pub paused: bool,
}

/// Zero-secret `HouseholdShared` sync bundle pulled by Quack iOS from a paired home Quack display
/// (`GET /api/mobile/sync-bundle`). Never contains raw API keys, OAuth secrets, or HA tokens.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MobileSyncBundle {
    pub schema_version: u32,
    pub unit_id: String,
    pub friendly_name: String,
    pub room: Option<String>,
    pub ui_language: String,
    pub spoken_languages: Vec<String>,
    pub voice_name: String,
    pub home_assistant_connected: bool,
    pub home_entities: Vec<SyncedHomeEntity>,
    pub household_memory_facts: Vec<String>,
    pub active_timers: Vec<SyncedTimerSummary>,
    pub wake_phase: WakePhaseSnapshot,
    pub synced_at_unix_ms: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_mobile_claim(wake_unix_ms: u64) -> WakeClaimRequest {
        WakeClaimRequest {
            unit_id: "ios-iphone-1".into(),
            friendly_name: "iPhone".into(),
            device_class: DeviceClass::Mobile,
            priority: DeviceClass::Mobile.default_priority(),
            wake_unix_ms,
            acoustic_rms_dbfs: Some(-22.0),
        }
    }

    #[test]
    fn fixed_display_wins_simultaneous_wake_over_mobile() {
        let kitchen = WakeArbitrationTracker::new("unit-kitchen", "Kitchen", DeviceClass::FixedDisplay);
        kitchen.record_wake(10_000, Some(-28.0));

        let reply = kitchen.evaluate_peer_claim(&sample_mobile_claim(10_120), 10_150);
        assert!(reply.yield_to_responder);
        assert_eq!(reply.reason, "active_session");

        let decision = decide_mobile_wake(&sample_mobile_claim(10_120), &[reply]);
        assert_eq!(
            decision,
            MobileWakeDecision::YieldToDisplay {
                unit_id: "unit-kitchen".into(),
                friendly_name: "Kitchen".into(),
                reason: "active_session".into(),
            }
        );
    }

    #[test]
    fn idle_fixed_display_still_wins_simultaneous_wake_within_window() {
        let kitchen = WakeArbitrationTracker::new("unit-kitchen", "Kitchen", DeviceClass::FixedDisplay);
        kitchen.record_wake(20_000, Some(-30.0));
        kitchen.set_phase(WakePhaseSnapshot::Idle);

        let reply = kitchen.evaluate_peer_claim(&sample_mobile_claim(20_300), 20_350);
        assert!(reply.yield_to_responder);
        assert_eq!(reply.reason, "higher_priority_simultaneous_wake");
    }

    #[test]
    fn idle_fixed_display_does_not_block_mobile_outside_conflict_window() {
        let kitchen = WakeArbitrationTracker::new("unit-kitchen", "Kitchen", DeviceClass::FixedDisplay);
        kitchen.record_wake(10_000, Some(-25.0));
        kitchen.set_phase(WakePhaseSnapshot::Idle);

        let reply = kitchen.evaluate_peer_claim(&sample_mobile_claim(12_000), 12_050);
        assert!(!reply.yield_to_responder);
        assert_eq!(
            decide_mobile_wake(&sample_mobile_claim(12_000), &[reply]),
            MobileWakeDecision::ProceedLocal
        );
    }

    #[test]
    fn equal_priority_displays_break_tie_by_rms_then_unit_id() {
        let a = WakeArbitrationTracker::new("unit-a", "Kitchen", DeviceClass::FixedDisplay);
        a.record_wake(30_000, Some(-20.0));
        a.set_phase(WakePhaseSnapshot::Idle);

        let claim_b = WakeClaimRequest {
            unit_id: "unit-b".into(),
            friendly_name: "Office".into(),
            device_class: DeviceClass::FixedDisplay,
            priority: DeviceClass::FixedDisplay.default_priority(),
            wake_unix_ms: 30_050,
            acoustic_rms_dbfs: Some(-26.0),
        };
        let reply_a = a.evaluate_peer_claim(&claim_b, 30_060);
        assert!(reply_a.yield_to_responder, "louder FixedDisplay should win");

        // Quieter display should not claim win against louder peer.
        let b = WakeArbitrationTracker::new("unit-b", "Office", DeviceClass::FixedDisplay);
        b.record_wake(30_050, Some(-26.0));
        b.set_phase(WakePhaseSnapshot::Idle);
        let claim_a = WakeClaimRequest {
            unit_id: "unit-a".into(),
            friendly_name: "Kitchen".into(),
            device_class: DeviceClass::FixedDisplay,
            priority: DeviceClass::FixedDisplay.default_priority(),
            wake_unix_ms: 30_000,
            acoustic_rms_dbfs: Some(-20.0),
        };
        assert!(!b.evaluate_peer_claim(&claim_a, 30_060).yield_to_responder);
    }

    #[test]
    fn sound_commands_delegate_to_nearby_lan_display_unless_headphones_or_remote() {
        let nearby = NearbyDisplayTarget {
            unit_id: "unit-kitchen".into(),
            friendly_name: "Kitchen".into(),
            is_lan: true,
            seen_age_ms: 1_500,
        };
        let ctx_home_speaker = MobileProximityContext {
            nearby_display: Some(nearby.clone()),
            audio_route: MobileAudioRoute::BuiltInSpeaker,
            prefer_nearby_display_for_sound: true,
            explicit_local_override: false,
        };
        assert_eq!(
            route_mobile_tool_call("sounds.play", &ctx_home_speaker),
            SoundRoutingDecision::DelegateToNearbyDisplay {
                unit_id: "unit-kitchen".into(),
                friendly_name: "Kitchen".into(),
                reason: "nearby_display_sound_priority".into(),
            }
        );
        assert_eq!(
            route_mobile_tool_call("music.play", &ctx_home_speaker),
            SoundRoutingDecision::DelegateToNearbyDisplay {
                unit_id: "unit-kitchen".into(),
                friendly_name: "Kitchen".into(),
                reason: "nearby_display_sound_priority".into(),
            }
        );
        // Non-sound tools still execute locally on iPhone.
        assert!(matches!(
            route_mobile_tool_call("weather.get", &ctx_home_speaker),
            SoundRoutingDecision::ExecuteLocal { .. }
        ));

        // Wearing AirPods -> sound plays locally in your ears!
        let mut ctx_airpods = ctx_home_speaker.clone();
        ctx_airpods.audio_route = MobileAudioRoute::Headphones;
        assert_eq!(
            route_mobile_tool_call("music.play", &ctx_airpods),
            SoundRoutingDecision::ExecuteLocal {
                reason: "personal_audio_route".into()
            }
        );

        // Away from home (Tailscale only, not LAN) -> plays locally!
        let mut ctx_away = ctx_home_speaker.clone();
        ctx_away.nearby_display = Some(NearbyDisplayTarget {
            is_lan: false,
            ..nearby.clone()
        });
        assert_eq!(
            route_mobile_tool_call("sounds.play", &ctx_away),
            SoundRoutingDecision::ExecuteLocal {
                reason: "remote_not_nearby".into()
            }
        );

        // Explicit local override ("on my phone") -> plays locally!
        let mut ctx_override = ctx_home_speaker;
        ctx_override.explicit_local_override = true;
        assert_eq!(
            route_mobile_tool_call("sounds.play", &ctx_override),
            SoundRoutingDecision::ExecuteLocal {
                reason: "explicit_local_override".into()
            }
        );
    }
}
