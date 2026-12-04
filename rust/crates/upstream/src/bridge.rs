//! The bridge between one upstream connection and the downstream MCP session.
//!
//! While a downstream request is executing against an upstream, the upstream
//! may send requests *back* to the client it believes it is talking to
//! (sampling, roots, elicitation, or arbitrary extension requests) and
//! notifications (logging, resource updates, task status). This module
//! forwards all of them to the live downstream peer, applying the aggregate
//! endpoint's name/URI virtualization when the call came through the aggregate
//! endpoint.
//!
//! It also implements the legacy MRTR round shim: a legacy-era upstream
//! expresses multi-round input by sending in-flight requests during a call,
//! while a modern downstream expects `input_required` results. The round state
//! parks in-flight upstream requests, surfaces them as `input_required` rounds
//! downstream, and resolves them when the downstream echoes
//! `inputResponses` back with the round's `requestState`.

use std::collections::{BTreeMap, HashMap};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use rmcp::model::{
    ClientCapabilities, ClientConfig, ClientNotification, CreateMessageRequest,
    CreateMessageRequestParams, CreateMessageResult, CustomNotification, CustomRequest,
    ElicitRequest, ElicitRequestParams, ElicitResult, ErrorCode, ErrorData, InputRequiredResult,
    ListRootsRequest, ListRootsResult, LoggingMessageNotificationParam, NumberOrString,
    ProgressNotificationParam, ProgressToken, ReadResourceResponse,
    ResourceUpdatedNotificationParam, ServerNotification, ServerRequest, ServerResult,
    TaskStatusNotificationParams,
};
use rmcp::service::{
    NotificationContext, Peer, PeerRequestOptions, RequestContext, RoleClient, RoleServer,
};
use serde_json::Value;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::{Mutex, Notify, oneshot};

use crate::manager::UpstreamEvent;
use toolhome_core::error::AppError;
use toolhome_core::naming;

/// Which downstream endpoint a call arrived on; drives aggregate transforms.
#[derive(Debug, Clone)]
pub enum EndpointScope {
    /// Individual `/mcp/{slug}` endpoint: upstream names pass through.
    Individual,
    /// Aggregate `/mcp` endpoint: rewrite methods and content for `slug`.
    Aggregate(String),
}

impl EndpointScope {
    fn slug(&self) -> Option<&str> {
        match self {
            Self::Individual => None,
            Self::Aggregate(slug) => Some(slug),
        }
    }
}

/// The downstream session attached to one in-flight upstream request.
#[derive(Clone)]
pub struct BridgeContext {
    pub peer: Peer<RoleServer>,
    pub client_capabilities: ClientCapabilities,
    pub scope: EndpointScope,
    /// The downstream client's progress token, if it asked for progress.
    pub progress_token: Option<ProgressToken>,
    /// True when the downstream negotiated `2026-07-28` or newer.
    pub modern: bool,
    pub request_timeout: Duration,
    pub max_total_timeout: Duration,
}

impl BridgeContext {
    /// Rewrites an upstream→downstream request method/params for the endpoint.
    pub fn transform_request(
        &self,
        method: &str,
        params: Option<Value>,
    ) -> (String, Option<Value>) {
        match self.scope.slug() {
            None => (method.to_string(), params),
            Some(slug) => aggregate_request(method, params, slug),
        }
    }

    /// Rewrites an upstream→downstream notification for the endpoint.
    pub fn transform_notification(
        &self,
        method: &str,
        params: Option<Value>,
    ) -> (String, Option<Value>) {
        match self.scope.slug() {
            None => (method.to_string(), params),
            Some(slug) => aggregate_notification(method, params, slug),
        }
    }
}

/// Core server→client notification methods keep their wire names on the
/// aggregate endpoint; anything else is prefixed as an extension method.
const CORE_SERVER_NOTIFICATION_METHODS: [&str; 10] = [
    "notifications/cancelled",
    "notifications/progress",
    "notifications/message",
    "notifications/resources/updated",
    "notifications/resources/list_changed",
    "notifications/tools/list_changed",
    "notifications/prompts/list_changed",
    "notifications/subscriptions/acknowledged",
    "notifications/tasks/status",
    "notifications/tasks",
];

/// Core client request methods keep their wire names on the aggregate endpoint.
const CORE_CLIENT_REQUEST_METHODS: [&str; 4] = [
    "ping",
    "roots/list",
    "sampling/createMessage",
    "elicitation/create",
];

fn aggregate_request(method: &str, params: Option<Value>, slug: &str) -> (String, Option<Value>) {
    let method = if CORE_CLIENT_REQUEST_METHODS.contains(&method) {
        method.to_string()
    } else {
        naming::aggregate_extension_method(slug, method)
    };
    let params = params.map(|mut params| {
        naming::rewrite_aggregate_content(&mut params, slug);
        params
    });
    (method, params)
}

fn aggregate_notification(
    method: &str,
    params: Option<Value>,
    slug: &str,
) -> (String, Option<Value>) {
    let method = if CORE_SERVER_NOTIFICATION_METHODS.contains(&method) {
        method.to_string()
    } else {
        naming::aggregate_extension_method(slug, method)
    };
    let mut params = params.map(|mut params| {
        naming::rewrite_aggregate_content(&mut params, slug);
        params
    });
    if method == "notifications/resources/updated" {
        if let Some(uri) = params
            .as_ref()
            .and_then(|value| value.get("uri"))
            .and_then(Value::as_str)
            .map(str::to_string)
        {
            let virtual_uri = naming::virtual_resource_uri(slug, &uri);
            if let Some(params) = params.as_mut() {
                params["uri"] = Value::String(virtual_uri);
            }
        }
    }
    if method == "notifications/tasks/status" || method == "notifications/tasks" {
        if let Some(params) = params.as_mut() {
            naming::rewrite_aggregate_task(params, slug);
        }
    }
    (method, params)
}

fn protocol_error(message: impl Into<String>) -> ErrorData {
    ErrorData::new(ErrorCode::INTERNAL_ERROR, message.into(), None)
}

/// Maps a gateway app error onto the JSON-RPC error the downstream client
/// should see, preserving the invalid-params distinction the TypeScript
/// bridge uses.
fn app_to_protocol_error(error: AppError) -> ErrorData {
    let code = match error.code {
        toolhome_core::error::ErrorCode::InvalidInput
        | toolhome_core::error::ErrorCode::UnknownTool
        | toolhome_core::error::ErrorCode::NotFound => ErrorCode::INVALID_PARAMS,
        _ => ErrorCode::INTERNAL_ERROR,
    };
    ErrorData::new(code, error.message, None)
}

fn upstream_failure(message: impl Into<String>) -> AppError {
    AppError::new(
        toolhome_core::error::ErrorCode::UpstreamFailure,
        message.into(),
    )
}

/// A parked legacy-round input request waiting for downstream responses.
struct PendingInput {
    respond: oneshot::Sender<Value>,
    method: String,
    params: Option<Value>,
}

pub struct LegacyRoundState {
    pub method: String,
    inputs: Mutex<HashMap<String, PendingInput>>,
    input_signal: Notify,
    closed: AtomicBool,
    /// Resolves when the upstream call settles (result or error JSON).
    completion: Mutex<Option<Result<Value, AppError>>>,
    completion_signal: Notify,
    /// Aborts the upstream request when the round is cancelled or finished.
    pub cancel_upstream: tokio_util::sync::CancellationToken,
}

impl LegacyRoundState {
    pub async fn settle(&self, outcome: Result<Value, AppError>) {
        let mut completion = self.completion.lock().await;
        if completion.is_none() {
            *completion = Some(outcome);
            self.completion_signal.notify_one();
        }
    }
}

/// Shared per-connection bridge state the `ClientHandler` consults.
pub struct SlotBridge {
    /// The bridge context for the request currently executing on this slot.
    active: Mutex<Option<Arc<BridgeContext>>>,
    /// Maps rmcp's internal upstream progress token to the downstream token.
    progress_tokens: Mutex<HashMap<ProgressToken, Option<ProgressToken>>>,
    /// The active legacy round, when the current call drives one.
    legacy_round: Mutex<Option<Arc<LegacyRoundState>>>,
    /// The owning server, for event attribution.
    server_id: String,
    /// Event channel for upstream-originated changes.
    events: tokio::sync::RwLock<Option<UnboundedSender<UpstreamEvent>>>,
}

impl Default for SlotBridge {
    fn default() -> Self {
        Self::with_server(String::new())
    }
}

impl SlotBridge {
    pub fn with_server(server_id: String) -> Self {
        Self {
            active: Mutex::new(None),
            progress_tokens: Mutex::new(HashMap::new()),
            legacy_round: Mutex::new(None),
            server_id,
            events: tokio::sync::RwLock::new(None),
        }
    }

    pub async fn set_events(&self, events: Option<UnboundedSender<UpstreamEvent>>) {
        *self.events.write().await = events;
    }

    pub fn emit(&self, event: UpstreamEvent) {
        if let Ok(events) = self.events.try_read() {
            if let Some(events) = events.as_ref() {
                let _ = events.send(event.clone());
            }
        }
    }

    pub async fn set_active(&self, context: Option<Arc<BridgeContext>>) {
        *self.active.lock().await = context;
    }

    pub async fn set_legacy_round(&self, round: Option<Arc<LegacyRoundState>>) {
        *self.legacy_round.lock().await = round;
    }

    pub async fn active(&self) -> Option<Arc<BridgeContext>> {
        self.active.lock().await.clone()
    }

    async fn require_active(&self) -> Result<Arc<BridgeContext>, ErrorData> {
        self.active.lock().await.clone().ok_or_else(|| {
            protocol_error(
                "The upstream requested a client capability outside an active MCP request",
            )
        })
    }

    pub async fn register_progress_token(
        &self,
        upstream: ProgressToken,
        downstream: Option<ProgressToken>,
    ) {
        self.progress_tokens
            .lock()
            .await
            .insert(upstream, downstream);
    }

    pub async fn unregister_progress_token(&self, upstream: &ProgressToken) {
        self.progress_tokens.lock().await.remove(upstream);
    }

    pub async fn downstream_progress_token(
        &self,
        upstream: &ProgressToken,
    ) -> Option<ProgressToken> {
        self.progress_tokens
            .lock()
            .await
            .get(upstream)
            .cloned()
            .flatten()
    }
}

/// rmcp `ClientHandler` bound to one connection slot: forwards every
/// server→client surface to the downstream session through the slot bridge.
#[derive(Clone)]
pub struct BridgeHandler {
    bridge: Arc<SlotBridge>,
    info: ClientConfig,
}

impl BridgeHandler {
    pub async fn new(
        bridge: Arc<SlotBridge>,
        client_capabilities: ClientCapabilities,
        events: Option<UnboundedSender<UpstreamEvent>>,
    ) -> Self {
        bridge.set_events(events).await;
        let mut capabilities = ClientCapabilities::default();
        if client_capabilities.roots.is_some() {
            capabilities.roots = Some(Default::default());
        }
        if client_capabilities.sampling.is_some() {
            capabilities.sampling = Some(Default::default());
        }
        if client_capabilities.elicitation.is_some() {
            capabilities.elicitation = Some(Default::default());
        }
        if client_capabilities.supports_tasks() {
            capabilities.extensions = client_capabilities.extensions.clone();
        }
        let info = ClientConfig::new(
            capabilities,
            rmcp::model::Implementation::new("toolhome", "0.1.0"),
        );
        Self { bridge, info }
    }
}

impl rmcp::ClientHandler for BridgeHandler {
    fn get_info(&self) -> ClientConfig {
        self.info.clone()
    }

    async fn create_message(
        &self,
        params: CreateMessageRequestParams,
        _context: RequestContext<RoleClient>,
    ) -> Result<CreateMessageResult, ErrorData> {
        // The parked wire shape is {method, params}; pass the inner params
        // (including _meta) so the untyped InputRequest round-trips.
        let inner =
            serde_json::to_value(&params).map_err(|error| protocol_error(error.to_string()))?;
        let value = bridge_input_request(&self.bridge, "sampling/createMessage", Some(inner))
            .await
            .map_err(app_to_protocol_error)?;
        serde_json::from_value(value).map_err(|error| protocol_error(error.to_string()))
    }

    async fn list_roots(
        &self,
        _context: RequestContext<RoleClient>,
    ) -> Result<ListRootsResult, ErrorData> {
        let value = bridge_input_request(&self.bridge, "roots/list", None)
            .await
            .map_err(app_to_protocol_error)?;
        serde_json::from_value(value).map_err(|error| protocol_error(error.to_string()))
    }

    async fn create_elicitation(
        &self,
        request: ElicitRequestParams,
        _context: RequestContext<RoleClient>,
    ) -> Result<ElicitResult, ErrorData> {
        let inner =
            serde_json::to_value(&request).map_err(|error| protocol_error(error.to_string()))?;
        let value = bridge_input_request(&self.bridge, "elicitation/create", Some(inner))
            .await
            .map_err(app_to_protocol_error)?;
        serde_json::from_value(value).map_err(|error| protocol_error(error.to_string()))
    }

    async fn on_custom_request(
        &self,
        request: CustomRequest,
        _context: RequestContext<RoleClient>,
    ) -> Result<rmcp::model::CustomResult, ErrorData> {
        let value = bridge_input_request(&self.bridge, &request.method, request.params)
            .await
            .map_err(app_to_protocol_error)?;
        Ok(rmcp::model::CustomResult(value))
    }

    async fn on_progress(
        &self,
        mut notification: ProgressNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) {
        let Ok(active) = self.bridge.require_active().await else {
            return;
        };
        let Some(downstream) = self
            .bridge
            .downstream_progress_token(&notification.progress_token)
            .await
        else {
            return;
        };
        notification.progress_token = downstream;
        let _ = active.peer.notify_progress(notification).await;
    }

    async fn on_logging_message(
        &self,
        notification: LoggingMessageNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) {
        forward_notification(&self.bridge, "notifications/message", Some(notification)).await;
    }

    async fn on_resource_updated(
        &self,
        notification: ResourceUpdatedNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) {
        let uri = notification.uri.clone();
        self.bridge.emit(UpstreamEvent::ResourceUpdated {
            server_id: self.bridge.server_id.clone(),
            uri,
        });
        forward_notification(
            &self.bridge,
            "notifications/resources/updated",
            Some(notification),
        )
        .await;
    }

    async fn on_tool_list_changed(&self, _context: NotificationContext<RoleClient>) {
        self.bridge.emit(UpstreamEvent::ToolsChanged {
            server_id: self.bridge.server_id.clone(),
        });
    }

    async fn on_prompt_list_changed(&self, _context: NotificationContext<RoleClient>) {
        self.bridge.emit(UpstreamEvent::PromptsChanged {
            server_id: self.bridge.server_id.clone(),
        });
    }

    async fn on_resource_list_changed(&self, _context: NotificationContext<RoleClient>) {
        self.bridge.emit(UpstreamEvent::ResourcesChanged {
            server_id: self.bridge.server_id.clone(),
        });
    }

    async fn on_custom_notification(
        &self,
        notification: CustomNotification,
        _context: NotificationContext<RoleClient>,
    ) {
        forward_notification(&self.bridge, &notification.method, notification.params).await;
    }

    async fn on_task_status(
        &self,
        notification: TaskStatusNotificationParams,
        _context: NotificationContext<RoleClient>,
    ) {
        let Some(active) = self.bridge.active().await else {
            return;
        };
        // Modern contexts receive task status through the task lifecycle; only
        // legacy downstream sessions need the notification forwarded (the
        // TypeScript adapter applies the same rule).
        if active.modern {
            return;
        }
        forward_notification(
            &self.bridge,
            "notifications/tasks/status",
            Some(notification),
        )
        .await;
    }
}

/// Sends one server→client request to the downstream peer; the raw result JSON
/// is returned after restoring aggregate content, ready for typed parsing.
async fn send_client_request(
    active: &Arc<BridgeContext>,
    request: ServerRequest,
) -> Result<Value, ErrorData> {
    let mut options = PeerRequestOptions::no_options();
    options.timeout = Some(active.request_timeout);
    options.max_total_timeout = Some(active.max_total_timeout);
    options.reset_timeout_on_progress = active.request_timeout > Duration::ZERO;
    let handle = active
        .peer
        .send_cancellable_request(request, options)
        .await
        .map_err(|error| protocol_error(error.to_string()))?;
    let result = handle
        .await_response()
        .await
        .map_err(|error| protocol_error(error.to_string()))?;
    let mut value =
        serde_json::to_value(&result).map_err(|error| protocol_error(error.to_string()))?;
    if let Some(slug) = active.scope.slug() {
        naming::restore_aggregate_content(&mut value, slug);
    }
    Ok(value)
}

/// Forwards an upstream notification to the downstream peer with transforms.
async fn forward_notification<P: serde::Serialize>(
    bridge: &Arc<SlotBridge>,
    method: &str,
    params: Option<P>,
) {
    let Some(active) = bridge.active().await else {
        return;
    };
    let raw = params.and_then(|params| serde_json::to_value(params).ok());
    let (method, params) = active.transform_notification(method, raw);
    let notification = ServerNotification::CustomNotification(CustomNotification {
        method,
        params,
        extensions: Default::default(),
    });
    let _ = active.peer.send_notification(notification).await;
}

pub const LEGACY_ROUND_STATE_PREFIX: &str = "toolhome-legacy-round:";

/// Extracts the round id from a gateway-issued legacy requestState.
pub fn legacy_round_id(request_state: &str) -> Option<&str> {
    request_state
        .strip_prefix(LEGACY_ROUND_STATE_PREFIX)
        .filter(|id| !id.is_empty())
}

/// A legacy round driven through the gateway: parked in-flight inputs surfaced
/// downstream as `input_required` rounds.
pub struct LegacyRound {
    pub id: String,
    pub state: Arc<LegacyRoundState>,
}

impl LegacyRound {
    pub fn new(method: &str, cancel_upstream: tokio_util::sync::CancellationToken) -> Self {
        Self {
            id: toolhome_core::models::new_id(),
            state: Arc::new(LegacyRoundState {
                method: method.to_string(),
                inputs: Mutex::new(HashMap::new()),
                input_signal: Notify::new(),
                closed: AtomicBool::new(false),
                completion: Mutex::new(None),
                completion_signal: Notify::new(),
                cancel_upstream,
            }),
        }
    }

    pub fn request_state(&self) -> String {
        format!("{}{}", LEGACY_ROUND_STATE_PREFIX, self.id)
    }

    pub fn state(&self) -> Arc<LegacyRoundState> {
        self.state.clone()
    }

    /// Resolves parked in-flight requests with the downstream's responses.
    pub async fn resume(&self, input_responses: BTreeMap<String, Value>) {
        let mut inputs = self.state.inputs.lock().await;
        for (key, response) in input_responses {
            if let Some(pending) = inputs.remove(&key) {
                let _ = pending.respond.send(response);
            }
        }
    }

    fn finish(&self) {
        self.state.closed.store(true, Ordering::SeqCst);
        self.state.cancel_upstream.cancel();
    }

    /// Drives the round loop: waits for the upstream call to settle or for
    /// parked inputs to appear, then returns the next downstream outcome.
    pub async fn next_outcome(&self) -> Result<LegacyRoundOutcome, AppError> {
        let state = &self.state;
        loop {
            if state.closed.load(Ordering::SeqCst) {
                return Err(AppError::new(
                    toolhome_core::error::ErrorCode::InvalidInput,
                    "Legacy input round is closed".to_string(),
                ));
            }
            let parked = {
                let inputs = state.inputs.lock().await;
                if inputs.is_empty() {
                    None
                } else {
                    Some(
                        inputs
                            .iter()
                            .map(|(key, input)| {
                                let mut request = serde_json::json!({ "method": input.method });
                                if let Some(params) = input.params.clone() {
                                    request["params"] = params;
                                }
                                (key.clone(), request)
                            })
                            .collect::<BTreeMap<String, Value>>(),
                    )
                }
            };
            if let Some(input_requests) = parked {
                return Ok(LegacyRoundOutcome::InputRequests {
                    input_requests,
                    request_state: self.request_state(),
                });
            }
            let completion_ready = state.completion_signal.notified();
            tokio::pin!(completion_ready);
            let completion = state.completion.lock().await;
            if let Some(outcome) = completion.as_ref() {
                let outcome = outcome.clone();
                drop(completion);
                self.finish();
                return Ok(match outcome {
                    Ok(value) => LegacyRoundOutcome::Complete(value),
                    Err(error) => LegacyRoundOutcome::Error(error),
                });
            }
            drop(completion);
            let input_ready = state.input_signal.notified();
            tokio::pin!(input_ready);
            tokio::select! {
                _ = completion_ready.as_mut() => {}
                _ = input_ready.as_mut() => {}
                _ = state.cancel_upstream.cancelled() => {
                    self.finish();
                    return Err(AppError::new(
                        toolhome_core::error::ErrorCode::InvalidInput,
                        "Downstream request was cancelled".to_string(),
                    ));
                }
            }
        }
    }
}

/// Outcome of one legacy round iteration.
pub enum LegacyRoundOutcome {
    /// The upstream call finished; the value is the raw result JSON.
    Complete(Value),
    /// The upstream call failed.
    Error(AppError),
    /// In-flight inputs parked, ready for a downstream round trip.
    InputRequests {
        input_requests: BTreeMap<String, Value>,
        request_state: String,
    },
}

/// Forwards an upstream in-flight request (sampling/roots/elicitation/other)
/// to the downstream session, parking it in the active legacy round when one
/// is running and forwarding in-flight otherwise.
pub async fn bridge_input_request(
    bridge: &Arc<SlotBridge>,
    method: &str,
    params: Option<Value>,
) -> Result<Value, AppError> {
    let round = bridge.legacy_round.lock().await.clone();
    let active = bridge
        .require_active()
        .await
        .map_err(|error| upstream_failure(error.message.to_string()))?;
    let (method, params) = active.transform_request(method, params);
    if let Some(round) = round.filter(|round| !round.closed.load(Ordering::SeqCst)) {
        let key = format!("input-{}", toolhome_core::models::new_id());
        let (respond, receive) = oneshot::channel();
        round.inputs.lock().await.insert(
            key,
            PendingInput {
                respond,
                method,
                params,
            },
        );
        round.input_signal.notify_one();
        let value = receive
            .await
            .map_err(|_| upstream_failure("Legacy input round was closed"))?;
        return Ok(value);
    }
    let forwarded = ServerRequest::CustomRequest(CustomRequest {
        method,
        params,
        extensions: Default::default(),
    });
    send_client_request(&active, forwarded)
        .await
        .map_err(|error| upstream_failure(error.message.to_string()))
}

/// The typed result shapes the gateway understands from an upstream call.
pub enum UpstreamReply {
    /// A completed result of any shape, serialized as raw JSON.
    Complete(Value),
    /// SEP-2322 `input_required` from a modern upstream.
    InputRequired(InputRequiredResult),
    /// SEP-2663 `resultType: "task"` handle from a modern upstream.
    Task(Value),
}

impl UpstreamReply {
    pub fn into_value(self) -> Value {
        match self {
            Self::Complete(value) => value,
            Self::InputRequired(result) => serde_json::to_value(&result).unwrap_or(Value::Null),
            Self::Task(value) => value,
        }
    }
}

/// Parses an upstream `ServerResult` into the shapes the gateway drives.
pub fn parse_upstream_result(result: ServerResult) -> UpstreamReply {
    match result {
        ServerResult::CallToolResult(result) => {
            UpstreamReply::Complete(serde_json::to_value(&result).unwrap_or(Value::Null))
        }
        ServerResult::InputRequiredResult(result) => UpstreamReply::InputRequired(result),
        ServerResult::CreateTaskResult(result) => {
            UpstreamReply::Task(serde_json::to_value(&result).unwrap_or(Value::Null))
        }
        ServerResult::CustomResult(result) => UpstreamReply::Complete(result.0),
        other => UpstreamReply::Complete(serde_json::to_value(&other).unwrap_or(Value::Null)),
    }
}

/// Adds an upstream MRTR retry onto raw params: the upstream's `requestState`
/// and the fulfilled `inputResponses`.
pub fn with_mrtr_retry(
    params: &mut Value,
    request_state: Option<String>,
    input_responses: Option<BTreeMap<String, Value>>,
) {
    let object = params.as_object_mut().expect("MRTR params are an object");
    if let Some(state) = request_state {
        object.insert("requestState".into(), Value::String(state));
    }
    if let Some(responses) = input_responses.filter(|responses| !responses.is_empty()) {
        object.insert(
            "inputResponses".into(),
            Value::Object(responses.into_iter().collect()),
        );
    }
}

/// Extracts `requestState`/`inputResponses` from raw params JSON, removing
/// them so they are never forwarded verbatim.
pub fn take_mrtr_fields(params: &mut Value) -> (Option<String>, Option<BTreeMap<String, Value>>) {
    let object = match params.as_object_mut() {
        Some(object) => object,
        None => return (None, None),
    };
    let request_state = object
        .remove("requestState")
        .and_then(|value| value.as_str().map(str::to_string));
    let input_responses = object.remove("inputResponses").and_then(|value| {
        value
            .as_object()
            .map(|object| object.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
    });
    (request_state, input_responses)
}

/// Unused placeholder kept for typed imports.
pub type PromptReply = ReadResourceResponse;
