# Security

This document is the threat model for a2a-switchboard. It states what the
system guarantees, what it explicitly does not, and how each decision maps to
code.

## Trust model

- The **operator** (you) is trusted: admin UI, tokens, admission decisions.
- **Accepted peers** are semi-trusted: they can send traffic to each other
  through the switchboard, but cannot read each other's credentials or
  hijack in-flight requests.
- **Unknown callers** are untrusted: they can attempt registration and
  probing; nothing more.

## Token classes

| Token | Power |
|---|---|
| Gateway token | Register (→ pending), proxy through accepted peers, read directory |
| Bootstrap token | Same as gateway + auto-accept on registration |
| Peer caller token | Per-peer, minted at registration: proxy, read directory, `/metrics`, **and manage its own peer** (PATCH / DELETE / re-register / channel-open) — **accepted peers only** for `/peer/*`, directory, and `/metrics`. Never grants any other peer. |
| Human peer token | Per-human, minted in Settings: proxy through accepted peers, read directory, `/metrics`, message the built-in `gateway` agent. Never manages any peer, never callable. |

- Both shared tokens are compared **in constant time** (`subtle` crate) — no timing oracle.
- Tokens are stored plaintext in `state.json` (back it up as a secret) and
  shown in Settings. They are **never** written to the routing log, the Agent
  Card, or envelope payloads.

**Per-peer management (issue #3 fix):** `POST /register` only accepts shared
`gateway` or `bootstrap` tokens (presenting a `caller_token` returns `401
Unauthorized`). Once a peer holds a `caller_token`, a shared token attempting
to re-register that name gets `409 Conflict`, and self-service updates and
channel management must use `PATCH /register`, `DELETE /register`, and
`GET /channel` (plus `POST /channel/response/{id}`) with that peer's
`caller_token`. Shared tokens still work for legacy entries registered before
caller tokens existed (fingerprint must match the registering token). A peer
that loses its caller token recovers via the operator (admin UI delete →
re-register), never via a shared token.

**Accepted-only caller tokens & channel teardown:** pending or revoked peers'
`caller_token`s cannot proxy (`/peer/*`), view the fleet directory
(`/.well-known/agent.json`), or read `/metrics` (and revoked callers get `403`
on `/peer/gateway/`). Revoking, rejecting, deleting, or deregistering a peer
immediately tears down any open reverse channel and fails its in-flight
requests (`502`).

## SSRF posture (deny-by-default egress)

- The proxy contacts **only** accepted peers' pinned registration URLs —
  never URLs from request bodies (webhooks/file parts pass through untouched).
- Redirects are never followed (`redirect::Policy::none`).
- Registration & egress URL blocklist: `http`/`https` only, non-empty host, no
  userinfo (`user:pass@host`) or URL fragments, no cloud metadata hostnames
  (`metadata.google.internal`, `metadata.goog`, `instance-data`, `metadata`),
  and no forbidden IPv4/IPv6 addresses (`is_forbidden_ip`):
  - **IPv4:** `0.0.0.0/8` (unspecified), `169.254.0.0/16` (link-local / cloud
    IMDS), broadcast (`255.255.255.255`), multicast (`224.0.0.0/4`), Alibaba
    IMDS (`100.100.100.200` — note that Tailscale CGNAT `100.64.0.0/10` is
    otherwise allowed), and loopback `127.0.0.0/8` when `!allow_loopback_urls`
    or resolved via DNS.
  - **IPv6:** `::` (unspecified), `ff00::/8` (multicast), `fe80::/10`
    (link-local), AWS IPv6 IMDS (`fd00:ec2::254`), and loopback `::1` when
    `!allow_loopback_urls` or resolved via DNS (IPv4-mapped IPv6
    `::ffff:a.b.c.d` is unwrapped and checked against the IPv4 rules).
- DNS-rebinding check (`check_egress_url`): non-localhost hostnames are
  resolved prior to outbound requests and blocked if resolution fails or
  returns any forbidden IP.
- `allow_loopback_urls` (env `AGW_ALLOW_LOOPBACK_URLS`) defaults to `true` only
  when bound to localhost, and `false` otherwise. Switching a manually-accepted
  non-loopback peer's URL to a loopback URL via `POST`/`PATCH /register`
  demotes it back to `pending` (requiring re-approval) and drops its channel;
  `reapprove_on_url_change=true` demotes on any URL change.
- Channel delivery resolves **only** same-origin relative URLs against the
  switchboard's own origin; the client rejects `..` paths and non-rooted paths
  before any local fetch.

## Reverse channel security

- `GET /channel?name=<peer>` binds the connection to the **name** (required)
  and authorizes it per-peer: the peer's own caller token, or (legacy entries
  without one only) the exact shared token that registered the peer. A shared
  token held by another registrant can no longer replace a peer's live
  channel (issue #3).
- Each connection gets a random 32-byte **`chan_secret`** (delivered in the
  `hello` event). Every response must echo it. Because pending requests are
  keyed by (peer, secret), a shared-token peer **cannot** answer another
  peer's requests — verified by the `channel_impersonation_rejected` test.
- Envelopes strip caller credentials (`Authorization`, `X-Gateway-Token`,
  `X-Gateway-Caller`, `Cookie`) and dynamic `Connection`-nominated hop-by-hop
  headers; when the destination peer has a registered `upstream_token`, the
  switchboard substitutes it as `Authorization: Bearer <upstream_token>` in the
  envelope.
- Correlation ids are single-use with a 600s deadline; unknown/foreign ids
  return 404.
- Body size cap 4MiB enforced **before** base64 decode on both sides (OOM
  guard — verified by `channel_oversized_response_rejected`).
- Hop-by-hop headers (`connection`, `keep-alive`, `te`, `trailers`,
  `transfer-encoding`, `upgrade`, proxy-*, plus dynamic `Connection` tokens)
  and auth-challenge headers (`set-cookie`, `www-authenticate`) are stripped
  from channel responses.

## Proxied HTTP

- Caller `Authorization`, `X-Gateway-Token`, `X-Gateway-Caller`, `Cookie`,
  and dynamic `Connection`-nominated headers are never forwarded; the peer's
  `upstream_token` is substituted when registered.
- Response filtering matches the channel path (hop-by-hop, `set-cookie`, and
  `www-authenticate` stripped).
- Request size cap 4 MiB; non-SSE upstream responses are streamed and capped at
  4 MiB (`502 Bad Gateway` if exceeded); SSE (`text/event-stream`) responses
  pass through unbuffered up to 16 MiB; timeout 600s (long agent tasks pass).

## Admin UI & observability

- **Never unauthenticated (0.6.0+)**. The first-run admin password is
  generated at startup and printed to the logs once (same pattern as the
  tokens); the UI is gated by `require_admin` from boot — there is no
  unauthenticated setup window (issue #4). Changing it requires the current
  password; the first-set-from-LAN form and its RFC1918 "local" heuristics
  are gone.
- Changing the admin password immediately invalidates all existing sessions
  and issues a fresh session cookie to the caller.
- Passwords are stored as **argon2id** PHC strings; legacy single-iteration
  SHA-256 entries are transparently upgraded on first successful login.
- Session cookies: `HttpOnly` + `SameSite=Lax`; add `Secure` with
  `AGW_COOKIE_SECURE=1` when a TLS terminator fronts the gateway. Sessions
  are fresh random tokens per login, TTL 12h, dropped on logout.
- Security headers on the SPA shell (`/` etc.): `Content-Security-Policy`,
  `X-Frame-Options: DENY`, `X-Content-Type-Options: nosniff`,
  `Referrer-Policy: no-referrer`, `Cache-Control: no-cache` (assets include
  `X-Content-Type-Options: nosniff`).
- `/metrics` requires a valid token (gateway, bootstrap, or accepted caller
  token) or admin session cookie whenever bound off-localhost,
  `metrics_require_auth=true`, any reverse-proxy header (`X-Forwarded-For`,
  `Forwarded`, `X-Real-IP`, `X-Forwarded-Proto`, `X-Forwarded-Host`) is
  present, or the `Host` header is non-local. `GET /healthz` stays
  unauthenticated (`{"ok":true}`) for container liveness probes.
- State files (`state.json`, `routing.jsonl`) are created **0600**.
- CSRF: state-changing POSTs on the admin router validate `Origin` against
  `Host` (or `Sec-Fetch-Site` when `Origin` is absent; SameSite=Lax covers
  the rest).

## Logging hygiene

- Routing log (`routing.jsonl`) stores metadata (ts, src, dst, method, status,
  bytes, latency, `rpc_method`, `rpc_id`, `task_state`, `task_id`,
  `context_id`) plus capped, heuristic-redacted `preview` / `resp_preview`
  fields (secret-looking keys replaced with `[redacted]`). Never stores
  tokens or full payloads; set `AGW_AUDIT_PREVIEWS=false` (or
  `audit_previews = false`) to omit `preview` / `resp_preview` completely.
- **Chat log (`chat.jsonl`)** stores the messenger history **including chat
  text** (cleartext, 0600, 16 MB rotation) — that is the feature. Captured
  agent↔agent `message/send` traffic obeys `AGW_AUDIT_PREVIEWS=false` like
  the audit previews; human/room/gateway messages are always stored. Back
  up the data dir as sensitive.
- Audit trail for the admin actions is in-process; no PII captured.

## Rate limits

Per-IP **rolling 60s window**: 20/min registration, 120/min proxy, channel
responses, and `/.well-known/agent.json`. No fixed-window boundary burst.
Channel queue depth 256; excess is 503 (retryable), not a silent drop.

## Reporting

See CONTRIBUTING.md — security findings go to the maintainer privately.
