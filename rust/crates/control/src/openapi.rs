//! The control API's OpenAPI document, ported operation-for-operation from the
//! TypeScript generator so both servers publish the same contract.

use serde_json::{Map, Value, json};

fn json_content() -> Value {
    json!({
        "application/json": {
            "schema": {"type": "object", "additionalProperties": true}
        }
    })
}

fn id_parameter(name: &str) -> Value {
    json!({
        "name": name,
        "in": "path",
        "required": true,
        "schema": {"type": "string", "format": "uuid"}
    })
}

fn limit_parameter() -> Value {
    json!({
        "name": "limit",
        "in": "query",
        "schema": {"type": "integer", "minimum": 1, "maximum": 1000, "default": 100}
    })
}

fn capitalize(value: &str) -> String {
    let mut chars = value.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

fn problem_response(description: &str) -> Value {
    json!({
        "description": description,
        "content": {
            "application/json": {
                "schema": {
                    "type": "object",
                    "required": ["error"],
                    "properties": {
                        "error": {
                            "type": "object",
                            "required": ["code", "message"],
                            "properties": {
                                "code": {"type": "string"},
                                "message": {"type": "string"},
                                "detail": {}
                            }
                        }
                    }
                }
            }
        }
    })
}

struct Builder {
    paths: Map<String, Value>,
}

impl Builder {
    fn add(
        &mut self,
        path: &str,
        method: &str,
        operation_id: &str,
        summary: &str,
        options: Options,
    ) {
        let mut responses = Map::new();
        responses.insert(
            options.success.to_string(),
            json!({"description": "Success", "content": json_content()}),
        );
        responses.insert(
            "400".into(),
            json!({"$ref": "#/components/responses/BadRequest"}),
        );
        responses.insert(
            "401".into(),
            json!({"$ref": "#/components/responses/Unauthorized"}),
        );
        responses.insert(
            "404".into(),
            json!({"$ref": "#/components/responses/NotFound"}),
        );
        responses.insert(
            "409".into(),
            json!({"$ref": "#/components/responses/Conflict"}),
        );
        let mut operation = Map::new();
        operation.insert("operationId".into(), json!(operation_id));
        operation.insert("summary".into(), json!(summary));
        operation.insert("responses".into(), Value::Object(responses));
        operation.insert(
            "security".into(),
            options
                .security
                .unwrap_or_else(|| json!([{"controlApiKey": []}, {"controlSession": []}])),
        );
        if let Some(parameters) = options.parameters {
            operation.insert("parameters".into(), Value::Array(parameters));
        }
        if options.body {
            operation.insert(
                "requestBody".into(),
                json!({"required": true, "content": json_content()}),
            );
        }
        let entry = self
            .paths
            .entry(path.to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if let Some(object) = entry.as_object_mut() {
            object.insert(method.to_string(), Value::Object(operation));
        }
    }
}

#[derive(Default)]
struct Options {
    body: bool,
    parameters: Option<Vec<Value>>,
    security: Option<Value>,
    success: u16,
}

impl Options {
    fn new() -> Self {
        Self {
            body: false,
            parameters: None,
            security: None,
            success: 200,
        }
    }

    fn body(mut self) -> Self {
        self.body = true;
        self
    }

    fn created(mut self) -> Self {
        self.success = 201;
        self
    }

    fn parameters(mut self, parameters: Vec<Value>) -> Self {
        self.parameters = Some(parameters);
        self
    }

    fn security(mut self, security: Value) -> Self {
        self.security = Some(security);
        self
    }
}

/// The complete control API document for one public origin.
pub fn control_openapi(public_url: &url::Url) -> Value {
    let mut builder = Builder { paths: Map::new() };
    let add = |builder: &mut Builder, path: &str, method: &str, id: &str, summary: &str| {
        builder.add(path, method, id, summary, Options::new());
    };

    builder.add(
        "/api/v1/session",
        "post",
        "createControlSession",
        "Exchange a Control API Key for a Web session",
        Options::new().security(json!([{"controlApiKey": []}])),
    );
    builder.add(
        "/api/v1/session",
        "delete",
        "deleteControlSession",
        "End the current Web session",
        Options::new().security(json!([])),
    );
    add(
        &mut builder,
        "/api/v1/openapi.json",
        "get",
        "getControlOpenApi",
        "Read this OpenAPI document",
    );
    add(
        &mut builder,
        "/api/v1/servers",
        "get",
        "listServers",
        "List MCP servers",
    );
    builder.add(
        "/api/v1/servers",
        "post",
        "createServer",
        "Create an MCP server",
        Options::new().body().created(),
    );
    builder.add(
        "/api/v1/servers/{server_id}",
        "get",
        "getServer",
        "Get an MCP server",
        Options::new().parameters(vec![id_parameter("server_id")]),
    );
    builder.add(
        "/api/v1/servers/{server_id}",
        "patch",
        "updateServer",
        "Update an MCP server",
        Options::new()
            .body()
            .parameters(vec![id_parameter("server_id")]),
    );
    builder.add(
        "/api/v1/servers/{server_id}",
        "delete",
        "deleteServer",
        "Delete an MCP server",
        Options::new().parameters(vec![id_parameter("server_id")]),
    );
    for action in ["test", "enable", "disable", "refresh", "restart"] {
        builder.add(
            &format!("/api/v1/servers/{{server_id}}/{action}"),
            "post",
            &format!("{}Server", action),
            &format!("{} an MCP server", capitalize(action)),
            Options::new().parameters(vec![id_parameter("server_id")]),
        );
    }
    for view in ["capabilities", "status", "endpoint"] {
        builder.add(
            &format!("/api/v1/servers/{{server_id}}/{view}"),
            "get",
            &format!("getServer{}", capitalize(view)),
            &format!("Read server {view}"),
            Options::new().parameters(vec![id_parameter("server_id")]),
        );
    }
    builder.add(
        "/api/v1/servers/{server_id}/logs",
        "get",
        "getServerLogs",
        "Read server event logs",
        Options::new().parameters(vec![id_parameter("server_id"), limit_parameter()]),
    );
    builder.add(
        "/api/v1/servers/{server_id}/projection",
        "get",
        "getServerProjection",
        "Read tool visibility projection for a server",
        Options::new().parameters(vec![id_parameter("server_id")]),
    );
    builder.add(
        "/api/v1/servers/{server_id}/projection",
        "patch",
        "updateServerProjection",
        "Update tool visibility projection for a server",
        Options::new()
            .body()
            .parameters(vec![id_parameter("server_id")]),
    );

    add(
        &mut builder,
        "/api/v1/credentials",
        "get",
        "listCredentials",
        "List redacted upstream credentials",
    );
    builder.add(
        "/api/v1/credentials",
        "post",
        "createCredential",
        "Create an encrypted upstream credential",
        Options::new().body().created(),
    );
    builder.add(
        "/api/v1/credentials/{credential_id}",
        "get",
        "getCredential",
        "Get a redacted upstream credential",
        Options::new().parameters(vec![id_parameter("credential_id")]),
    );
    builder.add(
        "/api/v1/credentials/{credential_id}",
        "patch",
        "updateCredential",
        "Update an upstream credential",
        Options::new()
            .body()
            .parameters(vec![id_parameter("credential_id")]),
    );
    builder.add(
        "/api/v1/credentials/{credential_id}",
        "delete",
        "deleteCredential",
        "Delete an upstream credential",
        Options::new().parameters(vec![id_parameter("credential_id")]),
    );
    builder.add(
        "/api/v1/credentials/{credential_id}/test",
        "post",
        "testCredential",
        "Verify a credential against attached upstream servers",
        Options::new().parameters(vec![id_parameter("credential_id")]),
    );
    builder.add(
        "/api/v1/credentials/{credential_id}/authorize",
        "post",
        "authorizeCredential",
        "Start or resume upstream OAuth authorization",
        Options::new()
            .body()
            .parameters(vec![id_parameter("credential_id")]),
    );
    builder.add(
        "/api/v1/credentials/{credential_id}/revoke",
        "post",
        "revokeCredential",
        "Revoke an upstream OAuth credential",
        Options::new().parameters(vec![id_parameter("credential_id")]),
    );
    builder.add(
        "/api/v1/credentials/{credential_id}/reset-oauth-registration",
        "post",
        "resetCredentialClientRegistration",
        "Drop an OAuth client registration bound to another instance's origin while keeping tokens",
        Options::new().parameters(vec![id_parameter("credential_id")]),
    );

    // ── CLI plane ──────────────────────────────────────────────────────────
    builder.add(
        "/api/v1/nodes/{nodeId}/report",
        "post",
        "reportNodeStatus",
        "Record what a client machine reports about the servers placed on it (admin); a node server cannot be measured from the host",
        Options::new().body(),
    );
    add(
        &mut builder,
        "/api/v1/clis",
        "get",
        "listClis",
        "List registered CLIs",
    );
    builder.add(
        "/api/v1/clis/{id}/state",
        "get",
        "exportCliState",
        "Read one declared container volume of a hosted CLI as a base64 tar archive (admin; contains credentials)",
        Options::new().parameters(vec![id_parameter("id")]),
    );
    builder.add(
        "/api/v1/clis/{id}/state",
        "post",
        "importCliState",
        "Replace one declared container volume of a hosted CLI from a base64 tar archive (admin)",
        Options::new().body().parameters(vec![id_parameter("id")]),
    );
    builder.add(
        "/api/v1/clis",
        "post",
        "createCli",
        "Register a CLI (command or image, allow-list, probe, credential)",
        Options::new().body().created(),
    );
    builder.add(
        "/api/v1/clis/{cli_id}",
        "get",
        "getCli",
        "Fetch a CLI record",
        Options::new().parameters(vec![id_parameter("cli_id")]),
    );
    builder.add(
        "/api/v1/clis/{cli_id}",
        "patch",
        "updateCli",
        "Update a CLI record",
        Options::new()
            .body()
            .parameters(vec![id_parameter("cli_id")]),
    );
    builder.add(
        "/api/v1/clis/{cli_id}",
        "delete",
        "deleteCli",
        "Delete a CLI record",
        Options::new().parameters(vec![id_parameter("cli_id")]),
    );
    builder.add(
        "/cli/{slug}/exec",
        "post",
        "execCli",
        "Run a CLI: argv array only (never a shell string); streams NDJSON stdout/stderr frames and a final exit frame",
        Options::new()
            .body()
            .parameters(vec![json!({
                "name": "slug",
                "in": "path",
                "required": true,
                "schema": {"type": "string"}
            })])
            .security(json!([{"controlApiKey": []}])),
    );
    builder.add(
        "/cli/{slug}/status",
        "get",
        "cliStatus",
        "Run the CLI probe and return installed/version/loggedIn/lastCheckedAt",
        Options::new()
            .parameters(vec![json!({
                "name": "slug",
                "in": "path",
                "required": true,
                "schema": {"type": "string"}
            })])
            .security(json!([{"controlApiKey": []}])),
    );

    for kind in ["control", "access"] {
        let segment = if kind == "control" {
            "control-keys"
        } else {
            "access-keys"
        };
        let title = if kind == "control" {
            "Control API"
        } else {
            "MCP Access"
        };
        builder.add(
            &format!("/api/v1/{segment}"),
            "get",
            &format!("list{}Keys", capitalize(kind)),
            &format!("List {title} keys"),
            Options::new(),
        );
        builder.add(
            &format!("/api/v1/{segment}"),
            "post",
            &format!("create{}Key", capitalize(kind)),
            &format!("Create a {title} key"),
            Options::new().body().created(),
        );
        builder.add(
            &format!("/api/v1/{segment}/{{key_id}}"),
            "delete",
            &format!("revoke{}Key", capitalize(kind)),
            &format!("Revoke a {title} key"),
            Options::new().parameters(vec![id_parameter("key_id")]),
        );
    }

    add(
        &mut builder,
        "/api/v1/overview",
        "get",
        "getOverview",
        "Read the system overview",
    );
    builder.add(
        "/api/v1/events",
        "get",
        "listEvents",
        "Read system events, optionally filtered by hosting plane and level",
        Options::new().parameters(vec![
            limit_parameter(),
            json!({"name": "plane", "in": "query", "schema": {"type": "string", "enum": ["mcp", "cli"]}}),
            json!({"name": "level", "in": "query", "schema": {"type": "string", "enum": ["info", "warn", "error"]}}),
        ]),
    );
    builder.add(
        "/api/v1/calls",
        "get",
        "listCalls",
        "List tool call records (metadata only)",
        Options::new().parameters(vec![
            limit_parameter(),
            json!({"name": "offset", "in": "query", "schema": {"type": "integer", "minimum": 0, "default": 0}}),
            json!({"name": "server_id", "in": "query", "schema": {"type": "string"}}),
            json!({"name": "tool", "in": "query", "schema": {"type": "string"}}),
            json!({"name": "endpoint_type", "in": "query", "schema": {"type": "string", "enum": ["aggregate", "individual", "management", "cli"]}}),
            json!({"name": "principal_id", "in": "query", "schema": {"type": "string"}}),
            json!({"name": "status", "in": "query", "schema": {"type": "string", "enum": ["success", "tool_error", "protocol_error", "timeout", "cancelled", "rejected"]}}),
            json!({"name": "from", "in": "query", "schema": {"type": "string", "format": "date-time"}}),
            json!({"name": "to", "in": "query", "schema": {"type": "string", "format": "date-time"}}),
        ]),
    );
    builder.add(
        "/api/v1/calls/stats",
        "get",
        "getCallStats",
        "Aggregate tool call statistics",
        Options::new().parameters(vec![
            json!({"name": "server_id", "in": "query", "schema": {"type": "string"}}),
            json!({"name": "tool", "in": "query", "schema": {"type": "string"}}),
            json!({"name": "endpoint_type", "in": "query", "schema": {"type": "string", "enum": ["aggregate", "individual", "management", "cli"]}}),
            json!({"name": "from", "in": "query", "schema": {"type": "string", "format": "date-time"}}),
            json!({"name": "to", "in": "query", "schema": {"type": "string", "format": "date-time"}}),
        ]),
    );
    builder.add(
        "/api/v1/calls/series",
        "get",
        "getCallSeries",
        "Tool call counts bucketed over time for line charts",
        Options::new().parameters(vec![
            json!({"name": "bucket", "in": "query", "schema": {"type": "string", "description": "e.g. 30m, 1h, 6h, 1d (default 1h)"}}),
            json!({"name": "server_id", "in": "query", "schema": {"type": "string"}}),
            json!({"name": "tool", "in": "query", "schema": {"type": "string"}}),
            json!({"name": "endpoint_type", "in": "query", "schema": {"type": "string", "enum": ["aggregate", "individual", "management", "cli"]}}),
            json!({"name": "from", "in": "query", "schema": {"type": "string", "format": "date-time"}}),
            json!({"name": "to", "in": "query", "schema": {"type": "string", "format": "date-time"}}),
        ]),
    );
    add(
        &mut builder,
        "/api/v1/diagnostics",
        "get",
        "getDiagnostics",
        "Read system diagnostics",
    );
    builder.add(
        "/api/v1/servers/{id}/runtime",
        "get",
        "serverRuntime",
        "Materialize the launch environment of a stdio server",
        Options::new().parameters(vec![id_parameter("id")]),
    );
    builder.add(
        "/api/v1/config/export",
        "get",
        "exportConfig",
        "Export configuration or a restorable secret backup",
        Options::new().parameters(vec![json!({
            "name": "includeSecrets",
            "in": "query",
            "schema": {"type": "boolean", "default": false}
        })]),
    );
    builder.add(
        "/api/v1/config/import",
        "post",
        "importConfig",
        "Import a configuration backup: mode=create aborts on a slug the target has, mode=merge reuses credentials by name and skips existing records (admin)",
        Options::new().body(),
    );
    builder.add(
        "/api/v1/config/import-harness",
        "post",
        "importHarnessConfig",
        "Import a harness mcpServers config (JSON or TOML mcp_servers); secrets become encrypted credentials, entries that already reach ToolHome are returned as gateways, and body.node places stdio entries on a node (admin)",
        Options::new().body(),
    );
    add(
        &mut builder,
        "/api/v1/endpoints/aggregate",
        "get",
        "getAggregateEndpoint",
        "Read the aggregate MCP endpoint",
    );
    add(
        &mut builder,
        "/api/v1/market",
        "get",
        "listMarket",
        "List the curated market catalog with install state",
    );
    add(
        &mut builder,
        "/api/v1/market/updates",
        "get",
        "listMarketUpdates",
        "Compare installed versions against catalog pins (plus best-effort upstream latest)",
    );
    builder.add(
        "/api/v1/market/{entry_id}/update",
        "post",
        "updateMarketEntry",
        "Explicitly update an installed entry to the catalog pin; keeps credential and visibility, and refreshes the hosted target",
        Options::new().parameters(vec![json!({
            "name": "entry_id",
            "in": "path",
            "required": true,
            "schema": {"type": "string"}
        })]),
    );
    add(
        &mut builder,
        "/api/v1/market/installations",
        "get",
        "listMarketInstallations",
        "List recorded market installs (source, version, recipe)",
    );
    builder.add(
        "/api/v1/market/install/{job_id}",
        "get",
        "getMarketInstallJob",
        "Read an async market install job",
        Options::new().parameters(vec![json!({
            "name": "job_id",
            "in": "path",
            "required": true,
            "schema": {"type": "string"}
        })]),
    );
    builder.add(
        "/api/v1/market/{entry_id}/install",
        "post",
        "installMarketEntry",
        "Install a curated entry; returns a one-time action URL when a secret is required",
        Options::new().body().parameters(vec![json!({
            "name": "entry_id",
            "in": "path",
            "required": true,
            "schema": {"type": "string"}
        })]),
    );
    builder.add(
        "/api/v1/market/{entry_id}/uninstall",
        "post",
        "uninstallMarketEntry",
        "Uninstall a curated entry (admin)",
        Options::new().parameters(vec![json!({
            "name": "entry_id",
            "in": "path",
            "required": true,
            "schema": {"type": "string"}
        })]),
    );
    builder.add(
        "/api/v1/secure-actions/{action_id}",
        "get",
        "getSecureAction",
        "Read a pending secure action and its required secret fields",
        Options::new().parameters(vec![json!({
            "name": "action_id",
            "in": "path",
            "required": true,
            "schema": {"type": "string"}
        })]),
    );
    builder.add(
        "/api/v1/secure-actions/{action_id}/complete",
        "post",
        "completeSecureAction",
        "Complete a one-time secure action, storing secrets and resuming the install",
        Options::new().body().parameters(vec![json!({
            "name": "action_id",
            "in": "path",
            "required": true,
            "schema": {"type": "string"}
        })]),
    );
    builder.add(
        "/api/v1/control-keys",
        "post",
        "createControlKey",
        "Create a control key with an admin or agent scope",
        Options::new().body(),
    );

    json!({
        "openapi": "3.1.0",
        "info": {
            "title": "ToolHome Control API",
            "version": "0.1.0",
            "description": "Complete single-user management API for ToolHome.",
        },
        "servers": [{"url": public_url.as_str().trim_end_matches('/')}],
        "paths": Value::Object(builder.paths),
        "components": {
            "securitySchemes": {
                "controlApiKey": {
                    "type": "http",
                    "scheme": "bearer",
                    "bearerFormat": "tch_ctl_",
                },
                "controlSession": {
                    "type": "apiKey",
                    "in": "cookie",
                    "name": "mcp_home_session",
                },
            },
            "responses": {
                "BadRequest": problem_response("Request validation failed"),
                "Unauthorized": problem_response("Control credential required"),
                "NotFound": problem_response("Resource not found"),
                "Conflict": problem_response("Resource conflict"),
            },
        },
    })
}
