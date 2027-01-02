use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result};
use axum::{
    extract::{Extension, State},
    http::HeaderMap,
    response::Response,
    Json,
};

use crate::{
    daemon::{
        ApiErrorCode, ApplyMaintenancePlanBody, ImportLaunchSelection, ImportedSessionLaunch,
        SessionImportCandidate, SessionImportOutcome, SessionImportPlan, SessionImportPlanBody,
        TerminalSize,
    },
    plugin::native_data::{import_sessions_snapshot, NativeCall, PluginFailed, Question},
    server::{
        api::{api_error_with_code_header, cityhall_block, read_only_block},
        principal::Principal,
        session_store::NativeSessionStore,
        AppState,
    },
    session::{
        claude_import::scan_sessions_in_checked,
        import::{
            sessions_under_paths, worktree_dir_markers, ImportableList, ImportableSession, Owned,
            MAX_SESSIONS,
        },
        GroupTree, Instance, ResumeIntent, SessionStore,
    },
};

use super::{
    lifecycle::{start_imported_session, ImportLaunchIdentity},
    maintenance::{self, BoundProfile},
};

pub(in crate::server) struct ImportPlan {
    profile: BoundProfile,
    candidates: Vec<ImportableSession>,
    config_dir: PathBuf,
    /// What the plugin was asked for the preview, `None` when aoe scanned.
    asked: Option<Question>,
    structured: bool,
    group: String,
    launch: bool,
    size: Option<TerminalSize>,
}

/// The call to the plugin that owns Claude, and what it listed.
type Provided = Option<(NativeCall, ImportableList)>;

fn question(provided: &Provided) -> Option<Question> {
    provided.as_ref().map(|(call, _)| call.question())
}

/// The plugin that lists the sessions, or its settings, changed at the time this names.
#[derive(Debug, thiserror::Error)]
#[error("The plugin or its settings changed {0}.")]
struct ProviderChanged(&'static str);

async fn provided_sessions(call: NativeCall) -> Result<(NativeCall, ImportableList)> {
    let reply = call.dispatch().await?;
    // Stats every entry.
    tokio::task::spawn_blocking(move || {
        let listed = call.sessions(reply)?;
        Ok((call, listed))
    })
    .await?
}

struct ImportListing {
    namespace: tokio::sync::OwnedRwLockReadGuard<()>,
    store: NativeSessionStore,
    provided: Provided,
}

/// Pin the destination profile while the provider and its store are resolved. Neither
/// resolution may hold the namespace, including the second lookup that detects a store move.
async fn checked_listing(
    state: &Arc<AppState>,
    requested: Option<String>,
    config_dir: &Path,
    structured: bool,
    plan: Option<&ImportPlan>,
) -> Result<ImportListing, Response> {
    let profile_failed = if plan.is_some() {
        maintenance::apply_failed
    } else {
        maintenance::preview_failed
    };
    let namespace = state.profile_namespace.clone().read_owned().await;
    let name = maintenance::profile(state, requested).await?;
    let snapshot = || {
        let (name, config_dir) = (name.clone(), config_dir.to_path_buf());
        tokio::task::spawn_blocking(move || import_sessions_snapshot(&name, &config_dir))
    };
    let selected = if state.read_only {
        None
    } else {
        snapshot()
            .await
            .map_err(|error| listing_failed(error.into()))?
    };
    let check_preview = |asked: Option<&Question>| {
        if plan.is_some_and(|plan| plan.asked.as_ref() != asked) {
            Err(listing_failed(ProviderChanged("after the preview").into()))
        } else {
            Ok(())
        }
    };
    // No provider (or read-only): keep the namespace for the existing disk scan.
    if selected.is_none() {
        check_preview(None)?;
        if structured {
            if let Some(message) =
                structured_import_refusal(&crate::acp::AgentRegistry::with_defaults())
            {
                return Err(api_error_with_code_header(
                    ApiErrorCode::ImportRefused,
                    message,
                ));
            }
        }
    }
    let store = tokio::task::spawn_blocking({
        let (state, name) = (state.clone(), name.clone());
        // If Apply is about to leave the namespace, check that it pinned the preview's
        // destination. apply_import checks it again after the namespace is reacquired.
        let expected = plan
            .filter(|_| selected.is_some())
            .map(|plan| plan.profile.clone());
        move || {
            let store = NativeSessionStore::open(state, &name, None)
                .context(maintenance::ProfileReadFailed)?;
            if let Some(expected) = expected {
                expected.verify(store.storage())?;
            }
            anyhow::Ok(store)
        }
    })
    .await
    .map_err(|error| profile_failed(error.into()))?
    .map_err(profile_failed)?;

    let (namespace, provided) = if let Some(selected) = selected {
        drop(namespace);
        let resolve = || {
            let selected = selected.clone();
            tokio::task::spawn_blocking(move || selected.resolve())
        };
        let call = resolve()
            .await
            .map_err(|error| listing_failed(error.into()))?
            .map_err(listing_failed)?;
        let provided = provided_sessions(call).await.map_err(listing_failed)?;
        let asked = provided.0.question();
        check_preview(Some(&asked))?;
        // The same inputs must still resolve to the same store. Only compare against
        // current settings once the namespace is held again.
        let now = resolve()
            .await
            .map_err(|error| listing_failed(error.into()))?
            .map_err(listing_failed)?;
        let namespace = state.profile_namespace.clone().read_owned().await;
        // Resolve an omitted profile once, not again against a possibly different default.
        maintenance::profile(state, Some(name.clone())).await?;
        let current = snapshot()
            .await
            .map_err(|error| listing_failed(error.into()))?;
        if current.as_ref() != Some(&selected) || now.question() != asked {
            return Err(listing_failed(
                ProviderChanged("while the sessions were listed").into(),
            ));
        }
        (namespace, Some(provided))
    } else {
        (namespace, None)
    };
    Ok(ImportListing {
        namespace,
        store,
        provided,
    })
}

fn listing_failed(error: anyhow::Error) -> Response {
    tracing::warn!(target: "plugin.host", error = %format_args!("{error:#}"), "session import listing failed");
    let reason = if let Some(failed) = PluginFailed::of(&error) {
        format!(
            "The plugin that lists Claude's sessions failed. Run the command again. {}",
            failed.advice()
        )
    } else if let Some(changed) = error.downcast_ref::<ProviderChanged>() {
        format!("{changed} Run the command again.")
    } else {
        "AoE could not list Claude's sessions. The Daemon's log says why.".to_string()
    };
    api_error_with_code_header(
        ApiErrorCode::MaintenanceUnavailable,
        format!("Nothing was changed. {reason}"),
    )
}

pub async fn plan_session_import(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    principal: Option<Extension<Principal>>,
    Json(body): Json<SessionImportPlanBody>,
) -> Response {
    if let Some(response) = cityhall_block(&state) {
        return response;
    }
    let caller = match maintenance::local_caller(&headers, principal) {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    if state.read_only && body.prepare_apply {
        return crate::server::api::read_only_response();
    }
    if body
        .roots
        .iter()
        .flatten()
        .chain(std::iter::once(&body.claude_config_dir))
        .any(|path| !path.is_absolute())
    {
        return api_error_with_code_header(
            ApiErrorCode::ImportRefused,
            "Import paths must be absolute",
        );
    }
    let ImportListing {
        namespace,
        store,
        provided,
    } = match checked_listing(
        &state,
        body.profile.clone(),
        &body.claude_config_dir,
        body.structured,
        None,
    )
    .await
    {
        Ok(listing) => listing,
        Err(response) => return response,
    };
    let prepare_apply = body.prepare_apply;
    let result = tokio::task::spawn_blocking(move || {
        let _namespace = namespace;
        if provided.is_some() {
            store
                .storage()
                .verify_bound_profile()
                .context(maintenance::StalePlan)?;
        }
        preview_import(&store, body, provided)
    })
    .await;
    let (plan, mut preview) = match result {
        Ok(Ok(result)) => result,
        Ok(Err(error)) => return maintenance::preview_failed(error),
        Err(error) => return maintenance::preview_failed(error.into()),
    };
    let snapshot = match state.runtime.publish(&state).await {
        Ok(snapshot) => snapshot,
        Err(error) => return maintenance::preview_failed(error),
    };
    if prepare_apply && !plan.candidates.is_empty() {
        let Some(id) = state.runtime.session_import_plans.insert(caller, plan) else {
            return maintenance::plan_capacity();
        };
        preview.plan_id = Some(id);
    }
    crate::server::runtime::mutation_response(&snapshot.value.cursor, Json(preview))
}

pub async fn apply_session_import(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    principal: Option<Extension<Principal>>,
    Json(body): Json<ApplyMaintenancePlanBody>,
) -> Response {
    if let Some(response) = read_only_block(&state).or_else(|| cityhall_block(&state)) {
        return response;
    }
    let caller = match maintenance::local_caller(&headers, principal) {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    let Some(plan) = state
        .runtime
        .session_import_plans
        .take(&body.plan_id, &caller)
    else {
        return maintenance::stale_plan();
    };
    let ImportListing {
        namespace,
        store,
        provided,
    } = match checked_listing(
        &state,
        Some(plan.profile.name.clone()),
        &plan.config_dir,
        plan.structured,
        Some(&plan),
    )
    .await
    {
        Ok(listing) => listing,
        Err(response) => return response,
    };
    let result = tokio::task::spawn_blocking(move || {
        let _namespace = namespace;
        apply_import(&store, plan, provided)
    })
    .await;
    let mut outcome = match result {
        Ok(Ok(result)) => result,
        Ok(Err(error)) => return maintenance::apply_failed(error),
        Err(error) => return maintenance::apply_failed(error.into()),
    };

    if let Some(selection) = &mut outcome.launch_selection {
        selection.epoch = selection_epoch(&headers).unwrap_or_default().into();
    }
    maintenance::committed_receipt(&state, outcome, |outcome| {
        outcome.reconciliation_required = true;
        outcome.launch_selection = None;
    })
    .await
}

fn selection_epoch(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(crate::daemon::RUNTIME_EPOCH_HEADER)?
        .to_str()
        .ok()
}

pub async fn launch_session_import(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    principal: Option<Extension<Principal>>,
    Json(mut selection): Json<ImportLaunchSelection<ImportLaunchIdentity>>,
) -> Response {
    if let Some(response) = read_only_block(&state).or_else(|| cityhall_block(&state)) {
        return response;
    }
    if let Err(response) = maintenance::local_caller(&headers, principal) {
        return response;
    }
    if selection_epoch(&headers) != Some(selection.epoch.as_str()) {
        return maintenance::stale_plan();
    }
    if selection.targets.len() != 1 {
        return api_error_with_code_header(
            ApiErrorCode::ImportRefused,
            "An import launch request must select exactly one Session",
        );
    }
    let (id, identity) = selection.targets.pop().expect("checked target count");
    let title = state
        .instances
        .read()
        .await
        .iter()
        .find(|row| row.id == id)
        .map_or_else(|| id.clone(), |row| row.title.clone());
    let response = start_imported_session(
        state.clone(),
        id.clone(),
        selection.profile,
        identity,
        selection.size,
    )
    .await;
    let unconfirmed = launch_unconfirmed(&response);
    let failure = if unconfirmed {
        Some(format!(
            "Start unconfirmed; inspect Session {id} on the same Daemon before retrying"
        ))
    } else {
        launch_failure(response).await
    };
    maintenance::receipt(
        &state,
        ImportedSessionLaunch {
            id,
            title,
            failure,
            unconfirmed,
        },
    )
    .await
}

fn launch_unconfirmed(response: &Response) -> bool {
    use axum::http::StatusCode;
    let status = response.status();
    let code = ApiErrorCode::from_headers(status, response.headers(), false);
    matches!(
        code,
        Some(
            ApiErrorCode::LaunchIndeterminate
                | ApiErrorCode::OutcomeUnconfirmed
                | ApiErrorCode::LifecycleSuperseded
        )
    ) || status == StatusCode::NOT_FOUND
        || (status.is_server_error()
            && !matches!(
                code,
                Some(ApiErrorCode::StartFailed | ApiErrorCode::BeforeStartHookFailed)
            ))
}

async fn launch_failure(response: Response) -> Option<String> {
    let status = response.status();
    if status.is_success() {
        return None;
    }
    let code = ApiErrorCode::from_headers(status, response.headers(), false);
    if let Some(ApiErrorCode::ManagedResumeRefused(cause)) = code {
        return Some(cause.message().into());
    }
    if matches!(
        code,
        Some(ApiErrorCode::StartFailed | ApiErrorCode::BeforeStartHookFailed)
    ) {
        if let Ok(bytes) = axum::body::to_bytes(response.into_body(), 8192).await {
            if let Ok(body) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                if let Some(message) = body["message"].as_str() {
                    return Some(message.into());
                }
            }
        }
    }
    Some(code.map_or_else(|| status.to_string(), |code| code.as_str().into()))
}

/// The plugin's listing when one was asked, else aoe's own scan of `config_dir`.
fn inventory(config_dir: &Path, provided: Provided) -> Result<Vec<ImportableSession>> {
    Ok(match provided {
        Some((_, listed)) => listed.sessions,
        None => scan_sessions_in_checked(config_dir)
            .context(maintenance::ImportInventoryFailed)?
            .into_iter()
            .map(Into::into)
            .collect(),
    })
}

fn preview_import(
    store: &dyn SessionStore,
    body: SessionImportPlanBody,
    provided: Provided,
) -> Result<(ImportPlan, SessionImportPlan)> {
    let profile = BoundProfile::from_storage(store.storage())?;
    let existing = store.load()?;
    let provisioned = Owned::new(&[], worktree_dir_markers());
    let partial_from = provided
        .as_ref()
        .filter(|(_, listed)| listed.truncated)
        .map(|(call, _)| call.plugin_name.clone());
    let asked = question(&provided);
    let mut discovered = inventory(&body.claude_config_dir, provided)?;
    discovered.retain(|row| !provisioned.excludes(&row.session_id, &row.cwd));
    if let Some(roots) = body.roots {
        let roots: Vec<_> = roots
            .into_iter()
            .map(|path| path.canonicalize().unwrap_or(path))
            .collect();
        discovered = sessions_under_paths(discovered, &roots);
    }

    let mut candidates = Vec::new();
    let mut preview = SessionImportPlan {
        plan_id: None,
        candidates: Vec::new(),
        already_imported: 0,
        missing_cwd: 0,
        limit: None,
        partial_from,
    };
    for row in discovered {
        if !row.cwd_exists {
            preview.missing_cwd += 1;
        } else if already_imported(&existing, &row.session_id) {
            preview.already_imported += 1;
        } else if candidates.len() == MAX_SESSIONS {
            preview.limit = Some(MAX_SESSIONS);
        } else {
            preview.candidates.push(SessionImportCandidate {
                session_id: row.session_id.clone(),
                title: row.title.clone(),
                cwd: row.cwd.clone(),
            });
            candidates.push(row);
        }
    }

    profile.verify(store.storage())?;
    Ok((
        ImportPlan {
            profile,
            candidates,
            config_dir: body.claude_config_dir,
            asked,
            structured: body.structured,
            group: body.group.unwrap_or_default(),
            launch: body.launch && !body.structured,
            size: body.size,
        },
        preview,
    ))
}

fn apply_import(
    store: &dyn SessionStore,
    plan: ImportPlan,
    provided: Provided,
) -> Result<SessionImportOutcome<ImportLaunchIdentity>> {
    use crate::git::GitWorktree;

    plan.profile.verify(store.storage())?;
    let discovered = inventory(&plan.config_dir, provided)?;
    let sources: HashSet<_> = discovered
        .iter()
        .filter(|row| row.cwd_exists)
        .map(|row| (&row.session_id, &row.cwd, &row.conversation_binding))
        .collect();
    let previewed = plan.candidates.len();
    let mut prepared = plan
        .candidates
        .into_iter()
        .filter_map(|row| {
            if !sources.contains(&(&row.session_id, &row.cwd, &row.conversation_binding)) {
                return None;
            }
            let config = crate::session::config::repo_config::resolve_config_with_repo_or_warn(
                &plan.profile.name,
                Path::new(&row.cwd),
            );
            let instance =
                build_import_instance(&row, plan.structured, &plan.group, &config.session);
            Some((row.session_id, instance))
        })
        .collect::<Vec<_>>();

    let mut outcome = SessionImportOutcome {
        created_ids: Vec::new(),
        skipped_paths: Vec::new(),
        unlisted: previewed - prepared.len(),
        launch_selection: None,
        reconciliation_required: false,
    };
    let mut launch = Vec::new();
    let result = store.commit_metadata(&mut |rows, groups| {
        plan.profile.verify(store.storage())?;
        for (sid, row) in prepared.drain(..) {
            if already_imported(rows, &sid) {
                continue;
            }
            let path = Path::new(&row.project_path);
            if !path.is_dir() || GitWorktree::is_within_purging(path) {
                outcome.skipped_paths.push(row.project_path);
                continue;
            }
            if plan.launch {
                launch.push((
                    row.id.clone(),
                    ImportLaunchIdentity::new(&row, plan.profile.clone())?,
                ));
            }
            outcome.created_ids.push(row.id.clone());
            rows.push(row);
        }
        if outcome.created_ids.is_empty() {
            return Err(NoImports.into());
        }
        if !plan.group.is_empty() {
            let mut tree = GroupTree::new_with_groups(rows, groups);
            tree.create_group(&plan.group);
            *groups = tree.get_all_groups();
        }
        Ok(())
    });
    if let Err(error) = result {
        if error.is::<crate::session::SessionCommitApplied>() {
            tracing::warn!(%error, "import committed but runtime adoption failed");
            outcome.reconciliation_required = true;
        } else if !error.is::<NoImports>() {
            return Err(error).context("could not commit import");
        }
    }
    crate::tips::record_session_creations(outcome.created_ids.len());
    if outcome.reconciliation_required {
        return Ok(outcome);
    }
    outcome.launch_selection = (!launch.is_empty()).then_some(ImportLaunchSelection {
        epoch: String::new(),
        profile: plan.profile.name,
        targets: launch,
        size: plan.size,
    });
    Ok(outcome)
}

#[derive(Debug, thiserror::Error)]
#[error("no new sessions to import")]
struct NoImports;

fn already_imported(instances: &[Instance], id: &str) -> bool {
    instances.iter().any(|inst| {
        if inst.agent_session_id.as_deref() == Some(id) {
            return true;
        }
        if matches!(&inst.resume_intent, ResumeIntent::Use(s) if s == id) {
            return true;
        }
        if inst.acp_session_id.as_deref() == Some(id) {
            return true;
        }
        false
    })
}

fn build_import_instance(
    s: &ImportableSession,
    structured: bool,
    group: &str,
    session_config: &crate::session::config::SessionConfig,
) -> Instance {
    let title = s.title.clone().unwrap_or_else(|| {
        let short = s.session_id.get(..8).unwrap_or(s.session_id.as_str());
        format!("Claude import {short}")
    });
    let mut inst = Instance::new(&title, &s.cwd);
    inst.tool = "claude".to_string();
    crate::session::builder::apply_agent_launch_config(&mut inst, session_config, "", "", None);
    if !group.is_empty() {
        inst.group_path = group.to_string();
    }
    apply_import_mode(&mut inst, s, structured);
    inst
}

fn apply_import_mode(inst: &mut Instance, s: &ImportableSession, structured: bool) {
    if structured {
        inst.runtime = crate::session::View::Structured;
        inst.acp_session_id = Some(s.session_id.clone());
        inst.agent_session_id = Some(s.session_id.clone());
        inst.agent_session_binding = s.conversation_binding.clone();
        inst.import_pending = Some(true);
    } else {
        inst.resume_intent = ResumeIntent::Use(s.session_id.clone());
        inst.resume_binding = s.conversation_binding.clone();
    }
}

fn structured_import_refusal(registry: &crate::acp::AgentRegistry) -> Option<&'static str> {
    (!crate::session::claude_import::disk_import_allowed(registry, "claude")).then_some(
        "the Claude adapter is provided by a plugin, so Claude's bundled conversation store \
         does not apply to structured sessions; import without --structured to resume in a terminal",
    )
}

#[cfg(test)]
mod import_tests {
    use super::*;
    use crate::session::Storage;

    #[test]
    fn distinguishes_unknown_start_outcomes_from_definite_failures() {
        use axum::{http::StatusCode, response::IntoResponse};

        for status in [
            StatusCode::NOT_FOUND,
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::SERVICE_UNAVAILABLE,
        ] {
            assert!(launch_unconfirmed(&status.into_response()));
        }
        let response = |code| api_error_with_code_header(code, "fixture");
        assert!(launch_unconfirmed(&response(
            ApiErrorCode::LaunchIndeterminate
        )));
        assert!(!launch_unconfirmed(&response(ApiErrorCode::StartFailed)));
        assert!(!launch_unconfirmed(&StatusCode::OK.into_response()));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn import_counts_only_new_committed_sessions_across_profiles() {
        let home = crate::session::test_support::isolate_app_dir();
        let caller_store = home.path().join(".claude");
        let store = caller_store.join("projects/import-count");
        std::fs::create_dir_all(&store).unwrap();
        let _env = crate::session::test_support::EnvGuard::set(&[(
            "CLAUDE_CONFIG_DIR",
            home.path().join("daemon-store"),
        )]);
        for id in ["import-one", "import-two"] {
            let row = serde_json::json!({
                "cwd": home.path(), "type": "user", "message": {"content": id}
            });
            std::fs::write(store.join(format!("{id}.jsonl")), row.to_string()).unwrap();
        }
        let count = || {
            crate::session::config::AppStateConfig::load()
                .unwrap()
                .sessions_created
        };
        for (profile, dry_run, expected) in [
            ("test", true, 0),
            ("test", false, 2),
            ("test", false, 2),
            ("other", false, 4),
        ] {
            Storage::new_unwatched(profile).unwrap();
            let store = Storage::open_unwatched(profile).unwrap();
            let (plan, preview) = preview_import(
                &store,
                SessionImportPlanBody {
                    profile: None,
                    roots: None,
                    claude_config_dir: caller_store.clone(),
                    structured: false,
                    group: None,
                    prepare_apply: !dry_run,
                    launch: false,
                    size: None,
                },
                None,
            )
            .unwrap();
            if !dry_run && !preview.candidates.is_empty() {
                apply_import(&store, plan, None).unwrap();
            }
            assert_eq!(count(), expected);
        }
        Storage::open_unwatched("test")
            .unwrap()
            .update(|rows, _| {
                rows.clear();
                Ok(())
            })
            .unwrap();
        assert_eq!(
            count(),
            4,
            "deleting sessions does not lower the lifetime count"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn import_apply_acknowledges_committed_ids_without_admitting_launch() {
        use axum::{body::to_bytes, http::StatusCode};

        let home = crate::session::test_support::isolate_app_dir();
        let store = home.path().join(".claude");
        let project = store.join("projects/import-receipt");
        std::fs::create_dir_all(&project).unwrap();
        let row = serde_json::json!({"cwd": home.path(), "type": "user", "message": {"content": "import"}});
        std::fs::write(project.join("import-receipt.jsonl"), row.to_string()).unwrap();
        let storage = Storage::new_unwatched("default").unwrap();
        let state = crate::server::test_support::build_native_test_app_state(vec![]).await;
        let mut headers = HeaderMap::new();
        headers.insert(crate::daemon::RUNTIME_EPOCH_HEADER, "test".parse().unwrap());
        let local = || Some(Extension(Principal::LocalPeer { uid: 1000 }));
        let preview = plan_session_import(
            State(state.clone()),
            headers.clone(),
            local(),
            Json(SessionImportPlanBody {
                profile: Some("default".into()),
                roots: None,
                claude_config_dir: store,
                structured: false,
                group: None,
                prepare_apply: true,
                launch: true,
                size: None,
            }),
        )
        .await;
        assert_eq!(preview.status(), StatusCode::OK);
        let preview: SessionImportPlan =
            serde_json::from_slice(&to_bytes(preview.into_body(), 8192).await.unwrap()).unwrap();
        let applied = apply_session_import(
            State(state.clone()),
            headers.clone(),
            local(),
            Json(ApplyMaintenancePlanBody {
                plan_id: preview.plan_id.unwrap(),
            }),
        )
        .await;
        assert_eq!(applied.status(), StatusCode::OK);
        let receipt: SessionImportOutcome =
            serde_json::from_slice(&to_bytes(applied.into_body(), 8192).await.unwrap()).unwrap();
        let imported = storage.load().unwrap().pop().unwrap();
        assert_eq!(receipt.created_ids, std::slice::from_ref(&imported.id));
        assert_eq!(
            imported.lifecycle_generation, 0,
            "apply must not admit a start"
        );
        storage
            .update(|rows, _| {
                rows[0].resume_intent = ResumeIntent::Cleared;
                Ok(())
            })
            .unwrap();
        let selection = serde_json::to_value(receipt.launch_selection.unwrap()).unwrap();
        let launch = |headers, selection| {
            launch_session_import(
                State(state.clone()),
                headers,
                local(),
                Json(serde_json::from_value(selection).unwrap()),
            )
        };
        let mut new_epoch = headers.clone();
        new_epoch.insert(crate::daemon::RUNTIME_EPOCH_HEADER, "new".parse().unwrap());
        let stale = launch(new_epoch, selection.clone()).await;
        assert_eq!(stale.status(), StatusCode::CONFLICT);
        let mut batch = selection.clone();
        let targets = batch["targets"].as_array_mut().unwrap();
        targets.push(targets[0].clone());
        let refused = launch(headers.clone(), batch).await;
        assert_eq!(refused.status(), ApiErrorCode::ImportRefused.status());
        let response = launch(headers, selection).await;
        assert_eq!(response.status(), StatusCode::OK);
        let launch: ImportedSessionLaunch =
            serde_json::from_slice(&to_bytes(response.into_body(), 8192).await.unwrap()).unwrap();
        assert_eq!(launch.id, imported.id);
        assert_eq!(
            launch.failure.as_deref(),
            Some(ApiErrorCode::StaleTarget.as_str())
        );
        assert_eq!(storage.load().unwrap()[0].lifecycle_generation, 0);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn import_preserves_committed_ids_when_adoption_fails() {
        let home = crate::session::test_support::isolate_app_dir();
        let claude_config_dir = home.path().join(".claude");
        let project = claude_config_dir.join("projects/import-adoption");
        std::fs::create_dir_all(&project).unwrap();
        let row = serde_json::json!({"cwd": home.path(), "type": "user", "message": {"content": "import"}});
        std::fs::write(project.join("import-adoption.jsonl"), row.to_string()).unwrap();
        Storage::new_unwatched("default").unwrap();
        let state = crate::server::test_support::build_native_test_app_state(vec![]).await;
        tokio::task::spawn_blocking(move || {
            let store = NativeSessionStore::open(state.clone(), "default", None).unwrap();
            let (plan, _) = preview_import(
                &store,
                SessionImportPlanBody {
                    profile: Some("default".into()),
                    roots: None,
                    claude_config_dir,
                    structured: false,
                    group: None,
                    prepare_apply: true,
                    launch: true,
                    size: None,
                },
                None,
            )
            .unwrap();
            crate::server::session_store::before_next_adoption_for_test(move || {
                state.canonical_metadata.blocking_write().profiles.clear();
            });
            let receipt = apply_import(&store, plan, None).unwrap();
            let imported = store.storage().load().unwrap().pop().unwrap();
            assert_eq!(receipt.created_ids, [imported.id]);
            assert!(receipt.reconciliation_required);
            assert!(receipt.launch_selection.is_none());
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_failing_provider_stops_the_import_instead_of_scanning_the_named_store() {
        use crate::plugin::native_data::test_support::FakeProvider;

        let home = crate::session::test_support::isolate_app_dir();
        let named = home.path().join("named");
        std::fs::create_dir_all(named.join("projects/p")).unwrap();
        let row =
            serde_json::json!({"cwd": home.path(), "type": "user", "message": {"content": "x"}});
        std::fs::write(named.join("projects/p/on-disk.jsonl"), row.to_string()).unwrap();
        let storage = Storage::new_unwatched("default").unwrap();
        let state = crate::server::test_support::build_native_test_app_state(vec![]).await;
        let (provider, _slot, registry) = FakeProvider::install();
        let mut headers = HeaderMap::new();
        headers.insert(crate::daemon::RUNTIME_EPOCH_HEADER, "test".parse().unwrap());
        let local = || Some(Extension(Principal::LocalPeer { uid: 1000 }));
        let plan = || {
            let body = Json(SessionImportPlanBody {
                profile: Some("default".into()),
                roots: None,
                claude_config_dir: named.clone(),
                structured: false,
                group: None,
                prepare_apply: true,
                launch: false,
                size: None,
            });
            plan_session_import(State(state.clone()), headers.clone(), local(), body)
        };
        let failed = ApiErrorCode::MaintenanceUnavailable.status();
        let refused = plan().await;
        assert_eq!(refused.status(), failed);
        let refused = axum::body::to_bytes(refused.into_body(), 8192)
            .await
            .unwrap();
        let refused = String::from_utf8(refused.to_vec()).unwrap();
        assert!(refused.contains("disable the Takeover plugin"), "{refused}");
        assert!(!refused.contains("list_native"), "{refused}");

        let listed = serde_json::json!({"sessions": [{"id": "on-disk", "cwd": home.path()}]});
        provider.answer(Some(listed));
        let preview = axum::body::to_bytes(plan().await.into_body(), 8192);
        let preview: SessionImportPlan = serde_json::from_slice(&preview.await.unwrap()).unwrap();
        provider.answer(None);
        let body = Json(ApplyMaintenancePlanBody {
            plan_id: preview.plan_id.unwrap(),
        });
        let applied = apply_session_import(State(state.clone()), headers.clone(), local(), body);
        assert_eq!(applied.await.status(), failed);
        assert!(storage.load().unwrap().is_empty());
        // Nor does a preview the plugin made, once aoe would scan the store itself.
        let listed = serde_json::json!({"sessions": [{"id": "on-disk", "cwd": home.path()}]});
        provider.answer(Some(listed));
        let preview = axum::body::to_bytes(plan().await.into_body(), 8192);
        let preview: SessionImportPlan = serde_json::from_slice(&preview.await.unwrap()).unwrap();
        drop(registry);
        let body = Json(ApplyMaintenancePlanBody {
            plan_id: preview.plan_id.unwrap(),
        });
        let applied = apply_session_import(State(state.clone()), headers.clone(), local(), body);
        assert_eq!(applied.await.status(), failed);
        assert!(storage.load().unwrap().is_empty());
        let dir = named.canonicalize().unwrap();
        {
            let params = provider.params.lock().unwrap();
            assert_eq!(params.len(), 4);
            for params in params.iter() {
                assert_eq!(
                    params["store"],
                    serde_json::json!({"dir": dir, "exported": true})
                );
            }
        }

        // A preview made before the plugin took over is not applicable either.
        let preview = axum::body::to_bytes(plan().await.into_body(), 8192);
        let preview: SessionImportPlan = serde_json::from_slice(&preview.await.unwrap()).unwrap();
        let (provider, _slot, _registry) = FakeProvider::install();
        provider.answer(Some(
            serde_json::json!({"sessions": [{"id": "on-disk", "cwd": home.path()}]}),
        ));
        let body = Json(ApplyMaintenancePlanBody {
            plan_id: preview.plan_id.unwrap(),
        });
        let applied = apply_session_import(State(state.clone()), headers.clone(), local(), body);
        assert_eq!(applied.await.status(), failed);
        assert!(storage.load().unwrap().is_empty());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn plan_releases_namespace_during_both_store_lookups_and_rejects_drift() {
        assert_store_lookup_isolation(false).await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn apply_releases_namespace_during_both_store_lookups_and_rejects_drift() {
        assert_store_lookup_isolation(true).await;
    }

    async fn assert_store_lookup_isolation(apply: bool) {
        use crate::plugin::native_data::test_support::{on_next_store_resolution, FakeProvider};
        use axum::{body::to_bytes, http::StatusCode};
        use std::{os::unix::fs::symlink, time::Duration};

        for (recheck, change) in [
            (false, "profile"),
            (false, "settings"),
            (true, "profile"),
            (true, "settings"),
            (true, "store"),
        ] {
            let home = crate::session::test_support::isolate_app_dir();
            let first = home.path().join("first-store");
            let second = home.path().join("second-store");
            let named = home.path().join("client-store");
            std::fs::create_dir(&first).unwrap();
            std::fs::create_dir(&second).unwrap();
            symlink(&first, &named).unwrap();
            drop(Storage::new_unwatched("default").unwrap());
            let root = crate::session::get_profile_dir_path("default").unwrap();
            let moved = root.with_extension("moved");
            let data = |root: &Path| {
                ["sessions.json", "groups.json"].map(|file| match std::fs::read(root.join(file)) {
                    Ok(bytes) => Some(bytes),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                    Err(error) => panic!("could not read {file}: {error}"),
                })
            };
            let before = data(&root);
            let state = crate::server::test_support::build_native_test_app_state(vec![]).await;
            let (provider, _slot, registry) = FakeProvider::install();
            provider.answer(Some(serde_json::json!({"sessions": [
                {"id": "importable", "cwd": home.path()}
            ]})));
            let mut headers = HeaderMap::new();
            headers.insert(crate::daemon::RUNTIME_EPOCH_HEADER, "test".parse().unwrap());
            let local = || Some(Extension(Principal::LocalPeer { uid: 1000 }));
            let body = || {
                Json(SessionImportPlanBody {
                    profile: None,
                    roots: None,
                    claude_config_dir: named.clone(),
                    structured: false,
                    group: Some("not-created".into()),
                    prepare_apply: true,
                    launch: false,
                    size: None,
                })
            };
            let plan_id = if apply {
                let preview =
                    plan_session_import(State(state.clone()), headers.clone(), local(), body())
                        .await;
                assert_eq!(preview.status(), StatusCode::OK);
                let preview: SessionImportPlan =
                    serde_json::from_slice(&to_bytes(preview.into_body(), 8192).await.unwrap())
                        .unwrap();
                Some(preview.plan_id.unwrap())
            } else {
                None
            };
            let body = body();
            let (entered_tx, entered) = tokio::sync::oneshot::channel();
            let (release, released) = std::sync::mpsc::channel();
            let pause = move || {
                entered_tx.send(()).unwrap();
                released.recv_timeout(Duration::from_secs(5)).unwrap();
            };
            if recheck {
                on_next_store_resolution(move || on_next_store_resolution(pause));
            } else {
                on_next_store_resolution(pause);
            }
            let worker = state.clone();
            let request = tokio::spawn(async move {
                if let Some(plan_id) = plan_id {
                    apply_session_import(
                        State(worker),
                        headers,
                        local(),
                        Json(ApplyMaintenancePlanBody { plan_id }),
                    )
                    .await
                } else {
                    plan_session_import(State(worker), headers, local(), body).await
                }
            });
            tokio::time::timeout(Duration::from_secs(2), entered)
                .await
                .expect("request must reach the gated store lookup")
                .unwrap();
            let namespace =
                tokio::time::timeout(Duration::from_secs(2), state.profile_namespace.write())
                    .await
                    .expect("profile writer must enter while the store lookup is blocked");
            let mut registry = Some(registry);
            match change {
                "profile" => {
                    std::fs::rename(&root, &moved).unwrap();
                    drop(Storage::new_unwatched("default").unwrap());
                }
                "settings" => drop(registry.take()),
                "store" => {
                    std::fs::remove_file(&named).unwrap();
                    symlink(&second, &named).unwrap();
                }
                _ => unreachable!(),
            }
            let current = data(&root);
            drop(namespace);
            release.send(()).unwrap();
            let response = request.await.unwrap();
            let expected = if apply && change == "profile" {
                ApiErrorCode::StaleTarget
            } else {
                ApiErrorCode::MaintenanceUnavailable
            };
            assert_eq!(
                ApiErrorCode::from_headers(response.status(), response.headers(), false),
                Some(expected),
                "recheck={recheck}, change={change}"
            );
            let body = to_bytes(response.into_body(), 8192).await.unwrap();
            let body = std::str::from_utf8(&body).unwrap();
            let reason = match (apply, change) {
                (true, "profile") => "The plan is no longer applicable",
                (false, "profile") => "could not prepare the preview",
                _ => "changed while the sessions were listed",
            };
            assert!(
                body.contains(reason),
                "recheck={recheck}, change={change}: {body}"
            );
            assert_eq!(data(&root), current, "the current profile was written");
            if change == "profile" {
                assert_eq!(data(&moved), before, "the moved profile was written");
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn full_launch_selection_fits_the_router_body_limit() {
        let _home = crate::session::test_support::isolate_app_dir();
        Storage::new_unwatched("default").unwrap();
        let storage = Storage::open_unwatched("default").unwrap();
        let profile = BoundProfile::from_storage(&storage).unwrap();
        let checkout = format!("/{}", "checkout/".repeat(400));
        let targets = (0..MAX_SESSIONS)
            .map(|_| {
                let row = Instance::new(&"title".repeat(600), &checkout);
                (
                    row.id.clone(),
                    ImportLaunchIdentity::new(&row, profile.clone()).unwrap(),
                )
            })
            .collect();
        let selection = ImportLaunchSelection {
            epoch: uuid::Uuid::new_v4().to_string(),
            profile: profile.name,
            targets,
            size: None,
        };
        assert!(serde_json::to_vec(&selection).unwrap().len() < 1024 * 1024);
    }

    fn summary(id: &str, cwd: &str, title: Option<&str>) -> ImportableSession {
        crate::session::claude_import::ClaudeSessionSummary {
            session_id: id.to_string(),
            config_dir: std::path::PathBuf::from("/claude-import-store"),
            cwd: cwd.to_string(),
            title: title.map(str::to_string),
            last_modified_ms: 0,
            cwd_exists: true,
        }
        .into()
    }

    #[test]
    #[serial_test::serial]
    fn build_import_instance_pins_the_replay_target_for_each_view() {
        let defaults = crate::session::config::SessionConfig::default();
        let terminal = build_import_instance(
            &summary("abc123-def456", "/home/me/proj", Some("Fix bug")),
            false,
            "",
            &defaults,
        );
        assert_eq!(terminal.tool, "claude");
        assert_eq!(terminal.project_path, "/home/me/proj");
        assert_eq!(terminal.title, "Fix bug");
        assert!(terminal.extra_args.is_empty() && terminal.command.is_empty());
        assert!(!terminal.yolo_mode);
        assert_eq!(
            terminal.resume_intent,
            ResumeIntent::Use("abc123-def456".to_string())
        );

        let untitled = build_import_instance(
            &summary("abcdef12-3456-7890", "/home/me/proj", None),
            false,
            "team/imports",
            &defaults,
        );
        assert_eq!(untitled.title, "Claude import abcdef12");
        assert_eq!(untitled.group_path, "team/imports");

        let structured = build_import_instance(
            &summary("sid-1", "/home/me/proj", Some("x")),
            true,
            "",
            &defaults,
        );
        assert!(structured.is_structured());
        assert_eq!(structured.acp_session_id.as_deref(), Some("sid-1"));
        assert_eq!(structured.import_pending, Some(true));
        assert_eq!(structured.resume_intent, ResumeIntent::Default);

        let mut configured = crate::session::config::SessionConfig::default();
        configured
            .agent_extra_args
            .insert("claude".into(), "--remote-control".into());
        configured
            .agent_command_override
            .insert("claude".into(), "claude-wrapper".into());
        configured.yolo_mode_default = true;
        for view_structured in [false, true] {
            let inst = build_import_instance(
                &summary("sid-2", "/home/me/proj", None),
                view_structured,
                "",
                &configured,
            );
            assert_eq!(inst.extra_args, "--remote-control", "{view_structured}");
            assert_eq!(inst.command, "claude-wrapper", "{view_structured}");
            assert!(inst.yolo_mode, "{view_structured}");
        }
    }

    #[test]
    fn already_imported_matches_every_spelling_of_a_claim() {
        let mut by_resume = Instance::new("a", "/p");
        by_resume.resume_intent = ResumeIntent::Use("id-1".to_string());
        let mut by_observed = Instance::new("b", "/p");
        by_observed.agent_session_id = Some("id-2".to_string());
        let mut by_structured = Instance::new("c", "/p");
        by_structured.acp_session_id = Some("id-3".to_string());
        let fresh = Instance::new("d", "/p");
        let instances = vec![by_resume, by_observed, by_structured, fresh];

        for (id, claimed) in [
            ("id-1", true),
            ("id-2", true),
            ("id-3", true),
            ("id-4", false),
        ] {
            assert_eq!(already_imported(&instances, id), claimed, "{id}");
        }
    }
}
