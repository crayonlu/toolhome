//! Upstream OAuth against a real (fake) authorization server: discovery,
//! dynamic registration, PKCE, code exchange, refresh and revocation all run
//! over HTTP here — no mocked service.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::State;
use axum::response::Json;
use axum::routing::{get, post};
use serde_json::{Value, json};
use toolhome_core::models::{
    CreateCredentialInput, CreateServerInput, CredentialPayload, OAuthCredentialPayload,
    ProtocolMode, ServerKind, Transport,
};
use toolhome_crypto::SecretBox;
use toolhome_store::SqliteStore;
use toolhome_upstream::oauth::{BeginOutcome, UpstreamOAuth};

const MASTER: &str = "upstream-oauth-test-key-00000000000000000000";

#[derive(Default)]
struct AsState {
    /// Origin of this fake server, so the handlers publish absolute URLs.
    base: String,
    /// Authorization codes the token endpoint accepts.
    codes: Mutex<Vec<String>>,
    /// Revocation calls the test can assert on.
    revoked: Mutex<Vec<(String, String)>>,
    authorization_url: Mutex<String>,
}

/// A fake authorization server that publishes protected-resource metadata,
/// AS metadata, dynamic registration, a token endpoint and revocation.
async fn authorization_server() -> (String, Arc<AsState>, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let base = format!("http://{address}");
    let state = Arc::new(AsState {
        base: base.clone(),
        ..Default::default()
    });
    let app = Router::new()
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(|State(state): State<Arc<AsState>>| async move {
                Json(json!({
                    "resource": format!("{}/mcp", state.base),
                    "authorization_servers": [state.base.clone()],
                }))
            }),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(|State(state): State<Arc<AsState>>| async move {
                let issuer = state.base.clone();
                Json(json!({
                    "issuer": issuer,
                    "authorization_endpoint": format!("{issuer}/authorize"),
                    "token_endpoint": format!("{issuer}/token"),
                    "registration_endpoint": format!("{issuer}/register"),
                    "revocation_endpoint": format!("{issuer}/revoke"),
                }))
            }),
        )
        .route(
            "/register",
            post(|State(state): State<Arc<AsState>>| async move {
                let _ = &state;
                Json(json!({
                    "client_id": "dcr-client",
                    "client_secret": "dcr-secret",
                }))
            }),
        )
        .route(
            "/token",
            post(
                |State(state): State<Arc<AsState>>, form: String| async move {
                    let values: BTreeMap<String, String> =
                        url::form_urlencoded::parse(form.as_bytes())
                            .into_owned()
                            .collect();
                    let grant = values.get("grant_type").map(String::as_str).unwrap_or("");
                    if grant == "authorization_code" {
                        let code = values.get("code").cloned().unwrap_or_default();
                        if !state.codes.lock().unwrap().contains(&code) {
                            return (
                                axum::http::StatusCode::BAD_REQUEST,
                                Json(json!({"error": "invalid_grant"})),
                            );
                        }
                        if values.get("code_verifier").is_none() {
                            return (
                                axum::http::StatusCode::BAD_REQUEST,
                                Json(json!({"error": "invalid_request"})),
                            );
                        }
                        (
                            axum::http::StatusCode::OK,
                            Json(json!({
                                "access_token": "access-1",
                                "refresh_token": "refresh-1",
                                "token_type": "Bearer",
                                "expires_in": 3600,
                                "scope": "read",
                            })),
                        )
                    } else {
                        // Resource-bound authorization servers (Notion,
                        // Cloudflare) reject a refresh that omits the RFC 8707
                        // resource indicator, so the fixture rejects it too.
                        let expected = format!("{}/mcp", state.base);
                        if values.get("resource").map(String::as_str) != Some(expected.as_str()) {
                            return (
                                axum::http::StatusCode::BAD_REQUEST,
                                Json(json!({"error": "invalid_target"})),
                            );
                        }
                        (
                            axum::http::StatusCode::OK,
                            Json(json!({
                                "access_token": "access-2",
                                "refresh_token": "refresh-2",
                                "token_type": "Bearer",
                                "expires_in": 3600,
                            })),
                        )
                    }
                },
            ),
        )
        .route(
            "/revoke",
            post(
                |State(state): State<Arc<AsState>>, form: String| async move {
                    let values: BTreeMap<String, String> =
                        url::form_urlencoded::parse(form.as_bytes())
                            .into_owned()
                            .collect();
                    state.revoked.lock().unwrap().push((
                        values.get("token").cloned().unwrap_or_default(),
                        values.get("token_type_hint").cloned().unwrap_or_default(),
                    ));
                    Json(json!({}))
                },
            ),
        )
        .with_state(state.clone());
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (base, state, handle)
}

async fn fixture(server_url: &str) -> (SqliteStore, String, String) {
    let store = SqliteStore::open_in_memory(SecretBox::new(MASTER))
        .await
        .unwrap();
    let credential = store
        .create_credential(CreateCredentialInput {
            name: "Upstream OAuth".into(),
            payload: CredentialPayload::OAuth(OAuthCredentialPayload::default()),
        })
        .await
        .unwrap();
    let server = store
        .create_server(CreateServerInput {
            slug: "remote".into(),
            name: "Remote".into(),
            kind: ServerKind::Remote,
            node_id: None,
            transport: Transport::StreamableHttp {
                url: server_url.into(),
                protocol_mode: ProtocolMode::Modern,
                allow_sse_fallback: false,
                headers: Default::default(),
            },
            credential_id: Some(credential.id.clone()),
            enabled: true,
            settings: Default::default(),
        })
        .await
        .unwrap();
    (store, credential.id, server.id)
}

fn service<'a>(store: &'a SqliteStore, public_url: &str) -> UpstreamOAuth<'a> {
    UpstreamOAuth::new(store, url::Url::parse(public_url).unwrap(), false)
}

#[tokio::test]
async fn authorization_code_flow_registers_exchanges_and_persists_tokens() {
    let (issuer, as_state, handle) = authorization_server().await;
    let (store, credential_id, _) = fixture(&format!("{issuer}/mcp")).await;
    let oauth = service(&store, "https://toolhome.test/");

    let outcome = oauth.begin(&credential_id, None, false).await.unwrap();
    let BeginOutcome::AuthorizationRequired {
        authorization_url,
        callback_url,
        ..
    } = outcome
    else {
        panic!("a fresh credential must start an authorization");
    };
    assert_eq!(
        callback_url,
        format!("https://toolhome.test/oauth/upstream/callback/{credential_id}")
    );
    let parsed = url::Url::parse(&authorization_url).unwrap();
    let params: BTreeMap<String, String> = parsed.query_pairs().into_owned().collect();
    assert_eq!(
        params.get("response_type").map(String::as_str),
        Some("code")
    );
    assert_eq!(
        params.get("code_challenge_method").map(String::as_str),
        Some("S256")
    );
    assert_eq!(
        params.get("client_id").map(String::as_str),
        Some("dcr-client")
    );
    let state_token = params.get("state").cloned().expect("state");
    *as_state.authorization_url.lock().unwrap() = authorization_url.clone();

    // The pending flow is stored on the credential itself.
    let stored = store
        .get_credential_payload(&credential_id)
        .await
        .unwrap()
        .unwrap();
    let CredentialPayload::OAuth(pending) = &stored.payload else {
        panic!("oauth payload");
    };
    assert_eq!(pending.state.as_deref(), Some(state_token.as_str()));
    assert!(pending.code_verifier.is_some());
    assert!(pending.pending_expires_at.is_some());

    as_state.codes.lock().unwrap().push("code-1".into());
    let result = oauth
        .callback(&credential_id, "code-1", &state_token, None)
        .await
        .unwrap();
    assert_eq!(result["status"], "authorized");

    let stored = store
        .get_credential_payload(&credential_id)
        .await
        .unwrap()
        .unwrap();
    let CredentialPayload::OAuth(granted) = stored.payload else {
        panic!("oauth payload");
    };
    assert_eq!(granted.access_token.as_deref(), Some("access-1"));
    assert_eq!(granted.refresh_token.as_deref(), Some("refresh-1"));
    assert_eq!(granted.granted_scope.as_deref(), Some("read"));
    assert!(granted.expires_at.is_some());
    // Pending state is cleared once exchanged.
    assert!(granted.state.is_none());
    assert!(granted.code_verifier.is_none());

    handle.abort();
}

#[tokio::test]
async fn the_callback_rejects_a_state_that_does_not_match() {
    let (issuer, _as_state, handle) = authorization_server().await;
    let (store, credential_id, _) = fixture(&format!("{issuer}/mcp")).await;
    let oauth = service(&store, "https://toolhome.test/");

    let BeginOutcome::AuthorizationRequired { .. } =
        oauth.begin(&credential_id, None, false).await.unwrap()
    else {
        panic!("expected a pending authorization");
    };
    let error = oauth
        .callback(&credential_id, "code-1", "wrong-state", None)
        .await
        .unwrap_err();
    assert_eq!(
        error.code,
        toolhome_core::error::ErrorCode::OAuthExchangeIncomplete
    );
    handle.abort();
}

#[tokio::test]
async fn an_authorized_credential_short_circuits_until_force() {
    let (issuer, as_state, handle) = authorization_server().await;
    let (store, credential_id, _) = fixture(&format!("{issuer}/mcp")).await;
    let oauth = service(&store, "https://toolhome.test/");

    let BeginOutcome::AuthorizationRequired { .. } =
        oauth.begin(&credential_id, None, false).await.unwrap()
    else {
        panic!("expected pending");
    };
    let stored = store
        .get_credential_payload(&credential_id)
        .await
        .unwrap()
        .unwrap();
    let CredentialPayload::OAuth(pending) = stored.payload else {
        panic!("oauth payload");
    };
    as_state.codes.lock().unwrap().push("code-1".into());
    oauth
        .callback(
            &credential_id,
            "code-1",
            pending.state.as_deref().unwrap(),
            None,
        )
        .await
        .unwrap();

    let again = oauth.begin(&credential_id, None, false).await.unwrap();
    assert!(matches!(again, BeginOutcome::Authorized { .. }));
    // Forcing re-registers, so a new authorization starts.
    let forced = oauth.begin(&credential_id, None, true).await.unwrap();
    assert!(matches!(forced, BeginOutcome::AuthorizationRequired { .. }));
    handle.abort();
}

#[tokio::test]
async fn revocation_calls_the_published_endpoint_and_clears_tokens() {
    let (issuer, as_state, handle) = authorization_server().await;
    let (store, credential_id, _) = fixture(&format!("{issuer}/mcp")).await;
    let oauth = service(&store, "https://toolhome.test/");
    let BeginOutcome::AuthorizationRequired { .. } =
        oauth.begin(&credential_id, None, false).await.unwrap()
    else {
        panic!("expected pending");
    };
    let stored = store
        .get_credential_payload(&credential_id)
        .await
        .unwrap()
        .unwrap();
    let CredentialPayload::OAuth(pending) = stored.payload else {
        panic!("oauth payload");
    };
    as_state.codes.lock().unwrap().push("code-1".into());
    oauth
        .callback(
            &credential_id,
            "code-1",
            pending.state.as_deref().unwrap(),
            None,
        )
        .await
        .unwrap();

    let result = oauth.revoke(&credential_id).await.unwrap();
    assert_eq!(result["revoked"], true);
    assert_eq!(result["remoteRevocationSupported"], true);
    let revoked = as_state.revoked.lock().unwrap().clone();
    let hints: Vec<&str> = revoked.iter().map(|(_, hint)| hint.as_str()).collect();
    assert!(hints.contains(&"refresh_token"));
    assert!(hints.contains(&"access_token"));

    let stored = store
        .get_credential_payload(&credential_id)
        .await
        .unwrap()
        .unwrap();
    let CredentialPayload::OAuth(cleared) = stored.payload else {
        panic!("oauth payload");
    };
    assert!(cleared.access_token.is_none());
    assert!(cleared.refresh_token.is_none());
    handle.abort();
}

#[tokio::test]
async fn reset_registration_keeps_tokens() {
    let (issuer, as_state, handle) = authorization_server().await;
    let (store, credential_id, _) = fixture(&format!("{issuer}/mcp")).await;
    let oauth = service(&store, "https://toolhome.test/");
    let BeginOutcome::AuthorizationRequired { .. } =
        oauth.begin(&credential_id, None, false).await.unwrap()
    else {
        panic!("expected pending");
    };
    let stored = store
        .get_credential_payload(&credential_id)
        .await
        .unwrap()
        .unwrap();
    let CredentialPayload::OAuth(pending) = stored.payload else {
        panic!("oauth payload");
    };
    as_state.codes.lock().unwrap().push("code-1".into());
    oauth
        .callback(
            &credential_id,
            "code-1",
            pending.state.as_deref().unwrap(),
            None,
        )
        .await
        .unwrap();

    oauth.reset_registration(&credential_id).await.unwrap();
    let stored = store
        .get_credential_payload(&credential_id)
        .await
        .unwrap()
        .unwrap();
    let CredentialPayload::OAuth(after) = stored.payload else {
        panic!("oauth payload");
    };
    assert!(after.client_information.is_none());
    assert!(after.client_id.is_none());
    assert_eq!(after.access_token.as_deref(), Some("access-1"));
    handle.abort();
}

#[tokio::test]
async fn the_refresh_sweep_renews_an_expiring_token() {
    let (issuer, _as_state, handle) = authorization_server().await;
    let (store, credential_id, _) = fixture(&format!("{issuer}/mcp")).await;
    let oauth = service(&store, "https://toolhome.test/");
    let BeginOutcome::AuthorizationRequired { .. } =
        oauth.begin(&credential_id, None, false).await.unwrap()
    else {
        panic!("expected pending");
    };
    let stored = store
        .get_credential_payload(&credential_id)
        .await
        .unwrap()
        .unwrap();
    let CredentialPayload::OAuth(pending) = stored.payload else {
        panic!("oauth payload");
    };
    _as_state.codes.lock().unwrap().push("code-1".into());
    oauth
        .callback(
            &credential_id,
            "code-1",
            pending.state.as_deref().unwrap(),
            None,
        )
        .await
        .unwrap();

    // Make the access token look expiring.
    let stored = store
        .get_credential_payload(&credential_id)
        .await
        .unwrap()
        .unwrap();
    let CredentialPayload::OAuth(mut payload) = stored.payload else {
        panic!("oauth payload");
    };
    payload.expires_at = Some(chrono::Utc::now() - chrono::Duration::seconds(10));
    store
        .update_credential(
            &credential_id,
            toolhome_core::models::UpdateCredentialInput {
                name: None,
                payload: Some(CredentialPayload::OAuth(payload)),
            },
        )
        .await
        .unwrap();

    let refreshed = oauth.refresh_expiring().await.unwrap();
    assert_eq!(refreshed, vec![credential_id.clone()]);
    let stored = store
        .get_credential_payload(&credential_id)
        .await
        .unwrap()
        .unwrap();
    let CredentialPayload::OAuth(after) = stored.payload else {
        panic!("oauth payload");
    };
    assert_eq!(after.access_token.as_deref(), Some("access-2"));
    assert_eq!(after.refresh_token.as_deref(), Some("refresh-2"));
    handle.abort();
}

#[tokio::test]
async fn the_client_metadata_document_advertises_the_redirect_and_software() {
    let (issuer, _as_state, handle) = authorization_server().await;
    let (store, credential_id, _) = fixture(&format!("{issuer}/mcp")).await;
    let oauth = service(&store, "https://toolhome.test/");
    let metadata = oauth.client_metadata(&credential_id).await.unwrap();
    assert_eq!(metadata["client_name"], "ToolHome");
    assert_eq!(metadata["software_id"], "toolhome");
    assert_eq!(metadata["grant_types"][1], "refresh_token");
    assert!(
        metadata["redirect_uris"][0]
            .as_str()
            .unwrap()
            .ends_with(&format!("/oauth/upstream/callback/{credential_id}"))
    );
    handle.abort();
}

#[tokio::test]
async fn a_resource_without_an_authorization_server_is_rejected_early() {
    // Nothing listens on this port, so discovery finds no metadata at all.
    let store = SqliteStore::open_in_memory(SecretBox::new(MASTER))
        .await
        .unwrap();
    let credential = store
        .create_credential(CreateCredentialInput {
            name: "No AS".into(),
            payload: CredentialPayload::OAuth(OAuthCredentialPayload::default()),
        })
        .await
        .unwrap();
    store
        .create_server(CreateServerInput {
            slug: "plain".into(),
            name: "Plain".into(),
            kind: ServerKind::Remote,
            node_id: None,
            transport: Transport::StreamableHttp {
                url: "http://127.0.0.1:9/mcp".into(),
                protocol_mode: ProtocolMode::Modern,
                allow_sse_fallback: false,
                headers: Default::default(),
            },
            credential_id: Some(credential.id.clone()),
            enabled: true,
            settings: Default::default(),
        })
        .await
        .unwrap();
    let oauth = service(&store, "https://toolhome.test/");
    let error = oauth.begin(&credential.id, None, false).await.unwrap_err();
    assert_eq!(
        error.code,
        toolhome_core::error::ErrorCode::OAuthNotSupported
    );
    assert!(
        error
            .message
            .contains("publishes no OAuth authorization server")
    );
}

#[tokio::test]
async fn an_expired_token_is_refreshed_before_use() {
    let (issuer, as_state, handle) = authorization_server().await;
    let (store, credential_id, _) = fixture(&format!("{issuer}/mcp")).await;
    let oauth = service(&store, "https://toolhome.test/");
    let BeginOutcome::AuthorizationRequired { .. } =
        oauth.begin(&credential_id, None, false).await.unwrap()
    else {
        panic!("expected pending");
    };
    let stored = store
        .get_credential_payload(&credential_id)
        .await
        .unwrap()
        .unwrap();
    let CredentialPayload::OAuth(pending) = stored.payload else {
        panic!("oauth payload");
    };
    as_state.codes.lock().unwrap().push("code-1".into());
    oauth
        .callback(
            &credential_id,
            "code-1",
            pending.state.as_deref().unwrap(),
            None,
        )
        .await
        .unwrap();

    // Expire the token, then let the on-demand refresh renew it.
    let stored = store
        .get_credential_payload(&credential_id)
        .await
        .unwrap()
        .unwrap();
    let CredentialPayload::OAuth(mut expired) = stored.payload else {
        panic!("oauth payload");
    };
    expired.expires_at = Some(chrono::Utc::now() - chrono::Duration::seconds(30));
    store
        .update_credential(
            &credential_id,
            toolhome_core::models::UpdateCredentialInput {
                name: None,
                payload: Some(CredentialPayload::OAuth(expired.clone())),
            },
        )
        .await
        .unwrap();

    let refreshed = toolhome_upstream::oauth::refresh_if_expired(&store, &credential_id, &expired)
        .await
        .unwrap();
    assert_eq!(refreshed.access_token.as_deref(), Some("access-2"));
    let stored = store
        .get_credential_payload(&credential_id)
        .await
        .unwrap()
        .unwrap();
    let CredentialPayload::OAuth(saved) = stored.payload else {
        panic!("oauth payload");
    };
    assert_eq!(saved.access_token.as_deref(), Some("access-2"));
    handle.abort();
}
