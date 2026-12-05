//! Upstream OAuth: the client side of RFC 9728/8414/7591 + PKCE.
//!
//! Port of `src/upstream/oauth-service.ts` and `StoredOAuthProvider`: discover
//! the protected resource and its authorization server, register a URL-based
//! client (or fall back to dynamic client registration), drive the
//! authorization-code flow, exchange and refresh tokens, revoke them remotely,
//! and reset the registration without dropping valid tokens.
//!
//! Pending flow state lives in the credential payload itself, so a callback that
//! arrives on another process still finds its state, verifier and client.

use base64::Engine;
use rand::RngCore;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use toolhome_core::error::{AppError, ErrorCode};
use toolhome_core::models::{
    CredentialPayload, EventLevel, NewEvent, OAuthCredentialPayload, ServerRecord, Timestamp,
    Transport, UpdateCredentialInput,
};
use toolhome_store::SqliteStore;
use url::Url;

/// A started authorization is valid for ten minutes.
const FLOW_TTL_SECONDS: i64 = 10 * 60;
/// Refresh tokens this long before they expire.
const REFRESH_SKEW_SECONDS: i64 = 5 * 60;

#[derive(Debug)]
pub enum BeginOutcome {
    Authorized {
        credential: Value,
        server_id: String,
        server_slug: String,
    },
    AuthorizationRequired {
        credential: Value,
        server_id: String,
        server_slug: String,
        authorization_url: String,
        callback_url: String,
    },
}

pub struct UpstreamOAuth<'a> {
    store: &'a SqliteStore,
    public_url: Url,
    url_client_id: bool,
    http: reqwest::Client,
}

impl<'a> UpstreamOAuth<'a> {
    pub fn new(store: &'a SqliteStore, public_url: Url, url_client_id: bool) -> Self {
        Self {
            store,
            public_url,
            url_client_id,
            http: reqwest::Client::new(),
        }
    }

    fn redirect_url(&self, credential_id: &str) -> String {
        format!("{}oauth/upstream/callback/{credential_id}", self.public_url)
    }

    /// Whether this origin advertises URL-based client metadata: it only works
    /// over HTTPS, because the client id is a document the upstream fetches.
    fn metadata_client_id(&self, credential_id: &str) -> Option<String> {
        if self.public_url.scheme() != "https" || !self.url_client_id {
            return None;
        }
        Some(format!(
            "{}oauth/upstream/client/{credential_id}",
            self.public_url
        ))
    }

    /// `GET /oauth/upstream/client/{id}` — the client metadata document.
    pub async fn client_metadata(&self, credential_id: &str) -> Result<Value, AppError> {
        let payload = self.oauth_payload(credential_id).await?;
        let mut metadata = json!({
            "redirect_uris": [self.redirect_url(credential_id)],
            "token_endpoint_auth_method": if payload.client_secret.is_some() {
                "client_secret_basic"
            } else {
                "none"
            },
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "client_name": "ToolHome",
            "client_uri": self.public_url.as_str(),
            "software_id": "toolhome",
            "software_version": "0.1.0",
        });
        if let Some(scope) = &payload.scope {
            metadata["scope"] = Value::String(scope.clone());
        }
        Ok(metadata)
    }

    /// `POST /api/v1/credentials/{id}/authorize`.
    pub async fn begin(
        &self,
        credential_id: &str,
        server_id: Option<String>,
        force: bool,
    ) -> Result<BeginOutcome, AppError> {
        let server = self.server_for(credential_id, server_id.as_deref()).await?;
        let mut payload = self.oauth_payload(credential_id).await?;
        let transport_url = remote_url(&server)?;
        let discovery = self.discover(&transport_url).await?;
        let Some(discovery) = discovery else {
            return Err(AppError::new(
                ErrorCode::OAuthNotSupported,
                format!(
                    "{transport_url} publishes no OAuth authorization server, so this credential cannot be authorized. If the server needs no credentials, delete the credential and keep the server."
                ),
            ));
        };

        // Already authorized and not being redone: nothing to start.
        if !force && payload.access_token.is_some() && !token_expired(&payload) {
            return Ok(BeginOutcome::Authorized {
                credential: self.credential_value(credential_id).await?,
                server_id: server.id,
                server_slug: server.slug,
            });
        }

        if force {
            // Start over: drop the registration so the next authorization
            // registers under the current configuration.
            payload.client_information = None;
            payload.client_id = None;
            payload.client_secret = None;
        }

        let client = self
            .ensure_client(
                credential_id,
                &mut payload,
                &discovery,
                server.settings.url_client_id,
            )
            .await?;
        let verifier = random_token(32);
        let state = random_token(32);
        let challenge = pkce_challenge(&verifier);
        let mut authorize_url = Url::parse(&discovery.authorization_endpoint)
            .map_err(|error| AppError::internal(error.to_string()))?;
        {
            let mut query = authorize_url.query_pairs_mut();
            query.append_pair("response_type", "code");
            query.append_pair("client_id", &client.client_id);
            query.append_pair("redirect_uri", &self.redirect_url(credential_id));
            query.append_pair("code_challenge", &challenge);
            query.append_pair("code_challenge_method", "S256");
            query.append_pair("state", &state);
            if let Some(scope) = payload.scope.as_deref() {
                query.append_pair("scope", scope);
            }
            query.append_pair("resource", &discovery.resource);
        }

        payload.authorization_url = Some(authorize_url.to_string());
        payload.authorization_server_url = Some(discovery.issuer.clone());
        payload.resource_url = Some(discovery.resource.clone());
        payload.state = Some(state);
        payload.code_verifier = Some(verifier);
        payload.pending_expires_at = Some(now() + chrono::Duration::seconds(FLOW_TTL_SECONDS));
        payload.discovery_state = Some(json!({
            "authorizationServerMetadata": discovery.metadata,
            "resourceMetadata": discovery.resource_metadata,
            "issuer": discovery.issuer,
        }));
        self.save_payload(credential_id, &payload).await?;

        let _ = self
            .store
            .append_event(NewEvent {
                level: EventLevel::Info,
                event_type: "credential.authorization_started".into(),
                server_id: Some(server.id.clone()),
                message: format!("Started OAuth authorization for {}", server.slug),
                detail: json!({"credentialId": credential_id}),
            })
            .await;

        Ok(BeginOutcome::AuthorizationRequired {
            credential: self.credential_value(credential_id).await?,
            server_id: server.id,
            server_slug: server.slug,
            authorization_url: authorize_url.to_string(),
            callback_url: self.redirect_url(credential_id),
        })
    }

    /// `GET /oauth/upstream/callback/{id}`.
    pub async fn callback(
        &self,
        credential_id: &str,
        code: &str,
        state: &str,
        iss: Option<&str>,
    ) -> Result<Value, AppError> {
        let server = self.server_for(credential_id, None).await?;
        let mut payload = self.oauth_payload(credential_id).await?;
        let expected = payload.state.clone().ok_or_else(|| {
            AppError::new(
                ErrorCode::OAuthExchangeIncomplete,
                "No authorization is pending for this credential",
            )
        })?;
        if expected != state {
            return Err(AppError::new(
                ErrorCode::OAuthExchangeIncomplete,
                "Authorization state does not match the pending flow",
            ));
        }
        if payload
            .pending_expires_at
            .is_some_and(|expires| expires < now())
        {
            return Err(AppError::new(
                ErrorCode::OAuthExchangeIncomplete,
                "Authorization expired; start the flow again",
            ));
        }
        let discovery_state = payload.discovery_state.clone().unwrap_or(Value::Null);
        let token_endpoint = discovery_state["authorizationServerMetadata"]["token_endpoint"]
            .as_str()
            .ok_or_else(|| {
                AppError::new(
                    ErrorCode::OAuthExchangeIncomplete,
                    "The authorization server publishes no token endpoint",
                )
            })?
            .to_string();
        if let Some(iss) = iss {
            let expected_issuer = discovery_state["issuer"].as_str().unwrap_or_default();
            if expected_issuer != iss {
                return Err(AppError::new(
                    ErrorCode::OAuthExchangeIncomplete,
                    "The authorization response came from an unexpected issuer",
                ));
            }
        }
        let verifier = payload.code_verifier.clone().ok_or_else(|| {
            AppError::new(
                ErrorCode::OAuthExchangeIncomplete,
                "No PKCE verifier is stored for this authorization",
            )
        })?;
        let form = vec![
            ("grant_type".to_string(), "authorization_code".to_string()),
            ("code".to_string(), code.to_string()),
            ("redirect_uri".to_string(), self.redirect_url(credential_id)),
            ("code_verifier".to_string(), verifier),
            ("client_id".to_string(), client_id(&payload)?),
        ];
        let token = self
            .token_request(credential_id, &token_endpoint, form, &payload)
            .await?;
        apply_token(&mut payload, token);
        payload.state = None;
        payload.code_verifier = None;
        payload.pending_expires_at = None;
        self.save_payload(credential_id, &payload).await?;
        // A refresh token belongs to the issuer that granted it.
        let _ = self
            .store
            .append_event(NewEvent {
                level: EventLevel::Info,
                event_type: "credential.authorized".into(),
                server_id: Some(server.id.clone()),
                message: format!("Authorized {}", server.slug),
                detail: json!({"credentialId": credential_id}),
            })
            .await;
        Ok(json!({
            "status": "authorized",
            "server": server,
            "credential": self.credential_value(credential_id).await?,
        }))
    }

    /// `POST /api/v1/credentials/{id}/revoke`.
    pub async fn revoke(&self, credential_id: &str) -> Result<Value, AppError> {
        let server = self.server_for(credential_id, None).await?;
        let mut payload = self.oauth_payload(credential_id).await?;
        let endpoint = payload
            .discovery_state
            .as_ref()
            .and_then(|state| state["authorizationServerMetadata"]["revocation_endpoint"].as_str())
            .map(ToOwned::to_owned);
        let mut attempts: Vec<Value> = Vec::new();
        if let Some(endpoint) = &endpoint {
            for (token, hint) in [
                (payload.refresh_token.clone(), "refresh_token"),
                (payload.access_token.clone(), "access_token"),
            ] {
                let Some(token) = token else { continue };
                let (ok, status) = self.revoke_token(endpoint, &token, hint, &payload).await;
                attempts.push(json!({
                    "tokenType": hint,
                    "ok": ok,
                    "status": status,
                }));
            }
        }
        payload.access_token = None;
        payload.refresh_token = None;
        payload.id_token = None;
        payload.expires_at = None;
        payload.expires_in = None;
        payload.code_verifier = None;
        payload.state = None;
        payload.pending_expires_at = None;
        self.save_payload(credential_id, &payload).await?;
        let all_ok = !attempts.is_empty() && attempts.iter().all(|attempt| attempt["ok"] == true);
        let _ = self
            .store
            .append_event(NewEvent {
                level: if endpoint.is_some() && !all_ok {
                    EventLevel::Warn
                } else {
                    EventLevel::Info
                },
                event_type: "credential.revoked".into(),
                server_id: Some(server.id.clone()),
                message: format!("Revoked OAuth credential for {}", server.slug),
                detail: json!({
                    "credentialId": credential_id,
                    "remoteRevocationSupported": endpoint.is_some(),
                    "attempts": attempts,
                }),
            })
            .await;
        Ok(json!({
            "revoked": true,
            "remoteRevocationSupported": endpoint.is_some(),
            "remoteRevoked": all_ok,
            "attempts": attempts,
            "credential": self.credential_value(credential_id).await?,
        }))
    }

    /// `POST /api/v1/credentials/{id}/reset-oauth-registration`.
    pub async fn reset_registration(&self, credential_id: &str) -> Result<Value, AppError> {
        let server = self.server_for(credential_id, None).await?;
        let mut payload = self.oauth_payload(credential_id).await?;
        payload.client_information = None;
        payload.client_id = None;
        payload.client_secret = None;
        self.save_payload(credential_id, &payload).await?;
        let _ = self
            .store
            .append_event(NewEvent {
                level: EventLevel::Info,
                event_type: "credential.client_registration_reset".into(),
                server_id: Some(server.id.clone()),
                message: format!("Reset the OAuth client registration for {}", server.slug),
                detail: json!({"credentialId": credential_id}),
            })
            .await;
        Ok(json!({
            "reset": true,
            "credential": self.credential_value(credential_id).await?,
        }))
    }

    /// Refreshes every OAuth credential whose access token is about to expire.
    pub async fn refresh_expiring(&self) -> Result<Vec<String>, AppError> {
        let credentials = self.store.list_credentials().await?;
        let mut refreshed: Vec<String> = Vec::new();
        for credential in credentials {
            if credential.credential_type != toolhome_core::models::CredentialType::Oauth {
                continue;
            }
            let Ok(Some(stored)) = self.store.get_credential_payload(&credential.id).await else {
                continue;
            };
            let CredentialPayload::OAuth(mut payload) = stored.payload.clone() else {
                continue;
            };
            if payload.refresh_token.is_none() {
                continue;
            }
            let Some(expires_at) = payload.expires_at else {
                continue;
            };
            if expires_at > now() + chrono::Duration::seconds(REFRESH_SKEW_SECONDS) {
                continue;
            }
            if let Err(error) = self.refresh(&credential.id, &mut payload).await {
                tracing::warn!("OAuth refresh failed for {}: {error}", credential.name);
                continue;
            }
            refreshed.push(credential.id.clone());
        }
        Ok(refreshed)
    }

    async fn refresh(
        &self,
        credential_id: &str,
        payload: &mut OAuthCredentialPayload,
    ) -> Result<(), AppError> {
        let endpoint = payload
            .discovery_state
            .as_ref()
            .and_then(|state| state["authorizationServerMetadata"]["token_endpoint"].as_str())
            .ok_or_else(|| {
                AppError::new(
                    ErrorCode::OAuthExchangeIncomplete,
                    "The authorization server publishes no token endpoint",
                )
            })?
            .to_string();
        let refresh_token = payload.refresh_token.clone().unwrap_or_default();
        let mut form = vec![
            ("grant_type".to_string(), "refresh_token".to_string()),
            ("refresh_token".to_string(), refresh_token),
            ("client_id".to_string(), client_id(payload)?),
        ];
        if let Some(scope) = &payload.granted_scope {
            form.push(("scope".to_string(), scope.clone()));
        }
        // RFC 8707: a resource-bound authorization server (Notion, Cloudflare)
        // rejects a refresh that does not repeat the protected resource, even
        // when the original authorization carried it.
        if let Some(resource) = &payload.resource_url {
            form.push(("resource".to_string(), resource.clone()));
        }
        let token = self
            .token_request(credential_id, &endpoint, form, payload)
            .await?;
        apply_token(payload, token);
        self.save_payload(credential_id, payload).await?;
        Ok(())
    }

    async fn token_request(
        &self,
        credential_id: &str,
        endpoint: &str,
        form: Vec<(String, String)>,
        payload: &OAuthCredentialPayload,
    ) -> Result<Value, AppError> {
        let mut request = self
            .http
            .post(endpoint)
            .timeout(std::time::Duration::from_secs(15))
            .form(&form);
        if let Some(secret) = &payload.client_secret {
            let credentials = format!(
                "{}:{}",
                form_encode(&client_id(payload)?),
                form_encode(secret)
            );
            let encoded = base64::engine::general_purpose::STANDARD.encode(credentials);
            request = request.header("authorization", format!("Basic {encoded}"));
        }
        let _ = credential_id;
        let response = request.send().await.map_err(|error| {
            AppError::new(ErrorCode::OAuthExchangeIncomplete, error.to_string())
        })?;
        if !response.status().is_success() {
            return Err(AppError::new(
                ErrorCode::OAuthExchangeIncomplete,
                format!("token endpoint returned {}", response.status()),
            ));
        }
        response
            .json::<Value>()
            .await
            .map_err(|error| AppError::new(ErrorCode::OAuthExchangeIncomplete, error.to_string()))
    }

    async fn revoke_token(
        &self,
        endpoint: &str,
        token: &str,
        hint: &str,
        payload: &OAuthCredentialPayload,
    ) -> (bool, Option<u16>) {
        let form = vec![
            ("token".to_string(), token.to_string()),
            ("token_type_hint".to_string(), hint.to_string()),
            (
                "client_id".to_string(),
                client_id(payload).unwrap_or_default(),
            ),
        ];
        let mut request = self
            .http
            .post(endpoint)
            .timeout(std::time::Duration::from_secs(10))
            .form(&form);
        if let Some(secret) = &payload.client_secret {
            let credentials = format!(
                "{}:{}",
                form_encode(&client_id(payload).unwrap_or_default()),
                form_encode(secret)
            );
            let encoded = base64::engine::general_purpose::STANDARD.encode(credentials);
            request = request.header("authorization", format!("Basic {encoded}"));
        }
        match request.send().await {
            Ok(response) => (
                response.status().is_success(),
                Some(response.status().as_u16()),
            ),
            Err(error) => {
                tracing::warn!("remote OAuth revocation failed: {error}");
                (false, None)
            }
        }
    }

    /// Registers (or reuses) the client used for this credential.
    async fn ensure_client(
        &self,
        credential_id: &str,
        payload: &mut OAuthCredentialPayload,
        discovery: &Discovery,
        url_client_id: Option<bool>,
    ) -> Result<ClientIdentity, AppError> {
        if let Some(information) = &payload.client_information {
            if let Some(id) = information["client_id"].as_str() {
                return Ok(ClientIdentity {
                    client_id: id.to_string(),
                });
            }
        }
        let use_url_client = url_client_id.unwrap_or(self.url_client_id);
        if use_url_client {
            if let Some(client_id) = self.metadata_client_id(credential_id) {
                payload.client_id = Some(client_id.clone());
                payload.client_information = Some(json!({
                    "client_id": client_id,
                    "issuer": discovery.issuer,
                }));
                self.save_payload(credential_id, payload).await?;
                return Ok(ClientIdentity { client_id });
            }
        }
        let Some(registration_endpoint) = &discovery.registration_endpoint else {
            return Err(AppError::new(
                ErrorCode::OAuthNotSupported,
                "The authorization server supports neither URL client metadata nor dynamic registration",
            ));
        };
        let body = json!({
            "redirect_uris": [self.redirect_url(credential_id)],
            "token_endpoint_auth_method": "none",
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "client_name": "ToolHome",
            "client_uri": self.public_url.as_str(),
            "software_id": "toolhome",
            "software_version": "0.1.0",
            "scope": payload.scope,
        });
        let response = self
            .http
            .post(registration_endpoint)
            .timeout(std::time::Duration::from_secs(15))
            .json(&body)
            .send()
            .await
            .map_err(|error| AppError::new(ErrorCode::OAuthNotSupported, error.to_string()))?;
        if !response.status().is_success() {
            return Err(AppError::new(
                ErrorCode::OAuthNotSupported,
                format!("dynamic client registration returned {}", response.status()),
            ));
        }
        let registered: Value = response
            .json()
            .await
            .map_err(|error| AppError::new(ErrorCode::OAuthNotSupported, error.to_string()))?;
        let client_id = registered["client_id"]
            .as_str()
            .ok_or_else(|| {
                AppError::new(
                    ErrorCode::OAuthNotSupported,
                    "dynamic client registration returned no client_id",
                )
            })?
            .to_string();
        payload.client_id = Some(client_id.clone());
        payload.client_secret = registered["client_secret"].as_str().map(ToOwned::to_owned);
        payload.client_information = Some(json!({
            "client_id": client_id,
            "client_secret": registered["client_secret"],
            "issuer": discovery.issuer,
        }));
        self.save_payload(credential_id, payload).await?;
        Ok(ClientIdentity { client_id })
    }

    /// Discovers the resource's authorization server, if it publishes one.
    async fn discover(&self, resource_url: &str) -> Result<Option<Discovery>, AppError> {
        let resource = match Url::parse(resource_url) {
            Ok(url) => url,
            Err(_) => return Ok(None),
        };
        let mut candidates: Vec<Url> = Vec::new();
        if let Ok(url) = Url::parse(&format!(
            "{}/.well-known/oauth-protected-resource{}",
            resource.origin().ascii_serialization(),
            resource.path()
        )) {
            candidates.push(url);
        }
        if let Ok(url) = Url::parse(&format!(
            "{}/.well-known/oauth-protected-resource",
            resource.origin().ascii_serialization()
        )) {
            candidates.push(url);
        }
        for candidate in candidates {
            let Some(metadata) = self.fetch_json(&candidate).await else {
                continue;
            };
            let Some(servers) = metadata["authorization_servers"].as_array() else {
                continue;
            };
            for issuer in servers {
                let Some(issuer) = issuer.as_str() else {
                    continue;
                };
                if let Some(discovery) = self
                    .authorization_server(issuer, &resource, Some(metadata.clone()))
                    .await
                {
                    return Ok(Some(discovery));
                }
            }
        }
        // Some servers publish the authorization server at their own origin.
        Ok(self
            .authorization_server(
                resource.origin().ascii_serialization().as_str(),
                &resource,
                None,
            )
            .await)
    }

    async fn authorization_server(
        &self,
        issuer: &str,
        resource: &Url,
        resource_metadata: Option<Value>,
    ) -> Option<Discovery> {
        let base = Url::parse(issuer).ok()?;
        for path in [
            "/.well-known/oauth-authorization-server",
            "/.well-known/openid-configuration",
        ] {
            let url = Url::parse(&format!("{}{path}", base.origin().ascii_serialization())).ok()?;
            let Some(metadata) = self.fetch_json(&url).await else {
                continue;
            };
            let Some(authorization_endpoint) = metadata["authorization_endpoint"].as_str() else {
                continue;
            };
            // Prefer the origin's own declaration: some providers publish a
            // path-scoped resource identifier their authorization server rejects.
            let declared_resource = resource_metadata
                .as_ref()
                .and_then(|value| value["resource"].as_str())
                .map(ToOwned::to_owned);
            return Some(Discovery {
                issuer: issuer.to_string(),
                authorization_endpoint: authorization_endpoint.to_string(),
                token_endpoint: metadata["token_endpoint"].as_str()?.to_string(),
                registration_endpoint: metadata["registration_endpoint"]
                    .as_str()
                    .map(ToOwned::to_owned),
                resource: declared_resource.unwrap_or_else(|| resource.to_string()),
                metadata,
                resource_metadata,
            });
        }
        None
    }

    async fn fetch_json(&self, url: &Url) -> Option<Value> {
        let response = self
            .http
            .get(url.as_str())
            .timeout(std::time::Duration::from_secs(8))
            .header("accept", "application/json")
            .send()
            .await
            .ok()?;
        if !response.status().is_success() {
            return None;
        }
        response.json::<Value>().await.ok()
    }

    async fn server_for(
        &self,
        credential_id: &str,
        server_id: Option<&str>,
    ) -> Result<ServerRecord, AppError> {
        let candidates: Vec<ServerRecord> = self
            .store
            .list_servers()
            .await?
            .into_iter()
            .filter(|server| server.credential_id.as_deref() == Some(credential_id))
            .filter(|server| server_id.is_none_or(|id| server.id == id))
            .collect();
        let (server, total) = match candidates.len() {
            0 => {
                return Err(AppError::new(
                    ErrorCode::OAuthServerRequired,
                    "Attach the OAuth credential to a remote MCP server first",
                ));
            }
            1 => (candidates.into_iter().next().unwrap(), 1),
            _ => {
                return Err(AppError::new(
                    ErrorCode::OAuthServerRequired,
                    "OAuth credential must be attached to exactly one remote MCP server",
                ));
            }
        };
        if !matches!(server.transport, Transport::StreamableHttp { .. }) {
            return Err(AppError::new(
                ErrorCode::OAuthRemoteOnly,
                "OAuth is only available for remote MCP servers",
            ));
        }
        let _ = total;
        Ok(server)
    }

    async fn oauth_payload(&self, credential_id: &str) -> Result<OAuthCredentialPayload, AppError> {
        // The provider reads the payload as soon as it is constructed: a
        // missing or non-OAuth credential is a 404 with this wording, before
        // any flow state is touched.
        let payload = self
            .store
            .get_credential_payload(credential_id)
            .await?
            .map(|stored| stored.payload);
        match payload {
            Some(CredentialPayload::OAuth(payload)) => Ok(payload),
            _ => Err(AppError::new(
                ErrorCode::OAuthCredentialInvalid,
                "OAuth credential is unavailable",
            )
            .with_status(404)),
        }
    }

    async fn save_payload(
        &self,
        credential_id: &str,
        payload: &OAuthCredentialPayload,
    ) -> Result<(), AppError> {
        self.store
            .update_credential(
                credential_id,
                UpdateCredentialInput {
                    name: None,
                    payload: Some(CredentialPayload::OAuth(payload.clone())),
                },
            )
            .await?;
        Ok(())
    }

    async fn credential_value(&self, credential_id: &str) -> Result<Value, AppError> {
        let record = self
            .store
            .get_credential(credential_id)
            .await?
            .ok_or_else(|| AppError::new(ErrorCode::CredentialNotFound, "Credential not found"))?;
        Ok(serde_json::to_value(record).unwrap_or(Value::Null))
    }
}

struct Discovery {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    registration_endpoint: Option<String>,
    resource: String,
    metadata: Value,
    resource_metadata: Option<Value>,
}

struct ClientIdentity {
    client_id: String,
}

fn remote_url(server: &ServerRecord) -> Result<String, AppError> {
    match &server.transport {
        Transport::StreamableHttp { url, .. } => Ok(url.clone()),
        _ => Err(AppError::new(
            ErrorCode::OAuthRemoteOnly,
            "OAuth is only available for remote MCP servers",
        )),
    }
}

fn client_id(payload: &OAuthCredentialPayload) -> Result<String, AppError> {
    payload
        .client_information
        .as_ref()
        .and_then(|information| information["client_id"].as_str())
        .map(ToOwned::to_owned)
        .or_else(|| payload.client_id.clone())
        .ok_or_else(|| {
            AppError::new(
                ErrorCode::OAuthNotSupported,
                "No client is registered for this credential",
            )
        })
}

fn apply_token(payload: &mut OAuthCredentialPayload, token: Value) {
    if let Some(access) = token["access_token"].as_str() {
        payload.access_token = Some(access.to_string());
    }
    if let Some(refresh) = token["refresh_token"].as_str() {
        payload.refresh_token = Some(refresh.to_string());
    }
    if let Some(id_token) = token["id_token"].as_str() {
        payload.id_token = Some(id_token.to_string());
    }
    if let Some(token_type) = token["token_type"].as_str() {
        payload.token_type = token_type.to_string();
    }
    if let Some(scope) = token["scope"].as_str() {
        payload.granted_scope = Some(scope.to_string());
    }
    payload.expires_in = token["expires_in"].as_i64();
    payload.expires_at = payload
        .expires_in
        .map(|seconds| now() + chrono::Duration::seconds(seconds));
}

fn token_expired(payload: &OAuthCredentialPayload) -> bool {
    payload
        .expires_at
        .is_some_and(|expires| expires <= now() + chrono::Duration::seconds(60))
}

fn now() -> Timestamp {
    chrono::Utc::now()
}

fn random_token(bytes: usize) -> String {
    let mut buffer = vec![0u8; bytes];
    rand::rng().fill_bytes(&mut buffer);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buffer)
}

fn pkce_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest)
}

/// `application/x-www-form-urlencoded` escaping for the Basic auth pair.
fn form_encode(value: &str) -> String {
    let encoded = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("value", value)
        .finish();
    encoded.trim_start_matches("value=").to_string()
}

/// Refreshes an expired OAuth access token before its payload is projected onto
/// an upstream request. Returns the payload unchanged when the token is still
/// valid, when no refresh token exists, or when the refresh fails — the
/// connection then surfaces the provider's own 401 instead of a made-up error.
pub async fn refresh_if_expired(
    store: &SqliteStore,
    credential_id: &str,
    payload: &OAuthCredentialPayload,
) -> Result<OAuthCredentialPayload, AppError> {
    if payload.refresh_token.is_none() {
        return Ok(payload.clone());
    }
    let expiring = payload
        .expires_at
        .is_some_and(|expires| expires <= now() + chrono::Duration::seconds(60));
    if !expiring && payload.access_token.is_some() {
        return Ok(payload.clone());
    }
    let Some(endpoint) = payload
        .discovery_state
        .as_ref()
        .and_then(|state| state["authorizationServerMetadata"]["token_endpoint"].as_str())
        .map(ToOwned::to_owned)
    else {
        return Ok(payload.clone());
    };
    let http = reqwest::Client::new();
    let mut form = vec![
        ("grant_type".to_string(), "refresh_token".to_string()),
        (
            "refresh_token".to_string(),
            payload.refresh_token.clone().unwrap_or_default(),
        ),
        (
            "client_id".to_string(),
            client_id(payload).unwrap_or_default(),
        ),
    ];
    if let Some(scope) = &payload.granted_scope {
        form.push(("scope".to_string(), scope.clone()));
    }
    // RFC 8707: an authorization server that binds tokens to a resource
    // requires the same indicator on refresh.
    if let Some(resource) = payload.resource_url.clone().or_else(|| {
        payload.discovery_state.as_ref().and_then(|state| {
            state["resourceMetadata"]["resource"]
                .as_str()
                .map(ToOwned::to_owned)
        })
    }) {
        form.push(("resource".to_string(), resource));
    }
    let mut request = http
        .post(&endpoint)
        .timeout(std::time::Duration::from_secs(15))
        .form(&form);
    if let Some(secret) = &payload.client_secret {
        let credentials = format!(
            "{}:{}",
            form_encode(&client_id(payload).unwrap_or_default()),
            form_encode(secret)
        );
        let encoded = base64::engine::general_purpose::STANDARD.encode(credentials);
        request = request.header("authorization", format!("Basic {encoded}"));
    }
    let token = match request.send().await {
        Ok(response) if response.status().is_success() => match response.json::<Value>().await {
            Ok(token) => token,
            Err(error) => {
                tracing::warn!("OAuth refresh returned unreadable JSON: {error}");
                return Ok(payload.clone());
            }
        },
        Ok(response) => {
            tracing::warn!(
                "OAuth refresh for {credential_id} returned {}",
                response.status()
            );
            return Ok(payload.clone());
        }
        Err(error) => {
            tracing::warn!("OAuth refresh for {credential_id} failed: {error}");
            return Ok(payload.clone());
        }
    };
    let mut refreshed = payload.clone();
    apply_token(&mut refreshed, token);
    store
        .update_credential(
            credential_id,
            UpdateCredentialInput {
                name: None,
                payload: Some(CredentialPayload::OAuth(refreshed.clone())),
            },
        )
        .await?;
    Ok(refreshed)
}
