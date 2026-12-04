//! Projects a credential payload onto the transport it authenticates.

use std::collections::BTreeMap;

use toolhome_core::models::CredentialPayload;

#[derive(Debug, Clone, Default)]
pub struct ResolvedCredential {
    pub headers: BTreeMap<String, String>,
    pub env: BTreeMap<String, String>,
}

/// Bearer, api-key and header credentials become HTTP headers; environment
/// credentials become child-process variables. OAuth is not ported yet, so its
/// token is used as a bearer when present.
pub fn resolve_credential(payload: Option<&CredentialPayload>) -> ResolvedCredential {
    let Some(payload) = payload else {
        return ResolvedCredential::default();
    };
    let mut resolved = ResolvedCredential::default();
    match payload {
        CredentialPayload::Bearer { token } => {
            resolved
                .headers
                .insert("authorization".into(), format!("Bearer {token}"));
        }
        CredentialPayload::ApiKey { header_name, value } => {
            resolved.headers.insert(header_name.clone(), value.clone());
        }
        CredentialPayload::Headers { headers } => {
            resolved.headers = headers.clone();
        }
        CredentialPayload::Env { variables } => {
            resolved.env = variables.clone();
        }
        CredentialPayload::OAuth(oauth) => {
            if let Some(token) = &oauth.access_token {
                resolved
                    .headers
                    .insert("authorization".into(), format!("Bearer {token}"));
            }
        }
    }
    resolved
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bearer_becomes_an_authorization_header() {
        let resolved = resolve_credential(Some(&CredentialPayload::Bearer {
            token: "abc".into(),
        }));
        assert_eq!(resolved.headers["authorization"], "Bearer abc");
        assert!(resolved.env.is_empty());
    }

    #[test]
    fn env_credentials_become_child_variables() {
        let mut variables = BTreeMap::new();
        variables.insert("GH_TOKEN".to_string(), "x".to_string());
        let resolved = resolve_credential(Some(&CredentialPayload::Env { variables }));
        assert_eq!(resolved.env["GH_TOKEN"], "x");
        assert!(resolved.headers.is_empty());
    }

    #[test]
    fn no_credential_resolves_to_nothing() {
        let resolved = resolve_credential(None);
        assert!(resolved.headers.is_empty() && resolved.env.is_empty());
    }
}
