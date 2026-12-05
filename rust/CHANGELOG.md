# Changelog — Rust implementation

All notable changes to the Rust rewrite are recorded here. The work lives on
branch `rust-rewrite`; `main` was never moved.

## [Unreleased] — 2026-12-05 (production cutover)

### Changed — the production instance now runs the Rust server

- Image `toolhome-rust:final3` (commit `2fae4030`) is tagged
  `ghcr.io/crayonlu/toolhome:latest` and serves `tool.cyncyn.xyz`: `/healthz`
  ok, console 200, `toolhome-server --version` 0.7.12, and every host-hosted
  server ready except Notion.
- Rollback stays available as the TypeScript image `ts-0.7.12` plus the volume
  backup `/opt/mcp-home/pre-rust-cutover.tgz`; the Rust server migrates the
  volume, so restore the backup before starting the TypeScript image.

### Fixed — OAuth refresh on resource-bound authorization servers

- A refresh now repeats the stored RFC 8707 `resource`. Notion and Cloudflare
  bind the token to the protected resource and reject a refresh that omits it.
  The fake authorization server in the tests now rejects a resource-less
  refresh, so the regression is covered.

### Known issue — Notion needs re-authorization

- Notion answers the stored refresh token with `invalid_grant: OAuth grant
revoked` under both the Rust and the TypeScript server, so this is credential
  state rather than a code defect. `/readyz` stays `degraded` until the
  credential is authorized again.

## [Unreleased] — 2026-12-05 (cutover fixes)

### Fixed — found by booting the Rust image on the real production volume

- The image copies CI-built binaries and CI artifacts drop the executable bit,
  so the container exited 126. The Dockerfile chmods all three binaries and the
  deploy verifies them from inside the container.
- A database written before the rename carries `mcp-home-master-key-check`; it
  decrypts fine but was rejected as a wrong key, so the server refused to open
  the volume. Both marker names are accepted, with tests for the legacy marker
  and for a genuinely wrong key.
- OAuth access tokens are refreshed on demand before an upstream request (and
  the sweep now runs immediately at startup), so a token that expired while the
  previous server ran no longer surfaces as `Auth required`.
- Startup warms up every enabled host-hosted server concurrently and clears
  stale state left for node-hosted ones, so `/readyz` and the console reflect
  the whole set at boot instead of waiting for first use.

## [Unreleased] — 2026-12-05 (cutover)

### Added — the last CLI surfaces and the production image

- `toolhome mcp-call <tool>` (exit 0/1/2/3, `--server`, `--args`, `--args-stdin`,
  `--access-key`, `--timeout-ms`, `--json`) and `toolhome mcp launch <slug>`
  (spawns a stdio server with its configured and materialized environment,
  dropping `TOOLHOME_*`, then hands the process over).
- `toolhome migrate --to <url> --to-key <key>` now copies an instance instead of
  importing a legacy file: export with secrets, Market reinstalls with harvested
  values and job polling, merge import, optional state-volume transfer, OAuth
  registration reset, verification and Access Key issuance.
- The node gateway executes: `mcp stdio` resolves an aggregate tool name to its
  server, spawns that child (stdio) or connects (remote) with the configured
  and host-materialized credential environment, calls the tool and disconnects;
  `TOOLHOME_*` never reaches a third-party server.
- `toolhome node status|report` read the local mirror
  (`~/.config/toolhome/node.sqlite`, key `toolhome-local-node:<nodeId>`) and
  report the same `{servers:[{slug,status,error,tools}]}` shape the host accepts;
  `mcp stdio --node/--tool-mode` serves only this machine's node-placed servers.
- Binary names: CLI `toolhome`, server `toolhome-server`, node agent
  `toolhome-node`; the CLI accepts `--key` and `--output human|json`.
- CI: a `rust` job (fmt check, workspace tests, static musl binaries), a
  `parity` job that boots both servers on one snapshot and requires all 65
  diffed responses to match, and a Dockerfile whose runtime is the Rust server
  over the same Node/uv/docker toolchain the hosted CLIs need.

## [Unreleased] — 2026-12-05 (cutover readiness)

### Added — the last surfaces between the Rust binary and a drop-in cutover

- **CLI data plane**: `POST /cli/{slug}/exec` streams NDJSON with `no-store`,
  validating the body, the allow-list and the credential bindings before the
  first frame, and aborting the child when the client disconnects;
  `GET /cli/{slug}/status` runs the declared probe and returns
  `{installed, version, loggedIn, lastCheckedAt}`. Both require an admin
  Control Key, as in the TypeScript router.
- **Runner parity**: docker execution mode (entrypoint, volumes, forwarded env
  keys), the azure-service-principal and tailscale auth bootstraps, a timeout
  measured from spawn with SIGTERM then SIGKILL after a one-second grace, and
  `CI`/`NO_COLOR`/`PAGER`/`TERM` for non-interactive records. The previous
  runner only checked the timeout after both pipes closed, so a silent long-run
  never timed out; that is fixed and covered by tests.
- **CLI credential bindings**: `env:<name>`, `token`, `value`, `header:<name>`
  and `accessToken` projection with the TypeScript validation and error codes,
  shared by the CLI plane and the control exec route.
- **HTTP surface**: the root route (console entry when `TOOLHOME_WEB_DIR` is
  set, JSON banner otherwise), `/assets/*` plus the SPA fallback with reserved
  API paths, and `/readyz` driven by the same readiness rule as `diagnostics`.
- **Upstream OAuth client**: discovery, DCR or URL client metadata, PKCE, code
  exchange, refresh sweep and remote revocation, with the browser callback
  pages and `credential.*` events; `oauth_refresh_interval_seconds` now has a
  real sweeper behind it.
- **Version identity**: `serverInfo.version` stays the fixed `0.1.0` label the
  TypeScript plane publishes, while the package version is `0.7.12`; the
  differential no longer masks versions and still matches.
- `harness list` / `harness import` (known locations for Claude Code, Claude
  Desktop, Cursor, Codex, Grok, Pi and VS Code; `--preview`, `--upsert`,
  `--node`, `--write-back` for JSON, `--issue-access-key`) and `capability`;
  the server's import endpoint accepts `nodeId` (placing stdio entries as node
  servers) and `upsert`, while a kind change stays a conflict.
- CLI parity details: `--key` is accepted as an alias for `--control-key`,
  `--output` defaults to `human`, `cli status` returns the probe result and
  `cli exec` streams NDJSON frames (with `--stdin`/`--stdin-file`,
  `--timeout`, `--max-output-bytes`) and exits 0 only for `ok`.
- Binary names: the CLI is back to `toolhome` (the name the TypeScript package
  installs), the server is `toolhome-server`, the node agent `toolhome-node`.
- Differential now covers 65 requests (root, health, readiness, console assets,
  SPA fallback, CLI status/exec) — **all 65 match** — and the workspace runs 116
  tests.

## [Unreleased] — 2026-12-05

### Added — parity round: bridges, differential harness, full shape alignment

- Protocol bridges completed and e2e-tested (`crates/control/tests/bridge.rs`):
  MRTR `input_required` rounds through the signed request-state codec; legacy
  adapter rounds that park in-flight sampling/roots/elicitation requests and
  resume on the downstream echo; SEP-2663 Tasks pass-through with `mcp-name`
  validation and aggregate virtual task ids; `subscriptions/listen` served as
  an SSE stream fed by the gateway's single fan-out task.
- Differential harness (`rust/scripts/differential/`): seeds one
  production-shaped SQLite snapshot through the TypeScript storage layer, boots
  both servers on copies, and diffs 53 requests across the control API, OAuth,
  Market, sessions and all three MCP endpoints. **All 53 match.**
- Control API response shapes aligned with the TypeScript service: embedded
  runtime/nodeReport views, launch-spec `runtime` endpoint (launch spec for
  stdio, `server_has_no_local_runtime` otherwise), nested `status`, endpoint
  URLs + authorization, projection with effective tool visibility, calls
  `{items,total}`, one-decimal success rate, dense bucket series, diagnostics
  with CLI rows, config export with `credentialRef` links, install-state merge
  in the Market catalog, normalized registry search/preview.
- OAuth metadata and error shapes: origin-form issuer, full authorization-server
  metadata, `bearer_methods_supported`, per-server protected-resource routes,
  `invalid_token` on the MCP plane, envelope-validation error wording, plain-text
  404 body.
- `rust/crates/control/src/openapi.rs`: port of the TypeScript OpenAPI
  generator; the published document is identical.
- Fixed three real defects found by the bridges: the bridge's typed handlers
  bypassed legacy-round parking (double-wrapped parked params), the legacy round
  deadlocked releasing a slot it still held, and the legacy-round state was
  parsed after its prefix had already been stripped.
- CLI `auth login` / `auth logout`: the same `~/.config/toolhome/config.json`
  the TypeScript CLI writes (honouring `TOOLHOME_CONFIG` and the legacy
  `mcp-home` location); `--url`/`--control-key` fall back to it, so a saved
  login works without flags.
- 89 tests pass, including four protocol-bridge e2e flows and the differential
  harness. `rust/PARITY-REVIEW.md` carries the parity verdict and the three
  documented transport-level deviations.

## [Unreleased] — 2026-12-04

### Added — final completion round

- OAuth browser callback route and `refresh_token` grant; refresh tokens keep
  their exact endpoint audience.
- Market secure actions (create/get/complete) and the remaining installer
  kinds: docker (image pull + docker CLI allow-list), `go install`, and
  GitHub-release download/unpack into the instance bin directory.
- `toolhome-node` crate: local capability mirror served over stdio
  (`mcp stdio`) and a `node status` reporter that posts to the host API.
- Harness JSON/TOML import with dry-run and optional write-back, `migrate`,
  `cli adopt` / `cli sync`, and `config import-harness`.
- Legacy 2025 streamable-HTTP session mode enabled.
- 78 tests pass, including eight end-to-end flows. `rust/PARITY-REVIEW.md`
  records the narrow remaining protocol-extension gap.

### Added — closed-loop completion round

- Fixed the five parity defects: per-server MCP sessions now survive across
  requests, call records carry the authenticated principal, aggregate tool
  routing always resolves through the live upstream list, cursors are bound to
  a catalog fingerprint, and credential deletion uses `ON DELETE SET NULL` with
  background refresh. Each has a regression test.
- Control API extended to 44 paths: server test/restart/status/runtime/logs/
  endpoint/projection, calls series, credential test/revoke/authorize, config
  export/import, node reports, key revocation by kind.
- `toolhome-oauth`: stateless DCR, PKCE, one-time codes, JWT access/refresh
  tokens with exact endpoint audiences, RFC 9728 metadata, and downstream OAuth
  authentication for `/mcp` and `/mcp/{slug}`.
- `toolhome-market`: all 35 curated entries generated from the TypeScript
  catalog, durable install jobs, npm/uvx installers, installations/updates,
  install/uninstall/update routes and registry preview.
- Management MCP at `/manage/mcp` with 11 tools.
- `toolhome-cli`: 56 leaf commands over the control API plus `api` escape hatch.
- 75 tests pass, including six end-to-end flows. `rust/PARITY-REVIEW.md` records
  the remaining gap.

### Added — foundation

- Cargo workspace with nine crates: `core`, `crypto`, `store`, `upstream`,
  `gateway`, `control`, `cliplane`, `server`, `bench`.
- `toolhome-core`: runtime configuration parsed from the same `TOOLHOME_*`
  variables with the same defaults and validation; domain models with the same
  camelCase wire shapes; the byte-exact aggregate naming/virtualization rules;
  canonical JSON and stable fingerprints.
- `toolhome-crypto`: AES-256-GCM `SecretBox` using the v1 envelope and base64url
  layout, HMAC-SHA256 API key digests with distinct `tch_ctl_`/`tch_mcp_`
  prefixes, signed cursors, HS256 console sessions. All formats are readable by
  the TypeScript implementation.
- `toolhome-store`: the full SQLite schema (including triggers and indexes),
  repositories for servers, credentials, keys, snapshots, runtime state,
  projections, events, tool calls and CLIs; exact-validation caches for decoded
  snapshots and the projection index.

### Added — data planes

- `toolhome-upstream`: rmcp clients for Streamable HTTP and stdio, capability
  discovery into snapshots, credential projection onto headers/environment,
  connection reuse keyed by the server record revision.
- `toolhome-gateway`: aggregate and per-server MCP endpoints via rmcp's
  streamable HTTP service, reversible tool/resource/task naming, stable paging
  with signed cursors, last-known-good fallback, compact `search`/`exec` with
  lexical ranking and response budgets, and call recording.
- `toolhome-cliplane`: argv allow/deny matching and direct (no shell) process
  execution with bounded output, timeouts and NDJSON frames.
- `toolhome-control`: axum router covering servers, credentials, keys,
  overview, events, calls, diagnostics, CLI execution, health/ready, control
  key/session authentication and MCP access key authentication.
- `toolhome-server`: `toolhome serve` / `toolhome doctor`, graceful shutdown,
  bootstrap Control Key provisioning.

### Added — verification

- 25 core tests, 13 crypto tests, 11 store tests, 6 CLI-plane tests, 3 compact
  tests, 2 end-to-end tests (real MCP client → Rust gateway → real MCP upstream;
  full and compact modes).
- `crates/bench/src/main.rs`: end-to-end benchmark with the same fixture shape
  as the TypeScript harness (17 servers × 40 tools).
- `crates/bench/benches/gateway.rs`: Criterion micro-benchmarks for naming,
  canonicalization and visibility lookups.
- `scripts/compare.sh`: runs both implementations back to back.

### Deliberately out of scope for this round

The following TypeScript features are **not** ported yet and are called out
here rather than being silently missing:

- OAuth 2.1 authorization server (DCR, PKCE, authorization codes, token issue),
  upstream OAuth discovery/refresh.
- Market catalog installers, install jobs, secure actions and version checks.
- Node-hosted servers and their local capability mirror.
- Harness config import/export, migration and CLI login adoption.
- Management MCP surface, the full CLI command family, and the web console
  (the latter was explicitly excluded from the rewrite request).

### Measured comparison (same machine, same fixture shape, raw JSON-RPC)

17 servers × 40 tools, p50 in ms:

| scenario              | TypeScript | Rust |               |
| --------------------- | ---------: | ---: | ------------- |
| full `tools/list`     |      23.77 | 4.11 | ~5.8× faster  |
| full `tools/call`     |       2.53 | 0.57 | ~4.4× faster  |
| compact `tools/list`  |       0.52 | 0.18 | ~2.9× faster  |
| compact `exec`        |       3.59 | 2.65 | ~1.35× faster |
| compact `search find` |       2.75 | 2.80 | parity        |

The Rust benchmark sends raw JSON-RPC rather than using the SDK client's
auto-pagination, so both sides measure one HTTP request and one response.

### Notes

- The performance work on `main` (snapshot/projection/text caches) was committed
  to this branch first so the Rust implementation inherits the same design.
- Wire compatibility was verified by tests for naming, config, encryption and
  the control API shapes; the database schema is statement-for-statement the
  same as the TypeScript server's.
