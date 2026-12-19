// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! Keep one recovered tool result through a muted direct response and its close.
//! The loopback peer controls the order of the native handoff, receipt, captions
//! and synthetic Opus. Only the pump can produce the final completion.

use super::*;
use VoiceEvent::*;

const MUTED: &str = r#"{"type":"session.output_transcript.delta","delta":"One moment."}"#;
const MUTED_CLOSE: &str =
    r#"{"type":"turn.done","turn":{"role":"assistant","transcript":"One moment."}}"#;
const CLOSE: &str = r#"{"type":"turn.done","turn":{"role":"assistant"}}"#;
const BARRIER: &str = r#"{"type":"turn.done","turn":{"role":"user"}}"#;
const CAT: &str = r#"{"type":"output_transcript.added","item":{"text":"Here's a cat."}}"#;
const TREE: &str = r#"{"type":"session.input_transcript.delta","delta":"Tree"}"#;
const TREE_FINAL: &str = r#"{"type":"turn.done","turn":{"role":"user","transcript":"Tree"}}"#;
const LEAF: &str = r#"{"type":"session.output_transcript.delta","delta":"Leaf!"}"#;

enum Request {
    Sound,
    Timer,
}

enum Handoff {
    BeforeReceipt,
    AfterReceipt,
    Absent,
    OnDevice,
    OnDeviceAfterInterrupt,
}

struct Peer {
    session: OpenAiCodexLiveSession,
    wire: mpsc::Sender<Vec<&'static str>>,
    context: mpsc::Receiver<Value>,
    audio: mpsc::Sender<()>,
}

impl Peer {
    async fn next(&self) -> VoiceEvent {
        next_loopback_event(&self.session).await
    }

    async fn expect_no_output_on_packet(&self) {
        self.audio.send(()).await.unwrap();
        let event = self.session.next_event(Duration::from_millis(100)).await;
        assert!(event.is_err(), "Opus escaped before the user final");
    }

    // The empty user final is ordered behind every data frame in the batch.
    async fn barrier(&self, mut frames: Vec<&'static str>) {
        frames.push(BARRIER);
        self.wire.send(frames).await.unwrap();
        let event = self.next().await;
        assert!(
            matches!(event, InputTranscriptComplete(None)),
            "unexpected event before barrier: {event:?}"
        );
    }

    async fn recover(request: Request, handoff: Handoff) -> Self {
        let (tool, delta, user, native, expected, receipt, speech) = match request {
            Request::Sound => (
                ToolDefinition::new("sounds").with_parameters(json!({
                    "type":"object","properties":{
                        "action":{"type":"string"},"subject":{"type":"string"},"lang":{"type":"string"}
                    }
                })),
                r#"{"type":"session.input_transcript.delta","delta":"Play a"}"#,
                r#"{"type":"turn.done","turn":{"role":"user","transcript":"Play a cat sound."}}"#,
                r#"{"type":"delegation.created","delegation":{"id":"native","request":"Play a cat sound."}}"#,
                json!({"action":"play","subject":"cat","lang":"en"}),
                json!({"status":"playing","presentation":{"playing":true,"presentation_id":1,"title":"Cat"}}),
                "Here's a cat.",
            ),
            Request::Timer => (
                ToolDefinition::new("timer").with_parameters(json!({
                    "type":"object","properties":{
                        "action":{"type":"string","enum":["set"]},"duration_secs":{"type":"integer"}
                    }
                })),
                r#"{"type":"session.input_transcript.delta","delta":"Set a timer"}"#,
                r#"{"type":"turn.done","turn":{"role":"user","transcript":"Set a timer for five minutes."}}"#,
                r#"{"type":"session.delegation.created","delegation":{"id":"native","request":"Set a timer for five minutes."}}"#,
                json!({"action":"set","duration_secs":300}),
                json!({"timer":{"id":"timer-1","duration_secs":300}}),
                "Timer set for 5 minutes.",
            ),
        };
        let tool_name = tool.name.clone();
        let interrupted = matches!(handoff, Handoff::OnDeviceAfterInterrupt);
        let on_device = interrupted || matches!(handoff, Handoff::OnDevice);
        let (session, wire, context, audio) =
            codex_channel_with_prompts("offline".into(), vec![tool], on_device).await;
        let mut peer = Self {
            session,
            wire,
            context,
            audio,
        };
        assert!(matches!(peer.next().await, SessionReady));
        if interrupted {
            peer.wire.send(vec![MUTED]).await.unwrap();
            assert!(matches!(peer.next().await, OutputTranscript(_)));
            peer.audio.send(()).await.unwrap();
            assert!(matches!(peer.next().await, AudioPcm24k(_)));
            peer.session.interrupt().await.unwrap();
            peer.audio.send(()).await.unwrap();
            peer.wire.send(vec![delta, user]).await.unwrap();
        } else {
            peer.wire.send(vec![delta, MUTED, user]).await.unwrap();
        }
        assert!(matches!(peer.next().await, InputTranscript(_)));
        assert!(matches!(peer.next().await, InputSpeechEnded));
        assert!(matches!(
            peer.next().await,
            InputTranscriptComplete(Some(_))
        ));
        let ToolCall {
            call_id,
            name,
            arguments,
        } = peer.next().await
        else {
            panic!("expected one recovered call");
        };
        assert_eq!(name, tool_name);
        assert_eq!(arguments, expected);
        if matches!(handoff, Handoff::BeforeReceipt) {
            peer.barrier(vec![native]).await;
        }
        peer.session
            .send_tool_response(&call_id, &name, receipt)
            .await
            .unwrap();
        if on_device {
            // The remote assistant is still open and will send no fresh audio.
            // A matching native handoff and its close must not reapply the tool.
            assert!(matches!(peer.next().await, OutputTranscript(t) if t == speech));
            assert!(matches!(peer.next().await, AudioPcm24k(data) if data.len() > 12000));
            assert!(matches!(peer.next().await, TurnComplete));
            if interrupted {
                // The next user turn can race the interrupted answer's close.
                peer.barrier(vec![native]).await;
            } else {
                peer.barrier(vec![native, MUTED_CLOSE, CAT, CLOSE]).await;
            }
            assert_eq!(peer.session.device_prompt_count(), 1);
            let local = next_context(&mut peer.context).await;
            assert_eq!(local["channel"], "commentary");
            assert_eq!(local["type"], "session.context.append");
            assert!(
                local["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .contains(speech)
            );
            let ack = next_context(&mut peer.context).await;
            assert_eq!(ack["type"], "delegation.context.append");
            assert_eq!(ack["channel"], "commentary");
            assert_eq!(ack["content"], local["content"]);
            peer.session.send_silent_context("done").await.unwrap();
            assert_eq!(
                next_context(&mut peer.context).await["content"][0]["text"],
                "done"
            );
            return peer;
        }
        // The command FIFO proves the pump consumed the receipt and is still
        // waiting for the muted close before sending any speakable text.
        peer.session.send_silent_context("settled").await.unwrap();
        assert_eq!(
            next_context(&mut peer.context).await["channel"],
            "commentary"
        );
        if matches!(handoff, Handoff::AfterReceipt) {
            peer.barrier(vec![native]).await;
        }
        peer.wire.send(vec![MUTED_CLOSE]).await.unwrap();
        let frame = next_context(&mut peer.context).await;
        assert_eq!(frame["channel"], "speakable");
        assert_eq!(frame["content"][0]["text"], speech);
        if matches!(handoff, Handoff::Absent) {
            assert_eq!(frame["type"], "session.context.append");
        } else {
            assert_eq!(frame["type"], "delegation.context.append");
            assert_eq!(frame["delegation_item_id"], "native");
        }
        peer
    }

    async fn finish(mut self) {
        // A click, digital silence, or just a caption cannot stand in for a reply.
        // The peer emits one 20 ms tone packet for each request.
        for _ in 0..3 {
            self.audio.send(()).await.unwrap();
            let event = self.next().await;
            let AudioPcm24k(bytes) = event else {
                panic!("expected fresh Opus before completion, got {event:?}");
            };
            assert_eq!(bytes.len(), 480 * 2);
            let active = bytes
                .chunks_exact(2)
                .filter(|s| i16::from_le_bytes([s[0], s[1]]).unsigned_abs() > 130)
                .count();
            assert!(
                active >= 48,
                "the reply packet had only {active} active samples"
            );
        }
        assert!(matches!(self.next().await, TurnComplete));
        self.barrier(vec![MUTED, CLOSE]).await;
        self.session.send_silent_context("finished").await.unwrap();
        assert_eq!(
            next_context(&mut self.context).await["channel"],
            "commentary"
        );
        self.session.close().await.unwrap();
    }
}

#[tokio::test]
async fn loopback_native_handoff_claims_queued_recovery_without_repeating_the_tool() {
    for request in [Request::Sound, Request::Timer] {
        let peer = Peer::recover(request, Handoff::AfterReceipt).await;
        peer.barrier(vec![CLOSE]).await;
        peer.finish().await;
    }
}

#[tokio::test]
async fn loopback_recovered_timer_waits_for_first_opus_beyond_the_normal_drain() {
    let peer = Peer::recover(Request::Timer, Handoff::Absent).await;
    peer.barrier(vec![CLOSE]).await;
    // The data channel closed the new response before its first RTP packet.
    // This delay exceeds the normal 250 ms drain for an already audible answer.
    tokio::time::sleep(Duration::from_millis(350)).await;
    peer.finish().await;
}

#[tokio::test]
async fn loopback_interrupt_after_early_close_blocks_delayed_and_streaming_opus() {
    for (started, repeat) in [(false, false), (false, true), (true, true)] {
        let peer = Peer::recover(Request::Timer, Handoff::Absent).await;
        peer.barrier(vec![CLOSE]).await;
        if started {
            peer.audio.send(()).await.unwrap();
            assert!(matches!(peer.next().await, AudioPcm24k(_)));
        }
        peer.session.interrupt().await.unwrap();
        if repeat {
            peer.barrier(vec![]).await;
            peer.session.interrupt().await.unwrap();
        }
        peer.wire.send(vec![TREE]).await.unwrap();
        assert!(matches!(peer.next().await, InputTranscript(t) if t == "Tree"));
        peer.expect_no_output_on_packet().await;
        peer.wire.send(vec![MUTED, TREE_FINAL]).await.unwrap();
        assert!(matches!(peer.next().await, InputSpeechEnded));
        assert!(matches!(peer.next().await, InputTranscriptComplete(Some(t)) if t == "Tree"));
        tokio::time::sleep(INTERRUPTED_AUDIO_QUIET).await;
        peer.wire.send(vec![LEAF, CLOSE]).await.unwrap();
        assert!(matches!(peer.next().await, OutputTranscript(t) if t == "Leaf!"));
        peer.finish().await;
    }
}

#[tokio::test]
async fn loopback_interrupt_after_normal_speakable_close_allows_short_reply() {
    let peer = Peer::recover(Request::Timer, Handoff::Absent).await;
    peer.audio.send(()).await.unwrap();
    assert!(matches!(peer.next().await, AudioPcm24k(_)));
    peer.barrier(vec![CLOSE]).await;
    peer.session.interrupt().await.unwrap();
    peer.wire
        .send(vec![TREE, LEAF, TREE_FINAL, CLOSE])
        .await
        .unwrap();
    assert!(matches!(peer.next().await, InputTranscript(t) if t == "Tree"));
    assert!(matches!(peer.next().await, OutputTranscript(t) if t == "Leaf!"));
    assert!(matches!(peer.next().await, InputSpeechEnded));
    assert!(matches!(peer.next().await, InputTranscriptComplete(Some(t)) if t == "Tree"));
    peer.finish().await;
}

#[tokio::test]
async fn loopback_interrupt_close_after_device_prompt_allows_early_direct_reply() {
    for (request, frames) in [
        // No peer close for the local prompt. Only the interrupted answer
        // closes, just before or just after the following user's first word.
        (Request::Timer, vec![MUTED_CLOSE, CAT, TREE, LEAF]),
        (Request::Sound, vec![TREE, MUTED_CLOSE, LEAF]),
    ] {
        let peer = Peer::recover(request, Handoff::OnDeviceAfterInterrupt).await;
        peer.wire.send(frames).await.unwrap();
        assert!(matches!(peer.next().await, InputTranscript(t) if t == "Tree"));
        peer.expect_no_output_on_packet().await;
        peer.wire.send(vec![CLOSE, TREE_FINAL]).await.unwrap();
        assert!(matches!(peer.next().await, InputSpeechEnded));
        assert!(matches!(peer.next().await, InputTranscriptComplete(Some(t)) if t == "Tree"));
        let reply = peer
            .session
            .next_event(INTERRUPTED_AUDIO_QUIET)
            .await
            .unwrap();
        assert!(matches!(reply, Some(OutputTranscript(t)) if t == "Leaf!"));
        assert!(matches!(peer.next().await, AudioPcm24k(pcm) if pcm.len() == 960));
        assert!(matches!(peer.next().await, TurnComplete));
        assert_eq!(peer.session.device_prompt_count(), 1);
        peer.session.close().await.unwrap();
    }
}

#[tokio::test]
async fn loopback_recovered_sound_late_caption_does_not_require_another_close() {
    let peer = Peer::recover(Request::Sound, Handoff::BeforeReceipt).await;
    peer.wire.send(vec![CLOSE, CAT]).await.unwrap();
    assert!(matches!(peer.next().await, OutputTranscript(t) if t == "Here's a cat."));
    peer.finish().await;
}

#[tokio::test]
async fn loopback_recovered_timer_uses_the_fresh_final_caption_once_before_rtp() {
    let peer = Peer::recover(Request::Timer, Handoff::BeforeReceipt).await;
    peer.wire
        .send(vec![
            r#"{"type":"turn.done","turn":{"role":"assistant","transcript":"Timer set for 5 minutes."}}"#,
        ])
        .await
        .unwrap();
    assert!(matches!(peer.next().await, OutputTranscript(t) if t == "Timer set for 5 minutes."));
    peer.finish().await;
}

#[tokio::test]
async fn user_final_cannot_repeat_the_already_streamed_reply() {
    let (session, wire, _, _) = codex_data_channel("offline".into(), vec![]).await;
    assert!(matches!(next_loopback_event(&session).await, SessionReady));
    macro_rules! direct {
        ($user:literal, $answer:literal) => {
            (
                vec![
                    concat!(
                        r#"{"type":"session.input_transcript.delta","delta":""#,
                        $user,
                        r#""}"#
                    ),
                    concat!(
                        r#"{"type":"session.output_transcript.delta","delta":""#,
                        $answer,
                        r#""}"#
                    ),
                    concat!(
                        r#"{"type":"turn.done","turn":{"role":"user","transcript":""#,
                        $user,
                        r#""}}"#
                    ),
                    concat!(
                        r#"{"type":"turn.done","turn":{"role":"assistant","transcript":""#,
                        $answer,
                        r#""}}"#
                    ),
                ],
                $answer,
            )
        };
    }
    for (events, answer) in [
        direct!("Ready?", "Yes!"),
        direct!("מוכן?", "כן!"),
        direct!("Готов?", "Да!"),
    ] {
        wire.send(events).await.unwrap();
        let mut replies = Vec::new();
        loop {
            match next_loopback_event(&session).await {
                OutputTranscript(text) => replies.push(text),
                InputSpeechEnded | InputTranscript(_) | InputTranscriptComplete(_) => {}
                TurnComplete => break,
                _ => panic!("unexpected event on a direct reply"),
            }
        }
        assert_eq!(replies, [answer]);
    }
    session.close().await.unwrap();
}

#[tokio::test]
async fn delayed_word_inside_a_sealed_turn_cannot_become_a_fresh_action() {
    let (session, wire, _, _) = codex_data_channel("offline".into(), vec![]).await;
    assert!(matches!(next_loopback_event(&session).await, SessionReady));
    wire.send(vec![
        r#"{"type":"turn.done","turn":{"role":"user","transcript":"Again please.","start_ms":800,"end_ms":2000}}"#,
        r#"{"type":"session.input_transcript.delta","delta":" please.","start_ms":1600,"end_ms":1800}"#,
        r#"{"type":"session.input_transcript.delta","delta":"Actually","start_ms":2000,"end_ms":2200}"#,
    ]).await.unwrap();
    assert!(matches!(
        next_loopback_event(&session).await,
        InputSpeechEnded
    ));
    assert!(matches!(
        next_loopback_event(&session).await,
        InputTranscriptComplete(Some(_))
    ));
    assert!(matches!(next_loopback_event(&session).await, InputTranscript(t) if t=="Actually"));
    session.close().await.unwrap();
}

#[tokio::test]
async fn verified_prompts_speak_once_even_when_the_provider_never_speaks() {
    for request in [Request::Sound, Request::Timer] {
        let peer = Peer::recover(request, Handoff::OnDevice).await;
        peer.session.close().await.unwrap();
    }
}

#[tokio::test]
async fn completed_music_cannot_replay_when_the_provider_merges_a_following_pause() {
    let dir = tempfile::tempdir().unwrap();
    let (_, tools) = build_prod_facade_spike_config(dir.path()).unwrap();
    let (session, wire, mut context, _audio) =
        codex_channel_with_prompts("offline".into(), tools, true).await;
    assert!(matches!(next_loopback_event(&session).await, SessionReady));
    wire.send(vec![
        r#"{"type":"session.input_transcript.delta","delta":"Play Northern Skies by Maple Grove."}"#,
        r#"{"type":"session.delegation.created","delegation":{"id":"one","request":"Play Northern Skies by Maple Grove."}}"#,
    ]).await.unwrap();
    let mut actions = Vec::new();
    for turn in 0..2 {
        if turn == 1 {
            wire.send(vec![
                r#"{"type":"session.input_transcript.delta","delta":"Pause the music."}"#,
                r#"{"type":"turn.done","turn":{"role":"user","transcript":"Play Northern Skies by Maple Grove. Pause the music."}}"#,
                r#"{"type":"session.delegation.created","delegation":{"id":"two","request":"Play Northern Skies by Maple Grove."}}"#,
            ]).await.unwrap();
        }
        for _ in 0..10 {
            match next_loopback_event(&session).await {
                ToolCall {
                    call_id,
                    name,
                    arguments,
                } => {
                    assert_eq!(name, "music");
                    actions.push(arguments["action"].as_str().unwrap().to_string());
                    let ack = json!({"ok":true,"silent_ack":true,"status":"applied"});
                    session
                        .send_tool_response(&call_id, &name, ack)
                        .await
                        .unwrap();
                }
                TurnComplete => break,
                InputTranscriptComplete(Some(text)) if turn == 1 => {
                    assert_eq!(normalize_utterance_key(&text), "pause the music");
                }
                InputTranscript(_) | InputDelegated | InputSpeechEnded => {}
                _ => panic!("unrelated event during control"),
            }
        }
    }
    assert_eq!(actions, ["play", "pause"]);
    assert_eq!(next_context(&mut context).await["channel"], "commentary");
    session.close().await.unwrap();
}

#[tokio::test]
async fn streamed_sound_followup_and_matching_native_handoff_use_the_confirmed_take() {
    macro_rules! followup {
        ($value:literal, $lang:literal) => {
            (
                concat!(
                    r#"{"type":"session.input_transcript.delta","delta":""#,
                    $value,
                    r#""}"#
                ),
                concat!(
                    r#"{"type":"session.delegation.created","delegation":{"id":"next","request":""#,
                    $value,
                    r#""}}"#
                ),
                concat!(
                    r#"{"type":"session.delegation.created","delegation":{"id":"fresh","request":""#,
                    $value,
                    r#""}}"#
                ),
                $lang,
            )
        };
    }
    let dir = tempfile::tempdir().unwrap();
    let (_, tools) = build_prod_facade_spike_config(dir.path()).unwrap();
    for (delta, delegate, fresh, lang) in [
        followup!("The same duck, a different recording.", "en"),
        followup!("אותו ברווז, אבל הקלטה אחרת.", "he"),
        followup!("Та же утка, но другая запись.", "ru"),
        followup!("A different one.", "revised"),
    ] {
        let (session, wire, mut replies, _audio) =
            codex_channel_with_prompts("offline".into(), tools.clone(), true).await;
        let next = || next_loopback_event(&session);
        assert!(matches!(next().await, SessionReady));
        wire.send(vec![
            r#"{"type":"turn.done","turn":{"role":"user","transcript":"Play a duck sound."}}"#,
            r#"{"type":"session.delegation.created","delegation":{"id":"play","request":"Play a duck sound."}}"#,
        ]).await.unwrap();
        assert!(matches!(next().await, InputSpeechEnded));
        assert!(matches!(next().await, InputTranscriptComplete(Some(_))));
        let ToolCall {
            name,
            call_id,
            arguments,
        } = next().await
        else {
            panic!("initial sound")
        };
        assert_eq!(name, "sounds");
        assert_eq!(arguments["subject"], "duck");
        session
            .send_tool_response(
                &call_id,
                &name,
                json!({
                    "status":"playing", "reply_lang":"en",
                    "presentation":{"pack_id":"duck","title":"Duck","playing":true,"presentation_id":1}
                }),
            )
            .await
            .unwrap();
        assert!(matches!(next().await, OutputTranscript(_)));
        assert!(matches!(next().await, AudioPcm24k(_)));
        assert!(matches!(next().await, TurnComplete));
        assert_eq!(next_context(&mut replies).await["channel"], "commentary");
        let mut frames = vec![delta, delegate];
        if lang == "revised" {
            frames.push(r#"{"type":"turn.done","turn":{"role":"user","transcript":"What time is it?"}}"#);
        }
        wire.send(frames).await.unwrap();
        assert!(matches!(next().await, InputTranscript(_)));
        assert!(matches!(next().await, InputSpeechEnded));
        assert!(matches!(next().await, InputDelegated));
        if lang == "revised" {
            assert!(matches!(next().await, InputSpeechEnded));
            assert!(matches!(next().await, InputTranscriptComplete(Some(t)) if t == "What time is it?"));
            assert!(matches!(next().await, ToolCall { name, .. } if name=="clock_now"));
            assert_eq!(session.take_reasoning_activity().unwrap().requests, 0);
            session.close().await.unwrap();
            continue;
        }
        let ToolCall {
            name,
            call_id,
            arguments,
        } = next().await
        else {
            panic!("missing independently agreed sound follow-up {lang}");
        };
        assert_eq!(name, "sounds");
        assert_eq!(arguments, json!({"action":"different","lang":lang}));
        assert_eq!(session.take_reasoning_activity().unwrap().requests, 0);
        session
            .send_tool_response(
                &call_id,
                &name,
                json!({
                    "status":"playing", "reply_lang":lang,
                    "presentation":{"pack_id":"duck","title":"Duck","playing":true,"presentation_id":2}
                }),
            )
            .await
            .unwrap();
        assert!(matches!(next().await, OutputTranscript(_)));
        assert!(matches!(next().await, AudioPcm24k(_)));
        assert!(matches!(next().await, TurnComplete));
        assert_eq!(next_context(&mut replies).await["channel"], "commentary");
        // The provider repeats its handoff after playback. No new user words.
        wire.send(vec![delegate, BARRIER]).await.unwrap();
        let marker = next().await;
        assert!(
            matches!(marker, InputTranscriptComplete(None)),
            "{marker:?}"
        );
        // Hearing the same words again still authorizes another recording.
        wire.send(vec![delta, fresh]).await.unwrap();
        let mut event = next().await;
        while matches!(
            event,
            InputTranscript(_) | InputSpeechEnded | InputDelegated
        ) {
            event = next().await;
        }
        assert!(
            matches!(&event, ToolCall { name, arguments, .. }
                if name == "sounds" && arguments == &json!({"action":"different","lang":lang})),
            "{event:?}"
        );
        session.close().await.unwrap();
    }
}

#[tokio::test]
async fn local_readings_speak_once_without_waiting_for_remote_audio() {
    // The WebRTC peer never supplies speech. A successful turn must carry
    // the answer on the device and leave the channel open for the next one.
    let tools = vec![
        ToolDefinition::new("clock_now"),
        ToolDefinition::new("weather"),
    ];
    let (session, wire, mut replies, _audio) =
        codex_channel_with_prompts("offline".into(), tools, true).await;
    assert!(matches!(next_loopback_event(&session).await, SessionReady));
    macro_rules! ask {
        ($words:literal, $id:literal) => {
            vec![
                concat!(
                    r#"{"type":"session.input_transcript.delta","delta":""#,
                    $words,
                    r#""}"#
                ),
                concat!(
                    r#"{"type":"delegation.created","delegation":{"id":""#,
                    $id,
                    r#"","request":""#,
                    $words,
                    r#""}}"#
                ),
            ]
        };
    }
    let time = json!({"time_24h":"19:05"});
    let outside = json!({"available":true,"is_home":true,"temperature":-2.3,"unit":"°C"});
    let mut count = 0;
    for (frames, tool, data, text) in [
        (
            ask!("What time is it?", "a"),
            "clock_now",
            &time,
            "It's 19:05.",
        ),
        (
            ask!("כמה מעלות בחוץ?", "b"),
            "weather",
            &outside,
            "בחוץ -2°C.",
        ),
        (
            ask!("Который час?", "c"),
            "clock_now",
            &time,
            "Сейчас 19:05.",
        ),
        (
            ask!("How cold is it outside?", "d"),
            "weather",
            &outside,
            "It's -2°C.",
        ),
        (ask!("מה השעה?", "e"), "clock_now", &time, "השעה 19:05."),
        (
            ask!("Сколько градусов на улице?", "f"),
            "weather",
            &outside,
            "На улице -2°C.",
        ),
    ] {
        wire.send(frames).await.unwrap();
        assert!(matches!(
            next_loopback_event(&session).await,
            InputTranscript(_)
        ));
        assert!(matches!(
            next_loopback_event(&session).await,
            InputSpeechEnded
        ));
        assert!(matches!(
            next_loopback_event(&session).await,
            InputDelegated
        ));
        let ToolCall { call_id, name, .. } = next_loopback_event(&session).await else {
            panic!("missing lookup");
        };
        assert_eq!(name, tool);
        session
            .send_tool_response(&call_id, &name, data.clone())
            .await
            .unwrap();
        assert_eq!(next_context(&mut replies).await["channel"], "commentary");
        assert!(matches!(next_loopback_event(&session).await, OutputTranscript(t) if t == text));
        assert!(
            matches!(next_loopback_event(&session).await, AudioPcm24k(pcm)
            if pcm.chunks_exact(2).any(|p| i16::from_le_bytes([p[0], p[1]]).unsigned_abs() > 1024))
        );
        assert!(matches!(next_loopback_event(&session).await, TurnComplete));
        count += 1;
        assert_eq!(session.device_prompt_count(), count);
        assert_eq!(session.take_reasoning_activity().unwrap().requests, 0);
    }
    // A real reading without a matching recording still needs a spoken reply.
    wire.send(ask!("How hot is it outside?", "g"))
        .await
        .unwrap();
    for _ in 0..3 {
        next_loopback_event(&session).await;
    }
    let ToolCall { call_id, name, .. } = next_loopback_event(&session).await else {
        panic!("missing weather request");
    };
    session
        .send_tool_response(
            &call_id,
            &name,
            json!({
                "available":true,"is_home":true,"temperature":78,"unit":"°F"
            }),
        )
        .await
        .unwrap();
    let frame = next_context(&mut replies).await;
    assert_eq!(frame["channel"], "speakable");
    assert_eq!(frame["content"][0]["text"], "It's 78°F.");
    assert_eq!(session.device_prompt_count(), count);
    session.close().await.unwrap();
}

#[tokio::test]
async fn lookup_follows_the_speaker_through_corrections_and_late_handoffs() {
    let open = || {
        codex_channel_with_prompts(
            "offline".into(),
            vec![ToolDefinition::new("clock_now")],
            true,
        )
    };
    const CLOCK: &str =
        r#"{"type":"delegation.created","delegation":{"id":"one","request":"What's the time?"}}"#;
    const LONDON: &str =
        r#"{"type":"turn.done","turn":{"role":"user","transcript":"What's the time in London?"}}"#;

    // A shortened handoff must not erase a city from the recognized question.
    // Only the reasoning service could answer it. This peer has no such service.
    let (s, wire, _, _) = open().await;
    assert!(matches!(next_loopback_event(&s).await, SessionReady));
    wire.send(vec![LONDON, CLOCK]).await.unwrap();
    assert!(matches!(next_loopback_event(&s).await, InputSpeechEnded));
    assert!(matches!(
        next_loopback_event(&s).await,
        InputTranscriptComplete(_)
    ));
    assert!(matches!(next_loopback_event(&s).await, Error(_)));
    s.close().await.unwrap();

    // Reverse the order. A changed final must retire a pending lookup
    // even when no second call is proposed.
    let (s, wire, _, _) = open().await;
    assert!(matches!(next_loopback_event(&s).await, SessionReady));
    wire.send(vec![
        r#"{"type":"session.input_transcript.delta","delta":"What's the time?"}"#,
        MUTED,
        CLOCK,
    ])
    .await
    .unwrap();
    assert!(matches!(next_loopback_event(&s).await, InputTranscript(_)));
    assert!(matches!(next_loopback_event(&s).await, InputSpeechEnded));
    assert!(matches!(next_loopback_event(&s).await, InputDelegated));
    let ToolCall { call_id, name, .. } = next_loopback_event(&s).await else {
        panic!("expected the clock");
    };
    wire.send(vec![LONDON]).await.unwrap();
    assert!(matches!(next_loopback_event(&s).await, InputSpeechEnded));
    assert!(
        matches!(next_loopback_event(&s).await, InputTranscriptComplete(Some(t)) if t.ends_with("London?"))
    );
    s.send_tool_response(&call_id, &name, json!({"time_24h":"14:39"}))
        .await
        .unwrap();
    wire.send(vec![BARRIER]).await.unwrap();
    assert!(matches!(
        next_loopback_event(&s).await,
        InputTranscriptComplete(None)
    ));
    assert_eq!(s.device_prompt_count(), 0);
    s.close().await.unwrap();

    // With the same ordering a complete matching final can vouch for
    // a handoff that arrived partway through the last word.
    let (s, wire, mut replies, _) = open().await;
    assert!(matches!(next_loopback_event(&s).await, SessionReady));
    wire.send(vec![
        r#"{"type":"session.input_transcript.delta","delta":"What's the ti"}"#,
        CLOCK,
    ])
    .await
    .unwrap();
    assert!(matches!(next_loopback_event(&s).await, InputTranscript(_)));
    assert!(matches!(next_loopback_event(&s).await, InputSpeechEnded));
    assert!(matches!(next_loopback_event(&s).await, InputDelegated));
    let ToolCall { call_id, name, .. } = next_loopback_event(&s).await else {
        panic!("expected the clock");
    };
    const FINAL: &str =
        r#"{"type":"turn.done","turn":{"role":"user","transcript":"What's the time?"}}"#;
    wire.send(vec![FINAL]).await.unwrap();
    let event = next_loopback_event(&s).await;
    assert!(
        matches!(event, InputTranscriptComplete(Some(ref t)) if t == "What's the time?"),
        "{event:?}"
    );
    s.send_tool_response(&call_id, &name, json!({"time_24h":"14:39"}))
        .await
        .unwrap();
    assert_eq!(next_context(&mut replies).await["channel"], "commentary");
    assert!(matches!(next_loopback_event(&s).await, OutputTranscript(t) if t == "It's 14:39."));
    assert!(matches!(next_loopback_event(&s).await, AudioPcm24k(_)));
    assert!(matches!(next_loopback_event(&s).await, TurnComplete));
    s.close().await.unwrap();

    // A late translation after a recovered answer has no new speech.
    // Fresh words in the next turn must still be able to ask the same question.
    const QUESTION: &str =
        r#"{"type":"turn.done","turn":{"role":"user","transcript":"What time is it?"}}"#;
    for (question, label) in [
        (QUESTION, CLOCK),
        (
            QUESTION,
            r#"{"type":"delegation.created","delegation":{"id":"he","request":"מה השעה?"}}"#,
        ),
        (FINAL, CLOCK),
    ] {
        let (s, wire, mut replies, _) = open().await;
        assert!(matches!(next_loopback_event(&s).await, SessionReady));
        for _ in 0..2 {
            wire.send(vec![question, MUTED]).await.unwrap();
            assert!(matches!(next_loopback_event(&s).await, InputSpeechEnded));
            assert!(matches!(
                next_loopback_event(&s).await,
                InputTranscriptComplete(_)
            ));
            let event = next_loopback_event(&s).await;
            let ToolCall { call_id, name, .. } = event else {
                panic!("expected a fresh clock lookup for {question}, got {event:?}");
            };
            s.send_tool_response(&call_id, &name, json!({"time_24h":"14:39"}))
                .await
                .unwrap();
            assert!(matches!(next_loopback_event(&s).await, OutputTranscript(_)));
            assert!(matches!(next_loopback_event(&s).await, AudioPcm24k(_)));
            assert!(matches!(next_loopback_event(&s).await, TurnComplete));
            assert_eq!(next_context(&mut replies).await["channel"], "commentary");
            wire.send(vec![label, MUTED_CLOSE, BARRIER]).await.unwrap();
            let next = next_loopback_event(&s).await;
            assert!(
                matches!(next, InputTranscriptComplete(None)),
                "{label}: {next:?}"
            );
            assert_eq!(next_context(&mut replies).await["channel"], "commentary");
        }
        assert_eq!(s.device_prompt_count(), 2);
        s.close().await.unwrap();
    }
}

pub(super) async fn confirmed_pause(s: &OpenAiCodexLiveSession) {
    s.commit_audio_guarded(Arc::new(|enqueue| {
        enqueue()?;
        Ok(true)
    }))
    .await
    .unwrap();
}

#[tokio::test]
async fn local_endpoint_answers_only_a_settled_reading_once() {
    let tools = vec![
        ToolDefinition::new("clock_now"),
        ToolDefinition::new("weather"),
    ];
    let (s, wire, mut context, _) = codex_channel_with_prompts("offline".into(), tools, true).await;
    let next = || next_loopback_event(&s);
    assert!(matches!(next().await, SessionReady));
    for (words, tool, result, caption, late, handoff) in [
        (
            r#"{"type":"session.input_transcript.delta","delta":"What time is it?"}"#,
            "clock_now",
            json!({"time_24h":"12:00"}),
            "It's 12:00.",
            r#"{"type":"turn.done","turn":{"role":"user","transcript":"What time is it?"}}"#,
            r#"{"type":"delegation.created","delegation":{"id":"a","request":"What's the time?"}}"#,
        ),
        (
            r#"{"type":"session.input_transcript.delta","delta":"כמה מעלות בחוץ?"}"#,
            "weather",
            json!({"is_home":true,"available":true,"temperature":24,"unit":"°C"}),
            "בחוץ 24°C.",
            r#"{"type":"turn.done","turn":{"role":"user","transcript":"כמה מעלות בחוץ?"}}"#,
            r#"{"type":"delegation.created","delegation":{"id":"b","request":"מה הטמפרטורה?"}}"#,
        ),
        (
            r#"{"type":"session.input_transcript.delta","delta":"Который час?"}"#,
            "clock_now",
            json!({"time_24h":"12:00"}),
            "Сейчас 12:00.",
            r#"{"type":"turn.done","turn":{"role":"user","transcript":"Который час?"}}"#,
            r#"{"type":"delegation.created","delegation":{"id":"c","request":"Сколько времени?"}}"#,
        ),
    ] {
        wire.send(vec![words]).await.unwrap();
        assert!(matches!(next().await, InputTranscript(_)));
        // No final transcript or delegation until the verified answer has finished.
        confirmed_pause(&s).await;
        let first = s.next_event(Duration::from_millis(1200)).await;
        assert!(
            matches!(first, Ok(Some(InputLocalLookup))),
            "expected a local reading for {caption}: {first:?}"
        );
        let ToolCall { call_id, name, .. } = next().await else {
            panic!("missing reading");
        };
        assert_eq!(name, tool);
        s.send_tool_response(&call_id, &name, result).await.unwrap();
        assert!(matches!(next().await, OutputTranscript(t) if t == caption));
        assert!(matches!(next().await, AudioPcm24k(pcm) if pcm.len() > 2400));
        assert!(matches!(next().await, TurnComplete));
        assert_eq!(next_context(&mut context).await["channel"], "commentary");
        // A retry of that late handoff must stay silent too.
        wire.send(vec![late, handoff, MUTED_CLOSE, handoff, BARRIER])
            .await
            .unwrap();
        let barrier = next().await;
        assert!(
            matches!(barrier, InputTranscriptComplete(None)),
            "{barrier:?}"
        );
        assert_eq!(next_context(&mut context).await["channel"], "commentary");
    }
    assert_eq!(s.device_prompt_count(), 3);
    assert_eq!(s.take_reasoning_activity().unwrap().requests, 0);
    s.close().await.unwrap();
}

#[tokio::test]
async fn local_endpoint_yields_to_corrections_and_fresh_speech() {
    const WORDS: &str = r#"{"type":"session.input_transcript.delta","delta":"What time is it"}"#;
    const MORE: &str = r#"{"type":"session.input_transcript.delta","delta":" in London?"}"#;
    const HANDOFF: &str = r#"{"type":"delegation.created","delegation":{"id":"normal","request":"What time is it?"}}"#;
    let (s, wire, _, _) = codex_channel_with_prompts(
        "offline".into(),
        vec![ToolDefinition::new("clock_now")],
        true,
    )
    .await;
    assert!(matches!(next_loopback_event(&s).await, SessionReady));
    wire.send(vec![WORDS]).await.unwrap();
    assert!(matches!(next_loopback_event(&s).await, InputTranscript(_)));
    let permit = Arc::new(AtomicBool::new(true));
    let authorized = permit.clone();
    s.commit_audio_guarded(Arc::new(move |enqueue| {
        if !authorized.load(Ordering::Acquire) {
            return Ok(false);
        }
        enqueue()?;
        Ok(true)
    }))
    .await
    .unwrap();
    // Capture resumed before the last transcript fragment caught up.
    permit.store(false, Ordering::Release);
    assert!(s.next_event(Duration::from_millis(600)).await.is_err());
    wire.send(vec![MORE]).await.unwrap();
    assert!(matches!(next_loopback_event(&s).await, InputTranscript(_)));
    confirmed_pause(&s).await;
    assert!(s.next_event(Duration::from_millis(600)).await.is_err());
    assert_eq!(s.device_prompt_count(), 0);
    // The shortened handoff cannot convert this to the local time.
    wire.send(vec![HANDOFF]).await.unwrap();
    assert!(matches!(next_loopback_event(&s).await, InputSpeechEnded));
    assert!(matches!(next_loopback_event(&s).await, InputDelegated));
    assert!(matches!(next_loopback_event(&s).await, Error(_)));
    s.close().await.unwrap();
}

#[tokio::test]
async fn local_endpoint_yields_if_a_city_arrives_during_lookup() {
    let (s, wire, _, _) = codex_channel_with_prompts(
        "offline".into(),
        vec![ToolDefinition::new("clock_now")],
        true,
    )
    .await;
    let next = || next_loopback_event(&s);
    assert!(matches!(next().await, SessionReady));
    wire.send(vec![
        r#"{"type":"session.input_transcript.delta","delta":"What time is it"}"#,
    ])
    .await
    .unwrap();
    assert!(matches!(next().await, InputTranscript(_)));
    confirmed_pause(&s).await;
    assert!(matches!(next().await, InputLocalLookup));
    let ToolCall { call_id, name, .. } = next().await else {
        panic!("missing clock");
    };
    wire.send(vec![
        r#"{"type":"session.input_transcript.delta","delta":" in London?"}"#,
    ])
    .await
    .unwrap();
    assert!(matches!(next().await, InputTranscript(t) if t.contains("London")));
    s.send_tool_response(&call_id, &name, json!({"time_24h":"12:00"}))
        .await
        .unwrap();
    // The suffix made the local value invalid even before a fresh final.
    let output = s.next_event(Duration::from_millis(200)).await;
    assert!(output.is_err(), "stale clock after a city: {output:?}");
    wire.send(vec![
        r#"{"type":"turn.done","turn":{"role":"user","transcript":"What time is it in London?"}}"#,
    ])
    .await
    .unwrap();
    assert!(matches!(next().await, InputSpeechEnded));
    assert!(matches!(next().await, InputTranscriptComplete(Some(t)) if t.ends_with("London?")));
    assert_eq!(s.device_prompt_count(), 0);
    s.close().await.unwrap();
}

#[tokio::test]
async fn local_endpoint_cannot_start_effects_or_finish_a_fragment() {
    let dir = tempfile::tempdir().unwrap();
    let (_, tools) = build_prod_facade_spike_config(dir.path()).unwrap();
    for words in [
        r#"{"type":"session.input_transcript.delta","delta":"What time"}"#,
        r#"{"type":"session.input_transcript.delta","delta":"What time is it and turn off the lights?"}"#,
        r#"{"type":"session.input_transcript.delta","delta":"What's the temperature in Rome?"}"#,
        r#"{"type":"session.input_transcript.delta","delta":"Set a three minute timer."}"#,
        r#"{"type":"session.input_transcript.delta","delta":"תשמיע לי ברווז."}"#,
        r#"{"type":"session.input_transcript.delta","delta":"Выключи свет в спальне."}"#,
    ] {
        let (s, wire, _, _) =
            codex_channel_with_prompts("offline".into(), tools.clone(), true).await;
        assert!(matches!(next_loopback_event(&s).await, SessionReady));
        wire.send(vec![words]).await.unwrap();
        assert!(matches!(next_loopback_event(&s).await, InputTranscript(_)));
        confirmed_pause(&s).await;
        let event = s.next_event(Duration::from_millis(600)).await;
        assert!(event.is_err(), "{words} was released early: {event:?}");
        assert_eq!(s.take_reasoning_activity().unwrap().requests, 0);
        s.close().await.unwrap();
    }
}

#[tokio::test]
async fn local_endpoint_failure_waits_for_the_provider_without_asking_for_more_tools() {
    for blank_final in [false, true] {
        let brain = parallel_batch_brain().await;
        let tools = vec![
            ToolDefinition::new("clock_now"),
            ToolDefinition::new("timer"),
        ];
        let (s, wire, _, _) =
            codex_channel_with_prompts(format!("http://{brain}"), tools, true).await;
        let next = || next_loopback_event(&s);
        assert!(matches!(next().await, SessionReady));
        wire.send(vec![
            r#"{"type":"session.input_transcript.delta","delta":"What time is it?"}"#,
        ])
        .await
        .unwrap();
        assert!(matches!(next().await, InputTranscript(_)));
        confirmed_pause(&s).await;
        assert!(matches!(next().await, InputLocalLookup));
        let ToolCall { call_id, name, .. } = next().await else {
            panic!("clock");
        };
        if blank_final {
            // The punctuation orders the empty server close before the receipt.
            wire.send(vec![
                BARRIER,
                r#"{"type":"session.input_transcript.delta","delta":"?"}"#,
            ])
            .await
            .unwrap();
            assert!(matches!(
                next().await,
                InputTranscriptComplete(None) | InputTranscript(_)
            ));
        }
        s.send_tool_response(
            &call_id,
            &name,
            json!({"ok":false,"error":"lookup_mismatch"}),
        )
        .await
        .unwrap();
        let event = s.next_event(Duration::from_millis(500)).await;
        assert!(event.is_err(), "unconfirmed read escalated: {event:?}");
        assert_eq!(s.take_reasoning_activity().unwrap().requests, 0);

        // A real handoff must be able to answer after the early read was rejected.
        wire.send(vec![r#"{"type":"delegation.created","delegation":{"id":"native","request":"What time is it?"}}"#]).await.unwrap();
        assert!(matches!(next().await, InputSpeechEnded));
        assert!(matches!(next().await, InputDelegated));
        let ToolCall { call_id, name, .. } = next().await else {
            panic!("missing native retry");
        };
        assert_eq!(name, "clock_now");
        s.send_tool_response(&call_id, &name, json!({"time_24h":"12:00"}))
            .await
            .unwrap();
        assert!(matches!(next().await, OutputTranscript(_)));
        assert!(matches!(next().await, AudioPcm24k(_)));
        assert!(matches!(next().await, TurnComplete));
        assert_eq!(s.device_prompt_count(), 1);
        s.close().await.unwrap();
    }
}

#[tokio::test]
async fn a_question_mark_after_the_pause_preserves_only_the_same_words() {
    for changed in [false, true] {
        let (s, wire, _, _) = codex_channel_with_prompts(
            "offline".into(),
            vec![ToolDefinition::new("clock_now")],
            true,
        )
        .await;
        let next = || next_loopback_event(&s);
        assert!(matches!(next().await, SessionReady));
        wire.send(vec![
            r#"{"type":"session.input_transcript.delta","delta":"Который сейчас час"}"#,
        ])
        .await
        .unwrap();
        assert!(matches!(next().await, InputTranscript(_)));
        confirmed_pause(&s).await;
        tokio::time::sleep(Duration::from_millis(60)).await;
        wire.send(vec![if changed {
            r#"{"type":"session.input_transcript.delta","delta":" в Париже?"}"#
        } else {
            r#"{"type":"session.input_transcript.delta","delta":"?"}"#
        }])
        .await
        .unwrap();
        assert!(matches!(next().await, InputTranscript(_)));
        let event = s.next_event(Duration::from_millis(900)).await;
        if changed {
            assert!(event.is_err(), "the question gained a city: {event:?}");
        } else {
            assert!(
                matches!(event, Ok(Some(InputLocalLookup))),
                "punctuation lost the endpoint: {event:?}"
            );
            assert!(matches!(next().await, ToolCall { name, .. } if name == "clock_now"));
        }
        s.close().await.unwrap();
    }
}

#[tokio::test]
async fn local_endpoint_rechecks_silence_when_the_reading_arrives() {
    let (s, wire, _, _) =
        codex_channel_with_prompts("offline".into(), vec![ToolDefinition::new("weather")], true)
            .await;
    let next = || next_loopback_event(&s);
    assert!(matches!(next().await, SessionReady));
    wire.send(vec![
        r#"{"type":"session.input_transcript.delta","delta":"How warm is it outside?"}"#,
    ])
    .await
    .unwrap();
    assert!(matches!(next().await, InputTranscript(_)));
    let permit = Arc::new(AtomicBool::new(true));
    let active = permit.clone();
    s.commit_audio_guarded(Arc::new(move |enqueue| {
        if !active.load(Ordering::Acquire) {
            return Ok(false);
        }
        enqueue()?;
        Ok(true)
    }))
    .await
    .unwrap();
    assert!(matches!(next().await, InputLocalLookup));
    let ToolCall { call_id, name, .. } = next().await else {
        panic!("weather")
    };
    // The speaker resumed before the weather service returned. The next
    // transcript fragment has not caught up with the microphone yet.
    permit.store(false, Ordering::Release);
    s.send_tool_response(
        &call_id,
        &name,
        json!({"is_home":true,"available":true,"temperature":24,"unit":"°C"}),
    )
    .await
    .unwrap();
    let event = s.next_event(Duration::from_millis(300)).await;
    assert!(
        event.is_err(),
        "stale temperature after speech resumed: {event:?}"
    );
    assert_eq!(s.device_prompt_count(), 0);
    assert_eq!(s.take_reasoning_activity().unwrap().requests, 0);
    wire.send(vec![
        r#"{"type":"session.input_transcript.delta","delta":" in London?"}"#,
    ])
    .await
    .unwrap();
    assert!(matches!(next().await,InputTranscript(t) if t.contains("London")));
    s.close().await.unwrap();
}

#[tokio::test]
async fn muted_undelegated_downlink_filler_does_not_cancel_local_lookup() {
    let tools = vec![
        ToolDefinition::new("clock_now"),
        ToolDefinition::new("weather"),
    ];
    let (s, wire, mut context, audio) =
        codex_channel_with_prompts("offline".into(), tools, true).await;
    let next = || next_loopback_event(&s);
    assert!(matches!(next().await, SessionReady));

    for (words, tool, result, caption, late) in [
        (
            r#"{"type":"session.input_transcript.delta","delta":"What time is it?"}"#,
            "clock_now",
            json!({"time_24h":"14:30"}),
            "It's 14:30.",
            r#"{"type":"turn.done","turn":{"role":"user","transcript":"What time is it?"}}"#,
        ),
        (
            r#"{"type":"session.input_transcript.delta","delta":"How warm is it outside?"}"#,
            "weather",
            json!({"is_home":true,"available":true,"temperature":22,"unit":"°C"}),
            "It's 22°C.",
            r#"{"type":"turn.done","turn":{"role":"user","transcript":"How warm is it outside?"}}"#,
        ),
    ] {
        wire.send(vec![words]).await.unwrap();
        assert!(matches!(next().await, InputTranscript(_)));

        // Provider starts streaming a muted undelegated filler (caption + Opus RTP)
        // before the local endpoint fires. Downlink is muted, so assistant_turn_open
        // must NOT abort the verified local lookup.
        wire.send(vec![MUTED]).await.unwrap();
        audio.send(()).await.unwrap();
        confirmed_pause(&s).await;

        let first = s.next_event(Duration::from_millis(1200)).await;
        assert!(
            matches!(first, Ok(Some(InputLocalLookup))),
            "muted undelegated filler cancelled local_lookup for {tool}: {first:?}"
        );
        let ToolCall { call_id, name, .. } = next().await else {
            panic!("expected local lookup tool call for {tool}");
        };
        assert_eq!(name, tool);
        s.send_tool_response(&call_id, &name, result).await.unwrap();
        assert!(matches!(next().await, OutputTranscript(t) if t == caption));
        assert!(matches!(next().await, AudioPcm24k(pcm) if pcm.len() > 2400));
        assert!(matches!(next().await, TurnComplete));
        assert_eq!(next_context(&mut context).await["channel"], "commentary");

        // Late user final + suppressed remote filler close must both stay silent before next turn.
        wire.send(vec![late, MUTED_CLOSE, BARRIER]).await.unwrap();
        assert!(matches!(next().await, InputTranscriptComplete(None)));
    }
    assert_eq!(s.device_prompt_count(), 2);
    assert_eq!(s.take_reasoning_activity().unwrap().requests, 0);
    s.close().await.unwrap();
}
