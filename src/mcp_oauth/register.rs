use reqwest::header::{ACCEPT, CONTENT_TYPE};
use serde::Deserialize;
use serde_json::json;

use super::{fetch, Discovery, OAuthError, OAuthHttp, UrlPolicy};
use crate::session::mcp::mcp_auth_store::ClientRegistration;

const CLIENT_NAME: &str = "Agent of Empires";

#[derive(Deserialize)]
struct RegistrationResponse {
    client_id: String,
    client_secret: Option<String>,
    token_endpoint_auth_method: Option<String>,
}

pub async fn register_client(
    http: &OAuthHttp,
    discovery: &Discovery,
    redirect_uri: &str,
) -> Result<ClientRegistration, OAuthError> {
    let (_, policy) = UrlPolicy::for_resource(&discovery.resource)?;
    let endpoint = discovery
        .auth_server
        .registration_endpoint
        .as_deref()
        .ok_or(OAuthError::NoRegistrationEndpoint)?;
    let endpoint = policy.check(endpoint)?;
    let mut grant_types = vec!["authorization_code"];
    if discovery.supports_refresh_grant {
        grant_types.push("refresh_token");
    }
    let body = json!({
        "client_name": CLIENT_NAME,
        "redirect_uris": [redirect_uri],
        "grant_types": grant_types,
        "response_types": ["code"],
        "token_endpoint_auth_method": "none",
    });
    let request = http
        .0
        .post(endpoint)
        .header(CONTENT_TYPE, "application/json")
        .header(ACCEPT, "application/json")
        .body(body.to_string())
        .build()?;
    let fetched = fetch(http, &policy, request).await?;
    if fetched.status.is_redirection() {
        return Err(OAuthError::Redirected);
    }
    if !fetched.status.is_success() {
        return Err(OAuthError::RegistrationRejected {
            status: fetched.status.as_u16(),
        });
    }
    let response: RegistrationResponse = serde_json::from_slice(&fetched.body)
        .map_err(|_| OAuthError::InvalidResponse("client registration response"))?;
    if response.client_id.is_empty() {
        return Err(OAuthError::InvalidResponse("client registration response"));
    }
    let secret = response.client_secret.filter(|secret| !secret.is_empty());
    let (client_secret, secret_in_body) = match response.token_endpoint_auth_method.as_deref() {
        None | Some("client_secret_basic") => (secret, false),
        Some("client_secret_post") => (secret, true),
        Some("none") => (None, false),
        Some(_) => {
            return Err(OAuthError::InvalidResponse(
                "client registration authentication method",
            ))
        }
    };
    Ok(ClientRegistration {
        client_id: response.client_id,
        client_secret,
        secret_in_body,
        redirect_uri: redirect_uri.to_string(),
    })
}
