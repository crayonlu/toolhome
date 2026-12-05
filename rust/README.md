# ToolHome — Rust implementation

This directory is a Rust rewrite of the ToolHome server, living on branch
`rust-rewrite`. The web console is out of scope; the MCP data plane, control
API and hosted CLI plane are implemented against the same wire contract as the
TypeScript server in the repository root.

## Build and run

```bash
cd rust
cargo build --release
TOOLHOME_MASTER_KEY=... TOOLHOME_BOOTSTRAP_CONTROL_KEY=tch_ctl_... \
  ./target/release/toolhome-server serve
```

Requires Rust 1.85+ (developed with 1.100). The same `TOOLHOME_*` environment
variables are accepted with the same defaults.

## Layout

| crate               | responsibility                                               |
| ------------------- | ------------------------------------------------------------ |
| `toolhome-core`     | config, domain models, naming/virtualization, canonical JSON |
| `toolhome-crypto`   | AES-256-GCM secrets, key digests, cursors, sessions          |
| `toolhome-store`    | SQLite schema and repositories                               |
| `toolhome-upstream` | rmcp clients, snapshot discovery                             |
| `toolhome-gateway`  | aggregate/individual MCP endpoints, compact discovery        |
| `toolhome-control`  | axum control API and authentication                          |
| `toolhome-cliplane` | argv allow-list and process execution                        |
| `toolhome-server`   | `toolhome` binary                                            |
| `toolhome-bench`    | end-to-end and Criterion benchmarks                          |

## Verification

```bash
# workspace tests, including the protocol-bridge e2e flows
cargo test --manifest-path rust/Cargo.toml --workspace

# differential parity: both servers on one SQLite snapshot, 53 requests diffed
rust/scripts/differential/run.sh

# throughput benchmark against the gateway
cargo run --release -p toolhome-bench --bin bench-gateway -- --mode full
../scripts/compare.sh
```

`PARITY-REVIEW.md` records the parity verdict, the differential harness method
and the three transport-level deviations; `CHANGELOG.md` records the feature
boundary; `docs/performance.md` in the repository root holds the TypeScript
baseline this work was compared against.

## Deployment

CI builds static `x86_64-unknown-linux-musl` binaries (`toolhome-server`,
`toolhome`, `toolhome-node`) and the image copies them into
`node:24-alpine`, which stays because hosted CLIs need `npx`, `uvx` and
`docker`. The container command is `toolhome-server serve`; the web console is
built from `web/` and served from `TOOLHOME_WEB_DIR` (`/app/web-dist`). The
environment variables, data directory, SQLite schema and `/mcp` endpoints are
the ones the TypeScript server used, so a cutover is a restart against the same
volume. A rollback also has to restore the pre-cutover volume, because the Rust
server migrates the schema and the TypeScript server cannot open it afterwards.

### Production cutover (2026-12-05)

The binaries are built off-box because the production host has no Rust
toolchain: `docker run rust:1-alpine` with `cargo build --release -p
toolhome-server -p toolhome-cli -p toolhome-node`, then copy the three files
into `/opt/mcp-home/build/bin` and `docker build` the image from
`/opt/mcp-home/build` (the Dockerfile chmods them, because a transfer can drop
the executable bit). Rehearse against a copy of the production volume on a
spare port before touching `latest`: `/healthz` must be ok, `/readyz` ready,
and every host-hosted server ready.

Cut over by tagging the new image as `ghcr.io/crayonlu/toolhome:latest` and
running `docker compose up -d --no-build --force-recreate`. The previous image
stays tagged (`rust-0.7.12-pre`, and the TypeScript image as `ts-0.7.12`), and
the pre-cutover volume is at `/opt/mcp-home/pre-rust-cutover.tgz`; a rollback
restores that volume and starts `ts-0.7.12`, because the two schemas are not
interchangeable once the Rust server has written to the volume.

`/readyz` counts every enabled host-hosted server, so a single expired OAuth
credential keeps it `degraded`. When an upstream revokes a grant
(`invalid_grant: OAuth grant revoked`, seen with Notion), no refresh can fix
it: re-authorize that credential (`POST /api/v1/credentials/<id>/authorize`)
and complete the consent page.
