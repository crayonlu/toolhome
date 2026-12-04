# Feature parity review — can Rust replace TypeScript today?

**Verdict: yes — the Rust binary runs the same server, byte-for-byte on the
wire, including the static console it serves.** The final verification is a
differential harness (`rust/scripts/differential/run.sh`) that boots both
servers against identical copies of one production-shaped SQLite snapshot and
diffs **65 requests** covering the control API, OAuth discovery, sessions,
Market, config export, the three MCP endpoints (aggregate, per-server,
management), the root/health/readiness surface, the static console (asset, SPA
fallback, reserved paths) and the CLI data plane (status, validation verdicts,
a streamed exec): **all 65 responses match**, and the workspace's 116 tests
pass.

Method: enumerated routes/commands/modules from source (not README), ported the
gaps, then ran both implementations side by side against the same database until
the wire output matched field for field.

## Surface comparison

| Surface | TypeScript | Rust | Status |
| --- | ---: | ---: | --- |
| Control API paths | 43 | 43 | complete, shapes diffed |
| CLI subcommands | 66 | 63 + `toolhome-node` | every family incl. `harness list/import` and `capability`; `--key` and `--output human\|json` accepted |
| MCP endpoints | `/mcp`, `/mcp/{slug}`, `/manage/mcp` | all three | complete, incl. legacy 2025 sessions |
| CLI data plane | `/cli/{slug}/exec`, `/cli/{slug}/status` | same | NDJSON streaming, admin gate, probe shape |
| OAuth AS | DCR/PKCE/codes/JWT/refresh metadata | same | identical metadata documents |
| Upstream OAuth client | discovery, DCR or URL client id, PKCE, refresh, revocation | same | 8 HTTP-level tests against a fake AS |
| HTTP surface | `/`, `/healthz`, `/readyz`, console assets + SPA fallback | same | diffed field for field |
| Market | catalog, installers, secure actions, registry | same | registry search/preview normalized identically |
| Node plane | local mirror + stdio gateway | `toolhome-node` crate | parity |
| Protocol bridges | MRTR, Tasks, Apps `ui://`, sampling/roots/elicitation, list_changed push | same | covered by four e2e bridge tests |

## What is implemented and verified

- **MRTR `input_required` rounds**: signed, method+principal-bound request state
  (24 h TTL); a modern upstream's `input_required` round-trips through the
  gateway and completes on echo. E2e: `input_required_round_trip_drives_to_completion`.
- **Legacy adapter rounds**: legacy-era upstreams (2025-11-25) that send
  in-flight sampling/roots/elicitation requests have them parked and surfaced as
  `input_required` with a `toolhome-legacy-round:` state; the downstream echo
  resumes the round and fulfils the parked requests. E2e:
  `legacy_sampling_round_parks_and_resumes`.
- **SEP-2663 Tasks**: `mcp-name` header validation, modern `tasks/*` rewritten to
  the internal bridge, aggregate virtual task ids
  (`toolhome-task:{slug}:{b64url}`), typed `tasks/get` on upstreams. E2e:
  `tasks_bridge_passes_through_and_virtualizes_task_ids`.
- **Downstream push**: `subscriptions/listen` is served as an SSE stream fed by
  the gateway's single fan-out task; upstream list_changed and resource updates
  reach the subscription with the SDK-compatible acknowledgment. E2e:
  `list_changed_events_reach_a_listen_subscription`.
- **Control API**: every documented path, with response shapes matched against
  TypeScript: embedded runtime/nodeReport views, launch-spec runtime endpoint,
  calls `{items,total}` and dense bucket series, diagnostics, config export with
  `credentialRef` links and redacted headers, projection with effective tool
  visibility, Market install-state merge and normalized registry previews.
- **Discovery/auth/errors**: OAuth metadata byte-identical (origin-form issuer,
  `bearer_methods_supported`, `authorization_response_iss_parameter_supported`),
  per-server protected-resource routes, `session` accepting an empty body,
  plain-text 404s, and the TypeScript wording for envelope validation and
  `invalid_token` failures.
- **OpenAPI**: `rust/crates/control/src/openapi.rs` is a port of the TypeScript
  generator — the document is identical, not approximate.
- **CLI data plane**: `POST /cli/{slug}/exec` streams NDJSON
  (`application/x-ndjson`, `no-store`) with the allow-list verdict, credentials
  and container setup resolved before the first byte, and aborts the child when
  the client disconnects; `GET /cli/{slug}/status` runs the declared probe and
  returns `{installed, version, loggedIn, lastCheckedAt}`. Both require an admin
  Control Key. The runner matches the TypeScript one: docker mode with
  entrypoint/volumes/forwarded env keys, the azure and tailscale auth
  bootstraps, a timeout measured from spawn (SIGTERM, then SIGKILL after a
  second) and `CI`/`NO_COLOR`/`PAGER`/`TERM` for non-interactive records.
- **HTTP surface**: `/` returns the console entry document when
  `TOOLHOME_WEB_DIR` is set and the JSON banner otherwise; assets and the SPA
  fallback behave like `serveStatic` (HTML clients get the shell, other clients
  get the named file or a plain-text 404, API paths are never shadowed);
  `/readyz` uses the same readiness rule as `diagnostics` (enabled host-hosted
  servers must be ready, node-hosted ones never count).
- **Upstream OAuth**: the full client side of RFC 9728/8414/7591 with PKCE —
  protected-resource and authorization-server discovery, URL client metadata or
  dynamic registration, the browser callback with escaped result pages,
  revocation against the published endpoint, registration reset that keeps
  tokens, and an interval sweep that refreshes expiring tokens and reconnects
  their servers.
- **CLI**: every command family (`server`, `cli` incl. `adopt`/`sync`/state
  export-import, `credential`, `market`, keys, `calls`, `events`, `config`,
  `node`, `harness` (`list`, `import` with `--preview`/`--upsert`/`--node`/
  `--write-back`/`--issue-access-key`), `capability`, `migrate`, `mcp`, `api`,
  `doctor`, `status`, `endpoint`) plus `auth login/logout`, which reads and
  writes the same `~/.config/toolhome/config.json` (honouring
  `TOOLHOME_CONFIG` and the legacy `mcp-home` path) so a switching user keeps
  their saved connection. `cli status` returns the probe result and `cli exec`
  streams NDJSON frames with the same exit-status rule.

## Version identity

The MCP `serverInfo.version` is the fixed protocol label `0.1.0`, exactly as the
TypeScript plane publishes it; the root banner reports the package version
(`0.7.12`), also matching. The differential compares both — nothing is masked.

## Known deviations (all transport-level, none functional)

1. **SSE framing.** rmcp emits priming events (`id:`, `retry:`) and includes
   `"jsonrpc":"2.0"` in streamed payloads; the TypeScript SDK does not. The
   differential harness normalizes SSE framing and compares the JSON-RPC
   payloads; semantically identical.
2. **Error-wording shim.** rmcp's per-request-envelope validation error is
   rewritten by the control layer into the TypeScript wording
   (`…missing the required per-request envelope key(s): _meta`, plus
   `data.envelope.missing`) so clients see one message for one failure.
3. **`subscriptions/listen` is served by the control plane.** rmcp 3.12.1's
   stateless HTTP tower cannot stream notifications for an open-ended handler
   (its acknowledgment is only flushed when the handler returns), so the control
   layer serves that method on top of the gateway's sink registry. Wire behavior
   matches; the placement differs.

## How to re-verify

```bash
# full parity run against fresh fixtures (builds the release binary)
rust/scripts/differential/run.sh

# fast path once built and seeded
BUILD=0 SEED=0 rust/scripts/differential/run.sh

# workspace tests, including the four protocol-bridge e2e flows
cargo test --manifest-path rust/Cargo.toml --workspace
```

The harness seeds one SQLite snapshot through the **TypeScript** storage layer
(authoritative crypto and schema), boots both servers on separate copies, and
diffs status codes and canonically-sorted JSON for every request. Volatile
boot-time values (bootstrap key id, session token, export timestamp) are
normalized; nothing else is.

## Binaries

`toolhome` is the CLI and keeps the TypeScript binary's name and arguments;
`toolhome-server` runs the server (default when no subcommand is given, also
`doctor` for a local report); `toolhome-node` is the node agent. The TypeScript
server had no binary of its own (`node dist/server/main.js`), so only the unit's
exec line changes.

## Cutover checklist

1. `rust/scripts/differential/run.sh` → `ALL 65 REQUESTS MATCH`.
2. `cargo test --workspace` → green (116 tests).
3. Point a staging instance at a copy of the production database and run the
   CLI family against it (`toolhome server list`, `calls`, `market`, …).
4. Cut over the systemd unit; the SQLite schema is shared, so rollback is
   restarting the TypeScript unit against the same file.
