//! The long-lived connection task: initialize once, establish one session,
//! then pump commands into ACP requests until shutdown.
//!
//! [`notifications::Shared`] is the turn state the notification handler and
//! the command loop both touch; [`establish`] runs the handshake;
//! [`command_loop::Session`] owns the established session, running each
//! prompt through [`prompt`].

mod command_loop;
mod establish;
mod notifications;
mod prompt;
mod subagents;
#[cfg(test)]
mod tests;

use crate::acp::agent_compat::ExpectedAgent;
use crate::acp::agent_profiles::AgentProfile;
use crate::acp::elicitations::ElicitationRequest;
use crate::acp::state::{Event, IntegrationLostReason, StartupCause};
use agent_client_protocol::v1::schema::{
    CreateElicitationResponse, CreateTerminalRequest, CreateTerminalResponse, ElicitationAction,
    ElicitationScope, KillTerminalRequest, KillTerminalResponse, McpServer, ReadTextFileRequest,
    ReadTextFileResponse, ReleaseTerminalRequest, ReleaseTerminalResponse,
    RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse, SessionId,
    TerminalOutputRequest, TerminalOutputResponse, WaitForTerminalExitRequest,
    WaitForTerminalExitResponse, WriteTextFileRequest, WriteTextFileResponse,
};
use agent_client_protocol::v1::{ConnectionTo, Responder};
use agent_client_protocol::{Agent, ByteStreams, Client};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, Mutex};
use tracing::{error, info, warn};

use super::commands::{ClientCmd, ConnectMode};
use super::control::DaemonControlClient;
use super::errors::{acp_internal_error, AcpError};
use super::fs_handlers::{handle_read_text_file, handle_write_text_file};
use super::pending::PendingResponders;
use super::permission_handlers::{handle_elicitation_request, handle_permission_request};
use super::pre_assignment::{CarriedPrompts, PreAssignment};
use super::rate_limit::{captured_rate_limit_reset, classify_rate_limit_error};
use super::session_identity::{RequestPolicy, SessionIngress, SessionIngressNotification};
use super::spawn::ProxySpec;
use super::terminal_handlers::{
    handle_create_terminal, handle_kill_terminal, handle_release_terminal, handle_terminal_output,
    handle_wait_for_terminal_exit,
};
use super::{SessionResources, SessionState};
use notifications::Shared;

/// After a cancel, declare the adapter unresponsive if no prompt response
/// arrives. A transport-wedge defense even for adapters that cancel promptly.
pub const CANCEL_ESCALATION_GRACE: Duration = Duration::from_secs(10);

/// A detached runner's control channel, which owns the ACP handshake and the
/// turn; everything else is relayed through the crate transport.
/// Taken once, by whichever of the handshake or the failure path answers first.
pub(super) type ReadyTx = Mutex<Option<oneshot::Sender<Result<(), AcpError>>>>;

pub(super) struct RunnerLink {
    pub(super) control: Arc<DaemonControlClient>,
    pub(super) prompt_in_flight: Arc<AtomicBool>,
}

pub(super) struct ConnectionParams {
    pub(super) event_tx: mpsc::Sender<Event>,
    pub(super) cmd_rx: mpsc::Receiver<ClientCmd>,
    /// Killed when the task ends. `None` for a runner, which owns its agent
    /// and outlives this connection.
    pub child: Option<Arc<Mutex<tokio::process::Child>>>,
    pub(super) pending_responders: PendingResponders,
    pub(super) resources: SessionResources,
    pub(super) mode: ConnectMode,
    pub(super) ready_tx: oneshot::Sender<Result<(), AcpError>>,
    pub(super) profile: &'static AgentProfile,
    pub(super) expected_agent: ExpectedAgent,
    pub(super) proxy: Option<ProxySpec>,
    pub(super) adapter_compat: Option<crate::acp::agent_compat::DeclaredCompat>,
    pub(super) source_profile: Option<String>,
    pub(super) default_effort: Option<String>,
    pub(super) default_model_config: std::collections::BTreeMap<String, String>,
    pub(super) default_mode: Option<String>,
    pub(super) default_model: Option<String>,
    pub(super) mcp_servers: Vec<McpServer>,
    pub(super) claude_home: Option<PathBuf>,
    pub(super) runner: Option<RunnerLink>,
    pub(super) state: Arc<SessionState>,
    pub(super) cancellation: tokio_util::sync::CancellationToken,
    pub(super) shutdown: tokio_util::sync::CancellationToken,
    pub(super) pre_assignment: Arc<PreAssignment>,
    pub(super) carried_prompts: CarriedPrompts,
}

#[cfg(test)]
pub(super) struct PromptTestSession {
    session: Option<command_loop::Session>,
    commands: mpsc::Sender<ClientCmd>,
    shutdown: tokio_util::sync::CancellationToken,
    sdk: tokio::task::JoinHandle<()>,
    _agent: tokio::io::DuplexStream,
    _cwd: tempfile::TempDir,
}

#[cfg(test)]
impl PromptTestSession {
    pub(super) async fn new(
        control: Arc<DaemonControlClient>,
        state: Arc<SessionState>,
        in_flight: Arc<AtomicBool>,
        event_tx: mpsc::Sender<Event>,
    ) -> Self {
        use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

        let (daemon, agent) = tokio::io::duplex(64 * 1024);
        let (read, write) = tokio::io::split(daemon);
        let (connection_tx, connection_rx) = oneshot::channel();
        let shutdown = tokio_util::sync::CancellationToken::new();
        let sdk_shutdown = shutdown.clone();
        let sdk = tokio::spawn(async move {
            Client
                .v1()
                .name("prompt-consumer-test")
                .connect_with(
                    ByteStreams::new(write.compat_write(), read.compat()),
                    move |connection: ConnectionTo<Agent>| async move {
                        assert!(connection_tx.send(connection).is_ok());
                        sdk_shutdown.cancelled().await;
                        Ok(())
                    },
                )
                .await
                .expect("test SDK connection completes");
        });
        let connection = connection_rx.await.expect("SDK supplies connection");
        let cwd = tempfile::tempdir().unwrap();
        let id = SessionId::from("sid-adopted");
        let ingress = control.ingress.clone();
        {
            let _fence = ingress.fence.write().await;
            assert!(ingress.finish(Some(id.clone())).unwrap().is_empty());
        }
        let (lifecycle_tx, lifecycle_rx) = mpsc::channel(128);
        let (commands, cmd_rx) = mpsc::channel(8);
        let shared = Arc::new(Shared::new(
            event_tx,
            "prompt".into(),
            &crate::acp::agent_profiles::GEMINI,
            lifecycle_tx,
            state,
            in_flight,
            None,
            ingress,
            None,
            Arc::new(PreAssignment::new(true)),
        ));
        shared.adopted_turn_active.store(true, Ordering::Relaxed);
        Self {
            session: Some(command_loop::Session {
                connection,
                shared,
                control: Some(control),
                acp_session_id: id,
                session_from_storage: false,
                channels: super::config_options::SessionChannels::default(),
                steering_capable: false,
                close_capable: false,
                source_profile: None,
                default_effort: None,
                default_model_config: Default::default(),
                default_mode: None,
                default_model: None,
                agent_cwd: cwd.path().to_path_buf(),
                mcp_servers: Vec::new(),
                cmd_rx,
                lifecycle_rx,
                pending_prompts: std::collections::VecDeque::new(),
                carried_prompts: CarriedPrompts::default(),
            }),
            commands,
            shutdown,
            sdk,
            _agent: agent,
            _cwd: cwd,
        }
    }

    pub(super) fn drop_kept_captures(&self) {
        self.session.as_ref().unwrap().shared.drop_kept_captures();
    }

    pub(super) fn commands(&self) -> mpsc::Sender<ClientCmd> {
        self.commands.clone()
    }

    pub(super) fn queue(&self, outcome: crate::acp::control_protocol::PromptOutcome) {
        self.session
            .as_ref()
            .unwrap()
            .shared
            .adopted_completion_tx
            .send_replace(Some(
                crate::acp::acp_client::control::RunnerPromptCompletion {
                    request_id: 0,
                    outcome,
                },
            ));
    }

    pub(super) async fn finish(
        &self,
        outcome: crate::acp::acp_client::control::RunnerPromptCompletion,
    ) -> bool {
        self.session
            .as_ref()
            .unwrap()
            .finish_adopted_turn(outcome)
            .await
            .expect("adopted turn ends without a missing login")
    }

    pub(super) async fn remote_message(&self, notification: serde_json::Value) {
        let shared = &self.session.as_ref().unwrap().shared;
        let (notification, _identity) = shared
            .ingress
            .notification(serde_json::from_value(notification).unwrap(), None)
            .await
            .unwrap()
            .unwrap();
        shared.handle_notification(notification, true).await;
    }

    pub(super) async fn run(mut self) -> agent_client_protocol::Result<()> {
        self.session.take().unwrap().run().await
    }
}

#[cfg(test)]
impl Drop for PromptTestSession {
    fn drop(&mut self) {
        self.shutdown.cancel();
        self.sdk.abort();
    }
}

/// Handlers compute an answer without knowing whether the request arrived over
/// direct stdio or the runner's control relay.
fn reply<T: agent_client_protocol::JsonRpcResponse>(
    responder: Responder<T>,
    outcome: Result<T, agent_client_protocol::Error>,
) -> agent_client_protocol::Result<()> {
    match outcome {
        Ok(value) => responder.respond(value),
        Err(e) => responder.respond_with_error(e),
    }
}

/// Register request handlers that each answer from a `SessionResources` clone.
/// The builder is typestate, so each registration shadows the last.
macro_rules! resource_requests {
    ($builder:expr, $resources:expr, $ingress:expr, $(($req:ty, $resp:ty, $handler:path)),+ $(,)?) => {{
        let builder = $builder;
        $(
            let builder = {
                let res = $resources.clone();
                let ingress = $ingress.clone();
                builder.on_receive_request(
                    move |request: $req, responder: Responder<$resp>, _conn: ConnectionTo<Agent>| {
                        let (res, ingress) = (res.clone(), ingress.clone());
                        async move {
                            // A foreign session's callback performs no effect.
                            let _guard = match ingress.request(&request.session_id, RequestPolicy::ParentOnly).await {
                                Ok(guard) => guard,
                                Err(error) => return reply(responder, Err(error)),
                            };
                            reply(responder, $handler(request, res).await)
                        }
                    },
                    agent_client_protocol::on_receive_request!(),
                )
            };
        )+
        builder
    }};
}

pub(super) async fn run_connection_task<W, R>(
    transport: ByteStreams<W, R>,
    params: ConnectionParams,
) where
    W: futures_util::AsyncWrite + Send + 'static,
    R: futures_util::AsyncRead + Send + 'static,
{
    let ConnectionParams {
        event_tx,
        cmd_rx,
        child,
        pending_responders,
        resources,
        mode,
        ready_tx,
        profile,
        expected_agent,
        proxy,
        adapter_compat,
        source_profile,
        default_effort,
        default_model_config,
        default_mode,
        default_model,
        mcp_servers,
        claude_home,
        runner,
        state,
        cancellation,
        shutdown,
        pre_assignment,
        carried_prompts,
    } = params;
    let label = resources.label.clone();
    let (lifecycle_tx, lifecycle_rx) = mpsc::channel(128);
    let (control, prompt_in_flight) = match runner {
        Some(r) => (Some(r.control), r.prompt_in_flight),
        None => (None, Arc::new(AtomicBool::new(false))),
    };
    let _control_shutdown = super::control::ShutdownControlOnDrop(control.clone());
    // A runner owns identity across daemons, so its ingress is the one that
    // already holds the adopted session.
    let ingress = control
        .as_ref()
        .map(|control| control.ingress.clone())
        .unwrap_or_else(|| {
            let initial = match &mode {
                ConnectMode::Resume { acp_session_id, .. } => {
                    Some(SessionId::from(acp_session_id.clone()))
                }
                ConnectMode::Fresh { .. } => None,
            };
            Arc::new(SessionIngress::new(initial))
        });
    if control.is_some() && matches!(&mode, ConnectMode::Resume { .. }) {
        ingress.begin();
    }
    let shared = Arc::new(Shared::new(
        event_tx.clone(),
        label.clone(),
        profile,
        lifecycle_tx,
        state,
        prompt_in_flight,
        resources.sandbox.as_ref(),
        ingress.clone(),
        claude_home,
        pre_assignment,
    ));
    let ready_tx = Arc::new(Mutex::new(Some(ready_tx)));

    let builder = Client
        .v1()
        .name("aoe-acp")
        .on_close({
            let (control, shared) = (control.clone(), shared.clone());
            let shared = shared.clone();
            move |_connection| async move {
                shared.transport_closed.store(true, Ordering::Relaxed);
                if let Some(control) = &control {
                    control.shutdown();
                }
                // EOF already failed pending SDK requests. Let the local owner
                // consume an earlier response and enqueue its terminal before
                // this fatal close cancels the foreground.
                let settled = shared.local_prompt_settled.notified();
                tokio::pin!(settled);
                settled.as_mut().enable();
                let pending = if control.is_some() {
                    shared.runner_completion_pending.load(Ordering::Acquire)
                } else {
                    shared.prompt_epoch.load(Ordering::Acquire) != 0
                        && shared.prompt_in_flight.load(Ordering::Acquire)
                };
                if pending {
                    #[cfg(test)]
                    shared.transport_settlement_waiting.notify_one();
                    settled.await;
                }
                Err(acp_internal_error("agent transport closed".into()))
            }
        })
        .on_receive_notification(
            {
                let shared = shared.clone();
                let control = control.clone();
                // Only the relay tags updates with their original frame size.
                let control_notifications = control.is_some();
                move |notification: SessionIngressNotification, _cx| {
                    let (shared, control) = (shared.clone(), control.clone());
                    async move {
                        let params = match notification {
                            SessionIngressNotification::Replayed(marker) => {
                                if let Some(control) = control.as_ref() {
                                    control.mark_session_replayed(marker);
                                }
                                return Ok(());
                            }
                            SessionIngressNotification::PromptStarted(candidate) => {
                                if control.is_some() {
                                    *shared
                                        .prompt_candidate
                                        .lock()
                                        .expect("prompt candidate mutex poisoned") =
                                        Some(candidate.clone());
                                    shared
                                        .emit(Event::ProviderPromptStarted { candidate })
                                        .await;
                                }
                                return Ok(());
                            }
                            SessionIngressNotification::PromptCompleted(marker) => {
                                if let Some(control) = control.as_ref() {
                                    if let Some(request_id) =
                                        control.ordered_prompt_completion_request_id()
                                    {
                                        shared
                                            .emit(Event::ProviderPromptCompleted { request_id })
                                            .await;
                                    }
                                    if let Some(outcome) = control.deliver_prompt_completion(
                                        marker,
                                        |pending| {
                                            shared
                                                .runner_completion_pending
                                                .store(pending, Ordering::Release);
                                            if !pending {
                                                shared.local_prompt_settled.notify_waiters();
                                            }
                                        },
                                        || shared.drop_kept_captures(),
                                    ) {
                                        let matches_candidate = shared
                                            .prompt_candidate
                                            .lock()
                                            .expect("prompt candidate mutex poisoned")
                                            .as_ref()
                                            .is_none_or(|candidate| {
                                                candidate.request_id == outcome.request_id
                                            });
                                        if matches_candidate {
                                            shared
                                                .adopted_completion_tx
                                                .send_replace(Some(outcome));
                                        } else {
                                            // Retained traffic for a different request cannot close the
                                            // exact adopted turn (nor turn its error into a reset).
                                            shared
                                                .runner_completion_pending
                                                .store(false, Ordering::Release);
                                            shared.local_prompt_settled.notify_waiters();
                                        }
                                    }
                                }
                                return Ok(());
                            }
                            // No session id to fence on, and a refused session
                            // still reports the account it was refused for.
                            SessionIngressNotification::AuthStatus(status) => {
                                shared
                                    .emit(Event::AuthStatusUpdated {
                                        status: Some(status),
                                    })
                                    .await;
                                return Ok(());
                            }
                            SessionIngressNotification::AdapterFramesShed(count) => {
                                shared.ingress.skip_adapter_frames(count);
                                shared.settle_discarded().await;
                                return Ok(());
                            }
                            SessionIngressNotification::Update(params) => params,
                        };
                        let (notification, wire_bytes) = SessionIngressNotification::decode_update(
                            params,
                            control_notifications,
                        )?;
                        let admitted = shared
                            .ingress
                            .notification(notification, wire_bytes)
                            .await?;
                        match admitted {
                            Some((admitted, _guard)) => {
                                shared.handle_notification(admitted, true).await;
                            }
                            None => shared.settle_discarded().await,
                        }
                        Ok(())
                    }
                }
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            {
                let shared = shared.clone();
                let pending = pending_responders.clone();
                move |request: RequestPermissionRequest,
                      responder: Responder<RequestPermissionResponse>,
                      conn: ConnectionTo<Agent>| {
                    let (shared, pending) = (shared.clone(), pending.clone());
                    async move {
                        // The wait on the human must not block the dispatch loop.
                        conn.spawn(async move {
                            let guard = match shared
                                .ingress
                                .request(&request.session_id, RequestPolicy::ParentOrChild)
                                .await
                            {
                                Ok(guard) => guard,
                                Err(error) => return reply(responder, Err(error)),
                            };
                            let _parked = shared.ingress.park();
                            let session_id = request.session_id.clone();
                            let outcome = handle_permission_request(
                                request,
                                shared.event_tx.clone(),
                                pending,
                                profile,
                                shared.aoe.handled(),
                                shared.aoe.is_proxied(),
                                &shared.tool_presentations,
                                shared.tool_context_cache.clone(),
                                Some(guard),
                            )
                            .await;
                            // The fence was released across the wait, so a reset
                            // in between must not turn into an approval.
                            let outcome = if shared
                                .ingress
                                .still_admitted(&session_id, RequestPolicy::ParentOrChild)
                            {
                                outcome
                            } else {
                                outcome.map(|_| {
                                    RequestPermissionResponse::new(
                                        RequestPermissionOutcome::Cancelled,
                                    )
                                })
                            };
                            reply(responder, outcome)
                        })?;
                        Ok(())
                    }
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let event_tx = event_tx.clone();
                let ingress = ingress.clone();
                move |request: ElicitationRequest,
                      responder: Responder<CreateElicitationResponse>,
                      conn: ConnectionTo<Agent>| {
                    let (event_tx, pending) = (event_tx.clone(), pending_responders.clone());
                    let ingress = ingress.clone();
                    async move {
                        // The wait on the human must not block the dispatch loop.
                        conn.spawn(async move {
                            // Only a session-scoped elicitation carries an identity
                            // to fence on.
                            let (session_id, guard) =
                                if let ElicitationScope::Session(scope) = request.request.scope() {
                                    match ingress
                                        .request(&scope.session_id, RequestPolicy::ParentOrChild)
                                        .await
                                    {
                                        Ok(guard) => (Some(scope.session_id.clone()), Some(guard)),
                                        Err(error) => return reply(responder, Err(error)),
                                    }
                                } else {
                                    (None, None)
                                };
                            let _parked = guard.as_ref().map(|_| ingress.park());
                            let outcome =
                                handle_elicitation_request(request, event_tx, pending, guard).await;
                            let outcome = match session_id {
                                Some(id)
                                    if !ingress
                                        .still_admitted(&id, RequestPolicy::ParentOrChild) =>
                                {
                                    outcome.map(|_| {
                                        CreateElicitationResponse::new(ElicitationAction::Cancel)
                                    })
                                }
                                _ => outcome,
                            };
                            reply(responder, outcome)
                        })?;
                        Ok(())
                    }
                }
            },
            agent_client_protocol::on_receive_request!(),
        );
    let builder = resource_requests!(
        builder,
        resources,
        ingress,
        (
            ReadTextFileRequest,
            ReadTextFileResponse,
            handle_read_text_file
        ),
        (
            WriteTextFileRequest,
            WriteTextFileResponse,
            handle_write_text_file
        ),
        (
            CreateTerminalRequest,
            CreateTerminalResponse,
            handle_create_terminal
        ),
        (
            TerminalOutputRequest,
            TerminalOutputResponse,
            handle_terminal_output
        ),
        (
            WaitForTerminalExitRequest,
            WaitForTerminalExitResponse,
            handle_wait_for_terminal_exit
        ),
        (
            KillTerminalRequest,
            KillTerminalResponse,
            handle_kill_terminal
        ),
        (
            ReleaseTerminalRequest,
            ReleaseTerminalResponse,
            handle_release_terminal
        ),
    );

    let control_for_report = control.clone();
    let reattaching = matches!(
        &mode,
        ConnectMode::Resume {
            live_recovery: Some(_),
            ..
        }
    );
    let establish_ctx = establish::EstablishCtx {
        shared: shared.clone(),
        control: control.clone(),
        ready_tx: ready_tx.clone(),
        mode,
        expected_agent,
        proxy,
        adapter_compat,
        mcp_servers,
        default_effort,
        default_model_config,
        default_mode,
        default_model,
        source_profile,
        agent_cwd: resources.agent_cwd(),
        cmd_rx,
        lifecycle_rx,
        carried_prompts: carried_prompts.clone(),
    };
    let result = builder
        .connect_with(
            transport,
            move |connection: ConnectionTo<Agent>| async move {
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => Ok(()),
                    error = ingress.failed() => Err(error),
                    result = async move {
                        let session = tokio::select! {
                            biased;
                            _ = cancellation.cancelled() => Ok(None),
                            established = establish::establish(connection, establish_ctx) => established,
                        }?;
                        match session {
                            Some(session) => session.run().await,
                            None => Ok(()),
                        }
                    } => result,
                }
            },
        )
        .await;

    let control_lost = control_for_report
        .as_ref()
        .is_some_and(|control| control.lost());
    if let Some(control) = control_for_report
        .as_ref()
        .filter(|_| control_lost && shared.sign_in_survives_control_loss())
    {
        control.mark_sign_in_reported();
    }
    // The drain retries a reattach attempt that never established, so the
    // shared prompts stay for it; once established, nothing else settles them.
    let reattach_retried = reattaching && shared.ingress.current().is_none();
    if let Err(e) = &result {
        let spawn_pending = ready_tx.lock().await.is_some();
        // A failed spawn is the restart handler's to report, and an
        // unestablished reattach attempt leaves the shared prompts to the
        // drain. Otherwise the prompts this worker never ran end their turn
        // here, once, before the error's own Stopped so that one stays last.
        if !spawn_pending && !control_lost && !reattach_retried && carried_prompts.clear() {
            let _ = shared
                .event_tx
                .send(Event::Stopped {
                    reason: "user_stopped".into(),
                    initiator: None,
                    prompt_response: None,
                })
                .await;
        }
        report_connection_error(e, &shared, &ready_tx, control_lost).await;
    } else {
        info!(target: "acp.protocol", session = %label, "ACP connection task ended cleanly");
    }
    if let Some(child) = child.as_ref() {
        match super::spawn::kill_agent(&mut *child.lock().await).await {
            Some(status) => info!(
                target: "acp.protocol",
                session = %label,
                "agent process ended with its connection: status={status}"
            ),
            None => warn!(
                target: "acp.protocol",
                session = %label,
                "agent process did not end with its connection"
            ),
        }
    }
}

async fn report_connection_error(
    e: &agent_client_protocol::Error,
    shared: &Shared,
    ready_tx: &ReadyTx,
    control_lost: bool,
) {
    let label = &shared.session_label;
    let event_tx = &shared.event_tx;
    error!(
        target: "acp.protocol",
        session = %label,
        "ACP connection task ended with error: {:?}", e
    );
    let now = crate::time::Timestamp::now();
    let captured = captured_rate_limit_reset(&shared.rate_limit_rejections, now);
    let rate_limit = classify_rate_limit_error(e, captured.as_ref(), now);
    let mut pending_ready = ready_tx.lock().await.take();
    let message = format!(
        "Agent connection failed: {}",
        super::errors::public_error_message(e)
    );
    let needs_auth = shared.connection_needs_auth(&message);
    // The hello already proved the proxy; losing it before ready is a lost
    // integration, not a launch failure the supervisor would relaunch raw. A
    // sign-in the proxy already reported stays the startup error.
    let proxy_exited = shared.transport_closed.load(Ordering::Relaxed)
        && shared.aoe.is_proxied()
        && !shared.proxy_reported_sign_in();
    if proxy_exited {
        if let Some(tx) = pending_ready.take() {
            let _ = tx.send(Ok(()));
        }
    }
    if let Some(tx) = pending_ready {
        // A handshake-time limit fails the spawn as rate-limited so the
        // supervisor parks instead of burning respawn budget (#3514).
        let err = match rate_limit {
            Some(info) => {
                info!(
                    target: "acp.protocol",
                    session = %label,
                    resets_at = ?info.resets_at,
                    "handshake failed on rate_limit; failing spawn as rate-limited"
                );
                AcpError::RateLimited(Box::new(info))
            }
            None if needs_auth => AcpError::AuthRequired(message),
            None => AcpError::Spawn(message),
        };
        let _ = tx.send(Err(err));
    } else if control_lost {
        // The supervisor decides between reattaching and reporting the loss.
    } else if let Some(info) = rate_limit.filter(|_| !shared.prompt_needs_auth(e)) {
        info!(
            target: "acp.protocol",
            session = %label,
            "connection task ended with rate_limit; emitting RateLimit + Stopped"
        );
        let _ = event_tx.send(Event::RateLimit { info }).await;
        let _ = event_tx
            .send(Event::Stopped {
                reason: "rate_limited".into(),
                initiator: None,
                prompt_response: None,
            })
            .await;
    } else if shared.context_reset_emitted.load(Ordering::Relaxed) {
        // The reset already told the user why. A distinct reason keeps the
        // drain task from confusing this with a driven `session_reset`.
        let _ = event_tx
            .send(Event::Stopped {
                reason: "stored_session_rejected".into(),
                initiator: None,
                prompt_response: None,
            })
            .await;
    } else if proxy_exited {
        // A deliberate close ends the connection cleanly and never reaches here.
        let _ = event_tx
            .send(Event::IntegrationLost {
                reason: IntegrationLostReason::ProxyExited,
            })
            .await;
    } else {
        let _ = event_tx
            .send(Event::AgentStartupError {
                message,
                cause: needs_auth.then_some(StartupCause::AuthRequired),
                scheduled_wake: false,
            })
            .await;
    }
}
