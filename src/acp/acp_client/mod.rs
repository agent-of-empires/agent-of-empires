//! ACP client: aoe is the ACP client, the agent adapter the server.
//!
//! `AcpClient` launches or attaches to an agent and runs one long-lived
//! connection task (see `connection`) that owns the session; this module holds
//! the public surface, and each concern lives in a submodule.

mod aoe_ingress;
mod batch;
mod between_prompt;
mod close;
pub mod commands;
mod config_options;
pub mod connection;
pub mod control;
mod delete;
mod errors;
mod fs_handlers;
mod handshake;
pub mod lifecycle;
mod list;
mod opencode;
pub mod pending;
mod permission_handlers;
mod plan;
mod pre_assignment;
mod rate_limit;
mod raw_input;
pub(crate) use raw_input::background_resource_from_value as native_resource_start_cue;
pub mod reset;
mod resolve_command;
mod runner;
pub mod session_identity;
mod session_sandbox;
mod spawn;
mod steer;
#[cfg(any(test, debug_assertions))]
pub use steer::COMPACTION_FOLD_OBSERVED;
mod terminal_handlers;
#[cfg(any(test, debug_assertions))]
pub mod test_helpers;
#[cfg(any(test, debug_assertions))]
pub use test_helpers::{SdkTaskObservation, SdkTestGate, SdkTestOptions, TrackingObservation};
mod tool_context;
mod tool_output;
mod transcript_filter;
mod turns;
mod update_events;
pub(crate) use update_events::native_compaction_cue;
mod watchdog;

pub use close::CloseSessionOutcome;
pub(crate) use commands::ForceStopOutcome;
pub use commands::PromptInput;
pub use commands::{InitialPromptCancellation, PreparedInitialPrompt};
pub use connection::CANCEL_ESCALATION_GRACE;
pub use control::ControlLoss;
pub use delete::DeleteSessionOutcome;
pub(crate) use errors::public_diagnostic;
pub use errors::{is_authentication_failure, AcpError, IncompatibleAgentError};
pub use list::probe_option_catalog;
pub use list::{list_native_sessions, ListSessionsError};
pub use pre_assignment::CarriedPrompts;
pub use rate_limit::{refine_from_status, Observation, FIVE_HOUR_WINDOW_SECS};
pub use reset::ResetSessionOutcome;
#[cfg(any(test, debug_assertions))]
pub use resolve_command::skip_fixed_search_dirs;
pub use resolve_command::{
    adapter_needing_setup, check_admitted_plugin_adapter, derived_agent_cli_env, find_agent_binary,
    inject_agent_cli_env, install_pinned_adapter, is_bare_command, on_agent_path,
    resolve_agent_command, ResolvedAgentCommand, Unresolved,
};
pub(crate) use runner::wrap_in_scope;
#[cfg(any(test, debug_assertions))]
pub use runner::TestRunner;
pub use session_sandbox::{effective_launch_env, SessionSandbox};
pub(crate) use session_sandbox::{known_container_workdir, SandboxLayout};
pub(crate) use spawn::{
    allowlisted_env_pairs_for, host_environment_denyreason, prepend_path_dirs,
    provider_env_denyreason,
};
pub use spawn::{ProxyFailurePolicy, ProxySpec, SpawnConfig};
pub use turns::{CancelClaim, CancelOutcome, StopClaim, TurnProbe, TurnTracker};

use crate::acp::agent_compat::ExpectedAgent;
use crate::acp::agent_profiles;
use crate::acp::approvals::{ApprovalDecision, Nonce};
use crate::acp::elicitations::ElicitationResolution;
use crate::acp::event_store::AttachmentBlob;
use crate::acp::fs_handler::{FsPolicy, SandboxPathMap};
use crate::acp::state::{AcpConnectionPhase, AcpConnectionSource, AcpSessionId, TurnIdentity};
use crate::acp::terminal_handler::TerminalManager;
use crate::daemon::PromptAttachmentKind;
use agent_client_protocol::v1::schema::{
    AudioContent, BlobResourceContents, ContentBlock, EmbeddedResource, EmbeddedResourceResource,
    ImageContent, McpServer, TextContent, TextResourceContents,
};
use agent_client_protocol::ByteStreams;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
use tracing::Instrument;

use self::commands::{ClientCmd, ConnectMode, ForkCheck, ModeFailure, QueuedClientCmd};
pub use self::connection::ConnectionState;
use self::connection::{run_connection_task, ConnectionParams, RunnerLink};
use self::control::{connect_runner_control, wait_runner_registration, ShutdownControlOnDrop};
use self::delete::ACP_SESSION_DELETE_TIMEOUT;
use self::handshake::wait_for_handshake;
use self::lifecycle::TerminalClaim;
use self::pending::{ApprovalResolutionMessage, PendingResponders};
use self::pre_assignment::PreAssignment;
pub use self::reset::{SESSION_RESET_IN_TASK_TIMEOUT, SESSION_RESET_TIMEOUT};
use self::runner::spawn_runner_detached;
#[cfg(debug_assertions)]
use self::runner::take_injected_fresh_handshake_failure;
use self::spawn::spawn_subprocess;
use crate::acp::event_sender::{EventSender, SdkEvent};
use crate::session::capture::store::transcript_layout;
const CONNECTION_SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(2);
/// How long a confirmed mode switch waits for the adapter's answer.
const MODE_CONFIRM_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

struct ShutdownTask<'a> {
    task: Option<tokio::task::JoinHandle<()>>,
    slot: &'a std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl Drop for ShutdownTask<'_> {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
            if !task.is_finished() {
                let mut slot = self.slot.lock().expect("connection task mutex poisoned");
                if slot.is_none() {
                    *slot = Some(task);
                }
            }
        }
    }
}

struct SandboxSave {
    conversation_id: String,
    activity_seq: u64,
    used: bool,
}

pub struct AcpClient {
    pub session_id: AcpSessionId,
    /// Taken by the supervisor's drain task so polling events never holds the
    /// client mutex that `send_prompt` needs.
    inbound: Option<mpsc::Receiver<SdkEvent>>,
    cmd_tx: Option<mpsc::Sender<QueuedClientCmd>>,
    pending_responders: PendingResponders,
    connection_state: Arc<ConnectionState>,
    establishment_projection: Option<Arc<crate::acp::event_sender::ProjectionState>>,
    _child: Option<Arc<Mutex<tokio::process::Child>>>,
    /// Before `_agent`, so that Prime's cleanup still finds its tree.
    _prime_runtime: Option<crate::process::prime::PrimeCleanupGuard>,
    /// Kills an in-proc agent when the client drops.
    _agent: Option<spawn::InProcAgent>,
    /// The detached runner this client launched, which its lease owns.
    runner_pid: Option<u32>,
    connected_runner: Option<crate::acp::runner_lifecycle::RunnerIdentity>,
    pub native_store: Option<crate::session::ExecutionBinding>,
    connection_shutdown: tokio_util::sync::CancellationToken,
    shutdown_gate: Mutex<()>,
    connection_task: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    control_loss: Option<control::ControlLossHandle>,
    reattach: Option<Box<ReattachSpec>>,
    sandbox_save: Arc<std::sync::Mutex<Option<SandboxSave>>>,
    turns: Arc<TurnTracker>,
    claims: Arc<aoe_ingress::Claims>,
    /// Prompts accepted before the session exists.
    pre_assignment: Arc<PreAssignment>,
    /// Shared with the connection; `send_prompt` queues behind it during an adopted turn.
    carried_prompts: CarriedPrompts,
}

/// What dialing the same runner again needs; resume sends no session/new or load.
#[derive(Clone)]
struct ReattachSpec {
    socket_path: PathBuf,
    expected_owner: crate::acp::runner_lifecycle::RunnerIdentity,
    cwd: PathBuf,
    additional_dirs: Vec<PathBuf>,
    sandbox: Option<(SessionSandbox, SandboxPathMap)>,
    agent_key: String,
    source_profile: Option<String>,
    claude_home: Option<PathBuf>,
    proxy: Option<ProxySpec>,
    /// A `neutral_boot` fallback ran the adapter raw; it keeps the neutral profile.
    degraded: bool,
    adapter_compat: Option<crate::acp::agent_compat::DeclaredCompat>,
    state: Arc<SessionState>,
    sandbox_roots: Option<Box<crate::session::fork::SandboxStoreRoots>>,
}

#[derive(Clone)]
pub struct CancelGrace {
    pub deadline: tokio::time::Instant,
    pub turn: u64,
    pub scope: Option<crate::acp::establishment::NativeRequestContext>,
    adopted_window: Option<crate::acp::protocol::AcpPromptWindowId>,
}
/// The neutral profile when a failed proxy left the adapter unmediated.
fn launch_profile(agent_key: &str, degraded: bool) -> &'static agent_profiles::AgentProfile {
    if degraded {
        &agent_profiles::DEFAULT
    } else {
        agent_profiles::resolve(agent_key)
    }
}

/// Receipt times for one quota window, in epoch milliseconds.
#[derive(Clone, Copy, Default)]
struct WindowTimes {
    latest_ms: i64,
    /// Last report that set or cleared the reset. An undated rejection can inherit it.
    reset_report_ms: Option<i64>,
}

impl WindowTimes {
    fn record(&mut self, received_ms: i64, undated: bool) {
        self.latest_ms = received_ms;
        if !undated {
            self.reset_report_ms = Some(received_ms);
        }
    }

    /// A delayed report can only revise a reset inherited by an undated rejection.
    fn revise_reset(
        &mut self,
        kept: &mut Option<i64>,
        received_ms: i64,
        rejection: Option<Option<i64>>,
    ) -> bool {
        if rejection == Some(None) || self.reset_report_ms.is_some_and(|at| received_ms < at) {
            return false;
        }
        self.reset_report_ms = Some(received_ms);
        *kept = rejection
            .flatten()
            .filter(|&reset| reset > self.latest_ms / 1000);
        kept.is_some()
    }
}

/// Resources and turn ownership survive replacement of the control connection.
pub struct SessionState {
    /// Roots pinned once per session. `AcpClient::spawn` and `resume` pin them
    /// before the agent runs; `verify_fs_root` rechecks the recorded root identity
    /// on every launch and reattach.
    fs_roots: std::sync::OnceLock<FsPolicy>,
    terminals: TerminalManager,
    pub terminal_claim: Arc<TerminalClaim>,
    pub cancel_deadline: Arc<std::sync::Mutex<Option<CancelGrace>>>,
    rate_limit_rejections: Arc<rate_limit::CapturedWindows>,
    unowned_windows: Arc<std::sync::Mutex<HashMap<String, i64>>>,
    window_set_at: Arc<std::sync::Mutex<HashMap<String, WindowTimes>>>,
    claims: Arc<aoe_ingress::Claims>,
    original_quota: Arc<std::sync::Mutex<session_identity::OriginalQuotaCaptures>>,
    publication: Arc<tokio::sync::Mutex<()>>,
    turns: Arc<TurnTracker>,
    /// The pinned execution's card headers; unset falls back to the profile's.
    tool_presentations: std::sync::OnceLock<Arc<agent_profiles::ToolPresentations>>,
    /// Holding its write lock stalls every cancel send.
    #[cfg(any(test, debug_assertions))]
    pub cancel_send_gate: Arc<tokio::sync::RwLock<()>>,
    #[cfg(any(test, debug_assertions))]
    pub cancel_after_send: std::sync::Mutex<Option<test_helpers::SdkTestGate>>,
    #[cfg(any(test, debug_assertions))]
    pub terminal_settle_gate: Arc<tokio::sync::RwLock<()>>,
    #[cfg(any(test, debug_assertions))]
    pub terminal_before_clear: std::sync::Mutex<Option<test_helpers::SdkTestGate>>,
}

impl SessionState {
    /// An empty table is a record from before headers were pinned; the profile's applies.
    fn pin_presentations(&self, execution: Option<&agent_profiles::Execution>) {
        if let Some(execution) = execution.filter(|e| !e.tool_presentations.is_empty()) {
            _ = self
                .tool_presentations
                .set(Arc::new(execution.tool_presentations.clone()));
        }
    }

    /// Allowed fs roots are the cwd plus any additional directories. A root
    /// that cannot be opened now stays unavailable; `spawn` rejects that case.
    fn pin_fs_roots(&self, cwd: &Path, additional_dirs: &[PathBuf]) -> &FsPolicy {
        self.fs_roots.get_or_init(|| {
            let mut roots = vec![cwd.to_path_buf()];
            roots.extend_from_slice(additional_dirs);
            FsPolicy::new(roots)
        })
    }

    /// Fails when the pinned cwd root is not the directory the sandbox
    /// container was created against. Runs on every launch and reattach, so a
    /// policy reused across a container recreation is rechecked.
    fn verify_fs_root(
        &self,
        cwd: &Path,
        expected: Option<crate::session::DirectoryIdentity>,
    ) -> Result<(), AcpError> {
        let Some(expected) = expected else {
            return Ok(());
        };
        let verified = self
            .fs_roots
            .get()
            .is_some_and(|roots| roots.verify_root(&expected).is_ok());
        if verified {
            Ok(())
        } else {
            Err(AcpError::FsRootIdentityMismatch {
                path: cwd.to_path_buf(),
            })
        }
    }
}

impl Default for SessionState {
    fn default() -> Self {
        Self {
            fs_roots: std::sync::OnceLock::new(),
            terminals: TerminalManager::new(),
            terminal_claim: Arc::new(TerminalClaim::new()),
            cancel_deadline: Arc::default(),
            rate_limit_rejections: Arc::default(),
            unowned_windows: Arc::default(),
            window_set_at: Arc::default(),
            claims: Arc::default(),
            original_quota: Arc::default(),
            publication: Arc::default(),
            turns: Arc::default(),
            tool_presentations: std::sync::OnceLock::new(),
            #[cfg(any(test, debug_assertions))]
            cancel_send_gate: Arc::default(),
            #[cfg(any(test, debug_assertions))]
            cancel_after_send: Default::default(),
            #[cfg(any(test, debug_assertions))]
            terminal_settle_gate: Arc::default(),
            #[cfg(any(test, debug_assertions))]
            terminal_before_clear: Default::default(),
        }
    }
}

impl Drop for AcpClient {
    fn drop(&mut self) {
        self.connection_shutdown.cancel();
        if let Some(task) = self
            .connection_task
            .get_mut()
            .expect("connection task mutex poisoned")
            .take()
        {
            task.abort();
        }
    }
}

/// What the connection task needs to serve agent fs/* and terminal/* requests.
#[derive(Clone)]
struct SessionResources {
    fs_policy: Arc<FsPolicy>,
    terminals: TerminalManager,
    cwd: PathBuf,
    label: String,
    sandbox: Option<SessionSandbox>,
}

impl SessionResources {
    fn new(
        cwd: PathBuf,
        additional_dirs: Vec<PathBuf>,
        label: String,
        sandbox: Option<(SessionSandbox, SandboxPathMap)>,
        state: &SessionState,
    ) -> Self {
        let roots = state.pin_fs_roots(&cwd, &additional_dirs).clone();
        let (sandbox, fs_policy) = match sandbox {
            Some((handle, path_map)) => (Some(handle), roots.with_map(path_map)),
            None => (None, roots),
        };
        Self {
            fs_policy: Arc::new(fs_policy),
            terminals: TerminalManager::new(),
            cwd,
            label,
            sandbox,
        }
    }

    /// Sandboxed agents run in-container, so session requests carry the
    /// container workdir (#2871).
    fn agent_cwd(&self) -> PathBuf {
        session_sandbox::agent_request_cwd(
            self.sandbox.as_ref().map(|s| s.container_workdir.as_path()),
            &self.cwd,
        )
    }
}

/// The next runner launch is treated as sandboxed here and records no store.
#[cfg(any(test, debug_assertions))]
pub static TEST_LAUNCH_SANDBOX: std::sync::Mutex<Option<(SessionSandbox, SandboxPathMap)>> =
    std::sync::Mutex::new(None);

#[cfg(any(test, debug_assertions))]
pub static OWNED_REGISTRATION_GATE: std::sync::Mutex<
    Option<(
        oneshot::Sender<crate::acp::runner_lifecycle::RunnerIdentity>,
        oneshot::Receiver<()>,
    )>,
> = std::sync::Mutex::new(None);

/// Everything a launch or attach hands the connection task.
struct Launch {
    session_id: AcpSessionId,
    mode: ConnectMode,
    projection: Arc<crate::acp::event_sender::ProjectionState>,
    native_scope: Option<crate::acp::state::NativeObservationScope>,
    cwd: PathBuf,
    additional_dirs: Vec<PathBuf>,
    sandbox: Option<(SessionSandbox, SandboxPathMap)>,
    profile: &'static agent_profiles::AgentProfile,
    install_binary: String,
    /// Set when the runner launches a proxy; the hello is held to it.
    proxy: Option<ProxySpec>,
    /// Holds the adapter to its plugin's declared compat in place of `ExpectedAgent`.
    adapter_compat: Option<crate::acp::agent_compat::DeclaredCompat>,
    source_profile: Option<String>,
    default_effort: Option<String>,
    default_model_config: std::collections::BTreeMap<String, String>,
    default_mode: Option<String>,
    default_model: Option<String>,
    mcp_servers: Vec<McpServer>,
    claude_home: Option<PathBuf>,
    cancellation: tokio_util::sync::CancellationToken,
    state: Arc<SessionState>,
    logged_subagents: std::collections::HashSet<String>,
    /// Delivered once the session is established.
    carried_prompts: CarriedPrompts,
}

type RunnerExit = tokio::sync::watch::Receiver<Option<String>>;

async fn runner_exited(exit: Option<&mut RunnerExit>) -> String {
    let Some(exit) = exit else {
        return std::future::pending().await;
    };
    let status = exit
        .wait_for(Option::is_some)
        .await
        .map(|status| status.clone().unwrap_or_default());
    match status {
        Ok(status) => status,
        Err(_) => std::future::pending().await,
    }
}

impl Launch {
    /// Spawns the connection task in an `acp_session` span, which the
    /// per-session log tee routes by (#1864), and returns the client half.
    fn start<W, R>(
        self,
        (event_tx, event_rx): (mpsc::Sender<SdkEvent>, mpsc::Receiver<SdkEvent>),
        transport: ByteStreams<W, R>,
        child: Option<Arc<Mutex<tokio::process::Child>>>,
        runner: Option<RunnerLink>,
    ) -> (AcpClient, oneshot::Receiver<Result<(), AcpError>>)
    where
        W: futures_util::AsyncWrite + Send + 'static,
        R: futures_util::AsyncRead + Send + 'static,
    {
        #[cfg(any(test, debug_assertions))]
        let mut test_options = test_helpers::SDK_TEST_OPTIONS
            .try_with(|options| options.lock().unwrap().take())
            .ok()
            .flatten()
            .unwrap_or_default();
        #[cfg(any(test, debug_assertions))]
        let command_capacity = test_options.command_capacity.unwrap_or(16);
        #[cfg(not(any(test, debug_assertions)))]
        let command_capacity = 16;
        let (cmd_tx, cmd_rx) = mpsc::channel::<QueuedClientCmd>(command_capacity);
        let (ready_tx, ready_rx) = oneshot::channel();
        let shutdown = tokio_util::sync::CancellationToken::new();
        let pending_responders: PendingResponders = Arc::new(Mutex::new(HashMap::new()));
        let connection_state = runner
            .as_ref()
            .map(|runner| runner.control.connection_state.clone())
            .unwrap_or_else(|| Arc::new(ConnectionState::default()));
        let label = self.session_id.0.clone();
        let pre_assignment = Arc::new(PreAssignment::new(matches!(
            self.mode,
            ConnectMode::Resume { .. }
        )));
        let connected_runner = runner.as_ref().map(|runner| runner.control.peer_identity());
        let projection = self.projection;
        _ = connection_state.projection.set(Arc::clone(&projection));
        let event_tx = EventSender::tracked(event_tx, Arc::clone(&projection), connected_runner);
        #[cfg(any(test, debug_assertions))]
        {
            _ = connection_state.test_queue.set(event_tx.downgrade());
            if let Some(observer) = test_options.queue.take() {
                _ = observer.send(event_tx.downgrade());
            }
            *connection_state.test_callback.lock().unwrap() = test_options.callback.take();
            *connection_state.test_reverse_send.lock().unwrap() = test_options.reverse_send.take();
            *connection_state.test_default_publish.lock().unwrap() =
                test_options.default_publish.take();
            *connection_state
                .test_initialize_response_application
                .lock()
                .unwrap() = test_options.initialize_response_application.take();
            *connection_state
                .test_fresh_response_application
                .lock()
                .unwrap() = test_options.fresh_response_application.take();
            *connection_state.test_establishment_usable.lock().unwrap() =
                test_options.establishment_usable.take();
            *connection_state.test_prompt_admission.lock().unwrap() =
                test_options.prompt_admission.take();
            *connection_state.test_fresh_write_pending.lock().unwrap() =
                test_options.fresh_write_pending.take();
            *connection_state.test_prompt_completed.lock().unwrap() =
                test_options.prompt_completed.take();
            *connection_state.test_control_output.lock().unwrap() =
                test_options.control_output.take();
            *connection_state.test_native_session_seen.lock().unwrap() =
                test_options.native_session_seen.take();
            *connection_state.test_update.lock().unwrap() = test_options.update.take();
        }
        let mut resources = SessionResources::new(
            self.cwd,
            self.additional_dirs,
            label.clone(),
            self.sandbox,
            &self.state,
        );
        resources.terminals = self.state.terminals.clone();
        let params = ConnectionParams {
            event_tx,
            connection_state: connection_state.clone(),
            cmd_rx,
            child: child.clone(),
            pending_responders: pending_responders.clone(),
            resources,
            mode: self.mode,
            logged_subagents: self.logged_subagents,
            ready_tx,
            profile: self.profile,
            expected_agent: ExpectedAgent::from_command(&self.install_binary),
            proxy: self.proxy,
            adapter_compat: self.adapter_compat,
            source_profile: self.source_profile,
            default_effort: self.default_effort,
            default_model_config: self.default_model_config,
            default_mode: self.default_mode,
            default_model: self.default_model,
            mcp_servers: self.mcp_servers,
            claude_home: self.claude_home,
            runner,
            state: self.state.clone(),
            cancellation: self.cancellation.clone(),
            shutdown: shutdown.clone(),
            pre_assignment: pre_assignment.clone(),
            carried_prompts: self.carried_prompts.clone(),
            #[cfg(any(test, debug_assertions))]
            tracking_observer: test_options.tracking.take(),
        };
        #[cfg(any(test, debug_assertions))]
        let bootstrap_fence = test_options.bootstrap_fence.take();
        #[cfg(any(test, debug_assertions))]
        let test_ingress = params
            .runner
            .as_ref()
            .map(|runner| Arc::clone(&runner.control.ingress));
        let span = tracing::info_span!("acp_session", session = %label);
        let task = tokio::spawn(
            async move {
                let run = async move {
                    #[cfg(any(test, debug_assertions))]
                    if let Some(probe) = test_options.select_probe {
                        return connection::TEST_SELECT_PROBE
                            .scope(probe, run_connection_task(transport, params))
                            .await;
                    }
                    run_connection_task(transport, params).await;
                };
                #[cfg(any(test, debug_assertions))]
                if let Some((entered, release)) = bootstrap_fence {
                    let ingress =
                        test_ingress.expect("bootstrap fence requires an actual runner connection");
                    let guard = ingress.fence.write().await;
                    _ = entered.send(());
                    tokio::join!(run, async move {
                        _ = release.await;
                        drop(guard);
                    });
                    return;
                }
                run.await;
            }
            .instrument(span),
        );
        let client = AcpClient {
            session_id: self.session_id,
            inbound: Some(event_rx),
            cmd_tx: Some(cmd_tx),
            pending_responders,
            connection_state,
            establishment_projection: Some(projection),
            _child: child,
            _agent: None,
            runner_pid: None,
            connected_runner,
            native_store: None,
            connection_shutdown: shutdown,
            shutdown_gate: Mutex::new(()),
            connection_task: std::sync::Mutex::new(Some(task)),
            _prime_runtime: None,
            control_loss: None,
            reattach: None,
            sandbox_save: Arc::default(),
            turns: self.state.turns.clone(),
            claims: self.state.claims.clone(),
            pre_assignment,
            carried_prompts: self.carried_prompts,
        };
        (client, ready_rx)
    }
}

/// The original connection phase, with no strong lifecycle lease.
pub struct PendingRunnerConnection {
    socket_path: PathBuf,
    launch: Option<Launch>,
    owner: crate::acp::runner_lifecycle::RunnerIdentity,
    native_store: Option<crate::session::ExecutionBinding>,
    newborn: bool,
    runner_exit: Option<RunnerExit>,
    client: Option<AcpClient>,
    handshake:
        Option<std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), AcpError>> + Send>>>,
    control: Option<ShutdownControlOnDrop>,
    reattach: Option<Box<ReattachSpec>>,
}

impl PendingRunnerConnection {
    fn new(
        socket_path: PathBuf,
        launch: Launch,
        owner: crate::acp::runner_lifecycle::RunnerIdentity,
        native_store: Option<crate::session::ExecutionBinding>,
        runner_exit: Option<RunnerExit>,
    ) -> Result<Self, AcpError> {
        let newborn = matches!(launch.mode, ConnectMode::Fresh { .. });
        #[cfg(debug_assertions)]
        if newborn && take_injected_fresh_handshake_failure() {
            return Err(AcpError::Spawn(
                "injected fresh-handshake failure (AOE_ACP_TEST_FAIL_FIRST_HANDSHAKES)".into(),
            ));
        }
        Ok(Self {
            socket_path,
            launch: Some(launch),
            owner,
            native_store,
            newborn,
            runner_exit,
            client: None,
            handshake: None,
            control: None,
            reattach: None,
        })
    }

    pub async fn advance(
        &mut self,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<(), AcpError> {
        let owned = self.newborn;
        if let Some(launch) = self.launch.as_ref() {
            let label = launch.session_id.0.clone();
            let terminal_claim = launch.state.terminal_claim.clone();
            if matches!(
                &launch.mode,
                ConnectMode::Resume {
                    unsuccessful_main: true,
                    in_flight_turn: false,
                    ..
                }
            ) {
                terminal_claim.claim_failed();
            }
            let prompt_in_flight = Arc::new(AtomicBool::new(matches!(
                &launch.mode,
                ConnectMode::Resume {
                    in_flight_turn: true,
                    ..
                }
            )));
            let control_path = crate::process::worker::control_socket_sibling(&self.socket_path);
            let connected = tokio::select! {
                biased;
                _ = launch.cancellation.cancelled() =>
                    return Err(AcpError::Spawn("runner construction cancelled".into())),
                status = runner_exited(self.runner_exit.as_mut()) => {
                    return Err(AcpError::Spawn(format!(
                        "runner exited before attaching control socket {} ({status}); see the session log for its stderr",
                        control_path.display()
                    )));
                }
                result = async {
                    wait_runner_registration(&label, self.owner, self.newborn, deadline).await?;
                    let connect = connect_runner_control(&control_path, label.clone(),
                        launch.state.clone(), prompt_in_flight.clone(), self.owner,
                        Arc::clone(&launch.projection));
                    match deadline {
                        Some(end) => tokio::time::timeout_at(end, connect).await
                            .map_err(|_| if owned { AcpError::RegistryBusy } else { AcpError::AttachTimedOut })?,
                        None => connect.await,
                    }
                } => result,
            }?;
            self.runner_exit = None;
            let (control, transport) = connected;
            control
                .set_establishment_context(self.native_store.clone(), launch.native_scope.clone());
            let (read_half, write_half) = tokio::io::split(transport);
            let transport = ByteStreams::new(write_half.compat_write(), read_half.compat());
            let launch = self.launch.take().expect("one original connection");
            let install_binary = launch.install_binary.clone();
            let control_loss = control.loss_handle();
            let (mut client, ready) = launch.start(
                mpsc::channel(64),
                transport,
                None,
                Some(RunnerLink {
                    control: control.clone(),
                    prompt_in_flight,
                }),
            );
            client.control_loss = Some(control_loss);
            client.reattach = self.reattach.take();
            client.native_store = self.native_store.take();
            if self.newborn {
                client.runner_pid = Some(self.owner.pid);
            }
            self.client = Some(client);
            self.control = Some(ShutdownControlOnDrop(Some(control)));
            self.handshake = Some(Box::pin(async move {
                wait_for_handshake(&label, ready, None, &install_binary, None).await
            }));
        }
        let handshake = self
            .handshake
            .as_mut()
            .expect("retained original handshake");
        let result = match deadline {
            Some(end) => tokio::time::timeout_at(end, handshake).await.map_err(|_| {
                if owned {
                    AcpError::RegistryBusy
                } else {
                    AcpError::AttachTimedOut
                }
            })?,
            None => handshake.await,
        };
        self.handshake.take();
        if let Err(error) = result {
            let client = self.client.as_ref().expect("original SDK actor");
            if matches!(
                &error,
                AcpError::IncompatibleAgent(error)
                    if matches!(error.detail, crate::acp::state::StartupErrorDetail::InvalidProxyHello { .. })
            ) {
                return Err(error);
            }
            // A runner-observed native loss before Fresh initialization
            // completes is a construction failure, not a retained SDK route.
            if matches!(
                &error,
                AcpError::ConnectionUnavailable(loss)
                    if owned
                        && loss.source == AcpConnectionSource::Native
                        && loss.phase == AcpConnectionPhase::Initializing
            ) {
                return Err(error);
            }
            if !matches!(&error, AcpError::ConnectionUnavailable(_))
                && (client.connection_unavailable().is_none()
                    || client.connection_state.driver_finished())
            {
                return Err(error);
            }
        }
        self.control
            .as_mut()
            .expect("original socket guard")
            .0
            .take();
        Ok(())
    }

    pub fn attest_owner(
        &mut self,
        owner: crate::acp::runner_lifecycle::RunnerIdentity,
    ) -> Result<(), AcpError> {
        if owner.pid != self.owner.pid
            || owner.generation != self.owner.generation
            || owner.birth_fingerprint.is_none()
            || self
                .owner
                .birth_fingerprint
                .is_some_and(|birth| Some(birth) != owner.birth_fingerprint)
        {
            return Err(AcpError::RetainedRuntimeUnavailable(Box::new(
                crate::process::worker_registry::ControlAdmissionRefusal::unconfirmed(Some(
                    self.owner,
                )),
            )));
        }
        self.owner = owner;
        if let Some(spec) = self.reattach.as_mut() {
            spec.expected_owner = owner;
        }
        Ok(())
    }

    pub fn take_client(&mut self) -> AcpClient {
        self.client.take().expect("completed original connection")
    }

    pub fn take_retiring_client(&mut self) -> Option<AcpClient> {
        if self.client.is_some() {
            if let Some(control) = self.control.as_mut() {
                control.0.take();
            }
        }
        self.client.take()
    }
}

impl AcpClient {
    fn fake(
        session_id: AcpSessionId,
        cmd_tx: Option<mpsc::Sender<QueuedClientCmd>>,
    ) -> (Self, EventSender) {
        let (event_tx, event_rx) = mpsc::channel(64);
        let client = Self {
            session_id,
            inbound: Some(event_rx),
            cmd_tx,
            pending_responders: Arc::new(Mutex::new(HashMap::new())),
            connection_state: Arc::new(ConnectionState::default()),
            establishment_projection: None,
            _child: None,
            _agent: None,
            runner_pid: None,
            connected_runner: None,
            native_store: None,
            connection_shutdown: tokio_util::sync::CancellationToken::new(),
            shutdown_gate: Mutex::new(()),
            connection_task: std::sync::Mutex::new(None),
            _prime_runtime: None,
            control_loss: None,
            reattach: None,
            sandbox_save: Arc::default(),
            turns: Arc::default(),
            claims: Arc::default(),
            pre_assignment: Arc::new(PreAssignment::new(true)),
            carried_prompts: CarriedPrompts::default(),
        };
        (client, EventSender::from(event_tx))
    }

    /// A client whose command consumer runs `handle` on every command.
    #[cfg(any(test, debug_assertions))]
    fn fake_with_consumer(
        session_id: AcpSessionId,
        mut handle: impl FnMut(ClientCmd) + Send + 'static,
    ) -> (Self, EventSender) {
        let (cmd_tx, mut cmd_rx) = mpsc::channel::<QueuedClientCmd>(16);
        tokio::spawn(async move {
            while let Some(cmd) = cmd_rx.recv().await {
                handle(cmd.command);
            }
        });
        Self::fake(session_id, Some(cmd_tx))
    }

    #[cfg(any(test, debug_assertions))]
    pub fn fake_for_test_held_close(
        session_id: AcpSessionId,
    ) -> (
        Self,
        oneshot::Receiver<oneshot::Sender<CloseSessionOutcome>>,
        oneshot::Receiver<String>,
    ) {
        let (entered, close) = oneshot::channel();
        let (deleted, deletion) = oneshot::channel();
        let mut entered = Some(entered);
        let mut deleted = Some(deleted);
        let (client, _) = Self::fake_with_consumer(session_id, move |cmd| match cmd {
            ClientCmd::CloseSession(response) => {
                if let Some(entered) = entered.take() {
                    _ = entered.send(response);
                }
            }
            ClientCmd::DeleteSession {
                acp_session_id,
                respond_to,
            } => {
                if let Some(deleted) = deleted.take() {
                    _ = deleted.send(acp_session_id);
                }
                _ = respond_to.send(DeleteSessionOutcome::UnsupportedMethod);
            }
            _ => {}
        });
        (client, close, deletion)
    }

    #[cfg(any(test, debug_assertions))]
    pub async fn test_flush_commands(&self) {
        let (done, flushed) = oneshot::channel();
        self.cmd_tx
            .as_ref()
            .expect("command recorder")
            .send(QueuedClientCmd {
                command: ClientCmd::FlushForTest(done),
                scope: None,
                correlation: None,
            })
            .await
            .expect("recorder running");
        tokio::time::timeout(std::time::Duration::from_secs(5), flushed)
            .await
            .expect("recorder drain")
            .expect("recorder acknowledgement");
    }

    /// Whether the proxy owns the usage limit, so core must not read it from text.
    pub(crate) fn handles_rate_limit(&self) -> bool {
        self.claims
            .handles(crate::acp::aoe_meta::Primitive::RateLimit)
    }

    #[cfg(any(test, debug_assertions))]
    pub(crate) fn test_claim_rate_limit(&self) {
        let claimed = [crate::acp::aoe_meta::Primitive::RateLimit];
        self.claims.claim(claimed.into_iter().collect());
    }

    /// Attached and stdio clients have none.
    pub fn runner_pid(&self) -> Option<u32> {
        self.runner_pid
    }

    #[cfg(any(test, debug_assertions))]
    pub fn with_runner_pid(mut self, pid: u32) -> Self {
        self.runner_pid = Some(pid);
        self
    }

    /// A client that spawns nothing, for structured view state tests.
    pub fn fake_for_test(session_id: AcpSessionId) -> (Self, EventSender) {
        Self::fake(session_id, None)
    }

    /// Model the SDK task's ownership of a fixture's sole event producer.
    /// Shutdown joins this task; queued events remain available to the drainer.
    #[cfg(any(test, debug_assertions))]
    pub fn with_test_owned_event_producer(mut self, producer: EventSender) -> Self {
        let shutdown = self.connection_shutdown.clone();
        let task = self
            .connection_task
            .get_mut()
            .expect("connection task mutex poisoned");
        assert!(
            task.is_none(),
            "fake client must not already own a producer"
        );
        *task = Some(tokio::spawn(async move {
            shutdown.cancelled().await;
            drop(producer);
        }));
        self
    }

    #[cfg(any(test, debug_assertions))]
    pub(crate) fn with_test_applied_receipt(
        mut self,
        receipt: Arc<crate::acp::establishment::NativeEstablishmentReceipt>,
        postimage: crate::acp::establishment::EstablishmentPostimage,
    ) -> Self {
        self.connected_runner = Some(receipt.owner);
        self.establishment_projection = Some(Arc::new(
            crate::acp::event_sender::ProjectionState::for_applied_test(receipt, postimage),
        ));
        self
    }

    #[cfg(any(test, debug_assertions))]
    pub fn test_observe_native_ready(&self) {
        self.connection_state.established();
        self.connection_state.record_usable();
        self.connection_state.finish_bootstrap();
    }

    #[cfg(any(test, debug_assertions))]
    pub fn test_observe_native_loss(&self) {
        self.connection_state.observe(
            crate::acp::state::AcpConnectionSource::Native,
            crate::acp::state::AcpConnectionCause::StdoutEof,
        );
    }

    /// Every command fails with `AgentExited`, as between a connection task
    /// ending and its respawn (#3401).
    #[cfg(any(test, debug_assertions))]
    pub fn fake_for_test_dead_connection(session_id: AcpSessionId) -> Self {
        let (cmd_tx, _) = mpsc::channel::<QueuedClientCmd>(16);
        Self::fake(session_id, Some(cmd_tx)).0
    }

    /// Every named cancel fails its runner write.
    #[cfg(any(test, debug_assertions))]
    pub fn fake_for_test_cancel_write_fails(
        session_id: AcpSessionId,
    ) -> (Self, crate::acp::event_sender::EventSender) {
        Self::fake_with_consumer(session_id, |cmd| {
            if let ClientCmd::Cancel { respond_to, .. } = cmd {
                _ = respond_to.send(Err(AcpError::NotRunning));
            }
        })
    }

    /// Flags whether `session/delete` was issued, answering it immediately
    /// (#1710).
    #[cfg(any(test, debug_assertions))]
    pub fn fake_for_test_recording(
        session_id: AcpSessionId,
    ) -> (Self, EventSender, Arc<AtomicBool>) {
        let saw_delete = Arc::new(AtomicBool::new(false));
        let flag = saw_delete.clone();
        let (client, event_tx) = Self::fake_with_consumer(session_id, move |cmd| {
            if let ClientCmd::DeleteSession { respond_to, .. } = cmd {
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
                _ = respond_to.send(DeleteSessionOutcome::UnsupportedMethod);
            }
        });
        (client, event_tx, saw_delete)
    }

    /// Records command names in order, answering resets with `"fresh-id"`, deletes as
    /// unsupported (#2979), and refuses only the mode `"refused"`.
    #[cfg(any(test, debug_assertions))]
    pub fn fake_for_test_cmd_recording(
        session_id: AcpSessionId,
    ) -> (Self, EventSender, Arc<std::sync::Mutex<Vec<&'static str>>>) {
        Self::fake_for_test_cmd_recording_with_prompts(session_id, Arc::default())
    }

    /// [`Self::fake_for_test_cmd_recording`] that also appends each prompt's text to `prompts`.
    #[cfg(any(test, debug_assertions))]
    pub fn fake_for_test_cmd_recording_with_prompts(
        session_id: AcpSessionId,
        prompts: Arc<std::sync::Mutex<Vec<String>>>,
    ) -> (Self, EventSender, Arc<std::sync::Mutex<Vec<&'static str>>>) {
        let cmds = Arc::new(std::sync::Mutex::new(Vec::new()));
        let record = cmds.clone();
        let (client, event_tx) = Self::fake_with_consumer(session_id, move |cmd| {
            let name = match cmd {
                ClientCmd::Prompt(input) => {
                    prompts
                        .lock()
                        .expect("prompt record mutex")
                        .push(steer::first_text_block(&input.blocks));
                    "prompt"
                }
                ClientCmd::InitialPromptIntent(_) => "initial_prompt_intent",
                ClientCmd::CancelInitialPrompt { .. } => "cancel_initial_prompt",
                ClientCmd::Cancel { respond_to, .. } => {
                    _ = respond_to.send(Ok(CancelOutcome::Requested));
                    "cancel"
                }
                ClientCmd::CancelChild { .. } => "cancel_child",
                ClientCmd::ForceStop { respond_to, .. } => {
                    _ = respond_to.send(Ok(ForceStopOutcome::Idle));
                    "force_stop"
                }
                ClientCmd::SetMode { mode_id, confirmed } => {
                    if let Some(confirmed) = confirmed {
                        _ = confirmed.send(if mode_id == "refused" {
                            Err(ModeFailure::Refused("refused".into()))
                        } else {
                            Ok(())
                        });
                    }
                    "set_mode"
                }
                ClientCmd::SetConfigOption { .. } => "set_config_option",
                ClientCmd::ResumeBackgroundTailing(_) => "resume_background_tailing",
                ClientCmd::ResumeTaskTailing(_) => "resume_task_tailing",
                ClientCmd::DeleteSession { respond_to, .. } => {
                    _ = respond_to.send(DeleteSessionOutcome::UnsupportedMethod);
                    "delete_session"
                }
                ClientCmd::ResetSession { respond_to, .. } => {
                    _ = respond_to.send(ResetSessionOutcome::Reset {
                        new_acp_session_id: "fresh-id".into(),
                    });
                    "reset_session"
                }
                ClientCmd::FlushForTest(done) => {
                    _ = done.send(());
                    return;
                }
                ClientCmd::CloseSession(respond_to) => {
                    _ = respond_to.send(CloseSessionOutcome::Unsupported);
                    "close_session"
                }
                ClientCmd::Shutdown => "shutdown",
            };
            record.lock().expect("cmd record mutex").push(name);
        });
        (client, event_tx, cmds)
    }

    /// Answers driven resets with the requested failure outcome.
    #[cfg(any(test, debug_assertions))]
    pub fn fake_for_test_reset_error(
        session_id: AcpSessionId,
        outcome: ResetSessionOutcome,
    ) -> (Self, EventSender) {
        Self::fake_with_consumer(session_id, move |cmd| match cmd {
            ClientCmd::ResetSession { respond_to, .. } => {
                _ = respond_to.send(outcome.clone());
            }
            ClientCmd::DeleteSession { respond_to, .. } => {
                _ = respond_to.send(DeleteSessionOutcome::UnsupportedMethod);
            }
            _ => {}
        })
    }

    #[cfg(any(test, debug_assertions))]
    pub async fn spawn_with_test_runner(
        config: SpawnConfig,
        session_id: AcpSessionId,
        runner: impl Into<TestRunner>,
    ) -> Result<Self, AcpError> {
        runner::TEST_RUNNER
            .scope(runner.into(), Self::spawn(config, session_id))
            .await
    }

    /// Launch an agent: a detached runner when `socket_path` is set, else an
    /// in-proc stdio subprocess (tests).
    pub fn spawn(
        config: SpawnConfig,
        session_id: AcpSessionId,
    ) -> futures_util::future::BoxFuture<'static, Result<Self, AcpError>> {
        Box::pin(Self::poll_spawn(config, session_id))
    }

    async fn poll_spawn(
        mut config: SpawnConfig,
        session_id: AcpSessionId,
    ) -> Result<Self, AcpError> {
        let constructor = config
            .launch_lease
            .as_ref()
            .and_then(|lease| lease.retain_original_constructor());
        if config
            .launch_lease
            .as_ref()
            .is_some_and(|lease| lease.cancellation().is_cancelled())
        {
            return Err(AcpError::Spawn(
                "launch cancelled before preparation".into(),
            ));
        }
        // A missing cwd would ENOENT like a missing binary and misdirect the
        // user to reinstalling the adapter (#1089).
        if !config.cwd.exists() {
            return Err(AcpError::ProjectPathMissing {
                path: config.cwd.clone(),
            });
        }
        // A root missing at pin time would stay unavailable for the session.
        if let Some(path) = config.additional_dirs.iter().find(|dir| !dir.exists()) {
            return Err(AcpError::ProjectPathMissing { path: path.clone() });
        }
        check_admitted_plugin_adapter(&mut config)?;
        inject_agent_cli_env(&mut config)?;
        let establishment = config
            .launch_lease
            .as_ref()
            .and_then(|lease| lease.admission())
            .and_then(|admission| admission.establishment)
            .ok_or_else(|| {
                AcpError::Spawn(
                    "native establishment requires an exact durable Pending attempt".into(),
                )
            })?;
        use crate::acp::mcp_stamp::McpStamp;
        if (config.require_load || McpStamp::reload_held(&session_id.0))
            && !McpStamp::held_reload(&session_id.0)
                .is_some_and(|hold| hold.accepts(&establishment))
        {
            return Err(AcpError::Spawn(
                "The agent could not restart with the changed MCP servers. The saved conversation was not replaced. Restart the session to try again.".into(),
            ));
        }
        let projection = Arc::new(crate::acp::event_sender::ProjectionState::new(Some(
            Arc::clone(&establishment),
        )));
        config
            .launch_lease
            .as_ref()
            .expect("validated original lease")
            .retirement()
            .retain_establishment_projection(Arc::clone(&projection));
        let state = Arc::<SessionState>::default();
        state.pin_presentations(config.execution.as_ref());
        state.pin_fs_roots(&config.cwd, &config.additional_dirs);
        state.turns.set_generation(config.generation);
        state.verify_fs_root(
            &config.cwd,
            config
                .sandbox_info
                .as_ref()
                .and_then(|info| info.workspace_root_identity),
        )?;
        let sandbox = match &config.sandbox_info {
            // Resolving the workdir touches git2 and may shell out to docker.
            Some(info) => {
                let (info, cwd, config_path) =
                    (info.clone(), config.cwd.clone(), config.config_path.clone());
                let profile = config.source_profile.clone();
                let resolved = tokio::task::spawn_blocking(move || {
                    SessionSandbox::from_info(&info, cwd.as_path(), &config_path, profile)
                })
                .await
                .map_err(|e| AcpError::Spawn(format!("sandbox resolve task panicked: {e}")))??;
                Some(resolved)
            }
            None => None,
        };
        let cancellation = config
            .launch_lease
            .as_ref()
            .map_or_else(tokio_util::sync::CancellationToken::new, |lease| {
                lease.cancellation().child_token()
            });
        if cancellation.is_cancelled() {
            return Err(AcpError::Spawn("launch cancelled before spawning".into()));
        }
        let launch = |sandbox, launched_store: &spawn::LaunchedStore| {
            projection.observe_conversation_store(
                launched_store.conversation.clone(),
                &config.store_agent,
                launched_store.sandbox_roots.clone(),
            );
            Launch {
                projection: Arc::clone(&projection),
                native_scope: config
                    .launch_lease
                    .as_ref()
                    .and_then(|lease| lease.native_scope().ok().flatten()),
                mode: ConnectMode::Fresh {
                    fork_check: {
                        let mut parent = config
                            .fork_origin
                            .clone()
                            .filter(|parent| Some(&parent.session_id) == config.fork_from.as_ref());
                        let staging = config
                            .fork_staging
                            .clone()
                            .map(|check| (check, launched_store.conversation.clone()));
                        (parent.is_some() || staging.is_some()).then(|| {
                            let sandboxed = config.sandbox_info.is_some();
                            let store = if sandboxed {
                                let source = config.fork_source_store.as_deref().and_then(
                                    crate::session::capture::canonicalize_allowing_missing_leaf,
                                );
                                if source.is_none() {
                                    if let Some(parent) = &mut parent {
                                        parent.store = None;
                                    }
                                }
                                source
                            } else {
                                launched_store.conversation.clone()
                            };
                            let root = store
                                .as_deref()
                                .zip(transcript_layout(&config.store_agent))
                                .map(|(store, layout)| store.join(layout.directory));
                            Box::new(ForkCheck {
                                parent,
                                staging,
                                store,
                                root,
                                sandboxed,
                                sandbox_binding: launched_store.sandbox_binding.clone(),
                            })
                        })
                    },
                },
                session_id: session_id.clone(),
                cwd: config.cwd.clone(),
                additional_dirs: config.additional_dirs.clone(),
                sandbox,
                profile: launch_profile(&config.agent_key, config.degraded.is_some()),
                install_binary: config.spec.command.clone(),
                proxy: config.proxy.clone(),
                adapter_compat: config.adapter_compat.clone(),
                source_profile: config.source_profile.clone(),
                default_effort: config.default_effort.clone(),
                default_model_config: config.default_model_config.clone(),
                default_mode: config.default_mode.clone(),
                default_model: config.default_model.clone(),
                mcp_servers: config.mcp_servers.clone(),
                claude_home: launched_store
                    .native
                    .as_ref()
                    .filter(|binding| binding.agent == "claude" && binding.filesystem == "host")
                    .and_then(|binding| binding.stores.first())
                    .cloned(),
                cancellation: cancellation.clone(),
                state: state.clone(),
                logged_subagents: config.logged_subagents.clone(),
                carried_prompts: config
                    .launch_lease
                    .as_ref()
                    .and_then(|lease| lease.carried_prompts())
                    .unwrap_or_default(),
            }
        };

        if let Some(socket_path) = config.socket_path.clone() {
            let retained = Self::check_fresh_runner_admission(&session_id.0, &cancellation).await?;
            if let Some(record) =
                retained.filter(crate::process::worker_registry::retained_process_may_be_alive)
            {
                return Err(AcpError::RetainedRuntimeUnavailable(Box::new(
                    crate::process::worker_registry::ControlAdmissionRefusal::unconfirmed(Some(
                        crate::acp::runner_lifecycle::RunnerIdentity::from_record(&record),
                    )),
                )));
            }
            // A fresh spawn overwrites the registry entry, so reap any prior
            // runner's process group first or its children leak (#1689).
            crate::process::worker_registry::terminate_and_wait(&session_id.0)
                .await
                .map_err(|e| AcpError::Spawn(format!("previous runtime cleanup: {e:#}")))?;
            if cancellation.is_cancelled() {
                return Err(AcpError::Spawn("launch cancelled before spawning".into()));
            }
            let runner_sandbox = sandbox.as_ref().map(|(handle, _)| handle);
            let (runner_identity, launched_store, runner_exit) =
                spawn_runner_detached(&config, &socket_path, session_id.0.clone(), runner_sandbox)
                    .await?;
            #[cfg(any(test, debug_assertions))]
            let (sandbox, launched_store) = match TEST_LAUNCH_SANDBOX.lock().unwrap().take() {
                Some(test_sandbox) => (Some(test_sandbox), spawn::LaunchedStore::default()),
                None => (sandbox, launched_store),
            };
            #[cfg(any(test, debug_assertions))]
            let gate = { OWNED_REGISTRATION_GATE.lock().unwrap().take() };
            #[cfg(any(test, debug_assertions))]
            if let Some((entered, release)) = gate {
                _ = entered.send(runner_identity);
                _ = release.await;
            }
            let launch = launch(sandbox, &launched_store);
            let native_store = launched_store.native;
            let reattach = ReattachSpec {
                socket_path: socket_path.clone(),
                expected_owner: runner_identity,
                cwd: launch.cwd.clone(),
                additional_dirs: launch.additional_dirs.clone(),
                sandbox: launch.sandbox.clone(),
                agent_key: config.agent_key.clone(),
                source_profile: launch.source_profile.clone(),
                claude_home: launch.claude_home.clone(),
                proxy: launch.proxy.clone(),
                degraded: config.degraded.is_some(),
                adapter_compat: launch.adapter_compat.clone(),
                state: launch.state.clone(),
                sandbox_roots: launched_store.sandbox_roots.map(Box::new),
            };
            let mut pending = PendingRunnerConnection::new(
                socket_path,
                launch,
                runner_identity,
                native_store,
                Some(runner_exit),
            )?;
            pending.reattach = Some(Box::new(reattach));
            let advanced = pending.advance(None).await;
            if let (Some(lease), Some(projection)) = (
                config.launch_lease.as_ref(),
                pending
                    .client
                    .as_ref()
                    .and_then(AcpClient::establishment_projection),
            ) {
                lease
                    .retirement()
                    .retain_establishment_projection(projection);
            }
            if let Err(error) = advanced {
                if matches!(
                    &error,
                    AcpError::RegistryBusy | AcpError::RetainedRuntimeUnavailable(_)
                ) {
                    if let Some(lease) = config.launch_lease.as_ref() {
                        lease.retirement().defer_registration(pending, constructor);
                        return Err(error);
                    }
                }
                if let Some(client) = pending.client.as_ref() {
                    _ = client.shutdown().await;
                }
                return Err(error);
            }
            return Ok(pending.take_client());
        }

        let dispatch = Arc::clone(&establishment);
        tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            let storage = crate::session::Storage::open_reference(&dispatch.profile)?;
            let _lifecycle = storage.acquire_instance_lifecycle_lock(&dispatch.session_id)?;
            dispatch.persist_dispatch(&storage, None)
        })
        .await
        .map_err(|error| AcpError::Spawn(error.to_string()))?
        .map_err(|error| AcpError::Spawn(error.to_string()))?;
        let (mut child, launched_store, prime_runtime, adapter_lease) = spawn_subprocess(&config)?;
        let (stdin, stdout) = (child.stdin.take(), child.stdout.take());
        let child = Arc::new(Mutex::new(child));
        let agent = spawn::InProcAgent::hold(adapter_lease, &child);
        let prime_runtime = prime_runtime.map(|mut guard| {
            guard.1 = Some(child.clone());
            guard
        });
        let (Some(stdin), Some(stdout)) = (stdin, stdout) else {
            return Err(AcpError::Spawn("agent has no stdio".into()));
        };
        let launch = launch(sandbox, &launched_store);
        let (label, install_binary) = (launch.session_id.0.clone(), launch.install_binary.clone());
        let (read_half, write_half) = tokio::io::split(batch::wrap(stdout, stdin));
        let transport = ByteStreams::new(write_half.compat_write(), read_half.compat());
        let events = mpsc::channel(64);
        let (mut client, ready_rx) = launch.start(events, transport, Some(child.clone()), None);
        client._prime_runtime = prime_runtime;
        client._agent = Some(agent);
        if let Err(error) =
            wait_for_handshake(&label, ready_rx, Some(&child), &install_binary, None).await
        {
            if !matches!(&error, AcpError::ConnectionUnavailable(_))
                && (client.connection_unavailable().is_none()
                    || client.connection_state.driver_finished())
            {
                _ = client.shutdown().await;
                return Err(error);
            }
        }
        client.native_store = launched_store.native;
        Ok(client)
    }

    async fn check_fresh_runner_admission(
        session_id: &str,
        cancellation: &tokio_util::sync::CancellationToken,
    ) -> Result<Option<crate::process::worker_registry::WorkerRecord>, AcpError> {
        use crate::process::worker_registry::{self, ControlAdmissionRefusal, RegistryBusy};

        let deadline = tokio::time::Instant::now() + runner::runner_socket_deadline();
        let registry = tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(AcpError::Spawn("launch cancelled before spawning".into())),
            result = worker_registry::registry_lock_until(session_id, deadline) => result.map_err(|error| {
                if error.is::<RegistryBusy>() {
                    AcpError::RegistryBusy
                } else {
                    AcpError::RetainedRuntimeUnavailable(Box::new(ControlAdmissionRefusal::unconfirmed(None)))
                }
            })?,
        };
        registry
            .control_admission()
            .map_err(|refusal| AcpError::RetainedRuntimeUnavailable(Box::new(refusal)))
    }

    /// Dial a runner's control socket, which carries the whole transport
    /// (#2977). The runner owns the agent, so dropping this client leaves the
    /// worker running.
    async fn connect_via_socket(
        socket_path: PathBuf,
        launch: Launch,
        deadline: Option<tokio::time::Instant>,
        expected_owner: crate::acp::runner_lifecycle::RunnerIdentity,
        native_store: Option<crate::session::ExecutionBinding>,
        runner_exit: Option<RunnerExit>,
    ) -> Result<Self, AcpError> {
        let mut pending = PendingRunnerConnection::new(
            socket_path,
            launch,
            expected_owner,
            native_store,
            runner_exit,
        )?;
        if let Err(error) = pending.advance(deadline).await {
            if let Some(client) = pending.client.as_ref() {
                _ = client.shutdown().await;
            }
            return Err(error);
        }
        Ok(pending.take_client())
    }

    /// Reattach to a live runner on `aoe serve` startup. The agent still holds
    /// the session, so no `session/new` or `session/load` is sent: that would
    /// split context or double-load a busy session. `in_flight_turn` lets the
    /// runner's cached completion finish the adopted turn, with a resume-idle
    /// fallback so the UI cannot stay "thinking".
    #[allow(
        clippy::too_many_arguments,
        reason = "Adoption takes an existing session identity alongside transport and launch context"
    )]
    pub async fn attach(
        socket_path: PathBuf,
        cwd: PathBuf,
        additional_dirs: Vec<PathBuf>,
        stored_acp_session_id: String,
        in_flight_turn: bool,
        unsuccessful_main: bool,
        session_id: AcpSessionId,
        sandbox: Option<(SessionSandbox, SandboxPathMap)>,
        agent_key: String,
        source_profile: Option<String>,
        deadline: Option<tokio::time::Instant>,
        launch_lease: Option<crate::acp::runner_lifecycle::Lease>,
        claude_home: Option<PathBuf>,
        native_store: Option<crate::session::ExecutionBinding>,
        sandbox_roots: Option<crate::session::fork::SandboxStoreRoots>,
        proxy: Option<ProxySpec>,
        degraded: bool,
        adapter_compat: Option<crate::acp::agent_compat::DeclaredCompat>,
        execution: Option<&agent_profiles::Execution>,
    ) -> Result<Self, AcpError> {
        let state = Arc::<SessionState>::default();
        state.pin_presentations(execution);
        let expected_owner = match launch_lease
            .as_ref()
            .and_then(|lease| lease.spawned_runner())
        {
            Some(identity) => identity,
            None => {
                let record = crate::process::worker_registry::control_admission(&session_id.0)
                    .map_err(|refusal| AcpError::RetainedRuntimeUnavailable(Box::new(refusal)))?
                    .ok_or_else(|| {
                        AcpError::RetainedRuntimeUnavailable(Box::new(
                            crate::process::worker_registry::ControlAdmissionRefusal::unconfirmed(
                                None,
                            ),
                        ))
                    })?;
                crate::acp::runner_lifecycle::RunnerIdentity::from_record(&record)
            }
        };
        let spec = ReattachSpec {
            socket_path,
            expected_owner,
            cwd,
            additional_dirs,
            sandbox,
            agent_key,
            source_profile,
            claude_home,
            proxy,
            degraded,
            adapter_compat,
            state,
            sandbox_roots: sandbox_roots.map(Box::new),
        };
        let mode = ConnectMode::Resume {
            acp_session_id: stored_acp_session_id,
            in_flight_turn,
            unsuccessful_main,
            live_recovery: None,
        };
        Self::resume(spec, session_id, mode, deadline, launch_lease, native_store).await
    }

    async fn resume(
        spec: ReattachSpec,
        session_id: AcpSessionId,
        mode: ConnectMode,
        deadline: Option<tokio::time::Instant>,
        launch_lease: Option<crate::acp::runner_lifecycle::Lease>,
        native_store: Option<crate::session::ExecutionBinding>,
    ) -> Result<Self, AcpError> {
        let original = launch_lease
            .as_ref()
            .and_then(|lease| lease.admission())
            .and_then(|admission| admission.establishment);
        let projection = Arc::new(crate::acp::event_sender::ProjectionState::read_only(
            original,
        ));
        if let Ok(Some(record)) = crate::process::worker_registry::load(&session_id.0) {
            Self::restore_conversation_store(
                &projection,
                record,
                spec.expected_owner,
                spec.sandbox_roots.as_deref(),
            );
        }
        if let Some(lease) = &launch_lease {
            lease
                .retirement()
                .retain_establishment_projection(Arc::clone(&projection));
        }
        // The binary name keeps the compatibility gate active on reattach; an
        // unknown agent maps to `Other` anyway.
        if let Some(lease) = &launch_lease {
            spec.state.turns.set_generation(lease.epoch());
        }
        let registry = crate::acp::AgentRegistry::with_defaults();
        let agent = registry.resolved(&spec.agent_key);
        let install_binary = agent
            .map(|agent| agent.spec.command.clone())
            .unwrap_or_default();
        spec.state.pin_fs_roots(&spec.cwd, &spec.additional_dirs);
        spec.state.verify_fs_root(
            &spec.cwd,
            spec.sandbox
                .as_ref()
                .and_then(|(sandbox, _)| sandbox.sandbox_info.workspace_root_identity),
        )?;
        let launch = Launch {
            session_id,
            projection,
            native_scope: launch_lease
                .as_ref()
                .and_then(|lease| lease.native_scope().ok().flatten()),
            mode,
            cwd: spec.cwd.clone(),
            additional_dirs: spec.additional_dirs.clone(),
            sandbox: spec.sandbox.clone(),
            profile: launch_profile(&spec.agent_key, spec.degraded),
            install_binary,
            adapter_compat: spec.adapter_compat.clone(),
            proxy: spec.proxy.clone(),
            source_profile: spec.source_profile.clone(),
            // Resume sends no session/new or load, so defaults and MCP servers
            // were applied on first connect.
            default_effort: None,
            default_model_config: Default::default(),
            default_mode: None,
            default_model: None,
            mcp_servers: Vec::new(),
            claude_home: spec.claude_home.clone(),
            cancellation: launch_lease
                .as_ref()
                .map_or_else(tokio_util::sync::CancellationToken::new, |lease| {
                    lease.cancellation().child_token()
                }),
            state: spec.state.clone(),
            logged_subagents: Default::default(),
            carried_prompts: launch_lease
                .as_ref()
                .and_then(|lease| lease.carried_prompts())
                .unwrap_or_default(),
        };
        let mut client = Self::connect_via_socket(
            spec.socket_path.clone(),
            launch,
            deadline,
            spec.expected_owner,
            native_store,
            None,
        )
        .await?;
        client.reattach = Some(Box::new(spec));
        Ok(client)
    }

    pub(crate) fn restore_conversation_store(
        projection: &crate::acp::event_sender::ProjectionState,
        record: crate::process::worker_registry::WorkerRecord,
        owner: crate::acp::runner_lifecycle::RunnerIdentity,
        roots: Option<&crate::session::fork::SandboxStoreRoots>,
    ) {
        if !owner.owns_record(&record) {
            return;
        }
        // A registered route alone is not proof of the sandbox roots.
        let roots = roots
            .filter(|(store, _)| {
                owner.birth_fingerprint.is_some()
                    && record.conversation_store.as_deref() == Some(store.path())
            })
            .cloned();
        projection.observe_conversation_store(
            record.conversation_store,
            record.store_agent.as_deref().unwrap_or_default(),
            roots,
        );
    }

    pub fn establishment_projection(
        &self,
    ) -> Option<Arc<crate::acp::event_sender::ProjectionState>> {
        self.establishment_projection
            .clone()
            .or_else(|| self.connection_state.projection.get().cloned())
    }

    pub fn connection_unavailable(&self) -> Option<crate::acp::state::AcpConnectionUnavailability> {
        self.connection_state.loss()
    }

    pub fn owns_connection_loss(
        &self,
        state: &Arc<ConnectionState>,
        observation: crate::acp::state::AcpConnectionUnavailability,
    ) -> bool {
        Arc::ptr_eq(&self.connection_state, state)
            && self.connection_state.loss() == Some(observation)
    }

    pub fn original_request_context(
        &self,
    ) -> Option<crate::acp::establishment::NativeRequestContext> {
        use crate::acp::establishment::{NativeRequestContext, NativeRequestScope};
        let projection = self.establishment_projection()?;
        let receipt = projection.receipt_snapshot()?;
        let attempt = projection.attempt()?;
        let owner = self.connected_runner?;
        if !attempt.same_source(&receipt.attempt) || receipt.owner != owner {
            return None;
        }
        NativeRequestContext::new(
            NativeRequestScope::Original {
                attempt,
                owner,
                store: self.native_store.clone().map(Arc::new),
                operation: None,
            },
            None,
        )
        .with_original_evidence(receipt)
        .ok()
    }

    pub(crate) fn has_pending_decisions(&self) -> bool {
        self.pending_responders
            .try_lock()
            .map_or(true, |pending| !pending.is_empty())
    }

    fn applied_receipt(
        &self,
    ) -> Option<Arc<crate::acp::establishment::NativeEstablishmentReceipt>> {
        let projection = self.establishment_projection()?;
        projection.receipt_snapshot().filter(|receipt| {
            receipt.owner.birth_fingerprint.is_some()
                && Some(receipt.owner) == self.connected_runner
                && projection.applied().is_some_and(|applied| {
                    applied.attempt_id == receipt.attempt.id
                        && applied.choice.acp_session_id.as_deref() == receipt.session_id()
                })
        })
    }

    /// Host evidence, or the sandbox's answer for this conversation and activity.
    pub(crate) fn has_idle_save_evidence(&self, activity_seq: u64) -> bool {
        self.has_native_save_evidence()
            || self
                .sandbox_save
                .lock()
                .expect("sandbox save lock")
                .as_ref()
                .is_some_and(|save| self.sandbox_save_matches(save, activity_seq))
    }

    /// Starts a stop attempt. A sandbox's answer serves one attempt, because the transcript can
    /// change before the next.
    pub(crate) fn begin_idle_stop(&self, activity_seq: u64) -> bool {
        if self.has_native_save_evidence() {
            return true;
        }
        let mut answer = self.sandbox_save.lock().expect("sandbox save lock");
        answer
            .as_mut()
            .filter(|save| !save.used && self.sandbox_save_matches(save, activity_seq))
            .map(|save| save.used = true)
            .is_some()
    }

    fn sandbox_save_matches(&self, save: &SandboxSave, activity_seq: u64) -> bool {
        save.activity_seq == activity_seq
            && self
                .applied_receipt()
                .is_some_and(|receipt| receipt.session_id() == Some(&save.conversation_id))
    }

    /// A running check holds its own handle on the answer.
    pub fn sandbox_check_running(&self) -> bool {
        Arc::strong_count(&self.sandbox_save) > 1
    }

    #[cfg(any(test, debug_assertions))]
    pub fn test_note_sandbox_save(&self, conversation_id: &str, activity_seq: u64) {
        *self.sandbox_save.lock().unwrap() = Some(SandboxSave {
            conversation_id: conversation_id.into(),
            activity_seq,
            used: false,
        });
    }

    pub(crate) fn check_sandbox_save(&self, activity_seq: u64, reply_id: Option<&str>) {
        if self.sandbox_check_running() {
            return;
        }
        let Some(reply_id) = reply_id.map(str::to_owned) else {
            return;
        };
        let Some(spec) = self.reattach.as_ref() else {
            return;
        };
        let Some((sandbox, _)) = spec.sandbox.clone() else {
            return;
        };
        let Some(id) = self
            .applied_receipt()
            .and_then(|receipt| receipt.session_id().map(str::to_owned))
        else {
            return;
        };
        let agent_key = spec.agent_key.clone();
        let saved = Arc::clone(&self.sandbox_save);
        tokio::task::spawn_blocking(move || {
            if sandbox.has_saved(&agent_key, &id, &reply_id) {
                *saved.lock().expect("sandbox save lock") = Some(SandboxSave {
                    conversation_id: id,
                    activity_seq,
                    used: false,
                });
            }
        });
    }

    pub(crate) fn has_native_save_evidence(&self) -> bool {
        use crate::session::capture::store;
        let Some(receipt) = self.applied_receipt() else {
            return false;
        };
        let saved = || -> Option<bool> {
            let sid = receipt.session_id()?;
            let execution = receipt.store.as_ref()?;
            let [root] = execution.stores.as_slice() else {
                return None;
            };
            if execution.filesystem != "host" || execution.cwd_filesystem != "host" {
                return None;
            }
            let layout = store::transcript_layout(&execution.agent)?;
            let leaf = store::transcript_name(layout, sid).ok()?;
            let relative = std::path::Path::new(layout.directory)
                .join(store::encode_claude_project_path(execution.cwd.to_str()?))
                .join(leaf);
            let dir = crate::session::AnchoredDir::open_reference(root).ok()?;
            let nonempty = |path: &std::path::Path| {
                dir.open_file(path, false)
                    .and_then(|file| file.metadata().map_err(Into::into))
                    .is_ok_and(|metadata| metadata.len() > 0)
            };
            if nonempty(&relative) {
                return Some(true);
            }
            let (matches, _) = store::transcripts_by_id(layout, &dir, sid).ok()?;
            Some(matches.into_iter().any(|(path, lookup)| {
                path != relative && matches!(lookup, Ok(Some(true))) && nonempty(&path)
            }))
        };
        saved() == Some(true)
    }

    pub fn connection_ready(&self) -> bool {
        self.connection_state.ready()
            && self
                .establishment_projection
                .as_ref()
                .is_none_or(|projection| projection.applied().is_some())
    }

    pub async fn wait_until_usable(&self) -> Result<(), AcpError> {
        self.connection_state.wait_until_usable().await
    }

    pub fn original_establishment_rejection(
        &self,
        expected: crate::acp::establishment::AttemptId,
    ) -> Option<AcpError> {
        let raw = {
            let rejection = self
                .connection_state
                .original_establishment_rejection
                .lock()
                .expect("original establishment rejection");
            let (_, raw) = rejection
                .as_ref()
                .filter(|(attempt, _)| *attempt == expected)?;
            Arc::clone(raw)
        };
        let error = errors::acp_error_from_value(Arc::unwrap_or_clone(raw));
        let message = errors::public_error_message(&error);
        if errors::is_authentication_failure(&message) {
            return Some(AcpError::AuthRequired(format!(
                "ACP connection failed: {message}"
            )));
        }
        rate_limit::classify_rate_limit_error(&error, None, crate::time::Timestamp::now())
            .map(|info| AcpError::RateLimited(Box::new(info)))
    }

    pub fn connected_runner(&self) -> Option<crate::acp::runner_lifecycle::RunnerIdentity> {
        self.connected_runner
    }

    pub fn ensure_available(&self) -> Result<(), AcpError> {
        self.connection_state.admit(|| ())
    }

    /// Set once the runner side ended this client's control channel.
    pub fn control_loss(&self) -> Option<control::ControlLoss> {
        self.control_loss.as_ref()?.get()
    }

    pub fn verified_proxy(&self) -> bool {
        self.control_loss
            .as_ref()
            .is_some_and(control::ControlLossHandle::proxied)
    }

    /// Claims the terminal of the turn `loss` left in flight. `false` when no
    /// turn was in flight or a path that survived the loss already published it.
    pub fn claim_lost_turn(&self, loss: control::ControlLoss) -> bool {
        loss.turn_in_flight
            && self
                .reattach
                .as_ref()
                .is_none_or(|spec| spec.state.terminal_claim.claim())
    }

    /// Dial the same runner again after [`Self::control_loss`]. Ready before
    /// the resume, whose replay the caller must drain; `AcpSessionAssigned`
    /// confirms it.
    pub async fn reattach(
        &self,
        stored_acp_session_id: String,
        in_flight_turn: bool,
        deadline: tokio::time::Instant,
        launch_lease: crate::acp::runner_lifecycle::Lease,
    ) -> Result<Self, AcpError> {
        let spec = *self.reattach.clone().ok_or(AcpError::NotRunning)?;
        let unsuccessful_main = spec.state.terminal_claim.failed();
        let mode = ConnectMode::Resume {
            acp_session_id: stored_acp_session_id,
            in_flight_turn: in_flight_turn && !spec.state.terminal_claim.claimed(),
            unsuccessful_main,
            live_recovery: Some(deadline),
        };
        let mut client = Self::resume(
            spec,
            self.session_id.clone(),
            mode,
            Some(deadline),
            Some(launch_lease),
            self.native_store.clone(),
        )
        .await?;
        client.runner_pid = self.runner_pid;
        Ok(client)
    }

    pub fn ensure_established(&self) -> Result<(), AcpError> {
        self.ensure_available()?;
        // Native work cannot overtake a queued Fresh writer. Direct human
        // resolutions use ensure_available and release their existing callback.
        let _duration = self
            .connection_state
            .callback_duration
            .try_read()
            .map_err(|_| {
                AcpError::ResetFailed(
                    "conversation reset is in progress; request was not issued".into(),
                )
            })?;
        if self.establishment_projection.is_some() && !self.connection_ready() {
            return Err(crate::acp::establishment::EstablishmentRefusal::Unresolved.into());
        }
        Ok(())
    }

    /// Capture a new operation from this client's certified original projection.
    /// The value is frozen before the command encounters its first queue await.
    pub async fn capture_operation_context(
        &self,
        correlation: crate::acp::establishment::NativeOperationCorrelation,
        deadline: tokio::time::Instant,
        expected: Option<&crate::acp::establishment::EstablishmentAttempt>,
    ) -> Result<Option<crate::acp::establishment::NativeRequestContext>, AcpError> {
        use crate::acp::establishment::{EstablishmentRefusal, NativeOperationPermission};
        self.ensure_established()?;
        let Some(projection) = self.establishment_projection() else {
            // Unprojected local clients have no native authority to transport.
            return if self.connected_runner.is_none() && expected.is_none() {
                Ok(None)
            } else {
                Err(EstablishmentRefusal::Unconfirmed.into())
            };
        };
        let applied = projection
            .applied()
            .ok_or(EstablishmentRefusal::Unconfirmed)?;
        let receipt = projection
            .receipt_snapshot()
            .ok_or(EstablishmentRefusal::Unconfirmed)?;
        let owner = self
            .connected_runner
            .ok_or(EstablishmentRefusal::Unconfirmed)?;
        if applied.attempt_id != receipt.attempt.id
            || expected.is_some_and(|expected| !receipt.attempt.same_source(expected))
        {
            return Err(EstablishmentRefusal::Superseded.into());
        }
        let permission = tokio::select! {
            biased;
            _ = self.connection_state.wait_callback_end() => {
                self.ensure_established()?;
                return Err(AcpError::NotRunning);
            }
            _ = self.connection_shutdown.cancelled() => {
                self.ensure_established()?;
                return Err(AcpError::NotRunning);
            }
            captured = tokio::time::timeout_at(deadline,
                NativeOperationPermission::capture_owned(&receipt, owner, correlation, deadline),
            ) => captured.map_err(|_| AcpError::RegistryBusy)?
                .map_err(|error| {
                    if error.is::<crate::process::worker_registry::RegistryBusy>() {
                        AcpError::RegistryBusy
                    } else {
                        EstablishmentRefusal::Superseded.into()
                    }
                })?,
        };
        self.ensure_established()?;
        if !projection
            .applied()
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &applied))
            || !projection
                .receipt_snapshot()
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &receipt))
        {
            return Err(EstablishmentRefusal::Superseded.into());
        }
        Ok(Some(crate::acp::establishment::NativeRequestContext::new(
            crate::acp::establishment::NativeRequestScope::Operation {
                permission: Arc::new(permission),
            },
            Some(receipt),
        )))
    }

    async fn queue_command(
        &self,
        command: ClientCmd,
        correlation: Option<crate::acp::establishment::NativeOperationCorrelation>,
    ) -> Result<QueuedClientCmd, AcpError> {
        use crate::acp::establishment::EstablishmentRefusal;
        if command.requires_operation() != correlation.is_some() {
            return Err(EstablishmentRefusal::Unconfirmed.into());
        }
        let scope = match &command {
            ClientCmd::Shutdown => None,
            #[cfg(any(test, debug_assertions))]
            ClientCmd::FlushForTest(_) => None,
            ClientCmd::ResumeBackgroundTailing(_) | ClientCmd::ResumeTaskTailing(_) => None,
            _ => {
                let deadline = match &command {
                    ClientCmd::ResetSession { deadline, .. } => *deadline,
                    _ => tokio::time::Instant::now() + crate::acp::supervisor::WORKER_READY_TIMEOUT,
                };
                self.capture_operation_context(
                    correlation.ok_or(EstablishmentRefusal::Unconfirmed)?,
                    deadline,
                    None,
                )
                .await?
            }
        };
        Ok(QueuedClientCmd {
            command,
            scope,
            correlation,
        })
    }

    async fn send_cmd(
        &self,
        cmd: ClientCmd,
        request_nonce: Option<uuid::Uuid>,
    ) -> Result<crate::acp::establishment::NativeOperationCorrelation, AcpError> {
        let correlation = crate::acp::establishment::NativeOperationCorrelation::new(request_nonce);
        let queued = self.queue_command(cmd, Some(correlation)).await?;
        self.send_queued(queued).await?;
        Ok(correlation)
    }

    pub fn initial_prompt_intent_available(&self) -> bool {
        self.connection_state.initial_prompt_intent_available()
    }

    async fn send_queued(&self, queued: QueuedClientCmd) -> Result<(), AcpError> {
        self.ensure_established()?;
        let cmd_tx = self.cmd_tx.as_ref().ok_or(AcpError::NotRunning)?;
        let permit = tokio::select! {
            biased;
            observation = self.connection_state.wait_unavailable() =>
                return Err(AcpError::ConnectionUnavailable(observation)),
            permit = cmd_tx.reserve() => permit.map_err(|_| {
                self.connection_unavailable().map(AcpError::ConnectionUnavailable)
                    .unwrap_or(AcpError::NotRunning)
            })?,
        };
        self.ensure_established()?;
        self.connection_state.admit(|| {
            permit.send(queued);
        })?;
        Ok(())
    }

    /// Attachments follow the text block, which an attachment-only prompt
    /// omits. Callers gate kinds on the agent's prompt capabilities (#1000).
    pub async fn send_prompt(
        &self,
        text: &str,
        attachments: &[AttachmentBlob],
    ) -> Result<(), AcpError> {
        self.send_prompt_as(text, text, attachments).await
    }

    /// Sends the augmented text while keeping the original for retry.
    pub async fn send_prompt_as(
        &self,
        text: &str,
        original: &str,
        attachments: &[AttachmentBlob],
    ) -> Result<(), AcpError> {
        self.ensure_established()?;
        if self.cmd_tx.is_none() {
            return Err(AcpError::NotRunning);
        }
        let blocks = Self::prompt_blocks(text, attachments);
        // Behind carried prompts it must keep their order and survive a second
        // restart that takes the carrier. A carried prompt has no token, and is
        // never registered, so a restart cannot take it from both lists.
        let prompt = match self.carried_prompts.append_if_queued(PromptInput {
            blocks,
            attachments: attachments.iter().map(AttachmentBlob::to_ref).collect(),
            original: (original != text).then(|| original.to_string()),
            token: 0,
        }) {
            Ok(()) => return Ok(()),
            Err(prompt) => prompt,
        };
        let prompt = self.pre_assignment.register(prompt);
        let token = prompt.token;
        let sent = self
            .send_cmd(ClientCmd::Prompt(prompt), None)
            .await
            .map(|_| ());
        if sent.is_err() {
            self.pre_assignment.unregister(token);
        }
        sent
    }

    /// Whether this receiver still owns carried input waiting for or in Native dispatch.
    pub fn has_carried_work(&self) -> bool {
        self.carried_prompts.has_work()
    }

    /// Prompts accepted before this client's session was assigned, in order,
    /// and whether it was already assigned. Each prompt is delivered by the
    /// replacement or skipped by this client's own command loop, never both.
    pub fn take_unassigned_prompts(&self) -> (Vec<PromptInput>, bool) {
        self.pre_assignment.take_for_handoff()
    }

    /// Drops the prompts accepted before assignment, so a restart carries none.
    pub fn discard_unassigned_prompts(&self) {
        self.pre_assignment.discard_unassigned();
    }

    /// A client whose session is not assigned yet, as a fresh start is.
    #[cfg(any(test, debug_assertions))]
    pub fn unassigned_for_test(mut self) -> Self {
        self.pre_assignment = Arc::new(PreAssignment::new(false));
        self
    }

    #[cfg(any(test, debug_assertions))]
    pub fn mark_assigned_for_test(&self) {
        self.pre_assignment.mark_assigned();
    }

    fn prompt_blocks(text: &str, attachments: &[AttachmentBlob]) -> Vec<ContentBlock> {
        use base64::Engine as _;
        let mut blocks = Vec::with_capacity(1 + attachments.len());
        if !text.is_empty() || attachments.is_empty() {
            blocks.push(ContentBlock::Text(TextContent::new(text)));
        }
        for att in attachments {
            let encode = || base64::engine::general_purpose::STANDARD.encode(&att.data);
            let mime = att.mime_type.clone();
            blocks.push(match att.kind {
                PromptAttachmentKind::Image => {
                    ContentBlock::Image(ImageContent::new(encode(), mime))
                }
                PromptAttachmentKind::Audio => {
                    ContentBlock::Audio(AudioContent::new(encode(), mime))
                }
                PromptAttachmentKind::Resource => {
                    let uri = format!("attachment:///{}", att.id);
                    let text = (mime.starts_with("text/") || mime == "application/json")
                        .then(|| std::str::from_utf8(&att.data).ok())
                        .flatten();
                    let contents = match text {
                        Some(text) => EmbeddedResourceResource::TextResourceContents(
                            TextResourceContents::new(text, uri).mime_type(mime),
                        ),
                        None => EmbeddedResourceResource::BlobResourceContents(
                            BlobResourceContents::new(encode(), uri).mime_type(mime),
                        ),
                    };
                    ContentBlock::Resource(EmbeddedResource::new(contents))
                }
            });
        }
        blocks
    }

    pub async fn prepare_initial_prompt(
        self: &Arc<Self>,
        expected: Arc<crate::acp::establishment::EstablishmentAttempt>,
        cancellation: tokio_util::sync::CancellationToken,
        text: &str,
        attachments: &[AttachmentBlob],
    ) -> Result<commands::PreparedInitialPrompt, AcpError> {
        use crate::acp::establishment::{CreationStage, EstablishmentOrigin, EstablishmentRefusal};
        self.ensure_available()?;
        if !(self.initial_prompt_intent_available() || self.connection_ready())
            || expected.session_id != self.session_id.0
            || !matches!(
                expected.origin,
                EstablishmentOrigin::Creation {
                    stage: CreationStage::Admitted
                }
            )
        {
            return Err(EstablishmentRefusal::Unresolved.into());
        }
        let owner = self
            .connected_runner
            .ok_or(EstablishmentRefusal::Unconfirmed)?;
        let sender = self.cmd_tx.as_ref().ok_or(AcpError::NotRunning)?.clone();
        let permit = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Err(AcpError::NotRunning),
            _ = self.connection_state.wait_callback_end() => return Err(AcpError::NotRunning),
            reserved = sender.reserve_owned() => reserved.map_err(|_| AcpError::NotRunning)?,
        };
        self.ensure_available()?;
        let id = uuid::Uuid::new_v4();
        let input = PromptInput {
            blocks: Self::prompt_blocks(text, attachments),
            attachments: attachments.iter().map(AttachmentBlob::to_ref).collect(),
            original: None,
            token: 0,
        };
        {
            let mut slot = self.connection_state.initial_prompt.lock().unwrap();
            if slot.is_some() || cancellation.is_cancelled() {
                return Err(EstablishmentRefusal::Unresolved.into());
            }
            *slot = Some(commands::InitialPromptState {
                id,
                cancellation: cancellation.clone(),
                seq: None,
                correlation: None,
                issued: false,
                input: Some(input),
            });
        }
        let queued = QueuedClientCmd {
            command: ClientCmd::InitialPromptIntent(commands::InitialPromptIntent {
                id,
                client: Arc::downgrade(self),
                expected,
                owner,
                cancellation,
            }),
            scope: None,
            correlation: None,
        };
        Ok(commands::PreparedInitialPrompt {
            client: Arc::clone(self),
            id,
            permit: Some(permit),
            queued: Some(queued),
        })
    }

    pub fn initial_prompt_identity(&self) -> Option<uuid::Uuid> {
        if self.ensure_available().is_err() {
            return None;
        }
        self.connection_state
            .initial_prompt
            .lock()
            .unwrap()
            .as_ref()
            .filter(|pending| !pending.cancellation.is_cancelled())
            .map(|pending| pending.id)
    }

    /// `None` leaves the cancellation right untouched if the prompt slot is busy.
    pub(crate) fn try_take_cancelled_initial_prompt(
        &self,
        id: uuid::Uuid,
        seq: u64,
    ) -> Option<bool> {
        let mut slot = match self.connection_state.initial_prompt.try_lock() {
            Ok(slot) => slot,
            Err(std::sync::TryLockError::WouldBlock) => return None,
            Err(std::sync::TryLockError::Poisoned(err)) => panic!("{err}"),
        };
        let matches = slot.as_ref().is_some_and(|pending| {
            pending.id == id
                && pending.seq == Some(seq)
                && pending.correlation.is_none()
                && !pending.issued
                && pending.cancellation.is_cancelled()
        });
        if matches {
            slot.take();
        }
        Some(matches)
    }

    pub(crate) fn wait_for_initial_prompt_slot(&self) {
        drop(self.connection_state.initial_prompt.lock().unwrap());
    }

    pub(crate) fn take_initial_prompt_for_restart(&self) -> Option<PromptInput> {
        self.connection_state
            .admit(|| {
                let mut slot = self.connection_state.initial_prompt.lock().unwrap();
                let pending = slot.as_ref()?;
                if pending.seq.is_none()
                    || pending.correlation.is_some()
                    || pending.issued
                    || pending.cancellation.is_cancelled()
                {
                    return None;
                }
                let pending = slot.take()?;
                pending.cancellation.cancel();
                pending.input
            })
            .ok()
            .flatten()
    }

    fn clear_initial_prompt(&self, id: uuid::Uuid) {
        let mut slot = self.connection_state.initial_prompt.lock().unwrap();
        if slot.as_ref().is_some_and(|pending| pending.id == id) {
            slot.take();
        }
    }

    fn cancel_pending_initial_prompt(&self) {
        if let Some(pending) = self
            .connection_state
            .initial_prompt
            .lock()
            .unwrap()
            .as_ref()
        {
            pending.cancellation.cancel();
        }
    }

    pub async fn cancel_initial_prompt(
        &self,
        id: uuid::Uuid,
    ) -> Result<commands::InitialPromptCancellation, AcpError> {
        use commands::InitialPromptCancellation;
        self.ensure_available()?;
        let expected = {
            let mut slot = self.connection_state.initial_prompt.lock().unwrap();
            let Some(pending) = slot.as_mut().filter(|pending| pending.id == id) else {
                return Ok(InitialPromptCancellation::Missing);
            };
            if pending.cancellation.is_cancelled() {
                return Ok(InitialPromptCancellation::Missing);
            }
            if !pending.issued {
                pending.cancellation.cancel();
                if pending.correlation.is_some() {
                    return Ok(InitialPromptCancellation::ConsumerWillSettle);
                }
                return Ok(match pending.seq {
                    Some(seq) => InitialPromptCancellation::Pending { seq },
                    None => InitialPromptCancellation::BeforePublication,
                });
            }
            pending
                .correlation
                .ok_or(crate::acp::establishment::EstablishmentRefusal::Unconfirmed)?
        };
        self.send_cmd(ClientCmd::CancelInitialPrompt { id, expected }, None)
            .await?;
        Ok(InitialPromptCancellation::Issued)
    }

    /// Best-effort `session/cancel`; Ok even with no turn in flight. With
    /// `expect`, only that turn is cancelled and any other is `Stale`, which
    /// needs the connection's reply. Without it the cancel is fire-and-forget
    /// and reports `Requested` once enqueued.
    pub async fn cancel_prompt(
        &self,
        expect: Option<TurnIdentity>,
    ) -> Result<CancelOutcome, AcpError> {
        let (respond_to, outcome) = oneshot::channel();
        self.send_cmd(ClientCmd::Cancel { expect, respond_to }, None)
            .await?;
        if expect.is_none() {
            return Ok(CancelOutcome::Requested);
        }
        outcome.await.map_err(|_| AcpError::AgentExited)?
    }

    /// The live turn of this worker, for conditional stops.
    pub fn turns(&self) -> &Arc<TurnTracker> {
        &self.turns
    }

    pub(super) fn live_turn_identity(&self) -> Option<TurnIdentity> {
        if self.cmd_tx.as_ref()?.is_closed() {
            return None;
        }
        self.turns.current()
    }

    /// Cancel one subagent's work without ending the root turn. False when the
    /// child is unknown or cannot be cancelled.
    pub async fn cancel_child(&self, session_id: &str) -> Result<bool, AcpError> {
        let (respond_to, sent) = oneshot::channel();
        self.send_cmd(
            ClientCmd::CancelChild {
                session_id: session_id.to_string(),
                respond_to,
            },
            None,
        )
        .await?;
        sent.await.map_err(|_| AcpError::AgentExited)
    }

    /// Skip the cancel-escalation grace on the captured turn after successful transport submission.
    pub(crate) async fn force_cancel(
        &self,
        expect: Option<TurnIdentity>,
    ) -> Result<ForceStopOutcome, AcpError> {
        let (respond_to, outcome) = oneshot::channel();
        self.send_cmd(ClientCmd::ForceStop { expect, respond_to }, None)
            .await?;
        let outcome = outcome.await.map_err(|_| AcpError::AgentExited)??;
        if matches!(outcome, ForceStopOutcome::Idle) {
            self.turns.end(expect);
        }
        Ok(outcome)
    }

    /// Config-option mode wins over legacy `session/set_mode` when both exist.
    pub async fn set_mode(
        &self,
        mode_id: &str,
        request_nonce: Option<uuid::Uuid>,
    ) -> Result<crate::acp::establishment::NativeOperationCorrelation, AcpError> {
        self.send_cmd(
            ClientCmd::SetMode {
                mode_id: mode_id.to_string(),
                confirmed: None,
            },
            request_nonce,
        )
        .await
    }

    pub async fn set_mode_confirmed(&self, mode_id: &str) -> Result<(), AcpError> {
        let (confirmed, reply) = oneshot::channel();
        self.send_cmd(
            ClientCmd::SetMode {
                mode_id: mode_id.to_string(),
                confirmed: Some(confirmed),
            },
            None,
        )
        .await?;
        match tokio::time::timeout(MODE_CONFIRM_TIMEOUT, reply).await {
            Ok(Ok(result)) => result.map_err(|failure| match failure {
                ModeFailure::Refused(reason) => AcpError::ModeNotApplied(reason),
                ModeFailure::Lost => AcpError::AgentExited,
            }),
            Ok(Err(_)) => Err(AcpError::AgentExited),
            Err(_) => Err(AcpError::ModeUnanswered),
        }
    }

    pub async fn set_mode_for_establishment(
        &self,
        mode_id: &str,
        expected: Option<&Arc<crate::acp::establishment::EstablishmentAttempt>>,
        deadline: tokio::time::Instant,
    ) -> Result<crate::acp::establishment::NativeOperationCorrelation, AcpError> {
        if expected.is_none() && self.establishment_projection.is_some() {
            return Err(crate::acp::establishment::EstablishmentRefusal::Unconfirmed.into());
        }
        let correlation = crate::acp::establishment::NativeOperationCorrelation::new(None);
        let scope = self
            .capture_operation_context(correlation, deadline, expected.map(Arc::as_ref))
            .await?;
        let queued = QueuedClientCmd {
            command: ClientCmd::SetMode {
                mode_id: mode_id.to_string(),
                confirmed: None,
            },
            scope,
            correlation: Some(correlation),
        };
        tokio::time::timeout_at(deadline, self.send_queued(queued))
            .await
            .map_err(|_| AcpError::RegistryBusy)??;
        Ok(correlation)
    }

    pub async fn set_config_option(
        &self,
        config_id: &str,
        value: &str,
        remember: bool,
        request_nonce: Option<uuid::Uuid>,
    ) -> Result<crate::acp::establishment::NativeOperationCorrelation, AcpError> {
        self.send_cmd(
            ClientCmd::SetConfigOption {
                config_id: config_id.to_string(),
                value: value.to_string(),
                remember,
            },
            request_nonce,
        )
        .await
    }

    /// Spawn tailers for sub-agents that survived a daemon restart, from
    /// every unresolved `BackgroundAgentLaunched` for the session. A send
    /// failure just means the connection already died; the caller's next
    /// sweep detaches what is left.
    pub async fn resume_background_tailing(
        &self,
        launches: Vec<crate::acp::event_store::UnresolvedBackgroundAgentLaunch>,
    ) -> Result<(), AcpError> {
        let cmd_tx = self.cmd_tx.as_ref().ok_or(AcpError::NotRunning)?;
        cmd_tx
            .send(
                self.queue_command(ClientCmd::ResumeBackgroundTailing(launches), None)
                    .await?,
            )
            .await
            .map_err(|_| AcpError::AgentExited)
    }

    /// Spawn transcript tailers for background tasks that survived a daemon
    /// restart. Errors like [`Self::resume_background_tailing`].
    pub async fn resume_task_tailing(
        &self,
        tasks: Vec<crate::acp::state::BackgroundTaskLaunch>,
    ) -> Result<(), AcpError> {
        let cmd_tx = self.cmd_tx.as_ref().ok_or(AcpError::NotRunning)?;
        cmd_tx
            .send(
                self.queue_command(ClientCmd::ResumeTaskTailing(tasks), None)
                    .await?,
            )
            .await
            .map_err(|_| AcpError::AgentExited)
    }

    pub fn supports_subagents(&self) -> bool {
        self.reattach
            .as_ref()
            .is_some_and(|spec| launch_profile(&spec.agent_key, spec.degraded).supports_subagents)
    }

    #[cfg(any(test, debug_assertions))]
    pub async fn test_park_approval(
        &self,
        nonce: Nonce,
    ) -> oneshot::Receiver<Option<(ApprovalDecision, Option<String>)>> {
        let (resolve_tx, resolve_rx) = oneshot::channel();
        self.pending_responders.lock().await.insert(
            nonce,
            pending::PendingResponder {
                resolver: pending::PendingResolver::Approval(resolve_tx),
                publication: None,
            },
        );
        let (answer_tx, answer_rx) = oneshot::channel();
        tokio::spawn(async move {
            let answer = match resolve_rx.await {
                Ok(ApprovalResolutionMessage::Decision {
                    decision,
                    option_id,
                }) => Some((decision, option_id)),
                _ => None,
            };
            _ = answer_tx.send(answer);
        });
        answer_rx
    }

    #[cfg(any(test, debug_assertions))]
    pub fn test_terminal_claimed(&self) -> bool {
        self.reattach
            .as_ref()
            .is_some_and(|spec| spec.state.terminal_claim.claimed())
    }

    /// `option_id` picks one of the agent's own options; `None` picks by kind.
    pub async fn resolve_permission(
        &self,
        nonce: Nonce,
        decision: ApprovalDecision,
        option_id: Option<String>,
    ) -> Result<(), AcpError> {
        self.ensure_available()?;
        pending::resolve_approval(
            &self.pending_responders,
            &nonce,
            ApprovalResolutionMessage::Decision {
                decision,
                option_id,
            },
        )
        .await
    }

    pub async fn cancel_permission(&self, nonce: Nonce) -> Result<(), AcpError> {
        self.ensure_available()?;
        pending::resolve_approval(
            &self.pending_responders,
            &nonce,
            ApprovalResolutionMessage::Cancelled,
        )
        .await
    }

    /// The answer is validated before the responder is consumed, so an invalid
    /// answer leaves the elicitation pending for resubmission (#2100).
    pub async fn resolve_elicitation(
        &self,
        nonce: Nonce,
        resolution: ElicitationResolution,
    ) -> Result<(), AcpError> {
        self.ensure_available()?;
        pending::resolve_elicitation(&self.pending_responders, &nonce, resolution).await
    }

    /// Best-effort experimental `session/delete` before shutdown, so adapters
    /// can clean up persisted session state (#1404). Never fatal.
    pub async fn delete_session(&self, acp_session_id: String) -> DeleteSessionOutcome {
        if let Err(error) = self.ensure_available() {
            return DeleteSessionOutcome::Failed(error.to_string());
        }
        let (tx, rx) = oneshot::channel();
        // The guard covers the send too, so a wedged task cannot stall delete,
        // and outlasts the in-task timeout so the task's classification wins.
        let request = async {
            let cmd = ClientCmd::DeleteSession {
                acp_session_id,
                respond_to: tx,
            };
            if let Err(error) = self.send_cmd(cmd, None).await {
                return DeleteSessionOutcome::Failed(error.to_string());
            }
            rx.await
                .unwrap_or_else(|_| DeleteSessionOutcome::Failed("respond channel closed".into()))
        };
        let guard = ACP_SESSION_DELETE_TIMEOUT + std::time::Duration::from_millis(500);
        tokio::time::timeout(guard, request)
            .await
            .unwrap_or(DeleteSessionOutcome::TimedOut)
    }

    /// Drive a conversation reset on the live worker for clear commands whose
    /// adapter cannot return a durable post-reset id (#2979). `text` is the
    /// user's clear invocation, echoed in a mid-turn refusal.
    pub async fn reset_session(
        &self,
        text: &str,
        proposal: Arc<crate::acp::supervisor::LiveFreshProposal>,
        deadline: tokio::time::Instant,
        outer_deadline: tokio::time::Instant,
    ) -> Result<ResetSessionOutcome, AcpError> {
        self.ensure_established()?;
        let (tx, rx) = oneshot::channel();
        let unknown = |message: &str| ResetSessionOutcome::Unknown {
            message: message.into(),
        };
        let mut handed_off = false;
        let request = async {
            let cmd = ClientCmd::ResetSession {
                text: text.to_string(),
                proposal,
                deadline,
                respond_to: tx,
            };
            self.send_cmd(cmd, None).await?;
            handed_off = true;
            Ok(rx
                .await
                .unwrap_or_else(|_| unknown("respond channel closed")))
        };
        match tokio::time::timeout_at(outer_deadline, request).await {
            Ok(result) => result,
            Err(_) if handed_off => Ok(unknown(
                "agent did not answer session/new before the deadline",
            )),
            Err(_) => Ok(ResetSessionOutcome::Failed {
                message: format!(
                    "agent did not answer session/new within {}s",
                    SESSION_RESET_TIMEOUT.as_secs()
                ),
            }),
        }
    }

    pub async fn close_session(&self) -> CloseSessionOutcome {
        if let Err(error) = self.ensure_available() {
            return CloseSessionOutcome::Failed(error.to_string());
        }
        let (respond_to, response) = oneshot::channel();
        let request = async {
            if let Err(error) = self
                .send_cmd(ClientCmd::CloseSession(respond_to), None)
                .await
            {
                return CloseSessionOutcome::Failed(error.to_string());
            }
            response
                .await
                .unwrap_or_else(|_| CloseSessionOutcome::Failed("respond channel closed".into()))
        };
        tokio::time::timeout(
            close::CLOSE_TIMEOUT + std::time::Duration::from_millis(500),
            request,
        )
        .await
        .unwrap_or(CloseSessionOutcome::TimedOut)
    }

    pub async fn shutdown(&self) -> Result<(), AcpError> {
        let _shutdown = self.shutdown_gate.lock().await;
        self.cancel_pending_initial_prompt();
        let native = self
            ._prime_runtime
            .as_ref()
            .and_then(|guard| guard.0.as_ref());
        if native.is_some() {
            _ = self.close_session().await;
        }
        self.connection_state.mark_stopping();
        self.connection_shutdown.cancel();
        let task = self
            .connection_task
            .lock()
            .expect("connection task mutex poisoned")
            .take();
        let connection_result = if let Some(task) = task {
            let mut owned = ShutdownTask {
                task: Some(task),
                slot: &self.connection_task,
            };
            let task = owned.task.as_mut().expect("taken connection task");
            match tokio::time::timeout(CONNECTION_SHUTDOWN_GRACE, &mut *task).await {
                Ok(result) => {
                    owned.task.take();
                    result.map_err(|error| {
                        AcpError::Spawn(format!("connection task failed: {error}"))
                    })
                }
                Err(_) => {
                    task.abort();
                    if tokio::time::timeout(CONNECTION_SHUTDOWN_GRACE, &mut *task)
                        .await
                        .is_ok()
                    {
                        owned.task.take();
                    }
                    Err(AcpError::Spawn("connection shutdown timed out".into()))
                }
            }
        } else {
            if let Some(cmd_tx) = &self.cmd_tx {
                _ = tokio::time::timeout(
                    CONNECTION_SHUTDOWN_GRACE,
                    cmd_tx.send(QueuedClientCmd {
                        command: ClientCmd::Shutdown,
                        scope: None,
                        correlation: None,
                    }),
                )
                .await;
            }
            Ok(())
        };
        if let Some(child) = &self._child {
            let mut child = child.lock().await;
            if native.is_some() {
                if let Some(pid) = child.id() {
                    crate::process::kill_process_tree(pid);
                }
            }
            spawn::kill_agent(&mut child).await;
        }
        if let Some(runtime) = native {
            let runtime = runtime.clone();
            tokio::task::spawn_blocking(move || runtime.cleanup())
                .await
                .map_err(|error| AcpError::Transport(error.to_string()))?
                .map_err(|error| AcpError::Transport(error.to_string()))?;
        }
        connection_result?;
        Ok(())
    }

    /// `None` once the receiver was taken or the connection task ended.
    pub async fn next_event(&mut self) -> Option<SdkEvent> {
        self.inbound.as_mut()?.recv().await
    }

    pub fn take_inbound(&mut self) -> Option<mpsc::Receiver<SdkEvent>> {
        self.inbound.take()
    }
}

#[cfg(all(test, unix))]
mod fs_roots_tests {
    use super::*;

    #[test]
    fn verify_fs_root_checks_the_recorded_identity_on_every_call() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap().join("wt");
        std::fs::create_dir(&root).unwrap();
        let recorded = crate::session::AnchoredDir::open_traversal(&root)
            .unwrap()
            .directory_identity()
            .unwrap();
        let other = crate::session::DirectoryIdentity {
            ino: recorded.ino + 1,
            ..recorded
        };
        let state = SessionState::default();
        state.pin_fs_roots(&root, &[]);

        state.verify_fs_root(&root, None).unwrap();
        state.verify_fs_root(&root, Some(recorded)).unwrap();
        assert!(matches!(
            state.verify_fs_root(&root, Some(other)),
            Err(AcpError::FsRootIdentityMismatch { .. })
        ));
    }

    #[test]
    fn roots_pinned_before_a_swap_keep_resolving_to_the_original_directory() {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().canonicalize().unwrap();
        let (root, moved, outside) = (parent.join("wt"), parent.join("moved"), parent.join("out"));
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(root.join("f.txt"), "in").unwrap();
        std::fs::write(outside.join("f.txt"), "secret").unwrap();
        let state = SessionState::default();
        state.pin_fs_roots(&root, &[]);

        std::fs::rename(&root, &moved).unwrap();
        std::os::unix::fs::symlink(&outside, &root).unwrap();

        // Later construction reuses the pin instead of re-resolving the path.
        let resources = SessionResources::new(root.clone(), Vec::new(), "s".into(), None, &state);
        let text =
            crate::acp::fs_handler::handle_read(&resources.fs_policy, "s", &root.join("f.txt"));
        assert_eq!(text.unwrap(), "in");
    }
}

#[cfg(all(test, unix))]
mod runner_exit_tests {
    use super::*;

    #[tokio::test]
    #[serial_test::serial]
    async fn fresh_runner_rechecks_after_registry_contention_instead_of_refusing_ownership() {
        use crate::process::worker_registry::try_registry_lock;
        use tokio_util::sync::CancellationToken;

        let _home = crate::session::test_support::isolate_app_dir();
        let id = "fresh-runner-admission";
        let registry = try_registry_lock(id).unwrap().unwrap();
        let cancellation = CancellationToken::new();
        let check = AcpClient::check_fresh_runner_admission(id, &cancellation);
        tokio::pin!(check);
        assert!(futures_util::poll!(check.as_mut()).is_pending());
        drop(registry);
        assert!(check.await.unwrap().is_none());

        let _registry = try_registry_lock(id).unwrap().unwrap();
        let check = AcpClient::check_fresh_runner_admission(id, &cancellation);
        tokio::pin!(check);
        assert!(futures_util::poll!(check.as_mut()).is_pending());
        cancellation.cancel();
        assert!(matches!(check.await, Err(AcpError::Spawn(_))));
    }
}
