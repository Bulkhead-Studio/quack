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
pub const WAKE_BID_WINDOW_MS: u64 = 1_500;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeerWakeBid {
    pub bid_id: String,
    pub device_id: String,
    pub detected_at_unix_ms: u64,
    pub score: f32,
    pub margin: f32,
    pub pre_agc_rms_dbfs: f32,
    pub snr_db: f32,
}

impl PeerWakeBid {
    pub fn new(device_id: String, score: f32, margin: f32, pre_agc_rms_dbfs: f32, snr_db: f32) -> Self {
        Self {
            bid_id: Uuid::new_v4().to_string(),
            device_id,
            detected_at_unix_ms: chrono::Utc::now().timestamp_millis().max(0) as u64,
            score,
            margin,
            pre_agc_rms_dbfs,
            snr_db,
        }
    }

    pub(crate) fn valid_for(&self, device_id: &str) -> bool {
        self.device_id == device_id && !device_id.is_empty()
            && (1..=64).contains(&self.bid_id.len())
            && self.bid_id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            && [self.score, self.margin, self.pre_agc_rms_dbfs, self.snr_db].iter().all(|v| v.is_finite())
    }

    fn proximity(&self) -> f32 {
        0.6 * self.snr_db.clamp(-10.0, 40.0)
            + 25.0 * self.margin.clamp(0.0, 1.5)
            + 0.4 * (self.pre_agc_rms_dbfs + 60.0).clamp(0.0, 60.0)
    }

    fn competes(&self, other: &Self) -> bool {
        self.detected_at_unix_ms.abs_diff(other.detected_at_unix_ms) <= WAKE_BID_WINDOW_MS
    }

    fn beats(&self, other: &Self) -> bool {
        self.proximity() > other.proximity()
            || (self.proximity() == other.proximity() && self.device_id < other.device_id)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WakeBidDecision {
    AcceptPeer,
    LocalWins,
    LocalBusy,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PeerWakeBidDecision {
    pub decision: WakeBidDecision,
    pub winner_device_id: String,
    pub local_bid: Option<PeerWakeBid>,
}

struct DisplayLease {
    device_id: String,
    bid_id: String,
    until: Instant,
}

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
    local_bid: Option<(PeerWakeBid, Instant)>,
    display: Option<DisplayLease>,
    // A request can reach this display before its detector publishes the same wake.
    pending_bid: Option<(PeerWakeBid, Instant)>,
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
        if self.display.as_ref().is_some_and(|lease| lease.until <= now) {
            self.display = None;
        }
        if self.pending_bid.as_ref().is_some_and(|(_, until)| *until < now) {
            self.pending_bid = None;
        }
        if self.local_bid.as_ref().is_some_and(|(_, until)| *until < now) {
            self.local_bid = None;
        }
        while self.closed.front().is_some_and(|turn| turn.until <= now) {
            self.closed.pop_front();
        }
        if self.peer.as_ref().is_some_and(|turn| turn.until <= now) {
            let expired = self.peer.take().expect("checked active peer");
            self.close(&expired.device, expired.id, now);
        }
    }

    fn yield_to(&mut self, device_id: &str, bid_id: &str, now: Instant) {
        if self.display.as_ref().is_some_and(|d| d.device_id == device_id && d.bid_id == bid_id) {
            return;
        }
        self.display = Some(DisplayLease {
            device_id: device_id.to_owned(),
            bid_id: bid_id.to_owned(),
            until: now + Duration::from_millis(WAKE_BID_WINDOW_MS),
        });
    }

    fn busy(&self) -> bool {
        self.starting_local || self.phase.is_voice_active() || self.peer.is_some()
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
            || self.display.is_some()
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
    /// Register before dispatching requests. A previously granted lease fences late detections.
    pub fn register_local_bid(&self, bid: &PeerWakeBid) -> bool {
        let mut room = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        room.expire(now);
        if room.peer.is_some() || room.starting_local || room.display.is_some() || !bid.valid_for(&bid.device_id) {
            return false;
        }
        room.local_bid = Some((bid.clone(), now + Duration::from_millis(WAKE_BID_WINDOW_MS)));
        if let Some((peer, _)) = room.pending_bid.take()
            && peer.competes(bid) && peer.beats(bid)
        {
            room.yield_to(&peer.device_id, &peer.bid_id, now);
            return false;
        }
        true
    }

    /// The transport binds the bid to its authenticated same-home unit before admission.
    pub fn decide_peer_wake(&self, local_id: &str, peer: &PeerWakeBid) -> PeerWakeBidDecision {
        let mut room = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        room.expire(now);
        let local_bid = room.local_bid.as_ref().map(|(bid, _)| bid.clone());
        let competes_with_local = local_bid.as_ref().is_some_and(|local| local.competes(peer));
        let decision = if room.busy() && competes_with_local {
            WakeBidDecision::LocalBusy
        } else if local_bid.as_ref().is_some_and(|local| local.competes(peer) && local.beats(peer)) {
            WakeBidDecision::LocalWins
        } else {
            // Non-overlapping detections are independent. Never suppress a different local turn.
            if competes_with_local {
                room.yield_to(&peer.device_id, &peer.bid_id, now);
            } else if !room.busy()
                && room.pending_bid.as_ref().is_none_or(|(other, _)| {
                    !other.competes(peer) || peer.beats(other)
                })
            {
                room.pending_bid = Some((peer.clone(), now + Duration::from_millis(WAKE_BID_WINDOW_MS)));
            }
            WakeBidDecision::AcceptPeer
        };
        PeerWakeBidDecision {
            decision,
            winner_device_id: if decision == WakeBidDecision::AcceptPeer {
                peer.device_id.clone()
            } else {
                local_id.to_owned()
            },
            local_bid,
        }
    }

    /// Ignore delayed replies from previous elections. A busy peer may have started
    /// from a tap and have no acoustic bid, so use our request ID for its lease.
    pub(crate) fn apply_peer_decision(
        &self,
        local: &PeerWakeBid,
        peer_id: &str,
        reply: &PeerWakeBidDecision,
    ) {
        if reply.winner_device_id != peer_id {
            return;
        }
        let bid_id = match reply.decision {
            WakeBidDecision::AcceptPeer => return,
            WakeBidDecision::LocalBusy => &local.bid_id,
            WakeBidDecision::LocalWins => {
                let Some(winner) = reply.local_bid.as_ref().filter(|bid| {
                    bid.valid_for(peer_id) && bid.competes(local) && bid.beats(local)
                }) else {
                    return;
                };
                &winner.bid_id
            }
        };
        let mut room = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        room.expire(now);
        if room.local_bid.as_ref().is_some_and(|(bid, _)| bid == local) {
            room.yield_to(peer_id, bid_id, now);
        }
    }

    pub(crate) fn local_bid_won(&self, local: &PeerWakeBid) -> bool {
        let mut room = self.state.lock().unwrap_or_else(|e| e.into_inner());
        room.expire(Instant::now());
        room.peer.is_none()
            && !room.starting_local
            && room.display.is_none()
            && room.local_bid.as_ref().is_some_and(|(bid, _)| bid == local)
    }

    pub fn release_peer_wake(&self, device_id: &str, bid_id: &str) -> bool {
        let mut room = self.state.lock().unwrap_or_else(|e| e.into_inner());
        room.expire(Instant::now());
        if room.pending_bid.as_ref().is_some_and(|(p, _)| p.device_id == device_id && p.bid_id == bid_id) {
            room.pending_bid = None;
            return true;
        }
        if room.display.as_ref().is_some_and(|d| d.device_id == device_id && d.bid_id == bid_id) {
            room.display = None;
            return true;
        }
        false
    }

    pub fn try_begin_local(&self) -> Option<LocalVoiceAdmission<'_>> {
        let mut room = self.state.lock().unwrap_or_else(|e| e.into_inner());
        room.expire(Instant::now());
        if room.peer.is_some() || room.starting_local || room.display.is_some() {
            return None;
        }
        room.starting_local = true;
        Some(LocalVoiceAdmission(self))
    }

    /// Explicit user tap on this display always clears any acoustic peer-yield lease so
    /// a deliberate touch is never ignored, while still honoring an active paired-phone turn.
    pub fn try_begin_local_for_tap(&self) -> Option<LocalVoiceAdmission<'_>> {
        let mut room = self.state.lock().unwrap_or_else(|e| e.into_inner());
        room.expire(Instant::now());
        if room.peer.is_some() || room.starting_local {
            return None;
        }
        room.display = None;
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

    fn election_pair(kitchen: &PeerWakeBid, office: &PeerWakeBid, winner: &str) {
        let a = WakeArbitrationTracker::default();
        let b = WakeArbitrationTracker::default();
        assert!(a.register_local_bid(kitchen));
        assert!(b.register_local_bid(office));
        let at_a = a.decide_peer_wake(&kitchen.device_id, office);
        let at_b = b.decide_peer_wake(&office.device_id, kitchen);
        assert_eq!(at_a.winner_device_id, winner);
        assert_eq!(at_b.winner_device_id, winner);
        a.apply_peer_decision(kitchen, &office.device_id, &at_b);
        b.apply_peer_decision(office, &kitchen.device_id, &at_a);
        assert_eq!(a.local_bid_won(kitchen), winner == kitchen.device_id);
        assert_eq!(b.local_bid_won(office), winner == office.device_id);
        assert_ne!(a.try_begin_local().is_some(), b.try_begin_local().is_some());
    }

    #[test]
    fn proximity_and_exact_ties_agree_in_both_directions() {
        let kitchen = PeerWakeBid::new("kitchen".into(), 0.7, 0.6, -22.0, 26.0);
        let mut office = PeerWakeBid::new("office".into(), 0.9, 0.3, -47.0, 8.0);
        office.detected_at_unix_ms = kitchen.detected_at_unix_ms + WAKE_BID_WINDOW_MS;
        election_pair(&kitchen, &office, "kitchen");
        election_pair(&office, &kitchen, "kitchen");
        office.pre_agc_rms_dbfs = kitchen.pre_agc_rms_dbfs;
        office.margin = kitchen.margin;
        office.snr_db = kitchen.snr_db;
        election_pair(&kitchen, &office, "kitchen");
        office.device_id = "den".into();
        election_pair(&kitchen, &office, "den");
    }

    #[test]
    fn independent_bids_and_busy_phases_preserve_admission() {
        let room = WakeArbitrationTracker::default();
        let local = PeerWakeBid::new("office".into(), 0.8, 0.3, -47.0, 8.0);
        let mut later_peer = PeerWakeBid::new("kitchen".into(), 0.7, 0.6, -22.0, 26.0);
        later_peer.detected_at_unix_ms = local.detected_at_unix_ms + WAKE_BID_WINDOW_MS + 1;
        assert!(room.register_local_bid(&local));
        assert_eq!(room.decide_peer_wake("office", &later_peer).decision, WakeBidDecision::AcceptPeer);
        assert!(room.try_begin_local().is_some());
        // Competing wake during active local phase returns LocalBusy and suppresses the peer's wake,
        // while an explicit tap on the losing display still succeeds via try_begin_local_for_tap.
        let mut competing_peer = PeerWakeBid::new("kitchen".into(), 0.7, 0.6, -22.0, 26.0);
        competing_peer.detected_at_unix_ms = local.detected_at_unix_ms;
        for phase in [WakePhaseSnapshot::Listening, WakePhaseSnapshot::Thinking, WakePhaseSnapshot::Speaking] {
            room.set_phase(phase);
            // Independent non-competing wake in another room is NOT silenced while Office is busy.
            assert_eq!(room.decide_peer_wake("office", &later_peer).decision, WakeBidDecision::AcceptPeer);
            let result = room.decide_peer_wake("office", &competing_peer);
            assert_eq!(result.decision, WakeBidDecision::LocalBusy);
            assert_eq!(result.winner_device_id, "office");
            let sender = WakeArbitrationTracker::default();
            assert!(sender.register_local_bid(&competing_peer));
            sender.apply_peer_decision(&competing_peer, "office", &result);
            assert!(sender.try_begin_local().is_none());
            assert!(sender.try_begin_local_for_tap().is_some());
        }
    }

    #[test]
    fn early_peer_bid_does_not_override_a_stronger_or_unrelated_local_wake() {
        let room = WakeArbitrationTracker::default();
        let local = PeerWakeBid::new("kitchen".into(), 0.7, 0.6, -22.0, 26.0);
        let peer = PeerWakeBid::new("office".into(), 0.8, 0.3, -47.0, 8.0);
        room.decide_peer_wake("kitchen", &peer);
        assert!(room.register_local_bid(&local));
        assert_eq!(room.decide_peer_wake("kitchen", &peer).decision, WakeBidDecision::LocalWins);
        let other = WakeArbitrationTracker::default();
        other.decide_peer_wake("office", &local);
        let mut later = peer;
        later.detected_at_unix_ms = local.detected_at_unix_ms + WAKE_BID_WINDOW_MS + 1;
        assert!(other.register_local_bid(&later));
    }

    #[test]
    fn display_lease_expires_or_releases_only_for_the_matching_bid() {
        let room = WakeArbitrationTracker::default();
        let peer = PeerWakeBid::new("kitchen".into(), 0.7, 0.6, -22.0, 26.0);
        let local = PeerWakeBid::new("office".into(), 0.8, 0.3, -47.0, 8.0);
        room.decide_peer_wake("office", &peer);
        assert!(!room.register_local_bid(&local));
        assert!(!room.release_peer_wake("kitchen", "old"));
        assert!(room.try_begin_local().is_none());
        assert!(!room.apply_claim("phone", Uuid::new_v4(), Acquire));
        assert!(room.release_peer_wake("kitchen", &peer.bid_id));
        assert!(room.try_begin_local().is_some());
        room.decide_peer_wake("office", &peer);
        room.state.lock().unwrap().expire(Instant::now() + VOICE_CLAIM_TTL);
        assert!(room.try_begin_local().is_some());
    }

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

    #[test]
    fn local_bid_won_succeeds_during_recovery_active_phase_when_no_peer_or_yield() {
        let room = WakeArbitrationTracker::default();
        room.set_phase(WakePhaseSnapshot::Listening);
        let bid = PeerWakeBid {
            bid_id: "bid-recovery-1".to_string(),
            device_id: "unit-kitchen".to_string(),
            detected_at_unix_ms: 1_750_000_000_000,
            margin: 0.45,
            pre_agc_rms_dbfs: -28.0,
            snr_db: 24.0,
            tie_breaker: 1,
        };
        assert!(
            room.register_local_bid(&bid),
            "recovery wake during leftover Listening phase must register when no phone/startup lock is held"
        );
        assert!(
            room.local_bid_won(&bid),
            "local_bid_won must permit recovery wake during leftover Listening phase without peer yield"
        );
    }
}
