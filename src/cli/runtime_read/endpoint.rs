use super::ReadFailure;
use std::ffi::{OsStr, OsString};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

pub(crate) const TOKEN_ENV: &str = "AOE_DAEMON_TOKEN";
pub(crate) const URL_ENV: &str = "AOE_DAEMON_URL";
pub(crate) const PROFILE_ENV: &str = "AGENT_OF_EMPIRES_PROFILE";

#[derive(Debug, Clone)]
pub struct ReadRequestSource {
    pub explicit_url: Option<String>,
    pub env_url: Option<OsString>,
    pub token: Option<OsString>,
    pub explicit_profile: Option<String>,
    pub env_profile: Option<OsString>,
}

/// What makes an endpoint URL unset: absent, empty, or whitespace only. A
/// shell profile that exports `AOE_DAEMON_URL` empty has expressed no
/// endpoint, and an empty one has always selected the local transport, so the
/// served half may not invent a stricter rule than the local half has. The URL
/// is compared after trimming because a value that is only whitespace is
/// unreadable as a URL either way.
pub(crate) fn url_is_unset(text: &str) -> bool {
    text.trim().is_empty()
}

/// [`url_is_unset`] for a raw environment value. A value that is not UTF-8 is
/// not unset: it is a malformed endpoint, and it fails as one.
pub(crate) fn env_url_is_unset(value: &OsStr) -> bool {
    value.to_str().is_some_and(url_is_unset)
}

impl ReadRequestSource {
    /// Whether the environment names an endpoint. Read through
    /// `env_url_is_unset`, which is crate-private, so a source built by hand
    /// and one read from the process agree on what "unset" means.
    pub fn env_url_is_set(&self) -> bool {
        self.env_url
            .as_deref()
            .is_some_and(|value| !env_url_is_unset(value))
    }
}

pub(crate) fn read_request_source(cli: &super::Cli) -> ReadRequestSource {
    ReadRequestSource {
        explicit_url: cli.daemon_url.clone(),
        env_url: std::env::var_os(URL_ENV).filter(|value| !env_url_is_unset(value)),
        token: std::env::var_os(TOKEN_ENV),
        explicit_profile: cli.profile.clone(),
        // Captured raw on purpose: this is the only record that the user named
        // a profile at all, and `main` derives `profile_explicit`: the flag
        // that decides whether `aoe project add` writes to the profile or the
        // global registry, from the value that ends up in `cli.profile`. An
        // empty variable is "no selection" for a read
        // (`selected_profile_source`), which is not the same statement as "the
        // user asked for no profile in particular" on a write path.
        env_profile: std::env::var_os(PROFILE_ENV),
    }
}

#[derive(Debug)]
pub(crate) enum SelectedEndpoint {
    Local,
    Http {
        /// Boxed: the local branch carries no data, so the enum is as wide as
        /// the request it has to hold or it is wider than every other value
        /// this function returns.
        request: Box<tokio_tungstenite::tungstenite::handshake::client::Request>,
    },
}

pub(crate) fn select_endpoint(source: &ReadRequestSource) -> Result<SelectedEndpoint, ReadFailure> {
    let selected = match (&source.explicit_url, &source.env_url) {
        (Some(_), _) => source.explicit_url.as_deref(),
        (None, Some(value)) => {
            let value = value
                .to_str()
                .ok_or_else(|| ReadFailure::pre("invalid_endpoint"))?;
            if url_is_unset(value) {
                return Ok(SelectedEndpoint::Local);
            }
            Some(value.trim())
        }
        (None, None) => return Ok(SelectedEndpoint::Local),
    };
    let raw = selected.ok_or_else(|| ReadFailure::pre("invalid_endpoint"))?;
    let raw = if source.explicit_url.is_none() {
        raw.split_once('?').map(|(base, _)| base).unwrap_or(raw)
    } else {
        raw
    };
    let (request_url, secure) = parse_endpoint(raw)?;
    let mut request = request_url
        .into_client_request()
        .map_err(|_| ReadFailure::pre("invalid_endpoint"))?;
    let token = source
        .token
        .as_deref()
        .map(|value| {
            value
                .to_str()
                .ok_or_else(|| ReadFailure::pre("invalid_token"))
        })
        .transpose()?
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let sends_credentials = token.is_some()
        || std::env::var("AOE_DAEMON_PASSPHRASE").is_ok_and(|secret| !secret.trim().is_empty());
    if !secure
        && !crate::daemon::is_loopback_host(request.uri().host().unwrap_or(""))
        && sends_credentials
    {
        return Err(ReadFailure::pre("invalid_endpoint"));
    }
    if let Some(token) = token {
        let value = valid_token_bytes(OsStr::new(token))
            .ok_or_else(|| ReadFailure::pre("invalid_token"))?;
        let value = std::str::from_utf8(value).expect("validated ASCII");
        request.headers_mut().insert(
            "Authorization",
            format!("Bearer {value}")
                .parse()
                .map_err(|_| ReadFailure::pre("invalid_token"))?,
        );
    }
    debug_assert_eq!(secure, request.uri().scheme_str() == Some("wss"));
    Ok(SelectedEndpoint::Http {
        request: Box::new(request),
    })
}

/// The HTTP base of a selected read request, for REST calls to the same Daemon.
pub(super) fn http_base(uri: &tokio_tungstenite::tungstenite::http::Uri) -> Option<String> {
    let scheme = if uri.scheme_str() == Some("wss") {
        "https"
    } else {
        "http"
    };
    let path = uri.path().strip_suffix("/api/runtime/read/ws")?;
    Some(format!("{scheme}://{}{path}", uri.authority()?))
}

/// Where a passphrase login for this read goes, which also keys its cached session.
/// A loopback read logs in at the address it connected to, never a second lookup.
pub(super) fn login_base(
    uri: &tokio_tungstenite::tungstenite::http::Uri,
    peer: std::net::SocketAddr,
) -> Option<String> {
    // Another name keeps its `Host`, even when it resolves to loopback.
    let loopback = uri.host().is_some_and(crate::daemon::is_loopback_host);
    if uri.scheme_str() == Some("wss") || !loopback {
        return http_base(uri);
    }
    let path = uri.path().strip_suffix("/api/runtime/read/ws")?;
    Some(format!("http://{peer}{path}"))
}

pub(super) fn bearer(
    request: &tokio_tungstenite::tungstenite::handshake::client::Request,
) -> Option<String> {
    let value = request.headers().get("Authorization")?.to_str().ok()?;
    value.strip_prefix("Bearer ").map(str::to_string)
}

/// An explicit flag wins even when empty. Empty inputs select the default; whitespace remains a name.
pub(crate) fn selected_profile_source(source: &ReadRequestSource) -> ProfileSource<'_> {
    if let Some(value) = source.explicit_profile.as_deref() {
        return if value.is_empty() {
            ProfileSource::Default
        } else {
            ProfileSource::Explicit(value)
        };
    }
    if let Some(value) = source.env_profile.as_deref() {
        return if value.is_empty() {
            ProfileSource::Default
        } else {
            ProfileSource::Environment(value)
        };
    }
    ProfileSource::Default
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum ProfileSource<'a> {
    Explicit(&'a str),
    Environment(&'a OsStr),
    Default,
}

fn valid_token_bytes(token: &OsStr) -> Option<&[u8]> {
    let bytes = token.as_encoded_bytes();

    (!bytes.is_empty()
        && bytes.len() <= 4096
        && bytes
            .iter()
            .all(|b| (0x21..=0x7e).contains(b) && *b != b'"' && *b != b'\\'))
    .then_some(bytes)
}

fn parse_endpoint(raw: &str) -> Result<(String, bool), ReadFailure> {
    let invalid = || ReadFailure::pre("invalid_endpoint");
    if raw.is_empty()
        || raw.bytes().any(|byte| byte <= 0x20 || byte == 0x7f)
        || raw.chars().any(char::is_control)
    {
        return Err(invalid());
    }

    let (rest, secure) = if raw
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
    {
        (&raw[7..], false)
    } else if raw
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
    {
        (&raw[8..], true)
    } else {
        return Err(invalid());
    };

    let (authority, raw_path) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, "/"),
    };
    if authority.is_empty() || authority.contains('@') {
        return Err(invalid());
    }
    let (host, port): (&str, Option<u16>) = split_authority(authority).ok_or_else(invalid)?;
    if !valid_host(host) {
        return Err(invalid());
    }

    let path = validate_path(raw_path).ok_or_else(invalid)?;
    let ws_scheme = if secure { "wss" } else { "ws" };
    let explicit_port = port.map(|value| format!(":{value}")).unwrap_or_default();
    Ok((
        format!("{ws_scheme}://{host}{explicit_port}{path}/api/runtime/read/ws"),
        secure,
    ))
}

/// The address inside an authority's brackets. A URI authority must keep
/// them and `http` hands them back that way, so a rule that parses the
/// address strips them first. A host that is not bracketed comes back as it
/// stands.
pub(super) fn unbracketed(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|inner| inner.strip_suffix(']'))
        .unwrap_or(host)
}

fn split_authority(authority: &str) -> Option<(&str, Option<u16>)> {
    if let Some(end) = authority.strip_prefix('[') {
        let close = end.find(']')?;
        let host = &authority[..close + 2];
        let tail = &authority[close + 2..];
        if tail.is_empty() {
            return Some((host, None));
        }
        let port = tail.strip_prefix(':')?;
        return Some((host, Some(parse_port(port)?)));
    }
    match authority.rsplit_once(':') {
        Some((host, port)) => Some((host, Some(parse_port(port)?))),
        None => Some((authority, None)),
    }
}

fn parse_port(raw: &str) -> Option<u16> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse().ok()
}

fn valid_host(host: &str) -> bool {
    if host.starts_with('[') {
        return unbracketed(host).parse::<std::net::Ipv6Addr>().is_ok();
    }
    if host.is_empty() || host.len() > 253 || host.starts_with('.') || host.ends_with('.') {
        return false;
    }
    if host.parse::<std::net::Ipv4Addr>().is_ok() {
        return true;
    }
    host.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    })
}

fn validate_path(path: &str) -> Option<String> {
    if !path.starts_with('/')
        || path.contains('\\')
        || path.contains('?')
        || path.contains('#')
        || path.chars().any(char::is_control)
    {
        return None;
    }
    let bytes = path.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len()
                || !bytes[i + 1].is_ascii_hexdigit()
                || !bytes[i + 2].is_ascii_hexdigit()
            {
                return None;
            }
            let pair = &path[i + 1..i + 3];
            if pair.eq_ignore_ascii_case("2f")
                || pair.eq_ignore_ascii_case("5c")
                || pair.eq_ignore_ascii_case("2e")
            {
                return None;
            }
            let decoded = u8::from_str_radix(pair, 16).ok()?;
            if decoded <= 0x20 || decoded == 0x7f {
                return None;
            }
            i += 3;
        } else {
            i += 1;
        }
    }

    let without_final = path.strip_suffix('/').unwrap_or(path);
    if without_final.is_empty() {
        return Some(String::new());
    }
    let segments: Vec<&str> = without_final[1..].split('/').collect();
    if segments
        .iter()
        .any(|segment| segment.is_empty() || *segment == "." || *segment == "..")
    {
        return None;
    }
    Some(without_final.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[serial_test::serial]
    fn environment_urls_strip_queries_but_never_send_credentials_over_lan_http() {
        use std::ffi::OsString;
        let cases = [
            (
                "http://192.168.1.50:8080",
                None,
                "",
                false,
                Some("ws://192.168.1.50:8080/api/runtime/read/ws"),
                None,
            ),
            (
                "http://192.168.1.50:8080",
                Some("secret"),
                "",
                false,
                None,
                None,
            ),
            (
                "http://192.168.1.50:8080",
                None,
                "phrase",
                false,
                None,
                None,
            ),
            (
                "https://example.test/base/?token=query-secret",
                Some("env-secret"),
                "",
                false,
                Some("wss://example.test/base/api/runtime/read/ws"),
                Some("Bearer env-secret"),
            ),
            (
                "http://localhost:8080/?token=query-secret",
                None,
                "",
                false,
                Some("ws://localhost:8080/api/runtime/read/ws"),
                None,
            ),
            (
                "http://localhost:8080/?token=query-secret",
                None,
                "",
                true,
                None,
                None,
            ),
            (
                "http://192.168.1.50:8080",
                Some(" \t "),
                "",
                false,
                Some("ws://192.168.1.50:8080/api/runtime/read/ws"),
                None,
            ),
            (
                "https://example.test",
                Some(" \t secret \t "),
                "",
                false,
                Some("wss://example.test/api/runtime/read/ws"),
                Some("Bearer secret"),
            ),
            (
                "http://api_service:8080",
                None,
                "",
                false,
                Some("ws://api_service:8080/api/runtime/read/ws"),
                None,
            ),
            (
                "https://example.test",
                Some("bad token"),
                "",
                false,
                None,
                None,
            ),
        ];
        for (url, token, phrase, explicit, expected, expected_header) in cases {
            let _env =
                crate::session::test_support::EnvGuard::set(&[("AOE_DAEMON_PASSPHRASE", phrase)]);
            let source = ReadRequestSource {
                explicit_url: explicit.then(|| url.into()),
                env_url: (!explicit).then(|| OsString::from(url)),
                token: token.map(OsString::from),
                explicit_profile: None,
                env_profile: None,
            };
            let result = select_endpoint(&source);
            if let Some(expected) = expected {
                let SelectedEndpoint::Http { request } = result.unwrap() else {
                    panic!("HTTP selection required")
                };
                assert_eq!(request.uri().to_string(), expected);
                assert_eq!(
                    request
                        .headers()
                        .get("Authorization")
                        .map(|value| value.to_str().unwrap()),
                    expected_header
                );
                assert!(!request.uri().to_string().contains("query-secret"));
            } else {
                assert!(
                    result.is_err(),
                    "credentials must not leave over plaintext LAN HTTP or query auth"
                );
            }
        }
    }

    #[test]
    fn explicit_endpoint_and_profile_beat_environment() {
        let source = ReadRequestSource {
            explicit_url: Some("http://127.0.0.1:9000".into()),
            env_url: Some(OsString::from("https://example.test")),
            token: Some(OsString::from("token")),
            explicit_profile: Some("explicit".into()),
            env_profile: Some(OsString::from("environment")),
        };
        assert!(matches!(
            select_endpoint(&source).unwrap(),
            SelectedEndpoint::Http { .. }
        ));
        assert!(matches!(
            selected_profile_source(&source),
            ProfileSource::Explicit("explicit")
        ));
    }
}
