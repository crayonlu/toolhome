//! `toolhome migrate --to <url> --to-key <key>` — copy this instance into
//! another one, both planes.
//!
//! Port of `src/cli/migrate.ts`: export with secrets, reinstall the Market
//! entries that provision their own records, import the rest as plain
//! configuration, optionally move hosted-CLI state volumes, reset OAuth client
//! registrations, verify, and issue the target's Access Key.

use anyhow::{Result, anyhow, bail};
use reqwest::{Client, Method};
use serde_json::{Value, json};

pub struct Api<'a> {
    pub base: String,
    pub key: String,
    pub http: &'a Client,
}

impl<'a> Api<'a> {
    pub fn new(base: &str, key: &str, http: &'a Client) -> Self {
        Self {
            base: base.trim_end_matches('/').to_string(),
            key: key.to_string(),
            http,
        }
    }

    pub async fn request(&self, method: Method, path: &str, body: Option<Value>) -> Result<Value> {
        let mut builder = self
            .http
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(&self.key);
        if let Some(body) = &body {
            builder = builder.json(body);
        }
        let response = builder.send().await?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        if !status.is_success() {
            bail!("HTTP {status}: {text}");
        }
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        Ok(serde_json::from_str(&text)?)
    }

    pub async fn get(&self, path: &str) -> Result<Value> {
        self.request(Method::GET, path, None).await
    }

    pub async fn post(&self, path: &str, body: Value) -> Result<Value> {
        self.request(Method::POST, path, Some(body)).await
    }
}

pub struct Options {
    pub planes_mcp: bool,
    pub planes_cli: bool,
    pub dry_run: bool,
    pub with_state: bool,
    pub reset_oauth_clients: bool,
    pub access_key_name: Option<String>,
    pub target_url: String,
    pub log: Box<dyn Fn(String) + Send + Sync>,
}

const POLL_INTERVAL_MS: u64 = 1_500;

pub async fn migrate(source: &Api<'_>, target: &Api<'_>, options: &Options) -> Result<Value> {
    (options.log)("reading the source instance".into());
    let exported = source
        .get("/api/v1/config/export?includeSecrets=true")
        .await?;
    let source_market = parse_market(&source.get("/api/v1/market").await?);
    let target_market = parse_market(&target.get("/api/v1/market").await?);
    let target_overview = target.get("/api/v1/overview").await?;

    let servers: Vec<Value> = if options.planes_mcp {
        exported["servers"].as_array().cloned().unwrap_or_default()
    } else {
        Vec::new()
    };
    let clis: Vec<Value> = if options.planes_cli {
        exported["clis"].as_array().cloned().unwrap_or_default()
    } else {
        Vec::new()
    };
    let installations = exported["installations"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let all_credentials = exported["credentials"]
        .as_array()
        .cloned()
        .unwrap_or_default();

    // Only credentials the moved records actually reference travel.
    let mut used_refs: Vec<String> = Vec::new();
    for installation in &installations {
        let plane = installation["targetType"].as_str().unwrap_or("server");
        if plane == "server" && !options.planes_mcp {
            continue;
        }
        if plane == "cli" && !options.planes_cli {
            continue;
        }
        if let Some(reference) = installation["credentialRef"].as_str() {
            used_refs.push(reference.to_string());
        }
    }
    let credentials: Vec<Value> = all_credentials
        .iter()
        .filter(|credential| {
            let reference = credential["ref"].as_str().unwrap_or_default();
            if used_refs.iter().any(|item| item == reference) {
                return true;
            }
            servers
                .iter()
                .chain(clis.iter())
                .any(|record| record["credentialRef"].as_str() == Some(reference))
        })
        .cloned()
        .collect();

    let body = json!({
        "version": 1,
        "secretsIncluded": true,
        "mode": "merge",
        "upsert": false,
        "credentials": credentials,
        "servers": servers,
        "clis": clis,
        "installations": installations,
    });

    // Which Market entries need reinstalling, and with what values.
    let mut reinstalls: Vec<Value> = Vec::new();
    let mut pending: Vec<(usize, Value)> = Vec::new();
    for installation in &installations {
        let entry_id = installation["entryId"].as_str().unwrap_or_default();
        let plane = if installation["targetType"].as_str() == Some("cli") {
            "cli"
        } else {
            "mcp"
        };
        if plane == "cli" && !options.planes_cli {
            continue;
        }
        if plane == "mcp" && !options.planes_mcp {
            continue;
        }
        let Some(entry) = source_market.get(entry_id) else {
            reinstalls.push(json!({
                "entryId": entry_id, "plane": plane, "status": "not-in-catalog",
                "detail": "the target catalog has no such entry; the record is imported as plain configuration",
            }));
            continue;
        };
        let Some(target_entry) = target_market.get(entry_id) else {
            reinstalls.push(json!({
                "entryId": entry_id, "plane": plane, "status": "not-in-catalog",
                "detail": "the target catalog has no such entry; the record is imported as plain configuration",
            }));
            continue;
        };
        if target_entry["installed"].as_bool().unwrap_or(false) {
            reinstalls
                .push(json!({"entryId": entry_id, "plane": plane, "status": "already-installed"}));
            continue;
        }
        let harvest = harvest_values(
            entry,
            installation["credentialRef"].as_str(),
            &all_credentials,
        );
        if !harvest.missing.is_empty() {
            reinstalls.push(json!({
                "entryId": entry_id, "plane": plane, "status": "needs-secret",
                "detail": format!("no stored value for {}", harvest.missing.join(", ")),
            }));
            continue;
        }
        pending.push((reinstalls.len(), harvest.values));
        reinstalls.push(json!({"entryId": entry_id, "plane": plane, "status": "pending"}));
    }

    let imported = if options.dry_run {
        target
            .post("/api/v1/config/import", with_dry_run(body.clone(), true))
            .await?
    } else {
        (options.log)("reinstalling Market entries".into());
        for (index, values) in pending {
            let entry_id = reinstalls[index]["entryId"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let plane = reinstalls[index]["plane"]
                .as_str()
                .unwrap_or("mcp")
                .to_string();
            let job = match target
                .post(
                    &format!("/api/v1/market/{entry_id}/install"),
                    json!({"values": values}),
                )
                .await
            {
                Ok(job) => job,
                Err(error) => {
                    reinstalls[index] = json!({
                        "entryId": entry_id, "plane": plane, "status": "failed",
                        "detail": error.to_string(),
                    });
                    continue;
                }
            };
            if job["status"].as_str() == Some("awaiting_secret") {
                reinstalls[index] = json!({
                    "entryId": entry_id, "plane": plane, "status": "needs-secret",
                    "detail": format!(
                        "complete the one-time URL on the target: {}",
                        job["actionUrl"].as_str().unwrap_or("(see the console)")
                    ),
                });
                continue;
            }
            match wait_for_job(target, job["jobId"].as_str()).await {
                Ok(()) => {
                    reinstalls[index] =
                        json!({"entryId": entry_id, "plane": plane, "status": "installed"})
                }
                Err(error) => {
                    reinstalls[index] = json!({
                        "entryId": entry_id, "plane": plane, "status": "failed",
                        "detail": error.to_string(),
                    })
                }
            }
        }
        (options.log)("importing the records the Market did not create".into());
        target
            .post("/api/v1/config/import", with_dry_run(body.clone(), false))
            .await?
    };

    let mut report = json!({
        "dryRun": options.dry_run,
        "source": {
            "servers": exported["servers"].as_array().map(Vec::len).unwrap_or(0),
            "clis": exported["clis"].as_array().map(Vec::len).unwrap_or(0),
            "credentials": all_credentials.len(),
            "installations": installations.len(),
        },
        "target": {
            "servers": target_overview["servers"]["total"].as_i64().unwrap_or(0),
            "clis": target_overview["clis"]["total"].as_i64().unwrap_or(0),
            "credentials": target_overview["credentials"].as_i64().unwrap_or(0),
        },
        "reinstalls": reinstalls,
        "imported": imported,
        "stateTransfers": [],
        "verification": {"clis": [], "mcpOk": Value::Null},
        "oauthRegistrationsReset": [],
        "accessKey": Value::Null,
        "manual": [],
    });

    if options.dry_run {
        append_manual(&mut report, &all_credentials, options);
        return Ok(report);
    }

    if options.with_state && options.planes_cli {
        (options.log)("moving hosted CLI login state".into());
        let source_clis = source.get("/api/v1/clis").await?;
        for cli in source_clis.as_array().cloned().unwrap_or_default() {
            let slug = cli["slug"].as_str().unwrap_or_default().to_string();
            for volume in cli["containerVolumes"]
                .as_array()
                .cloned()
                .unwrap_or_default()
            {
                if volume["readOnly"].as_bool().unwrap_or(false) {
                    continue;
                }
                let name = volume["source"].as_str().unwrap_or_default().to_string();
                let path = format!(
                    "/api/v1/clis/{}/state?volume={}",
                    urlencode(&slug),
                    urlencode(&name)
                );
                let moved = async {
                    let exported = source.get(&path).await?;
                    target
                        .post(
                            &path,
                            json!({"archive": exported["archive"].as_str().unwrap_or_default()}),
                        )
                        .await
                }
                .await;
                match moved {
                    Ok(restored) => report["stateTransfers"]
                        .as_array_mut()
                        .unwrap()
                        .push(json!({
                            "slug": slug,
                            "volume": name,
                            "status": "moved",
                            "bytes": restored["bytes"].as_i64().unwrap_or(0),
                        })),
                    Err(error) => report["stateTransfers"]
                        .as_array_mut()
                        .unwrap()
                        .push(json!({
                            "slug": slug,
                            "volume": name,
                            "status": "failed",
                            "detail": error.to_string(),
                        })),
                }
            }
        }
    }

    if options.reset_oauth_clients {
        (options.log)(
            "resetting OAuth client registrations that point at the source origin".into(),
        );
        let target_credentials = target.get("/api/v1/credentials").await?;
        let carried: Vec<String> = all_credentials
            .iter()
            .filter_map(|credential| credential["name"].as_str().map(ToOwned::to_owned))
            .collect();
        for credential in target_credentials.as_array().cloned().unwrap_or_default() {
            let name = credential["name"].as_str().unwrap_or_default();
            if credential["type"].as_str() != Some("oauth") || !carried.contains(&name.to_string())
            {
                continue;
            }
            let id = credential["id"].as_str().unwrap_or_default();
            if target
                .post(
                    &format!("/api/v1/credentials/{id}/reset-oauth-registration"),
                    Value::Null,
                )
                .await
                .is_ok()
            {
                report["oauthRegistrationsReset"]
                    .as_array_mut()
                    .unwrap()
                    .push(Value::String(name.to_string()));
            }
        }
    }

    if options.planes_cli {
        (options.log)("verifying hosted CLIs on the target".into());
        let target_clis = target.get("/api/v1/clis").await?;
        for cli in target_clis.as_array().cloned().unwrap_or_default() {
            let slug = cli["slug"].as_str().unwrap_or_default().to_string();
            let status = match target.get(&format!("/cli/{slug}/status")).await {
                Ok(status) => json!({
                    "slug": slug,
                    "installed": status["installed"].clone(),
                    "version": status["version"].clone(),
                    "loggedIn": status["loggedIn"].as_bool().unwrap_or(false),
                }),
                Err(error) => {
                    (options.log)(format!("  {slug}: probe failed ({error})"));
                    json!({"slug": slug, "installed": Value::Null, "version": Value::Null, "loggedIn": false})
                }
            };
            report["verification"]["clis"]
                .as_array_mut()
                .unwrap()
                .push(status);
        }
    }
    if options.planes_mcp {
        report["verification"]["mcpOk"] = match target.get("/api/v1/diagnostics").await {
            Ok(diagnostics) => diagnostics["ok"].clone(),
            Err(_) => Value::Null,
        };
    }

    if let Some(name) = &options.access_key_name {
        let issued = target
            .post("/api/v1/access-keys", json!({"name": name}))
            .await?;
        let secret = issued["secret"]
            .as_str()
            .map(ToOwned::to_owned)
            .or_else(|| issued["key"].as_str().map(ToOwned::to_owned));
        let Some(secret) = secret else {
            bail!(
                "The target did not return an Access Key secret; create one with `toolhome access-key create <name>`"
            );
        };
        let url = format!("{}/mcp", options.target_url.trim_end_matches('/'));
        report["accessKey"] = json!({
            "name": name,
            "key": secret,
            "snippet": serde_json::to_string_pretty(&json!({
                "mcpServers": {"toolhome": {"url": url, "headers": {"Authorization": format!("Bearer {secret}")}}}
            }))?,
        });
    }

    append_manual(&mut report, &all_credentials, options);
    Ok(report)
}

fn with_dry_run(mut body: Value, dry_run: bool) -> Value {
    body["dryRun"] = Value::Bool(dry_run);
    body
}

fn parse_market(value: &Value) -> std::collections::HashMap<String, Value> {
    value
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|entry| {
            entry["id"]
                .as_str()
                .map(|id| (id.to_string(), entry.clone()))
        })
        .collect()
}

struct Harvest {
    values: Value,
    missing: Vec<String>,
}

/// Reconstructs the values a Market install needs from the exported credential.
fn harvest_values(entry: &Value, credential_ref: Option<&str>, credentials: &[Value]) -> Harvest {
    let by_ref = credential_ref.and_then(|reference| {
        credentials
            .iter()
            .find(|credential| credential["ref"].as_str() == Some(reference))
    });
    let credential = by_ref.or_else(|| {
        credentials
            .iter()
            .find(|credential| credential["name"] == entry["name"])
    });
    let payload = credential.map(|credential| &credential["payload"]);
    let kind = entry["credential"]["type"].as_str().unwrap_or("none");
    let mut values = serde_json::Map::new();
    match kind {
        "env" => {
            if let Some(variables) = payload.and_then(|payload| payload["variables"].as_object()) {
                for (key, value) in variables {
                    values.insert(key.clone(), value.clone());
                }
            }
        }
        "bearer" => {
            if let (Some(token_key), Some(token)) = (
                entry["credential"]["tokenKey"].as_str(),
                payload.and_then(|payload| payload["token"].as_str()),
            ) {
                values.insert(token_key.to_string(), Value::String(token.to_string()));
            }
        }
        "api-key" => {
            if let (Some(value_key), Some(value)) = (
                entry["credential"]["valueKey"].as_str(),
                payload.and_then(|payload| payload["value"].as_str()),
            ) {
                values.insert(value_key.to_string(), Value::String(value.to_string()));
            }
        }
        "headers" => {
            for header in entry["credential"]["headers"]
                .as_array()
                .cloned()
                .unwrap_or_default()
            {
                let (Some(value_key), Some(name)) =
                    (header["valueKey"].as_str(), header["name"].as_str())
                else {
                    continue;
                };
                if let Some(stored) = payload
                    .and_then(|payload| payload["headers"].as_object())
                    .and_then(|headers| headers.get(name))
                {
                    values.insert(value_key.to_string(), stored.clone());
                }
            }
        }
        _ => {}
    }
    let missing = entry["requires"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|requirement| requirement["required"].as_bool().unwrap_or(false))
        .filter_map(|requirement| {
            let name = requirement["name"].as_str()?;
            if values.contains_key(name) {
                None
            } else {
                Some(name.to_string())
            }
        })
        .collect();
    Harvest {
        values: Value::Object(values),
        missing,
    }
}

async fn wait_for_job(target: &Api<'_>, job_id: Option<&str>) -> Result<()> {
    let Some(job_id) = job_id else {
        return Ok(());
    };
    loop {
        let job = target
            .get(&format!("/api/v1/market/install/{job_id}"))
            .await?;
        let status = job["status"].as_str().unwrap_or_default();
        if status == "failed" {
            bail!(
                "{}",
                job["error"]
                    .as_str()
                    .unwrap_or("install failed")
                    .to_string()
            );
        }
        if status != "installing" && status != "updating" {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(POLL_INTERVAL_MS)).await;
    }
}

fn append_manual(report: &mut Value, credentials: &[Value], options: &Options) {
    let mut manual: Vec<String> = Vec::new();
    if report["accessKey"].is_null() {
        manual.push(
            "Access keys are stored as digests and cannot be moved: create one on the target with `toolhome access-key create <name>` and re-point every harness."
                .to_string(),
        );
    }
    for cli in report["verification"]["clis"]
        .as_array()
        .cloned()
        .unwrap_or_default()
    {
        if cli["loggedIn"].as_bool().unwrap_or(false) {
            continue;
        }
        let slug = cli["slug"].as_str().unwrap_or_default();
        let moved = report["stateTransfers"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .any(|transfer| {
                transfer["slug"].as_str() == Some(slug)
                    && transfer["status"].as_str() == Some("moved")
            });
        manual.push(if moved {
            format!(
                "Hosted CLI \"{slug}\" received its state volume and still reports no login: run `toolhome cli adopt {slug}` while its credential is still available locally."
            )
        } else {
            format!(
                "Hosted CLI \"{slug}\" has no login state on the target yet: run `toolhome cli adopt {slug}` while its credential is still available locally."
            )
        });
    }
    for transfer in report["stateTransfers"]
        .as_array()
        .cloned()
        .unwrap_or_default()
    {
        if transfer["status"].as_str() == Some("failed") {
            manual.push(format!(
                "State volume \"{}\" of \"{}\" did not move: {}",
                transfer["volume"].as_str().unwrap_or_default(),
                transfer["slug"].as_str().unwrap_or_default(),
                transfer["detail"].as_str().unwrap_or_default()
            ));
        }
    }
    for outcome in report["reinstalls"].as_array().cloned().unwrap_or_default() {
        match outcome["status"].as_str() {
            Some("needs-secret") => manual.push(format!(
                "Market entry \"{}\" needs a value on the target: {}",
                outcome["entryId"].as_str().unwrap_or_default(),
                outcome["detail"].as_str().unwrap_or_default()
            )),
            Some("failed") => manual.push(format!(
                "Market entry \"{}\" failed to reinstall: {}",
                outcome["entryId"].as_str().unwrap_or_default(),
                outcome["detail"].as_str().unwrap_or_default()
            )),
            _ => {}
        }
    }
    for credential in credentials {
        if credential["type"].as_str() == Some("oauth") && !options.reset_oauth_clients {
            manual.push(format!(
                "OAuth credential \"{}\" kept its client registration, which points at the source origin: re-run with --reset-oauth-clients, then `toolhome credential authorize {}` on the target.",
                credential["name"].as_str().unwrap_or_default(),
                credential["name"].as_str().unwrap_or_default()
            ));
        }
    }
    if report["verification"]["mcpOk"].as_bool() == Some(false) {
        manual
            .push("The target reports unhealthy MCP servers: run `toolhome doctor` there.".into());
    }
    let _ = anyhow::anyhow!("");
    report["manual"] = json!(manual);
}

fn urlencode(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}
