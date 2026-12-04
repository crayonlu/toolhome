//! API keys: a prefixed random secret, stored only as an HMAC-SHA256 digest.

use hmac::{Hmac, Mac};
use rand::RngCore;
use sha2::Sha256;

use toolhome_core::models::ApiKeyKind;

type HmacSha256 = Hmac<Sha256>;

#[derive(Debug, Clone)]
pub struct GeneratedApiKey {
    pub secret: String,
    pub prefix: String,
    pub digest: String,
}

#[derive(Debug, Clone)]
pub struct ApiKeyHasher {
    pepper: String,
}

impl ApiKeyHasher {
    pub fn new(pepper: impl Into<String>) -> Self {
        Self {
            pepper: pepper.into(),
        }
    }

    pub fn generate(&self, kind: ApiKeyKind) -> GeneratedApiKey {
        let mut bytes = [0u8; 32];
        rand::rng().fill_bytes(&mut bytes);
        let secret = format!(
            "{}{}",
            kind.prefix(),
            base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, bytes)
        );
        let display_prefix: String = secret.chars().take(kind.prefix().len() + 8).collect();
        GeneratedApiKey {
            digest: self.digest(&secret),
            prefix: display_prefix,
            secret,
        }
    }

    pub fn digest(&self, secret: &str) -> String {
        let mut mac = HmacSha256::new_from_slice(self.pepper.as_bytes()).expect("hmac key");
        mac.update(secret.as_bytes());
        hex::encode(mac.finalize().into_bytes())
    }

    pub fn verify(&self, secret: &str, expected_hex: &str) -> bool {
        let actual = self.digest(secret);
        // Constant-time comparison over equal-length hex strings.
        if actual.len() != expected_hex.len() {
            return false;
        }
        let mut diff = 0u8;
        for (left, right) in actual.bytes().zip(expected_hex.bytes()) {
            diff |= left ^ right;
        }
        diff == 0
    }

    pub fn kind_for(&self, secret: &str) -> Option<ApiKeyKind> {
        if secret.starts_with(ApiKeyKind::Control.prefix()) {
            Some(ApiKeyKind::Control)
        } else if secret.starts_with(ApiKeyKind::Access.prefix()) {
            Some(ApiKeyKind::Access)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_keys_carry_their_kind_prefix() {
        let hasher = ApiKeyHasher::new("pepper");
        let key = hasher.generate(ApiKeyKind::Control);
        assert!(key.secret.starts_with("tch_ctl_"));
        assert_eq!(key.prefix.len(), "tch_ctl_".len() + 8);
        assert_eq!(hasher.kind_for(&key.secret), Some(ApiKeyKind::Control));
        assert!(hasher.verify(&key.secret, &key.digest));
    }

    #[test]
    fn access_keys_use_a_different_prefix_and_do_not_verify_as_control() {
        let hasher = ApiKeyHasher::new("pepper");
        let key = hasher.generate(ApiKeyKind::Access);
        assert!(key.secret.starts_with("tch_mcp_"));
        assert_eq!(hasher.kind_for(&key.secret), Some(ApiKeyKind::Access));
        assert!(!hasher.verify("tch_ctl_other", &key.digest));
    }

    #[test]
    fn unknown_prefixes_are_rejected() {
        let hasher = ApiKeyHasher::new("pepper");
        assert_eq!(hasher.kind_for("nope"), None);
    }
}
