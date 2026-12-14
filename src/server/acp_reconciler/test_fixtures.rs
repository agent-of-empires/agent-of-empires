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
    inst.view = View::Structured;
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
    let app_dir = crate::session::get_app_dir().expect("isolated app dir");
    std::fs::write(
        app_dir.join("config.toml"),
        format!("[acp]\nrate_limit_auto_resume = {enabled}\n"),
    )
    .expect("write config");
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
    pub(super) capacity_deferred: HashSet<String>,
    pub(super) stop_notified: HashSet<String>,
}

impl Tick {
    /// Runs one tick with the cadence-gated passes sitting out.
    pub(super) async fn run(&mut self, state: &Arc<AppState>) {
        let now = Some(Instant::now());
        let mut cadence = ReapCadence {
            idle: now,
            rate_limit: now,
            terminal_repair: now,
        };
        reconcile_acp_workers(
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

fn count_startup_errors(state: &AppState, id: &str, filter: impl Fn(&str) -> bool) -> usize {
    state
        .acp_event_store
        .replay_from(id, 0)
        .into_iter()
        .filter(|(_, e)| matches!(e, Event::AgentStartupError { message, .. } if filter(message)))
        .count()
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
        .into_iter()
        .rev()
        .find_map(|(_, e)| match e {
            Event::AgentStartupError { cause, .. } => Some(cause),
            _ => None,
        })
        .flatten()
}
