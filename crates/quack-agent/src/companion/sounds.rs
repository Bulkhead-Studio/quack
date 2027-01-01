// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2027 Guy Dahan

//! Owner-only, authenticated Companion routes. The display has no provider
//! credentials for this flow and never sees a preview or a rejected candidate.

use super::{CompanionState, HttpResponse, ParsedRequest};
use crate::sounds_pipeline::ReviewedPack;
use serde::Deserialize;
use serde_json::json;

fn error(status: &'static str, code: &'static str) -> HttpResponse {
    HttpResponse::json(status, json!({"error":code}))
}

pub(super) fn list(state: &CompanionState) -> HttpResponse {
    match state.runtime.ctx.sound_requests.list() {
        Ok(requests) => HttpResponse::json("200 OK", json!({"requests":requests})),
        Err(code) => error("503 Service Unavailable", code),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Decision {
    id: String,
    action: String,
    draft_id: Option<String>,
}

pub(super) async fn decide(state: &CompanionState, req: &ParsedRequest) -> HttpResponse {
    let Ok(d) = serde_json::from_slice::<Decision>(&req.body) else {
        return error("400 Bad Request", "invalid_decision");
    };
    let (draft, expected) = match (d.action.as_str(), d.draft_id.as_deref()) {
        ("prepare", Some(id)) => (Some(id), None),
        ("decline", id) => (None, id),
        _ => return error("400 Bad Request", "invalid_decision"),
    };
    let requests = &state.runtime.ctx.sound_requests;
    let _guard = requests.publication.lock().await;
    match requests.decide(&d.id, draft, expected) {
        Ok(()) => HttpResponse::json("200 OK", json!({"ok":true})),
        Err(code) => error("409 Conflict", code),
    }
}

pub(super) async fn publish(state: &CompanionState, req: &ParsedRequest) -> HttpResponse {
    let Ok(package) = serde_json::from_slice::<ReviewedPack>(&req.body) else {
        return error("400 Bad Request", "invalid_package");
    };
    let ctx = &state.runtime.ctx;
    let _guard = ctx.sound_requests.publication.lock().await;
    let Ok(requests) = ctx.sound_requests.list() else {
        return error("503 Service Unavailable", "inbox_unavailable");
    };
    let request = package.request_id.clone();
    match ctx
        .sounds_pipeline
        .install_reviewed(package, requests, ctx.private_visual_terms())
        .await
    {
        Ok(installed) => {
            state.mark_ui_dirty();
            if (installed || request.is_some())
                && ctx.sound_requests.installed(request.as_deref()).is_err()
            {
                return error("503 Service Unavailable", "inbox_unavailable");
            }
            HttpResponse::json("200 OK", json!({"ok":true,"installed":installed}))
        }
        Err(code) => {
            log::warn!(event="sounds_owner_install_rejected", reason=code; "Reviewed sound package rejected");
            let status = match code {
                "request_changed" | "draft_changed" => "409 Conflict",
                "storage_unavailable" => "503 Service Unavailable",
                _ => "422 Unprocessable Entity",
            };
            error(status, code)
        }
    }
}
