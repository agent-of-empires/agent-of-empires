use std::future::Future;
use std::pin::Pin;
use std::time::{SystemTime, UNIX_EPOCH};

use oauth2::basic::{BasicClient, BasicErrorResponse, BasicErrorResponseType, BasicTokenResponse};
use oauth2::{
    AsyncHttpClient, AuthType, AuthorizationCode, ClientId, ClientSecret, HttpRequest,
    HttpResponse, PkceCodeVerifier, RedirectUrl, RefreshToken, RequestTokenError, TokenResponse,
    TokenUrl,
};

use super::{fetch, Discovery, Guarded, OAuthError, OAuthHttp, UrlPolicy};
use crate::session::mcp::mcp_auth_store::{AuthServerMetadata, ClientRegistration, TokenSet};

pub async fn exchange_code(
    http: &OAuthHttp,
    discovery: &Discovery,
    client: &ClientRegistration,
    redirect_uri: &str,
    code: &str,
    verifier: &str,
) -> Result<TokenSet, OAuthError> {
    let (_, policy) = UrlPolicy::for_resource(&discovery.resource)?;
    let token_url = token_url(&policy, &discovery.auth_server)?;
    let redirect_url = RedirectUrl::new(redirect_uri.to_string())
        .map_err(|_| OAuthError::InvalidUrl("unparsable redirect URI".to_string()))?;
    let response = oauth_client(client, token_url)
        .set_redirect_uri(redirect_url)
        .exchange_code(AuthorizationCode::new(code.to_string()))
        .set_pkce_verifier(PkceCodeVerifier::new(verifier.to_string()))
        .add_extra_param("resource", discovery.resource.clone())
        .request_async(&Guarded { http, policy })
        .await
        .map_err(token_error)?;
    Ok(token_set(response, None))
}

pub async fn refresh(
    http: &OAuthHttp,
    auth_server: &AuthServerMetadata,
    client: &ClientRegistration,
    resource: &str,
    refresh_token: &str,
) -> Result<TokenSet, OAuthError> {
    let (_, policy) = UrlPolicy::for_resource(resource)?;
    let token_url = token_url(&policy, auth_server)?;
    let presented = RefreshToken::new(refresh_token.to_string());
    let response = oauth_client(client, token_url)
        .exchange_refresh_token(&presented)
        .add_extra_param("resource", resource.to_string())
        .request_async(&Guarded { http, policy })
        .await
        .map_err(token_error)?;
    Ok(token_set(response, Some(refresh_token)))
}

pub async fn revoke(
    http: &OAuthHttp,
    auth_server: &AuthServerMetadata,
    client: &ClientRegistration,
    resource: &str,
    token: &str,
    hint: &str,
) -> Result<bool, OAuthError> {
    let Some(endpoint) = auth_server.revocation_endpoint.as_deref() else {
        return Ok(false);
    };
    let (_, policy) = UrlPolicy::for_resource(resource)?;
    let url = policy.check(endpoint)?;
    let request = {
        let mut form = oauth2::url::form_urlencoded::Serializer::new(String::new());
        form.append_pair("token", token)
            .append_pair("token_type_hint", hint);
        match &client.client_secret {
            Some(secret) if client.secret_in_body => {
                form.append_pair("client_id", &client.client_id)
                    .append_pair("client_secret", secret);
                http.0.post(url.clone())
            }
            Some(secret) => http
                .0
                .post(url.clone())
                .basic_auth(form_encode(&client.client_id), Some(form_encode(secret))),
            None => {
                form.append_pair("client_id", &client.client_id);
                http.0.post(url.clone())
            }
        }
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        )
        .body(form.finish())
        .build()?
    };
    let fetched = fetch(http, &policy, request).await?;
    if fetched.status.is_redirection() {
        return Err(OAuthError::Redirected);
    }
    if !fetched.status.is_success() {
        return Err(OAuthError::unexpected_status(fetched.status, &url));
    }
    Ok(true)
}

fn form_encode(value: &str) -> String {
    oauth2::url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

fn token_url(policy: &UrlPolicy, auth_server: &AuthServerMetadata) -> Result<TokenUrl, OAuthError> {
    Ok(TokenUrl::from_url(
        policy.check(&auth_server.token_endpoint)?,
    ))
}

fn oauth_client(
    client: &ClientRegistration,
    token_url: TokenUrl,
) -> BasicClient<
    oauth2::EndpointNotSet,
    oauth2::EndpointNotSet,
    oauth2::EndpointNotSet,
    oauth2::EndpointNotSet,
    oauth2::EndpointSet,
> {
    let oauth = BasicClient::new(ClientId::new(client.client_id.clone())).set_token_uri(token_url);
    match &client.client_secret {
        Some(secret) => {
            let auth_type = if client.secret_in_body {
                AuthType::RequestBody
            } else {
                AuthType::BasicAuth
            };
            oauth
                .set_client_secret(ClientSecret::new(secret.clone()))
                .set_auth_type(auth_type)
        }
        None => oauth,
    }
}

impl<'c> AsyncHttpClient<'c> for Guarded<'_> {
    type Error = OAuthError;
    type Future = Pin<Box<dyn Future<Output = Result<HttpResponse, OAuthError>> + Send + 'c>>;

    fn call(&'c self, request: HttpRequest) -> Self::Future {
        Box::pin(send(self.http, &self.policy, request))
    }
}

async fn send(
    http: &OAuthHttp,
    policy: &UrlPolicy,
    request: HttpRequest,
) -> Result<HttpResponse, OAuthError> {
    let request = reqwest::Request::try_from(request)?;
    let url = request.url().clone();
    let fetched = fetch(http, policy, request).await?;
    if fetched.status.is_redirection() {
        return Err(OAuthError::Redirected);
    }
    if fetched.status.is_server_error() {
        return Err(OAuthError::unexpected_status(fetched.status, &url));
    }
    let mut response = HttpResponse::new(fetched.body);
    *response.status_mut() = fetched.status;
    *response.headers_mut() = fetched.headers;
    Ok(response)
}

fn token_error(error: RequestTokenError<OAuthError, BasicErrorResponse>) -> OAuthError {
    match error {
        RequestTokenError::ServerResponse(response) => match response.error() {
            BasicErrorResponseType::InvalidGrant => OAuthError::InvalidGrant,
            BasicErrorResponseType::InvalidClient | BasicErrorResponseType::UnauthorizedClient => {
                OAuthError::ClientRejected
            }
            other => OAuthError::TokenRejected(other.to_string()),
        },
        RequestTokenError::Request(error) => error,
        RequestTokenError::Parse(..) | RequestTokenError::Other(_) => {
            OAuthError::InvalidResponse("token response")
        }
    }
}

fn token_set(response: BasicTokenResponse, previous_refresh_token: Option<&str>) -> TokenSet {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default();
    TokenSet {
        access_token: response.access_token().secret().clone(),
        expires_at: response
            .expires_in()
            .map(|lifetime| now.saturating_add(lifetime.as_secs())),
        issued_at: Some(now),
        refresh_token: response
            .refresh_token()
            .map(|token| token.secret().clone())
            .or_else(|| previous_refresh_token.map(str::to_string)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_errors_that_need_a_new_login_are_classified() {
        let cases = [
            (BasicErrorResponseType::InvalidGrant, true),
            (BasicErrorResponseType::InvalidClient, true),
            (BasicErrorResponseType::UnauthorizedClient, true),
            (BasicErrorResponseType::InvalidRequest, false),
            (BasicErrorResponseType::InvalidScope, false),
            (
                BasicErrorResponseType::Extension("temporarily_unavailable".to_string()),
                false,
            ),
        ];
        for (kind, needs_login) in cases {
            let response = BasicErrorResponse::new(kind.clone(), None, None);
            let error = token_error(RequestTokenError::ServerResponse(response));
            assert_eq!(error.needs_login(), needs_login, "{kind:?}: {error:?}");
        }
        assert!(!OAuthError::UnexpectedStatus {
            status: 503,
            url: "https://auth.example.com".to_string()
        }
        .needs_login());
    }
}
