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
            keys.sort_unstable();
            let mut sorted = Map::with_capacity(map.len());
            for key in keys {
                sorted.insert(key.clone(), canonicalize(&map[key]));
            }
            Value::Object(sorted)
        }
        other => other.clone(),
    }
}

pub fn stable_json(value: &Value) -> String {
    serde_json::to_string(&canonicalize(value)).unwrap_or_else(|_| "null".to_string())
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
    fn a_real_change_changes_the_fingerprint() {
        let first = json!({"tools": [{"name": "a"}]});
        let second = json!({"tools": [{"name": "b"}]});
        assert_ne!(fingerprint(&first), fingerprint(&second));
    }
}
