//! `TranscriptModel`: the server-side render model for the structured-view transcript.

use crate::time::Timestamp;
use serde::{Deserialize, Serialize};

use super::elicitations::ElicitationAnswer;
use super::state::{
    payload_is_empty, DiffComment, Event, PayloadCollection, ToolCall, ToolOutputBlock,
};
use crate::daemon::PromptAttachmentRef;

pub(crate) mod event;
pub(crate) mod reducer;
pub(crate) mod storage;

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
    /// Structured completion payload on `tool_complete` / `tool_error` rows.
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
    /// Structured payload on a `user_diff_comments` row; `text` holds the markdown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_comments: Option<Comments>,
    #[serde(default, skip_serializing_if = "payload_is_empty")]
    pub elicitation_answers: Answers,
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
pub(crate) struct UnfinishedToolOutput<Text = String> {
    pub tool_call_id: Text,
    pub text: Text,
    pub(crate) first_seq: u64,
}

#[derive(Default)]
pub(crate) struct RetainedTranscript {
    pub rows: Vec<TranscriptRow>,
    pub row_seq: std::collections::HashMap<String, u64>,
    pub tool_start_seq: std::collections::HashMap<String, u64>,
}

#[derive(Default)]
pub(crate) struct RetainedTranscriptBuilder {
    model: TranscriptModel,
    transcript: RetainedTranscript,
}

impl RetainedTranscriptBuilder {
    pub(crate) fn apply(&mut self, seq: u64, event: &Event) {
        let explicit_start = matches!(event, Event::ToolCallStarted { .. });
        for delta in self.model.apply_event(seq, event) {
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

    pub(crate) fn finish(mut self) -> RetainedTranscript {
        self.transcript.rows = self.model.into_rows();
        self.transcript
    }
}

pub use reducer::TranscriptPrefixState;

/// Rebuild stored rungs when the prefix representation or fold changes.
pub const TRANSCRIPT_FOLD_VERSION: u32 = 5;

/// Folds ACP events through the shared transcript reducer.
#[derive(Debug, Clone, Default)]
pub struct TranscriptModel {
    inner: reducer::Core<storage::Memory>,
}

impl TranscriptModel {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn rows(&self) -> &[TranscriptRow] {
        &self.inner.rows
    }

    pub fn into_rows(self) -> Vec<TranscriptRow> {
        self.inner.rows
    }

    pub fn last_seq(&self) -> u64 {
        self.inner.last_seq
    }

    pub fn prefix_state(&self) -> TranscriptPrefixState {
        self.inner.prefix_state()
    }

    pub fn from_prefix(prefix: TranscriptPrefixState) -> Self {
        Self {
            inner: reducer::Core::from_prefix(prefix),
        }
    }

    pub(crate) fn hold_no_prior_rows(&mut self) {
        self.inner.prior_rows_unseen = true;
    }

    pub fn observe_run(&mut self, run: &[(u64, Event)]) {
        self.inner.close_groups();
        for (seq, event) in run {
            self.observe_prior(*seq, event);
        }
    }

    /// Observe prefix lifecycle without rendering rows.
    pub fn observe_prior(&mut self, seq: u64, event: &Event) {
        reducer::infallible(self.inner.observe_prior(seq, event::memory(event)));
    }

    pub fn apply_event(&mut self, seq: u64, event: &Event) -> Vec<TranscriptDelta> {
        reducer::infallible(self.inner.apply(seq, event::memory(event)))
    }
}

const PLACEHOLDER_TOOL_NAME: &str = "tool call";

fn tool_start_row(tool: ToolCall) -> TranscriptRow {
    TranscriptRow {
        id: format!("start-{}", tool.id),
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
        diff_comments: None,
        elicitation_answers: Vec::new(),
        async_subagent: false,
        message_start: false,
    }
}

/// Merge repeated starts without replacing richer fields with sparse updates.
pub(crate) fn merge_tool_start(prev: &ToolCall, incoming: &ToolCall) -> ToolCall {
    use storage::Backend;
    reducer::infallible(storage::Memory.merge_tool(prev, storage::Memory.tool_input(incoming)))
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
    use std::collections::HashSet;

    use super::*;
    use crate::acp::approvals::Nonce;
    use crate::acp::elicitations::{Elicitation, ElicitationKind, ElicitationOutcome};
    use crate::acp::state::test_support::{chunk, prompt, stopped};
    use crate::acp::state::{DiffPreview, MemoryRecall};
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
        let row = |id, group_id, kind, text| TranscriptRow {
            id,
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
            diff_comments: None,
            elicitation_answers: Vec::new(),
            async_subagent: false,
            message_start: false,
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
            Event::AgentThoughtChunk {
                text: "hmm".into(),
                message_id: Some("th-1".into()),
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
