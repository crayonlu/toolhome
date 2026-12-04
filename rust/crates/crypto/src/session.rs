//! Console sessions: a short-lived HS256 JWT signed with a master-key derivative.

use chrono::{Duration, Utc};
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation, decode, encode};
use serde::{Deserialize, Serialize};

use toolhome_core::error::{AppError, ErrorCode};

const ISSUER: &str = "toolhome";
const AUDIENCE: &str = "toolhome-control";
const TTL_HOURS: i64 = 8;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionClaims {
    pub sub: String,
    pub name: String,
    pub kind: String,
    pub iss: String,
    pub aud: String,
    pub iat: i64,
    pub exp: i64,
}

#[derive(Clone)]
pub struct SessionService {
    encoding: EncodingKey,
    decoding: DecodingKey,
}

impl SessionService {
    pub fn new(master_key: &str) -> Self {
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(format!("toolhome.session:{master_key}").as_bytes());
        Self {
            encoding: EncodingKey::from_secret(&digest),
            decoding: DecodingKey::from_secret(&digest),
        }
    }

    pub fn issue(&self, key_id: &str, name: &str) -> Result<String, AppError> {
        let issued = Utc::now();
        let claims = SessionClaims {
            sub: key_id.to_string(),
            name: name.to_string(),
            kind: "control".to_string(),
            iss: ISSUER.to_string(),
            aud: AUDIENCE.to_string(),
            iat: issued.timestamp(),
            exp: (issued + Duration::hours(TTL_HOURS)).timestamp(),
        };
        encode(&Header::new(Algorithm::HS256), &claims, &self.encoding)
            .map_err(|error| AppError::internal(format!("cannot sign session: {error}")))
    }

    pub fn verify(&self, token: &str) -> Result<SessionClaims, AppError> {
        let mut validation = Validation::new(Algorithm::HS256);
        validation.set_issuer(&[ISSUER]);
        validation.set_audience(&[AUDIENCE]);
        decode::<SessionClaims>(token, &self.decoding, &validation)
            .map(|data| data.claims)
            .map_err(|_| {
                AppError::new(
                    ErrorCode::Unauthorized,
                    "Control session is invalid or expired",
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issues_and_verifies() {
        let service = SessionService::new("master-key-0000000000000000000000000000");
        let token = service.issue("key-id", "laptop").unwrap();
        let claims = service.verify(&token).unwrap();
        assert_eq!(claims.sub, "key-id");
        assert_eq!(claims.name, "laptop");
    }

    #[test]
    fn rejects_a_token_from_another_master_key() {
        let first = SessionService::new("master-key-0000000000000000000000000000");
        let second = SessionService::new("other-key-00000000000000000000000000000");
        let token = first.issue("key-id", "laptop").unwrap();
        assert!(second.verify(&token).is_err());
    }

    #[test]
    fn rejects_garbage() {
        let service = SessionService::new("master-key-0000000000000000000000000000");
        assert!(service.verify("not-a-jwt").is_err());
    }
}
