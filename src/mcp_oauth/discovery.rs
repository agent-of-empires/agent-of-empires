use reqwest::header::{ACCEPT, CONTENT_TYPE, WWW_AUTHENTICATE};
use reqwest::{StatusCode, Url};
use rmcp::transport::auth::WWWAuthenticateParams;
use serde::Deserialize;

use super::{get_following_redirects, Fetched, OAuthError, OAuthHttp, UrlPolicy};
use crate::session::mcp::mcp_auth_store::AuthServerMetadata;

#[derive(Debug, Clone)]
pub struct Discovery {
    pub resource: String,
    pub auth_server: AuthServerMetadata,
    pub scopes: Vec<String>,
    pub supports_refresh_grant: bool,
}

#[derive(Deserialize)]
struct ProtectedResourceMetadata {
    resource: String,
    #[serde(default)]
    authorization_servers: Vec<String>,
    scopes_supported: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct AuthServerDocument {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    registration_endpoint: Option<String>,
    revocation_endpoint: Option<String>,
    code_challenge_methods_supported: Option<Vec<String>>,
    #[serde(default)]
    grant_types_supported: Vec<String>,
}

const VERIFY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const PROBE_BODY: &str = r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"Agent of Empires","version":"0"}}}"#;

pub async fn discover(http: &OAuthHttp, resource_url: &str) -> Result<Discovery, OAuthError> {
    let (resource, policy) = UrlPolicy::for_resource(resource_url)?;
    let challenge = probe(http, &resource).await?;
    let metadata =
        resource_metadata(http, &policy, &resource, challenge.resource_metadata_url).await?;

    if !same_resource(&resource, &metadata.resource) {
        return Err(OAuthError::ResourceMismatch);
    }
    let issuer = metadata
        .authorization_servers
        .first()
        .ok_or(OAuthError::InvalidMetadata("no authorization server"))?;
    let (auth_server, supports_refresh_grant) = auth_server_metadata(http, &policy, issuer).await?;

    let scopes = match challenge.scope {
        Some(scope) => scope.split_whitespace().map(str::to_string).collect(),
        None => metadata.scopes_supported.unwrap_or_default(),
    };
    Ok(Discovery {
        resource: metadata.resource,
        auth_server,
        scopes,
        supports_refresh_grant,
    })
}

fn same_resource(configured: &Url, advertised: &str) -> bool {
    let Ok(mut advertised) = Url::parse(advertised) else {
        return false;
    };
    let mut configured = configured.clone();
    configured.set_fragment(None);
    advertised.set_fragment(None);
    configured == advertised
}

async fn probe(http: &OAuthHttp, resource: &Url) -> Result<WWWAuthenticateParams, OAuthError> {
    let response = http
        .0
        .post(resource.clone())
        .header(CONTENT_TYPE, "application/json")
        .header(ACCEPT, "application/json, text/event-stream")
        .body(PROBE_BODY)
        .send()
        .await?;
    match response.status() {
        StatusCode::UNAUTHORIZED => {}
        status if status.is_success() => {
            if let Some(session) = response
                .headers()
                .get("mcp-session-id")
                .filter(|value| value.to_str().is_ok())
                .cloned()
            {
                let _ = http
                    .0
                    .delete(resource.clone())
                    .header("mcp-session-id", session)
                    .send()
                    .await;
            }
            return Err(OAuthError::NotProtected);
        }
        status => return Err(OAuthError::unexpected_status(status, resource)),
    }
    let challenge = response
        .headers()
        .get_all(WWW_AUTHENTICATE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .find_map(bearer_challenge)
        .map(|value| WWWAuthenticateParams::parse(value, resource))
        .unwrap_or_default();
    Ok(challenge)
}

fn bearer_challenge(header: &str) -> Option<&str> {
    let is_bearer = |rest: &str| {
        rest.get(..6)
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("bearer"))
            && rest[6..]
                .chars()
                .next()
                .is_none_or(|next| next.is_ascii_whitespace())
    };
    let mut quoted = false;
    let mut escaped = false;
    let mut boundary = true;
    for (index, c) in header.char_indices() {
        if boundary && !c.is_ascii_whitespace() {
            if is_bearer(&header[index..]) {
                return Some(&header[index..]);
            }
            boundary = false;
        }
        match c {
            _ if escaped => escaped = false,
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            ',' if !quoted => boundary = true,
            _ => {}
        }
    }
    None
}

pub async fn verify_access(
    http: &OAuthHttp,
    resource: &str,
    access_token: &str,
) -> Result<bool, OAuthError> {
    let (resource, _) = UrlPolicy::for_resource(resource)?;
    let response = http
        .0
        .post(resource.clone())
        .header(CONTENT_TYPE, "application/json")
        .header(ACCEPT, "application/json, text/event-stream")
        .bearer_auth(access_token)
        .timeout(VERIFY_TIMEOUT)
        .body(PROBE_BODY)
        .send()
        .await?;
    match response.status() {
        status if status.is_success() => Ok(true),
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Ok(false),
        status => Err(OAuthError::unexpected_status(status, &resource)),
    }
}

async fn resource_metadata(
    http: &OAuthHttp,
    policy: &UrlPolicy,
    resource: &Url,
    advertised: Option<Url>,
) -> Result<ProtectedResourceMetadata, OAuthError> {
    if let Some(url) = advertised {
        let url = policy.check(url.as_str())?;
        let fetched = get_following_redirects(http, policy, url.clone()).await?;
        return parse_success(fetched, &url, "protected resource metadata");
    }
    let mut path_inserted = well_known(resource, "oauth-protected-resource");
    path_inserted.set_query(resource.query());
    let mut candidates = vec![path_inserted];
    if !trimmed_path(resource).is_empty() {
        candidates.push(at_path(resource, "/.well-known/oauth-protected-resource"));
    }
    for url in candidates {
        let fetched = get_following_redirects(http, policy, url.clone()).await?;
        if fetched.status.is_success() {
            return parse_success(fetched, &url, "protected resource metadata");
        }
    }
    Err(OAuthError::MissingResourceMetadata)
}

async fn auth_server_metadata(
    http: &OAuthHttp,
    policy: &UrlPolicy,
    issuer: &str,
) -> Result<(AuthServerMetadata, bool), OAuthError> {
    let issuer_url = policy.check(issuer)?;
    let mut candidates = vec![
        well_known(&issuer_url, "oauth-authorization-server"),
        well_known(&issuer_url, "openid-configuration"),
    ];
    let path = trimmed_path(&issuer_url);
    if !path.is_empty() {
        candidates.push(at_path(
            &issuer_url,
            &format!("{path}/.well-known/openid-configuration"),
        ));
    }
    for url in candidates {
        let fetched = get_following_redirects(http, policy, url.clone()).await?;
        if !fetched.status.is_success() {
            continue;
        }
        let document: AuthServerDocument =
            parse_success(fetched, &url, "authorization server metadata")?;
        return validate(policy, issuer, document);
    }
    Err(OAuthError::InvalidMetadata(
        "no authorization server metadata",
    ))
}

fn validate(
    policy: &UrlPolicy,
    issuer: &str,
    document: AuthServerDocument,
) -> Result<(AuthServerMetadata, bool), OAuthError> {
    if document.issuer != issuer {
        return Err(OAuthError::InvalidMetadata(
            "issuer differs from the advertised authorization server",
        ));
    }
    let s256 = document
        .code_challenge_methods_supported
        .is_some_and(|methods| methods.iter().any(|method| method == "S256"));
    if !s256 {
        return Err(OAuthError::InvalidMetadata("PKCE S256 is not supported"));
    }
    for endpoint in [
        Some(&document.authorization_endpoint),
        Some(&document.token_endpoint),
        document.registration_endpoint.as_ref(),
        document.revocation_endpoint.as_ref(),
    ]
    .into_iter()
    .flatten()
    {
        policy.check(endpoint)?;
    }
    let supports_refresh_grant = document
        .grant_types_supported
        .iter()
        .any(|grant| grant == "refresh_token");
    let metadata = AuthServerMetadata {
        issuer: document.issuer,
        authorization_endpoint: document.authorization_endpoint,
        token_endpoint: document.token_endpoint,
        registration_endpoint: document.registration_endpoint,
        revocation_endpoint: document.revocation_endpoint,
    };
    Ok((metadata, supports_refresh_grant))
}

fn well_known(base: &Url, name: &str) -> Url {
    at_path(base, &format!("/.well-known/{name}{}", trimmed_path(base)))
}

fn trimmed_path(url: &Url) -> &str {
    url.path().trim_end_matches('/')
}

fn at_path(base: &Url, path: &str) -> Url {
    let mut url = base.clone();
    url.set_path(path);
    url.set_query(None);
    url.set_fragment(None);
    url
}

fn parse_success<T: serde::de::DeserializeOwned>(
    fetched: Fetched,
    url: &Url,
    what: &'static str,
) -> Result<T, OAuthError> {
    if !fetched.status.is_success() {
        return Err(OAuthError::unexpected_status(fetched.status, url));
    }
    serde_json::from_slice(&fetched.body).map_err(|_| OAuthError::InvalidResponse(what))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bearer_challenge_is_found_among_other_schemes() {
        for (header, expected) in [
            (
                r#"Basic realm="legacy", Bearer resource_metadata="https://m.example/x""#,
                Some(r#"Bearer resource_metadata="https://m.example/x""#),
            ),
            (r#"Basic realm="a, Bearer b""#, None),
            (r#"bearer realm="x""#, Some(r#"bearer realm="x""#)),
            (r#"Basic realm="legacy""#, None),
            (r#"Bearerish x=1"#, None),
        ] {
            assert_eq!(bearer_challenge(header), expected, "{header}");
        }
    }

    #[test]
    fn the_issuer_must_match_the_advertised_one_exactly() {
        let (_, policy) = UrlPolicy::for_resource("https://auth.example.com/team").unwrap();
        let document = |issuer: &str| AuthServerDocument {
            issuer: issuer.into(),
            authorization_endpoint: "https://auth.example.com/authorize".into(),
            token_endpoint: "https://auth.example.com/token".into(),
            registration_endpoint: None,
            revocation_endpoint: None,
            code_challenge_methods_supported: Some(vec!["S256".into()]),
            grant_types_supported: Vec::new(),
        };
        assert!(validate(
            &policy,
            "https://auth.example.com/team",
            document("https://auth.example.com/team")
        )
        .is_ok());
        for advertised in ["https://auth.example.com/team/", "https://auth.example.com"] {
            assert!(
                matches!(
                    validate(
                        &policy,
                        advertised,
                        document("https://auth.example.com/team")
                    ),
                    Err(OAuthError::InvalidMetadata(_))
                ),
                "{advertised}"
            );
        }
    }

    #[test]
    fn an_advertised_resource_must_name_the_configured_path() {
        let configured = Url::parse("https://Example.com:443/a/../mcp/").unwrap();
        for (advertised, same) in [
            ("https://example.com/mcp/", true),
            ("https://example.com:443/mcp/#frag", true),
            ("https://example.com/mcp", false),
            ("https://example.com/mcp2/", false),
            ("http://example.com/mcp/", false),
            ("not a url", false),
        ] {
            assert_eq!(same_resource(&configured, advertised), same, "{advertised}");
        }
    }
}
