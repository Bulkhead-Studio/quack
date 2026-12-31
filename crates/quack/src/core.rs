// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera

//! The appliance state machine. Audio, wake-word detection and the screen send events to
//! one core thread. The core drives local audio, timers, and live voice sessions.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender as ChanSender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use audio::{AudioEvent, CaptureFrame, Player, SourceId};
use quack_agent::tools::{SpeakerVolumeAction, SpeakerVolumeReply, SpeakerVolumeState};
use quack_agent::trace::VoiceCue;

use crate::alarms::{Alarm, Alarms};
use crate::cues::Cues;
use crate::duplex::{DuplexTurnController, DuplexVadAction};
use crate::listening_gate::{
    LOCAL_VAD_COMMIT_UNVOICED_FRAMES, LOCAL_VAD_EOS_UNVOICED_FRAMES, ListeningAudioGate,
    ListeningGateOutput,
};
#[cfg(test)]
use crate::listening_gate::{
    COMFORT_NOISE_PEAK, EDGE_FADE_IN_SAMPLES,
    ListeningGateState, POST_SPEECH_CONFIRM_MS, POST_SPEECH_FAST_GATE_NOISE_FRAMES,
    POST_SPEECH_HOLD_FRAMES, POST_SPEECH_LOOKBACK_FRAMES, PRE_SPEECH_PREROLL_FRAMES,
    PRE_SPEECH_WARMUP_FRAMES, UNCONFIRMED_TRAILING_HOLD_FRAMES, WAKE_PREROLL_LEAD_IN_FRAMES,
    WAKE_PREROLL_SILENCE_VALLEY_FRAMES,
};
use crate::room_vad::{FOLLOWUP_RING_FRAMES, followup_frames, phrase_frames};
use crate::settings::{Settings, WakeSensitivity};
use crate::timers::{TimerView, Timers, now_unix};
use crate::volume::{Volume, VolumeRequest};

#[path = "core_voice_guards.rs"]
mod voice_guards;
use voice_guards::{
    CoreAlarmBackend, LocalEosIdleGrace, SilentAckBargeInGuard, alarm_to_summary,
    barge_in_preroll_start_index, build_wake_detected_event, voice_start_error_notice,
};

/// Unified MixBus voice/ringing attenuation applied to every `AudioRail::Media` stream
/// (~`-22 dB`: 0.08 linear) so YouTube Music, Spotify, AirPlay, YouTube video, Ambient, and WPE
/// audio all hush consistently beneath voice conversations, proactive TTS, and ringing timers.
pub(crate) const VOICE_MEDIA_DUCK_GAIN: f32 = 0.08;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VoiceTrigger {
    Wake,
    Talk,
    #[cfg(feature = "qa")]
    ScriptedQa,
}

enum DetectedWake<'a> {
    Legacy(&'a wakeword::Detection),
    Model(&'a wakeword::WakeDetection),
}

impl VoiceTrigger {
    fn name(self) -> &'static str {
        match self {
            Self::Wake => "wake",
            Self::Talk => "talk",
            #[cfg(feature = "qa")]
            Self::ScriptedQa => "scripted-qa",
        }
    }
}

/// What the screen sends.
#[derive(Debug, Clone, PartialEq)]
pub enum UiEvent {
    TouchActivity,
    /// A control of the screen was pressed: the soft tap sound.
    Tap,
    /// A second of the camera's countdown: the tick (also with do not disturb: it was asked).
    CountdownTick,
    /// A reminder or message card appeared (by day): its soft sound.
    Reminder,
    /// Back home from Home Assistant's view, by the user: its own sound.
    Home,
    /// Something the user waited for worked (linked to Home Assistant): the "ok" sound.
    Success,
    /// Home provider credentials changed on-device (e.g. QR OAuth link completed); reload stack.
    HomeAuthChanged,
    Talk,
    Stop,
    /// "Falso allarme": Stop, and the wake word's audio kept as a mistake (to train it).
    FalseWake,
    MessageOk(usize),
    Language(String),
    HomeAssistant,
    Screenshot,
    /// Settings → how readily the character answers to his wake word: saved, and applied by the
    /// wake word thread before its next frame.
    WakeSensitivity(WakeSensitivity),
    /// Timer e sveglie: a new timer of this many seconds (a local one).
    /// Seconds and what it is for, when said.
    TimerStart(u64, Option<String>),
    /// Pause a running timer or resume a paused one.
    TimerPause(String),
    /// Cancel a timer (after the 5 s the screen gives to change one's mind).
    TimerCancel(String),
    /// A ringing timer or alarm: stop it and ring again in a minute.
    Snooze,
    /// A new alarm: hour, minute, days (bit 0 = Monday; 0 = once).
    AlarmSave(u8, u8, u8),
    AlarmToggle(u32, bool),
    /// Delete an alarm (after the 5 s chip).
    AlarmDelete(u32),
    /// A tile of the control center: "airplay" or "mic" (the others are the screen's own).
    ControlTile(String),
    /// Transport for the source displayed in Now Playing when the user tapped.
    MusicTransport {
        target: String,
        action: quack_agent::music::MusicTransportAction,
    },
    /// Stop active AirPlay audio only if its session sequence still matches `expected_seq`.
    AirPlayStopIfSeq(u64),
    /// Transport for AirPlay audio only if its session sequence still matches `expected_seq`.
    AirPlayTransportIfSeq {
        expected_seq: u64,
        action: quack_agent::music::MusicTransportAction,
    },
    /// "Interrompi" on the mirroring page.
    MirrorStop,
    /// Stop active AirPlay mirroring only if its session sequence still matches `expected_seq`.
    MirrorStopIfSeq(u64),
    MirrorAction(u64, crate::airplay::VideoAction),
    /// The control center's do-not-disturb expiration, or None to clear it.
    DoNotDisturb(Option<u64>),
    /// Adjust persisted floor-protected alarm volume (`30..=100`).
    ControlAlarmVolume(u8),
}

#[derive(Debug, Clone)]
pub enum AlarmToolOp {
    List,
    Set {
        hour: u8,
        minute: u8,
        days: u8,
        label: Option<String>,
        sunrise_mins: u8,
        tone: Option<String>,
    },
    Toggle {
        target: quack_agent::AlarmTarget,
        enabled: Option<bool>,
    },
    Cancel {
        target: quack_agent::AlarmTarget,
    },
}

#[derive(Debug, Clone)]
pub enum AlarmToolResp {
    List(Vec<quack_agent::AlarmSummary>),
    One(quack_agent::AlarmSummary),
}

pub enum CoreEvent {
    WakeWord(wakeword::Detection),
    /// Multi-engine wake detection (`WhisperWake` / `ZIPA` / `microWakeWord` + optional language hint).
    QuackWakeDetected(wakeword::WakeDetection),
    /// The offline stop word ("stop" or user drop-in), while the character thinks, speaks, rings, or media plays.
    StopWord(wakeword::Detection),
    /// Context-gated offline quick phrase ("Snooze") strictly while a timer or alarm rings.
    SnoozeWord(wakeword::Detection),
    /// Context-armed `.qcmd` offline reflex (`Stop` / `Snooze` / `VolUp` / `VolDown` across
    /// EN/HE/RU), bound to the exact `context_epoch` active when the audio window was scored.
    ReflexCommand {
        detection: wakeword::ReflexCommandDetection,
        context_epoch: u64,
    },
    /// On-demand `.qturn` pause-vs-complete verdict from `WhisperWake` during `Phase::Listening`.
    TurnProbeVerdict {
        seq: u64,
        verdict: wakeword::TurnProbeVerdict,
    },
    /// Sustained post-AEC3 human speech detected locally while a Sound Pack plays (`MicMode::Wake`);
    /// stops the Sound Pack immediately and transitions into `Listening` (`MicMode::Stream`).
    LocalBargeIn {
        peak_prob: f32,
        sustained_ms: u32,
    },
    /// Captured audio while streaming to the live voice session.
    MicFrame { frame: CaptureFrame, wake_preroll: bool },
    Audio(AudioEvent),
    Ui(UiEvent),
    /// A volume key, AirPlay, or the screen's percentage slider.
    Volume(VolumeRequest),
    /// Reconcile the latest saved percentage after a settings edit or undo.
    QuackVolume,
    SpeakerVolume(SpeakerVolumeAction, SpeakerVolumeReply),
    AlarmTool(
        AlarmToolOp,
        std::sync::mpsc::Sender<Result<AlarmToolResp, String>>,
    ),
    QuackBrightness(u8),
    QuackFocus(quack_agent::state::FocusMode),
    QuackWakeWord {
        manifest_path: Option<PathBuf>,
        detector_cfg: wakeword::DetectorConfig,
        phrase: String,
    },
    QuackWakeSlots {
        slots: Vec<wakeword::WakeSlotSpec>,
        sensitivity: wakeword::WakeSensitivityLevel,
        summary_phrase: String,
        apply_engine: bool,
    },
    /// Engage or release the 0 dB QA gate (MixBus digital zero plus hardware shadow mute).
    QaSilence {
        mute: bool,
        tap_frames: usize,
        seq: u64,
    },
    /// Start a silent QA transport on the core thread that owns conversation state.
    #[cfg(feature = "qa")]
    QaVoiceStart {
        session: Arc<crate::quack_qa::ScriptedVoice>,
        clear_tap: bool,
        reply: tokio::sync::oneshot::Sender<Result<(), String>>,
    },
    /// QA loopback AirPlay mirror injection.
    #[cfg(feature = "qa")]
    QaMirror(Option<(String, PathBuf)>),
    /// AirPlay: what plays (crates/quack/src/airplay.rs).
    Music(crate::airplay::MusicEvent),
    /// The microphone's switch on the device (the keys thread): on or muted; `initial` = how
    /// it is at start (no card on screen). On the ThinkSmart View it cuts the microphones in
    /// hardware: muted, they give only zeros.
    MicSwitch {
        on: bool,
        initial: bool,
    },
    /// Project Quack direct-voice turn: live user input transcription arrived while listening;
    /// extends the follow-up idle deadline so mid-sentence follow-ups are never cut off.
    QuackVoiceUserActivity,
    /// Project Quack direct-voice turn: the user finished speaking and the model is working
    /// (end of speech, first tool call). Listening -> Thinking; the microphone keeps streaming
    /// to the realtime session (server VAD and barge-in still need it).
    QuackVoiceThinking,
    /// Project Quack direct-voice turn: server VAD reported the user resumed speaking after a
    /// provisional end-of-speech pause (before any tool, caption, or audio claimed the turn).
    /// Reverts `Thinking -> Listening` while preserving the original utterance window.
    QuackVoiceSpeechResumed,
    /// Project Quack direct-voice turn began receiving model speech audio.
    QuackVoiceSpeaking,
    /// Project Quack multi-turn voice: pause microphone uplink while non-voice audio (e.g. a
    /// Sound Pack) plays so it does not echo into the realtime session.
    QuackVoicePauseMic,
    /// Project Quack multi-turn voice: resume listening cleanly after a turn or Sound Pack
    /// completes, starting the follow-up idle timeout (~10 s).
    QuackVoiceResumeListening,
    /// Project Quack multi-turn voice: the model ruled an utterance out as side talk. Listen on
    /// for the rest of the follow-up window it arrived in. `at` is when that happened, or `None`
    /// when the previous reply was still playing and its window has yet to open.
    QuackVoiceSideTalkIgnored {
        session_turn_id: u64,
        turn_id: u64,
        dismissals: u32,
        at: Option<Instant>,
    },
    /// The provider interrupted playback. Retire any Sound Pack before listening again.
    QuackVoiceInterrupted,
    /// Monotonic barge-in VAD telemetry window epoch (`0` closes the window; `>= 1` binds
    /// `Core::on_mic` frames to that exact speaking/thinking turn across async queues).
    QuackVoiceBargeInEpoch(u64),
    /// Project Quack Sound Pack playback started on `SourceId`; when `AudioEvent::Finished`
    /// fires for this source during an active voice session, Core resumes follow-up listening.
    QuackSoundStarted(SourceId),
    /// A background `sounds.create` Pack finished installing and is ready to announce at a
    /// safe audio boundary.
    QuackPackReady {
        subject: String,
        title: String,
    },
    /// Project Quack direct-voice turn finished cleanly or with an error.
    QuackVoiceDone { turn_id: u64, ok: bool },
    /// Chime-only confirmation for same-room Home / local device setting actions (`#46`):
    /// plays `cues.success` immediately and pauses mic uplink until the turn closes.
    QuackVoiceChimeAck,
    /// Updates external media (Music / YouTube / AirPlay Mirror) playing status for AEC3-gated
    /// offline `"Stop"`.
    QuackMediaPlaying(bool),
    /// Updates whether the Wake Word Enrollment flow actively owns `MicMode::Enroll`.
    QuackEnrollActive(bool),
    /// Presence radar / approach wake resetting idle countdowns and leaving standby clock.
    PresenceWake,
    /// SIGTERM/SIGINT, `--exit-after`, the window closed.
    Quit,
}

/// The phases of the state machine; also what the screen shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Phase {
    #[default]
    Home,
    Listening,
    Thinking,
    Speaking,
    Error,
    /// Offline pose used by the screen and the renderer demo.
    Offline,
    /// A timer rings: home with the timer_finished pose and an OK card.
    Ringing,
}

impl Phase {
    pub fn name(self) -> &'static str {
        match self {
            Phase::Home => "home",
            Phase::Listening => "listening",
            Phase::Thinking => "thinking",
            Phase::Speaking => "speaking",
            Phase::Error => "error",
            Phase::Offline => "offline",
            Phase::Ringing => "ringing",
        }
    }

    pub fn parse(s: &str) -> Option<Phase> {
        [
            Phase::Home,
            Phase::Listening,
            Phase::Thinking,
            Phase::Speaking,
            Phase::Error,
            Phase::Offline,
            Phase::Ringing,
        ]
        .into_iter()
        .find(|p| p.name() == s)
    }

    pub fn in_conversation(self) -> bool {
        matches!(self, Phase::Listening | Phase::Thinking | Phase::Speaking)
    }
}

/// Transcript updates scoped to a live voice session.
#[derive(Debug, Clone, PartialEq)]
pub enum DialogueUpdate {
    Start,
    Heard(String),
    Answer(String),
    /// The provider finished the exchange. Playback may still be draining.
    Complete {
        heard: String,
        answer: String,
        playback_pending: bool,
        save_shared_history: bool,
        exchange_id: Option<u64>,
    },
    PlaybackSettled,
    Clear,
    ForgetThread,
}

/// What the core tells the screen (plain data: Slint objects stay on the UI thread).
#[derive(Debug, Clone, PartialEq)]
pub enum UiCommand {
    View(Phase),
    /// Show or hide the touch "False wake" feedback key (strictly for unconfirmed WhisperWake
    /// turns in `Listening`/`Thinking` before a first confirmed turn or follow-up).
    FalseWakeShown(bool),
    Dialogue {
        session_id: u64,
        update: DialogueUpdate,
    },
    /// The timers, soonest first.
    Timers(Vec<TimerView>),
    /// The alarms, by time of day.
    Alarms(Vec<Alarm>),
    /// (name, kind): what rings ("timer" or "alarm"), the first one on screen.
    Messages(Vec<(String, String)>),
    /// 72 bars, 0..1.
    Wave(Vec<f32>),
    Screenshot(PathBuf),
    /// Published speaker state, with a temporary overlay for direct adjustments.
    Volume {
        percent: u8,
        muted: bool,
        reveal: bool,
    },
    AlarmVolume(u8),
    /// Display backlight percentage, with optional top BrightnessHud reveal for explicit edits.
    Brightness {
        percent: u8,
        reveal: bool,
    },
    QuackFocus(quack_agent::state::FocusMode),
    QuackRestartRequested,
    QuackWakePhrase(String),
    PackReady(String),
    /// Do-not-disturb expiration, or None when it is off.
    DoNotDisturb(Option<u64>),
    /// Whether local voice stop-word detection ("Stop" without wake word) is active.
    StopWordEnabled(bool),
    /// What AirPlay plays (None: nothing); `playing` false while paused or muted here.
    Music(Option<crate::airplay::NowPlaying>),
    /// The music page's spectrum: band levels and peaks, 0..1.
    MusicSpectrum(Vec<f32>, Vec<f32>),
    /// AirPlay screen mirroring: the sender's name, frames socket, and monotonic mirror seq (None = over).
    MirrorVideo(Option<(String, std::path::PathBuf, u64)>),
    /// The mirrored picture's aspect ratio (the frames' padding is cropped).
    MirrorAspect(f32),
    MirrorTransport(Option<crate::airplay::VideoTransport>),
    /// What the control center's tiles of the core show: AirPlay (None = off or not installed,
    /// Some(None) = on and waiting, Some(Some(sender)) = playing) and the microphone.
    Control {
        airplay: Option<Option<String>>,
        mic_on: bool,
        /// The device's switch is on mute (the tile cannot turn the microphone back on).
        mic_switch_off: bool,
    },
    /// The microphone's switch was moved (or Talk pressed with it on mute): its card, on or off.
    MicSwitch(bool),
    /// Sync full-screen clock standby mode when entering/waking from secondary home inactivity.
    ClockStandby(bool),
    /// A phone or a tablet mirrors its screen here (AirPlay): who and the frame's size; the
    /// page opens when a session starts, a new size (the sender rotated) only re-lays it out.
    /// None: the session is over, the page closes back to where it was. The frames themselves
    /// do not come this way (the transport sets the image on the UI thread).
    Mirror(Option<MirrorInfo>),
}

/// A screen-mirroring session (UiCommand::Mirror).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MirrorInfo {
    /// The sender's name ("iPhone di Andrea").
    pub source: String,
    /// The video frame's size in pixels (at most 1280x800, the sender's aspect ratio).
    pub width: u32,
    pub height: u32,
}

/// Where the microphone frames go (the wake word thread reads it for every frame).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum MicMode {
    /// Into the wake word detector.
    Wake = 0,
    /// To the core, which streams them to the live voice session.
    Stream = 1,
    Off = 2,
    /// Into the on-device wake-word enrollment worker.
    Enroll = 3,
}

#[derive(Default)]
pub struct MicControl {
    mode: AtomicU8,
    reset: AtomicBool,
    /// The stop word detector runs too (the character thinks, speaks, rings or announces).
    stop: AtomicBool,
    /// The offline `"Snooze"` quick-phrase detector runs strictly in `Phase::Ringing`.
    snooze: AtomicBool,
    /// Packed `.qcmd` context mask (bits 0..3 = `ReflexCommandMask`, bit 7 = media SNR gated).
    reflex_mask_flags: AtomicU8,
    /// Monotonic context epoch bumped on every `.qcmd` arming target transition.
    reflex_context_epoch: AtomicU64,
    /// Monotonic nonzero request sequence for one on-demand `.qturn` pause evaluation (`0` = none).
    turn_probe_req_seq: AtomicU64,
    /// Cancels any retained pending `.qturn` pause request when speech resumes.
    turn_probe_cancel: AtomicBool,
    /// Post-AEC3 local neural-VAD barge-in arming epoch in `MicMode::Wake` during active Sound Packs
    /// (`0` = disarmed; monotonic nonzero value bumped on every `QuackSoundStarted` so back-to-back
    /// clips always get a fresh 650 ms grace period and fresh ambient noise floor seed).
    local_barge_in_epoch: AtomicU64,
    next_local_barge_in_epoch: AtomicU64,
    /// True while AirPlay / Music / YouTube playback is active (used by wake-thread MWW bypass).
    external_media_playing: AtomicBool,
    /// A wake word sensitivity to apply before the next frame (0: none; 1 + the stepper's -1..=1).
    sensitivity: AtomicU8,
    /// Pending Quack pluggable wake-word sensitivity level (0: none, 1: less, 2: normal, 3: more).
    sensitivity_level: AtomicU8,
    /// Pending live microWakeWord model hot-swap (manifest path + detector config).
    wake_model: std::sync::Mutex<Option<(PathBuf, wakeword::DetectorConfig)>>,
    /// Pending live multi-slot wake-word swap (1..=4 active wake-word slots).
    wake_slots:
        std::sync::Mutex<Option<(Vec<wakeword::WakeSlotSpec>, wakeword::WakeSensitivityLevel)>>,
    /// Optional `"Snooze"` quick-phrase manager handed off to the wake thread.
    snooze_manager: std::sync::Mutex<Option<wakeword::WakeManager>>,
    /// Latest ambient noise floor (dBFS bits; 0 = unset) measured by the wake-thread neural VAD
    /// on pre-AGC2 `wake_samples` (used for wake arbitration & pre-AGC barge-in guards).
    ambient_noise_floor_bits: AtomicU32,
    /// Latest post-AGC2 ambient noise floor (dBFS bits; 0 = unset) measured on quiet `frame.samples`
    /// so post-AGC2 `RoomVad` and `ListeningAudioGate::trim_wake_preroll` operate in the same domain.
    post_agc_ambient_noise_floor_bits: AtomicU32,
    /// Measured pre-AGC peak utterance loudness (dBFS bits; 0 = unset) for the most recent wake.
    last_wake_utterance_rms_bits: AtomicU32,
    /// Pending post-turn wake feedback (confirmed turns / `not_addressed` false wakes) for
    /// safety-gated online household adaptation in `WhisperWake`.
    wake_feedback: std::sync::Mutex<Vec<wakeword::WakeFeedback>>,
}

impl std::fmt::Debug for MicControl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MicControl")
            .field("mode", &self.mode())
            .field("stop", &self.stop_listening())
            .field("snooze", &self.snooze_listening())
            .field(
                "local_barge_in_epoch",
                &self.local_barge_in_epoch.load(Ordering::Acquire),
            )
            .finish_non_exhaustive()
    }
}

impl MicControl {
    pub fn mode(&self) -> MicMode {
        match self.mode.load(Ordering::Acquire) {
            1 => MicMode::Stream,
            2 => MicMode::Off,
            3 => MicMode::Enroll,
            _ => MicMode::Wake,
        }
    }

    pub fn set(&self, m: MicMode) {
        self.mode.store(m as u8, Ordering::Release);
    }

    /// Asks the wake word thread to reset its detector before the next frame.
    pub fn request_reset(&self) {
        self.reset.store(true, Ordering::Release);
    }

    pub fn take_reset(&self) -> bool {
        self.reset.swap(false, Ordering::AcqRel)
    }

    pub fn set_stop_listening(&self, on: bool) {
        self.stop.store(on, Ordering::Release);
    }

    pub fn stop_listening(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    pub fn set_snooze_listening(&self, on: bool) {
        self.snooze.store(on, Ordering::Release);
    }

    pub fn snooze_listening(&self) -> bool {
        self.snooze.load(Ordering::Acquire)
    }

    pub fn set_reflex_context(
        &self,
        mask: wakeword::ReflexCommandMask,
        media_snr_gated: bool,
        epoch: u64,
    ) {
        let packed = (mask.bits() & 0x0F) | if media_snr_gated { 0x80 } else { 0 };
        self.reflex_context_epoch.store(epoch, Ordering::Release);
        self.reflex_mask_flags.store(packed, Ordering::Release);
    }

    pub fn reflex_context(&self) -> (wakeword::ReflexCommandMask, bool, u64) {
        let packed = self.reflex_mask_flags.load(Ordering::Acquire);
        let epoch = self.reflex_context_epoch.load(Ordering::Acquire);
        let mask = wakeword::ReflexCommandMask::from_bits(packed & 0x0F);
        (mask, (packed & 0x80) != 0, epoch)
    }

    pub fn volume_reflex_listening(&self) -> bool {
        self.reflex_context()
            .0
            .contains(wakeword::ReflexCommandMask::VOLUME)
    }

    /// Requests one on-demand `.qturn` evaluation over the trailing `1.20 s` pre-AGC2 ring.
    pub fn request_turn_probe(&self, seq: u64) {
        if seq != 0 {
            self.turn_probe_cancel.store(false, Ordering::Release);
            self.turn_probe_req_seq.store(seq, Ordering::Release);
        }
    }

    pub fn take_turn_probe_request(&self) -> Option<u64> {
        let seq = self.turn_probe_req_seq.swap(0, Ordering::AcqRel);
        (seq != 0).then_some(seq)
    }

    pub fn cancel_turn_probe(&self) {
        self.turn_probe_req_seq.store(0, Ordering::Release);
        self.turn_probe_cancel.store(true, Ordering::Release);
    }

    pub fn take_turn_probe_cancel(&self) -> bool {
        self.turn_probe_cancel.swap(false, Ordering::AcqRel)
    }

    pub fn set_snooze_manager(&self, mgr: wakeword::WakeManager) {
        if let Ok(mut guard) = self.snooze_manager.lock() {
            *guard = Some(mgr);
        }
    }

    pub fn take_snooze_manager(&self) -> Option<wakeword::WakeManager> {
        self.snooze_manager.lock().ok().and_then(|mut g| g.take())
    }

    fn allocate_barge_in_epoch(&self) -> u64 {
        loop {
            let next = self
                .next_local_barge_in_epoch
                .fetch_add(1, Ordering::AcqRel)
                .wrapping_add(1);
            if next != 0 {
                return next;
            }
        }
    }

    /// Arms or disarms local post-AEC3 neural-VAD barge-in during `MediaPlaying` (`MicMode::Wake`).
    /// Calling `set_local_barge_in(true)` while already armed keeps the active epoch unchanged.
    pub fn set_local_barge_in(&self, on: bool) {
        if !on {
            self.local_barge_in_epoch.store(0, Ordering::Release);
            return;
        }
        if self.local_barge_in_epoch.load(Ordering::Acquire) == 0 {
            let epoch = self.allocate_barge_in_epoch();
            let _ = self.local_barge_in_epoch.compare_exchange(
                0,
                epoch,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
    }

    /// Bumps the active media barge-in epoch so a new Sound Pack clip always starts a fresh
    /// 650 ms AEC3 settle grace and re-seeds the live ambient noise floor.
    pub fn rearm_local_barge_in(&self) {
        let epoch = self.allocate_barge_in_epoch();
        self.local_barge_in_epoch.store(epoch, Ordering::Release);
    }

    pub fn local_barge_in_enabled(&self) -> bool {
        self.local_barge_in_epoch.load(Ordering::Acquire) != 0
    }

    pub fn local_barge_in_epoch(&self) -> u64 {
        self.local_barge_in_epoch.load(Ordering::Acquire)
    }

    /// Updates whether external media (AirPlay / Music / YouTube) is actively playing.
    pub fn set_external_media_playing(&self, playing: bool) {
        self.external_media_playing.store(playing, Ordering::Release);
    }

    pub fn external_media_playing(&self) -> bool {
        self.external_media_playing.load(Ordering::Acquire)
    }

    /// Asks the wake word thread to apply this sensitivity before the next frame.
    pub fn set_wake_sensitivity(&self, s: WakeSensitivity) {
        self.sensitivity
            .store((s.step() + 2) as u8, Ordering::Release);
    }

    pub fn take_wake_sensitivity(&self) -> Option<WakeSensitivity> {
        match self.sensitivity.swap(0, Ordering::AcqRel) {
            0 => None,
            v => Some(WakeSensitivity::from_step(v as i32 - 2)),
        }
    }

    /// Asks the multi-slot wake manager to apply this sensitivity before the next frame.
    pub fn set_wake_sensitivity_level(&self, level: wakeword::WakeSensitivityLevel) {
        let v = match level {
            wakeword::WakeSensitivityLevel::Less => 1,
            wakeword::WakeSensitivityLevel::Normal => 2,
            wakeword::WakeSensitivityLevel::More => 3,
        };
        self.sensitivity_level.store(v, Ordering::Release);
    }

    pub fn take_wake_sensitivity_level(&self) -> Option<wakeword::WakeSensitivityLevel> {
        match self.sensitivity_level.swap(0, Ordering::AcqRel) {
            1 => Some(wakeword::WakeSensitivityLevel::Less),
            2 => Some(wakeword::WakeSensitivityLevel::Normal),
            3 => Some(wakeword::WakeSensitivityLevel::More),
            _ => None,
        }
    }

    /// Asks the wake word thread to load and swap to a new microWakeWord manifest live.
    pub fn set_wake_model(&self, manifest_path: PathBuf, detector_cfg: wakeword::DetectorConfig) {
        if let Ok(mut guard) = self.wake_model.lock() {
            *guard = Some((manifest_path, detector_cfg));
        }
    }

    pub fn take_wake_model(&self) -> Option<(PathBuf, wakeword::DetectorConfig)> {
        self.wake_model.lock().ok().and_then(|mut g| g.take())
    }

    /// Asks the multi-slot wake thread to atomically swap active slots (1..=4) live.
    pub fn set_wake_slots(
        &self,
        slots: Vec<wakeword::WakeSlotSpec>,
        sensitivity: wakeword::WakeSensitivityLevel,
    ) {
        if let Ok(mut guard) = self.wake_slots.lock() {
            *guard = Some((slots, sensitivity));
        }
    }

    pub fn take_wake_slots(
        &self,
    ) -> Option<(Vec<wakeword::WakeSlotSpec>, wakeword::WakeSensitivityLevel)> {
        self.wake_slots.lock().ok().and_then(|mut g| g.take())
    }

    pub fn set_ambient_noise_floor_dbfs(&self, floor_dbfs: f32) {
        if floor_dbfs.is_finite() {
            self.ambient_noise_floor_bits
                .store(floor_dbfs.to_bits(), Ordering::Release);
        }
    }

    pub fn ambient_noise_floor_dbfs(&self) -> Option<f32> {
        let bits = self.ambient_noise_floor_bits.load(Ordering::Acquire);
        (bits != 0).then(|| f32::from_bits(bits))
    }

    pub fn set_post_agc_ambient_noise_floor_dbfs(&self, floor_dbfs: f32) {
        if floor_dbfs.is_finite() {
            self.post_agc_ambient_noise_floor_bits
                .store(floor_dbfs.to_bits(), Ordering::Release);
        }
    }

    pub fn post_agc_ambient_noise_floor_dbfs(&self) -> Option<f32> {
        let bits = self.post_agc_ambient_noise_floor_bits.load(Ordering::Acquire);
        (bits != 0).then(|| f32::from_bits(bits))
    }

    pub fn set_last_wake_utterance_rms_dbfs(&self, rms_dbfs: f32) {
        if rms_dbfs.is_finite() {
            self.last_wake_utterance_rms_bits
                .store(rms_dbfs.to_bits(), Ordering::Release);
        }
    }

    pub fn take_last_wake_utterance_rms_dbfs(&self) -> Option<f32> {
        let bits = self.last_wake_utterance_rms_bits.swap(0, Ordering::AcqRel);
        (bits != 0).then(|| f32::from_bits(bits))
    }

    /// Queues post-turn wake confirmation or false-wake feedback for the wake thread (bounded).
    pub fn push_wake_feedback(&self, feedback: wakeword::WakeFeedback) {
        if let Ok(mut guard) = self.wake_feedback.lock() {
            if guard.len() >= 8 {
                guard.remove(0);
            }
            guard.push(feedback);
        }
    }

    pub fn take_wake_feedback(&self) -> Vec<wakeword::WakeFeedback> {
        self.wake_feedback
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone)]
pub struct CoreConfig {
    pub bell_repeats: u32,
    pub bell_gap: Duration,
    pub error_show: Duration,
    pub fps: u32,
    pub stats_every: Duration,
    pub screenshot_dir: PathBuf,
    /// The character's `sounds/` (missing files: plain tones).
    pub sounds_dir: Option<PathBuf>,
    /// True when playback-gated WebRTC AEC3 (`[audio] aec = true`) is active on capture, enabling
    /// full-duplex voice barge-in during `Phase::Speaking` without speaker echo feedback.
    pub aec_enabled: bool,
    /// True when local stop-word models (e.g. "Stop") are loaded on the wake thread.
    pub stop_word_enabled: bool,
    /// True when an optional offline "Snooze" quick-phrase model is loaded for `Phase::Ringing`.
    pub snooze_word_enabled: bool,
    /// Allow the soft audible wake chime on hands-free `VoiceTrigger::Wake` (`true` by default;
    /// combines with the live runtime `wake_chime` setting, and explicit `VoiceTrigger::Talk` tap
    /// still chimes outside DND/Sleep).
    pub wake_chime: bool,
    /// Relative Voice rail ceiling during Night/Sleep focus (`5..=100`).
    pub night_voice_cap_pct: u8,
}

impl Default for CoreConfig {
    fn default() -> Self {
        CoreConfig {
            bell_repeats: 6,
            bell_gap: Duration::from_secs(1),
            error_show: Duration::from_secs(3),
            fps: 15,
            stats_every: Duration::from_secs(60),
            screenshot_dir: PathBuf::from("."),
            sounds_dir: None,
            aec_enabled: false,
            stop_word_enabled: false,
            snooze_word_enabled: false,
            wake_chime: true,
            night_voice_cap_pct: 35,
        }
    }
}

/// What happened, for tests and the exit status.
#[derive(Debug, Default, Clone)]
pub struct Summary {
    pub exit_code: i32,
    /// Timer ids rung by us, in order.
    pub rung: Vec<String>,
    pub phases: Vec<Phase>,
    /// The cues played, by name ("success", "wake"…), in order.
    pub cues: Vec<&'static str>,
}

/// Everything the core drives.
pub struct Deps {
    pub player: Player,
    pub ui: ChanSender<UiCommand>,
    pub mic: Arc<MicControl>,
    pub audio: Option<Arc<Mutex<Option<audio::Audio>>>>,
    pub timers: Timers,
    pub alarms: Alarms,
    pub settings: Option<Settings>,
    /// The speaker volume (None: the keys only show nothing; tests).
    pub volume: Option<Volume>,
    /// Updated by the wake word thread (for the stats line).
    pub wake_stats: Arc<Mutex<Option<wakeword::Stats>>>,
    /// Checked on every wake-up (the signal handler sets it).
    pub stop_flag: Option<&'static AtomicBool>,
    /// AirPlay (None: off).
    pub music: Option<crate::airplay::Music>,
}

const BARS: usize = 72;
/// Digital zero-PCM prefix (`4 × 20 ms = 80 ms`) sent immediately before replayed Speaking
/// barge-in pre-roll so Gemini Live's `START_OF_ACTIVITY_INTERRUPTS` sees a clean
/// silence-to-speech onset edge and emits `VoiceEvent::Interrupted` reliably.
/// Digital silence frames (8 x 20 ms = 160 ms) prepended on local `Speaking` barge-in before
/// replaying `speaking_barge_in_preroll`, giving Gemini Live's server-side VAD a clean
/// silence-to-speech onset edge after an active `Speaking` uplink hold.
pub(crate) const SPEAKING_BARGE_IN_SILENCE_PREFIX_FRAMES: usize = 8;

/// Primary inactivity period before returning a non-home page with NO active media playing
/// (e.g. paused YouTube, YouTube browse, Sounds, Weather, Settings) back to `home`.
pub const DEFAULT_IDLE_RETURN_TO_HOME_SECS: u64 = 45;
/// Inactivity period before returning the live Cameras wall back to `home` (and stopping its
/// RTSP streams) so monitoring stays up uninterrupted without streaming indefinitely overnight.
pub const DEFAULT_CAMERAS_IDLE_RETURN_TO_HOME_SECS: u64 = 90 * 60;
/// Secondary inactivity period on `home` (with NO active media playing) before transitioning
/// `home` -> `full_screen_clock` (waking back on presence, touch, or voice).
pub const DEFAULT_HOME_TO_FULL_SCREEN_CLOCK_SECS: u64 = 90;
/// Maximum confirmed listening PCM frames (`120 × 20 ms = 2.4 s`) retained for bounded,
/// zero-drop wedged resumed-session recovery replay (strictly fits within half of
/// `LIVE_VOICE_PCM_CHANNEL_CAPACITY`).
const WEDGED_RETRY_AUDIO_MAX_FRAMES: usize = 120;
/// Window after a wake trigger during which an immediate user `Stop` before any turn completes
/// counts as a false-wake rejection for `WhisperWake` adaptation.
const IMMEDIATE_STOP_REJECT_WINDOW: Duration = Duration::from_secs(4);

/// Actively playing media view that should regain focus when a transient overlay or voice
/// interaction subsides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveMediaView {
    YouTube,
    Music,
    AirPlay,
    SoundPack,
}

impl ActiveMediaView {
    pub fn app_id(self) -> &'static str {
        match self {
            Self::YouTube => "youtube",
            Self::Music => "music",
            Self::AirPlay => "airplay",
            Self::SoundPack => "sounds",
        }
    }

    pub fn matches_app(self, app: &str) -> bool {
        let norm = app.trim().to_ascii_lowercase();
        match self {
            Self::YouTube => norm == "youtube",
            Self::Music | Self::AirPlay => matches!(norm.as_str(), "music" | "airplay"),
            Self::SoundPack => matches!(norm.as_str(), "sounds" | "sounds-library"),
        }
    }
}

/// Unified idle screen state emitted by [`IdleReturnStateMachine`] and exposed via [`CoreState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IdleScreenState {
    ActiveApp,
    #[default]
    Home,
    FullScreenClock,
    MediaView(ActiveMediaView),
}

/// Wake trigger that exits `full_screen_clock` back to `home` and resets idle countdowns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleWakeSource {
    Touch,
    Presence,
    Voice,
}

/// Timing policy for [`IdleReturnStateMachine`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IdlePolicy {
    pub return_to_home: Duration,
    pub cameras_return_to_home: Duration,
    pub home_to_full_screen_clock: Duration,
}

impl Default for IdlePolicy {
    fn default() -> Self {
        Self {
            return_to_home: Duration::from_secs(DEFAULT_IDLE_RETURN_TO_HOME_SECS),
            cameras_return_to_home: Duration::from_secs(DEFAULT_CAMERAS_IDLE_RETURN_TO_HOME_SECS),
            home_to_full_screen_clock: Duration::from_secs(DEFAULT_HOME_TO_FULL_SCREEN_CLOCK_SECS),
        }
    }
}

/// Explicit state transition emitted by [`IdleReturnStateMachine`] for Core + Lane D UI hooks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleTransition {
    None,
    ReturnToHome,
    EnterFullScreenClock,
    WakeFromFullScreenClock,
    ReturnToMedia(ActiveMediaView),
}

/// Pure observation snapshot fed into [`IdleReturnStateMachine::evaluate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdleObservation {
    pub active_app: String,
    pub voice_active: bool,
    pub overlay_active: bool,
    pub active_media: Option<ActiveMediaView>,
    pub photo_screensaver_active: bool,
}

/// Read-only snapshot of Core's voice phase, idle screen state, and active media target
/// for Lane D UI integration and deterministic tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoreState {
    pub phase: Phase,
    pub voice_session_live: bool,
    pub idle_screen: IdleScreenState,
    pub full_screen_clock: bool,
    pub active_media: Option<ActiveMediaView>,
}

pub(crate) fn is_home_app(app: &str) -> bool {
    matches!(
        app.trim().to_ascii_lowercase().as_str(),
        "" | "clock" | "home_clock"
    )
}

pub(crate) fn is_cameras_app(app: &str) -> bool {
    matches!(app.trim().to_ascii_lowercase().as_str(), "cameras" | "camera")
}

/// Deterministic unified idle return-to-home / return-to-media / full-screen-clock state machine.
#[derive(Debug, Clone)]
pub struct IdleReturnStateMachine {
    policy: IdlePolicy,
    state: IdleScreenState,
    idle_since: Option<Instant>,
    home_since: Option<Instant>,
    last_observed_app: String,
    was_transient_active: bool,
}

impl Default for IdleReturnStateMachine {
    fn default() -> Self {
        Self::new(IdlePolicy::default())
    }
}

impl IdleReturnStateMachine {
    pub fn new(policy: IdlePolicy) -> Self {
        Self {
            policy,
            state: IdleScreenState::Home,
            idle_since: None,
            home_since: None,
            last_observed_app: "clock".into(),
            was_transient_active: false,
        }
    }

    pub fn policy(&self) -> IdlePolicy {
        self.policy
    }

    pub fn set_policy(&mut self, policy: IdlePolicy) {
        self.policy = policy;
    }

    pub fn state(&self) -> IdleScreenState {
        self.state
    }

    pub fn is_full_screen_clock(&self) -> bool {
        self.state == IdleScreenState::FullScreenClock
    }

    /// Notify user presence, touch, or voice activity: wakes from `FullScreenClock` -> `Home`
    /// and resets both primary and secondary inactivity timers.
    pub fn on_activity(&mut self, now: Instant, _source: IdleWakeSource) -> IdleTransition {
        self.idle_since = Some(now);
        self.home_since = Some(now);
        if self.state == IdleScreenState::FullScreenClock {
            self.state = IdleScreenState::Home;
            self.last_observed_app = "clock".into();
            return IdleTransition::WakeFromFullScreenClock;
        }
        IdleTransition::None
    }

    /// Evaluate the current screen/media/voice observation at timestamp `now`.
    pub fn evaluate(&mut self, now: Instant, obs: &IdleObservation) -> IdleTransition {
        if obs.voice_active || obs.overlay_active {
            self.was_transient_active = true;
            self.idle_since = None;
            self.home_since = None;
            if self.state == IdleScreenState::FullScreenClock {
                self.state = IdleScreenState::Home;
                return IdleTransition::WakeFromFullScreenClock;
            }
            return IdleTransition::None;
        }

        // Live Cameras monitoring stays up for `cameras_return_to_home` (default 90 minutes)
        // instead of the 45 s generic idle timeout, and background music never yanks the screen
        // away from an active camera view.
        if is_cameras_app(&obs.active_app) {
            self.was_transient_active = false;
            if self.last_observed_app != obs.active_app {
                self.last_observed_app = obs.active_app.clone();
                self.idle_since = Some(now);
            }
            self.state = IdleScreenState::ActiveApp;
            self.home_since = None;
            let since = *self.idle_since.get_or_insert(now);
            if now.saturating_duration_since(since) >= self.policy.cameras_return_to_home {
                self.state = IdleScreenState::Home;
                self.idle_since = None;
                self.home_since = Some(now);
                self.last_observed_app = "clock".into();
                return IdleTransition::ReturnToHome;
            }
            return IdleTransition::None;
        }

        if let Some(media) = obs.active_media {
            let transient_subsided = std::mem::take(&mut self.was_transient_active);
            self.home_since = None;
            let on_media_view = media.matches_app(&obs.active_app);
            if on_media_view {
                self.idle_since = None;
                self.state = IdleScreenState::MediaView(media);
                self.last_observed_app = obs.active_app.clone();
                return IdleTransition::None;
            }
            if transient_subsided {
                self.idle_since = None;
                self.state = IdleScreenState::MediaView(media);
                self.last_observed_app = media.app_id().into();
                return IdleTransition::ReturnToMedia(media);
            }
            if self.last_observed_app != obs.active_app {
                self.last_observed_app = obs.active_app.clone();
                self.idle_since = Some(now);
            }
            let since = *self.idle_since.get_or_insert(now);
            if now.saturating_duration_since(since) >= self.policy.return_to_home {
                self.idle_since = None;
                self.state = IdleScreenState::MediaView(media);
                self.last_observed_app = media.app_id().into();
                return IdleTransition::ReturnToMedia(media);
            }
            self.state = if is_home_app(&obs.active_app) {
                IdleScreenState::Home
            } else {
                IdleScreenState::ActiveApp
            };
            return IdleTransition::None;
        }

        self.was_transient_active = false;
        if obs.photo_screensaver_active {
            self.idle_since = None;
            self.home_since = None;
            return IdleTransition::None;
        }

        if !is_home_app(&obs.active_app) {
            if self.last_observed_app != obs.active_app {
                self.last_observed_app = obs.active_app.clone();
                self.idle_since = Some(now);
            }
            self.state = IdleScreenState::ActiveApp;
            self.home_since = None;
            let since = *self.idle_since.get_or_insert(now);
            if now.saturating_duration_since(since) >= self.policy.return_to_home {
                self.state = IdleScreenState::Home;
                self.idle_since = None;
                self.home_since = Some(now);
                self.last_observed_app = "clock".into();
                return IdleTransition::ReturnToHome;
            }
            return IdleTransition::None;
        }

        self.last_observed_app = "clock".into();
        self.idle_since = None;
        if self.state == IdleScreenState::FullScreenClock {
            return IdleTransition::None;
        }
        self.state = IdleScreenState::Home;
        let since = *self.home_since.get_or_insert(now);
        if now.saturating_duration_since(since) >= self.policy.home_to_full_screen_clock {
            self.state = IdleScreenState::FullScreenClock;
            return IdleTransition::EnterFullScreenClock;
        }
        IdleTransition::None
    }
}

pub struct Core {
    cfg: CoreConfig,
    d: Deps,
    cues: Cues,
    phase: Phase,
    bell: Option<SourceId>,
    ringing: Vec<String>,
    error_until: Option<Instant>,
    wave: VecDeque<f32>,
    wave_t0: Instant,
    last_rows: Vec<TimerView>,
    /// Local timers that are alarms ringing (the screen says "Sveglia").
    alarm_ids: Vec<String>,
    last_stats: Instant,
    last_cpu: f64,
    quit: bool,
    summary: Summary,
    /// The control center's microphone switch: off, no wake word (Parla still works).
    mic_muted: bool,
    /// The device's switch is on mute (the microphones give zeros): it wins over the tile.
    mic_switch_off: bool,
    airplay_on: bool,
    pub(crate) now_playing: Option<crate::airplay::NowPlaying>,
    pub(crate) airplay_session_seq: u64,
    airplay_dacp_gen: u64,
    airplay_stopped_gen: u64,
    pub(crate) airplay_mirror_session: Option<(String, std::path::PathBuf)>,
    airplay_mirror_seq: u64,
    airplay_mirror_gen: u64,
    /// True when speaker mute was engaged solely because the AirPlay sender dragged volume to 0%,
    /// allowing a subsequent non-zero AirPlay sender volume to unmute without letting delayed
    /// AirPlay echoes unmute an explicit local mute.
    airplay_muted_to_zero: bool,
    #[cfg(test)]
    pub(crate) airplay_transport_log: Vec<(u64, quack_agent::music::MusicTransportAction)>,
    external_media_playing: bool,
    /// When AirPlay / Music / YouTube playback began, used to hold local `"Stop"` off while AEC3 converges.
    external_media_started_at: Option<Instant>,
    /// "Non disturbare" until then (seconds since the epoch): no card, reminder or announcement
    /// sounds, no final ticks; timers and alarms still ring.
    dnd_until: Option<u64>,
    focus_mode: quack_agent::state::FocusMode,
    qa_saved_speaker_mute: Option<bool>,
    /// Initial `(brightness, settings_revision)` observed at boot so `QuackUiDriver`'s first
    /// unchanged startup sync does not clobber ambient auto-brightness with a manual override.
    initial_quack_brightness: Option<(u8, u64)>,
    /// Last `(volume, muted)` observed in or persisted to `QuackRuntime` settings so `QuackVolume`
    /// detects external companion/settings edits without echoing hardware-initiated writes.
    last_quack_volume: (u8, bool),
    /// Direct-voice controller and the return channel for voice events.
    quack: Arc<crate::quack_bridge::QuackApplianceController>,
    core_tx: ChanSender<CoreEvent>,
    /// Active live direct-voice turn handle (streams PCM16 to Gemini Live and flushes on barge-in).
    quack_voice: Option<crate::quack_bridge::LiveVoiceTurnHandle>,
    /// Most recent wake-word language hint preserved for transparent wedged-resume recovery.
    last_wake_language_hint: Option<String>,
    /// Bounded single-retry guard preventing infinite reconnect loops on wedged resumed sessions.
    wedged_resume_retried: bool,
    /// Bounded single-retry guard preventing infinite reconnect loops on repeated mid-turn PCM24k dropouts.
    pcm24k_dropout_retried: bool,
    /// Confirmed listening PCM buffered during the current listening turn so a wedged resumed
    /// session can transparently reconnect fresh and replay the user's speech.
    wedged_retry_audio: VecDeque<CaptureFrame>,
    /// Unified idle return-to-home / return-to-media / full-screen-clock state machine.
    idle_sm: IdleReturnStateMachine,
    /// Optional Lane D UI observer hook fired whenever [`IdleReturnStateMachine`] transitions.
    idle_state_hook: Option<Arc<dyn Fn(&CoreState, &IdleTransition) + Send + Sync>>,
    /// Phrase ID of the active `WhisperWake`-triggered voice turn awaiting confirmation feedback.
    active_wake_phrase_id: Option<String>,
    /// Last `UiCommand::FalseWakeShown` state published to the UI (deduplicated).
    false_wake_shown: bool,
    /// Timestamp when the active wake-triggered session started (for `< 4 s` immediate Stop rejection).
    active_wake_started_at: Option<Instant>,
    /// Most recent wake-word detection metadata stamped onto session `TurnTrace`s.
    last_wake_detection: Option<wakeword::WakeDetection>,
    /// Most recent wake trigger mode (`"wake"`, `"stream"`, `"talk"`).
    last_wake_mode: Option<&'static str>,
    /// Last time a periodic zero-PII `wake_rollup` telemetry snapshot was persisted.
    last_wake_rollup_at: Option<Instant>,
    /// Last wake telemetry snapshot observed at `last_wake_rollup_at` (for per-interval deltas).
    last_wake_rollup_snap: crate::wake_thread::WakeTelemetrySnapshot,
    /// Single-owner duplex turn & media state machine (replaces split follow-up / mic / sound flags).
    duplex: DuplexTurnController,
    /// Streaming pure-Rust neural VAD (`earshot`) for post-AEC3 Speaking barge-in, wake dead-air
    /// retract, follow-up pre-roll onset confirmation, and sustained-speech follow-up extension.
    vad: crate::room_vad::RoomVad,
    /// Rolling 1,000 ms (50 x 20 ms) post-AEC3 pre-roll held during `Phase::Speaking` so raw
    /// residual echo / cold-boot AEC3 burps never hit Gemini Live's server VAD directly, while a
    /// confirmed local neural-VAD barge-in (even when 220 ms VAD confirmation finishes on the
    /// second word after 700–900 ms) replays the entire interrupting command from consonant onset.
    /// Post-AEC3 20 ms frames buffered locally while `Speaking`/`Thinking` render is active,
    /// tagged with whether armed playback VAD saw sustained human speech (`>= 32 ms`) on that
    /// frame so barge-in replay trims leading TTS onset echo while preserving consonant onset.
    speaking_barge_in_preroll: VecDeque<(CaptureFrame, bool)>,
    /// Rolling 360 ms (`18 × 20 ms`) pre-roll held during unconfirmed follow-up listening
    /// (`followup == true && !followup_speech_confirmed`) until neural VAD confirms `>= 260 ms`
    /// of sustained human speech.
    followup_preroll: VecDeque<(CaptureFrame, bool)>,
    followup_peak_sustained_ms: u32,
    followup_peak_prob: f32,
    followup_peak_rms_dbfs: f32,
    followup_peak_coincident_windows: u8,
    followup_harmonic_voiced_windows: u32,
    media_ended_at: Option<Instant>,
    /// Bidirectional pre-speech (`320 ms` ring) & post-speech (`560 ms` hold + `40 ms` lookback)
    /// noise-floor gate that replaces ambient room noise with digital silence (`0i16`) during
    /// `Phase::Listening` so Gemini Live closes turns promptly in noisy kitchens.
    listening_gate: ListeningAudioGate,
    /// Monotonic sequence ID generator for on-demand `.qturn` pause-vs-complete requests.
    next_turn_probe_seq: u64,
    /// Sound Pack onset timestamp for `.qcmd` AEC3 settling grace (`media_barge_in_grace`).
    sound_pack_started_at: Option<(SourceId, Instant)>,
    /// Active `.qcmd` reflex context identity and monotonic epoch preventing cross-context hits.
    reflex_context_key: ReflexContextKey,
    reflex_context_epoch: u64,
    /// Pending background `sounds.create` ready announcements (`(subject, title)`).
    quack_pending_ready: VecDeque<(String, String)>,
    /// True while on-device Wake Word Enrollment owns idle microphone routing (`MicMode::Enroll`).
    enroll_active: bool,
    /// Timestamp when `QuackVoicePauseMic` explicitly paused uplink while waiting on a Sound Pack.
    mic_pause_started_at: Option<Instant>,
    /// Timestamp when `Phase::Thinking` was entered (or refreshed on tool progress).
    thinking_started_at: Option<Instant>,
    thinking_render_started_at: Option<Instant>,
    /// Deferred provisional `Thinking` held while local VAD still hears active speech.
    pending_thinking: Option<PendingThinking>,
    /// Tool progress refreshes the stall watchdog independently of the cue.
    thinking_chime_due: Option<ThinkingChime>,
    thinking_chime_source: Option<SourceId>,
    /// Track mixer completion even after a phase transition or a requested stop.
    feedback_playback: Option<(SourceId, &'static str)>,
    /// Active barge-in VAD telemetry window epoch synced from `voice.rs` (`0` = closed).
    barge_in_vad_epoch: u64,
    /// Last timestamp when mixer speaker output exceeded `-55 dBFS`, used to freeze downward
    /// VAD noise-floor adaptation while AEC3's residual echo suppressor (+ 500 ms reverb tail)
    /// is actively attenuating room noise (including right after the wake chime).
    last_playback_active_at: Option<Instant>,
    silent_ack_guard: SilentAckBargeInGuard,
    local_eos_grace: LocalEosIdleGrace,
    /// Timestamp when the active live voice turn started (for slow-connect wake grace ceiling).
    wake_voice_started_at: Option<Instant>,
    /// First observed timestamp when `quack_voice.is_connected()` became `true` for the active turn.
    wake_voice_connected_at: Option<Instant>,
    /// Ensures `quack_wake_connect_grace_active` logs at most once per voice turn.
    wake_connect_grace_logged: bool,
    sunrise_dismissed: bool,
    sunrise_activity_seq: u64,
    sunrise_last_pct: Option<u8>,
    // Capture provider and playback session epoch with the fade so natural playlist track
    // advancement finishes the fade, while a source switch or explicit restart resets gain.
    music_sleep_fade_start: Option<(Instant, (Option<String>, u64))>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ReflexContextKey {
    #[default]
    None,
    Ringing {
        snooze: bool,
    },
    SoundPack(SourceId),
    ExternalMedia,
}

const PAUSED_LISTENING_RECOVERY_TIMEOUT: Duration = Duration::from_secs(3);
const THINKING_STALL_TIMEOUT: Duration = Duration::from_secs(15);
// Thinking starts at the server endpoint, often already a second after local speech ends.
const THINKING_CHIME_DELAY: Duration = Duration::from_millis(650);
const THINKING_QUIET_GAP: Duration = Duration::from_millis(300);
const MUTED_FOLLOWUP_TAIL_MAX_FRAMES: usize = 6;
const PENDING_THINKING_UNVOICED_FRAMES: u8 = 5;
const PENDING_THINKING_CAP: Duration = Duration::from_millis(600);

#[derive(Clone, Copy, Debug)]
struct PendingThinking {
    started_at: Instant,
    unvoiced_frames: u8,
}

#[derive(Clone, Copy)]
struct ThinkingChime {
    due: Instant,
    repeat: bool,
    deferred: Option<&'static str>,
}

impl ThinkingChime {
    fn new(due: Instant, repeat: bool) -> Self {
        Self {
            due,
            repeat,
            deferred: None,
        }
    }

    fn defer(&mut self, due: Instant, reason: &'static str) {
        self.due = due;
        if self.deferred.replace(reason) != Some(reason) {
            log::info!(event = "voice_feedback_deferred", cue = "thinking", reason = reason;
                "Thinking cue deferred for {reason}");
        }
    }
}

/// What is left to speak in when a follow-up window ran out during side talk.
const SIDE_TALK_GRACE: Duration = Duration::from_secs(4);
/// Post-connect settle window granted to a locally-confirmed slow-connect wake before
/// `quack_wake_no_speech_retract` can fire.
const WAKE_CONNECT_GRACE_POST_CONNECT: Duration = Duration::from_secs(2);
/// Hard upper ceiling on slow-connect wake grace from turn start (even if still disconnected).
const WAKE_CONNECT_GRACE_CEILING: Duration = Duration::from_secs(8);
/// Onset grace window before arming offline `"Stop"` during AirPlay/Music/YouTube so AEC3 settles
/// on speaker startup transients without false-dropping the media session.
const EXTERNAL_MEDIA_STOP_GRACE: Duration = Duration::from_millis(1_500);
/// Onset grace window after AirPlay/Music/YouTube starts where borderline idle-phase wake-word
/// triggers are rejected unless confidence clears `threshold + 0.12` while AEC3 converges.
const EXTERNAL_MEDIA_WAKE_GRACE: Duration = Duration::from_millis(900);

fn relative_volume(percent: u8, steps: i8) -> u8 {
    let boundary = if steps < 0 {
        percent.div_ceil(10)
    } else {
        percent / 10
    };
    let target = ((i16::from(boundary) + i16::from(steps)) * 10).clamp(10, 100) as u8;
    match steps.cmp(&0) {
        std::cmp::Ordering::Less => target.min(percent),
        std::cmp::Ordering::Greater => target,
        std::cmp::Ordering::Equal => percent,
    }
}

fn level_to_bar(db: f32) -> f32 {
    ((db + 50.0) / 40.0).clamp(0.0, 1.0)
}

impl Core {
    pub fn new(
        mut cfg: CoreConfig,
        mut d: Deps,
        quack: Arc<crate::quack_bridge::QuackApplianceController>,
        core_tx: ChanSender<CoreEvent>,
    ) -> Core {
        let cues = cfg.sounds_dir.as_deref().map_or_else(Cues::new, Cues::load);
        let initial_settings = quack.runtime().ctx.settings.get();
        if initial_settings.muted {
            d.player.set_speaker_muted(true);
        }
        if let Some(ref mut vol) = d.volume {
            if initial_settings.muted {
                vol.set_muted(true);
            }
            if let Some(saved_alarm) = d.settings.as_ref().and_then(|s| s.alarm_volume()) {
                vol.set_initial_alarm_percent(saved_alarm);
            }
            vol.apply_rail_gains(
                &d.player,
                initial_settings.focus_mode.is_sleep(),
                cfg.night_voice_cap_pct,
            );
        }
        let initial_quack_brightness = Some((
            initial_settings.brightness,
            initial_settings.revision,
        ));
        let last_quack_volume = (initial_settings.volume, initial_settings.muted);
        if let Some(snooze_mgr) = quack.build_snooze_manager() {
            d.mic.set_snooze_manager(snooze_mgr);
            cfg.snooze_word_enabled = true;
        }
        let speaker_tx = core_tx.clone();
        quack
            .runtime()
            .ctx
            .set_speaker_volume_handler(move |action, reply| {
                speaker_tx
                    .send(CoreEvent::SpeakerVolume(action, reply))
                    .map_err(|_| "speaker control is unavailable".to_string())
            });
        quack
            .runtime()
            .ctx
            .attach_alarm_backend(Arc::new(CoreAlarmBackend {
                core_tx: core_tx.clone(),
            }));
        Core {
            cfg,
            d,
            cues,
            phase: Phase::Home,
            bell: None,
            ringing: Vec::new(),
            error_until: None,
            wave: VecDeque::with_capacity(BARS),
            wave_t0: Instant::now(),
            last_rows: Vec::new(),
            alarm_ids: Vec::new(),
            last_stats: Instant::now(),
            last_cpu: audio::process_cpu_seconds(),
            quit: false,
            summary: Summary::default(),
            mic_muted: false,
            mic_switch_off: false,
            airplay_on: true,
            now_playing: None,
            airplay_session_seq: 0,
            airplay_dacp_gen: 0,
            airplay_stopped_gen: 0,
            airplay_mirror_session: None,
            airplay_mirror_seq: 0,
            airplay_mirror_gen: 0,
            airplay_muted_to_zero: false,
            #[cfg(test)]
            airplay_transport_log: Vec::new(),
            external_media_playing: false,
            external_media_started_at: None,
            dnd_until: None,
            focus_mode: Default::default(),
            qa_saved_speaker_mute: None,
            initial_quack_brightness,
            last_quack_volume,
            quack,
            core_tx,
            quack_voice: None,
            last_wake_language_hint: None,
            wedged_resume_retried: false,
            pcm24k_dropout_retried: false,
            wedged_retry_audio: VecDeque::with_capacity(WEDGED_RETRY_AUDIO_MAX_FRAMES),
            idle_sm: IdleReturnStateMachine::default(),
            idle_state_hook: None,
            active_wake_phrase_id: None,
            false_wake_shown: false,
            active_wake_started_at: None,
            last_wake_detection: None,
            last_wake_mode: None,
            last_wake_rollup_at: None,
            last_wake_rollup_snap: crate::wake_thread::WakeTelemetrySnapshot::default(),
            duplex: DuplexTurnController::default(),
            vad: crate::room_vad::RoomVad::new(audio::VadConfig::for_speaking_barge_in()),
            speaking_barge_in_preroll: VecDeque::with_capacity(50),
            followup_preroll: VecDeque::with_capacity(FOLLOWUP_RING_FRAMES),
            followup_peak_sustained_ms: 0,
            followup_peak_prob: 0.0,
            followup_peak_rms_dbfs: f32::NEG_INFINITY,
            followup_peak_coincident_windows: 0,
            followup_harmonic_voiced_windows: 0,
            media_ended_at: None,
            listening_gate: ListeningAudioGate::new(),
            next_turn_probe_seq: 0,
            sound_pack_started_at: None,
            reflex_context_key: ReflexContextKey::None,
            reflex_context_epoch: 0,
            quack_pending_ready: VecDeque::new(),
            enroll_active: false,
            mic_pause_started_at: None,
            thinking_started_at: None,
            thinking_render_started_at: None,
            pending_thinking: None,
            thinking_chime_due: None,
            thinking_chime_source: None,
            feedback_playback: None,
            barge_in_vad_epoch: 0,
            last_playback_active_at: None,
            silent_ack_guard: SilentAckBargeInGuard::default(),
            local_eos_grace: LocalEosIdleGrace::default(),
            wake_voice_started_at: None,
            wake_voice_connected_at: None,
            wake_connect_grace_logged: false,
            sunrise_dismissed: false,
            sunrise_activity_seq: 0,
            sunrise_last_pct: None,
            music_sleep_fade_start: None,
        }
    }

    /// The event loop; returns when asked to quit (or every sender is gone).
    pub fn run(mut self, rx: Receiver<CoreEvent>) -> Summary {
        self.ui(UiCommand::View(self.phase));
        self.ui(UiCommand::StopWordEnabled(self.cfg.stop_word_enabled));
        self.summary.phases.push(self.phase);
        if let Some(s) = &self.d.settings {
            self.mic_muted = s.mic_muted();
            self.airplay_on = s.airplay_on();
        }
        if let Some(m) = &self.d.music {
            m.set_enabled(self.airplay_on);
        }
        self.mic_idle();
        self.send_control();
        self.ui(UiCommand::Alarms(self.d.alarms.list().to_vec()));
        self.publish_volume(false);
        if let Some(v) = &self.d.volume {
            self.ui(UiCommand::AlarmVolume(v.alarm_percent()));
        }
        self.tick();
        let second = Duration::from_secs(1);
        let frame = Duration::from_secs_f64(1.0 / self.cfg.fps.max(1) as f64);
        let mut next_tick = Instant::now() + second;
        let mut next_wave = Instant::now() + frame;
        while !self.quit {
            let now = Instant::now();
            let mut until = next_tick;
            if self.phase.in_conversation() {
                until = until.min(next_wave);
            }
            if let Some(chime) = self.thinking_chime_due {
                until = until.min(chime.due);
            }
            if let Some(pt) = self.pending_thinking {
                until = until.min(pt.started_at + PENDING_THINKING_CAP);
            }
            match rx.recv_timeout(
                until
                    .saturating_duration_since(now)
                    .max(Duration::from_millis(1)),
            ) {
                Ok(ev) => self.handle(ev),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            if self.d.stop_flag.is_some_and(|f| f.load(Ordering::Relaxed)) {
                log::info!("signal received: shutting down");
                self.quit = true;
            }
            let now = Instant::now();
            if now >= next_tick {
                self.tick();
                next_tick += second;
                if next_tick < now {
                    next_tick = now + second;
                }
            } else if !self.quit {
                // Service deferred Thinking cap and Thinking cue between one-second housekeeping
                // ticks. Handle the incoming event first so a reply or resumed speech always wins.
                self.flush_pending_thinking_if_due(now);
                self.tick_thinking_chime(now);
            }
            if self.phase.in_conversation() && now >= next_wave {
                self.wave_tick();
                next_wave = now + frame;
            }
        }
        self.shutdown();
        std::mem::take(&mut self.summary)
    }

    pub fn handle(&mut self, ev: CoreEvent) {
        self.handle_at(ev, Instant::now());
    }

    fn handle_at(&mut self, ev: CoreEvent, now: Instant) {
        if self.pending_thinking.is_some()
            && !matches!(
                ev,
                CoreEvent::MicFrame { .. }
                    | CoreEvent::QuackVoiceUserActivity
                    | CoreEvent::QuackVoiceSpeechResumed
                    | CoreEvent::QuackVoiceThinking
            )
        {
            self.flush_pending_thinking(now);
        }
        match ev {
            CoreEvent::WakeWord(d) => self.on_wake(d),
            CoreEvent::QuackWakeDetected(d) => self.on_quack_wake(d),
            CoreEvent::StopWord(d) => self.on_stop_word(d),
            CoreEvent::SnoozeWord(d) => self.on_snooze_word(d),
            CoreEvent::ReflexCommand {
                detection,
                context_epoch,
            } => self.on_reflex_command(detection, context_epoch),
            CoreEvent::TurnProbeVerdict { seq, verdict } => {
                self.on_turn_probe_verdict(seq, verdict)
            }
            CoreEvent::LocalBargeIn {
                peak_prob,
                sustained_ms,
            } => self.on_local_barge_in(peak_prob, sustained_ms),
            CoreEvent::MicFrame {
                frame,
                wake_preroll,
            } => self.on_mic_at(frame, wake_preroll, now),
            CoreEvent::Audio(e) => self.on_audio(e),
            CoreEvent::Ui(e) => self.on_ui(e),
            CoreEvent::Volume(r) => self.on_volume(r),
            CoreEvent::QuackVolume => self.on_quack_volume(),
            CoreEvent::SpeakerVolume(action, reply) => {
                if !reply.is_closed() {
                    let _ = reply.send(self.on_speaker_volume(action));
                }
            }
            CoreEvent::AlarmTool(op, reply) => {
                let res = match op {
                    AlarmToolOp::List => Ok(AlarmToolResp::List(
                        self.d.alarms.list().iter().map(alarm_to_summary).collect(),
                    )),
                    AlarmToolOp::Set {
                        hour,
                        minute,
                        days,
                        label,
                        sunrise_mins,
                        tone,
                    } => {
                        let id = self.d.alarms.add_with_options(
                            hour,
                            minute,
                            days,
                            label,
                            sunrise_mins,
                            tone,
                        );
                        self.d
                            .alarms
                            .list()
                            .iter()
                            .find(|a| a.id == id)
                            .map(alarm_to_summary)
                            .map(AlarmToolResp::One)
                            .ok_or_else(|| "created alarm missing".to_string())
                    }
                    AlarmToolOp::Toggle { target, enabled } => {
                        let alarms = &mut self.d.alarms;
                        target
                            .unique_index(alarms.list().iter().map(alarm_to_summary))
                            .and_then(|idx| {
                                let alarm = &alarms.list()[idx];
                                if enabled.is_none() && target.repeat_toggle(alarm.id) {
                                    return Ok(AlarmToolResp::One(alarm_to_summary(alarm)));
                                }
                                let updated = alarms.toggle(alarm.id, enabled).ok_or("alarm missing")?;
                                Ok(AlarmToolResp::One(alarm_to_summary(&updated)))
                            })
                    }
                    AlarmToolOp::Cancel { target } => {
                        let alarms = &mut self.d.alarms;
                        target
                            .unique_index(alarms.list().iter().map(alarm_to_summary))
                            .and_then(|idx| {
                                let removed = alarms.remove(alarms.list()[idx].id).ok_or("alarm missing")?;
                                Ok(AlarmToolResp::One(alarm_to_summary(&removed)))
                            })
                    }
                };
                if matches!(res, Ok(AlarmToolResp::One(_))) {
                    self.ui(UiCommand::Alarms(self.d.alarms.list().to_vec()));
                }
                let _ = reply.send(res);
            }
            CoreEvent::QuackBrightness(p) => {
                let rev = self.quack.runtime().ctx.settings.get().revision;
                if self.initial_quack_brightness.take() == Some((p, rev)) {
                    return;
                }
                log::info!(
                    event = "quack_brightness_sync",
                    percent = p as u64;
                    "quack brightness updated to {}%",
                    p
                );
                self.ui(UiCommand::Brightness {
                    percent: p,
                    reveal: true,
                });
            }
            CoreEvent::QuackFocus(mode) => {
                self.focus_mode = mode;
                if mode.is_quiet() || mode.is_sleep() {
                    self.stop_thinking_chime("quiet");
                }
                if mode.is_sleep() {
                    self.sunrise_last_pct = None;
                }
                if let Some(v) = &self.d.volume {
                    v.apply_rail_gains(&self.d.player, mode.is_sleep(), self.cfg.night_voice_cap_pct);
                }
                self.ui(UiCommand::QuackFocus(mode));
            }
            CoreEvent::QuackWakeWord {
                manifest_path,
                detector_cfg,
                phrase,
            } => {
                if let Some(path) = manifest_path {
                    self.d.mic.set_wake_model(path, detector_cfg);
                }
                self.ui(UiCommand::QuackWakePhrase(phrase));
            }
            CoreEvent::QuackWakeSlots {
                slots,
                sensitivity,
                summary_phrase,
                apply_engine,
            } => {
                if apply_engine {
                    self.d.mic.set_wake_slots(slots, sensitivity);
                } else {
                    self.d.mic.set_wake_sensitivity_level(sensitivity);
                }
                self.ui(UiCommand::QuackWakePhrase(summary_phrase));
            }
            CoreEvent::QaSilence {
                mute,
                tap_frames,
                seq,
            } => {
                let latest = self.quack.qa_silence_lock();
                if seq < *latest {
                    return;
                }
                if mute {
                    // Lock hardware output to bit-exact 0i16 BEFORE lifting user `speaker_muted`
                    // so `AudioTap` observes internal sounds/TTS on `--leave-muted` canaries
                    // while physical speakers stay triple-locked at 0 dB.
                    self.d.player.set_silent_tap(true, tap_frames);
                    let first_acquire = self.qa_saved_speaker_mute.is_none();
                    self.qa_saved_speaker_mute
                        .get_or_insert_with(|| self.d.player.is_speaker_muted());
                    if first_acquire {
                        self.d.player.set_speaker_muted(false);
                    }
                    if let Some(v) = &mut self.d.volume {
                        v.set_shadow_mute(true);
                    }
                } else {
                    // Restore user `speaker_muted` BEFORE releasing `silent_tap` so a muted unit
                    // never has an unmuted hardware window.
                    if let Some(saved) = self.qa_saved_speaker_mute.take() {
                        self.d.player.set_speaker_muted(saved);
                    }
                    self.d.player.set_silent_tap(false, 0);
                    if let Some(v) = &mut self.d.volume {
                        v.set_shadow_mute(false);
                    }
                    self.publish_volume(false);
                }
                drop(latest);
            }
            #[cfg(feature = "qa")]
            CoreEvent::QaVoiceStart { session, clear_tap, reply } => {
                if !reply.is_closed() {
                    let result = self.start_scripted_qa_voice(session, clear_tap);
                    let started = result.is_ok();
                    if reply.send(result).is_err() && started {
                        self.on_stop();
                    }
                }
            }
            #[cfg(feature = "qa")]
            CoreEvent::QaMirror(m) => match m {
                Some((source, path)) => {
                    let mirror_seq =
                        self.set_airplay_mirror_session(Some((source.clone(), path.clone())));
                    self.ui(UiCommand::MirrorVideo(Some((
                        source.clone(),
                        path,
                        mirror_seq,
                    ))));
                    self.ui(UiCommand::Mirror(Some(MirrorInfo {
                        source,
                        width: 1280,
                        height: 720,
                    })));
                }
                None => {
                    self.set_airplay_mirror_session(None);
                    self.ui(UiCommand::MirrorVideo(None));
                    self.ui(UiCommand::Mirror(None));
                }
            },
            CoreEvent::Music(e) => self.on_music(e),
            CoreEvent::MicSwitch { on, initial } => self.on_mic_switch(on, initial),
            CoreEvent::QuackVoiceUserActivity => {
                self.wedged_resume_retried = false;
                if !self.duplex.is_media_playing() {
                    let was_unconfirmed =
                        self.duplex.is_followup() && !self.duplex.is_followup_speech_confirmed();
                    self.duplex.on_user_activity(now);
                    if was_unconfirmed && self.duplex.is_followup_speech_confirmed() {
                        self.flush_followup_preroll(false);
                    } else if self.phase == Phase::Listening {
                        let pre_frames = self.listening_gate.mark_speech_seen(false);
                        if !pre_frames.is_empty()
                            && let Some(handle) = self.quack_voice.as_ref()
                        {
                            for pre in pre_frames {
                                handle.push_capture_frame(&pre, true);
                            }
                        }
                    }
                }
            }
            CoreEvent::QuackVoiceThinking => {
                if self.barge_in_vad_epoch == 0
                    && let Some(handle) = self.quack_voice.as_ref()
                {
                    self.barge_in_vad_epoch = handle.current_barge_in_vad_epoch();
                }
                if self.pending_thinking.is_some() {
                    self.flush_pending_thinking(now);
                } else if quack_voice_thinking_applies(self.phase, self.quack_voice.is_some())
                    && self.phase == Phase::Listening
                    && self.vad.last_chunk_voiced()
                {
                    self.pending_thinking = Some(PendingThinking {
                        started_at: now,
                        unvoiced_frames: 0,
                    });
                    log::debug!(
                        event = "quack_voice_thinking_deferred";
                        "Deferring provisional Thinking while local VAD hears active speech"
                    );
                } else {
                    self.apply_quack_voice_thinking(now);
                }
            }
            CoreEvent::QuackVoiceSpeechResumed => {
                if self.pending_thinking.take().is_some() {
                    let was_unconfirmed =
                        self.duplex.is_followup() && !self.duplex.is_followup_speech_confirmed();
                    let _ = self.duplex.on_user_activity(now);
                    if was_unconfirmed && self.duplex.is_followup_speech_confirmed() {
                        self.flush_followup_preroll(false);
                    } else {
                        let pre_frames = self.listening_gate.mark_speech_seen(false);
                        if !pre_frames.is_empty()
                            && let Some(handle) = self.quack_voice.as_ref()
                        {
                            for pre in pre_frames {
                                handle.push_capture_frame(&pre, true);
                            }
                        }
                    }
                } else if self.phase == Phase::Thinking
                    && self.quack_voice.is_some()
                    && self.duplex.on_speech_resumed(now)
                {
                    self.thinking_started_at = None;
                    self.set_phase_at(Phase::Listening, now);
                    let _ = self.listening_gate.mark_speech_seen(false);
                }
            }
            CoreEvent::QuackVoiceSpeaking => {
                if self.quack_voice.is_some() {
                    if self.barge_in_vad_epoch == 0
                        && let Some(handle) = self.quack_voice.as_ref()
                    {
                        self.barge_in_vad_epoch = handle.current_barge_in_vad_epoch();
                    }
                    self.wedged_resume_retried = false;
                    self.wedged_retry_audio.clear();
                    self.mic_pause_started_at = None;
                    self.silent_ack_guard.clear();
                    self.local_eos_grace.clear();
                    if self.duplex.on_speaking(Instant::now(), self.cfg.aec_enabled) {
                        self.vad.reset();
                        self.listening_gate.reset();
                        if self.cfg.aec_enabled && !self.duplex.is_mic_paused() {
                            // WebRTC AEC3 cancels speaker echo from capture: keep full-duplex
                            // streaming open so the user can talk over Quack naturally for
                            // instant local neural-VAD + server-side barge-in.
                            self.set_mic_stream();
                        } else if self.duplex.is_mic_paused() {
                            // Explicit pre-Sound-Pack pause (`QuackVoicePauseMic`) stays closed
                            // through the brief lead-in until the Sound Pack starts or finishes.
                            self.d.mic.set(MicMode::Off);
                        } else {
                            self.mic_idle();
                            self.d.mic.request_reset();
                        }
                        self.wave.clear();
                        self.set_phase(Phase::Speaking);
                    } else {
                        // Never stream Sound Pack playback into Gemini Live while a Sound Pack
                        // owns the speaker, keeping local wake / stop / media-barge-in armed.
                        self.mic_idle();
                        self.sync_mic_guards();
                    }
                }
            }
            CoreEvent::QuackVoicePauseMic => {
                self.stop_thinking_chime("mic_paused");
                if self.quack_voice.is_some() {
                    self.duplex.on_pause_mic();
                    self.vad.reset();
                    self.listening_gate.reset();
                    if self.duplex.is_media_playing() {
                        self.mic_pause_started_at = None;
                        self.mic_idle();
                    } else {
                        self.mic_pause_started_at = Some(Instant::now());
                        self.d.mic.set(MicMode::Off);
                    }
                    self.sync_mic_guards();
                    self.wave.clear();
                }
            }
            CoreEvent::QuackVoiceResumeListening => {
                self.barge_in_vad_epoch = 0;
                if self.quack_voice.is_some() && !self.duplex.is_media_playing() {
                    self.pcm24k_dropout_retried = false;
                    self.mic_pause_started_at = None;
                    self.resume_quack_listening(false);
                }
            }
            CoreEvent::QuackVoiceSideTalkIgnored {
                session_turn_id,
                turn_id,
                dismissals,
                at,
            } => {
                if !self
                    .quack_voice
                    .as_ref()
                    .is_some_and(|handle| handle.turn_id() == session_turn_id)
                {
                    log::debug!(
                        event = "quack_voice_side_talk_stale_ignored",
                        session_turn_id = session_turn_id,
                        turn_id = turn_id;
                        "Ignoring stale QuackVoiceSideTalkIgnored for session {session_turn_id}"
                    );
                } else {
                    self.barge_in_vad_epoch = 0;
                    if !self.duplex.is_media_playing() {
                        match at {
                            Some(at) => self.resume_window_after_side_talk(at, dismissals),
                            None => self.resume_quack_listening(false),
                        }
                        let remaining = self.duplex.listen_deadline().map_or(Duration::ZERO, |end| {
                            end.saturating_duration_since(Instant::now())
                        });
                        log::info!(
                            event = "quack_voice_side_talk_ignored",
                            turn_id = turn_id,
                            dismissals = dismissals,
                            remaining_ms = remaining.as_millis() as u64;
                            "Ignored side talk and kept listening"
                        );
                    }
                }
            }
            CoreEvent::QuackVoiceInterrupted => {
                self.barge_in_vad_epoch = 0;
                if self.quack_voice.is_some() {
                    self.mic_pause_started_at = None;
                    self.silent_ack_guard.clear();
                    self.local_eos_grace.clear();
                    if let Some(source) = self.duplex.on_interrupted(Instant::now()) {
                        self.d.player.stop(source);
                        self.quack.runtime().ctx.sounds.stop_audio();
                        self.quack.mark_ui_dirty();
                    }
                    self.vad.reset();
                    self.set_mic_stream();
                    self.wave.clear();
                    self.set_phase(Phase::Listening);
                    let _ = self.listening_gate.mark_speech_seen(false);
                }
            }
            CoreEvent::QuackVoiceBargeInEpoch(epoch) => {
                if self.quack_voice.is_some() {
                    self.barge_in_vad_epoch = epoch;
                }
            }
            CoreEvent::QuackSoundStarted(source_id) => {
                self.mic_pause_started_at = None;
                self.media_ended_at = None;
                self.duplex.on_media_started(source_id, now);
                self.vad.reset();
                self.listening_gate.reset();
                if self.quack_voice.is_some() {
                    self.mic_idle();
                    self.wave.clear();
                    if self.phase == Phase::Thinking {
                        // Project Sound Pack playback to Speaking so the UI never stays stuck on
                        // yellow Thinking while audio is playing, while preserving MediaPlaying
                        // duplex ownership and armed local wake/stop/barge-in.
                        self.set_phase_at(Phase::Speaking, now);
                    }
                }
                self.sync_mic_guards();
                if self.d.mic.local_barge_in_enabled() {
                    self.d.mic.rearm_local_barge_in();
                }
            }
            CoreEvent::QuackPackReady { subject, title } => {
                let norm = quack_agent::state::normalize_subject(&subject);
                let duplicate = self.quack_pending_ready.iter().any(|(existing_subj, _)| {
                    !norm.is_empty()
                        && quack_agent::state::normalize_subject(existing_subj) == norm
                });
                if duplicate {
                    log::debug!(
                        event = "quack_pack_ready_deduped",
                        subject = subject.as_str();
                        "Ignoring duplicate Sound Pack ready event for {subject}"
                    );
                } else {
                    log::info!(
                        event = "quack_pack_ready",
                        subject = subject.as_str(),
                        title = title.as_str();
                        "Sound Pack ready: {title} ({subject})"
                    );
                    if self.quack_pending_ready.len() >= 8 {
                        self.quack_pending_ready.pop_front();
                    }
                    self.quack_pending_ready.push_back((subject, title));
                }
            }
            CoreEvent::QuackVoiceDone { turn_id, ok } => {
                if !self
                    .quack_voice
                    .as_ref()
                    .is_some_and(|handle| handle.turn_id() == turn_id)
                {
                    log::debug!(
                        event = "quack_voice_done_stale_ignored",
                        turn_id = turn_id,
                        ok = ok;
                        "Ignoring stale QuackVoiceDone for turn {turn_id}"
                    );
                } else {
                    let wedged_detected = self
                        .quack_voice
                        .as_ref()
                        .is_some_and(crate::quack_bridge::LiveVoiceTurnHandle::wedged_resume_detected);
                    let pcm24k_dropout_detected = self.quack_voice.as_ref().is_some_and(
                        crate::quack_bridge::LiveVoiceTurnHandle::pcm24k_zero_dropout_detected,
                    );
                    let can_recover_wedged = wedged_detected && !self.wedged_resume_retried;
                    let can_recover_dropout =
                        pcm24k_dropout_detected && !self.pcm24k_dropout_retried;
                    if !ok
                        && (can_recover_wedged || can_recover_dropout)
                        && self.phase.in_conversation()
                        && self.quack.has_voice_api_key()
                    {
                        if can_recover_dropout {
                            self.pcm24k_dropout_retried = true;
                            self.wedged_retry_audio.clear();
                            let prev = self.quack_voice.take();
                            self.settle_wake_feedback_before_handle_replace(
                                prev.as_ref(),
                                Instant::now(),
                            );
                            self.quack.runtime().ctx.clear_resume_token();
                            log::info!(
                                event = "quack_voice_pcm24k_dropout_recovering",
                                turn_id = turn_id;
                                "Recovering cleanly from mid-turn PCM24k digital-zero dropout on fresh session"
                            );
                        }
                        self.recover_wedged_resumed_session();
                        return;
                    }
                    let done_handle = self.quack_voice.take();
                    self.clear_wake_connect_grace();
                    self.emit_wake_feedback_for_session(
                        done_handle.as_ref(),
                        false,
                        false,
                        false,
                        Instant::now(),
                    );
                    self.mic_pause_started_at = None;
                    self.duplex.on_voice_done();
                    self.vad.reset();
                    self.mic_idle();
                    self.d.mic.request_reset();
                    self.wave.clear();
                    if !ok && !pcm24k_dropout_detected {
                        let (error_kind, ws_close_code) = done_handle
                            .as_ref()
                            .map(|handle| handle.terminal_error())
                            .unwrap_or_default();
                        log::warn!(
                            event = "quack_voice_error",
                            turn_id = turn_id,
                            error_kind = error_kind,
                            ws_close_code = ws_close_code;
                            "Direct voice session failed"
                        );
                        self.cue("error");
                        self.set_phase(Phase::Error);
                    } else {
                        if pcm24k_dropout_detected {
                            self.quack.runtime().ctx.clear_resume_token();
                            log::warn!(
                                event = "quack_voice_pcm24k_dropout_settled_idle",
                                turn_id = turn_id;
                                "Settling calmly to idle after PCM24k dropout (no Phase::Error crash)"
                            );
                        }
                        self.go_idle();
                    }
                }
            }
            CoreEvent::QuackVoiceChimeAck => {
                self.stop_thinking_chime("ack");
                if self.quack_voice.is_some() {
                    self.mic_pause_started_at = None;
                    self.cue("success");
                    self.duplex.on_pause_mic();
                    self.vad.reset();
                    self.listening_gate.reset();
                    self.d.mic.set(MicMode::Off);
                    self.sync_mic_guards();
                }
            }
            CoreEvent::QuackMediaPlaying(playing) => {
                self.external_media_playing = playing;
                self.sync_mic_guards();
            }
            CoreEvent::QuackEnrollActive(active) => {
                self.enroll_active = active;
                if !self.phase.in_conversation() {
                    self.mic_idle();
                    if !active {
                        self.d.mic.request_reset();
                    }
                }
            }
            CoreEvent::PresenceWake => {
                self.on_presence_wake();
            }
            CoreEvent::Quit => self.quit = true,
        }
    }

    // ---- helpers ------------------------------------------------------------------------

    fn ui(&self, c: UiCommand) {
        let _ = self.d.ui.send(c);
    }

    fn apply_quack_voice_thinking(&mut self, now: Instant) {
        if self.barge_in_vad_epoch == 0
            && let Some(handle) = self.quack_voice.as_ref()
        {
            self.barge_in_vad_epoch = handle.current_barge_in_vad_epoch();
        }
        if quack_voice_thinking_applies(self.phase, self.quack_voice.is_some())
            && self.duplex.on_thinking().is_some()
        {
            // No `mic_idle()` here: the turn is still live and the realtime session
            // keeps receiving microphone audio until the model starts speaking.
            self.wedged_resume_retried = false;
            self.wedged_retry_audio.clear();
            self.mic_pause_started_at = None;
            self.silent_ack_guard.clear();
            self.local_eos_grace.clear();
            self.vad.reset();
            self.listening_gate.reset();
            self.wave.clear();
            self.set_phase_at(Phase::Thinking, now);
        } else if self.phase == Phase::Thinking && self.quack_voice.is_some() {
            // Tool-completion notifications refresh the upstream Thinking watchdog.
            self.thinking_started_at = Some(now);
        }
    }

    fn flush_pending_thinking(&mut self, now: Instant) {
        if self.pending_thinking.take().is_some() {
            self.apply_quack_voice_thinking(now);
        }
    }

    fn flush_pending_thinking_if_due(&mut self, now: Instant) {
        if self.pending_thinking.is_some_and(|pt| {
            now.saturating_duration_since(pt.started_at) >= PENDING_THINKING_CAP
                || self.duplex.is_listen_expired(now)
        }) {
            self.flush_pending_thinking(now);
        }
    }

    fn step_pending_thinking_on_mic(&mut self, now: Instant, chunk_voiced: bool) -> bool {
        let should_flush = {
            let Some(pt) = self.pending_thinking.as_mut() else {
                return false;
            };
            if chunk_voiced {
                pt.unvoiced_frames = 0;
            } else {
                pt.unvoiced_frames = pt.unvoiced_frames.saturating_add(1);
            }
            pt.unvoiced_frames >= PENDING_THINKING_UNVOICED_FRAMES
                || now.saturating_duration_since(pt.started_at) >= PENDING_THINKING_CAP
        };
        if should_flush {
            self.flush_pending_thinking(now);
        }
        should_flush
    }

    fn set_phase(&mut self, p: Phase) {
        self.set_phase_at(p, Instant::now());
    }

    fn set_phase_at(&mut self, p: Phase, now: Instant) {
        if p == Phase::Error {
            self.error_until = Some(now + self.cfg.error_show);
        }
        if p == Phase::Thinking {
            self.thinking_started_at = Some(now);
        } else {
            self.thinking_started_at = None;
        }
        if p != Phase::Listening {
            self.pending_thinking = None;
        }
        let in_conv_or_ring = p.in_conversation() || p == Phase::Ringing;
        self.quack.set_voice_in_conversation(in_conv_or_ring);
        let arb_phase = match p {
            Phase::Listening => quack_agent::WakePhaseSnapshot::Listening,
            Phase::Thinking => quack_agent::WakePhaseSnapshot::Thinking,
            Phase::Speaking => quack_agent::WakePhaseSnapshot::Speaking,
            // A timer can briefly cover the UI while the local conversation is still live.
            _ if self.quack_voice.is_some() => quack_agent::WakePhaseSnapshot::Listening,
            _ if self.duplex.is_media_playing() => quack_agent::WakePhaseSnapshot::MediaPlaying,
            _ => quack_agent::WakePhaseSnapshot::Idle,
        };
        self.quack.runtime().ctx.wake_arbitration.set_phase(arb_phase);
        let duck_media = in_conv_or_ring || self.quack.is_voice_speaking();
        self.d.player.set_voice_media_duck_gain(if duck_media {
            VOICE_MEDIA_DUCK_GAIN
        } else {
            1.0
        });
        if p != self.phase {
            log::info!(event = "phase", phase = p.name(), from = self.phase.name(); "phase {} -> {}", self.phase.name(), p.name());
            self.stop_thinking_chime(p.name());
            if let Some(start) = self.thinking_started_at
                && self.quack.runtime().ctx.settings.get().thinking_chime
            {
                if self.cfg.aec_enabled {
                    self.thinking_chime_due =
                        Some(ThinkingChime::new(start + THINKING_CHIME_DELAY, false));
                } else {
                    Self::log_feedback("thinking", "aec_disabled", None);
                }
            }
            self.phase = p;
            self.thinking_render_started_at = None;
            self.speaking_barge_in_preroll.clear();
            self.clear_followup_preroll();
            self.listening_gate.reset();
            self.summary.phases.push(p);
            if p.in_conversation() && self.wave.is_empty() {
                self.wave_t0 = Instant::now();
            }
        }
        self.sync_mic_guards();
        self.ui(UiCommand::View(p));
        self.sync_false_wake_shown();
    }

    fn should_show_false_wake(&self) -> bool {
        matches!(self.phase, Phase::Listening | Phase::Thinking)
            && self.active_wake_phrase_id.is_some()
            && !self.duplex.is_followup()
            && self
                .quack_voice
                .as_ref()
                .is_some_and(|h| h.completed_confirmed_turns() == 0)
    }

    fn sync_false_wake_shown(&mut self) {
        let shown = self.should_show_false_wake();
        if shown != self.false_wake_shown {
            self.false_wake_shown = shown;
            self.ui(UiCommand::FalseWakeShown(shown));
        }
    }

    fn clear_followup_preroll(&mut self) {
        self.followup_preroll.clear();
        self.followup_peak_sustained_ms = 0;
        self.followup_peak_prob = 0.0;
        self.followup_peak_rms_dbfs = f32::NEG_INFINITY;
        self.followup_peak_coincident_windows = 0;
        self.followup_harmonic_voiced_windows = 0;
    }

    fn reset_vad_for_listening(&mut self) {
        self.vad.reset();
        // Prefer the post-AGC2 ambient floor so post-AGC2 `RoomVad` and
        // `ListeningAudioGate::trim_wake_preroll` compare in the same amplitude domain.
        let floor = self
            .d
            .mic
            .post_agc_ambient_noise_floor_dbfs()
            .or_else(|| self.d.mic.ambient_noise_floor_dbfs());
        if let Some(floor_dbfs) = floor {
            self.vad.seed_noise_floor_dbfs(floor_dbfs);
        }
    }

    fn refresh_external_media_grace(&mut self) {
        if self.external_media_playing() {
            self.external_media_started_at.get_or_insert_with(Instant::now);
        } else {
            self.external_media_started_at = None;
        }
        match self.duplex.active_sound() {
            Some(sid) => {
                if self.sound_pack_started_at.is_none_or(|(cur, _)| cur != sid) {
                    self.sound_pack_started_at = Some((sid, Instant::now()));
                }
            }
            None => self.sound_pack_started_at = None,
        }
    }

    fn external_media_stop_past_grace(&self) -> bool {
        self.external_media_started_at
            .is_some_and(|started_at| started_at.elapsed() >= EXTERNAL_MEDIA_STOP_GRACE)
    }

    fn sound_pack_reflex_past_grace(&self) -> bool {
        let grace = self.duplex.policy().media_barge_in_grace;
        self.sound_pack_started_at.is_some_and(|(sid, started_at)| {
            self.duplex.active_sound() == Some(sid) && started_at.elapsed() >= grace
        })
    }

    /// Single authoritative `.qcmd` context mask, media-SNR gating flag, and target identity.
    /// `Phase::Ringing` takes exclusive priority (`STOP [| SNOOZE]`, never `VOLUME`).
    /// Sound Packs and external media strictly require active AEC3 and onset grace.
    fn reflex_context(&self, p: Phase) -> (ReflexContextKey, wakeword::ReflexCommandMask, bool) {
        if !self.cfg.stop_word_enabled || self.mic_muted || self.mic_switch_off {
            return (ReflexContextKey::None, wakeword::ReflexCommandMask::NONE, false);
        }
        if p == Phase::Ringing {
            let snooze = self.cfg.snooze_word_enabled;
            let mut mask = wakeword::ReflexCommandMask::STOP;
            if snooze {
                mask = mask.union(wakeword::ReflexCommandMask::SNOOZE);
            }
            return (ReflexContextKey::Ringing { snooze }, mask, false);
        }
        if self.cfg.aec_enabled
            && let Some(sid) = self.duplex.active_sound()
            && self.sound_pack_reflex_past_grace()
        {
            return (
                ReflexContextKey::SoundPack(sid),
                wakeword::ReflexCommandMask::STOP.union(wakeword::ReflexCommandMask::VOLUME),
                true,
            );
        }
        if self.cfg.aec_enabled
            && !p.in_conversation()
            && self.external_media_playing()
            && self.external_media_stop_past_grace()
        {
            return (
                ReflexContextKey::ExternalMedia,
                wakeword::ReflexCommandMask::STOP.union(wakeword::ReflexCommandMask::VOLUME),
                true,
            );
        }
        (ReflexContextKey::None, wakeword::ReflexCommandMask::NONE, false)
    }

    fn should_reject_wake_in_media_grace(&self, score: f32, threshold: f32) -> bool {
        if self.phase.in_conversation() || self.phase == Phase::Ringing {
            return false;
        }
        if !self.external_media_playing() {
            return false;
        }
        let Some(started_at) = self.external_media_started_at else {
            return false;
        };
        started_at.elapsed() < EXTERNAL_MEDIA_WAKE_GRACE && score < threshold + 0.12
    }

    fn sync_mic_guards(&mut self) {
        self.refresh_external_media_grace();
        self.d.mic.set_external_media_playing(self.external_media_playing());
        self.d.mic.set_stop_listening(self.stop_wanted(self.phase));
        self.d.mic.set_snooze_listening(self.snooze_wanted(self.phase));
        let (key, mask, media_snr_gated) = self.reflex_context(self.phase);
        if key != self.reflex_context_key {
            self.reflex_context_key = key;
            self.reflex_context_epoch = self.reflex_context_epoch.wrapping_add(1).max(1);
        }
        self.d
            .mic
            .set_reflex_context(mask, media_snr_gated, self.reflex_context_epoch);
        let arm_media_barge_in = !self.mic_muted
            && !self.mic_switch_off
            && self.duplex.should_arm_media_local_barge_in(
                self.cfg.aec_enabled,
                self.quack_voice.is_some(),
            );
        self.d.mic.set_local_barge_in(arm_media_barge_in);
    }

    fn idle_phase(&self) -> Phase {
        if self.ringing.is_empty() {
            Phase::Home
        } else {
            Phase::Ringing
        }
    }

    fn with_dev_recorder<R>(&self, f: impl FnOnce(&audio::Recorder) -> R) -> Option<R> {
        let holder = self.d.audio.as_ref()?;
        let guard = holder.lock().ok()?;
        let rec = guard.as_ref()?.recorder()?;
        Some(f(&rec))
    }

    fn begin_dev_wake_capture(&self, safe_id: &str, engine: &str, score: f32, threshold: f32) {
        let meta = format!(
            "{{\"engine\":\"{}\",\"phrase_id\":\"{}\",\"score\":{:.4},\"threshold\":{:.4}}}",
            engine, safe_id, score, threshold
        );
        self.with_dev_recorder(|rec| rec.begin_wake_capture(safe_id, Some(meta)));
    }

    fn commit_dev_wake_capture(&self, is_false_wake: bool, outcome: &str) {
        self.with_dev_recorder(|rec| {
            let _ = rec.commit_wake_capture(is_false_wake, outcome);
        });
    }

    fn discard_dev_wake_capture(&self) {
        self.with_dev_recorder(|rec| rec.discard_wake_capture());
    }

    fn emit_wake_feedback_for_session(
        &mut self,
        handle: Option<&crate::quack_bridge::LiveVoiceTurnHandle>,
        dead_air_retract: bool,
        explicit_false_wake: bool,
        stopped_by_user: bool,
        now: Instant,
    ) {
        let completed_turns = handle.map_or(
            0,
            crate::quack_bridge::LiveVoiceTurnHandle::completed_confirmed_turns,
        );
        let outcome = handle.map_or(0, crate::quack_bridge::LiveVoiceTurnHandle::wake_outcome);
        let wake_started = self.active_wake_started_at.take();
        let immediate_stop = stopped_by_user
            && wake_started
                .is_some_and(|t| now.saturating_duration_since(t) < IMMEDIATE_STOP_REJECT_WINDOW);

        // Settle dev-mode RAM-buffered wake capture (if enabled) across all wake engines.
        if completed_turns > 0 || outcome == 1 {
            self.commit_dev_wake_capture(false, "confirmed");
        } else if explicit_false_wake || outcome == 2 {
            self.commit_dev_wake_capture(true, "rejected_fp");
        } else if dead_air_retract {
            self.commit_dev_wake_capture(true, "dead_air");
        } else if immediate_stop {
            self.commit_dev_wake_capture(true, "stopped");
        } else {
            self.discard_dev_wake_capture();
        }

        let Some(phrase_id) = self.active_wake_phrase_id.take() else {
            self.sync_false_wake_shown();
            return;
        };
        self.sync_false_wake_shown();
        let snap = crate::wake_thread::wake_telemetry_snapshot();
        let record_feedback = |this: &Self,
                               pid: &str,
                               fb: quack_agent::trace::WakeFeedbackKind| {
            let mut ev = quack_agent::trace::WakeTelemetryEvent::new("wake_feedback");
            ev.wake_engine = Some("whisper_wake".to_string());
            ev.wake_phrase_id = Some(crate::wake_thread::redacted_wake_id(pid).to_string());
            ev.feedback = Some(fb);
            ev.adapt_pos = Some(snap.adapt_pos);
            ev.adapt_fp = Some(snap.adapt_fp);
            ev.adapt_max_neg_margin = snap.adapt_max_neg_margin;
            this.quack.push_wake_telemetry_async(ev);
        };
        if explicit_false_wake {
            if completed_turns > 0 {
                // Never positively reinforce an explicit "False wake" tap even if a confirmed turn
                // raced ahead of the UI hiding the button.
                log::info!(
                    target: "quack::wake",
                    event = "wake_false_wake_tap_ignored_after_confirmed",
                    completed_turns = completed_turns as u64;
                    "ignored stale FalseWake tap after confirmed turn"
                );
                return;
            }
            if let Some(h) = handle {
                h.mark_wake_rejected_fp();
            }
            record_feedback(self, &phrase_id, quack_agent::trace::WakeFeedbackKind::RejectedFp);
            self.d
                .mic
                .push_wake_feedback(wakeword::WakeFeedback::RejectedFalseWake { phrase_id });
            return;
        }
        if completed_turns > 0 {
            // Once a multi-turn session completes at least one confirmed addressed turn, emit
            // `Confirmed` on normal end/stop/idle (never `RejectedFalseWake`).
            record_feedback(self, &phrase_id, quack_agent::trace::WakeFeedbackKind::Confirmed);
            self.d
                .mic
                .push_wake_feedback(wakeword::WakeFeedback::Confirmed { phrase_id });
            return;
        }
        // INVARIANT: only the false-alarm button teaches a display that a call was wrong. Silence, a
        // quick stop and a side-talk verdict also follow real calls: logged, never learned.
        if dead_air_retract {
            if let Some(h) = handle {
                h.mark_wake_dead_air();
            }
            record_feedback(self, &phrase_id, quack_agent::trace::WakeFeedbackKind::DeadAir);
            return;
        }
        if immediate_stop {
            if let Some(h) = handle {
                h.mark_wake_stopped();
            }
            record_feedback(self, &phrase_id, quack_agent::trace::WakeFeedbackKind::Stopped);
            return;
        }
        match outcome {
            1 => {
                record_feedback(self, &phrase_id, quack_agent::trace::WakeFeedbackKind::Confirmed);
                self.d
                    .mic
                    .push_wake_feedback(wakeword::WakeFeedback::Confirmed { phrase_id });
            }
            2 => record_feedback(self, &phrase_id, quack_agent::trace::WakeFeedbackKind::RejectedFp),
            _ => {}
        }
    }

    /// Settle or clear pending `WhisperWake` feedback whenever an active live voice handle is
    /// replaced or torn down outside normal session completion (e.g. wedged-resume recovery,
    /// `pcm24k_zero_dropout` recovery, or thinking-stall recovery).
    ///
    /// If the superseded handle already completed at least one confirmed addressed turn, flush
    /// `Confirmed` immediately; otherwise clear `active_wake_phrase_id` so a fresh recovery handle
    /// (`completed_confirmed_turns == 0`) that later exits via `not_addressed` or dead air can
    /// NEVER retract an earlier real wake as `RejectedFalseWake`.
    fn settle_wake_feedback_before_handle_replace(
        &mut self,
        handle: Option<&crate::quack_bridge::LiveVoiceTurnHandle>,
        now: Instant,
    ) {
        let confirmed = handle.is_some_and(|h| {
            h.completed_confirmed_turns() > 0 || h.wake_outcome() == 1
        });
        if confirmed {
            self.emit_wake_feedback_for_session(handle, false, false, false, now);
        } else {
            self.discard_dev_wake_capture();
            self.active_wake_phrase_id = None;
            self.active_wake_started_at = None;
            self.sync_false_wake_shown();
        }
    }

    fn clear_wake_connect_grace(&mut self) {
        self.wake_voice_started_at = None;
        self.wake_voice_connected_at = None;
        self.wake_connect_grace_logged = false;
    }

    fn begin_wake_connect_grace(&mut self, now: Instant) {
        self.wake_voice_started_at = Some(now);
        self.wake_voice_connected_at = None;
        self.wake_connect_grace_logged = false;
    }

    fn observe_wake_voice_connected(&mut self, now: Instant) {
        if self.wake_voice_connected_at.is_none()
            && self
                .quack_voice
                .as_ref()
                .is_some_and(crate::quack_bridge::LiveVoiceTurnHandle::is_connected)
        {
            self.wake_voice_connected_at = Some(now);
        }
    }

    /// Defers `quack_wake_no_speech_retract` during a slow initial voice connection ONLY while:
    /// 1. Local neural VAD confirmed sustained speech (`>= 120 ms`),
    /// 2. The transport is still connecting or connected `< 2 s` ago, and
    /// 3. Less than `8 s` has elapsed since the turn started.
    fn should_defer_wake_connect_grace(&mut self, now: Instant) -> bool {
        if !self.duplex.is_wake_no_speech_expired(now) {
            return false;
        }
        let Some(handle) = self.quack_voice.as_ref() else {
            return false;
        };
        if !self.listening_gate.is_locally_confirmed() {
            return false;
        }
        let Some(started_at) = self.wake_voice_started_at else {
            return false;
        };
        let elapsed = now.saturating_duration_since(started_at);
        if elapsed >= WAKE_CONNECT_GRACE_CEILING {
            return false;
        }
        let within_connect_window = !handle.is_connected()
            || self.wake_voice_connected_at.is_some_and(|connected_at| {
                now.saturating_duration_since(connected_at) < WAKE_CONNECT_GRACE_POST_CONNECT
            });
        if !within_connect_window {
            return false;
        }
        if !self.wake_connect_grace_logged {
            self.wake_connect_grace_logged = true;
            log::info!(
                event = "quack_wake_connect_grace_active",
                elapsed_ms = elapsed.as_millis() as u64;
                "Deferring wake no-speech retract while slow voice connection settles"
            );
        }
        true
    }

    /// Back to waiting for the wake word.
    fn go_idle(&mut self) {
        self.mic_pause_started_at = None;
        self.thinking_started_at = None;
        self.pending_thinking = None;
        self.media_ended_at = None;
        self.silent_ack_guard.clear();
        self.local_eos_grace.clear();
        self.clear_wake_connect_grace();
        self.wedged_resume_retried = false;
        self.pcm24k_dropout_retried = false;
        self.wedged_retry_audio.clear();
        self.active_wake_phrase_id = None;
        self.active_wake_started_at = None;
        self.last_wake_detection = None;
        self.last_wake_mode = None;
        self.mic_idle();
        self.d.mic.request_reset();
        self.vad.reset();
        self.listening_gate.reset();
        self.clear_followup_preroll();
        self.wave.clear();
        let p = self.idle_phase();
        self.set_phase(p);
        self.ring_due();
    }

    fn record_wedged_retry_frame(&mut self, frame: &CaptureFrame) {
        if self.wedged_retry_audio.len() >= WEDGED_RETRY_AUDIO_MAX_FRAMES {
            self.wedged_retry_audio.pop_front();
        }
        self.wedged_retry_audio.push_back(frame.clone());
    }

    /// Transparently recover a wedged resumed Gemini Live session after confirmed speech got
    /// zero server events: clears the stale `ResumeToken`, closes the wedged handle quietly,
    /// reconnects fresh without dropping `phase -> home`, and replays the buffered speech.
    fn recover_wedged_resumed_session(&mut self) {
        self.wedged_resume_retried = true;
        if let Some(handle) = self.quack_voice.take() {
            self.settle_wake_feedback_before_handle_replace(Some(&handle), Instant::now());
            handle.finish_idle_with_speech_seen(&self.quack, true);
        } else {
            self.settle_wake_feedback_before_handle_replace(None, Instant::now());
        }
        self.quack.runtime().ctx.clear_resume_token();
        let replay: Vec<CaptureFrame> = self.wedged_retry_audio.drain(..).collect();
        let wake_hint = self.last_wake_language_hint.clone();
        match self.quack.start_live_voice_turn_with_wake(
            self.d.player.clone(),
            self.core_tx.clone(),
            self.d.ui.clone(),
            wake_hint,
            self.last_wake_detection.clone(),
            self.last_wake_mode,
        ) {
            Ok(handle) => {
                handle.enable_silent_ack_local_vad_gate();
                let replayed = handle.push_recovery_replay(&replay);
                let started_at = Instant::now();
                self.barge_in_vad_epoch = handle.current_barge_in_vad_epoch();
                self.quack_voice = Some(handle);
                self.begin_wake_connect_grace(started_at);
                self.mic_pause_started_at = None;
                self.pending_thinking = None;
                self.media_ended_at = None;
                self.duplex.start_listening_for(started_at, false);
                self.reset_vad_for_listening();
                self.listening_gate.reset();
                if replayed > 0 {
                    let _ = self.listening_gate.mark_speech_seen(false);
                }
                self.clear_followup_preroll();
                self.set_mic_stream();
                self.sync_mic_guards();
                self.set_phase(Phase::Listening);
                log::info!(
                    event = "quack_voice_resumed_session_recovered",
                    replayed_frames = replayed as u64;
                    "Transparently recovered wedged resumed Gemini Live session on fresh connection (replayed {} frames)",
                    replayed
                );
            }
            Err(err) => {
                log::warn!(
                    event = "quack_voice_resumed_session_recovery_failed",
                    error = err.as_str();
                    "Wedged resumed session fresh reconnect failed ({err}); returning to idle"
                );
                self.duplex.reset_idle();
                self.go_idle();
            }
        }
    }

    /// Read-only snapshot of Core's voice phase, idle screen state, and active media view
    /// for Lane D UI integration.
    pub fn state_snapshot(&self) -> CoreState {
        CoreState {
            phase: self.phase,
            voice_session_live: self.quack_voice.is_some(),
            idle_screen: self.idle_sm.state(),
            full_screen_clock: self.idle_sm.is_full_screen_clock(),
            active_media: self.active_media_view(),
        }
    }

    pub fn idle_screen_state(&self) -> IdleScreenState {
        self.idle_sm.state()
    }

    pub fn set_idle_policy(&mut self, policy: IdlePolicy) {
        self.idle_sm.set_policy(policy);
    }

    /// Attach a Lane D UI observer callback fired whenever [`IdleReturnStateMachine`] transitions.
    pub fn set_idle_state_hook(
        &mut self,
        hook: Arc<dyn Fn(&CoreState, &IdleTransition) + Send + Sync>,
    ) {
        self.idle_state_hook = Some(hook);
    }

    /// Notify presence detection (mmWave / ultrasonic / radar): wakes `full_screen_clock -> home`
    /// and resets idle countdowns.
    pub fn on_presence_wake(&mut self) -> IdleTransition {
        let tr = self
            .idle_sm
            .on_activity(Instant::now(), IdleWakeSource::Presence);
        self.apply_idle_transition(tr);
        tr
    }

    /// Notify touch activity: wakes `full_screen_clock -> home` and resets idle countdowns.
    pub fn on_touch_activity(&mut self) -> IdleTransition {
        let tr = self
            .idle_sm
            .on_activity(Instant::now(), IdleWakeSource::Touch);
        self.apply_idle_transition(tr);
        tr
    }

    #[cfg(feature = "qa")]
    pub fn speaking_barge_in_streak_ms(&self) -> u32 {
        self.vad.barge_in_speech_ms()
    }

    /// Currently actively playing media view (`None` when media is paused, browsing, stopped,
    /// or YouTube is playing in audio-only background mode).
    pub fn active_media_view(&self) -> Option<ActiveMediaView> {
        let yt = self.quack.runtime().ctx.youtube.playback_state();
        use quack_agent::youtube::YouTubeStatus;

        #[cfg(feature = "qa")]
        let qa_playing = yt.status != YouTubeStatus::Paused
            && crate::ui::webview::qa_youtube_active();
        #[cfg(not(feature = "qa"))]
        let qa_playing = false;
        if !yt.audio_only && (matches!(yt.status, YouTubeStatus::Playing) || qa_playing) {
            return Some(ActiveMediaView::YouTube);
        }
        let music = self.quack.runtime().ctx.music.now_playing();
        if music.playing && !music.paused {
            return Some(ActiveMediaView::Music);
        }
        if self.airplay_mirror_session.is_none()
            && (self.now_playing.as_ref().is_some_and(|n| n.playing)
                || self.d.music.as_ref().is_some_and(|m| m.playing()))
        {
            return Some(ActiveMediaView::AirPlay);
        }
        if self
            .quack
            .runtime()
            .ctx
            .sounds
            .active()
            .is_some_and(|s| s.playing && !s.audio_stopped)
            || self.duplex.is_media_playing()
        {
            return Some(ActiveMediaView::SoundPack);
        }
        None
    }

    /// Evaluate the unified idle return-to-home / return-to-media / full-screen-clock state
    /// machine at timestamp `now` and apply any resulting `active_app` / hook transitions.
    pub fn step_idle_state_at(&mut self, now: Instant) -> IdleTransition {
        let settings = self.quack.runtime().ctx.settings.get();
        let cameras_open = self.quack.runtime().ctx.cameras.lock().unwrap().is_open();
        let active_app = if cameras_open {
            "cameras".to_string()
        } else {
            settings.active_app
        };
        let photo_screensaver_active = !cameras_open && active_app == "photos";
        let overlay_active = self.phase == Phase::Error
            || self.airplay_mirror_session.is_some()
            || self.quack.runtime().ctx.canvas.is_active()
            || (active_app == "sounds" && self.quack.runtime().ctx.sounds.active().is_some());
        let obs = IdleObservation {
            active_app,
            voice_active: self.phase.in_conversation()
                || self.quack_voice.is_some()
                || self.phase == Phase::Ringing,
            overlay_active,
            active_media: self.active_media_view(),
            photo_screensaver_active,
        };
        let tr = self.idle_sm.evaluate(now, &obs);
        self.apply_idle_transition(tr);
        tr
    }

    fn apply_idle_transition(&mut self, tr: IdleTransition) {
        match tr {
            IdleTransition::None => return,
            IdleTransition::ReturnToHome => {
                let was_cameras = {
                    let mut cams = self.quack.runtime().ctx.cameras.lock().unwrap();
                    let open = cams.is_open();
                    if open {
                        cams.close();
                    }
                    open
                };
                let _ = self.quack.runtime().ctx.settings.set_active_app("clock");
                self.ui(UiCommand::ClockStandby(false));
                self.quack.mark_ui_dirty();
                log::info!(
                    event = "core_idle_return_home",
                    was_cameras = was_cameras;
                    "Idle with no active media playing: returning screen to home"
                );
            }
            IdleTransition::ReturnToMedia(media) => {
                let _ = self
                    .quack
                    .runtime()
                    .ctx
                    .settings
                    .set_active_app(media.app_id());
                self.quack.mark_ui_dirty();
                log::info!(
                    event = "core_idle_return_media",
                    media = media.app_id();
                    "Returning screen to active playing media view ({})",
                    media.app_id()
                );
            }
            IdleTransition::EnterFullScreenClock => {
                self.ui(UiCommand::ClockStandby(true));
                self.quack.mark_ui_dirty();
                log::info!(
                    event = "core_enter_full_screen_clock";
                    "Secondary home inactivity elapsed: entering full_screen_clock"
                );
            }
            IdleTransition::WakeFromFullScreenClock => {
                self.ui(UiCommand::ClockStandby(false));
                self.quack.mark_ui_dirty();
                log::info!(
                    event = "core_wake_full_screen_clock";
                    "Waking from full_screen_clock back to home"
                );
            }
        }
        if let Some(hook) = self.idle_state_hook.as_ref() {
            let snap = self.state_snapshot();
            hook(&snap, &tr);
        }
    }

    fn flush_followup_preroll(&mut self, locally_confirmed: bool) -> usize {
        let keep = followup_frames(
            self.followup_preroll.iter().map(|(_, voiced)| *voiced),
            locally_confirmed,
        );
        let skip = self.followup_preroll.len().saturating_sub(keep);
        let frames: Vec<CaptureFrame> = self.followup_preroll
            .drain(..)
            .skip(skip)
            .map(|(frame, _)| frame)
            .collect();
        if let Some(handle) = self.quack_voice.as_ref() {
            for pre in &frames {
                handle.push_capture_frame(pre, true);
            }
            for pre in &frames {
                self.record_wedged_retry_frame(pre);
            }
            let _ = self.listening_gate.mark_speech_seen(locally_confirmed);
            return frames.len();
        }
        0
    }

    fn is_aec_converged(&self) -> bool {
        if !self.cfg.aec_enabled {
            return true;
        }
        let Some(audio) = self.d.audio.as_ref() else {
            return true;
        };
        audio
            .try_lock()
            .ok()
            .and_then(|guard| guard.as_ref().map(audio::Audio::is_aec_converged))
            .unwrap_or(false)
    }

    fn wake_chime_decision(&self, trigger: VoiceTrigger) -> (bool, &'static str) {
        if self.dnd() {
            return (false, "dnd");
        }
        if self.night() {
            return (false, "sleep");
        }
        match trigger {
            VoiceTrigger::Talk => (true, "talk"),
            VoiceTrigger::Wake => {
                if !self.cfg.wake_chime || !self.quack.wake_chime() {
                    (false, "disabled")
                } else if !self.is_aec_converged() {
                    // Hold hands-free wake chime until WebRTC AEC3 converges (~1.35 s playback)
                    // so cold-AEC3 echo clamping (-14..-30 dB) never erases early post-wake speech.
                    (false, "aec_cold")
                } else {
                    (true, "enabled")
                }
            }
            #[cfg(feature = "qa")]
            VoiceTrigger::ScriptedQa => (false, "scripted_qa"),
        }
    }

    fn maybe_play_wake_chime(&mut self, trigger: VoiceTrigger, context: &'static str) -> bool {
        let (play, reason) = self.wake_chime_decision(trigger);
        if play {
            self.cue("wake");
            if let Some(handle) = &self.quack_voice {
                handle.record_voice_cue(VoiceCue::Wake);
            }
        }
        log::info!(
            event = "wake_chime",
            played = play,
            trigger = trigger.name(),
            context = context,
            reason = reason;
            "wake chime {} (trigger={}, context={}, reason={})",
            if play { "played" } else { "suppressed" },
            trigger.name(),
            context,
            reason
        );
        play
    }

    #[cfg(feature = "qa")]
    fn start_scripted_qa_voice(
        &mut self,
        session: Arc<crate::quack_qa::ScriptedVoice>,
        clear_tap: bool,
    ) -> Result<(), String> {
        if !self.d.player.is_silent_tap() {
            return Err("scripted voice requires silent audio output".into());
        }
        if self.phase.in_conversation() || self.quack_voice.is_some() || self.quack.is_voice_speaking() {
            return Err("voice session already active".into());
        }
        let tracker = Arc::clone(&self.quack.runtime().ctx.wake_arbitration);
        let admission = tracker.try_begin_local().ok_or("paired device owns this voice turn")?;
        if self.phase == Phase::Ringing {
            self.stop_bell();
        }
        if clear_tap {
            self.d.player.clear_tap();
        }

        // Admit the scripted transport and start its turn in one core event. The physical
        // microphone stays subject to set_mic_stream's hardware switch guard.
        self.quack.inject_qa_voice(session);
        self.start_admitted_conversation(admission, VoiceTrigger::ScriptedQa, None, None);
        self.quack_voice
            .as_ref()
            .map(|_| ())
            .ok_or_else(|| "could not start scripted voice".into())
    }

    /// Optional feedback always yields to other playback, including replies queued between ticks.
    fn play_voice_feedback(&mut self, cue: VoiceCue) -> Option<SourceId> {
        let settings = self.quack.runtime().ctx.settings.get();
        let (name, clip, enabled) = match cue {
            VoiceCue::Wake => unreachable!("wake uses its own admission policy"),
            VoiceCue::Thinking => ("thinking", &self.cues.thinking, settings.thinking_chime),
            VoiceCue::ConversationEnd => (
                "conversation_end",
                &self.cues.conversation_end,
                settings.conversation_end_chime,
            ),
        };
        let mut source = None;
        let reason = if !enabled {
            "disabled"
        } else if self.dnd()
            || self.night()
            || self.d.player.is_speaker_muted()
            || self.d.player.volume() == 0.0
        {
            "quiet"
        } else if self.external_media_playing()
            || self.quack.game_audio_active()
            || self.duplex.is_media_playing()
            || self.quack.is_voice_audio_playing()
        {
            "playback"
        } else if cue == VoiceCue::Thinking && (!self.cfg.aec_enabled || !self.is_aec_converged()) {
            "aec_unavailable"
        } else if let Some(id) = self
            .d
            .player
            .play_if_idle(&clip.with_max_duration(Duration::from_millis(300)))
        {
            self.summary.cues.push(name);
            if let Some(handle) = &self.quack_voice {
                handle.record_voice_cue(cue);
            }
            self.feedback_playback = Some((id, name));
            source = Some(id);
            "queued"
        } else {
            "busy"
        };
        Self::log_feedback(name, reason, source);
        source
    }

    fn log_feedback(name: &str, reason: &str, source: Option<SourceId>) {
        log::info!(
            event = "voice_feedback", cue = name, reason = reason, queued = source.is_some(),
            source = source.map(|id| id.0);
            "Voice feedback {name}: {reason}"
        );
    }

    /// A local speech detection can extend listening without ever becoming a
    /// question. Only signal closure once that extension has expired in silence.
    fn chime_on_followup_timeout(&mut self) {
        let Some(handle) = self.quack_voice.as_ref() else {
            return;
        };
        let heard_speech =
            self.listening_gate.is_speech_seen() || self.duplex.is_followup_speech_confirmed();
        let quiet_again = self.listening_gate.is_locally_confirmed()
            && !self.listening_gate.is_pause_held()
            && self
                .listening_gate
                .trailing_nonspeech_after_speech()
                .is_some_and(|n| n >= LOCAL_VAD_COMMIT_UNVOICED_FRAMES);
        let reason = if !self.duplex.is_followup() || handle.completed_confirmed_turns() == 0 {
            "no_completed_turn"
        } else if self.duplex.is_mic_paused() {
            "mic_paused"
        } else if handle.has_wedged_resume_evidence() || handle.is_tool_in_flight() {
            "pending_reply"
        } else if self.vad.followup_candidate() || (heard_speech && !quiet_again) {
            "speech"
        } else {
            self.play_voice_feedback(VoiceCue::ConversationEnd);
            return;
        };
        Self::log_feedback("conversation_end", reason, None);
    }

    fn stop_thinking_chime(&mut self, reason: &'static str) {
        if self.thinking_chime_due.take().is_some_and(|c| !c.repeat) {
            Self::log_feedback("thinking", reason, None);
        }
        if let Some(id) = self.thinking_chime_source.take() {
            self.d.player.stop(id);
        }
    }

    fn tick_thinking_chime(&mut self, now: Instant) {
        let Some(chime) = self.thinking_chime_due.as_mut() else {
            return;
        };
        if now < chime.due {
            return;
        }
        let Some(handle) = self.quack_voice.as_ref() else {
            self.stop_thinking_chime("no_session");
            return;
        };
        if self.phase != Phase::Thinking
            || self.duplex.is_mic_paused()
            || handle.is_silent_ack_closing()
            || handle.is_silent_ack_closed()
        {
            self.stop_thinking_chime("inactive");
            return;
        }
        if !handle.awaiting_reply() {
            // A provisional server endpoint can precede both local confirmation
            // and the transcript. Stay silent until confirmed in this same phase.
            chime.defer(now + Duration::from_millis(100), "unconfirmed");
            return;
        }
        if self.vad.followup_candidate() {
            self.stop_thinking_chime("speech");
            return;
        }
        let repeat = chime.repeat;
        self.thinking_chime_due = None;
        if let Some(id) = self.play_voice_feedback(VoiceCue::Thinking) {
            self.thinking_chime_source = Some(id);
            if !repeat {
                self.thinking_chime_due =
                    Some(ThinkingChime::new(now + Duration::from_secs(4), true));
            }
        }
    }

    /// A cue by its name, recorded in the summary.
    fn cue(&mut self, name: &'static str) {
        if let Some(clip) = self.clip(name) {
            self.d.player.play(&clip);
            self.summary.cues.push(name);
        }
    }

    fn clip(&self, name: &str) -> Option<Arc<audio::Clip>> {
        let c = &self.cues;
        Some(
            match name {
                "wake" => &c.wake,
                "error" => &c.error,
                "success" => &c.success,
                "reminder" => &c.reminder,
                "tap" => &c.tap,
                "home" => &c.home,
                "tick" => &c.tick,
                _ => return None,
            }
            .clone(),
        )
    }

    /// Starts a live voice turn, optionally using a language hint from the wake word.
    fn start_conversation(
        &mut self,
        trigger: VoiceTrigger,
        wake_language_hint: Option<String>,
        detection: Option<DetectedWake<'_>>,
    ) {
        if let Some(rejection) =
            self.start_conversation_returning_rejection(trigger, wake_language_hint, detection)
        {
            self.quack.push_wake_telemetry_async(rejection);
        }
    }

    fn start_conversation_returning_rejection(
        &mut self,
        trigger: VoiceTrigger,
        wake_language_hint: Option<String>,
        detection: Option<DetectedWake<'_>>,
    ) -> Option<quack_agent::trace::WakeTelemetryEvent> {
        let tracker = Arc::clone(&self.quack.runtime().ctx.wake_arbitration);
        if trigger == VoiceTrigger::Wake {
            let fl = Arc::clone(&self.quack.runtime().ctx.family_link);
            let (score, margin) = match detection {
                Some(DetectedWake::Model(wake)) => (wake.score, wake.margin()),
                Some(DetectedWake::Legacy(det)) => (det.probability, det.probability - 0.85),
                None => (1.0, 0.25),
            };
            // Use measured pre-AGC wake loudness and ambient floor so the nearer, clearer room wins.
            // If real loudness is unavailable (e.g. synthetic unit tests), keep acoustic terms neutral
            // so a noisier room's floor can never bias the election ahead of detector margin.
            let (pre_agc_rms, snr_db) = match (
                self.d.mic.take_last_wake_utterance_rms_dbfs(),
                self.d.mic.ambient_noise_floor_dbfs(),
            ) {
                (Some(rms), Some(floor)) => (rms.clamp(-60.0, 0.0), (rms - floor).clamp(-10.0, 40.0)),
                (Some(rms), None) => (rms.clamp(-60.0, 0.0), 12.0),
                _ => (-45.0, 12.0),
            };
            let bid = quack_agent::mobile_priority::PeerWakeBid::new(
                fl.unit_id(),
                score,
                margin,
                pre_agc_rms,
                snr_db,
            );
            if !self.quack.block_on(fl.arbitrate_wake_with_peers(&tracker, &bid)) {
                log::info!(event = "peer_wake_yielded", trigger = trigger.name(); "same-home display won wake arbitration");
                let mut event = quack_agent::trace::WakeTelemetryEvent::new("peer_wake_yielded");
                event.wake_mode = Some(trigger.name().to_owned());
                return Some(event);
            }
        }
        let admission = if trigger == VoiceTrigger::Talk {
            tracker.try_begin_local_for_tap()
        } else {
            tracker.try_begin_local()
        };
        let Some(admission) = admission else {
            log::info!(event = "voice_claim_suppressed", trigger = trigger.name(); "paired device owns this voice turn");
            let mut event = quack_agent::trace::WakeTelemetryEvent::new("voice_claim_suppressed");
            event.wake_mode = Some(trigger.name().to_owned());
            return Some(event);
        };
        self.start_admitted_conversation(admission, trigger, wake_language_hint, detection);
        None
    }

    fn start_admitted_conversation(
        &mut self,
        _admission: quack_agent::mobile_priority::LocalVoiceAdmission<'_>,
        trigger: VoiceTrigger,
        wake_language_hint: Option<String>,
        detection: Option<DetectedWake<'_>>,
    ) {
        let cold_wake = !self.phase.in_conversation();
        let wake_mode = if cold_wake { "wake" } else { "stream" };
        if self.phase == Phase::Ringing {
            self.stop_bell();
        }
        match detection {
            Some(DetectedWake::Model(wake)) => {
                self.active_wake_phrase_id = (wake.engine == wakeword::WakeEngineKind::WhisperWake)
                    .then(|| wake.id.clone());
                self.active_wake_started_at = Some(Instant::now());
                self.last_wake_detection = Some(wake.clone());
                self.last_wake_mode = Some(wake_mode);
                if cold_wake {
                    self.begin_dev_wake_capture(
                        crate::wake_thread::redacted_wake_id(&wake.id),
                        wake.engine.as_str(),
                        wake.score,
                        wake.threshold,
                    );
                }
            }
            Some(DetectedWake::Legacy(wake)) => {
                self.active_wake_phrase_id = None;
                self.active_wake_started_at = Some(Instant::now());
                self.last_wake_detection = None;
                self.last_wake_mode = Some(wake_mode);
                self.begin_dev_wake_capture(
                    crate::wake_thread::redacted_wake_id(&wake.name),
                    "mww",
                    wake.probability,
                    0.85,
                );
            }
            None if trigger != VoiceTrigger::Wake => {
                self.active_wake_phrase_id = None;
                self.active_wake_started_at = None;
                self.last_wake_detection = None;
                self.last_wake_mode = Some(trigger.name());
            }
            None => {
                self.last_wake_mode.get_or_insert("wake");
            }
        }
        let tr = self
            .idle_sm
            .on_activity(Instant::now(), IdleWakeSource::Voice);
        self.apply_idle_transition(tr);
        if let Some((provider, reason)) = self.quack.voice_config_diagnostic() {
            let notice = self.quack.voice_api_key_setup_notice();
            log::warn!(
                event = "quack_voice_not_configured",
                trigger = trigger.name(),
                provider = provider.as_str(),
                reason = reason.as_str();
                "Project Quack voice not configured (provider={provider}): {reason}"
            );
            self.ui(UiCommand::PackReady(notice));
            return;
        }
        // Start a fresh conversation history session on every distinct wake-word or Talk
        // activation instead of coalescing separate wakes within 10 minutes.
        crate::history::notify_wake_activation();
        self.last_wake_language_hint = wake_language_hint.clone();
        self.wedged_resume_retried = false;
        self.pcm24k_dropout_retried = false;
        self.wedged_retry_audio.clear();
        if let Some(sid) = self.duplex.active_sound() {
            self.d.player.stop(sid);
            self.quack.runtime().ctx.sounds.stop_audio();
            self.quack.mark_ui_dirty();
        }
        if let Some(prev) = self.quack_voice.take() {
            self.clear_wake_connect_grace();
            prev.cancel(&self.quack);
        }
        let wake_chime_played = self.maybe_play_wake_chime(trigger, "start");
        match self.quack.start_live_voice_turn_with_wake(
            self.d.player.clone(),
            self.core_tx.clone(),
            self.d.ui.clone(),
            wake_language_hint.clone(),
            self.last_wake_detection.clone(),
            self.last_wake_mode,
        ) {
            Ok(handle) => {
                if wake_chime_played {
                    handle.record_voice_cue(VoiceCue::Wake);
                }
                handle.enable_silent_ack_local_vad_gate();
                let started_at = Instant::now();
                self.barge_in_vad_epoch = handle.current_barge_in_vad_epoch();
                self.quack_voice = Some(handle);
                self.begin_wake_connect_grace(started_at);
                self.mic_pause_started_at = None;
                self.pending_thinking = None;
                self.media_ended_at = None;
                self.silent_ack_guard.clear();
                self.local_eos_grace.clear();
                self.duplex
                    .start_listening_for(started_at, trigger == VoiceTrigger::Wake);
                self.reset_vad_for_listening();
                self.listening_gate.reset();
                self.clear_followup_preroll();
                self.set_mic_stream();
                self.wave.clear();
                self.set_phase(Phase::Listening);
                if wake_chime_played && trigger == VoiceTrigger::Wake {
                    self.listening_gate.arm_wake_chime_warmup();
                }
                log::info!(
                    event = "quack_voice_start",
                    trigger = trigger.name(),
                    wake_chime_played = wake_chime_played,
                    wake_lang = wake_language_hint.as_deref().unwrap_or("");
                    "Project Quack direct voice turn started ({}, wake_lang={:?}, wake_chime={})",
                    trigger.name(),
                    wake_language_hint,
                    wake_chime_played
                );
            }
            Err(e) => {
                self.duplex.reset_idle();
                self.vad.reset();
                self.listening_gate.reset();
                log::warn!(event = "quack_voice_start_error", error = e.as_str(); "Project Quack direct voice unavailable: {e}");
                self.cue("error");
                self.set_phase(Phase::Error);
                if let Some(notice) = voice_start_error_notice(&e) {
                    self.ui(UiCommand::PackReady(notice));
                }
            }
        }
    }

    fn external_media_playing(&self) -> bool {
        if self.external_media_playing
            || self.now_playing.as_ref().is_some_and(|n| n.playing)
            || self.d.music.as_ref().is_some_and(|m| m.playing())
        {
            return true;
        }
        let music = self.quack.runtime().ctx.music.now_playing();
        if music.playing && !music.paused {
            return true;
        }
        let yt = self.quack.runtime().ctx.youtube.playback_state();
        matches!(yt.status, quack_agent::youtube::YouTubeStatus::Playing)
    }

    /// The local stop-word detector runs while a timer/alarm rings, a Sound Pack clip plays,
    /// or Music/AirPlay/YouTube is playing (strictly gated on active AEC3 and unmuted mic).
    fn stop_wanted(&self, p: Phase) -> bool {
        if !self.cfg.stop_word_enabled {
            return false;
        }
        if p == Phase::Ringing || self.duplex.is_media_playing() {
            return true;
        }
        self.cfg.aec_enabled
            && !self.mic_muted
            && !self.mic_switch_off
            && !p.in_conversation()
            && self.external_media_playing()
            && self.external_media_stop_past_grace()
    }

    /// The local `"Snooze"` quick-phrase detector runs strictly during `Phase::Ringing`.
    fn snooze_wanted(&self, p: Phase) -> bool {
        self.cfg.snooze_word_enabled && p == Phase::Ringing
    }

    fn on_reflex_command(&mut self, det: wakeword::ReflexCommandDetection, context_epoch: u64) {
        self.sync_mic_guards();
        let (_, active_mask, _) = self.reflex_context(self.phase);
        if context_epoch == 0
            || context_epoch != self.reflex_context_epoch
            || !active_mask.contains_kind(det.kind)
        {
            log::debug!(
                event = "reflex_command_stale_dropped",
                command = det.kind.as_str(),
                got_epoch = context_epoch,
                cur_epoch = self.reflex_context_epoch;
                "dropped stale .qcmd {} (epoch {} != {})",
                det.kind.as_str(),
                context_epoch,
                self.reflex_context_epoch
            );
            return;
        }
        match det.kind {
            wakeword::ReflexCommandKind::Stop => self.on_stop_word(wakeword::Detection {
                name: det.id,
                probability: det.score,
                at: det.at,
                at_samples: det.at_samples,
            }),
            wakeword::ReflexCommandKind::Snooze => self.on_snooze_word(wakeword::Detection {
                name: det.id,
                probability: det.score,
                at: det.at,
                at_samples: det.at_samples,
            }),
            wakeword::ReflexCommandKind::VolUp => {
                self.on_reflex_volume_step(1, &det.id, det.score, det.threshold)
            }
            wakeword::ReflexCommandKind::VolDown => {
                self.on_reflex_volume_step(-1, &det.id, det.score, det.threshold)
            }
        }
    }

    fn on_reflex_volume_step(&mut self, dir: i8, id: &str, score: f32, threshold: f32) {
        let (_, active_mask, _) = self.reflex_context(self.phase);
        if dir == 0
            || self.phase == Phase::Ringing
            || !active_mask.contains(wakeword::ReflexCommandMask::VOLUME)
        {
            return;
        }
        let step_dir = if dir > 0 { 1 } else { -1 };
        let safe_id = wakeword::redacted_qcmd_id(id);
        log::info!(
            event = "reflex_volume_step",
            id = safe_id,
            dir = step_dir as i64,
            score = score as f64,
            threshold = threshold as f64;
            "offline volume reflex {} (dir={:+}, score={:.3}, thr={:.3})",
            safe_id,
            step_dir,
            score,
            threshold
        );
        self.on_volume(VolumeRequest::Step {
            dir: step_dir,
            repeat: false,
        });
    }

    fn on_turn_probe_verdict(&mut self, seq: u64, verdict: wakeword::TurnProbeVerdict) {
        if self.phase != Phase::Listening {
            return;
        }
        if self.listening_gate.apply_turn_probe_verdict(seq, verdict) {
            if let Some(handle) = self.quack_voice.as_ref() {
                handle.clear_local_vad_eos();
            }
            log::info!(
                event = "quack_qturn_hold",
                seq = seq,
                p_incomplete = verdict.p_incomplete as f64,
                p_complete = verdict.p_complete as f64,
                max_hold_ms = verdict.max_hold_ms as u64;
                "qturn engaged mid-thought pause hold (seq={seq}, p_inc={:.2}, p_comp={:.2}, cap={}ms)",
                verdict.p_incomplete,
                verdict.p_complete,
                verdict.max_hold_ms
            );
        }
    }

    fn on_snooze(&mut self) {
        if self.phase == Phase::Ringing {
            let name = self
                .ringing
                .first()
                .and_then(|id| self.d.timers.get(id))
                .map(|t| t.label());
            self.stop_bell();
            let id = self.d.timers.start_local(name, 60, now_unix());
            log::info!(event = "timer_snoozed", id = id.as_str(); "one more minute: {id}");
            self.refresh_rows(true);
        }
    }

    fn on_snooze_word(&mut self, d: wakeword::Detection) {
        if !self.snooze_wanted(self.phase) || self.mic_muted || self.mic_switch_off {
            return;
        }
        let safe_word = crate::wake_thread::redacted_wake_id(&d.name);
        log::info!(
            event = "bell_snoozed",
            by = "snooze_word",
            word = safe_word;
            "bell snoozed by voice quick phrase {}", safe_word
        );
        self.on_snooze();
    }

    fn on_stop_word(&mut self, d: wakeword::Detection) {
        if !self.stop_wanted(self.phase) || self.mic_muted || self.mic_switch_off {
            return;
        }
        let safe_word = crate::wake_thread::redacted_wake_id(&d.name);
        if self.phase == Phase::Ringing {
            log::info!(
                event = "bell_stopped",
                by = "stop_word",
                word = safe_word;
                "bell stopped by voice stop word {}", safe_word
            );
            self.stop_bell();
        } else if let Some(sid) = self
            .duplex
            .on_stop_word_during_media(Instant::now(), self.quack_voice.is_some())
        {
            log::info!(
                event = "sound_stopped",
                by = "stop_word",
                word = safe_word,
                source = sid.0;
                "sound pack stopped by voice stop word {}", safe_word
            );
            self.d.player.stop(sid);
            // Atomically fence presentations, stop active sound, and stop any Sound Pack-owned
            // ambient bed under `sound_surface_lock` so neither remix nor concurrent play leaks.
            self.quack.runtime().ctx.stop_sound_for_offline_stop_word();
            self.mic_pause_started_at = None;
            self.vad.reset();
            self.listening_gate.reset();
            if let Some(handle) = self.quack_voice.as_ref() {
                handle.mark_stop_phrase_barge_in();
                self.set_mic_stream();
                self.wave.clear();
                self.set_phase(Phase::Listening);
            } else {
                self.sync_mic_guards();
            }
        } else if self.external_media_playing() && self.external_media_stop_past_grace() {
            log::info!(
                event = "media_stopped",
                by = "stop_word",
                word = safe_word;
                "media playback stopped offline by voice stop word {}", safe_word
            );
            if let Some(m) = self.d.music.as_ref()
                && (m.session() || m.is_mirroring())
            {
                m.drop_session();
            }
            self.cancel_music_sleep_fade();
            self.set_airplay_now_playing(None);
            self.quack.stop_media_offline();
            self.external_media_playing = false;
            self.external_media_started_at = None;
            self.sync_mic_guards();
        }
    }

    fn on_local_barge_in(&mut self, peak_prob: f32, sustained_ms: u32) {
        if !self.cfg.aec_enabled
            || self.mic_muted
            || self.mic_switch_off
            || self.quack_voice.is_none()
        {
            return;
        }
        let Some(sid) = self.duplex.on_media_barge_in(Instant::now()) else {
            return;
        };
        log::info!(
            event = "sound_stopped",
            by = "local_vad_barge_in",
            source = sid.0,
            peak_prob = peak_prob as f64,
            sustained_ms = sustained_ms as u64;
            "sound pack stopped by local neural VAD barge-in (prob={peak_prob:.2}, sustained={sustained_ms}ms)"
        );
        self.d.player.stop(sid);
        self.quack.runtime().ctx.sounds.stop_audio();
        self.quack.mark_ui_dirty();
        self.mic_pause_started_at = None;
        self.silent_ack_guard.clear();
        self.local_eos_grace.clear();
        self.vad.reset();
        self.listening_gate.reset();
        self.set_mic_stream();
        self.wave.clear();
        self.set_phase(Phase::Listening);
        let _ = self.listening_gate.mark_speech_seen(true);
        // Switch to listening before recording trace persistence, and run inside the shared
        // Tokio runtime so JSONL fsync never stalls the Core event loop.
        let _ = self.quack.record_sound_pack_local_vad_barge_in_async();
    }

    fn on_wake(&mut self, d: wakeword::Detection) {
        let safe_name = crate::wake_thread::redacted_wake_id(&d.name);
        log::info!(event = "wake_word", name = safe_name, probability = d.probability as f64, at_s = d.at.as_secs_f64(); "wake word {} ({:.3})", safe_name, d.probability);
        if self.mic_muted || self.mic_switch_off {
            log::debug!("wake word {} ignored while microphone muted", safe_name);
            if !self.phase.in_conversation() || self.mic_switch_off {
                self.mic_idle();
                self.d.mic.request_reset();
            }
            return;
        }
        if matches!(self.phase, Phase::Home | Phase::Offline | Phase::Error)
            && self.should_reject_wake_in_media_grace(d.probability, 0.85)
        {
            log::info!(
                event = "wake_word_rejected_media_grace",
                id = safe_name,
                score = d.probability as f64,
                threshold = 0.85f64;
                "wake word {} rejected inside {} ms external-media AEC3 grace (score={:.3}, thr=0.850)",
                safe_name,
                EXTERNAL_MEDIA_WAKE_GRACE.as_millis(),
                d.probability
            );
            self.mic_idle();
            self.d.mic.request_reset();
            return;
        }
        match self.phase {
            Phase::Home | Phase::Offline | Phase::Error | Phase::Ringing => {
                self.start_conversation(VoiceTrigger::Wake, None, Some(DetectedWake::Legacy(&d)));
            }
            _ => log::debug!("wake word ignored in {}", self.phase.name()),
        }
        // The wake thread already streams the frames after a detection: back to the detector
        // when no conversation listens to them, unless AEC3 full-duplex is actively streaming
        // mid-turn (`Thinking` / `Speaking`).
        let keep_aec_stream = self.quack_voice.is_some()
            && self.cfg.aec_enabled
            && !self.duplex.is_mic_paused()
            && !self.duplex.is_media_playing()
            && matches!(self.phase, Phase::Thinking | Phase::Speaking);
        if self.phase != Phase::Listening && !keep_aec_stream {
            self.mic_idle();
            self.d.mic.request_reset();
        }
    }

    fn on_quack_wake(&mut self, d: wakeword::WakeDetection) {
        let safe_id = crate::wake_thread::redacted_wake_id(&d.id);
        log::info!(
            event = "wake_word",
            name = safe_id,
            engine = d.engine.as_str(),
            probability = d.score as f64,
            language_hint = d.language_hint.as_deref().unwrap_or(""),
            at_s = d.at.as_secs_f64();
            "wake word {} ({}, score {:.3}, lang={:?})",
            safe_id,
            d.engine.as_str(),
            d.score,
            d.language_hint
        );
        if self.mic_muted || self.mic_switch_off {
            log::debug!("wake word {} ignored while microphone muted", safe_id);
            if !self.phase.in_conversation() || self.mic_switch_off {
                self.mic_idle();
                self.d.mic.request_reset();
            }
            return;
        }
        if matches!(self.phase, Phase::Home | Phase::Offline | Phase::Error)
            && self.should_reject_wake_in_media_grace(d.score, d.threshold)
        {
            log::info!(
                event = "wake_word_rejected_media_grace",
                id = safe_id,
                score = d.score as f64,
                threshold = d.threshold as f64;
                "wake word {} rejected inside {} ms external-media AEC3 grace (score={:.3}, thr={:.3})",
                safe_id,
                EXTERNAL_MEDIA_WAKE_GRACE.as_millis(),
                d.score,
                d.threshold
            );
            self.mic_idle();
            self.d.mic.request_reset();
            return;
        }
        let spoken_languages_count = self
            .quack
            .runtime()
            .ctx
            .locale()
            .normalized()
            .spoken_languages
            .len();
        let wake_language_hint =
            effective_wake_language_hint(&d.id, d.language_hint.as_deref(), spoken_languages_count);
        let wake_telemetry_ev = build_wake_detected_event(&d, safe_id, self.phase);
        let mut wake_rejection_ev = None;
        match self.phase {
            Phase::Home | Phase::Offline | Phase::Error | Phase::Ringing => {
                wake_rejection_ev = self.start_conversation_returning_rejection(
                    VoiceTrigger::Wake,
                    wake_language_hint,
                    Some(DetectedWake::Model(&d)),
                );
            }
            Phase::Listening => {
                if self.quack_voice.is_some() {
                    if let Some(sid) = self.duplex.active_sound() {
                        self.d.player.stop(sid);
                        self.quack.runtime().ctx.sounds.stop_audio();
                        self.quack.mark_ui_dirty();
                    }
                    self.mic_pause_started_at = None;
                    // User spoke the wake word while already in Listening/follow-up state:
                    // unpause mic, refresh dead-air/idle deadline, reset silence gate, and
                    // acknowledge quietly without dropping the warm WebSocket session.
                    let rewake_at = Instant::now();
                    self.begin_wake_connect_grace(rewake_at);
                    self.observe_wake_voice_connected(rewake_at);
                    self.duplex.start_listening_for(rewake_at, true);
                    self.reset_vad_for_listening();
                    self.listening_gate.reset();
                    self.clear_followup_preroll();
                    self.set_mic_stream();
                    self.sync_mic_guards();
                    self.sync_false_wake_shown();
                    if self.maybe_play_wake_chime(VoiceTrigger::Wake, "rewake") {
                        self.listening_gate.arm_wake_chime_warmup();
                    }
                } else {
                    wake_rejection_ev = self.start_conversation_returning_rejection(
                        VoiceTrigger::Wake,
                        wake_language_hint,
                        Some(DetectedWake::Model(&d)),
                    );
                }
            }
            // A Sound Pack can be displayed as Speaking. Its wake policy belongs
            // to the media owner, independent of the visual phase.
            Phase::Thinking | Phase::Speaking
                if self.quack_voice.is_some() && self.duplex.is_media_playing() =>
            {
                if let Some(sid) = self.duplex.on_media_barge_in(Instant::now()) {
                    self.d.player.stop(sid);
                }
                self.quack.runtime().ctx.sounds.stop_audio();
                self.quack.mark_ui_dirty();
                self.mic_pause_started_at = None;
                self.vad.reset();
                self.listening_gate.reset();
                self.clear_followup_preroll();
                self.wave.clear();
                self.set_mic_stream();
                self.sync_mic_guards();
                self.set_phase(Phase::Listening);
                if self.maybe_play_wake_chime(VoiceTrigger::Wake, "media_barge_in") {
                    self.listening_gate.arm_wake_chime_warmup();
                }
            }
            Phase::Thinking if self.quack_voice.is_some() => {
                // Active Thinking turn is already in flight (< 1 s to reply): ignore wake word
                // detections so stale/echo triggers never destroy the live WebSocket session.
                log::debug!(
                    "wake word {} ignored during active Thinking turn",
                    d.id
                );
                if !self.cfg.aec_enabled || self.duplex.is_mic_paused() {
                    self.mic_idle();
                    self.d.mic.request_reset();
                }
                self.quack.push_wake_telemetry_async(wake_telemetry_ev);
                return;
            }
            Phase::Speaking if quack_wake_barge_in_allowed(self.phase, true) => {
                let now = Instant::now();
                if let Some(handle) = self.quack_voice.as_ref() {
                    if !self.duplex.is_wake_barge_in_past_grace(now) {
                        log::debug!(
                            "wake word {} ignored during Speaking onset grace",
                            d.id
                        );
                        if !self.cfg.aec_enabled || self.duplex.is_mic_paused() {
                            if self.duplex.is_media_playing() || !self.duplex.is_mic_paused() {
                                self.mic_idle();
                                self.d.mic.request_reset();
                            } else {
                                self.d.mic.set(MicMode::Off);
                            }
                        }
                        self.quack.push_wake_telemetry_async(wake_telemetry_ev);
                        return;
                    }
                    // In-session wake-word barge-in: flush speaker/sound immediately and resume
                    // Listening on the warm session without tearing down the WebSocket.
                    handle.local_barge_in(&self.quack);
                    self.d.player.stop_all();
                    if let Some(sid) = self.duplex.active_sound() {
                        self.d.player.stop(sid);
                    }
                    self.quack.runtime().ctx.sounds.stop_audio();
                    self.quack.mark_ui_dirty();
                    self.mic_pause_started_at = None;
                    self.duplex.on_interrupted(now);
                    self.vad.reset();
                    self.listening_gate.reset();
                    self.clear_followup_preroll();
                    self.speaking_barge_in_preroll.clear();
                    self.wave.clear();
                    self.set_mic_stream();
                    self.sync_mic_guards();
                    self.set_phase(Phase::Listening);
                    if self.maybe_play_wake_chime(VoiceTrigger::Wake, "speaking_barge_in") {
                        self.listening_gate.arm_wake_chime_warmup();
                    }
                } else {
                    wake_rejection_ev = self.start_conversation_returning_rejection(
                        VoiceTrigger::Wake,
                        wake_language_hint,
                        Some(DetectedWake::Model(&d)),
                    );
                }
            }
            _ => log::debug!("wake word {} ignored in {}", d.id, self.phase.name()),
        }
        let keep_aec_stream = self.quack_voice.is_some()
            && self.cfg.aec_enabled
            && !self.duplex.is_mic_paused()
            && !self.duplex.is_media_playing()
            && matches!(self.phase, Phase::Thinking | Phase::Speaking);
        if self.phase != Phase::Listening && !keep_aec_stream {
            self.mic_idle();
            self.d.mic.request_reset();
        }
        // Switch to listening before recording wake telemetry, preserving detection -> rejection order.
        self.quack.push_wake_telemetry_async(wake_telemetry_ev);
        if let Some(rejection) = wake_rejection_ev {
            self.quack.push_wake_telemetry_async(rejection);
        }
    }

    fn latest_aec_erle_db(&self) -> Option<f32> {
        self.d
            .audio
            .as_ref()
            .and_then(|audio| {
                audio
                    .try_lock()
                    .ok()
                    .and_then(|guard| guard.as_ref().and_then(audio::Audio::latest_aec_erle_db))
            })
            .filter(|v| v.is_finite())
    }

    fn on_mic(&mut self, f: CaptureFrame, wake_preroll: bool) {
        self.on_mic_at(f, wake_preroll, Instant::now());
    }

    fn on_mic_at(&mut self, f: CaptureFrame, wake_preroll: bool, now: Instant) {
        if self.quack_voice.is_none() {
            return;
        }
        if !self.duplex.can_stream_mic_at(now, self.cfg.aec_enabled) {
            let muted_post_sound_followup = self.cfg.aec_enabled
                && !self.duplex.is_mic_paused()
                && self.phase == Phase::Listening
                && self.duplex.is_followup()
                && self.duplex.is_media_origin_followup()
                && !self.duplex.is_followup_speech_confirmed()
                && !wake_preroll;
            if muted_post_sound_followup {
                let vad_rms = self.d.player.vad_output_rms_dbfs();
                let voice_audible = self.d.player.voice_output_rms_dbfs() > -40.0;
                if vad_rms <= -55.0 && !voice_audible {
                    while self.followup_preroll.len() >= MUTED_FOLLOWUP_TAIL_MAX_FRAMES {
                        self.followup_preroll.pop_front();
                    }
                    self.followup_preroll.push_back((f, false));
                } else {
                    self.followup_preroll.clear();
                }
            }
            return;
        }
        // Keep streaming while Thinking (server VAD / barge-in), and also while Speaking when
        // WebRTC AEC3 (`aec_enabled`) cancels speaker echo for full-duplex barge-in.
        let quack_bg_stream = quack_bg_mic_stream_allowed(self.phase, true, self.cfg.aec_enabled);
        if self.phase != Phase::Listening && !quack_bg_stream {
            return;
        }
        const SPEAKING_BARGE_IN_PREROLL_FRAMES: usize = 50;
        let in_speaking = self.phase == Phase::Speaking;
        let unconfirmed_followup = self.phase == Phase::Listening
            && self.duplex.is_followup()
            && !self.duplex.is_followup_speech_confirmed();
        let speaker_audible = self.d.player.vad_output_rms_dbfs() > -55.0;
        let voice_audible = self.d.player.voice_output_rms_dbfs() > -40.0;
        let non_media_audible = self.d.player.non_media_output_rms_dbfs() > -55.0;
        if speaker_audible {
            self.last_playback_active_at = Some(now);
        }
        let aec_playback_active = speaker_audible
            || self
                .last_playback_active_at
                .is_some_and(|t| now.saturating_duration_since(t) < Duration::from_millis(500));
        if in_speaking && voice_audible && self.duplex.on_speaking_render_started(now) {
            // AEC can suppress room noise during the quiet gap between the request and
            // the first rendered reply. Freeze the measured post-AGC2 room floor for double-talk.
            if let Some(ambient) = self
                .d
                .mic
                .post_agc_ambient_noise_floor_dbfs()
                .or_else(|| self.d.mic.ambient_noise_floor_dbfs())
            {
                self.vad.seed_noise_floor_dbfs(ambient.max(self.vad.noise_floor_dbfs()));
            }
            self.vad.reset();
        }
        let thinking_render = self.phase == Phase::Thinking && non_media_audible;
        if thinking_render {
            self.thinking_render_started_at.get_or_insert(now);
        } else if self.thinking_render_started_at.take().is_some() {
            self.vad.reset();
            self.speaking_barge_in_preroll.clear();
        }
        if in_speaking || thinking_render {
            // Hold post-AEC3 frames locally during Speaking instead of streaming raw residual echo
            // directly to Gemini Live's server VAD. Once local neural VAD confirms human double-talk
            // barge-in (~220 ms), flush local speaker in 0 ms, prepend 160 ms of digital silence for
            // a clean `START_OF_ACTIVITY_INTERRUPTS` onset edge, and replay from 160 ms before the
            // first armed sustained speech frame so leading TTS grace-window echo is never sent to
            // Gemini Live while every interrupting syllable from consonant onset is preserved.
            let thinking_armed = self.cfg.aec_enabled && self.thinking_render_started_at
                .is_some_and(|onset| now.saturating_duration_since(onset) >= self.duplex.policy().speaking_barge_in_grace);
            let barge_in_armed =
                !wake_preroll && (thinking_armed || self.duplex.can_local_barge_in(now, self.cfg.aec_enabled));
            let mut vad_update = None;
            if barge_in_armed {
                vad_update = Some(self.vad.feed_armed(&f.samples, true));
            } else if !wake_preroll
                && let Some(handle) = self.quack_voice.as_ref()
            {
                handle.record_barge_in_vad_grace_blocked_for_epoch(self.barge_in_vad_epoch, 20);
            }
            if !wake_preroll {
                let speech_candidate = vad_update.is_some() && self.vad.interruption_voiced();
                if self.speaking_barge_in_preroll.len() >= SPEAKING_BARGE_IN_PREROLL_FRAMES {
                    self.speaking_barge_in_preroll.pop_front();
                }
                self.speaking_barge_in_preroll.push_back((f.clone(), speech_candidate));
            }
            if let Some(update) = vad_update {
                let epoch = self.duplex.epoch();
                let interrupted = if thinking_armed && update.barge_in_triggered {
                    self.duplex.on_interrupted(now);
                    true
                } else {
                    matches!(self.duplex.on_vad_frame(now, update, self.cfg.aec_enabled),
                        DuplexVadAction::LocalBargeInSpeaking { .. })
                };
                if let Some(handle) = self.quack_voice.as_ref() {
                    handle.record_barge_in_vad_frame_for_epoch(
                        self.barge_in_vad_epoch,
                        20,
                        self.vad.is_recurrent(),
                        update,
                        interrupted,
                    );
                }
                if interrupted {
                    self.barge_in_vad_epoch = 0;
                    let start_idx = barge_in_preroll_start_index(&self.speaking_barge_in_preroll);
                    let replay_count = self.speaking_barge_in_preroll.len().saturating_sub(start_idx);
                    log::info!(
                        event = "quack_local_barge_in_speaking",
                        detector = self.vad.detector(),
                        capture_rms_dbfs = f.level.rms_dbfs as f64,
                        noise_floor_dbfs = self.vad.noise_floor_dbfs() as f64,
                        epoch = epoch,
                        peak_prob = update.peak_prob as f64,
                        sustained_ms = update.barge_in_streak_ms as u64,
                        preroll_frames = replay_count as u64,
                        trimmed_frames = start_idx as u64;
                        "Local neural VAD barge-in during Speaking (prob={:.2}, sustained={}ms); flushing speaker and replaying {} pre-roll frames (trimmed {} leading echo frames)",
                        update.peak_prob,
                        update.barge_in_streak_ms,
                        replay_count,
                        start_idx
                    );
                    if let Some(handle) = self.quack_voice.as_ref() {
                        handle.local_barge_in(&self.quack);
                        let silence = [0i16; 320];
                        for _ in 0..SPEAKING_BARGE_IN_SILENCE_PREFIX_FRAMES {
                            handle.push_pcm(&silence);
                        }
                        for (pre, _) in self.speaking_barge_in_preroll.drain(..).skip(start_idx) {
                            handle.push_capture_frame(&pre, true);
                        }
                    } else {
                        self.speaking_barge_in_preroll.clear();
                    }
                    self.vad.reset();
                    self.listening_gate.reset();
                    self.clear_followup_preroll();
                    self.wave.clear();
                    self.set_mic_stream();
                    self.set_phase(Phase::Listening);
                    let _ = self.listening_gate.mark_speech_seen(true);
                    return;
                }
            }
        } else if unconfirmed_followup {
            // Keep a possible follow-up local until speech is sustained. The duplex
            // controller requires more evidence after media than after conversation.
            if !wake_preroll
                && !voice_audible
                && (self.cfg.aec_enabled || !self.quack.game_audio_active())
            {
                self.local_eos_grace.push_listening_frame(&f.samples);
                if self.followup_preroll.len() >= FOLLOWUP_RING_FRAMES {
                    self.followup_preroll.pop_front();
                }
                let update = self.vad.feed_followup(&f.samples, aec_playback_active);
                let chunk_voiced = self.vad.last_chunk_voiced();
                self.followup_peak_sustained_ms =
                    self.followup_peak_sustained_ms.max(update.sustained_speech_ms);
                self.followup_peak_prob = self.followup_peak_prob.max(update.peak_prob);
                self.followup_peak_coincident_windows = self
                    .followup_peak_coincident_windows
                    .max(self.vad.peak_coincident_windows());
                self.followup_harmonic_voiced_windows = self
                    .followup_harmonic_voiced_windows
                    .max(self.vad.harmonic_voiced_windows());
                if f.level.rms_dbfs.is_finite() {
                    self.followup_peak_rms_dbfs =
                        self.followup_peak_rms_dbfs.max(f.level.rms_dbfs);
                }
                self.followup_preroll.push_back((f.clone(), self.vad.followup_candidate()));
                let _ = self.duplex.on_vad_frame(now, update, self.cfg.aec_enabled);
                if self.duplex.is_followup_speech_confirmed() {
                    let flushed = self.flush_followup_preroll(true);
                    log::info!(
                        event = "quack_followup_preroll_flushed",
                        detector = self.vad.detector(),
                        frames = flushed as u64,
                        sustained_ms = update.sustained_speech_ms as u64,
                        media_origin = self.duplex.is_media_origin_followup();
                        "Follow-up speech confirmed (sustained={}ms); flushing {} pre-roll frames",
                        update.sustained_speech_ms,
                        flushed
                    );
                }
                if self.step_pending_thinking_on_mic(now, chunk_voiced) {
                    return;
                }
            }
        } else if self.phase == Phase::Listening {
            self.observe_wake_voice_connected(now);
            if wake_preroll {
                // Buffer trailing wake audio inside `ListeningAudioGate` until real post-wake
                // speech opens the gate — never transmit `"Quack"` tail followed by digital zeros
                // while `ListeningAudioGate` is closed.
                self.listening_gate.push_wake_preroll(&f);
            } else {
                self.local_eos_grace.push_listening_frame(&f.samples);
                // Always feed neural VAD during live `Phase::Listening` so wake/barge-in dead-air
                // retract, follow-up extension, and bidirectional `ListeningAudioGate` run
                // deterministically.
                let update = if aec_playback_active {
                    self.vad.feed_during_playback(&f.samples)
                } else {
                    self.vad.feed(&f.samples)
                };
                let chunk_voiced = self.vad.last_chunk_voiced();
                let _ = self.duplex.on_vad_frame(now, update, self.cfg.aec_enabled);
                if chunk_voiced
                    && let Some(handle) = self.quack_voice.as_ref()
                {
                    handle.record_mic_snr_db(
                        (f.level.rms_dbfs - self.vad.noise_floor_dbfs()).max(0.0),
                    );
                }
                let prev_trailing = self.listening_gate.trailing_nonspeech_after_speech();
                let gate_out = self.listening_gate.process_with_noise_floor(
                    &f,
                    update,
                    chunk_voiced,
                    self.vad.noise_floor_dbfs(),
                );
                let trailing = self.listening_gate.trailing_nonspeech_after_speech();
                if let Some(handle) = self.quack_voice.as_ref() {
                    if trailing == Some(LOCAL_VAD_EOS_UNVOICED_FRAMES)
                        && !self.listening_gate.is_pause_held()
                    {
                        handle.mark_local_vad_eos();
                        self.next_turn_probe_seq = self.next_turn_probe_seq.wrapping_add(1).max(1);
                        let seq = self.next_turn_probe_seq;
                        self.listening_gate.arm_turn_probe_seq(seq);
                        self.d.mic.request_turn_probe(seq);
                        if self.listening_gate.is_freshly_locally_confirmed() {
                            self.local_eos_grace.arm_if_confirmed(
                                self.duplex.epoch(), now, self.duplex.listen_deadline(),
                                self.duplex.is_media_origin_followup(), &mut self.vad,
                            );
                        }
                    } else if trailing == Some(0)
                        && prev_trailing.is_some_and(|n| n >= LOCAL_VAD_EOS_UNVOICED_FRAMES)
                    {
                        self.listening_gate.clear_turn_probe_seq();
                        self.d.mic.cancel_turn_probe();
                        handle.clear_local_vad_eos();
                        self.local_eos_grace.on_speech_resumed(
                            self.duplex.is_listen_expired(now),
                            self.duplex.is_media_origin_followup(),
                        );
                    }
                }
                match gate_out {
                    ListeningGateOutput::Raw => {
                        if let Some(handle) = self.quack_voice.as_ref() {
                            handle.push_capture_frame(&f, true);
                        }
                        self.record_wedged_retry_frame(&f);
                    }
                    ListeningGateOutput::Zeroed(zero_frame) => {
                        if let Some(handle) = self.quack_voice.as_ref() {
                            handle.push_capture_frame(&zero_frame, true);
                        }
                    }
                    ListeningGateOutput::FlushWithPreRoll(preroll) => {
                        if let Some(handle) = self.quack_voice.as_ref() {
                            for pre in &preroll {
                                handle.push_capture_frame(pre, true);
                            }
                            handle.push_capture_frame(&f, true);
                        }
                        for pre in &preroll {
                            self.record_wedged_retry_frame(pre);
                        }
                        self.record_wedged_retry_frame(&f);
                    }
                    ListeningGateOutput::HoldSilence => {}
                    ListeningGateOutput::FlushHeldSilence(cng_burst) => {
                        if let Some(handle) = self.quack_voice.as_ref() {
                            handle.mark_local_vad_eos();
                            for cng in &cng_burst {
                                handle.push_capture_frame(cng, true);
                            }
                        }
                        if self.listening_gate.is_freshly_locally_confirmed() {
                            self.local_eos_grace.arm_if_confirmed(
                                self.duplex.epoch(), now, self.duplex.listen_deadline(),
                                self.duplex.is_media_origin_followup(), &mut self.vad,
                            );
                        }
                    }
                }
                if self.listening_gate.take_local_commit_boundary()
                    && let Some(handle) = self.quack_voice.as_ref()
                {
                    handle.queue_input_end();
                }
                if self.step_pending_thinking_on_mic(now, chunk_voiced) {
                    return;
                }
            }
        } else if !wake_preroll
            && let Some(handle) = self.quack_voice.as_ref()
        {
            let was_closing = handle.is_silent_ack_closing();
            let was_tool_in_flight = handle.is_tool_in_flight();
            if self.thinking_chime_source.is_some_and(|id| !self.d.player.is_active(id)) {
                self.thinking_chime_source = None;
            }
            let watch_speech = self.thinking_chime_source.is_some()
                || self.thinking_chime_due.is_some_and(|chime| {
                    chime.due.saturating_duration_since(now) <= THINKING_QUIET_GAP
                });
            if self.phase == Phase::Thinking && (was_closing || was_tool_in_flight) {
                let media_active = aec_playback_active || self.external_media_playing();
                if let Some((update, replay_frames)) = self.silent_ack_guard.evaluate(
                    &mut self.vad,
                    &f,
                    media_active,
                    self.d
                        .mic
                        .post_agc_ambient_noise_floor_dbfs()
                        .or_else(|| self.d.mic.ambient_noise_floor_dbfs()),
                ) {
                    let claimed = if handle
                        .try_claim_silent_ack_local_barge_in(&self.quack, &replay_frames)
                    {
                        true
                    } else if was_tool_in_flight && !handle.is_silent_ack_closed() {
                        handle.local_barge_in_with_replay(&self.quack, &replay_frames);
                        true
                    } else {
                        false
                    };
                    if claimed {
                        self.local_eos_grace.clear();
                        self.duplex.on_interrupted(now);
                        self.mic_pause_started_at = None;
                        self.vad.reset();
                        self.listening_gate.reset();
                        self.clear_followup_preroll();
                        self.wave.clear();
                        self.set_mic_stream();
                        self.set_phase(Phase::Listening);
                        let _ = self.listening_gate.mark_speech_seen(true);
                        log::info!(
                            event = if was_closing {
                                "quack_local_barge_in_silent_ack"
                            } else {
                                "quack_local_barge_in_in_flight_tool"
                            },
                            detector = self.vad.detector(),
                            media_active = media_active,
                            peak_prob = update.peak_prob as f64,
                            sustained_ms = update.sustained_speech_ms as u64,
                            preroll_frames = replay_frames.len() as u64;
                            "Local neural VAD confirmed user speech during Thinking guard; keeping session open"
                        );
                        return;
                    }
                }
            } else {
                self.silent_ack_guard.disarm_if_needed(&mut self.vad);
                // Leave every syllable on the uplink. The tool guard above already
                // scores its own frames and preserves the onset for replay.
                if watch_speech {
                    self.vad.feed_during_playback(&f.samples);
                }
                handle.push_capture_frame(&f, true);
            }
            if watch_speech && self.vad.followup_candidate() {
                if let Some(chime) = &mut self.thinking_chime_due
                    && !chime.repeat
                {
                    // A single possible onset (including a kitchen clink) isn't a
                    // confirmed interruption. Require a fresh quiet gap before playing.
                    chime.defer(now + THINKING_QUIET_GAP, "possible_speech");
                } else {
                    self.stop_thinking_chime("speech");
                }
            }
        }
        if !quack_bg_stream {
            if self.wave.len() == BARS / 2 {
                self.wave.pop_back();
            }
            self.wave.push_front(level_to_bar(f.level.rms_dbfs));
        }
    }

    fn set_dnd(&mut self, until: Option<u64>) {
        self.dnd_until = until;
        log::info!(event = "do_not_disturb", until = until.map_or(-1, |u| u as i64); "do not disturb {}", until.map_or("off".to_string(), |u| format!("until {u}")));
    }

    fn dnd(&self) -> bool {
        self.focus_mode.is_quiet()
    }

    fn night(&self) -> bool {
        self.focus_mode.is_sleep()
    }

    fn on_audio(&mut self, e: AudioEvent) {
        if let Some((source, cue)) = self.feedback_playback
            && let AudioEvent::Finished(id) | AudioEvent::Stopped(id) = &e
            && *id == source
        {
            let stopped = matches!(e, AudioEvent::Stopped(_));
            let outcome = if stopped { "stopped" } else { "finished" };
            self.feedback_playback = None;
            if self.thinking_chime_source == Some(source) {
                self.thinking_chime_source = None;
            }
            // A capture frame may already have retired the active source.
            if stopped && self.thinking_chime_due.is_some_and(|chime| chime.repeat) {
                self.thinking_chime_due = None;
            }
            log::info!(event = "voice_feedback_playback", cue = cue, source = source.0, outcome = outcome;
                "Voice feedback playback {cue}: {outcome}");
        }
        match e {
            AudioEvent::Finished(id) => {
                if self.bell == Some(id) {
                    self.bell = None;
                    self.clear_ringing();
                } else {
                    let has_voice = self.quack_voice.is_some();
                    let now = Instant::now();
                    if self.duplex.on_media_finished(id, now, has_voice) {
                        self.media_ended_at = has_voice.then_some(now);
                        self.reset_vad_for_listening();
                        self.listening_gate.reset();
                        self.clear_followup_preroll();
                        if has_voice {
                            log::info!(
                                event = "quack_sound_finished",
                                source = id.0;
                                "Quack Sound Pack finished; opening brief post-media follow-up window"
                            );
                            self.mic_pause_started_at = None;
                            self.set_mic_stream();
                            self.wave.clear();
                            self.set_phase(Phase::Listening);
                        } else {
                            self.sync_mic_guards();
                        }
                    }
                }
            }
            AudioEvent::Stopped(id) => {
                if self.bell == Some(id) {
                    self.bell = None;
                } else {
                    let has_voice = self.quack_voice.is_some();
                    let now = Instant::now();
                    if self.duplex.on_media_finished(id, now, has_voice) {
                        self.media_ended_at = has_voice.then_some(now);
                        self.reset_vad_for_listening();
                        self.listening_gate.reset();
                        self.clear_followup_preroll();
                        if has_voice {
                            self.mic_pause_started_at = None;
                            self.set_mic_stream();
                            self.wave.clear();
                            self.set_phase(Phase::Listening);
                        } else {
                            self.sync_mic_guards();
                        }
                    }
                }
                log::debug!("source {} stopped", id.0);
            }
            AudioEvent::Underrun { total } => {
                log::warn!(event = "underrun", total = total; "playback underrun ({total} so far)")
            }
            AudioEvent::Overrun { total } => {
                log::warn!(event = "overrun", total = total; "capture overrun ({total} so far)")
            }
            AudioEvent::CaptureDropped { total } => {
                log::warn!(event = "capture_dropped", total = total; "capture frames dropped ({total} so far)")
            }
            AudioEvent::Error(e) => {
                log::error!(event = "audio_error", error = e.as_str(); "audio: {e}");
                self.summary.exit_code = 2;
                self.quit = true;
            }
        }
    }

    // ---- timers -------------------------------------------------------------------------

    fn ring_due(&mut self) {
        // Alarms become timers that are already over (they ring once the conversation ends).
        let rung = self.d.alarms.due(crate::alarms::Now::local());
        if !rung.is_empty() {
            for a in &rung {
                log::info!(event = "alarm_rung", id = a.id; "alarm {} rings", a.time());
                let id = self.d.timers.start_local(Some(a.time()), 0, now_unix());
                self.alarm_ids.push(id);
            }
            self.ui(UiCommand::Alarms(self.d.alarms.list().to_vec()));
        }
        // Voice / Web Companion / MCP timers (`quack-agent` TimerStore) hand off into the
        // local ringing engine the moment they expire so they ring the bell and accept "Stop".
        let quack_due = self.quack.runtime().ctx.timers.take_due();
        if !quack_due.is_empty() {
            self.quack.runtime().ctx.canvas.note_activity();
            let now = now_unix();
            for t in quack_due {
                log::info!(
                    event = "quack_timer_due",
                    id = t.id.as_str();
                    "quack timer {} due", t.id
                );
                self.d.timers.start_local(Some(t.label), 0, now);
            }
            self.quack.mark_ui_dirty();
        }
        let due = self.d.timers.due(now_unix());
        if due.is_empty() {
            return;
        }
        // If only waiting quietly in post-turn follow-up listening (without confirmed active speech),
        // close the idle follow-up immediately so short timers ring right on time and activate local
        // "Stop" listening.
        if self.duplex.is_followup()
            && !self.duplex.is_followup_speech_confirmed()
            && self.phase == Phase::Listening
        {
            log::info!(
                event = "quack_followup_preempted_by_timer";
                "closing idle follow-up to ring due timer"
            );
            self.finish_quack_idle();
            return;
        }
        if self.phase.in_conversation() {
            return;
        }
        self.ring(due);
    }

    fn ring(&mut self, ids: Vec<String>) {
        for id in ids {
            self.d.timers.mark_rung(&id);
            log::info!(event = "timer_rung", id = id.as_str(); "timer {id} rings");
            self.summary.rung.push(id.clone());
            if !self.ringing.contains(&id) {
                self.ringing.push(id);
            }
        }
        self.show_ringing();
        self.refresh_rows(true);
        self.set_phase(Phase::Ringing);
        if self.bell.is_none() {
            let night_active = self.night();
            let cap = self.cfg.night_voice_cap_pct;
            if let Some(v) = &mut self.d.volume {
                v.begin_alarm_override();
                v.apply_rail_gains(&self.d.player, night_active, cap);
            }
            self.bell = Some(self.d.player.play_repeated_on_rail(
                &self.cues.bell,
                self.cfg.bell_repeats.max(1),
                self.cfg.bell_gap,
                audio::AudioRail::Alarm,
            ));
        }
    }

    fn show_ringing(&self) {
        let cards = self
            .ringing
            .iter()
            .map(|id| {
                (
                    self.d
                        .timers
                        .get(id)
                        .map_or_else(|| "Timer".into(), |t| t.label()),
                    if self.alarm_ids.contains(id) {
                        "alarm"
                    } else {
                        "timer"
                    }
                    .to_string(),
                )
            })
            .collect();
        self.ui(UiCommand::Messages(cards));
    }

    fn stop_bell(&mut self) {
        if let Some(b) = self.bell.take() {
            self.d.player.stop(b);
        }
        self.clear_ringing();
    }

    /// The bell is over (stopped or played out): the rung timers are done.
    fn clear_ringing(&mut self) {
        if let Some(b) = self.bell.take() {
            self.d.player.stop(b);
        }
        let night_active = self.night();
        let cap = self.cfg.night_voice_cap_pct;
        if let Some(v) = &mut self.d.volume {
            v.end_alarm_override();
            v.apply_rail_gains(&self.d.player, night_active, cap);
        }
        for id in std::mem::take(&mut self.ringing) {
            self.alarm_ids.retain(|a| *a != id);
            self.d.timers.remove(&id);
            log::info!(event = "timer_removed", id = id.as_str(); "timer {id} done");
        }
        self.ui(UiCommand::Messages(Vec::new()));
        self.refresh_rows(true);
        if self.phase == Phase::Ringing {
            self.quack.runtime().ctx.canvas.note_activity();
            self.go_idle();
        }
    }

    fn refresh_rows(&mut self, force: bool) {
        let rows = self.d.timers.rows(now_unix());
        if force || rows != self.last_rows {
            self.last_rows = rows.clone();
            self.ui(UiCommand::Timers(rows));
        }
    }

    // ---- the screen -----------------------------------------------------------------------

    fn on_ui(&mut self, e: UiEvent) {
        log::debug!("ui: {e:?}");
        let _ = self.on_touch_activity();
        match e {
            UiEvent::TouchActivity => {}
            UiEvent::Talk if self.mic_switch_off => {
                // It would listen to silence: the card says why.
                self.ui(UiCommand::MicSwitch(false));
            }
            UiEvent::Talk => match self.phase {
                Phase::Home | Phase::Offline | Phase::Error | Phase::Ringing => {
                    self.start_conversation(VoiceTrigger::Talk, None, None);
                }
                _ => {}
            },
            UiEvent::Stop => self.on_stop(),
            UiEvent::FalseWake => {
                log::info!(event = "false_wake", via = "button"; "false alarm reported");
                self.on_stop_at(Instant::now(), true);
            }
            UiEvent::MessageOk(_) => {
                if !self.ringing.is_empty() {
                    log::info!(event = "bell_stopped", by = "ok"; "bell stopped (OK)");
                    self.stop_bell();
                }
            }
            UiEvent::Language(code) => {
                if let Some(s) = &self.d.settings {
                    s.save_language(&code);
                }
            }
            UiEvent::HomeAssistant => log::info!("Home Assistant button: dashboards are M6"),
            UiEvent::WakeSensitivity(s) => {
                if let Some(st) = &self.d.settings {
                    st.save_wake_sensitivity(s);
                }
                self.d.mic.set_wake_sensitivity(s);
            }
            UiEvent::ControlTile(k) => self.on_control_tile(&k),
            UiEvent::MusicTransport { target, action } => self.on_music_action(target, action),
            UiEvent::AirPlayStopIfSeq(expected_seq) => {
                if expected_seq != 0 && self.airplay_session_seq == expected_seq {
                    self.on_music_action(
                        "airplay".into(),
                        quack_agent::music::MusicTransportAction::Stop,
                    );
                }
            }
            UiEvent::AirPlayTransportIfSeq {
                expected_seq,
                action,
            } => {
                if expected_seq != 0 && self.airplay_session_seq == expected_seq {
                    #[cfg(test)]
                    self.airplay_transport_log.push((expected_seq, action));
                    self.on_music_action("airplay".into(), action);
                }
            }
            UiEvent::MirrorAction(session, action) => {
                if let Some(m) = &self.d.music {
                    m.video_action(session, action);
                }
            }
            UiEvent::MirrorStop => {
                self.stop_mirror_session(false);
            }
            UiEvent::MirrorStopIfSeq(expected_seq) => {
                if expected_seq != 0
                    && self.airplay_mirror_session.is_some()
                    && self.airplay_mirror_seq == expected_seq
                {
                    self.stop_mirror_session(true);
                }
            }
            UiEvent::DoNotDisturb(until) => {
                log::info!(event = "dnd", on = until.is_some(), by = "control"; "do not disturb {}", if until.is_some() { "on" } else { "off" });
                self.set_dnd(until);
                self.ui(UiCommand::DoNotDisturb(until));
            }
            UiEvent::TimerStart(secs, name) => {
                let id = self.d.timers.start_local(name, secs, now_unix());
                log::info!(event = "timer_started", id = id.as_str(), seconds = secs, by = "touch"; "timer {id}: {secs} s (touch)");
                self.refresh_rows(true);
            }
            UiEvent::TimerPause(id) => {
                self.d.timers.toggle_pause(&id, now_unix());
                self.refresh_rows(true);
            }
            UiEvent::TimerCancel(id) => {
                if self.d.timers.cancel(&id).is_some() {
                    log::info!(event = "timer_cancelled", id = id.as_str(), by = "touch"; "timer {id} cancelled (touch)");
                }
                self.refresh_rows(true);
            }
            UiEvent::Snooze => self.on_snooze(),
            UiEvent::AlarmSave(h, m, days) => {
                let id = self.d.alarms.add(h, m, days);
                log::info!(event = "alarm_set", id = id, days = days; "alarm {h:02}:{m:02} set");
                self.ui(UiCommand::Alarms(self.d.alarms.list().to_vec()));
            }
            UiEvent::AlarmToggle(id, on) => {
                self.d.alarms.set_on(id, on);
                self.ui(UiCommand::Alarms(self.d.alarms.list().to_vec()));
            }
            UiEvent::AlarmDelete(id) => {
                self.d.alarms.remove(id);
                self.ui(UiCommand::Alarms(self.d.alarms.list().to_vec()));
            }
            UiEvent::ControlAlarmVolume(pct) => {
                let night_active = self.night();
                let cap = self.cfg.night_voice_cap_pct;
                if let Some(v) = &mut self.d.volume {
                    v.apply_alarm(VolumeRequest::Exact(pct.clamp(30, 100)), Instant::now());
                    v.apply_rail_gains(&self.d.player, night_active, cap);
                    let alarm_pct = v.alarm_percent();
                    if let Some(s) = &self.d.settings {
                        s.save_alarm_volume(alarm_pct);
                    }
                    self.ui(UiCommand::AlarmVolume(alarm_pct));
                }
            }
            UiEvent::CountdownTick => {
                if !self.speaker_busy() {
                    self.cue("tick");
                }
            }
            UiEvent::Tap => {
                // Not over an answer, the bell or a stream (the speaker is busy then), and not
                // with do not disturb (the buttons are silent then, as the cards).
                if !self.speaker_busy()
                    && !matches!(self.phase, Phase::Speaking | Phase::Ringing)
                    && !self.dnd()
                {
                    self.cue("tap");
                }
            }
            UiEvent::Home => {
                if !self.speaker_busy()
                    && !matches!(self.phase, Phase::Speaking | Phase::Ringing)
                    && !self.dnd()
                {
                    self.cue("home");
                }
            }
            UiEvent::Success => {
                if !self.speaker_busy() && !matches!(self.phase, Phase::Speaking | Phase::Ringing) {
                    self.cue("success");
                }
            }
            UiEvent::HomeAuthChanged => {
                self.quack.runtime().ctx.bump_home_config_generation();
            }
            UiEvent::Reminder => {
                if self.dnd() {
                    log::info!("card sound muted (do not disturb)");
                } else if !self.speaker_busy() {
                    self.cue("reminder");
                }
            }
            UiEvent::Screenshot => {
                let ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis())
                    .unwrap_or(0);
                // Keep the last 20 (SIGUSR2 on the device can be sent at any time).
                if let Ok(rd) = std::fs::read_dir(&self.cfg.screenshot_dir) {
                    let mut old: Vec<PathBuf> = rd
                        .flatten()
                        .map(|e| e.path())
                        .filter(|p| {
                            p.file_name().is_some_and(|n| {
                                let s = n.to_string_lossy();
                                s.starts_with("quack-") || s.starts_with("home-companion-")
                            })
                        })
                        .collect();
                    old.sort();
                    let extra = old.len().saturating_sub(19);
                    for p in old.into_iter().take(extra) {
                        let _ = std::fs::remove_file(p);
                    }
                }
                self.ui(UiCommand::Screenshot(
                    self.cfg
                        .screenshot_dir
                        .join(format!("quack-{ms}.png")),
                ));
            }
        }
    }

    /// Resume multi-turn Quack listening cleanly with the bounded follow-up window
    /// (`media_origin = false` -> 7 s calm conversational; `media_origin = true` -> 9 s post-sound).
    fn resume_quack_listening(&mut self, media_origin: bool) {
        let now = Instant::now();
        self.media_ended_at = media_origin.then_some(now);
        self.resume_quack_listening_from(now, media_origin);
    }

    /// Return to the follow-up window that side talk arrived in, as it was before anyone spoke.
    fn resume_window_after_side_talk(&mut self, at: Instant, dismissals: u32) {
        self.resume_window_after_side_talk_at(at, Instant::now(), dismissals);
    }

    fn resume_window_after_side_talk_at(&mut self, at: Instant, now: Instant, dismissals: u32) {
        // INVARIANT: repeated side-talk dismissals (`dismissals != 1`) never top up a live window,
        // preserving stage-led games and noisy-room bounds. On the first dismissal
        // (`dismissals == 1`), guarantee at least `SIDE_TALK_GRACE` (4 s) so a user whose first
        // attempt was misclassified near window expiry still gets a full retry window. Thinking
        // remembers the window it came from until that passes its hard cap. Evaluate remaining
        // time against `now` (delivery time) so a delayed synthetic completion never restores an
        // already-expired deadline without granting `SIDE_TALK_GRACE`.
        let now = now.max(at);
        let _ = self.duplex.on_speech_resumed(now);
        let (opened_at, media_origin) = match self.duplex.state() {
            crate::duplex::DuplexState::Listening {
                followup: true,
                started_at,
                media_origin,
                ..
            } => (Some(started_at), media_origin),
            _ => (None, false),
        };
        let policy = self.duplex.policy();
        let length = if media_origin {
            policy.media_base
        } else {
            policy.conversation_base
        };
        let min_deadline = if dismissals == 1 {
            now + SIDE_TALK_GRACE
        } else {
            now
        };
        let opened_at = opened_at
            .filter(|opened| *opened + length > min_deadline)
            .or_else(|| (now + SIDE_TALK_GRACE).checked_sub(length))
            .unwrap_or(now);
        self.resume_quack_listening_from(opened_at, media_origin);
    }

    fn resume_quack_listening_from(&mut self, opened_at: Instant, media_origin: bool) {
        self.mic_pause_started_at = None;
        self.pending_thinking = None;
        if media_origin {
            self.media_ended_at.get_or_insert(opened_at);
        } else {
            self.media_ended_at = None;
        }
        self.silent_ack_guard.clear();
        self.local_eos_grace.clear();
        self.wedged_retry_audio.clear();
        self.duplex.resume_followup(opened_at, media_origin);
        self.reset_vad_for_listening();
        self.listening_gate.reset();
        self.clear_followup_preroll();
        self.set_mic_stream();
        self.wave.clear();
        self.set_phase(Phase::Listening);
    }

    /// Quietly end an idle Quack follow-up session while preserving `ResumeToken` for context
    /// continuity on the next wake unless the live session wedged after confirmed speech.
    fn finish_quack_idle(&mut self) {
        self.finish_quack_idle_with_options(false, false, Instant::now());
    }

    fn finish_quack_idle_with_options(
        &mut self,
        speech_seen: bool,
        dead_air_retract: bool,
        now: Instant,
    ) {
        if let Some(handle) = self.quack_voice.take() {
            self.clear_wake_connect_grace();
            self.emit_wake_feedback_for_session(Some(&handle), dead_air_retract, false, false, now);
            handle.finish_idle_with_speech_seen(&self.quack, speech_seen);
        } else if dead_air_retract {
            self.emit_wake_feedback_for_session(None, true, false, false, now);
        }
        if let Some(sid) = self.duplex.active_sound() {
            self.d.player.stop(sid);
            self.quack.runtime().ctx.sounds.stop_audio();
            self.quack.mark_ui_dirty();
        }
        self.mic_pause_started_at = None;
        self.pending_thinking = None;
        self.media_ended_at = None;
        self.duplex.reset_idle();
        self.vad.reset();
        self.listening_gate.reset();
        self.clear_followup_preroll();
        self.go_idle();
    }

    fn on_stop(&mut self) {
        self.on_stop_at(Instant::now(), false);
    }

    fn on_stop_at(&mut self, now: Instant, explicit_false_wake: bool) {
        log::info!(event = "stop", phase = self.phase.name(); "Stop pressed in {}", self.phase.name());
        self.quack.clear_voice_tool_pill();
        if let Some(sid) = self.duplex.active_sound() {
            self.d.player.stop(sid);
            self.quack.runtime().ctx.sounds.stop_audio();
            self.quack.mark_ui_dirty();
        }
        self.mic_pause_started_at = None;
        self.duplex.reset_idle();
        self.vad.reset();
        self.listening_gate.reset();
        self.clear_followup_preroll();
        self.sync_mic_guards();
        if let Some(handle) = self.quack_voice.take() {
            self.clear_wake_connect_grace();
            self.emit_wake_feedback_for_session(
                Some(&handle),
                false,
                explicit_false_wake,
                true,
                now,
            );
            handle.cancel(&self.quack);
            self.go_idle();
            return;
        }
        self.emit_wake_feedback_for_session(None, false, explicit_false_wake, true, now);
        match self.phase {
            Phase::Ringing => self.stop_bell(),
            Phase::Listening | Phase::Thinking | Phase::Speaking | Phase::Error => {
                self.error_until = None;
                self.go_idle();
            }
            Phase::Home | Phase::Offline => {
                let mut stopped_airplay = false;
                if let Some(m) = self.d.music.clone().filter(|m| m.playing()) {
                    m.mute();
                    m.remote_for_gen(self.airplay_dacp_gen, crate::airplay::Remote::Pause);
                    stopped_airplay = true;
                }
                if stopped_airplay || self.now_playing.is_some() {
                    self.set_airplay_now_playing(None);
                    self.send_control();
                }
            }
        }
    }

    // ---- music and the control center ----------------------------------------------------

    fn is_enroll_active(&mut self) -> bool {
        if let Some(enroll) = self.quack.wake_enroll_controller() {
            let snap = enroll.snapshot();
            let active = snap.open && snap.phase != "error" && snap.phase != "idle";
            self.enroll_active = active;
            return active;
        }
        self.enroll_active
    }

    /// Switches microphone routing to `MicMode::Stream` unless the hardware mic switch is off,
    /// in which case `MicMode::Off` is preserved cleanly.
    fn set_mic_stream(&mut self) -> bool {
        if self.mic_switch_off {
            self.mic_idle();
            return false;
        }
        self.d.mic.set(MicMode::Stream);
        true
    }

    /// Back to waiting for the wake word, or to nothing while the microphone is switched off.
    /// Preserves `MicMode::Enroll` while the household is actively recording a custom wake word.
    fn mic_idle(&mut self) {
        if self.mic_muted || self.mic_switch_off {
            self.d.mic.set(MicMode::Off);
            return;
        }
        if self.is_enroll_active() {
            self.d.mic.set(MicMode::Enroll);
            return;
        }
        self.d.mic.set(MicMode::Wake);
    }

    fn send_control(&self) {
        let airplay = self.d.music.as_ref().filter(|_| self.airplay_on).map(|_| {
            self.now_playing
                .as_ref()
                .filter(|n| n.playing && !n.source.is_empty())
                .map(|n| n.source.clone())
        });
        self.ui(UiCommand::Control {
            airplay,
            mic_on: !self.mic_muted && !self.mic_switch_off,
            mic_switch_off: self.mic_switch_off,
        });
    }

    /// The device's switch moved (or is read at start). Muted: whatever listens stops (Stop),
    /// the wake word waits; on: back to the wake word, the detector reset (the switch's click
    /// is in its window).
    fn on_mic_switch(&mut self, on: bool, initial: bool) {
        if self.mic_switch_off == !on && !initial {
            return;
        }
        self.mic_switch_off = !on;
        log::info!(event = "mic_hw_switch", on = on, initial = initial; "microphone switch {}", if on { "on" } else { "muted" });
        if !on && self.phase.in_conversation() {
            self.on_stop();
        }
        if !on || !self.phase.in_conversation() {
            self.mic_idle();
            self.d.mic.request_reset();
        }
        self.sync_mic_guards();
        self.send_control();
        if !initial {
            self.ui(UiCommand::MicSwitch(on));
        }
    }

    fn on_control_tile(&mut self, key: &str) {
        match key {
            "mic" if self.mic_switch_off => {
                self.ui(UiCommand::MicSwitch(false));
            }
            "mic" => {
                self.mic_muted = !self.mic_muted;
                log::info!(event = "mic_switch", on = !self.mic_muted; "microphone {}", if self.mic_muted { "off" } else { "on" });
                if let Some(s) = &self.d.settings {
                    s.save_mic_muted(self.mic_muted);
                }
                if !self.phase.in_conversation() {
                    self.mic_idle();
                    self.d.mic.request_reset();
                }
                self.sync_mic_guards();
            }
            "airplay" => {
                let Some(m) = &self.d.music else { return };
                self.airplay_on = !self.airplay_on;
                m.set_enabled(self.airplay_on);
                if let Some(s) = &self.d.settings {
                    s.save_airplay_on(self.airplay_on);
                }
                if !self.airplay_on {
                    self.set_airplay_now_playing(None);
                }
            }
            _ => return,
        }
        self.send_control();
    }

    fn on_music_action(
        &mut self,
        target: String,
        action: quack_agent::music::MusicTransportAction,
    ) {
        use crate::airplay::Remote;
        use quack_agent::music::MusicTransportAction;

        if action == MusicTransportAction::Stop && let Some((_, owner)) = &self.music_sleep_fade_start {
            let stopping_owner = match target.strip_prefix("provider:") {
                Some(id) => owner.0.as_deref() == Some(id),
                None if target == "airplay" => self.now_playing.is_some(),
                None => true,
            };
            if stopping_owner {
                self.cancel_music_sleep_fade();
            }
        }
        let airplay = self.d.music.as_ref().filter(|airplay| {
            self.now_playing
                .as_ref()
                .is_some_and(crate::airplay::NowPlaying::is_audio_session)
                && !airplay.is_mirroring()
        });
        if target == "airplay" {
            let expected_gen = self.airplay_dacp_gen;
            if let Some(airplay) = airplay {
                match action {
                    MusicTransportAction::Toggle => self.on_music_toggle(),
                    MusicTransportAction::Pause => {
                        if self.now_playing.as_ref().is_some_and(|n| n.playing) {
                            if let Some(n) = &mut self.now_playing {
                                n.set_playing(false);
                            }
                            airplay.remote_for_gen(expected_gen, Remote::Pause);
                        }
                    }
                    MusicTransportAction::Play => {
                        if self.now_playing.as_ref().is_some_and(|n| !n.playing) {
                            if !airplay.muted() {
                                if let Some(n) = &mut self.now_playing {
                                    n.set_playing(true);
                                }
                                airplay.remote_for_gen(expected_gen, Remote::Play);
                            } else {
                                self.music_mute_toggle();
                            }
                        }
                    }
                    MusicTransportAction::Next => {
                        airplay.remote_for_gen(expected_gen, Remote::Next);
                    }
                    MusicTransportAction::Previous => {
                        airplay.remote_for_gen(expected_gen, Remote::Previous);
                    }
                    MusicTransportAction::Stop => {
                        if airplay.drop_session_for_gen(expected_gen) {
                            if expected_gen != 0 {
                                self.airplay_stopped_gen =
                                    self.airplay_stopped_gen.max(expected_gen);
                            }
                            self.set_airplay_now_playing(None);
                            self.send_control();
                        }
                    }
                    _ => (),
                }
            } else if action == MusicTransportAction::Stop && self.now_playing.is_some() {
                if expected_gen != 0 {
                    self.airplay_stopped_gen = self.airplay_stopped_gen.max(expected_gen);
                }
                self.set_airplay_now_playing(None);
                self.send_control();
            }
        } else if airplay.is_none()
            && let Some(id) = target.strip_prefix("provider:")
        {
            self.quack.touch_music_provider(id.into(), action);
        } else if airplay.is_none() && action == MusicTransportAction::Stop {
            self.quack.stop_local_music();
        }
    }

    fn set_airplay_now_playing(&mut self, now_playing: Option<crate::airplay::NowPlaying>) {
        let prev_audio = self
            .now_playing
            .as_ref()
            .is_some_and(crate::airplay::NowPlaying::is_audio_session);
        let prev_source = self.now_playing.as_ref().map(|n| n.source.as_str());
        let prev_gen = self.now_playing.as_ref().map_or(0, |n| n.session_gen);
        let next_audio = now_playing
            .as_ref()
            .is_some_and(crate::airplay::NowPlaying::is_audio_session);
        let next_source = now_playing.as_ref().map(|n| n.source.as_str());
        let next_gen = now_playing.as_ref().map_or(0, |n| n.session_gen);
        if prev_audio != next_audio
            || (prev_audio && next_audio && (prev_source != next_source || prev_gen != next_gen))
        {
            self.airplay_session_seq = self.airplay_session_seq.wrapping_add(1).max(1);
        }
        self.airplay_dacp_gen = now_playing.as_ref().map_or(0, |n| n.session_gen);
        self.now_playing = now_playing.clone();
        self.quack
            .set_airplay_music_with_seq(now_playing.clone(), self.airplay_session_seq);
        self.ui(UiCommand::Music(now_playing));
        self.sync_mic_guards();
    }

    fn set_airplay_mirror_session(&mut self, session: Option<(String, std::path::PathBuf)>) -> u64 {
        if session.is_none() && self.airplay_mirror_session.is_none() {
            return 0;
        }
        self.airplay_mirror_session = session;
        self.airplay_mirror_seq = self.airplay_mirror_seq.wrapping_add(1).max(1);
        let published_seq = if self.airplay_mirror_session.is_some() {
            self.airplay_mirror_seq
        } else {
            0
        };
        self.quack.set_airplay_mirror_seq(published_seq);
        published_seq
    }

    fn stop_mirror_session(&mut self, versioned: bool) {
        let expected_gen = self.airplay_mirror_gen;
        let should_clear = if let Some(m) = &self.d.music {
            if versioned {
                m.drop_mirror_for_gen(expected_gen)
            } else {
                m.drop_session();
                true
            }
        } else {
            true
        };
        if should_clear {
            self.airplay_mirror_gen = 0;
            self.set_airplay_mirror_session(None);
            if self.d.music.is_none() {
                self.ui(UiCommand::MirrorVideo(None));
                self.ui(UiCommand::Mirror(None));
            }
        }
    }

    /// Pause/play: the sender's own (the track stops there too, the screen follows its
    /// metadata). A local mute only while Alfred has muted it, or if the sender has no remote.
    fn on_music_toggle(&mut self) {
        let Some(m) = &self.d.music else { return };
        if !m.muted() {
            let expected_gen = self.airplay_dacp_gen;
            if let Some(n) = &mut self.now_playing {
                n.set_playing(!n.playing);
            }
            m.remote_for_gen(expected_gen, crate::airplay::Remote::PlayPause);
            return;
        }
        self.music_mute_toggle();
    }

    fn music_mute_toggle(&mut self) {
        let Some(m) = &self.d.music else { return };
        let muted = m.toggle_mute();
        if let Some(n) = &mut self.now_playing {
            n.set_playing(!muted);
            self.set_airplay_now_playing(self.now_playing.clone());
        }
        self.send_control();
    }

    fn on_music(&mut self, e: crate::airplay::MusicEvent) {
        match e.clone() {
            crate::airplay::MusicEvent::Now(mut n) => {
                if n.session_gen != 0
                    && (n.session_gen <= self.airplay_stopped_gen
                        || (self.airplay_dacp_gen != 0 && n.session_gen < self.airplay_dacp_gen))
                {
                    return;
                }
                if self.d.music.as_ref().is_some_and(|m| m.muted()) {
                    n.set_playing(false);
                }
                let changed = self.now_playing.as_ref().is_none_or(|prev| {
                    prev.playing != n.playing
                        || prev.title != n.title
                        || prev.artist != n.artist
                        || prev.source != n.source
                });
                self.set_airplay_now_playing(Some(n.clone()));
                if changed {
                    log::info!(event = "airplay_now", playing = n.playing, title = n.title.as_str(), artist = n.artist.as_str(), source = n.source.as_str(); "AirPlay: {} \"{}\" {} ({})", if n.playing { "playing" } else { "paused" }, n.title, n.artist, n.source);
                }
            }
            crate::airplay::MusicEvent::Spectrum(b, p) => {
                self.ui(UiCommand::MusicSpectrum(b.to_vec(), p.to_vec()));
            }
            crate::airplay::MusicEvent::Volume(p) => {
                // The sender's slider is the volume: same steps, bar and saving as the keys.
                // Never let a delayed AirPlay sender echo unmute a locally muted speaker, while
                // still allowing recovery when the AirPlay sender itself dragged volume to 0%.
                log::info!(event = "airplay_volume", percent = p; "AirPlay: volume {p}% from the sender");
                let allow_unmute = if p == 0 {
                    if !self.d.player.is_speaker_muted() {
                        self.airplay_muted_to_zero = true;
                    }
                    false
                } else {
                    std::mem::take(&mut self.airplay_muted_to_zero)
                };
                self.on_volume_inner(VolumeRequest::Exact(p), allow_unmute);
                return;
            }
            crate::airplay::MusicEvent::RemoteFailed(cmd, failed_gen, failed_epoch) => {
                if failed_gen != 0 && self.airplay_dacp_gen != failed_gen {
                    return;
                }
                // No remote on this sender: pause/play becomes a local mute if ownership is current.
                let Some(muted) = self
                    .d
                    .music
                    .as_ref()
                    .and_then(|m| m.apply_remote_failed_mute(cmd, failed_gen, failed_epoch))
                else {
                    return;
                };
                if let Some(n) = &mut self.now_playing {
                    n.set_playing(!muted);
                    self.set_airplay_now_playing(self.now_playing.clone());
                }
                self.send_control();
                return;
            }
            crate::airplay::MusicEvent::MirrorTransport(v) => {
                self.ui(UiCommand::MirrorTransport(v));
                return;
            }
            crate::airplay::MusicEvent::MirrorAspect(a) => {
                self.ui(UiCommand::MirrorAspect(a));
                return;
            }
            crate::airplay::MusicEvent::Mirror(m, mirror_gen) => {
                // The mirroring page is wired with the screen (ui/mirror.rs).
                self.airplay_mirror_gen = if m.is_some() { mirror_gen } else { 0 };
                let mirror_seq = self.set_airplay_mirror_session(m.clone());
                self.ui(UiCommand::MirrorVideo(
                    m.map(|(source, path)| (source, path, mirror_seq)),
                ));
                return;
            }
            crate::airplay::MusicEvent::Gone => {
                self.airplay_muted_to_zero = false;
                if self.airplay_dacp_gen != 0 {
                    self.airplay_stopped_gen =
                        self.airplay_stopped_gen.max(self.airplay_dacp_gen);
                }
                self.set_airplay_now_playing(None);
                log::info!(event = "airplay_now", playing = false; "AirPlay: session over")
            }
        }
        self.send_control();
    }

    // ---- volume ---------------------------------------------------------------------------

    /// Something else is using the speaker (or the microphone is streaming): no beep.
    fn speaker_busy(&self) -> bool {
        self.phase.in_conversation() || self.bell.is_some() || self.duplex.is_media_playing()
    }

    fn on_volume(&mut self, r: VolumeRequest) {
        self.airplay_muted_to_zero = false;
        self.on_volume_inner(r, true);
    }

    fn on_volume_inner(&mut self, r: VolumeRequest, allow_unmute: bool) {
        let night_active = self.night();
        let cap = self.cfg.night_voice_cap_pct;
        let is_ringing_step =
            self.phase == Phase::Ringing && matches!(r, VolumeRequest::Step { .. });
        let was_muted = self.d.player.is_speaker_muted();
        let Some(v) = &mut self.d.volume else {
            log::debug!("volume {r:?}: no volume control");
            return;
        };
        if is_ringing_step {
            let changed = v.apply_alarm(r, Instant::now());
            v.apply_rail_gains(&self.d.player, night_active, cap);
            let alarm_pct = v.alarm_percent();
            if changed {
                if let Some(s) = &self.d.settings {
                    s.save_alarm_volume(alarm_pct);
                }
            }
            self.ui(UiCommand::AlarmVolume(alarm_pct));
            self.ui(UiCommand::Volume {
                percent: alarm_pct,
                muted: was_muted,
                reveal: true,
            });
            return;
        }
        if was_muted && !allow_unmute && matches!(r, VolumeRequest::Exact(p) if p > 0) {
            return;
        }
        let changed = v.apply(r, Instant::now());
        let percent = v.percent();
        // A beep at the new level; also at a fresh press at the end of the range (nothing
        // changed, but the press is heard), never for Home Assistant's own changes.
        let fresh = matches!(r, VolumeRequest::Step { repeat: false, .. });
        let is_key = matches!(r, VolumeRequest::Step { .. });
        if percent == 0 {
            // Stepping all the way down or dragging the slider to 0 engages Mute.
            self.d.player.set_speaker_muted(true);
            v.set_muted(true);
        } else if allow_unmute
            && (matches!(r, VolumeRequest::Step { dir, .. } if dir > 0)
                || matches!(r, VolumeRequest::Set(_) | VolumeRequest::Exact(_)))
        {
            // The physical Volume Up key or a non-zero local slider/exact level recovers sound cleanly.
            self.d.player.set_speaker_muted(false);
            v.set_muted(false);
        }
        v.apply_rail_gains(&self.d.player, night_active, cap);
        let is_muted = self.d.player.is_speaker_muted();
        let mute_changed = is_muted != was_muted;
        self.publish_volume(is_key);
        // With AirPlay playing the keys also step the sender's slider, which sends its new
        // value back (`MusicEvent::Volume`): the phone and the device show the same volume.
        if let VolumeRequest::Step { dir, .. } = r {
            if let Some(m) = self.d.music.as_ref().filter(|m| m.playing()) {
                m.remote_for_gen(
                    self.airplay_dacp_gen,
                    if dir > 0 {
                        crate::airplay::Remote::VolumeUp
                    } else {
                        crate::airplay::Remote::VolumeDown
                    },
                );
            }
        }
        // Keep `settings.volume` (never persisting 0% as boot volume) and `settings.muted` in
        // 1:1 sync with hardware so Phone Companion sliders and Mute buttons always match.
        if changed || mute_changed {
            let cur_settings = self.quack.runtime().ctx.settings.get();
            let vol_patch = (percent > 0 && cur_settings.volume != percent).then_some(percent);
            let muted_patch = (cur_settings.muted != is_muted).then_some(is_muted);
            self.persist_volume_state(vol_patch, muted_patch);
        }
        if is_key && (changed || fresh) && !self.speaker_busy() && !is_muted {
            self.d.player.play_if_idle(&audio::cues::volume_tick());
        }
    }

    fn on_quack_volume(&mut self) {
        let settings = self.quack.runtime().ctx.settings.get();
        let current_setting = (settings.volume, settings.muted);
        let (prev_vol, prev_muted) = self.last_quack_volume;
        self.last_quack_volume = current_setting;

        let vol_setting_changed = settings.volume != prev_vol;
        let mute_setting_changed = settings.muted != prev_muted;
        if vol_setting_changed || mute_setting_changed {
            self.airplay_muted_to_zero = false;
        }
        let was_muted = self.d.player.is_speaker_muted();
        let night_active = self.night();
        let cap = self.cfg.night_voice_cap_pct;

        if let Some(v) = &mut self.d.volume {
            let mut target_percent = settings.volume.min(100);
            let lifted_from_zero = !settings.muted && target_percent == 0 && mute_setting_changed;
            if lifted_from_zero {
                target_percent = v.curve().step.clamp(1, 100);
            }
            let target_muted = settings.muted || target_percent == 0;
            let mut changed = false;
            if target_muted {
                if !was_muted || !v.is_muted() {
                    v.set_muted(true);
                    self.d.player.set_speaker_muted(true);
                    changed = true;
                }
                if vol_setting_changed && v.percent() != target_percent {
                    v.apply(VolumeRequest::Exact(target_percent), Instant::now());
                    changed = true;
                }
            } else {
                if v.is_muted() || was_muted {
                    v.set_muted(false);
                    self.d.player.set_speaker_muted(false);
                    changed = true;
                }
                if v.percent() != target_percent {
                    v.apply(VolumeRequest::Exact(target_percent), Instant::now());
                    changed = true;
                }
            }
            v.apply_rail_gains(&self.d.player, night_active, cap);
            let final_percent = v.percent();
            let final_muted = self.d.player.is_speaker_muted();
            if changed || vol_setting_changed || mute_setting_changed {
                log::info!(
                    event = "quack_volume_sync",
                    percent = final_percent as u64,
                    muted = final_muted;
                    "quack volume synced to {}% (muted={})",
                    final_percent,
                    final_muted
                );
                self.publish_volume(true);
            }
            if lifted_from_zero {
                self.persist_volume_state(Some(final_percent), None);
            }
        } else {
            let target_percent = settings.volume.min(100);
            let target_muted = settings.muted || target_percent == 0;
            let mute_changed = was_muted != target_muted;
            self.d.player.set_speaker_muted(target_muted);
            if mute_changed || vol_setting_changed || mute_setting_changed {
                log::info!(
                    event = "quack_volume_sync",
                    percent = target_percent as u64,
                    muted = target_muted;
                    "quack volume synced to {}% (muted={}, no mixer)",
                    target_percent,
                    target_muted
                );
                self.ui(UiCommand::Volume {
                    percent: target_percent,
                    muted: target_muted,
                    reveal: true,
                });
            }
        }
    }

    fn on_speaker_volume(
        &mut self,
        action: SpeakerVolumeAction,
    ) -> Result<SpeakerVolumeState, String> {
        if !matches!(action, SpeakerVolumeAction::Status) {
            self.airplay_muted_to_zero = false;
        }
        let night_active = self.night();
        let cap = self.cfg.night_voice_cap_pct;
        let volume = self
            .d
            .volume
            .as_mut()
            .ok_or("speaker control is unavailable")?;
        let percent = volume.percent();
        let mut muted = self.d.player.is_speaker_muted();
        let target = match action {
            SpeakerVolumeAction::SetPercent(0) | SpeakerVolumeAction::Mute => {
                muted = true;
                None
            }
            SpeakerVolumeAction::Unmute => {
                muted = false;
                (percent == 0).then(|| volume.curve().step.clamp(1, 100))
            }
            SpeakerVolumeAction::SetPercent(percent) => {
                muted = false;
                Some(percent)
            }
            SpeakerVolumeAction::AdjustLevels(steps) => {
                let next = relative_volume(percent, steps);
                if steps > 0 {
                    muted = false;
                } else if next == 0 {
                    muted = true;
                }
                Some(next)
            }
            SpeakerVolumeAction::Status => return Ok(SpeakerVolumeState { percent, muted }),
        };
        let changed = match target {
            Some(target) => volume.try_apply(VolumeRequest::Exact(target), Instant::now())?,
            None => false,
        };
        let percent = volume.percent();
        if percent == 0 {
            muted = true;
        }
        // Prepare the new gain before resuming audio.
        volume.set_muted(muted);
        volume.apply_rail_gains(&self.d.player, night_active, cap);
        self.d.player.set_speaker_muted(muted);
        self.publish_volume(true);
        let cur_settings = self.quack.runtime().ctx.settings.get();
        let vol_patch = (changed && percent > 0 && cur_settings.volume != percent).then_some(percent);
        let muted_patch = (cur_settings.muted != muted).then_some(muted);
        self.persist_volume_state(vol_patch, muted_patch);
        Ok(SpeakerVolumeState { percent, muted })
    }

    fn publish_volume(&self, reveal: bool) {
        if let Some(volume) = &self.d.volume {
            self.ui(UiCommand::Volume {
                percent: volume.percent(),
                muted: self.d.player.is_speaker_muted(),
                reveal,
            });
        }
    }

    fn persist_volume_state(&mut self, percent: Option<u8>, muted: Option<bool>) {
        if percent.is_none() && muted.is_none() {
            return;
        }
        let patch = quack_agent::state::SettingsPatch {
            volume: percent,
            muted,
            ..Default::default()
        };
        match self.quack.runtime().ctx.settings.patch(patch) {
            Ok(updated) => {
                self.last_quack_volume = (updated.volume, updated.muted);
                if let Some(handle) = self.quack.companion_handle() {
                    handle.broadcast_controls_snapshot(updated.volume, updated.muted, updated.brightness);
                }
            }
            Err(err) => {
                log::warn!("could not persist Quack volume/mute: {err}");
            }
        }
        self.quack.mark_ui_dirty();
    }

    /// Saves the volume a second after the last change (`quiet` = 0: now).
    fn save_volume(&mut self, quiet: Duration) {
        let Some(v) = &mut self.d.volume else { return };
        let now = Instant::now();
        if let Some(p) = v.take_unsaved(now, quiet) {
            if p > 0 {
                if let Some(s) = &self.d.settings {
                    s.save_volume(p);
                }
            }
        }
        if let Some(ap) = v.take_unsaved_alarm(now, quiet) {
            if let Some(s) = &self.d.settings {
                s.save_alarm_volume(ap);
            }
        }
    }

    // ---- clocks ---------------------------------------------------------------------------

    #[cfg(feature = "qa")]
    pub fn tick_timers(&mut self) {
        self.tick();
    }

    /// Virtual-clock timer tick for fast deterministic QA & regression tests.
    #[cfg(feature = "qa")]
    pub fn tick_timers_at(&mut self, now: Instant) {
        self.tick_at(now);
    }

    /// Read-only access to the active live voice handle for deterministic QA verification.
    #[cfg(feature = "qa")]
    pub fn quack_voice_handle(&self) -> Option<&crate::quack_bridge::LiveVoiceTurnHandle> {
        self.quack_voice.as_ref()
    }

    /// Epoch of the currently active `DuplexState::Speaking`, or `None` when not speaking.
    pub fn duplex_speaking_epoch(&self) -> Option<u64> {
        self.duplex.speaking_epoch()
    }

    /// Epoch of the most recent `DuplexState::Speaking` interrupted directly by barge-in.
    pub fn duplex_last_interrupted_speaking_epoch(&self) -> Option<u64> {
        self.duplex.last_interrupted_speaking_epoch()
    }

    fn tick(&mut self) {
        self.tick_at(Instant::now());
    }

    fn tick_at(&mut self, now: Instant) {
        self.ring_due();
        self.refresh_rows(false);
        self.refresh_external_media_grace();
        let ext_playing = self.external_media_playing();
        if self.d.mic.external_media_playing() != ext_playing {
            self.d.mic.set_external_media_playing(ext_playing);
        }
        self.tick_ambient_and_music_sleep(now);
        self.tick_sunrise_ramp();
        const WAKE_ROLLUP_INTERVAL: Duration = Duration::from_secs(15 * 60);
        match self.last_wake_rollup_at {
            None => {
                self.last_wake_rollup_at = Some(now);
                self.last_wake_rollup_snap = crate::wake_thread::wake_telemetry_snapshot();
            }
            Some(prev) if now.saturating_duration_since(prev) >= WAKE_ROLLUP_INTERVAL => {
                let elapsed_secs = now.saturating_duration_since(prev).as_secs_f32();
                let snap = crate::wake_thread::wake_telemetry_snapshot();
                let interval = snap.interval_since(&self.last_wake_rollup_snap, elapsed_secs);
                self.last_wake_rollup_at = Some(now);
                self.last_wake_rollup_snap = snap;
                let mut ev = quack_agent::trace::WakeTelemetryEvent::new("wake_rollup");
                ev.wake_engine = Some("whisper_wake".to_string());
                ev.evals_per_min = interval.evals_per_min;
                ev.eval_duty_pct = Some(interval.eval_duty_pct);
                ev.eval_total_cpu_pct = Some(interval.eval_total_cpu_pct);
                ev.adapt_pos = Some(snap.adapt_pos);
                ev.adapt_fp = Some(snap.adapt_fp);
                ev.adapt_max_neg_margin = snap.adapt_max_neg_margin;
                self.quack.push_wake_telemetry_async(ev);
                log::info!(
                    target: "quack::wake",
                    event = "wake_rollup",
                    evals_delta = interval.evals_delta,
                    evals_per_min = interval.evals_per_min.unwrap_or(0.0) as f64,
                    eval_duty_pct = interval.eval_duty_pct as f64,
                    eval_total_cpu_pct = interval.eval_total_cpu_pct as f64,
                    adapt_pos = snap.adapt_pos as u64,
                    adapt_fp = snap.adapt_fp as u64;
                    "wake rollup: evals={} ({:.1}/min) eval_duty_pct={:.2} eval_total_cpu_pct={:.2} adapt_pos={} adapt_fp={}",
                    interval.evals_delta,
                    interval.evals_per_min.unwrap_or(0.0),
                    interval.eval_duty_pct,
                    interval.eval_total_cpu_pct,
                    snap.adapt_pos,
                    snap.adapt_fp
                );
            }
            _ => {}
        }
        self.sync_false_wake_shown();
        let (cur_mask, cur_media_snr, _) = self.d.mic.reflex_context();
        let (_, want_mask, want_media_snr) = self.reflex_context(self.phase);
        if self.d.mic.stop_listening() != self.stop_wanted(self.phase)
            || cur_mask != want_mask
            || cur_media_snr != want_media_snr
        {
            self.sync_mic_guards();
        }
        let unix = now_unix();
        if self.dnd_until.is_some_and(|until| unix >= until as f64) {
            self.set_dnd(None);
            self.ui(UiCommand::DoNotDisturb(None));
        }
        if (self.d.timers.in_final_seconds(unix)
            || self
                .quack
                .runtime()
                .ctx
                .timers
                .in_final_seconds(crate::timers::FINAL_SECONDS))
            && final_tick_allowed(self.phase, self.speaker_busy(), self.dnd(), self.night())
        {
            self.cue("tick");
        }
        self.save_volume(Duration::from_secs(1));
        if !self.speaker_busy()
            && !self.dnd()
            && let Some((_, announcement)) = self.quack_pending_ready.pop_front()
        {
            self.ui(UiCommand::PackReady(announcement.clone()));
        }
        if self.phase == Phase::Error && self.error_until.is_some_and(|t| now >= t) {
            self.error_until = None;
            self.go_idle();
        }
        if self.phase == Phase::Listening
            && self.duplex.is_mic_paused()
            && !self.duplex.is_media_playing()
        {
            if self.quack_voice.is_none() {
                self.go_idle();
            } else if let Some(started_at) = self.mic_pause_started_at {
                let elapsed = now.saturating_duration_since(started_at);
                let sounds_inactive = self
                    .quack
                    .runtime()
                    .ctx
                    .sounds
                    .active()
                    .is_none_or(|s| !s.playing || s.audio_stopped);
                if (sounds_inactive && elapsed >= PAUSED_LISTENING_RECOVERY_TIMEOUT)
                    || elapsed >= Duration::from_secs(6)
                {
                    self.mic_pause_started_at = None;
                    log::warn!(
                        event = "quack_paused_listening_recovered",
                        sounds_inactive = sounds_inactive;
                        "Recovering wedged Listening + paused mic without active Sound Pack"
                    );
                    if self.mic_switch_off {
                        self.finish_quack_idle();
                    } else {
                        self.resume_quack_listening(false);
                    }
                }
            }
        }
        if self.phase == Phase::Thinking
            && !self.duplex.is_media_playing()
            && let Some(started_at) = self.thinking_started_at
            && now.saturating_duration_since(started_at) >= THINKING_STALL_TIMEOUT
        {
            let elapsed_ms = now.saturating_duration_since(started_at).as_millis() as u64;
            self.thinking_started_at = None;
            log::warn!(
                event = "quack_thinking_stall_recovered",
                elapsed_ms = elapsed_ms;
                "Recovering silent Phase::Thinking stall after {} ms without reply/tool progress",
                elapsed_ms
            );
            if let Some(handle) = self.quack_voice.take() {
                self.settle_wake_feedback_before_handle_replace(Some(&handle), now);
                handle.cancel(&self.quack);
            }
            self.duplex.on_voice_done();
            self.go_idle();
        }
        self.tick_thinking_chime(now);
        // Keep UI voice phase strictly synced with live session state so the voice bar is never
        // invisible while a live voice session is active.
        if self.quack_voice.is_some()
            && !self.phase.in_conversation()
            && self.phase != Phase::Ringing
        {
            let synced_phase = match self.duplex.state() {
                crate::duplex::DuplexState::Speaking { .. } => Phase::Speaking,
                crate::duplex::DuplexState::Thinking { .. } => Phase::Thinking,
                _ => Phase::Listening,
            };
            log::warn!(
                event = "quack_voice_phase_resynced",
                from = self.phase.name(),
                to = synced_phase.name();
                "Resyncing UI voice phase {} -> {} while live voice session is active",
                self.phase.name(),
                synced_phase.name()
            );
            self.set_phase(synced_phase);
        }
        if self.phase == Phase::Listening && self.quack.game_audio_active() {
            self.duplex.on_game_audio(now);
        }
        self.observe_wake_voice_connected(now);
        self.flush_pending_thinking_if_due(now);
        if self.phase == Phase::Listening
            && self.duplex.is_listen_expired(now)
            && self.duplex.is_media_origin_followup()
            && self.duplex.is_followup_speech_confirmed()
            && !self.listening_gate.is_pause_held()
            && self
                .listening_gate
                .trailing_nonspeech_after_speech()
                .is_some_and(|n| n < LOCAL_VAD_EOS_UNVOICED_FRAMES)
            && self
                .vad
                .verify_speech_burst(self.local_eos_grace.recent_pcm_contiguous(), true)
            && self
                .duplex
                .on_user_activity(now)
                .is_some_and(|deadline| deadline > now)
        {
            self.local_eos_grace.refund();
            log::info!(
                event = "quack_followup_active_speech_extended",
                media_origin = true;
                "Extended confirmed post-media follow-up for active Silero-verified speech within hard cap"
            );
        }
        if self.phase == Phase::Listening
            && self.duplex.is_listen_expired(now)
            && !self.local_eos_grace.should_defer_expiry(
                self.duplex.epoch(),
                now,
                self.duplex.is_wake_no_speech_expired(now)
                    || self.duplex.is_barge_in_no_speech_expired(now),
                self.listening_gate.is_locally_confirmed(),
                self.duplex.is_media_origin_followup(),
            )
            && !self.should_defer_wake_connect_grace(now)
        {
            let mut dead_air_retract = false;
            let speech_seen_without_reply = if self.duplex.is_wake_no_speech_expired(now) {
                log::info!(
                    event = "quack_wake_no_speech_retract";
                    "Quack wake retracted quietly after dead-air timeout (no speech detected)"
                );
                dead_air_retract = true;
                false
            } else if self.duplex.is_barge_in_no_speech_expired(now) {
                log::info!(
                    event = "quack_barge_in_no_speech_retract";
                    "Quack barge-in retracted quietly after false-interruption timeout (no speech detected)"
                );
                if let Some(handle) = self.quack_voice.as_ref() {
                    handle.mark_local_barge_in_retracted();
                }
                false
            } else {
                let ms_since_media_ended = self
                    .media_ended_at
                    .map(|t| now.saturating_duration_since(t).as_millis() as u64);
                let trailing_nonspeech = self
                    .listening_gate
                    .trailing_nonspeech_after_speech()
                    .map(|n| n as u64);
                let grace_spent = self.local_eos_grace.is_spent_for(self.duplex.epoch());
                log::info!(
                    event = "quack_followup_idle_timeout",
                    media_origin = self.duplex.is_media_origin_followup(),
                    peak_ms = self.followup_peak_sustained_ms as u64,
                    peak_prob = self.followup_peak_prob as f64,
                    peak_rms_dbfs = self.followup_peak_rms_dbfs as f64,
                    noise_floor_dbfs = self.vad.noise_floor_dbfs() as f64,
                    peak_coincident_windows = self.followup_peak_coincident_windows as u64,
                    harmonic_voiced_windows = self.followup_harmonic_voiced_windows as u64,
                    ms_since_media_ended = ms_since_media_ended,
                    trailing_nonspeech = trailing_nonspeech,
                    grace_spent = grace_spent;
                    "Quack multi-turn follow-up timed out (peak_ms={}, peak_prob={:.2}, peak_rms={:.1}dBFS, floor={:.1}dBFS, crisp_win={}, harm_win={}, ms_since_media={:?}, trailing_nonspeech={:?}, grace_spent={})",
                    self.followup_peak_sustained_ms,
                    self.followup_peak_prob,
                    self.followup_peak_rms_dbfs,
                    self.vad.noise_floor_dbfs(),
                    self.followup_peak_coincident_windows,
                    self.followup_harmonic_voiced_windows,
                    ms_since_media_ended,
                    trailing_nonspeech,
                    grace_spent
                );
                self.followup_peak_sustained_ms = 0;
                self.followup_peak_prob = 0.0;
                self.followup_peak_rms_dbfs = f32::NEG_INFINITY;
                self.followup_peak_coincident_windows = 0;
                self.followup_harmonic_voiced_windows = 0;
                self.chime_on_followup_timeout();
                !self.duplex.is_followup() || self.listening_gate.is_speech_seen()
            };
            let should_auto_recover = speech_seen_without_reply
                && !self.wedged_resume_retried
                && self.quack_voice.as_ref().is_some_and(|handle| {
                    handle.was_resumed() && handle.has_wedged_resume_evidence()
                })
                && self.quack.has_voice_api_key();
            if should_auto_recover {
                self.recover_wedged_resumed_session();
            } else {
                self.finish_quack_idle_with_options(
                    speech_seen_without_reply,
                    dead_air_retract,
                    now,
                );
            }
        }
        let _ = self.step_idle_state_at(now);
        if now.duration_since(self.last_stats) >= self.cfg.stats_every {
            self.stats_line();
        }
    }

    fn music_fade_owner(&self) -> Option<(Option<String>, u64)> {
        let music_svc = &self.quack.runtime().ctx.music;
        let music = music_svc.now_playing();
        music.playing.then(|| (music.active_provider_id, music_svc.playback_session_epoch()))
    }

    fn release_music_sleep_fade(&mut self) {
        if self.music_sleep_fade_start.take().is_some() {
            if let Some(v) = &self.d.volume {
                v.apply_rail_gains(&self.d.player, self.night(), self.cfg.night_voice_cap_pct);
            } else {
                self.d.player.set_rail_gain(audio::AudioRail::Media, 1.0);
            }
        }
    }

    fn cancel_music_sleep_fade(&mut self) {
        if self.music_sleep_fade_start.is_some() {
            let ambient = &self.quack.runtime().ctx.ambient;
            let state = ambient.state();
            if state.fade_started && state.sleep_target == Some(quack_agent::ambient::SleepTarget::Music) {
                ambient.set_sleep_timer(quack_agent::ambient::SleepTarget::Music, None, 0);
            }
            self.release_music_sleep_fade();
        }
    }

    fn tick_ambient_and_music_sleep(&mut self, now: Instant) {
        let night_active = self.night();
        let cap = self.cfg.night_voice_cap_pct;
        let unix_ms = (now_unix() * 1000.0) as u64;
        if let Some((_, owner)) = &self.music_sleep_fade_start {
            let ambient = &self.quack.runtime().ctx.ambient;
            let timer = ambient.state();
            if !timer.fade_started || timer.sleep_target != Some(quack_agent::ambient::SleepTarget::Music) {
                self.release_music_sleep_fade();
            } else if self.music_fade_owner().as_ref() != Some(owner) {
                self.cancel_music_sleep_fade();
            }
        }
        let action = self
            .quack
            .runtime()
            .ctx
            .ambient
            .tick_sleep_timer(unix_ms);
        match action {
            quack_agent::ambient::SleepTimerAction::BeginLogFade30s {
                target: quack_agent::ambient::SleepTarget::Music,
                ..
            } => {
                self.music_sleep_fade_start = self.music_fade_owner().map(|owner| (now, owner));
                if self.music_sleep_fade_start.is_none() {
                    self.quack.runtime().ctx.ambient.set_sleep_timer(
                        quack_agent::ambient::SleepTarget::Music, None, unix_ms,
                    );
                }
            }
            quack_agent::ambient::SleepTimerAction::SilentStop { target, .. } => {
                let fade_epoch = self.music_sleep_fade_start.as_ref().map(|(_, (_, ep))| *ep);
                self.release_music_sleep_fade();
                if target == quack_agent::ambient::SleepTarget::Music {
                    if let Some(epoch) = fade_epoch.or_else(|| self.music_fade_owner().map(|(_, ep)| ep)) {
                        self.quack.stop_local_music_if_epoch(epoch);
                    } else {
                        self.quack.stop_local_music();
                    }
                }
            }
            _ => {}
        }
        if let Some((start, _)) = &self.music_sleep_fade_start {
            let t = (now.saturating_duration_since(*start).as_secs_f32() / 30.0).clamp(0.0, 1.0);
            let base_media = self
                .d
                .volume
                .as_ref()
                .and_then(|v| {
                    v.rail_gains(night_active, cap)
                        .into_iter()
                        .find_map(|(r, g)| (r == audio::AudioRail::Media).then_some(g))
                })
                .unwrap_or(1.0);
            self.d
                .player
                .set_rail_gain(audio::AudioRail::Media, (base_media * 10f32.powf(-3.0 * t)).clamp(0.0, 1.0));
        }
    }

    fn tick_sunrise_ramp(&mut self) {
        if self.focus_mode.is_sleep() || self.phase == Phase::Ringing {
            if self.phase == Phase::Ringing {
                self.sunrise_last_pct = None;
                self.sunrise_dismissed = false;
            }
            return;
        }
        let seq = crate::ui::screen::user_activity_seq();
        let Some(progress) = self.d.alarms.sunrise_progress(crate::alarms::Now::local()) else {
            self.sunrise_dismissed = false;
            self.sunrise_activity_seq = seq;
            self.sunrise_last_pct = None;
            return;
        };
        if self.sunrise_last_pct.is_none() {
            self.sunrise_activity_seq = seq;
        } else if seq != self.sunrise_activity_seq {
            self.sunrise_dismissed = true;
        }
        if self.sunrise_dismissed {
            return;
        }
        let pct = (10.0 + progress * 60.0).round().clamp(10.0, 70.0) as u8;
        if Some(pct) != self.sunrise_last_pct {
            self.sunrise_last_pct = Some(pct);
            self.ui(UiCommand::Brightness {
                percent: pct,
                reveal: false,
            });
        }
    }

    fn wave_tick(&mut self) {
        let bars: Vec<f32> = match self.phase {
            Phase::Speaking => {
                let lvl = self.d.player.output_level();
                if self.wave.len() == BARS / 2 {
                    self.wave.pop_back();
                }
                self.wave.push_front(level_to_bar(lvl.rms_dbfs));
                mirror(&self.wave)
            }
            Phase::Listening => mirror(&self.wave),
            _ => thinking_wave(self.wave_t0.elapsed().as_secs_f64()),
        };
        self.ui(UiCommand::Wave(bars));
    }

    fn stats_line(&mut self) {
        let wall = self.last_stats.elapsed().as_secs_f64().max(1e-3);
        self.last_stats = Instant::now();
        let cpu = audio::process_cpu_seconds();
        let cpu_pct = (cpu - self.last_cpu) / wall * 100.0;
        self.last_cpu = cpu;
        let audio = self.d.audio.as_ref();
        let a = audio
            .and_then(|a| a.lock().ok()?.as_ref().map(audio::Audio::stats))
            .unwrap_or_default();
        let w = self
            .d
            .wake_stats
            .lock()
            .ok()
            .and_then(|g| *g)
            .unwrap_or_default();
        let wake_snap = crate::wake_thread::wake_telemetry_snapshot();
        let aec_erle_db = self.latest_aec_erle_db();
        if let Some(erle_db) = aec_erle_db {
            let erle_rounded = (f64::from(erle_db) * 100.0).round() / 100.0;
            log::info!(
                target: "quack::stats",
                event = "stats",
                phase = self.phase.name(),
                cpu_pct = (cpu_pct * 100.0).round() / 100.0,
                rss_mb = rss_mb(),
                underruns = a.underruns,
                overruns = a.overruns,
                recoveries = a.recoveries,
                capture_dropped = a.capture_dropped,
                playback_cpu_s = a.playback_cpu_s,
                capture_cpu_s = a.capture_cpu_s,
                queued_ms = a.queued_ms.unwrap_or(-1.0),
                pcm_open = a.pcm_open,
                wake_invocations = w.invocations,
                wake_detections = w.detections,
                wake_cpu_s = w.cpu_s,
                wake_audio_s = w.samples as f64 / 16000.0,
                eval_duty_pct = wake_snap.eval_duty_pct as f64,
                eval_total_cpu_pct = wake_snap.eval_total_cpu_pct as f64,
                aec_erle_db = erle_rounded,
                aec_linear_erle_db = a.aec_shadow_erle_db.unwrap_or(-1.0),
                aec_linear_delay_ms = a.aec_shadow_delay_ms.unwrap_or(-1.0),
                aec_linear_resets = a.aec_shadow_path_resets,
                aec_rescue_blocks = a.aec_shadow_rescue_blocks,
                timers = self.d.timers.len() as u64;
                "stats"
            );
        } else {
            log::info!(
                target: "quack::stats",
                event = "stats",
                phase = self.phase.name(),
                cpu_pct = (cpu_pct * 100.0).round() / 100.0,
                rss_mb = rss_mb(),
                underruns = a.underruns,
                overruns = a.overruns,
                recoveries = a.recoveries,
                capture_dropped = a.capture_dropped,
                playback_cpu_s = a.playback_cpu_s,
                capture_cpu_s = a.capture_cpu_s,
                queued_ms = a.queued_ms.unwrap_or(-1.0),
                pcm_open = a.pcm_open,
                wake_invocations = w.invocations,
                wake_detections = w.detections,
                wake_cpu_s = w.cpu_s,
                wake_audio_s = w.samples as f64 / 16000.0,
                eval_duty_pct = wake_snap.eval_duty_pct as f64,
                eval_total_cpu_pct = wake_snap.eval_total_cpu_pct as f64,
                timers = self.d.timers.len() as u64;
                "stats"
            );
        }
    }

    fn shutdown(&mut self) {
        if let Some(handle) = self.quack_voice.take() {
            handle.cancel(&self.quack);
        }
        self.d.mic.set(MicMode::Off);
        self.save_volume(Duration::ZERO);
        self.stats_line();
        if let Some(m) = self.d.music.take() {
            m.shutdown();
        }
        log::info!(event = "core_stopped"; "core stopped");
    }
}

/// The morning do not disturb lasts until (local time).
#[cfg(test)]
const MORNING_HOUR: i64 = 7;

/// The next 07:00 after `now`, given the local time of day `local` (seconds since midnight).
/// A daylight saving change that night moves it by an hour: harmless for "until the morning".
#[cfg(test)]
fn next_morning(now: i64, local: i64) -> u64 {
    let at = now - local + MORNING_HOUR * 3600;
    (if at <= now { at + 86_400 } else { at }) as u64
}

/// Default expiration for do-not-disturb based on local time.
#[cfg(test)]
fn dnd_default_until(now: i64, local: i64) -> u64 {
    let hour = local / 3600;
    if !(MORNING_HOUR..21).contains(&hour) {
        next_morning(now, local)
    } else {
        (now + 3600) as u64
    }
}

/// The soft tick of a timer's last seconds: only on the quiet home (not over a conversation,
/// the bell or anything else playing), never with do not disturb or at night.
fn final_tick_allowed(phase: Phase, speaker_busy: bool, dnd: bool, night: bool) -> bool {
    matches!(phase, Phase::Home | Phase::Offline) && !speaker_busy && !dnd && !night
}

/// Newest level in the centre, older ones outwards on both sides.
fn mirror(hist: &VecDeque<f32>) -> Vec<f32> {
    let half: Vec<f32> = (0..BARS / 2)
        .map(|i| hist.get(i).copied().unwrap_or(0.0))
        .collect();
    half.iter().rev().chain(half.iter()).copied().collect()
}

/// A slow, low wobble while Home Assistant thinks (as companion-sim's).
pub fn thinking_wave(t: f64) -> Vec<f32> {
    let half: Vec<f32> = (0..BARS / 2)
        .map(|i| {
            let k = i as f64 / (BARS / 2) as f64;
            let env = (1.0 - k).powf(1.5);
            let wob = 0.5
                + 0.5
                    * (std::f64::consts::TAU * (t * 0.5) + i as f64 * 0.9).sin()
                    * (t * 0.66 + i as f64).cos();
            (0.12 * env * wob) as f32
        })
        .collect();
    half.iter().rev().chain(half.iter()).copied().collect()
}

/// Resident memory from /proc/self/statm.
pub fn rss_mb() -> f64 {
    let pages = std::fs::read_to_string("/proc/self/statm")
        .ok()
        .and_then(|s| {
            s.split_whitespace()
                .nth(1)
                .and_then(|v| v.parse::<f64>().ok())
        })
        .unwrap_or(0.0);
    // SAFETY: sysconf only reads a constant.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(1) as f64;
    (pages * page / 1048576.0 * 10.0).round() / 10.0
}

fn quack_voice_thinking_applies(phase: Phase, live_turn: bool) -> bool {
    live_turn && phase == Phase::Listening
}

/// Whether `on_mic` keeps streaming mic frames outside `Phase::Listening` during a live Quack
/// session: always while `Thinking` (server VAD / barge-in), and also while `Speaking` when
/// playback-gated WebRTC AEC3 (`aec_enabled`) cancels speaker echo for full-duplex barge-in.
fn quack_bg_mic_stream_allowed(phase: Phase, live_turn: bool, aec_enabled: bool) -> bool {
    live_turn && (phase == Phase::Thinking || (phase == Phase::Speaking && aec_enabled))
}

/// Normalizes wake-word language hints for multilingual households:
/// the shared `"hey_quack"` wake word is language-agnostic across all spoken languages, so its
/// default `"en"` metadata must not bias multilingual households away from Hebrew/Russian/etc.,
/// whereas explicit non-`hey_quack` localized wake words preserve their language hint.
fn effective_wake_language_hint(
    wake_id: &str,
    language_hint: Option<&str>,
    spoken_languages_count: usize,
) -> Option<String> {
    let hint = language_hint.map(str::trim).filter(|s| !s.is_empty())?;
    if wake_id.eq_ignore_ascii_case("hey_quack")
        && hint.eq_ignore_ascii_case("en")
        && spoken_languages_count > 1
    {
        return None;
    }
    Some(hint.to_string())
}

/// Whether a wake word heard during `Speaking` barges into the live Quack session
/// (`Thinking` is excluded so stale/echo wake detections never tear down an in-flight turn).
fn quack_wake_barge_in_allowed(phase: Phase, quack_mode: bool) -> bool {
    quack_mode && phase == Phase::Speaking
}

impl Drop for Core {
    fn drop(&mut self) {
        if let Some(handle) = self.quack_voice.take() {
            handle.cancel(&self.quack);
        }
        self.quack.flush_telemetry_sync();
    }
}

#[cfg(all(test, feature = "qa"))]
#[path = "core_evening_regressions.rs"]
mod evening_regressions;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quack_bg_mic_stream_enables_full_duplex_speaking_only_with_aec() {
        // Without AEC: Thinking streams, Speaking stays paused to prevent speaker echo feedback.
        assert!(quack_bg_mic_stream_allowed(Phase::Thinking, true, false));
        assert!(!quack_bg_mic_stream_allowed(Phase::Speaking, true, false));
        // With WebRTC AEC3: Speaking stays full-duplex for instant human-style barge-in.
        assert!(quack_bg_mic_stream_allowed(Phase::Thinking, true, true));
        assert!(quack_bg_mic_stream_allowed(Phase::Speaking, true, true));
        // Never streams without an active live voice turn or in idle phases.
        assert!(!quack_bg_mic_stream_allowed(Phase::Speaking, false, true));
        assert!(!quack_bg_mic_stream_allowed(Phase::Home, true, true));
    }

    #[test]
    fn quack_wake_word_barges_in_during_speaking_but_not_thinking() {
        assert!(quack_wake_barge_in_allowed(Phase::Speaking, true));
        assert!(!quack_wake_barge_in_allowed(Phase::Thinking, true));
        assert!(!quack_wake_barge_in_allowed(Phase::Speaking, false));
        assert!(!quack_wake_barge_in_allowed(Phase::Listening, true));
    }

    #[test]
    fn quack_voice_thinking_only_from_listening_with_a_live_turn() {
        assert!(quack_voice_thinking_applies(Phase::Listening, true));
        assert!(!quack_voice_thinking_applies(Phase::Listening, false));
        for p in [
            Phase::Home,
            Phase::Thinking,
            Phase::Speaking,
            Phase::Error,
            Phase::Offline,
            Phase::Ringing,
        ] {
            assert!(!quack_voice_thinking_applies(p, true), "{p:?}");
        }
    }

    #[cfg(feature = "qa")]
    #[test]
    fn due_local_timer_rings_through_the_headless_mixer() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.paths.state_dir = dir.path().display().to_string();
        let mut runtime = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        runtime.youtube_service = Some(Arc::new(quack_agent::youtube::YouTubeService::with_fixture()));
        let quack = crate::quack_bridge::QuackApplianceController::from_config_with_override(
            &config,
            Some(runtime),
        )
        .unwrap();
        let (core_tx, _) = std::sync::mpsc::channel();
        let (ui, commands) = std::sync::mpsc::channel();
        let player = audio::Player::headless(48_000);
        let mut core = Core::new(
            CoreConfig::default(),
            Deps {
                player: player.clone(),
                ui,
                mic: Arc::new(MicControl::default()),
                audio: None,
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: None,
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            quack,
            core_tx,
        );

        core.handle(CoreEvent::Ui(UiEvent::TimerStart(0, Some("Timer".into()))));
        core.tick();
        assert!(
            commands
                .try_iter()
                .any(|c| c == UiCommand::View(Phase::Ringing))
        );
        assert!(
            player
                .render_frames(12_000, 1)
                .iter()
                .any(|sample| *sample != 0)
        );

        core.handle(CoreEvent::Ui(UiEvent::Stop));
        assert_eq!(core.phase, Phase::Home);
        assert!(core.d.timers.is_empty());
    }

    #[cfg(feature = "qa")]
    #[test]
    fn quack_agent_voice_timer_rings_and_stops_on_stop_word_without_wake_word() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.paths.state_dir = dir.path().display().to_string();
        let mut runtime = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        runtime.youtube_service = Some(Arc::new(quack_agent::youtube::YouTubeService::with_fixture()));
        let quack = crate::quack_bridge::QuackApplianceController::from_config_with_override(
            &config,
            Some(runtime),
        )
        .unwrap();
        let (core_tx, _) = std::sync::mpsc::channel();
        let (ui, commands) = std::sync::mpsc::channel();
        let player = audio::Player::headless(48_000);
        let mic = Arc::new(MicControl::default());
        let mut core = Core::new(
            CoreConfig {
                stop_word_enabled: true,
                ..Default::default()
            },
            Deps {
                player: player.clone(),
                ui,
                mic: Arc::clone(&mic),
                audio: None,
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: None,
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            Arc::clone(&quack),
            core_tx,
        );

        let idle_turn = quack.runtime().ctx.sessions.current_turn_id();
        // Do not arm the local alarm detector for voice UI phases.
        for phase in [Phase::Listening, Phase::Thinking, Phase::Speaking] {
            core.set_phase(phase);
            assert!(!mic.stop_listening(), "detector armed in {phase:?}");
        }
        core.set_phase(Phase::Home);

        // Schedule a voice/agent timer that is already due in `TimerStore`.
        let past_unix = now_unix() as i64 - 10;
        quack
            .runtime()
            .ctx
            .timers
            .set_at_unix(5, Some("Pasta".into()), past_unix)
            .unwrap();
        assert!(!mic.stop_listening());

        core.tick();

        assert!(
            quack.runtime().ctx.timers.list().is_empty(),
            "due agent timer should be drained into core ringing"
        );
        assert_eq!(core.phase, Phase::Ringing);
        assert!(
            mic.stop_listening(),
            "stop-word listening must turn on while timer rings"
        );
        assert_eq!(mic.mode(), MicMode::Wake);
        let cmds: Vec<UiCommand> = commands.try_iter().collect();
        assert!(cmds.contains(&UiCommand::View(Phase::Ringing)));
        assert!(cmds.contains(&UiCommand::Messages(vec![(
            "Pasta".into(),
            "timer".into()
        )])));
        assert!(
            player
                .render_frames(12_000, 1)
                .iter()
                .any(|sample| *sample != 0),
            "expected audible bell samples on headless mixer"
        );

        // Saying simply "stop" (without wake word) silences the bell and returns to idle home.
        core.handle(CoreEvent::StopWord(wakeword::Detection {
            name: "stop".into(),
            probability: 0.94,
            at: Duration::from_secs(1),
            at_samples: 16_000,
        }));
        assert_eq!(core.phase, Phase::Home);
        assert!(
            !mic.stop_listening(),
            "stop-word listening must turn off once bell stops"
        );
        assert!(core.bell.is_none());
        assert!(core.ringing.is_empty());
        assert!(core.d.timers.is_empty());
        let after: Vec<UiCommand> = commands.try_iter().collect();
        assert!(after.contains(&UiCommand::View(Phase::Home)));
        assert!(after.contains(&UiCommand::Messages(Vec::new())));

        // Negative control: stray StopWord while idle home is a no-op.
        core.handle(CoreEvent::StopWord(wakeword::Detection {
            name: "stop".into(),
            probability: 0.91,
            at: Duration::from_secs(2),
            at_samples: 32_000,
        }));
        assert_eq!(core.phase, Phase::Home);
        assert!(!mic.stop_listening());

        // With the microphone off, touch still stops a second bell.
        core.on_mic_switch(false, false);
        quack.runtime().ctx.timers
            .set_at_unix(5, Some("Second timer".into()), past_unix)
            .unwrap();
        core.tick();
        assert_eq!(core.phase, Phase::Ringing);
        assert_eq!(mic.mode(), MicMode::Off);
        core.handle(CoreEvent::StopWord(wakeword::Detection {
            name: "stop".into(),
            probability: 0.99,
            at: Duration::from_secs(3),
            at_samples: 48_000,
        }));
        assert_eq!(core.phase, Phase::Ringing, "ignore stale detections while muted");
        core.handle(CoreEvent::Ui(UiEvent::Stop));
        assert_eq!(core.phase, Phase::Home);
        assert!(core.quack_voice.is_none());
        assert_eq!(quack.runtime().ctx.sessions.current_turn_id(), idle_turn);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn due_quack_timer_preempts_idle_followup_listening_to_ring_immediately() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.paths.state_dir = dir.path().display().to_string();
        let mut runtime = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        runtime.youtube_service = Some(Arc::new(quack_agent::youtube::YouTubeService::with_fixture()));
        let quack = crate::quack_bridge::QuackApplianceController::from_config_with_override(
            &config,
            Some(runtime),
        )
        .unwrap();
        let (core_tx, _) = std::sync::mpsc::channel();
        let (ui, _commands) = std::sync::mpsc::channel();
        let mic = Arc::new(MicControl::default());
        let mut core = Core::new(
            CoreConfig {
                stop_word_enabled: true,
                ..Default::default()
            },
            Deps {
                player: audio::Player::headless(48_000),
                ui,
                mic: Arc::clone(&mic),
                audio: None,
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: None,
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            Arc::clone(&quack),
            core_tx,
        );

        // Simulate sitting in post-turn calm idle follow-up listening after setting a short timer.
        core.resume_quack_listening(false);
        assert_eq!(core.phase, Phase::Listening);
        assert!(core.duplex.is_followup());
        assert_eq!(mic.mode(), MicMode::Stream);

        let past_unix = now_unix() as i64 - 6;
        quack
            .runtime()
            .ctx
            .timers
            .set_at_unix(5, Some("Eggs".into()), past_unix)
            .unwrap();

        core.tick();

        assert_eq!(core.phase, Phase::Ringing);
        assert!(!core.duplex.is_followup());
        assert_eq!(mic.mode(), MicMode::Wake);
        assert!(mic.stop_listening());

        core.handle(CoreEvent::StopWord(wakeword::Detection {
            name: "stop".into(),
            probability: 0.92,
            at: Duration::from_secs(1),
            at_samples: 16_000,
        }));
        assert_eq!(core.phase, Phase::Home);
        assert!(!mic.stop_listening());
    }

    #[test]
    fn phases_round_trip() {
        for p in [
            "home",
            "listening",
            "thinking",
            "speaking",
            "error",
            "offline",
            "ringing",
        ] {
            assert_eq!(Phase::parse(p).unwrap().name(), p);
        }
        assert!(Phase::parse("nope").is_none());
    }

    #[test]
    fn wave_shapes() {
        let mut h = VecDeque::new();
        h.push_front(1.0);
        let w = mirror(&h);
        assert_eq!(w.len(), BARS);
        assert_eq!(w[BARS / 2 - 1], 1.0);
        assert_eq!(w[BARS / 2], 1.0);
        assert_eq!(w[0], 0.0);
        assert_eq!(thinking_wave(1.0).len(), BARS);
        assert_eq!(level_to_bar(-60.0), 0.0);
        assert_eq!(level_to_bar(0.0), 1.0);
    }

    #[test]
    fn mic_control() {
        let m = MicControl::default();
        assert_eq!(m.mode(), MicMode::Wake);
        m.set(MicMode::Stream);
        assert_eq!(m.mode(), MicMode::Stream);
        m.request_reset();
        assert!(m.take_reset());
        assert!(!m.take_reset());
        assert_eq!(m.take_wake_sensitivity(), None);
        for s in [
            WakeSensitivity::Less,
            WakeSensitivity::Normal,
            WakeSensitivity::More,
        ] {
            m.set_wake_sensitivity(s);
            assert_eq!(m.take_wake_sensitivity(), Some(s));
            assert_eq!(m.take_wake_sensitivity(), None, "taken once");
        }
    }

    #[test]
    fn do_not_disturb_until() {
        let day = 86_400 * 1000; // a midnight (local time of day is given apart)
        // 22:30: until 07:00 tomorrow; 03:00: until 07:00 today; 10:00: an hour.
        assert_eq!(
            next_morning(day + 22 * 3600 + 1800, 22 * 3600 + 1800),
            (day + 86_400 + 7 * 3600) as u64
        );
        assert_eq!(
            next_morning(day + 3 * 3600, 3 * 3600),
            (day + 7 * 3600) as u64
        );
        assert_eq!(
            next_morning(day + 7 * 3600, 7 * 3600),
            (day + 86_400 + 7 * 3600) as u64
        );
        assert_eq!(
            dnd_default_until(day + 22 * 3600, 22 * 3600),
            (day + 86_400 + 7 * 3600) as u64
        );
        assert_eq!(
            dnd_default_until(day + 2 * 3600, 2 * 3600),
            (day + 7 * 3600) as u64
        );
        assert_eq!(
            dnd_default_until(day + 10 * 3600, 10 * 3600),
            (day + 11 * 3600) as u64
        );
        assert_eq!(
            dnd_default_until(day + 20 * 3600, 20 * 3600),
            (day + 21 * 3600) as u64
        );
        assert_eq!(
            dnd_default_until(day + 21 * 3600, 21 * 3600),
            (day + 86_400 + 7 * 3600) as u64
        );
    }

    #[test]
    fn final_ticks_only_on_a_quiet_home() {
        assert!(final_tick_allowed(Phase::Home, false, false, false));
        assert!(final_tick_allowed(Phase::Offline, false, false, false));
        assert!(
            !final_tick_allowed(Phase::Home, false, true, false),
            "do not disturb"
        );
        assert!(
            !final_tick_allowed(Phase::Home, false, false, true),
            "night"
        );
        assert!(
            !final_tick_allowed(Phase::Home, true, false, false),
            "speaker busy"
        );
        for p in [
            Phase::Listening,
            Phase::Thinking,
            Phase::Speaking,
            Phase::Ringing,
        ] {
            assert!(!final_tick_allowed(p, false, false, false), "{p:?}");
        }
    }

    #[cfg(feature = "qa")]
    #[test]
    fn cancelled_speaker_action_is_ignored_and_volume_up_recovers_from_mute() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.paths.state_dir = dir.path().display().to_string();
        let mut runtime = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        runtime.youtube_service = Some(Arc::new(quack_agent::youtube::YouTubeService::with_fixture()));
        let quack = crate::quack_bridge::QuackApplianceController::from_config_with_override(
            &config,
            Some(runtime),
        )
        .unwrap();
        let (core_tx, _) = std::sync::mpsc::channel();
        let (ui, commands) = std::sync::mpsc::channel();
        let player = audio::Player::headless(48_000);
        let volume = Volume::with_output(
            config.volume_config().curve,
            crate::volume::Output::Memory(0),
            Some(70),
        );
        let mut core = Core::new(
            CoreConfig::default(),
            Deps {
                player: player.clone(),
                ui,
                mic: Arc::new(MicControl::default()),
                audio: None,
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: Some(volume),
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            quack,
            core_tx,
        );
        let (reply, cancelled) = tokio::sync::oneshot::channel();
        drop(cancelled);
        core.handle(CoreEvent::SpeakerVolume(SpeakerVolumeAction::SetPercent(100), reply));
        assert_eq!(core.on_speaker_volume(SpeakerVolumeAction::Status).unwrap().percent, 70);
        assert!(core.on_speaker_volume(SpeakerVolumeAction::Mute).unwrap().muted);
        core.handle(CoreEvent::Volume(VolumeRequest::Step { dir: -1, repeat: false }));
        assert!(player.is_speaker_muted());
        core.handle(CoreEvent::Volume(VolumeRequest::Step { dir: 1, repeat: false }));
        assert!(!player.is_speaker_muted());
        assert_eq!(
            commands.try_iter().last(),
            Some(UiCommand::Volume { percent: 70, muted: false, reveal: true })
        );
    }

    #[test]
    fn relative_volume_moves_to_the_next_numbered_level_in_the_requested_direction() {
        assert_eq!(relative_volume(70, -1), 60);
        assert_eq!(relative_volume(65, -1), 60);
        assert_eq!(relative_volume(65, 1), 70);
        assert_eq!(relative_volume(65, 0), 65);
        assert_eq!(relative_volume(5, -1), 5);
        assert_eq!(relative_volume(5, 1), 10);
        assert_eq!(relative_volume(95, 10), 100);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn volume_down_and_slider_zero_mute_and_recover_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.paths.state_dir = dir.path().display().to_string();
        let mut runtime = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        runtime.youtube_service = Some(Arc::new(quack_agent::youtube::YouTubeService::with_fixture()));
        let quack = crate::quack_bridge::QuackApplianceController::from_config_with_override(
            &config,
            Some(runtime),
        )
        .unwrap();
        let (core_tx, _) = std::sync::mpsc::channel();
        let (ui, commands) = std::sync::mpsc::channel();
        let player = audio::Player::headless(48_000);
        let volume = Volume::with_output(
            config.volume_config().curve,
            crate::volume::Output::Memory(0),
            Some(10),
        );
        let mut core = Core::new(
            CoreConfig::default(),
            Deps {
                player: player.clone(),
                ui,
                mic: Arc::new(MicControl::default()),
                audio: None,
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: Some(volume),
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            quack,
            core_tx,
        );

        // Step down: 10% -> 5% -> Muted (0%).
        core.handle(CoreEvent::Volume(VolumeRequest::Step { dir: -1, repeat: false }));
        assert_eq!(
            commands.try_iter().last(),
            Some(UiCommand::Volume { percent: 5, muted: false, reveal: true })
        );
        assert!(!player.is_speaker_muted());

        core.handle(CoreEvent::Volume(VolumeRequest::Step { dir: -1, repeat: false }));
        assert!(player.is_speaker_muted());
        assert_eq!(
            commands.try_iter().last(),
            Some(UiCommand::Volume { percent: 0, muted: true, reveal: true })
        );

        // Step up from Muted -> 5% (unmuted).
        core.handle(CoreEvent::Volume(VolumeRequest::Step { dir: 1, repeat: false }));
        assert!(!player.is_speaker_muted());
        assert_eq!(
            commands.try_iter().last(),
            Some(UiCommand::Volume { percent: 5, muted: false, reveal: true })
        );

        // Drag slider to 0 -> Muted (0%).
        core.handle(CoreEvent::Volume(VolumeRequest::Set(0)));
        assert!(player.is_speaker_muted());
        assert_eq!(
            commands.try_iter().last(),
            Some(UiCommand::Volume { percent: 0, muted: true, reveal: false })
        );

        // Drag slider from 0 -> 30 -> unmuted at 30%.
        core.handle(CoreEvent::Volume(VolumeRequest::Set(30)));
        assert!(!player.is_speaker_muted());
        assert_eq!(
            commands.try_iter().last(),
            Some(UiCommand::Volume { percent: 30, muted: false, reveal: false })
        );

        // Voice Unmute when muted at 0% lifts to lowest audible step (5%) and unmutes.
        core.handle(CoreEvent::Volume(VolumeRequest::Set(0)));
        assert!(player.is_speaker_muted());
        let state = core.on_speaker_volume(SpeakerVolumeAction::Unmute).unwrap();
        assert_eq!(state.percent, 5);
        assert!(!state.muted);
        assert!(!player.is_speaker_muted());
    }

    #[test]
    fn core_new_honors_persisted_muted_and_unmute_clears_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.paths.state_dir = dir.path().display().to_string();
        let mut runtime = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        runtime.youtube_service = Some(Arc::new(quack_agent::youtube::YouTubeService::with_fixture()));
        let quack = crate::quack_bridge::QuackApplianceController::from_config_with_override(
            &config,
            Some(runtime),
        )
        .unwrap();
        quack
            .runtime()
            .ctx
            .settings
            .patch(quack_agent::state::SettingsPatch {
                muted: Some(true),
                ..Default::default()
            })
            .unwrap();
        assert!(quack.runtime().ctx.settings.get().muted);

        let (core_tx, _) = std::sync::mpsc::channel();
        let (ui, _commands) = std::sync::mpsc::channel();
        let player = audio::Player::headless(48_000);
        let volume = Volume::with_output(
            config.volume_config().curve,
            crate::volume::Output::Memory(0),
            Some(70),
        );
        let mut core = Core::new(
            CoreConfig::default(),
            Deps {
                player: player.clone(),
                ui,
                mic: Arc::new(MicControl::default()),
                audio: None,
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: Some(volume),
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            Arc::clone(&quack),
            core_tx,
        );
        assert!(
            player.is_speaker_muted(),
            "Core::new must apply persisted settings.muted on startup"
        );

        core.handle(CoreEvent::Volume(VolumeRequest::Step {
            dir: 1,
            repeat: false,
        }));
        assert!(!player.is_speaker_muted());
        assert!(!quack.runtime().ctx.settings.get().muted);

        let muted_state = core.on_speaker_volume(SpeakerVolumeAction::Mute).unwrap();
        assert!(muted_state.muted);
        assert!(player.is_speaker_muted());
        assert!(quack.runtime().ctx.settings.get().muted);

        let unmuted_state = core.on_speaker_volume(SpeakerVolumeAction::Unmute).unwrap();
        assert!(!unmuted_state.muted);
        assert!(!player.is_speaker_muted());
        assert!(!quack.runtime().ctx.settings.get().muted);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn qa_silence_captures_audiotap_on_persisted_muted_unit_and_restores_mute() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.paths.state_dir = dir.path().display().to_string();
        let mut runtime = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        runtime.youtube_service = Some(Arc::new(quack_agent::youtube::YouTubeService::with_fixture()));
        let quack = crate::quack_bridge::QuackApplianceController::from_config_with_override(
            &config,
            Some(runtime),
        )
        .unwrap();
        quack
            .runtime()
            .ctx
            .settings
            .patch(quack_agent::state::SettingsPatch {
                muted: Some(true),
                ..Default::default()
            })
            .unwrap();

        let (core_tx, _) = std::sync::mpsc::channel();
        let (ui, _commands) = std::sync::mpsc::channel();
        let player = audio::Player::headless(48_000);
        let volume = Volume::with_output(
            config.volume_config().curve,
            crate::volume::Output::Memory(0),
            Some(70),
        );
        let mut core = Core::new(
            CoreConfig::default(),
            Deps {
                player: player.clone(),
                ui,
                mic: Arc::new(MicControl::default()),
                audio: None,
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: Some(volume),
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            Arc::clone(&quack),
            core_tx,
        );
        assert!(player.is_speaker_muted());

        // Acquiring silent QA lease locks 0 dB hardware output before lifting digital speaker_muted
        // so AudioTap captures internal audio while physical output stays bit-exact 0i16.
        let s1 = quack.bump_qa_silence_seq();
        core.handle(CoreEvent::QaSilence {
            mute: true,
            tap_frames: 48_000,
            seq: s1,
        });
        assert!(player.is_silent_tap());
        assert!(!player.is_speaker_muted());

        // A stale earlier unmute event (`seq < s1`) must be ignored and leave silent_tap active.
        core.handle(CoreEvent::QaSilence {
            mute: false,
            tap_frames: 0,
            seq: s1 - 1,
        });
        assert!(player.is_silent_tap());

        let clip = audio::Clip::from_pcm(&[8_000i16; 1_920], 48_000).unwrap();
        player.play(&clip);
        let hw_out = player.render_frames(960, 1);
        assert!(hw_out.iter().all(|&s| s == 0), "hardware output must remain bit-exact 0i16");
        assert!(
            player.tap_snapshot().nonzero_frames > 0,
            "AudioTap must observe non-zero internal audio even on persisted muted units"
        );

        // Renewing an already-active QA lease must not clobber mid-QA mute tests.
        assert!(core.on_speaker_volume(SpeakerVolumeAction::Mute).unwrap().muted);
        assert!(player.is_speaker_muted());
        let s2 = quack.bump_qa_silence_seq();
        core.handle(CoreEvent::QaSilence {
            mute: true,
            tap_frames: 48_000,
            seq: s2,
        });
        assert!(player.is_speaker_muted());

        // Releasing QA lease restores persisted mute before releasing silent_tap.
        let s3 = quack.bump_qa_silence_seq();
        core.handle(CoreEvent::QaSilence {
            mute: false,
            tap_frames: 0,
            seq: s3,
        });
        assert!(!player.is_silent_tap());
        assert!(player.is_speaker_muted());
    }

    #[test]
    fn voice_start_error_notice_formats_missing_provider_keys() {
        assert_eq!(
            voice_start_error_notice(
                "missing voice API key for provider 'gemini' (not in ai-auth.json or env GEMINI_API_KEY)"
            )
            .as_deref(),
            Some("Voice needs a Gemini API key — add it in Phone Companion.")
        );
        assert_eq!(
            voice_start_error_notice(
                "missing voice API key for provider 'openai' (not in ai-auth.json or env OPENAI_API_KEY)"
            )
            .as_deref(),
            Some("Voice needs an OpenAI API key — add it in Phone Companion.")
        );
        assert_eq!(
            voice_start_error_notice(
                "missing voice API key for provider 'anthropic' (not in ai-auth.json or env ANTHROPIC_API_KEY)"
            )
            .as_deref(),
            Some("Voice needs an Anthropic API key — add it in Phone Companion.")
        );
        assert_eq!(
            voice_start_error_notice(
                "missing voice API key for provider 'openrouter' (not in ai-auth.json or env OPENROUTER_API_KEY)"
            )
            .as_deref(),
            Some("Voice needs an OpenRouter API key — add it in Phone Companion.")
        );
        assert_eq!(voice_start_error_notice("network timeout"), None);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn missing_voice_api_key_does_not_enter_error_and_surfaces_calm_notice() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.paths.state_dir = dir.path().display().to_string();
        config.quack.api_key_env = "QUACK_TEST_CORE_MISSING_VOICE_KEY".into();
        let mut runtime = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        runtime.youtube_service = Some(Arc::new(quack_agent::youtube::YouTubeService::with_fixture()));
        let quack = crate::quack_bridge::QuackApplianceController::from_config_with_override(
            &config,
            Some(runtime),
        )
        .unwrap();
        let (core_tx, _) = std::sync::mpsc::channel();
        let (ui, commands) = std::sync::mpsc::channel();
        let mic = Arc::new(MicControl::default());
        let mut core = Core::new(
            CoreConfig::default(),
            Deps {
                player: audio::Player::headless(48_000),
                ui,
                mic: Arc::clone(&mic),
                audio: None,
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: None,
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            Arc::clone(&quack),
            core_tx,
        );
        // Drain initial startup UI commands.
        let _: Vec<_> = commands.try_iter().collect();
        let initial_turn = quack.runtime().ctx.sessions.current_turn_id();

        // 1. Tap Talk without AI credentials: stays on Home, zero wake/error cues, calm setup notice.
        core.handle(CoreEvent::Ui(UiEvent::Talk));

        assert_eq!(core.phase, Phase::Home);
        assert!(core.quack_voice.is_none());
        assert!(core.summary.cues.is_empty(), "must not play wake or error chime");
        assert!(!core.summary.phases.contains(&Phase::Error));
        assert_eq!(quack.runtime().ctx.sessions.current_turn_id(), initial_turn);
        let emitted: Vec<UiCommand> = commands.try_iter().collect();
        assert!(!emitted.contains(&UiCommand::View(Phase::Error)));
        assert!(emitted.contains(&UiCommand::PackReady(
            "Voice needs a Gemini API key — add it in Phone Companion.".into()
        )));

        // 2. Wake word without AI credentials: stays on Home, returns mic to Wake, calm setup notice.
        core.handle(CoreEvent::WakeWord(wakeword::Detection {
            name: "okay_quack".into(),
            probability: 0.95,
            at: Duration::from_secs(1),
            at_samples: 16_000,
        }));
        assert_eq!(core.phase, Phase::Home);
        assert!(core.quack_voice.is_none());
        assert_eq!(mic.mode(), MicMode::Wake);
        assert!(core.summary.cues.is_empty());
        assert!(!core.summary.phases.contains(&Phase::Error));
        let wake_emitted: Vec<UiCommand> = commands.try_iter().collect();
        assert!(!wake_emitted.contains(&UiCommand::View(Phase::Error)));
        assert!(wake_emitted.contains(&UiCommand::PackReady(
            "Voice needs a Gemini API key — add it in Phone Companion.".into()
        )));
    }

    #[cfg(feature = "qa")]
    #[test]
    fn active_sound_keeps_mic_paused_across_speaking_and_resume_until_finished() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.paths.state_dir = dir.path().display().to_string();
        let mut runtime = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        runtime.youtube_service = Some(Arc::new(quack_agent::youtube::YouTubeService::with_fixture()));
        let quack = crate::quack_bridge::QuackApplianceController::from_config_with_override(
            &config,
            Some(runtime),
        )
        .unwrap();
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui, _commands) = std::sync::mpsc::channel();
        let player = audio::Player::headless(48_000);
        let mic = Arc::new(MicControl::default());
        let mut core = Core::new(
            CoreConfig {
                aec_enabled: true,
                stop_word_enabled: true,
                ..Default::default()
            },
            Deps {
                player,
                ui,
                mic: Arc::clone(&mic),
                audio: None,
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: None,
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            Arc::clone(&quack),
            core_tx,
        );

        let voice = Arc::new(crate::quack_qa::ScriptedVoice::default());
        quack.inject_qa_voice(voice.clone());
        core.handle(CoreEvent::Ui(UiEvent::Talk));
        assert!(core.quack_voice.is_some());
        assert_eq!(mic.mode(), MicMode::Stream);
        assert!(!core.duplex.is_mic_paused());
        assert!(!mic.stop_listening());
        assert!(!mic.local_barge_in_enabled());

        // Sound Pack begins playing: Gemini mic uplink pauses, while local wake/stop/barge-in stay armed.
        let sound_id = audio::SourceId(42);
        core.handle(CoreEvent::QuackSoundStarted(sound_id));
        assert_eq!(core.duplex.active_sound(), Some(sound_id));
        assert!(core.duplex.is_mic_paused());
        assert_eq!(mic.mode(), MicMode::Wake);
        assert!(mic.stop_listening());
        assert!(mic.local_barge_in_enabled());

        // Late QuackVoicePauseMic after QuackSoundStarted must keep local wake/stop/barge-in armed.
        core.handle(CoreEvent::QuackVoicePauseMic);
        assert!(core.duplex.is_mic_paused());
        assert_eq!(mic.mode(), MicMode::Wake);
        assert!(mic.stop_listening());
        assert!(mic.local_barge_in_enabled());

        // Even with `aec_enabled = true`, QuackVoiceSpeaking MUST NOT unpause the mic while a
        // Sound Pack clip is actively playing.
        core.handle(CoreEvent::QuackVoiceSpeaking);
        assert!(
            core.duplex.is_mic_paused(),
            "QuackVoiceSpeaking unpaused mic during active Sound Pack"
        );
        assert_eq!(
            mic.mode(),
            MicMode::Wake,
            "QuackVoiceSpeaking switched mic to Stream during active Sound Pack"
        );
        assert!(mic.stop_listening());
        assert!(mic.local_barge_in_enabled());

        // Likewise, QuackVoiceResumeListening MUST NOT unpause the mic while the Sound Pack plays.
        core.handle(CoreEvent::QuackVoiceResumeListening);
        assert!(
            core.duplex.is_mic_paused(),
            "QuackVoiceResumeListening unpaused mic during active Sound Pack"
        );
        assert_eq!(
            mic.mode(),
            MicMode::Wake,
            "QuackVoiceResumeListening switched mic to Stream during active Sound Pack"
        );

        // Once AudioEvent::Finished retires the Sound Pack, Core clears MediaPlaying and opens
        // a brief post-media follow-up window (`media_origin = true`).
        core.handle(CoreEvent::Audio(AudioEvent::Finished(sound_id)));
        assert_eq!(core.duplex.active_sound(), None);
        assert!(!core.duplex.is_mic_paused());
        assert_eq!(mic.mode(), MicMode::Stream);
        assert!(!mic.stop_listening());
        assert!(!mic.local_barge_in_enabled());
        assert_eq!(core.phase, Phase::Listening);
        assert!(core.duplex.is_followup());
        assert!(core.duplex.is_media_origin_followup());

        // Saying local "Stop" during a second Sound Pack immediately stops playback and resumes
        // conversational follow-up listening without waiting for the clip to finish.
        let sound_id2 = audio::SourceId(43);
        core.handle(CoreEvent::QuackSoundStarted(sound_id2));
        assert_eq!(core.duplex.active_sound(), Some(sound_id2));
        assert!(core.duplex.is_mic_paused());
        assert_eq!(mic.mode(), MicMode::Wake);
        assert!(mic.stop_listening());
        assert!(mic.local_barge_in_enabled());
        core.handle(CoreEvent::StopWord(wakeword::Detection {
            name: "stop".into(),
            probability: 0.95,
            at: Duration::from_secs(1),
            at_samples: 16_000,
        }));
        assert_eq!(core.duplex.active_sound(), None);
        assert!(!core.duplex.is_mic_paused());
        assert_eq!(mic.mode(), MicMode::Stream);
        assert!(!mic.stop_listening());
        assert!(!mic.local_barge_in_enabled());
        assert_eq!(core.phase, Phase::Listening);
        assert!(core.duplex.is_followup());
        assert!(!core.duplex.is_media_origin_followup());

        // Local neural-VAD barge-in during a third Sound Pack also stops playback and switches
        // cleanly into Listening (`MicMode::Stream`).
        let sound_id3 = audio::SourceId(44);
        core.handle(CoreEvent::QuackSoundStarted(sound_id3));
        assert_eq!(core.duplex.active_sound(), Some(sound_id3));
        assert!(mic.local_barge_in_enabled());
        core.handle(CoreEvent::LocalBargeIn {
            peak_prob: 0.94,
            sustained_ms: 272,
        });
        assert_eq!(core.duplex.active_sound(), None);
        assert_eq!(mic.mode(), MicMode::Stream);
        assert!(!mic.local_barge_in_enabled());
        assert_eq!(core.phase, Phase::Listening);

        core.handle(CoreEvent::Ui(UiEvent::Stop));
    }

    #[cfg(feature = "qa")]
    #[test]
    fn followup_deadline_extends_on_user_activity_and_neural_vad_speech_within_cap() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.paths.state_dir = dir.path().display().to_string();
        let mut runtime = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        runtime.youtube_service = Some(Arc::new(quack_agent::youtube::YouTubeService::with_fixture()));
        let quack = crate::quack_bridge::QuackApplianceController::from_config_with_override(
            &config,
            Some(runtime),
        )
        .unwrap();
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui, _commands) = std::sync::mpsc::channel();
        let mic = Arc::new(MicControl::default());
        let mut core = Core::new(
            CoreConfig {
                aec_enabled: true,
                ..Default::default()
            },
            Deps {
                player: audio::Player::headless(48_000),
                ui,
                mic: Arc::clone(&mic),
                audio: None,
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: None,
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            Arc::clone(&quack),
            core_tx,
        );

        let voice = Arc::new(crate::quack_qa::ScriptedVoice::default());
        quack.inject_qa_voice(voice);
        core.handle(CoreEvent::Ui(UiEvent::Talk));
        core.resume_quack_listening(false);
        assert!(core.duplex.is_followup());

        // A ten-second spoken chapter and recording can outlast the base
        // window. Its final seconds must still leave time for a first answer.
        let start = Instant::now();
        quack.set_game_audio_active(true);
        for secs in 1..=10 {
            core.tick_at(start + Duration::from_secs(secs));
            assert!(core.duplex.is_followup());
        }
        quack.set_game_audio_active(false);
        core.tick_at(start + Duration::from_secs(16));
        assert!(core.duplex.is_followup());
        assert!(!core.duplex.is_followup_speech_confirmed());

        // Pull deadline to 1 s from now as if 6 s elapsed silently.
        let now = Instant::now();
        let near_expiry = now + Duration::from_secs(1);
        core.duplex.set_listen_window_for_test(now, near_expiry);

        // Quiet room frames (~ -60 dBFS) and non-speech DC spikes must NOT extend follow-up.
        for idx in 0..8 {
            let quiet = vec![32i16; 320];
            core.handle(CoreEvent::MicFrame {
                frame: CaptureFrame {
                    level: audio::Level::of(&quiet),
                    samples: quiet.into(),
                    index: idx,
                },
                wake_preroll: false,
            });
        }
        for idx in 8..16 {
            let dc = vec![4_000i16; 320];
            core.handle(CoreEvent::MicFrame {
                frame: CaptureFrame {
                    level: audio::Level::of(&dc),
                    samples: dc.into(),
                    index: idx,
                },
                wake_preroll: false,
            });
        }
        assert_eq!(core.duplex.listen_deadline(), Some(near_expiry));

        // Sustained real human speech (>= 320 ms) confirmed by NeuralVad slides the deadline by +5 s.
        let wav_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/e2e-okay-alfred-what-time.wav");
        let speech_samples: Vec<i16> = hound::WavReader::open(&wav_path)
            .unwrap()
            .samples::<i16>()
            .map(Result::unwrap)
            .collect();
        for (i, chunk) in speech_samples.chunks_exact(320).enumerate() {
            core.handle(CoreEvent::MicFrame {
                frame: CaptureFrame {
                    level: audio::Level::of(chunk),
                    samples: chunk.to_vec().into(),
                    index: 20 + i as u64,
                },
                wake_preroll: false,
            });
        }
        let after_speech = core.duplex.listen_deadline().expect("deadline set");
        assert!(
            after_speech >= near_expiry + Duration::from_secs(3),
            "sustained neural-VAD human speech must slide conversational follow-up deadline forward"
        );

        // Live Gemini InputTranscript activity also extends a nearly-expired deadline.
        let now2 = Instant::now();
        let near_expiry2 = now2 + Duration::from_secs(1);
        core.duplex.set_listen_window_for_test(now2, near_expiry2);
        core.handle(CoreEvent::QuackVoiceUserActivity);
        let after_transcript = core.duplex.listen_deadline().expect("deadline set");
        assert!(
            after_transcript >= near_expiry2 + Duration::from_secs(3),
            "QuackVoiceUserActivity must slide follow-up deadline forward"
        );

        // Hard conversational cap: 20 s max from follow-up start (no 45 s runaway!).
        let old_start = Instant::now() - Duration::from_secs(19);
        let cap = old_start + core.duplex.policy().conversation_max;
        core.duplex
            .set_listen_window_for_test(old_start, old_start + Duration::from_secs(18));
        core.handle(CoreEvent::QuackVoiceUserActivity);
        assert_eq!(core.duplex.listen_deadline(), Some(cap));

        // Post-Sound-Pack follow-up (`media_origin = true`): <260 ms transients do NOT extend,
        // first >=260 ms speech confirmation grants ONE bounded grace, and subsequent sustained
        // speech frames NEVER slide the deadline further.
        core.resume_quack_listening(true);
        core.duplex.set_uplink_unmute_for_test(None);
        assert!(core.duplex.is_media_origin_followup());
        let active_start = speech_samples
            .windows(320)
            .position(|w| audio::Level::of(w).rms_dbfs > -24.0)
            .unwrap();
        let media_now = Instant::now();
        let media_near_expiry = media_now + Duration::from_secs(1);
        core.duplex
            .set_listen_window_for_test(media_now, media_near_expiry);
        for (i, chunk) in speech_samples[active_start..active_start + 8 * 320]
            .chunks_exact(320)
            .enumerate()
        {
            core.handle(CoreEvent::MicFrame {
                frame: CaptureFrame {
                    level: audio::Level::of(chunk),
                    samples: chunk.to_vec().into(),
                    index: 200 + i as u64,
                },
                wake_preroll: false,
            });
        }
        assert_eq!(
            core.duplex.listen_deadline(),
            Some(media_near_expiry),
            "post-Sound-Pack follow-up must not extend on <260 ms ambient bursts"
        );
        for i in 0..10u64 {
            let zeros = vec![0i16; 320];
            core.handle(CoreEvent::MicFrame {
                frame: CaptureFrame {
                    level: audio::Level::of(&zeros),
                    samples: zeros.into(),
                    index: 250 + i,
                },
                wake_preroll: false,
            });
        }
        for (i, chunk) in speech_samples.chunks_exact(320).enumerate() {
            core.handle(CoreEvent::MicFrame {
                frame: CaptureFrame {
                    level: audio::Level::of(chunk),
                    samples: chunk.to_vec().into(),
                    index: 300 + i as u64,
                },
                wake_preroll: false,
            });
        }
        let after_confirm = core.duplex.listen_deadline().unwrap();
        assert!(
            after_confirm > media_near_expiry
                && after_confirm <= media_now + core.duplex.policy().media_max,
            "confirmed post-Sound-Pack speech should receive one bounded completion grace"
        );
        for (i, chunk) in speech_samples.chunks_exact(320).enumerate() {
            core.handle(CoreEvent::MicFrame {
                frame: CaptureFrame {
                    level: audio::Level::of(chunk),
                    samples: chunk.to_vec().into(),
                    index: 600 + i as u64,
                },
                wake_preroll: false,
            });
        }
        assert_eq!(
            core.duplex.listen_deadline(),
            Some(after_confirm),
            "post-Sound-Pack follow-up must NEVER extend past its single confirmation grace"
        );

        core.handle(CoreEvent::Ui(UiEvent::Stop));
    }

    #[cfg(feature = "qa")]
    #[test]
    fn speaking_local_barge_in_flushes_on_sustained_speech_only_when_aec_enabled() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.paths.state_dir = dir.path().display().to_string();
        let mut runtime = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        runtime.youtube_service = Some(Arc::new(quack_agent::youtube::YouTubeService::with_fixture()));
        let quack = crate::quack_bridge::QuackApplianceController::from_config_with_override(
            &config,
            Some(runtime),
        )
        .unwrap();
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui, _commands) = std::sync::mpsc::channel();
        let mic = Arc::new(MicControl::default());
        let mut core = Core::new(
            CoreConfig {
                aec_enabled: true,
                ..Default::default()
            },
            Deps {
                player: audio::Player::headless(48_000),
                ui,
                mic: Arc::clone(&mic),
                audio: None,
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: None,
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            Arc::clone(&quack),
            core_tx,
        );

        let voice = Arc::new(crate::quack_qa::ScriptedVoice::default());
        quack.inject_qa_voice(voice);
        core.handle(CoreEvent::Ui(UiEvent::Talk));
        // Simulate Speaking that started 1 s ago (past the 650 ms TTS onset grace window).
        assert!(core
            .duplex
            .on_speaking(Instant::now() - Duration::from_millis(1_000), true));
        core.set_phase(Phase::Speaking);
        assert_eq!(mic.mode(), MicMode::Stream);

        let wav_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/e2e-okay-alfred-what-time.wav");
        let speech_samples: Vec<i16> = hound::WavReader::open(&wav_path)
            .unwrap()
            .samples::<i16>()
            .map(Result::unwrap)
            .collect();
        for (i, chunk) in speech_samples.chunks_exact(320).enumerate() {
            core.handle(CoreEvent::MicFrame {
                frame: CaptureFrame {
                    level: audio::Level::of(chunk),
                    samples: chunk.to_vec().into(),
                    index: i as u64,
                },
                wake_preroll: false,
            });
            if core.phase == Phase::Listening {
                break;
            }
        }
        assert_eq!(
            core.phase,
            Phase::Listening,
            "sustained post-AEC3 speech during Speaking must trigger local barge-in to Listening"
        );
        assert_eq!(mic.mode(), MicMode::Stream);
        core.handle(CoreEvent::Ui(UiEvent::Stop));
    }

    #[cfg(feature = "qa")]
    #[test]
    fn stop_word_arms_during_music_airplay_youtube_only_with_aec_and_unmuted_mic() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.paths.state_dir = dir.path().display().to_string();
        let mut runtime = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        runtime.youtube_service = Some(Arc::new(quack_agent::youtube::YouTubeService::with_fixture()));
        let quack = crate::quack_bridge::QuackApplianceController::from_config_with_override(
            &config,
            Some(runtime),
        )
        .unwrap();
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui, _commands) = std::sync::mpsc::channel();
        let mic = Arc::new(MicControl::default());

        // 1. Without AEC3: media playing MUST NOT arm offline StopWord.
        let mut core_no_aec = Core::new(
            CoreConfig {
                aec_enabled: false,
                stop_word_enabled: true,
                ..Default::default()
            },
            Deps {
                player: audio::Player::headless(48_000),
                ui: ui.clone(),
                mic: Arc::clone(&mic),
                audio: None,
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: None,
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            Arc::clone(&quack),
            core_tx.clone(),
        );
        core_no_aec.handle(CoreEvent::QuackMediaPlaying(true));
        assert!(
            !mic.stop_listening(),
            "stop_wanted must stay false during media playback without AEC3"
        );

        // 2. With AEC3 + unmuted mic: AirPlay / Music / YouTube arms StopWord, and mute disarms it.
        let mic2 = Arc::new(MicControl::default());
        let mut core = Core::new(
            CoreConfig {
                aec_enabled: true,
                stop_word_enabled: true,
                ..Default::default()
            },
            Deps {
                player: audio::Player::headless(48_000),
                ui,
                mic: Arc::clone(&mic2),
                audio: None,
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: None,
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            Arc::clone(&quack),
            core_tx,
        );
        assert!(!mic2.stop_listening());

        // AirPlay NowPlaying active -> stop_listening waits for 1.5 s AEC3 onset grace before arming.
        let mut np = crate::airplay::NowPlaying::default();
        np.source = "Phone".into();
        np.title = "Track".into();
        np.set_playing(true);
        core.handle(CoreEvent::Music(crate::airplay::MusicEvent::Now(np)));
        assert!(
            !mic2.stop_listening(),
            "stop_listening must stay disarmed inside 1.5 s external-media AEC3 onset grace"
        );
        core.handle(CoreEvent::StopWord(wakeword::Detection {
            name: "stop".into(),
            probability: 0.99,
            at: Duration::from_millis(400),
            at_samples: 6_400,
        }));
        assert!(
            core.now_playing.is_some(),
            "early StopWord inside onset grace must not drop AirPlay session"
        );
        core.external_media_started_at =
            Some(Instant::now() - EXTERNAL_MEDIA_STOP_GRACE - Duration::from_millis(50));
        core.tick();
        assert!(
            mic2.stop_listening(),
            "stop_listening must arm automatically once 1.5 s onset grace elapses"
        );

        // Phase::Ringing still arms StopWord immediately (zero external-media grace delay).
        core.set_phase(Phase::Ringing);
        assert!(mic2.stop_listening(), "Phase::Ringing must arm stop_listening immediately");
        core.set_phase(Phase::Home);
        assert!(mic2.stop_listening());

        // Muting mic disarms stop_listening immediately.
        core.handle(CoreEvent::Ui(UiEvent::ControlTile("mic".into())));
        assert!(!mic2.stop_listening());
        // Unmuting restores stop_listening.
        core.handle(CoreEvent::Ui(UiEvent::ControlTile("mic".into())));
        assert!(mic2.stop_listening());

        // Saying offline "Stop" clears AirPlay + YouTube + Music and disarms stop_listening.
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(quack.runtime().ctx.youtube.play(None, Some("lofi")))
            .unwrap();
        assert_eq!(
            quack.runtime().ctx.youtube.playback_state().status,
            quack_agent::youtube::YouTubeStatus::Playing
        );
        core.handle(CoreEvent::StopWord(wakeword::Detection {
            name: "stop".into(),
            probability: 0.95,
            at: Duration::from_secs(1),
            at_samples: 16_000,
        }));
        assert!(core.now_playing.is_none());
        assert_eq!(
            quack.runtime().ctx.youtube.playback_state().status,
            quack_agent::youtube::YouTubeStatus::Idle
        );
        assert!(!mic2.stop_listening());
    }

    #[cfg(feature = "qa")]
    #[test]
    fn snooze_word_arms_strictly_in_ringing_and_extends_timer_by_60_seconds() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.paths.state_dir = dir.path().display().to_string();
        let mut runtime = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        runtime.youtube_service = Some(Arc::new(quack_agent::youtube::YouTubeService::with_fixture()));
        let quack = crate::quack_bridge::QuackApplianceController::from_config_with_override(
            &config,
            Some(runtime),
        )
        .unwrap();
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui, _commands) = std::sync::mpsc::channel();
        let mic = Arc::new(MicControl::default());
        let mut core = Core::new(
            CoreConfig {
                aec_enabled: true,
                stop_word_enabled: true,
                snooze_word_enabled: true,
                ..Default::default()
            },
            Deps {
                player: audio::Player::headless(48_000),
                ui,
                mic: Arc::clone(&mic),
                audio: None,
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: None,
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            Arc::clone(&quack),
            core_tx,
        );

        // Disarmed in Home, Listening, Thinking, Speaking, Error, and during media playback.
        for phase in [
            Phase::Home,
            Phase::Listening,
            Phase::Thinking,
            Phase::Speaking,
            Phase::Error,
        ] {
            core.set_phase(phase);
            assert!(!mic.snooze_listening(), "snooze must be off in {phase:?}");
        }
        core.set_phase(Phase::Home);
        core.handle(CoreEvent::QuackMediaPlaying(true));
        assert!(!mic.snooze_listening());
        core.handle(CoreEvent::QuackMediaPlaying(false));

        // Start an immediately-due timer -> Phase::Ringing arms snooze_listening.
        core.handle(CoreEvent::Ui(UiEvent::TimerStart(0, Some("Pasta".into()))));
        core.tick();
        assert_eq!(core.phase, Phase::Ringing);
        assert!(mic.snooze_listening(), "snooze must arm in Phase::Ringing");

        // Saying "Snooze" stops the bell, returns to Home, disarms snooze, and schedules +60s timer.
        core.handle(CoreEvent::SnoozeWord(wakeword::Detection {
            name: "snooze".into(),
            probability: 0.93,
            at: Duration::from_secs(1),
            at_samples: 16_000,
        }));
        assert_eq!(core.phase, Phase::Home);
        assert!(!mic.snooze_listening());
        assert!(core.bell.is_none());
        let now = now_unix();
        let rows = core.d.timers.rows(now);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "Pasta");
        let remaining_s = rows[0].due_unix - now;
        assert!(
            (55.0..=61.0).contains(&remaining_s),
            "expected ~60s snoozed timer, got {remaining_s}s (left={})",
            rows[0].left
        );
    }

    #[test]
    fn hey_quack_shared_wake_hint_is_cleared_for_multilingual_households() {
        assert_eq!(effective_wake_language_hint("hey_quack", Some("en"), 3), None);
        assert_eq!(effective_wake_language_hint("hey_quack", Some("EN"), 2), None);
        assert_eq!(
            effective_wake_language_hint("hey_quack", Some("en"), 1),
            Some("en".into())
        );
        assert_eq!(
            effective_wake_language_hint("shalom_quack", Some("he"), 3),
            Some("he".into())
        );
        assert_eq!(
            effective_wake_language_hint("okay_alfred", Some("en"), 3),
            Some("en".into())
        );
        assert_eq!(effective_wake_language_hint("hey_quack", Some("  "), 1), None);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn wake_chime_defaults_on_is_runtime_toggleable_and_respects_focus_modes() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.paths.state_dir = dir.path().display().to_string();
        assert!(
            config.quack.wake.wake_chime,
            "wake_chime must default to true (soft audible wake chime on by default)"
        );
        let mut runtime = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        runtime.youtube_service = Some(Arc::new(quack_agent::youtube::YouTubeService::with_fixture()));
        let quack = crate::quack_bridge::QuackApplianceController::from_config_with_override(
            &config,
            Some(runtime),
        )
        .unwrap();
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui, _commands) = std::sync::mpsc::channel();
        let mut core = Core::new(
            CoreConfig::default(),
            Deps {
                player: audio::Player::headless(48_000),
                ui,
                mic: Arc::new(MicControl::default()),
                audio: None,
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: None,
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            Arc::clone(&quack),
            core_tx,
        );

        let wake = wakeword::WakeDetection {
            id: "hey_quack".into(),
            phrase: "Hey Quack".into(),
            engine: wakeword::WakeEngineKind::MicroWakeWord,
            score: 0.96,
            threshold: 0.5,
            language_hint: Some("en".into()),
            at: Duration::from_secs(1),
            at_samples: 16_000,
        };

        // 1. Default ON: hands-free VoiceTrigger::Wake plays the soft "wake" chime (and re-wake).
        quack.inject_qa_voice(Arc::new(crate::quack_qa::ScriptedVoice::default()));
        core.handle(CoreEvent::QuackWakeDetected(wake.clone()));
        assert_eq!(core.phase, Phase::Listening);
        assert_eq!(core.summary.cues, vec!["wake"]);
        core.handle(CoreEvent::QuackWakeDetected(wake.clone()));
        assert_eq!(core.summary.cues, vec!["wake", "wake"]);
        core.handle(CoreEvent::Ui(UiEvent::Stop));
        assert_eq!(core.phase, Phase::Home);

        // 2. Runtime toggle OFF takes effect immediately without restart; Talk tap still chimes.
        quack
            .runtime()
            .ctx
            .settings
            .patch(quack_agent::state::SettingsPatch {
                wake_chime: Some(false),
                ..Default::default()
            })
            .unwrap();
        core.summary.cues.clear();
        quack.inject_qa_voice(Arc::new(crate::quack_qa::ScriptedVoice::default()));
        core.handle(CoreEvent::QuackWakeDetected(wake.clone()));
        assert_eq!(core.phase, Phase::Listening);
        assert!(
            core.summary.cues.is_empty(),
            "runtime wake_chime=false must suppress VoiceTrigger::Wake cue, got {:?}",
            core.summary.cues
        );
        core.handle(CoreEvent::QuackWakeDetected(wake.clone()));
        assert!(core.summary.cues.is_empty());
        core.handle(CoreEvent::Ui(UiEvent::Stop));

        quack.inject_qa_voice(Arc::new(crate::quack_qa::ScriptedVoice::default()));
        core.handle(CoreEvent::Ui(UiEvent::Talk));
        assert_eq!(core.phase, Phase::Listening);
        assert_eq!(core.summary.cues, vec!["wake"]);
        core.handle(CoreEvent::Ui(UiEvent::Stop));

        // 3. Runtime toggle back ON restores hands-free chime immediately; DND & Sleep suppress it.
        quack
            .runtime()
            .ctx
            .settings
            .patch(quack_agent::state::SettingsPatch {
                wake_chime: Some(true),
                ..Default::default()
            })
            .unwrap();
        core.summary.cues.clear();
        quack.inject_qa_voice(Arc::new(crate::quack_qa::ScriptedVoice::default()));
        core.handle(CoreEvent::QuackWakeDetected(wake.clone()));
        assert_eq!(core.summary.cues, vec!["wake"]);
        core.handle(CoreEvent::Ui(UiEvent::Stop));

        for quiet_focus in [
            quack_agent::state::FocusMode::DoNotDisturb,
            quack_agent::state::FocusMode::Sleep,
        ] {
            core.handle(CoreEvent::QuackFocus(quiet_focus));
            core.summary.cues.clear();
            quack.inject_qa_voice(Arc::new(crate::quack_qa::ScriptedVoice::default()));
            core.handle(CoreEvent::QuackWakeDetected(wake.clone()));
            assert!(
                core.summary.cues.is_empty(),
                "focus mode {quiet_focus:?} must suppress wake chime"
            );
            core.handle(CoreEvent::Ui(UiEvent::Stop));
        }
        core.handle(CoreEvent::QuackFocus(quack_agent::state::FocusMode::Off));

        // 4. Static config `wake_chime = false` starts silent until explicitly toggled ON via settings.
        let mut silent_cfg = crate::config::Config::default();
        silent_cfg.paths.state_dir = dir.path().join("silent").display().to_string();
        silent_cfg.quack.wake.wake_chime = false;
        let mut rt2 = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime2"));
        rt2.youtube_service = Some(Arc::new(quack_agent::youtube::YouTubeService::with_fixture()));
        let quack2 = crate::quack_bridge::QuackApplianceController::from_config_with_override(
            &silent_cfg,
            Some(rt2),
        )
        .unwrap();
        assert!(!quack2.wake_chime());
        assert!(!quack2.runtime().ctx.settings.get().wake_chime);
        let (core_tx2, _core_rx2) = std::sync::mpsc::channel();
        let (ui2, _commands2) = std::sync::mpsc::channel();
        let mut core2 = Core::new(
            CoreConfig::default(),
            Deps {
                player: audio::Player::headless(48_000),
                ui: ui2,
                mic: Arc::new(MicControl::default()),
                audio: None,
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: None,
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            Arc::clone(&quack2),
            core_tx2,
        );
        quack2.inject_qa_voice(Arc::new(crate::quack_qa::ScriptedVoice::default()));
        core2.handle(CoreEvent::QuackWakeDetected(wake.clone()));
        assert!(core2.summary.cues.is_empty());
        core2.handle(CoreEvent::Ui(UiEvent::Stop));

        quack2
            .runtime()
            .ctx
            .settings
            .patch(quack_agent::state::SettingsPatch {
                wake_chime: Some(true),
                ..Default::default()
            })
            .unwrap();
        quack2.inject_qa_voice(Arc::new(crate::quack_qa::ScriptedVoice::default()));
        core2.handle(CoreEvent::QuackWakeDetected(wake));
        assert_eq!(core2.summary.cues, vec!["wake"]);
        core2.handle(CoreEvent::Ui(UiEvent::Stop));
    }

    #[cfg(feature = "qa")]
    #[test]
    fn wake_no_speech_retract_closes_quietly_at_5_5s_and_cancels_on_speech() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.paths.state_dir = dir.path().display().to_string();
        let mut runtime = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        runtime.youtube_service = Some(Arc::new(quack_agent::youtube::YouTubeService::with_fixture()));
        let quack = crate::quack_bridge::QuackApplianceController::from_config_with_override(
            &config,
            Some(runtime),
        )
        .unwrap();
        quack.runtime().ctx.sessions.set_resume_token("keep-on-dead-air");
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui, _commands) = std::sync::mpsc::channel();
        let mut core = Core::new(
            CoreConfig {
                aec_enabled: true,
                ..Default::default()
            },
            Deps {
                player: audio::Player::headless(48_000),
                ui,
                mic: Arc::new(MicControl::default()),
                audio: None,
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: None,
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            Arc::clone(&quack),
            core_tx,
        );

        // 1. Dead-air wake with 0 speech frames retracts quietly to Home while preserving ResumeToken.
        let voice = Arc::new(crate::quack_qa::ScriptedVoice::default());
        quack.inject_qa_voice(voice);
        core.handle(CoreEvent::WakeWord(wakeword::Detection {
            name: "hey_quack".into(),
            probability: 0.95,
            at: Duration::from_secs(1),
            at_samples: 16_000,
        }));
        assert_eq!(core.phase, Phase::Listening);
        assert!(core.duplex.has_no_speech_deadline());
        assert_eq!(
            core.summary.cues,
            vec!["wake"],
            "default wake_chime=true plays one wake cue on wake"
        );
        // Simulate 4.5 s elapsed with zero speech frames.
        core.duplex
            .set_no_speech_deadline_for_test(Some(Instant::now() - Duration::from_millis(1)));
        core.tick();
        assert_eq!(core.phase, Phase::Home);
        assert_eq!(
            core.summary.cues,
            vec!["wake"],
            "dead-air wake retract must close quietly without adding another cue"
        );
        assert_eq!(
            quack.runtime().ctx.sessions.resume_token().as_deref(),
            Some("keep-on-dead-air"),
            "dead-air wake retract must preserve ResumeToken"
        );

        // 2. Wake followed by a brief < 260 ms burst does NOT clear `no_speech_deadline`,
        // while >= 260 ms sustained speech clears it up to the 12 s unconfirmed ceiling and
        // live `QuackVoiceUserActivity` extends up to 30 s.
        quack.inject_qa_voice(Arc::new(crate::quack_qa::ScriptedVoice::default()));
        core.handle(CoreEvent::WakeWord(wakeword::Detection {
            name: "hey_quack".into(),
            probability: 0.95,
            at: Duration::from_secs(2),
            at_samples: 32_000,
        }));
        assert!(core.duplex.has_no_speech_deadline());
        let wav_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/e2e-okay-alfred-what-time.wav");
        let speech_samples: Vec<i16> = hound::WavReader::open(&wav_path)
            .unwrap()
            .samples::<i16>()
            .map(Result::unwrap)
            .collect();
        let active_start = speech_samples
            .windows(320)
            .position(|w| audio::Level::of(w).rms_dbfs > -24.0)
            .unwrap();
        // 160 ms burst (< 260 ms) followed by silence must NOT promote wake to 12 s ceiling.
        for (i, chunk) in speech_samples[active_start..active_start + 8 * 320]
            .chunks_exact(320)
            .enumerate()
        {
            core.handle(CoreEvent::MicFrame {
                frame: CaptureFrame {
                    level: audio::Level::of(chunk),
                    samples: chunk.to_vec().into(),
                    index: i as u64,
                },
                wake_preroll: false,
            });
        }
        assert!(
            core.duplex.has_no_speech_deadline(),
            "160 ms transient (< 260 ms) must not clear wake no_speech_deadline"
        );
        // Reset VAD via silence frames, then feed full speech (>= 260 ms) to clear deadline.
        for i in 0..10u64 {
            let zeros = vec![0i16; 320];
            core.handle(CoreEvent::MicFrame {
                frame: CaptureFrame {
                    level: audio::Level::of(&zeros),
                    samples: zeros.into(),
                    index: 100 + i,
                },
                wake_preroll: false,
            });
        }
        for (i, chunk) in speech_samples.chunks_exact(320).enumerate() {
            core.handle(CoreEvent::MicFrame {
                frame: CaptureFrame {
                    level: audio::Level::of(chunk),
                    samples: chunk.to_vec().into(),
                    index: 200 + i as u64,
                },
                wake_preroll: false,
            });
            if !core.duplex.has_no_speech_deadline() {
                break;
            }
        }
        assert!(
            !core.duplex.has_no_speech_deadline(),
            "sustained >= 260 ms human speech onset must cancel the 4.5 s wake dead-air retract deadline"
        );
        let unconfirmed_deadline = core.duplex.listen_deadline().unwrap();
        // Backdate the window by 5 s to verify `QuackVoiceUserActivity` slides deadline beyond 12 s (capped at 30 s).
        let backdated_start = Instant::now() - Duration::from_secs(5);
        core.duplex.set_listen_window_for_test(
            backdated_start,
            backdated_start + crate::duplex::INITIAL_LISTEN_TIMEOUT,
        );
        let before_activity = core.duplex.listen_deadline().unwrap();
        core.handle(CoreEvent::QuackVoiceUserActivity);
        let after_activity = core.duplex.listen_deadline().unwrap();
        assert!(
            after_activity > before_activity
                && unconfirmed_deadline
                    <= Instant::now() + crate::duplex::INITIAL_LISTEN_TIMEOUT + Duration::from_secs(1),
            "QuackVoiceUserActivity must extend initial listening deadline past 12 s up to 30 s cap"
        );
        core.tick();
        assert_eq!(core.phase, Phase::Listening);
        core.handle(CoreEvent::Ui(UiEvent::Stop));
    }

    #[cfg(feature = "qa")]
    #[test]
    fn followup_preroll_blocks_short_grunt_and_flushes_real_speech_from_onset() {
        struct PcmTapVoice {
            tx: tokio::sync::mpsc::UnboundedSender<quack_agent::voice::VoiceEvent>,
            rx: tokio::sync::Mutex<
                tokio::sync::mpsc::UnboundedReceiver<quack_agent::voice::VoiceEvent>,
            >,
            pcm: std::sync::Mutex<Vec<u8>>,
        }
        impl PcmTapVoice {
            fn new() -> Self {
                let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
                Self {
                    tx,
                    rx: tokio::sync::Mutex::new(rx),
                    pcm: std::sync::Mutex::new(Vec::new()),
                }
            }
            fn pcm_bytes(&self) -> Vec<u8> {
                self.pcm.lock().unwrap().clone()
            }
        }
        #[async_trait::async_trait]
        impl quack_agent::voice::VoiceSession for PcmTapVoice {
            fn backend_name(&self) -> &'static str {
                "pcm-tap"
            }
            async fn send_pcm16_16k(&self, pcm_bytes: &[u8]) -> Result<(), String> {
                self.pcm.lock().unwrap().extend_from_slice(pcm_bytes);
                Ok(())
            }
            async fn commit_audio(&self) -> Result<(), String> {
                Ok(())
            }
            async fn send_text(&self, _text: &str) -> Result<(), String> {
                Ok(())
            }
            async fn send_tool_response(
                &self,
                _call_id: &str,
                _name: &str,
                _response: serde_json::Value,
            ) -> Result<(), String> {
                Ok(())
            }
            async fn interrupt(&self) -> Result<(), String> {
                Ok(())
            }
            async fn next_event(
                &self,
                timeout: Duration,
            ) -> Result<Option<quack_agent::voice::VoiceEvent>, String> {
                let mut rx = self.rx.lock().await;
                Ok(tokio::time::timeout(timeout, rx.recv()).await.ok().flatten())
            }
            async fn close(&self) -> Result<(), String> {
                Ok(())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.paths.state_dir = dir.path().display().to_string();
        let mut runtime = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        runtime.youtube_service = Some(Arc::new(quack_agent::youtube::YouTubeService::with_fixture()));
        let quack = crate::quack_bridge::QuackApplianceController::from_config_with_override(
            &config,
            Some(runtime),
        )
        .unwrap();
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui, _commands) = std::sync::mpsc::channel();
        let mut core = Core::new(
            CoreConfig {
                aec_enabled: true,
                ..Default::default()
            },
            Deps {
                player: audio::Player::headless(48_000),
                ui,
                mic: Arc::new(MicControl::default()),
                audio: None,
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: None,
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            Arc::clone(&quack),
            core_tx,
        );

        let voice = Arc::new(PcmTapVoice::new());
        quack.inject_qa_voice(voice.clone());
        core.handle(CoreEvent::Ui(UiEvent::Talk));
        let _ = voice.tx.send(quack_agent::voice::VoiceEvent::SessionReady);
        std::thread::sleep(Duration::from_millis(40));

        // Simulate Sound Pack finishing -> post-Sound-Pack follow-up with tail mute elapsed.
        core.resume_quack_listening(true);
        core.duplex.set_uplink_unmute_for_test(None);
        assert!(core.duplex.is_media_origin_followup());
        assert!(!core.duplex.is_followup_speech_confirmed());

        let wav_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/e2e-okay-alfred-what-time.wav");
        let speech_samples: Vec<i16> = hound::WavReader::open(&wav_path)
            .unwrap()
            .samples::<i16>()
            .map(Result::unwrap)
            .collect();
        // Find the first energetic speech region in the fixture.
        let speech_frames: Vec<&[i16]> = speech_samples
            .chunks_exact(320)
            .skip_while(|c| audio::Level::of(c).rms_dbfs < -35.0)
            .collect();
        assert!(speech_frames.len() >= 25);

        // 1. Short 180 ms (9 frames) grunt followed by silence must send ZERO bytes to Gemini!
        for (i, chunk) in speech_frames.iter().take(9).enumerate() {
            core.handle(CoreEvent::MicFrame {
                frame: CaptureFrame {
                    level: audio::Level::of(chunk),
                    samples: chunk.to_vec().into(),
                    index: i as u64,
                },
                wake_preroll: false,
            });
        }
        let silence = vec![0i16; 320];
        for i in 9..20 {
            core.handle(CoreEvent::MicFrame {
                frame: CaptureFrame {
                    level: audio::Level::of(&silence),
                    samples: silence.clone().into(),
                    index: i as u64,
                },
                wake_preroll: false,
            });
        }
        std::thread::sleep(Duration::from_millis(60));
        assert!(
            !core.duplex.is_followup_speech_confirmed(),
            "180 ms grunt must not confirm follow-up speech"
        );
        assert_eq!(
            voice.pcm_bytes().len(),
            0,
            "180 ms baby grunt after Sound Pack must send 0 bytes to Gemini uplink"
        );

        // 2. Sustained 440 ms+ utterance flushes pre-roll from t = 0 into Gemini uplink!
        let mut confirmed_at = None;
        for (i, chunk) in speech_frames.iter().take(24).enumerate() {
            core.handle(CoreEvent::MicFrame {
                frame: CaptureFrame {
                    level: audio::Level::of(chunk),
                    samples: chunk.to_vec().into(),
                    index: 100 + i as u64,
                },
                wake_preroll: false,
            });
            if confirmed_at.is_none() && core.duplex.is_followup_speech_confirmed() {
                confirmed_at = Some(i + 1);
            }
        }
        let frames_until_confirm = confirmed_at.expect("sustained utterance must confirm speech");
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && voice.pcm_bytes().len() < 24 * 640 {
            std::thread::sleep(Duration::from_millis(15));
        }
        let sent = voice.pcm_bytes();
        assert!(
            sent.len() >= 24 * 640,
            "expected all pre-roll + post-confirm frames (>= {} B) flushed from t=0, got {} B (confirmed at frame {})",
            24 * 640,
            sent.len(),
            frames_until_confirm
        );

        // 3. Speaking local barge-in prepends 4 frames (80 ms = 2560 B) of digital silence before
        // replaying `speaking_barge_in_preroll` so Gemini Live sees a crisp onset edge.
        // Let any remaining step-2 frames drain out of `uplink_task` first.
        std::thread::sleep(Duration::from_millis(80));
        let before_barge = voice.pcm_bytes().len();
        assert!(core
            .duplex
            .on_speaking(Instant::now() - Duration::from_millis(1_000), true));
        core.set_phase(Phase::Speaking);
        for (i, chunk) in speech_frames.iter().take(24).enumerate() {
            core.handle(CoreEvent::MicFrame {
                frame: CaptureFrame {
                    level: audio::Level::of(chunk),
                    samples: chunk.to_vec().into(),
                    index: 200 + i as u64,
                },
                wake_preroll: false,
            });
            if core.phase == Phase::Listening {
                break;
            }
        }
        assert_eq!(core.phase, Phase::Listening);
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline
            && voice.pcm_bytes().len() <= before_barge + SPEAKING_BARGE_IN_SILENCE_PREFIX_FRAMES * 640
        {
            std::thread::sleep(Duration::from_millis(15));
        }
        let after_barge = voice.pcm_bytes();
        let prefix = &after_barge
            [before_barge..before_barge + SPEAKING_BARGE_IN_SILENCE_PREFIX_FRAMES * 640];
        assert!(
            prefix.iter().all(|&b| b == 0),
            "Speaking local barge-in must prepend 80 ms (2560 B) of digital zero PCM before pre-roll"
        );
        assert!(
            after_barge.len() > before_barge + SPEAKING_BARGE_IN_SILENCE_PREFIX_FRAMES * 640,
            "Speaking local barge-in must follow silence prefix with replayed speech pre-roll"
        );

        core.handle(CoreEvent::Ui(UiEvent::Stop));
    }

    #[cfg(feature = "qa")]
    #[test]
    fn boot_quack_brightness_does_not_clobber_auto_brightness_while_patch_applies() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.paths.state_dir = dir.path().display().to_string();
        let mut runtime = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        runtime.youtube_service = Some(Arc::new(quack_agent::youtube::YouTubeService::with_fixture()));
        let quack = crate::quack_bridge::QuackApplianceController::from_config_with_override(
            &config,
            Some(runtime),
        )
        .unwrap();
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui, commands) = std::sync::mpsc::channel();
        let mut core = Core::new(
            CoreConfig::default(),
            Deps {
                player: audio::Player::headless(48_000),
                ui,
                mic: Arc::new(MicControl::default()),
                audio: None,
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: None,
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            Arc::clone(&quack),
            core_tx,
        );

        let initial_b = quack.runtime().ctx.settings.get().brightness;
        // First unchanged startup projection from QuackUiDriver must NOT emit UiCommand::Brightness.
        core.handle(CoreEvent::QuackBrightness(initial_b));
        assert!(
            !commands
                .try_iter()
                .any(|c| matches!(c, UiCommand::Brightness { .. })),
            "unchanged boot QuackBrightness must not clobber ambient auto-brightness"
        );

        // Explicit brightness change DOES emit UiCommand::Brightness with reveal: true.
        let target = if initial_b == 60 { 70 } else { 60 };
        quack
            .runtime()
            .ctx
            .settings
            .patch(quack_agent::state::SettingsPatch {
                brightness: Some(target),
                ..Default::default()
            })
            .unwrap();
        core.handle(CoreEvent::QuackBrightness(target));
        assert!(
            commands
                .try_iter()
                .any(|c| matches!(c, UiCommand::Brightness { percent: p, reveal: true } if p == target)),
            "explicit settings brightness change must forward UiCommand::Brightness with reveal=true"
        );
    }

    #[test]
    fn quack_volume_syncs_mute_unmute_level_hud_reveal_and_hardware_1_to_1() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.paths.state_dir = dir.path().display().to_string();
        let mut runtime = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        runtime.youtube_service = Some(Arc::new(quack_agent::youtube::YouTubeService::with_fixture()));
        let quack = crate::quack_bridge::QuackApplianceController::from_config_with_override(
            &config,
            Some(runtime),
        )
        .unwrap();
        let initial_vol = quack.runtime().ctx.settings.get().volume;
        let (core_tx, _) = std::sync::mpsc::channel();
        let (ui, commands) = std::sync::mpsc::channel();
        let player = audio::Player::headless(48_000);
        let volume = Volume::with_output(
            config.volume_config().curve,
            crate::volume::Output::Memory(0),
            Some(initial_vol),
        );
        let mut core = Core::new(
            CoreConfig::default(),
            Deps {
                player: player.clone(),
                ui,
                mic: Arc::new(MicControl::default()),
                audio: None,
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: Some(volume),
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            Arc::clone(&quack),
            core_tx,
        );

        // 1. Unchanged startup QuackVolume must NOT pop VolumeHud.
        core.handle(CoreEvent::QuackVolume);
        assert!(
            !commands.try_iter().any(|c| matches!(c, UiCommand::Volume { .. })),
            "unchanged boot QuackVolume must not reveal VolumeHud"
        );

        // 2. Companion Mute (`settings.muted = true`) mutes hardware speakers AND reveals VolumeHud.
        quack
            .runtime()
            .ctx
            .settings
            .patch(quack_agent::state::SettingsPatch {
                muted: Some(true),
                ..Default::default()
            })
            .unwrap();
        core.handle(CoreEvent::QuackVolume);
        assert!(player.is_speaker_muted(), "companion Mute must mute speaker MixBus");
        assert!(
            core.d.volume.as_ref().unwrap().is_muted(),
            "companion Mute must mute hardware amplifier output"
        );
        assert_eq!(
            commands.try_iter().last(),
            Some(UiCommand::Volume {
                percent: initial_vol,
                muted: true,
                reveal: true,
            })
        );

        // 3. Companion Unmute (`settings.muted = false`) unmutes hardware AND reveals VolumeHud.
        quack
            .runtime()
            .ctx
            .settings
            .patch(quack_agent::state::SettingsPatch {
                muted: Some(false),
                ..Default::default()
            })
            .unwrap();
        core.handle(CoreEvent::QuackVolume);
        assert!(!player.is_speaker_muted(), "companion Unmute must unmute speakers");
        assert!(!core.d.volume.as_ref().unwrap().is_muted());
        assert_eq!(
            commands.try_iter().last(),
            Some(UiCommand::Volume {
                percent: initial_vol,
                muted: false,
                reveal: true,
            })
        );

        // 4. Companion volume slider (e.g. 62%) updates hardware 1:1 AND reveals VolumeHud.
        quack
            .runtime()
            .ctx
            .settings
            .patch(quack_agent::state::SettingsPatch {
                volume: Some(62),
                ..Default::default()
            })
            .unwrap();
        core.handle(CoreEvent::QuackVolume);
        assert_eq!(core.d.volume.as_ref().unwrap().percent(), 62);
        assert_eq!(
            commands.try_iter().last(),
            Some(UiCommand::Volume {
                percent: 62,
                muted: false,
                reveal: true,
            })
        );

        // 5. On-device slider/mute to 0% mutes hardware AND persists settings.muted = true (preserving non-zero volume).
        core.handle(CoreEvent::Volume(VolumeRequest::Set(0)));
        assert!(player.is_speaker_muted());
        assert!(core.d.volume.as_ref().unwrap().is_muted());
        let after_hw_mute = quack.runtime().ctx.settings.get();
        assert!(after_hw_mute.muted, "hardware mute must sync back to settings.muted=true");
        assert_eq!(after_hw_mute.volume, 62, "hardware mute must preserve non-zero boot volume");
        let _ = commands.try_iter().count();

        // Echo QuackVolume after self-persisted hardware mute must be a no-op (no double HUD reveal).
        core.handle(CoreEvent::QuackVolume);
        assert!(
            !commands.try_iter().any(|c| matches!(c, UiCommand::Volume { .. })),
            "echo QuackVolume after hardware mute must not double-reveal VolumeHud"
        );
        assert_eq!(core.d.volume.as_ref().unwrap().percent(), 0);

        // 6. Companion Unmute after hardware 0%-mute restores saved 62% and unmutes!
        quack
            .runtime()
            .ctx
            .settings
            .patch(quack_agent::state::SettingsPatch {
                muted: Some(false),
                ..Default::default()
            })
            .unwrap();
        core.handle(CoreEvent::QuackVolume);
        assert!(!player.is_speaker_muted());
        assert_eq!(core.d.volume.as_ref().unwrap().percent(), 62);
        assert_eq!(
            commands.try_iter().last(),
            Some(UiCommand::Volume {
                percent: 62,
                muted: false,
                reveal: true,
            })
        );

        // 7. On-device VolumeHud/Control slider drag to 55% persists back to settings.volume=55.
        core.handle(CoreEvent::Volume(VolumeRequest::Set(55)));
        let after_hw_set = quack.runtime().ctx.settings.get();
        assert_eq!(after_hw_set.volume, 55);
        assert!(!after_hw_set.muted);
    }

    #[test]
    fn listening_audio_gate_silences_pre_and_post_speech_kitchen_noise_and_preserves_onsets() {
        let mut gate = ListeningAudioGate::new();

        // Generate synthetic -32 dBFS kitchen noise frames (deterministic non-zero PCM).
        let noise_frame = |idx: u64| -> CaptureFrame {
            let mut samples = Vec::with_capacity(320);
            let mut s: u64 = 0x9e37_79b9_7f4a_7c15 ^ (idx.wrapping_mul(0x517c_c1b7_2722_0a95));
            for _ in 0..320 {
                s ^= s >> 12;
                s ^= s << 25;
                s ^= s >> 27;
                let u = ((s.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 40) as f32 / (1u64 << 24) as f32)
                    * 2.0
                    - 1.0;
                samples.push((u * 1400.0).round() as i16);
            }
            CaptureFrame {
                level: audio::Level::of(&samples),
                samples: samples.into(),
                index: idx,
            }
        };
        let speech_update = |sustained_ms: u32| audio::VadFrameUpdate {
            peak_prob: 0.92,
            voice_active: true,
            sustained_speech_ms: sustained_ms,
            barge_in_triggered: false,
            followup_speech_triggered: false,
            ..Default::default()
        };
        let floored_noise_update = audio::VadFrameUpdate {
            peak_prob: 0.65,
            voice_active: false,
            sustained_speech_ms: 0,
            barge_in_triggered: false,
            followup_speech_triggered: false,
            ..Default::default()
        };
        let nonspeech_update = audio::VadFrameUpdate {
            peak_prob: 0.08,
            voice_active: false,
            sustained_speech_ms: 0,
            barge_in_triggered: false,
            followup_speech_triggered: false,
            ..Default::default()
        };

        // 0. Warmup frames (first 3 frames = 60 ms) never unlock pre-speech even on cold-start
        //    spurious GRU flags, while preserving those frames in the 320 ms pre-roll ring.
        for i in 0..PRE_SPEECH_WARMUP_FRAMES as u64 {
            assert!(matches!(
                gate.process(&noise_frame(i), speech_update(20)),
                ListeningGateOutput::Zeroed(_)
            ));
        }
        // Raw un-floored peak_prob blocked by NeuralVad adaptive floor also stays gated to 0i16.
        assert!(matches!(
            gate.process(&noise_frame(3), floored_noise_update),
            ListeningGateOutput::Zeroed(_)
        ));
        gate.reset();

        // 1. Pre-speech kitchen noise (20 frames = 400 ms) sends pure 0i16 silence while
        //    retaining the latest 16 frames (320 ms) in the pre-roll ring.
        for i in 0..20u64 {
            let f = noise_frame(i);
            assert!(f.samples.iter().any(|&s| s != 0));
            match gate.process(&f, nonspeech_update) {
                ListeningGateOutput::Zeroed(zf) => {
                    assert_eq!(zf.index, i);
                    assert!(
                        zf.samples.iter().all(|&s| s == 0),
                        "pre-speech kitchen noise frame {i} must be gated to 0i16 silence"
                    );
                }
                other => panic!("expected Zeroed during pre-speech noise, got {other:?}"),
            }
        }

        // 2. First noise-floor-gated speech onset (voice_active before 120 ms confirmation)
        //    flushes the full 16-frame (320 ms) raw pre-roll (indices 4..20) immediately!
        let f_onset = noise_frame(20);
        match gate.process(&f_onset, speech_update(20)) {
            ListeningGateOutput::FlushWithPreRoll(preroll) => {
                let got_indices: Vec<u64> = preroll.iter().map(|f| f.index).collect();
                let expected: Vec<u64> = (4..20).collect();
                assert_eq!(got_indices, expected);
                assert!(
                    preroll.iter().all(|f| f.samples.iter().any(|&s| s != 0)),
                    "flushed pre-speech pre-roll must preserve raw PCM"
                );
            }
            other => panic!("expected FlushWithPreRoll on first onset, got {other:?}"),
        }

        // 3. Short 1-word answer reaching POST_SPEECH_CONFIRM_MS = 120 ms passes 100% raw.
        for step in 1..=6u64 {
            let f = noise_frame(20 + step);
            let out = gate.process(&f, speech_update(step as u32 * 20));
            assert!(matches!(out, ListeningGateOutput::Raw));
        }

        // 4. Natural 400 ms mid-sentence pause (20 non-speech frames <= 28): 100% raw untouched!
        for i in 30..50u64 {
            let f = noise_frame(i);
            let out = gate.process(&f, nonspeech_update);
            assert!(
                matches!(out, ListeningGateOutput::Raw),
                "400 ms mid-sentence pause frame {i} must pass raw untouched"
            );
        }

        // Resume speech briefly (resets trailing non-speech counter).
        assert!(matches!(
            gate.process(&noise_frame(50), speech_update(20)),
            ListeningGateOutput::Raw
        ));

        // 5. End of 1-word utterance: first 28 frames (560 ms) of kitchen noise pass raw,
        //    then frame 29 (> 560 ms) onward gates cleanly to pure digital silence (`0i16`).
        for i in 0..POST_SPEECH_HOLD_FRAMES {
            let f = noise_frame(60 + i as u64);
            assert!(
                matches!(gate.process(&f, nonspeech_update), ListeningGateOutput::Raw),
                "hold frame {i} within 560 ms must pass raw"
            );
        }
        let mut last_seven_raw_indices = Vec::new();
        for i in 0..10u64 {
            let idx = 100 + i;
            let f = noise_frame(idx);
            match gate.process(&f, nonspeech_update) {
                ListeningGateOutput::Zeroed(zf) => {
                    assert_eq!(zf.index, idx);
                    if i == 0 {
                        // First post-speech gated frame applies a smooth 20 ms cosine fade-out
                        // from raw audio down into the low comfort-noise floor (no abrupt cliff).
                        let tail_peak = zf.samples[zf.samples.len() - 8..]
                            .iter()
                            .map(|&s| s.unsigned_abs())
                            .max()
                            .unwrap_or(0);
                        assert!(
                            tail_peak <= (COMFORT_NOISE_PEAK as u16) * 4,
                            "post-speech fade-out tail should settle near comfort noise floor (tail_peak={tail_peak})"
                        );
                    } else {
                        assert!(
                            zf.samples
                                .iter()
                                .all(|&s| s.unsigned_abs() <= COMFORT_NOISE_PEAK as u16),
                            "gated post-speech frame {idx} must stay within ±{COMFORT_NOISE_PEAK} comfort-noise floor"
                        );
                        assert!(
                            zf.samples.iter().any(|&s| s != 0),
                            "post-speech comfort-noise floor should avoid abrupt 0i16 cliff"
                        );
                    }
                }
                other => panic!("expected Zeroed after 560 ms hold, got {other:?}"),
            }
            if i >= 10 - POST_SPEECH_LOOKBACK_FRAMES as u64 {
                last_seven_raw_indices.push(idx);
            }
        }

        // 6. User speaks another clause while gated: flushes 7-frame (140 ms) raw lookback cleanly!
        match gate.process(&noise_frame(200), speech_update(20)) {
            ListeningGateOutput::FlushWithPreRoll(lookback) => {
                let got_indices: Vec<u64> = lookback.iter().map(|f| f.index).collect();
                assert_eq!(got_indices, last_seven_raw_indices);
                assert_eq!(lookback.len(), POST_SPEECH_LOOKBACK_FRAMES);
                assert!(
                    lookback.iter().all(|f| f.samples.iter().any(|&s| s != 0)),
                    "flushed lookback frames must preserve raw un-zeroed PCM"
                );
            }
            other => panic!("expected FlushWithPreRoll(140ms lookback) on resumed speech, got {other:?}"),
        }
        assert!(matches!(
            gate.process(&noise_frame(201), speech_update(40)),
            ListeningGateOutput::Raw
        ));

        // 7. Sub-120 ms transient clink followed by 200+ ms non-speech re-arms pre-speech
        //    zeroing cleanly rather than latching forever, preserving 320 ms pre-roll for real speech.
        gate.reset();
        for i in 0..10u64 {
            assert!(matches!(
                gate.process(&noise_frame(i), nonspeech_update),
                ListeningGateOutput::Zeroed(_)
            ));
        }
        assert!(matches!(
            gate.process(&noise_frame(10), speech_update(20)),
            ListeningGateOutput::FlushWithPreRoll(_)
        ));
        for i in 11..11 + UNCONFIRMED_TRAILING_HOLD_FRAMES as u64 {
            assert!(matches!(
                gate.process(&noise_frame(i), nonspeech_update),
                ListeningGateOutput::Raw
            ));
        }
        let rearm_idx = 11 + UNCONFIRMED_TRAILING_HOLD_FRAMES as u64;
        assert!(matches!(
            gate.process(&noise_frame(rearm_idx), nonspeech_update),
            ListeningGateOutput::Zeroed(_)
        ));
        // Real speech later still receives a full 16-frame (320 ms) pre-roll flush.
        for i in (rearm_idx + 1)..(rearm_idx + 20) {
            assert!(matches!(
                gate.process(&noise_frame(i), nonspeech_update),
                ListeningGateOutput::Zeroed(_)
            ));
        }
        match gate.process(&noise_frame(rearm_idx + 20), speech_update(20)) {
            ListeningGateOutput::FlushWithPreRoll(preroll) => {
                assert_eq!(preroll.len(), PRE_SPEECH_PREROLL_FRAMES);
            }
            other => panic!("expected full 320 ms pre-roll after re-arm, got {other:?}"),
        }
    }

    #[cfg(feature = "qa")]
    struct PcmTapVoice {
        tx: tokio::sync::mpsc::UnboundedSender<quack_agent::voice::VoiceEvent>,
        rx: tokio::sync::Mutex<
            tokio::sync::mpsc::UnboundedReceiver<quack_agent::voice::VoiceEvent>,
        >,
        pcm: std::sync::Mutex<Vec<u8>>,
    }

    #[cfg(feature = "qa")]
    impl PcmTapVoice {
        fn new() -> Self {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            Self {
                tx,
                rx: tokio::sync::Mutex::new(rx),
                pcm: std::sync::Mutex::new(Vec::new()),
            }
        }
        fn pcm_bytes(&self) -> Vec<u8> {
            self.pcm.lock().unwrap().clone()
        }
    }

    #[cfg(feature = "qa")]
    #[async_trait::async_trait]
    impl quack_agent::voice::VoiceSession for PcmTapVoice {
        fn backend_name(&self) -> &'static str {
            "pcm-tap-gate"
        }
        async fn send_pcm16_16k(&self, pcm_bytes: &[u8]) -> Result<(), String> {
            self.pcm.lock().unwrap().extend_from_slice(pcm_bytes);
            Ok(())
        }
        async fn commit_audio(&self) -> Result<(), String> {
            Ok(())
        }
        async fn send_text(&self, _text: &str) -> Result<(), String> {
            Ok(())
        }
        async fn send_tool_response(
            &self,
            _call_id: &str,
            _name: &str,
            _response: serde_json::Value,
        ) -> Result<(), String> {
            Ok(())
        }
        async fn interrupt(&self) -> Result<(), String> {
            Ok(())
        }
        async fn next_event(
            &self,
            timeout: Duration,
        ) -> Result<Option<quack_agent::voice::VoiceEvent>, String> {
            let mut rx = self.rx.lock().await;
            Ok(tokio::time::timeout(timeout, rx.recv()).await.ok().flatten())
        }
        async fn close(&self) -> Result<(), String> {
            Ok(())
        }
    }

    #[cfg(feature = "qa")]
    fn spawn_pcm_tap_core() -> (tempfile::TempDir, Core, Arc<PcmTapVoice>) {
        spawn_pcm_tap_core_with_chime(true)
    }

    #[cfg(feature = "qa")]
    fn spawn_pcm_tap_core_with_chime(
        wake_chime: bool,
    ) -> (tempfile::TempDir, Core, Arc<PcmTapVoice>) {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.paths.state_dir = dir.path().display().to_string();
        config.quack.wake.wake_chime = wake_chime;
        let mut runtime = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        runtime.youtube_service = Some(Arc::new(quack_agent::youtube::YouTubeService::with_fixture()));
        let quack = crate::quack_bridge::QuackApplianceController::from_config_with_override(
            &config,
            Some(runtime),
        )
        .unwrap();
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui, _commands) = std::sync::mpsc::channel();
        let mut core = Core::new(
            CoreConfig {
                aec_enabled: true,
                wake_chime,
                ..Default::default()
            },
            Deps {
                player: audio::Player::headless(48_000),
                ui,
                mic: Arc::new(MicControl::default()),
                audio: None,
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: None,
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            Arc::clone(&quack),
            core_tx,
        );

        let voice = Arc::new(PcmTapVoice::new());
        quack.inject_qa_voice(voice.clone());
        core.handle(CoreEvent::QuackWakeDetected(wakeword::WakeDetection {
            id: "hey_quack".into(),
            phrase: "Hey Quack".into(),
            engine: wakeword::WakeEngineKind::MicroWakeWord,
            score: 0.94,
            threshold: 0.86,
            language_hint: Some("en".into()),
            at: Duration::from_secs(1),
            at_samples: 16_000,
        }));
        let _ = voice.tx.send(quack_agent::voice::VoiceEvent::SessionReady);
        std::thread::sleep(Duration::from_millis(40));
        (dir, core, voice)
    }

    #[cfg(feature = "qa")]
    #[test]
    fn listening_audio_gate_preserves_wake_preroll_and_quick_one_syllable_command() {
        let (_dir, mut core, voice) = spawn_pcm_tap_core();

        // 1. Wake pre-roll frames (wake_preroll: true) are held inside ListeningAudioGate while
        //    closed so an empty wake never emits raw `"Quack"` tail followed by digital zeros.
        let preroll_tone: Vec<i16> = (0..320).map(|i| if i % 2 == 0 { 900 } else { -900 }).collect();
        for idx in 0..4u64 {
            core.handle(CoreEvent::MicFrame {
                frame: CaptureFrame {
                    level: audio::Level::of(&preroll_tone),
                    samples: preroll_tone.clone().into(),
                    index: idx,
                },
                wake_preroll: true,
            });
        }
        std::thread::sleep(Duration::from_millis(40));
        let after_wake_preroll = voice.pcm_bytes();
        assert!(
            after_wake_preroll.iter().all(|&b| b == 0),
            "wake pre-roll must NOT stream raw PCM while ListeningAudioGate is closed (len={})",
            after_wake_preroll.len()
        );

        // 2. Pre-speech quiet noise (5 frames) emits pure digital silence (0i16) while buffering raw PCM.
        let noise_chunk: Vec<i16> = (0..320).map(|i| if i % 3 == 0 { 120 } else { -120 }).collect();
        for idx in 4..9u64 {
            core.handle(CoreEvent::MicFrame {
                frame: CaptureFrame {
                    level: audio::Level::of(&noise_chunk),
                    samples: noise_chunk.clone().into(),
                    index: idx,
                },
                wake_preroll: false,
            });
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && voice.pcm_bytes().len() < 5 * 640 {
            std::thread::sleep(Duration::from_millis(10));
        }
        let after_pre_noise = voice.pcm_bytes();
        assert_eq!(after_pre_noise.len(), 5 * 640);
        assert!(
            after_pre_noise.iter().all(|&b| b == 0),
            "empty wake + pre-speech room noise must stream 0i16 digital silence before speech onset"
        );

        // 2b. Real -34 dBFS pink/kitchen noise with NeuralVad + ListeningAudioGate:
        //     after NeuralVad settles past cold-boot frames (< 120 ms, re-armed cleanly),
        //     steady-state -34 dBFS kitchen noise stays 100% gated to 0i16, flushes 320 ms
        //     pre-roll immediately on real speech mixed in noise, and gates post-speech
        //     kitchen noise back to 0i16 after 560 ms!
        let mut kitchen_vad = audio::NeuralVad::new(audio::VadConfig::for_speaking_barge_in());
        let mut kitchen_gate = ListeningAudioGate::new();
        let mut s: u64 = 0x2026_1202_cafe_babe;
        let mut b0 = 0.0f32;
        let mut b1 = 0.0f32;
        let scale = 10.0f32.powf(-34.0 / 20.0) / 0.165;
        let mut next_kitchen = |idx: u64| -> CaptureFrame {
            let mut out = Vec::with_capacity(320);
            for sample_i in 0..320 {
                s ^= s >> 12;
                s ^= s << 25;
                s ^= s >> 27;
                let w = ((s.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 40) as f32
                    / (1u64 << 24) as f32)
                    * 2.0
                    - 1.0;
                b0 = 0.96 * b0 + 0.04 * w;
                b1 = 0.78 * b1 + 0.22 * w;
                let t = (idx * 320 + sample_i as u64) as f32 / 16_000.0;
                let hum = 0.015 * (std::f32::consts::TAU * 60.0 * t).sin()
                    + 0.010 * (std::f32::consts::TAU * 120.0 * t).sin();
                let y = ((0.55 * b0 + 0.35 * b1 + 0.10 * w) * scale + hum).clamp(-0.95, 0.95);
                out.push((y * 32767.0).round() as i16);
            }
            CaptureFrame {
                level: audio::Level::of(&out),
                samples: out.into(),
                index: idx,
            }
        };
        // Feed 60 frames (1.2 s) of continuous -34 dBFS kitchen noise; verify steady-state
        // frames (40..60) are 100% gated to 0i16 digital silence.
        let mut steady_pre_zeroed = 0usize;
        for idx in 0..60u64 {
            let f = next_kitchen(idx);
            let upd = kitchen_vad.feed(&f.samples);
            let out = kitchen_gate.process_with_noise_floor(
                &f,
                upd,
                kitchen_vad.last_chunk_voiced(),
                kitchen_vad.noise_floor_dbfs(),
            );
            if idx >= 40 && matches!(out, ListeningGateOutput::Zeroed(_)) {
                steady_pre_zeroed += 1;
            }
        }
        assert_eq!(
            steady_pre_zeroed, 20,
            "steady-state -34 dBFS kitchen noise must stay 100% gated to 0i16"
        );

        // Mix real speech into -34 dBFS kitchen noise -> gate flushes 16-frame (320 ms) pre-roll!
        let wav_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/e2e-okay-alfred-what-time.wav");
        let speech_samples: Vec<i16> = hound::WavReader::open(&wav_path)
            .unwrap()
            .samples::<i16>()
            .map(Result::unwrap)
            .collect();
        let active_start = speech_samples
            .windows(320)
            .position(|w| audio::Level::of(w).rms_dbfs > -24.0)
            .unwrap();
        let mut flushed_preroll_len = None;
        let mut frame_idx = 60u64;
        for chunk in speech_samples[active_start..active_start + 35 * 320].chunks_exact(320) {
            let bg = next_kitchen(frame_idx);
            let mixed: Vec<i16> = chunk
                .iter()
                .zip(bg.samples.iter())
                .map(|(&sp, &bg_s)| sp.saturating_add(bg_s))
                .collect();
            let f = CaptureFrame {
                level: audio::Level::of(&mixed),
                samples: mixed.into(),
                index: frame_idx,
            };
            let upd = kitchen_vad.feed(&f.samples);
            if let ListeningGateOutput::FlushWithPreRoll(preroll) = kitchen_gate
                .process_with_noise_floor(
                    &f,
                    upd,
                    kitchen_vad.last_chunk_voiced(),
                    kitchen_vad.noise_floor_dbfs(),
                )
            {
                flushed_preroll_len.get_or_insert(preroll.len());
            }
            frame_idx += 1;
        }
        assert_eq!(
            flushed_preroll_len,
            Some(PRE_SPEECH_PREROLL_FRAMES),
            "speech onset in -34 dBFS kitchen noise must flush full 320 ms (16-frame) pre-roll"
        );
        // Trailing -34 dBFS kitchen noise gates back to comfort noise via noisy-room fast-gate
        // (360 ms hold), leaving the remainder of a 60-frame (1.2 s) tail gated.
        let mut post_zeroed = 0usize;
        for _ in 0..60 {
            let bg = next_kitchen(frame_idx);
            let upd = kitchen_vad.feed(&bg.samples);
            if matches!(
                kitchen_gate.process_with_noise_floor(
                    &bg,
                    upd,
                    kitchen_vad.last_chunk_voiced(),
                    kitchen_vad.noise_floor_dbfs(),
                ),
                ListeningGateOutput::Zeroed(_)
            ) {
                post_zeroed += 1;
            }
            frame_idx += 1;
        }
        assert!(
            post_zeroed >= 20,
            "trailing -34 dBFS kitchen noise after speech must gate to comfort noise (post_zeroed={post_zeroed})"
        );

        // 3. Quick 1-syllable command (140 ms real speech from fixture) immediately flushes the
        //    5 buffered raw pre-roll frames + live speech frames, and after 560 ms trailing hold
        //    gates subsequent noise back to 0i16!
        let wav_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/e2e-okay-alfred-what-time.wav");
        let speech_samples: Vec<i16> = hound::WavReader::open(&wav_path)
            .unwrap()
            .samples::<i16>()
            .map(Result::unwrap)
            .collect();
        let active_start = speech_samples
            .windows(320)
            .position(|w| audio::Level::of(w).rms_dbfs > -24.0)
            .unwrap();
        let cmd_chunks: Vec<&[i16]> = speech_samples[active_start..active_start + 10 * 320]
            .chunks_exact(320)
            .collect();
        for (i, chunk) in cmd_chunks.iter().enumerate() {
            core.handle(CoreEvent::MicFrame {
                frame: CaptureFrame {
                    level: audio::Level::of(chunk),
                    samples: chunk.to_vec().into(),
                    index: 9 + i as u64,
                },
                wake_preroll: false,
            });
        }
        // With default wake_chime=true, arm_wake_chime_warmup() extends warmup to 9 frames (180 ms):
        // 5 noise + first 4 speech frames emit Zeroed (9 frames) while preserving all audio in the
        // pre-roll ring, then frame 13 flushes 13 pre-roll frames (4 wake_preroll + 5 noise + 4 speech)
        // followed by 6 live speech frames -> total 9 + 13 + 6 = 28 frames, zero lost audio!
        let expected_after_cmd = (9 + 4 + 5 + cmd_chunks.len()) * 640;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && voice.pcm_bytes().len() < expected_after_cmd {
            std::thread::sleep(Duration::from_millis(10));
        }
        let after_cmd = voice.pcm_bytes();
        assert!(
            after_cmd.len() >= expected_after_cmd,
            "quick 1-syllable command must flush wake_preroll + pre-roll + live speech ({} < {})",
            after_cmd.len(),
            expected_after_cmd
        );
        assert!(
            after_cmd[..9 * 640].iter().all(|&b| b == 0),
            "9 chime warmup frames (180 ms) must emit digital zeros before flush"
        );
        assert!(
            after_cmd[9 * 640..13 * 640].iter().any(|&b| b != 0),
            "flushed wake pre-roll frames must arrive intact once real speech opens gate"
        );
        assert!(
            after_cmd[13 * 640..18 * 640].iter().any(|&b| b != 0),
            "flushed pre-speech pre-roll frames must contain raw non-zero PCM"
        );
        assert!(
            after_cmd[18 * 640..28 * 640].iter().any(|&b| b != 0),
            "all 10 command speech frames (4 buffered during warmup + 6 live) must arrive intact"
        );

        // 3b. With wake_chime=false, the 3-frame (60 ms) baseline warmup flushes at frame 5
        //     (5 quiet Zeroed + 4 wake_preroll + 5 noise + 10 live speech = 24 frames).
        {
            let (_dir_no_chime, mut core_nc, voice_nc) = spawn_pcm_tap_core_with_chime(false);
            for idx in 0..4u64 {
                core_nc.handle(CoreEvent::MicFrame {
                    frame: CaptureFrame {
                        level: audio::Level::of(&preroll_tone),
                        samples: preroll_tone.clone().into(),
                        index: idx,
                    },
                    wake_preroll: true,
                });
            }
            for idx in 4..9u64 {
                core_nc.handle(CoreEvent::MicFrame {
                    frame: CaptureFrame {
                        level: audio::Level::of(&noise_chunk),
                        samples: noise_chunk.clone().into(),
                        index: idx,
                    },
                    wake_preroll: false,
                });
            }
            for (i, chunk) in cmd_chunks.iter().enumerate() {
                core_nc.handle(CoreEvent::MicFrame {
                    frame: CaptureFrame {
                        level: audio::Level::of(chunk),
                        samples: chunk.to_vec().into(),
                        index: 9 + i as u64,
                    },
                    wake_preroll: false,
                });
            }
            let expected_nc = (5 + 4 + 5 + cmd_chunks.len()) * 640;
            let dl_nc = Instant::now() + Duration::from_secs(2);
            while Instant::now() < dl_nc && voice_nc.pcm_bytes().len() < expected_nc {
                std::thread::sleep(Duration::from_millis(10));
            }
            let after_nc = voice_nc.pcm_bytes();
            assert!(after_nc.len() >= expected_nc);
            assert!(
                after_nc[5 * 640..9 * 640].iter().any(|&b| b != 0),
                "wake_chime=false must flush wake pre-roll intact right after 5 pre-speech noise frames"
            );
            assert!(
                after_nc[9 * 640..14 * 640].iter().any(|&b| b != 0),
                "wake_chime=false must flush pre-speech noise frames intact"
            );
            core_nc.handle(CoreEvent::Ui(UiEvent::Stop));
        }

        // 4. `QuackVoiceUserActivity` also unlocks pre-speech gate and flushes buffered frames.
        core.listening_gate.reset();
        let before_ua = voice.pcm_bytes().len();
        for idx in 100..103u64 {
            core.handle(CoreEvent::MicFrame {
                frame: CaptureFrame {
                    level: audio::Level::of(&noise_chunk),
                    samples: noise_chunk.clone().into(),
                    index: idx,
                },
                wake_preroll: false,
            });
        }
        core.handle(CoreEvent::QuackVoiceUserActivity);
        let expected_after_ua = before_ua + (3 + 3) * 640;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && voice.pcm_bytes().len() < expected_after_ua {
            std::thread::sleep(Duration::from_millis(10));
        }
        let after_ua = voice.pcm_bytes();
        assert!(after_ua.len() >= expected_after_ua);
        assert!(
            after_ua[before_ua + 3 * 640..].iter().any(|&b| b != 0),
            "QuackVoiceUserActivity must flush buffered pre-speech frames immediately"
        );

        core.handle(CoreEvent::Ui(UiEvent::Stop));
    }

    #[cfg(feature = "qa")]
    #[test]
    fn quack_wake_during_thinking_ignored_and_speaking_barges_in_without_dropping_session() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.paths.state_dir = dir.path().display().to_string();
        let mut runtime = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        runtime.youtube_service = Some(Arc::new(quack_agent::youtube::YouTubeService::with_fixture()));
        let quack = crate::quack_bridge::QuackApplianceController::from_config_with_override(
            &config,
            Some(runtime),
        )
        .unwrap();
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui, _commands) = std::sync::mpsc::channel();
        let mic = Arc::new(MicControl::default());
        let mut core = Core::new(
            CoreConfig {
                aec_enabled: true,
                ..Default::default()
            },
            Deps {
                player: audio::Player::headless(48_000),
                ui,
                mic: Arc::clone(&mic),
                audio: None,
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: None,
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            Arc::clone(&quack),
            core_tx,
        );

        let make_det = || wakeword::WakeDetection {
            id: "hey_quack".into(),
            phrase: "Hey Quack".into(),
            engine: wakeword::WakeEngineKind::MicroWakeWord,
            score: 0.94,
            threshold: 0.86,
            language_hint: Some("en".into()),
            at: Duration::from_secs(3),
            at_samples: 48_000,
        };

        // Start a live voice session (turn 1).
        let transport = Arc::new(crate::quack_qa::ScriptedVoice::default());
        transport.push(quack_agent::voice::VoiceEvent::SessionReady);
        quack.inject_qa_voice(transport.clone());
        core.handle(CoreEvent::QuackWakeDetected(make_det()));
        assert_eq!(core.phase, Phase::Listening);
        let initial_turn_id = quack.runtime().ctx.sessions.current_turn_id();
        assert!(initial_turn_id > 0);

        // 1. Phase::Thinking with active quack_voice: wake event MUST be ignored, keeping the
        //    warm WebSocket turn alive and MicMode::Stream untouched.
        core.handle(CoreEvent::QuackVoiceThinking);
        assert_eq!(core.phase, Phase::Thinking);
        assert_eq!(mic.mode(), MicMode::Stream);
        core.handle(CoreEvent::QuackWakeDetected(make_det()));
        assert_eq!(core.phase, Phase::Thinking);
        assert!(core.quack_voice.is_some());
        assert_eq!(mic.mode(), MicMode::Stream);
        assert_eq!(
            quack.runtime().ctx.sessions.current_turn_id(),
            initial_turn_id,
            "Thinking wake must NOT tear down or restart the active voice session"
        );

        // 2. Phase::Speaking inside onset grace: wake event MUST be ignored.
        core.handle(CoreEvent::QuackVoiceSpeaking);
        assert_eq!(core.phase, Phase::Speaking);
        core.handle(CoreEvent::QuackWakeDetected(make_det()));
        assert_eq!(core.phase, Phase::Speaking);
        assert!(core.quack_voice.is_some());
        assert_eq!(
            quack.runtime().ctx.sessions.current_turn_id(),
            initial_turn_id,
            "Speaking onset-grace wake must NOT tear down or interrupt the active session"
        );

        // 3. Phase::Speaking past grace: in-session barge-in transitions cleanly to
        //    Phase::Listening WITHOUT dropping/reconnecting quack_voice, and arms a
        //    false-interruption retract.
        core.duplex
            .set_speaking_started_at_for_test(Instant::now() - Duration::from_millis(1_000));
        core.handle(CoreEvent::QuackWakeDetected(make_det()));
        assert_eq!(core.phase, Phase::Listening);
        assert!(core.quack_voice.is_some());
        assert!(core.duplex.has_no_speech_deadline());
        assert_eq!(mic.mode(), MicMode::Stream);
        // The async bridge fences the previous reply with a new turn ID
        // while keeping the original transport and handle alive. Comparing
        // the mutable turn counter to the initial ID races that transition.
        let deadline = Instant::now() + Duration::from_secs(3);
        while quack.runtime().ctx.sessions.current_turn_id() == initial_turn_id
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(quack.runtime().ctx.sessions.current_turn_id(), initial_turn_id + 1);
        assert_eq!(core.quack_voice.as_ref().unwrap().turn_id(), initial_turn_id);
        assert!(!transport.closed(), "wake must keep the original transport open");
        let recent = quack.runtime().ctx.traces.recent(1);
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].status, "interrupted");
        assert_eq!(recent[0].session_id, Some(initial_turn_id));

        core.handle(CoreEvent::Ui(UiEvent::Stop));
    }

    #[cfg(feature = "qa")]
    #[test]
    fn local_barge_in_and_interrupted_stream_continuously_without_preroll_hole() {
        let (_dir, mut core, voice) = spawn_pcm_tap_core();
        core.handle(CoreEvent::QuackVoiceSpeaking);
        assert_eq!(core.phase, Phase::Speaking);
        core.duplex
            .set_speaking_started_at_for_test(Instant::now() - Duration::from_millis(1_000));

        let wav_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/e2e-okay-alfred-what-time.wav");
        let speech_samples: Vec<i16> = hound::WavReader::open(&wav_path)
            .unwrap()
            .samples::<i16>()
            .map(Result::unwrap)
            .collect();
        let active_start = speech_samples
            .windows(320)
            .position(|w| audio::Level::of(w).rms_dbfs > -24.0)
            .unwrap();
        let speech_chunks: Vec<&[i16]> = speech_samples[active_start..active_start + 35 * 320]
            .chunks_exact(320)
            .collect();

        let before_barge = voice.pcm_bytes().len();
        let mut barge_idx = None;
        for (idx, chunk) in speech_chunks.iter().enumerate() {
            core.handle(CoreEvent::MicFrame {
                frame: CaptureFrame {
                    level: audio::Level::of(chunk),
                    samples: chunk.to_vec().into(),
                    index: idx as u64,
                },
                wake_preroll: false,
            });
            if core.phase == Phase::Listening {
                barge_idx = Some(idx);
                break;
            }
        }
        let barge_idx = barge_idx.expect("real speech over Speaking must trigger LocalBargeInSpeaking");
        assert!(
            core.listening_gate.is_speech_seen(),
            "LocalBargeInSpeaking must mark listening_gate speech_seen immediately after set_phase"
        );

        let flushed_count = (barge_idx + 1).min(15);
        let expected_after_barge =
            before_barge + (SPEAKING_BARGE_IN_SILENCE_PREFIX_FRAMES + flushed_count) * 640;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && voice.pcm_bytes().len() < expected_after_barge {
            std::thread::sleep(Duration::from_millis(10));
        }
        let after_barge_len = voice.pcm_bytes().len();
        assert!(after_barge_len >= expected_after_barge);

        // Next 4 live speech frames immediately after LocalBargeInSpeaking preroll must stream raw
        // with zero 60 ms (`0i16` warmup) hole inside the interrupting utterance.
        for offset in 1..=4usize {
            let chunk = speech_chunks[barge_idx + offset];
            core.handle(CoreEvent::MicFrame {
                frame: CaptureFrame {
                    level: audio::Level::of(chunk),
                    samples: chunk.to_vec().into(),
                    index: (barge_idx + offset) as u64,
                },
                wake_preroll: false,
            });
        }
        let expected_after_cont = after_barge_len + 4 * 640;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && voice.pcm_bytes().len() < expected_after_cont {
            std::thread::sleep(Duration::from_millis(10));
        }
        let after_cont = voice.pcm_bytes();
        assert!(after_cont.len() >= expected_after_cont);
        for frame_i in 0..4usize {
            let slice = &after_cont[after_barge_len + frame_i * 640..after_barge_len + (frame_i + 1) * 640];
            assert!(
                slice.iter().any(|&b| b != 0),
                "post-LocalBargeInSpeaking live frame {frame_i} must not be zeroed (60 ms hole bug)"
            );
        }

        // Same invariant for server-confirmed `CoreEvent::QuackVoiceInterrupted`.
        core.handle(CoreEvent::QuackVoiceSpeaking);
        assert_eq!(core.phase, Phase::Speaking);
        let before_interrupt = voice.pcm_bytes().len();
        core.handle(CoreEvent::QuackVoiceInterrupted);
        assert_eq!(core.phase, Phase::Listening);
        assert!(
            core.listening_gate.is_speech_seen(),
            "QuackVoiceInterrupted must mark listening_gate speech_seen immediately after set_phase"
        );
        for offset in 5..=8usize {
            let chunk = speech_chunks[barge_idx + offset];
            core.handle(CoreEvent::MicFrame {
                frame: CaptureFrame {
                    level: audio::Level::of(chunk),
                    samples: chunk.to_vec().into(),
                    index: (barge_idx + offset) as u64,
                },
                wake_preroll: false,
            });
        }
        let expected_after_int = before_interrupt + 4 * 640;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && voice.pcm_bytes().len() < expected_after_int {
            std::thread::sleep(Duration::from_millis(10));
        }
        let after_int = voice.pcm_bytes();
        assert!(after_int.len() >= expected_after_int);
        for frame_i in 0..4usize {
            let slice = &after_int[before_interrupt + frame_i * 640..before_interrupt + (frame_i + 1) * 640];
            assert!(
                slice.iter().any(|&b| b != 0),
                "post-QuackVoiceInterrupted live frame {frame_i} must not be zeroed (60 ms hole bug)"
            );
        }

        core.handle(CoreEvent::Ui(UiEvent::Stop));
    }

    #[test]
    fn listening_audio_gate_all_state_transitions_and_immediate_confirm_preroll() {
        let mk_frame = |index: u64, val: i16| -> CaptureFrame {
            let samples = vec![val; 320];
            CaptureFrame {
                level: audio::Level::of(&samples),
                samples: samples.into(),
                index,
            }
        };
        let mk_vad = |voice_active: bool, sustained_speech_ms: u32| audio::VadFrameUpdate {
            peak_prob: if voice_active || sustained_speech_ms > 0 { 0.9 } else { 0.05 },
            voice_active,
            sustained_speech_ms,
            barge_in_triggered: false,
            followup_speech_triggered: false,
            ..Default::default()
        };

        // 1. PreSpeechBuffering warmup (3 frames) zeros output even if voice_active is true,
        //    while buffering raw frames; immediate >= 120 ms onset drains full 320 ms preroll
        //    BEFORE entering SpeechConfirmed (regression test for pre-roll clobber bug).
        let mut gate = ListeningAudioGate::new();
        assert!(!gate.is_speech_seen());
        for idx in 0..PRE_SPEECH_WARMUP_FRAMES as u64 {
            assert!(matches!(
                gate.process(&mk_frame(idx, 500 + idx as i16), mk_vad(true, 40)),
                ListeningGateOutput::Zeroed(_)
            ));
            assert!(!gate.is_speech_seen());
        }
        // Buffer past capacity so ring retains newest PRE_SPEECH_PREROLL_FRAMES (indices 4..20).
        for idx in (PRE_SPEECH_WARMUP_FRAMES as u64)..20 {
            assert!(matches!(
                gate.process(&mk_frame(idx, 100 + idx as i16), mk_vad(false, 0)),
                ListeningGateOutput::Zeroed(_)
            ));
        }
        match gate.process(&mk_frame(20, 999), mk_vad(true, POST_SPEECH_CONFIRM_MS)) {
            ListeningGateOutput::FlushWithPreRoll(flushed) => {
                assert_eq!(flushed.len(), PRE_SPEECH_PREROLL_FRAMES);
                assert_eq!(flushed.first().unwrap().index, 4);
                assert_eq!(flushed.last().unwrap().index, 19);
            }
            other => panic!("expected FlushWithPreRoll preserving 320 ms ring, got {other:?}"),
        }
        assert!(matches!(
            gate.state,
            ListeningGateState::SpeechConfirmed {
                trailing_nonspeech: 0,
                ..
            }
        ));
        assert!(gate.is_speech_seen());

        // 2. Transient onset -> UnconfirmedTransient -> 200 ms hold -> re-arm preserves 320 ms
        //    ring cleanly in PreSpeechBuffering with warmup_remaining == 0.
        gate.reset();
        for idx in 0..5u64 {
            assert!(matches!(
                gate.process(&mk_frame(idx, 200 + idx as i16), mk_vad(false, 0)),
                ListeningGateOutput::Zeroed(_)
            ));
        }
        match gate.process(&mk_frame(5, 800), mk_vad(true, 20)) {
            ListeningGateOutput::FlushWithPreRoll(flushed) => assert_eq!(flushed.len(), 5),
            other => panic!("expected initial preroll flush, got {other:?}"),
        }
        assert!(matches!(
            gate.state,
            ListeningGateState::UnconfirmedTransient { .. }
        ));
        for idx in 6..=(6 + UNCONFIRMED_TRAILING_HOLD_FRAMES as u64 - 1) {
            assert!(matches!(
                gate.process(&mk_frame(idx, 50), mk_vad(false, 0)),
                ListeningGateOutput::Raw
            ));
        }
        assert!(matches!(
            gate.process(&mk_frame(16, 51), mk_vad(false, 0)),
            ListeningGateOutput::Zeroed(_)
        ));
        assert!(matches!(
            gate.state,
            ListeningGateState::PreSpeechBuffering {
                warmup_remaining: 0,
                ..
            }
        ));
        assert!(!gate.is_speech_seen());
        // Next speech onset after re-arm must flush retained ring immediately (0 warmup hole).
        match gate.process(&mk_frame(17, 900), mk_vad(true, 20)) {
            ListeningGateOutput::FlushWithPreRoll(flushed) => {
                assert_eq!(flushed.len(), UNCONFIRMED_TRAILING_HOLD_FRAMES + 1);
            }
            other => panic!("expected immediate flush after re-arm without warmup hole, got {other:?}"),
        }

        // 3. SpeechConfirmed -> 560 ms hold (uses sustained_speech_ms > 0) -> PostSpeechGated
        //    -> 40 ms (2-frame) lookback flush on resume.
        assert!(matches!(
            gate.process(&mk_frame(18, 901), mk_vad(true, POST_SPEECH_CONFIRM_MS)),
            ListeningGateOutput::Raw
        ));
        assert!(matches!(
            gate.state,
            ListeningGateState::SpeechConfirmed { .. }
        ));
        // Even if voice_active is true, sustained_speech_ms == 0 must advance trailing hold.
        for offset in 0..POST_SPEECH_HOLD_FRAMES as u64 {
            assert!(matches!(
                gate.process(&mk_frame(19 + offset, 20), mk_vad(true, 0)),
                ListeningGateOutput::Raw
            ));
        }
        // Entering PostSpeechGated crossfades to comfort noise and records 7 lookback frames (indices 48..=54).
        for idx in 47..=54u64 {
            assert!(matches!(
                gate.process(&mk_frame(idx, 30 + idx as i16), mk_vad(false, 0)),
                ListeningGateOutput::Zeroed(_)
            ));
        }
        assert!(matches!(gate.state, ListeningGateState::PostSpeechGated { .. }));
        match gate.process(&mk_frame(55, 950), mk_vad(true, 20)) {
            ListeningGateOutput::FlushWithPreRoll(flushed) => {
                assert_eq!(flushed.len(), POST_SPEECH_LOOKBACK_FRAMES);
                assert_eq!(flushed[0].index, 48);
                assert_eq!(flushed[6].index, 54);
            }
            other => panic!("expected 140 ms lookback flush on speech resume, got {other:?}"),
        }
        assert!(matches!(
            gate.state,
            ListeningGateState::SpeechConfirmed {
                trailing_nonspeech: 0,
                ..
            }
        ));

        // 4. mark_speech_seen() immediately transitions PreSpeechBuffering past 60 ms warmup,
        //    but never re-opens PostSpeechGated on late server InputTranscript arrivals.
        gate.reset();
        let pre = gate.mark_speech_seen(false);
        assert!(pre.is_empty());
        assert!(gate.is_speech_seen());
        assert!(matches!(
            gate.process(&mk_frame(100, 777), mk_vad(false, 20)),
            ListeningGateOutput::Raw
        ));
        for i in 0..=POST_SPEECH_HOLD_FRAMES {
            let _ = gate.process(&mk_frame(200 + i as u64, 420), mk_vad(false, 0));
        }
        assert!(matches!(gate.state, ListeningGateState::PostSpeechGated { .. }));
        assert!(
            gate.mark_speech_seen(false).is_empty(),
            "late InputTranscript must not flush raw noise out of PostSpeechGated"
        );
        assert!(
            matches!(gate.state, ListeningGateState::PostSpeechGated { .. }),
            "PostSpeechGated must stay gated until genuine local speech resumes"
        );
    }

    #[cfg(feature = "qa")]
    #[test]
    fn rendered_reply_uses_the_ambient_room_floor_for_double_talk() {
        let (_dir, mut core, _voice) = spawn_pcm_tap_core();
        core.d.mic.set_ambient_noise_floor_dbfs(-34.0);
        core.handle(CoreEvent::QuackVoiceSpeaking);
        core.vad.seed_noise_floor_dbfs(-58.0);
        let stream = core.d.player.open_voice_stream(audio::StreamFormat {
            rate: 48_000, width: 2, channels: 1,
        });
        // Push > 50 ms (2,400 frames at 48 kHz) so the voice stream clears its prebuffer.
        stream.push(&8000i16.to_le_bytes().repeat(2_880)).unwrap();
        core.d.player.render_frames(480, 1);
        assert!(core.d.player.voice_output_rms_dbfs() > -40.0);
        let samples: Arc<[i16]> = vec![100i16; 320].into();
        core.on_mic(CaptureFrame { level: audio::Level::of(&samples), samples, index: 0 }, false);
        assert!(core.vad.noise_floor_dbfs() >= -34.0);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn thinking_holds_render_echo_until_the_mixer_is_quiet() {
        let (_dir, mut core, voice) = spawn_pcm_tap_core();
        core.handle(CoreEvent::QuackVoiceThinking);
        assert_eq!(core.phase, Phase::Thinking);
        let clip = Arc::new(audio::Clip { samples: vec![8000; 960] });
        core.d.player.play(&clip);
        core.d.player.render_frames(480, 1);
        assert!(core.d.player.output_level().rms_dbfs > -55.0);
        let frame = |i, sample| CaptureFrame {
            index: i, samples: vec![sample; 320].into(), level: audio::Level::of(&[sample]),
        };
        core.on_mic(frame(0, 3000), false);
        assert_eq!(core.speaking_barge_in_preroll.len(), 1);
        core.d.player.render_frames(48_000, 1);
        core.d.player.render_frames(480, 1);
        assert!(core.d.player.output_level().rms_dbfs <= -55.0);
        core.on_mic(frame(1, 1000), false);
        let deadline = Instant::now() + Duration::from_secs(2);
        while voice.pcm_bytes().is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(voice.pcm_bytes(), 1000i16.to_le_bytes().repeat(320));
        assert!(core.speaking_barge_in_preroll.is_empty());
    }

    #[test]
    fn barge_in_preroll_start_index_trims_leading_echo_across_real_vad_hangover_gap() {
        let wav_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/e2e-okay-alfred-what-time.wav");
        let speech_samples: Vec<i16> = hound::WavReader::open(&wav_path)
            .unwrap()
            .samples::<i16>()
            .map(Result::unwrap)
            .collect();
        // Pick an active voiced slice (>= -22 dBFS) from the real speech fixture.
        let active_chunks: Vec<Vec<i16>> = speech_samples
            .chunks_exact(320)
            .filter(|c| audio::Level::of(c).rms_dbfs > -22.0)
            .take(12)
            .map(|c| c.to_vec())
            .collect();
        assert!(active_chunks.len() >= 10, "need >= 200 ms active speech frames");

        let mut vad = audio::NeuralVad::new(audio::VadConfig::for_speaking_barge_in());
        let silence = vec![0i16; 320];
        let mut preroll = VecDeque::new();
        let mut idx = 0u64;
        let mut push_frame = |vad: &mut audio::NeuralVad, samples: &[i16], armed: bool| -> audio::VadFrameUpdate {
            let upd = if armed {
                vad.feed_during_playback(samples)
            } else {
                audio::VadFrameUpdate::default()
            };
            let speech = armed && vad.last_chunk_voiced();
            preroll.push_back((
                CaptureFrame {
                    index: idx,
                    samples: samples.to_vec().into(),
                    level: audio::Level::of(samples),
                },
                speech,
            ));
            idx += 1;
            upd
        };

        // 1. 4 frames (80 ms) grace window (unarmed).
        for _ in 0..4 {
            push_frame(&mut vad, &silence, false);
        }
        // 2. 6 frames (120 ms) echo blip that wakes up real NeuralVad + its 250 ms hangover.
        let mut saw_echo_voiced = false;
        for c in &active_chunks[..6] {
            let _ = push_frame(&mut vad, c, true);
            saw_echo_voiced |= vad.last_chunk_voiced();
        }
        assert!(saw_echo_voiced, "echo burst must register as voiced on real NeuralVad");
        // 3. 11 frames (220 ms) quiet gap: `voice_active` stays true via 250 ms hangover,
        //    yet `last_chunk_voiced()` drops immediately to false!
        let mut hangover_masked_gap = false;
        let mut unvoiced_gap_frames = 0usize;
        for _ in 0..11 {
            let upd = push_frame(&mut vad, &silence, true);
            hangover_masked_gap |= upd.voice_active;
            if !vad.last_chunk_voiced() {
                unvoiced_gap_frames += 1;
            }
        }
        assert!(
            hangover_masked_gap,
            "real NeuralVad 250 ms hangover must keep voice_active=true across the 220 ms gap"
        );
        assert!(
            unvoiced_gap_frames >= 9,
            "instantaneous last_chunk_voiced must clear across the 220 ms gap (got {unvoiced_gap_frames})"
        );
        // 4. User barge-in utterance after the 220 ms gap: 8 frames speech + 2 frames pause + 8 frames speech.
        let utterance_start = 4 + 6 + 11;
        for c in &active_chunks[..8] {
            push_frame(&mut vad, c, true);
        }
        for _ in 0..2 {
            push_frame(&mut vad, &silence, true);
        }
        for c in &active_chunks[..8] {
            push_frame(&mut vad, c, true);
        }

        let start = barge_in_preroll_start_index(&preroll);
        assert!(
            start >= 10 && start <= utterance_start,
            "must trim echo blip (frames 4..10) across 220 ms hangover gap while preserving consonant lead-in before frame {utterance_start}, got start={start}"
        );
    }

    #[cfg(feature = "qa")]
    #[test]
    fn thinking_chime_waits_for_silence_and_repeats_only_once() {
        let (_dir, mut core, _voice) = spawn_pcm_tap_core_with_chime(false);
        core.quack_voice.as_ref().unwrap().mark_local_vad_eos();
        core.handle(CoreEvent::QuackVoiceThinking);
        let start = core.thinking_started_at.unwrap();
        let mut advance = |ms, expected| {
            core.tick_at(start + Duration::from_millis(ms));
            let output = core.d.player.render_frames(14_400, 1);
            assert_eq!(output.iter().any(|&s| s != 0), expected, "at {ms} ms");
        };
        advance(649, false);
        advance(650, true);
        advance(4_649, false);
        advance(4_650, true);
        advance(10_000, false);
        assert_eq!(core.summary.cues, ["thinking", "thinking"]);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn thinking_chime_fires_between_housekeeping_ticks() {
        let (_dir, mut core, _voice) = spawn_pcm_tap_core_with_chime(false);
        core.quack_voice.as_ref().unwrap().mark_local_vad_eos();
        core.handle(CoreEvent::QuackVoiceThinking);
        // Exercise the actual receive loop with no mic or UI messages to wake it.
        core.thinking_chime_due = Some(ThinkingChime::new(
            Instant::now() + Duration::from_millis(80),
            false,
        ));
        let player = core.d.player.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let sink = std::thread::spawn(move || {
            let until = Instant::now() + Duration::from_millis(700);
            let mut heard = false;
            while Instant::now() < until && !heard {
                std::thread::sleep(Duration::from_millis(10));
                heard = player.render_frames(480, 1).iter().any(|&s| s != 0);
            }
            tx.send(CoreEvent::QuackVoiceSpeaking).unwrap();
            tx.send(CoreEvent::Quit).unwrap();
            heard
        });
        let summary = core.run(rx);
        assert!(
            sink.join().unwrap(),
            "cue missed before the next one-second tick"
        );
        assert_eq!(summary.cues, ["thinking"]);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn thinking_chime_catches_late_confirmation_while_still_waiting() {
        let (_dir, mut core, _voice) = spawn_pcm_tap_core_with_chime(false);
        core.handle(CoreEvent::QuackVoiceThinking);
        let due = core.thinking_chime_due.unwrap().due;
        core.tick_at(due);
        assert!(core.summary.cues.is_empty(), "provisional speech end");
        core.quack_voice.as_ref().unwrap().mark_local_vad_eos();
        core.tick_at(due + Duration::from_millis(250));
        assert_eq!(core.summary.cues, ["thinking"]);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn thinking_chime_waits_out_an_isolated_speech_candidate() {
        let (_dir, mut core, _voice) = spawn_pcm_tap_core_with_chime(false);
        core.quack_voice.as_ref().unwrap().mark_local_vad_eos();
        core.handle(CoreEvent::QuackVoiceThinking);
        let due = Instant::now() + Duration::from_millis(100);
        core.thinking_chime_due = Some(ThinkingChime::new(due, false));
        // End the burst on the very first positive frame, before sustained speech.
        let stop =
            audio::Clip::decode_for_speech(include_bytes!("../fixtures/e2e-stop-en.wav")).unwrap();
        let feed = |core: &mut Core, index, samples: &[i16]| {
            core.on_mic(
                CaptureFrame {
                    index,
                    samples: samples.to_vec().into(),
                    level: audio::Level::of(samples),
                },
                false,
            );
        };
        for (i, chunk) in stop.chunks_exact(320).enumerate() {
            feed(&mut core, i as u64, chunk);
            if core.vad.followup_candidate() {
                break;
            }
        }
        assert!(core.vad.followup_candidate());
        core.tick_at(due);
        assert!(core.summary.cues.is_empty());
        for i in 100..120 {
            feed(&mut core, i, &[0; 320]);
        }
        let retry = core.thinking_chime_due.unwrap().due;
        assert!(retry > due);
        core.tick_at(retry - Duration::from_millis(1));
        assert!(core.summary.cues.is_empty());
        core.tick_at(retry);
        assert_eq!(core.summary.cues, ["thinking"]);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn thinking_chime_tracks_mixer_completion_and_preemption() {
        for interrupted in [false, true] {
            let (_dir, mut core, _voice) = spawn_pcm_tap_core_with_chime(false);
            core.quack_voice.as_ref().unwrap().mark_local_vad_eos();
            core.handle(CoreEvent::QuackVoiceThinking);
            core.tick_at(core.thinking_chime_due.unwrap().due);
            let source = core.thinking_chime_source.unwrap();
            assert_eq!(core.feedback_playback, Some((source, "thinking")));
            if interrupted {
                core.d
                    .player
                    .play_on_rail(&core.cues.wake, audio::AudioRail::Voice);
            }
            let (_, events) = core.d.player.render_frames_with_events(14_400, 1);
            assert!(events.iter().any(|event| match event {
                AudioEvent::Finished(id) => !interrupted && *id == source,
                AudioEvent::Stopped(id) => interrupted && *id == source,
                _ => false,
            }));
            for event in events {
                core.on_audio(event);
            }
            assert!(core.feedback_playback.is_none());
            assert!(core.thinking_chime_source.is_none());
            assert_eq!(core.thinking_chime_due.is_none(), interrupted);
        }
    }

    #[cfg(feature = "qa")]
    #[test]
    fn thinking_chime_skips_fast_replies_and_resumed_speech() {
        for event in [
            CoreEvent::QuackVoiceSpeaking,
            CoreEvent::QuackVoiceSpeechResumed,
            CoreEvent::QuackVoicePauseMic,
        ] {
            let (_dir, mut core, _voice) = spawn_pcm_tap_core_with_chime(false);
            core.quack_voice.as_ref().unwrap().mark_local_vad_eos();
            core.handle(CoreEvent::QuackVoiceThinking);
            core.handle(event);
            core.tick_at(Instant::now() + Duration::from_secs(2));
            assert!(
                core.d
                    .player
                    .render_frames(14_400, 1)
                    .iter()
                    .all(|&s| s == 0)
            );
            assert!(core.summary.cues.is_empty());
        }
    }

    #[cfg(feature = "qa")]
    #[test]
    fn thinking_chime_stays_silent_if_speech_begins_before_the_deadline() {
        let (_dir, mut core, _voice) = spawn_pcm_tap_core_with_chime(false);
        core.quack_voice.as_ref().unwrap().mark_local_vad_eos();
        core.handle(CoreEvent::QuackVoiceThinking);
        let due = Instant::now() + Duration::from_millis(200);
        core.thinking_chime_due = Some(ThinkingChime::new(due, false));
        let stop =
            audio::Clip::decode_for_speech(include_bytes!("../fixtures/e2e-stop-en.wav")).unwrap();
        let start = stop.iter().position(|s| s.unsigned_abs() > 500).unwrap();
        for (index, samples) in stop[start..].chunks_exact(320).take(10).enumerate() {
            core.on_mic(
                CaptureFrame {
                    index: index as u64,
                    samples: samples.to_vec().into(),
                    level: audio::Level::of(samples),
                },
                false,
            );
        }
        core.tick_at(due);
        assert!(core.summary.cues.is_empty());
    }

    #[cfg(feature = "qa")]
    #[test]
    fn thinking_chime_keeps_the_entire_stop_command_on_the_uplink() {
        let (_dir, mut core, voice) = spawn_pcm_tap_core_with_chime(false);
        core.quack_voice.as_ref().unwrap().mark_local_vad_eos();
        core.handle(CoreEvent::QuackVoiceThinking);
        core.tick_at(Instant::now() + Duration::from_millis(1_501));
        let stop =
            audio::Clip::decode_for_speech(include_bytes!("../fixtures/e2e-stop-en.wav")).unwrap();
        let start = stop.iter().position(|s| s.unsigned_abs() > 500).unwrap() - 320;
        let speech = &stop[start..start + 20 * 320];
        for (index, samples) in speech.chunks_exact(320).enumerate() {
            let rendered = core.d.player.render_frames(960, 1);
            if index == 0 {
                assert!(
                    rendered.iter().any(|&s| s != 0),
                    "cue must already be audible"
                );
            }
            core.on_mic(
                CaptureFrame {
                    index: index as u64,
                    samples: samples.to_vec().into(),
                    level: audio::Level::of(samples),
                },
                false,
            );
        }
        let expected: Vec<_> = speech.iter().flat_map(|s| s.to_le_bytes()).collect();
        let deadline = Instant::now() + Duration::from_secs(2);
        while voice.pcm_bytes().len() < expected.len() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            voice.pcm_bytes() == expected,
            "lost speech while the cue was playing"
        );
        core.tick_at(Instant::now() + Duration::from_secs(6));
        assert_eq!(core.summary.cues, ["thinking"], "speech cancels the repeat");
    }

    #[cfg(feature = "qa")]
    #[test]
    fn voice_feedback_suppresses_quiet_modes_media_and_unconfirmed_wakes() {
        use quack_agent::state::{FocusMode, SettingsPatch};
        let (_dir, mut core, _voice) = spawn_pcm_tap_core_with_chime(false);
        core.quack
            .runtime()
            .ctx
            .settings
            .patch(SettingsPatch {
                conversation_end_chime: Some(true),
                ..Default::default()
            })
            .unwrap();
        core.handle(CoreEvent::QuackVoiceThinking);
        core.tick_at(Instant::now() + Duration::from_secs(2));
        assert!(core.summary.cues.is_empty(), "no actual speech after wake");
        for cue in [VoiceCue::Thinking, VoiceCue::ConversationEnd] {
            for quiet in [FocusMode::Sleep, FocusMode::DoNotDisturb] {
                core.handle(CoreEvent::QuackFocus(quiet));
                assert!(core.play_voice_feedback(cue).is_none());
            }
            core.handle(CoreEvent::QuackFocus(FocusMode::Off));
            core.d.player.set_speaker_muted(true);
            assert!(core.play_voice_feedback(cue).is_none());
            core.d.player.set_speaker_muted(false);
            core.handle(CoreEvent::QuackMediaPlaying(true));
            assert!(core.play_voice_feedback(cue).is_none());
            core.handle(CoreEvent::QuackMediaPlaying(false));
        }
        core.quack
            .runtime()
            .ctx
            .settings
            .patch(SettingsPatch {
                thinking_chime: Some(false),
                ..Default::default()
            })
            .unwrap();
        assert!(core.play_voice_feedback(VoiceCue::Thinking).is_none());
        core.handle(CoreEvent::QuackVoiceResumeListening);
        core.tick_at(Instant::now() + Duration::from_secs(8));
        assert_eq!(core.phase, Phase::Home);
        assert!(core.summary.cues.is_empty());
    }

    #[cfg(feature = "qa")]
    fn complete_chimed_reply(core: &mut Core, voice: &PcmTapVoice) {
        use quack_agent::voice::VoiceEvent;
        let ctx = Arc::clone(&core.quack.runtime().ctx);
        core.quack_voice.as_ref().unwrap().mark_local_vad_eos();
        core.handle(CoreEvent::QuackVoiceThinking);
        core.tick_at(Instant::now() + Duration::from_millis(1_501));
        for event in core.d.player.render_frames_with_events(14_400, 1).1 {
            core.on_audio(event);
        }
        voice
            .tx
            .send(VoiceEvent::InputTranscriptComplete(Some(
                "Two plus two?".into(),
            )))
            .unwrap();
        voice
            .tx
            .send(VoiceEvent::OutputTranscript("Four.".into()))
            .unwrap();
        voice.tx.send(VoiceEvent::TurnComplete).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while ctx.traces.recent(1).is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!ctx.traces.recent(1).is_empty());
    }

    #[cfg(feature = "qa")]
    #[test]
    fn conversation_end_chime_recovers_after_a_local_only_followup_goes_quiet() {
        let quiet = LOCAL_VAD_COMMIT_UNVOICED_FRAMES as u64;
        for (quiet_frames, transcript, expected) in [
            (0, false, false),
            (quiet - 1, false, false),
            (quiet, true, false),
            (quiet, false, true),
        ] {
            let (_dir, mut core, voice) = spawn_pcm_tap_core_with_chime(false);
            core.quack
                .runtime()
                .ctx
                .settings
                .patch(quack_agent::state::SettingsPatch {
                    conversation_end_chime: Some(true),
                    ..Default::default()
                })
                .unwrap();
            complete_chimed_reply(&mut core, &voice);
            core.resume_quack_listening(true);
            core.duplex.set_uplink_unmute_for_test(None);
            // A post-media burst reaches the local threshold and extends listening.
            // The session must still be open until the extended deadline expires.
            let original = core.duplex.listen_deadline().unwrap();
            core.duplex.on_vad_frame(
                original - Duration::from_millis(250),
                audio::VadFrameUpdate {
                    sustained_speech_ms: crate::duplex::FOLLOWUP_SPEECH_CONFIRM_MS,
                    voice_active: true,
                    ..Default::default()
                },
                true,
            );
            assert!(core.duplex.is_followup_speech_confirmed());
            core.flush_followup_preroll(true);
            for index in 0..quiet_frames {
                core.on_mic(
                    CaptureFrame {
                        index,
                        samples: vec![0; 320].into(),
                        level: audio::Level::of(&[0; 320]),
                    },
                    false,
                );
            }
            if transcript {
                voice
                    .tx
                    .send(quack_agent::voice::VoiceEvent::InputTranscriptComplete(
                        Some("Another question".into()),
                    ))
                    .unwrap();
                let deadline = Instant::now() + Duration::from_secs(2);
                while !core
                    .quack_voice
                    .as_ref()
                    .unwrap()
                    .has_wedged_resume_evidence()
                    && Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            assert_eq!(
                core.quack_voice
                    .as_ref()
                    .unwrap()
                    .has_wedged_resume_evidence(),
                transcript
            );
            let end = core.duplex.listen_deadline().unwrap();
            assert!(end > original);
            core.tick_at(original);
            assert_eq!(core.phase, Phase::Listening);
            assert_eq!(core.summary.cues, ["thinking"]);
            core.tick_at(end + Duration::from_millis(1));
            assert_eq!(core.phase, Phase::Home);
            assert_eq!(core.summary.cues.contains(&"conversation_end"), expected);
        }
    }

    #[cfg(feature = "qa")]
    #[test]
    fn conversation_end_chime_follows_the_last_listening_window_and_is_traced_separately() {
        for enabled in [true, false] {
            let (_dir, mut core, voice) = spawn_pcm_tap_core_with_chime(false);
            if enabled {
                core.quack
                    .runtime()
                    .ctx
                    .settings
                    .patch(quack_agent::state::SettingsPatch {
                        conversation_end_chime: Some(true),
                        ..Default::default()
                    })
                    .unwrap();
            }
            let ctx = Arc::clone(&core.quack.runtime().ctx);
            complete_chimed_reply(&mut core, &voice);
            let first = ctx.traces.recent(1).pop().unwrap();
            assert_eq!(first.voice_cues, [VoiceCue::Thinking]);
            assert!(
                first.first_audio_ms.is_none(),
                "feedback is not spoken audio"
            );
            core.handle(CoreEvent::QuackVoiceResumeListening);
            let end = core.duplex.listen_deadline().unwrap();
            core.tick_at(end - Duration::from_millis(1));
            assert_eq!(core.phase, Phase::Listening);
            assert_eq!(core.summary.cues, ["thinking"]);
            core.tick_at(end + Duration::from_millis(1));
            assert_eq!(core.phase, Phase::Home);
            let (audio, events) = core.d.player.render_frames_with_events(14_400, 1);
            assert_eq!(audio.iter().any(|&s| s != 0), enabled);
            if enabled {
                let (source, name) = core.feedback_playback.unwrap();
                assert_eq!(name, "conversation_end");
                assert!(
                    events
                        .iter()
                        .any(|e| matches!(e, AudioEvent::Finished(id) if *id == source))
                );
                for event in events {
                    core.on_audio(event);
                }
                assert!(core.feedback_playback.is_none());
            }
            let deadline = Instant::now() + Duration::from_secs(3);
            while ctx.traces.recent(2).len() < 2 && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            let diag = ctx.traces.snapshot(2);
            assert_eq!(diag.recent_turns.len(), 2);
            assert_eq!(
                diag.recent_turns[0].voice_cues,
                enabled
                    .then_some(VoiceCue::ConversationEnd)
                    .into_iter()
                    .collect::<Vec<_>>()
            );
        }
    }

    #[cfg(feature = "qa")]
    #[test]
    fn thinking_streams_speech_over_background_media_while_holding_voice_or_earcon_render() {
        for aec_enabled in [false, true] {
            let (_dir, mut core, voice) = spawn_pcm_tap_core_with_chime(false);
            core.cfg.aec_enabled = aec_enabled;
            core.handle(CoreEvent::QuackVoiceThinking);
            assert_eq!(core.phase, Phase::Thinking);

            // Loud ducked background media on `AudioRail::Media` must NEVER divert Thinking uplink.
            let media_clip = Arc::new(audio::Clip { samples: vec![8000; 4800] });
            core.d.player.play_on_rail(&media_clip, audio::AudioRail::Media);
            core.d.player.render_frames(480, 1);
            assert!(core.d.player.output_level().rms_dbfs > -55.0);
            assert!(core.d.player.non_media_output_rms_dbfs() <= -119.0);
            let frame = CaptureFrame {
                index: 0,
                samples: vec![1200i16; 320].into(),
                level: audio::Level::of(&[1200]),
            };
            core.on_mic(frame, false);
            assert!(
                core.speaking_barge_in_preroll.is_empty(),
                "background Media must not engage Thinking render hold (aec_enabled={aec_enabled})"
            );
            let deadline = Instant::now() + Duration::from_secs(2);
            while voice.pcm_bytes().is_empty() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(voice.pcm_bytes(), 1200i16.to_le_bytes().repeat(320));
        }
    }

    #[cfg(feature = "qa")]
    #[test]
    fn media_handoff_releases_ambient_and_restores_gain() {
        use quack_agent::ambient::SleepTarget;
        use quack_agent::music::{ClockConfidence, MusicProviderKind};
        let (_dir, mut core, _) = spawn_plain_test_core();
        let rt = Arc::clone(core.quack.runtime());
        let play_on = |provider, kind, label, title| {
            rt.ctx.music.ingest_receiver_state(
                provider, kind, label, title, "Artist",
                None, None, true, 0, None, 0, ClockConfidence::Exact, None,
            )
        };
        let start = Instant::now();

        // 1. Natural track advancement on the same active player preserves the sleep fade
        //    through expiry (`SilentStop`) instead of restoring full gain on Track 2.
        play_on("spotify", MusicProviderKind::Spotify, "Spotify", "Track 1");
        let unix_ms = (now_unix() * 1000.0) as u64;
        rt.ctx
            .ambient
            .set_sleep_timer(quack_agent::ambient::SleepTarget::Music, Some(1), unix_ms - 35_000);
        core.tick_ambient_and_music_sleep(start);
        assert!(core.music_sleep_fade_start.is_some());
        core.tick_ambient_and_music_sleep(start + Duration::from_secs(15));
        assert!(core.d.player.rail_gain(audio::AudioRail::Media) < 0.1);
        // Same provider naturally advances to Track 2 while playing.
        play_on("spotify", MusicProviderKind::Spotify, "Spotify", "Track 2");
        core.tick_ambient_and_music_sleep(start + Duration::from_secs(20));
        assert!(
            core.music_sleep_fade_start.is_some(),
            "natural playlist advancement must not cancel active music sleep fade"
        );
        assert!(core.d.player.rail_gain(audio::AudioRail::Media) < 0.05);
        assert!(rt.ctx.ambient.state().sleep_end_ms.is_some());
        // Clean up before handoff cases.
        rt.ctx.music.stop_local();
        rt.ctx.ambient.stop();
        core.tick_ambient_and_music_sleep(start + Duration::from_secs(21));

        // 2. Switching playback provider or stopping/restarting cancels the sleep fade and restores gain.
        for handoff in [false, true] {
            play_on("spotify", MusicProviderKind::Spotify, "Spotify", "First");
            let unix_ms = (now_unix() * 1000.0) as u64;
            rt.ctx.ambient.set_sleep_timer(SleepTarget::Music, Some(1), unix_ms - 35_000);
            core.tick_ambient_and_music_sleep(start);
            core.tick_ambient_and_music_sleep(start + Duration::from_secs(29));
            assert!(core.d.player.rail_gain(audio::AudioRail::Media) < 0.01);
            if handoff {
                play_on("youtube", MusicProviderKind::YouTubeMusic, "YouTube Music", "Other Source");
            } else {
                rt.ctx.music.stop_local();
                rt.ctx.ambient.stop();
            }
            core.tick_ambient_and_music_sleep(start + Duration::from_secs(30));
            assert!(core.music_sleep_fade_start.is_none());
            assert_eq!(core.d.player.rail_gain(audio::AudioRail::Media), 1.0);
            assert_eq!(rt.ctx.ambient.state().sleep_end_ms, None);
        }
    }

    #[cfg(feature = "qa")]
    fn spawn_plain_test_core() -> (tempfile::TempDir, Core, std::sync::mpsc::Receiver<UiCommand>) {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.paths.state_dir = dir.path().display().to_string();
        config.audio.backend = "null".into();
        let quack = crate::quack_bridge::QuackApplianceController::from_config(&config).unwrap();
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui, ui_rx) = std::sync::mpsc::channel();
        let core = Core::new(
            CoreConfig {
                aec_enabled: true,
                ..Default::default()
            },
            Deps {
                player: audio::Player::headless(48_000),
                ui,
                mic: Arc::new(MicControl::default()),
                audio: None,
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: None,
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            quack,
            core_tx,
        );
        (dir, core, ui_rx)
    }

    #[cfg(feature = "qa")]
    #[test]
    fn voice_claim_keeps_phone_and_screen_turns_exclusive_before_cues_and_capture() {
        use quack_agent::mobile_priority::VoiceClaimAction::{Acquire, Release};

        let (_dir, mut core, _) = spawn_plain_test_core();
        let tracker = Arc::clone(&core.quack.runtime().ctx.wake_arbitration);
        let turn = "b55d7802-2d01-4ab9-b822-125e61df66b0".parse().unwrap();
        let next = "52609af4-f58d-4d76-9eb9-98428d699576".parse().unwrap();
        let wake = wakeword::WakeDetection {
            id: "hey_quack".into(),
            phrase: "Hey Quack".into(),
            engine: wakeword::WakeEngineKind::MicroWakeWord,
            score: 0.96,
            threshold: 0.5,
            language_hint: Some("en".into()),
            at: Duration::from_secs(1),
            at_samples: 16_000,
        };
        core.cfg.wake_chime = true;
        core.quack.inject_qa_voice(Arc::new(PcmTapVoice::new()));
        assert!(tracker.apply_claim("phone", turn, Acquire));
        core.d.player.set_silent_tap(true, 48_000);
        let scripted = Arc::new(crate::quack_qa::ScriptedVoice::default());
        let declined_transport = Arc::downgrade(&scripted);
        assert_eq!(
            core.start_scripted_qa_voice(scripted, true).unwrap_err(),
            "paired device owns this voice turn"
        );
        assert!(declined_transport.upgrade().is_none(), "declined QA must not replace the next display transport");
        core.handle(CoreEvent::QuackWakeDetected(wake.clone()));
        core.handle(CoreEvent::WakeWord(wakeword::Detection {
            name: "hey_quack".into(),
            probability: 0.96,
            at: Duration::from_secs(1),
            at_samples: 16_000,
        }));
        core.handle(CoreEvent::Ui(UiEvent::Talk));
        assert_eq!(core.phase, Phase::Home);
        assert!(core.quack_voice.is_none());
        assert!(core.summary.cues.is_empty());
        assert_eq!(core.d.mic.mode(), MicMode::Wake);

        assert!(core.active_wake_started_at.is_none());
        assert!(core.last_wake_detection.is_none());

        core.set_phase(Phase::Ringing);
        core.bell = Some(SourceId(42));
        core.handle(CoreEvent::QuackWakeDetected(wake.clone()));
        assert_eq!(core.phase, Phase::Ringing);
        assert_eq!(core.bell, Some(SourceId(42)));

        assert!(tracker.apply_claim("phone", turn, Release));
        core.handle(CoreEvent::QuackWakeDetected(wake.clone()));
        assert_eq!(core.phase, Phase::Listening);
        assert!(core.bell.is_none());
        assert!(core.active_wake_started_at.is_some());
        assert_eq!(core.last_wake_detection.as_ref().map(|d| &d.id), Some(&wake.id));
        assert!(core.quack_voice.is_some());
        assert_eq!(core.summary.cues, vec!["wake"]);
        assert!(!tracker.apply_claim("phone", next, Acquire));
        core.handle(CoreEvent::Ui(UiEvent::Stop));
        assert!(tracker.apply_claim("phone", next, Acquire));
    }

    #[cfg(feature = "qa")]
    #[test]
    fn core_adversarial_bell_stopped_mute_wake_orphaned_stop_enroll_and_airplay() {
        let (_dir, mut core, ui_rx) = spawn_plain_test_core();

        // 1. AudioEvent::Stopped(bell_id) clears core.bell cleanly.
        let bell_id = SourceId(4242);
        core.bell = Some(bell_id);
        core.handle(CoreEvent::Audio(AudioEvent::Stopped(bell_id)));
        assert!(core.bell.is_none(), "Stopped(bell_id) must clear core.bell");

        // 2. Orphaned Listening / Thinking / Speaking / Error exit to Home on UiEvent::Stop.
        for orphan in [
            Phase::Listening,
            Phase::Thinking,
            Phase::Speaking,
            Phase::Error,
        ] {
            core.set_phase(orphan);
            assert!(core.quack_voice.is_none());
            core.handle(CoreEvent::Ui(UiEvent::Stop));
            assert_eq!(
                core.phase,
                Phase::Home,
                "orphaned {orphan:?} must exit to Home on Stop"
            );
        }

        // 3. Hardware mic switch off cancels active phases across Listening/Thinking/Speaking
        //    and set_mic_stream() refuses MicMode::Stream while mic_switch_off is true.
        for conv in [Phase::Listening, Phase::Thinking, Phase::Speaking] {
            core.on_mic_switch(true, false);
            core.set_phase(conv);
            core.d.mic.set(MicMode::Stream);
            core.handle(CoreEvent::MicSwitch {
                on: false,
                initial: false,
            });
            assert_eq!(core.phase, Phase::Home, "MicSwitch(off) must stop {conv:?}");
            assert_eq!(core.d.mic.mode(), MicMode::Off);
            assert!(!core.set_mic_stream());
            assert_eq!(core.d.mic.mode(), MicMode::Off);
        }
        core.on_mic_switch(true, false);

        // 4. Queued WakeWord / QuackWakeDetected while mic_muted or mic_switch_off must be ignored.
        core.handle(CoreEvent::Ui(UiEvent::ControlTile("mic".into())));
        assert!(core.mic_muted);
        assert_eq!(core.d.mic.mode(), MicMode::Off);
        core.handle(CoreEvent::WakeWord(wakeword::Detection {
            name: "hey_quack".into(),
            probability: 0.99,
            at: Duration::from_secs(1),
            at_samples: 16_000,
        }));
        core.handle(CoreEvent::QuackWakeDetected(wakeword::WakeDetection {
            id: "hey_quack".into(),
            phrase: "Hey Quack".into(),
            engine: wakeword::WakeEngineKind::MicroWakeWord,
            score: 0.99,
            threshold: 0.85,
            language_hint: Some("en".into()),
            at: Duration::from_secs(1),
            at_samples: 16_000,
        }));
        assert_eq!(core.phase, Phase::Home);
        assert_eq!(core.d.mic.mode(), MicMode::Off);

        // 5. Core tracks enroll_active across mute/unmute toggles to preserve MicMode::Enroll.
        core.handle(CoreEvent::QuackEnrollActive(true));
        assert_eq!(core.d.mic.mode(), MicMode::Off, "muted enroll stays Off");
        core.handle(CoreEvent::Ui(UiEvent::ControlTile("mic".into())));
        assert!(!core.mic_muted);
        assert_eq!(
            core.d.mic.mode(),
            MicMode::Enroll,
            "unmuting while enroll_active must restore MicMode::Enroll"
        );
        core.handle(CoreEvent::QuackEnrollActive(false));
        assert_eq!(core.d.mic.mode(), MicMode::Wake);

        // 6. Stop on Home while AirPlay now_playing is set clears now_playing + notifies UI.
        let mut np = crate::airplay::NowPlaying::default();
        np.source = "Phone".into();
        np.title = "Song".into();
        np.set_playing(true);
        core.set_airplay_now_playing(Some(np));
        assert!(core.now_playing.is_some());
        let _ = ui_rx.try_iter().count();
        core.handle(CoreEvent::Ui(UiEvent::Stop));
        assert!(core.now_playing.is_none());
        assert!(ui_rx.try_iter().any(|cmd| matches!(cmd, UiCommand::Music(None))));

        // 7. Versioned AirPlayStopIfSeq drops stale stop after replacement AirPlay session arrives.
        let mut ap1 = crate::airplay::NowPlaying::default();
        ap1.source = "Phone 1".into();
        ap1.title = "Song 1".into();
        ap1.set_playing(true);
        core.set_airplay_now_playing(Some(ap1));
        let seq1 = core.airplay_session_seq;
        assert!(seq1 > 0);

        let mut ap2 = crate::airplay::NowPlaying::default();
        ap2.source = "Phone 2".into();
        ap2.title = "Song 2".into();
        ap2.set_playing(true);
        core.set_airplay_now_playing(Some(ap2));
        let seq2 = core.airplay_session_seq;
        assert!(seq2 > seq1);

        core.handle(CoreEvent::Ui(UiEvent::AirPlayStopIfSeq(seq1)));
        assert_eq!(
            core.now_playing.as_ref().map(|n| n.title.as_str()),
            Some("Song 2"),
            "stale AirPlayStopIfSeq must not clear replacement AirPlay session"
        );
        core.handle(CoreEvent::Ui(UiEvent::AirPlayStopIfSeq(seq2)));
        assert!(core.now_playing.is_none());

        // 8. Versioned AirPlayTransportIfSeq drops stale Pause/Next after replacement AirPlay arrives.
        let mut t_ap1 = crate::airplay::NowPlaying::default();
        t_ap1.source = "Phone T1".into();
        t_ap1.title = "Song T1".into();
        t_ap1.set_playing(true);
        core.set_airplay_now_playing(Some(t_ap1));
        let t_seq1 = core.airplay_session_seq;

        let mut t_ap2 = crate::airplay::NowPlaying::default();
        t_ap2.source = "Phone T2".into();
        t_ap2.title = "Song T2".into();
        t_ap2.set_playing(true);
        core.set_airplay_now_playing(Some(t_ap2));
        let t_seq2 = core.airplay_session_seq;
        assert!(t_seq2 > t_seq1);

        core.airplay_transport_log.clear();
        core.handle(CoreEvent::Ui(UiEvent::AirPlayTransportIfSeq {
            expected_seq: t_seq1,
            action: quack_agent::music::MusicTransportAction::Pause,
        }));
        core.handle(CoreEvent::Ui(UiEvent::AirPlayTransportIfSeq {
            expected_seq: t_seq1,
            action: quack_agent::music::MusicTransportAction::Next,
        }));
        assert!(
            core.airplay_transport_log.is_empty(),
            "stale AirPlayTransportIfSeq must not dispatch to replacement session"
        );
        core.handle(CoreEvent::Ui(UiEvent::AirPlayTransportIfSeq {
            expected_seq: t_seq2,
            action: quack_agent::music::MusicTransportAction::Pause,
        }));
        core.handle(CoreEvent::Ui(UiEvent::AirPlayTransportIfSeq {
            expected_seq: t_seq2,
            action: quack_agent::music::MusicTransportAction::Next,
        }));
        assert_eq!(
            core.airplay_transport_log,
            vec![
                (t_seq2, quack_agent::music::MusicTransportAction::Pause),
                (t_seq2, quack_agent::music::MusicTransportAction::Next),
            ]
        );
        core.set_airplay_now_playing(None);

        // 9. Versioned MirrorStopIfSeq drops stale MirrorStop after replacement Mirror session arrives.
        let _ = ui_rx.try_iter().count();
        core.handle(CoreEvent::Music(crate::airplay::MusicEvent::Mirror(
            Some((
                "iPad A".into(),
                std::path::PathBuf::from("/tmp/mirror.sock"),
            )),
            1,
        )));
        let m_seq1 = core.airplay_mirror_seq;
        assert!(m_seq1 > 0);
        core.handle(CoreEvent::Music(crate::airplay::MusicEvent::Mirror(
            Some((
                "iPad B".into(),
                std::path::PathBuf::from("/tmp/mirror.sock"),
            )),
            2,
        )));
        let m_seq2 = core.airplay_mirror_seq;
        assert!(m_seq2 > m_seq1);
        let _ = ui_rx.try_iter().count();

        core.handle(CoreEvent::Ui(UiEvent::MirrorStopIfSeq(m_seq1)));
        assert_eq!(
            core.airplay_mirror_session.as_ref().map(|(s, _)| s.as_str()),
            Some("iPad B"),
            "stale MirrorStopIfSeq must not clear replacement mirror session"
        );
        assert_eq!(core.quack.airplay_mirror_seq(), m_seq2);
        assert!(
            !ui_rx
                .try_iter()
                .any(|c| matches!(c, UiCommand::MirrorVideo(None) | UiCommand::Mirror(None))),
            "stale MirrorStopIfSeq must not emit mirror teardown UiCommands"
        );

        core.handle(CoreEvent::Ui(UiEvent::MirrorStopIfSeq(m_seq2)));
        assert!(core.airplay_mirror_session.is_none());
        assert_eq!(core.quack.airplay_mirror_seq(), 0);
        let mirror_cmds: Vec<_> = ui_rx.try_iter().collect();
        assert!(mirror_cmds.iter().any(|c| matches!(c, UiCommand::MirrorVideo(None))));
        assert!(mirror_cmds.iter().any(|c| matches!(c, UiCommand::Mirror(None))));
    }

    #[cfg(feature = "qa")]
    #[test]
    fn core_adversarial_voice_turns_turn_id_fencing_chime_ack_wake_media_and_ring_due() {
        let (_dir, mut core, _voice1) = spawn_pcm_tap_core();
        assert_eq!(core.phase, Phase::Listening);
        let turn1_id = core.quack_voice.as_ref().unwrap().turn_id();

        // 1. Stale QuackVoiceDone from turn 1 must NEVER detach turn 2 or force Phase::Error.
        core.handle(CoreEvent::QuackVoiceThinking);
        assert_eq!(core.phase, Phase::Thinking);
        let voice2 = Arc::new(PcmTapVoice::new());
        core.quack.inject_qa_voice(voice2.clone());
        let _ = voice2.tx.send(quack_agent::voice::VoiceEvent::SessionReady);
        core.start_conversation(VoiceTrigger::Talk, None, None);
        assert_eq!(core.phase, Phase::Listening);
        let turn2_id = core.quack_voice.as_ref().unwrap().turn_id();
        assert!(turn2_id > turn1_id);

        core.handle(CoreEvent::QuackVoiceDone {
            turn_id: turn1_id,
            ok: false,
        });
        assert_eq!(core.phase, Phase::Listening);
        assert_eq!(core.quack_voice.as_ref().unwrap().turn_id(), turn2_id);

        core.quack.inject_qa_voice(Arc::new(PcmTapVoice::new()));
        assert!(core.quack.has_voice_api_key());
        core.quack_voice.as_ref().unwrap().mark_wedged_resume_for_test();
        // Even with a stale recovery flag, a successful terminal action closes the mic.
        core.handle(CoreEvent::QuackVoiceDone {
            turn_id: turn2_id,
            ok: true,
        });
        assert_eq!(core.phase, Phase::Home);
        assert!(core.quack_voice.is_none());
        assert_eq!(core.d.mic.mode(), MicMode::Wake);

        // 2. Stale QuackVoiceChimeAck after turn ended must NOT clamp MicMode::Off on Home.
        core.handle(CoreEvent::QuackVoiceChimeAck);
        assert_eq!(core.phase, Phase::Home);
        assert_eq!(core.d.mic.mode(), MicMode::Wake);

        // 3. QuackVoiceUserActivity ignored while media plays; wake during Thinking + MediaPlaying
        //    acts as media barge-in (stops media, switches to Listening/Stream).
        let voice3 = Arc::new(PcmTapVoice::new());
        core.quack.inject_qa_voice(voice3.clone());
        let _ = voice3.tx.send(quack_agent::voice::VoiceEvent::SessionReady);
        core.start_conversation(VoiceTrigger::Wake, Some("en".into()), None);
        core.handle(CoreEvent::QuackVoiceThinking);
        assert_eq!(core.phase, Phase::Thinking);

        core.handle(CoreEvent::QuackSoundStarted(SourceId(77)));
        assert_eq!(core.phase, Phase::Speaking);
        assert!(core.duplex.is_media_playing());
        core.handle(CoreEvent::QuackVoiceUserActivity);
        assert!(
            !core.listening_gate.is_speech_seen(),
            "QuackVoiceUserActivity must not arm listening_gate while media plays"
        );
        core.handle(CoreEvent::QuackWakeDetected(wakeword::WakeDetection {
            id: "hey_quack".into(),
            phrase: "Hey Quack".into(),
            engine: wakeword::WakeEngineKind::MicroWakeWord,
            score: 0.96,
            threshold: 0.86,
            language_hint: Some("en".into()),
            at: Duration::from_secs(2),
            at_samples: 32_000,
        }));
        assert_eq!(core.phase, Phase::Listening);
        assert!(!core.duplex.is_media_playing());
        assert_eq!(core.d.mic.mode(), MicMode::Stream);

        // 4. Legacy on_wake during Thinking preserves active AEC3 MicMode::Stream.
        core.handle(CoreEvent::QuackVoiceThinking);
        assert_eq!(core.phase, Phase::Thinking);
        core.d.mic.set(MicMode::Stream);
        core.handle(CoreEvent::WakeWord(wakeword::Detection {
            name: "hey_quack".into(),
            probability: 0.90,
            at: Duration::from_secs(3),
            at_samples: 48_000,
        }));
        assert_eq!(core.d.mic.mode(), MicMode::Stream);

        // 5. ring_due() must NOT preempt confirmed active follow-up speech.
        core.resume_quack_listening(false);
        assert!(core.duplex.is_followup());
        core.handle(CoreEvent::QuackVoiceUserActivity);
        assert!(core.duplex.is_followup_speech_confirmed());
        core.d.timers.start_local(Some("Tea".into()), 0, now_unix());
        core.tick();
        assert_eq!(
            core.phase,
            Phase::Listening,
            "ring_due must wait for active confirmed follow-up speech"
        );

        // 6. Wedged Phase::Listening + QuackVoicePauseMic (failed Sound Pack) recovers on tick().
        let _ = core.quack.runtime().ctx.sounds.stop();
        core.handle(CoreEvent::QuackVoicePauseMic);
        assert_eq!(core.phase, Phase::Listening);
        assert_eq!(core.d.mic.mode(), MicMode::Off);
        core.mic_pause_started_at =
            Some(Instant::now() - (PAUSED_LISTENING_RECOVERY_TIMEOUT + Duration::from_millis(50)));
        core.tick();
        assert_eq!(core.d.mic.mode(), MicMode::Stream);

        // First Stop closes the conversation cleanly; go_idle() immediately rings the
        // deferred `"Tea"` timer from step 5, and a second Stop silences the bell back to Home.
        core.handle(CoreEvent::Ui(UiEvent::Stop));
        assert_eq!(core.phase, Phase::Ringing);
        core.handle(CoreEvent::Ui(UiEvent::Stop));
        assert_eq!(core.phase, Phase::Home);

        // 7. Silent Phase::Thinking stall watchdog recovers to Home after 15 s.
        core.set_phase(Phase::Thinking);
        assert!(core.thinking_started_at.is_some());
        core.thinking_started_at =
            Some(Instant::now() - (THINKING_STALL_TIMEOUT + Duration::from_millis(50)));
        core.tick();
        assert_eq!(
            core.phase,
            Phase::Home,
            "silent Phase::Thinking stall past 15 s must recover cleanly to Home"
        );
        assert!(core.thinking_started_at.is_none());
    }

    #[cfg(feature = "qa")]
    #[test]
    fn ringing_volume_keys_adjust_alarm_volume_and_respect_shadow_mute() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.paths.state_dir = dir.path().display().to_string();
        let mut runtime = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        runtime.youtube_service = Some(Arc::new(quack_agent::youtube::YouTubeService::with_fixture()));
        let quack = crate::quack_bridge::QuackApplianceController::from_config_with_override(
            &config,
            Some(runtime),
        )
        .unwrap();
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui, commands) = std::sync::mpsc::channel();
        let player = audio::Player::headless(48_000);
        let mut volume = Volume::with_output(
            config.volume_config().curve,
            crate::volume::Output::Memory(40),
            Some(40),
        );
        volume.set_initial_alarm_percent(60);
        volume.set_shadow_mute(true);
        let mut core = Core::new(
            CoreConfig::default(),
            Deps {
                player: player.clone(),
                ui,
                mic: Arc::new(MicControl::default()),
                audio: None,
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: Some(volume),
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            quack,
            core_tx,
        );

        core.d.timers.start_local(Some("Tea".into()), 0, now_unix());
        core.tick();
        assert_eq!(core.phase, Phase::Ringing);
        let _ = commands.try_iter().count();

        core.handle(CoreEvent::Volume(VolumeRequest::Step { dir: 1, repeat: false }));
        let v = core.d.volume.as_ref().unwrap();
        assert_eq!(v.percent(), 40, "ringing Volume+ must leave media volume unchanged");
        assert!(v.alarm_percent() > 60, "ringing Volume+ must raise alarm_percent");
        assert!(v.is_shadow_muted(), "0 dB QA shadow mute must stay supreme");
        assert!(!player.is_speaker_muted());

        // Step down repeatedly to verify min clamp >= 30%.
        for _ in 0..15 {
            core.handle(CoreEvent::Volume(VolumeRequest::Step { dir: -1, repeat: false }));
        }
        let v = core.d.volume.as_ref().unwrap();
        assert_eq!(v.percent(), 40);
        assert_eq!(v.alarm_percent(), 30);
        assert!(v.is_shadow_muted());
        assert!(commands.try_iter().any(|c| matches!(c, UiCommand::AlarmVolume(30))));
    }

    #[cfg(feature = "qa")]
    #[test]
    fn alarm_tool_backend_crud_updates_core_alarms() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.paths.state_dir = dir.path().display().to_string();
        let mut runtime = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        runtime.youtube_service = Some(Arc::new(quack_agent::youtube::YouTubeService::with_fixture()));
        let quack = crate::quack_bridge::QuackApplianceController::from_config_with_override(
            &config,
            Some(runtime),
        )
        .unwrap();
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui, commands) = std::sync::mpsc::channel();
        let mut core = Core::new(
            CoreConfig::default(),
            Deps {
                player: audio::Player::headless(48_000),
                ui,
                mic: Arc::new(MicControl::default()),
                audio: None,
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: None,
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            Arc::clone(&quack),
            core_tx,
        );

        let backend = quack
            .runtime()
            .ctx
            .alarm_backend()
            .expect("Core::new attaches CoreAlarmBackend");
        let worker = std::thread::spawn(move || {
            let created = backend
                .set_alarm(
                    7,
                    15,
                    0b0001_0101,
                    Some("Workout".into()),
                    15,
                    Some("chime".into()),
                )
                .expect("set_alarm");
            assert_eq!((created.hour, created.minute, created.sunrise_mins), (7, 15, 15));
            let listed = backend.list_alarms();
            assert_eq!(listed.len(), 1);
            let target = |v| quack_agent::AlarmTarget::parse(&v).unwrap();
            let other = backend
                .set_alarm(7, 15, 0, Some("Школа".into()), 0, None)
                .unwrap();
            assert!(
                backend
                    .cancel_alarm(target(serde_json::json!({"id":"07:15"})))
                    .is_err()
            );
            assert!(
                backend
                    .toggle_alarm(target(serde_json::json!({"time":"07:15"})), None)
                    .is_err()
            );
            assert!(backend.list_alarms().iter().all(|alarm| alarm.on));
            let toggled = backend
                .toggle_alarm(target(serde_json::json!({"id":"workout"})), Some(false))
                .expect("toggle");
            assert!(!toggled.on);
            let selected = backend
                .cancel_alarm(target(serde_json::json!({
                    "time":"7:15 AM", "label":"школа"
                })))
                .expect("remove the one named alarm");
            assert_eq!(selected.id, other.id);
            let removed = backend
                .cancel_alarm(target(serde_json::json!({
                    "id":created.id.to_string()
                })))
                .expect("cancel");
            assert_eq!(removed.id, created.id);
        });

        while !worker.is_finished() {
            if let Ok(ev) = core_rx.recv_timeout(Duration::from_millis(20)) {
                core.handle(ev);
            }
        }
        while let Ok(ev) = core_rx.try_recv() {
            core.handle(ev);
        }
        worker.join().unwrap();
        assert!(core.d.alarms.list().is_empty());
        assert!(commands.try_iter().any(|c| matches!(c, UiCommand::Alarms(_))));
    }

    #[test]
    fn youtube_duck_and_voice_in_conversation_follow_phase_transitions() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.paths.state_dir = dir.path().display().to_string();
        let mut runtime = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        runtime.youtube_service = Some(Arc::new(quack_agent::youtube::YouTubeService::with_fixture()));
        let quack = crate::quack_bridge::QuackApplianceController::from_config_with_override(
            &config,
            Some(runtime),
        )
        .unwrap();
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui, _commands) = std::sync::mpsc::channel();
        let mut core = Core::new(
            CoreConfig::default(),
            Deps {
                player: audio::Player::headless(48_000),
                ui,
                mic: Arc::new(MicControl::default()),
                audio: None,
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: None,
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            Arc::clone(&quack),
            core_tx,
        );

        assert!(!quack.is_voice_in_conversation());
        assert!((core.d.player.voice_media_duck_gain() - 1.0).abs() < 1e-6);
        for phase in [Phase::Listening, Phase::Thinking, Phase::Speaking, Phase::Ringing] {
            core.set_phase(phase);
            assert!(
                quack.is_voice_in_conversation(),
                "YouTube ducking / voice_in_conversation must engage immediately in {phase:?}"
            );
            assert!(
                (core.d.player.voice_media_duck_gain() - VOICE_MEDIA_DUCK_GAIN).abs() < 1e-6,
                "AudioRail::Media voice ducking (-22 dB) must engage immediately in {phase:?}"
            );
        }
        core.set_phase(Phase::Home);
        assert!(!quack.is_voice_in_conversation());
        assert!(
            (core.d.player.voice_media_duck_gain() - 1.0).abs() < 1e-6,
            "AudioRail::Media voice ducking must release cleanly on Phase::Home"
        );
        assert_eq!(
            audio::VadConfig::for_speaking_barge_in().barge_in_min_speech_ms,
            240,
            "240 ms speaking barge-in VAD window must guard against <=224 ms TTS echo bursts"
        );
    }

    #[test]
    fn external_media_900ms_wake_grace_predicate_and_mic_guard() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.paths.state_dir = dir.path().display().to_string();
        let quack = crate::quack_bridge::QuackApplianceController::from_config_with_override(
            &config,
            Some(quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"))),
        )
        .unwrap();
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui, _commands) = std::sync::mpsc::channel();
        let mic = Arc::new(MicControl::default());
        let mut core = Core::new(
            CoreConfig {
                aec_enabled: true,
                ..Default::default()
            },
            Deps {
                player: audio::Player::headless(48_000),
                ui,
                mic: Arc::clone(&mic),
                audio: None,
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: None,
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            Arc::clone(&quack),
            core_tx,
        );

        core.handle(CoreEvent::QuackMediaPlaying(true));
        assert!(mic.external_media_playing());

        // Inside 900 ms grace (+600 ms): borderline +0.04 rejected, +0.12 accepted.
        core.external_media_started_at = Some(Instant::now() - Duration::from_millis(600));
        assert!(core.should_reject_wake_in_media_grace(0.89, 0.85));
        assert!(!core.should_reject_wake_in_media_grace(0.97, 0.85));

        // Past 900 ms grace: borderline wake accepted cleanly.
        core.external_media_started_at =
            Some(Instant::now() - EXTERNAL_MEDIA_WAKE_GRACE - Duration::from_millis(50));
        assert!(!core.should_reject_wake_in_media_grace(0.89, 0.85));
    }

    #[cfg(feature = "qa")]
    #[test]
    fn external_media_900ms_wake_grace_rejects_borderline_false_wakes_and_accepts_high_confidence_or_post_grace() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.paths.state_dir = dir.path().display().to_string();
        let quack = crate::quack_bridge::QuackApplianceController::from_config_with_override(
            &config,
            Some(quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"))),
        )
        .unwrap();
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui, _commands) = std::sync::mpsc::channel();
        let mic = Arc::new(MicControl::default());
        let mut core = Core::new(
            CoreConfig {
                aec_enabled: true,
                ..Default::default()
            },
            Deps {
                player: audio::Player::headless(48_000),
                ui,
                mic: Arc::clone(&mic),
                audio: None,
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: None,
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            Arc::clone(&quack),
            core_tx,
        );

        core.handle(CoreEvent::QuackMediaPlaying(true));
        assert!(mic.external_media_playing());

        // Simulate 600 ms after YouTube playback started (inside 900 ms AEC3 convergence grace).
        core.external_media_started_at = Some(Instant::now() - Duration::from_millis(600));
        quack.inject_qa_voice(Arc::new(crate::quack_qa::ScriptedVoice::default()));
        core.handle(CoreEvent::QuackWakeDetected(wakeword::WakeDetection {
            id: "hey_quack".into(),
            phrase: "Hey Quack".into(),
            engine: wakeword::WakeEngineKind::MicroWakeWord,
            score: 0.89,
            threshold: 0.85,
            language_hint: Some("en".into()),
            at: Duration::from_millis(600),
            at_samples: 9_600,
        }));
        assert_eq!(
            core.phase,
            Phase::Home,
            "borderline wake (+0.04) at +600 ms must be rejected inside 900 ms media grace"
        );
        assert_eq!(mic.mode(), MicMode::Wake);

        // High-confidence wake (>= threshold + 0.12) inside 900 ms grace is still accepted.
        core.handle(CoreEvent::QuackWakeDetected(wakeword::WakeDetection {
            id: "hey_quack".into(),
            phrase: "Hey Quack".into(),
            engine: wakeword::WakeEngineKind::MicroWakeWord,
            score: 0.98,
            threshold: 0.85,
            language_hint: Some("en".into()),
            at: Duration::from_millis(620),
            at_samples: 9_920,
        }));
        assert_eq!(
            core.phase,
            Phase::Listening,
            "very high confidence wake (+0.13) must bypass 900 ms grace cleanly"
        );

        // Return to Home and advance past 900 ms grace: normal wake threshold works again.
        core.handle(CoreEvent::Ui(UiEvent::Stop));
        assert_eq!(core.phase, Phase::Home);
        quack.inject_qa_voice(Arc::new(crate::quack_qa::ScriptedVoice::default()));
        core.external_media_started_at =
            Some(Instant::now() - EXTERNAL_MEDIA_WAKE_GRACE - Duration::from_millis(50));
        core.handle(CoreEvent::QuackWakeDetected(wakeword::WakeDetection {
            id: "hey_quack".into(),
            phrase: "Hey Quack".into(),
            engine: wakeword::WakeEngineKind::MicroWakeWord,
            score: 0.89,
            threshold: 0.85,
            language_hint: Some("en".into()),
            at: Duration::from_millis(950),
            at_samples: 15_200,
        }));
        assert_eq!(
            core.phase,
            Phase::Listening,
            "normal wake after > 900 ms media grace must enter Listening cleanly"
        );
    }

    #[cfg(feature = "qa")]
    #[test]
    fn home_wake_preserves_unexpired_resume_token_after_go_idle() {
        let (_dir, mut core, _commands) = spawn_plain_test_core();
        let rt = Arc::clone(core.quack.runtime());
        core.quack.inject_qa_voice(Arc::new(crate::quack_qa::ScriptedVoice::default()));
        core.handle(CoreEvent::QuackWakeDetected(wakeword::WakeDetection {
            id: "hey_quack".into(),
            phrase: "Hey Quack".into(),
            engine: wakeword::WakeEngineKind::MicroWakeWord,
            score: 0.95,
            threshold: 0.85,
            language_hint: Some("en".into()),
            at: Duration::from_millis(100),
            at_samples: 1_600,
        }));
        assert_eq!(core.phase, Phase::Listening);
        rt.ctx.sessions.set_resume_token("res-home-wake-token");
        core.handle(CoreEvent::QuackVoiceSpeaking);
        let turn_id = core.quack_voice.as_ref().expect("voice handle").turn_id();
        core.handle(CoreEvent::QuackVoiceDone { turn_id, ok: true });
        assert_eq!(core.phase, Phase::Home);
        assert_eq!(
            rt.ctx.sessions.resume_token().as_deref(),
            Some("res-home-wake-token"),
            "go_idle must leave valid SessionManager resume token intact for 45s follow-up"
        );

        core.quack.inject_qa_voice(Arc::new(crate::quack_qa::ScriptedVoice::default()));
        core.handle(CoreEvent::QuackWakeDetected(wakeword::WakeDetection {
            id: "hey_quack".into(),
            phrase: "Hey Quack".into(),
            engine: wakeword::WakeEngineKind::MicroWakeWord,
            score: 0.95,
            threshold: 0.85,
            language_hint: Some("en".into()),
            at: Duration::from_millis(500),
            at_samples: 8_000,
        }));
        assert_eq!(core.phase, Phase::Listening);
        assert_eq!(
            rt.ctx.sessions.resume_token().as_deref(),
            Some("res-home-wake-token"),
            "fresh Home wake within SessionManager TTL must preserve resume_token"
        );
    }

    #[cfg(feature = "qa")]
    #[test]
    fn music_sleep_fade_silent_stop_stops_matching_epoch_only() {
        use quack_agent::music::{ClockConfidence, MusicProviderKind};
        let (_dir, mut core, _) = spawn_plain_test_core();
        let rt = Arc::clone(core.quack.runtime());
        let play_on = |provider, kind, label, title| {
            rt.ctx.music.ingest_receiver_state(
                provider, kind, label, title, "Artist",
                None, None, true, 0, None, 0, ClockConfidence::Exact, None,
            );
        };
        play_on("spotify", MusicProviderKind::Spotify, "Spotify", "Track 1");
        let ep1 = rt.ctx.music.playback_session_epoch();
        let start = Instant::now();
        let unix_ms = (now_unix() * 1000.0) as u64;
        rt.ctx
            .ambient
            .set_sleep_timer(quack_agent::ambient::SleepTarget::Music, Some(1), unix_ms - 35_000);
        core.tick_ambient_and_music_sleep(start);
        assert!(core.music_sleep_fade_start.is_some());

        // Stop & restart onto a new playback session epoch: stale `ep1` stop must NOT kill `ep2`.
        rt.ctx.music.stop_local();
        play_on("spotify", MusicProviderKind::Spotify, "Spotify", "Track 2");
        let ep2 = rt.ctx.music.playback_session_epoch();
        assert!(ep2 > ep1);
        assert!(!core.quack.stop_local_music_if_epoch(ep1));
        assert!(rt.ctx.music.now_playing().playing);
        assert_eq!(rt.ctx.music.now_playing().title, "Track 2");

        // Matching epoch `ep2` stops playback cleanly.
        assert!(core.quack.stop_local_music_if_epoch(ep2));
        assert!(!rt.ctx.music.now_playing().playing);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn core_airplay_dacp_pause_play_are_idempotent_and_fenced_by_session_gen() {
        use std::io::{BufRead, Write};
        use quack_agent::music::MusicTransportAction;

        fn spawn_dacp_mock() -> (
            std::net::SocketAddr,
            Arc<Mutex<Vec<String>>>,
            Arc<AtomicBool>,
            std::thread::JoinHandle<()>,
        ) {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let reqs = Arc::new(Mutex::new(Vec::new()));
            let reqs_t = Arc::clone(&reqs);
            let done = Arc::new(AtomicBool::new(false));
            let done_t = Arc::clone(&done);
            let handle = std::thread::spawn(move || {
                while !done_t.load(Ordering::Acquire) {
                    let Ok((mut s, _)) = listener.accept() else {
                        break;
                    };
                    if done_t.load(Ordering::Acquire) {
                        break;
                    }
                    let mut reader = std::io::BufReader::new(s.try_clone().unwrap());
                    let mut req_line = String::new();
                    if reader.read_line(&mut req_line).unwrap_or(0) > 0 && !req_line.trim().is_empty()
                    {
                        reqs_t.lock().unwrap().push(req_line.trim().to_string());
                    }
                    let mut line = String::new();
                    while reader.read_line(&mut line).unwrap_or(0) > 0 {
                        if line.trim().is_empty() {
                            break;
                        }
                        line.clear();
                    }
                    let _ = s.write_all(
                        b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                }
            });
            (addr, reqs, done, handle)
        }

        let (phone1_addr, phone1_reqs, phone1_done, phone1_srv) = spawn_dacp_mock();
        let (phone2_addr, phone2_reqs, phone2_done, phone2_srv) = spawn_dacp_mock();

        let (dir, mut core, _ui_rx) = spawn_plain_test_core();
        let (ev_tx, ev_rx) = std::sync::mpsc::channel();
        let (music, _key) = crate::airplay::Music::new_headless_qa(
            "Quack",
            dir.path(),
            core.d.player.clone(),
            move |ev| {
                let _ = ev_tx.send(ev);
            },
        )
        .unwrap();
        core.d.music = Some(music.clone());

        let p1_map_addr: std::net::SocketAddr = "192.0.2.10:3689".parse().unwrap();
        let p2_map_addr: std::net::SocketAddr = "192.0.2.20:3689".parse().unwrap();
        music.set_dacp_test_addr_map(Arc::new(move |validated_addr| {
            if validated_addr == p1_map_addr {
                phone1_addr
            } else if validated_addr == p2_map_addr {
                phone2_addr
            } else {
                panic!("unexpected test DACP target {validated_addr}");
            }
        }));

        // #4A: Back-to-back Pause and Play send idempotent /pause and /play once each (0 /playpause).
        let gen1 = music.set_test_session_dacp(
            "iPhone",
            "Song 1",
            true,
            "1111",
            "ar1",
            p1_map_addr,
        );
        for ev in ev_rx.try_iter() {
            core.handle(CoreEvent::Music(ev));
        }
        assert_eq!(core.airplay_dacp_gen, gen1);
        let seq1 = core.airplay_session_seq;
        assert!(seq1 > 0);

        for _ in 0..2 {
            core.handle(CoreEvent::Ui(UiEvent::AirPlayTransportIfSeq {
                expected_seq: seq1,
                action: MusicTransportAction::Pause,
            }));
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while phone1_reqs.lock().unwrap().is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(40));
        assert_eq!(
            *phone1_reqs.lock().unwrap(),
            vec!["GET /ctrl-int/1/pause HTTP/1.1".to_string()],
            "duplicate Pause must send exactly one /ctrl-int/1/pause and zero playpause"
        );
        for ev in ev_rx.try_iter() {
            core.handle(CoreEvent::Music(ev));
        }

        for _ in 0..2 {
            core.handle(CoreEvent::Ui(UiEvent::AirPlayTransportIfSeq {
                expected_seq: seq1,
                action: MusicTransportAction::Play,
            }));
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while phone1_reqs.lock().unwrap().len() < 2 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(40));
        assert_eq!(
            *phone1_reqs.lock().unwrap(),
            vec![
                "GET /ctrl-int/1/pause HTTP/1.1".to_string(),
                "GET /ctrl-int/1/play HTTP/1.1".to_string(),
            ],
            "duplicate Play must send exactly one /ctrl-int/1/play and zero playpause"
        );
        for ev in ev_rx.try_iter() {
            core.handle(CoreEvent::Music(ev));
        }

        // #4B: In-flight DACP Pause for gen1 paused after TCP connect and before HTTP GET write
        // is aborted cleanly when Phone 2 takes over (gen2 > gen1), even when Phone 2 uses the
        // exact same display name `"iPhone"` (already playing): zero HTTP requests sent to Phone 2
        // or Phone 1.
        let (hook_entered_tx, hook_entered_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (hook_release_tx, hook_release_rx) = std::sync::mpsc::sync_channel::<()>(1);
        music.set_before_dacp_send_hook(move || {
            let _ = hook_entered_tx.send(());
            let _ = hook_release_rx.recv();
        });
        let done_before_gen1 = music.dacp_worker_done_count();
        core.handle(CoreEvent::Ui(UiEvent::AirPlayTransportIfSeq {
            expected_seq: seq1,
            action: MusicTransportAction::Pause,
        }));
        hook_entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("airplay-remote worker must enter before_dacp_send_hook");

        let gen2 = music.set_test_session_dacp(
            "iPhone",
            "Song 2",
            true,
            "2222",
            "ar2",
            p2_map_addr,
        );
        assert!(gen2 > gen1);
        for ev in ev_rx.try_iter() {
            core.handle(CoreEvent::Music(ev));
        }
        let seq2 = core.airplay_session_seq;
        assert!(
            seq2 > seq1,
            "same-name AirPlay replacement (gen2={gen2} != gen1={gen1}) must advance seq ({seq1} -> {seq2})"
        );
        assert_eq!(core.airplay_dacp_gen, gen2);
        assert!(core.now_playing.as_ref().is_some_and(|n| n.title == "Song 2" && n.playing));

        let _ = hook_release_tx.send(());
        let deadline = Instant::now() + Duration::from_secs(2);
        while music.dacp_worker_done_count() <= done_before_gen1 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            music.dacp_worker_done_count() > done_before_gen1,
            "superseded gen1 DACP worker must complete cleanly"
        );
        for ev in ev_rx.try_iter() {
            core.handle(CoreEvent::Music(ev));
        }
        assert!(
            phone2_reqs.lock().unwrap().is_empty(),
            "stale gen1 DACP worker must send ZERO requests to replacement Phone 2: {:?}",
            *phone2_reqs.lock().unwrap()
        );
        assert_eq!(
            phone1_reqs.lock().unwrap().len(),
            2,
            "stale gen1 DACP worker must abort before writing HTTP GET to Phone 1 after gen2 takeover"
        );
        assert!(!music.muted(), "superseded DACP worker must not mute Phone 2");
        assert!(
            core.now_playing
                .as_ref()
                .is_some_and(|n| n.title == "Song 2" && n.playing),
            "Phone 2 must remain playing after superseded gen1 DACP worker exits"
        );
        assert!(
            !music.drop_session_for_gen(gen1),
            "stale drop_session_for_gen(gen1) must not drop replacement Phone 2"
        );
        // Stale seq1 transport & stop controls must be dropped by Core even for same-name Phone 2.
        core.handle(CoreEvent::Ui(UiEvent::AirPlayTransportIfSeq {
            expected_seq: seq1,
            action: MusicTransportAction::Pause,
        }));
        core.handle(CoreEvent::Ui(UiEvent::AirPlayStopIfSeq(seq1)));
        assert!(music.session());
        assert!(
            core.now_playing
                .as_ref()
                .is_some_and(|n| n.title == "Song 2" && n.playing)
        );
        assert!(phone2_reqs.lock().unwrap().is_empty());

        // Replacement seq2 control still governs Phone 2, and holding `self.0.state` across
        // final check + nonblocking write blocks concurrent sender takeover until write finishes.
        let (in_write_entered_tx, in_write_entered_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (in_write_release_tx, in_write_release_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let state_locked_during_write = Arc::new(AtomicBool::new(false));
        let state_locked_during_write_c = Arc::clone(&state_locked_during_write);
        let music_hook_c = music.clone();
        music.set_in_dacp_write_lock_hook(move || {
            state_locked_during_write_c
                .store(music_hook_c.state_is_locked_for_test(), Ordering::Release);
            let _ = in_write_entered_tx.send(());
            let _ = in_write_release_rx.recv();
        });
        let gen2_worker_done_rx = music.subscribe_dacp_worker_done_for_test();
        core.handle(CoreEvent::Ui(UiEvent::AirPlayTransportIfSeq {
            expected_seq: seq2,
            action: MusicTransportAction::Pause,
        }));
        in_write_entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("DACP worker must reach write critical section under state lock");
        assert!(
            state_locked_during_write.load(Ordering::Acquire),
            "self.0.state must remain locked across final check and nonblocking write"
        );
        let music_t3 = music.clone();
        let (p3_contended_tx, p3_contended_rx) = std::sync::mpsc::sync_channel::<bool>(1);
        let (p3_done_tx, p3_done_rx) = std::sync::mpsc::sync_channel::<u64>(1);
        let t3 = std::thread::spawn(move || {
            let gen3 = music_t3.set_test_session_dacp_notifying(
                "iPhone",
                "Song 3",
                true,
                "3333",
                "ar3",
                p1_map_addr,
                Some(p3_contended_tx),
            );
            let _ = p3_done_tx.send(gen3);
        });
        let contended = p3_contended_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("Phone 3 takeover thread must probe self.0.state lock");
        assert!(
            contended,
            "Phone 3 takeover must directly observe self.0.state contended by DACP write"
        );
        assert!(
            p3_done_rx.try_recv().is_err(),
            "concurrent sender takeover cannot complete while DACP write holds state lock"
        );
        in_write_release_tx.send(()).unwrap();
        let gen3 = p3_done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("Phone 3 takeover must complete once DACP write releases state lock");
        assert!(gen3 > gen2);
        let _ = t3.join();
        let gen2_done_deadline = Instant::now() + Duration::from_secs(2);
        let mut gen2_worker_finished = false;
        while Instant::now() < gen2_done_deadline {
            let remaining = gen2_done_deadline.saturating_duration_since(Instant::now());
            match gen2_worker_done_rx.recv_timeout(remaining) {
                Ok(done_gen) if done_gen == gen2 => {
                    gen2_worker_finished = true;
                    break;
                }
                Ok(_) => continue,
                Err(_) => break,
            }
        }
        assert!(
            gen2_worker_finished,
            "Phone 2 DACP worker (gen2={gen2}) must complete cleanly"
        );
        let reqs_deadline = Instant::now() + Duration::from_secs(2);
        while phone2_reqs.lock().unwrap().is_empty() && Instant::now() < reqs_deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            *phone2_reqs.lock().unwrap(),
            vec!["GET /ctrl-int/1/pause HTTP/1.1".to_string()],
            "replacement seq2 transport must control Phone 2 atomically before Phone 3 takes over"
        );

        phone1_done.store(true, Ordering::Release);
        phone2_done.store(true, Ordering::Release);
        let _ = std::net::TcpStream::connect(phone1_addr);
        let _ = std::net::TcpStream::connect(phone2_addr);
        let _ = phone1_srv.join();
        let _ = phone2_srv.join();
    }

    #[cfg(feature = "qa")]
    #[test]
    fn core_live_mirror_stop_survives_pcm_open_and_rejects_stale_watchdog_stop() {
        let (dir, mut core, ui_rx) = spawn_plain_test_core();
        let (ev_tx, ev_rx) = std::sync::mpsc::channel();
        let (music, transport_key) = crate::airplay::Music::new_headless_qa(
            "Quack",
            dir.path(),
            core.d.player.clone(),
            move |ev| {
                let _ = ev_tx.send(ev);
            },
        )
        .unwrap();
        core.d.music = Some(music.clone());

        // Start Mirror 1 before any audio session or PCM stream exists (`session_gen == 0`).
        music.qa_push_line("@hc mirror start", &transport_key);
        for ev in ev_rx.try_iter() {
            core.handle(CoreEvent::Music(ev));
        }
        let m_seq1 = core.airplay_mirror_seq;
        let m_gen1 = core.airplay_mirror_gen;
        assert!(m_seq1 > 0);
        assert!(m_gen1 > 0);
        assert!(music.is_mirroring());
        assert!(core.airplay_mirror_session.is_some());
        let mirror_cmds: Vec<_> = ui_rx.try_iter().collect();
        assert!(
            mirror_cmds
                .iter()
                .any(|c| matches!(c, UiCommand::MirrorVideo(Some((_, _, s))) if *s == m_seq1)),
            "Core must forward MirrorVideo with m_seq1={m_seq1}"
        );

        // Open audio PCM (`session` false->true) + DACP change on the same connection so
        // `session_gen` advances independently past `mirror_gen`.
        music.qa_push_pcm(&[0u8; 64]);
        music.qa_push_line("@hc dacp 1111 ar1", &transport_key);
        music.qa_push_line("@hc dacp 2222 ar2", &transport_key);
        for ev in ev_rx.try_iter() {
            core.handle(CoreEvent::Music(ev));
        }
        assert!(
            music.session_gen() > m_gen1,
            "audio open + DACP must advance session_gen past mirror_gen ({} > {})",
            music.session_gen(),
            m_gen1
        );
        let _ = ui_rx.try_iter().count();

        // Versioned stop of live Mirror 1 (`m_seq1`) must still succeed after PCM open.
        core.handle(CoreEvent::Ui(UiEvent::MirrorStopIfSeq(m_seq1)));
        assert!(
            !music.is_mirroring(),
            "live Mirror 1 stop must succeed even after audio PCM advanced session_gen"
        );
        assert!(core.airplay_mirror_session.is_none());
        for ev in ev_rx.try_iter() {
            core.handle(CoreEvent::Music(ev));
        }

        // Start replacement Mirror 2, then deliver stale `MirrorStopIfSeq(m_seq1)`: Mirror 2 must
        // stay live on both Core and AirPlay receiver.
        music.qa_push_line("@hc mirror start", &transport_key);
        for ev in ev_rx.try_iter() {
            core.handle(CoreEvent::Music(ev));
        }
        let m_seq2 = core.airplay_mirror_seq;
        let m_gen2 = core.airplay_mirror_gen;
        assert!(m_seq2 > m_seq1);
        assert!(m_gen2 > m_gen1);
        assert!(music.is_mirroring());

        core.handle(CoreEvent::Ui(UiEvent::MirrorStopIfSeq(m_seq1)));
        assert!(
            music.is_mirroring(),
            "stale MirrorStopIfSeq({m_seq1}) must not drop replacement Mirror 2"
        );
        assert!(core.airplay_mirror_session.is_some());
        assert!(
            !music.drop_mirror_for_gen(m_gen1),
            "stale drop_mirror_for_gen({m_gen1}) must not drop Mirror 2 ({m_gen2})"
        );
        assert!(music.is_mirroring());
    }

    #[test]
    fn idle_return_state_machine_handles_home_clock_media_and_wake_sources() {
        let policy = IdlePolicy {
            return_to_home: Duration::from_secs(45),
            home_to_full_screen_clock: Duration::from_secs(90),
            ..IdlePolicy::default()
        };
        let t0 = Instant::now();

        // 1. Every non-home screen with NO active media playing (paused YouTube, YouTube browse,
        //    Sounds, Weather, Settings) returns to `home`, then transitions to `full_screen_clock`.
        for app in ["youtube", "sounds", "weather", "settings", "apps"] {
            let mut sm = IdleReturnStateMachine::new(policy);
            let obs_app = IdleObservation {
                active_app: app.into(),
                voice_active: false,
                overlay_active: false,
                active_media: None,
                photo_screensaver_active: false,
            };
            assert_eq!(sm.evaluate(t0, &obs_app), IdleTransition::None);
            assert_eq!(sm.state(), IdleScreenState::ActiveApp);
            assert_eq!(
                sm.evaluate(t0 + Duration::from_secs(44), &obs_app),
                IdleTransition::None
            );
            assert_eq!(
                sm.evaluate(t0 + Duration::from_secs(45), &obs_app),
                IdleTransition::ReturnToHome,
                "idle app '{app}' with no active media must return to home"
            );
            assert_eq!(sm.state(), IdleScreenState::Home);

            let obs_home = IdleObservation {
                active_app: "clock".into(),
                voice_active: false,
                overlay_active: false,
                active_media: None,
                photo_screensaver_active: false,
            };
            assert_eq!(
                sm.evaluate(t0 + Duration::from_secs(134), &obs_home),
                IdleTransition::None
            );
            assert_eq!(
                sm.evaluate(t0 + Duration::from_secs(135), &obs_home),
                IdleTransition::EnterFullScreenClock,
                "home after secondary inactivity must enter full_screen_clock"
            );
            assert!(sm.is_full_screen_clock());
        }

        // 2. Presence, Touch, and Voice all wake `full_screen_clock -> home`.
        for source in [
            IdleWakeSource::Presence,
            IdleWakeSource::Touch,
            IdleWakeSource::Voice,
        ] {
            let mut sm = IdleReturnStateMachine::new(policy);
            let obs_home = IdleObservation {
                active_app: "clock".into(),
                voice_active: false,
                overlay_active: false,
                active_media: None,
                photo_screensaver_active: false,
            };
            assert_eq!(sm.evaluate(t0, &obs_home), IdleTransition::None);
            assert_eq!(
                sm.evaluate(t0 + Duration::from_secs(90), &obs_home),
                IdleTransition::EnterFullScreenClock
            );
            assert_eq!(
                sm.on_activity(t0 + Duration::from_secs(95), source),
                IdleTransition::WakeFromFullScreenClock,
                "wake source {source:?} must exit full_screen_clock"
            );
            assert_eq!(sm.state(), IdleScreenState::Home);
            assert!(!sm.is_full_screen_clock());
        }

        // 3. When active media IS playing and a voice interaction or transient overlay subsides,
        //    return to the playing media view by default (never entering full_screen_clock).
        for media in [
            ActiveMediaView::YouTube,
            ActiveMediaView::Music,
            ActiveMediaView::AirPlay,
            ActiveMediaView::SoundPack,
        ] {
            let mut sm = IdleReturnStateMachine::new(policy);
            let obs_voice = IdleObservation {
                active_app: "weather".into(),
                voice_active: true,
                overlay_active: false,
                active_media: Some(media),
                photo_screensaver_active: false,
            };
            assert_eq!(sm.evaluate(t0, &obs_voice), IdleTransition::None);

            let obs_subsided = IdleObservation {
                active_app: "weather".into(),
                voice_active: false,
                overlay_active: false,
                active_media: Some(media),
                photo_screensaver_active: false,
            };
            assert_eq!(
                sm.evaluate(t0 + Duration::from_secs(1), &obs_subsided),
                IdleTransition::ReturnToMedia(media),
                "after voice subsides with active {media:?}, must return to playing media view"
            );
            assert_eq!(sm.state(), IdleScreenState::MediaView(media));

            let obs_on_media = IdleObservation {
                active_app: media.app_id().into(),
                voice_active: false,
                overlay_active: false,
                active_media: Some(media),
                photo_screensaver_active: false,
            };
            assert_eq!(
                sm.evaluate(t0 + Duration::from_secs(600), &obs_on_media),
                IdleTransition::None,
                "playing media must never enter full_screen_clock"
            );
            assert!(!sm.is_full_screen_clock());
        }
    }

    #[cfg(feature = "qa")]
    #[test]
    fn canvas_stay_on_survives_a_due_timer_and_returns_from_ringing() {
        use crate::quack_bridge::QuackUiDriver;
        use crate::ui::Screen;
        use crate::ui::renderer::{Kind, prepare_fb};
        use quack_agent::{canvas::FixtureCanvasGenerator, policy::CallerPrincipal};
        use serde_json::json;
        use slint::platform::{PointerEventButton, WindowEvent};
        use slint::{LogicalPosition, LogicalSize};

        let (_dir, mut core, commands) = spawn_plain_test_core();
        let controller = Arc::clone(&core.quack);
        let ctx = &controller.runtime().ctx;
        let screen = prepare_fb(Kind::Headless, std::path::Path::new(""), 0)
            .unwrap()
            .screen;
        Screen::window(&screen).set_size(LogicalSize::new(1280., 800.));
        screen.set_still(true);
        let (tx, events) = std::sync::mpsc::channel();
        let mut driver = QuackUiDriver::new(Arc::clone(&controller), core.d.player.clone(), tx);
        driver.wire_callbacks(&screen);
        ctx.canvas.set_generator(Arc::new(FixtureCanvasGenerator));
        let launch = controller.invoke_sync(
            CallerPrincipal::TouchUi,
            "canvas.show",
            json!({"template_kind":"board", "brief":"Morning pancakes", "wait":true}),
        );
        assert!(launch.ok, "{}", launch.output);
        ctx.canvas.interact("next_step", json!({}), None).unwrap();
        let started = ctx.canvas.interact("start_timer", json!({}), None).unwrap();
        let timer = ctx
            .timers
            .list()
            .pop()
            .expect("step must register an OS timer");
        assert_eq!(started["timer_id"], timer.id);
        let before = ctx.canvas.snapshot();
        assert!(before.stay_on);
        ctx.settings.set_active_app("clock").unwrap();
        driver.sync_now(&screen);
        assert!(screen.canvas_stay_on());
        let now = Instant::now();
        assert_eq!(core.step_idle_state_at(now), IdleTransition::None);
        assert_eq!(
            core.step_idle_state_at(now + Duration::from_secs(180)),
            IdleTransition::None
        );
        assert!(!core.state_snapshot().full_screen_clock);
        assert!(
            !ctx.canvas
                .park_if_idle(before.session_id, now + Duration::from_secs(2701))
        );

        // Move this exact timer's deadline into the past using the deterministic store clock.
        ctx.timers.pause_at(&timer.id, timer.created_at).unwrap();
        let start = timer.created_at - Duration::from_secs(timer.duration_secs + 1);
        ctx.timers.resume_at(&timer.id, start).unwrap();
        core.tick();
        assert_eq!(core.phase, Phase::Ringing);
        let apply_views = || {
            for command in commands.try_iter() {
                if let UiCommand::View(phase) = command {
                    Screen::set_state(&screen, phase.name());
                }
            }
        };
        apply_views();
        assert_eq!(screen.get_screen_overlay(), "timer_ringing");
        screen.invoke_stop_clicked();
        controller.flush_touch_queue();
        let stop = events
            .try_iter()
            .find(|e| matches!(e, CoreEvent::Ui(UiEvent::Stop)))
            .expect("the Stop control must notify Core");
        core.handle(stop);
        apply_views();
        driver.sync_now(&screen);
        assert_eq!(screen.get_screen_overlay(), "canvas");
        let after = ctx.canvas.snapshot();
        assert!(after.active, "a ringing timer must only cover the canvas");
        assert_eq!(
            (after.session_id, after.round_index),
            (before.session_id, before.round_index)
        );
        assert!(ctx.timers.list().is_empty());
        assert!(after.step_timer.is_none() && after.progress.timers.is_empty());
        assert_eq!(core.d.mic.mode(), MicMode::Wake);

        // Silence after dismissal reaches the parking deadline. Tap the actual Home control.
        let idle = Instant::now();
        assert!(
            !ctx.canvas
                .park_if_idle(before.session_id, idle + Duration::from_secs(2699))
        );
        assert!(
            ctx.canvas
                .park_if_idle(before.session_id, idle + Duration::from_secs(2701))
        );
        driver.sync_now(&screen);
        assert!(!screen.is_canvas_active() && !screen.canvas_stay_on());
        assert!(screen.get_quack_board().parked);
        assert!(
            screen.get_home_receipt_surface(),
            "{}",
            screen.get_screen_overlay()
        );
        let (tree, _) = screen.qa_ui_tree();
        let resume = tree["elements"]
            .as_array()
            .unwrap()
            .iter()
            .find(|el| el["label"] == "Resume" && el["role"] == "Button")
            .expect("parked board must offer Resume on Home");
        let [x, y, w, h]: [f32; 4] = serde_json::from_value(resume["bounds"].clone()).unwrap();
        let position = LogicalPosition::new(x + w / 2., y + h / 2.);
        let button = PointerEventButton::Left;
        let window = Screen::window(&screen);
        window.dispatch_event(WindowEvent::PointerMoved { position });
        window.dispatch_event(WindowEvent::PointerPressed { position, button });
        window.dispatch_event(WindowEvent::PointerReleased { position, button });
        controller.flush_touch_queue();
        driver.sync_now(&screen);
        assert!(screen.canvas_stay_on());
        let resumed = ctx.canvas.snapshot();
        assert_eq!(
            (resumed.session_id, resumed.round_index),
            (before.session_id, before.round_index)
        );
        ctx.canvas
            .interact("stay_on", json!({"value":false}), None)
            .unwrap();
        driver.sync_now(&screen);
        assert!(!screen.canvas_stay_on());
        ctx.canvas.close();
        driver.sync_now(&screen);
        assert_eq!(core.step_idle_state_at(idle), IdleTransition::None);
        assert_eq!(
            core.step_idle_state_at(idle + Duration::from_secs(180)),
            IdleTransition::EnterFullScreenClock
        );
    }

    #[cfg(feature = "qa")]
    #[test]
    fn canvas_owns_idle_route_until_it_closes_over_playing_music() {
        use quack_agent::music::{ExternalPlaybackSummary, MusicProviderKind};
        let (_dir, mut core, _ui) = spawn_plain_test_core();
        let controller = Arc::clone(&core.quack);
        let ctx = &controller.runtime().ctx;
        ctx.music.set_external_session(Some(ExternalPlaybackSummary {
            provider_id: "fixture".into(), provider_kind: MusicProviderKind::AppleMusic,
            source_label: "Music".into(), title: "Track".into(), artist: String::new(),
            album: None, playing: true, paused: false, position_ms: 0, duration_ms: None,
        }));
        let _ = ctx.settings.set_active_app("clock");
        ctx.canvas.open_builtin_or_pack(quack_agent::canvas::BUILTIN_DUCK_STORY_ID, "en", None).unwrap();
        let now = Instant::now();
        assert_eq!(core.step_idle_state_at(now), IdleTransition::None);
        assert_eq!(core.step_idle_state_at(now + Duration::from_secs(180)), IdleTransition::None);
        assert_eq!(ctx.settings.get().active_app, "clock");
        ctx.canvas.close();
        assert_eq!(core.step_idle_state_at(now + Duration::from_secs(181)),
            IdleTransition::ReturnToMedia(ActiveMediaView::Music));
        assert_eq!(ctx.settings.get().active_app, ActiveMediaView::Music.app_id());
    }

    #[cfg(feature = "qa")]
    #[test]
    fn core_idle_state_machine_returns_paused_youtube_home_and_fires_hook() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.paths.state_dir = dir.path().display().to_string();
        let mut runtime = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        runtime.youtube_service = Some(Arc::new(quack_agent::youtube::YouTubeService::with_fixture()));
        let quack = crate::quack_bridge::QuackApplianceController::from_config_with_override(
            &config,
            Some(runtime),
        )
        .unwrap();
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui, commands_rx) = std::sync::mpsc::channel();
        let mut core = Core::new(
            CoreConfig::default(),
            Deps {
                player: audio::Player::headless(48_000),
                ui,
                mic: Arc::new(MicControl::default()),
                audio: None,
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: None,
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            Arc::clone(&quack),
            core_tx,
        );
        core.set_idle_policy(IdlePolicy {
            return_to_home: Duration::from_secs(10),
            home_to_full_screen_clock: Duration::from_secs(20),
            ..IdlePolicy::default()
        });
        let seen = Arc::new(Mutex::new(Vec::<(IdleScreenState, IdleTransition)>::new()));
        let seen_cb = Arc::clone(&seen);
        core.set_idle_state_hook(Arc::new(move |snap, tr| {
            seen_cb.lock().unwrap().push((snap.idle_screen, *tr));
        }));

        // Paused YouTube has NO active playing media -> returns to `clock` (home), then `full_screen_clock`.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let _native_lock = rt.block_on(crate::youtube_player::NATIVE_YT_TEST_LOCK.lock());
        let youtube = &quack.runtime().ctx.youtube;
        let playback = rt.block_on(youtube.play(None, Some("lofi"))).unwrap();
        let native = quack.ensure_youtube_player(None);
        assert!(native.activate_for_test(
            playback.video_id.as_deref().unwrap(),
            youtube.launch_revision(),
            youtube.stop_revision(),
        ));
        assert!(crate::youtube_player::is_active());
        #[cfg(feature = "qa")]
        crate::ui::webview::qa_set_youtube_active(true);
        youtube.update_playback_progress(
            None,
            None,
            None,
            Some(quack_agent::youtube::YouTubeStatus::Paused),
            None,
        );
        let _ = quack.runtime().ctx.settings.set_active_app("youtube");
        assert!(core.active_media_view().is_none());

        let t0 = Instant::now();
        assert_eq!(core.step_idle_state_at(t0), IdleTransition::None);
        assert_eq!(
            core.step_idle_state_at(t0 + Duration::from_secs(10)),
            IdleTransition::ReturnToHome
        );
        assert_eq!(quack.runtime().ctx.settings.get().active_app, "clock");
        assert_eq!(
            core.step_idle_state_at(t0 + Duration::from_secs(30)),
            IdleTransition::EnterFullScreenClock
        );
        assert!(core.state_snapshot().full_screen_clock);
        core.handle(CoreEvent::Ui(UiEvent::TouchActivity));
        assert!(!core.state_snapshot().full_screen_clock);
        #[cfg(feature = "qa")]
        crate::ui::webview::qa_set_youtube_active(false);
        native.stop();
        let standby_cmds: Vec<bool> = commands_rx
            .try_iter()
            .filter_map(|cmd| match cmd {
                UiCommand::ClockStandby(active) => Some(active),
                _ => None,
            })
            .collect();
        assert_eq!(standby_cmds, vec![false, true, false]);
        assert_eq!(seen.lock().unwrap().len(), 3);
    }

    #[test]
    fn youtube_audio_only_exempts_active_media_view_while_preserving_external_media_playing() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.paths.state_dir = dir.path().display().to_string();
        let mut runtime = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        runtime.youtube_service = Some(Arc::new(quack_agent::youtube::YouTubeService::with_fixture()));
        let quack = crate::quack_bridge::QuackApplianceController::from_config_with_override(
            &config,
            Some(runtime),
        )
        .unwrap();
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui, _commands_rx) = std::sync::mpsc::channel();
        let mut core = Core::new(
            CoreConfig::default(),
            Deps {
                player: audio::Player::headless(48_000),
                ui,
                mic: Arc::new(MicControl::default()),
                audio: None,
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: None,
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            Arc::clone(&quack),
            core_tx,
        );
        core.set_idle_policy(IdlePolicy {
            return_to_home: Duration::from_secs(10),
            home_to_full_screen_clock: Duration::from_secs(20),
            ..IdlePolicy::default()
        });

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let _native_lock = rt.block_on(crate::youtube_player::NATIVE_YT_TEST_LOCK.lock());
        let youtube = &quack.runtime().ctx.youtube;
        let _ = rt.block_on(youtube.play(None, Some("lofi"))).unwrap();
        #[cfg(feature = "qa")]
        crate::ui::webview::qa_set_youtube_active(true);

        assert_eq!(core.active_media_view(), Some(ActiveMediaView::YouTube));
        assert!(core.external_media_playing());

        // Switching to audio-only exempts active_media_view so IdleReturnStateMachine never
        // yanks the Calm Clock back to "youtube", while external_media_playing stays true for AEC/stop-word.
        let _ = youtube.set_audio_only(true);
        assert!(youtube.playback_state().audio_only);
        assert!(core.active_media_view().is_none());
        assert!(core.external_media_playing());

        let _ = quack.runtime().ctx.settings.set_active_app("clock");
        let t0 = Instant::now();
        assert_eq!(core.step_idle_state_at(t0), IdleTransition::None);
        assert_eq!(
            core.step_idle_state_at(t0 + Duration::from_secs(15)),
            IdleTransition::None
        );
        assert_eq!(quack.runtime().ctx.settings.get().active_app, "clock");

        // Returning to video mode restores ActiveMediaView::YouTube.
        let _ = youtube.set_audio_only(false);
        assert!(!youtube.playback_state().audio_only);
        assert_eq!(core.active_media_view(), Some(ActiveMediaView::YouTube));
        assert!(core.external_media_playing());

        #[cfg(feature = "qa")]
        crate::ui::webview::qa_set_youtube_active(false);
        let _ = youtube.control("stop", None);
    }

    #[test]
    fn airplay_mirror_video_exempts_idle_return_to_music_view() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.paths.state_dir = dir.path().display().to_string();
        let runtime = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let quack = crate::quack_bridge::QuackApplianceController::from_config_with_override(
            &config,
            Some(runtime),
        )
        .unwrap();
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui, _commands_rx) = std::sync::mpsc::channel();
        let mut core = Core::new(
            CoreConfig::default(),
            Deps {
                player: audio::Player::headless(48_000),
                ui,
                mic: Arc::new(MicControl::default()),
                audio: None,
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: None,
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            Arc::clone(&quack),
            core_tx,
        );
        core.set_idle_policy(IdlePolicy {
            return_to_home: Duration::from_secs(10),
            home_to_full_screen_clock: Duration::from_secs(20),
            ..IdlePolicy::default()
        });
        let _ = quack.runtime().ctx.settings.set_active_app("clock");

        // Simulate AirPlay HLS video playback: both `airplay_mirror_session` AND `now_playing.playing`
        // are active simultaneously. Idle evaluation must NEVER yank the screen to `"music"`.
        core.handle(CoreEvent::Music(crate::airplay::MusicEvent::Mirror(
            Some(("Phone".into(), std::path::PathBuf::from("/tmp/v.sock"))),
            1,
        )));
        let mut np = crate::airplay::NowPlaying::default();
        np.set_playing(true);
        core.handle(CoreEvent::Music(crate::airplay::MusicEvent::Now(np)));
        assert!(core.active_media_view().is_none());

        let t0 = Instant::now();
        assert_eq!(core.step_idle_state_at(t0), IdleTransition::None);
        assert_eq!(
            core.step_idle_state_at(t0 + Duration::from_secs(180)),
            IdleTransition::None
        );
        assert_eq!(quack.runtime().ctx.settings.get().active_app, "clock");
    }

    #[test]
    fn cameras_idle_timeout_holds_for_90_minutes_then_closes_and_returns_home() {
        assert_eq!(
            IdlePolicy::default().cameras_return_to_home,
            Duration::from_secs(90 * 60)
        );

        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.paths.state_dir = dir.path().display().to_string();
        let mut runtime = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        runtime.cameras = vec![quack_agent::cameras::CameraDescriptor {
            id: "nursery".into(),
            name: "Nursery".into(),
            aliases: vec![],
            main_url: "rtsp://camera.example/nursery".into(),
            sub_url: None,
            snapshot_url: None,
            rtsp_transport: quack_agent::cameras::RtspTransport::Tcp,
            has_audio: true,
            always_on: true,
            source: quack_agent::cameras::CameraSourceKind::Manual,
            room: Some("Nursery".into()),
            provider_id: None,
            external_id: None,
            source_badge: None,
            fallback_sources: vec![],
        }];
        let quack = crate::quack_bridge::QuackApplianceController::from_config_with_override(
            &config,
            Some(runtime),
        )
        .unwrap();
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui, _commands_rx) = std::sync::mpsc::channel();
        let mut core = Core::new(
            CoreConfig::default(),
            Deps {
                player: audio::Player::headless(48_000),
                ui,
                mic: Arc::new(MicControl::default()),
                audio: None,
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: None,
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            Arc::clone(&quack),
            core_tx,
        );

        // Open Cameras wall (even while background AirPlay music is playing).
        quack
            .runtime()
            .ctx
            .cameras
            .lock()
            .unwrap()
            .open(None, None, None)
            .unwrap();
        let _ = quack.runtime().ctx.settings.set_active_app("cameras");
        let mut np = crate::airplay::NowPlaying::default();
        np.set_playing(true);
        core.handle(CoreEvent::Music(crate::airplay::MusicEvent::Now(np)));
        assert_eq!(core.active_media_view(), Some(ActiveMediaView::AirPlay));

        let t0 = Instant::now();
        // Must stay on Cameras past 45 s, 60 s, 5 min, 60 min, and 89 m 59 s.
        for secs in [0, 45, 60, 300, 3600, 90 * 60 - 1] {
            assert_eq!(
                core.step_idle_state_at(t0 + Duration::from_secs(secs)),
                IdleTransition::None,
                "Cameras must stay open at +{secs}s"
            );
            assert!(
                quack.runtime().ctx.cameras.lock().unwrap().is_open(),
                "CamerasState must remain open at +{secs}s"
            );
            assert_eq!(quack.runtime().ctx.settings.get().active_app, "cameras");
        }

        // At 90 minutes unattended, returns cleanly to Home and closes Cameras streams.
        assert_eq!(
            core.step_idle_state_at(t0 + Duration::from_secs(90 * 60)),
            IdleTransition::ReturnToHome
        );
        assert!(
            !quack.runtime().ctx.cameras.lock().unwrap().is_open(),
            "90-minute timeout must close CamerasState and stop streams"
        );
        assert_eq!(quack.runtime().ctx.settings.get().active_app, "clock");
    }

    #[test]
    fn airplay_volume_zero_and_recovery_unmutes_without_breaking_local_mute_protection() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.paths.state_dir = dir.path().display().to_string();
        let runtime = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let quack = crate::quack_bridge::QuackApplianceController::from_config_with_override(
            &config,
            Some(runtime),
        )
        .unwrap();
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui, _commands_rx) = std::sync::mpsc::channel();
        let player = audio::Player::headless(48_000);
        let volume = Volume::with_output(
            config.volume_config().curve,
            crate::volume::Output::Memory(0),
            Some(60),
        );
        let mut core = Core::new(
            CoreConfig::default(),
            Deps {
                player: player.clone(),
                ui,
                mic: Arc::new(MicControl::default()),
                audio: None,
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: Some(volume),
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            Arc::clone(&quack),
            core_tx,
        );

        // 1. AirPlay sender lowers volume to 0%, an echo QuackVolume arrives, then sender raises
        //    volume back to 50%: Quack must cleanly unmute and track 50%.
        core.handle(CoreEvent::Music(crate::airplay::MusicEvent::Volume(0)));
        assert!(player.is_speaker_muted());
        core.handle(CoreEvent::QuackVolume);
        core.handle(CoreEvent::Music(crate::airplay::MusicEvent::Volume(50)));
        assert!(
            !player.is_speaker_muted(),
            "raising AirPlay sender volume back above 0% must unmute cleanly"
        );
        assert_eq!(core.d.volume.as_ref().unwrap().percent(), 50);

        // 2. Explicit local mute must STILL reject delayed non-zero AirPlay sender echoes.
        core.on_speaker_volume(SpeakerVolumeAction::Mute).unwrap();
        assert!(player.is_speaker_muted());
        core.handle(CoreEvent::Music(crate::airplay::MusicEvent::Volume(63)));
        assert!(
            player.is_speaker_muted(),
            "delayed AirPlay sender volume must never unmute an explicit local mute"
        );
    }

    #[cfg(feature = "qa")]
    #[test]
    fn wedged_resumed_session_auto_recovers_and_live_phase_stays_synced() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.paths.state_dir = dir.path().display().to_string();
        let runtime = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let quack = crate::quack_bridge::QuackApplianceController::from_config_with_override(
            &config,
            Some(runtime),
        )
        .unwrap();
        quack
            .runtime()
            .ctx
            .sessions
            .set_resume_token("stale-wedged-token");

        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui, _commands) = std::sync::mpsc::channel();
        let mut core = Core::new(
            CoreConfig {
                aec_enabled: true,
                ..Default::default()
            },
            Deps {
                player: audio::Player::headless(48_000),
                ui,
                mic: Arc::new(MicControl::default()),
                audio: None,
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: None,
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            Arc::clone(&quack),
            core_tx,
        );

        // Start a resumed voice session, feed confirmed speech + provider InputTranscript with
        // zero model output, and force listen expiry to prove wedged recovery triggers cleanly.
        let wedged_voice = Arc::new(crate::quack_qa::ScriptedVoice::default());
        wedged_voice.push(quack_agent::voice::VoiceEvent::SessionReady);
        wedged_voice.push(quack_agent::voice::VoiceEvent::InputTranscript(
            "what time is it".into(),
        ));
        quack.inject_qa_voice(wedged_voice);
        core.handle(CoreEvent::Ui(UiEvent::Talk));
        assert_eq!(core.phase, Phase::Listening);
        let first_turn_id = core.quack_voice.as_ref().unwrap().turn_id();

        // Wait briefly for the spawned voice task to mark `was_resumed` + `has_wedged_resume_evidence`.
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline
            && !core
                .quack_voice
                .as_ref()
                .is_some_and(|h| h.was_resumed() && h.has_wedged_resume_evidence())
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(core.quack_voice.as_ref().unwrap().was_resumed());
        assert!(core.quack_voice.as_ref().unwrap().has_wedged_resume_evidence());

        // Inject fresh replacement transport for transparent recovery.
        let recovered_voice = Arc::new(crate::quack_qa::ScriptedVoice::default());
        quack.inject_qa_voice(recovered_voice);
        let _ = core.listening_gate.mark_speech_seen(false);
        let sample_frame = CaptureFrame {
            level: audio::Level::of(&[1200i16; 320]),
            samples: vec![1200i16; 320].into(),
            index: 1,
        };
        core.record_wedged_retry_frame(&sample_frame);
        let past = Instant::now() - Duration::from_secs(15);
        core.duplex
            .set_listen_window_for_test(past, Instant::now() - Duration::from_millis(1));
        core.tick();

        // Must have cleared the stale ResumeToken and transparently reconnected WITHOUT dropping to Home!
        assert_eq!(
            core.phase,
            Phase::Listening,
            "wedged resumed session must recover transparently instead of dropping phase -> home"
        );
        assert!(
            quack.runtime().ctx.sessions.resume_token().is_none(),
            "stale ResumeToken must be cleared on wedged recovery"
        );
        let recovered_turn_id = core.quack_voice.as_ref().unwrap().turn_id();
        assert_ne!(recovered_turn_id, first_turn_id);
        assert_eq!(
            core.quack_voice.as_ref().unwrap().dropped_pcm_frames(),
            0,
            "bounded recovery replay must drop zero PCM frames"
        );

        // Live voice phase sync: if phase ever drifts out of conversation while `quack_voice.is_some()`,
        // tick() resyncs it so the voice bar is never invisible while a session is live.
        core.phase = Phase::Home;
        core.tick();
        assert_eq!(core.phase, Phase::Listening);
        assert!(core.state_snapshot().voice_session_live);

        core.handle(CoreEvent::Ui(UiEvent::Stop));
    }

    #[cfg(feature = "qa")]
    #[test]
    fn pcm24k_zero_dropout_recovers_cleanly_in_core_without_phase_error() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.paths.state_dir = dir.path().display().to_string();
        let runtime = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let quack = crate::quack_bridge::QuackApplianceController::from_config_with_override(
            &config,
            Some(runtime),
        )
        .unwrap();
        quack
            .runtime()
            .ctx
            .sessions
            .set_resume_token("stale-pcm24k-dropout-token");

        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui, _commands) = std::sync::mpsc::channel();
        let mut core = Core::new(
            CoreConfig {
                aec_enabled: true,
                ..Default::default()
            },
            Deps {
                player: audio::Player::headless(48_000),
                ui,
                mic: Arc::new(MicControl::default()),
                audio: None,
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: None,
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            Arc::clone(&quack),
            core_tx,
        );

        let dropout_voice = Arc::new(crate::quack_qa::ScriptedVoice::default());
        dropout_voice.push(quack_agent::voice::VoiceEvent::SessionReady);
        dropout_voice.push(quack_agent::voice::VoiceEvent::OutputTranscript(
            "Counting...".into(),
        ));
        dropout_voice.push(quack_agent::voice::VoiceEvent::AudioPcm24k(vec![42u8; 4_800]));
        dropout_voice.push(quack_agent::voice::VoiceEvent::AudioPcm24k(vec![0u8; 72_400]));
        quack.inject_qa_voice(dropout_voice);

        core.handle(CoreEvent::Ui(UiEvent::Talk));
        assert_eq!(core.phase, Phase::Listening);
        let first_turn_id = core.quack_voice.as_ref().unwrap().turn_id();

        // Queue a fresh replacement session for clean recovery before pumping QuackVoiceDone.
        let fresh_voice = Arc::new(crate::quack_qa::ScriptedVoice::default());
        fresh_voice.push(quack_agent::voice::VoiceEvent::SessionReady);
        quack.inject_qa_voice(fresh_voice);

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut saw_done = false;
        while Instant::now() < deadline && !saw_done {
            while let Ok(ev) = core_rx.try_recv() {
                if matches!(ev, CoreEvent::QuackVoiceDone { .. }) {
                    saw_done = true;
                }
                core.handle(ev);
            }
            if !saw_done {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        assert!(saw_done, "dropout voice task must emit QuackVoiceDone");
        assert_eq!(
            core.phase,
            Phase::Listening,
            "Core must recover cleanly to Listening after mid-turn pcm24k_zero_dropout"
        );
        assert!(
            !core.summary.phases.contains(&Phase::Error),
            "pcm24k_zero_dropout recovery must never crash into Phase::Error"
        );
        assert!(
            !core.summary.cues.iter().any(|c| *c == "error"),
            "pcm24k_zero_dropout recovery must not play error cue"
        );
        assert!(quack.runtime().ctx.sessions.resume_token().is_none());
        assert_ne!(core.quack_voice.as_ref().unwrap().turn_id(), first_turn_id);

        let traces = quack.runtime().ctx.traces.snapshot(10).recent_turns;
        assert!(
            traces
                .iter()
                .any(|t| t.error_kind.as_deref() == Some("pcm24k_zero_dropout")),
            "expected pcm24k_zero_dropout telemetry in TurnTrace"
        );

        core.handle(CoreEvent::Ui(UiEvent::Stop));
    }

    #[cfg(feature = "qa")]
    #[test]
    fn wedged_recovery_after_confirmed_wake_never_retracts_as_false_wake() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.paths.state_dir = dir.path().display().to_string();
        let runtime = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let quack = crate::quack_bridge::QuackApplianceController::from_config_with_override(
            &config,
            Some(runtime),
        )
        .unwrap();
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui, _commands) = std::sync::mpsc::channel();
        let mic = Arc::new(MicControl::default());
        let mut core = Core::new(
            CoreConfig {
                aec_enabled: true,
                ..Default::default()
            },
            Deps {
                player: audio::Player::headless(48_000),
                ui,
                mic: Arc::clone(&mic),
                audio: None,
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: None,
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            Arc::clone(&quack),
            core_tx,
        );

        // 1. Real WhisperWake detection ("hey_quack") completes 1 confirmed addressed turn.
        let first_voice = Arc::new(crate::quack_qa::ScriptedVoice::default());
        first_voice.push(quack_agent::voice::VoiceEvent::SessionReady);
        first_voice.push(quack_agent::voice::VoiceEvent::InputTranscriptComplete(Some(
            "What time is it?".into(),
        )));
        first_voice.push(quack_agent::voice::VoiceEvent::OutputTranscript(
            "It is 6:23.".into(),
        ));
        first_voice.push(quack_agent::voice::VoiceEvent::TurnComplete);
        quack.inject_qa_voice(first_voice);
        core.handle(CoreEvent::QuackWakeDetected(wakeword::WakeDetection {
            id: "hey_quack".into(),
            phrase: "Hey Quack".into(),
            score: 1.605,
            threshold: 1.171,
            language_hint: None,
            engine: wakeword::WakeEngineKind::WhisperWake,
            at_samples: 0,
            at: Duration::ZERO,
        }));
        assert_eq!(core.phase, Phase::Listening);
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline
            && !core
                .quack_voice
                .as_ref()
                .is_some_and(|h| h.completed_confirmed_turns() > 0)
        {
            while let Ok(ev) = core_rx.try_recv() {
                core.handle(ev);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            core.quack_voice
                .as_ref()
                .is_some_and(|h| h.completed_confirmed_turns() > 0),
            "first handle must record >= 1 confirmed turn before wedged recovery"
        );

        // 2. A subsequent wedged follow-up triggers `recover_wedged_resumed_session()`.
        let recovery_voice = Arc::new(crate::quack_qa::ScriptedVoice::default());
        recovery_voice.push(quack_agent::voice::VoiceEvent::SessionReady);
        recovery_voice.push(quack_agent::voice::VoiceEvent::ToolCall {
            call_id: "c-na".into(),
            name: "conversation_end".into(),
            arguments: serde_json::json!({ "reason": "not_addressed" }),
        });
        quack.inject_qa_voice(recovery_voice);
        core.recover_wedged_resumed_session();

        // 3. Recovery handle exits via `conversation_end(not_addressed)` (`completed_turns == 0`).
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && core.quack_voice.is_some() {
            while let Ok(ev) = core_rx.try_recv() {
                core.handle(ev);
            }
            std::thread::sleep(Duration::from_millis(5));
        }

        let feedbacks = mic.take_wake_feedback();
        assert!(
            feedbacks.iter().any(|fb| matches!(
                fb,
                wakeword::WakeFeedback::Confirmed { phrase_id } if phrase_id == "hey_quack"
            )),
            "confirmed wake must be flushed as Confirmed on wedged recovery; got {feedbacks:?}"
        );
        assert!(
            !feedbacks
                .iter()
                .any(|fb| matches!(fb, wakeword::WakeFeedback::RejectedFalseWake { .. })),
            "recovered follow-up not_addressed exit must NEVER emit RejectedFalseWake for an already-confirmed wake; got {feedbacks:?}"
        );
    }

    #[cfg(feature = "qa")]
    #[test]
    fn completed_turn_session_ignores_stale_false_wake_and_confirms_on_stop() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.paths.state_dir = dir.path().display().to_string();
        let runtime = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let quack = crate::quack_bridge::QuackApplianceController::from_config_with_override(
            &config,
            Some(runtime),
        )
        .unwrap();
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui, _commands) = std::sync::mpsc::channel();
        let mic = Arc::new(MicControl::default());
        let mut core = Core::new(
            CoreConfig {
                aec_enabled: true,
                ..Default::default()
            },
            Deps {
                player: audio::Player::headless(48_000),
                ui,
                mic: Arc::clone(&mic),
                audio: None,
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: None,
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            Arc::clone(&quack),
            core_tx,
        );

        let run_confirmed_turn = |core: &mut Core, quack: &Arc<crate::quack_bridge::QuackApplianceController>| {
            while core_rx.try_recv().is_ok() {}
            let voice_done = Arc::new(crate::quack_qa::ScriptedVoice::default());
            voice_done.push(quack_agent::voice::VoiceEvent::SessionReady);
            voice_done.push(quack_agent::voice::VoiceEvent::InputTranscriptComplete(Some(
                "What time is it?".into(),
            )));
            voice_done.push(quack_agent::voice::VoiceEvent::OutputTranscript(
                "It is noon.".into(),
            ));
            voice_done.push(quack_agent::voice::VoiceEvent::TurnComplete);
            quack.inject_qa_voice(voice_done);
            core.handle(CoreEvent::QuackWakeDetected(wakeword::WakeDetection {
                id: "hey_quack".into(),
                phrase: "Hey Quack".into(),
                score: 1.50,
                threshold: 0.543,
                language_hint: None,
                engine: wakeword::WakeEngineKind::WhisperWake,
                at_samples: 0,
                at: Duration::ZERO,
            }));
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline
                && !core
                    .quack_voice
                    .as_ref()
                    .is_some_and(|h| h.completed_confirmed_turns() > 0)
            {
                while let Ok(ev) = core_rx.try_recv() {
                    core.handle(ev);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(
                core.quack_voice
                    .as_ref()
                    .is_some_and(|h| h.completed_confirmed_turns() > 0),
                "session must record >= 1 completed confirmed turn"
            );
        };

        // 1. Multi-turn session with >= 1 completed confirmed turn: a stale FalseWake tap must
        //    emit neither Confirmed nor RejectedFalseWake.
        run_confirmed_turn(&mut core, &quack);
        core.handle(CoreEvent::Ui(UiEvent::FalseWake));
        assert!(
            mic.take_wake_feedback().is_empty(),
            "stale FalseWake tap after completed_turns > 0 must emit neither Confirmed nor RejectedFalseWake"
        );

        // 2. Multi-turn session with >= 1 completed confirmed turn: normal Stop emits Confirmed.
        run_confirmed_turn(&mut core, &quack);
        core.handle(CoreEvent::Ui(UiEvent::Stop));
        assert_eq!(
            mic.take_wake_feedback(),
            vec![wakeword::WakeFeedback::Confirmed {
                phrase_id: "hey_quack".into()
            }],
            "completed_turns > 0 must emit Confirmed on normal Stop"
        );

        // 3. Zero completed turns + explicit FalseWake must still emit RejectedFalseWake.
        while core_rx.try_recv().is_ok() {}
        let voice_fp = Arc::new(crate::quack_qa::ScriptedVoice::default());
        voice_fp.push(quack_agent::voice::VoiceEvent::SessionReady);
        quack.inject_qa_voice(voice_fp);
        core.handle(CoreEvent::QuackWakeDetected(wakeword::WakeDetection {
            id: "hey_quack".into(),
            phrase: "Hey Quack".into(),
            score: 0.60,
            threshold: 0.543,
            language_hint: None,
            engine: wakeword::WakeEngineKind::WhisperWake,
            at_samples: 0,
            at: Duration::ZERO,
        }));
        core.handle(CoreEvent::Ui(UiEvent::FalseWake));
        let fb_zero_turns = mic.take_wake_feedback();
        assert_eq!(
            fb_zero_turns,
            vec![wakeword::WakeFeedback::RejectedFalseWake {
                phrase_id: "hey_quack".into()
            }],
            "zero-turn explicit FalseWake must emit RejectedFalseWake"
        );
    }

    #[cfg(feature = "qa")]
    #[test]
    fn false_wake_button_shown_only_for_unconfirmed_whisper_wake_and_emits_rejected_fp() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.paths.state_dir = dir.path().display().to_string();
        let runtime = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let quack = crate::quack_bridge::QuackApplianceController::from_config_with_override(
            &config,
            Some(runtime),
        )
        .unwrap();
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui_tx, ui_rx) = std::sync::mpsc::channel();
        let mic = Arc::new(MicControl::default());
        let mut core = Core::new(
            CoreConfig {
                aec_enabled: true,
                ..Default::default()
            },
            Deps {
                player: audio::Player::headless(48_000),
                ui: ui_tx,
                mic: Arc::clone(&mic),
                audio: None,
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: None,
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            Arc::clone(&quack),
            core_tx,
        );
        let take_fw_cmds = |rx: &std::sync::mpsc::Receiver<UiCommand>| -> Vec<bool> {
            rx.try_iter()
                .filter_map(|cmd| match cmd {
                    UiCommand::FalseWakeShown(v) => Some(v),
                    _ => None,
                })
                .collect()
        };
        let whisper_wake = || {
            CoreEvent::QuackWakeDetected(wakeword::WakeDetection {
                id: "hey_quack".into(),
                phrase: "Hey Quack".into(),
                score: 0.61,
                threshold: 0.543,
                language_hint: None,
                engine: wakeword::WakeEngineKind::WhisperWake,
                at_samples: 0,
                at: Duration::ZERO,
            })
        };

        // 1. WhisperWake shows False wake in Listening and keeps it in Thinking; tapping
        //    UiEvent::FalseWake hides it and emits RejectedFalseWake.
        let v1 = Arc::new(crate::quack_qa::ScriptedVoice::default());
        v1.push(quack_agent::voice::VoiceEvent::SessionReady);
        quack.inject_qa_voice(v1);
        core.handle(whisper_wake());
        assert_eq!(take_fw_cmds(&ui_rx), vec![true], "WhisperWake must show False wake");
        core.handle(CoreEvent::QuackVoiceThinking);
        assert!(take_fw_cmds(&ui_rx).is_empty(), "Thinking before turn completion keeps False wake visible");
        core.handle(CoreEvent::Ui(UiEvent::FalseWake));
        assert_eq!(take_fw_cmds(&ui_rx), vec![false], "FalseWake tap must hide False wake");
        assert_eq!(
            mic.take_wake_feedback(),
            vec![wakeword::WakeFeedback::RejectedFalseWake {
                phrase_id: "hey_quack".into()
            }]
        );

        // 2. Explicit Talk tap NEVER shows False wake.
        while core_rx.try_recv().is_ok() {}
        let v2 = Arc::new(crate::quack_qa::ScriptedVoice::default());
        v2.push(quack_agent::voice::VoiceEvent::SessionReady);
        quack.inject_qa_voice(v2);
        core.handle(CoreEvent::Ui(UiEvent::Talk));
        assert!(take_fw_cmds(&ui_rx).is_empty(), "Talk must never show False wake");
        core.handle(CoreEvent::Ui(UiEvent::Stop));
        assert!(take_fw_cmds(&ui_rx).is_empty());

        // 3. Confirmed turn (Speaking -> follow-up Listening) hides False wake permanently for session.
        while core_rx.try_recv().is_ok() {}
        let v3 = Arc::new(crate::quack_qa::ScriptedVoice::default());
        v3.push(quack_agent::voice::VoiceEvent::SessionReady);
        v3.push(quack_agent::voice::VoiceEvent::InputTranscriptComplete(Some(
            "what time is it".into(),
        )));
        v3.push(quack_agent::voice::VoiceEvent::OutputTranscript(
            "It is noon.".into(),
        ));
        v3.push(quack_agent::voice::VoiceEvent::TurnComplete);
        quack.inject_qa_voice(v3);
        core.handle(whisper_wake());
        assert_eq!(take_fw_cmds(&ui_rx), vec![true]);
        let dl = Instant::now() + Duration::from_secs(2);
        while Instant::now() < dl
            && !core
                .quack_voice
                .as_ref()
                .is_some_and(|h| h.completed_confirmed_turns() > 0)
        {
            while let Ok(ev) = core_rx.try_recv() {
                core.handle(ev);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        core.handle(CoreEvent::QuackVoiceSpeaking);
        assert_eq!(take_fw_cmds(&ui_rx), vec![false], "Speaking hides False wake");
        core.handle(CoreEvent::QuackVoiceResumeListening);
        assert!(core.duplex.is_followup());
        assert!(take_fw_cmds(&ui_rx).is_empty(), "follow-up Listening must keep False wake hidden");
        core.handle(CoreEvent::Ui(UiEvent::Stop));
        let _ = mic.take_wake_feedback();

        // 4. Dead-air retract hides False wake without emitting RejectedFalseWake.
        while core_rx.try_recv().is_ok() {}
        let v4 = Arc::new(crate::quack_qa::ScriptedVoice::default());
        quack.inject_qa_voice(v4);
        core.handle(whisper_wake());
        assert_eq!(take_fw_cmds(&ui_rx), vec![true]);
        core.duplex
            .set_no_speech_deadline_for_test(Some(Instant::now() - Duration::from_millis(1)));
        core.tick();
        assert_eq!(core.phase, Phase::Home);
        assert_eq!(take_fw_cmds(&ui_rx), vec![false], "dead-air retract must hide False wake");
        assert!(mic.take_wake_feedback().is_empty());

        // 5. Once a turn confirms while still in Thinking/Listening, `tick()` must immediately
        //    hide False wake AND a raced/stale UiEvent::FalseWake tap must NEVER emit `Confirmed`.
        while core_rx.try_recv().is_ok() {}
        let v5 = Arc::new(crate::quack_qa::ScriptedVoice::default());
        v5.push(quack_agent::voice::VoiceEvent::SessionReady);
        v5.push(quack_agent::voice::VoiceEvent::InputTranscriptComplete(Some(
            "what time is it".into(),
        )));
        v5.push(quack_agent::voice::VoiceEvent::OutputTranscript(
            "It is noon.".into(),
        ));
        v5.push(quack_agent::voice::VoiceEvent::TurnComplete);
        quack.inject_qa_voice(v5);
        core.handle(whisper_wake());
        assert_eq!(take_fw_cmds(&ui_rx), vec![true]);
        let dl5 = Instant::now() + Duration::from_secs(2);
        while Instant::now() < dl5
            && !core
                .quack_voice
                .as_ref()
                .is_some_and(|h| h.completed_confirmed_turns() > 0)
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(core.quack_voice.as_ref().unwrap().completed_confirmed_turns() > 0);
        // Without any phase change, `tick()` alone must clear the stale False wake button.
        core.tick();
        assert_eq!(
            take_fw_cmds(&ui_rx),
            vec![false],
            "tick() must hide False wake as soon as completed_confirmed_turns > 0"
        );
        // Even if a stale tap arrives after confirmation, it must NEVER teach Confirmed.
        core.handle(CoreEvent::Ui(UiEvent::FalseWake));
        assert!(
            mic.take_wake_feedback().is_empty(),
            "stale FalseWake tap after confirmed turn must emit neither Confirmed nor RejectedFalseWake"
        );
    }

    #[cfg(feature = "qa")]
    #[test]
    fn wake_chime_held_while_aec3_is_cold_and_reset_vad_prefers_post_agc_floor() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.paths.state_dir = dir.path().display().to_string();
        let runtime = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let quack = crate::quack_bridge::QuackApplianceController::from_config_with_override(
            &config,
            Some(runtime),
        )
        .unwrap();
        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui_tx, _ui_rx) = std::sync::mpsc::channel();
        let mic = Arc::new(MicControl::default());

        // Start a silent 0 dB file-backend Audio instance with AEC enabled (cold at startup).
        let audio_inst = audio::Audio::start(
            &audio::AudioConfig {
                backend: audio::Backend::File {
                    capture: None,
                    playback: None,
                    realtime: false,
                },
                aec: true,
                agc: false,
                ..Default::default()
            },
            Box::new(|_| {}),
        )
        .expect("start silent Audio");
        assert!(!audio_inst.is_aec_converged(), "fresh Audio AEC3 starts cold");
        let audio_arc = Arc::new(Mutex::new(Some(audio_inst)));

        let mut core = Core::new(
            CoreConfig {
                aec_enabled: true,
                wake_chime: true,
                ..Default::default()
            },
            Deps {
                player: audio::Player::headless(48_000),
                ui: ui_tx,
                mic: Arc::clone(&mic),
                audio: Some(Arc::clone(&audio_arc)),
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: None,
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            Arc::clone(&quack),
            core_tx,
        );

        // Cold AEC3 must suppress hands-free Wake chime with reason="aec_cold", while Talk chimes.
        assert_eq!(core.wake_chime_decision(VoiceTrigger::Wake), (false, "aec_cold"));
        assert_eq!(core.wake_chime_decision(VoiceTrigger::Talk), (true, "talk"));
        assert!(core.play_voice_feedback(VoiceCue::Thinking).is_none());
        {
            let _busy = audio_arc.lock().unwrap();
            assert!(core.play_voice_feedback(VoiceCue::Thinking).is_none());
        }

        // Post-AGC2 noise floor takes precedence over pre-AGC2 floor in reset_vad_for_listening().
        mic.set_ambient_noise_floor_dbfs(-60.0);
        mic.set_post_agc_ambient_noise_floor_dbfs(-41.0);
        core.reset_vad_for_listening();
        assert!(
            (core.vad.noise_floor_dbfs() - (-41.0)).abs() < 0.5,
            "reset_vad_for_listening must seed post-AGC2 floor (-41 dBFS), got {:.1}",
            core.vad.noise_floor_dbfs()
        );

        if let Some(a) = audio_arc.lock().unwrap().take() {
            a.stop();
        }
    }

    #[cfg(feature = "qa")]
    #[test]
    fn voice_turn_records_finite_aec_erle_db_and_leaves_none_when_inactive() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.paths.state_dir = dir.path().display().to_string();
        let runtime = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let quack = crate::quack_bridge::QuackApplianceController::from_config_with_override(
            &config,
            Some(runtime),
        )
        .unwrap();
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui, _commands) = std::sync::mpsc::channel();
        let mic = Arc::new(MicControl::default());

        // Start a real Null-backend Audio instance with AEC3 enabled (idle -> ERLE must be None).
        let audio_cfg = audio::AudioConfig {
            backend: audio::Backend::Null,
            capture_channels: 1,
            capture_channel: audio::ChannelPick::Left,
            aec: audio::Aec3::is_available(),
            agc: false,
            realtime: false,
            ..audio::AudioConfig::default()
        };
        let audio_inst = audio::Audio::start(&audio_cfg, Box::new(|_| {})).unwrap();
        let player = audio_inst.player();
        assert_eq!(
            audio_inst.latest_aec_erle_db(),
            None,
            "idle Audio with no playback must report latest_aec_erle_db() == None"
        );
        let shared_audio = Arc::new(Mutex::new(Some(audio_inst)));

        let mut core = Core::new(
            CoreConfig {
                aec_enabled: true,
                ..Default::default()
            },
            Deps {
                player,
                ui,
                mic: Arc::clone(&mic),
                audio: Some(Arc::clone(&shared_audio)),
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: None,
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            Arc::clone(&quack),
            core_tx,
        );

        let wake_event = || {
            CoreEvent::QuackWakeDetected(wakeword::WakeDetection {
                id: "hey_quack".into(),
                phrase: "Hey Quack".into(),
                score: 1.50,
                threshold: 0.543,
                language_hint: None,
                engine: wakeword::WakeEngineKind::WhisperWake,
                at_samples: 0,
                at: Duration::ZERO,
            })
        };

        // 1. Turn with idle AEC (no finite ERLE) -> TurnTrace.aec_erle_db must stay None.
        let voice = Arc::new(crate::quack_qa::ScriptedVoice::default());
        voice.push(quack_agent::voice::VoiceEvent::SessionReady);
        voice.push(quack_agent::voice::VoiceEvent::InputTranscriptComplete(Some(
            "Hello".into(),
        )));
        voice.push(quack_agent::voice::VoiceEvent::OutputTranscript("Hi".into()));
        voice.push(quack_agent::voice::VoiceEvent::TurnComplete);
        quack.inject_qa_voice(voice.clone());
        core.handle(wake_event());
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && quack.runtime().ctx.traces.recent(1).is_empty() {
            while let Ok(ev) = core_rx.try_recv() {
                core.handle(ev);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let traces = quack.runtime().ctx.traces.recent(5);
        assert_eq!(traces.len(), 1, "expected 1 persisted TurnTrace for idle turn");
        assert_eq!(
            traces[0].aec_erle_db, None,
            "idle turn without active AEC3 ERLE must record aec_erle_db = None"
        );

        // 2. Next turn on the active handle after recording finite ERLE (and ignoring NaN) ->
        //    persisted TurnTrace.aec_erle_db must carry Some(16.25).
        let handle = core
            .quack_voice
            .as_ref()
            .expect("live voice handle must remain active for follow-up turn");
        // Simulate a stale publication in the gap before the next owner.
        core.d.player.qa_observe_echo(true, Some(3.0));
        voice.push(quack_agent::voice::VoiceEvent::InputTranscriptComplete(Some(
            "Stop music".into(),
        )));
        voice.push(quack_agent::voice::VoiceEvent::OutputTranscript(
            "Stopped".into(),
        ));
        let until = Instant::now() + Duration::from_secs(2);
        while handle.current_barge_in_vad_epoch() == 0 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_ne!(handle.current_barge_in_vad_epoch(), 0);
        core.d.player.qa_observe_echo(true, Some(16.25));
        core.d.player.qa_observe_echo(true, Some(f32::NAN));
        core.d.player.qa_observe_echo(false, None);
        voice.push(quack_agent::voice::VoiceEvent::TurnComplete);
        let deadline2 = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline2 && quack.runtime().ctx.traces.recent(5).len() < 2 {
            while let Ok(ev) = core_rx.try_recv() {
                core.handle(ev);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let traces2 = quack.runtime().ctx.traces.recent(5);
        assert!(
            traces2.len() >= 2,
            "expected second persisted TurnTrace, got {}",
            traces2.len()
        );
        // `TraceStore::recent()` returns newest-first: index 0 is the active ERLE turn, index 1 is idle.
        let latest = &traces2[0];
        assert!(
            latest
                .aec_erle_db
                .is_some_and(|v| (v - 16.25).abs() < 1e-4),
            "expected newest persisted TurnTrace.aec_erle_db = Some(16.25), got {:?}",
            latest.aec_erle_db
        );
        assert_eq!(
            traces2[1].aec_erle_db, None,
            "older idle TurnTrace must remain aec_erle_db = None"
        );

        // Clean shutdown of Null Audio thread.
        if let Ok(mut guard) = shared_audio.lock()
            && let Some(a) = guard.take()
        {
            a.stop();
        }
    }

    #[test]
    fn listening_gate_marks_local_vad_eos_after_100ms_before_350ms_server_vad() {
        let mut gate = ListeningAudioGate::new();
        let speech_frame = CaptureFrame {
            level: audio::Level::of(&[4000i16; 320]),
            samples: vec![4000i16; 320].into(),
            index: 1,
        };
        let quiet_frame = CaptureFrame {
            level: audio::Level::of(&[20i16; 320]),
            samples: vec![20i16; 320].into(),
            index: 2,
        };
        let voiced = audio::VadFrameUpdate {
            voice_active: true,
            sustained_speech_ms: POST_SPEECH_CONFIRM_MS,
            ..Default::default()
        };
        let unvoiced = audio::VadFrameUpdate {
            voice_active: false,
            sustained_speech_ms: 0,
            ..Default::default()
        };

        // A server transcript can open the gate, but unvoiced capture cannot force an endpoint.
        let _ = gate.mark_speech_seen(false);
        for _ in 0..=LOCAL_VAD_COMMIT_UNVOICED_FRAMES {
            let _ = gate.process(&quiet_frame, unvoiced);
            assert!(!gate.reached_local_commit_boundary());
        }
        gate.reset();

        // Barge-in has already met the neural speech threshold before the handoff reset.
        let _ = gate.mark_speech_seen(true);
        for i in 1..=LOCAL_VAD_COMMIT_UNVOICED_FRAMES + 1 {
            let _ = gate.process(&quiet_frame, unvoiced);
            assert_eq!(
                gate.reached_local_commit_boundary(),
                i == LOCAL_VAD_COMMIT_UNVOICED_FRAMES
            );
        }
        gate.reset();

        // Drain warmup + confirm speech.
        for _ in 0..=PRE_SPEECH_WARMUP_FRAMES {
            let _ = gate.process(&speech_frame, voiced);
        }
        assert_eq!(gate.trailing_nonspeech_after_speech(), Some(0));

        // 4 unvoiced frames (80 ms): still below 100 ms local EOS threshold.
        for i in 1..LOCAL_VAD_EOS_UNVOICED_FRAMES {
            let _ = gate.process(&quiet_frame, unvoiced);
            assert_eq!(gate.trailing_nonspeech_after_speech(), Some(i));
            assert!(!gate.is_post_speech_gated());
        }
        // The fifth unvoiced frame marks local EOS before the 560 ms trailing audio window ends.
        let _ = gate.process(&quiet_frame, unvoiced);
        assert_eq!(
            gate.trailing_nonspeech_after_speech(),
            Some(LOCAL_VAD_EOS_UNVOICED_FRAMES)
        );
        assert!(!gate.is_post_speech_gated());

        // A natural 780 ms pause spans comfort-noise gating and still does not commit.
        for i in LOCAL_VAD_EOS_UNVOICED_FRAMES + 1..=39 {
            let _ = gate.process(&quiet_frame, unvoiced);
            assert_eq!(gate.trailing_nonspeech_after_speech(), Some(i));
            assert!(!gate.reached_local_commit_boundary());
        }
        let _ = gate.process(&speech_frame, voiced);
        assert_eq!(gate.trailing_nonspeech_after_speech(), Some(0));

        let mut commit_at = Vec::new();
        for i in 1..=LOCAL_VAD_COMMIT_UNVOICED_FRAMES + 10 {
            let _ = gate.process(&quiet_frame, unvoiced);
            if gate.reached_local_commit_boundary() {
                commit_at.push(i);
            }
        }
        assert_eq!(commit_at, vec![50]);
    }

    #[test]
    fn listening_gate_evidence_aware_post_speech_hold_fast_gates_noise_and_preserves_soft_tails() {
        let mk_frame = |index: u64, amp: i16| -> CaptureFrame {
            let samples = vec![amp; 320];
            CaptureFrame {
                level: audio::Level::of(&samples),
                samples: samples.into(),
                index,
            }
        };
        let voiced = audio::VadFrameUpdate {
            peak_prob: 0.92,
            voice_active: true,
            sustained_speech_ms: POST_SPEECH_CONFIRM_MS,
            ..Default::default()
        };
        let steady_noise = audio::VadFrameUpdate {
            peak_prob: 0.08,
            // Even while NeuralVad's 250 ms hangover keeps `voice_active` true, `chunk_voiced=false`
            // with `peak_prob < 0.20` and steady ambient RMS in a noisy room (> -42 dBFS) must
            // fast-gate after 360 ms (18 raw frames).
            voice_active: true,
            sustained_speech_ms: 0,
            ..Default::default()
        };
        let soft_consonant = audio::VadFrameUpdate {
            peak_prob: 0.30,
            voice_active: false,
            sustained_speech_ms: 0,
            ..Default::default()
        };
        // -34 dBFS kitchen floor (~654 amplitude); -29 dBFS (~1163) exceeds floor + 3 dB.
        let kitchen_floor_dbfs = -34.0;
        let kitchen_noise_amp: i16 = 650;
        let loud_tail_amp: i16 = 1200;

        // (a) Clean noisy-room steady tail passes 18 raw frames (360 ms) and crossfades to
        //     PostSpeechGated on frame 19 (380 ms), keeping a 760 ms correction below 450 ms.
        let mut gate = ListeningAudioGate::new();
        for i in 0..=PRE_SPEECH_WARMUP_FRAMES as u64 {
            let _ = gate.process_with_noise_floor(&mk_frame(i, 4000), voiced, true, kitchen_floor_dbfs);
        }
        for i in 1..=POST_SPEECH_FAST_GATE_NOISE_FRAMES {
            assert!(
                matches!(
                    gate.process_with_noise_floor(
                        &mk_frame(10 + i as u64, kitchen_noise_amp),
                        steady_noise,
                        false,
                        kitchen_floor_dbfs,
                    ),
                    ListeningGateOutput::Raw
                ),
                "frame {i} (<= 360 ms) should still pass raw"
            );
            assert!(!gate.is_post_speech_gated());
        }
        assert!(matches!(
            gate.process_with_noise_floor(
                &mk_frame(
                    11 + POST_SPEECH_FAST_GATE_NOISE_FRAMES as u64,
                    kitchen_noise_amp
                ),
                steady_noise,
                false,
                kitchen_floor_dbfs,
            ),
            ListeningGateOutput::Zeroed(_)
        ));
        assert!(
            gate.is_post_speech_gated(),
            "frame 19 after 360 ms of noisy-room steady noise must crossfade to PostSpeechGated"
        );

        // (a2) Quiet room (-55 dBFS <= -42 dBFS) NEVER fast-gates early; it preserves the full
        //      POST_SPEECH_HOLD_FRAMES (28 frames = 560 ms) raw hold even on low-prob frames.
        let quiet_floor_dbfs = -55.0;
        let quiet_amp: i16 = 50;
        let mut quiet_gate = ListeningAudioGate::new();
        for i in 0..=PRE_SPEECH_WARMUP_FRAMES as u64 {
            let _ = quiet_gate.process_with_noise_floor(&mk_frame(i, 4000), voiced, true, quiet_floor_dbfs);
        }
        for i in 1..=POST_SPEECH_HOLD_FRAMES {
            assert!(
                matches!(
                    quiet_gate.process_with_noise_floor(
                        &mk_frame(10 + i as u64, quiet_amp),
                        steady_noise,
                        false,
                        quiet_floor_dbfs,
                    ),
                    ListeningGateOutput::Raw
                ),
                "quiet room frame {i} (<= 560 ms) must keep full 560 ms raw hold"
            );
            assert!(!quiet_gate.is_post_speech_gated());
        }
        assert!(matches!(
            quiet_gate.process_with_noise_floor(
                &mk_frame(11 + POST_SPEECH_HOLD_FRAMES as u64, quiet_amp),
                steady_noise,
                false,
                quiet_floor_dbfs,
            ),
            ListeningGateOutput::Zeroed(_)
        ));

        // (a3) Pushing 28 WhisperWake pre-roll frames (560 ms) followed by 3 warmup frames +
        //      immediate speech onset flushes all 28 wake frames + 3 warmup frames intact (31 total)
        //      without truncating at PRE_SPEECH_PREROLL_FRAMES (16).
        let mut wake_gate = ListeningAudioGate::new();
        for idx in 0..28u64 {
            wake_gate.push_wake_preroll(&mk_frame(idx, 1200));
        }
        for idx in 28..(28 + PRE_SPEECH_WARMUP_FRAMES as u64) {
            assert!(matches!(
                wake_gate.process_with_noise_floor(&mk_frame(idx, 3500), voiced, true, kitchen_floor_dbfs),
                ListeningGateOutput::Zeroed(_)
            ));
        }
        match wake_gate.process_with_noise_floor(&mk_frame(31, 4000), voiced, true, kitchen_floor_dbfs) {
            ListeningGateOutput::FlushWithPreRoll(flushed) => {
                assert_eq!(flushed.len(), 28 + PRE_SPEECH_WARMUP_FRAMES);
                assert_eq!(flushed.first().unwrap().index, 0);
                assert_eq!(flushed.last().unwrap().index, 30);
                // Smooth 8 ms cosine fade-in prevents a hard digital step from 0i16 silence.
                assert_eq!(flushed[0].samples[0], 0);
                assert_eq!(flushed[0].samples[EDGE_FADE_IN_SAMPLES], 1200);
            }
            other => panic!("expected full 28-frame wake pre-roll + warmup flush, got {other:?}"),
        }

        // (a4) Post-wake pause (>= 140 ms unvoiced silence valley between "Hey Quack" and
        //      command onset) strips stale wake-word frames while preserving up to 160 ms of
        //      quiet lead-in plus any trailing command warmup frames.
        let mut pause_gate = ListeningAudioGate::new();
        let office_floor_dbfs = -60.0;
        let quiet_pause_amp: i16 = 30; // ~ -61 dBFS
        let unvoiced = audio::VadFrameUpdate {
            peak_prob: 0.05,
            voice_active: false,
            sustained_speech_ms: 0,
            ..Default::default()
        };
        // 18 frames of "Hey Quack" (indices 0..18) + 10 frames (200 ms) of post-wake silence (18..28).
        for idx in 0..18u64 {
            pause_gate.push_wake_preroll(&mk_frame(idx, 3500));
        }
        for idx in 18..28u64 {
            pause_gate.push_wake_preroll(&mk_frame(idx, quiet_pause_amp));
        }
        // 3 warmup frames: 1 more quiet frame (28) + 2 command opening frames (29..31).
        assert!(matches!(
            pause_gate.process_with_noise_floor(&mk_frame(28, quiet_pause_amp), unvoiced, false, office_floor_dbfs),
            ListeningGateOutput::Zeroed(_)
        ));
        for idx in 29..31u64 {
            assert!(matches!(
                pause_gate.process_with_noise_floor(&mk_frame(idx, 3600), voiced, true, office_floor_dbfs),
                ListeningGateOutput::Zeroed(_)
            ));
        }
        match pause_gate.process_with_noise_floor(&mk_frame(31, 4000), voiced, true, office_floor_dbfs) {
            ListeningGateOutput::FlushWithPreRoll(flushed) => {
                // Silence valley spans 18..=28 (11 frames >= 7). Keep last 8 quiet frames (21..=28)
                // + 2 command warmup frames (29..=30) = 10 frames; all "Hey Quack" frames (0..18) stripped!
                assert_eq!(flushed.len(), WAKE_PREROLL_LEAD_IN_FRAMES + 2);
                assert_eq!(flushed.first().unwrap().index, 21);
                assert_eq!(flushed.last().unwrap().index, 30);
                assert_eq!(flushed[0].samples[0], 0);
            }
            other => panic!("expected silence-valley trimmed wake pre-roll, got {other:?}"),
        }

        // (a5) Exact 140 ms (7-frame) boundary pause excludes the final wake frame cleanly.
        let mut exact_valley_gate = ListeningAudioGate::new();
        for idx in 0..21u64 {
            exact_valley_gate.push_wake_preroll(&mk_frame(idx, 3500));
        }
        for idx in 21..28u64 {
            exact_valley_gate.push_wake_preroll(&mk_frame(idx, quiet_pause_amp));
        }
        for idx in 28..(28 + PRE_SPEECH_WARMUP_FRAMES as u64) {
            let _ = exact_valley_gate.process_with_noise_floor(
                &mk_frame(idx, 3800),
                voiced,
                true,
                office_floor_dbfs,
            );
        }
        match exact_valley_gate.process_with_noise_floor(&mk_frame(31, 4000), voiced, true, office_floor_dbfs) {
            ListeningGateOutput::FlushWithPreRoll(flushed) => {
                assert_eq!(flushed.len(), WAKE_PREROLL_SILENCE_VALLEY_FRAMES + PRE_SPEECH_WARMUP_FRAMES);
                assert_eq!(flushed.first().unwrap().index, 21, "must never leak final wake frame (20)");
                assert_eq!(flushed.last().unwrap().index, 30);
            }
            other => panic!("expected exact 7-frame valley trim, got {other:?}"),
        }

        // (a6) Short inter-syllable dip (< 140 ms, e.g. 5 frames = 100 ms) inside a continuous
        //      zero-pause command ("Hey Quack what time is it") keeps all pre-roll intact.
        let mut zero_pause_dip_gate = ListeningAudioGate::new();
        for idx in 0..16u64 {
            zero_pause_dip_gate.push_wake_preroll(&mk_frame(idx, 3500));
        }
        for idx in 16..21u64 {
            zero_pause_dip_gate.push_wake_preroll(&mk_frame(idx, quiet_pause_amp));
        }
        for idx in 21..28u64 {
            zero_pause_dip_gate.push_wake_preroll(&mk_frame(idx, 3600));
        }
        for idx in 28..(28 + PRE_SPEECH_WARMUP_FRAMES as u64) {
            let _ = zero_pause_dip_gate.process_with_noise_floor(
                &mk_frame(idx, 3800),
                voiced,
                true,
                office_floor_dbfs,
            );
        }
        match zero_pause_dip_gate.process_with_noise_floor(&mk_frame(31, 4000), voiced, true, office_floor_dbfs) {
            ListeningGateOutput::FlushWithPreRoll(flushed) => {
                assert_eq!(flushed.len(), 28 + PRE_SPEECH_WARMUP_FRAMES);
                assert_eq!(flushed.first().unwrap().index, 0);
                assert_eq!(flushed.last().unwrap().index, 30);
            }
            other => panic!("expected zero-pause command with 100 ms dip to stay intact, got {other:?}"),
        }

        // (a7) Short trailing micro-dip (1 quiet frame) inside command warmup must not mask a
        //      preceding >= 140 ms (9-frame) silence valley behind the wake word.
        let mut trailing_dip_preroll = Vec::new();
        for idx in 0..18u64 {
            trailing_dip_preroll.push(mk_frame(idx, 3500));
        }
        for idx in 18..27u64 {
            trailing_dip_preroll.push(mk_frame(idx, quiet_pause_amp));
        }
        for idx in 27..29u64 {
            trailing_dip_preroll.push(mk_frame(idx, 3800));
        }
        trailing_dip_preroll.push(mk_frame(29, quiet_pause_amp));
        trailing_dip_preroll.push(mk_frame(30, 3900));
        let trimmed = ListeningAudioGate::trim_wake_preroll(trailing_dip_preroll, office_floor_dbfs);
        assert_eq!(
            trimmed.len(),
            WAKE_PREROLL_LEAD_IN_FRAMES + 4,
            "must trim all 18 wake frames behind the 9-frame valley despite trailing 1-frame dip"
        );
        assert_eq!(trimmed.first().unwrap().index, 19);
        assert_eq!(trimmed.last().unwrap().index, 30);

        // (c) Mid-tail resumed speech inside 760 ms correction window flushes
        //     7-frame (140 ms) raw lookback cleanly and does not hit local commit boundary.
        for i in 1..=6u64 {
            assert!(matches!(
                gate.process_with_noise_floor(
                    &mk_frame(30 + i, kitchen_noise_amp + i as i16),
                    steady_noise,
                    false,
                    kitchen_floor_dbfs,
                ),
                ListeningGateOutput::Zeroed(_)
            ));
            assert!(!gate.reached_local_commit_boundary());
        }
        match gate.process_with_noise_floor(&mk_frame(40, 4500), voiced, true, kitchen_floor_dbfs) {
            ListeningGateOutput::FlushWithPreRoll(lookback) => {
                assert_eq!(lookback.len(), POST_SPEECH_LOOKBACK_FRAMES);
                assert_eq!(lookback.last().unwrap().index, 36);
            }
            other => panic!("expected 140 ms lookback flush on mid-tail correction, got {other:?}"),
        }
        assert_eq!(gate.trailing_nonspeech_after_speech(), Some(0));

        // (b) Soft trailing consonant (`prob = 0.30`) or above-floor energy (`> floor + 3 dB`)
        //     holds the full POST_SPEECH_HOLD_FRAMES (28 frames = 560 ms) before gating.
        for (label, amp, upd) in [
            ("soft consonant prob=0.30", kitchen_noise_amp, soft_consonant),
            ("elevated tail rms > floor+3dB", loud_tail_amp, steady_noise),
        ] {
            gate.reset();
            for i in 0..=PRE_SPEECH_WARMUP_FRAMES as u64 {
                let _ = gate.process_with_noise_floor(&mk_frame(i, 4000), voiced, true, kitchen_floor_dbfs);
            }
            for i in 1..=POST_SPEECH_HOLD_FRAMES {
                assert!(
                    matches!(
                        gate.process_with_noise_floor(
                            &mk_frame(100 + i as u64, amp),
                            upd,
                            false,
                            kitchen_floor_dbfs,
                        ),
                        ListeningGateOutput::Raw
                    ),
                    "{label}: hold frame {i} within 560 ms must stay raw"
                );
                assert!(!gate.is_post_speech_gated());
            }
            assert!(matches!(
                gate.process_with_noise_floor(
                    &mk_frame(200, amp),
                    upd,
                    false,
                    kitchen_floor_dbfs,
                ),
                ListeningGateOutput::Zeroed(_)
            ));
            assert!(gate.is_post_speech_gated(), "{label}: frame 29 must enter PostSpeechGated");
        }
    }

    #[test]
    fn speaking_barge_in_vad_telemetry_tracks_grace_subthreshold_trigger_and_never_leaks() {
        check_barge_in_telemetry(true);
        check_barge_in_telemetry(false);
    }

    fn check_barge_in_telemetry(force_fallback: bool) {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.paths.state_dir = dir.path().display().to_string();
        let runtime = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
        let quack = crate::quack_bridge::QuackApplianceController::from_config_with_override(
            &config,
            Some(runtime),
        )
        .unwrap();
        let (core_tx, core_rx) = std::sync::mpsc::channel();
        let (ui, _commands) = std::sync::mpsc::channel();
        let mic = Arc::new(MicControl::default());

        let mut core = Core::new(
            CoreConfig {
                aec_enabled: true,
                ..Default::default()
            },
            Deps {
                player: audio::Player::headless(48_000),
                ui,
                mic: Arc::clone(&mic),
                audio: None,
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: None,
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            Arc::clone(&quack),
            core_tx,
        );

        if force_fallback {
            core.vad = crate::room_vad::RoomVad::without_runtime(audio::VadConfig::for_speaking_barge_in());
        } else if std::env::var_os("QUACK_ORT_LIB").is_some_and(|p| std::path::Path::new(&p).is_file()) {
            assert!(core.vad.is_recurrent(), "mounted runtime must run the embedded detector");
        }
        let recurrent = core.vad.is_recurrent();
        let (floor, minimum_ms, probability) = if recurrent { (-39., 160, 0.90) } else { (-30., 240, 0.62) };

        let voice = Arc::new(crate::quack_qa::ScriptedVoice::default());
        voice.push(quack_agent::voice::VoiceEvent::SessionReady);
        quack.inject_qa_voice(voice.clone());
        core.handle(CoreEvent::Ui(UiEvent::Talk));

        let wav_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/e2e-okay-alfred-what-time.wav");
        let speech_samples: Vec<i16> = hound::WavReader::open(&wav_path)
            .unwrap()
            .samples::<i16>()
            .map(Result::unwrap)
            .collect();
        let scale_chunk_dbfs = |chunk: &[i16], target_dbfs: f32| -> Vec<i16> {
            let rms = (chunk.iter().map(|&s| (s as f64) * (s as f64)).sum::<f64>()
                / chunk.len().max(1) as f64)
                .sqrt() as f32;
            if rms < 1.0 {
                return vec![0i16; chunk.len()];
            }
            let gain = (10.0f32.powf(target_dbfs / 20.0) * 32768.0) / rms;
            chunk
                .iter()
                .map(|&s| ((s as f32) * gain).round().clamp(-32768.0, 32767.0) as i16)
                .collect()
        };

        // (a) During Speaking onset grace window: grace_blocked_ms accumulates, armed_ms == 0,
        //     and wake_preroll frames are excluded.
        assert!(core.duplex.on_speaking(Instant::now(), true));
        core.set_phase(Phase::Speaking);
        for i in 0..5u64 {
            let chunk = &speech_samples[i as usize * 320..(i as usize + 1) * 320];
            core.handle(CoreEvent::MicFrame {
                frame: CaptureFrame {
                    level: audio::Level::of(chunk),
                    samples: chunk.to_vec().into(),
                    index: i,
                },
                wake_preroll: false,
            });
        }
        core.handle(CoreEvent::MicFrame {
            frame: CaptureFrame {
                level: audio::Level::of(&[0i16; 320]),
                samples: vec![0i16; 320].into(),
                index: 99,
            },
            wake_preroll: true,
        });
        assert_eq!(core.phase, Phase::Speaking);
        let grace_snap = core
            .quack_voice
            .as_ref()
            .unwrap()
            .take_barge_in_vad_telemetry()
            .expect("grace-blocked frames must populate barge_in_vad");
        assert_eq!(grace_snap.grace_blocked_ms, 100);
        assert_eq!(grace_snap.armed_ms, 0);
        assert_eq!(grace_snap.peak_rms_dbfs, None);
        assert_eq!(grace_snap.max_streak_ms, 0);
        assert!(!grace_snap.triggered);

        // (b) Once armed: sub-threshold speech (3 dB below the detector floor) records
        //     armed_ms > 0, peak_rms_dbfs, min/max_threshold_dbfs, peak_prob, max_streak_ms == 0,
        //     and triggered == false.
        core.vad.reset();
        assert!(
            core.duplex
                .on_speaking(Instant::now() - Duration::from_millis(1_000), true)
        );
        core.set_phase(Phase::Speaking);
        for (i, chunk) in speech_samples.chunks_exact(320).take(25).enumerate() {
            let quiet = scale_chunk_dbfs(chunk, floor - 3.0);
            core.handle(CoreEvent::MicFrame {
                frame: CaptureFrame {
                    level: audio::Level::of(&quiet),
                    samples: quiet.into(),
                    index: 200 + i as u64,
                },
                wake_preroll: false,
            });
        }
        assert_eq!(core.phase, Phase::Speaking);
        let sub_snap = core
            .quack_voice
            .as_ref()
            .unwrap()
            .take_barge_in_vad_telemetry()
            .expect("armed sub-threshold frames must populate barge_in_vad");
        assert_eq!(sub_snap.grace_blocked_ms, 0);
        assert_eq!(sub_snap.armed_ms, 500);
        assert_eq!(sub_snap.silero_ms, Some(if recurrent { 500 } else { 0 }));
        assert!(
            sub_snap.peak_rms_dbfs.is_some_and(|v| v < floor),
            "expected sub-threshold peak_rms_dbfs < {floor} dBFS, got {:?}",
            sub_snap.peak_rms_dbfs
        );
        assert!(
            sub_snap
                .min_threshold_dbfs
                .is_some_and(|v| (v - floor).abs() < 0.1),
            "expected min_threshold_dbfs near {floor} dBFS, got {:?}",
            sub_snap.min_threshold_dbfs
        );
        assert!(
            sub_snap
                .max_threshold_dbfs
                .is_some_and(|v| (v - floor).abs() < 0.1),
            "expected max_threshold_dbfs near {floor} dBFS, got {:?}",
            sub_snap.max_threshold_dbfs
        );
        assert!(sub_snap.peak_prob.is_some(), "expected peak_prob populated");
        assert_eq!(sub_snap.max_streak_ms, 0);
        assert!(!sub_snap.triggered);

        // (c) Grace-blocked frames followed by armed sustained loud speech trigger local barge-in
        //     and attach `barge_in_vad` with `triggered == true` and a full speech streak to the
        //     interrupted TurnTrace.
        core.vad.reset();
        assert!(core.duplex.on_speaking(Instant::now(), true));
        core.set_phase(Phase::Speaking);
        for i in 0..3u64 {
            core.handle(CoreEvent::MicFrame {
                frame: CaptureFrame {
                    level: audio::Level::of(&[0i16; 320]),
                    samples: vec![0i16; 320].into(),
                    index: 300 + i,
                },
                wake_preroll: false,
            });
        }
        assert!(
            core.duplex
                .on_speaking(Instant::now() - Duration::from_millis(1_000), true)
        );
        core.set_phase(Phase::Speaking);
        for (i, chunk) in speech_samples.chunks_exact(320).enumerate() {
            core.handle(CoreEvent::MicFrame {
                frame: CaptureFrame {
                    level: audio::Level::of(chunk),
                    samples: chunk.to_vec().into(),
                    index: 400 + i as u64,
                },
                wake_preroll: false,
            });
            if core.phase == Phase::Listening {
                break;
            }
        }
        assert_eq!(
            core.phase,
            Phase::Listening,
            "sustained loud speech must trigger local barge-in"
        );

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && quack.runtime().ctx.traces.recent(5).is_empty() {
            while let Ok(ev) = core_rx.try_recv() {
                core.handle(ev);
            }
            std::thread::sleep(Duration::from_millis(5));
        }

        // (d) Quiet follow-up turn on the same session must NOT inherit stale barge_in_vad.
        voice.push(quack_agent::voice::VoiceEvent::InputTranscriptComplete(Some(
            "what is two plus two".into(),
        )));
        voice.push(quack_agent::voice::VoiceEvent::OutputTranscript("Four.".into()));
        voice.push(quack_agent::voice::VoiceEvent::TurnComplete);
        let deadline2 = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline2 && quack.runtime().ctx.traces.recent(5).len() < 2 {
            while let Ok(ev) = core_rx.try_recv() {
                core.handle(ev);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let traces = quack.runtime().ctx.traces.recent(5);
        assert!(traces.len() >= 2, "expected interrupted + follow-up TurnTraces, got {}", traces.len());
        let interrupted = traces
            .iter()
            .find(|t| t.status == "interrupted")
            .expect("expected interrupted TurnTrace");
        let followup = &traces[0];
        assert_eq!(followup.status, "ok");

        let vad = interrupted
            .barge_in_vad
            .as_ref()
            .expect("interrupted TurnTrace must carry barge_in_vad telemetry");
        assert_eq!(vad.grace_blocked_ms, 60);
        assert!(vad.armed_ms >= minimum_ms, "expected armed_ms >= {minimum_ms}, got {}", vad.armed_ms);
        assert_eq!(vad.silero_ms, Some(if recurrent { vad.armed_ms } else { 0 }));
        assert!(vad.peak_rms_dbfs.is_some());
        assert!(vad.min_threshold_dbfs.is_some());
        assert!(vad.max_threshold_dbfs.is_some());
        assert!(vad.peak_prob.is_some_and(|p| p >= probability));
        assert!(
            vad.max_streak_ms >= minimum_ms,
            "expected triggered barge-in max_streak_ms >= {minimum_ms}, got {}",
            vad.max_streak_ms
        );
        assert!(vad.triggered);
        assert_eq!(
            followup.barge_in_vad, None,
            "quiet follow-up turn must NOT inherit stale barge_in_vad from interrupted turn"
        );
    }

    #[cfg(feature = "qa")]
    #[test]
    fn barge_in_vad_epoch_fences_queued_mic_frames_across_interrupt_and_resume_to_thinking() {
        let make_core = || {
            let dir = tempfile::tempdir().unwrap();
            let mut config = crate::config::Config::default();
            config.paths.state_dir = dir.path().display().to_string();
            let runtime = quack_agent::tools::QuackRuntimeConfig::new(dir.path().join("runtime"));
            let quack = crate::quack_bridge::QuackApplianceController::from_config_with_override(
                &config,
                Some(runtime),
            )
            .unwrap();
            let (core_tx, core_rx) = std::sync::mpsc::channel();
            let (ui, _commands) = std::sync::mpsc::channel();
            let player = audio::Player::headless(48_000);
            let core = Core::new(
                CoreConfig {
                    aec_enabled: true,
                    ..Default::default()
                },
                Deps {
                    player: player.clone(),
                    ui,
                    mic: Arc::new(MicControl::default()),
                    audio: None,
                    timers: Timers::in_memory(),
                    alarms: Alarms::in_memory(),
                    settings: None,
                    volume: None,
                    wake_stats: Arc::new(Mutex::new(None)),
                    stop_flag: None,
                    music: None,
                },
                Arc::clone(&quack),
                core_tx,
            );
            (dir, quack, player, core, core_rx)
        };
        let silent_frame = |idx: u64| CoreEvent::MicFrame {
            frame: CaptureFrame {
                level: audio::Level::of(&[0i16; 320]),
                samples: vec![0i16; 320].into(),
                index: idx,
            },
            wake_preroll: false,
        };

        // (a) MicFrame queued while Core is in Turn 1 Speaking -> worker emits Interrupted +
        //     Turn 2 Thinking BEFORE Core drains the queued MicFrame: 0 ms must escape into Turn 2.
        {
            let (_dir, quack, _player, mut core, core_rx) = make_core();
            let voice = Arc::new(crate::quack_qa::ScriptedVoice::default());
            voice.push(quack_agent::voice::VoiceEvent::SessionReady);
            quack.inject_qa_voice(voice.clone());
            core.handle(CoreEvent::Ui(UiEvent::Talk));

            voice.push(quack_agent::voice::VoiceEvent::OutputTranscript(
                "Counting one two three.".into(),
            ));
            voice.push(quack_agent::voice::VoiceEvent::AudioPcm24k(vec![17u8; 60_000]));
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline && core.phase != Phase::Speaking {
                while let Ok(ev) = core_rx.try_recv() {
                    core.handle(ev);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(core.phase, Phase::Speaking);

            // Worker processes server Interrupted + Turn 2 Thinking (reopening CurrentTurn)
            // while Core still holds a queued MicFrame from Turn 1's Speaking phase.
            voice.push(quack_agent::voice::VoiceEvent::Interrupted);
            voice.push(quack_agent::voice::VoiceEvent::TurnComplete); // interrupted turn tail
            voice.push(quack_agent::voice::VoiceEvent::InputTranscriptComplete(Some(
                "never mind".into(),
            )));
            voice.push(quack_agent::voice::VoiceEvent::OutputTranscript("Okay.".into()));
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut buffered = Vec::new();
            let mut saw_thinking = false;
            while Instant::now() < deadline && !saw_thinking {
                while let Ok(ev) = core_rx.try_recv() {
                    if matches!(ev, CoreEvent::QuackVoiceThinking) {
                        saw_thinking = true;
                    }
                    buffered.push(ev);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(saw_thinking, "expected worker to emit QuackVoiceThinking for Turn 2");

            // Deliver queued Turn 1 MicFrame BEFORE Interrupted + Thinking events!
            core.handle(silent_frame(1));
            for ev in buffered {
                core.handle(ev);
            }
            voice.push(quack_agent::voice::VoiceEvent::TurnComplete);
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline && quack.runtime().ctx.traces.recent(4).len() < 2 {
                while let Ok(ev) = core_rx.try_recv() {
                    core.handle(ev);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            let traces = quack.runtime().ctx.traces.recent(4);
            assert_eq!(traces.len(), 2);
            assert_eq!(
                traces[0].barge_in_vad, None,
                "queued Turn 1 MicFrame across Interrupted -> Thinking must NOT escape into Turn 2"
            );
        }

        // (b) MicFrame queued while Core is in Turn 1 Speaking -> real mixer drain completes
        //     (ResumeListening) + Turn 2 enters Thinking BEFORE Core drains queued MicFrame:
        //     0 ms must escape into Turn 2.
        {
            let (_dir, quack, player, mut core, core_rx) = make_core();
            let voice = Arc::new(crate::quack_qa::ScriptedVoice::default());
            voice.push(quack_agent::voice::VoiceEvent::SessionReady);
            quack.inject_qa_voice(voice.clone());
            core.handle(CoreEvent::Ui(UiEvent::Talk));

            voice.push(quack_agent::voice::VoiceEvent::OutputTranscript(
                "Here is a short reply.".into(),
            ));
            voice.push(quack_agent::voice::VoiceEvent::AudioPcm24k(vec![17u8; 4_800]));
            voice.push(quack_agent::voice::VoiceEvent::TurnComplete);
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline && core.phase != Phase::Speaking {
                while let Ok(ev) = core_rx.try_recv() {
                    core.handle(ev);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(core.phase, Phase::Speaking);

            // Actually drive the headless mixer to retire Turn 1's audio stream!
            let mut buffered = Vec::new();
            let mut saw_resume = false;
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline && !saw_resume {
                let _ = player.render_frames(960, 2);
                while let Ok(ev) = core_rx.try_recv() {
                    if matches!(ev, CoreEvent::QuackVoiceResumeListening) {
                        saw_resume = true;
                    }
                    buffered.push(ev);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(saw_resume, "expected QuackVoiceResumeListening after render_frames drain");

            // Now Turn 2 enters Thinking before Core drains the queued MicFrame + ResumeListening!
            voice.push(quack_agent::voice::VoiceEvent::InputTranscriptComplete(Some(
                "thanks".into(),
            )));
            voice.push(quack_agent::voice::VoiceEvent::OutputTranscript("Welcome!".into()));
            let mut saw_thinking = false;
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline && !saw_thinking {
                while let Ok(ev) = core_rx.try_recv() {
                    if matches!(ev, CoreEvent::QuackVoiceThinking) {
                        saw_thinking = true;
                    }
                    buffered.push(ev);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(saw_thinking, "expected Turn 2 QuackVoiceThinking");

            // Deliver stale queued Turn 1 MicFrame BEFORE buffered ResumeListening + Thinking!
            core.handle(silent_frame(2));
            for ev in buffered {
                core.handle(ev);
            }
            voice.push(quack_agent::voice::VoiceEvent::TurnComplete);
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline && quack.runtime().ctx.traces.recent(4).len() < 2 {
                while let Ok(ev) = core_rx.try_recv() {
                    core.handle(ev);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            let traces = quack.runtime().ctx.traces.recent(4);
            assert_eq!(traces.len(), 2);
            assert_eq!(
                traces[0].barge_in_vad, None,
                "queued Turn 1 MicFrame across ResumeListening -> Thinking must NOT escape into Turn 2"
            );
        }
    }

    #[cfg(feature = "qa")]
    #[test]
    fn provisional_speech_resumed_reverts_thinking_to_listening_and_sound_projects_to_speaking() {
        let (_dir, mut core, voice) = spawn_pcm_tap_core();
        let _ = voice.tx.send(quack_agent::voice::VoiceEvent::SessionReady);

        core.start_conversation(VoiceTrigger::Wake, Some("en".into()), None);
        assert_eq!(core.phase, Phase::Listening);

        // Provisional Thinking -> QuackVoiceSpeechResumed returns to Listening (Blue).
        core.handle(CoreEvent::QuackVoiceThinking);
        assert_eq!(core.phase, Phase::Thinking);
        core.handle(CoreEvent::QuackVoiceSpeechResumed);
        assert_eq!(core.phase, Phase::Listening);
        assert!(!core.duplex.is_media_playing());

        // Sound Pack starting while still in Thinking must project Phase::Speaking while
        // preserving MediaPlaying duplex ownership and MicMode::Wake.
        core.handle(CoreEvent::QuackVoiceThinking);
        assert_eq!(core.phase, Phase::Thinking);
        core.handle(CoreEvent::QuackSoundStarted(SourceId(99)));
        assert_eq!(core.phase, Phase::Speaking);
        assert!(core.duplex.is_media_playing());
        assert_eq!(core.d.mic.mode(), MicMode::Wake);
    }

    #[cfg(feature = "qa")]
    #[test]
    fn side_talk_returns_to_its_own_window_and_a_spent_one_leaves_a_short_grace() {
        let (_dir, mut core, _voice) = spawn_pcm_tap_core();
        let session_turn_id = core.quack_voice.as_ref().unwrap().turn_id();
        let policy = core.duplex.policy();
        let second = Duration::from_secs(1);
        let ignored = |sid, at| CoreEvent::QuackVoiceSideTalkIgnored {
            session_turn_id: sid,
            turn_id: sid,
            dismissals: 1,
            at,
        };
        for media_origin in [false, true] {
            let (length, cap) = if media_origin {
                (policy.media_base, policy.media_max)
            } else {
                (policy.conversation_base, policy.conversation_max)
            };
            // The window opened this long ago. The last two ran out while someone was speaking.
            for age in [second, length + second, cap + second] {
                for thinking in [true, false] {
                    core.resume_quack_listening(media_origin);
                    let opened = Instant::now() - age;
                    core.duplex
                        .set_listen_window_for_test(opened, opened + length);
                    // The side talk itself slides the deadline, which must not survive it.
                    core.handle(CoreEvent::QuackVoiceUserActivity);
                    if thinking {
                        core.handle(CoreEvent::QuackVoiceThinking);
                        assert_eq!(core.phase, Phase::Thinking);
                    }
                    let before = Instant::now();
                    core.handle(ignored(session_turn_id, Some(before)));
                    let after = Instant::now();
                    let deadline = core.duplex.listen_deadline().unwrap();
                    if age < length {
                        assert_eq!(
                            deadline,
                            opened + length,
                            "media_origin={media_origin} age={age:?} thinking={thinking}"
                        );
                    } else {
                        assert!(
                            deadline >= before + SIDE_TALK_GRACE
                                && deadline <= after + SIDE_TALK_GRACE,
                            "media_origin={media_origin} age={age:?} thinking={thinking} deadline={deadline:?}"
                        );
                    }
                    assert_eq!(core.phase, Phase::Listening);
                    assert!(!core.duplex.is_followup_speech_confirmed());
                }
            }
        }

        // Delayed synthetic completion: 7 s window opens at t=0, dismissal arrives at t=6,
        // delivery occurs at t=9 (past t=7) -> must grant SIDE_TALK_GRACE from t=9, not t=7.
        core.resume_quack_listening(false);
        let t0 = Instant::now() - Duration::from_secs(10);
        let t6 = t0 + Duration::from_secs(6);
        let t9 = t0 + Duration::from_secs(9);
        core.duplex
            .set_listen_window_for_test(t0, t0 + policy.conversation_base);
        core.handle(CoreEvent::QuackVoiceThinking);
        core.resume_window_after_side_talk_at(t6, t9, 1);
        assert_eq!(
            core.duplex.listen_deadline(),
            Some(t9 + SIDE_TALK_GRACE),
            "delayed delivery past original expiry must grant full 4 s grace from delivery time"
        );
        assert_eq!(core.phase, Phase::Listening);

        // Stale dismissal from a superseded session must never reset the active session's mic/gate.
        core.handle(CoreEvent::QuackVoiceBargeInEpoch(77));
        core.handle(CoreEvent::QuackVoiceThinking);
        let saved_deadline = core.duplex.listen_deadline();
        core.handle(ignored(session_turn_id.wrapping_add(999), Some(Instant::now())));
        assert_eq!(core.phase, Phase::Thinking, "stale dismissal must not alter phase");
        assert_eq!(core.barge_in_vad_epoch, 77, "stale dismissal must not clear barge-in epoch");
        assert_eq!(core.duplex.listen_deadline(), saved_deadline);

        // A reply that was still playing has yet to open its window, so that one is whole.
        core.handle(ignored(session_turn_id, None));
        let end = core.duplex.listen_deadline().unwrap();
        assert!(end + second > Instant::now() + policy.conversation_base);
        core.tick_at(end - second);
        assert!(core.quack_voice.is_some());
        core.tick_at(end);
        assert!(core.quack_voice.is_none(), "silence must still end the conversation");
    }

    #[cfg(feature = "qa")]
    #[test]
    fn start_conversation_peer_wake_election_uses_measured_rms_and_allows_tap_during_yield() {
        let dir = tempfile::tempdir().unwrap();
        let peer_dir = dir.path().join("peer");
        let local_dir = dir.path().join("local");

        let mut peer_cfg = quack_agent::tools::QuackRuntimeConfig::new(&peer_dir);
        peer_cfg.unit_name = Some("Kitchen".into());
        peer_cfg.allow_loopback_link_http = true;
        let peer_rt = Arc::new(quack_agent::QuackRuntime::new(peer_cfg).unwrap());

        let mut config = crate::config::Config::default();
        config.paths.state_dir = local_dir.display().to_string();
        let mut local_cfg = quack_agent::tools::QuackRuntimeConfig::new(local_dir.join("runtime"));
        local_cfg.unit_name = Some("Bedroom".into());
        local_cfg.allow_loopback_link_http = true;
        let quack = crate::quack_bridge::QuackApplianceController::from_config_with_override(
            &config,
            Some(local_cfg),
        )
        .unwrap();

        let peer_handle = quack
            .block_on(quack_agent::companion::start_companion_server(
                Arc::clone(&peer_rt),
                quack_agent::companion::CompanionConfig {
                    bind_addr: "127.0.0.1:0".into(),
                    friendly_name: "Kitchen".into(),
                    mdns_hostname: "kitchen".into(),
                    state_dir: peer_dir.clone(),
                    ui_dirty: None,
                },
            ))
            .unwrap();
        let peer_base = format!("http://{}", peer_handle.local_addr());
        let invite = peer_rt
            .ctx
            .family_link
            .create_invite(quack_agent::family_link::LinkScope::SameHome, Some(300), None)
            .unwrap();
        quack
            .block_on(quack.runtime().ctx.family_link.join_peer(
                &peer_base,
                &invite.code,
                None,
                Some("Kitchen"),
                Some(quack_agent::family_link::LinkScope::SameHome),
            ))
            .unwrap();

        let (core_tx, _core_rx) = std::sync::mpsc::channel();
        let (ui, _commands) = std::sync::mpsc::channel();
        let mic = Arc::new(MicControl::default());
        let mut core = Core::new(
            CoreConfig::default(),
            Deps {
                player: audio::Player::headless(48_000),
                ui,
                mic: Arc::clone(&mic),
                audio: None,
                timers: Timers::in_memory(),
                alarms: Alarms::in_memory(),
                settings: None,
                volume: None,
                wake_stats: Arc::new(Mutex::new(None)),
                stop_flag: None,
                music: None,
            },
            Arc::clone(&quack),
            core_tx,
        );

        // 1. Noisy distant local display (-34 dBFS floor, -32 dBFS wake -> +2 dB SNR, margin 0.10)
        //    must yield to a strong nearby peer (-20 dBFS RMS, +34 dB SNR, margin 0.45),
        //    AND an explicit Talk tap during the yield lease must still start immediately.
        let strong_peer_bid = quack_agent::mobile_priority::PeerWakeBid::new(
            peer_rt.ctx.family_link.unit_id(),
            0.99,
            0.45,
            -20.0,
            34.0,
        );
        assert!(peer_rt.ctx.wake_arbitration.register_local_bid(&strong_peer_bid));
        mic.set_ambient_noise_floor_dbfs(-34.0);
        mic.set_last_wake_utterance_rms_dbfs(-32.0);
        let voice1 = Arc::new(crate::quack_qa::ScriptedVoice::default());
        voice1.push(quack_agent::voice::VoiceEvent::SessionReady);
        quack.inject_qa_voice(voice1);
        let distant_det = wakeword::Detection {
            name: "hey_quack".into(),
            probability: 0.95,
            at_samples: 0,
            at: Duration::ZERO,
        };
        core.start_conversation(
            VoiceTrigger::Wake,
            None,
            Some(DetectedWake::Legacy(&distant_det)),
        );
        assert!(
            core.quack_voice.is_none(),
            "distant noisy display must yield to nearer clearer peer"
        );
        assert!(
            quack
                .runtime()
                .ctx
                .wake_telemetry
                .recent(16)
                .iter()
                .any(|e| e.kind == "peer_wake_yielded"),
            "yielding wake must record peer_wake_yielded telemetry"
        );

        let voice2 = Arc::new(crate::quack_qa::ScriptedVoice::default());
        voice2.push(quack_agent::voice::VoiceEvent::SessionReady);
        quack.inject_qa_voice(voice2);
        core.handle(CoreEvent::Ui(UiEvent::Talk));
        assert!(
            core.quack_voice.is_some(),
            "explicit Talk tap must bypass peer display yield lease"
        );
        core.handle(CoreEvent::Ui(UiEvent::Stop));
        assert!(core.quack_voice.is_none());

        // 2. Conversely, quiet nearby bedroom (-55 dBFS floor, -22 dBFS measured wake -> +33 dB SNR,
        //    margin 0.40) must beat a noisy distant kitchen (-34 dBFS floor, -24 dBFS RMS -> +10 dB
        //    SNR, margin 0.10).
        let weak_kitchen_bid = quack_agent::mobile_priority::PeerWakeBid::new(
            peer_rt.ctx.family_link.unit_id(),
            0.95,
            0.10,
            -24.0,
            10.0,
        );
        assert!(peer_rt.ctx.wake_arbitration.register_local_bid(&weak_kitchen_bid));
        mic.set_ambient_noise_floor_dbfs(-55.0);
        mic.set_last_wake_utterance_rms_dbfs(-22.0);
        let voice3 = Arc::new(crate::quack_qa::ScriptedVoice::default());
        voice3.push(quack_agent::voice::VoiceEvent::SessionReady);
        quack.inject_qa_voice(voice3);
        let nearby_det = wakeword::Detection {
            name: "hey_quack".into(),
            probability: 1.25,
            at_samples: 0,
            at: Duration::ZERO,
        };
        core.start_conversation(
            VoiceTrigger::Wake,
            None,
            Some(DetectedWake::Legacy(&nearby_det)),
        );
        assert!(
            core.quack_voice.is_some(),
            "quiet nearby display with real measured RMS/SNR must win over noisy distant peer"
        );
        peer_handle.shutdown();
    }

    #[cfg(feature = "qa")]
    #[test]
    fn slow_connect_wake_grace_respects_silence_confirmation_post_connect_window_and_8s_ceiling() {
        let wait_connected = |core: &Core| {
            let dl = Instant::now() + Duration::from_secs(1);
            while Instant::now() < dl {
                if core
                    .quack_voice
                    .as_ref()
                    .is_some_and(crate::quack_bridge::LiveVoiceTurnHandle::is_connected)
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(
                core.quack_voice
                    .as_ref()
                    .is_some_and(crate::quack_bridge::LiveVoiceTurnHandle::is_connected),
                "scripted QA voice session should finish initial connect"
            );
        };

        // 1. Silent false wake MUST still retract at exact 4.5 s even if !is_connected().
        {
            let (_dir, mut core, _voice) = spawn_pcm_tap_core_with_chime(false);
            wait_connected(&core);
            core.quack_voice
                .as_ref()
                .unwrap()
                .set_connected_for_test(false);
            core.wake_voice_connected_at = None;
            let t0 = core.wake_voice_started_at.unwrap();
            assert!(!core.listening_gate.is_locally_confirmed());
            assert!(!core.duplex.is_wake_no_speech_expired(t0 + Duration::from_millis(4_499)));
            assert!(core.duplex.is_wake_no_speech_expired(t0 + Duration::from_millis(4_500)));

            core.tick_at(t0 + Duration::from_millis(4_499));
            assert_eq!(core.phase, Phase::Listening);
            core.tick_at(t0 + Duration::from_millis(4_500));
            assert_eq!(
                core.phase,
                Phase::Home,
                "silent false wake must retract at exact 4.5 s even while disconnected"
            );
            assert!(core.quack_voice.is_none());
            assert!(!core.wake_connect_grace_logged);
        }

        // 1b. Unconfirmed speech (`mark_speech_seen(false)` -> !is_locally_confirmed()) also retracts at 4.5 s.
        {
            let (_dir, mut core, _voice) = spawn_pcm_tap_core_with_chime(false);
            wait_connected(&core);
            core.quack_voice
                .as_ref()
                .unwrap()
                .set_connected_for_test(false);
            core.wake_voice_connected_at = None;
            let t0 = core.wake_voice_started_at.unwrap();
            let _ = core.listening_gate.mark_speech_seen(false);
            assert!(!core.listening_gate.is_locally_confirmed());

            core.tick_at(t0 + Duration::from_millis(4_500));
            assert_eq!(
                core.phase,
                Phase::Home,
                "unconfirmed (< 120 ms) speech must not engage slow-connect wake grace"
            );
        }

        // 2. Locally-confirmed (>= 120 ms) slow-connect wake survives past 4.5 s while
        //    disconnected and stays alive up to 2 s post-connect (within 8 s).
        {
            let (_dir, mut core, _voice) = spawn_pcm_tap_core_with_chime(false);
            wait_connected(&core);
            core.quack_voice
                .as_ref()
                .unwrap()
                .set_connected_for_test(false);
            core.wake_voice_connected_at = None;
            let t0 = core.wake_voice_started_at.unwrap();
            let _ = core.listening_gate.mark_speech_seen(true);
            assert!(core.listening_gate.is_locally_confirmed());

            core.tick_at(t0 + Duration::from_millis(4_500));
            assert_eq!(
                core.phase,
                Phase::Listening,
                "locally-confirmed slow-connect wake must survive past 4.5 s"
            );
            assert!(core.wake_connect_grace_logged);
            assert_eq!(core.wake_voice_connected_at, None);

            core.tick_at(t0 + Duration::from_millis(5_200));
            assert_eq!(core.phase, Phase::Listening);
            assert_eq!(core.wake_voice_connected_at, None);

            // Transport finishes connecting at t0 + 5.5 s -> stays alive for < 2 s (until 7.5 s).
            core.quack_voice
                .as_ref()
                .unwrap()
                .set_connected_for_test(true);
            core.tick_at(t0 + Duration::from_millis(5_500));
            assert_eq!(core.phase, Phase::Listening);
            assert_eq!(
                core.wake_voice_connected_at,
                Some(t0 + Duration::from_millis(5_500))
            );

            core.tick_at(t0 + Duration::from_millis(7_499));
            assert_eq!(
                core.phase,
                Phase::Listening,
                "must remain alive while < 2 s post-connect and < 8 s total"
            );

            core.tick_at(t0 + Duration::from_millis(7_500));
            assert_eq!(
                core.phase,
                Phase::Home,
                "must retract once 2 s post-connect window expires"
            );
            assert!(core.quack_voice.is_none());
            assert_eq!(core.wake_voice_started_at, None);
            assert_eq!(core.wake_voice_connected_at, None);
        }

        // 3. Hard 8 s ceiling retracts at 8.0 s even if locally confirmed and still disconnected
        //    (and even if connected at 7.0 s where 7 + 2 = 9 s would exceed 8 s).
        for connect_at_7s in [false, true] {
            let (_dir, mut core, _voice) = spawn_pcm_tap_core_with_chime(false);
            wait_connected(&core);
            core.quack_voice
                .as_ref()
                .unwrap()
                .set_connected_for_test(false);
            core.wake_voice_connected_at = None;
            let t0 = core.wake_voice_started_at.unwrap();
            let _ = core.listening_gate.mark_speech_seen(true);

            core.tick_at(t0 + Duration::from_millis(4_500));
            assert_eq!(core.phase, Phase::Listening);
            if connect_at_7s {
                core.quack_voice
                    .as_ref()
                    .unwrap()
                    .set_connected_for_test(true);
                core.tick_at(t0 + Duration::from_millis(7_000));
                assert_eq!(core.phase, Phase::Listening);
            }
            core.tick_at(t0 + Duration::from_millis(7_999));
            assert_eq!(core.phase, Phase::Listening);
            core.tick_at(t0 + Duration::from_millis(8_000));
            assert_eq!(
                core.phase,
                Phase::Home,
                "hard 8 s ceiling must retract (connect_at_7s={connect_at_7s})"
            );
            assert!(core.quack_voice.is_none());
        }

        // 4. Fast-connect turn (connected at 200 ms) retracts promptly at 4.5 s without extra grace.
        {
            let (_dir, mut core, _voice) = spawn_pcm_tap_core_with_chime(false);
            wait_connected(&core);
            let t0 = core.wake_voice_started_at.unwrap();
            core.tick_at(t0 + Duration::from_millis(200));
            assert_eq!(
                core.wake_voice_connected_at,
                Some(t0 + Duration::from_millis(200))
            );
            let _ = core.listening_gate.mark_speech_seen(true);
            core.tick_at(t0 + Duration::from_millis(4_500));
            assert_eq!(
                core.phase,
                Phase::Home,
                "fast-connect turn past 2 s post-connect must retract promptly at 4.5 s"
            );
        }
    }

    #[cfg(feature = "qa")]
    #[test]
    fn post_sound_muted_tail_buffer_keeps_at_most_120ms_quiet_frames_and_clears_on_playback() {
        let wav_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/e2e-okay-alfred-what-time.wav");
        let speech_samples: Vec<i16> = hound::WavReader::open(&wav_path)
            .unwrap()
            .samples::<i16>()
            .map(Result::unwrap)
            .collect();
        let active_chunks: Vec<&[i16]> = speech_samples[334 * 320..366 * 320]
            .chunks_exact(320)
            .collect();
        assert!(active_chunks.len() >= 30);

        // 1. Muted post-sound follow-up with AEC on and quiet mixer (<= -55 dBFS) retains at most
        //    the last 6 muted frames (120 ms) and flushes them ahead of post-unmute speech once
        //    speech confirms.
        {
            let (_dir, mut core, voice) = spawn_pcm_tap_core_with_chime(false);
            let t0 = Instant::now();
            core.resume_quack_listening_from(t0, true);
            assert!(core.duplex.is_media_origin_followup());
            assert!(!core.duplex.is_followup_speech_confirmed());
            assert!(core.d.player.vad_output_rms_dbfs() <= -55.0);

            for i in 0..10u64 {
                let marker = 100 + i as i16;
                let samples = vec![marker; 320];
                let frame = CaptureFrame {
                    index: i,
                    level: audio::Level::of(&samples),
                    samples: samples.into(),
                };
                core.on_mic_at(frame, false, t0 + Duration::from_millis(20 * (i + 1)));
            }
            assert_eq!(
                core.followup_preroll.len(),
                MUTED_FOLLOWUP_TAIL_MAX_FRAMES,
                "muted tail buffer must retain at most the last 6 frames (120 ms)"
            );
            let kept_indices: Vec<u64> = core
                .followup_preroll
                .iter()
                .map(|(f, voiced)| {
                    assert!(!voiced, "muted tail frames must be tagged unvoiced");
                    f.index
                })
                .collect();
            assert_eq!(kept_indices, vec![4, 5, 6, 7, 8, 9]);
            assert!(
                voice.pcm_bytes().is_empty(),
                "muted frames must stay local until unmute + confirmation"
            );

            let unmute_t = t0 + core.duplex.policy().media_tail_mute + Duration::from_millis(20);
            let mut fed = 0usize;
            for (i, chunk) in active_chunks.iter().enumerate() {
                let frame = CaptureFrame {
                    index: 100 + i as u64,
                    level: audio::Level::of(chunk),
                    samples: chunk.to_vec().into(),
                };
                core.on_mic_at(
                    frame,
                    false,
                    unmute_t + Duration::from_millis(20 * i as u64),
                );
                fed = i + 1;
                if core.duplex.is_followup_speech_confirmed() {
                    break;
                }
            }
            assert!(
                core.duplex.is_followup_speech_confirmed(),
                "sustained post-unmute speech must confirm follow-up"
            );
            let expected_prefix: Vec<u8> = (4..10i16)
                .flat_map(|i| (100 + i).to_le_bytes().repeat(320))
                .collect();
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline
                && voice.pcm_bytes().len() < (MUTED_FOLLOWUP_TAIL_MAX_FRAMES + fed) * 640
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            let sent = voice.pcm_bytes();
            assert!(
                sent.starts_with(&expected_prefix),
                "confirmed follow-up must include the 6 buffered quiet tail frames (sent {} B)",
                sent.len()
            );
        }

        // 2. Audible playback (> -55 dBFS) while muted clears earlier buffered tail frames and
        //    buffers 0 frames so speaker reverb never leaks into pre-roll.
        {
            let (_dir, mut core, _voice) = spawn_pcm_tap_core_with_chime(false);
            let t0 = Instant::now();
            core.resume_quack_listening_from(t0, true);
            for i in 0..4u64 {
                let samples = vec![500i16; 320];
                core.on_mic_at(
                    CaptureFrame {
                        index: i,
                        level: audio::Level::of(&samples),
                        samples: samples.into(),
                    },
                    false,
                    t0 + Duration::from_millis(20 * (i + 1)),
                );
            }
            assert_eq!(core.followup_preroll.len(), 4);

            let loud = Arc::new(audio::Clip {
                samples: vec![8000; 960],
            });
            core.d.player.play(&loud);
            core.d.player.render_frames(480, 1);
            assert!(core.d.player.vad_output_rms_dbfs() > -55.0);

            let samples = vec![600i16; 320];
            core.on_mic_at(
                CaptureFrame {
                    index: 10,
                    level: audio::Level::of(&samples),
                    samples: samples.into(),
                },
                false,
                t0 + Duration::from_millis(120),
            );
            assert!(
                core.followup_preroll.is_empty(),
                "audible playback (> -55 dBFS) during mute must clear buffered tail frames"
            );
        }

        // 3. AEC disabled or wake_preroll == true buffers 0 muted frames.
        for (aec_enabled, wake_preroll, label) in
            [(false, false, "aec_disabled"), (true, true, "wake_preroll")]
        {
            let (_dir, mut core, _voice) = spawn_pcm_tap_core_with_chime(false);
            core.cfg.aec_enabled = aec_enabled;
            let t0 = Instant::now();
            core.resume_quack_listening_from(t0, true);
            for i in 0..4u64 {
                let samples = vec![500i16; 320];
                core.on_mic_at(
                    CaptureFrame {
                        index: i,
                        level: audio::Level::of(&samples),
                        samples: samples.into(),
                    },
                    wake_preroll,
                    t0 + Duration::from_millis(20 * (i + 1)),
                );
            }
            assert!(
                core.followup_preroll.is_empty(),
                "{label} must buffer 0 muted tail frames"
            );
        }
    }

    #[cfg(feature = "qa")]
    #[test]
    fn confirmed_post_media_followup_extends_for_silero_verified_active_speech_within_14s_cap() {
        let wav_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/e2e-okay-alfred-what-time.wav");
        let speech_samples: Vec<i16> = hound::WavReader::open(&wav_path)
            .unwrap()
            .samples::<i16>()
            .map(Result::unwrap)
            .collect();
        let active_chunks: Vec<&[i16]> = speech_samples[334 * 320..359 * 320]
            .chunks_exact(320)
            .collect();
        assert_eq!(active_chunks.len(), 25);

        // 1. Confirmed post-media follow-up with Silero-verified active speech across the 3.5 s
        //    confirmation deadline extends past the deadline, then still closes at the 14 s cap.
        {
            let (_dir, mut core, _voice) = spawn_pcm_tap_core_with_chime(false);
            assert!(
                core.vad.is_recurrent(),
                "embedded Silero runtime required for active-speech extension test"
            );
            let t_start = Instant::now();
            core.resume_quack_listening_from(t_start, true);
            core.duplex.set_uplink_unmute_for_test(None);

            let confirm_t = t_start + Duration::from_secs(7);
            let mut idx = 0u64;
            for (i, chunk) in active_chunks.iter().enumerate() {
                core.on_mic_at(
                    CaptureFrame {
                        index: idx,
                        level: audio::Level::of(chunk),
                        samples: chunk.to_vec().into(),
                    },
                    false,
                    confirm_t + Duration::from_millis(20 * i as u64),
                );
                idx += 1;
                if core.duplex.is_followup_speech_confirmed() {
                    break;
                }
            }
            assert!(core.duplex.is_followup_speech_confirmed());
            let first_deadline = core.duplex.listen_deadline().unwrap();
            let hard_cap = t_start + core.duplex.policy().media_max;
            assert!(first_deadline < hard_cap);

            // Feed continuous verified speech ending right at `first_deadline`.
            for (i, chunk) in active_chunks.iter().enumerate() {
                let offset_ms = 20 * (active_chunks.len() - i) as u64;
                core.on_mic_at(
                    CaptureFrame {
                        index: idx,
                        level: audio::Level::of(chunk),
                        samples: chunk.to_vec().into(),
                    },
                    false,
                    first_deadline - Duration::from_millis(offset_ms),
                );
                idx += 1;
            }
            assert!(
                core.listening_gate
                    .trailing_nonspeech_after_speech()
                    .is_some_and(|n| n < LOCAL_VAD_EOS_UNVOICED_FRAMES)
            );

            core.tick_at(first_deadline);
            assert_eq!(
                core.phase,
                Phase::Listening,
                "active Silero-verified speech across 3.5 s post-media grace must extend"
            );
            assert!(core.quack_voice.is_some());
            let extended = core.duplex.listen_deadline().unwrap();
            assert!(extended > first_deadline && extended <= hard_cap);

            // Continuous verified speech hitting the 14 s hard cap MUST still close cleanly.
            for (i, chunk) in active_chunks.iter().enumerate() {
                let offset_ms = 20 * (active_chunks.len() - i) as u64;
                core.on_mic_at(
                    CaptureFrame {
                        index: idx,
                        level: audio::Level::of(chunk),
                        samples: chunk.to_vec().into(),
                    },
                    false,
                    hard_cap - Duration::from_millis(offset_ms),
                );
                idx += 1;
            }
            core.tick_at(hard_cap);
            assert_eq!(
                core.phase,
                Phase::Home,
                "continuous verified speech must still close at the 14 s post-media hard cap"
            );
            assert!(core.quack_voice.is_none());
        }

        // 2. Silence across the confirmation deadline does NOT extend (closes on time).
        {
            let (_dir, mut core, _voice) = spawn_pcm_tap_core_with_chime(false);
            let t_start = Instant::now();
            core.resume_quack_listening_from(t_start, true);
            core.duplex.set_uplink_unmute_for_test(None);

            let confirm_t = t_start + Duration::from_secs(7);
            let mut idx = 0u64;
            for (i, chunk) in active_chunks.iter().enumerate() {
                core.on_mic_at(
                    CaptureFrame {
                        index: idx,
                        level: audio::Level::of(chunk),
                        samples: chunk.to_vec().into(),
                    },
                    false,
                    confirm_t + Duration::from_millis(20 * i as u64),
                );
                idx += 1;
                if core.duplex.is_followup_speech_confirmed() {
                    break;
                }
            }
            assert!(core.duplex.is_followup_speech_confirmed());
            let first_deadline = core.duplex.listen_deadline().unwrap();

            // Feed silence > 2.5 s before deadline so neither active-speech extension nor
            // LocalEosIdleGrace fires at deadline.
            let silence = vec![0i16; 320];
            for i in 0..12u64 {
                core.on_mic_at(
                    CaptureFrame {
                        index: 500 + i,
                        level: audio::Level::of(&silence),
                        samples: silence.clone().into(),
                    },
                    false,
                    confirm_t + Duration::from_millis(500 + 20 * i),
                );
            }
            core.tick_at(first_deadline);
            assert_eq!(
                core.phase,
                Phase::Home,
                "silence across post-media confirmation deadline must close on time"
            );
            assert!(core.quack_voice.is_none());
        }

        // 3. Non-speech / tonal music across the confirmation deadline (even with
        //    trailing_nonspeech == 0) fails Silero verification and closes on time.
        {
            let (_dir, mut core, _voice) = spawn_pcm_tap_core_with_chime(false);
            let t_start = Instant::now();
            core.resume_quack_listening_from(t_start, true);
            core.duplex.set_uplink_unmute_for_test(None);

            let confirm_t = t_start + Duration::from_secs(7);
            for (i, chunk) in active_chunks.iter().enumerate() {
                core.on_mic_at(
                    CaptureFrame {
                        index: i as u64,
                        level: audio::Level::of(chunk),
                        samples: chunk.to_vec().into(),
                    },
                    false,
                    confirm_t + Duration::from_millis(20 * i as u64),
                );
                if core.duplex.is_followup_speech_confirmed() {
                    break;
                }
            }
            assert!(core.duplex.is_followup_speech_confirmed());
            let first_deadline = core.duplex.listen_deadline().unwrap();

            // Replace recent_pcm with a synthetic musical triad and keep trailing_nonspeech == 0
            // to prove strict post-media Silero verification rejects music/non-speech.
            core.local_eos_grace.clear();
            let chord: Vec<i16> = (0..24_000)
                .map(|i| {
                    let t = i as f32 / 16_000.0;
                    let triad = 0.35 * (std::f32::consts::TAU * 261.63 * t).sin()
                        + 0.30 * (std::f32::consts::TAU * 329.63 * t).sin()
                        + 0.25 * (std::f32::consts::TAU * 392.00 * t).sin()
                        + 0.20 * (std::f32::consts::TAU * 130.81 * t).sin();
                    let env = 0.85 + 0.15 * (std::f32::consts::TAU * 2.0 * t).sin();
                    (triad * env * 4_200.0).clamp(-32767.0, 32767.0) as i16
                })
                .collect();
            for chunk in chord.chunks_exact(320) {
                core.local_eos_grace.push_listening_frame(chunk);
            }
            let _ = core.listening_gate.mark_speech_seen(true);
            assert_eq!(
                core.listening_gate.trailing_nonspeech_after_speech(),
                Some(0)
            );
            assert!(
                !core
                    .vad
                    .verify_speech_burst(core.local_eos_grace.recent_pcm_contiguous(), true),
                "synthetic musical chord must fail strict post-media Silero verification"
            );

            core.tick_at(first_deadline);
            assert_eq!(
                core.phase,
                Phase::Home,
                "music/non-speech across post-media confirmation deadline must never extend"
            );
            assert!(core.quack_voice.is_none());
        }

        // 3. Guard negative controls: pause-held, unconfirmed, and non-media follow-ups must NOT
        //    use the confirmed post-media active-speech extension.
        {
            // (a) pause-held confirmed post-media follow-up closes at expiry.
            let (_dir, mut core, _voice) = spawn_pcm_tap_core_with_chime(false);
            let t_start = Instant::now();
            core.resume_quack_listening_from(t_start, true);
            core.duplex.set_uplink_unmute_for_test(None);
            let confirm_t = t_start + Duration::from_secs(7);
            for (i, chunk) in active_chunks.iter().enumerate() {
                core.on_mic_at(
                    CaptureFrame {
                        index: i as u64,
                        level: audio::Level::of(chunk),
                        samples: chunk.to_vec().into(),
                    },
                    false,
                    confirm_t + Duration::from_millis(20 * i as u64),
                );
                if core.duplex.is_followup_speech_confirmed() {
                    break;
                }
            }
            assert!(core.duplex.is_followup_speech_confirmed());
            let first_deadline = core.duplex.listen_deadline().unwrap();
            // Feed quiet frames past any short earshot hangover until trailing_nonspeech == 2 (< 5)
            // so qturn pause-hold can engage, then prove pause_held vetoes active-speech extension.
            let silence = vec![0i16; 320];
            for q in 0..16u64 {
                core.on_mic_at(
                    CaptureFrame {
                        index: 500 + q,
                        level: audio::Level::of(&silence),
                        samples: silence.clone().into(),
                    },
                    false,
                    first_deadline - Duration::from_millis(340 - 20 * q),
                );
                if core.listening_gate.trailing_nonspeech_after_speech() == Some(2) {
                    break;
                }
            }
            assert_eq!(
                core.listening_gate.trailing_nonspeech_after_speech(),
                Some(2)
            );
            assert!(core.listening_gate.engage_qturn_pause_hold(700));
            assert!(core.listening_gate.is_pause_held());
            core.tick_at(first_deadline);
            assert_eq!(
                core.phase,
                Phase::Home,
                "pause-held follow-up must not extend via active-speech guard"
            );
        }
        {
            // (b) unconfirmed post-media follow-up with speech buffer must not extend.
            let (_dir, mut core, _voice) = spawn_pcm_tap_core_with_chime(false);
            let t_start = Instant::now();
            core.resume_quack_listening_from(t_start, true);
            core.duplex.set_uplink_unmute_for_test(None);
            for chunk in active_chunks.iter().take(40) {
                core.local_eos_grace.push_listening_frame(chunk);
            }
            let _ = core.listening_gate.mark_speech_seen(true);
            assert!(!core.duplex.is_followup_speech_confirmed());
            let deadline = core.duplex.listen_deadline().unwrap();
            core.tick_at(deadline);
            assert_eq!(
                core.phase,
                Phase::Home,
                "unconfirmed post-media follow-up must not extend via active-speech guard"
            );
        }
        {
            // (c) non-media follow-up (`media_origin == false`) does not use the post-media guard.
            let (_dir, mut core, _voice) = spawn_pcm_tap_core_with_chime(false);
            let t_start = Instant::now();
            core.resume_quack_listening_from(t_start, false);
            for chunk in active_chunks.iter().take(40) {
                core.local_eos_grace.push_listening_frame(chunk);
            }
            let _ = core.listening_gate.mark_speech_seen(true);
            let deadline = core.duplex.listen_deadline().unwrap();
            assert!(!core.duplex.is_media_origin_followup());
            core.tick_at(deadline);
            assert_eq!(
                core.phase,
                Phase::Home,
                "non-media follow-up must not extend via confirmed post-media guard"
            );
        }

        // 4. Natural intra-sentence pause within 2.5 s of the post-media deadline refunds
        //    LocalEosIdleGrace on speech resume so a second pause at the deadline still defers
        //    closing cleanly (bounded by deadline + LOCAL_EOS_IDLE_GRACE).
        {
            let (_dir, mut core, _voice) = spawn_pcm_tap_core_with_chime(false);
            let t_start = Instant::now();
            core.resume_quack_listening_from(t_start, true);
            core.duplex.set_uplink_unmute_for_test(None);

            let confirm_t = t_start + Duration::from_secs(7);
            let mut next_idx = 0u64;
            for chunk in &active_chunks {
                core.on_mic_at(
                    CaptureFrame {
                        index: next_idx,
                        level: audio::Level::of(chunk),
                        samples: chunk.to_vec().into(),
                    },
                    false,
                    confirm_t + Duration::from_millis(20 * next_idx),
                );
                next_idx += 1;
                if core.duplex.is_followup_speech_confirmed() {
                    break;
                }
            }
            assert!(core.duplex.is_followup_speech_confirmed());
            let first_deadline = core.duplex.listen_deadline().unwrap();
            let silence = vec![0i16; 320];

            // First pause (~1.6 s before deadline, within 2.5 s): 10 silent frames arm the grace.
            let pause1_t = first_deadline - Duration::from_millis(1_600);
            for i in 0..10u64 {
                core.on_mic_at(
                    CaptureFrame {
                        index: 1_000 + i,
                        level: audio::Level::of(&silence),
                        samples: silence.clone().into(),
                    },
                    false,
                    pause1_t + Duration::from_millis(20 * i),
                );
            }
            assert!(
                core.local_eos_grace.is_spent_for(core.duplex.epoch()),
                "first pause within 2.5 s of deadline must arm LocalEosIdleGrace"
            );

            // User resumes speaking before deadline: post-media resume must refund the unused grace.
            let resume_t = first_deadline - Duration::from_millis(1_100);
            for (i, chunk) in active_chunks.iter().take(12).enumerate() {
                core.on_mic_at(
                    CaptureFrame {
                        index: 1_100 + i as u64,
                        level: audio::Level::of(chunk),
                        samples: chunk.to_vec().into(),
                    },
                    false,
                    resume_t + Duration::from_millis(20 * i as u64),
                );
            }
            assert!(
                !core.local_eos_grace.is_spent_for(core.duplex.epoch()),
                "resuming speech before deadline in post-media follow-up must refund LocalEosIdleGrace"
            );

            // Second pause / end-of-sentence right up to deadline: 10 silent frames re-arm grace.
            let pause2_t = first_deadline - Duration::from_millis(200);
            for i in 0..10u64 {
                core.on_mic_at(
                    CaptureFrame {
                        index: 1_200 + i,
                        level: audio::Level::of(&silence),
                        samples: silence.clone().into(),
                    },
                    false,
                    pause2_t + Duration::from_millis(20 * i),
                );
            }
            assert!(
                core.listening_gate
                    .trailing_nonspeech_after_speech()
                    .is_some_and(|n| n >= LOCAL_VAD_EOS_UNVOICED_FRAMES),
                "second pause must reach local VAD EOS before deadline"
            );
            assert!(
                core.local_eos_grace.is_spent_for(core.duplex.epoch()),
                "refunded grace must re-arm on the second pause near deadline"
            );

            core.tick_at(first_deadline);
            assert_eq!(
                core.phase,
                Phase::Listening,
                "tick_at(deadline) after refunded pause-resume-pause must stay Listening"
            );
            assert!(core.quack_voice.is_some());

            // Must still close cleanly within hard cap + LOCAL_EOS_IDLE_GRACE.
            core.tick_at(
                first_deadline + voice_guards::LOCAL_EOS_IDLE_GRACE + Duration::from_millis(1),
            );
            assert_eq!(
                core.phase,
                Phase::Home,
                "refunded grace must still close cleanly once LOCAL_EOS_IDLE_GRACE elapses"
            );
            assert!(core.quack_voice.is_none());
        }
    }

    #[cfg(feature = "qa")]
    #[test]
    fn side_talk_first_dismissal_tops_up_to_grace_floor_while_second_dismissal_does_not() {
        let (_dir, mut core, _voice) = spawn_pcm_tap_core_with_chime(false);
        let policy = core.duplex.policy();
        let remaining = Duration::from_millis(2_400);
        for media_origin in [false, true] {
            let length = if media_origin {
                policy.media_base
            } else {
                policy.conversation_base
            };
            let t0 = Instant::now();
            let now = t0 + (length - remaining);

            // First dismissal (`dismissals = 1`) with 2.4 s left tops up to SIDE_TALK_GRACE (4 s).
            core.resume_quack_listening_from(t0, media_origin);
            core.duplex.set_listen_window_for_test(t0, t0 + length);
            core.handle_at(CoreEvent::QuackVoiceThinking, now);
            assert_eq!(core.phase, Phase::Thinking);
            core.resume_window_after_side_talk_at(now, now, 1);
            assert_eq!(core.phase, Phase::Listening);
            assert_eq!(
                core.duplex.listen_deadline(),
                Some(now + SIDE_TALK_GRACE),
                "first dismissal with 2.4 s remaining must top up to 4 s grace (media_origin={media_origin})"
            );

            // Second dismissal (`dismissals = 2`) with 2.4 s left gets zero top-up.
            core.resume_quack_listening_from(t0, media_origin);
            core.duplex.set_listen_window_for_test(t0, t0 + length);
            core.handle_at(CoreEvent::QuackVoiceThinking, now);
            assert_eq!(core.phase, Phase::Thinking);
            core.resume_window_after_side_talk_at(now, now, 2);
            assert_eq!(core.phase, Phase::Listening);
            assert_eq!(
                core.duplex.listen_deadline(),
                Some(t0 + length),
                "second dismissal with 2.4 s remaining must keep original 2.4 s window (media_origin={media_origin})"
            );
        }
    }

    #[cfg(feature = "qa")]
    #[test]
    fn provisional_thinking_defers_while_voiced_and_flushes_on_silence_cap_sound_or_expiry() {
        let wav_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/e2e-okay-alfred-what-time.wav");
        let speech_samples: Vec<i16> = hound::WavReader::open(&wav_path)
            .unwrap()
            .samples::<i16>()
            .map(Result::unwrap)
            .collect();
        // 15 consecutive loud voiced frames (-8.7..-20.0 dBFS); 8 frames = 2560 samples = 10 * 256
        // aligns cleanly with earshot's 256-sample inference step so subsequent silence frames
        // immediately report `last_chunk_voiced() == false`.
        let loud_chunks: Vec<&[i16]> = speech_samples[334 * 320..349 * 320]
            .chunks_exact(320)
            .collect();
        assert_eq!(loud_chunks.len(), 15);
        let silence = vec![0i16; 320];

        let feed_voiced_aligned = |core: &mut Core, base_t: Instant, start_idx: u64| {
            for i in 0..8usize {
                let chunk = loud_chunks[i];
                core.handle_at(
                    CoreEvent::MicFrame {
                        frame: CaptureFrame {
                            index: start_idx + i as u64,
                            level: audio::Level::of(chunk),
                            samples: chunk.to_vec().into(),
                        },
                        wake_preroll: false,
                    },
                    base_t + Duration::from_millis(20 * i as u64),
                );
            }
            assert!(
                core.vad.last_chunk_voiced(),
                "8 loud voiced frames must leave local VAD voiced"
            );
        };

        // 1. Deferral while voiced captures barge_in_vad_epoch immediately, holds Listening across
        //    4 unvoiced frames, and transitions to Thinking on the 5th unvoiced frame.
        {
            let (_dir, mut core, voice) = spawn_pcm_tap_core_with_chime(false);
            let _ = voice
                .tx
                .send(quack_agent::voice::VoiceEvent::InputSpeechEnded);
            let wait_dl = Instant::now() + Duration::from_secs(2);
            while Instant::now() < wait_dl
                && core
                    .quack_voice
                    .as_ref()
                    .unwrap()
                    .current_barge_in_vad_epoch()
                    == 0
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            let expected_epoch = core
                .quack_voice
                .as_ref()
                .unwrap()
                .current_barge_in_vad_epoch();
            assert_ne!(expected_epoch, 0);
            core.barge_in_vad_epoch = 0;

            let t0 = Instant::now();
            feed_voiced_aligned(&mut core, t0, 0);
            let t_think = t0 + Duration::from_millis(160);
            core.handle_at(CoreEvent::QuackVoiceThinking, t_think);
            assert_eq!(core.phase, Phase::Listening);
            assert!(core.pending_thinking.is_some());
            assert_eq!(
                core.barge_in_vad_epoch, expected_epoch,
                "deferred QuackVoiceThinking must capture barge_in_vad_epoch immediately"
            );

            for i in 1..=4u64 {
                core.handle_at(
                    CoreEvent::MicFrame {
                        frame: CaptureFrame {
                            index: 100 + i,
                            level: audio::Level::of(&silence),
                            samples: silence.clone().into(),
                        },
                        wake_preroll: false,
                    },
                    t_think + Duration::from_millis(20 * i),
                );
                assert_eq!(
                    core.phase,
                    Phase::Listening,
                    "must remain Listening after {i} unvoiced frames"
                );
                assert!(core.pending_thinking.is_some());
            }

            core.handle_at(
                CoreEvent::MicFrame {
                    frame: CaptureFrame {
                        index: 105,
                        level: audio::Level::of(&silence),
                        samples: silence.clone().into(),
                    },
                    wake_preroll: false,
                },
                t_think + Duration::from_millis(100),
            );
            assert_eq!(
                core.phase,
                Phase::Thinking,
                "must transition to Thinking on the 5th unvoiced frame"
            );
            assert!(core.pending_thinking.is_none());
        }

        // 2. Constant voiced audio caps deferral strictly at 600 ms (both via mic frames and via
        //    tick_at), and a second QuackVoiceThinking forces immediate transition.
        {
            let (_dir, mut core, _voice) = spawn_pcm_tap_core_with_chime(false);
            let t0 = Instant::now();
            feed_voiced_aligned(&mut core, t0, 0);
            let t_think = t0 + Duration::from_millis(160);
            core.handle_at(CoreEvent::QuackVoiceThinking, t_think);
            assert_eq!(core.phase, Phase::Listening);
            assert!(core.pending_thinking.is_some());

            // 29 voiced frames (20..=580 ms) stay below the 600 ms cap and remain Listening.
            for step in 1..=29u64 {
                let chunk = loud_chunks[(step as usize) % loud_chunks.len()];
                core.handle_at(
                    CoreEvent::MicFrame {
                        frame: CaptureFrame {
                            index: 200 + step,
                            level: audio::Level::of(chunk),
                            samples: chunk.to_vec().into(),
                        },
                        wake_preroll: false,
                    },
                    t_think + Duration::from_millis(20 * step),
                );
                assert_eq!(core.phase, Phase::Listening, "at {} ms", 20 * step);
                assert!(core.pending_thinking.is_some());
            }

            // 30th voiced frame at exactly 600 ms hits PENDING_THINKING_CAP -> Thinking.
            let chunk = loud_chunks[0];
            core.handle_at(
                CoreEvent::MicFrame {
                    frame: CaptureFrame {
                        index: 230,
                        level: audio::Level::of(chunk),
                        samples: chunk.to_vec().into(),
                    },
                    wake_preroll: false,
                },
                t_think + PENDING_THINKING_CAP,
            );
            assert_eq!(
                core.phase,
                Phase::Thinking,
                "constant voiced audio must flush to Thinking at 600 ms cap"
            );
            assert!(core.pending_thinking.is_none());
        }

        // 2b. Second QuackVoiceThinking while deferred forces immediate Thinking transition.
        {
            let (_dir, mut core, _voice) = spawn_pcm_tap_core_with_chime(false);
            let t0 = Instant::now();
            feed_voiced_aligned(&mut core, t0, 0);
            let t_think = t0 + Duration::from_millis(160);
            core.handle_at(CoreEvent::QuackVoiceThinking, t_think);
            assert_eq!(core.phase, Phase::Listening);
            assert!(core.pending_thinking.is_some());
            core.handle_at(
                CoreEvent::QuackVoiceThinking,
                t_think + Duration::from_millis(20),
            );
            assert_eq!(core.phase, Phase::Thinking);
            assert!(core.pending_thinking.is_none());
        }

        // 2c. Cap fires via tick_at at 600 ms even when no additional mic frames arrive.
        {
            let (_dir, mut core, _voice) = spawn_pcm_tap_core_with_chime(false);
            let t0 = Instant::now();
            feed_voiced_aligned(&mut core, t0, 0);
            let t_think = t0 + Duration::from_millis(160);
            core.handle_at(CoreEvent::QuackVoiceThinking, t_think);
            assert_eq!(core.phase, Phase::Listening);
            core.tick_at(t_think + Duration::from_millis(599));
            assert_eq!(core.phase, Phase::Listening);
            assert!(core.pending_thinking.is_some());
            core.tick_at(t_think + PENDING_THINKING_CAP);
            assert_eq!(core.phase, Phase::Thinking);
            assert!(core.pending_thinking.is_none());
        }

        // 3. QuackVoiceSpeechResumed while pending_thinking cancels it, stays Listening, and
        //    counts as user activity (sliding the listen deadline forward).
        {
            let (_dir, mut core, _voice) = spawn_pcm_tap_core_with_chime(false);
            let t0 = Instant::now();
            core.duplex
                .set_listen_window_for_test(t0, t0 + Duration::from_secs(12));
            core.duplex.set_no_speech_deadline_for_test(None);
            let t_speak = t0 + Duration::from_secs(5);
            feed_voiced_aligned(&mut core, t_speak, 0);
            let before_deadline = core.duplex.listen_deadline().unwrap();

            let t_think = t_speak + Duration::from_millis(160);
            core.handle_at(CoreEvent::QuackVoiceThinking, t_think);
            assert_eq!(core.phase, Phase::Listening);
            assert!(core.pending_thinking.is_some());

            let t_resume = t_think + Duration::from_millis(80);
            core.handle_at(CoreEvent::QuackVoiceSpeechResumed, t_resume);
            assert_eq!(core.phase, Phase::Listening);
            assert!(core.pending_thinking.is_none());
            assert!(
                core.duplex.listen_deadline().unwrap() > before_deadline,
                "QuackVoiceSpeechResumed cancelling pending_thinking must count as user activity"
            );
            assert!(core.listening_gate.is_speech_seen());
        }

        // 4. QuackSoundStarted while pending_thinking flushes first and ends cleanly in Speaking.
        {
            let (_dir, mut core, _voice) = spawn_pcm_tap_core_with_chime(false);
            let t0 = Instant::now();
            feed_voiced_aligned(&mut core, t0, 0);
            let t_think = t0 + Duration::from_millis(160);
            core.handle_at(CoreEvent::QuackVoiceThinking, t_think);
            assert_eq!(core.phase, Phase::Listening);
            assert!(core.pending_thinking.is_some());

            core.handle_at(
                CoreEvent::QuackSoundStarted(SourceId(88)),
                t_think + Duration::from_millis(40),
            );
            assert_eq!(
                core.phase,
                Phase::Speaking,
                "QuackSoundStarted while pending_thinking must flush to Thinking then project Speaking"
            );
            assert!(core.pending_thinking.is_none());
            assert!(core.duplex.is_media_playing());
            assert_eq!(core.duplex.active_sound(), Some(SourceId(88)));
            assert_eq!(core.d.mic.mode(), MicMode::Wake);
        }

        // 5. Listen expiry in tick_at while pending_thinking flushes into Thinking instead of
        //    closing the live session idle.
        {
            let (_dir, mut core, _voice) = spawn_pcm_tap_core_with_chime(false);
            let t0 = Instant::now();
            let expiry = t0 + Duration::from_secs(12);
            core.duplex.set_listen_window_for_test(t0, expiry);
            core.duplex.set_no_speech_deadline_for_test(None);
            let t_speak = expiry - Duration::from_millis(360);
            feed_voiced_aligned(&mut core, t_speak, 0);
            let t_think = t_speak + Duration::from_millis(160);
            core.handle_at(CoreEvent::QuackVoiceThinking, t_think);
            assert_eq!(core.phase, Phase::Listening);
            assert!(core.pending_thinking.is_some());

            // Only 200 ms after t_think (< 600 ms cap), but listen window expires -> must flush
            // into Thinking rather than closing idle.
            core.tick_at(expiry);
            assert_eq!(
                core.phase,
                Phase::Thinking,
                "listen expiry while pending_thinking must flush into Thinking instead of going idle"
            );
            assert!(core.pending_thinking.is_none());
            assert!(core.quack_voice.is_some());
        }

        // 6. Unconfirmed follow-up path in on_mic_at also steps pending_thinking and flushes
        //    after 5 unvoiced frames without getting stuck.
        {
            let (_dir, mut core, _voice) = spawn_pcm_tap_core_with_chime(false);
            let t0 = Instant::now();
            core.resume_quack_listening_from(t0, true);
            core.duplex.set_uplink_unmute_for_test(None);
            // Feed 4 loud frames (80 ms, below post-media confirmation) to make VAD voiced while
            // remaining in `unconfirmed_followup`.
            for i in 0..4usize {
                let chunk = loud_chunks[i];
                core.on_mic_at(
                    CaptureFrame {
                        index: i as u64,
                        level: audio::Level::of(chunk),
                        samples: chunk.to_vec().into(),
                    },
                    false,
                    t0 + Duration::from_millis(20 * i as u64),
                );
            }
            assert!(!core.duplex.is_followup_speech_confirmed());
            if !core.vad.last_chunk_voiced() {
                for i in 4..8usize {
                    let chunk = loud_chunks[i];
                    core.on_mic_at(
                        CaptureFrame {
                            index: i as u64,
                            level: audio::Level::of(chunk),
                            samples: chunk.to_vec().into(),
                        },
                        false,
                        t0 + Duration::from_millis(20 * i as u64),
                    );
                }
            }
            assert!(core.vad.last_chunk_voiced());
            let t_think = t0 + Duration::from_millis(200);
            core.handle_at(CoreEvent::QuackVoiceThinking, t_think);
            assert_eq!(core.phase, Phase::Listening);
            assert!(core.pending_thinking.is_some());
            for i in 0..5usize {
                core.on_mic_at(
                    CaptureFrame {
                        index: 100 + i as u64,
                        level: audio::Level::of(&silence),
                        samples: silence.clone().into(),
                    },
                    false,
                    t_think + Duration::from_millis(20 * (i as u64 + 1)),
                );
            }
            assert_eq!(
                core.phase,
                Phase::Thinking,
                "unconfirmed follow-up must step and flush pending_thinking after 5 unvoiced frames"
            );
            assert!(core.pending_thinking.is_none());
        }

        // 7. Live Core::run loop enforces PENDING_THINKING_CAP between one-second housekeeping
        //    ticks even when no mic or UI events arrive.
        {
            let (_dir, mut core, _voice) = spawn_pcm_tap_core_with_chime(false);
            let t0 = Instant::now();
            feed_voiced_aligned(&mut core, t0, 0);
            core.handle(CoreEvent::QuackVoiceThinking);
            assert_eq!(core.phase, Phase::Listening);
            core.pending_thinking.as_mut().unwrap().started_at =
                Instant::now() - Duration::from_millis(520);
            let (ui_tx, ui_rx) = std::sync::mpsc::channel();
            core.d.ui = ui_tx;
            let (tx, rx) = std::sync::mpsc::channel();
            let watcher = std::thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_millis(450);
                let mut saw_thinking = false;
                while Instant::now() < deadline {
                    let rem = deadline.saturating_duration_since(Instant::now());
                    match ui_rx.recv_timeout(rem) {
                        Ok(UiCommand::View(Phase::Thinking)) => {
                            saw_thinking = true;
                            break;
                        }
                        Ok(_) => {}
                        Err(_) => break,
                    }
                }
                let _ = tx.send(CoreEvent::Quit);
                saw_thinking
            });
            let summary = core.run(rx);
            assert!(
                watcher.join().unwrap(),
                "Core::run must wake on PENDING_THINKING_CAP and emit Phase::Thinking before the 1 s tick"
            );
            assert!(summary.phases.contains(&Phase::Thinking));
        }
    }
}
