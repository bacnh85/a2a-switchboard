use crate::state::{now, AppState, PeerKind, PeerState};
use futures_util::stream::StreamExt as _;
use reqwest::StatusCode;
use std::sync::atomic::Ordering;

enum ProbeOutcome {
    Healthy,
    NotFound(String),
    Unhealthy(String),
}

async fn probe_card_url(app: &AppState, target: &str, ut: Option<&str>) -> ProbeOutcome {
    let allow_loopback = app.allow_loopback_urls.load(Ordering::Relaxed);
    if let Err(msg) = crate::state::check_egress_url(target, allow_loopback).await {
        return ProbeOutcome::Unhealthy(pe_msg_trunc(&format!("egress blocked: {msg}")));
    }
    let mut req = app
        .http
        .get(target)
        .timeout(std::time::Duration::from_secs(5));
    if let Some(tok) = ut {
        req = req.bearer_auth(tok);
    }
    match req.send().await {
        Ok(r) if r.status().is_success() => ProbeOutcome::Healthy,
        Ok(r) if r.status() == StatusCode::NOT_FOUND => {
            ProbeOutcome::NotFound(format!("probe: HTTP {}", r.status()))
        }
        Ok(r) => ProbeOutcome::Unhealthy(format!("probe: HTTP {}", r.status())),
        Err(e) => ProbeOutcome::Unhealthy(pe_msg_trunc(&format!("probe: {e}"))),
    }
}

/// Periodically probe each accepted peer's agent card; feed health + last_seen.
pub fn spawn(app: AppState, interval_sec: u64) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(interval_sec.max(1)));
        loop {
            tick.tick().await;
            let targets: Vec<(String, String, Option<String>)> = app
                .inner
                .read()
                .await
                .peers
                .iter()
                // Humans have no upstream endpoint to probe.
                .filter(|p| p.state == PeerState::Accepted && p.kind != PeerKind::Human)
                .map(|p| (p.name.clone(), p.url.clone(), p.upstream_token.clone()))
                .collect();
            futures_util::stream::iter(targets)
                .for_each_concurrent(8, |(name, base, ut)| {
                    let app = app.clone();
                    async move {
                        // Channel peers may be unreachable by URL by construction —
                        // a live channel IS the health signal.
                        if app.channels.has(&name) {
                            apply_health(&app, &name, true, None).await;
                            return;
                        }
                        let base_trimmed = base.trim_end_matches('/');
                        let primary = format!("{base_trimmed}/.well-known/agent-card.json");
                        let outcome = match probe_card_url(&app, &primary, ut.as_deref()).await {
                            ProbeOutcome::NotFound(_) => {
                                let fallback = format!("{base_trimmed}/.well-known/agent.json");
                                match probe_card_url(&app, &fallback, ut.as_deref()).await {
                                    ProbeOutcome::NotFound(msg) | ProbeOutcome::Unhealthy(msg) => {
                                        ProbeOutcome::Unhealthy(msg)
                                    }
                                    ProbeOutcome::Healthy => ProbeOutcome::Healthy,
                                }
                            }
                            other => other,
                        };
                        match outcome {
                            ProbeOutcome::Healthy => apply_health(&app, &name, true, None).await,
                            ProbeOutcome::Unhealthy(msg) => set_unhealthy(&app, &name, &msg).await,
                            ProbeOutcome::NotFound(_) => {}
                        }
                    }
                })
                .await;
        }
    });
}

/// Set health + last_seen/last_error for one peer; emits a `peers` event only
/// when `healthy` actually flips (probe writes run every tick — per-tick
/// events would spam the SSE stream). pub for integration tests.
pub async fn apply_health(app: &AppState, name: &str, ok: bool, err: Option<String>) {
    // Probe writes run every heartbeat tick: emit a peers event only when the
    // healthy value actually FLIPS, or a stable fleet spams the SSE stream.
    let flipped = {
        let mut inner = app.inner.write().await;
        if let Some(p) = inner.peers.iter_mut().find(|p| p.name == name) {
            let was = p.healthy;
            p.healthy = Some(ok);
            p.last_error = err;
            p.last_probe_ts = Some(now());
            if ok {
                p.last_ok_ts = Some(now());
            }
            if ok {
                p.last_seen = Some(now());
            }
            was != Some(ok)
        } else {
            false
        }
    };
    if flipped {
        app.emit_peers("health", name);
    }
}

async fn set_unhealthy(app: &AppState, name: &str, msg: &str) {
    apply_health(app, name, false, Some(msg.to_string())).await;
}

fn pe_msg_trunc(s: &str) -> String {
    s.chars().take(200).collect()
}
