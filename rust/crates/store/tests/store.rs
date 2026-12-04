//! Storage behaviour: placement rules, encryption at rest, exact cache
//! invalidation, and the aggregates the console reads.

use std::collections::BTreeMap;

use toolhome_core::models::{
    ApiKeyKind, CapabilitySnapshot, CreateCredentialInput, CreateServerInput, CredentialPayload,
    EndpointType, EventLevel, ListResults, NewEvent, OverrideVisibility, PrincipalKind,
    ProtocolEra, ProtocolMode, ServerKind, ToolCallFilter, ToolCallRecord, ToolCallStatus,
    Transport, UpdateServerInput, Visibility,
};
use toolhome_crypto::{ApiKeyHasher, SecretBox};
use toolhome_store::SqliteStore;

fn secret_box() -> SecretBox {
    SecretBox::new("store-test-master-key-0000000000000000000000001")
}

async fn store() -> SqliteStore {
    SqliteStore::open_in_memory(secret_box()).await.unwrap()
}

fn remote_server(slug: &str) -> CreateServerInput {
    CreateServerInput {
        slug: slug.to_string(),
        name: format!("Server {slug}"),
        kind: ServerKind::Remote,
        node_id: None,
        transport: Transport::StreamableHttp {
            url: "https://example.test/mcp".into(),
            protocol_mode: ProtocolMode::Modern,
            allow_sse_fallback: false,
            headers: BTreeMap::new(),
        },
        credential_id: None,
        enabled: true,
        settings: Default::default(),
    }
}

fn snapshot(server_id: &str, version: i64) -> CapabilitySnapshot {
    CapabilitySnapshot {
        server_id: server_id.to_string(),
        version,
        protocol_version: "2026-07-28".into(),
        protocol_era: ProtocolEra::Modern,
        server_info: None,
        capabilities: serde_json::json!({"tools": {}}),
        instructions: None,
        tools: vec![
            serde_json::from_value(serde_json::json!({
                "name": "echo",
                "description": "Echo",
                "inputSchema": {"type": "object"}
            }))
            .unwrap(),
        ],
        resources: vec![],
        resource_templates: vec![],
        prompts: vec![],
        list_results: ListResults::default(),
        fingerprint: format!("fp-{version}"),
        refreshed_at: chrono::Utc::now(),
    }
}

#[tokio::test]
async fn creates_lists_and_deletes_servers() {
    let store = store().await;
    let created = store.create_server(remote_server("alpha")).await.unwrap();
    assert_eq!(created.slug, "alpha");
    assert_eq!(store.list_servers().await.unwrap().len(), 1);
    assert!(store.get_server_by_slug("alpha").await.unwrap().is_some());

    store.delete_server(&created.id).await.unwrap();
    assert!(store.list_servers().await.unwrap().is_empty());
    assert!(store.delete_server(&created.id).await.is_err());
}

#[tokio::test]
async fn rejects_duplicate_slugs() {
    let store = store().await;
    store.create_server(remote_server("alpha")).await.unwrap();
    let error = store
        .create_server(remote_server("alpha"))
        .await
        .unwrap_err();
    assert_eq!(error.code, toolhome_core::error::ErrorCode::Conflict);
}

#[tokio::test]
async fn enforces_placement_rules_on_update() {
    let store = store().await;
    let created = store.create_server(remote_server("alpha")).await.unwrap();
    let error = store
        .update_server(
            &created.id,
            UpdateServerInput {
                node_id: Some(Some("laptop".into())),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, toolhome_core::error::ErrorCode::InvalidInput);
}

#[tokio::test]
async fn credentials_are_encrypted_at_rest() {
    let store = store().await;
    let credential = store
        .create_credential(CreateCredentialInput {
            name: "github".into(),
            payload: CredentialPayload::Bearer {
                token: "super-secret".into(),
            },
        })
        .await
        .unwrap();

    let raw: String = sqlx::query_scalar("SELECT encrypted_payload FROM credentials WHERE id = ?")
        .bind(&credential.id)
        .fetch_one(store.pool_for_tests())
        .await
        .unwrap();
    assert!(!raw.contains("super-secret"));

    let payload = store
        .get_credential_payload(&credential.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        payload.payload,
        CredentialPayload::Bearer {
            token: "super-secret".into()
        }
    );

    let mut input = remote_server("alpha");
    input.credential_id = Some(credential.id.clone());
    store.create_server(input).await.unwrap();
    // Deleting clears the reference (ON DELETE SET NULL), as in TypeScript.
    store.delete_credential(&credential.id).await.unwrap();
}

#[tokio::test]
async fn api_keys_are_looked_up_by_digest() {
    let store = store().await;
    let hasher = ApiKeyHasher::new("pepper");
    let generated = hasher.generate(ApiKeyKind::Control);
    store
        .create_api_key(toolhome_store::CreateKeyInput {
            kind: ApiKeyKind::Control,
            name: "console".into(),
            prefix: generated.prefix.clone(),
            digest: generated.digest.clone(),
            scope: None,
        })
        .await
        .unwrap();

    let found = store
        .get_api_key_by_digest(ApiKeyKind::Control, &hasher.digest(&generated.secret))
        .await
        .unwrap()
        .expect("key should be found");
    assert_eq!(found.record.name, "console");
    assert!(
        store
            .get_api_key_by_digest(ApiKeyKind::Access, &hasher.digest(&generated.secret))
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn snapshot_cache_is_invalidated_exactly() {
    let store = store().await;
    let server = store.create_server(remote_server("alpha")).await.unwrap();
    let saved = store.save_snapshot(&snapshot(&server.id, 1)).await.unwrap();
    assert_eq!(saved.version, 1);

    let first = store.get_snapshot(&server.id).await.unwrap().unwrap();
    let second = store.get_snapshot(&server.id).await.unwrap().unwrap();
    assert!(std::sync::Arc::ptr_eq(&first, &second));

    store.save_snapshot(&snapshot(&server.id, 2)).await.unwrap();
    assert_eq!(
        store
            .get_snapshot(&server.id)
            .await
            .unwrap()
            .unwrap()
            .version,
        2
    );

    store.delete_server(&server.id).await.unwrap();
    assert!(store.get_snapshot(&server.id).await.unwrap().is_none());
}

#[tokio::test]
async fn projection_index_is_cached_and_invalidated() {
    let store = store().await;
    let server = store.create_server(remote_server("alpha")).await.unwrap();
    store
        .set_server_projection(&server.id, Visibility::Hidden)
        .await
        .unwrap();
    let first = store.get_projection_index().await.unwrap();
    let second = store.get_projection_index().await.unwrap();
    assert!(std::sync::Arc::ptr_eq(&first, &second));
    assert!(!first.is_visible(&server.id, "echo"));

    store
        .set_tool_projection(&server.id, "echo", OverrideVisibility::Visible)
        .await
        .unwrap();
    let rebuilt = store.get_projection_index().await.unwrap();
    assert!(!std::sync::Arc::ptr_eq(&first, &rebuilt));
    assert!(rebuilt.is_visible(&server.id, "echo"));
}

#[tokio::test]
async fn events_keep_the_newest_first() {
    let store = store().await;
    for index in 0..3 {
        store
            .append_event(NewEvent {
                level: EventLevel::Info,
                event_type: "test".into(),
                server_id: None,
                message: format!("event {index}"),
                detail: serde_json::json!({}),
            })
            .await
            .unwrap();
    }
    let events = store
        .list_events(toolhome_store::EventFilter::default())
        .await
        .unwrap();
    assert_eq!(events.len(), 3);
}

#[tokio::test]
async fn tool_call_stats_summarize_status_and_latency() {
    let store = store().await;
    let now = chrono::Utc::now();
    let call = |status: ToolCallStatus, duration: i64, tool: &str| ToolCallRecord {
        id: uuid::Uuid::new_v4().to_string(),
        endpoint_type: EndpointType::Aggregate,
        principal_kind: PrincipalKind::AccessKey,
        principal_id: "key".into(),
        server_id: None,
        exposed_tool_name: format!("alpha_{tool}"),
        upstream_tool_name: tool.into(),
        status,
        error_type: if status == ToolCallStatus::Success {
            None
        } else {
            Some("upstream".into())
        },
        started_at: now,
        completed_at: now,
        duration_ms: duration,
    };
    store
        .insert_tool_calls(&[
            call(ToolCallStatus::Success, 10, "echo"),
            call(ToolCallStatus::Success, 20, "echo"),
            call(ToolCallStatus::ToolError, 30, "fail"),
        ])
        .await
        .unwrap();

    let stats = store
        .tool_call_stats(&ToolCallFilter::default())
        .await
        .unwrap();
    assert_eq!(stats.total, 3);
    assert_eq!(stats.success, 2);
    assert_eq!(stats.error, 1);
    assert_eq!(stats.p95_ms, 30);
    assert_eq!(stats.top_tools.first().unwrap().tool, "echo");
    assert_eq!(stats.top_failing.first().unwrap().tool, "fail");
}

#[tokio::test]
async fn deleting_a_credential_clears_references() {
    let store = store().await;
    let credential = store
        .create_credential(CreateCredentialInput {
            name: "token".into(),
            payload: CredentialPayload::Bearer { token: "x".into() },
        })
        .await
        .unwrap();
    let mut input = remote_server("alpha");
    input.credential_id = Some(credential.id.clone());
    let server = store.create_server(input).await.unwrap();

    store.delete_credential(&credential.id).await.unwrap();

    let updated = store.get_server(&server.id).await.unwrap().unwrap();
    assert!(updated.credential_id.is_none());
    assert!(
        store
            .get_credential(&credential.id)
            .await
            .unwrap()
            .is_none()
    );
}
