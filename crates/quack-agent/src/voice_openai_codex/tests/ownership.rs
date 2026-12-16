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
