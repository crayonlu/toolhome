# ToolHome performance baseline and first optimization round

Every number here was produced by the harness in `scripts/bench-gateway.ts` on the
same machine, in the same process, with the same fixtures. Nothing is estimated.
Re-run any row with:

```bash
npm run bench -- --mode full --servers 17 --tools 40
npm run bench -- --mode compact --servers 17 --tools 40
npm run bench -- --mode compact --max-concurrency 8 --upstream-delay 200
```

## What is measured, and what is not

- Requests go through `runtime.app.fetch()` — the same Hono app `npm start`
  serves — so the HTTP stack, JSON-RPC dispatch, SQLite and virtualization are
  all included, while TCP and TLS are not. This is what makes runs comparable
  between machines.
- Upstreams are local fixtures answering from the same process. Their cost is
  therefore inside every gateway number, so the harness also measures the
  **direct-to-upstream** call (`upstream tools/list x17 (direct)`) in the same
  run. Gateway overhead is the difference between the two rows; comparing
  absolute numbers across machines without that row is meaningless.
- Fixtures are 17 servers × 40 tools = 680 tools, with realistic descriptions and
  a nested `inputSchema`. A toy three-field tool would understate
  canonicalization, name encoding and serialization.

Hardware: Apple M5, 16 GB, macOS 27.2.1, Node v24.22.3 (the version the image
ships).

Measurement protocol: 30 warm-up iterations, 200 measured iterations per
scenario, p50/p95/p99 reported. The final table is the median of **three
interleaved runs** — baseline and optimized alternate inside one loop, because
the machine drifts by 20–40% between blocks and a sequential A/B would attribute
that drift to the change.

## Root cause

A CPU profile of the mixed workload, before any change:

| self time | function |
| ---: | --- |
| 37.2% | `inst._zod.parse` (zod validation) |
| 15.6% | `parseJson` (`src/storage/sqlite-store.ts`) |
| 5.5% | zod memoizer |
| 3.0% | `getSnapshot` |

`getSnapshot` decoded a capability snapshot from scratch on **every** call: ten
`JSON.parse` calls over the stored columns, a zod parse of the row, and a zod
parse of every surface — with each tool validated **twice**, once from
`tools_json` and again inside `tools_result_json`. A single aggregate
`tools/list` asks for it once per enabled server, and a routed `tools/call` asks
for it more than once (entry lookup, projection check, recording). With a
680-tool catalog that was milliseconds of pure decode per read, repeated dozens
of times per request.

The second finding came from profiling the call path alone: an aggregate
`tools/call` first issues a full upstream `tools/list` to resolve the aggregate
name back to the upstream one. That is a deliberate correctness choice (dynamic
catalogs must not be hidden), so it was left alone — but it means the snapshot
read on that path was paid twice.

## Changes

All five are exact caches or pure-function memos with explicit invalidation;
none changes a wire format, a protocol decision or an error shape.

1. **Decoded snapshot cache** (`src/storage/sqlite-store.ts`). Keyed by server
   id, invalidated in `saveSnapshot`, `deleteSnapshot`, `deleteServer`, on
   transaction rollback, and on close. Values are deep-frozen on insert because
   callers now share one object: an accidental mutation fails loudly instead of
   corrupting later requests.
2. **Tool-name memo** (`src/data-plane/virtualization.ts`). `aggregateToolName`
   is pure per `(slug, name)`; every list and every routed call re-derived it for
   each tool.
3. **Tokenizer memo** (`src/data-plane/tool-catalog.ts`). `find` scores each
   candidate on five fields and tokenizes each field more than once (scoring,
   coverage, phrase match), re-tokenizing identical upstream text thousands of
   times per query. Results are frozen and shared.
4. **Cheap traversal revision** (`src/data-plane/gateway-server.ts`). The
   continuation-cache revision deep-canonicalized every server record and the
   whole projection index on every list request (~0.9 ms). It now concatenates
   `id:updatedAt:snapshotFingerprint` plus the projection rows, which is exactly
   as discriminating — server mutations bump `updatedAt`, refreshes bump the
   fingerprint.
5. **Projection index cache** (`src/storage/sqlite-store.ts`). Replaced two SQL
   queries plus a `Map` build per `apply()` call (once per server per list) with
   a cached index invalidated in the two projection setters. This one is **below
   the noise floor** end to end; it is kept because it removes 17 redundant
   queries per aggregate list, not because it moved the numbers.

## Results

Median of three interleaved runs. `base` = HEAD before this round, `opt` = this
round. All times in ms.

### Full exposure mode (680 tools)

| scenario | base p50 | opt p50 | change | base p95 | opt p95 |
| --- | ---: | ---: | ---: | ---: | ---: |
| upstream tools/list ×17 (direct) | 5.82 | 5.09 | — (fixture baseline) | 12.38 | 11.06 |
| aggregate tools/list | 60.01 | 26.21 | **−56%** | 74.49 | 32.39 |
| per-server tools/list | 2.81 | 1.13 | **−60%** | 4.27 | 1.49 |
| aggregate tools/call | 20.47 | 2.38 | **−88%** | 25.39 | 3.48 |
| tools/call ×8 concurrent | 156.41 | 16.67 | **−89%** | 189.33 | 21.35 |
| control GET /servers | 0.40 | 0.50 | noise | 0.45 | 0.55 |
| control GET /overview | 0.46 | 0.55 | noise | 0.55 | 0.63 |

### Compact exposure mode (production: `TOOLHOME_MCP_TOOL_MODE=compact`)

| scenario | base p50 | opt p50 | change | base p95 | opt p95 |
| --- | ---: | ---: | ---: | ---: | ---: |
| aggregate tools/list (search+exec) | 17.40 | 0.65 | **−96%** | 21.27 | 0.86 |
| per-server tools/list | 4.34 | 1.34 | **−69%** | 6.66 | 2.20 |
| aggregate tools/call (`exec`) | 20.97 | 3.16 | **−85%** | 28.60 | 5.14 |
| compact search `servers` | 47.82 | 1.24 | **−97%** | 58.64 | 1.49 |
| compact search `find` | 71.22 | 3.03 | **−96%** | 84.85 | 4.11 |
| compact search `describe` | 17.37 | 1.12 | **−94%** | 23.46 | 1.36 |
| tools/call ×8 concurrent | 179.29 | 26.73 | **−85%** | 212.96 | 32.51 |

The control-plane rows moved by a fraction of a millisecond in both directions;
they are untouched by this diff and are shown to make the noise floor visible.

Read the deltas as conservative: the fixture baseline row was *slower* during the
optimized runs in two of the three rounds, meaning the machine was under more
load while the optimized variant was being measured.

## What the remaining cost is

`aggregate tools/list` still takes ~26 ms for 680 tools, of which ~5 ms is the
fixture. The rest is validating and canonicalizing 680 tool definitions:
`ListToolsResultSchema.parse` (~2.8 ms measured in isolation), `canonicalize`
(~1.8 ms), the SDK's own request dispatch and serialization, and GC.

That is not an accident of implementation, it is the price of the guarantee that
an aggregate list reflects the upstreams *now*. Removing it means either

- caching the transformed catalog per snapshot revision and serving it while the
  upstream is unreachable — which is what the `stale-servers` path already does,
  but only on failure; or
- comparing a cheap fingerprint of the live list against the snapshot and reusing
  the transformed output when unchanged — the fingerprint itself costs about as
  much as `canonicalize`, so the win is the zod validation only.

Both are product decisions, not micro-optimizations, and neither was made here.

## Finding: the per-server connection ceiling

`maxConcurrency` defaults to **1** per server (`src/domain/models.ts`). Every
call to the same server queues behind a single connection slot. With a 200 ms
upstream and 8 parallel calls from one client:

| maxConcurrency | 8 parallel calls, p50 |
| ---: | ---: |
| 1 (default) | 3326 ms |
| 2 | 1693 ms |
| 4 | 869 ms |
| 8 | 451 ms |

Perfectly linear: the ceiling, not the gateway, is the latency. An agent that
fans out to one server pays `N × upstream latency` instead of `upstream latency`.

This was left as configuration rather than changed in code: raising the default
would also raise it for stdio servers, which are not required to handle
concurrent requests, and that is a behavioural change users did not ask for. The
data says the knob is worth exposing in the console and documenting for remote
servers.

## Reproducing the A/B

`git stash push src/` then run the harness, `git stash pop`, run again,
alternating three times. Raw JSON per run is written to `bench-results/`
(gitignored).
