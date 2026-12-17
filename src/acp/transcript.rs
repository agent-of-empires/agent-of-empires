//! `TranscriptModel`: the server-side render model for the structured-view transcript.

use std::collections::{HashMap, HashSet};

use crate::time::Timestamp;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use super::elicitations::{ElicitationAnswer, ElicitationKind};
use super::state::{
    notice_id, rate_limit_from_agent_text, DiffComment, DiffPreview, Event, ToolCall,
    ToolOutputBlock, ARGS_CUT_MARKER,
};
use crate::daemon::PromptAttachmentRef;

/// Reasons with this prefix are hidden before the first prompt, since a never-prompted
/// session can legitimately fail `session/load`.
pub(crate) const LOAD_FAILED_PREFIX: &str = "session/load failed";

/// One renderable row of the transcript.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TranscriptRow {
    pub id: String,
    pub group_id: String,
    pub kind: TranscriptRowKind,
    pub at: Timestamp,
    pub text: String,
    /// Set on tool-lifecycle rows so a client pairs a completion with its start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// Full tool payload on `tool_start` rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<ToolCall>,
    /// Structured completion payload on `tool_complete` / `tool_error` rows.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub output: Vec<ToolOutputBlock>,
    /// Attachment metadata on a `user_prompt` row; bytes are fetched lazily.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<PromptAttachmentRef>,
    /// Plugin that sent a `user_prompt` row; absent when the user typed it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_plugin: Option<String>,
    /// Session that sent a `user_prompt` row over MCP.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_session: Option<String>,
    /// Ids of other queued rows folded into a `user_prompt` row, so a client that
    /// only sees this row (snapshot or replay) still settles their optimistic rows.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub merged_prompt_ids: Vec<String>,
    /// Structured payload on a `user_diff_comments` row; `text` holds the markdown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_comments: Option<DiffCommentsPayload>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub elicitation_answers: Vec<ElicitationAnswer>,
    /// A `tool_complete` row that launched an async sub-agent.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub async_subagent: bool,
    /// A `message` or `thinking` row that opens a new agent message, so a
    /// client keeps it apart from the previous one's text.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub message_start: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptRowKind {
    ToolStart,
    ToolComplete,
    ToolError,
    ToolStopped,
    Message,
    /// Summarized model thinking; consecutive rows of one group form one block.
    Thinking,
    UserPrompt,
    UserDiffComments,
    ElicitationAnswered,
    EmptyOutput,
    ContextReset,
    SessionCleared,
    Compacted,
    /// The agent's retained summary; `text` holds its markdown.
    CompactionSummary,
    Summary,
    /// An error or lifecycle notice the user needs in the timeline.
    Notice,
    /// An agent session advisory. Unlike `Notice`, every surface keeps it in
    /// the timeline, since its banner is capped and retired by the next turn.
    Advisory,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiffCommentsPayload {
    pub intro: String,
    pub outro: String,
    pub is_multi_repo: bool,
    pub comments: Vec<DiffComment>,
}

/// An incremental change to the row list, emitted per event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum TranscriptDelta {
    Append(TranscriptRow),
    Patch {
        id: String,
        row: TranscriptRow,
    },
    /// A row was removed (an AskUserQuestion card superseded by its form).
    Remove(String),
}

/// The row carries no severity field, so the text spells it out.
fn session_notice_text(severity: &str, title: &str, description: &Option<String>) -> String {
    match description
        .as_deref()
        .map(str::trim)
        .filter(|d| !d.is_empty())
    {
        Some(description) => format!("{severity}: {title}: {description}"),
        None => format!("{severity}: {title}"),
    }
}

#[derive(Debug, Default)]
pub(crate) struct RetainedTranscript {
    pub rows: Vec<TranscriptRow>,
    /// Row id to the seq that appended it.
    pub row_seq: HashMap<String, u64>,
    /// Tool call id to the seq of its latest start.
    pub tool_start_seq: HashMap<String, u64>,
    pub unfinished_outputs: Vec<UnfinishedToolOutput>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct UnfinishedToolOutput {
    pub tool_call_id: String,
    pub text: String,
    first_seq: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct BufferedToolOutput {
    first_seq: Option<u64>,
    text: String,
}

impl BufferedToolOutput {
    fn into_unfinished(self, tool_call_id: &str) -> Option<UnfinishedToolOutput> {
        if self.text.is_empty() {
            return None;
        }
        Some(UnfinishedToolOutput {
            tool_call_id: tool_call_id.to_owned(),
            text: self.text,
            first_seq: self.first_seq?,
        })
    }
}

/// Projection lifecycle is independent of whether its start row is in this page.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
enum ToolLifecycle {
    Buffered(BufferedToolOutput),
    Open(BufferedToolOutput),
    Terminal(BufferedToolOutput),
}

impl ToolLifecycle {
    fn finish(&mut self) -> BufferedToolOutput {
        match std::mem::replace(self, Self::Terminal(BufferedToolOutput::default())) {
            Self::Buffered(output) | Self::Open(output) | Self::Terminal(output) => output,
        }
    }
}

/// Bump when `observe_prior` or [`TranscriptPrefixState`] changes meaning, so
/// stored prefix states are rebuilt.
pub const TRANSCRIPT_FOLD_VERSION: u32 = 4;

/// Everything `observe_prior` keeps, so a fold can resume after a stored
/// prefix exactly as if it had observed that prefix itself.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TranscriptPrefixState {
    last_seq: u64,
    turn_has_message_text: bool,
    /// In opening order.
    tools: Vec<(String, ToolLifecycle)>,
    elicitation_tool_ids: HashSet<String>,
    retained_orphans: Vec<UnfinishedToolOutput>,
    last_message_id: Option<String>,
    last_thought_id: Option<String>,
    open_message_group: Option<String>,
    open_thought_group: Option<String>,
    thought_start_pending: bool,
    turn_active: bool,
    turn_has_output: bool,
    steering: bool,
}

/// The fields that decide which group and message start a chunk row gets.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TranscriptGrouping {
    open_message_group: Option<String>,
    last_message_id: Option<String>,
    turn_has_message_text: bool,
    open_thought_group: Option<String>,
    last_thought_id: Option<String>,
    thought_start_pending: bool,
    turn_active: bool,
    turn_has_output: bool,
    steering: bool,
}

/// Folds the ACP `Event` stream into an ordered [`TranscriptRow`] list.
#[derive(Debug, Clone, Default)]
pub struct TranscriptModel {
    rows: Vec<TranscriptRow>,
    row_ids: HashSet<String>,
    /// Seq at which each row was appended, for clients that order by event order.
    row_seq: HashMap<String, u64>,
    /// Seq of each tool id's latest start; a reused id keeps its first row but restarts here.
    tool_start_seq: HashMap<String, u64>,
    /// Tool lifecycle and buffered output, in opening order, including skipped starts.
    tools: IndexMap<String, ToolLifecycle>,
    /// Orphan snapshots remain readable but never feed subsequent tool invocations.
    retained_orphans: Vec<UnfinishedToolOutput>,
    /// Tool calls surfaced as an elicitation (AskUserQuestion); their cards are suppressed.
    elicitation_tool_ids: HashSet<String>,
    /// Group of the still-open run of consecutive message chunks, named by
    /// [`group_at`] so every fold that holds a row agrees on its group.
    open_message_group: Option<String>,
    /// ACP message id of the last chunk that carried one.
    last_message_id: Option<String>,
    /// This turn has Agent message text, so a quota notice after it starts its own message.
    turn_has_message_text: bool,
    /// The thought counterparts of `open_message_group` and `last_message_id`.
    open_thought_group: Option<String>,
    last_thought_id: Option<String>,
    /// A blank chunk changed the thought id, so the next row starts a thought.
    thought_start_pending: bool,
    /// Frames at or below this seq are dropped, so replay overlap is harmless.
    last_seq: u64,
    turn_active: bool,
    /// Whether the running turn produced visible output, for the empty-output notice.
    turn_has_output: bool,
    /// Whether a mid-turn prompt steers the running turn rather than opening a new one.
    steering: bool,
    /// The client holds no rows below this model's, so an open tool's terminal needs a start.
    prior_rows_unseen: bool,
}

impl TranscriptModel {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn with_steering(steering: bool) -> Self {
        Self {
            steering,
            ..Self::default()
        }
    }

    pub fn rows(&self) -> &[TranscriptRow] {
        &self.rows
    }

    pub fn into_rows(self) -> Vec<TranscriptRow> {
        self.rows
    }

    pub(crate) fn into_retained(self) -> RetainedTranscript {
        let mut unfinished_outputs: Vec<_> = self
            .tools
            .into_iter()
            .filter_map(|(tool_call_id, lifecycle)| {
                let (ToolLifecycle::Buffered(output)
                | ToolLifecycle::Open(output)
                | ToolLifecycle::Terminal(output)) = lifecycle;
                if self.elicitation_tool_ids.contains(&tool_call_id) {
                    return None;
                }
                output.into_unfinished(&tool_call_id)
            })
            .chain(self.retained_orphans)
            .collect();
        unfinished_outputs.sort_unstable_by_key(|output| output.first_seq);
        RetainedTranscript {
            rows: self.rows,
            row_seq: self.row_seq,
            tool_start_seq: self.tool_start_seq,
            unfinished_outputs,
        }
    }

    pub fn last_seq(&self) -> u64 {
        self.last_seq
    }

    /// The prefix state of a model that has only observed events.
    pub fn prefix_state(&self) -> TranscriptPrefixState {
        // Exhaustive, so a new field must be classified here.
        let Self {
            rows: _,
            row_ids: _,
            row_seq: _,
            tool_start_seq: _,
            tools,
            retained_orphans,
            elicitation_tool_ids,
            open_message_group,
            last_message_id,
            turn_has_message_text,
            open_thought_group,
            last_thought_id,
            thought_start_pending,
            last_seq,
            turn_active,
            turn_has_output,
            steering,
            prior_rows_unseen: _,
        } = self;
        TranscriptPrefixState {
            last_seq: *last_seq,
            turn_has_message_text: *turn_has_message_text,
            tools: tools
                .iter()
                .map(|(id, tool)| (id.clone(), tool.clone()))
                .collect(),
            elicitation_tool_ids: elicitation_tool_ids.clone(),
            retained_orphans: retained_orphans.clone(),
            last_message_id: last_message_id.clone(),
            last_thought_id: last_thought_id.clone(),
            open_message_group: open_message_group.clone(),
            open_thought_group: open_thought_group.clone(),
            thought_start_pending: *thought_start_pending,
            turn_active: *turn_active,
            turn_has_output: *turn_has_output,
            steering: *steering,
        }
    }

    pub fn grouping(&self) -> TranscriptGrouping {
        let Self {
            rows: _,
            row_ids: _,
            row_seq: _,
            tool_start_seq: _,
            tools: _,
            retained_orphans: _,
            elicitation_tool_ids: _,
            open_message_group,
            last_message_id,
            turn_has_message_text,
            open_thought_group,
            last_thought_id,
            thought_start_pending,
            last_seq: _,
            turn_active,
            turn_has_output,
            steering,
            prior_rows_unseen: _,
        } = self;
        TranscriptGrouping {
            open_message_group: open_message_group.clone(),
            last_message_id: last_message_id.clone(),
            turn_has_message_text: *turn_has_message_text,
            open_thought_group: open_thought_group.clone(),
            last_thought_id: last_thought_id.clone(),
            thought_start_pending: *thought_start_pending,
            turn_active: *turn_active,
            turn_has_output: *turn_has_output,
            steering: *steering,
        }
    }

    /// A model that holds only `grouping`, so it names groups as one that
    /// observed everything up to `last_seq` would.
    pub fn from_grouping(grouping: TranscriptGrouping, last_seq: u64) -> Self {
        let TranscriptGrouping {
            open_message_group,
            last_message_id,
            turn_has_message_text,
            open_thought_group,
            last_thought_id,
            thought_start_pending,
            turn_active,
            turn_has_output,
            steering,
        } = grouping;
        Self {
            open_message_group,
            last_message_id,
            turn_has_message_text,
            open_thought_group,
            last_thought_id,
            thought_start_pending,
            turn_active,
            turn_has_output,
            steering,
            last_seq,
            ..Self::default()
        }
    }

    /// The model that observed the prefix `prefix` was taken from.
    pub fn from_prefix(prefix: TranscriptPrefixState) -> Self {
        let TranscriptPrefixState {
            last_seq,
            turn_has_message_text,
            tools,
            elicitation_tool_ids,
            retained_orphans,
            last_message_id,
            last_thought_id,
            open_message_group,
            open_thought_group,
            thought_start_pending,
            turn_active,
            turn_has_output,
            steering,
        } = prefix;
        Self {
            rows: Vec::new(),
            row_ids: HashSet::new(),
            row_seq: HashMap::new(),
            tool_start_seq: HashMap::new(),
            tools: tools.into_iter().collect(),
            retained_orphans,
            elicitation_tool_ids,
            open_message_group,
            last_message_id,
            turn_has_message_text,
            open_thought_group,
            last_thought_id,
            thought_start_pending,
            last_seq,
            turn_active,
            turn_has_output,
            steering,
            prior_rows_unseen: false,
        }
    }

    /// Mark that the client holds none of the rows below this model's.
    pub(crate) fn hold_no_prior_rows(&mut self) {
        self.prior_rows_unseen = true;
    }

    /// Observe prefix lifecycle and context without rows, advancing the replay watermark.
    pub fn observe_prior(&mut self, seq: u64, event: &Event) {
        if seq <= self.last_seq {
            return;
        }
        self.last_seq = seq;
        self.observe_turn(event);
        self.close_groups(event);
        match event {
            Event::ToolCallStarted { tool_call }
                if !self.elicitation_tool_ids.contains(&tool_call.id) =>
            {
                self.track_tool_start(&tool_call.id, true);
            }
            Event::ToolCallUpdated { tool_call_id, .. }
                if !self.elicitation_tool_ids.contains(tool_call_id) =>
            {
                self.track_tool_start(tool_call_id, false);
            }
            Event::ToolCallContent {
                tool_call_id,
                content,
            } => {
                self.buffer_tool_output(tool_call_id, content);
            }
            Event::ElicitationRequested { elicitation } => {
                // A link request leaves its tool call's own row alone.
                if let (Some(id), ElicitationKind::Form { .. }) =
                    (&elicitation.tool_call_id, &elicitation.kind)
                {
                    self.elicitation_tool_ids.insert(id.clone());
                    self.retained_orphans
                        .retain(|output| output.tool_call_id != *id);
                    self.finish_tool(id);
                }
            }
            Event::ToolCallCompleted { tool_call_id, .. } => {
                self.finish_tool(tool_call_id);
                self.elicitation_tool_ids.remove(tool_call_id);
            }
            Event::AgentMessageChunk { text, message_id } => {
                self.message_chunk(text, message_id);
            }
            Event::AgentThoughtChunk { text, message_id } => {
                self.thought_chunk(text, message_id);
            }
            Event::Stopped { .. }
            | Event::AgentStartupError { .. }
            | Event::IncompatibleAgent { .. }
            | Event::AgentSwitched { .. } => {
                for (id, tool) in &mut self.tools {
                    if matches!(tool, ToolLifecycle::Buffered(_)) {
                        if let Some(output) = tool.finish().into_unfinished(id) {
                            self.retained_orphans.push(output);
                        }
                    } else if matches!(tool, ToolLifecycle::Open(_)) {
                        drop(tool.finish());
                    }
                }
            }
            _ => {}
        }
    }

    /// Observe `run`, chunks right after an event that ends every group, so its
    /// first chunk opens one, as a fold that observed that event would.
    pub fn observe_run(&mut self, run: &[(u64, Event)]) {
        self.open_message_group = None;
        self.open_thought_group = None;
        for (seq, event) in run {
            self.observe_prior(*seq, event);
        }
    }

    /// The turn flags `apply_event` leaves, judged from tool lifecycles instead of rows.
    fn observe_turn(&mut self, event: &Event) {
        match event {
            Event::UserPromptSent { .. } | Event::UserDiffCommentsPrompt { .. } => {
                self.begin_turn()
            }
            Event::PromptCapabilities { steering, .. } => self.steering = *steering,
            Event::Stopped { .. } | Event::IncompatibleAgent { .. } => self.turn_active = false,
            Event::AgentStartupError { .. } => {
                self.turn_active = false;
                self.turn_has_output = true;
            }
            Event::ThinkingStarted => {
                self.turn_active = true;
                self.turn_has_output = true;
            }
            Event::ToolCallStarted { tool_call } => {
                self.turn_has_output |= !self.elicitation_tool_ids.contains(&tool_call.id)
            }
            Event::ToolCallCompleted { tool_call_id, .. } => {
                self.turn_has_output |= !self.elicitation_tool_ids.contains(tool_call_id)
            }
            // Only a call with no start row yet gets one synthesized.
            Event::ToolCallUpdated { tool_call_id, .. } => {
                self.turn_has_output |= !self.elicitation_tool_ids.contains(tool_call_id)
                    && matches!(
                        self.tools.get(tool_call_id),
                        None | Some(ToolLifecycle::Buffered(_))
                    )
            }
            // A reset assumes a prompt row precedes it, as one almost always does.
            Event::AgentMessageChunk { .. }
            | Event::AgentThoughtChunk { .. }
            | Event::ConversationCompacted
            | Event::SessionContextReset { .. }
            | Event::PromptRuntimeError { .. }
            | Event::SessionNotice { .. } => self.turn_has_output = true,
            _ => {}
        }
    }

    /// Apply one event at `seq`, returning the row changes it produced.
    pub fn apply_event(&mut self, seq: u64, event: &Event) -> Vec<TranscriptDelta> {
        if seq <= self.last_seq {
            return Vec::new();
        }
        self.last_seq = seq;
        self.close_groups(event);

        match event {
            Event::AgentMessageChunk { text, message_id } => {
                let (group_id, message_start) = self.message_chunk(text, message_id);
                self.turn_has_output = true;
                let mut row = TranscriptRow::new(
                    format!("msg-{seq}"),
                    group_id,
                    TranscriptRowKind::Message,
                    text.clone(),
                );
                row.message_start = message_start;
                vec![self.append(row)]
            }
            Event::AgentThoughtChunk { text, message_id } => {
                self.turn_has_output = true;
                let Some((group_id, message_start)) = self.thought_chunk(text, message_id) else {
                    return Vec::new();
                };
                let mut row = TranscriptRow::new(
                    format!("thought-{seq}"),
                    group_id,
                    TranscriptRowKind::Thinking,
                    text.clone(),
                );
                row.message_start = message_start;
                vec![self.append(row)]
            }
            Event::UserPromptSent {
                text,
                attachments,
                prompt_id,
                merged_prompt_ids,
                synthesized,
                origin_plugin,
                origin_session,
                ..
            } => {
                self.begin_turn();
                // A rate-limit resume continuation replays a prompt the user
                // already saw once, before the park; render nothing so the
                // transcript reads as an uninterrupted continuation instead
                // of the same message appearing twice.
                if *synthesized {
                    Vec::new()
                } else {
                    let id = match prompt_id {
                        Some(pid) if !pid.is_empty() => pid.clone(),
                        _ => format!("user-seq-{seq}"),
                    };
                    let mut row = self.grouped_row(id, TranscriptRowKind::UserPrompt, text.clone());
                    row.attachments = attachments.clone();
                    row.origin_plugin = origin_plugin.clone();
                    row.origin_session = origin_session.clone();
                    row.merged_prompt_ids = merged_prompt_ids.clone();
                    // A queue drain that failed after publishing retries with the same ids.
                    match self.rows.iter_mut().find(|r| r.id == row.id) {
                        Some(existing) => {
                            row.group_id = existing.group_id.clone();
                            *existing = row;
                            vec![patch(existing)]
                        }
                        None => vec![self.append(row)],
                    }
                }
            }
            Event::UserDiffCommentsPrompt {
                intro,
                outro,
                is_multi_repo,
                comments,
                assembled_markdown,
            } => {
                self.begin_turn();
                let mut row = self.grouped_row(
                    format!("user-seq-{seq}"),
                    TranscriptRowKind::UserDiffComments,
                    assembled_markdown.clone(),
                );
                row.diff_comments = Some(DiffCommentsPayload {
                    intro: intro.clone(),
                    outro: outro.clone(),
                    is_multi_repo: *is_multi_repo,
                    comments: comments.clone(),
                });
                vec![self.append(row)]
            }
            Event::ToolCallStarted { tool_call } => self.on_tool_started(tool_call),
            Event::ToolCallCompleted {
                tool_call_id,
                is_error,
                content,
                output,
                completed_at,
                async_subagent,
            } => {
                if self.elicitation_tool_ids.remove(tool_call_id) {
                    self.finish_tool(tool_call_id);
                    return Vec::new();
                }
                let start_held = match self.tools.get(tool_call_id) {
                    Some(ToolLifecycle::Open(_)) => !self.prior_rows_unseen,
                    Some(ToolLifecycle::Terminal(_)) => true,
                    _ => false,
                };
                let mut deltas = if start_held {
                    Vec::new()
                } else {
                    self.ensure_tool_start(tool_call_id, None, None, None, *completed_at, None)
                };
                self.turn_has_output = true;
                let mut row = self.completion_row(seq, tool_call_id, *is_error, content);
                row.at = *completed_at;
                row.output = output.clone();
                row.async_subagent = *async_subagent;
                deltas.push(self.append(row));
                deltas
            }
            Event::ToolCallContent {
                tool_call_id,
                content,
            } => {
                // Each content frame replaces the previous snapshot.
                self.buffer_tool_output(tool_call_id, content);
                Vec::new()
            }
            Event::ToolCallUpdated {
                tool_call_id,
                title,
                args_preview,
                prompt,
                started_at,
                diffs,
            } => self.on_tool_updated(
                tool_call_id,
                title.as_deref(),
                args_preview.as_deref(),
                prompt.as_deref(),
                *started_at,
                diffs.as_deref(),
            ),
            Event::ElicitationRequested { elicitation } => {
                let (Some(tool_call_id), ElicitationKind::Form { .. }) =
                    (elicitation.tool_call_id.as_ref(), &elicitation.kind)
                else {
                    return Vec::new();
                };
                self.elicitation_tool_ids.insert(tool_call_id.clone());
                self.retained_orphans
                    .retain(|output| output.tool_call_id != *tool_call_id);
                self.finish_tool(tool_call_id);
                self.remove_rows_for_tool(tool_call_id)
            }
            Event::ElicitationResolved { nonce, answers, .. } => {
                let id = format!("elicitation-{}", nonce.0);
                // URL outcomes carry no answers, so they leave no row.
                if answers.is_empty() || self.row_ids.contains(&id) {
                    return Vec::new();
                }
                let text = answers
                    .iter()
                    .map(|a| format!("{}: {}", a.question, a.answer))
                    .collect::<Vec<_>>()
                    .join("\n");
                let mut row = self.grouped_row(id, TranscriptRowKind::ElicitationAnswered, text);
                row.elicitation_answers = answers.clone();
                vec![self.append(row)]
            }
            Event::Stopped { .. } => {
                let empty = self.turn_active && !self.turn_has_output;
                let mut deltas = self.sweep_open_tools(seq);
                // Some slash commands produce neither a chunk nor a tool call.
                if empty {
                    deltas.push(self.push(
                        format!("empty-{seq}"),
                        TranscriptRowKind::EmptyOutput,
                        "Command produced no output.".to_string(),
                    ));
                }
                self.turn_active = false;
                deltas
            }
            // The failure itself is the turn's visible product, so no empty-output notice.
            Event::AgentStartupError { message, .. } => {
                let mut deltas = self.sweep_open_tools(seq);
                self.turn_active = false;
                self.turn_has_output = true;
                deltas.push(self.notice(seq, format!("agent startup failed: {message}")));
                deltas
            }
            // A dedicated remediation screen renders this, so the timeline stays quiet.
            Event::IncompatibleAgent { .. } => {
                let deltas = self.sweep_open_tools(seq);
                self.turn_active = false;
                deltas
            }
            Event::AgentSwitched { from, to, reason } => {
                let mut deltas = self.sweep_open_tools(seq);
                // Clients render the handoff with the session_cleared divider.
                deltas.push(self.push(
                    format!("agent-switched-{seq}"),
                    TranscriptRowKind::SessionCleared,
                    format!("Switched structured view agent from {from} to {to} ({reason})."),
                ));
                deltas
            }
            Event::SessionCleared => vec![self.push(
                format!("cleared-{seq}"),
                TranscriptRowKind::SessionCleared,
                "Conversation cleared, the model no longer remembers earlier turns.".to_string(),
            )],
            Event::ConversationCompacted => {
                self.turn_has_output = true;
                vec![self.push(
                    format!("compacted-{seq}"),
                    TranscriptRowKind::Compacted,
                    "Conversation compacted; earlier turns above are summarised in the model's \
                     context."
                        .to_string(),
                )]
            }
            Event::ConversationCompactionSummary {
                compaction_id,
                text,
            } => {
                // Kept even when empty (clients hide it), so a later summary
                // lands beside its divider.
                let id = format!("compaction-summary-{compaction_id}");
                match self.rows.iter().position(|r| r.id == id) {
                    Some(i) => {
                        self.rows[i].text = text.clone();
                        vec![patch(&self.rows[i])]
                    }
                    None => vec![self.push(id, TranscriptRowKind::CompactionSummary, text.clone())],
                }
            }
            Event::SessionContextReset { reason } => {
                let has_prior_prompt = self.rows.iter().any(|r| {
                    matches!(
                        r.kind,
                        TranscriptRowKind::UserPrompt | TranscriptRowKind::UserDiffComments
                    )
                });
                if !has_prior_prompt
                    && (reason.is_empty() || reason.starts_with(LOAD_FAILED_PREFIX))
                {
                    return Vec::new();
                }
                let text = if reason.is_empty() {
                    "Conversation context reset; agent transcript was unavailable.".to_string()
                } else {
                    reason.clone()
                };
                self.turn_has_output = true;
                vec![self.push(
                    format!("reset-{seq}"),
                    TranscriptRowKind::ContextReset,
                    text,
                )]
            }
            Event::PromptRuntimeError { message, .. } => {
                self.turn_has_output = true;
                vec![self.notice(seq, format!("prompt failed: {message}"))]
            }
            Event::ModeSwitchFailed { mode_id, reason } => vec![self.notice(
                seq,
                format!("mode switch to \"{mode_id}\" failed: {reason}"),
            )],
            Event::SessionNotice {
                severity,
                title,
                description,
                key,
            } => {
                self.turn_has_output = true;
                let id = notice_id(key.as_deref(), seq);
                let text = session_notice_text(severity, title, description);
                match self.rows.iter().position(|r| r.id == id) {
                    Some(i) => {
                        self.rows[i].text = text;
                        vec![patch(&self.rows[i])]
                    }
                    None => vec![self.push(id, TranscriptRowKind::Advisory, text)],
                }
            }
            Event::RateLimitAutoResumed { resets_at, manual } => {
                let how = if *manual { "resumed" } else { "auto-resumed" };
                vec![self.notice(seq, format!("{how} at {resets_at} after rate-limit park"))]
            }
            Event::ConversationSummary { text, .. } => vec![self.push(
                format!("summary-{seq}"),
                TranscriptRowKind::Summary,
                text.clone(),
            )],
            Event::ThinkingStarted => {
                self.turn_active = true;
                self.turn_has_output = true;
                Vec::new()
            }
            Event::PromptCapabilities { steering, .. } => {
                self.steering = *steering;
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn track_tool_start(&mut self, id: &str, reopen_terminal: bool) {
        let moved = match self.tools.get_full_mut(id) {
            Some((index, _, tool @ ToolLifecycle::Buffered(_))) => {
                let output = tool.finish();
                *tool = ToolLifecycle::Open(output);
                Some(index)
            }
            Some((index, _, tool @ ToolLifecycle::Terminal(_))) if reopen_terminal => {
                *tool = ToolLifecycle::Open(BufferedToolOutput::default());
                Some(index)
            }
            Some(_) => None,
            None => {
                self.tools.insert(
                    id.to_owned(),
                    ToolLifecycle::Open(BufferedToolOutput::default()),
                );
                None
            }
        };
        if let Some(index) = moved {
            self.tools.move_index(index, self.tools.len() - 1);
        }
    }

    fn buffer_tool_output(&mut self, id: &str, content: &str) {
        if self.elicitation_tool_ids.contains(id) {
            return;
        }
        match self.tools.get_mut(id) {
            Some(
                ToolLifecycle::Buffered(output)
                | ToolLifecycle::Open(output)
                | ToolLifecycle::Terminal(output),
            ) => {
                output.first_seq.get_or_insert(self.last_seq);
                output.text.clear();
                output.text.push_str(content);
            }
            None => {
                self.tools.insert(
                    id.to_owned(),
                    ToolLifecycle::Buffered(BufferedToolOutput {
                        first_seq: Some(self.last_seq),
                        text: content.to_owned(),
                    }),
                );
            }
        }
    }

    fn finish_tool(&mut self, id: &str) -> String {
        match self.tools.get_mut(id) {
            Some(tool) => tool.finish().text,
            None => {
                self.tools.insert(
                    id.to_owned(),
                    ToolLifecycle::Terminal(BufferedToolOutput::default()),
                );
                String::new()
            }
        }
    }

    fn on_tool_started(&mut self, tool_call: &ToolCall) -> Vec<TranscriptDelta> {
        if self.elicitation_tool_ids.contains(&tool_call.id) {
            return Vec::new();
        }
        self.track_tool_start(&tool_call.id, true);
        self.tool_start_seq
            .insert(tool_call.id.clone(), self.last_seq);
        self.turn_has_output = true;
        let Some(idx) = self.find_tool_start(&tool_call.id) else {
            return vec![self.append(tool_start_row(tool_call.clone()))];
        };
        let row = &mut self.rows[idx];
        let merged = merge_tool_start(row.tool.as_ref().unwrap_or(tool_call), tool_call);
        row.text = merged.name.clone();
        row.at = merged.started_at;
        row.tool = Some(merged);
        vec![patch(row)]
    }

    fn on_tool_updated(
        &mut self,
        tool_call_id: &str,
        title: Option<&str>,
        args_preview: Option<&str>,
        prompt: Option<&str>,
        started_at: Option<Timestamp>,
        diffs: Option<&[DiffPreview]>,
    ) -> Vec<TranscriptDelta> {
        if self.elicitation_tool_ids.contains(tool_call_id)
            || (matches!(
                self.tools.get(tool_call_id),
                Some(ToolLifecycle::Terminal(_))
            ) && self.find_tool_start(tool_call_id).is_none())
        {
            return Vec::new();
        }
        // A non-empty diff list replaces wholesale; none or empty keeps earlier diffs.
        let diffs = diffs.filter(|d| !d.is_empty());
        let synthesized = self.ensure_tool_start(
            tool_call_id,
            title,
            args_preview,
            prompt,
            started_at.unwrap_or_else(Timestamp::now),
            diffs,
        );
        if !synthesized.is_empty() {
            return synthesized;
        }
        let idx = self
            .find_tool_start(tool_call_id)
            .expect("tool_start present");
        let row = &mut self.rows[idx];
        if let Some(title) = title {
            row.text = title.to_string();
        }
        if let Some(tool) = row.tool.as_mut() {
            if let Some(title) = title {
                tool.name = title.to_string();
            }
            if let Some(args_preview) = args_preview {
                if prompt.is_some() || !args_preview.ends_with(ARGS_CUT_MARKER) {
                    tool.prompt = prompt.map(str::to_string);
                }
                tool.args_preview = args_preview.to_string();
            }
            if let Some(started_at) = started_at {
                tool.started_at = started_at;
            }
            if let Some(diffs) = diffs {
                tool.diffs = diffs.to_vec();
            }
        }
        vec![patch(row)]
    }

    /// Synthesize a `tool_start` for a call first seen by a later frame, so a card renders.
    fn ensure_tool_start(
        &mut self,
        tool_call_id: &str,
        name: Option<&str>,
        args_preview: Option<&str>,
        prompt: Option<&str>,
        started_at: Timestamp,
        diffs: Option<&[DiffPreview]>,
    ) -> Vec<TranscriptDelta> {
        if self.find_tool_start(tool_call_id).is_some() {
            return Vec::new();
        }
        self.track_tool_start(tool_call_id, false);
        self.turn_has_output = true;
        let tool = ToolCall {
            prompt: prompt.map(str::to_string),
            id: tool_call_id.to_string(),
            name: name
                .filter(|n| !n.is_empty())
                .unwrap_or(PLACEHOLDER_TOOL_NAME)
                .to_string(),
            kind: "other".to_string(),
            args_preview: args_preview.unwrap_or_default().to_string(),
            started_at,
            parent_tool_call_id: None,
            memory_recall: None,
            diffs: diffs.map(<[_]>::to_vec).unwrap_or_default(),
        };
        vec![self.append(tool_start_row(tool))]
    }

    fn completion_row(
        &mut self,
        seq: u64,
        tool_call_id: &str,
        is_error: bool,
        content: &str,
    ) -> TranscriptRow {
        // Completion content wins, then streamed output, then a status word.
        let buffered = self.finish_tool(tool_call_id);
        let text = if !content.is_empty() {
            content.to_string()
        } else if !buffered.is_empty() {
            buffered
        } else if is_error {
            "tool failed".to_string()
        } else {
            "completed".to_string()
        };
        // Adapters can reuse a tool call id after reconnecting; keep row ids unique.
        let base_id = format!("done-{tool_call_id}");
        let row_id = if self.row_ids.contains(&base_id) {
            format!("{base_id}-{seq}")
        } else {
            base_id
        };
        let kind = if is_error {
            TranscriptRowKind::ToolError
        } else {
            TranscriptRowKind::ToolComplete
        };
        let mut row = TranscriptRow::new(row_id, format!("tool-{tool_call_id}"), kind, text);
        row.tool_call_id = Some(tool_call_id.to_string());
        row
    }

    /// Close every `tool_start` without a terminal row with a `tool_stopped`
    /// carrying any buffered output.
    fn sweep_open_tools(&mut self, seq: u64) -> Vec<TranscriptDelta> {
        let now = Timestamp::now();
        let mut deltas = Vec::new();
        for index in 0..self.tools.len() {
            let (id, tool) = self.tools.get_index_mut(index).expect("tool index");
            if !matches!(tool, ToolLifecycle::Open(_)) {
                if matches!(tool, ToolLifecycle::Buffered(_)) {
                    if let Some(output) = tool.finish().into_unfinished(id) {
                        self.retained_orphans.push(output);
                    }
                }
                continue;
            }
            let buffered = tool.finish().text;
            let id = id.clone();
            if self.prior_rows_unseen {
                deltas.extend(self.ensure_tool_start(&id, None, None, None, now, None));
            }
            let mut row = TranscriptRow::new(
                format!("stopped-{id}-{seq}"),
                format!("tool-{id}"),
                TranscriptRowKind::ToolStopped,
                buffered,
            );
            row.at = now;
            row.tool_call_id = Some(id);
            deltas.push(self.append(row));
        }
        deltas
    }

    fn remove_rows_for_tool(&mut self, tool_call_id: &str) -> Vec<TranscriptDelta> {
        let mut removed = Vec::new();
        self.rows.retain(|r| {
            let keep = r.tool_call_id.as_deref() != Some(tool_call_id);
            if !keep {
                removed.push(TranscriptDelta::Remove(r.id.clone()));
            }
            keep
        });
        if !removed.is_empty() {
            self.row_ids = self.rows.iter().map(|r| r.id.clone()).collect();
        }
        removed
    }

    fn append(&mut self, row: TranscriptRow) -> TranscriptDelta {
        self.row_ids.insert(row.id.clone());
        self.row_seq.insert(row.id.clone(), self.last_seq);
        self.rows.push(row.clone());
        TranscriptDelta::Append(row)
    }

    fn grouped_row(&mut self, id: String, kind: TranscriptRowKind, text: String) -> TranscriptRow {
        TranscriptRow::new(id, group_at(self.last_seq), kind, text)
    }

    /// Append a row in its own fresh group.
    fn push(&mut self, id: String, kind: TranscriptRowKind, text: String) -> TranscriptDelta {
        let row = self.grouped_row(id, kind, text);
        self.append(row)
    }

    fn notice(&mut self, seq: u64, text: String) -> TranscriptDelta {
        self.push(format!("notice-{seq}"), TranscriptRowKind::Notice, text)
    }

    /// Every event but a chunk of its kind ends the open message or thought.
    fn close_groups(&mut self, event: &Event) {
        if !matches!(event, Event::AgentMessageChunk { .. }) {
            self.open_message_group = None;
        }
        if !matches!(event, Event::AgentThoughtChunk { .. }) {
            self.open_thought_group = None;
        }
    }

    /// Track a message chunk; returns its group and whether it starts a new message.
    fn message_chunk(&mut self, text: &str, message_id: &Option<String>) -> (String, bool) {
        // Chunks without an id keep joining whatever message is open, except a quota
        // notice after Agent text, which would glue onto its last sentence. The matcher
        // takes only a whole notice, so an ordinary chunk never splits.
        let quota_notice = self.turn_has_message_text && rate_limit_from_agent_text(text).is_some();
        let message_start = quota_notice
            || (message_id.is_some()
                && self.last_message_id.is_some()
                && self.last_message_id != *message_id);
        if message_id.is_some() {
            self.last_message_id = message_id.clone();
        }
        self.turn_has_message_text |= !text.trim().is_empty();
        if message_start {
            self.open_message_group = None;
        }
        let seq = self.last_seq;
        let group = self.open_message_group.get_or_insert_with(|| group_at(seq));
        (group.clone(), message_start)
    }

    /// Track a thought chunk; returns its group and whether it starts a thought,
    /// or `None` for a blank chunk that opens none.
    fn thought_chunk(&mut self, text: &str, message_id: &Option<String>) -> Option<(String, bool)> {
        let new_thought = message_id.is_some()
            && self.last_thought_id.is_some()
            && self.last_thought_id != *message_id;
        if new_thought {
            self.open_thought_group = None;
            self.thought_start_pending = true;
        }
        if message_id.is_some() {
            self.last_thought_id = message_id.clone();
        }
        if text.trim().is_empty() && self.open_thought_group.is_none() {
            return None;
        }
        let seq = self.last_seq;
        let group = self.open_thought_group.get_or_insert_with(|| group_at(seq));
        Some((
            group.clone(),
            std::mem::take(&mut self.thought_start_pending),
        ))
    }

    fn begin_turn(&mut self) {
        self.last_message_id = None;
        self.turn_has_message_text = false;
        self.last_thought_id = None;
        self.thought_start_pending = false;
        let steered_continuation = self.turn_active && self.steering;
        self.turn_active = true;
        if !steered_continuation {
            self.turn_has_output = false;
        }
    }

    fn find_tool_start(&self, tool_call_id: &str) -> Option<usize> {
        self.rows.iter().position(|r| {
            r.kind == TranscriptRowKind::ToolStart
                && r.tool_call_id.as_deref() == Some(tool_call_id)
        })
    }
}

impl TranscriptRow {
    fn new(id: String, group_id: String, kind: TranscriptRowKind, text: String) -> Self {
        Self {
            id,
            group_id,
            kind,
            at: Timestamp::now(),
            text,
            tool_call_id: None,
            tool: None,
            output: Vec::new(),
            attachments: Vec::new(),
            origin_plugin: None,
            origin_session: None,
            merged_prompt_ids: Vec::new(),
            diff_comments: None,
            elicitation_answers: Vec::new(),
            async_subagent: false,
            message_start: false,
        }
    }
}

/// The group an event at `seq` opens. No event opens two.
fn group_at(seq: u64) -> String {
    format!("g{seq}")
}

fn tool_start_row(tool: ToolCall) -> TranscriptRow {
    let mut row = TranscriptRow::new(
        format!("start-{}", tool.id),
        format!("tool-{}", tool.id),
        TranscriptRowKind::ToolStart,
        tool.name.clone(),
    );
    row.at = tool.started_at;
    row.tool_call_id = Some(tool.id.clone());
    row.tool = Some(tool);
    row
}

fn patch(row: &TranscriptRow) -> TranscriptDelta {
    TranscriptDelta::Patch {
        id: row.id.clone(),
        row: row.clone(),
    }
}

/// Name of a tool start synthesized from a late frame that carried none.
const PLACEHOLDER_TOOL_NAME: &str = "tool call";

/// Merge a repeated `ToolCallStarted` without letting a sparser frame clobber richer data.
pub(crate) fn merge_tool_start(prev: &ToolCall, incoming: &ToolCall) -> ToolCall {
    let pick = |use_incoming: bool, incoming: &String, prev: &String| {
        (if use_incoming { incoming } else { prev }).clone()
    };
    ToolCall {
        id: incoming.id.clone(),
        name: pick(!incoming.name.is_empty(), &incoming.name, &prev.name),
        kind: pick(
            !incoming.kind.is_empty() && incoming.kind != "other",
            &incoming.kind,
            &prev.kind,
        ),
        args_preview: pick(
            !incoming.args_preview.trim().is_empty(),
            &incoming.args_preview,
            &prev.args_preview,
        ),
        // A repeat that carries no `prompt` of its own (sparse, or bookkeeping-only
        // args) keeps the earlier one; a repeat with its own prompt replaces it.
        prompt: incoming.prompt.clone().or_else(|| {
            let restates = incoming.args_preview.contains(r#""prompt""#);
            prev.prompt.clone().filter(|_| !restates)
        }),
        started_at: incoming.started_at.max(prev.started_at),
        parent_tool_call_id: incoming
            .parent_tool_call_id
            .clone()
            .or_else(|| prev.parent_tool_call_id.clone()),
        memory_recall: incoming
            .memory_recall
            .clone()
            .or_else(|| prev.memory_recall.clone()),
        diffs: (if incoming.diffs.is_empty() {
            &prev.diffs
        } else {
            &incoming.diffs
        })
        .clone(),
    }
}

/// Reconcile one server-folded row into a client's rows by id, merging a
/// repeated tool start (the twin of the web's `mergeServerRows` step).
pub(crate) fn upsert_transcript_row(rows: &mut Vec<TranscriptRow>, incoming: TranscriptRow) {
    let Some(idx) = rows.iter().position(|r| r.id == incoming.id) else {
        if let Some(start) = placeholder_start(&incoming) {
            if !rows.iter().any(|r| r.id == start.id) {
                rows.push(start);
            }
        }
        rows.push(incoming);
        return;
    };
    let row = merge_into(&rows[idx], incoming);
    rows[idx] = row;
}

/// [`upsert_transcript_row`] for a whole snapshot: one id index for the rows
/// already held, so merging N rows costs one scan instead of N. A connect
/// replays the session's entire transcript, so the per-row scan made every
/// structured mount quadratic in the session's length.
pub(crate) fn merge_transcript_rows(
    rows: &mut Vec<TranscriptRow>,
    incoming: impl IntoIterator<Item = TranscriptRow>,
) {
    use std::collections::HashMap;

    let mut index: HashMap<String, usize> = HashMap::with_capacity(rows.len());
    for (idx, row) in rows.iter().enumerate() {
        // `position` finds the first of a repeated id, so the index keeps it.
        index.entry(row.id.clone()).or_insert(idx);
    }
    for incoming in incoming {
        match index.get(incoming.id.as_str()).copied() {
            // A repeated id, whether it was held already or earlier in this
            // same batch, keeps its first position, as the per-row upsert does.
            Some(idx) => rows[idx] = merge_into(&rows[idx], incoming),
            None => {
                if let Some(start) = placeholder_start(&incoming) {
                    if !index.contains_key(&start.id) {
                        index.insert(start.id.clone(), rows.len());
                        rows.push(start);
                    }
                }
                index.insert(incoming.id.clone(), rows.len());
                rows.push(incoming);
            }
        }
    }
}

/// The start a client gives a terminal row whose start it may not hold, as the
/// server does for a completion without one: a resume after a reset sends only
/// the terminal of a tool whose start sat below the reset's rows.
fn placeholder_start(row: &TranscriptRow) -> Option<TranscriptRow> {
    if !matches!(
        row.kind,
        TranscriptRowKind::ToolComplete
            | TranscriptRowKind::ToolError
            | TranscriptRowKind::ToolStopped
    ) {
        return None;
    }
    let id = row.tool_call_id.clone()?;
    Some(tool_start_row(ToolCall {
        prompt: None,
        id,
        name: PLACEHOLDER_TOOL_NAME.to_string(),
        kind: "other".to_string(),
        args_preview: String::new(),
        started_at: row.at,
        parent_tool_call_id: None,
        memory_recall: None,
        diffs: Vec::new(),
    }))
}

/// Insert an older page's rows in front of `rows`, in page order. A held tool
/// start takes the older page's real start time and richer data. It stays put
/// when it has that start time already or a held row that stays before it also
/// precedes it in the older page, as in a page overlapping the held rows;
/// otherwise it is a placeholder the newer page synthesized, and moves to its
/// older page position. Any other repeat keeps the held row where it is.
pub(crate) fn prepend_transcript_rows(rows: &mut Vec<TranscriptRow>, older: Vec<TranscriptRow>) {
    use std::collections::{HashMap, HashSet};

    let mut seen = HashSet::new();
    let older: Vec<_> = older
        .into_iter()
        .filter(|row| seen.insert(row.id.clone()))
        .collect();
    let page_pos: HashMap<String, usize> = older
        .iter()
        .enumerate()
        .map(|(pos, row)| (row.id.clone(), pos))
        .collect();
    let mut held = HashSet::new();
    let mut moved: HashMap<usize, (usize, TranscriptRow)> = HashMap::new();
    let mut merged_in_place = Vec::new();
    // Lowest older page position of a held row that stays.
    let mut anchor = usize::MAX;
    for (idx, prev) in rows.iter().enumerate() {
        let Some(&pos) = page_pos.get(&prev.id) else {
            continue;
        };
        if !held.insert(prev.id.clone()) {
            continue;
        }
        let (TranscriptRowKind::ToolStart, Some(prev_tool), Some(start)) =
            (&prev.kind, prev.tool.as_ref(), older[pos].tool.as_ref())
        else {
            anchor = anchor.min(pos);
            continue;
        };
        let stays = anchor < pos
            || (prev_tool.started_at == start.started_at
                && prev_tool.name != PLACEHOLDER_TOOL_NAME);
        // The placeholder carries the completion time, which would zero the duration.
        let mut merged = merge_tool_start(prev_tool, start);
        merged.started_at = start.started_at;
        let mut row = prev.clone();
        row.text = merged.name.clone();
        row.at = merged.started_at;
        row.tool = Some(merged);
        if stays {
            merged_in_place.push((idx, row));
        } else {
            moved.insert(pos, (idx, row));
        }
    }
    for (idx, row) in merged_in_place {
        rows[idx] = row;
    }
    let front: Vec<_> = older
        .into_iter()
        .enumerate()
        .filter_map(|(pos, row)| match moved.remove(&pos) {
            Some((idx, merged)) => Some((Some(idx), merged)),
            None => (!held.contains(&row.id)).then_some((None, row)),
        })
        .collect();
    let gone: HashSet<usize> = front.iter().filter_map(|(idx, _)| *idx).collect();
    let mut idx = 0;
    rows.retain(|_| {
        idx += 1;
        !gone.contains(&(idx - 1))
    });
    rows.splice(0..0, front.into_iter().map(|(_, row)| row));
}

/// The row to store for `incoming`: itself, or an existing row updated from a
/// repeated tool start, which carries richer data than the repeat does.
fn merge_into(prev: &TranscriptRow, incoming: TranscriptRow) -> TranscriptRow {
    if prev.kind == TranscriptRowKind::ToolStart && incoming.kind == TranscriptRowKind::ToolStart {
        if let (Some(prev_tool), Some(inc_tool)) = (prev.tool.as_ref(), incoming.tool.as_ref()) {
            // A synthesized start has neither the name nor the start time.
            let mut inc_tool = inc_tool.clone();
            if inc_tool.name == PLACEHOLDER_TOOL_NAME {
                inc_tool.name.clear();
                inc_tool.started_at = prev_tool.started_at;
            }
            let merged = merge_tool_start(prev_tool, &inc_tool);
            let mut row = prev.clone();
            row.text = merged.name.clone();
            row.at = merged.started_at;
            row.tool = Some(merged);
            return row;
        }
    }
    incoming
}

/// Replace the row with `row.id` by the server's full row, appending when absent.
pub(crate) fn patch_transcript_row(rows: &mut Vec<TranscriptRow>, row: TranscriptRow) {
    match rows.iter().position(|r| r.id == row.id) {
        Some(idx) => rows[idx] = row,
        None => rows.push(row),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::approvals::Nonce;
    use crate::acp::elicitations::{Elicitation, ElicitationOutcome};
    use crate::acp::state::test_support::{chunk, prompt, stopped};
    use crate::acp::state::MemoryRecall;
    use crate::daemon::PromptAttachmentKind;

    fn at(secs: i64) -> Timestamp {
        Timestamp::from_unix_secs(secs).expect("valid ts")
    }

    fn tool(id: &str, name: &str) -> ToolCall {
        ToolCall {
            prompt: None,
            id: id.into(),
            name: name.into(),
            kind: "execute".into(),
            args_preview: "{}".into(),
            started_at: at(100),
            parent_tool_call_id: None,
            memory_recall: None,
            diffs: Vec::new(),
        }
    }

    #[test]
    fn a_repeated_start_keeps_the_full_prompt_unless_it_restates_a_prompt() {
        let mut prev = tool("t", "Task");
        prev.args_preview = r#"{"prompt":"cut"#.into();
        prev.prompt = Some("full prompt".into());
        let mut sparse = tool("t", "Task");
        sparse.args_preview = String::new();
        assert_eq!(
            merge_tool_start(&prev, &sparse).prompt.as_deref(),
            Some("full prompt")
        );
        let mut changed = tool("t", "Task");
        changed.args_preview = r#"{"prompt":"other"}"#.into();
        assert_eq!(merge_tool_start(&prev, &changed).prompt, None);
        let mut bookkeeping = tool("t", "Task");
        bookkeeping.args_preview = r#"{"_aoe_title":"external_directory"}"#.into();
        assert_eq!(
            merge_tool_start(&prev, &bookkeeping).prompt.as_deref(),
            Some("full prompt")
        );
    }

    /// A batch merge is the per-row upsert the snapshot path used, in the same
    /// order: repeats inside one batch and against rows already held land in
    /// their first position, and a repeated tool start still merges.
    #[test]
    fn a_merged_snapshot_matches_upserting_each_row_in_turn() {
        let start = |id: &str, prompt: Option<&str>| {
            let mut row = TranscriptRow::new(
                format!("start-{id}"),
                format!("tool-{id}"),
                TranscriptRowKind::ToolStart,
                "Task".into(),
            );
            let mut call = tool(id, "Task");
            call.prompt = prompt.map(str::to_owned);
            row.tool = Some(call);
            row
        };
        let message = |id: &str, text: &str| {
            TranscriptRow::new(
                id.into(),
                format!("g-{id}"),
                TranscriptRowKind::Message,
                text.into(),
            )
        };

        let mut held = vec![message("m-1", "one"), start("a", Some("full prompt"))];
        let batch = vec![
            message("m-1", "one, replaced"),
            message("m-2", "two"),
            start("a", None),
            message("m-2", "two, again"),
            message("m-3", "three"),
        ];

        let mut sequential = held.clone();
        for row in batch.clone() {
            upsert_transcript_row(&mut sequential, row);
        }
        merge_transcript_rows(&mut held, batch);

        assert_eq!(held, sequential);
        assert_eq!(
            held.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            ["m-1", "start-a", "m-2", "m-3"],
            "an id keeps the position it first landed in"
        );
        assert_eq!(
            held[1].tool.as_ref().and_then(|t| t.prompt.as_deref()),
            Some("full prompt"),
            "a sparse repeat keeps the richer tool start"
        );
    }

    #[test]
    fn an_update_keeps_the_stored_prompt_only_while_the_preview_stays_cut() {
        let mut start = tool("t", "Task");
        start.args_preview = "{\"prompt\":\"cut\u{2026}[truncated]".into();
        start.prompt = Some("full prompt".into());
        let m = fold([
            started(start.clone()),
            updated("t", None, Some(&start.args_preview), None),
        ]);
        assert_eq!(
            tool_of(&m, "start-t").prompt.as_deref(),
            Some("full prompt"),
            "a deduplicated repeat of the cut call"
        );

        let m = fold([
            started(start),
            updated("t", None, Some(r#"{"prompt":"B"}"#), None),
        ]);
        assert_eq!(
            tool_of(&m, "start-t").prompt,
            None,
            "an explicit short replacement drops the old prompt"
        );
    }

    fn started(tool_call: ToolCall) -> Event {
        Event::ToolCallStarted { tool_call }
    }

    fn completed(id: &str, is_error: bool, content: &str) -> Event {
        Event::ToolCallCompleted {
            tool_call_id: id.into(),
            is_error,
            content: content.into(),
            output: Vec::new(),
            completed_at: at(200),
            async_subagent: false,
        }
    }

    fn updated(
        id: &str,
        title: Option<&str>,
        args: Option<&str>,
        diffs: Option<Vec<DiffPreview>>,
    ) -> Event {
        Event::ToolCallUpdated {
            prompt: None,
            tool_call_id: id.into(),
            title: title.map(Into::into),
            args_preview: args.map(Into::into),
            started_at: None,
            diffs,
        }
    }

    fn content(id: &str, text: &str) -> Event {
        Event::ToolCallContent {
            tool_call_id: id.into(),
            content: text.into(),
        }
    }

    fn elicitation_requested(tool_call_id: &str) -> Event {
        Event::ElicitationRequested {
            elicitation: Elicitation {
                nonce: Nonce("e-1".into()),
                message: "Pick one".into(),
                title: None,
                description: None,
                tool_call_id: Some(tool_call_id.into()),
                kind: ElicitationKind::Form {
                    questions: Vec::new(),
                },
                requested_at: at(50),
                resolved: None,
            },
        }
    }

    fn fold(events: impl IntoIterator<Item = Event>) -> TranscriptModel {
        let mut m = TranscriptModel::new();
        for (i, e) in events.into_iter().enumerate() {
            m.apply_event(i as u64 + 1, &e);
        }
        m
    }

    /// Wall-clock row times dropped, so two folds of one log compare equal.
    fn masked(value: impl Serialize) -> serde_json::Value {
        fn strip(value: &mut serde_json::Value) {
            match value {
                serde_json::Value::Object(map) => {
                    map.remove("at");
                    map.values_mut().for_each(strip);
                }
                serde_json::Value::Array(items) => items.iter_mut().for_each(strip),
                _ => {}
            }
        }
        let mut value = serde_json::to_value(value).unwrap();
        strip(&mut value);
        value
    }

    /// Observing `(from, since]` and applying `(since, end]` of `log`.
    fn resume(
        mut model: TranscriptModel,
        log: &[Event],
        from: usize,
        since: usize,
    ) -> (TranscriptModel, Vec<TranscriptDelta>) {
        let mut deltas = Vec::new();
        for (seq, event) in (1..).zip(log).skip(from) {
            if seq <= since as u64 {
                model.observe_prior(seq, event);
            } else {
                deltas.extend(model.apply_event(seq, event));
            }
        }
        (model, deltas)
    }

    fn chunk_groups(rows: &[TranscriptRow]) -> Vec<(String, String, bool)> {
        rows.iter()
            .filter(|r| {
                matches!(
                    r.kind,
                    TranscriptRowKind::Message | TranscriptRowKind::Thinking
                )
            })
            .map(|r| (r.id.clone(), r.group_id.clone(), r.message_start))
            .collect()
    }

    /// A model restored from a stored prefix at any `c <= since` renders the
    /// rest of the log exactly as one that observed everything up to `since`.
    #[test]
    fn a_restored_prefix_resumes_every_split_like_a_fold_from_the_start() {
        let mut link = elicitation_requested("oauth");
        let Event::ElicitationRequested { elicitation } = &mut link else {
            unreachable!()
        };
        elicitation.nonce = Nonce("e-2".into());
        elicitation.kind = ElicitationKind::Url {
            url: "https://example.com/auth".into(),
            elicitation_id: "el-2".into(),
        };
        let message = |text: &str, id: Option<&str>| Event::AgentMessageChunk {
            text: text.into(),
            message_id: id.map(Into::into),
        };
        let log = [
            prompt("one"),
            message("hi", Some("m-1")),
            message("there", Some("m-1")),
            Event::AgentThoughtChunk {
                text: "hmm".into(),
                message_id: Some("th-1".into()),
            },
            Event::AgentThoughtChunk {
                text: "more".into(),
                message_id: Some("th-1".into()),
            },
            Event::AgentThoughtChunk {
                text: "next".into(),
                message_id: Some("th-2".into()),
            },
            started(tool("span", "Bash")),
            content("span", "partial"),
            started(tool("reuse", "Read")),
            completed("reuse", false, "first"),
            content("orphan", "orphan text"),
            elicitation_requested("ask"),
            started(tool("ask", "AskUserQuestion")),
            link,
            started(tool("oauth", "Authorize")),
            stopped("end_turn"),
            prompt("two"),
            Event::ElicitationResolved {
                nonce: Nonce("e-1".into()),
                outcome: ElicitationOutcome::Accepted,
                answers: Vec::new(),
            },
            completed("ask", false, ""),
            started(tool("reuse", "Read")),
            content("span", "late"),
            completed("span", false, "done"),
            message("again", Some("m-2")),
            Event::AgentSwitched {
                from: "claude".into(),
                to: "codex".into(),
                reason: "rate_limit".into(),
            },
            prompt("three"),
            completed("reuse", true, "second"),
            message("x", None),
            message("y", None),
            message("z", Some("m-3")),
            stopped("end_turn"),
        ];
        for since in 0..=log.len() {
            let (expected, expected_deltas) = resume(TranscriptModel::new(), &log, 0, since);
            for c in 0..=since {
                let (prefix, _) = resume(TranscriptModel::new(), &log[..c], 0, c);
                let state = prefix.prefix_state();
                let stored: TranscriptPrefixState =
                    serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
                assert_eq!(stored, state, "c {c}: round trip");
                let restored = TranscriptModel::from_prefix(stored);
                assert_eq!(restored.prefix_state(), state, "c {c}: restore");
                let (model, deltas) = resume(restored, &log, c, since);
                let case = format!("c {c}, since {since}");
                assert_eq!(masked(&deltas), masked(&expected_deltas), "{case}");
                assert_eq!(masked(model.rows()), masked(expected.rows()), "{case}");
                assert_eq!(model.prefix_state(), expected.prefix_state(), "{case}");
                let from_grouping = TranscriptModel::from_grouping(prefix.grouping(), c as u64);
                let (grouped, _) = resume(from_grouping, &log, c, since);
                assert_eq!(
                    chunk_groups(grouped.rows()),
                    chunk_groups(expected.rows()),
                    "{case}: grouping"
                );
            }
        }
    }

    /// A row has the group and start a full fold gives it in a model seeded at
    /// any rung, so rows stitched across the rung neither split a message or
    /// thought nor merge two.
    #[test]
    fn a_seeded_model_keeps_the_group_ids_of_a_full_fold() {
        let message = |text: &str, id: Option<&str>| Event::AgentMessageChunk {
            text: text.into(),
            message_id: id.map(Into::into),
        };
        let thought = |text: &str, id: Option<&str>| Event::AgentThoughtChunk {
            text: text.into(),
            message_id: id.map(Into::into),
        };
        let (a, b) = (Some("m-a"), Some("m-b"));
        let logs = [
            vec![
                prompt("go"),
                message("x", a),
                message("y", a),
                message("z", a),
            ],
            vec![message("x", None), message("y", None), message("z", None)],
            // Two messages back to back, the first a fold's first group.
            vec![
                message("w", a),
                message("x", a),
                message("y", b),
                message("z", b),
            ],
            vec![
                message("x", None),
                Event::ThinkingStarted,
                message("y", None),
            ],
            vec![
                prompt("go"),
                thought("w", Some("t-a")),
                thought("x", Some("t-a")),
                thought(" ", Some("t-b")),
                thought("y", Some("t-b")),
                thought("z", Some("t-b")),
                message("m", None),
            ],
        ];
        for log in logs {
            let full = fold(log.clone());
            let groups = |rows: &[TranscriptRow]| -> Vec<(String, String, bool)> {
                rows.iter()
                    .map(|r| (r.id.clone(), r.group_id.clone(), r.message_start))
                    .collect()
            };
            for c in 0..=log.len() {
                let (prefix, _) = resume(TranscriptModel::new(), &log[..c], 0, c);
                let seeded = TranscriptModel::from_prefix(prefix.prefix_state());
                let (seeded, _) = resume(seeded, &log, c, c);
                let below = fold(log[..c].to_vec());
                let stitched: Vec<_> = below.rows().iter().chain(seeded.rows()).cloned().collect();
                assert_eq!(groups(&stitched), groups(full.rows()), "c {c}: {log:?}");
                let (grouped, _) = resume(
                    TranscriptModel::from_grouping(prefix.grouping(), c as u64),
                    &log,
                    c,
                    c,
                );
                let stitched: Vec<_> = below.rows().iter().chain(grouped.rows()).cloned().collect();
                assert_eq!(
                    groups(&stitched),
                    groups(full.rows()),
                    "c {c}: from grouping: {log:?}"
                );
            }
        }
    }

    /// A model seeded at any rung renders the rows after it as a full fold from seq 0 does,
    /// including the empty-output notice around a steered prompt.
    #[test]
    fn a_seeded_model_renders_the_rows_after_its_rung_like_a_full_fold() {
        let thought = |text: &str, id: Option<&str>| Event::AgentThoughtChunk {
            text: text.into(),
            message_id: id.map(Into::into),
        };
        let caps = Event::PromptCapabilities {
            image: false,
            audio: false,
            embedded_context: false,
            load_session: None,
            steering: true,
        };
        let steered = |output: Event| {
            vec![
                caps.clone(),
                prompt("read src/acp"),
                output,
                prompt("just acp_client.rs"),
                stopped("prompt_complete"),
            ]
        };
        let logs = [
            steered(chunk("on it")),
            steered(started(tool("t", "Bash"))),
            steered(Event::ThinkingStarted),
            steered(Event::ConversationCompacted),
            steered(Event::ToolCallUpdated {
                tool_call_id: "t".into(),
                title: None,
                args_preview: None,
                prompt: None,
                started_at: None,
                diffs: None,
            }),
            vec![
                caps.clone(),
                prompt("/usage"),
                prompt("/cost"),
                stopped("prompt_complete"),
            ],
            vec![prompt("/usage"), stopped("prompt_complete")],
            vec![
                prompt("think"),
                thought("x", Some("t-a")),
                thought(" ", Some("t-b")),
                thought("y", Some("t-b")),
                stopped("prompt_complete"),
            ],
        ];
        let kinds = |rows: &[TranscriptRow]| -> Vec<(String, TranscriptRowKind, bool)> {
            rows.iter()
                .map(|r| (r.id.clone(), r.kind, r.message_start))
                .collect()
        };
        for (l, log) in logs.iter().enumerate() {
            let full = fold(log.iter().cloned());
            for c in 0..=log.len() {
                let (prefix, _) = resume(TranscriptModel::new(), &log[..c], 0, c);
                let (seeded, _) = resume(
                    TranscriptModel::from_prefix(prefix.prefix_state()),
                    log,
                    c,
                    c,
                );
                let after: Vec<_> = full
                    .rows()
                    .iter()
                    .filter(|r| full.row_seq[&r.id] > c as u64)
                    .cloned()
                    .collect();
                assert_eq!(kinds(seeded.rows()), kinds(&after), "log {l}, rung {c}");
            }
        }
    }

    #[test]
    fn retained_orphans_survive_turn_endings_without_feeding_later_calls() {
        for closer in [
            stopped("cancelled"),
            Event::startup_error("boom"),
            Event::IncompatibleAgent {
                detail: crate::acp::state::StartupErrorDetail::UnsupportedProtocolVersion {
                    expected: "1".into(),
                    received: "2".into(),
                    install_command: None,
                },
            },
            Event::AgentSwitched {
                from: "claude".into(),
                to: "codex".into(),
                reason: "rate_limit".into(),
            },
        ] {
            let events = [content("t", "orphan text"), closer];
            for split in 0..=events.len() {
                let mut model = TranscriptModel::new();
                for (index, event) in events.iter().enumerate() {
                    if index < split {
                        model.observe_prior(index as u64 + 1, event);
                    } else {
                        model.apply_event(index as u64 + 1, event);
                    }
                }
                assert_eq!(count(&model, TranscriptRowKind::ToolStopped), 0);
                let retained = model.clone().into_retained();
                assert_eq!(
                    retained
                        .unfinished_outputs
                        .iter()
                        .map(|output| (output.tool_call_id.as_str(), output.text.as_str()))
                        .collect::<Vec<_>>(),
                    [("t", "orphan text")],
                    "split at {split}: {events:?}"
                );
                model.apply_event(3, &completed("t", false, ""));
                assert_eq!(row(&model, "done-t").text, "completed");
                let retained = model.into_retained();
                assert_eq!(retained.unfinished_outputs[0].text, "orphan text");
            }
        }
        let snapshot = fold([
            content("q", "hidden"),
            stopped("cancelled"),
            elicitation_requested("q"),
            completed("q", false, ""),
        ])
        .into_retained();
        assert!(snapshot.unfinished_outputs.is_empty());
    }

    #[test]
    fn retained_output_survives_cursor_boundaries_without_changing_lifecycle() {
        let cases = [
            (
                vec![
                    started(tool("a", "A")),
                    started(tool("b", "B")),
                    content("b", "old"),
                    content("a", "second"),
                    content("b", "latest"),
                ],
                vec![("b", "latest"), ("a", "second")],
            ),
            (
                vec![
                    started(tool("a", "A")),
                    completed("a", false, "done"),
                    content("a", "late"),
                ],
                vec![("a", "late")],
            ),
            (
                vec![
                    completed("a", false, "done"),
                    content("a", "old invocation"),
                    started(tool("a", "A")),
                    content("b", "first"),
                    content("a", "new invocation"),
                ],
                vec![("b", "first"), ("a", "new invocation")],
            ),
            (
                vec![
                    content("q", "hidden"),
                    elicitation_requested("q"),
                    content("q", "still hidden"),
                    completed("q", false, ""),
                    content("q", "ordinary reuse"),
                ],
                vec![("q", "ordinary reuse")],
            ),
        ];
        for (events, expected) in cases {
            for split in 0..=events.len() {
                let mut model = TranscriptModel::new();
                for (index, event) in events.iter().enumerate() {
                    let seq = index as u64 + 1;
                    if index < split {
                        model.observe_prior(seq, event);
                    } else {
                        model.apply_event(seq, event);
                    }
                }
                let snapshot = model.into_retained();
                assert_eq!(
                    snapshot
                        .unfinished_outputs
                        .iter()
                        .map(|output| (output.tool_call_id.as_str(), output.text.as_str()))
                        .collect::<Vec<_>>(),
                    expected,
                    "split at {split}: {events:?}"
                );
            }
        }
    }

    #[test]
    fn retained_snapshot_keeps_latest_unfinished_output_without_inventing_rows() {
        let cases = [
            (
                vec![
                    content("a", "old"),
                    content("b", "second"),
                    content("a", "latest"),
                ],
                vec![("a", "latest"), ("b", "second")],
            ),
            (vec![content("a", "old"), content("a", "")], vec![]),
            (
                vec![
                    content("a", "old"),
                    completed("a", false, "done"),
                    content("a", "new invocation"),
                ],
                vec![("a", "new invocation")],
            ),
            (
                vec![
                    content("q", "hidden"),
                    elicitation_requested("q"),
                    content("q", "still hidden"),
                    completed("q", false, ""),
                    content("q", "ordinary reuse"),
                ],
                vec![("q", "ordinary reuse")],
            ),
            (
                vec![
                    content("q", "hidden"),
                    elicitation_requested("q"),
                    content("q", "still hidden"),
                ],
                vec![],
            ),
            (
                vec![content("a", "old"), completed("a", false, "final")],
                vec![],
            ),
        ];
        for (events, expected) in cases {
            let model = fold(events);
            let original_rows = model.rows().to_vec();
            let snapshot = model.into_retained();
            assert_eq!(
                snapshot.rows, original_rows,
                "snapshot must not fabricate lifecycle rows"
            );
            assert_eq!(
                snapshot
                    .unfinished_outputs
                    .iter()
                    .map(|output| (output.tool_call_id.as_str(), output.text.as_str()))
                    .collect::<Vec<_>>(),
                expected
            );
        }
    }

    fn kinds(m: &TranscriptModel) -> Vec<TranscriptRowKind> {
        m.rows().iter().map(|r| r.kind).collect()
    }

    fn count(m: &TranscriptModel, kind: TranscriptRowKind) -> usize {
        m.rows().iter().filter(|r| r.kind == kind).count()
    }

    fn row<'a>(m: &'a TranscriptModel, id: &str) -> &'a TranscriptRow {
        m.rows()
            .iter()
            .find(|r| r.id == id)
            .unwrap_or_else(|| panic!("no row {id}"))
    }

    fn tool_of<'a>(m: &'a TranscriptModel, id: &str) -> &'a ToolCall {
        row(m, id).tool.as_ref().expect("tool payload")
    }

    #[test]
    fn notice_divider_and_control_events_render_per_event() {
        let resets_at = at(1_767_225_600);
        let switched = Event::AgentSwitched {
            from: "claude".into(),
            to: "codex".into(),
            reason: "rate_limit".into(),
        };
        // (event, row id, kind, text)
        let cases = [
            (
                Event::startup_error("node missing"),
                "notice-1",
                TranscriptRowKind::Notice,
                "agent startup failed: node missing".to_string(),
            ),
            (
                Event::PromptRuntimeError {
                    message: "stream died".into(),
                    evidence: None,
                },
                "notice-1",
                TranscriptRowKind::Notice,
                "prompt failed: stream died".to_string(),
            ),
            (
                Event::ModeSwitchFailed {
                    mode_id: "bypassPermissions".into(),
                    reason: "denied".into(),
                },
                "notice-1",
                TranscriptRowKind::Notice,
                "mode switch to \"bypassPermissions\" failed: denied".to_string(),
            ),
            (
                Event::SessionNotice {
                    severity: "warning".into(),
                    title: "Model fallback".into(),
                    description: Some("Switched to Sonnet.".into()),
                    key: None,
                },
                "notice-1",
                TranscriptRowKind::Advisory,
                "warning: Model fallback: Switched to Sonnet.".to_string(),
            ),
            (
                Event::SessionNotice {
                    severity: "info".into(),
                    title: "Task stopped by user".into(),
                    description: None,
                    key: None,
                },
                "notice-1",
                TranscriptRowKind::Advisory,
                "info: Task stopped by user".to_string(),
            ),
            (
                Event::RateLimitAutoResumed {
                    resets_at,
                    manual: false,
                },
                "notice-1",
                TranscriptRowKind::Notice,
                format!("auto-resumed at {resets_at} after rate-limit park"),
            ),
            // RESUME NOW is the user's own resume, so it is not called automatic.
            (
                Event::RateLimitAutoResumed {
                    resets_at,
                    manual: true,
                },
                "notice-1",
                TranscriptRowKind::Notice,
                format!("resumed at {resets_at} after rate-limit park"),
            ),
            (
                Event::SessionCleared,
                "cleared-1",
                TranscriptRowKind::SessionCleared,
                "Conversation cleared, the model no longer remembers earlier turns.".to_string(),
            ),
            (
                Event::ConversationCompacted,
                "compacted-1",
                TranscriptRowKind::Compacted,
                "Conversation compacted; earlier turns above are summarised in the model's context."
                    .to_string(),
            ),
            (
                Event::ConversationCompactionSummary {
                    compaction_id: "c-1".into(),
                    text: "1. Primary request".into(),
                },
                "compaction-summary-c-1",
                TranscriptRowKind::CompactionSummary,
                "1. Primary request".to_string(),
            ),
            (
                Event::ConversationSummary {
                    text: "did the thing".into(),
                    summarized_until_seq: 0,
                },
                "summary-1",
                TranscriptRowKind::Summary,
                "did the thing".to_string(),
            ),
            (
                switched,
                "agent-switched-1",
                TranscriptRowKind::SessionCleared,
                "Switched structured view agent from claude to codex (rate_limit).".to_string(),
            ),
        ];
        for (event, id, kind, text) in cases {
            let m = fold([event]);
            let got = row(&m, id);
            assert_eq!((got.kind, got.text.as_str()), (kind, text.as_str()), "{id}");
        }

        // Control-only events produce no rows.
        let m = fold([
            Event::PlanUpdated {
                plan: crate::acp::state::Plan {
                    plan_id: "p".into(),
                    version: 1,
                    steps: Vec::new(),
                },
            },
            Event::ThinkingEnded,
            Event::RawAgentUpdate {
                payload: serde_json::json!({"x": 1}),
            },
            Event::TodoListUpdated { todos: Vec::new() },
            Event::ConversationCompactionStarted,
        ]);
        assert!(m.rows().is_empty());
        assert_eq!(m.last_seq(), 5);

        // A context-reset divider needs a reason or a prior prompt.
        let reset = |reason: &str| Event::SessionContextReset {
            reason: reason.into(),
        };
        assert!(fold([reset("")]).rows().is_empty());
        assert!(fold([reset("session/load failed: bad id")])
            .rows()
            .is_empty());

        // A view switch cleared the history, but the worker knew a conversation existed.
        let m = fold([reset(
            "Conversation context reset; session/load failed: bad id",
        )]);
        assert_eq!(
            m.rows().last().unwrap().kind,
            TranscriptRowKind::ContextReset
        );

        let isolated = fold([reset("Sandbox native history was isolated")]);
        let last = isolated.rows().last().unwrap();
        assert_eq!(last.kind, TranscriptRowKind::ContextReset);
        assert!(last.text.contains("isolated"));

        let m = fold([prompt("hi"), reset("session/load failed: bad id")]);
        let last = m.rows().last().unwrap();
        assert_eq!(
            (last.kind, last.text.as_str()),
            (
                TranscriptRowKind::ContextReset,
                "session/load failed: bad id"
            )
        );
        let m = fold([prompt("hi"), reset("")]);
        assert!(m.rows().last().unwrap().text.contains("context reset"));
    }

    #[test]
    fn prompts_append_keyed_rows_and_replays_are_dropped() {
        let mut m = TranscriptModel::new();
        assert_eq!(m.apply_event(1, &prompt("hi")).len(), 1);
        assert!(m.apply_event(1, &prompt("ignored")).is_empty());
        assert!(m.apply_event(0, &prompt("older")).is_empty());
        assert_eq!((m.rows().len(), m.last_seq()), (1, 1));

        let with_attachment = Event::UserPromptSent {
            merged_prompt_ids: Vec::new(),
            text: "look".into(),
            attachments: vec![PromptAttachmentRef {
                id: "att-1".into(),
                kind: PromptAttachmentKind::Image,
                mime_type: "image/png".into(),
                name: Some("shot.png".into()),
                size: 1234,
            }],
            prompt_id: None,
            synthesized: false,
            origin_plugin: None,
            origin_session: None,
            origin: crate::daemon::PromptOrigin::Unknown,
        };
        let mut m = TranscriptModel::new();
        let deltas = m.apply_event(3, &with_attachment);
        assert!(matches!(deltas.as_slice(), [TranscriptDelta::Append(_)]));
        let prompt_row = row(&m, "user-seq-3");
        assert_eq!(prompt_row.kind, TranscriptRowKind::UserPrompt);
        assert_eq!(prompt_row.attachments[0].id, "att-1");

        for (prompt_id, want) in [
            (Some("cmp-abc"), "cmp-abc"),
            (None, "user-seq-7"),
            (Some(""), "user-seq-7"),
        ] {
            let mut m = TranscriptModel::new();
            m.apply_event(
                7,
                &Event::UserPromptSent {
                    merged_prompt_ids: Vec::new(),
                    text: "hi".into(),
                    attachments: Vec::new(),
                    prompt_id: prompt_id.map(Into::into),
                    synthesized: false,
                    origin_plugin: None,
                    origin_session: None,
                    origin: crate::daemon::PromptOrigin::Unknown,
                },
            );
            assert_eq!(m.rows()[0].id, want, "prompt_id={prompt_id:?}");
        }

        let mut m = TranscriptModel::new();
        m.apply_event(
            8,
            &Event::UserPromptSent {
                merged_prompt_ids: vec!["q2".into()],
                text: "a\n\nb".into(),
                attachments: Vec::new(),
                prompt_id: Some("q1".into()),
                synthesized: false,
                origin_plugin: None,
                origin_session: None,
                origin: crate::daemon::PromptOrigin::Unknown,
            },
        );
        assert_eq!(m.rows()[0].id, "q1");
        assert_eq!(m.rows()[0].merged_prompt_ids, ["q2"]);

        // A drain retry republishes the same ids: one row, patched in place.
        let retry = Event::UserPromptSent {
            merged_prompt_ids: vec!["q2".into()],
            text: "a\n\nb".into(),
            attachments: Vec::new(),
            prompt_id: Some("q1".into()),
            synthesized: false,
            origin_plugin: None,
            origin_session: None,
            origin: crate::daemon::PromptOrigin::Unknown,
        };
        let deltas = m.apply_event(9, &retry);
        assert!(matches!(deltas.as_slice(), [TranscriptDelta::Patch { id, .. }] if id == "q1"));
        assert_eq!(m.rows().len(), 1);

        let m = fold([Event::UserDiffCommentsPrompt {
            intro: "look".into(),
            outro: "thanks".into(),
            is_multi_repo: true,
            comments: Vec::new(),
            assembled_markdown: "# body".into(),
        }]);
        let diff_row = row(&m, "user-seq-1");
        assert_eq!(
            (diff_row.kind, diff_row.text.as_str()),
            (TranscriptRowKind::UserDiffComments, "# body")
        );
        let payload = diff_row.diff_comments.as_ref().expect("payload");
        assert!(payload.is_multi_repo && payload.intro == "look");

        // Message chunks share a group until another event breaks it.
        let m = fold([
            chunk("Hello"),
            chunk(", world"),
            Event::ThinkingStarted,
            chunk("second"),
        ]);
        let msgs: Vec<&TranscriptRow> = m
            .rows()
            .iter()
            .filter(|r| r.kind == TranscriptRowKind::Message)
            .collect();
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0].text, "Hello");
        assert_eq!(msgs[0].group_id, msgs[1].group_id);
        assert_ne!(msgs[1].group_id, msgs[2].group_id);

        // A synthesized resume prompt (#3028, #4040) renders no row but still
        // opens the turn.
        let ev = Event::UserPromptSent {
            merged_prompt_ids: Vec::new(),
            text: "run the nightly task".into(),
            attachments: Vec::new(),
            prompt_id: None,
            synthesized: true,
            origin_plugin: None,
            origin_session: None,
            origin: crate::daemon::PromptOrigin::Unknown,
        };
        let mut m = TranscriptModel::new();
        let deltas = m.apply_event(1, &ev);
        assert!(deltas.is_empty());
        assert!(m.rows().is_empty());
        assert!(m.turn_active);
        assert!(!m.turn_has_output);

        // A plugin-sent message keeps its sender on the row.
        let ev = Event::UserPromptSent {
            merged_prompt_ids: Vec::new(),
            text: "PR #7 was merged".into(),
            attachments: Vec::new(),
            prompt_id: None,
            synthesized: false,
            origin_plugin: Some("cron".into()),
            origin_session: None,
            origin: crate::daemon::PromptOrigin::Unknown,
        };
        let mut m = TranscriptModel::new();
        m.apply_event(1, &ev);
        assert_eq!(m.rows()[0].origin_plugin.as_deref(), Some("cron"));

        // So does a session-sent one.
        let ev = Event::UserPromptSent {
            merged_prompt_ids: Vec::new(),
            text: "child is done".into(),
            attachments: Vec::new(),
            prompt_id: None,
            synthesized: false,
            origin_plugin: None,
            origin_session: Some("peer-1".into()),
            origin: crate::daemon::PromptOrigin::Mcp,
        };
        let mut m = TranscriptModel::new();
        m.apply_event(1, &ev);
        assert_eq!(m.rows()[0].origin_session.as_deref(), Some("peer-1"));
    }

    #[test]
    fn tool_rows_pick_their_text_stay_unique_and_synthesize_late_starts() {
        let m = fold([
            started(tool("t-1", "Bash")),
            completed("t-1", false, "abc\ndef\n"),
        ]);
        assert_eq!(
            kinds(&m),
            [
                TranscriptRowKind::ToolStart,
                TranscriptRowKind::ToolComplete
            ]
        );
        assert_eq!(tool_of(&m, "start-t-1").name, "Bash");
        assert_eq!(row(&m, "done-t-1").text, "abc\ndef\n");
        assert_eq!(row(&m, "start-t-1").group_id, row(&m, "done-t-1").group_id);

        // (buffered stream, completion content, error, text, kind)
        let cases = [
            (
                Some("streamed"),
                "final",
                false,
                "final",
                TranscriptRowKind::ToolComplete,
            ),
            (
                Some("line1\n"),
                "",
                false,
                "line1\n",
                TranscriptRowKind::ToolComplete,
            ),
            (
                None,
                "",
                false,
                "completed",
                TranscriptRowKind::ToolComplete,
            ),
            (None, "", true, "tool failed", TranscriptRowKind::ToolError),
        ];
        for (i, (buffered, text, is_error, want_text, want_kind)) in cases.into_iter().enumerate() {
            let mut events = vec![started(tool("t", "Bash"))];
            events.extend(buffered.map(|b| content("t", b)));
            events.push(completed("t", is_error, text));
            let m = fold(events);
            let done = row(&m, "done-t");
            assert_eq!(
                (done.text.as_str(), done.kind),
                (want_text, want_kind),
                "case {i}"
            );
            assert!(
                matches!(m.tools.get("t"), Some(ToolLifecycle::Terminal(output)) if output.text.is_empty()),
                "case {i}: buffer drained"
            );
        }

        let m = fold([
            started(tool("t", "Bash")),
            completed("t", false, "first"),
            completed("t", false, "second"),
        ]);
        assert_eq!(
            row(&m, "done-t-3").text,
            "second",
            "a reused id is seq-disambiguated"
        );
        assert_eq!(count(&m, TranscriptRowKind::ToolComplete), 2);

        let mut m = fold([started(tool("task-1", "Task"))]);
        assert!(
            m.apply_event(2, &content("task-1", "streaming")).is_empty(),
            "buffering emits nothing"
        );
        m.apply_event(
            3,
            &Event::ToolCallCompleted {
                tool_call_id: "task-1".into(),
                is_error: false,
                content: "Async agent launched successfully".into(),
                output: Vec::new(),
                completed_at: at(200),
                async_subagent: true,
            },
        );
        assert!(row(&m, "done-task-1").async_subagent);

        // Late frames synthesize a tool start.
        let m = fold([completed("orphan-1", false, "done output")]);
        assert_eq!(
            kinds(&m),
            [
                TranscriptRowKind::ToolStart,
                TranscriptRowKind::ToolComplete
            ]
        );
        assert_eq!(tool_of(&m, "start-orphan-1").name, "tool call");
        assert!(
            m.turn_has_output,
            "a synthesized card counts as turn output"
        );

        let m = fold([updated(
            "orphan-2",
            Some("run_shell_command"),
            Some(r#"{"command":"ls"}"#),
            None,
        )]);
        let synth = tool_of(&m, "start-orphan-2");
        assert_eq!(
            (synth.name.as_str(), synth.args_preview.as_str()),
            ("run_shell_command", r#"{"command":"ls"}"#)
        );
        assert_eq!(synth.kind, "other");
    }

    #[test]
    fn repeated_starts_and_updates_merge_without_losing_richer_fields() {
        let diff = |path: &str| DiffPreview {
            path: path.into(),
            old_text: None,
            new_text: Some("x".into()),
            created_at: at(100),
        };
        let mut m = fold([
            started(ToolCall {
                args_preview: r#"{"x":1}"#.into(),
                started_at: at(110),
                diffs: vec![diff("a.rs")],
                ..tool("dup", "Bash")
            }),
            started(tool("other", "Other")),
        ]);
        let deltas = m.apply_event(
            3,
            &started(ToolCall {
                kind: "other".into(),
                args_preview: "".into(),
                started_at: at(105),
                parent_tool_call_id: Some("parent-9".into()),
                memory_recall: Some(MemoryRecall {
                    mode: "recall".into(),
                    paths: vec!["/a".into()],
                    synthesized_text: None,
                }),
                ..tool("dup", "Bash")
            }),
        );
        assert!(
            matches!(deltas.as_slice(), [TranscriptDelta::Patch { id, .. }] if id == "start-dup")
        );
        assert_eq!(count(&m, TranscriptRowKind::ToolStart), 2);
        let merged = tool_of(&m, "start-dup");
        assert_eq!(merged.args_preview, r#"{"x":1}"#, "richer args survive");
        assert_eq!(
            merged.kind, "execute",
            "richer kind survives a sparse 'other'"
        );
        assert_eq!(merged.started_at, at(110), "the later started_at wins");
        assert_eq!(merged.parent_tool_call_id.as_deref(), Some("parent-9"));
        assert_eq!(merged.memory_recall.as_ref().unwrap().mode, "recall");

        let deltas = m.apply_event(
            4,
            &updated(
                "dup",
                Some("Edit a.rs"),
                Some(r#"{"command":"git log"}"#),
                None,
            ),
        );
        assert!(
            matches!(deltas.as_slice(), [TranscriptDelta::Patch { id, .. }] if id == "start-dup")
        );
        assert_eq!(row(&m, "start-dup").text, "Edit a.rs");
        assert_eq!(
            tool_of(&m, "start-dup").diffs,
            [diff("a.rs")],
            "no diffs keeps the old ones"
        );
        assert_eq!(
            tool_of(&m, "start-other").args_preview,
            "{}",
            "other rows untouched"
        );
        m.apply_event(5, &updated("dup", None, None, Some(vec![diff("b.rs")])));
        assert_eq!(
            tool_of(&m, "start-dup").diffs,
            [diff("b.rs")],
            "diffs replace wholesale"
        );
        assert_eq!(tool_of(&m, "start-dup").name, "Edit a.rs");
    }

    /// A new ACP message id opens a new message; one streamed message,
    /// or chunks without an id, keep joining the open one.
    #[test]
    fn agent_message_chunks_split_on_a_new_message_id() {
        let chunk = |text: &str, id: Option<&str>| Event::AgentMessageChunk {
            text: text.into(),
            message_id: id.map(Into::into),
        };
        let a = Some("m-a");
        let b = Some("m-b");
        // (events, message_start per message row, whether the rows share one group)
        let cases: [(Vec<Event>, Vec<bool>, bool); 7] = [
            (
                vec![chunk("one mes", a), chunk("sage", a)],
                vec![false, false],
                true,
            ),
            (
                vec![chunk("First.", a), chunk("", b), chunk("Second", b)],
                vec![false, true, false],
                false,
            ),
            (
                vec![chunk("x", None), chunk("y", None)],
                vec![false, false],
                true,
            ),
            (
                vec![chunk("x", a), chunk("y", None)],
                vec![false, false],
                true,
            ),
            (
                vec![chunk("x", None), chunk("y", a)],
                vec![false, false],
                true,
            ),
            // An event between the chunks of one message is not a boundary.
            (
                vec![chunk("x", a), Event::ThinkingStarted, chunk("y", a)],
                vec![false, false],
                false,
            ),
            // A new turn starts fresh: its first message is not marked.
            (
                vec![chunk("x", a), prompt("next"), chunk("y", b)],
                vec![false, false],
                false,
            ),
        ];
        for (events, starts, one_group) in cases {
            let label = format!("{events:?}");
            let m = fold(events);
            let messages: Vec<_> = m
                .rows()
                .iter()
                .filter(|r| r.kind == TranscriptRowKind::Message)
                .collect();
            let got: Vec<bool> = messages.iter().map(|r| r.message_start).collect();
            assert_eq!(got, starts, "{label}");
            let groups: HashSet<_> = messages.iter().map(|r| &r.group_id).collect();
            assert_eq!(groups.len() == 1, one_group, "{label}");
        }
    }

    #[test]
    fn a_quota_notice_after_agent_text_starts_its_own_message() {
        let chunk = |text: &str, id: Option<&str>| Event::AgentMessageChunk {
            text: text.into(),
            message_id: id.map(Into::into),
        };
        let said = || chunk("I'll merge it once it reports.", None);
        let notice = "You've hit your session limit \u{b7} resets 4:40pm (UTC)";
        // (events, message_start per message row)
        let cases: [(Vec<Event>, Vec<bool>); 7] = [
            (vec![said(), chunk(notice, None)], vec![false, true]),
            (vec![said(), chunk(notice, Some("m-a"))], vec![false, true]),
            (
                vec![chunk("Done.", Some("m-a")), chunk(notice, Some("m-a"))],
                vec![false, true],
            ),
            // Split after the clause: the clause starts the message and the rest joins it.
            (
                vec![
                    said(),
                    chunk("You've hit your session limit", None),
                    chunk(" \u{b7} resets 4:40pm (UTC)", None),
                ],
                vec![false, true, false],
            ),
            // Split inside the clause: neither part is a whole notice, so nothing splits.
            (
                vec![
                    said(),
                    chunk("You've hit your ", None),
                    chunk("session limit \u{b7} resets 4:40pm (UTC)", None),
                ],
                vec![false, false, false],
            ),
            // A notice that opens the turn has nothing to stand apart from.
            (vec![chunk(notice, None)], vec![false]),
            (
                vec![said(), prompt("next"), chunk(notice, None)],
                vec![false, false],
            ),
        ];
        for (events, starts) in cases {
            let label = format!("{events:?}");
            let got: Vec<bool> = fold(events)
                .rows()
                .iter()
                .filter(|r| r.kind == TranscriptRowKind::Message)
                .map(|r| r.message_start)
                .collect();
            assert_eq!(got, starts, "{label}");
        }

        // A fold that starts after the Agent's text, as a reconnect's does, still sets it apart.
        let mut m = TranscriptModel::new();
        m.observe_prior(1, &said());
        m.apply_event(2, &chunk(notice, None));
        assert!(m.rows()[0].message_start);
    }

    /// #5088: thought chunks fold into `thinking` rows with their own groups,
    /// split by a new thought id or any other event, and blank ones render
    /// nothing but still carry a boundary.
    #[test]
    fn agent_thought_chunks_fold_into_thinking_rows() {
        let thought = |text: &str, id: Option<&str>| Event::AgentThoughtChunk {
            text: text.into(),
            message_id: id.map(Into::into),
        };
        let msg = |text: &str| Event::AgentMessageChunk {
            text: text.into(),
            message_id: None,
        };
        let (a, b) = (Some("t-a"), Some("t-b"));
        // (events, (text, message_start) per thinking row, thinking groups)
        let cases: [(Vec<Event>, Vec<(&str, bool)>, usize); 7] = [
            (
                vec![
                    thought("Weighing", a),
                    thought(" ", a),
                    thought("options", a),
                ],
                vec![("Weighing", false), (" ", false), ("options", false)],
                1,
            ),
            (
                vec![thought("one ", a), thought("two", a)],
                vec![("one ", false), ("two", false)],
                1,
            ),
            (
                vec![thought("one", a), thought(" ", b), thought("two", b)],
                vec![("one", false), ("two", true)],
                2,
            ),
            (
                vec![thought("one", a), msg("reply"), thought("two", a)],
                vec![("one", false), ("two", false)],
                2,
            ),
            (vec![thought("", None), thought("\n", a)], vec![], 0),
            (
                vec![thought("one", a), prompt("next"), thought("two", b)],
                vec![("one", false), ("two", false)],
                2,
            ),
            (
                vec![thought("x", None), thought("y", None)],
                vec![("x", false), ("y", false)],
                1,
            ),
        ];
        for (events, want, groups) in cases {
            let label = format!("{events:?}");
            let m = fold(events);
            let thinking: Vec<_> = m
                .rows()
                .iter()
                .filter(|r| r.kind == TranscriptRowKind::Thinking)
                .collect();
            let got: Vec<(&str, bool)> = thinking
                .iter()
                .map(|r| (r.text.as_str(), r.message_start))
                .collect();
            assert_eq!(got, want, "{label}");
            let distinct: HashSet<_> = thinking.iter().map(|r| &r.group_id).collect();
            assert_eq!(distinct.len(), groups, "{label}");
        }

        // A thought splits the message around it, and a partial fold that
        // observed an earlier thought id marks the next thought's start.
        let m = fold(vec![msg("a"), thought("t", a), msg("b")]);
        assert_eq!(
            kinds(&m),
            [
                TranscriptRowKind::Message,
                TranscriptRowKind::Thinking,
                TranscriptRowKind::Message
            ]
        );
        let mut m = TranscriptModel::new();
        m.observe_prior(1, &thought("earlier", a));
        m.apply_event(2, &thought("later", b));
        assert!(m.rows()[0].message_start);
    }

    /// A fold that starts after earlier events (a reconnect, a rows page)
    /// still marks the first chunk of a new message.
    #[test]
    fn observed_prior_chunks_carry_the_message_id_into_a_partial_fold() {
        let chunk = |text: &str, id: &str| Event::AgentMessageChunk {
            text: text.into(),
            message_id: Some(id.into()),
        };
        for (prior, expected) in [
            (vec![chunk("x", "m-a")], true),
            (vec![chunk("x", "m-b")], false),
            (vec![chunk("x", "m-a"), prompt("next")], false),
            (vec![], false),
        ] {
            let mut m = TranscriptModel::new();
            for (index, event) in prior.iter().enumerate() {
                m.observe_prior(index as u64 + 1, event);
            }
            m.apply_event(10, &chunk("", "m-b"));
            assert!(m.rows().len() == 1, "{prior:?}");
            assert_eq!(m.rows()[0].message_start, expected, "{prior:?}");
        }
    }

    /// A URL elicitation does not hide the tool's start row.
    #[test]
    fn url_elicitation_keeps_its_tool_row() {
        let mut url = elicitation_requested("tc-oauth");
        let Event::ElicitationRequested { elicitation } = &mut url else {
            unreachable!()
        };
        elicitation.kind = ElicitationKind::Url {
            url: "https://example.com/auth".into(),
            elicitation_id: "el-1".into(),
        };
        let mut m = fold([started(tool("tc-oauth", "Authorize"))]);
        assert!(m.apply_event(2, &url).is_empty());
        assert!(m.rows().iter().any(|r| r.id == "start-tc-oauth"));
    }

    /// A fold that starts after `ElicitationRequested` still suppresses the
    /// elicitation tool's card, so a reconnect cannot leak a synthesized one.
    #[test]
    fn partial_fold_keeps_elicitation_suppression() {
        let events = [
            started(tool("q", "AskUserQuestion")),
            elicitation_requested("q"),
            completed("q", false, "Your questions have been answered"),
            // The adapter reuses the id for an ordinary tool after the answer.
            started(tool("q", "Bash")),
            completed("q", false, "ran"),
        ];
        let full = fold(events.clone());
        assert_eq!(count(&full, TranscriptRowKind::ToolStart), 1);
        assert_eq!(count(&full, TranscriptRowKind::ToolComplete), 1);
        for split in 0..events.len() {
            let mut m = TranscriptModel::new();
            for (i, e) in events.iter().enumerate() {
                if i < split {
                    m.observe_prior(i as u64 + 1, e);
                } else {
                    m.apply_event(i as u64 + 1, e);
                }
            }
            let expected = if split == events.len() - 1 {
                vec![TranscriptRowKind::ToolComplete]
            } else {
                kinds(&full)
            };
            assert_eq!(kinds(&m), expected, "split at {split}");
        }
    }

    #[test]
    fn prefix_tool_lifecycle_retains_output_and_order_without_rendering_old_rows() {
        use TranscriptRowKind as K;
        for (label, prefix, suffix, expected) in [
            (
                "open",
                vec![
                    started(tool("t", "T")),
                    content("t", "old"),
                    content("t", "latest"),
                ],
                vec![stopped("cancelled")],
                vec![(K::ToolStopped, "t", "latest")],
            ),
            (
                "completed",
                vec![started(tool("t", "T")), completed("t", false, "done")],
                vec![stopped("cancelled")],
                vec![],
            ),
            (
                "already stopped",
                vec![started(tool("t", "T")), stopped("cancelled")],
                vec![stopped("cancelled")],
                vec![],
            ),
            (
                "update first",
                vec![updated("t", Some("Read"), None, None)],
                vec![stopped("cancelled")],
                vec![(K::ToolStopped, "t", "")],
            ),
            (
                "content alone",
                vec![content("t", "buffered")],
                vec![stopped("cancelled")],
                vec![],
            ),
            (
                "ordered reuse",
                vec![
                    started(tool("b", "B")),
                    started(tool("a", "A")),
                    completed("b", false, ""),
                    started(tool("c", "C")),
                    started(tool("b", "B again")),
                ],
                vec![stopped("cancelled")],
                vec![
                    (K::ToolStopped, "a", ""),
                    (K::ToolStopped, "c", ""),
                    (K::ToolStopped, "b", ""),
                ],
            ),
            (
                "elicitation",
                vec![
                    started(tool("q", "AskUserQuestion")),
                    elicitation_requested("q"),
                    content("q", "not a tool result"),
                ],
                vec![
                    updated("q", Some("Question"), None, None),
                    stopped("cancelled"),
                ],
                vec![],
            ),
            (
                "elicitation id reused",
                vec![
                    started(tool("q", "AskUserQuestion")),
                    elicitation_requested("q"),
                    completed("q", false, "answered"),
                    started(tool("q", "Bash")),
                ],
                vec![stopped("cancelled")],
                vec![(K::ToolStopped, "q", "")],
            ),
            (
                "content before live start",
                vec![content("t", "prefix output")],
                vec![started(tool("t", "Bash")), stopped("cancelled")],
                vec![
                    (K::ToolStart, "t", "Bash"),
                    (K::ToolStopped, "t", "prefix output"),
                ],
            ),
            (
                "new start drops old trailing output",
                vec![
                    started(tool("t", "T")),
                    completed("t", false, "done"),
                    content("t", "old trailing output"),
                ],
                vec![started(tool("t", "Bash")), stopped("cancelled")],
                vec![(K::ToolStart, "t", "Bash"), (K::ToolStopped, "t", "")],
            ),
        ] {
            let mut model = TranscriptModel::new();
            for (index, event) in prefix.iter().enumerate() {
                model.observe_prior(index as u64 + 1, event);
                assert!(model.rows().is_empty(), "{label}: prefix stays unrendered");
            }
            for (index, event) in suffix.iter().enumerate() {
                let seq = 100 + index as u64;
                model.apply_event(seq, event);
                assert!(
                    model.apply_event(seq, event).is_empty(),
                    "{label}: replay overlap"
                );
            }
            let actual: Vec<_> = model
                .rows()
                .iter()
                .map(|row| {
                    let id = row
                        .tool_call_id
                        .as_deref()
                        .or_else(|| row.tool.as_ref().map(|tool| tool.id.as_str()))
                        .unwrap();
                    (row.kind, id, row.text.as_str())
                })
                .collect();
            assert_eq!(actual, expected, "{label}");
            let terminals: Vec<_> = model
                .rows()
                .iter()
                .map(|row| (row.id.clone(), row.at))
                .collect();
            model.apply_event(1000, &stopped("prompt_complete"));
            assert_eq!(
                model
                    .rows()
                    .iter()
                    .map(|row| (row.id.clone(), row.at))
                    .collect::<Vec<_>>(),
                terminals,
                "{label}: no second terminal or ticking end time"
            );
        }
    }

    #[test]
    fn prefix_start_completion_emits_only_its_correlated_terminal() {
        for (is_error, final_content, expected) in [
            (false, "", "latest streamed output"),
            (true, "final result", "final result"),
        ] {
            let mut model = TranscriptModel::new();
            for (index, event) in [
                started(tool("t", "Bash")),
                content("t", "old snapshot"),
                content("t", "latest streamed output"),
            ]
            .iter()
            .enumerate()
            {
                model.observe_prior(index as u64 + 1, event);
            }
            assert!(model.rows().is_empty());
            let output = vec![ToolOutputBlock::Text {
                text: "structured output".into(),
            }];
            let deltas = model.apply_event(
                10,
                &Event::ToolCallCompleted {
                    tool_call_id: "t".into(),
                    is_error,
                    content: final_content.into(),
                    output: output.clone(),
                    completed_at: at(200),
                    async_subagent: true,
                },
            );
            assert!(matches!(deltas.as_slice(), [TranscriptDelta::Append(_)]));
            let terminal = &model.rows()[0];
            assert_eq!(
                terminal.kind,
                if is_error {
                    TranscriptRowKind::ToolError
                } else {
                    TranscriptRowKind::ToolComplete
                }
            );
            assert_eq!(terminal.tool_call_id.as_deref(), Some("t"));
            assert_eq!(terminal.text, expected);
            assert_eq!(terminal.at, at(200));
            assert_eq!(terminal.output, output);
            assert!(terminal.async_subagent);
            assert!(model
                .apply_event(11, &stopped("prompt_complete"))
                .is_empty());
        }
    }

    #[test]
    fn observed_prefix_advances_watermark_for_every_event() {
        let mut model = TranscriptModel::new();
        for (index, event) in [
            chunk("prior message"),
            Event::AgentThoughtChunk {
                text: "prior thought".into(),
                message_id: Some("thought".into()),
            },
            prompt("next turn"),
            Event::ThinkingStarted,
            started(tool("prior", "Prior tool")),
            updated("prior", Some("Prior title"), None, None),
            content("prior", "prior output"),
            elicitation_requested("prior"),
            completed("prior", false, "answered"),
            stopped("prompt_complete"),
        ]
        .iter()
        .enumerate()
        {
            let seq = index as u64 + 1;
            model.observe_prior(seq, event);
            assert_eq!(model.last_seq(), seq, "{event:?}");
            assert!(model.rows().is_empty(), "{event:?}");
            assert!(model.apply_event(seq, event).is_empty(), "{event:?}");
        }
    }

    #[test]
    fn observed_prefix_rejects_stale_stop_before_later_tool() {
        let mut model = TranscriptModel::new();
        model.observe_prior(1, &stopped("prompt_complete"));
        model.observe_prior(2, &started(tool("later", "Later tool")));
        model.observe_prior(1, &stopped("prompt_complete"));
        assert_eq!(model.last_seq(), 2, "stale observation keeps the watermark");
        assert!(model.rows().is_empty());
        assert!(
            model.apply_event(1, &stopped("prompt_complete")).is_empty(),
            "a queued prefix stop must not close a tool opened later in the prefix"
        );
        model.apply_event(3, &stopped("cancelled"));
        assert_eq!(count(&model, TranscriptRowKind::ToolStopped), 1);
        assert_eq!(
            row(&model, "stopped-later-3").tool_call_id.as_deref(),
            Some("later")
        );
        assert!(model.apply_event(4, &stopped("cancelled")).is_empty());
    }

    #[test]
    fn orphan_output_clears_at_observed_turn_endings_without_stopped_rows() {
        for closer in [
            stopped("cancelled"),
            Event::startup_error("boom"),
            Event::IncompatibleAgent {
                detail: crate::acp::state::StartupErrorDetail::UnsupportedProtocolVersion {
                    expected: "1".into(),
                    received: "2".into(),
                    install_command: None,
                },
            },
            Event::AgentSwitched {
                from: "claude".into(),
                to: "codex".into(),
                reason: "rate_limit".into(),
            },
        ] {
            let mut model = TranscriptModel::new();
            model.observe_prior(1, &content("reused", "old orphan output"));
            model.observe_prior(2, &closer);
            assert!(model.rows().is_empty(), "{closer:?}: prefix stays hidden");
            model.apply_event(10, &started(tool("reused", "New call")));
            model.apply_event(11, &stopped("cancelled"));
            assert_eq!(
                count(&model, TranscriptRowKind::ToolStopped),
                1,
                "{closer:?}"
            );
            assert_eq!(
                row(&model, "stopped-reused-11").text,
                "",
                "{closer:?}: a reused ID must not inherit orphan output"
            );
            assert!(model.apply_event(12, &stopped("cancelled")).is_empty());
        }
    }

    #[test]
    fn orphan_output_clears_at_live_turn_endings_without_stopped_rows() {
        for closer in [
            stopped("cancelled"),
            Event::startup_error("boom"),
            Event::IncompatibleAgent {
                detail: crate::acp::state::StartupErrorDetail::UnsupportedProtocolVersion {
                    expected: "1".into(),
                    received: "2".into(),
                    install_command: None,
                },
            },
            Event::AgentSwitched {
                from: "claude".into(),
                to: "codex".into(),
                reason: "rate_limit".into(),
            },
        ] {
            for observed_content in [false, true] {
                let mut model = TranscriptModel::new();
                if observed_content {
                    model.observe_prior(1, &content("reused", "old orphan output"));
                } else {
                    model.apply_event(1, &content("reused", "old orphan output"));
                }
                model.apply_event(2, &closer);
                assert_eq!(
                    count(&model, TranscriptRowKind::ToolStopped),
                    0,
                    "{closer:?}: content alone must not invent a stopped tool"
                );
                model.apply_event(3, &started(tool("reused", "New call")));
                model.apply_event(4, &stopped("cancelled"));
                assert_eq!(
                    count(&model, TranscriptRowKind::ToolStopped),
                    1,
                    "{closer:?}"
                );
                assert_eq!(
                    row(&model, "stopped-reused-4").text,
                    "",
                    "{closer:?}: a reused ID must not inherit orphan output"
                );
                assert!(model.apply_event(5, &stopped("cancelled")).is_empty());
            }
        }
    }

    #[test]
    fn metadata_after_prefix_completion_does_not_create_unpaired_start() {
        for observed_start in [false, true] {
            let mut model = TranscriptModel::new();
            if observed_start {
                model.observe_prior(1, &started(tool("done", "Old call")));
            }
            model.observe_prior(2, &completed("done", false, "finished before cursor"));
            assert!(
                model
                    .apply_event(
                        10,
                        &updated("done", Some("Late title"), Some("new args"), None)
                    )
                    .is_empty(),
                "metadata alone must not render a running card for a terminal prefix tool"
            );
            assert!(model.rows().is_empty());
            assert!(model.apply_event(11, &stopped("cancelled")).is_empty());
            model.apply_event(12, &started(tool("done", "New call")));
            model.apply_event(13, &stopped("cancelled"));
            assert_eq!(count(&model, TranscriptRowKind::ToolStart), 1);
            assert_eq!(count(&model, TranscriptRowKind::ToolStopped), 1);
            assert_eq!(row(&model, "start-done").text, "New call");
        }
    }

    /// ACP compaction updates are upserts by id: a late, cleared or restored
    /// summary stays beside its divider, past any later turn.
    #[test]
    fn compaction_summary_row_is_keyed_by_compaction() {
        let summary = |id: &str, text: &str| Event::ConversationCompactionSummary {
            compaction_id: id.into(),
            text: text.into(),
        };
        let mut m = fold([
            Event::ConversationCompacted,
            summary("a", ""),
            summary("b", "other"),
            Event::AgentMessageChunk {
                text: "later turn".into(),
                message_id: None,
            },
        ]);
        let ids = |m: &TranscriptModel| -> Vec<String> {
            m.rows().iter().map(|r| r.id.clone()).collect()
        };
        let layout = ids(&m);
        for (seq, text) in [(5, "late"), (6, ""), (7, "restored")] {
            let deltas = m.apply_event(seq, &summary("a", text));
            assert!(
                matches!(deltas.as_slice(), [TranscriptDelta::Patch { id, row }] if id == "compaction-summary-a" && row.text == text),
                "{text:?}"
            );
            assert_eq!(ids(&m), layout, "{text:?}");
        }
        assert_eq!(layout[1], "compaction-summary-a");
        assert_eq!(row(&m, "compaction-summary-b").text, "other");
    }

    #[test]
    fn keyed_session_notice_is_replaced_in_place() {
        let failed = |reason: &str| Event::SessionNotice {
            severity: "error".into(),
            title: "Compaction failed".into(),
            description: Some(reason.into()),
            key: Some("compaction-a".into()),
        };
        let mut m = fold([
            failed("aborted"),
            Event::AgentMessageChunk {
                text: "later turn".into(),
                message_id: None,
            },
        ]);
        let deltas = m.apply_event(3, &failed("out of tokens"));
        assert!(
            matches!(deltas.as_slice(), [TranscriptDelta::Patch { id, row }] if id == "notice-compaction-a" && row.text == "error: Compaction failed: out of tokens")
        );
        assert_eq!(m.rows()[0].id, "notice-compaction-a");
    }

    #[test]
    fn ask_user_question_cards_are_suppressed_in_either_order() {
        let mut m = fold([started(tool("tc-ask", "Asking"))]);
        let deltas = m.apply_event(2, &elicitation_requested("tc-ask"));
        assert!(matches!(deltas.as_slice(), [TranscriptDelta::Remove(id)] if id == "start-tc-ask"));
        assert!(m
            .apply_event(3, &completed("tc-ask", false, "x"))
            .is_empty());
        assert!(m.rows().is_empty());

        let mut m = fold([elicitation_requested("tc-ask")]);
        assert!(m
            .apply_event(2, &started(tool("tc-ask", "Asking")))
            .is_empty());
        assert!(m.rows().is_empty());

        let answer = |nonce: &str, answers: Vec<ElicitationAnswer>| Event::ElicitationResolved {
            nonce: Nonce(nonce.into()),
            outcome: ElicitationOutcome::Accepted,
            answers,
        };
        let yes = || {
            vec![ElicitationAnswer {
                question: "Proceed?".into(),
                answer: "Yes".into(),
            }]
        };
        let mut m = fold([answer("el-1", yes())]);
        let answered = row(&m, "elicitation-el-1");
        assert_eq!(
            (answered.kind, answered.text.as_str()),
            (TranscriptRowKind::ElicitationAnswered, "Proceed?: Yes")
        );
        assert_eq!(answered.elicitation_answers.len(), 1);
        assert!(
            m.apply_event(2, &answer("el-1", yes())).is_empty(),
            "re-broadcast deduped"
        );
        assert!(
            m.apply_event(3, &answer("el-2", Vec::new())).is_empty(),
            "no answers, no row"
        );
    }

    #[test]
    fn turn_endings_sweep_open_tools_once() {
        let m = fold([
            prompt("run"),
            started(tool("open-1", "LongTask")),
            content("open-1", "partial out"),
            stopped("prompt_complete"),
        ]);
        let swept = row(&m, "stopped-open-1-4");
        assert_eq!(
            (swept.kind, swept.text.as_str()),
            (TranscriptRowKind::ToolStopped, "partial out")
        );
        assert!(
            matches!(m.tools.get("open-1"), Some(ToolLifecycle::Terminal(output)) if output.text.is_empty())
        );

        let mut m = fold([
            started(tool("a", "A")),
            started(tool("b", "B")),
            completed("a", false, ""),
            stopped("user_stopped"),
        ]);
        m.apply_event(10, &stopped("prompt_complete"));
        let swept: Vec<&str> = m
            .rows()
            .iter()
            .filter(|r| r.kind == TranscriptRowKind::ToolStopped)
            .filter_map(|r| r.tool_call_id.as_deref())
            .collect();
        assert_eq!(swept, ["b"], "only the open tool is swept, and only once");

        let closers = [
            stopped("cancelled"),
            Event::startup_error("boom"),
            Event::IncompatibleAgent {
                detail: crate::acp::state::StartupErrorDetail::UnsupportedProtocolVersion {
                    expected: "1".into(),
                    received: "2".into(),
                    install_command: None,
                },
            },
            Event::AgentSwitched {
                from: "claude".into(),
                to: "codex".into(),
                reason: "rate_limit".into(),
            },
        ];
        for closer in closers {
            let label = format!("{closer:?}");
            let m = fold([started(tool("t1", "T")), closer.clone()]);
            assert_eq!(count(&m, TranscriptRowKind::ToolStopped), 1, "{label}");
            let mut partial = TranscriptModel::new();
            partial.observe_prior(1, &started(tool("t1", "T")));
            partial.observe_prior(2, &content("t1", "buffered before cursor"));
            assert!(partial.rows().is_empty(), "{label}");
            partial.apply_event(10, &closer);
            let stopped_rows = partial
                .rows()
                .iter()
                .filter(|row| row.kind == TranscriptRowKind::ToolStopped)
                .collect::<Vec<_>>();
            assert_eq!(stopped_rows.len(), 1, "{label}");
            assert_eq!(
                stopped_rows[0].tool_call_id.as_deref(),
                Some("t1"),
                "{label}"
            );
            assert_eq!(stopped_rows[0].text, "buffered before cursor", "{label}");
            assert!(
                partial.into_retained().unfinished_outputs.is_empty(),
                "{label}"
            );
            let mut closed_prefix = TranscriptModel::new();
            closed_prefix.observe_prior(1, &started(tool("t1", "T")));
            closed_prefix.observe_prior(2, &content("t1", "discarded before cursor"));
            closed_prefix.observe_prior(3, &closer);
            assert!(closed_prefix.rows().is_empty(), "{label}");
            assert!(
                closed_prefix
                    .apply_event(10, &stopped("cancelled"))
                    .is_empty(),
                "{label}"
            );
            assert!(
                closed_prefix.into_retained().unfinished_outputs.is_empty(),
                "{label}"
            );
        }
    }

    #[test]
    fn empty_output_notice_needs_an_output_less_unsteered_turn() {
        let caps = Event::PromptCapabilities {
            image: false,
            audio: false,
            embedded_context: false,
            load_session: None,
            steering: true,
        };
        let runtime_error = Event::PromptRuntimeError {
            message: "boom".into(),
            evidence: None,
        };
        // (events between the prompt and its stop, notice expected)
        let cases = [
            (vec![], true),
            (vec![chunk("hi")], false),
            (vec![Event::ThinkingStarted], false),
            (vec![runtime_error], false),
            // A typed `/compact` streams no text; its divider is the output.
            (vec![Event::ConversationCompacted], false),
            (
                vec![Event::SessionNotice {
                    severity: "error".into(),
                    title: "Compaction failed".into(),
                    description: None,
                    key: None,
                }],
                false,
            ),
        ];
        for (i, (mid, notice)) in cases.into_iter().enumerate() {
            let mut events = vec![prompt("/usage")];
            events.extend(mid);
            events.push(stopped("prompt_complete"));
            assert_eq!(
                count(&fold(events), TranscriptRowKind::EmptyOutput) == 1,
                notice,
                "case {i}"
            );
        }

        let m = fold([
            caps,
            prompt("read src/acp"),
            chunk("on it"),
            prompt("just acp_client.rs"),
            stopped("prompt_complete"),
        ]);
        assert_eq!(
            count(&m, TranscriptRowKind::EmptyOutput),
            0,
            "a steered prompt keeps the turn's output"
        );
        assert_eq!(count(&m, TranscriptRowKind::UserPrompt), 2);
    }

    /// Folds `events` as the replay endpoint does: a fresh model per page.
    fn page(events: impl IntoIterator<Item = (u64, Event)>) -> Vec<TranscriptRow> {
        let mut m = TranscriptModel::new();
        for (seq, event) in events {
            m.apply_event(seq, &event);
        }
        m.rows().to_vec()
    }

    fn ids(rows: &[TranscriptRow]) -> Vec<&str> {
        rows.iter().map(|r| r.id.as_str()).collect()
    }

    fn chunk_at(seq: u64) -> (u64, Event) {
        (
            seq,
            Event::AgentMessageChunk {
                text: format!("m{seq}"),
                message_id: None,
            },
        )
    }

    #[test]
    fn prepending_pages_keeps_seq_order_and_drops_repeated_ids() {
        let mut rows = page([chunk_at(7), chunk_at(8)]);
        let tail = rows.clone();
        prepend_transcript_rows(&mut rows, page([chunk_at(5), chunk_at(6)]));
        assert_eq!(ids(&rows), ["msg-5", "msg-6", "msg-7", "msg-8"]);

        // An overlapping older page and a repeat inside it add nothing twice.
        let mut older = page([chunk_at(4), chunk_at(5)]);
        older.push(older[0].clone());
        prepend_transcript_rows(&mut rows, older);
        assert_eq!(
            ids(&rows),
            ["msg-4", "msg-5", "msg-6", "msg-7", "msg-8"],
            "a held row is not replaced or moved"
        );
        assert_eq!(&rows[3..], &tail[..], "the newer rows are untouched");

        prepend_transcript_rows(&mut rows, Vec::new());
        assert_eq!(rows.len(), 5);
    }

    #[test]
    fn a_tool_straddling_pages_keeps_one_card_with_the_real_start() {
        let mut started_tool = tool("t", "Bash");
        started_tool.started_at = at(100);
        started_tool.args_preview = r#"{"command":"ls"}"#.into();
        let older = page([chunk_at(1), (2, started(started_tool))]);
        // The newer page holds only the completion, so it synthesizes the start.
        let mut rows = page([(3, completed("t", false, "out"))]);
        assert_eq!(tool_of_rows(&rows, "start-t").name, "tool call");
        assert!(tool_of_rows(&rows, "start-t").started_at > at(100));

        prepend_transcript_rows(&mut rows, older);

        assert_eq!(ids(&rows), ["msg-1", "start-t", "done-t"]);
        let card = tool_of_rows(&rows, "start-t");
        assert_eq!(
            (card.name.as_str(), card.args_preview.as_str()),
            ("Bash", r#"{"command":"ls"}"#)
        );
        assert_eq!(card.started_at, at(100), "the real start time wins");
        assert_eq!(rows[1].at, at(100));
    }

    /// A row between the real start and the page seam stays after the merged start.
    #[test]
    fn a_merged_tool_start_takes_the_older_page_position() {
        let older = page([(1, started(tool("t", "Bash"))), chunk_at(2)]);
        let mut rows = page([(3, completed("t", false, "out"))]);
        prepend_transcript_rows(&mut rows, older);
        assert_eq!(ids(&rows), ["start-t", "msg-2", "done-t"]);
        assert_eq!(tool_of_rows(&rows, "start-t").name, "Bash");
    }

    /// A start held only as a placeholder takes its older page position even
    /// when no row new to `rows` follows it there.
    #[test]
    fn a_placeholder_start_moves_ahead_of_the_newer_page_rows() {
        let start = |seq, id: &str| (seq, started(tool(id, "Bash")));
        let done = |seq, id: &str| (seq, completed(id, false, "out"));
        for (older, newer, want) in [
            (
                page([start(1, "t")]),
                page([chunk_at(2), done(3, "t")]),
                vec!["start-t", "msg-2", "done-t"],
            ),
            (
                page([start(1, "a"), start(2, "b")]),
                page([done(3, "b"), done(4, "a")]),
                vec!["start-a", "start-b", "done-b", "done-a"],
            ),
        ] {
            let mut rows = newer;
            prepend_transcript_rows(&mut rows, older);
            assert_eq!(ids(&rows), want);
        }
    }

    /// A placeholder whose completion time equals the real start time still moves.
    #[test]
    fn a_placeholder_start_at_the_real_start_time_moves() {
        let mut real = tool("t", "Bash");
        real.started_at = at(200);
        let older = page([(1, started(real)), chunk_at(2)]);
        let mut rows = page([(3, completed("t", false, "out"))]);
        assert_eq!(tool_of_rows(&rows, "start-t").started_at, at(200));
        prepend_transcript_rows(&mut rows, older);
        assert_eq!(ids(&rows), ["start-t", "msg-2", "done-t"]);
    }

    /// An older page that repeats the rows held moves none of them, including
    /// one that starts at a held tool start.
    #[test]
    fn an_overlapping_older_page_keeps_a_held_tool_start_in_place() {
        let events = [
            chunk_at(1),
            (2, started(tool("t", "Bash"))),
            (3, completed("t", false, "out")),
        ];
        let held = page(events.clone());
        for from in [0, 1] {
            let mut rows = held.clone();
            prepend_transcript_rows(&mut rows, page(events[from..].to_vec()));
            assert_eq!(ids(&rows), ["msg-1", "start-t", "done-t"], "from {from}");
        }
    }

    fn tool_of_rows<'a>(rows: &'a [TranscriptRow], id: &str) -> &'a ToolCall {
        rows.iter()
            .find(|r| r.id == id)
            .and_then(|r| r.tool.as_ref())
            .unwrap()
    }
}
