//! ACP-specific request, response, and broadcast wire types shared by the
//! structured view daemon and its clients.

use std::borrow::Cow;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::approvals::ApprovalDecision;
use super::state::{DiffComment, Event};
use crate::daemon::PromptAttachmentKind;

/// CLI restart requires a Daemon that preserves rate-limit continuations.
/// Older Daemons reject this media type before the restart handler mutates anything.
pub const ACP_RESTART_CONTENT_TYPE: &str = "application/vnd.aoe.acp-restart";

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StopAcpWorkerBody {
    pub timeout_secs: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub worker_only: bool,
}

impl StopAcpWorkerBody {
    pub fn stop(timeout_secs: u64) -> Self {
        Self {
            timeout_secs,
            worker_only: false,
        }
    }

    pub fn kill() -> Self {
        Self {
            timeout_secs: 0,
            worker_only: true,
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum StopAcpWorkerReceipt {
    Absent { session_id: String },
    Stopped { session_id: String, pid: u32 },
}

/// `BackgroundAgentLaunched::output_file` and a workflow's `transcript_dir`
/// are host filesystem paths: persisted in event_json so a restarted daemon can
/// re-tail them, but never sent to clients. Every place an `Event` is
/// serialized for a client goes through this so the invariant holds
/// structurally.
fn strip_transcript_path(event: &Event) -> Cow<'_, Event> {
    match event {
        Event::BackgroundAgentLaunched { output_file, .. } if !output_file.is_empty() => {
            let mut stripped = event.clone();
            if let Event::BackgroundAgentLaunched { output_file, .. } = &mut stripped {
                output_file.clear();
            }
            Cow::Owned(stripped)
        }
        Event::BackgroundTaskStarted {
            workflow: Some(workflow),
            ..
        } if !workflow.transcript_dir.is_empty() => {
            let mut stripped = event.clone();
            if let Event::BackgroundTaskStarted {
                workflow: Some(workflow),
                ..
            } = &mut stripped
            {
                workflow.transcript_dir.clear();
            }
            Cow::Owned(stripped)
        }
        _ => Cow::Borrowed(event),
    }
}

/// Permitted current-state effects, independent of conversation visibility.
/// Temporal observation and session identity never prove an operation outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcpEventScope {
    HistoryOnly,
    SessionCurrent,
    OperationCurrent,
}

/// Host observation identity, never a native prompt ID or an operation ACK.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AcpPromptWindowId(uuid::Uuid);

impl Default for AcpPromptWindowId {
    fn default() -> Self {
        Self::new()
    }
}

impl AcpPromptWindowId {
    pub fn new() -> Self {
        Self(uuid::Uuid::new_v4())
    }

    pub fn from_uuid(id: uuid::Uuid) -> Self {
        Self(id)
    }

    pub fn uuid(self) -> uuid::Uuid {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum AcpPromptObservation {
    NoWrittenPrompt,
    Written { window_id: AcpPromptWindowId },
    Ambiguous,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcpOriginalRequestResult {
    /// Requires the original operation's genuinely correlated positive Native result.
    Succeeded,
    /// Ends only the original waiter; this does not prove Native state was unchanged.
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcpOperationMetadata {
    pub correlation: crate::acp::establishment::NativeOperationCorrelation,
    /// Absent for admission/progress. Correlation or scope alone is never an ACK.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<AcpOriginalRequestResult>,
}

/// Structured view broadcast with qualified control and display metadata.
#[derive(Debug, Clone)]
pub struct AcpBroadcastFrame {
    pub session_id: String,
    pub seq: u64,
    pub event: Arc<Event>,
    pub scope: AcpEventScope,
    pub operation: Option<AcpOperationMetadata>,
    pub prompt_observation: Option<AcpPromptObservation>,
    /// Uncertain attribution for this exact original terminal, not HasOutput.
    pub output_uncertainty: Option<AcpPromptWindowId>,
    pub clear_after_seq: Option<u64>,
    pub resource_ref: Option<uuid::Uuid>,
    pub native_origin: Option<crate::acp::state::NativeEventOrigin>,
    /// Original Native request identity for in-process view reduction. Never serialized.
    pub(crate) native_prompt_id: Option<i64>,
    /// Prompt settled by the submitted Stop; private to in-process view reduction.
    pub(crate) stopped_prompt: Option<crate::acp::establishment::NativeOperationCorrelation>,
    pub availability_denial: bool,
    pub host_action: bool,
    pub native_autonomous: Option<Arc<crate::acp::event_sender::NativeAutonomousMetadata>>,
    pub autonomous_rate_limit: Option<Arc<crate::acp::event_sender::NativeAutonomousIdentity>>,
    pub(crate) legacy_idle_quota_park: bool,
    /// Which installed worker produced this frame, for in-process
    /// consumers that must reject a replaced worker's queued frames. Never serialized.
    pub worker_generation: Option<u64>,
    /// Original native semantics and owner, including append-error substitution.
    /// In-process only: the public frame serializer deliberately omits it.
    pub native_subject: Option<crate::acp::state::NativeEventSubject>,
    /// The sidebar status right after this frame's event was folded, when the
    /// control cache was warm at publish. Never serialized.
    pub sidebar_status: Option<crate::session::Status>,
    /// When the event was recorded in the log, so a live fold stamps rows with
    /// the time a later replay reads. Never serialized.
    pub recorded_at: Option<crate::time::Timestamp>,
}

impl AcpBroadcastFrame {
    pub fn view_metadata(&self) -> crate::acp::event_sender::EventMetadata {
        use crate::acp::event_sender::{EventMetadata, EventScope, LegacyIdleQuota};
        EventMetadata {
            scope: match self.scope {
                AcpEventScope::HistoryOnly => EventScope::HistoryOnly,
                AcpEventScope::SessionCurrent => EventScope::SessionCurrent,
                AcpEventScope::OperationCurrent => EventScope::OperationCurrent,
            },
            native_origin: self.native_origin,
            native_prompt_id: self.native_prompt_id,
            operation: self.operation,
            stopped_prompt: self.stopped_prompt,
            prompt_observation: self.prompt_observation,
            output_uncertainty: self.output_uncertainty,
            clear_after_seq: self.clear_after_seq,
            resource_ref: self.resource_ref,
            availability_denial: self.availability_denial,
            host_action: self.host_action,
            native_autonomous: self.native_autonomous.clone(),
            autonomous_rate_limit: self.autonomous_rate_limit.clone(),
            legacy_idle_quota: self
                .legacy_idle_quota_park
                .then_some(LegacyIdleQuota::HostPark),
            reported_session_id: self
                .native_autonomous
                .as_ref()
                .map(|autonomous| autonomous.identity.root_session_id.clone()),
            ..EventMetadata::history()
        }
    }

    pub fn from_qualified(
        session_id: String,
        seq: u64,
        event: Arc<Event>,
        metadata: &crate::acp::event_sender::EventMetadata,
        worker_generation: Option<u64>,
        native_subject: Option<crate::acp::state::NativeEventSubject>,
        sidebar_status: Option<crate::session::Status>,
    ) -> Self {
        Self {
            session_id,
            seq,
            native_subject: native_subject.or_else(|| event.native_subject()),
            event,
            scope: metadata.scope.public(),
            operation: metadata.operation,
            prompt_observation: metadata.prompt_observation,
            output_uncertainty: metadata.output_uncertainty,
            clear_after_seq: metadata.clear_after_seq,
            resource_ref: metadata.resource_ref,
            native_origin: metadata.native_origin,
            native_prompt_id: metadata.native_prompt_id,
            stopped_prompt: metadata.stopped_prompt,
            availability_denial: metadata.availability_denial,
            host_action: metadata.host_action,
            native_autonomous: metadata.native_autonomous.clone(),
            autonomous_rate_limit: metadata.autonomous_rate_limit.clone(),
            legacy_idle_quota_park: metadata.legacy_idle_quota
                == Some(crate::acp::event_sender::LegacyIdleQuota::HostPark),
            worker_generation,
            sidebar_status,
            recorded_at: None,
        }
    }
}

impl Serialize for AcpBroadcastFrame {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let fields = 4
            + usize::from(self.operation.is_some())
            + usize::from(self.prompt_observation.is_some())
            + usize::from(self.output_uncertainty.is_some())
            + usize::from(self.clear_after_seq.is_some())
            + usize::from(self.resource_ref.is_some());
        let mut s = serializer.serialize_struct("AcpBroadcastFrame", fields)?;
        s.serialize_field("session_id", &self.session_id)?;
        s.serialize_field("seq", &self.seq)?;
        s.serialize_field("scope", &self.scope)?;
        s.serialize_field("event", &*strip_transcript_path(&self.event))?;
        if let Some(operation) = self.operation {
            s.serialize_field("operation", &operation)?;
        }
        if let Some(observation) = self.prompt_observation {
            s.serialize_field("prompt_observation", &observation)?;
        }
        if let Some(window) = self.output_uncertainty {
            s.serialize_field("output_uncertainty", &window)?;
        }
        if let Some(cut) = self.clear_after_seq {
            s.serialize_field("clear_after_seq", &cut)?;
        }
        if let Some(resource) = self.resource_ref {
            s.serialize_field("resource_ref", &resource)?;
        }
        s.end()
    }
}

impl<'de> Deserialize<'de> for AcpBroadcastFrame {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Wire {
            session_id: String,
            seq: u64,
            scope: AcpEventScope,
            event: Event,
            operation: Option<AcpOperationMetadata>,
            prompt_observation: Option<AcpPromptObservation>,
            output_uncertainty: Option<AcpPromptWindowId>,
            clear_after_seq: Option<u64>,
            resource_ref: Option<uuid::Uuid>,
        }
        let w = Wire::deserialize(deserializer)?;
        if w.clear_after_seq
            .is_some_and(|cut| cut >= w.seq || !matches!(w.event, Event::SessionCleared))
        {
            return Err(serde::de::Error::custom("invalid conversation display cut"));
        }
        Ok(AcpBroadcastFrame {
            native_subject: None,
            session_id: w.session_id,
            seq: w.seq,
            scope: w.scope,
            event: Arc::new(w.event),
            operation: w.operation,
            prompt_observation: w.prompt_observation,
            output_uncertainty: w.output_uncertainty,
            clear_after_seq: w.clear_after_seq,
            resource_ref: w.resource_ref,
            native_origin: None,
            native_prompt_id: None,
            stopped_prompt: None,
            availability_denial: false,
            host_action: false,
            native_autonomous: None,
            autonomous_rate_limit: None,
            legacy_idle_quota_park: false,
            worker_generation: None,
            sidebar_status: None,
            recorded_at: None,
        })
    }
}

/// One attachment as the web composer uploads it: the raw base64 bytes
/// inline in the prompt POST.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PromptAttachmentUpload {
    pub kind: PromptAttachmentKind,
    pub mime_type: String,
    /// Standard base64 (no `data:` URL prefix).
    pub data: String,
    #[serde(default)]
    pub name: Option<String>,
}

/// `POST /api/sessions/{id}/acp/prompt` body.
#[derive(Debug, Serialize, Deserialize)]
pub struct PromptRequest {
    pub text: String,
    /// `#[serde(default)]` so text-only clients (and the TUI structured view
    /// verb) keep working unchanged.
    #[serde(default)]
    pub attachments: Vec<PromptAttachmentUpload>,
    /// Optional client-minted stable id for this prompt, threaded into the
    /// emitted `Event::UserPromptSent` so a client can reconcile its
    /// optimistic transcript row by id.
    #[serde(default, alias = "id")]
    pub prompt_id: Option<String>,
    /// Refuse rather than wake a snoozed/idle-dormant session or
    /// queue behind a stopped worker. Set by `aoe send --no-revive`; other
    /// callers never set it and keep the default revive-as-needed behavior.
    #[serde(default)]
    pub no_revive: bool,
    /// The queue row this prompt delivers ("Send now"). The daemon consumes the
    /// row and keeps the sender it stored, so a plugin message is not
    /// re-attributed to the user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued_prompt_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_expected: Option<String>,
}

/// `POST /api/sessions/{id}/acp/prompt/diff-comments` body.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffCommentsPromptRequest {
    pub intro: String,
    pub outro: String,
    pub is_multi_repo: bool,
    pub comments: Vec<DiffComment>,
    pub assembled_markdown: String,
}

/// `POST /api/sessions/{id}/acp/approvals/{nonce}` body.
#[derive(Debug, Serialize, Deserialize)]
pub struct ResolveApprovalRequest {
    pub decision: ApprovalDecisionWire,
    /// The `option_id` the user picked off the agent's own labels, for an
    /// approval the client rendered as an answer list (`Approval.choice`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option_id: Option<String>,
}

/// PascalCase JSON variants (`Allow`, `AllowAlways`, `Deny`,
/// `Cancelled`) matching the web frontend's approval flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub enum ApprovalDecisionWire {
    Allow,
    AllowAlways,
    Deny,
    Cancelled,
}

impl From<ApprovalDecisionWire> for ApprovalDecision {
    fn from(d: ApprovalDecisionWire) -> Self {
        match d {
            ApprovalDecisionWire::Allow => ApprovalDecision::Allow,
            ApprovalDecisionWire::AllowAlways => ApprovalDecision::AllowAlways,
            ApprovalDecisionWire::Deny => ApprovalDecision::Deny,
            ApprovalDecisionWire::Cancelled => ApprovalDecision::Cancelled,
        }
    }
}

impl From<ApprovalDecision> for ApprovalDecisionWire {
    fn from(d: ApprovalDecision) -> Self {
        match d {
            ApprovalDecision::Allow => ApprovalDecisionWire::Allow,
            ApprovalDecision::AllowAlways => ApprovalDecisionWire::AllowAlways,
            ApprovalDecision::Deny => ApprovalDecisionWire::Deny,
            ApprovalDecision::Cancelled => ApprovalDecisionWire::Cancelled,
        }
    }
}

/// `GET /api/sessions/{id}/acp/replay?since=N` query string.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct ReplayQuery {
    /// Last seq the client has applied.
    #[serde(default)]
    pub since: u64,
    /// Max frames to return in this page.
    #[serde(default)]
    pub limit: Option<u64>,
    /// Backward (older-first paging) cursor.
    #[serde(default)]
    pub before: Option<u64>,
    /// Optional projection selector.
    #[serde(default)]
    pub view: Option<String>,
    /// Required retained snapshot identity after the first page.
    #[serde(default)]
    pub history_identity: Option<String>,
    /// Set `handoffs=1` to get `PromptHandoffFailed` among the raw frames.
    #[serde(default)]
    pub handoffs: Option<u8>,
}

/// `GET /api/sessions/{id}/acp/replay` response.
#[derive(Debug, Serialize, Deserialize)]
pub struct ReplayResponse {
    /// Frames the client missed, in publish order.
    pub frames: Vec<AcpBroadcastFrame>,
    /// True only when `since` predates the retained history (events were
    /// evicted). A cursor past the head is not lost.
    pub lost: bool,
    /// Highest seq the buffer has seen, even if it's been evicted.
    pub highest_seq: u64,
    /// Lowest seq still stored on disk for this session, or `None`
    /// when no events have been recorded yet.
    #[serde(default)]
    pub lowest_seq: Option<u64>,
    /// Cursor to pass back as `since` for the next page: the highest
    /// seq this page consumed (including rows that failed to
    /// deserialise, so a corrupt row can't stall a paging loop).
    #[serde(default)]
    pub next_cursor: Option<u64>,
    /// True when more events exist beyond this page within the store.
    #[serde(default)]
    pub has_more: bool,
    /// Present only when the request passed `view=rows`: the selected page
    /// of events folded through `TranscriptModel`, in place of the raw
    /// `frames`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<Vec<crate::acp::transcript::TranscriptRow>>,
    /// Content identity for `view=retained`, including empty histories.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_identity: Option<String>,
    /// When each of `frames` was recorded, by seq, so a client folding them
    /// stamps rows with that time rather than its own clock.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub recorded_at: std::collections::BTreeMap<u64, crate::time::Timestamp>,
}

pub const RETAINED_SOURCE_BLOCK_BYTES: usize = 64 * 1024;
pub const RETAINED_SOURCE_HEADER: &str = "aoe-retained-source";

/// Byte cursor for a pinned retained transcript, independent of event size.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct RetainedSourceQuery {
    #[serde(default)]
    pub after: u64,
    pub seq: Option<u64>,
    #[serde(default)]
    pub offset: u64,
    pub history_identity: Option<String>,
}

/// Metadata accompanying one binary retained-source block.
#[derive(Debug, Serialize, Deserialize)]
pub struct RetainedSourceMeta {
    pub history_identity: String,
    pub highest_seq: u64,
    pub lowest_seq: Option<u64>,
    pub seq: Option<u64>,
    pub total_bytes: u64,
    pub offset: u64,
    /// Metadata-only events have no transcript payload on this endpoint.
    pub omitted: bool,
    pub invalid: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_at: Option<crate::time::Timestamp>,
    /// An omitted session assignment ends imported history without exposing its payload.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ends_import: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<AcpEventScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation: Option<AcpOperationMetadata>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_observation: Option<AcpPromptObservation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_uncertainty: Option<AcpPromptWindowId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clear_after_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub native_autonomous: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub connection_unavailable: bool,
}

/// `GET /api/sessions/{id}/acp/files` response.
#[derive(Debug, Serialize, Deserialize)]
pub struct FilesResponse {
    /// Relative paths (POSIX-style), sorted.
    pub files: Vec<String>,
    /// True when the walk hit the 5000-entry cap and stopped early.
    pub truncated: bool,
}

/// `GET /api/sessions/{id}/acp/context-primer?before_seq=N` query.
#[derive(Debug, Serialize, Deserialize)]
pub struct ContextPrimerQuery {
    /// `seq` of the `SessionContextReset` event.
    pub before_seq: u64,
}

/// `GET /api/sessions/{id}/acp/context-primer` response.
#[derive(Debug, Serialize, Deserialize)]
pub struct ContextPrimerResponse {
    /// Rendered markdown primer ready to drop into the composer.
    pub primer: String,
    pub included_event_count: usize,
    pub included_turn_count: usize,
    /// True when older turns were dropped or the newest turn was
    /// truncated within itself to fit the budget.
    pub truncated: bool,
    pub max_chars: usize,
    /// The user's most recent `UserPromptSent` text WHEN the session
    /// ended in a non-success terminal state (rate-limit or startup
    /// error).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unprocessed_prompt: Option<String>,
}

/// Whether switching to Terminal view carries the conversation over.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalContext {
    Continues,
    StartsFresh,
    Blocked,
    /// The Session's own command selects the conversation, so only a switch with no choice runs.
    CommandDecides,
}

pub use aoe_daemon_client::TerminalSwitchReason;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContainerState {
    Running,
    Stopped,
}

/// `GET /api/sessions/{id}/acp/terminal-check` response.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalCheckResponse {
    pub context: TerminalContext,
    /// Set unless `context` is `continues`, or with it only as `earlier_conversation`.
    pub reason: Option<TerminalSwitchReason>,
    pub agent: String,
    /// Set only for a sandboxed Session.
    pub container: Option<ContainerState>,
}

/// The plan the dialog showed, as `terminal-check` reported it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalExpected {
    pub context: TerminalContext,
    pub reason: Option<TerminalSwitchReason>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalConversation {
    /// Refuse unless the conversation carries over.
    Continue,
    /// Start a new conversation even when this one could carry over.
    Fresh,
}

/// Optional `POST /api/sessions/{id}/acp/disable` body. Without one the switch
/// continues when it can, starts fresh for an Agent or Session with nothing to
/// carry, and refuses an unbound conversation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalSwitchRequest {
    #[serde(default)]
    pub conversation: Option<TerminalConversation>,
    /// Refuse with `plan_changed` unless a new switch would do exactly this.
    #[serde(default)]
    pub expected: Option<TerminalExpected>,
    /// With `fresh`, keep native history even if the failed-resume marker has changed.
    #[serde(default)]
    pub preserve_native_history: bool,
}

/// `POST /api/sessions/{id}/acp/switch-agent` body.
#[derive(Debug, Serialize, Deserialize)]
pub struct SwitchAgentRequest {
    /// Registry key or configured custom ACP agent name (e.g.
    /// `"codex"`, `"opencode"`, `"my-custom-bridge"`).
    pub target: String,
    /// Optional model override forwarded to the new agent.
    #[serde(default)]
    pub model: Option<String>,
    /// Why the switch happened, recorded verbatim in the `AgentSwitched`
    /// event and surfaced in the transcript divider.
    #[serde(default)]
    pub reason: Option<String>,
}

/// `POST /api/sessions/{id}/acp/switch-agent` response.
#[derive(Debug, Serialize, Deserialize)]
pub struct SwitchAgentResponse {
    pub session_id: String,
    /// Registry key the session is now running.
    pub agent: String,
    /// Highest seq BEFORE the AgentSwitched event was emitted.
    pub before_seq: u64,
    /// The seq the AgentSwitched event was assigned.
    pub switch_seq: u64,
    /// Owned so the client side can deserialize the response (a
    /// `&'static str` field is not `DeserializeOwned`).
    pub status: String,
}

/// `POST /api/sessions/{id}/acp/switch-provider` body.
#[derive(Debug, Serialize, Deserialize)]
pub struct SwitchProviderRequest {
    /// One of `crate::session::environment::AGENT_PROVIDERS`.
    pub provider: String,
}

/// `POST /api/sessions/{id}/acp/switch-provider` response.
#[derive(Debug, Serialize, Deserialize)]
pub struct SwitchProviderResponse {
    pub session_id: String,
    pub provider: String,
    /// Whether a model pick was replaced. The switch resets the model to the
    /// new provider's default, because model ids are provider-specific.
    pub model_cleared: bool,
    pub status: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broadcast_frame_strips_transcript_paths() {
        let frame = |event: Event| {
            AcpBroadcastFrame::from_qualified(
                "s-1".into(),
                1,
                Arc::new(event),
                &crate::acp::event_sender::EventMetadata::history(),
                None,
                None,
                None,
            )
        };
        let agent = frame(Event::BackgroundAgentLaunched {
            agent_id: "a1".into(),
            tool_call_id: "tc1".into(),
            description: "d".into(),
            prompt: "p".into(),
            model: "m".into(),
            output_file: "/home/user/.aoe/transcripts/a1.jsonl".into(),
            started_at: crate::time::Timestamp::now(),
            workflow: None,
        });
        let workflow = frame(Event::BackgroundTaskStarted {
            task_id: "wf1".into(),
            tool_call_id: Some("tc2".into()),
            description: Some("run".into()),
            workflow: Some(crate::acp::state::WorkflowLaunch {
                run_id: "wf_1".into(),
                name: "run".into(),
                summary: None,
                transcript_dir: "/home/user/.claude/transcripts/wf_1".into(),
            }),
            started_at: None,
        });
        for frame in [agent, workflow] {
            let json = serde_json::to_string(&frame).unwrap();
            assert!(
                !json.contains("transcripts"),
                "transcript path must not reach the client: {json}"
            );
            assert!(!json.contains("worker_generation"));
            let back: AcpBroadcastFrame = serde_json::from_str(&json).unwrap();
            match &*back.event {
                Event::BackgroundAgentLaunched { output_file, .. } => assert_eq!(output_file, ""),
                Event::BackgroundTaskStarted {
                    workflow: Some(w), ..
                } => assert_eq!(w.transcript_dir, ""),
                other => panic!("unexpected event: {other:?}"),
            }
        }
    }
}
