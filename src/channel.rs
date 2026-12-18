use crate::peers::{may_manage, resolve_caller};
use crate::state::{fingerprint, now, AppState, PeerState};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::IntoResponse;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::convert::Infallible;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, RwLock};
use std::task::{Context, Poll};
use tokio::sync::{mpsc, oneshot};

/// Per-peer broadcast depth. Lagged senders now yield 503 (retryable), not a
/// dropped envelope.
const CHANNEL_CAP: usize = 256;

/// Max decoded channel body (matches MAX_PROXY_BYTES on the direct path).
pub const MAX_CHANNEL_BODY: usize = 4 * 1024 * 1024;
/// base64 size that can decode to at most MAX_CHANNEL_BODY bytes.
const MAX_B64: usize = MAX_CHANNEL_BODY * 4 / 3 + 4;

/// One request pushed down a peer's channel.
#[derive(Debug, Clone, Serialize)]
pub struct Envelope {
    pub id: u64,
    pub method: String,
    pub path: String,
    pub query: Option<String>,
    /// Hop-by-hop + auth headers already stripped by the proxy.
    pub headers: HashMap<String, String>,
    /// Base64 body (binary-safe over SSE text frames).
    pub body_b64: String,
    /// Per-connection secret proving this envelope went down OUR channel.
    pub chan_secret: String,
}

/// One response posted back by the peer.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RespEnvelope {
    pub id: u64,
    pub status: u16,
    pub headers: HashMap<String, String>,
    pub body_b64: String,
    /// Must match the secret we embedded in the envelope (channel binding).
    pub chan_secret: String,
}

/// Correlation slot: (peer name the id was issued to, channel secret, completion sender).
struct Pending {
    peer: String,
    chan_secret: String,
    tx: oneshot::Sender<RespEnvelope>,
}

/// A live channel: bounded mpsc sender (try_send: Full = lag 503, Closed = 502)
/// + per-connection secret.
struct ChannelSlot {
    tx: mpsc::Sender<Envelope>,
    secret: String,
}

#[derive(Default)]
pub struct Channels {
    /// peer name → live channel (bound by channel_open)
    peers: RwLock<HashMap<String, ChannelSlot>>,
    /// correlation id → pending slot (single-use, removed on resolve)
    pending: Mutex<HashMap<u64, Pending>>,
    next_id: AtomicU64,
}

impl Channels {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn has(&self, name: &str) -> bool {
        self.peers.read().unwrap().contains_key(name)
    }

    /// Number of live peer channels (metrics gauge).
    pub fn len(&self) -> usize {
        self.peers.read().unwrap().len()
    }

    /// True when no peer holds a live channel.
    pub fn is_empty(&self) -> bool {
        self.peers.read().unwrap().is_empty()
    }

    /// Bind (or replace) the channel for a peer. Returns the receiver, a
    /// sender clone for disconnect detection, and the per-connection secret
    /// the peer must echo on every response POST.
    pub fn bind(&self, name: &str) -> (mpsc::Receiver<Envelope>, mpsc::Sender<Envelope>, String) {
        let (tx, rx) = mpsc::channel(CHANNEL_CAP);
        let mut secret = [0u8; 32];
        rand::rng().fill_bytes(&mut secret);
        let secret = hex(&secret);
        let replaced = self.peers.write().unwrap().insert(
            name.to_string(),
            ChannelSlot {
                tx: tx.clone(),
                secret: secret.clone(),
            },
        );
        if let Some(old) = replaced {
            drop(old.tx);
            self.fail_peer(name, &old.secret);
        }
        (rx, tx, secret)
    }

    /// Drop the channel ONLY if its live slot still matches `secret`,
    /// failing any pending requests for `(name, secret)` immediately (502).
    pub fn drop_if_secret(&self, name: &str, secret: &str) -> bool {
        let removed = {
            let mut peers = self.peers.write().unwrap();
            if peers.get(name).is_some_and(|s| s.secret == secret) {
                peers.remove(name)
            } else {
                None
            }
        };
        if let Some(slot) = removed {
            drop(slot.tx);
            self.fail_peer(name, secret);
            true
        } else {
            false
        }
    }

    /// Unconditionally drop any live channel for `name` and fail its pending requests (502).
    pub fn drop_all(&self, name: &str) {
        let slot = self.peers.write().unwrap().remove(name);
        if let Some(slot) = slot {
            drop(slot.tx);
            self.fail_peer(name, &slot.secret);
        }
    }

    /// Drop the channel; fail its pending requests immediately (502).
    pub fn drop(&self, name: &str) {
        self.drop_all(name);
    }

    /// Remove a pending correlation slot if still present (used on timeout/cancellation).
    pub fn cancel_pending(&self, id: u64) {
        self.pending.lock().unwrap().remove(&id);
    }

    /// Fail all pending requests for (peer, secret) — resolve NOW with 502
    /// instead of letting callers hang for the full 600s.
    fn fail_peer(&self, peer: &str, secret: &str) {
        let mut pending = self.pending.lock().unwrap();
        let doomed: Vec<u64> = pending
            .iter()
            .filter(|(_, p)| p.peer == peer && p.chan_secret == secret)
            .map(|(id, _)| *id)
            .collect();
        for id in doomed {
            if let Some(p) = pending.remove(&id) {
                let _ = p.tx.send(RespEnvelope {
                    id,
                    status: 502,
                    headers: HashMap::new(),
                    body_b64: base64_encode(b"{\"error\":\"peer channel closed\"}"),
                    chan_secret: p.chan_secret.clone(),
                });
            }
        }
    }

    /// Push a request down the channel. Returns the correlation id and completion receiver.
    pub fn deliver(
        &self,
        name: &str,
        env_head: EnvelopeHead,
    ) -> Option<(u64, oneshot::Receiver<RespEnvelope>)> {
        let peers = self.peers.read().unwrap();
        let slot = peers.get(name)?;
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (otx, orx) = oneshot::channel();
        let env = Envelope {
            id,
            method: env_head.method,
            path: env_head.path,
            query: env_head.query,
            headers: env_head.headers,
            body_b64: env_head.body_b64,
            chan_secret: slot.secret.clone(),
        };
        match slot.tx.try_send(env) {
            Ok(_) => {
                self.pending.lock().unwrap().insert(
                    id,
                    Pending {
                        peer: name.to_string(),
                        chan_secret: slot.secret.clone(),
                        tx: otx,
                    },
                );
                Some((id, orx))
            }
            Err(mpsc::error::TrySendError::Full(_)) => {
                // Slow consumer: queue full. Retryable 503, resolved now.
                self.pending.lock().unwrap().insert(
                    id,
                    Pending {
                        peer: name.to_string(),
                        chan_secret: slot.secret.clone(),
                        tx: otx,
                    },
                );
                let _ = self.resolve_err(&id, 503, "peer channel lagging");
                Some((id, orx))
            }
            Err(mpsc::error::TrySendError::Closed(_)) => None,
        }
    }

    /// Resolve a pending id immediately with an error status (used for lag).
    fn resolve_err(&self, id: &u64, status: u16, msg: &str) -> bool {
        let mut pending = self.pending.lock().unwrap();
        if let Some(p) = pending.remove(id) {
            let body = format!("{{\"error\":\"{msg}\"}}");
            let _ = p.tx.send(RespEnvelope {
                id: *id,
                status,
                headers: HashMap::new(),
                body_b64: base64_encode(body.as_bytes()),
                chan_secret: p.chan_secret.clone(),
            });
            true
        } else {
            false
        }
    }

    /// Resolve a pending id. The responder must present the channel secret of
    /// the channel the request was delivered on — a shared-token peer cannot
    /// answer another peer's requests.
    pub fn respond(&self, name: &str, resp: RespEnvelope) -> bool {
        let mut pending = self.pending.lock().unwrap();
        match pending.get(&resp.id) {
            Some(p) if p.peer == name && p.chan_secret == resp.chan_secret => {
                let p = pending.remove(&resp.id).unwrap();
                p.tx.send(resp).is_ok()
            }
            _ => false,
        }
    }
}

/// Envelope minus correlation id + channel secret (allocated at deliver-time).
pub struct EnvelopeHead {
    pub method: String,
    pub path: String,
    pub query: Option<String>,
    pub headers: HashMap<String, String>,
    pub body_b64: String,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn base64_encode(data: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(data)
}

#[derive(Deserialize)]
pub struct ChannelQuery {
    pub name: String,
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

/// GET /channel?name=<peer> — SSE: peer holds this open to receive proxied
/// requests. The name is REQUIRED and must be the caller's OWN peer: the
/// caller is resolved via per-peer caller token (or, for legacy entries
/// without one, the exact shared token that registered the peer). A shared
/// token held by another registrant must never replace a peer's live channel
/// (issue #3). The `hello` event carries the per-connection secret the peer
/// must echo.
pub async fn channel_open(
    State(app): State<AppState>,
    axum::extract::Query(q): axum::extract::Query<ChannelQuery>,
    crate::auth::ClientIp(ip): crate::auth::ClientIp,
    headers: HeaderMap,
) -> axum::response::Response {
    let Some(token) = crate::auth::extract_token(&headers) else {
        return crate::auth::unauthorized();
    };
    let caller = match resolve_caller(&app, &token).await {
        Some(c) => c,
        None => return crate::auth::unauthorized(),
    };
    let fp = fingerprint(&token);
    let name = {
        let ts = now();
        let mut inner = app.inner.write().await;
        match inner.peers.iter_mut().find(|p| p.name == q.name) {
            Some(p) if may_manage(&caller, p, &fp) => {
                if p.state != PeerState::Accepted {
                    return (StatusCode::FORBIDDEN, "peer is not accepted").into_response();
                }
                // Record the peer's real source IP and mark it healthy before
                // binding the channel so there is no `.await` between `bind`
                // and `CleanupStream` wrapping.
                p.last_ip = Some(ip.clone());
                p.healthy = Some(true);
                p.last_seen = Some(ts);
                p.last_ok_ts = Some(ts);
                p.last_error = None;
                p.name.clone()
            }
            Some(_) => {
                return (StatusCode::FORBIDDEN, "peer name does not match this token")
                    .into_response()
            }
            None => return (StatusCode::NOT_FOUND, "unknown peer").into_response(),
        }
    };

    let (rx, tx, secret) = app.channels.bind(&name);
    // Drop our local sender clone so the slot in `app.channels` holds the sole
    // sender; `drop_all` / `drop_if_secret` / re-bind then immediately closes `rx` on next recv.
    drop(tx);
    tracing::info!("channel open: {name}");
    app.emit_peers("channel", &name);
    let stream_secret = secret.clone();
    let stream = async_stream::stream! {
        yield Ok::<Event, Infallible>(Event::default().event("hello").data(stream_secret));
        let mut rx = rx;
        loop {
            match tokio::time::timeout(std::time::Duration::from_secs(15), rx.recv()).await {
                Ok(Some(env)) => {
                    let data = serde_json::to_string(&env).unwrap_or_default();
                    yield Ok(Event::default().event("request").data(data));
                }
                Ok(None) => break,
                Err(_) => {
                    yield Ok(Event::default().event("ping").data("keepalive"));
                }
            }
        }
    };
    let cleaned = CleanupStream {
        inner: Box::pin(stream),
        app: app.clone(),
        name,
        secret,
    };
    Sse::new(cleaned)
        .keep_alive(KeepAlive::new().interval(std::time::Duration::from_secs(15)))
        .into_response()
}

/// Wraps the SSE stream so that ANY termination — normal end, client
/// disconnect, axum body drop — runs channel cleanup + fails pending
/// requests immediately instead of leaving callers to the 600s timeout.
struct CleanupStream<S> {
    inner: Pin<Box<S>>,
    app: AppState,
    name: String,
    secret: String,
}

impl<S: futures_util::Stream<Item = Result<Event, Infallible>>> futures_util::Stream
    for CleanupStream<S>
{
    type Item = Result<Event, Infallible>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.inner.as_mut().poll_next(cx)
    }
}

impl<S> Drop for CleanupStream<S> {
    fn drop(&mut self) {
        tracing::info!("channel drop: {}", self.name);
        if self.app.channels.drop_if_secret(&self.name, &self.secret) {
            self.app.emit_peers("channel", &self.name);
        }
    }
}

/// POST /channel/response/{id}?name=<peer> — peer posts the answer for a
/// delivered request. `name` is required and the body must carry the
/// channel secret from the request's envelope (per-connection binding).
pub async fn channel_response(
    State(app): State<AppState>,
    crate::auth::ClientIp(ip): crate::auth::ClientIp,
    axum::extract::Query(q): axum::extract::Query<ChannelQuery>,
    Path(id): Path<u64>,
    headers: HeaderMap,
    axum::Json(resp): axum::Json<RespEnvelope>,
) -> axum::response::Response {
    if !app.limiter.allow(&ip, 120) {
        return crate::auth::too_many();
    }
    let Some(token) = crate::auth::extract_token(&headers) else {
        return crate::auth::unauthorized();
    };
    let caller = match resolve_caller(&app, &token).await {
        Some(c) => c,
        None => return crate::auth::unauthorized(),
    };
    let fp = fingerprint(&token);
    let name_ok = {
        let inner = app.inner.read().await;
        match inner.peers.iter().find(|p| p.name == q.name) {
            Some(p) => p.state == PeerState::Accepted && may_manage(&caller, p, &fp),
            None => false,
        }
    };
    if !name_ok {
        return (StatusCode::FORBIDDEN, "peer name does not match this token").into_response();
    }
    if resp.id != id {
        return (StatusCode::UNPROCESSABLE_ENTITY, "id mismatch").into_response();
    }
    // Size guard BEFORE any decode/allocation downstream.
    if resp.body_b64.len() > MAX_B64 {
        return (StatusCode::PAYLOAD_TOO_LARGE, "channel response too large").into_response();
    }
    let ok = app.channels.respond(&q.name, resp);
    if ok {
        StatusCode::OK.into_response()
    } else {
        (
            StatusCode::NOT_FOUND,
            "unknown, expired, or foreign request id",
        )
            .into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_head() -> EnvelopeHead {
        EnvelopeHead {
            method: "POST".into(),
            path: "/".into(),
            query: None,
            headers: HashMap::new(),
            body_b64: String::new(),
        }
    }

    #[tokio::test]
    async fn rebind_fails_old_pending_and_drop_if_secret_is_guarded() {
        let ch = Channels::new();
        let (_rx1, tx1, sec1) = ch.bind("agent-a");
        drop(tx1);

        let (id1, rx_resp1) = ch.deliver("agent-a", sample_head()).expect("deliver 1");
        // Rebinding fails pending requests on the superseded channel immediately with 502.
        let (_rx2, tx2, sec2) = ch.bind("agent-a");
        drop(tx2);
        assert_ne!(sec1, sec2);

        let resp1 = rx_resp1.await.expect("502 on replaced channel");
        assert_eq!(resp1.id, id1);
        assert_eq!(resp1.status, 502);

        // Stale drop_if_secret with old secret must NOT drop the new live channel.
        assert!(!ch.drop_if_secret("agent-a", &sec1));
        assert!(ch.has("agent-a"));

        // Matching secret drops it and returns true.
        assert!(ch.drop_if_secret("agent-a", &sec2));
        assert!(!ch.has("agent-a"));
    }

    #[test]
    fn cancel_pending_removes_correlation_slot() {
        let ch = Channels::new();
        let (_rx, tx, sec) = ch.bind("agent-b");
        drop(tx);
        let (id, _orx) = ch.deliver("agent-b", sample_head()).expect("deliver");
        ch.cancel_pending(id);
        assert!(!ch.respond(
            "agent-b",
            RespEnvelope {
                id,
                status: 200,
                headers: HashMap::new(),
                body_b64: String::new(),
                chan_secret: sec,
            },
        ));
    }
}
