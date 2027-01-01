//! The command channel the connection task pumps, and how each connection
//! attempt reaches its agent.

use agent_client_protocol::v1::schema::{ContentBlock, TextContent};
use tokio::sync::oneshot;

use crate::daemon::PromptAttachmentRef;

use super::delete::DeleteSessionOutcome;
use super::reset::ResetSessionOutcome;
use super::turns::CancelOutcome;
use super::AcpError;
use crate::acp::state::TurnIdentity;

/// The actual command lane retains admission across every queue wait.
pub(super) struct QueuedClientCmd {
    pub(super) command: ClientCmd,
    pub(super) scope: Option<crate::acp::establishment::NativeRequestContext>,
    pub(super) correlation: Option<crate::acp::establishment::NativeOperationCorrelation>,
}

/// Steering fallback retains the same operation, not a freshly admitted turn.
pub(super) struct QueuedPrompt {
    pub(super) input: PromptInput,
    pub(super) scope: Option<crate::acp::establishment::NativeRequestContext>,
    pub(super) correlation: Option<crate::acp::establishment::NativeOperationCorrelation>,
}

pub(super) struct InitialPromptState {
    pub(super) id: uuid::Uuid,
    pub(super) cancellation: tokio_util::sync::CancellationToken,
    pub(super) seq: Option<u64>,
    pub(super) correlation: Option<crate::acp::establishment::NativeOperationCorrelation>,
    pub(super) issued: bool,
    pub(super) input: Option<PromptInput>,
}

/// Host intent only. No Native command or permission exists before completion.
pub struct InitialPromptIntent {
    pub(super) id: uuid::Uuid,
    pub(super) client: std::sync::Weak<super::AcpClient>,
    pub(super) expected: std::sync::Arc<crate::acp::establishment::EstablishmentAttempt>,
    pub(super) owner: crate::acp::runner_lifecycle::RunnerIdentity,
    pub(super) cancellation: tokio_util::sync::CancellationToken,
}

pub enum InitialPromptCancellation {
    Missing,
    BeforePublication,
    Pending { seq: u64 },
    ConsumerWillSettle,
    Issued,
}

/// Reserves the existing bounded actor lane before the host row is published.
pub struct PreparedInitialPrompt {
    pub(super) client: std::sync::Arc<super::AcpClient>,
    pub(super) id: uuid::Uuid,
    pub(super) permit: Option<tokio::sync::mpsc::OwnedPermit<QueuedClientCmd>>,
    pub(super) queued: Option<QueuedClientCmd>,
}

impl PreparedInitialPrompt {
    pub fn commit(
        mut self,
        seq: u64,
        wrapped: Option<String>,
    ) -> Result<(), super::errors::AcpError> {
        let queued = self.queued.take().expect("reserved initial intent");
        let permit = self.permit.take().expect("reserved actor capacity");
        let result = self.client.connection_state.admit(|| {
            let mut slot = self.client.connection_state.initial_prompt.lock().unwrap();
            let pending = slot
                .as_mut()
                .filter(|pending| pending.id == self.id)
                .ok_or(super::errors::AcpError::NotRunning)?;
            if pending.cancellation.is_cancelled() {
                return Err(super::errors::AcpError::NotRunning);
            }
            if let Some(wrapped) = wrapped {
                let input = pending.input.as_mut().expect("unissued initial input");
                if let Some(ContentBlock::Text(block)) = input.blocks.first_mut() {
                    input.original = Some(std::mem::replace(&mut block.text, wrapped));
                } else {
                    input.original = Some(String::new());
                    input
                        .blocks
                        .insert(0, ContentBlock::Text(TextContent::new(wrapped)));
                }
            }
            pending.seq = Some(seq);
            drop(permit.send(queued));
            Ok(())
        });
        match result {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) | Err(error) => {
                self.client.clear_initial_prompt(self.id);
                Err(error)
            }
        }
    }
}

impl Drop for PreparedInitialPrompt {
    fn drop(&mut self) {
        if self.queued.is_some() {
            let mut slot = self.client.connection_state.initial_prompt.lock().unwrap();
            if slot.as_ref().is_some_and(|pending| pending.id == self.id) {
                if let Some(pending) = slot.take() {
                    pending.cancellation.cancel();
                }
            }
        }
    }
}

impl InitialPromptIntent {
    pub(super) async fn prepare_native(&self) -> Result<QueuedClientCmd, super::errors::AcpError> {
        use crate::acp::establishment::{
            EstablishmentAttempt, EstablishmentRefusal, NativeOperationCorrelation,
        };
        let Some(client) = self.client.upgrade() else {
            return Err(super::errors::AcpError::NotRunning);
        };
        tokio::select! {
            biased;
            _ = self.cancellation.cancelled() => return Err(super::errors::AcpError::NotRunning),
            ready = client.connection_state.wait_until_usable() => ready?,
        }
        client.ensure_established()?;
        let projection = client
            .establishment_projection()
            .ok_or(EstablishmentRefusal::Unconfirmed)?;
        let receipt = projection
            .receipt_snapshot()
            .ok_or(EstablishmentRefusal::Unconfirmed)?;
        if client.connected_runner != Some(self.owner)
            || !EstablishmentAttempt::eq(&receipt.attempt, &self.expected)
        {
            return Err(EstablishmentRefusal::Superseded.into());
        }
        let correlation = NativeOperationCorrelation::new(Some(self.id));
        let scope = tokio::select! {
            biased;
            _ = self.cancellation.cancelled() => return Err(super::errors::AcpError::NotRunning),
            scope = client.capture_operation_context(
                correlation,
                tokio::time::Instant::now() + crate::acp::supervisor::WORKER_READY_TIMEOUT,
                Some(&self.expected),
            ) => scope?,
        }
        .ok_or(EstablishmentRefusal::Unconfirmed)?;
        if self.cancellation.is_cancelled()
            || !projection
                .receipt_snapshot()
                .as_ref()
                .is_some_and(|current| std::sync::Arc::ptr_eq(current, &receipt))
        {
            return Err(EstablishmentRefusal::Superseded.into());
        }
        let mut slot = client.connection_state.initial_prompt.lock().unwrap();
        let pending = slot
            .as_mut()
            .filter(|pending| pending.id == self.id)
            .ok_or(super::errors::AcpError::NotRunning)?;
        if pending.cancellation.is_cancelled() {
            return Err(super::errors::AcpError::NotRunning);
        }
        let input = pending
            .input
            .take()
            .ok_or(super::errors::AcpError::NotRunning)?;
        pending.correlation = Some(correlation);
        Ok(QueuedClientCmd {
            command: ClientCmd::Prompt(input),
            scope: Some(scope),
            correlation: Some(correlation),
        })
    }

    pub(super) fn take_rejected_input(&self) -> Option<PromptInput> {
        let client = self.client.upgrade()?;
        let mut slot = client.connection_state.initial_prompt.lock().unwrap();
        if slot
            .as_ref()
            .is_some_and(|pending| pending.id == self.id && !pending.cancellation.is_cancelled())
        {
            slot.take()?.input
        } else {
            None
        }
    }
}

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
pub enum ModeFailure {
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
pub type ModeConfirmation = oneshot::Sender<Result<(), ModeFailure>>;

/// Local disposition after submitting Force stop to the transport.
pub enum ForceStopOutcome {
    /// The active prompt loop owns terminal publication.
    Active,
    /// No local prompt loop owns the terminal.
    Idle,
}

/// Commands sent from `AcpClient` methods to the background connection task.
pub enum ClientCmd {
    Prompt(PromptInput),
    InitialPromptIntent(InitialPromptIntent),
    /// `session/cancel`. With `expect`, only that turn is cancelled; the
    /// check runs where the cancel executes, before any effect.
    Cancel {
        expect: Option<TurnIdentity>,
        respond_to: oneshot::Sender<Result<CancelOutcome, AcpError>>,
    },
    CancelInitialPrompt {
        id: uuid::Uuid,
        expected: crate::acp::establishment::NativeOperationCorrelation,
    },
    /// `session/cancel` for one subagent session. Answers whether it was sent:
    /// false when the child is unknown or did not advertise `cancel`.
    CancelChild {
        session_id: String,
        respond_to: oneshot::Sender<bool>,
    },
    /// Force-stop the captured turn after successful transport submission.
    ForceStop {
        expect: Option<TurnIdentity>,
        respond_to: oneshot::Sender<Result<ForceStopOutcome, AcpError>>,
    },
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
        proposal: std::sync::Arc<crate::acp::supervisor::LiveFreshProposal>,
        /// Absolute deadline created by the caller. Starting it before the
        /// command is queued prevents a delayed command from resetting the
        /// session after the caller has already timed out.
        deadline: tokio::time::Instant,
        respond_to: oneshot::Sender<ResetSessionOutcome>,
    },
    /// Restore tracking with its original persisted allocation evidence.
    ResumeBackgroundTailing(Vec<crate::acp::event_store::UnresolvedBackgroundAgentLaunch>),
    /// Re-tail the exact background task launches a previous daemon left open.
    ResumeTaskTailing(Vec<crate::acp::state::BackgroundTaskLaunch>),
    #[cfg(any(test, debug_assertions))]
    FlushForTest(oneshot::Sender<()>),
    CloseSession(oneshot::Sender<super::close::CloseSessionOutcome>),
    Shutdown,
}

impl ClientCmd {
    pub(super) fn requires_operation(&self) -> bool {
        match self {
            Self::Shutdown
            | Self::InitialPromptIntent(_)
            | Self::ResumeBackgroundTailing(_)
            | Self::ResumeTaskTailing(_) => false,
            #[cfg(any(test, debug_assertions))]
            Self::FlushForTest(_) => false,
            _ => true,
        }
    }
}

/// Transport mode; the original lifecycle attempt owns conversation selection.
#[derive(Debug, Clone)]
pub(super) enum ConnectMode {
    Fresh {
        /// The parent's subagents, published once `session/fork` succeeds.
        fork_children: Vec<crate::acp::state::SubagentRecord>,
    },
    Resume {
        acp_session_id: String,
        in_flight_turn: bool,
        unsuccessful_main: bool,
        /// Confirmation deadline for recovery of the same verified runner.
        /// Once confirmed, replay and silence belong to the runner's live turn.
        live_recovery: Option<tokio::time::Instant>,
        /// A fork adopted before its children were durable.
        fork: Option<ForkRoster>,
    },
}

impl ConnectMode {
    /// The mode's name and its fork child count, so logs carry no child records.
    pub(super) fn log_summary(&self) -> (&'static str, usize) {
        match self {
            Self::Fresh { fork_children } => ("fresh", fork_children.len()),
            Self::Resume { fork, .. } => ("resume", fork.as_ref().map_or(0, |f| f.children.len())),
        }
    }
}

/// The parent's children a fork still has to publish, and what its log already holds.
#[derive(Debug, Clone)]
pub(crate) struct ForkRoster {
    pub from: String,
    pub children: Vec<crate::acp::state::SubagentRecord>,
    /// Each logged child, with the parent of its latest stored snapshot.
    pub logged: std::collections::HashMap<String, String>,
}
