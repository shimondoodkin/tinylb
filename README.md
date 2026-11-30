# tinylb

**Tiny, hot-reloadable HTTP + WebSocket reverse proxy in Rust** — TLS termination, host-header routing, least-connections selection, and drain mode for zero-downtime rolling deploys. One static binary, one TOML config.

[![release](https://img.shields.io/github/v/release/shimondoodkin/tinylb)](https://github.com/shimondoodkin/tinylb/releases)
[![license: MIT](https://img.shields.io/badge/license-MIT-blue)](LICENSE)

## Features

- **HTTP and WebSocket in one path** — the same route handles both. WebSocket upgrades are forwarded to the backend with all client headers, and after the backend's `101` the connection is tunneled byte-for-byte with no idle or max-age timeout.
- **Host-header routing** — multiple `[[routes]]` blocks let one tinylb fan out several public hostnames to different backend pools.
- **Least-connections selection** — every new connection goes to the healthy, non-draining backend with the fewest active connections.
- **Hot config reload** — `SIGHUP` or just save `lb.toml` (10-second mtime poll fallback works on Windows too). Backends can be added, removed, or marked draining without dropping a single connection.
- **TLS termination with hot cert reload** — rustls + `ArcSwap` for lock-free cert atomics. Let's Encrypt renewals just work.
- **Drain mode** — flip `drain = true` on a backend, reload; new connections stop, existing ones (including hours-long WebSockets and SSE streams) stay open until the client or backend closes them. Perfect for rolling deploys.
- **Active health checks** — periodic HTTP GET against each backend (its root, or a `health_path` such as `/api/health`); unhealthy backends are removed from rotation and re-checked on a cooldown.
- **Live stats** — JSON at `/_lb/stats`, HTML dashboard at `/_lb/` showing per-backend active connections and errors over the last 24h. Can be disabled or moved to a private port.
- **No external runtime deps** — single binary; no Redis, no etcd, no control plane.

## Install

### Download a release binary

Grab the latest from [Releases](https://github.com/shimondoodkin/tinylb/releases):

| File | When to use |
|---|---|
| `tinylb-linux-x86_64-gnu.tar.gz` | Debian/Ubuntu/RHEL — smaller, slightly faster (links glibc dynamically) |
| `tinylb-linux-x86_64-musl.tar.gz` | Alpine, scratch containers, or "I don't know the distro" — fully static |
| `tinylb-windows-x86_64.zip` | Windows |

### Docker

```bash
docker pull doodkin/tinylb:0.3.0
# Mount the directory that holds lb.toml, not the file itself (see "Hot reload in Docker").
docker run --rm -p 8080:8080 -v "$PWD:/etc/tinylb:ro" doodkin/tinylb:0.3.0
```

Image: [`doodkin/tinylb`](https://hub.docker.com/r/doodkin/tinylb) — Alpine-based, ~16 MB, for `linux/amd64` and `linux/arm64` (Apple Silicon, Graviton, Ampere). Docker picks the right one automatically.

### Build from source

```bash
git clone https://github.com/shimondoodkin/tinylb.git
cd tinylb
cargo build --release
./target/release/tinylb lb.toml
```

Requires Rust 1.74 or newer.

## Quickstart

Save this as `lb.toml`:

```toml
[server]
bind = "0.0.0.0:8080"

[health]
interval_secs = 10
timeout_secs = 3
unhealthy_cooldown_secs = 15

[[routes]]
host = "localhost"
[[routes.backends]]
url = "http://127.0.0.1:9001"
[[routes.backends]]
url = "http://127.0.0.1:9002"
```

Run:

```bash
./tinylb lb.toml
```

Open `http://localhost:8080/_lb/` for the stats dashboard.

## Configuration reference

### `[server]`

| Field | Required | Default | Description |
|---|---|---|---|
| `bind` | yes | — | TCP listen address, e.g. `0.0.0.0:8443` |
| `tls_cert` | no | — | Path to PEM certificate chain. Must be set together with `tls_key`. |
| `tls_key` | no | — | Path to PEM private key. |
| `connect_timeout_secs` | no | `5` | TCP connect timeout to a backend. A backend that is down hard (host gone, SYNs dropped) fails with `502` after this long instead of hanging for the OS default (~2 min). Restart required. |

### `[health]`

| Field | Default | Description |
|---|---|---|
| `interval_secs` | — | Seconds between health-check rounds |
| `timeout_secs` | — | HTTP timeout per health check |
| `unhealthy_cooldown_secs` | — | Seconds before re-checking an unhealthy backend |

### `[[routes]]`

| Field | Required | Description |
|---|---|---|
| `host` | yes | The HTTP `Host:` header value to match. Port is stripped before comparison. May start with `*.` for wildcard subdomain matching (e.g. `*.example.com` matches `foo.example.com` and `a.b.example.com`, but not the bare apex). Exact matches win over wildcards; longest wildcard suffix wins among wildcards. |
| `backends` | yes | One or more `[[routes.backends]]` blocks |
| `health_path` | no | Path the health check GETs on every backend of this route, e.g. `/api/health`. Must start with `/`. Default: the backend URL as written, i.e. its root `/`. |

### `[[routes.backends]]`

| Field | Default | Description |
|---|---|---|
| `url` | required | Backend URL, e.g. `http://10.0.0.5:3000` (use `http://`; tinylb upgrades to WS when needed). `https://`/`wss://` backends are not supported and are rejected. |
| `max_connections` | `5000` | Hard cap on concurrent connections per backend |
| `drain` | `false` | If true, no new connections are routed here; existing connections finish naturally |
| `health_path` | route's `health_path` | Health-check path for this backend only; overrides the route's. |

Health checks GET `scheme://host:port` + `health_path` and expect a 2xx. Use a cheap endpoint: if `/` serves a full landing page, set `health_path = "/api/health"` (or whatever your app exposes).

### `[stats]` (optional)

| Field | Default | Description |
|---|---|---|
| `enabled` | `true` | `false` removes `/_lb/` and `/_lb/stats` entirely; requests to those paths are proxied to the backend like any other. |
| `bind` | — | Serve the stats endpoints only on this separate plain-HTTP listener, e.g. `127.0.0.1:9090`, and not on the main listener. |

By default the stats endpoints are answered on the main listener for **every** host, so on a public tinylb they are internet-reachable. In production set `enabled = false`, or `bind = "127.0.0.1:9090"` (in Docker publish it only to localhost: `-p 127.0.0.1:9090:9090`). Restart required to change.

### `[log]` (optional)

| Field | Default | Description |
|---|---|---|
| `file` | — (stdout) | Write the log to this file instead of stdout. tinylb rotates it itself (no logrotate needed, e.g. inside Docker). Parent dirs are created. |
| `max_size_mb` | `50` | Rotate when the file reaches this size: `tinylb.log` → `tinylb.log.1` → … |
| `max_files` | `3` | Rotated files to keep. Disk use is capped at about `max_size_mb × (max_files + 1)`. `0` = just truncate. |
| `error_summary_secs` | `60` | Errors that repeat on every request (backend down, connect refused, no healthy backend) are logged once, then once per this many seconds with a `suppressed=N` count, plus one "succeeding again" line on recovery. `0` = log every error. |

Log verbosity is set with `RUST_LOG` (default `tinylb=info`).

## Forwarded headers

All end-to-end client headers are passed to the backend **unmodified**: `CF-Connecting-IP`, `Cf-Ray`, `Cookie`, `Authorization`, `User-Agent`, `Origin`, and so on. This holds for both HTTP requests and WebSocket upgrades. Only hop-by-hop headers (`Connection`, `Keep-Alive`, `TE`, `Transfer-Encoding`, `Upgrade`, `Proxy-*`, and anything listed in `Connection:`) are dropped, as HTTP requires. For WebSocket upgrades `Upgrade`/`Connection` and all `Sec-WebSocket-*` headers go through, so the backend negotiates subprotocols and extensions itself.

tinylb sets these:

| Header | Value |
|---|---|
| `X-Forwarded-For` | The incoming value(s) with the TCP peer IP appended, e.g. `203.0.113.7, 172.18.0.5`. Behind cloudflared the appended IP is cloudflared's; the visitor IP is in `CF-Connecting-IP` (untouched), and Cloudflare normally also puts it first in `X-Forwarded-For`. |
| `X-Forwarded-Host` | The client's original `Host`. |
| `X-Forwarded-Proto` | `https` when tinylb terminated TLS. On a plaintext listener, the incoming value is kept if present (Cloudflare sets it to the visitor's scheme), else `http`. |
| `Host` | Replaced by the backend's `host:port`. The original is in `X-Forwarded-Host`. |

Like any `X-Forwarded-*` header, the incoming parts are only as trustworthy as whoever can reach tinylb directly. If tinylb is reachable only through cloudflared, trust `CF-Connecting-IP`.

## Long-lived connections

tinylb has no idle timeout and no max-age for proxied connections. A WebSocket or SSE stream stays open for as long as the client and the backend keep it open, through config reloads, even if its backend is set to `drain = true`, removed from the config, or marked unhealthy by a health check. Those only affect where *new* connections go. Client and backend sockets use TCP keepalive (probe after 60s idle, give up after ~2 min of no answer), so a phone that drops off the network without closing its socket frees its tunnel instead of holding it forever; live connections are unaffected. A backend gets 30s to answer a WebSocket upgrade request.

`docker stop` / SIGTERM exits immediately and closes all open connections. For a rolling deploy of *tinylb itself*, clients reconnect; for backends, use drain mode below.

When no backend is available, requests are answered immediately: `503` when every backend is unhealthy, draining, or at `max_connections`; `502` when the chosen backend refuses the connection, or doesn't accept it within `connect_timeout_secs`. WebSocket upgrades get the same `502`/`503`, and a backend that rejects an upgrade (for example `401`) has its response passed through to the client.

## Hot reload

tinylb reloads on either trigger:

- `SIGHUP` (Unix only): `kill -HUP $(pidof tinylb)` or `docker kill -s HUP <container>`
- File save: every 10 seconds tinylb checks the config file's mtime; if it changed, reload (works on Windows too)

A config that fails to parse or validate (TOML syntax error, empty file, no `[[routes]]`, a route with no backends, bad wildcard, bad `health_path`) is rejected: the error is logged (`Failed to reload configuration; keeping previous configuration`) and the previous config keeps running. Reloads never close existing connections.

**Reloads live (no connection drops):**
- Routes and backend list (add/remove)
- `max_connections`
- `drain` flag
- `health_path`
- TLS certificates (re-read from disk; new handshakes use the new cert immediately, existing TLS connections continue)
- `log.error_summary_secs`

**Requires restart:**
- `server.bind`, `server.connect_timeout_secs`
- `[health]` and `[stats]`
- `log.file`, `log.max_size_mb`, `log.max_files`
- `server.tls_cert` / `tls_key` *paths* (the file contents reload; only changing the path itself needs a restart)

### Hot reload in Docker

Bind-mount the **directory** containing `lb.toml`, not the file:

```bash
docker run -v /srv/tinylb:/etc/tinylb:ro doodkin/tinylb:0.3.0          # good
docker run -v /srv/tinylb/lb.toml:/etc/tinylb/lb.toml:ro ...            # avoid
```

Most editors (vim, `sed -i`, many IDEs) save by writing a new file and renaming it over the old one. A single-file bind mount is pinned to the old file's inode, so the container never sees the edit at all, and neither the mtime poll nor SIGHUP can help. With a directory mount, both rename-saves and in-place writes show up inside the container, and the 10s poll picks them up.

`docker kill -s HUP <container>` reloads immediately; tinylb runs as PID 1 and handles SIGHUP itself. `docker stop` (SIGTERM) exits immediately.

## Drain mode and rolling deploys

To replace a backend with zero downtime:

1. Set `drain = true` on the backend in `lb.toml`, send SIGHUP. New connections stop going there.
2. Wait for the backend's existing connections to finish. tinylb never closes them itself, so with long-lived WebSockets you decide when to proceed: restarting the backend closes its sockets and clients reconnect, landing on the other backends. (Watch `/_lb/stats`, or poll a `/health` endpoint on the backend that reports queue depth.)
3. Restart/replace the backend process or container.
4. Wait for it to be healthy (tinylb's health check will flip it to healthy within `interval_secs`).
5. Set `drain = false`, send SIGHUP. Backend rejoins rotation.

`examples/rolling-update/` ships production-tested Python scripts that automate this.

## TLS

Set `tls_cert` and `tls_key` to PEM-encoded cert chain and private key paths:

```toml
[server]
bind = "0.0.0.0:443"
tls_cert = "/etc/letsencrypt/live/example.com/fullchain.pem"
tls_key  = "/etc/letsencrypt/live/example.com/privkey.pem"
```

Certs are reloaded atomically on every config reload — point certbot's `--deploy-hook` at `kill -HUP $(pidof tinylb)` and renewals never drop a connection.

See `examples/tls/self-signed/` for local dev and `examples/tls/letsencrypt/` for the production setup.

## Stats

Served on the main listener by default; see [`[stats]`](#stats-optional) to disable them or move them to a private port.

- `GET /_lb/stats` — JSON snapshot: per-backend active connections and errors-per-minute over the last 24h.
- `GET /_lb/` — HTML dashboard with two live charts (Chart.js). Auto-refreshes once a minute.

## Architecture

```
Client ──HTTP/HTTPS/WSS──► tinylb ──HTTP/WS──► backends
                              │
                              ├─ rustls TLS termination (hot-reload via ArcSwap)
                              ├─ Host header → backend group lookup
                              ├─ Least-connections selection (atomic counters)
                              ├─ Active health checks (reqwest)
                              ├─ Drain mode (per-backend flag)
                              ├─ Config reload (SIGHUP + 10s mtime poll)
                              └─ Stats sampler → /_lb/stats and /_lb/
```

Source layout:

| File | Responsibility |
|---|---|
| `src/main.rs` | Server startup, TLS setup, accept loops, stats listener, signal/reload handler, routing |
| `src/config.rs` | TOML parsing |
| `src/backends.rs` | Backend registry, health checks, least-conn selection, RAII connection counting |
| `src/http_proxy.rs` | HTTP forwarding, WebSocket upgrade forwarding + byte tunnel, forwarded headers |
| `src/tls.rs` | Reloadable cert resolver (rustls + arc-swap) |
| `src/stats.rs` | Stats sampling loop + JSON endpoint + HTML dashboard |

## Examples

- `examples/docker-compose/simple/` — two backends + tinylb, plaintext.
- `examples/docker-compose/multi-host/` — one tinylb routing two virtual hosts to two backend pools.
- `examples/docker-compose/with-tls/` — TLS termination with mounted self-signed certs.
- `examples/rolling-update/` — Python scripts that drain → recreate → wait healthy → undrain. Real production patterns.
- `examples/tls/self-signed/` — generate a dev cert and run tinylb against it.
- `examples/tls/letsencrypt/` — certbot sidecar + SIGHUP renew-hook for production.

## License

MIT — see [LICENSE](LICENSE).
