//! ACP worker supervisor: owns each structured view session's worker, bridges
//! its events into the broadcast sink, and respawns it on crash within a budget.

mod agents;
pub mod drain;
pub mod launch;
mod publish;
pub use publish::{NoticeFence, UserPrompt};
mod requests;
mod sink;
pub mod teardown;
#[cfg(any(test, debug_assertions))]
pub mod test_support;

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use thiserror::Error;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use super::acp_client::{AcpClient, AcpError, SpawnConfig};
use super::agent_registry::AgentSpec;
pub use super::runner_lifecycle::ResumeKind;
use super::runner_lifecycle::{
    Lease, LifecycleTable, ProcessControl, RunnerIdentity, StopTerminal, SystemProcessControl,
    WorkerPhase, WorkerStart,
};
use super::state::AcpSessionId;
use crate::daemon::{AcpWorkerStart, AcpWorkerStartKind, AcpWorkerState};
use crate::session::SandboxInfo;
pub use launch::probe_mcp;
use teardown::OrphanStops;
pub use teardown::{NativeBindingCheckpoint, Observed, RetirementResources, RetirementTarget};

pub use agents::{
    apply_agent_command_override, command_override_for_spawn, Classified, SessionAgent,
};
pub use drain::container_remains;
pub use launch::enabled_container;
pub use launch::{
    apply_declared_config_dir, declared_config_key, host_spawn_environment, with_durable_launch,
};
pub use sink::{BroadcastSink, ChannelSink, Persisted, WorkerPublication};

#[cfg(any(test, debug_assertions))]
thread_local! {
    static BEFORE_WORKER_STATES_SNAPSHOT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(any(test, debug_assertions))]
pub fn before_worker_states_snapshot_for_test(hook: impl FnOnce() + 'static) {
    BEFORE_WORKER_STATES_SNAPSHOT.set(Some(Box::new(hook)));
}

/// Post-startup respawns allowed within `RESTART_WINDOW` before the session is parked.
const MAX_RESPAWNS_IN_WINDOW: u32 = 3;
const RESTART_WINDOW: Duration = Duration::from_secs(60);
/// Backoff before respawning so an agent that crashes on startup cannot hot-loop.
const RESPAWN_BACKOFF: Duration = Duration::from_millis(500);
/// How long a runner request path waits for a mid-resume worker to land.
pub const WORKER_READY_TIMEOUT: Duration = Duration::from_secs(10);

/// Builds the client for a spawn; swapped in tests to drive lifecycles without a runner.
pub type Launcher = Arc<
    dyn Fn(
            SpawnConfig,
            AcpSessionId,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<AcpClient, AcpError>> + Send>,
        > + Send
        + Sync,
>;

/// Installs the adapter a launch needs; swapped in tests to observe the setup step.
pub type AdapterInstaller = Arc<
    dyn Fn(
            crate::acp::adapters::AdapterRef,
        )
            -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), AcpError>> + Send>>
        + Send
        + Sync,
>;

type Workers = Arc<Mutex<HashMap<String, WorkerHandle>>>;
pub use launch::LiveFreshProposal;
/// Per-session publication order, retained across worker replacement.
pub type SeqMap = std::sync::Mutex<HashMap<String, Arc<SeqCounter>>>;

/// A session's seq counter. Allocation and publication are serialised by `next`, held through
/// store I/O; `last` mirrors the last allocated seq so a reader never waits on that I/O. `life`
/// is unique per counter, so a purge can retire the life it removed without refusing a later
/// row that reuses the id.
#[derive(Debug)]
pub struct SeqCounter {
    retired: std::sync::atomic::AtomicBool,
    // Serialize Retry failures with the two kinds of neutral history. Never
    // acquired by the writer or while holding the sequence or owner lock.
    retry_history: std::sync::Mutex<()>,
    next: std::sync::Mutex<u64>,
    last: std::sync::atomic::AtomicU64,
    life: u64,
}

static NEXT_SEQ_LIFE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl Default for SeqCounter {
    fn default() -> Self {
        Self::starting_at(0)
    }
}

impl SeqCounter {
    fn starting_at(seq: u64) -> Self {
        Self {
            retry_history: Default::default(),
            next: std::sync::Mutex::new(seq),
            retired: Default::default(),
            last: std::sync::atomic::AtomicU64::new(seq),
            life: NEXT_SEQ_LIFE.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        }
    }

    fn rollback(&self, seq: u64) {
        let mut current = lock_recover(&self.next);
        if *current == seq && !self.retired.load(Ordering::Acquire) {
            *current = seq.saturating_sub(1);
            self.last.store(*current, Ordering::Release);
        }
    }

    /// Allocate on this exact history, never a replacement with the same id.
    fn allocate_if_live(&self) -> Option<u64> {
        let mut next = lock_recover(&self.next);
        (!self.retired.load(Ordering::Acquire)).then(|| self.allocate(&mut next))
    }

    /// Allocates the next seq; the caller holds `next` (`last` is that guard).
    fn allocate(&self, last: &mut u64) -> u64 {
        *last = last.saturating_add(1);
        self.last.store(*last, std::sync::atomic::Ordering::Release);
        *last
    }
}
type SharedSet = Arc<std::sync::Mutex<HashSet<String>>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct McpRevision(u64, u64);

#[derive(Default)]
struct McpSignals {
    changed: std::sync::atomic::AtomicBool,
    revision: std::sync::atomic::AtomicU64,
    /// Writes in progress. Held by a reload's stop admission, so none starts during it.
    writes: std::sync::Mutex<usize>,
}

impl McpSignals {
    fn note(&self) {
        self.revision
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.changed
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

/// An MCP settings write in progress. Dropping it signals the change.
pub struct McpWrite {
    signals: Arc<McpSignals>,
    stored: bool,
}

impl McpWrite {
    /// Ends a write that is known to have stored nothing.
    pub fn stored_nothing(mut self) {
        self.stored = false;
    }
}

impl Drop for McpWrite {
    fn drop(&mut self) {
        if self.stored {
            self.signals.note();
        }
        *lock_recover(&self.signals.writes) -= 1;
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct McpCheck {
    /// The forwarded set differs; only the restart is outstanding.
    pub changed: bool,
    /// The session was told a background command holds the restart.
    pub announced: bool,
    /// Probes a plugin left unanswered.
    pub unanswered: u8,
    pub not_before: Option<std::time::Instant>,
}

type RestartRequests = Arc<
    std::sync::Mutex<
        HashMap<
            String,
            (
                u64,
                CancellationToken,
                crate::acp::acp_client::CarriedPrompts,
            ),
        >,
    >,
>;
type SpawnRequests = Arc<std::sync::Mutex<SpawnRequestState>>;

#[derive(Default)]
struct SpawnRequestState {
    /// Requests that have not reached lifecycle admission yet. A stop cancels
    /// these before it waits on any durable launch work.
    pending: HashMap<String, HashMap<u64, CancellationToken>>,
    /// Admission fences distinguish a temporary purge from an explicit stop.
    stop_fences: HashMap<String, SpawnFence>,
    switches: HashMap<String, SwitchOwner>,
    /// Stops that may cancel a launch, per session. Unlike the disk intent it is set
    /// before the stop cancels or waits on anything.
    launch_cancelling_stops: HashMap<String, u64>,
}

enum SwitchOwner {
    Requests(usize),
    Recovery,
}

struct SpawnFence {
    request_id: u64,
    owners: usize,
    stop_owners: usize,
}

impl SpawnRequestState {
    #[track_caller]
    fn admission_error(&self, session_id: &str, restarting: bool) -> Option<SupervisorError> {
        let fence = self.stop_fences.get(session_id)?;
        if restarting && fence.owners == fence.stop_owners {
            return None;
        }
        Some(if restarting || fence.stop_owners == 0 {
            SupervisorError::PurgeInProgress(session_id.to_string())
        } else {
            warn!(target: "acp.supervisor", session = %session_id,
                owners = fence.owners, stop_owners = fence.stop_owners,
                "spawn refused by stop fence");
            SupervisorError::spawn_cancelled(session_id)
        })
    }
}

#[derive(Debug, Error)]
pub enum SupervisorError {
    #[error("session {0:?} not found")]
    UnknownSession(String),
    #[error("acp client error: {0}")]
    Acp(#[from] AcpError),
    #[error("agent {0:?} not in registry")]
    UnknownAgent(String),
    /// The bundled `aoe-agent` adapter was retired; the user picks another agent.
    #[error("the bundled agent {0:?} was retired; pick another agent for this session")]
    AgentRetired(String),
    /// Registered, but refused by `[acp] allowed_agents` (a 403, not a 400).
    #[error(
        "agent {0:?} is not permitted by [acp] allowed_agents; ask the operator to allow it or pick a permitted agent"
    )]
    AgentNotAllowed(String),
    #[error("{0}")]
    InvalidAgentCommand(String),
    /// The plugin that owns the agent refuses it; the text says why and what to do.
    #[error("{0}")]
    AgentUnavailable(String),
    #[error("session {0:?} already has a running structured view worker")]
    AlreadyRunning(String),
    #[error("session {0:?} has a restart in progress")]
    RestartInProgress(String),
    #[error("structured view worker capacity full ({current}/{limit}); raise [acp] max_concurrent_workers or delete an existing structured view session")]
    CapacityFull { current: usize, limit: u32 },
    /// A concurrent shutdown cancelled the resume; callers treat it as a soft success.
    #[error("resume of session {0:?} was cancelled by a concurrent shutdown")]
    SpawnCancelled(String),
    /// A temporary purge fence prevents admission.
    #[error("session {0:?} has a purge in progress")]
    PurgeInProgress(String),
    /// Retirement of the previous worker has not completed.
    #[error("session {0:?} is still stopping its previous structured view worker")]
    TeardownPending(String),
    /// The worker a caller observed is no longer the running one.
    #[error("session {0:?} worker changed before the stop claimed it")]
    Superseded(String),
    #[error(transparent)]
    Blocked(crate::session::StartBlocked),
    #[error(transparent)]
    SandboxRequired(crate::session::config::SandboxRequired),
    /// A newer stop fence refused an explicit resume.
    #[error("session {0:?} was stopped again; resume refused")]
    StopSuperseded(String),
    #[error("session {0:?} no longer exists")]
    SessionGone(String),
    #[error("native session authority unavailable")]
    NativeStoreUnavailable,
    /// The event log could not say whether a turn is open; the caller retries.
    #[error("session {0:?} event log is unavailable")]
    EventStoreUnavailable(String),
    #[error("We could not check whether the agent is ready. Try again in a moment.")]
    ControlStateUnavailable,
    #[error(transparent)]
    Establishment(#[from] crate::acp::establishment::EstablishmentRefusal),
    #[error("The session is busy. Try again in a moment.")]
    RegistryBusy,
}

impl SupervisorError {
    pub fn is_registry_busy(&self) -> bool {
        matches!(self, Self::RegistryBusy | Self::Acp(AcpError::RegistryBusy))
    }
}

impl From<crate::acp::agent_registry::SpecError> for SupervisorError {
    fn from(error: crate::acp::agent_registry::SpecError) -> Self {
        use crate::acp::agent_registry::SpecError;
        match error {
            SpecError::InvalidCommand(reason) => Self::InvalidAgentCommand(reason),
            SpecError::Unavailable(reason) => Self::AgentUnavailable(reason),
        }
    }
}

impl SupervisorError {
    /// See [`AcpError::startup_cause`].
    pub fn startup_cause(&self) -> Option<crate::acp::state::StartupCause> {
        match self {
            Self::Acp(error) => error.startup_cause(),
            _ => None,
        }
    }
}

/// What the caller does with prompt text after it was published.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptDisposition {
    Forward,
    /// A clear command the adapter cannot handle natively: drive
    /// [`Supervisor::reset_session_context`] instead of forwarding it.
    ResetContext,
}

/// A published user prompt: how to route its text, and the seq of its
/// `UserPromptSent` event, which is `None` when that event was not persisted.
/// `last_seq` is the last seq the publication authored, past `seq` when a
/// forwarded clear also published `SessionCleared`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PublishedPrompt {
    pub disposition: PromptDisposition,
    pub seq: Option<u64>,
    pub last_seq: Option<u64>,
}

/// How this supervisor acquired the worker.
enum WorkerKind {
    /// Spawned by this daemon; respawnable from its cached config.
    Runner { spawn_config: Box<SpawnConfig> },
    /// Reattached to a runner left by a previous daemon; never respawned in memory.
    Attached,
    /// In-process test fixture with no runner registry entry.
    #[cfg(any(test, debug_assertions))]
    Stdio,
}

#[derive(Clone)]
pub(super) struct PendingContextReset {
    pub(super) profile: String,
    pub(super) reason: String,
    pub(super) transactions: Vec<String>,
}

pub struct WorkerHandle {
    #[cfg(any(test, debug_assertions))]
    pub client: Arc<AcpClient>,
    #[cfg(not(any(test, debug_assertions)))]
    client: Arc<AcpClient>,
    #[cfg(any(test, debug_assertions))]
    pub drain_task: JoinHandle<()>,
    #[cfg(not(any(test, debug_assertions)))]
    drain_task: JoinHandle<()>,
    /// Respawn timestamps inside the restart window; the initial spawn is not counted.
    restart_history: Vec<Instant>,
    kind: WorkerKind,
    launch_epoch: u64,
    #[cfg(any(test, debug_assertions))]
    pub lease: Lease,
    #[cfg(not(any(test, debug_assertions)))]
    lease: Lease,
    native_session_id: Option<String>,
    container: Option<String>,
    /// The agent and execution resolved at spawn and restored from the runner record on
    /// attach, so a plugin change cannot make prompts disagree with the running adapter.
    /// `None` only for test fixtures, which resolve live.
    pinned: Option<Classified>,
}

/// A lifecycle snapshot enriched with the live worker's native session identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerSnapshot {
    pub state: AcpWorkerState,
    pub start: Option<AcpWorkerStart>,
    pub native_session_id: Option<String>,
}

impl From<WorkerStart> for AcpWorkerStart {
    fn from(start: WorkerStart) -> Self {
        Self {
            kind: if start.first_start {
                AcpWorkerStartKind::FirstStart
            } else {
                AcpWorkerStartKind::Resume
            },
            started_at: start.started_at.to_rfc3339(),
        }
    }
}

impl From<WorkerPhase> for AcpWorkerState {
    fn from(phase: WorkerPhase) -> Self {
        match phase {
            WorkerPhase::Absent => Self::Absent,
            WorkerPhase::Resuming => Self::Resuming,
            WorkerPhase::Running => Self::Running,
            WorkerPhase::Stopping => Self::Stopping,
        }
    }
}

#[derive(Debug, Error)]
#[error("native observation epoch is busy")]
pub struct NativeObservationBusy;
#[cfg(any(test, debug_assertions))]
pub type InstallationRecoveryObserver =
    Box<dyn FnOnce(&Lease, &Arc<AcpClient>, tokio::time::Instant) + Send>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum RepairEvidence {
    Compatibility,
    ProxyOnly,
    MissingConnector,
    NeutralFallback,
}

pub struct FailedAdapter {
    pub spec: AgentSpec,
    pub fallback_baseline: Option<AgentSpec>,
    pub missing_connector: bool,
}

/// The repair evidence left by a failed launch.
struct IncompatibleAdapter {
    agent: String,
    spec: AgentSpec,
    /// A neutral boot ran it in place of the plugin's.
    fallback: bool,
    evidence: RepairEvidence,
    command_override: Option<AgentCommandOverride>,
    /// The plugin row the launch ran under, so an update since ends the fallback.
    row: Option<Box<crate::acp::resolved_agent::ResolvedAcpAgent>>,
}

impl IncompatibleAdapter {
    fn spec_for(
        &self,
        agent: &str,
        row: Option<&crate::acp::resolved_agent::ResolvedAcpAgent>,
    ) -> Option<&AgentSpec> {
        (self.evidence != RepairEvidence::ProxyOnly && self.matches_row(agent, row))
            .then_some(&self.spec)
    }

    fn matches_row(
        &self,
        agent: &str,
        row: Option<&crate::acp::resolved_agent::ResolvedAcpAgent>,
    ) -> bool {
        self.agent == agent && self.row.as_deref() == row
    }

    fn matches_override(&self, current: Option<&AgentCommandOverride>) -> bool {
        match (self.command_override.as_ref(), current) {
            (Some(recorded), Some(current)) => {
                recorded.logical_tool == current.logical_tool && recorded.command == current.command
            }
            (None, None) => true,
            _ => false,
        }
    }

    fn record_launch_failure(
        adapters: &std::sync::Mutex<HashMap<String, Self>>,
        session_id: &str,
        config: &SpawnConfig,
        error: &AcpError,
    ) {
        use crate::acp::state::StartupErrorDetail;

        let evidence = match error {
            AcpError::IncompatibleAgent(error) => Some(
                if matches!(error.detail, StartupErrorDetail::InvalidProxyHello { .. }) {
                    RepairEvidence::ProxyOnly
                } else {
                    RepairEvidence::Compatibility
                },
            ),
            AcpError::ConnectorMissing(_) => Some(RepairEvidence::MissingConnector),
            _ => None,
        };
        Self::record(adapters, session_id, config, evidence);
    }

    /// An unrelated failure preserves an ordinary compatibility rejection's target only.
    fn record(
        adapters: &std::sync::Mutex<HashMap<String, Self>>,
        session_id: &str,
        config: &SpawnConfig,
        evidence: Option<RepairEvidence>,
    ) {
        let fallback = config.degraded.is_some() && config.spec.plugin_adapter.is_none();
        let mut adapters = lock_recover(adapters);
        if let Some(evidence) = evidence.or(fallback.then_some(RepairEvidence::NeutralFallback)) {
            adapters.insert(
                session_id.to_string(),
                Self {
                    agent: config.agent_key.clone(),
                    spec: config.spec.clone(),
                    fallback,
                    evidence,
                    command_override: config.command_override.clone(),
                    row: config.admitted.clone(),
                },
            );
        } else if adapters
            .get(session_id)
            .is_some_and(|prior| prior.fallback || prior.evidence != RepairEvidence::Compatibility)
        {
            adapters.remove(session_id);
        }
    }
}

pub struct Supervisor<S: BroadcastSink> {
    #[cfg(any(test, debug_assertions))]
    pub sink: Arc<S>,
    #[cfg(not(any(test, debug_assertions)))]
    sink: Arc<S>,
    #[cfg(any(test, debug_assertions))]
    pub workers: Workers,
    #[cfg(not(any(test, debug_assertions)))]
    workers: Workers,
    next_seqs: Arc<SeqMap>,
    /// Per session, the epoch last installed and the seq its install published through for the
    /// worker it replaced, before the new worker's own events.
    retired_through: std::sync::Mutex<HashMap<String, (u64, u64)>>,
    /// Owner of every runner epoch. Lock order: `workers` before `lifecycle`.
    #[cfg(any(test, debug_assertions))]
    pub lifecycle: Arc<std::sync::Mutex<LifecycleTable>>,
    #[cfg(not(any(test, debug_assertions)))]
    lifecycle: Arc<std::sync::Mutex<LifecycleTable>>,
    /// Explicit restart requests currently operating on each session.
    restart_requests: RestartRequests,
    next_restart_request_id: AtomicU64,
    /// Sessions owing a `Stopped` whose append failed with no lease to carry
    /// the debt; the periodic teardown pass retries them. The flag marks a
    /// settle in flight, so one consumer owns each. Never held across another
    /// lock.
    orphan_stops: Arc<OrphanStops>,
    spawn_requests: SpawnRequests,
    next_spawn_request_id: AtomicU64,
    next_stop_request_id: AtomicU64,
    #[cfg(any(test, debug_assertions))]
    pub process_control: Arc<dyn ProcessControl>,
    #[cfg(not(any(test, debug_assertions)))]
    process_control: Arc<dyn ProcessControl>,
    #[cfg(any(test, debug_assertions))]
    pub launcher: Launcher,
    #[cfg(not(any(test, debug_assertions)))]
    launcher: Launcher,
    /// `None` under a test launcher, which spawns no real adapter.
    adapter_installer: Option<AdapterInstaller>,
    native_admission_required: bool,
    /// Agents whose first spawn finished; until then spawns serialize on a
    /// per-agent lock so a lazy adapter install is not raced.
    warmed_up_agents: SharedSet,
    agent_warmup_locks: Arc<std::sync::Mutex<HashMap<String, Arc<Mutex<()>>>>>,
    /// Wakes `wait_for_worker` whenever the workers map or lifecycle table changes.
    #[cfg(any(test, debug_assertions))]
    pub worker_notify: Arc<tokio::sync::Notify>,
    #[cfg(not(any(test, debug_assertions)))]
    worker_notify: Arc<tokio::sync::Notify>,
    #[cfg(any(test, debug_assertions))]
    worker_waits: tokio::sync::broadcast::Sender<String>,
    #[cfg(any(test, debug_assertions))]
    pub installation_recovery: std::sync::Mutex<Option<InstallationRecoveryObserver>>,
    #[cfg(any(test, debug_assertions))]
    agent_key_gate: std::sync::Mutex<Option<test_support::AgentKeyGate>>,
    #[cfg(any(test, debug_assertions))]
    prompt_publish_gate: std::sync::Mutex<Option<Arc<tokio::sync::Barrier>>>,
    /// Runs once right after a stop empties the carried prompts.
    #[cfg(test)]
    carried_cleared_hook: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Runs once between a Restart's carrier snapshot and its transfer.
    #[cfg(test)]
    carrier_snapshot_hook: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Runs after a failed inline Stopped write, before its claim is reopened.
    #[cfg(test)]
    claim_reopen_hook: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    reload_admission_hook: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Build-stale sessions draining a turn before the reconciler respawns them.
    respawn_pending: SharedSet,
    /// An MCP write happened, so launch stamps need comparing.
    mcp_signals: Arc<McpSignals>,
    /// Sessions still to be compared with, or restarted for, the current MCP set.
    mcp_checks: std::sync::Mutex<HashMap<String, McpCheck>>,
    /// The adapter each parked Session's last launch failed on; see [`IncompatibleAdapter::record`].
    incompatible_adapters: Arc<std::sync::Mutex<HashMap<String, IncompatibleAdapter>>>,
    /// Sessions the reconciler must fresh-spawn next tick, bypassing its `attempted` guard.
    force_respawn: SharedSet,
    /// Successful restarts reset the reconciler budget without scheduling a launch.
    restart_budget_resets: std::sync::Mutex<HashSet<String>>,
    /// Sessions whose worker failed before establishing a session.
    startup_failures: SharedSet,
    /// Explicit starts that ended in a retry; the reconciler lets them past the container hold once more.
    explicit_retries: SharedSet,
    /// Reconsider canonical admission next tick without resetting budgets or granting creation.
    startup_requeues: SharedSet,
    /// Signalled once a worker has ended on a provider rate limit, so the reconciler reacts at once.
    rate_limit_wake: Arc<tokio::sync::Notify>,
    /// Sessions whose isolated native identity is not durable yet.
    pending_context_resets: SharedSet,
    /// Sessions whose crashed worker the drain task relaunched in place.
    respawned_in_place: SharedSet,
    max_concurrent_workers: u32,
}

pub(crate) struct ConstructionFinish {
    kind: WorkerKind,
    context_reset: Option<PendingContextReset>,
    mode: Option<String>,
    respawn: bool,
    attached: Option<(Option<String>, Classified)>,
    manual_rate_limit_resume: Option<crate::time::Timestamp>,
}

impl ConstructionFinish {
    fn new(
        mut kind: WorkerKind,
        context_reset: Option<PendingContextReset>,
        mode: Option<String>,
        respawn: bool,
    ) -> Self {
        if let WorkerKind::Runner { spawn_config } = &mut kind {
            spawn_config.launch_lease = None;
        }
        Self {
            kind,
            context_reset,
            mode,
            respawn,
            attached: None,
            manual_rate_limit_resume: None,
        }
    }

    fn with_manual_rate_limit_resume(mut self, resets_at: Option<crate::time::Timestamp>) -> Self {
        self.manual_rate_limit_resume = resets_at;
        self
    }
}

pub(crate) struct ConstructionInstallation {
    client: Arc<AcpClient>,
    inbound: tokio::sync::mpsc::Receiver<crate::acp::event_sender::SdkEvent>,
    identity: Option<RunnerIdentity>,
    finish: ConstructionFinish,
    constructor: Option<crate::acp::runner_lifecycle::OriginalConstructionObligation>,
}

pub(crate) enum DeferredConstruction {
    Registration {
        connection: Box<crate::acp::acp_client::PendingRunnerConnection>,
        finish: Option<Box<ConstructionFinish>>,
        constructor: Option<crate::acp::runner_lifecycle::OriginalConstructionObligation>,
    },
    Installation(Box<ConstructionInstallation>),
    PostInstall(
        std::pin::Pin<Box<dyn Future<Output = Arc<AcpClient>> + Send>>,
        Option<crate::acp::runner_lifecycle::OriginalConstructionObligation>,
    ),
}

impl DeferredConstruction {
    fn complete(&self) -> bool {
        !matches!(self, Self::Registration { finish: None, .. })
    }

    fn take_constructor(
        &mut self,
    ) -> Option<crate::acp::runner_lifecycle::OriginalConstructionObligation> {
        match self {
            Self::Registration { constructor, .. } => constructor.take(),
            Self::Installation(installation) => installation.constructor.take(),
            Self::PostInstall(_, constructor) => constructor.take(),
        }
    }
}

/// RAII guard over a `Starting` or `Respawning` epoch. A dropped attach
/// abandons only its observation unless an explicit stop claimed the runner.
pub struct ResumeReservation {
    lease: Lease,
    pub expected_lifecycle_generation: Option<u64>,
    /// Set only after the explicit restart has secured the next turn on disk.
    pub manual_rate_limit_resume: Option<crate::time::Timestamp>,
    pub establishment: Option<Arc<crate::acp::establishment::EstablishmentAttempt>>,
    attach_record: Option<Box<crate::process::worker_registry::WorkerRecord>>,
    lifecycle: Arc<std::sync::Mutex<LifecycleTable>>,
    notify: Arc<tokio::sync::Notify>,
    preserve_owner: bool,
    registry_deadline: tokio::time::Instant,
    resume_stop: Option<Option<crate::process::worker_registry::StopIntent>>,
    resume_authority: crate::process::worker_registry::ResumeAuthority,
    deferred: Option<DeferredConstruction>,
    deferred_claim: bool,
    deferred_gate: Option<tokio::sync::OwnedMutexGuard<()>>,
    constructor: Option<crate::acp::runner_lifecycle::OriginalConstructionObligation>,
}

impl std::fmt::Debug for ResumeReservation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ResumeReservation")
            .field("lease", &self.lease)
            .finish_non_exhaustive()
    }
}

/// Keeps concurrent explicit restart requests from restarting the same worker twice.
pub struct RestartRequestGuard {
    session_id: String,
    request_id: u64,
    cancellation: CancellationToken,
    carried: crate::acp::acp_client::CarriedPrompts,
    requests: RestartRequests,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartClaimConflict {
    Switch,
    Restart,
    Purge,
}

/// Cancellation for a request that is still acquiring launch guards or
/// waiting to be admitted into the Lease table.
pub struct PendingSpawnGuard {
    session_id: String,
    request_id: u64,
    cancellation: CancellationToken,
    requests: SpawnRequests,
}

pub struct SwitchRequestGuard {
    session_id: String,
    requests: SpawnRequests,
}

impl Drop for SwitchRequestGuard {
    fn drop(&mut self) {
        let mut requests = lock_recover(&self.requests);
        if let Some(SwitchOwner::Requests(count)) = requests.switches.get_mut(&self.session_id) {
            *count -= 1;
            if *count > 0 {
                return;
            }
        }
        requests.switches.remove(&self.session_id);
    }
}

/// The prompts a stop request moves and the terminal it records.
struct StopCarry<'a> {
    carry_to: Option<&'a crate::acp::acp_client::CarriedPrompts>,
    terminal: StopTerminal,
    initiator: Option<&'a str>,
}

/// Retains admission exclusion across purge preparation and committed stop requests.
pub struct StopRequestGuard {
    session_id: String,
    request_id: u64,
    requests: SpawnRequests,
    is_stop: bool,
    cancelled_pending: usize,
    cancelled_producer: Option<uuid::Uuid>,
    terminal: StopTerminal,
}

impl Drop for PendingSpawnGuard {
    fn drop(&mut self) {
        let mut requests = lock_recover(&self.requests);
        if let Some(pending) = requests.pending.get_mut(&self.session_id) {
            pending.remove(&self.request_id);
            if pending.is_empty() {
                requests.pending.remove(&self.session_id);
            }
        }
    }
}

impl PendingSpawnGuard {
    pub fn cancellation(&self) -> &CancellationToken {
        &self.cancellation
    }
}

impl Drop for StopRequestGuard {
    fn drop(&mut self) {
        let mut requests = lock_recover(&self.requests);
        if let Some(fence) = requests.stop_fences.get_mut(&self.session_id) {
            if fence.request_id == self.request_id {
                fence.owners -= 1;
                if self.is_stop {
                    fence.stop_owners -= 1;
                }
                if fence.owners == 0 {
                    requests.stop_fences.remove(&self.session_id);
                }
            }
        }
    }
}

impl StopRequestGuard {
    pub fn cancelled_target(&self) -> bool {
        self.cancelled_pending > 0 || self.cancelled_launch()
    }

    pub fn cancelled_launch(&self) -> bool {
        self.cancelled_producer.is_some()
    }

    pub fn cancelled_producer(&self) -> Option<uuid::Uuid> {
        self.cancelled_producer
    }

    /// The terminal this stop recorded; a follow-up stop on the same lease must reuse it.
    pub fn terminal(&self) -> StopTerminal {
        self.terminal
    }
}

impl Drop for RestartRequestGuard {
    fn drop(&mut self) {
        let mut requests = lock_recover(&self.requests);
        if requests
            .get(&self.session_id)
            .is_some_and(|(request_id, ..)| *request_id == self.request_id)
        {
            requests.remove(&self.session_id);
        }
    }
}

impl RestartRequestGuard {
    pub fn cancellation(&self) -> &CancellationToken {
        &self.cancellation
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancellation.is_cancelled()
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Prompts this restart hands to its replacement worker.
    pub fn carried(&self) -> &crate::acp::acp_client::CarriedPrompts {
        &self.carried
    }
}

impl ResumeReservation {
    pub fn lease(&self) -> &Lease {
        &self.lease
    }

    pub fn cancellation(&self) -> &CancellationToken {
        self.lease.cancellation()
    }

    pub fn admission_deadline(&self) -> tokio::time::Instant {
        self.registry_deadline
    }

    pub fn observed_stop(&self) -> Option<&Option<crate::process::worker_registry::StopIntent>> {
        self.resume_stop.as_ref()
    }

    pub fn stop_committed(&mut self) {
        self.resume_stop = None;
    }

    fn preserve_refused_owner(&mut self) {
        self.preserve_owner =
            !self.lease.is_borrowed_attach() && self.lease.spawned_runner().is_some();
    }

    fn yield_to_retirement(&mut self) {
        {
            let mut lifecycle = lock_recover(&self.lifecycle);
            if let Some(pending) = self.deferred.take() {
                self.lease.retirement().put_deferred(pending);
            }
            lifecycle.convert_to_stopping(&self.lease);
            if self.deferred_claim {
                self.lease.retirement().release_deferred_claim();
                self.deferred_claim = false;
            }
        }
        self.deferred_gate.take();
    }
}

impl Drop for ResumeReservation {
    fn drop(&mut self) {
        let mut lifecycle = lock_recover(&self.lifecycle);
        if self.deferred_claim {
            self.lease.retirement().release_deferred_claim();
        }
        if let Some(pending) = self.deferred.take() {
            if !self.lease.is_borrowed_attach() {
                self.lease.retirement().put_deferred(pending);
                if lifecycle.current_lease(self.lease.session_id()).as_ref() == Some(&self.lease)
                    && lifecycle.cancel_requested(&self.lease).is_none()
                    && (lifecycle.construction_is_pending(&self.lease)
                        || lifecycle
                            .running(self.lease.session_id())
                            .is_some_and(|(lease, _)| lease == self.lease))
                {
                    return;
                }
            }
        }
        if self.preserve_owner && lifecycle.finish_preserved_construction(&self.lease) {
            self.notify.notify_waiters();
            return;
        }
        if lifecycle.finish_installed_construction(&self.lease) {
            self.notify.notify_waiters();
            return;
        }
        if !lifecycle.construction_is_pending(&self.lease) {
            return;
        }
        self.lease.cancellation().cancel();
        if self.lease.retirement_runners().next().is_none() && lifecycle.abandon(&self.lease) {
            self.notify.notify_waiters();
            return;
        }
        // abandon can refuse because a producer crossed the birth gate while
        // we inspected it. Convert that same construction instead of losing it.
        if lifecycle.convert_to_stopping(&self.lease) {
            let identity = self.lease.retirement_runners().next();
            lifecycle.settle(
                &self.lease,
                super::runner_lifecycle::Settlement::Unproven(identity),
            );
            self.notify.notify_waiters();
        }
    }
}

/// The instance's `command` override, applied to the registry spec so the
/// structured view launches the same binary as the terminal view.
#[derive(Debug, Clone)]
pub struct AgentCommandOverride {
    pub logical_tool: String,
    pub command: String,
}

/// Which durable continuation lane a sandboxed spawn may consume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxContinuation {
    Persisted,
    ImportTerminal,
    Fresh,
}

#[derive(Debug, Clone)]
pub struct SpawnRequest {
    pub launch_admission: Option<LaunchAdmission>,
    pub expected_lifecycle_generation: u64,
    pub session_id: String,
    /// The ACP backend `pick_agent_for_tool` resolved.
    pub agent: String,
    /// The session's logical tool (`Instance.tool`); host hooks see this as `AOE_TOOL`.
    pub tool: String,
    pub cwd: PathBuf,
    /// Where repo config is read; a workspace's `cwd` holds none (`Instance::repo_config_path`).
    pub config_path: PathBuf,
    pub additional_dirs: Vec<PathBuf>,
    pub provider_env: Vec<(String, String)>,
    /// LLM backend pinned on the session row, one of
    /// `session::environment::AGENT_PROVIDERS`; `None` defers to the host.
    pub provider: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// True for persisted user effort, not a resolved default.
    pub effort_explicit: bool,
    /// Persisted `model_config` picks, re-applied after the model and effort.
    pub model_config: std::collections::BTreeMap<String, String>,
    /// Prior ACP session id; loaded instead of a new session when the agent supports it.
    pub stored_acp_session_id: Option<String>,
    /// Parent ACP session id to `session/fork` from.
    pub fork_from: Option<String>,
    pub sandbox_continuation: SandboxContinuation,
    pub sandbox_info: Option<SandboxInfo>,
    /// `Instance.workspace_info`; a sandboxed workspace container mounts its main repos too.
    pub workspace_info: Option<crate::session::WorkspaceInfo>,
    /// The stored row's profile. Every production launch sets it, and the launch rechecks that
    /// row before and after the handshake (#4116).
    pub source_profile: Option<String>,
    pub yolo_mode: bool,
    /// Explicit ACP mode applied after the handshake; wins over `yolo_mode`.
    pub acp_mode_id: Option<String>,
    pub agent_command_override: Option<AgentCommandOverride>,
    /// Let a `session/load` replay history into the (empty) event store for an import.
    pub seed_history_replay: bool,
    /// A conversation existed before this launch, so replacing it must be announced.
    pub prior_conversation: bool,
    /// Claude store selected by the conversation binding for a host Claude worker.
    pub claude_store_pin: Option<crate::session::capture::ClaudeStorePin>,
    /// Plugin proxy to launch ahead of the adapter.
    pub proxy: Option<crate::acp::acp_client::ProxySpec>,
    /// The account (config-root key) the launch runs on, recorded with any limit it hits.
    pub account: Option<String>,
    /// What this launch's `before_session` hooks already printed; `None` has the spawn run them.
    pub minted_host_env: Option<crate::acp::mcp_rewrite::McpCredentialEnv>,
}

impl SpawnRequest {
    /// Classify the startup indicator. Only durable admission selects a native operation.
    pub fn resume_kind(&self) -> ResumeKind {
        ResumeKind::spawn(self.stored_acp_session_id.is_some())
    }
}

#[derive(Clone)]
pub struct LaunchAdmission {
    pub store: Arc<dyn crate::session::SessionStore>,
    pub generation: u64,
    pub namespace: Option<Arc<tokio::sync::RwLock<()>>>,
    pub native_scope: Option<crate::acp::state::NativeObservationScope>,
    pub establishment: Option<Arc<crate::acp::establishment::EstablishmentAttempt>>,
}

impl std::fmt::Debug for LaunchAdmission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LaunchAdmission")
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

impl<S: BroadcastSink> Supervisor<S> {
    /// Constructor with no concurrency cap.
    pub fn new(sink: Arc<S>) -> Self {
        Self::with_capacity(sink, u32::MAX)
    }

    pub fn with_capacity(sink: Arc<S>, max_concurrent_workers: u32) -> Self {
        Self {
            sink,
            workers: Arc::default(),
            next_seqs: Arc::default(),
            retired_through: std::sync::Mutex::default(),
            lifecycle: Arc::new(std::sync::Mutex::new(LifecycleTable::new(
                crate::time::Timestamp::now().as_millis().max(1) as u64,
            ))),
            restart_requests: Arc::default(),
            next_restart_request_id: AtomicU64::new(1),
            orphan_stops: Arc::default(),
            spawn_requests: Arc::default(),
            next_spawn_request_id: AtomicU64::new(1),
            next_stop_request_id: AtomicU64::new(1),
            process_control: Arc::new(SystemProcessControl::default()),
            launcher: Arc::new(AcpClient::spawn),
            adapter_installer: Some(Arc::new(|adapter| {
                Box::pin(
                    async move { crate::acp::acp_client::install_pinned_adapter(&adapter).await },
                )
            })),
            native_admission_required: false,
            warmed_up_agents: Arc::default(),
            agent_warmup_locks: Arc::default(),
            worker_notify: Arc::default(),
            #[cfg(any(test, debug_assertions))]
            worker_waits: tokio::sync::broadcast::channel(64).0,
            #[cfg(any(test, debug_assertions))]
            installation_recovery: Default::default(),
            #[cfg(any(test, debug_assertions))]
            agent_key_gate: std::sync::Mutex::new(None),
            #[cfg(any(test, debug_assertions))]
            prompt_publish_gate: std::sync::Mutex::new(None),
            #[cfg(test)]
            carried_cleared_hook: std::sync::Mutex::new(None),
            #[cfg(test)]
            carrier_snapshot_hook: std::sync::Mutex::new(None),
            #[cfg(test)]
            claim_reopen_hook: std::sync::Mutex::new(None),
            #[cfg(test)]
            reload_admission_hook: Default::default(),
            respawn_pending: Arc::default(),
            mcp_signals: Default::default(),
            mcp_checks: Default::default(),
            incompatible_adapters: Arc::default(),
            force_respawn: Arc::default(),
            restart_budget_resets: Default::default(),
            startup_failures: Arc::default(),
            explicit_retries: Arc::default(),
            startup_requeues: Arc::default(),
            rate_limit_wake: Arc::default(),
            pending_context_resets: Arc::default(),
            respawned_in_place: Arc::default(),
            max_concurrent_workers,
        }
    }

    pub fn with_native_admission(mut self) -> Self {
        self.native_admission_required = true;
        self
    }
    pub fn max_concurrent_workers(&self) -> u32 {
        self.max_concurrent_workers
    }

    /// Flag a build-stale worker kept alive to finish its turn.
    pub fn mark_build_respawn_pending(&self, session_id: &str) {
        lock_recover(&self.respawn_pending).insert(session_id.to_string());
    }

    pub fn respawn_pending_ids(&self) -> Vec<String> {
        lock_recover(&self.respawn_pending)
            .iter()
            .cloned()
            .collect()
    }

    pub fn clear_respawn_pending(&self, session_id: &str) {
        lock_recover(&self.respawn_pending).remove(session_id);
    }

    pub fn note_mcp_changed(&self) {
        self.mcp_signals.note();
    }

    /// Held by the task storing MCP settings, from before the write until it is done. No reload
    /// stops a worker meanwhile.
    pub fn mcp_write(&self) -> McpWrite {
        *lock_recover(&self.mcp_signals.writes) += 1;
        McpWrite {
            signals: self.mcp_signals.clone(),
            stored: true,
        }
    }

    /// Whether no MCP write or plugin change happened since `compared`, or is still running.
    pub fn mcp_unchanged_since(&self, compared: McpRevision) -> bool {
        self.hold_mcp_writes(compared).is_some()
    }

    /// The same answer, and neither a write starts nor the plugin registry changes while the
    /// returned guards live.
    fn hold_mcp_writes(&self, compared: McpRevision) -> Option<impl Sized + '_> {
        let writes = lock_recover(&self.mcp_signals.writes);
        let registry = crate::plugin::hold_registry();
        (*writes == 0 && self.mcp_revision() == compared).then_some((writes, registry))
    }

    /// Moves with every signalled MCP write and plugin change, so an answer can be told to be
    /// older than one.
    pub fn mcp_revision(&self) -> McpRevision {
        McpRevision(
            self.mcp_signals
                .revision
                .load(std::sync::atomic::Ordering::SeqCst),
            crate::plugin::registry_revision(),
        )
    }

    pub fn take_mcp_changed(&self) -> bool {
        self.mcp_signals
            .changed
            .swap(false, std::sync::atomic::Ordering::SeqCst)
    }

    /// Compare this session again; an announced hold stays announced.
    pub fn queue_mcp_check(&self, session_id: &str) {
        let mut checks = lock_recover(&self.mcp_checks);
        let announced = checks.get(session_id).is_some_and(|c| c.announced);
        checks.insert(
            session_id.to_string(),
            McpCheck {
                announced,
                ..Default::default()
            },
        );
    }

    pub fn mcp_checks(&self) -> Vec<(String, McpCheck)> {
        lock_recover(&self.mcp_checks)
            .iter()
            .map(|(id, check)| (id.clone(), *check))
            .collect()
    }

    /// `None` when nothing is left to do.
    pub fn set_mcp_check(&self, session_id: &str, check: Option<McpCheck>) {
        let mut checks = lock_recover(&self.mcp_checks);
        match check {
            Some(check) => checks.insert(session_id.to_string(), check),
            None => checks.remove(session_id),
        };
    }

    pub fn running_identity(&self, session_id: &str) -> Option<RunnerIdentity> {
        lock_recover(&self.lifecycle)
            .running(session_id)
            .and_then(|(_, identity)| identity)
    }

    /// The adapter identified by a failed launch and, for neutral boot, its pristine current
    /// bundled baseline. The latter validates current overrides without trusting failed argv.
    pub async fn failed_adapter(
        &self,
        session_id: &str,
        agent: &str,
        profile: &str,
        project_path: &Path,
        command_override: Option<&AgentCommandOverride>,
    ) -> Option<FailedAdapter> {
        if !lock_recover(&self.incompatible_adapters)
            .get(session_id)
            .is_some_and(|failure| {
                failure.evidence != RepairEvidence::ProxyOnly
                    && failure.agent == agent
                    && failure.matches_override(command_override)
            })
        {
            return None;
        }
        let resolved = self.launched_row(agent, profile, project_path).await?;
        lock_recover(&self.incompatible_adapters)
            .get(session_id)
            .and_then(|adapter| {
                if !adapter.matches_override(command_override) {
                    return None;
                }
                let admitted = (resolved.source != super::resolved_agent::AcpAgentSource::Builtin)
                    .then_some(&resolved);
                let failed = adapter.spec_for(agent, admitted)?;
                let fallback_baseline = if adapter.fallback {
                    admitted
                        .and_then(|row| row.proxy.as_ref())
                        .and_then(|proxy| proxy.bundled.clone())
                } else {
                    None
                };
                // A builtin's admission omits the row, so detect-as can change the connector
                // without changing the agent key or admitted row.
                let mut current = fallback_baseline.clone().unwrap_or(resolved.spec);
                agents::prepare_agent_command(agent, true, command_override, &mut current).ok()?;
                if failed.command != current.command
                    || failed.adapter_ref() != current.adapter_ref()
                {
                    return None;
                }
                Some(FailedAdapter {
                    spec: failed.clone(),
                    fallback_baseline,
                    missing_connector: adapter.evidence == RepairEvidence::MissingConnector,
                })
            })
    }

    /// A fresh proxy rejection under the current row, not an identified repairable adapter.
    pub async fn has_current_proxy_failure(
        &self,
        session_id: &str,
        agent: &str,
        profile: &str,
        project_path: &Path,
        command_override: Option<&AgentCommandOverride>,
    ) -> bool {
        if !lock_recover(&self.incompatible_adapters)
            .get(session_id)
            .is_some_and(|failure| {
                failure.evidence == RepairEvidence::ProxyOnly
                    && failure.agent == agent
                    && failure.matches_override(command_override)
            })
        {
            return false;
        }
        let row = self
            .launched_row(agent, profile, project_path)
            .await
            .filter(|row| row.source != super::resolved_agent::AcpAgentSource::Builtin);
        lock_recover(&self.incompatible_adapters)
            .get(session_id)
            .is_some_and(|failure| {
                failure.evidence == RepairEvidence::ProxyOnly
                    && failure.matches_override(command_override)
                    && failure.matches_row(agent, row.as_ref())
            })
    }

    pub fn request_respawn(&self, session_id: &str) {
        lock_recover(&self.force_respawn).insert(session_id.to_string());
    }

    pub fn take_respawn_requests(&self) -> Vec<String> {
        lock_recover(&self.force_respawn).drain().collect()
    }

    /// Resolves after a worker ended on a rate limit; one wake is kept if nobody was waiting.
    pub async fn rate_limit_parked(&self) {
        self.rate_limit_wake.notified().await;
    }

    pub fn note_restart_succeeded(&self, session_id: &str) {
        lock_recover(&self.restart_budget_resets).insert(session_id.to_owned());
    }

    pub fn take_restart_budget_resets(&self) -> HashSet<String> {
        std::mem::take(&mut *lock_recover(&self.restart_budget_resets))
    }

    pub fn take_startup_failures(&self) -> Vec<String> {
        lock_recover(&self.startup_failures).drain().collect()
    }

    pub fn note_explicit_retry(&self, session_id: &str) {
        lock_recover(&self.explicit_retries).insert(session_id.to_string());
    }

    pub fn take_explicit_retries(&self) -> Vec<String> {
        lock_recover(&self.explicit_retries).drain().collect()
    }
    pub fn take_startup_requeues(&self) -> Vec<String> {
        // RetirementComplete still owns a slot until the durable ACK.
        let lifecycle = lock_recover(&self.lifecycle);
        lock_recover(&self.startup_requeues)
            .extract_if(|id| lifecycle.can_reuse_or_admit(id) && !lifecycle.is_running(id))
            .collect()
    }

    pub fn take_respawned_in_place(&self) -> Vec<String> {
        lock_recover(&self.respawned_in_place).drain().collect()
    }

    /// Sessions parked on a compatibility rejection for `binary` with no live worker.
    pub async fn incompatible_sessions_for_binary(&self, binary: &str) -> Vec<String> {
        let candidates: Vec<String> = lock_recover(&self.incompatible_adapters)
            .iter()
            .filter(|(_, adapter)| {
                matches!(
                    adapter.evidence,
                    RepairEvidence::Compatibility | RepairEvidence::NeutralFallback
                ) && adapter.spec.command == binary
            })
            .map(|(id, _)| id.clone())
            .collect();
        let mut out = Vec::new();
        for id in candidates {
            if !self.is_running(&id).await {
                out.push(id);
            }
        }
        out
    }

    pub async fn worker_states_snapshot(&self) -> HashMap<String, WorkerSnapshot> {
        #[cfg(any(test, debug_assertions))]
        {
            let hook = BEFORE_WORKER_STATES_SNAPSHOT.with(|hook| hook.borrow_mut().take());
            if let Some(hook) = hook {
                hook();
            }
        }
        let workers = self.workers.lock().await;
        lock_recover(&self.lifecycle)
            .snapshot()
            .into_iter()
            .map(|(id, (phase, start))| {
                let native_session_id = workers
                    .get(&id)
                    .and_then(|worker| worker.native_session_id.clone());
                (
                    id,
                    WorkerSnapshot {
                        state: phase.into(),
                        start: start.map(Into::into),
                        native_session_id,
                    },
                )
            })
            .collect()
    }

    pub async fn worker_state(&self, session_id: &str) -> AcpWorkerState {
        lock_recover(&self.lifecycle).phase(session_id).into()
    }

    pub fn can_reuse_or_admit_worker(&self, session_id: &str) -> bool {
        lock_recover(&self.lifecycle).can_reuse_or_admit(session_id)
    }

    /// Whether the session has an existing or admitted worker whose retirement has not begun.
    /// A constructor counts before birth, as does a retained runner after losing its socket.
    pub fn has_unstopped_worker(&self, session_id: &str) -> bool {
        self.worker_not_stopping(
            session_id,
            true,
            crate::process::worker_registry::is_record_executing,
        )
    }

    /// Whether a prompt reaches the session's worker without launching another: one this
    /// daemon runs, or a runner it can attach to, which needs its socket and current protocol.
    pub fn has_reachable_worker(&self, session_id: &str) -> bool {
        use crate::process::worker_registry;
        self.worker_not_stopping(session_id, false, |record| {
            worker_registry::is_record_live(record) && worker_registry::is_runner_current(record)
        })
    }

    fn worker_not_stopping(
        &self,
        session_id: &str,
        include_pre_birth: bool,
        recorded: impl FnOnce(&crate::process::worker_registry::WorkerRecord) -> bool,
    ) -> bool {
        use crate::process::worker_registry;
        if self.stop_in_flight(session_id) || worker_registry::stop_requested(session_id) {
            return false;
        }
        {
            let lifecycle = lock_recover(&self.lifecycle);
            match lifecycle.phase(session_id) {
                WorkerPhase::Stopping => return false,
                WorkerPhase::Running => return true,
                WorkerPhase::Resuming => {
                    // A cancelled constructor remains Resuming until the stop claims its debt.
                    if lifecycle
                        .current_lease(session_id)
                        .is_some_and(|lease| lease.cancellation().is_cancelled())
                    {
                        return false;
                    }
                    if include_pre_birth {
                        return true;
                    }
                }
                WorkerPhase::Absent => {}
            }
        }
        worker_registry::load(session_id)
            .ok()
            .flatten()
            .as_ref()
            .is_some_and(recorded)
    }

    /// Erase the retired session's journal before releasing its publication sequence.
    pub fn forget_session(&self, session_id: &str) -> Result<(), SupervisorError> {
        self.forget_with(session_id, || {
            self.sink
                .clear_session_events(session_id, Arc::clone(&self.next_seqs))
        })
    }

    fn forget_with(
        &self,
        session_id: &str,
        clear: impl FnOnce() -> anyhow::Result<()>,
    ) -> Result<(), SupervisorError> {
        let mut lifecycle = lock_recover(&self.lifecycle);
        if lifecycle.phase(session_id) == WorkerPhase::Resuming {
            // Retain the cancelled producer until its runner and scope settle.
            _ = lifecycle.begin_stop(session_id, "user_stopped", false);
            drop(lifecycle);
            self.worker_notify.notify_waiters();
            return Err(SupervisorError::TeardownPending(session_id.into()));
        }
        if !lifecycle.forget(session_id) {
            return Err(SupervisorError::TeardownPending(session_id.into()));
        }
        drop(lifecycle);
        clear().map_err(|error| {
            warn!(target: "acp.supervisor", session = %session_id, %error,
                "could not clear the retired session journal");
            SupervisorError::NativeStoreUnavailable
        })?;
        lock_recover(&self.incompatible_adapters).remove(session_id);
        lock_recover(&self.startup_requeues).remove(session_id);
        lock_recover(&self.startup_failures).remove(session_id);
        lock_recover(&self.explicit_retries).remove(session_id);
        lock_recover(&self.respawned_in_place).remove(session_id);
        lock_recover(&self.retired_through).remove(session_id);
        lock_recover(&self.orphan_stops).remove(session_id);
        Ok(())
    }

    /// Forget a session whose Structured history is going away and delete its events behind every
    /// queued write. The writer then refuses any publication still carrying the removed counter's
    /// life. `checked` reports a failed delete.
    pub fn purge_session(&self, session_id: &str, checked: bool) -> anyhow::Result<()> {
        self.forget_with(session_id, || {
            let removed = lock_recover(&self.next_seqs).remove(session_id);
            let life = removed.map(|counter| {
                counter.retired.store(true, Ordering::Release);
                counter.life
            });
            self.sink.delete_session_events(session_id, life, checked)
        })?;
        crate::acp::mcp_stamp::McpStamp::forget(session_id)
    }

    /// Seed seq counters from the event store's stored maxima.
    pub fn hydrate_seqs(&self, pairs: impl IntoIterator<Item = (String, u64)>) {
        for (session_id, stored) in pairs {
            self.observe_stored_seq(&session_id, stored);
        }
    }

    pub fn idle_observation(&self, session_id: &str) -> Option<(Lease, u64)> {
        let lifecycle = match self.lifecycle.try_lock() {
            Ok(lifecycle) => lifecycle,
            Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return None,
        };
        let (lease, _) = lifecycle.running(session_id)?;
        let activity = try_activity_seq(&self.next_seqs, session_id)?;
        Some((lease, activity))
    }

    /// Recheck the worker epoch at canonical mutation, without reversing the
    /// producer's lifecycle -> native lock order. The caller releases its
    /// native lock before reacquiring after contention.
    pub fn commit_native_observation<T>(
        &self,
        session_id: &str,
        epoch: Option<u64>,
        mutation: impl FnOnce() -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let lifecycle = self
            .lifecycle
            .try_lock()
            .map_err(|_| anyhow::Error::new(NativeObservationBusy))?;
        anyhow::ensure!(
            match epoch {
                Some(epoch) => lifecycle
                    .current_lease(session_id)
                    .is_some_and(|lease| lease.epoch() == epoch),
                None => lifecycle.phase(session_id) == WorkerPhase::Absent,
            },
            crate::session::LifecycleReservationError::Superseded
        );
        mutation()
    }

    /// Raise a session's counter to at least `seq`, for a write that reached the store without
    /// going through this supervisor. Takes the allocator's own lock and never lowers it, so a
    /// provider append cannot rewind a seq a worker already allocated or allocate the same one
    /// twice.
    pub fn observe_stored_seq(&self, session_id: &str, seq: u64) {
        let counter = sequence_slot(&self.next_seqs, session_id);
        let mut last = lock_recover(&counter.next);
        if *last < seq {
            *last = seq;
            counter
                .last
                .store(seq, std::sync::atomic::Ordering::Release);
        }
    }

    /// Reserve `len` seqs for a block that does not come from the worker, and run `write` under
    /// the session's allocator so no worker publish can take a seq inside the block. `write`
    /// reports whether it stored the block; a block that was not written gives its seqs back,
    /// so a refused duplicate leaves no gap. `write` must not allocate a seq for this session.
    pub fn append_block<T>(
        &self,
        session_id: &str,
        len: usize,
        write: impl FnOnce(u64) -> (T, bool),
    ) -> T {
        let counter = sequence_slot(&self.next_seqs, session_id);
        sink::blocking_io(|| {
            let mut last = lock_recover(&counter.next);
            let first = last.saturating_add(1);
            *last = first.saturating_add(u64::try_from(len).unwrap_or(0).saturating_sub(1));
            counter
                .last
                .store(*last, std::sync::atomic::Ordering::Release);
            let (result, written) = write(first);
            if !written {
                *last = first.saturating_sub(1);
                counter
                    .last
                    .store(*last, std::sync::atomic::Ordering::Release);
            }
            result
        })
    }

    /// The last seq allocated for the session, 0 before any. Never waits on a publish in
    /// progress, so it is safe under other locks.
    pub fn latest_seq(&self, session_id: &str) -> u64 {
        latest_seq_in(&self.next_seqs, session_id)
    }

    /// `latest_seq`, or `None` while a publish holds the counter: its event may not be queued yet,
    /// so a flush would miss it.
    pub fn settled_seq(&self, session_id: &str) -> Option<u64> {
        try_lock_recover(&sequence_slot(&self.next_seqs, session_id).next).map(|last| *last)
    }

    /// Exclude sequence allocation while committing a decision based on the log.
    pub fn with_sequence_lock<T>(&self, session_id: &str, f: impl FnOnce(u64) -> T) -> T {
        let counter = sequence_slot(&self.next_seqs, session_id);
        let last = lock_recover(&counter.next);
        f(*last)
    }

    /// Whether a publish holds the session's seq counter.
    #[cfg(any(test, debug_assertions))]
    pub fn test_seq_counter_held(&self, session_id: &str) -> bool {
        matches!(
            sequence_slot(&self.next_seqs, session_id).next.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        )
    }

    /// The `(epoch, seq)` the session's last install published through for the worker it
    /// replaced. Takes only its own lock, so it is safe under other locks.
    pub fn retired_through(&self, session_id: &str) -> Option<(u64, u64)> {
        lock_recover(&self.retired_through).get(session_id).copied()
    }

    pub fn current_lease(&self, session_id: &str) -> Option<Lease> {
        lock_recover(&self.lifecycle).current_lease(session_id)
    }

    pub fn refusal_slot_epoch(&self, session_id: &str) -> u64 {
        lock_recover(&self.lifecycle).slot_epoch(session_id)
    }

    /// The exact pending launch may hold queue entries, not deliver Native input.
    pub fn pending_queue_start_phase(
        &self,
        row: &crate::session::Instance,
        attempt: &crate::acp::establishment::EstablishmentAttempt,
    ) -> Option<crate::acp::runner_lifecycle::WorkerPhase> {
        use crate::acp::runner_lifecycle::WorkerPhase;

        let lifecycle = lock_recover(&self.lifecycle);
        let lease = lifecycle.current_lease(&row.id)?;
        if lease.cancellation().is_cancelled()
            || attempt.producer != Some(lease.producer_id())
            || attempt.generation != row.lifecycle_generation
            || !lease.admission().is_some_and(|admission| {
                admission.generation == attempt.generation
                    && admission.establishment.as_deref() == Some(attempt)
            })
        {
            return None;
        }
        let phase = lifecycle.phase(&row.id);
        match phase {
            WorkerPhase::Resuming => Some(phase),
            WorkerPhase::Running if lease.spawned_runner().is_some() => Some(phase),
            _ => None,
        }
    }

    /// The running epoch, for a caller that must stop only that epoch.
    pub fn running_lease(&self, session_id: &str) -> Option<Lease> {
        lock_recover(&self.lifecycle)
            .running(session_id)
            .map(|(lease, _)| lease)
    }

    /// Whether this session has a worker up or coming up.
    pub async fn is_running(&self, session_id: &str) -> bool {
        lock_recover(&self.lifecycle).is_running(session_id)
    }

    pub async fn is_current_worker_generation(&self, id: &str, generation: u64) -> bool {
        self.workers
            .lock()
            .await
            .get(id)
            .is_some_and(|worker| worker.lease.epoch() == generation)
    }

    /// Automatic respawns retain the originating launch; a new launch supersedes it.
    pub async fn is_current_launch(&self, session_id: &str, launch_epoch: u64) -> bool {
        self.workers
            .lock()
            .await
            .get(session_id)
            .is_some_and(|worker| worker.launch_epoch == launch_epoch)
    }

    /// Return the native store owned by the current worker only when it still
    /// owns the ACP identity being handed back to a terminal.
    pub async fn native_handoff_store(
        &self,
        session_id: &str,
        acp_session_id: &str,
    ) -> Option<crate::session::ExecutionBinding> {
        let workers = self.workers.lock().await;
        let handle = workers.get(session_id)?;
        if !lock_recover(&self.lifecycle).is_running(session_id)
            || handle.native_session_id.as_deref() != Some(acp_session_id)
        {
            return None;
        }
        handle.client.native_store.clone()
    }

    /// Whether the running worker's proxy claims `rate_limit` and has not lost it.
    pub async fn proxy_handles_rate_limit(&self, session_id: &str) -> bool {
        let workers = self.workers.lock().await;
        workers.get(session_id).is_some_and(|handle| {
            lock_recover(&self.lifecycle).is_running(session_id)
                && handle.client.handles_rate_limit()
        })
    }

    /// Whether this daemon holds the session's lease in any phase, including stopping.
    pub async fn is_owned(&self, session_id: &str) -> bool {
        lock_recover(&self.lifecycle).is_owned(session_id)
    }

    pub async fn count(&self) -> usize {
        self.workers.lock().await.len()
    }

    /// Register an HTTP spawn before it acquires submission and instance
    /// guards. The stop endpoint uses this token to wake that path promptly.
    pub fn begin_spawn_request(
        &self,
        session_id: &str,
    ) -> Result<PendingSpawnGuard, SupervisorError> {
        let mut requests = lock_recover(&self.spawn_requests);
        if let Some(error) = requests.admission_error(session_id, false) {
            return Err(error);
        }
        if lock_recover(&self.restart_requests).contains_key(session_id) {
            return Err(SupervisorError::RestartInProgress(session_id.to_string()));
        }
        let request_id = self.next_spawn_request_id.fetch_add(1, Ordering::Relaxed);
        let cancellation = CancellationToken::new();
        requests
            .pending
            .entry(session_id.to_string())
            .or_default()
            .insert(request_id, cancellation.clone());
        Ok(PendingSpawnGuard {
            session_id: session_id.to_string(),
            request_id,
            cancellation,
            requests: Arc::clone(&self.spawn_requests),
        })
    }

    pub fn begin_switch_request(
        &self,
        session_id: &str,
    ) -> Result<SwitchRequestGuard, SupervisorError> {
        let mut requests = lock_recover(&self.spawn_requests);
        if lock_recover(&self.restart_requests).contains_key(session_id) {
            return Err(SupervisorError::RestartInProgress(session_id.to_string()));
        }
        match requests
            .switches
            .entry(session_id.to_owned())
            .or_insert(SwitchOwner::Requests(0))
        {
            SwitchOwner::Requests(count) => *count += 1,
            SwitchOwner::Recovery => return Err(SupervisorError::RegistryBusy),
        }
        Ok(SwitchRequestGuard {
            session_id: session_id.to_string(),
            requests: Arc::clone(&self.spawn_requests),
        })
    }

    pub fn try_begin_switch_recovery(&self, session_id: &str) -> Option<SwitchRequestGuard> {
        let mut requests = lock_recover(&self.spawn_requests);
        if requests.switches.contains_key(session_id)
            || lock_recover(&self.restart_requests).contains_key(session_id)
        {
            return None;
        }
        requests
            .switches
            .insert(session_id.to_owned(), SwitchOwner::Recovery);
        Some(SwitchRequestGuard {
            session_id: session_id.to_owned(),
            requests: Arc::clone(&self.spawn_requests),
        })
    }

    /// Fence replacement admission and cancel every spawn that has not yet
    /// acquired a Lease. The lifecycle stop still owns any already-admitted
    /// launch and its physical teardown.
    pub async fn begin_stop_request(
        &self,
        session_id: &str,
        reason: &str,
        expected_lease: Option<&Lease>,
        captured: bool,
    ) -> StopRequestGuard {
        self.begin_stop_request_with(
            session_id,
            reason,
            expected_lease,
            captured,
            StopTerminal::Publish,
            None,
        )
        .await
    }

    pub(super) async fn begin_stop_request_with(
        &self,
        session_id: &str,
        reason: &str,
        expected_lease: Option<&Lease>,
        captured: bool,
        terminal: StopTerminal,
        initiator: Option<&str>,
    ) -> StopRequestGuard {
        self.begin_stop_request_with_pending_cancellation(
            session_id,
            reason,
            expected_lease,
            captured,
            true,
            StopCarry {
                carry_to: None,
                terminal,
                initiator,
            },
        )
        .await
    }

    /// A Restart's stop. A cancelled respawn's carried prompts move to the
    /// restart in the same step as the cancel, before the drain can clear them.
    pub async fn begin_restart_stop_request(
        &self,
        session_id: &str,
        restart: &RestartRequestGuard,
    ) -> StopRequestGuard {
        self.begin_stop_request_with_pending_cancellation(
            session_id,
            "user_stopped",
            None,
            false,
            true,
            StopCarry {
                carry_to: Some(restart.carried()),
                terminal: StopTerminal::Publish,
                initiator: None,
            },
        )
        .await
    }

    /// Resume already owns launch exclusion. Fence its captured retirement
    /// without cancelling the pending request that is performing that resume.
    pub(super) async fn begin_retirement_request(
        &self,
        session_id: &str,
        expected_lease: Option<&Lease>,
    ) -> StopRequestGuard {
        self.begin_stop_request_with_pending_cancellation(
            session_id,
            "user_stopped",
            expected_lease,
            true,
            false,
            StopCarry {
                carry_to: None,
                terminal: StopTerminal::Publish,
                initiator: None,
            },
        )
        .await
    }

    /// Fence new admission without cancelling pending requests or the current constructor.
    pub fn fence_spawn_admission(&self, session_id: &str) -> StopRequestGuard {
        self.acquire_spawn_fence(session_id, false, false)
    }

    fn acquire_spawn_fence(
        &self,
        session_id: &str,
        is_stop: bool,
        cancels_launches: bool,
    ) -> StopRequestGuard {
        let mut requests = lock_recover(&self.spawn_requests);
        if cancels_launches {
            // Published with the fence, before any launch is cancelled or woken.
            *requests
                .launch_cancelling_stops
                .entry(session_id.to_string())
                .or_default() += 1;
        }
        let request_id = if let Some(fence) = requests.stop_fences.get_mut(session_id) {
            fence.owners += 1;
            fence.stop_owners += usize::from(is_stop);
            fence.request_id
        } else {
            let request_id = self.next_stop_request_id.fetch_add(1, Ordering::Relaxed);
            requests.stop_fences.insert(
                session_id.to_string(),
                SpawnFence {
                    request_id,
                    owners: 1,
                    stop_owners: usize::from(is_stop),
                },
            );
            request_id
        };
        StopRequestGuard {
            session_id: session_id.to_string(),
            request_id,
            requests: Arc::clone(&self.spawn_requests),
            is_stop,
            cancelled_pending: 0,
            cancelled_producer: None,
            terminal: StopTerminal::Publish,
        }
    }

    async fn begin_stop_request_with_pending_cancellation(
        &self,
        session_id: &str,
        reason: &str,
        expected_lease: Option<&Lease>,
        captured: bool,
        cancel_pending: bool,
        StopCarry {
            carry_to,
            terminal,
            initiator,
        }: StopCarry<'_>,
    ) -> StopRequestGuard {
        let mut stop_request = self.acquire_spawn_fence(session_id, true, cancel_pending);
        stop_request.cancelled_pending = {
            let requests = lock_recover(&self.spawn_requests);
            let mut cancelled = 0;
            if let Some(pending) = requests.pending.get(session_id).filter(|_| cancel_pending) {
                for cancellation in pending.values() {
                    if !cancellation.is_cancelled() {
                        cancelled += 1;
                    }
                    cancellation.cancel();
                }
            }
            cancelled
        };
        let workers = self.workers.lock().await;
        stop_request.terminal = terminal;
        let cancelled_producer = {
            let mut lifecycle = lock_recover(&self.lifecycle);
            let current = lifecycle.current_lease(session_id);
            let matches_target =
                expected_lease.is_some_and(|expected| current.as_ref() == Some(expected));
            if !captured || matches_target {
                let was_cancelled = current
                    .as_ref()
                    .is_some_and(|lease| lifecycle.cancel_requested(lease).is_some());
                // Moved prompts end on the replacement, so this stop owes no Stopped.
                let carried = carry_to.and_then(|_| {
                    current
                        .as_ref()
                        .and_then(|lease| lease.carried_prompts())
                        .filter(|carried| !carried.is_empty())
                });
                let original_terminal = terminal;
                let terminal = if carried.is_some() {
                    StopTerminal::Handoff
                } else {
                    terminal
                };
                let cancelled = lifecycle.request_stop(session_id, reason, initiator, terminal);
                #[cfg(test)]
                if let Some(hook) = self.carrier_snapshot_hook.lock().unwrap().take() {
                    hook();
                }
                if let (true, Some(carry_to), Some(carried)) = (cancelled, carry_to, carried) {
                    let moved = carried.take();
                    if moved.is_empty() {
                        // The worker drained the carrier first: nothing ends the turn.
                        lifecycle.request_stop(session_id, reason, initiator, original_terminal);
                    } else {
                        stop_request.terminal = StopTerminal::Handoff;
                    }
                    // A stop that closed the restart's carrier owns these turns' Stopped
                    // through its Publish upgrade of the Handoff debt; dropping is right.
                    _ = carry_to.try_extend(moved);
                }
                current
                    .filter(|_| cancelled && !was_cancelled)
                    .map(|lease| lease.producer_id())
            } else {
                None
            }
        };
        drop(workers);
        if cancelled_producer.is_some() {
            self.worker_notify.notify_waiters();
        }
        stop_request.cancelled_producer = cancelled_producer;
        stop_request
    }

    /// Whether a stop is in flight for this session, so a launch refused now was refused by it.
    pub fn stop_in_flight(&self, session_id: &str) -> bool {
        lock_recover(&self.spawn_requests)
            .stop_fences
            .get(session_id)
            .is_some_and(|fence| fence.stop_owners > 0)
    }

    /// How many launch-cancelling stops this session has seen; a later read that differs
    /// means one began in between.
    pub fn launch_cancelling_stops(&self, session_id: &str) -> u64 {
        lock_recover(&self.spawn_requests)
            .launch_cancelling_stops
            .get(session_id)
            .copied()
            .unwrap_or(0)
    }

    /// Claim the session's restart lane while holding the same gate used by
    /// `begin_resume`, so an explicit launch cannot slip past the claim.
    pub async fn try_begin_restart_with_reason(
        &self,
        session_id: &str,
    ) -> Result<RestartRequestGuard, RestartClaimConflict> {
        let _workers = self.workers.lock().await;
        let spawn_requests = lock_recover(&self.spawn_requests);
        if spawn_requests
            .stop_fences
            .get(session_id)
            .is_some_and(|fence| fence.owners > fence.stop_owners)
        {
            return Err(RestartClaimConflict::Purge);
        }
        if spawn_requests.switches.contains_key(session_id) {
            return Err(RestartClaimConflict::Switch);
        }
        let mut requests = lock_recover(&self.restart_requests);
        if requests.contains_key(session_id) {
            return Err(RestartClaimConflict::Restart);
        }
        let request_id = self.next_restart_request_id.fetch_add(1, Ordering::Relaxed);
        let cancellation = CancellationToken::new();
        let carried = crate::acp::acp_client::CarriedPrompts::default();
        requests.insert(
            session_id.to_string(),
            (request_id, cancellation.clone(), carried.clone()),
        );
        Ok(RestartRequestGuard {
            session_id: session_id.to_string(),
            request_id,
            cancellation,
            carried,
            requests: Arc::clone(&self.restart_requests),
        })
    }

    pub fn restart_in_progress(&self, session_id: &str) -> bool {
        lock_recover(&self.restart_requests).contains_key(session_id)
    }

    /// Serialize with resume admission, then cancel any restart that has not settled yet.
    pub async fn cancel_restart_request(&self, session_id: &str) {
        let _workers = self.workers.lock().await;
        if let Some((_, cancellation, _)) = lock_recover(&self.restart_requests).get(session_id) {
            cancellation.cancel();
        }
    }
}

/// Idle observation must not wait for another publisher's durable store I/O.
fn try_activity_seq(next_seqs: &SeqMap, session_id: &str) -> Option<u64> {
    let sessions = match next_seqs.try_lock() {
        Ok(sessions) => sessions,
        Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => return None,
    };
    let Some(counter) = sessions.get(session_id) else {
        return Some(0);
    };
    let activity = match counter.next.try_lock() {
        Ok(activity) => activity,
        Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => return None,
    };
    Some(*activity)
}

fn latest_seq_in(next_seqs: &SeqMap, session_id: &str) -> u64 {
    lock_recover(next_seqs)
        .get(session_id)
        .map_or(0, |counter| counter.last.load(Ordering::Acquire))
}

fn sequence_slot(next_seqs: &SeqMap, session_id: &str) -> Arc<SeqCounter> {
    let mut sequences = lock_recover(next_seqs);
    match sequences.get(session_id) {
        Some(slot) => Arc::clone(slot),
        None => {
            let slot = Arc::new(SeqCounter::default());
            sequences.insert(session_id.to_owned(), Arc::clone(&slot));
            slot
        }
    }
}

fn with_session_sequence<T>(
    next_seqs: &SeqMap,
    session_id: &str,
    publish: impl FnOnce(&Arc<SeqCounter>, &mut u64) -> T,
) -> T {
    sink::blocking_io(|| loop {
        let slot = sequence_slot(next_seqs, session_id);
        let mut current = lock_recover(&slot.next);
        if slot.retired.load(Ordering::Acquire) {
            continue;
        }
        let result = publish(&slot, &mut current);
        slot.last.store(*current, Ordering::Release);
        return result;
    })
}

fn with_publication_seq<T>(
    next_seqs: &SeqMap,
    session_id: &str,
    publish: impl FnOnce(u64) -> T,
) -> T {
    with_session_sequence(next_seqs, session_id, |slot, current| {
        publish(slot.allocate(current))
    })
}

/// Queue owned host DATA on the same writer order as SDK completion.
/// Return only the actual allocated seq and store outcome, outside all seq locks.
fn publish_next_persisted<S: BroadcastSink + ?Sized>(
    sink: &S,
    next_seqs: &Arc<SeqMap>,
    session_id: &str,
    data: crate::acp::event_sender::AcpEventData,
) -> (u64, bool) {
    sink.queue_persisted(session_id, Arc::clone(next_seqs), data, None)
        .wait()
        .expect("event writer ended before completing host publication")
}

impl SupervisorError {
    /// Builds `SpawnCancelled` and logs the raising site.
    #[track_caller]
    pub fn spawn_cancelled(session_id: impl Into<String>) -> Self {
        Self::spawn_cancelled_at(session_id, std::panic::Location::caller())
    }

    /// For async callers, which capture `Location::caller()` before the future starts.
    pub(crate) fn spawn_cancelled_at(
        session_id: impl Into<String>,
        site: &'static std::panic::Location<'static>,
    ) -> Self {
        let session_id = session_id.into();
        warn!(target: "acp.supervisor", %site, session = %session_id, "spawn cancelled");
        Self::SpawnCancelled(session_id)
    }
}

fn try_lock_recover<T>(m: &std::sync::Mutex<T>) -> Option<std::sync::MutexGuard<'_, T>> {
    match m.try_lock() {
        Ok(lock) => Some(lock),
        Err(std::sync::TryLockError::Poisoned(err)) => Some(err.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => None,
    }
}

fn lock_recover<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| {
        warn!(
            target: "acp.supervisor",
            "recovered poisoned supervisor lock"
        );
        e.into_inner()
    })
}

#[cfg(test)]
mod tests {
    #[test]
    #[serial_test::serial]
    fn known_failed_adapter_keeps_exact_spec_until_admitted_revision_changes() {
        let _guard = crate::session::test_support::isolate_app_dir();
        let registry = crate::acp::AgentRegistry::with_defaults();
        let mut row = registry
            .launched_row("opencode", &Default::default())
            .unwrap()
            .clone();
        row.source = crate::acp::resolved_agent::AcpAgentSource::Plugin {
            plugin_id: "acme.opencode".into(),
        };
        row.approved_revision = Some("approved-before-restart".into());
        let mut spec = row.spec.clone();
        spec.command = "/exact/failed-opencode".into();
        let failed = IncompatibleAdapter {
            agent: "opencode".into(),
            spec,
            fallback: false,
            evidence: RepairEvidence::Compatibility,
            command_override: None,
            row: Some(Box::new(row.clone())),
        };
        assert_eq!(
            failed.spec_for("opencode", Some(&row)).unwrap().command,
            "/exact/failed-opencode"
        );
        assert!(failed.spec_for("claude", Some(&row)).is_none());
        let mut proxy = IncompatibleAdapter {
            agent: failed.agent.clone(),
            spec: failed.spec.clone(),
            fallback: false,
            evidence: RepairEvidence::ProxyOnly,
            command_override: None,
            row: failed.row.clone(),
        };
        assert!(proxy.matches_row("opencode", Some(&row)));
        assert!(proxy.spec_for("opencode", Some(&row)).is_none());
        row.approved_revision = Some("reapproved-after-update".into());
        assert!(failed.spec_for("opencode", Some(&row)).is_none());
        assert!(!proxy.matches_row("opencode", Some(&row)));
        proxy.row = None;
        assert!(!proxy.matches_row("opencode", Some(&row)));
    }

    use super::test_support::*;
    use super::*;

    #[tokio::test]
    #[serial_test::serial]
    async fn a_fresh_builtin_failure_identifies_its_repair_target() {
        let _guard = crate::session::test_support::isolate_app_dir();
        let sup = Supervisor::new(VecSink::new());
        let registry = crate::acp::AgentRegistry::with_defaults();
        let mut config = runner_config(PathBuf::from("unused"));
        config.agent_key = "opencode".into();
        config.spec = registry
            .launched_row("opencode", &Default::default())
            .unwrap()
            .spec
            .clone();
        IncompatibleAdapter::record(
            &sup.incompatible_adapters,
            "repair",
            &config,
            Some(RepairEvidence::Compatibility),
        );

        let failed = sup
            .failed_adapter(
                "repair",
                "opencode",
                "default",
                Path::new("/tmp/repair"),
                None,
            )
            .await
            .expect("a fresh builtin failure identifies its target");
        assert_eq!(failed.spec, config.spec);
        assert!(failed.fallback_baseline.is_none());
        IncompatibleAdapter::record(&sup.incompatible_adapters, "repair", &config, None);
        let failed = sup
            .failed_adapter(
                "repair",
                "opencode",
                "default",
                Path::new("/tmp/repair"),
                None,
            )
            .await
            .unwrap();
        assert_eq!(failed.spec, config.spec);
        assert!(failed.fallback_baseline.is_none());
        assert_eq!(
            sup.incompatible_sessions_for_binary(&config.spec.command)
                .await,
            ["repair"]
        );
        // Neutral boot without a bundled replacement keeps the primary spec as its baseline.
        config.degraded = Some("Proxy unavailable".into());
        IncompatibleAdapter::record(&sup.incompatible_adapters, "repair", &config, None);
        let failed = sup
            .failed_adapter(
                "repair",
                "opencode",
                "default",
                Path::new("/tmp/repair"),
                None,
            )
            .await
            .unwrap();
        assert_eq!(failed.spec, config.spec);
        assert!(failed.fallback_baseline.is_none());
        config.degraded = None;
        IncompatibleAdapter::record(&sup.incompatible_adapters, "repair", &config, None);
        assert!(sup
            .failed_adapter(
                "repair",
                "opencode",
                "default",
                Path::new("/tmp/repair"),
                None,
            )
            .await
            .is_none());
        IncompatibleAdapter::record(
            &sup.incompatible_adapters,
            "repair",
            &config,
            Some(RepairEvidence::Compatibility),
        );
        IncompatibleAdapter::record(
            &sup.incompatible_adapters,
            "repair",
            &config,
            Some(RepairEvidence::ProxyOnly),
        );
        assert!(sup
            .failed_adapter(
                "repair",
                "opencode",
                "default",
                Path::new("/tmp/repair"),
                None
            )
            .await
            .is_none());
        assert!(
            sup.has_current_proxy_failure(
                "repair",
                "opencode",
                "default",
                Path::new("/tmp/repair"),
                None
            )
            .await
        );
        assert!(sup
            .incompatible_sessions_for_binary(&config.spec.command)
            .await
            .is_empty());
        IncompatibleAdapter::record(&sup.incompatible_adapters, "repair", &config, None);
        assert!(
            !sup.has_current_proxy_failure(
                "repair",
                "opencode",
                "default",
                Path::new("/tmp/repair"),
                None
            )
            .await
        );
        assert!(sup
            .failed_adapter(
                "repair",
                "opencode",
                "default",
                Path::new("/tmp/repair"),
                None
            )
            .await
            .is_none());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn repair_evidence_cannot_repair_an_old_detect_as_base() {
        let _guard = crate::session::test_support::isolate_app_dir();
        let agent = "repair-alias";
        let set_base = |base: &str| {
            crate::session::config::update_config(|config| {
                config
                    .session
                    .agent_detect_as
                    .insert(agent.into(), base.into());
            })
            .unwrap();
        };
        let sup = Supervisor::new(VecSink::new());
        let project = Path::new("/tmp/repair");
        let mut config = runner_config(PathBuf::from("unused"));
        config.agent_key = agent.into();
        for evidence in [
            RepairEvidence::Compatibility,
            RepairEvidence::MissingConnector,
        ] {
            set_base("gemini");
            config.spec = sup.resolve_agent(agent, "default", project).await.unwrap();
            IncompatibleAdapter::record(&sup.incompatible_adapters, "s", &config, Some(evidence));
            let failed = sup
                .failed_adapter("s", agent, "default", project, None)
                .await
                .unwrap();
            assert_eq!(failed.spec, config.spec);
            assert!(failed.fallback_baseline.is_none());
            assert_eq!(
                failed.missing_connector,
                evidence == RepairEvidence::MissingConnector
            );
            set_base("codex");
            assert_eq!(
                sup.resolve_agent(agent, "default", project)
                    .await
                    .unwrap()
                    .command,
                "codex-acp"
            );
            assert!(sup
                .failed_adapter("s", agent, "default", project, None)
                .await
                .is_none());
        }
    }

    #[test]
    fn unrelated_launch_failures_do_not_identify_a_missing_connector() {
        let config = runner_config(PathBuf::from("unused"));
        let failed = std::sync::Mutex::default();
        for error in [
            AcpError::Spawn("binary not found".into()),
            AcpError::Transport("connector exited".into()),
            AcpError::AuthRequired("authentication required".into()),
            AcpError::AgentCliMissing {
                agent: "CLI".into(),
                message: "not found".into(),
            },
            AcpError::ProjectPathMissing {
                path: "missing-dir".into(),
            },
            AcpError::AdapterDefinitionChanged {
                plugin_id: "old-plugin".into(),
            },
            AcpError::AdapterUnavailable {
                adapter: "fixture".into(),
                reason: crate::acp::state::AdapterUnavailable::AutoInstallOff,
                repair: None,
                message: "automatic installation disabled".into(),
            },
        ] {
            IncompatibleAdapter::record_launch_failure(
                &failed,
                "s",
                &config,
                &AcpError::ConnectorMissing("fixture".into()),
            );
            assert!(lock_recover(&failed)["s"]
                .spec_for(&config.agent_key, None)
                .is_some());
            IncompatibleAdapter::record_launch_failure(&failed, "s", &config, &error);
            assert!(!lock_recover(&failed).contains_key("s"), "{error}");
        }
    }

    #[tokio::test]
    async fn explicit_restart_guard_serializes_same_session_and_releases_on_drop() {
        let sup = Supervisor::new(VecSink::new());
        let first = sup
            .try_begin_restart_with_reason("s-restart")
            .await
            .expect("first restart claims the session");

        assert!(sup
            .try_begin_restart_with_reason("s-restart")
            .await
            .is_err());
        assert!(sup.try_begin_restart_with_reason("s-other").await.is_ok());

        drop(first);
        assert!(sup.try_begin_restart_with_reason("s-restart").await.is_ok());
    }

    #[tokio::test]
    async fn restart_claims_exclude_switches_and_purge_fences() {
        let sup = Supervisor::new(VecSink::new());
        let switching = sup.begin_switch_request("s").unwrap();
        assert!(sup.try_begin_restart_with_reason("s").await.is_err());
        drop(switching);
        let restart = sup.try_begin_restart_with_reason("s").await.unwrap();
        assert!(matches!(
            sup.begin_switch_request("s"),
            Err(SupervisorError::RestartInProgress(_))
        ));
        assert!(matches!(
            sup.begin_spawn_request("s"),
            Err(SupervisorError::RestartInProgress(_))
        ));
        assert!(sup.begin_switch_request("other").is_ok());
        drop(restart);
        assert!(sup.begin_switch_request("s").is_ok());
        assert!(sup.begin_spawn_request("s").is_ok());
        let purge = sup.fence_spawn_admission("s");
        assert!(matches!(
            sup.try_begin_restart_with_reason("s").await,
            Err(RestartClaimConflict::Purge)
        ));
        drop(purge);
        assert!(sup.try_begin_restart_with_reason("s").await.is_ok());
    }

    #[tokio::test]
    async fn respawned_worker_rejects_the_prior_generation() {
        let sup = Supervisor::new(VecSink::new());
        let first = sup.test_insert_worker("s-generation").await;
        let second = sup.test_respawn_worker("s-generation").await;

        assert_ne!(first, second);
        assert!(
            !sup.is_current_worker_generation("s-generation", first)
                .await
        );
        assert!(
            sup.is_current_worker_generation("s-generation", second)
                .await
        );
    }

    #[tokio::test]
    async fn cancelled_stop_request_drops_fence_before_fresh_admission() {
        let sup = Arc::new(Supervisor::new(VecSink::new()));
        let workers = sup.workers.lock().await;
        let stopping = {
            let sup = Arc::clone(&sup);
            tokio::spawn(async move {
                sup.begin_stop_request("s-fence-cancel", "user_stopped", None, false)
                    .await
            })
        };

        // The stop request must publish its fence before waiting for workers.
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while !lock_recover(&sup.spawn_requests)
                .stop_fences
                .contains_key("s-fence-cancel")
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("stop fence is published");
        assert!(lock_recover(&sup.spawn_requests)
            .stop_fences
            .contains_key("s-fence-cancel"));
        assert!(matches!(
            sup.begin_spawn_request("s-fence-cancel"),
            Err(SupervisorError::SpawnCancelled(_))
        ));

        stopping.abort();
        assert!(matches!(stopping.await, Err(join) if join.is_cancelled()));
        drop(workers);
        assert!(!lock_recover(&sup.spawn_requests)
            .stop_fences
            .contains_key("s-fence-cancel"));
        let fresh = sup
            .begin_spawn_request("s-fence-cancel")
            .expect("cancelled stop must not strand admission");
        drop(fresh);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_pre_birth_worker_counts_until_retirement_begins() {
        let _home = isolate_home();
        let sup = Supervisor::new(VecSink::new());
        let id = "s-pre-birth-retirement";
        let lease = sup.test_hold_starting(id);
        assert!(sup.has_unstopped_worker(id));
        assert!(!sup.has_reachable_worker(id));
        let admission_fence = sup.fence_spawn_admission(id);
        assert!(
            sup.has_unstopped_worker(id),
            "an admission fence is not a stop"
        );
        drop(admission_fence);

        let stop = sup
            .begin_stop_request(id, "user_stopped", None, false)
            .await;
        assert!(lease.cancellation().is_cancelled());
        assert!(!sup.has_unstopped_worker(id));
        drop(stop);
        assert!(
            !sup.has_unstopped_worker(id),
            "cancelled construction still owes retirement"
        );
    }

    #[tokio::test]
    async fn stop_fence_refuses_an_observing_explicit_resume_as_superseded() {
        use crate::process::worker_registry::ResumeAuthority::{Automatic, Explicit};
        let fence = |stop_owners| SpawnFence {
            request_id: 1,
            owners: 1,
            stop_owners,
        };
        let sup = Supervisor::new(VecSink::new());
        let id = "s-fence-observing";
        let resume = |authority, observed| {
            sup.begin_resume_observing(id, ResumeKind::Spawn, authority, observed)
        };

        lock_recover(&sup.spawn_requests)
            .stop_fences
            .insert(id.into(), fence(1));
        assert!(matches!(
            resume(Explicit, Some(None)).await,
            Err(SupervisorError::StopSuperseded(_))
        ));
        // A caller that observed nothing, or an automatic one, keeps the old refusal.
        assert!(matches!(
            resume(Explicit, None).await,
            Err(SupervisorError::SpawnCancelled(_))
        ));
        assert!(matches!(
            resume(Automatic, Some(None)).await,
            Err(SupervisorError::SpawnCancelled(_))
        ));

        // A purge fence is not a stop: it stays retryable.
        lock_recover(&sup.spawn_requests)
            .stop_fences
            .insert(id.into(), fence(0));
        assert!(matches!(
            resume(Explicit, Some(None)).await,
            Err(SupervisorError::PurgeInProgress(_))
        ));
    }
}
