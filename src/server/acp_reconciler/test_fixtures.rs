use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use super::{reconcile_acp_workers, ReapCadence};
use crate::acp::state::StartupCause;
use crate::acp::Event;
use crate::server::AppState;
use crate::session::test_support::AppDirGuard;
use crate::session::{Instance, View};

/// A structured instance with a bogus agent, so a spawn fails fast with
/// `UnknownAgent` before any process work.
pub(super) fn structured_instance(id: &str, project_path: &str) -> Instance {
    let mut inst = Instance::new(id, project_path);
    inst.id = id.to_string();
    inst.source_profile = "default".into();
    inst.runtime = View::Structured;
    inst.agent_name = Some("aoe-no-such-agent-1027".to_string());
    inst
}

/// App state with one structured session, under an isolated app dir so the
/// worker registry cannot see real entries.
pub(super) fn test_state(id: &str) -> (AppDirGuard, Arc<AppState>, tempfile::TempDir) {
    let home = crate::session::test_support::isolate_app_dir();
    let project = tempfile::TempDir::new().unwrap();
    let inst = structured_instance(id, &project.path().to_string_lossy());
    crate::server::test_support::seed_instances_on_disk_for_test(
        &inst.source_profile,
        vec![inst.clone()],
    );
    let state = crate::server::test_support::build_test_app_state(vec![inst]);
    (home, state, project)
}

pub(super) fn enable_auto_resume(enabled: bool) {
    crate::session::config::update_config(|config| {
        config.acp.rate_limit_auto_resume = enabled;
    })
    .expect("write isolated config");
}

pub(super) fn queued_prompt() -> crate::daemon::QueuedPromptEntry {
    crate::daemon::QueuedPromptEntry {
        id: "q-1".to_string(),
        seq: 1,
        text: "queued while busy".to_string(),
        attachments: Vec::new(),
        created_at: crate::time::Timestamp::now().to_rfc3339(),
        origin_device: None,
        origin_plugin: None,
        origin_plugin_turn: false,
        origin_session: None,
        origin: crate::daemon::PromptOrigin::Unknown,
    }
}

/// The reconciler's per-process state across ticks.
#[derive(Default)]
pub(super) struct Tick {
    pub(super) attempted: HashSet<String>,
    pub(super) respawn_history: HashMap<String, Vec<Instant>>,
    pub(super) parked: HashSet<String>,
    pub(super) resume_deferred: HashMap<String, super::ResumeDeferral>,
    pub(super) stop_notified: HashSet<String>,
    pub(super) idle_and_terminal_due: bool,
}

impl Tick {
    /// Runs one tick with the cadence-gated passes sitting out.
    pub(super) async fn run(&mut self, state: &Arc<AppState>) {
        self.run_with_rate_limit_pass(state, Some(Instant::now()))
            .await;
    }

    /// Runs one tick in which the rate-limit auto-resume pass is due.
    pub(super) async fn run_with_rate_limit_pass_due(&mut self, state: &Arc<AppState>) {
        self.run_with_rate_limit_pass(state, None).await;
    }

    async fn run_with_rate_limit_pass(
        &mut self,
        state: &Arc<AppState>,
        rate_limit: Option<Instant>,
    ) {
        let now = (!self.idle_and_terminal_due).then(Instant::now);
        let mut cadence = ReapCadence {
            idle: now,
            rate_limit,
            terminal_repair: now,
            ..Default::default()
        };
        reconcile_acp_workers(
            state,
            &mut self.attempted,
            &mut cadence,
            &mut self.respawn_history,
            &mut self.parked,
            &mut self.resume_deferred,
            &mut self.stop_notified,
        )
        .await;
    }
}

fn count_startup_errors(state: &AppState, id: &str, filter: impl Fn(&str) -> bool) -> usize {
    state
        .acp_event_store
        .replay_from(id, 0).expect("read retained events")
        .into_iter()
        .filter(|stored| matches!(stored.event.as_ref(), Event::AgentStartupError { message, .. } if filter(message)))
        .count()
}

pub(super) fn startup_errors_matching(state: &AppState, id: &str, text: &str) -> usize {
    count_startup_errors(state, id, |message| message.contains(text))
}

pub(super) fn startup_errors(state: &AppState, id: &str) -> usize {
    count_startup_errors(state, id, |_| true)
}

pub(super) fn capacity_startup_errors(state: &AppState, id: &str) -> usize {
    count_startup_errors(state, id, |m| m.contains("capacity full"))
}

#[derive(Clone, Copy)]
pub(super) enum Logged {
    ContainerGone,
    Assigned,
    OtherStartupError,
}

pub(super) fn log_events(state: &AppState, id: &str, events: &[Logged]) {
    let supervisor = &state.acp_supervisor;
    for event in events {
        match event {
            Logged::ContainerGone => supervisor.publish_startup_error_with_cause(
                id,
                "This Session's sandbox container is gone.".into(),
                Some(StartupCause::ContainerMissing),
            ),
            Logged::Assigned => supervisor.test_publish_worker_attached(id),
            Logged::OtherStartupError => supervisor.publish_startup_error(id, "boom".into()),
        }
    }
}

pub(super) fn newest_startup_cause(state: &AppState, id: &str) -> Option<StartupCause> {
    state
        .acp_event_store
        .replay_from(id, 0)
        .unwrap()
        .into_iter()
        .rev()
        .find_map(|stored| match stored.event.as_ref() {
            Event::AgentStartupError { cause, .. } => Some(cause.clone()),
            _ => None,
        })
        .flatten()
}

/// Logs a rate limit whose reset is long past, after a removed container when `container_gone`,
/// all stored an hour ago so the auto-resume pass finds the park due.
pub(super) fn log_rate_limit_park(state: &AppState, id: &str, container_gone: bool) {
    use crate::acp::event_sender::EventMetadata;
    use crate::acp::protocol::{AcpOriginalRequestResult, AcpPromptObservation, AcpPromptWindowId};

    let long_ago = crate::time::Timestamp::now() - crate::time::Duration::hours(1);
    let container_gone = container_gone.then(|| Event::AgentStartupError {
        native_subject: None,
        message: "This Session's sandbox container is gone.".into(),
        cause: Some(StartupCause::ContainerMissing),
        scheduled_wake: false,
    });
    let mut seq = 0;
    let mut record = |event: Event, metadata: &EventMetadata| {
        seq += 1;
        state
            .acp_event_store
            .record_quota_calendar_at(id, seq, &event, metadata, long_ago.as_millis(), None)
            .unwrap();
    };
    if let Some(event) = container_gone {
        record(event, &EventMetadata::history());
    }
    let prompt = crate::acp::state::test_support::prompt("run the queued task");
    let host = EventMetadata::host(&prompt);
    record(prompt, &host);
    let mut metadata = crate::server::test_support::sql_projection_metadata();
    record(Event::ThinkingStarted, &metadata);
    metadata.operation.as_mut().unwrap().outcome = Some(AcpOriginalRequestResult::Failed);
    metadata.prompt_observation = Some(AcpPromptObservation::Written {
        window_id: AcpPromptWindowId::new(),
    });
    record(
        Event::RateLimit {
            info: crate::acp::state::RateLimitInfo {
                status: "limited".into(),
                resets_at: Some(long_ago),
                kind: "usage".into(),
            },
        },
        &metadata,
    );
    let stopped = crate::acp::state::test_support::stopped("rate_limited");
    let host = EventMetadata::host(&stopped);
    record(stopped, &host);
    state.acp_supervisor.hydrate_seqs([(id.to_owned(), seq)]);
}

/// A sandboxed structured session, as the row the test state is built from.
#[cfg(unix)]
pub(super) fn sandboxed_instance(
    home: &std::path::Path,
    id: &str,
    project_path: &str,
    login_in_place: bool,
) -> Instance {
    let mut inst = structured_instance(id, project_path);
    crate::server::test_support::seed_applied_acp_selection_for_test(&mut inst);
    let shared = crate::session::test_support::sandbox_needing_login(home, &mut inst);
    if login_in_place {
        crate::session::test_support::write_fake_shared_credential(&shared);
    }
    inst
}

/// The runtime calls logged after `before` that are more than asking whether a container
/// exists: anything that could create, start or remove one.
#[cfg(unix)]
pub(super) fn calls_beyond_inspection(calls: &std::path::Path, before: &str) -> Vec<String> {
    let all = std::fs::read_to_string(calls).unwrap_or_default();
    all.get(before.len()..)
        .unwrap_or_default()
        .lines()
        .filter(|call| !call.starts_with("container inspect ") && !call.starts_with("logs "))
        .map(str::to_string)
        .collect()
}
