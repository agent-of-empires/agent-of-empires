//! The handshake: `initialize`, then resume, fork, load, or create the
//! session and apply configured defaults.

use crate::acp::agent_compat::{self, DeclaredCompat, ExpectedAgent};
use crate::acp::aoe_meta;
use crate::acp::mcp_config;
use crate::acp::state::{Event, StartupErrorDetail};
use agent_client_protocol::v1::schema::{
    ForkSessionRequest, ForkSessionResponse, InitializeResponse, LoadSessionRequest,
    LoadSessionResponse, McpServer, NewSessionRequest, NewSessionResponse, SessionConfigId,
    SessionId,
};
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::Agent;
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
use crate::acp::acp_client::commands::{ConnectMode, ForkCheck, QueuedClientCmd};
use crate::acp::acp_client::config_options::{
    apply_config_default, config_option_failure_event, config_options_event, model_config_values,
    modes_available_event, thought_level_config_id, ConfigOptionDispatchPurpose, SessionChannels,
};
use crate::acp::acp_client::control::{
    establish_session, DaemonControlClient, EstablishmentApplication,
};
use crate::acp::acp_client::errors::{
    acp_internal_error, fork_refusal, AcpError, IncompatibleAgentError,
};
use crate::acp::acp_client::handshake::build_initialize_request;
use crate::acp::acp_client::lifecycle::LifecycleEnvelope;
use crate::acp::acp_client::rate_limit::clear_captured_rejections;
use crate::acp::acp_client::session_identity::ordered_native_request;

/// Fully silent grace after reattaching to an in-flight turn.
const RESUME_IDLE_GRACE_DEFAULT: Duration = Duration::from_secs(30);

const FORK_UNSUPPORTED: &str = "This fork did not start because the agent's connector can't fork \
     conversations. The original session is unchanged. Update the connector, or set the agent's \
     Structured view command to one that can fork, then start this session again.";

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
    pub(super) cmd_rx: mpsc::Receiver<QueuedClientCmd>,
    pub(super) lifecycle_rx: mpsc::Receiver<LifecycleEnvelope>,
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

/// Holds the original `session/fork` until this worker's adapter, store and staged bytes match
/// what the parent conversation was made with.
async fn check_fork(
    check: Option<Box<ForkCheck>>,
    adapter: Option<&str>,
    label: &str,
) -> Result<(), agent_client_protocol::Error> {
    let Some(check) = check else {
        return Ok(());
    };
    if let Some(message) = check.parent.as_ref().and_then(|parent| {
        parent.refusal(
            adapter,
            check.store.as_deref(),
            check.root.as_deref(),
            check.sandboxed,
        )
    }) {
        warn!(
            target: "acp.protocol",
            session = %label,
            parent = ?check.parent,
            adapter,
            store = ?check.store,
            "fork source does not match this worker"
        );
        return Err(fork_refusal(message));
    }
    let sandboxed = check.sandboxed;
    let binding = check.sandbox_binding;
    let staging = check.staging;
    match tokio::task::spawn_blocking(move || {
        let actual_store = if sandboxed {
            let staging = &staging
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("sandbox staging receipt is unavailable"))?
                .0;
            Some(
                binding
                    .ok_or_else(|| anyhow::anyhow!("sandbox store binding is unavailable"))?
                    .verify(staging)?,
            )
        } else {
            None
        };
        if let Some((staging, store)) = staging {
            if sandboxed {
                anyhow::ensure!(actual_store == store, "sandbox conversation store changed");
            }
            staging.verify_store(store.as_deref())?;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    {
        Ok(Ok(())) => Ok(()),
        result => {
            warn!(target: "acp.protocol", session = %label, error = ?result,
                "staged fork transcript could not be verified");
            Err(fork_refusal(crate::session::fork_staging::REFUSAL_MESSAGE))
        }
    }
}

/// `Ok(None)` when the agent failed the compatibility check; the typed error
/// already went out on `ready_tx`.
pub(super) async fn establish(
    connection: ConnectionTo<Agent>,
    ctx: EstablishCtx,
) -> Result<Option<Session>, agent_client_protocol::Error> {
    let shared = ctx.shared.clone();
    let label = shared.session_label.clone();
    let _application = ctx
        .control
        .as_ref()
        .map(|control| EstablishmentApplication::new(Arc::clone(control)))
        .transpose()?;
    info!(target: "acp.protocol", session = %label, "initializing ACP agent");
    // A new adapter process may never report, so an earlier process's
    // identity must not carry over. Cleared before `initialize`, so nothing
    // the new process sends can precede it; a reattach keeps its report.
    if matches!(ctx.mode, ConnectMode::Fresh { .. }) {
        shared.emit(Event::AuthStatusUpdated { status: None }).await;
    }
    let initialized = async {
        let init: InitializeResponse = match ctx.control.as_ref() {
            Some(control) => {
                let params = serde_json::to_value(build_initialize_request(shared.profile))
                    .map_err(|e| acp_internal_error(format!("serialize initialize params: {e}")))?;
                serde_json::from_value(control.initialize(params).await?).map_err(|e| {
                    acp_internal_error(format!("deserialize initialize result: {e}"))
                })?
            }
            None => ordered_native_request(
                &connection,
                &shared.connection_state,
                None,
                build_initialize_request(shared.profile),
            )
            .map_err(|_| acp_internal_error("ACP connection unavailable".into()))?
            .wait()
            .await
            .into_result()?,
        };
        Ok::<_, agent_client_protocol::Error>(init)
    }
    .await;
    let init = match initialized {
        Ok(init) => init,
        Err(error) => {
            if matches!(ctx.mode, ConnectMode::Fresh { .. }) {
                shared
                    .event_tx
                    .close_establishment(Some(
                        crate::acp::establishment::EstablishmentBlockReason::NotIssued,
                    ))
                    .await;
            }
            return Err(error);
        }
    };
    shared.ingress.set_autonomous_negotiated(
        init.meta
            .as_ref()
            .and_then(|meta| meta.get("ompAutonomousTurns"))
            .and_then(|advertised| advertised.get("version"))
            .and_then(serde_json::Value::as_u64)
            == Some(1),
    );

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
            if matches!(ctx.mode, ConnectMode::Fresh { .. }) {
                shared
                    .event_tx
                    .close_establishment(Some(
                        crate::acp::establishment::EstablishmentBlockReason::NotIssued,
                    ))
                    .await;
            }
            if let Some(tx) = ctx.ready_tx.lock().await.take() {
                let _ = tx.send(Err(AcpError::IncompatibleAgent(Box::new(error))));
            }
            return Ok(None);
        }
    };
    let adapter_name = init.agent_info.as_ref().map(|info| info.name.clone());
    if let Some(control) = ctx.control.as_ref() {
        control.projection.observe_adapter(adapter_name.clone());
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
    shared.connection_state.initialized();

    #[cfg(any(test, debug_assertions))]
    {
        let gate = shared
            .connection_state
            .test_initialize_response_application
            .lock()
            .unwrap()
            .take();
        if let Some((entered, release)) = gate {
            let _ = entered.send(());
            if release.await.is_err() {
                return Ok(None);
            }
        }
    }

    // Return initialized ownership before any bootstrap replay can fill the
    // public queue. Session establishment still owns its own readiness gate.
    let accepts = &init.agent_capabilities.mcp_capabilities;
    if let Some(tx) = ctx.ready_tx.lock().await.take() {
        let _admission = shared
            .connection_state
            .admission
            .lock()
            .expect("connection admission lock");
        let readiness = match shared.connection_state.loss() {
            Some(observation) => shared.unavailable_ready(observation),
            None => {
                if ctx.control.is_some() {
                    // Record this peer's transports before publishing initialized ownership.
                    crate::acp::mcp_stamp::McpStamp::note_transports(
                        &label,
                        accepts.http,
                        accepts.sse,
                    );
                }
                Ok(())
            }
        };
        let _ = tx.send(readiness);
    }
    if matches!(&ctx.mode, ConnectMode::Fresh { .. }) {
        let _guard = shared.ingress.fence.write().await;
        let replay = shared.ingress.finish(None)?;
        shared.apply_replay(replay).await;
    }

    let load_session_capable = init.agent_capabilities.load_session;
    // Re-derived on every connect (a respawn may land on another adapter
    // build) and emitted even when false so replay cannot keep a stale true.
    let steering_capable = match ctx.adapter_compat.as_ref() {
        Some(declared) => agent_compat::supports_steering_declared(declared, &init),
        None => agent_compat::supports_steering(ctx.expected_agent, &init),
    };
    let prompt_caps = &init.agent_capabilities.prompt_capabilities;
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
            unsuccessful_main,
            live_recovery,
            ..
        } => (*in_flight_turn && !*unsuccessful_main, *live_recovery),
        ConnectMode::Fresh { .. } => (false, None),
    };
    shared.adopted_turn_active.store(
        adopted_turn && shared.connection_state.loss().is_none(),
        Ordering::Relaxed,
    );
    // The adopted turn's real start is gone, so it gets a fresh identity now.
    if adopted_turn {
        shared.start_turn(now_ms()).await;
    }
    info!(
        target: "acp.protocol",
        session = %label,
        load_session_capable,
        mode = ?ctx.mode,
        "initialize handshake complete"
    );

    let mcp_servers = mcp_config::filter_for_capabilities(ctx.mcp_servers, accepts, &label);
    let mut session = Session {
        connection,
        shared: shared.clone(),
        control: ctx.control,
        acp_session_id: SessionId::new(""),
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
        pending_reset: None,
    };
    session.acp_session_id = match ctx.mode {
        ConnectMode::Resume { acp_session_id, .. } => {
            session.resume(acp_session_id, live_recovery).await?
        }
        ConnectMode::Fresh { fork_check } => {
            session
                .fresh(
                    fork_check,
                    adapter_name.as_deref(),
                    init.agent_capabilities.session_capabilities.fork.is_some(),
                    load_session_capable,
                    mcp_servers,
                )
                .await?
        }
    };
    // Initialize describes this physical peer, but only a completed
    // establishment supplies custody for publishing its Current capabilities.
    shared
        .emit(Event::PromptCapabilities {
            image: prompt_caps.image,
            audio: prompt_caps.audio,
            embedded_context: prompt_caps.embedded_context,
            load_session: Some(load_session_capable),
            steering: steering_capable,
        })
        .await;
    session.apply_default_model().await;
    session.apply_default_effort().await;
    session.apply_default_model_config().await;
    shared.connection_state.finish_bootstrap();
    if session.control.is_none()
        && adopted_turn
        && live_recovery.is_none()
        && shared.connection_state.loss().is_none()
    {
        spawn_resume_idle_watchdog(shared, &session.connection);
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
fn spawn_resume_idle_watchdog(shared: Arc<Shared>, connection: &ConnectionTo<Agent>) {
    let grace_ms = resume_idle_grace().as_millis() as i64;
    let interval = resume_idle_check_interval();
    let adopted_turn = shared.terminal_claim.current_turn();
    let state = shared.connection_state.clone();
    let _ = state.admit(|| connection.spawn(async move {
        loop {
            tokio::select! {
                _ = tokio::time::sleep(interval) => {}
                _ = shared.connection_state.wait_unavailable() => return Ok(()),
            }
            if shared.terminal_claim.claimed()
                || shared.prompt_sent_since_attach.load(Ordering::Relaxed)
                || shared.first_event_after_attach.load(Ordering::Relaxed)
            {
                return Ok(());
            }
            let now = now_ms();
            let idle_ms = now - shared.last_event_at.load(Ordering::Relaxed);
            if resume_idle_expired(idle_ms, grace_ms, &shared.aoe.leases, now) {
                let Ok(permit) = shared.event_tx.reserve().await else {
                    return Ok(());
                };
                let _ = shared.connection_state.admit(|| shared.terminal_claim.claim_and_publish(
                    adopted_turn,
                    || {
                        !shared.prompt_sent_since_attach.load(Ordering::Relaxed)
                            && shared.adopted_turn_active.load(Ordering::Relaxed)
                            && !shared.first_event_after_attach.load(Ordering::Relaxed)
                    },
                    || {
                        info!(target: "acp.protocol", session = %shared.session_label, idle_ms,
                            "resume-idle watchdog: synthesizing Stopped for orphaned in-flight turn");
                        clear_captured_rejections(&shared.rate_limit_rejections);
                        permit.send(Event::Stopped {reason:"reattach_idle".into() ,initiator:None});
                    },
                ));
                return Ok(());
            }
        }
    }));
}

impl Session {
    async fn resume(
        &self,
        stored: String,
        resume_by: Option<tokio::time::Instant>,
    ) -> Result<SessionId, agent_client_protocol::Error> {
        let control = self.control.as_ref().ok_or_else(|| {
            acp_internal_error("native adoption requires the owned control protocol".into())
        })?;
        let result = match resume_by {
            Some(deadline) => tokio::time::timeout_at(deadline, control.resume_session())
                .await
                .unwrap_or_else(|_| Err(acp_internal_error("runner resume timed out".into()))),
            None => control.resume_session().await,
        }
        .map(SessionId::from);
        if let Ok(id) = &result {
            if !stored.is_empty() && stored != id.0.as_ref() {
                control.projection.lost();
                return Err(acp_internal_error(
                    "retained native identity differs from the selected conversation".into(),
                ));
            }
        }
        self.finish_establishment(result, None).await
    }

    async fn fresh(
        &mut self,
        fork_check: Option<Box<ForkCheck>>,
        adapter: Option<&str>,
        fork_capable: bool,
        load_capable: bool,
        mcp_servers: Vec<McpServer>,
    ) -> Result<SessionId, agent_client_protocol::Error> {
        use crate::acp::establishment::{EstablishmentBlockReason, EstablishmentTarget};
        let control = self.control.as_ref().ok_or_else(|| {
            acp_internal_error("native establishment requires the owned control protocol".into())
        })?;
        let attempt = control
            .projection
            .attempt()
            .ok_or_else(|| acp_internal_error("no durable native establishment attempt".into()))?;
        // An import or imported fork seeds an empty store from the replay (#5224).
        self.shared.seed_user_replay.store(
            attempt.destination.import_pending == Some(true)
                || matches!(
                    attempt.target,
                    EstablishmentTarget::Load { import: true, .. }
                ),
            Ordering::Relaxed,
        );
        let mut failure = None;
        let constructor = self.shared.ingress.constructor_scope();
        let response = match &attempt.target {
            EstablishmentTarget::Fork { .. } if !fork_capable => {
                failure = Some(EstablishmentBlockReason::NotIssued);
                Err(fork_refusal(FORK_UNSUPPORTED))
            }
            EstablishmentTarget::Load { .. } if !load_capable => {
                failure = Some(EstablishmentBlockReason::NotIssued);
                Err(acp_internal_error(
                    "the selected agent does not support session/load".into(),
                ))
            }
            EstablishmentTarget::Fork { session_id } => {
                match check_fork(fork_check, adapter, &self.shared.session_label).await {
                    Ok(()) => {
                        let req =
                            ForkSessionRequest::new(session_id.clone(), self.agent_cwd.clone())
                                .mcp_servers(mcp_servers);
                        establish_session::<ForkSessionResponse>(control, "session/fork", &req)
                            .await
                            .map(|response: ForkSessionResponse| {
                                (response.session_id, response.modes, response.config_options)
                            })
                    }
                    Err(error) => {
                        failure = Some(EstablishmentBlockReason::NotIssued);
                        Err(error)
                    }
                }
            }
            EstablishmentTarget::Load { session_id, import } => {
                self.shared
                    .suppress_history_replay
                    .store(!import, Ordering::Relaxed);
                // The original load's known identity admits reverse callbacks
                // without waiting for the result those callbacks may complete.
                self.shared
                    .activate_session(SessionId::from(session_id.clone()))
                    .await?;
                let req = LoadSessionRequest::new(session_id.clone(), self.agent_cwd.clone())
                    .mcp_servers(mcp_servers);
                self.shared.aoe.set_loading_history(true);
                let loaded =
                    establish_session::<LoadSessionResponse>(control, "session/load", &req).await;
                // SessionReady precedes the replay frames and their delivery barrier.
                let replayed = control.session_replayed().await;
                {
                    let _fence = self.shared.ingress.fence.write().await;
                    self.shared.aoe.set_loading_history(false);
                    if loaded.is_ok() && replayed {
                        self.shared.publish_replayed_subagents().await;
                    } else {
                        self.shared.discard_replayed_subagents();
                    }
                }
                loaded.and_then(|response| {
                    if !replayed {
                        return Err(acp_internal_error(
                            "native load replay is unconfirmed".into(),
                        ));
                    }
                    Ok((
                        SessionId::from(session_id.clone()),
                        response.modes,
                        response.config_options,
                    ))
                })
            }
            EstablishmentTarget::New => {
                let req = NewSessionRequest::new(self.agent_cwd.clone()).mcp_servers(mcp_servers);
                establish_session::<NewSessionResponse>(control, "session/new", &req)
                    .await
                    .map(|response: NewSessionResponse| {
                        (response.session_id, response.modes, response.config_options)
                    })
            }
        };
        #[cfg(any(test, debug_assertions))]
        if response.is_ok() && matches!(attempt.target, EstablishmentTarget::New) {
            let gate = self
                .shared
                .connection_state
                .test_fresh_response_application
                .lock()
                .unwrap()
                .take();
            if let Some((entered, release)) = gate {
                let writer = self.shared.ingress.fence.write().await;
                let _ = entered.send(());
                let _ = release.await;
                // Activation takes this same writer; only the test application pause owns it here.
                drop(writer);
            }
        }
        let result = match response {
            Ok((id, modes, options)) => match self.shared.activate_session(id.clone()).await {
                Ok(()) => {
                    self.channels = SessionChannels::new(modes.as_ref(), options.as_deref());
                    if let Some(modes) = modes.as_ref() {
                        self.shared
                            .emit_with_constructor(
                                modes_available_event(modes),
                                constructor.clone(),
                            )
                            .await;
                    }
                    if let Some(event) = config_options_event(options) {
                        self.shared
                            .emit_with_constructor(event, constructor.clone())
                            .await;
                    }
                    Ok(id)
                }
                Err(error) => {
                    self.control
                        .as_ref()
                        .expect("owned establishment")
                        .projection
                        .lost();
                    Err(error)
                }
            },
            Err(error) => Err(error),
        };
        let id = self.finish_establishment(result, failure).await?;
        if matches!(attempt.target, EstablishmentTarget::New) {
            if let (Some(mode), Some(option)) = (
                self.default_mode.as_deref(),
                self.channels.mode_config_option_id.as_ref(),
            ) {
                let _ = apply_config_default(
                    &self.connection,
                    &self.shared.connection_state,
                    &self.shared.event_tx,
                    agent_client_protocol::v1::schema::SetSessionConfigOptionRequest::new(
                        id.clone(),
                        SessionConfigId::new(option.clone()),
                        agent_client_protocol::v1::schema::SessionConfigValueId::new(mode),
                    ),
                    &self.shared.session_label,
                    self.control
                        .as_ref()
                        .and_then(|control| control.original_request_context()),
                )
                .await;
            }
        }
        Ok(id)
    }

    async fn finish_establishment(
        &self,
        result: Result<SessionId, agent_client_protocol::Error>,
        failure: Option<crate::acp::establishment::EstablishmentBlockReason>,
    ) -> Result<SessionId, agent_client_protocol::Error> {
        let control = self.control.as_ref().ok_or_else(|| {
            acp_internal_error("native establishment has no original control receipt".into())
        })?;
        Self::settle_establishment(&self.shared, control, result, failure, true).await
    }

    pub(super) async fn settle_establishment(
        shared: &Arc<Shared>,
        control: &Arc<crate::acp::acp_client::control::DaemonControlClient>,
        mut result: Result<SessionId, agent_client_protocol::Error>,
        failure: Option<crate::acp::establishment::EstablishmentBlockReason>,
        publish_assignment: bool,
    ) -> Result<SessionId, agent_client_protocol::Error> {
        use crate::acp::establishment::EstablishmentBlockReason;
        use crate::acp::event_sender::EstablishmentResolution;
        let (expected_id, expected_context) = control.applying_attempt().ok_or_else(|| {
            acp_internal_error("original application custody is unavailable".into())
        })?;
        let receipt = control
            .projection
            .receipt_snapshot()
            .filter(|receipt| receipt.attempt.id == expected_id);
        let native_id = receipt.as_ref().and_then(|receipt| receipt.session_id());
        if let Some(id) = result
            .as_ref()
            .ok()
            .cloned()
            .or_else(|| native_id.map(|id| SessionId::from(id.to_owned())))
        {
            if let Err(error) = shared.activate_session(id).await {
                control.projection.lost();
                if result.is_ok() {
                    result = Err(error);
                }
            }
        } else if !shared
            .ingress
            .current()
            .as_ref()
            .is_some_and(|id| shared.ingress.is_current_stable(id))
        {
            let _guard = shared.ingress.fence.write().await;
            match shared.ingress.finish(shared.ingress.current()) {
                Ok(replay) => shared.apply_replay(replay).await,
                Err(error) => {
                    control.projection.lost();
                    if result.is_ok() {
                        result = Err(error);
                    }
                }
            }
        }
        control.session_replayed().await;
        let failure = if native_id.is_some() {
            None
        } else {
            failure.or_else(|| {
                result.as_ref().err().map(|_| {
                    control
                        .projection
                        .failure_reason()
                        .unwrap_or(EstablishmentBlockReason::OutcomeUnknown)
                })
            })
        };
        let delivery = shared
            .event_tx
            .close_establishment(failure)
            .await
            .ok_or_else(|| {
                acp_internal_error("original establishment delivery is unavailable".into())
            })?;
        let resolution = delivery.settled().await;
        let id = match result {
            Ok(id) => id,
            Err(error) => {
                shared.ingress.revoke_requests();
                shared.connection_state.decline_establishment();
                return Err(error);
            }
        };
        match resolution {
            EstablishmentResolution::Applied(postimage)
                if delivery.attempt.id == expected_id
                    && postimage.attempt_id == expected_id
                    && postimage.context == expected_context
                    && postimage.choice.acp_session_id.as_deref() == Some(id.0.as_ref()) =>
            {
                #[cfg(any(test, debug_assertions))]
                let gate = shared
                    .connection_state
                    .test_establishment_usable
                    .lock()
                    .unwrap()
                    .take();
                #[cfg(any(test, debug_assertions))]
                if let Some((entered, release)) = gate {
                    let _ = entered.send(());
                    let _ = release.await;
                }
                let ready = control.native_session_ready()
                    && control.projection.applied().is_some()
                    && !shared.connection_state.is_stopping();
                if publish_assignment {
                    if ready {
                        shared.connection_state.record_usable();
                    }
                    shared
                        .emit(Event::AcpSessionAssigned {
                            acp_session_id: id.0.to_string(),
                            connection_ready: ready,
                            native_subject: None,
                        })
                        .await;
                } else if !ready {
                    return Err(acp_internal_error(
                        "new native binding is applied but its channel is unavailable".into(),
                    ));
                }
                Ok(id)
            }
            _ => {
                shared.ingress.revoke_requests();
                shared.connection_state.decline_establishment();
                Err(acp_internal_error(
                    "native establishment or original replay remains unconfirmed".into(),
                ))
            }
        }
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
        let scope = self
            .control
            .as_ref()
            .and_then(|control| control.original_request_context());
        let result = apply_config_default(
            &self.connection,
            &self.shared.connection_state,
            &self.shared.event_tx,
            agent_client_protocol::v1::schema::SetSessionConfigOptionRequest::new(
                self.acp_session_id.clone(),
                SessionConfigId::new(option.id.clone()),
                agent_client_protocol::v1::schema::SessionConfigValueId::new(model),
            ),
            label,
            scope.clone(),
        )
        .await;
        match result {
            Ok(options) => {
                self.channels.thought_level_config_option_id =
                    thought_level_config_id(&options).map(|id| id.0.to_string());
                self.channels.model_config = model_config_values(&options);
            }
            Err(reason) if self.shared.connection_state.loss().is_none() => {
                let event = config_option_failure_event(
                    option.id.clone(),
                    model.to_string(),
                    reason,
                    ConfigOptionDispatchPurpose::Generic,
                );
                let sender = if self.control.is_some() {
                    self.shared.event_tx.with_context(scope.map(Arc::new))
                } else {
                    self.shared.event_tx.clone()
                };
                let _ = sender.send(event).await;
            }
            Err(_) => {}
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
                    &self.shared.connection_state,
                    &self.shared.event_tx,
                    agent_client_protocol::v1::schema::SetSessionConfigOptionRequest::new(
                        self.acp_session_id.clone(),
                        SessionConfigId::new(config_id.to_string()),
                        agent_client_protocol::v1::schema::SessionConfigValueId::new(effort),
                    ),
                    &self.shared.session_label,
                    self.control
                        .as_ref()
                        .and_then(|control| control.original_request_context()),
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
    /// Run last, because changing model rebuilds the advertised option set.
    async fn apply_default_model_config(&mut self) {
        let label = &self.shared.session_label;
        for (id, value) in &self.default_model_config {
            match self.channels.model_config.get(id) {
                None => debug!(target: "acp.protocol", session = %label, config_id = %id,
                    "structured view model_config skipped; option not advertised"),
                Some(current) if current == value => {
                    debug!(target: "acp.protocol", session = %label,
                    config_id = %id, "structured view model_config already current")
                }
                Some(_) => {
                    let result = apply_config_default(
                        &self.connection,
                        &self.shared.connection_state,
                        &self.shared.event_tx,
                        agent_client_protocol::v1::schema::SetSessionConfigOptionRequest::new(
                            self.acp_session_id.clone(),
                            SessionConfigId::new(id.as_str()),
                            agent_client_protocol::v1::schema::SessionConfigValueId::new(
                                value.as_str(),
                            ),
                        ),
                        label,
                        self.control
                            .as_ref()
                            .and_then(|control| control.original_request_context()),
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

    #[tokio::test]
    #[serial_test::serial]
    async fn final_fork_gate_reinspects_selected_sandbox_before_fork() {
        let fixture = crate::acp::acp_client::session_sandbox::StoreRuntimeFixture::new();
        let launched = fixture.launch();
        assert_eq!(
            launched.conversation_store,
            Some(std::fs::canonicalize(&fixture.actual).unwrap())
        );
        let check = || {
            Some(Box::new(ForkCheck {
                parent: None,
                staging: Some((fixture.staging.clone(), launched.conversation_store.clone())),
                store: None,
                root: None,
                sandboxed: true,
                sandbox_binding: launched.store_binding.clone(),
            }))
        };
        assert!(check_fork(check(), None, "test").await.is_ok());
        let old_mount = fixture.root.path().join("renamed-live-mount");
        std::fs::create_dir_all(old_mount.join("original")).unwrap();
        let relative = "original/receipt-parent.jsonl";
        let current = fixture.actual.join("projects").join(relative);
        std::fs::copy(&current, old_mount.join(relative)).unwrap();
        std::fs::write(
            fixture.root.path().join("visible-directory"),
            old_mount.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(
            std::fs::read(current).unwrap(),
            std::fs::read(old_mount.join(relative)).unwrap()
        );
        fixture.staging.verify_store(Some(&fixture.actual)).unwrap();
        assert!(check_fork(check(), None, "test").await.is_err());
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
