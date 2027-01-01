// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2027 Guy Dahan

//! A miss is a question, never a job. Only a local affirmative answer may copy
//! the short sound name into the owner's inbox. Audio and drafts live on the phone.

use crate::backup::{read_private_regular_file, write_file_atomic_durable};
use crate::state::{normalize_lang_tag, normalize_subject};
use crate::tools::RuntimeContext;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use uuid::Uuid;

const MAX_PENDING: usize = 48;
const ASK_TIME: Duration = Duration::from_secs(20);
const NOTICE_TIME: Duration = Duration::from_secs(3);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct SoundRequest {
    pub id: String,
    pub name: String,
    pub more: bool,
    pub pack_id: Option<String>,
    pub hebrew: Option<String>,
    pub category: Option<String>,
    pub draft_id: Option<String>,
}

#[derive(Clone, Debug)]
pub struct RequestPrompt {
    // This capability is only projected to the local touchscreen. It is never
    // included in a model receipt, HTTP state, history, or diagnostics.
    pub id: Uuid,
    pub title: String,
    pub question: String,
    pub send: String,
    pub cancel: String,
    pub rtl: bool,
}

struct Offer {
    prompt: RequestPrompt,
    lang: String,
    request: Option<SoundRequest>,
    expires: Instant,
    presentation: u64,
    voice_turn: Option<u64>,
}

#[derive(Default)]
struct Inbox {
    offer: Option<Offer>,
    sent: u64,
    merged: u64,
    declined: u64,
    installed: u64,
}

pub struct SoundRequests {
    path: PathBuf,
    inbox: Mutex<Inbox>,
    // Serialize owner decisions with publication, without keeping the UI lock
    // across image decoding, validation or the filesystem publication fence.
    pub(crate) publication: tokio::sync::Mutex<()>,
}

pub(crate) fn safe_name(raw: &str, private: &[String]) -> Option<String> {
    let name = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if name.is_empty()
        || name.chars().count() > 40
        || name.split(' ').count() > 5
        || !name.chars().any(char::is_alphabetic)
        || !name
            .chars()
            .all(|c| c.is_alphabetic() || matches!(c, ' ' | '-' | '\'' | '’' | '׳'))
        || crate::policy::check_family_safe(&name).is_err()
        || crate::policy::sanitize_for_cloud_visual(&name, private).ok()? != name
        || crate::voice::tool_speech::ToolSpeech::rejects_complete(&name)
    {
        return None;
    }
    Some(name)
}

pub(crate) fn valid_draft_id(id: &str) -> bool {
    Uuid::parse_str(id).is_ok_and(|uuid| uuid.get_version_num() == 4 && uuid.to_string() == id)
}

fn copy(lang: &str, more: bool) -> (&'static str, &'static str, &'static str) {
    match lang {
        "he" => (
            if more {
                "יש לי רק הקלטה אחת. לבקש עוד אחת?"
            } else {
                "עדיין אין לי צליל כזה. לשלוח בקשה להורים?"
            },
            "שליחה",
            "ביטול",
        ),
        "ru" => (
            if more {
                "Есть только одна запись. Попросить ещё одну?"
            } else {
                "Такого звука пока нет. Попросить родителей?"
            },
            "Отправить",
            "Отмена",
        ),
        _ => (
            if more {
                "I only have one recording. Ask for another?"
            } else {
                "I don’t have that one yet. Ask a parent?"
            },
            "Send",
            "Cancel",
        ),
    }
}

pub(crate) fn question(lang: &str, more: bool) -> &'static str {
    copy(&normalize_lang_tag(lang), more).0
}

/// Only the actual request question can turn a later "yes" into a send.
/// An unrelated follow-up, even on the same turn, must not arm this action.
fn asked_parent_question(answer: &str, question: &str) -> bool {
    !question.is_empty() && crate::voice::spoken::key(answer) == crate::voice::spoken::key(question)
}

pub(crate) fn spoken_answer(text: &str) -> Option<bool> {
    if text.contains(['?', '"', '“', '”', '«', '»', '״', '\n']) {
        return None;
    }
    match crate::voice::spoken::key(text).as_str() {
        "yes"
        | "yes please"
        | "send it"
        | "yes send it"
        | "ask a parent"
        | "כן"
        | "כן בבקשה"
        | "כן לשלוח"
        | "תשלח"
        | "תשלחי"
        | "כן תשלח"
        | "כן תשלחי"
        | "да"
        | "да пожалуйста"
        | "отправь"
        | "да отправь" => Some(true),
        "no"
        | "no thanks"
        | "cancel"
        | "never mind"
        | "לא"
        | "לא תודה"
        | "ביטול"
        | "нет"
        | "нет спасибо"
        | "отмена" => Some(false),
        _ => None,
    }
}

impl SoundRequests {
    pub(crate) fn new(dir: &std::path::Path) -> Self {
        Self {
            path: dir.join("sound-requests.json"),
            inbox: Mutex::default(),
            publication: tokio::sync::Mutex::new(()),
        }
    }

    fn read(&self) -> Result<Vec<SoundRequest>, &'static str> {
        match read_private_regular_file(&self.path, 64 * 1024).map_err(|_| "inbox_unavailable")? {
            Some(bytes) => serde_json::from_slice(&bytes).map_err(|_| "inbox_unavailable"),
            None => Ok(Vec::new()),
        }
    }

    fn write(&self, requests: &[SoundRequest]) -> Result<(), &'static str> {
        let bytes = serde_json::to_vec(requests).map_err(|_| "inbox_unavailable")?;
        write_file_atomic_durable(&self.path, &bytes, 0o600).map_err(|_| "inbox_unavailable")
    }

    pub(crate) fn list(&self) -> Result<Vec<SoundRequest>, &'static str> {
        let _lock = self.inbox.lock().unwrap();
        self.read()
    }

    pub(crate) fn decide(
        &self,
        id: &str,
        draft: Option<&str>,
        expected: Option<&str>,
    ) -> Result<(), &'static str> {
        let mut inbox = self.inbox.lock().unwrap();
        let mut requests = self.read()?;
        let pos = requests
            .iter()
            .position(|r| r.id == id)
            .ok_or("request_closed")?;
        let current = requests[pos].draft_id.as_deref();
        match draft {
            // A lost response can repeat a reservation, never take another
            // phone's reservation or close a row that changed in the meantime.
            Some(id) if valid_draft_id(id) && current == Some(id) => return Ok(()),
            Some(id) if valid_draft_id(id) && current.is_none() => {
                requests[pos].draft_id = Some(id.to_owned());
            }
            None if expected == current => {
                requests.remove(pos);
            }
            _ => return Err("draft_in_progress"),
        }
        self.write(&requests)?;
        if draft.is_none() {
            inbox.declined += 1;
        }
        log::info!(event = "sounds_owner_decision", preparing = draft.is_some(); "Updated sound request");
        Ok(())
    }

    pub(crate) fn installed(&self, request: Option<&str>) -> Result<(), &'static str> {
        let mut inbox = self.inbox.lock().unwrap();
        if let Some(id) = request {
            let mut requests = self.read()?;
            let Some(index) = requests.iter().position(|r| r.id == id) else {
                // The device may have committed the pack and lost the HTTP reply.
                return Ok(());
            };
            requests.remove(index);
            self.write(&requests)?;
        }
        inbox.installed += 1;
        log::info!(event = "sounds_owner_install"; "Installed a reviewed sound pack quietly");
        Ok(())
    }

    pub(crate) fn diagnostics(&self) -> Value {
        let i = self.inbox.lock().unwrap();
        json!({"pending":self.read().ok().map(|r|r.len()),"sent":i.sent,
            "merged":i.merged,"declined":i.declined,"installed":i.installed})
    }

    pub fn clear(&self) {
        self.inbox.lock().unwrap().offer = None;
    }

    fn current<'a>(inbox: &'a mut Inbox, presentation: u64) -> Option<&'a mut Offer> {
        if inbox
            .offer
            .as_ref()
            .is_some_and(|o| Instant::now() >= o.expires || o.presentation != presentation)
        {
            inbox.offer = None;
        }
        inbox.offer.as_mut()
    }

    pub fn is_visible(&self, presentation: u64) -> bool {
        Self::current(&mut self.inbox.lock().unwrap(), presentation).is_some()
    }

    pub fn prompt(&self, presentation: u64) -> Option<RequestPrompt> {
        Self::current(&mut self.inbox.lock().unwrap(), presentation).map(|o| o.prompt.clone())
    }

    /// Arm voice only after the question has actually had its turn. The next
    /// user turn is the sole opportunity to answer it by voice.
    pub fn arm_voice(&self, presentation: u64, turn: u64, answer: &str) -> bool {
        if let Some(o) = self.inbox.lock().unwrap().offer.as_mut()
            && o.presentation == presentation
            && o.expires > Instant::now()
            && o.request.is_some()
            && asked_parent_question(answer, &o.prompt.question)
        {
            o.voice_turn = Some(turn);
            return true;
        }
        false
    }

    pub(crate) fn bind_voice(&self, presentation: u64, turn: u64) -> Option<Uuid> {
        let mut inbox = self.inbox.lock().unwrap();
        let o = Self::current(&mut inbox, presentation)?;
        (o.voice_turn.take() == Some(turn) && o.request.is_some()).then_some(o.prompt.id)
    }

    pub(crate) fn offer(&self, ctx: &RuntimeContext, output: &mut Value) {
        // screen.act wraps the control result to preserve its own noop/done
        // contract. Expose the same confirmation as a direct sound command.
        let result = if output["result"]["status"] == "no_alternate" {
            &output["result"]
        } else {
            &*output
        };
        let Some(presentation) = result["presentation_id"].as_u64() else {
            return;
        };
        let more = result["status"] == "no_alternate";
        let pack = result["pack_id"]
            .as_str()
            .and_then(|id| ctx.sounds.get_pack(id));
        let Some(raw) = result["subject"].as_str() else {
            return;
        };
        let private = ctx.private_visual_terms();
        let name = match result["qualifier"].as_str() {
            Some(q) => format!("{raw} {q}"),
            None if pack.is_none() => match raw.trim().to_lowercase().as_str() {
                "דרקון" | "дракон" => "dragon",
                "חד קרן" | "единорог" => "unicorn",
                "חייזר" | "инопланетянин" | "пришелец" => "alien",
                "קוסם" | "волшебник" => "wizard",
                "פיה" | "фея" => "fairy",
                "מפלצת" | "монстр" => "monster",
                "חללית" | "космический корабль" => "spaceship",
                "דינוזאור" | "динозавр" => "dinosaur",
                "ציפור" | "птица" => "bird",
                "מסוק" | "הליקופטר" | "вертолёт" => "helicopter",
                "משק כנפיים" | "נפנוף כנפיים" | "взмах крыльев" => {
                    "flap of wings"
                }
                "קרנף" | "носорог" => "rhinoceros",
                "טוקן" | "тукан" => "toucan",
                term => crate::voice::spoken::local_sound_subject(term).unwrap_or(raw),
            }
            .to_owned(),
            None => raw.to_owned(),
        };
        let Some(name) = safe_name(&name.replace('_', " "), &private) else {
            return;
        };
        let lang = normalize_lang_tag(result["reply_lang"].as_str().unwrap_or("en"));
        let (question, send, cancel) = copy(&lang, more);
        let mut inbox = self.inbox.lock().unwrap();
        if !ctx.sessions.is_presentation_current(presentation) {
            return;
        }
        let title = pack
            .as_ref()
            .and_then(|p| p.titles.get(&lang))
            .filter(|text| crate::voice::spoken_variant_label_for_lang(text, &lang))
            .and_then(|text| safe_name(text, &private))
            .unwrap_or_else(|| {
                let (_, he, ru) = crate::pack_index::multilingual_aliases_for(&name);
                match lang.as_str() {
                    "he" if !he.is_empty() => he.split(',').next().unwrap().into(),
                    "ru" if !ru.is_empty() => ru.split(',').next().unwrap().into(),
                    _ => {
                        let mut letters = name.chars();
                        let first = letters.next().unwrap().to_uppercase();
                        format!("{first}{}", letters.as_str())
                    }
                }
            });
        let suggested_hebrew = pack
            .as_ref()
            .and_then(|p| p.titles.get("he"))
            .filter(|s| crate::voice::spoken_variant_label_for_lang(s, "he"))
            .and_then(|text| safe_name(text, &private))
            .or_else(|| {
                let (_, aliases, _) = crate::pack_index::multilingual_aliases_for(&name);
                safe_name(aliases.split(',').next()?, &private)
            });
        let request = SoundRequest {
            id: Uuid::new_v4().to_string(),
            name,
            more,
            pack_id: pack.as_ref().map(|p| p.id.clone()),
            hebrew: suggested_hebrew,
            category: pack
                .and_then(|p| p.category)
                .and_then(|cat| crate::state::try_normalize_pack_category(&cat).map(String::from)),
            draft_id: None,
        };
        output["presentation_id"] = json!(presentation);
        output["reply_lang"] = json!(lang);
        inbox.offer = Some(Offer {
            prompt: RequestPrompt {
                id: Uuid::new_v4(),
                title,
                question: question.into(),
                send: send.into(),
                cancel: cancel.into(),
                rtl: lang == "he",
            },
            request: Some(request),
            lang,
            expires: Instant::now() + ASK_TIME,
            presentation,
            voice_turn: None,
        });
        output["ask_parent"] = json!(question);
        output["hint"] = json!(
            "Ask the question in ask_parent once. The display handles the answer locally. Nothing has been sent or created."
        );
        log::info!(event = "sounds_request_offered", more = more; "Offered a parent request");
    }

    pub(crate) fn answer(
        &self,
        presentation: u64,
        token: &str,
        send: bool,
    ) -> Result<&'static str, &'static str> {
        let mut inbox = self.inbox.lock().unwrap();
        let offer = Self::current(&mut inbox, presentation)
            .filter(|o| o.prompt.id.to_string() == token)
            .ok_or("stale_request")?;
        if !send {
            let status = if offer.request.is_some() {
                "cancelled"
            } else {
                "dismissed"
            };
            inbox.offer = None;
            return Ok(status);
        }
        let request = offer.request.take().ok_or("stale_request")?;
        // A receipt is dismissible, but its ID cannot send a second request.
        offer.prompt.id = Uuid::new_v4();
        offer.voice_turn = None;
        let result = self.read().and_then(|mut requests| {
            if requests
                .iter()
                .any(|r| normalize_subject(&r.name) == normalize_subject(&request.name))
            {
                return Ok("already_requested");
            }
            if requests.len() >= MAX_PENDING {
                return Err("inbox_full");
            }
            requests.push(request);
            self.write(&requests)?;
            Ok("requested")
        });
        let success = result.is_ok();
        offer.prompt.title = match (offer.lang.as_str(), success) {
            ("he", true) => "הבקשה מחכה להורים באפליקציה",
            ("he", false) => "לא הצלחתי לשמור את הבקשה",
            ("ru", true) => "Запрос ждёт родителей в приложении",
            ("ru", false) => "Не удалось сохранить запрос",
            (_, true) => "Request saved for a parent",
            (_, false) => "Couldn’t save the request",
        }
        .into();
        offer.prompt.question.clear();
        offer.prompt.send.clear();
        offer.prompt.cancel.clear();
        offer.expires = Instant::now() + NOTICE_TIME;
        match result {
            Ok("already_requested") => inbox.merged += 1,
            Ok(_) => inbox.sent += 1,
            Err(_) => {}
        }
        log::info!(event = "sounds_request_answer", success = success, merged = result == Ok("already_requested"); "Handled a local answer");
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::voice::activity::ActivityInput;
    use crate::{CallerPrincipal, QuackRuntime, QuackRuntimeConfig};

    #[test]
    fn parent_question_requires_its_own_complete_reply() {
        for lang in ["en", "he", "ru"] {
            for more in [true, false] {
                assert!(asked_parent_question(
                    copy(lang, more).0,
                    question(lang, more)
                ));
                assert!(!asked_parent_question(
                    copy(lang, more).0,
                    question(lang, !more)
                ));
            }
        }
        for words in [
            "Do not ask a parent.",
            "Should I ask for another?",
            "לנגן שוב?",
            "",
        ] {
            assert!(!asked_parent_question(words, question("en", false)));
        }
        for text in [
            "yes?",
            "she said yes",
            "yes no",
            "ok",
            "no, send it",
            "כן, אבל לא",
            "אמא אמרה כן",
            "\"yes\"",
            "да нет",
        ] {
            assert_eq!(spoken_answer(text), None, "{text}");
        }
        for text in ["Yes, please.", "כן בבקשה", "да, пожалуйста"] {
            assert_eq!(spoken_answer(text), Some(true), "{text}");
        }
        for text in ["Cancel", "לא תודה", "нет"] {
            assert_eq!(spoken_answer(text), Some(false));
        }
        for bad in [
            "123",
            "someone@example.com",
            "x/y",
            "a b c d e f",
            "gory murder",
        ] {
            assert!(safe_name(bad, &[]).is_none());
        }
    }

    #[tokio::test]
    async fn requests_bind_once_expire_merge_and_survive_restart() {
        let dir = tempfile::tempdir().unwrap();
        let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();
        let ctx = &rt.ctx;
        let inbox = &ctx.sound_requests;
        let offer = |subject: &str| {
            let pid = ctx.sessions.begin_presentation();
            let mut output = json!({"subject":subject,"status":"cache_miss","presentation_id":pid,"reply_lang":"he"});
            inbox.offer(ctx, &mut output);
            let prompt = inbox.prompt(pid).unwrap();
            assert!(!output.to_string().contains(&prompt.id.to_string()));
            (pid, prompt.id.to_string())
        };
        let (pid, old) = offer("whale");
        let turn = ctx.sessions.current_turn_id();
        assert_eq!(inbox.bind_voice(pid, turn), None);
        assert!(!inbox.arm_voice(pid, turn, question("en", false)));
        assert!(!inbox.arm_voice(pid, turn, question("he", true)));
        assert!(inbox.arm_voice(pid, turn, question("he", false)));
        let mut input = ActivityInput::default();
        input.bind(&rt);
        assert!(input.waits_for_answer());
        assert!(input.resolve(&rt, "she said yes").is_none());
        assert!(inbox.bind_voice(pid, turn).is_none());
        let (other, token) = offer("dragon");
        assert!(!inbox.arm_voice(pid, turn, question("he", false)));
        assert!(inbox.bind_voice(other, turn).is_none());
        assert_eq!(inbox.answer(other, &old, true), Err("stale_request"));
        assert_eq!(inbox.answer(other, &token, false), Ok("cancelled"));
        assert!(inbox.list().unwrap().is_empty());
        let (pid, token) = offer("dragon");
        inbox.inbox.lock().unwrap().offer.as_mut().unwrap().expires = Instant::now();
        assert_eq!(inbox.answer(pid, &token, true), Err("stale_request"));
        assert!(inbox.list().unwrap().is_empty());
        for (name, expected) in [
            ("dragon", "requested"),
            ("Dragon", "already_requested"),
            ("דרקון", "already_requested"),
        ] {
            let (pid, token) = offer(name);
            assert!(inbox.arm_voice(pid, turn, question("he", false)));
            let mut binding = ActivityInput::default();
            binding.bind(&rt);
            let action = binding.resolve(&rt, "כן בבקשה").unwrap();
            let answer = rt
                .invoke(CallerPrincipal::FamilyVoice, action.tool, action.args)
                .await;
            assert_eq!(answer.output["status"], expected);
            assert_eq!(inbox.answer(pid, &token, true), Err("stale_request"));
            assert!(!inbox.diagnostics().to_string().contains(name));
            let notice = inbox.prompt(pid).unwrap();
            let id = notice.id.to_string();
            assert_ne!(id, token);
            assert_eq!(inbox.answer(pid, &id, true), Err("stale_request"));
            assert_eq!(inbox.answer(pid, &id, false), Ok("dismissed"));
        }
        let disk = SoundRequests::new(dir.path());
        let rows = disk.list().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "dragon");
        assert_eq!(rows[0].hebrew.as_deref(), Some("דרקון"));
        assert_eq!(inbox.diagnostics()["merged"], 2);
        assert!(
            disk.prompt(ctx.sessions.current_presentation_id())
                .is_none()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&disk.path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        assert!(rt.ctx.jobs.list(None, None).jobs.is_empty());
    }

    #[tokio::test]
    async fn household_sound_creation_and_untrusted_answers_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let rt = QuackRuntime::new(QuackRuntimeConfig::new(dir.path())).unwrap();
        for principal in [
            CallerPrincipal::FamilyVoice,
            CallerPrincipal::TouchUi,
            CallerPrincipal::ExternalMcp,
            CallerPrincipal::FamilyPeer,
        ] {
            for tool in ["sounds.create", "sounds.remix", "sounds.answer_request"] {
                assert!(!rt.list_tools(principal).iter().any(|t| t.name() == tool));
                for wire in [tool.to_owned(), tool.replace('.', "_")] {
                    let result = rt.invoke(principal, &wire, json!({
                        "subject":"dragon", "send":true, "offer":"guess", "instruction":"green"
                    })).await;
                    assert!(!result.ok, "{principal:?} {wire}");
                }
            }
        }
        assert!(rt.ctx.jobs.list(None, None).jobs.is_empty());
        assert!(rt.ctx.sound_requests.list().unwrap().is_empty());
    }
}
