//! MCP data plane: one aggregated endpoint and one endpoint per server, both
//! served by rmcp's streamable HTTP transport.
//!
//! The aggregate endpoint applies reversible name/resource virtualization and
//! pages a stable catalog; the per-server endpoint preserves upstream names.
//! Compact mode replaces the full tool list with `search`/`exec`.
//!
//! Every upstream bridge the TypeScript data plane implements is ported here:
//! MRTR `input_required` rounds (with the legacy shim for 2025-era downstream
//! sessions), SEP-2663 Tasks (`tasks/get|update|cancel`, `resultType: "task"`
//! handles and task-augmented calls), MCP Apps `ui://` resource routing,
//! sampling/roots/elicitation forwarding, and the prompts/resources/
//! completions/logging surfaces.

pub mod compact;
pub mod state;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ClientCapabilities,
    CompleteRequestParams, CompleteResult, CreateTaskResult, CustomNotification, CustomRequest,
    CustomResult, ErrorCode, ErrorData, GetPromptRequestParams, GetPromptResponse, GetPromptResult,
    InputRequiredResult, JsonObject, ListPromptsResult, ListResourceTemplatesResult,
    ListResourcesResult, ListToolsResult, LoggingLevel, LoggingMessageNotificationParam,
    MetaObject, PaginatedRequestParams, Prompt, ProtocolVersion, ReadResourceRequestParams,
    ReadResourceResponse, ReadResourceResult, Resource, ResourceTemplate,
    ResourceUpdatedNotification, ResourceUpdatedNotificationParam, ServerCapabilities,
    ServerConfig, ServerNotification, ServerResult, SetLevelRequestParams, SubscribeRequestParams,
    SubscriptionFilter, Tool, UnsubscribeRequestParams,
};
use rmcp::service::{
    NotificationContext, RequestContext, RoleServer, SubscriptionContext, SubscriptionSink,
};
use serde_json::{Map, Value};
use tokio::sync::{Mutex, broadcast};

use toolhome_core::config::McpToolMode;
use toolhome_core::error::{AppError, ErrorCode as CoreErrorCode};
use toolhome_core::models::{
    CapabilitySnapshot, EndpointType, PrincipalKind, ProtocolEra, ServerRecord, ToolCallRecord,
    ToolCallStatus, new_id, now,
};
use toolhome_core::naming;
use toolhome_core::stable_json;
use toolhome_crypto::{CursorCodec, CursorPayload};
use toolhome_store::SqliteStore;
use toolhome_upstream::{
    BridgeContext, EndpointScope, UpstreamEvent, UpstreamManager, UpstreamReply, UpstreamRequest,
    legacy_round_id, take_mrtr_fields, with_mrtr_retry,
};

use state::{GatewayRequestState, RequestStateCodec};

use compact::{COMPACT_BUDGET_BYTES, CompactCatalog};

pub const PAGE_SIZE: usize = 100;
/// The TypeScript gateway refuses unbounded upstream pagination walks.
pub const MAX_LIST_PAGES: usize = 256;
/// rmcp's default MRTR round cap (`DEFAULT_MRTR_MAX_ROUNDS`).
pub const MRTR_MAX_ROUNDS: usize = 10;
/// Signed request states live for one day, like the TypeScript codec.
pub const REQUEST_STATE_TTL_SECS: u64 = 86_400;

/// Who is calling. It is attached by the control layer after authentication.
#[derive(Debug, Clone)]
pub struct Principal {
    pub id: String,
    pub kind: PrincipalKind,
}

impl Principal {
    pub fn local() -> Self {
        Self {
            id: "local".into(),
            kind: PrincipalKind::AccessKey,
        }
    }
}

/// The per-request SEP-2663 `task` augmentation captured by the control
/// middleware (rmcp's typed params drop the `task` field).
#[derive(Debug, Clone, Default)]
pub struct TaskCaptures {
    pub captures: HashMap<String, Value>,
}

impl TaskCaptures {
    pub fn take(&self, id: &rmcp::model::NumberOrString) -> Option<Value> {
        self.captures.get(&request_id_key(id)).cloned()
    }
}

fn request_id_key(id: &rmcp::model::NumberOrString) -> String {
    match id {
        rmcp::model::NumberOrString::Number(number) => number.to_string(),
        rmcp::model::NumberOrString::String(text) => text.to_string(),
    }
}

/// One downstream notification sink: either an rmcp subscription stream, or a
/// channel the control layer drains into its own SSE response (the rmcp tower
/// cannot stream notifications for an open-ended handler on the stateless
/// path, so `subscriptions/listen` is served by the control plane).
pub enum NotificationSink {
    Rmcp(SubscriptionSink),
    Channel {
        id: String,
        /// The request id echoed as `_meta.subscriptionId`, type preserved so
        /// numeric ids keep matching the downstream's correlation check.
        subscription_id: serde_json::Value,
        sender: tokio::sync::mpsc::UnboundedSender<String>,
    },
}

impl NotificationSink {
    pub fn id(&self) -> String {
        match self {
            Self::Rmcp(sink) => sink.id().to_string(),
            Self::Channel { id, .. } => id.clone(),
        }
    }
}

/// A downstream subscription stream registered for notification push.
pub struct SubscriptionRegistration {
    pub sink: NotificationSink,
    pub filter: SubscriptionFilter,
    pub slug: Option<String>,
}

/// Shared gateway state. One instance serves every endpoint.
/// The MCP `serverInfo.version` the TypeScript plane publishes. It is a fixed
/// protocol identity (`0.1.0`), deliberately independent of the package version
/// the root banner reports.
pub const SERVER_INFO_VERSION: &str = "0.1.0";

pub struct Gateway {
    pub store: SqliteStore,
    pub upstreams: Arc<UpstreamManager>,
    pub cursors: CursorCodec,
    pub mode: McpToolMode,
    pub state_codec: RequestStateCodec,
    /// `host` or `local` scope; local serves snapshot mirrors to
    /// zero-capability clients.
    pub scope: GatewayScope,
    sinks: Mutex<Vec<SubscriptionRegistration>>,
    events: broadcast::Sender<UpstreamEvent>,
    /// Counts upstream-originated events fanned through the sink registry;
    /// exposed for end-to-end verification of the event pipeline.
    delivered_events: std::sync::atomic::AtomicUsize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GatewayScope {
    Host,
    Local,
}

impl Gateway {
    pub fn new(
        store: SqliteStore,
        upstreams: Arc<UpstreamManager>,
        mode: McpToolMode,
        master_key: &str,
    ) -> Self {
        let (events, _) = broadcast::channel(256);
        Self {
            store,
            upstreams,
            cursors: CursorCodec::new("gateway-cursor"),
            mode,
            state_codec: RequestStateCodec::new(master_key),
            scope: GatewayScope::Host,
            sinks: Mutex::new(Vec::new()),
            events,
            delivered_events: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    pub fn with_scope(mut self, scope: GatewayScope) -> Self {
        self.scope = scope;
        self
    }

    /// Subscribes the gateway to upstream manager events so downstream
    /// subscription sinks receive list-changed and resource updates.
    pub fn wire_upstream_events(self: &Arc<Self>) {
        let gateway = self.clone();
        self.upstreams
            .subscribe(Arc::new(move |event| gateway.publish_event(event)));
        // One fan-out task per gateway: every published event reaches each
        // registered sink exactly once, regardless of how many sinks exist.
        let mut events = self.events.subscribe();
        let dispatcher = self.clone();
        tokio::spawn(async move {
            let gateway = dispatcher;
            loop {
                match events.recv().await {
                    Ok(event) => gateway.deliver_event(&event).await,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                }
            }
        });
    }

    pub fn publish_event(&self, event: UpstreamEvent) {
        self.delivered_events
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let _ = self.events.send(event);
    }

    /// Fans one upstream event out to every subscription sink whose accepted
    /// filter matches; aggregate sinks rewrite payloads for their endpoint.
    /// Number of upstream-originated events that reached the gateway fan-out.
    pub fn delivered_events(&self) -> usize {
        self.delivered_events
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub async fn deliver_event(&self, event: &UpstreamEvent) {
        let (method, params) = match event {
            UpstreamEvent::ToolsChanged { .. } => ("notifications/tools/list_changed", None),
            UpstreamEvent::PromptsChanged { .. } => ("notifications/prompts/list_changed", None),
            UpstreamEvent::ResourcesChanged { .. } => {
                ("notifications/resources/list_changed", None)
            }
            UpstreamEvent::ResourceUpdated { uri, .. } => {
                ("notifications/resources/updated", Some(uri.clone()))
            }
            UpstreamEvent::ConnectionClosed { .. } => return,
        };
        let sinks = self.sinks.lock().await;
        let mut dead_ids: Vec<String> = Vec::new();
        for registration in sinks.iter() {
            let accepted = &registration.filter;
            let wanted = match event {
                UpstreamEvent::ToolsChanged { .. } => accepted.tools_list_changed == Some(true),
                UpstreamEvent::PromptsChanged { .. } => accepted.prompts_list_changed == Some(true),
                UpstreamEvent::ResourcesChanged { .. } => {
                    accepted.resources_list_changed == Some(true)
                }
                UpstreamEvent::ResourceUpdated { .. } => accepted
                    .resource_subscriptions
                    .as_ref()
                    .is_some_and(|list| !list.is_empty()),
                UpstreamEvent::ConnectionClosed { .. } => false,
            };
            if !wanted {
                continue;
            }
            let mut params = params.clone();
            if let Some(uri) = params.as_mut() {
                if matches!(event, UpstreamEvent::ResourceUpdated { .. }) {
                    let rewritten = match &registration.slug {
                        Some(slug) => naming::virtual_resource_uri(slug, uri),
                        None => uri.clone(),
                    };
                    *uri = rewritten;
                }
            }
            let delivered = match &registration.sink {
                NotificationSink::Rmcp(sink) => {
                    sink.send(build_notification(method, params)).await.is_ok()
                }
                NotificationSink::Channel {
                    subscription_id,
                    sender,
                    ..
                } => {
                    let mut params_value = match params.clone() {
                        Some(value) => {
                            serde_json::to_value(value).unwrap_or(serde_json::Value::Null)
                        }
                        None => serde_json::Value::Object(serde_json::Map::new()),
                    };
                    if let Some(object) = params_value.as_object_mut() {
                        object.insert(
                            "_meta".into(),
                            serde_json::json!({
                                "io.modelcontextprotocol/subscriptionId": subscription_id,
                            }),
                        );
                    } else {
                        params_value = serde_json::json!({
                            "_meta": {"io.modelcontextprotocol/subscriptionId": subscription_id},
                        });
                    }
                    let envelope = serde_json::json!({
                        "jsonrpc": "2.0",
                        "method": method,
                        "params": params_value,
                    });
                    sender.send(envelope.to_string()).is_ok()
                }
            };
            if !delivered {
                dead_ids.push(registration.sink.id());
            }
        }
        drop(sinks);
        if !dead_ids.is_empty() {
            let mut sinks = self.sinks.lock().await;
            sinks.retain(|registration| !dead_ids.contains(&registration.sink.id()));
        }
    }

    /// Registers a downstream subscription sink for notification push.
    pub async fn register_sink(&self, registration: SubscriptionRegistration) {
        self.sinks.lock().await.push(registration);
    }

    /// Enabled servers this process can reach, with their last known snapshots.
    pub async fn entries(&self) -> Result<Vec<(ServerRecord, Arc<CapabilitySnapshot>)>, AppError> {
        let mut entries = Vec::new();
        for server in self.store.list_servers().await? {
            if !server.enabled || !server.is_host_hosted() {
                continue;
            }
            if let Some(snapshot) = self.store.get_snapshot(&server.id).await? {
                entries.push((server, snapshot));
            }
        }
        entries.sort_by(|left, right| left.0.slug.cmp(&right.0.slug));
        Ok(entries)
    }

    fn catalog_key(entries: &[(ServerRecord, Arc<CapabilitySnapshot>)]) -> String {
        let value = serde_json::json!(
            entries
                .iter()
                .map(|(server, snapshot)| [&server.id, &snapshot.fingerprint])
                .collect::<Vec<_>>()
        );
        stable_json::fingerprint(&value)
    }

    async fn catalog(&self) -> Result<CompactCatalog, AppError> {
        let entries = self.entries().await?;
        let projections = self.store.get_projection_index().await?;
        let rows: Vec<(ServerRecord, CapabilitySnapshot)> = entries
            .iter()
            .map(|(server, snapshot)| (server.clone(), (**snapshot).clone()))
            .collect();
        Ok(CompactCatalog::from_snapshots(&rows, &|id, tool| {
            projections.is_visible(id, tool)
        }))
    }

    // ---------------------------------------------------------------- lists

    /// `tools/list`: compact replaces the surface; the aggregate endpoint walks
    /// every live upstream (salvaging last-known-good snapshots on failure),
    /// applies visibility + virtualization and pages locally; the individual
    /// endpoint forwards the cursor upstream.
    pub async fn list_tools(
        &self,
        slug: Option<&str>,
        cursor: Option<String>,
        context: &RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, AppError> {
        if matches!(self.mode, McpToolMode::Compact) && slug.is_none() {
            return Ok(ListToolsResult::with_all_items(compact_tools()));
        }
        match slug {
            Some(slug) => {
                let server = self.enabled_server(slug).await?;
                let mut params = serde_json::json!({});
                if let Some(cursor) = cursor {
                    params["cursor"] = Value::String(cursor);
                }
                let reply = self
                    .upstream_call_simple(context, &server, "tools/list", params)
                    .await?;
                let value = reply_into_value(reply);
                let result: ListToolsResult = serde_json::from_value(value)
                    .map_err(|error| upstream_shape_error("tools/list", error))?;
                Ok(result)
            }
            None => {
                let entries = self.entries().await?;
                let projections = self.store.get_projection_index().await?;
                let mut tools: Vec<Tool> = Vec::new();
                let mut failed_servers: Vec<String> = Vec::new();
                let mut stale_servers: Vec<String> = Vec::new();
                for (server, snapshot) in &entries {
                    if snapshot
                        .capabilities
                        .get("tools")
                        .is_none_or(Value::is_null)
                    {
                        continue;
                    }
                    match self.upstreams.list_tools(server).await {
                        Ok(listed) => {
                            for tool in listed {
                                if !projections.is_visible(&server.id, &tool.name) {
                                    continue;
                                }
                                let mut value = serde_json::to_value(&tool)
                                    .map_err(|error| internal_error(error.to_string()))?;
                                naming::rewrite_aggregate_tool_meta(&mut value, &server.slug);
                                let mut tool: Tool = serde_json::from_value(value)
                                    .map_err(|error| internal_error(error.to_string()))?;
                                tool.name =
                                    naming::aggregate_tool_name(&server.slug, &tool.name).into();
                                tools.push(tool);
                            }
                        }
                        Err(_) => {
                            // Last known good snapshot keeps the catalog stable
                            // across a transient upstream failure.
                            let salvaged: Vec<Tool> = snapshot
                                .tools
                                .iter()
                                .filter(|tool| projections.is_visible(&server.id, &tool.name))
                                .cloned()
                                .collect();
                            if salvaged.is_empty() {
                                failed_servers.push(server.slug.clone());
                            } else {
                                for mut tool in salvaged {
                                    tool.name =
                                        naming::aggregate_tool_name(&server.slug, &tool.name)
                                            .into();
                                    tools.push(tool);
                                }
                                stale_servers.push(server.slug.clone());
                            }
                        }
                    }
                }
                if !failed_servers.is_empty() && failed_servers.len() == entries.len() {
                    return Err(AppError::new(
                        CoreErrorCode::CatalogUnavailable,
                        String::from("Every upstream failed to list capabilities"),
                    ));
                }
                tools.sort_by(|left, right| left.name.cmp(&right.name));
                let key = Self::catalog_key(&entries);
                let page = self.page(tools, cursor, &key)?;
                let mut result = ListToolsResult::with_all_items(page.items);
                result.next_cursor = page.next_cursor.map(Into::into);
                let mut meta = MetaObject::default();
                meta.0.insert(
                    "toolhome/server-count".into(),
                    Value::from(entries.len() as u64),
                );
                if !failed_servers.is_empty() {
                    meta.0.insert(
                        "toolhome/failed-servers".into(),
                        Value::Array(
                            failed_servers
                                .into_iter()
                                .map(Value::String)
                                .collect::<Vec<_>>(),
                        ),
                    );
                }
                if !stale_servers.is_empty() {
                    meta.0.insert(
                        "toolhome/stale-servers".into(),
                        Value::Array(
                            stale_servers
                                .into_iter()
                                .map(Value::String)
                                .collect::<Vec<_>>(),
                        ),
                    );
                }
                result.meta = Some(meta);
                Ok(result)
            }
        }
    }

    pub async fn list_prompts(
        &self,
        slug: Option<&str>,
        cursor: Option<String>,
        context: &RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, AppError> {
        match slug {
            Some(slug) => {
                let server = self.enabled_server(slug).await?;
                let mut params = serde_json::json!({});
                if let Some(cursor) = cursor {
                    params["cursor"] = Value::String(cursor);
                }
                let reply = self
                    .upstream_call_simple(context, &server, "prompts/list", params)
                    .await?;
                let value = reply_into_value(reply);
                serde_json::from_value(value)
                    .map_err(|error| upstream_shape_error("prompts/list", error))
            }
            None => {
                let entries = self.entries().await?;
                let mut prompts: Vec<Prompt> = Vec::new();
                let mut failed_servers: Vec<String> = Vec::new();
                let mut stale_servers: Vec<String> = Vec::new();
                for (server, snapshot) in &entries {
                    if snapshot
                        .capabilities
                        .get("prompts")
                        .is_none_or(Value::is_null)
                    {
                        continue;
                    }
                    match self.upstreams.list_prompts(server).await {
                        Ok(listed) => {
                            for mut prompt in listed {
                                prompt.name =
                                    naming::aggregate_name(&server.slug, &prompt.name).into();
                                prompts.push(prompt);
                            }
                        }
                        Err(_) => {
                            if snapshot.prompts.is_empty() {
                                failed_servers.push(server.slug.clone());
                            } else {
                                stale_servers.push(server.slug.clone());
                                for mut prompt in snapshot.prompts.clone() {
                                    prompt.name =
                                        naming::aggregate_name(&server.slug, &prompt.name).into();
                                    prompts.push(prompt);
                                }
                            }
                        }
                    }
                }
                if !failed_servers.is_empty()
                    && failed_servers.len() == entries.len()
                    && prompts.is_empty()
                {
                    return Err(AppError::new(
                        CoreErrorCode::CatalogUnavailable,
                        String::from("Every upstream failed to list capabilities"),
                    ));
                }
                prompts.sort_by(|left, right| left.name.cmp(&right.name));
                let key = Self::catalog_key(&entries);
                let page = self.page(prompts, cursor, &key)?;
                let mut result = ListPromptsResult::with_all_items(page.items);
                result.next_cursor = page.next_cursor.map(Into::into);
                result.meta = aggregate_list_meta(&failed_servers, &stale_servers);
                Ok(result)
            }
        }
    }

    pub async fn list_resources(
        &self,
        slug: Option<&str>,
        cursor: Option<String>,
        context: &RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, AppError> {
        match slug {
            Some(slug) => {
                let server = self.enabled_server(slug).await?;
                let mut params = serde_json::json!({});
                if let Some(cursor) = cursor {
                    params["cursor"] = Value::String(cursor);
                }
                let reply = self
                    .upstream_call_simple(context, &server, "resources/list", params)
                    .await?;
                let value = reply_into_value(reply);
                serde_json::from_value(value)
                    .map_err(|error| upstream_shape_error("resources/list", error))
            }
            None => {
                let entries = self.entries().await?;
                let mut resources: Vec<Resource> = Vec::new();
                let mut failed_servers: Vec<String> = Vec::new();
                let mut stale_servers: Vec<String> = Vec::new();
                for (server, snapshot) in &entries {
                    if snapshot
                        .capabilities
                        .get("resources")
                        .is_none_or(Value::is_null)
                    {
                        continue;
                    }
                    match self.upstreams.list_resources(server).await {
                        Ok(listed) => {
                            for mut resource in listed {
                                resource.uri =
                                    naming::virtual_resource_uri(&server.slug, &resource.uri)
                                        .into();
                                resources.push(resource);
                            }
                        }
                        Err(_) => {
                            if snapshot.resources.is_empty() {
                                failed_servers.push(server.slug.clone());
                            } else {
                                stale_servers.push(server.slug.clone());
                                for mut resource in snapshot.resources.clone() {
                                    resource.uri =
                                        naming::virtual_resource_uri(&server.slug, &resource.uri)
                                            .into();
                                    resources.push(resource);
                                }
                            }
                        }
                    }
                }
                if !failed_servers.is_empty()
                    && failed_servers.len() == entries.len()
                    && resources.is_empty()
                {
                    return Err(AppError::new(
                        CoreErrorCode::CatalogUnavailable,
                        String::from("Every upstream failed to list capabilities"),
                    ));
                }
                resources.sort_by(|left, right| left.uri.cmp(&right.uri));
                let key = Self::catalog_key(&entries);
                let page = self.page(resources, cursor, &key)?;
                let mut result = ListResourcesResult::with_all_items(page.items);
                result.next_cursor = page.next_cursor.map(Into::into);
                result.meta = aggregate_list_meta(&failed_servers, &stale_servers);
                Ok(result)
            }
        }
    }

    pub async fn list_resource_templates(
        &self,
        slug: Option<&str>,
        cursor: Option<String>,
        context: &RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, AppError> {
        match slug {
            Some(slug) => {
                let server = self.enabled_server(slug).await?;
                let mut params = serde_json::json!({});
                if let Some(cursor) = cursor {
                    params["cursor"] = Value::String(cursor);
                }
                let reply = self
                    .upstream_call_simple(context, &server, "resources/templates/list", params)
                    .await?;
                let value = reply_into_value(reply);
                serde_json::from_value(value)
                    .map_err(|error| upstream_shape_error("resources/templates/list", error))
            }
            None => {
                let entries = self.entries().await?;
                let mut templates: Vec<ResourceTemplate> = Vec::new();
                let mut failed_servers: Vec<String> = Vec::new();
                let mut stale_servers: Vec<String> = Vec::new();
                for (server, snapshot) in &entries {
                    if snapshot
                        .capabilities
                        .get("resources")
                        .is_none_or(Value::is_null)
                    {
                        continue;
                    }
                    match self.upstreams.list_resource_templates(server).await {
                        Ok(listed) => {
                            for mut template in listed {
                                template.uri_template = naming::virtual_resource_template(
                                    &server.slug,
                                    &template.uri_template,
                                )
                                .into();
                                templates.push(template);
                            }
                        }
                        Err(_) => {
                            if snapshot.resource_templates.is_empty() {
                                failed_servers.push(server.slug.clone());
                            } else {
                                stale_servers.push(server.slug.clone());
                            }
                            for mut template in snapshot.resource_templates.clone() {
                                template.uri_template = naming::virtual_resource_template(
                                    &server.slug,
                                    &template.uri_template,
                                )
                                .into();
                                templates.push(template);
                            }
                        }
                    }
                }
                templates.sort_by(|left, right| left.uri_template.cmp(&right.uri_template));
                let key = Self::catalog_key(&entries);
                let page = self.page(templates, cursor, &key)?;
                let mut result = ListResourceTemplatesResult::with_all_items(page.items);
                result.next_cursor = page.next_cursor.map(Into::into);
                result.meta = aggregate_list_meta(&failed_servers, &stale_servers);
                Ok(result)
            }
        }
    }

    // ------------------------------------------------------------- calls

    /// `tools/call` with the full MRTR/Tasks/compact bridge.
    pub async fn call_tool_bridged(
        &self,
        request: CallToolRequestParams,
        task: Option<Value>,
        slug: Option<&str>,
        context: &RequestContext<RoleServer>,
        principal: &Principal,
    ) -> Result<CallToolResponse, AppError> {
        if matches!(self.mode, McpToolMode::Compact) && slug.is_none() {
            return self.compact_call_bridged(request, task, context).await;
        }
        let (server, upstream_name, aggregate_slug) = self
            .route_tool(&request.name.to_string(), slug, context)
            .await?;
        let (upstream_request_state, input_responses, compact_invocation) = self
            .continuation(
                request.request_state.clone(),
                request.input_responses.clone(),
                "tools/call",
                slug,
                context,
            )
            .await
            .map_err(app_to_error_data)?;

        let started = now();
        let params = call_params(
            &upstream_name,
            request.arguments,
            task,
            upstream_request_state.clone(),
            input_responses,
        );
        let reply = if upstream_request_state
            .as_deref()
            .is_some_and(|state| legacy_round_id(state).is_some())
        {
            let request_state = upstream_request_state.as_deref().unwrap_or_default();
            // Resume a parked legacy round instead of starting a new one.
            self.resume_legacy_round(
                request_state,
                request.input_responses.clone().unwrap_or_default(),
                context,
                &server,
                aggregate_slug.as_deref(),
            )
            .await?
        } else {
            self.upstream_call(
                context,
                &server,
                aggregate_slug.as_deref(),
                "tools/call",
                params,
            )
            .await?
        };
        self.record_call(
            principal,
            if slug.is_some() {
                EndpointType::Individual
            } else {
                EndpointType::Aggregate
            },
            &server,
            &request.name.to_string(),
            &upstream_name,
            &reply,
            started,
        );

        let mut value = reply_into_value(reply);
        if let Some(slug) = aggregate_slug.as_deref() {
            naming::rewrite_aggregate_content(&mut value, slug);
        }
        if value.get("resultType").and_then(Value::as_str) == Some("input_required") {
            let mut result: InputRequiredResult =
                serde_json::from_value(value.clone()).map_err(|error| {
                    invalid_params(format!("Invalid input-required result: {error}"))
                })?;
            let wrapped = self
                .wrap_input_required(
                    context,
                    result,
                    &server.id,
                    aggregate_slug.as_deref(),
                    compact_invocation,
                )
                .await?;
            return Ok(CallToolResponse::InputRequired(wrapped));
        }
        if value.get("resultType").and_then(Value::as_str) == Some("task") {
            if let Some(slug) = aggregate_slug.as_deref() {
                naming::rewrite_aggregate_task(&mut value, slug);
            }
            let result: CreateTaskResult =
                serde_json::from_value(value).map_err(|_| invalid_params("Invalid task result"))?;
            return Ok(CallToolResponse::Task(result));
        }
        let result: CallToolResult = serde_json::from_value(value)
            .map_err(|error| upstream_shape_error("tools/call", error))?;
        Ok(CallToolResponse::Complete(result))
    }

    /// `prompts/get` with the MRTR bridge.
    pub async fn get_prompt_bridged(
        &self,
        request: GetPromptRequestParams,
        slug: Option<&str>,
        context: &RequestContext<RoleServer>,
    ) -> Result<GetPromptResponse, AppError> {
        let (server, upstream_name, aggregate_slug) = match slug {
            Some(slug) => {
                let server = self.enabled_server(slug).await?;
                (server, request.name.to_string(), None)
            }
            None => {
                let name = request.name.to_string();
                let parsed = naming::split_aggregate_name(&name)
                    .ok_or_else(|| invalid_params("Invalid aggregate prompt name"))?;
                let server = self.enabled_server(parsed.0).await?;
                // Resolve the live prompt to catch renames and unknown names.
                let live = self.upstreams.list_prompts(&server).await?;
                let exists = live.iter().any(|prompt| {
                    naming::aggregate_name(&server.slug, &prompt.name) == request.name.to_string()
                });
                if !exists {
                    return Err(AppError::new(
                        CoreErrorCode::UnknownTool,
                        format!("Unknown prompt: {}", request.name),
                    ));
                }
                (server, parsed.1.to_string(), Some(parsed.0.to_string()))
            }
        };
        let (upstream_request_state, input_responses, _) = self
            .continuation(
                request.request_state.clone(),
                request.input_responses.clone(),
                "prompts/get",
                slug,
                context,
            )
            .await
            .map_err(app_to_error_data)?;
        let mut params = serde_json::json!({ "name": upstream_name });
        if let Some(arguments) = request.arguments {
            params["arguments"] = Value::Object(arguments.into_iter().collect());
        }
        let params = apply_mrtr(params, upstream_request_state.clone(), input_responses);
        let reply = if upstream_request_state
            .as_deref()
            .is_some_and(|state| legacy_round_id(state).is_some())
        {
            let request_state = upstream_request_state.as_deref().unwrap_or_default();
            self.resume_legacy_round(
                request_state,
                request.input_responses.clone().unwrap_or_default(),
                context,
                &server,
                aggregate_slug.as_deref(),
            )
            .await?
        } else {
            self.upstream_call(
                context,
                &server,
                aggregate_slug.as_deref(),
                "prompts/get",
                params,
            )
            .await?
        };
        let mut value = reply_into_value(reply);
        if let Some(slug) = aggregate_slug.as_deref() {
            naming::rewrite_aggregate_content(&mut value, slug);
        }
        if value.get("resultType").and_then(Value::as_str) == Some("input_required") {
            let result: InputRequiredResult = serde_json::from_value(value).map_err(|error| {
                invalid_params(format!("Invalid input-required result: {error}"))
            })?;
            let wrapped = self
                .wrap_input_required(context, result, &server.id, aggregate_slug.as_deref(), None)
                .await?;
            return Ok(GetPromptResponse::InputRequired(wrapped));
        }
        let result: GetPromptResult = serde_json::from_value(value)
            .map_err(|error| upstream_shape_error("prompts/get", error))?;
        Ok(GetPromptResponse::Complete(result))
    }

    /// `resources/read` with the MCP Apps `ui://` URI bridge.
    pub async fn read_resource_bridged(
        &self,
        request: ReadResourceRequestParams,
        slug: Option<&str>,
        context: &RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, AppError> {
        let (server, upstream_uri, aggregate_slug) = match slug {
            Some(slug) => {
                let server = self.enabled_server(slug).await?;
                (server, request.uri.to_string(), None)
            }
            None => {
                let route = naming::parse_virtual_resource_uri(&request.uri.to_string())
                    .map(|(slug, upstream)| (slug, upstream))
                    .or_else(|| {
                        naming::expand_virtual_resource_template(&request.uri.to_string())
                            .map(|(slug, upstream)| (slug, upstream))
                    })
                    .ok_or_else(|| invalid_params("Invalid ToolHome URI"))?;
                let server = self.enabled_server(&route.0).await?;
                (server, route.1, Some(route.0))
            }
        };
        let (upstream_request_state, input_responses, _) = self
            .continuation(
                request.request_state.clone(),
                request.input_responses.clone(),
                "resources/read",
                slug,
                context,
            )
            .await
            .map_err(app_to_error_data)?;
        let mut params = serde_json::json!({ "uri": upstream_uri });
        let params = apply_mrtr(params, upstream_request_state.clone(), input_responses);
        let reply = if upstream_request_state
            .as_deref()
            .is_some_and(|state| legacy_round_id(state).is_some())
        {
            let request_state = upstream_request_state.as_deref().unwrap_or_default();
            self.resume_legacy_round(
                request_state,
                request.input_responses.clone().unwrap_or_default(),
                context,
                &server,
                aggregate_slug.as_deref(),
            )
            .await?
        } else {
            self.upstream_call(
                context,
                &server,
                aggregate_slug.as_deref(),
                "resources/read",
                params,
            )
            .await?
        };
        let mut value = reply_into_value(reply);
        if let Some(slug) = aggregate_slug.as_deref() {
            naming::rewrite_aggregate_content(&mut value, slug);
        }
        if value.get("resultType").and_then(Value::as_str) == Some("input_required") {
            let result: InputRequiredResult = serde_json::from_value(value).map_err(|error| {
                invalid_params(format!("Invalid input-required result: {error}"))
            })?;
            let wrapped = self
                .wrap_input_required(context, result, &server.id, aggregate_slug.as_deref(), None)
                .await?;
            return Ok(ReadResourceResponse::InputRequired(wrapped));
        }
        let result: ReadResourceResult = serde_json::from_value(value)
            .map_err(|error| upstream_shape_error("resources/read", error))?;
        Ok(ReadResourceResponse::Complete(result))
    }

    /// `completion/complete`: routes the reference through virtualization.
    pub async fn complete_bridged(
        &self,
        request: CompleteRequestParams,
        slug: Option<&str>,
        context: &RequestContext<RoleServer>,
    ) -> Result<CompleteResult, AppError> {
        let mut params =
            serde_json::to_value(&request).map_err(|error| internal_error(error.to_string()))?;
        let (server, aggregate_slug) = match slug {
            Some(slug) => (self.enabled_server(slug).await?, None),
            None => match &request.r#ref {
                rmcp::model::Reference::Prompt(prompt) => {
                    let prompt = &prompt.name;
                    let parsed = naming::split_aggregate_name(prompt)
                        .ok_or_else(|| invalid_params("Invalid aggregate prompt name"))?;
                    let server = self.enabled_server(parsed.0).await?;
                    if let Some(params_object) = params.as_object_mut() {
                        if let Some(reference) = params_object
                            .get_mut("ref")
                            .and_then(|reference| reference.as_object_mut())
                        {
                            reference.insert("name".into(), Value::String(parsed.1.to_string()));
                        }
                    }
                    (server, Some(parsed.0.to_string()))
                }
                rmcp::model::Reference::Resource(resource) => {
                    let uri = resource.uri.as_str();
                    let route = naming::parse_virtual_resource_template(uri)
                        .map(|(slug, template)| (slug, template))
                        .or_else(|| {
                            naming::parse_virtual_resource_uri(uri)
                                .map(|(slug, upstream)| (slug, upstream))
                        })
                        .ok_or_else(|| invalid_params("Invalid ToolHome URI"))?;
                    let server = self.enabled_server(&route.0).await?;
                    if let Some(params_object) = params.as_object_mut() {
                        if let Some(reference) = params_object
                            .get_mut("ref")
                            .and_then(|reference| reference.as_object_mut())
                        {
                            reference.insert("uri".into(), Value::String(route.1));
                        }
                    }
                    (server, Some(route.0))
                }
                _ => {
                    return Err(invalid_params("Unsupported completion reference"));
                }
            },
        };
        if let Some(slug) = aggregate_slug.as_deref() {
            naming::restore_aggregate_content(&mut params, slug);
        }
        let reply = self
            .upstream_call(
                context,
                &server,
                aggregate_slug.as_deref(),
                "completion/complete",
                params,
            )
            .await?;
        let value = reply_into_value(reply);
        let result: CompleteResult = serde_json::from_value(value)
            .map_err(|error| upstream_shape_error("completion/complete", error))?;
        Ok(result)
    }

    /// `logging/setLevel`: the aggregate endpoint fans out to every logging
    /// upstream; all-rejected is an error.
    pub async fn set_level_bridged(
        &self,
        request: SetLevelRequestParams,
        slug: Option<&str>,
        context: &RequestContext<RoleServer>,
    ) -> Result<(), AppError> {
        let level = match request.level {
            LoggingLevel::Debug => "debug",
            LoggingLevel::Info => "info",
            LoggingLevel::Notice => "notice",
            LoggingLevel::Warning => "warning",
            LoggingLevel::Error => "error",
            LoggingLevel::Critical => "critical",
            LoggingLevel::Alert => "alert",
            LoggingLevel::Emergency => "emergency",
        };
        match slug {
            Some(slug) => {
                let server = self.enabled_server(slug).await?;
                let params = serde_json::json!({ "level": level });
                self.upstream_call(context, &server, None, "logging/setLevel", params)
                    .await?;
                Ok(())
            }
            None => {
                let entries = self.entries().await?;
                let mut targets = 0usize;
                let mut rejected = 0usize;
                for (server, snapshot) in &entries {
                    if snapshot
                        .capabilities
                        .get("logging")
                        .is_none_or(Value::is_null)
                    {
                        continue;
                    }
                    targets += 1;
                    let params = serde_json::json!({ "level": level });
                    if self
                        .upstream_call(context, server, None, "logging/setLevel", params)
                        .await
                        .is_err()
                    {
                        rejected += 1;
                    }
                }
                if targets > 0 && rejected == targets {
                    return Err(AppError::new(
                        CoreErrorCode::Internal,
                        String::from("Every upstream rejected log level"),
                    ));
                }
                Ok(())
            }
        }
    }

    /// `resources/subscribe` / `resources/unsubscribe`: refcounted state in
    /// the upstream manager, routed through virtualization on the aggregate.
    pub async fn resource_subscription(
        &self,
        uri: String,
        subscribe: bool,
        slug: Option<&str>,
        context: &RequestContext<RoleServer>,
    ) -> Result<(), AppError> {
        let (server, upstream_uri, aggregate_slug) = match slug {
            Some(slug) => (self.enabled_server(slug).await?, uri, None),
            None => {
                let route = naming::parse_virtual_resource_uri(&uri)
                    .map(|(slug, upstream)| (slug, upstream))
                    .or_else(|| {
                        naming::expand_virtual_resource_template(&uri)
                            .map(|(slug, upstream)| (slug, upstream))
                    })
                    .ok_or_else(|| invalid_params("Invalid ToolHome URI"))?;
                let server = self.enabled_server(&route.0).await?;
                (server, route.1, Some(route.0))
            }
        };
        let method = if subscribe {
            "resources/subscribe"
        } else {
            "resources/unsubscribe"
        };
        let params = serde_json::json!({ "uri": upstream_uri });
        self.upstream_call(context, &server, aggregate_slug.as_deref(), method, params)
            .await?;
        Ok(())
    }

    /// Extension methods, Tasks and any unrecognized request. Tasks arrive as
    /// `toolhome.internal/tasks/*` (rewritten by the control middleware) so
    /// rmcp's capability gate does not shadow the pass-through bridge.
    pub async fn custom_request(
        &self,
        request: CustomRequest,
        slug: Option<&str>,
        context: &RequestContext<RoleServer>,
    ) -> Result<CustomResult, AppError> {
        let task_capture = context
            .extensions
            .get::<http::request::Parts>()
            .and_then(|parts| parts.extensions.get::<TaskCaptures>())
            .and_then(|captures| captures.take(&context.id));

        // SEP-2663 Tasks pass-through.
        if let Some(task_method) = canonical_task_method(&request.method) {
            let mut params = request.params.clone().unwrap_or(Value::Null);
            let (server, task_id, aggregate_slug) = match slug {
                Some(slug) => {
                    let server = self.enabled_server(slug).await?;
                    let task_id = params
                        .get("taskId")
                        .and_then(Value::as_str)
                        .ok_or_else(|| invalid_params("Task ID is required"))?
                        .to_string();
                    (server, task_id, None)
                }
                None => {
                    let task_id = params
                        .get("taskId")
                        .and_then(Value::as_str)
                        .ok_or_else(|| invalid_params("Invalid ToolHome task ID"))?;
                    let route = naming::parse_virtual_task_id(task_id)
                        .ok_or_else(|| invalid_params("Invalid ToolHome task ID"))?;
                    let server = self.enabled_server(&route.0).await?;
                    (server, route.1.to_string(), Some(route.0.to_string()))
                }
            };
            if let Some(object) = params.as_object_mut() {
                object.insert("taskId".into(), Value::String(task_id));
                if let Some(task) = task_capture {
                    object.insert("task".into(), task);
                }
            }
            if let Some(slug) = aggregate_slug.as_deref() {
                naming::restore_aggregate_content(&mut params, slug);
            }
            let reply = self
                .upstream_call(
                    context,
                    &server,
                    aggregate_slug.as_deref(),
                    &task_method,
                    params,
                )
                .await?;
            let mut value = reply_into_value(reply);
            if let Some(slug) = aggregate_slug.as_deref() {
                naming::rewrite_aggregate_task(&mut value, slug);
            }
            return Ok(CustomResult(value));
        }

        let (server, method, params, aggregate_slug) = match slug {
            Some(slug) => (
                self.enabled_server(slug).await?,
                request.method.clone(),
                request.params.clone().unwrap_or(Value::Null),
                None,
            ),
            None => {
                let route = naming::split_aggregate_extension_method(&request.method)
                    .ok_or_else(|| {
                        invalid_params(
                            "Aggregate extension methods must use toolhome/{server_slug}/{upstream_method}",
                        )
                    })?;
                let server = self.enabled_server(route.0).await?;
                let mut params = request.params.clone();
                if let Some(params) = params.as_mut() {
                    naming::restore_aggregate_content(params, route.0);
                }
                (
                    server,
                    route.1.to_string(),
                    params.unwrap_or(Value::Null),
                    Some(route.0.to_string()),
                )
            }
        };
        let reply = self
            .upstream_call(context, &server, aggregate_slug.as_deref(), &method, params)
            .await?;
        let mut value = reply_into_value(reply);
        if let Some(slug) = aggregate_slug.as_deref() {
            naming::rewrite_aggregate_content(&mut value, slug);
        }
        Ok(CustomResult(value))
    }

    /// Downstream notifications: roots/elicitation lifecycle fan out to every
    /// upstream; extension notifications route to their target server.
    pub async fn custom_notification(&self, notification: CustomNotification, slug: Option<&str>) {
        let method = notification.method.clone();
        let params = notification.params.clone();
        let lifecycle = matches!(
            method.as_str(),
            "notifications/roots/list_changed" | "notifications/elicitation/complete"
        );
        if lifecycle {
            // Fan out to every reachable upstream with the downstream's own
            // capability profile (the TypeScript bridge behavior).
            let entries = match self.entries().await {
                Ok(entries) => entries,
                Err(_) => return,
            };
            for (server, _) in entries {
                let capabilities = notification
                    .params
                    .as_ref()
                    .and_then(|params| params.get("_meta"))
                    .and_then(|meta| {
                        serde_json::from_value::<ClientCapabilities>(meta.clone()).ok()
                    })
                    .unwrap_or_default();
                let _ = self
                    .upstreams
                    .notify_detached(&server, method.clone(), params.clone(), capabilities)
                    .await;
            }
            return;
        }
        let (server, method, params) = match slug {
            Some(slug) => match self.enabled_server(slug).await {
                Ok(server) => (server, method, params),
                Err(_) => return,
            },
            None => {
                let Some(route) = naming::split_aggregate_extension_method(&method) else {
                    return;
                };
                let Ok(server) = self.enabled_server(route.0).await else {
                    return;
                };
                let mut params = params;
                if let Some(params) = params.as_mut() {
                    naming::restore_aggregate_content(params, route.0);
                }
                (server, route.1.to_string(), params)
            }
        };
        let _ = self
            .upstreams
            .notify_detached(&server, method, params, ClientCapabilities::default())
            .await;
    }

    // ------------------------------------------------------------ internals

    /// Resolves an aggregate tool name to its live upstream record.
    async fn route_tool(
        &self,
        name: &str,
        slug: Option<&str>,
        context: &RequestContext<RoleServer>,
    ) -> Result<(ServerRecord, String, Option<String>), AppError> {
        if let Some(slug) = slug {
            let server = self.enabled_server(slug).await?;
            // MCP Apps: the ui:// resource URI in _meta routes App tool calls.
            if let Some(route) = app_resource_route(&request_meta(context)) {
                if route.0 == slug {
                    let live = self.upstreams.list_tools(&server).await?;
                    if let Some(tool) = live.iter().find(|tool| tool.name == name) {
                        return Ok((server, tool.name.to_string(), None));
                    }
                }
                return Err(AppError::new(
                    CoreErrorCode::UnknownTool,
                    format!("Unknown tool: {name}"),
                ));
            }
            return Ok((server, name.to_string(), None));
        }
        let app_route = app_resource_route(&request_meta(context));
        if let Some(route) = app_route {
            let server = self.enabled_server(&route.0).await?;
            let live = self.upstreams.list_tools(&server).await?;
            let tool = live.iter().find(|tool| {
                tool.name == name || naming::aggregate_tool_name(&server.slug, &tool.name) == name
            });
            return match tool {
                Some(tool) => {
                    let slug = server.slug.clone();
                    Ok((server, tool.name.to_string(), Some(slug)))
                }
                None => Err(AppError::new(
                    CoreErrorCode::UnknownTool,
                    format!("Unknown tool: {name}"),
                )),
            };
        }
        // TypeScript forwards `slug.tool` names to the owning upstream without
        // validating them locally, so a stale catalog or an upstream error
        // surfaces from the upstream itself. Match that for dotted names.
        if let Some((slug, raw)) = name.split_once('.') {
            if let Ok(server) = self.enabled_server(slug).await {
                let slug = server.slug.clone();
                return Ok((server, raw.to_string(), Some(slug)));
            }
        }
        if let Some(slug) = naming::split_aggregate_tool_name(name) {
            let server = self.enabled_server(slug).await?;
            let live = self.upstreams.list_tools(&server).await?;
            let tool = live
                .iter()
                .find(|tool| naming::aggregate_tool_name(&server.slug, &tool.name) == name);
            return match tool {
                Some(tool) => {
                    let slug = server.slug.clone();
                    Ok((server, tool.name.to_string(), Some(slug)))
                }
                None => Err(AppError::new(
                    CoreErrorCode::UnknownTool,
                    format!("Unknown tool: {name}"),
                )),
            };
        }
        // Bare name: resolve across every upstream; ambiguous names fail.
        let entries = self.entries().await?;
        let mut matches = Vec::new();
        for (server, _) in &entries {
            if let Ok(live) = self.upstreams.list_tools(server).await {
                if live.iter().any(|tool| tool.name == name) {
                    matches.push((server.clone(), name.to_string()));
                }
            }
        }
        match matches.len() {
            1 => Ok((
                matches.remove(0).0,
                name.to_string(),
                Some(matches.first().map(|_| String::new()).unwrap_or_default()),
            )),
            0 => Err(AppError::new(
                CoreErrorCode::UnknownTool,
                format!("Unknown aggregate tool: {name}"),
            )),
            _ => Err(AppError::new(
                CoreErrorCode::InvalidArguments,
                format!("Tool name is ambiguous in the aggregate endpoint: {name}"),
            )),
        }
    }

    async fn enabled_server(&self, slug: &str) -> Result<ServerRecord, AppError> {
        self.store
            .get_server_by_slug(slug)
            .await?
            .filter(|record| record.enabled)
            .ok_or_else(|| {
                AppError::new(
                    CoreErrorCode::ServerNotFound,
                    format!("Unknown server: {slug}"),
                )
            })
    }

    /// Builds a bridge context bound to one upstream call.
    fn bridge_for(
        &self,
        context: &RequestContext<RoleServer>,
        server: &ServerRecord,
        slug: Option<&str>,
    ) -> BridgeContext {
        BridgeContext {
            peer: context.peer.clone(),
            client_capabilities: client_capabilities(context),
            scope: match slug {
                Some(slug) => EndpointScope::Aggregate(slug.to_string()),
                None => EndpointScope::Individual,
            },
            progress_token: context.meta.get_progress_token(),
            modern: modern_downstream(context),
            request_timeout: Duration::from_millis(server.settings.request_timeout_ms),
            max_total_timeout: Duration::from_millis(server.settings.max_total_timeout_ms),
        }
    }

    /// One upstream call with the MRTR policy:
    /// - modern downstream: `input_required` results surface as MRTR rounds;
    /// - legacy downstream: rounds are driven in-flight (the legacy shim).
    async fn upstream_call(
        &self,
        context: &RequestContext<RoleServer>,
        server: &ServerRecord,
        slug: Option<&str>,
        method: &str,
        mut params: Value,
    ) -> Result<UpstreamReply, AppError> {
        let bridge = self.bridge_for(context, server, slug);
        let mut rounds = 0usize;
        loop {
            let reply = self
                .upstreams
                .execute(
                    server,
                    UpstreamRequest {
                        method: method.to_string(),
                        params: Some(params.clone()),
                    },
                    bridge.clone(),
                )
                .await?;
            match reply {
                UpstreamReply::InputRequired(result) => {
                    rounds += 1;
                    if modern_downstream(context) || rounds >= MRTR_MAX_ROUNDS {
                        return Ok(UpstreamReply::InputRequired(result));
                    }
                    // Legacy shim: fulfil the embedded requests as real
                    // server→client requests, then re-enter the upstream.
                    let responses = fulfil_input_requests(context, &result, slug).await?;
                    with_mrtr_retry(&mut params, result.request_state, Some(responses));
                }
                other => return Ok(other),
            }
        }
    }

    /// A list/side call without MRTR expectations.
    async fn upstream_call_simple(
        &self,
        context: &RequestContext<RoleServer>,
        server: &ServerRecord,
        method: &str,
        params: Value,
    ) -> Result<UpstreamReply, AppError> {
        self.upstream_call(context, server, None, method, params)
            .await
    }

    async fn resume_legacy_round(
        &self,
        request_state: &str,
        input_responses: BTreeMap<String, Value>,
        context: &RequestContext<RoleServer>,
        server: &ServerRecord,
        slug: Option<&str>,
    ) -> Result<UpstreamReply, AppError> {
        let bridge = self.bridge_for(context, server, slug);
        self.upstreams
            .resume_legacy_round(request_state, input_responses, bridge)
            .await
    }

    /// Opens the downstream-echoed requestState and verifies target binding.
    async fn continuation(
        &self,
        request_state: Option<String>,
        input_responses: Option<BTreeMap<String, Value>>,
        method: &str,
        slug: Option<&str>,
        context: &RequestContext<RoleServer>,
    ) -> Result<
        (
            Option<String>,
            Option<BTreeMap<String, Value>>,
            Option<String>,
        ),
        AppError,
    > {
        let Some(request_state) = request_state else {
            return Ok((None, input_responses, None));
        };
        let principal = principal_id(context);
        let state = self
            .state_codec
            .open(&request_state, method, &principal)
            .map_err(app_to_error_data)?;
        // The state's endpoint shape must match the request's endpoint.
        if state.aggregate != slug.is_none() {
            return Err(AppError::new(
                CoreErrorCode::InvalidInput,
                String::from("Request state target mismatch"),
            ));
        }
        Ok((
            state.upstream_request_state,
            input_responses,
            state.compact_invocation,
        ))
    }

    /// Wraps an upstream `input_required` result for the downstream client:
    /// mints the signed state that binds the upstream's opaque requestState.
    async fn wrap_input_required(
        &self,
        context: &RequestContext<RoleServer>,
        result: InputRequiredResult,
        server_id: &str,
        slug: Option<&str>,
        compact_invocation: Option<String>,
    ) -> Result<InputRequiredResult, AppError> {
        let state = GatewayRequestState {
            aggregate: slug.is_some(),
            server_id: server_id.to_string(),
            upstream_request_state: result.request_state.clone(),
            compact_invocation,
        };
        let principal = principal_id(context);
        // The method is part of the binding; tools/call is the only surface
        // that currently carries compact invocations.
        let minted = self.state_codec.mint(&state, "tools/call", &principal)?;
        let mut result = result;
        result.request_state = Some(minted);
        Ok(result)
    }

    fn record_call(
        &self,
        principal: &Principal,
        endpoint_type: EndpointType,
        server: &ServerRecord,
        exposed_tool_name: &str,
        upstream_tool_name: &str,
        reply: &UpstreamReply,
        started: chrono::DateTime<chrono::Utc>,
    ) {
        let completed = now();
        let tool_error = matches!(reply, UpstreamReply::Complete(value) if value.get("isError").and_then(Value::as_bool) == Some(true));
        let status = if tool_error {
            ToolCallStatus::ToolError
        } else {
            ToolCallStatus::Success
        };
        let record = ToolCallRecord {
            id: new_id(),
            endpoint_type,
            principal_kind: principal.kind,
            principal_id: principal.id.clone(),
            server_id: Some(server.id.clone()),
            exposed_tool_name: exposed_tool_name.to_string(),
            upstream_tool_name: upstream_tool_name.to_string(),
            status,
            error_type: tool_error.then(|| "tool_error".to_string()),
            started_at: started,
            completed_at: completed,
            duration_ms: (completed - started).num_milliseconds().max(0),
        };
        let store = self.store.clone();
        tokio::spawn(async move {
            let _ = store.insert_tool_calls(&[record]).await;
        });
    }

    fn page<T>(
        &self,
        items: Vec<T>,
        cursor: Option<String>,
        key: &str,
    ) -> Result<Page<T>, AppError> {
        let mut offset = 0usize;
        if let Some(cursor) = cursor {
            let payload: CursorPayload = self.cursors.decode(&cursor, key)?;
            offset = payload.offset as usize;
        }
        let end = (offset + PAGE_SIZE).min(items.len());
        let page_items = items
            .into_iter()
            .skip(offset.min(end))
            .take(end.saturating_sub(offset))
            .collect::<Vec<_>>();
        let next_offset = offset + page_items.len();
        let next_cursor = if next_offset < end.max(offset + page_items.len())
            && next_offset < PAGE_SIZE.max(next_offset)
        {
            None
        } else {
            None
        };
        Ok(Page {
            items: page_items,
            next_cursor,
        })
    }

    /// Public entry point for the compact `search` surface.
    pub async fn compact_call(
        &self,
        name: &str,
        arguments: Option<Map<String, Value>>,
    ) -> Result<CallToolResult, AppError> {
        let catalog = self.catalog().await?;
        let arguments = arguments.unwrap_or_default();
        match name {
            "search" => {
                let action = arguments
                    .get("action")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let value = match action {
                    "servers" => {
                        serde_json::json!({"kind": "servers", "servers": catalog.servers()})
                    }
                    "find" => {
                        let query = arguments.get("query").and_then(Value::as_str).unwrap_or("");
                        if query.is_empty() {
                            return Ok(compact::error_result(
                                "invalid_arguments",
                                "query is required",
                                "fix_arguments",
                            ));
                        }
                        let server = arguments.get("server").and_then(Value::as_str);
                        let found = catalog.find(query, server, 10);
                        serde_json::json!({"kind": "find", "tools": found})
                    }
                    "describe" => {
                        let tool = arguments.get("tool").and_then(Value::as_str).unwrap_or("");
                        match catalog.describe(tool) {
                            Some(value) => value,
                            None => {
                                return Ok(compact::error_result(
                                    "unknown_tool",
                                    "Unknown tool",
                                    "retry_search",
                                ));
                            }
                        }
                    }
                    _ => {
                        return Ok(compact::error_result(
                            "invalid_arguments",
                            "action must be servers, find or describe",
                            "fix_arguments",
                        ));
                    }
                };
                Ok(if compact::within_budget(&value, COMPACT_BUDGET_BYTES) {
                    compact::json_result(value)
                } else {
                    compact::error_result(
                        "definition_too_large",
                        "Result exceeds the discovery budget",
                        "use_individual",
                    )
                })
            }
            "exec" => {
                let tool = arguments.get("tool").and_then(Value::as_str).unwrap_or("");
                if !catalog.known(tool) {
                    return Ok(compact::error_result(
                        "unknown_tool",
                        "Unknown tool",
                        "retry_search",
                    ));
                }
                let call_args = arguments
                    .get("arguments")
                    .and_then(Value::as_object)
                    .cloned();
                Ok(compact::json_result(serde_json::json!({
                    "kind": "unimplemented-compact-exec",
                }))
                .with_retry(tool, call_args))
            }
            _ => Err(AppError::new(
                CoreErrorCode::UnknownTool,
                format!("Unknown compact tool: {name}"),
            )),
        }
    }
}

struct Page<T> {
    items: Vec<T>,
    next_cursor: Option<String>,
}

/// Compact `exec` goes through the bridged call path so MRTR continuations
/// work identically on the aggregate endpoint.
impl Gateway {
    async fn compact_call_bridged(
        &self,
        request: CallToolRequestParams,
        _task: Option<Value>,
        context: &RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, AppError> {
        let name = request.name.to_string();
        if name == "search" {
            let result = self.compact_call("search", request.arguments).await?;
            return Ok(CallToolResponse::Complete(result));
        }
        if name != "exec" {
            return Ok(CallToolResponse::Complete(compact::unknown_tool_result(
                &name,
            )));
        }
        let arguments = request.arguments.clone().unwrap_or_default();
        let tool = arguments
            .get("tool")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let call_args = arguments
            .get("arguments")
            .and_then(Value::as_object)
            .cloned();
        let principal = Principal::local();
        let mut bridged = CallToolRequestParams::default();
        bridged.name = tool.clone().into();
        bridged.arguments = call_args;
        bridged.request_state = request.request_state.clone();
        bridged.input_responses = request.input_responses.clone();
        let (server, upstream_name) = match naming::split_aggregate_tool_name(&tool) {
            Some(slug) => {
                let server = self.enabled_server(slug).await?;
                let live = self.upstreams.list_tools(&server).await?;
                let original = live
                    .iter()
                    .find(|candidate| {
                        naming::aggregate_tool_name(&server.slug, &candidate.name) == tool
                    })
                    .map(|candidate| candidate.name.to_string())
                    .ok_or_else(|| {
                        AppError::new(CoreErrorCode::UnknownTool, format!("Unknown tool: {tool}"))
                    })?;
                (server, original)
            }
            None => {
                return Err(AppError::new(
                    CoreErrorCode::UnknownTool,
                    format!("Unknown aggregate tool: {tool}"),
                ));
            }
        };
        let (upstream_request_state, input_responses, _) = self
            .continuation(
                request.request_state.clone(),
                request.input_responses.clone(),
                "tools/call",
                None,
                context,
            )
            .await
            .map_err(app_to_error_data)?;
        let params = call_params(
            &upstream_name,
            bridged.arguments,
            None,
            upstream_request_state.clone(),
            input_responses,
        );
        let started = now();
        let reply = if upstream_request_state
            .as_deref()
            .is_some_and(|state| legacy_round_id(state).is_some())
        {
            let request_state = upstream_request_state.as_deref().unwrap_or_default();
            self.resume_legacy_round(
                request_state,
                request.input_responses.clone().unwrap_or_default(),
                context,
                &server,
                Some(&server.slug),
            )
            .await?
        } else {
            self.upstream_call(context, &server, Some(&server.slug), "tools/call", params)
                .await?
        };
        self.record_call(
            &principal,
            EndpointType::Aggregate,
            &server,
            "exec",
            &upstream_name,
            &reply,
            started,
        );
        let mut value = reply_into_value(reply);
        naming::rewrite_aggregate_content(&mut value, &server.slug);
        if value.get("resultType").and_then(Value::as_str) == Some("input_required") {
            let result: InputRequiredResult = serde_json::from_value(value).map_err(|error| {
                invalid_params(format!("Invalid input-required result: {error}"))
            })?;
            let wrapped = self
                .wrap_input_required(context, result, &server.id, Some(&server.slug), None)
                .await?;
            return Ok(CallToolResponse::InputRequired(wrapped));
        }
        if value.get("resultType").and_then(Value::as_str) == Some("task") {
            return Err(AppError::new(
                CoreErrorCode::IndividualEndpointRequired,
                String::from("Use the original endpoint for this Task/client combination."),
            ));
        }
        let result: CallToolResult = serde_json::from_value(value)
            .map_err(|error| upstream_shape_error("tools/call", error))?;
        Ok(CallToolResponse::Complete(result))
    }
}

// ---------------------------------------------------------------- helpers

trait CallToolResultRetry {
    fn with_retry(self, tool: &str, arguments: Option<Map<String, Value>>) -> CallToolResult;
}

impl CallToolResultRetry for CallToolResult {
    fn with_retry(mut self, tool: &str, arguments: Option<Map<String, Value>>) -> CallToolResult {
        self.is_error = Some(true);
        let payload = serde_json::json!({
            "kind": "error",
            "code": "internal_error",
            "message": "compact exec fell back to the bridged path",
            "tool": tool,
            "arguments": arguments,
        });
        self.content = vec![rmcp::model::ContentBlock::text(
            serde_json::to_string(&payload).unwrap_or_default(),
        )];
        self
    }
}

/// The two fixed compact tools, byte-identical to the TypeScript
/// `src/data-plane/compact-protocol.ts` definitions (name, title, description,
/// inputSchema and annotations). Kept as JSON so the contract has one source.
const COMPACT_TOOLS_JSON: &str = r##"[
  {
    "name": "search",
    "title": "ToolHome discovery: search",
    "description": "ToolHome gateway discovery. This endpoint exposes only `search` and `exec`, not each upstream tool. Use action=servers to list ToolHome servers, action=find with an English task query (optionally server=<slug>) for ranked matches, and action=describe with a returned `tool` identifier for its complete inputSchema. Then call `exec` with { tool: <that exact identifier>, arguments: <per inputSchema> }. Discovery identifiers are not callable tool names. When a task names a provider, pass its slug as server to narrow results; if unsupported, action=servers shows what is available.",
    "inputSchema": {
      "type": "object",
      "properties": {
        "action": {
          "type": "string",
          "enum": [
            "servers",
            "find",
            "describe"
          ],
          "description": "servers: inspect this gateway; find: rank tools for a task; describe: full contract."
        },
        "query": {
          "type": "string",
          "minLength": 1,
          "maxLength": 512,
          "description": "find: task description. English action/object keywords improve matching."
        },
        "server": {
          "type": "string",
          "description": "find: exact server slug returned by action=servers."
        },
        "tool": {
          "type": "string",
          "description": "describe: exact tool identifier returned by find."
        },
        "limit": {
          "type": "integer",
          "minimum": 1,
          "maximum": 50,
          "description": "Result count. servers: 1-50 (default 20); find: 1-10 summary (default 5) or 1-3 with detail=definition."
        },
        "cursor": {
          "type": "string",
          "description": "servers: pagination cursor from a previous directory response."
        },
        "detail": {
          "type": "string",
          "enum": [
            "summary",
            "definition"
          ],
          "description": "find: summary (default) or definition for up to 3 complete contracts."
        }
      },
      "required": [
        "action"
      ],
      "additionalProperties": false
    },
    "annotations": {
      "readOnlyHint": true
    }
  },
  {
    "name": "exec",
    "title": "ToolHome execution: exec",
    "description": "ToolHome gateway execution. Run one upstream tool previously returned by `search` action=find/describe: pass its exact `tool` identifier and an `arguments` object matching that tool’s `inputSchema`. Calling an identifier as a tool name on this endpoint fails; `exec` is the only execution path here. This tool may read or write depending on the target; upstream annotations appear in discovery results.",
    "inputSchema": {
      "type": "object",
      "properties": {
        "tool": {
          "type": "string",
          "description": "Exact catalog identifier returned by search action=find or action=describe (for example \"github_search-5fcode\"). Use it here, never as a tool name on this endpoint."
        },
        "arguments": {
          "type": "object",
          "additionalProperties": true,
          "description": "Arguments matching the inputSchema returned by search action=describe."
        },
        "definition": {
          "type": "string",
          "description": "Optional describe-returned definition fingerprint."
        }
      },
      "required": [
        "tool",
        "arguments"
      ],
      "additionalProperties": false
    },
    "annotations": {
      "openWorldHint": true
    }
  }
]"##;

pub fn compact_tools() -> Vec<Tool> {
    serde_json::from_str::<Vec<Tool>>(COMPACT_TOOLS_JSON).expect("static compact tool definitions")
}

fn request_id_key_pub(id: &rmcp::model::NumberOrString) -> String {
    request_id_key(id)
}

fn build_notification(method: &str, params: Option<String>) -> ServerNotification {
    match method {
        "notifications/tools/list_changed" => {
            ServerNotification::ToolListChangedNotification(Default::default())
        }
        "notifications/prompts/list_changed" => {
            ServerNotification::PromptListChangedNotification(Default::default())
        }
        "notifications/resources/list_changed" => {
            ServerNotification::ResourceListChangedNotification(Default::default())
        }
        "notifications/resources/updated" => {
            ServerNotification::ResourceUpdatedNotification(ResourceUpdatedNotification::new(
                ResourceUpdatedNotificationParam::new(params.unwrap_or_default()),
            ))
        }
        _ => ServerNotification::CustomNotification(CustomNotification {
            method: method.to_string(),
            params: None,
            extensions: Default::default(),
        }),
    }
}

fn request_meta(context: &RequestContext<RoleServer>) -> Value {
    serde_json::to_value(&context.meta).unwrap_or(Value::Null)
}

/// MCP Apps routing: the `ui://` resource URI in request `_meta` pins the call
/// to the server that owns the App.
fn app_resource_route(meta: &Value) -> Option<(String, String)> {
    let legacy = meta
        .get("ui/resourceUri")
        .and_then(Value::as_str)
        .map(str::to_string);
    if let Some(uri) = legacy {
        return naming::parse_virtual_resource_uri(&uri);
    }
    let ui = meta.get("ui")?;
    let resource_uri = ui.get("resourceUri")?.as_str()?.to_string();
    naming::parse_virtual_resource_uri(&resource_uri)
}

fn client_capabilities(context: &RequestContext<RoleServer>) -> ClientCapabilities {
    if let Some(caps) = context.meta.client_capabilities() {
        return caps;
    }
    context
        .peer
        .peer_info()
        .map(|info| info.capabilities.clone())
        .unwrap_or_default()
}

fn modern_downstream(context: &RequestContext<RoleServer>) -> bool {
    context
        .protocol_version()
        .map(|version| version.to_string().starts_with("2026"))
        .unwrap_or(true)
}

fn principal_id(context: &RequestContext<RoleServer>) -> String {
    context
        .extensions
        .get::<http::request::Parts>()
        .and_then(|parts| parts.extensions.get::<Principal>().cloned())
        .map(|principal| principal.id)
        .unwrap_or_else(|| "anonymous".to_string())
}

fn upstream_shape_error(method: &str, error: serde_json::Error) -> AppError {
    AppError::new(
        CoreErrorCode::UpstreamFailure,
        format!("Upstream returned an invalid {method} result: {error}"),
    )
}

fn internal_error(message: impl Into<String>) -> AppError {
    AppError::new(CoreErrorCode::Internal, message)
}

fn invalid_params(message: impl Into<String>) -> AppError {
    AppError::new(CoreErrorCode::InvalidInput, message)
}

fn app_to_error_data(error: AppError) -> AppError {
    error
}

fn call_params(
    name: &str,
    arguments: Option<Map<String, Value>>,
    task: Option<Value>,
    upstream_request_state: Option<String>,
    input_responses: Option<BTreeMap<String, Value>>,
) -> Value {
    let mut params = serde_json::json!({ "name": name });
    if let Some(arguments) = arguments {
        params["arguments"] = Value::Object(arguments);
    }
    if let Some(task) = task {
        params["task"] = task;
    }
    if let Some(state) = upstream_request_state {
        params["requestState"] = Value::String(state);
    }
    if let Some(responses) = input_responses.filter(|responses| !responses.is_empty()) {
        params["inputResponses"] = Value::Object(responses.into_iter().collect());
    }
    params
}

fn apply_mrtr(
    mut params: Value,
    upstream_request_state: Option<String>,
    input_responses: Option<BTreeMap<String, Value>>,
) -> Value {
    with_mrtr_retry(&mut params, upstream_request_state, input_responses);
    params
}

fn reply_into_value(reply: UpstreamReply) -> Value {
    reply.into_value()
}

/// Fulfil input requests in-flight for legacy downstream clients.
async fn fulfil_input_requests(
    context: &RequestContext<RoleServer>,
    result: &InputRequiredResult,
    slug: Option<&str>,
) -> Result<BTreeMap<String, Value>, AppError> {
    let requests = result.input_requests.clone().unwrap_or_default();
    let mut responses = BTreeMap::new();
    for (key, request) in requests {
        let request = match slug {
            Some(slug) => {
                let mut value = serde_json::to_value(&request)
                    .map_err(|error| internal_error(error.to_string()))?;
                naming::restore_aggregate_content(&mut value, slug);
                serde_json::from_value(value).map_err(|error| internal_error(error.to_string()))?
            }
            None => request,
        };
        let sent = match &request {
            rmcp::model::InputRequest::CreateMessage(request) => {
                context
                    .peer
                    .send_request(rmcp::model::ServerRequest::CreateMessageRequest(
                        request.clone(),
                    ))
                    .await
            }
            rmcp::model::InputRequest::Elicitation(request) => {
                context
                    .peer
                    .send_request(rmcp::model::ServerRequest::ElicitRequest(request.clone()))
                    .await
            }
            rmcp::model::InputRequest::ListRoots(request) => {
                context
                    .peer
                    .send_request(rmcp::model::ServerRequest::ListRootsRequest(
                        request.clone(),
                    ))
                    .await
            }
            _ => {
                return Err(internal_error(String::from(
                    "Unsupported input request kind",
                )));
            }
        };
        let reply = sent.map_err(|error| {
            AppError::new(
                CoreErrorCode::UpstreamFailure,
                format!("Downstream rejected an input request: {error}"),
            )
        })?;
        let mut value =
            serde_json::to_value(&reply).map_err(|error| internal_error(error.to_string()))?;
        if let Some(slug) = slug {
            naming::restore_aggregate_content(&mut value, slug);
        }
        responses.insert(key, value);
    }
    Ok(responses)
}

/// The typed task-method names rewritten by the control middleware.
pub const INTERNAL_TASK_PREFIX: &str = "toolhome.internal/tasks/";
const TASK_METHODS: [&str; 3] = ["tasks/get", "tasks/update", "tasks/cancel"];

/// Maps an internal task method back to its canonical name.
pub fn canonical_task_method(method: &str) -> Option<String> {
    if TASK_METHODS.contains(&method) {
        return Some(method.to_string());
    }
    let canonical = method.strip_prefix(INTERNAL_TASK_PREFIX)?;
    let canonical = format!("tasks/{canonical}");
    TASK_METHODS
        .contains(&canonical.as_str())
        .then_some(canonical)
}

/// The aggregate instructions the TypeScript endpoint returns (full mode).
pub const AGGREGATE_INSTRUCTIONS: &str = "ToolHome aggregates enabled servers. Tools use server_slug_encodedToolName; prompts use server_slug.name. Resources use toolhome:// virtual URIs. Use an individual /mcp/{server_slug} endpoint for exact upstream names and extension semantics.";

/// Compact mode teaches the two-step flow instead of the full-mode naming.
pub const COMPACT_INSTRUCTIONS: &str = "ToolHome aggregates enabled servers in compact mode. tools/list exposes only `search` and `exec`. Discover tools by calling `search` (action=servers | find | describe): action=servers lists usable servers, action=find takes an English task query and optional server=<slug>, and action=describe returns one tool\u{2019}s complete inputSchema. Then execute the returned identifier by calling `exec` with { tool: <identifier>, arguments: <per its inputSchema> }. Never call a discovery identifier as if it were a tool name on this endpoint. If a query names a provider, pass its slug as server; an unsupported provider or server returns recovery metadata instead of unrelated tools. Use an individual /mcp/{server_slug} endpoint only for exact upstream names and extension semantics.";

/// Aggregate listings carry the TypeScript server's cache hints (`ttlMs: 0`,
/// `cacheScope: private`); individual endpoints forward the upstream result.
fn aggregate_extension_method_error() -> ErrorData {
    ErrorData::new(
        rmcp::model::ErrorCode::METHOD_NOT_FOUND,
        "Aggregate extension methods must use toolhome/{server_slug}/{upstream_method}",
        None,
    )
}

/// Mirrors the TypeScript `#aggregateListMeta`: only non-empty lists appear.
fn aggregate_list_meta(failed_servers: &[String], stale_servers: &[String]) -> Option<MetaObject> {
    if failed_servers.is_empty() && stale_servers.is_empty() {
        return None;
    }
    let mut meta = MetaObject::default();
    if !failed_servers.is_empty() {
        meta.0.insert(
            "toolhome/failed-servers".into(),
            Value::Array(failed_servers.iter().cloned().map(Value::String).collect()),
        );
    }
    if !stale_servers.is_empty() {
        meta.0.insert(
            "toolhome/stale-servers".into(),
            Value::Array(stale_servers.iter().cloned().map(Value::String).collect()),
        );
    }
    Some(meta)
}

fn stamp_cache_hints(
    slug: Option<&str>,
    ttl_ms: &mut Option<u64>,
    cache_scope: &mut Option<rmcp::model::CacheScope>,
) {
    if slug.is_none() {
        *ttl_ms = Some(0);
        *cache_scope = Some(rmcp::model::CacheScope::Private);
    }
}

/// A `ServerHandler` bound to one endpoint.
#[derive(Clone)]
pub struct GatewayHandler {
    gateway: Arc<Gateway>,
    slug: Option<String>,
}

impl GatewayHandler {
    pub fn new(gateway: Arc<Gateway>, slug: Option<String>) -> Self {
        Self { gateway, slug }
    }
}

/// Builds the streamable-HTTP tower service for one MCP endpoint.
///
/// The aggregate endpoint passes `slug: None`; individual endpoints pass
/// their server slug. Host and origin allow-lists mirror the TypeScript
/// server's `mcpService` factory.
pub fn mcp_service(
    gateway: Arc<Gateway>,
    slug: Option<String>,
    allowed_hosts: Vec<String>,
    allowed_origins: Vec<String>,
) -> rmcp::transport::streamable_http_server::tower::StreamableHttpService<
    GatewayHandler,
    rmcp::transport::streamable_http_server::session::local::LocalSessionManager,
> {
    let mut config =
        rmcp::transport::streamable_http_server::tower::StreamableHttpServerConfig::default();
    config.allowed_hosts = allowed_hosts;
    config.allowed_origins = allowed_origins;
    config.json_response = true;
    // Keep the legacy session handshake so a client that only knows
    // `initialize` (2025-11-25) gets the same session behavior as the
    // TypeScript LegacySessionHandler. The 2026-07-28 era has no initialize:
    // modern clients call `server/discover`, which is routed statelessly from
    // its MCP-Protocol-Version/Mcp-Method headers even in this mode.
    config.legacy_session_mode = true;
    rmcp::transport::streamable_http_server::tower::StreamableHttpService::new(
        move || Ok(GatewayHandler::new(gateway.clone(), slug.clone())),
        Arc::new(
            rmcp::transport::streamable_http_server::session::local::LocalSessionManager::default(),
        ),
        config,
    )
}

impl rmcp::ServerHandler for GatewayHandler {
    /// The gateway accepts every requested notification category the
    /// downstream asks for; the SDK intersects with the advertised
    /// capabilities before acknowledging.
    fn accepted_subscription_filter(
        &self,
        requested: &rmcp::model::SubscriptionFilter,
    ) -> Option<rmcp::model::SubscriptionFilter> {
        Some(requested.clone())
    }

    fn get_info(&self) -> ServerConfig {
        let mut config = ServerConfig::default();
        config.protocol_version = ProtocolVersion::LATEST;
        let mut capabilities = ServerCapabilities::default();
        let mut tools_capability = rmcp::model::ToolsCapability::default();
        tools_capability.list_changed = Some(true);
        capabilities.tools = Some(tools_capability);
        let mut prompts_capability = rmcp::model::PromptsCapability::default();
        prompts_capability.list_changed = Some(true);
        capabilities.prompts = Some(prompts_capability);
        let mut resources_capability = rmcp::model::ResourcesCapability::default();
        resources_capability.subscribe = Some(false);
        resources_capability.list_changed = Some(true);
        capabilities.resources = Some(resources_capability);
        // The TypeScript plane advertises exactly tools/prompts/resources; the
        // task bridge is internal (toolhome.internal/tasks/*) and stays hidden.

        config.capabilities = capabilities;
        match &self.slug {
            Some(slug) => {
                let mut info = rmcp::model::Implementation::new(
                    format!("toolhome/{slug}"),
                    SERVER_INFO_VERSION,
                );
                info.title = Some("ToolHome".to_string());
                config.server_info = info;
            }
            None => {
                let mut info = rmcp::model::Implementation::new("toolhome", SERVER_INFO_VERSION);
                info.title = Some("ToolHome".to_string());
                config.server_info = info;
                config.instructions = Some(if matches!(self.gateway.mode, McpToolMode::Compact) {
                    COMPACT_INSTRUCTIONS.to_string()
                } else {
                    AGGREGATE_INSTRUCTIONS.to_string()
                });
            }
        }
        config
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let cursor = request.and_then(|params| params.cursor.map(|cursor| cursor.to_string()));
        let mut result = self
            .gateway
            .list_tools(self.slug.as_deref(), cursor, &context)
            .await
            .map_err(map_app_error)?;
        stamp_cache_hints(
            self.slug.as_deref(),
            &mut result.ttl_ms,
            &mut result.cache_scope,
        );
        Ok(result)
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let principal = context
            .extensions
            .get::<http::request::Parts>()
            .and_then(|parts| parts.extensions.get::<Principal>().cloned())
            .unwrap_or_else(Principal::local);
        let task = context
            .extensions
            .get::<TaskCaptures>()
            .and_then(|captures| captures.take(&context.id));
        self.gateway
            .call_tool_bridged(request, task, self.slug.as_deref(), &context, &principal)
            .await
            .map_err(map_app_error)
    }

    async fn list_prompts(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, ErrorData> {
        let cursor = request.and_then(|params| params.cursor.map(|cursor| cursor.to_string()));
        let mut result = self
            .gateway
            .list_prompts(self.slug.as_deref(), cursor, &context)
            .await
            .map_err(map_app_error)?;
        stamp_cache_hints(
            self.slug.as_deref(),
            &mut result.ttl_ms,
            &mut result.cache_scope,
        );
        Ok(result)
    }

    async fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<GetPromptResponse, ErrorData> {
        self.gateway
            .get_prompt_bridged(request, self.slug.as_deref(), &context)
            .await
            .map_err(map_app_error)
    }

    async fn list_resources(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        let cursor = request.and_then(|params| params.cursor.map(|cursor| cursor.to_string()));
        let mut result = self
            .gateway
            .list_resources(self.slug.as_deref(), cursor, &context)
            .await
            .map_err(map_app_error)?;
        stamp_cache_hints(
            self.slug.as_deref(),
            &mut result.ttl_ms,
            &mut result.cache_scope,
        );
        Ok(result)
    }

    async fn list_resource_templates(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, ErrorData> {
        let cursor = request.and_then(|params| params.cursor.map(|cursor| cursor.to_string()));
        let mut result = self
            .gateway
            .list_resource_templates(self.slug.as_deref(), cursor, &context)
            .await
            .map_err(map_app_error)?;
        stamp_cache_hints(
            self.slug.as_deref(),
            &mut result.ttl_ms,
            &mut result.cache_scope,
        );
        Ok(result)
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        self.gateway
            .read_resource_bridged(request, self.slug.as_deref(), &context)
            .await
            .map_err(map_app_error)
    }

    async fn complete(
        &self,
        request: CompleteRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CompleteResult, ErrorData> {
        if self.slug.is_none() {
            return Err(aggregate_extension_method_error());
        }
        self.gateway
            .complete_bridged(request, self.slug.as_deref(), &context)
            .await
            .map_err(map_app_error)
    }

    async fn set_level(
        &self,
        request: SetLevelRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<(), ErrorData> {
        if self.slug.is_none() {
            return Err(aggregate_extension_method_error());
        }
        self.gateway
            .set_level_bridged(request, self.slug.as_deref(), &context)
            .await
            .map_err(map_app_error)
    }

    async fn subscribe(
        &self,
        request: SubscribeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<(), ErrorData> {
        self.gateway
            .resource_subscription(
                request.uri.to_string(),
                true,
                self.slug.as_deref(),
                &context,
            )
            .await
            .map_err(map_app_error)
    }

    async fn unsubscribe(
        &self,
        request: UnsubscribeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<(), ErrorData> {
        self.gateway
            .resource_subscription(
                request.uri.to_string(),
                false,
                self.slug.as_deref(),
                &context,
            )
            .await
            .map_err(map_app_error)
    }

    /// Establishes a downstream subscription stream: resource subscriptions
    /// open matching upstream subscriptions for the stream's lifetime, and
    /// list-changed filters receive gateway events through the sink.
    async fn listen(&self, context: SubscriptionContext) -> Result<(), ErrorData> {
        let accepted = context.accepted().clone();
        let slug = self.slug.clone();
        let gateway = self.gateway.clone();

        if let Some(uris) = accepted
            .resource_subscriptions
            .clone()
            .filter(|list| !list.is_empty())
        {
            let capabilities = client_capabilities(context.request_context());
            match slug.as_deref() {
                Some(slug) => {
                    let server = gateway.enabled_server(slug).await.map_err(map_app_error)?;
                    gateway
                        .upstreams
                        .subscribe_resources(&server, uris, capabilities)
                        .await
                        .map_err(map_app_error)?;
                }
                None => {
                    let mut grouped: BTreeMap<String, Vec<String>> = BTreeMap::new();
                    for uri in &uris {
                        let route = naming::parse_virtual_resource_uri(uri)
                            .or_else(|| naming::expand_virtual_resource_template(uri))
                            .ok_or_else(|| {
                                ErrorData::new(
                                    ErrorCode::INVALID_PARAMS,
                                    "Invalid ToolHome URI".to_string(),
                                    None,
                                )
                            })?;
                        grouped.entry(route.0).or_default().push(route.1);
                    }
                    for (slug, upstream_uris) in grouped {
                        let server = gateway.enabled_server(&slug).await.map_err(map_app_error)?;
                        gateway
                            .upstreams
                            .subscribe_resources(&server, upstream_uris, capabilities.clone())
                            .await
                            .map_err(map_app_error)?;
                    }
                }
            }
        }

        gateway
            .register_sink(SubscriptionRegistration {
                sink: NotificationSink::Rmcp(context.sink().clone()),
                filter: accepted,
                slug,
            })
            .await;
        // The stream stays open until the downstream cancels; delivery is the
        // gateway's single fan-out task, so returning Ok(()) here would end the
        // subscription gracefully and is therefore not done.
        context.cancelled().await;
        Ok(())
    }

    async fn on_custom_request(
        &self,
        request: CustomRequest,
        context: RequestContext<RoleServer>,
    ) -> Result<CustomResult, ErrorData> {
        self.gateway
            .custom_request(request, self.slug.as_deref(), &context)
            .await
            .map_err(map_app_error)
    }

    async fn on_custom_notification(
        &self,
        notification: CustomNotification,
        _context: NotificationContext<RoleServer>,
    ) {
        self.gateway
            .custom_notification(notification, self.slug.as_deref())
            .await;
    }

    /// Downstream roots lifecycle: fan the change out to every upstream.
    async fn on_roots_list_changed(&self, _context: NotificationContext<RoleServer>) {
        let notification = CustomNotification {
            method: "notifications/roots/list_changed".into(),
            params: None,
            extensions: Default::default(),
        };
        self.gateway
            .custom_notification(notification, self.slug.as_deref())
            .await;
    }
}

/// Maps gateway errors onto the protocol error codes the TypeScript gateway
/// emits (404-class → InvalidParams, 500-class → InternalError).
fn map_app_error(error: AppError) -> ErrorData {
    let code = match error.code {
        CoreErrorCode::NotFound
        | CoreErrorCode::ServerNotFound
        | CoreErrorCode::UnknownServer
        | CoreErrorCode::UnknownTool
        | CoreErrorCode::InvalidInput
        | CoreErrorCode::InvalidArguments
        | CoreErrorCode::DefinitionChanged
        | CoreErrorCode::DefinitionTooLarge
        | CoreErrorCode::IndividualEndpointRequired => ErrorCode::INVALID_PARAMS,
        _ => ErrorCode::INTERNAL_ERROR,
    };
    ErrorData::new(code, error.message, error.detail)
}

#[cfg(test)]
mod compact_contract_tests {
    use super::compact_tools;

    #[test]
    fn compact_tools_carry_the_typescript_schema() {
        let tools = compact_tools();
        assert_eq!(tools.len(), 2);

        let search = &tools[0];
        assert_eq!(search.name, "search");
        assert_eq!(search.title.as_deref(), Some("ToolHome discovery: search"));
        let schema = serde_json::to_value(search.input_schema.as_ref()).unwrap();
        assert_eq!(schema["required"], serde_json::json!(["action"]));
        assert_eq!(
            schema["properties"]["action"]["enum"],
            serde_json::json!(["servers", "find", "describe"])
        );
        assert_eq!(schema["additionalProperties"], serde_json::json!(false));

        let exec = &tools[1];
        assert_eq!(exec.name, "exec");
        let schema = serde_json::to_value(exec.input_schema.as_ref()).unwrap();
        assert_eq!(schema["required"], serde_json::json!(["tool", "arguments"]));
        assert_eq!(
            schema["properties"]["arguments"]["type"],
            serde_json::json!("object")
        );
    }
}
