//! The command channel the connection task pumps, and how each connection
//! attempt reaches its agent.

use agent_client_protocol::v1::schema::ContentBlock;
use tokio::sync::oneshot;

use crate::daemon::PromptAttachmentRef;

use super::delete::DeleteSessionOutcome;
use super::reset::ResetSessionOutcome;
use super::turns::CancelOutcome;
use super::AcpError;
use crate::acp::state::TurnIdentity;
use crate::session::capture::store::LostProof;

/// A user prompt as `send_prompt` built it (#1000): the blocks the agent
/// receives, and refs to the stored attachments among them, which a refusal
/// hands back so Retry resends the same payload.
#[derive(Debug, Clone, Default)]
pub struct PromptInput {
    pub(super) blocks: Vec<ContentBlock>,
    pub(super) attachments: Vec<PromptAttachmentRef>,
    /// What the user typed when `blocks` carry more (default instructions).
    pub(super) original: Option<String>,
    /// Names this prompt in the client's pre-assignment tracker; 0 when untracked.
    pub(super) token: u64,
}

impl PromptInput {
    /// The text the retry pill shows and resends.
    pub(super) fn text(&self) -> String {
        self.original
            .clone()
            .unwrap_or_else(|| super::steer::first_text_block(&self.blocks))
    }
}

#[cfg(any(test, debug_assertions))]
impl From<Vec<ContentBlock>> for PromptInput {
    fn from(blocks: Vec<ContentBlock>) -> Self {
        Self {
            blocks,
            attachments: Vec::new(),
            original: None,
            token: 0,
        }
    }
}

/// Why a mode switch was not confirmed.
pub(super) enum ModeFailure {
    /// The adapter answered that it does not apply the mode.
    Refused(String),
    /// The connection ended before the adapter answered.
    Lost,
}

impl ModeFailure {
    /// A connection the SDK ended is `Lost`; any error the adapter sent is a refusal.
    pub(super) fn from_response_error(error: &agent_client_protocol::Error) -> Self {
        if agent_client_protocol::is_connection_terminated(error)
            || agent_client_protocol::is_incoming_transport_closed(error)
        {
            Self::Lost
        } else {
            Self::Refused(error.to_string())
        }
    }
}

/// Answered `Ok` once the adapter accepts a mode, else with why it was not confirmed.
pub(super) type ModeConfirmation = oneshot::Sender<Result<(), ModeFailure>>;

/// Commands sent from `AcpClient` methods to the background connection task.
pub(super) enum ClientCmd {
    Prompt(PromptInput),
    /// `session/cancel`. With `expect`, only that turn is cancelled; the
    /// check runs where the cancel executes, before any effect.
    Cancel {
        expect: Option<TurnIdentity>,
        respond_to: oneshot::Sender<Result<CancelOutcome, AcpError>>,
    },
    /// `session/cancel` for one subagent session. Answers whether it was sent:
    /// false when the child is unknown or did not advertise `cancel`.
    CancelChild {
        session_id: String,
        respond_to: oneshot::Sender<bool>,
    },
    /// Force-stop now: end the in-flight turn with `user_forced` and let
    /// the drain task kill the worker process group + respawn. See #1727.
    ForceStop,
    SetMode {
        mode_id: String,
        confirmed: Option<ModeConfirmation>,
    },
    /// Send `session/set_config_option` for the given (`config_id`,
    /// `value`) pair. The connection task fires the request detached so
    /// the cmd_rx loop keeps polling for Cancel during the round-trip.
    /// See #1403.
    SetConfigOption {
        config_id: String,
        value: String,
        /// A `model_config` pick that a conversation reset must re-send.
        remember: bool,
    },
    /// Send the experimental `session/delete` RPC for the given ACP
    /// session id and report the outcome via `respond_to`. Issued by
    /// the supervisor before the existing shutdown path during structured view
    /// session deletion. See #1404.
    DeleteSession {
        acp_session_id: String,
        respond_to: oneshot::Sender<DeleteSessionOutcome>,
    },
    /// Drive a real conversation reset: issue a fresh `session/new` on
    /// the live connection, swap the task's ACP session id to the new
    /// one, and emit `SessionCleared` + `SessionContextReset` +
    /// `AcpSessionAssigned` + a terminal `Stopped` so bookkeeping and
    /// the UI follow. Issued by the supervisor when a clear command hits
    /// a profile whose adapter cannot give AoE a durable post-reset id
    /// (codex `/new` has no native reset; claude `/clear` has one but
    /// withholds the new conversation id). `text`
    /// carries the user's original clear invocation, used only by the
    /// mid-turn refusal's `PromptRejected` so the retry pill shows what
    /// was typed. See #2979.
    ResetSession {
        text: String,
        /// Absolute deadline created by the caller. Starting it before the
        /// command is queued prevents a delayed command from resetting the
        /// session after the caller has already timed out.
        deadline: tokio::time::Instant,
        respond_to: oneshot::Sender<ResetSessionOutcome>,
    },
    /// Spawn a tailer for each `(agent_id, output_file)` pair: sub-agents
    /// launched by a previous daemon that survived the restart. Issued by
    /// `Supervisor::attach` once, right after the connection is up, so
    /// tracking resumes instead of the panel showing them as detached.
    ResumeBackgroundTailing(Vec<(String, String)>),
    /// Re-tail the exact background task launches a previous daemon left open.
    ResumeTaskTailing(Vec<crate::acp::state::BackgroundTaskLaunch>),
    #[cfg(any(test, debug_assertions))]
    FlushForTest(oneshot::Sender<()>),
    CloseSession(oneshot::Sender<super::close::CloseSessionOutcome>),
    Shutdown,
}

/// Handshake mode. `Fresh` loads or creates a session. `Resume` attaches to a
/// runner that survived the daemon, reusing its session id so an in-flight turn
/// and its context are not split onto a new session.
#[derive(Debug, Clone)]
pub(super) enum ConnectMode {
    Fresh {
        stored_acp_session_id: Option<String>,
        /// Seed the event store from the `session/load` history replay
        /// instead of suppressing it (imported session, empty store). See
        /// #2276.
        seed_history_replay: bool,
        require_load: bool,
        /// Parent ACP session id to fork from. When set and the agent
        /// advertises the fork capability, the handshake sends
        /// `session/fork` instead of `session/new` / `session/load`.
        fork_from: Option<String>,
        fork_check: Option<Box<ForkCheck>>,
        /// The conversation a fork made; a failed load of it fails the launch.
        fork_child: Option<String>,
        /// Lets a fork's conversation be replaced once it is certainly deleted.
        fork_proof: Option<Box<LostProof>>,
        /// A conversation existed before this launch, even without a stored id.
        prior_conversation: bool,
        logged_subagents: std::collections::HashSet<String>,
    },
    Resume {
        acp_session_id: String,
        in_flight_turn: bool,
        /// Confirmation deadline for recovery of the same verified runner.
        /// Once confirmed, replay and silence belong to the runner's live turn.
        live_recovery: Option<tokio::time::Instant>,
    },
}

/// What a fork must match before it is sent.
#[derive(Debug, Clone)]
pub(super) struct ForkCheck {
    pub(super) parent: Option<crate::session::AcpOrigin>,
    pub(super) staging: Option<(
        crate::session::fork_staging::ForkStagingCheck,
        Option<std::path::PathBuf>,
    )>,
    /// The store the parent conversation is read from: this launch's, or the one a sandboxed
    /// fork was copied from.
    pub(super) store: Option<std::path::PathBuf>,
    /// The declared transcript directory of `store`.
    pub(super) root: Option<std::path::PathBuf>,
    pub(super) sandboxed: bool,
}
