# ToolHome

> **🌐 Language: English · [中文](README.zh.md)**

[![ToolHome on Glama](https://glama.ai/mcp/servers/crayonlu/toolhome/badges/score.svg)](https://glama.ai/mcp/servers/crayonlu/toolhome)

ToolHome is a single-user, self-hosted control plane for MCP servers and Hosted CLIs. Manage upstream MCP capabilities, platform CLIs such as Azure `az`, GitHub `gh`, and Tailscale, and their encrypted credentials in one place.

It exposes two data planes:

- **MCP**: `POST /mcp` aggregates enabled servers; `POST /mcp/{server_slug}` preserves one server's original names and extensions.
- **Hosted CLI**: `POST /cli/{slug}/exec` runs an allow-listed argv array on the ToolHome host or in a pinned sibling container and streams NDJSON stdout/stderr/exit frames. `GET /cli/{slug}/status` runs the declared status probe.

ToolHome does not write harness-specific adapters for Claude Code, Codex, Cursor, or anything else. MCP clients use standard Streamable HTTP with Bearer auth; management and Hosted CLI operations use Control Keys.

## For AI Agents

Install the ToolHome skill to teach your agent how to deploy and manage ToolHome:

```bash
npx skills add crayonlu/toolhome -g -y
```

This gives the agent knowledge of all CLI commands, OAuth flows, Market installation, troubleshooting, and deployment patterns. The agent will know when and how to use ToolHome without manual instructions.

## Explore tools on Glama

Browse ToolHome's tool catalog and quality score on [Glama](https://glama.ai/mcp/servers/crayonlu/toolhome), and try the tools online with MCP Inspector.

## Web Console

The web console mirrors the full CLI surface: server and credential management, OAuth authorization, one-click Market installs, tool call observability, diagnostics, events, config export/import — with Chinese/English UI and mobile support.

<div style="display: flex; flex-wrap: wrap; gap: 8px;">
  <img src="docs/screenshots/en/dashboard.png" width="49%" alt="Dashboard">
  <img src="docs/screenshots/en/servers.png" width="49%" alt="Servers">
  <img src="docs/screenshots/en/calls.png" width="49%" alt="Calls">
  <img src="docs/screenshots/en/credentials.png" width="49%" alt="Credentials">
  <img src="docs/screenshots/en/market.png" width="49%" alt="Market">
  <img src="docs/screenshots/en/settings.png" width="49%" alt="Settings">
</div>

Mobile:

<div style="display: flex; gap: 8px;">
  <img src="docs/screenshots/en/market-mobile.png" width="49%" alt="Market mobile">
  <img src="docs/screenshots/en/dashboard-mobile.png" width="49%" alt="Dashboard mobile">
</div>

## Project Scope

ToolHome has two first-class planes:

- **MCP**: Remote-native servers use Streamable HTTP; Home-hosted servers use stdio on the ToolHome host; Node-hosted servers use stdio on a client machine, for capabilities that only exist there such as a local Chrome or a local Ghidra bridge. `toolhome mcp launch <slug>` runs one, and any MCP client reaches it with a single command line.
- **Hosted CLI**: platform CLIs represent an external service or control plane, for example Azure `az`, GitHub `gh`, and Tailscale. They are invoked with complete argv, stdin, timeout and output limits, allow/deny rules, and NDJSON output frames. Package managers and developer tools such as `npm`, `go`, `cargo`, `uv`, `pipx`, `docker`, and `cursor` are installer/runtime details, not Hosted CLI products.

Server placement is recorded in ToolHome rather than in each harness config, so a machine's local servers are defined once and reused by every client. A node-hosted server still runs with the user's own privileges on its machine, and it is unavailable while the ToolHome server is unreachable. The first release explicitly excludes multi-tenancy, profiles, workspaces, and project management.

## Protocol Capabilities

The per-server entry proxies losslessly; the aggregate virtualizes conflicting names while keeping everything routable:

- Tools, Prompts, Resources, Resource Templates, Completion
- Resource subscriptions and list-changed notifications
- Sampling, Roots, Elicitation, and 2026 MRTR `input_required`
- Final Tasks extension: `tasks/get`, `tasks/update`, `tasks/cancel`, task-ID virtualization, and `Mcp-Name` binding
- MCP Apps: `ui://` URIs are preserved on the aggregate; original App semantics on per-server entries
- Logging, Progress, cancellation, and custom extension methods
- Automatic 2026-07-28 / 2025-era negotiation, with remote SSE available as an explicit fallback

Downstream 2026 requests stay stateless; 2025-era clients use a persistent session bound to the authenticated principal, preserving initialize capability declarations and bidirectional request semantics. Parts of the Final Tasks extension not yet registered by SDK 2.0 are filled in by an isolated compatibility layer that still speaks the official `tasks/*` wire contract.

Aggregate capability lists serve an upstream from its last known good snapshot when its live list fails, so a transient upstream failure never changes the catalog between pages and client continuation cursors stay valid. Those upstreams are named in `_meta["toolhome/stale-servers"]`; a live list result always wins over the snapshot. An upstream that has never listed the surface and cannot list it now is reported in `_meta["toolhome/failed-servers"]`, and when no upstream can supply any list data the list returns a protocol error. Cancelling a client request preserves upstream runtime status. Individual endpoints report their own upstream errors.

Aggregated tool names use `{server_slug}_{encoded_upstream_name}`. UTF-8 bytes outside ASCII letters and digits are encoded as `-hh` (hex), so `github.search_code` becomes `github_search-5fcode`. Long names are shortened with a stable hash. Prompts retain `{server_slug}.{upstream_name}`. Unknown extension methods use `toolhome/{server_slug}/{upstream_method}` on the aggregate and pass through untouched on per-server entries. MCP Apps that use original tool names are routed by App resource context or globally unique names; use a per-server entry when names collide.

When a modern harness calls a legacy upstream, ToolHome suspends push-style Elicitation, Sampling, and Roots in Tool, Prompt, and Resource Read calls, converts them to modern `input_required` multi-turn interactions, then resumes the same upstream request. Legacy extensions that issue private server-to-client requests inside a custom method have no standard representation in the closed MRTR type set; use a legacy harness or upgrade the upstream protocol for those.

See [architecture](docs/architecture.md) and [protocol compatibility](docs/protocol-compatibility.md) for details.

## Quick Start

Requires Node.js 24 or newer.

```bash
npm install
cp .env.example .env
```

Generate two independent random values for `TOOLHOME_MASTER_KEY` and the first-boot `TOOLHOME_BOOTSTRAP_CONTROL_KEY`. Both must be at least 32 characters and must differ.

```bash
npm run build
set -a
source .env
set +a
npm start
```

Open `TOOLHOME_PUBLIC_URL` and sign in to the web console with the bootstrap Control API Key. Once you create a new Control Key, you can revoke the bootstrap key.

For development, run the server and web separately:

```bash
npm run dev
npm run dev:web
```

Vite proxies `/api` requests to `http://127.0.0.1:3344`.

## Docker

```bash
export TOOLHOME_MASTER_KEY="$(openssl rand -base64 48)"
export TOOLHOME_BOOTSTRAP_CONTROL_KEY="tch_ctl_$(openssl rand -base64 32 | tr '+/' '-_' | tr -d '=')"
export TOOLHOME_PUBLIC_URL="https://tool.cyni.top"
export TOOLHOME_ALLOWED_HOSTS="tool.cyni.top"
docker compose up -d --build
```

Put an HTTPS reverse proxy in front of ToolHome in production. OAuth callbacks, URL-based Client IDs, and remote harness connections should all use a stable HTTPS `TOOLHOME_PUBLIC_URL`. The value must be a canonical origin — no path, query, fragment, username, or password. Data lives in `/data/toolhome.sqlite` (SQLite, WAL mode).

Market installers are hidden behind curated capability entries. The catalog can use npm, Go, GitHub Release archives, uvx, or Docker recipes; the product surface remains MCP servers and Hosted platform CLIs. Uvx entries execute the installed binary from the persistent ToolHome tool directory instead of resolving the package again on every refresh. Docker-backed entries require the Docker socket mount shown in `docker-compose.yml`. Hosted CLI state directories are explicit named volumes, never implicit mounts of a user's local credential directory.

## CI/CD

GitHub Actions (`.github/workflows/ci.yml`) runs on every push to main or tag:

1. **test**: server check + test, web typecheck + test
2. **docker**: build dists -> `docker build` -> push `ghcr.io/crayonlu/toolhome:latest` (tags also get `:v*`)
3. **deploy**: SSH to server `docker compose pull && up -d`

Deployment requires three GitHub Secrets: `DEPLOY_HOST`, `DEPLOY_USER`, `DEPLOY_KEY` (SSH private key). The GHCR package must be set to Public (after first push, in Package Settings).

## Market

The Market ships curated MCP servers and Hosted platform CLIs. Installing an entry creates the encrypted Credential and the corresponding Server or CLI record:

```bash
npm run cli -- market list
npm run cli -- market install resend --set RESEND_API_KEY=re_xxx
npm run cli -- market install gh-cli --set GH_TOKEN=ghp_xxx
npm run cli -- market uninstall gh-cli
```

- MCP entries may be remote, npm-backed, uvx-backed, or Docker-backed.
- Hosted CLI entries include Azure `az`, GitHub `gh`, and Tailscale. They pin the platform artifact, define allowed argv, and declare how stored credential material reaches the CLI.
- A CLI can use a bearer token (`GH_TOKEN`), selected Env Credential variables (Azure service principal), or an OAuth access token after the shared MCP authorization flow completes.
- The web console's Market page offers the same flow graphically. MCP/CLI is a plane switch: only entries and records from the selected plane are shown.

## Connecting a Harness

First create an MCP Access API Key from the console or CLI. The generic aggregate configuration is:

```json
{
  "url": "https://tool.cyni.top/mcp",
  "headers": {
    "Authorization": "Bearer tch_mcp_..."
  }
}
```

For a single GitHub server only:

```json
{
  "url": "https://tool.cyni.top/mcp/github",
  "headers": {
    "Authorization": "Bearer tch_mcp_..."
  }
}
```

Access Keys only call the MCP data plane; they cannot read server or credential configuration. Control Keys only call the control plane and cannot be used as an MCP identity.

The data plane also implements OAuth 2.1: a harness can discover the authorization server via RFC 9728 metadata and use Authorization Code + PKCE to obtain an access token bound to a specific MCP endpoint.

Downstream Dynamic Client Registration returns a stateless Client ID signed with the master key — no in-process registry, valid across restarts with the same key. HTTPS URL-based Client Metadata is also supported, with limits on response size, redirects, and non-public targets.

Market versions are pinned in the catalog. `toolhome market updates` reports installed-versus-catalog changes in `updateAvailable`, and separately reports registry versions and `upstreamVersionDiffers` when the upstream supports them. A difference does not automatically change the catalog pin or install anything. `toolhome market registry <query>` (and `GET /api/v1/market/registry`) previews the official MCP Registry read-only: the registry's own name, description, version and transport are preserved verbatim, absent or contradictory fields are reported as explicit uncertainties instead of guessed values, and nothing is installed or written. The `Market upstream versions` GitHub Actions workflow checks pinned npm and PyPI catalog entries daily and stores a report; remote services and other installer types are marked unsupported. Registry errors remain visible as errors.

### Grok Build: `toolhome-status` plugin

Grok lists only the two aggregate endpoints (`toolhome`, `toolhome-local`), so the health of the servers behind them is not visible. The plugin in [`plugins/toolhome-status`](plugins/toolhome-status) adds:

- a status-line row such as `ToolHome │ upstream 17/18 │ local 6/7 │ cloudflare:unreachable`, refreshed every 120 seconds;
- a `SessionStart` hook that adds a `systemMessage` only when something is not `ready`.

Install it and enable the row — the status line can only be set in your own config:

```bash
cp -R plugins/toolhome-status ~/.grok/plugins/
grok plugin validate ~/.grok/plugins/toolhome-status
```

```toml
# ~/.grok/config.toml
[plugins]
enabled = ["toolhome-status"]

[ui.status_line]
type = "command"
command = "~/.grok/plugins/toolhome-status/scripts/toolhome-status.mjs"
refresh_interval = 120
```

The script reads the control API through the `toolhome` CLI (`server list` for the host plane, `node status` for this machine), caches results for 20 seconds, and needs Node.js plus a saved CLI login. Restart Grok after editing the config; the status line is read at startup.

### pi-go: `toolhome-status` plugin

pi-go reads the same plugin layout automatically from `~/.pi-go/plugins/<name>/`:
`plugin.json` plus optional `rules/*.md`, `skills/`, and `hooks/hooks.json`.
No config edit is required.

```bash
cp -R plugins/toolhome-status ~/.pi-go/plugins/
# or: ./scripts/install-pi-go-plugin.sh
```

pi-go loads `rules/toolhome-tools.md` into every system prompt and wires the
plugin's `SessionStart` hook (`$GROK_PLUGIN_ROOT` is resolved to the plugin
directory). The `ui.status_line` command has no pi-go equivalent and is
ignored. Restart pi-go after install.

## Tool Exposure Modes

The aggregate `POST /mcp` endpoint supports two exposure modes. `full` is the default and lists every enabled server's tools directly. `compact` is opt-in and exposes exactly two tools:

- `search` — `action: "servers"` lists the usable server catalog, `action: "find"` ranks tools for a task, and `action: "describe"` returns a selected tool's complete input schema.
- `exec` — runs one exact tool returned by `search`, validating that tool's current contract before a fresh call.

Enable it per entry, not globally:

- Host: `TOOLHOME_MCP_TOOL_MODE=compact`.
- Local node: `toolhome mcp stdio --tool-mode compact`.

Discovery reads only definitions already stored on the entry: `search` makes no upstream request and spawns no process. Execution connects only to the selected server. After changing the mode, reconnect the client because many clients cache `tools/list`. Individual `/mcp/{server_slug}` endpoints and `full` behavior are unchanged.

**Response budgets and compatibility.** Complete MCP directory and candidate-summary results are limited to 8 KiB; complete definitions are limited to 16 KiB. Definitions include the argument contract and required upstream instructions. Oversized definitions return `definition_too_large` with full/individual-endpoint guidance; execution enforces the same limit. Business results preserve upstream content. Servers with MCP Apps use individual endpoints; Task-required tools and incompatible Task requests receive guidance before side effects. After `definition_changed`, describe the tool and explicitly invoke exec again. `may_have_run` means an earlier invocation may have produced effects, so check its state first. Modern upstreams own their suspended state; the current protocol has no generic suspended-invocation termination method.

**First-use discovery.** `search` is the only entry point: `action=servers` lists usable servers, `action=find` ranks tools for an English task query, and `action=describe` returns one tool's complete `inputSchema`. Execute the returned identifier with `exec`; discovery identifiers are not callable tool names on the aggregate endpoint. Passing `server=<slug>` narrows `find` to one provider, and a query that starts with a hosted provider slug is scoped to it the same way. A query that names a provider absent from the catalog returns zero matches with `unsupportedProvider` plus the `availableServers` list instead of unrelated tools; a hosted provider with no matching tool returns `scopedServer` rather than another server's tool. An unknown `server` value fails with `unknown_server` and the current server slugs. A near-miss argument (missing `query`, `find` `limit` above 10, unsupported `server`) returns `invalid_arguments` naming the action-specific requirement and valid range, so one corrected call recovers.

**Retrieval scope.** The first version uses local lexical ranking. Chinese-only tasks commonly need English tool or task keywords; native Chinese semantic retrieval remains a limitation. Fixed definitions reduce initial tool schemas. Complete task cost includes discovery rounds, complete contracts and business outputs, and should be measured for the actual client.

**Discovery latency.** Aggregate continuation pages reuse the successful live list from the first page for up to 30 seconds, scoped to the caller, client capabilities and request parameters. New traversals still read upstream lists; catalog/projection changes invalidate reuse, and partial failures are retried. The local stdio entry serves ordinary discovery from the owning node's persisted capability mirror without spawning children. Run `toolhome node status --check` to refresh that mirror after changing a local tool installation; tool calls still connect and validate the live upstream contract. Clients advertising additional capabilities retain live discovery.

**Stable definitions.** Aggregate `tools/list` emits canonical object key order while preserving array order, so a catalog that only reorders equivalent upstream schema objects serializes to identical bytes. A client that places tool definitions at the front of a model request keeps a reusable prefix across such refreshes; a real definition change still changes the bytes. The per-server endpoint keeps upstream key order unchanged.

**Local scope.** Node-placed servers still run only on their owning machine, and the local compact catalog covers only servers placed on that node. At startup the local entry mirrors the control plane's tool visibility; if a server's projection cannot be read it stays out of the compact catalog (fail closed) until the next start or explicit refresh. Changing visibility on the control plane requires the local entry to reconnect before it takes effect.

**Node label.** `toolhome mcp stdio` binds its local mirror to the node label from `--node` or `nodeId` in the CLI config, falling back to the hostname. Keep that label stable: `auth login` preserves it, and a mirror opened under a different label reports the label it belongs to instead of failing with a bare key error.

**Roll back to full.** Set `TOOLHOME_MCP_TOOL_MODE=full` (or remove it) on the host, or drop `--tool-mode` from `toolhome mcp stdio`, then reconnect the client. No data migration is needed: full mode clears any compact-mirrored visibility rows so every enabled tool is exposed again.

**Keep one discovery layer.** Do not nest ToolHome compact behind an upstream that already performs its own search/exec or Code Mode. Pick either ToolHome `full`/individual endpoints or the upstream's full tool list. For Cloudflare API MCP, opt out explicitly yourself with its documented `?codemode=false` URL; ToolHome never rewrites upstream URLs or query parameters, and `truncateToolResult` is a separate switch that is never changed for you.

## Upstream Authentication

Remote-native servers support:

- Bearer token
- API key header
- Multiple custom headers
- OAuth 2.1 / OIDC

OAuth/OIDC uses the official MCP TypeScript SDK auth orchestrator, covering RFC 9728 discovery, Authorization Server/OIDC metadata, PKCE, RFC 9207 issuer validation, CIMD, DCR, refresh, and RFC 8707 resource indicators. An OAuth Credential is bound 1:1 to a Remote Server, preventing token reuse across resources or issuers.

> If an upstream authorization server advertises URL-based Client Metadata support but cannot fetch it from a proxied origin (for example Cloudflare-hosted MCP), set `TOOLHOME_OAUTH_URL_CLIENT_ID=false` to force Dynamic Client Registration.

Home-hosted servers use an Environment Credential or the transport's own `env`.

Put secrets in Credentials, not in Remote URL query strings or stdio arguments — the latter are structural configuration and cannot be reliably redacted.

## CLI

After building, run `toolhome`; from source, use `npm run cli --`.

```bash
export TOOLHOME_URL="https://tool.cyni.top"
export TOOLHOME_CONTROL_KEY="tch_ctl_<your-control-key>"
# Optional: override the default ~/.config/toolhome/config.json path
export TOOLHOME_CONFIG="$HOME/.config/toolhome/config.json"
npm run cli -- auth login

npm run cli -- server list
npm run cli -- server add ./server.json
npm run cli -- cli list
npm run cli -- cli status az
npm run cli -- cli exec az -- account show
npm run cli -- cli exec gh --stdin-file ./input.txt -- issue list
npm run cli -- credential authorize cloudflare
npm run cli -- access-key create laptop
npm run cli -- endpoint aggregate
npm run cli -- doctor
```

`cli exec` sends an argv array to the hosted CLI and streams stdout/stderr without invoking a shell. Put `--` before CLI arguments that start with `-`; `--stdin` and `--stdin-file` feed remote stdin, and `--output json` emits one JSON object per frame plus the final exit outcome:

```bash
npm run cli -- cli exec az --timeout 30000 -- account show --subscription "$SUBSCRIPTION_ID"
npm run cli -- cli exec gh --stdin-file ./issue.md -- issue create --title "Bug" --body-file -
npm run cli --output json -- cli exec host-shell -- -c 'printf hello'
```

The CLI command family also supports `cli get`, `cli add`, `cli update`, `cli delete`, `cli enable`, and `cli disable`. `cli exec` returns exit status 0 only when the hosted process reports `result: "ok"`; SIGINT/SIGTERM abort the HTTP stream and the remote process.

`credential authorize <name>` resolves by credential name (or id), opens the browser, and waits until authorization succeeds, fails, or times out:

```bash
npm run cli -- credential authorize notion --server notion   # explicit server (auto-resolved if omitted)
npm run cli -- credential authorize notion --force            # clear the old client and re-authorize
npm run cli -- credential authorize notion --no-open          # don't open the browser
npm run cli -- credential authorize notion --no-wait          # print the URL and exit
npm run cli -- credential authorize notion --timeout 300      # wait time in seconds (default 600)
```

The CLI exposes a command for every Control API capability plus a general escape hatch:

```bash
npm run cli -- api GET /api/v1/openapi.json
```

Config export is redacted and reviewable by default, and cannot be used to restore. Credential payloads, static HTTP header values, and stdio transport env values are hidden. When secrets are explicitly included, the CLI writes the file with `0600` permissions; import rebuilds credentials, remaps related IDs, and rolls back atomically in a single SQLite transaction if any step fails.

```bash
npm run cli -- config export backup.json --include-secrets
npm run cli -- config import backup.json
```

Backups contain plaintext secrets and deserve the same protection as the master key. `--include-secrets` requires an explicit output file to avoid leaking secrets into terminal logs, and the CLI forces `0600` after writing. Omit it for routine review.

An export covers both planes — MCP servers with their placement, hosted CLIs with their runtime and allow-list, encrypted credentials, and Market provenance. `config import --mode merge` makes a restore idempotent: credentials are reused by name, records the target already holds are skipped, and `--upsert` updates them field by field. `--dry-run` shows the same per-item report without writing, and `create` (the default) still aborts on a conflict and names every clash.

## Migration

`toolhome migrate` copies an instance into another one — handy when a laptop instance graduates to a cloud host:

```bash
npm run cli -- migrate --to https://cloud.example.com --to-key "$TOOLHOME_CONTROL_KEY" --dry-run
npm run cli -- migrate --to https://cloud.example.com --to-key "$TOOLHOME_CONTROL_KEY" \
  --with-state --issue-access-key cloud
```

The order is deliberate. Market entries are reinstalled on the target first, at their pinned versions, with values harvested from the exported credentials, so the target keeps its own installation records and version tracking. The configuration import then runs in merge mode and leaves what the Market provisioned alone.

Two things cannot cross on their own, and the command reports both rather than pretending otherwise:

- **Access keys** are stored as digests only. Re-issue one on the target (`--issue-access-key <name>` does it and prints the harness snippet).
- **Hosted CLI logins** live in each product's own place — `gh` in the macOS keychain, `az` in a token cache inside its state volume. `--with-state` moves the volumes; `toolhome cli adopt <slug>` extracts a local login with the CLI's own command and writes it into the target's volume. `toolhome cli sync` walks every installed entry.

Binaries are not part of a migration and do not need to be: a macOS `gh` is a Mach-O binary while the gateway runs Alpine Linux, so the target rebuilds its own pinned artifact from the catalog. Per-entry outcomes are one of `adopted`, `already-authenticated`, `credential-only` (values travel with the export), `manual` (the entry names the command to run on the target), or `failed`.

### From local harness configs

`toolhome harness import` reads the MCP servers a harness already has and puts them on this instance in one step — no pasting JSON by hand:

```bash
toolhome harness list                                  # known harnesses, and which files exist here
toolhome harness import --harness grok --preview       # what would be created, secrets masked
toolhome harness import --harness grok --harness cursor \
  --node R9000P --issue-access-key laptop --write-back
```

It reads JSON (`mcpServers`, and VS Code's `servers`) and TOML (`[mcp_servers.*]`, as Grok Build and Codex write it) through one generic reader; a harness is a row in a location table, not an adapter. `--node <label>` places stdio entries on your machine instead of the gateway host, which is what local-capability servers (a local Chrome, a local Ghidra) need. Entries that already reach ToolHome — `toolhome mcp stdio`, `mcp launch <slug>`, a URL carrying a `tch_mcp_` key, or the target's own origin — are reported as gateways and left out, so the gateway never wraps itself (`--include-gateways` imports another instance's endpoint on purpose; this instance's own endpoint is always left out).

`--write-back` replaces the migrated entries in each file with a single `/mcp` entry (a `.bak-<timestamp>` copy is kept), so the next harness start talks to the instance directly. The report names any remote entry that still needs `credential authorize`, the servers the host could not connect to, and prints the exact snippet for JSON and TOML harnesses.

## Configuration

| Environment variable             | Description                                                                   | Default                 |
| -------------------------------- | ----------------------------------------------------------------------------- | ----------------------- |
| `TOOLHOME_HOST`                  | Listen address                                                                | `127.0.0.1`             |
| `TOOLHOME_PORT`                  | Listen port                                                                   | `3344`                  |
| `TOOLHOME_PUBLIC_URL`            | Externally reachable canonical origin (production: `https://tool.cyni.top`) | `http://127.0.0.1:3344` |
| `TOOLHOME_DATA_DIR`              | SQLite and runtime data directory                                             | `./data`                |
| `TOOLHOME_MASTER_KEY`            | Root key for secret encryption/signing/digests                                | required                |
| `TOOLHOME_BOOTSTRAP_CONTROL_KEY` | Control Key written on first database boot                                    | required on first boot  |
| `TOOLHOME_ALLOWED_HOSTS`         | Allowed Hosts, comma-separated                                                | Public URL hostname     |
| `TOOLHOME_LOG_LEVEL`             | `debug`, `info`, `warn`, `error`                                              | `info`                  |
| `TOOLHOME_WEB_DIR`               | Web console static files directory                                            | disabled                |
| `TOOLHOME_MARKET_DIR`            | Market npm install directory                                                  | `<dataDir>/market`      |
| `TOOLHOME_OAUTH_URL_CLIENT_ID`   | Enable URL-based Client Metadata                                              | `true`                  |
| `TOOLHOME_MCP_TOOL_MODE`         | Aggregate `/mcp` tool exposure: `full` or `compact`                           | `full`                  |

## Security Model

- Upstream secrets are AES-256-GCM encrypted before being written to SQLite.
- The database stores an encrypted master-key check; booting with the wrong master key fails immediately instead of silently locking existing API keys.
- API Keys are stored only as HMAC digests; the full secret is returned once at creation.
- Control and MCP Access Keys use distinct prefixes and validation domains.
- The web console exchanges the Control Key for a short-lived, HttpOnly, SameSite=Strict session cookie.
- Downstream OAuth tokens have exact endpoint audiences; an aggregate token cannot call per-server endpoints and vice versa.
- OAuth callbacks validate state, PKCE, issuer, and discovery state.
- URL-based client metadata rejects private-network and insecure targets and pins validated public-resolved addresses for HTTPS fetches, reducing SSRF and DNS-rebinding risk.
- Downstream DCR Client IDs are signed with the master key, verifiable across restarts, and never stored in the database.
- Diagnostic events keep the last ~10,000 entries; Home-hosted stderr is redacted against transport env and Environment Credential values before entering the event stream.

Back up the database and `TOOLHOME_MASTER_KEY`, or keep a tightly protected `--include-secrets` config export. Losing the master key makes encrypted credentials in the original database unrecoverable.

## Engineering Commands

```bash
npm run check
npm run format:check
npm run build
npm run test
npm run test:real
```

`npm run test:real` prefers to launch the built ToolHome process and connects Home-hosted stdio and Remote-native HTTP fixtures. It uses the official MCP Client to verify aggregate/per-server entries, modern/legacy harnesses, Progress, cancellation, list-changed, MRTR, Tasks, and auth boundaries; it falls back to source entry points when no build artifact exists, which is handy for local debugging.

`/healthz` reports process liveness only; `/readyz` returns `503` while runtime state is unavailable.

## License

[MIT](LICENSE)
