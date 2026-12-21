// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! The data channel, FamilyVoice policy, facade and timer store are real.
//! The peer provides speech events and consumes speakable replies. Any trip
//! to the reasoning backend fails because its URL has no transport.

use super::*;
use crate::policy::CallerPrincipal;
use crate::tools::{QuackRuntime, QuackRuntimeConfig};
use VoiceEvent::*;

macro_rules! user {
    ($text:literal) => {
        concat!(r#"{"type":"turn.done","turn":{"role":"user","transcript":""#, $text, r#""}}"#)
    };
}

struct Peer {
    session: OpenAiCodexLiveSession,
    wire: mpsc::Sender<Vec<&'static str>>,
    replies: mpsc::Receiver<Value>,
}

impl Peer {
    async fn new(rt: &QuackRuntime) -> Self {
        let tools = crate::voice::voice_tool_definitions(rt);
        let (session, wire, replies, _) = codex_data_channel("offline".into(), tools).await;
        assert!(matches!(next_loopback_event(&session).await, SessionReady));
        Self { session, wire, replies }
    }

    async fn with_prior_delegation(rt: &QuackRuntime) -> Self {
        let peer = Self::new(rt).await;
        peer.wire
            .send(vec![
                r#"{"type":"session.delegation.created","delegation":{"id":"prior","type":"delegation","target":"client"}}"#,
            ])
            .await
            .unwrap();
        peer
    }

    async fn next(&self) -> VoiceEvent {
        next_loopback_event(&self.session).await
    }

    async fn hear(&self, frames: Vec<&'static str>) {
        self.wire.send(frames).await.unwrap();
        assert!(matches!(self.next().await, InputSpeechEnded));
        assert!(matches!(self.next().await, InputTranscriptComplete(Some(_))));
    }

    async fn call(&self, expected: Value) -> (String, Value) {
        let ToolCall { call_id, name, arguments } = self.next().await else {
            panic!("expected one delegated timer call");
        };
        assert_eq!(name, "timer");
        assert!(arguments == expected, "wrong timer action or target");
        (call_id, arguments)
    }

    async fn reply(&mut self, expected: &str) {
        let reply = next_context(&mut self.replies).await;
        assert!(is_ga_complete(&reply), "expected GA complete reply, got {reply}");
        assert!(ga_complete_text(&reply) == expected, "unexpected timer reply: {reply}");
        self.wire.send(vec![r#"{"type":"turn.done","turn":{"role":"assistant"}}"#]).await.unwrap();
        // A retry, extra tool, or early completion also fails the next turn.
        assert!(matches!(self.next().await, TurnComplete));
    }

    async fn execute(&mut self, rt: &QuackRuntime, args: Value, expected: &str) {
        let (id, args) = self.call(args).await;
        let result = rt.invoke(CallerPrincipal::FamilyVoice, "timer", args).await;
        assert!(result.ok);
        self.session.send_tool_response(&id, "timer", result.output).await.unwrap();
        self.reply(expected).await;
    }
}

fn runtime(dir: &Path) -> Arc<QuackRuntime> {
    let mut cfg = QuackRuntimeConfig::new(dir);
    cfg.home_adapter = Some(Arc::new(crate::state::MockHomeAdapter::sample_household()));
    cfg.allow_media_fixtures = true;
    QuackRuntime::new(cfg).unwrap()
}

#[tokio::test]
async fn loopback_verified_timer_without_a_final_cannot_replay_in_the_next_sound_request() {
    let dir = tempfile::tempdir().unwrap();
    let rt = runtime(dir.path());
    let (_, tools) = build_prod_facade_spike_config(dir.path()).unwrap();
    let (session, wire, replies, _audio) = codex_data_channel("offline".into(), tools).await;
    let mut peer = Peer {
        session,
        wire,
        replies,
    };
    assert!(matches!(peer.next().await, SessionReady));
    // The actual ASR includes a revision. The native handoff names only
    // the corrected duration and no user final precedes the device reply.
    peer.wire.send(vec![
        r#"{"type":"session.input_transcript.delta","delta":"תפעיל טיימר לשלוש דקות, לא, בעצם ארבע דקות."}"#,
        r#"{"type":"session.delegation.created","delegation":{"id":"timer","request":"שים טיימר לארבע דקות."}}"#,
    ]).await.unwrap();
    assert!(matches!(peer.next().await, InputTranscript(_)));
    assert!(matches!(peer.next().await, InputSpeechEnded));
    assert!(matches!(peer.next().await, InputDelegated));
    let (id, args) = peer.call(json!({"action":"set","duration_secs":240})).await;
    let result = rt.invoke(CallerPrincipal::FamilyVoice, "timer", args).await;
    assert!(result.ok);
    peer.session
        .send_tool_response(&id, "timer", result.output)
        .await
        .unwrap();
    assert!(is_ga_complete(&next_context(&mut peer.replies).await));
    let original = rt.ctx.timers.list().pop().unwrap();
    assert_eq!(original.duration_secs, 240);

    peer.wire
        .send(vec![
            r#"{"type":"session.input_transcript.delta","delta":"תשמיע קול של חתול,"}"#,
            r#"{"type":"input_transcript.added","item":{"text":" סליחה, של כלב."}}"#,
            user!("תפעיל טיימר לשלוש דקות, לא, בעצם ארבע דקות. תשמיע קול של חתול, סליחה, של כלב."),
        ])
        .await
        .unwrap();
    assert!(matches!(peer.next().await, InputTranscript(_)));
    assert!(matches!(peer.next().await, InputTranscript(_)));
    assert!(matches!(peer.next().await, InputSpeechEnded));
    assert!(matches!(peer.next().await, InputTranscriptComplete(Some(t))
        if t == "תשמיע קול של חתול, סליחה, של כלב."));
    let ToolCall {
        call_id,
        name,
        arguments,
    } = peer.next().await
    else {
        panic!("expected the corrected sound as the only new action");
    };
    assert_eq!(name, "sounds");
    assert_eq!(
        arguments,
        json!({"action":"play","subject":"dog","lang":"he"})
    );
    peer.session
        .send_tool_response(
            &call_id,
            &name,
            json!({
                "status":"playing", "reply_lang":"he",
                "presentation":{"title":"כלב","playing":true,"presentation_id":1}
            }),
        )
        .await
        .unwrap();
    let frame = next_context(&mut peer.replies).await;
    assert!(is_ga_complete(&frame));
    assert_eq!(ga_complete_text(&frame), "הנה כלב.");
    assert_eq!(peer.session.take_reasoning_activity().unwrap().requests, 0);
    assert!(matches!(rt.ctx.timers.list().as_slice(), [same] if same.id == original.id));
    peer.session.close().await.unwrap();
}

#[tokio::test]
async fn loopback_timer_lifecycle_uses_one_real_call_per_finalized_turn() {
    // Match the countdown scene in eval/dialogue-interactions.json. No native
    // handoff arrives, so only finalized, admitted recovery can propose a call.
    for (requests, replies) in [
        (
            [
                user!("Start a timer for seven minutes."),
                user!("Pause that timer."),
                user!("How many timers do I have?"),
                user!("Resume the timer."),
                user!("Cancel that timer."),
            ],
            ["Timer set for 7 minutes.", "Timer paused.", "You have one timer.", "Timer resumed.", "Timer cancelled."],
        ),
        (
            [
                user!("שים טיימר לשבע דקות."),
                user!("תשהה את הטיימר הזה."),
                user!("כמה טיימרים יש לי?"),
                user!("תמשיך את הטיימר."),
                user!("תבטל את הטיימר."),
            ],
            ["הפעלתי טיימר ל־7 דקות.", "השהיתי את הטיימר.", "יש לך טיימר אחד.", "הטיימר ממשיך.", "ביטלתי את הטיימר."],
        ),
        (
            [
                user!("Поставь таймер на семь минут."),
                user!("Поставь этот таймер на паузу."),
                user!("Сколько у меня таймеров?"),
                user!("Продолжи отсчёт таймера."),
                user!("Отмени таймер."),
            ],
            ["Таймер на 7 минут.", "Таймер на паузе.", "У вас один таймер.", "Таймер снова идёт.", "Таймер отменён."],
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let rt = runtime(dir.path());
        let mut peer = Peer::with_prior_delegation(&rt).await;
        let store = &rt.ctx.timers;
        // Leave a gap so a fabricated first ID cannot pass the replay.
        store.cancel(&store.set(60, None).unwrap().id).unwrap();
        peer.hear(vec![requests[0]]).await;
        peer.execute(&rt, json!({"action":"set","duration_secs":420}), replies[0]).await;
        let initial = store.list();
        let [timer] = initial.as_slice() else { panic!("one new timer required") };
        assert!(!timer.is_paused());
        for (index, action) in [(1, "pause"), (2, "list"), (3, "resume"), (4, "cancel")] {
            let mut args = json!({"action":action});
            if action != "list" {
                args["id"] = json!(timer.id);
            }
            peer.hear(vec![requests[index]]).await;
            peer.execute(&rt, args, replies[index]).await;
            let current = store.list();
            if action == "cancel" {
                assert!(current.is_empty());
            } else {
                assert!(matches!(current.as_slice(), [same] if same.id == timer.id
                    && same.is_paused() == (index < 3)));
            }
        }
        peer.session.close().await.unwrap();
    }
}

#[tokio::test]
async fn loopback_timer_focus_cannot_cross_sessions_interrupts_or_ambiguous_lists() {
    let dir = tempfile::tempdir().unwrap();
    let rt = runtime(dir.path());
    let store = &rt.ctx.timers;
    let mut peer = Peer::new(&rt).await;
    peer.wire
        .send(vec![
            r#"{"type":"delegation.created","delegation":{"id":"start","request":"Set a timer for five minutes."}}"#,
        ])
        .await
        .unwrap();
    assert!(matches!(peer.next().await, InputSpeechEnded));
    assert!(matches!(peer.next().await, InputDelegated));
    peer.execute(&rt, json!({"action":"set","duration_secs":300}), "Timer set for 5 minutes.").await;
    let mut other = Peer::with_prior_delegation(&rt).await;
    other.hear(vec![user!("Cancel that timer.")]).await;
    other.reply("Which timer?").await;
    other.session.close().await.unwrap();

    let original = store.list().pop().unwrap();
    peer.hear(vec![user!("Pause that timer.")]).await;
    let (id, _) = peer.call(json!({"action":"pause","id":original.id})).await;
    let paused = store.pause(&original.id).unwrap();
    peer.session.interrupt().await.unwrap();
    peer.session.send_tool_response(&id, "timer", json!({"timer":paused,"paused":true})).await.unwrap();
    peer.hear(vec![user!("Resume the timer.")]).await;
    peer.reply("Which timer?").await;

    peer.hear(vec![user!("How many timers do I have?")]).await;
    peer.execute(&rt, json!({"action":"list"}), "You have one timer.").await;
    peer.session.interrupt().await.unwrap();
    peer.hear(vec![user!("Cancel that timer.")]).await;
    peer.reply("Which timer?").await;
    let another = store.set(300, None).unwrap();
    peer.hear(vec![user!("How many timers do I have?")]).await;
    peer.execute(&rt, json!({"action":"list"}), "You have 2 timers.").await;
    peer.hear(vec![user!("Cancel that timer.")]).await;
    peer.reply("Which timer?").await;
    assert_eq!(store.list().len(), 2);
    store.cancel(&another.id).unwrap();
    peer.hear(vec![user!("How many timers do I have?")]).await;
    peer.execute(&rt, json!({"action":"list"}), "You have one timer.").await;
    peer.hear(vec![user!("Cancel that timer.")]).await;
    peer.execute(&rt, json!({"action":"cancel","id":original.id}), "Timer cancelled.").await;
    peer.hear(vec![user!("Cancel that timer.")]).await;
    peer.reply("Which timer?").await;
    assert!(store.list().is_empty());
    peer.session.close().await.unwrap();
}

#[tokio::test]
async fn loopback_timer_recovery_does_not_repeat_a_paraphrased_native_handoff() {
    let dir = tempfile::tempdir().unwrap();
    let rt = runtime(dir.path());
    let mut peer = Peer::with_prior_delegation(&rt).await;
    peer.hear(vec![user!("Set a timer for three minutes, no make it four minutes.")]).await;
    peer.execute(&rt, json!({"action":"set","duration_secs":240}), "Timer set for 4 minutes.").await;
    // The peer can delegate its uncorrected version *after* the local answer.
    // The empty final is a wire barrier. There must be no second tool turn.
    peer.wire
        .send(vec![
            r#"{"type":"delegation.created","delegation":{"id":"late","request":"Start a 3-minute timer."}}"#,
            r#"{"type":"turn.done","turn":{"role":"user"}}"#,
        ])
        .await
        .unwrap();
    assert!(matches!(peer.next().await, InputTranscriptComplete(None)));
    assert_eq!(rt.ctx.timers.list().len(), 1);
    peer.session.close().await.unwrap();
}

#[tokio::test]
async fn loopback_timer_failure_does_not_retry_or_retarget_the_other_timer() {
    let dir = tempfile::tempdir().unwrap();
    let rt = runtime(dir.path());
    let mut peer = Peer::with_prior_delegation(&rt).await;
    let store = &rt.ctx.timers;
    let first = store.set(260, Some("tea".into())).unwrap();
    peer.hear(vec![user!("How many timers do I have?")]).await;
    peer.execute(&rt, json!({"action":"list"}), "You have one timer.").await;
    store.cancel(&first.id).unwrap();
    let other = store.set(260, Some("tea".into())).unwrap();
    peer.hear(vec![user!("Cancel that timer.")]).await;
    let args = json!({"action":"cancel","id":first.id});
    let (id, args) = peer.call(args).await;
    let rejected = rt.invoke(CallerPrincipal::FamilyVoice, "timer", args).await;
    assert!(!rejected.ok);
    peer.session.send_tool_response(&id, "timer", rejected.output).await.unwrap();
    peer.reply("I couldn't verify the timer.").await;
    peer.hear(vec![user!("Cancel that timer.")]).await;
    peer.reply("Which timer?").await;
    assert!(matches!(store.list().as_slice(), [survivor] if survivor.id == other.id));
    peer.session.close().await.unwrap();
}

#[tokio::test]
async fn loopback_timer_deltas_without_explicit_final_or_native_request_need_the_brain() {
    let dir = tempfile::tempdir().unwrap();
    let rt = runtime(dir.path());
    for closing in [
        r#"{"type":"turn.done","turn":{"role":"user"}}"#,
        r#"{"type":"delegation.created","delegation":{"id":"bare"}}"#,
    ] {
        let peer = Peer::new(&rt).await;
        peer.wire
            .send(vec![
                r#"{"type":"session.input_transcript.delta","delta":"Start a timer for seven minutes."}"#,
                closing,
            ])
            .await
            .unwrap();
        assert!(matches!(peer.next().await, InputTranscript(_)));
        assert!(matches!(peer.next().await, InputSpeechEnded));
        assert!(matches!(peer.next().await, InputTranscriptComplete(None) | InputDelegated));
        assert!(matches!(peer.next().await, Error(_)));
        assert!(rt.ctx.timers.list().is_empty());
        peer.session.close().await.unwrap();
    }
}

#[tokio::test]
async fn loopback_timer_id_only_handoff_waits_for_explicit_pending_final() {
    let dir = tempfile::tempdir().unwrap();
    let rt = runtime(dir.path());
    let mut peer = Peer::new(&rt).await;
    peer.wire
        .send(vec![
            r#"{"type":"session.input_transcript.delta","delta":"Start a timer for seven minutes."}"#,
            r#"{"type":"delegation.created","delegation":{"id":"partial"}}"#,
            user!("Start a timer for seven minutes."),
        ])
        .await
        .unwrap();
    assert!(matches!(peer.next().await, InputTranscript(_)));
    assert!(matches!(peer.next().await, InputSpeechEnded));
    assert!(matches!(peer.next().await, InputDelegated));
    assert!(matches!(peer.next().await, InputTranscriptComplete(Some(_))));
    let (id, _) = peer.call(json!({"action":"set","duration_secs":420})).await;
    let created = rt.ctx.timers.set(420, None).unwrap();
    peer.session.send_tool_response(&id, "timer", json!({"timer":created})).await.unwrap();
    let reply = next_context(&mut peer.replies).await;
    assert!(is_ga_complete(&reply));
    assert_eq!(reply["delegation_id"], "partial");
    assert_eq!(ga_complete_text(&reply), "Timer set for 7 minutes.");
    peer.session.close().await.unwrap();
}

#[tokio::test]
async fn loopback_timer_provisional_native_control_yields_to_withdrawal() {
    let dir = tempfile::tempdir().unwrap();
    let rt = runtime(dir.path());
    rt.ctx.timers.set(180, None).unwrap();
    let mut peer = Peer::with_prior_delegation(&rt).await;
    peer.hear(vec![user!("List timers.")]).await;
    peer.execute(&rt, json!({"action":"list"}), "You have one timer.").await;
    peer.wire
        .send(vec![
            r#"{"type":"session.input_transcript.delta","delta":"Cancel"}"#,
            r#"{"type":"delegation.created","delegation":{"id":"provisional","request":"Cancel that timer."}}"#,
        ])
        .await
        .unwrap();
    assert!(matches!(peer.next().await, InputTranscript(_)));
    assert!(matches!(peer.next().await, InputSpeechEnded));
    assert!(matches!(peer.next().await, InputDelegated));
    // Separate packets exercise the actual provisional handoff window.
    tokio::time::sleep(Duration::from_millis(30)).await;
    peer.hear(vec![user!("Don't cancel that timer.")]).await;
    assert!(matches!(peer.next().await, TurnComplete));
    assert_eq!(rt.ctx.timers.list().len(), 1);
    peer.session.close().await.unwrap();
}

#[tokio::test]
async fn loopback_timer_unsettled_silent_or_misnamed_receipts_do_not_bind() {
    let dir = tempfile::tempdir().unwrap();
    let rt = runtime(dir.path());
    let original = rt.ctx.timers.set(120, None).unwrap();
    let mut peer = Peer::with_prior_delegation(&rt).await;
    for mode in ["cancelled", "silent", "misnamed"] {
        peer.hear(vec![user!("How many timers do I have?")]).await;
        let (id, _) = peer.call(json!({"action":"list"})).await;
        let mut result = json!({"timers":[original]});
        if mode == "cancelled" {
            peer.session.settle_tool_call_batch(std::slice::from_ref(&id)).await.unwrap();
            peer.session.send_tool_response(&id, "timer", result).await.unwrap();
        } else if mode == "silent" {
            result["silent_ack"] = json!(true);
            peer.session.send_tool_response(&id, "timer", result).await.unwrap();
        } else {
            peer.session.send_tool_response(&id, "weather", result).await.unwrap();
        }
        if mode == "misnamed" {
            peer.reply("I couldn't verify the timer.").await;
        } else {
            assert!(matches!(peer.next().await, TurnComplete));
        }
        peer.hear(vec![user!("Cancel that timer.")]).await;
        peer.reply("Which timer?").await;
    }
    assert_eq!(rt.ctx.timers.list().len(), 1);
    peer.session.close().await.unwrap();
}

#[tokio::test]
async fn loopback_timer_native_cannot_erase_a_label_or_execute_a_game_cue() {
    let dir = tempfile::tempdir().unwrap();
    let rt = runtime(dir.path());
    let mut peer = Peer::with_prior_delegation(&rt).await;
    rt.ctx.timers.set(180, None).unwrap();
    peer.hear(vec![user!("List timers.")]).await;
    peer.execute(&rt, json!({"action":"list"}), "You have one timer.").await;
    for frames in [
        vec![user!("When I say cancel that timer, say moon.")],
        vec![
            user!("Cancel that timer."),
            r#"{"type":"delegation.created","delegation":{"id":"cue","request":"Cancel that timer."}}"#,
        ],
    ] {
        peer.hear(frames).await;
        peer.wire.send(vec![r#"{"type":"turn.done","turn":{"role":"assistant","transcript":"Moon."}}"#]).await.unwrap();
        assert!(matches!(peer.next().await, OutputTranscript(_)));
        assert!(matches!(peer.next().await, TurnComplete));
    }
    peer.hear(vec![
        user!("Set a timer for five minutes called tea."),
        r#"{"type":"delegation.created","delegation":{"id":"anonymous","request":"Set a timer for five minutes."}}"#,
    ])
    .await;
    // The governed model would need to preserve the label. This offline peer
    // must fail there instead of accepting the anonymous proposal.
    assert!(matches!(peer.next().await, Error(_)));
    assert_eq!(rt.ctx.timers.list().len(), 1);
    peer.session.close().await.unwrap();
}

#[tokio::test]
async fn a_settled_timer_cannot_run_again_inside_a_delegated_question() {
    // The peer accepts a timer before its user final, delegates the *next*
    // question, then emits one user final spanning both utterances.
    macro_rules! scenario {
        ($prior:literal, $fresh:literal, $answer:literal) => {
            (
                concat!(
                    r#"{"type":"session.input_transcript.delta","delta":""#,
                    $prior,
                    r#""}"#
                ),
                concat!(
                    r#"{"type":"session.delegation.created","delegation":{"id":"first","request":""#,
                    $prior,
                    r#""}}"#
                ),
                concat!(
                    r#"{"type":"session.input_transcript.delta","delta":""#,
                    $fresh,
                    r#""}"#
                ),
                concat!(
                    r#"{"type":"session.delegation.created","delegation":{"id":"second","request":""#,
                    $fresh,
                    r#""}}"#
                ),
                concat!(
                    r#"{"type":"turn.done","turn":{"role":"user","transcript":""#,
                    $prior,
                    " ",
                    $fresh,
                    r#""}}"#
                ),
                $fresh,
                $answer,
            )
        };
    }
    let tools_dir = tempfile::tempdir().unwrap();
    let (_, tools) = build_prod_facade_spike_config(tools_dir.path()).unwrap();
    for ((delta, set, words, question, combined, expected, response), unit, local) in [
        scenario!(
            "Set a timer for three minutes.",
            "And how warm is it outside?",
            "It's 24°C."
        ),
        scenario!("תפעיל טיימר לשלוש דקות.", "וכמה מעלות בחוץ?", "בחוץ 24°C."),
        scenario!(
            "Поставь таймер на три минуты.",
            "А сколько градусов на улице?",
            "На улице 24°C."
        ),
    ]
    .into_iter()
    .flat_map(|row| [(row, "°C", false), (row, "°F", false), (row, "°C", true)])
    {
        let dir = tempfile::tempdir().unwrap();
        let rt = runtime(dir.path());
        let (session, wire, replies, _audio) =
            codex_data_channel("offline".into(), tools.clone()).await;
        let mut peer = Peer {
            session,
            wire,
            replies,
        };
        assert!(matches!(peer.next().await, SessionReady));
        peer.wire.send(vec![delta, set]).await.unwrap();
        assert!(matches!(peer.next().await, InputTranscript(_)));
        assert!(matches!(peer.next().await, InputSpeechEnded));
        assert!(matches!(peer.next().await, InputDelegated));
        let (id, args) = peer.call(json!({"action":"set","duration_secs":180})).await;
        let timer = rt.invoke(CallerPrincipal::FamilyVoice, "timer", args).await;
        assert!(timer.ok);
        peer.session
            .send_tool_response(&id, "timer", timer.output)
            .await
            .unwrap();
        assert!(is_ga_complete(&next_context(&mut peer.replies).await));
        peer.wire
            .send(vec![r#"{"type":"turn.done","turn":{"role":"assistant"}}"#])
            .await
            .unwrap();
        assert!(matches!(peer.next().await, TurnComplete));
        let id = rt.ctx.timers.list()[0].id.clone();

        let frames = if local {
            vec![words]
        } else {
            vec![words, question]
        };
        peer.wire.send(frames).await.unwrap();
        assert!(matches!(peer.next().await, InputTranscript(_)));
        if local {
            super::ownership::confirmed_pause(&peer.session).await;
            assert!(matches!(peer.next().await, InputLocalLookup));
        } else {
            assert!(matches!(peer.next().await, InputSpeechEnded));
            assert!(matches!(peer.next().await, InputDelegated));
        }
        let ToolCall {
            call_id,
            name,
            arguments,
        } = peer.next().await
        else {
            panic!("missing weather request")
        };
        assert_eq!(name, "weather");
        assert_eq!(arguments["action"], "get");
        peer.session
            .send_tool_response(
                &call_id,
                &name,
                json!({
                    "available":true,"is_home":true,"temperature":24,"unit":unit
                }),
            )
            .await
            .unwrap();
        let spoken = next_context(&mut peer.replies).await;
        assert!(is_ga_complete(&spoken));
        assert_eq!(ga_complete_text(&spoken), response.replace("°C", unit));
        peer.wire
            .send(vec![
                combined,
                r#"{"type":"turn.done","turn":{"role":"assistant"}}"#,
            ])
            .await
            .unwrap();
        let event = peer.next().await;
        assert!(
            matches!(&event, InputTranscriptComplete(Some(t)) if t == expected),
            "completed timer entered a second request ({expected}): {event:?}"
        );
        assert!(matches!(peer.next().await, TurnComplete));
        assert_eq!(peer.session.take_reasoning_activity().unwrap().requests, 0);
        assert!(matches!(rt.ctx.timers.list().as_slice(), [same] if same.id == id));
        peer.session.close().await.unwrap();
    }
}

#[tokio::test]
async fn loopback_late_native_timer_handoff_dispatches_immediately_while_prompt_waits_for_revision() {
    let dir = tempfile::tempdir().unwrap();
    let rt = runtime(dir.path());
    let mut peer = Peer::new(&rt).await;

    // 1. Late native timer handoff arriving >400 ms after last_word_at dispatches immediately
    //    without sleeping another full REVISION_WAIT_MS (400 ms).
    peer.wire
        .send(vec![
            r#"{"type":"session.input_transcript.delta","delta":"Поставь таймер на три минуты."}"#,
        ])
        .await
        .unwrap();
    assert!(matches!(peer.next().await, InputTranscript(_)));
    tokio::time::sleep(Duration::from_millis(
        crate::voice::spoken::REVISION_WAIT_MS + 40,
    ))
    .await;
    let handoff_sent = Instant::now();
    peer.wire
        .send(vec![
            r#"{"type":"delegation.created","delegation":{"id":"late-ru","request":"Поставь таймер на три минуты."}}"#,
        ])
        .await
        .unwrap();
    assert!(matches!(peer.next().await, InputSpeechEnded));
    assert!(matches!(peer.next().await, InputDelegated));
    let (call_id, args) = peer.call(json!({"action":"set","duration_secs":180})).await;
    let dispatch_elapsed = handoff_sent.elapsed();
    assert!(
        dispatch_elapsed < Duration::from_millis(200),
        "late native timer handoff waited {dispatch_elapsed:?} instead of dispatching immediately"
    );
    let result = rt.invoke(CallerPrincipal::FamilyVoice, "timer", args).await;
    assert!(result.ok);
    peer.session
        .send_tool_response(&call_id, "timer", result.output)
        .await
        .unwrap();
    peer.reply("Таймер на 3 минуты.").await;

    // 2. Prompt native timer handoff (<100 ms after last_word_at) still waits the remaining
    //    revision window and accepts a turn.done(user) correction before dispatching.
    peer.wire
        .send(vec![
            r#"{"type":"session.input_transcript.delta","delta":"Set a timer for three minutes"}"#,
        ])
        .await
        .unwrap();
    assert!(matches!(peer.next().await, InputTranscript(_)));
    tokio::time::sleep(Duration::from_millis(40)).await;
    peer.wire
        .send(vec![
            r#"{"type":"delegation.created","delegation":{"id":"prompt-en","request":"Set a timer for three minutes."}}"#,
        ])
        .await
        .unwrap();
    assert!(matches!(peer.next().await, InputSpeechEnded));
    assert!(matches!(peer.next().await, InputDelegated));
    // Must not dispatch the uncorrected 3-minute timer before the remaining revision window elapses.
    assert!(
        peer.session
            .next_event(Duration::from_millis(80))
            .await
            .is_err(),
        "prompt native handoff dispatched before the correction window closed"
    );
    peer.hear(vec![user!(
        "Set a timer for three minutes, no make it four minutes."
    )])
    .await;
    peer.execute(
        &rt,
        json!({"action":"set","duration_secs":240}),
        "Timer set for 4 minutes.",
    )
    .await;

    // 3. Bare delegation with empty request text increments observable telemetry counter.
    assert_eq!(peer.session.empty_delegation_request_count(), 0);
    peer.wire
        .send(vec![
            r#"{"type":"delegation.created","delegation":{"id":"empty-req","request":""}}"#,
            r#"{"type":"turn.done","turn":{"role":"user"}}"#,
        ])
        .await
        .unwrap();
    assert!(matches!(peer.next().await, InputTranscriptComplete(None)));
    assert_eq!(peer.session.empty_delegation_request_count(), 1);
    peer.session.close().await.unwrap();
}

#[tokio::test]
async fn timer_retry_after_later_weather_reading_is_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let rt = runtime(dir.path());
    let mut peer = Peer::new(&rt).await;

    // 1. Timer delegation A settles cleanly.
    peer.wire
        .send(vec![
            r#"{"type":"session.input_transcript.delta","delta":"Set a timer for three minutes."}"#,
            r#"{"type":"session.delegation.created","delegation":{"id":"timer-A","request":"Set a timer for three minutes."}}"#,
        ])
        .await
        .unwrap();
    assert!(matches!(peer.next().await, InputTranscript(_)));
    assert!(matches!(peer.next().await, InputSpeechEnded));
    assert!(matches!(peer.next().await, InputDelegated));
    peer.execute(
        &rt,
        json!({"action":"set","duration_secs":180}),
        "Timer set for 3 minutes.",
    )
    .await;
    assert_eq!(rt.ctx.timers.list().len(), 1);

    // 2. Weather delegation B settles next and must NOT evict timer-A from dedupe history.
    peer.wire
        .send(vec![
            r#"{"type":"session.input_transcript.delta","delta":"How warm is it outside?"}"#,
            r#"{"type":"session.delegation.created","delegation":{"id":"weather-B","request":"How warm is it outside?"}}"#,
        ])
        .await
        .unwrap();
    assert!(matches!(peer.next().await, InputTranscript(_)));
    assert!(matches!(peer.next().await, InputSpeechEnded));
    assert!(matches!(peer.next().await, InputDelegated));
    let ToolCall { call_id, name, .. } = peer.next().await else {
        panic!("expected weather tool call");
    };
    assert_eq!(name, "weather");
    peer.session
        .send_tool_response(
            &call_id,
            &name,
            json!({"available":true,"is_home":true,"temperature":22,"unit":"°C"}),
        )
        .await
        .unwrap();
    peer.reply("It's 22°C.").await;

    // 3. Delayed provider retry of timer-A must be silently ignored, followed by a barrier.
    peer.wire
        .send(vec![
            r#"{"type":"session.delegation.created","delegation":{"id":"timer-A","request":"Set a timer for three minutes."}}"#,
            r#"{"type":"turn.done","turn":{"role":"user"}}"#,
        ])
        .await
        .unwrap();
    assert!(matches!(peer.next().await, InputTranscriptComplete(None)));
    assert_eq!(rt.ctx.timers.list().len(), 1);
    peer.session.close().await.unwrap();
}
