//! End-to-end tests: run the real `tinylb` binary against in-process
//! backends and check behaviour over real sockets.
//!
//! The long-lived-connection test idles for `TINYLB_E2E_IDLE_SECS` (default
//! 40s, i.e. past hyper's 30s header-read default and several reload / health
//! check cycles). Set it higher to soak for longer.
#![cfg(unix)]

use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use http_body_util::{combinators::BoxBody, BodyExt, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::header::HeaderName;
use hyper::{HeaderMap, Request, Response};
use hyper_util::rt::TokioIo;
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::Role;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

type Body = BoxBody<Bytes, Infallible>;
type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

// ---------------------------------------------------------------- backends

#[derive(Default)]
struct BState {
    id: String,
    /// Status returned for GET "/" (0 = 200).
    root_status: AtomicU16,
    /// Paths of GET "/" and "/api/health" requests, in order.
    probe_paths: Mutex<Vec<String>>,
    /// Handshake headers of every WebSocket upgrade received.
    ws_headers: Mutex<Vec<HeaderMap>>,
    http_requests: AtomicUsize,
}

struct TestBackend {
    addr: SocketAddr,
    st: Arc<BState>,
}

impl TestBackend {
    async fn start(id: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let st = Arc::new(BState { id: id.to_string(), ..Default::default() });
        let st2 = Arc::clone(&st);
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let st = Arc::clone(&st2);
                tokio::spawn(async move {
                    let svc = hyper::service::service_fn(move |req| backend_handle(req, Arc::clone(&st)));
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .with_upgrades()
                        .await;
                });
            }
        });
        Self { addr, st }
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

fn full(s: impl Into<Bytes>) -> Body {
    Full::new(s.into()).boxed()
}

async fn backend_handle(mut req: Request<Incoming>, st: Arc<BState>) -> Result<Response<Body>, Infallible> {
    let path = req.uri().path().to_string();
    let is_ws = req
        .headers()
        .get("upgrade")
        .map(|v| v.as_bytes().eq_ignore_ascii_case(b"websocket"))
        .unwrap_or(false);

    if is_ws {
        st.ws_headers.lock().unwrap().push(req.headers().clone());
        if path == "/ws-deny" {
            return Ok(Response::builder().status(401).body(full("denied")).unwrap());
        }
        let key = req.headers()["sec-websocket-key"].as_bytes().to_vec();
        let offered: Vec<String> = req
            .headers()
            .get("sec-websocket-protocol")
            .and_then(|v| v.to_str().ok())
            .map(|v| v.split(',').map(|p| p.trim().to_string()).collect())
            .unwrap_or_default();
        let mut resp = Response::builder()
            .status(101)
            .header("connection", "Upgrade")
            .header("upgrade", "websocket")
            .header("sec-websocket-accept", derive_accept_key(&key));
        if offered.iter().any(|p| p == "v1") {
            resp = resp.header("sec-websocket-protocol", "v1");
        }
        let id = st.id.clone();
        tokio::spawn(async move {
            let up = hyper::upgrade::on(&mut req).await.unwrap();
            let mut ws = WebSocketStream::from_raw_socket(TokioIo::new(up), Role::Server, None).await;
            while let Some(Ok(msg)) = ws.next().await {
                if let Message::Text(t) = msg {
                    if ws.send(Message::Text(format!("{}:{}", id, t))).await.is_err() {
                        break;
                    }
                }
            }
        });
        return Ok(resp.body(full("")).unwrap());
    }

    match path.as_str() {
        "/" | "/api/health" => {
            st.probe_paths.lock().unwrap().push(path.clone());
            let code = match (path.as_str(), st.root_status.load(Ordering::Relaxed)) {
                ("/", c) if c != 0 => c,
                _ => 200,
            };
            Ok(Response::builder().status(code).body(full(st.id.clone())).unwrap())
        }
        "/headers" => {
            st.http_requests.fetch_add(1, Ordering::Relaxed);
            let mut out = format!("id={}\n", st.id);
            for (k, v) in req.headers() {
                out.push_str(&format!("{}: {}\n", k, v.to_str().unwrap_or("?")));
            }
            Ok(Response::new(full(out)))
        }
        "/sse" => {
            // Two events separated by `gap` seconds of silence.
            let gap: u64 = req.uri().query().and_then(|q| q.strip_prefix("gap=")).unwrap().parse().unwrap();
            let id = st.id.clone();
            let stream = futures_util::stream::unfold(0u8, move |n| {
                let id = id.clone();
                async move {
                    match n {
                        0 => Some((Ok::<_, Infallible>(Frame::data(Bytes::from(format!("data: {}-1\n\n", id)))), 1)),
                        1 => {
                            tokio::time::sleep(Duration::from_secs(gap)).await;
                            Some((Ok(Frame::data(Bytes::from(format!("data: {}-2\n\n", id)))), 2))
                        }
                        _ => None,
                    }
                }
            });
            Ok(Response::builder()
                .header("content-type", "text/event-stream")
                .body(BodyExt::boxed(StreamBody::new(stream)))
                .unwrap())
        }
        _ => {
            st.http_requests.fetch_add(1, Ordering::Relaxed);
            Ok(Response::new(full(st.id.clone())))
        }
    }
}

// ---------------------------------------------------------------- tinylb

/// The binary under test; `TINYLB_BIN` runs the suite against another build.
fn bin() -> String {
    std::env::var("TINYLB_BIN").unwrap_or_else(|_| env!("CARGO_BIN_EXE_tinylb").to_string())
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

struct Lb {
    child: Child,
    port: u16,
    cfg: PathBuf,
    log: PathBuf,
    _dir: PathBuf,
}

impl Lb {
    /// `body` is everything after `[server] bind = ...`; it may add more
    /// `[server]` keys at the top. A fast `[health]` section is added unless
    /// `body` has one.
    async fn start(body: &str) -> Lb {
        static N: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "tinylb-e2e-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let port = free_port();
        let cfg = dir.join("lb.toml");
        let log = dir.join("out.log");
        let lb_cfg = Self::render(port, body);
        std::fs::write(&cfg, lb_cfg).unwrap();
        let child = Command::new(bin())
            .arg(&cfg)
            .env("RUST_LOG", "tinylb=info")
            .env("NO_COLOR", "1")
            .stdout(std::fs::File::create(&log).unwrap())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let lb = Lb { child, port, cfg, log, _dir: dir };
        let deadline = Instant::now() + Duration::from_secs(10);
        while TcpStream::connect(("127.0.0.1", port)).await.is_err() {
            assert!(Instant::now() < deadline, "tinylb did not start:\n{}", lb.log());
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        lb
    }

    fn render(port: u16, body: &str) -> String {
        let health = if body.contains("[health]") {
            ""
        } else {
            "\n[health]\ninterval_secs = 1\ntimeout_secs = 1\nunhealthy_cooldown_secs = 1\n"
        };
        // Server keys in `body` must come before any table header.
        let (server_extra, rest) = match body.find("\n[") {
            Some(i) if !body.trim_start().starts_with('[') => body.split_at(i),
            _ => ("", body),
        };
        format!("[server]\nbind = \"127.0.0.1:{}\"\n{}\n{}\n{}", port, server_extra, health, rest)
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{}", self.port, path)
    }

    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn count(&self, needle: &str) -> usize {
        self.log().matches(needle).count()
    }

    fn write_config(&self, body: &str) {
        std::fs::write(&self.cfg, Self::render(self.port, body)).unwrap();
    }

    fn write_raw(&self, raw: &str) {
        std::fs::write(&self.cfg, raw).unwrap();
    }

    fn signal(&self, sig: &str) {
        let ok = Command::new("kill")
            .args([sig, &self.child.id().to_string()])
            .status()
            .unwrap()
            .success();
        assert!(ok);
    }

    /// Wait for the number of finished reloads (success + failure) to reach
    /// `target`. Returns whether the last one succeeded.
    async fn wait_reloads(&self, target: usize, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            let ok = self.count("Configuration reloaded successfully");
            let bad = self.count("Failed to reload configuration");
            if ok + bad >= target {
                let log = self.log();
                let last_ok = log.rfind("Configuration reloaded successfully");
                let last_bad = log.rfind("Failed to reload configuration");
                return last_ok > last_bad;
            }
            assert!(Instant::now() < deadline, "reload #{} not observed:\n{}", target, log_tail(&self.log()));
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn reloads_done(&self) -> usize {
        self.count("Configuration reloaded successfully") + self.count("Failed to reload configuration")
    }

    /// Rewrite the config, SIGHUP, and wait for the reload to finish.
    async fn reload(&self, body: &str) -> bool {
        let n = self.reloads_done();
        self.write_config(body);
        self.signal("-HUP");
        self.wait_reloads(n + 1, Duration::from_secs(5)).await
    }

    fn alive(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }
}

impl Drop for Lb {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn log_tail(s: &str) -> String {
    let lines: Vec<&str> = s.lines().collect();
    lines[lines.len().saturating_sub(30)..].join("\n")
}

fn route(host: &str, backends: &[(&TestBackend, &str)]) -> String {
    let mut s = format!("[[routes]]\nhost = \"{}\"\n", host);
    for (b, extra) in backends {
        s.push_str(&format!("[[routes.backends]]\nurl = \"{}\"\n{}\n", b.url(), extra));
    }
    s
}

async fn ws_connect(lb: &Lb, path: &str, extra: &[(&str, &str)]) -> Result<(Ws, Response<Option<Vec<u8>>>), tokio_tungstenite::tungstenite::Error> {
    let mut req = format!("ws://127.0.0.1:{}{}", lb.port, path).into_client_request().unwrap();
    for (k, v) in extra {
        req.headers_mut().insert(HeaderName::from_bytes(k.as_bytes()).unwrap(), v.parse().unwrap());
    }
    tokio_tungstenite::connect_async(req)
        .await
        .map(|(ws, resp)| (ws, resp.map(|_| None)))
}

async fn ws_echo(ws: &mut Ws, msg: &str) -> String {
    ws.send(Message::Text(msg.into())).await.unwrap();
    let reply = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("no WS reply within 5s")
        .expect("WS closed")
        .expect("WS error");
    reply.into_text().unwrap()
}

/// Which backend ("A", "B", ...) a WebSocket is connected to.
async fn ws_owner(ws: &mut Ws) -> String {
    ws_echo(ws, "who").await.split(':').next().unwrap().to_string()
}

fn client() -> reqwest::Client {
    reqwest::Client::builder().timeout(Duration::from_secs(10)).build().unwrap()
}

// ------------------------------------------------------------------ tests

/// Item 1: existing WS and SSE connections survive their backend being set
/// to drain, then removed from the config, plus a long idle period with
/// reloads and health checks running. New connections avoid the drained
/// backend.
#[tokio::test(flavor = "multi_thread")]
async fn long_lived_ws_and_sse_survive_drain_removal_and_idle() {
    let idle: u64 = std::env::var("TINYLB_E2E_IDLE_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(40);
    let a = TestBackend::start("A").await;
    let b = TestBackend::start("B").await;

    // Start with B drained so both long-lived connections land on A.
    let lb = Lb::start(&route("127.0.0.1", &[(&a, ""), (&b, "drain = true")])).await;

    let (mut ws1, _) = ws_connect(&lb, "/ws", &[]).await.unwrap();
    assert_eq!(ws_owner(&mut ws1).await, "A");
    // No client-side timeout: reqwest's would cover the whole body.
    let mut sse = reqwest::Client::new().get(lb.url(&format!("/sse?gap={}", idle))).send().await.unwrap();
    assert_eq!(sse.status(), 200);
    let first = String::from_utf8(sse.chunk().await.unwrap().unwrap().to_vec()).unwrap();
    assert_eq!(first, "data: A-1\n\n");

    // Drain A, undrain B.
    assert!(lb.reload(&route("127.0.0.1", &[(&a, "drain = true"), (&b, "")])).await);
    assert_eq!(ws_echo(&mut ws1, "after-drain").await, "A:after-drain", "existing WS must stay on drained A");
    let (mut ws2, _) = ws_connect(&lb, "/ws", &[]).await.unwrap();
    assert_eq!(ws_owner(&mut ws2).await, "B", "new WS must avoid drained backend");
    for _ in 0..5 {
        let body = client().get(lb.url("/x")).send().await.unwrap().text().await.unwrap();
        assert_eq!(body, "B", "new HTTP must avoid drained backend");
    }

    // Remove A from the config entirely.
    assert!(lb.reload(&route("127.0.0.1", &[(&b, "")])).await);
    assert_eq!(ws_echo(&mut ws1, "after-remove").await, "A:after-remove");

    // Idle: no traffic on ws1/sse while reloads, health checks and the
    // 10s mtime poll keep running.
    let t0 = Instant::now();
    let mut flip = false;
    while t0.elapsed() < Duration::from_secs(idle) {
        tokio::time::sleep(Duration::from_secs(5)).await;
        flip = !flip;
        let extra = if flip { "max_connections = 4000" } else { "" };
        assert!(lb.reload(&route("127.0.0.1", &[(&b, extra)])).await);
    }

    assert_eq!(ws_echo(&mut ws1, "after-idle").await, "A:after-idle", "WS died during idle");
    let second = tokio::time::timeout(Duration::from_secs(10), sse.chunk())
        .await
        .expect("SSE stalled")
        .expect("SSE errored")
        .expect("SSE ended early");
    assert_eq!(String::from_utf8(second.to_vec()).unwrap(), "data: A-2\n\n");
    assert_eq!(ws_echo(&mut ws2, "still").await, "B:still");
}

/// Item 2: hot reloads (backend add/remove/drain, plus malformed and empty
/// configs) while HTTP and WebSocket traffic is flowing. Nothing may fail.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reload_under_load_drops_nothing() {
    let a = TestBackend::start("A").await;
    let b = TestBackend::start("B").await;
    let c = TestBackend::start("C").await;
    let host = "127.0.0.1";
    let mut lb = Lb::start(&route(host, &[(&a, ""), (&b, "")])).await;

    let stop = Arc::new(AtomicBool::new(false));
    let http_ok = Arc::new(AtomicUsize::new(0));
    let ws_ok = Arc::new(AtomicUsize::new(0));
    let failures = Arc::new(Mutex::new(Vec::<String>::new()));
    let mut tasks = vec![];

    for _ in 0..32 {
        let (stop, ok, failures, url) = (stop.clone(), http_ok.clone(), failures.clone(), lb.url("/load"));
        tasks.push(tokio::spawn(async move {
            let c = client();
            while !stop.load(Ordering::Relaxed) {
                match c.get(&url).send().await {
                    Ok(r) if r.status() == 200 => {
                        let _ = r.text().await;
                        ok.fetch_add(1, Ordering::Relaxed);
                    }
                    Ok(r) => failures.lock().unwrap().push(format!("HTTP {}", r.status())),
                    Err(e) => failures.lock().unwrap().push(format!("HTTP error {}", e)),
                }
            }
        }));
    }
    for i in 0..16 {
        let (mut ws, _) = ws_connect(&lb, "/ws", &[]).await.unwrap();
        let (stop, ok, failures) = (stop.clone(), ws_ok.clone(), failures.clone());
        tasks.push(tokio::spawn(async move {
            let mut n = 0;
            while !stop.load(Ordering::Relaxed) {
                n += 1;
                let msg = format!("{}-{}", i, n);
                if ws.send(Message::Text(msg.clone())).await.is_err() {
                    failures.lock().unwrap().push(format!("WS {} send failed", i));
                    return;
                }
                match tokio::time::timeout(Duration::from_secs(5), ws.next()).await {
                    Ok(Some(Ok(Message::Text(t)))) if t.ends_with(&msg) => {
                        ok.fetch_add(1, Ordering::Relaxed);
                    }
                    other => {
                        failures.lock().unwrap().push(format!("WS {} bad reply {:?}", i, other));
                        return;
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }));
    }

    let good = [
        route(host, &[(&a, "drain = true"), (&b, ""), (&c, "")]),
        route(host, &[(&b, ""), (&c, "")]),
        route(host, &[(&a, ""), (&c, "drain = true"), (&b, "max_connections = 100")]),
        route(host, &[(&a, ""), (&b, "")]),
        route(host, &[(&c, "")]),
    ];
    let mut expected_failures = 0;
    for round in 0..6 {
        for cfg in &good {
            assert!(lb.reload(cfg).await, "good config rejected:\n{}", log_tail(&lb.log()));
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        // Bad configs: each must be rejected, keeping the previous one.
        let n = lb.reloads_done();
        match round % 3 {
            0 => lb.write_raw("[server]\nbind = \"127.0.0.1:1\"\n[[routes]\nhost = "),
            1 => lb.write_raw(""),
            // Valid TOML with an explicitly empty routing table.
            _ => lb.write_raw(&format!("routes = []\n{}", Lb::render(lb.port, ""))),
        }
        lb.signal("-HUP");
        assert!(!lb.wait_reloads(n + 1, Duration::from_secs(5)).await, "bad config was accepted");
        expected_failures += 1;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    stop.store(true, Ordering::Relaxed);
    for t in tasks {
        t.await.unwrap();
    }
    {
        let failures = failures.lock().unwrap();
        assert!(failures.is_empty(), "{} failures, first: {:?}", failures.len(), &failures[..failures.len().min(5)]);
    }
    assert!(lb.alive(), "tinylb died");
    assert_eq!(lb.count("Failed to reload configuration"), expected_failures);
    let (h, w) = (http_ok.load(Ordering::Relaxed), ws_ok.load(Ordering::Relaxed));
    eprintln!("reload_under_load: {} HTTP ok, {} WS round-trips ok, 36 reloads", h, w);
    assert!(h > 1000 && w > 500, "too little traffic to be meaningful: {} {}", h, w);
    // Last good config (C only) is still in effect after the bad ones.
    assert_eq!(client().get(lb.url("/x")).send().await.unwrap().text().await.unwrap(), "C");
}

/// Items 2 + 7: the 10s mtime poll (no SIGHUP) picks up edits, and a broken
/// file is rejected while the old config keeps serving.
#[tokio::test(flavor = "multi_thread")]
async fn mtime_poll_reload_and_malformed_file() {
    let a = TestBackend::start("A").await;
    let b = TestBackend::start("B").await;
    let lb = Lb::start(&route("127.0.0.1", &[(&a, "")])).await;
    let get = || async { client().get(lb.url("/x")).send().await.unwrap().text().await.unwrap() };
    assert_eq!(get().await, "A");

    lb.write_raw("this is not = = toml [");
    assert!(!lb.wait_reloads(1, Duration::from_secs(13)).await);
    assert_eq!(get().await, "A", "old config must keep serving");

    lb.write_config(&route("127.0.0.1", &[(&b, "")]));
    assert!(lb.wait_reloads(2, Duration::from_secs(13)).await);
    assert_eq!(get().await, "B");
    assert!(lb.log().contains("config file changed"));
}

/// Item 3: `health_path` on the route and per backend, hot-reloaded.
#[tokio::test(flavor = "multi_thread")]
async fn health_path_route_and_backend_override() {
    let a = TestBackend::start("A").await;
    a.st.root_status.store(500, Ordering::Relaxed); // "/" is broken, /api/health is fine

    let with_route_path = format!("[[routes]]\nhost = \"127.0.0.1\"\nhealth_path = \"/api/health\"\n[[routes.backends]]\nurl = \"{}\"\n", a.url());
    let lb = Lb::start(&with_route_path).await;
    tokio::time::sleep(Duration::from_millis(3500)).await;
    assert_eq!(client().get(lb.url("/x")).send().await.unwrap().status(), 200);
    {
        let probes = a.st.probe_paths.lock().unwrap();
        assert!(probes.len() >= 2, "{:?}", probes);
        assert!(probes.iter().all(|p| p == "/api/health"), "{:?}", probes);
    }

    // Without health_path, "/" (500) is probed and the backend goes down.
    assert!(lb.reload(&route("127.0.0.1", &[(&a, "")])).await);
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(client().get(lb.url("/x")).send().await.unwrap().status(), 503);

    // Backend-level health_path overrides the route's.
    let override_cfg = format!(
        "[[routes]]\nhost = \"127.0.0.1\"\nhealth_path = \"/\"\n[[routes.backends]]\nurl = \"{}\"\nhealth_path = \"/api/health\"\n",
        a.url()
    );
    assert!(lb.reload(&override_cfg).await);
    tokio::time::sleep(Duration::from_millis(3500)).await;
    assert_eq!(client().get(lb.url("/x")).send().await.unwrap().status(), 200);

    // A health_path not starting with '/' is rejected.
    let bad = with_route_path.replace("\"/api/health\"", "\"api/health\"");
    assert!(!lb.reload(&bad).await);
}

fn parse_headers(body: &str) -> Vec<(String, String)> {
    body.lines()
        .skip(1)
        .filter_map(|l| l.split_once(": "))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn header<'a>(h: &'a [(String, String)], name: &str) -> Vec<&'a str> {
    h.iter().filter(|(k, _)| k == name).map(|(_, v)| v.as_str()).collect()
}

/// Item 4: client headers (CF-Connecting-IP etc.) pass through unmodified on
/// HTTP and WebSocket; X-Forwarded-For gets the peer IP appended.
#[tokio::test(flavor = "multi_thread")]
async fn forwarding_headers_http_and_websocket() {
    let a = TestBackend::start("A").await;
    let lb = Lb::start(&route("app.example.com", &[(&a, "")])).await;

    let body = client()
        .get(lb.url("/headers"))
        .header("host", "app.example.com")
        .header("cf-connecting-ip", "203.0.113.7")
        .header("x-forwarded-for", "203.0.113.7")
        .header("x-forwarded-proto", "https")
        .header("cookie", "session=abc")
        .header("authorization", "Bearer tok")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let h = parse_headers(&body);
    assert_eq!(header(&h, "cf-connecting-ip"), ["203.0.113.7"]);
    assert_eq!(header(&h, "x-forwarded-for"), ["203.0.113.7, 127.0.0.1"]);
    assert_eq!(header(&h, "x-forwarded-proto"), ["https"]);
    assert_eq!(header(&h, "x-forwarded-host"), ["app.example.com"]);
    assert_eq!(header(&h, "cookie"), ["session=abc"]);
    assert_eq!(header(&h, "authorization"), ["Bearer tok"]);
    assert_eq!(header(&h, "host"), [a.addr.to_string().as_str()]);

    // Direct client, no proxy headers: XFF = peer, proto = http.
    let body = client().get(lb.url("/headers")).header("host", "app.example.com").send().await.unwrap().text().await.unwrap();
    let h = parse_headers(&body);
    assert_eq!(header(&h, "x-forwarded-for"), ["127.0.0.1"]);
    assert_eq!(header(&h, "x-forwarded-proto"), ["http"]);

    // WebSocket: same headers reach the backend handshake; subprotocol is
    // negotiated by the backend.
    let (mut ws, resp) = ws_connect(
        &lb,
        "/ws?room=7",
        &[
            ("host", "app.example.com"),
            ("cf-connecting-ip", "203.0.113.7"),
            ("x-forwarded-for", "203.0.113.7"),
            ("cookie", "session=abc"),
            ("authorization", "Bearer tok"),
            ("sec-websocket-protocol", "v2,v1"),
        ],
    )
    .await
    .unwrap();
    assert_eq!(resp.headers()["sec-websocket-protocol"], "v1");
    assert_eq!(ws_echo(&mut ws, "hi").await, "A:hi");
    let wh = a.st.ws_headers.lock().unwrap().last().unwrap().clone();
    assert_eq!(wh["cf-connecting-ip"], "203.0.113.7");
    assert_eq!(wh["x-forwarded-for"], "203.0.113.7, 127.0.0.1");
    assert_eq!(wh["x-forwarded-host"], "app.example.com");
    assert_eq!(wh["cookie"], "session=abc");
    assert_eq!(wh["authorization"], "Bearer tok");
    assert_eq!(wh["sec-websocket-protocol"], "v2,v1");

    // Backend refusing the upgrade: client sees the backend's status.
    match ws_connect(&lb, "/ws-deny", &[("host", "app.example.com")]).await {
        Err(tokio_tungstenite::tungstenite::Error::Http(r)) => assert_eq!(r.status(), 401),
        other => panic!("expected 401, got {:?}", other.map(|_| ())),
    }
}

async fn timed_status(url: &str) -> (u16, Duration) {
    let t = Instant::now();
    let s = client().get(url).send().await.unwrap().status().as_u16();
    (s, t.elapsed())
}

async fn timed_ws_status(lb: &Lb) -> (u16, Duration) {
    let t = Instant::now();
    match ws_connect(lb, "/ws", &[]).await {
        Err(tokio_tungstenite::tungstenite::Error::Http(r)) => (r.status().as_u16(), t.elapsed()),
        other => panic!("expected HTTP error, got {:?}", other.map(|_| ())),
    }
}

/// Item 6: all backends down returns 502/503 quickly, never hangs.
#[tokio::test(flavor = "multi_thread")]
async fn all_backends_down_fails_fast() {
    // Refused (nothing listening), health checks too slow to notice yet.
    let dead = format!("http://127.0.0.1:{}", free_port());
    let cfg = format!(
        "connect_timeout_secs = 1\n[health]\ninterval_secs = 3600\ntimeout_secs = 1\nunhealthy_cooldown_secs = 1\n\
         [[routes]]\nhost = \"127.0.0.1\"\n[[routes.backends]]\nurl = \"{dead}\"\n\
         [[routes]]\nhost = \"blackhole\"\n[[routes.backends]]\nurl = \"http://10.255.255.1:81\"\n"
    );
    let lb = Lb::start(&cfg).await;
    let (s, t) = timed_status(&lb.url("/x")).await;
    assert_eq!(s, 502);
    assert!(t < Duration::from_millis(500), "refused took {:?}", t);
    let (s, t) = timed_ws_status(&lb).await;
    assert_eq!(s, 502);
    assert!(t < Duration::from_millis(500), "WS refused took {:?}", t);

    // Blackholed (SYNs unanswered): bounded by connect_timeout_secs.
    let t0 = Instant::now();
    let r = client().get(lb.url("/x")).header("host", "blackhole").send().await.unwrap();
    assert_eq!(r.status(), 502);
    assert!(t0.elapsed() < Duration::from_millis(2500), "blackhole took {:?}", t0.elapsed());

    // Once health checks mark everything down: immediate 503.
    let cfg = format!("[[routes]]\nhost = \"127.0.0.1\"\n[[routes.backends]]\nurl = \"{dead}\"\n[[routes.backends]]\nurl = \"http://127.0.0.1:{}\"\n", free_port());
    let lb = Lb::start(&cfg).await;
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let (s, t) = timed_status(&lb.url("/x")).await;
    assert_eq!(s, 503);
    assert!(t < Duration::from_millis(200), "503 took {:?}", t);
    let (s, _) = timed_ws_status(&lb).await;
    assert_eq!(s, 503);

    // Unknown host: 404.
    let r = client().get(lb.url("/x")).header("host", "nope.example").send().await.unwrap();
    assert_eq!(r.status(), 404);
}

/// Item 5: stats endpoints can be disabled or moved to their own port.
#[tokio::test(flavor = "multi_thread")]
async fn stats_endpoints_disable_and_separate_bind() {
    let a = TestBackend::start("A").await;
    let r = route("127.0.0.1", &[(&a, "")]);

    let lb = Lb::start(&r).await;
    let resp = client().get(lb.url("/_lb/stats")).send().await.unwrap();
    assert_eq!(resp.headers()["content-type"], "application/json", "default: stats on main listener");
    drop(lb);

    let lb = Lb::start(&format!("[stats]\nenabled = false\n{}", r)).await;
    assert_eq!(client().get(lb.url("/_lb/stats")).send().await.unwrap().text().await.unwrap(), "A");
    assert_eq!(client().get(lb.url("/_lb/")).send().await.unwrap().text().await.unwrap(), "A");
    drop(lb);

    let sp = free_port();
    let lb = Lb::start(&format!("[stats]\nbind = \"127.0.0.1:{}\"\n{}", sp, r)).await;
    assert_eq!(client().get(lb.url("/_lb/stats")).send().await.unwrap().text().await.unwrap(), "A");
    let s = client().get(format!("http://127.0.0.1:{}/_lb/stats", sp)).send().await.unwrap();
    assert_eq!(s.headers()["content-type"], "application/json");
    let s = client().get(format!("http://127.0.0.1:{}/_lb/", sp)).send().await.unwrap();
    assert!(s.text().await.unwrap().contains("tinylb stats"));
    let s = client().get(format!("http://127.0.0.1:{}/other", sp)).send().await.unwrap();
    assert_eq!(s.status(), 404);
}

/// Item 7: SIGTERM (`docker stop`) exits promptly; startup rejects a config
/// with no routes.
#[tokio::test(flavor = "multi_thread")]
async fn sigterm_exits_and_empty_config_rejected() {
    let a = TestBackend::start("A").await;
    let mut lb = Lb::start(&route("127.0.0.1", &[(&a, "")])).await;
    lb.signal("-TERM");
    let t = Instant::now();
    while lb.alive() {
        assert!(t.elapsed() < Duration::from_secs(2), "did not exit on SIGTERM");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(lb.child.wait().unwrap().success());

    let dir = std::env::temp_dir().join(format!("tinylb-e2e-empty-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let cfg = dir.join("lb.toml");
    std::fs::write(&cfg, Lb::render(free_port(), "")).unwrap();
    let out = Command::new(bin()).arg(&cfg).env("NO_COLOR", "1").output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("no [[routes]]"));
}
