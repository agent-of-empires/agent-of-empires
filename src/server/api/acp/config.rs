//! Session mode and config-option selectors.

use serde::Deserialize;

use crate::acp::state::MODEL_CONFIG_CATEGORY;
use crate::acp::state::{ConfigOptionCategory, ConfigOptionChoice, ConfigOptionDescriptor, Event};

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
    stopped: bool,
) -> anyhow::Result<()> {
    let apply = |inst: &mut crate::session::Instance| selector.apply(inst, value.to_string());
    persist_with(state, id, stopped, apply).await
}

/// With no worker, the stored row is all that keeps the pick, so `stopped` requires it.
async fn persist_with(
    state: &Arc<AppState>,
    id: &str,
    stopped: bool,
    apply: impl Fn(&mut crate::session::Instance),
) -> anyhow::Result<()> {
    let _reload = state.session_service.disk_mutation_guard().await;
    let profile = {
        let instances = state.instances.read().await;
        let Some(inst) = instances.iter().find(|i| i.id == id) else {
            anyhow::ensure!(!stopped, "the Session is gone");
            return Ok(());
        };
        inst.source_profile.clone()
    };
    crate::session::Storage::new(&profile, state.file_watch.clone())?.update(
        |instances, _groups| {
            let stored = instances.iter_mut().find(|i| i.id == id).map(&apply);
            let kept = stored.is_some() || !stopped;
            anyhow::ensure!(kept, "the Session has no stored row");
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

/// The option `config_id` names for this session. Its own advertised options
/// win because the agent-wide catalog is replaced by whichever session
/// reported last; the catalog covers a session with no options yet.
async fn config_option(
    state: &Arc<AppState>,
    id: &str,
    config_id: &str,
) -> Option<ConfigOptionDescriptor> {
    let own = state
        .session_service
        .fold_control_state(id)
        .await
        .config_options;
    if !own.is_empty() {
        return own.into_iter().find(|opt| opt.id == config_id);
    }
    let agent = catalog_agent(state, id).await?;
    crate::acp::option_catalog::load()
        .agents
        .get(&agent)
        .into_iter()
        .flat_map(|entry| entry.options.iter())
        .find(|opt| opt.id == config_id)
        .cloned()
}

/// Whether the session has no worker, not even one starting, and its next one
/// starts with the stored picks. A runner that a previous Daemon left is
/// attached as it is, an unfinished create overwrites the row, and a requested
/// launch may have read the picks before a hook of its own. A worker record
/// that can't be read may belong to such a runner.
async fn next_worker_takes_picks(state: &Arc<AppState>, id: &str) -> bool {
    super::super::find_instance(state, id)
        .await
        .is_some_and(|i| i.is_structured() && i.launch_is_finalized())
        && state.acp_supervisor.worker_state(id).await == crate::daemon::AcpWorkerState::Absent
        && !state.acp_supervisor.launch_requested(id)
        && no_runner_left(id).await
}

async fn no_runner_left(id: &str) -> bool {
    use crate::process::worker_registry::{is_record_executing, load_strict};
    let id = id.to_string();
    tokio::task::spawn_blocking(move || match load_strict(&id) {
        Ok(None) => true,
        // A process that can't be identified may be the runner.
        Ok(Some(left)) => {
            crate::process::process_birth_identity(left.pid).is_ok() && !is_record_executing(&left)
        }
        Err(_) => false,
    })
    .await
    .unwrap_or(false)
}

/// The refusal for a model that the next worker would replace with the pinned one.
async fn pinned_model_refusal(state: &Arc<AppState>, id: &str, model: &str) -> Option<Response> {
    let instance = super::super::find_instance(state, id).await?;
    let (agent, config) = tokio::task::spawn_blocking(move || {
        crate::server::session_spawn::spawn_defaults_agent(&instance)
    })
    .await
    .ok()?;
    let pinned = config.acp.pinned_model_for(&agent)?;
    (pinned != model).then(|| {
        super::super::text_error_with_code_header(
            crate::daemon::ApiErrorCode::ModelPinned,
            format!("The model is pinned to {pinned} in Agent defaults; change it there."),
        )
    })
}

/// Show a pick that no worker is there to confirm. False if it couldn't be.
async fn show_pick(state: &Arc<AppState>, id: &str, config_id: &str, value: &str) -> bool {
    let supervisor = &state.acp_supervisor;
    // An event that lands in between is folded on the next try.
    for _ in 0..5 {
        let Some(seq) = supervisor.settled_seq(id) else {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            continue;
        };
        let flushing = Arc::clone(supervisor);
        let _ = tokio::task::spawn_blocking(move || flushing.flush_events()).await;
        let Some(fold) = state.session_service.try_fold_control_state(id).await else {
            return false;
        };
        let mut options = fold.config_options;
        let Some(option) = options.iter_mut().find(|opt| opt.id == config_id) else {
            return true;
        };
        option.current_value = value.to_string();
        // The dashboard names the current value by its choice. No choices means any is taken.
        let choices = &mut option.options;
        if !choices.is_empty() && !choices.iter().any(|choice| choice.value == value) {
            choices.push(ConfigOptionChoice {
                value: value.to_string(),
                name: value.to_string(),
                description: None,
            });
        }
        let event = Event::ConfigOptionsUpdated { options };
        if let Some(stored) = supervisor.try_publish_if_seq(id, &event, seq) {
            return stored;
        }
    }
    false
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
    let option = config_option(&state, &id, &req.config_id).await;
    let selector = if req.config_id == "model" {
        Some(PersistedSelector::Model)
    } else {
        match option.as_ref().map(|opt| opt.category.clone()) {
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
        let offered = option.into_iter().flat_map(|opt| opt.options);
        let mut choices: Vec<String> = offered.map(|choice| choice.value).collect();
        if choices.is_empty() {
            let agent = catalog_agent(&state, &id).await.unwrap_or_default();
            choices = crate::acp::option_catalog::thought_level_choices(&agent);
        }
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
    let mut stopped = None;
    if let Err(e) = send().await {
        let kept = matches!(
            selector,
            Some(PersistedSelector::Model | PersistedSelector::ThoughtLevel)
        );
        if !(kept && matches!(e, SupervisorError::UnknownSession(_))) {
            return supervisor_error_response("set_config_option failed", &e);
        }
        // A start reads the stored picks under this lock.
        let guard = state.instance_lock(&id).await.lock_owned().await;
        if next_worker_takes_picks(&state, &id).await {
            if selector == Some(PersistedSelector::Model) {
                // No agent could be started with it.
                if req.value.contains('\0') {
                    let text = "This model's name has a character that can't be used. Your choice \
                                wasn't saved. Pick another model.";
                    return (StatusCode::BAD_REQUEST, text).into_response();
                }
                if let Some(refused) = pinned_model_refusal(&state, &id, &req.value).await {
                    return refused;
                }
            }
            stopped = Some(guard);
        } else {
            drop(guard);
            if let Err(e) = send().await {
                return supervisor_error_response("set_config_option failed", &e);
            }
        }
    }
    if let Some(selector) = selector {
        let saved = persist_selector(&state, &id, selector, &req.value, stopped.is_some());
        if let Err(e) = saved.await {
            if stopped.is_some() {
                tracing::error!(
                    target: "http.api.acp",
                    session = %id,
                    "failed to save the {} picked while stopped: {e:#}",
                    selector.field()
                );
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Your choice may not be saved. Try again.",
                )
                    .into_response();
            }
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
    if let Some(_guard) = stopped {
        if !show_pick(&state, &id, &req.config_id, &req.value).await {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Your choice is saved for the next start, but AoE couldn't show it here yet.",
            )
                .into_response();
        }
    }
    if is_model_config {
        let (config_id, value) = (req.config_id.clone(), req.value.clone());
        if let Err(e) = persist_with(&state, &id, false, |inst| {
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
    use crate::server::test_support as support;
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
                ..Default::default()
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
            persist_selector(&state, &id, selector, value, false)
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

    fn effort_option(category: ConfigOptionCategory, values: &[&str]) -> ConfigOptionDescriptor {
        ConfigOptionDescriptor {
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
        }
    }

    async fn stopped_session(agent: &str, own: Vec<ConfigOptionDescriptor>) -> Arc<AppState> {
        let mut inst = crate::session::Instance::new(agent, "/tmp");
        inst.agent_name = Some(agent.to_string());
        inst.view = crate::session::View::Structured;
        let id = inst.id.clone();
        let state = support::build_native_test_app_state(vec![inst]).await;
        if !own.is_empty() {
            let event = Event::ConfigOptionsUpdated { options: own };
            assert!(state.acp_supervisor.publish_if_seq(&id, &event, 0));
        }
        state
    }

    async fn pick(state: &Arc<AppState>, config_id: &str, value: &str) -> StatusCode {
        answer(state, config_id, value).await.0
    }

    async fn answer(state: &Arc<AppState>, config_id: &str, value: &str) -> (StatusCode, String) {
        let id = state.instances.read().await[0].id.clone();
        let req = SetConfigOptionRequest {
            config_id: config_id.to_string(),
            value: value.to_string(),
        };
        let response = acp_set_config_option(State(state.clone()), Path(id), Ok(Json(req)))
            .await
            .into_response();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 4096).await;
        (status, String::from_utf8(body.unwrap().to_vec()).unwrap())
    }

    /// With no worker, a known effort, or any value with no known choices, is
    /// stored and shown for the next one. An unknown effort is refused, by the
    /// session's own choices first. A mode still needs a worker.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_stopped_session_keeps_a_known_effort_for_its_next_worker() {
        let _tmp = isolate_app_dir();
        let effort = |values: &[&str]| effort_option(ConfigOptionCategory::ThoughtLevel, values);
        for (agent, values) in [("codex", &["low", "high"][..]), ("claude", &[])] {
            let now = "2026-07-24T00:00:00Z".to_string();
            crate::acp::option_catalog::record(agent, &[effort(values)], now).unwrap();
        }
        let own_max = || Some(effort(&["max"]));
        let unlisted = Some(effort(&[]));
        let mode = effort_option(ConfigOptionCategory::Mode, &["plan"]);

        for (agent, own, value, expected) in [
            ("codex", None, "hgih", StatusCode::BAD_REQUEST),
            ("codex", None, "high", StatusCode::ACCEPTED),
            ("codex", own_max(), "high", StatusCode::BAD_REQUEST),
            ("codex", own_max(), "max", StatusCode::ACCEPTED),
            ("claude", unlisted, "anything", StatusCode::ACCEPTED),
            ("claude", Some(mode), "plan", StatusCode::NOT_FOUND),
        ] {
            let shows = own.is_some();
            let state = stopped_session(agent, own.into_iter().collect()).await;
            let answer = pick(&state, "effort", value).await;
            assert_eq!(answer, expected, "{agent} {value}");

            let kept = (expected == StatusCode::ACCEPTED).then_some(value);
            let row = support::load_instances_from_disk_for_test("default").remove(0);
            assert_eq!(row.acp_effort.as_deref(), kept, "{agent} {value}");
            if shows {
                let fold = state.session_service.fold_control_state(&row.id).await;
                let shown = &fold.config_options[0].current_value;
                assert_eq!(shown, kept.unwrap_or_default());
            }
        }

        // An agent can take a model that it doesn't list.
        let mut model = effort_option(ConfigOptionCategory::Model, &["listed"]);
        model.id = "model".into();
        let state = stopped_session("claude", vec![model]).await;
        assert_eq!(pick(&state, "model", "a\0b").await, StatusCode::BAD_REQUEST);
        assert_eq!(pick(&state, "model", "other").await, StatusCode::ACCEPTED);
        let id = state.instances.read().await[0].id.clone();
        let fold = state.session_service.fold_control_state(&id).await;
        let shown = &fold.config_options[0];
        assert_eq!(shown.current_value, "other");
        assert_eq!(shown.options.last().unwrap().value, "other");
    }

    /// A pick that the next worker may not use is an error in plain text, as
    /// the dashboard shows it. A failed save starts no worker.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_stopped_session_refuses_a_pinned_model_and_reports_a_failed_save() {
        let _tmp = isolate_app_dir();
        let state = stopped_session("claude", Vec::new()).await;
        {
            let _failure = support::fail_session_writes_for_test("default");
            let (status, text) = answer(&state, "model", "other").await;
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
            assert!(text.starts_with("Your choice may not be saved"), "{text}");
            assert!(state.acp_supervisor.take_respawn_requests().is_empty());
        }
        let path = crate::session::get_app_dir().unwrap().join("config.toml");
        let config = "[acp.acp_defaults.claude]\nmodel = \"pinned\"\npin_model = true\n";
        std::fs::write(path, config).unwrap();
        let (status, text) = answer(&state, "model", "other").await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(text.starts_with("The model is pinned"), "{text}");
        assert_eq!(state.instances.read().await[0].agent_model, None);

        let id = state.instances.read().await[0].id.clone();
        let launch = state.acp_supervisor.begin_spawn_request(&id);
        assert_eq!(pick(&state, "model", "pinned").await, StatusCode::NOT_FOUND);
        drop(launch);
        let record = crate::process::worker_registry::record_path(&id).unwrap();
        std::fs::write(&record, "{").unwrap();
        assert_eq!(pick(&state, "model", "pinned").await, StatusCode::NOT_FOUND);
        std::fs::remove_file(&record).unwrap();
        crate::acp::supervisor::test_support::save_agent_record(&id, "claude", false);
        assert_eq!(pick(&state, "model", "pinned").await, StatusCode::NOT_FOUND);
        std::fs::remove_file(record).unwrap();
        assert_eq!(pick(&state, "model", "pinned").await, StatusCode::ACCEPTED);

        // A row that can't be read is passed over, so nothing would keep the pick.
        let storage = crate::session::Storage::new("default", state.file_watch.clone()).unwrap();
        storage
            .update(|rows, _| {
                rows.clear();
                Ok(())
            })
            .unwrap();
        let (status, text) = answer(&state, "model", "pinned").await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(text.starts_with("Your choice may not be saved"), "{text}");
    }

    /// The answer reports a pick that couldn't be shown. No agent failed to start.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_pick_that_cannot_be_shown_is_no_startup_error() {
        let _tmp = isolate_app_dir();
        let effort = effort_option(ConfigOptionCategory::ThoughtLevel, &["low", "high"]);
        let state = stopped_session("claude", vec![effort]).await;
        let mut frames = state.acp_events_tx.subscribe();
        state.acp_event_store.test_set_writes_failing(true);
        let (status, text) = answer(&state, "effort", "high").await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(text.starts_with("Your choice is saved"), "{text}");
        assert!(frames.try_recv().is_err());
        let row = &state.instances.read().await[0];
        assert_eq!(row.acp_effort.as_deref(), Some("high"));
        assert_eq!(state.acp_supervisor.settled_seq(&row.id), Some(2));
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
