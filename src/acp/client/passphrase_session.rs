//! Cookie-based fallback auth for `--auth=passphrase` daemons.
//!
//! `HttpClient` sends `Authorization: Bearer <token>` when a token resolves.
//! A passphrase daemon never mints one, so when only a passphrase resolves
//! (`discovery::resolved_passphrase`), the client performs the same
//! `POST /api/login` handshake the web UI does (see `server::login`) and
//! sends the resulting `aoe_session` cookie instead. The device-binding
//! secret and the session cookie are cached under an owner-only directory
//! (see `discovery::session_cache_dir`) so a repeated CLI invocation
//! reuses one long-lived login rather than minting a fresh device session
//! every process.

use std::io::Write;
use std::path::Path;
use std::sync::{Arc, RwLock};

use reqwest::header::{self, HeaderMap};
use reqwest::StatusCode;

use super::discovery::{resolved_passphrase, session_cache_dir};
use super::http::HttpError;
use crate::daemon::DaemonEndpoint;

const DEVICE_BINDING_FILENAME: &str = "cli_device_binding";
const SESSION_COOKIE_FILENAME: &str = "cli_login_session";

#[derive(Debug, Clone)]
pub(crate) struct PassphraseSession {
    /// Full `aoe_session=<id>` pair, ready to send as the `Cookie` header.
    pub(crate) cookie: String,
    /// Base64url (no padding) encoded 32-byte secret, sent as
    /// `X-Aoe-Device-Binding` on every request that uses `cookie`.
    pub(crate) binding_secret: String,
}

/// In-memory cache for one `HttpClient`, backed by an on-disk cache (see
/// `discovery::session_cache_dir`).
#[derive(Debug, Clone, Default)]
pub(crate) struct PassphraseSessionCache(Arc<RwLock<Option<PassphraseSession>>>);

impl PassphraseSessionCache {
    /// Cached session, loading it from disk on first use this process.
    pub(crate) fn get(&self, endpoint: &DaemonEndpoint) -> Option<PassphraseSession> {
        if let Some(session) = self.0.read().unwrap_or_else(|e| e.into_inner()).clone() {
            return Some(session);
        }
        let loaded = load_persisted(endpoint)?;
        *self.0.write().unwrap_or_else(|e| e.into_inner()) = Some(loaded.clone());
        Some(loaded)
    }

    /// Invalidate a rejected session so the next [`login`] call performs a
    /// fresh handshake instead of reusing it: drops the in-memory copy *and*
    /// deletes the persisted cookie file, so a subsequent [`get`](Self::get)
    /// can't reload the same rejected cookie straight back off disk. The
    /// device-binding secret is left in place; the new login reuses it.
    pub(crate) fn invalidate(&self, endpoint: &DaemonEndpoint) {
        *self.0.write().unwrap_or_else(|e| e.into_inner()) = None;
        if let Some(dir) = session_cache_dir(endpoint) {
            let _ = std::fs::remove_file(dir.join(SESSION_COOKIE_FILENAME));
        }
    }

    fn set(&self, session: PassphraseSession) {
        *self.0.write().unwrap_or_else(|e| e.into_inner()) = Some(session);
    }

    #[cfg(test)]
    pub(super) fn set_for_test(&self, session: PassphraseSession) {
        self.set(session);
    }
}

/// What a request to `endpoint` should carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Credential {
    /// The endpoint's bearer token.
    Bearer,
    /// The cached passphrase session, or a fresh login when none is cached.
    Session,
    None,
}

/// A passphrase can be used: never over a Unix socket, whose peer owner already
/// authorizes the request, and never without one resolving (`--auth=none`).
/// `resolved_passphrase` also refuses a plaintext `http://` non-loopback URL.
pub(crate) fn can_login(endpoint: &DaemonEndpoint) -> bool {
    endpoint.unix_path().is_none() && resolved_passphrase(endpoint).is_some()
}

/// A cached session wins, then a bearer token (`--auth=token`), then a fresh
/// login (`--auth=passphrase`). `force_session` skips the bearer.
pub(crate) fn select_credential(
    endpoint: &DaemonEndpoint,
    cache: &PassphraseSessionCache,
    force_session: bool,
) -> Credential {
    let can_login = can_login(endpoint);
    if force_session && can_login || can_login && cache.get(endpoint).is_some() {
        Credential::Session
    } else if endpoint.bearer_token().is_some() {
        Credential::Bearer
    } else if can_login {
        Credential::Session
    } else {
        Credential::None
    }
}

/// Whether a 401 deserves one retry on a fresh login: a *cached* session was
/// rejected (rotated passphrase, expired or evicted), or a bearer alone was
/// refused by a daemon that also requires the second factor. A first-ever login
/// failure is not retried: the credential itself is wrong, not merely stale.
/// Call before the first send; a login in between changes the cache.
pub(crate) fn may_retry_with_login(
    endpoint: &DaemonEndpoint,
    cache: &PassphraseSessionCache,
) -> bool {
    can_login(endpoint) && (cache.get(endpoint).is_some() || endpoint.bearer_token().is_some())
}

/// Perform the passphrase login handshake and cache the resulting session.
pub(crate) async fn login(
    endpoint: &DaemonEndpoint,
    cache: &PassphraseSessionCache,
) -> Result<PassphraseSession, HttpError> {
    let passphrase = resolved_passphrase(endpoint).ok_or(HttpError::Unauthorized)?;
    let binding_secret = device_binding_secret(endpoint);
    let (client, url) = login_client(format!("{}/api/login", endpoint.base_url))?;
    let body = serde_json::json!({
        "passphrase": passphrase,
        "device_binding_secret": binding_secret,
    });
    // A token-plus-passphrase daemon gates the login route on the bearer too.
    let mut request = client.post(url).json(&body);
    if let Some(token) = endpoint.bearer_token() {
        request = request.bearer_auth(token);
    }
    let res = request.send().await?;
    let status = res.status();
    if !status.is_success() {
        return Err(map_auth_error(status, res.headers()));
    }
    let cookie = extract_session_cookie(res.headers()).ok_or(HttpError::Unauthorized)?;
    let session = PassphraseSession {
        cookie,
        binding_secret,
    };
    persist_session(endpoint, &session);
    cache.set(session.clone());
    Ok(session)
}

/// Authentication response bodies can reflect credentials, so only the status and the
/// validated error-code header are read.
fn map_auth_error(status: StatusCode, headers: &HeaderMap) -> HttpError {
    super::http::classify_status(status, headers, None, false)
}

/// Confirm the passphrase again against `POST /api/login/elevate`, extending
/// the *existing* cached session's server-side elevation window. Unlike
/// `login`, this never mints a new session or cookie and takes no action on
/// success beyond the daemon's own state change: the next request replays the
/// same cached cookie, which the daemon now treats as elevated.
pub(super) async fn elevate(
    endpoint: &DaemonEndpoint,
    cache: &PassphraseSessionCache,
) -> Result<(), HttpError> {
    let session = cache.get(endpoint).ok_or(HttpError::Unauthorized)?;
    let passphrase = resolved_passphrase(endpoint).ok_or(HttpError::Unauthorized)?;
    let (client, url) = login_client(format!("{}/api/login/elevate", endpoint.base_url))?;
    let body = serde_json::json!({ "passphrase": passphrase });
    let res = client
        .post(url)
        .header(header::COOKIE, &session.cookie)
        .header("X-Aoe-Device-Binding", &session.binding_secret)
        .json(&body)
        .send()
        .await?;
    let status = res.status();
    if status.is_success() {
        return Ok(());
    }
    Err(map_auth_error(status, res.headers()))
}

fn login_client(url: impl reqwest::IntoUrl) -> Result<(reqwest::Client, reqwest::Url), HttpError> {
    let url = url.into_url()?;
    let client = crate::daemon::native_http_client(&url, true).map_err(|_| HttpError::Transport)?;
    Ok((client, url))
}

fn extract_session_cookie(headers: &HeaderMap) -> Option<String> {
    headers
        .get_all(header::SET_COOKIE)
        .iter()
        .find_map(|value| value.to_str().ok())
        .and_then(|raw| raw.split(';').next())
        .map(str::trim)
        .filter(|segment| {
            segment.len() > "aoe_session=".len() && segment.starts_with("aoe_session=")
        })
        .map(str::to_string)
}

fn device_binding_secret(endpoint: &DaemonEndpoint) -> String {
    let Some(dir) = session_cache_dir(endpoint) else {
        return generate_binding_secret();
    };
    let path = dir.join(DEVICE_BINDING_FILENAME);
    if let Ok(raw) = std::fs::read_to_string(&path) {
        let trimmed = raw.trim();
        if crate::server::login::decode_binding_secret(trimmed).is_some() {
            return trimmed.to_string();
        }
    }
    let secret = generate_binding_secret();
    write_owner_only(&path, &secret);
    secret
}

fn generate_binding_secret() -> String {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;
    use rand::RngExt;
    let mut bytes = [0u8; 32];
    rand::rng().fill(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

fn persist_session(endpoint: &DaemonEndpoint, session: &PassphraseSession) {
    let Some(dir) = session_cache_dir(endpoint) else {
        return;
    };
    write_owner_only(&dir.join(SESSION_COOKIE_FILENAME), &session.cookie);
}

fn load_persisted(endpoint: &DaemonEndpoint) -> Option<PassphraseSession> {
    let dir = session_cache_dir(endpoint)?;
    let binding_secret = std::fs::read_to_string(dir.join(DEVICE_BINDING_FILENAME)).ok()?;
    let binding_secret = binding_secret.trim().to_string();
    crate::server::login::decode_binding_secret(&binding_secret)?;
    let cookie = std::fs::read_to_string(dir.join(SESSION_COOKIE_FILENAME)).ok()?;
    let cookie = cookie.trim().to_string();
    if cookie.len() <= "aoe_session=".len() || !cookie.starts_with("aoe_session=") {
        return None;
    }
    Some(PassphraseSession {
        cookie,
        binding_secret,
    })
}

/// Best-effort owner-only write: this is a cache, not a correctness
/// requirement, so a failure here just means the next call re-logs in.
fn write_owner_only(path: &Path, contents: &str) {
    let Some(parent) = path.parent() else {
        return;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let tmp = path.with_extension("tmp");
    // Owner-only permissions apply at creation, not after the fact: a
    // separate chmod would leave the secret briefly world-readable under
    // the process umask between the write and the permission change.
    let file = open_owner_only(&tmp);
    if file
        .and_then(|mut f| f.write_all(contents.as_bytes()))
        .is_err()
    {
        return;
    }
    let _ = std::fs::rename(&tmp, path);
}

#[cfg(unix)]
fn open_owner_only(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
}

#[cfg(not(unix))]
fn open_owner_only(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::Source;

    fn cached_endpoint() -> (
        crate::session::test_support::AppDirGuard,
        crate::session::test_support::EnvGuard,
        DaemonEndpoint,
        std::path::PathBuf,
    ) {
        let app = crate::session::test_support::isolate_app_dir();
        let env = crate::session::test_support::EnvGuard::set(&[(
            "AOE_DAEMON_PASSPHRASE",
            "cache-fixture",
        )]);
        let endpoint = DaemonEndpoint::new("http://127.0.0.1:8080".into(), None, Source::Env);
        let cache_dir = session_cache_dir(&endpoint).unwrap();
        std::fs::create_dir_all(&cache_dir).unwrap();
        (app, env, endpoint, cache_dir)
    }

    #[test]
    #[serial_test::serial]
    fn credential_selection_and_login_retry_rules() {
        let _app = crate::session::test_support::isolate_app_dir();
        let _env = crate::session::test_support::EnvGuard::set(&[(
            "AOE_DAEMON_PASSPHRASE",
            "cache-fixture",
        )]);
        let session = PassphraseSession {
            cookie: "aoe_session=abc".into(),
            binding_secret: "secret".into(),
        };
        let at = |url: &str, token: Option<&str>| {
            DaemonEndpoint::new(url.into(), token.map(str::to_string), Source::Env)
        };
        let loopback = "http://127.0.0.1:8080";
        // A plaintext non-loopback URL refuses the passphrase, so no login is possible.
        let no_login = "http://example.com:8080";

        // (url, token, cached, force_session, credential, may_retry_with_login)
        let cases = [
            (loopback, None, false, false, Credential::Session, false),
            (loopback, None, true, false, Credential::Session, true),
            (loopback, Some("t"), false, false, Credential::Bearer, true),
            (loopback, Some("t"), false, true, Credential::Session, true),
            (loopback, Some("t"), true, false, Credential::Session, true),
            (no_login, Some("t"), false, true, Credential::Bearer, false),
            (no_login, None, false, false, Credential::None, false),
        ];
        for (url, token, cached, force, credential, retry) in cases {
            let endpoint = at(url, token);
            let cache = PassphraseSessionCache::default();
            if cached {
                cache.set_for_test(session.clone());
            }
            let label = format!("{url} token={token:?} cached={cached} force={force}");
            assert_eq!(
                select_credential(&endpoint, &cache, force),
                credential,
                "{label}"
            );
            assert_eq!(may_retry_with_login(&endpoint, &cache), retry, "{label}");
        }
    }

    /// Binds `address`, then holds the same port bound but not listening on the
    /// other loopback family. The client's connect there is refused and falls
    /// through to the listener, and no other process can answer on that port.
    async fn bind_holding_sibling_port(
        address: &str,
    ) -> (tokio::net::TcpListener, tokio::net::TcpSocket) {
        for _ in 0..32 {
            let listener = tokio::net::TcpListener::bind(address).await.unwrap();
            let local = listener.local_addr().unwrap();
            let (sibling_ip, sibling) = if local.is_ipv6() {
                (
                    std::net::IpAddr::from(std::net::Ipv4Addr::LOCALHOST),
                    tokio::net::TcpSocket::new_v4().unwrap(),
                )
            } else {
                (
                    std::net::IpAddr::from(std::net::Ipv6Addr::LOCALHOST),
                    tokio::net::TcpSocket::new_v6().unwrap(),
                )
            };
            if sibling
                .bind(std::net::SocketAddr::new(sibling_ip, local.port()))
                .is_ok()
            {
                return (listener, sibling);
            }
        }
        panic!("no port free on both loopback families for {address}");
    }

    #[tokio::test]
    async fn localhost_login_ignores_hostile_dns_for_both_address_families() {
        struct HostileDns;
        impl reqwest::dns::Resolve for HostileDns {
            fn resolve(&self, _name: reqwest::dns::Name) -> reqwest::dns::Resolving {
                Box::pin(async {
                    Err(std::io::Error::other("hostile DNS must not handle localhost").into())
                })
            }
        }
        for address in ["127.0.0.1:0", "[::1]:0"] {
            // The named binding keeps the sibling socket open to the end of the iteration; `_` would drop it.
            let (listener, _sibling_port_guard) = bind_holding_sibling_port(address).await;
            let port = listener.local_addr().unwrap().port();
            let router = axum::Router::new().route(
                "/api/login",
                axum::routing::post(
                    |axum::Json(body): axum::Json<serde_json::Value>| async move {
                        assert_eq!(body["passphrase"], "owned secret");
                        axum::http::StatusCode::NO_CONTENT
                    },
                ),
            );
            let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            let url: reqwest::Url = format!("http://localhost:{port}/api/login")
                .parse()
                .unwrap();
            let client = crate::daemon::native_http_client_builder(&url, true)
                .unwrap()
                .dns_resolver(Arc::new(HostileDns))
                .build()
                .unwrap();
            let response = client
                .post(url)
                .json(&serde_json::json!({"passphrase":"owned secret"}))
                .send()
                .await;
            server.abort();
            let _ = server.await;
            let response = response.unwrap();
            let (status, peer, headers) = (
                response.status(),
                response.remote_addr(),
                response.headers().clone(),
            );
            let body = response.text().await.unwrap_or_default();
            assert_eq!(
                status,
                StatusCode::NO_CONTENT,
                "{address} on port {port}: answered by {peer:?} with {headers:?} {body:?}"
            );
        }
    }
    #[test]
    fn extract_session_cookie_parses_first_attribute_only() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::SET_COOKIE,
            "aoe_session=abc123; HttpOnly; SameSite=Strict; Path=/; Max-Age=2592000"
                .parse()
                .unwrap(),
        );
        assert_eq!(
            extract_session_cookie(&headers).as_deref(),
            Some("aoe_session=abc123")
        );
    }

    #[test]
    fn extract_session_cookie_none_when_missing_or_empty() {
        assert_eq!(extract_session_cookie(&HeaderMap::new()), None);

        let mut headers = HeaderMap::new();
        headers.insert(header::SET_COOKIE, "aoe_session=; Path=/".parse().unwrap());
        assert_eq!(extract_session_cookie(&headers), None);

        let mut headers = HeaderMap::new();
        headers.insert(header::SET_COOKIE, "other=value; Path=/".parse().unwrap());
        assert_eq!(extract_session_cookie(&headers), None);
    }

    #[test]
    fn generated_binding_secret_round_trips_through_server_decoder() {
        let secret = generate_binding_secret();
        assert!(crate::server::login::decode_binding_secret(&secret).is_some());
    }

    #[test]
    #[serial_test::serial]
    fn device_binding_secret_persists_and_reuses_across_calls() {
        let (_app, _env, endpoint, _cache_dir) = cached_endpoint();

        let first = device_binding_secret(&endpoint);
        let second = device_binding_secret(&endpoint);
        assert_eq!(first, second);
        assert!(crate::server::login::decode_binding_secret(&first).is_some());
    }

    #[test]
    #[serial_test::serial]
    fn device_binding_secret_regenerates_when_file_is_invalid() {
        let (_app, _env, endpoint, cache_dir) = cached_endpoint();
        std::fs::write(
            cache_dir.join(DEVICE_BINDING_FILENAME),
            "not-valid-base64!!",
        )
        .unwrap();

        let secret = device_binding_secret(&endpoint);
        assert!(crate::server::login::decode_binding_secret(&secret).is_some());
    }

    #[test]
    #[serial_test::serial]
    fn device_binding_secret_ephemeral_without_a_session_cache_dir() {
        let _env = crate::session::test_support::EnvGuard::unset(&["AOE_DAEMON_PASSPHRASE"]);
        let endpoint = DaemonEndpoint::new("https://remote.example.com".into(), None, Source::Env);
        let first = device_binding_secret(&endpoint);
        let second = device_binding_secret(&endpoint);
        assert_ne!(first, second, "no session dir means nothing to persist");
    }

    #[test]
    #[serial_test::serial]
    fn persist_and_load_round_trip() {
        let (_app, _env, endpoint, cache_dir) = cached_endpoint();
        let session = PassphraseSession {
            cookie: "aoe_session=xyz".to_string(),
            binding_secret: generate_binding_secret(),
        };

        assert!(load_persisted(&endpoint).is_none());
        // device_binding_secret must be persisted too, or the loaded cookie
        // is orphaned without its matching secret.
        write_owner_only(
            &cache_dir.join(DEVICE_BINDING_FILENAME),
            &session.binding_secret,
        );
        persist_session(&endpoint, &session);

        let loaded = load_persisted(&endpoint).expect("session should round-trip");
        assert_eq!(loaded.cookie, session.cookie);
        assert_eq!(loaded.binding_secret, session.binding_secret);
    }

    #[test]
    #[serial_test::serial]
    fn load_persisted_rejects_malformed_cookie_file() {
        let (_app, _env, endpoint, cache_dir) = cached_endpoint();
        write_owner_only(
            &cache_dir.join(DEVICE_BINDING_FILENAME),
            &generate_binding_secret(),
        );
        write_owner_only(&cache_dir.join(SESSION_COOKIE_FILENAME), "garbage");

        assert!(load_persisted(&endpoint).is_none());
    }

    #[test]
    #[serial_test::serial]
    fn cache_loads_persisted_session_once_and_reuses_in_memory() {
        let (_app, _env, endpoint, cache_dir) = cached_endpoint();
        let secret = generate_binding_secret();
        write_owner_only(&cache_dir.join(DEVICE_BINDING_FILENAME), &secret);
        write_owner_only(
            &cache_dir.join(SESSION_COOKIE_FILENAME),
            "aoe_session=cached",
        );

        let cache = PassphraseSessionCache::default();
        let session = cache.get(&endpoint).expect("should load from disk");
        assert_eq!(session.cookie, "aoe_session=cached");

        // Deleting the on-disk file must not affect the in-memory cache.
        std::fs::remove_file(cache_dir.join(SESSION_COOKIE_FILENAME)).unwrap();
        assert!(cache.get(&endpoint).is_some());
    }

    #[test]
    #[serial_test::serial]
    fn invalidate_clears_memory_and_deletes_persisted_cookie() {
        // A persisted cookie that survives invalidation would let the very
        // next `get` reload the same rejected session straight off disk,
        // so the retry-after-401 flow would resend it unchanged.
        let (_app, _env, endpoint, cache_dir) = cached_endpoint();
        let secret = generate_binding_secret();
        write_owner_only(&cache_dir.join(DEVICE_BINDING_FILENAME), &secret);
        write_owner_only(
            &cache_dir.join(SESSION_COOKIE_FILENAME),
            "aoe_session=cached",
        );

        let cache = PassphraseSessionCache::default();
        cache.get(&endpoint).expect("should load from disk");

        cache.invalidate(&endpoint);

        assert!(
            !cache_dir.join(SESSION_COOKIE_FILENAME).exists(),
            "invalidate must delete the persisted cookie file"
        );
        assert!(cache.get(&endpoint).is_none());

        // The device-binding secret survives: a fresh login reuses it
        // rather than binding a new "device" every time a session expires.
        assert!(cache_dir.join(DEVICE_BINDING_FILENAME).exists());
    }

    /// 401 maps from the status alone; a coded 403 keeps its code only when exactly one
    /// known value agrees with the status. The body is never an input.
    #[test]
    fn map_auth_error_classifies_from_the_status_and_one_valid_code() {
        let headers = |values: &[&str]| {
            let mut map = HeaderMap::new();
            for value in values {
                map.append("aoe-error-code", value.parse().unwrap());
            }
            map
        };
        let forbidden = StatusCode::FORBIDDEN;
        for (status, values, want) in [
            (StatusCode::UNAUTHORIZED, &["read_only"][..], "unauthorized"),
            (forbidden, &["read_only"], "read_only"),
            (
                forbidden,
                &["access_policy_denied"],
                "code:access_policy_denied",
            ),
            (forbidden, &[], "status"),
            (forbidden, &["not_a_code"], "status"),
            (forbidden, &["access_policy_denied", "read_only"], "status"),
            (StatusCode::CONFLICT, &["access_policy_denied"], "status"),
            (StatusCode::TOO_MANY_REQUESTS, &[], "status"),
        ] {
            let got = match map_auth_error(status, &headers(values)) {
                HttpError::Unauthorized => "unauthorized".to_string(),
                HttpError::ReadOnly => "read_only".to_string(),
                HttpError::Server { body, .. } if !body.is_empty() => format!("code:{body}"),
                HttpError::Server { .. } => "status".to_string(),
                other => panic!("{status} {values:?}: {other:?}"),
            };
            assert_eq!(got, want, "{status} {values:?}");
        }
    }

    #[tokio::test]
    async fn authentication_failures_do_not_reflect_credentials() {
        let (_app, _env, mut endpoint, _cache_dir) = cached_endpoint();
        for status in [
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::SERVICE_UNAVAILABLE,
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            endpoint.base_url = format!("http://{}", listener.local_addr().unwrap());
            let handler =
                move |headers: axum::http::HeaderMap,
                      axum::Json(body): axum::Json<serde_json::Value>| async move {
                    assert_eq!(body["passphrase"], "cache-fixture");
                    (status, format!("rejected body={body}, headers={headers:?}"))
                };
            let app = axum::Router::new()
                .route("/api/login", axum::routing::post(handler))
                .route("/api/login/elevate", axum::routing::post(handler));
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let cache = PassphraseSessionCache::default();
            let login_error = login(&endpoint, &cache).await.unwrap_err();
            cache.set(PassphraseSession {
                cookie: "aoe_session=fixture-cookie".into(),
                binding_secret: "fixture-binding".into(),
            });
            let elevation_error = elevate(&endpoint, &cache).await.unwrap_err();
            server.abort();
            for error in [login_error, elevation_error] {
                assert!(
                    matches!(&error, HttpError::Server { status: received, body } if *received == status && body.is_empty()),
                    "credential-bearing authentication response reached diagnostics: {error:?}"
                );
            }
        }
    }
}

/// Loopback daemon requiring a passphrase session on `GET /api/sessions`:
/// the cookie of the latest login plus the device binding it registered.
#[cfg(test)]
pub(crate) mod test_daemon {
    use std::sync::{Arc, Mutex};

    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::{get, post};
    use axum::{Json, Router};

    use crate::daemon::{DaemonEndpoint, Source};

    pub(crate) const PASSPHRASE: &str = "hunter2";

    #[derive(Default)]
    struct Inner {
        logins: usize,
        valid: Option<(String, String)>,
        lists: Vec<(Option<String>, Option<String>)>,
        config_options: Vec<ConfigOptionRequest>,
    }

    /// One `POST /api/sessions/{id}/acp/config-option`: session id, cookie,
    /// binding header and JSON body.
    pub(crate) type ConfigOptionRequest =
        (String, Option<String>, Option<String>, serde_json::Value);

    pub(crate) struct TestDaemon {
        inner: Arc<Mutex<Inner>>,
        pub(crate) endpoint: DaemonEndpoint,
        _env: crate::session::test_support::EnvGuard,
        _app: crate::session::test_support::AppDirGuard,
        server: tokio::task::JoinHandle<()>,
    }

    impl TestDaemon {
        pub(crate) async fn start(passphrase: &str) -> Self {
            let inner = Arc::new(Mutex::new(Inner::default()));
            let router = Router::new()
                .route("/api/login", post(login))
                .route("/api/sessions", get(list))
                .route("/api/runtime", get(profile_metadata))
                .route("/api/profiles", get(profile_metadata))
                .route("/api/sessions/{id}/acp/config-option", post(config_option))
                .with_state(inner.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            let app = crate::session::test_support::isolate_app_dir();
            let env = crate::session::test_support::EnvGuard::set(&[(
                "AOE_DAEMON_PASSPHRASE",
                passphrase,
            )]);
            let endpoint =
                DaemonEndpoint::new(format!("http://127.0.0.1:{port}"), None, Source::Env);
            Self {
                inner,
                endpoint,
                _env: env,
                _app: app,
                server,
            }
        }

        pub(crate) fn logins(&self) -> usize {
            self.inner.lock().unwrap().logins
        }

        /// Cookie and binding headers of every `/api/sessions` request.
        pub(crate) fn list_requests(&self) -> Vec<(Option<String>, Option<String>)> {
            self.inner.lock().unwrap().lists.clone()
        }

        pub(crate) fn config_option_requests(&self) -> Vec<ConfigOptionRequest> {
            self.inner.lock().unwrap().config_options.clone()
        }

        pub(crate) fn expire_session(&self) {
            self.inner.lock().unwrap().valid = None;
        }
    }

    impl Drop for TestDaemon {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    async fn login(
        State(inner): State<Arc<Mutex<Inner>>>,
        Json(body): Json<serde_json::Value>,
    ) -> impl IntoResponse {
        let mut inner = inner.lock().unwrap();
        inner.logins += 1;
        if body["passphrase"] != PASSPHRASE {
            return (StatusCode::UNAUTHORIZED, HeaderMap::new());
        }
        let cookie = format!("aoe_session=s{}", inner.logins);
        let binding = body["device_binding_secret"].as_str().unwrap().to_string();
        inner.valid = Some((cookie.clone(), binding));
        let mut headers = HeaderMap::new();
        headers.insert("set-cookie", format!("{cookie}; Path=/").parse().unwrap());
        (StatusCode::NO_CONTENT, headers)
    }

    async fn config_option(
        State(inner): State<Arc<Mutex<Inner>>>,
        axum::extract::Path(id): axum::extract::Path<String>,
        headers: HeaderMap,
        Json(body): Json<serde_json::Value>,
    ) -> StatusCode {
        let header = |name: &str| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };
        let (cookie, binding) = (header("cookie"), header("x-aoe-device-binding"));
        let mut inner = inner.lock().unwrap();
        let authorized = match (&inner.valid, &cookie, &binding) {
            (Some((c, b)), Some(cookie), Some(binding)) => c == cookie && b == binding,
            _ => false,
        };
        if !authorized {
            return StatusCode::UNAUTHORIZED;
        }
        inner.config_options.push((id, cookie, binding, body));
        StatusCode::ACCEPTED
    }

    async fn profile_metadata(
        State(inner): State<Arc<Mutex<Inner>>>,
        uri: axum::http::Uri,
        headers: HeaderMap,
    ) -> impl IntoResponse {
        let header = |name: &str| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };
        let authorized = match (
            &inner.lock().unwrap().valid,
            header("cookie"),
            header("x-aoe-device-binding"),
        ) {
            (Some((c, b)), Some(cookie), Some(binding)) => *c == cookie && *b == binding,
            _ => false,
        };
        if !authorized {
            return (StatusCode::UNAUTHORIZED, Json(serde_json::json!({})));
        }
        let body = if uri.path() == "/api/profiles" {
            serde_json::json!([
                {"name": "default", "is_default": true},
                {"name": "work", "is_default": false},
            ])
        } else {
            serde_json::to_value(crate::daemon::RuntimeInfo {
                owner_diagnostics: Vec::new(),
                owner_instance_id: None,
                protocol_version: crate::daemon::RUNTIME_PROTOCOL_VERSION,
                app_version: None,
                cli_creation: true,
                cli_set_base_selection: false,
                cli_set_worktree_name: false,
                cli_no_sandbox: false,
                cli_terminal_stop: false,
                cli_terminal_start: false,
                epoch: "epoch".into(),
                namespace: "ns".into(),
                tmux_socket: None,
                local_owner: false,
                profiles: vec!["default".into(), "work".into()],
                read_only: false,
                cityhall_mode: false,
                health: crate::daemon::RuntimeHealth::Healthy,
                interaction_capabilities: crate::daemon::RuntimeCapabilities {
                    mutations: true,
                    native_interaction: true,
                },
            })
            .unwrap()
        };
        (StatusCode::OK, Json(body))
    }

    async fn list(State(inner): State<Arc<Mutex<Inner>>>, headers: HeaderMap) -> impl IntoResponse {
        let header = |name: &str| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };
        let (cookie, binding) = (header("cookie"), header("x-aoe-device-binding"));
        let mut inner = inner.lock().unwrap();
        inner.lists.push((cookie.clone(), binding.clone()));
        let authorized = match (&inner.valid, cookie, binding) {
            (Some((c, b)), Some(cookie), Some(binding)) => *c == cookie && *b == binding,
            _ => false,
        };
        if !authorized {
            return (StatusCode::UNAUTHORIZED, Json(serde_json::json!({})));
        }
        (
            StatusCode::OK,
            Json(serde_json::json!({"sessions": [{
                "id": "s-1",
                "title": "one",
                "project_path": "/tmp/one",
                "status": "Stopped",
                "view": "structured",
            }]})),
        )
    }
}
