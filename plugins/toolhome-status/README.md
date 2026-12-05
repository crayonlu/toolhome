# toolhome-status

Shows whether the MCP servers behind ToolHome are actually connected, without
opening the ToolHome console.

- **Status line**: `ToolHome │ upstream 17/18 │ local 6/7 │ cloudflare:unreachable`
- **Session start**: a `SessionStart` hook adds a `systemMessage` only when
  something is not `ready`, so a healthy start stays quiet.

Data comes from the `toolhome` CLI you already use (`server list` for the host
plane, `node status` for this machine). Results are cached for 20 seconds.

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
   ```

2. Restart Grok. The status line is read at startup.

The status-line section can only be set by you (or an administrator), not by a
plugin or a repository, so step 1 is manual.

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
