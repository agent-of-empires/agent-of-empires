//! Sandbox image update status, pulls, and dismissal for the Web dashboard. Status is cached
//! per image so the banner and the wizard share one registry request; a pull runs detached, so
//! it keeps going when the page that started it closes.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use axum::extract::rejection::JsonRejection;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
// Tokio's, so tests can drive overlapping checks on a paused clock.
use tokio::time::Instant;

use super::{api_error, api_error_with_code_header, cityhall_block, read_only_block};
use crate::containers::image_pull::PullState;
use crate::containers::image_update::{self, ImageCheck};
use crate::containers::ContainerRuntime;
use crate::daemon::ApiErrorCode;
use crate::server::AppState;
use crate::session::ContainerRuntimeName;

/// Long enough that the banner and the wizard share a registry request, short enough that a
/// newly published image shows up within the hour.
const STATUS_TTL: Duration = Duration::from_secs(15 * 60);

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ImageState {
    Available { remote_digest: String },
    Current,
    Unknown { reason: &'static str },
    CheckFailed { error: String },
}

impl ImageState {
    fn from_check(result: anyhow::Result<ImageCheck>) -> Self {
        match result {
            Ok(ImageCheck::Available(update)) => ImageState::Available {
                remote_digest: update.remote_digest,
            },
            Ok(ImageCheck::Current) => ImageState::Current,
            Ok(ImageCheck::Unknown(reason)) => ImageState::Unknown {
                reason: reason.code(),
            },
            Err(error) => {
                tracing::warn!(target: "http.api.sandbox_image", "image check failed: {error:#}");
                ImageState::CheckFailed {
                    error: image_update::error_code(&error).to_string(),
                }
            }
        }
    }
}

/// A dismissal sticks only while the registry still serves the dismissed digest.
fn is_dismissed(state: &ImageState, dismissed_digest: Option<&str>) -> bool {
    matches!(state, ImageState::Available { remote_digest }
        if dismissed_digest == Some(remote_digest.as_str()))
}

/// One image as one Container runtime sees it, so switching runtimes can't reuse another's answer.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ImageKey {
    runtime: &'static str,
    image: String,
}

#[derive(Default)]
struct StatusCache {
    entries: HashMap<ImageKey, (Instant, ImageState)>,
    /// Bumped by a pull, so a check that began before it can't store its older answer.
    generations: HashMap<ImageKey, u64>,
}

impl StatusCache {
    /// A result whose check started after `not_before` (a fresh request), or one within the TTL.
    fn get(&self, key: &ImageKey, now: Instant, not_before: Option<Instant>) -> Option<ImageState> {
        let (started, state) = self.entries.get(key)?;
        let usable = match not_before {
            Some(not_before) => *started >= not_before,
            None => now.duration_since(*started) < STATUS_TTL,
        };
        usable.then(|| state.clone())
    }

    fn generation(&self, key: &ImageKey) -> u64 {
        self.generations.get(key).copied().unwrap_or(0)
    }

    /// Keeps a check that started at `started` in `generation`, unless a pull has run since.
    fn store(&mut self, key: &ImageKey, started: Instant, generation: u64, state: ImageState) {
        if self.generation(key) == generation {
            self.entries.insert(key.clone(), (started, state));
        }
    }

    fn invalidate(&mut self, key: &ImageKey) {
        self.entries.remove(key);
        *self.generations.entry(key.clone()).or_default() += 1;
    }
}

static STATUS: LazyLock<Mutex<StatusCache>> = LazyLock::new(Mutex::default);
/// The flight each key's dashboard waiter waits on. One per running pull, so repeated POSTs
/// don't each hold a blocking thread for the whole pull.
static DASHBOARD_WAITERS: LazyLock<Mutex<HashMap<ImageKey, u64>>> = LazyLock::new(Mutex::default);
/// One registry check per image and runtime at a time, so callers arriving together share it.
static CHECK_TURNS: LazyLock<Mutex<HashMap<ImageKey, Arc<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(Mutex::default);

async fn image_state(runtime: ContainerRuntimeName, key: ImageKey, fresh: bool) -> ImageState {
    image_state_with(key, fresh, move |image| async move {
        image_update::check_image(ContainerRuntime::from(runtime), &image).await
    })
    .await
}

async fn image_state_with<F, Fut>(key: ImageKey, fresh: bool, check: F) -> ImageState
where
    F: FnOnce(String) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = anyhow::Result<ImageCheck>> + Send,
{
    let requested_at = Instant::now();
    let turn = CHECK_TURNS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(key.clone())
        .or_default()
        .clone();
    // Detached so a closed page still caches the answer for the next caller.
    tokio::spawn(async move {
        let _turn = turn.lock().await;
        let (cached, generation) = {
            let cache = STATUS.lock().unwrap_or_else(|e| e.into_inner());
            let not_before = fresh.then_some(requested_at);
            (
                cache.get(&key, Instant::now(), not_before),
                cache.generation(&key),
            )
        };
        if let Some(state) = cached {
            return state;
        }
        let started = Instant::now();
        let state = ImageState::from_check(check(key.image.clone()).await);
        STATUS.lock().unwrap_or_else(|e| e.into_inner()).store(
            &key,
            started,
            generation,
            state.clone(),
        );
        state
    })
    .await
    .unwrap_or_else(|e| {
        tracing::error!(target: "http.api.sandbox_image", "image check task failed: {e}");
        ImageState::CheckFailed {
            error: "registry_bad_response".into(),
        }
    })
}

/// What the Daemon would sandbox with. Only these are checked or pulled, so a request can't
/// make the Daemon contact an arbitrary registry or pull an arbitrary image.
struct Configured {
    default_image: String,
    /// What each profile resolves to, for a request that names no image.
    profile_images: HashMap<String, String>,
    images: Vec<String>,
    runtime: ContainerRuntimeName,
    checks_enabled: bool,
    enabled_by_default: bool,
    allow_image_pull: bool,
    dismissed_digest: Option<String>,
}

impl Configured {
    fn key(&self, image: String) -> ImageKey {
        ImageKey {
            runtime: ContainerRuntime::from(self.runtime).display_name(),
            image,
        }
    }
}

/// Strict, so an unreadable config refuses the request rather than falling back to defaults,
/// whose pull gate is open.
fn load_configured() -> anyhow::Result<Configured> {
    let config = crate::session::Config::load()?;
    let default_image = config.sandbox.effective_image();
    let mut images = vec![default_image.clone()];
    let mut profile_images = HashMap::new();
    for profile in crate::session::list_profiles()? {
        match crate::session::resolve_config(&profile) {
            Ok(resolved) => {
                let image = resolved.sandbox.effective_image();
                if !images.contains(&image) {
                    images.push(image.clone());
                }
                profile_images.insert(profile, image);
            }
            // An unreadable profile only drops its image from what may be checked or pulled.
            Err(e) => {
                tracing::warn!(target: "http.api.sandbox_image", %profile, "skipping profile: {e:#}")
            }
        }
    }
    Ok(Configured {
        default_image,
        profile_images,
        images,
        runtime: config.sandbox.container_runtime,
        checks_enabled: config.updates.update_check_mode.is_enabled(),
        enabled_by_default: config.sandbox.on_by_default(),
        allow_image_pull: config.sandbox.allow_image_pull,
        dismissed_digest: config.app_state.dismissed_image_digest,
    })
}

async fn configured() -> Result<Configured, Response> {
    let loaded = tokio::task::spawn_blocking(load_configured)
        .await
        .unwrap_or_else(|e| Err(anyhow::anyhow!("loading config panicked: {e}")));
    loaded.map_err(|e| {
        tracing::error!(target: "http.api.sandbox_image", "reading the configuration failed: {e:#}");
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "config_unreadable",
            "Couldn't read the AoE configuration, so no sandbox image is checked or pulled",
        )
    })
}

/// A blank request is the automatic image, as everywhere an image resolves; with no image
/// named the launching `profile`'s image applies, else the global one.
fn resolve_image(
    configured: &Configured,
    requested: Option<&str>,
    profile: Option<&str>,
) -> Result<String, Response> {
    match requested.filter(|image| !image.trim().is_empty()) {
        None => Ok(profile
            .and_then(|profile| configured.profile_images.get(profile))
            .unwrap_or(&configured.default_image)
            .clone()),
        // The configured images are trimmed, as every sandbox image resolves.
        Some(image) if configured.images.iter().any(|i| i == image.trim()) => {
            Ok(image.trim().to_string())
        }
        Some(_) => Err(api_error_with_code_header(
            ApiErrorCode::UnknownImage,
            "Only a configured sandbox image can be checked or pulled",
        )),
    }
}

/// Why the dashboard can't pull, or None when it can.
fn pull_blocked(state: &AppState, configured: &Configured) -> Option<&'static str> {
    if state.read_only {
        Some("read_only")
    } else if state.cityhall_mode {
        Some("cityhall")
    } else if !configured.allow_image_pull {
        Some("disabled")
    } else {
        None
    }
}

fn pull_disabled() -> Response {
    api_error_with_code_header(
        ApiErrorCode::PullDisabled,
        "Pulling sandbox images for a client is off. Enable sandbox.allow_image_pull (Settings, local only).",
    )
}

/// The refusal for a create that asks to pull the latest `requested` image
/// (None means the default), or None when it may. Same gate as `sandbox_image_pull`.
pub(crate) async fn create_pull_refusal(
    state: &AppState,
    requested: Option<&str>,
    profile: Option<&str>,
) -> Option<Response> {
    if let Some(resp) = read_only_block(state).or_else(|| cityhall_block(state)) {
        return Some(resp);
    }
    let configured = match configured().await {
        Ok(configured) => configured,
        Err(resp) => return Some(resp),
    };
    if pull_blocked(state, &configured).is_some() {
        return Some(pull_disabled());
    }
    resolve_image(&configured, requested, profile).err()
}

fn runtime_key(runtime: &ContainerRuntime, image: &str) -> ImageKey {
    ImageKey {
        runtime: runtime.display_name(),
        image: image.to_string(),
    }
}

/// Drops `image`'s cached status after a pull the dashboard's job didn't run.
pub(crate) fn invalidate_status(runtime: &ContainerRuntime, image: &str) {
    STATUS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .invalidate(&runtime_key(runtime, image));
}

/// How many times `image`'s cached status has been invalidated.
#[cfg(test)]
pub(crate) fn status_generation_for_test(runtime: &ContainerRuntime, image: &str) -> u64 {
    STATUS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .generation(&runtime_key(runtime, image))
}

#[derive(Deserialize)]
pub struct ImageStatusQuery {
    image: Option<String>,
    /// The profile a blank `image` resolves for.
    profile: Option<String>,
    /// Skip the cache, as the wizard does when it opens.
    #[serde(default)]
    fresh: bool,
}

#[derive(Serialize)]
pub struct ImageStatusResponse {
    image: String,
    #[serde(flatten)]
    state: ImageState,
    dismissed: bool,
    /// False when update checks are off; the state is then `unknown` and no registry is asked.
    checks_enabled: bool,
    /// `sandbox.enabled_by_default`, or a sandboxed Session exists. The banner shows only then.
    sandbox_in_use: bool,
    pull: PullState,
    /// The running pull's id, read with `pull`, for a cancel to name it.
    #[serde(skip_serializing_if = "Option::is_none")]
    flight: Option<u64>,
    /// The id of the pull an outcome in `pull` is of, so a client can tell it from another's.
    #[serde(skip_serializing_if = "Option::is_none")]
    outcome_flight: Option<u64>,
    /// `read_only`, `cityhall` or `disabled` when the dashboard can't pull; `pull_command` is
    /// then what to run instead.
    pull_blocked: Option<&'static str>,
    pull_command: String,
    runtime: &'static str,
}

/// `GET /api/sandbox/image-status?image=<ref>&fresh=true`
pub async fn sandbox_image_status(
    State(state): State<Arc<AppState>>,
    Query(query): Query<ImageStatusQuery>,
) -> Response {
    let configured = match configured().await {
        Ok(configured) => configured,
        Err(resp) => return resp,
    };
    let image = match resolve_image(
        &configured,
        query.image.as_deref(),
        query.profile.as_deref(),
    ) {
        Ok(image) => image,
        Err(resp) => return resp,
    };
    let runtime = ContainerRuntime::from(configured.runtime);
    let key = configured.key(image.clone());
    let image_state = if configured.checks_enabled {
        image_state(configured.runtime, key.clone(), query.fresh).await
    } else {
        ImageState::Unknown {
            reason: "checks_off",
        }
    };
    let dismissed = is_dismissed(&image_state, configured.dismissed_digest.as_deref());
    let sandbox_in_use = configured.enabled_by_default
        || state
            .instances
            .read()
            .await
            .iter()
            .any(|i| i.is_sandboxed());
    let (pull, id) = runtime.pull_state_and_flight(&image);
    let (flight, outcome_flight) = split_flight(&pull, id);
    Json(ImageStatusResponse {
        pull,
        flight,
        outcome_flight,
        pull_blocked: pull_blocked(&state, &configured),
        pull_command: runtime.pull_command(&image),
        runtime: runtime.display_name(),
        image,
        state: image_state,
        dismissed,
        checks_enabled: configured.checks_enabled,
        sandbox_in_use,
    })
    .into_response()
}

#[derive(Deserialize)]
pub struct ImagePullBody {
    image: Option<String>,
    /// A cancel's flight, from `image-status` or the pull's reply.
    flight: Option<u64>,
}

/// No body names the default image; any other body must be a JSON `{image}`, and a cancel may
/// add or send only `flight`. A `Json` extractor can't tell an empty body from one sent without
/// a JSON content type.
fn requested_image(
    headers: &axum::http::HeaderMap,
    body: &[u8],
    takes_flight: bool,
) -> Result<(Option<String>, Option<u64>), Response> {
    if body.is_empty() {
        return Ok((None, None));
    }
    // Media types are case-insensitive, and parameters such as `charset` follow a `;`.
    let is_json = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|media| media.trim().eq_ignore_ascii_case("application/json"));
    // A body that names neither is malformed, not a request for the default.
    match serde_json::from_slice::<ImagePullBody>(body) {
        Ok(ImagePullBody { image, flight })
            if is_json
                && (takes_flight || flight.is_none())
                && (image.is_some() || flight.is_some()) =>
        {
            Ok((image, flight))
        }
        _ => Err(api_error(
            StatusCode::BAD_REQUEST,
            "invalid_body",
            if takes_flight {
                "Expected no body, or a JSON body like {\"image\": \"<configured image>\", \"flight\": <id>}"
            } else {
                "Expected no body, or a JSON body like {\"image\": \"<configured image>\"}"
            },
        )),
    }
}

/// The image a pull or cancel request names, and a cancel's flight, once the dashboard may pull.
async fn pull_request(
    state: &AppState,
    headers: &axum::http::HeaderMap,
    body: &[u8],
    takes_flight: bool,
) -> Result<(Configured, String, Option<u64>), Response> {
    if let Some(resp) = read_only_block(state).or_else(|| cityhall_block(state)) {
        return Err(resp);
    }
    let configured = configured().await?;
    if pull_blocked(state, &configured).is_some() {
        return Err(pull_disabled());
    }
    let (requested, flight) = requested_image(headers, body, takes_flight)?;
    let image = resolve_image(&configured, requested.as_deref(), None)?;
    Ok((configured, image, flight))
}

/// `POST /api/sandbox/image-pull`: starts at most one pull per image and returns at once;
/// `image-status` reports its progress. The pull keeps its 600 s runtime timeout.
pub async fn sandbox_image_pull(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let (configured, image, _) = match pull_request(&state, &headers, &body, false).await {
        Ok(request) => request,
        Err(resp) => return resp,
    };
    let key = configured.key(image.clone());
    let runtime = ContainerRuntime::from(configured.runtime);
    let mut waiters = DASHBOARD_WAITERS.lock().unwrap_or_else(|e| e.into_inner());
    // Joined under the map's lock, so two POSTs can't both add a waiter to one pull. Matched by
    // flight, so an entry left by a cancelled pull doesn't stand in for the next one.
    let running = runtime.running_pull_id(&image);
    let mut flight = running;
    if running.is_none() || waiters.get(&key) != running.as_ref() {
        // Registered now, so the next status read already sees it running.
        let waiter = runtime.join_pull(&image);
        let id = waiter.flight_id();
        flight = Some(id);
        waiters.insert(key.clone(), id);
        tokio::task::spawn_blocking(move || {
            // A pull the dashboard asked for is never cancelled by a create that joined it.
            // The status endpoint queries the completed pull; invalidate this cache either way.
            _ = waiter.wait(&tokio_util::sync::CancellationToken::new());
            STATUS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .invalidate(&key);
            let mut waiters = DASHBOARD_WAITERS.lock().unwrap_or_else(|e| e.into_inner());
            if waiters.get(&key) == Some(&id) {
                waiters.remove(&key);
            }
        });
    }
    drop(waiters);
    (
        StatusCode::ACCEPTED,
        Json(serde_json::json!({
            "image": image,
            "pull": PullState::Running(Default::default()),
            "flight": flight,
        })),
    )
        .into_response()
}

/// How long a Cancel waits for the killed pull to end; the kill itself takes at most 250 ms.
const CANCEL_BACKSTOP: Duration = Duration::from_secs(5);

/// `POST /api/sandbox/image-pull/cancel`, with image-pull's body plus an optional `flight`:
/// cancels the image's running pull for every waiter and answers with the state it ended in,
/// naming that pull as image-status does.
/// With `flight`, a different pull running is refused with `409 pull_replaced`, so a cancel
/// can't stop a pull that replaced the one the client saw. With no pull running it answers the
/// current state, so a repeat is harmless.
pub async fn sandbox_image_cancel(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let (configured, image, flight) = match pull_request(&state, &headers, &body, true).await {
        Ok(request) => request,
        Err(resp) => return resp,
    };
    let runtime = ContainerRuntime::from(configured.runtime);
    let cancelled = tokio::task::spawn_blocking({
        let image = image.clone();
        move || runtime.cancel_pull(&image, flight, CANCEL_BACKSTOP)
    })
    .await;
    let (pull, flight) = match cancelled {
        Ok(Ok(answer)) => answer,
        Ok(Err(crate::containers::image_pull::Replaced)) => {
            return api_error_with_code_header(
                ApiErrorCode::PullReplaced,
                "That download already ended and another one is running, so nothing was cancelled",
            );
        }
        Err(_) => ContainerRuntime::from(configured.runtime).pull_state_and_flight(&image),
    };
    let (flight, outcome_flight) = split_flight(&pull, flight);
    let mut answer = serde_json::json!({ "image": image, "pull": pull });
    for (field, id) in [("flight", flight), ("outcome_flight", outcome_flight)] {
        if let Some(id) = id {
            answer[field] = id.into();
        }
    }
    Json(answer).into_response()
}

/// A pull's id as the two fields a client reads: `flight` while it runs, which a cancel names,
/// and `outcome_flight` once it ended. Apart, so a client that doesn't know a newer state can
/// still tell from `flight` whether that pull runs.
fn split_flight(pull: &PullState, id: Option<u64>) -> (Option<u64>, Option<u64>) {
    match pull {
        PullState::Running(_) => (id, None),
        PullState::Done { .. } | PullState::Cancelled | PullState::Failed { .. } => (None, id),
        PullState::Idle | PullState::Unknown => (None, None),
    }
}

#[derive(Deserialize)]
pub struct ImageDismissBody {
    digest: String,
}

/// The only form a registry digest, and so `is_dismissed`, can match.
fn is_sha256_digest(digest: &str) -> bool {
    digest.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// `POST /api/sandbox/image-dismiss`: snoozes the update for this remote digest, for the
/// dashboard and the TUI alike.
pub async fn sandbox_image_dismiss(
    State(state): State<Arc<AppState>>,
    body: Result<Json<ImageDismissBody>, JsonRejection>,
) -> Response {
    if let Some(resp) = read_only_block(&state).or_else(|| cityhall_block(&state)) {
        return resp;
    }
    let digest = match body {
        Ok(Json(body)) if is_sha256_digest(&body.digest) => body.digest,
        _ => {
            return api_error(
                StatusCode::BAD_REQUEST,
                "invalid_digest",
                "Expected a sha256 image digest",
            )
        }
    };
    let stored = digest.clone();
    let result = tokio::task::spawn_blocking(move || {
        crate::session::update_app_state(|app| app.dismissed_image_digest = Some(stored))
    })
    .await;
    match result {
        Ok(Ok(())) => {
            tracing::debug!(target: "containers.image", %digest, "image update dismissed");
            Json(serde_json::json!({ "dismissed_image_digest": digest })).into_response()
        }
        Ok(Err(e)) => {
            tracing::warn!(target: "http.api.sandbox_image", "dismissing image update failed: {e}");
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "save_failed",
                "Failed to persist the dismissal",
            )
        }
        Err(e) => {
            tracing::error!(target: "http.api.sandbox_image", "dismissing image update panicked: {e}");
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "Internal server error",
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;

    async fn json(resp: Response) -> (StatusCode, serde_json::Value) {
        let status = resp.status();
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&body).unwrap())
    }

    /// image-status and image-pull name the running flight, and a cancel naming an earlier one
    /// is refused with `409 pull_replaced`, leaving the pull that replaced it running. An
    /// outcome names the pull it is of as `outcome_flight`, in image-status and in a cancel's
    /// answer.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_cancel_naming_an_ended_flight_is_refused_and_leaves_the_new_pull() {
        use crate::containers::image_pull;
        const IMAGE: &str = "aoe-test/cancel-flight:latest";
        let _app = crate::session::test_support::isolate_app_dir();
        crate::session::update_config(|c| {
            c.updates.update_check_mode = crate::session::config::UpdateCheckMode::Off;
            c.sandbox.allow_image_pull = true;
            c.sandbox.default_image = Some(IMAGE.into());
        })
        .unwrap();
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        let runtime = ContainerRuntime::from(ContainerRuntimeName::default());
        let pull_key = image_pull::PullKey {
            runtime: runtime.display_name(),
            image: IMAGE.into(),
        };
        let status = || {
            let state = state.clone();
            async move {
                let resp = sandbox_image_status(
                    State(state),
                    Query(ImageStatusQuery {
                        image: None,
                        profile: None,
                        fresh: false,
                    }),
                )
                .await;
                json(resp).await.1
            }
        };
        let status_flight = || async { status().await["flight"].as_u64() };
        let cancel = |flight: u64| {
            let mut headers = axum::http::HeaderMap::new();
            headers.insert(
                axum::http::header::CONTENT_TYPE,
                "application/json".parse().unwrap(),
            );
            let body = serde_json::json!({ "image": IMAGE, "flight": flight }).to_string();
            sandbox_image_cancel(State(state.clone()), headers, body.into())
        };

        let first = image_pull::join_with(pull_key.clone(), |pull| {
            pull.installed(Some("sha256:first".into()));
            Ok(())
        });
        let stale = first.flight_id();
        first
            .wait(&tokio_util::sync::CancellationToken::new())
            .unwrap();
        assert_eq!(status_flight().await, None, "an ended pull has no flight");
        assert_eq!(
            status().await["outcome_flight"].as_u64(),
            Some(stale),
            "an ended pull's outcome doesn't name its pull"
        );
        assert_eq!(
            status().await["pull"],
            serde_json::json!({ "state": "done", "digest": "sha256:first" }),
            "a Done doesn't name what it installed"
        );
        let second = image_pull::join_with(pull_key.clone(), |pull| {
            image_pull::until_killed(pull.kill)?;
            Err(crate::containers::error::DockerError::Cancelled(
                "pull".into(),
            ))
        });
        let current = second.flight_id();
        assert_eq!(status_flight().await, Some(current));
        let (code, body) = json(
            sandbox_image_pull(
                State(state.clone()),
                axum::http::HeaderMap::new(),
                axum::body::Bytes::new(),
            )
            .await,
        )
        .await;
        assert_eq!(code, StatusCode::ACCEPTED);
        assert_eq!(
            body["flight"].as_u64(),
            Some(current),
            "image-pull joined it"
        );

        let resp = cancel(stale).await;
        assert_eq!(
            resp.headers()
                .get(crate::daemon::ERROR_CODE_HEADER)
                .and_then(|v| v.to_str().ok()),
            Some("pull_replaced")
        );
        let (code, body) = json(resp).await;
        assert_eq!(
            (code, body["error"].as_str()),
            (StatusCode::CONFLICT, Some("pull_replaced"))
        );
        assert_eq!(status_flight().await, Some(current), "the new pull runs on");

        let (code, body) = json(cancel(current).await).await;
        assert_eq!(code, StatusCode::OK, "{body}");
        assert_eq!(body["pull"]["state"], "cancelled");
        assert_eq!(
            (body["flight"].as_u64(), body["outcome_flight"].as_u64()),
            (None, Some(current)),
            "the cancel's answer doesn't name the pull it cancelled"
        );
        assert_eq!(
            status().await["outcome_flight"].as_u64(),
            Some(current),
            "the replacement's outcome doesn't name it"
        );
        drop(second);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn an_unreadable_configuration_refuses_status_and_pull() {
        // An image no other test pulls, so its pull state can only come from this test.
        const IMAGE: &str = "aoe-test/unreadable-config:latest";
        let _app = crate::session::test_support::isolate_app_dir();
        crate::session::update_config(|c| {
            c.sandbox.allow_image_pull = false;
            c.sandbox.default_image = Some(IMAGE.into());
        })
        .unwrap();
        let runtime = ContainerRuntime::from(ContainerRuntimeName::default());
        let dir = crate::session::get_app_dir().unwrap();
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        // (file made unreadable, what it breaks)
        for (file, label) in [
            ("state.toml", "malformed state.toml under a disabled gate"),
            ("config.toml", "malformed config.toml"),
        ] {
            let path = dir.join(file);
            let original = std::fs::read_to_string(&path).unwrap_or_default();
            std::fs::write(&path, "not = [valid").unwrap();
            let pull = sandbox_image_pull(
                State(state.clone()),
                axum::http::HeaderMap::new(),
                axum::body::Bytes::new(),
            )
            .await;
            let (code, body) = json(pull).await;
            assert_eq!(
                (code, body["error"].as_str()),
                (StatusCode::INTERNAL_SERVER_ERROR, Some("config_unreadable")),
                "{label}"
            );
            let status = sandbox_image_status(
                State(state.clone()),
                Query(ImageStatusQuery {
                    image: None,
                    profile: None,
                    fresh: false,
                }),
            )
            .await;
            assert_eq!(
                status.status(),
                StatusCode::INTERNAL_SERVER_ERROR,
                "{label}"
            );
            assert_eq!(
                runtime.pull_state(IMAGE),
                PullState::Idle,
                "{label}: no pull started"
            );
            std::fs::write(&path, original).unwrap();
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn status_gate_refusals_and_dismissal_without_contacting_a_registry() {
        let _app = crate::session::test_support::isolate_app_dir();
        crate::session::update_config(|c| {
            c.updates.update_check_mode = crate::session::config::UpdateCheckMode::Off;
            c.sandbox.allow_image_pull = false;
        })
        .unwrap();
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        let status = |image: Option<&str>| {
            sandbox_image_status(
                State(state.clone()),
                Query(ImageStatusQuery {
                    image: image.map(String::from),
                    profile: None,
                    fresh: false,
                }),
            )
        };

        let (code, body) = json(status(None).await).await;
        assert_eq!(code, StatusCode::OK);
        let default_image = crate::session::Config::load_or_warn()
            .sandbox
            .effective_image();
        assert_eq!(body["image"], default_image.as_str());
        // Checks off: no registry request, and never "current".
        assert_eq!(body["state"], "unknown");
        assert_eq!(body["reason"], "checks_off");
        assert_eq!(body["checks_enabled"], false);
        assert_eq!(body["sandbox_in_use"], false);
        assert_eq!(body["pull_blocked"], "disabled");
        assert!(
            body["pull_command"]
                .as_str()
                .unwrap()
                .ends_with(&format!(" {default_image}")),
            "{body}"
        );

        let (code, _) = json(status(Some("evil.example/x:latest")).await).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "only configured images");

        let pull = |state: Arc<AppState>| {
            sandbox_image_pull(
                State(state),
                axum::http::HeaderMap::new(),
                axum::body::Bytes::new(),
            )
        };
        let resp = pull(state.clone()).await;
        assert_eq!(
            resp.headers()
                .get(crate::daemon::ERROR_CODE_HEADER)
                .and_then(|v| v.to_str().ok()),
            Some("pull_disabled"),
            "a pull_disabled refusal didn't set the code header"
        );
        let (code, body) = json(resp).await;
        assert_eq!(
            (code, body["error"].as_str()),
            (StatusCode::FORBIDDEN, Some("pull_disabled"))
        );

        let read_only =
            crate::server::test_support::build_test_app_state_configured(Vec::new(), |state| {
                state.read_only = true
            });
        let (code, body) = json(pull(read_only.clone()).await).await;
        assert_eq!(
            (code, body["error"].as_str()),
            (StatusCode::FORBIDDEN, Some("read_only"))
        );

        let dismiss = |state: Arc<AppState>, digest: &str| {
            sandbox_image_dismiss(
                State(state),
                Ok(Json(ImageDismissBody {
                    digest: digest.into(),
                })),
            )
        };
        let digest = format!("sha256:{}", "0a".repeat(32));
        let (code, _) = json(dismiss(read_only, &digest).await).await;
        assert_eq!(code, StatusCode::FORBIDDEN);
        for bad in [
            "not-a-digest".to_string(),
            "sha256:abc".to_string(),
            format!("sha256:{}", "0A".repeat(32)),
            format!("sha256:{}", "0g".repeat(32)),
            format!("{digest}0"),
        ] {
            let (code, _) = json(dismiss(state.clone(), &bad).await).await;
            assert_eq!(code, StatusCode::BAD_REQUEST, "{bad}");
        }
        let (code, _) = json(dismiss(state.clone(), &digest).await).await;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(
            crate::session::Config::load_or_warn()
                .app_state
                .dismissed_image_digest
                .as_deref(),
            Some(digest.as_str())
        );
    }

    #[test]
    fn a_blank_request_is_the_launching_profiles_image() {
        let configured = Configured {
            default_image: "global:1".to_string(),
            profile_images: HashMap::from([("work".to_string(), "work:2".to_string())]),
            images: vec!["global:1".to_string(), "work:2".to_string()],
            runtime: ContainerRuntimeName::Docker,
            checks_enabled: true,
            enabled_by_default: true,
            allow_image_pull: true,
            dismissed_digest: None,
        };
        for (requested, profile, expected) in [
            (Some(""), None, "global:1"),
            (Some("  "), Some("work"), "work:2"),
            (None, Some("work"), "work:2"),
            (None, Some("gone"), "global:1"),
            (Some(""), Some("work"), "work:2"),
            (Some("global:1"), Some("work"), "global:1"),
        ] {
            assert_eq!(
                resolve_image(&configured, requested, profile)
                    .ok()
                    .as_deref(),
                Some(expected),
                "{requested:?} for {profile:?}"
            );
        }
    }
}
