# free-proxy-gateway

A self-contained Rust service that discovers free HTTP/HTTPS/SOCKS5 proxies,
proves they actually carry traffic, keeps a scored pool, and routes requests
through them.

Three ways to use the same pool:

- `POST /v1/fetch` — server-side fetch, JSON envelope or raw passthrough.
- `CONNECT host:port` on a second listener — a real HTTP/1.1 forward proxy, so
  `curl -x http://127.0.0.1:8788 https://example.com` just works.
- `GET /v1/pool` and `GET /metrics` — inspection and Prometheus metrics.

Written for the case where the proxies are free, slow and unreliable: every
candidate is judged before it is trusted, failures cost a proxy its slot
temporarily and then permanently, and a direct connection is the backstop so a
dead pool never turns into a dead service.

## Quick start

```bash
cargo run --release -- -c config.example.toml
```

```bash
curl -s http://127.0.0.1:8787/healthz
curl -s http://127.0.0.1:8787/readyz
curl -s http://127.0.0.1:8787/v1/pool?limit=5

curl -s -X POST http://127.0.0.1:8787/v1/fetch \
  -H 'content-type: application/json' \
  -d '{"url":"https://api.ipify.org?format=json"}'

curl -s -x http://127.0.0.1:8788 https://api.ipify.org
```

No configuration file is required; defaults bind to loopback only.

## How a proxy earns its place

1. **Harvest** — every source in `pool.sources` is downloaded and parsed. Plain
   text (one `host:port` or `scheme://host:port` per line) and JSON documents
   are both accepted, deduplicated by `scheme://host:port|credentials`.
2. **Judge** — each batch is probed in parallel through the proxy against
   `pool.judge_url`. A proxy counts as alive only when the judge answers `2xx`
   *and* the body contains an IP literal, i.e. traffic really egressed.
3. **Score** — `score = 100 * (successes + 1) / (attempts + 2) - latency_penalty`,
   so a single lucky request does not outrank a proven proxy, and a slow proxy
   loses to a fast one at equal reliability.
4. **Fail** — a failure starts a cooldown of `pool.cooldown_secs`, doubling per
   consecutive failure up to 30 minutes. Past `pool.max_failures` the entry is
   disabled, and the next sweep drops it so a new candidate can take the slot.
5. **Revive** — a disabled proxy that a list republishes has its counters reset:
   lists recycle addresses, and an address that failed an hour ago deserves a
   fresh probe.

## Configuration

Defaults live in `src/config.rs`; `config.example.toml` spells them out. Every
setting has an environment override (`FPG_*`), which wins over the file:

| Variable | Meaning |
| --- | --- |
| `FPG_CONFIG` | Path to the TOML file |
| `FPG_BIND` | API listener, default `127.0.0.1:8787` |
| `FPG_CONNECT_BIND` | `CONNECT` listener, default `127.0.0.1:8788`, `off` to disable |
| `FPG_ADMIN_TOKEN` | Bearer token for mutating endpoints |
| `FPG_SOURCES` | Comma-separated list URLs |
| `FPG_REFRESH_SECS` | Refresh interval, `0` disables the background loop |
| `FPG_JUDGE_URL` | Endpoint used to prove egress |
| `FPG_MIN_POOL_SIZE` | Healthy proxies required by `/readyz` |
| `FPG_MAX_PROXIES` | Pool capacity |
| `FPG_RETRIES` | Default retries on top of the first attempt |
| `FPG_TIMEOUT_MS` | Total per-attempt timeout |
| `FPG_MAX_BODY_BYTES` | Response body cap |
| `FPG_ALLOW_DIRECT` | Fall back to a direct connection when the pool is empty |
| `FPG_CACHE_ENABLED` | Enable the response cache |
| `FPG_CACHE_TTL_SECS` | Cache TTL |
| `FPG_LOG` | `tracing` filter, e.g. `info,free_proxy_gateway=debug` |

`--check` validates a configuration and exits; `--print-config` prints the
effective configuration as TOML.

Bind to loopback unless you also set `server.admin_token`: mutating endpoints
are open when no token is configured, and the `CONNECT` listener is an open
forward proxy by definition.

## API

### `POST /v1/fetch`

```json
{
  "url": "https://example.com/api",
  "method": "POST",
  "headers": { "accept": "application/json" },
  "body": "{\"hello\":1}",
  "retries": 3,
  "strategy": "least_latency",
  "sticky_key": "tenant-a",
  "no_cache": false,
  "raw": false,
  "encoding": "utf8"
}
```

Only `url` is required. `headers` accepts an object or a list of `[name, value]`
pairs; hop-by-hop headers are dropped. `body_b64` is an alternative to `body`
for binary payloads. `raw: true` returns the upstream status, headers and body
verbatim instead of the envelope.

Envelope response:

```json
{
  "ok": true,
  "status": 200,
  "proxy": "http://1.2.3.4:8080",
  "attempts": 1,
  "elapsed_ms": 811,
  "cache_hit": false,
  "content_type": "application/json",
  "bytes": 32,
  "encoding": "utf8",
  "headers": { "content-type": "application/json" },
  "body": "{\"ip\":\"1.2.3.4\"}"
}
```

Bodies that are not valid UTF-8 are returned as `body_b64` with
`"encoding": "base64"` automatically; `encoding: "base64"` forces it.

Errors use one shape and a matching status code:

```json
{ "ok": false, "error": { "kind": "blocked_target", "message": "blocked target: 127.0.0.1" } }
```

### Administration

| Endpoint | Auth | Purpose |
| --- | --- | --- |
| `GET /` | — | Service card and endpoint list |
| `GET /healthz` | — | Liveness |
| `GET /readyz` | — | Ready when the pool has `min_pool_size` healthy proxies, or direct fallback is on |
| `GET /metrics` | — | Prometheus text exposition |
| `GET /v1/pool` | — | Ranked snapshot, `?limit=` and `?state=healthy\|untested\|cooling\|disabled` |
| `GET /v1/refresh` | — | Report from the last completed refresh |
| `POST /v1/refresh` | token | Run discovery now |
| `POST /v1/pool/add` | token | `{"proxies":["1.2.3.4:8080","socks5://5.6.7.8:1080"]}` |
| `DELETE /v1/pool/{id}` | token | Drop one entry |
| `POST /v1/pool/clear` | token | Drop every entry |
| `GET /v1/config` | — | Effective configuration, admin token redacted |

Auth is `Authorization: Bearer <token>` or `X-Admin-Token: <token>`, compared in
constant time.

## Safety guards

`/v1/fetch` refuses targets that resolve to loopback, private, link-local,
multicast, broadcast or otherwise non-public addresses, and hosts named
`localhost`, `*.localhost`, `*.local` or `*.internal`. Redirects are re-checked
at every hop and capped by `fetch.max_redirects`. Bodies are capped by
`fetch.max_body_bytes` and the cap is enforced while streaming, not only from
`Content-Length`.

## Layout

```
src/
  app.rs        startup, background refresh loop, graceful shutdown
  pool.rs       storage, scoring, selection, cooldown accounting
  fetcher.rs    retry ladder and per-proxy clients
  parse.rs      list and token parsing (text and JSON)
  sources.rs    list download
  validate.rs   parallel judging
  cache.rs      bounded TTL response cache
  metrics.rs    Prometheus exposition
  http/api.rs   JSON API
  http/connect.rs  CONNECT tunnel and absolute-form forwarding
tests/
  parsers.rs    list/token parsing
  config.rs     defaults, TOML round-trip, validation
  pool.rs       merge, rotation, cooldown, budget, sweep, validation order
  gateway.rs    end-to-end against local fake proxies and upstreams
```

Integration tests never touch the public internet: fake proxies and fake
upstreams are bound to ephemeral loopback ports.

## Development

```bash
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
cargo build --release
```

CI runs exactly those on every push, then starts the release binary and checks
`/healthz`, `/readyz`, `/metrics` and a fetch through a local fake proxy.

## License

MIT.
