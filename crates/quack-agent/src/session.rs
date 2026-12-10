// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Session lifecycle management and monotonic `turn_id` / `presentation_id` fencing.
//!
//! Live voice APIs (Gemini Live / OpenAI Realtime) enforce 10–15 minute connection
//! lifetimes. This module tracks connection age, session resumption tokens, idle
//! shutdown, and monotonic fencing tokens so late tool outputs, async `sounds.create`
//! completions, or stale audio chunks can never clobber a newer turn or presentation.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// Default maximum age for a saved Gemini Live resumption handle before starting fresh
/// (45 s: preserves immediate in-thread follow-ups while preventing cross-wake accent/context bleed).
pub const DEFAULT_RESUME_TOKEN_MAX_AGE_SECS: u64 = 45;

fn default_resume_token_max_age_secs() -> u64 {
    DEFAULT_RESUME_TOKEN_MAX_AGE_SECS
}

/// Configuration for live voice session lifecycle thresholds.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionLifecycleConfig {
    /// Warm reconnect threshold before provider session limit (default: 9 min for 10–15 min cap).
    pub warm_reconnect_after_secs: u64,
    /// Hard maximum session age before forced reconnect (default: 14 min).
    pub max_session_age_secs: u64,
    /// Close an idle session after this many seconds without user/model activity.
    pub idle_close_after_secs: u64,
    /// Maximum age in seconds for reusing a saved resumption token (default: 45 s).
    #[serde(default = "default_resume_token_max_age_secs")]
    pub resume_token_max_age_secs: u64,
}

impl Default for SessionLifecycleConfig {
    fn default() -> Self {
        Self {
            warm_reconnect_after_secs: 9 * 60,
            max_session_age_secs: 14 * 60,
            idle_close_after_secs: 120,
            resume_token_max_age_secs: DEFAULT_RESUME_TOKEN_MAX_AGE_SECS,
        }
    }
}

/// Action recommended by the lifecycle manager at a given moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LifecycleAction {
    Healthy,
    WarmReconnect,
    CloseIdle,
}

/// Snapshot of session lifecycle status for diagnostics and `device.snapshot`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionStatus {
    pub active_turn_id: u64,
    pub active_presentation_id: u64,
    pub connected: bool,
    pub session_age_ms: u64,
    pub idle_ms: u64,
    pub reconnect_count: u64,
    pub has_resume_token: bool,
    pub recommended_action: LifecycleAction,
}

#[derive(Debug)]
struct InnerState {
    connected: bool,
    connected_at: Option<Instant>,
    last_activity_at: Option<Instant>,
    resume_token: Option<String>,
    resume_token_saved_at: Option<Instant>,
    resume_language: Option<String>,
    reconnect_count: u64,
    conversation_ended_turn_id: u64,
    conversation_ended_preserve_resume: bool,
}

/// Coordinates monotonic turn/presentation fencing and warm reconnect state.
pub struct SessionManager {
    config: SessionLifecycleConfig,
    turn_id: AtomicU64,
    presentation_id: AtomicU64,
    inner: Mutex<InnerState>,
}

impl SessionManager {
    pub fn new(config: SessionLifecycleConfig) -> Self {
        Self {
            config,
            turn_id: AtomicU64::new(0),
            presentation_id: AtomicU64::new(0),
            inner: Mutex::new(InnerState {
                connected: false,
                connected_at: None,
                last_activity_at: None,
                resume_token: None,
                resume_token_saved_at: None,
                resume_language: None,
                reconnect_count: 0,
                conversation_ended_turn_id: 0,
                conversation_ended_preserve_resume: false,
            }),
        }
    }

    /// Start a new turn and return its monotonic `turn_id`.
    /// Any in-flight work fenced with an older `turn_id` becomes stale immediately.
    pub fn begin_turn(&self) -> u64 {
        let mut g = self.inner.lock().unwrap();
        g.last_activity_at = Some(Instant::now());
        self.turn_id.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Current active `turn_id`.
    pub fn current_turn_id(&self) -> u64 {
        self.turn_id.load(Ordering::SeqCst)
    }

    /// Check whether `turn_id` is still the current turn.
    pub fn is_turn_current(&self, turn_id: u64) -> bool {
        turn_id != 0 && self.turn_id.load(Ordering::SeqCst) == turn_id
    }

    /// Synchronously executes `f` while holding the session mutex only if `turn_id` is still the
    /// current active turn, serializing outbound transport enqueueing against concurrent
    /// `begin_turn()` / `barge_in()` transitions.
    pub fn with_current_turn_lock<R>(&self, turn_id: u64, f: impl FnOnce() -> R) -> Option<R> {
        let _g = self.inner.lock().unwrap();
        if turn_id == 0 || self.turn_id.load(Ordering::SeqCst) != turn_id {
            return None;
        }
        Some(f())
    }

    /// Allocate a new monotonic `presentation_id` (e.g., when opening/changing Sounds).
    pub fn begin_presentation(&self) -> u64 {
        self.touch_activity();
        self.presentation_id.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Reserve the next presentation only if no intervening selection has taken over.
    pub fn begin_presentation_if_current(&self, expected: u64) -> Option<u64> {
        let next = expected.checked_add(1)?;
        self.presentation_id
            .compare_exchange(expected, next, Ordering::SeqCst, Ordering::SeqCst)
            .ok()?;
        self.touch_activity();
        Some(next)
    }

    /// Current active `presentation_id`.
    pub fn current_presentation_id(&self) -> u64 {
        self.presentation_id.load(Ordering::SeqCst)
    }

    /// Check whether `presentation_id` is still current.
    pub fn is_presentation_current(&self, presentation_id: u64) -> bool {
        presentation_id != 0 && self.presentation_id.load(Ordering::SeqCst) == presentation_id
    }

    /// Fence check for surfacing async work (e.g., `sounds.create` ready prompt):
    /// only surface if neither a newer turn nor a newer presentation has taken over.
    pub fn can_surface_async_result(&self, origin_turn_id: u64, origin_presentation_id: u64) -> bool {
        let cur_turn = self.turn_id.load(Ordering::SeqCst);
        let cur_pres = self.presentation_id.load(Ordering::SeqCst);
        cur_turn == origin_turn_id && cur_pres == origin_presentation_id
    }

    /// Trigger barge-in: advance `turn_id` immediately so stale audio/tool chunks drop.
    pub fn barge_in(&self) -> u64 {
        self.begin_turn()
    }

    /// Mark session as connected (at `now`).
    pub fn mark_connected(&self) {
        self.mark_connected_at(Instant::now());
    }

    pub fn mark_connected_at(&self, now: Instant) {
        let mut g = self.inner.lock().unwrap();
        if g.connected_at.is_some() {
            g.reconnect_count += 1;
        }
        g.connected = true;
        g.connected_at = Some(now);
        g.last_activity_at = Some(now);
    }

    /// Record a warm reconnect explicitly.
    pub fn record_reconnect(&self) {
        let now = Instant::now();
        let mut g = self.inner.lock().unwrap();
        g.reconnect_count += 1;
        g.connected = true;
        g.connected_at = Some(now);
        g.last_activity_at = Some(now);
    }

    /// Mark session as cleanly closed (e.g., idle shutdown).
    pub fn mark_closed(&self) {
        let mut g = self.inner.lock().unwrap();
        g.connected = false;
    }

    /// Record latest Gemini/provider resumption token.
    pub fn set_resume_token(&self, token: impl Into<String>) {
        self.set_resume_token_with_language(token, None);
    }

    pub fn set_resume_token_at(&self, token: impl Into<String>, now: Instant) {
        self.set_resume_token_with_language_at(token, None, now);
    }

    /// Record latest Gemini/provider resumption token scoped to a normalized language key.
    pub fn set_resume_token_with_language(
        &self,
        token: impl Into<String>,
        language_key: Option<&str>,
    ) {
        self.set_resume_token_with_language_at(token, language_key, Instant::now());
    }

    pub fn set_resume_token_with_language_at(
        &self,
        token: impl Into<String>,
        language_key: Option<&str>,
        now: Instant,
    ) {
        let mut g = self.inner.lock().unwrap();
        g.resume_token = Some(token.into());
        g.resume_token_saved_at = Some(now);
        g.resume_language = language_key
            .map(|l| l.trim().to_ascii_lowercase())
            .filter(|l| !l.is_empty());
    }

    pub fn clear_resume_token(&self) {
        let mut state = self.inner.lock().unwrap();
        state.resume_token = None;
        state.resume_token_saved_at = None;
        state.resume_language = None;
        state.connected = false;
    }

    /// End the active conversation turn. When `preserve_resume` is `true` (e.g.
    /// `conversation_end(reason="not_addressed")` silent step-back), the turn is marked ended
    /// and the connection closed WITHOUT clearing `resume_token`. When `false` (`"done"`),
    /// `resume_token` is cleared so the next wake starts fresh.
    pub fn end_conversation(&self, preserve_resume: bool) -> u64 {
        let tid = self.current_turn_id();
        let mut state = self.inner.lock().unwrap();
        state.connected = false;
        if !preserve_resume {
            state.resume_token = None;
            state.resume_token_saved_at = None;
            state.resume_language = None;
        }
        state.conversation_ended_turn_id = tid.max(1);
        state.conversation_ended_preserve_resume = preserve_resume;
        tid
    }

    /// True if `conversation.end` was called for `turn_id` (or a newer turn).
    pub fn is_conversation_ended(&self, turn_id: u64) -> bool {
        let state = self.inner.lock().unwrap();
        state.conversation_ended_turn_id != 0 && state.conversation_ended_turn_id >= turn_id
    }

    /// True if `conversation.end` ended `turn_id` with `preserve_resume = true` (`not_addressed`).
    pub fn conversation_ended_preserves_resume(&self, turn_id: u64) -> bool {
        let state = self.inner.lock().unwrap();
        state.conversation_ended_turn_id != 0
            && state.conversation_ended_turn_id >= turn_id
            && state.conversation_ended_preserve_resume
    }

    /// Retrieve current resumption token if present and within `resume_token_max_age_secs`.
    pub fn resume_token(&self) -> Option<String> {
        self.resume_token_at(Instant::now())
    }

    pub fn resume_token_at(&self, now: Instant) -> Option<String> {
        let mut g = self.inner.lock().unwrap();
        let token = g.resume_token.as_ref()?;
        if let Some(saved_at) = g.resume_token_saved_at
            && now.saturating_duration_since(saved_at)
                >= Duration::from_secs(self.config.resume_token_max_age_secs)
        {
            g.resume_token = None;
            g.resume_token_saved_at = None;
            g.resume_language = None;
            return None;
        }
        Some(token.clone())
    }

    /// Retrieve current resumption token only if fresh AND compatible with `language_key`.
    /// When the saved token belongs to a different language key, clears it and returns `None`
    /// so cross-wake accent/language context cannot bleed into a new session.
    pub fn resume_token_for_language(&self, language_key: Option<&str>) -> Option<String> {
        self.resume_token_for_language_at(language_key, Instant::now())
    }

    pub fn resume_token_for_language_at(
        &self,
        language_key: Option<&str>,
        now: Instant,
    ) -> Option<String> {
        let normalized_cur = language_key
            .map(|l| l.trim().to_ascii_lowercase())
            .filter(|l| !l.is_empty());
        let mut g = self.inner.lock().unwrap();
        let token = g.resume_token.as_ref()?;
        if let Some(saved_at) = g.resume_token_saved_at
            && now.saturating_duration_since(saved_at)
                >= Duration::from_secs(self.config.resume_token_max_age_secs)
        {
            g.resume_token = None;
            g.resume_token_saved_at = None;
            g.resume_language = None;
            return None;
        }
        if let Some(saved_lang) = g.resume_language.as_deref()
            && normalized_cur.as_deref() != Some(saved_lang)
        {
            g.resume_token = None;
            g.resume_token_saved_at = None;
            g.resume_language = None;
            return None;
        }
        Some(token.clone())
    }

    /// Record user or model activity.
    pub fn touch_activity(&self) {
        self.touch_activity_at(Instant::now());
    }

    pub fn touch_activity_at(&self, now: Instant) {
        let mut g = self.inner.lock().unwrap();
        g.last_activity_at = Some(now);
    }

    /// Evaluate lifecycle action at `now`.
    pub fn evaluate_at(&self, now: Instant) -> LifecycleAction {
        let g = self.inner.lock().unwrap();
        if !g.connected {
            return LifecycleAction::Healthy;
        }
        if let Some(last) = g.last_activity_at {
            if now.saturating_duration_since(last)
                >= Duration::from_secs(self.config.idle_close_after_secs)
            {
                return LifecycleAction::CloseIdle;
            }
        }
        if let Some(started) = g.connected_at {
            if now.saturating_duration_since(started)
                >= Duration::from_secs(self.config.warm_reconnect_after_secs)
            {
                return LifecycleAction::WarmReconnect;
            }
        }
        LifecycleAction::Healthy
    }

    pub fn status(&self) -> SessionStatus {
        let now = Instant::now();
        let action = self.evaluate_at(now);
        let g = self.inner.lock().unwrap();
        let session_age_ms = g
            .connected_at
            .map(|t| now.saturating_duration_since(t).as_millis() as u64)
            .unwrap_or(0);
        let idle_ms = g
            .last_activity_at
            .map(|t| now.saturating_duration_since(t).as_millis() as u64)
            .unwrap_or(0);
        let has_resume_token = g.resume_token.is_some()
            && g.resume_token_saved_at.is_none_or(|saved_at| {
                now.saturating_duration_since(saved_at)
                    < Duration::from_secs(self.config.resume_token_max_age_secs)
            });
        SessionStatus {
            active_turn_id: self.current_turn_id(),
            active_presentation_id: self.current_presentation_id(),
            connected: g.connected,
            session_age_ms,
            idle_ms,
            reconnect_count: g.reconnect_count,
            has_resume_token,
            recommended_action: action,
        }
    }
}

impl Default for SessionManager {
    fn default() -> Self {
        Self::new(SessionLifecycleConfig::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turn_and_presentation_fencing_blocks_stale_results() {
        let sm = SessionManager::default();
        let t1 = sm.begin_turn();
        let p1 = sm.begin_presentation();
        assert!(sm.is_turn_current(t1));
        assert!(sm.is_presentation_current(p1));
        assert!(sm.can_surface_async_result(t1, p1));

        // Barge-in advances turn_id; old turn is immediately stale.
        let t2 = sm.barge_in();
        assert!(t2 > t1);
        assert!(!sm.is_turn_current(t1));
        assert!(sm.is_turn_current(t2));
        assert!(!sm.can_surface_async_result(t1, p1));
    }

    #[test]
    fn warm_reconnect_and_idle_close_thresholds() {
        let sm = SessionManager::new(SessionLifecycleConfig {
            warm_reconnect_after_secs: 600,
            max_session_age_secs: 840,
            idle_close_after_secs: 120,
            resume_token_max_age_secs: 900,
        });
        let t0 = Instant::now();
        sm.mark_connected_at(t0);
        assert_eq!(sm.evaluate_at(t0 + Duration::from_secs(30)), LifecycleAction::Healthy);

        // Idle timeout fires before warm reconnect if no activity.
        assert_eq!(sm.evaluate_at(t0 + Duration::from_secs(125)), LifecycleAction::CloseIdle);

        // Active conversation approaching 10 min triggers warm reconnect.
        sm.touch_activity_at(t0 + Duration::from_secs(595));
        assert_eq!(
            sm.evaluate_at(t0 + Duration::from_secs(605)),
            LifecycleAction::WarmReconnect
        );

        sm.set_resume_token_at("tok_abc123", t0);
        assert_eq!(
            sm.resume_token_at(t0 + Duration::from_secs(60)).as_deref(),
            Some("tok_abc123")
        );
        // Expired resume tokens clear themselves automatically instead of wasting a retry handshake.
        assert_eq!(sm.resume_token_at(t0 + Duration::from_secs(901)), None);
        assert!(!sm.status().has_resume_token);
        sm.record_reconnect();
        assert_eq!(sm.status().reconnect_count, 1);
    }

    #[test]
    fn end_conversation_preserves_resume_token_only_when_requested() {
        let sm = SessionManager::default();
        let t1 = sm.begin_turn();
        sm.mark_connected();
        sm.set_resume_token("tok_keep_on_not_addressed");

        assert_eq!(sm.end_conversation(true), t1);
        assert!(sm.is_conversation_ended(t1));
        assert!(sm.conversation_ended_preserves_resume(t1));
        assert_eq!(sm.resume_token().as_deref(), Some("tok_keep_on_not_addressed"));
        assert!(!sm.status().connected);

        let t2 = sm.begin_turn();
        assert!(!sm.is_conversation_ended(t2));
        assert_eq!(sm.end_conversation(false), t2);
        assert!(sm.is_conversation_ended(t2));
        assert!(!sm.conversation_ended_preserves_resume(t2));
        assert!(sm.resume_token().is_none());
    }

    #[test]
    fn default_resume_token_expires_after_45s_and_clears_on_language_change() {
        let sm = SessionManager::default();
        assert_eq!(DEFAULT_RESUME_TOKEN_MAX_AGE_SECS, 45);
        let t0 = Instant::now();
        sm.set_resume_token_with_language_at("tok_en", Some("en"), t0);
        assert_eq!(
            sm.resume_token_for_language_at(Some("EN"), t0 + Duration::from_secs(30))
                .as_deref(),
            Some("tok_en")
        );
        // Switching active language clears stale token instead of bleeding prior accent/context.
        assert_eq!(
            sm.resume_token_for_language_at(Some("he"), t0 + Duration::from_secs(5)),
            None
        );
        assert!(sm.resume_token_at(t0 + Duration::from_secs(5)).is_none());

        // Same-language token expires cleanly once the 45 s follow-up window closes.
        sm.set_resume_token_with_language_at("tok_he", Some("he"), t0);
        assert_eq!(
            sm.resume_token_for_language_at(Some("he"), t0 + Duration::from_secs(46)),
            None
        );
    }
}
