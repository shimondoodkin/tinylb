mod backends;
mod config;
mod http_proxy;
mod logfile;
mod stats;
mod throttle;
mod tls;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::combinators::BoxBody;
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tracing::{debug, error, info, warn};

use backends::BackendRegistry;
use config::LbConfig;
use http_proxy::{status_response, ConnInfo, HttpClient};
use stats::Stats;
use throttle::ErrorThrottle;
use tls::ReloadableCertResolver;

/// Process-wide throttles for errors that aren't tied to one backend.
static ACCEPT_ERRORS: ErrorThrottle = ErrorThrottle::new();
static CONN_ERRORS: ErrorThrottle = ErrorThrottle::new();

fn env_filter() -> tracing_subscriber::EnvFilter {
    tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "tinylb=info".into())
}

/// Initialize logging: to a self-rotating file if `[log] file` is set,
/// otherwise to stdout.
fn init_logging(log: &config::LogConfig) {
    throttle::set_window_secs(log.error_summary_secs);
    if let Some(path) = &log.file {
        match logfile::RotatingFile::new(
            path,
            log.max_size_mb.saturating_mul(1024 * 1024),
            log.max_files,
        ) {
            Ok(writer) => {
                tracing_subscriber::fmt()
                    .with_env_filter(env_filter())
                    .with_ansi(false)
                    .with_writer(writer)
                    .init();
                return;
            }
            Err(e) => {
                eprintln!("tinylb: cannot open log file {}: {} (logging to stdout)", path, e);
            }
        }
    }
    tracing_subscriber::fmt().with_env_filter(env_filter()).init();
}

fn main() {
    // Install the default rustls crypto provider (ring)
    let _ = rustls::crypto::ring::default_provider().install_default();

    let config_path: PathBuf = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("lb.toml"));

    let initial_config = match LbConfig::load(&config_path) {
        Ok(c) => c,
        Err(e) => {
            tracing_subscriber::fmt().with_env_filter(env_filter()).init();
            error!(path = %config_path.display(), error = %e, "Failed to load config");
            std::process::exit(1);
        }
    };

    init_logging(&initial_config.log);

    info!(
        bind = %initial_config.server.bind,
        routes = initial_config.routes.len(),
        tls = initial_config.server.tls_cert.is_some(),
        "Starting tinylb"
    );

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("Failed to build tokio runtime");

    rt.block_on(run(initial_config, config_path));
}

/// Shared, immutable-after-startup state for request handling.
struct Ctx {
    registry: Arc<BackendRegistry>,
    http_client: HttpClient,
    stats: Arc<Stats>,
    /// Serve `/_lb/` and `/_lb/stats` on the main traffic listener.
    stats_on_main: bool,
    connect_timeout: Duration,
}

async fn run(initial_config: LbConfig, config_path: PathBuf) {
    // Register for SIGHUP before anything else: until a handler exists, a
    // SIGHUP's default action terminates the process.
    let sighup = SighupListener::new();

    let registry = Arc::new(
        BackendRegistry::new(&initial_config.routes)
            .expect("Invalid route configuration at startup"),
    );

    // Spawn health check loop
    let health_registry = Arc::clone(&registry);
    let health_config = initial_config.health.clone();
    tokio::spawn(async move {
        backends::health_check_loop(health_registry, health_config).await;
    });

    // Spawn stats sampling loop
    let stats = Arc::new(Stats::new());
    let stats_registry = Arc::clone(&registry);
    let stats_clone = Arc::clone(&stats);
    tokio::spawn(async move {
        stats::sample_loop(stats_registry, stats_clone).await;
    });

    // Shared HTTP client for proxying (connection pooling). The connect
    // timeout makes requests to a dead/blackholed backend fail fast with 502.
    let connect_timeout = Duration::from_secs(initial_config.server.connect_timeout_secs);
    let mut connector = HttpConnector::new();
    connector.set_connect_timeout(Some(connect_timeout));
    connector.set_nodelay(true);
    let http_client: HttpClient = Client::builder(TokioExecutor::new()).build(connector);

    // Build TLS acceptor if configured
    let (tls_acceptor, tls_resolver) = match (
        &initial_config.server.tls_cert,
        &initial_config.server.tls_key,
    ) {
        (Some(cert_path), Some(key_path)) => {
            let cert = PathBuf::from(cert_path);
            let key = PathBuf::from(key_path);

            let certified_key = tls::load_certified_key(&cert, &key)
                .expect("Failed to load initial TLS certificates");

            let resolver = Arc::new(ReloadableCertResolver::new(certified_key));
            let server_config = tls::build_server_config(resolver.clone());
            let acceptor = TlsAcceptor::from(server_config);

            info!(cert = %cert_path, key = %key_path, "TLS enabled");
            (Some(acceptor), Some(resolver))
        }
        (None, None) => {
            info!("TLS disabled (no tls_cert/tls_key in config)");
            (None, None)
        }
        _ => {
            error!("Both tls_cert and tls_key must be set together");
            std::process::exit(1);
        }
    };

    // Stats endpoints: on the main listener (default), on their own
    // listener, or nowhere.
    let stats_cfg = &initial_config.stats;
    let stats_on_main = stats_cfg.enabled && stats_cfg.bind.is_none();
    if stats_cfg.enabled {
        if let Some(bind) = &stats_cfg.bind {
            let addr: SocketAddr = bind.parse().expect("Invalid stats.bind address");
            let listener = TcpListener::bind(addr)
                .await
                .expect("Failed to bind stats listener");
            info!(addr = %addr, "Stats endpoints (/_lb/, /_lb/stats) on separate listener");
            tokio::spawn(stats_accept_loop(listener, Arc::clone(&stats)));
        } else {
            info!("Stats endpoints (/_lb/, /_lb/stats) served on the main listener");
        }
    } else {
        info!("Stats endpoints disabled");
    }

    let ctx = Arc::new(Ctx {
        registry: Arc::clone(&registry),
        http_client,
        stats,
        stats_on_main,
        connect_timeout,
    });

    // Spawn config reload handler (polls every 10s + SIGHUP)
    let reload_registry = Arc::clone(&registry);
    let reload_path = config_path.clone();
    let reload_resolver = tls_resolver.clone();
    tokio::spawn(async move {
        config_reload_loop(&reload_path, &reload_registry, reload_resolver.as_deref(), sighup).await;
    });

    // Bind TCP listener
    let addr: SocketAddr = initial_config
        .server
        .bind
        .parse()
        .expect("Invalid bind address");

    let listener = TcpListener::bind(addr)
        .await
        .expect("Failed to bind TCP listener");

    info!(addr = %addr, "Listening for connections");

    tokio::select! {
        _ = accept_loop(listener, tls_acceptor, ctx) => {}
        sig = shutdown_signal() => {
            info!(signal = sig, "Shutting down");
            std::process::exit(0);
        }
    }
}

/// Resolves on SIGTERM or SIGINT. Without this, tinylb running as PID 1 in a
/// container ignores SIGTERM and `docker stop` has to wait for SIGKILL.
async fn shutdown_signal() -> &'static str {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate()).expect("install SIGTERM handler");
        tokio::select! {
            _ = term.recv() => "SIGTERM",
            _ = tokio::signal::ctrl_c() => "SIGINT",
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
        "Ctrl-C"
    }
}

/// Called when `accept()` fails. Logs (throttled) and pauses briefly: errors
/// like EMFILE ("too many open files") return instantly, so retrying without
/// a pause spins the CPU and floods the log.
async fn accept_error_backoff(e: std::io::Error) {
    throttled!(ACCEPT_ERRORS, error, error = %e, "Failed to accept TCP connection");
    tokio::time::sleep(Duration::from_millis(100)).await;
}

/// Main accept loop, with optional TLS termination.
async fn accept_loop(listener: TcpListener, acceptor: Option<TlsAcceptor>, ctx: Arc<Ctx>) {
    loop {
        let (tcp_stream, peer) = match listener.accept().await {
            Ok(v) => v,
            Err(e) => {
                accept_error_backoff(e).await;
                continue;
            }
        };
        let _ = tcp_stream.set_nodelay(true);
        http_proxy::set_keepalive(&tcp_stream);
        let ctx = Arc::clone(&ctx);
        let acceptor = acceptor.clone();

        tokio::spawn(async move {
            match acceptor {
                Some(acceptor) => match acceptor.accept(tcp_stream).await {
                    Ok(tls_stream) => serve_connection(tls_stream, ConnInfo { peer, tls: true }, ctx).await,
                    Err(e) => debug!(peer = %peer, error = %e, "TLS handshake failed"),
                },
                None => serve_connection(tcp_stream, ConnInfo { peer, tls: false }, ctx).await,
            }
        });
    }
}

async fn serve_connection<S>(stream: S, conn: ConnInfo, ctx: Arc<Ctx>)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let service = service_fn(move |req: Request<Incoming>| {
        let ctx = Arc::clone(&ctx);
        async move { handle_request(req, &ctx, conn).await }
    });

    if let Err(e) = http1::Builder::new()
        .serve_connection(TokioIo::new(stream), service)
        .with_upgrades()
        .await
    {
        let msg = e.to_string();
        if !msg.contains("early eof")
            && !msg.contains("connection reset")
            && !msg.contains("broken pipe")
        {
            throttled!(CONN_ERRORS, error, error = %e, "HTTP connection error");
        }
    }
}

/// Accept loop for the separate stats listener: serves only `/_lb/*`.
async fn stats_accept_loop(listener: TcpListener, stats: Arc<Stats>) {
    loop {
        let (stream, _) = match listener.accept().await {
            Ok(v) => v,
            Err(e) => {
                accept_error_backoff(e).await;
                continue;
            }
        };
        let stats = Arc::clone(&stats);
        tokio::spawn(async move {
            let service = service_fn(move |req: Request<Incoming>| {
                let stats = Arc::clone(&stats);
                async move {
                    Ok::<_, hyper::Error>(
                        stats_response(req.uri().path(), &stats)
                            .unwrap_or_else(|| status_response(StatusCode::NOT_FOUND)),
                    )
                }
            });
            let _ = http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .await;
        });
    }
}

/// The `/_lb/stats` JSON or `/_lb/` dashboard, if `path` is one of them.
fn stats_response(path: &str, stats: &Stats) -> Option<Response<BoxBody<Bytes, hyper::Error>>> {
    let (content_type, body): (&str, Bytes) = match path {
        "/_lb/stats" => ("application/json", Bytes::from(stats.to_json())),
        "/_lb/" | "/_lb" => ("text/html; charset=utf-8", Bytes::from(stats::dashboard_html())),
        _ => return None,
    };
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", content_type);
    if path == "/_lb/stats" {
        builder = builder.header("Access-Control-Allow-Origin", "*");
    }
    Some(
        builder
            .body(http_body_util::Full::new(body).map_err(|never| match never {}).boxed())
            .unwrap(),
    )
}

/// Handle an incoming HTTP request. Routes by Host header to the appropriate backend group.
async fn handle_request(
    req: Request<Incoming>,
    ctx: &Ctx,
    conn: ConnInfo,
) -> Result<Response<BoxBody<Bytes, hyper::Error>>, hyper::Error> {
    if ctx.stats_on_main {
        if let Some(resp) = stats_response(req.uri().path(), &ctx.stats) {
            return Ok(resp);
        }
    }

    // Extract host from Host header
    let host = req
        .headers()
        .get("host")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    let group = match ctx.registry.find_group(&host) {
        Some(g) => g,
        None => {
            debug!(host = %host, "No route for host");
            return Ok(status_response(StatusCode::NOT_FOUND));
        }
    };

    // No healthy, non-draining backend with spare capacity: answer
    // immediately rather than queueing.
    let backend = match group.select_backend() {
        Some(b) => b,
        None => {
            throttled!(group.no_backend, warn, client = %conn.peer, host = %host, "No healthy backend available");
            return Ok(status_response(StatusCode::SERVICE_UNAVAILABLE));
        }
    };

    if let Some(suppressed) = group.no_backend.on_success() {
        info!(host = %host, suppressed, "Healthy backend available again");
    }

    // WebSocket upgrade or plain HTTP — every route handles both
    if is_websocket_upgrade(&req) {
        debug!(
            client = %conn.peer,
            backend = %backend.url,
            active = backend.active_connections.load(std::sync::atomic::Ordering::Relaxed),
            "Routing WebSocket connection"
        );
        http_proxy::proxy_upgrade(req, backend, conn, ctx.connect_timeout).await
    } else {
        http_proxy::proxy_http(req, backend, ctx.http_client.clone(), conn).await
    }
}

fn is_websocket_upgrade(req: &Request<Incoming>) -> bool {
    let has_upgrade = req
        .headers()
        .get("upgrade")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.eq_ignore_ascii_case("websocket"))
        .unwrap_or(false);

    let has_connection_upgrade = req
        .headers()
        .get_all("connection")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| {
            v.split(',')
                .any(|part| part.trim().eq_ignore_ascii_case("upgrade"))
        });

    has_upgrade && has_connection_upgrade
}

/// SIGHUP listener, registered once at startup so no SIGHUP is missed (or,
/// before registration, kills the process) between reloads.
struct SighupListener {
    #[cfg(unix)]
    inner: Option<tokio::signal::unix::Signal>,
}

impl SighupListener {
    fn new() -> Self {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            let inner = match signal(SignalKind::hangup()) {
                Ok(s) => Some(s),
                Err(e) => {
                    warn!(error = %e, "Cannot install SIGHUP handler; reload via file change only");
                    None
                }
            };
            Self { inner }
        }
        #[cfg(not(unix))]
        {
            Self {}
        }
    }

    /// Resolves on the next SIGHUP; never resolves where there is none.
    async fn recv(&mut self) {
        #[cfg(unix)]
        if let Some(s) = self.inner.as_mut() {
            if s.recv().await.is_some() {
                return;
            }
        }
        std::future::pending::<()>().await;
    }
}

/// What the mtime poll compares. Size is included so an edit within the
/// filesystem's mtime granularity is still noticed. When the file is replaced
/// by rename (vim, sed -i, most editors), mtime changes too.
fn config_fingerprint(path: &Path) -> Option<(std::time::SystemTime, u64)> {
    let m = std::fs::metadata(path).ok()?;
    Some((m.modified().ok()?, m.len()))
}

/// Reload config when triggered by SIGHUP or when the config file changes (polled every 10s).
///
/// A config that fails to parse or validate is logged and ignored; the
/// previous config keeps running. Existing connections are never touched by
/// a reload: backends that are removed or set to drain keep serving the
/// connections they already have.
async fn config_reload_loop(
    config_path: &Path,
    registry: &BackendRegistry,
    tls_resolver: Option<&ReloadableCertResolver>,
    mut sighup: SighupListener,
) {
    let mut last_seen = config_fingerprint(config_path);

    let mut poll_interval = tokio::time::interval(Duration::from_secs(10));
    poll_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        let reason = tokio::select! {
            _ = poll_interval.tick() => {
                let current = config_fingerprint(config_path);
                if current == last_seen {
                    continue;
                }
                last_seen = current;
                "config file changed"
            }
            _ = sighup.recv() => {
                // Update so we don't double-reload on next poll tick
                last_seen = config_fingerprint(config_path);
                "SIGHUP"
            }
        };

        info!("Reloading configuration ({})", reason);

        if let Some(new_config) = config::reload_config(config_path) {
            throttle::set_window_secs(new_config.log.error_summary_secs);
            if let Err(e) = registry.apply_config(&new_config.routes) {
                error!(error = %e, "Failed to apply new route configuration; keeping previous");
            }

            // Reload TLS certs if configured
            if let Some(resolver) = tls_resolver {
                if let (Some(cert_path), Some(key_path)) = (
                    &new_config.server.tls_cert,
                    &new_config.server.tls_key,
                ) {
                    let _ = tls::try_reload_certs(
                        resolver,
                        Path::new(cert_path),
                        Path::new(key_path),
                    );
                }
            }
        }
    }
}
