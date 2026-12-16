mod discovery;
mod flow;
mod register;
mod token;

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use reqwest::header::{HeaderMap, LOCATION};
use reqwest::{StatusCode, Url};

pub use discovery::{discover, verify_access, Discovery};
pub use flow::{authorization_url, Pkce};
pub use register::register_client;
pub use token::{exchange_code, refresh, revoke};

const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const MAX_REDIRECTS: usize = 5;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, thiserror::Error)]
pub enum OAuthError {
    #[error("refused {0}: OAuth needs https, and loopback or private addresses only for an MCP server on one")]
    InsecureUrl(String),
    #[error("invalid URL: {0}")]
    InvalidUrl(String),
    #[error("the MCP server did not ask for an OAuth login")]
    NotProtected,
    #[error("the MCP server publishes no protected resource metadata")]
    MissingResourceMetadata,
    #[error("the protected resource metadata names a different resource")]
    ResourceMismatch,
    #[error("invalid OAuth metadata: {0}")]
    InvalidMetadata(&'static str),
    #[error("the authorization server does not support dynamic client registration")]
    NoRegistrationEndpoint,
    #[error("the authorization server rejected the client registration (HTTP {status})")]
    RegistrationRejected { status: u16 },
    #[error("the authorization server rejected the grant; log in again")]
    InvalidGrant,
    #[error("the authorization server no longer accepts this client; log in again")]
    ClientRejected,
    #[error("the authorization server rejected the token request: {0}")]
    TokenRejected(String),
    #[error("unexpected HTTP {status} from {url}")]
    UnexpectedStatus { status: u16, url: String },
    #[error("too many redirects")]
    TooManyRedirects,
    #[error("refused to follow a redirect from an OAuth endpoint")]
    Redirected,
    #[error("response exceeds {MAX_RESPONSE_BYTES} bytes")]
    ResponseTooLarge,
    #[error("malformed {0}")]
    InvalidResponse(&'static str),
    #[error("HTTP request failed: {0}")]
    Http(String),
}

impl OAuthError {
    pub fn needs_login(&self) -> bool {
        matches!(self, OAuthError::InvalidGrant | OAuthError::ClientRejected)
    }

    fn unexpected_status(status: StatusCode, url: &Url) -> Self {
        OAuthError::UnexpectedStatus {
            status: status.as_u16(),
            url: origin(url),
        }
    }
}

impl From<reqwest::Error> for OAuthError {
    fn from(error: reqwest::Error) -> Self {
        OAuthError::Http(error.without_url().to_string())
    }
}

#[derive(Clone)]
pub struct OAuthHttp(reqwest::Client);

fn client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(REQUEST_TIMEOUT)
}

pub fn http_client() -> Result<OAuthHttp, OAuthError> {
    Ok(OAuthHttp(client_builder().build()?))
}

impl OAuthHttp {
    async fn client_for(
        &self,
        policy: &UrlPolicy,
        url: &Url,
    ) -> Result<reqwest::Client, OAuthError> {
        let Some(host) = policy.resolved_host(url) else {
            return Ok(self.0.clone());
        };
        let port = url
            .port_or_known_default()
            .ok_or_else(|| OAuthError::InvalidUrl(origin(url)))?;
        let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), port))
            .await
            .map_err(|error| OAuthError::Http(error.to_string()))?
            .collect();
        if addrs.is_empty() || addrs.iter().any(|addr| !policy.admits(addr.ip())) {
            return Err(OAuthError::InsecureUrl(origin(url)));
        }
        Ok(client_builder().resolve_to_addrs(&host, &addrs).build()?)
    }
}

struct Guarded<'a> {
    http: &'a OAuthHttp,
    policy: UrlPolicy,
}

pub fn resource_url(raw: &str) -> Result<Url, OAuthError> {
    UrlPolicy::for_resource(raw).map(|(url, _)| url)
}

fn origin(url: &Url) -> String {
    match (url.host_str(), url.port()) {
        (Some(host), Some(port)) => format!("{}://{host}:{port}", url.scheme()),
        (Some(host), None) => format!("{}://{host}", url.scheme()),
        (None, _) => format!("a {} URL without a host", url.scheme()),
    }
}

fn parse_url(raw: &str) -> Result<Url, OAuthError> {
    let url = Url::parse(raw).map_err(|_| OAuthError::InvalidUrl("unparsable URL".to_string()))?;
    if !url.username().is_empty() || url.password().is_some() || url.host().is_none() {
        return Err(OAuthError::InvalidUrl(origin(&url)));
    }
    Ok(url)
}

fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(oauth2::url::Host::Domain(host)) => {
            let host = host.trim_end_matches('.').to_ascii_lowercase();
            host == "localhost" || host.ends_with(".localhost")
        }
        Some(oauth2::url::Host::Ipv4(ip)) => is_loopback_ip(ip.into()),
        Some(oauth2::url::Host::Ipv6(ip)) => is_loopback_ip(ip.into()),
        None => false,
    }
}

fn is_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => ip.is_loopback() || ip.is_unspecified(),
        IpAddr::V6(ip) => {
            ip.is_loopback()
                || ip.is_unspecified()
                || ip
                    .to_ipv4_mapped()
                    .is_some_and(|v4| v4.is_loopback() || v4.is_unspecified())
        }
    }
}

fn is_private_v4(ip: std::net::Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    ip.is_private() || ip.is_link_local() || (a == 100 && (64..128).contains(&b))
}

fn is_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_private_v4(ip),
        IpAddr::V6(ip) => {
            let first = ip.segments()[0];
            (first & 0xfe00) == 0xfc00
                || (first & 0xffc0) == 0xfe80
                || ip.to_ipv4_mapped().is_some_and(is_private_v4)
        }
    }
}

fn is_private_literal(url: &Url) -> bool {
    match url.host() {
        Some(oauth2::url::Host::Ipv4(ip)) => is_private_ip(ip.into()),
        Some(oauth2::url::Host::Ipv6(ip)) => is_private_ip(ip.into()),
        _ => false,
    }
}

#[derive(Debug, Clone)]
struct UrlPolicy {
    loopback: bool,
    private: bool,
    resource_host: Option<String>,
}

impl UrlPolicy {
    fn for_resource(raw: &str) -> Result<(Url, UrlPolicy), OAuthError> {
        let url = parse_url(raw)?;
        let policy = UrlPolicy {
            loopback: is_loopback(&url),
            private: is_private_literal(&url),
            resource_host: match url.host() {
                Some(oauth2::url::Host::Domain(host)) => Some(host.to_ascii_lowercase()),
                _ => None,
            },
        };
        match url.scheme() {
            "https" => Ok((url, policy)),
            "http" if policy.loopback => Ok((url, policy)),
            _ => Err(OAuthError::InsecureUrl(origin(&url))),
        }
    }

    fn admits(&self, ip: IpAddr) -> bool {
        self.loopback || (!is_loopback_ip(ip) && (self.private || !is_private_ip(ip)))
    }

    fn resolved_host(&self, url: &Url) -> Option<String> {
        if self.loopback {
            return None;
        }
        let Some(oauth2::url::Host::Domain(host)) = url.host() else {
            return None;
        };
        let host = host.to_ascii_lowercase();
        (self.resource_host.as_deref() != Some(host.as_str())).then_some(host)
    }

    fn check(&self, raw: &str) -> Result<Url, OAuthError> {
        let url = parse_url(raw)?;
        let loopback = is_loopback(&url);
        let reachable_inside = loopback || is_private_literal(&url);
        match url.scheme() {
            _ if loopback && !self.loopback => Err(OAuthError::InsecureUrl(origin(&url))),
            _ if reachable_inside && !self.loopback && !self.private => {
                Err(OAuthError::InsecureUrl(origin(&url)))
            }
            "https" => Ok(url),
            "http" if loopback => Ok(url),
            _ => Err(OAuthError::InsecureUrl(origin(&url))),
        }
    }

    fn next_hop(&self, current: &Url, location: &str) -> Result<Url, OAuthError> {
        let next = current
            .join(location)
            .map_err(|_| OAuthError::InvalidUrl("unparsable redirect location".to_string()))?;
        if current.scheme() == "https" && next.scheme() != "https" {
            return Err(OAuthError::InsecureUrl(origin(&next)));
        }
        self.check(next.as_str())
    }
}

struct Fetched {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

async fn fetch(
    http: &OAuthHttp,
    policy: &UrlPolicy,
    request: reqwest::Request,
) -> Result<Fetched, OAuthError> {
    let client = http.client_for(policy, request.url()).await?;
    let mut response = client.execute(request).await?;
    if response
        .content_length()
        .is_some_and(|length| length > MAX_RESPONSE_BYTES as u64)
    {
        return Err(OAuthError::ResponseTooLarge);
    }
    let status = response.status();
    let headers = std::mem::take(response.headers_mut());
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if body.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return Err(OAuthError::ResponseTooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(Fetched {
        status,
        headers,
        body,
    })
}

async fn get_following_redirects(
    http: &OAuthHttp,
    policy: &UrlPolicy,
    url: Url,
) -> Result<Fetched, OAuthError> {
    let mut url = url;
    for _ in 0..=MAX_REDIRECTS {
        let request = http
            .0
            .get(url.clone())
            .header(reqwest::header::ACCEPT, "application/json")
            .build()?;
        let fetched = fetch(http, policy, request).await?;
        if !fetched.status.is_redirection() {
            return Ok(fetched);
        }
        let location = fetched
            .headers
            .get(LOCATION)
            .and_then(|value| value.to_str().ok())
            .ok_or(OAuthError::InvalidResponse("redirect without a location"))?;
        url = policy.next_hop(&url, location)?;
    }
    Err(OAuthError::TooManyRedirects)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resource_url_requires_https_except_loopback() {
        let cases = [
            ("https://mcp.example.com/mcp", Some(false)),
            ("https://localhost/mcp", Some(true)),
            ("http://127.0.0.1:8080/mcp", Some(true)),
            ("http://127.1.2.3/mcp", Some(true)),
            ("http://localhost/mcp", Some(true)),
            ("http://api.localhost/mcp", Some(true)),
            ("http://[::1]:9/mcp", Some(true)),
            ("http://mcp.example.com/mcp", None),
            ("http://10.0.0.1/mcp", None),
            ("ftp://mcp.example.com/mcp", None),
            ("https://user:secret@mcp.example.com/mcp", None),
            ("not a url", None),
        ];
        for (raw, loopback) in cases {
            let policy = UrlPolicy::for_resource(raw).map(|(_, policy)| policy.loopback);
            assert_eq!(policy.ok(), loopback, "{raw}");
        }
    }

    const REMOTE: UrlPolicy = UrlPolicy {
        loopback: false,
        private: false,
        resource_host: None,
    };
    const LOCAL: UrlPolicy = UrlPolicy {
        loopback: true,
        private: false,
        resource_host: None,
    };

    #[test]
    fn resolved_addresses_follow_the_literal_rules() {
        let private = UrlPolicy::for_resource("https://10.1.2.3/mcp").unwrap().1;
        let named = UrlPolicy::for_resource("https://Mcp.example.com/mcp")
            .unwrap()
            .1;
        let cases = [
            ("93.184.216.34", true, true, true),
            ("10.0.0.5", false, true, true),
            ("100.64.0.1", false, true, true),
            ("169.254.169.254", false, true, true),
            ("127.0.0.1", false, false, true),
            ("::1", false, false, true),
            ("fd00::1", false, true, true),
            ("::ffff:10.0.0.5", false, true, true),
            ("::ffff:127.0.0.1", false, false, true),
            ("0.0.0.0", false, false, true),
        ];
        for (ip, remote, with_private, local) in cases {
            let ip: IpAddr = ip.parse().unwrap();
            assert_eq!(REMOTE.admits(ip), remote, "remote {ip}");
            assert_eq!(private.admits(ip), with_private, "private {ip}");
            assert_eq!(LOCAL.admits(ip), local, "loopback {ip}");
        }
        let hosts = [
            ("https://auth.example.com/t", Some("auth.example.com")),
            ("https://AUTH.example.com/t", Some("auth.example.com")),
            ("https://mcp.example.com/t", None),
            ("https://10.0.0.1/t", None),
        ];
        for (raw, expected) in hosts {
            let url = Url::parse(raw).unwrap();
            assert_eq!(named.resolved_host(&url).as_deref(), expected, "{raw}");
        }
        assert!(LOCAL
            .resolved_host(&Url::parse("https://auth.example.com/t").unwrap())
            .is_none());
    }

    #[tokio::test]
    async fn a_name_resolving_to_loopback_is_refused_before_connecting() {
        let http = http_client().unwrap();
        let (_, remote) = UrlPolicy::for_resource("https://mcp.example.com/mcp").unwrap();
        let request = http.0.get("https://localhost:1/x").build().unwrap();
        let Err(error) = fetch(&http, &remote, request).await else {
            panic!("a loopback name was fetched");
        };
        assert!(matches!(error, OAuthError::InsecureUrl(_)), "{error:?}");
    }

    #[test]
    fn server_supplied_private_literals_need_a_private_resource() {
        let private = UrlPolicy::for_resource("https://10.1.2.3/mcp").unwrap().1;
        let cases = [
            "https://10.0.0.1/token",
            "https://172.16.0.1/token",
            "https://172.31.255.1/token",
            "https://192.168.1.1/token",
            "https://169.254.169.254/token",
            "https://100.64.0.1/token",
            "https://100.127.255.1/token",
            "https://[fc00::1]/token",
            "https://[fd12::1]/token",
            "https://[fe80::1]/token",
            "https://[::ffff:10.0.0.1]/token",
        ];
        for raw in cases {
            assert!(REMOTE.check(raw).is_err(), "remote {raw}");
            assert!(private.check(raw).is_ok(), "private {raw}");
            assert!(LOCAL.check(raw).is_ok(), "loopback {raw}");
        }
        for raw in [
            "https://172.32.0.1/token",
            "https://100.128.0.1/token",
            "https://[2001:db8::1]/token",
            "https://auth.example.com/token",
        ] {
            assert!(REMOTE.check(raw).is_ok(), "{raw}");
        }
        assert!(private.check("https://127.0.0.1/token").is_err());
    }

    #[test]
    fn server_supplied_loopback_urls_need_a_loopback_resource() {
        let (remote, local) = (REMOTE, LOCAL);
        let cases = [
            ("https://auth.example.com/token", true, true),
            ("http://auth.example.com/token", false, false),
            ("http://127.0.0.1:8080/token", false, true),
            ("https://127.0.0.1:8080/token", false, true),
            ("https://localhost/token", false, true),
            ("https://api.localhost/token", false, true),
            ("http://[::1]:9/token", false, true),
            ("https://[::ffff:127.0.0.1]/token", false, true),
            ("https://[::ffff:7f00:1]/token", false, true),
            ("https://0.0.0.0/token", false, true),
            ("https://[::]/token", false, true),
            ("https://user:secret@auth.example.com/token", false, false),
        ];
        for (raw, from_remote, from_local) in cases {
            assert_eq!(remote.check(raw).is_ok(), from_remote, "remote {raw}");
            assert_eq!(local.check(raw).is_ok(), from_local, "local {raw}");
        }
    }

    #[test]
    fn redirect_hops_never_downgrade_or_reach_loopback_from_remote() {
        let (remote, local) = (REMOTE, LOCAL);
        let https = Url::parse("https://auth.example.com/.well-known/a").unwrap();
        let http_local = Url::parse("http://127.0.0.1:9/.well-known/a").unwrap();
        let cases = [
            (&remote, &https, "/.well-known/b", true),
            (&remote, &https, "https://other.example.com/b", true),
            (&remote, &https, "http://auth.example.com/b", false),
            (&remote, &https, "http://127.0.0.1:9/b", false),
            (&remote, &https, "https://localhost/b", false),
            (&remote, &https, "https://[::ffff:127.0.0.1]/b", false),
            (&remote, &https, "https://0.0.0.0/b", false),
            (&remote, &https, "https://[::]/b", false),
            (&local, &https, "http://127.0.0.1:9/b", false),
            (&local, &https, "https://localhost/b", true),
            (&local, &http_local, "/b", true),
            (&local, &http_local, "https://auth.example.com/b", true),
        ];
        for (policy, current, location, allowed) in cases {
            let next = policy.next_hop(current, location);
            assert_eq!(next.is_ok(), allowed, "{current} -> {location}: {next:?}");
        }
    }

    #[test]
    fn url_errors_show_only_scheme_and_host() {
        let remote = REMOTE;
        let errors = [
            UrlPolicy::for_resource("http://user:pw-secret@mcp.example.com/p?key=q-secret")
                .unwrap_err(),
            UrlPolicy::for_resource("https://mcp.example.com:8443/p?key=q-secret")
                .and_then(|_| remote.check("http://mcp.example.com:8443/p?key=q-secret"))
                .unwrap_err(),
            remote.check("::not a url?key=q-secret").unwrap_err(),
            remote
                .next_hop(
                    &Url::parse("https://auth.example.com/").unwrap(),
                    "http://[::1/p?key=q-secret",
                )
                .unwrap_err(),
            OAuthError::unexpected_status(
                StatusCode::NOT_FOUND,
                &Url::parse("https://user:pw-secret@auth.example.com/p?key=q-secret").unwrap(),
            ),
        ];
        for error in errors {
            for text in [error.to_string(), format!("{error:?}")] {
                assert!(!text.contains("secret"), "{text}");
                assert!(!text.contains("/p"), "{text}");
            }
        }
    }
}
