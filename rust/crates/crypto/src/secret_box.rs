//! AES-256-GCM envelope: `[0x01][nonce 12][tag 16][ciphertext]`, base64url.

use aes_gcm::aead::{Aead, KeyInit, OsRng, rand_core::RngCore};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sha2::{Digest, Sha256};

const VERSION: u8 = 1;
const NONCE_LEN: usize = 12;
const TAG_LEN: usize = 16;

#[derive(Debug, Clone)]
pub struct SecretBox {
    key: [u8; 32],
}

impl SecretBox {
    /// The key is `sha256(masterKey)`, exactly as the original derives it.
    pub fn new(master_key: &str) -> Self {
        let digest = Sha256::digest(master_key.as_bytes());
        let mut key = [0u8; 32];
        key.copy_from_slice(&digest);
        Self { key }
    }

    pub fn encrypt(&self, value: &serde_json::Value) -> String {
        let cipher = Aes256Gcm::new_from_slice(&self.key).expect("32-byte key");
        let mut nonce_bytes = [0u8; NONCE_LEN];
        OsRng.fill_bytes(&mut nonce_bytes);
        let nonce = Nonce::from_slice(&nonce_bytes);
        let plaintext = serde_json::to_vec(value).unwrap_or_default();
        let sealed = cipher
            .encrypt(nonce, plaintext.as_slice())
            .expect("encrypt");
        let mut payload = Vec::with_capacity(1 + NONCE_LEN + TAG_LEN + sealed.len());
        payload.push(VERSION);
        payload.extend_from_slice(&nonce_bytes);
        // aes-gcm returns ciphertext || tag.
        let (ciphertext, tag) = sealed.split_at(sealed.len() - TAG_LEN);
        payload.extend_from_slice(tag);
        payload.extend_from_slice(ciphertext);
        URL_SAFE_NO_PAD.encode(payload)
    }

    pub fn decrypt(&self, value: &str) -> Result<serde_json::Value, CryptoError> {
        let payload = URL_SAFE_NO_PAD
            .decode(value)
            .map_err(|_| CryptoError::InvalidPayload)?;
        if payload.len() < 1 + NONCE_LEN + TAG_LEN || payload[0] != VERSION {
            return Err(CryptoError::InvalidPayload);
        }
        let nonce = Nonce::from_slice(&payload[1..1 + NONCE_LEN]);
        let tag = &payload[1 + NONCE_LEN..1 + NONCE_LEN + TAG_LEN];
        let ciphertext = &payload[1 + NONCE_LEN + TAG_LEN..];
        let mut sealed = Vec::with_capacity(ciphertext.len() + TAG_LEN);
        sealed.extend_from_slice(ciphertext);
        sealed.extend_from_slice(tag);
        let cipher = Aes256Gcm::new_from_slice(&self.key).expect("32-byte key");
        let plaintext = cipher
            .decrypt(nonce, sealed.as_slice())
            .map_err(|_| CryptoError::InvalidPayload)?;
        serde_json::from_slice(&plaintext).map_err(|_| CryptoError::InvalidPayload)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CryptoError {
    #[error("Invalid encrypted payload")]
    InvalidPayload,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn round_trips_a_payload() {
        let boxed = SecretBox::new("master-key-0000000000000000000000000000");
        let value = json!({"type": "bearer", "token": "secret"});
        let encrypted = boxed.encrypt(&value);
        assert_eq!(boxed.decrypt(&encrypted).unwrap(), value);
    }

    #[test]
    fn rejects_a_tampered_payload() {
        let boxed = SecretBox::new("master-key-0000000000000000000000000000");
        let encrypted = boxed.encrypt(&json!({"token": "secret"}));
        let mut bytes = URL_SAFE_NO_PAD.decode(&encrypted).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        let tampered = URL_SAFE_NO_PAD.encode(bytes);
        assert!(boxed.decrypt(&tampered).is_err());
    }

    #[test]
    fn a_different_master_key_cannot_decrypt() {
        let first = SecretBox::new("master-key-0000000000000000000000000000");
        let second = SecretBox::new("other-key-00000000000000000000000000000");
        let encrypted = first.encrypt(&json!({"token": "secret"}));
        assert!(second.decrypt(&encrypted).is_err());
    }

    #[test]
    fn ciphertext_differs_each_time() {
        let boxed = SecretBox::new("master-key-0000000000000000000000000000");
        let value = json!({"token": "secret"});
        assert_ne!(boxed.encrypt(&value), boxed.encrypt(&value));
    }
}
