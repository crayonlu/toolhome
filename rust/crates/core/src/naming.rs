//! Aggregate naming: the reversible (and, for long names, hash-shortened) mapping
//! between upstream tool/resource/task identifiers and the ones the aggregate
//! endpoint exposes.
//!
//! The encoding is byte-exact with the TypeScript implementation, because
//! harness configurations and prompt prefixes are built from these names.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use percent_encoding::{AsciiSet, CONTROLS, percent_decode_str, utf8_percent_encode};
use sha2::{Digest, Sha256};

pub const MAX_NAME_LENGTH: usize = 128;

/// Everything `encodeURIComponent` escapes: it keeps `A-Za-z0-9-_.!~*'()`.
const URI_COMPONENT: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'$')
    .add(b'%')
    .add(b'&')
    .add(b'+')
    .add(b',')
    .add(b'/')
    .add(b':')
    .add(b';')
    .add(b'<')
    .add(b'=')
    .add(b'>')
    .add(b'?')
    .add(b'@')
    .add(b'[')
    .add(b'\\')
    .add(b']')
    .add(b'^')
    .add(b'`')
    .add(b'{')
    .add(b'|')
    .add(b'}');

fn short_hash(value: &str) -> String {
    let digest = Sha256::digest(value.as_bytes());
    hex::encode(digest)[..12].to_string()
}

/// `github.search_code` becomes `github_search-5fcode`: bytes outside ASCII
/// alphanumerics are hex-escaped with a `-` prefix.
pub fn aggregate_tool_name(slug: &str, original: &str) -> String {
    let mut encoded = String::with_capacity(original.len());
    for byte in original.as_bytes() {
        let is_plain = byte.is_ascii_alphanumeric();
        if is_plain {
            encoded.push(*byte as char);
        } else {
            encoded.push('-');
            encoded.push_str(&format!("{byte:02x}"));
        }
    }
    if encoded.is_empty() {
        encoded.push_str("-00");
    }
    let candidate = format!("{slug}_{encoded}");
    if candidate.chars().count() <= MAX_NAME_LENGTH {
        return candidate;
    }
    let suffix = short_hash(&candidate);
    let keep = MAX_NAME_LENGTH - suffix.len() - 1;
    let truncated: String = candidate.chars().take(keep).collect();
    format!("{truncated}-{suffix}")
}

/// Returns the slug portion of an aggregate tool name, if it starts with one.
pub fn split_aggregate_tool_name(value: &str) -> Option<&str> {
    let separator = value.find('_')?;
    if separator == 0 || separator == value.len() - 1 {
        return None;
    }
    let slug = &value[..separator];
    is_slug(slug).then_some(slug)
}

/// Strips an outer harness namespace such as `toolhome-local__` from a name.
pub fn strip_entry_prefix(tool: &str) -> &str {
    if let Some(index) = tool.find("__") {
        if index > 0 {
            return &tool[index + 2..];
        }
    }
    match (tool.find('_'), tool.rfind('_')) {
        (Some(first), Some(last)) if first > 0 && last > first => &tool[first + 1..],
        _ => tool,
    }
}

/// Prompts keep their upstream name behind a `{slug}.` prefix.
pub fn aggregate_name(slug: &str, original: &str) -> String {
    let candidate = format!("{slug}.{original}");
    if candidate.chars().count() <= MAX_NAME_LENGTH {
        return candidate;
    }
    let suffix = short_hash(&candidate);
    let keep = MAX_NAME_LENGTH - suffix.len() - 1;
    let truncated: String = candidate.chars().take(keep).collect();
    format!("{truncated}_{suffix}")
}

pub fn split_aggregate_name(value: &str) -> Option<(&str, &str)> {
    let dot = value.find('.')?;
    if dot == 0 || dot == value.len() - 1 {
        return None;
    }
    Some((&value[..dot], &value[dot + 1..]))
}

/// MCP App resources keep the `ui://` scheme; everything else moves under
/// `toolhome://`.
pub fn virtual_resource_uri(slug: &str, upstream_uri: &str) -> String {
    if upstream_uri.starts_with("ui://") {
        let encoded = URL_SAFE_NO_PAD.encode(upstream_uri.as_bytes());
        return format!("ui://toolhome/{slug}/resource/{encoded}");
    }
    let encoded = utf8_percent_encode(upstream_uri, URI_COMPONENT);
    format!("toolhome://{slug}/resource/{encoded}")
}

pub fn parse_virtual_resource_uri(uri: &str) -> Option<(String, String)> {
    if let Some(rest) = uri.strip_prefix("ui://toolhome/") {
        let (slug, encoded) = rest.split_once("/resource/")?;
        if !is_slug(slug) || encoded.is_empty() || !is_base64url(encoded) {
            return None;
        }
        let decoded = URL_SAFE_NO_PAD.decode(encoded).ok()?;
        let upstream = String::from_utf8(decoded).ok()?;
        if !upstream.starts_with("ui://") {
            return None;
        }
        return Some((slug.to_string(), upstream));
    }
    let rest = uri.strip_prefix("toolhome://")?;
    let (slug, encoded) = rest.split_once("/resource/")?;
    if slug.is_empty() {
        return None;
    }
    let decoded = percent_decode_str(encoded).decode_utf8().ok()?;
    Some((slug.to_string(), decoded.into_owned()))
}

pub fn virtual_resource_template(slug: &str, upstream_template: &str) -> String {
    let encoded = URL_SAFE_NO_PAD.encode(upstream_template.as_bytes());
    let variables = template_variables(upstream_template);
    let suffix = if variables.is_empty() {
        format!("{slug}/template/{encoded}")
    } else {
        format!("{slug}/template/{encoded}{{?{}}}", variables.join(","))
    };
    if upstream_template.starts_with("ui://") {
        format!("ui://toolhome/{suffix}")
    } else {
        format!("toolhome://{suffix}")
    }
}

pub fn parse_virtual_resource_template(uri_template: &str) -> Option<(String, String)> {
    let rest = uri_template
        .strip_prefix("toolhome://")
        .or_else(|| uri_template.strip_prefix("ui://toolhome/"))?;
    let (slug, tail) = rest.split_once("/template/")?;
    if !is_slug(slug) {
        return None;
    }
    let encoded = match tail.find('{') {
        Some(index) => &tail[..index],
        None => tail,
    };
    if encoded.is_empty() || !is_base64url(encoded) {
        return None;
    }
    let decoded = URL_SAFE_NO_PAD.decode(encoded).ok()?;
    let upstream = String::from_utf8(decoded).ok()?;
    if upstream.is_empty() {
        return None;
    }
    Some((slug.to_string(), upstream))
}

/// Expands a virtualised template URI back into the upstream URI.
pub fn expand_virtual_resource_template(uri: &str) -> Option<(String, String)> {
    let parsed = url::Url::parse(uri).ok()?;
    let is_home = parsed.scheme() == "toolhome";
    let is_ui = parsed.scheme() == "ui" && parsed.host_str() == Some("toolhome");
    if !is_home && !is_ui {
        return None;
    }
    let segments: Vec<&str> = parsed
        .path_segments()
        .map(|segments| segments.filter(|part| !part.is_empty()).collect())
        .unwrap_or_default();
    let (slug, marker, encoded) = if is_home {
        (
            parsed.host_str()?,
            segments.first().copied()?,
            segments.get(1).copied()?,
        )
    } else {
        (
            segments.first().copied()?,
            segments.get(1).copied()?,
            segments.get(2).copied()?,
        )
    };
    if marker != "template" || !is_slug(slug) || !is_base64url(encoded) {
        return None;
    }
    let decoded = URL_SAFE_NO_PAD.decode(encoded).ok()?;
    let upstream_template = String::from_utf8(decoded).ok()?;
    let mut expanded = uritemplate::UriTemplate::new(&upstream_template);
    let pairs: Vec<(String, String)> = parsed
        .query_pairs()
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    for name in template_variables(&upstream_template) {
        let values: Vec<String> = pairs
            .iter()
            .filter(|(key, _)| key == &name)
            .map(|(_, value)| value.clone())
            .collect();
        match values.len() {
            0 => {}
            1 => {
                expanded.set(name.as_str(), values[0].as_str());
            }
            _ => {
                expanded.set(name.as_str(), values);
            }
        }
    }
    Some((slug.to_string(), expanded.build()))
}

pub fn aggregate_extension_method(slug: &str, method: &str) -> String {
    format!("toolhome/{slug}/{method}")
}

pub fn split_aggregate_extension_method(method: &str) -> Option<(&str, &str)> {
    let rest = method.strip_prefix("toolhome/")?;
    let slash = rest.find('/')?;
    if slash == 0 || slash == rest.len() - 1 {
        return None;
    }
    Some((&rest[..slash], &rest[slash + 1..]))
}

pub fn virtual_task_id(slug: &str, upstream_task_id: &str) -> String {
    format!(
        "toolhome-task:{slug}:{}",
        URL_SAFE_NO_PAD.encode(upstream_task_id.as_bytes())
    )
}

pub fn parse_virtual_task_id(task_id: &str) -> Option<(String, String)> {
    let rest = task_id.strip_prefix("toolhome-task:")?;
    let (slug, encoded) = rest.split_once(':')?;
    if !is_slug(slug) || encoded.is_empty() || !is_base64url(encoded) {
        return None;
    }
    let decoded = URL_SAFE_NO_PAD.decode(encoded).ok()?;
    let upstream = String::from_utf8(decoded).ok()?;
    if upstream.is_empty() {
        return None;
    }
    Some((slug.to_string(), upstream))
}

fn template_variables(template: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        let Some(end) = rest[start..].find('}') else {
            break;
        };
        let expression = &rest[start + 1..start + end];
        let expression = expression.trim_start_matches(['+', '#', '.', '/', ';', '?', '&']);
        for name in expression.split(',') {
            let name = name.trim_end_matches('*');
            if !name.is_empty() && !names.iter().any(|existing| existing == name) {
                names.push(name.to_string());
            }
        }
        rest = &rest[start + end + 1..];
    }
    names
}

/// Rewrites tool metadata for the aggregate endpoint: `ui://` resource
/// references inside `_meta` become aggregate virtual URIs.
pub fn rewrite_aggregate_tool_meta(meta: &mut serde_json::Value, slug: &str) {
    let Some(object) = meta.as_object_mut() else {
        return;
    };
    if let Some(serde_json::Value::String(uri)) = object.get_mut("ui/resourceUri") {
        let next = virtual_resource_uri(slug, uri);
        *uri = next;
    }
    if let Some(ui) = object.get_mut("ui") {
        if let Some(ui_object) = ui.as_object_mut() {
            if let Some(serde_json::Value::String(uri)) = ui_object.get_mut("resourceUri") {
                let next = virtual_resource_uri(slug, uri);
                *uri = next;
            }
        }
    }
}

/// Rewrites content for the aggregate endpoint: upstream resource URIs in
/// `resource_link` blocks, embedded resources and virtual resource contents
/// become aggregate virtual URIs. Mirrors `rewriteAggregateContent`.
pub fn rewrite_aggregate_content(value: &mut serde_json::Value, slug: &str) {
    match value {
        serde_json::Value::Array(items) => {
            for item in items {
                rewrite_aggregate_content(item, slug);
            }
        }
        serde_json::Value::Object(object) => {
            let kind = object
                .get("type")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_string();
            if kind == "resource_link" {
                if let Some(serde_json::Value::String(uri)) = object.get_mut("uri") {
                    let next = virtual_resource_uri(slug, uri);
                    *uri = next;
                }
            }
            let has_text = object.get("text").is_some();
            let has_blob = object.get("blob").is_some();
            if (has_text || has_blob)
                && matches!(object.get("uri"), Some(serde_json::Value::String(_)))
            {
                let uri = object
                    .get("uri")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let virtualized = virtual_resource_uri(slug, &uri);
                object.insert("uri".into(), serde_json::Value::String(virtualized));
            }
            if kind == "resource" {
                if let Some(resource) = object.get_mut("resource") {
                    if let Some(resource_object) = resource.as_object_mut() {
                        if let Some(serde_json::Value::String(uri)) = resource_object.get_mut("uri")
                        {
                            let next = virtual_resource_uri(slug, uri);
                            *uri = next;
                        }
                    }
                }
            }
            let keys: Vec<String> = object.keys().cloned().collect();
            for key in keys {
                if key == "uri" || key == "resource" {
                    continue;
                }
                if let Some(item) = object.get_mut(&key) {
                    rewrite_aggregate_content(item, slug);
                }
            }
        }
        _ => {}
    }
}

/// Restores aggregate virtual URIs back to upstream URIs before forwarding a
/// request upstream. Mirrors `restoreAggregateContent`.
pub fn restore_aggregate_content(value: &mut serde_json::Value, slug: &str) {
    match value {
        serde_json::Value::String(text) => {
            if let Some((found_slug, upstream)) =
                parse_virtual_resource_uri(text).or_else(|| expand_virtual_resource_template(text))
            {
                if found_slug == slug {
                    *text = upstream;
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                restore_aggregate_content(item, slug);
            }
        }
        serde_json::Value::Object(object) => {
            for (_, item) in object.iter_mut() {
                restore_aggregate_content(item, slug);
            }
        }
        _ => {}
    }
}

/// Rewrites task payloads for the aggregate endpoint: upstream task IDs become
/// virtual task IDs and all content URIs are virtualized.
pub fn rewrite_aggregate_task(value: &mut serde_json::Value, slug: &str) {
    rewrite_aggregate_content(value, slug);
    let Some(object) = value.as_object_mut() else {
        return;
    };
    if let Some(serde_json::Value::String(task_id)) = object.get_mut("taskId") {
        let next = virtual_task_id(slug, task_id);
        *task_id = next;
    }
    if let Some(task) = object.get_mut("task") {
        if let Some(task_object) = task.as_object_mut() {
            if let Some(serde_json::Value::String(task_id)) = task_object.get_mut("taskId") {
                let next = virtual_task_id(slug, task_id);
                *task_id = next;
            }
        }
    }
}

fn is_slug(value: &str) -> bool {
    crate::models::validate_slug(value).is_ok()
}

fn is_base64url(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_names_hex_escape_non_alphanumerics() {
        assert_eq!(
            aggregate_tool_name("github", "search_code"),
            "github_search-5fcode"
        );
        assert_eq!(aggregate_tool_name("notion", "fetch"), "notion_fetch");
        assert_eq!(aggregate_tool_name("x", "a.b"), "x_a-2eb");
    }

    #[test]
    fn long_names_are_truncated_with_a_stable_suffix() {
        let original = "a".repeat(200);
        let first = aggregate_tool_name("slug", &original);
        let second = aggregate_tool_name("slug", &original);
        assert_eq!(first, second);
        assert_eq!(first.chars().count(), MAX_NAME_LENGTH);
        assert!(first.starts_with("slug_aaa"));
        assert_ne!(aggregate_tool_name("slug", &format!("{original}b")), first);
    }

    #[test]
    fn split_recovers_the_slug() {
        assert_eq!(
            split_aggregate_tool_name("github_search-5fcode"),
            Some("github")
        );
        assert_eq!(split_aggregate_tool_name("noseparator"), None);
        assert_eq!(split_aggregate_tool_name("Bad_Slug"), None);
    }

    #[test]
    fn strip_entry_prefix_removes_harness_namespaces() {
        assert_eq!(
            strip_entry_prefix("toolhome-local__firecrawl_firecrawl-5fsearch"),
            "firecrawl_firecrawl-5fsearch"
        );
        assert_eq!(
            strip_entry_prefix("toolhome-local_firecrawl_search"),
            "firecrawl_search"
        );
        assert_eq!(strip_entry_prefix("github_search"), "github_search");
    }

    #[test]
    fn resource_uris_round_trip() {
        let uri = virtual_resource_uri("gh", "file:///tmp/a b.txt");
        assert_eq!(
            uri,
            "toolhome://gh/resource/file%3A%2F%2F%2Ftmp%2Fa%20b.txt"
        );
        let (slug, upstream) = parse_virtual_resource_uri(&uri).unwrap();
        assert_eq!(slug, "gh");
        assert_eq!(upstream, "file:///tmp/a b.txt");
    }

    #[test]
    fn ui_resource_uris_keep_their_scheme() {
        let uri = virtual_resource_uri("app", "ui://widget/index.html");
        assert!(uri.starts_with("ui://toolhome/app/resource/"));
        let (slug, upstream) = parse_virtual_resource_uri(&uri).unwrap();
        assert_eq!(slug, "app");
        assert_eq!(upstream, "ui://widget/index.html");
    }

    #[test]
    fn task_ids_round_trip() {
        let id = virtual_task_id("gh", "task-1");
        assert_eq!(id, "toolhome-task:gh:dGFzay0x");
        let (slug, upstream) = parse_virtual_task_id(&id).unwrap();
        assert_eq!(slug, "gh");
        assert_eq!(upstream, "task-1");
        assert!(parse_virtual_task_id("task-1").is_none());
    }

    #[test]
    fn extension_methods_round_trip() {
        let method = aggregate_extension_method("gh", "custom/thing");
        assert_eq!(method, "toolhome/gh/custom/thing");
        let (slug, upstream) = split_aggregate_extension_method(&method).unwrap();
        assert_eq!(slug, "gh");
        assert_eq!(upstream, "custom/thing");
    }

    #[test]
    fn templates_keep_their_variables() {
        let template = virtual_resource_template("gh", "repo://{owner}/{name}");
        assert!(template.starts_with("toolhome://gh/template/"));
        assert!(template.ends_with("{?owner,name}"));
        let (slug, upstream) = parse_virtual_resource_template(&template).unwrap();
        assert_eq!(slug, "gh");
        assert_eq!(upstream, "repo://{owner}/{name}");
    }

    #[test]
    fn template_expansion_substitutes_query_values() {
        let template = virtual_resource_template("gh", "repo://{owner}/{name}");
        let encoded = template
            .strip_prefix("toolhome://gh/template/")
            .unwrap()
            .split('{')
            .next()
            .unwrap();
        let uri = format!("toolhome://gh/template/{encoded}?owner=acme&name=widget");
        let (slug, upstream) = expand_virtual_resource_template(&uri).unwrap();
        assert_eq!(slug, "gh");
        assert_eq!(upstream, "repo://acme/widget");
    }

    #[test]
    fn content_rewrite_virtualizes_resource_uris() {
        let mut value = serde_json::json!({
            "content": [
                {"type": "resource_link", "uri": "file:///a.txt"},
                {"type": "resource", "resource": {"uri": "file:///b.txt", "text": "hi"}},
                {"uri": "ui://app/x.html", "blob": "Zm9v"},
                {"nested": {"uri": "plain-unchanged"}}
            ]
        });
        rewrite_aggregate_content(&mut value, "gh");
        let content = value.get("content").unwrap().as_array().unwrap();
        let (slug0, restored0) =
            parse_virtual_resource_uri(content[0].get("uri").unwrap().as_str().unwrap()).unwrap();
        assert_eq!(
            (slug0.as_str(), restored0.as_str()),
            ("gh", "file:///a.txt")
        );
        let embedded = content[1].get("resource").unwrap().get("uri").unwrap();
        assert!(parse_virtual_resource_uri(embedded.as_str().unwrap()).is_some());
        let blob_uri = content[2].get("uri").unwrap().as_str().unwrap();
        assert!(blob_uri.starts_with("ui://toolhome/gh/resource/"));
        // A plain string field without text/blob stays untouched.
        assert_eq!(
            content[3].get("nested").unwrap().get("uri").unwrap(),
            "plain-unchanged"
        );
    }

    #[test]
    fn content_restore_reverses_virtualization() {
        let virtual_uri = virtual_resource_uri("gh", "file:///a.txt");
        let mut value = serde_json::json!({"uri": virtual_uri, "keep": "toolhome://other/x"});
        restore_aggregate_content(&mut value, "gh");
        assert_eq!(value.get("uri").unwrap(), "file:///a.txt");
        // Other servers' URIs stay untouched.
        assert_eq!(value.get("keep").unwrap(), "toolhome://other/x");
    }

    #[test]
    fn task_rewrite_maps_task_ids() {
        let mut value = serde_json::json!({"taskId": "up-1"});
        rewrite_aggregate_task(&mut value, "gh");
        let (slug, upstream) =
            parse_virtual_task_id(value.get("taskId").unwrap().as_str().unwrap()).unwrap();
        assert_eq!((slug.as_str(), upstream.as_str()), ("gh", "up-1"));
        let mut nested = serde_json::json!({"task": {"taskId": "up-2"}});
        rewrite_aggregate_task(&mut nested, "gh");
        let (slug, upstream) = parse_virtual_task_id(
            nested
                .get("task")
                .unwrap()
                .get("taskId")
                .unwrap()
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!((slug.as_str(), upstream.as_str()), ("gh", "up-2"));
    }

    #[test]
    fn tool_meta_ui_uris_are_virtualized() {
        let mut meta = serde_json::json!({"ui/resourceUri": "ui://app/index.html"});
        rewrite_aggregate_tool_meta(&mut meta, "app");
        let (slug, upstream) =
            parse_virtual_resource_uri(meta.get("ui/resourceUri").unwrap().as_str().unwrap())
                .unwrap();
        assert_eq!(
            (slug.as_str(), upstream.as_str()),
            ("app", "ui://app/index.html")
        );
    }
}
