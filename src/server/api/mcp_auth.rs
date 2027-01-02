use std::future::Future;
use std::ops::ControlFlow;
use std::path::PathBuf;
use std::sync::Arc;

use axum::{
    extract::{Extension, Path, Query, State},
    http::{header, StatusCode},
    response::{Html, IntoResponse, Response},
    Json,
};
use serde::Deserialize;

use super::mcp::{
    internal_error, non_empty, profile_not_found, project_not_found, registered_project,
    require_listed_profile, resolve_agent, resolve_mcp_store, JsonBody,
};
use super::mutation_guard::ElevatedMutationGuard;
use super::{api_error, api_error_with_code_header, AppState};
use crate::daemon::{
    ApiErrorCode, McpLoginAction, McpLoginAttemptState, McpLoginAttemptStatus, McpLoginComplete,
    McpLoginCompleted, McpLoginList, McpLoginStart, McpLoginStarted, McpLoginSummary,
    McpLoginSupport, McpLoginUnusedReason, McpLogoutResult, McpRedirectMode, McpRedirectRequest,
};
use crate::mcp_oauth::OAuthError;
use crate::plugin::native_data;
use crate::server::auth::{CallerAddress, CredentialFreeCaller};
use crate::server::mcp_auth::{AttemptStatus, CallbackInput, Completed, LoginError, RedirectMode};
use crate::server::mcp_probe::{Probe, ProbeReason};
use crate::session::mcp::mcp_auth::{
    login_url, project_scope, LoginUsageCheck, McpAuthKey, McpAuthKeyError, McpAuthKeyId,
    McpLoginIneligible,
};
use crate::session::mcp::mcp_auth_store::StoredLoginSummary;
use crate::session::mcp::mcp_model::{self, McpProvenance, NativeInput, ResolvedMcpServer};
use crate::session::mcp::mcp_toggle::{self, McpToggles};

macro_rules! dashboard_mcp_path {
    () => {
        "/settings/mcp"
    };
}

macro_rules! callback_document {
    ($refresh:expr, $body:expr) => {
        concat!(
            "<!doctype html><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">",
            $refresh,
            "<title>Agent of Empires</title>",
            $body
        )
    };
}

macro_rules! back_to_dashboard {
    ($message:expr) => {
        callback_document!(
            concat!(
                "<meta http-equiv=\"refresh\" content=\"0;url=",
                dashboard_mcp_path!(),
                "\">"
            ),
            concat!(
                "<p>",
                $message,
                " <a href=\"",
                dashboard_mcp_path!(),
                "\">Return to Agent of Empires</a>.</p>"
            )
        )
    };
}

const LOGIN_DONE_PAGE: &str = back_to_dashboard!("MCP login complete.");
const LOGIN_UNCONFIRMED_PAGE: &str =
    back_to_dashboard!("MCP login saved, but the MCP server could not be reached to confirm it.");
const LOGIN_IN_PROGRESS_PAGE: &str = callback_document!(
    "<meta http-equiv=\"refresh\" content=\"2\">",
    "<p>Finishing the MCP login. This page reloads on its own.</p>"
);
const LOGIN_FAILED_PAGE: &str = callback_document!(
    "",
    "<p>MCP login failed. Close this tab and start the login again from Agent of Empires.</p>"
);

fn invalid_body() -> Response {
    api_error(
        StatusCode::BAD_REQUEST,
        "invalid_body",
        "request body is not a valid MCP login request",
    )
}

fn server_not_found(name: &str) -> Response {
    api_error_with_code_header(
        ApiErrorCode::McpServerNotFound,
        format!("No effective MCP server named \"{}\"", name.escape_debug()),
    )
}

fn server_unsupported(
    name: &str,
    provenance: &McpProvenance,
    reason: &McpLoginIneligible,
) -> Response {
    let code = ApiErrorCode::McpServerUnsupported;
    let mut payload = serde_json::json!({
        "error": code.as_str(),
        "message": format!(
            "MCP server \"{}\" has no login: only an http server without an Authorization header can log in",
            name.escape_debug()
        ),
        "provenance": provenance.label(),
        "reason": reason.reason_code(),
    });
    match reason {
        McpLoginIneligible::AuthorizationHeader(headers) => {
            payload["headers"] = serde_json::json!(headers);
        }
        McpLoginIneligible::Transport(transport) => {
            payload["transport"] = serde_json::Value::String((*transport).to_string());
        }
        McpLoginIneligible::Url(_) => {}
    }
    (code.status(), code.header(), Json(payload)).into_response()
}

fn agent_native(name: &str, agent: &str) -> Response {
    let code = ApiErrorCode::McpServerNotOwned;
    (
        code.status(),
        code.header(),
        Json(serde_json::json!({
            "error": code.as_str(),
            "message": format!(
                "MCP server \"{}\" comes from {}'s own config; aoe only logs in to servers it owns. Add it to aoe's mcp.json or log in with the agent",
                name.escape_debug(),
                agent.escape_debug()
            ),
            "agent": agent,
        })),
    )
        .into_response()
}

pub(super) struct LoginTarget {
    pub id: McpAuthKeyId,
    pub url: String,
}

pub(super) fn login_target(server: &ResolvedMcpServer) -> Option<LoginTarget> {
    if !matches!(
        server.provenance,
        McpProvenance::Global | McpProvenance::Profile { .. }
    ) {
        return None;
    }
    let url = login_url(&server.def).ok()?;
    McpAuthKey::new(&server.provenance, None, &server.def.name, url)
        .ok()
        .map(|key| LoginTarget {
            id: key.id(),
            url: url.to_string(),
        })
}

const REFRESH_PROBE_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

pub(super) async fn annotate_login_state(
    state: &AppState,
    body: &mut serde_json::Value,
    rows: Vec<(&'static str, usize, LoginTarget)>,
    refresh: bool,
    only: Option<&str>,
) {
    let manager = state.mcp_auth.clone();
    let stored: Option<std::collections::HashSet<McpAuthKeyId>> = match tokio::task::spawn_blocking(
        {
            let manager = manager.clone();
            move || manager.logins()
        },
    )
    .await
    {
        Ok(Ok(logins)) => Some(logins.into_iter().map(|login| login.id).collect()),
        Ok(Err(error)) => {
            tracing::warn!(target: "http.api", error = %error, "reading the MCP login store failed");
            None
        }
        Err(error) => {
            tracing::warn!(target: "http.api", error = %error, "reading the MCP login store did not finish");
            None
        }
    };
    let probes = futures_util::future::join_all(rows.iter().map(|(_, _, target)| {
        let manager = manager.clone();
        let logged_in = stored.as_ref().map(|stored| stored.contains(&target.id));
        let probe_now = refresh && only.is_none_or(|only| only == target.id.as_str());
        async move {
            let Some(logged_in) = logged_in else {
                return Some(Probe {
                    support: McpLoginSupport::Unknown,
                    reason: Some(ProbeReason::StoreUnreadable),
                });
            };
            if logged_in {
                return None;
            }
            Some(if probe_now {
                manager
                    .login_support(&target.id, &target.url, true, REFRESH_PROBE_WAIT)
                    .await
            } else {
                manager.cached_login_support(&target.id)
            })
        }
    }))
    .await;
    for ((section, index, target), probe) in rows.into_iter().zip(probes) {
        let row = &mut body[section][index];
        row["loginId"] = target.id.as_str().into();
        let action = match probe {
            None => McpLoginAction::LogInAgain,
            Some(probe) => {
                row["loginSupport"] = serde_json::to_value(probe.support).unwrap_or_default();
                if let Some(reason) = probe.reason {
                    row["loginSupportReason"] = reason.as_str().into();
                }
                match probe.support {
                    McpLoginSupport::Required => McpLoginAction::LogIn,
                    McpLoginSupport::NotRequired => McpLoginAction::None,
                    McpLoginSupport::Unknown => McpLoginAction::CheckLogin,
                }
            }
        };
        row["loginAction"] = serde_json::to_value(action).unwrap_or_default();
    }
}

fn login_error_code(error: &LoginError) -> Option<ApiErrorCode> {
    match error {
        LoginError::OAuth(OAuthError::NotProtected) => Some(ApiErrorCode::McpServerNoLoginNeeded),
        LoginError::UnknownAttempt | LoginError::NotLoggedIn => {
            Some(ApiErrorCode::McpLoginNotFound)
        }
        LoginError::Expired => Some(ApiErrorCode::McpLoginExpired),
        LoginError::StateMismatch | LoginError::InvalidCallback(_) => {
            Some(ApiErrorCode::McpLoginInvalid)
        }
        LoginError::OAuth(_)
        | LoginError::Denied
        | LoginError::VerificationRejected
        | LoginError::RevocationFailed(_) => Some(ApiErrorCode::McpAuthFailed),
        LoginError::Store(_) => None,
    }
}

fn login_error(error: LoginError) -> Response {
    match login_error_code(&error) {
        Some(code) => api_error_with_code_header(code, error.to_string()),
        None => {
            tracing::warn!(target: "http.api", "reading or writing the MCP login store failed");
            internal_error()
        }
    }
}

fn project_required(name: &str) -> Response {
    api_error_with_code_header(
        ApiErrorCode::McpProjectRequired,
        format!(
            "MCP server \"{}\" comes from a project's .mcp.json; name its project",
            name.escape_debug()
        ),
    )
}

fn pick(
    effective: Vec<ResolvedMcpServer>,
    project: Option<&std::path::Path>,
    name: &str,
    provenance: Option<&str>,
) -> Result<(McpAuthKey, String), Response> {
    let (named, others): (Vec<_>, Vec<_>) = effective
        .into_iter()
        .filter(|server| server.def.name == name)
        .partition(|server| provenance.is_some_and(|chosen| chosen == server.provenance.label()));
    let server = named
        .into_iter()
        .chain(others)
        .next()
        .ok_or_else(|| server_not_found(name))?;
    if let McpProvenance::AgentNative { agent } | McpProvenance::KeptOnRemoval { agent } =
        &server.provenance
    {
        return Err(agent_native(name, agent));
    }
    if provenance.is_some_and(|chosen| chosen != server.provenance.label()) {
        return Err(server_not_found(name));
    }
    let url = match login_url(&server.def) {
        Ok(url) => url,
        Err(reason) => return Err(server_unsupported(name, &server.provenance, &reason)),
    };
    let project = matches!(server.provenance, McpProvenance::ProjectLocal)
        .then_some(project)
        .flatten();
    let key =
        McpAuthKey::new(&server.provenance, project, name, url).map_err(|error| match error {
            McpAuthKeyError::ProjectRequired => project_required(name),
            McpAuthKeyError::ProjectRootUnreadable => project_not_found(),
            other => server_unsupported(name, &server.provenance, &McpLoginIneligible::Url(other)),
        })?;
    Ok((key, url.to_string()))
}

#[derive(PartialEq, Eq)]
struct LoginSelection {
    profile: Option<String>,
    profile_identity: Option<(u64, u64)>,
    project: Option<PathBuf>,
    agent: String,
    cwd: PathBuf,
    provider: Option<native_data::McpSnapshot>,
}

impl LoginSelection {
    fn capture(
        request: &McpLoginStart,
        served: &str,
    ) -> Result<(Self, Option<crate::session::Storage>), Response> {
        let profile = non_empty(request.profile.as_deref().unwrap_or(served).to_owned());
        let name = profile.as_deref();
        if let Some(name) = name.filter(|_| request.profile.is_some()) {
            require_listed_profile(name)?;
        }
        let project = request
            .project
            .as_deref()
            .map(|path| registered_project(name, path))
            .transpose()?
            .map(|project| PathBuf::from(project.path));
        let cwd = match &project {
            Some(path) => path.clone(),
            None => crate::session::get_app_dir().map_err(|_| internal_error())?,
        };
        let agent = resolve_agent(name.unwrap_or_default(), request.agent.clone());
        let provider = native_data::surface_mcp_snapshot(&agent, name, Some(&cwd));
        let binding = provider.as_ref().and_then(|_| {
            crate::session::Storage::open_reference(&crate::session::config::effective_profile(
                name.unwrap_or_default(),
            ))
            .ok()
        });
        let profile_identity = binding
            .as_ref()
            .and_then(|storage| storage.bound_profile_identity().ok());
        Ok((
            Self {
                profile,
                profile_identity,
                project,
                agent,
                cwd,
                provider,
            },
            binding,
        ))
    }

    fn require_current(&self, request: &McpLoginStart, served: &str) -> Result<(), Response> {
        if request.profile.is_none() && self.profile.as_deref().unwrap_or_default() != served {
            return Err(profile_not_found(
                self.profile.as_deref().unwrap_or_default(),
            ));
        }
        if Self::capture(request, served)?.0 != *self {
            return Err(login_selection_changed());
        }
        Ok(())
    }

    fn pick(
        self,
        request: McpLoginStart,
        provider: Option<anyhow::Result<mcp_model::NativeRead>>,
    ) -> Result<(McpAuthKey, String), Response> {
        let profile = self.profile.as_deref();
        let project = self.project.as_deref();
        let toggles = mcp_toggle::load_toggle_layers(&McpToggles::new(), profile, project);
        let session_env = mcp_model::session_env_for_discovery(profile);
        let mut effective = mcp_model::resolve_effective(
            &self.agent,
            profile,
            &self.cwd,
            &self.cwd,
            &NativeInput {
                session_env: &session_env,
                config_override: None,
                provider: provider.as_ref(),
            },
            &toggles,
        );
        effective.extend(mcp_model::resolve_disabled(profile, &toggles));
        if let Some(Err(error)) = &provider {
            if !effective
                .iter()
                .any(|found| found.def.name == request.server)
            {
                return Err(api_error_with_code_header(
                    ApiErrorCode::McpServerNotFound,
                    crate::session::mcp::mcp_overrides::unchecked(
                        &request.server,
                        &self.agent,
                        error,
                    ),
                ));
            }
        }
        pick(
            effective,
            project,
            &request.server,
            request.provenance.as_deref(),
        )
    }
}

fn login_selection_changed() -> Response {
    api_error(
        StatusCode::CONFLICT,
        "mcp_login_selection_changed",
        "The MCP sign-in selection changed. Start the sign-in again.",
    )
}

async fn resolve_key(
    state: &AppState,
    request: McpLoginStart,
) -> Result<(McpAuthKey, String), Response> {
    if request.project.is_none()
        && request.provenance.as_deref() == Some(&McpProvenance::ProjectLocal.label())
    {
        return Err(project_required(&request.server));
    }
    let route = state
        .blocking_on_served_profile(move |served| {
            let (selected, binding) = LoginSelection::capture(&request, served)?;
            Ok::<_, Response>(if selected.provider.is_some() {
                ControlFlow::Continue((selected, binding, request))
            } else {
                // The built-in reader needs no unlocked phase.
                ControlFlow::Break(selected.pick(request, None))
            })
        })
        .await
        .map_err(|_| internal_error())??;
    let (selected, binding, request) = match route {
        ControlFlow::Break(result) => return result,
        ControlFlow::Continue(route) => route,
    };
    let call = resolve_mcp_store(selected.provider.clone()).await?;
    let (selected, request) = state
        .blocking_on_served_profile(move |served| {
            selected.require_current(&request, served)?;
            Ok::<_, Response>((selected, request))
        })
        .await
        .map_err(|_| internal_error())??;
    let read = native_data::read_mcp(call).await;
    let current = resolve_mcp_store(selected.provider.clone()).await?;
    let provider = read.if_resolved(current);
    if matches!(&provider, Some(Err(error)) if error.is::<native_data::SettingsChanged>()) {
        return Err(login_selection_changed());
    }
    state
        .blocking_on_served_profile(move |served| {
            // Hold the original directory open across both unlocked lookups and dispatch.
            let _binding = binding;
            selected.require_current(&request, served)?;
            selected.pick(request, provider)
        })
        .await
        .map_err(|_| internal_error())?
}

fn redirect_for(
    state: &AppState,
    requested: Option<McpRedirectRequest>,
    caller: Option<std::net::IpAddr>,
) -> (RedirectMode, McpRedirectMode) {
    let caller_is_local = caller.is_some_and(crate::server::auth::local_caller);
    match state
        .mcp_callback_base
        .as_ref()
        .filter(|_| requested.is_none())
        .filter(|base_url| {
            caller_is_local || !crate::server::daemon_endpoint::loopback_url(base_url)
        }) {
        Some(base_url) => (
            RedirectMode::Daemon {
                base_url: base_url.clone(),
            },
            McpRedirectMode::Daemon,
        ),
        None => (RedirectMode::Paste, McpRedirectMode::Paste),
    }
}

pub async fn start_mcp_login(
    State(state): State<Arc<AppState>>,
    _guard: ElevatedMutationGuard,
    caller: Option<Extension<CallerAddress>>,
    body: JsonBody<McpLoginStart>,
) -> Response {
    let caller = caller.map(|Extension(CallerAddress(ip))| ip);
    let Ok(Json(body)) = body else {
        return invalid_body();
    };
    let requested = body.redirect_mode;
    let (key, url) = match resolve_key(&state, body).await {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    if !state.mcp_auth.admit_start() {
        return api_error_with_code_header(
            ApiErrorCode::McpLoginRateLimited,
            "Too many MCP logins were started; wait a minute",
        );
    }
    let (redirect, redirect_mode) = redirect_for(&state, requested, caller);
    match state.mcp_auth.start(key, &url, redirect).await {
        Ok(started) => Json(McpLoginStarted {
            attempt_id: started.attempt_id,
            authorization_url: started.authorization_url,
            redirect_mode,
        })
        .into_response(),
        Err(error) => login_error(error),
    }
}

fn verified(completed: Result<Completed, LoginError>) -> Result<McpLoginCompleted, LoginError> {
    let Completed { id, key, verified } = completed?;
    tracing::info!(
        target: "http.api",
        server = key.name(),
        provenance = key.provenance(),
        verified,
        "MCP login stored"
    );
    Ok(McpLoginCompleted {
        id: id.as_str().to_string(),
        server: key.name().to_string(),
        provenance: key.provenance().to_string(),
        verified,
    })
}

/// Detached, so a caller that hangs up cannot end the write early.
async fn signalled<T: Send + 'static>(
    state: &Arc<AppState>,
    mutation: impl Future<Output = Result<T, LoginError>> + Send + 'static,
    changed: fn(&Result<T, LoginError>) -> bool,
) -> Result<T, LoginError> {
    let writing = state.acp_supervisor.mcp_write();
    tokio::spawn(async move {
        let result = mutation.await;
        if !changed(&result) {
            writing.stored_nothing();
        }
        result
    })
    .await
    .unwrap_or_else(|error| Err(LoginError::Store(error.into())))
}

pub async fn complete_mcp_login(
    State(state): State<Arc<AppState>>,
    _guard: ElevatedMutationGuard,
    body: JsonBody<McpLoginComplete>,
) -> Response {
    let Ok(Json(body)) = body else {
        return invalid_body();
    };
    let manager = state.mcp_auth.clone();
    let completion = async move {
        let input = CallbackInput::RedirectUrl(body.redirect_url);
        manager.complete(&body.attempt_id, input).await
    };
    let completed = signalled(&state, completion, Result::is_ok).await;
    match verified(completed) {
        Ok(completed) => Json(completed).into_response(),
        Err(error) => login_error(error),
    }
}

#[derive(Deserialize)]
pub struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
    iss: Option<String>,
}

fn callback_page(status: StatusCode, page: &'static str) -> Response {
    (
        status,
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::REFERRER_POLICY, "no-referrer"),
            (header::X_FRAME_OPTIONS, "DENY"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
            ),
        ],
        Html(page),
    )
        .into_response()
}

async fn count_guess(state: &AppState, caller: Option<&CredentialFreeCaller>) {
    if let Some(CredentialFreeCaller(ip)) = caller {
        state
            .rate_limiter
            .record_failure(*ip, crate::server::rate_limit::AuthBudget::Token)
            .await;
    }
}

pub async fn mcp_login_callback(
    State(state): State<Arc<AppState>>,
    caller: Option<Extension<CredentialFreeCaller>>,
    query: Result<Query<CallbackQuery>, axum::extract::rejection::QueryRejection>,
) -> Response {
    if let Some(response) = super::read_only_block(&state) {
        return response;
    }
    if let Some(response) = super::cityhall_block(&state) {
        return response;
    }
    let caller = caller.map(|Extension(caller)| caller);
    let Ok(Query(CallbackQuery {
        code,
        state: Some(login_state),
        error,
        iss,
    })) = query
    else {
        count_guess(&state, caller.as_ref()).await;
        return callback_page(StatusCode::BAD_REQUEST, LOGIN_FAILED_PAGE);
    };
    let code = match (code, error) {
        (_, Some(_)) => None,
        (Some(code), None) => Some(code),
        (None, None) => {
            count_guess(&state, caller.as_ref()).await;
            return callback_page(StatusCode::BAD_REQUEST, LOGIN_FAILED_PAGE);
        }
    };
    let manager = state.mcp_auth.clone();
    let answered = login_state.clone();
    let completion = async move { manager.complete_by_state(&answered, code, iss).await };
    // The redirect stores a login on a GET; a replayed one is refused as unknown.
    let completed = signalled(&state, completion, Result::is_ok).await;
    if matches!(completed, Err(LoginError::UnknownAttempt)) {
        return match state.mcp_auth.used_state(&login_state) {
            Some(AttemptStatus::LoggedIn { verified: true }) => {
                callback_page(StatusCode::OK, LOGIN_DONE_PAGE)
            }
            Some(AttemptStatus::LoggedIn { verified: false }) => {
                callback_page(StatusCode::OK, LOGIN_UNCONFIRMED_PAGE)
            }
            Some(AttemptStatus::Pending) => {
                callback_page(StatusCode::ACCEPTED, LOGIN_IN_PROGRESS_PAGE)
            }
            Some(_) => callback_page(StatusCode::GONE, LOGIN_FAILED_PAGE),
            None => {
                count_guess(&state, caller.as_ref()).await;
                callback_page(StatusCode::NOT_FOUND, LOGIN_FAILED_PAGE)
            }
        };
    }
    let completed = verified(completed);
    match completed {
        Ok(completed) if completed.verified => callback_page(StatusCode::OK, LOGIN_DONE_PAGE),
        Ok(_) => callback_page(StatusCode::OK, LOGIN_UNCONFIRMED_PAGE),
        Err(error) => {
            let status = login_error_code(&error)
                .map_or(StatusCode::INTERNAL_SERVER_ERROR, ApiErrorCode::status);
            callback_page(status, LOGIN_FAILED_PAGE)
        }
    }
}

pub async fn cancel_mcp_login_attempt(
    State(state): State<Arc<AppState>>,
    _guard: ElevatedMutationGuard,
    Path(attempt_id): Path<String>,
) -> Response {
    if let Some(response) = super::cityhall_block(&state) {
        return response;
    }
    match state.mcp_auth.cancel(&attempt_id) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(_) => api_error_with_code_header(
            ApiErrorCode::McpLoginNotFound,
            "No pending login attempt with that id",
        ),
    }
}

pub async fn mcp_login_attempt(
    State(state): State<Arc<AppState>>,
    Path(attempt_id): Path<String>,
) -> Response {
    if let Some(response) = super::cityhall_block(&state) {
        return response;
    }
    let (status, verified, error) = match state.mcp_auth.attempt_status(&attempt_id) {
        Some(AttemptStatus::Pending) => (McpLoginAttemptState::Pending, None, None),
        Some(AttemptStatus::LoggedIn { verified }) => {
            (McpLoginAttemptState::LoggedIn, Some(verified), None)
        }
        Some(AttemptStatus::Failed) => (
            McpLoginAttemptState::Failed,
            None,
            Some(ApiErrorCode::McpAuthFailed.as_str().to_string()),
        ),
        Some(AttemptStatus::Expired) => (
            McpLoginAttemptState::Expired,
            None,
            Some(ApiErrorCode::McpLoginExpired.as_str().to_string()),
        ),
        Some(AttemptStatus::Cancelled) => (McpLoginAttemptState::Cancelled, None, None),
        None => {
            return api_error_with_code_header(
                ApiErrorCode::McpLoginNotFound,
                "No login attempt with that id",
            )
        }
    };
    Json(McpLoginAttemptStatus {
        status,
        verified,
        error,
    })
    .into_response()
}

fn origin(resource: &str) -> String {
    reqwest::Url::parse(resource)
        .map(|url| url.origin().ascii_serialization())
        .unwrap_or_default()
}

fn summary(
    login: StoredLoginSummary,
    unused_reason: Option<McpLoginUnusedReason>,
) -> McpLoginSummary {
    McpLoginSummary {
        id: login.id.as_str().to_string(),
        server: login.key.name().to_string(),
        provenance: login.key.provenance().to_string(),
        project: login.key.project_label().map(str::to_string),
        resource_origin: origin(login.key.resource()),
        needs_login: login.needs_login,
        expires_at: login.expires_at,
        unused_reason,
    }
}

#[derive(Debug, Deserialize)]
pub struct McpLoginListQuery {
    profile: Option<String>,
    project: Option<String>,
    #[serde(default)]
    check_usage: bool,
}

const USAGE_CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

async fn resolve_unused_reasons(
    keys: Vec<McpAuthKey>,
    project_root: Option<(String, std::path::PathBuf)>,
) -> Vec<Option<McpLoginUnusedReason>> {
    let count = keys.len();
    if count == 0 {
        return Vec::new();
    }
    let task = tokio::task::spawn_blocking(move || {
        let mut usage = match project_root {
            Some((hash, root)) => LoginUsageCheck::for_project(hash, root),
            None => LoginUsageCheck::default(),
        };
        keys.iter().map(|key| usage.unused_reason(key)).collect()
    });
    match tokio::time::timeout(USAGE_CHECK_TIMEOUT, task).await {
        Ok(Ok(reasons)) => reasons,
        Ok(Err(error)) => {
            tracing::warn!(target: "http.api", error = %error, "checking MCP login usage did not finish");
            vec![None; count]
        }
        Err(_) => {
            tracing::warn!(target: "http.api", "checking MCP login usage timed out");
            vec![None; count]
        }
    }
}

pub async fn list_mcp_logins(
    State(state): State<Arc<AppState>>,
    Query(query): Query<McpLoginListQuery>,
) -> Response {
    if let Some(response) = super::cityhall_block(&state) {
        return response;
    }
    let project_filter = match query.project {
        Some(path) => {
            let profile = query.profile;
            let resolved = state
                .blocking_on_served_profile(move |served| {
                    let profile = non_empty(profile.unwrap_or_else(|| served.to_string()));
                    let project = registered_project(profile.as_deref(), &path)?;
                    let (scope, root) = project_scope(std::path::Path::new(&project.path))
                        .map_err(|_| project_not_found())?;
                    Ok((scope.label().to_string(), scope.hash().to_string(), root))
                })
                .await;
            match resolved {
                Ok(Ok(resolved)) => Some(resolved),
                Ok(Err(response)) => return response,
                Err(_) => return internal_error(),
            }
        }
        None => None,
    };
    let label = project_filter.as_ref().map(|(label, _, _)| label.clone());
    let project_root = project_filter.map(|(_, hash, root)| (hash, root));
    let manager = state.mcp_auth.clone();
    let logins = match tokio::task::spawn_blocking(move || {
        let logins = manager.logins()?;
        Ok::<_, LoginError>(
            logins
                .into_iter()
                .filter(|login| {
                    let provenance = login.key.provenance();
                    !provenance.starts_with("agent-native:")
                        && !provenance.starts_with("kept-on-removal:")
                })
                .filter(|login| {
                    label
                        .as_deref()
                        .is_none_or(|label| login.key.project_label() == Some(label))
                })
                .collect::<Vec<_>>(),
        )
    })
    .await
    {
        Ok(Ok(logins)) => logins,
        Ok(Err(error)) => return login_error(error),
        Err(_) => return internal_error(),
    };
    let reasons = if query.check_usage {
        let keys = logins.iter().map(|login| login.key.clone()).collect();
        resolve_unused_reasons(keys, project_root).await
    } else {
        vec![None; logins.len()]
    };
    let summaries = logins
        .into_iter()
        .zip(reasons)
        .map(|(login, unused_reason)| summary(login, unused_reason))
        .collect();
    Json(McpLoginList { logins: summaries }).into_response()
}

pub async fn delete_mcp_login(
    State(state): State<Arc<AppState>>,
    _guard: ElevatedMutationGuard,
    Path(raw): Path<String>,
) -> Response {
    let Some(id) = McpAuthKeyId::parse(&raw) else {
        return api_error_with_code_header(
            ApiErrorCode::McpLoginInvalid,
            "An MCP login id is 64 lowercase hex characters",
        );
    };
    let manager = state.mcp_auth.clone();
    let logout = async move { manager.logout(&id).await };
    // A failure to remove it still marks the login, so only an unknown one changes nothing.
    let changed = |result: &Result<(), LoginError>| !matches!(result, Err(LoginError::NotLoggedIn));
    let revocation_failed = match signalled(&state, logout, changed).await {
        Ok(()) => false,
        Err(LoginError::RevocationFailed(error)) => {
            tracing::warn!(target: "http.api", %error, "MCP login removed, revocation failed");
            true
        }
        Err(error) => return login_error(error),
    };
    Json(McpLogoutResult { revocation_failed }).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::mcp_oauth_inject::{inject_oauth_proxies, OAuthLogins, ProxyRoute};
    use crate::server::session_credential::McpSessionSecret;
    use crate::session::mcp::mcp_auth_store::McpAuthStore;
    use crate::session::mcp::project_mcp::{ProjectMcpServer, ProjectMcpTransport};

    #[tokio::test]
    async fn guessed_callback_states_spend_the_callers_auth_budget() {
        use crate::server::rate_limit::AuthBudget;
        use crate::server::test_support;
        use tower::ServiceExt;
        let state = test_support::build_test_app_state_with_policy(
            Vec::new(),
            vec!["localhost".to_string()],
            vec!["http://localhost:8080".to_string()],
            Some("secret-token".to_string()),
        );
        let app = test_support::build_router_for_test(state.clone());
        let guesser: std::net::SocketAddr = "203.0.113.9:5555".parse().unwrap();
        let callback = || {
            axum::http::Request::builder()
                .uri("/api/mcp/auth/callback?code=c&state=guessed")
                .header("host", "localhost")
                .extension(axum::extract::ConnectInfo(guesser))
                .body(axum::body::Body::empty())
                .unwrap()
        };

        let guessed = app.clone().oneshot(callback()).await.unwrap();
        assert_eq!(guessed.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            state
                .rate_limiter
                .failure_count(guesser.ip(), AuthBudget::Token)
                .await,
            1
        );

        state
            .rate_limiter
            .lock_for_test(guesser.ip(), AuthBudget::Token)
            .await;
        let locked = app.oneshot(callback()).await.unwrap();
        assert_eq!(locked.status(), StatusCode::TOO_MANY_REQUESTS);
    }

    #[test]
    fn pick_prefers_the_requested_provenance_over_a_native_row_of_the_same_name() {
        let server = |provenance| ResolvedMcpServer {
            provenance,
            def: ProjectMcpServer {
                name: "docs".into(),
                transport: ProjectMcpTransport::Http {
                    url: "https://example.com/mcp".into(),
                    headers: Default::default(),
                },
            },
            shadowed: Vec::new(),
        };
        let rows = || {
            vec![
                server(McpProvenance::AgentNative {
                    agent: "claude".into(),
                }),
                server(McpProvenance::Global),
            ]
        };
        assert!(pick(rows(), None, "docs", Some("global")).is_ok());
        assert!(pick(rows(), None, "docs", None).is_err());
        assert!(pick(rows(), None, "docs", Some("agent-native:claude")).is_err());
    }

    #[test]
    fn login_for_a_project_registered_at_a_worktree_reaches_its_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("main");
        std::fs::create_dir(&main).unwrap();
        let repo = git2::Repository::init(&main).unwrap();
        let sig = git2::Signature::now("Test", "test@example.com").unwrap();
        let tree = repo
            .find_tree(repo.index().unwrap().write_tree().unwrap())
            .unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
            .unwrap();
        let worktree = dir.path().join("wt");
        repo.worktree("wt", &worktree, None).unwrap();
        let resolved = || ResolvedMcpServer {
            provenance: McpProvenance::ProjectLocal,
            def: ProjectMcpServer {
                name: "docs".into(),
                transport: ProjectMcpTransport::Http {
                    url: "https://example.com/mcp".into(),
                    headers: Default::default(),
                },
            },
            shadowed: Vec::new(),
        };

        let (key, _) = pick(vec![resolved()], Some(&worktree), "docs", None)
            .unwrap_or_else(|_| panic!("the login resolves"));
        let store_dir = dir.path().join("app");
        crate::acp::mcp_oauth_inject::test_support::log_in(&store_dir, key.clone());
        let store = McpAuthStore::open(&store_dir).unwrap();
        let secret = McpSessionSecret::load_or_generate(&dir.path().join("secret")).unwrap();
        let route = ProxyRoute {
            route: crate::server::daemon_endpoint::PluginRoute::Http("http://127.0.0.1:4321"),
            secret: &secret,
        };
        for session_config in [&worktree, &main] {
            let logins = OAuthLogins::load(&store, session_config);
            let out = inject_oauth_proxies(
                vec![resolved()],
                &logins,
                Ok(route),
                "s",
                Some(crate::acp::mcp_rewrite::McpEnvRefs::Braced),
            );
            let ProjectMcpTransport::Http { url, .. } = &out.servers[0].def.transport else {
                panic!("http entry");
            };
            assert_eq!(
                url,
                &format!("http://127.0.0.1:4321/mcp/oauth/{}", key.id().as_str()),
                "{}",
                session_config.display()
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn list_mcp_logins_checks_usage_only_when_requested() {
        use crate::server::test_support;
        use tower::ServiceExt;
        let dir = tempfile::tempdir().unwrap();
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("XDG_CONFIG_HOME", dir.path().to_path_buf()),
            ("HOME", dir.path().to_path_buf()),
            ("USERPROFILE", dir.path().to_path_buf()),
        ]);
        let key = McpAuthKey::new(
            &McpProvenance::Global,
            None,
            "docs",
            "https://example.com/mcp",
        )
        .unwrap();
        crate::acp::mcp_oauth_inject::test_support::log_in(
            &crate::session::get_app_dir().unwrap(),
            key,
        );
        let state = test_support::build_test_app_state_with_policy(
            Vec::new(),
            vec!["localhost".to_string()],
            vec!["http://localhost:8080".to_string()],
            None,
        );
        let app = test_support::build_router_for_test(state);
        for (uri, want) in [
            ("/api/mcp/auth", None),
            ("/api/mcp/auth?check_usage=false", None),
            ("/api/mcp/auth?check_usage=true", Some("server_removed")),
        ] {
            let req = axum::http::Request::builder()
                .uri(uri)
                .header("host", "localhost")
                .body(axum::body::Body::empty())
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let body = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
                .await
                .unwrap();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(json["logins"][0]["unused_reason"].as_str(), want, "{uri}");
        }
    }
}
