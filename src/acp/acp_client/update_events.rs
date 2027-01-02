//! `session/update` to `Event` mapping, and the dedup that drops an agent's
//! consolidated restatement of text it already streamed.

use crate::acp::agent_profiles;
use crate::acp::aoe_meta::{self, Handled, Primitive};
use crate::acp::approvals::is_destructive;
use crate::acp::state::{
    AvailableCommand, BackgroundTaskStatus, ConfigOptionDescriptor, Event, MemoryRecall, Plan,
    PlanStep, SessionMode, SessionUsage, ToolCall, UsageCost, WorkflowProgress,
};
use agent_client_protocol::schema::MaybeUndefined;
use agent_client_protocol::v1::schema::{
    CompactionId, CompactionStatus, ContentBlock, MessageId, NoticeSeverity, PlanEntry,
    PlanUpdateContent, SessionId, SessionUpdate, TextContent, ToolCallStatus,
};
use tracing::{debug, info};

use super::aoe_ingress::Lifecycle;
use super::config_options::map_acp_config_option;
use super::lifecycle::{detect_off_protocol_work_completed, OffProtocolWorkKind};
use super::plan::{map_plan_status, plan_from_markdown, plan_status_to_str};
use super::raw_input::{
    background_resource_from_parts, background_task_stopped_from_value, monitor_event_from_raw,
    monitor_task_started_from_value, wakeup_event_from_raw, BackgroundResourceCue,
};
use super::tool_output::{
    cap_inline_media, clean_tool_name, extract_diffs_from_content, extract_memory_recall,
    extract_tool_content_text, extract_tool_output_blocks, full_prompt, preview_args,
    preview_optional_args, raw_event, tool_kind_str, write_diff_from_meta,
};

/// Keeps synthetic tool-call ids minted in the same millisecond distinct.
pub(super) static SYNTHETIC_TOOL_SEQ: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Events for the lifecycle primitives of an admitted envelope, from any
/// update kind. A `started` for an id already open is a lease renewal and
/// emits no `Started`.
pub(super) fn lifecycle_events(lifecycle: &Lifecycle) -> Vec<Event> {
    use aoe_meta::RunState;
    let envelope = &lifecycle.envelope;
    let mut events = Vec::new();
    if let Some(task) = &envelope.background_task {
        match task.state {
            RunState::Started if lifecycle.task_open => {}
            RunState::Started => events.push(Event::BackgroundTaskStarted {
                task_id: task.id.clone(),
                tool_call_id: None,
                description: None,
                workflow: None,
                started_at: None,
            }),
            RunState::Ended => events.push(Event::BackgroundTaskFinished {
                task_id: task.id.clone(),
                // This end was seen; no status would read as a task that may still run.
                status: Some(
                    task.status
                        .map_or(BackgroundTaskStatus::Completed, Into::into),
                ),
                exit_code: task.exit_code,
                ended_at: None,
            }),
        }
    }
    if let Some(run) = &envelope.workflow_run {
        let run_id = run.id.clone();
        match run.state {
            RunState::Started => {
                if !lifecycle.run_open {
                    events.push(Event::WorkflowRunStarted {
                        run_id: run_id.clone(),
                        started_at: Some(crate::time::Timestamp::now()),
                    });
                }
                if let Some(p) = &run.progress {
                    events.push(Event::WorkflowRunProgress {
                        run_id,
                        progress: WorkflowProgress {
                            label: p.label.clone(),
                            completed: p.completed,
                            total: p.total,
                        },
                    });
                }
            }
            RunState::Ended => events.push(Event::WorkflowRunFinished { run_id }),
        }
    }
    if let Some(wakeup) = &envelope.wakeup {
        if let Ok(at) = crate::time::Timestamp::parse_rfc3339(&wakeup.at) {
            events.push(Event::WakeupScheduled {
                at,
                reason: wakeup.reason.clone(),
                tool_call_id: None,
            });
        }
    }
    if let Some(monitor) = &envelope.monitor {
        events.push(Event::MonitorArmed {
            description: monitor.description.clone(),
            timeout_ms: None,
            tool_call_id: lifecycle.tool_call_id.clone(),
        });
    }
    events
}

/// Agents without typed `compaction_update`s surface `/compact` only as plain
/// text chunks (#1050). Markers are matched as strings; a miss or false hit
/// never loses transcript data.
pub(super) fn is_compact_completion(text: &str) -> bool {
    text.contains("Compacting completed.")
}

pub(super) fn is_compact_start(text: &str) -> bool {
    text.contains("Compacting...")
}

/// The adapter interpolates a reason after this prefix.
pub(super) fn is_compact_failure(text: &str) -> bool {
    text.contains("Compacting failed")
}

/// Selects sparse compaction observations for the runner's existing capability checks.
pub(crate) fn native_compaction_cue(update: &serde_json::Value) -> bool {
    match update
        .get("sessionUpdate")
        .and_then(serde_json::Value::as_str)
    {
        Some("compaction_update") => true,
        Some("agent_message_chunk") => update
            .get("content")
            .filter(|content| {
                content.get("type").and_then(serde_json::Value::as_str) == Some("text")
            })
            .and_then(|content| content.get("text"))
            .and_then(serde_json::Value::as_str)
            .is_some_and(|text| {
                is_compact_start(text) || is_compact_completion(text) || is_compact_failure(text)
            }),
        _ => false,
    }
}

/// The model forgot its plan, so a finished compaction clears the plan strip.
fn cleared_plan() -> Event {
    Event::PlanUpdated {
        plan: Plan {
            plan_id: format!("plan-{}", crate::time::Timestamp::now().as_millis()),
            version: 1,
            steps: Vec::new(),
        },
    }
}

fn blocks_text(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect()
}

/// A summary patch as an event: `None` when the update leaves the summary
/// unchanged, empty text when it clears it.
fn compaction_summary_event(
    id: &CompactionId,
    summary: &MaybeUndefined<Vec<ContentBlock>>,
) -> Option<Event> {
    let text = match summary {
        MaybeUndefined::Undefined => return None,
        MaybeUndefined::Null => String::new(),
        MaybeUndefined::Value(blocks) => blocks_text(blocks),
    };
    Some(Event::ConversationCompactionSummary {
        compaction_id: id.to_string(),
        text: if text.trim().is_empty() {
            String::new()
        } else {
            text
        },
    })
}

/// Keyed by compaction, so a later error for the same id replaces it.
fn compaction_failed_notice(id: &CompactionId, error: Option<String>) -> Event {
    Event::SessionNotice {
        severity: "error".to_string(),
        title: "Compaction failed".to_string(),
        description: error,
        key: Some(format!("compaction-{id}")),
    }
}

/// Length-prefix the session so unrestricted ACP ids cannot share a transcript key.
pub(super) fn qualify_compaction_id(session: &SessionId, update: &mut SessionUpdate) {
    let id = match update {
        SessionUpdate::CompactionUpdate(u) => &mut u.compaction_id,
        SessionUpdate::CompactionSummaryChunk(c) => &mut c.compaction_id,
        _ => return,
    };
    *id = CompactionId::new(format!("{}:{}{}", session.0.len(), session.0, id.0));
}

pub(super) enum CompactionFold {
    Pass,
    /// A chunk outside the open compaction, or claude-agent-acp's status-only
    /// repeat of a terminal; neither may read as progress or a second divider.
    Skip,
    /// A later terminal for the same id: only its summary patch applies.
    Patch(Box<Event>),
}

enum ActiveCompaction {
    Structured(CompactionId),
    Text,
}

/// Folds typed and text compaction lifecycles before their consumers.
/// Streamed summaries move onto completions that lack one.
#[derive(Default)]
pub(super) struct CompactionTracker {
    active: Option<ActiveCompaction>,
    /// Keep the last stamp after settlement so delayed older cues cannot replace its fold.
    current_scope: Option<std::sync::Arc<crate::acp::establishment::NativeRequestContext>>,
    /// A contended cue is folded, but cannot grant current runtime authority.
    current_pending: bool,
    current_original: Option<(
        crate::acp::runner_lifecycle::RunnerIdentity,
        crate::acp::establishment::AttemptId,
    )>,
    chunks: String,
    /// Finished ids, so a late patch for an earlier compaction is still a patch.
    terminal: std::collections::HashSet<CompactionId>,
}

impl CompactionTracker {
    pub(super) fn begin_original(
        &mut self,
        owner: crate::acp::runner_lifecycle::RunnerIdentity,
        attempt: crate::acp::establishment::AttemptId,
    ) {
        *self = Self::default();
        self.current_original = Some((owner, attempt));
    }

    pub(super) fn is_active(&mut self) -> bool {
        if self.active.is_none() && !self.current_pending {
            return false;
        }
        let Some(scope) = self.current_scope.as_ref() else {
            return self.active.is_some();
        };
        match scope.try_effect_guard() {
            Ok(_guard) => {
                self.current_pending = false;
                self.active.is_some()
            }
            Err(error) if error.is::<crate::process::worker_registry::RegistryBusy>() => {
                // A retained terminal is not permission to steer while qualification is unknown.
                true
            }
            Err(_) => {
                // Only this captured scope retires; it is never rebased onto a replacement.
                self.active = None;
                self.current_pending = false;
                false
            }
        }
    }

    /// Retain a contended lifecycle fold, then requalify it at the runtime consumer.
    /// The ingress reader never waits for the lifecycle or registry exclusion.
    pub(super) fn observe_current(
        &mut self,
        update: &mut SessionUpdate,
        scope: std::sync::Arc<crate::acp::establishment::NativeRequestContext>,
    ) -> bool {
        let crate::acp::establishment::NativeRequestScope::Session { permission } = &scope.scope
        else {
            return false;
        };
        let original = (permission.owner, permission.postimage.attempt_id);
        if self
            .current_original
            .is_some_and(|expected| expected != original)
        {
            return false;
        }
        let qualification = scope.try_effect_guard();
        let pending = match &qualification {
            Ok(_) => false,
            Err(error) if error.is::<crate::process::worker_registry::RegistryBusy>() => true,
            Err(_) => return false,
        };
        if let Some(current) = &self.current_scope {
            if current.scope != scope.scope {
                if pending {
                    let (
                        crate::acp::establishment::NativeRequestScope::Session {
                            permission: known,
                        },
                        crate::acp::establishment::NativeRequestScope::Session {
                            permission: incoming,
                        },
                    ) = (&current.scope, &scope.scope)
                    else {
                        return false;
                    };
                    if known.owner != incoming.owner || known.generation >= incoming.generation {
                        return false;
                    }
                }
                *self = Self::default();
            }
        }
        self.observe(update);
        self.current_pending = pending;
        self.current_original = Some(original);
        drop(qualification);
        self.current_scope = Some(scope);
        pending
    }

    fn has_id(&self, id: &CompactionId) -> bool {
        matches!(&self.active, Some(ActiveCompaction::Structured(active)) if active == id)
    }

    pub(super) fn observe(&mut self, update: &mut SessionUpdate) -> CompactionFold {
        match update {
            SessionUpdate::AgentMessageChunk(chunk) => {
                if let ContentBlock::Text(text) = &chunk.content {
                    if is_compact_start(&text.text) {
                        self.active.get_or_insert(ActiveCompaction::Text);
                    }
                    if (is_compact_completion(&text.text) || is_compact_failure(&text.text))
                        && matches!(self.active, Some(ActiveCompaction::Text))
                    {
                        self.active = None;
                    }
                }
                CompactionFold::Pass
            }
            SessionUpdate::CompactionSummaryChunk(chunk) => {
                if !self.has_id(&chunk.compaction_id) {
                    return CompactionFold::Skip;
                }
                if let ContentBlock::Text(t) = &chunk.content {
                    self.chunks.push_str(&t.text);
                }
                CompactionFold::Pass
            }
            SessionUpdate::CompactionUpdate(u) if u.status == CompactionStatus::InProgress => {
                if !self.has_id(&u.compaction_id) {
                    self.active = Some(ActiveCompaction::Structured(u.compaction_id.clone()));
                    self.chunks.clear();
                }
                CompactionFold::Pass
            }
            // Custom and future statuses (`paused`) leave the compaction open.
            SessionUpdate::CompactionUpdate(u)
                if matches!(
                    u.status,
                    CompactionStatus::Completed
                        | CompactionStatus::Failed
                        | CompactionStatus::Cancelled
                ) =>
            {
                if !self.terminal.insert(u.compaction_id.clone()) {
                    let patch = if u.status == CompactionStatus::Failed && !u.error.is_undefined() {
                        Some(compaction_failed_notice(
                            &u.compaction_id,
                            u.error.clone().take(),
                        ))
                    } else {
                        compaction_summary_event(&u.compaction_id, &u.summary)
                    };
                    return patch
                        .map_or(CompactionFold::Skip, |e| CompactionFold::Patch(Box::new(e)));
                }
                let streamed = if self.has_id(&u.compaction_id) {
                    self.active = None;
                    std::mem::take(&mut self.chunks)
                } else {
                    String::new()
                };
                if u.status == CompactionStatus::Completed
                    && u.summary.is_undefined()
                    && !streamed.is_empty()
                {
                    u.summary =
                        MaybeUndefined::Value(vec![ContentBlock::Text(TextContent::new(streamed))]);
                }
                CompactionFold::Pass
            }
            _ => CompactionFold::Pass,
        }
    }
}

/// Drops the adapter's leaked consolidated `agent_message_chunk`, which
/// re-sends a streamed text block whole under a different message id and
/// would otherwise double the message (#2281).
///
/// A same-id chunk is always a genuine delta. A chunk with a different or
/// one-sided id that restates the open block verbatim is the leak. Two
/// id-less chunks are ambiguous and never dropped.
#[derive(Default)]
pub(super) struct AgentMessageDedup {
    block: Option<AgentTextBlock>,
}

struct AgentTextBlock {
    id: Option<MessageId>,
    text: String,
}

impl AgentMessageDedup {
    pub(super) fn reset(&mut self) {
        self.block = None;
    }

    /// True when `update` is the leaked restatement and must be skipped.
    pub(super) fn observe(&mut self, update: &SessionUpdate) -> bool {
        let SessionUpdate::AgentMessageChunk(chunk) = update else {
            self.block = None;
            return false;
        };
        let ContentBlock::Text(t) = &chunk.content else {
            self.block = None;
            return false;
        };
        if t.text.is_empty() {
            // The adapter opens each block with an empty chunk.
            self.block = Some(AgentTextBlock {
                id: chunk.message_id.clone(),
                text: String::new(),
            });
            return false;
        }
        match &mut self.block {
            Some(block) if block.id == chunk.message_id => {
                block.text.push_str(&t.text);
                false
            }
            Some(block) if block.text == t.text => {
                self.block = None;
                true
            }
            _ => {
                self.block = Some(AgentTextBlock {
                    id: chunk.message_id.clone(),
                    text: t.text.clone(),
                });
                false
            }
        }
    }
}

/// Claude Code keepalive pings use `<toolId>-heartbeat-<N>` and would render
/// as phantom tool cards (#3084).
pub(super) fn is_heartbeat_tool_call_id(id: &str) -> bool {
    id.rsplit_once("-heartbeat-")
        .is_some_and(|(_, suffix)| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()))
}

pub(super) fn is_wake_tool_title(title: &str) -> bool {
    matches!(title, "ScheduleWakeup" | "Monitor")
}

/// The wake event of an untitled `ToolCallUpdate` whose tool name was
/// restored from its initial `ToolCall`.
pub(super) fn restored_wake_tool_event(
    profile: &'static agent_profiles::AgentProfile,
    handled: Handled,
    update: &SessionUpdate,
    title: &str,
) -> Option<Event> {
    let SessionUpdate::ToolCallUpdate(u) = update else {
        return None;
    };
    wake_tool_event(
        profile,
        handled,
        Some(title),
        u.fields.raw_input.as_ref()?,
        &u.tool_call_id.0,
        u.fields.status == Some(ToolCallStatus::Failed),
    )
}

/// A wake or monitor tool's own event, `None` for any other tool or a profile
/// that does not synthesize them. Args reach `ToolCall` on some adapters and
/// only a later `ToolCallUpdate` on others (#1091), so both arms call this.
/// A failed call arms nothing, and a primitive the proxy handles is its to emit.
fn wake_tool_event(
    profile: &'static agent_profiles::AgentProfile,
    handled: Handled,
    title: Option<&str>,
    raw: &serde_json::Value,
    call: &str,
    failed: bool,
) -> Option<Event> {
    if !profile.supports_wakeup_tools || failed {
        return None;
    }
    let mut event = match title? {
        "ScheduleWakeup" => wakeup_event_from_raw(raw),
        "Monitor" => monitor_event_from_raw(raw),
        _ => None,
    }?;
    let primitive = match event {
        Event::WakeupScheduled { .. } => Primitive::Wakeup,
        _ => Primitive::Monitor,
    };
    if handled.contains(primitive) {
        return None;
    }
    if let Event::WakeupScheduled { tool_call_id, .. } | Event::MonitorArmed { tool_call_id, .. } =
        &mut event
    {
        *tool_call_id = Some(call.to_string());
    }
    info!(target: "acp.protocol.wakeup", ?event, "emitting wake tool event");
    Some(event)
}

/// The wire string for a notice severity. An unknown level deserializes into
/// `Other` and is carried through verbatim, so a future ACP level still reaches
/// the surfaces intact; the wildcard only covers a variant upstream names
/// later, which reads as advisory until it is mapped here.
fn notice_severity_str(severity: &NoticeSeverity) -> &str {
    match severity {
        NoticeSeverity::Info => "info",
        NoticeSeverity::Warning => "warning",
        NoticeSeverity::Error => "error",
        NoticeSeverity::Other(other) => other,
        _ => "info",
    }
}

/// TodoWrite arrives as a checklist plan; a synthetic TodoWrite card pair
/// records each update in the transcript. A legacy plan has no id, so one is minted.
fn checklist_events(entries: Vec<PlanEntry>, plan_id: Option<String>) -> Vec<Event> {
    let ts_ms = crate::time::Timestamp::now().as_millis();
    let seq = SYNTHETIC_TOOL_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let plan_id = plan_id.unwrap_or_else(|| format!("plan-{ts_ms}-{seq}"));
    let tool_id = format!("todo-{ts_ms}-{seq}");
    let todos_json: Vec<serde_json::Value> = entries
        .iter()
        .map(|e| {
            serde_json::json!({
                "content": e.content,
                "status": plan_status_to_str(&e.status),
            })
        })
        .collect();
    let args_preview = serde_json::json!({ "todos": todos_json }).to_string();
    let steps: Vec<PlanStep> = entries
        .into_iter()
        .enumerate()
        .map(|(i, e)| PlanStep {
            id: format!("step-{i}"),
            title: e.content,
            detail: None,
            status: map_plan_status(e.status),
        })
        .collect();
    let now = crate::time::Timestamp::now();
    vec![
        Event::ToolCallStarted {
            tool_call: ToolCall {
                prompt: None,
                id: tool_id.clone(),
                name: "TodoWrite".to_string(),
                kind: "other".to_string(),
                args_preview,
                started_at: now,
                parent_tool_call_id: None,
                memory_recall: None,
                tool_name: None,
                tool_presentation: Some(crate::acp::state::ToolPresentation {
                    role: Some(aoe_meta::ToolRole::TodoList),
                    synthesized: true,
                    ..Default::default()
                }),
                diffs: Vec::new(),
            },
        },
        Event::PlanUpdated {
            plan: Plan {
                plan_id,
                version: 1,
                steps,
            },
        },
        Event::ToolCallCompleted {
            tool_call_id: tool_id,
            is_error: false,
            content: String::new(),
            output: Vec::new(),
            completed_at: now,
            async_subagent: false,
            output_redacted: false,
        },
    ]
}

/// Whether this frame completes its call with an output the client never received. A
/// failed call keeps its error text.
fn output_redacted(
    meta: &Option<agent_client_protocol::v1::schema::Meta>,
    completed: bool,
) -> bool {
    completed && aoe_meta::envelope_of(meta).is_some_and(|e| e.output_redacted == Some(true))
}

/// Unmapped variants pass through as `RawAgentUpdate`. `profile` gates the
/// claude-specific synthesis (subagent linkage, wake tools); `handled` names
/// the primitives a proxy owns, whose agent-specific fallbacks are skipped.
pub(super) fn map_update_to_events(
    update: SessionUpdate,
    profile: &'static agent_profiles::AgentProfile,
    handled: Handled,
    presentations: &agent_profiles::ToolPresentations,
) -> Vec<Event> {
    match update {
        SessionUpdate::AgentMessageChunk(chunk) => match chunk.content {
            ContentBlock::Text(text) => {
                let mut events = vec![Event::AgentMessageChunk {
                    text: text.text.clone(),
                    message_id: chunk.message_id.map(|id| id.0.to_string()),
                }];
                if is_compact_start(&text.text) {
                    events.push(Event::ConversationCompactionStarted);
                }
                if is_compact_completion(&text.text) {
                    events.push(Event::ConversationCompacted);
                    events.push(cleared_plan());
                }
                if is_compact_failure(&text.text) {
                    events.push(Event::ConversationCompactionFailed);
                }
                events
            }
            ContentBlock::Image(image) => vec![Event::AgentMessageImage {
                mime_type: image.mime_type,
                data: cap_inline_media(image.data),
                uri: image.uri,
                message_id: chunk.message_id.map(|id| id.0.to_string()),
            }],
            other => vec![raw_event(&other)],
        },
        // Import replay (#2276) and Remote Control messages typed outside AoE; `Shared` drops echoes of AoE prompts.
        SessionUpdate::UserMessageChunk(chunk) => match chunk.content {
            ContentBlock::Text(text) => vec![Event::UserPromptSent {
                merged_prompt_ids: Vec::new(),
                text: text.text,
                attachments: Vec::new(),
                prompt_id: None,
                synthesized: false,
                origin_plugin: None,
                origin_session: None,
                origin: crate::daemon::PromptOrigin::Unknown,
            }],
            other => vec![raw_event(&other)],
        },
        SessionUpdate::AgentThoughtChunk(chunk) => match chunk.content {
            ContentBlock::Text(text) => vec![Event::AgentThoughtChunk {
                text: text.text,
                message_id: chunk.message_id.map(|id| id.0.to_string()),
            }],
            _ => vec![Event::ThinkingStarted],
        },
        SessionUpdate::ToolCall(tc) => {
            let raw_args = tc.raw_input.clone().unwrap_or(serde_json::Value::Null);
            // Empty rather than "null" without raw_input (#1713).
            let args_preview = preview_optional_args(tc.raw_input.as_ref());
            let aoe = aoe_meta::envelope_of(&tc.meta);
            let parent_tool_call_id = aoe
                .as_ref()
                .and_then(|e| e.parent_tool_call.clone())
                .or_else(|| {
                    (!handled.contains(Primitive::ParentToolCall))
                        .then(|| profile.parent_tool_use_id_from_meta(&tc.meta))
                        .flatten()
                });
            if let Some(parent) = parent_tool_call_id.as_deref() {
                debug!(
                    target: "acp.protocol",
                    child = %tc.tool_call_id.0,
                    parent,
                    kind = %tool_kind_str(&tc.kind),
                    "subagent child tool_call linked to parent via _meta.claudeCode.parentToolUseId"
                );
            }
            let output_redacted = output_redacted(&tc.meta, tc.status == ToolCallStatus::Completed);
            let shared_content = if output_redacted {
                &[][..]
            } else {
                &tc.content[..]
            };
            let memory_recall = match aoe.as_ref().and_then(|e| e.memory_recall.clone()) {
                Some(m) => Some(MemoryRecall {
                    mode: m.mode,
                    paths: m.paths,
                    synthesized_text: m.synthesized_text.filter(|_| !output_redacted),
                }),
                None if profile.supports_memory_recall_tool()
                    && !handled.contains(Primitive::MemoryRecall) =>
                {
                    extract_memory_recall(&tc.meta, &tc.locations, shared_content)
                }
                None => None,
            };
            let diffs = extract_diffs_from_content(&tc.content);
            let tool_name = clean_tool_name(tc.name.as_deref());
            let tool_call = ToolCall {
                id: tc.tool_call_id.0.to_string(),
                name: tc.title.clone(),
                kind: tool_kind_str(&tc.kind),
                args_preview: args_preview.clone(),
                prompt: tc.raw_input.as_ref().and_then(full_prompt),
                started_at: crate::time::Timestamp::now(),
                parent_tool_call_id,
                memory_recall,
                tool_presentation: aoe
                    .as_ref()
                    .and_then(|e| e.tool_presentation.clone())
                    .map(Into::into)
                    .or_else(|| {
                        agent_profiles::tool_presentation(
                            presentations,
                            &tc.title,
                            tool_name.as_deref(),
                            tc.raw_input.as_ref(),
                        )
                    }),
                tool_name,
                diffs,
            };
            let mut events = vec![Event::ToolCallStarted { tool_call }];
            // History replay reports a final status on the initial call (#5206).
            if matches!(
                tc.status,
                ToolCallStatus::Completed | ToolCallStatus::Failed
            ) {
                events.push(Event::ToolCallCompleted {
                    tool_call_id: tc.tool_call_id.0.to_string(),
                    is_error: matches!(tc.status, ToolCallStatus::Failed),
                    content: extract_tool_content_text(shared_content),
                    output: extract_tool_output_blocks(shared_content),
                    completed_at: crate::time::Timestamp::now(),
                    async_subagent: tc.status == ToolCallStatus::Completed
                        && matches!(
                            detect_off_protocol_work_completed(&tc.content),
                            Some(OffProtocolWorkKind::AsyncAgent)
                        ),
                    output_redacted,
                });
            }
            if is_destructive(
                &tc.title,
                &tool_kind_str(&tc.kind),
                &args_preview,
                tc.raw_input.as_ref(),
            ) {
                debug!(target: "acp.protocol", "tool {} flagged destructive on tool_call ingest", tc.title);
            }
            if let Some(plan) = aoe
                .as_ref()
                .and_then(|e| e.plan_proposal.as_ref())
                .and_then(|p| plan_from_markdown(&p.markdown))
            {
                events.push(Event::PlanUpdated { plan });
            }
            events.extend(wake_tool_event(
                profile,
                handled,
                Some(tc.title.as_str()),
                &raw_args,
                &tc.tool_call_id.0,
                tc.status == ToolCallStatus::Failed,
            ));
            events
        }
        SessionUpdate::ToolCallUpdate(update) => {
            let id = update.tool_call_id.0.to_string();
            if profile.emits_heartbeat_keepalives && is_heartbeat_tool_call_id(&id) {
                return Vec::new();
            }
            // `InProgress` re-stamps `started_at` so durations measure the
            // tool, not adapter scheduling (#1060).
            let (is_error, completed, in_progress) = match update.fields.status {
                Some(ToolCallStatus::Failed) => (true, true, false),
                Some(ToolCallStatus::Completed) => (false, true, false),
                Some(ToolCallStatus::InProgress) => (false, false, true),
                _ => (false, false, false),
            };
            let output_redacted = output_redacted(&update.meta, completed && !is_error);
            let content_text = update
                .fields
                .content
                .as_ref()
                .filter(|_| !output_redacted)
                .map(|blocks| extract_tool_content_text(blocks))
                .unwrap_or_default();
            // `Some` replaces the card's diffs, so frames without diff blocks
            // stay `None` (#1721).
            let new_diffs = update
                .fields
                .content
                .as_ref()
                .and_then(|blocks| {
                    let diffs = extract_diffs_from_content(blocks);
                    (!diffs.is_empty()).then_some(diffs)
                })
                .or_else(|| write_diff_from_meta(&update.meta));
            let input = update.fields.raw_input.as_ref().filter(|v| !v.is_null());
            let new_prompt = input.and_then(full_prompt);
            let new_args_preview = input.map(preview_args);
            let output_blocks = (completed && !output_redacted)
                .then(|| {
                    update
                        .fields
                        .content
                        .as_deref()
                        .map(extract_tool_output_blocks)
                })
                .flatten()
                .unwrap_or_default();
            let new_title = update.fields.title.clone();
            let new_tool_name = clean_tool_name(update.fields.name.as_deref());
            let new_presentation = new_title.as_deref().zip(input).and_then(|(title, raw)| {
                agent_profiles::tool_presentation(
                    presentations,
                    title,
                    new_tool_name.as_deref(),
                    Some(raw),
                )
            });
            let mut events: Vec<Event> = Vec::new();
            // A stable name can accompany launch metadata without changing the call's body.
            let metadata_only = new_title.is_none()
                && new_args_preview.is_none()
                && !in_progress
                && new_diffs.is_none();
            if !metadata_only || new_tool_name.is_some() {
                events.push(Event::ToolCallUpdated {
                    tool_call_id: id.clone(),
                    title: new_title,
                    args_preview: new_args_preview,
                    prompt: new_prompt,
                    started_at: in_progress.then(crate::time::Timestamp::now),
                    diffs: new_diffs,
                    parent_tool_call_id: None,
                    tool_name: new_tool_name,
                    tool_presentation: new_presentation,
                });
            }
            if completed {
                let async_subagent = matches!(
                    detect_off_protocol_work_completed(
                        update.fields.content.as_deref().unwrap_or_default()
                    ),
                    Some(OffProtocolWorkKind::AsyncAgent)
                );
                events.push(Event::ToolCallCompleted {
                    tool_call_id: id,
                    is_error,
                    content: content_text,
                    output: output_blocks,
                    completed_at: crate::time::Timestamp::now(),
                    async_subagent,
                    output_redacted,
                });
            } else if !content_text.is_empty() {
                events.push(Event::ToolCallContent {
                    tool_call_id: id,
                    content: content_text,
                });
            } else if metadata_only {
                let cue = background_resource_from_parts(
                    Some(id.as_str()),
                    update.meta.as_ref().and_then(|meta| meta.get("claudeCode")),
                );
                match cue {
                    Some(cue @ BackgroundResourceCue::Agent { .. }) => {
                        events.extend(cue.into_agent_event());
                    }
                    None if !events.is_empty() => {}
                    other => {
                        let payload =
                            serde_json::to_value(&update).unwrap_or(serde_json::Value::Null);
                        if profile.supports_wakeup_tools {
                            match other {
                                Some(cue @ BackgroundResourceCue::Bash { .. })
                                    if !handled.contains(Primitive::BackgroundTask) =>
                                {
                                    events.extend(cue.into_monitor_event());
                                    events.extend(cue.into_task_event());
                                }
                                Some(cue @ BackgroundResourceCue::Workflow { .. })
                                    if !handled.contains(Primitive::WorkflowRun) =>
                                {
                                    events.extend(cue.into_task_event());
                                }
                                _ => {}
                            }
                        }
                        events.push(Event::RawAgentUpdate { payload });
                    }
                }
            }
            if let Some(raw) = update.fields.raw_input.as_ref() {
                events.extend(wake_tool_event(
                    profile,
                    handled,
                    update.fields.title.as_deref(),
                    raw,
                    &update.tool_call_id.0,
                    is_error,
                ));
            }
            // These results may also complete the call or carry content.
            if let Some(meta) = update
                .meta
                .filter(|_| profile.supports_wakeup_tools && !is_error)
            {
                let result = serde_json::Value::Object(serde_json::Map::from_iter([
                    (
                        "toolCallId".to_string(),
                        update.tool_call_id.0.as_ref().into(),
                    ),
                    ("_meta".to_string(), serde_json::Value::Object(meta)),
                ]));
                if !handled.contains(Primitive::Monitor) {
                    events.extend(monitor_task_started_from_value(&result));
                }
                // Core still starts the tasks of an unclaimed primitive, and
                // this is the only end signal for a killed one.
                if ![
                    Primitive::BackgroundTask,
                    Primitive::WorkflowRun,
                    Primitive::Monitor,
                ]
                .iter()
                .all(|p| handled.contains(*p))
                {
                    events.extend(background_task_stopped_from_value(&result));
                }
            }
            events
        }
        SessionUpdate::Plan(p) => checklist_events(p.entries, None),
        // One plan strip shows the latest plan; the ACP id becomes its
        // `plan_id`, so a removal clears only the plan it names.
        SessionUpdate::PlanUpdate(update) => match update.plan {
            PlanUpdateContent::Items(items) => {
                checklist_events(items.entries, Some(items.plan_id.to_string()))
            }
            PlanUpdateContent::Markdown(md) => plan_from_markdown(&md.content)
                .map(|plan| Event::PlanUpdated {
                    plan: Plan {
                        plan_id: md.plan_id.to_string(),
                        ..plan
                    },
                })
                .into_iter()
                .collect(),
            other => {
                debug!(target: "acp.protocol", ?other, "ignoring unsupported plan_update type");
                Vec::new()
            }
        },
        SessionUpdate::PlanRemoved(removed) => vec![Event::PlanRemoved {
            plan_id: removed.plan_id.to_string(),
        }],
        SessionUpdate::CurrentModeUpdate(mode_update) => {
            let id = mode_update.current_mode_id.0.to_string();
            // The legacy enum also folds gemini ApprovalMode ids (#1819).
            let mode = match id.as_str() {
                "default" => SessionMode::Default,
                "plan" => SessionMode::Plan,
                "accept_edits" | "acceptEdits" | "auto_edit" | "autoEdit" => {
                    SessionMode::AcceptEdits
                }
                "bypass_permissions" | "bypassPermissions" | "yolo" => {
                    SessionMode::BypassPermissions
                }
                _ => SessionMode::Default,
            };
            vec![
                Event::CurrentModeChanged {
                    current_mode_id: id,
                },
                Event::ModeChanged { mode },
            ]
        }
        SessionUpdate::UsageUpdate(u) => {
            let usage = SessionUsage {
                used: u.used,
                size: u.size,
                cost: u.cost.map(|c| UsageCost {
                    amount: c.amount,
                    currency: c.currency,
                }),
            };
            vec![Event::UsageUpdated { usage }]
        }
        SessionUpdate::AvailableCommandsUpdate(u) => {
            use agent_client_protocol::v1::schema::AvailableCommandInput;
            let commands: Vec<AvailableCommand> = u
                .available_commands
                .into_iter()
                .map(|c| {
                    let hint = match c.input {
                        Some(AvailableCommandInput::Unstructured(u)) => Some(u.hint),
                        _ => None,
                    };
                    AvailableCommand {
                        name: c.name,
                        description: c.description,
                        accepts_input: hint.is_some(),
                        input_hint: hint.map(|h| h.trim().to_owned()).filter(|h| !h.is_empty()),
                    }
                })
                .collect();
            debug!(
                target: "acp.protocol",
                count = commands.len(),
                "received AvailableCommandsUpdate from agent"
            );
            vec![Event::AvailableCommandsUpdated { commands }]
        }
        SessionUpdate::ConfigOptionUpdate(update) => {
            let options: Vec<ConfigOptionDescriptor> = update
                .config_options
                .into_iter()
                .filter_map(map_acp_config_option)
                .collect();
            debug!(
                target: "acp.protocol",
                count = options.len(),
                "received ConfigOptionUpdate from agent"
            );
            vec![Event::ConfigOptionsUpdated { options }]
        }
        SessionUpdate::Notice(notice) => {
            let severity = notice_severity_str(&notice.severity);
            debug!(
                target: "acp.protocol",
                severity,
                "received session Notice from agent"
            );
            vec![Event::SessionNotice {
                severity: severity.to_string(),
                title: notice.title,
                description: notice.description,
                key: None,
            }]
        }
        SessionUpdate::CompactionUpdate(update) => match update.status {
            CompactionStatus::InProgress => vec![Event::ConversationCompactionStarted],
            CompactionStatus::Completed => {
                // Always sent, so the summary row anchors beside the divider
                // even when its text arrives later.
                let summary = compaction_summary_event(&update.compaction_id, &update.summary)
                    .unwrap_or_else(|| Event::ConversationCompactionSummary {
                        compaction_id: update.compaction_id.to_string(),
                        text: String::new(),
                    });
                vec![Event::ConversationCompacted, summary, cleared_plan()]
            }
            CompactionStatus::Failed => vec![
                Event::ConversationCompactionFailed,
                compaction_failed_notice(&update.compaction_id, update.error.take()),
            ],
            // A cancel is reported by the turn's own terminal.
            _ => Vec::new(),
        },
        // Folded into the completion by `CompactionTracker`.
        SessionUpdate::CompactionSummaryChunk(_) => Vec::new(),
        // AoE owns automatic renaming, so agent titles are ignored.
        SessionUpdate::SessionInfoUpdate(_) => Vec::new(),
        other => vec![raw_event(&other)],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::acp_client::test_helpers::{compaction_chunk, compaction_update, text_chunk};
    use crate::acp::acp_client::tool_context::{
        apply_restored_presentation, capture_tool_context_input, restore_presentation,
        update_tool_context_cache,
    };
    use crate::acp::acp_client::transcript_filter::{is_transcript_event, transcript_event_kind};
    use agent_client_protocol::v1::schema::{
        Content, ToolCall as AcpToolCall, ToolCallContent, ToolCallStatus, ToolCallUpdate,
        ToolCallUpdateFields,
    };

    fn claude(update: SessionUpdate) -> Vec<Event> {
        map_update_to_events(
            update,
            &agent_profiles::CLAUDE,
            Handled::default(),
            &agent_profiles::CLAUDE.execution.tool_presentations,
        )
    }

    #[test]
    fn a_withheld_recall_keeps_its_paths_but_not_its_text() {
        let explicit = serde_json::json!({"mode": "synthesize", "paths": ["/m.md"], "synthesized_text": "text"});
        for (primitive, marked) in [(false, false), (false, true), (true, false), (true, true)] {
            let mut aoe = serde_json::json!({"v": 5, "key": "k", "output_redacted": marked});
            if primitive {
                aoe["memory_recall"] = explicit.clone();
            }
            let update = serde_json::from_value(serde_json::json!({
                "sessionUpdate": "tool_call", "toolCallId": "t", "title": "T", "status": "completed",
                "locations": [{"path": "/m.md"}],
                "content": [{"type": "content", "content": {"type": "text", "text": "text"}}],
                "_meta": {"aoe": aoe, "claudeCode": {
                    "toolName": "memory_recall", "toolResponse": {"mode": "synthesize"}
                }},
            }))
            .unwrap();
            let events = claude(update);
            let Some(Event::ToolCallStarted { tool_call }) = events.first() else {
                panic!("no start");
            };
            let recall = tool_call.memory_recall.as_ref().unwrap();
            assert_eq!(
                (
                    recall.mode.as_str(),
                    recall.paths.as_slice(),
                    recall.synthesized_text.as_deref()
                ),
                (
                    "synthesize",
                    &["/m.md".to_string()][..],
                    (!marked).then_some("text")
                ),
                "primitive={primitive} marked={marked}"
            );
        }
    }

    /// Claude's own parsing yields the event once; a proxy that claims the
    /// primitive removes it from core, with the Claude metadata still present.
    #[test]
    fn a_claimed_primitive_skips_claudes_own_parsing() {
        use serde_json::json;
        type Pick = fn(&Event) -> bool;
        let call = |extra: serde_json::Value| {
            let mut update = json!({"sessionUpdate": "tool_call", "toolCallId": "t", "title": "T"});
            update
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            update
        };
        let private = |tool: &str, response: serde_json::Value| {
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "t",
                "_meta": {"claudeCode": {"toolName": tool, "toolResponse": response}}})
        };
        let bash = json!({"backgroundTaskId": "b1"});
        let bash_badge: Pick = |e| matches!(e, Event::MonitorArmed { .. });
        let workflow = json!({"status": "async_launched", "taskId": "w1", "runId": "r1"});
        let stop = json!({"message": "Successfully stopped task: b1", "task_id": "b1"});
        // (primitive, update, event the fallback makes, count unclaimed and claimed)
        let cases: Vec<(Primitive, serde_json::Value, Pick, [usize; 2])> = vec![
            (
                Primitive::ParentToolCall,
                call(json!({"_meta": {"claudeCode": {"parentToolUseId": "p"}}})),
                |e| matches!(e, Event::ToolCallStarted { tool_call } if tool_call.parent_tool_call_id.is_some()),
                [1, 0],
            ),
            (
                Primitive::MemoryRecall,
                call(json!({"_meta": {"claudeCode": {"toolName": "memory_recall"}}})),
                |e| matches!(e, Event::ToolCallStarted { tool_call } if tool_call.memory_recall.is_some()),
                [1, 0],
            ),
            (
                Primitive::Wakeup,
                call(json!({"title": "ScheduleWakeup", "rawInput": {"delaySeconds": 60}})),
                |e| matches!(e, Event::WakeupScheduled { .. }),
                [1, 0],
            ),
            (
                Primitive::Monitor,
                call(json!({"title": "Monitor", "rawInput": {"description": "d"}})),
                |e| matches!(e, Event::MonitorArmed { .. }),
                [1, 0],
            ),
            (
                Primitive::Monitor,
                private("Monitor", json!({"taskId": "m1"})),
                |e| matches!(e, Event::MonitorTaskStarted { .. }),
                [1, 0],
            ),
            (
                Primitive::BackgroundTask,
                private("Bash", bash.clone()),
                |e| matches!(e, Event::BackgroundTaskStarted { .. }),
                [1, 0],
            ),
            (
                Primitive::BackgroundTask,
                private("Bash", bash.clone()),
                bash_badge,
                [1, 0],
            ),
            (
                Primitive::Monitor,
                private("Bash", bash.clone()),
                bash_badge,
                [1, 1],
            ),
            (
                Primitive::WorkflowRun,
                private("Workflow", workflow),
                |e| {
                    matches!(
                        e,
                        Event::BackgroundTaskStarted {
                            workflow: Some(_),
                            ..
                        }
                    )
                },
                [1, 0],
            ),
            (
                Primitive::BackgroundTask,
                private("TaskStop", stop.clone()),
                |e| matches!(e, Event::BackgroundTaskFinished { .. }),
                [1, 1],
            ),
        ];
        for (primitive, update, pick, want) in cases {
            let counts = [Handled::default(), Handled::from_iter([primitive])].map(|handled| {
                let update = serde_json::from_value(update.clone()).unwrap();
                let events = map_update_to_events(
                    update,
                    &agent_profiles::CLAUDE,
                    handled,
                    &agent_profiles::CLAUDE.execution.tool_presentations,
                );
                events.iter().filter(|e| pick(e)).count()
            });
            assert_eq!(counts, want, "{primitive:?}: {update}");
        }
        // Only a stream that claims everything core could start drops the fallback.
        let all = Handled::from_iter([
            Primitive::BackgroundTask,
            Primitive::WorkflowRun,
            Primitive::Monitor,
        ]);
        let update = serde_json::from_value(private("TaskStop", stop)).unwrap();
        let events = map_update_to_events(
            update,
            &agent_profiles::CLAUDE,
            all,
            &agent_profiles::CLAUDE.execution.tool_presentations,
        );
        assert!(!events
            .iter()
            .any(|e| matches!(e, Event::BackgroundTaskFinished { .. })));
    }

    fn no_headers() -> agent_profiles::ToolPresentations {
        Default::default()
    }

    fn tool_update(id: &'static str, fields: ToolCallUpdateFields) -> SessionUpdate {
        SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(id, fields))
    }

    fn completed(text: &str) -> ToolCallUpdateFields {
        ToolCallUpdateFields::new()
            .status(ToolCallStatus::Completed)
            .content(vec![ToolCallContent::Content(Content::new(text))])
    }

    fn kinds(events: &[Event]) -> Vec<&'static str> {
        events.iter().map(transcript_event_kind).collect()
    }

    /// The strip and the sidebar, rebuilt from the event log after a daemon
    /// restart, agree: a removal clears only the plan it names, while a driven
    /// `/clear` (which never reaches the adapter) or an agent switch clears
    /// whatever is shown.
    #[test]
    fn plan_state_survives_event_log_replay() {
        use crate::acp::event_store::EventStore;
        use crate::acp::state::{AcpSessionId, AcpState, AgentName};
        use agent_client_protocol::v1::schema::{
            PlanEntryPriority, PlanEntryStatus, PlanRemoved, PlanUpdate,
        };
        let checklist = |status| {
            SessionUpdate::PlanUpdate(PlanUpdate::new(PlanUpdateContent::items(
                "plan",
                vec![PlanEntry::new("a", PlanEntryPriority::Medium, status)],
            )))
        };
        let approved = SessionUpdate::PlanUpdate(PlanUpdate::new(PlanUpdateContent::markdown(
            "plan-mode",
            "- b",
        )));
        let removed = |id| SessionUpdate::PlanRemoved(PlanRemoved::new(id));
        let tmp = tempfile::TempDir::new().unwrap();
        let store = EventStore::open(&tmp.path().join("acp.db"), 1000, Default::default()).unwrap();
        let mut seq = 0;
        let mut record = |events: Vec<Event>| {
            for event in events {
                seq += 1;
                let metadata = match &event {
                    Event::SessionCleared | Event::AgentSwitched { .. } => {
                        crate::acp::event_sender::EventMetadata::host(&event)
                    }
                    _ => crate::acp::event_sender::EventMetadata::history(),
                };
                store.record("s", seq, &event, &metadata).unwrap();
            }
        };
        let mapped = |updates: Vec<SessionUpdate>| updates.into_iter().flat_map(claude).collect();
        // (step id, title) of the plan shown, from the replayed state and the sidebar query.
        let shown = |store: &EventStore| {
            let mut state =
                AcpState::new(AcpSessionId("s".into()), AgentName("claude".into()), None);
            for stored in store.replay_from("s", 0).unwrap() {
                state
                    .apply_scoped_event(stored.seq, &stored.event, &stored.metadata)
                    .unwrap();
            }
            let steps = |plan: crate::acp::state::Plan| -> Vec<(String, String)> {
                plan.steps
                    .into_iter()
                    .map(|s| (s.title, format!("{:?}", s.status)))
                    .collect()
            };
            let replayed = state.current_plan.map(steps);
            assert_eq!(
                replayed,
                store.latest_plan("s").map(steps),
                "strip and sidebar"
            );
            replayed
        };
        let step = |title: &str, status: &str| Some(vec![(title.to_string(), status.to_string())]);

        record(mapped(vec![
            checklist(PlanEntryStatus::Pending),
            checklist(PlanEntryStatus::Completed),
        ]));
        assert_eq!(shown(&store), step("a", "Done"));
        record(mapped(vec![approved, removed("plan")]));
        assert_eq!(
            shown(&store),
            step("b", "Pending"),
            "stale id leaves the approved plan"
        );
        record(mapped(vec![removed("plan-mode")]));
        assert_eq!(shown(&store), None);
        for (name, drop) in [
            ("driven /clear", Event::SessionCleared),
            (
                "agent switch",
                Event::AgentSwitched {
                    from: "claude".into(),
                    to: "codex".into(),
                    reason: "user".into(),
                },
            ),
        ] {
            record(mapped(vec![checklist(PlanEntryStatus::Pending)]));
            assert_eq!(shown(&store), step("a", "Pending"), "{name}");
            record(vec![drop]);
            assert_eq!(shown(&store), None, "{name}");
        }
    }

    #[test]
    fn dedup_cases() {
        let restated = "Concrete repro. Let me inspect the events around lgtm and the \"Plan approved\" message in that session.";
        // (chunks as (text, id), dropped flags)
        let cases: Vec<Vec<(&str, Option<&str>, bool)>> = vec![
            // The reported leak: deltas, then the whole block under a new id.
            vec![
                ("", Some("m1"), false),
                (
                    "Concrete repro. Let me inspect the events around lgtm and",
                    Some("m1"),
                    false,
                ),
                (
                    " the \"Plan approved\" message in that session.",
                    Some("m1"),
                    false,
                ),
                (restated, Some("m2"), true),
            ],
            // Id-less deltas, restatement with a fallback uuid.
            vec![
                ("", None, false),
                ("Getting the real failure log,", None, false),
                (" not guessing this time.", None, false),
                (
                    "Getting the real failure log, not guessing this time.",
                    Some("uuid-1"),
                    true,
                ),
            ],
            vec![
                ("hello world", Some("m1"), false),
                ("hello world", Some("m2"), true),
            ],
            // Repeated same-id deltas are real output.
            vec![
                ("", Some("m1"), false),
                ("ha", Some("m1"), false),
                ("ha", Some("m1"), false),
            ],
            // Both ids absent is ambiguous: never drop.
            vec![
                ("", None, false),
                ("done", None, false),
                ("done", None, false),
            ],
        ];
        for chunks in cases {
            let mut d = AgentMessageDedup::default();
            for (text, id, dropped) in chunks {
                assert_eq!(d.observe(&text_chunk(text, id)), dropped, "{text:?} {id:?}");
            }
        }

        let mut d = AgentMessageDedup::default();
        assert!(!d.observe(&text_chunk("ab", Some("m1"))));
        assert!(d.observe(&text_chunk("ab", Some("m2"))));
        // A tool call ends the block, so identical text starts a new one.
        assert!(!d.observe(&SessionUpdate::ToolCall(AcpToolCall::new("t", "Read"))));
        assert!(!d.observe(&text_chunk("ab", Some("m3"))));
        assert!(d.observe(&text_chunk("ab", Some("m4"))));
        // reset() forgets the open block.
        d.reset();
        assert!(!d.observe(&text_chunk("ab", Some("m5"))));
    }

    /// Sequences as claude-agent-acp sends them once `session.compaction` is
    /// advertised; the first is a live `/compact`, the last a load replay.
    #[test]
    fn typed_compaction_stream() {
        let summary = |text: &str| serde_json::json!({"summary": [{"type": "text", "text": text}]});
        let none = || serde_json::json!({});
        let start = || compaction_update("a", "in_progress", none());
        let done = |extra| compaction_update("a", "completed", extra);
        let ok = [
            "conversation_compacted",
            "conversation_compaction_summary",
            "plan_updated",
        ];
        let started =
            |tail: &[&'static str]| [&["conversation_compaction_started"][..], tail].concat();
        let cases: Vec<(Vec<SessionUpdate>, Vec<&str>, Vec<&str>)> = vec![
            (
                vec![start(), done(summary("kept")), done(none())],
                started(&ok),
                vec!["kept"],
            ),
            // Same-id terminals patch the summary without a second divider.
            (
                vec![start(), done(summary("old")), done(summary("new"))],
                started(&[&ok[..], &["conversation_compaction_summary"]].concat()),
                vec!["old", "new"],
            ),
            (
                vec![
                    start(),
                    done(summary("old")),
                    done(serde_json::json!({"summary": null})),
                ],
                started(&[&ok[..], &["conversation_compaction_summary"]].concat()),
                vec!["old", ""],
            ),
            // A late patch for an earlier compaction is still only a patch.
            (
                vec![
                    start(),
                    done(summary("a1")),
                    compaction_update("b", "in_progress", none()),
                    compaction_update("b", "completed", none()),
                    done(summary("a2")),
                ],
                started(
                    &[
                        &ok[..],
                        &["conversation_compaction_started"],
                        &ok[..],
                        &["conversation_compaction_summary"],
                    ]
                    .concat(),
                ),
                vec!["a1", "", "a2"],
            ),
            (
                vec![start(), done(none()), done(summary("late"))],
                started(&[&ok[..], &["conversation_compaction_summary"]].concat()),
                vec!["", "late"],
            ),
            (
                vec![
                    start(),
                    compaction_chunk("a", "one"),
                    compaction_chunk("a", " two"),
                    done(none()),
                ],
                started(&ok),
                vec!["one two"],
            ),
            (
                vec![
                    start(),
                    compaction_chunk("a", "partial"),
                    done(summary("full")),
                ],
                started(&ok),
                vec!["full"],
            ),
            (vec![start(), done(none())], started(&ok), vec![""]),
            (
                vec![start(), compaction_update("a", "cancelled", none())],
                started(&[]),
                vec![],
            ),
            (
                vec![
                    start(),
                    compaction_chunk("a", "one"),
                    compaction_update("a", "paused", none()),
                    compaction_chunk("a", " two"),
                    done(none()),
                ],
                started(&ok),
                vec!["one two"],
            ),
            (
                vec![compaction_update("b", "completed", summary("kept"))],
                ok.to_vec(),
                vec!["kept"],
            ),
        ];
        for (updates, want, want_summary) in cases {
            let mut tracker = CompactionTracker::default();
            let events: Vec<Event> = updates
                .into_iter()
                .flat_map(|mut u| match tracker.observe(&mut u) {
                    CompactionFold::Pass => claude(u),
                    CompactionFold::Skip => Vec::new(),
                    CompactionFold::Patch(e) => vec![*e],
                })
                .collect();
            let summaries: Vec<&str> = events
                .iter()
                .filter_map(|e| match e {
                    Event::ConversationCompactionSummary { text, .. } => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(
                (kinds(&events), summaries),
                (want.clone(), want_summary),
                "{want:?}"
            );
        }

        // A chunk after its terminal is dropped, so it cannot read as progress.
        let mut tracker = CompactionTracker::default();
        for mut u in [start(), done(none())] {
            assert!(matches!(tracker.observe(&mut u), CompactionFold::Pass));
        }
        assert!(matches!(
            tracker.observe(&mut compaction_chunk("a", "late")),
            CompactionFold::Skip
        ));
        // Completed ids are never forgotten, however many follow.
        for i in 0..32 {
            tracker.observe(&mut compaction_update(
                &format!("x{i}"),
                "completed",
                none(),
            ));
        }
        assert!(matches!(
            tracker.observe(&mut done(summary("late"))),
            CompactionFold::Patch(_)
        ));

        // A later error for a failed compaction replaces its keyed notice.
        let failed = |extra| compaction_update("a", "failed", extra);
        let mut tracker = CompactionTracker::default();
        let notices: Vec<(String, Option<String>, Option<String>)> = [
            start(),
            failed(serde_json::json!({"error": "aborted"})),
            failed(none()),
            failed(serde_json::json!({"error": "out of tokens"})),
        ]
        .into_iter()
        .flat_map(|mut u| match tracker.observe(&mut u) {
            CompactionFold::Pass => claude(u),
            CompactionFold::Skip => Vec::new(),
            CompactionFold::Patch(e) => vec![*e],
        })
        .filter_map(|e| match e {
            Event::SessionNotice {
                severity,
                title,
                description,
                key,
            } => Some((format!("{severity}: {title}"), description, key)),
            _ => None,
        })
        .collect();
        let key = Some("compaction-a".to_string());
        assert_eq!(
            notices,
            [
                (
                    "error: Compaction failed".into(),
                    Some("aborted".into()),
                    key.clone()
                ),
                (
                    "error: Compaction failed".into(),
                    Some("out of tokens".into()),
                    key
                ),
            ]
        );
        assert!(claude(failed(none()))
            .iter()
            .any(|e| matches!(e, Event::ConversationCompactionFailed)));
    }

    /// An agent switch opens a new native session that may reuse a compaction
    /// id; its rows must not patch the earlier session's.
    #[test]
    fn compaction_ids_are_scoped_to_their_session() {
        use crate::acp::transcript::TranscriptModel;
        for (sessions, ids, keys) in [
            (
                ["s1", "s2"],
                ["a", "b", "a", "b"],
                ["2:s1a", "2:s1b", "2:s2a", "2:s2b"],
            ),
            (
                ["s/a", "s"],
                ["b", "c", "a/b", "a/c"],
                ["3:s/ab", "3:s/ac", "1:sa/b", "1:sa/c"],
            ),
        ] {
            let summary =
                |text: &str| serde_json::json!({"summary": [{"type": "text", "text": text}]});
            let error = |text: &str| serde_json::json!({"error": text});
            let mut model = TranscriptModel::new();
            let mut seq = 0;
            let mut feed =
                |tracker: &mut CompactionTracker, session: &str, mut u: SessionUpdate| {
                    qualify_compaction_id(&SessionId::new(session), &mut u);
                    let events = match tracker.observe(&mut u) {
                        CompactionFold::Pass => claude(u),
                        CompactionFold::Skip => Vec::new(),
                        CompactionFold::Patch(e) => vec![*e],
                    };
                    for event in events {
                        seq += 1;
                        model.apply_scoped_event(
                            seq,
                            &event,
                            &crate::acp::event_sender::EventMetadata::history(),
                        );
                    }
                };
            let (mut one, mut two) = (CompactionTracker::default(), CompactionTracker::default());
            feed(
                &mut one,
                sessions[0],
                compaction_update(ids[0], "completed", summary("first")),
            );
            feed(
                &mut one,
                sessions[0],
                compaction_update(ids[1], "failed", error("e1")),
            );
            feed(
                &mut two,
                sessions[1],
                compaction_update(ids[2], "completed", summary("second")),
            );
            feed(
                &mut two,
                sessions[1],
                compaction_update(ids[3], "failed", error("e2")),
            );
            feed(
                &mut two,
                sessions[1],
                compaction_update(ids[2], "completed", summary("patched")),
            );
            feed(
                &mut two,
                sessions[1],
                compaction_update(ids[3], "failed", error("e3")),
            );
            let rows: Vec<(String, &str)> = model
                .rows()
                .iter()
                .map(|r| (r.id.clone(), r.text.as_str()))
                .filter(|(id, _)| !id.starts_with("compacted-"))
                .collect();
            assert_eq!(
                rows,
                [
                    (format!("compaction-summary-{}", keys[0]), "first"),
                    (
                        format!("notice-compaction-{}", keys[1]),
                        "error: Compaction failed: e1"
                    ),
                    (format!("compaction-summary-{}", keys[2]), "patched"),
                    (
                        format!("notice-compaction-{}", keys[3]),
                        "error: Compaction failed: e3"
                    ),
                ]
            );
            let kinds: Vec<_> = model.rows().iter().map(|r| r.kind).collect();
            use crate::acp::transcript::TranscriptRowKind::{
                Advisory, Compacted, CompactionSummary,
            };
            assert_eq!(
                kinds,
                [
                    Compacted,
                    CompactionSummary,
                    Advisory,
                    Compacted,
                    CompactionSummary,
                    Advisory
                ]
            );
        }
    }

    /// A replayed `Monitor` or `ScheduleWakeup` re-arms nothing: it would read
    /// as a live watch, or a wakeup dated from the replay, after every respawn.
    #[test]
    fn load_replay_drops_monitor_and_wakeup_arms() {
        for armed in [
            Event::MonitorArmed {
                description: None,
                timeout_ms: None,
                tool_call_id: None,
            },
            Event::WakeupScheduled {
                at: crate::time::Timestamp::now(),
                reason: None,
                tool_call_id: None,
            },
            Event::MonitorTaskStarted {
                tool_call_id: "call-1".into(),
                task_id: "task-1".into(),
                timeout_ms: None,
            },
        ] {
            assert!(is_transcript_event(&armed), "{armed:?}");
        }
    }

    #[test]
    fn tool_call_update_mapping() {
        let events = claude(tool_update("tc-1", completed("abc1234 first commit")));
        let [Event::ToolCallCompleted {
            tool_call_id,
            is_error,
            content,
            async_subagent,
            ..
        }] = events.as_slice()
        else {
            panic!("expected ToolCallCompleted, got {events:?}");
        };
        assert_eq!(tool_call_id, "tc-1");
        assert!(!is_error);
        assert_eq!(content, "abc1234 first commit");
        assert!(!async_subagent);

        let events = claude(tool_update(
            "tc-async",
            completed(
                "Async agent launched successfully\nagentId: ae6f0567246843e25 (internal ID)",
            ),
        ));
        assert!(matches!(
            events.as_slice(),
            [Event::ToolCallCompleted {
                async_subagent: true,
                ..
            }]
        ));

        for (kind, status, marked, redacted, content, blocks) in [
            ("tool_call_update", "completed", true, true, "", 0),
            ("tool_call", "completed", true, true, "", 0),
            ("tool_call_update", "completed", false, false, "text", 2),
            ("tool_call_update", "failed", true, false, "text", 0),
        ] {
            let mut frame = serde_json::json!({
                "sessionUpdate": kind, "toolCallId": "t", "title": "T", "status": status,
                "content": [{"type": "content", "content": {"type": "text", "text": "text"}}],
            });
            if marked {
                frame["_meta"] =
                    serde_json::json!({"aoe": {"v": 5, "key": "k", "output_redacted": true}});
            }
            // Text alone lives in `content`; media makes the mapper retain both blocks.
            if status == "completed" {
                frame["content"].as_array_mut().unwrap().push(serde_json::json!({
                    "type": "content", "content": {"type": "image", "mimeType": "image/png", "data": "AQ=="}
                }));
            }
            let update = serde_json::from_value(frame).unwrap();
            let Some(Event::ToolCallCompleted {
                content: got,
                output,
                output_redacted,
                ..
            }) = claude(update).pop()
            else {
                panic!("{kind} {status}: no completion");
            };
            assert_eq!(
                (output_redacted, got.as_str(), output.len()),
                (redacted, content, blocks),
                "{kind} {status} marked={marked}"
            );
        }

        // A name on the launch frame must not displace the background-agent event.
        let mut meta = serde_json::Map::new();
        meta.insert(
            "claudeCode".to_string(),
            serde_json::json!({
                "toolName": "Agent",
                "toolResponse": {
                    "agentId": "a6654829ea0a19032",
                    "description": "grep tmux mentions repo-wide",
                    "prompt": "Grep the repo for tmux.",
                    "outputFile": "/tmp/x/tasks/a6654829ea0a19032.output",
                    "status": "async_launched"
                }
            }),
        );
        let mut update = ToolCallUpdate::new("toolu_01HzYCZK", ToolCallUpdateFields::new());
        update.meta = Some(meta);
        let bare = claude(SessionUpdate::ToolCallUpdate(update.clone()));
        assert!(matches!(
            bare.as_slice(),
            [Event::BackgroundAgentLaunched { .. }]
        ));
        update.fields.name = Some("Agent".into());
        let events = claude(SessionUpdate::ToolCallUpdate(update));
        let [Event::ToolCallUpdated {
            tool_name: Some(name),
            ..
        }, Event::BackgroundAgentLaunched {
            agent_id,
            description,
            output_file,
            ..
        }] = events.as_slice()
        else {
            panic!("expected a name and a launch, got {events:?}");
        };
        assert_eq!(name, "Agent");
        assert_eq!(agent_id, "a6654829ea0a19032");
        assert_eq!(description, "grep tmux mentions repo-wide");
        assert!(output_file.ends_with(".output"));

        {
            let bare = claude(tool_update(
                "tc-3",
                ToolCallUpdateFields::new().status(ToolCallStatus::InProgress),
            ));
            assert!(matches!(
                bare.as_slice(),
                [Event::ToolCallUpdated {
                    started_at: Some(_),
                    title: None,
                    args_preview: None,
                    diffs: None,
                    ..
                }]
            ));
            let streaming = claude(tool_update(
                "tc-2",
                ToolCallUpdateFields::new()
                    .status(ToolCallStatus::InProgress)
                    .content(vec![ToolCallContent::Content(Content::new(
                        "partial output",
                    ))]),
            ));
            assert!(matches!(
                streaming.as_slice(),
                [
                    Event::ToolCallUpdated { started_at: Some(_), .. },
                    Event::ToolCallContent { tool_call_id, content },
                ] if tool_call_id == "tc-2" && content == "partial output"
            ));
        }

        {
            use agent_client_protocol::v1::schema::{Diff, ToolKind};
            let diff = || ToolCallContent::Diff(Diff::new("src/foo.rs", "new").old_text("old"));
            let codex = |update| {
                map_update_to_events(
                    update,
                    &agent_profiles::CODEX,
                    Handled::default(),
                    &no_headers(),
                )
            };

            let mut tc = AcpToolCall::new("tc-edit-1", "Edit src/foo.rs");
            tc.kind = ToolKind::Edit;
            tc.content = vec![diff()];
            let events = codex(SessionUpdate::ToolCall(tc));
            let Event::ToolCallStarted { tool_call } = &events[0] else {
                panic!("expected ToolCallStarted, got {events:?}");
            };
            assert_eq!(tool_call.diffs[0].path, "src/foo.rs");
            assert_eq!(tool_call.diffs[0].new_text.as_deref(), Some("new"));

            let fields = ToolCallUpdateFields::new()
                .status(ToolCallStatus::Completed)
                .content(vec![diff()]);
            let events = codex(tool_update("tc-edit-1", fields));
            assert!(events.iter().any(|e| matches!(
                e,
                Event::ToolCallUpdated { diffs: Some(d), .. } if d.len() == 1 && d[0].path == "src/foo.rs"
            )));

            // Text-only frames must not wipe earlier diffs.
            let events = codex(tool_update("tc-edit-1", completed("done")));
            assert!(!events
                .iter()
                .any(|e| matches!(e, Event::ToolCallUpdated { diffs: Some(_), .. })));
        }
    }

    #[test]
    fn wake_and_monitor_tools_emit_from_updates() {
        let update = |title: &str, raw: Option<serde_json::Value>| {
            let mut fields = ToolCallUpdateFields::new().title(title.to_string());
            if let Some(raw) = raw {
                fields = fields.raw_input(raw);
            }
            claude(tool_update("toolu_test", fields))
        };
        // #1091: the args arrive on the update, not the initial frame.
        let events = update(
            "ScheduleWakeup",
            Some(serde_json::json!({
                "delaySeconds": 600,
                "prompt": "Wake-up fired. Confirm.",
                "reason": "Test 10-minute wake-up card countdown",
            })),
        );
        let Some(Event::WakeupScheduled {
            at,
            reason,
            tool_call_id,
        }) = events
            .iter()
            .find(|e| matches!(e, Event::WakeupScheduled { .. }))
        else {
            panic!("expected WakeupScheduled, got {events:?}");
        };
        assert_eq!(tool_call_id.as_deref(), Some("toolu_test"));
        assert!((590..=610).contains(&(*at - crate::time::Timestamp::now()).whole_seconds()));
        assert_eq!(
            reason.as_deref(),
            Some("Test 10-minute wake-up card countdown")
        );
        assert!(!update("ScheduleWakeup", None)
            .iter()
            .any(|e| matches!(e, Event::WakeupScheduled { .. })));

        let events = update(
            "Monitor",
            Some(serde_json::json!({
                "command": "until cargo clippy; do sleep 5; done",
                "description": "clippy passes",
                "timeout_ms": 600_000,
            })),
        );
        assert!(events.iter().any(|e| matches!(
            e,
            Event::MonitorArmed { description, timeout_ms: Some(600_000), tool_call_id }
                if description.as_deref() == Some("clippy passes")
                    && tool_call_id.as_deref() == Some("toolu_test")
        )));
        assert!(!update("Monitor", Some(serde_json::json!({})))
            .iter()
            .any(|e| matches!(e, Event::MonitorArmed { .. })));
    }

    /// Claude Code 2.1.351 sends both results as metadata alone.
    #[test]
    fn a_stopped_monitor_no_longer_holds_the_worker() {
        let arm = |call: &'static str| {
            let fields = ToolCallUpdateFields::new().title("Monitor").raw_input(
                serde_json::json!({"command": "tail -f log", "description": "log", "persistent": true}),
            );
            ToolCallUpdate::new(call, fields)
        };
        let answered = |call: &'static str, tool: &str, response: serde_json::Value, complete| {
            let fields = if complete {
                completed("done")
            } else {
                ToolCallUpdateFields::new()
            };
            let mut update = ToolCallUpdate::new(call, fields);
            update.meta = serde_json::json!({
                "claudeCode": {"toolName": tool, "toolResponse": response}
            })
            .as_object()
            .cloned();
            update
        };
        let started = |call, task: &str, complete| {
            let result =
                serde_json::json!({"taskId": task, "timeoutMs": 300_000, "persistent": true});
            answered(call, "Monitor", result, complete)
        };
        let stopped = |call, task: &str, complete| {
            let result = serde_json::json!({
                "message": format!("Successfully stopped task: {task} (tail -f log)"),
                "task_id": task,
                "task_type": "local_bash",
            });
            answered(call, "TaskStop", result, complete)
        };
        let mut wrong = Vec::new();
        for (start_completes, stop_completes) in
            [(false, false), (true, false), (false, true), (true, true)]
        {
            let tmp = tempfile::tempdir().unwrap();
            let store = crate::acp::event_store::EventStore::open(
                &tmp.path().join("acp.db"),
                1000,
                Default::default(),
            )
            .unwrap();
            let mut seq = 0;
            let mut waits_after = |updates: Vec<ToolCallUpdate>| {
                for update in updates {
                    for event in claude(SessionUpdate::ToolCallUpdate(update)) {
                        seq += 1;
                        store
                            .record(
                                "s",
                                seq,
                                &event,
                                &crate::acp::event_sender::EventMetadata::history(),
                            )
                            .unwrap();
                    }
                }
                store.awaits_background_wake("s", 0)
            };
            let got = [
                waits_after(vec![
                    arm("call-a"),
                    arm("call-b"),
                    started("call-a", "task-a", start_completes),
                    started("call-b", "task-b", start_completes),
                ]),
                waits_after(vec![stopped("call-c", "task-a", stop_completes)]),
                waits_after(vec![stopped("call-d", "task-b", stop_completes)]),
            ];
            if got != [Some(true), Some(true), Some(false)] {
                wrong.push((start_completes, stop_completes, got));
            }
        }
        assert!(
            wrong.is_empty(),
            "(start completes, stop completes, waits after start, stop a, stop b): {wrong:?}"
        );
    }

    #[test]
    fn restored_title_arms_monitor_without_retitling_the_update() {
        let fields = ToolCallUpdateFields::new()
            .raw_input(serde_json::json!({"command": "sleep 9", "description": "wait"}));
        let failed = tool_update("tc-1", fields.clone().status(ToolCallStatus::Failed));
        assert!(restored_wake_tool_event(
            &agent_profiles::CLAUDE,
            Handled::default(),
            &failed,
            "Monitor"
        )
        .is_none());
        let update = tool_update("tc-1", fields);
        assert!(matches!(
            restored_wake_tool_event(&agent_profiles::CLAUDE, Handled::default(), &update, "Monitor"),
            Some(Event::MonitorArmed { description, .. }) if description.as_deref() == Some("wait")
        ));
        assert!(restored_wake_tool_event(
            &agent_profiles::CODEX,
            Handled::default(),
            &update,
            "Monitor"
        )
        .is_none());
        assert!(claude(update)
            .iter()
            .all(|e| matches!(e, Event::ToolCallUpdated { title: None, .. })));
    }

    #[test]
    fn background_bash_launch_arms_monitor_badge_for_wake_profiles_only() {
        let launch = || {
            let mut update = ToolCallUpdate::new("tc-1", ToolCallUpdateFields::new());
            let mut meta = serde_json::Map::new();
            meta.insert(
                "claudeCode".to_string(),
                serde_json::json!({
                    "toolName": "Bash",
                    "toolResponse": {"stdout": "", "backgroundTaskId": "byiee4aex"},
                }),
            );
            update.meta = Some(meta);
            SessionUpdate::ToolCallUpdate(update)
        };
        let armed = |events: &[Event]| {
            events.iter().any(|e| {
                matches!(
                    e,
                    Event::MonitorArmed {
                        description: None,
                        timeout_ms: Some(0),
                        ..
                    }
                )
            })
        };
        let started = |events: &[Event]| {
            events.iter().any(|e| {
                matches!(e, Event::BackgroundTaskStarted { task_id, tool_call_id, .. }
                    if task_id == "byiee4aex" && tool_call_id.as_deref() == Some("tc-1"))
            })
        };
        let claude_events = claude(launch());
        assert!(armed(&claude_events));
        assert!(started(&claude_events));
        assert!(matches!(
            claude_events.last(),
            Some(Event::RawAgentUpdate { .. })
        ));
        let codex = map_update_to_events(
            launch(),
            &agent_profiles::CODEX,
            Handled::default(),
            &no_headers(),
        );
        assert!(!armed(&codex));
        assert!(!started(&codex));
        assert_eq!(kinds(&codex), ["raw_agent_update"]);
    }

    use serde_json::json;

    fn open_lifecycle(aoe: serde_json::Value, task_open: bool, run_open: bool) -> Lifecycle {
        let meta = json!({ "aoe": aoe }).as_object().cloned().unwrap();
        Lifecycle {
            envelope: aoe_meta::Envelope::from_meta(&meta).unwrap().unwrap(),
            task_open,
            run_open,
            tool_call_id: None,
        }
    }

    fn started_presentation(
        tc: AcpToolCall,
        profile: &'static agent_profiles::AgentProfile,
    ) -> Option<crate::acp::state::ToolPresentation> {
        let presentations = &profile.execution.tool_presentations;
        match map_update_to_events(
            SessionUpdate::ToolCall(tc),
            profile,
            Handled::default(),
            presentations,
        )
        .first()
        {
            Some(Event::ToolCallStarted { tool_call }) => tool_call.tool_presentation.clone(),
            other => panic!("expected a tool start, got {other:?}"),
        }
    }

    #[test]
    fn agent_message_image_keeps_its_bytes_up_to_the_cap() {
        use super::super::tool_output::MAX_INLINE_MEDIA_B64;
        for (len, kept) in [
            (MAX_INLINE_MEDIA_B64, true),
            (MAX_INLINE_MEDIA_B64 + 1, false),
        ] {
            let sent = "A".repeat(len);
            let update = serde_json::from_value(json!({
                "sessionUpdate": "agent_message_chunk",
                "messageId": "m-1",
                "content": {"type": "image", "mimeType": "image/png",
                    "data": sent, "uri": "https://example.com/a.png"},
            }))
            .unwrap();
            let events = map_update_to_events(
                update,
                &agent_profiles::DEFAULT,
                Handled::default(),
                &no_headers(),
            );
            let [Event::AgentMessageImage {
                mime_type,
                data,
                uri,
                message_id,
            }] = events.as_slice()
            else {
                panic!("expected one image, got {} events", events.len());
            };
            assert_eq!(mime_type, "image/png");
            // Not `assert_eq!`, which would print megabytes.
            assert!(*data == kept.then_some(sent), "{len} characters");
            assert_eq!(uri.as_deref(), Some("https://example.com/a.png"));
            assert_eq!(message_id.as_deref(), Some("m-1"));
        }
    }

    #[test]
    fn envelope_tool_presentation_reaches_the_tool_call() {
        let mut tc = AcpToolCall::new("tc-1", "Deploy");
        tc.meta = json!({"aoe": {"v": 4, "key": "k", "tool_presentation": {
            "icon": "rocket", "label": "deploy", "primary": "prod", "chips": ["fast"]}}})
        .as_object()
        .cloned();
        let got = started_presentation(tc, &agent_profiles::DEFAULT).expect("carried");
        assert_eq!(
            (got.icon, got.label, got.primary, got.chips),
            (
                Some("rocket".into()),
                Some("deploy".into()),
                Some("prod".into()),
                vec!["fast".to_string()]
            )
        );
    }

    #[test]
    fn profile_header_fills_in_but_never_replaces_the_envelope() {
        use crate::acp::state::ToolPresentation;
        let mut wakeup = AcpToolCall::new("tc-1", "ScheduleWakeup");
        wakeup.raw_input = Some(json!({"delaySeconds": 60, "reason": "wait for CI"}));
        let synthesized =
            started_presentation(wakeup.clone(), &agent_profiles::CLAUDE).expect("declared");
        assert_eq!(
            (
                synthesized.icon.as_deref(),
                synthesized.primary.as_deref(),
                synthesized.synthesized
            ),
            (Some("clock"), Some("in 1m: wait for CI"), true)
        );
        assert!(started_presentation(wakeup.clone(), &agent_profiles::CODEX).is_none());
        wakeup.meta = json!({"aoe": {"v": 4, "key": "k", "tool_presentation": {"label": "own"}}})
            .as_object()
            .cloned();
        let own = started_presentation(wakeup, &agent_profiles::CLAUDE);
        assert_eq!(own.as_ref().and_then(|p| p.label.as_deref()), Some("own"));
        // A repeat frame or a late update carries only the synthesized header.
        assert_eq!(
            ToolPresentation::merged(Some(&synthesized), own.as_ref()),
            own
        );
        // An untitled update that brings the input is named through the cache.
        let cache = crate::acp::acp_client::tool_context::ToolContextCache::default();
        let start = SessionUpdate::ToolCall(AcpToolCall::new("tc-2", "CronDelete"));
        let claude = &agent_profiles::CLAUDE.execution.tool_presentations;
        assert!(restore_presentation(&cache, claude, &start).is_none());
        let late = tool_update(
            "tc-2",
            ToolCallUpdateFields::new().raw_input(json!({"id": "x"})),
        );
        let header = restore_presentation(&cache, claude, &late).unwrap();
        assert_eq!(header.primary.as_deref(), Some("x"));
        // A title-only match renders a fallback until the arguments arrive.
        let start = SessionUpdate::ToolCall(AcpToolCall::new("tc-4", "tool call"));
        assert!(restore_presentation(&cache, claude, &start).is_none());
        let titled = tool_update("tc-4", ToolCallUpdateFields::new().title("CronDelete"));
        let header = restore_presentation(&cache, claude, &titled).unwrap();
        assert_eq!(header.primary.as_deref(), Some("deleted"));
        let late = tool_update(
            "tc-4",
            ToolCallUpdateFields::new().raw_input(json!({"id": "y"})),
        );
        let header = restore_presentation(&cache, claude, &late).unwrap();
        assert_eq!(header.primary.as_deref(), Some("y"));
        // A worker record from before headers were pinned pins an empty table: the profile's applies.
        let state = crate::acp::acp_client::SessionState::default();
        state.pin_presentations(Some(&agent_profiles::Execution::default()));
        assert!(state.tool_presentations.get().is_none());
    }

    #[test]
    fn a_title_only_pin_does_not_restore_a_native_name_as_a_title() {
        let cache = crate::acp::acp_client::tool_context::ToolContextCache::default();
        let pin: agent_profiles::Execution = serde_json::from_value(json!({
            "tool_presentations": {"Publish": {"label": "publish"}}
        }))
        .unwrap();
        let mut start = AcpToolCall::new("legacy", "Push to prod");
        start.name = Some("Publish".into());
        let start = SessionUpdate::ToolCall(start);
        assert!(restore_presentation(&cache, &pin.tool_presentations, &start).is_none());
        let input = ToolCallUpdateFields::new().raw_input(json!({"target": "prod"}));
        let late = tool_update("legacy", input);
        assert!(restore_presentation(&cache, &pin.tool_presentations, &late).is_none());
    }

    #[test]
    fn tool_name_is_carried_and_finds_a_declared_header() {
        let cache = crate::acp::acp_client::tool_context::ToolContextCache::default();
        let table = &agent_profiles::CLAUDE.execution.tool_presentations;
        let mut model = crate::acp::transcript::TranscriptModel::new();
        let mut start = AcpToolCall::new("tc-5", "Remove a schedule");
        start.name = Some("Cron\u{7}Delete".into());
        let input = ToolCallUpdateFields::new().raw_input(json!({"id": "nightly"}));
        let updates = [SessionUpdate::ToolCall(start), tool_update("tc-5", input)];
        for (seq, update) in (1..).zip(updates) {
            let restored = restore_presentation(&cache, table, &update);
            let mut events =
                map_update_to_events(update, &agent_profiles::CLAUDE, Handled::default(), table);
            apply_restored_presentation(&mut events, restored);
            model.apply_event(seq, &events[0]);
        }
        let tool = model.rows().iter().find_map(|r| r.tool.as_ref()).unwrap();
        assert_eq!(tool.tool_name.as_deref(), Some("CronDelete"));
        let header = tool.tool_presentation.as_ref().expect("header");
        assert_eq!(header.primary.as_deref(), Some("nightly"));
    }

    #[test]
    fn late_exact_title_replaces_name_based_header_but_not_authored_header() {
        use crate::acp::aoe_meta::ToolRole;

        let table: agent_profiles::ToolPresentations = serde_json::from_value(json!({
            "match_tool_names": true,
            "tool_presentations": {
                "Track": {"role": "workflow", "label": "Tracking", "omit_args": ["id"]},
                "Task list": {"role": "todo_list", "label": "Tasks",
                              "primary_args": ["description"], "omit_args": ["description"]}
            }
        }))
        .unwrap();
        for authored in [false, true] {
            let cache = crate::acp::acp_client::tool_context::ToolContextCache::default();
            let mut model = crate::acp::transcript::TranscriptModel::new();
            let mut start = AcpToolCall::new("track", "Starting");
            start.name = Some("Track".into());
            start.raw_input = Some(json!({"id":"x", "description":"CI"}));
            if authored {
                start.meta = json!({"aoe":{"v":4,"key":"k","tool_presentation":{"label":"Own"}}})
                    .as_object()
                    .cloned();
            }
            let late = tool_update("track", ToolCallUpdateFields::new().title("Task list"));
            for (seq, update) in (1..).zip([SessionUpdate::ToolCall(start), late]) {
                let mut input = capture_tool_context_input(&update);
                let restored = restore_presentation(&cache, &table, &update);
                let mut events = map_update_to_events(
                    update,
                    &agent_profiles::CLAUDE,
                    Handled::default(),
                    &table,
                );
                apply_restored_presentation(&mut events, restored);
                for event in &mut events {
                    if let Event::ToolCallUpdated {
                        args_preview,
                        tool_name,
                        ..
                    } = event
                    {
                        assert!(args_preview.is_none() && tool_name.is_none());
                    }
                    update_tool_context_cache(&cache, event, &mut input);
                    model.apply_event(seq, event);
                }
                let tool = model.rows().iter().find_map(|r| r.tool.as_ref()).unwrap();
                assert_eq!(tool.tool_name.as_deref(), Some("Track"));
                let header = tool.tool_presentation.as_ref().unwrap();
                if authored {
                    assert_eq!(header.label.as_deref(), Some("Own"));
                    assert!(!header.synthesized);
                } else if seq == 1 {
                    assert_eq!(header.role, Some(ToolRole::Workflow));
                } else {
                    assert_eq!(header.role, Some(ToolRole::TodoList));
                    assert_eq!(header.label.as_deref(), Some("Tasks"));
                    assert_eq!(header.primary.as_deref(), Some("CI"));
                    assert_eq!(header.omit_args, ["description"]);
                }
            }
        }
    }

    #[test]
    fn first_eligible_name_uses_cached_input_without_replaying_it() {
        let legacy: agent_profiles::Execution = serde_json::from_value(json!({
            "tool_presentations": {"Monitor": {"label": "legacy"}}
        }))
        .unwrap();
        let current = &agent_profiles::CLAUDE.execution.tool_presentations;
        for (table, name, title, preview, expected) in [
            (current, "Monitor", None, None, Some("monitor")),
            (current, "Monitor", None, Some("{}"), Some("monitor")),
            (
                current,
                "Monitor",
                Some("Watching"),
                Some("{}"),
                Some("monitor"),
            ),
            (
                current,
                "Monitor",
                Some("CronList"),
                Some("{}"),
                Some("cron schedules"),
            ),
            (current, "Monitor", None, Some("{}"), Some("Own")),
            (&legacy.tool_presentations, "Monitor", None, None, None),
            (current, "CronList", None, None, Some("cron schedules")),
            (
                current,
                "CronDelete",
                None,
                None,
                Some("cron schedule deleted"),
            ),
            (
                current,
                "CronDelete",
                Some("CronList"),
                None,
                Some("cron schedules"),
            ),
            (current, "CronDelete", None, None, Some("Own")),
        ] {
            let cache = crate::acp::acp_client::tool_context::ToolContextCache::default();
            let mut start = AcpToolCall::new("watch", "Starting");
            start.raw_input = match name {
                "Monitor" => Some(json!({"description":"CI", "persistent":true})),
                "CronList" => Some(json!({})),
                _ => None,
            };
            if expected == Some("Own") {
                start.meta = json!({"aoe":{"v":4,"key":"k","tool_presentation":{"label":"Own"}}})
                    .as_object()
                    .cloned();
            }
            let mut fields = ToolCallUpdateFields::new();
            fields.name = Some(name.into());
            fields.title = title.map(Into::into);
            fields.raw_input = preview.map(|_| json!({}));
            let late = tool_update("watch", fields);
            let mut model = crate::acp::transcript::TranscriptModel::new();
            for (seq, update) in (1..).zip([SessionUpdate::ToolCall(start), late]) {
                if seq == 2 && name == "CronDelete" {
                    let mut context = cache.lock().unwrap();
                    context.record_permission_input("watch", &json!({"id":"nightly"}));
                    assert!(context.get("watch").is_none());
                }
                let mut input = capture_tool_context_input(&update);
                let restored = restore_presentation(&cache, table, &update);
                let mut events = map_update_to_events(
                    update,
                    &agent_profiles::CLAUDE,
                    Handled::default(),
                    table,
                );
                apply_restored_presentation(&mut events, restored);
                for event in &mut events {
                    if let Event::ToolCallUpdated { args_preview, .. } = event {
                        assert_eq!(args_preview.as_deref(), preview);
                    }
                    update_tool_context_cache(&cache, event, &mut input);
                    model.apply_event(seq, event);
                }
            }
            let tool = model.rows().iter().find_map(|r| r.tool.as_ref()).unwrap();
            assert_eq!(tool.tool_name.as_deref(), Some(name));
            let header = tool.tool_presentation.as_ref();
            assert_eq!(header.and_then(|h| h.label.as_deref()), expected, "{name}");
            match expected {
                Some("monitor") => {
                    let header = header.unwrap();
                    assert_eq!(header.primary.as_deref(), Some("CI"));
                    assert_eq!(header.chips, ["persistent"]);
                }
                Some("cron schedules") => {
                    assert_eq!(
                        header.unwrap().primary.as_deref(),
                        Some("list active schedules")
                    );
                }
                Some("cron schedule deleted") => {
                    assert_eq!(header.unwrap().primary.as_deref(), Some("nightly"));
                }
                _ => {}
            }
        }
    }

    #[test]
    fn status_only_update_keeps_the_restored_header_primary() {
        let cache = crate::acp::acp_client::tool_context::ToolContextCache::default();
        let table = &agent_profiles::CLAUDE.execution.tool_presentations;
        let mut model = crate::acp::transcript::TranscriptModel::new();
        let updates = [
            SessionUpdate::ToolCall(AcpToolCall::new("tc-3", "CronDelete")),
            tool_update(
                "tc-3",
                ToolCallUpdateFields::new().raw_input(json!({"id": "x"})),
            ),
            tool_update(
                "tc-3",
                ToolCallUpdateFields::new().status(ToolCallStatus::InProgress),
            ),
        ];
        let mut seq = 0;
        for update in updates {
            let restored = restore_presentation(&cache, table, &update);
            let mut events =
                map_update_to_events(update, &agent_profiles::CLAUDE, Handled::default(), table);
            apply_restored_presentation(&mut events, restored);
            for event in &events {
                seq += 1;
                model.apply_event(seq, event);
            }
        }
        let tool = model.rows().iter().find_map(|r| r.tool.as_ref()).unwrap();
        let header = tool.tool_presentation.as_ref().expect("header");
        assert_eq!(header.primary.as_deref(), Some("x"));
    }

    fn envelope(aoe: serde_json::Value) -> Lifecycle {
        open_lifecycle(aoe, false, false)
    }

    #[test]
    fn lifecycle_primitives_map_to_events() {
        let events = lifecycle_events(&envelope(json!({
            "v": 4, "key": "k",
            "background_task": {"id": "b", "state": "started", "ttl_ms": 5},
            "workflow_run": {"id": "w", "state": "started", "ttl_ms": 5,
                             "progress": {"label": "step", "completed": 1, "total": 3}},
            "wakeup": {"at": "2026-01-01T00:00:00Z", "reason": "check"},
            "monitor": {"description": "ci"},
        })));
        assert!(matches!(
            &events[0],
            Event::BackgroundTaskStarted { task_id, tool_call_id: None, description: None, workflow: None, .. }
                if task_id == "b"
        ));
        assert!(matches!(&events[1], Event::WorkflowRunStarted { run_id, .. } if run_id == "w"));
        assert!(matches!(
            &events[2],
            Event::WorkflowRunProgress { run_id, progress }
                if run_id == "w" && progress.completed == Some(1) && progress.total == Some(3)
        ));
        assert!(matches!(
            &events[3],
            Event::WakeupScheduled { reason, .. } if reason.as_deref() == Some("check")
        ));
        assert!(matches!(
            &events[4],
            Event::MonitorArmed { description, timeout_ms: None, tool_call_id: None }
                if description.as_deref() == Some("ci")
        ));
        assert_eq!(events.len(), 5);

        let ended = lifecycle_events(&envelope(json!({
            "v": 4, "key": "k",
            "background_task": {"id": "b", "state": "ended", "status": "failed", "exit_code": 2},
            "workflow_run": {"id": "w", "state": "ended"},
        })));
        assert!(matches!(
            &ended[0],
            Event::BackgroundTaskFinished { task_id, status: Some(crate::acp::state::BackgroundTaskStatus::Failed), exit_code: Some(2), .. }
                if task_id == "b"
        ));
        assert!(matches!(&ended[1], Event::WorkflowRunFinished { run_id } if run_id == "w"));
        let ended = lifecycle_events(&envelope(json!({
            "v": 4, "key": "k", "background_task": {"id": "b", "state": "ended"},
        })));
        assert!(matches!(
            &ended[0],
            Event::BackgroundTaskFinished {
                status: Some(BackgroundTaskStatus::Completed),
                ..
            }
        ));
        assert!(lifecycle_events(&envelope(json!({"v": 4, "key": "k"}))).is_empty());
    }
}
