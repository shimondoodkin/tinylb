# Changelog

All notable changes to tinylb are documented in this file. The format
follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the
project adheres to [Semantic Versioning](https://semver.org/).

## [Unreleased]

## [0.3.0] — 2026-11-30

### Added
- `health_path` on `[[routes]]` and `[[routes.backends]]` (backend wins):
  health checks GET this path, e.g. `/api/health`, instead of the backend
  root. Hot-reloadable. Unset keeps the old behaviour.
- `[stats]` section: `enabled = false` removes `/_lb/` and `/_lb/stats`;
  `bind = "127.0.0.1:9090"` serves them only on a separate listener so they
  aren't reachable through the public one.
- `server.connect_timeout_secs` (default 5): a backend that drops SYNs now
  fails with 502 after this long instead of hanging ~2 minutes.
- SIGTERM/SIGINT handling: as PID 1 in Docker, tinylb ignored SIGTERM, so
  `docker stop` waited 10s for SIGKILL. It now exits immediately.
- Docker image is published for `linux/amd64` and `linux/arm64`.
- End-to-end test suite (`tests/e2e.rs`) running the real binary: long-lived
  WS/SSE across drain/removal/idle, reloads under HTTP+WS load, mtime-poll
  reload, health_path, forwarded headers, all-backends-down, stats options.

### Changed
- WebSocket upgrades are now forwarded to the backend as a real upgrade
  request with **all client headers** (cookies, Authorization,
  CF-Connecting-IP, Sec-WebSocket-Protocol/-Extensions, ...) and then tunneled
  byte-for-byte. Before, tinylb answered `101` itself, then dialed the backend
  with only `X-Forwarded-For`: other client headers never reached the
  backend, the subprotocol was echoed back without the backend choosing it,
  and an unreachable or rejecting backend showed up as an instant close
  after a successful `101`. Now the client gets the backend's own `101`, its
  error status (e.g. `401`), or `502` if it can't be reached.
- `X-Forwarded-Proto` is `https` only when tinylb terminated TLS. On a
  plaintext listener an incoming value (e.g. from cloudflared) is kept,
  otherwise it is `http`. It used to be hard-coded to `https`.
- A config with no `[[routes]]`, a route with no backends, or a
  non-absolute backend URL is rejected (on reload the previous config stays
  live). Before, `routes = []` was accepted on reload and emptied the routing
  table.
- The SIGHUP handler is installed once at startup: a SIGHUP in the window
  between reloads could be missed, and one sent during startup killed the
  process.
- The config mtime poll also compares file size.
- TCP keepalive on client and backend sockets: tunnels of peers that vanished
  without closing (phones losing network) are freed after ~2 min.
- A backend gets 30s to answer a WebSocket upgrade request.
- Also rejected: duplicate route hosts (on reload the later one silently
  replaced the earlier one's backends), invalid `server.bind`/`stats.bind`,
  and `https://`/`wss://` backend URLs, which never worked: health checks
  marked them healthy while every proxied request failed.
- Examples mount the config directory instead of the single `lb.toml` file.

### Fixed
- `X-Forwarded-For` got `ip:port` appended instead of just the IP.
- Headers named in a client's `Connection:` header are now stripped (RFC 9110).


## [0.2.2] — 2026-11-01

### Added
- `[log]` config section. `file` makes tinylb write its log to a file and
  rotate it by size itself (`max_size_mb`, default 50; `max_files`, default 3),
  for containers with no logrotate.

### Fixed
- Log flood when a backend fails: every failed request or WebSocket
  reconnect logged an error line, so a broken backend (e.g. out of disk)
  could grow the log by gigabytes. Repeated per-request errors (proxy
  failures, WS connect failures, "No healthy backend available", HTTP
  connection errors) are now logged once and then summarized once per
  `log.error_summary_secs` (default 60s, `0` = log all) with a `suppressed`
  count, plus one line when the backend recovers.
- `accept()` errors such as EMFILE (too many open files) retried in a tight
  loop with no pause, pinning a CPU and flooding the log. tinylb now pauses
  100ms after an accept error, and those log lines are throttled too.

### Changed
- "Routing WebSocket connection" is now logged at debug level, since it was
  written for every reconnect attempt. "WebSocket proxy session started" is
  still logged at info once the backend connects.

## [0.2.1] — 2026-06-04

### Fixed
- WebSocket proxying dropped the request path when dialing the backend: an
  incoming `/voice` upgrade was forwarded to `ws://backend:port` (root) instead
  of `ws://backend:port/voice`. Backends whose WS route wasn't at `/` rejected
  the handshake (returning a normal HTTP 200/4xx instead of 101), surfacing as
  `Failed to connect to backend WebSocket … error=HTTP error: 200 OK`. The
  proxy now preserves the original request path+query for the backend dial,
  mirroring the HTTP proxy path handling.

## [0.2.0] — 2026-05-23

### Added
- Wildcard subdomain routing: `[[routes]].host` may start with `*.` to match
  any subdomain (one or more sub-labels). E.g. `*.example.com` matches
  `foo.example.com` and `a.b.example.com` but not the bare apex `example.com`.
- Exact-host routes always win over wildcards; among wildcards, the longest
  literal suffix wins. Host matching is case-insensitive.
- Bad wildcard syntax in the config (e.g. `api.*.example.com`) now fails
  startup with a clear error; on reload, the bad config is rejected and the
  previous routing table stays live.

## [0.1.0] — 2026-05-22

Initial public release. Source extracted from screenmcp-cloud/snapapi
where it has been running in production for several months.

### Added
- HTTP + WebSocket reverse proxy in one path (zero-copy WS frame forwarding).
- Host-header routing via `[[routes]]` blocks.
- Least-connections backend selection with per-backend `max_connections` cap.
- Active health checks (periodic HTTP GET) with cooldown on failure.
- Drain mode for zero-downtime rolling deploys.
- Hot config reload via SIGHUP (Unix) or 10s file-mtime poll (all platforms).
- TLS termination with rustls and hot certificate reload (lock-free via ArcSwap).
- `X-Forwarded-For` preservation on proxied HTTP requests.
- Stats JSON endpoint at `/_lb/stats` and HTML dashboard at `/_lb/`.
- Release binaries for Linux x86_64 (glibc and static-musl) and Windows x86_64.

[Unreleased]: https://github.com/shimondoodkin/tinylb/compare/v0.3.0...HEAD
[0.3.0]: https://github.com/shimondoodkin/tinylb/releases/tag/v0.3.0
[0.2.2]: https://github.com/shimondoodkin/tinylb/releases/tag/v0.2.2
[0.2.1]: https://github.com/shimondoodkin/tinylb/releases/tag/v0.2.1
[0.2.0]: https://github.com/shimondoodkin/tinylb/releases/tag/v0.2.0
[0.1.0]: https://github.com/shimondoodkin/tinylb/releases/tag/v0.1.0
