//! The handshake: `initialize`, then resume, fork, load, or create the
//! session and apply configured defaults.

use super::super::rate_limit::classify_rate_limit_error;
use crate::acp::agent_compat::{self, DeclaredCompat, ExpectedAgent};
use crate::acp::aoe_meta;
use crate::acp::mcp_config;
use crate::acp::state::{Event, StartupErrorDetail, TurnIdentity};
use crate::acp::transcript::LOAD_FAILED_PREFIX;
use crate::session::capture::store::LostProof;
use agent_client_protocol::v1::schema::{
    ForkSessionRequest, ForkSessionResponse, InitializeResponse, LoadSessionRequest,
    LoadSessionResponse, McpServer, NewSessionRequest, NewSessionResponse, SessionConfigId,
    SessionId,
};
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::{Agent, JsonRpcRequest};
use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use super::super::spawn::ProxySpec;
use super::command_loop::Session;
use super::notifications::{now_ms, Shared};
use super::ReadyTx;
use crate::acp::acp_client::commands::{ClientCmd, ConnectMode, ForkCheck};
use crate::acp::acp_client::config_options::{
    apply_config_default, config_option_failure_event, config_options_event, mode_config_id,
    model_config_values, modes_available_event, thought_level_config_id,
    ConfigOptionDispatchPurpose, SessionChannels,
};
use crate::acp::acp_client::control::{establish_session_v3, DaemonControlClient};
use crate::acp::acp_client::errors::{
    acp_internal_error, fork_refusal, AcpError, IncompatibleAgentError,
};
use crate::acp::acp_client::handshake::{build_initialize_request, should_fork};
use crate::acp::acp_client::lifecycle::LifecycleEnvelope;
use crate::acp::acp_client::pre_assignment::CarriedPrompts;
use crate::acp::acp_client::rate_limit::clear_captured_rejections;
use crate::acp::acp_client::session_identity::ordered_session_request;

/// Fully silent grace after reattaching to an in-flight turn.
const RESUME_IDLE_GRACE_DEFAULT: Duration = Duration::from_secs(30);

const FORK_NOT_LOADED: &str = "AoE could not load this fork's conversation, so the session did \
     not start. Check that the agent's folder is the one this fork last used and can be read, then start this \
     session again.";
const FORK_UNSUPPORTED: &str = "This fork did not start because the agent's connector can't fork \
     conversations. The original session is unchanged. Update the connector, or set the agent's \
     Structured view command to one that can fork, then start this session again.";
const LOAD_UNSUPPORTED: &str = "This session did not start because the agent's connector can't \
     load conversations. Update the connector, or set the agent's Structured view command to one \
     that can, then start this session again.";

/// Announced when `session/new` replaces a conversation the user expects to
/// continue. `stored` is absent after a view switch that lost the id.
fn initial_reset_reason(
    stored: bool,
    load_session_capable: bool,
    prior_conversation: bool,
) -> Option<String> {
    if stored && !load_session_capable {
        return Some("session/load unavailable; started a new session with empty context".into());
    }
    (!stored && prior_conversation).then(|| {
        "Conversation context reset; the previous conversation could not be resumed.".into()
    })
}

/// A prior conversation drops the prefix the transcript suppresses, since the
/// view switch cleared the history that suppression looks for.
fn load_failed_reason(prior_conversation: bool, error: &impl std::fmt::Display) -> String {
    if prior_conversation {
        format!("Conversation context reset; {LOAD_FAILED_PREFIX}: {error}")
    } else {
        format!("{LOAD_FAILED_PREFIX}: {error}")
    }
}

/// Debug builds honor `AOE_RESUME_IDLE_GRACE_MS`, clamped to at least 100ms.
fn resume_idle_grace() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var("AOE_RESUME_IDLE_GRACE_MS")
        .ok()
        .and_then(|raw| raw.parse::<u64>().ok())
    {
        return Duration::from_millis(ms.max(100));
    }
    RESUME_IDLE_GRACE_DEFAULT
}

/// Debug builds honor `AOE_RESUME_IDLE_CHECK_INTERVAL_MS`, clamped to at least 10ms.
fn resume_idle_check_interval() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var("AOE_RESUME_IDLE_CHECK_INTERVAL_MS")
        .ok()
        .and_then(|raw| raw.parse::<u64>().ok())
    {
        return Duration::from_millis(ms.max(10));
    }
    Duration::from_millis(500)
}

pub(super) struct EstablishCtx {
    pub(super) shared: Arc<Shared>,
    pub(super) control: Option<Arc<DaemonControlClient>>,
    pub(super) ready_tx: Arc<ReadyTx>,
    pub(super) mode: ConnectMode,
    pub(super) expected_agent: ExpectedAgent,
    pub(super) proxy: Option<ProxySpec>,
    pub(super) adapter_compat: Option<DeclaredCompat>,
    pub(super) mcp_servers: Vec<McpServer>,
    pub(super) default_effort: Option<String>,
    pub(super) default_model_config: BTreeMap<String, String>,
    pub(super) default_mode: Option<String>,
    pub(super) default_model: Option<String>,
    pub(super) source_profile: Option<String>,
    pub(super) agent_cwd: PathBuf,
    pub(super) cmd_rx: mpsc::Receiver<ClientCmd>,
    pub(super) lifecycle_rx: mpsc::Receiver<LifecycleEnvelope>,
    pub(super) carried_prompts: CarriedPrompts,
    pub(super) adapter_name: Arc<std::sync::OnceLock<String>>,
}

/// The hello of a proxied agent, or why it is unacceptable. A launched proxy
/// must send a hello naming its own plugin and fronting a compatible adapter;
/// with none launched, a hello is accepted as announced.
fn proxy_verdict(
    expected: Option<&ProxySpec>,
    init: &InitializeResponse,
) -> Result<Option<aoe_meta::ProxyHello>, String> {
    let hello = init
        .meta
        .as_ref()
        .map(aoe_meta::ProxyHello::from_meta)
        .transpose()
        .map_err(|e| e.to_string())?
        .flatten();
    let Some(spec) = expected else {
        return Ok(hello);
    };
    let hello = hello.ok_or("the launched proxy sent no hello")?;
    if hello.plugin_id != spec.plugin_id {
        return Err(format!(
            "hello names plugin `{}` but `{}` was launched",
            hello.plugin_id, spec.plugin_id
        ));
    }
    spec.compat.check(init.agent_info.as_ref())?;
    Ok(Some(hello))
}

/// The proxy's hello when the agent is proxied, or the typed refusal. The proxy verdict comes
/// first so its failure policy sees every hello failure, even when the adapter
/// would also fail the generic compatibility check.
fn vet_initialize(
    expected_agent: ExpectedAgent,
    proxy: Option<&ProxySpec>,
    adapter_compat: Option<&DeclaredCompat>,
    init: &InitializeResponse,
    label: &str,
) -> Result<Option<aoe_meta::ProxyHello>, IncompatibleAgentError> {
    let hello = proxy_verdict(proxy, init).map_err(|reason| {
        warn!(
            target: "acp.protocol",
            session = %label,
            error = %reason,
            "proxy hello rejected; refusing to enter session"
        );
        let detail = StartupErrorDetail::InvalidProxyHello { reason };
        let message = detail.user_message();
        IncompatibleAgentError { detail, message }
    })?;
    match adapter_compat {
        Some(declared) => agent_compat::validate_declared(declared, init),
        None => agent_compat::validate(expected_agent, init),
    }
    .map_err(|err| {
        let message = err.user_message();
        warn!(
            target: "acp.protocol",
            session = %label,
            kind = err.kind(),
            message = %message,
            "agent compatibility check failed; refusing to enter session"
        );
        IncompatibleAgentError {
            detail: StartupErrorDetail::from(&err),
            message,
        }
    })?;
    Ok(hello)
}

/// Refuses a fork whose parent another adapter or store made. No reset event, so the pending
/// fork survives and the next start compares again.
fn refuse_foreign_fork(
    check: &ForkCheck,
    adapter: Option<&str>,
    label: &str,
) -> Result<(), agent_client_protocol::Error> {
    let Some(parent) = &check.parent else {
        return Ok(());
    };
    let Some(message) = parent.refusal(
        adapter,
        check.store.as_deref(),
        check.root.as_deref(),
        check.sandboxed,
    ) else {
        return Ok(());
    };
    warn!(
        target: "acp.protocol",
        session = %label,
        parent = ?check.parent,
        adapter,
        store = ?check.store,
        "fork source does not match this worker; failing spawn (no session/new fallback)"
    );
    Err(fork_refusal(message))
}

/// `Ok(None)` when the agent failed the compatibility check; the typed error
/// already went out on `ready_tx`.
pub(super) async fn establish(
    connection: ConnectionTo<Agent>,
    ctx: EstablishCtx,
) -> Result<Option<Session>, agent_client_protocol::Error> {
    let shared = ctx.shared.clone();
    let label = shared.session_label.clone();
    info!(target: "acp.protocol", session = %label, "initializing ACP agent");
    // A new adapter process may never report, so an earlier process's
    // identity must not carry over. Cleared before `initialize`, so nothing
    // the new process sends can precede it; a reattach keeps its report.
    if matches!(ctx.mode, ConnectMode::Fresh { .. }) {
        shared.emit(Event::AuthStatusUpdated { status: None }).await;
    }
    let init: InitializeResponse = match ctx.control.as_ref() {
        Some(control) => {
            let params = serde_json::to_value(build_initialize_request(shared.profile))
                .map_err(|e| acp_internal_error(format!("serialize initialize params: {e}")))?;
            serde_json::from_value(control.initialize(params).await?)
                .map_err(|e| acp_internal_error(format!("deserialize initialize result: {e}")))?
        }
        None => {
            connection
                .send_request(build_initialize_request(shared.profile))
                .block_task()
                .await?
        }
    };

    // The supervisor mirrors the typed error into events; a clean return
    // keeps the outer cleanup from adding a generic startup error.
    let hello = match vet_initialize(
        ctx.expected_agent,
        ctx.proxy.as_ref(),
        ctx.adapter_compat.as_ref(),
        &init,
        &label,
    ) {
        Ok(hello) => hello,
        Err(error) => {
            if let Some(tx) = ctx.ready_tx.lock().await.take() {
                let _ = tx.send(Err(AcpError::IncompatibleAgent(Box::new(error))));
            }
            return Ok(None);
        }
    };
    let adapter_name = init.agent_info.as_ref().map(|info| info.name.clone());
    if let Some(name) = &adapter_name {
        let _ = ctx.adapter_name.set(name.clone());
    }
    let proxied = hello.is_some();
    let handled = hello
        .map(|hello| hello.handles.into_iter().collect())
        .unwrap_or_default();
    for event in shared.aoe.begin_connection(proxied, handled) {
        shared.emit(event).await;
    }
    if let Some(control) = ctx.control.as_ref().filter(|_| proxied) {
        control.mark_proxied();
    }

    let load_session_capable = init.agent_capabilities.load_session;
    // Re-derived on every connect (a respawn may land on another adapter
    // build) and emitted even when false so replay cannot keep a stale true.
    let steering_capable = match ctx.adapter_compat.as_ref() {
        Some(declared) => agent_compat::supports_steering_declared(declared, &init),
        None => agent_compat::supports_steering(ctx.expected_agent, &init),
    };
    let prompt_caps = &init.agent_capabilities.prompt_capabilities;
    shared
        .emit(Event::PromptCapabilities {
            image: prompt_caps.image,
            audio: prompt_caps.audio,
            embedded_context: prompt_caps.embedded_context,
            load_session: Some(load_session_capable),
            steering: steering_capable,
        })
        .await;
    if steering_capable {
        info!(
            target: "acp.protocol",
            session = %label,
            "agent supports _session/steering; mid-turn prompts will be injected into the running turn"
        );
    }
    let (adopted_turn, live_recovery) = match &ctx.mode {
        ConnectMode::Resume {
            in_flight_turn,
            live_recovery,
            ..
        } => (*in_flight_turn, *live_recovery),
        ConnectMode::Fresh { .. } => (false, None),
    };
    shared
        .adopted_turn_active
        .store(adopted_turn, Ordering::Relaxed);
    // The adopted turn's real start is gone, so it gets a fresh identity now.
    let adopted_identity = if adopted_turn {
        Some(shared.start_turn(now_ms()).await)
    } else {
        None
    };
    info!(
        target: "acp.protocol",
        session = %label,
        load_session_capable,
        mode = ?ctx.mode,
        "initialize handshake complete"
    );
    // Before the worker reads as running, so no check sees an earlier worker's mark.
    let accepts = &init.agent_capabilities.mcp_capabilities;
    crate::acp::mcp_stamp::McpStamp::note_transports(&label, accepts.http, accepts.sse);
    // Ready now: session/load can replay a whole transcript and must stay
    // outside the handshake timeout (#2276).
    if let Some(tx) = ctx.ready_tx.lock().await.take() {
        let _ = tx.send(Ok(()));
    }

    let mcp_servers = mcp_config::filter_for_capabilities(
        ctx.mcp_servers,
        &init.agent_capabilities.mcp_capabilities,
        &label,
    );
    let mut session = Session {
        connection,
        shared: shared.clone(),
        control: ctx.control,
        acp_session_id: SessionId::new(""),
        session_from_storage: matches!(ctx.mode, ConnectMode::Resume { .. }),
        channels: SessionChannels::default(),
        steering_capable,
        close_capable: init.agent_capabilities.session_capabilities.close.is_some(),
        source_profile: ctx.source_profile,
        default_effort: ctx.default_effort,
        default_model_config: ctx.default_model_config,
        default_mode: ctx.default_mode,
        default_model: ctx.default_model,
        agent_cwd: ctx.agent_cwd,
        mcp_servers: mcp_servers.clone(),
        cmd_rx: ctx.cmd_rx,
        lifecycle_rx: ctx.lifecycle_rx,
        pending_prompts: VecDeque::new(),
        carried_prompts: ctx.carried_prompts,
    };
    session.acp_session_id = match ctx.mode {
        ConnectMode::Resume { acp_session_id, .. } => {
            session.resume(acp_session_id, live_recovery).await?
        }
        ConnectMode::Fresh {
            stored_acp_session_id,
            seed_history_replay,
            require_load,
            fork_from,
            fork_check,
            fork_child,
            fork_proof,
            prior_conversation,
            logged_subagents,
        } => {
            *session
                .shared
                .logged_subagents
                .lock()
                .expect("logged subagents mutex poisoned") = logged_subagents;
            let staging = fork_check.as_ref().and_then(|check| check.staging.clone());
            if let Some(check) = fork_check {
                refuse_foreign_fork(&check, adapter_name.as_deref(), &label)?;
            }
            let fork_capable = init.agent_capabilities.session_capabilities.fork.is_some();
            session
                .fresh(
                    stored_acp_session_id,
                    seed_history_replay,
                    require_load,
                    fork_from,
                    staging,
                    fork_capable,
                    load_session_capable,
                    fork_child,
                    fork_proof,
                    mcp_servers,
                    prior_conversation,
                )
                .await?
        }
    };
    session.apply_default_model().await;
    session.apply_default_effort().await;
    session.apply_default_model_config().await;
    if let (Some(owner), None) = (adopted_identity, live_recovery) {
        spawn_resume_idle_watchdog(
            shared,
            owner,
            session
                .control
                .as_ref()
                .map(|control| control.disconnected.clone()),
        );
    }
    Ok(Some(session))
}

/// A live busy or task lease holds the turn open however long the agent is
/// silent; the grace counts again once it expires.
fn resume_idle_expired(
    idle_ms: i64,
    grace_ms: i64,
    leases: &aoe_meta::lease::LeaseTable,
    now: i64,
) -> bool {
    idle_ms >= grace_ms && !leases.working(now)
}

/// Fallback when an adopted turn neither completes nor shows activity, so the
/// UI cannot stay "thinking" forever. Once the turn is observable, completion
/// belongs to the between-prompt watchdog.
fn spawn_resume_idle_watchdog(
    shared: Arc<Shared>,
    owner: TurnIdentity,
    disconnected: Option<tokio_util::sync::CancellationToken>,
) {
    let grace_ms = resume_idle_grace().as_millis() as i64;
    let interval = resume_idle_check_interval();
    let adopted_turn = shared.terminal_claim.current_turn();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = async {
                    match &disconnected {
                        Some(token) => token.cancelled().await,
                        None => std::future::pending().await,
                    }
                } => return,
                _ = tokio::time::sleep(interval) => {}
            }
            if shared.terminal_claim.claimed()
                || shared.prompt_sent_since_attach.load(Ordering::Relaxed)
            {
                return;
            }
            if shared.first_event_after_attach.load(Ordering::Relaxed) {
                info!(
                    target: "acp.protocol",
                    session = %shared.session_label,
                    "resume-idle watchdog: disarming, in-flight turn is observable"
                );
                return;
            }
            let now = now_ms();
            let idle_ms = now - shared.last_event_at.load(Ordering::Relaxed);
            if resume_idle_expired(idle_ms, grace_ms, &shared.aoe.leases, now) {
                let Ok(permit) = shared.event_tx.reserve().await else {
                    return;
                };
                shared.terminal_claim.claim_and_publish(
                    adopted_turn,
                    || {
                        !shared.prompt_sent_since_attach.load(Ordering::Relaxed)
                            && shared.adopted_turn_active.load(Ordering::Relaxed)
                            && !shared.first_event_after_attach.load(Ordering::Relaxed)
                            && !disconnected
                                .as_ref()
                                .is_some_and(|token| token.is_cancelled())
                            && {
                                let now = now_ms();
                                let idle = now - shared.last_event_at.load(Ordering::Relaxed);
                                resume_idle_expired(idle, grace_ms, &shared.aoe.leases, now)
                            }
                    },
                    || {
                        info!(
                            target: "acp.protocol",
                            session = %shared.session_label,
                            idle_ms,
                            "resume-idle watchdog: synthesizing Stopped for orphaned in-flight turn"
                        );
                        let event = Event::Stopped {
                            reason: "reattach_idle".into(),
                            initiator: None,
                        };
                        clear_captured_rejections(&shared.rate_limit_rejections);
                        shared.turns.end(Some(owner));
                        shared.observe_turn_text(&event);
                        permit.send(event);
                        shared.prompt_in_flight.store(false, Ordering::Release);
                        shared.adopted_turn_active.store(false, Ordering::Release);
                    },
                );
                return;
            }
        }
    });
}

fn cannot_resume(cause: &str) -> agent_client_protocol::Error {
    acp_internal_error(format!(
        "Could not resume the conversation after an MCP server change: {cause}. \
         Restart the session to start a new one."
    ))
}

impl Session {
    /// A request that mints a new native session: sent by the runner when one
    /// is attached, else over the crate connection. Updates the agent sends
    /// before its reply stay buffered until [`Shared::commit_session`] decides
    /// which id owns them (#3937).
    async fn minting_request<Req>(
        &self,
        method: &str,
        req: Req,
        native_id: fn(&Req::Response) -> SessionId,
    ) -> Result<Req::Response, agent_client_protocol::Error>
    where
        Req: JsonRpcRequest + serde::Serialize,
        Req::Response: serde::de::DeserializeOwned + Send + 'static,
    {
        let ingress = &self.shared.ingress;
        let generation = {
            let _guard = ingress.fence.write().await;
            ingress.begin()
        };
        match self.control.as_ref() {
            Some(control) => establish_session_v3(control, method, &req).await,
            None => ordered_session_request(
                &self.connection,
                ingress,
                generation,
                req,
                native_id,
                false,
            )
            .await
            .map_err(|error| error.into_acp_error()),
        }
    }

    /// The agent still owns the live session, so no load/new is sent. A prior
    /// daemon's reset may commit after our registry snapshot, so a runner's
    /// cached identity wins.
    async fn resume(
        &self,
        stored: String,
        resume_by: Option<tokio::time::Instant>,
    ) -> Result<SessionId, agent_client_protocol::Error> {
        let (runner, turn_signals_kept) = match self.control.as_ref() {
            Some(control) => match resume_by {
                Some(deadline) => tokio::time::timeout_at(deadline, control.resume_session())
                    .await
                    .map_err(|_| acp_internal_error("runner control resume timed out".into()))??,
                None => control.resume_session().await?,
            },
            None => (stored.clone(), true),
        };
        if !turn_signals_kept && self.shared.adopted_turn_active.load(Ordering::Relaxed) {
            self.shared
                .adopted_turn_signals_lost
                .store(true, Ordering::Relaxed);
        }
        info!(
            target: "acp.protocol",
            session = %self.shared.session_label,
            stored_id = %stored,
            runner_id = %runner,
            "resume mode: reusing runner session without agent load/new"
        );
        if runner != stored {
            // Ahead of the assignment, so the reset's id clear is overwritten by the new id.
            self.shared
                .emit(Event::SessionContextReset {
                    reason:
                        "Conversation context reset; the agent resumed a different conversation."
                            .to_string(),
                })
                .await;
        }
        // Confirmed replay must finish despite backpressure or the reattach attempt deadline.
        // Same-id assignment clears a sticky UI error without a server-side reset.
        let id = SessionId::from(runner);
        self.shared.commit_session(id.clone()).await?;
        Ok(id)
    }

    /// A runner sends SessionReady ahead of the replay it is still flushing,
    /// so the load only completes once the barrier behind that replay has
    /// been dispatched (#4016).
    async fn load_request(
        &self,
        req: LoadSessionRequest,
    ) -> Result<LoadSessionResponse, agent_client_protocol::Error> {
        let Some(control) = self.control.as_ref() else {
            return self.connection.send_request(req).block_task().await;
        };
        let result = establish_session_v3(control, "session/load", &req).await;
        if result.is_ok() {
            control.session_replayed().await;
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    async fn fresh(
        &mut self,
        stored: Option<String>,
        seed_history_replay: bool,
        require_load: bool,
        fork_from: Option<String>,
        staging: Option<(
            crate::session::fork_staging::ForkStagingCheck,
            Option<PathBuf>,
        )>,
        fork_capable: bool,
        load_session_capable: bool,
        fork_child: Option<String>,
        fork_proof: Option<Box<LostProof>>,
        mcp_servers: Vec<McpServer>,
        prior_conversation: bool,
    ) -> Result<SessionId, agent_client_protocol::Error> {
        let label = self.shared.session_label.clone();
        // An import or fork seeds an empty store from the replay.
        if seed_history_replay {
            self.shared.seed_user_replay.store(true, Ordering::Relaxed);
        }
        let fork_requested = fork_from.as_deref().is_some_and(|s| !s.is_empty());

        if should_fork(fork_from.as_deref(), fork_capable) {
            if let Some((staging, store)) = staging {
                let checked =
                    tokio::task::spawn_blocking(move || staging.verify_store(store.as_deref()))
                        .await;
                match checked {
                    Ok(Ok(())) => {}
                    result => {
                        warn!(target: "acp.protocol", session = %label, error = ?result,
                            "staged fork transcript could not be verified");
                        return Err(fork_refusal(crate::session::fork_staging::REFUSAL_MESSAGE));
                    }
                }
            }
            // Never falls through to session/new, which would hand the user
            // an empty session they believe is a fork.
            let parent = fork_from.unwrap_or_default();
            info!(target: "acp.protocol", session = %label, parent_acp_id = ?parent, "structured fork via session/fork");
            let req = ForkSessionRequest::new(parent.clone(), self.agent_cwd.clone())
                .mcp_servers(mcp_servers);
            return match self
                .minting_request("session/fork", req, |resp: &ForkSessionResponse| {
                    resp.session_id.clone()
                })
                .await
            {
                Ok(resp) => {
                    let new_id = resp.session_id.clone();
                    self.shared.commit_session(new_id.clone()).await?;
                    self.shared.keep_conversation.store(true, Ordering::Relaxed);
                    info!(
                        target: "acp.protocol",
                        session = %label,
                        parent_acp_id = ?parent,
                        new_id = %new_id.0,
                        "session/fork succeeded, captured forked acp_session_id"
                    );
                    self.channels =
                        SessionChannels::new(resp.modes.as_ref(), resp.config_options.as_deref());
                    if let Some(modes) = resp.modes.as_ref() {
                        self.shared.emit(modes_available_event(modes)).await;
                    }
                    if let Some(event) = config_options_event(resp.config_options) {
                        self.shared.emit(event).await;
                    }
                    Ok(new_id)
                }
                Err(e) => {
                    warn!(
                        target: "acp.protocol",
                        session = %label,
                        parent_acp_id = ?parent,
                        "session/fork failed; failing spawn (no session/new fallback): {e}"
                    );
                    // No reset event: it would clear the pending fork, and the next
                    // start would open an empty conversation in the fork row. A
                    // startup failure is retried only under the reconciler's
                    // respawn budget, as a fork the agent cannot run is.
                    Err(e)
                }
            };
        }
        if fork_requested {
            warn!(
                target: "acp.protocol",
                session = %label,
                "fork requested but agent does not advertise fork; failing spawn (no session/new fallback)"
            );
            // No reset event, so the pending fork survives as a refused terminal
            // fork's does and a restart cannot start the child empty.
            return Err(fork_refusal(FORK_UNSUPPORTED));
        }
        // A fork's conversation holds what the user did since forking: keep its id and fail.
        let keep = stored.is_some() && stored == fork_child;
        self.shared.keep_conversation.store(keep, Ordering::Relaxed);
        if keep && !load_session_capable {
            warn!(target: "acp.protocol", session = %label, "the agent cannot load a fork's conversation; failing spawn (no session/new fallback)");
            return Err(fork_refusal(LOAD_UNSUPPORTED));
        }
        // Lost resume context is announced only once a replacement succeeds.
        let mut context_reset_reason =
            initial_reset_reason(stored.is_some(), load_session_capable, prior_conversation);

        if require_load && stored.is_some() && !load_session_capable {
            return Err(cannot_resume("the agent cannot load conversations"));
        }
        if let (true, Some(stored)) = (load_session_capable, stored) {
            info!(target: "acp.protocol", session = %label, stored_id = %stored, "resuming session via session/load");
            // Set before sending: the adapter replays history during the load.
            // An import (#2276) has an empty store and wants the replay.
            if !seed_history_replay {
                self.shared
                    .suppress_history_replay
                    .store(true, Ordering::Relaxed);
            }
            // The replay arrives under the stored id, so identity commits
            // before the request rather than on its reply.
            {
                let ingress = &self.shared.ingress;
                let _guard = ingress.fence.write().await;
                ingress.finish(Some(SessionId::from(stored.clone())))?;
            }
            let req = LoadSessionRequest::new(stored.clone(), self.agent_cwd.clone())
                .mcp_servers(mcp_servers.clone());
            // The replay precedes the reply, and holds no lease.
            self.shared.aoe.set_loading_history(true);
            let loaded = self.load_request(req).await;
            // Notifications hold the gate while handling, so a frame is either
            // replayed before this or live after the replayed children publish.
            // A failed load keeps the flag until its cleanup below: holding the
            // gate there would deadlock with a frame holding the ingress fence.
            if loaded.is_ok() {
                let _gate = self.shared.aoe.lifecycle_gate.lock().await;
                self.shared.aoe.set_loading_history(false);
                self.shared.publish_replayed_subagents().await;
            }
            match loaded {
                Ok(resp) => {
                    self.session_from_storage = true;
                    info!(
                        target: "acp.protocol",
                        session = %label,
                        stored_id = %stored,
                        "session/load succeeded; suppressing post-load history replay"
                    );
                    self.channels =
                        SessionChannels::new(resp.modes.as_ref(), resp.config_options.as_deref());
                    self.shared.pre_assignment.mark_assigned();
                    self.shared
                        .emit(Event::AcpSessionAssigned {
                            acp_session_id: stored.clone(),
                        })
                        .await;
                    if let Some(event) = config_options_event(resp.config_options) {
                        self.shared.emit(event).await;
                    }
                    return Ok(SessionId::from(stored));
                }
                // A partial replay may already be in the empty store, so a
                // failed import must not continue on a fresh session.
                Err(e) if seed_history_replay || require_load => {
                    warn!(
                        target: "acp.protocol",
                        session = %label,
                        stored_id = %stored,
                        "session/load failed; failing the launch (no session/new fallback): {e}"
                    );
                    self.shared.aoe.set_loading_history(false);
                    return Err(if seed_history_replay {
                        e
                    } else {
                        cannot_resume(&e.to_string())
                    });
                }
                Err(mut e) => {
                    if keep {
                        warn!(
                            target: "acp.protocol",
                            session = %label,
                            stored_id = %stored,
                            "session/load failed for a fork: {e}"
                        );
                        // A load is no prompt: the code counts even where an integration claims
                        // turn errors. Signing in or waiting recovers these.
                        let sign_in = e.code == agent_client_protocol::ErrorCode::AUTH_REQUIRED;
                        if sign_in && !crate::acp::acp_client::is_authentication_failure(&e.message)
                        {
                            e.message = format!("Authentication required: {}", e.message);
                        }
                        if sign_in
                            || self.shared.prompt_needs_auth(&e)
                            || classify_rate_limit_error(&e, None, crate::time::Timestamp::now())
                                .is_some()
                        {
                            self.shared.aoe.set_loading_history(false);
                            return Err(e);
                        }
                        // Only a conversation certainly deleted leaves nothing to keep.
                        let gone = match fork_proof {
                            Some(proof) => {
                                let id = stored.clone();
                                tokio::task::spawn_blocking(move || proof.certainly_gone(&id))
                                    .await
                                    .unwrap_or(false)
                            }
                            None => false,
                        };
                        if !gone {
                            self.shared.aoe.set_loading_history(false);
                            return Err(fork_refusal(FORK_NOT_LOADED));
                        }
                    }
                    warn!(
                        target: "acp.protocol",
                        session = %label,
                        stored_id = %stored,
                        "session/load failed, falling back to session/new: {e}"
                    );
                    {
                        let ingress = &self.shared.ingress;
                        let _guard = ingress.fence.write().await;
                        ingress.finish(None)?;
                    }
                    self.shared.discard_replayed_subagents();
                    self.shared.aoe.set_loading_history(false);
                    self.shared
                        .suppress_history_replay
                        .store(false, Ordering::Relaxed);
                    context_reset_reason = Some(load_failed_reason(prior_conversation, &e));
                }
            }
        }
        self.new_session(mcp_servers, context_reset_reason).await
    }

    async fn new_session(
        &mut self,
        mcp_servers: Vec<McpServer>,
        context_reset_reason: Option<String>,
    ) -> Result<SessionId, agent_client_protocol::Error> {
        let label = self.shared.session_label.clone();
        self.shared
            .keep_conversation
            .store(false, Ordering::Relaxed);
        info!(target: "acp.protocol", session = %label, "creating fresh session via session/new");
        let req = NewSessionRequest::new(self.agent_cwd.clone()).mcp_servers(mcp_servers);
        let new_session = self
            .minting_request("session/new", req, |resp: &NewSessionResponse| {
                resp.session_id.clone()
            })
            .await?;
        let id = new_session.session_id.clone();
        if let Some(reason) = context_reset_reason {
            self.shared
                .emit(Event::SessionContextReset { reason })
                .await;
        }
        crate::acp::mcp_stamp::McpStamp::note_started_empty(&label, &id.0);
        self.shared.commit_session(id.clone()).await?;
        info!(
            target: "acp.protocol",
            session = %label,
            new_id = %id.0,
            "session/new succeeded, captured acp_session_id"
        );
        self.channels = SessionChannels::new(
            new_session.modes.as_ref(),
            new_session.config_options.as_deref(),
        );
        if let Some(modes) = &new_session.modes {
            self.shared.emit(modes_available_event(modes)).await;
        }
        if let Some(event) = config_options_event(new_session.config_options.clone()) {
            self.shared.emit(event).await;
        }
        // Only a live `mode` config option is driven from defaults (#2631).
        if let (Some(mode), Some(options)) = (
            self.default_mode.as_deref(),
            new_session.config_options.as_deref(),
        ) {
            match mode_config_id(options) {
                Some(config_id) => {
                    let _ = apply_config_default(
                        &self.connection,
                        &self.shared.event_tx,
                        id.clone(),
                        config_id,
                        mode,
                        &label,
                    )
                    .await;
                }
                None => debug!(
                    target: "acp.protocol",
                    session = %label,
                    "default structured view mode skipped; no mode option"
                ),
            }
        }
        Ok(id)
    }

    /// The persisted model pick, re-asserted after any establish path because
    /// claude-agent-acp ignores `AOE_AGENT_MODEL` and re-applies its settings
    /// pin inside `session/load`. Runs before the effort: a model switch
    /// rebuilds the option set, so the effort's option id is re-read.
    async fn apply_default_model(&mut self) {
        let Some(model) = self.default_model.as_deref() else {
            return;
        };
        let label = &self.shared.session_label;
        let Some(option) = &self.channels.model_option else {
            debug!(
                target: "acp.protocol",
                session = %label,
                "structured view model skipped; no model option"
            );
            return;
        };
        if option.is_current(model) {
            debug!(
                target: "acp.protocol",
                session = %label,
                model,
                "structured view model already current"
            );
            return;
        }
        let result = apply_config_default(
            &self.connection,
            &self.shared.event_tx,
            self.acp_session_id.clone(),
            SessionConfigId::new(option.id.clone()),
            model,
            label,
        )
        .await;
        match result {
            Ok(options) => {
                self.channels.thought_level_config_option_id =
                    thought_level_config_id(&options).map(|id| id.0.to_string());
                self.channels.model_config = model_config_values(&options);
            }
            Err(reason) => {
                let event = config_option_failure_event(
                    option.id.clone(),
                    model.to_string(),
                    reason,
                    ConfigOptionDispatchPurpose::Generic,
                );
                self.shared.emit(event).await;
            }
        }
    }

    /// Effort is a pin carried across respawns, which resume via load or fork,
    /// so it applies after any establish path. Resume captures no option id.
    async fn apply_default_effort(&mut self) {
        let Some(effort) = self.default_effort.as_deref() else {
            return;
        };
        match self.channels.thought_level_config_option_id.as_deref() {
            Some(config_id) => {
                let result = apply_config_default(
                    &self.connection,
                    &self.shared.event_tx,
                    self.acp_session_id.clone(),
                    SessionConfigId::new(config_id.to_string()),
                    effort,
                    &self.shared.session_label,
                )
                .await;
                if let Ok(options) = result {
                    self.channels.model_config = model_config_values(&options);
                }
            }
            None => debug!(
                target: "acp.protocol",
                session = %self.shared.session_label,
                "structured view effort skipped; no thought_level option"
            ),
        }
    }
}

impl Session {
    /// Runs last: a model switch rebuilds the option set, so each pick is
    /// checked against what the model now advertises. An option the model
    /// lacks is skipped; a rejection is only warned.
    async fn apply_default_model_config(&mut self) {
        let label = &self.shared.session_label;
        for (id, value) in &self.default_model_config {
            match self.channels.model_config.get(id) {
                None => debug!(
                    target: "acp.protocol",
                    session = %label,
                    config_id = %id,
                    "structured view model_config skipped; option not advertised"
                ),
                Some(current) if current == value => debug!(
                    target: "acp.protocol",
                    session = %label,
                    config_id = %id,
                    "structured view model_config already current"
                ),
                Some(_) => {
                    let result = apply_config_default(
                        &self.connection,
                        &self.shared.event_tx,
                        self.acp_session_id.clone(),
                        SessionConfigId::new(id.clone()),
                        value,
                        label,
                    )
                    .await;
                    if let Ok(options) = result {
                        self.channels.model_config = model_config_values(&options);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::acp_client::ProxyFailurePolicy;

    #[test]
    fn reset_reasons_follow_prior_conversation() {
        // (stored, load_capable, prior) -> announced
        for (stored, load, prior, announced) in [
            (false, true, true, true),
            (false, true, false, false),
            (true, false, false, true),
            (true, true, true, false),
        ] {
            assert_eq!(
                initial_reset_reason(stored, load, prior).is_some(),
                announced,
                "stored={stored} load={load} prior={prior}"
            );
        }
        assert!(load_failed_reason(false, &"boom").starts_with(LOAD_FAILED_PREFIX));
        assert!(!load_failed_reason(true, &"boom").starts_with(LOAD_FAILED_PREFIX));
    }

    #[test]
    fn a_proxied_adapter_is_held_to_its_declared_compat_not_its_command_policy() {
        let init: InitializeResponse = serde_json::from_str(
            r#"{"protocolVersion":1,"agentCapabilities":{},"agentInfo":{"name":"acme","version":"0.0.1"},"_meta":{"aoe":{"proxy":{"plugin_id":"p","protocol_version":2,"primitive_schema_version":4,"handles":[]}}}}"#,
        )
        .unwrap();
        let spec = |min: Option<&str>| ProxySpec {
            plugin_id: "p".into(),
            command: "proxy".into(),
            args: vec![],
            failure_policy: ProxyFailurePolicy::Refuse,
            display_name: "P".into(),
            compat: Default::default(),
            adapter: Some(crate::acp::agent_compat::DeclaredCompat {
                min_version: min.map(|v| v.parse().unwrap()),
                ..Default::default()
            }),
            bundled: None,
        };
        // The Claude command policy would refuse this name and version; the declaration rules.
        let vet = |min| {
            let spec = spec(min);
            vet_initialize(
                ExpectedAgent::ClaudeAgentAcp,
                Some(&spec),
                spec.adapter.as_ref(),
                &init,
                "s",
            )
        };
        assert!(vet(None).is_ok());
        assert!(matches!(
            vet(Some("1.0.0")).unwrap_err().detail,
            StartupErrorDetail::IncompatibleAgentVersion { .. }
        ));
    }
}
