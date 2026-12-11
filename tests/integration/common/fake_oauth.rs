use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::Semaphore;

use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::{Form, Json, Router};
use base64::Engine;
use serde_json::json;
use sha2::{Digest, Sha256};

pub const SCOPE: &str = "read_write";

pub enum Challenge {
    ResourceMetadata,
    Bare,
    Raw(&'static str),
    Unprotected,
}

pub enum Document {
    Valid,
    Absent,
    Body(String),
    RedirectLoop,
}

#[derive(Clone)]
pub enum McpAnswer {
    Initialize,
    Status(StatusCode),
    EventStream,
    Redirect(String),
}

#[derive(Clone, Debug)]
pub struct SeenRequest {
    pub method: String,
    pub uri: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl SeenRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

pub const SESSION_ID: &str = "upstream-session-1";
pub const FIRST_EVENT: &str =
    "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n\n";
pub const SECOND_EVENT: &str =
    "event: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"done\"}\n\n";

pub struct FakeOAuthOptions {
    pub challenge: Challenge,
    pub mcp_answer: McpAnswer,
    pub client_secret: bool,
    pub resource_metadata: Document,
    pub issuer: Option<String>,
    pub registration: bool,
    pub rotate_refresh_tokens: bool,
    pub omit_expiry_and_refresh: bool,
    pub refresh_grant: bool,
    pub token_redirect: bool,
    pub revocation: bool,
    pub refresh_unavailable: bool,
    pub refresh_delay: Duration,
    pub hold_refresh: bool,
    pub hold_code_exchange: bool,
    pub hold_revocation: bool,
    pub reissue_tokens: bool,
    pub hold_registration: bool,
    pub refresh_revocation_unavailable: bool,
    pub slash_mount: bool,
    pub open_session: bool,
}

impl Default for FakeOAuthOptions {
    fn default() -> Self {
        Self {
            challenge: Challenge::ResourceMetadata,
            mcp_answer: McpAnswer::Initialize,
            client_secret: false,
            resource_metadata: Document::Valid,
            issuer: None,
            registration: true,
            rotate_refresh_tokens: false,
            omit_expiry_and_refresh: false,
            refresh_grant: true,
            token_redirect: false,
            revocation: false,
            refresh_unavailable: false,
            refresh_delay: Duration::ZERO,
            hold_refresh: false,
            hold_code_exchange: false,
            hold_revocation: false,
            reissue_tokens: false,
            hold_registration: false,
            refresh_revocation_unavailable: false,
            slash_mount: false,
            open_session: false,
        }
    }
}

struct Grant {
    client_id: String,
    redirect_uri: String,
    challenge: String,
}

#[derive(Default)]
struct Ledger {
    next: u64,
    clients: HashMap<String, Vec<String>>,
    secrets: HashMap<String, String>,
    codes: HashMap<String, Grant>,
    access_tokens: HashSet<String>,
    refresh_tokens: HashSet<String>,
    refresh_calls: usize,
    code_exchanges: usize,
    revoked: Vec<String>,
    issued: Vec<String>,
    authorized_initializes: usize,
    mcp_requests: Vec<SeenRequest>,
}

impl Ledger {
    fn mint(&mut self, prefix: &str) -> String {
        self.next += 1;
        format!("{prefix}-{}", self.next)
    }
}

struct Fake {
    base: String,
    options: FakeOAuthOptions,
    mcp_answer: Mutex<McpAnswer>,
    ledger: Mutex<Ledger>,
    arrived: Semaphore,
    release: Semaphore,
    stream_release: Semaphore,
    stream_closed: Semaphore,
    unauthenticated_status: Mutex<Option<StatusCode>>,
}

impl Fake {
    fn resource(&self) -> String {
        let slash = if self.options.slash_mount { "/" } else { "" };
        format!("{}/mcp{slash}", self.base)
    }
}

async fn redirect_to_slash() -> Response {
    (
        StatusCode::TEMPORARY_REDIRECT,
        [(header::LOCATION, "/mcp/")],
    )
        .into_response()
}

struct StreamClosed(Arc<Fake>);

impl Drop for StreamClosed {
    fn drop(&mut self) {
        self.0.stream_closed.add_permits(1);
    }
}

pub struct FakeOAuth {
    pub base: String,
    fake: Arc<Fake>,
    server: tokio::task::JoinHandle<()>,
}

impl FakeOAuth {
    pub async fn start(options: FakeOAuthOptions) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let fake = Arc::new(Fake {
            base: base.clone(),
            mcp_answer: Mutex::new(options.mcp_answer.clone()),
            options,
            ledger: Mutex::default(),
            arrived: Semaphore::new(0),
            release: Semaphore::new(0),
            stream_release: Semaphore::new(0),
            stream_closed: Semaphore::new(0),
            unauthenticated_status: Mutex::default(),
        });
        let mounted = if fake.options.slash_mount {
            Router::new()
                .route("/mcp/", any(mcp))
                .route("/mcp", any(redirect_to_slash))
        } else {
            Router::new().route("/mcp", any(mcp))
        };
        let app = mounted
            .route(
                "/.well-known/oauth-protected-resource/mcp",
                get(resource_metadata),
            )
            .route(
                "/.well-known/oauth-authorization-server",
                get(auth_server_metadata),
            )
            .route("/register", post(register))
            .route("/authorize", get(authorize))
            .route("/token", post(token))
            .route("/revoke", post(revoke))
            .with_state(fake.clone());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self { base, fake, server }
    }

    pub fn resource(&self) -> String {
        self.fake.resource()
    }

    pub fn refresh_calls(&self) -> usize {
        self.fake.ledger.lock().unwrap().refresh_calls
    }

    pub fn code_exchanges(&self) -> usize {
        self.fake.ledger.lock().unwrap().code_exchanges
    }

    pub async fn token_request_held(&self) {
        self.fake.arrived.acquire().await.unwrap().forget();
    }

    pub fn release_token_requests(&self) {
        self.fake.release.close();
    }

    pub fn revoked(&self) -> Vec<String> {
        self.fake.ledger.lock().unwrap().revoked.clone()
    }

    pub fn issued_secrets(&self) -> Vec<String> {
        self.fake.ledger.lock().unwrap().issued.clone()
    }

    pub fn set_mcp_answer(&self, answer: McpAnswer) {
        *self.fake.mcp_answer.lock().unwrap() = answer;
    }

    pub fn set_unauthenticated_status(&self, status: Option<StatusCode>) {
        *self.fake.unauthenticated_status.lock().unwrap() = status;
    }

    pub fn accepts_access_token(&self, token: &str) -> bool {
        self.fake
            .ledger
            .lock()
            .unwrap()
            .access_tokens
            .contains(token)
    }

    pub fn mcp_requests(&self) -> Vec<SeenRequest> {
        self.fake.ledger.lock().unwrap().mcp_requests.clone()
    }

    pub fn expire_access_tokens(&self) {
        self.fake.ledger.lock().unwrap().access_tokens.clear();
    }

    pub fn release_stream(&self) {
        self.fake.stream_release.add_permits(1);
    }

    pub async fn stream_closed(&self) {
        self.fake.stream_closed.acquire().await.unwrap().forget();
    }

    pub fn authorized_initializes(&self) -> usize {
        self.fake.ledger.lock().unwrap().authorized_initializes
    }

    pub fn accepts_refresh_token(&self, token: &str) -> bool {
        self.fake
            .ledger
            .lock()
            .unwrap()
            .refresh_tokens
            .contains(token)
    }
}

impl Drop for FakeOAuth {
    fn drop(&mut self) {
        self.server.abort();
    }
}

fn supported_grants(fake: &Fake) -> Vec<&'static str> {
    let mut grants = vec!["authorization_code"];
    if fake.options.refresh_grant {
        grants.push("refresh_token");
    }
    grants
}

fn oauth_error(code: &str) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({ "error": code }))).into_response()
}

fn challenge(fake: &Fake) -> Option<String> {
    match &fake.options.challenge {
        Challenge::Unprotected => None,
        Challenge::ResourceMetadata => Some(format!(
            "Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource/mcp\", scope=\"{SCOPE}\"",
            fake.base
        )),
        Challenge::Bare => Some("Bearer".to_string()),
        Challenge::Raw(value) => Some(value.to_string()),
    }
}

async fn mcp(
    State(fake): State<Arc<Fake>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: String,
) -> Response {
    fake.ledger.lock().unwrap().mcp_requests.push(SeenRequest {
        method: method.to_string(),
        uri: uri.to_string(),
        headers: headers
            .iter()
            .map(|(name, value)| {
                (
                    name.to_string(),
                    String::from_utf8_lossy(value.as_bytes()).into_owned(),
                )
            })
            .collect(),
        body: body.clone(),
    });
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "));
    let authorized =
        bearer.is_some_and(|token| fake.ledger.lock().unwrap().access_tokens.contains(token));
    if !authorized {
        if let Some(status) = *fake.unauthenticated_status.lock().unwrap() {
            return status.into_response();
        }
        return match challenge(&fake) {
            Some(value) => (
                StatusCode::UNAUTHORIZED,
                [(header::WWW_AUTHENTICATE, value)],
            )
                .into_response(),
            None if fake.options.open_session => (
                [("mcp-session-id", SESSION_ID)],
                Json(json!({ "jsonrpc": "2.0", "id": 1, "result": {} })),
            )
                .into_response(),
            None => Json(json!({ "jsonrpc": "2.0", "id": 1, "result": {} })).into_response(),
        };
    }
    let answer = fake.mcp_answer.lock().unwrap().clone();
    let status = match answer {
        McpAnswer::EventStream => {
            let request: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
            return event_stream(fake, request["id"].clone());
        }
        McpAnswer::Redirect(location) => {
            return (
                StatusCode::TEMPORARY_REDIRECT,
                [(header::LOCATION, location)],
            )
                .into_response()
        }
        McpAnswer::Initialize => None,
        McpAnswer::Status(status) => Some(status),
    };
    let request: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
    if request["method"] != "initialize" {
        return Json(json!({ "jsonrpc": "2.0", "id": 1, "result": {} })).into_response();
    }
    fake.ledger.lock().unwrap().authorized_initializes += 1;
    match status {
        None => Json(json!({
            "jsonrpc": "2.0",
            "id": request["id"],
            "result": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "serverInfo": { "name": "fake", "version": "0" },
            },
        }))
        .into_response(),
        Some(status) => match challenge(&fake) {
            Some(value) if status == StatusCode::UNAUTHORIZED => {
                (status, [(header::WWW_AUTHENTICATE, value)]).into_response()
            }
            _ => status.into_response(),
        },
    }
}

fn event_stream(fake: Arc<Fake>, id: serde_json::Value) -> Response {
    let closed = StreamClosed(fake);
    let first =
        format!("event: message\ndata: {{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{}}}}\n\n");
    let events = futures_util::stream::unfold((0u8, closed), move |(step, closed)| {
        let first = first.clone();
        async move {
            let event = match step {
                0 => first,
                1 => {
                    closed.0.stream_release.acquire().await.ok()?.forget();
                    SECOND_EVENT.to_string()
                }
                _ => return None,
            };
            Some((Ok::<_, std::convert::Infallible>(event), (step + 1, closed)))
        }
    });
    (
        [
            (header::CONTENT_TYPE, "text/event-stream"),
            (
                header::HeaderName::from_static("mcp-session-id"),
                SESSION_ID,
            ),
            (header::SET_COOKIE, "upstream=secret"),
        ],
        axum::body::Body::from_stream(events),
    )
        .into_response()
}

async fn resource_metadata(State(fake): State<Arc<Fake>>) -> Response {
    match &fake.options.resource_metadata {
        Document::Valid => Json(json!({
            "resource": fake.resource(),
            "authorization_servers": [fake.base],
            "scopes_supported": [SCOPE],
        }))
        .into_response(),
        Document::Absent => StatusCode::NOT_FOUND.into_response(),
        Document::Body(body) => body.replace("{base}", &fake.base).into_response(),
        Document::RedirectLoop => (
            StatusCode::FOUND,
            [(
                header::LOCATION,
                "/.well-known/oauth-protected-resource/mcp",
            )],
        )
            .into_response(),
    }
}

async fn auth_server_metadata(State(fake): State<Arc<Fake>>) -> Response {
    let base = &fake.base;
    let mut metadata = json!({
        "issuer": fake.options.issuer.clone().unwrap_or_else(|| base.clone()),
        "authorization_endpoint": format!("{base}/authorize"),
        "token_endpoint": format!("{base}/token"),
        "response_types_supported": ["code"],
        "grant_types_supported": supported_grants(&fake),
        "code_challenge_methods_supported": ["S256"],
        "scopes_supported": [SCOPE],
    });
    if fake.options.registration {
        metadata["registration_endpoint"] = json!(format!("{base}/register"));
    }
    if fake.options.revocation {
        metadata["revocation_endpoint"] = json!(format!("{base}/revoke"));
    }
    Json(metadata).into_response()
}

async fn register(
    State(fake): State<Arc<Fake>>,
    Json(request): Json<serde_json::Value>,
) -> Response {
    let redirect_uris: Vec<String> =
        serde_json::from_value(request["redirect_uris"].clone()).unwrap_or_default();
    let grant_types: Vec<String> =
        serde_json::from_value(request["grant_types"].clone()).unwrap_or_default();
    let supported = supported_grants(&fake);
    if request["client_name"] != "Agent of Empires"
        || redirect_uris.is_empty()
        || !grant_types
            .iter()
            .all(|grant| supported.contains(&grant.as_str()))
    {
        return oauth_error("invalid_client_metadata");
    }
    if fake.options.hold_registration {
        fake.arrived.add_permits(1);
        if let Ok(permit) = fake.release.acquire().await {
            permit.forget();
        }
    }
    let mut ledger = fake.ledger.lock().unwrap();
    let client_id = ledger.mint("client");
    ledger
        .clients
        .insert(client_id.clone(), redirect_uris.clone());
    let mut response = json!({ "client_id": client_id, "redirect_uris": redirect_uris });
    if fake.options.client_secret {
        let secret = ledger.mint("client-secret");
        ledger.secrets.insert(client_id, secret.clone());
        ledger.issued.push(secret.clone());
        response["client_secret"] = json!(secret);
    }
    (StatusCode::CREATED, Json(response)).into_response()
}

async fn authorize(
    State(fake): State<Arc<Fake>>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let param = |name: &str| query.get(name).cloned().unwrap_or_default();
    let mut ledger = fake.ledger.lock().unwrap();
    let registered = ledger
        .clients
        .get(&param("client_id"))
        .is_some_and(|uris| uris.contains(&param("redirect_uri")));
    if !registered
        || param("response_type") != "code"
        || param("code_challenge_method") != "S256"
        || param("resource") != fake.resource()
        || param("scope") != SCOPE
    {
        return oauth_error("invalid_request");
    }
    let code = ledger.mint("code");
    ledger.issued.push(code.clone());
    ledger.codes.insert(
        code.clone(),
        Grant {
            client_id: param("client_id"),
            redirect_uri: param("redirect_uri"),
            challenge: param("code_challenge"),
        },
    );
    let mut location = reqwest::Url::parse(&param("redirect_uri")).unwrap();
    location
        .query_pairs_mut()
        .append_pair("code", &code)
        .append_pair("state", &param("state"));
    (
        StatusCode::FOUND,
        [(header::LOCATION, location.to_string())],
    )
        .into_response()
}

fn basic_client(headers: &HeaderMap) -> Option<(String, String)> {
    let encoded = headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Basic ")?;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .ok()?;
    let decoded = String::from_utf8(decoded).ok()?;
    let (id, secret) = decoded.split_once(':')?;
    Some((id.to_string(), secret.to_string()))
}

async fn token(
    State(fake): State<Arc<Fake>>,
    headers: HeaderMap,
    Form(mut form): Form<HashMap<String, String>>,
) -> Response {
    if let Some((id, secret)) = basic_client(&headers) {
        let ledger = fake.ledger.lock().unwrap();
        if ledger.secrets.get(&id) != Some(&secret) {
            return oauth_error("invalid_client");
        }
        form.insert("client_id".to_string(), id);
    } else if form
        .get("client_id")
        .is_some_and(|id| fake.ledger.lock().unwrap().secrets.contains_key(id))
    {
        return oauth_error("invalid_client");
    }
    if let Some(verifier) = form.get("code_verifier") {
        fake.ledger.lock().unwrap().issued.push(verifier.clone());
    }
    if form
        .get("grant_type")
        .is_some_and(|grant| grant == "authorization_code")
    {
        fake.ledger.lock().unwrap().code_exchanges += 1;
    }
    let refresh = form
        .get("grant_type")
        .is_some_and(|grant| grant == "refresh_token");
    if refresh {
        fake.ledger.lock().unwrap().refresh_calls += 1;
        tokio::time::sleep(fake.options.refresh_delay).await;
    }
    let response = issue(&fake, &form);
    let hold = if refresh {
        fake.options.hold_refresh
    } else {
        fake.options.hold_code_exchange
    };
    if hold {
        fake.arrived.add_permits(1);
        if let Ok(permit) = fake.release.acquire().await {
            permit.forget();
        }
    }
    response
}

fn issue(fake: &Fake, form: &HashMap<String, String>) -> Response {
    if fake.options.token_redirect {
        return (StatusCode::TEMPORARY_REDIRECT, [(header::LOCATION, "/mcp")]).into_response();
    }
    let param = |name: &str| form.get(name).cloned().unwrap_or_default();
    if param("resource") != fake.resource() {
        return oauth_error("invalid_target");
    }
    if param("grant_type") == "refresh_token" && fake.options.refresh_unavailable {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let mut ledger = fake.ledger.lock().unwrap();
    if !ledger.clients.contains_key(&param("client_id")) {
        return oauth_error("invalid_client");
    }
    let issue_refresh = match param("grant_type").as_str() {
        "authorization_code" => {
            let Some(grant) = ledger.codes.remove(&param("code")) else {
                return oauth_error("invalid_grant");
            };
            let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(Sha256::digest(param("code_verifier").as_bytes()));
            if grant.challenge != challenge
                || grant.client_id != param("client_id")
                || grant.redirect_uri != param("redirect_uri")
            {
                return oauth_error("invalid_grant");
            }
            !fake.options.omit_expiry_and_refresh && fake.options.refresh_grant
        }
        "refresh_token" => {
            let presented = param("refresh_token");
            if !ledger.refresh_tokens.contains(&presented) {
                return oauth_error("invalid_grant");
            }
            if fake.options.rotate_refresh_tokens {
                ledger.refresh_tokens.remove(&presented);
            }
            fake.options.rotate_refresh_tokens
        }
        _ => return oauth_error("unsupported_grant_type"),
    };
    let access_token = if fake.options.reissue_tokens {
        "access-reissued".to_string()
    } else {
        ledger.mint("access")
    };
    ledger.access_tokens.insert(access_token.clone());
    ledger.issued.push(access_token.clone());
    let mut response = json!({ "access_token": access_token, "token_type": "Bearer" });
    if !fake.options.omit_expiry_and_refresh {
        response["expires_in"] = json!(3600);
    }
    if issue_refresh {
        let refresh_token = if fake.options.reissue_tokens {
            "refresh-reissued".to_string()
        } else {
            ledger.mint("refresh")
        };
        ledger.refresh_tokens.insert(refresh_token.clone());
        ledger.issued.push(refresh_token.clone());
        response["refresh_token"] = json!(refresh_token);
    }
    Json(response).into_response()
}

async fn revoke(
    State(fake): State<Arc<Fake>>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let param = |name: &str| form.get(name).cloned().unwrap_or_default();
    {
        let ledger = fake.ledger.lock().unwrap();
        if !ledger.clients.contains_key(&param("client_id")) {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": "invalid_client" })),
            )
                .into_response();
        }
        if fake.options.refresh_revocation_unavailable
            && param("token_type_hint") == "refresh_token"
        {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    }
    if fake.options.hold_revocation {
        fake.arrived.add_permits(1);
        if let Ok(permit) = fake.release.acquire().await {
            permit.forget();
        }
    }
    let mut ledger = fake.ledger.lock().unwrap();
    let token = param("token");
    ledger.access_tokens.remove(&token);
    ledger.refresh_tokens.remove(&token);
    ledger.revoked.push(token);
    StatusCode::OK.into_response()
}
