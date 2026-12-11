// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Guy Dahan

//! A paired LAN display admits either its own wake or this handset's turn.
//! A lease only suppresses competing wakes. It never invokes a display tool.

use super::{HomePeerEndpoint, sanitize_peer_base_url};
use quack_agent::mobile_priority::{
    VOICE_CLAIM_TTL, VoiceClaimAction, VoiceClaimReply, VoiceClaimRequest,
};
use std::time::Duration;
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep_until, timeout_at};

const CONNECT_TIMEOUT: Duration = Duration::from_millis(300);
const REQUEST_TIMEOUT: Duration = Duration::from_millis(1500);
const RELEASE_TIMEOUT: Duration = Duration::from_millis(450);

fn build_claim_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| format!("claim http client init failed: {e}"))
}

pub(super) struct DisplayClaims {
    client: reqwest::Client,
    turn_id: String,
    peers: Vec<HomePeerEndpoint>,
    confirmed: Vec<HomePeerEndpoint>,
    valid_until: Instant,
}

impl DisplayClaims {
    pub(super) fn new(
        _client: reqwest::Client,
        turn_id: String,
        peers: Vec<HomePeerEndpoint>,
    ) -> Result<Self, String> {
        let mut lan = Vec::new();
        for mut peer in peers.into_iter().filter(|p| p.is_lan) {
            peer.base_url = sanitize_peer_base_url(&peer.base_url)?;
            if !lan
                .iter()
                .any(|p: &HomePeerEndpoint| p.base_url == peer.base_url)
            {
                lan.push(peer);
            }
        }
        if !lan.is_empty() && turn_id.trim().is_empty() {
            return Err("missing voice claim ID".into());
        }
        Ok(Self {
            client: build_claim_client()?,
            turn_id,
            peers: lan,
            confirmed: Vec::new(),
            valid_until: Instant::now(),
        })
    }

    async fn request(
        &self,
        peers: &[HomePeerEndpoint],
        action: VoiceClaimAction,
    ) -> Vec<(HomePeerEndpoint, Option<bool>)> {
        let mut jobs = JoinSet::new();
        let req_timeout = match action {
            VoiceClaimAction::Release => RELEASE_TIMEOUT,
            VoiceClaimAction::Acquire | VoiceClaimAction::Renew => REQUEST_TIMEOUT,
        };
        for peer in peers.iter().cloned() {
            let request = self
                .client
                .post(format!("{}/api/voice/claim", peer.base_url))
                .bearer_auth(&peer.bearer_token)
                .timeout(req_timeout)
                .json(&VoiceClaimRequest {
                    action,
                    turn_id: self.turn_id.clone(),
                });
            jobs.spawn(async move {
                // An unreachable/off-LAN, unpaired, remote-only, or older display cannot
                // arbitrate this LAN turn (fail open on TCP connect errors / 401 / 403 / 404 / 405).
                // A TCP-reachable display that hangs or returns 5xx/invalid JSON must not grant.
                let reply = match request.send().await {
                    Err(err) if err.is_connect() => None,
                    Err(_) => Some(false),
                    Ok(resp) if matches!(resp.status().as_u16(), 401 | 403 | 404 | 405) => None,
                    Ok(resp) if resp.status().is_success() => Some(
                        resp.json::<VoiceClaimReply>()
                            .await
                            .is_ok_and(|r| r.granted),
                    ),
                    Ok(_) => Some(false),
                };
                (peer, reply)
            });
        }
        let mut replies = Vec::new();
        while let Some(result) = jobs.join_next().await {
            if let Ok(reply) = result {
                replies.push(reply);
            }
        }
        replies
    }

    pub(super) async fn acquire(&mut self) -> bool {
        self.valid_until = Instant::now() + VOICE_CLAIM_TTL;
        let results = self.request(&self.peers, VoiceClaimAction::Acquire).await;
        if results.iter().any(|(_, reply)| *reply == Some(false)) {
            // Release even when the acquire acknowledgement was lost in transit.
            self.release().await;
            return false;
        }
        // Offline displays and older firmware have no admission service.
        self.confirmed = results
            .into_iter()
            .filter_map(|(peer, reply)| (reply == Some(true)).then_some(peer))
            .collect();
        true
    }

    pub(super) async fn lost(&self) {
        if self.confirmed.is_empty() {
            return std::future::pending().await;
        }
        let mut valid_until = self.valid_until;
        loop {
            sleep_until(valid_until - VOICE_CLAIM_TTL * 2 / 3).await;
            let sent = Instant::now();
            // A suspended handset must stop if the display could already have admitted a wake.
            if sent >= valid_until {
                return;
            }
            let Ok(replies) = timeout_at(
                valid_until,
                self.request(&self.confirmed, VoiceClaimAction::Renew),
            )
            .await
            else {
                return;
            };
            if replies.len() != self.confirmed.len()
                || replies.iter().any(|(_, granted)| *granted != Some(true))
            {
                return;
            }
            valid_until = sent + VOICE_CLAIM_TTL;
        }
    }

    pub(super) async fn release(&self) {
        // Include peers whose acquire acknowledgement was lost. The UUID fences later turns.
        self.request(&self.peers, VoiceClaimAction::Release).await;
    }
}
