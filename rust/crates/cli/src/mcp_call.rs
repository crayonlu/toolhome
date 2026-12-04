//! `toolhome mcp-call` — call one MCP tool over the aggregate or per-server
//! endpoint and map the outcome to the CLI's exit codes.
//!
//! Port of `src/cli/mcp-call.ts`: 0 ok, 1 usage error, 2 the tool reported
//! `isError`, 3 the call could not be completed at all.

use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, CallToolResponse, Tool};
use rmcp::transport::streamable_http_client::{
    StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
};
use serde_json::{Value, json};

pub const USAGE_ERROR: i32 = 1;
pub const TOOL_ERROR: i32 = 2;
pub const TRANSPORT_ERROR: i32 = 3;

pub struct CallOutcome {
    pub exit_code: i32,
    pub result: Option<Value>,
    pub error: Option<String>,
}

struct NoopClient;

impl rmcp::ClientHandler for NoopClient {}

#[allow(clippy::too_many_arguments)]
pub async fn run(
    url: &str,
    server: Option<&str>,
    access_key: &str,
    tool: &str,
    args: Value,
    timeout_ms: u64,
) -> CallOutcome {
    let path = match server {
        Some(slug) => format!("/mcp/{slug}"),
        None => "/mcp".to_string(),
    };
    let endpoint = format!("{}{}", url.trim_end_matches('/'), path);
    let mut config = StreamableHttpClientTransportConfig::default();
    config.uri = endpoint.clone().into();
    config.allow_stateless = true;
    config.custom_headers.insert(
        http::HeaderName::from_static("authorization"),
        match http::HeaderValue::from_str(&format!("Bearer {access_key}")) {
            Ok(value) => value,
            Err(error) => {
                return CallOutcome {
                    exit_code: USAGE_ERROR,
                    result: None,
                    error: Some(error.to_string()),
                };
            }
        },
    );
    let transport = StreamableHttpClientTransport::with_client(reqwest::Client::new(), config);
    let connect = tokio::time::timeout(
        std::time::Duration::from_millis(timeout_ms.max(100)),
        NoopClient.serve(transport),
    )
    .await;
    let service = match connect {
        Ok(Ok(service)) => service,
        Ok(Err(error)) => {
            return CallOutcome {
                exit_code: TRANSPORT_ERROR,
                result: None,
                error: Some(format!("could not connect to {endpoint}: {error}")),
            };
        }
        Err(_) => {
            return CallOutcome {
                exit_code: TRANSPORT_ERROR,
                result: None,
                error: Some(format!("could not connect to {endpoint}: timed out")),
            };
        }
    };

    let mut params = CallToolRequestParams::default();
    params.name = tool.to_string().into();
    if let Some(object) = args.as_object() {
        params.arguments = Some(object.clone());
    }
    let response = service.peer().call_tool_once(params).await;
    let _ = service.cancel().await;

    match response {
        Ok(CallToolResponse::Complete(result)) => {
            let value = serde_json::to_value(&result).unwrap_or(Value::Null);
            let is_error = value["isError"].as_bool().unwrap_or(false);
            CallOutcome {
                exit_code: if is_error { TOOL_ERROR } else { 0 },
                result: Some(value),
                error: None,
            }
        }
        // A tool that asks for user input cannot be answered without a UI.
        Ok(CallToolResponse::InputRequired(_)) => CallOutcome {
            exit_code: TOOL_ERROR,
            result: None,
            error: Some("the tool requires input, which mcp-call cannot provide".into()),
        },
        Ok(_) => CallOutcome {
            exit_code: TOOL_ERROR,
            result: None,
            error: Some("the tool returned an unexpected response".into()),
        },
        Err(error) => CallOutcome {
            exit_code: TRANSPORT_ERROR,
            result: None,
            error: Some(format!("tools/call failed: {error}")),
        },
    }
}

/// Plain-text rendering: every text block, and one line per non-text block.
pub fn render_text(result: &Value) -> String {
    let mut lines = Vec::new();
    if let Some(content) = result["content"].as_array() {
        for block in content {
            match block["type"].as_str() {
                Some("text") => lines.push(block["text"].as_str().unwrap_or_default().to_string()),
                Some(kind) => lines.push(format!(
                    "[{kind} content omitted — use --json to see it in full]"
                )),
                None => {}
            }
        }
    }
    lines.join("\n")
}

pub fn tool_names(tools: &[Tool]) -> Vec<String> {
    tools.iter().map(|tool| tool.name.to_string()).collect()
}

pub fn empty_args() -> Value {
    json!({})
}
