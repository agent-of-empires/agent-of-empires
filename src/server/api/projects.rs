//! Canonical project reads and explicitly scoped registry commits.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde::Deserialize;

use super::{api_error_with_code_header, AppState};
use crate::daemon::{
    CreateProjectBody, ProfileSnapshot, ProjectResponse, ReloadFailureCode, RuntimeHealth,
};
use crate::server::auth::{handler_elevated, AuthenticatedBrowserSession};
use crate::server::principal::{authorize, Capability, Principal};
use crate::session::config::settings_schema::validate_project_plugin_setting;
use crate::session::projects::{self, ProjectPatch, RegistryError};
use crate::session::{Project, ProjectScope};

impl From<Project> for ProjectResponse {
    fn from(project: Project) -> Self {
        Self {
            name: project.name,
            path: projects::canonical_key(project.path),
            scope: project.scope,
            default_base_branch: project.default_base_branch,
            pinned: project.pinned,
            overrides: project.overrides,
        }
    }
}

#[derive(Deserialize)]
pub struct ProjectQuery {
    pub scope: Option<String>,
    /// Profile whose registry entries to resolve; defaults to the served profile.
    #[serde(default)]
    pub profile: Option<String>,
    /// Client-anchored path for an update or remove, matched after the name.
    #[serde(default)]
    pub path: Option<String>,
}

fn project_error(status: StatusCode, code: &str, message: &str) -> Response {
    (
        status,
        Json(serde_json::json!({"error": code, "message": message})),
    )
        .into_response()
}

fn write_scope(scope: Option<&str>) -> Result<ProjectScope, Response> {
    match scope {
        Some("global") => Ok(ProjectScope::Global),
        Some("profile") => Ok(ProjectScope::Profile),
        _ => Err(project_error(
            StatusCode::BAD_REQUEST,
            "bad_scope",
            "An explicit global or profile scope is required",
        )),
    }
}

fn profile_index(profiles: &[ProfileSnapshot], name: Option<&str>) -> Result<usize, Response> {
    let name = name.ok_or_else(|| {
        project_error(
            StatusCode::BAD_REQUEST,
            "profile_required",
            "An explicit profile is required",
        )
    })?;
    profiles
        .iter()
        .position(|profile| profile.name == name)
        .ok_or_else(|| {
            project_error(
                StatusCode::NOT_FOUND,
                "profile_not_found",
                "Profile not found",
            )
        })
}

#[tracing::instrument(target = "http.api.projects", skip_all)]
pub async fn list_projects(
    State(state): State<Arc<AppState>>,
    Query(query): Query<ProjectQuery>,
) -> Response {
    if query
        .scope
        .as_deref()
        .is_some_and(|scope| scope != "global" && scope != "profile")
    {
        return project_error(
            StatusCode::BAD_REQUEST,
            "bad_scope",
            "Use global, profile, or omit the scope for merged projects",
        );
    }
    if let Some(profile) = query.profile.as_deref() {
        if let Err(message) = super::validate_profile_name(profile) {
            return project_error(StatusCode::BAD_REQUEST, "bad_profile", &message);
        }
    }
    let _namespace = state.profile_namespace.read().await;
    let snapshot = match state.runtime.publish(&state).await {
        Ok(snapshot) => snapshot,
        Err(error) => {
            tracing::debug!(target: "server.runtime", %error, "runtime publish failed");
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };
    let contents = &snapshot.value.contents;
    if query.scope.as_deref() == Some("global") {
        return Json(&contents.global_projects).into_response();
    }
    let served = state.served_profile();
    let index = match profile_index(
        &contents.profiles,
        Some(query.profile.as_deref().unwrap_or(&served)),
    ) {
        Ok(index) => index,
        Err(response) => return response,
    };
    let profile = &contents.profiles[index];
    if query.scope.as_deref() == Some("profile") {
        return Json(&profile.projects).into_response();
    }
    Json(projects::merge_project_scopes(
        &contents.global_projects,
        &profile.projects,
        |project| project.path.as_str(),
    ))
    .into_response()
}

enum ProjectChange<T> {
    Current(T),
    Removed(ProjectResponse),
}

async fn commit_project(
    state: Arc<AppState>,
    scope: ProjectScope,
    profile: Option<String>,
    status: StatusCode,
    mutate: impl FnOnce(
            &str,
            ProjectScope,
            &str,
        ) -> Result<projects::ProjectCommit<ProjectChange<usize>>, RegistryError>
        + Send
        + 'static,
) -> Response {
    let namespace = state.profile_namespace.read().await;
    let publication = state.publication.write().await;
    if *state.canonical_health.read().await != RuntimeHealth::Healthy {
        let file_watch = state.file_watch.clone();
        let loaded = tokio::task::spawn_blocking(move || {
            crate::server::reload::load_configuration_profiles(&file_watch)
        })
        .await;
        let loaded = match loaded {
            Ok(Ok(loaded)) => loaded,
            Ok(Err(error)) => {
                *state.canonical_health.write().await = error.health;
                state.runtime.request_publish();
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            Err(error) => {
                tracing::warn!(target: "http.api.projects", %error, "configuration validation task failed");
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
        };
        if loaded.native_health() == RuntimeHealth::Healthy {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        let suppressed =
            crate::session::recovery::snapshot_recently_restarted(&state.recently_restarted);
        crate::server::reload::merge_loaded_rows(
            &mut *state.instances.write().await,
            loaded.instances,
            crate::server::state::StatusSource::DiskOnly,
            &suppressed,
        );
        *state.canonical_metadata.write().await = loaded.metadata;
        state
            .runtime_read_cache
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .inventory = loaded.inventory;
    }
    let metadata = state.canonical_metadata.read().await;
    let default_profile = metadata.default_profile.clone();
    let selected_profile = if profile.is_some() || scope == ProjectScope::Profile {
        match profile_index(&metadata.profiles, profile.as_deref()) {
            Ok(index) => Some(index),
            Err(response) => return response,
        }
    } else {
        None
    };
    drop(metadata);
    let worker_state = state.clone();
    let result = tokio::task::spawn_blocking(move || {
        let result = (|| -> Result<_, RegistryError> {
            let profile = profile.as_deref().unwrap_or("");
            let validation_profile = if profile.is_empty() {
                default_profile.as_str()
            } else {
                profile
            };
            let commit = mutate(profile, scope, validation_profile)?;
            let metadata = worker_state.canonical_metadata.blocking_read();
            let shared_global = commit.target.same_target(&projects::open_registry(None)?)?;
            let mut shared_profiles = Vec::new();
            for (index, candidate) in metadata.profiles.iter().enumerate() {
                if commit
                    .target
                    .same_target(&projects::open_registry(Some(&candidate.name))?)?
                {
                    shared_profiles.push(index);
                }
            }
            if match scope {
                ProjectScope::Global => !shared_global,
                ProjectScope::Profile => {
                    !shared_profiles.contains(&selected_profile.expect("validated profile"))
                }
            } {
                return Err(
                    anyhow::anyhow!("project registry identity changed during commit").into(),
                );
            }
            Ok((
                commit.result,
                commit.effect,
                commit
                    .projects
                    .into_iter()
                    .map(ProjectResponse::from)
                    .collect::<Vec<_>>(),
                shared_global,
                shared_profiles,
            ))
        })();
        (profile, result)
    })
    .await;
    let (profile, result) = match result {
        Ok(result) => result,
        Err(error) => (None, Err(RegistryError::Other(error.into()))),
    };
    let (change, effect, mut committed, shared_global, shared_profiles) = match result {
        Ok(committed) => committed,
        Err(RegistryError::Conflict(message)) => {
            return project_error(StatusCode::CONFLICT, "conflict", &message)
        }
        Err(RegistryError::NotFound(message)) => {
            return project_error(StatusCode::NOT_FOUND, "not_found", &message)
        }
        Err(RegistryError::Forbidden(_)) => return elevation_required(),
        Err(RegistryError::Invalid(message)) => {
            return project_error(StatusCode::BAD_REQUEST, "validation_failed", &message)
        }
        Err(RegistryError::Other(error)) => {
            tracing::error!(target: "http.api.projects", %error, "project registry commit failed");
            *state.canonical_health.write().await = RuntimeHealth::Degraded {
                code: ReloadFailureCode::Metadata,
                profiles: if scope == ProjectScope::Profile {
                    profile.into_iter().collect()
                } else {
                    Vec::new()
                },
            };
            state.runtime.request_publish();
            return project_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "save_failed",
                "Failed to persist the project registry",
            );
        }
    };
    let change = match change {
        ProjectChange::Current(index) => ProjectChange::Current(committed[index].path.clone()),
        ProjectChange::Removed(project) => ProjectChange::Removed(project),
    };
    match &change {
        ProjectChange::Current(path) => {
            tracing::info!(target: "http.api.projects", ?scope, ?profile, %path, "project registry changed")
        }
        ProjectChange::Removed(project) => {
            tracing::info!(target: "http.api.projects", ?scope, ?profile, path = %project.path, name = %project.name, "project removed")
        }
    }
    {
        let mut metadata = state.canonical_metadata.write().await;
        match shared_profiles.split_last() {
            None => metadata.global_projects = committed,
            Some((&last, rest)) => {
                if shared_global {
                    let mut global = committed.clone();
                    if scope == ProjectScope::Profile {
                        for project in &mut global {
                            project.scope = ProjectScope::Global;
                        }
                    }
                    metadata.global_projects = global;
                }
                if scope == ProjectScope::Global {
                    for project in &mut committed {
                        project.scope = ProjectScope::Profile;
                    }
                }
                for &index in rest {
                    metadata.profiles[index].projects = committed.clone();
                }
                metadata.profiles[last].projects = committed;
            }
        }
    }
    state
        .mutation_epoch
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    state.runtime.request_publish();
    drop(publication);
    drop(namespace);
    if let Some(effect) = &effect {
        emit_effective_changes(&state, effect).await;
    }
    let snapshot = match state.runtime.publish(&state).await {
        Ok(snapshot) => snapshot,
        Err(error) => {
            tracing::debug!(target: "server.runtime", %error, "runtime publish failed");
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };
    let response = match change {
        ProjectChange::Removed(project) => (status, Json(project)).into_response(),
        ProjectChange::Current(path) => {
            let projects = match scope {
                ProjectScope::Global => Some(snapshot.value.contents.global_projects.as_slice()),
                ProjectScope::Profile => snapshot
                    .value
                    .contents
                    .profiles
                    .iter()
                    .find(|candidate| Some(candidate.name.as_str()) == profile.as_deref())
                    .map(|profile| profile.projects.as_slice()),
            };
            let Some(project) =
                projects.and_then(|projects| projects.iter().find(|project| project.path == path))
            else {
                return project_error(
                    StatusCode::CONFLICT,
                    "project_gone_after_commit",
                    "Project changed before its commit could be acknowledged",
                );
            };
            (status, Json(project)).into_response()
        }
    };
    crate::server::runtime::mutation_response(&snapshot.value.cursor, response)
}

pub(super) async fn set_mcp_toggle(
    state: Arc<AppState>,
    profile: String,
    path: String,
    key: String,
    enabled: Option<bool>,
) -> Response {
    let lookup_profile = crate::session::config::effective_profile(&profile);
    let found = tokio::task::spawn_blocking(move || {
        projects::find_by_canonical_path_strict(&lookup_profile, std::path::Path::new(&path))
    })
    .await;
    let project = match found {
        Ok(Ok(Some(project))) => project,
        Ok(Ok(None)) => return super::mcp::project_not_found(),
        Ok(Err(error)) => {
            tracing::error!(target: "http.api.projects", %error, "project lookup failed");
            return project_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "load_failed",
                "Failed to read the project registry",
            );
        }
        Err(error) => {
            tracing::error!(target: "http.api.projects", %error, "project lookup task failed");
            return project_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "load_failed",
                "Failed to read the project registry",
            );
        }
    };
    commit_project(
        state,
        project.scope,
        Some(crate::session::config::effective_profile(&profile)),
        StatusCode::OK,
        move |profile, scope, _| {
            projects::set_mcp_toggle(profile, scope, &project.path, key, enabled)
                .map(|commit| commit.map_result(ProjectChange::Current))
        },
    )
    .await
}

fn invalid_mcp_toggle_keys<'a>(mut keys: impl Iterator<Item = &'a String>) -> Option<Response> {
    keys.find(|key| !crate::session::mcp::mcp_toggle::is_valid_key(key))
        .map(|key| super::mcp::invalid_toggle_key(key))
}

#[tracing::instrument(target = "http.api.projects", skip_all)]
pub async fn create_project(
    State(state): State<Arc<AppState>>,
    session: Option<axum::Extension<AuthenticatedBrowserSession>>,
    loopback: Option<axum::Extension<Principal>>,
    body: Result<Json<CreateProjectBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if let Some(response) = super::cityhall_block(&state) {
        return response;
    }
    if state.read_only {
        return super::read_only_response();
    }
    let Json(mut body) = match body {
        Ok(b) => b,
        Err(rej) => return rej.into_response(),
    };
    if let Some(response) = invalid_mcp_toggle_keys(body.overrides.mcp_toggles.keys()) {
        return response;
    }
    body.overrides.default_tool = projects::normalize_default_tool(body.overrides.default_tool);
    body.overrides.plugin_settings.retain(|_, settings| {
        settings.retain(|_, value| !value.is_null());
        !settings.is_empty()
    });
    let scope = body.scope;
    let allow_override = body.allow_override;
    let preflight = tokio::task::spawn_blocking(move || {
        let profile = body.profile;
        let path = std::path::PathBuf::from(body.path);
        let canonical = path.canonicalize().unwrap_or(path);
        if !canonical.is_dir() {
            return Err(project_error(
                StatusCode::BAD_REQUEST,
                "not_a_directory",
                "Path does not exist or is not a directory",
            ));
        }
        let name = match body.name {
            Some(name) => name,
            None => {
                let base = canonical
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "project".to_owned());
                projects::unique_name(&profile, scope, &base)
            }
        };
        let project = Project::new(name, canonical.to_string_lossy(), scope)
            .with_base_branch(body.default_base_branch)
            .with_pinned(body.pinned)
            .with_overrides(body.overrides);
        Ok((profile, project))
    })
    .await;
    let (profile, project) = match preflight {
        Ok(Ok(preflight)) => preflight,
        Ok(Err(response)) => return response,
        Err(error) => {
            tracing::error!(target: "http.api.projects", %error, "project preflight failed");
            return project_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "create_failed",
                "Failed to prepare the project",
            );
        }
    };
    let plugin_settings: PluginSettingsPatch = project
        .overrides
        .plugin_settings
        .iter()
        .map(|(plugin, settings)| {
            (
                plugin.clone(),
                settings
                    .iter()
                    .map(|(key, value)| (key.clone(), Some(value.clone())))
                    .collect(),
            )
        })
        .collect();
    let elevated = handler_elevated(
        &state,
        session.as_deref(),
        authorize(loopback.as_deref(), Capability::SkipElevation),
    )
    .await;
    if !elevated
        && (!plugin_settings.values().all(BTreeMap::is_empty)
            || !project.overrides.mcp_toggles.is_empty())
    {
        return elevation_required();
    }
    if let Err(message) = validate_plugin_settings(&plugin_settings) {
        return project_error(StatusCode::BAD_REQUEST, "bad_plugin_setting", &message);
    }
    let sets_access = !project.overrides.mcp_access.is_inherit();
    commit_project(
        state,
        scope,
        (!profile.is_empty()).then_some(profile),
        StatusCode::CREATED,
        move |profile, scope, validation_profile| {
            let mut project = project;
            if let Some(tool) = project.overrides.default_tool.take() {
                let resolved = resolve_project_tool(
                    &tool,
                    validation_profile,
                    std::path::Path::new(&project.path),
                )
                .map_err(RegistryError::Invalid)?;
                project.overrides.default_tool = Some(resolved);
            }
            projects::add_guarded(profile, scope, project, allow_override, |effect| {
                if elevated || (!sets_access && effect.is_noop()) {
                    Ok(())
                } else {
                    Err(RegistryError::Forbidden(PROJECT_OVERRIDES_ELEVATION.into()))
                }
            })
            .map(|commit| commit.map_result(ProjectChange::Current))
        },
    )
    .await
}

#[tracing::instrument(target = "http.api.projects", skip_all)]
pub async fn delete_project(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    Query(query): Query<ProjectQuery>,
    session: Option<axum::Extension<AuthenticatedBrowserSession>>,
    loopback: Option<axum::Extension<Principal>>,
) -> Response {
    if let Some(response) = super::cityhall_block(&state) {
        return response;
    }
    if state.read_only {
        return super::read_only_response();
    }
    let scope = match write_scope(query.scope.as_deref()) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let elevated = handler_elevated(
        &state,
        session.as_deref(),
        authorize(loopback.as_deref(), Capability::SkipElevation),
    )
    .await;
    let anchored_path = query.path;
    commit_project(
        state,
        scope,
        query.profile,
        StatusCode::OK,
        move |profile, scope, _| {
            projects::remove_guarded(
                profile,
                scope,
                &name,
                anchored_path.as_deref(),
                |entry, effect| {
                    let holds_nothing = entry.overrides.plugin_settings.is_empty()
                        && entry.overrides.mcp_toggles.is_empty()
                        && entry.overrides.mcp_access.is_inherit();
                    if elevated || (holds_nothing && effect.is_noop()) {
                        Ok(())
                    } else {
                        Err(RegistryError::Forbidden(PROJECT_OVERRIDES_ELEVATION.into()))
                    }
                },
            )
            .map(|commit| commit.map_result(|removed| ProjectChange::Removed(removed.into())))
        },
    )
    .await
}
#[derive(Default)]
struct OverridesPatch {
    worktree_enabled: Option<Option<bool>>,
    smart_rename: Option<Option<bool>>,
    sandbox_enabled: Option<Option<bool>>,
    default_tool: Option<Option<String>>,
    mcp_access: Option<aoe_daemon_client::McpAccess>,
    /// Per plugin id, per setting key: `Some(value)` sets, `None` (JSON `null`) clears.
    plugin_settings: PluginSettingsPatch,
    mcp_toggles: BTreeMap<String, Option<bool>>,
}

type PluginSettingsPatch = BTreeMap<String, BTreeMap<String, Option<serde_json::Value>>>;

impl OverridesPatch {
    fn is_empty(&self) -> bool {
        self.worktree_enabled.is_none()
            && self.smart_rename.is_none()
            && self.sandbox_enabled.is_none()
            && self.default_tool.is_none()
            && self.mcp_access.is_none()
            && self.plugin_settings.is_empty()
            && self.mcp_toggles.is_empty()
    }
}

fn parse_plugin_settings_patch(
    body: &serde_json::Value,
) -> Result<PluginSettingsPatch, (&'static str, &'static str)> {
    const BAD: (&str, &str) = (
        "bad_field",
        "overrides.plugin_settings must map plugin ids to objects of setting values",
    );
    let Some(plugins) = body.get("plugin_settings") else {
        return Ok(PluginSettingsPatch::new());
    };
    let plugins = plugins.as_object().ok_or(BAD)?;
    plugins
        .iter()
        .map(|(plugin_id, settings)| {
            let settings = settings.as_object().ok_or(BAD)?;
            let settings = settings
                .iter()
                .map(|(key, value)| (key.clone(), (!value.is_null()).then(|| value.clone())))
                .collect();
            Ok((plugin_id.clone(), settings))
        })
        .collect()
}

fn parse_mcp_toggles_patch(
    body: &serde_json::Value,
) -> Result<BTreeMap<String, Option<bool>>, (&'static str, &'static str)> {
    const BAD: (&str, &str) = (
        "bad_field",
        "overrides.mcp_toggles must map server keys to a boolean or null",
    );
    let Some(toggles) = body.get("mcp_toggles") else {
        return Ok(BTreeMap::new());
    };
    toggles
        .as_object()
        .ok_or(BAD)?
        .iter()
        .map(|(key, value)| match value {
            serde_json::Value::Null => Ok((key.clone(), None)),
            serde_json::Value::Bool(enabled) => Ok((key.clone(), Some(*enabled))),
            _ => Err(BAD),
        })
        .collect()
}

const PROJECT_OVERRIDES_ELEVATION: &str =
    "per-project plugin settings, MCP access and MCP toggles need a recent passphrase";

/// Per-project plugin values and MCP toggles act like the machine-wide ones, so any set or clear
/// needs the same elevation. So does anything that would drop, reveal or shadow stored values:
/// removing an entry, or one overriding another at its path.
fn elevation_required() -> axum::response::Response {
    tracing::warn!(target: "http.api.projects", reason = "elevation_required", "rejected project override write");
    api_error_with_code_header(
        crate::daemon::ApiErrorCode::ElevationRequired,
        PROJECT_OVERRIDES_ELEVATION,
    )
}

/// Reject any value for a setting its plugin does not declare `per_project`, or that
/// fails the same validation a global write gets. Clears (`None`) are always allowed.
fn validate_plugin_settings(patch: &PluginSettingsPatch) -> Result<(), String> {
    let registry = crate::plugin::registry();
    for (plugin_id, settings) in patch {
        let plugin = registry.get(plugin_id).filter(|p| p.active());
        for (key, value) in settings {
            let Some(value) = value else { continue };
            let decl = plugin.and_then(|p| p.manifest.settings.iter().find(|s| &s.key == key));
            validate_project_plugin_setting(plugin_id, key, decl, value)?;
        }
    }
    Ok(())
}

/// Tell each plugin's worker which per-project keys changed in effect at the path.
async fn emit_effective_changes(state: &AppState, change: &projects::EffectiveChange) {
    let Some(host) = &state.plugin_host else {
        return;
    };
    host.emit_settings_changed(&change.changed_keys(), Some(&change.path))
        .await;
}

fn parse_overrides_patch(
    body: &serde_json::Value,
) -> Result<OverridesPatch, (&'static str, &'static str)> {
    let worktree_enabled = match body.get("worktree_enabled") {
        None => None,
        Some(serde_json::Value::Null) => Some(None),
        Some(serde_json::Value::Bool(value)) => Some(Some(*value)),
        Some(_) => {
            return Err((
                "bad_field",
                "overrides.worktree_enabled must be a boolean or null",
            ));
        }
    };
    let smart_rename = match body.get("smart_rename") {
        None => None,
        Some(serde_json::Value::Null) => Some(None),
        Some(serde_json::Value::Bool(value)) => Some(Some(*value)),
        Some(_) => {
            return Err((
                "bad_field",
                "overrides.smart_rename must be a boolean or null",
            ));
        }
    };
    let sandbox_enabled = match body.get("sandbox_enabled") {
        None => None,
        Some(serde_json::Value::Null) => Some(None),
        Some(serde_json::Value::Bool(b)) => Some(Some(*b)),
        Some(_) => {
            return Err((
                "bad_field",
                "overrides.sandbox_enabled must be a boolean or null",
            ))
        }
    };
    let default_tool = match body.get("default_tool") {
        None => None,
        Some(serde_json::Value::Null) => Some(None),
        Some(serde_json::Value::String(tool)) => {
            Some(projects::normalize_default_tool(Some(tool.clone())))
        }
        Some(_) => {
            return Err((
                "bad_field",
                "overrides.default_tool must be a string or null",
            ))
        }
    };
    let mcp_access = match body.get("mcp_access") {
        None => None,
        Some(serde_json::Value::Null) => Some(aoe_daemon_client::McpAccess::Inherit),
        Some(value) => match serde_json::from_value(value.clone()) {
            Ok(access) => Some(access),
            Err(_) => {
                return Err((
                    "bad_field",
                    "overrides.mcp_access must be inherit, tree, profile, full or null",
                ))
            }
        },
    };
    Ok(OverridesPatch {
        worktree_enabled,
        smart_rename,
        sandbox_enabled,
        default_tool,
        mcp_access,
        plugin_settings: parse_plugin_settings_patch(body)?,
        mcp_toggles: parse_mcp_toggles_patch(body)?,
    })
}

fn parse_project_patch(
    mut body: serde_json::Value,
) -> Result<ProjectPatch, (&'static str, &'static str)> {
    let base_branch = match body
        .get_mut("default_base_branch")
        .map(serde_json::Value::take)
    {
        None => None,
        Some(serde_json::Value::Null) => Some(None),
        Some(serde_json::Value::String(value)) => Some(Some(value)),
        Some(_) => return Err(("bad_field", "default_base_branch must be a string or null")),
    };
    let pinned = match body.get("pinned") {
        None => None,
        Some(serde_json::Value::Bool(value)) => Some(*value),
        Some(_) => return Err(("bad_field", "pinned must be a boolean")),
    };
    let overrides = match body.get("overrides") {
        None => OverridesPatch::default(),
        Some(value @ serde_json::Value::Object(_)) => parse_overrides_patch(value)?,
        Some(_) => return Err(("bad_field", "overrides must be an object")),
    };
    if base_branch.is_none() && pinned.is_none() && overrides.is_empty() {
        return Err((
            "no_fields",
            "provide at least one of: default_base_branch, pinned, overrides",
        ));
    }
    Ok(ProjectPatch {
        base_branch,
        pinned,
        worktree_enabled: overrides.worktree_enabled,
        smart_rename: overrides.smart_rename,
        sandbox_enabled: overrides.sandbox_enabled,
        default_tool: overrides.default_tool,
        mcp_access: overrides.mcp_access,
        plugin_settings: overrides.plugin_settings,
        mcp_toggles: overrides.mcp_toggles,
    })
}

fn resolve_project_tool(
    tool: &str,
    profile: &str,
    project_path: &std::path::Path,
) -> Result<String, String> {
    if super::sessions::session_tool_identity(tool, profile, project_path).is_some() {
        return Ok(tool.to_string());
    }
    if let Some(name) = crate::agents::canonical_agent_name(tool) {
        return Ok(name.to_string());
    }
    let config =
        crate::session::config::repo_config::resolve_config_with_repo(profile, project_path)
            .map_err(|error| {
                crate::logging::redact(&format!(
                    "Can't check tool '{tool}': the configuration did not load: {error:#}"
                ))
            })?;
    let custom_agents = config
        .session
        .custom_agents
        .iter()
        .filter(|(_, command)| !command.trim().is_empty())
        .map(|(name, _)| name.as_str());
    let registry = crate::plugin::registry();
    crate::plugin::agent_integration::resolve_declared_tool(&registry, tool, custom_agents.clone())
        .map_err(|held| {
            held.unwrap_or_else(|| {
                super::sessions::unknown_agent_message(
                    &format!("Unknown tool: {tool}"),
                    custom_agents,
                )
            })
        })
}

#[tracing::instrument(target = "http.api.projects", skip_all)]
pub async fn update_project(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    Query(query): Query<ProjectQuery>,
    session: Option<axum::Extension<AuthenticatedBrowserSession>>,
    loopback: Option<axum::Extension<Principal>>,
    body: Result<Json<serde_json::Value>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if let Some(response) = super::cityhall_block(&state) {
        return response;
    }
    if state.read_only {
        return super::read_only_response();
    }
    let Json(body) = match body {
        Ok(body) => body,
        Err(rejection) => return rejection.into_response(),
    };
    let scope = match write_scope(query.scope.as_deref()) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let patch = match parse_project_patch(body) {
        Ok(patch) => patch,
        Err((code, message)) => return project_error(StatusCode::BAD_REQUEST, code, message),
    };
    if let Some(response) = invalid_mcp_toggle_keys(patch.mcp_toggles.keys()) {
        return response;
    }
    if (patch.mcp_access.is_some()
        || !patch.plugin_settings.values().all(BTreeMap::is_empty)
        || !patch.mcp_toggles.is_empty())
        && !handler_elevated(
            &state,
            session.as_deref(),
            authorize(loopback.as_deref(), Capability::SkipElevation),
        )
        .await
    {
        return elevation_required();
    }
    if let Err(message) = validate_plugin_settings(&patch.plugin_settings) {
        return project_error(StatusCode::BAD_REQUEST, "bad_plugin_setting", &message);
    }
    let anchored_path = query.path;
    commit_project(
        state,
        scope,
        query.profile,
        StatusCode::OK,
        move |profile, scope, validation_profile| {
            projects::update_guarded(
                profile,
                scope,
                &name,
                anchored_path.as_deref(),
                patch,
                |entry, patch| {
                    if let Some(Some(tool)) = &patch.default_tool {
                        if entry.overrides.default_tool.as_deref() != Some(tool.as_str()) {
                            let resolved = resolve_project_tool(
                                tool,
                                validation_profile,
                                std::path::Path::new(&entry.path),
                            )
                            .map_err(RegistryError::Invalid)?;
                            patch.default_tool = Some(Some(resolved));
                        }
                    }
                    Ok(())
                },
            )
            .map(|commit| commit.map_result(ProjectChange::Current))
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::{
        create_project, parse_project_patch, projects, update_project, AppState, Arc,
        CreateProjectBody, Json, Path, ProjectQuery, ProjectScope, Query, Response, State,
        StatusCode,
    };
    use crate::session::ProjectOverrides;
    use serde_json::json;

    #[tokio::test]
    #[serial_test::serial]
    async fn plugin_setting_and_mcp_toggle_writes_need_elevation_but_other_overrides_do_not() {
        use super::*;
        let home = tempfile::TempDir::new().unwrap();
        let _home = crate::session::test_support::isolate_home(home.path());
        crate::server::test_support::seed_instances_on_disk_for_test("test", Vec::new());
        let repo = home.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        projects::add(
            "test",
            ProjectScope::Global,
            Project::new("demo", repo.to_string_lossy(), ProjectScope::Global),
            false,
        )
        .unwrap();
        let state =
            crate::server::test_support::build_test_app_state_configured(Vec::new(), |state| {
                state.login_manager = Arc::new(crate::server::login::LoginManager::new(Some("pw")));
            });
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let session = state
            .login_manager
            .create_session(b"bind", "127.0.0.1", "t")
            .await;
        let patch = |body: serde_json::Value| {
            let state = state.clone();
            let session = session.clone();
            async move {
                let resp = update_project(
                    State(state),
                    Path("demo".to_string()),
                    Query(ProjectQuery {
                        scope: Some("global".into()),
                        profile: Some("test".into()),
                        path: None,
                    }),
                    Some(axum::Extension(AuthenticatedBrowserSession(session))),
                    None,
                    Ok(Json(body)),
                )
                .await
                .into_response();
                let status = resp.status();
                let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                    .await
                    .unwrap();
                let error = serde_json::from_slice::<serde_json::Value>(&bytes)
                    .ok()
                    .and_then(|v| v["error"].as_str().map(str::to_owned));
                (status, error)
            }
        };
        let plugin = json!({"overrides": {"plugin_settings": {"acme.kit": {"depth": 1}}}});
        let clear = json!({"overrides": {"plugin_settings": {"acme.kit": {"depth": null}}}});

        for body in [plugin.clone(), clear] {
            let (status, error) = patch(body).await;
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert_eq!(error.as_deref(), Some("elevation_required"));
        }
        let (status, _) = patch(json!({"overrides": {"smart_rename": true}})).await;
        assert_eq!(status, StatusCode::OK, "other overrides stay non-elevated");
        let toggle = json!({"overrides": {"mcp_toggles": {"docs": true}}});
        let (status, error) = patch(toggle.clone()).await;
        assert_eq!(
            (status, error.as_deref()),
            (StatusCode::FORBIDDEN, Some("elevation_required"))
        );
        let (status, error) = patch(json!({"overrides": {"mcp_toggles": {"a\nb": true}}})).await;
        assert_eq!(
            (status, error.as_deref()),
            (StatusCode::BAD_REQUEST, Some("invalid_mcp_toggle_key"))
        );

        state.login_manager.elevate_session(&session).await;
        let (status, _) = patch(toggle).await;
        assert_eq!(status, StatusCode::OK);
        let (status, error) = patch(plugin).await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "past the gate, the unknown plugin fails validation"
        );
        assert_eq!(error.as_deref(), Some("bad_plugin_setting"));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn creating_shadowing_or_removing_a_reach_override_needs_elevation() {
        use super::*;
        let home = tempfile::TempDir::new().unwrap();
        let _home = crate::session::test_support::isolate_home(home.path());
        crate::server::test_support::seed_instances_on_disk_for_test("test", Vec::new());
        let repo = home.path().join("repo");
        let other = home.path().join("other");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        projects::add(
            "test",
            ProjectScope::Global,
            Project::new("demo", repo.to_string_lossy(), ProjectScope::Global).with_overrides(
                aoe_daemon_client::ProjectOverrides {
                    mcp_access: aoe_daemon_client::McpAccess::Tree,
                    ..Default::default()
                },
            ),
            false,
        )
        .unwrap();
        let state =
            crate::server::test_support::build_test_app_state_configured(Vec::new(), |state| {
                state.login_manager = Arc::new(crate::server::login::LoginManager::new(Some("pw")));
            });
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let session = state
            .login_manager
            .create_session(b"bind", "127.0.0.1", "t")
            .await;
        let create = |body: serde_json::Value| {
            let state = state.clone();
            let session = session.clone();
            async move {
                let resp = create_project(
                    State(state),
                    Some(axum::Extension(AuthenticatedBrowserSession(session))),
                    None,
                    Ok(Json(serde_json::from_value(body).unwrap())),
                )
                .await;
                let status = resp.status();
                let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                    .await
                    .unwrap();
                let error = serde_json::from_slice::<serde_json::Value>(&bytes)
                    .ok()
                    .and_then(|v| v["error"].as_str().map(str::to_owned));
                (status, error)
            }
        };
        let remove = |name: &'static str| {
            let state = state.clone();
            let session = session.clone();
            async move {
                let resp = delete_project(
                    State(state),
                    Path(name.to_string()),
                    Query(ProjectQuery {
                        scope: Some("global".into()),
                        profile: Some("test".into()),
                        path: None,
                    }),
                    Some(axum::Extension(AuthenticatedBrowserSession(session))),
                    None,
                )
                .await;
                resp.status()
            }
        };
        let body = |path: &std::path::Path, scope: &str, overrides: serde_json::Value| {
            json!({
                "path": path.to_string_lossy(),
                "scope": scope,
                "profile": "test",
                "allow_override": true,
                "overrides": overrides,
            })
        };

        let (status, error) = create(body(&other, "global", json!({"mcp_access": "full"}))).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(error.as_deref(), Some("elevation_required"));
        let (status, error) = create(body(&repo, "profile", json!({}))).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "shadows a stored reach");
        assert_eq!(error.as_deref(), Some("elevation_required"));
        assert_eq!(remove("demo").await, StatusCode::FORBIDDEN);

        let (status, _) = create(body(&other, "global", json!({}))).await;
        assert_eq!(status, StatusCode::CREATED, "no reach set: no elevation");

        state.login_manager.elevate_session(&session).await;
        assert_eq!(remove("demo").await, StatusCode::OK);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn dropping_or_shadowing_stored_plugin_settings_needs_elevation() {
        use super::*;
        let home = tempfile::TempDir::new().unwrap();
        let _home = crate::session::test_support::isolate_home(home.path());
        crate::server::test_support::seed_instances_on_disk_for_test("test", Vec::new());
        let repo = home.path().join("repo");
        let plain = home.path().join("plain");
        let toggled = home.path().join("toggled");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&plain).unwrap();
        std::fs::create_dir_all(&toggled).unwrap();
        for (name, path) in [("demo", &repo), ("plain", &plain), ("toggled", &toggled)] {
            projects::add(
                "test",
                ProjectScope::Global,
                Project::new(name, path.to_string_lossy(), ProjectScope::Global),
                false,
            )
            .unwrap();
        }
        projects::update_overrides("test", ProjectScope::Global, "demo", |ov| {
            ov.set_plugin_setting("acme.kit", "depth", Some(json!(1)))
        })
        .unwrap();
        projects::update_overrides("test", ProjectScope::Global, "toggled", |ov| {
            ov.mcp_toggles = [("docs".to_string(), false)].into();
        })
        .unwrap();
        let state =
            crate::server::test_support::build_test_app_state_configured(Vec::new(), |state| {
                state.login_manager = Arc::new(crate::server::login::LoginManager::new(Some("pw")));
            });
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let session = state
            .login_manager
            .create_session(b"bind", "127.0.0.1", "t")
            .await;
        let ext = || {
            Some(axum::Extension(AuthenticatedBrowserSession(
                session.clone(),
            )))
        };
        let delete = |name: &str| {
            delete_project(
                State(state.clone()),
                Path(name.to_string()),
                Query(ProjectQuery {
                    scope: Some("global".into()),
                    profile: Some("test".into()),
                    path: None,
                }),
                ext(),
                None,
            )
        };
        let shadow = |path: &std::path::Path| {
            create_project(
                State(state.clone()),
                ext(),
                None,
                Ok(Json(CreateProjectBody {
                    path: path.to_string_lossy().to_string(),
                    name: Some("shadow".into()),
                    profile: "test".into(),
                    scope: ProjectScope::Profile,
                    allow_override: true,
                    default_base_branch: None,
                    pinned: false,
                    overrides: ProjectOverrides::default(),
                })),
            )
        };

        let status = |resp: axum::response::Response| resp.status();
        assert_eq!(
            status(delete("demo").await.into_response()),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            status(shadow(&repo).await.into_response()),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            status(shadow(&toggled).await.into_response()),
            StatusCode::FORBIDDEN,
            "an empty profile entry would hide the stored MCP toggles"
        );
        assert_eq!(
            status(delete("toggled").await.into_response()),
            StatusCode::FORBIDDEN,
            "deleting drops the stored MCP toggles"
        );
        assert_eq!(
            projects::find_by_canonical_path("test", &toggled)
                .unwrap()
                .overrides
                .mcp_toggles,
            [("docs".to_string(), false)].into()
        );
        assert_eq!(
            status(delete("plain").await.into_response()),
            StatusCode::OK,
            "an entry without plugin settings stays non-elevated"
        );
        assert_eq!(
            status(shadow(&plain).await.into_response()),
            StatusCode::CREATED
        );

        state.login_manager.elevate_session(&session).await;
        assert_eq!(status(delete("demo").await.into_response()), StatusCode::OK);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn removing_an_empty_shadow_needs_elevation_when_it_reveals_values() {
        use super::*;
        let home = tempfile::TempDir::new().unwrap();
        let _home = crate::session::test_support::isolate_home(home.path());
        crate::server::test_support::seed_instances_on_disk_for_test("test", Vec::new());
        let repo = home.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        projects::add(
            "test",
            ProjectScope::Global,
            Project::new("base", repo.to_string_lossy(), ProjectScope::Global),
            false,
        )
        .unwrap();
        projects::update_overrides("test", ProjectScope::Global, "base", |ov| {
            ov.set_plugin_setting("acme.kit", "depth", Some(json!(7)))
        })
        .unwrap();
        projects::add(
            "test",
            ProjectScope::Profile,
            Project::new("shadow", repo.to_string_lossy(), ProjectScope::Profile),
            true,
        )
        .unwrap();
        let state =
            crate::server::test_support::build_test_app_state_configured(Vec::new(), |state| {
                state.login_manager = Arc::new(crate::server::login::LoginManager::new(Some("pw")));
            });
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let session = state
            .login_manager
            .create_session(b"bind", "127.0.0.1", "t")
            .await;
        let delete_shadow = || {
            delete_project(
                State(state.clone()),
                Path("shadow".to_string()),
                Query(ProjectQuery {
                    scope: Some("profile".into()),
                    profile: Some("test".into()),
                    path: None,
                }),
                Some(axum::Extension(AuthenticatedBrowserSession(
                    session.clone(),
                ))),
                None,
            )
        };

        assert_eq!(
            delete_shadow().await.into_response().status(),
            StatusCode::FORBIDDEN,
            "the global entry's values would become effective again"
        );
        state.login_manager.elevate_session(&session).await;
        assert_eq!(
            delete_shadow().await.into_response().status(),
            StatusCode::OK
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn create_drops_null_plugin_values_so_the_project_inherits() {
        use super::*;
        use crate::session::config::settings_schema::resolve_plugin_setting;
        let home = tempfile::TempDir::new().unwrap();
        let _home = crate::session::test_support::isolate_home(home.path());
        crate::server::test_support::seed_instances_on_disk_for_test("test", Vec::new());
        let repo = home.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let state =
            crate::server::test_support::build_test_app_state_configured(Vec::new(), |state| {
                state.login_manager = Arc::new(crate::server::login::LoginManager::new(Some("pw")));
            });
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let session = state
            .login_manager
            .create_session(b"bind", "127.0.0.1", "t")
            .await;
        let body: CreateProjectBody = serde_json::from_value(json!({
            "path": repo.to_string_lossy(),
            "profile": "test",
            "scope": "profile",
            "overrides": { "plugin_settings": { "acme.kit": { "verbose": null } } },
        }))
        .unwrap();

        let resp = create_project(
            State(state),
            Some(axum::Extension(AuthenticatedBrowserSession(session))),
            None,
            Ok(Json(body)),
        )
        .await
        .into_response();
        assert_eq!(
            resp.status(),
            StatusCode::CREATED,
            "a null is no write, so no elevation"
        );

        let stored = projects::find_by_canonical_path("test", &repo).expect("registered");
        assert!(stored.overrides.plugin_settings.is_empty());
        let decl = aoe_plugin_api::SettingContribution {
            per_project: true,
            ..serde_json::from_value(json!({"key": "verbose", "type": "bool"})).unwrap()
        };
        let resolved = resolve_plugin_setting(
            "acme.kit",
            "verbose",
            Some(&decl),
            Some(&stored),
            Some(json!(true)),
        );
        assert_eq!(
            resolved.map(|(value, source)| (value, source.as_str())),
            Some((json!(true), "global"))
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn create_and_delete_refuse_to_guess_when_a_registry_is_unreadable() {
        use super::*;
        let home = tempfile::TempDir::new().unwrap();
        let _home = crate::session::test_support::isolate_home(home.path());
        crate::server::test_support::seed_instances_on_disk_for_test("test", Vec::new());
        let repo = home.path().join("repo");
        let other = home.path().join("other");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        projects::add(
            "test",
            ProjectScope::Profile,
            Project::new("p", repo.to_string_lossy(), ProjectScope::Profile),
            false,
        )
        .unwrap();
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        // The global registry is the unreadable one; the writes below only touch the profile one.
        std::fs::write(
            crate::session::get_app_dir().unwrap().join("projects.json"),
            "{ not json",
        )
        .unwrap();

        let resp = delete_project(
            State(state.clone()),
            Path("p".to_string()),
            Query(ProjectQuery {
                scope: Some("profile".into()),
                profile: Some("test".into()),
                path: None,
            }),
            None,
            None,
        )
        .await
        .into_response();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(matches!(
            *state.canonical_health.read().await,
            RuntimeHealth::Degraded { .. }
        ));
        let resp = create_project(
            State(state.clone()),
            None,
            None,
            Ok(Json(CreateProjectBody {
                path: other.to_string_lossy().to_string(),
                name: None,
                profile: "test".into(),
                scope: ProjectScope::Profile,
                allow_override: false,
                default_base_branch: None,
                pinned: false,
                overrides: ProjectOverrides::default(),
            })),
        )
        .await
        .into_response();
        assert_eq!(
            resp.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "native mutations stay closed after the registry failure"
        );

        let names: Vec<String> = projects::load_profile("test")
            .unwrap()
            .into_iter()
            .map(|p| p.name)
            .collect();
        assert_eq!(names, ["p"], "neither write went through");
    }

    #[test]
    fn project_patch_parses_plugin_settings_and_mcp_toggles() {
        let parsed = parse_project_patch(json!({
            "overrides": { "plugin_settings": { "acme.kit": { "depth": 3, "gone": null } } }
        }))
        .unwrap();
        let settings = &parsed.plugin_settings["acme.kit"];
        assert_eq!(settings["depth"], Some(json!(3)));
        assert_eq!(settings["gone"], None);

        let parsed = parse_project_patch(json!({
            "overrides": { "mcp_toggles": { "docs": false, "gone": null } }
        }))
        .unwrap();
        assert_eq!(
            parsed.mcp_toggles,
            [
                ("docs".to_string(), Some(false)),
                ("gone".to_string(), None)
            ]
            .into()
        );

        for bad in [
            json!({"overrides": {"plugin_settings": []}}),
            json!({"overrides": {"plugin_settings": {"acme.kit": 1}}}),
            json!({"overrides": {"mcp_toggles": []}}),
            json!({"overrides": {"mcp_toggles": {"docs": "off"}}}),
        ] {
            assert_eq!(
                parse_project_patch(bad.clone()).unwrap_err().0,
                "bad_field",
                "{bad}"
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn shared_registry_commit_reflects_every_scope() -> anyhow::Result<()> {
        use crate::session::{projects, Project, ProjectScope, Storage};
        use axum::{body::Body, http::Request, routing::patch, Router};
        use tower::ServiceExt;

        let temp = tempfile::tempdir()?;
        let _guard = crate::session::test_support::isolate_app_dir_at(temp.path());
        let state = crate::server::test_support::build_test_app_state(Vec::new());

        projects::add(
            "alpha",
            ProjectScope::Global,
            Project::new(
                "shared",
                temp.path().to_string_lossy(),
                ProjectScope::Global,
            ),
            false,
        )?;
        for profile in ["alpha", "beta"] {
            Storage::new(profile, state.file_watch.clone())?;
            std::os::unix::fs::symlink(
                crate::session::get_app_dir()?.join("projects.json"),
                crate::session::get_profile_dir_path(profile)?.join("projects.json"),
            )?;
        }
        *state.canonical_metadata.write().await =
            crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
        state.runtime.publish(&state).await?;
        let router = Router::new()
            .route(
                "/api/projects/{name}",
                patch(super::update_project).delete(super::delete_project),
            )
            .with_state(state.clone());
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/api/projects/shared?scope=profile&profile=alpha")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"pinned":true}"#))?,
            )
            .await?;
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let snapshot = state.runtime.snapshot(&state).await?;
        assert!(snapshot.value.contents.global_projects[0].pinned);
        for name in ["alpha", "beta"] {
            let profile = snapshot
                .value
                .contents
                .profiles
                .iter()
                .find(|p| p.name == name)
                .unwrap();
            assert!(profile.projects[0].pinned);
            assert_eq!(profile.projects[0].scope, ProjectScope::Profile);
        }
        let response = router
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/api/projects/shared?scope=global")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let snapshot = state.runtime.snapshot(&state).await?;
        assert!(snapshot.value.contents.global_projects.is_empty());
        for name in ["alpha", "beta"] {
            assert!(snapshot
                .value
                .contents
                .profiles
                .iter()
                .find(|p| p.name == name)
                .unwrap()
                .projects
                .is_empty());
        }
        Ok(())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn project_commit_publishes_its_complete_explicit_scope() -> anyhow::Result<()> {
        use crate::session::projects;
        use crate::session::{Project, ProjectScope, Storage};
        use axum::{
            body::Body,
            http::Request,
            routing::{get, patch},
            Router,
        };
        use tower::ServiceExt;
        let temp = tempfile::tempdir()?;
        let _guard = crate::session::test_support::isolate_app_dir_at(temp.path());
        let state = crate::server::test_support::build_test_app_state(Vec::new());

        for profile in ["alpha", "beta"] {
            Storage::new(profile, state.file_watch.clone())?;
            let path = temp.path().join(profile);
            std::fs::create_dir_all(&path)?;
            projects::add(
                profile,
                ProjectScope::Profile,
                Project::new("target", path.to_string_lossy(), ProjectScope::Profile),
                false,
            )?;
        }
        *state.canonical_metadata.write().await =
            crate::server::reload::load_all_profiles(&state.file_watch)?.metadata;
        state.runtime.publish(&state).await?;
        projects::add(
            "beta",
            ProjectScope::Profile,
            Project::new(
                "peer",
                temp.path().join("peer").to_string_lossy(),
                ProjectScope::Profile,
            ),
            false,
        )?;
        let router = Router::new()
            .route("/api/projects", get(super::list_projects))
            .route("/api/projects/{name}", patch(super::update_project))
            .with_state(state.clone());
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/api/projects/target?scope=profile&profile=beta")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&projects::ProjectPatch {
                        base_branch: Some(Some(" release ".into())),
                        pinned: Some(true),
                        worktree_enabled: Some(Some(true)),
                        smart_rename: Some(Some(false)),
                        sandbox_enabled: Some(Some(true)),
                        default_tool: Some(Some("codex".into())),
                        mcp_access: None,
                        plugin_settings: std::collections::BTreeMap::new(),
                        mcp_toggles: std::collections::BTreeMap::new(),
                    })?))?,
            )
            .await?;
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        assert!(
            !projects::load_profile("alpha")?[0].pinned,
            "explicit profile mutated the default profile"
        );
        let published = state.runtime.snapshot(&state).await?;
        assert_eq!(
            response.headers()[crate::daemon::RUNTIME_EPOCH_HEADER].to_str()?,
            published.value.cursor.epoch
        );
        assert_eq!(
            response.headers()[crate::daemon::RUNTIME_REVISION_HEADER]
                .to_str()?
                .parse::<u64>()?,
            published.value.cursor.revision
        );
        let profile = published
            .value
            .contents
            .profiles
            .iter()
            .find(|profile| profile.name == "beta")
            .unwrap();
        assert_eq!(
            profile
                .projects
                .iter()
                .map(|project| project.name.as_str())
                .collect::<Vec<_>>(),
            ["target", "peer"]
        );
        assert!(profile.projects[0].pinned);
        assert_eq!(
            profile.projects[0].default_base_branch.as_deref(),
            Some("release")
        );
        assert_eq!(profile.projects[0].overrides.worktree_enabled, Some(true));
        assert_eq!(profile.projects[0].overrides.smart_rename, Some(false));
        assert_eq!(profile.projects[0].overrides.sandbox_enabled, Some(true));
        assert_eq!(
            profile.projects[0].overrides.default_tool.as_deref(),
            Some("codex")
        );
        projects::add(
            "beta",
            ProjectScope::Profile,
            Project::new(
                "late",
                temp.path().join("late").to_string_lossy(),
                ProjectScope::Profile,
            ),
            false,
        )?;
        let listed = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/projects?scope=profile&profile=beta")
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(listed.status(), axum::http::StatusCode::OK);
        let bytes = axum::body::to_bytes(listed.into_body(), 16 * 1024 * 1024).await?;
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&bytes)?,
            serde_json::to_value(&profile.projects)?
        );
        for (patch, expected_base, expected_smart_rename, expected_sandbox, expected_tool) in [
            (
                projects::ProjectPatch {
                    pinned: Some(false),
                    ..Default::default()
                },
                Some("release"),
                Some(false),
                Some(true),
                Some("codex"),
            ),
            (
                projects::ProjectPatch {
                    base_branch: Some(None),
                    ..Default::default()
                },
                None,
                Some(false),
                Some(true),
                Some("codex"),
            ),
            (
                projects::ProjectPatch {
                    smart_rename: Some(None),
                    ..Default::default()
                },
                None,
                None,
                Some(true),
                Some("codex"),
            ),
            (
                projects::ProjectPatch {
                    sandbox_enabled: Some(Some(false)),
                    ..Default::default()
                },
                None,
                None,
                Some(false),
                Some("codex"),
            ),
            (
                projects::ProjectPatch {
                    sandbox_enabled: Some(None),
                    ..Default::default()
                },
                None,
                None,
                None,
                Some("codex"),
            ),
            (
                projects::ProjectPatch {
                    default_tool: Some(Some(" opencode ".into())),
                    ..Default::default()
                },
                None,
                None,
                None,
                Some("opencode"),
            ),
            (
                projects::ProjectPatch {
                    default_tool: Some(None),
                    ..Default::default()
                },
                None,
                None,
                None,
                None,
            ),
        ] {
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method("PATCH")
                        .uri("/api/projects/target?scope=profile&profile=beta")
                        .header("content-type", "application/json")
                        .body(Body::from(serde_json::to_vec(&patch)?))?,
                )
                .await?;
            assert_eq!(response.status(), axum::http::StatusCode::OK);
            let receipt_epoch = response.headers()[crate::daemon::RUNTIME_EPOCH_HEADER]
                .to_str()?
                .to_owned();
            let receipt_revision = response.headers()[crate::daemon::RUNTIME_REVISION_HEADER]
                .to_str()?
                .parse::<u64>()?;
            let bytes = axum::body::to_bytes(response.into_body(), 16 * 1024 * 1024).await?;
            let project: crate::daemon::ProjectResponse = serde_json::from_slice(&bytes)?;
            assert!(!project.pinned);
            assert_eq!(project.default_base_branch.as_deref(), expected_base);
            assert_eq!(project.overrides.worktree_enabled, Some(true));
            assert_eq!(project.overrides.smart_rename, expected_smart_rename);
            assert_eq!(project.overrides.sandbox_enabled, expected_sandbox);
            assert_eq!(project.overrides.default_tool.as_deref(), expected_tool);
            let persisted = projects::load_profile("beta")?;
            assert_eq!(persisted[0].overrides, project.overrides);
            let snapshot = state.runtime.snapshot(&state).await?;
            assert_eq!(receipt_epoch, snapshot.value.cursor.epoch);
            assert_eq!(receipt_revision, snapshot.value.cursor.revision);
            assert_eq!(
                projects::load_profile("alpha")?[0].overrides,
                crate::session::ProjectOverrides::default()
            );
            assert_eq!(
                persisted
                    .iter()
                    .map(|p| p.name.as_str())
                    .collect::<Vec<_>>(),
                ["target", "peer", "late"]
            );
            assert!(persisted[1..]
                .iter()
                .all(|p| !p.pinned && p.default_base_branch.is_none() && p.overrides.is_empty()));
            let profile = snapshot
                .value
                .contents
                .profiles
                .iter()
                .find(|p| p.name == "beta")
                .unwrap();
            assert_eq!(profile.projects[0].overrides, project.overrides);
        }
        let before = projects::load_profile("beta")?;
        for body in [
            r#"{"default_base_branch":"trunk","pinned":"false"}"#,
            r#"{"overrides":{"worktree_enabled":"yes"}}"#,
            r#"{"default_base_branch":"trunk","overrides":{"sandbox_enabled":1}}"#,
            r#"{"overrides":"nope"}"#,
            "{}",
        ] {
            let rejected = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method("PATCH")
                        .uri("/api/projects/target?scope=profile&profile=beta")
                        .header("content-type", "application/json")
                        .body(Body::from(body))?,
                )
                .await?;
            assert_eq!(rejected.status(), axum::http::StatusCode::BAD_REQUEST);
            assert_eq!(
                serde_json::to_value(projects::load_profile("beta")?)?,
                serde_json::to_value(&before)?
            );
        }

        for (uri, status) in [
            (
                "/api/projects/target?scope=profile",
                axum::http::StatusCode::BAD_REQUEST,
            ),
            (
                "/api/projects/target?scope=profile&profile=missing",
                axum::http::StatusCode::NOT_FOUND,
            ),
        ] {
            let rejected = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method("PATCH")
                        .uri(uri)
                        .header("content-type", "application/json")
                        .body(Body::from(r#"{"pinned":false}"#))?,
                )
                .await?;
            assert_eq!(rejected.status(), status);
        }
        assert!(!crate::session::get_profile_dir_path("missing")?.exists());
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn resolve_project_tool_accepts_known_agents_by_their_name_and_refuses_the_rest() {
        let home = tempfile::tempdir().unwrap();
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("HOME", home.path()),
            ("XDG_CONFIG_HOME", home.path()),
            ("USERPROFILE", home.path()),
        ]);
        let _featured = crate::session::test_support::EnvGuard::unset(&["AOE_FEATURED_INDEX_PATH"]);
        let repo = home.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let manifest = r#"id = "acme.project-tool"
name = "Project tool"
version = "1.0.0"
api_version = 21
capabilities = ["session.integration"]
[[agent_integrations]]
tool = "plugin-helper"
command = "true"
provider_versions = ["^18"]
[agent_integrations.launch]
aliases = ["helper-alias"]
"#;
        let dir = crate::plugin::plugins_dir()
            .unwrap()
            .join("acme.project-tool");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("aoe-plugin.toml"), manifest).unwrap();
        crate::session::update_config(|config| {
            for (name, command) in [
                ("my-agent", "true"),
                ("github-copilot", "true"),
                ("blank-agent", "  "),
            ] {
                config
                    .session
                    .custom_agents
                    .insert(name.into(), command.into());
            }
            config.plugins.insert(
                "acme.project-tool".into(),
                crate::session::PluginConfig {
                    grant: Some(crate::session::CapabilityGrant {
                        manifest_hash: aoe_plugin_api::PluginManifest::hash_bytes(
                            manifest.as_bytes(),
                        ),
                        capabilities: vec!["session.integration".into()],
                        env_policy: None,
                        granted_at: crate::time::Timestamp::now(),
                    }),
                    ..Default::default()
                },
            );
        })
        .unwrap();
        crate::plugin::reload_registry();
        for profile in ["default", "b"] {
            crate::session::create_profile(profile).unwrap();
        }
        crate::session::update_profile_config("b", |config| {
            config.overrides.insert(
                "session".into(),
                json!({ "custom_agents": { "b-agent": "true" } }),
            );
            Ok(())
        })
        .unwrap();

        for (tool, profile, resolved) in [
            ("claude", "default", "claude"),
            ("my-agent", "default", "my-agent"),
            ("plugin-helper", "default", "plugin-helper"),
            ("helper-alias", "default", "plugin-helper"),
            ("Plugin-Helper", "default", "plugin-helper"),
            ("open-code", "default", "opencode"),
            ("Claude", "default", "claude"),
            ("github-copilot", "default", "github-copilot"),
            ("b-agent", "b", "b-agent"),
            ("aoe-agent", "default", "aoe-agent"),
        ] {
            assert_eq!(
                super::resolve_project_tool(tool, profile, &repo),
                Ok(resolved.to_string()),
                "{tool} against {profile}"
            );
        }
        for (tool, profile) in [
            ("nope", "default"),
            ("my-claude", "default"),
            ("blank-agent", "default"),
            ("b-agent", "default"),
        ] {
            let message = super::resolve_project_tool(tool, profile, &repo)
                .expect_err(&format!("{tool} against {profile} must be refused"));
            assert!(
                message.starts_with(&format!("Unknown tool: {tool}\n")),
                "{message}"
            );
            let (_, listed) = message
                .split_once("Supported built-in and configured custom agents: ")
                .unwrap_or_else(|| panic!("no agent list in: {message}"));
            let listed: Vec<&str> = listed.split(", ").collect();
            assert!(listed.contains(&"claude") && listed.contains(&"my-agent"));
            assert!(!listed.contains(&"blank-agent") && !listed.contains(&"b-agent"));
        }

        let broken = home.path().join("broken");
        std::fs::create_dir_all(broken.join(".agent-of-empires")).unwrap();
        std::fs::write(broken.join(".agent-of-empires/config.toml"), "[session\n").unwrap();
        let message = super::resolve_project_tool("my-agent", "default", &broken).unwrap_err();
        assert!(
            message.starts_with("Can't check tool 'my-agent': the configuration did not load")
                && message.contains("config.toml")
                && !message.contains("Unknown tool"),
            "{message}"
        );
    }

    struct ToolFixture {
        home: tempfile::TempDir,
        state: Arc<AppState>,
        _home: crate::session::test_support::HomeGuard,
    }

    impl ToolFixture {
        async fn new() -> Self {
            let home = tempfile::TempDir::new().unwrap();
            let guard = crate::session::test_support::isolate_home(home.path());
            crate::server::test_support::seed_instances_on_disk_for_test("test", Vec::new());
            crate::session::create_profile("other").unwrap();
            crate::session::set_default_profile("other").unwrap();
            crate::session::update_config(|config| {
                config
                    .session
                    .custom_agents
                    .insert("my-agent".into(), "true".into());
            })
            .unwrap();
            for (profile, agent) in [("test", "test-agent"), ("other", "other-agent")] {
                crate::session::update_profile_config(profile, |config| {
                    config.overrides.insert(
                        "session".into(),
                        json!({ "custom_agents": { agent: "true" } }),
                    );
                    Ok(())
                })
                .unwrap();
            }
            let state =
                crate::server::test_support::build_test_app_state_configured(Vec::new(), |_| {});
            crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
            Self {
                home,
                state,
                _home: guard,
            }
        }

        fn dir(&self, name: &str) -> std::path::PathBuf {
            let path = self.home.path().join(name);
            std::fs::create_dir_all(&path).unwrap();
            path
        }

        fn add(&self, name: &str) -> std::path::PathBuf {
            use crate::session::{Project, ProjectScope};
            let path = self.dir(name);
            projects::add(
                "test",
                ProjectScope::Global,
                Project::new(name, path.to_string_lossy(), ProjectScope::Global),
                false,
            )
            .unwrap();
            path
        }

        fn has(&self, name: &str) -> bool {
            projects::load_global()
                .unwrap()
                .iter()
                .any(|project| project.name == name)
        }

        fn stored_tool(&self, name: &str) -> Option<String> {
            projects::load_global()
                .unwrap()
                .into_iter()
                .find(|project| project.name == name)
                .and_then(|project| project.overrides.default_tool)
        }

        fn set_stored_tool(&self, name: &str, tool: &str) {
            projects::update_overrides("test", ProjectScope::Global, name, |overrides| {
                overrides.default_tool = Some(tool.into());
            })
            .unwrap();
        }

        async fn patch(
            &self,
            name: &str,
            profile: Option<&str>,
            path: Option<&std::path::Path>,
            body: serde_json::Value,
        ) -> (StatusCode, serde_json::Value) {
            let response = update_project(
                State(self.state.clone()),
                Path(name.to_string()),
                Query(ProjectQuery {
                    scope: Some("global".into()),
                    profile: profile.map(str::to_owned),
                    path: path.map(|path| path.to_string_lossy().into_owned()),
                }),
                None,
                None,
                Ok(Json(body)),
            )
            .await;
            read_json(response).await
        }

        async fn post(
            &self,
            name: &str,
            profile: &str,
            tool: serde_json::Value,
        ) -> (StatusCode, serde_json::Value) {
            let body: CreateProjectBody = serde_json::from_value(json!({
                "path": self.dir(name),
                "name": name,
                "profile": profile,
                "scope": "global",
                "overrides": { "default_tool": tool },
            }))
            .unwrap();
            read_json(create_project(State(self.state.clone()), None, None, Ok(Json(body))).await)
                .await
        }
    }

    async fn read_json(response: Response) -> (StatusCode, serde_json::Value) {
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn patch_refuses_an_unknown_default_tool_and_stores_a_known_one_by_its_agent_name() {
        let fx = ToolFixture::new().await;
        fx.add("demo");

        for (tool, status, stored) in [
            ("nope", StatusCode::BAD_REQUEST, None),
            ("open-code", StatusCode::OK, Some("opencode")),
        ] {
            let (code, body) = fx
                .patch(
                    "demo",
                    Some("test"),
                    None,
                    json!({"overrides": {"default_tool": tool}}),
                )
                .await;
            assert_eq!(code, status, "{tool}: {body}");
            if status == StatusCode::BAD_REQUEST {
                assert_eq!(body["error"], "validation_failed", "{tool}");
                assert!(
                    body["message"].as_str().unwrap().contains(tool),
                    "{tool}: {body}"
                );
            }
            assert_eq!(fx.stored_tool("demo").as_deref(), stored, "{tool}");
        }
    }

    /// The hold is the cause only for the agent the name would mean without it.
    #[tokio::test]
    #[serial_test::serial]
    async fn patch_names_the_remote_hold_on_a_dev_plugin_default_tool() {
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let fx = ToolFixture::new().await;
        fx.add("demo");
        crate::session::test_support::install_overlapping_agent_plugins();
        let patch = |tool: &'static str| {
            fx.patch(
                "demo",
                Some("test"),
                None,
                json!({"overrides": {"default_tool": tool}}),
            )
        };
        {
            let _remote = crate::plugin::RemoteExposureGuard::new();
            for (tool, prefix) in [
                (
                    "zzgrok-cli",
                    "zzgrok-cli comes from dev plugin agent-of-empires.zzgrok,",
                ),
                (
                    "zzgrok",
                    "zzgrok-cli comes from dev plugin agent-of-empires.zzgrok,",
                ),
                ("zzshared", "Unknown tool: zzshared\n"),
            ] {
                let (code, body) = patch(tool).await;
                assert_eq!(code, StatusCode::BAD_REQUEST, "{tool}: {body}");
                assert!(
                    body["message"].as_str().unwrap().starts_with(prefix),
                    "{tool}: {body}"
                );
            }
            assert_eq!(fx.stored_tool("demo"), None);
        }
        let (code, body) = patch("zzshared").await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{body}");
        let (code, body) = patch("zzgrok-cli").await;
        assert_eq!(code, StatusCode::OK, "{body}");
        assert_eq!(fx.stored_tool("demo").as_deref(), Some("zzgrok-cli"));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn patch_only_checks_a_default_tool_that_it_sets_to_a_new_value() {
        let fx = ToolFixture::new().await;
        fx.add("demo");
        fx.set_stored_tool("demo", "gone");

        let (code, body) = fx
            .patch(
                "demo",
                Some("test"),
                None,
                json!({"overrides": {"default_tool": "also-gone"}}),
            )
            .await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(fx.stored_tool("demo").as_deref(), Some("gone"));

        for (patch, stored) in [
            (json!({"pinned": true}), Some("gone")),
            (json!({"overrides": {"default_tool": "gone"}}), Some("gone")),
            (json!({"overrides": {"default_tool": null}}), None),
        ] {
            let (code, body) = fx.patch("demo", Some("test"), None, patch.clone()).await;
            assert_eq!(code, StatusCode::OK, "{patch}: {body}");
            assert_eq!(fx.stored_tool("demo").as_deref(), stored, "{patch}");
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn patch_matches_a_name_before_the_anchored_path_and_not_found_wins_over_validation() {
        let fx = ToolFixture::new().await;
        let beta = fx.add("beta");
        fx.add("alpha");

        let (code, body) = fx
            .patch(
                "nobody",
                Some("test"),
                Some(&beta),
                json!({"overrides": {"default_tool": "my-agent"}}),
            )
            .await;
        assert_eq!(code, StatusCode::OK, "the anchored path finds beta: {body}");
        assert_eq!(fx.stored_tool("beta").as_deref(), Some("my-agent"));
        assert_eq!(fx.stored_tool("alpha"), None);

        let (code, body) = fx
            .patch(
                "alpha",
                Some("test"),
                Some(&beta),
                json!({"overrides": {"default_tool": "opencode"}}),
            )
            .await;
        assert_eq!(code, StatusCode::OK, "{body}");
        assert_eq!(fx.stored_tool("alpha").as_deref(), Some("opencode"));
        assert_eq!(fx.stored_tool("beta").as_deref(), Some("my-agent"));

        let ghost = fx.home.path().join("ghost");
        let (code, body) = fx
            .patch(
                "ghost",
                Some("test"),
                Some(&ghost),
                json!({"overrides": {"default_tool": "nope"}}),
            )
            .await;
        assert_eq!(code, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["message"], "No project 'ghost' in global scope");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn post_trims_the_default_tool_and_refuses_an_unknown_one_without_adding_the_project() {
        let fx = ToolFixture::new().await;

        for (name, tool, status, stored) in [
            ("padded", "  claude  ", StatusCode::CREATED, Some("claude")),
            ("blank", "   ", StatusCode::CREATED, None),
            ("alias", "open-code", StatusCode::CREATED, Some("opencode")),
            ("typo", "nope", StatusCode::BAD_REQUEST, None),
        ] {
            let (code, body) = fx.post(name, "test", json!(tool)).await;
            assert_eq!(code, status, "{tool:?}: {body}");
            if status == StatusCode::BAD_REQUEST {
                assert_eq!(body["error"], "validation_failed", "{tool:?}");
                assert!(!fx.has(name), "{tool:?} must add nothing");
            } else {
                assert_eq!(fx.stored_tool(name).as_deref(), stored, "{tool:?}");
            }
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_global_default_tool_is_checked_against_the_default_profile_not_the_served_one() {
        let fx = ToolFixture::new().await;
        fx.add("demo");

        for (profile, tool, status) in [
            (None, "test-agent", StatusCode::BAD_REQUEST),
            (Some("test"), "other-agent", StatusCode::BAD_REQUEST),
            (Some("test"), "test-agent", StatusCode::OK),
            (None, "other-agent", StatusCode::OK),
        ] {
            let (code, body) = fx
                .patch(
                    "demo",
                    profile,
                    None,
                    json!({"overrides": {"default_tool": tool}}),
                )
                .await;
            assert_eq!(code, status, "{tool} against {profile:?}: {body}");
        }

        for (name, tool, status) in [
            ("posted-test", "test-agent", StatusCode::BAD_REQUEST),
            ("posted-other", "other-agent", StatusCode::CREATED),
        ] {
            let (code, body) = fx.post(name, "", json!(tool)).await;
            assert_eq!(code, status, "POST {tool} with no profile: {body}");
            assert_eq!(fx.has(name), status == StatusCode::CREATED, "{tool}");
        }
    }
}
