# ToolHome — how to discover and use its capabilities

ToolHome is this environment's MCP gateway: it aggregates upstream MCP servers and hosted CLIs behind a single endpoint. Check it before assuming a capability is missing or building your own integration.

## Entry points

- `toolhome` — the remote aggregate (compact: only `search` and `exec`). Servers that run on the ToolHome host: github, notion, cloudflare, firecrawl, exa, tavily, apifox, openrouter, context7, deepwiki, resend, tailscale, mosaic, outlook, penpot, shadcn, vercel, …
- `toolhome-local` — servers placed on **this machine** (compact: only `search` and `exec`): chrome-devtools (a real local browser), drawio, ghidra, apple-mail, azure CLI, magpie-image, rea-air, and **markitdown** (local document conversion).

## Discovery workflow (both endpoints are compact)

Call `search` first, then `exec`:

1. `search` `{"action":"servers"}` — list servers and their tool counts.
2. `search` `{"action":"find","query":"<task>","server":"<slug?>"}` — ranked tools for a task; pass `server` to narrow.
3. `search` `{"action":"describe","tool":"<identifier>"}` — the tool's full inputSchema.
4. `exec` `{"tool":"<identifier>","arguments":{ …per inputSchema }}` — run it.

Identifiers look like `github_search-5fcode` or `markitdown_convert-5fto-5fmarkdown`. They are values for `exec.tool`, **not** callable tool names — never call one directly.

## When to reach for ToolHome

- Web search, scraping, crawling → firecrawl, exa, tavily.
- GitHub issues/PRs/code search → github.
- Documents: convert PDF/DOCX/XLSX/PPTX/HTML/audio to markdown → markitdown.
- Anything that needs **this machine** (drive a real browser, a local GUI app, or read a local file) → toolhome-local.
- Platform CLIs (gh, az, vercel, wrangler, tailscale, lark) run as ToolHome hosted CLIs.

## Local files (markitdown)

markitdown runs on this machine through `toolhome-local`, so its `uri` may be a local `file:///absolute/path`, as well as `http(s):` and `data:` URIs. To convert a local document: on `toolhome-local`, `search` action=find `"convert document to markdown"`, then `exec` `markitdown_convert-5fto-5fmarkdown` with `{"uri":"file:///absolute/path"}`. (A markitdown server on the remote host could only see files on that host.)

## Exact-name endpoints

For a single server with its original tool names, use the per-server endpoint `/mcp/<slug>` (e.g. `/mcp/github`). The aggregate uses `{slug}_{encodedToolName}` names, where `_` is encoded as `-5f` (e.g. `search_code` → `search-5fcode`).

## If a tool is missing

More servers can be installed from the Market (`toolhome market install <entry>`), and the management surface exposes status, refresh, and visibility controls. Ask before changing shared configuration.
