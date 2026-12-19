# ToolHome — how to discover and use its capabilities

ToolHome is this environment's MCP gateway and hosted-CLI plane. Check it before assuming a capability is missing or building your own integration.

## Entry points

- `toolhome` — upstream MCP aggregate (compact mode: only `search` and `exec`). Use it for remote and home servers.
- `toolhome-local` — node MCP on this machine (compact mode: only `search` and `exec`). Use it whenever the task must see local files, a browser, a GUI app, or local hardware.
- `toolhome cli` — hosted CLI plane (not MCP). Discover slugs with `toolhome cli list`, then run `toolhome cli exec <slug> -- <argv>`.

## Compact vs full/flat mode

- **Compact mode** is the default on both MCP entry points. It exposes exactly two tools: `search` and `exec`. Prefer it: the tool surface stays tiny and stable.
- **Full/flat mode** exposes every upstream tool as its own MCP tool with a generated name (`{slug}_{encodedToolName}`). Use it only when the caller explicitly needs that surface.

## Discovery workflow (compact)

1. `search` `{"action":"servers"}` — list servers and their tool counts.
2. `search` `{"action":"find","query":"<task>","server":"<slug?>"}` — ranked tools for a task; pass `server` to narrow.
3. `search` `{"action":"describe","tool":"<identifier>"}` — the tool's full inputSchema.
4. `exec` `{"tool":"<identifier>","arguments":{ … }}` — run it.

Identifiers look like `github_search-5fcode` or `markitdown_convert-5fto-5fmarkdown`. They are opaque values returned by `search`; never construct them by hand, and never call them as if they were standalone tool names.

## Hosted CLI (not MCP)

Hosted CLIs do not appear in `search`/`exec`. Run them through the CLI plane:

- `toolhome cli list` — slugs, platforms, allowlists.
- `toolhome cli status <slug>` — whether it is installed and logged in.
- `toolhome cli exec <slug> -- <argv>` — run it. Put `--` before the remote argv so the wrapper does not parse it as a ToolHome option.
- Example: `toolhome cli exec firecrawl-cli -- scrape --url https://example.com`.

## When to reach for ToolHome

- Web search, scraping, crawling → firecrawl, exa, tavily.
- GitHub issues / PRs / code search → github, gh-cli.
- Documents: convert PDF / DOCX / XLSX / PPTX / HTML / audio to markdown → markitdown (local files only).
- Anything that needs this machine → toolhome-local.
- Cloudflare / Lark / Vercel CLIs → `toolhome cli exec`.

## Local files (markitdown)

markitdown runs on this machine through `toolhome-local`, so its `uri` may be a local `file:///absolute/path`, as well as `http(s):` and `data:` URIs. To convert a local document: on `toolhome-local`, `search` action=find `"convert document to markdown"`, then `exec` `markitdown_convert-5fto-5fmarkdown` with `{"uri":"file:///absolute/path"}`. (A markitdown server on the remote host could only see files on that host.)

## Exact-name endpoints

For a single server with its original tool names, use the per-server endpoint `/mcp/<slug>` (e.g. `/mcp/github`). The aggregate uses `{slug}_{encodedToolName}` names, where `_` is encoded as `-5f` (e.g. `search_code` → `search-5fcode`).

## If a tool is missing

More servers can be installed from the Market (`toolhome market install <entry>`), and the management surface exposes status, refresh, and visibility controls. Ask before changing shared configuration.