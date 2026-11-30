//! Agent-agnostic "summary of the conversation so far" for structured-view (ACP) sessions.

use crate::acp::state::Event;
use crate::session::smart_rename::{strip_ansi, truncate_bytes, OneshotAgent, SkipReason};

/// Only one summary one-shot runs at a time process-wide.
pub const MAX_CONCURRENT: usize = 1;

/// Hard cap on the transcript text handed to the one-shot.
// ponytail: argv transport with a 48 KiB cap; switch to piping the prompt via
// stdin only if a future change needs a materially larger single call.
pub(crate) const MAX_INPUT_BYTES: usize = 48_000;

/// Per-tool-call cap so a single noisy `args_preview` (a pasted file, a long
/// shell line) cannot dominate the summary input.
const MAX_TOOL_ARG_BYTES: usize = 200;

/// Cap on the previous summary fed back in for the incremental pass.
const MAX_PREV_SUMMARY_BYTES: usize = 4_000;

/// Cap a generated summary at this many characters (truncated, not dropped).
const MAX_SUMMARY_CHARS: usize = 4_000;

/// Automatic trigger: summarize once the new-events delta since the last
/// summary reaches this many bytes.
const MIN_DELTA_BYTES: usize = 8_000;

/// Automatic trigger fallback: summarize after this many completed user turns since the last
/// summary even if the byte delta is small (long, low-output conversations still deserve a recap).
const MIN_DELTA_TURNS: usize = 8;

// Summary eligibility reuses smart-rename's `SkipReason` (imported above) minus the rename-only
// `NameNotDefault` / `Disabled` gates: a summary does not care about the title, and the on-demand
// path runs even when the automatic setting is off.

/// Resolve the agent for the summary one-shot and gate it, mirroring
/// `smart_rename::check_eligible_resolved` but without the title / enabled gates.
pub(crate) fn resolve_summary_agent(
    structured: bool,
    session_tool: &str,
    summary_setting: &str,
    sandboxed: bool,
    session_command: &str,
    config: &crate::session::config::SessionConfig,
) -> Result<OneshotAgent, SkipReason> {
    if !structured {
        return Err(SkipReason::NotStructured);
    }
    if sandboxed {
        return Err(SkipReason::Sandboxed);
    }
    crate::session::smart_rename::check_eligible_with_declarations(
        true,
        true,
        true,
        "",
        session_tool,
        summary_setting,
        false,
        session_command,
        config,
    )
}

/// The last `ConversationSummary` in an event list: its text and the seq it
/// covered. `(None, 0)` when the session has never been summarized.
pub fn last_summary<'a>(
    events: impl DoubleEndedIterator<Item = (u64, &'a Event)>,
) -> (Option<String>, u64) {
    events
        .rev()
        .find_map(|(_, e)| match e {
            Event::ConversationSummary {
                text,
                summarized_until_seq,
            } => Some((Some(text.clone()), *summarized_until_seq)),
            _ => None,
        })
        .unwrap_or((None, 0))
}

/// Reconstruct the transcript for events with seq greater than `since_seq` into a compact,
/// agent-readable form, keeping the last `MAX_INPUT_BYTES`.
pub fn extract_transcript_delta<'a>(
    events: impl IntoIterator<Item = (u64, &'a Event)>,
    since_seq: u64,
) -> (String, u64, usize) {
    let (mut out, snapshot_seq, new_turns) = render_transcript_delta(events, since_seq);
    if out.len() > MAX_INPUT_BYTES {
        // Keep the tail on a char boundary and flag the drop honestly.
        let start = out.len() - MAX_INPUT_BYTES;
        let mut boundary = start;
        while boundary < out.len() && !out.is_char_boundary(boundary) {
            boundary += 1;
        }
        out = format!(
            "[... earlier turns in this segment truncated ...]\n{}",
            &out[boundary..]
        );
    }
    (out, snapshot_seq, new_turns)
}

/// [`extract_transcript_delta`] without the size cap.
pub(crate) fn render_transcript_delta<'a>(
    events: impl IntoIterator<Item = (u64, &'a Event)>,
    since_seq: u64,
) -> (String, u64, usize) {
    let mut out = String::new();
    let mut snapshot_seq = since_seq;
    let mut new_turns = 0usize;
    let mut agent_open = false;

    for (seq, event) in events {
        if seq <= since_seq {
            continue;
        }
        snapshot_seq = seq;
        match event {
            // A rate-limit resume continuation replays a prompt already
            // captured earlier in this same event log (#4041); counting or
            // re-rendering it here would double the turn and duplicate the
            // `[User]` block for what is really one interrupted turn.
            Event::UserPromptSent {
                text,
                synthesized: false,
                origin_plugin,
                origin_session,
                ..
            } => {
                agent_open = false;
                new_turns += 1;
                match (origin_plugin, origin_session) {
                    (Some(plugin), _) => out.push_str(&format!("\n[Plugin {plugin}]\n")),
                    (None, Some(session)) => {
                        let short: String = session.chars().take(8).collect();
                        out.push_str(&format!("\n[Session {short}]\n"));
                    }
                    (None, None) => out.push_str("\n[User]\n"),
                }
                out.push_str(text.trim());
                out.push('\n');
            }
            Event::UserPromptSent {
                synthesized: true, ..
            } => {}
            Event::AgentMessageChunk { text, .. } => {
                // Coalesce a run of chunks under one [Assistant] header.
                if !agent_open {
                    out.push_str("\n[Assistant]\n");
                    agent_open = true;
                }
                out.push_str(text);
            }
            Event::ToolCallStarted { tool_call } => {
                agent_open = false;
                let args = truncate_bytes(tool_call.args_preview.trim(), MAX_TOOL_ARG_BYTES);
                out.push_str(&format!("\n[Tool: {}] {}\n", tool_call.name, args));
            }
            // Everything else (thinking, tool output/results, usage, lifecycle,
            // prior summaries) is intentionally excluded from the summary input.
            _ => {}
        }
    }

    (out, snapshot_seq, new_turns)
}

/// Instruction for the summary one-shot.
const INSTRUCTION: &str = "You are summarizing an ongoing coding-agent session for a human who wants \
to see, at a glance, what has happened so far. Write a concise summary in a few short bullet points: \
what the user asked for, what the agent has done, the current state, and any open thread. \
Output only the summary: no preamble, no headings, no code fences.";

/// Build the one-shot prompt: instruction, the previous summary (if any) as the
/// base to update, then the new-events delta.
pub fn build_summary_prompt(previous: Option<&str>, delta: &str) -> String {
    let mut prompt = String::from(INSTRUCTION);
    if let Some(prev) = previous {
        let prev = truncate_bytes(prev.trim(), MAX_PREV_SUMMARY_BYTES);
        prompt.push_str("\n\nSummary so far (update it with the new activity below; do not repeat unchanged points verbatim):\n");
        prompt.push_str(prev);
    }
    prompt.push_str("\n\nNew activity:\n");
    prompt.push_str(delta.trim());
    prompt
}

/// Turn raw agent stdout into a clean summary, or `None` when the agent produced nothing usable.
pub fn sanitize_summary(raw: &str) -> Option<String> {
    let cleaned = strip_ansi(raw);
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lc = trimmed.to_lowercase();
    if lc == "none"
        || lc.starts_with("i cannot")
        || lc.starts_with("i can't")
        || lc.starts_with("i'm unable")
        || lc.starts_with("i am unable")
        || lc.starts_with("sorry")
    {
        return None;
    }
    let capped = truncate_bytes(trimmed, MAX_SUMMARY_CHARS * 4); // chars <= bytes*4 headroom
    let capped: String = capped.chars().take(MAX_SUMMARY_CHARS).collect();
    Some(capped)
}

/// Should the automatic trigger fire for this delta?
pub fn delta_meets_threshold(delta_bytes: usize, new_turns: usize) -> bool {
    delta_bytes >= MIN_DELTA_BYTES || new_turns >= MIN_DELTA_TURNS
}

pub use serve::{should_trigger_summary, try_conversation_summary, SummaryTrigger};

mod serve {
    use super::*;
    use crate::server::AppState;
    use std::collections::HashSet;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    /// Longer than smart-rename's 60s: a summary reads the whole (capped)
    /// transcript and can run a bigger model turn.
    const SUMMARY_TIMEOUT: Duration = Duration::from_secs(150);

    /// What kicked off a summary attempt.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum SummaryTrigger {
        /// Fired by the ACP listener on a clean turn boundary; honours the
        /// `conversation_summary` setting and the delta threshold.
        Auto,
        /// Fired by the on-demand endpoint; ignores the setting and threshold
        /// (an explicit user request always runs if the session is eligible).
        Manual,
    }

    /// Cheap sync predicate for the ACP listener: a clean `prompt_complete` `Stopped` for a session
    /// with no in-flight summary.
    pub fn should_trigger_summary(
        event: &Event,
        session_id: &str,
        inflight: &HashSet<String>,
    ) -> bool {
        matches!(event, Event::Stopped { reason } if reason == "prompt_complete")
            && !inflight.contains(session_id)
    }

    /// Marks a session as having an in-flight summary so the auto trigger and a concurrent manual
    /// request cannot both run (and race on the last-summary seq).
    struct InflightGuard<'a> {
        set: &'a Mutex<HashSet<String>>,
        id: String,
    }

    impl<'a> InflightGuard<'a> {
        fn acquire(set: &'a Mutex<HashSet<String>>, id: &str) -> Option<Self> {
            let mut guard = set.lock().expect("summary_inflight poisoned");
            if !guard.insert(id.to_string()) {
                return None;
            }
            Some(Self {
                set,
                id: id.to_string(),
            })
        }
    }

    impl Drop for InflightGuard<'_> {
        fn drop(&mut self) {
            if let Ok(mut guard) = self.set.lock() {
                guard.remove(&self.id);
            }
        }
    }

    /// Best-effort conversation summary for a structured-view session.
    pub async fn try_conversation_summary(
        state: Arc<AppState>,
        session_id: String,
        trigger: SummaryTrigger,
    ) {
        let Some((profile, tool, command, project_path, config_path, sandboxed, structured)) = ({
            let instances = state.instances.read().await;
            instances.iter().find(|i| i.id == session_id).map(|i| {
                (
                    i.source_profile.clone(),
                    i.tool.clone(),
                    i.command.clone(),
                    i.project_path.clone(),
                    i.repo_config_path().to_path_buf(),
                    i.is_sandboxed(),
                    i.is_structured(),
                )
            })
        }) else {
            return;
        };

        let resolved = crate::session::config::repo_config::resolve_config_with_repo_or_warn(
            &profile,
            &config_path,
        );
        if trigger == SummaryTrigger::Auto && !resolved.session.conversation_summary {
            return;
        }
        let agent = match resolve_summary_agent(
            structured,
            &tool,
            &resolved.session.smart_rename_agent,
            sandboxed,
            &command,
            &resolved.session,
        ) {
            Ok(agent) => agent,
            Err(reason) => {
                tracing::debug!(target: "conversation_summary", session = %session_id, tool = %tool, reason = reason.as_str(), "skip");
                return;
            }
        };

        // One summary per session at a time. Held across the whole call so a
        // second turn completing mid-summary does not spawn a concurrent run.
        let Some(_guard) = InflightGuard::acquire(&state.summary_inflight, &session_id) else {
            return;
        };

        let events = match state.acp_event_store.replay_from(&session_id, 0) {
            Ok(events) => events,
            Err(error) => {
                tracing::error!(target: "conversation_summary", session = %session_id, %error, "cannot read retained transcript");
                return;
            }
        };
        let borrowed = || {
            events
                .iter()
                .map(|stored| (stored.seq, stored.event.as_ref()))
        };
        let (previous, last_seq) = last_summary(borrowed());
        let (delta, snapshot_seq, new_turns) = extract_transcript_delta(borrowed(), last_seq);
        if delta.trim().is_empty() {
            return;
        }
        if trigger == SummaryTrigger::Auto && !delta_meets_threshold(delta.len(), new_turns) {
            return;
        }

        let prompt = build_summary_prompt(previous.as_deref(), &delta);
        // A summary reads the whole transcript and can run a bigger model turn (see
        // SUMMARY_TIMEOUT), so it uses the CLI default model rather than the cheap alias
        // smart-rename titles pin.
        let Some(argv) = agent.argv(&prompt, None) else {
            return;
        };

        let raw = {
            let Ok(_permit) = state.summary_semaphore.acquire().await else {
                return;
            };
            crate::session::smart_rename::run_oneshot(
                &session_id,
                &profile,
                &argv,
                &project_path,
                SUMMARY_TIMEOUT,
            )
            .await
        };
        let Ok(raw) = raw else {
            return;
        };
        let Some(text) = sanitize_summary(&raw) else {
            tracing::debug!(target: "conversation_summary", session = %session_id, "skip: agent output not a usable summary");
            return;
        };

        tracing::info!(target: "conversation_summary", session = %session_id, until = snapshot_seq, "published conversation summary");
        state
            .acp_supervisor
            .publish_conversation_summary(&session_id, text, snapshot_seq);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::state::{Event, ToolCall};
    use crate::time::Timestamp;

    fn user(text: &str) -> Event {
        Event::UserPromptSent {
            merged_prompt_ids: Vec::new(),
            prompt_id: None,
            text: text.into(),
            attachments: vec![],
            synthesized: false,
            origin_plugin: None,
            origin_session: None,
            origin: crate::daemon::PromptOrigin::Unknown,
        }
    }
    fn synthesized_user(text: &str) -> Event {
        Event::UserPromptSent {
            merged_prompt_ids: Vec::new(),
            prompt_id: None,
            text: text.into(),
            attachments: vec![],
            synthesized: true,
            origin_plugin: None,
            origin_session: None,
            origin: crate::daemon::PromptOrigin::Unknown,
        }
    }
    fn agent(text: &str) -> Event {
        Event::AgentMessageChunk {
            text: text.into(),
            message_id: None,
        }
    }
    fn tool(name: &str, args: &str) -> Event {
        Event::ToolCallStarted {
            tool_call: ToolCall {
                prompt: None,
                id: "t1".into(),
                name: name.into(),
                kind: "execute".into(),
                args_preview: args.into(),
                started_at: Timestamp::now(),
                parent_tool_call_id: None,
                memory_recall: None,
                diffs: vec![],
            },
        }
    }

    #[test]
    fn extract_coalesces_agent_text_and_honours_since_seq() {
        let events = [
            (1, user("fix the login bug")),
            (2, agent("Looking ")),
            (3, agent("at auth.rs")),
            (4, user("second")),
        ];
        let (text, snap, turns) =
            extract_transcript_delta(events[..3].iter().map(|(seq, event)| (*seq, event)), 0);
        assert!(text.contains("[User]\nfix the login bug"));
        assert_eq!(text.matches("[Assistant]").count(), 1);
        assert!(text.contains("Looking at auth.rs"));
        assert_eq!((snap, turns), (3, 1));

        let (text, snap, turns) =
            extract_transcript_delta(events.iter().map(|(seq, event)| (*seq, event)), 3);
        assert!(!text.contains("login") && text.contains("second"));
        assert_eq!((snap, turns), (4, 1));
    }

    #[test]
    fn extract_labels_a_plugin_message_with_its_sender_not_as_the_user() {
        let plugin = Event::UserPromptSent {
            merged_prompt_ids: Vec::new(),
            prompt_id: None,
            text: "PR #7 was merged".into(),
            attachments: vec![],
            synthesized: false,
            origin_plugin: Some("cron".into()),
            origin_session: None,
            origin: crate::daemon::PromptOrigin::Unknown,
        };
        let events = [(1, user("typed")), (2, plugin)];
        let (text, _, turns) =
            extract_transcript_delta(events.iter().map(|(seq, event)| (*seq, event)), 0);
        assert!(text.contains("[Plugin cron]\nPR #7 was merged"), "{text}");
        assert_eq!(text.matches("[User]").count(), 1);
        assert_eq!(turns, 2);

        let session = Event::UserPromptSent {
            merged_prompt_ids: Vec::new(),
            prompt_id: None,
            text: "please review".into(),
            attachments: vec![],
            synthesized: false,
            origin_plugin: None,
            origin_session: Some("0123456789abcdef".into()),
            origin: crate::daemon::PromptOrigin::Unknown,
        };
        let (text, _, _) = extract_transcript_delta([(1, &session)], 0);
        assert!(text.contains("[Session 01234567]\nplease review"), "{text}");
        assert!(!text.contains("[User]"));
    }

    #[test]
    fn extract_skips_a_rate_limit_resend_so_it_neither_counts_nor_duplicates() {
        let events = [
            (1, user("keep working")),
            (2, agent("on it")),
            (3, synthesized_user("keep working")),
            (4, agent("done")),
        ];
        let (text, snap, turns) =
            extract_transcript_delta(events.iter().map(|(seq, event)| (*seq, event)), 0);
        assert_eq!(text.matches("[User]").count(), 1);
        assert_eq!(turns, 1);
        assert_eq!(snap, 4);
    }

    #[test]
    fn extract_reduces_tool_calls_to_intent_and_caps_args() {
        let big = "x".repeat(5000);
        let events = [(1, tool("Bash", &big))];
        let (text, _, _) =
            extract_transcript_delta(events.iter().map(|(seq, event)| (*seq, event)), 0);
        assert!(text.contains("[Tool: Bash]"));
        assert!(
            text.len() < 500,
            "tool args not capped: {} bytes",
            text.len()
        );
    }

    #[test]
    fn extract_truncates_oversized_delta_from_the_head() {
        let long = "y".repeat(MAX_INPUT_BYTES + 10_000);
        let events = [(1, user("start")), (2, agent(&long))];
        let (text, _, _) =
            extract_transcript_delta(events.iter().map(|(seq, event)| (*seq, event)), 0);
        assert!(text.len() <= MAX_INPUT_BYTES + 64);
        assert!(text.starts_with("[... earlier turns"));
    }

    #[test]
    fn last_summary_finds_the_most_recent() {
        let summary = |text: &str, until| Event::ConversationSummary {
            text: text.into(),
            summarized_until_seq: until,
        };
        let events = [
            (1, summary("old", 1)),
            (2, user("more")),
            (3, summary("new", 2)),
        ];
        assert_eq!(
            last_summary(events.iter().map(|(seq, event)| (*seq, event))),
            (Some("new".into()), 2)
        );
        assert_eq!(
            last_summary(events[1..2].iter().map(|(seq, event)| (*seq, event))),
            (None, 0)
        );
    }

    #[test]
    fn sanitize_rejects_empty_and_refusals() {
        assert!(sanitize_summary("   \n ").is_none());
        assert!(sanitize_summary("NONE").is_none());
        assert!(sanitize_summary("Sorry, I can't do that").is_none());
        assert_eq!(
            sanitize_summary("\u{1b}[32m- did the thing\u{1b}[0m").as_deref(),
            Some("- did the thing")
        );
    }

    #[test]
    fn resolve_summary_agent_gates() {
        let config = crate::session::config::SessionConfig::default();
        assert!(resolve_summary_agent(true, "claude", "", false, "", &config).is_ok());
        assert!(matches!(
            resolve_summary_agent(false, "claude", "", false, "", &config),
            Err(SkipReason::NotStructured)
        ));
        assert!(matches!(
            resolve_summary_agent(true, "claude", "", true, "", &config),
            Err(SkipReason::Sandboxed)
        ));
        assert!(matches!(
            resolve_summary_agent(true, "cursor", "", false, "", &config),
            Err(SkipReason::NoOneshot)
        ));
        assert!(resolve_summary_agent(true, "claude", "codex", false, "", &config).is_ok());
    }
}
