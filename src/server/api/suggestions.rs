//! `/api/suggestions`: snapshot and user-owned actions on plugin suggestions.
//!
//! Nothing here creates a session; `prepare` only resolves the wizard prefill.
use std::sync::Arc;

use axum::{
    extract::{Query, State},
    response::IntoResponse,
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};

mod auto;

use super::{api_error, AppState};
use crate::plugin::host_api::{DispatchError, PluginRpcContext};
use crate::plugin::suggestions::{self, PrepareRefusal, Preset, Provider};
use axum::http::StatusCode;
use futures_util::future::BoxFuture;

pub(crate) use auto::spawn as spawn_auto_start;

/// A publish-driven pass, for tests that do not run the loop.
#[cfg(test)]
pub(crate) async fn sweep_auto_start(state: &Arc<AppState>) {
    auto::sweep(state, &mut auto::Allowance::default()).await;
}

/// Optional body of the routes that take none: the profile the caller selected
/// its target under.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProfileGuard {
    expected_profile: Option<String>,
}

/// The `expected_profile` of an optional JSON body. An empty body, which a
/// client sends with a JSON content type, names none.
fn body_expected_profile(body: &[u8]) -> Result<Option<String>, axum::response::Response> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(None);
    }
    serde_json::from_slice::<Option<ProfileGuard>>(body)
        .map(|guard| guard.and_then(|guard| guard.expected_profile))
        .map_err(|error| {
            api_error(
                StatusCode::BAD_REQUEST,
                "validation_failed",
                error.to_string(),
            )
        })
}

/// 409 `profile_mismatch` when the caller chose its target under a profile this
/// Daemon does not serve, so a switch between selecting and sending cannot land
/// the action on the new profile.
fn wrong_profile(
    host: &crate::plugin::host::PluginHost,
    expected: Option<&str>,
) -> Option<axum::response::Response> {
    let served = host.suggestions_profile();
    expected.filter(|expected| *expected != served).map(|_| {
        super::api_error_with_code_header(
            crate::daemon::ApiErrorCode::ProfileMismatch,
            format!(
                "This Daemon serves profile {served}, not the one you selected; nothing changed"
            ),
        )
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ItemRef {
    expected_profile: Option<String>,
    provider_id: String,
    id: String,
    /// What the dismissal hides; a permanent one when omitted.
    #[serde(default)]
    scope: suggestions::DismissScope,
    /// The occurrence the client acted on, echoed from the snapshot. A trigger
    /// dismissal is refused when the stored occurrence no longer matches.
    #[serde(default)]
    trigger: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceBody {
    expected_profile: Option<String>,
    provider_id: String,
    criterion: String,
    enabled: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AutoStartBody {
    expected_profile: Option<String>,
    provider_id: String,
    criterion: String,
    enabled: bool,
    /// Items one refresh may start; the default when omitted.
    cap: Option<u32>,
    /// Sessions this kind may have running in one Project at once; the default
    /// when omitted.
    in_flight: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PresetKey {
    expected_profile: Option<String>,
    provider_id: String,
    criterion: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PresetBody {
    expected_profile: Option<String>,
    provider_id: String,
    criterion: String,
    preset: Preset,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MappingBody {
    expected_profile: Option<String>,
    provider_id: String,
    mapping_key: String,
    projects: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MappingRef {
    expected_profile: Option<String>,
    provider_id: String,
    mapping_key: String,
}

fn unavailable() -> axum::response::Response {
    api_error(
        StatusCode::SERVICE_UNAVAILABLE,
        "unavailable",
        "Plugin host is unavailable",
    )
}

fn internal(error: impl std::fmt::Display) -> axum::response::Response {
    api_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal",
        error.to_string(),
    )
}

fn unknown_provider() -> axum::response::Response {
    api_error(
        StatusCode::NOT_FOUND,
        "unknown_provider",
        "No active plugin provides suggestions under that id",
    )
}

fn stale_item() -> axum::response::Response {
    api_error(
        StatusCode::CONFLICT,
        "stale_suggestion",
        "Suggestion is no longer open; refresh and retry",
    )
}

fn find_provider(id: &str) -> Option<Provider> {
    suggestions::providers().into_iter().find(|p| p.id == id)
}

pub async fn get_suggestions(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let Some(host) = state.plugin_host.clone() else {
        return Json(json!({
            "providers": [],
            "items": [],
            "prefs": suggestions::prefs_json(suggestions::DEFAULT_PREFS, &[]),
        }))
        .into_response();
    };
    let refreshing = host.refreshing_suggestions();
    let live_ids: std::collections::HashSet<String> = {
        let instances = state.instances.read().await;
        instances
            .iter()
            .filter(|inst| !inst.is_trashed())
            .map(|inst| inst.id.clone())
            .collect()
    };
    let result = tokio::task::spawn_blocking(move || {
        let providers = suggestions::providers();
        let (profile, mut snapshot, mappings, links, presets) =
            host.with_suggestions_db(|conn, profile| {
                let mut snapshot = suggestions::snapshot(conn, profile, &providers)?;
                suggestions::attach_auto(conn, profile, &mut snapshot)?;
                Ok::<_, anyhow::Error>((
                    profile.to_string(),
                    snapshot,
                    suggestions::load_mappings(conn, profile)?,
                    suggestions::links(conn, profile, &|id| live_ids.contains(id))?,
                    suggestions::presets(conn, profile)?,
                ))
            })?;
        // Use the profile of the rows just read, not a separately sampled
        // profile that might have switched. Disk reads stay off the store lock.
        let registered = crate::session::projects::load_merged(&profile)?;
        suggestions::attach_projects(&mappings, &mut snapshot, &registered);
        suggestions::attach_presets(&profile, &presets, &registered, &mut snapshot);
        snapshot["profile"] = json!(profile);
        Ok::<_, anyhow::Error>((snapshot, links))
    })
    .await;
    match result {
        Ok(Ok((mut snapshot, links))) => {
            let started = {
                let instances = state.instances.read().await;
                // Same visibility as the CityHall session list: terminal sessions stay hidden.
                suggestions::started_sessions(
                    &links,
                    instances
                        .iter()
                        .filter(|inst| !state.cityhall_mode || inst.is_structured()),
                )
            };
            suggestions::attach_started(&mut snapshot, &started);
            suggestions::attach_refreshing(&mut snapshot, &refreshing);
            snapshot["setup_offered"] = json!(crate::plugin::featured::FeaturedIndex::load()
                .is_ok_and(|index| index.offers_suggestions()));
            Json(snapshot).into_response()
        }
        Ok(Err(error)) => internal(error),
        Err(error) => internal(error),
    }
}

pub async fn refresh_suggestions(
    State(state): State<Arc<AppState>>,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    if state.read_only {
        return super::read_only_response();
    }
    let Some(host) = &state.plugin_host else {
        return Json(json!({ "ok": true, "notified": 0 })).into_response();
    };
    let expected = match body_expected_profile(&body) {
        Ok(expected) => expected,
        Err(refused) => return refused,
    };
    if let Some(refused) = wrong_profile(host, expected.as_deref()) {
        return refused;
    }
    let notified = host.refresh_suggestions(None).await;
    Json(json!({ "ok": true, "notified": notified })).into_response()
}

pub async fn run_suggestion_checks(
    State(state): State<Arc<AppState>>,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    if state.read_only {
        return super::read_only_response();
    }
    let Some(host) = &state.plugin_host else {
        return Json(json!({ "ok": true, "notified": 0 })).into_response();
    };
    let expected = match body_expected_profile(&body) {
        Ok(expected) => expected,
        Err(refused) => return refused,
    };
    if let Some(refused) = wrong_profile(host, expected.as_deref()) {
        return refused;
    }
    let notified = host.run_suggestion_checks().await;
    Json(json!({ "ok": true, "notified": notified })).into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderRef {
    expected_profile: Option<String>,
    provider_id: String,
}

pub async fn run_suggestion_fix(
    State(state): State<Arc<AppState>>,
    body: Result<Json<ProviderRef>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    if state.read_only {
        return super::read_only_response();
    }
    let Json(body) = match body {
        Ok(body) => body,
        Err(rejection) => return rejection.into_response(),
    };
    let Some(host) = &state.plugin_host else {
        return unavailable();
    };
    if let Some(refused) = wrong_profile(host, body.expected_profile.as_deref()) {
        return refused;
    }
    if find_provider(&body.provider_id).is_none() {
        return unknown_provider();
    }
    match host.run_suggestion_fix(&body.provider_id).await {
        Ok(Some(notified)) => {
            Json(json!({ "ok": true, "notified": usize::from(notified) })).into_response()
        }
        Ok(None) => api_error(
            StatusCode::BAD_REQUEST,
            "validation_failed",
            "The provider has no fix for its current error",
        ),
        Err(error) => internal(error),
    }
}

async fn set_dismissed(
    state: Arc<AppState>,
    item: ItemRef,
    dismissed: bool,
    scope: suggestions::DismissScope,
) -> axum::response::Response {
    let Some(host) = state.plugin_host.clone() else {
        return unavailable();
    };
    if let Some(refused) = wrong_profile(&host, item.expected_profile.as_deref()) {
        return refused;
    }
    let Some(provider) = find_provider(&item.provider_id) else {
        return unknown_provider();
    };
    let expected_profile = item
        .expected_profile
        .clone()
        .or_else(|| item.trigger.as_ref().map(|_| host.suggestions_profile()));
    let result = tokio::task::spawn_blocking(move || {
        host.with_suggestions_db(|conn, profile| {
            if expected_profile
                .as_deref()
                .is_some_and(|expected| expected != profile)
            {
                return Ok(false);
            }
            suggestions::set_dismissed(
                conn,
                profile,
                &provider,
                &item.id,
                dismissed,
                scope,
                item.trigger.as_deref(),
            )
        })
    })
    .await;
    match result {
        Ok(Ok(true)) => {
            use crate::telemetry::feature_use::{record, FeatureUse};
            record(if dismissed {
                FeatureUse::SuggestDismiss
            } else {
                FeatureUse::SuggestRestore
            });
            Json(json!({ "ok": true })).into_response()
        }
        Ok(Ok(false)) => stale_item(),
        Ok(Err(error)) => internal(error),
        Err(error) => internal(error),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PushBody {
    expected_profile: Option<String>,
    id: Option<String>,
    title: String,
    #[serde(default)]
    reason: String,
    prompt: String,
    project: Option<String>,
    /// Shown as the item's source reference; defaults to "Agent".
    pushed_by: Option<String>,
}

/// Adds or replaces one built-in agent suggestion; the HTTP route and the
/// `suggest_session` MCP tool both call it.
pub(crate) async fn push_agent_suggestion(
    state: &Arc<AppState>,
    input: suggestions::AgentPush,
) -> Result<String, (StatusCode, &'static str, String)> {
    let Some(host) = state.plugin_host.clone() else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "Plugin host is unavailable".into(),
        ));
    };
    let notify = host.clone();
    let result = tokio::task::spawn_blocking(move || {
        host.with_suggestions_db(|conn, profile| suggestions::push_agent(conn, profile, input))
    })
    .await;
    if matches!(result, Ok(Ok(_))) {
        notify.notify_suggestions_published();
    }
    match result {
        Ok(Ok(value)) => Ok(value["id"].as_str().unwrap_or_default().to_string()),
        Ok(Err(error)) if error.code == crate::plugin::protocol::codes::INVALID_PARAMS => {
            Err((StatusCode::BAD_REQUEST, "validation_failed", error.message))
        }
        Ok(Err(error)) => Err((StatusCode::INTERNAL_SERVER_ERROR, "internal", error.message)),
        Err(error) => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            error.to_string(),
        )),
    }
}

pub async fn push_suggestion(
    State(state): State<Arc<AppState>>,
    body: Result<Json<PushBody>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    if state.read_only {
        return super::read_only_response();
    }
    let Json(body) = match body {
        Ok(body) => body,
        Err(rejection) => return rejection.into_response(),
    };
    if let Some(host) = &state.plugin_host {
        if let Some(refused) = wrong_profile(host, body.expected_profile.as_deref()) {
            return refused;
        }
    }
    let input = suggestions::AgentPush {
        id: body.id,
        title: body.title,
        reason: body.reason,
        prompt: body.prompt,
        project: body.project,
        pushed_by: body.pushed_by.unwrap_or_else(|| "Agent".into()),
    };
    match push_agent_suggestion(&state, input).await {
        Ok(id) => Json(json!({ "ok": true, "id": id })).into_response(),
        Err((status, code, message)) => api_error(status, code, message),
    }
}

pub async fn dismiss_suggestion(
    State(state): State<Arc<AppState>>,
    body: Result<Json<ItemRef>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    if state.read_only {
        return super::read_only_response();
    }
    let Json(item) = match body {
        Ok(body) => body,
        Err(rejection) => return rejection.into_response(),
    };
    let scope = item.scope;
    set_dismissed(state, item, true, scope).await
}

pub async fn undismiss_suggestion(
    State(state): State<Arc<AppState>>,
    body: Result<Json<ItemRef>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    if state.read_only {
        return super::read_only_response();
    }
    let Json(item) = match body {
        Ok(body) => body,
        Err(rejection) => return rejection.into_response(),
    };
    set_dismissed(state, item, false, suggestions::DismissScope::Item).await
}

pub async fn update_suggestion_source(
    State(state): State<Arc<AppState>>,
    body: Result<Json<SourceBody>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    if state.read_only {
        return super::read_only_response();
    }
    let Json(body) = match body {
        Ok(body) => body,
        Err(rejection) => return rejection.into_response(),
    };
    let Some(host) = state.plugin_host.clone() else {
        return unavailable();
    };
    if let Some(refused) = wrong_profile(&host, body.expected_profile.as_deref()) {
        return refused;
    }
    let Some(provider) = find_provider(&body.provider_id) else {
        return unknown_provider();
    };
    if !provider
        .spec
        .sources
        .iter()
        .any(|s| s.criterion == body.criterion)
    {
        return api_error(
            StatusCode::BAD_REQUEST,
            "validation_failed",
            "The provider does not declare that criterion",
        );
    }
    let stored = {
        let (host, provider_id, criterion) = (
            host.clone(),
            body.provider_id.clone(),
            body.criterion.clone(),
        );
        tokio::task::spawn_blocking(move || {
            host.with_suggestions_db(|conn, profile| {
                suggestions::set_source(conn, profile, &provider_id, &criterion, body.enabled)
            })
        })
        .await
    };
    match stored {
        Ok(Ok(())) => {
            if !body.enabled {
                crate::telemetry::feature_use::record(
                    crate::telemetry::feature_use::FeatureUse::SuggestStopKind,
                );
            }
        }
        Ok(Err(error)) => return internal(error),
        Err(error) => return internal(error),
    }
    host.refresh_suggestions(Some(&body.provider_id)).await;
    Json(json!({
        "provider_id": body.provider_id,
        "criterion": body.criterion,
        "enabled": body.enabled,
    }))
    .into_response()
}

/// Turns auto start on or off for one kind. Turning it on from off sweeps that
/// kind now, before the next refresh, spending what the refresh has left.
pub async fn put_suggestion_auto_start(
    State(state): State<Arc<AppState>>,
    body: Result<Json<AutoStartBody>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    if state.read_only {
        return super::read_only_response();
    }
    let Json(body) = match body {
        Ok(body) => body,
        Err(rejection) => return rejection.into_response(),
    };
    let Some(host) = state.plugin_host.clone() else {
        return unavailable();
    };
    if let Some(refused) = wrong_profile(&host, body.expected_profile.as_deref()) {
        return refused;
    }
    // A kind a plugin no longer declares stays switchable off.
    if body.enabled {
        if body.provider_id == suggestions::AGENT_PROVIDER_ID {
            return api_error(
                StatusCode::BAD_REQUEST,
                "validation_failed",
                "Auto start is not available for agent suggestions",
            );
        }
        if let Err(response) = check_declared(find_provider(&body.provider_id), &body.criterion) {
            return response;
        }
    }
    let cap = body.cap.unwrap_or(suggestions::DEFAULT_CAP);
    if !(1..=suggestions::MAX_CAP).contains(&cap) {
        return api_error(
            StatusCode::BAD_REQUEST,
            "validation_failed",
            format!("cap must be between 1 and {}", suggestions::MAX_CAP),
        );
    }
    let in_flight = body.in_flight.unwrap_or(suggestions::DEFAULT_IN_FLIGHT);
    if !(1..=suggestions::MAX_IN_FLIGHT).contains(&in_flight) {
        return api_error(
            StatusCode::BAD_REQUEST,
            "validation_failed",
            format!(
                "in_flight must be between 1 and {}",
                suggestions::MAX_IN_FLIGHT
            ),
        );
    }
    let stored = {
        let (host, provider_id, criterion) = (
            host.clone(),
            body.provider_id.clone(),
            body.criterion.clone(),
        );
        tokio::task::spawn_blocking(move || {
            host.with_suggestions_db(|conn, profile| {
                suggestions::set_auto_start(
                    conn,
                    profile,
                    &provider_id,
                    &criterion,
                    body.enabled
                        .then_some(suggestions::AutoStart { cap, in_flight }),
                )
            })
        })
        .await
    };
    match stored {
        Ok(Ok(turned_on)) => {
            if turned_on {
                // Wakes the auto-start loop for this kind alone. A cap change or
                // a repeat must not sweep again: that would refill the refresh's
                // allowance and start past the advertised cap.
                host.wake_auto_start(body.provider_id.clone(), body.criterion.clone());
            }
            Json(json!({
                "provider_id": body.provider_id,
                "criterion": body.criterion,
                "auto_start": body
                    .enabled
                    .then(|| json!({ "cap": cap, "in_flight": in_flight })),
            }))
            .into_response()
        }
        Ok(Err(error)) => internal(error),
        Err(error) => internal(error),
    }
}

pub async fn patch_suggestion_prefs(
    State(state): State<Arc<AppState>>,
    body: Result<Json<suggestions::PrefsPatch>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    if state.read_only {
        return super::read_only_response();
    }
    let Json(patch) = match body {
        Ok(body) => body,
        Err(rejection) => return rejection.into_response(),
    };
    let Some(host) = state.plugin_host.clone() else {
        return unavailable();
    };
    if let Some(refused) = wrong_profile(&host, patch.expected_profile.as_deref()) {
        return refused;
    }
    let result = tokio::task::spawn_blocking({
        let host = host.clone();
        move || {
            let known: Vec<String> = suggestions::providers().into_iter().map(|p| p.id).collect();
            host.with_suggestions_db(|conn, profile| {
                suggestions::apply_prefs(conn, profile, &known, &patch)
            })
        }
    })
    .await;
    match result {
        Ok(Ok(Ok(refresh_changed))) => {
            if refresh_changed {
                host.refresh_suggestions(None).await;
            }
            Json(json!({ "ok": true })).into_response()
        }
        Ok(Ok(Err(message))) => api_error(StatusCode::BAD_REQUEST, "validation_failed", message),
        Ok(Err(error)) => internal(error),
        Err(error) => internal(error),
    }
}

/// The prefill of item `id`: `None` when it is no longer published.
/// If `expected_occurrence` is `Some((criterion, trigger))`, the live
/// occurrence must match it or the item is treated as stale.
fn prefill_for(
    host: &crate::plugin::host::PluginHost,
    provider: &Provider,
    id: &str,
    expected_occurrence: Option<(&str, &str)>,
    guard: suggestions::StartGuard<'_>,
    expected_profile: Option<&str>,
) -> anyhow::Result<Option<Result<serde_json::Value, PrepareRefusal>>> {
    let (profile, found, preset) = host.with_suggestions_db(|conn, profile| {
        if expected_profile.is_some_and(|expected| expected != profile) {
            return Ok((profile.to_string(), None, None));
        }
        if let Some((criterion, trigger)) = expected_occurrence {
            let live = suggestions::live_occurrence(conn, profile, provider, id)?;
            if !live.as_ref().is_some_and(|(live_criterion, live_trigger)| {
                live_criterion == criterion && live_trigger == trigger
            }) {
                return Ok((profile.to_string(), None, None));
            }
        }
        let found = suggestions::find_item_with_mapping(conn, profile, provider, id)?;
        if let Some((item, _)) = &found {
            if guard
                .trigger
                .is_some_and(|trigger| trigger != suggestions::trigger_hash(item))
                || ((!guard.manual || guard.trigger.is_none())
                    && suggestions::is_grouped(conn, profile, &provider.id, id)?)
            {
                return Ok((profile.to_string(), None, None));
            }
        }
        let preset = match &found {
            Some((found, _)) => suggestions::preset(conn, profile, &provider.id, &found.criterion)?,
            None => None,
        };
        Ok::<_, anyhow::Error>((profile.to_string(), found, preset))
    })?;
    // Config and project resolution touch disk, so they run off the lock.
    Ok(found.map(|(found, mapped)| {
        suggestions::prepare(&profile, &found, preset.as_ref(), mapped.as_deref())
    }))
}

fn refusal_response(refusal: PrepareRefusal) -> axum::response::Response {
    match refusal {
        PrepareRefusal::Stale => stale_item(),
        PrepareRefusal::PromptTooLong => api_error(
            StatusCode::BAD_REQUEST,
            "validation_failed",
            format!(
                "The expanded prompt exceeds {} bytes",
                crate::session::MAX_INITIAL_PROMPT_BYTES
            ),
        ),
        PrepareRefusal::Registry(error) => internal(error),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartProject {
    path: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartBody {
    expected_profile: Option<String>,
    provider_id: String,
    id: String,
    #[serde(default)]
    trigger: Option<String>,
    /// Link the item's repo to this Project first, then start.
    #[serde(default)]
    project: Option<StartProject>,
    #[serde(default)]
    approve_hooks: bool,
    /// The fingerprint of the `hooks_need_trust` answer being approved.
    #[serde(default)]
    review_fingerprint: Option<crate::daemon::CreationTrustFingerprint>,
}

fn start_failed(reason: impl Into<String>, hint: &str) -> axum::response::Response {
    let reason = reason.into();
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({
            "error": "start_failed",
            "message": reason,
            "reason": reason,
            "hint": hint,
            "retryable": true,
        })),
    )
        .into_response()
}

/// Saves `path` as the Project of the item's repo. `Err` is a user-facing refusal.
fn link_project(
    host: &crate::plugin::host::PluginHost,
    provider: &Provider,
    id: &str,
    path: &str,
    guard: suggestions::StartGuard<'_>,
    expected_profile: Option<&str>,
) -> anyhow::Result<Option<Result<(), String>>> {
    let served = host.suggestions_profile();
    let registered = crate::session::projects::load_merged(expected_profile.unwrap_or(&served))?;
    host.with_suggestions_db(|conn, profile| {
        if expected_profile.is_some_and(|expected| expected != profile) {
            return Ok(None);
        }
        let Some((item, existing)) =
            suggestions::find_item_with_mapping(conn, profile, provider, id)?
        else {
            return Ok(None);
        };
        if item.stale
            || guard
                .trigger
                .is_some_and(|expected| expected != suggestions::trigger_hash(&item))
            || ((!guard.manual || guard.trigger.is_none())
                && suggestions::is_grouped(conn, profile, &provider.id, id)?)
        {
            return Ok(None);
        }
        let Some(key) = item.mapping_key else {
            return Ok(Some(Err(
                "This suggestion names no repo to link".to_string()
            )));
        };
        // The chosen Project moves to the front; the others stay, minus any
        // that are no longer registered, up to MAX_MAPPING_PROJECTS.
        let mut projects =
            match suggestions::normalize_mapping(&key, &[path.to_string()], &registered) {
                Ok(projects) => projects,
                Err(message) => return Ok(Some(Err(message))),
            };
        for extra in existing.unwrap_or_default() {
            if let Ok(kept) = suggestions::normalize_mapping(&key, &[extra], &registered) {
                if !projects.contains(&kept[0])
                    && projects.len() < suggestions::MAX_MAPPING_PROJECTS
                {
                    projects.extend(kept);
                }
            }
        }
        suggestions::put_mapping(conn, profile, &provider.id, &key, &projects)?;
        Ok(Some(Ok(())))
    })
}

/// 409 asking the caller to approve what the repo's hooks and MCP servers will run.
fn hooks_need_trust(review: &super::sessions::StartTrust) -> axum::response::Response {
    (
        StatusCode::CONFLICT,
        Json(json!({
            "error": "hooks_need_trust",
            "message": "Repository hooks require approval before this Session starts",
            "commands": {
                "on_create": review.merged_hooks.on_create,
                "on_launch": review.merged_hooks.on_launch,
                "on_destroy": review.merged_hooks.on_destroy,
            },
            "needs_mcp_trust": review.mcp_need_trust,
            "mcp_summaries": review.mcp_summaries,
            "review_fingerprint": review.fingerprint,
        })),
    )
        .into_response()
}

/// Turns the answer of the create into Start's contract. `profile` and `path`
/// re-read the review when the repo's trust moved under the create.
async fn start_outcome(
    response: axum::response::Response,
    profile: String,
    path: String,
) -> axum::response::Response {
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap_or_default();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
    let code = body["error"].as_str().unwrap_or_default();
    if status == StatusCode::CREATED {
        return (
            StatusCode::CREATED,
            Json(json!({ "session_id": body["id"], "title": body["title"] })),
        )
            .into_response();
    }
    if status == StatusCode::CONFLICT && matches!(code, "already_started" | "stale_suggestion") {
        return (status, Json(body)).into_response();
    }
    {
        use crate::telemetry::feature_use::{record, FeatureUse};
        record(match code {
            "creation_trust_changed" | "hooks_need_trust" | "agent_hooks_not_approved" => {
                FeatureUse::SuggestFailHooks
            }
            "sandbox_unavailable" => FeatureUse::SuggestFailSandbox,
            _ => FeatureUse::SuggestFailOther,
        });
    }
    if code == "creation_trust_changed" {
        return api_error(
            StatusCode::CONFLICT,
            "trust_changed",
            "The repository's hooks changed after you reviewed them; review them again",
        );
    }
    if code == "hooks_need_trust" {
        let review = tokio::task::spawn_blocking(move || {
            super::sessions::review_start_trust(&profile, std::path::Path::new(&path))
        })
        .await;
        return match review {
            Ok(Ok(review)) => hooks_need_trust(&review),
            Ok(Err(error)) => start_failed(
                error.to_string(),
                "Check the Project's folder, then try again.",
            ),
            Err(error) => internal(error),
        };
    }
    let hint = match code {
        "acp_adapter_missing" | "agent_not_allowed" => {
            "Choose another agent in the preset, then try again.".to_string()
        }
        "agent_hooks_not_approved" => {
            "Use Start with changes and choose Allow and launch, or run `aoe hooks approve` \
             in a terminal and try again."
                .to_string()
        }
        "sandbox_unavailable" => format!(
            "Start {} and try again, or use Start with changes to run without the sandbox.",
            crate::containers::get_container_runtime().display_name()
        ),
        _ => "Try again, or use Start with changes to see the full error.".to_string(),
    };
    let mut reason = body["message"]
        .as_str()
        .map(String::from)
        .unwrap_or_else(|| format!("The Session could not be created ({status})"));
    if code == "sandbox_unavailable" {
        // The hint repeats the create reason's own "Start {runtime}, then try again."
        let runtime = crate::containers::get_container_runtime().display_name();
        if let Some(cause) = reason.strip_suffix(&format!(" Start {runtime}, then try again.")) {
            reason = cause.to_string();
        }
    }
    start_failed(reason, &hint)
}

/// The create a Start asks for. A worktree preset makes its own branch, as the
/// new-session form does, so a fresh Start never looks for one that does not exist.
fn create_body(
    prefill: &serde_json::Value,
    path: &str,
    (provider_id, id): (&str, &str),
    prompt: Option<&str>,
    (trust_hooks, trust_review): (
        Option<bool>,
        Option<crate::daemon::CreationTrustFingerprint>,
    ),
) -> serde_json::Result<crate::daemon::CreateSessionBody> {
    serde_json::from_value(json!({
        "title": prefill["title"],
        "path": path,
        "tool": prefill["tool"],
        "view": prefill["view"],
        "yolo_mode": prefill["yolo"],
        "worktree_enabled": prefill["worktree"],
        "create_new_branch": prefill["worktree"],
        "sandbox": prefill["sandbox"],
        "initial_prompt": prompt,
        "suggestion": { "provider_id": provider_id, "id": id },
        "trust_hooks": trust_hooks,
        "trust_review": trust_review,
    }))
}

/// Most items one batch start takes: each create can run for minutes.
const MAX_START_BATCH: usize = 25;
/// Items of one batch started at once; a finished item frees its slot at once.
const START_BATCH_CONCURRENCY: usize = 4;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartBatchBody {
    expected_profile: Option<String>,
    items: Vec<StartBatchItem>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartBatchItem {
    provider_id: String,
    id: String,
    #[serde(default)]
    trigger: Option<String>,
}

type ProjectLocks =
    std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, Arc<tokio::sync::Mutex<()>>>>;

/// What one batch shares across its items: the request time, so their creates
/// share one base fetch, and a lock per Project directory.
#[derive(Clone)]
pub(super) struct BatchStart {
    pub(super) requested: std::time::Instant,
    pub(super) locks: Arc<ProjectLocks>,
}

/// Held across a batch item's create in the Project's own directory, so two
/// such items of one batch (and their `on_create` hooks) never overlap.
pub(super) async fn project_dir_guard(
    locks: &ProjectLocks,
    path: &str,
) -> tokio::sync::OwnedMutexGuard<()> {
    let key = tokio::fs::canonicalize(path)
        .await
        .unwrap_or_else(|_| path.into());
    let lock = locks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry(key)
        .or_default()
        .clone();
    lock.lock_owned().await
}

/// Runs `start` over `items` with bounded overlap and returns the results in
/// request order.
async fn start_in_order<T, F, Fut>(items: Vec<T>, start: F) -> Vec<serde_json::Value>
where
    F: FnMut(T) -> Fut,
    Fut: std::future::Future<Output = serde_json::Value>,
{
    use futures_util::StreamExt;
    let mut start = start;
    let mut done: Vec<(usize, serde_json::Value)> = futures_util::stream::iter(items)
        .enumerate()
        .map(|(index, item)| {
            let run = start(item);
            async move { (index, run.await) }
        })
        .buffer_unordered(START_BATCH_CONCURRENCY)
        .collect()
        .await;
    done.sort_by_key(|(index, _)| *index);
    done.into_iter().map(|(_, value)| value).collect()
}

/// A handler's answer as its status and JSON body.
pub(super) async fn response_json(
    response: axum::response::Response,
) -> anyhow::Result<(StatusCode, serde_json::Value)> {
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20).await?;
    let body = if bytes.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::from_slice(&bytes)?
    };
    Ok((status, body))
}

/// Starts each item as `start_suggestion` would, concurrently, with results
/// in request order and no hooks approved. The answer is 200 with each item's
/// own status and body, so a failure in one never stops the rest.
pub async fn start_suggestions(
    State(state): State<Arc<AppState>>,
    body: Result<Json<StartBatchBody>, axum::extract::rejection::JsonRejection>,
) -> axum::response::Response {
    if state.read_only {
        return super::read_only_response();
    }
    let Json(body) = match body {
        Ok(body) => body,
        Err(rejection) => return rejection.into_response(),
    };
    let Some(host) = state.plugin_host.clone() else {
        return unavailable();
    };
    if let Some(refused) = wrong_profile(&host, body.expected_profile.as_deref()) {
        return refused;
    }
    if body.items.is_empty() || body.items.len() > MAX_START_BATCH {
        return api_error(
            StatusCode::BAD_REQUEST,
            "validation_failed",
            format!("items must hold 1 to {MAX_START_BATCH} suggestions"),
        );
    }
    let expected_profile = body.expected_profile.or_else(|| {
        body.items
            .iter()
            .any(|item| item.trigger.is_some())
            .then(|| host.suggestions_profile())
    });
    let batch = BatchStart {
        requested: std::time::Instant::now(),
        locks: Default::default(),
    };
    let results = start_in_order(
        body.items,
        |StartBatchItem {
             provider_id,
             id,
             trigger,
         }| {
            let (state, batch) = (state.clone(), batch.clone());
            let expected_profile = expected_profile.clone();
            async move {
                let response = start_suggestion_with(
                    &state,
                    Ok(Json(StartBody {
                        expected_profile,
                        provider_id: provider_id.clone(),
                        id: id.clone(),
                        trigger,
                        project: None,
                        approve_hooks: false,
                        review_fingerprint: None,
                    })),
                    None,
                    Some(batch),
                    None,
                )
                .await;
                let (status, answer) = response_json(response).await.unwrap_or_else(|_| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        json!({ "error": "response_read_failed" }),
                    )
                });
                json!({
                    "provider_id": provider_id,
                    "id": id,
                    "status": status.as_u16(),
                    "body": answer,
                })
            }
        },
    )
    .await;
    Json(json!({ "results": results })).into_response()
}

pub async fn start_suggestion(
    State(state): State<Arc<AppState>>,
    body: Result<Json<StartBody>, axum::extract::rejection::JsonRejection>,
) -> axum::response::Response {
    start_suggestion_with(&state, body, None, None, None).await
}

/// `POST /api/suggestions/start`. `auto` is set when auto start asked for the
/// Session, carrying the kind and the Project path the sweep admitted it under,
/// which is recorded against the Session so the kind's limit keeps counting it.
/// `batch` is set for an item of a batch start.
pub(super) async fn start_suggestion_with(
    state: &Arc<AppState>,
    body: Result<Json<StartBody>, axum::extract::rejection::JsonRejection>,
    auto: Option<crate::plugin::suggestions::AutoOrigin>,
    batch: Option<BatchStart>,
    worker: Option<&crate::plugin::host_api::PluginRpcContext>,
) -> axum::response::Response {
    if state.read_only {
        return super::read_only_response();
    }
    let Json(body) = match body {
        Ok(body) => body,
        Err(rejection) => return rejection.into_response(),
    };
    let Some(host) = state.plugin_host.clone() else {
        return unavailable();
    };
    if let Some(refused) = wrong_profile(&host, body.expected_profile.as_deref()) {
        return refused;
    }
    let Some(provider) = find_provider(&body.provider_id) else {
        return unknown_provider();
    };
    let start_in = body.project.is_some();
    let StartBody {
        provider_id,
        id,
        trigger,
        project,
        approve_hooks,
        review_fingerprint,
        expected_profile,
    } = body;
    let expected_profile =
        expected_profile.or_else(|| trigger.as_ref().map(|_| host.suggestions_profile()));

    // The sweep selected one occurrence; refuse when the published item has
    // been replaced since then, so its identity is carried into the create.
    let expected_occurrence = auto.as_ref().and_then(|origin| {
        origin
            .occurrence
            .as_deref()
            .map(|expected| (origin.criterion.clone(), expected.to_string()))
    });

    let manual = worker.is_none() && auto.is_none();
    let prefill = {
        let trigger = trigger.clone();
        let expected_profile = expected_profile.clone();
        let (host, id) = (host.clone(), id.clone());
        tokio::task::spawn_blocking(move || {
            if let Some(project) = project {
                match link_project(
                    &host,
                    &provider,
                    &id,
                    &project.path,
                    suggestions::StartGuard {
                        trigger: trigger.as_deref(),
                        manual,
                    },
                    expected_profile.as_deref(),
                )? {
                    None => return Ok(Err(stale_item())),
                    Some(Err(message)) => {
                        return Ok(Err(api_error(
                            StatusCode::BAD_REQUEST,
                            "validation_failed",
                            message,
                        )))
                    }
                    Some(Ok(())) => {}
                }
            }
            let expected_occurrence = expected_occurrence
                .as_ref()
                .map(|(criterion, trigger)| (criterion.as_str(), trigger.as_str()));
            prefill_for(
                &host,
                &provider,
                &id,
                expected_occurrence,
                suggestions::StartGuard {
                    trigger: trigger.as_deref(),
                    manual,
                },
                expected_profile.as_deref(),
            )
            .map(Ok)
        })
        .await
    };
    let prefill = match prefill {
        Ok(Ok(Ok(Some(Ok(prefill))))) => prefill,
        Ok(Ok(Ok(Some(Err(refusal))))) => return refusal_response(refusal),
        Ok(Ok(Ok(None))) => return stale_item(),
        Ok(Ok(Err(response))) => return response,
        Ok(Err(error)) => return internal(error),
        Err(error) => return internal(error),
    };
    let Some(path) = prefill["project"]["path"].as_str().map(String::from) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": "no_project",
                "message": "This suggestion's repo is not linked to a Project",
                "hint": "link_project",
            })),
        )
            .into_response();
    };

    // The sweep admitted this Session for another Project: one relinked between
    // the two reads would be charged to a Project it does not run in. Its own
    // code, not `stale_suggestion`, lets the sweep free the attempt it claimed.
    if auto.as_ref().is_some_and(|auto| auto.project_path != path) {
        return api_error(
            StatusCode::CONFLICT,
            "project_changed",
            "The suggestion's Project changed; the next refresh retries it",
        );
    }

    // The sweep admitted this Session from an earlier read: an item that now
    // needs the user (a YOLO preset, another Project linked) must not start
    // unseen, and the Project alone does not say so.
    let profile = state.served_profile().to_string();
    if auto.is_some() {
        let (profile, prefill) = (profile.clone(), prefill.clone());
        let verdict = tokio::task::spawn_blocking(move || {
            auto::eligible(&prefill, &auto::launch_session(&profile, &prefill))
        })
        .await;
        match verdict {
            Ok(Ok(_)) => {}
            Ok(Err(reason)) => {
                return api_error(StatusCode::CONFLICT, "eligibility_changed", reason)
            }
            Err(error) => return internal(error),
        }
    }

    // A YOLO preset starts an unattended Session; a worker needs the grant for it.
    if let Some(ctx) = worker {
        let (profile, prefill) = (profile.clone(), prefill.clone());
        let yolo = tokio::task::spawn_blocking(move || {
            auto::yolo_refusal(&prefill, &auto::launch_session(&profile, &prefill))
        })
        .await;
        match yolo {
            Ok(Some(_)) => {
                let cap = crate::server::plugin_session_api::CAP_SESSION_UNATTENDED;
                if ctx.require(cap).is_err() {
                    return (
                        StatusCode::FORBIDDEN,
                        Json(json!({
                            "error": "unattended_grant_required",
                            "message": "Starting this suggestion runs the agent in YOLO mode and needs the session.unattended grant",
                            "required_capability": cap,
                        })),
                    )
                        .into_response();
                }
            }
            Ok(None) => {}
            Err(error) => return internal(error),
        }
    }

    // A preset that supplies its own prompt sends it as the Session's first
    // turn; a worker needs the session.prompt grant for that.
    if let Some(ctx) = worker {
        let sends_prompt = prefill["initial_prompt"]
            .as_str()
            .is_some_and(|prompt| !prompt.trim().is_empty());
        if sends_prompt {
            let cap = crate::plugin::session_rpc::CAP_SESSION_PROMPT;
            if ctx.require(cap).is_err() {
                return (
                    StatusCode::FORBIDDEN,
                    Json(json!({
                        "error": "prompt_grant_required",
                        "message": "Starting this suggestion sends an initial prompt and needs the session.prompt grant",
                        "required_capability": cap,
                    })),
                )
                    .into_response();
            }
        }
    }

    // The create gate still refuses unapproved hooks; this tells the caller what to approve.
    let (review_profile, review_path) = (profile.clone(), path.clone());
    let review = tokio::task::spawn_blocking(move || {
        super::sessions::review_start_trust(&review_profile, std::path::Path::new(&review_path))
    })
    .await;
    let review = match review {
        Ok(Ok(review)) => review,
        Ok(Err(error)) => {
            return start_failed(
                error.to_string(),
                "Check the Project's folder, then try again.",
            )
        }
        Err(error) => return internal(error),
    };
    let (mut trust_hooks, mut trust_review) = (None, None);
    if review.hooks_need_trust || review.mcp_need_trust {
        if !approve_hooks {
            return hooks_need_trust(&review);
        }
        let Some(fingerprint) = review_fingerprint else {
            return api_error(
                StatusCode::BAD_REQUEST,
                "validation_failed",
                "approve_hooks needs the review_fingerprint of the hooks it approves",
            );
        };
        (trust_hooks, trust_review) = (Some(true), Some(fingerprint));
    }

    let prompt = prefill["initial_prompt"]
        .as_str()
        .filter(|prompt| !prompt.is_empty());
    let sent = prompt.map(String::from);
    let create = create_body(
        &prefill,
        &path,
        (&provider_id, &id),
        prompt,
        (trust_hooks, trust_review),
    );
    let mut create = match create {
        Ok(create) => create,
        Err(error) => return internal(error),
    };
    if trigger.is_some() {
        if let Some(origin) = create.suggestion.as_mut() {
            origin.profile = expected_profile;
        }
    }
    create.suggestion_trigger = trigger;
    let reference = uuid::Uuid::new_v4().to_string();
    let _project_dir = match &batch {
        Some(batch) if !create.worktree_enabled => {
            Some(project_dir_guard(&batch.locks, &path).await)
        }
        _ => None,
    };
    let response = super::sessions::create_session_with(
        state.clone(),
        false,
        &reference,
        false,
        create,
        super::sessions::CreateOrigin {
            initial_turn: None,
            prompt_origin: crate::daemon::PromptOrigin::Unknown,
            via: crate::plugin::suggestions::StartedVia::Start(sent),
            auto_start: auto,
            manual_suggestion: manual,
            level_elevated: true,
            level_check: None,
            sandbox_omitted: false,
            requested: batch.map(|batch| batch.requested),
        },
    )
    .await;
    let outcome = start_outcome(response, profile, path).await;
    if start_in && outcome.status() == StatusCode::CREATED {
        crate::telemetry::feature_use::record(
            crate::telemetry::feature_use::FeatureUse::SuggestStartIn,
        );
    }
    outcome
}

pub async fn prepare_suggestion(
    State(state): State<Arc<AppState>>,
    body: Result<Json<ItemRef>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    let Json(item) = match body {
        Ok(body) => body,
        Err(rejection) => return rejection.into_response(),
    };
    let Some(host) = state.plugin_host.clone() else {
        return unavailable();
    };
    if let Some(refused) = wrong_profile(&host, item.expected_profile.as_deref()) {
        return refused;
    }
    let Some(provider) = find_provider(&item.provider_id) else {
        return unknown_provider();
    };
    let expected_profile = item
        .expected_profile
        .clone()
        .or_else(|| item.trigger.as_ref().map(|_| host.suggestions_profile()));
    let result = tokio::task::spawn_blocking(move || {
        prefill_for(
            &host,
            &provider,
            &item.id,
            None,
            suggestions::StartGuard {
                trigger: item.trigger.as_deref(),
                manual: true,
            },
            expected_profile.as_deref(),
        )
    })
    .await;
    match result {
        Ok(Ok(Some(Ok(prefill)))) => Json(prefill).into_response(),
        Ok(Ok(Some(Err(refusal)))) => refusal_response(refusal),
        Ok(Ok(None)) => stale_item(),
        Ok(Err(error)) => internal(error),
        Err(error) => internal(error),
    }
}

fn check_declared(
    provider: Option<Provider>,
    criterion: &str,
) -> Result<Provider, axum::response::Response> {
    let provider = provider.ok_or_else(unknown_provider)?;
    if provider
        .spec
        .sources
        .iter()
        .any(|s| s.criterion == criterion)
    {
        Ok(provider)
    } else {
        Err(api_error(
            StatusCode::BAD_REQUEST,
            "validation_failed",
            "The provider does not declare that criterion",
        ))
    }
}

/// What a PUT must satisfy before anything is stored.
fn check_preset_put(
    provider: Option<Provider>,
    criterion: &str,
    config: &crate::session::config::Config,
    preset: &Preset,
) -> Result<(), axum::response::Response> {
    check_declared(provider, criterion)?;
    let invalid =
        |message: String| api_error(StatusCode::BAD_REQUEST, "validation_failed", message);
    let known_agent = crate::agents::get_agent(&preset.agent).is_some()
        || config
            .session
            .custom_agents
            .get(&preset.agent)
            .is_some_and(|command| !command.trim().is_empty());
    if !known_agent {
        return Err(invalid(format!("Unknown agent {:?}", preset.agent)));
    }
    if preset
        .prompt
        .as_deref()
        .is_some_and(|prompt| prompt.len() > crate::session::MAX_INITIAL_PROMPT_BYTES)
    {
        return Err(invalid(format!(
            "Prompt is limited to {} bytes",
            crate::session::MAX_INITIAL_PROMPT_BYTES
        )));
    }
    Ok(())
}

fn preset_json(
    provider_id: &str,
    criterion: &str,
    stored: Option<Preset>,
    defaults: &Preset,
    overridden: &[&str],
) -> serde_json::Value {
    json!({
        "provider_id": provider_id,
        "criterion": criterion,
        "customized": stored.is_some(),
        "preset": stored.as_ref().unwrap_or(defaults),
        "defaults": defaults,
        "project_overrides": overridden,
    })
}

/// The preset of every declared kind, resolved against the new-Session defaults.
pub async fn get_suggestion_presets(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let Some(host) = state.plugin_host.clone() else {
        return Json(json!({ "presets": [] })).into_response();
    };
    let result = tokio::task::spawn_blocking(move || {
        let profile = host.suggestions_profile();
        let defaults = suggestions::default_preset(
            &crate::session::config::profile_config::resolve_config_or_warn(&profile),
        );
        let overridden = suggestions::project_default_overrides(
            &profile,
            &crate::session::projects::load_merged(&profile)?,
            &defaults,
        );
        let mut stored: std::collections::HashMap<(String, String), Preset> = host
            .with_suggestions_db(suggestions::presets)?
            .into_iter()
            .map(|(provider_id, criterion, preset)| ((provider_id, criterion), preset))
            .collect();
        let presets: Vec<_> = suggestions::providers()
            .into_iter()
            .flat_map(|provider| {
                provider
                    .spec
                    .sources
                    .iter()
                    .map(|source| (provider.id.clone(), source.criterion.clone()))
                    .collect::<Vec<_>>()
            })
            .map(|key| {
                let preset = stored.remove(&key);
                preset_json(&key.0, &key.1, preset, &defaults, &overridden)
            })
            .collect();
        Ok::<_, anyhow::Error>(json!({ "presets": presets }))
    })
    .await;
    match result {
        Ok(Ok(body)) => Json(body).into_response(),
        Ok(Err(error)) => internal(error),
        Err(error) => internal(error),
    }
}

pub async fn put_suggestion_preset(
    State(state): State<Arc<AppState>>,
    body: Result<Json<PresetBody>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    if state.read_only {
        return super::read_only_response();
    }
    let Json(body) = match body {
        Ok(body) => body,
        Err(rejection) => return rejection.into_response(),
    };
    let Some(host) = state.plugin_host.clone() else {
        return unavailable();
    };
    if let Some(refused) = wrong_profile(&host, body.expected_profile.as_deref()) {
        return refused;
    }
    let provider = find_provider(&body.provider_id);
    let result = tokio::task::spawn_blocking(move || {
        // The profile config is a disk read: keep it off the executor.
        let config = crate::session::config::profile_config::resolve_config_or_warn(
            &host.suggestions_profile(),
        );
        if let Err(response) = check_preset_put(provider, &body.criterion, &config, &body.preset) {
            return Ok(Err(response));
        }
        let defaults = suggestions::default_preset(&config);
        let overridden = suggestions::project_default_overrides(
            &host.suggestions_profile(),
            &crate::session::projects::load_merged(&host.suggestions_profile())?,
            &defaults,
        );
        host.with_suggestions_db(|conn, profile| {
            suggestions::set_preset(
                conn,
                profile,
                &body.provider_id,
                &body.criterion,
                &body.preset,
            )
        })?;
        Ok::<_, anyhow::Error>(Ok(preset_json(
            &body.provider_id,
            &body.criterion,
            Some(body.preset),
            &defaults,
            &overridden,
        )))
    })
    .await;
    match result {
        Ok(Ok(Ok(body))) => {
            crate::telemetry::feature_use::record(
                crate::telemetry::feature_use::FeatureUse::SuggestPresetEdit,
            );
            Json(body).into_response()
        }
        Ok(Ok(Err(response))) => response,
        Ok(Err(error)) => internal(error),
        Err(error) => internal(error),
    }
}

pub async fn delete_suggestion_preset(
    State(state): State<Arc<AppState>>,
    query: Result<Query<PresetKey>, axum::extract::rejection::QueryRejection>,
) -> impl IntoResponse {
    if state.read_only {
        return super::read_only_response();
    }
    let Query(key) = match query {
        Ok(query) => query,
        Err(rejection) => return rejection.into_response(),
    };
    let Some(host) = state.plugin_host.clone() else {
        return unavailable();
    };
    if let Some(refused) = wrong_profile(&host, key.expected_profile.as_deref()) {
        return refused;
    }
    // No provider or criterion check: a stored preset must stay resettable
    // after its plugin is disabled or drops the criterion.
    let result = tokio::task::spawn_blocking(move || {
        host.with_suggestions_db(|conn, profile| {
            suggestions::delete_preset(conn, profile, &key.provider_id, &key.criterion)
        })
    })
    .await;
    match result {
        Ok(Ok(())) => {
            crate::telemetry::feature_use::record(
                crate::telemetry::feature_use::FeatureUse::SuggestPresetReset,
            );
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(Err(error)) => internal(error),
        Err(error) => internal(error),
    }
}

pub async fn list_suggestion_mappings(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let Some(host) = state.plugin_host.clone() else {
        return unavailable();
    };
    let result =
        tokio::task::spawn_blocking(move || host.with_suggestions_db(suggestions::list_mappings))
            .await;
    match result {
        Ok(Ok(mappings)) => Json(mappings).into_response(),
        Ok(Err(error)) => internal(error),
        Err(error) => internal(error),
    }
}

/// The Projects a mapping may name, each with the `owner/repo` of its git
/// `origin` (or `null`), so a client can propose mappings. Mutates nothing.
pub async fn list_suggestion_projects(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let Some(host) = state.plugin_host.clone() else {
        return unavailable();
    };
    let result = tokio::task::spawn_blocking(move || {
        let registered = crate::session::projects::load_merged(&host.suggestions_profile())?;
        let projects: Vec<_> = registered
            .into_iter()
            .map(|p| {
                let origin = crate::git::get_remote_slug(std::path::Path::new(&p.path));
                json!({ "name": p.name, "path": p.path, "origin": origin })
            })
            .collect();
        Ok::<_, anyhow::Error>(json!({ "projects": projects }))
    })
    .await;
    match result {
        Ok(Ok(body)) => Json(body).into_response(),
        Ok(Err(error)) => internal(error),
        Err(error) => internal(error),
    }
}

pub async fn put_suggestion_mapping(
    State(state): State<Arc<AppState>>,
    body: Result<Json<MappingBody>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    if state.read_only {
        return super::read_only_response();
    }
    let Json(body) = match body {
        Ok(body) => body,
        Err(rejection) => return rejection.into_response(),
    };
    let Some(host) = state.plugin_host.clone() else {
        return unavailable();
    };
    if let Some(refused) = wrong_profile(&host, body.expected_profile.as_deref()) {
        return refused;
    }
    if find_provider(&body.provider_id).is_none() {
        return unknown_provider();
    }
    let result = tokio::task::spawn_blocking(move || {
        let profile = host.suggestions_profile();
        let registered = crate::session::projects::load_merged(&profile)?;
        let projects =
            match suggestions::normalize_mapping(&body.mapping_key, &body.projects, &registered) {
                Ok(projects) => projects,
                Err(message) => return Ok(Err(message)),
            };
        host.with_suggestions_db(|conn, profile| {
            suggestions::put_mapping(
                conn,
                profile,
                &body.provider_id,
                &body.mapping_key,
                &projects,
            )
        })?;
        Ok::<_, anyhow::Error>(Ok(json!({
            "provider_id": body.provider_id,
            "mapping_key": body.mapping_key,
            "projects": projects,
        })))
    })
    .await;
    match result {
        Ok(Ok(Ok(stored))) => {
            crate::telemetry::feature_use::record(
                crate::telemetry::feature_use::FeatureUse::SuggestMappingAdd,
            );
            Json(stored).into_response()
        }
        Ok(Ok(Err(message))) => api_error(StatusCode::BAD_REQUEST, "validation_failed", message),
        Ok(Err(error)) => internal(error),
        Err(error) => internal(error),
    }
}

/// The server's handler for the suggestions consumer RPCs. The state is weak so
/// the handler does not keep the daemon alive; startup installs it on the host.
pub(crate) struct SuggestionRpc {
    state: std::sync::Weak<AppState>,
}

impl SuggestionRpc {
    pub(crate) fn new(state: std::sync::Weak<AppState>) -> Self {
        Self { state }
    }
}

impl crate::plugin::suggestions_rpc::SuggestionsRpc for SuggestionRpc {
    fn call<'a>(
        self: Arc<Self>,
        ctx: &'a PluginRpcContext,
        method: &'a str,
        params: &'a Value,
    ) -> BoxFuture<'a, Result<Value, DispatchError>> {
        Box::pin(async move {
            let state = self.state.upgrade().ok_or_else(|| {
                DispatchError::with_kind(
                    crate::plugin::protocol::codes::SERVICE_UNAVAILABLE,
                    "service_unavailable",
                    "the daemon is shutting down",
                )
            })?;
            dispatch_from_worker(&state, ctx, method, params).await
        })
    }
}

fn parse_params<T: serde::de::DeserializeOwned>(params: &Value) -> Result<T, DispatchError> {
    let params = if params.is_null() {
        &Value::Object(Default::default())
    } else {
        params
    };
    serde_json::from_value(params.clone())
        .map_err(|error| DispatchError::invalid_params(format!("invalid params: {error}")))
}

fn host_unavailable() -> DispatchError {
    DispatchError::with_kind(
        crate::plugin::protocol::codes::SERVICE_UNAVAILABLE,
        "service_unavailable",
        "Plugin host is unavailable",
    )
}

fn write_guard(state: &AppState) -> Result<(), DispatchError> {
    use crate::plugin::protocol::codes;
    if state.read_only {
        return Err(DispatchError::with_kind(
            codes::FORBIDDEN,
            "read_only",
            "The daemon is in read-only mode",
        ));
    }
    if state.cityhall_mode {
        return Err(DispatchError::with_kind(
            codes::FORBIDDEN,
            "cityhall_mode",
            "This action is disabled in CityHall client mode",
        ));
    }
    Ok(())
}

fn handler(state: &AppState) -> Result<&Arc<crate::plugin::host::PluginHost>, DispatchError> {
    state.plugin_host.as_ref().ok_or_else(host_unavailable)
}

async fn response_value(response: axum::response::Response) -> Result<Value, DispatchError> {
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .map_err(rpc_internal)?;
    let body: Value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).map_err(rpc_internal)?
    };
    if status.is_success() {
        return Ok(if body.is_null() { json!({}) } else { body });
    }
    Err(handler_error(status, body))
}

fn check_profile(
    host: &crate::plugin::host::PluginHost,
    expected: Option<&str>,
) -> Result<(), DispatchError> {
    let served = host.suggestions_profile();
    match expected.filter(|expected| *expected != served) {
        Some(_) => Err(DispatchError::with_kind(
            crate::plugin::protocol::codes::CONFLICT,
            "profile_mismatch",
            format!(
                "This Daemon serves profile {served}, not the one you selected; nothing changed"
            ),
        )),
        None => Ok(()),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProfileOnly {
    #[serde(default)]
    expected_profile: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RefreshParams {
    #[serde(default)]
    expected_profile: Option<String>,
    #[serde(default)]
    provider_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProviderParams {
    #[serde(default)]
    expected_profile: Option<String>,
    provider_id: String,
}

/// Maps an HTTP handler's error body to the worker RPC error shape: the JSON-RPC
/// code follows the error kind, and `data.kind` carries the stable name plus the
/// body's extra fields.
fn handler_error(status: StatusCode, body: Value) -> DispatchError {
    use crate::plugin::protocol::codes;
    let kind = body["error"].as_str().unwrap_or("internal_error");
    let code = match kind {
        "validation_failed" | "unknown_provider" | "no_project" => codes::INVALID_PARAMS,
        "stale_suggestion"
        | "already_started"
        | "project_changed"
        | "eligibility_changed"
        | "trust_changed"
        | "profile_mismatch" => codes::CONFLICT,
        "hooks_need_trust" | "start_failed" => codes::FAILED_PRECONDITION,
        "read_only" | "cityhall_mode" | "hooks_user_approval" => codes::FORBIDDEN,
        "unattended_grant_required" | "prompt_grant_required" => codes::POLICY_DENIED,
        _ => codes::INTERNAL_ERROR,
    };
    let message = body["message"]
        .as_str()
        .map(String::from)
        .unwrap_or_else(|| format!("suggestions request failed ({status})"));
    let mut data = body.as_object().cloned().unwrap_or_default();
    data.remove("error");
    data.insert("kind".into(), json!(kind));
    DispatchError {
        code,
        message,
        data: Some(Value::Object(data)),
    }
}

fn rpc_internal(error: impl std::fmt::Display) -> DispatchError {
    DispatchError::internal(error.to_string())
}

pub(super) async fn dispatch_from_worker(
    state: &Arc<AppState>,
    ctx: &PluginRpcContext,
    method: &str,
    params: &Value,
) -> Result<Value, DispatchError> {
    use crate::plugin::protocol::codes;
    use crate::plugin::suggestions_rpc::required_capability;
    let cap = required_capability(method)
        .ok_or_else(|| DispatchError::internal(format!("unknown suggestions method {method:?}")))?;
    ctx.require(cap)?;
    Box::pin(async {
        match method {
        "suggestions.get" => {
            let params: ProfileOnly = parse_params(params)?;
            let host = handler(state)?.clone();
            check_profile(&host, params.expected_profile.as_deref())?;
            let mut body =
                response_value(get_suggestions(State(state.clone())).await.into_response()).await?;
            let live_ids: std::collections::HashSet<String> = {
                let instances = state.instances.read().await;
                instances
                    .iter()
                    .filter(|inst| !inst.is_trashed())
                    .map(|inst| inst.id.clone())
                    .collect()
            };
            let reads = {
                let host = host.clone();
                let live_ids = live_ids.clone();
                tokio::task::spawn_blocking(move || {
                    host.with_suggestions_db(|conn, profile| {
                        Ok::<_, anyhow::Error>((
                            suggestions::links(conn, profile, &|id| live_ids.contains(id))?,
                            suggestions::list_mappings(conn, profile)?,
                        ))
                    })
                })
                .await
                .map_err(rpc_internal)?
                .map_err(rpc_internal)?
            };
            let (links, mappings) = reads;
            // CityHall hides terminal Sessions; keep their links out too.
            let visible: Option<std::collections::HashSet<String>> = if state.cityhall_mode {
                let instances = state.instances.read().await;
                Some(
                    instances
                        .iter()
                        .filter(|inst| !inst.is_trashed() && inst.is_structured())
                        .map(|inst| inst.id.clone())
                        .collect(),
                )
            } else {
                None
            };
            let links: Vec<Value> = links
                .into_iter()
                .filter(|link| {
                    visible
                        .as_ref()
                        .is_none_or(|visible| visible.contains(&link.session_id))
                })
                .map(|link| {
                    json!({
                        "provider_id": link.provider_id,
                        "item_id": link.item_id,
                        "session_id": link.session_id,
                        "started_via": link.started_via.as_str(),
                        "started_prompt": link.started_via.prompt(),
                    })
                })
                .collect();
            body["links"] = json!(links);
            body["mappings"] = mappings["mappings"].clone();
            Ok(body)
        }
        "suggestions.projects" => {
            let params: ProfileOnly = parse_params(params)?;
            let host = handler(state)?;
            check_profile(host, params.expected_profile.as_deref())?;
            response_value(
                list_suggestion_projects(State(state.clone()))
                    .await
                    .into_response(),
            )
            .await
        }
        "suggestions.prepare" => {
            let item: ItemRef = parse_params(params)?;
            response_value(
                prepare_suggestion(
                    State(state.clone()),
                    Ok::<_, axum::extract::rejection::JsonRejection>(Json(item)),
                )
                .await
                .into_response(),
            )
            .await
        }
        "suggestions.refresh" => {
            write_guard(state)?;
            let params: RefreshParams = parse_params(params)?;
            let host = handler(state)?;
            check_profile(host, params.expected_profile.as_deref())?;
            let notified = host
                .refresh_suggestions(params.provider_id.as_deref())
                .await;
            Ok(json!({ "ok": true, "notified": notified }))
        }
        "suggestions.checks.run" => {
            write_guard(state)?;
            let params: ProfileOnly = parse_params(params)?;
            let host = handler(state)?;
            check_profile(host, params.expected_profile.as_deref())?;
            let notified = host.run_suggestion_checks().await;
            Ok(json!({ "ok": true, "notified": notified }))
        }
        "suggestions.fix" => {
            write_guard(state)?;
            let params: ProviderParams = parse_params(params)?;
            let host = handler(state)?;
            check_profile(host, params.expected_profile.as_deref())?;
            let provider_id = params.provider_id.as_str();
            if find_provider(provider_id).is_none() {
                return Err(handler_error(
                    StatusCode::NOT_FOUND,
                    json!({ "error": "unknown_provider", "message": "No active plugin provides suggestions under that id" }),
                ));
            }
            match handler(state)?.run_suggestion_fix(provider_id).await {
                Ok(Some(notified)) => Ok(json!({ "ok": true, "notified": usize::from(notified) })),
                Ok(None) => Err(DispatchError::with_kind(
                    codes::INVALID_PARAMS,
                    "validation_failed",
                    "The provider has no fix for its current error",
                )),
                Err(error) => Err(rpc_internal(error)),
            }
        }
        "suggestions.dismiss" => {
            write_guard(state)?;
            let item: ItemRef = parse_params(params)?;
            response_value(
                dismiss_suggestion(
                    State(state.clone()),
                    Ok::<_, axum::extract::rejection::JsonRejection>(Json(item)),
                )
                .await
                .into_response(),
            )
            .await
        }
        "suggestions.restore" => {
            write_guard(state)?;
            let item: ItemRef = parse_params(params)?;
            response_value(
                undismiss_suggestion(
                    State(state.clone()),
                    Ok::<_, axum::extract::rejection::JsonRejection>(Json(item)),
                )
                .await
                .into_response(),
            )
            .await
        }
        "suggestions.source.set" => {
            write_guard(state)?;
            let body: SourceBody = parse_params(params)?;
            response_value(
                update_suggestion_source(
                    State(state.clone()),
                    Ok::<_, axum::extract::rejection::JsonRejection>(Json(body)),
                )
                .await
                .into_response(),
            )
            .await
        }
        "suggestions.prefs.set" => {
            write_guard(state)?;
            let patch: suggestions::PrefsPatch = parse_params(params)?;
            response_value(
                patch_suggestion_prefs(
                    State(state.clone()),
                    Ok::<_, axum::extract::rejection::JsonRejection>(Json(patch)),
                )
                .await
                .into_response(),
            )
            .await
        }
        "suggestions.preset.set" => {
            write_guard(state)?;
            let body: PresetBody = parse_params(params)?;
            // A preset that supplies its own prompt sends it as the Session's
            // first turn; a worker needs the session.prompt grant for that.
            if body.preset.prompt.is_some() {
                let cap = crate::plugin::session_rpc::CAP_SESSION_PROMPT;
                if ctx.require(cap).is_err() {
                    return Err(DispatchError {
                        code: codes::POLICY_DENIED,
                        message: "Storing a suggestion preset with a prompt needs the session.prompt grant".into(),
                        data: Some(json!({
                            "kind": "prompt_grant_required",
                            "required_capability": cap,
                        })),
                    });
                }
            }
            response_value(
                put_suggestion_preset(
                    State(state.clone()),
                    Ok::<_, axum::extract::rejection::JsonRejection>(Json(body)),
                )
                .await
                .into_response(),
            )
            .await
        }
        "suggestions.preset.reset" => {
            write_guard(state)?;
            let key: PresetKey = parse_params(params)?;
            response_value(
                delete_suggestion_preset(
                    State(state.clone()),
                    Ok::<_, axum::extract::rejection::QueryRejection>(Query(key)),
                )
                .await
                .into_response(),
            )
            .await
        }
        "suggestions.mapping.set" => {
            write_guard(state)?;
            let body: MappingBody = parse_params(params)?;
            response_value(
                put_suggestion_mapping(
                    State(state.clone()),
                    Ok::<_, axum::extract::rejection::JsonRejection>(Json(body)),
                )
                .await
                .into_response(),
            )
            .await
        }
        "suggestions.mapping.delete" => {
            write_guard(state)?;
            let target: MappingRef = parse_params(params)?;
            response_value(
                delete_suggestion_mapping(
                    State(state.clone()),
                    Ok::<_, axum::extract::rejection::QueryRejection>(Query(target)),
                )
                .await
                .into_response(),
            )
            .await
        }
        "suggestions.start" => {
            write_guard(state)?;
            let body: StartBody = parse_params(params)?;
            if body.approve_hooks || body.review_fingerprint.is_some() {
                return Err(DispatchError::with_kind(
                    codes::FORBIDDEN,
                    "hooks_user_approval",
                    "Only the user can approve repository hooks; a plugin cannot send approve_hooks or review_fingerprint",
                ));
            }
            response_value(
                start_suggestion_with(
                    state,
                    Ok::<_, axum::extract::rejection::JsonRejection>(Json(body)),
                    None,
                    None,
                    Some(ctx),
                )
                .await
                .into_response(),
            )
            .await
        }
        other => Err(DispatchError::internal(format!(
            "suggestions RPC routed unknown method {other:?}"
        ))),
    }
    }).await
}

pub async fn delete_suggestion_mapping(
    State(state): State<Arc<AppState>>,
    query: Result<Query<MappingRef>, axum::extract::rejection::QueryRejection>,
) -> impl IntoResponse {
    if state.read_only {
        return super::read_only_response();
    }
    let Query(target) = match query {
        Ok(query) => query,
        Err(rejection) => return rejection.into_response(),
    };
    let Some(host) = state.plugin_host.clone() else {
        return unavailable();
    };
    if let Some(refused) = wrong_profile(&host, target.expected_profile.as_deref()) {
        return refused;
    }
    let result = tokio::task::spawn_blocking(move || {
        host.with_suggestions_db(|conn, profile| {
            suggestions::delete_mapping(conn, profile, &target.provider_id, &target.mapping_key)
        })
    })
    .await;
    match result {
        Ok(Ok(deleted)) => Json(json!({ "ok": true, "deleted": deleted })).into_response(),
        Ok(Err(error)) => internal(error),
        Err(error) => internal(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_batch_overlaps_its_items_and_keeps_request_order() {
        let barrier = Arc::new(tokio::sync::Barrier::new(START_BATCH_CONCURRENCY));
        let last_done = Arc::new(tokio::sync::Notify::new());
        let last = START_BATCH_CONCURRENCY - 1;
        let run = start_in_order((0..START_BATCH_CONCURRENCY).collect(), |i| {
            let (barrier, last_done) = (barrier.clone(), last_done.clone());
            async move {
                barrier.wait().await;
                if i == last {
                    last_done.notify_one();
                } else if i == 0 {
                    last_done.notified().await;
                }
                json!(i)
            }
        });
        let results = tokio::time::timeout(std::time::Duration::from_secs(10), run)
            .await
            .expect("items must overlap: a serial run never passes the barrier");
        assert_eq!(
            results,
            (0..START_BATCH_CONCURRENCY)
                .map(|i| json!(i))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_worktree_preset_creates_its_branch() {
        for (worktree, expected) in [(true, true), (false, false)] {
            let prefill = json!({ "title": "t", "tool": "claude", "view": "terminal",
                "yolo": false, "worktree": worktree, "sandbox": false });
            let body = create_body(&prefill, "/repo", ("p", "1"), None, (None, None)).unwrap();
            assert_eq!(body.worktree_enabled, expected);
            assert_eq!(body.create_new_branch, expected);
        }
    }
}
