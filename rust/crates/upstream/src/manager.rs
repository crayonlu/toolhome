//! Connection pool and capability discovery.
//!
//! Connections are pooled per (server, client-capability profile), mirroring
//! the TypeScript adapter: a slot is one live upstream session that carries
//! the downstream bridge context while a request is executing. Slots are
//! rebuilt when the server record changes (`updatedAt`).

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use rmcp::model::{
    CallToolRequestParams, ClientCapabilities, ClientRequest, CustomRequest, ListPromptsResult,
    ListResourceTemplatesResult, ListResourcesResult, ListToolsResult, PaginatedRequestParams,
    Prompt, ReadResourceRequestParams, ReadResourceResult, Resource, ResourceTemplate,
    ServerResult, Tool,
};
use rmcp::service::{RoleClient, RunningService, ServiceExt};
use rmcp::transport::TokioChildProcess;
use rmcp::transport::streamable_http_client::{
    StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
};
use serde_json::Value;
use tokio::sync::{Mutex, Notify};

use toolhome_core::error::{AppError, ErrorCode};
use toolhome_core::models::{
    CapabilitySnapshot, CredentialPayload, ListResults, ProtocolEra, ProtocolMode, ServerKind,
    ServerRecord, Transport, now,
};
use toolhome_core::stable_json;
use toolhome_store::SqliteStore;

use crate::bridge::{
    self, BridgeContext, BridgeHandler, EndpointScope, LegacyRound, LegacyRoundOutcome, SlotBridge,
    UpstreamReply,
};
use crate::credentials::resolve_credential;

/// A raw upstream request with its method and already-restored params.
pub struct UpstreamRequest {
    pub method: String,
    pub params: Option<Value>,
}

/// Events the manager publishes; the data plane invalidates caches and fans
/// out notifications on these.
#[derive(Debug, Clone)]
pub enum UpstreamEvent {
    ToolsChanged { server_id: String },
    PromptsChanged { server_id: String },
    ResourcesChanged { server_id: String },
    ResourceUpdated { server_id: String, uri: String },
    ConnectionClosed { server_id: String },
}

pub type EventSink = Arc<dyn Fn(UpstreamEvent) + Send + Sync>;

/// A slot: one live upstream connection plus its bridge.
pub struct ConnectionSlot {
    pub server_id: String,
    pub service: RunningService<RoleClient, Arc<BridgeHandler>>,
    pub bridge: Arc<SlotBridge>,
    pub protocol_version: String,
    pub era: ProtocolEra,
    pub updated_at: String,
    /// Fingerprint of the client capabilities the connection declares.
    pub profile: String,
    pub busy: bool,
    /// A legacy round or subscription anchors the slot against recycling.
    pub retained: bool,
}

/// A legacy round anchored to its slot so it survives across resumes.
struct AnchoredRound {
    slot: Arc<Mutex<ConnectionSlot>>,
    state: Arc<bridge::LegacyRoundState>,
}

pub struct UpstreamManager {
    store: SqliteStore,
    slots: Mutex<Vec<Arc<Mutex<ConnectionSlot>>>>,
    rounds: Mutex<HashMap<String, AnchoredRound>>,
    events: Mutex<Vec<EventSink>>,
    events_tx: tokio::sync::mpsc::UnboundedSender<UpstreamEvent>,
    events_rx: Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<UpstreamEvent>>>,
    wake: Notify,
}

impl UpstreamManager {
    pub fn new(store: SqliteStore) -> Self {
        let (events_tx, events_rx) = tokio::sync::mpsc::unbounded_channel();
        Self {
            store,
            slots: Mutex::new(Vec::new()),
            rounds: Mutex::new(HashMap::new()),
            events: Mutex::new(Vec::new()),
            events_tx,
            events_rx: Mutex::new(Some(events_rx)),
            wake: Notify::new(),
        }
    }

    async fn take_event_receiver(&self) -> tokio::sync::mpsc::UnboundedReceiver<UpstreamEvent> {
        self.events_rx
            .lock()
            .await
            .take()
            .expect("event dispatcher started twice")
    }

    /// Registers an event listener. Install at startup, before traffic.
    pub fn subscribe(&self, listener: EventSink) {
        if let Ok(mut events) = self.events.try_lock() {
            events.push(listener);
        }
    }

    pub(crate) fn emit(&self, event: UpstreamEvent) {
        if let Ok(events) = self.events.try_lock() {
            for listener in events.iter() {
                listener(event.clone());
            }
        }
    }

    /// Enqueues an event for asynchronous dispatch to listeners.
    pub(crate) fn enqueue(&self, event: UpstreamEvent) {
        let _ = self.events_tx.send(event.clone());
        self.emit(event);
    }

    /// Discovers every surface and persists a snapshot. This is the only place
    /// that connects on behalf of the catalog.
    pub async fn refresh(
        &self,
        server: &ServerRecord,
    ) -> Result<Arc<CapabilitySnapshot>, AppError> {
        let connection = self.acquire(server, &ClientCapabilities::default()).await?;
        let slot = connection.lock().await;
        let service = &slot.service;
        let previous = self.store.get_snapshot(&server.id).await?;
        let version = previous.as_ref().map(|item| item.version + 1).unwrap_or(1);
        let capabilities = service.peer_info().map(|info| {
            serde_json::to_value(&info.capabilities).unwrap_or(serde_json::Value::Null)
        });

        let tools = if capabilities
            .as_ref()
            .and_then(|value| value.get("tools"))
            .is_some()
        {
            service.list_all_tools().await.unwrap_or_default()
        } else {
            Vec::new()
        };
        let prompts = if capabilities
            .as_ref()
            .and_then(|value| value.get("prompts"))
            .is_some()
        {
            service.list_all_prompts().await.unwrap_or_default()
        } else {
            Vec::new()
        };
        let resources = if capabilities
            .as_ref()
            .and_then(|value| value.get("resources"))
            .is_some()
        {
            service.list_all_resources().await.unwrap_or_default()
        } else {
            Vec::new()
        };
        let resource_templates = if capabilities
            .as_ref()
            .and_then(|value| value.get("resources"))
            .is_some()
        {
            service
                .list_all_resource_templates()
                .await
                .unwrap_or_default()
        } else {
            Vec::new()
        };

        let mut snapshot = CapabilitySnapshot {
            server_id: server.id.clone(),
            version,
            protocol_version: slot.protocol_version.clone(),
            protocol_era: slot.era,
            server_info: service
                .peer_info()
                .map(|info| serde_json::to_value(&info.server_info).unwrap_or_default()),
            capabilities: capabilities.unwrap_or_else(|| serde_json::json!({})),
            instructions: service
                .peer_info()
                .and_then(|info| info.instructions.clone()),
            tools,
            resources,
            resource_templates,
            prompts,
            list_results: ListResults::default(),
            fingerprint: String::new(),
            refreshed_at: now(),
        };
        snapshot.fingerprint = fingerprint(&snapshot);
        let revision = slot.updated_at.clone();
        drop(slot);
        self.release(&connection).await;
        let saved = self.store.save_snapshot(&snapshot).await?;
        if self
            .snapshot_changed(&server.id, &snapshot.fingerprint)
            .await
        {
            self.emit(UpstreamEvent::ToolsChanged {
                server_id: server.id.clone(),
            });
        }
        let previous_state = self
            .store
            .get_runtime_state(&server.id)
            .await
            .ok()
            .flatten();
        let runtime_state = toolhome_core::models::RuntimeState {
            server_id: server.id.clone(),
            status: toolhome_core::models::RuntimeStatus::Ready,
            protocol_version: Some(snapshot.protocol_version.clone()),
            protocol_era: Some(snapshot.protocol_era),
            process_id: None,
            restart_count: previous_state
                .as_ref()
                .map(|state| state.restart_count)
                .unwrap_or(0),
            last_success_at: Some(now()),
            last_error: None,
            updated_at: now(),
        };
        let _ = self.store.save_runtime_state(&runtime_state).await;
        let _ = revision;

        self.store
            .append_event(toolhome_core::models::NewEvent {
                level: toolhome_core::models::EventLevel::Info,
                event_type: "server.refreshed".into(),
                server_id: Some(server.id.clone()),
                message: format!("Refreshed {}", server.slug),
                detail: serde_json::json!({
                    "protocolVersion": snapshot.protocol_version,
                    "protocolEra": match snapshot.protocol_era {
                        ProtocolEra::Modern => "modern",
                        ProtocolEra::Legacy => "legacy",
                    },
                    "tools": snapshot.tools.len(),
                    "resources": snapshot.resources.len(),
                    "prompts": snapshot.prompts.len(),
                }),
            })
            .await?;
        Ok(saved)
    }

    async fn snapshot_changed(&self, server_id: &str, fingerprint: &str) -> bool {
        match self.store.get_snapshot(server_id).await {
            Ok(Some(existing)) => existing.fingerprint != fingerprint,
            _ => true,
        }
    }

    pub async fn list_tools(&self, server: &ServerRecord) -> Result<Vec<Tool>, AppError> {
        let connection = self.acquire(server, &ClientCapabilities::default()).await?;
        let slot = connection.lock().await;
        let listed = slot
            .service
            .list_all_tools()
            .await
            .map_err(|error| UpstreamError::from(error).to_app_error());
        drop(slot);
        self.release(&connection).await;
        listed
    }

    /// Typed `tools/call` helper (no bridge context; used by tests).
    pub async fn call_tool(
        &self,
        server: &ServerRecord,
        params: CallToolRequestParams,
    ) -> Result<ServerResult, AppError> {
        let connection = self.acquire(server, &ClientCapabilities::default()).await?;
        let slot = connection.lock().await;
        let custom = CustomRequest {
            method: "tools/call".into(),
            params: Some(serde_json::to_value(&params).unwrap_or(Value::Null)),
            extensions: Default::default(),
        };
        let result = slot
            .service
            .peer()
            .send_request(ClientRequest::CustomRequest(custom))
            .await;
        drop(slot);
        self.release(&connection).await;
        result.map_err(|error| UpstreamError::from(error).to_app_error())
    }

    pub async fn list_prompts(&self, server: &ServerRecord) -> Result<Vec<Prompt>, AppError> {
        let connection = self.acquire(server, &ClientCapabilities::default()).await?;
        let slot = connection.lock().await;
        let listed = slot
            .service
            .list_all_prompts()
            .await
            .map_err(|error| UpstreamError::from(error).to_app_error());
        drop(slot);
        self.release(&connection).await;
        listed
    }

    pub async fn list_resources(&self, server: &ServerRecord) -> Result<Vec<Resource>, AppError> {
        let connection = self.acquire(server, &ClientCapabilities::default()).await?;
        let slot = connection.lock().await;
        let listed = slot
            .service
            .list_all_resources()
            .await
            .map_err(|error| UpstreamError::from(error).to_app_error());
        drop(slot);
        self.release(&connection).await;
        listed
    }

    pub async fn list_resource_templates(
        &self,
        server: &ServerRecord,
    ) -> Result<Vec<ResourceTemplate>, AppError> {
        let connection = self.acquire(server, &ClientCapabilities::default()).await?;
        let slot = connection.lock().await;
        let listed = slot
            .service
            .list_all_resource_templates()
            .await
            .map_err(|error| UpstreamError::from(error).to_app_error());
        drop(slot);
        self.release(&connection).await;
        listed
    }

    pub async fn read_resource(
        &self,
        server: &ServerRecord,
        params: ReadResourceRequestParams,
    ) -> Result<ReadResourceResult, AppError> {
        let connection = self.acquire(server, &ClientCapabilities::default()).await?;
        let slot = connection.lock().await;
        let result = slot
            .service
            .read_resource(params)
            .await
            .map_err(|error| UpstreamError::from(error).to_app_error());
        drop(slot);
        self.release(&connection).await;
        result
    }

    /// Executes an upstream request on behalf of one downstream session.
    ///
    /// `params` is the raw params JSON (already restored to upstream names);
    /// the reply preserves MRTR shapes: `input_required` results are returned
    /// unwrapped for the gateway to wrap, and legacy-era upstreams drive
    /// through [`LegacyRound`]s whose parked in-flight inputs surface as
    /// `toolhome-legacy-round:` request states.
    pub async fn execute(
        &self,
        server: &ServerRecord,
        request: UpstreamRequest,
        bridge: BridgeContext,
    ) -> Result<UpstreamReply, AppError> {
        // Resource subscriptions are refcounted state, not raw calls.
        match request.method.as_str() {
            "resources/subscribe" => {
                let uri = request
                    .params
                    .as_ref()
                    .and_then(|params| params.get("uri"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        AppError::new(
                            ErrorCode::InvalidInput,
                            String::from("Resource URI required"),
                        )
                    })?
                    .to_string();
                self.retain_resource(server, &uri, &bridge.client_capabilities)
                    .await?;
                return Ok(UpstreamReply::Complete(serde_json::json!({})));
            }
            "resources/unsubscribe" => {
                let uri = request
                    .params
                    .as_ref()
                    .and_then(|params| params.get("uri"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                self.release_resource(server, uri.as_deref(), &bridge.client_capabilities)
                    .await?;
                return Ok(UpstreamReply::Complete(serde_json::json!({})));
            }
            _ => {}
        }
        let is_mrtr = matches!(
            request.method.as_str(),
            "tools/call" | "prompts/get" | "resources/read"
        );
        let connection = self.acquire(server, &bridge.client_capabilities).await?;
        let mut slot = connection.lock().await;
        let slot_bridge = slot.bridge.clone();
        let modern_upstream = slot.era == ProtocolEra::Modern;
        let legacy_round = if !modern_upstream && bridge.modern && is_mrtr {
            let cancel = tokio_util::sync::CancellationToken::new();
            let round = LegacyRound::new(&request.method, cancel.clone());
            slot_bridge.set_legacy_round(Some(round.state())).await;
            slot.retained = true;
            let _ = self.rounds.lock().await.insert(
                round.id.clone(),
                AnchoredRound {
                    slot: connection.clone(),
                    state: round.state(),
                },
            );
            Some((round, cancel))
        } else {
            None
        };
        slot_bridge.set_active(Some(Arc::new(bridge.clone()))).await;

        let result = if let Some((round, cancel)) = legacy_round {
            self.drive_legacy_round(server, &slot, request, bridge, round, cancel)
                .await
        } else {
            self.raw_request(&slot, request, bridge).await
        };

        slot_bridge.set_active(None).await;
        slot_bridge.set_legacy_round(None).await;
        drop(slot);
        self.release(&connection).await;
        result
    }

    /// Sends one raw request on a slot, mapping progress tokens for forwarding.
    async fn raw_request(
        &self,
        slot: &ConnectionSlot,
        request: UpstreamRequest,
        bridge: BridgeContext,
    ) -> Result<UpstreamReply, AppError> {
        let slot_bridge = slot.bridge.clone();
        let mut options = rmcp::service::PeerRequestOptions::no_options();
        options.timeout = Some(bridge.request_timeout);
        options.max_total_timeout = Some(bridge.max_total_timeout);
        options.reset_timeout_on_progress = true;
        let custom = CustomRequest {
            method: request.method,
            params: request.params,
            extensions: Default::default(),
        };
        let handle = slot
            .service
            .peer()
            .send_cancellable_request(ClientRequest::CustomRequest(custom), options)
            .await
            .map_err(|error| UpstreamError::from(error).to_app_error())?;
        let upstream_token = handle.progress_token.clone();
        slot_bridge
            .register_progress_token(upstream_token.clone(), bridge.progress_token.clone())
            .await;
        let result = handle.await_response().await;
        slot_bridge.unregister_progress_token(&upstream_token).await;
        let result = result.map_err(|error| UpstreamError::from(error).to_app_error())?;
        Ok(bridge::parse_upstream_result(result))
    }

    /// Legacy upstream + modern downstream: hold the round, surface parked
    /// in-flight inputs as `input_required`, resume on echo.
    async fn drive_legacy_round(
        &self,
        server: &ServerRecord,
        slot: &ConnectionSlot,
        request: UpstreamRequest,
        bridge: BridgeContext,
        round: LegacyRound,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<UpstreamReply, AppError> {
        let slot_bridge = slot.bridge.clone();
        let max_total = Duration::from_millis(server.settings.max_total_timeout_ms);
        let response_handle = slot
            .service
            .peer()
            .send_cancellable_request(
                ClientRequest::CustomRequest(CustomRequest {
                    method: request.method.clone(),
                    params: request.params.clone(),
                    extensions: Default::default(),
                }),
                {
                    let mut options = rmcp::service::PeerRequestOptions::no_options();
                    options.max_total_timeout = Some(max_total);
                    options.reset_timeout_on_progress = true;
                    options
                },
            )
            .await
            .map_err(|error| UpstreamError::from(error).to_app_error())?;
        let upstream_token = response_handle.progress_token.clone();
        slot_bridge
            .register_progress_token(upstream_token.clone(), bridge.progress_token.clone())
            .await;
        let state = round.state();
        let round_task = tokio::spawn(async move {
            let result = response_handle.await_response().await;
            match result {
                Ok(result) => {
                    state
                        .settle(Ok(bridge::parse_upstream_result(result).into_value()))
                        .await;
                }
                Err(error) => {
                    state
                        .settle(Err(AppError::new(
                            ErrorCode::UpstreamFailure,
                            error.to_string(),
                        )))
                        .await;
                }
            }
        });
        let timer = tokio::time::sleep(max_total);
        tokio::pin!(timer);
        let outcome = loop {
            tokio::select! {
                _ = &mut timer => {
                    cancel.cancel();
                    let _ = round_task.await;
                    self.unanchor_round(&round.id).await;
                    return Err(AppError::new(
                        ErrorCode::InvalidInput,
                        "Legacy input round expired".to_string(),
                    ));
                }
                outcome = round.next_outcome() => break outcome,
            }
        };
        slot_bridge.unregister_progress_token(&upstream_token).await;
        match outcome {
            Ok(LegacyRoundOutcome::Complete(value)) => {
                // The caller still holds the slot lock; forget the anchor
                // without releasing (the outer path releases once).
                self.rounds.lock().await.remove(&round.id);
                Ok(parse_reply_value(value))
            }
            Ok(LegacyRoundOutcome::Error(error)) => {
                self.rounds.lock().await.remove(&round.id);
                Err(error)
            }
            Ok(LegacyRoundOutcome::InputRequests {
                input_requests,
                request_state,
            }) => Ok(UpstreamReply::Complete(serde_json::json!({
                "resultType": "input_required",
                "inputRequests": input_requests,
                "requestState": request_state,
            }))),
            Err(error) => {
                cancel.cancel();
                self.unanchor_round(&round.id).await;
                Err(error)
            }
        }
    }

    async fn unanchor_round(&self, round_id: &str) {
        let anchored = self.rounds.lock().await.remove(round_id);
        if let Some(anchored) = anchored {
            anchored.state.cancel_upstream.cancel();
            self.release(&anchored.slot).await;
        }
    }

    /// Resumes a legacy round after the downstream echoed `inputResponses`.
    /// Does not acquire a new connection: the round lives on its slot.
    pub async fn resume_legacy_round(
        &self,
        request_state: &str,
        input_responses: BTreeMap<String, Value>,
        bridge: BridgeContext,
    ) -> Result<UpstreamReply, AppError> {
        let round_id = bridge::legacy_round_id(request_state).ok_or_else(|| {
            AppError::new(
                ErrorCode::InvalidInput,
                "Legacy input round does not match this request".to_string(),
            )
        })?;
        let anchored = self
            .rounds
            .lock()
            .await
            .get(round_id)
            .map(|anchored| (anchored.slot.clone(), anchored.state.clone()))
            .ok_or_else(|| {
                AppError::new(
                    ErrorCode::InvalidInput,
                    "Legacy input round expired or was restarted".to_string(),
                )
            })?;
        let (slot, state) = anchored;
        let slot_bridge = slot.lock().await.bridge.clone();
        slot_bridge.set_active(Some(Arc::new(bridge))).await;
        slot_bridge.set_legacy_round(Some(state.clone())).await;
        let round = LegacyRound {
            id: round_id.to_string(),
            state: state.clone(),
        };
        round.resume(input_responses).await;
        let outcome = round.next_outcome().await;
        slot_bridge.set_active(None).await;
        slot_bridge.set_legacy_round(None).await;
        match outcome {
            Ok(LegacyRoundOutcome::Complete(value)) => {
                self.unanchor_round(round_id).await;
                Ok(parse_reply_value(value))
            }
            Ok(LegacyRoundOutcome::Error(error)) => {
                self.unanchor_round(round_id).await;
                Err(error)
            }
            Ok(LegacyRoundOutcome::InputRequests {
                input_requests,
                request_state,
            }) => Ok(UpstreamReply::Complete(serde_json::json!({
                "resultType": "input_required",
                "inputRequests": input_requests,
                "requestState": request_state,
            }))),
            Err(error) => {
                self.unanchor_round(round_id).await;
                Err(error)
            }
        }
    }

    /// Sends a notification upstream without an active downstream bridge.
    pub async fn notify_detached(
        &self,
        server: &ServerRecord,
        method: String,
        params: Option<Value>,
        client_capabilities: ClientCapabilities,
    ) -> Result<(), AppError> {
        let connection = self.acquire(server, &client_capabilities).await?;
        let slot = connection.lock().await;
        let notification =
            rmcp::model::ClientNotification::CustomNotification(rmcp::model::CustomNotification {
                method,
                params,
                extensions: Default::default(),
            });
        let result = slot.service.peer().send_notification(notification).await;
        drop(slot);
        self.release(&connection).await;
        result.map_err(|error| UpstreamError::from(error).to_app_error())
    }

    /// Retains upstream resource subscriptions for the given URIs.
    pub async fn subscribe_resources(
        &self,
        server: &ServerRecord,
        uris: Vec<String>,
        client_capabilities: ClientCapabilities,
    ) -> Result<(), AppError> {
        for uri in &uris {
            self.retain_resource(server, uri, &client_capabilities)
                .await?;
        }
        Ok(())
    }

    async fn retain_resource(
        &self,
        server: &ServerRecord,
        uri: &str,
        client_capabilities: &ClientCapabilities,
    ) -> Result<(), AppError> {
        let connection = self.acquire(server, client_capabilities).await?;
        let mut slot = connection.lock().await;
        let modern = slot.era == ProtocolEra::Modern;
        let server_id = server.id.clone();
        let result = if modern {
            let mut filter = rmcp::model::SubscriptionFilter::new();
            filter.resource_subscriptions = Some(vec![uri.to_string()]);
            let subscription = slot
                .service
                .peer()
                .listen(filter)
                .await
                .map_err(|error| UpstreamError::from(error).to_app_error())?;
            let sender = self.events_tx.clone();
            let server_id = server_id.clone();
            let uri_owned = uri.to_string();
            tokio::spawn(async move {
                let mut subscription = subscription;
                // Notifications routed to the subscription bypass the handler;
                // emit them as manager events so the data plane fans them out.
                while let Ok(Some(notification)) = subscription.next().await {
                    if let rmcp::model::ServerNotification::ResourceUpdatedNotification(updated) =
                        notification
                    {
                        let _ = sender.send(UpstreamEvent::ResourceUpdated {
                            server_id: server_id.clone(),
                            uri: uri_owned.clone(),
                        });
                    }
                }
            });
            Ok(())
        } else {
            let params = rmcp::model::SubscribeRequestParams::new(uri.to_string());
            slot.service
                .peer()
                .subscribe(params)
                .await
                .map_err(|error| UpstreamError::from(error).to_app_error())
        };
        slot.retained = true;
        drop(slot);
        self.release(&connection).await;
        result
    }

    async fn release_resource(
        &self,
        server: &ServerRecord,
        uri: Option<&str>,
        client_capabilities: &ClientCapabilities,
    ) -> Result<(), AppError> {
        let Some(uri) = uri else { return Ok(()) };
        let connection = self.acquire(server, client_capabilities).await?;
        let slot = connection.lock().await;
        let modern = slot.era == ProtocolEra::Modern;
        let result = if modern {
            // rmcp subscriptions end when the Subscription is dropped; the
            // detached listen task exits when the stream closes.
            Ok(())
        } else {
            let params = rmcp::model::UnsubscribeRequestParams::new(uri.to_string());
            slot.service
                .peer()
                .unsubscribe(params)
                .await
                .map_err(|error| UpstreamError::from(error).to_app_error())
        };
        drop(slot);
        self.release(&connection).await;
        result
    }

    /// Drops every slot for a server, e.g. after an edit or explicit restart.
    pub async fn disconnect(&self, server_id: &str) {
        let mut slots = self.slots.lock().await;
        let mut kept = Vec::new();
        for slot in slots.drain(..) {
            let matches = {
                let guard = slot.lock().await;
                guard.server_id == server_id
            };
            if matches {
                let guard = slot.lock().await;
                guard.service.cancellation_token().cancel();
            } else {
                kept.push(slot);
            }
        }
        *slots = kept;
        drop(slots);
        self.wake.notify_waiters();
    }

    pub async fn close(&self) {
        let mut slots = self.slots.lock().await;
        for slot in slots.drain(..) {
            let guard = slot.lock().await;
            guard.service.cancellation_token().cancel();
        }
        drop(slots);
        self.wake.notify_waiters();
    }

    /// Marks a slot idle and wakes waiting acquirers.
    async fn release(&self, slot: &Arc<Mutex<ConnectionSlot>>) {
        slot.lock().await.busy = false;
        self.wake.notify_waiters();
    }

    /// Acquires an idle slot for (server, capability profile), creating
    /// connections up to `max_concurrency`, mirroring the TS pool.
    async fn acquire(
        &self,
        server: &ServerRecord,
        client_capabilities: &ClientCapabilities,
    ) -> Result<Arc<Mutex<ConnectionSlot>>, AppError> {
        let profile = capability_profile(client_capabilities);
        let revision = toolhome_store::time::to_iso(server.updated_at);
        let mut reserved = 0usize;
        loop {
            {
                let mut slots = self.slots.lock().await;
                // Drop slots whose server record changed (stale revision).
                let mut stale = Vec::new();
                for (index, slot) in slots.iter().enumerate() {
                    if let Ok(guard) = slot.try_lock() {
                        if guard.server_id == server.id && guard.updated_at != revision {
                            stale.push(index);
                        }
                    }
                }
                for index in stale.into_iter().rev() {
                    let removed = slots.remove(index);
                    if let Ok(guard) = removed.try_lock() {
                        guard.service.cancellation_token().cancel();
                    }
                }
                // Prefer an idle matching slot.
                for slot in slots.iter() {
                    if let Ok(mut guard) = slot.try_lock() {
                        if guard.server_id == server.id
                            && guard.profile == profile
                            && guard.updated_at == revision
                            && !guard.busy
                        {
                            guard.busy = true;
                            return Ok(slot.clone());
                        }
                    }
                    // A slot reserved by an in-flight connect is busy=false
                    // until it lands; capacity accounting below uses reserved.
                }
                // Create a new slot when below the concurrency ceiling.
                let busy_same = slots
                    .iter()
                    .filter_map(|slot| slot.try_lock().ok())
                    .filter(|guard| guard.server_id == server.id && guard.profile == profile)
                    .count()
                    + reserved;
                if busy_same < server.settings.max_concurrency as usize {
                    // Reserve capacity before dropping the list lock so a
                    // concurrent acquirer cannot exceed max_concurrency.
                    reserved += 1;
                    drop(slots);
                    match self
                        .connect_slot(server, client_capabilities, &profile)
                        .await
                    {
                        Ok(created) => {
                            let shared = Arc::new(Mutex::new(created));
                            self.slots.lock().await.push(shared.clone());
                            return Ok(shared);
                        }
                        Err(error) => {
                            return Err(error);
                        }
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn connect_slot(
        &self,
        server: &ServerRecord,
        client_capabilities: &ClientCapabilities,
        profile: &str,
    ) -> Result<ConnectionSlot, AppError> {
        let credential = match &server.credential_id {
            Some(id) => {
                let stored = self.store.get_credential_payload(id).await?;
                match stored {
                    Some(stored) => match stored.payload {
                        toolhome_core::models::CredentialPayload::OAuth(ref oauth) => {
                            let refreshed =
                                crate::oauth::refresh_if_expired(&self.store, id, oauth)
                                    .await
                                    .unwrap_or_else(|error| {
                                        tracing::warn!(
                                            "OAuth refresh failed for {id}: {}",
                                            error.message
                                        );
                                        oauth.clone()
                                    });
                            Some(toolhome_core::models::CredentialPayload::OAuth(refreshed))
                        }
                        other => Some(other),
                    },
                    None => None,
                }
            }
            None => None,
        };
        let resolved = resolve_credential(credential.as_ref());
        let bridge = Arc::new(SlotBridge::with_server(server.id.clone()));
        let handler = Arc::new(
            BridgeHandler::new(
                bridge.clone(),
                client_capabilities.clone(),
                Some(self.events_tx.clone()),
            )
            .await,
        );
        let (service, version, era) = match &server.transport {
            Transport::StreamableHttp {
                url, protocol_mode, ..
            } => {
                let mut config = StreamableHttpClientTransportConfig::default();
                config.uri = url.clone().into();
                // Modern requests are stateless by spec (SEP-2567); legacy
                // upstreams keep an initialize session so notifications can
                // arrive on the session stream.
                config.allow_stateless = matches!(protocol_mode, ProtocolMode::Modern);
                if let Some(authorization) = resolved.headers.get("authorization") {
                    config.auth_header = Some(bearer_token(authorization));
                }
                for (name, value) in &resolved.headers {
                    if name.eq_ignore_ascii_case("authorization") {
                        continue;
                    }
                    if let (Ok(name), Ok(value)) = (
                        name.parse::<http::HeaderName>(),
                        value.parse::<http::HeaderValue>(),
                    ) {
                        config.custom_headers.insert(name, value);
                    }
                }
                let transport =
                    StreamableHttpClientTransport::with_client(reqwest::Client::new(), config);
                let service = serve_bridge(handler, transport, *protocol_mode)
                    .await
                    .map_err(|error| UpstreamError::from(error).to_app_error())?;
                let (version, era) = negotiated(&service);
                (service, version, era)
            }
            Transport::Stdio {
                command,
                args,
                cwd,
                env,
                protocol_mode,
                ..
            } => {
                let mut process = tokio::process::Command::new(command);
                process.args(args);
                for (key, value) in &resolved.env {
                    process.env(key, value);
                }
                for (key, value) in env {
                    process.env(key, value);
                }
                if let Some(cwd) = cwd {
                    process.current_dir(cwd);
                }
                let transport = TokioChildProcess::new(process).map_err(|error| {
                    UpstreamError::Unreachable(error.to_string()).to_app_error()
                })?;
                let service = serve_bridge(handler, transport, *protocol_mode)
                    .await
                    .map_err(|error| UpstreamError::from(error).to_app_error())?;
                let (version, era) = negotiated(&service);
                (service, version, era)
            }
        };
        let modern = era == ProtocolEra::Modern;
        let server_id = server.id.clone();
        if modern {
            // Modern upstreams scope list-changed notifications to listen
            // streams; open one and convert its notifications into events.
            let mut filter = rmcp::model::SubscriptionFilter::new();
            filter.tools_list_changed = Some(true);
            filter.prompts_list_changed = Some(true);
            filter.resources_list_changed = Some(true);
            if let Ok(subscription) = service.peer().listen(filter).await {
                let sender = self.events_tx.clone();
                let server_id = server_id.clone();
                tokio::spawn(async move {
                    let mut subscription = subscription;
                    while let Ok(Some(notification)) = subscription.next().await {
                        if let Some(event) = list_changed_event(&server_id, &notification) {
                            let _ = sender.send(event);
                        }
                    }
                });
            }
        }
        Ok(ConnectionSlot {
            server_id: server.id.clone(),
            service,
            bridge,
            protocol_version: version,
            era,
            updated_at: toolhome_store::time::to_iso(server.updated_at),
            profile: profile.to_string(),
            busy: true,
            retained: false,
        })
    }
}

/// Starts draining upstream events into the registered listeners.
pub fn start_event_dispatcher(manager: Arc<UpstreamManager>) {
    tokio::spawn(async move {
        let mut receiver = manager.take_event_receiver().await;
        while let Some(event) = receiver.recv().await {
            manager.emit(event);
        }
    });
}

fn list_changed_event(
    server_id: &str,
    notification: &rmcp::model::ServerNotification,
) -> Option<UpstreamEvent> {
    match notification {
        rmcp::model::ServerNotification::ToolListChangedNotification(_) => {
            Some(UpstreamEvent::ToolsChanged {
                server_id: server_id.to_string(),
            })
        }
        rmcp::model::ServerNotification::PromptListChangedNotification(_) => {
            Some(UpstreamEvent::PromptsChanged {
                server_id: server_id.to_string(),
            })
        }
        rmcp::model::ServerNotification::ResourceListChangedNotification(_) => {
            Some(UpstreamEvent::ResourcesChanged {
                server_id: server_id.to_string(),
            })
        }
        rmcp::model::ServerNotification::ResourceUpdatedNotification(updated) => {
            Some(UpstreamEvent::ResourceUpdated {
                server_id: server_id.to_string(),
                uri: updated.params.uri.clone(),
            })
        }
        _ => None,
    }
}

fn parse_reply_value(value: Value) -> UpstreamReply {
    if value.get("resultType").and_then(Value::as_str) == Some("input_required") {
        if let Ok(result) =
            serde_json::from_value::<rmcp::model::InputRequiredResult>(value.clone())
        {
            return UpstreamReply::InputRequired(result);
        }
    }
    if value.get("resultType").and_then(Value::as_str) == Some("task") {
        return UpstreamReply::Task(value);
    }
    UpstreamReply::Complete(value)
}

fn capability_profile(capabilities: &ClientCapabilities) -> String {
    stable_json::fingerprint(&serde_json::to_value(capabilities).unwrap_or(Value::Null))
}

/// Connects the bridge client with the lifecycle the server record's
/// protocol mode selects — mirroring the TypeScript `versionNegotiation`:
/// `modern` pins 2026-07-28 via `server/discover`, `legacy` uses the
/// initialize handshake, and `auto` probes discover first, falling back to
/// a legacy initialize when the peer reports it is legacy.
async fn serve_bridge<T, E, A>(
    handler: Arc<BridgeHandler>,
    transport: T,
    mode: ProtocolMode,
) -> Result<RunningService<RoleClient, Arc<BridgeHandler>>, rmcp::service::ClientInitializeError>
where
    T: rmcp::transport::IntoTransport<RoleClient, E, A>,
    E: std::error::Error + Send + Sync + 'static,
{
    use rmcp::model::ProtocolVersion;
    use rmcp::service::{ClientLifecycleMode, ClientServiceExt};
    let lifecycle = match mode {
        ProtocolMode::Modern => ClientLifecycleMode::Discover {
            preferred_versions: vec![ProtocolVersion::V_2026_07_28],
        },
        ProtocolMode::Legacy => ClientLifecycleMode::Initialize,
        ProtocolMode::Auto => ClientLifecycleMode::Auto {
            preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            legacy_version: Some(ProtocolVersion::V_2025_11_25),
        },
    };
    handler.serve_with_lifecycle(transport, lifecycle).await
}

fn negotiated(service: &RunningService<RoleClient, Arc<BridgeHandler>>) -> (String, ProtocolEra) {
    let version = service
        .peer_info()
        .map(|info| info.protocol_version.to_string())
        .unwrap_or_else(|| "2026-07-28".to_string());
    let era = if version.starts_with("2026") {
        ProtocolEra::Modern
    } else {
        ProtocolEra::Legacy
    };
    (version, era)
}

fn fingerprint(snapshot: &CapabilitySnapshot) -> String {
    let value = serde_json::json!({
        "tools": snapshot.tools,
        "prompts": snapshot.prompts,
        "resources": snapshot.resources,
        "templates": snapshot.resource_templates,
        "instructions": snapshot.instructions,
    });
    stable_json::fingerprint(&value)
}

/// Placement helper: a host process never connects to node-hosted servers.
pub fn is_host_hosted(server: &ServerRecord) -> bool {
    server.kind != ServerKind::Node
}

/// A server with no snapshot yet cannot be listed; callers surface this.
pub fn missing_snapshot(slug: &str) -> AppError {
    AppError::new(
        ErrorCode::SnapshotUnavailable,
        format!("Server {slug} has no capability snapshot"),
    )
}

/// The paginated request shape used by `tools/list` calls.
pub fn page_params(cursor: Option<String>) -> Option<PaginatedRequestParams> {
    cursor.map(|cursor| {
        let mut params = PaginatedRequestParams::default();
        params.cursor = Some(cursor);
        params
    })
}

/// Re-exported for callers that only need the result envelope.
pub type ToolsPage = ListToolsResult;
pub type PromptsPage = ListPromptsResult;
pub type ResourcesPage = ListResourcesResult;
pub type TemplatesPage = ListResourceTemplatesResult;

/// The transport mode a server record declares.
pub fn protocol_mode(server: &ServerRecord) -> ProtocolMode {
    match &server.transport {
        Transport::StreamableHttp { protocol_mode, .. } => *protocol_mode,
        Transport::Stdio { protocol_mode, .. } => *protocol_mode,
    }
}

#[derive(Debug, thiserror::Error)]
pub enum UpstreamError {
    #[error("upstream is not reachable: {0}")]
    Unreachable(String),
    #[error("upstream requires authentication: {0}")]
    AuthRequired(String),
    #[error("upstream does not support {0}")]
    Unsupported(String),
    #[error("upstream error: {0}")]
    Protocol(String),
}

impl UpstreamError {
    pub fn to_app_error(&self) -> AppError {
        match self {
            Self::Unreachable(message) => AppError::new(
                ErrorCode::UpstreamFailure,
                format!("Upstream is unreachable: {message}"),
            ),
            Self::AuthRequired(message) => AppError::new(
                ErrorCode::UpstreamFailure,
                format!("Upstream requires authentication: {message}"),
            ),
            Self::Unsupported(method) => AppError::new(
                ErrorCode::UpstreamFailure,
                format!("Upstream does not support {method}"),
            ),
            Self::Protocol(message) => {
                AppError::new(ErrorCode::UpstreamFailure, message.to_string())
            }
        }
    }
}

impl From<rmcp::service::ClientInitializeError> for UpstreamError {
    fn from(error: rmcp::service::ClientInitializeError) -> Self {
        let text = error.to_string();
        let lower = text.to_lowercase();
        if lower.contains("401") || lower.contains("unauthorized") {
            Self::AuthRequired(text)
        } else {
            Self::Unreachable(text)
        }
    }
}

impl From<rmcp::service::ServiceError> for UpstreamError {
    fn from(error: rmcp::service::ServiceError) -> Self {
        let text = error.to_string();
        let lower = text.to_lowercase();
        if lower.contains("401") || lower.contains("unauthorized") {
            Self::AuthRequired(text)
        } else if lower.contains("method not found") {
            Self::Unsupported(text)
        } else {
            Self::Protocol(text)
        }
    }
}

/// rmcp adds `Bearer ` itself, so the configured header value is reduced to the
/// token. A prefixed value would otherwise become "Bearer Bearer <token>".
fn bearer_token(value: &str) -> String {
    let trimmed = value.trim();
    trimmed
        .strip_prefix("Bearer ")
        .or_else(|| trimmed.strip_prefix("bearer "))
        .unwrap_or(trimmed)
        .to_string()
}

#[cfg(test)]
mod header_tests {
    use super::bearer_token;

    #[test]
    fn a_prefixed_authorization_value_is_reduced_to_its_token() {
        assert_eq!(bearer_token("Bearer abc"), "abc");
        assert_eq!(bearer_token("bearer abc"), "abc");
        assert_eq!(bearer_token("  Bearer abc  "), "abc");
    }

    #[test]
    fn a_bare_token_passes_through() {
        assert_eq!(bearer_token("abc"), "abc");
    }
}
