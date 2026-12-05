//! Compact discovery surface: `search` (servers/find/describe) and `exec`.
//!
//! Ranking is deterministic lexical scoring over definitions already stored on
//! the entries — discovery makes no upstream request and spawns no process.

use std::collections::HashMap;

use rmcp::model::{CallToolResult, ContentBlock, Tool};
use serde_json::{Map, Value};
use toolhome_core::models::{CapabilitySnapshot, ServerRecord};
use toolhome_core::naming;

pub const COMPACT_BUDGET_BYTES: usize = 8 * 1024;
pub const COMPACT_DEFINITION_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone)]
pub struct CatalogEntry {
    pub server: ServerRecord,
    pub snapshot: CapabilitySnapshot,
    pub exposed_name: String,
    pub tool: Tool,
}

#[derive(Debug, Default)]
pub struct CompactCatalog {
    pub entries: Vec<CatalogEntry>,
}

impl CompactCatalog {
    /// Builds the discovery catalog from snapshots, applying visibility and the
    /// exact same name encoding the full endpoint uses.
    pub fn from_snapshots(
        rows: &[(ServerRecord, CapabilitySnapshot)],
        visible: &dyn Fn(&str, &str) -> bool,
    ) -> Self {
        let mut entries = Vec::new();
        for (server, snapshot) in rows {
            for tool in &snapshot.tools {
                if !visible(&server.id, &tool.name) {
                    continue;
                }
                entries.push(CatalogEntry {
                    server: server.clone(),
                    snapshot: snapshot.clone(),
                    exposed_name: naming::aggregate_tool_name(&server.slug, &tool.name),
                    tool: tool.clone(),
                });
            }
        }
        Self { entries }
    }

    pub fn servers(&self) -> Vec<Value> {
        let mut seen = std::collections::BTreeSet::new();
        let mut result = Vec::new();
        for entry in &self.entries {
            if !seen.insert(&entry.server.slug) {
                continue;
            }
            result.push(serde_json::json!({
                "name": entry.server.slug,
                "description": entry.server.name,
                "tools": self.entries.iter().filter(|item| item.server.slug == entry.server.slug).count(),
            }));
        }
        result
    }

    /// Field-score ranker: exact name and title hits dominate, then server and
    /// description tokens. Ties resolve by exposed name for stable output.
    pub fn find(&self, query: &str, server: Option<&str>, limit: usize) -> Vec<Value> {
        let query_tokens = tokens(query);
        let mut scored: Vec<(i64, &CatalogEntry)> = self
            .entries
            .iter()
            .filter(|entry| server.is_none_or(|slug| slug == entry.server.slug))
            .map(|entry| {
                let mut score = 0i64;
                for token in &query_tokens {
                    if entry.tool.name.to_lowercase().contains(token) {
                        score += 10;
                    }
                    if entry
                        .tool
                        .title
                        .as_deref()
                        .unwrap_or("")
                        .to_lowercase()
                        .contains(token)
                    {
                        score += 8;
                    }
                    if entry.server.slug.to_lowercase().contains(token) {
                        score += 4;
                    }
                    if entry
                        .tool
                        .description
                        .as_deref()
                        .unwrap_or("")
                        .to_lowercase()
                        .contains(token)
                    {
                        score += 2;
                    }
                }
                (score, entry)
            })
            .filter(|(score, _)| *score > 0)
            .collect();
        scored.sort_by(|left, right| {
            right
                .0
                .cmp(&left.0)
                .then_with(|| left.1.exposed_name.cmp(&right.1.exposed_name))
        });
        scored
            .into_iter()
            .take(limit.max(1).min(10))
            .map(|(score, entry)| {
                serde_json::json!({
                    "tool": entry.exposed_name,
                    "server": entry.server.slug,
                    "description": entry.tool.description,
                    "score": score,
                })
            })
            .collect()
    }

    pub fn describe(&self, tool: &str) -> Option<Value> {
        let entry = self
            .entries
            .iter()
            .find(|entry| entry.exposed_name == tool)?;
        let contract = canonical(&serde_json::to_value(&entry.tool).ok()?);
        Some(serde_json::json!({
            "tool": entry.exposed_name,
            "server": entry.server.slug,
            "definition": serde_json::to_string(&contract).unwrap_or_default(),
        }))
    }

    pub fn known(&self, tool: &str) -> bool {
        self.entries.iter().any(|entry| entry.exposed_name == tool)
    }
}

/// JSON result for the two fixed tools.
pub fn json_result(value: Value) -> CallToolResult {
    let mut result = CallToolResult::default();
    result.content = vec![ContentBlock::text(
        serde_json::to_string(&value).unwrap_or_default(),
    )];
    result.structured_content = Some(value);
    result
}

pub fn error_result(code: &str, message: &str, next: &str) -> CallToolResult {
    let mut result = json_result(serde_json::json!({
        "kind": "error",
        "code": code,
        "message": message,
        "source": "gateway",
        "callEffect": "not_started",
        "nextStep": { "action": next },
    }));
    result.is_error = Some(true);
    result
}

/// The TypeScript `unknown_tool` payload: it carries the discovery guidance and
/// the offending identifier, and the call is a tool error rather than a
/// protocol error.
pub fn unknown_tool_result(tool: &str) -> CallToolResult {
    let mut result = json_result(serde_json::json!({
        "kind": "error",
        "code": "unknown_tool",
        "message": "Use search or exec in compact mode.",
        "source": "gateway",
        "callEffect": "not_started",
        "nextStep": {
            "action": "retry_search",
            "arguments": { "action": "find", "query": "<task keywords>" },
            "guidance": "Discover tools with search (action=find), then execute the returned identifier with exec."
        },
        "details": { "tool": tool }
    }));
    result.is_error = Some(true);
    result
}

fn tokens(query: &str) -> Vec<String> {
    query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|part| part.len() > 1)
        .map(|part| part.to_lowercase())
        .collect()
}

/// Stable key order so a definition serializes byte-identically across refreshes.
fn canonical(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_unstable();
            let mut sorted = Map::new();
            for key in keys {
                sorted.insert(key.clone(), canonical(&map[key]));
            }
            Value::Object(sorted)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonical).collect()),
        other => other.clone(),
    }
}

pub fn within_budget(value: &Value, budget: usize) -> bool {
    serde_json::to_string(value).is_ok_and(|text| text.len() <= budget)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_split_and_fold() {
        assert_eq!(
            tokens("Find archived FILES now"),
            vec!["find", "archived", "files", "now"]
        );
    }

    #[test]
    fn errors_fit_the_smallest_budget() {
        let result = error_result("invalid_arguments", "missing query", "fix_arguments");
        let value = result.structured_content.unwrap();
        assert!(within_budget(&value, COMPACT_BUDGET_BYTES));
    }

    #[test]
    fn canonical_json_has_stable_key_order() {
        let first = serde_json::json!({"b": 1, "a": 2});
        let second = serde_json::json!({"a": 2, "b": 1});
        assert_eq!(
            serde_json::to_string(&canonical(&first)).unwrap(),
            serde_json::to_string(&canonical(&second)).unwrap()
        );
    }
}
