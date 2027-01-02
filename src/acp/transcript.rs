//! `TranscriptModel`: the server-side render model for the structured-view transcript.

use crate::time::Timestamp;
use serde::{Deserialize, Serialize};

use super::elicitations::ElicitationAnswer;
use super::establishment::NativeOperationId;
use super::event_sender::EventMetadata;
use super::protocol::{AcpPromptObservation, AcpPromptWindowId};
use super::state::{
    payload_is_empty, DiffComment, Event, PayloadCollection, PromptHandoffFailure, ToolCall,
    ToolOutputBlock, ToolPresentation,
};
use crate::daemon::PromptAttachmentRef;

pub(crate) mod event;
pub mod reducer;
pub mod storage;

/// Reasons with this prefix are hidden before the first prompt, since a never-prompted
/// session can legitimately fail `session/load`.
pub(crate) const LOAD_FAILED_PREFIX: &str = "session/load failed";

/// One renderable row of the transcript.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(bound(
    deserialize = "Text: Deserialize<'de>, Tool: Deserialize<'de>, Output: Deserialize<'de> + Default, Attachments: Deserialize<'de> + Default, Comments: Deserialize<'de>, Answers: Deserialize<'de> + Default, PromptIds: Deserialize<'de> + Default"
))]
pub struct TranscriptRow<
    Text = String,
    Tool = ToolCall,
    Output: PayloadCollection = Vec<ToolOutputBlock>,
    Attachments: PayloadCollection = Vec<PromptAttachmentRef>,
    Comments = DiffCommentsPayload,
    Answers: PayloadCollection = Vec<ElicitationAnswer>,
    PromptIds: PayloadCollection = Vec<String>,
> {
    pub id: Text,
    /// Journal sequence that created this row; patches retain this position.
    #[serde(default)]
    pub seq: u64,
    /// Certified history boundary on a session-clear row, absent for legacy clears.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clear_after_seq: Option<u64>,
    pub group_id: Text,
    pub kind: TranscriptRowKind,
    pub at: Timestamp,
    pub text: Text,
    /// Set on tool-lifecycle rows so a client pairs a completion with its start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<Text>,
    /// Full tool payload on `tool_start` rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<Tool>,
    /// Structured completion payload on `tool_complete` / `tool_error` rows, or the
    /// image of a `message` row, whose `text` is then empty.
    #[serde(default, skip_serializing_if = "payload_is_empty")]
    pub output: Output,
    /// Attachment metadata on a `user_prompt` row; bytes are fetched lazily.
    #[serde(default, skip_serializing_if = "payload_is_empty")]
    pub attachments: Attachments,
    /// Plugin that sent a `user_prompt` row; absent when the user typed it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_plugin: Option<Text>,
    /// Session that sent a `user_prompt` row over MCP.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_session: Option<Text>,
    /// Ids of other queued rows folded into a `user_prompt` row, so a client that
    /// only sees this row (snapshot or replay) still settles their optimistic rows.
    #[serde(default, skip_serializing_if = "payload_is_empty")]
    pub merged_prompt_ids: PromptIds,
    /// The stored sequence of this prompt attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_failure: Option<PromptHandoffFailure<Text>>,
    /// Structured payload on a `user_diff_comments` row; `text` holds the markdown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_comments: Option<Comments>,
    #[serde(default, skip_serializing_if = "payload_is_empty")]
    pub elicitation_answers: Answers,
    /// A `tool_complete` row that launched an async sub-agent.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub async_subagent: bool,
    /// A `tool_complete` row whose output the agent withheld; `text` says so.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub output_redacted: bool,
    /// A `message` or `thinking` row that opens a new agent message, so a
    /// client keeps it apart from the previous one's text.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub message_start: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unprompted_turn: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub imported: bool,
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
#[serde(bound(
    deserialize = "Text: Deserialize<'de>, TranscriptRow<Text, Tool, Output, Attachments, Comments, Answers, PromptIds>: Deserialize<'de>"
))]
pub enum TranscriptDelta<
    Text = String,
    Tool = ToolCall,
    Output: PayloadCollection = Vec<ToolOutputBlock>,
    Attachments: PayloadCollection = Vec<PromptAttachmentRef>,
    Comments = DiffCommentsPayload,
    Answers: PayloadCollection = Vec<ElicitationAnswer>,
    PromptIds: PayloadCollection = Vec<String>,
> {
    Append(TranscriptRow<Text, Tool, Output, Attachments, Comments, Answers, PromptIds>),
    Patch {
        id: Text,
        row: TranscriptRow<Text, Tool, Output, Attachments, Comments, Answers, PromptIds>,
    },
    /// A row was removed (an AskUserQuestion card superseded by its form).
    Remove(Text),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UnfinishedToolOutput<Text = String> {
    pub tool_call_id: Text,
    pub text: Text,
    pub(crate) first_seq: u64,
}

#[derive(Debug, Default)]
pub struct RetainedTranscript {
    pub rows: Vec<TranscriptRow>,
    pub row_seq: std::collections::HashMap<String, u64>,
    pub tool_start_seq: std::collections::HashMap<String, u64>,
    pub unfinished_outputs: Vec<UnfinishedToolOutput>,
}

#[derive(Default)]
pub struct RetainedTranscriptBuilder {
    model: TranscriptModel,
    transcript: RetainedTranscript,
}

impl RetainedTranscriptBuilder {
    pub fn apply(
        &mut self,
        seq: u64,
        event: &Event,
        recorded_at: Option<Timestamp>,
        metadata: &crate::acp::event_sender::EventMetadata,
    ) {
        let explicit_start = matches!(event, Event::ToolCallStarted { .. });
        for delta in self
            .model
            .apply_recorded_event(seq, event, recorded_at, metadata)
        {
            let row = match delta {
                TranscriptDelta::Append(row) => {
                    self.transcript.row_seq.insert(row.id.clone(), seq);
                    row
                }
                TranscriptDelta::Patch { row, .. } => row,
                TranscriptDelta::Remove(id) => {
                    self.transcript.row_seq.remove(&id);
                    continue;
                }
            };
            if explicit_start && row.kind == TranscriptRowKind::ToolStart {
                if let Some(id) = row.tool_call_id {
                    self.transcript.tool_start_seq.insert(id, seq);
                }
            }
        }
    }

    pub fn finish(mut self) -> RetainedTranscript {
        let retained = self.model.into_retained();
        self.transcript.rows = retained.rows;
        self.transcript.unfinished_outputs = retained.unfinished_outputs;
        self.transcript
    }
}

pub use reducer::TranscriptPrefixState;

/// Rebuild stored rungs when the prefix representation or fold changes.
pub const TRANSCRIPT_FOLD_VERSION: u32 = 9;

pub use reducer::TranscriptGrouping;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum ToolOwner {
    Operation(NativeOperationId),
    WrittenWindow(AcpPromptWindowId),
}

impl ToolOwner {
    fn from_metadata(metadata: &EventMetadata) -> Option<Self> {
        if metadata.native_autonomous.is_some() {
            return None;
        }
        metadata
            .operation
            .map(|operation| Self::Operation(operation.correlation.operation_id))
            .or_else(|| Self::written_window(metadata).map(Self::WrittenWindow))
    }

    fn written_window(metadata: &EventMetadata) -> Option<AcpPromptWindowId> {
        match metadata.prompt_observation {
            Some(AcpPromptObservation::Written { window_id }) => Some(window_id),
            _ => None,
        }
    }
}

pub fn closes_tool_lifecycle(event: &Event, metadata: &EventMetadata) -> bool {
    matches!(
        event,
        Event::AgentStartupError { .. }
            | Event::IncompatibleAgent { .. }
            | Event::AgentSwitched { .. }
    ) || (matches!(event, Event::Stopped { .. })
        && metadata.operation.is_none()
        && metadata.native_autonomous.is_none())
}

/// Folds ACP events through the shared transcript reducer.
#[derive(Debug, Clone, Default)]
pub struct TranscriptModel {
    inner: reducer::Core<storage::Memory>,
}

impl TranscriptModel {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn with_steering(steering: bool) -> Self {
        Self::from_grouping(TranscriptGrouping::with_steering(steering), 0)
    }

    pub fn rows(&self) -> &[TranscriptRow] {
        &self.inner.rows
    }

    pub fn into_rows(self) -> Vec<TranscriptRow> {
        self.inner.rows
    }

    pub fn into_retained(self) -> RetainedTranscript {
        let (rows, unfinished_outputs) = self.inner.into_retained_parts();
        let mut row_seq = std::collections::HashMap::new();
        let mut tool_start_seq = std::collections::HashMap::new();
        for row in &rows {
            row_seq.insert(row.id.clone(), row.seq);
            if row.kind == TranscriptRowKind::ToolStart {
                if let Some(id) = row.tool_call_id.as_ref() {
                    tool_start_seq.insert(id.clone(), row.seq);
                }
            }
        }
        RetainedTranscript {
            rows,
            row_seq,
            tool_start_seq,
            unfinished_outputs,
        }
    }

    pub fn last_seq(&self) -> u64 {
        self.inner.last_seq
    }

    #[cfg(test)]
    pub(crate) fn active_operation(&self) -> Option<NativeOperationId> {
        self.inner.active_operation
    }

    pub fn prefix_state(&self) -> TranscriptPrefixState {
        self.inner.prefix_state()
    }

    pub fn grouping(&self) -> TranscriptGrouping {
        self.inner.grouping()
    }

    pub fn from_grouping(grouping: TranscriptGrouping, last_seq: u64) -> Self {
        Self {
            inner: reducer::Core::from_grouping(grouping, last_seq),
        }
    }

    pub fn from_prefix(prefix: TranscriptPrefixState) -> Self {
        Self {
            inner: reducer::Core::from_prefix(prefix),
        }
    }

    pub fn hold_no_prior_rows(&mut self) {
        self.inner.prior_rows_unseen = true;
    }

    pub fn observe_run(&mut self, run: &[crate::acp::event_store::StoredEvent]) {
        self.inner.close_groups();
        for stored in run {
            self.observe_prior(stored.seq, &stored.event, &stored.metadata);
        }
    }

    /// Observe prefix lifecycle without rendering rows.
    pub fn observe_prior(
        &mut self,
        seq: u64,
        event: &Event,
        metadata: &crate::acp::event_sender::EventMetadata,
    ) {
        reducer::infallible(
            self.inner
                .observe_prior(seq, event::memory(event), metadata),
        );
    }

    pub fn set_unprompted_turn(&mut self, turn: Option<u64>) {
        self.inner.unprompted_turn = turn;
    }

    pub fn set_imported(&mut self, imported: Option<bool>) {
        self.inner.imported = imported;
    }

    pub fn apply_event(&mut self, seq: u64, event: &Event) -> Vec<TranscriptDelta> {
        self.apply_scoped_event(
            seq,
            event,
            &crate::acp::event_sender::EventMetadata::history(),
        )
    }

    pub fn apply_scoped_event(
        &mut self,
        seq: u64,
        event: &Event,
        metadata: &crate::acp::event_sender::EventMetadata,
    ) -> Vec<TranscriptDelta> {
        reducer::infallible(self.inner.apply(seq, event::memory(event), metadata))
    }

    pub fn apply_recorded_event(
        &mut self,
        seq: u64,
        event: &Event,
        recorded_at: Option<Timestamp>,
        metadata: &crate::acp::event_sender::EventMetadata,
    ) -> Vec<TranscriptDelta> {
        reducer::infallible(self.inner.apply_recorded(
            seq,
            event::memory(event),
            recorded_at,
            metadata,
        ))
    }
}

const PLACEHOLDER_TOOL_NAME: &str = "tool call";

/// Place each certified clear before its retained prefix without copying rows.
///
/// Unknown legacy positions and earlier clear markers remain barriers. Repeated
/// projection is idempotent, including histories containing multiple clears.
impl TranscriptRow {
    /// Append a `message` row to its message's text, an image as a placeholder line.
    pub fn push_message_text(&self, out: &mut String) {
        out.push_str(&self.text);
        for block in &self.output {
            if let ToolOutputBlock::Image { mime_type, .. } = block {
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                out.push_str(&format!("[image {mime_type}]\n"));
            }
        }
    }
}

pub fn project_transcript_clear_boundaries(rows: &mut [TranscriptRow]) {
    for index in 0..rows.len() {
        if rows[index].kind != TranscriptRowKind::SessionCleared {
            continue;
        }
        let Some(cut) = rows[index].clear_after_seq else {
            continue;
        };
        let mut start = index;
        while start > 0
            && rows[start - 1].kind != TranscriptRowKind::SessionCleared
            && rows[start - 1].seq > cut
        {
            start -= 1;
        }
        rows[start..=index].rotate_right(1);
    }
}

/// Stands in for an output the agent withheld.
const WITHHELD_OUTPUT: &str = "The agent did not share this reply.";

/// The row id of the prompt stored at `seq`.
pub fn prompt_row_id(prompt_id: Option<&str>, seq: u64) -> String {
    match prompt_id {
        Some(id) if !id.is_empty() => id.to_owned(),
        _ => format!("user-seq-{seq}"),
    }
}

fn tool_start_row(tool: ToolCall) -> TranscriptRow {
    TranscriptRow {
        id: format!("start-{}", tool.id),
        seq: 0,
        clear_after_seq: None,
        group_id: format!("tool-{}", tool.id),
        kind: TranscriptRowKind::ToolStart,
        at: tool.started_at,
        text: tool.name.clone(),
        tool_call_id: Some(tool.id.clone()),
        tool: Some(tool),
        output: Vec::new(),
        attachments: Vec::new(),
        origin_plugin: None,
        origin_session: None,
        merged_prompt_ids: Vec::new(),
        prompt_seq: None,
        handoff_failure: None,
        diff_comments: None,
        elicitation_answers: Vec::new(),
        async_subagent: false,
        output_redacted: false,
        message_start: false,
        unprompted_turn: None,
        imported: false,
    }
}

/// Merge repeated starts without replacing richer fields with sparse updates.
pub(crate) fn merge_tool_start(prev: &ToolCall, incoming: &ToolCall) -> ToolCall {
    use storage::Backend;
    reducer::infallible(storage::Memory.merge_tool(prev, storage::Memory.tool_input(incoming)))
}

/// Reconcile one server-folded row into a client's rows by id, merging a
/// repeated tool start (the twin of the web's `mergeServerRows` step).
pub fn upsert_transcript_row(rows: &mut Vec<TranscriptRow>, incoming: TranscriptRow) {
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
pub fn merge_transcript_rows(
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
    let mut start = tool_start_row(ToolCall {
        prompt: None,
        id,
        name: PLACEHOLDER_TOOL_NAME.to_string(),
        kind: "other".to_string(),
        args_preview: String::new(),
        started_at: row.at,
        parent_tool_call_id: None,
        memory_recall: None,
        tool_presentation: None,
        diffs: Vec::new(),
    });
    start.unprompted_turn = row.unprompted_turn;
    start.imported = row.imported;
    Some(start)
}

/// Insert an older page's rows in front of `rows`, in page order. A held tool
/// start takes the older page's real start time and richer data. It stays put
/// when it has that start time already or a held row that stays before it also
/// precedes it in the older page, as in a page overlapping the held rows;
/// otherwise it is a placeholder the newer page synthesized, and moves to its
/// older page position. Any other repeat stays where it is held, taking the
/// older page's row only if that shows a later attempt.
pub fn prepend_transcript_rows(rows: &mut Vec<TranscriptRow>, older: Vec<TranscriptRow>) {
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
            if shows_later_attempt(&older[pos], prev) {
                merged_in_place.push((idx, older[pos].clone()));
            }
            continue;
        };
        let stays = anchor < pos
            || (prev_tool.started_at == start.started_at
                && prev_tool.name != PLACEHOLDER_TOOL_NAME);
        // The placeholder carries the completion time, which would zero the duration.
        let mut merged = merge_tool_start(prev_tool, start);
        merged.started_at = start.started_at;
        // The newer header wins; the older page's start is the earlier frame.
        merged.tool_presentation = ToolPresentation::merged(
            prev_tool.tool_presentation.as_ref(),
            start.tool_presentation.as_ref(),
        );
        let mut row = prev.clone();
        row.text = merged.name.clone();
        row.at = merged.started_at;
        row.seq = older[pos].seq;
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
    if shows_later_attempt(prev, &incoming) {
        return prev.clone();
    }
    incoming
}

/// Whether `a` shows a later attempt of its prompt than `b`, or the same one
/// with its failure. A page and the live updates can cross.
fn shows_later_attempt(a: &TranscriptRow, b: &TranscriptRow) -> bool {
    let attempt = |r: &TranscriptRow| (r.prompt_seq, r.handoff_failure.is_some());
    attempt(a) > attempt(b)
}

/// Label the prompt if its row still shows the attempt that failed.
pub fn label_handoff<'a>(
    rows: &'a mut [TranscriptRow],
    row_id: &str,
    failure: &PromptHandoffFailure,
) -> Option<&'a mut TranscriptRow> {
    let attempt = Some(failure.attempt);
    let row = rows
        .iter_mut()
        .find(|r| r.id == row_id && r.prompt_seq == attempt)?;
    row.handoff_failure = Some(failure.clone());
    Some(row)
}

/// Replace the row with `row.id` by the server's full row, appending when absent.
/// A later attempt already held stays.
pub fn patch_transcript_row(rows: &mut Vec<TranscriptRow>, row: TranscriptRow) {
    match rows.iter().position(|r| r.id == row.id) {
        Some(idx) if shows_later_attempt(&rows[idx], &row) => {}
        Some(idx) => rows[idx] = row,
        None => rows.push(row),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::acp::approvals::Nonce;
    use crate::acp::elicitations::{Elicitation, ElicitationKind, ElicitationOutcome};
    use crate::acp::state::test_support::{chunk, prompt, stopped};
    use crate::acp::state::DiffPreview;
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
            tool_presentation: None,
            diffs: Vec::new(),
        }
    }

    /// Rebuilt rows carry the logged time, except tool rows, which keep their payload's.
    #[test]
    fn replayed_rows_carry_the_time_the_event_was_recorded() {
        let mut m = TranscriptModel::new();
        m.apply_recorded_event(
            1,
            &prompt("hi"),
            Some(at(10)),
            &crate::acp::event_sender::EventMetadata::history(),
        );
        m.apply_recorded_event(
            2,
            &chunk("reply"),
            Some(at(20)),
            &crate::acp::event_sender::EventMetadata::history(),
        );
        m.apply_recorded_event(
            3,
            &started(tool("t", "Bash")),
            Some(at(30)),
            &crate::acp::event_sender::EventMetadata::history(),
        );
        m.apply_recorded_event(
            4,
            &chunk("more"),
            None,
            &crate::acp::event_sender::EventMetadata::history(),
        );
        let times: Vec<_> = m.rows().iter().map(|r| (r.kind, r.at)).collect();
        assert_eq!(times[0], (TranscriptRowKind::UserPrompt, at(10)));
        assert_eq!(times[1], (TranscriptRowKind::Message, at(20)));
        assert_eq!(times[2], (TranscriptRowKind::ToolStart, at(100)));
        assert!(
            times[3].1 > at(1_000_000),
            "a live event keeps its arrival time"
        );
        // A start synthesized for an update with no start time takes the recorded time.
        m.apply_recorded_event(
            5,
            &updated("u", Some("Read"), None, None),
            Some(at(40)),
            &crate::acp::event_sender::EventMetadata::history(),
        );
        let start = m.rows().iter().find(|r| r.id == "start-u").unwrap();
        assert_eq!(start.at, at(40));
    }

    /// A replayed conversation is marked until its load ends or a live prompt follows it.
    #[test]
    fn rows_of_a_replayed_conversation_are_marked_imported() {
        let replayed = |text: &str| {
            let mut event = prompt(text);
            if let Event::UserPromptSent { origin, .. } = &mut event {
                *origin = crate::daemon::PromptOrigin::History;
            }
            event
        };
        let assigned = Event::AcpSessionAssigned {
            connection_ready: false,
            native_subject: None,
            acp_session_id: "native".into(),
        };
        let log = [
            (Event::ConversationCompacted, true),
            (chunk("after compaction"), true),
            (replayed("loaded"), true),
            (chunk("loaded reply"), true),
            (assigned, false),
            (chunk("woke up"), false),
            (Event::ConversationCompacted, false),
            (replayed("forked"), true),
            (chunk("forked reply"), true),
            (prompt("live"), false),
            (chunk("live reply"), false),
        ];
        let mut whole = TranscriptModel::new();
        let mut prior = TranscriptModel::new();
        for (seq, (event, imported)) in (1..).zip(&log) {
            // A page folded from a stored state marks its rows as the whole log does.
            let mut page = TranscriptModel::from_grouping(prior.grouping(), seq - 1);
            whole.apply_event(seq, event);
            page.apply_event(seq, event);
            prior.observe_prior(
                seq,
                event,
                &crate::acp::event_sender::EventMetadata::history(),
            );
            assert_eq!(whole.inner.imported, Some(*imported), "{event:?}");
            for row in page.rows() {
                assert_eq!(row.imported, *imported, "{row:?}");
            }
        }
        let marked: Vec<_> = whole
            .rows()
            .iter()
            .filter(|row| row.imported && row.kind != TranscriptRowKind::Compacted)
            .map(|row| row.text.as_str())
            .collect();
        assert_eq!(
            marked,
            [
                "after compaction",
                "loaded",
                "loaded reply",
                "forked",
                "forked reply"
            ]
        );
    }

    /// A batch merge is the per-row upsert the snapshot path used, in the same
    /// order: repeats inside one batch and against rows already held land in
    /// their first position, and a repeated tool start still merges.
    #[test]
    fn a_merged_snapshot_matches_upserting_each_row_in_turn() {
        let row = |id, group_id, kind, text| TranscriptRow {
            id,
            seq: 0,
            clear_after_seq: None,
            group_id,
            kind,
            at: at(100),
            text,
            tool_call_id: None,
            tool: None,
            output: Vec::new(),
            attachments: Vec::new(),
            origin_plugin: None,
            origin_session: None,
            merged_prompt_ids: Vec::new(),
            prompt_seq: None,
            handoff_failure: None,
            diff_comments: None,
            elicitation_answers: Vec::new(),
            async_subagent: false,
            output_redacted: false,
            message_start: false,
            unprompted_turn: None,
            imported: false,
        };
        let start = |id: &str, prompt: Option<&str>| {
            let mut row = row(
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
            row(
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
    fn a_withheld_completion_wins_over_buffered_output() {
        let mut m = TranscriptModel::new();
        m.apply_event(1, &started(tool("t", "consult")));
        m.apply_event(2, &content("t", "placeholder"));
        let mut done = completed("t", false, "");
        if let Event::ToolCallCompleted {
            output_redacted, ..
        } = &mut done
        {
            *output_redacted = true;
        }
        m.apply_event(3, &done);
        let row = m.rows().last().unwrap();
        assert_eq!(
            (row.output_redacted, row.text.as_str()),
            (true, WITHHELD_OUTPUT)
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
            output_redacted: false,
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
            parent_tool_call_id: None,
            tool_presentation: None,
        }
    }

    #[test]
    fn updated_parent_survives_a_synthesized_tool_start() {
        let mut m = TranscriptModel::new();
        let event = Event::ToolCallUpdated {
            tool_call_id: "t1".into(),
            title: Some("Bash".into()),
            args_preview: None,
            prompt: None,
            started_at: None,
            diffs: None,
            parent_tool_call_id: Some("p1".into()),
            tool_presentation: None,
        };
        let deltas = m.apply_event(1, &event);
        let parent_of = |r: &TranscriptRow| r.tool.as_ref().unwrap().parent_tool_call_id.clone();
        assert_eq!(parent_of(&m.rows()[0]).as_deref(), Some("p1"));
        let Some(TranscriptDelta::Patch { row, .. }) = deltas.last() else {
            panic!("expected a trailing patch: {deltas:?}");
        };
        assert_eq!(parent_of(row).as_deref(), Some("p1"));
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
                model.observe_prior(
                    seq,
                    event,
                    &crate::acp::event_sender::EventMetadata::history(),
                );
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
            chunk("unprompted reply"),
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
                parent_tool_call_id: None,
                tool_presentation: None,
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
            let mut full = TranscriptModel::new();
            let mut row_seq = std::collections::HashMap::new();
            for (seq, event) in (1..).zip(log) {
                for delta in full.apply_event(seq, event) {
                    if let TranscriptDelta::Append(row) = delta {
                        row_seq.insert(row.id, seq);
                    }
                }
            }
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
                    .filter(|r| row_seq[&r.id] > c as u64)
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
                        model.observe_prior(
                            index as u64 + 1,
                            event,
                            &crate::acp::event_sender::EventMetadata::history(),
                        );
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
                        model.observe_prior(
                            seq,
                            event,
                            &crate::acp::event_sender::EventMetadata::history(),
                        );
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
native_subject:None,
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

        // A failed handoff labels its own prompt until a retry replaces the row.
        let failed = |row_id: &str, attempt| Event::PromptHandoffFailed {
            row_id: row_id.into(),
            failure: PromptHandoffFailure {
                outcome: crate::acp::state::PromptHandoffOutcome::Refused,
                reason: "worker gone".into(),
                attempt,
            },
        };
        assert!(m.apply_event(10, &failed("another page's", 9)).is_empty());
        let deltas = m.apply_event(11, &failed("q1", 9));
        assert!(matches!(
            deltas.as_slice(),
            [TranscriptDelta::Patch { row, .. }]
                if row.handoff_failure.as_ref().is_some_and(|f| f.reason == "worker gone")
        ));
        m.apply_event(12, &retry);
        assert_eq!(m.rows()[0].handoff_failure, None);
        // Stored late, the first attempt's failure says nothing about the retry.
        assert!(m.apply_event(13, &failed("q1", 9)).is_empty());
        assert_eq!(m.rows()[0].handoff_failure, None);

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

        // A failed handoff labels its prompt without splitting a reply or thought.
        let thought = |text: &str| Event::AgentThoughtChunk {
            text: text.into(),
            message_id: None,
        };
        for streamed in [
            [chunk("one "), chunk("more")],
            [thought("one "), thought("more")],
        ] {
            let log = [
                prompt("lost"),
                streamed[0].clone(),
                crate::acp::state::test_support::handoff_failed(1),
                streamed[1].clone(),
            ];
            let m = fold(log.clone());
            assert!(m.rows()[0].handoff_failure.is_some());
            assert_eq!(m.rows()[1].group_id, m.rows()[2].group_id);
            let mut prefix = TranscriptModel::new();
            for (seq, event) in (1..).zip(&log[..3]) {
                prefix.observe_prior(
                    seq,
                    event,
                    &crate::acp::event_sender::EventMetadata::history(),
                );
            }
            prefix.apply_event(4, &log[3]);
            assert_eq!(prefix.rows()[0].group_id, m.rows()[1].group_id);
        }

        // Resume prompts must not duplicate a visible prompt.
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
            matches!(m.apply_event(2,&content("task-1","streaming")).as_slice(),[TranscriptDelta::Patch { row, .. }] if row.seq==1)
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
                output_redacted: false,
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
        let cases: [(Vec<Event>, Vec<bool>, bool); 8] = [
            // An image joins the message it is part of.
            (
                vec![
                    chunk("x", a),
                    crate::acp::state::test_support::image(a),
                    chunk("y", a),
                ],
                vec![false, false, false],
                true,
            ),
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
        let m = fold([crate::acp::state::test_support::image(a)]);
        assert_eq!(
            m.rows()[0].output,
            [ToolOutputBlock::Image {
                mime_type: "image/png".into(),
                data: Some("aGk=".into()),
                uri: None,
            }]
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
            partial.observe_prior(
                1,
                &started(tool("t1", "T")),
                &crate::acp::event_sender::EventMetadata::history(),
            );
            partial.observe_prior(
                2,
                &content("t1", "buffered before cursor"),
                &crate::acp::event_sender::EventMetadata::history(),
            );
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
            let mut closed_prefix = TranscriptModel::new();
            closed_prefix.observe_prior(
                1,
                &started(tool("t1", "T")),
                &crate::acp::event_sender::EventMetadata::history(),
            );
            closed_prefix.observe_prior(
                2,
                &content("t1", "discarded before cursor"),
                &crate::acp::event_sender::EventMetadata::history(),
            );
            closed_prefix.observe_prior(
                3,
                &closer,
                &crate::acp::event_sender::EventMetadata::history(),
            );
            assert!(closed_prefix.rows().is_empty(), "{label}");
            assert!(
                closed_prefix
                    .apply_event(10, &stopped("cancelled"))
                    .is_empty(),
                "{label}"
            );
        }
    }

    #[test]
    fn certified_clear_projects_retained_prefix_and_keeps_creation_sequences() {
        let mut model = fold([prompt("old"), started(tool("call", "work"))]);
        model.apply_scoped_event(
            3,
            &content("call", "patched"),
            &crate::acp::event_sender::EventMetadata::history(),
        );
        assert_eq!(row(&model, "start-call").seq, 2);
        let metadata = crate::acp::event_sender::EventMetadata {
            clear_after_seq: Some(1),
            ..crate::acp::event_sender::EventMetadata::history()
        };
        model.apply_scoped_event(4, &Event::SessionCleared, &metadata);
        let mut rows = model.rows().to_vec();
        project_transcript_clear_boundaries(&mut rows);
        assert_eq!(
            rows.iter().map(|row| row.seq).collect::<Vec<_>>(),
            [1, 4, 2]
        );
        assert_eq!(rows[1].clear_after_seq, Some(1));
        let once = rows.clone();
        project_transcript_clear_boundaries(&mut rows);
        assert_eq!(rows, once);
    }

    #[test]
    fn certified_clear_handles_empty_prefix_cold_ranges_and_multiple_clears() {
        let mut model = fold([prompt("old")]);
        for (seq, cut) in [(2, 1), (3, 2)] {
            model.apply_scoped_event(
                seq,
                &Event::SessionCleared,
                &crate::acp::event_sender::EventMetadata {
                    clear_after_seq: Some(cut),
                    ..crate::acp::event_sender::EventMetadata::history()
                },
            );
        }
        model.apply_scoped_event(
            4,
            &prompt("new"),
            &crate::acp::event_sender::EventMetadata::history(),
        );
        model.apply_scoped_event(
            5,
            &Event::SessionCleared,
            &crate::acp::event_sender::EventMetadata {
                clear_after_seq: Some(3),
                ..crate::acp::event_sender::EventMetadata::history()
            },
        );
        let mut rows = model.rows().to_vec();
        project_transcript_clear_boundaries(&mut rows);
        assert_eq!(
            rows.iter().map(|row| row.seq).collect::<Vec<_>>(),
            [1, 2, 3, 5, 4]
        );
        let mut cold = model.rows()[3..].to_vec();
        project_transcript_clear_boundaries(&mut cold);
        assert_eq!(cold.iter().map(|row| row.seq).collect::<Vec<_>>(), [5, 4]);
        cold[0].clear_after_seq = None;
        cold.reverse();
        let legacy = cold.clone();
        project_transcript_clear_boundaries(&mut cold);
        assert_eq!(cold, legacy);
    }
    #[test]
    fn matching_local_terminal_settles_only_its_operation_and_keeps_partial_tools() {
        use crate::acp::establishment::NativeOperationCorrelation;
        use crate::acp::event_sender::{EventMetadata, EventScope};
        use crate::acp::protocol::AcpOperationMetadata;
        let metadata = |correlation| EventMetadata {
            scope: EventScope::OperationCurrent,
            operation: Some(AcpOperationMetadata {
                correlation,
                outcome: None,
            }),
            ..EventMetadata::history()
        };
        let first = metadata(NativeOperationCorrelation::new(None));
        let second = metadata(NativeOperationCorrelation::new(None));
        let written = Some(AcpPromptObservation::Written {
            window_id: AcpPromptWindowId::new(),
        });
        let notification = EventMetadata {
            prompt_observation: written,
            ..EventMetadata::history()
        };
        let history = EventMetadata::history();
        let mut live = TranscriptModel::new();
        let mut prefix = TranscriptModel::new();
        for (seq, (event, metadata)) in (1..).zip([
            (Event::ThinkingStarted, &first),
            (started(tool("first", "Task")), &first),
            (content("first", "first partial output"), &first),
            (Event::ThinkingStarted, &second),
            (started(tool("second", "Task")), &notification),
            (content("second", "second partial output"), &notification),
            (started(tool("unqualified", "Task")), &history),
        ]) {
            live.apply_scoped_event(seq, &event, metadata);
            prefix.observe_prior(seq, &event, metadata);
        }
        let uncertain_window = ToolOwner::written_window(&notification);
        let mut first_terminal = first.historical();
        first_terminal.prompt_observation = written;
        first_terminal.output_uncertainty = uncertain_window;
        let mut second_terminal = second.historical();
        second_terminal.prompt_observation = written;
        let uncertain_second_terminal = EventMetadata {
            output_uncertainty: uncertain_window,
            ..second_terminal.clone()
        };

        let mut page = TranscriptModel::from_prefix(prefix.prefix_state());
        page.hold_no_prior_rows();
        for m in [&mut live, &mut page] {
            m.apply_scoped_event(8, &stopped("prompt_failed"), &first_terminal);
            assert_eq!(
                m.active_operation(),
                second_terminal
                    .operation
                    .map(|operation| operation.correlation.operation_id)
            );
            assert_eq!(count(m, TranscriptRowKind::ToolStopped), 1);
            assert_eq!(row(m, "stopped-first-8").text, "first partial output");

            m.apply_scoped_event(9, &stopped("user_stopped"), &uncertain_second_terminal);
            assert_eq!(count(m, TranscriptRowKind::ToolStopped), 1);

            m.apply_scoped_event(10, &stopped("user_stopped"), &second_terminal);
            m.apply_scoped_event(11, &stopped("user_stopped"), &second_terminal);
            assert_eq!(m.active_operation(), None);
            assert_eq!(count(m, TranscriptRowKind::ToolStopped), 2);
            assert_eq!(row(m, "stopped-second-10").text, "second partial output");
            assert_eq!(count(m, TranscriptRowKind::Notice), 0);
        }

        prefix.observe_prior(8, &stopped("prompt_failed"), &first_terminal);
        prefix.observe_prior(9, &stopped("user_stopped"), &uncertain_second_terminal);
        let mut resumed = TranscriptModel::from_prefix(prefix.prefix_state());
        assert!(resumed
            .apply_scoped_event(10, &stopped("prompt_failed"), &first_terminal)
            .is_empty());
        resumed.apply_scoped_event(11, &stopped("user_stopped"), &second_terminal);
        assert_eq!(
            row(&resumed, "stopped-second-11").text,
            "second partial output"
        );
    }

    #[test]
    fn output_diagnostics_require_an_original_result_and_matching_written_window() {
        use crate::acp::establishment::NativeOperationCorrelation;
        use crate::acp::event_sender::{EventMetadata, EventScope};
        use crate::acp::protocol::{
            AcpOperationMetadata, AcpOriginalRequestResult, AcpPromptObservation, AcpPromptWindowId,
        };

        let cases = [
            ("silence", vec![]),
            ("output", vec![chunk("hi")]),
            ("thinking", vec![Event::ThinkingStarted]),
            (
                "error",
                vec![Event::PromptRuntimeError {
                    message: "boom".into(),
                    evidence: None,
                    native_subject: None,
                }],
            ),
            ("compaction", vec![Event::ConversationCompacted]),
            (
                "notice",
                vec![Event::SessionNotice {
                    severity: "error".into(),
                    title: "Compaction failed".into(),
                    description: None,
                    key: None,
                }],
            ),
        ];
        for (label, mid) in cases {
            let mut model = fold([prompt("/usage")]);
            let mut seq = 2;
            for event in mid {
                model.apply_scoped_event(seq, &event, &EventMetadata::history());
                seq += 1;
            }
            let rows_before = model.rows().len();
            let notices_before = count(&model, TranscriptRowKind::Notice);
            let deltas = model.apply_scoped_event(
                seq,
                &stopped("prompt_complete"),
                &EventMetadata::history(),
            );
            assert!(
                deltas.is_empty(),
                "{label}: history cannot invent an output diagnosis"
            );
            assert_eq!(model.rows().len(), rows_before, "{label}");
            assert_eq!(
                count(&model, TranscriptRowKind::Notice),
                notices_before,
                "{label}"
            );
        }

        let steered = fold([
            Event::PromptCapabilities {
                image: false,
                audio: false,
                embedded_context: false,
                load_session: None,
                steering: true,
            },
            prompt("read src/acp"),
            chunk("on it"),
            prompt("just acp_client.rs"),
            stopped("prompt_complete"),
        ]);
        assert_eq!(count(&steered, TranscriptRowKind::UserPrompt), 2);
        assert!(steered
            .rows()
            .iter()
            .any(|row| { row.kind == TranscriptRowKind::Message && row.text == "on it" }));
        assert_eq!(count(&steered, TranscriptRowKind::Notice), 0);

        let window = AcpPromptWindowId::new();
        let other_window = AcpPromptWindowId::new();
        let written = Some(AcpPromptObservation::Written { window_id: window });
        for (label, outcome, observation, uncertainty, expected) in [
            (
                "original succeeded",
                Some(AcpOriginalRequestResult::Succeeded),
                written,
                Some(window),
                true,
            ),
            (
                "original failed",
                Some(AcpOriginalRequestResult::Failed),
                written,
                Some(window),
                true,
            ),
            (
                "different window",
                Some(AcpOriginalRequestResult::Succeeded),
                written,
                Some(other_window),
                false,
            ),
            ("no original result", None, written, Some(window), false),
            (
                "no written observation",
                Some(AcpOriginalRequestResult::Succeeded),
                None,
                Some(window),
                false,
            ),
            (
                "ambiguous observation",
                Some(AcpOriginalRequestResult::Succeeded),
                Some(AcpPromptObservation::Ambiguous),
                Some(window),
                false,
            ),
            (
                "nothing written",
                Some(AcpOriginalRequestResult::Succeeded),
                Some(AcpPromptObservation::NoWrittenPrompt),
                Some(window),
                false,
            ),
            (
                "no uncertainty",
                Some(AcpOriginalRequestResult::Succeeded),
                written,
                None,
                false,
            ),
        ] {
            let correlation = NativeOperationCorrelation::new(None);
            let progress = EventMetadata {
                scope: EventScope::OperationCurrent,
                operation: Some(AcpOperationMetadata {
                    correlation,
                    outcome: None,
                }),
                prompt_observation: written,
                ..EventMetadata::history()
            };
            let mut model = fold([prompt("a written operation")]);
            model.apply_scoped_event(2, &Event::ThinkingStarted, &progress);
            let terminal = EventMetadata {
                operation: Some(AcpOperationMetadata {
                    correlation,
                    outcome,
                }),
                prompt_observation: observation,
                output_uncertainty: uncertainty,
                ..EventMetadata::history()
            };
            let reason = if outcome == Some(AcpOriginalRequestResult::Failed) {
                "prompt_failed"
            } else {
                "prompt_complete"
            };
            let deltas = model.apply_scoped_event(3, &stopped(reason), &terminal);
            let notices = if expected { 1 } else { 0 };
            assert_eq!(deltas.len(), notices, "{label}");
            assert_eq!(count(&model, TranscriptRowKind::Notice), notices, "{label}");
        }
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

    /// A page and the live updates can cross, so either copy may come last.
    #[test]
    fn a_prompt_sent_again_keeps_its_later_attempt_whichever_copy_comes_last() {
        let attempt = |seq| {
            let mut event = prompt("again");
            if let Event::UserPromptSent { prompt_id, .. } = &mut event {
                *prompt_id = Some("p1".into());
            }
            page([(seq, event)]).remove(0)
        };
        let first = attempt(4);
        let mut failed = first.clone();
        failed.handoff_failure = Some(PromptHandoffFailure {
            outcome: crate::acp::state::PromptHandoffOutcome::Refused,
            reason: "worker gone".into(),
            attempt: 4,
        });
        type Write = fn(&mut Vec<TranscriptRow>, TranscriptRow);
        let writes: [(&str, Write); 4] = [
            ("upsert", upsert_transcript_row),
            ("patch", patch_transcript_row),
            ("merge", |rows, row| merge_transcript_rows(rows, [row])),
            ("prepend", |rows, row| {
                prepend_transcript_rows(rows, vec![row])
            }),
        ];
        for (earlier, later) in [(&first, &failed), (&failed, &attempt(9))] {
            for (name, write) in writes {
                for (held, incoming) in [(earlier, later), (later, earlier)] {
                    let mut rows = vec![held.clone()];
                    write(&mut rows, incoming.clone());
                    assert_eq!(rows, std::slice::from_ref(later), "{name}");
                }
            }
        }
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

    fn tool_of_rows<'a>(rows: &'a [TranscriptRow], id: &str) -> &'a ToolCall {
        rows.iter()
            .find(|r| r.id == id)
            .and_then(|r| r.tool.as_ref())
            .unwrap()
    }
}
