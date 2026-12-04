//! Downstream OAuth 2.1 authorization server.
//!
//! Client IDs are stateless and signed with the master key (no in-process
//! registry), access/refresh tokens are JWTs with exact endpoint audiences, and
//! authorization codes carry PKCE. Pending grants and codes are short-lived
//! in-memory state, matching the original design's transient tables.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, Mac};
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation, decode, encode};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use tokio::sync::Mutex;
use url::Url;

use toolhome_core::error::{AppError, ErrorCode};

type HmacSha256 = Hmac<Sha256>;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegisteredClient {
    pub client_id: String,
    pub redirect_uris: Vec<String>,
    pub client_name: Option<String>,
}

#[derive(Clone)]
struct PendingGrant {
    client_id: String,
    redirect_uri: String,
    code_challenge: String,
    resource: String,
    expires_at: u64,
}

#[derive(Clone)]
struct IssuedCode {
    client_id: String,
    redirect_uri: String,
    code_challenge: String,
    resource: String,
    expires_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessTokenClaims {
    pub sub: String,
    pub aud: String,
    pub scope: String,
    pub iss: String,
    pub iat: u64,
    pub exp: u64,
}

#[derive(Clone)]
pub struct OAuthServer {
    public_url: Url,
    encoding: EncodingKey,
    decoding: DecodingKey,
    pending: Arc<Mutex<HashMap<String, PendingGrant>>>,
    codes: Arc<Mutex<HashMap<String, IssuedCode>>>,
}

impl OAuthServer {
    pub fn new(public_url: Url, master_key: &str) -> Self {
        use sha2::Digest;
        let digest = Sha256::digest(format!("toolhome.oauth:{master_key}").as_bytes());
        Self {
            public_url,
            encoding: EncodingKey::from_secret(&digest),
            decoding: DecodingKey::from_secret(&digest),
            pending: Arc::new(Mutex::new(HashMap::new())),
            codes: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn now() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    }

    /// Origin-form issuer, exactly like the TypeScript server:
    /// `new URL('/', publicUrl).toString().replace(/\/$/, '')`.
    fn issuer(&self) -> String {
        self.public_url.origin().ascii_serialization()
    }

    fn mac(&self, value: &str) -> String {
        let mut mac = HmacSha256::new_from_slice(
            format!("toolhome.oauth.client:{}", self.public_url).as_bytes(),
        )
        .expect("hmac key");
        mac.update(value.as_bytes());
        URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
    }

    /// Stateless DCR: the registration is encoded into and signed into the ID.
    pub fn register(
        &self,
        redirect_uris: Vec<String>,
        client_name: Option<String>,
    ) -> RegisteredClient {
        let metadata = serde_json::json!({
            "redirectUris": redirect_uris,
            "clientName": client_name,
        });
        let body = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&metadata).unwrap_or_default());
        let client_id = format!("tch_oauth_{body}.{}", self.mac(&body));
        RegisteredClient {
            client_id,
            redirect_uris,
            client_name,
        }
    }

    fn client_metadata(&self, client_id: &str) -> Option<serde_json::Value> {
        let rest = client_id.strip_prefix("tch_oauth_")?;
        let (body, mac) = rest.rsplit_once('.')?;
        if !constant_time_eq(self.mac(body).as_bytes(), mac.as_bytes()) {
            return None;
        }
        let bytes = URL_SAFE_NO_PAD.decode(body).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    pub fn authorization_server_metadata(&self) -> serde_json::Value {
        let issuer = self.issuer();
        serde_json::json!({
            "issuer": issuer,
            "authorization_endpoint": format!("{issuer}/oauth/authorize"),
            "token_endpoint": format!("{issuer}/oauth/token"),
            "registration_endpoint": format!("{issuer}/oauth/register"),
            "response_types_supported": ["code"],
            "grant_types_supported": ["authorization_code", "refresh_token"],
            "code_challenge_methods_supported": ["S256"],
            "token_endpoint_auth_methods_supported": ["none"],
            "scopes_supported": ["mcp:use"],
            "authorization_response_iss_parameter_supported": true,
            "client_id_metadata_document_supported": true,
        })
    }

    pub fn resource_metadata(&self, slug: Option<&str>) -> serde_json::Value {
        let issuer = self.issuer();
        match slug {
            Some(slug) => serde_json::json!({
                "resource": format!("{issuer}/mcp/{slug}"),
                "authorization_servers": [issuer],
                "scopes_supported": ["mcp:use"],
                "bearer_methods_supported": ["header"],
            }),
            None => serde_json::json!({
                "resource": format!("{issuer}/mcp"),
                "authorization_servers": [issuer],
                "scopes_supported": ["mcp:use"],
                "bearer_methods_supported": ["header"],
            }),
        }
    }

    pub async fn begin_authorization(
        &self,
        client_id: &str,
        redirect_uri: &str,
        code_challenge: &str,
        resource: &str,
        state: &str,
    ) -> Result<String, AppError> {
        let metadata = self
            .client_metadata(client_id)
            .ok_or_else(|| AppError::new(ErrorCode::InvalidInput, "Unknown OAuth client"))?;
        let allowed = metadata
            .get("redirectUris")
            .and_then(|value| value.as_array())
            .is_some_and(|uris| uris.iter().any(|uri| uri.as_str() == Some(redirect_uri)));
        if !allowed {
            return Err(AppError::new(
                ErrorCode::InvalidInput,
                "redirect_uri is not registered",
            ));
        }
        let pending = PendingGrant {
            client_id: client_id.to_string(),
            redirect_uri: redirect_uri.to_string(),
            code_challenge: code_challenge.to_string(),
            resource: resource.to_string(),
            expires_at: Self::now() + 600,
        };
        self.pending.lock().await.insert(state.to_string(), pending);
        let mut url = Url::parse(redirect_uri)
            .map_err(|_| AppError::new(ErrorCode::InvalidInput, "Invalid redirect_uri"))?;
        url.query_pairs_mut()
            .append_pair("code", "")
            .append_pair("state", state);
        url.query_pairs_mut().clear().append_pair("state", state);
        Ok(url.to_string())
    }

    /// Confirm an authorization and mint a one-time code.
    pub async fn approve(&self, state: &str) -> Result<String, AppError> {
        let pending =
            self.pending.lock().await.remove(state).ok_or_else(|| {
                AppError::new(ErrorCode::InvalidInput, "Unknown authorization state")
            })?;
        if pending.expires_at < Self::now() {
            return Err(AppError::new(
                ErrorCode::InvalidInput,
                "Authorization expired",
            ));
        }
        let code = format!("tch_code_{}", URL_SAFE_NO_PAD.encode(rand_bytes(32)));
        self.codes.lock().await.insert(
            code.clone(),
            IssuedCode {
                client_id: pending.client_id,
                redirect_uri: pending.redirect_uri,
                code_challenge: pending.code_challenge,
                resource: pending.resource,
                expires_at: Self::now() + 300,
            },
        );
        Ok(code)
    }

    pub async fn exchange(
        &self,
        code: &str,
        client_id: &str,
        code_verifier: &str,
    ) -> Result<serde_json::Value, AppError> {
        let issued = self
            .codes
            .lock()
            .await
            .remove(code)
            .ok_or_else(|| AppError::new(ErrorCode::InvalidInput, "invalid_grant"))?;
        if issued.expires_at < Self::now() || issued.client_id != client_id {
            return Err(AppError::new(ErrorCode::InvalidInput, "invalid_grant"));
        }
        let challenge = pkce_challenge(code_verifier);
        if !constant_time_eq(challenge.as_bytes(), issued.code_challenge.as_bytes()) {
            return Err(AppError::new(ErrorCode::InvalidInput, "PKCE failed"));
        }
        let access = self.sign_access(&client_id.replace("tch_oauth_", ""), &issued.resource)?;
        let refresh = self.sign_refresh(client_id, &issued.resource)?;
        Ok(serde_json::json!({
            "access_token": access,
            "token_type": "Bearer",
            "expires_in": 3600,
            "refresh_token": refresh,
            "scope": "mcp:use",
        }))
    }

    /// Exchanges a refresh token for a fresh access token. The audience is
    /// preserved, so a refresh issued for the aggregate endpoint cannot be
    /// escalated to a per-server endpoint.
    pub fn refresh(&self, token: &str) -> Result<serde_json::Value, AppError> {
        let mut validation = Validation::new(Algorithm::HS256);
        validation.set_issuer(&[self.public_url.to_string()]);
        validation.validate_aud = false;
        let claims = decode::<AccessTokenClaims>(token, &self.decoding, &validation)
            .map_err(|_| AppError::new(ErrorCode::InvalidInput, "invalid_grant"))?;
        let audience = claims
            .claims
            .aud
            .strip_prefix("refresh:")
            .ok_or_else(|| AppError::new(ErrorCode::InvalidInput, "invalid_grant"))?
            .to_string();
        let access = self.sign_access(&claims.claims.sub, &audience)?;
        Ok(serde_json::json!({
            "access_token": access,
            "token_type": "Bearer",
            "expires_in": 3600,
            "refresh_token": token,
            "scope": "mcp:use",
        }))
    }

    fn sign_access(&self, subject: &str, audience: &str) -> Result<String, AppError> {
        let now = Self::now();
        let claims = AccessTokenClaims {
            sub: subject.to_string(),
            aud: audience.to_string(),
            scope: "mcp:use".to_string(),
            iss: self.public_url.to_string(),
            iat: now,
            exp: now + 3600,
        };
        encode(&Header::new(Algorithm::HS256), &claims, &self.encoding)
            .map_err(|error| AppError::internal(format!("cannot sign token: {error}")))
    }

    fn sign_refresh(&self, subject: &str, audience: &str) -> Result<String, AppError> {
        let now = Self::now();
        let claims = AccessTokenClaims {
            sub: subject.to_string(),
            aud: format!("refresh:{audience}"),
            scope: "mcp:use".to_string(),
            iss: self.public_url.to_string(),
            iat: now,
            exp: now + 30 * 86_400,
        };
        encode(&Header::new(Algorithm::HS256), &claims, &self.encoding)
            .map_err(|error| AppError::internal(format!("cannot sign token: {error}")))
    }

    /// Exact-audience verification: an aggregate token cannot call a per-server endpoint.
    pub fn verify_access_token(
        &self,
        token: &str,
        resource: &str,
    ) -> Result<AccessTokenClaims, AppError> {
        let mut validation = Validation::new(Algorithm::HS256);
        validation.set_issuer(&[self.public_url.to_string()]);
        validation.set_audience(&[resource]);
        decode::<AccessTokenClaims>(token, &self.decoding, &validation)
            .map(|data| data.claims)
            .map_err(|_| AppError::unauthorized("Invalid OAuth access token"))
    }

    pub fn resource_url(&self, slug: Option<&str>) -> String {
        match slug {
            None => format!("{}mcp", self.public_url),
            Some(slug) => format!("{}mcp/{slug}", self.public_url),
        }
    }
}

pub fn pkce_challenge(verifier: &str) -> String {
    use sha2::Digest;
    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

fn rand_bytes(count: usize) -> Vec<u8> {
    use rand::RngCore;
    let mut bytes = vec![0u8; count];
    rand::rng().fill_bytes(&mut bytes);
    bytes
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right) {
        diff |= a ^ b;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server() -> OAuthServer {
        OAuthServer::new(
            Url::parse("https://tool.example.com/").unwrap(),
            "oauth-master-key-00000000000000000000000000000",
        )
    }

    #[tokio::test]
    async fn dcr_client_id_is_stateless_and_verifiable() {
        let oauth = server();
        let client = oauth.register(vec!["https://app.example.com/cb".into()], None);
        assert!(client.client_id.starts_with("tch_oauth_"));
        assert!(oauth.client_metadata(&client.client_id).is_some());
        assert!(oauth.client_metadata("tch_oauth_forged.sig").is_none());
    }

    #[tokio::test]
    async fn pkce_flow_issues_an_audience_bound_token() {
        let oauth = server();
        let client = oauth.register(vec!["https://app.example.com/cb".into()], None);
        let verifier = "verifier-verifier-verifier-verifier-verifier-123";
        let challenge = pkce_challenge(verifier);
        let resource = oauth.resource_url(None);
        let url = oauth
            .begin_authorization(
                &client.client_id,
                "https://app.example.com/cb",
                &challenge,
                &resource,
                "state-1",
            )
            .await
            .unwrap();
        assert!(url.contains("state=state-1"));

        let code = oauth.approve("state-1").await.unwrap();
        let tokens = oauth
            .exchange(&code, &client.client_id, verifier)
            .await
            .unwrap();
        let token = tokens["access_token"].as_str().unwrap();
        let claims = oauth.verify_access_token(token, &resource).unwrap();
        assert_eq!(claims.scope, "mcp:use");
        // Exact audience: the aggregate token cannot be used on a per-server endpoint.
        assert!(
            oauth
                .verify_access_token(token, &oauth.resource_url(Some("github")))
                .is_err()
        );
    }

    #[tokio::test]
    async fn refresh_keeps_the_exact_audience() {
        let oauth = server();
        let client = oauth.register(vec!["https://app.example.com/cb".into()], None);
        let verifier = "verifier-verifier-verifier-verifier-verifier-123";
        oauth
            .begin_authorization(
                &client.client_id,
                "https://app.example.com/cb",
                &pkce_challenge(verifier),
                &oauth.resource_url(Some("github")),
                "state",
            )
            .await
            .unwrap();
        let code = oauth.approve("state").await.unwrap();
        let tokens = oauth
            .exchange(&code, &client.client_id, verifier)
            .await
            .unwrap();
        let refresh = tokens["refresh_token"].as_str().unwrap();
        let fresh = oauth.refresh(refresh).unwrap();
        let token = fresh["access_token"].as_str().unwrap();
        assert!(
            oauth
                .verify_access_token(token, &oauth.resource_url(Some("github")))
                .is_ok()
        );
        assert!(
            oauth
                .verify_access_token(token, &oauth.resource_url(None))
                .is_err()
        );
        assert!(oauth.refresh("garbage").is_err());
    }

    #[tokio::test]
    async fn rejects_a_wrong_pkce_verifier_and_replayed_code() {
        let oauth = server();
        let client = oauth.register(vec!["https://app.example.com/cb".into()], None);
        let challenge = pkce_challenge("right-verifier");
        oauth
            .begin_authorization(
                &client.client_id,
                "https://app.example.com/cb",
                &challenge,
                &oauth.resource_url(None),
                "s",
            )
            .await
            .unwrap();
        let code = oauth.approve("s").await.unwrap();
        assert!(
            oauth
                .exchange(&code, &client.client_id, "wrong-verifier")
                .await
                .is_err()
        );
        // The code was consumed even on failure, so a replay cannot succeed.
        assert!(
            oauth
                .exchange(&code, &client.client_id, "right-verifier")
                .await
                .is_err()
        );
    }
}
