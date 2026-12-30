use std::{collections::HashSet, path::PathBuf, sync::Arc};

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
    server::{
        api::{api_error_with_code_header, cityhall_block, read_only_block},
        principal::Principal,
        session_store::NativeSessionStore,
        AppState,
    },
    session::{
        claude_import::{scan_sessions_in_checked, sessions_under_paths, ClaudeSessionSummary},
        import::{worktree_dir_markers, Owned, MAX_SESSIONS},
        GroupTree, Instance, ResumeIntent, SessionStore,
    },
};

use super::{
    lifecycle::{start_imported_session, ImportLaunchIdentity},
    maintenance::{self, BoundProfile},
};

pub(in crate::server) struct ImportPlan {
    profile: BoundProfile,
    candidates: Vec<ClaudeSessionSummary>,
    config_dir: PathBuf,
    structured: bool,
    group: String,
    launch: bool,
    size: Option<TerminalSize>,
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
    if body.structured {
        if let Some(message) =
            structured_import_refusal(&crate::acp::AgentRegistry::with_defaults())
        {
            return api_error_with_code_header(ApiErrorCode::ImportRefused, message);
        }
    }
    let namespace = state.profile_namespace.clone().read_owned().await;
    let profile = match maintenance::profile(&state, body.profile.clone()).await {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    let prepare_apply = body.prepare_apply;
    let worker = state.clone();
    let result = tokio::task::spawn_blocking(move || {
        let _namespace = namespace;
        let store = NativeSessionStore::open(worker, &profile, None)
            .context(maintenance::ProfileReadFailed)?;
        preview_import(&store, body)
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
    if plan.structured {
        if let Some(message) =
            structured_import_refusal(&crate::acp::AgentRegistry::with_defaults())
        {
            return api_error_with_code_header(ApiErrorCode::ImportRefused, message);
        }
    }
    let namespace = state.profile_namespace.clone().read_owned().await;
    if let Err(response) = maintenance::profile(&state, Some(plan.profile.name.clone())).await {
        return response;
    }
    let worker = state.clone();
    let result = tokio::task::spawn_blocking(move || {
        let _namespace = namespace;
        let store = NativeSessionStore::open(worker, &plan.profile.name, None)
            .context(maintenance::ProfileReadFailed)?;
        apply_import(&store, plan)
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

fn preview_import(
    store: &dyn SessionStore,
    body: SessionImportPlanBody,
) -> Result<(ImportPlan, SessionImportPlan)> {
    let profile = BoundProfile::from_storage(store.storage())?;
    let existing = store.load()?;
    let provisioned = Owned::new(&[], worktree_dir_markers());
    let mut discovered = scan_sessions_in_checked(&body.claude_config_dir)
        .context(maintenance::ImportInventoryFailed)?;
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
) -> Result<SessionImportOutcome<ImportLaunchIdentity>> {
    use crate::git::GitWorktree;
    use std::path::Path;

    plan.profile.verify(store.storage())?;
    let discovered =
        scan_sessions_in_checked(&plan.config_dir).context(maintenance::ImportInventoryFailed)?;
    let sources: HashSet<_> = discovered
        .iter()
        .filter(|row| row.cwd_exists)
        .map(|row| (&row.session_id, &row.cwd, &row.config_dir))
        .collect();
    let mut prepared = plan
        .candidates
        .into_iter()
        .filter_map(|row| {
            if !sources.contains(&(&row.session_id, &row.cwd, &row.config_dir)) {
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
        let link = inst.agent_switch_undo.as_deref();
        inst.owned_session_ids().any(|owned| owned == id)
            || [
                Some(&inst.resume_intent),
                link.map(|link| &link.resume_intent),
            ]
            .iter()
            .any(|intent| matches!(intent, Some(ResumeIntent::Use(s)) if s == id))
    })
}

fn build_import_instance(
    s: &crate::session::claude_import::ClaudeSessionSummary,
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

fn apply_import_mode(
    inst: &mut Instance,
    s: &crate::session::claude_import::ClaudeSessionSummary,
    structured: bool,
) {
    let binding = crate::session::ConversationBinding {
        session_id: s.session_id.clone(),
        execution: Some(crate::session::ExecutionBinding {
            agent: "claude".into(),
            stores: vec![s.config_dir.clone()],
            configuration: Vec::new(),
            cwd: crate::session::capture::canonicalize_or_raw(&s.cwd),
            filesystem: "host".into(),
            cwd_filesystem: "host".into(),
            exported_default_store: Some(true),
        }),
        provenance: crate::session::ConversationProvenance::Imported,
        transcript_path: None,
    };
    if structured {
        inst.view = crate::session::View::Structured;
        inst.acp_session_id = Some(s.session_id.clone());
        inst.agent_session_id = Some(s.session_id.clone());
        inst.agent_session_binding = Some(binding);
        inst.import_pending = Some(true);
    } else {
        inst.resume_intent = ResumeIntent::Use(s.session_id.clone());
        inst.resume_binding = Some(binding);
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
            )
            .unwrap();
            if !dry_run && !preview.candidates.is_empty() {
                apply_import(&store, plan).unwrap();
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
            )
            .unwrap();
            crate::server::session_store::before_next_adoption_for_test(move || {
                state.canonical_metadata.blocking_write().profiles.clear();
            });
            let receipt = apply_import(&store, plan).unwrap();
            let imported = store.storage().load().unwrap().pop().unwrap();
            assert_eq!(receipt.created_ids, [imported.id]);
            assert!(receipt.reconciliation_required);
            assert!(receipt.launch_selection.is_none());
        })
        .await
        .unwrap();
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

    fn summary(id: &str, cwd: &str, title: Option<&str>) -> ClaudeSessionSummary {
        ClaudeSessionSummary {
            session_id: id.to_string(),
            config_dir: std::path::PathBuf::from("/claude-import-store"),
            cwd: cwd.to_string(),
            title: title.map(str::to_string),
            last_modified_ms: 0,
            cwd_exists: true,
        }
    }

    #[test]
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
        let mut switched = Instance::new("e", "/p");
        switched.agent_switch_undo = Some(Box::new(crate::session::AgentSwitchUndo {
            agent_session_id: Some("id-5".to_string()),
            acp_session_id: Some("id-6".to_string()),
            resume_intent: ResumeIntent::Use("id-7".to_string()),
            ..Default::default()
        }));
        let instances = vec![by_resume, by_observed, by_structured, fresh, switched];

        for (id, claimed) in [
            ("id-1", true),
            ("id-2", true),
            ("id-3", true),
            ("id-4", false),
            ("id-5", true),
            ("id-6", true),
            ("id-7", true),
        ] {
            assert_eq!(already_imported(&instances, id), claimed, "{id}");
        }
    }
}
