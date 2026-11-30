use serde::Deserialize;
use std::path::Path;
use tracing::{error, info};

#[derive(Debug, Clone, Deserialize)]
pub struct RouteConfig {
    pub host: String,
    pub backends: Vec<BackendConfig>,
    /// Health-check path for every backend in this route (e.g. "/api/health").
    /// A backend's own `health_path` overrides it. Unset = GET the backend URL as written.
    #[serde(default)]
    pub health_path: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LbConfig {
    pub server: ServerConfig,
    pub health: HealthConfig,
    #[serde(default)]
    pub routes: Vec<RouteConfig>,
    #[serde(default)]
    pub log: LogConfig,
    #[serde(default)]
    pub stats: StatsConfig,
}

/// `[stats]` section: the `/_lb/` dashboard and `/_lb/stats` JSON.
/// Restart required to change.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct StatsConfig {
    /// false = no `/_lb/*` endpoints anywhere; those paths are proxied like any other.
    pub enabled: bool,
    /// Serve the stats endpoints on this separate (plain HTTP) listener only,
    /// e.g. "127.0.0.1:9090", instead of on the main traffic listener.
    pub bind: Option<String>,
}

impl Default for StatsConfig {
    fn default() -> Self {
        Self { enabled: true, bind: None }
    }
}

/// `[log]` section. Everything is optional.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct LogConfig {
    /// Log file path. Unset = log to stdout. Restart required to change.
    pub file: Option<String>,
    /// Rotate the log file when it reaches this size (MB).
    pub max_size_mb: u64,
    /// Number of rotated files to keep (tinylb.log.1 .. .N).
    pub max_files: u32,
    /// Repeated per-request errors (backend down, connect failures) are
    /// logged once per this many seconds with a suppressed count.
    /// 0 = log every error. Hot-reloadable.
    pub error_summary_secs: u64,
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            file: None,
            max_size_mb: 50,
            max_files: 3,
            error_summary_secs: crate::throttle::DEFAULT_WINDOW_SECS,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ServerConfig {
    pub bind: String,
    pub tls_cert: Option<String>,
    pub tls_key: Option<String>,
    /// TCP connect timeout to a backend. A backend that drops SYNs (host down,
    /// firewalled) fails with 502 after this long instead of hanging for the OS
    /// default (~2 min). Restart required to change.
    #[serde(default = "default_connect_timeout_secs")]
    pub connect_timeout_secs: u64,
}

fn default_connect_timeout_secs() -> u64 {
    5
}

#[derive(Debug, Clone, Deserialize)]
pub struct HealthConfig {
    pub interval_secs: u64,
    pub timeout_secs: u64,
    pub unhealthy_cooldown_secs: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct BackendConfig {
    pub url: String,
    #[serde(default = "default_max_connections")]
    pub max_connections: usize,
    #[serde(default)]
    pub drain: bool,
    /// Health-check path for this backend; overrides the route's `health_path`.
    #[serde(default)]
    pub health_path: Option<String>,
}

fn default_max_connections() -> usize {
    5000
}

impl LbConfig {
    pub fn load(path: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let content = std::fs::read_to_string(path)?;
        let config: LbConfig = toml::from_str(&content)?;
        config.validate()?;
        Ok(config)
    }

    /// Semantic checks beyond TOML parsing. A config that fails these is
    /// rejected at startup, and on reload the previous config stays live.
    pub fn validate(&self) -> Result<(), String> {
        if self.routes.is_empty() {
            return Err("config has no [[routes]]; refusing to run with an empty routing table".into());
        }
        self.server
            .bind
            .parse::<std::net::SocketAddr>()
            .map_err(|e| format!("server.bind {:?}: {}", self.server.bind, e))?;
        if let Some(b) = &self.stats.bind {
            b.parse::<std::net::SocketAddr>()
                .map_err(|e| format!("stats.bind {:?}: {}", b, e))?;
        }
        let mut hosts = std::collections::HashSet::new();
        for r in &self.routes {
            if !hosts.insert(r.host.to_ascii_lowercase()) {
                return Err(format!("duplicate route host {:?}", r.host));
            }
        }
        if self.server.connect_timeout_secs == 0 {
            return Err("server.connect_timeout_secs must be > 0".into());
        }
        for r in &self.routes {
            crate::backends::HostMatch::parse(&r.host)?;
            if r.backends.is_empty() {
                return Err(format!("route {:?} has no backends", r.host));
            }
            check_health_path(&r.health_path, &r.host)?;
            for b in &r.backends {
                b.url
                    .parse::<hyper::Uri>()
                    .ok()
                    .filter(|u| u.authority().is_some())
                    .filter(|u| matches!(u.scheme_str(), Some("http" | "ws")))
                    .ok_or_else(|| {
                        format!(
                            "backend url {:?} must be an absolute http:// URL, e.g. http://host:3000 \
                             (TLS to backends, https:// / wss://, is not supported)",
                            b.url
                        )
                    })?;
                check_health_path(&b.health_path, &b.url)?;
            }
        }
        Ok(())
    }
}

fn check_health_path(p: &Option<String>, owner: &str) -> Result<(), String> {
    match p {
        Some(p) if !p.starts_with('/') => Err(format!(
            "health_path {:?} for {:?} must start with '/'",
            p, owner
        )),
        _ => Ok(()),
    }
}

/// Reload configuration from disk. Returns the new config or logs an error and returns None.
pub fn reload_config(path: &Path) -> Option<LbConfig> {
    match LbConfig::load(path) {
        Ok(config) => {
            info!(
                routes = config.routes.len(),
                bind = %config.server.bind,
                "Configuration reloaded successfully"
            );
            Some(config)
        }
        Err(e) => {
            error!(error = %e, "Failed to reload configuration; keeping previous configuration");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every config shipped in the repo must parse and validate.
    #[test]
    fn shipped_configs_are_valid() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut paths = vec![root.join("lb.toml")];
        for dir in ["examples/docker-compose", "examples/tls"] {
            for e in std::fs::read_dir(root.join(dir)).unwrap() {
                let p = e.unwrap().path().join("lb.toml");
                if p.exists() {
                    paths.push(p);
                }
            }
        }
        assert!(paths.len() >= 6, "{:?}", paths);
        for p in paths {
            LbConfig::load(&p).unwrap_or_else(|e| panic!("{}: {}", p.display(), e));
        }
    }

    fn parse(extra_server: &str, rest: &str) -> Result<LbConfig, String> {
        let s = format!(
            "[server]\nbind = \"127.0.0.1:1\"\n{}\n[health]\ninterval_secs = 1\ntimeout_secs = 1\nunhealthy_cooldown_secs = 1\n{}",
            extra_server, rest
        );
        let c: LbConfig = toml::from_str(&s).map_err(|e| e.to_string())?;
        c.validate().map(|_| c)
    }

    const ROUTE: &str = "[[routes]]\nhost = \"a.com\"\n[[routes.backends]]\nurl = \"http://b:1\"\n";

    #[test]
    fn defaults() {
        let c = parse("", ROUTE).unwrap();
        assert!(c.stats.enabled);
        assert!(c.stats.bind.is_none());
        assert_eq!(c.server.connect_timeout_secs, 5);
        assert!(c.routes[0].health_path.is_none());
    }

    #[test]
    fn rejects_empty_and_broken_routing() {
        assert!(parse("", "").unwrap_err().contains("no [[routes]]"));
        assert!(parse("", "[[routes]]\nhost = \"a.com\"\nbackends = []\n").unwrap_err().contains("no backends"));
        assert!(parse("", &ROUTE.replace("http://b:1", "b:1")).is_err());
        assert!(parse("", &ROUTE.replace("a.com", "api.*.a.com")).is_err());
        assert!(parse("", &format!("{}health_path = \"x\"\n", ROUTE)).unwrap_err().contains("must start with '/'"));
        assert!(parse("connect_timeout_secs = 0", ROUTE).is_err());
        assert!(parse("", &ROUTE.replace("http://", "https://")).unwrap_err().contains("not supported"));
        assert!(parse("", &ROUTE.replace("http://", "wss://")).is_err());
        assert!(parse("", &ROUTE.replace("http://", "ws://")).is_ok());
        assert!(parse("", &format!("{}{}", ROUTE, ROUTE.replace("a.com", "A.com"))).unwrap_err().contains("duplicate"));
        assert!(parse("", &format!("[stats]\nbind = \"nope\"\n{}", ROUTE)).unwrap_err().contains("stats.bind"));
    }
}
