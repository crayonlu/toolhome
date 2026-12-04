//! Signed request-state for MRTR continuations.
//!
//! When an upstream returns an `input_required` result the gateway mints a
//! signed `requestState` that binds the upstream's own opaque state to the
//! calling method and principal, TTL-bounded to one day. On echo the gateway
//! opens the token, rejects cross-invocation reuse, and forwards the stored
//! upstream state with the downstream's `inputResponses`.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use toolhome_core::error::{AppError, ErrorCode};

/// The gateway state sealed into every minted `requestState`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GatewayRequestState {
    pub aggregate: bool,
    pub server_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upstream_request_state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compact_invocation: Option<String>,
}

pub struct RequestStateCodec {
    codec: rmcp::model::RequestStateCodec,
}

impl RequestStateCodec {
    pub fn new(master_key: &str) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(master_key.as_bytes());
        let key = hasher.finalize();
        let codec = rmcp::model::RequestStateCodec::try_new(key.as_slice())
            .expect("sha256 output is a valid request-state key");
        Self { codec }
    }

    fn binding(method: &str, principal: &str) -> Vec<u8> {
        format!("{method}\0{principal}").into_bytes()
    }

    /// Mints a signed, TTL-bounded request state bound to method+principal.
    pub fn mint(
        &self,
        state: &GatewayRequestState,
        method: &str,
        principal: &str,
    ) -> Result<String, AppError> {
        let payload = serde_json::to_vec(state)
            .map_err(|error| AppError::new(ErrorCode::Internal, error.to_string()))?;
        let binding = Self::binding(method, principal);
        let options = rmcp::model::SealOptions::new()
            .associated_data(&binding)
            .ttl(Duration::from_secs(86_400));
        Ok(self.codec.seal_with(&payload, &options))
    }

    /// Opens a minted request state, verifying integrity, binding and TTL.
    pub fn open(
        &self,
        token: &str,
        method: &str,
        principal: &str,
    ) -> Result<GatewayRequestState, AppError> {
        let payload = self
            .codec
            .open_with(token, &Self::binding(method, principal))
            .map_err(|_| {
                AppError::new(
                    ErrorCode::InvalidInput,
                    String::from("Request state is invalid or expired"),
                )
            })?;
        serde_json::from_slice(&payload).map_err(|_| {
            AppError::new(
                ErrorCode::InvalidInput,
                String::from("Request state is invalid or expired"),
            )
        })
    }
}
