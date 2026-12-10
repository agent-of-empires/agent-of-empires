use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use agent_of_empires::mcp_oauth::{self, Discovery, OAuthError, OAuthHttp, Pkce};
use agent_of_empires::server::mcp_auth::{
    CallbackInput, LoginError, LoginManager, LoginNotifier, LoginStarted, RedirectMode, TokenError,
};
use agent_of_empires::session::mcp::mcp_auth::{McpAuthKey, McpAuthKeyId};
use agent_of_empires::session::mcp::mcp_auth_store::{
    AuthServerMetadata, ClientRegistration, McpAuthStore, StoredLogin, TokenSet,
};
use agent_of_empires::session::mcp::mcp_model::McpProvenance;
use reqwest::header;

use crate::common::fake_oauth::{Challenge, Document, FakeOAuth, FakeOAuthOptions, SCOPE};

const REDIRECT_URI: &str = "http://127.0.0.1:1/callback";

fn browser() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
}

async fn authorize(discovery: &Discovery, client: &ClientRegistration) -> (String, Pkce) {
    let pkce = Pkce::generate();
    let url =
        mcp_oauth::authorization_url(discovery, client, REDIRECT_URI, "state-1", &pkce).unwrap();
    let response = browser().get(url).send().await.unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::FOUND);
    let location = response.headers()[header::LOCATION].to_str().unwrap();
    let location = reqwest::Url::parse(location).unwrap();
    let param = |name: &str| {
        location
            .query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
            .unwrap()
    };
    assert_eq!(param("state"), "state-1");
    (param("code"), pkce)
}

async fn login(fake: &FakeOAuth, http: &OAuthHttp) -> (Discovery, ClientRegistration, TokenSet) {
    let discovery = mcp_oauth::discover(http, &fake.resource()).await.unwrap();
    let client = mcp_oauth::register_client(http, &discovery, REDIRECT_URI)
        .await
        .unwrap();
    let (code, pkce) = authorize(&discovery, &client).await;
    let token = mcp_oauth::exchange_code(
        http,
        &discovery,
        &client,
        REDIRECT_URI,
        &code,
        &pkce.verifier,
    )
    .await
    .unwrap();
    (discovery, client, token)
}

#[tokio::test]
async fn discovery_follows_resource_metadata() {
    for challenge in [Challenge::ResourceMetadata, Challenge::Bare] {
        let fake = FakeOAuth::start(FakeOAuthOptions {
            challenge,
            ..Default::default()
        })
        .await;
        let http = mcp_oauth::http_client().unwrap();
        let discovery = mcp_oauth::discover(&http, &fake.resource()).await.unwrap();
        assert_eq!(discovery.resource, fake.resource());
        assert_eq!(discovery.scopes, vec![SCOPE.to_string()]);
        assert!(discovery.supports_refresh_grant);
        let server = &discovery.auth_server;
        assert_eq!(server.issuer, fake.base);
        assert_eq!(
            server.authorization_endpoint,
            format!("{}/authorize", fake.base)
        );
        assert_eq!(server.token_endpoint, format!("{}/token", fake.base));
        assert_eq!(
            server.registration_endpoint,
            Some(format!("{}/register", fake.base))
        );
        assert_eq!(server.revocation_endpoint, None);
    }
}

#[tokio::test]
async fn discovery_rejects_missing_or_malformed_metadata() {
    let not_json = Document::Body("not json".to_string());
    let mismatched = Document::Body(
        r#"{"resource":"{base}/other","authorization_servers":["{base}"]}"#.to_string(),
    );
    let no_servers =
        Document::Body(r#"{"resource":"{base}/mcp","authorization_servers":[]}"#.to_string());
    let insecure_server = Document::Body(
        r#"{"resource":"{base}/mcp","authorization_servers":["http://auth.example.com"]}"#
            .to_string(),
    );
    let oversized = Document::Body(format!("{{\"pad\":\"{}\"}}", "x".repeat(2 * 1024 * 1024)));
    let cases: Vec<(&str, FakeOAuthOptions, fn(&OAuthError) -> bool)> = vec![
        (
            "no resource_metadata and nothing at the well-known path",
            FakeOAuthOptions {
                challenge: Challenge::Bare,
                resource_metadata: Document::Absent,
                ..Default::default()
            },
            |e| matches!(e, OAuthError::MissingResourceMetadata),
        ),
        (
            "unparsable resource_metadata",
            FakeOAuthOptions {
                challenge: Challenge::Raw(r#"Bearer resource_metadata="http://[::1""#),
                resource_metadata: Document::Absent,
                ..Default::default()
            },
            |e| matches!(e, OAuthError::MissingResourceMetadata),
        ),
        (
            "advertised document missing",
            FakeOAuthOptions {
                resource_metadata: Document::Absent,
                ..Default::default()
            },
            |e| matches!(e, OAuthError::UnexpectedStatus { status: 404, .. }),
        ),
        (
            "document is not json",
            FakeOAuthOptions {
                resource_metadata: not_json,
                ..Default::default()
            },
            |e| matches!(e, OAuthError::InvalidResponse(_)),
        ),
        (
            "document names another resource",
            FakeOAuthOptions {
                resource_metadata: mismatched,
                ..Default::default()
            },
            |e| matches!(e, OAuthError::ResourceMismatch),
        ),
        (
            "document names no authorization server",
            FakeOAuthOptions {
                resource_metadata: no_servers,
                ..Default::default()
            },
            |e| matches!(e, OAuthError::InvalidMetadata(_)),
        ),
        (
            "authorization server over plain http",
            FakeOAuthOptions {
                resource_metadata: insecure_server,
                ..Default::default()
            },
            |e| matches!(e, OAuthError::InsecureUrl(_)),
        ),
        (
            "oversized document",
            FakeOAuthOptions {
                resource_metadata: oversized,
                ..Default::default()
            },
            |e| matches!(e, OAuthError::ResponseTooLarge),
        ),
        (
            "redirect loop",
            FakeOAuthOptions {
                resource_metadata: Document::RedirectLoop,
                ..Default::default()
            },
            |e| matches!(e, OAuthError::TooManyRedirects),
        ),
        (
            "issuer differs from the advertised server",
            FakeOAuthOptions {
                issuer: Some("https://impostor.example.com".to_string()),
                ..Default::default()
            },
            |e| matches!(e, OAuthError::InvalidMetadata(_)),
        ),
        (
            "server does not ask for a login",
            FakeOAuthOptions {
                challenge: Challenge::Unprotected,
                ..Default::default()
            },
            |e| matches!(e, OAuthError::NotProtected),
        ),
    ];
    let http = mcp_oauth::http_client().unwrap();
    for (name, options, expected) in cases {
        let fake = FakeOAuth::start(options).await;
        let error = mcp_oauth::discover(&http, &fake.resource())
            .await
            .unwrap_err();
        assert!(expected(&error), "{name}: {error:?}");
        assert!(!error.to_string().is_empty(), "{name}");
    }
    let error = mcp_oauth::discover(&http, "http://mcp.example.com/mcp")
        .await
        .unwrap_err();
    assert!(matches!(error, OAuthError::InsecureUrl(_)), "{error:?}");
}

#[tokio::test]
async fn error_text_omits_query_and_userinfo() {
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    let http = mcp_oauth::http_client().unwrap();
    let unknown_path = format!("{}/missing/path?key=query-secret", fake.base);
    let cases = [
        unknown_path.as_str(),
        "http://user:userinfo-secret@mcp.example.com/mcp?key=query-secret",
        "https://user:userinfo-secret@mcp.example.com/mcp?key=query-secret",
        "not a url ?key=query-secret",
    ];
    for resource in cases {
        let error = mcp_oauth::discover(&http, resource).await.unwrap_err();
        for text in [error.to_string(), format!("{error:?}")] {
            assert!(!text.contains("query-secret"), "{resource}: {text}");
            assert!(!text.contains("userinfo-secret"), "{resource}: {text}");
            assert!(!text.contains("/missing"), "{resource}: {text}");
        }
    }
}

#[tokio::test]
async fn remote_resource_refuses_loopback_endpoints() {
    let http = mcp_oauth::http_client().unwrap();
    for endpoint in [
        "http://127.0.0.1:1",
        "https://localhost:1",
        "https://[::1]:1",
    ] {
        let discovery = Discovery {
            resource: "https://mcp.example.com/mcp".to_string(),
            auth_server: AuthServerMetadata {
                issuer: "https://auth.example.com".to_string(),
                authorization_endpoint: format!("{endpoint}/authorize"),
                token_endpoint: format!("{endpoint}/token"),
                registration_endpoint: Some(format!("{endpoint}/register")),
                revocation_endpoint: None,
            },
            scopes: Vec::new(),
            supports_refresh_grant: true,
        };
        let client = ClientRegistration {
            client_id: "client-1".to_string(),
            client_secret: None,
            secret_in_body: false,
            redirect_uri: REDIRECT_URI.to_string(),
        };
        let insecure = |result: Result<(), OAuthError>| match result {
            Err(OAuthError::InsecureUrl(_)) => {}
            other => panic!("{endpoint}: {other:?}"),
        };
        insecure(
            mcp_oauth::register_client(&http, &discovery, REDIRECT_URI)
                .await
                .map(drop),
        );
        insecure(
            mcp_oauth::authorization_url(&discovery, &client, REDIRECT_URI, "s", &Pkce::generate())
                .map(drop),
        );
        insecure(
            mcp_oauth::exchange_code(&http, &discovery, &client, REDIRECT_URI, "c", "v")
                .await
                .map(drop),
        );
        insecure(
            mcp_oauth::refresh(
                &http,
                &discovery.auth_server,
                &client,
                &discovery.resource,
                "r",
            )
            .await
            .map(drop),
        );
    }
}

#[tokio::test]
async fn registration_without_endpoint_is_a_distinct_error() {
    let http = mcp_oauth::http_client().unwrap();
    for registration in [true, false] {
        let fake = FakeOAuth::start(FakeOAuthOptions {
            registration,
            ..Default::default()
        })
        .await;
        let discovery = mcp_oauth::discover(&http, &fake.resource()).await.unwrap();
        let result = mcp_oauth::register_client(&http, &discovery, REDIRECT_URI).await;
        match (registration, result) {
            (true, Ok(client)) => {
                assert!(!client.client_id.is_empty());
                assert_eq!(client.client_secret, None);
                assert_eq!(client.redirect_uri, REDIRECT_URI);
            }
            (false, Err(OAuthError::NoRegistrationEndpoint)) => {}
            (registration, result) => panic!("registration {registration}: {result:?}"),
        }
    }
}

#[tokio::test]
async fn registration_requests_refresh_grant_only_when_supported() {
    let http = mcp_oauth::http_client().unwrap();
    let fake = FakeOAuth::start(FakeOAuthOptions {
        refresh_grant: false,
        omit_expiry_and_refresh: true,
        ..Default::default()
    })
    .await;
    let (discovery, _, token) = login(&fake, &http).await;
    assert!(!discovery.supports_refresh_grant);
    assert!(token.refresh_token.is_none());
}

#[tokio::test]
async fn exchange_handles_missing_expires_in_and_refresh_token() {
    let http = mcp_oauth::http_client().unwrap();
    for omit in [false, true] {
        let fake = FakeOAuth::start(FakeOAuthOptions {
            omit_expiry_and_refresh: omit,
            ..Default::default()
        })
        .await;
        let (_, _, token) = login(&fake, &http).await;
        assert_eq!(token.expires_at.is_none(), omit, "{token:?}");
        assert_eq!(token.refresh_token.is_none(), omit, "{token:?}");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        if let Some(expires_at) = token.expires_at {
            assert!(
                (now + 3500..=now + 3700).contains(&expires_at),
                "{expires_at}"
            );
        }
        let response = browser()
            .post(fake.resource())
            .bearer_auth(&token.access_token)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
    }
}

#[tokio::test]
async fn token_endpoint_redirect_is_refused() {
    let http = mcp_oauth::http_client().unwrap();
    let fake = FakeOAuth::start(FakeOAuthOptions {
        token_redirect: true,
        ..Default::default()
    })
    .await;
    let discovery = mcp_oauth::discover(&http, &fake.resource()).await.unwrap();
    let client = mcp_oauth::register_client(&http, &discovery, REDIRECT_URI)
        .await
        .unwrap();
    let (code, pkce) = authorize(&discovery, &client).await;
    let error = mcp_oauth::exchange_code(
        &http,
        &discovery,
        &client,
        REDIRECT_URI,
        &code,
        &pkce.verifier,
    )
    .await
    .unwrap_err();
    assert!(matches!(error, OAuthError::Redirected), "{error:?}");
}

#[tokio::test]
async fn refresh_maps_invalid_grant_to_needs_login() {
    let http = mcp_oauth::http_client().unwrap();
    for rotate in [false, true] {
        let fake = FakeOAuth::start(FakeOAuthOptions {
            rotate_refresh_tokens: rotate,
            ..Default::default()
        })
        .await;
        let (discovery, client, token) = login(&fake, &http).await;
        let first = token.refresh_token.unwrap();
        let refresh = |client: ClientRegistration, refresh_token: String| {
            let (http, discovery) = (&http, &discovery);
            async move {
                mcp_oauth::refresh(
                    http,
                    &discovery.auth_server,
                    &client,
                    &discovery.resource,
                    &refresh_token,
                )
                .await
            }
        };
        let refreshed = refresh(client.clone(), first.clone()).await.unwrap();
        assert_ne!(refreshed.access_token, token.access_token);
        let second = refreshed.refresh_token.unwrap();
        assert_eq!(second != first, rotate, "rotate {rotate}");

        let reused = refresh(client.clone(), first).await;
        match (rotate, reused) {
            (true, Err(OAuthError::InvalidGrant)) | (false, Ok(_)) => {}
            (rotate, reused) => panic!("rotate {rotate}: {reused:?}"),
        }
        let error = refresh(client.clone(), "unknown-refresh-token".to_string())
            .await
            .unwrap_err();
        assert!(matches!(error, OAuthError::InvalidGrant), "{error:?}");
        assert!(error.needs_login());
        assert!(!error.to_string().contains("unknown-refresh-token"));

        let unknown_client = ClientRegistration {
            client_id: "unknown-client".to_string(),
            ..client
        };
        let error = refresh(unknown_client, second).await.unwrap_err();
        assert!(matches!(error, OAuthError::ClientRejected), "{error:?}");
        assert!(error.needs_login());
    }
}

struct RecordingNotifier(std::sync::Mutex<Vec<(String, String)>>);

impl LoginNotifier for RecordingNotifier {
    fn notify(&self, title: &str, body: &str) {
        self.0
            .lock()
            .unwrap()
            .push((title.to_string(), body.to_string()));
    }
}

impl RecordingNotifier {
    fn notices(&self) -> Vec<(String, String)> {
        self.0.lock().unwrap().clone()
    }
}

struct Manager {
    manager: Arc<LoginManager>,
    notifier: Arc<RecordingNotifier>,
    offset: Arc<AtomicU64>,
    clock_fault: Arc<AtomicBool>,
    dir: tempfile::TempDir,
}

impl Manager {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let notifier = Arc::new(RecordingNotifier(std::sync::Mutex::default()));
        let offset = Arc::new(AtomicU64::new(0));
        let clock_fault = Arc::new(AtomicBool::new(false));
        let (clock_offset, fault) = (offset.clone(), clock_fault.clone());
        let manager = LoginManager::new(dir.path(), Some(notifier.clone()))
            .unwrap()
            .with_clock(Arc::new(move || {
                assert!(!fault.swap(false, Ordering::SeqCst), "injected clock fault");
                unix_now() + clock_offset.load(Ordering::SeqCst)
            }));
        Self {
            manager: Arc::new(manager),
            notifier,
            offset,
            clock_fault,
            dir,
        }
    }

    fn fail_next_clock_read(&self) {
        self.clock_fault.store(true, Ordering::SeqCst);
    }

    fn advance(&self, seconds: u64) {
        self.offset.fetch_add(seconds, Ordering::SeqCst);
    }

    fn store(&self) -> McpAuthStore {
        McpAuthStore::open(self.dir.path()).unwrap()
    }

    fn stored(&self, id: &McpAuthKeyId) -> StoredLogin {
        self.store().get(id).unwrap().unwrap()
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn auth_key(fake: &FakeOAuth) -> McpAuthKey {
    McpAuthKey::new(&McpProvenance::Global, None, "docs", &fake.resource()).unwrap()
}

async fn follow_authorization(started: &LoginStarted) -> reqwest::Url {
    let response = browser()
        .get(&started.authorization_url)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::FOUND);
    reqwest::Url::parse(response.headers()[header::LOCATION].to_str().unwrap()).unwrap()
}

fn query_param(url: &reqwest::Url, name: &str) -> String {
    url.query_pairs()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
        .unwrap()
}

async fn manager_login(manager: &LoginManager, fake: &FakeOAuth) -> McpAuthKeyId {
    let started = manager
        .start(auth_key(fake), &fake.resource(), RedirectMode::Paste)
        .await
        .unwrap();
    let location = follow_authorization(&started).await;
    manager
        .complete(
            &started.attempt_id,
            CallbackInput::RedirectUrl(location.to_string()),
        )
        .await
        .unwrap()
        .id
}

#[tokio::test]
async fn concurrent_fresh_token_refreshes_once_and_never_reuses_the_old_refresh_token() {
    let fake = FakeOAuth::start(FakeOAuthOptions {
        rotate_refresh_tokens: true,
        refresh_delay: std::time::Duration::from_millis(200),
        ..Default::default()
    })
    .await;
    let m = Manager::new();
    let id = manager_login(&m.manager, &fake).await;
    let before = m.stored(&id).token.unwrap();
    let old_refresh = before.refresh_token.clone().unwrap();

    assert_eq!(
        m.manager.fresh_token(&id).await.unwrap(),
        before.access_token
    );
    assert_eq!(fake.refresh_calls(), 0);

    m.advance(3600);
    let tasks: Vec<_> = (0..16)
        .map(|_| {
            let (manager, id) = (m.manager.clone(), id.clone());
            tokio::spawn(async move { manager.fresh_token(&id).await })
        })
        .collect();
    let mut tokens = Vec::new();
    for task in tasks {
        tokens.push(task.await.unwrap().unwrap());
    }
    assert_eq!(fake.refresh_calls(), 1);
    assert!(tokens.iter().all(|token| token == &tokens[0]), "{tokens:?}");
    assert_ne!(tokens[0], before.access_token);

    let after = m.stored(&id).token.unwrap();
    assert_eq!(after.access_token, tokens[0]);
    let new_refresh = after.refresh_token.unwrap();
    assert_ne!(new_refresh, old_refresh);
    assert!(fake.accepts_refresh_token(&new_refresh));
    assert!(!fake.accepts_refresh_token(&old_refresh));
    assert!(!m.stored(&id).needs_login);
}

#[tokio::test]
async fn expired_token_without_refresh_token_needs_login() {
    let fake = FakeOAuth::start(FakeOAuthOptions {
        refresh_grant: false,
        ..Default::default()
    })
    .await;
    let m = Manager::new();
    let id = manager_login(&m.manager, &fake).await;
    let token = m.stored(&id).token.unwrap();
    assert!(token.refresh_token.is_none());
    assert_eq!(
        m.manager.fresh_token(&id).await.unwrap(),
        token.access_token
    );

    m.advance(3600 - 30);
    assert_eq!(
        m.manager.fresh_token(&id).await.unwrap(),
        token.access_token
    );
    m.advance(30);
    for _ in 0..2 {
        let error = m.manager.fresh_token(&id).await.unwrap_err();
        assert!(matches!(error, TokenError::NeedsLogin), "{error:?}");
    }
    assert!(m.stored(&id).needs_login);
    assert_eq!(fake.refresh_calls(), 0);
    assert_eq!(m.notifier.notices().len(), 1);
}

#[tokio::test]
async fn transient_refresh_error_does_not_set_needs_login() {
    let fake = FakeOAuth::start(FakeOAuthOptions {
        refresh_unavailable: true,
        ..Default::default()
    })
    .await;
    let m = Manager::new();
    let id = manager_login(&m.manager, &fake).await;
    let before = m.stored(&id).token.unwrap();

    m.advance(3600);
    let error = m.manager.fresh_token(&id).await.unwrap_err();
    assert!(matches!(error, TokenError::Transient(_)), "{error:?}");
    assert_eq!(fake.refresh_calls(), 1);
    let after = m.stored(&id);
    assert!(!after.needs_login);
    assert_eq!(
        after.token.unwrap().refresh_token,
        before.refresh_token,
        "the refresh token survives a transient failure"
    );
    assert!(m.notifier.notices().is_empty());
}

#[tokio::test]
async fn attempt_is_single_use_and_state_bound() {
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    let m = Manager::new();
    let base_url = "https://aoe.example.com/";
    let started = m
        .manager
        .start(
            auth_key(&fake),
            &fake.resource(),
            RedirectMode::Daemon {
                base_url: base_url.to_string(),
            },
        )
        .await
        .unwrap();
    let authorization = reqwest::Url::parse(&started.authorization_url).unwrap();
    assert_eq!(
        query_param(&authorization, "redirect_uri"),
        "https://aoe.example.com/api/mcp/auth/callback"
    );
    let other = m
        .manager
        .start(auth_key(&fake), &fake.resource(), RedirectMode::Paste)
        .await
        .unwrap();
    assert_ne!(other.attempt_id, started.attempt_id);
    let other_location = follow_authorization(&other).await;
    assert_eq!(other_location.host_str(), Some("127.0.0.1"));
    assert_ne!(
        query_param(&other_location, "state"),
        query_param(&authorization, "state")
    );

    let location = follow_authorization(&started).await;
    let code = query_param(&location, "code");
    let state = query_param(&location, "state");
    let answer = |code: &str, state: &str, iss: Option<&str>| CallbackInput::Code {
        code: code.to_string(),
        state: state.to_string(),
        iss: iss.map(str::to_string),
    };
    let callback = |code: &str, state: &str| answer(code, state, None);
    let debug = format!("{:?}", callback(&code, &state));
    assert!(!debug.contains(&code) && !debug.contains(&state), "{debug}");

    let error = m
        .manager
        .complete("unknown-attempt", callback(&code, &state))
        .await
        .unwrap_err();
    assert!(matches!(error, LoginError::UnknownAttempt), "{error:?}");
    let error = m
        .manager
        .complete(&started.attempt_id, callback(&code, "wrong-state"))
        .await
        .unwrap_err();
    assert!(matches!(error, LoginError::StateMismatch), "{error:?}");
    let error = m
        .manager
        .complete(
            &started.attempt_id,
            callback(&code, &query_param(&other_location, "state")),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, LoginError::StateMismatch), "{error:?}");
    let error = m
        .manager
        .complete(
            &other.attempt_id,
            CallbackInput::RedirectUrl(format!(
                "http://127.0.0.1:2/elsewhere?code={code}&state={}",
                query_param(&other_location, "state")
            )),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, LoginError::InvalidCallback(_)), "{error:?}");
    for text in [error.to_string(), format!("{error:?}")] {
        assert!(!text.contains(&code), "{text}");
    }
    let error = m
        .manager
        .complete(
            &other.attempt_id,
            CallbackInput::RedirectUrl(
                "http://127.0.0.1:1/callback?error=access_denied&state=forged".to_string(),
            ),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(error, LoginError::StateMismatch),
        "a forged error answer must not end the attempt: {error:?}"
    );
    let error = m
        .manager
        .complete(
            &started.attempt_id,
            answer(&code, &state, Some("https://evil.example.com")),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, LoginError::InvalidCallback(_)), "{error:?}");

    let id = m
        .manager
        .complete(&started.attempt_id, answer(&code, &state, Some(&fake.base)))
        .await
        .unwrap()
        .id;
    assert_eq!(id, auth_key(&fake).id());
    assert!(m.stored(&id).token.is_some());
    let error = m
        .manager
        .complete(&started.attempt_id, callback(&code, &state))
        .await
        .unwrap_err();
    assert!(matches!(error, LoginError::UnknownAttempt), "{error:?}");

    m.manager
        .complete(
            &other.attempt_id,
            CallbackInput::RedirectUrl(other_location.to_string()),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn an_attempt_cannot_be_redeemed_again_while_its_exchange_is_pending() {
    let fake = FakeOAuth::start(FakeOAuthOptions {
        hold_code_exchange: true,
        ..Default::default()
    })
    .await;
    let m = Manager::new();
    let started = m
        .manager
        .start(auth_key(&fake), &fake.resource(), RedirectMode::Paste)
        .await
        .unwrap();
    let location = follow_authorization(&started).await;
    let first = {
        let manager = m.manager.clone();
        let attempt_id = started.attempt_id.clone();
        let location = location.to_string();
        tokio::spawn(async move {
            manager
                .complete(&attempt_id, CallbackInput::RedirectUrl(location))
                .await
        })
    };
    fake.token_request_held().await;

    let second = m
        .manager
        .complete(
            &started.attempt_id,
            CallbackInput::RedirectUrl(location.to_string()),
        )
        .await
        .unwrap_err();
    assert!(matches!(second, LoginError::UnknownAttempt), "{second:?}");
    fake.release_token_requests();

    let completed = first.await.unwrap().unwrap();
    assert_eq!(completed.id, auth_key(&fake).id());
    assert_eq!(fake.code_exchanges(), 1);
}

#[tokio::test]
async fn attempt_expires() {
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    let m = Manager::new();
    let resource = fake.resource();
    let start = || {
        m.manager
            .start(auth_key(&fake), &resource, RedirectMode::Paste)
    };

    let stale = start().await.unwrap();
    let stale_location = follow_authorization(&stale).await;
    m.advance(10 * 60 + 1);
    let error = m
        .manager
        .complete(
            &stale.attempt_id,
            CallbackInput::RedirectUrl(stale_location.to_string()),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, LoginError::Expired), "{error:?}");
    let error = m
        .manager
        .complete(
            &stale.attempt_id,
            CallbackInput::RedirectUrl(stale_location.to_string()),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, LoginError::UnknownAttempt), "{error:?}");

    let within = start().await.unwrap();
    let within_location = follow_authorization(&within).await;
    m.advance(10 * 60 - 1);
    m.manager
        .complete(
            &within.attempt_id,
            CallbackInput::RedirectUrl(within_location.to_string()),
        )
        .await
        .unwrap();

    let oldest = start().await.unwrap();
    let oldest_location = follow_authorization(&oldest).await;
    let mut newer = Vec::new();
    for _ in 0..16 {
        newer.push(start().await.unwrap());
    }
    let error = m
        .manager
        .complete(
            &oldest.attempt_id,
            CallbackInput::RedirectUrl(oldest_location.to_string()),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, LoginError::UnknownAttempt), "{error:?}");
    let newest = newer.pop().unwrap();
    let newest_location = follow_authorization(&newest).await;
    m.manager
        .complete(
            &newest.attempt_id,
            CallbackInput::RedirectUrl(newest_location.to_string()),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn corrupt_store_is_an_error_not_logged_out() {
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    let m = Manager::new();
    let id = manager_login(&m.manager, &fake).await;
    let path = m.dir.path().join("mcp_auth.json");
    let valid = std::fs::read_to_string(&path).unwrap();

    let other = McpAuthKey::new(&McpProvenance::Global, None, "other", &fake.resource())
        .unwrap()
        .id();
    let error = m.manager.fresh_token(&other).await.unwrap_err();
    assert!(matches!(error, TokenError::NotLoggedIn), "{error:?}");

    for content in [
        "not json".to_string(),
        valid.replace(id.as_str(), other.as_str()),
    ] {
        std::fs::write(&path, &content).unwrap();
        for id in [&id, &other] {
            let error = m.manager.fresh_token(id).await.unwrap_err();
            assert!(matches!(error, TokenError::Store(_)), "{error:?}");
        }
        let error = m.manager.logout(&id).await.unwrap_err();
        assert!(matches!(error, LoginError::Store(_)), "{error:?}");
        assert!(m.store().get(&id).is_err());
        assert!(m.store().list().is_err());
    }
    assert!(m.notifier.notices().is_empty());
}

#[tokio::test]
async fn logout_revokes_when_the_server_offers_revocation_and_removes_the_login() {
    for revocation in [true, false] {
        let fake = FakeOAuth::start(FakeOAuthOptions {
            revocation,
            ..Default::default()
        })
        .await;
        let m = Manager::new();
        let id = manager_login(&m.manager, &fake).await;
        let token = m.stored(&id).token.unwrap();

        m.manager.logout(&id).await.unwrap();
        assert!(m.store().get(&id).unwrap().is_none());
        let error = m.manager.fresh_token(&id).await.unwrap_err();
        assert!(matches!(error, TokenError::NotLoggedIn), "{error:?}");
        let error = m.manager.logout(&id).await.unwrap_err();
        assert!(matches!(error, LoginError::NotLoggedIn), "{error:?}");

        let revoked = fake.revoked();
        if revocation {
            assert!(revoked.contains(&token.access_token), "{revoked:?}");
            assert!(revoked.contains(token.refresh_token.as_ref().unwrap()));
            assert!(!fake.accepts_refresh_token(token.refresh_token.as_ref().unwrap()));
        } else {
            assert!(revoked.is_empty(), "{revoked:?}");
        }
    }
}

#[tokio::test]
async fn notification_raised_once_per_needs_login_transition() {
    let fake = FakeOAuth::start(FakeOAuthOptions {
        rotate_refresh_tokens: true,
        ..Default::default()
    })
    .await;
    let m = Manager::new();
    let http = mcp_oauth::http_client().unwrap();
    let burn = |login: StoredLogin| {
        let http = &http;
        async move {
            mcp_oauth::refresh(
                http,
                &login.auth_server,
                &login.client,
                &login.resource,
                login
                    .token
                    .as_ref()
                    .unwrap()
                    .refresh_token
                    .as_ref()
                    .unwrap(),
            )
            .await
            .unwrap();
        }
    };
    let mut secrets = Vec::new();
    for round in 1..=2 {
        let id = manager_login(&m.manager, &fake).await;
        let login = m.stored(&id);
        assert!(!login.needs_login);
        let token = login.token.clone().unwrap();
        secrets.extend([
            token.access_token.clone(),
            token.refresh_token.clone().unwrap(),
        ]);
        burn(login).await;
        m.advance(3600);
        for _ in 0..3 {
            let error = m.manager.fresh_token(&id).await.unwrap_err();
            assert!(matches!(error, TokenError::NeedsLogin), "{error:?}");
        }
        assert!(m.stored(&id).needs_login);
        assert_eq!(m.notifier.notices().len(), round);
    }
    for (title, body) in m.notifier.notices() {
        let text = format!("{title} {body}");
        assert!(text.contains("docs"), "{text}");
        for secret in &secrets {
            assert!(!text.contains(secret.as_str()), "{text}");
        }
        for leak in ["://", "?", "@", &fake.base] {
            assert!(!text.contains(leak), "{text}");
        }
    }
}

#[tokio::test]
async fn aborted_refresh_still_persists_the_rotated_refresh_token() {
    let fake = FakeOAuth::start(FakeOAuthOptions {
        rotate_refresh_tokens: true,
        hold_refresh: true,
        ..Default::default()
    })
    .await;
    let m = Manager::new();
    let id = manager_login(&m.manager, &fake).await;
    let old_refresh = m.stored(&id).token.unwrap().refresh_token.unwrap();

    m.advance(3600);
    let winner = {
        let (manager, id) = (m.manager.clone(), id.clone());
        tokio::spawn(async move { manager.fresh_token(&id).await })
    };
    fake.token_request_held().await;
    winner.abort();
    assert!(winner.await.unwrap_err().is_cancelled());
    fake.release_token_requests();

    let token = m.manager.fresh_token(&id).await.unwrap();
    assert_eq!(fake.refresh_calls(), 1);
    let stored = m.stored(&id);
    assert!(!stored.needs_login);
    let stored = stored.token.unwrap();
    assert_eq!(stored.access_token, token);
    let new_refresh = stored.refresh_token.unwrap();
    assert_ne!(new_refresh, old_refresh);
    assert!(fake.accepts_refresh_token(&new_refresh));
    assert!(m.notifier.notices().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn refresh_keeps_the_rotated_token_when_the_store_write_fails() {
    use std::os::unix::fs::PermissionsExt;

    let fake = FakeOAuth::start(FakeOAuthOptions {
        rotate_refresh_tokens: true,
        ..Default::default()
    })
    .await;
    let m = Manager::new();
    let id = manager_login(&m.manager, &fake).await;
    let old_refresh = m.stored(&id).token.unwrap().refresh_token.unwrap();
    let set_mode = |mode| {
        std::fs::set_permissions(m.dir.path(), std::fs::Permissions::from_mode(mode)).unwrap()
    };

    let mut expiring = m.stored(&id);
    expiring.token.as_mut().unwrap().expires_at = Some(1);
    m.store().put(expiring).unwrap();
    set_mode(0o500);
    let writable = std::fs::File::create(m.dir.path().join("probe")).is_ok();
    let refreshed = m.manager.fresh_token(&id).await;
    set_mode(0o700);
    if writable {
        return;
    }
    let token = refreshed.unwrap();
    assert_eq!(fake.refresh_calls(), 1);
    assert!(m.stored(&id).token.unwrap().refresh_token.unwrap() == old_refresh);

    assert_eq!(m.manager.fresh_token(&id).await.unwrap(), token);
    assert_eq!(fake.refresh_calls(), 1);
    let stored = m.stored(&id).token.unwrap();
    assert_eq!(stored.access_token, token);
    let new_refresh = stored.refresh_token.unwrap();
    assert_ne!(new_refresh, old_refresh);
    assert!(fake.accepts_refresh_token(&new_refresh));
    assert!(!m.stored(&id).needs_login);
}

fn read_only(m: &Manager) -> Option<impl FnOnce() + '_> {
    use std::os::unix::fs::PermissionsExt;

    let set_mode =
        |mode| std::fs::set_permissions(m.dir.path(), std::fs::Permissions::from_mode(mode));
    set_mode(0o500).unwrap();
    if std::fs::File::create(m.dir.path().join("probe")).is_ok() {
        set_mode(0o700).unwrap();
        return None;
    }
    Some(move || set_mode(0o700).unwrap())
}

async fn revoked_by(fake: &FakeOAuth, wanted: usize) -> Vec<String> {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let revoked = fake.revoked();
            if revoked.len() >= wanted {
                return revoked;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the tokens are revoked")
}

#[tokio::test]
async fn tokens_of_a_login_that_could_not_be_stored_are_revoked() {
    let fake = FakeOAuth::start(FakeOAuthOptions {
        revocation: true,
        ..Default::default()
    })
    .await;
    let m = Manager::new();
    let started = m
        .manager
        .start(auth_key(&fake), &fake.resource(), RedirectMode::Paste)
        .await
        .unwrap();
    let location = follow_authorization(&started).await;
    m.store().list().unwrap();
    let Some(restore) = read_only(&m) else {
        return;
    };
    let completed = m
        .manager
        .complete(
            &started.attempt_id,
            CallbackInput::RedirectUrl(location.to_string()),
        )
        .await;
    restore();
    let error = completed.unwrap_err();
    assert!(matches!(error, LoginError::Store(_)), "{error:?}");
    assert!(m.store().list().unwrap().is_empty());
    assert!(!revoked_by(&fake, 1).await.is_empty());
}

#[tokio::test]
async fn a_retry_waits_for_the_cleanup_of_a_failed_login_and_keeps_a_usable_login() {
    let fake = FakeOAuth::start(FakeOAuthOptions {
        revocation: true,
        hold_revocation: true,
        reissue_tokens: true,
        ..Default::default()
    })
    .await;
    let m = Manager::new();
    let id = manager_login(&m.manager, &fake).await;
    assert!(m.store().remove(&id).unwrap());

    let started = m
        .manager
        .start(auth_key(&fake), &fake.resource(), RedirectMode::Paste)
        .await
        .unwrap();
    let location = follow_authorization(&started).await;
    let Some(restore) = read_only(&m) else {
        return;
    };
    let completed = m
        .manager
        .complete(
            &started.attempt_id,
            CallbackInput::RedirectUrl(location.to_string()),
        )
        .await;
    restore();
    assert!(matches!(completed, Err(LoginError::Store(_))));
    fake.token_request_held().await;

    let retry = m
        .manager
        .start(auth_key(&fake), &fake.resource(), RedirectMode::Paste)
        .await
        .unwrap();
    let retry_location = follow_authorization(&retry).await;
    let manager = m.manager.clone();
    let exchanges = fake.code_exchanges();
    let retried = tokio::spawn(async move {
        manager
            .complete(
                &retry.attempt_id,
                CallbackInput::RedirectUrl(retry_location.to_string()),
            )
            .await
    });
    eventually(
        "the retry reaches the cleanup gate or the token endpoint",
        || m.manager.exchange_waiting_on_cleanup(&id) || fake.code_exchanges() > exchanges,
    )
    .await;
    assert!(
        m.manager.exchange_waiting_on_cleanup(&id),
        "the retry waits on the cleanup of the failed login"
    );
    assert_eq!(fake.code_exchanges(), exchanges);
    fake.release_token_requests();
    retried.await.unwrap().unwrap();
    let kept = m.stored(&id).token.unwrap();
    assert!(
        fake.accepts_access_token(&kept.access_token),
        "the stored login holds a revoked token"
    );
    assert!(fake.accepts_refresh_token(kept.refresh_token.as_deref().unwrap()));
}

#[tokio::test]
async fn an_unreadable_store_keeps_an_unstored_logins_tokens_from_being_revoked() {
    let fake = FakeOAuth::start(FakeOAuthOptions {
        revocation: true,
        ..Default::default()
    })
    .await;
    let m = Manager::new();
    let started = m
        .manager
        .start(auth_key(&fake), &fake.resource(), RedirectMode::Paste)
        .await
        .unwrap();
    let location = follow_authorization(&started).await;
    std::fs::write(m.dir.path().join("mcp_auth.json"), "not json").unwrap();
    let error = m
        .manager
        .complete(
            &started.attempt_id,
            CallbackInput::RedirectUrl(location.to_string()),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, LoginError::Store(_)), "{error:?}");
    assert!(
        fake.revoked().is_empty(),
        "the retained login could not be read, so nothing may be revoked"
    );
}

#[tokio::test]
async fn a_failed_logout_removal_stops_the_proxy_from_using_the_revoked_tokens() {
    let fake = FakeOAuth::start(FakeOAuthOptions {
        revocation: true,
        ..Default::default()
    })
    .await;
    let m = Manager::new();
    let id = manager_login(&m.manager, &fake).await;
    let Some(restore) = read_only(&m) else {
        return;
    };
    let logout = m.manager.logout(&id).await;
    let token = m.manager.fresh_token(&id).await;
    let listed = m.manager.logins();
    restore();
    let error = logout.unwrap_err();
    assert!(matches!(error, LoginError::Store(_)), "{error:?}");
    assert!(!fake.revoked().is_empty());
    let listed = listed.unwrap();
    assert_eq!(listed.len(), 1);
    assert!(listed[0].needs_login, "status shows the login as unusable");
    assert!(matches!(token, Err(TokenError::NeedsLogin)), "{token:?}");
    assert!(m.stored(&id).token.is_some(), "the entry is still on disk");

    m.manager.logout(&id).await.unwrap();
    assert!(m.store().get(&id).unwrap().is_none());
}

#[tokio::test]
async fn a_short_lived_token_without_a_refresh_token_is_used_until_it_expires() {
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    let m = Manager::new();
    let id = manager_login(&m.manager, &fake).await;
    let mut stored = m.stored(&id);
    let token = stored.token.as_mut().unwrap();
    token.refresh_token = None;
    token.expires_at = Some(unix_now() + 30);
    let access = token.access_token.clone();
    m.store().put(stored).unwrap();

    assert_eq!(m.manager.fresh_token(&id).await.unwrap(), access);
    assert_eq!(fake.refresh_calls(), 0);
    assert!(!m.stored(&id).needs_login);

    m.advance(31);
    let error = m.manager.fresh_token(&id).await.unwrap_err();
    assert!(matches!(error, TokenError::NeedsLogin), "{error:?}");
}

#[tokio::test]
async fn a_replacement_token_that_already_expired_is_refreshed_not_returned() {
    let fake = FakeOAuth::start(FakeOAuthOptions {
        rotate_refresh_tokens: true,
        ..Default::default()
    })
    .await;
    let m = Manager::new();
    let id = manager_login(&m.manager, &fake).await;
    let mut stored = m.stored(&id);
    let token = stored.token.as_mut().unwrap();
    token.expires_at = Some(1);
    let expired = token.access_token.clone();
    m.store().put(stored).unwrap();

    let fresh = m
        .manager
        .fresh_token_forced(&id, "rejected-token")
        .await
        .unwrap();
    assert_ne!(fresh, expired);
    assert_eq!(fake.refresh_calls(), 1);
    assert!(fake.accepts_access_token(&fresh));
}

#[tokio::test]
async fn logout_during_a_login_exchange_keeps_the_login_out() {
    let fake = FakeOAuth::start(FakeOAuthOptions {
        hold_code_exchange: true,
        ..Default::default()
    })
    .await;
    let m = Manager::new();
    let started = m
        .manager
        .start(auth_key(&fake), &fake.resource(), RedirectMode::Paste)
        .await
        .unwrap();
    let location = follow_authorization(&started).await;
    let completing = {
        let manager = m.manager.clone();
        let attempt_id = started.attempt_id.clone();
        tokio::spawn(async move {
            manager
                .complete(
                    &attempt_id,
                    CallbackInput::RedirectUrl(location.to_string()),
                )
                .await
        })
    };
    fake.token_request_held().await;
    let id = auth_key(&fake).id();
    let error = m.manager.logout(&id).await.unwrap_err();
    assert!(matches!(error, LoginError::NotLoggedIn), "{error:?}");
    fake.release_token_requests();

    let error = completing.await.unwrap().unwrap_err();
    assert!(matches!(error, LoginError::UnknownAttempt), "{error:?}");
    assert!(m.store().get(&id).unwrap().is_none());
    let error = m.manager.fresh_token(&id).await.unwrap_err();
    assert!(matches!(error, TokenError::NotLoggedIn), "{error:?}");
}

#[tokio::test]
async fn logout_during_client_registration_keeps_the_login_out() {
    let fake = FakeOAuth::start(FakeOAuthOptions {
        hold_registration: true,
        ..Default::default()
    })
    .await;
    let m = Manager::new();
    let starting = {
        let manager = m.manager.clone();
        let key = auth_key(&fake);
        let resource = fake.resource();
        tokio::spawn(async move { manager.start(key, &resource, RedirectMode::Paste).await })
    };
    fake.token_request_held().await;
    let id = auth_key(&fake).id();
    let error = m.manager.logout(&id).await.unwrap_err();
    assert!(matches!(error, LoginError::NotLoggedIn), "{error:?}");
    fake.release_token_requests();
    let started = starting.await.unwrap().unwrap();

    let location = follow_authorization(&started).await;
    let error = m
        .manager
        .complete(
            &started.attempt_id,
            CallbackInput::RedirectUrl(location.to_string()),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, LoginError::UnknownAttempt), "{error:?}");
    assert!(m.store().get(&id).unwrap().is_none());
}

#[tokio::test]
async fn logout_revokes_the_access_token_when_refresh_revocation_fails() {
    let fake = FakeOAuth::start(FakeOAuthOptions {
        revocation: true,
        refresh_revocation_unavailable: true,
        ..Default::default()
    })
    .await;
    let m = Manager::new();
    let id = manager_login(&m.manager, &fake).await;
    let token = m.stored(&id).token.unwrap();

    let error = m.manager.logout(&id).await.unwrap_err();
    assert!(
        matches!(error, LoginError::RevocationFailed(_)),
        "{error:?}"
    );
    assert!(m.store().get(&id).unwrap().is_none());
    assert!(!fake.accepts_access_token(&token.access_token));
}

#[tokio::test]
async fn waiters_share_one_failed_refresh() {
    let fake = FakeOAuth::start(FakeOAuthOptions {
        refresh_unavailable: true,
        hold_refresh: true,
        ..Default::default()
    })
    .await;
    let m = Manager::new();
    let id = manager_login(&m.manager, &fake).await;

    m.advance(3600);
    let first = {
        let (manager, id) = (m.manager.clone(), id.clone());
        tokio::spawn(async move { manager.fresh_token(&id).await })
    };
    fake.token_request_held().await;
    let mut waiters: Vec<_> = (0..15)
        .map(|_| Box::pin(m.manager.fresh_token(&id)))
        .collect();
    std::future::poll_fn(|cx| {
        for waiter in &mut waiters {
            assert!(waiter.as_mut().poll(cx).is_pending());
        }
        std::task::Poll::Ready(())
    })
    .await;
    fake.release_token_requests();

    let mut results = vec![first.await.unwrap()];
    for waiter in waiters {
        results.push(waiter.await);
    }
    for result in results {
        assert!(
            matches!(result, Err(TokenError::Transient(_))),
            "{result:?}"
        );
    }
    assert_eq!(fake.refresh_calls(), 1);
    assert!(!m.stored(&id).needs_login);
    assert!(m.notifier.notices().is_empty());
}

#[tokio::test]
async fn forced_refresh_runs_once_for_the_rejected_token() {
    for unavailable in [false, true] {
        let fake = FakeOAuth::start(FakeOAuthOptions {
            rotate_refresh_tokens: true,
            hold_refresh: true,
            refresh_unavailable: unavailable,
            ..Default::default()
        })
        .await;
        let m = Manager::new();
        let id = manager_login(&m.manager, &fake).await;
        let before = m.stored(&id).token.unwrap();

        assert_eq!(
            m.manager
                .fresh_token_forced(&id, "not-the-stored-token")
                .await
                .unwrap(),
            before.access_token
        );
        assert_eq!(fake.refresh_calls(), 0);

        let first = {
            let (manager, id, rejected) =
                (m.manager.clone(), id.clone(), before.access_token.clone());
            tokio::spawn(async move { manager.fresh_token_forced(&id, &rejected).await })
        };
        fake.token_request_held().await;
        let mut waiters: Vec<_> = (0..7)
            .map(|_| Box::pin(m.manager.fresh_token_forced(&id, &before.access_token)))
            .collect();
        std::future::poll_fn(|cx| {
            for waiter in &mut waiters {
                assert!(waiter.as_mut().poll(cx).is_pending());
            }
            std::task::Poll::Ready(())
        })
        .await;
        fake.release_token_requests();

        let mut results = vec![first.await.unwrap()];
        for waiter in waiters {
            results.push(waiter.await);
        }
        assert_eq!(fake.refresh_calls(), 1, "unavailable {unavailable}");
        if unavailable {
            for result in &results {
                assert!(
                    matches!(result, Err(TokenError::Transient(_))),
                    "{result:?}"
                );
            }
            assert_eq!(
                m.stored(&id).token.unwrap().access_token,
                before.access_token
            );
            continue;
        }
        let tokens: Vec<String> = results.into_iter().map(Result::unwrap).collect();
        assert!(tokens.iter().all(|token| token == &tokens[0]), "{tokens:?}");
        assert_ne!(tokens[0], before.access_token);
        assert_eq!(
            m.manager
                .fresh_token_forced(&id, &before.access_token)
                .await
                .unwrap(),
            tokens[0]
        );
        assert_eq!(fake.refresh_calls(), 1);

        let after = m.stored(&id).token.unwrap();
        assert_eq!(after.access_token, tokens[0]);
        assert!(fake.accepts_refresh_token(after.refresh_token.as_ref().unwrap()));
        assert!(!fake.accepts_refresh_token(before.refresh_token.as_ref().unwrap()));
    }
}

#[tokio::test]
async fn forced_caller_never_gets_back_the_token_it_rejected() {
    let fake = FakeOAuth::start(FakeOAuthOptions {
        rotate_refresh_tokens: true,
        ..Default::default()
    })
    .await;
    let m = Manager::new();
    let id = manager_login(&m.manager, &fake).await;
    let login = m.stored(&id);
    let http = mcp_oauth::http_client().unwrap();
    let rotated = mcp_oauth::refresh(
        &http,
        &login.auth_server,
        &login.client,
        &login.resource,
        login
            .token
            .as_ref()
            .unwrap()
            .refresh_token
            .as_ref()
            .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(fake.refresh_calls(), 1);

    m.advance(3600);
    let store = m.store();
    let mut normal = Box::pin(m.manager.fresh_token(&id));
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while !m.manager.refresh_in_flight(&id) {
        assert!(tokio::time::Instant::now() < deadline, "no refresh started");
        let pending = std::future::poll_fn(|cx| {
            std::task::Poll::Ready(normal.as_mut().poll(cx).is_pending())
        })
        .await;
        assert!(pending);
        if !m.manager.refresh_in_flight(&id) {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    }
    let mut rotated = rotated;
    rotated.expires_at = Some(unix_now() + 7200);
    store
        .put(StoredLogin {
            token: Some(rotated.clone()),
            ..login.clone()
        })
        .unwrap();
    let mut forced = Box::pin(m.manager.fresh_token_forced(&id, &rotated.access_token));
    std::future::poll_fn(|cx| {
        assert!(forced.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;

    assert_eq!(normal.await.unwrap(), rotated.access_token);
    let replacement = forced.await.unwrap();
    assert_ne!(replacement, rotated.access_token);
    assert_eq!(fake.refresh_calls(), 2);
    assert_eq!(m.stored(&id).token.unwrap().access_token, replacement);
}

#[tokio::test]
async fn panicking_refresh_does_not_wedge_the_key() {
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    let m = Manager::new();
    let id = manager_login(&m.manager, &fake).await;
    let before = m.stored(&id).token.unwrap();

    m.fail_next_clock_read();
    let first = {
        let (manager, id, rejected) = (m.manager.clone(), id.clone(), before.access_token.clone());
        tokio::spawn(async move { manager.fresh_token_forced(&id, &rejected).await })
    };
    let error = first.await.unwrap().unwrap_err();
    assert!(matches!(error, TokenError::Interrupted), "{error:?}");
    assert_eq!(fake.refresh_calls(), 0);

    let token = m
        .manager
        .fresh_token_forced(&id, &before.access_token)
        .await
        .unwrap();
    assert_ne!(token, before.access_token);
    assert_eq!(fake.refresh_calls(), 1);
    assert_eq!(m.stored(&id).token.unwrap().access_token, token);
}

#[tokio::test]
async fn forced_refresh_without_refresh_token_asks_for_a_login_and_keeps_the_stored_one() {
    let fake = FakeOAuth::start(FakeOAuthOptions {
        refresh_grant: false,
        ..Default::default()
    })
    .await;
    let m = Manager::new();
    let id = manager_login(&m.manager, &fake).await;
    let token = m.stored(&id).token.unwrap();
    assert!(token.refresh_token.is_none());

    let error = m
        .manager
        .fresh_token_forced(&id, &token.access_token)
        .await
        .unwrap_err();
    assert!(matches!(error, TokenError::Rejected), "{error:?}");
    assert!(!m.stored(&id).needs_login);
    assert_eq!(
        m.manager.fresh_token(&id).await.unwrap(),
        token.access_token,
        "an unrejected call still uses the stored token"
    );
    assert_eq!(fake.refresh_calls(), 0);
    assert!(m.notifier.notices().is_empty());
}

struct Reply {
    status: axum::http::StatusCode,
    code: Option<String>,
    headers: Vec<String>,
    body: String,
}

impl Reply {
    fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.body).unwrap_or_default()
    }

    fn refusal(&self) -> (axum::http::StatusCode, Option<&str>) {
        (self.status, self.code.as_deref())
    }
}

fn request(
    method: axum::http::Method,
    uri: &str,
    host: &str,
    body: Option<serde_json::Value>,
) -> axum::http::Request<axum::body::Body> {
    let mut request = axum::http::Request::builder()
        .method(method)
        .uri(uri)
        .header("host", host)
        .header("content-type", "application/json")
        .body(axum::body::Body::from(
            body.map(|body| body.to_string()).unwrap_or_default(),
        ))
        .unwrap();
    request.extensions_mut().insert(axum::extract::ConnectInfo(
        "127.0.0.1:5558".parse::<std::net::SocketAddr>().unwrap(),
    ));
    request
}

async fn send(app: &axum::Router, request: axum::http::Request<axum::body::Body>) -> Reply {
    use tower::ServiceExt;
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let code = response
        .headers()
        .get(agent_of_empires::daemon::ERROR_CODE_HEADER)
        .map(|code| code.to_str().unwrap().to_string());
    let headers = response
        .headers()
        .iter()
        .map(|(name, value)| format!("{name}: {}", String::from_utf8_lossy(value.as_bytes())))
        .collect();
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    Reply {
        status,
        code,
        headers,
        body: String::from_utf8_lossy(&bytes).into_owned(),
    }
}

async fn call(
    app: &axum::Router,
    method: axum::http::Method,
    uri: &str,
    body: Option<serde_json::Value>,
) -> Reply {
    send(app, request(method, uri, "127.0.0.1", body)).await
}

async fn start_login(app: &axum::Router, body: serde_json::Value) -> Reply {
    call(
        app,
        axum::http::Method::POST,
        "/api/mcp/auth/start",
        Some(body),
    )
    .await
}

async fn complete_login(app: &axum::Router, attempt_id: &str, redirect_url: &str) -> Reply {
    call(
        app,
        axum::http::Method::POST,
        "/api/mcp/auth/complete",
        Some(serde_json::json!({ "attempt_id": attempt_id, "redirect_url": redirect_url })),
    )
    .await
}

async fn list_logins(app: &axum::Router) -> Reply {
    call(app, axum::http::Method::GET, "/api/mcp/auth", None).await
}

async fn follow(authorization_url: &serde_json::Value) -> reqwest::Url {
    let response = browser()
        .get(authorization_url.as_str().unwrap())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::FOUND);
    reqwest::Url::parse(response.headers()[header::LOCATION].to_str().unwrap()).unwrap()
}

fn write_global_servers(servers: serde_json::Value) {
    let app_dir = agent_of_empires::session::get_app_dir().unwrap();
    std::fs::write(
        app_dir.join("mcp.json"),
        serde_json::json!({ "mcpServers": servers }).to_string(),
    )
    .unwrap();
}

fn write_profile_servers(profile: &str, servers: serde_json::Value) {
    let dir = agent_of_empires::session::get_profile_dir_path(profile).unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("mcp.json"),
        serde_json::json!({ "mcpServers": servers }).to_string(),
    )
    .unwrap();
}

fn without_claude_config_dir() -> crate::common::EnvGuard {
    let guard = crate::common::EnvGuard::new(&["CLAUDE_CONFIG_DIR"]);
    std::env::remove_var("CLAUDE_CONFIG_DIR");
    guard
}

fn write_native_servers(home: &crate::common::TestHome, url: &str) {
    std::fs::write(
        home.path().join(".claude.json"),
        serde_json::json!({
            "mcpServers": { "docs": { "type": "http", "url": url } },
        })
        .to_string(),
    )
    .unwrap();
}

fn serve_docs(fake: &FakeOAuth) {
    write_global_servers(serde_json::json!({
        "docs": { "type": "http", "url": fake.resource() },
    }));
}

fn docs_id(fake: &FakeOAuth) -> McpAuthKeyId {
    McpAuthKey::new(&McpProvenance::Global, None, "docs", &fake.resource())
        .unwrap()
        .id()
}

fn stored_login(id: &McpAuthKeyId) -> Option<StoredLogin> {
    McpAuthStore::open(&agent_of_empires::session::get_app_dir().unwrap())
        .unwrap()
        .get(id)
        .unwrap()
}

fn default_app() -> axum::Router {
    use agent_of_empires::server::test_support::{build_router_for_test, build_test_app_state};
    build_router_for_test(build_test_app_state(Vec::new()))
}

fn daemon_callback_app() -> axum::Router {
    use agent_of_empires::server::test_support::{
        build_router_for_test, build_test_app_state_configured,
    };
    build_router_for_test(build_test_app_state_configured(Vec::new(), |state| {
        state.mcp_callback_base = Some("https://aoe.example.test".to_string())
    }))
}

async fn round_trip(fake: &FakeOAuth) -> Vec<Reply> {
    serve_docs(fake);
    let app = default_app();
    let id = docs_id(fake);
    let mut replies = Vec::new();

    let started = start_login(&app, serde_json::json!({ "server": "docs" })).await;
    assert_eq!(
        started.status,
        axum::http::StatusCode::OK,
        "{}",
        started.body
    );
    let attempt_id = started.json()["attempt_id"].as_str().unwrap().to_string();
    assert_eq!(started.json()["redirect_mode"], "paste");
    let location = follow(&started.json()["authorization_url"]).await;
    assert_eq!(location.host_str(), Some("127.0.0.1"));
    replies.push(started);

    let completed = complete_login(&app, &attempt_id, location.as_str()).await;
    assert_eq!(
        completed.status,
        axum::http::StatusCode::OK,
        "{}",
        completed.body
    );
    assert_eq!(
        completed.json(),
        serde_json::json!({
            "id": id.as_str(),
            "server": "docs",
            "provenance": "global",
            "verified": true,
        })
    );
    assert_eq!(fake.authorized_initializes(), 1);
    assert!(stored_login(&id).unwrap().token.is_some());
    replies.push(completed);

    let again = complete_login(&app, &attempt_id, location.as_str()).await;
    assert_eq!(
        again.refusal(),
        (
            axum::http::StatusCode::NOT_FOUND,
            Some("mcp_login_not_found")
        )
    );
    replies.push(again);

    let listed = list_logins(&app).await;
    assert_eq!(listed.status, axum::http::StatusCode::OK, "{}", listed.body);
    let logins = listed.json()["logins"].as_array().unwrap().clone();
    assert_eq!(logins.len(), 1, "{}", listed.body);
    assert_eq!(logins[0]["id"], id.as_str());
    assert_eq!(logins[0]["server"], "docs");
    assert_eq!(logins[0]["provenance"], "global");
    assert_eq!(logins[0]["resource_origin"], fake.base);
    assert_eq!(logins[0]["needs_login"], false);
    assert!(logins[0]["expires_at"].as_u64().unwrap() > unix_now());
    replies.push(listed);

    let deleted = call(
        &app,
        axum::http::Method::DELETE,
        &format!("/api/mcp/auth/{}", id.as_str()),
        None,
    )
    .await;
    assert_eq!(
        deleted.status,
        axum::http::StatusCode::OK,
        "{}",
        deleted.body
    );
    assert_eq!(
        deleted.json(),
        serde_json::json!({ "revocation_failed": false })
    );
    assert!(stored_login(&id).is_none());
    replies.push(deleted);

    let empty = list_logins(&app).await;
    assert_eq!(empty.json(), serde_json::json!({ "logins": [] }));
    replies.push(empty);

    for (uri, refusal) in [
        (
            format!("/api/mcp/auth/{}", id.as_str()),
            (
                axum::http::StatusCode::NOT_FOUND,
                Some("mcp_login_not_found"),
            ),
        ),
        (
            "/api/mcp/auth/not-a-key".to_string(),
            (
                axum::http::StatusCode::BAD_REQUEST,
                Some("mcp_login_invalid"),
            ),
        ),
        (
            format!("/api/mcp/auth/{}", "A".repeat(64)),
            (
                axum::http::StatusCode::BAD_REQUEST,
                Some("mcp_login_invalid"),
            ),
        ),
    ] {
        let reply = call(&app, axum::http::Method::DELETE, &uri, None).await;
        assert_eq!(reply.refusal(), refusal, "{uri}: {}", reply.body);
        replies.push(reply);
    }
    replies
}

#[tokio::test]
#[serial_test::serial]
async fn start_complete_list_delete_round_trip() {
    let _home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    round_trip(&fake).await;
}

#[tokio::test]
#[serial_test::serial]
async fn responses_never_contain_tokens() {
    let _home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions {
        client_secret: true,
        ..Default::default()
    })
    .await;
    let replies = round_trip(&fake).await;
    let secrets = fake.issued_secrets();
    for prefix in ["client-secret-", "code-", "access-", "refresh-"] {
        assert!(
            secrets.iter().any(|secret| secret.starts_with(prefix)),
            "{prefix} was never issued: {secrets:?}"
        );
    }
    assert!(
        secrets.len() >= 5,
        "the code verifier was never seen: {secrets:?}"
    );
    for reply in &replies {
        for secret in &secrets {
            assert!(!reply.body.contains(secret.as_str()), "{}", reply.body);
            for header in &reply.headers {
                assert!(!header.contains(secret.as_str()), "{header}");
            }
        }
    }
}

#[tokio::test]
#[serial_test::serial]
async fn a_shadowed_name_logs_in_the_definition_sessions_use() {
    let home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    let decoy_url = "https://decoy.example.com/mcp?key=decoy-secret";
    let native_url = "https://native.example.com/mcp?key=native-secret";
    write_global_servers(serde_json::json!({ "docs": { "type": "http", "url": decoy_url } }));
    write_profile_servers(
        "test",
        serde_json::json!({ "docs": { "type": "http", "url": fake.resource() } }),
    );
    write_native_servers(&home, native_url);
    let app = default_app();
    let profile = McpProvenance::Profile {
        name: "test".into(),
    };
    let id = McpAuthKey::new(&profile, None, "docs", &fake.resource())
        .unwrap()
        .id();

    let winner = start_login(&app, serde_json::json!({ "server": "docs" })).await;
    assert_eq!(winner.status, axum::http::StatusCode::OK, "{}", winner.body);
    for leaked in [native_url, "native-secret", decoy_url, "decoy-secret"] {
        assert!(!winner.body.contains(leaked), "{}", winner.body);
    }
    let location = follow(&winner.json()["authorization_url"]).await;
    let completed = complete_login(
        &app,
        winner.json()["attempt_id"].as_str().unwrap(),
        location.as_str(),
    )
    .await;
    assert_eq!(completed.json()["id"], id.as_str(), "{}", completed.body);
    assert_eq!(completed.json()["provenance"], "profile:test");

    for shadowed in ["global", "agent-native:claude"] {
        let reply = start_login(
            &app,
            serde_json::json!({ "server": "docs", "provenance": shadowed }),
        )
        .await;
        assert_eq!(
            reply.refusal(),
            (
                axum::http::StatusCode::NOT_FOUND,
                Some("mcp_server_not_found")
            ),
            "{shadowed}: {}",
            reply.body
        );
    }

    let chosen = start_login(
        &app,
        serde_json::json!({ "server": "docs", "provenance": "profile:test" }),
    )
    .await;
    assert_eq!(chosen.status, axum::http::StatusCode::OK, "{}", chosen.body);
}

#[tokio::test]
#[serial_test::serial]
async fn agent_native_server_is_refused_and_never_listed() {
    let home = crate::common::setup_temp_home();
    let _claude_dir = without_claude_config_dir();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    write_native_servers(&home, &fake.resource());
    let app = default_app();

    let reply = start_login(&app, serde_json::json!({ "server": "docs" })).await;
    assert_eq!(
        reply.refusal(),
        (
            axum::http::StatusCode::BAD_REQUEST,
            Some("mcp_server_not_owned")
        ),
        "{}",
        reply.body
    );
    let message = reply.json()["message"].as_str().unwrap().to_string();
    assert!(
        message.contains("claude's own config") && message.contains("aoe's mcp.json"),
        "{message}"
    );
    assert!(!reply.body.contains(fake.base.as_str()), "{}", reply.body);
    assert_eq!(fake.mcp_requests().len(), 0, "nothing was asked upstream");

    serve_docs(&fake);
    let started = start_login(&app, serde_json::json!({ "server": "docs" })).await;
    assert_eq!(
        started.status,
        axum::http::StatusCode::OK,
        "a shadowed agent-native definition makes no ambiguity: {}",
        started.body
    );
    let location = follow(&started.json()["authorization_url"]).await;
    complete_login(
        &app,
        started.json()["attempt_id"].as_str().unwrap(),
        location.as_str(),
    )
    .await;
    let login = stored_login(&docs_id(&fake)).unwrap();
    let native = McpAuthKey::new(
        &McpProvenance::AgentNative {
            agent: "claude".into(),
        },
        None,
        "docs",
        &fake.resource(),
    )
    .unwrap();
    McpAuthStore::open(&agent_of_empires::session::get_app_dir().unwrap())
        .unwrap()
        .put(StoredLogin {
            key: native,
            ..login
        })
        .unwrap();
    let listed = list_logins(&app).await;
    let provenances: Vec<_> = listed.json()["logins"]
        .as_array()
        .unwrap()
        .iter()
        .map(|login| login["provenance"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(provenances, ["global"], "{}", listed.body);
}

#[tokio::test]
#[serial_test::serial]
async fn servers_without_a_possible_login_are_refused() {
    let _home = crate::common::setup_temp_home();
    write_global_servers(serde_json::json!({
        "local": { "command": "local-mcp" },
        "events": { "type": "sse", "url": "https://events.example.com/sse" },
        "keyed": {
            "type": "http",
            "url": "https://keyed.example.com/mcp",
            "headers": { "Authorization": "Bearer static" }
        }
    }));
    let app = default_app();
    let unsupported = (
        axum::http::StatusCode::BAD_REQUEST,
        Some("mcp_server_unsupported"),
    );
    for (server, refusal) in [
        ("local", unsupported),
        ("events", unsupported),
        ("keyed", unsupported),
        (
            "ghost",
            (
                axum::http::StatusCode::NOT_FOUND,
                Some("mcp_server_not_found"),
            ),
        ),
    ] {
        let reply = start_login(&app, serde_json::json!({ "server": server })).await;
        assert_eq!(reply.refusal(), refusal, "{server}: {}", reply.body);
    }
}

async fn listed_login_ids(app: &axum::Router) -> Vec<(String, Option<String>)> {
    let reply = call(app, axum::http::Method::GET, "/api/mcp/servers", None).await;
    assert_eq!(reply.status, axum::http::StatusCode::OK, "{}", reply.body);
    reply.json()["effective"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            (
                row["name"].as_str().unwrap().to_string(),
                row["loginId"].as_str().map(str::to_string),
            )
        })
        .collect()
}

#[tokio::test]
#[serial_test::serial]
async fn server_list_names_the_login_of_each_current_definition() {
    let _home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    serve_docs(&fake);
    let app = default_app();
    let started = start_login(&app, serde_json::json!({ "server": "docs" })).await;
    let location = follow(&started.json()["authorization_url"]).await;
    let completed = complete_login(
        &app,
        started.json()["attempt_id"].as_str().unwrap(),
        location.as_str(),
    )
    .await;
    let login_id = completed.json()["id"].as_str().unwrap().to_string();
    assert_eq!(
        list_logins(&app).await.json()["logins"][0]["id"],
        login_id.as_str()
    );

    write_global_servers(serde_json::json!({
        "docs": { "type": "http", "url": format!("{}/", fake.resource()) },
        "local": { "command": "local-mcp" },
    }));
    let rows = listed_login_ids(&app).await;
    assert!(
        rows.contains(&("docs".to_string(), Some(login_id.clone()))),
        "{rows:?}"
    );
    assert!(rows.contains(&("local".to_string(), None)), "{rows:?}");

    write_global_servers(serde_json::json!({
        "docs": { "type": "http", "url": format!("{}/v2", fake.resource()) },
    }));
    let rows = listed_login_ids(&app).await;
    let docs = rows.iter().find(|(name, _)| name == "docs").unwrap();
    assert!(
        docs.1.as_deref().is_some_and(|id| id != login_id),
        "a changed URL names another login: {rows:?}"
    );
}

fn every_route() -> Vec<(axum::http::Method, String, Option<serde_json::Value>)> {
    use axum::http::Method;
    vec![
        (
            Method::POST,
            "/api/mcp/auth/start".to_string(),
            Some(serde_json::json!({ "server": "docs" })),
        ),
        (
            Method::POST,
            "/api/mcp/auth/complete".to_string(),
            Some(
                serde_json::json!({ "attempt_id": "a", "redirect_url": "http://127.0.0.1:1/callback?code=c&state=s" }),
            ),
        ),
        (
            Method::GET,
            "/api/mcp/auth/callback?code=c&state=s".to_string(),
            None,
        ),
        (Method::GET, "/api/mcp/auth".to_string(), None),
        (
            Method::DELETE,
            format!("/api/mcp/auth/{}", "a".repeat(64)),
            None,
        ),
        (
            Method::DELETE,
            "/api/mcp/auth/attempts/attempt".to_string(),
            None,
        ),
    ]
}

#[tokio::test]
#[serial_test::serial]
async fn cityhall_mode_refuses_every_route() {
    use agent_of_empires::server::test_support::{
        build_router_for_test, build_test_app_state_cityhall,
    };
    let _home = crate::common::setup_temp_home();
    let app = build_router_for_test(build_test_app_state_cityhall(Vec::new()));
    for (method, uri, body) in every_route() {
        let reply = call(&app, method.clone(), &uri, body).await;
        assert_eq!(
            reply.refusal(),
            (axum::http::StatusCode::FORBIDDEN, Some("cityhall_mode")),
            "{method} {uri}: {}",
            reply.body
        );
    }
}

#[tokio::test]
#[serial_test::serial]
async fn read_only_daemon_refuses_every_write() {
    use agent_of_empires::server::test_support::{
        build_router_for_test, build_test_app_state_configured,
    };
    let _home = crate::common::setup_temp_home();
    let app = build_router_for_test(build_test_app_state_configured(Vec::new(), |state| {
        state.read_only = true
    }));
    for (method, uri, body) in every_route() {
        let reply = call(&app, method.clone(), &uri, body).await;
        if uri == "/api/mcp/auth" {
            assert_eq!(reply.status, axum::http::StatusCode::OK, "{}", reply.body);
            continue;
        }
        assert_eq!(
            reply.refusal(),
            (axum::http::StatusCode::FORBIDDEN, Some("read_only")),
            "{method} {uri}: {}",
            reply.body
        );
    }
}

#[tokio::test]
#[serial_test::serial]
async fn browser_write_requires_elevation() {
    use agent_of_empires::server::test_support::{
        build_router_for_test, build_test_app_state_with_policy_configured,
    };
    use base64::Engine;
    let _home = crate::common::setup_temp_home();
    let binding = [0xAB; 32];
    let login = Arc::new(agent_of_empires::server::login::LoginManager::new(Some(
        "pw",
    )));
    let session = login
        .create_session(&binding, "203.0.113.7", "test-agent")
        .await;
    let app = build_router_for_test(build_test_app_state_with_policy_configured(
        Vec::new(),
        vec!["localhost".to_string()],
        Vec::new(),
        None,
        |state| state.login_manager = login,
    ));
    let mut refused_writes = 0;
    for (method, uri, body) in every_route() {
        let mut request = axum::http::Request::builder()
            .method(method.clone())
            .uri(&uri)
            .header("host", "localhost")
            .header("content-type", "application/json")
            .header("cookie", format!("aoe_session={session}"))
            .header(
                "x-aoe-device-binding",
                base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(binding),
            )
            .body(axum::body::Body::from(
                body.map(|body| body.to_string()).unwrap_or_default(),
            ))
            .unwrap();
        request.extensions_mut().insert(axum::extract::ConnectInfo(
            "203.0.113.7:5555".parse::<std::net::SocketAddr>().unwrap(),
        ));
        let reply = send(&app, request).await;
        let expected = match (method.as_str(), uri.as_str()) {
            ("GET", "/api/mcp/auth") => (axum::http::StatusCode::OK, None),
            ("GET", _) => (axum::http::StatusCode::NOT_FOUND, None),
            _ => {
                refused_writes += 1;
                (
                    axum::http::StatusCode::FORBIDDEN,
                    Some("elevation_required"),
                )
            }
        };
        assert_eq!(reply.refusal(), expected, "{method} {uri}: {}", reply.body);
    }
    assert_eq!(refused_writes, 4);
    assert!(
        McpAuthStore::open(&agent_of_empires::session::get_app_dir().unwrap())
            .unwrap()
            .list()
            .unwrap()
            .is_empty()
    );
}

fn callback_uri(location: &reqwest::Url) -> String {
    format!("{}?{}", location.path(), location.query().unwrap())
}

fn assert_echoes_nothing(reply: &Reply, location: &reqwest::Url, fake: &FakeOAuth) {
    assert!(
        reply
            .headers
            .iter()
            .any(|header| header.starts_with("content-type: text/html")),
        "{:?}",
        reply.headers
    );
    for (_, value) in location.query_pairs() {
        assert!(!reply.body.contains(value.as_ref()), "{}", reply.body);
    }
    for leaked in ["docs", fake.base.as_str(), "bogus-state"] {
        assert!(!reply.body.contains(leaked), "{}", reply.body);
    }
}

#[tokio::test]
#[serial_test::serial]
async fn callback_completes_by_state_and_echoes_nothing() {
    let _home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    serve_docs(&fake);
    let app = daemon_callback_app();

    let started = start_login(&app, serde_json::json!({ "server": "docs" })).await;
    assert_eq!(
        started.status,
        axum::http::StatusCode::OK,
        "{}",
        started.body
    );
    assert_eq!(started.json()["redirect_mode"], "daemon");
    let location = follow(&started.json()["authorization_url"]).await;
    assert_eq!(
        format!(
            "{}://{}{}",
            location.scheme(),
            location.host_str().unwrap(),
            location.path()
        ),
        "https://aoe.example.test/api/mcp/auth/callback"
    );

    let landed = call(
        &app,
        axum::http::Method::GET,
        &callback_uri(&location),
        None,
    )
    .await;
    assert_eq!(landed.status, axum::http::StatusCode::OK, "{}", landed.body);
    assert!(
        landed
            .body
            .contains(r#"<meta http-equiv="refresh" content="0;url=/settings/mcp">"#),
        "{}",
        landed.body
    );
    assert!(!landed.headers.iter().any(|h| h.starts_with("location:")));
    assert!(!landed.body.to_ascii_lowercase().contains("<script"));
    assert_echoes_nothing(&landed, &location, &fake);
    assert!(stored_login(&docs_id(&fake)).unwrap().token.is_some());
    assert_eq!(fake.authorized_initializes(), 1);

    let replayed = call(
        &app,
        axum::http::Method::GET,
        &callback_uri(&location),
        None,
    )
    .await;
    assert_eq!(
        replayed.status,
        axum::http::StatusCode::OK,
        "{}",
        replayed.body
    );
    assert_echoes_nothing(&replayed, &location, &fake);
    assert_eq!(fake.authorized_initializes(), 1);
    let completed = complete_login(
        &app,
        started.json()["attempt_id"].as_str().unwrap(),
        location.as_str(),
    )
    .await;
    assert_eq!(
        completed.refusal(),
        (
            axum::http::StatusCode::NOT_FOUND,
            Some("mcp_login_not_found")
        )
    );
}

#[tokio::test]
#[serial_test::serial]
async fn a_callback_reload_during_the_code_exchange_shows_a_waiting_page_not_a_failure() {
    let _home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions {
        hold_code_exchange: true,
        ..FakeOAuthOptions::default()
    })
    .await;
    serve_docs(&fake);
    let app = daemon_callback_app();
    let started = start_login(&app, serde_json::json!({ "server": "docs" })).await;
    let location = follow(&started.json()["authorization_url"]).await;
    let uri = callback_uri(&location);
    let first = {
        let app = app.clone();
        let uri = uri.clone();
        tokio::spawn(async move { call(&app, axum::http::Method::GET, &uri, None).await })
    };
    fake.token_request_held().await;

    let reload = call(&app, axum::http::Method::GET, &uri, None).await;
    assert_eq!(
        reload.status,
        axum::http::StatusCode::ACCEPTED,
        "{}",
        reload.body
    );
    assert!(
        reload
            .body
            .contains(r#"<meta http-equiv="refresh" content="2">"#),
        "{}",
        reload.body
    );
    assert!(!reload.body.contains("failed"), "{}", reload.body);
    assert_echoes_nothing(&reload, &location, &fake);
    fake.release_token_requests();

    let landed = first.await.unwrap();
    assert_eq!(landed.status, axum::http::StatusCode::OK, "{}", landed.body);
    assert!(stored_login(&docs_id(&fake)).unwrap().token.is_some());
}

#[tokio::test]
#[serial_test::serial]
async fn callback_with_unknown_state_fails_without_consuming_attempts() {
    let _home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    serve_docs(&fake);
    let app = daemon_callback_app();
    let started = start_login(&app, serde_json::json!({ "server": "docs" })).await;
    let location = follow(&started.json()["authorization_url"]).await;
    let code = query_param(&location, "code");

    for uri in [
        format!("/api/mcp/auth/callback?code={code}&state=bogus-state"),
        "/api/mcp/auth/callback?error=access_denied&state=bogus-state".to_string(),
        format!("/api/mcp/auth/callback?code={code}"),
        "/api/mcp/auth/callback".to_string(),
    ] {
        let reply = call(&app, axum::http::Method::GET, &uri, None).await;
        assert!(reply.status.is_client_error(), "{uri}: {}", reply.body);
        assert_echoes_nothing(&reply, &location, &fake);
    }
    assert!(stored_login(&docs_id(&fake)).is_none());

    let landed = call(
        &app,
        axum::http::Method::GET,
        &callback_uri(&location),
        None,
    )
    .await;
    assert_eq!(landed.status, axum::http::StatusCode::OK, "{}", landed.body);
    assert!(stored_login(&docs_id(&fake)).is_some());
}

#[tokio::test]
#[serial_test::serial]
async fn redirect_mode_is_paste_when_no_trusted_daemon_url_is_known() {
    let _home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    serve_docs(&fake);
    let started = start_login(&default_app(), serde_json::json!({ "server": "docs" })).await;
    assert_eq!(
        started.status,
        axum::http::StatusCode::OK,
        "{}",
        started.body
    );
    assert_eq!(started.json()["redirect_mode"], "paste");
    let authorization =
        reqwest::Url::parse(started.json()["authorization_url"].as_str().unwrap()).unwrap();
    assert_eq!(
        query_param(&authorization, "redirect_uri"),
        "http://127.0.0.1:1/callback"
    );
}

#[tokio::test]
#[serial_test::serial]
async fn host_header_never_becomes_the_redirect_uri() {
    use agent_of_empires::server::test_support::{
        build_router_for_test, build_test_app_state_with_policy_configured,
    };
    let _home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    serve_docs(&fake);
    for (base, expected) in [
        (
            Some("https://aoe.example.test"),
            "https://aoe.example.test/api/mcp/auth/callback",
        ),
        (None, "http://127.0.0.1:1/callback"),
    ] {
        let app = build_router_for_test(build_test_app_state_with_policy_configured(
            Vec::new(),
            vec!["evil.example.com".to_string()],
            Vec::new(),
            None,
            |state| state.mcp_callback_base = base.map(str::to_string),
        ));
        let mut started = request(
            axum::http::Method::POST,
            "/api/mcp/auth/start",
            "evil.example.com",
            Some(serde_json::json!({ "server": "docs" })),
        );
        for (name, value) in [
            ("x-forwarded-host", "evil-forwarded.example.com"),
            ("forwarded", "host=evil-forwarded.example.com;proto=https"),
            ("origin", "http://evil.example.com"),
        ] {
            started.headers_mut().insert(name, value.parse().unwrap());
        }
        let reply = send(&app, started).await;
        assert_eq!(reply.status, axum::http::StatusCode::OK, "{}", reply.body);
        let raw = reply.json()["authorization_url"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(!raw.contains("evil"), "{raw}");
        let authorization = reqwest::Url::parse(&raw).unwrap();
        assert_eq!(query_param(&authorization, "redirect_uri"), expected);
    }
}

#[tokio::test]
#[serial_test::serial]
async fn start_is_rate_limited() {
    let _home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    serve_docs(&fake);
    let app = default_app();
    for _ in 0..5 {
        let reply = start_login(&app, serde_json::json!({ "server": "docs" })).await;
        assert_eq!(reply.status, axum::http::StatusCode::OK, "{}", reply.body);
    }
    let reply = start_login(&app, serde_json::json!({ "server": "docs" })).await;
    assert_eq!(
        reply.refusal(),
        (
            axum::http::StatusCode::TOO_MANY_REQUESTS,
            Some("mcp_login_rate_limited")
        ),
        "{}",
        reply.body
    );
}

async fn login_against(fake: &FakeOAuth) -> Reply {
    serve_docs(fake);
    let app = default_app();
    let started = start_login(&app, serde_json::json!({ "server": "docs" })).await;
    let location = follow(&started.json()["authorization_url"]).await;
    complete_login(
        &app,
        started.json()["attempt_id"].as_str().unwrap(),
        location.as_str(),
    )
    .await
}

#[tokio::test]
#[serial_test::serial]
async fn verification_failure_removes_the_login() {
    use crate::common::fake_oauth::McpAnswer;
    for status in [
        axum::http::StatusCode::UNAUTHORIZED,
        axum::http::StatusCode::FORBIDDEN,
    ] {
        let _home = crate::common::setup_temp_home();
        let fake = FakeOAuth::start(FakeOAuthOptions {
            mcp_answer: McpAnswer::Status(status),
            revocation: true,
            ..Default::default()
        })
        .await;
        let reply = login_against(&fake).await;
        assert_eq!(
            reply.refusal(),
            (axum::http::StatusCode::BAD_GATEWAY, Some("mcp_auth_failed")),
            "{status}: {}",
            reply.body
        );
        assert_eq!(fake.authorized_initializes(), 1);
        assert!(stored_login(&docs_id(&fake)).is_none(), "{status}");
        let issued: Vec<String> = fake
            .issued_secrets()
            .into_iter()
            .filter(|secret| secret.starts_with("access-") || secret.starts_with("refresh-"))
            .collect();
        assert_eq!(issued.len(), 2, "{issued:?}");
        eventually("the rejected login's tokens are revoked", || {
            let revoked = fake.revoked();
            issued.iter().all(|secret| revoked.contains(secret))
        })
        .await;
    }
}

#[tokio::test]
#[serial_test::serial]
async fn login_probes_the_configured_address_of_a_redirecting_mount() {
    let _home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions {
        slash_mount: true,
        ..Default::default()
    })
    .await;
    assert!(fake.resource().ends_with("/mcp/"));
    let reply = login_against(&fake).await;
    assert_eq!(reply.status, axum::http::StatusCode::OK, "{}", reply.body);
    assert_eq!(reply.json()["verified"], true, "{}", reply.body);
    assert_eq!(
        reply.json()["id"],
        McpAuthKey::new(
            &McpProvenance::Global,
            None,
            "docs",
            &format!("{}/mcp", fake.base)
        )
        .unwrap()
        .id()
        .as_str(),
        "the key stays canonical"
    );
}

#[tokio::test]
async fn a_dropped_completion_still_stores_and_records_the_login() {
    let fake = FakeOAuth::start(FakeOAuthOptions {
        hold_code_exchange: true,
        ..Default::default()
    })
    .await;
    let m = Manager::new();
    let started = m
        .manager
        .start(auth_key(&fake), &fake.resource(), RedirectMode::Paste)
        .await
        .unwrap();
    let location = follow_authorization(&started).await;
    let completing = {
        let manager = m.manager.clone();
        let attempt = started.attempt_id.clone();
        tokio::spawn(async move {
            manager
                .complete(&attempt, CallbackInput::RedirectUrl(location.to_string()))
                .await
        })
    };
    fake.token_request_held().await;
    completing.abort();
    assert!(completing.await.unwrap_err().is_cancelled());
    fake.release_token_requests();

    eventually("the login is recorded", || {
        m.manager.attempt_status(&started.attempt_id)
            == Some(agent_of_empires::server::mcp_auth::AttemptStatus::LoggedIn { verified: true })
    })
    .await;
    assert!(m.stored(&auth_key(&fake).id()).token.is_some());
}

#[tokio::test]
#[serial_test::serial]
async fn verification_network_error_keeps_the_login_unverified() {
    use crate::common::fake_oauth::McpAnswer;
    let _home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions {
        mcp_answer: McpAnswer::Status(axum::http::StatusCode::SERVICE_UNAVAILABLE),
        ..Default::default()
    })
    .await;
    let reply = login_against(&fake).await;
    assert_eq!(reply.status, axum::http::StatusCode::OK, "{}", reply.body);
    assert_eq!(reply.json()["verified"], false);
    assert_eq!(fake.authorized_initializes(), 1);
    assert!(stored_login(&docs_id(&fake)).unwrap().token.is_some());
}

#[tokio::test]
#[serial_test::serial]
async fn redirect_mode_is_daemon_behind_the_passphrase_wall() {
    use agent_of_empires::server::test_support::{
        build_router_for_test, build_test_app_state_with_policy_configured,
    };
    use base64::Engine;
    let _home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    serve_docs(&fake);
    let binding = [0xCD; 32];
    let login = Arc::new(agent_of_empires::server::login::LoginManager::new(Some(
        "pw",
    )));
    let session = login
        .create_session(&binding, "203.0.113.7", "test-agent")
        .await;
    assert!(login.elevate_session(&session).await);
    let app = build_router_for_test(build_test_app_state_with_policy_configured(
        Vec::new(),
        vec!["localhost".to_string()],
        Vec::new(),
        None,
        |state| {
            state.login_manager = login;
            state.mcp_callback_base = Some("https://aoe.example.test".to_string());
        },
    ));
    let mut started = request(
        axum::http::Method::POST,
        "/api/mcp/auth/start",
        "localhost",
        Some(serde_json::json!({ "server": "docs" })),
    );
    for (name, value) in [
        ("cookie", format!("aoe_session={session}")),
        (
            "x-aoe-device-binding",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(binding),
        ),
    ] {
        started.headers_mut().insert(name, value.parse().unwrap());
    }
    started.extensions_mut().insert(axum::extract::ConnectInfo(
        "203.0.113.7:5555".parse::<std::net::SocketAddr>().unwrap(),
    ));
    let reply = send(&app, started).await;
    assert_eq!(reply.status, axum::http::StatusCode::OK, "{}", reply.body);
    assert_eq!(reply.json()["redirect_mode"], "daemon");
}

#[tokio::test]
#[serial_test::serial]
async fn wrong_answers_use_up_the_attempt() {
    let _home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    serve_docs(&fake);
    let app = default_app();
    let started = start_login(&app, serde_json::json!({ "server": "docs" })).await;
    let attempt_id = started.json()["attempt_id"].as_str().unwrap().to_string();
    let location = follow(&started.json()["authorization_url"]).await;
    let mut forged = location.clone();
    forged
        .query_pairs_mut()
        .clear()
        .append_pair("code", &query_param(&location, "code"))
        .append_pair("state", "bogus-state");
    for _ in 0..5 {
        let reply = complete_login(&app, &attempt_id, forged.as_str()).await;
        assert_eq!(
            reply.refusal(),
            (
                axum::http::StatusCode::BAD_REQUEST,
                Some("mcp_login_invalid")
            ),
            "{}",
            reply.body
        );
    }
    let reply = complete_login(&app, &attempt_id, location.as_str()).await;
    assert_eq!(
        reply.refusal(),
        (
            axum::http::StatusCode::NOT_FOUND,
            Some("mcp_login_not_found")
        ),
        "{}",
        reply.body
    );
    assert!(stored_login(&docs_id(&fake)).is_none());
}

fn trusted_project(home: &std::path::Path, name: &str, fake: &FakeOAuth) -> std::path::PathBuf {
    use agent_of_empires::session::config::repo_config::{repo_config_source_path, trust_repo};
    use agent_of_empires::session::mcp::project_mcp::{fingerprint, load_project_mcp_servers};
    use agent_of_empires::session::projects;
    use agent_of_empires::session::{Project, ProjectScope};
    let root = home.join(name);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join(".mcp.json"),
        serde_json::json!({
            "mcpServers": { "docs": { "type": "http", "url": fake.resource() } },
        })
        .to_string(),
    )
    .unwrap();
    let source = repo_config_source_path(&root);
    let servers = load_project_mcp_servers(&source).unwrap();
    assert_eq!(servers.len(), 1);
    trust_repo(&source, None, Some(&fingerprint(&servers))).unwrap();
    projects::add(
        "test",
        ProjectScope::Global,
        Project::new(name, root.to_string_lossy(), ProjectScope::Global),
        false,
    )
    .unwrap();
    root
}

fn project_key(root: &std::path::Path, fake: &FakeOAuth) -> McpAuthKey {
    McpAuthKey::new(
        &McpProvenance::ProjectLocal,
        Some(root),
        "docs",
        &fake.resource(),
    )
    .unwrap()
}

async fn login_in_project(app: &axum::Router, root: &std::path::Path) -> Reply {
    let started = start_login(
        app,
        serde_json::json!({ "server": "docs", "project": root.to_string_lossy() }),
    )
    .await;
    assert_eq!(
        started.status,
        axum::http::StatusCode::OK,
        "{}",
        started.body
    );
    let location = follow(&started.json()["authorization_url"]).await;
    complete_login(
        app,
        started.json()["attempt_id"].as_str().unwrap(),
        location.as_str(),
    )
    .await
}

#[tokio::test]
#[serial_test::serial]
async fn project_local_logins_are_per_project_root() {
    let home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    let roots = [
        trusted_project(home.path(), "alpha", &fake),
        trusted_project(home.path(), "beta", &fake),
    ];
    let keys = [project_key(&roots[0], &fake), project_key(&roots[1], &fake)];
    assert_ne!(keys[0].id(), keys[1].id());
    let app = default_app();

    let first = login_in_project(&app, &roots[0]).await;
    assert_eq!(first.status, axum::http::StatusCode::OK, "{}", first.body);
    assert_eq!(first.json()["id"], keys[0].id().as_str());
    assert_eq!(first.json()["provenance"], "project-local");
    assert!(stored_login(&keys[0].id()).is_some());
    assert!(stored_login(&keys[1].id()).is_none());

    let second = login_in_project(&app, &roots[1]).await;
    assert_eq!(second.json()["id"], keys[1].id().as_str());
    let listed = list_logins(&app).await;
    let mut labels: Vec<_> = listed.json()["logins"]
        .as_array()
        .unwrap()
        .iter()
        .map(|login| login["project"].as_str().unwrap().to_string())
        .collect();
    labels.sort();
    let mut expected: Vec<_> = keys
        .iter()
        .map(|key| key.project_label().unwrap().to_string())
        .collect();
    expected.sort();
    assert_eq!(labels, expected);
    for root in &roots {
        assert!(
            !listed.body.contains(root.to_string_lossy().as_ref()),
            "{}",
            listed.body
        );
    }
}

#[tokio::test]
#[serial_test::serial]
async fn a_project_local_server_shadowing_a_global_one_logs_in_with_its_project() {
    let home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    serve_docs(&fake);
    let root = trusted_project(home.path(), "alpha", &fake);
    let app = default_app();

    let local = login_in_project(&app, &root).await;
    assert_eq!(local.status, axum::http::StatusCode::OK, "{}", local.body);
    assert_eq!(local.json()["id"], project_key(&root, &fake).id().as_str());
    assert_eq!(local.json()["provenance"], "project-local");
    assert!(stored_login(&docs_id(&fake)).is_none());

    let started = start_login(&app, serde_json::json!({ "server": "docs" })).await;
    let location = follow(&started.json()["authorization_url"]).await;
    let global = complete_login(
        &app,
        started.json()["attempt_id"].as_str().unwrap(),
        location.as_str(),
    )
    .await;
    assert_eq!(
        global.json()["id"],
        docs_id(&fake).as_str(),
        "{}",
        global.body
    );
}

#[tokio::test]
#[serial_test::serial]
async fn project_local_without_project_is_refused() {
    let home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    let root = trusted_project(home.path(), "alpha", &fake);
    let _cwd = crate::common::CwdGuard::set(&root);
    let app = default_app();
    let reply = start_login(
        &app,
        serde_json::json!({ "server": "docs", "provenance": "project-local" }),
    )
    .await;
    assert_eq!(
        reply.refusal(),
        (
            axum::http::StatusCode::BAD_REQUEST,
            Some("mcp_project_required")
        ),
        "{}",
        reply.body
    );
    let reply = start_login(&app, serde_json::json!({ "server": "docs" })).await;
    assert_eq!(
        reply.refusal(),
        (
            axum::http::StatusCode::NOT_FOUND,
            Some("mcp_server_not_found")
        ),
        "{}",
        reply.body
    );
}

#[tokio::test]
#[serial_test::serial]
async fn rejected_relogin_keeps_the_existing_login() {
    use crate::common::fake_oauth::McpAnswer;
    let _home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions {
        revocation: true,
        ..Default::default()
    })
    .await;
    let first = login_against(&fake).await;
    assert_eq!(first.status, axum::http::StatusCode::OK, "{}", first.body);
    let before = stored_login(&docs_id(&fake)).unwrap().token.unwrap();

    fake.set_mcp_answer(McpAnswer::Status(axum::http::StatusCode::UNAUTHORIZED));
    let second = login_against(&fake).await;
    assert_eq!(
        second.refusal(),
        (axum::http::StatusCode::BAD_GATEWAY, Some("mcp_auth_failed")),
        "{}",
        second.body
    );
    let after = stored_login(&docs_id(&fake)).unwrap().token.unwrap();
    assert_eq!(after.access_token, before.access_token);
    assert_eq!(after.refresh_token, before.refresh_token);
    let rejected = fake
        .issued_secrets()
        .into_iter()
        .rfind(|secret| secret.starts_with("access-"))
        .unwrap();
    assert_ne!(rejected, before.access_token);
    eventually("the rejected login's token is revoked", || {
        fake.revoked().contains(&rejected)
    })
    .await;
    assert!(fake.accepts_access_token(&before.access_token));
    let revoked = fake.revoked();
    assert!(!revoked.contains(&before.access_token), "{revoked:?}");
    assert!(
        !revoked.contains(before.refresh_token.as_ref().unwrap()),
        "{revoked:?}"
    );
}

async fn eventually(what: &str, done: impl Fn() -> bool) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while !done() {
        assert!(tokio::time::Instant::now() < deadline, "{what}");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

#[tokio::test]
#[serial_test::serial]
async fn relogin_replaces_and_revokes_the_old_tokens() {
    let _home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions {
        revocation: true,
        ..Default::default()
    })
    .await;
    assert_eq!(
        login_against(&fake).await.status,
        axum::http::StatusCode::OK
    );
    let before = stored_login(&docs_id(&fake)).unwrap().token.unwrap();
    let second = login_against(&fake).await;
    assert_eq!(second.status, axum::http::StatusCode::OK, "{}", second.body);
    let after = stored_login(&docs_id(&fake)).unwrap().token.unwrap();
    assert_ne!(after.access_token, before.access_token);
    eventually("the replaced tokens are revoked", || {
        let revoked = fake.revoked();
        revoked.contains(&before.access_token)
            && revoked.contains(before.refresh_token.as_ref().unwrap())
    })
    .await;
    assert!(!fake.accepts_access_token(&before.access_token));
    assert!(fake.accepts_access_token(&after.access_token));
    let revoked = fake.revoked();
    assert!(!revoked.contains(&after.access_token), "{revoked:?}");
}

#[tokio::test]
#[serial_test::serial]
async fn parallel_completes_store_one_coherent_login() {
    let _home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions {
        revocation: true,
        ..Default::default()
    })
    .await;
    serve_docs(&fake);
    let app = default_app();
    let mut pending = Vec::new();
    for _ in 0..2 {
        let started = start_login(&app, serde_json::json!({ "server": "docs" })).await;
        let location = follow(&started.json()["authorization_url"]).await;
        pending.push((
            started.json()["attempt_id"].as_str().unwrap().to_string(),
            location,
        ));
    }
    let (first, second) = tokio::join!(
        complete_login(&app, &pending[0].0, pending[0].1.as_str()),
        complete_login(&app, &pending[1].0, pending[1].1.as_str()),
    );
    for reply in [&first, &second] {
        assert_eq!(reply.status, axum::http::StatusCode::OK, "{}", reply.body);
    }
    let stored = stored_login(&docs_id(&fake)).unwrap().token.unwrap();
    assert!(fake.accepts_access_token(&stored.access_token));
    assert!(fake.accepts_refresh_token(stored.refresh_token.as_ref().unwrap()));
    let issued: Vec<_> = fake
        .issued_secrets()
        .into_iter()
        .filter(|secret| secret.starts_with("access-"))
        .collect();
    assert_eq!(issued.len(), 2, "{issued:?}");
    let replaced: Vec<_> = issued
        .iter()
        .filter(|token| **token != stored.access_token)
        .collect();
    assert_eq!(replaced.len(), 1);
    eventually("the replaced token is revoked", || {
        fake.revoked().contains(replaced[0])
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn browser_callback_never_completes_a_paste_attempt() {
    let _home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    serve_docs(&fake);
    let app = default_app();
    let started = start_login(&app, serde_json::json!({ "server": "docs" })).await;
    assert_eq!(started.json()["redirect_mode"], "paste");
    let location = follow(&started.json()["authorization_url"]).await;

    assert_eq!(location.path(), "/callback");
    let landed = call(
        &app,
        axum::http::Method::GET,
        &format!("/api/mcp/auth/callback?{}", location.query().unwrap()),
        None,
    )
    .await;
    assert_eq!(
        landed.refusal(),
        (axum::http::StatusCode::NOT_FOUND, None),
        "{}",
        landed.body
    );
    assert!(landed.body.contains("MCP login failed"), "{}", landed.body);
    assert!(stored_login(&docs_id(&fake)).is_none());

    let completed = complete_login(
        &app,
        started.json()["attempt_id"].as_str().unwrap(),
        location.as_str(),
    )
    .await;
    assert_eq!(
        completed.status,
        axum::http::StatusCode::OK,
        "{}",
        completed.body
    );
}

#[tokio::test]
async fn debug_output_hides_login_secrets() {
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    let m = Manager::new();
    let started = m
        .manager
        .start(auth_key(&fake), &fake.resource(), RedirectMode::Paste)
        .await
        .unwrap();
    let authorization = reqwest::Url::parse(&started.authorization_url).unwrap();
    let debug = format!("{started:?}");
    for secret in [
        started.attempt_id.as_str(),
        started.authorization_url.as_str(),
        &query_param(&authorization, "state"),
        &query_param(&authorization, "code_challenge"),
    ] {
        assert!(!debug.contains(secret), "{debug}");
    }

    let complete = agent_of_empires::daemon::McpLoginComplete {
        attempt_id: "attempt-secret".to_string(),
        redirect_url: "http://127.0.0.1:1/callback?code=code-secret&state=state-secret".to_string(),
    };
    let wire_started = agent_of_empires::daemon::McpLoginStarted {
        attempt_id: "attempt-secret".to_string(),
        authorization_url: "https://auth.example.test/authorize?state=state-secret".to_string(),
        redirect_mode: agent_of_empires::daemon::McpRedirectMode::Paste,
    };
    for debug in [format!("{complete:?}"), format!("{wire_started:?}")] {
        for secret in ["attempt-secret", "code-secret", "state-secret"] {
            assert!(!debug.contains(secret), "{debug}");
        }
    }
}

#[tokio::test]
#[serial_test::serial]
async fn start_honours_a_paste_redirect_request() {
    let _home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    serve_docs(&fake);
    let app = daemon_callback_app();

    let default = start_login(&app, serde_json::json!({ "server": "docs" })).await;
    assert_eq!(
        default.json()["redirect_mode"],
        "daemon",
        "{}",
        default.body
    );

    let pasted = start_login(
        &app,
        serde_json::json!({ "server": "docs", "redirect_mode": "paste" }),
    )
    .await;
    assert_eq!(pasted.status, axum::http::StatusCode::OK, "{}", pasted.body);
    assert_eq!(pasted.json()["redirect_mode"], "paste");
    let authorization =
        reqwest::Url::parse(pasted.json()["authorization_url"].as_str().unwrap()).unwrap();
    assert_eq!(
        query_param(&authorization, "redirect_uri"),
        "http://127.0.0.1:1/callback"
    );

    let refused = start_login(
        &app,
        serde_json::json!({ "server": "docs", "redirect_mode": "daemon" }),
    )
    .await;
    assert_eq!(refused.status, axum::http::StatusCode::BAD_REQUEST);
}

const CLI_TOKEN: &str = "cli-token-valid";

struct CliOutput {
    exit: i32,
    stdout: String,
    stderr: String,
}

async fn serve_cli_daemon() -> std::net::SocketAddr {
    serve_cli_daemon_with_profiles(false).await
}

async fn serve_cli_daemon_with_profiles(read_profiles: bool) -> std::net::SocketAddr {
    serve_cli_daemon_configured(read_profiles, false).await
}

async fn serve_cli_daemon_configured(read_profiles: bool, callback: bool) -> std::net::SocketAddr {
    use agent_of_empires::server::test_support::{
        build_router_for_test, build_test_app_state_with_policy_configured,
    };
    let hosts = ["127.0.0.1", "localhost", "::1"]
        .into_iter()
        .map(str::to_string)
        .collect();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let state = build_test_app_state_with_policy_configured(
        Vec::new(),
        hosts,
        Vec::new(),
        Some(CLI_TOKEN.to_string()),
        |state| {
            if callback {
                state.mcp_callback_base = Some(format!("http://{address}"));
            }
        },
    );
    if read_profiles {
        agent_of_empires::server::test_support::refresh_canonical_metadata_for_test(&state).await;
    }
    let app = build_router_for_test(state);
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await;
    });
    address
}

fn cli_command(
    home: &crate::common::TestHome,
    address: std::net::SocketAddr,
    args: &[&str],
) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_aoe"));
    command
        .current_dir(home.path())
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path().join(".config"))
        .env("XDG_DATA_HOME", home.path().join(".local/share"))
        .env("AOE_DAEMON_TOKEN", CLI_TOKEN)
        .env_remove("AOE_DAEMON_URL")
        .env_remove("DO_NOT_TRACK")
        .env_remove("AGENT_OF_EMPIRES_PROFILE")
        .arg(format!("--daemon-url=http://{address}"))
        .args(args)
        .kill_on_drop(true);
    command
}

async fn run_cli(
    home: &crate::common::TestHome,
    address: std::net::SocketAddr,
    args: &[&str],
) -> CliOutput {
    let output = cli_command(home, address, args)
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .expect("the aoe binary runs");
    CliOutput {
        exit: output.status.code().expect("normal child exit"),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

struct PastedLogin {
    pasted: String,
    output: CliOutput,
}

async fn login_with_paste(
    home: &crate::common::TestHome,
    address: std::net::SocketAddr,
    args: &[&str],
    paste: impl FnOnce(&reqwest::Url) -> String,
) -> PastedLogin {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
    let mut child = cli_command(home, address, args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("the aoe binary runs");
    let mut stdout = tokio::io::BufReader::new(child.stdout.take().unwrap());
    let mut printed = String::new();
    let authorization = loop {
        let mut line = String::new();
        let read = stdout.read_line(&mut line).await.unwrap();
        if read == 0 {
            let mut stderr = String::new();
            child
                .stderr
                .take()
                .unwrap()
                .read_to_string(&mut stderr)
                .await
                .unwrap();
            panic!("the CLI ended before printing a URL: {printed} {stderr}");
        }
        printed.push_str(&line);
        if line.trim_start().starts_with("http") {
            break line.trim().to_string();
        }
    };
    let location = follow(&serde_json::json!(authorization)).await;
    let pasted = paste(&location);
    let mut stdin = child.stdin.take().unwrap();
    stdin
        .write_all(format!("{pasted}\n").as_bytes())
        .await
        .unwrap();
    drop(stdin);
    let mut rest = String::new();
    stdout.read_to_string(&mut rest).await.unwrap();
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .await
        .unwrap();
    let status = child.wait().await.unwrap();
    PastedLogin {
        pasted,
        output: CliOutput {
            exit: status.code().expect("normal child exit"),
            stdout: printed + &rest,
            stderr,
        },
    }
}

async fn cli_login_docs(
    home: &crate::common::TestHome,
    address: std::net::SocketAddr,
) -> PastedLogin {
    login_with_paste(home, address, &["mcp", "login", "docs"], |location| {
        location.to_string()
    })
    .await
}

#[tokio::test]
#[serial_test::serial]
async fn cli_login_logout_auth_round_trip() {
    let home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    serve_docs(&fake);
    let address = serve_cli_daemon().await;

    let empty = run_cli(&home, address, &["mcp", "auth"]).await;
    assert_eq!(empty.exit, 0, "{}", empty.stderr);
    assert!(empty.stdout.contains("No MCP logins"), "{}", empty.stdout);

    let login = cli_login_docs(&home, address).await;
    assert_eq!(login.output.exit, 0, "{}", login.output.stderr);
    assert!(
        login
            .output
            .stdout
            .contains("Logged in. Running sessions need a respawn."),
        "{}",
        login.output.stdout
    );
    assert!(
        !login.output.stdout.contains("warning") && !login.output.stderr.contains("warning"),
        "{} {}",
        login.output.stdout,
        login.output.stderr
    );
    assert!(stored_login(&docs_id(&fake)).unwrap().token.is_some());

    let listed = run_cli(&home, address, &["mcp", "auth"]).await;
    assert_eq!(listed.exit, 0, "{}", listed.stderr);
    for expected in ["docs", "global", fake.base.as_str()] {
        assert!(listed.stdout.contains(expected), "{}", listed.stdout);
    }
    assert!(
        !listed.stdout.contains(&fake.resource()),
        "{}",
        listed.stdout
    );

    let logout = run_cli(&home, address, &["mcp", "logout", "docs"]).await;
    assert_eq!(logout.exit, 0, "{}", logout.stderr);
    assert!(
        logout.stdout.contains("Logged out of docs"),
        "{}",
        logout.stdout
    );
    assert!(stored_login(&docs_id(&fake)).is_none());

    let after = run_cli(&home, address, &["mcp", "auth"]).await;
    assert!(after.stdout.contains("No MCP logins"), "{}", after.stdout);

    let again = run_cli(&home, address, &["mcp", "logout", "docs"]).await;
    assert_ne!(again.exit, 0);
    assert!(
        again.stderr.contains("no login for docs"),
        "{}",
        again.stderr
    );
}

#[tokio::test]
#[serial_test::serial]
async fn cli_login_of_a_shadowed_name_logs_in_the_definition_sessions_use() {
    let home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    let global_url = "https://global.example.com/mcp?key=global-secret";
    let native_url = "https://native.example.com/mcp?key=native-secret";
    write_global_servers(serde_json::json!({ "docs": { "type": "http", "url": global_url } }));
    write_profile_servers(
        "test",
        serde_json::json!({ "docs": { "type": "http", "url": fake.resource() } }),
    );
    write_native_servers(&home, native_url);
    let address = serve_cli_daemon().await;

    let login = cli_login_docs(&home, address).await;
    assert_eq!(login.output.exit, 0, "{}", login.output.stderr);
    for leaked in [native_url, "native-secret", global_url, "global-secret"] {
        assert!(
            !login.output.stderr.contains(leaked),
            "{}",
            login.output.stderr
        );
        assert!(
            !login.output.stdout.contains(leaked),
            "{}",
            login.output.stdout
        );
    }
    let profile = McpProvenance::Profile {
        name: "test".into(),
    };
    let id = McpAuthKey::new(&profile, None, "docs", &fake.resource())
        .unwrap()
        .id();
    assert!(stored_login(&id).unwrap().token.is_some());
}

#[tokio::test]
#[serial_test::serial]
async fn cli_agent_native_server_is_refused_and_exits_non_zero() {
    let home = crate::common::setup_temp_home();
    let _claude_dir = without_claude_config_dir();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    write_native_servers(&home, &fake.resource());
    let address = serve_cli_daemon().await;

    let output = run_cli(&home, address, &["mcp", "login", "docs"]).await;
    assert_ne!(output.exit, 0);
    assert!(
        output
            .stderr
            .contains("MCP server \"docs\" comes from claude's own config; aoe only logs in to servers it owns"),
        "{}",
        output.stderr
    );
    assert!(
        !output.stderr.contains(fake.base.as_str()),
        "{}",
        output.stderr
    );
}

#[tokio::test]
#[serial_test::serial]
async fn cli_login_never_echoes_the_pasted_url() {
    let home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    serve_docs(&fake);
    let address = serve_cli_daemon().await;

    let login = cli_login_docs(&home, address).await;
    assert_eq!(login.output.exit, 0, "{}", login.output.stderr);
    let location = reqwest::Url::parse(&login.pasted).unwrap();
    let everything = format!("{}{}", login.output.stdout, login.output.stderr);
    for secret in [login.pasted.clone(), query_param(&location, "code")] {
        assert!(!everything.contains(&secret), "{everything}");
    }

    let rejected = login_with_paste(&home, address, &["mcp", "login", "docs"], |_| {
        "http://127.0.0.1:1/callback?code=pasted-code-secret&state=pasted-state-secret".to_string()
    })
    .await;
    assert_ne!(rejected.output.exit, 0);
    assert!(!rejected.output.stderr.is_empty());
    let everything = format!("{}{}", rejected.output.stdout, rejected.output.stderr);
    for secret in ["pasted-code-secret", "pasted-state-secret", "127.0.0.1:1"] {
        assert!(!everything.contains(secret), "{everything}");
    }
}

#[tokio::test]
#[serial_test::serial]
async fn cli_auth_json_is_pretty_printed_and_redacted() {
    let home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    serve_docs(&fake);
    let address = serve_cli_daemon().await;
    let login = cli_login_docs(&home, address).await;
    assert_eq!(login.output.exit, 0, "{}", login.output.stderr);

    let output = run_cli(&home, address, &["mcp", "auth", "--json"]).await;
    assert_eq!(output.exit, 0, "{}", output.stderr);
    let parsed: serde_json::Value = serde_json::from_str(&output.stdout).unwrap();
    assert_eq!(
        output.stdout,
        format!("{}\n", serde_json::to_string_pretty(&parsed).unwrap())
    );
    let logins = parsed["logins"].as_array().unwrap();
    assert_eq!(logins.len(), 1, "{}", output.stdout);
    assert_eq!(logins[0]["server"], "docs");
    assert_eq!(logins[0]["provenance"], "global");
    assert_eq!(logins[0]["resource_origin"], fake.base);
    assert_eq!(logins[0]["needs_login"], false);
    assert!(logins[0]["expires_at"].as_u64().unwrap() > unix_now());
    for secret in fake.issued_secrets() {
        assert!(!output.stdout.contains(&secret), "{}", output.stdout);
    }
    assert!(
        !output.stdout.contains(&fake.resource()),
        "{}",
        output.stdout
    );
}

#[tokio::test]
#[serial_test::serial]
async fn cli_login_reports_unverified_as_warning() {
    use crate::common::fake_oauth::McpAnswer;
    let home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions {
        mcp_answer: McpAnswer::Status(axum::http::StatusCode::SERVICE_UNAVAILABLE),
        ..Default::default()
    })
    .await;
    serve_docs(&fake);
    let address = serve_cli_daemon().await;

    let login = cli_login_docs(&home, address).await;
    assert_eq!(login.output.exit, 0, "{}", login.output.stderr);
    assert!(
        login
            .output
            .stdout
            .contains("Logged in. Running sessions need a respawn."),
        "{}",
        login.output.stdout
    );
    assert!(
        login.output.stderr.contains("warning")
            && login.output.stderr.contains("could not be confirmed"),
        "{}",
        login.output.stderr
    );
    assert!(stored_login(&docs_id(&fake)).is_some());
}

#[tokio::test]
#[serial_test::serial]
async fn cli_logout_project_picks_one_of_two_same_named_logins() {
    let home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    agent_of_empires::session::create_profile("test").unwrap();
    let roots = [
        trusted_project(home.path(), "alpha", &fake),
        trusted_project(home.path(), "beta", &fake),
    ];
    let keys = [project_key(&roots[0], &fake), project_key(&roots[1], &fake)];
    let address = serve_cli_daemon_with_profiles(true).await;
    for root in &roots {
        let root = root.to_string_lossy().into_owned();
        let login = login_with_paste(
            &home,
            address,
            &["-p", "test", "mcp", "login", "docs", "--project", &root],
            |location| location.to_string(),
        )
        .await;
        assert_eq!(login.output.exit, 0, "{}", login.output.stderr);
    }
    assert!(stored_login(&keys[0].id()).is_some());
    assert!(stored_login(&keys[1].id()).is_some());

    let ambiguous = run_cli(&home, address, &["mcp", "logout", "docs"]).await;
    assert_ne!(ambiguous.exit, 0);
    assert!(
        ambiguous.stderr.contains("--project"),
        "{}",
        ambiguous.stderr
    );
    assert!(stored_login(&keys[0].id()).is_some());
    assert!(stored_login(&keys[1].id()).is_some());

    let beta = roots[1].to_string_lossy().into_owned();
    let picked = run_cli(
        &home,
        address,
        &["-p", "test", "mcp", "logout", "docs", "--project", &beta],
    )
    .await;
    assert_eq!(picked.exit, 0, "{}", picked.stderr);
    assert!(stored_login(&keys[0].id()).is_some());
    assert!(stored_login(&keys[1].id()).is_none());
}

async fn api_login(app: &axum::Router, body: serde_json::Value) {
    let started = start_login(app, body).await;
    assert_eq!(
        started.status,
        axum::http::StatusCode::OK,
        "{}",
        started.body
    );
    let location = follow(&started.json()["authorization_url"]).await;
    let completed = complete_login(
        app,
        started.json()["attempt_id"].as_str().unwrap(),
        location.as_str(),
    )
    .await;
    assert_eq!(
        completed.status,
        axum::http::StatusCode::OK,
        "{}",
        completed.body
    );
}

#[tokio::test]
#[serial_test::serial]
async fn cli_logout_global_and_project_pick_one_of_a_global_and_a_project_login() {
    let home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    agent_of_empires::session::create_profile("test").unwrap();
    let root = trusted_project(home.path(), "alpha", &fake);
    serve_docs(&fake);
    let project_id = project_key(&root, &fake).id();
    let global_id = docs_id(&fake);
    let root_arg = root.to_string_lossy().into_owned();
    let app = default_app();
    let address = serve_cli_daemon_with_profiles(true).await;
    let login_both = || async {
        api_login(&app, serde_json::json!({ "server": "docs" })).await;
        api_login(
            &app,
            serde_json::json!({
                "server": "docs",
                "project": root_arg,
                "provenance": "project-local",
            }),
        )
        .await;
    };
    login_both().await;
    assert!(stored_login(&global_id).is_some());
    assert!(stored_login(&project_id).is_some());

    let ambiguous = run_cli(&home, address, &["mcp", "logout", "docs"]).await;
    assert_ne!(ambiguous.exit, 0);
    assert!(
        ambiguous.stderr.contains("--global"),
        "{}",
        ambiguous.stderr
    );
    assert!(
        ambiguous.stderr.contains("--project"),
        "{}",
        ambiguous.stderr
    );

    let project = run_cli(
        &home,
        address,
        &[
            "-p",
            "test",
            "mcp",
            "logout",
            "docs",
            "--project",
            &root_arg,
        ],
    )
    .await;
    assert_eq!(project.exit, 0, "{}", project.stderr);
    assert!(stored_login(&project_id).is_none());
    assert!(stored_login(&global_id).is_some());

    api_login(
        &app,
        serde_json::json!({
            "server": "docs",
            "project": root_arg,
            "provenance": "project-local",
        }),
    )
    .await;
    let global = run_cli(&home, address, &["mcp", "logout", "docs", "--global"]).await;
    assert_eq!(global.exit, 0, "{}", global.stderr);
    assert!(stored_login(&global_id).is_none());
    assert!(stored_login(&project_id).is_some());

    let both = run_cli(
        &home,
        address,
        &["mcp", "logout", "docs", "--global", "--project", &root_arg],
    )
    .await;
    assert_ne!(both.exit, 0);
}

struct ProxyRig {
    app: axum::Router,
    state: Arc<agent_of_empires::server::AppState>,
    secret: Arc<agent_of_empires::server::session_credential::McpSessionSecret>,
    session: String,
    other_session: String,
}

impl ProxyRig {
    fn new(
        token: Option<&str>,
        configure: impl FnOnce(&mut agent_of_empires::server::AppState),
    ) -> Self {
        use agent_of_empires::server::session_credential::McpSessionSecret;
        use agent_of_empires::server::test_support::{
            build_router_for_test, build_test_app_state_with_policy_configured,
        };
        let caller = agent_of_empires::session::Instance::new("caller", "/repo");
        let other = agent_of_empires::session::Instance::new("other", "/repo");
        let (session, other_session) = (caller.id.clone(), other.id.clone());
        let secret = Arc::new(
            McpSessionSecret::load_or_generate(
                &agent_of_empires::session::get_app_dir()
                    .unwrap()
                    .join("mcp_session_secret"),
            )
            .unwrap(),
        );
        let state = build_test_app_state_with_policy_configured(
            vec![caller, other],
            Vec::new(),
            Vec::new(),
            token.map(str::to_string),
            |state| {
                state.mcp_session_secret = Some(secret.clone());
                state.mcp_oauth_proxy_secret = Some(secret.clone());
                configure(state);
            },
        );
        Self {
            app: build_router_for_test(state.clone()),
            state,
            secret,
            session,
            other_session,
        }
    }

    fn credential(&self, session: &str, id: &McpAuthKeyId) -> String {
        self.secret.oauth_proxy_credential_for(session, id)
    }

    fn request(
        &self,
        method: axum::http::Method,
        uri: &str,
        session: &str,
        bearer: &str,
        body: impl Into<axum::body::Body>,
    ) -> axum::http::Request<axum::body::Body> {
        let mut request = axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "127.0.0.1")
            .header("authorization", format!("Bearer {bearer}"))
            .header("x-aoe-session", session)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", "2025-06-18")
            .header("mcp-session-id", "agent-session")
            .header("last-event-id", "7")
            .header("mcp-method", "initialize")
            .header("mcp-name", "docs-tool")
            .header("x-tenant", "acme")
            .header("cookie", "dashboard=secret-cookie")
            .header("x-forwarded-for", "198.51.100.7")
            .header("x-real-ip", "198.51.100.7")
            .header("x-aoe-device-binding", "secret-binding")
            .body(body.into())
            .unwrap();
        request.extensions_mut().insert(axum::extract::ConnectInfo(
            "127.0.0.1:5559".parse::<std::net::SocketAddr>().unwrap(),
        ));
        request
    }

    async fn post(&self, id: &McpAuthKeyId) -> Reply {
        let credential = self.credential(&self.session, id);
        send(
            &self.app,
            self.request(
                axum::http::Method::POST,
                &proxy_path(id),
                &self.session,
                &credential,
                INITIALIZE_BODY,
            ),
        )
        .await
    }
}

const INITIALIZE_BODY: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#;

fn proxy_path(id: &McpAuthKeyId) -> String {
    format!("/mcp/oauth/{}", id.as_str())
}

async fn named_login(manager: &LoginManager, fake: &FakeOAuth, name: &str) -> McpAuthKeyId {
    login_as(manager, fake, &McpProvenance::Global, name).await
}

async fn login_as(
    manager: &LoginManager,
    fake: &FakeOAuth,
    provenance: &McpProvenance,
    name: &str,
) -> McpAuthKeyId {
    let key = McpAuthKey::new(provenance, None, name, &fake.resource()).unwrap();
    let started = manager
        .start(key, &fake.resource(), RedirectMode::Paste)
        .await
        .unwrap();
    let location = follow_authorization(&started).await;
    manager
        .complete(
            &started.attempt_id,
            CallbackInput::RedirectUrl(location.to_string()),
        )
        .await
        .unwrap()
        .id
}

fn mark_needs_login(id: &McpAuthKeyId) {
    let login = StoredLogin {
        needs_login: true,
        ..stored_login(id).unwrap()
    };
    McpAuthStore::open(&agent_of_empires::session::get_app_dir().unwrap())
        .unwrap()
        .put(login)
        .unwrap();
}

fn stored_access_token(id: &McpAuthKeyId) -> String {
    stored_login(id).unwrap().token.unwrap().access_token
}

#[tokio::test]
#[serial_test::serial]
async fn proxy_attaches_a_fresh_token_and_streams_sse() {
    use crate::common::fake_oauth::{McpAnswer, FIRST_EVENT, SECOND_EVENT, SESSION_ID};
    use futures_util::StreamExt;
    use tower::ServiceExt;

    let _home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    let rig = ProxyRig::new(Some("daemon-token"), |_| {});
    let id = named_login(&rig.state.mcp_auth, &fake, "docs").await;
    fake.set_mcp_answer(McpAnswer::EventStream);
    let before = fake.mcp_requests().len();

    let credential = rig.credential(&rig.session, &id);
    let response = rig
        .app
        .clone()
        .oneshot(rig.request(
            axum::http::Method::POST,
            &proxy_path(&id),
            &rig.session,
            &credential,
            INITIALIZE_BODY,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    assert_eq!(response.headers()["mcp-session-id"], SESSION_ID);
    assert!(response.headers().get("set-cookie").is_none());
    assert!(response.headers().get("aoe-mcp-proxy-refusal").is_none());

    let mut body = response.into_body().into_data_stream();
    async fn next(
        body: &mut axum::body::BodyDataStream,
    ) -> Option<Result<axum::body::Bytes, axum::Error>> {
        tokio::time::timeout(std::time::Duration::from_secs(5), body.next())
            .await
            .expect("the proxy streams without buffering")
    }
    let first = next(&mut body).await.unwrap().unwrap();
    assert_eq!(&first[..], FIRST_EVENT.as_bytes());

    let seen = fake.mcp_requests()[before..].to_vec();
    assert_eq!(seen.len(), 1, "{seen:?}");
    let upstream = &seen[0];
    assert_eq!(upstream.method, "POST");
    assert_eq!(upstream.uri, "/mcp");
    assert_eq!(upstream.body, INITIALIZE_BODY);
    assert_eq!(
        upstream.header("authorization"),
        Some(format!("Bearer {}", stored_access_token(&id)).as_str())
    );
    for (name, value) in [
        ("content-type", "application/json"),
        ("accept", "application/json, text/event-stream"),
        ("mcp-protocol-version", "2025-06-18"),
        ("mcp-session-id", "agent-session"),
        ("last-event-id", "7"),
        ("mcp-method", "initialize"),
        ("mcp-name", "docs-tool"),
        ("x-tenant", "acme"),
    ] {
        assert_eq!(upstream.header(name), Some(value), "{name}");
    }
    for name in [
        "x-aoe-session",
        "x-aoe-device-binding",
        "cookie",
        "x-forwarded-for",
        "x-real-ip",
    ] {
        assert_eq!(upstream.header(name), None, "{name}");
    }
    let forwarded = format!("{:?}", upstream.headers);
    assert!(!forwarded.contains(&credential), "{forwarded}");

    fake.release_stream();
    let second = next(&mut body).await.unwrap().unwrap();
    assert_eq!(&second[..], SECOND_EVENT.as_bytes());
    assert!(next(&mut body).await.is_none());
}

#[tokio::test]
#[serial_test::serial]
async fn proxy_drops_the_upstream_stream_when_the_agent_disconnects() {
    use crate::common::fake_oauth::McpAnswer;
    use futures_util::StreamExt;
    use tower::ServiceExt;

    let _home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    let rig = ProxyRig::new(Some("daemon-token"), |_| {});
    let id = named_login(&rig.state.mcp_auth, &fake, "docs").await;
    fake.set_mcp_answer(McpAnswer::EventStream);

    let credential = rig.credential(&rig.session, &id);
    let response = rig
        .app
        .clone()
        .oneshot(rig.request(
            axum::http::Method::GET,
            &proxy_path(&id),
            &rig.session,
            &credential,
            axum::body::Body::empty(),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    let mut body = response.into_body().into_data_stream();
    body.next().await.unwrap().unwrap();
    drop(body);
    tokio::time::timeout(std::time::Duration::from_secs(5), fake.stream_closed())
        .await
        .expect("the upstream stream ends once the agent goes away");
}

#[tokio::test]
#[serial_test::serial]
async fn proxy_ignores_agent_path_query_and_absolute_uri() {
    let _home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    let rig = ProxyRig::new(Some("daemon-token"), |_| {});
    let id = named_login(&rig.state.mcp_auth, &fake, "docs").await;
    let credential = rig.credential(&rig.session, &id);
    let path = proxy_path(&id);

    for uri in [
        format!("{path}?target=https://evil.example/x&token=daemon-token"),
        format!("http://evil.example{path}"),
        format!("http://evil.example:8443{path}?next=/other"),
    ] {
        let before = fake.mcp_requests().len();
        let reply = send(
            &rig.app,
            rig.request(
                axum::http::Method::POST,
                &uri,
                &rig.session,
                &credential,
                INITIALIZE_BODY,
            ),
        )
        .await;
        assert_eq!(
            reply.status,
            axum::http::StatusCode::OK,
            "{uri}: {}",
            reply.body
        );
        let seen = fake.mcp_requests()[before..].to_vec();
        assert_eq!(seen.len(), 1, "{uri}");
        assert_eq!(seen[0].uri, "/mcp", "{uri}: only the stored URL is used");
    }

    for uri in [
        format!("{path}/extra"),
        format!("{path}/"),
        format!("{path}/../{}", id.as_str()),
        format!("/mcp/oauth/../oauth/{}", id.as_str()),
        format!("{path}%2Fextra"),
        format!("/mcp/oauth/%2E%2E/{}", id.as_str()),
        format!("/mcp/oauth%2F{}", id.as_str()),
        "/mcp/oauth/".to_string(),
    ] {
        let before = fake.mcp_requests().len();
        let reply = send(
            &rig.app,
            rig.request(
                axum::http::Method::POST,
                &uri,
                &rig.session,
                &credential,
                INITIALIZE_BODY,
            ),
        )
        .await;
        assert!(
            matches!(
                reply.status,
                axum::http::StatusCode::UNAUTHORIZED | axum::http::StatusCode::NOT_FOUND
            ),
            "{uri}: {} {}",
            reply.status,
            reply.body
        );
        assert_eq!(
            fake.mcp_requests().len(),
            before,
            "{uri} reached the upstream"
        );
    }

    let before = fake.mcp_requests().len();
    let oversized = vec![b' '; 4 * 1024 * 1024 + 1];
    let reply = send(
        &rig.app,
        rig.request(
            axum::http::Method::POST,
            &path,
            &rig.session,
            &credential,
            oversized,
        ),
    )
    .await;
    assert_eq!(reply.status, axum::http::StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(fake.mcp_requests().len(), before);

    let reply = send(
        &rig.app,
        rig.request(
            axum::http::Method::PUT,
            &path,
            &rig.session,
            &credential,
            INITIALIZE_BODY,
        ),
    )
    .await;
    assert_eq!(reply.status, axum::http::StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(fake.mcp_requests().len(), before);
}

#[tokio::test]
#[serial_test::serial]
async fn proxy_does_not_follow_redirects_to_another_origin() {
    use crate::common::fake_oauth::McpAnswer;

    let _home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    let other = FakeOAuth::start(FakeOAuthOptions::default()).await;
    let rig = ProxyRig::new(Some("daemon-token"), |_| {});
    let id = named_login(&rig.state.mcp_auth, &fake, "docs").await;

    for location in [other.resource(), format!("{}/elsewhere", fake.base)] {
        fake.set_mcp_answer(McpAnswer::Redirect(location.clone()));
        let reply = rig.post(&id).await;
        assert_eq!(
            reply.status,
            axum::http::StatusCode::BAD_GATEWAY,
            "{location}"
        );
        assert!(
            !reply
                .headers
                .iter()
                .any(|header| header.starts_with("location:")),
            "{:?}",
            reply.headers
        );
        assert!(!reply.body.contains(&other.base), "{}", reply.body);
        assert!(!reply.body.contains(&fake.base), "{}", reply.body);
    }
    assert!(other.mcp_requests().is_empty());
    assert!(fake
        .mcp_requests()
        .iter()
        .all(|request| request.uri == "/mcp"));
}

#[tokio::test]
#[serial_test::serial]
async fn behind_the_passphrase_wall_only_a_local_caller_reaches_the_proxy() {
    let cases = [
        (
            "passphrase, loopback",
            None,
            true,
            false,
            "127.0.0.1:5559",
            true,
        ),
        (
            "passphrase, remote",
            None,
            true,
            false,
            "192.0.2.9:5559",
            false,
        ),
        (
            "passphrase, tunnel with a remote client",
            None,
            true,
            true,
            "127.0.0.1:5559",
            false,
        ),
        (
            "token and passphrase, remote",
            Some("daemon-token"),
            true,
            false,
            "192.0.2.9:5559",
            false,
        ),
        (
            "token and passphrase, loopback",
            Some("daemon-token"),
            true,
            false,
            "127.0.0.1:5559",
            true,
        ),
        (
            "token only, remote",
            Some("daemon-token"),
            false,
            false,
            "192.0.2.9:5559",
            true,
        ),
    ];
    for (case, token, passphrase, tunnel, peer, reaches) in cases {
        let _home = crate::common::setup_temp_home();
        let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
        let rig = ProxyRig::new(token, |state| {
            if passphrase {
                state.login_manager = Arc::new(agent_of_empires::server::login::LoginManager::new(
                    Some("pw"),
                ));
            }
            state.behind_tunnel = tunnel;
            state.allow_plaintext_remote = true;
        });
        let id = named_login(&rig.state.mcp_auth, &fake, "docs").await;
        let credential = rig.credential(&rig.session, &id);
        let mut request = rig.request(
            axum::http::Method::POST,
            &proxy_path(&id),
            &rig.session,
            &credential,
            INITIALIZE_BODY,
        );
        request.extensions_mut().insert(axum::extract::ConnectInfo(
            peer.parse::<std::net::SocketAddr>().unwrap(),
        ));
        let before = fake.mcp_requests().len();
        let reply = send(&rig.app, request).await;
        if reaches {
            assert_eq!(
                reply.status,
                axum::http::StatusCode::OK,
                "{case}: {}",
                reply.body
            );
            assert_eq!(fake.mcp_requests().len(), before + 1, "{case}");
        } else {
            assert_eq!(
                reply.status,
                axum::http::StatusCode::UNAUTHORIZED,
                "{case}: {}",
                reply.body
            );
            assert_eq!(fake.mcp_requests().len(), before, "{case}");
        }
    }
}

#[tokio::test]
#[serial_test::serial]
async fn credential_for_one_session_or_key_is_rejected_for_another() {
    for token in [Some("daemon-token"), None] {
        let _home = crate::common::setup_temp_home();
        let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
        let rig = ProxyRig::new(token, |_| {});
        let docs = named_login(&rig.state.mcp_auth, &fake, "docs").await;
        let wiki = named_login(&rig.state.mcp_auth, &fake, "wiki").await;
        let own = rig.credential(&rig.session, &docs);

        let cases = [
            (proxy_path(&docs), rig.other_session.clone(), own.clone()),
            (proxy_path(&wiki), rig.session.clone(), own.clone()),
            (
                proxy_path(&docs),
                "ghost-session".to_string(),
                rig.credential("ghost-session", &docs),
            ),
            (
                proxy_path(&docs),
                rig.session.clone(),
                rig.secret.credential_for(&rig.session),
            ),
            (
                proxy_path(&docs),
                rig.session.clone(),
                "daemon-token".to_string(),
            ),
            (
                proxy_path(&docs),
                rig.session.clone(),
                "garbage".to_string(),
            ),
        ];
        for (uri, session, bearer) in cases {
            let before = fake.mcp_requests().len();
            let reply = send(
                &rig.app,
                rig.request(
                    axum::http::Method::POST,
                    &uri,
                    &session,
                    &bearer,
                    INITIALIZE_BODY,
                ),
            )
            .await;
            assert_ne!(
                reply.status,
                axum::http::StatusCode::OK,
                "{token:?} {uri} {session}"
            );
            if token.is_some() && bearer != "daemon-token" {
                assert_eq!(reply.status, axum::http::StatusCode::UNAUTHORIZED, "{uri}");
            }
            assert_eq!(
                fake.mcp_requests().len(),
                before,
                "{token:?} {uri} {session}"
            );
        }

        for (id, session) in [(&docs, &rig.session), (&wiki, &rig.other_session)] {
            let credential = rig.credential(session, id);
            let reply = send(
                &rig.app,
                rig.request(
                    axum::http::Method::POST,
                    &proxy_path(id),
                    session,
                    &credential,
                    INITIALIZE_BODY,
                ),
            )
            .await;
            assert_eq!(
                reply.status,
                axum::http::StatusCode::OK,
                "{token:?}: {}",
                reply.body
            );
        }
    }
}

#[tokio::test]
#[serial_test::serial]
async fn plugin_credential_is_rejected_on_the_oauth_route_and_vice_versa() {
    let _home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    let rig = ProxyRig::new(Some("daemon-token"), |_| {});
    let id = named_login(&rig.state.mcp_auth, &fake, "docs").await;
    let before = fake.mcp_requests().len();

    let plugin = rig
        .secret
        .plugin_server_credential_for("acme.serve", "docs", &rig.session);
    let reply = send(
        &rig.app,
        rig.request(
            axum::http::Method::POST,
            &proxy_path(&id),
            &rig.session,
            &plugin,
            INITIALIZE_BODY,
        ),
    )
    .await;
    assert_eq!(reply.status, axum::http::StatusCode::UNAUTHORIZED);
    assert_eq!(fake.mcp_requests().len(), before);

    let oauth = rig.credential(&rig.session, &id);
    for uri in [
        "/mcp/plugins/acme.serve/docs".to_string(),
        format!("/mcp/plugins/acme.serve/{}", id.as_str()),
        "/mcp".to_string(),
        "/api/sessions".to_string(),
    ] {
        let reply = send(
            &rig.app,
            rig.request(
                axum::http::Method::POST,
                &uri,
                &rig.session,
                &oauth,
                INITIALIZE_BODY,
            ),
        )
        .await;
        assert_eq!(reply.status, axum::http::StatusCode::UNAUTHORIZED, "{uri}");
    }
}

#[tokio::test]
#[serial_test::serial]
async fn scoped_aoe_credential_is_rejected_on_the_oauth_route_and_vice_versa() {
    use axum::http::StatusCode;

    for (case, token, passphrase) in [
        ("token", Some("daemon-token"), false),
        ("passphrase", None, true),
    ] {
        let _home = crate::common::setup_temp_home();
        let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
        let rig = ProxyRig::new(token, |state| {
            state.mcp_config.enabled = true;
            if passphrase {
                state.login_manager = Arc::new(agent_of_empires::server::login::LoginManager::new(
                    Some("pw"),
                ));
            }
        });
        let id = named_login(&rig.state.mcp_auth, &fake, "docs").await;
        let scoped = rig.secret.scoped_mcp_credential_for(&rig.session);
        let oauth = rig.credential(&rig.session, &id);
        let post = |uri: String, bearer: &str| {
            let mut request = rig.request(
                axum::http::Method::POST,
                &uri,
                &rig.session,
                bearer,
                INITIALIZE_BODY,
            );
            request.extensions_mut().insert(axum::extract::ConnectInfo(
                "127.0.0.1:5559".parse::<std::net::SocketAddr>().unwrap(),
            ));
            send(&rig.app, request)
        };
        let before = fake.mcp_requests().len();
        for (uri, bearer, want) in [
            (proxy_path(&id), scoped.as_str(), StatusCode::UNAUTHORIZED),
            ("/mcp".to_string(), oauth.as_str(), StatusCode::UNAUTHORIZED),
            ("/mcp".to_string(), scoped.as_str(), StatusCode::BAD_REQUEST),
        ] {
            let reply = post(uri.clone(), bearer).await;
            assert_eq!(reply.status, want, "{case} {uri}: {}", reply.body);
        }
        assert_eq!(fake.mcp_requests().len(), before, "{case}");
        let reply = post(proxy_path(&id), &oauth).await;
        assert_eq!(reply.status, StatusCode::OK, "{case}: {}", reply.body);
    }
}

#[tokio::test]
#[serial_test::serial]
async fn default_daemon_serves_the_proxy_but_no_other_mcp_endpoint() {
    use agent_of_empires::server::session_credential::McpSecrets;

    use axum::http::StatusCode;

    let _home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    let mcp_served = StatusCode::BAD_REQUEST;
    let mcp_unmounted = if cfg!(feature = "web") {
        StatusCode::METHOD_NOT_ALLOWED
    } else {
        StatusCode::NOT_FOUND
    };
    let cases = [
        (false, None, mcp_unmounted, mcp_unmounted),
        (
            false,
            Some("daemon-token"),
            StatusCode::UNAUTHORIZED,
            StatusCode::UNAUTHORIZED,
        ),
        (true, None, mcp_served, StatusCode::NOT_FOUND),
        (
            true,
            Some("daemon-token"),
            mcp_served,
            StatusCode::NOT_FOUND,
        ),
    ];
    for (endpoints, token, want_mcp, want_plugin) in cases {
        let rig = ProxyRig::new(token, |state| {
            state.mcp_config.enabled = endpoints;
            let secrets = McpSecrets::load(agent_of_empires::session::get_app_dir(), endpoints);
            state.mcp_session_secret = secrets.session;
            state.mcp_oauth_proxy_secret = secrets.oauth_proxy;
        });
        assert_eq!(rig.state.mcp_session_secret.is_some(), endpoints);
        assert!(rig.state.mcp_oauth_proxy_secret.is_some());
        let id = named_login(&rig.state.mcp_auth, &fake, "docs").await;
        let reply = rig.post(&id).await;
        assert_eq!(
            reply.status,
            StatusCode::OK,
            "{endpoints} {token:?}: {}",
            reply.body
        );

        let session_credential = rig.secret.credential_for(&rig.session);
        let plugin = rig
            .secret
            .plugin_server_credential_for("acme.serve", "docs", &rig.session);
        for (uri, bearer, want) in [
            ("/mcp", session_credential.as_str(), want_mcp),
            ("/mcp/plugins/acme.serve/docs", plugin.as_str(), want_plugin),
        ] {
            let before = fake.mcp_requests().len();
            let reply = send(
                &rig.app,
                rig.request(
                    axum::http::Method::POST,
                    uri,
                    &rig.session,
                    bearer,
                    INITIALIZE_BODY,
                ),
            )
            .await;
            assert_eq!(
                reply.status, want,
                "{endpoints} {token:?} {uri}: {}",
                reply.body
            );
            assert_eq!(
                reply.body.contains("\"jsonrpc\""),
                uri == "/mcp" && endpoints,
                "only the mounted /mcp handler answers in JSON-RPC: {}",
                reply.body
            );
            assert_eq!(fake.mcp_requests().len(), before);
        }
    }
}

#[tokio::test]
#[serial_test::serial]
async fn needs_login_response_names_the_command() {
    let _home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    let rig = ProxyRig::new(Some("daemon-token"), |_| {});
    let id = named_login(&rig.state.mcp_auth, &fake, "docs").await;
    let token = stored_access_token(&id);
    mark_needs_login(&id);

    let before = fake.mcp_requests().len();
    for _ in 0..2 {
        let reply = rig.post(&id).await;
        assert_eq!(
            reply.status,
            axum::http::StatusCode::FORBIDDEN,
            "{}",
            reply.body
        );
        assert!(reply.body.contains("aoe mcp login docs"), "{}", reply.body);
        assert!(
            reply
                .headers
                .iter()
                .any(|header| header == "aoe-mcp-proxy-refusal: 1"),
            "{:?}",
            reply.headers
        );
        assert!(!reply.body.contains(&token), "{}", reply.body);
        assert!(!reply.body.contains(&fake.base), "{}", reply.body);
        assert!(!reply.body.contains("127.0.0.1"), "{}", reply.body);
    }
    assert_eq!(
        fake.mcp_requests().len(),
        before,
        "nothing is sent without a usable login"
    );
    assert!(stored_login(&id).unwrap().needs_login);
}

#[tokio::test]
#[serial_test::serial]
async fn needs_login_response_names_the_flags_of_a_profile_login() {
    let _home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    let rig = ProxyRig::new(Some("daemon-token"), |_| {});
    let work = McpProvenance::Profile {
        name: "work".into(),
    };
    let id = login_as(&rig.state.mcp_auth, &fake, &work, "docs").await;
    mark_needs_login(&id);

    for _ in 0..2 {
        let reply = rig.post(&id).await;
        assert_eq!(reply.status, axum::http::StatusCode::FORBIDDEN);
        assert!(
            reply.body.contains("`aoe mcp login docs -p work`"),
            "{}",
            reply.body
        );
    }
}

#[tokio::test]
#[serial_test::serial]
async fn upstream_401_is_retried_once_with_a_forced_refresh() {
    let _home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    let rig = ProxyRig::new(Some("daemon-token"), |_| {});
    let id = named_login(&rig.state.mcp_auth, &fake, "docs").await;
    let rejected = stored_access_token(&id);
    fake.expire_access_tokens();

    let before = fake.mcp_requests().len();
    let reply = rig.post(&id).await;
    assert_eq!(reply.status, axum::http::StatusCode::OK, "{}", reply.body);
    assert_eq!(fake.refresh_calls(), 1);
    let seen = fake.mcp_requests()[before..].to_vec();
    assert_eq!(seen.len(), 2, "{seen:?}");
    let refreshed = stored_access_token(&id);
    assert_ne!(refreshed, rejected);
    assert_eq!(
        seen[0].header("authorization"),
        Some(format!("Bearer {rejected}").as_str())
    );
    assert_eq!(
        seen[1].header("authorization"),
        Some(format!("Bearer {refreshed}").as_str())
    );
    assert!(seen.iter().all(|request| request.body == INITIALIZE_BODY));
    assert!(!stored_login(&id).unwrap().needs_login);
}

#[tokio::test]
#[serial_test::serial]
async fn upstream_401_after_a_successful_refresh_leaves_the_login_usable() {
    use crate::common::fake_oauth::McpAnswer;

    let _home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    let rig = ProxyRig::new(Some("daemon-token"), |_| {});
    let id = named_login(&rig.state.mcp_auth, &fake, "docs").await;
    let rejected = stored_access_token(&id);
    fake.set_mcp_answer(McpAnswer::Status(axum::http::StatusCode::UNAUTHORIZED));

    let before = fake.mcp_requests().len();
    let reply = rig.post(&id).await;
    assert_eq!(
        reply.status,
        axum::http::StatusCode::UNAUTHORIZED,
        "{}",
        reply.body
    );
    assert_eq!(fake.refresh_calls(), 1);
    let seen = fake.mcp_requests()[before..].to_vec();
    assert_eq!(seen.len(), 2, "retried exactly once: {seen:?}");
    let refreshed = stored_access_token(&id);
    assert_ne!(refreshed, rejected);
    assert!(fake.accepts_access_token(&refreshed));
    assert_eq!(
        seen[1].header("authorization"),
        Some(format!("Bearer {refreshed}").as_str())
    );
    assert!(!stored_login(&id).unwrap().needs_login);

    fake.set_mcp_answer(McpAnswer::Initialize);
    let other = rig.post(&id).await;
    assert_eq!(other.status, axum::http::StatusCode::OK, "{}", other.body);
}

#[tokio::test]
#[serial_test::serial]
async fn upstream_401_without_a_refresh_token_names_the_login_command_and_leaves_the_login_usable()
{
    use crate::common::fake_oauth::McpAnswer;

    let _home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions {
        refresh_grant: false,
        ..Default::default()
    })
    .await;
    let rig = ProxyRig::new(Some("daemon-token"), |_| {});
    let id = named_login(&rig.state.mcp_auth, &fake, "docs").await;
    fake.set_mcp_answer(McpAnswer::Status(axum::http::StatusCode::UNAUTHORIZED));

    let reply = rig.post(&id).await;
    assert_eq!(reply.status, axum::http::StatusCode::FORBIDDEN);
    assert!(reply.body.contains("aoe mcp login"), "{}", reply.body);
    assert!(!stored_login(&id).unwrap().needs_login);

    fake.set_mcp_answer(McpAnswer::Initialize);
    let other = rig.post(&id).await;
    assert_eq!(other.status, axum::http::StatusCode::OK, "{}", other.body);
}

#[tokio::test]
#[serial_test::serial]
async fn a_tool_call_401_whose_refresh_is_refused_names_the_login_command() {
    let _home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    let rig = ProxyRig::new(Some("daemon-token"), |_| {});
    let id = named_login(&rig.state.mcp_auth, &fake, "docs").await;
    let mut login = stored_login(&id).unwrap();
    login.token.as_mut().unwrap().refresh_token = Some("revoked".into());
    McpAuthStore::open(&agent_of_empires::session::get_app_dir().unwrap())
        .unwrap()
        .put(login)
        .unwrap();
    fake.expire_access_tokens();

    let credential = rig.credential(&rig.session, &id);
    let call = send(
        &rig.app,
        rig.request(
            axum::http::Method::POST,
            &proxy_path(&id),
            &rig.session,
            &credential,
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{}}"#,
        ),
    )
    .await;
    assert_eq!(
        call.status,
        axum::http::StatusCode::FORBIDDEN,
        "{}",
        call.body
    );
    assert!(call.body.contains("aoe mcp login"), "{}", call.body);
    assert!(stored_login(&id).unwrap().needs_login);
}

#[tokio::test]
#[serial_test::serial]
async fn a_tool_call_401_without_a_refresh_token_is_relayed_as_the_servers_answer() {
    let _home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions {
        refresh_grant: false,
        ..Default::default()
    })
    .await;
    let rig = ProxyRig::new(Some("daemon-token"), |_| {});
    let id = named_login(&rig.state.mcp_auth, &fake, "docs").await;
    fake.expire_access_tokens();

    let credential = rig.credential(&rig.session, &id);
    let call = send(
        &rig.app,
        rig.request(
            axum::http::Method::POST,
            &proxy_path(&id),
            &rig.session,
            &credential,
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{}}"#,
        ),
    )
    .await;
    assert_eq!(
        call.status,
        axum::http::StatusCode::UNAUTHORIZED,
        "{}",
        call.body
    );
    assert!(!stored_login(&id).unwrap().needs_login);
}

#[tokio::test]
#[serial_test::serial]
async fn a_tool_call_401_refreshes_the_token_but_is_not_replayed() {
    let _home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    let rig = ProxyRig::new(Some("daemon-token"), |_| {});
    let id = named_login(&rig.state.mcp_auth, &fake, "docs").await;
    let stored = stored_access_token(&id);
    fake.expire_access_tokens();

    let before = fake.mcp_requests().len();
    let credential = rig.credential(&rig.session, &id);
    let reply = send(
        &rig.app,
        rig.request(
            axum::http::Method::POST,
            &proxy_path(&id),
            &rig.session,
            &credential,
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{}}"#,
        ),
    )
    .await;
    assert_eq!(
        reply.status,
        axum::http::StatusCode::UNAUTHORIZED,
        "{}",
        reply.body
    );
    assert_eq!(fake.refresh_calls(), 1);
    assert_eq!(
        fake.mcp_requests()[before..].len(),
        1,
        "the call is not replayed"
    );
    assert_ne!(
        stored_access_token(&id),
        stored,
        "the next call has a fresh token"
    );
    assert!(!stored_login(&id).unwrap().needs_login);
}

#[tokio::test]
#[serial_test::serial]
async fn proxy_and_login_ignore_proxy_environment_variables() {
    let _home = crate::common::setup_temp_home();
    let mut env = crate::common::EnvGuard::new(&[
        "HTTP_PROXY",
        "http_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
        "NO_PROXY",
        "no_proxy",
    ]);
    for name in ["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"] {
        env.set(name, "http://127.0.0.1:9");
    }
    for name in ["NO_PROXY", "no_proxy"] {
        env.set(name, "");
    }
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    let rig = ProxyRig::new(Some("daemon-token"), |_| {});
    let id = named_login(&rig.state.mcp_auth, &fake, "docs").await;
    let reply = rig.post(&id).await;
    assert_eq!(reply.status, axum::http::StatusCode::OK, "{}", reply.body);
}

#[tokio::test]
#[serial_test::serial]
async fn cityhall_mode_refuses_the_proxy_route() {
    let _home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    let rig = ProxyRig::new(Some("daemon-token"), |state| state.cityhall_mode = true);
    let id = named_login(&rig.state.mcp_auth, &fake, "docs").await;
    let credential = rig.credential(&rig.session, &id);
    let before = fake.mcp_requests().len();
    for method in [axum::http::Method::GET, axum::http::Method::POST] {
        let reply = send(
            &rig.app,
            rig.request(
                method.clone(),
                &proxy_path(&id),
                &rig.session,
                &credential,
                "",
            ),
        )
        .await;
        assert_eq!(
            reply.refusal(),
            (axum::http::StatusCode::FORBIDDEN, Some("cityhall_mode")),
            "{method}"
        );
    }
    assert_eq!(fake.mcp_requests().len(), before);
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[serial_test::serial]
async fn sandbox_forwarder_reaches_the_proxy_over_the_socket() {
    use crate::common::fake_oauth::{McpAnswer, SESSION_ID};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let _home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    let rig = ProxyRig::new(Some("daemon-token"), |_| {});
    let id = named_login(&rig.state.mcp_auth, &fake, "docs").await;
    fake.set_mcp_answer(McpAnswer::EventStream);
    let dir = agent_of_empires::session::get_app_dir()
        .unwrap()
        .join("plugin-mcp");
    let served = agent_of_empires::server::test_support::serve_sandbox_mcp_socket_for_test(
        rig.state.clone(),
        &dir,
    )
    .unwrap();
    let before = fake.mcp_requests().len();

    let credential = rig.credential(&rig.session, &id);
    let mut child = match tokio::process::Command::new("node")
        .arg(dir.join("forward.mjs"))
        .arg(dir.join("mcp.sock"))
        .args(["--oauth", id.as_str()])
        .env("AOE_PLUGIN_MCP_TOKEN", &credential)
        .env("AOE_PLUGIN_MCP_SESSION", &rig.session)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(child) => child,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => panic!("spawn node: {e}"),
    };
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap()).lines();
    async fn next(
        stdout: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    ) -> serde_json::Value {
        let line = tokio::time::timeout(std::time::Duration::from_secs(10), stdout.next_line())
            .await
            .expect("the forwarder answers")
            .unwrap()
            .expect("the forwarder is still running");
        serde_json::from_str(&line).unwrap()
    }

    fake.release_stream();
    stdin
        .write_all(format!("{INITIALIZE_BODY}\n").as_bytes())
        .await
        .unwrap();
    let reply = next(&mut stdout).await;
    assert_eq!(reply["id"], 1, "{reply}");
    assert!(reply.get("error").is_none(), "{reply}");
    assert_eq!(next(&mut stdout).await["method"], "done");

    fake.release_stream();
    stdin
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\n")
        .await
        .unwrap();
    assert_eq!(next(&mut stdout).await["id"], 2);
    assert_eq!(next(&mut stdout).await["method"], "done");

    let seen = fake.mcp_requests()[before..].to_vec();
    assert_eq!(seen.len(), 2, "{seen:?}");
    let token = format!("Bearer {}", stored_access_token(&id));
    for request in &seen {
        assert_eq!(request.uri, "/mcp");
        assert_eq!(request.header("authorization"), Some(token.as_str()));
        assert_eq!(request.header("x-aoe-session"), None);
        assert!(!format!("{:?}", request.headers).contains(&credential));
    }
    assert_eq!(seen[0].header("mcp-session-id"), None);
    assert_eq!(seen[1].header("mcp-session-id"), Some(SESSION_ID));
    assert_eq!(seen[1].body, r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#);

    drop(stdin);
    child.wait().await.unwrap();
    rig.state.shutdown.cancel();
    tokio::time::timeout(std::time::Duration::from_secs(10), served)
        .await
        .expect("the socket stops on shutdown")
        .unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn forwarder_holds_calls_that_arrive_while_it_reopens_a_lost_session() {
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::sync::Semaphore;

    type Seen = Arc<Mutex<Vec<(String, String, Option<String>)>>>;
    let seen: Seen = Arc::default();
    let reinit_seen = Arc::new(Semaphore::new(0));
    let reinit_release = Arc::new(Semaphore::new(0));
    let valid = Arc::new(Mutex::new("s1"));
    let initializes = Arc::new(Mutex::new(0usize));
    let announce = Arc::new((Semaphore::new(0), Semaphore::new(0)));

    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("mcp.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let server = {
        let (seen, reinit_seen, reinit_release, valid, initializes, announce) = (
            seen.clone(),
            reinit_seen.clone(),
            reinit_release.clone(),
            valid.clone(),
            initializes.clone(),
            announce.clone(),
        );
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let (seen, reinit_seen, reinit_release, valid, initializes, announce) = (
                    seen.clone(),
                    reinit_seen.clone(),
                    reinit_release.clone(),
                    valid.clone(),
                    initializes.clone(),
                    announce.clone(),
                );
                tokio::spawn(async move {
                    let mut raw = Vec::new();
                    let (head, length) = loop {
                        let mut chunk = [0u8; 4096];
                        let read = stream.read(&mut chunk).await.unwrap();
                        if read == 0 {
                            return;
                        }
                        raw.extend_from_slice(&chunk[..read]);
                        if let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            let head = String::from_utf8_lossy(&raw[..end]).to_lowercase();
                            let length = head
                                .lines()
                                .find_map(|line| line.strip_prefix("content-length: "))
                                .and_then(|value| value.trim().parse::<usize>().ok())
                                .unwrap_or(0);
                            raw.drain(..end + 4);
                            break (head, length);
                        }
                    };
                    while raw.len() < length {
                        let mut chunk = [0u8; 4096];
                        let read = stream.read(&mut chunk).await.unwrap();
                        raw.extend_from_slice(&chunk[..read]);
                    }
                    let body: serde_json::Value = serde_json::from_slice(&raw).unwrap();
                    let method = body["method"].as_str().unwrap_or_default().to_string();
                    let session = head
                        .lines()
                        .find_map(|line| line.strip_prefix("mcp-session-id: "))
                        .map(|value| value.trim().to_string());
                    seen.lock().unwrap().push((
                        method.clone(),
                        body["id"].to_string(),
                        session.clone(),
                    ));
                    let (status, extra, payload) = if method == "initialize" {
                        let nth = {
                            let mut count = initializes.lock().unwrap();
                            *count += 1;
                            *count
                        };
                        let sid = if nth == 1 {
                            "s1"
                        } else {
                            reinit_seen.add_permits(1);
                            reinit_release.acquire().await.unwrap().forget();
                            "s2"
                        };
                        let reply = serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": body["id"],
                            "result": {
                                "protocolVersion": "2025-06-18",
                                "capabilities": {},
                                "serverInfo": { "name": "fake", "version": "0" },
                            },
                        });
                        (200, format!("mcp-session-id: {sid}\r\n"), reply.to_string())
                    } else if body["id"].is_null() {
                        if method == "notifications/initialized" && session.as_deref() == Some("s2")
                        {
                            announce.0.add_permits(1);
                            announce.1.acquire().await.unwrap().forget();
                            seen.lock().unwrap().push((
                                ANNOUNCEMENT_ANSWERED.to_string(),
                                String::new(),
                                None,
                            ));
                        }
                        (202, String::new(), String::new())
                    } else {
                        let current = *valid.lock().unwrap();
                        match session.as_deref() {
                            None => (400, String::new(), String::new()),
                            Some("s1") if current == "s1" && body["id"] == 2 => {
                                *valid.lock().unwrap() = "s2";
                                (404, String::new(), String::new())
                            }
                            Some(sent) if sent == current => (
                                200,
                                String::new(),
                                serde_json::json!({
                                    "jsonrpc": "2.0",
                                    "id": body["id"],
                                    "result": {},
                                })
                                .to_string(),
                            ),
                            Some(_) => {
                                *valid.lock().unwrap() = "s2";
                                (404, String::new(), String::new())
                            }
                        }
                    };
                    let response = format!(
                        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\n{extra}content-length: {}\r\nconnection: close\r\n\r\n{payload}",
                        payload.len()
                    );
                    stream.write_all(response.as_bytes()).await.unwrap();
                    stream.shutdown().await.unwrap();
                });
            }
        })
    };

    let mut child = match tokio::process::Command::new("node")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/plugin-mcp/forward.mjs"
        ))
        .arg(&socket)
        .args(["plugin", "docs"])
        .env("AOE_PLUGIN_MCP_TOKEN", "token")
        .env("AOE_PLUGIN_MCP_SESSION", "session")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(child) => child,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => panic!("spawn node: {e}"),
    };
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap()).lines();
    async fn next(
        stdout: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    ) -> serde_json::Value {
        let line = tokio::time::timeout(std::time::Duration::from_secs(10), stdout.next_line())
            .await
            .expect("the forwarder answers")
            .unwrap()
            .expect("the forwarder is still running");
        serde_json::from_str(&line).unwrap()
    }

    stdin
        .write_all(format!("{INITIALIZE_BODY}\n").as_bytes())
        .await
        .unwrap();
    assert_eq!(next(&mut stdout).await["id"], 1);
    stdin
        .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
        .await
        .unwrap();
    stdin
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\"}\n")
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(10), reinit_seen.acquire())
        .await
        .expect("the forwarder reopens the session")
        .unwrap()
        .forget();

    const FORWARDER_MAX_QUEUED: i64 = 64;
    const ANNOUNCEMENT_ANSWERED: &str = "<announcement answered>";
    let mut burst = String::new();
    for id in 3..3 + FORWARDER_MAX_QUEUED + 2 {
        burst.push_str(&format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":\"tools/list\"}}\n"
        ));
    }
    burst.push_str("not json\n");
    stdin.write_all(burst.as_bytes()).await.unwrap();
    for id in [3 + FORWARDER_MAX_QUEUED, 4 + FORWARDER_MAX_QUEUED] {
        let refused = next(&mut stdout).await;
        assert_eq!(refused["id"], id, "{refused}");
        assert_eq!(refused["error"]["code"], -32000, "{refused}");
    }
    assert_eq!(next(&mut stdout).await["error"]["code"], -32700);
    reinit_release.add_permits(1);

    tokio::time::timeout(std::time::Duration::from_secs(10), announce.0.acquire())
        .await
        .expect("the forwarder announces the reopened session")
        .unwrap()
        .forget();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    announce.1.add_permits(1);

    let mut answered = Vec::new();
    for _ in 0..=FORWARDER_MAX_QUEUED {
        answered.push(next(&mut stdout).await);
    }
    answered.sort_by_key(|reply| reply["id"].as_i64());
    for (reply, id) in answered.iter().zip(2..) {
        assert_eq!(reply["id"], id, "{reply}");
        assert!(reply.get("error").is_none(), "{reply}");
    }

    let order: Vec<_> = seen.lock().unwrap().clone();
    let reopened = order
        .iter()
        .rposition(|(method, _, _)| method == "initialize")
        .unwrap();
    let announced = order
        .iter()
        .rposition(|(method, _, _)| method == "notifications/initialized")
        .unwrap();
    let answered_at = order
        .iter()
        .position(|(method, _, _)| method == ANNOUNCEMENT_ANSWERED)
        .unwrap();
    assert!(reopened < announced && announced < answered_at, "{order:?}");
    assert_eq!(order[announced].2.as_deref(), Some("s2"), "{order:?}");
    let calls: Vec<_> = order
        .iter()
        .enumerate()
        .filter(|(_, (method, _, _))| method == "tools/list")
        .collect();
    assert_eq!(calls.len(), 2 + FORWARDER_MAX_QUEUED as usize, "{calls:?}");
    assert_eq!(calls[0].1 .2.as_deref(), Some("s1"));
    for (position, (_, id, session)) in &calls[1..] {
        assert_eq!(session.as_deref(), Some("s2"), "call {id}");
        assert!(
            *position > answered_at,
            "call {id} ran before the announcement was answered"
        );
    }

    drop(stdin);
    child.wait().await.unwrap();
    server.abort();
}

#[cfg(target_os = "linux")]
#[derive(Clone, Debug)]
struct ScriptedRequest {
    method: String,
    id: serde_json::Value,
    session: Option<String>,
}

#[cfg(target_os = "linux")]
enum ScriptedReply {
    Initialized(&'static str),
    Result,
    Accepted,
    Status(u16),
    Hang,
    Gated(std::sync::Arc<tokio::sync::Semaphore>, Box<ScriptedReply>),
}

#[cfg(target_os = "linux")]
struct ScriptedMcp {
    _dir: tempfile::TempDir,
    socket: std::path::PathBuf,
    log: std::sync::Arc<std::sync::Mutex<Vec<ScriptedRequest>>>,
    arrivals: std::sync::Arc<tokio::sync::Semaphore>,
    server: tokio::task::JoinHandle<()>,
}

#[cfg(target_os = "linux")]
impl Drop for ScriptedMcp {
    fn drop(&mut self) {
        self.server.abort();
    }
}

#[cfg(target_os = "linux")]
impl ScriptedMcp {
    fn start(handler: impl Fn(&ScriptedRequest) -> ScriptedReply + Send + Sync + 'static) -> Self {
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("mcp.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let log: Arc<Mutex<Vec<ScriptedRequest>>> = Arc::default();
        let arrivals = Arc::new(tokio::sync::Semaphore::new(0));
        let handler = Arc::new(handler);
        let server = {
            let (log, arrivals) = (log.clone(), arrivals.clone());
            tokio::spawn(async move {
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        return;
                    };
                    let (log, arrivals, handler) = (log.clone(), arrivals.clone(), handler.clone());
                    tokio::spawn(async move {
                        let mut raw = Vec::new();
                        let (head, length) = loop {
                            let mut chunk = [0u8; 4096];
                            let read = stream.read(&mut chunk).await.unwrap_or(0);
                            if read == 0 {
                                return;
                            }
                            raw.extend_from_slice(&chunk[..read]);
                            if let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                                let head = String::from_utf8_lossy(&raw[..end]).to_lowercase();
                                let length = head
                                    .lines()
                                    .find_map(|line| line.strip_prefix("content-length: "))
                                    .and_then(|value| value.trim().parse::<usize>().ok())
                                    .unwrap_or(0);
                                raw.drain(..end + 4);
                                break (head, length);
                            }
                        };
                        while raw.len() < length {
                            let mut chunk = [0u8; 4096];
                            let read = stream.read(&mut chunk).await.unwrap_or(0);
                            if read == 0 {
                                return;
                            }
                            raw.extend_from_slice(&chunk[..read]);
                        }
                        let body: serde_json::Value = serde_json::from_slice(&raw).unwrap();
                        let request = ScriptedRequest {
                            method: body["method"].as_str().unwrap_or_default().to_string(),
                            id: body["id"].clone(),
                            session: head
                                .lines()
                                .find_map(|line| line.strip_prefix("mcp-session-id: "))
                                .map(|value| value.trim().to_string()),
                        };
                        let mut reply = handler(&request);
                        log.lock().unwrap().push(request);
                        arrivals.add_permits(1);
                        while let ScriptedReply::Gated(gate, next) = reply {
                            gate.acquire().await.unwrap().forget();
                            reply = *next;
                        }
                        let result = serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": body["id"],
                            "result": {},
                        });
                        let (status, extra, payload) = match reply {
                            ScriptedReply::Initialized(sid) => (
                                200,
                                format!("mcp-session-id: {sid}\r\n"),
                                serde_json::json!({
                                    "jsonrpc": "2.0",
                                    "id": body["id"],
                                    "result": {
                                        "protocolVersion": "2025-06-18",
                                        "capabilities": {},
                                        "serverInfo": { "name": "fake", "version": "0" },
                                    },
                                })
                                .to_string(),
                            ),
                            ScriptedReply::Result => (200, String::new(), result.to_string()),
                            ScriptedReply::Accepted => (202, String::new(), String::new()),
                            ScriptedReply::Status(status) => (status, String::new(), String::new()),
                            ScriptedReply::Hang => std::future::pending().await,
                            ScriptedReply::Gated(..) => unreachable!(),
                        };
                        let response = format!(
                            "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\n{extra}content-length: {}\r\nconnection: close\r\n\r\n{payload}",
                            payload.len()
                        );
                        let _ = stream.write_all(response.as_bytes()).await;
                        let _ = stream.shutdown().await;
                    });
                }
            })
        };
        Self {
            _dir: dir,
            socket,
            log,
            arrivals,
            server,
        }
    }

    async fn arrived(&self, count: u32) {
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            self.arrivals.acquire_many(count),
        )
        .await
        .expect("the upstream receives the requests")
        .unwrap()
        .forget();
    }

    fn requests(&self) -> Vec<ScriptedRequest> {
        self.log.lock().unwrap().clone()
    }
}

#[cfg(target_os = "linux")]
struct ScriptedForwarder {
    child: tokio::process::Child,
    stdin: tokio::process::ChildStdin,
    stdout: tokio::io::Lines<tokio::io::BufReader<tokio::process::ChildStdout>>,
}

#[cfg(target_os = "linux")]
impl ScriptedForwarder {
    fn spawn(socket: &std::path::Path) -> Option<Self> {
        let mut child = match tokio::process::Command::new("node")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/assets/plugin-mcp/forward.mjs"
            ))
            .arg(socket)
            .args(["plugin", "docs"])
            .env("AOE_PLUGIN_MCP_TOKEN", "token")
            .env("AOE_PLUGIN_MCP_SESSION", "session")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
        {
            Ok(child) => child,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(e) => panic!("spawn node: {e}"),
        };
        let stdin = child.stdin.take().unwrap();
        let stdout = tokio::io::BufReader::new(child.stdout.take().unwrap());
        Some(Self {
            child,
            stdin,
            stdout: tokio::io::AsyncBufReadExt::lines(stdout),
        })
    }

    async fn send(&mut self, line: &str) {
        use tokio::io::AsyncWriteExt;
        self.stdin
            .write_all(format!("{line}\n").as_bytes())
            .await
            .unwrap();
    }

    async fn call(&mut self, id: u64, method: &str) {
        self.send(&format!(
            r#"{{"jsonrpc":"2.0","id":{id},"method":"{method}"}}"#
        ))
        .await;
    }

    async fn next(&mut self, seconds: u64) -> serde_json::Value {
        let line = tokio::time::timeout(
            std::time::Duration::from_secs(seconds),
            self.stdout.next_line(),
        )
        .await
        .expect("the forwarder answers")
        .unwrap()
        .expect("the forwarder is still running");
        serde_json::from_str(&line).unwrap()
    }

    async fn finish(self) {
        let Self {
            mut child, stdin, ..
        } = self;
        drop(stdin);
        child.wait().await.unwrap();
    }
}

#[cfg(target_os = "linux")]
fn scripted_upstream_that_expires_its_session() -> (
    std::sync::Arc<std::sync::Mutex<&'static str>>,
    std::sync::Arc<std::sync::Mutex<usize>>,
) {
    (
        std::sync::Arc::new(std::sync::Mutex::new("s1")),
        std::sync::Arc::new(std::sync::Mutex::new(0)),
    )
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn forwarder_keeps_queued_calls_back_until_the_reopened_session_is_ready() {
    use std::sync::Arc;
    use tokio::sync::Semaphore;

    let (valid, initializes) = scripted_upstream_that_expires_its_session();
    let call_gate = Arc::new(Semaphore::new(0));
    let init_gate = Arc::new(Semaphore::new(0));
    let upstream = ScriptedMcp::start({
        let (valid, initializes, call_gate, init_gate) = (
            valid.clone(),
            initializes.clone(),
            call_gate.clone(),
            init_gate.clone(),
        );
        move |request| match request.method.as_str() {
            "initialize" => {
                let mut count = initializes.lock().unwrap();
                *count += 1;
                if *count == 1 {
                    ScriptedReply::Initialized("s1")
                } else {
                    ScriptedReply::Gated(
                        init_gate.clone(),
                        Box::new(ScriptedReply::Initialized("s2")),
                    )
                }
            }
            "notifications/initialized" => ScriptedReply::Accepted,
            "ping" if request.session.as_deref() == Some("s1") => {
                *valid.lock().unwrap() = "s2";
                ScriptedReply::Status(404)
            }
            _ => match request.session.as_deref() {
                None => ScriptedReply::Status(400),
                Some("s1") => {
                    ScriptedReply::Gated(call_gate.clone(), Box::new(ScriptedReply::Result))
                }
                Some(sent) if sent == *valid.lock().unwrap() => ScriptedReply::Result,
                Some(_) => ScriptedReply::Status(404),
            },
        }
    });
    let Some(mut forwarder) = ScriptedForwarder::spawn(&upstream.socket) else {
        return;
    };

    forwarder.send(INITIALIZE_BODY).await;
    assert_eq!(forwarder.next(10).await["id"], 1);
    forwarder
        .send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
        .await;
    for id in 10..30 {
        forwarder.call(id, "tools/call").await;
    }
    upstream.arrived(1 + 1 + 16).await;

    forwarder.call(2, "ping").await;
    upstream.arrived(1 + 1).await;

    call_gate.add_permits(16);
    for _ in 0..16 {
        let reply = forwarder.next(10).await;
        assert!(reply.get("error").is_none(), "{reply}");
        assert!((10..26).contains(&reply["id"].as_i64().unwrap()), "{reply}");
    }
    init_gate.add_permits(1);
    let mut rest = Vec::new();
    for _ in 0..5 {
        rest.push(forwarder.next(10).await);
    }
    for reply in &rest {
        assert!(reply.get("error").is_none(), "{reply}");
    }
    let mut ids: Vec<_> = rest
        .iter()
        .map(|reply| reply["id"].as_i64().unwrap())
        .collect();
    ids.sort_unstable();
    assert_eq!(ids, [2, 26, 27, 28, 29]);

    let seen = upstream.requests();
    let reopened = seen
        .iter()
        .rposition(|request| request.method == "notifications/initialized")
        .unwrap();
    assert!(seen[..reopened]
        .iter()
        .any(|request| request.method == "initialize"));
    let queued: Vec<_> = seen
        .iter()
        .enumerate()
        .filter(|(_, request)| (26..30).contains(&request.id.as_i64().unwrap_or_default()))
        .collect();
    assert_eq!(queued.len(), 4, "{seen:?}");
    for (position, request) in queued {
        assert_eq!(request.session.as_deref(), Some("s2"), "{request:?}");
        assert!(
            position > reopened,
            "{request:?} arrived before initialized"
        );
    }
    forwarder.finish().await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn forwarder_recovers_on_a_later_call_after_a_failed_reopen() {
    let (valid, initializes) = scripted_upstream_that_expires_its_session();
    let upstream = ScriptedMcp::start({
        let (valid, initializes) = (valid.clone(), initializes.clone());
        move |request| match request.method.as_str() {
            "initialize" => {
                let mut count = initializes.lock().unwrap();
                *count += 1;
                match *count {
                    1 => ScriptedReply::Initialized("s1"),
                    2 => ScriptedReply::Status(503),
                    _ => ScriptedReply::Initialized("s2"),
                }
            }
            "notifications/initialized" => ScriptedReply::Accepted,
            _ => match request.session.as_deref() {
                None => ScriptedReply::Status(400),
                Some("s1") if request.id == 2 => {
                    *valid.lock().unwrap() = "s2";
                    ScriptedReply::Status(404)
                }
                Some(sent) if sent == *valid.lock().unwrap() => ScriptedReply::Result,
                Some(_) => ScriptedReply::Status(404),
            },
        }
    });
    let Some(mut forwarder) = ScriptedForwarder::spawn(&upstream.socket) else {
        return;
    };

    forwarder.send(INITIALIZE_BODY).await;
    assert_eq!(forwarder.next(10).await["id"], 1);
    forwarder
        .send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
        .await;
    forwarder.call(2, "tools/list").await;
    let failed = forwarder.next(10).await;
    assert_eq!(failed["id"], 2);
    assert_eq!(failed["error"]["code"], -32603, "{failed}");

    forwarder.call(3, "tools/list").await;
    let recovered = forwarder.next(10).await;
    assert_eq!(recovered["id"], 3);
    assert!(recovered.get("error").is_none(), "{recovered}");

    let third: Vec<_> = upstream
        .requests()
        .into_iter()
        .filter(|request| request.id == 3)
        .collect();
    assert_eq!(third.len(), 2, "{third:?}");
    assert_eq!(third[0].session.as_deref(), Some("s1"));
    assert_eq!(third[1].session.as_deref(), Some("s2"));
    forwarder.finish().await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn forwarder_bounds_what_it_holds_while_a_reopen_never_answers() {
    let (valid, initializes) = scripted_upstream_that_expires_its_session();
    let upstream = ScriptedMcp::start({
        let (valid, initializes) = (valid.clone(), initializes.clone());
        move |request| match request.method.as_str() {
            "initialize" => {
                let mut count = initializes.lock().unwrap();
                *count += 1;
                match *count {
                    1 => ScriptedReply::Initialized("s1"),
                    2 => ScriptedReply::Hang,
                    _ => ScriptedReply::Initialized("s2"),
                }
            }
            "notifications/initialized" => ScriptedReply::Accepted,
            _ => match request.session.as_deref() {
                None => ScriptedReply::Status(400),
                Some("s1") if request.id == 2 => {
                    *valid.lock().unwrap() = "s2";
                    ScriptedReply::Status(404)
                }
                Some(sent) if sent == *valid.lock().unwrap() => ScriptedReply::Result,
                Some(_) => ScriptedReply::Status(404),
            },
        }
    });
    let Some(mut forwarder) = ScriptedForwarder::spawn(&upstream.socket) else {
        return;
    };

    forwarder.send(INITIALIZE_BODY).await;
    assert_eq!(forwarder.next(10).await["id"], 1);
    forwarder
        .send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
        .await;
    forwarder.call(2, "tools/list").await;
    upstream.arrived(1 + 1 + 1 + 1).await;

    forwarder.call(500, "ping").await;
    for id in 100..169 {
        forwarder.call(id, "tools/list").await;
    }
    let mut refused = Vec::new();
    for _ in 0..6 {
        refused.push(forwarder.next(5).await);
    }
    for reply in &refused {
        assert_eq!(reply["error"]["code"], -32000, "{reply}");
    }

    let mut rest = Vec::new();
    for _ in 0..65 {
        rest.push(forwarder.next(30).await);
    }
    let failed = rest
        .iter()
        .find(|reply| reply["id"] == 2)
        .expect("the call that lost its session is answered");
    assert_eq!(failed["error"]["code"], -32603, "{failed}");
    let answered: Vec<_> = rest.iter().filter(|reply| reply["id"] != 2).collect();
    assert_eq!(answered.len(), 64);
    for reply in answered {
        assert!(reply.get("error").is_none(), "{reply}");
    }
    forwarder.finish().await;
}

#[derive(Clone, Copy, Debug)]
enum DaemonAuth {
    None,
    Token,
    Passphrase,
    PassphraseProxiedHttpsOrigin,
    Remote,
}

const CALLBACK_DAEMON_TOKEN: &str = "daemon-token";
const CALLBACK_BINDING: [u8; 32] = [0xAB; 32];
const CALLBACK_BROWSER: &str = "198.51.100.7";

struct CallbackRig {
    app: axum::Router,
    state: Arc<agent_of_empires::server::AppState>,
    auth: DaemonAuth,
    session: Option<String>,
}

impl CallbackRig {
    async fn new(auth: DaemonAuth) -> Self {
        use agent_of_empires::server::test_support::{
            build_router_for_test, build_test_app_state_with_policy_configured,
        };
        let passphrase = matches!(
            auth,
            DaemonAuth::Passphrase | DaemonAuth::PassphraseProxiedHttpsOrigin | DaemonAuth::Remote
        );
        let login = Arc::new(agent_of_empires::server::login::LoginManager::new(
            passphrase.then_some("pw"),
        ));
        let session = if passphrase {
            let session = login
                .create_session(&CALLBACK_BINDING, "127.0.0.1", "test-agent")
                .await;
            assert!(login.elevate_session(&session).await);
            Some(session)
        } else {
            None
        };
        let token = matches!(auth, DaemonAuth::Token).then(|| CALLBACK_DAEMON_TOKEN.to_string());
        let state = build_test_app_state_with_policy_configured(
            Vec::new(),
            vec!["127.0.0.1".to_string(), "aoe.example.test".to_string()],
            vec!["https://aoe.example.test".to_string()],
            token,
            |state| {
                state.login_manager = login;
                state.mcp_callback_base = Some("https://aoe.example.test".to_string());
                if matches!(
                    auth,
                    DaemonAuth::PassphraseProxiedHttpsOrigin | DaemonAuth::Remote
                ) {
                    state.behind_tunnel = true;
                }
                if matches!(auth, DaemonAuth::Remote) {
                    state.trust_cf_header = true;
                }
            },
        );
        Self {
            app: build_router_for_test(state.clone()),
            state,
            auth,
            session,
        }
    }

    fn proxied(&self) -> bool {
        matches!(
            self.auth,
            DaemonAuth::PassphraseProxiedHttpsOrigin | DaemonAuth::Remote
        )
    }

    async fn guesses(&self) -> u32 {
        let browser = if self.proxied() {
            CALLBACK_BROWSER
        } else {
            "127.0.0.1"
        };
        agent_of_empires::server::test_support::token_auth_failures_for_test(
            &self.state,
            browser.parse().unwrap(),
        )
        .await
    }

    async fn start(&self) -> (String, reqwest::Url) {
        let started = self
            .authed(
                axum::http::Method::POST,
                "/api/mcp/auth/start",
                Some(serde_json::json!({ "server": "docs" })),
            )
            .await;
        assert_eq!(
            started.json()["redirect_mode"],
            "daemon",
            "{}",
            started.body
        );
        let attempt_id = started.json()["attempt_id"].as_str().unwrap().to_string();
        (
            attempt_id,
            follow(&started.json()["authorization_url"]).await,
        )
    }

    fn signed(
        &self,
        mut request: axum::http::Request<axum::body::Body>,
    ) -> axum::http::Request<axum::body::Body> {
        use base64::Engine;
        if matches!(self.auth, DaemonAuth::Token) {
            request.headers_mut().insert(
                "authorization",
                format!("Bearer {CALLBACK_DAEMON_TOKEN}").parse().unwrap(),
            );
        }
        if let Some(session) = &self.session {
            request
                .headers_mut()
                .insert("cookie", format!("aoe_session={session}").parse().unwrap());
            request.headers_mut().insert(
                "x-aoe-device-binding",
                base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .encode(CALLBACK_BINDING)
                    .parse()
                    .unwrap(),
            );
        }
        request
    }

    async fn authed(
        &self,
        method: axum::http::Method,
        uri: &str,
        body: Option<serde_json::Value>,
    ) -> Reply {
        send(
            &self.app,
            self.signed(request(method, uri, "127.0.0.1", body)),
        )
        .await
    }

    async fn anonymous(&self, uri: &str) -> Reply {
        let mut browser = request(axum::http::Method::GET, uri, "aoe.example.test", None);
        browser.headers_mut().remove("content-type");
        browser
            .headers_mut()
            .insert("sec-fetch-site", "cross-site".parse().unwrap());
        if self.proxied() {
            for (name, value) in [
                ("x-forwarded-for", CALLBACK_BROWSER),
                ("x-forwarded-proto", "https"),
                ("cf-connecting-ip", CALLBACK_BROWSER),
            ] {
                browser.headers_mut().insert(name, value.parse().unwrap());
            }
        }
        send(&self.app, browser).await
    }

    async fn status(&self, attempt_id: &str) -> serde_json::Value {
        let reply = self
            .authed(
                axum::http::Method::GET,
                &format!("/api/mcp/auth/attempts/{attempt_id}"),
                None,
            )
            .await;
        assert_eq!(reply.status, axum::http::StatusCode::OK, "{}", reply.body);
        reply.json()
    }
}

fn assert_hardened(reply: &Reply) {
    for wanted in [
        "cache-control: no-store",
        "referrer-policy: no-referrer",
        "x-frame-options: deny",
    ] {
        assert!(
            reply.headers.iter().any(|h| h.eq_ignore_ascii_case(wanted)),
            "{wanted}: {:?}",
            reply.headers
        );
    }
    let csp = reply
        .headers
        .iter()
        .find(|h| h.starts_with("content-security-policy: "))
        .unwrap_or_else(|| panic!("no CSP: {:?}", reply.headers));
    assert!(csp.contains("default-src 'none'"), "{csp}");
    assert!(csp.contains("frame-ancestors 'none'"), "{csp}");
    assert!(!csp.contains("script-src"), "{csp}");
}

#[tokio::test]
#[serial_test::serial]
async fn callback_completes_without_credentials_in_every_auth_mode() {
    for auth in [
        DaemonAuth::None,
        DaemonAuth::Token,
        DaemonAuth::Passphrase,
        DaemonAuth::PassphraseProxiedHttpsOrigin,
        DaemonAuth::Remote,
    ] {
        let _home = crate::common::setup_temp_home();
        let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
        serve_docs(&fake);
        let rig = CallbackRig::new(auth).await;

        let started = rig
            .authed(
                axum::http::Method::POST,
                "/api/mcp/auth/start",
                Some(serde_json::json!({ "server": "docs" })),
            )
            .await;
        assert_eq!(
            started.status,
            axum::http::StatusCode::OK,
            "{auth:?}: {}",
            started.body
        );
        assert_eq!(started.json()["redirect_mode"], "daemon", "{auth:?}");
        let attempt_id = started.json()["attempt_id"].as_str().unwrap().to_string();
        assert_eq!(
            rig.status(&attempt_id).await["status"],
            "pending",
            "{auth:?}"
        );
        let location = follow(&started.json()["authorization_url"]).await;

        let landed = rig.anonymous(&callback_uri(&location)).await;
        assert_eq!(
            landed.status,
            axum::http::StatusCode::OK,
            "{auth:?}: {}",
            landed.body
        );
        assert_echoes_nothing(&landed, &location, &fake);
        assert_hardened(&landed);
        let status = rig.status(&attempt_id).await;
        assert_eq!(status["status"], "logged_in", "{auth:?}: {status}");
        assert_eq!(status["verified"], true, "{auth:?}");
        for secret in fake.issued_secrets() {
            assert!(!status.to_string().contains(&secret), "{auth:?}");
        }
        assert!(stored_login(&docs_id(&fake)).is_some(), "{auth:?}");

        let replayed = rig.anonymous(&callback_uri(&location)).await;
        assert_eq!(
            replayed.status,
            axum::http::StatusCode::OK,
            "{auth:?}: a reload shows the outcome again: {}",
            replayed.body
        );
        assert_eq!(rig.guesses().await, 0, "{auth:?}: a reload is no guess");
        assert_echoes_nothing(&replayed, &location, &fake);
        assert_eq!(
            rig.status(&attempt_id).await["status"],
            "logged_in",
            "{auth:?}"
        );
        assert_eq!(fake.authorized_initializes(), 1, "{auth:?}");

        let (refused_id, refused) = rig.start().await;
        let denied = rig
            .anonymous(&format!(
                "/api/mcp/auth/callback?error=access_denied&state={}",
                query_param(&refused, "state")
            ))
            .await;
        assert_ne!(
            denied.status,
            axum::http::StatusCode::OK,
            "{auth:?}: {}",
            denied.body
        );
        assert!(!denied.body.contains("MCP login complete"), "{auth:?}");
        assert_eq!(rig.guesses().await, 0, "{auth:?}: a refusal is no guess");
        assert_eq!(
            rig.status(&refused_id).await["status"],
            "failed",
            "{auth:?}"
        );
        assert_eq!(
            rig.guesses().await,
            0,
            "{auth:?}: known states never spend the budget"
        );

        let (pending_id, pending) = rig.start().await;
        let code = query_param(&pending, "code");
        for bogus in [
            format!("/api/mcp/auth/callback?code={code}&state=bogus-state"),
            "/api/mcp/auth/callback?error=access_denied&state=bogus-state".to_string(),
            "/api/mcp/auth/callback".to_string(),
        ] {
            let reply = rig.anonymous(&bogus).await;
            assert!(
                reply.status.is_client_error(),
                "{auth:?} {bogus}: {}",
                reply.body
            );
            assert_echoes_nothing(&reply, &pending, &fake);
            assert_hardened(&reply);
        }
        assert!(
            rig.guesses().await >= 1,
            "{auth:?}: bad states spend the budget"
        );
        assert_eq!(
            rig.status(&pending_id).await["status"],
            "pending",
            "{auth:?}"
        );
        assert_eq!(fake.authorized_initializes(), 1, "{auth:?}");
    }
}

#[tokio::test]
#[serial_test::serial]
async fn a_late_consent_after_cancel_stores_nothing() {
    let _home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    serve_docs(&fake);
    let rig = CallbackRig::new(DaemonAuth::Token).await;
    let (attempt_id, location) = rig.start().await;
    let path = format!("/api/mcp/auth/attempts/{attempt_id}");
    let cancelled = rig.authed(axum::http::Method::DELETE, &path, None).await;
    assert_eq!(
        cancelled.status,
        axum::http::StatusCode::NO_CONTENT,
        "{}",
        cancelled.body
    );
    assert_eq!(rig.status(&attempt_id).await["status"], "cancelled");
    let again = rig.authed(axum::http::Method::DELETE, &path, None).await;
    assert_eq!(
        again.refusal(),
        (
            axum::http::StatusCode::NOT_FOUND,
            Some("mcp_login_not_found")
        )
    );
    let late = rig.anonymous(&callback_uri(&location)).await;
    assert!(late.status.is_client_error(), "{}", late.body);
    assert_echoes_nothing(&late, &location, &fake);
    assert!(stored_login(&docs_id(&fake)).is_none());
    assert_eq!(fake.authorized_initializes(), 0);
    assert_eq!(rig.guesses().await, 0);

    let anonymous = send(
        &rig.app,
        request(axum::http::Method::DELETE, &path, "aoe.example.test", None),
    )
    .await;
    assert_eq!(anonymous.status, axum::http::StatusCode::UNAUTHORIZED);
}

#[tokio::test]
#[serial_test::serial]
async fn a_loopback_callback_is_only_offered_to_a_loopback_caller() {
    use agent_of_empires::server::test_support::{
        build_router_for_test, build_test_app_state_with_policy_configured,
    };
    let _home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    serve_docs(&fake);
    let app = build_router_for_test(build_test_app_state_with_policy_configured(
        Vec::new(),
        vec!["127.0.0.1".to_string(), "192.0.2.4".to_string()],
        Vec::new(),
        Some(CALLBACK_DAEMON_TOKEN.to_string()),
        |state| {
            state.mcp_callback_base = Some("http://127.0.0.1:8080".to_string());
            state.allow_plaintext_remote = true;
        },
    ));
    for (caller, expected) in [
        ("127.0.0.1:5000", "daemon"),
        ("[::1]:5000", "daemon"),
        ("192.0.2.9:5000", "paste"),
    ] {
        let mut start = request(
            axum::http::Method::POST,
            "/api/mcp/auth/start",
            "192.0.2.4",
            Some(serde_json::json!({ "server": "docs" })),
        );
        start.extensions_mut().insert(axum::extract::ConnectInfo(
            caller.parse::<std::net::SocketAddr>().unwrap(),
        ));
        start.headers_mut().insert(
            "authorization",
            format!("Bearer {CALLBACK_DAEMON_TOKEN}").parse().unwrap(),
        );
        let reply = send(&app, start).await;
        assert_eq!(
            reply.status,
            axum::http::StatusCode::OK,
            "{caller}: {}",
            reply.body
        );
        assert_eq!(reply.json()["redirect_mode"], expected, "{caller}");
    }
}

#[tokio::test]
#[serial_test::serial]
async fn no_other_mcp_route_answers_without_credentials() {
    for auth in [
        DaemonAuth::Token,
        DaemonAuth::Passphrase,
        DaemonAuth::PassphraseProxiedHttpsOrigin,
        DaemonAuth::Remote,
    ] {
        let _home = crate::common::setup_temp_home();
        let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
        serve_docs(&fake);
        let rig = CallbackRig::new(auth).await;
        let mut routes = every_route();
        routes.retain(|(method, uri, _)| {
            !(method == axum::http::Method::GET && uri.starts_with("/api/mcp/auth/callback?"))
        });
        routes.extend([
            (
                axum::http::Method::GET,
                format!("/api/mcp/auth/attempts/{}", "a".repeat(43)),
                None,
            ),
            (
                axum::http::Method::POST,
                "/api/mcp/auth/callback?code=c&state=s".to_string(),
                None,
            ),
            (
                axum::http::Method::GET,
                "/api/mcp/auth/callback/?code=c&state=s".to_string(),
                None,
            ),
            (
                axum::http::Method::GET,
                "/api/mcp/servers".to_string(),
                None,
            ),
            (
                axum::http::Method::GET,
                "/api/mcp/toggles".to_string(),
                None,
            ),
        ]);
        for (method, uri, body) in routes {
            let mut anonymous = request(method.clone(), &uri, "aoe.example.test", body);
            anonymous
                .headers_mut()
                .insert("sec-fetch-site", "cross-site".parse().unwrap());
            let reply = send(&rig.app, anonymous).await;
            assert!(
                matches!(
                    reply.status,
                    axum::http::StatusCode::UNAUTHORIZED
                        | axum::http::StatusCode::FORBIDDEN
                        | axum::http::StatusCode::TEMPORARY_REDIRECT
                        | axum::http::StatusCode::METHOD_NOT_ALLOWED
                ) && !reply.body.contains("\"logins\""),
                "{auth:?} {method} {uri}: {} {}",
                reply.status,
                reply.body
            );
        }
        assert!(stored_login(&docs_id(&fake)).is_none(), "{auth:?}");

        let (attempt_id, location) = rig.start().await;
        let query = location.query().unwrap();
        for (method, uri) in [
            (
                axum::http::Method::HEAD,
                format!("/api/mcp/auth/callback?{query}"),
            ),
            (
                axum::http::Method::POST,
                format!("/api/mcp/auth/callback?{query}"),
            ),
            (
                axum::http::Method::GET,
                format!("/API/mcp/auth/callback?{query}"),
            ),
            (
                axum::http::Method::GET,
                format!("/api/MCP/auth/callback?{query}"),
            ),
            (
                axum::http::Method::GET,
                format!("//api/mcp/auth/callback?{query}"),
            ),
            (
                axum::http::Method::GET,
                format!("/api//mcp/auth/callback?{query}"),
            ),
            (
                axum::http::Method::GET,
                format!("/api/mcp/auth/callback/?{query}"),
            ),
            (
                axum::http::Method::GET,
                format!("/api/mcp/auth/./callback?{query}"),
            ),
        ] {
            let mut anonymous = request(method.clone(), &uri, "aoe.example.test", None);
            anonymous
                .headers_mut()
                .insert("sec-fetch-site", "cross-site".parse().unwrap());
            let reply = send(&rig.app, anonymous).await;
            assert!(
                !reply.body.contains("MCP login complete"),
                "{auth:?} {method} {uri}: {} {}",
                reply.status,
                reply.body
            );
            assert_eq!(
                rig.status(&attempt_id).await["status"],
                "pending",
                "{auth:?} {method} {uri}"
            );
        }
        assert!(stored_login(&docs_id(&fake)).is_none(), "{auth:?}");
        let landed = rig.anonymous(&callback_uri(&location)).await;
        assert_eq!(
            landed.status,
            axum::http::StatusCode::OK,
            "{auth:?}: control"
        );
    }
}

#[tokio::test]
#[serial_test::serial]
async fn callback_never_completes_a_paste_attempt_without_credentials() {
    let _home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    serve_docs(&fake);
    let rig = CallbackRig::new(DaemonAuth::Token).await;
    let started = rig
        .authed(
            axum::http::Method::POST,
            "/api/mcp/auth/start",
            Some(serde_json::json!({ "server": "docs", "redirect_mode": "paste" })),
        )
        .await;
    assert_eq!(started.json()["redirect_mode"], "paste");
    let attempt_id = started.json()["attempt_id"].as_str().unwrap().to_string();
    let location = follow(&started.json()["authorization_url"]).await;
    let landed = rig
        .anonymous(&format!(
            "/api/mcp/auth/callback?{}",
            location.query().unwrap()
        ))
        .await;
    assert_eq!(
        landed.status,
        axum::http::StatusCode::NOT_FOUND,
        "{}",
        landed.body
    );
    assert_echoes_nothing(&landed, &location, &fake);
    assert_eq!(rig.status(&attempt_id).await["status"], "pending");
    assert!(stored_login(&docs_id(&fake)).is_none());

    let pasted = rig
        .authed(
            axum::http::Method::POST,
            "/api/mcp/auth/complete",
            Some(
                serde_json::json!({ "attempt_id": attempt_id, "redirect_url": location.as_str() }),
            ),
        )
        .await;
    assert_eq!(pasted.status, axum::http::StatusCode::OK, "{}", pasted.body);
    assert!(stored_login(&docs_id(&fake)).is_some());
}

#[tokio::test]
#[serial_test::serial]
async fn attempt_status_is_unknown_for_a_foreign_id_and_never_carries_secrets() {
    let _home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    serve_docs(&fake);
    let rig = CallbackRig::new(DaemonAuth::Token).await;
    let reply = rig
        .authed(
            axum::http::Method::GET,
            "/api/mcp/auth/attempts/not-an-attempt",
            None,
        )
        .await;
    assert_eq!(
        reply.refusal(),
        (
            axum::http::StatusCode::NOT_FOUND,
            Some("mcp_login_not_found")
        )
    );
    let started = rig
        .authed(
            axum::http::Method::POST,
            "/api/mcp/auth/start",
            Some(serde_json::json!({ "server": "docs" })),
        )
        .await;
    let attempt_id = started.json()["attempt_id"].as_str().unwrap().to_string();
    let status = rig.status(&attempt_id).await;
    assert_eq!(status, serde_json::json!({ "status": "pending" }));
}

#[tokio::test]
async fn attempt_status_follows_expiry_refusal_and_completion() {
    use agent_of_empires::server::mcp_auth::AttemptStatus;
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    let m = Manager::new();
    let base = || RedirectMode::Daemon {
        base_url: "https://aoe.example.test".to_string(),
    };

    let stale = m
        .manager
        .start(auth_key(&fake), &fake.resource(), base())
        .await
        .unwrap();
    assert_eq!(
        m.manager.attempt_status(&stale.attempt_id),
        Some(AttemptStatus::Pending)
    );
    m.advance(10 * 60 + 1);
    assert_eq!(
        m.manager.attempt_status(&stale.attempt_id),
        Some(AttemptStatus::Expired)
    );
    let location = follow_authorization(&stale).await;
    let error = m
        .manager
        .complete_by_state(
            &query_param(&location, "state"),
            Some(query_param(&location, "code")),
            None,
        )
        .await
        .unwrap_err();
    assert!(matches!(error, LoginError::Expired), "{error:?}");
    assert!(m.store().get(&auth_key(&fake).id()).unwrap().is_none());

    let refused = m
        .manager
        .start(auth_key(&fake), &fake.resource(), base())
        .await
        .unwrap();
    let location = follow_authorization(&refused).await;
    let error = m
        .manager
        .complete_by_state(&query_param(&location, "state"), None, None)
        .await
        .unwrap_err();
    assert!(matches!(error, LoginError::Denied), "{error:?}");
    assert_eq!(
        m.manager.attempt_status(&refused.attempt_id),
        Some(AttemptStatus::Failed)
    );

    let good = m
        .manager
        .start(auth_key(&fake), &fake.resource(), base())
        .await
        .unwrap();
    let location = follow_authorization(&good).await;
    m.manager
        .complete_by_state(
            &query_param(&location, "state"),
            Some(query_param(&location, "code")),
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        m.manager.attempt_status(&good.attempt_id),
        Some(AttemptStatus::LoggedIn { verified: true })
    );
    m.advance(10 * 60 + 1);
    assert_eq!(m.manager.attempt_status(&good.attempt_id), None);

    let swept = m
        .manager
        .start(auth_key(&fake), &fake.resource(), base())
        .await
        .unwrap();
    m.advance(10 * 60 + 1);
    let mut newer = vec![m
        .manager
        .start(auth_key(&fake), &fake.resource(), base())
        .await
        .unwrap()];
    assert_eq!(
        m.manager.attempt_status(&swept.attempt_id),
        Some(AttemptStatus::Expired),
        "dropped by a later start"
    );
    for _ in 0..16 {
        newer.push(
            m.manager
                .start(auth_key(&fake), &fake.resource(), base())
                .await
                .unwrap(),
        );
    }
    assert_eq!(
        m.manager.attempt_status(&newer[0].attempt_id),
        Some(AttemptStatus::Expired),
        "evicted by later starts"
    );

    let cancelled = m
        .manager
        .start(auth_key(&fake), &fake.resource(), base())
        .await
        .unwrap();
    m.manager.cancel(&cancelled.attempt_id).unwrap();
    assert_eq!(
        m.manager.attempt_status(&cancelled.attempt_id),
        Some(AttemptStatus::Cancelled)
    );
    assert!(m.manager.cancel(&cancelled.attempt_id).is_err());
}

#[tokio::test]
#[serial_test::serial]
async fn cli_login_waits_for_the_daemon_callback_without_a_paste() {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt};
    let home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    serve_docs(&fake);
    let address = serve_cli_daemon_configured(false, true).await;
    let mut child = cli_command(&home, address, &["mcp", "login", "docs"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("the aoe binary runs");
    let mut stdout = tokio::io::BufReader::new(child.stdout.take().unwrap());
    let mut printed = String::new();
    let authorization = loop {
        let mut line = String::new();
        assert_ne!(stdout.read_line(&mut line).await.unwrap(), 0, "{printed}");
        printed.push_str(&line);
        if line.trim_start().starts_with("http") {
            break line.trim().to_string();
        }
    };
    assert!(printed.contains("Ctrl+C"), "{printed}");
    let location = follow(&serde_json::json!(authorization)).await;
    assert_eq!(
        location.as_str().split('?').next(),
        Some(format!("http://{address}/api/mcp/auth/callback").as_str())
    );
    let landed = reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .get(location.as_str())
        .send()
        .await
        .unwrap();
    assert_eq!(landed.status(), reqwest::StatusCode::OK);

    let status = tokio::time::timeout(std::time::Duration::from_secs(30), child.wait())
        .await
        .expect("the CLI notices the callback")
        .unwrap();
    let mut rest = String::new();
    stdout.read_to_string(&mut rest).await.unwrap();
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .await
        .unwrap();
    assert_eq!(status.code(), Some(0), "{printed}{rest} {stderr}");
    assert!(
        rest.contains("Logged in. Running sessions need a respawn."),
        "{rest}"
    );
    assert!(!stderr.contains("Paste"), "{stderr}");
    assert!(stored_login(&docs_id(&fake)).unwrap().token.is_some());
}

#[tokio::test]
#[serial_test::serial]
async fn cli_login_paste_flag_asks_for_the_address_although_a_callback_exists() {
    let home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    serve_docs(&fake);
    let address = serve_cli_daemon_configured(false, true).await;
    let login = login_with_paste(
        &home,
        address,
        &["mcp", "login", "docs", "--paste"],
        |location| {
            assert_eq!(location.host_str(), Some("127.0.0.1"));
            assert_eq!(location.port(), Some(1));
            location.to_string()
        },
    )
    .await;
    assert_eq!(login.output.exit, 0, "{}", login.output.stderr);
    assert!(stored_login(&docs_id(&fake)).unwrap().token.is_some());
}

async fn listed(app: &axum::Router, query: &str) -> serde_json::Value {
    let reply = call(
        app,
        axum::http::Method::GET,
        &format!("/api/mcp/servers{query}"),
        None,
    )
    .await;
    assert_eq!(reply.status, axum::http::StatusCode::OK, "{}", reply.body);
    reply.json()
}

fn row<'a>(listing: &'a serde_json::Value, section: &str, name: &str) -> &'a serde_json::Value {
    listing[section]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == name)
        .unwrap_or_else(|| panic!("{name} missing from {section}: {listing}"))
}

async fn closed_port_url() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    drop(listener);
    url
}

#[tokio::test]
#[serial_test::serial]
async fn the_server_list_says_which_servers_need_a_login() {
    let _home = crate::common::setup_temp_home();
    let protected = FakeOAuth::start(FakeOAuthOptions::default()).await;
    let open = FakeOAuth::start(FakeOAuthOptions {
        challenge: Challenge::Unprotected,
        ..FakeOAuthOptions::default()
    })
    .await;
    let bare = FakeOAuth::start(FakeOAuthOptions {
        challenge: Challenge::Bare,
        resource_metadata: Document::Absent,
        ..FakeOAuthOptions::default()
    })
    .await;
    write_global_servers(serde_json::json!({
        "protected": { "type": "http", "url": protected.resource() },
        "open": { "type": "http", "url": open.resource() },
        "bare": { "type": "http", "url": bare.resource() },
        "gone": { "type": "http", "url": closed_port_url().await },
        "static": {
            "type": "http",
            "url": protected.resource(),
            "headers": { "Authorization": "Bearer fixed" },
        },
        "local": { "command": "local-mcp" },
    }));
    let app = default_app();
    let unchecked = listed(&app, "").await;
    for name in ["protected", "open", "bare", "gone"] {
        let server = row(&unchecked, "effective", name);
        assert_eq!(server["loginSupport"], "unknown", "{name}: {server}");
        assert_eq!(
            server["loginSupportReason"], "not_checked",
            "{name}: {server}"
        );
        assert_eq!(server["loginAction"], "check_login", "{name}: {server}");
    }
    for fake in [&protected, &open, &bare] {
        assert!(fake.mcp_requests().is_empty(), "the list sent a probe");
    }
    let listing = listed(&app, "?refresh=true").await;
    for (name, support, action) in [
        ("protected", "required", "log_in"),
        ("open", "not_required", "none"),
        ("bare", "unknown", "check_login"),
        ("gone", "unknown", "check_login"),
    ] {
        let server = row(&listing, "effective", name);
        assert_eq!(server["loginSupport"], support, "{name}: {server}");
        assert_eq!(server["loginAction"], action, "{name}: {server}");
    }
    assert_eq!(
        row(&listing, "effective", "gone")["loginSupportReason"],
        "unreachable"
    );
    assert_eq!(
        row(&listing, "effective", "bare")["loginSupportReason"],
        "no_metadata"
    );
    for name in ["static", "local"] {
        let server = row(&listing, "effective", name);
        assert!(server.get("loginId").is_none(), "{name}: {server}");
        assert!(server.get("loginAction").is_none(), "{name}: {server}");
        assert!(server.get("loginSupport").is_none(), "{name}: {server}");
    }
}

#[tokio::test]
#[serial_test::serial]
async fn a_stored_login_wins_over_the_probe() {
    let _home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    serve_docs(&fake);
    let app = default_app();
    let started = start_login(&app, serde_json::json!({ "server": "docs" })).await;
    let location = follow(&started.json()["authorization_url"]).await;
    let completed = complete_login(
        &app,
        started.json()["attempt_id"].as_str().unwrap(),
        location.as_str(),
    )
    .await;
    assert_eq!(
        completed.status,
        axum::http::StatusCode::OK,
        "{}",
        completed.body
    );
    drop(fake);
    let listing = listed(&app, "").await;
    let docs = row(&listing, "effective", "docs");
    assert_eq!(docs["loginAction"], "log_in_again", "{docs}");
    assert!(docs.get("loginSupport").is_none(), "{docs}");
}

#[tokio::test]
#[serial_test::serial]
async fn an_unreadable_login_store_is_reported_instead_of_read_as_no_logins() {
    let _home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    serve_docs(&fake);
    let app = default_app();
    std::fs::write(
        agent_of_empires::session::get_app_dir()
            .unwrap()
            .join("mcp_auth.json"),
        "not json",
    )
    .unwrap();

    let listing = listed(&app, "?refresh=true").await;
    let docs = row(&listing, "effective", "docs");
    assert_eq!(docs["loginSupport"], "unknown", "{docs}");
    assert_eq!(docs["loginSupportReason"], "store_unreadable", "{docs}");
    assert!(fake.mcp_requests().is_empty(), "no probe without a store");
}

#[tokio::test]
#[serial_test::serial]
async fn a_disabled_server_gets_the_same_login_state() {
    let _home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    serve_docs(&fake);
    let app = default_app();
    let toggled = call(
        &app,
        axum::http::Method::PUT,
        "/api/mcp/toggles/global",
        Some(serde_json::json!({ "key": "docs", "enabled": false })),
    )
    .await;
    assert_eq!(
        toggled.status,
        axum::http::StatusCode::NO_CONTENT,
        "{}",
        toggled.body
    );
    let unchecked = listed(&app, "").await;
    assert_eq!(
        row(&unchecked, "disabled", "docs")["loginAction"],
        "check_login"
    );
    let listing = listed(&app, "?refresh=true").await;
    let docs = row(&listing, "disabled", "docs");
    assert_eq!(docs["loginId"], docs_id(&fake).as_str(), "{docs}");
    assert_eq!(docs["loginSupport"], "required", "{docs}");
    assert_eq!(docs["loginAction"], "log_in", "{docs}");

    let started = start_login(&app, serde_json::json!({ "server": "docs" })).await;
    assert_eq!(
        started.status,
        axum::http::StatusCode::OK,
        "{}",
        started.body
    );
}

#[tokio::test]
#[serial_test::serial]
async fn starting_a_login_at_a_server_that_asks_for_none_is_refused() {
    let _home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions {
        challenge: Challenge::Unprotected,
        ..FakeOAuthOptions::default()
    })
    .await;
    serve_docs(&fake);
    let app = default_app();
    let reply = start_login(&app, serde_json::json!({ "server": "docs" })).await;
    assert_eq!(
        reply.refusal(),
        (
            axum::http::StatusCode::CONFLICT,
            Some("mcp_server_no_login_needed")
        ),
        "{}",
        reply.body
    );
    assert!(!reply.body.contains(&fake.resource()), "{}", reply.body);
}

#[tokio::test]
#[serial_test::serial]
async fn a_cached_answer_is_not_asked_twice_and_a_refresh_asks_again_for_unknown_servers() {
    let _home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions {
        challenge: Challenge::Unprotected,
        ..FakeOAuthOptions::default()
    })
    .await;
    fake.set_unauthenticated_status(Some(axum::http::StatusCode::INTERNAL_SERVER_ERROR));
    serve_docs(&fake);
    let app = default_app();
    let never = listed(&app, "").await;
    assert_eq!(
        row(&never, "effective", "docs")["loginSupportReason"],
        "not_checked"
    );
    assert!(fake.mcp_requests().is_empty(), "the list sent a probe");
    let first = listed(&app, "?refresh=true").await;
    let docs = row(&first, "effective", "docs");
    assert_eq!(docs["loginSupport"], "unknown", "{docs}");
    assert_eq!(docs["loginSupportReason"], "unexpected_response", "{docs}");
    let asked = fake.mcp_requests().len();
    assert_eq!(asked, 1);
    let again = listed(&app, "").await;
    let docs = row(&again, "effective", "docs");
    assert_eq!(docs["loginSupportReason"], "unexpected_response", "{docs}");
    assert_eq!(fake.mcp_requests().len(), asked, "answered from the cache");

    fake.set_unauthenticated_status(None);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let refreshed = listed(&app, "?refresh=true").await;
        if row(&refreshed, "effective", "docs")["loginSupport"] == "not_required" {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "{refreshed}");
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    assert_eq!(fake.mcp_requests().len(), asked + 1);
}

mod probe {
    use std::time::Duration;

    use agent_of_empires::daemon::McpLoginSupport;
    use agent_of_empires::server::mcp_probe::{Probe, ProbeReason};

    use super::*;
    const WAIT: Duration = Duration::from_secs(10);

    fn id_of(name: &str, url: &str) -> McpAuthKeyId {
        McpAuthKey::new(&McpProvenance::Global, None, name, url)
            .unwrap()
            .id()
    }

    async fn probe_of(m: &Manager, name: &str, url: &str, refresh: bool) -> Probe {
        m.manager
            .login_support(&id_of(name, url), url, refresh, WAIT)
            .await
    }

    fn unknown(reason: ProbeReason) -> Probe {
        Probe {
            support: McpLoginSupport::Unknown,
            reason: Some(reason),
        }
    }

    fn known(support: McpLoginSupport) -> Probe {
        Probe {
            support,
            reason: None,
        }
    }

    #[tokio::test]
    async fn classification_follows_what_discovery_accepts() {
        let m = Manager::new();
        let required = FakeOAuth::start(FakeOAuthOptions::default()).await;
        let open = FakeOAuth::start(FakeOAuthOptions {
            challenge: Challenge::Unprotected,
            ..FakeOAuthOptions::default()
        })
        .await;
        let bare = FakeOAuth::start(FakeOAuthOptions {
            challenge: Challenge::Bare,
            resource_metadata: Document::Absent,
            ..FakeOAuthOptions::default()
        })
        .await;
        let failing = FakeOAuth::start(FakeOAuthOptions {
            challenge: Challenge::Unprotected,
            ..FakeOAuthOptions::default()
        })
        .await;
        failing.set_unauthenticated_status(Some(axum::http::StatusCode::INTERNAL_SERVER_ERROR));
        let closed = {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            format!("http://{}/mcp", listener.local_addr().unwrap())
        };
        let cases = [
            (
                "required",
                required.resource(),
                known(McpLoginSupport::Required),
            ),
            ("open", open.resource(), known(McpLoginSupport::NotRequired)),
            ("bare", bare.resource(), unknown(ProbeReason::NoMetadata)),
            (
                "failing",
                failing.resource(),
                unknown(ProbeReason::UnexpectedResponse),
            ),
            ("closed", closed, unknown(ProbeReason::Unreachable)),
            (
                "remote-http",
                "http://docs.example.test/mcp".to_string(),
                unknown(ProbeReason::BlockedUrl),
            ),
        ];
        for (name, url, expected) in cases {
            assert_eq!(probe_of(&m, name, &url, false).await, expected, "{name}");
        }
        for fake in [&required, &open, &bare, &failing] {
            for seen in fake.mcp_requests() {
                assert_eq!(seen.header("authorization"), None, "{seen:?}");
                assert_eq!(seen.method, "POST");
            }
        }
    }

    #[tokio::test]
    async fn a_probe_closes_the_mcp_session_the_server_opened() {
        let m = Manager::new();
        let open = FakeOAuth::start(FakeOAuthOptions {
            challenge: Challenge::Unprotected,
            open_session: true,
            ..FakeOAuthOptions::default()
        })
        .await;
        assert_eq!(
            probe_of(&m, "open", &open.resource(), false).await,
            known(McpLoginSupport::NotRequired)
        );
        let seen = open.mcp_requests();
        let methods: Vec<_> = seen.iter().map(|seen| seen.method.as_str()).collect();
        assert_eq!(methods, ["POST", "DELETE"]);
        assert_eq!(
            seen[1].header("mcp-session-id"),
            Some(crate::common::fake_oauth::SESSION_ID)
        );
        assert_eq!(seen[1].header("authorization"), None);
    }

    #[tokio::test]
    async fn a_server_that_never_answers_is_unknown_after_the_probe_timeout() {
        let m = Manager::new();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let held = tokio::spawn(async move {
            let mut open = Vec::new();
            while let Ok(connection) = listener.accept().await {
                open.push(connection);
            }
        });
        assert_eq!(
            probe_of(&m, "hung", &url, false).await,
            unknown(ProbeReason::Timeout)
        );
        held.abort();
    }

    #[tokio::test]
    async fn answers_are_cached_per_key_and_concurrent_probes_share_one_request() {
        let m = Manager::new();
        let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
        let url = fake.resource();
        let answers =
            futures_util::future::join_all((0..8).map(|_| probe_of(&m, "docs", &url, false))).await;
        assert!(answers
            .iter()
            .all(|probe| *probe == known(McpLoginSupport::Required)));
        assert_eq!(
            fake.mcp_requests().len(),
            1,
            "one request for eight callers"
        );

        m.advance(3500);
        probe_of(&m, "docs", &url, false).await;
        assert_eq!(fake.mcp_requests().len(), 1, "cached inside the TTL");
        m.advance(105);
        probe_of(&m, "docs", &url, false).await;
        assert_eq!(fake.mcp_requests().len(), 2, "asked again after the TTL");

        probe_of(&m, "other", &url, false).await;
        assert_eq!(
            fake.mcp_requests().len(),
            3,
            "another key has its own answer"
        );
    }

    #[tokio::test]
    async fn an_unknown_answer_expires_sooner_and_refresh_skips_the_wait() {
        let m = Manager::new();
        let fake = FakeOAuth::start(FakeOAuthOptions {
            challenge: Challenge::Unprotected,
            ..FakeOAuthOptions::default()
        })
        .await;
        fake.set_unauthenticated_status(Some(axum::http::StatusCode::INTERNAL_SERVER_ERROR));
        let url = fake.resource();
        probe_of(&m, "docs", &url, false).await;
        m.advance(5);
        probe_of(&m, "docs", &url, false).await;
        assert_eq!(fake.mcp_requests().len(), 1);
        probe_of(&m, "docs", &url, true).await;
        assert_eq!(fake.mcp_requests().len(), 2, "refresh asks again");
        m.advance(200);
        probe_of(&m, "docs", &url, false).await;
        assert_eq!(fake.mcp_requests().len(), 2, "still cached after 200 s");
        m.advance(150);
        fake.set_unauthenticated_status(None);
        assert_eq!(
            probe_of(&m, "docs", &url, false).await,
            known(McpLoginSupport::NotRequired)
        );
        assert_eq!(fake.mcp_requests().len(), 3, "asked again after 5 minutes");
        probe_of(&m, "docs", &url, true).await;
        assert_eq!(
            fake.mcp_requests().len(),
            3,
            "a known answer is not refreshed early"
        );
    }

    #[tokio::test]
    async fn definite_answers_are_not_probed_again_within_the_hour() {
        let m = Manager::new();
        let required = FakeOAuth::start(FakeOAuthOptions::default()).await;
        let open = FakeOAuth::start(FakeOAuthOptions {
            challenge: Challenge::Unprotected,
            ..FakeOAuthOptions::default()
        })
        .await;
        for _ in 0..3 {
            assert_eq!(
                probe_of(&m, "required", &required.resource(), false).await,
                known(McpLoginSupport::Required)
            );
            assert_eq!(
                probe_of(&m, "open", &open.resource(), false).await,
                known(McpLoginSupport::NotRequired)
            );
            m.advance(1700);
        }
        assert_eq!(required.mcp_requests().len(), 1);
        assert_eq!(open.mcp_requests().len(), 1);
        probe_of(&m, "required", &required.resource(), false).await;
        probe_of(&m, "open", &open.resource(), false).await;
        assert_eq!(
            required.mcp_requests().len(),
            2,
            "asked again after the hour"
        );
        assert_eq!(open.mcp_requests().len(), 2, "asked again after the hour");
    }
}

#[tokio::test]
#[serial_test::serial]
async fn cityhall_mode_runs_no_probe_for_the_server_list() {
    use agent_of_empires::server::test_support::{
        build_router_for_test, build_test_app_state_cityhall,
    };
    let _home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    serve_docs(&fake);
    let app = build_router_for_test(build_test_app_state_cityhall(Vec::new()));
    let reply = call(
        &app,
        axum::http::Method::GET,
        "/api/mcp/servers?refresh=true",
        None,
    )
    .await;
    assert_eq!(
        reply.refusal(),
        (axum::http::StatusCode::FORBIDDEN, Some("cityhall_mode")),
        "{}",
        reply.body
    );
    assert!(fake.mcp_requests().is_empty());
}

#[tokio::test]
#[serial_test::serial]
async fn a_read_only_daemon_still_lists_the_login_state() {
    use agent_of_empires::server::test_support::{
        build_router_for_test, build_test_app_state_configured,
    };
    let _home = crate::common::setup_temp_home();
    let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
    serve_docs(&fake);
    let app = build_router_for_test(build_test_app_state_configured(Vec::new(), |state| {
        state.read_only = true
    }));
    let listing = listed(&app, "?refresh=true").await;
    assert_eq!(row(&listing, "effective", "docs")["loginAction"], "log_in");
}

#[tokio::test]
#[serial_test::serial]
async fn refreshing_one_server_leaves_the_others_unprobed() {
    let _home = crate::common::setup_temp_home();
    let docs = FakeOAuth::start(FakeOAuthOptions::default()).await;
    let wiki = FakeOAuth::start(FakeOAuthOptions::default()).await;
    write_global_servers(serde_json::json!({
        "docs": { "type": "http", "url": docs.resource() },
        "wiki": { "type": "http", "url": wiki.resource() },
    }));
    let app = default_app();

    let only = docs_id(&docs);
    let listing = listed(&app, &format!("?refresh=true&only={}", only.as_str())).await;
    assert_eq!(row(&listing, "effective", "docs")["loginAction"], "log_in");
    let untouched = row(&listing, "effective", "wiki");
    assert_eq!(untouched["loginAction"], "check_login", "{untouched}");
    assert_eq!(
        untouched["loginSupportReason"], "not_checked",
        "{untouched}"
    );
    assert_eq!(docs.mcp_requests().len(), 1);
    assert!(wiki.mcp_requests().is_empty());

    let everything = listed(&app, "?refresh=true").await;
    assert_eq!(
        row(&everything, "effective", "wiki")["loginAction"],
        "log_in"
    );
    assert_eq!(
        docs.mcp_requests().len(),
        1,
        "a known answer is not asked again"
    );
    assert_eq!(wiki.mcp_requests().len(), 1);
}

#[tokio::test]
#[serial_test::serial]
async fn behind_a_proxy_only_a_direct_loopback_agent_reaches_the_proxy() {
    let cases: [(&str, bool, &str, &[(&str, &str)], bool); 13] = [
        ("direct loopback agent", true, "127.0.0.1:5559", &[], true),
        ("direct ipv6 loopback agent", true, "[::1]:5559", &[], true),
        (
            "x-forwarded-for names a public client",
            true,
            "127.0.0.1:5559",
            &[("x-forwarded-for", "203.0.113.9")],
            false,
        ),
        (
            "cf-connecting-ip names a public client",
            true,
            "127.0.0.1:5559",
            &[("cf-connecting-ip", "203.0.113.9")],
            false,
        ),
        (
            "x-forwarded-proto alone",
            true,
            "127.0.0.1:5559",
            &[("x-forwarded-proto", "https")],
            false,
        ),
        (
            "x-real-ip alone",
            true,
            "127.0.0.1:5559",
            &[("x-real-ip", "203.0.113.9")],
            false,
        ),
        (
            "forwarded alone",
            true,
            "127.0.0.1:5559",
            &[("forwarded", "for=203.0.113.9")],
            false,
        ),
        (
            "via alone",
            true,
            "127.0.0.1:5559",
            &[("via", "1.1 proxy")],
            false,
        ),
        (
            "x-forwarded-for names a loopback client",
            true,
            "127.0.0.1:5559",
            &[("x-forwarded-for", "127.0.0.1")],
            true,
        ),
        (
            "remote peer, no headers",
            true,
            "192.0.2.9:5559",
            &[],
            false,
        ),
        (
            "no proxy, loopback peer",
            false,
            "127.0.0.1:5559",
            &[],
            true,
        ),
        (
            "no proxy, loopback peer with forwarding headers",
            false,
            "127.0.0.1:5559",
            &[("x-forwarded-for", "203.0.113.9")],
            true,
        ),
        ("no proxy, remote peer", false, "192.0.2.9:5559", &[], false),
    ];
    for (case, tunnel, peer, forwarding, reaches) in cases {
        let _home = crate::common::setup_temp_home();
        let fake = FakeOAuth::start(FakeOAuthOptions::default()).await;
        let rig = ProxyRig::new(None, |state| {
            state.login_manager = Arc::new(agent_of_empires::server::login::LoginManager::new(
                Some("pw"),
            ));
            state.behind_tunnel = tunnel;
            state.allow_plaintext_remote = true;
        });
        let id = named_login(&rig.state.mcp_auth, &fake, "docs").await;
        let credential = rig.credential(&rig.session, &id);
        let mut request = rig.request(
            axum::http::Method::POST,
            &proxy_path(&id),
            &rig.session,
            &credential,
            INITIALIZE_BODY,
        );
        for name in ["x-forwarded-for", "x-real-ip"] {
            request.headers_mut().remove(name);
        }
        for (name, value) in forwarding {
            request.headers_mut().append(*name, value.parse().unwrap());
        }
        request.extensions_mut().insert(axum::extract::ConnectInfo(
            peer.parse::<std::net::SocketAddr>().unwrap(),
        ));
        let before = fake.mcp_requests().len();
        let reply = send(&rig.app, request).await;
        if reaches {
            assert_eq!(
                reply.status,
                axum::http::StatusCode::OK,
                "{case}: {}",
                reply.body
            );
            assert_eq!(fake.mcp_requests().len(), before + 1, "{case}");
        } else {
            assert_eq!(
                reply.status,
                axum::http::StatusCode::UNAUTHORIZED,
                "{case}: {}",
                reply.body
            );
            assert_eq!(fake.mcp_requests().len(), before, "{case}");
        }
    }
}
