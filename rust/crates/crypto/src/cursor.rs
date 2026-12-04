//! Signed pagination cursors: `v1.<base64url body>.<base64url mac>`.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;

use toolhome_core::error::{AppError, ErrorCode};

type HmacSha256 = Hmac<Sha256>;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CursorPayload {
    /// Identity of the result set the offset belongs to.
    pub key: String,
    pub offset: u64,
}

#[derive(Debug, Clone)]
pub struct CursorCodec {
    key: String,
}

impl CursorCodec {
    pub fn new(key: impl Into<String>) -> Self {
        Self { key: key.into() }
    }

    pub fn encode(&self, payload: &CursorPayload) -> String {
        let body =
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(payload).unwrap_or_else(|_| b"{}".to_vec()));
        let mac = self.mac(&body);
        format!("v1.{body}.{mac}")
    }

    pub fn decode(&self, value: &str, expected_key: &str) -> Result<CursorPayload, AppError> {
        let parts: Vec<&str> = value.split('.').collect();
        if parts.len() != 3 || parts[0] != "v1" {
            return Err(invalid_cursor());
        }
        let (body, mac) = (parts[1], parts[2]);
        if body.is_empty() || mac.is_empty() {
            return Err(invalid_cursor());
        }
        let expected = self.mac(body);
        if !constant_time_eq(expected.as_bytes(), mac.as_bytes()) {
            return Err(invalid_cursor());
        }
        let decoded = URL_SAFE_NO_PAD.decode(body).map_err(|_| invalid_cursor())?;
        let payload: CursorPayload =
            serde_json::from_slice(&decoded).map_err(|_| invalid_cursor())?;
        if payload.key != expected_key {
            return Err(invalid_cursor());
        }
        Ok(payload)
    }

    fn mac(&self, body: &str) -> String {
        let mut mac = HmacSha256::new_from_slice(self.key.as_bytes()).expect("hmac key");
        mac.update(format!("toolhome.cursor:{body}").as_bytes());
        URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
    }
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

fn invalid_cursor() -> AppError {
    AppError::new(ErrorCode::InvalidInput, "Cursor is invalid or stale").with_status(400)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        let codec = CursorCodec::new("key");
        let payload = CursorPayload {
            key: "result-set".into(),
            offset: 42,
        };
        let encoded = codec.encode(&payload);
        assert_eq!(codec.decode(&encoded, "result-set").unwrap(), payload);
    }

    #[test]
    fn rejects_a_cursor_for_another_result_set() {
        let codec = CursorCodec::new("key");
        let encoded = codec.encode(&CursorPayload {
            key: "a".into(),
            offset: 1,
        });
        assert!(codec.decode(&encoded, "b").is_err());
    }

    #[test]
    fn rejects_tampering_and_malformed_values() {
        let codec = CursorCodec::new("key");
        let encoded = codec.encode(&CursorPayload {
            key: "a".into(),
            offset: 1,
        });
        let mut parts: Vec<&str> = encoded.split('.').collect();
        parts[1] = "Zm9v";
        assert!(codec.decode(&parts.join("."), "a").is_err());
        assert!(codec.decode("v2.a.b", "a").is_err());
        assert!(codec.decode("garbage", "a").is_err());
    }
}
