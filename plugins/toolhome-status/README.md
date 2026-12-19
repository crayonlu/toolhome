# toolhome-status

Two jobs: show whether the MCP servers behind ToolHome are actually connected,
and make sure the model knows ToolHome exists and how to use it.

- **Status line**: `ToolHome │ upstream 17/18 │ local 6/7 │ cli 4/4 │ cloudflare:unreachable`
- **Session start**: a `SessionStart` hook adds a `systemMessage` only when
  something is not `ready`, so a healthy start stays quiet.
- **Always-on guidance**: the plugin ships `rules/toolhome-tools.md`, an
  always-loaded home rule telling the model what ToolHome is, which entry point
  to use, and how to discover tools (`search` → `exec`). This is the piece that
  fixes "the model has a skill but never thinks to use ToolHome": a skill is
  only invoked when matched, while a rule is injected into the model's context
  in every session.

Data comes from the `toolhome` CLI you already use (`server list` for the host
plane, `node status` for this machine, `status` for the hosted-CLI counts). Results
are cached for 20 seconds. The script strips `TOOLHOME_URL` /
`TOOLHOME_CONTROL_KEY` from the CLI's environment so a long-lived window started
before a URL change falls back to the saved login instead of showing the stale
domain as offline.

The `cli` segment is the hosted-CLI plane: `toolhome status` reports how many
hosted CLIs are enabled, so the row reads `cli enabled/total`. Use
`toolhome cli status <slug>` when you need the installed/logged-in state of one
specific CLI; the status-line script deliberately avoids probing every CLI on
every refresh because that path can take several seconds.

Node-server health is **measured locally**: `toolhome mcp stdio` probes the
servers placed on this machine in the background at startup, and
`toolhome node status --check` re-probes on demand, both recording real
reachability. So `local x/y` reflects what actually answers — a server that needs
a local dependency (for example the drawio editor) correctly shows `unreachable`
rather than a stale value.

The local mirror is a cache, so disabling a node server in the web does not
remove its cached copy by itself. The row trusts the host's `server list` enabled
set and hides any cached server the host has turned off, and `toolhome mcp stdio`
prunes such rows from the mirror on startup. Turn a server off in the web and it
leaves the row on the next refresh.

## Enable

1. Keep the plugin at `~/.grok/plugins/toolhome-status/` (trusted automatically)
   and enable it in `~/.grok/config.toml`:

   ```toml
   [plugins]
   enabled = ["toolhome-status"]

   [ui.status_line]
   type = "command"
   command = "~/.grok/plugins/toolhome-status/scripts/toolhome-status.mjs"
   refresh_interval = 120

   # Always-on ToolHome guidance for the model. Point extra_rule_dirs at the
   # plugin's rules folder so the plugin owns the content.
   [paths]
   extra_rule_dirs = ["~/.grok/plugins/toolhome-status/rules"]
   ```

2. Restart Grok. The status line and rules are read at startup.

The status-line section can only be set by you (or an administrator), not by a
plugin or a repository, so step 1 is manual.

### Why a rule and not a skill

A plugin can bundle skills, commands, agents, hooks, and MCP servers — but not a
system prompt. Skills are surfaced by name and invoked only when the description
matches the task, so an agent that does not realize a capability lives in
ToolHome simply never calls the skill. Grok loads home rules
(`~/.grok/rules/*.md` and every directory in `[paths] extra_rule_dirs`) into the
model's context in every session, so the guidance is always present.

### Prefix-cache stability

The rule is **static and deterministic** — no timestamps, no live server list, no
counts. It tells the model to *discover* current capabilities at call time via
`search`/`exec`, so the injected prefix is byte-identical every session and stays
in the provider's prefix cache. Keeping the live catalog out of the prompt is the
whole point: a prompt that embedded "which servers/tools exist today" would
change on every edit and thrash the cache. For the same reason, prefer the
`compact` tool mode (`search` + `exec`) over `full` — two stable tool schemas
instead of hundreds that change whenever a server is added or removed.

## Requirements

- `toolhome` on `PATH` with a saved login (`toolhome status` works).
- Node.js for the script.

## Modes

```bash
# status-line row
~/.grok/plugins/toolhome-status/scripts/toolhome-status.mjs

# hook payload (silent when healthy)
~/.grok/plugins/toolhome-status/scripts/toolhome-status.mjs --json
```

## Related: markitdown on this machine

markitdown is placed on this machine as a `node` server (`nodeId: crayons-air`,
transport `uvx markitdown-mcp`), so it reads local files. It is exposed through
`toolhome-local` (`toolhome mcp stdio`): discover it with `search` (action=find),
then `exec` `markitdown_convert-5fto-5fmarkdown` with a `file:///absolute/path`
URI. `toolhome mcp stdio` mirrors the control plane at startup and discovers any
node server the host cannot launch itself, so a newly placed local server shows
up without extra steps. See `rules/toolhome-tools.md`.


## Using with pi-go

pi-go discovers plugins under `~/.pi-go/plugins/<name>/` using the same
layout as this directory: `plugin.json` plus optional `rules/*.md`, `skills/`,
and `hooks/hooks.json`. Copy this directory to enable the guidance + health
hook:

```bash
cp -R plugins/toolhome-status ~/.pi-go/plugins/
```

pi-go loads `rules/toolhome-tools.md` into the system prompt and runs the
`SessionStart` hook (the `$GROK_PLUGIN_ROOT` placeholder resolves to the
installed plugin directory). The Grok status-line config is not used by pi-go.
