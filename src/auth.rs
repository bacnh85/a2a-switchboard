use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use std::convert::Infallible;
use std::net::SocketAddr;
use subtle::ConstantTimeEq;

fn normalize_ip(ip: std::net::IpAddr) -> std::net::IpAddr {
    match ip {
        std::net::IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => std::net::IpAddr::V4(v4),
            None => std::net::IpAddr::V6(v6),
        },
        v4 => v4,
    }
}

/// Infallible client-IP extractor: falls back to "unknown" when connect info
/// is absent (e.g. tower::ServiceExt::oneshot in tests). Trusts
/// `X-Forwarded-For` only when the TCP peer IP is in `trusted_proxies`.
pub struct ClientIp(pub String);

impl axum::extract::FromRequestParts<crate::state::AppState> for ClientIp {
    type Rejection = Infallible;
    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &crate::state::AppState,
    ) -> Result<Self, Self::Rejection> {
        let sock_ip = parts
            .extensions
            .get::<axum::extract::ConnectInfo<SocketAddr>>()
            .map(|a| a.0.ip())
            .or_else(|| parts.extensions.get::<SocketAddr>().map(|a| a.ip()));

        let ip = match sock_ip {
            Some(ip) => {
                let ip = normalize_ip(ip);
                let trusted = state.trusted_proxies.read().unwrap();
                let is_trusted = |candidate: &std::net::IpAddr| {
                    let norm = normalize_ip(*candidate);
                    trusted.iter().any(|p| normalize_ip(*p) == norm)
                };
                if !trusted.is_empty() && is_trusted(&ip) {
                    let xff_ips: Vec<std::net::IpAddr> = parts
                        .headers
                        .get_all("x-forwarded-for")
                        .iter()
                        .filter_map(|v| v.to_str().ok())
                        .flat_map(|s| s.split(','))
                        .filter_map(|part| part.trim().parse::<std::net::IpAddr>().ok())
                        .collect();
                    xff_ips
                        .iter()
                        .rev()
                        .find(|candidate| !is_trusted(candidate))
                        .or_else(|| xff_ips.first())
                        .copied()
                        .map(normalize_ip)
                        .unwrap_or(ip)
                        .to_string()
                } else {
                    ip.to_string()
                }
            }
            None => "unknown".into(),
        };
        Ok(ClientIp(ip))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    /// Bootstrap token: registrant is auto-accepted.
    Bootstrap,
    /// Gateway token: registrant goes to the pending queue unless already accepted.
    Gateway,
    /// A peer's unique caller token (per-peer identity, issued at registration).
    Peer,
}

/// Extract bearer token from Authorization header or X-Gateway-Token.
pub fn extract_token(headers: &HeaderMap) -> Option<String> {
    if let Some(v) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        // RFC 7235: the auth-scheme is case-insensitive. A Bearer scheme with
        // an empty token yields None — a "" credential must never classify
        // (empty Persisted token fields would otherwise match trivially).
        let mut parts = v.split_whitespace();
        if parts
            .next()
            .is_some_and(|s| s.eq_ignore_ascii_case("bearer"))
        {
            return parts
                .next()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_string);
        }
    }
    headers
        .get("x-gateway-token")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string)
}

pub fn ct_eq(a: &str, b: &str) -> bool {
    a.as_bytes().ct_eq(b.as_bytes()).into()
}

/// Constant-time token check against both tokens; both comparisons always run.
pub fn classify_token(token: &str, gateway: &str, bootstrap: &str) -> Option<TokenKind> {
    let is_boot = ct_eq(token, bootstrap);
    let is_gw = ct_eq(token, gateway);
    if is_boot {
        Some(TokenKind::Bootstrap)
    } else if is_gw {
        Some(TokenKind::Gateway)
    } else {
        None
    }
}

fn rpc_err(status: StatusCode, code: i64, msg: &str) -> Response {
    (
        status,
        axum::Json(serde_json::json!({
            "jsonrpc": "2.0", "id": null,
            "error": { "code": code, "message": msg }
        })),
    )
        .into_response()
}

pub fn unauthorized() -> Response {
    rpc_err(
        StatusCode::UNAUTHORIZED,
        -32001,
        "invalid or missing gateway token",
    )
}

pub fn forbidden() -> Response {
    rpc_err(StatusCode::FORBIDDEN, -32002, "peer is not accepted")
}

pub fn too_many() -> Response {
    let mut res = rpc_err(StatusCode::TOO_MANY_REQUESTS, -32003, "rate limit exceeded");
    // Fixed 60s window — tell well-behaved clients (pi-a2a, hermes) when to retry.
    res.headers_mut().insert(
        header::RETRY_AFTER,
        axum::http::HeaderValue::from_static("60"),
    );
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::{ConnectInfo, FromRequestParts};
    use axum::http::Request;
    use std::net::{IpAddr, Ipv4Addr};

    #[tokio::test]
    async fn client_ip_respects_trusted_proxies() {
        let dir = std::env::temp_dir().join(format!("agw-clientip-{}", crate::state::gen_token()));
        let app = std::sync::Arc::new(crate::state::App::load(dir.clone()).await.unwrap());

        // Untrusted proxy (trusted_proxies empty) -> ignore XFF
        let mut req = Request::builder()
            .header("x-forwarded-for", "1.2.3.4")
            .body(())
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)),
            1234,
        )));
        let (mut parts, _) = req.into_parts();
        let ClientIp(ip) = ClientIp::from_request_parts(&mut parts, &app)
            .await
            .unwrap();
        assert_eq!(ip, "10.0.0.2");

        // Trusted proxy -> pick rightmost non-trusted XFF IP
        *app.trusted_proxies.write().unwrap() = vec![IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2))];
        let mut req = Request::builder()
            .header("x-forwarded-for", "9.9.9.9, 203.0.113.5, 10.0.0.2")
            .body(())
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)),
            1234,
        )));
        let (mut parts, _) = req.into_parts();
        let ClientIp(ip) = ClientIp::from_request_parts(&mut parts, &app)
            .await
            .unwrap();
        assert_eq!(ip, "203.0.113.5");

        // Dual-stack IPv4-mapped IPv6 socket IP matches IPv4 trusted proxy entry
        let mut req = Request::builder()
            .header("x-forwarded-for", "203.0.113.9, ::ffff:10.0.0.2")
            .body(())
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(SocketAddr::new(
            IpAddr::V6("::ffff:10.0.0.2".parse().unwrap()),
            1234,
        )));
        let (mut parts, _) = req.into_parts();
        let ClientIp(ip) = ClientIp::from_request_parts(&mut parts, &app)
            .await
            .unwrap();
        assert_eq!(ip, "203.0.113.9");

        let _ = std::fs::remove_dir_all(dir);
    }
}
