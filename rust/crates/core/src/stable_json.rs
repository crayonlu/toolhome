//! Canonical JSON: stable key order, stable bytes, stable fingerprint.
//!
//! The aggregate catalog must serialize to identical bytes when an upstream only
//! reorders equivalent objects, so a client that puts tool definitions at the
//! front of a model request keeps a reusable prefix. Arrays keep their order;
//! object keys are sorted.

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

/// Recursively sorts object keys, preserving array order and values.
pub fn canonicalize(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(canonicalize).collect()),
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            // Match JavaScript's `String.prototype.localeCompare`, which sorts
            // case-insensitively (lowercase first on a case-only tie). The
            // TypeScript implementation computed `recipeRevision` with that
            // collation, so a byte-order sort made every Market entry look
            // modified and report `updateAvailable: true`.
            keys.sort_by(|left, right| {
                left.to_lowercase()
                    .cmp(&right.to_lowercase())
                    .then_with(|| right.cmp(left))
            });
            let mut sorted = Map::with_capacity(map.len());
            for key in keys {
                sorted.insert(key.clone(), canonicalize(&map[key]));
            }
            Value::Object(sorted)
        }
        other => other.clone(),
    }
}

/// Serializes with JavaScript's collation. `serde_json::Map` is a BTreeMap
/// here, so inserting sorted keys cannot reorder the output; the encoder has to
/// order keys itself to reproduce `JSON.stringify(canonicalize(value))`.
pub fn stable_json(value: &Value) -> String {
    let mut out = String::new();
    write_json(value, &mut out);
    out
}

fn js_key_order(left: &str, right: &str) -> std::cmp::Ordering {
    left.to_lowercase()
        .cmp(&right.to_lowercase())
        .then_with(|| right.cmp(left))
}

fn write_json(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(number) => out.push_str(&number.to_string()),
        Value::String(text) => {
            out.push_str(&serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_string()));
        }
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_json(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_by(|left, right| js_key_order(left, right));
            out.push('{');
            for (index, key) in keys.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(key).unwrap_or_else(|_| "\"\"".to_string()));
                out.push(':');
                write_json(&map[*key], out);
            }
            out.push('}');
        }
    }
}

pub fn fingerprint(value: &Value) -> String {
    let digest = Sha256::digest(stable_json(value).as_bytes());
    hex::encode(digest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn key_order_does_not_change_the_bytes() {
        let first = json!({"b": 1, "a": {"d": 2, "c": [3, 1]}});
        let second = json!({"a": {"c": [3, 1], "d": 2}, "b": 1});
        assert_eq!(stable_json(&first), stable_json(&second));
        assert_eq!(fingerprint(&first), fingerprint(&second));
    }

    #[test]
    fn array_order_is_preserved() {
        let value = json!({"items": [3, 1, 2]});
        assert_eq!(stable_json(&value), r#"{"items":[3,1,2]}"#);
    }

    #[test]
    fn case_insensitive_key_order_matches_javascript_locale_compare() {
        // Keys from the real catalog: localeCompare puts lowercase keys before
        // uppercase ones, which byte order does not.
        let value = json!({
            "CLOUDFLARE_API_TOKEN": 1,
            "allow": 2,
            "allowList": 3,
            "authStrategy": 4,
            "AZURE_CLIENT_ID": 5,
            "bin": 6,
        });
        assert_eq!(
            stable_json(&value),
            r#"{"allow":2,"allowList":3,"authStrategy":4,"AZURE_CLIENT_ID":5,"bin":6,"CLOUDFLARE_API_TOKEN":1}"#
        );
    }

    #[test]
    fn a_real_change_changes_the_fingerprint() {
        let first = json!({"tools": [{"name": "a"}]});
        let second = json!({"tools": [{"name": "b"}]});
        assert_ne!(fingerprint(&first), fingerprint(&second));
    }
}
