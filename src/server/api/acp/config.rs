//! Session mode and config-option selectors.

use serde::Deserialize;

use crate::acp::state::ConfigOptionCategory;
use crate::acp::state::MODEL_CONFIG_CATEGORY;

use super::*;

#[derive(Debug, Deserialize)]
pub struct SetModeRequest {
    pub mode_id: String,
}

#[derive(Debug, Deserialize)]
pub struct SetConfigOptionRequest {
    pub config_id: String,
    pub value: String,
}

/// Tally plan-mode adoption. `"plan"` is the plan value on both the mode and
/// the config-option channel, and no other category uses it.
fn count_plan_mode(state: &AppState, value: &str) {
    if value == "plan" {
        crate::telemetry::consent::bump(&state.telemetry_structured.plan_mode_seen);
    }
}

pub async fn acp_set_mode(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    req: Result<Json<SetModeRequest>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    if let Some(resp) = read_only_block(&state) {
        return resp;
    }
    if let Some(resp) = cityhall_block(&state) {
        return resp;
    }
    let Json(req) = match req {
        Ok(j) => j,
        Err(rej) => return rej.into_response(),
    };
    let Some(_submission) = state
        .session_service
        .prompt_submission_for_session(&id)
        .await
    else {
        return session_not_found();
    };
    match state.acp_supervisor.set_mode(&id, &req.mode_id).await {
        Ok(()) => {
            tracing::info!(
                target: "acp.protocol",
                session = %id,
                mode_id = %req.mode_id,
                "mode set"
            );
            count_plan_mode(&state, &req.mode_id);
            StatusCode::ACCEPTED.into_response()
        }
        Err(e) => supervisor_error_response("set_mode failed", &e),
    }
}

/// The persisted `Instance` field a config-option pick writes back to, so the
/// pick survives a worker respawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PersistedSelector {
    Model,
    Mode,
    ThoughtLevel,
}

impl PersistedSelector {
    fn field(self) -> &'static str {
        match self {
            Self::Model => "agent_model",
            Self::Mode => "acp_mode_id",
            Self::ThoughtLevel => "acp_effort",
        }
    }

    fn apply(self, inst: &mut crate::session::Instance, value: String) {
        match self {
            Self::Model => inst.agent_model = Some(value),
            Self::Mode => inst.acp_mode_id = Some(value),
            Self::ThoughtLevel => inst.acp_effort = Some(value),
        }
    }
}

/// Write a picked value to disk, then to memory (read by the reconciler). Memory
/// is untouched on failure so it keeps matching the stored row.
async fn persist_selector(
    state: &Arc<AppState>,
    id: &str,
    selector: PersistedSelector,
    value: &str,
) -> anyhow::Result<()> {
    persist_with(state, id, |inst| selector.apply(inst, value.to_string())).await
}

async fn persist_with(
    state: &Arc<AppState>,
    id: &str,
    apply: impl Fn(&mut crate::session::Instance),
) -> anyhow::Result<()> {
    let _reload = state.session_service.disk_mutation_guard().await;
    let profile = {
        let instances = state.instances.read().await;
        let Some(inst) = instances.iter().find(|i| i.id == id) else {
            return Ok(());
        };
        inst.source_profile.clone()
    };
    crate::session::Storage::new(&profile, state.file_watch.clone())?.update(
        |instances, _groups| {
            if let Some(inst) = instances.iter_mut().find(|i| i.id == id) {
                apply(inst);
            }
            Ok(())
        },
    )?;
    let mut instances = state.instances.write().await;
    if let Some(inst) = instances.iter_mut().find(|i| i.id == id) {
        apply(inst);
        state
            .mutation_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    Ok(())
}

/// The key the session's agent is recorded under in the option catalog.
async fn catalog_agent(state: &Arc<AppState>, id: &str) -> Option<String> {
    let instances = state.instances.read().await;
    instances.iter().find(|i| i.id == id).map(|i| {
        i.agent_name
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(i.tool.as_str())
            .to_string()
    })
}

/// The category `config_id` has for this session. Its own advertised options
/// win because the agent-wide catalog is replaced by whichever session
/// reported last; the catalog covers a session with no options yet.
async fn config_option_category(
    state: &Arc<AppState>,
    id: &str,
    config_id: &str,
) -> Option<ConfigOptionCategory> {
    let own = state
        .session_service
        .fold_control_state(id)
        .await
        .config_options;
    if !own.is_empty() {
        return own
            .into_iter()
            .find(|opt| opt.id == config_id)
            .map(|opt| opt.category);
    }
    let agent = catalog_agent(state, id).await?;
    crate::acp::option_catalog::load()
        .agents
        .get(&agent)
        .into_iter()
        .flat_map(|entry| entry.options.iter())
        .find(|opt| opt.id == config_id)
        .map(|opt| opt.category.clone())
}

/// Whether the session has no worker and its next one starts with the stored
/// picks. A runner that a previous Daemon left is attached as it is.
async fn next_worker_takes_picks(state: &AppState, id: &str) -> bool {
    let instances = state.instances.read().await;
    instances.iter().any(|i| i.id == id && i.is_structured())
        && !state.acp_supervisor.has_unstopped_worker(id)
}

/// Show a pick that no worker is there to confirm.
async fn show_pick(state: &AppState, id: &str, config_id: &str, value: &str) {
    let fold = state.session_service.fold_control_state(id).await;
    let mut options = fold.config_options;
    if let Some(option) = options.iter_mut().find(|opt| opt.id == config_id) {
        option.current_value = value.to_string();
        state.acp_supervisor.publish_config_options(id, options);
    }
}

/// Set a selector via ACP `session/set_config_option` (#1403). Rejection
/// surfaces as a `ConfigOptionSwitchFailed` event, not an HTTP error. With no
/// worker, a model or effort is stored for the next one.
pub async fn acp_set_config_option(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    req: Result<Json<SetConfigOptionRequest>, axum::extract::rejection::JsonRejection>,
) -> impl IntoResponse {
    if let Some(resp) = read_only_block(&state) {
        return resp;
    }
    if let Some(resp) = cityhall_block(&state) {
        return resp;
    }
    let Json(req) = match req {
        Ok(j) => j,
        Err(rej) => return rej.into_response(),
    };
    let Some(_submission) = state
        .session_service
        .prompt_submission_for_session(&id)
        .await
    else {
        return session_not_found();
    };
    // Respawns reuse persisted selector picks.
    let mut is_model_config = false;
    let selector = if req.config_id == "model" {
        Some(PersistedSelector::Model)
    } else {
        match config_option_category(&state, &id, &req.config_id).await {
            Some(ConfigOptionCategory::Model) => Some(PersistedSelector::Model),
            Some(ConfigOptionCategory::Mode) => Some(PersistedSelector::Mode),
            Some(ConfigOptionCategory::ThoughtLevel) => Some(PersistedSelector::ThoughtLevel),
            Some(ConfigOptionCategory::Other(c)) => {
                is_model_config = c == MODEL_CONFIG_CATEGORY;
                None
            }
            None => None,
        }
    };
    // The adapter rejects a bad effort only after the pick is stored, so an
    // unknown value must not get that far. No cached choices means accept.
    if selector == Some(PersistedSelector::ThoughtLevel) {
        let agent = catalog_agent(&state, &id).await.unwrap_or_default();
        let choices = crate::acp::option_catalog::thought_level_choices(&agent);
        if !choices.is_empty() && !choices.contains(&req.value) {
            return super::super::api_error(
                StatusCode::BAD_REQUEST,
                "invalid_effort",
                format!(
                    "unknown effort {:?}; expected one of: {}",
                    req.value,
                    choices.join(", ")
                ),
            );
        }
    }
    let send = || {
        state
            .acp_supervisor
            .set_config_option(&id, &req.config_id, &req.value, is_model_config)
    };
    let mut waits_for_worker = false;
    if let Err(e) = send().await {
        waits_for_worker = matches!(e, SupervisorError::UnknownSession(_))
            && matches!(
                selector,
                Some(PersistedSelector::Model | PersistedSelector::ThoughtLevel)
            )
            && next_worker_takes_picks(&state, &id).await;
        if !waits_for_worker {
            return supervisor_error_response("set_config_option failed", &e);
        }
    }
    if let Some(selector) = selector {
        if let Err(e) = persist_selector(&state, &id, selector, &req.value).await {
            return persist_failure_response(
                &state,
                &id,
                &format!("config-option pick for {}", selector.field()),
                &e,
            )
            .await;
        }
        if selector == PersistedSelector::Model {
            state
                .acp_supervisor
                .refresh_cached_model(&id, &req.value)
                .await;
        }
    }
    if waits_for_worker {
        // A worker that began to start before the save may have read the old pick.
        match send().await {
            Ok(()) => {}
            Err(SupervisorError::UnknownSession(_)) => {
                show_pick(&state, &id, &req.config_id, &req.value).await;
            }
            Err(e) => return supervisor_error_response("set_config_option failed", &e),
        }
    }
    if is_model_config {
        let (config_id, value) = (req.config_id.clone(), req.value.clone());
        if let Err(e) = persist_with(&state, &id, |inst| {
            inst.acp_model_config
                .insert(config_id.clone(), value.clone());
        })
        .await
        {
            return persist_failure_response(
                &state,
                &id,
                &format!("config-option pick for acp_model_config.{}", req.config_id),
                &e,
            )
            .await;
        }
        state
            .acp_supervisor
            .refresh_cached_model_config(&id, &req.config_id, &req.value)
            .await;
    }
    tracing::info!(
        target: "acp.protocol",
        session = %id,
        config_id = %req.config_id,
        value = %req.value,
        "config option set"
    );
    count_plan_mode(&state, &req.value);
    StatusCode::ACCEPTED.into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::state::{ConfigOptionChoice, ConfigOptionDescriptor};
    use crate::session::test_support::isolate_app_dir;

    /// The reconciler's per-process state across ticks.
    #[derive(Default)]
    struct ReconcilerTick {
        attempted: std::collections::HashSet<String>,
        respawn_history: std::collections::HashMap<String, Vec<std::time::Instant>>,
        parked: std::collections::HashSet<String>,
        capacity_deferred: std::collections::HashSet<String>,
        stop_notified: std::collections::HashSet<String>,
    }

    impl ReconcilerTick {
        async fn run(&mut self, state: &Arc<AppState>) {
            let now = Some(std::time::Instant::now());
            let mut cadence = crate::server::acp_reconciler::ReapCadence {
                idle: now,
                rate_limit: now,
                terminal_repair: now,
            };
            crate::server::acp_reconciler::reconcile_acp_workers(
                state,
                &mut self.attempted,
                &mut cadence,
                &mut self.respawn_history,
                &mut self.parked,
                &mut self.capacity_deferred,
                &mut self.stop_notified,
            )
            .await;
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn persist_selector_updates_memory_and_storage() {
        let cases = [
            (PersistedSelector::Model, "claude-sonnet-5"),
            (PersistedSelector::Mode, "agent-full-access"),
            (PersistedSelector::ThoughtLevel, "high"),
        ];
        for (selector, value) in cases {
            let _tmp = isolate_app_dir();
            let mut inst = crate::session::Instance::new("t", "/tmp");
            inst.source_profile = "default".to_string();
            inst.agent_model = Some("claude-sonnet-4-6".to_string());
            let id = inst.id.clone();
            let seed = inst.clone();
            crate::session::Storage::new_unwatched("default")
                .unwrap()
                .update(|instances, _groups| {
                    instances.push(seed);
                    Ok(())
                })
                .unwrap();

            let stale = inst.clone();
            let state = crate::server::test_support::build_test_app_state(vec![inst]);
            let read_epoch = state
                .mutation_epoch
                .load(std::sync::atomic::Ordering::SeqCst);
            let metadata = state.canonical_metadata.read().await.clone();
            persist_selector(&state, &id, selector, value)
                .await
                .unwrap();
            crate::server::reload::reload_state_instances_from_disk(
                &state,
                (vec![stale]).into(),
                vec![],
                crate::server::state::StatusSource::DiskOnly,
                read_epoch,
                Ok(metadata),
                std::collections::HashMap::new(),
            )
            .await;

            let field = |inst: &crate::session::Instance| match selector {
                PersistedSelector::Model => inst.agent_model.clone(),
                PersistedSelector::Mode => inst.acp_mode_id.clone(),
                PersistedSelector::ThoughtLevel => inst.acp_effort.clone(),
            };
            assert_eq!(
                field(&state.instances.read().await[0]).as_deref(),
                Some(value),
                "a stale reload must not replace the selector"
            );
            let reloaded = crate::session::Storage::new_unwatched("default")
                .unwrap()
                .load()
                .unwrap();
            let on_disk = reloaded.iter().find(|i| i.id == id).unwrap();
            assert_eq!(field(on_disk).as_deref(), Some(value), "{selector:?}");
            let storage = crate::session::Storage::new_unwatched("default").unwrap();
            storage
                .update(|rows, _| {
                    rows.iter_mut().find(|row| row.id == id).unwrap().title =
                        "accepted fresh reload".into();
                    Ok(())
                })
                .unwrap();
            let epoch = state
                .mutation_epoch
                .load(std::sync::atomic::Ordering::SeqCst);
            let (fresh, fresh_metadata) =
                crate::server::reload::load_profiles_for_reload(&state.file_watch);
            crate::server::reload::reload_state_instances_from_disk(
                &state,
                fresh,
                vec![],
                crate::server::state::StatusSource::DiskOnly,
                epoch,
                fresh_metadata,
                Default::default(),
            )
            .await;
            let live = state.instances.read().await;
            assert_eq!(live[0].title, "accepted fresh reload");
            assert_eq!(field(&live[0]).as_deref(), Some(value));
        }
    }

    /// The write fails on a valid stored row (not an unopenable profile): the
    /// 500 leaves both stores on the old pick and stops the worker, which the
    /// reconciler then brings back, so the retry after recovery lands in both.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_pick_write_failing_on_a_valid_row_recovers_on_retry() {
        use crate::server::test_support as support;
        let _tmp = isolate_app_dir();
        let project = tempfile::tempdir().unwrap();
        let mut inst = crate::session::Instance::new("t", project.path().to_str().unwrap());
        inst.view = crate::session::View::Structured;
        inst.status = crate::session::Status::Idle;
        inst.source_profile = "default".to_string();
        inst.agent_name = Some("claude".to_string());
        inst.agent_model = Some("old-model".to_string());
        let id = inst.id.clone();
        support::seed_instances_on_disk_for_test("default", vec![inst.clone()]);
        let state =
            support::build_test_app_state_with_launcher(vec![inst], support::succeeding_launcher());
        support::refresh_canonical_metadata_for_test(&state).await;
        let pick = || async {
            acp_set_config_option(
                State(state.clone()),
                Path(id.clone()),
                Ok(Json(SetConfigOptionRequest {
                    config_id: "model".to_string(),
                    value: "new-model".to_string(),
                })),
            )
            .await
            .into_response()
        };
        let mut tick = ReconcilerTick::default();
        let running = || async {
            state.acp_supervisor.worker_state(&id).await == crate::daemon::AcpWorkerState::Running
        };

        tick.run(&state).await;
        assert!(running().await, "the reconciler starts the worker");
        let failure = support::fail_session_writes_for_test("default");
        assert_eq!(pick().await.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(!running().await);
        assert_eq!(
            state.instances.read().await[0].agent_model.as_deref(),
            Some("old-model")
        );
        assert_eq!(
            support::load_instances_from_disk_for_test("default")[0]
                .agent_model
                .as_deref(),
            Some("old-model")
        );

        drop(failure);
        tick.run(&state).await;
        assert!(running().await, "the stopped worker is respawned");
        assert_eq!(pick().await.status(), StatusCode::ACCEPTED);
        assert_eq!(
            state.instances.read().await[0].agent_model.as_deref(),
            Some("new-model")
        );
        assert_eq!(
            support::load_instances_from_disk_for_test("default")[0]
                .agent_model
                .as_deref(),
            Some("new-model")
        );
    }

    /// An unknown effort is refused before the worker or storage see it. A
    /// known one, or any value with no cached choices, is stored and shown
    /// while the session has no worker. A mode still needs one.
    #[tokio::test]
    #[serial_test::serial]
    async fn unknown_effort_is_rejected_before_it_is_sent_or_stored() {
        let _tmp = isolate_app_dir();
        let option = |category, values: &[&str]| ConfigOptionDescriptor {
            id: "effort".to_string(),
            name: "effort".to_string(),
            description: None,
            category,
            current_value: String::new(),
            options: values
                .iter()
                .map(|v| ConfigOptionChoice {
                    value: v.to_string(),
                    name: v.to_string(),
                    description: None,
                })
                .collect(),
        };
        crate::acp::option_catalog::record(
            "codex",
            &[option(ConfigOptionCategory::ThoughtLevel, &["low", "high"])],
            "2026-07-24T00:00:00Z".to_string(),
        )
        .unwrap();
        crate::acp::option_catalog::record(
            "claude",
            &[option(ConfigOptionCategory::ThoughtLevel, &[])],
            "2026-07-24T00:00:00Z".to_string(),
        )
        .unwrap();

        let thought_level = ConfigOptionCategory::ThoughtLevel;
        for (agent, category, value, expected) in [
            ("codex", &thought_level, "hgih", StatusCode::BAD_REQUEST),
            ("codex", &thought_level, "high", StatusCode::ACCEPTED),
            ("claude", &thought_level, "anything", StatusCode::ACCEPTED),
            ("claude", &ConfigOptionCategory::Mode, "plan", StatusCode::NOT_FOUND),
        ] {
            let mut inst = crate::session::Instance::new(agent, "/tmp");
            inst.agent_name = Some(agent.to_string());
            inst.view = crate::session::View::Structured;
            let id = inst.id.clone();
            let state = crate::server::test_support::build_test_app_state(vec![inst]);
            state
                .acp_supervisor
                .publish_config_options(&id, vec![option(category.clone(), &["low", "high"])]);
            let resp = acp_set_config_option(
                State(state.clone()),
                Path(id.clone()),
                Ok(Json(SetConfigOptionRequest {
                    config_id: "effort".to_string(),
                    value: value.to_string(),
                })),
            )
            .await
            .into_response();
            assert_eq!(resp.status(), expected, "{agent} {value}");
            let kept = (expected == StatusCode::ACCEPTED).then_some(value);
            let stored = state.instances.read().await[0].acp_effort.clone();
            assert_eq!(stored.as_deref(), kept, "{agent} {value}");
            let shown = state.session_service.fold_control_state(&id).await;
            assert_eq!(
                shown.config_options[0].current_value,
                kept.unwrap_or_default()
            );
        }
    }

    /// Only an option the catalog files under `model_config` is stored for
    /// respawn.
    #[tokio::test]
    #[serial_test::serial]
    async fn model_config_pick_is_stored_for_respawn() {
        let _tmp = isolate_app_dir();
        let option = |id: &str, category| ConfigOptionDescriptor {
            id: id.to_string(),
            name: id.to_string(),
            description: None,
            category,
            current_value: String::new(),
            options: vec![],
        };
        crate::acp::option_catalog::record(
            "claude",
            &[
                option(
                    "fast",
                    ConfigOptionCategory::Other(MODEL_CONFIG_CATEGORY.into()),
                ),
                option("other", ConfigOptionCategory::Other("misc".into())),
            ],
            "2026-07-24T00:00:00Z".to_string(),
        )
        .unwrap();

        let mut inst = crate::session::Instance::new("claude", "/tmp");
        inst.agent_name = Some("claude".to_string());
        let id = inst.id.clone();
        let state = crate::server::test_support::build_test_app_state(vec![inst]);
        state
            .acp_supervisor
            .test_insert_worker_cmd_recording(&id)
            .await;
        for config_id in ["other", "fast"] {
            let resp = acp_set_config_option(
                State(state.clone()),
                Path(id.clone()),
                Ok(Json(SetConfigOptionRequest {
                    config_id: config_id.to_string(),
                    value: "on".to_string(),
                })),
            )
            .await
            .into_response();
            assert_eq!(resp.status(), StatusCode::ACCEPTED, "{config_id}");
        }
        let stored = state.instances.read().await[0].acp_model_config.clone();
        assert_eq!(
            stored.into_iter().collect::<Vec<_>>(),
            vec![("fast".to_string(), "on".to_string())]
        );
    }
}
