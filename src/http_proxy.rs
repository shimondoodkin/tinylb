use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{combinators::BoxBody, BodyExt};
use hyper::body::{Body, Frame, Incoming};
use hyper::http::request::Parts;
use hyper::http::uri::Authority;
use hyper::{HeaderMap, Request, Response, StatusCode, Uri};
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;
use tracing::{debug, info};

use crate::backends::{Backend, ConnectionGuard};

/// How long a backend may take to answer a WebSocket upgrade request (after
/// the TCP connect). Only the handshake: an established tunnel has no timeout.
const UPGRADE_RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);

/// Enable TCP keepalive so a peer that vanished without FIN/RST (a phone
/// dropping off the network) is detected in ~2 minutes and its tunnel freed,
/// instead of being held forever. Live connections are never affected.
pub fn set_keepalive(stream: &TcpStream) {
    let ka = socket2::TcpKeepalive::new()
        .with_time(Duration::from_secs(60))
        .with_interval(Duration::from_secs(10))
        .with_retries(6);
    let _ = socket2::SockRef::from(stream).set_tcp_keepalive(&ka);
}

pub type HttpClient = Client<hyper_util::client::legacy::connect::HttpConnector, Incoming>;

/// Facts about the client connection a request arrived on.
#[derive(Debug, Clone, Copy)]
pub struct ConnInfo {
    /// TCP peer of the connection to tinylb (e.g. cloudflared, or the browser).
    pub peer: SocketAddr,
    /// Whether tinylb terminated TLS for this connection.
    pub tls: bool,
}

/// Hop-by-hop headers that must not be forwarded (lowercase).
const HOP_BY_HOP: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "trailers",
    "transfer-encoding",
    "upgrade",
];

/// Remove hop-by-hop headers, including any extra ones the sender listed in
/// its `Connection:` header (RFC 9110 §7.6.1).
fn strip_hop_by_hop(headers: &mut HeaderMap) {
    let listed: Vec<String> = headers
        .get_all("connection")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|t| t.trim().to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    for name in listed {
        // Never let a client strip the forwarding headers tinylb sets.
        if !name.starts_with("x-forwarded-") {
            headers.remove(name.as_str());
        }
    }
    for h in HOP_BY_HOP {
        headers.remove(*h);
    }
}

/// Rewrite a client request's head for forwarding to `authority`.
///
/// End-to-end client headers (Cookie, Authorization, CF-Connecting-IP,
/// User-Agent, ...) are passed through unmodified. tinylb sets only:
/// - `X-Forwarded-For`: appends the TCP peer IP to any existing value.
/// - `X-Forwarded-Host`: the client's original `Host`.
/// - `X-Forwarded-Proto`: `https` on a TLS listener; on a plaintext listener
///   an incoming value (e.g. from cloudflared) is kept, otherwise `http`.
/// - `Host`: replaced by the backend's host:port.
///
/// For WebSocket upgrades, `Connection: Upgrade` and `Upgrade` are kept.
fn prepare_forward_headers(parts: &mut Parts, authority: &Authority, conn: &ConnInfo, upgrade: bool) {
    let headers = &mut parts.headers;
    let original_host = headers
        .get("host")
        .cloned()
        .or_else(|| parts.uri.authority().and_then(|a| a.as_str().parse().ok()));
    let upgrade_value = headers.get("upgrade").cloned();

    let peer_ip = conn.peer.ip().to_string();
    let xff = match headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect::<Vec<_>>()
    {
        v if v.is_empty() => peer_ip,
        v => format!("{}, {}", v.join(", "), peer_ip),
    };

    let proto = if conn.tls {
        "https".to_string()
    } else {
        headers
            .get("x-forwarded-proto")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
            .unwrap_or_else(|| "http".to_string())
    };

    strip_hop_by_hop(headers);

    if let Ok(v) = xff.parse() {
        headers.insert("x-forwarded-for", v);
    }
    if let Some(h) = original_host {
        headers.insert("x-forwarded-host", h);
    }
    if let Ok(v) = proto.parse() {
        headers.insert("x-forwarded-proto", v);
    }
    if let Ok(v) = authority.as_str().parse() {
        headers.insert("host", v);
    }
    if upgrade {
        if let Some(u) = upgrade_value {
            headers.insert("upgrade", u);
        }
        headers.insert("connection", "Upgrade".parse().unwrap());
    }
}

/// A response body wrapper that holds a ConnectionGuard alive for the lifetime
/// of the body stream. This is critical for SSE/long-lived streaming connections
/// where the response body outlives the proxy_http function call.
struct GuardedBody {
    inner: Incoming,
    _guard: ConnectionGuard,
}

impl Body for GuardedBody {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        Pin::new(&mut self.get_mut().inner).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.inner.size_hint()
    }
}

fn guarded_response(resp: Response<Incoming>, guard: ConnectionGuard) -> Response<BoxBody<Bytes, hyper::Error>> {
    let (mut parts, body) = resp.into_parts();
    strip_hop_by_hop(&mut parts.headers);
    Response::from_parts(parts, GuardedBody { inner: body, _guard: guard }.boxed())
}

pub fn status_response(status: StatusCode) -> Response<BoxBody<Bytes, hyper::Error>> {
    Response::builder().status(status).body(empty_body()).unwrap()
}

/// Backend scheme ("http"/"https") and authority, from its configured URL.
fn backend_target(backend: &Backend) -> Result<(&'static str, Authority), String> {
    let uri: Uri = backend.url.parse().map_err(|e| format!("invalid backend URL: {}", e))?;
    let scheme = match uri.scheme_str() {
        Some("https") | Some("wss") => "https",
        _ => "http",
    };
    let authority = uri.authority().cloned().ok_or("backend URL has no authority")?;
    Ok((scheme, authority))
}

fn path_and_query(uri: &Uri) -> &str {
    uri.path_and_query().map(|pq| pq.as_str()).unwrap_or("/")
}

/// Proxy an HTTP request to a backend, streaming the response back.
/// The connection guard lives inside the response body, so long-lived
/// streams (SSE) keep the connection counted until the stream ends.
/// There is deliberately no response/idle timeout: SSE streams may be
/// silent for as long as the backend likes.
pub async fn proxy_http(
    req: Request<Incoming>,
    backend: Arc<Backend>,
    client: HttpClient,
    conn: ConnInfo,
) -> Result<Response<BoxBody<Bytes, hyper::Error>>, hyper::Error> {
    let guard = ConnectionGuard::new(Arc::clone(&backend));

    let (scheme, authority) = match backend_target(&backend) {
        Ok(t) => t,
        Err(e) => {
            crate::throttled!(backend.http_errors, error, backend = %backend.url, error = %e, "Bad backend URL");
            backend.error_count.fetch_add(1, Ordering::Relaxed);
            return Ok(status_response(StatusCode::BAD_GATEWAY));
        }
    };

    let (mut parts, body) = req.into_parts();
    parts.uri = match format!("{}://{}{}", scheme, authority, path_and_query(&parts.uri)).parse() {
        Ok(u) => u,
        // e.g. `OPTIONS *` (asterisk-form) can't be made absolute.
        Err(_) => return Ok(status_response(StatusCode::BAD_REQUEST)),
    };
    prepare_forward_headers(&mut parts, &authority, &conn, false);

    debug!(backend = %backend.url, "Proxying HTTP request");

    match client.request(Request::from_parts(parts, body)).await {
        Ok(resp) => {
            if let Some(suppressed) = backend.http_errors.on_success() {
                info!(backend = %backend.url, suppressed, "Backend requests succeeding again");
            }
            Ok(guarded_response(resp, guard))
        }
        Err(e) => {
            crate::throttled!(
                backend.http_errors,
                error,
                backend = %backend.url,
                error = %e,
                "Failed to proxy request to backend"
            );
            backend.error_count.fetch_add(1, Ordering::Relaxed);
            Ok(status_response(StatusCode::BAD_GATEWAY))
        }
    }
}

/// Proxy a WebSocket (HTTP Upgrade) request.
///
/// The client's upgrade request is forwarded to the backend on a dedicated
/// connection with all end-to-end headers intact (cookies, auth,
/// CF-Connecting-IP, Sec-WebSocket-Protocol/-Extensions/-Key, ...). The
/// backend's answer is returned to the client as-is: a 101 completes the
/// handshake, anything else (401, 403, 404, ...) is passed through. Only if
/// the backend can't be reached does the client get a 502.
///
/// After a 101, bytes are tunneled in both directions until either side
/// closes. There is no idle or max-age timeout: a WebSocket stays open for as
/// long as the client and backend keep it open, even if the backend is set to
/// drain, removed from the config, or marked unhealthy meanwhile.
pub async fn proxy_upgrade(
    mut req: Request<Incoming>,
    backend: Arc<Backend>,
    conn: ConnInfo,
    connect_timeout: Duration,
) -> Result<Response<BoxBody<Bytes, hyper::Error>>, hyper::Error> {
    let guard = ConnectionGuard::new(Arc::clone(&backend));

    macro_rules! fail {
        ($($arg:tt)+) => {{
            crate::throttled!(backend.ws_errors, error, backend = %backend.url, $($arg)+);
            backend.error_count.fetch_add(1, Ordering::Relaxed);
            return Ok(status_response(StatusCode::BAD_GATEWAY));
        }};
    }

    let (scheme, authority) = match backend_target(&backend) {
        Ok(t) => t,
        Err(e) => fail!(error = %e, "Bad backend URL"),
    };
    if scheme == "https" {
        fail!("WebSocket to https:// / wss:// backends is not supported; use http://");
    }

    let client_upgrade = hyper::upgrade::on(&mut req);
    let (mut parts, body) = req.into_parts();
    parts.uri = match path_and_query(&parts.uri).parse() {
        Ok(u) => u,
        Err(_) => return Ok(status_response(StatusCode::BAD_REQUEST)),
    };
    prepare_forward_headers(&mut parts, &authority, &conn, true);

    let addr = format!("{}:{}", authority.host(), authority.port_u16().unwrap_or(80));
    let tcp = match tokio::time::timeout(connect_timeout, TcpStream::connect(&addr)).await {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => fail!(error = %e, "Failed to connect to backend WebSocket"),
        Err(_) => fail!(timeout_secs = connect_timeout.as_secs(), "Timed out connecting to backend WebSocket"),
    };
    let _ = tcp.set_nodelay(true);
    set_keepalive(&tcp);

    let (mut sender, backend_conn) = match hyper::client::conn::http1::handshake(TokioIo::new(tcp)).await {
        Ok(v) => v,
        Err(e) => fail!(error = %e, "Backend WebSocket handshake failed"),
    };
    tokio::spawn(async move {
        let _ = backend_conn.with_upgrades().await;
    });

    let mut resp = match tokio::time::timeout(
        UPGRADE_RESPONSE_TIMEOUT,
        sender.send_request(Request::from_parts(parts, body)),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => fail!(error = %e, "Backend WebSocket handshake failed"),
        Err(_) => fail!("Backend did not answer WebSocket upgrade within 30s"),
    };
    if let Some(suppressed) = backend.ws_errors.on_success() {
        info!(backend = %backend.url, suppressed, "Backend WebSocket connections succeeding again");
    }

    if resp.status() != StatusCode::SWITCHING_PROTOCOLS {
        debug!(backend = %backend.url, status = %resp.status(), "Backend declined WebSocket upgrade");
        return Ok(guarded_response(resp, guard));
    }

    let backend_upgrade = hyper::upgrade::on(&mut resp);
    let (resp_parts, _) = resp.into_parts();
    let backend_url = backend.url.clone();
    let client = conn.peer;

    tokio::spawn(async move {
        let _guard = guard;
        let (client_io, backend_io) = match tokio::try_join!(client_upgrade, backend_upgrade) {
            Ok(v) => v,
            Err(e) => {
                debug!(client = %client, error = %e, "WebSocket upgrade did not complete");
                return;
            }
        };
        info!(client = %client, backend = %backend_url, "WebSocket proxy session started");
        let mut client_io = TokioIo::new(client_io);
        let mut backend_io = TokioIo::new(backend_io);
        match tokio::io::copy_bidirectional(&mut client_io, &mut backend_io).await {
            Ok((up, down)) => info!(
                client = %client, backend = %backend_url, bytes_up = up, bytes_down = down,
                "WebSocket proxy session ended"
            ),
            Err(e) => info!(
                client = %client, backend = %backend_url, error = %e,
                "WebSocket proxy session ended"
            ),
        }
    });

    Ok(Response::from_parts(resp_parts, empty_body()))
}

fn empty_body() -> BoxBody<Bytes, hyper::Error> {
    http_body_util::Empty::new()
        .map_err(|never| match never {})
        .boxed()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts(headers: &[(&str, &str)]) -> Parts {
        let mut b = Request::builder().uri("/x?y=1");
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        b.body(()).unwrap().into_parts().0
    }

    fn conn(tls: bool) -> ConnInfo {
        ConnInfo { peer: "172.17.0.1:54321".parse().unwrap(), tls }
    }

    fn auth() -> Authority {
        "backend-a:8080".parse().unwrap()
    }

    #[test]
    fn passes_client_headers_through_and_appends_peer_ip_without_port() {
        let mut p = parts(&[
            ("host", "app.example.com"),
            ("cf-connecting-ip", "203.0.113.7"),
            ("x-forwarded-for", "203.0.113.7"),
            ("cookie", "a=1"),
            ("authorization", "Bearer t"),
        ]);
        prepare_forward_headers(&mut p, &auth(), &conn(false), false);
        let h = &p.headers;
        assert_eq!(h["cf-connecting-ip"], "203.0.113.7");
        assert_eq!(h["x-forwarded-for"], "203.0.113.7, 172.17.0.1");
        assert_eq!(h["cookie"], "a=1");
        assert_eq!(h["authorization"], "Bearer t");
        assert_eq!(h["x-forwarded-host"], "app.example.com");
        assert_eq!(h["host"], "backend-a:8080");
    }

    #[test]
    fn multiple_xff_headers_are_joined() {
        let mut p = parts(&[("x-forwarded-for", "1.1.1.1"), ("x-forwarded-for", "2.2.2.2")]);
        prepare_forward_headers(&mut p, &auth(), &conn(false), false);
        assert_eq!(p.headers["x-forwarded-for"], "1.1.1.1, 2.2.2.2, 172.17.0.1");
    }

    #[test]
    fn forwarded_proto() {
        let mut p = parts(&[]);
        prepare_forward_headers(&mut p, &auth(), &conn(false), false);
        assert_eq!(p.headers["x-forwarded-proto"], "http");

        let mut p = parts(&[("x-forwarded-proto", "https")]);
        prepare_forward_headers(&mut p, &auth(), &conn(false), false);
        assert_eq!(p.headers["x-forwarded-proto"], "https", "kept from cloudflared on plaintext listener");

        let mut p = parts(&[("x-forwarded-proto", "http")]);
        prepare_forward_headers(&mut p, &auth(), &conn(true), false);
        assert_eq!(p.headers["x-forwarded-proto"], "https", "TLS listener always says https");
    }

    #[test]
    fn strips_hop_by_hop_including_connection_listed() {
        let mut p = parts(&[
            ("connection", "keep-alive, x-secret"),
            ("keep-alive", "timeout=5"),
            ("x-secret", "1"),
            ("te", "trailers"),
        ]);
        prepare_forward_headers(&mut p, &auth(), &conn(false), false);
        for h in ["connection", "keep-alive", "x-secret", "te"] {
            assert!(!p.headers.contains_key(h), "{} should be stripped", h);
        }
    }

    #[test]
    fn connection_header_cannot_strip_forwarding_headers() {
        let mut p = parts(&[("connection", "x-forwarded-for")]);
        prepare_forward_headers(&mut p, &auth(), &conn(false), false);
        assert_eq!(p.headers["x-forwarded-for"], "172.17.0.1");
    }

    #[test]
    fn upgrade_keeps_websocket_handshake_headers() {
        let mut p = parts(&[
            ("connection", "keep-alive, Upgrade"),
            ("upgrade", "websocket"),
            ("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ=="),
            ("sec-websocket-version", "13"),
            ("sec-websocket-protocol", "v2, v1"),
            ("cf-connecting-ip", "203.0.113.7"),
        ]);
        prepare_forward_headers(&mut p, &auth(), &conn(false), true);
        let h = &p.headers;
        assert_eq!(h["connection"], "Upgrade");
        assert_eq!(h["upgrade"], "websocket");
        assert_eq!(h["sec-websocket-key"], "dGhlIHNhbXBsZSBub25jZQ==");
        assert_eq!(h["sec-websocket-protocol"], "v2, v1");
        assert_eq!(h["cf-connecting-ip"], "203.0.113.7");
    }
}
