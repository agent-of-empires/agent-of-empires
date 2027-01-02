use std::{collections::HashSet, convert::Infallible, fmt};

use serde::{Deserialize, Serialize};

use crate::time::Timestamp;

use super::event::View;
use super::storage::{
    Backend, Changes, DeltaOf, InputTool, Memory, Outputs, Part, Positions, RowOf, Rows, Set,
    ToolOf, Tools,
};
use super::{
    ToolOwner, TranscriptRow, TranscriptRowKind, UnfinishedToolOutput, LOAD_FAILED_PREFIX,
    WITHHELD_OUTPUT,
};
use crate::acp::establishment::NativeOperationId;
use crate::acp::event_sender::{EventMetadata, EventScope};
use crate::acp::protocol::{AcpPromptObservation, AcpPromptWindowId};
use crate::acp::state::{PayloadCollection, PromptHandoffFailure, ToolCall};

struct ToolUpdate<'a, B: Backend> {
    title: Option<B::Input<'a>>,
    args: Option<B::Input<'a>>,
    prompt: Option<B::Input<'a>>,
    diffs: Option<B::DiffsInput<'a>>,
    parent: Option<B::Input<'a>>,
    presentation: Option<B::PresentationInput<'a>>,
}

impl<B: Backend> Default for ToolUpdate<'_, B> {
    fn default() -> Self {
        Self {
            title: None,
            args: None,
            prompt: None,
            diffs: None,
            parent: None,
            presentation: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Buffer<Text> {
    pub first_seq: Option<u64>,
    pub text: Text,
    #[serde(default)]
    pub owner: Option<ToolOwner>,
}
impl<Text> Buffer<Text> {
    pub fn empty(text: Text) -> Self {
        Self {
            first_seq: None,
            text,
            owner: None,
        }
    }
    pub fn owned(text: Text, owner: Option<ToolOwner>) -> Self {
        Self {
            first_seq: None,
            text,
            owner,
        }
    }
}

#[derive(Clone, Copy)]
enum ToolSweep {
    All,
    Operation(NativeOperationId, Option<AcpPromptWindowId>),
}

fn sweep_includes<B: Backend>(sweep: ToolSweep, tool: &ToolLifecycle<B::Text>) -> bool {
    let output = match tool {
        ToolLifecycle::Buffered(output) | ToolLifecycle::Open(output) => output,
        ToolLifecycle::Terminal(_) => return false,
    };
    match (sweep, output.owner) {
        (ToolSweep::All, _) => true,
        (ToolSweep::Operation(id, _), Some(ToolOwner::Operation(owner))) => id == owner,
        (ToolSweep::Operation(_, window), Some(ToolOwner::WrittenWindow(owner))) => {
            window == Some(owner)
        }
        _ => false,
    }
}

fn closes_view<B: Backend>(view: &View<'_, B>, metadata: &EventMetadata) -> bool {
    matches!(
        view,
        View::AgentStartupError { .. } | View::IncompatibleAgent | View::AgentSwitched { .. }
    ) || (matches!(view, View::Stopped)
        && metadata.operation.is_none()
        && metadata.native_autonomous.is_none())
}

fn tool_sweep_view<B: Backend>(view: &View<'_, B>, metadata: &EventMetadata) -> Option<ToolSweep> {
    if closes_view(view, metadata) {
        return Some(ToolSweep::All);
    }
    if matches!(view, View::Stopped) && metadata.native_autonomous.is_none() {
        let operation = metadata.operation?;
        let window = ToolOwner::written_window(metadata)
            .filter(|window| metadata.output_uncertainty != Some(*window));
        return Some(ToolSweep::Operation(
            operation.correlation.operation_id,
            window,
        ));
    }
    None
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ToolLifecycle<Text> {
    Buffered(Buffer<Text>),
    Open(Buffer<Text>),
    Terminal(Buffer<Text>),
}
impl<Text> ToolLifecycle<Text> {
    pub fn finish(&mut self, empty: Text) -> Buffer<Text> {
        match std::mem::replace(self, Self::Terminal(Buffer::empty(empty))) {
            Self::Buffered(output) | Self::Open(output) | Self::Terminal(output) => output,
        }
    }
}

pub struct Projection<B: Backend> {
    pub unfinished: B::Outputs,
}

pub(crate) struct Core<B: Backend> {
    pub(super) backend: B,
    pub(super) rows: B::Rows,
    row_ids: B::Set,
    tool_starts: B::Positions,
    tools: B::Tools,
    retained_orphans: B::Outputs,
    elicitation_tool_ids: B::Set,
    open_message_group: Option<B::Text>,
    last_message_id: Option<B::Text>,
    turn_has_message_text: bool,
    open_thought_group: Option<B::Text>,
    last_thought_id: Option<B::Text>,
    thought_start_pending: bool,
    pub(super) prior_rows_unseen: bool,
    pub(super) last_seq: u64,
    turn_active: bool,
    turn_has_output: bool,
    steering: bool,
    pub(super) unprompted_turn: Option<u64>,
    pub(super) imported: Option<bool>,
    pub(super) active_operation: Option<NativeOperationId>,
    recorded_at: Option<Timestamp>,
}

impl<B: Backend> Core<B> {
    pub fn new(backend: B) -> Result<Self, B::Error> {
        Ok(Self {
            rows: backend.rows()?,
            row_ids: backend.set()?,
            tool_starts: backend.positions()?,
            tools: backend.tools()?,
            retained_orphans: backend.outputs()?,
            elicitation_tool_ids: backend.set()?,
            open_message_group: None,
            last_message_id: None,
            turn_has_message_text: false,
            open_thought_group: None,
            last_thought_id: None,
            thought_start_pending: false,
            prior_rows_unseen: false,
            last_seq: 0,
            turn_active: false,
            turn_has_output: false,
            steering: false,
            unprompted_turn: None,
            imported: None,
            active_operation: None,
            recorded_at: None,
            backend,
        })
    }

    pub fn into_projection(self) -> Result<Projection<B>, B::Error> {
        let mut unfinished = self.retained_orphans;
        for entry in self.tools.into_iter() {
            let (id, lifecycle) = entry?;
            if self
                .elicitation_tool_ids
                .contains(self.backend.borrow(&id))?
            {
                continue;
            }
            let (ToolLifecycle::Buffered(output)
            | ToolLifecycle::Open(output)
            | ToolLifecycle::Terminal(output)) = lifecycle;
            if let Some(first_seq) = output.first_seq {
                if self.backend.text_len(&output.text) != 0 {
                    unfinished.push(UnfinishedToolOutput {
                        tool_call_id: id,
                        text: output.text,
                        first_seq,
                    })?;
                }
            }
        }
        Ok(Projection { unfinished })
    }

    fn message_chunk<'a>(
        &mut self,
        text: B::Input<'a>,
        message_id: Option<B::Input<'a>>,
    ) -> Result<(B::Text, bool), B::Error> {
        let quota_notice = self.turn_has_message_text && self.backend.is_quota_notice(text)?;
        let changed_message = match (message_id, &self.last_message_id) {
            (Some(id), Some(previous)) => !self.backend.equal(previous, id)?,
            _ => false,
        };
        let message_start = quota_notice || changed_message;
        if let Some(id) = message_id {
            self.last_message_id = Some(self.backend.retain(id)?);
        }
        if !self.turn_has_message_text {
            self.turn_has_message_text = !self.backend.trim_empty(text)?;
        }
        if message_start {
            self.open_message_group = None;
        }
        let group = self.message_group()?;
        Ok((group, message_start))
    }

    fn thought_chunk<'a>(
        &mut self,
        text: B::Input<'a>,
        message_id: Option<B::Input<'a>>,
    ) -> Result<Option<(B::Text, bool)>, B::Error> {
        if let (Some(id), Some(previous)) = (message_id, &self.last_thought_id) {
            if !self.backend.equal(previous, id)? {
                self.open_thought_group = None;
                self.thought_start_pending = true;
            }
        }
        if let Some(id) = message_id {
            self.last_thought_id = Some(self.backend.retain(id)?);
        }
        if self.backend.trim_empty(text)? && self.open_thought_group.is_none() {
            return Ok(None);
        }
        let group = match &self.open_thought_group {
            Some(group) => group.clone(),
            None => {
                let group = self.fresh_group()?;
                self.open_thought_group = Some(group.clone());
                group
            }
        };
        Ok(Some((
            group,
            std::mem::take(&mut self.thought_start_pending),
        )))
    }

    pub(super) fn close_groups(&mut self) {
        self.open_message_group = None;
        self.open_thought_group = None;
    }

    fn close_other_groups(&mut self, event: &View<'_, B>) {
        if matches!(event, View::PromptHandoffFailed { .. }) {
            return;
        }
        if !matches!(
            event,
            View::AgentMessageChunk { .. } | View::AgentMessageImage { .. }
        ) {
            self.open_message_group = None;
        }
        if !matches!(event, View::AgentThoughtChunk { .. }) {
            self.open_thought_group = None;
        }
    }

    fn observe_import(&mut self, event: &View<'_, B>) {
        match event {
            View::UserPromptSent { imported, .. } => self.imported = Some(*imported),
            View::UserDiffCommentsPrompt { .. } | View::AcpSessionAssigned => {
                self.imported = Some(false);
            }
            View::ConversationCompacted => {
                self.imported.get_or_insert(true);
            }
            _ => {}
        }
    }

    fn observe_turn(
        &mut self,
        seq: u64,
        event: &View<'_, B>,
        metadata: &EventMetadata,
    ) -> Result<(), B::Error> {
        match event {
            View::UserPromptSent { synthesized, .. } => {
                self.begin_turn();
                self.unprompted_turn = synthesized.then_some(seq);
            }
            View::UserDiffCommentsPrompt { .. } => {
                self.begin_turn();
                self.unprompted_turn = None;
            }
            View::PromptCapabilities { steering } => self.steering = *steering,
            View::Stopped if closes_view(event, metadata) => {
                self.turn_active = false;
                self.unprompted_turn = Some(seq);
            }
            View::IncompatibleAgent => self.turn_active = false,
            View::AgentStartupError { .. } => {
                self.turn_active = false;
                self.turn_has_output = true;
            }
            View::ThinkingStarted if metadata.native_autonomous.is_none() => {
                self.turn_active = true;
                self.turn_has_output = true;
            }
            View::ToolCallStarted { tool_call } => {
                self.turn_has_output |= !self.elicitation_tool_ids.contains(tool_call.id)?;
            }
            View::ToolCallCompleted { tool_call_id, .. } => {
                self.turn_has_output |= !self.elicitation_tool_ids.contains(*tool_call_id)?;
            }
            View::ToolCallUpdated { tool_call_id, .. } => {
                self.turn_has_output |= !self.elicitation_tool_ids.contains(*tool_call_id)?
                    && self
                        .tools
                        .get(*tool_call_id)?
                        .is_none_or(|(_, tool)| matches!(&*tool, ToolLifecycle::Buffered(_)));
            }
            View::AgentMessageChunk { .. }
            | View::AgentMessageImage { .. }
            | View::AgentThoughtChunk { .. }
            | View::ConversationCompacted
            | View::SessionContextReset { .. }
            | View::PromptRuntimeError { .. }
            | View::SessionNotice { .. } => self.turn_has_output = true,
            _ => {}
        }
        Ok(())
    }

    pub fn observe_prior<'a>(
        &mut self,
        seq: u64,
        event: View<'a, B>,
        metadata: &EventMetadata,
    ) -> Result<(), B::Error> {
        if seq <= self.last_seq {
            return Ok(());
        }
        self.last_seq = seq;
        self.observe_import(&event);
        self.observe_turn(seq, &event, metadata)?;
        self.observe_operation(&event, metadata);
        self.close_other_groups(&event);
        let sweep = tool_sweep_view(&event, metadata);
        match event {
            View::ToolCallStarted { tool_call } => {
                if !self.elicitation_tool_ids.contains(tool_call.id)? {
                    self.track_tool_start(tool_call.id, true, ToolOwner::from_metadata(metadata))?;
                }
            }
            View::ToolCallUpdated { tool_call_id, .. } => {
                if !self.elicitation_tool_ids.contains(tool_call_id)? {
                    self.track_tool_start(tool_call_id, false, ToolOwner::from_metadata(metadata))?;
                }
            }
            View::ToolCallContent {
                tool_call_id,
                content,
            } => {
                self.buffer_tool_output(tool_call_id, content, ToolOwner::from_metadata(metadata))?
            }
            View::ElicitationRequested {
                tool_call_id: Some(id),
            } => {
                self.elicitation_tool_ids.insert(self.backend.retain(id)?)?;
                let backend = &self.backend;
                self.retained_orphans
                    .retain(|output| Ok(!backend.equal(&output.tool_call_id, id)?))?;
                self.finish_tool(id)?;
            }
            View::ToolCallCompleted { tool_call_id, .. } => {
                self.finish_tool(tool_call_id)?;
                self.elicitation_tool_ids.remove(tool_call_id)?;
            }
            View::AgentMessageChunk { text, message_id } => {
                self.message_chunk(text, message_id)?;
            }
            View::AgentMessageImage {
                text, message_id, ..
            } => {
                self.message_chunk(text, message_id)?;
            }
            View::AgentThoughtChunk { text, message_id } => {
                self.thought_chunk(text, message_id)?;
            }
            _ => {
                if let Some(sweep) = sweep {
                    self.sweep_open_tools(seq, false, sweep)?;
                }
            }
        }
        Ok(())
    }

    fn observe_operation(&mut self, event: &View<'_, B>, metadata: &EventMetadata) {
        let current = matches!(
            metadata.scope,
            EventScope::SessionCurrent | EventScope::OperationCurrent
        );
        match event {
            View::ThinkingStarted if current && metadata.native_autonomous.is_none() => {
                self.active_operation = metadata.operation.map(|o| o.correlation.operation_id)
            }
            View::AgentSwitched { .. } | View::AcpConnectionUnavailable if current => {
                self.active_operation = None
            }
            View::Stopped | View::PromptRuntimeError { .. }
                if metadata
                    .operation
                    .is_some_and(|o| self.active_operation == Some(o.correlation.operation_id)) =>
            {
                self.active_operation = None
            }
            _ => {}
        }
    }

    pub fn apply_recorded<'a>(
        &mut self,
        seq: u64,
        event: View<'a, B>,
        recorded_at: Option<Timestamp>,
        metadata: &EventMetadata,
    ) -> Result<B::Changes, B::Error> {
        self.recorded_at = recorded_at;
        let result = self.apply(seq, event, metadata);
        self.recorded_at = None;
        result
    }

    pub(super) fn apply<'a>(
        &mut self,
        seq: u64,
        event: View<'a, B>,
        metadata: &EventMetadata,
    ) -> Result<B::Changes, B::Error> {
        if seq <= self.last_seq {
            return Ok(self.backend.changes());
        }
        self.last_seq = seq;
        self.observe_import(&event);
        self.close_other_groups(&event);
        self.observe_operation(&event, metadata);
        let sweep = tool_sweep_view(&event, metadata);
        match event {
            View::AgentMessageChunk { text, message_id } => {
                let (group, message_start) = self.message_chunk(text, message_id)?;
                self.turn_has_output = true;
                let id = self
                    .backend
                    .text(&[Part::Literal("msg-"), Part::Number(seq)])?;
                let mut row = self.row(
                    id,
                    group,
                    TranscriptRowKind::Message,
                    self.backend.retain(text)?,
                );
                row.message_start = message_start;
                self.append_one(row)
            }
            View::AgentMessageImage {
                text,
                mime_type,
                data,
                uri,
                message_id,
            } => {
                let (group, message_start) = self.message_chunk(text, message_id)?;
                self.turn_has_output = true;
                let id = self
                    .backend
                    .text(&[Part::Literal("msg-"), Part::Number(seq)])?;
                let mut row = self.row(
                    id,
                    group,
                    TranscriptRowKind::Message,
                    self.backend.retain(text)?,
                );
                row.message_start = message_start;
                row.output = self.backend.image_output(mime_type, data, uri)?;
                self.append_one(row)
            }
            View::AgentThoughtChunk { text, message_id } => {
                self.turn_has_output = true;
                let Some((group, message_start)) = self.thought_chunk(text, message_id)? else {
                    return Ok(self.backend.changes());
                };
                let id = self
                    .backend
                    .text(&[Part::Literal("thought-"), Part::Number(seq)])?;
                let mut row = self.row(
                    id,
                    group,
                    TranscriptRowKind::Thinking,
                    self.backend.retain(text)?,
                );
                row.message_start = message_start;
                self.append_one(row)
            }
            View::UserPromptSent {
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
                self.unprompted_turn = synthesized.then_some(seq);
                if synthesized {
                    return Ok(self.backend.changes());
                }
                let id = match prompt_id {
                    Some(id) if self.backend.input_len(id) != 0 => self.backend.retain(id)?,
                    _ => self
                        .backend
                        .text(&[Part::Literal("user-seq-"), Part::Number(seq)])?,
                };
                let mut row = self.grouped_row(
                    id,
                    TranscriptRowKind::UserPrompt,
                    self.backend.retain(text)?,
                )?;
                row.attachments = self.backend.retain_attachments(attachments)?;
                row.origin_plugin = origin_plugin
                    .map(|value| self.backend.retain(value))
                    .transpose()?;
                row.origin_session = origin_session
                    .map(|value| self.backend.retain(value))
                    .transpose()?;
                row.merged_prompt_ids = self.backend.retain_prompt_ids(merged_prompt_ids)?;
                row.prompt_seq = Some(seq);
                let existing = if self.row_ids.contains(self.backend.borrow(&row.id))? {
                    self.find_row(|existing| {
                        self.backend
                            .equal(&existing.id, self.backend.borrow(&row.id))
                    })?
                } else {
                    None
                };
                match existing {
                    Some(index) => {
                        let backend = &self.backend;
                        let tool_starts = &mut self.tool_starts;
                        let delta = self.rows.update(index, |existing| {
                            if existing.kind == TranscriptRowKind::ToolStart {
                                if let Some(id) = existing.tool_call_id.as_ref() {
                                    tool_starts.remove(backend.borrow(id))?;
                                }
                            }
                            row.seq = existing.seq;
                            row.imported = existing.imported;
                            row.unprompted_turn = existing.unprompted_turn;
                            row.group_id = existing.group_id.clone();
                            *existing = row;
                            Ok(patch::<B>(existing))
                        })?;
                        self.one(delta)
                    }
                    None => self.append_one(row),
                }
            }
            View::PromptHandoffFailed { row_id, failure } => {
                if !self.row_ids.contains(row_id)? {
                    return Ok(self.backend.changes());
                }
                let index = self.find_row(|row| {
                    Ok(row.prompt_seq == Some(failure.attempt)
                        && self.backend.equal(&row.id, row_id)?)
                })?;
                let Some(index) = index else {
                    return Ok(self.backend.changes());
                };
                let failure = PromptHandoffFailure {
                    outcome: failure.outcome,
                    reason: self.backend.retain(failure.reason)?,
                    attempt: failure.attempt,
                };
                let delta = self.rows.update(index, |row| {
                    row.handoff_failure = Some(failure);
                    Ok(patch::<B>(row))
                })?;
                self.one(delta)
            }
            View::UserDiffCommentsPrompt {
                intro,
                outro,
                is_multi_repo,
                comments,
                assembled_markdown,
            } => {
                self.begin_turn();
                self.unprompted_turn = None;
                let id = self
                    .backend
                    .text(&[Part::Literal("user-seq-"), Part::Number(seq)])?;
                let mut row = self.grouped_row(
                    id,
                    TranscriptRowKind::UserDiffComments,
                    self.backend.retain(assembled_markdown)?,
                )?;
                row.diff_comments =
                    Some(
                        self.backend
                            .comments(intro, outro, is_multi_repo, comments)?,
                    );
                self.append_one(row)
            }
            View::ToolCallStarted { tool_call } => {
                self.on_tool_started(tool_call, ToolOwner::from_metadata(metadata))
            }
            View::ToolCallCompleted {
                tool_call_id,
                is_error,
                content,
                output,
                completed_at,
                async_subagent,
                output_redacted,
            } => {
                if self.elicitation_tool_ids.remove(tool_call_id)? {
                    self.finish_tool(tool_call_id)?;
                    return Ok(self.backend.changes());
                }
                let known = self
                    .tools
                    .get(tool_call_id)?
                    .is_some_and(|(_, state)| match &*state {
                        ToolLifecycle::Open(_) => !self.prior_rows_unseen,
                        ToolLifecycle::Terminal(_) => true,
                        ToolLifecycle::Buffered(_) => false,
                    });
                let mut changes = if known {
                    self.backend.changes()
                } else {
                    self.ensure_tool_start(
                        tool_call_id,
                        &ToolUpdate::default(),
                        completed_at,
                        None,
                    )?
                };
                self.turn_has_output = true;
                let mut row = self.completion_row(seq, tool_call_id, is_error, content)?;
                row.at = completed_at;
                row.output = self.backend.retain_output(output)?;
                row.async_subagent = async_subagent;
                row.output_redacted = output_redacted;
                if output_redacted {
                    row.text = self.backend.text(&[Part::Literal(WITHHELD_OUTPUT)])?;
                }
                changes.push(self.append(row)?)?;
                Ok(changes)
            }
            View::ToolCallContent {
                tool_call_id,
                content,
            } => {
                self.buffer_tool_output(tool_call_id, content, ToolOwner::from_metadata(metadata))?;
                if !matches!(
                    self.tools.get(tool_call_id)?,
                    Some((_, state)) if matches!(&*state, ToolLifecycle::Open(_))
                ) {
                    return Ok(self.backend.changes());
                }
                let Some(index) = self.find_tool_start(tool_call_id)? else {
                    return Ok(self.backend.changes());
                };
                let output = self.backend.text_output(content)?;
                let delta = self.rows.update(index, |row| {
                    row.output = output;
                    Ok(patch::<B>(row))
                })?;
                self.one(delta)
            }
            View::ToolCallUpdated {
                tool_call_id,
                title,
                args_preview,
                prompt,
                started_at,
                diffs,
                parent_tool_call_id,
                tool_presentation,
            } => self.on_tool_updated(
                tool_call_id,
                ToolUpdate {
                    title,
                    args: args_preview,
                    prompt,
                    diffs: diffs.filter(|value| !value.is_empty()),
                    parent: parent_tool_call_id,
                    presentation: tool_presentation,
                },
                started_at,
                ToolOwner::from_metadata(metadata),
            ),
            View::ElicitationRequested { tool_call_id } => {
                let Some(id) = tool_call_id else {
                    return Ok(self.backend.changes());
                };
                self.elicitation_tool_ids.insert(self.backend.retain(id)?)?;
                let backend = &self.backend;
                self.retained_orphans
                    .retain(|output| Ok(!backend.equal(&output.tool_call_id, id)?))?;
                self.finish_tool(id)?;
                self.remove_rows_for_tool(id)
            }
            View::ElicitationResolved { nonce, answers } => {
                let id = self
                    .backend
                    .text(&[Part::Literal("elicitation-"), Part::Text(nonce)])?;
                if answers.is_empty() || self.row_ids.contains(self.backend.borrow(&id))? {
                    return Ok(self.backend.changes());
                }
                let text = self.backend.answers_text(answers)?;
                let mut row = self.grouped_row(id, TranscriptRowKind::ElicitationAnswered, text)?;
                row.elicitation_answers = self.backend.retain_answers(answers)?;
                self.append_one(row)
            }
            View::Stopped => {
                if metadata.operation.is_none() && metadata.native_autonomous.is_none() {
                    self.turn_active = false;
                    self.unprompted_turn = Some(seq);
                }
                let mut changes = match sweep {
                    Some(sweep) => self.sweep_open_tools(seq, true, sweep)?,
                    None => self.backend.changes(),
                };
                let uncertain = matches!(
                    (metadata.prompt_observation, metadata.output_uncertainty),
                    (
                        Some(AcpPromptObservation::Written { window_id }),
                        Some(uncertain)
                    ) if window_id == uncertain
                );
                if metadata.operation.is_some_and(|o| o.outcome.is_some()) && uncertain {
                    let text = self.backend.text(&[Part::Literal(
                        "Part of this answer may belong to another prompt.",
                    )])?;
                    changes.push(self.notice(seq, text)?)?;
                }
                Ok(changes)
            }
            View::AgentStartupError { message } => {
                let mut changes = self.sweep_open_tools(seq, true, ToolSweep::All)?;
                self.turn_active = false;
                self.turn_has_output = true;
                let text = self
                    .backend
                    .text(&[Part::Literal("agent startup failed: "), Part::Text(message)])?;
                changes.push(self.notice(seq, text)?)?;
                Ok(changes)
            }
            View::AcpConnectionUnavailable => {
                let text = self.backend.text(&[Part::Literal(
                    "The connection to the agent was lost. Restart the session to try again.",
                )])?;
                let delta = self.notice(seq, text)?;
                self.one(delta)
            }
            View::IncompatibleAgent => {
                let changes = self.sweep_open_tools(seq, true, ToolSweep::All)?;
                self.turn_active = false;
                Ok(changes)
            }
            View::AgentSwitched { from, to, reason } => {
                let mut changes = self.sweep_open_tools(seq, true, ToolSweep::All)?;
                let id = self
                    .backend
                    .text(&[Part::Literal("agent-switched-"), Part::Number(seq)])?;
                let text = self.backend.text(&[
                    Part::Literal("Switched structured view agent from "),
                    Part::Text(from),
                    Part::Literal(" to "),
                    Part::Text(to),
                    Part::Literal(" ("),
                    Part::Text(reason),
                    Part::Literal(")."),
                ])?;
                changes.push(self.push(id, TranscriptRowKind::SessionCleared, text)?)?;
                Ok(changes)
            }
            View::SessionCleared => {
                let id = self
                    .backend
                    .text(&[Part::Literal("cleared-"), Part::Number(seq)])?;
                let text = self.backend.text(&[Part::Literal(
                    "Conversation cleared, the model no longer remembers earlier turns.",
                )])?;
                let mut row = self.grouped_row(id, TranscriptRowKind::SessionCleared, text)?;
                row.clear_after_seq = metadata.clear_after_seq;
                self.append_one(row)
            }
            View::ConversationCompacted => {
                self.turn_has_output = true;
                let id = self
                    .backend
                    .text(&[Part::Literal("compacted-"), Part::Number(seq)])?;
                let text = self.backend.text(&[Part::Literal("Conversation compacted; earlier turns above are summarised in the model's context.")])?;
                self.push_one(id, TranscriptRowKind::Compacted, text)
            }
            View::ConversationCompactionSummary {
                compaction_id,
                text,
            } => {
                let id = self.backend.text(&[
                    Part::Literal("compaction-summary-"),
                    Part::Text(compaction_id),
                ])?;
                match self.find_row(|row| self.backend.equal(&row.id, self.backend.borrow(&id)))? {
                    Some(index) => {
                        let backend = &self.backend;
                        let delta = self.rows.update(index, |row| {
                            backend.replace(&mut row.text, text)?;
                            Ok(patch::<B>(row))
                        })?;
                        self.one(delta)
                    }
                    None => self.push_one(
                        id,
                        TranscriptRowKind::CompactionSummary,
                        self.backend.retain(text)?,
                    ),
                }
            }
            View::SessionContextReset { reason } => {
                let prior = self
                    .find_row(|row| {
                        Ok(matches!(
                            row.kind,
                            TranscriptRowKind::UserPrompt | TranscriptRowKind::UserDiffComments
                        ))
                    })?
                    .is_some();
                if !prior
                    && (self.backend.input_len(reason) == 0
                        || self.backend.starts_with(reason, LOAD_FAILED_PREFIX)?)
                {
                    return Ok(self.backend.changes());
                }
                let text = if self.backend.input_len(reason) == 0 {
                    self.backend.text(&[Part::Literal(
                        "Conversation context reset; agent transcript was unavailable.",
                    )])?
                } else {
                    self.backend.retain(reason)?
                };
                self.turn_has_output = true;
                let id = self
                    .backend
                    .text(&[Part::Literal("reset-"), Part::Number(seq)])?;
                self.push_one(id, TranscriptRowKind::ContextReset, text)
            }
            View::PromptRuntimeError { message } => {
                self.turn_has_output = true;
                let text = self
                    .backend
                    .text(&[Part::Literal("prompt failed: "), Part::Text(message)])?;
                let delta = self.notice(seq, text)?;
                self.one(delta)
            }
            View::ModeSwitchFailed { mode_id, reason } => {
                let text = self.backend.text(&[
                    Part::Literal("mode switch to \""),
                    Part::Text(mode_id),
                    Part::Literal("\" failed: "),
                    Part::Text(reason),
                ])?;
                let delta = self.notice(seq, text)?;
                self.one(delta)
            }
            View::SessionNotice {
                severity,
                title,
                description,
                key,
            } => {
                self.turn_has_output = true;
                let id = match key {
                    Some(key) => self
                        .backend
                        .text(&[Part::Literal("notice-"), Part::Text(key)])?,
                    None => self
                        .backend
                        .text(&[Part::Literal("notice-"), Part::Number(seq)])?,
                };
                let description = description
                    .map(|value| self.backend.trim(value))
                    .transpose()?
                    .filter(|value| self.backend.input_len(*value) != 0);
                let text = match description {
                    Some(description) => self.backend.text(&[
                        Part::Text(severity),
                        Part::Literal(": "),
                        Part::Text(title),
                        Part::Literal(": "),
                        Part::Text(description),
                    ])?,
                    None => self.backend.text(&[
                        Part::Text(severity),
                        Part::Literal(": "),
                        Part::Text(title),
                    ])?,
                };
                match self.find_row(|row| self.backend.equal(&row.id, self.backend.borrow(&id)))? {
                    Some(index) => {
                        let delta = self.rows.update(index, |row| {
                            row.text = text;
                            Ok(patch::<B>(row))
                        })?;
                        self.one(delta)
                    }
                    None => self.push_one(id, TranscriptRowKind::Advisory, text),
                }
            }
            View::RateLimitAutoResumed { resets_at, manual } => {
                let how = if manual { "resumed" } else { "auto-resumed" };
                let date = resets_at.to_string();
                let text = self.backend.text(&[
                    Part::Literal(how),
                    Part::Literal(" at "),
                    Part::Literal(&date),
                    Part::Literal(" after rate-limit park"),
                ])?;
                let delta = self.notice(seq, text)?;
                self.one(delta)
            }
            View::ConversationSummary { text } => {
                let id = self
                    .backend
                    .text(&[Part::Literal("summary-"), Part::Number(seq)])?;
                self.push_one(id, TranscriptRowKind::Summary, self.backend.retain(text)?)
            }
            View::ThinkingStarted if metadata.native_autonomous.is_some() => {
                Ok(self.backend.changes())
            }
            View::ThinkingStarted => {
                self.turn_active = true;
                self.turn_has_output = true;
                Ok(self.backend.changes())
            }
            View::PromptCapabilities { steering } => {
                self.steering = steering;
                Ok(self.backend.changes())
            }
            View::Other | View::AcpSessionAssigned => Ok(self.backend.changes()),
        }
    }

    fn track_tool_start<'a>(
        &mut self,
        id: B::Input<'a>,
        reopen_terminal: bool,
        owner: Option<ToolOwner>,
    ) -> Result<bool, B::Error> {
        let current = self.tools.get(id)?.map(|(cursor, state)| {
            (
                cursor,
                match &*state {
                    ToolLifecycle::Buffered(_) => 1,
                    ToolLifecycle::Terminal(_) if reopen_terminal => 2,
                    _ => 0,
                },
            )
        });
        let reopened = matches!(&current, Some((_, 2)));
        match current {
            Some((cursor, 1)) => {
                let empty = self.backend.empty_text();
                self.tools.update(cursor, |state| {
                    let mut output = state.finish(empty);
                    output.owner = owner;
                    *state = ToolLifecycle::Open(output);
                    Ok(())
                })?;
                self.tools.promote(cursor)?;
            }
            Some((cursor, 2)) => {
                let empty = self.backend.empty_text();
                self.tools.update(cursor, |state| {
                    *state = ToolLifecycle::Open(Buffer::owned(empty, owner));
                    Ok(())
                })?;
                self.tools.promote(cursor)?;
            }
            Some(_) => {}
            None => self.tools.insert(
                self.backend.retain(id)?,
                ToolLifecycle::Open(Buffer::owned(self.backend.empty_text(), owner)),
            )?,
        }
        Ok(reopened)
    }

    fn buffer_tool_output<'a>(
        &mut self,
        id: B::Input<'a>,
        content: B::Input<'a>,
        owner: Option<ToolOwner>,
    ) -> Result<(), B::Error> {
        if self.elicitation_tool_ids.contains(id)? {
            return Ok(());
        }
        let cursor = self.tools.get(id)?.map(|(cursor, _)| cursor);
        match cursor {
            Some(cursor) => {
                let backend = &self.backend;
                let seq = self.last_seq;
                self.tools.update(cursor, |state| {
                    let (ToolLifecycle::Buffered(output)
                    | ToolLifecycle::Open(output)
                    | ToolLifecycle::Terminal(output)) = state;
                    output.first_seq.get_or_insert(seq);
                    backend.replace(&mut output.text, content)
                })?;
            }
            None => self.tools.insert(
                self.backend.retain(id)?,
                ToolLifecycle::Buffered(Buffer {
                    first_seq: Some(self.last_seq),
                    text: self.backend.retain(content)?,
                    owner,
                }),
            )?,
        }
        Ok(())
    }

    fn finish_tool<'a>(&mut self, id: B::Input<'a>) -> Result<B::Text, B::Error> {
        let cursor = self.tools.get(id)?.map(|(cursor, _)| cursor);
        let empty = self.backend.empty_text();
        match cursor {
            Some(cursor) => self
                .tools
                .update(cursor, |state| Ok(state.finish(empty).text)),
            None => {
                self.tools.insert(
                    self.backend.retain(id)?,
                    ToolLifecycle::Terminal(Buffer::empty(empty)),
                )?;
                Ok(self.backend.empty_text())
            }
        }
    }

    fn on_tool_started<'a>(
        &mut self,
        tool: InputTool<'a, B>,
        owner: Option<ToolOwner>,
    ) -> Result<B::Changes, B::Error> {
        if self.elicitation_tool_ids.contains(tool.id)? {
            return Ok(self.backend.changes());
        }
        let reopened = self.track_tool_start(tool.id, true, owner)?;
        self.turn_has_output = true;
        let Some(index) = self.find_tool_start(tool.id)? else {
            let tool = self.backend.retain_tool(tool)?;
            let row = self.tool_start_row(tool)?;
            return self.append_one(row);
        };
        let backend = &self.backend;
        let delta = self.rows.update(index, |row| {
            let merged = match row.tool.as_ref() {
                Some(previous) if !reopened => backend.merge_tool(previous, tool)?,
                _ => backend.retain_tool(tool)?,
            };
            row.text = merged.name.clone();
            row.at = merged.started_at;
            row.tool = Some(merged);
            Ok(patch::<B>(row))
        })?;
        self.one(delta)
    }

    fn on_tool_updated<'a>(
        &mut self,
        id: B::Input<'a>,
        update: ToolUpdate<'a, B>,
        started_at: Option<Timestamp>,
        owner: Option<ToolOwner>,
    ) -> Result<B::Changes, B::Error> {
        let terminal = self
            .tools
            .get(id)?
            .is_some_and(|(_, state)| matches!(&*state, ToolLifecycle::Terminal(_)));
        if self.elicitation_tool_ids.contains(id)?
            || (terminal && self.find_tool_start(id)?.is_none())
        {
            return Ok(self.backend.changes());
        }
        let mut synthesized = self.ensure_tool_start(
            id,
            &update,
            started_at.unwrap_or_else(|| self.clock()),
            owner,
        )?;
        if !synthesized.is_empty() {
            if let Some(parent) = update.parent {
                let index = self.find_tool_start(id)?.expect("tool start exists");
                let backend = &self.backend;
                let delta = self.rows.update(index, |row| {
                    let tool = row.tool.as_mut().expect("tool start carries its payload");
                    tool.parent_tool_call_id = Some(backend.retain(parent)?);
                    Ok(patch::<B>(row))
                })?;
                synthesized.push(delta)?;
            }
            return Ok(synthesized);
        }
        let index = self.find_tool_start(id)?.expect("tool start exists");
        let backend = &self.backend;
        let delta = self.rows.update(index, |row| {
            if let Some(title) = update.title {
                backend.replace(&mut row.text, title)?;
            }
            if let Some(tool) = row.tool.as_mut() {
                if let Some(title) = update.title {
                    backend.replace(&mut tool.name, title)?;
                }
                if let Some(args) = update.args {
                    if update.prompt.is_some()
                        || !backend.ends_with(args, crate::acp::state::ARGS_CUT_MARKER)?
                    {
                        match update.prompt {
                            Some(value) => match tool.prompt.as_mut() {
                                Some(stored) => backend.replace(stored, value)?,
                                None => tool.prompt = Some(backend.retain(value)?),
                            },
                            None => tool.prompt = None,
                        }
                    }
                    backend.replace(&mut tool.args_preview, args)?;
                }
                if let Some(started_at) = started_at {
                    tool.started_at = started_at;
                }
                if let Some(diffs) = update.diffs {
                    tool.diffs = backend.retain_diffs(diffs)?;
                }
                if tool.parent_tool_call_id.is_none() {
                    tool.parent_tool_call_id = update
                        .parent
                        .map(|value| backend.retain(value))
                        .transpose()?;
                }
                if let Some(presentation) = update.presentation {
                    tool.tool_presentation = backend
                        .merge_presentation(Some(presentation), tool.tool_presentation.as_ref())?;
                }
            }
            Ok(patch::<B>(row))
        })?;
        self.one(delta)
    }

    fn ensure_tool_start<'a>(
        &mut self,
        id: B::Input<'a>,
        update: &ToolUpdate<'a, B>,
        started_at: Timestamp,
        owner: Option<ToolOwner>,
    ) -> Result<B::Changes, B::Error> {
        if self.find_tool_start(id)?.is_some() {
            return Ok(self.backend.changes());
        }
        self.track_tool_start(id, false, owner)?;
        self.turn_has_output = true;
        let tool = ToolCall {
            id: self.backend.retain(id)?,
            name: match update
                .title
                .filter(|name| self.backend.input_len(*name) != 0)
            {
                Some(name) => self.backend.retain(name)?,
                None => self.backend.text(&[Part::Literal("tool call")])?,
            },
            kind: self.backend.text(&[Part::Literal("other")])?,
            args_preview: match update.args {
                Some(args) => self.backend.retain(args)?,
                None => self.backend.empty_text(),
            },
            prompt: update
                .prompt
                .map(|value| self.backend.retain(value))
                .transpose()?,
            started_at,
            parent_tool_call_id: None,
            memory_recall: None,
            tool_presentation: self.backend.merge_presentation(update.presentation, None)?,
            diffs: update
                .diffs
                .map(|value| self.backend.retain_diffs(value))
                .transpose()?
                .unwrap_or_default(),
        };
        let row = self.tool_start_row(tool)?;
        self.append_one(row)
    }

    fn completion_row<'a>(
        &mut self,
        seq: u64,
        id: B::Input<'a>,
        is_error: bool,
        content: B::Input<'a>,
    ) -> Result<RowOf<B>, B::Error> {
        let buffered = self.finish_tool(id)?;
        let text = if self.backend.input_len(content) != 0 {
            self.backend.retain(content)?
        } else if self.backend.text_len(&buffered) != 0 {
            buffered
        } else {
            self.backend.text(&[Part::Literal(if is_error {
                "tool failed"
            } else {
                "completed"
            })])?
        };
        let base = self
            .backend
            .text(&[Part::Literal("done-"), Part::Text(id)])?;
        let row_id = if self.row_ids.contains(self.backend.borrow(&base))? {
            self.backend.text(&[
                Part::Text(self.backend.borrow(&base)),
                Part::Literal("-"),
                Part::Number(seq),
            ])?
        } else {
            base
        };
        let group = self
            .backend
            .text(&[Part::Literal("tool-"), Part::Text(id)])?;
        let mut row = self.row(
            row_id,
            group,
            if is_error {
                TranscriptRowKind::ToolError
            } else {
                TranscriptRowKind::ToolComplete
            },
            text,
        );
        row.tool_call_id = Some(self.backend.retain(id)?);
        Ok(row)
    }

    fn sweep_open_tools(
        &mut self,
        seq: u64,
        emit_rows: bool,
        sweep: ToolSweep,
    ) -> Result<B::Changes, B::Error> {
        let now = emit_rows.then(|| self.clock());
        let mut changes = self.backend.changes();
        let mut after = None;
        loop {
            let next = self.tools.next(after)?.map(|(cursor, id, state)| {
                if !sweep_includes::<B>(sweep, &state) {
                    return (cursor, 0, None);
                }
                let (kind, output) = match &*state {
                    ToolLifecycle::Buffered(output) => (1, output),
                    ToolLifecycle::Open(output) => (2, output),
                    ToolLifecycle::Terminal(output) => (0, output),
                };
                let need_id = (kind == 2 && emit_rows)
                    || (kind == 1
                        && output.first_seq.is_some()
                        && self.backend.text_len(&output.text) != 0);
                (cursor, kind, need_id.then(|| (*id).clone()))
            });
            let Some((cursor, kind, id)) = next else {
                break;
            };
            after = Some(cursor);
            if kind == 0 {
                continue;
            }
            let empty = self.backend.empty_text();
            let output = self.tools.update(cursor, |state| Ok(state.finish(empty)))?;
            if kind == 1 {
                if let (Some(id), Some(first_seq)) = (id, output.first_seq) {
                    self.retained_orphans.push(UnfinishedToolOutput {
                        tool_call_id: id,
                        text: output.text,
                        first_seq,
                    })?;
                }
            } else if emit_rows {
                let id = id.expect("open tool id");
                if self.prior_rows_unseen {
                    let started = self.ensure_tool_start(
                        self.backend.borrow(&id),
                        &ToolUpdate::default(),
                        now.expect("sweep timestamp"),
                        None,
                    )?;
                    for delta in started.into_iter() {
                        changes.push(delta?)?;
                    }
                }
                let row_id = self.backend.text(&[
                    Part::Literal("stopped-"),
                    Part::Text(self.backend.borrow(&id)),
                    Part::Literal("-"),
                    Part::Number(seq),
                ])?;
                let group = self
                    .backend
                    .text(&[Part::Literal("tool-"), Part::Text(self.backend.borrow(&id))])?;
                let mut row = self.row(row_id, group, TranscriptRowKind::ToolStopped, output.text);
                row.at = now.expect("sweep timestamp");
                row.tool_call_id = Some(id);
                changes.push(self.append(row)?)?;
            }
        }
        Ok(changes)
    }

    fn remove_rows_for_tool<'a>(&mut self, id: B::Input<'a>) -> Result<B::Changes, B::Error> {
        let mut changes = self.backend.changes();
        let backend = &self.backend;
        self.rows.retain(|row| {
            let remove = match row.tool_call_id.as_ref() {
                Some(value) => backend.equal(value, id)?,
                None => false,
            };
            if remove {
                changes.push(super::TranscriptDelta::Remove(row.id.clone()))?;
            }
            Ok(!remove)
        })?;
        if !changes.is_empty() {
            self.row_ids.clear()?;
            self.tool_starts.clear()?;
            for index in 0..self.rows.len() {
                let row = self.rows.read(index)?;
                self.row_ids.insert(row.id.clone())?;
                if row.kind == TranscriptRowKind::ToolStart {
                    if let Some(id) = row.tool_call_id.as_ref() {
                        self.tool_starts.insert(id.clone(), index)?;
                    }
                }
            }
        }
        Ok(changes)
    }

    fn clock(&self) -> Timestamp {
        self.recorded_at.unwrap_or_else(Timestamp::now)
    }

    fn row(
        &self,
        id: B::Text,
        group_id: B::Text,
        kind: TranscriptRowKind,
        text: B::Text,
    ) -> RowOf<B> {
        TranscriptRow {
            id,
            seq: 0,
            clear_after_seq: None,
            group_id,
            kind,
            at: self.clock(),
            text,
            tool_call_id: None,
            tool: None,
            output: B::Output::default(),
            attachments: B::Attachments::default(),
            origin_plugin: None,
            origin_session: None,
            merged_prompt_ids: B::PromptIds::default(),
            prompt_seq: None,
            handoff_failure: None,
            diff_comments: None,
            elicitation_answers: B::Answers::default(),
            async_subagent: false,
            output_redacted: false,
            message_start: false,
            unprompted_turn: self.unprompted_turn,
            imported: self.imported == Some(true),
        }
    }
    fn tool_start_row(&self, tool: ToolOf<B>) -> Result<RowOf<B>, B::Error> {
        let id = self.backend.text(&[
            Part::Literal("start-"),
            Part::Text(self.backend.borrow(&tool.id)),
        ])?;
        let group = self.backend.text(&[
            Part::Literal("tool-"),
            Part::Text(self.backend.borrow(&tool.id)),
        ])?;
        let mut row = self.row(id, group, TranscriptRowKind::ToolStart, tool.name.clone());
        row.at = tool.started_at;
        row.tool_call_id = Some(tool.id.clone());
        row.tool = Some(tool);
        Ok(row)
    }
    fn append(&mut self, mut row: RowOf<B>) -> Result<DeltaOf<B>, B::Error> {
        row.seq = self.last_seq;
        self.row_ids.insert(row.id.clone())?;
        let index = self.rows.len();
        self.rows.push(&row)?;
        if row.kind == TranscriptRowKind::ToolStart {
            if let Some(id) = row.tool_call_id.as_ref() {
                self.tool_starts.insert(id.clone(), index)?;
            }
        }
        Ok(super::TranscriptDelta::Append(row))
    }
    fn one(&self, delta: DeltaOf<B>) -> Result<B::Changes, B::Error> {
        let mut changes = self.backend.changes();
        changes.push(delta)?;
        Ok(changes)
    }
    fn append_one(&mut self, row: RowOf<B>) -> Result<B::Changes, B::Error> {
        let delta = self.append(row)?;
        self.one(delta)
    }
    fn grouped_row(
        &mut self,
        id: B::Text,
        kind: TranscriptRowKind,
        text: B::Text,
    ) -> Result<RowOf<B>, B::Error> {
        let group = self.fresh_group()?;
        Ok(self.row(id, group, kind, text))
    }
    fn push(
        &mut self,
        id: B::Text,
        kind: TranscriptRowKind,
        text: B::Text,
    ) -> Result<DeltaOf<B>, B::Error> {
        let row = self.grouped_row(id, kind, text)?;
        self.append(row)
    }
    fn push_one(
        &mut self,
        id: B::Text,
        kind: TranscriptRowKind,
        text: B::Text,
    ) -> Result<B::Changes, B::Error> {
        let delta = self.push(id, kind, text)?;
        self.one(delta)
    }
    fn notice(&mut self, seq: u64, text: B::Text) -> Result<DeltaOf<B>, B::Error> {
        let id = self
            .backend
            .text(&[Part::Literal("notice-"), Part::Number(seq)])?;
        self.push(id, TranscriptRowKind::Notice, text)
    }
    fn fresh_group(&mut self) -> Result<B::Text, B::Error> {
        self.backend
            .text(&[Part::Literal("g"), Part::Number(self.last_seq)])
    }
    fn message_group(&mut self) -> Result<B::Text, B::Error> {
        if let Some(group) = &self.open_message_group {
            return Ok(group.clone());
        }
        let group = self.fresh_group()?;
        self.open_message_group = Some(group.clone());
        Ok(group)
    }
    fn begin_turn(&mut self) {
        self.last_message_id = None;
        self.turn_has_message_text = false;
        self.last_thought_id = None;
        self.thought_start_pending = false;
        let steered = self.turn_active && self.steering;
        self.turn_active = true;
        if !steered {
            self.turn_has_output = false;
        }
    }
    fn find_row(
        &self,
        mut predicate: impl FnMut(&RowOf<B>) -> Result<bool, B::Error>,
    ) -> Result<Option<u64>, B::Error> {
        for index in 0..self.rows.len() {
            if predicate(&*self.rows.read(index)?)? {
                return Ok(Some(index));
            }
        }
        Ok(None)
    }
    fn find_tool_start<'a>(&self, id: B::Input<'a>) -> Result<Option<u64>, B::Error> {
        self.tool_starts.get(id)
    }
}

fn patch<B: Backend>(row: &RowOf<B>) -> DeltaOf<B> {
    super::TranscriptDelta::Patch {
        id: row.id.clone(),
        row: row.clone(),
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TranscriptPrefixState {
    last_seq: u64,
    turn_has_message_text: bool,
    tools: Vec<(String, ToolLifecycle<String>)>,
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
    #[serde(default)]
    unprompted_turn: Option<u64>,
    #[serde(default)]
    imported: Option<bool>,
    #[serde(default)]
    active_operation: Option<NativeOperationId>,
}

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
    #[serde(default)]
    unprompted_turn: Option<u64>,
    #[serde(default)]
    imported: Option<bool>,
    #[serde(default)]
    active_operation: Option<NativeOperationId>,
}

impl TranscriptGrouping {
    pub(super) fn with_steering(steering: bool) -> Self {
        Self {
            steering,
            ..Self::default()
        }
    }
}

impl Core<Memory> {
    pub(super) fn into_retained_parts(self) -> (Vec<TranscriptRow>, Vec<UnfinishedToolOutput>) {
        let rows = self.rows;
        let elicitation_tool_ids = self.elicitation_tool_ids;
        let retained_orphans = self.retained_orphans;
        let mut unfinished: Vec<_> = Tools::<Memory>::into_iter(self.tools)
            .filter_map(|entry| {
                let (tool_call_id, lifecycle) = entry.ok()?;
                if elicitation_tool_ids.contains(&tool_call_id) {
                    return None;
                }
                let (ToolLifecycle::Buffered(output)
                | ToolLifecycle::Open(output)
                | ToolLifecycle::Terminal(output)) = lifecycle;
                if output.text.is_empty() {
                    return None;
                }
                Some(UnfinishedToolOutput {
                    tool_call_id,
                    text: output.text,
                    first_seq: output.first_seq?,
                })
            })
            .chain(retained_orphans)
            .collect();
        unfinished.sort_by_key(|output| output.first_seq);
        (rows, unfinished)
    }

    pub(super) fn grouping(&self) -> TranscriptGrouping {
        TranscriptGrouping {
            open_message_group: self.open_message_group.clone(),
            last_message_id: self.last_message_id.clone(),
            turn_has_message_text: self.turn_has_message_text,
            open_thought_group: self.open_thought_group.clone(),
            last_thought_id: self.last_thought_id.clone(),
            thought_start_pending: self.thought_start_pending,
            turn_active: self.turn_active,
            turn_has_output: self.turn_has_output,
            steering: self.steering,
            unprompted_turn: self.unprompted_turn,
            imported: self.imported,
            active_operation: self.active_operation,
        }
    }

    pub(super) fn from_grouping(grouping: TranscriptGrouping, last_seq: u64) -> Self {
        Self {
            open_message_group: grouping.open_message_group,
            last_message_id: grouping.last_message_id,
            turn_has_message_text: grouping.turn_has_message_text,
            open_thought_group: grouping.open_thought_group,
            last_thought_id: grouping.last_thought_id,
            thought_start_pending: grouping.thought_start_pending,
            turn_active: grouping.turn_active,
            turn_has_output: grouping.turn_has_output,
            steering: grouping.steering,
            unprompted_turn: grouping.unprompted_turn,
            imported: grouping.imported,
            active_operation: grouping.active_operation,
            last_seq,
            ..Self::default()
        }
    }

    pub(super) fn prefix_state(&self) -> TranscriptPrefixState {
        TranscriptPrefixState {
            last_seq: self.last_seq,
            turn_has_message_text: self.turn_has_message_text,
            tools: self
                .tools
                .iter()
                .map(|(id, tool)| (id.clone(), tool.clone()))
                .collect(),
            elicitation_tool_ids: self.elicitation_tool_ids.clone(),
            retained_orphans: self.retained_orphans.clone(),
            last_message_id: self.last_message_id.clone(),
            last_thought_id: self.last_thought_id.clone(),
            open_message_group: self.open_message_group.clone(),
            open_thought_group: self.open_thought_group.clone(),
            thought_start_pending: self.thought_start_pending,
            turn_active: self.turn_active,
            turn_has_output: self.turn_has_output,
            steering: self.steering,
            unprompted_turn: self.unprompted_turn,
            imported: self.imported,
            active_operation: self.active_operation,
        }
    }

    pub(super) fn from_prefix(prefix: TranscriptPrefixState) -> Self {
        Self {
            last_seq: prefix.last_seq,
            turn_has_message_text: prefix.turn_has_message_text,
            tools: prefix.tools.into_iter().collect(),
            elicitation_tool_ids: prefix.elicitation_tool_ids,
            retained_orphans: prefix.retained_orphans,
            last_message_id: prefix.last_message_id,
            last_thought_id: prefix.last_thought_id,
            open_message_group: prefix.open_message_group,
            open_thought_group: prefix.open_thought_group,
            thought_start_pending: prefix.thought_start_pending,
            turn_active: prefix.turn_active,
            turn_has_output: prefix.turn_has_output,
            steering: prefix.steering,
            unprompted_turn: prefix.unprompted_turn,
            imported: prefix.imported,
            active_operation: prefix.active_operation,
            ..Self::default()
        }
    }
}

impl Default for Core<Memory> {
    fn default() -> Self {
        match Self::new(Memory) {
            Ok(value) => value,
            Err(error) => match error {},
        }
    }
}
impl Clone for Core<Memory> {
    fn clone(&self) -> Self {
        Self {
            backend: Memory,
            rows: self.rows.clone(),
            row_ids: self.row_ids.clone(),
            tool_starts: self.tool_starts.clone(),
            tools: self.tools.clone(),
            retained_orphans: self.retained_orphans.clone(),
            elicitation_tool_ids: self.elicitation_tool_ids.clone(),
            open_message_group: self.open_message_group.clone(),
            last_message_id: self.last_message_id.clone(),
            turn_has_message_text: self.turn_has_message_text,
            open_thought_group: self.open_thought_group.clone(),
            last_thought_id: self.last_thought_id.clone(),
            thought_start_pending: self.thought_start_pending,
            prior_rows_unseen: self.prior_rows_unseen,
            last_seq: self.last_seq,
            turn_active: self.turn_active,
            turn_has_output: self.turn_has_output,
            steering: self.steering,
            unprompted_turn: self.unprompted_turn,
            imported: self.imported,
            active_operation: self.active_operation,
            recorded_at: None,
        }
    }
}
impl fmt::Debug for Core<Memory> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TranscriptModel")
            .field("rows", &self.rows)
            .field("last_seq", &self.last_seq)
            .finish_non_exhaustive()
    }
}

pub(super) fn infallible<T>(result: Result<T, Infallible>) -> T {
    match result {
        Ok(value) => value,
        Err(error) => match error {},
    }
}
