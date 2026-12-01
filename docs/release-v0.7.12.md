# ToolHome v0.7.12

A new CLI command calls any MCP tool directly, so a tool can be reached from anything that runs a
CLI without writing a wrapper MCP server for it.

## `toolhome mcp-call`

`toolhome mcp-call <tool> --args '<json>'` connects to the aggregate `/mcp` endpoint (or
`/mcp/{slug}` with `--server <slug>`) using an MCP Access Key, calls one tool, prints its result,
and exits. Arguments come from `--args <json>` or `--args-stdin` for large payloads; output is the
result's text content by default, or the full `CallToolResult` with `--json`.

Exit codes distinguish failure classes instead of collapsing everything to a bare 1: `0` the tool
succeeded, `1` bad input to this command (unparseable JSON, missing flags), `2` the tool itself
reported `isError: true`, `3` the call could not be completed at all (connect, auth, or protocol
failure).

This keeps the CLI plane and the MCP plane in their existing relationship: MCP adapts to the CLI
plane as a plain consumer of `/mcp`, never the reverse — no MCP tool schema is translated into a
Hosted CLI record, and nothing about the CLI plane's own models changed.

## Upgrade

Server image: `ghcr.io/crayonlu/toolhome:v0.7.12`. CLI: `npm install -g toolhome@0.7.12`.

No schema, API, or configuration changes.

## Validation

Typecheck and the full suite (56 test files, 445 tests, 2 skipped) pass, including new unit
coverage for the exit-code mapping and result rendering, and a new integration test that drives
the command against a real application and a real upstream fixture server — a successful call
through the aggregate endpoint, an unknown-tool failure, and a bad-access-key failure.
