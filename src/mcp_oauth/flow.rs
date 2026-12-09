use oauth2::PkceCodeChallenge;
use reqwest::Url;

use super::{Discovery, OAuthError, UrlPolicy};
use crate::session::mcp::mcp_auth_store::ClientRegistration;

pub struct Pkce {
    pub verifier: String,
    pub challenge: String,
}

impl Pkce {
    pub fn generate() -> Pkce {
        let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
        Pkce {
            verifier: verifier.secret().clone(),
            challenge: challenge.as_str().to_string(),
        }
    }
}

impl std::fmt::Debug for Pkce {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pkce")
            .field("verifier", &"<redacted>")
            .field("challenge", &self.challenge)
            .finish()
    }
}

pub fn authorization_url(
    discovery: &Discovery,
    client: &ClientRegistration,
    redirect_uri: &str,
    state: &str,
    pkce: &Pkce,
) -> Result<Url, OAuthError> {
    let (_, policy) = UrlPolicy::for_resource(&discovery.resource)?;
    let mut url = policy.check(&discovery.auth_server.authorization_endpoint)?;
    {
        let mut query = url.query_pairs_mut();
        query
            .append_pair("response_type", "code")
            .append_pair("client_id", &client.client_id)
            .append_pair("redirect_uri", redirect_uri)
            .append_pair("state", state)
            .append_pair("code_challenge", &pkce.challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("resource", &discovery.resource);
        if !discovery.scopes.is_empty() {
            query.append_pair("scope", &discovery.scopes.join(" "));
        }
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::mcp::mcp_auth_store::AuthServerMetadata;
    use base64::Engine;
    use sha2::{Digest, Sha256};

    #[test]
    fn pkce_challenge_is_s256_of_verifier() {
        let pkce = Pkce::generate();
        let expected = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(Sha256::digest(pkce.verifier.as_bytes()));
        assert_eq!(pkce.challenge, expected);
        assert!((43..=128).contains(&pkce.verifier.len()));
        assert_ne!(Pkce::generate().verifier, pkce.verifier);
        assert!(!format!("{pkce:?}").contains(&pkce.verifier));
    }

    #[test]
    fn authorization_url_carries_pkce_state_scope_and_resource() {
        let discovery = Discovery {
            resource: "https://mcp.example.com/mcp".to_string(),
            auth_server: AuthServerMetadata {
                issuer: "https://auth.example.com".to_string(),
                authorization_endpoint: "https://auth.example.com/authorize?tenant=a".to_string(),
                token_endpoint: "https://auth.example.com/token".to_string(),
                registration_endpoint: None,
                revocation_endpoint: None,
            },
            scopes: vec!["read".to_string(), "write".to_string()],
            supports_refresh_grant: true,
        };
        let client = ClientRegistration {
            client_id: "client-1".to_string(),
            client_secret: None,
            secret_in_body: false,
            redirect_uri: "http://127.0.0.1:1/callback".to_string(),
        };
        let pkce = Pkce::generate();
        let url =
            authorization_url(&discovery, &client, &client.redirect_uri, "state-1", &pkce).unwrap();
        assert_eq!(url.host_str(), Some("auth.example.com"));
        assert_eq!(url.path(), "/authorize");
        let pairs: Vec<(String, String)> = url.query_pairs().into_owned().collect();
        let expected = [
            ("tenant", "a"),
            ("response_type", "code"),
            ("client_id", "client-1"),
            ("redirect_uri", "http://127.0.0.1:1/callback"),
            ("state", "state-1"),
            ("code_challenge", pkce.challenge.as_str()),
            ("code_challenge_method", "S256"),
            ("resource", "https://mcp.example.com/mcp"),
            ("scope", "read write"),
        ]
        .map(|(key, value)| (key.to_string(), value.to_string()));
        assert_eq!(pairs, expected);
        assert!(!url.as_str().contains(&pkce.verifier));
    }
}
