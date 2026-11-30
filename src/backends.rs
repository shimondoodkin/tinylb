use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use tracing::{debug, info, warn};

use crate::config::{BackendConfig, HealthConfig, RouteConfig};
use crate::throttle::ErrorThrottle;

/// A single backend instance.
pub struct Backend {
    pub url: String,
    pub max_connections: AtomicUsize,
    pub drain: AtomicBool,
    pub healthy: AtomicBool,
    pub active_connections: AtomicUsize,
    /// Errors since last stats sample. Incremented atomically, reset by stats loop.
    pub error_count: AtomicUsize,
    pub last_health_check: Mutex<Instant>,
    /// Effective health-check path (backend's own, else the route's). None =
    /// GET the backend URL exactly as configured. Hot-reloadable.
    pub health_path: Mutex<Option<String>>,
    /// Throttles per-request HTTP proxy error logs for this backend.
    pub http_errors: ErrorThrottle,
    /// Throttles per-connection WebSocket dial error logs for this backend.
    pub ws_errors: ErrorThrottle,
}

impl Backend {
    pub fn new(config: &BackendConfig, route_health_path: Option<&str>) -> Self {
        Self {
            url: config.url.clone(),
            max_connections: AtomicUsize::new(config.max_connections),
            drain: AtomicBool::new(config.drain),
            healthy: AtomicBool::new(true), // assume healthy until first check
            active_connections: AtomicUsize::new(0),
            error_count: AtomicUsize::new(0),
            last_health_check: Mutex::new(Instant::now()),
            health_path: Mutex::new(effective_health_path(config, route_health_path)),
            http_errors: ErrorThrottle::new(),
            ws_errors: ErrorThrottle::new(),
        }
    }

    /// HTTP health check URL. ws:// / wss:// become http:// / https://.
    /// With a `health_path`, it's scheme + host:port + health_path; without
    /// one, the backend URL as written (so the default is the backend root).
    pub fn health_url(&self) -> String {
        let base = if self.url.starts_with("ws://") || self.url.starts_with("wss://") {
            self.url
                .replacen("ws://", "http://", 1)
                .replacen("wss://", "https://", 1)
        } else {
            self.url.clone()
        };
        let path = self.health_path.lock().unwrap().clone();
        match (path, base.parse::<hyper::Uri>()) {
            (Some(path), Ok(uri)) => match (uri.scheme_str(), uri.authority()) {
                (Some(scheme), Some(auth)) => format!("{}://{}{}", scheme, auth, path),
                _ => base,
            },
            _ => base,
        }
    }
}

impl std::fmt::Debug for Backend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Backend")
            .field("url", &self.url)
            .field("healthy", &self.healthy.load(Ordering::Relaxed))
            .field(
                "active_connections",
                &self.active_connections.load(Ordering::Relaxed),
            )
            .field("drain", &self.drain.load(Ordering::Relaxed))
            .finish()
    }
}

fn effective_health_path(config: &BackendConfig, route_health_path: Option<&str>) -> Option<String> {
    config
        .health_path
        .clone()
        .or_else(|| route_health_path.map(str::to_string))
}

/// How an incoming Host header is matched against a route.
#[derive(Debug, Clone)]
pub enum HostMatch {
    /// Exact host match, stored lowercased.
    Exact(String),
    /// Wildcard suffix including the leading dot, stored lowercased.
    /// E.g. config host `*.example.com` → suffix `.example.com`.
    Wildcard { suffix: String },
}

impl HostMatch {
    /// Parse a `host` config value into a `HostMatch`.
    /// Leading `*.` becomes a wildcard; anything else is exact.
    /// Returns an error string for invalid wildcards.
    pub fn parse(host: &str) -> Result<Self, String> {
        if let Some(rest) = host.strip_prefix("*.") {
            if rest.is_empty() {
                return Err(format!("invalid wildcard host {:?}: suffix is empty", host));
            }
            if rest.contains('*') {
                return Err(format!(
                    "invalid wildcard host {:?}: only a single leading '*.' is allowed",
                    host
                ));
            }
            Ok(HostMatch::Wildcard {
                suffix: format!(".{}", rest).to_ascii_lowercase(),
            })
        } else if host.contains('*') {
            Err(format!(
                "invalid host {:?}: '*' is only allowed as a leading '*.' wildcard",
                host
            ))
        } else {
            Ok(HostMatch::Exact(host.to_ascii_lowercase()))
        }
    }
}

/// A group of backends for a specific host route.
pub struct BackendGroup {
    pub host: String,
    pub match_kind: HostMatch,
    pub backends: RwLock<Vec<Arc<Backend>>>,
    /// Throttles "No healthy backend available" logs for this route.
    pub no_backend: ErrorThrottle,
}

impl BackendGroup {
    pub fn new(route: &RouteConfig) -> Result<Self, String> {
        let match_kind = HostMatch::parse(&route.host)?;
        let backends = route
            .backends
            .iter()
            .map(|c| Arc::new(Backend::new(c, route.health_path.as_deref())))
            .collect();
        Ok(Self {
            host: route.host.clone(),
            match_kind,
            backends: RwLock::new(backends),
            no_backend: ErrorThrottle::new(),
        })
    }

    /// Select the healthiest backend with the fewest active connections.
    pub fn select_backend(&self) -> Option<Arc<Backend>> {
        let backends = self.backends.read().unwrap();
        let mut best: Option<&Arc<Backend>> = None;
        let mut best_count = usize::MAX;

        for backend in backends.iter() {
            if backend.drain.load(Ordering::Relaxed) {
                continue;
            }
            if !backend.healthy.load(Ordering::Relaxed) {
                continue;
            }

            let active = backend.active_connections.load(Ordering::Relaxed);
            let max = backend.max_connections.load(Ordering::Relaxed);

            if active >= max {
                continue;
            }

            if active < best_count {
                best = Some(backend);
                best_count = active;
            }
        }

        best.cloned()
    }

    /// Apply new backend configs, preserving connection counts for existing backends.
    pub fn apply_backends(&self, configs: &[BackendConfig], route_health_path: Option<&str>) {
        let mut backends = self.backends.write().unwrap();

        let mut new_backends: Vec<Arc<Backend>> = Vec::with_capacity(configs.len());

        for config in configs {
            if let Some(existing) = backends.iter().find(|b| b.url == config.url) {
                existing
                    .max_connections
                    .store(config.max_connections, Ordering::Relaxed);
                existing.drain.store(config.drain, Ordering::Relaxed);
                *existing.health_path.lock().unwrap() =
                    effective_health_path(config, route_health_path);
                new_backends.push(Arc::clone(existing));
                info!(
                    url = %config.url,
                    max_connections = config.max_connections,
                    drain = config.drain,
                    "Updated existing backend"
                );
            } else {
                let backend = Arc::new(Backend::new(config, route_health_path));
                info!(url = %config.url, "Added new backend");
                new_backends.push(backend);
            }
        }

        for old in backends.iter() {
            if !new_backends.iter().any(|b| b.url == old.url) {
                let active = old.active_connections.load(Ordering::Relaxed);
                warn!(
                    url = %old.url,
                    active_connections = active,
                    "Backend removed from config (existing connections will drain)"
                );
            }
        }

        *backends = new_backends;
    }
}

/// Registry holding all backend groups, keyed by host.
pub struct BackendRegistry {
    pub groups: RwLock<Vec<Arc<BackendGroup>>>,
}

impl BackendRegistry {
    pub fn new(routes: &[RouteConfig]) -> Result<Self, String> {
        let mut groups = Vec::with_capacity(routes.len());
        for r in routes {
            groups.push(Arc::new(BackendGroup::new(r)?));
        }
        Ok(Self {
            groups: RwLock::new(groups),
        })
    }

    /// Find a backend group by Host header value (strips port if present).
    /// Tries exact match first, then falls back to the longest-suffix wildcard.
    pub fn find_group(&self, host: &str) -> Option<Arc<BackendGroup>> {
        let host = host
            .split(':')
            .next()
            .unwrap_or(host)
            .to_ascii_lowercase();
        let groups = self.groups.read().unwrap();

        // 1. Exact match wins.
        if let Some(g) = groups.iter().find(|g| match &g.match_kind {
            HostMatch::Exact(h) => h == &host,
            _ => false,
        }) {
            return Some(g.clone());
        }

        // 2. Longest-suffix wildcard match.
        groups
            .iter()
            .filter_map(|g| match &g.match_kind {
                HostMatch::Wildcard { suffix } if host.ends_with(suffix.as_str()) => {
                    Some((suffix.len(), g))
                }
                _ => None,
            })
            .max_by_key(|(len, _)| *len)
            .map(|(_, g)| Arc::clone(g))
    }

    /// Apply a new configuration with routes.
    pub fn apply_config(&self, routes: &[RouteConfig]) -> Result<(), String> {
        // Validate all routes up-front so a bad config doesn't half-apply.
        for r in routes {
            HostMatch::parse(&r.host)?;
        }

        let mut groups = self.groups.write().unwrap();
        let mut new_groups: Vec<Arc<BackendGroup>> = Vec::with_capacity(routes.len());

        for route in routes {
            if let Some(existing) = groups.iter().find(|g| g.host == route.host) {
                // Update backends within the existing group
                existing.apply_backends(&route.backends, route.health_path.as_deref());
                new_groups.push(Arc::clone(existing));
            } else {
                // Safe to unwrap: we validated above.
                let group = Arc::new(BackendGroup::new(route).unwrap());
                info!(host = %route.host, "Added new route");
                new_groups.push(group);
            }
        }

        for old in groups.iter() {
            if !new_groups.iter().any(|g| g.host == old.host) {
                warn!(host = %old.host, "Route removed from config");
            }
        }

        *groups = new_groups;
        Ok(())
    }
}

/// RAII guard that decrements the backend's active connection count on drop.
pub struct ConnectionGuard {
    backend: Arc<Backend>,
}

impl ConnectionGuard {
    pub fn new(backend: Arc<Backend>) -> Self {
        backend.active_connections.fetch_add(1, Ordering::Relaxed);
        debug!(
            url = %backend.url,
            active = backend.active_connections.load(Ordering::Relaxed),
            "Connection opened"
        );
        Self { backend }
    }
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.backend
            .active_connections
            .fetch_sub(1, Ordering::Relaxed);
        debug!(
            url = %self.backend.url,
            active = self.backend.active_connections.load(Ordering::Relaxed),
            "Connection closed"
        );
    }
}

/// Run periodic health checks against all backends in all groups.
pub async fn health_check_loop(registry: Arc<BackendRegistry>, health_config: HealthConfig) {
    let interval = Duration::from_secs(health_config.interval_secs);
    let timeout = Duration::from_secs(health_config.timeout_secs);
    let cooldown = Duration::from_secs(health_config.unhealthy_cooldown_secs);

    let client = reqwest::Client::builder()
        .timeout(timeout)
        .build()
        .expect("Failed to build HTTP client for health checks");

    loop {
        tokio::time::sleep(interval).await;

        let groups = {
            let lock = registry.groups.read().unwrap();
            lock.clone()
        };

        for group in &groups {
            let backends = {
                let lock = group.backends.read().unwrap();
                lock.clone()
            };

            for backend in &backends {
                // If unhealthy, check cooldown before retrying
                if !backend.healthy.load(Ordering::Relaxed) {
                    let last_check = *backend.last_health_check.lock().unwrap();
                    if last_check.elapsed() < cooldown {
                        continue;
                    }
                }

                let url = backend.health_url();
                let result = client.get(&url).send().await;

                // Update last check time
                *backend.last_health_check.lock().unwrap() = Instant::now();

                match result {
                    Ok(resp) if resp.status().is_success() => {
                        if !backend.healthy.load(Ordering::Relaxed) {
                            info!(url = %backend.url, "Backend became healthy");
                        }
                        backend.healthy.store(true, Ordering::Relaxed);
                    }
                    Ok(resp) => {
                        let was_healthy = backend.healthy.swap(false, Ordering::Relaxed);
                        if was_healthy {
                            warn!(
                                url = %backend.url,
                                status = %resp.status(),
                                "Backend became unhealthy (bad status)"
                            );
                        }
                    }
                    Err(e) => {
                        let was_healthy = backend.healthy.swap(false, Ordering::Relaxed);
                        if was_healthy {
                            warn!(
                                url = %backend.url,
                                error = %e,
                                "Backend became unhealthy (request failed)"
                            );
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(host: &str) -> RouteConfig {
        RouteConfig {
            host: host.to_string(),
            backends: vec![],
            health_path: None,
        }
    }

    fn registry(hosts: &[&str]) -> BackendRegistry {
        let routes: Vec<RouteConfig> = hosts.iter().map(|h| route(h)).collect();
        BackendRegistry::new(&routes).unwrap()
    }

    fn backend_cfg(url: &str, hp: Option<&str>) -> BackendConfig {
        BackendConfig {
            url: url.to_string(),
            max_connections: 10,
            drain: false,
            health_path: hp.map(str::to_string),
        }
    }

    #[test]
    fn health_url_defaults_to_backend_url_as_written() {
        let b = Backend::new(&backend_cfg("http://10.0.0.5:3000", None), None);
        assert_eq!(b.health_url(), "http://10.0.0.5:3000");
        let b = Backend::new(&backend_cfg("ws://10.0.0.5:3000/", None), None);
        assert_eq!(b.health_url(), "http://10.0.0.5:3000/");
    }

    #[test]
    fn health_url_uses_route_health_path() {
        let b = Backend::new(&backend_cfg("http://10.0.0.5:3000", None), Some("/api/health"));
        assert_eq!(b.health_url(), "http://10.0.0.5:3000/api/health");
    }

    #[test]
    fn health_url_backend_path_overrides_route_and_replaces_url_path() {
        let b = Backend::new(
            &backend_cfg("ws://10.0.0.5:3000/ignored", Some("/healthz?deep=1")),
            Some("/api/health"),
        );
        assert_eq!(b.health_url(), "http://10.0.0.5:3000/healthz?deep=1");
    }

    #[test]
    fn health_path_is_hot_reloaded() {
        let route = RouteConfig {
            host: "a.com".into(),
            backends: vec![backend_cfg("http://10.0.0.5:3000", None)],
            health_path: None,
        };
        let g = BackendGroup::new(&route).unwrap();
        let before = Arc::clone(&g.backends.read().unwrap()[0]);
        assert_eq!(before.health_url(), "http://10.0.0.5:3000");
        g.apply_backends(&route.backends, Some("/api/health"));
        let after = Arc::clone(&g.backends.read().unwrap()[0]);
        assert!(Arc::ptr_eq(&before, &after), "existing backend must be kept, not replaced");
        assert_eq!(after.health_url(), "http://10.0.0.5:3000/api/health");
    }

    #[test]
    fn parse_exact_host() {
        let m = HostMatch::parse("example.com").unwrap();
        assert!(matches!(m, HostMatch::Exact(ref s) if s == "example.com"));
    }

    #[test]
    fn parse_exact_lowercases() {
        let m = HostMatch::parse("Example.COM").unwrap();
        assert!(matches!(m, HostMatch::Exact(ref s) if s == "example.com"));
    }

    #[test]
    fn parse_wildcard_stores_suffix_with_leading_dot() {
        let m = HostMatch::parse("*.example.com").unwrap();
        assert!(matches!(m, HostMatch::Wildcard { ref suffix } if suffix == ".example.com"));
    }

    #[test]
    fn parse_wildcard_lowercases_suffix() {
        let m = HostMatch::parse("*.Example.COM").unwrap();
        assert!(matches!(m, HostMatch::Wildcard { ref suffix } if suffix == ".example.com"));
    }

    #[test]
    fn parse_rejects_bare_star() {
        assert!(HostMatch::parse("*").is_err());
    }

    #[test]
    fn parse_rejects_star_dot_empty() {
        assert!(HostMatch::parse("*.").is_err());
    }

    #[test]
    fn parse_rejects_mid_label_wildcard() {
        assert!(HostMatch::parse("api.*.example.com").is_err());
    }

    #[test]
    fn parse_rejects_partial_label_wildcard() {
        assert!(HostMatch::parse("foo*.example.com").is_err());
    }

    #[test]
    fn backend_group_new_propagates_invalid_wildcard() {
        let route = RouteConfig {
            host: "api.*.example.com".to_string(),
            backends: vec![],
            health_path: None,
        };
        assert!(BackendGroup::new(&route).is_err());
    }

    #[test]
    fn backend_group_new_accepts_wildcard() {
        let route = RouteConfig {
            host: "*.example.com".to_string(),
            backends: vec![],
            health_path: None,
        };
        let g = BackendGroup::new(&route).unwrap();
        assert!(matches!(g.match_kind, HostMatch::Wildcard { ref suffix } if suffix == ".example.com"));
    }

    #[test]
    fn find_exact_match() {
        let r = registry(&["example.com"]);
        assert_eq!(r.find_group("example.com").unwrap().host, "example.com");
    }

    #[test]
    fn find_exact_match_strips_port() {
        let r = registry(&["example.com"]);
        assert_eq!(r.find_group("example.com:8443").unwrap().host, "example.com");
    }

    #[test]
    fn find_exact_match_is_case_insensitive() {
        let r = registry(&["example.com"]);
        assert_eq!(r.find_group("Example.COM").unwrap().host, "example.com");
    }

    #[test]
    fn find_no_match_returns_none() {
        let r = registry(&["example.com"]);
        assert!(r.find_group("other.com").is_none());
    }

    #[test]
    fn wildcard_matches_single_label_subdomain() {
        let r = registry(&["*.example.com"]);
        assert_eq!(r.find_group("foo.example.com").unwrap().host, "*.example.com");
    }

    #[test]
    fn wildcard_matches_multi_label_subdomain() {
        let r = registry(&["*.example.com"]);
        assert_eq!(r.find_group("a.b.example.com").unwrap().host, "*.example.com");
    }

    #[test]
    fn wildcard_does_not_match_apex() {
        let r = registry(&["*.example.com"]);
        assert!(r.find_group("example.com").is_none());
    }

    #[test]
    fn wildcard_does_not_match_suffix_without_dot_boundary() {
        let r = registry(&["*.example.com"]);
        assert!(r.find_group("notexample.com").is_none());
    }

    #[test]
    fn exact_wins_over_wildcard() {
        let r = registry(&["*.example.com", "foo.example.com"]);
        assert_eq!(r.find_group("foo.example.com").unwrap().host, "foo.example.com");
    }

    #[test]
    fn longest_suffix_wildcard_wins() {
        let r = registry(&["*.example.com", "*.api.example.com"]);
        assert_eq!(
            r.find_group("x.api.example.com").unwrap().host,
            "*.api.example.com"
        );
    }

    #[test]
    fn wildcard_match_is_case_insensitive() {
        let r = registry(&["*.example.com"]);
        assert_eq!(
            r.find_group("Foo.Example.COM").unwrap().host,
            "*.example.com"
        );
    }

    #[test]
    fn wildcard_match_strips_port() {
        let r = registry(&["*.example.com"]);
        assert_eq!(
            r.find_group("foo.example.com:8443").unwrap().host,
            "*.example.com"
        );
    }
}
