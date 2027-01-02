//! Runs `session::conversation_summary` for a Session of this Daemon and publishes the result.

use crate::acp::state::Event;
use crate::server::AppState;
use crate::session::conversation_summary::{
    build_summary_prompt, delta_meets_threshold, extract_transcript_delta, last_summary,
    resolve_summary_agent, sanitize_summary,
};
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
pub fn should_trigger_summary(event: &Event, session_id: &str, inflight: &HashSet<String>) -> bool {
    matches!(event, Event::Stopped { reason, .. } if reason == "prompt_complete")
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
            &argv.argv,
            Some(argv.subcommand),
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
