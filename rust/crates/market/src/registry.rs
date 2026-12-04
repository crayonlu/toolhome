//! Read-only client for the official MCP Registry, mirroring the TypeScript
//! `RegistryClient`: records are normalized verbatim (no rewriting, no guessed
//! values) and anything absent becomes an explicit uncertainty.

use serde_json::Value;

use toolhome_core::error::{AppError, ErrorCode};

pub const DEFAULT_REGISTRY_URL: &str = "https://registry.modelcontextprotocol.io/v0";

fn is_record(value: &Value) -> bool {
    value.is_object()
}

/// No trim, no case folding: the registry's own wording is the contract.
fn verbatim_string(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|text| !text.is_empty())
        .map(ToOwned::to_owned)
}

fn parse_transport(value: &Value) -> Option<Value> {
    if !is_record(value) {
        return None;
    }
    let transport_type = verbatim_string(&value["type"])?;
    let mut details = value.as_object().cloned().unwrap_or_default();
    details.remove("type");
    details.remove("url");
    Some(serde_json::json!({
        "type": transport_type,
        "url": value.get("url").map(verbatim_string).unwrap_or(None),
        "details": details,
    }))
}

fn parse_package(value: &Value) -> Option<Value> {
    if !is_record(value) {
        return None;
    }
    let registry_type = verbatim_string(&value["registryType"])?;
    let identifier = verbatim_string(&value["identifier"])?;
    let mut details = value.as_object().cloned().unwrap_or_default();
    details.remove("registryType");
    details.remove("identifier");
    Some(serde_json::json!({
        "registryType": registry_type,
        "identifier": identifier,
        "version": verbatim_string(&value["version"]),
        "runtimeHint": verbatim_string(&value["runtimeHint"]),
        "transport": value.get("transport").and_then(parse_transport),
        "details": details,
    }))
}

/// Normalizes one registry record (the `{ server, _meta }` wrapper or a bare
/// server object) without inventing data. A nameless record is an error.
pub fn normalize_record(record: &Value, registry_url: &str) -> Result<Value, AppError> {
    if !is_record(record) {
        return Err(AppError::new(
            ErrorCode::UpstreamFailure,
            "Registry record is not an object",
        ));
    }
    let server = if is_record(&record["server"]) {
        &record["server"]
    } else {
        record
    };
    let Some(name) = verbatim_string(&server["name"]) else {
        return Err(AppError::new(
            ErrorCode::UpstreamFailure,
            "Registry record has no server name",
        ));
    };

    let mut uncertainties: Vec<String> = Vec::new();
    let description = verbatim_string(&server["description"]);
    if description.is_none() {
        uncertainties.push("The registry record does not include a description.".into());
    }
    let version = verbatim_string(&server["version"]);
    if version.is_none() {
        uncertainties.push("The registry record does not state a version.".into());
    }

    let packages: Vec<Value> = server["packages"]
        .as_array()
        .map(|items| items.iter().filter_map(parse_package).collect())
        .unwrap_or_default();
    let remotes: Vec<Value> = server["remotes"]
        .as_array()
        .map(|items| items.iter().filter_map(parse_transport).collect())
        .unwrap_or_default();

    if packages.is_empty() && remotes.is_empty() {
        uncertainties.push(
            "The registry record lists neither a package nor a remote endpoint, so ToolHome cannot say how to run it."
                .into(),
        );
    }
    if remotes.len() > 1 {
        uncertainties.push(format!(
            "The registry record lists {} remote endpoints; choose one deliberately.",
            remotes.len()
        ));
    }
    if !remotes.is_empty() && !packages.is_empty() {
        uncertainties.push(
            "The registry record lists both packages and remote endpoints; choose one deliberately."
                .into(),
        );
    }

    let repository = if is_record(&server["repository"]) {
        Some(&server["repository"])
    } else {
        None
    };
    Ok(serde_json::json!({
        "source": "registry",
        "registryUrl": registry_url,
        "name": name,
        "title": verbatim_string(&server["title"]),
        "description": description.unwrap_or_default(),
        "version": version,
        "websiteUrl": verbatim_string(&server["websiteUrl"]),
        "repositoryUrl": repository.and_then(|repo| verbatim_string(&repo["url"])),
        "packages": packages,
        "remotes": remotes,
        "uncertainties": uncertainties,
    }))
}

fn compare_versions(left: &str, right: &str) -> i64 {
    fn parse(value: &str) -> Vec<Part> {
        value
            .split(['.', '+', '-'])
            .map(|part| {
                part.parse::<i64>()
                    .map(Part::Number)
                    .unwrap_or_else(|_| Part::Text(part.to_string()))
            })
            .collect()
    }
    enum Part {
        Number(i64),
        Text(String),
    }
    let a = parse(left);
    let b = parse(right);
    for index in 0..a.len().max(b.len()) {
        let one = a.get(index);
        let two = b.get(index);
        match (one, two) {
            (None, _) => return -1,
            (_, None) => return 1,
            (Some(Part::Number(x)), Some(Part::Number(y))) => {
                if x != y {
                    return x - y;
                }
            }
            (Some(Part::Text(x)), Some(Part::Text(y))) => {
                if x != y {
                    return if x < y { -1 } else { 1 };
                }
            }
            (Some(Part::Number(x)), Some(Part::Text(y))) => {
                let x = x.to_string();
                return if &x == y {
                    0
                } else if x < *y {
                    -1
                } else {
                    1
                };
            }
            (Some(Part::Text(x)), Some(Part::Number(y))) => {
                let y = y.to_string();
                return if *x == y {
                    0
                } else if *x < y {
                    -1
                } else {
                    1
                };
            }
        }
    }
    0
}

fn record_version(record: &Value) -> Option<String> {
    if !is_record(&record["server"]) {
        return None;
    }
    verbatim_string(&record["server"]["version"])
}

fn is_latest(record: &Value) -> bool {
    record
        .get("_meta")
        .and_then(|meta| meta.get("io.modelcontextprotocol.registry/official"))
        .and_then(|meta| meta.get("isLatest"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// Picks the version the registry marks `isLatest`, else the highest version.
fn pick_latest_version(records: &[Value]) -> Option<Value> {
    let flagged: Vec<&Value> = records.iter().filter(|record| is_latest(record)).collect();
    let mut pool: Vec<&Value> = if flagged.is_empty() {
        records.iter().collect()
    } else {
        flagged
    };
    pool.sort_by(
        |left, right| match (record_version(left), record_version(right)) {
            (Some(left_version), Some(right_version)) => {
                compare_versions(&right_version, &left_version).cmp(&0)
            }
            _ => std::cmp::Ordering::Equal,
        },
    );
    pool.first().map(|record| (*record).clone())
}

fn registry_error(message: impl Into<String>) -> AppError {
    AppError::new(ErrorCode::UpstreamFailure, message).with_status(502)
}

async fn fetch_registry_json(client: &reqwest::Client, url: &str) -> Result<Value, AppError> {
    let response = client
        .get(url)
        .header("accept", "application/json")
        .send()
        .await
        .map_err(|error| {
            registry_error(format!("Official MCP Registry is unreachable: {error}"))
        })?;
    if !response.status().is_success() {
        return Err(registry_error(format!(
            "Official MCP Registry returned HTTP {}",
            response.status()
        )));
    }
    let body: Value = response
        .json()
        .await
        .map_err(|_| registry_error("The registry response is not JSON"))?;
    if !body.is_object() {
        return Err(registry_error("The registry response is not an object"));
    }
    Ok(body)
}

fn client() -> Result<reqwest::Client, AppError> {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(|error| registry_error(format!("cannot build registry client: {error}")))
}

/// `search`: normalized previews plus the exact request URL, for audit.
pub async fn search(query: &str, limit: i64) -> Result<Value, AppError> {
    let base = DEFAULT_REGISTRY_URL.trim_end_matches('/');
    let mut url = format!("{base}/servers");
    if !query.is_empty() {
        url.push_str(&format!("?search={}", encode_query(query)));
        url.push_str(&format!("&limit={}", limit.clamp(1, 100)));
    } else {
        url.push_str(&format!("?limit={}", limit.clamp(1, 100)));
    }
    let body = fetch_registry_json(&client()?, &url).await?;
    let Some(servers) = body["servers"].as_array() else {
        return Err(registry_error("The registry response has no servers array"));
    };
    let mut entries = Vec::with_capacity(servers.len());
    for record in servers {
        entries.push(normalize_record(record, &url)?);
    }
    Ok(serde_json::json!({
        "registryUrl": url,
        "count": entries.len(),
        "entries": entries,
    }))
}

/// `preview`: the record the registry marks latest for a server name.
pub async fn preview(name: &str) -> Result<Value, AppError> {
    if name.is_empty() {
        return Err(AppError::invalid("A registry server name is required"));
    }
    let base = DEFAULT_REGISTRY_URL.trim_end_matches('/');
    let url = format!("{base}/servers/{}/versions", encode_query(name));
    let body = fetch_registry_json(&client()?, &url).await?;
    let servers = body["servers"].as_array().cloned().unwrap_or_default();
    if servers.is_empty() {
        return Err(AppError::new(
            ErrorCode::NotFound,
            format!("The official MCP Registry has no versions for \"{name}\""),
        ));
    }
    let latest = pick_latest_version(&servers)
        .ok_or_else(|| registry_error("The registry response has no usable record"))?;
    normalize_record(&latest, &url)
}

/// `encodeURIComponent`-compatible encoding for query components.
fn encode_query(value: &str) -> String {
    value
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (byte as char).to_string()
            }
            other => format!("%{other:02X}"),
        })
        .collect()
}

/// Convenience for callers that only need the entry list length.
#[allow(dead_code)]
pub fn entry_name(entry: &Value) -> Option<&str> {
    entry["name"].as_str()
}
