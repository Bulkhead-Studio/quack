// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! A room display and its paired phones share a single voice-turn admission gate.
//! The first device to claim an idle room owns its conversation. Phone leases use the
//! receiver's monotonic clock and expire if the phone stops refreshing them.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const VOICE_CLAIM_TTL: Duration = Duration::from_secs(6);
const MAX_RECENTLY_CLOSED_TURNS: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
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
    fn is_voice_active(self) -> bool {
        matches!(self, Self::Listening | Self::Thinking | Self::Speaking)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoiceClaimAction {
    Acquire,
    Renew,
    Release,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VoiceClaimRequest {
    pub action: VoiceClaimAction,
    pub turn_id: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct VoiceClaimReply {
    pub granted: bool,
}

struct PeerTurn {
    device: String,
    id: Uuid,
    until: Instant,
}

impl PeerTurn {
    fn matches(&self, device: &str, id: Uuid) -> bool {
        self.device == device && self.id == id
    }
}

#[derive(Default)]
struct RoomState {
    phase: WakePhaseSnapshot,
    starting_local: bool,
    peer: Option<PeerTurn>,
    // A Stop can overtake Acquire on the LAN. Fence recently closed turns through
    // the retry window, including Stop for an acquisition still in flight.
    closed: VecDeque<PeerTurn>,
}

impl RoomState {
    fn close(&mut self, device: &str, id: Uuid, now: Instant) {
        if self.closed.iter().any(|turn| turn.matches(device, id)) {
            return;
        }
        if self.closed.len() == MAX_RECENTLY_CLOSED_TURNS {
            self.closed.pop_front();
        }
        self.closed.push_back(PeerTurn {
            device: device.to_owned(),
            id,
            until: now + VOICE_CLAIM_TTL,
        });
    }

    fn expire(&mut self, now: Instant) {
        while self.closed.front().is_some_and(|turn| turn.until <= now) {
            self.closed.pop_front();
        }
        if self.peer.as_ref().is_some_and(|turn| turn.until <= now) {
            let expired = self.peer.take().expect("checked active peer");
            self.close(&expired.device, expired.id, now);
        }
    }

    fn apply_claim_at(
        &mut self,
        device: &str,
        id: Uuid,
        action: VoiceClaimAction,
        now: Instant,
    ) -> bool {
        self.expire(now);
        let owns = self
            .peer
            .as_ref()
            .is_some_and(|turn| turn.matches(device, id));
        if action == VoiceClaimAction::Release {
            if owns {
                self.peer = None;
            }
            self.close(device, id, now);
            return owns;
        }
        if let Some(turn) = self.peer.as_mut() {
            if owns {
                turn.until = now + VOICE_CLAIM_TTL;
            }
            return owns;
        }
        if action != VoiceClaimAction::Acquire
            || self.starting_local
            || self.phase.is_voice_active()
            || self.closed.iter().any(|turn| turn.matches(device, id))
        {
            return false;
        }
        self.peer = Some(PeerTurn {
            device: device.to_owned(),
            id,
            until: now + VOICE_CLAIM_TTL,
        });
        true
    }
}

#[derive(Default)]
pub struct WakeArbitrationTracker {
    state: Mutex<RoomState>,
}

/// Keeps the room reserved through synchronous startup, even if dismissing a ringing
/// timer temporarily enters Idle. The published voice phase owns the room after startup.
#[must_use]
pub struct LocalVoiceAdmission<'a>(&'a WakeArbitrationTracker);

impl Drop for LocalVoiceAdmission<'_> {
    fn drop(&mut self) {
        self.0
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .starting_local = false;
    }
}

impl WakeArbitrationTracker {
    pub fn try_begin_local(&self) -> Option<LocalVoiceAdmission<'_>> {
        let mut room = self.state.lock().unwrap_or_else(|e| e.into_inner());
        room.expire(Instant::now());
        if room.peer.is_some() || room.starting_local {
            return None;
        }
        room.starting_local = true;
        Some(LocalVoiceAdmission(self))
    }

    pub fn set_phase(&self, phase: WakePhaseSnapshot) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).phase = phase;
    }

    pub fn phase(&self) -> WakePhaseSnapshot {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).phase
    }

    /// The HTTP caller supplies its authenticated pairing identity independently of the body.
    pub fn apply_claim(&self, device: &str, id: Uuid, action: VoiceClaimAction) -> bool {
        let mut room = self.state.lock().unwrap_or_else(|e| e.into_inner());
        room.apply_claim_at(device, id, action, Instant::now())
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
    use VoiceClaimAction::*;

    #[test]
    fn voice_claim_expiration_and_reordered_messages_keep_the_room_available() {
        let tracker = WakeArbitrationTracker::default();
        let apply = |device, id, action, now| {
            tracker
                .state
                .lock()
                .unwrap()
                .apply_claim_at(device, id, action, now)
        };
        let now = Instant::now();
        let first = Uuid::new_v4();
        let second = Uuid::new_v4();
        assert!(apply("phone", first, Acquire, now));
        assert!(tracker.try_begin_local().is_none());
        assert!(apply("phone", first, Renew, now + VOICE_CLAIM_TTL / 2));
        assert!(!apply("other", second, Acquire, now + VOICE_CLAIM_TTL));
        let after = now + VOICE_CLAIM_TTL * 2;
        assert!(!apply("phone", first, Renew, after));
        assert!(tracker.try_begin_local().is_some());
        assert!(!apply("phone", first, Acquire, after));
        assert!(!apply("phone", second, Release, after));
        assert!(!apply("phone", second, Acquire, after));
        assert!(apply("other", second, Acquire, after));
    }

    #[test]
    fn voice_claim_holds_admission_through_local_startup_and_releases_on_failure() {
        let room = WakeArbitrationTracker::default();
        let id = Uuid::new_v4();
        let admission = room.try_begin_local().unwrap();
        room.set_phase(WakePhaseSnapshot::Idle);
        assert!(!room.apply_claim("phone", id, Acquire));
        drop(admission);
        assert!(room.apply_claim("phone", id, Acquire));
        assert!(room.apply_claim("phone", id, Release));
    }

    #[test]
    fn voice_claim_concurrent_acquisition_has_exactly_one_winner() {
        use std::sync::Barrier;
        let room = WakeArbitrationTracker::default();
        let start = Barrier::new(2);
        let decided = Barrier::new(2);
        for _ in 0..64 {
            let id = Uuid::new_v4();
            std::thread::scope(|s| {
                let phone = s.spawn(|| {
                    start.wait();
                    let granted = room.apply_claim("phone", id, Acquire);
                    decided.wait();
                    granted
                });
                start.wait();
                let admission = room.try_begin_local();
                decided.wait();
                assert_ne!(phone.join().unwrap(), admission.is_some());
                drop(admission);
                room.apply_claim("phone", id, Release);
            });
        }
    }
}
