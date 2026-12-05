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
mod rate_limit;
mod raw_input;
#[cfg(test)]
mod recovery_tests;
mod reset;
mod resolve_command;
mod runner;
mod session_identity;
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
pub(crate) use connection::CANCEL_ESCALATION_GRACE;
pub(crate) use control::ControlLoss;
pub use delete::DeleteSessionOutcome;
pub use errors::{is_authentication_failure, AcpError, IncompatibleAgentError};
pub use list::{list_native_sessions, ListSessionsError};
pub(crate) use rate_limit::{refine_from_status, Observation, FIVE_HOUR_WINDOW_SECS};
pub use reset::ResetSessionOutcome;
pub use resolve_command::{
    is_bare_command, on_agent_path, resolve_agent_command, ResolvedAgentCommand, Unresolved,
};
pub(crate) use runner::wrap_in_scope;
pub use session_sandbox::{effective_launch_env, SessionSandbox};
pub(crate) use session_sandbox::{known_container_workdir, SandboxLayout};
pub(crate) use spawn::host_environment_denyreason;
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
    ImageContent, McpServer, TextContent,
};
use agent_client_protocol::ByteStreams;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
use tracing::Instrument;

use self::commands::{ClientCmd, ConnectMode, PromptInput};
use self::connection::{run_connection_task, ConnectionParams, ConnectionState, RunnerLink};
use self::control::{connect_runner_control_v5, wait_runner_registration, ShutdownControlOnDrop};
use self::delete::ACP_SESSION_DELETE_TIMEOUT;
use self::handshake::wait_for_handshake;
use self::lifecycle::TerminalClaim;
use self::pending::{
    ApprovalResolutionMessage, ElicitationResolutionMessage, PendingResolver, PendingResponders,
};
use self::reset::{SESSION_RESET_IN_TASK_TIMEOUT, SESSION_RESET_TIMEOUT};
use self::runner::spawn_runner_detached;
#[cfg(debug_assertions)]
use self::runner::take_injected_fresh_handshake_failure;
use self::spawn::spawn_subprocess;
const CONNECTION_SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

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
    connection_state: Arc<ConnectionState>,
    /// Kills an in-proc agent when the client drops.
    _child: Option<Arc<Mutex<tokio::process::Child>>>,
    /// The detached runner this client launched, which its lease owns.
    runner_pid: Option<u32>,
    connected_runner: Option<crate::acp::runner_lifecycle::RunnerIdentity>,
    pub(crate) native_store: Option<crate::session::ExecutionBinding>,
    connection_shutdown: tokio_util::sync::CancellationToken,
    connection_task: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    _prime_runtime: Option<crate::process::prime::PrimeCleanupGuard>,
    control_loss: Option<control::ControlLossHandle>,
    reattach: Option<Box<ReattachSpec>>,
    turns: Arc<TurnTracker>,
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
    rate_limit_rejections: Arc<std::sync::Mutex<HashMap<String, i64>>>,
    publication: Arc<tokio::sync::Mutex<()>>,
    turns: Arc<TurnTracker>,
    /// Holding its write lock stalls every cancel send.
    #[cfg(test)]
    cancel_send_gate: Arc<tokio::sync::RwLock<()>>,
    #[cfg(test)]
    terminal_settle_gate: Arc<tokio::sync::RwLock<()>>,
}

impl SessionState {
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
            publication: Arc::default(),
            turns: Arc::default(),
            #[cfg(test)]
            cancel_send_gate: Arc::default(),
            #[cfg(test)]
            terminal_settle_gate: Arc::default(),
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

#[cfg(test)]
pub(crate) static OWNED_REGISTRATION_GATE: std::sync::Mutex<
    Option<(
        oneshot::Sender<crate::acp::runner_lifecycle::RunnerIdentity>,
        oneshot::Receiver<()>,
    )>,
> = std::sync::Mutex::new(None);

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
    source_profile: Option<String>,
    default_effort: Option<String>,
    default_model_config: std::collections::BTreeMap<String, String>,
    default_mode: Option<String>,
    default_model: Option<String>,
    mcp_servers: Vec<McpServer>,
    claude_home: Option<PathBuf>,
    cancellation: tokio_util::sync::CancellationToken,
    state: Arc<SessionState>,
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
        let connection_state = runner
            .as_ref()
            .map(|runner| runner.control.connection_state.clone())
            .unwrap_or_else(|| Arc::new(ConnectionState::default()));
        let label = self.session_id.0.clone();
        let connected_runner = runner.as_ref().map(|runner| runner.control.peer_identity());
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
            ready_tx,
            profile: self.profile,
            expected_agent: ExpectedAgent::from_command(&self.install_binary),
            proxy: self.proxy,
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
        };
        let span = tracing::info_span!("acp_session", session = %label);
        let task = tokio::spawn(run_connection_task(transport, params).instrument(span));
        let client = AcpClient {
            session_id: self.session_id,
            inbound: Some(event_rx),
            cmd_tx: Some(cmd_tx),
            pending_responders,
            connection_state,
            _child: child,
            runner_pid: None,
            connected_runner,
            native_store: None,
            connection_shutdown: shutdown,
            connection_task: std::sync::Mutex::new(Some(task)),
            _prime_runtime: None,
            control_loss: None,
            reattach: None,
            turns: self.state.turns.clone(),
        };
        (client, ready_rx)
    }
}

/// The original connection phase, with no strong lifecycle lease.
pub(crate) struct PendingRunnerConnection {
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

    pub(crate) async fn advance(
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
                    let connect = connect_runner_control_v5(&control_path, label.clone(),
                        terminal_claim.clone(), prompt_in_flight.clone(), self.owner);
                    match deadline {
                        Some(end) => tokio::time::timeout_at(end, connect).await
                            .map_err(|_| if owned { AcpError::RegistryBusy } else { AcpError::AttachTimedOut })?,
                        None => connect.await,
                    }
                } => result,
            }?;
            self.runner_exit = None;
            let (control, transport) = connected;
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
            if self.newborn {
                client.runner_pid = Some(self.owner.pid);
                client.native_store = self.native_store.take();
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

    pub(crate) fn attest_owner(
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

    pub(crate) fn take_client(&mut self) -> AcpClient {
        self.client.take().expect("completed original connection")
    }

    pub(crate) fn take_retiring_client(&mut self) -> Option<AcpClient> {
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
        cmd_tx: Option<mpsc::Sender<ClientCmd>>,
    ) -> (Self, mpsc::Sender<Event>) {
        let (event_tx, event_rx) = mpsc::channel(64);
        let client = Self {
            session_id,
            inbound: Some(event_rx),
            cmd_tx,
            pending_responders: Arc::new(Mutex::new(HashMap::new())),
            connection_state: Arc::new(ConnectionState::default()),
            _child: None,
            runner_pid: None,
            connected_runner: None,
            native_store: None,
            connection_shutdown: tokio_util::sync::CancellationToken::new(),
            connection_task: std::sync::Mutex::new(None),
            _prime_runtime: None,
            control_loss: None,
            reattach: None,
            turns: Arc::default(),
        };
        (client, event_tx)
    }

    /// A client whose command consumer runs `handle` on every command.
    #[cfg(test)]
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

    #[cfg(test)]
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

    /// Attached and stdio clients have none.
    pub fn runner_pid(&self) -> Option<u32> {
        self.runner_pid
    }

    #[cfg(test)]
    pub fn with_runner_pid(mut self, pid: u32) -> Self {
        self.runner_pid = Some(pid);
        self
    }

    /// A client that spawns nothing, for structured view state tests.
    pub fn fake_for_test(session_id: AcpSessionId) -> (Self, mpsc::Sender<Event>) {
        Self::fake(session_id, None)
    }

    /// Model the SDK task's ownership of a fixture's sole event producer.
    /// Shutdown joins this task; queued events remain available to the drainer.
    #[cfg(test)]
    pub(crate) fn with_test_owned_event_producer(mut self, producer: mpsc::Sender<Event>) -> Self {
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

    #[cfg(test)]
    pub(crate) fn test_observe_native_ready(&self) {
        self.connection_state.established();
        self.connection_state.record_usable();
    }

    #[cfg(test)]
    pub(crate) fn test_observe_native_loss(&self) {
        self.connection_state.observe(
            crate::acp::state::AcpConnectionSource::Native,
            crate::acp::state::AcpConnectionCause::StdoutEof,
        );
    }

    /// Every command fails with `AgentExited`, as between a connection task
    /// ending and its respawn (#3401).
    #[cfg(test)]
    pub fn fake_for_test_dead_connection(session_id: AcpSessionId) -> Self {
        let (cmd_tx, _) = mpsc::channel::<ClientCmd>(16);
        Self::fake(session_id, Some(cmd_tx)).0
    }

    /// Every named cancel fails its runner write.
    #[cfg(test)]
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
    #[cfg(test)]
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

    /// Records command names in order, answering resets with `"fresh-id"` and
    /// deletes as unsupported (#2979).
    #[cfg(test)]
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
    #[cfg(test)]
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
                ClientCmd::SetMode(_) => "set_mode",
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

    /// Fails every driven reset with `message`.
    #[cfg(test)]
    pub fn fake_for_test_reset_failure(
        session_id: AcpSessionId,
        message: impl Into<String>,
    ) -> (Self, mpsc::Sender<Event>) {
        let message = message.into();
        Self::fake_with_consumer(session_id, move |cmd| match cmd {
            ClientCmd::ResetSession { respond_to, .. } => {
                let _ = respond_to.send(ResetSessionOutcome::Failed {
                    message: message.clone(),
                });
            }
            ClientCmd::DeleteSession { respond_to, .. } => {
                let _ = respond_to.send(DeleteSessionOutcome::UnsupportedMethod);
            }
            _ => {}
        })
    }

    #[cfg(test)]
    pub(crate) async fn spawn_with_test_runner(
        config: SpawnConfig,
        session_id: AcpSessionId,
        executable: PathBuf,
    ) -> Result<Self, AcpError> {
        runner::TEST_RUNNER_EXECUTABLE
            .scope(executable, Self::spawn(config, session_id))
            .await
    }

    /// Launch an agent: a detached runner when `socket_path` is set, else an
    /// in-proc stdio subprocess (tests).
    pub async fn spawn(config: SpawnConfig, session_id: AcpSessionId) -> Result<Self, AcpError> {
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
        let state = Arc::<SessionState>::default();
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
        let launch = |sandbox, native_store: &Option<crate::session::ExecutionBinding>| Launch {
            mode: ConnectMode::Fresh {
                stored_acp_session_id: config.stored_acp_session_id.clone(),
                seed_history_replay: config.seed_history_replay,
                fork_from: config.fork_from.clone(),
                prior_conversation: config.prior_conversation,
            },
            session_id: session_id.clone(),
            cwd: config.cwd.clone(),
            additional_dirs: config.additional_dirs.clone(),
            sandbox,
            profile: launch_profile(&config.agent_key, config.degraded.is_some()),
            install_binary: config.spec.command.clone(),
            proxy: config.proxy.clone(),
            source_profile: config.source_profile.clone(),
            default_effort: config.default_effort.clone(),
            default_model_config: config.default_model_config.clone(),
            default_mode: config.default_mode.clone(),
            default_model: config.default_model.clone(),
            mcp_servers: config.mcp_servers.clone(),
            claude_home: native_store
                .as_ref()
                .filter(|binding| binding.agent == "claude" && binding.filesystem == "host")
                .and_then(|binding| binding.stores.first())
                .cloned(),
            cancellation: cancellation.clone(),
            state: state.clone(),
        };

        if let Some(socket_path) = config.socket_path.clone() {
            if let Some(record) = crate::process::worker_registry::control_admission(&session_id.0)
                .map_err(|refusal| AcpError::RetainedRuntimeUnavailable(Box::new(refusal)))?
                .filter(crate::process::worker_registry::retained_process_may_be_alive)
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
            let (runner_identity, native_store, runner_exit) =
                spawn_runner_detached(&config, &socket_path, session_id.0.clone(), runner_sandbox)
                    .await?;
            #[cfg(test)]
            let gate = { OWNED_REGISTRATION_GATE.lock().unwrap().take() };
            #[cfg(test)]
            if let Some((entered, release)) = gate {
                let _ = entered.send(runner_identity);
                let _ = release.await;
            }
            let launch = launch(sandbox, &native_store);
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
                state: launch.state.clone(),
            };
            let mut pending = PendingRunnerConnection::new(
                socket_path,
                launch,
                runner_identity,
                native_store,
                Some(runner_exit),
            )?;
            pending.reattach = Some(Box::new(reattach));
            if let Err(error) = pending.advance(None).await {
                if matches!(
                    &error,
                    AcpError::RegistryBusy | AcpError::RetainedRuntimeUnavailable(_)
                ) {
                    if let Some(lease) = config.launch_lease.as_ref() {
                        lease.retirement().defer_registration(pending);
                        return Err(error);
                    }
                }
                if let Some(client) = pending.client.as_ref() {
                    let _ = client.shutdown().await;
                }
                return Err(error);
            }
            return Ok(pending.take_client());
        }

        let (mut child, native_store, prime_runtime) = spawn_subprocess(&config)?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| AcpError::Spawn("no stdin handle".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| AcpError::Spawn("no stdout handle".into()))?;
        let child = Arc::new(Mutex::new(child));
        let launch = launch(sandbox, &native_store);
        let (label, install_binary) = (launch.session_id.0.clone(), launch.install_binary.clone());
        let (read_half, write_half) = tokio::io::split(batch::wrap(stdout, stdin));
        let transport = ByteStreams::new(write_half.compat_write(), read_half.compat());
        let events = mpsc::channel(64);
        let (mut client, ready_rx) = launch.start(events, transport, Some(child.clone()), None);
        client._prime_runtime = prime_runtime.map(|mut guard| {
            guard.1 = Some(child.clone());
            guard
        });
        if let Err(error) =
            wait_for_handshake(&label, ready_rx, Some(&child), &install_binary, None).await
        {
            if !matches!(&error, AcpError::ConnectionUnavailable(_))
                && (client.connection_unavailable().is_none()
                    || client.connection_state.driver_finished())
            {
                let _ = client.shutdown().await;
                return Err(error);
            }
        }
        client.native_store = native_store;
        Ok(client)
    }

    /// Dial a runner's control socket, which carries the whole transport
    /// (#2977). The runner owns the agent, so dropping this client leaves the
    /// worker running.
    async fn connect_via_socket(
        socket_path: PathBuf,
        launch: Launch,
        deadline: Option<tokio::time::Instant>,
        expected_owner: crate::acp::runner_lifecycle::RunnerIdentity,
        runner_exit: Option<RunnerExit>,
    ) -> Result<Self, AcpError> {
        let mut pending =
            PendingRunnerConnection::new(socket_path, launch, expected_owner, None, runner_exit)?;
        if let Err(error) = pending.advance(deadline).await {
            if let Some(client) = pending.client.as_ref() {
                let _ = client.shutdown().await;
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
    #[allow(clippy::too_many_arguments)]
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
        proxy: Option<ProxySpec>,
        degraded: bool,
    ) -> Result<Self, AcpError> {
        let expected_owner = match launch_lease
            .as_ref()
            .and_then(|lease| lease.spawned_runner())
        {
            Some(identity) => identity,
            None => {
                use crate::process::worker_registry::{
                    registry_lock_until, ControlAdmissionRefusal, RegistryBusy,
                };

                // The previous attachment can still be publishing its detach.
                let admission_by = deadline.unwrap_or_else(|| {
                    tokio::time::Instant::now() + runner::runner_socket_deadline()
                });
                let registry = registry_lock_until(&session_id.0, admission_by)
                    .await
                    .map_err(|error| {
                        if error.is::<RegistryBusy>() {
                            AcpError::RegistryBusy
                        } else {
                            AcpError::RetainedRuntimeUnavailable(Box::new(
                                ControlAdmissionRefusal::unconfirmed(None),
                            ))
                        }
                    })?;
                let record = registry
                    .control_admission()
                    .map_err(|refusal| AcpError::RetainedRuntimeUnavailable(Box::new(refusal)))?
                    .ok_or_else(|| {
                        AcpError::RetainedRuntimeUnavailable(Box::new(
                            ControlAdmissionRefusal::unconfirmed(None),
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
            state: Arc::default(),
        };
        let mode = ConnectMode::Resume {
            acp_session_id: stored_acp_session_id,
            in_flight_turn,
            unsuccessful_main,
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
        let install_binary = crate::acp::AgentRegistry::with_defaults()
            .get(&spec.agent_key)
            .map(|agent| agent.command.clone())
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
        };
        let mut client = Self::connect_via_socket(
            spec.socket_path.clone(),
            launch,
            deadline,
            spec.expected_owner,
            None,
        )
        .await?;
        client.reattach = Some(Box::new(spec));
        Ok(client)
    }

    pub fn connection_unavailable(&self) -> Option<crate::acp::state::AcpConnectionUnavailability> {
        self.connection_state.loss()
    }

    pub(crate) fn connection_ready(&self) -> bool {
        self.connection_state.ready()
    }

    pub(crate) fn initial_prompt_intent_available(&self) -> bool {
        self.connection_state.initial_prompt_intent_available()
    }

    pub(crate) fn connected_runner(&self) -> Option<crate::acp::runner_lifecycle::RunnerIdentity> {
        self.connected_runner
    }

    pub(crate) fn seal_original_fork_rejection(
        &self,
    ) -> Option<Arc<crate::acp::state::NativeForkRejection>> {
        self.connection_state
            .fork_response
            .lock()
            .expect("fork response custody")
            .seal()
    }

    pub(crate) fn ensure_available(&self) -> Result<(), AcpError> {
        self.connection_state.admit(|| ())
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

    #[cfg(test)]
    pub(crate) fn test_terminal_settle_gate(&self) -> Arc<tokio::sync::RwLock<()>> {
        Arc::clone(&self.reattach.as_ref().unwrap().state.terminal_settle_gate)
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
        )
        .await?;
        client.runner_pid = self.runner_pid;
        client.native_store = self.native_store.clone();
        Ok(client)
    }

    async fn send_cmd(&self, cmd: ClientCmd) -> Result<(), AcpError> {
        self.ensure_available()?;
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
        self.connection_state.admit(|| {
            permit.send(cmd);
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

    /// Sends `text` to the agent while a refusal hands back `original`, so
    /// text added to the prompt never reaches the transcript or Retry.
    pub async fn send_prompt_as(
        &self,
        text: &str,
        original: &str,
        attachments: &[AttachmentBlob],
    ) -> Result<(), AcpError> {
        self.ensure_available()?;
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
                    let blob = BlobResourceContents::new(data, uri).mime_type(mime);
                    ContentBlock::Resource(EmbeddedResource::new(
                        EmbeddedResourceResource::BlobResourceContents(blob),
                    ))
                }
            });
        }
        self.send_cmd(ClientCmd::Prompt(PromptInput {
            blocks,
            attachments: attachments.iter().map(AttachmentBlob::to_ref).collect(),
            original: (original != text).then(|| original.to_string()),
        }))
        .await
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
        self.send_cmd(ClientCmd::ForceStop).await
    }

    /// Config-option mode wins over legacy `session/set_mode` when both exist.
    pub async fn set_mode(&self, mode_id: &str) -> Result<(), AcpError> {
        self.send_cmd(ClientCmd::SetMode(mode_id.to_string())).await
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
        self.ensure_available()?;
        let PendingResolver::Approval(_) = &map.get(nonce).ok_or(AcpError::UnknownNonce)?.resolver
        else {
            return Err(AcpError::UnknownNonce);
        };
        let PendingResolver::Approval(resolver) = map.remove(nonce).unwrap().resolver else {
            unreachable!("checked above");
        };
        Ok(resolver)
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
    #[cfg(test)]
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
        self.ensure_available()?;
        let PendingResolver::Elicitation { elicitation, .. } =
            &map.get(&nonce).ok_or(AcpError::UnknownNonce)?.resolver
        else {
            return Err(AcpError::UnknownNonce);
        };
        let outcome = resolution.outcome();
        // Rendered for the transcript before `build_response` consumes it (#2209).
        let answers = match &resolution {
            ElicitationResolution::Accept { answers } => summarize_answers(elicitation, answers),
            ElicitationResolution::Decline | ElicitationResolution::Cancel => Vec::new(),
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
            if let Err(error) = self.send_cmd(cmd).await {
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
    pub async fn reset_session(&self, text: &str) -> Result<ResetSessionOutcome, AcpError> {
        self.ensure_available()?;
        let (tx, rx) = oneshot::channel();
        // Created before queueing so queue time counts against the reset.
        let deadline = tokio::time::Instant::now() + SESSION_RESET_IN_TASK_TIMEOUT;
        let failed = |message: &str| ResetSessionOutcome::Failed {
            message: message.into(),
        };
        let request = async {
            let cmd = ClientCmd::ResetSession {
                text: text.to_string(),
                deadline,
                respond_to: tx,
            };
            self.send_cmd(cmd).await?;
            Ok(rx
                .await
                .unwrap_or_else(|_| failed("respond channel closed")))
        };
        match tokio::time::timeout(SESSION_RESET_TIMEOUT, request).await {
            Ok(result) => result,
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
            if let Err(error) = self.send_cmd(ClientCmd::CloseSession(respond_to)).await {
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
        let native = self
            ._prime_runtime
            .as_ref()
            .and_then(|guard| guard.0.as_ref());
        if native.is_some() {
            let _ = self.close_session().await;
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

    struct OnDrop(Option<oneshot::Sender<()>>);
    impl Drop for OnDrop {
        fn drop(&mut self) {
            if let Some(tx) = self.0.take() {
                let _ = tx.send(());
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_bounds_a_full_event_queue_and_abort_on_waiter_drop() {
        for cancel_waiter in [false, true] {
            let (client, events) = AcpClient::fake(AcpSessionId("blocked".into()), None);
            for _ in 0..64 {
                events
                    .send(Event::Stopped {
                        reason: "filled".into(),
                    })
                    .await
                    .unwrap();
            }
            let (entered, blocked) = oneshot::channel();
            let (dropped, observed_drop) = oneshot::channel();
            let task = tokio::spawn(async move {
                let _drop = OnDrop(Some(dropped));
                entered.send(()).unwrap();
                events
                    .send(Event::Stopped {
                        reason: "blocked".into(),
                    })
                    .await
                    .unwrap();
            });
            *client.connection_task.lock().unwrap() = Some(task);
            blocked.await.unwrap();
            let mut shutdown = Box::pin(client.shutdown());
            assert!(futures_util::poll!(&mut shutdown).is_pending());
            if cancel_waiter {
                drop(shutdown);
            } else {
                tokio::time::advance(CONNECTION_SHUTDOWN_GRACE).await;
                assert!(shutdown.await.is_err());
            }
            observed_drop.await.unwrap();
        }
    }
}

#[cfg(all(test, unix))]
mod fs_roots_tests {
    use super::*;

    #[tokio::test]
    async fn spawn_rejects_a_missing_additional_dir() {
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("gone");
        let mut config = test_helpers::env_test_spawn_config(temp.path().to_path_buf());
        config.additional_dirs = vec![missing.clone()];
        match AcpClient::spawn(config, AcpSessionId("s".into())).await {
            Err(AcpError::ProjectPathMissing { path }) => assert_eq!(path, missing),
            other => panic!("expected ProjectPathMissing, got {:?}", other.err()),
        }
    }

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
    use std::time::Duration;

    #[tokio::test]
    async fn runner_exited_reports_status_only_once_a_watch_sends_one() {
        let (tx, mut rx) = tokio::sync::watch::channel(None);
        let mut exited = Box::pin(runner_exited(Some(&mut rx)));
        assert!(futures_util::poll!(&mut exited).is_pending());
        tx.send(Some("exit status: 3".into())).unwrap();
        assert_eq!(exited.await, "exit status: 3");

        let (tx, mut rx) = tokio::sync::watch::channel(None);
        drop(tx);
        assert!(futures_util::poll!(Box::pin(runner_exited(Some(&mut rx)))).is_pending());
        assert!(futures_util::poll!(Box::pin(runner_exited(None))).is_pending());
    }

    #[tokio::test]
    async fn connect_fails_fast_with_exit_status_when_runner_dies_before_its_socket() {
        let temp = tempfile::tempdir().unwrap();
        let launch = Launch {
            session_id: AcpSessionId("early-exit".into()),
            mode: ConnectMode::Fresh {
                stored_acp_session_id: None,
                seed_history_replay: false,
                fork_from: None,
                prior_conversation: false,
            },
            cwd: temp.path().to_path_buf(),
            additional_dirs: Vec::new(),
            sandbox: None,
            profile: launch_profile("claude-code", false),
            install_binary: String::new(),
            proxy: None,
            source_profile: None,
            default_effort: None,
            default_model_config: Default::default(),
            default_mode: None,
            default_model: None,
            mcp_servers: Vec::new(),
            claude_home: None,
            cancellation: tokio_util::sync::CancellationToken::new(),
            state: Arc::new(SessionState::default()),
        };
        let (tx, rx) = tokio::sync::watch::channel(None);
        tx.send(Some("exit status: 101".into())).unwrap();

        let result = tokio::time::timeout(
            Duration::from_secs(5),
            AcpClient::connect_via_socket(
                temp.path().join("runner.sock"),
                launch,
                None,
                crate::acp::runner_lifecycle::RunnerIdentity::unattested(std::process::id(), 1),
                Some(rx),
            ),
        )
        .await
        .expect("must not wait for the control socket deadline");

        let Err(AcpError::Spawn(message)) = result else {
            panic!("expected a spawn error");
        };
        assert!(
            message.contains("runner exited before attaching"),
            "{message}"
        );
        assert!(message.contains("exit status: 101"), "{message}");
    }
}
