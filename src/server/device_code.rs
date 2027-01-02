//! One-time codes that sign in a new device from one that is already signed in.
//!
//! The signed-in device makes a code and shows it. The new device claims it, then both show the
//! same number, and only Allow on the signed-in device signs the new one in. Codes live
//! in memory only, hashed.

use std::net::IpAddr;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use axum::extract::rejection::JsonRejection;
use axum::extract::{Extension, Path, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use rand::RngExt;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use super::access::{authority_from_url, norm_host, norm_origin};
use super::api::api_error_with_code_header;
use super::auth::{rate_limited_response, AuthenticatedBrowserSession, CredentialFreeCaller};
use super::ip_discovery::{classify_host, IpKind};
use super::login::{announce_login, decode_binding_secret, login_response, user_agent};
use super::rate_limit::AuthBudget;
use super::AppState;
use crate::daemon::{ApiErrorCode, DeviceCodeStatus, NewDeviceCode};

/// How long a code can be claimed and, once claimed, how long it waits for Allow.
const CODE_LIFETIME: Duration = Duration::from_secs(120);

/// The least time an allowed device has to collect its sign-in and, once it has, how long it may
/// ask again because the answer was lost.
const COLLECT_GRACE: Duration = Duration::from_secs(30);

/// Wrong guesses, from anywhere, that end a code nobody has claimed. The rate limiter counts a burst
/// from one address once, so this is what bounds the guesses at a code.
const MAX_WRONG_GUESSES: u32 = 50;

/// RFC 8628 section 6.1: no vowels, so no words, and no characters that look alike.
const ALPHABET: &[u8; 20] = b"BCDFGHJKLMNPQRSTVWXZ";
const CODE_LEN: usize = 8;

const ENDED: &str = "This code is wrong, was already used, or has ended. Get a new one.";

struct Claim {
    binding_hash: [u8; 32],
    number: u8,
    user_agent: String,
    ip: IpAddr,
}

enum Stage {
    Open,
    Claimed(Claim),
    Allowed(Claim),
    SignedIn {
        binding_hash: [u8; 32],
        again_until: Instant,
        login: String,
    },
    TooManyGuesses,
}

struct DeviceCode {
    id: String,
    /// The login session that made the code; `None` for the local owner.
    owner: Option<String>,
    code_hash: [u8; 32],
    wrong_guesses: u32,
    expires_at: Instant,
    stage: Stage,
}

pub(super) struct NewCode {
    pub id: String,
    pub code: String,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Collect {
    Waiting,
    /// `login` is new only the `first` time.
    SignedIn {
        login: String,
        first: bool,
    },
    Ended,
}

/// The live codes. A session has one: its new code replaces its last, unless that one is allowed.
/// The local owner has one for each open TUI view, and each view closes its own.
#[derive(Default)]
pub(super) struct DeviceCodes {
    codes: Mutex<Vec<DeviceCode>>,
}

pub(super) enum CloseOutcome {
    Closed,
    Missing,
    AlreadyApproved(DeviceCodeStatus),
}

impl DeviceCodes {
    fn live(&self, now: Instant) -> MutexGuard<'_, Vec<DeviceCode>> {
        let mut codes = self
            .codes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        codes.retain(|code| now < code.expires_at);
        codes
    }

    pub fn start(&self, owner: Option<&str>, now: Instant) -> NewCode {
        let code: String = {
            let mut rng = rand::rng();
            (0..CODE_LEN)
                .map(|_| char::from(ALPHABET[rng.random_range(0..ALPHABET.len())]))
                .collect()
        };
        let id = super::generate_token();
        let mut codes = self.live(now);
        codes.retain(|code| {
            code.owner.is_none() || code.owner.as_deref() != owner || code.is_allowed()
        });
        codes.push(DeviceCode {
            id: id.clone(),
            owner: owner.map(str::to_string),
            code_hash: hash(code.as_bytes()),
            wrong_guesses: 0,
            expires_at: now + CODE_LIFETIME,
            stage: Stage::Open,
        });
        NewCode { id, code }
    }

    /// Ties the code to the browser holding `binding` and returns the number both devices show.
    /// That browser may claim again, as when the camera opens the link twice; no other can.
    pub fn claim(
        &self,
        code: &str,
        binding: &[u8],
        user_agent: &str,
        ip: IpAddr,
        now: Instant,
    ) -> Option<u8> {
        let mut codes = self.live(now);
        let presented = hash(normalize(code).as_bytes());
        let Some(live) = codes
            .iter_mut()
            .find(|code| same(&code.code_hash, &presented))
        else {
            // A guess is a guess at every open code.
            for code in codes.iter_mut() {
                code.wrong_guesses += 1;
                if code.wrong_guesses >= MAX_WRONG_GUESSES && matches!(code.stage, Stage::Open) {
                    code.stage = Stage::TooManyGuesses;
                }
            }
            return None;
        };
        match &live.stage {
            Stage::Open => {
                let number = rand::rng().random_range(10..=99);
                live.stage = Stage::Claimed(Claim {
                    binding_hash: hash(binding),
                    number,
                    user_agent: user_agent.to_string(),
                    ip,
                });
                live.expires_at = now + CODE_LIFETIME;
                Some(number)
            }
            Stage::Claimed(claim) if same(&claim.binding_hash, &hash(binding)) => {
                Some(claim.number)
            }
            _ => None,
        }
    }

    pub fn status(&self, id: &str, owner: Option<&str>, now: Instant) -> Option<DeviceCodeStatus> {
        let codes = self.live(now);
        let live = codes.iter().find(|code| code.is(id, owner))?;
        let expires_in_secs = live.expires_at.saturating_duration_since(now).as_secs();
        Some(match &live.stage {
            Stage::Open => DeviceCodeStatus::Open { expires_in_secs },
            Stage::Claimed(claim) => DeviceCodeStatus::Claimed {
                number: claim.number,
                user_agent: claim.user_agent.clone(),
                ip: claim.ip.to_string(),
                expires_in_secs,
            },
            Stage::Allowed(_) => DeviceCodeStatus::Allowed,
            Stage::SignedIn { .. } => DeviceCodeStatus::SignedIn,
            Stage::TooManyGuesses => DeviceCodeStatus::TooManyGuesses,
        })
    }

    pub fn allow(&self, id: &str, owner: Option<&str>, now: Instant) -> bool {
        let mut codes = self.live(now);
        let Some(live) = codes.iter_mut().find(|code| code.is(id, owner)) else {
            return false;
        };
        match std::mem::replace(&mut live.stage, Stage::Open) {
            Stage::Claimed(claim) => {
                live.stage = Stage::Allowed(claim);
                live.expires_at = live.expires_at.max(now + COLLECT_GRACE);
                true
            }
            other => {
                let allowed = matches!(other, Stage::Allowed(_) | Stage::SignedIn { .. });
                live.stage = other;
                allowed
            }
        }
    }

    /// Ends the code: closed on the device that made it, or its claim refused there. An allowed one
    /// goes on, as that device may not know yet that its Allow arrived.
    pub fn close(&self, id: &str, owner: Option<&str>, now: Instant) -> CloseOutcome {
        let mut codes = self.live(now);
        let Some(index) = codes.iter().position(|code| code.is(id, owner)) else {
            return CloseOutcome::Missing;
        };
        let approved = match &codes[index].stage {
            Stage::Allowed(_) => Some(DeviceCodeStatus::Allowed),
            Stage::SignedIn { .. } => Some(DeviceCodeStatus::SignedIn),
            _ => None,
        };
        if let Some(status) = approved {
            return CloseOutcome::AlreadyApproved(status);
        }
        codes.remove(index);
        CloseOutcome::Closed
    }

    /// Ends the open code of `session`, and the code that signed it in, now that it has signed out.
    /// A device its code has signed in may still ask again for that login, which lives on.
    pub fn close_for_session(&self, session: &str) {
        self.live(Instant::now()).retain(|code| match &code.stage {
            Stage::SignedIn { login, .. } => login != session,
            _ => code.owner.as_deref() != Some(session),
        });
    }

    pub fn close_all(&self) {
        self.live(Instant::now()).clear();
    }

    /// Whether [`Self::collect`] would give the browser that claimed `code` with `binding` its login
    /// now. `None` once the code has ended for it.
    pub fn may_collect(&self, code: &str, binding: &[u8], now: Instant) -> Option<bool> {
        let (code, binding) = (hash(normalize(code).as_bytes()), hash(binding));
        let codes = self.live(now);
        let live = codes.iter().find(|live| same(&live.code_hash, &code))?;
        match &live.stage {
            Stage::Claimed(claim) if same(&claim.binding_hash, &binding) => Some(false),
            Stage::Allowed(claim) if same(&claim.binding_hash, &binding) => Some(true),
            Stage::SignedIn {
                binding_hash,
                again_until,
                ..
            } if same(binding_hash, &binding) && now < *again_until => Some(true),
            _ => None,
        }
    }

    /// The login of the browser that claimed `code` with `binding`, once it is allowed. The same
    /// browser may ask again for a while, as when the answer was lost or two tabs ask, and gets the
    /// same login.
    pub fn collect(&self, code: &str, binding: &[u8], now: Instant) -> Collect {
        let (code, binding) = (hash(normalize(code).as_bytes()), hash(binding));
        let mut codes = self.live(now);
        let Some(live) = codes.iter_mut().find(|live| same(&live.code_hash, &code)) else {
            return Collect::Ended;
        };
        match &mut live.stage {
            Stage::Claimed(claim) if same(&claim.binding_hash, &binding) => Collect::Waiting,
            Stage::Allowed(claim) if same(&claim.binding_hash, &binding) => {
                let login = super::generate_token();
                live.stage = Stage::SignedIn {
                    binding_hash: binding,
                    again_until: now + COLLECT_GRACE,
                    login: login.clone(),
                };
                // The device that chose Allow still has to see how it ended.
                live.expires_at = now + CODE_LIFETIME;
                Collect::SignedIn { login, first: true }
            }
            Stage::SignedIn {
                binding_hash,
                again_until,
                login,
            } if same(binding_hash, &binding) && now < *again_until => Collect::SignedIn {
                login: login.clone(),
                first: false,
            },
            _ => Collect::Ended,
        }
    }
}

impl DeviceCode {
    fn is(&self, id: &str, owner: Option<&str>) -> bool {
        self.id == id && self.owner.as_deref() == owner
    }

    fn is_allowed(&self) -> bool {
        matches!(self.stage, Stage::Allowed(_) | Stage::SignedIn { .. })
    }
}

fn hash(value: &[u8]) -> [u8; 32] {
    Sha256::digest(value).into()
}

fn same(a: &[u8; 32], b: &[u8; 32]) -> bool {
    a.ct_eq(b).into()
}

/// People type a code in lower case, with or without its dash.
fn normalize(code: &str) -> String {
    code.chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

fn dashed(code: &str) -> String {
    let (start, end) = code.split_at(CODE_LEN / 2);
    format!("{start}-{end}")
}

/// The address another device can open: the published one, else the one this browser is on, unless
/// that only works on this computer or would be refused as plain HTTP.
fn device_address(state: &AppState, headers: &HeaderMap) -> Option<String> {
    if let Some(url) = state
        .remote_serve_url
        .as_ref()
        .and_then(|published| published.advertised())
    {
        return Some(url.trim_end_matches('/').to_string());
    }
    let origin = norm_origin(headers.get(header::ORIGIN)?.to_str().ok()?);
    let accepted = origin.starts_with("https://")
        || (state.allow_plaintext_remote && origin.starts_with("http://"));
    let host = norm_host(&authority_from_url(&origin)?);
    let host = host.trim_start_matches('[').trim_end_matches(']');
    (accepted && classify_host(host) != IpKind::Loopback).then_some(origin)
}

#[cfg(feature = "web")]
fn qr_svg(link: &str) -> Option<String> {
    use qrcode::render::svg::Color;

    let code = qrcode::QrCode::new(link.as_bytes()).ok()?;
    Some(
        code.render::<Color>()
            .quiet_zone(true)
            .dark_color(Color("#000"))
            .light_color(Color("#fff"))
            .build(),
    )
}

#[cfg(not(feature = "web"))]
fn qr_svg(_link: &str) -> Option<String> {
    None
}

type Owner = Option<Extension<AuthenticatedBrowserSession>>;

fn owner_id(owner: &Owner) -> Option<&str> {
    owner
        .as_ref()
        .map(|Extension(AuthenticatedBrowserSession(id))| id.as_str())
}

/// POST /api/login/device-codes (elevation-gated in the auth middleware)
pub async fn create_handler(
    State(state): State<Arc<AppState>>,
    owner: Owner,
    headers: HeaderMap,
) -> Response {
    if !state.browser_pairing_enabled() {
        return api_error_with_code_header(
            ApiErrorCode::DeviceCodeNeedsDashboard,
            "This Daemon does not serve the Web dashboard, so a browser pairing link would not open. Start a Daemon with the dashboard and try again.",
        );
    }
    if !state.login_manager.is_enabled() {
        return api_error_with_code_header(
            ApiErrorCode::DeviceCodeNeedsPassphrase,
            "Set a passphrase to add devices. Without one, every device shares one token and none can be signed out alone.",
        );
    }
    let Some(address) = device_address(&state, &headers) else {
        return api_error_with_code_header(
            ApiErrorCode::DeviceCodeUnreachable,
            "This dashboard's address only works on this computer.",
        );
    };
    let Some(NewCode { id, code }) = state
        .login_manager
        .start_device_code(owner_id(&owner))
        .await
    else {
        return super::api::api_error(
            StatusCode::UNAUTHORIZED,
            "login_required",
            "This device has signed out",
        );
    };
    tracing::info!(target: "auth.device_code", "made a code to add a device");
    let code = dashed(&code);
    // After `#`, so a server, a proxy log and a link preview never see it.
    let link = format!("{address}/login#code={code}");
    let mut response = Json(NewDeviceCode {
        id,
        code,
        address,
        qr_svg: qr_svg(&link),
        link,
        expires_in_secs: CODE_LIFETIME.as_secs(),
    })
    .into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// GET /api/login/device-codes/{id}
pub async fn status_handler(
    State(state): State<Arc<AppState>>,
    owner: Owner,
    Path(id): Path<String>,
) -> Response {
    match state
        .login_manager
        .device_codes
        .status(&id, owner_id(&owner), Instant::now())
    {
        Some(status) => Json(status).into_response(),
        None => ended(),
    }
}

/// POST /api/login/device-codes/{id}/allow (elevation-gated in the auth middleware)
pub async fn allow_handler(
    State(state): State<Arc<AppState>>,
    owner: Owner,
    Path(id): Path<String>,
) -> Response {
    if !state
        .login_manager
        .device_codes
        .allow(&id, owner_id(&owner), Instant::now())
    {
        return ended();
    }
    tracing::info!(target: "auth.device_code", "new device allowed");
    Json(serde_json::json!({ "ok": true })).into_response()
}

/// DELETE /api/login/device-codes/{id}
pub async fn close_handler(
    State(state): State<Arc<AppState>>,
    owner: Owner,
    Path(id): Path<String>,
) -> Response {
    let outcome = state
        .login_manager
        .device_codes
        .close(&id, owner_id(&owner), Instant::now());
    match outcome {
        CloseOutcome::Closed => {
            Json(serde_json::json!({ "ok": true, "state": "closed" })).into_response()
        }
        CloseOutcome::Missing => {
            Json(serde_json::json!({ "ok": true, "state": "ended" })).into_response()
        }
        CloseOutcome::AlreadyApproved(status) => {
            let state = match status {
                DeviceCodeStatus::Allowed => "allowed",
                DeviceCodeStatus::SignedIn => "signed_in",
                _ => unreachable!("close only reports approved statuses"),
            };
            Json(serde_json::json!({ "ok": false, "state": state })).into_response()
        }
    }
}

#[derive(Deserialize)]
pub struct ClaimRequest {
    code: String,
    device_binding_secret: String,
}

/// POST /api/login/device/claim, without sign-in: the code is the credential.
pub async fn claim_handler(
    State(state): State<Arc<AppState>>,
    caller: Option<Extension<CredentialFreeCaller>>,
    headers: HeaderMap,
    body: Result<Json<ClaimRequest>, JsonRejection>,
) -> Response {
    let Some(Extension(CredentialFreeCaller(ip))) = caller else {
        return local_owner();
    };
    let Ok(Json(request)) = body else {
        return bad_request();
    };
    let Some(binding) = decode_binding_secret(&request.device_binding_secret) else {
        return bad_request();
    };
    if let Some(remaining) = state
        .rate_limiter
        .check_locked(ip, AuthBudget::DeviceCode)
        .await
    {
        return rate_limited_response(remaining);
    }
    let number = state.login_manager.device_codes.claim(
        &request.code,
        &binding,
        user_agent(&headers),
        ip,
        Instant::now(),
    );
    let Some(number) = number else {
        let locked = state
            .rate_limiter
            .record_failure(ip, AuthBudget::DeviceCode)
            .await;
        tracing::warn!(target: "auth.device_code", %ip, locked, "device code refused");
        return ended();
    };
    state
        .rate_limiter
        .record_success(ip, AuthBudget::DeviceCode)
        .await;
    tracing::info!(target: "auth.device_code", %ip, "device code claimed; waiting for Allow");
    Json(serde_json::json!({ "number": number })).into_response()
}

#[derive(Deserialize)]
pub struct CollectRequest {
    code: String,
    device_binding_secret: String,
    /// Sign in. Without it the answer only says whether the device may: the login cookie is for
    /// every tab of the browser, so a tab that nobody waits in any more must not bring one.
    #[serde(default)]
    finish: bool,
}

/// POST /api/login/device/collect, without sign-in: the code and the binding secret that claimed it
/// are the credential.
pub async fn collect_handler(
    State(state): State<Arc<AppState>>,
    caller: Option<Extension<CredentialFreeCaller>>,
    headers: HeaderMap,
    body: Result<Json<CollectRequest>, JsonRejection>,
) -> Response {
    let Some(Extension(CredentialFreeCaller(ip))) = caller else {
        return local_owner();
    };
    let Ok(Json(request)) = body else {
        return bad_request();
    };
    let Some(binding) = decode_binding_secret(&request.device_binding_secret) else {
        return bad_request();
    };
    let waiting = || {
        let body = Json(serde_json::json!({ "ok": false }));
        (StatusCode::ACCEPTED, body).into_response()
    };
    if !request.finish {
        let codes = &state.login_manager.device_codes;
        return match codes.may_collect(&request.code, &binding, Instant::now()) {
            Some(true) => Json(serde_json::json!({ "ok": true })).into_response(),
            Some(false) => waiting(),
            None => ended(),
        };
    }
    let device = user_agent(&headers);
    match state
        .login_manager
        .sign_in_device(&request.code, &binding, ip, device)
        .await
    {
        Collect::Waiting => waiting(),
        Collect::SignedIn { login, first } => {
            if first {
                tracing::info!(target: "auth.device_code", %ip, "new device signed in");
                announce_login(&state, device);
            }
            // Each time: the first save may have failed, or still be on its way.
            state.login_manager.persist().await;
            login_response(&state, &login)
        }
        Collect::Ended => ended(),
    }
}

fn ended() -> Response {
    api_error_with_code_header(ApiErrorCode::DeviceCodeEnded, ENDED)
}

fn bad_request() -> Response {
    super::api::api_error(
        StatusCode::BAD_REQUEST,
        "bad_request",
        "Missing or invalid code or device_binding_secret",
    )
}

fn local_owner() -> Response {
    super::api::api_error(
        StatusCode::CONFLICT,
        "conflict",
        "Local owner authentication does not use browser login",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::login::LoginManager;
    use crate::server::push::PushState;
    #[cfg(feature = "web")]
    use crate::server::push::{login_binding, subscription_is_current};
    use crate::server::test_support;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;
    use tower::ServiceExt;

    const OWNER: Option<&str> = Some("owner");
    const PHONE: [u8; 32] = [1; 32];
    const OTHER: [u8; 32] = [2; 32];
    const ORIGIN: &str = "https://aoe.example.com";

    fn ip() -> IpAddr {
        "203.0.113.7".parse().unwrap()
    }

    fn started(now: Instant) -> (DeviceCodes, NewCode) {
        let codes = DeviceCodes::default();
        let new = codes.start(OWNER, now);
        (codes, new)
    }

    #[test]
    fn a_code_signs_in_only_the_device_that_claimed_it_once_and_after_allow() {
        let now = Instant::now();
        let (codes, new) = started(now);
        assert!(!codes.allow(&new.id, OWNER, now), "nothing to allow yet");

        let typed = dashed(&new.code).to_lowercase();
        let number = codes.claim(&typed, &PHONE, "phone", ip(), now);
        assert!(number.is_some());
        assert_eq!(codes.claim(&new.code, &OTHER, "other", ip(), now), None);
        assert_eq!(codes.claim(&new.code, &PHONE, "phone", ip(), now), number);

        // Another tab of the same browser holds another code, which Allow is not for.
        let unseen = codes.start(Some("another session"), now);
        codes
            .claim(&unseen.code, &PHONE, "phone", ip(), now)
            .unwrap();

        assert_eq!(codes.may_collect(&typed, &PHONE, now), Some(false));
        assert_eq!(codes.collect(&typed, &PHONE, now), Collect::Waiting);
        assert!(!codes.allow(&new.id, Some("another session"), now));
        assert!(codes.allow(&new.id, OWNER, now));
        // Closed, and a new code made, before its maker heard that Allow arrived.
        codes.close(&new.id, OWNER, now);
        codes.start(OWNER, now);
        assert_eq!(codes.collect(&unseen.code, &PHONE, now), Collect::Waiting);
        assert_eq!(codes.collect(&new.code, &OTHER, now), Collect::Ended);
        // Asking signs nobody in.
        assert_eq!(codes.may_collect(&new.code, &OTHER, now), None);
        assert_eq!(codes.may_collect(&typed, &PHONE, now), Some(true));
        assert_eq!(
            codes.status(&new.id, OWNER, now),
            Some(DeviceCodeStatus::Allowed)
        );
        assert!(matches!(
            codes.collect(&typed, &PHONE, now),
            Collect::SignedIn { first: true, .. }
        ));
        assert_eq!(codes.claim(&new.code, &PHONE, "phone", ip(), now), None);
        assert_eq!(
            codes.status(&new.id, OWNER, now),
            Some(DeviceCodeStatus::SignedIn)
        );
    }

    #[test]
    fn only_the_same_browser_may_collect_again_and_only_for_thirty_seconds() {
        let now = Instant::now();
        let (codes, new) = started(now);
        codes.claim(&new.code, &PHONE, "phone", ip(), now).unwrap();
        assert!(codes.allow(&new.id, OWNER, now));
        let collect = |browser, now| codes.collect(&new.code, browser, now);
        let Collect::SignedIn { login, first: true } = collect(&PHONE, now) else {
            panic!("allowed");
        };

        let late = now + COLLECT_GRACE - Duration::from_secs(1);
        assert_eq!(collect(&OTHER, late), Collect::Ended);
        assert_eq!(codes.may_collect(&new.code, &OTHER, late), None);
        // Another tab of that browser goes on to the same login.
        assert_eq!(codes.may_collect(&new.code, &PHONE, late), Some(true));
        let again = Collect::SignedIn {
            login: login.clone(),
            first: false,
        };
        codes.close_for_session("owner");
        assert_eq!(collect(&PHONE, late), again, "whoever allowed it left");
        let over = now + COLLECT_GRACE;
        assert_eq!(collect(&PHONE, over), Collect::Ended);
        assert_eq!(codes.may_collect(&new.code, &PHONE, over), None);
        codes.close_for_session(&login);
        assert_eq!(collect(&PHONE, late), Collect::Ended, "revoked");
    }

    #[test]
    fn a_code_ends_by_time_guesses_closing_replacing_and_sign_out() {
        type End = fn(&DeviceCodes, &NewCode, Instant) -> Instant;
        let ends: [(&str, End); 6] = [
            ("two minutes", |_, _, now| now + CODE_LIFETIME),
            ("wrong guesses", |codes, new, now| {
                for _ in 0..MAX_WRONG_GUESSES {
                    codes.claim("wrong", &OTHER, "", ip(), now);
                }
                assert_eq!(
                    codes.status(&new.id, OWNER, now),
                    Some(DeviceCodeStatus::TooManyGuesses)
                );
                now
            }),
            ("closed", |codes, new, now| {
                codes.close(&new.id, OWNER, now);
                now
            }),
            ("replaced", |codes, _, now| {
                codes.start(OWNER, now);
                now
            }),
            ("its maker signed out", |codes, _, now| {
                codes.close_for_session("owner");
                now
            }),
            ("everyone signed out", |codes, _, now| {
                codes.close_all();
                now
            }),
        ];
        for (why, end) in ends {
            let now = Instant::now();
            let (codes, new) = started(now);
            let after = end(&codes, &new, now);
            assert_eq!(
                codes.claim(&new.code, &PHONE, "", ip(), after),
                None,
                "{why}"
            );
        }

        // A claimed code waits two minutes for Allow, then ends too. Another maker's code leaves it be.
        let now = Instant::now();
        let (codes, new) = started(now);
        codes.start(None, now);
        codes.claim(&new.code, &PHONE, "", ip(), now).unwrap();
        let after = now + CODE_LIFETIME;
        assert!(!codes.allow(&new.id, OWNER, after));
        assert_eq!(codes.collect(&new.code, &PHONE, after), Collect::Ended);

        // So does an allowed one whose device only asked, because someone went back on it.
        let (codes, new) = started(now);
        codes.claim(&new.code, &PHONE, "", ip(), now).unwrap();
        assert!(codes.allow(&new.id, OWNER, now));
        assert_eq!(codes.may_collect(&new.code, &PHONE, now), Some(true));
        assert_eq!(codes.status(&new.id, OWNER, after), None);
        assert_eq!(codes.collect(&new.code, &PHONE, after), Collect::Ended);
    }

    #[test]
    fn close_distinguishes_a_live_code_from_a_missing_one() {
        let now = Instant::now();
        let (codes, new) = started(now);
        codes.claim(&new.code, &PHONE, "phone", ip(), now).unwrap();
        assert!(matches!(
            codes.close(&new.id, OWNER, now),
            CloseOutcome::Closed
        ));
        assert!(matches!(
            codes.close(&new.id, OWNER, now),
            CloseOutcome::Missing
        ));
    }

    #[test]
    fn a_code_of_one_terminal_view_leaves_the_code_of_another_alone() {
        let now = Instant::now();
        let codes = DeviceCodes::default();
        let first = codes.start(None, now);
        let second = codes.start(None, now);
        codes.claim(&first.code, &PHONE, "", ip(), now).unwrap();
        codes.start(None, now);
        assert!(codes.allow(&first.id, None, now));
        assert!(matches!(
            codes.collect(&first.code, &PHONE, now),
            Collect::SignedIn { .. }
        ));
        assert!(codes.claim(&second.code, &OTHER, "", ip(), now).is_some());
    }

    /// The logins as a Daemon that starts now finds them.
    fn restarted(passphrase: Option<&str>) -> LoginManager {
        LoginManager::with_persistence(passphrase, &crate::session::get_app_dir().unwrap())
    }

    struct Dashboard {
        state: Arc<AppState>,
        app: axum::Router,
    }

    impl Dashboard {
        fn new(passphrase: Option<&str>, origin: &str, read_only: bool) -> Self {
            Self::with_core_only(passphrase, origin, read_only, false)
        }

        fn with_core_only(
            passphrase: Option<&str>,
            origin: &str,
            read_only: bool,
            core_only: bool,
        ) -> Self {
            let host = norm_host(&authority_from_url(origin).unwrap());
            let push = PushState::init(&crate::session::get_app_dir().unwrap()).unwrap();
            let state = test_support::build_test_app_state_with_policy_configured(
                Vec::new(),
                vec![host],
                vec![origin.to_string()],
                None,
                |state| {
                    state.login_manager = Arc::new(restarted(passphrase));
                    state.read_only = read_only;
                    state.core_only = core_only;
                    state.push = Some(Arc::new(push));
                    state.push_enabled = true;
                },
            );
            let app = test_support::build_router_for_test(state.clone());
            Self { state, app }
        }

        /// A signed-in browser that has just confirmed the passphrase.
        async fn signed_in(&self) -> (String, [u8; 32]) {
            let binding = [9; 32];
            let session = self
                .state
                .login_manager
                .create_session(&binding, "203.0.113.5", "desktop")
                .await;
            self.state.login_manager.elevate_session(&session).await;
            (session, binding)
        }

        async fn send(
            &self,
            method: &str,
            path: &str,
            origin: &str,
            session: Option<(&str, &[u8; 32])>,
            body: serde_json::Value,
        ) -> (StatusCode, HeaderMap, serde_json::Value) {
            let mut request = axum::http::Request::builder()
                .method(method)
                .uri(path)
                .header("host", origin.split_once("://").unwrap().1)
                .header("origin", origin)
                .header("content-type", "application/json");
            if let Some((id, binding)) = session {
                request = request
                    .header("cookie", format!("aoe_session={id}"))
                    .header("x-aoe-device-binding", URL_SAFE_NO_PAD.encode(binding));
            }
            let mut request = request
                .body(axum::body::Body::from(body.to_string()))
                .unwrap();
            request.extensions_mut().insert(axum::extract::ConnectInfo(
                std::net::SocketAddr::from(([127, 0, 0, 1], 5555)),
            ));
            let response = self.app.clone().oneshot(request).await.unwrap();
            let (parts, body) = response.into_parts();
            let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
            let json = serde_json::from_slice(&bytes).unwrap_or_default();
            (parts.status, parts.headers, json)
        }
    }

    const CODES: &str = "/api/login/device-codes";
    const CLAIM: &str = "/api/login/device/claim";
    #[cfg(feature = "web")]
    const COLLECT: &str = "/api/login/device/collect";

    #[cfg(feature = "web")]
    #[tokio::test]
    #[serial_test::serial]
    async fn a_new_device_gets_its_own_sign_in_and_no_code_reaches_the_log() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let (_logs, logged) = crate::server::test_helpers::capture_logs();
        let dash = Dashboard::new(Some("example passphrase"), ORIGIN, false);
        let (maker, binding) = dash.signed_in().await;
        let desktop = Some((maker.as_str(), &binding));
        let none = serde_json::json!({});

        let (status, _, made) = dash
            .send("POST", CODES, ORIGIN, desktop, none.clone())
            .await;
        assert_eq!(status, StatusCode::OK, "{made}");
        let code = made["code"].as_str().unwrap();
        assert_eq!(made["link"], format!("{ORIGIN}/login#code={code}"));
        let one = format!("{CODES}/{}", made["id"].as_str().unwrap());

        let phone = serde_json::json!({
            "code": code,
            "device_binding_secret": URL_SAFE_NO_PAD.encode(PHONE),
        });
        let (status, _, claimed) = dash.send("POST", CLAIM, ORIGIN, None, phone.clone()).await;
        assert_eq!(status, StatusCode::OK, "{claimed}");
        let (_, _, seen) = dash.send("GET", &one, ORIGIN, desktop, none.clone()).await;
        assert_eq!(seen["state"], "claimed");
        assert_eq!(seen["number"], claimed["number"]);

        let mut finish = phone.clone();
        finish["finish"] = true.into();
        for early in [&phone, &finish] {
            let (status, headers, _) = dash
                .send("POST", COLLECT, ORIGIN, None, early.clone())
                .await;
            assert_eq!(status, StatusCode::ACCEPTED);
            assert!(headers.get("set-cookie").is_none(), "signed in too early");
        }
        let allow = format!("{one}/allow");
        let (status, ..) = dash
            .send("POST", &allow, ORIGIN, desktop, none.clone())
            .await;
        assert_eq!(status, StatusCode::OK);
        let manager = &dash.state.login_manager;
        let (status, headers, _) = dash.send("POST", COLLECT, ORIGIN, None, phone).await;
        assert_eq!(status, StatusCode::OK);
        assert!(headers.get("set-cookie").is_none(), "only asked");
        assert_eq!(manager.device_snapshot(None).await.len(), 1);
        let mut stranger = finish.clone();
        stranger["device_binding_secret"] = URL_SAFE_NO_PAD.encode(OTHER).into();
        let (status, ..) = dash.send("POST", COLLECT, ORIGIN, None, stranger).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        // The first answer is lost, so the phone asks again. So is the first save.
        let mut logins = Vec::new();
        for _ in 0..2 {
            let (status, headers, _) = dash
                .send("POST", COLLECT, ORIGIN, None, finish.clone())
                .await;
            assert_eq!(status, StatusCode::OK);
            let cookie = headers["set-cookie"].to_str().unwrap();
            let login = cookie.strip_prefix("aoe_session=").unwrap();
            let login = login.split(';').next().unwrap();
            let saved = restarted(Some("example passphrase"));
            assert!(saved.session_live(login).await);
            let file = crate::session::get_app_dir().unwrap();
            std::fs::remove_file(file.join("login_sessions.toml")).unwrap();
            logins.push(login.to_string());
        }
        let session = &logins[0];
        assert_eq!(session, &logins[1], "whichever answer comes last");
        assert_eq!(manager.device_snapshot(None).await.len(), 2);

        assert!(manager.validate_session(session, &PHONE).await);
        assert!(!manager.is_elevated(session).await);

        let endpoint = "https://push.example.com/phone";
        let subscribe = serde_json::json!({
            "endpoint": endpoint,
            "keys": { "p256dh": "key", "auth": "auth" },
        });
        let signed_in = Some((session.as_str(), &PHONE));
        let (status, ..) = dash
            .send("POST", "/api/push/subscribe", ORIGIN, signed_in, subscribe)
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let push = dash.state.push.as_ref().unwrap();
        let bound = push.store.get(endpoint).await.unwrap();
        assert_eq!(bound.login, Some(login_binding(session)));
        assert!(subscription_is_current(push, manager, &bound).await);

        assert!(manager.revoke_session(session).await);
        assert!(!manager.session_live(session).await);
        assert!(!subscription_is_current(push, manager, &bound).await);
        assert!(manager.session_live(&maker).await);
        let (status, ..) = dash.send("POST", COLLECT, ORIGIN, None, finish).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "revoked, so not again");

        let logged = String::from_utf8(logged.lock().unwrap().clone()).unwrap();
        assert_eq!(logged.matches("new device signed in").count(), 1);
        for secret in [code, &code.replace('-', ""), &URL_SAFE_NO_PAD.encode(PHONE)] {
            assert!(!logged.contains(secret), "a secret reached the log");
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn wrong_codes_lock_the_address_out_and_are_never_repeated_back() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let dash = Dashboard::new(Some("example passphrase"), ORIGIN, false);
        let guess = serde_json::json!({
            "code": "ZZZZ-ZZZZ",
            "device_binding_secret": URL_SAFE_NO_PAD.encode(PHONE),
        });
        let (status, _, body) = dash.send("POST", CLAIM, ORIGIN, None, guess.clone()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "device_code_ended");
        assert!(!body.to_string().contains("ZZZZ"));

        let client = "127.0.0.1".parse().unwrap();
        let limiter = &dash.state.rate_limiter;
        assert_eq!(
            limiter.failure_count(client, AuthBudget::DeviceCode).await,
            1
        );
        limiter.lock_for_test(client, AuthBudget::DeviceCode).await;
        let (status, ..) = dash.send("POST", CLAIM, ORIGIN, None, guess).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        let elsewhere = limiter.check_locked_any(client).await;
        assert_eq!(elsewhere, None, "signed-in browsers at that address go on");
    }

    #[cfg(feature = "web")]
    #[tokio::test]
    #[serial_test::serial]
    async fn a_code_needs_a_passphrase_an_address_and_a_writable_daemon() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        for (passphrase, origin, read_only, refusal) in [
            (None, ORIGIN, false, "device_code_needs_passphrase"),
            (
                Some("pw"),
                "http://localhost:8080",
                false,
                "device_code_unreachable",
            ),
            (Some("pw"), ORIGIN, true, "read_only"),
        ] {
            let dash = Dashboard::new(passphrase, origin, read_only);
            let (session, binding) = dash.signed_in().await;
            let session = Some((session.as_str(), &binding));
            let (status, _, body) = dash
                .send("POST", CODES, origin, session, serde_json::json!({}))
                .await;
            assert!(status.is_client_error());
            assert_eq!(body["error"], refusal);
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_core_only_daemon_refuses_to_make_a_browser_pairing_link() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let dash = Dashboard::with_core_only(Some("pw"), ORIGIN, false, true);
        let (session, binding) = dash.signed_in().await;
        let session = Some((session.as_str(), &binding));
        let (status, _, body) = dash
            .send("POST", CODES, ORIGIN, session, serde_json::json!({}))
            .await;
        assert!(status.is_client_error());
        assert_eq!(body["error"], "device_code_needs_dashboard");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn the_direct_endpoint_uses_the_same_browser_capability_as_runtime() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let dash = Dashboard::with_core_only(Some("pw"), ORIGIN, false, false);
        let (session, binding) = dash.signed_in().await;
        let session = Some((session.as_str(), &binding));
        let (_, _, info) = dash
            .send(
                "GET",
                "/api/runtime",
                ORIGIN,
                session,
                serde_json::json!({}),
            )
            .await;
        assert_eq!(
            info["browser_pairing"].as_bool(),
            Some(cfg!(feature = "web")),
            "{info}"
        );
        let (status, _, body) = dash
            .send("POST", CODES, ORIGIN, session, serde_json::json!({}))
            .await;
        if cfg!(feature = "web") {
            assert_eq!(status, StatusCode::OK, "{body}");
            assert!(body["link"].as_str().unwrap().contains("/login#code="));
        } else {
            assert_eq!(status, StatusCode::CONFLICT, "{body}");
            assert_eq!(body["error"], "device_code_needs_dashboard");
        }
    }
}
