//! ACP client: aoe is the ACP client, the agent adapter the server.
//!
//! `AcpClient` launches or attaches to an agent and runs one long-lived
//! connection task (see `connection`) that owns the session; this module holds
//! the public surface, and each concern lives in a submodule.

mod aoe_ingress;
mod batch;
mod between_prompt;
mod close;
mod commands;
mod config_options;
mod connection;
mod control;
mod delete;
mod errors;
mod fs_handlers;
mod handshake;
mod lifecycle;
mod list;
mod opencode;
mod pending;
mod permission_handlers;
mod plan;
mod pre_assignment;
mod rate_limit;
mod raw_input;
#[cfg(test)]
mod recovery_tests;
mod reset;
mod resolve_command;
mod runner;
pub(in crate::acp) mod session_identity;
mod session_sandbox;
mod spawn;
mod steer;
mod terminal_handlers;
#[cfg(test)]
mod test_helpers;
mod tool_context;
mod tool_output;
mod transcript_filter;
mod turns;
mod update_events;
mod watchdog;

pub use close::CloseSessionOutcome;
pub(crate) use commands::PromptInput;
pub use connection::CANCEL_ESCALATION_GRACE;
pub(crate) use control::ControlLoss;
pub use delete::DeleteSessionOutcome;
pub use errors::{is_authentication_failure, AcpError, IncompatibleAgentError};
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
pub use session_sandbox::{effective_launch_env, SessionSandbox};
pub(crate) use session_sandbox::{known_container_workdir, SandboxLayout};
pub(crate) use spawn::{host_environment_denyreason, provider_env_denyreason};
pub use spawn::{ProxyFailurePolicy, ProxySpec, SpawnConfig};
pub use turns::{CancelClaim, CancelOutcome, StopClaim, TurnProbe, TurnTracker};

use crate::acp::agent_compat::ExpectedAgent;
use crate::acp::agent_profiles;
use crate::acp::approvals::{ApprovalDecision, Nonce};
use crate::acp::elicitations::{build_response, summarize_answers, ElicitationResolution};
use crate::acp::event_store::AttachmentBlob;
use crate::acp::fs_handler::{FsPolicy, SandboxPathMap};
use crate::acp::state::{AcpSessionId, Event, TurnIdentity};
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

use self::commands::{ClientCmd, ConnectMode, ForkCheck, ModeFailure};
use self::connection::{run_connection_task, ConnectionParams, RunnerLink};
use self::control::{connect_runner_control_v3, ShutdownControlOnDrop};
use self::delete::ACP_SESSION_DELETE_TIMEOUT;
use self::handshake::wait_for_handshake;
use self::lifecycle::TerminalClaim;
use self::pending::{
    ApprovalResolutionMessage, ElicitationResolutionMessage, PendingResolver, PendingResponders,
};
use self::pre_assignment::PreAssignment;
use self::reset::{SESSION_RESET_IN_TASK_TIMEOUT, SESSION_RESET_TIMEOUT};
use self::runner::spawn_runner_detached;
#[cfg(debug_assertions)]
use self::runner::take_injected_fresh_handshake_failure;
use self::spawn::spawn_subprocess;
use crate::session::capture::store::{transcript_dirs, transcript_layout, DirId, LostProof};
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

pub struct AcpClient {
    pub session_id: AcpSessionId,
    /// Taken by the supervisor's drain task so polling events never holds the
    /// client mutex that `send_prompt` needs.
    inbound: Option<mpsc::Receiver<Event>>,
    cmd_tx: Option<mpsc::Sender<ClientCmd>>,
    pending_responders: PendingResponders,
    _child: Option<Arc<Mutex<tokio::process::Child>>>,
    /// Before `_agent`, so that Prime's cleanup still finds its tree.
    _prime_runtime: Option<crate::process::prime::PrimeCleanupGuard>,
    /// Kills an in-proc agent when the client drops.
    _agent: Option<spawn::InProcAgent>,
    /// The detached runner this client launched, which its lease owns.
    runner_pid: Option<u32>,
    pub native_store: Option<crate::session::ExecutionBinding>,
    pub(crate) conversation_store: Option<PathBuf>,
    /// The agent whose declared store holds the conversation.
    pub(crate) store_agent: Option<String>,
    adapter_name: Arc<std::sync::OnceLock<String>>,
    pub(crate) keep_conversation: Arc<std::sync::atomic::AtomicBool>,
    connection_shutdown: tokio_util::sync::CancellationToken,
    connection_task: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    control_loss: Option<control::ControlLossHandle>,
    reattach: Option<Box<ReattachSpec>>,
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
}

/// The neutral profile when a failed proxy left the adapter unmediated.
fn launch_profile(agent_key: &str, degraded: bool) -> &'static agent_profiles::AgentProfile {
    if degraded {
        &agent_profiles::DEFAULT
    } else {
        agent_profiles::resolve(agent_key)
    }
}

/// Resources and turn ownership survive replacement of the control connection.
struct SessionState {
    /// Roots pinned once per session. `AcpClient::spawn` and `resume` pin them
    /// before the agent runs; `verify_fs_root` rechecks the recorded root identity
    /// on every launch and reattach.
    fs_roots: std::sync::OnceLock<FsPolicy>,
    terminals: TerminalManager,
    terminal_claim: Arc<TerminalClaim>,
    cancel_deadline: Arc<std::sync::Mutex<Option<tokio::time::Instant>>>,
    rate_limit_rejections: Arc<rate_limit::CapturedWindows>,
    /// Deadline per window that has no reset and no turn yet.
    unowned_windows: Arc<std::sync::Mutex<HashMap<String, i64>>>,
    /// When the report that last set each window's state was received, in epoch ms.
    window_set_at: Arc<std::sync::Mutex<HashMap<String, i64>>>,
    turns: Arc<TurnTracker>,
    /// `agent_info.name` from `initialize`.
    adapter_name: Arc<std::sync::OnceLock<String>>,
    /// The conversation is a fork's own: no rejection may reset it to an empty one.
    keep_conversation: Arc<std::sync::atomic::AtomicBool>,
    claims: Arc<aoe_ingress::Claims>,
    /// The pinned execution's card headers; unset falls back to the profile's.
    tool_presentations: std::sync::OnceLock<Arc<agent_profiles::ToolPresentations>>,
    /// Holding its write lock stalls every cancel send.
    #[cfg(test)]
    cancel_send_gate: Arc<tokio::sync::RwLock<()>>,
    #[cfg(test)]
    terminal_publication_waiting: Arc<tokio::sync::Notify>,
    #[cfg(test)]
    transport_settlement_waiting: Arc<tokio::sync::Notify>,
}

impl SessionState {
    /// An empty table is a record from before headers were pinned; the profile's applies.
    fn pin_presentations(&self, execution: Option<&agent_profiles::Execution>) {
        if let Some(execution) = execution.filter(|e| !e.tool_presentations.is_empty()) {
            let _ = self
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
            turns: Arc::default(),
            adapter_name: Arc::default(),
            keep_conversation: Arc::default(),
            claims: Arc::default(),
            tool_presentations: std::sync::OnceLock::new(),
            #[cfg(test)]
            cancel_send_gate: Arc::default(),
            #[cfg(test)]
            terminal_publication_waiting: Arc::default(),
            #[cfg(test)]
            transport_settlement_waiting: Arc::default(),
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

/// Everything a launch or attach hands the connection task.
struct Launch {
    session_id: AcpSessionId,
    mode: ConnectMode,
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
    /// Delivered once the session is established.
    carried_prompts: CarriedPrompts,
}

async fn runner_exited(exit: Option<tokio::sync::watch::Receiver<Option<String>>>) -> String {
    let Some(mut exit) = exit else {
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
        (event_tx, event_rx): (mpsc::Sender<Event>, mpsc::Receiver<Event>),
        transport: ByteStreams<W, R>,
        child: Option<Arc<Mutex<tokio::process::Child>>>,
        runner: Option<RunnerLink>,
    ) -> (AcpClient, oneshot::Receiver<Result<(), AcpError>>)
    where
        W: futures_util::AsyncWrite + Send + 'static,
        R: futures_util::AsyncRead + Send + 'static,
    {
        let (cmd_tx, cmd_rx) = mpsc::channel::<ClientCmd>(16);
        let (ready_tx, ready_rx) = oneshot::channel();
        let shutdown = tokio_util::sync::CancellationToken::new();
        let pending_responders: PendingResponders = Arc::new(Mutex::new(HashMap::new()));
        let label = self.session_id.0.clone();
        let pre_assignment = Arc::new(PreAssignment::new(matches!(
            self.mode,
            ConnectMode::Resume { .. }
        )));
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
            cmd_rx,
            child: child.clone(),
            pending_responders: pending_responders.clone(),
            resources,
            mode: self.mode,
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
        };
        let span = tracing::info_span!("acp_session", session = %label);
        let task = tokio::spawn(run_connection_task(transport, params).instrument(span));
        let client = AcpClient {
            session_id: self.session_id,
            inbound: Some(event_rx),
            cmd_tx: Some(cmd_tx),
            pending_responders,
            _child: child,
            _agent: None,
            runner_pid: None,
            native_store: None,
            conversation_store: None,
            store_agent: None,
            adapter_name: self.state.adapter_name.clone(),
            keep_conversation: self.state.keep_conversation.clone(),
            connection_shutdown: shutdown,
            connection_task: std::sync::Mutex::new(Some(task)),
            _prime_runtime: None,
            control_loss: None,
            reattach: None,
            turns: self.state.turns.clone(),
            claims: self.state.claims.clone(),
            pre_assignment,
            carried_prompts: self.carried_prompts,
        };
        (client, ready_rx)
    }
}

impl AcpClient {
    fn fake(
        session_id: AcpSessionId,
        cmd_tx: Option<mpsc::Sender<ClientCmd>>,
    ) -> (Self, mpsc::Sender<Event>) {
        let (event_tx, event_rx) = mpsc::channel(64);
        let client = Self {
            session_id,
            inbound: Some(event_rx),
            cmd_tx,
            pending_responders: Arc::new(Mutex::new(HashMap::new())),
            _child: None,
            _agent: None,
            runner_pid: None,
            native_store: None,
            conversation_store: None,
            store_agent: None,
            adapter_name: Arc::default(),
            keep_conversation: Arc::default(),
            connection_shutdown: tokio_util::sync::CancellationToken::new(),
            connection_task: std::sync::Mutex::new(None),
            _prime_runtime: None,
            control_loss: None,
            reattach: None,
            turns: Arc::default(),
            claims: Arc::default(),
            pre_assignment: Arc::new(PreAssignment::new(true)),
            carried_prompts: CarriedPrompts::default(),
        };
        (client, event_tx)
    }

    /// A client whose command consumer runs `handle` on every command.
    #[cfg(any(test, debug_assertions))]
    fn fake_with_consumer(
        session_id: AcpSessionId,
        mut handle: impl FnMut(ClientCmd) + Send + 'static,
    ) -> (Self, mpsc::Sender<Event>) {
        let (cmd_tx, mut cmd_rx) = mpsc::channel::<ClientCmd>(16);
        tokio::spawn(async move {
            while let Some(cmd) = cmd_rx.recv().await {
                handle(cmd);
            }
        });
        Self::fake(session_id, Some(cmd_tx))
    }

    #[cfg(test)]
    pub(crate) fn fake_for_test_held_close(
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
                    let _ = entered.send(response);
                }
            }
            ClientCmd::DeleteSession {
                acp_session_id,
                respond_to,
            } => {
                if let Some(deleted) = deleted.take() {
                    let _ = deleted.send(acp_session_id);
                }
                let _ = respond_to.send(DeleteSessionOutcome::UnsupportedMethod);
            }
            _ => {}
        });
        (client, close, deletion)
    }

    #[cfg(any(test, debug_assertions))]
    pub(crate) async fn test_flush_commands(&self) {
        let (done, flushed) = oneshot::channel();
        self.cmd_tx
            .as_ref()
            .expect("command recorder")
            .send(ClientCmd::FlushForTest(done))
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
    pub fn fake_for_test(session_id: AcpSessionId) -> (Self, mpsc::Sender<Event>) {
        Self::fake(session_id, None)
    }

    /// Every command fails with `AgentExited`, as between a connection task
    /// ending and its respawn (#3401).
    #[cfg(test)]
    pub fn fake_for_test_dead_connection(session_id: AcpSessionId) -> Self {
        let (cmd_tx, _) = mpsc::channel::<ClientCmd>(16);
        Self::fake(session_id, Some(cmd_tx)).0
    }

    /// Every named cancel fails its runner write.
    #[cfg(any(test, debug_assertions))]
    pub fn fake_for_test_cancel_write_fails(
        session_id: AcpSessionId,
    ) -> (Self, mpsc::Sender<Event>) {
        Self::fake_with_consumer(session_id, |cmd| {
            if let ClientCmd::Cancel { respond_to, .. } = cmd {
                let _ = respond_to.send(Err(AcpError::NotRunning));
            }
        })
    }

    /// Flags whether `session/delete` was issued, answering it immediately
    /// (#1710).
    #[cfg(any(test, debug_assertions))]
    pub fn fake_for_test_recording(
        session_id: AcpSessionId,
    ) -> (Self, mpsc::Sender<Event>, Arc<AtomicBool>) {
        let saw_delete = Arc::new(AtomicBool::new(false));
        let flag = saw_delete.clone();
        let (client, event_tx) = Self::fake_with_consumer(session_id, move |cmd| {
            if let ClientCmd::DeleteSession { respond_to, .. } = cmd {
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
                let _ = respond_to.send(DeleteSessionOutcome::UnsupportedMethod);
            }
        });
        (client, event_tx, saw_delete)
    }

    /// Records command names in order, answering resets with `"fresh-id"`, deletes as
    /// unsupported (#2979), and refuses only the mode `"refused"`.
    #[cfg(any(test, debug_assertions))]
    pub fn fake_for_test_cmd_recording(
        session_id: AcpSessionId,
    ) -> (
        Self,
        mpsc::Sender<Event>,
        Arc<std::sync::Mutex<Vec<&'static str>>>,
    ) {
        Self::fake_for_test_cmd_recording_with_prompts(session_id, Arc::default())
    }

    /// [`Self::fake_for_test_cmd_recording`] that also appends each prompt's text to `prompts`.
    #[cfg(any(test, debug_assertions))]
    pub fn fake_for_test_cmd_recording_with_prompts(
        session_id: AcpSessionId,
        prompts: Arc<std::sync::Mutex<Vec<String>>>,
    ) -> (
        Self,
        mpsc::Sender<Event>,
        Arc<std::sync::Mutex<Vec<&'static str>>>,
    ) {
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
                ClientCmd::Cancel { respond_to, .. } => {
                    let _ = respond_to.send(Ok(CancelOutcome::Requested));
                    "cancel"
                }
                ClientCmd::CancelChild { .. } => "cancel_child",
                ClientCmd::ForceStop => "force_stop",
                ClientCmd::SetMode { mode_id, confirmed } => {
                    if let Some(confirmed) = confirmed {
                        let _ = confirmed.send(if mode_id == "refused" {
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
                    let _ = respond_to.send(DeleteSessionOutcome::UnsupportedMethod);
                    "delete_session"
                }
                ClientCmd::ResetSession { respond_to, .. } => {
                    let _ = respond_to.send(ResetSessionOutcome::Reset {
                        new_acp_session_id: "fresh-id".into(),
                    });
                    "reset_session"
                }
                ClientCmd::FlushForTest(done) => {
                    let _ = done.send(());
                    return;
                }
                ClientCmd::CloseSession(respond_to) => {
                    let _ = respond_to.send(CloseSessionOutcome::Unsupported);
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
    ) -> (Self, mpsc::Sender<Event>) {
        Self::fake_with_consumer(session_id, move |cmd| match cmd {
            ClientCmd::ResetSession { respond_to, .. } => {
                let _ = respond_to.send(outcome.clone());
            }
            ClientCmd::DeleteSession { respond_to, .. } => {
                let _ = respond_to.send(DeleteSessionOutcome::UnsupportedMethod);
            }
            _ => {}
        })
    }

    /// Launch an agent: a detached runner when `socket_path` is set, else an
    /// in-proc stdio subprocess (tests).
    pub async fn spawn(
        mut config: SpawnConfig,
        session_id: AcpSessionId,
    ) -> Result<Self, AcpError> {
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
        let launch = |sandbox, launched_store: &spawn::LaunchedStore| Launch {
            mode: ConnectMode::Fresh {
                stored_acp_session_id: config.stored_acp_session_id.clone(),
                seed_history_replay: config.seed_history_replay,
                require_load: config.require_load,
                fork_from: config.fork_from.clone(),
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
                        })
                    })
                },
                fork_child: config.fork_child.clone(),
                fork_proof: config
                    .fork_origin
                    .as_ref()
                    .filter(|last| {
                        Some(&last.session_id) == config.stored_acp_session_id.as_ref()
                            && last.store == launched_store.conversation
                    })
                    .and_then(|last| {
                        Some(Box::new(LostProof {
                            store: last.store.clone()?,
                            layout: transcript_layout(&config.store_agent)?,
                            dirs: *last.transcripts.clone()?,
                        }))
                    }),
                prior_conversation: config.prior_conversation,
                logged_subagents: config.logged_subagents.clone(),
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
            carried_prompts: config
                .launch_lease
                .as_ref()
                .and_then(|lease| lease.carried_prompts())
                .unwrap_or_default(),
        };

        if let Some(socket_path) = config.socket_path.clone() {
            // A fresh spawn overwrites the registry entry, so reap any prior
            // runner's process group first or its children leak (#1689).
            crate::process::worker_registry::terminate_and_wait(&session_id.0)
                .await
                .map_err(|e| AcpError::Spawn(format!("previous runtime cleanup: {e:#}")))?;
            if cancellation.is_cancelled() {
                return Err(AcpError::Spawn("launch cancelled before spawning".into()));
            }
            let runner_sandbox = sandbox.as_ref().map(|(handle, _)| handle);
            let (runner_pid, launched_store, runner_exit) =
                spawn_runner_detached(&config, &socket_path, session_id.0.clone(), runner_sandbox)
                    .await?;
            let launch = launch(sandbox, &launched_store);
            let reattach = ReattachSpec {
                socket_path: socket_path.clone(),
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
            };
            let mut client =
                Self::connect_via_socket(socket_path, launch, None, Some(runner_exit)).await?;
            client.runner_pid = Some(runner_pid);
            client.native_store = launched_store.native;
            client.conversation_store = launched_store.conversation;
            client.store_agent = Some(config.store_agent.clone());
            client.reattach = Some(Box::new(reattach));
            return Ok(client);
        }

        let (mut child, launched_store, prime_runtime, adapter_lease) = spawn_subprocess(&config)?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| AcpError::Spawn("no stdin handle".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| AcpError::Spawn("no stdout handle".into()))?;
        let child = Arc::new(Mutex::new(child));
        let launch = launch(sandbox, &launched_store);
        let (label, install_binary) = (launch.session_id.0.clone(), launch.install_binary.clone());
        let (read_half, write_half) = tokio::io::split(batch::wrap(stdout, stdin));
        let transport = ByteStreams::new(write_half.compat_write(), read_half.compat());
        let events = mpsc::channel(64);
        let (mut client, ready_rx) = launch.start(events, transport, Some(child.clone()), None);
        client._agent = Some(spawn::InProcAgent::hold(adapter_lease, &child));
        client._prime_runtime = prime_runtime.map(|mut guard| {
            guard.1 = Some(child.clone());
            guard
        });
        if let Err(error) =
            wait_for_handshake(&label, ready_rx, Some(&child), &install_binary, None).await
        {
            let _ = client.shutdown().await;
            return Err(error);
        }
        client.native_store = launched_store.native;
        client.conversation_store = launched_store.conversation;
        client.store_agent = Some(config.store_agent.clone());
        Ok(client)
    }

    /// Dial a runner's control socket, which carries the whole transport
    /// (#2977). The runner owns the agent, so dropping this client leaves the
    /// worker running.
    async fn connect_via_socket(
        socket_path: PathBuf,
        launch: Launch,
        deadline: Option<tokio::time::Instant>,
        runner_exit: Option<tokio::sync::watch::Receiver<Option<String>>>,
    ) -> Result<Self, AcpError> {
        let control_path = crate::process::worker::control_socket_sibling(&socket_path);
        // Debug-only #1890 hook: fail a fresh handshake after the runner is up.
        #[cfg(debug_assertions)]
        if matches!(launch.mode, ConnectMode::Fresh { .. })
            && take_injected_fresh_handshake_failure()
        {
            return Err(AcpError::Spawn(
                "injected fresh-handshake failure (AOE_ACP_TEST_FAIL_FIRST_HANDSHAKES)".into(),
            ));
        }
        let label = launch.session_id.0.clone();
        let terminal_claim = launch.state.terminal_claim.clone();
        // The reader may see a cached completion right after Attach, before
        // the handshake marks the adopted turn.
        let prompt_in_flight = Arc::new(AtomicBool::new(matches!(
            &launch.mode,
            ConnectMode::Resume {
                in_flight_turn: true,
                ..
            }
        )));
        let events = mpsc::channel(64);
        let connected = tokio::select! {
            biased;
            _ = launch.cancellation.cancelled() => {
                return Err(AcpError::Spawn("runner construction cancelled".into()));
            }
            connected = connect_runner_control_v3(
                &control_path, label.clone(),
                terminal_claim.clone(), prompt_in_flight.clone(),
            ) => connected,
            status = runner_exited(runner_exit) => {
                return Err(AcpError::Spawn(format!(
                    "runner exited before attaching control socket {} ({status}); see the session log for its stderr",
                    control_path.display()
                )));
            }
        };
        let (control, crate_transport) = connected.map_err(|error| {
            AcpError::Spawn(format!(
                "runner control attach failed at {}: {error:#}",
                control_path.display()
            ))
        })?;
        let (read_half, write_half) = tokio::io::split(crate_transport);
        let transport = ByteStreams::new(write_half.compat_write(), read_half.compat());
        // Shuts the runner channel down if the handshake fails or is dropped.
        let mut handshake_control = ShutdownControlOnDrop(Some(control.clone()));
        let install_binary = launch.install_binary.clone();
        let control_loss = control.loss_handle();
        let runner = RunnerLink {
            control,
            prompt_in_flight,
        };
        let (mut client, ready_rx) = launch.start(events, transport, None, Some(runner));
        client.control_loss = Some(control_loss);
        if let Err(error) =
            wait_for_handshake(&label, ready_rx, None, &install_binary, deadline).await
        {
            let _ = client.shutdown().await;
            return Err(error);
        }
        handshake_control.0.take();
        Ok(client)
    }

    /// Reattach to a live runner on `aoe serve` startup. The agent still holds
    /// the session, so no `session/new` or `session/load` is sent: that would
    /// split context or double-load a busy session. `in_flight_turn` lets the
    /// runner's cached completion finish the adopted turn, with a resume-idle
    /// fallback so the UI cannot stay "thinking".
    #[allow(clippy::too_many_arguments)]
    pub async fn attach(
        socket_path: PathBuf,
        cwd: PathBuf,
        additional_dirs: Vec<PathBuf>,
        stored_acp_session_id: String,
        in_flight_turn: bool,
        session_id: AcpSessionId,
        sandbox: Option<(SessionSandbox, SandboxPathMap)>,
        agent_key: String,
        source_profile: Option<String>,
        deadline: Option<tokio::time::Instant>,
        launch_lease: Option<crate::acp::runner_lifecycle::Lease>,
        claude_home: Option<PathBuf>,
        proxy: Option<ProxySpec>,
        degraded: bool,
        adapter_compat: Option<crate::acp::agent_compat::DeclaredCompat>,
        execution: Option<&agent_profiles::Execution>,
    ) -> Result<Self, AcpError> {
        let state = Arc::<SessionState>::default();
        state.pin_presentations(execution);
        let spec = ReattachSpec {
            socket_path,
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
        };
        let mode = ConnectMode::Resume {
            acp_session_id: stored_acp_session_id,
            in_flight_turn,
            live_recovery: None,
        };
        Self::resume(spec, session_id, mode, deadline, launch_lease).await
    }

    async fn resume(
        spec: ReattachSpec,
        session_id: AcpSessionId,
        mode: ConnectMode,
        deadline: Option<tokio::time::Instant>,
        launch_lease: Option<crate::acp::runner_lifecycle::Lease>,
    ) -> Result<Self, AcpError> {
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
            carried_prompts: launch_lease
                .as_ref()
                .and_then(|lease| lease.carried_prompts())
                .unwrap_or_default(),
        };
        let mut client =
            Self::connect_via_socket(spec.socket_path.clone(), launch, deadline, None).await?;
        client.reattach = Some(Box::new(spec));
        Ok(client)
    }

    /// Set once the runner side ended this client's control channel.
    pub(crate) fn control_loss(&self) -> Option<control::ControlLoss> {
        self.control_loss.as_ref()?.get()
    }

    #[cfg(test)]
    pub(crate) fn test_terminal_claimed(&self) -> bool {
        self.reattach
            .as_ref()
            .is_some_and(|spec| spec.state.terminal_claim.claimed())
    }

    /// Claims the terminal of the turn `loss` left in flight. `false` when no
    /// turn was in flight or a path that survived the loss already published it.
    pub(crate) fn claim_lost_turn(&self, loss: control::ControlLoss) -> bool {
        loss.turn_in_flight
            && self
                .reattach
                .as_ref()
                .is_none_or(|spec| spec.state.terminal_claim.claim())
    }

    /// Dial the same runner again after [`Self::control_loss`]. Ready before
    /// the resume, whose replay the caller must drain; `AcpSessionAssigned`
    /// confirms it.
    pub(crate) async fn reattach(
        &self,
        stored_acp_session_id: String,
        in_flight_turn: bool,
        deadline: tokio::time::Instant,
        launch_lease: crate::acp::runner_lifecycle::Lease,
    ) -> Result<Self, AcpError> {
        let spec = *self.reattach.clone().ok_or(AcpError::NotRunning)?;
        let mode = ConnectMode::Resume {
            acp_session_id: stored_acp_session_id,
            in_flight_turn,
            live_recovery: Some(deadline),
        };
        let mut client = Self::resume(
            spec,
            self.session_id.clone(),
            mode,
            Some(deadline),
            Some(launch_lease),
        )
        .await?;
        client.runner_pid = self.runner_pid;
        client.native_store = self.native_store.clone();
        let keep = self
            .keep_conversation
            .load(std::sync::atomic::Ordering::Relaxed);
        client
            .keep_conversation
            .store(keep, std::sync::atomic::Ordering::Relaxed);
        client
            .conversation_store
            .clone_from(&self.conversation_store);
        client.store_agent.clone_from(&self.store_agent);
        Ok(client)
    }

    /// What this worker makes the conversation `acp_session_id` with.
    pub(crate) fn origin_of(&self, acp_session_id: &str) -> crate::session::AcpOrigin {
        let layout = self.store_agent.as_deref().and_then(transcript_layout);
        let stored = self.conversation_store.as_deref().zip(layout);
        crate::session::AcpOrigin {
            session_id: acp_session_id.to_owned(),
            adapter: self.adapter_name.get().cloned(),
            store: self.conversation_store.clone(),
            other_stores: Vec::new(),
            transcript_root: stored
                .and_then(|(store, layout)| DirId::leading_to(&store.join(layout.directory))),
            transcripts: stored
                .and_then(|(store, layout)| transcript_dirs(layout, store, acp_session_id))
                .map(Box::new),
        }
    }

    async fn send_cmd(&self, cmd: ClientCmd) -> Result<(), AcpError> {
        let cmd_tx = self.cmd_tx.as_ref().ok_or(AcpError::NotRunning)?;
        cmd_tx.send(cmd).await.map_err(|_| AcpError::AgentExited)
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

    /// Sends `text` to the agent while a refusal hands back `original`, so
    /// text added to the prompt never reaches the transcript or Retry.
    pub async fn send_prompt_as(
        &self,
        text: &str,
        original: &str,
        attachments: &[AttachmentBlob],
    ) -> Result<(), AcpError> {
        use base64::Engine as _;
        if self.cmd_tx.is_none() {
            return Err(AcpError::NotRunning);
        }
        let mut blocks = Vec::with_capacity(1 + attachments.len());
        if !text.is_empty() || attachments.is_empty() {
            blocks.push(ContentBlock::Text(TextContent::new(text)));
        }
        for att in attachments {
            let data = base64::engine::general_purpose::STANDARD.encode(&att.data);
            let mime = att.mime_type.clone();
            blocks.push(match att.kind {
                PromptAttachmentKind::Image => ContentBlock::Image(ImageContent::new(data, mime)),
                PromptAttachmentKind::Audio => ContentBlock::Audio(AudioContent::new(data, mime)),
                PromptAttachmentKind::Resource => {
                    // The bytes never leave the daemon; the uri only names them.
                    let uri = format!("attachment:///{}", att.id);
                    let is_text = mime.starts_with("text/") || mime == "application/json";
                    let text = if is_text {
                        String::from_utf8(att.data.clone()).ok()
                    } else {
                        None
                    };
                    let contents = match text {
                        Some(text) => EmbeddedResourceResource::TextResourceContents(
                            TextResourceContents::new(text, uri).mime_type(mime),
                        ),
                        None => EmbeddedResourceResource::BlobResourceContents(
                            BlobResourceContents::new(data, uri).mime_type(mime),
                        ),
                    };
                    ContentBlock::Resource(EmbeddedResource::new(contents))
                }
            });
        }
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
        let sent = self.send_cmd(ClientCmd::Prompt(prompt)).await;
        if sent.is_err() {
            self.pre_assignment.unregister(token);
        }
        sent
    }

    /// Prompts accepted before this client's session was assigned, in order,
    /// and whether it was already assigned. Each prompt is delivered by the
    /// replacement or skipped by this client's own command loop, never both.
    pub(crate) fn take_unassigned_prompts(&self) -> (Vec<PromptInput>, bool) {
        self.pre_assignment.take_for_handoff()
    }

    /// Drops the prompts accepted before assignment, so a restart carries none.
    pub(crate) fn discard_unassigned_prompts(&self) {
        self.pre_assignment.discard_unassigned();
    }

    /// A client whose session is not assigned yet, as a fresh start is.
    #[cfg(any(test, debug_assertions))]
    pub(crate) fn unassigned_for_test(mut self) -> Self {
        self.pre_assignment = Arc::new(PreAssignment::new(false));
        self
    }

    #[cfg(any(test, debug_assertions))]
    pub(crate) fn mark_assigned_for_test(&self) {
        self.pre_assignment.mark_assigned();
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
        self.send_cmd(ClientCmd::Cancel { expect, respond_to })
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
        self.send_cmd(ClientCmd::CancelChild {
            session_id: session_id.to_string(),
            respond_to,
        })
        .await?;
        sent.await.map_err(|_| AcpError::AgentExited)
    }

    /// Skip the cancel-escalation grace: an in-flight turn ends as
    /// `user_forced`, which kills and respawns the worker (#1727).
    pub async fn force_cancel(&self) -> Result<(), AcpError> {
        let owner = self.turns.current();
        self.send_cmd(ClientCmd::ForceStop).await?;
        self.turns.end(owner);
        Ok(())
    }

    /// Config-option mode wins over legacy `session/set_mode` when both exist.
    pub async fn set_mode(&self, mode_id: &str) -> Result<(), AcpError> {
        self.send_cmd(ClientCmd::SetMode {
            mode_id: mode_id.to_string(),
            confirmed: None,
        })
        .await
    }

    /// [`Self::set_mode`], `Ok` only once the adapter accepts the mode.
    pub async fn set_mode_confirmed(&self, mode_id: &str) -> Result<(), AcpError> {
        let (confirmed, reply) = oneshot::channel();
        self.send_cmd(ClientCmd::SetMode {
            mode_id: mode_id.to_string(),
            confirmed: Some(confirmed),
        })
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

    pub async fn set_config_option(
        &self,
        config_id: &str,
        value: &str,
        remember: bool,
    ) -> Result<(), AcpError> {
        self.send_cmd(ClientCmd::SetConfigOption {
            config_id: config_id.to_string(),
            value: value.to_string(),
            remember,
        })
        .await
    }

    /// Removes a parked permission responder. A nonce belonging to an
    /// elicitation is unknown here.
    async fn take_approval(
        &self,
        nonce: &Nonce,
    ) -> Result<oneshot::Sender<ApprovalResolutionMessage>, AcpError> {
        let mut map = self.pending_responders.lock().await;
        let PendingResolver::Approval(_) = &map.get(nonce).ok_or(AcpError::UnknownNonce)?.resolver
        else {
            return Err(AcpError::UnknownNonce);
        };
        let PendingResolver::Approval(resolver) = map.remove(nonce).unwrap().resolver else {
            unreachable!("checked above");
        };
        Ok(resolver)
    }

    /// Whether the agent reports its subagents as child sessions.
    pub fn supports_subagents(&self) -> bool {
        self.reattach
            .as_ref()
            .is_some_and(|spec| launch_profile(&spec.agent_key, spec.degraded).supports_subagents)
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
            .send(ClientCmd::ResumeBackgroundTailing(
                launches
                    .into_iter()
                    .map(|l| (l.agent_id, l.output_file))
                    .collect(),
            ))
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
            .send(ClientCmd::ResumeTaskTailing(tasks))
            .await
            .map_err(|_| AcpError::AgentExited)
    }

    /// `option_id` picks one of the agent's own options; `None` picks by kind.
    pub async fn resolve_permission(
        &self,
        nonce: Nonce,
        decision: ApprovalDecision,
        option_id: Option<String>,
    ) -> Result<(), AcpError> {
        self.take_approval(&nonce)
            .await?
            .send(ApprovalResolutionMessage::Decision {
                decision,
                option_id,
            })
            .map_err(|_| AcpError::AgentExited)
    }

    /// Parks an approval as a permission request does, and yields what it was answered with:
    /// the decision and named option, or `None` for a cancel.
    #[cfg(any(test, debug_assertions))]
    pub(crate) async fn test_park_approval(
        &self,
        nonce: Nonce,
    ) -> oneshot::Receiver<Option<(ApprovalDecision, Option<String>)>> {
        let (resolve_tx, resolve_rx) = oneshot::channel();
        self.pending_responders.lock().await.insert(
            nonce,
            pending::PendingResponder {
                resolver: PendingResolver::Approval(resolve_tx),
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
            let _ = answer_tx.send(answer);
        });
        answer_rx
    }

    pub async fn cancel_permission(&self, nonce: Nonce) -> Result<(), AcpError> {
        self.take_approval(&nonce)
            .await?
            .send(ApprovalResolutionMessage::Cancelled)
            .map_err(|_| AcpError::AgentExited)
    }

    /// The answer is validated before the responder is consumed, so an invalid
    /// answer leaves the elicitation pending for resubmission (#2100).
    pub async fn resolve_elicitation(
        &self,
        nonce: Nonce,
        resolution: ElicitationResolution,
    ) -> Result<(), AcpError> {
        let mut map = self.pending_responders.lock().await;
        let PendingResolver::Elicitation { elicitation, .. } =
            &map.get(&nonce).ok_or(AcpError::UnknownNonce)?.resolver
        else {
            return Err(AcpError::UnknownNonce);
        };
        let outcome = resolution.outcome();
        // Rendered for the transcript before `build_response` consumes it (#2209).
        let answers = match &resolution {
            ElicitationResolution::Accept { answers } => summarize_answers(elicitation, answers),
            ElicitationResolution::Open
            | ElicitationResolution::Decline
            | ElicitationResolution::Cancel => Vec::new(),
        };
        let response = build_response(elicitation, resolution)
            .map_err(|e| AcpError::InvalidAnswer(e.to_string()))?;
        let PendingResolver::Elicitation { resolver, .. } = map.remove(&nonce).unwrap().resolver
        else {
            unreachable!("checked above");
        };
        resolver
            .send(ElicitationResolutionMessage {
                response,
                outcome,
                answers,
            })
            .map_err(|_| AcpError::AgentExited)
    }

    /// Best-effort experimental `session/delete` before shutdown, so adapters
    /// can clean up persisted session state (#1404). Never fatal.
    pub async fn delete_session(&self, acp_session_id: String) -> DeleteSessionOutcome {
        let Some(cmd_tx) = self.cmd_tx.as_ref() else {
            return DeleteSessionOutcome::Failed("client not running".into());
        };
        let (tx, rx) = oneshot::channel();
        // The guard covers the send too, so a wedged task cannot stall delete,
        // and outlasts the in-task timeout so the task's classification wins.
        let request = async {
            let cmd = ClientCmd::DeleteSession {
                acp_session_id,
                respond_to: tx,
            };
            if cmd_tx.send(cmd).await.is_err() {
                return DeleteSessionOutcome::Failed("connect task gone".into());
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
    pub async fn reset_session(&self, text: &str) -> Result<ResetSessionOutcome, AcpError> {
        let cmd_tx = self.cmd_tx.as_ref().ok_or(AcpError::NotRunning)?;
        let (tx, rx) = oneshot::channel();
        // Created before queueing so queue time counts against the reset.
        let deadline = tokio::time::Instant::now() + SESSION_RESET_IN_TASK_TIMEOUT;
        let failed = |message: &str| ResetSessionOutcome::Failed {
            message: message.into(),
        };
        let mut handed_off = false;
        let request = async {
            let cmd = ClientCmd::ResetSession {
                text: text.to_string(),
                deadline,
                respond_to: tx,
            };
            if cmd_tx.send(cmd).await.is_err() {
                return failed("connect task gone");
            }
            handed_off = true;
            rx.await.unwrap_or_else(|_| ResetSessionOutcome::Unknown {
                message: "respond channel closed".into(),
            })
        };
        Ok(
            match tokio::time::timeout(SESSION_RESET_TIMEOUT, request).await {
                Ok(result) => result,
                Err(_) => {
                    let message = format!(
                        "agent did not answer session/new within {}s",
                        SESSION_RESET_TIMEOUT.as_secs()
                    );
                    if handed_off {
                        ResetSessionOutcome::Unknown { message }
                    } else {
                        ResetSessionOutcome::Failed { message }
                    }
                }
            },
        )
    }

    pub async fn close_session(&self) -> CloseSessionOutcome {
        let Some(commands) = &self.cmd_tx else {
            return CloseSessionOutcome::Failed("client not running".into());
        };
        let (respond_to, response) = oneshot::channel();
        let request = async {
            if commands
                .send(ClientCmd::CloseSession(respond_to))
                .await
                .is_err()
            {
                return CloseSessionOutcome::Failed("connect task gone".into());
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
        let native = self
            ._prime_runtime
            .as_ref()
            .and_then(|guard| guard.0.as_ref());
        if native.is_some() {
            let _ = self.close_session().await;
        }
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
                let _ = tokio::time::timeout(
                    CONNECTION_SHUTDOWN_GRACE,
                    cmd_tx.send(ClientCmd::Shutdown),
                )
                .await;
            }
            Ok(())
        };
        if let Some(runtime) = native {
            if let Some(child) = &self._child {
                let mut child = child.lock().await;
                if let Some(pid) = child.id() {
                    crate::process::kill_process_tree(pid);
                }
                child.start_kill().ok();
            }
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
    pub async fn next_event(&mut self) -> Option<Event> {
        self.inbound.as_mut()?.recv().await
    }

    pub fn take_inbound(&mut self) -> Option<mpsc::Receiver<Event>> {
        self.inbound.take()
    }
}

#[cfg(test)]
mod shutdown_tests {
    use super::*;

    #[tokio::test]
    async fn a_reset_handoff_without_a_reply_has_unknown_outcome() {
        let (client, _) = AcpClient::fake_with_consumer(AcpSessionId("reset".into()), |cmd| {
            assert!(matches!(cmd, ClientCmd::ResetSession { .. }));
        });
        assert!(matches!(
            client.reset_session("/clear").await.unwrap(),
            ResetSessionOutcome::Unknown { .. }
        ));
        let disconnected = AcpClient::fake_for_test_dead_connection(AcpSessionId("gone".into()));
        assert!(matches!(
            disconnected.reset_session("/clear").await.unwrap(),
            ResetSessionOutcome::Failed { .. }
        ));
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
