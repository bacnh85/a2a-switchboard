use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct Config {
    pub bind: String,
    pub data_dir: PathBuf,
    pub heartbeat_sec: u64,
    /// Set when a TLS terminator (or AGW_TLS_*) fronts the gateway — adds the
    /// `Secure` attribute to session cookies (issue #5).
    pub cookie_secure: bool,
    /// routing.jsonl size cap in MiB before rotation (0 disables the file log).
    pub routing_log_max_mb: u64,
    /// false → drop audit previews from the routing log (secrets can hide in
    /// free-text parts that key-name redaction cannot see).
    pub audit_previews: bool,
    /// Allow loopback URLs (`localhost`, `127.0.0.0/8`, `::1`) as peer endpoints
    /// (defaults to `binds_localhost()`).
    pub allow_loopback_urls: bool,
    /// Demote manually-accepted peers back to `Pending` on any URL change.
    pub reapprove_on_url_change: bool,
    /// Reverse-proxy IPs whose `X-Forwarded-For` header is trusted.
    pub trusted_proxies: Vec<std::net::IpAddr>,
    /// Always require auth on `/metrics`, even when bound to localhost.
    pub metrics_require_auth: bool,
}

#[derive(Debug, Default, serde::Deserialize)]
struct FileCfg {
    #[serde(default)]
    server: Option<ServerCfg>,
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(default)]
struct ServerCfg {
    bind: Option<String>,
    data_dir: Option<String>,
    heartbeat_sec: Option<u64>,
    cookie_secure: Option<bool>,
    routing_log_max_mb: Option<u64>,
    audit_previews: Option<bool>,
    allow_loopback_urls: Option<bool>,
    reapprove_on_url_change: Option<bool>,
    trusted_proxies: Option<Vec<String>>,
    metrics_require_auth: Option<bool>,
}

fn parse_bool_env(v: &str) -> bool {
    v != "0" && !v.eq_ignore_ascii_case("false")
}

fn parse_proxy_ips<'a>(
    items: impl IntoIterator<Item = &'a str>,
    ctx: &str,
) -> anyhow::Result<Vec<std::net::IpAddr>> {
    items
        .into_iter()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|ip| {
            ip.parse::<std::net::IpAddr>()
                .map_err(|e| anyhow::anyhow!("invalid {ctx} IP '{ip}': {e}"))
        })
        .collect()
}

impl Config {
    /// config.toml (optional) < environment variables < defaults.
    pub fn load() -> anyhow::Result<Self> {
        let mut bind = "127.0.0.1:9920".to_string();
        let mut data_dir = PathBuf::from("data");
        let mut heartbeat_sec = 30u64;
        let mut cookie_secure = false;
        let mut routing_log_max_mb = 64u64;
        let mut audit_previews = true;
        let mut allow_loopback_urls: Option<bool> = None;
        let mut reapprove_on_url_change = false;
        let mut trusted_proxies: Vec<std::net::IpAddr> = Vec::new();
        let mut metrics_require_auth = false;

        if let Ok(raw) = std::fs::read_to_string("config.toml") {
            let f: FileCfg = toml::from_str(&raw)?;
            if let Some(s) = f.server {
                if let Some(v) = s.bind {
                    bind = v;
                }
                if let Some(v) = s.data_dir {
                    data_dir = PathBuf::from(v);
                }
                if let Some(v) = s.heartbeat_sec {
                    heartbeat_sec = v;
                }
                if let Some(v) = s.cookie_secure {
                    cookie_secure = v;
                }
                if let Some(v) = s.routing_log_max_mb {
                    routing_log_max_mb = v;
                }
                if let Some(v) = s.audit_previews {
                    audit_previews = v;
                }
                if let Some(v) = s.allow_loopback_urls {
                    allow_loopback_urls = Some(v);
                }
                if let Some(v) = s.reapprove_on_url_change {
                    reapprove_on_url_change = v;
                }
                if let Some(list) = s.trusted_proxies {
                    trusted_proxies =
                        parse_proxy_ips(list.iter().map(String::as_str), "server.trusted_proxies")?;
                }
                if let Some(v) = s.metrics_require_auth {
                    metrics_require_auth = v;
                }
            }
        }
        if let Ok(v) = std::env::var("AGW_BIND") {
            bind = v;
        }
        if let Ok(v) = std::env::var("AGW_DATA_DIR") {
            data_dir = PathBuf::from(v);
        }
        if let Ok(v) = std::env::var("AGW_HEARTBEAT_SEC") {
            heartbeat_sec = v
                .parse()
                .map_err(|_| anyhow::anyhow!("AGW_HEARTBEAT_SEC must be an integer"))?;
        }
        if let Ok(v) = std::env::var("AGW_COOKIE_SECURE") {
            cookie_secure = parse_bool_env(&v);
        }
        if let Ok(v) = std::env::var("AGW_ROUTING_LOG_MAX_MB") {
            routing_log_max_mb = v
                .parse()
                .map_err(|_| anyhow::anyhow!("AGW_ROUTING_LOG_MAX_MB must be an integer"))?;
        }
        if let Ok(v) = std::env::var("AGW_AUDIT_PREVIEWS") {
            audit_previews = parse_bool_env(&v);
        }
        if let Ok(v) = std::env::var("AGW_ALLOW_LOOPBACK_URLS") {
            allow_loopback_urls = Some(parse_bool_env(&v));
        }
        if let Ok(v) = std::env::var("AGW_REAPPROVE_ON_URL_CHANGE") {
            reapprove_on_url_change = parse_bool_env(&v);
        }
        if let Ok(v) = std::env::var("AGW_TRUSTED_PROXIES") {
            trusted_proxies = parse_proxy_ips(v.split(','), "AGW_TRUSTED_PROXIES")?;
        }
        if let Ok(v) = std::env::var("AGW_METRICS_REQUIRE_AUTH") {
            metrics_require_auth = parse_bool_env(&v);
        }
        let mut cfg = Self {
            bind,
            data_dir,
            heartbeat_sec,
            cookie_secure,
            routing_log_max_mb,
            audit_previews,
            allow_loopback_urls: false,
            reapprove_on_url_change,
            trusted_proxies,
            metrics_require_auth,
        };
        cfg.allow_loopback_urls = allow_loopback_urls.unwrap_or_else(|| cfg.binds_localhost());
        Ok(cfg)
    }

    pub fn binds_localhost(&self) -> bool {
        self.bind.starts_with("127.0.0.1")
            || self.bind.starts_with("localhost")
            || self.bind.starts_with("[::1]")
    }
}
