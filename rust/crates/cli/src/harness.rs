//! Known local harness configs and the `harness` command helpers.
//!
//! Port of `src/config/harness-formats.ts` locations: each entry lists the
//! candidate paths, the file format and the top-level key that holds servers.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

pub struct Location {
    pub id: &'static str,
    pub name: &'static str,
    pub candidates: &'static [&'static str],
    pub format: &'static str,
    pub key: &'static str,
}

pub const HARNESSES: &[Location] = &[
    Location {
        id: "claude",
        name: "Claude Code",
        candidates: &["$CLAUDE_CONFIG_DIR/.claude.json", "~/.claude.json"],
        format: "json",
        key: "mcpServers",
    },
    Location {
        id: "claude-desktop",
        name: "Claude Desktop",
        candidates: &[
            "~/Library/Application Support/Claude/claude_desktop_config.json",
            "$XDG_CONFIG_HOME/Claude/claude_desktop_config.json",
            "~/.config/Claude/claude_desktop_config.json",
            "$APPDATA/Claude/claude_desktop_config.json",
        ],
        format: "json",
        key: "mcpServers",
    },
    Location {
        id: "cursor",
        name: "Cursor",
        candidates: &["~/.cursor/mcp.json"],
        format: "json",
        key: "mcpServers",
    },
    Location {
        id: "codex",
        name: "Codex",
        candidates: &["$CODEX_HOME/config.toml", "~/.codex/config.toml"],
        format: "toml",
        key: "mcp_servers",
    },
    Location {
        id: "grok",
        name: "Grok Build",
        candidates: &["$GROK_HOME/config.toml", "~/.grok/config.toml"],
        format: "toml",
        key: "mcp_servers",
    },
    Location {
        id: "pi",
        name: "Pi",
        candidates: &["$PI_CODING_AGENT_DIR/mcp.json", "~/.pi/agent/mcp.json"],
        format: "json",
        key: "mcpServers",
    },
    Location {
        id: "vscode",
        name: "VS Code",
        candidates: &[
            "~/Library/Application Support/Code/User/mcp.json",
            "$XDG_CONFIG_HOME/Code/User/mcp.json",
            "~/.config/Code/User/mcp.json",
            "$APPDATA/Code/User/mcp.json",
        ],
        format: "json",
        key: "servers",
    },
];

pub fn find(id: &str) -> Option<&'static Location> {
    HARNESSES.iter().find(|entry| entry.id == id)
}

/// Expands `~` and `$VAR`; `None` when a named variable is unset.
fn expand(candidate: &str) -> Option<PathBuf> {
    let mut text = candidate.to_string();
    if let Some(rest) = text.strip_prefix("~/") {
        text = format!("{}/{rest}", std::env::var("HOME").ok()?);
    }
    if text.starts_with('$') {
        let (name, rest) = match text[1..].split_once('/') {
            Some((name, rest)) => (name.to_string(), format!("/{rest}")),
            None => (text[1..].to_string(), String::new()),
        };
        let value = std::env::var(&name).ok()?;
        text = format!("{value}{rest}");
    }
    Some(PathBuf::from(text))
}

/// The first existing candidate for a known harness.
pub fn locate(entry: &Location) -> Option<PathBuf> {
    entry
        .candidates
        .iter()
        .filter_map(|candidate| expand(candidate))
        .find(|path| path.exists())
}

pub fn list_entries() -> Value {
    Value::Array(
        HARNESSES
            .iter()
            .map(|entry| {
                let path = locate(entry);
                json!({
                    "id": entry.id,
                    "name": entry.name,
                    "path": path.as_ref().map(|value| value.display().to_string()),
                    "exists": path.is_some(),
                    "format": entry.format,
                    "key": entry.key,
                })
            })
            .collect(),
    )
}

/// Format and top-level key for an explicitly named file.
pub fn describe_file(path: &Path) -> (&'static str, &'static str) {
    let toml = path
        .extension()
        .and_then(|value| value.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("toml"));
    if toml {
        ("toml", "mcp_servers")
    } else {
        ("json", "mcpServers")
    }
}

/// Replaces every migrated entry with a single ToolHome endpoint (JSON only).
pub fn rewrite_json(text: &str, key: &str, mcp_url: &str) -> anyhow::Result<String> {
    let mut root: Value = serde_json::from_str(text)?;
    if let Some(object) = root.get_mut(key).and_then(Value::as_object_mut) {
        object.clear();
        object.insert("toolhome".to_string(), json!({"url": mcp_url}));
    }
    Ok(format!("{}\n", serde_json::to_string_pretty(&root)?))
}
