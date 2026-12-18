use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::{broadcast, RwLock};

pub const RING_CAP: usize = 1000;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PeerState {
    Pending,
    Accepted,
    Revoked,
}

/// What a registered identity is. Agents are callable upstream A2A
/// endpoints; humans are operator identities that call THROUGH the gateway
/// (their caller_token is the credential shared with the gateway).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum PeerKind {
    #[default]
    Agent,
    Human,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Peer {
    pub name: String,
    #[serde(default)]
    pub kind: PeerKind,
    /// Pinned upstream A2A endpoint. The ONLY url the proxy will ever call
    /// (deny-by-default egress). Humans never proxy anywhere — sentinel value.
    pub url: String,
    /// Agent Card as submitted at registration, stored verbatim.
    pub card: serde_json::Value,
    pub state: PeerState,
    /// sha256 of the token presented at registration. Identifies the registrant.
    pub fingerprint: String,
    /// Token the gateway presents when proxying TO this peer (optional).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_token: Option<String>,
    /// Unique per-peer token for CALLING through this gateway (caller
    /// identity). Issued at registration; resolves the caller to this peer
    /// name even when the shared gateway token is used for auth.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_token: Option<String>,
    pub registered_at: i64,
    #[serde(default)]
    pub last_seen: Option<i64>,
    /// Source IP of the peer's most recent successful exchange (register,
    /// proxied request, or reverse channel). Captured from the TCP peer
    /// address; display-only, never used for auth.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_ip: Option<String>,
    /// Source IP seen at registration time (the address the peer registered
    /// from). Useful to spot NAT'd/firewalled peers registering via a relay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reg_ip: Option<String>,
    #[serde(default)]
    pub healthy: Option<bool>,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub auto_accepted: bool,
    /// Last health-probe attempt (success or failure) — epoch seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_probe_ts: Option<i64>,
    /// Last health probe that SUCCEEDED — "unreachable since" anchor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_ok_ts: Option<i64>,
}

impl Peer {
    /// Askama-friendly formatted registration time.
    pub fn registered_at_dt(&self) -> String {
        fmt_dt(self.registered_at)
    }
    /// Askama-friendly formatted last-seen (empty when never seen).
    pub fn last_seen_dt(&self) -> String {
        self.last_seen
            .map(fmt_dt)
            .unwrap_or_else(|| "—".to_string())
    }
    /// Last-seen IP or placeholder.
    pub fn last_ip_str(&self) -> String {
        self.last_ip.clone().unwrap_or_else(|| "—".to_string())
    }
    /// Registration source IP or placeholder.
    pub fn reg_ip_str(&self) -> String {
        self.reg_ip.clone().unwrap_or_else(|| "—".to_string())
    }
    pub fn state_str(&self) -> &'static str {
        match self.state {
            PeerState::Pending => "pending",
            PeerState::Accepted => "accepted",
            PeerState::Revoked => "revoked",
        }
    }
    pub fn kind_str(&self) -> &'static str {
        match self.kind {
            PeerKind::Agent => "agent",
            PeerKind::Human => "human",
        }
    }
    /// Short human summary of the agent card (first line of description).
    pub fn card_summary(&self) -> String {
        self.card
            .get("description")
            .and_then(|d| d.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| "no card".to_string())
    }
    /// Askama-friendly last-ok probe time (placeholder when never probed).
    pub fn last_ok_dt(&self) -> String {
        self.last_ok_ts.map(fmt_dt).unwrap_or_else(|| "—".into())
    }
    /// Askama-friendly last probe time (placeholder when never probed).
    pub fn last_probe_dt(&self) -> String {
        self.last_probe_ts.map(fmt_dt).unwrap_or_else(|| "—".into())
    }
}

/// Chat room: a named group of peers + humans. Created from the admin UI;
/// sends fan out to agent members as A2A message/send calls.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Room {
    pub id: String,
    pub name: String,
    pub members: Vec<String>,
    pub created_by: String,
    pub created_at: i64,
}

impl Room {
    pub fn created_at_dt(&self) -> String {
        fmt_dt(self.created_at)
    }
}

/// Human latency: `812 ms` · `5.4 s` · `38 s` · `3m 05s` · `1h 02m`.
pub fn fmt_ms(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms} ms")
    } else if ms < 10_000 {
        format!("{:.1} s", ms as f64 / 1_000.0)
    } else if ms < 60_000 {
        format!("{} s", ms / 1_000)
    } else if ms < 3_600_000 {
        format!("{}m {:02}s", ms / 60_000, (ms % 60_000) / 1_000)
    } else {
        format!("{}h {:02}m", ms / 3_600_000, (ms % 3_600_000) / 60_000)
    }
}

/// Human bytes: `271 B` · `1.2 kB` · `3.4 MB` · `1.1 GB`.
pub fn fmt_bytes(b: u64) -> String {
    const K: u64 = 1024;
    if b < K {
        return format!("{b} B");
    }
    let (v, u) = if b < K * K {
        (b as f64 / K as f64, "kB")
    } else if b < K * K * K {
        (b as f64 / (K * K) as f64, "MB")
    } else {
        (b as f64 / (K * K * K) as f64, "GB")
    };
    format!("{v:.1} {u}")
}

/// Nearest-rank percentile over a pre-sorted slice (0 for empty).
pub fn percentile(sorted: &[u64], p: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = (sorted.len() * p / 100).min(sorted.len() - 1);
    sorted[idx]
}

/// One messenger bubble. `conv` is "dm:<a>|<b>" (sorted name pair) or
/// "room:<id>". Persisted to chat.jsonl + in-memory ring + SSE broadcast.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub id: u64,
    pub ts: i64,
    pub conv: String,
    pub src: String,
    pub text: String,
    /// "chat" = participant bubble, "system" = roster/delivery events.
    pub kind: String,
    /// "ok" | "err"
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl ChatMessage {
    pub fn ts_dt(&self) -> String {
        fmt_dt(self.ts)
    }
    pub fn is_err(&self) -> bool {
        self.status == "err"
    }
    pub fn is_system(&self) -> bool {
        self.kind == "system"
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Persisted {
    gateway_token: String,
    bootstrap_token: String,
    #[serde(default)]
    peers: Vec<Peer>,
    #[serde(default)]
    rooms: Vec<Room>,
    #[serde(default)]
    admin: Option<AdminCred>,
}

/// Peer-registry/health change signal for the admin UI live updates
/// (assets/live.js). kinds: register|accept|reject|revoke|delete|health.
#[derive(Clone, serde::Serialize)]
pub struct PeerEvent {
    pub kind: String,
    pub name: String,
}

/// Chat control-plane event for the admin UI (SSE `chat_typing`): a human
/// is typing in `conv`.
#[derive(Clone, serde::Serialize)]
pub struct TypingEvent {
    pub conv: String,
    pub src: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RouteEntry {
    pub ts: i64,
    pub src: String,
    pub dst: String,
    pub method: String,
    pub status: u16,
    pub bytes: u64,
    pub latency_ms: u64,
    /// JSON-RPC method from the request body (audit; None for non-RPC calls).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rpc_method: Option<String>,
    /// JSON-RPC request id (audit correlation).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rpc_id: Option<String>,
    /// Redacted, capped preview of the request params (audit trail).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    /// Redacted, capped preview of the response result (audit trail).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resp_preview: Option<String>,
    /// A2A task lifecycle state from the response (`result.status.state`),
    /// or "error" on a JSON-RPC error response (audit).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_state: Option<String>,
    /// A2A task id from the response (`result.id` when the result is a task),
    /// tying routed exchanges to the task inbox.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    /// A2A context id from the request (`params.message.contextId`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_id: Option<String>,
}

impl RouteEntry {
    /// Askama-friendly formatted timestamp (local date-time).
    pub fn ts_dt(&self) -> String {
        fmt_dt(self.ts)
    }
    /// Method shown in the UI: JSON-RPC method when captured, else HTTP method.
    pub fn method_display(&self) -> &str {
        self.rpc_method.as_deref().unwrap_or(&self.method)
    }
    /// Human latency (`812 ms`, `5.4 s`, `3m 05s`).
    pub fn latency_human(&self) -> String {
        fmt_ms(self.latency_ms)
    }
    /// Human payload size (`271 B`, `1.2 kB`).
    pub fn bytes_human(&self) -> String {
        fmt_bytes(self.bytes)
    }
    /// A2A task state for display: `TASK_STATE_COMPLETED` → `completed`.
    pub fn task_state_display(&self) -> String {
        self.task_state
            .as_deref()
            .unwrap_or_default()
            .trim_start_matches("TASK_STATE_")
            .to_ascii_lowercase()
    }
    /// Color class for the task state: errors red, action-needed warn,
    /// everything else quiet ("" = default muted rendering).
    pub fn task_state_class(&self) -> &'static str {
        match self.task_state.as_deref() {
            Some("TASK_STATE_FAILED") | Some("TASK_STATE_REJECTED") => "bad",
            Some("TASK_STATE_INPUT_REQUIRED") => "warn",
            _ => "",
        }
    }
}

/// Request-side audit info extracted from a (potential) JSON-RPC body.
#[derive(Debug, Default, Clone)]
pub struct AuditInfo {
    pub rpc_method: Option<String>,
    pub rpc_id: Option<String>,
    pub preview: Option<String>,
    pub context_id: Option<String>,
}

const PREVIEW_MAX: usize = 2048;
const PREVIEW_DEPTH: u8 = 8;
const PREVIEW_ARRAY_CAP: usize = 50;

/// True when a key looks like it holds a secret → replaced with "[redacted]"
/// in previews. Heuristic denylist, not a security boundary.
fn key_is_secret(k: &str) -> bool {
    // normalize separators so x-api-key / api-key / api.key all match api_key
    let k = k.to_lowercase().replace(['-', ' ', '.'], "_");
    [
        "token",
        "authorization",
        "api_key",
        "apikey",
        "secret",
        "password",
        "cookie",
    ]
    .iter()
    .any(|s| k.contains(s))
}

fn redact_json(v: &serde_json::Value, depth: u8) -> serde_json::Value {
    use serde_json::Value;
    match v {
        Value::Object(m) => {
            if depth == 0 {
                return Value::String("…".into());
            }
            let mut out = serde_json::Map::with_capacity(m.len());
            for (k, val) in m {
                out.insert(
                    k.clone(),
                    if key_is_secret(k) {
                        Value::String("[redacted]".into())
                    } else {
                        redact_json(val, depth - 1)
                    },
                );
            }
            Value::Object(out)
        }
        Value::Array(a) => {
            let mut out: Vec<Value> = a
                .iter()
                .take(PREVIEW_ARRAY_CAP)
                .map(|x| redact_json(x, depth))
                .collect();
            if a.len() > PREVIEW_ARRAY_CAP {
                out.push(Value::String(format!("…+{}", a.len() - PREVIEW_ARRAY_CAP)));
            }
            Value::Array(out)
        }
        Value::String(s) if s.chars().count() > 256 => {
            Value::String(s.chars().take(255).collect::<String>() + "…")
        }
        _ => v.clone(),
    }
}

/// Extract audit info from a request body: JSON-RPC `method`/`id` plus a
/// redacted, size-capped preview of `params` (whole document when not a
/// JSON-RPC envelope). Non-JSON bodies yield no preview — we never log
/// arbitrary payloads.
pub fn audit_extract(body: &[u8]) -> AuditInfo {
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(body) else {
        return AuditInfo::default();
    };
    let rpc_id = match v.get("id") {
        Some(serde_json::Value::Null) | None => None,
        // capped like rpc_method: the ring + jsonl retain every entry
        Some(serde_json::Value::String(s)) => Some(s.chars().take(64).collect()),
        // numbers/null-ish and any other JSON scalar → their JSON text
        Some(i) => Some(i.to_string().chars().take(64).collect()),
    };
    let mut preview = redact_json(v.get("params").unwrap_or(&v), PREVIEW_DEPTH).to_string();
    if preview.len() > PREVIEW_MAX {
        let mut end = PREVIEW_MAX;
        while !preview.is_char_boundary(end) {
            end -= 1;
        }
        preview.truncate(end);
        preview.push('…');
    }
    // A2A context: params.message.contextId (v1.0) or params.contextId.
    let context_id = v
        .pointer("/params/message/contextId")
        .or_else(|| v.pointer("/params/contextId"))
        .and_then(|c| c.as_str())
        .map(|s| s.chars().take(128).collect());
    AuditInfo {
        rpc_method: v
            .get("method")
            .and_then(|m| m.as_str())
            .map(|s| s.chars().take(64).collect()),
        rpc_id,
        preview: Some(preview),
        context_id,
    }
}

/// Extract audit info from a response body: the A2A task lifecycle state
/// (`result.status.state`), the A2A task id (`result.id` when the result is
/// a task — including the v1.0 `{"task": …}` wrapper), or "error" on a
/// JSON-RPC error, plus a redacted, size-capped preview of the result.
/// Guard extraction to JSON only at the call site (see peers.rs) — if SSE
/// passthrough ever lands there, non-JSON bodies must not be buffered.
pub fn audit_extract_response(body: &[u8]) -> (Option<String>, Option<String>, Option<String>) {
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(body) else {
        return (None, None, None);
    };
    let cap64 = |s: &str| s.chars().take(64).collect::<String>();
    let (task_state, task_id) = if v.get("error").is_some() {
        (Some("error".to_string()), None)
    } else {
        let result = v.get("result");
        let task_state = result
            .and_then(|r| r.get("status"))
            .or_else(|| v.pointer("/result/task/status"))
            .and_then(|s| s.get("state"))
            .and_then(|s| s.as_str())
            .map(cap64);
        // The id only counts as a task id when the result carries task
        // structure (a lifecycle state, or kind: "task" — flat or wrapped).
        let taskish = v
            .pointer("/result/kind")
            .and_then(|k| k.as_str())
            .is_some_and(|k| k == "task")
            || v.pointer("/result/task/kind")
                .and_then(|k| k.as_str())
                .is_some_and(|k| k == "task");
        let task_id = if task_state.is_some() || taskish {
            result
                .and_then(|r| r.get("id"))
                .and_then(|i| i.as_str())
                .map(cap64)
                .or_else(|| {
                    v.pointer("/result/task/id")
                        .and_then(|i| i.as_str())
                        .map(cap64)
                })
        } else {
            None
        };
        (task_state, task_id)
    };
    let mut preview = redact_json(v.get("result").unwrap_or(&v), PREVIEW_DEPTH).to_string();
    if preview.len() > PREVIEW_MAX {
        let mut end = PREVIEW_MAX;
        while !preview.is_char_boundary(end) {
            end -= 1;
        }
        preview.truncate(end);
        preview.push('…');
    }
    (task_state, task_id, Some(preview))
}

/// Extract A2A `contextId` from a JSON-RPC response body (`/result/contextId`
/// or v1.0 wrapped `/result/task/contextId`), capped to 128 chars.
pub fn audit_extract_response_context(body: &[u8]) -> Option<String> {
    let v = serde_json::from_slice::<serde_json::Value>(body).ok()?;
    v.pointer("/result/contextId")
        .or_else(|| v.pointer("/result/task/contextId"))
        .and_then(|c| c.as_str())
        .map(|s| s.chars().take(128).collect())
}

#[derive(Default)]
pub struct RateLimiter {
    // key -> accepted request timestamps (unix secs), ascending.
    // Rolling window (issue #5): no 2x boundary burst like the fixed window.
    hits: Mutex<HashMap<String, VecDeque<i64>>>,
}

impl RateLimiter {
    /// Rolling window: at most `max` accepted requests in the last 60s.
    pub fn allow(&self, key: &str, max: u32) -> bool {
        let now: i64 = now();
        let cutoff = now - 60;
        let mut hits = self.hits.lock().unwrap();
        if hits.len() > 10_000 {
            // cheap cleanup: drop keys with no recent accepted request
            hits.retain(|_, v| v.back().is_some_and(|t| *t >= cutoff));
        }
        let q = hits.entry(key.to_string()).or_default();
        while q.front().is_some_and(|t| *t < cutoff) {
            q.pop_front();
        }
        let allowed = q.len() < max as usize;
        if allowed {
            q.push_back(now);
        }
        allowed
    }
}

#[derive(Default)]
pub struct Inner {
    pub gateway_token: String,
    pub bootstrap_token: String,
    pub peers: Vec<Peer>,
    pub rooms: Vec<Room>,
    pub admin: Option<AdminCred>,
}

/// Admin password credential. `hash` is argon2id (PHC string) for new
/// passwords; pre-0.6.0 entries are a bare 64-hex salted SHA-256 (no marker)
/// and are transparently upgraded to argon2id on the next successful login.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminCred {
    pub salt: String,
    pub hash: String,
}

impl AdminCred {
    /// argon2id hash, PHC-string encoded.
    pub fn hash_pw(pw: &str) -> AdminCred {
        use argon2::password_hash::{rand_core::OsRng, SaltString};
        use argon2::{Algorithm, Argon2, Params, PasswordHasher, Version};
        let salt = SaltString::generate(&mut OsRng);
        let params = Params::new(19456, 2, 1, None).expect("valid argon2 params");
        let a2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
        let hash = a2
            .hash_password(pw.as_bytes(), &salt)
            .expect("argon2 hash")
            .to_string();
        AdminCred {
            salt: String::new(), // argon2 PHC string carries its own salt
            hash,
        }
    }

    /// Verify against argon2id or the legacy sha256 format.
    fn verify(&self, pw: &str) -> bool {
        if self.is_legacy() {
            return crate::auth::ct_eq(&hash_pw_legacy(&self.salt, pw), &self.hash);
        }
        use argon2::PasswordVerifier;
        let Ok(parsed) = argon2::PasswordHash::new(&self.hash) else {
            return false;
        };
        argon2::Argon2::default()
            .verify_password(pw.as_bytes(), &parsed)
            .is_ok()
    }

    /// True when this credential still uses the pre-0.6.0 format: a bare
    /// 64-hex-char salted SHA-256 (0.5.x wrote it without any marker, so
    /// legacy = everything that is not an argon2 PHC string).
    fn is_legacy(&self) -> bool {
        !self.hash.starts_with("$argon2")
    }
}

pub const SESSION_TTL: i64 = 12 * 3600;

pub struct App {
    pub data_dir: PathBuf,
    pub inner: RwLock<Inner>,
    pub log_ring: RwLock<VecDeque<RouteEntry>>,
    pub log_tx: broadcast::Sender<RouteEntry>,
    /// Registry/health flip signals for the live peers pages (SSE `peers`).
    pub peers_tx: broadcast::Sender<PeerEvent>,
    /// Messenger history: ring for the UI, chat.jsonl on disk, SSE `chat`.
    pub chat_ring: RwLock<VecDeque<ChatMessage>>,
    pub chat_tx: broadcast::Sender<ChatMessage>,
    /// Chat control plane (SSE `chat_typing`): humans typing in a thread.
    pub chat_ctl_tx: broadcast::Sender<TypingEvent>,
    /// A2A task inbox: lifecycle derived from routed message/send traffic.
    pub tasks: crate::tasks::Tasks,
    /// Monotonic chat message id (survives restart via chat.jsonl tail).
    pub chat_seq: std::sync::atomic::AtomicU64,
    pub limiter: RateLimiter,
    pub http: reqwest::Client,
    /// Reverse channels: firewalled peers hold outbound SSE connections here.
    pub channels: crate::channel::Channels,
    /// Admin UI sessions: token -> expires_unix. In-memory; restart logs out.
    pub sessions: Mutex<HashMap<String, i64>>,
    /// Prometheus counters keyed "{src}\t{dst}\t{method}\t{status}" — bumped
    /// in log_route (the single choke point), rendered by /metrics.
    pub metrics: Mutex<HashMap<String, u64>>,
    /// Process start (unix secs) for the uptime gauge.
    pub started_at: i64,
    /// Whether loopback URLs (`localhost`, `127.0.0.0/8`, `::1`) are allowed
    /// as peer endpoints (default `true` in `App::load`; set from config in `main.rs`).
    pub allow_loopback_urls: std::sync::atomic::AtomicBool,
    /// Demote manually-accepted peers back to `Pending` on URL change.
    pub reapprove_on_url_change: std::sync::atomic::AtomicBool,
    /// Always require auth on `/metrics`, even when bound to localhost.
    pub metrics_require_auth: std::sync::atomic::AtomicBool,
    /// Reverse-proxy IPs whose `X-Forwarded-For` header is trusted by `ClientIp`.
    pub trusted_proxies: std::sync::RwLock<Vec<std::net::IpAddr>>,
    /// Serializes `App::persist` across concurrent callers.
    pub persist_lock: tokio::sync::Mutex<()>,
    /// Serializes appends/rotations on `routing.jsonl`.
    pub routing_log_lock: Mutex<()>,
    /// Serializes appends/rotations on `chat.jsonl`.
    pub chat_log_lock: Mutex<()>,
}

/// routing.jsonl size cap before rotation (bytes). 0 disables the file log.
/// Set once from config at startup (issue #5).
pub static ROUTING_LOG_MAX_BYTES: std::sync::RwLock<u64> = std::sync::RwLock::new(64 * 1024 * 1024);

/// Messenger ring cap (loaded bubbles) + chat.jsonl rotation cap.
pub const CHAT_RING_CAP: usize = 2000;
pub static CHAT_LOG_MAX_BYTES: std::sync::RwLock<u64> = std::sync::RwLock::new(16 * 1024 * 1024);

/// Sorted dm conversation id for a name pair.
pub fn dm_conv(a: &str, b: &str) -> String {
    if a <= b {
        format!("dm:{a}|{b}")
    } else {
        format!("dm:{b}|{a}")
    }
}

/// When false, audit previews (redacted param snapshots) are dropped from
/// the routing log — free-text parts can carry secrets key-name redaction
/// cannot see. Set once from config at startup (issue #5).
pub static PREVIEW_ENABLED: std::sync::RwLock<bool> = std::sync::RwLock::new(true);

/// chmod 0600 on unix (no-op elsewhere) — state.json/routing.jsonl hold
/// cleartext tokens and audit data.
fn restrict_perms(path: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// Write `data` atomically to `dst` via `tmp`, creating `tmp` with mode `0600`
/// on unix, syncing before rename, and tightening permissions on existing files.
fn write_private_atomic(
    tmp: &std::path::Path,
    dst: &std::path::Path,
    data: &[u8],
) -> std::io::Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(tmp)?;
    restrict_perms(tmp);
    f.write_all(data)?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(tmp, dst)?;
    restrict_perms(dst);
    Ok(())
}

/// Append `line` to `path` with mode `0600` on unix, rotating `path` to
/// `rotated` when adding `line` would exceed `cap`.
fn append_private_rotated(
    path: &std::path::Path,
    rotated: &std::path::Path,
    cap: u64,
    line: &str,
) -> std::io::Result<()> {
    use std::io::Write;
    if cap == 0 {
        return Ok(());
    }
    if let Ok(meta) = std::fs::metadata(path) {
        if meta.len() + line.len() as u64 > cap {
            let _ = std::fs::rename(path, rotated);
        }
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path)?;
    restrict_perms(path);
    f.write_all(line.as_bytes())?;
    Ok(())
}

pub type AppState = Arc<App>;

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

/// Format a unix timestamp as local date-time `YYYY-MM-DD HH:MM:SS`.
/// Used by templates (Askama can't format dates inline). Pure std, no
/// chrono dep — keeps the zero-dep runtime story intact.
pub fn fmt_dt(ts: i64) -> String {
    let secs = if ts < 0 { 0 } else { ts as u64 };
    // days since epoch → civil date (Howard Hinnant's algorithm)
    let days = (secs / 86400) as i64;
    let rem = (secs % 86400) as i64;
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let _ = (m, s);
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02} {h:02}:{m:02}:{s:02}")
}

pub fn fingerprint(token: &str) -> String {
    let mut h = Sha256::new();
    h.update(token.as_bytes());
    hex(&h.finalize())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn gen_token() -> String {
    use rand::RngCore;
    let mut b = [0u8; 32];
    rand::rng().fill_bytes(&mut b);
    format!("agw_{}", hex(&b))
}

impl App {
    pub async fn load(data_dir: PathBuf) -> anyhow::Result<Self> {
        std::fs::create_dir_all(&data_dir)?;
        let path = data_dir.join("state.json");
        let inner = if path.exists() {
            let raw = std::fs::read_to_string(&path)?;
            let p: Persisted = serde_json::from_str(&raw)?;
            Inner {
                gateway_token: p.gateway_token,
                bootstrap_token: p.bootstrap_token,
                peers: p.peers,
                rooms: p.rooms,
                admin: p.admin,
            }
        } else {
            Inner {
                gateway_token: gen_token(),
                bootstrap_token: gen_token(),
                peers: Vec::new(),
                rooms: Vec::new(),
                admin: None,
            }
        };
        let (log_tx, _) = broadcast::channel(256);
        let (peers_tx, _) = broadcast::channel(64);
        let (chat_tx, _) = broadcast::channel(64);
        let (chat_ctl_tx, _) = broadcast::channel(32);
        // Reload the messenger history: ring gets the tail, chat_seq stays
        // monotonic via the MAX id across the whole file (ids may reset in
        // files written before the newline fix).
        let chat_all = read_chat_records(&data_dir);
        // Empty file → first id is 0; continuing file → max + 1.
        let chat_seq = chat_all
            .iter()
            .map(|m| m.id)
            .max()
            .map(|m| m + 1)
            .unwrap_or(0);
        let chat_tail: Vec<ChatMessage> = chat_all
            .into_iter()
            .rev()
            .take(CHAT_RING_CAP)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        // Seed the routing ring from the persisted log tail so dashboard
        // KPIs, the flow log, and peer activity survive restarts (history
        // lives in routing.jsonl; the ring is only the last RING_CAP).
        let mut routes = crate::admin::read_routing_log(&data_dir);
        // Task inbox is derived from the same audit trail (full file, not
        // just the ring tail — tasks live longer than the ring window).
        let tasks = crate::tasks::Tasks::derive(&routes);
        let ring_seed: VecDeque<RouteEntry> = routes
            .drain(routes.len().saturating_sub(RING_CAP)..)
            .collect();
        let http = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(5))
            // Never follow redirects: keeps egress pinned to the registered URL (SSRF guard).
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let app = Self {
            data_dir: data_dir.clone(),
            inner: RwLock::new(inner),
            log_ring: RwLock::new(ring_seed),
            log_tx,
            peers_tx,
            chat_ring: RwLock::new(chat_tail.into_iter().collect()),
            chat_tx,
            chat_ctl_tx,
            tasks,
            chat_seq: std::sync::atomic::AtomicU64::new(chat_seq),
            limiter: RateLimiter::default(),
            http,
            channels: crate::channel::Channels::new(),
            sessions: Mutex::new(HashMap::new()),
            metrics: Mutex::new(HashMap::new()),
            started_at: now(),
            allow_loopback_urls: std::sync::atomic::AtomicBool::new(true),
            reapprove_on_url_change: std::sync::atomic::AtomicBool::new(false),
            metrics_require_auth: std::sync::atomic::AtomicBool::new(false),
            trusted_proxies: std::sync::RwLock::new(Vec::new()),
            persist_lock: tokio::sync::Mutex::new(()),
            routing_log_lock: Mutex::new(()),
            chat_log_lock: Mutex::new(()),
        };
        // Tighten an existing state.json/routing.jsonl left world-readable by
        // an older build (issue #5).
        for name in ["state.json", "routing.jsonl", "chat.jsonl"] {
            let p = data_dir.join(name);
            if p.exists() {
                restrict_perms(&p);
            }
        }
        Ok(app)
    }

    /// Atomic persist: tmp file + rename, so a crash never truncates state.json.
    /// The tmp file is created 0600 — state.json carries every token in
    /// cleartext and must never be world-readable (issue #5).
    pub async fn persist(&self) {
        let _g = self.persist_lock.lock().await;
        let p = {
            let inner = self.inner.read().await;
            Persisted {
                gateway_token: inner.gateway_token.clone(),
                bootstrap_token: inner.bootstrap_token.clone(),
                peers: inner.peers.clone(),
                rooms: inner.rooms.clone(),
                admin: inner.admin.clone(),
            }
        };
        match serde_json::to_string_pretty(&p) {
            Ok(json) => {
                let tmp = self.data_dir.join("state.json.tmp");
                let dst = self.data_dir.join("state.json");
                match tokio::task::spawn_blocking(move || {
                    write_private_atomic(&tmp, &dst, json.as_bytes())
                })
                .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => tracing::error!(error = %e, "failed to persist state.json"),
                    Err(e) => tracing::error!(error = %e, "persist task panicked"),
                }
            }
            Err(e) => tracing::error!(error = %e, "failed to serialize state.json"),
        }
    }

    /// Size-capped append to routing.jsonl (issue #5): when the file exceeds
    /// `max_bytes`, rotate it to routing.jsonl.1 (previous .1 dropped) before
    /// appending. `max_bytes == 0` disables the file log entirely (ring + SSE
    /// still work; admin audit pages show only the in-memory ring).
    fn append_routing_log(&self, line: &str) {
        let cap = *ROUTING_LOG_MAX_BYTES.read().unwrap();
        if cap == 0 {
            return;
        }
        let _g = self.routing_log_lock.lock().unwrap();
        let path = self.data_dir.join("routing.jsonl");
        let rotated = self.data_dir.join("routing.jsonl.1");
        if let Err(e) = append_private_rotated(&path, &rotated, cap, line) {
            tracing::error!(error = %e, "failed to append routing.jsonl");
        }
    }

    pub async fn log_route(&self, e: RouteEntry) {
        let preview_enabled = *PREVIEW_ENABLED.read().unwrap();
        let mut e = e;
        if !preview_enabled {
            e.preview = None;
            e.resp_preview = None;
        }
        // Prometheus counter — key order matches the /metrics label set.
        // Strictly cap cardinality at 4096 keys (4095 distinct + 1 overflow bucket).
        let key = format!("{}\t{}\t{}\t{}", e.src, e.dst, e.method, e.status);
        {
            let mut m = self.metrics.lock().unwrap();
            let key = if m.len() >= 4095 && !m.contains_key(&key) {
                "_other\t_other\tOTHER\t0".to_string()
            } else {
                key
            };
            *m.entry(key).or_insert(0) += 1;
        }
        if let Ok(mut json) = serde_json::to_string(&e) {
            json.push('\n');
            self.append_routing_log(&json);
        }
        let mut ring = self.log_ring.write().await;
        if ring.len() >= RING_CAP {
            ring.pop_front();
        }
        ring.push_back(e.clone());
        drop(ring);
        self.tasks.observe(&e).await;
        let _ = self.log_tx.send(e);
    }

    /// Fire-and-forget registry/health signal for live admin UI updates.
    /// Sync fn: broadcast send is non-blocking and never fails on a live bus.
    /// Record one messenger bubble: assign id/ts, append to chat.jsonl,
    /// push the ring, broadcast on the SSE chat channel. Returns the stored
    /// message (with id) so handlers can echo it to the client.
    pub async fn log_chat(&self, mut m: ChatMessage) -> ChatMessage {
        if m.ts == 0 {
            m.ts = now();
        }
        m.id = self
            .chat_seq
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Ok(mut json) = serde_json::to_string(&m) {
            // Newline-delimited: log_route does the same — without this the
            // file is one giant line and read_chat_records can't parse it,
            // losing all history (and chat_seq) on restart.
            json.push('\n');
            self.append_chat_log(&json);
        }
        {
            let mut ring = self.chat_ring.write().await;
            if ring.len() >= CHAT_RING_CAP {
                ring.pop_front();
            }
            ring.push_back(m.clone());
        }
        let _ = self.chat_tx.send(m.clone());
        m
    }

    /// Size-capped append to chat.jsonl, rotation like routing.jsonl.
    fn append_chat_log(&self, line: &str) {
        let cap = *CHAT_LOG_MAX_BYTES.read().unwrap();
        if cap == 0 {
            return;
        }
        let _g = self.chat_log_lock.lock().unwrap();
        let path = self.data_dir.join("chat.jsonl");
        let rotated = self.data_dir.join("chat.jsonl.1");
        if let Err(e) = append_private_rotated(&path, &rotated, cap, line) {
            tracing::error!(error = %e, "failed to append chat.jsonl");
        }
    }

    pub fn emit_peers(&self, kind: &str, name: &str) {
        let _ = self.peers_tx.send(PeerEvent {
            kind: kind.to_string(),
            name: name.to_string(),
        });
    }

    pub async fn recent_log(&self, n: usize) -> Vec<RouteEntry> {
        let ring = self.log_ring.read().await;
        ring.iter().rev().take(n).cloned().collect()
    }

    pub async fn regenerate_bootstrap(&self) -> String {
        let t = gen_token();
        self.inner.write().await.bootstrap_token = t.clone();
        self.persist().await;
        t
    }

    pub async fn regenerate_gateway(&self) -> String {
        let t = gen_token();
        self.inner.write().await.gateway_token = t.clone();
        self.persist().await;
        t
    }

    /// Ensure an admin password exists (issue #4): returns Some(plaintext)
    /// when a random password was just generated — main() logs it once; the
    /// cleartext is never stored. None = a password was already set.
    pub async fn ensure_admin_password(&self) -> Option<String> {
        if self.admin_set().await {
            return None;
        }
        let pw = gen_admin_password();
        self.set_admin_password(None, &pw).await.ok().map(|_| pw)
    }

    /// Set or change the admin password. When one exists, `current` must match.
    /// Legacy sha256 credentials are transparently upgraded on successful auth.
    pub async fn set_admin_password(
        &self,
        current: Option<&str>,
        new: &str,
    ) -> Result<(), &'static str> {
        if new.len() < 8 {
            return Err("new password must be at least 8 characters");
        }
        if new.len() > 256 {
            return Err("password must be at most 256 bytes");
        }
        let existing = {
            let inner = self.inner.read().await;
            inner.admin.clone()
        };
        if let Some(cred) = existing {
            let cur = current.ok_or("current password required")?.to_string();
            if cur.len() > 256 {
                return Err("current password is incorrect");
            }
            let ok = tokio::task::spawn_blocking(move || cred.verify(&cur))
                .await
                .unwrap_or(false);
            if !ok {
                return Err("current password is incorrect");
            }
        }
        let new_owned = new.to_string();
        let hashed = tokio::task::spawn_blocking(move || AdminCred::hash_pw(&new_owned))
            .await
            .map_err(|_| "password hashing failed")?;
        {
            let mut inner = self.inner.write().await;
            let had_existing = inner.admin.is_some();
            if had_existing && current.is_none() {
                return Err("current password required");
            }
            inner.admin = Some(hashed);
            if had_existing {
                self.sessions.lock().unwrap().clear();
            }
        }
        self.persist().await;
        Ok(())
    }

    /// Verify a login attempt. Returns true on success; when the stored
    /// credential is the legacy sha256 format and the password is correct,
    /// it is transparently re-hashed with argon2id.
    pub async fn verify_admin_password(&self, pw: &str) -> bool {
        if pw.len() > 256 {
            return false;
        }
        let cred = {
            let inner = self.inner.read().await;
            inner.admin.clone()
        };
        let Some(cred) = cred else {
            return false;
        };
        let was_legacy = cred.is_legacy();
        let pw_owned = pw.to_string();
        let ok = tokio::task::spawn_blocking(move || cred.verify(&pw_owned))
            .await
            .unwrap_or(false);
        if ok && was_legacy {
            let pw_owned = pw.to_string();
            if let Ok(upgraded) =
                tokio::task::spawn_blocking(move || AdminCred::hash_pw(&pw_owned)).await
            {
                let updated = {
                    let mut inner = self.inner.write().await;
                    if inner.admin.as_ref().is_some_and(|c| c.is_legacy()) {
                        inner.admin = Some(upgraded);
                        true
                    } else {
                        false
                    }
                };
                if updated {
                    self.persist().await;
                }
            }
        }
        ok
    }

    pub async fn admin_set(&self) -> bool {
        self.inner.read().await.admin.is_some()
    }

    pub fn create_session(&self) -> String {
        let t = gen_token();
        let ts = now();
        let mut s = self.sessions.lock().unwrap();
        s.retain(|_, exp| *exp > ts);
        while s.len() >= 256 {
            let Some(oldest) = s.iter().min_by_key(|(_, exp)| *exp).map(|(k, _)| k.clone()) else {
                break;
            };
            s.remove(&oldest);
        }
        s.insert(t.clone(), ts + SESSION_TTL);
        t
    }

    pub fn session_valid(&self, token: &str) -> bool {
        let mut s = self.sessions.lock().unwrap();
        s.retain(|_, exp| *exp > now());
        s.contains_key(token)
    }

    pub fn drop_session(&self, token: &str) {
        self.sessions.lock().unwrap().remove(token);
    }
}

/// Max per-line size when reading NDJSON logs (512 KiB).
const MAX_NDJSON_LINE: usize = 512 * 1024;

/// Stream-read `<filename>.1` (if it exists) followed by `<filename>` as
/// newline-delimited JSON records (oldest first). Corrupt/non-UTF-8 or
/// oversized lines are skipped without stopping subsequent records.
pub(crate) fn read_ndjson_rotated<T: serde::de::DeserializeOwned>(
    data_dir: &std::path::Path,
    filename: &str,
) -> Vec<T> {
    use std::io::{BufRead as _, Read as _};
    let mut out = Vec::new();
    let mut buf = Vec::new();
    for suffix in [".1", ""] {
        let path = data_dir.join(format!("{filename}{suffix}"));
        let Ok(file) = std::fs::File::open(&path) else {
            continue;
        };
        let mut reader = std::io::BufReader::new(file);
        loop {
            buf.clear();
            let Ok(n) = (&mut reader)
                .take(MAX_NDJSON_LINE as u64)
                .read_until(b'\n', &mut buf)
            else {
                break;
            };
            if n == 0 {
                break;
            }
            if buf.len() >= MAX_NDJSON_LINE && !buf.ends_with(b"\n") {
                // Drain remainder of oversized line up to next '\n' (or EOF) and skip it.
                loop {
                    match reader.fill_buf() {
                        Ok([]) | Err(_) => break,
                        Ok(avail) => {
                            if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
                                reader.consume(pos + 1);
                                break;
                            }
                            let len = avail.len();
                            reader.consume(len);
                        }
                    }
                }
                continue;
            }
            if buf.iter().all(|b| b.is_ascii_whitespace()) {
                continue;
            }
            if let Ok(rec) = serde_json::from_slice::<T>(&buf) {
                out.push(rec);
            }
        }
    }
    out
}

/// Load chat.jsonl: ALL newline-delimited records, oldest first. Corrupt
/// lines are skipped. (Pre-fix files may hold one giant concatenated line —
/// repair tooling splits those; this loader only reads proper NDJSON.)
/// Full chat history from chat.jsonl (oldest first). Missing/corrupt tail
/// lines skipped — same contract as read_routing_log.
pub(crate) fn read_chat_records(data_dir: &std::path::Path) -> Vec<ChatMessage> {
    read_ndjson_rotated(data_dir, "chat.jsonl")
}

fn hash_pw_legacy(salt: &str, pw: &str) -> String {
    let mut h = Sha256::new();
    h.update(salt.as_bytes());
    h.update(pw.as_bytes());
    hex(&h.finalize())
}

/// Generate a readable random admin password: 4 groups of 4 lowercase
/// letters/digits, hyphen-separated (no ambiguous chars, ~64 bits).
pub fn gen_admin_password() -> String {
    use rand::Rng;
    const ALPHABET: &[u8] = b"abcdefghjkmnpqrstuvwxyz23456789";
    let mut rng = rand::rng();
    (0..4)
        .map(|_| {
            (0..4)
                .map(|_| ALPHABET[rng.random_range(0..ALPHABET.len())] as char)
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("-")
}

/// Return a human-readable reason when `ip` is a forbidden egress target
/// (unspecified, cloud IMDS / link-local, broadcast, multicast, or loopback when
/// `!allow_loopback`). IPv4-mapped IPv6 addresses are unwrapped first.
pub fn is_forbidden_ip(ip: std::net::IpAddr, allow_loopback: bool) -> Option<&'static str> {
    let ip = match ip {
        std::net::IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => std::net::IpAddr::V4(v4),
            None => std::net::IpAddr::V6(v6),
        },
        v4 => v4,
    };
    match ip {
        std::net::IpAddr::V4(v4) => {
            if v4.octets()[0] == 0 {
                Some("unspecified IPv4 address (0.0.0.0/8)")
            } else if v4.is_link_local() {
                Some("link-local / cloud metadata IPv4 address (169.254.0.0/16)")
            } else if v4.is_broadcast() {
                Some("broadcast IPv4 address")
            } else if v4.is_multicast() {
                Some("multicast IPv4 address")
            } else if v4 == std::net::Ipv4Addr::new(100, 100, 100, 200) {
                Some("cloud metadata IPv4 address (100.100.100.200)")
            } else if !allow_loopback && v4.is_loopback() {
                Some("loopback IPv4 address")
            } else {
                None
            }
        }
        std::net::IpAddr::V6(v6) => {
            const AWS_V6_IMDS: std::net::Ipv6Addr =
                std::net::Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254);
            if v6.is_unspecified() {
                Some("unspecified IPv6 address (::)")
            } else if v6.is_multicast() {
                Some("multicast IPv6 address (ff00::/8)")
            } else if (v6.segments()[0] & 0xffc0) == 0xfe80 {
                Some("link-local IPv6 address (fe80::/10)")
            } else if v6 == AWS_V6_IMDS {
                Some("cloud metadata IPv6 address (fd00:ec2::254)")
            } else if !allow_loopback && v6.is_loopback() {
                Some("loopback IPv6 address (::1)")
            } else {
                None
            }
        }
    }
}

/// True when `u`'s host is `localhost`, `*.localhost`, or a loopback IPv4/IPv6
/// literal (including IPv4-mapped `::ffff:127.x.x.x`).
pub fn url_is_loopback(u: &url::Url) -> bool {
    match u.host() {
        Some(url::Host::Domain(dom)) => {
            let norm = dom.trim_end_matches('.').to_ascii_lowercase();
            norm == "localhost" || norm.ends_with(".localhost")
        }
        Some(url::Host::Ipv4(v4)) => v4.is_loopback(),
        Some(url::Host::Ipv6(v6)) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
        None => false,
    }
}

/// Validate a peer-declared URL: http(s) only, non-empty host, no userinfo or
/// fragment, no cloud metadata hostnames, and no forbidden IP literals.
pub fn validate_peer_url(raw: &str, allow_loopback: bool) -> anyhow::Result<url::Url> {
    let u = url::Url::parse(raw).map_err(|_| anyhow::anyhow!("invalid URL"))?;
    match u.scheme() {
        "http" | "https" => {}
        s => anyhow::bail!("scheme '{s}' not allowed (http/https only)"),
    }
    let Some(host) = u.host_str() else {
        anyhow::bail!("URL must have a host");
    };
    if host.is_empty() {
        anyhow::bail!("URL must have a host");
    }
    if !u.username().is_empty() || u.password().is_some() {
        anyhow::bail!("URL must not include userinfo");
    }
    if u.fragment().is_some() {
        anyhow::bail!("URL must not include a fragment");
    }
    let norm = host.trim_end_matches('.').to_ascii_lowercase();
    if matches!(
        norm.as_str(),
        "metadata.google.internal" | "metadata.goog" | "instance-data" | "metadata"
    ) {
        anyhow::bail!("cloud metadata hostname is forbidden");
    }
    if url_is_loopback(&u) && !allow_loopback {
        anyhow::bail!("loopback URLs are disabled");
    }
    match u.host() {
        Some(url::Host::Ipv4(v4)) => {
            if let Some(reason) = is_forbidden_ip(std::net::IpAddr::V4(v4), allow_loopback) {
                anyhow::bail!("{reason}");
            }
        }
        Some(url::Host::Ipv6(v6)) => {
            if let Some(reason) = is_forbidden_ip(std::net::IpAddr::V6(v6), allow_loopback) {
                anyhow::bail!("{reason}");
            }
        }
        _ => {}
    }
    Ok(u)
}

/// Validate a peer-declared URL: http(s) only, has host. Deny-by-default egress starts here.
pub fn validate_url(url: &str) -> anyhow::Result<()> {
    validate_peer_url(url, true).map(|_| ())
}

/// Pre-flight egress SSRF & DNS-rebinding check for outbound HTTP requests.
/// Non-localhost domain names must resolve to at least one address, and every
/// resolved IP must pass `is_forbidden_ip(..., false)`.
pub async fn check_egress_url(target: &str, allow_loopback: bool) -> Result<(), String> {
    let u = validate_peer_url(target, allow_loopback).map_err(|e| e.to_string())?;
    if let Some(url::Host::Domain(dom)) = u.host() {
        let norm = dom.trim_end_matches('.').to_ascii_lowercase();
        if norm != "localhost" && !norm.ends_with(".localhost") {
            let port = u.port_or_known_default().unwrap_or(80);
            let addrs = tokio::net::lookup_host((dom, port))
                .await
                .map_err(|e| format!("DNS resolution failed for {dom}: {e}"))?;
            let mut count = 0usize;
            for addr in addrs {
                count += 1;
                if let Some(reason) = is_forbidden_ip(addr.ip(), false) {
                    return Err(format!(
                        "resolved IP {} for {dom} is forbidden: {reason}",
                        addr.ip()
                    ));
                }
            }
            if count == 0 {
                return Err(format!("DNS resolution returned no addresses for {dom}"));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    #[test]
    fn ssrf_ip_rules() {
        // Always forbidden
        assert!(is_forbidden_ip(IpAddr::V4(Ipv4Addr::new(0, 0, 0, 0)), true).is_some());
        assert!(is_forbidden_ip(IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)), true).is_some());
        assert!(is_forbidden_ip(IpAddr::V4(Ipv4Addr::new(255, 255, 255, 255)), true).is_some());
        assert!(is_forbidden_ip(IpAddr::V4(Ipv4Addr::new(224, 0, 0, 1)), true).is_some());
        assert!(is_forbidden_ip(IpAddr::V4(Ipv4Addr::new(100, 100, 100, 200)), true).is_some());
        assert!(is_forbidden_ip(IpAddr::V6(Ipv6Addr::UNSPECIFIED), true).is_some());
        assert!(
            is_forbidden_ip(IpAddr::V6("fe80::1".parse::<Ipv6Addr>().unwrap()), true).is_some()
        );
        assert!(is_forbidden_ip(
            IpAddr::V6("fd00:ec2::254".parse::<Ipv6Addr>().unwrap()),
            true
        )
        .is_some());
        assert!(is_forbidden_ip(
            IpAddr::V6("::ffff:169.254.169.254".parse::<Ipv6Addr>().unwrap()),
            true
        )
        .is_some());

        // Tailscale CGNAT (other than 100.100.100.200) and normal LAN allowed
        assert!(is_forbidden_ip(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1)), false).is_none());
        assert!(is_forbidden_ip(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5)), false).is_none());

        // Loopback gated by allow_loopback (including IPv4-mapped IPv6)
        assert!(is_forbidden_ip(IpAddr::V4(Ipv4Addr::LOCALHOST), true).is_none());
        assert!(is_forbidden_ip(IpAddr::V4(Ipv4Addr::LOCALHOST), false).is_some());
        assert!(is_forbidden_ip(IpAddr::V6(Ipv6Addr::LOCALHOST), true).is_none());
        assert!(is_forbidden_ip(IpAddr::V6(Ipv6Addr::LOCALHOST), false).is_some());
        assert!(is_forbidden_ip(
            IpAddr::V6("::ffff:127.0.0.1".parse::<Ipv6Addr>().unwrap()),
            false
        )
        .is_some());
    }

    #[test]
    fn peer_url_validation() {
        assert!(validate_peer_url("http://127.0.0.1:8080/", true).is_ok());
        assert!(validate_peer_url("http://127.0.0.1:8080/", false).is_err());
        assert!(validate_peer_url("http://localhost:8080/", false).is_err());
        assert!(validate_peer_url("http://sub.localhost./", false).is_err());
        assert!(validate_peer_url("http://[::ffff:127.0.0.1]:8080/", false).is_err());
        assert!(validate_peer_url("http://user:pass@10.0.0.1:8080/", true).is_err());
        assert!(validate_peer_url("http://10.0.0.1:8080/#frag", true).is_err());
        assert!(validate_peer_url("http://Metadata.Google.Internal./", true).is_err());
        assert!(validate_peer_url("http://metadata.goog/", true).is_err());
        assert!(validate_peer_url("http://instance-data/", true).is_err());
        assert!(validate_peer_url("http://metadata/", true).is_err());
        assert!(validate_peer_url("http://169.254.169.254/latest/meta-data", true).is_err());
        assert!(validate_peer_url("ftp://10.0.0.1/", true).is_err());
    }

    #[tokio::test]
    async fn metrics_cardinality_capped_at_4096() {
        let dir = std::env::temp_dir().join(format!("agw-metrics-cap-{}", gen_token()));
        let app = App::load(dir.clone()).await.unwrap();
        for i in 0..4100 {
            app.log_route(RouteEntry {
                ts: 1,
                src: format!("src-{i}"),
                dst: "dst-a".into(),
                method: "POST".into(),
                status: 200,
                bytes: 10,
                latency_ms: 1,
                rpc_method: None,
                rpc_id: None,
                preview: None,
                resp_preview: None,
                task_state: None,
                task_id: None,
                context_id: None,
            })
            .await;
        }
        let m = app.metrics.lock().unwrap();
        assert!(m.len() <= 4096);
        assert_eq!(m.len(), 4096);
        assert_eq!(m.get("_other\t_other\tOTHER\t0"), Some(&5));
        drop(m);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn password_bounds_and_session_invalidation() {
        let dir = std::env::temp_dir().join(format!("agw-pw-bounds-{}", gen_token()));
        let app = App::load(dir.clone()).await.unwrap();
        let long_pw = "a".repeat(257);
        assert_eq!(
            app.set_admin_password(None, &long_pw).await,
            Err("password must be at most 256 bytes")
        );
        assert!(!app.verify_admin_password(&long_pw).await);

        let initial = "a".repeat(256);
        assert!(app.set_admin_password(None, &initial).await.is_ok());
        assert!(app.verify_admin_password(&initial).await);

        let s1 = app.create_session();
        let s2 = app.create_session();
        assert!(app.session_valid(&s1));
        assert!(app.session_valid(&s2));

        // Changing an existing password revokes all existing sessions.
        assert!(app
            .set_admin_password(Some(&initial), "new-secret-pass-2")
            .await
            .is_ok());
        assert!(!app.session_valid(&s1));
        assert!(!app.session_valid(&s2));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn sessions_capped_at_256() {
        let dir = std::env::temp_dir().join(format!("agw-sess-cap-{}", gen_token()));
        let app = App::load(dir.clone()).await.unwrap();
        // Insert an expired entry and one with the smallest future expiry.
        let expired = "expired_tok".to_string();
        let oldest = "oldest_tok".to_string();
        {
            let mut s = app.sessions.lock().unwrap();
            let ts = now();
            s.insert(expired.clone(), ts - 10);
            s.insert(oldest.clone(), ts + 5);
            for i in 0..255 {
                s.insert(format!("tok-{i}"), ts + 1000 + i as i64);
            }
        }
        let newest = app.create_session();
        let s = app.sessions.lock().unwrap();
        assert_eq!(s.len(), 256);
        assert!(!s.contains_key(&expired));
        assert!(!s.contains_key(&oldest));
        assert!(s.contains_key(&newest));
        drop(s);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn private_atomic_persist_and_gateway_rotation() {
        let dir = std::env::temp_dir().join(format!("agw-priv-persist-{}", gen_token()));
        let app = App::load(dir.clone()).await.unwrap();
        let old_gw = app.inner.read().await.gateway_token.clone();
        let new_gw = app.regenerate_gateway().await;
        assert_ne!(old_gw, new_gw);
        assert_eq!(app.inner.read().await.gateway_token, new_gw);

        let state_path = dir.join("state.json");
        assert!(state_path.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&state_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let log_path = dir.join("test.jsonl");
        let rotated_path = dir.join("test.jsonl.1");
        append_private_rotated(&log_path, &rotated_path, 20, "12345678901\n").unwrap();
        append_private_rotated(&log_path, &rotated_path, 20, "abcdefghijk\n").unwrap();
        assert!(rotated_path.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&log_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn v1_wrapped_task_state_and_context_extraction() {
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": "1",
            "result": {
                "task": {
                    "kind": "task",
                    "id": "t-v1",
                    "contextId": "ctx-v1",
                    "status": { "state": "TASK_STATE_WORKING" }
                }
            }
        });
        let raw = serde_json::to_vec(&body).unwrap();
        let (state, tid, _) = audit_extract_response(&raw);
        assert_eq!(state.as_deref(), Some("TASK_STATE_WORKING"));
        assert_eq!(tid.as_deref(), Some("t-v1"));
        assert_eq!(
            audit_extract_response_context(&raw).as_deref(),
            Some("ctx-v1")
        );

        let flat = serde_json::json!({
            "result": { "contextId": "ctx-flat" }
        });
        let flat_raw = serde_json::to_vec(&flat).unwrap();
        assert_eq!(
            audit_extract_response_context(&flat_raw).as_deref(),
            Some("ctx-flat")
        );
    }

    #[test]
    fn read_ndjson_rotated_streams_dot1_then_current() {
        let dir = std::env::temp_dir().join(format!("agw-ndjson-rot-{}", gen_token()));
        std::fs::create_dir_all(&dir).unwrap();
        let chat_1 = dir.join("chat.jsonl.1");
        let chat_0 = dir.join("chat.jsonl");
        let m1 = ChatMessage {
            id: 1,
            ts: 10,
            conv: "dm:a:b".into(),
            src: "a".into(),
            text: "older".into(),
            kind: "chat".into(),
            status: "ok".into(),
            error: None,
        };
        let m2 = ChatMessage {
            id: 2,
            ts: 20,
            conv: "dm:a:b".into(),
            src: "b".into(),
            text: "newer".into(),
            kind: "chat".into(),
            status: "ok".into(),
            error: None,
        };
        let mut rot_bytes = Vec::new();
        rot_bytes.extend_from_slice(serde_json::to_string(&m1).unwrap().as_bytes());
        rot_bytes.extend_from_slice(b"\nnot-json\n\xff\xfe\xfd\n");
        rot_bytes.extend_from_slice(&vec![b'x'; MAX_NDJSON_LINE + 32]);
        rot_bytes.extend_from_slice(b"\n");
        rot_bytes.extend_from_slice(serde_json::to_string(&m2).unwrap().as_bytes());
        rot_bytes.extend_from_slice(b"\n");
        std::fs::write(&chat_1, &rot_bytes).unwrap();

        let m3 = ChatMessage {
            id: 3,
            ts: 30,
            conv: "dm:a:b".into(),
            src: "a".into(),
            text: "newest".into(),
            kind: "chat".into(),
            status: "ok".into(),
            error: None,
        };
        std::fs::write(
            &chat_0,
            format!("\n{}\n", serde_json::to_string(&m3).unwrap()),
        )
        .unwrap();

        let records = read_chat_records(&dir);
        assert_eq!(records.len(), 3);
        assert_eq!(records[0].text, "older");
        assert_eq!(records[1].text, "newer");
        assert_eq!(records[2].text, "newest");
        let _ = std::fs::remove_dir_all(dir);
    }
}

// tiny inline url parser usage — avoid an extra dependency? `url` is already a reqwest dep; declare it.
