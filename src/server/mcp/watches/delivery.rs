//! The prompt a watch sends its watcher, and the queue merging that keeps it from flooding.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

use tokio::sync::Mutex;

use super::super::McpServer;
use super::logic::Fire;
use crate::server::session_service::{EditQueuedOutcome, SessionCaller};
use crate::server::state::AppState;

/// One sentence about one target of one watch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Line {
    pub watch_id: u64,
    pub target: String,
    pub text: String,
}

pub(super) fn fire_line(watch_id: u64, title: &str, fire: &Fire) -> Line {
    let was = match (fire.prev, fire.catch_up) {
        (Some(prev), false) => format!(" (was {})", prev.wire_str()),
        (Some(prev), true) => format!(
            " (was {}; noticed late, after a daemon restart or a missed update)",
            prev.wire_str()
        ),
        (None, _) => String::new(),
    };
    Line {
        watch_id,
        target: fire.target.clone(),
        text: format!(
            "[aoe watch {watch_id}] Session \"{title}\" ({}) is now {}{was}.",
            fire.target,
            fire.new.wire_str()
        ),
    }
}

/// A watch that ended for one target, with the reason (`was trashed`, `is no longer in reach`).
pub(super) fn ended_line(watch_id: u64, title: &str, target: &str, why: &str) -> Line {
    Line {
        watch_id,
        target: target.to_string(),
        text: format!(
            "[aoe watch {watch_id}] Session \"{title}\" ({target}) {why}; the watch on it ended."
        ),
    }
}

/// Puts `fresh` after `queued`, replacing a line for the same watch and target in place.
pub(super) fn merge_lines(queued: &mut Vec<Line>, fresh: Vec<Line>) {
    for line in fresh {
        match queued
            .iter_mut()
            .find(|l| l.watch_id == line.watch_id && l.target == line.target)
        {
            Some(existing) => *existing = line,
            None => queued.push(line),
        }
    }
}

pub(super) fn prompt_text(lines: &[Line]) -> String {
    lines
        .iter()
        .map(|l| l.text.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) trait Deliver: Send + Sync {
    /// Wakes `watcher` with `lines`, from the session of the first line's target.
    fn deliver(&self, watcher: &str, lines: Vec<Line>) -> impl Future<Output = ()> + Send;
}

struct Queued {
    prompt_id: String,
    lines: Vec<Line>,
}

pub(super) struct SubmitDeliver {
    state: Arc<AppState>,
    server: McpServer,
    queued: Mutex<HashMap<String, Queued>>,
}

impl SubmitDeliver {
    pub(super) fn new(state: Arc<AppState>) -> Self {
        Self {
            server: McpServer::new(state.clone()),
            state,
            queued: Mutex::new(HashMap::new()),
        }
    }
}

impl Deliver for SubmitDeliver {
    async fn deliver(&self, watcher: &str, lines: Vec<Line>) {
        let Some(first) = lines.first() else {
            return;
        };
        let from = SessionCaller::Session {
            session_id: first.target.clone(),
        };
        let mut queued = self.queued.lock().await;
        if let Some(waiting) = queued.get_mut(watcher) {
            let mut merged = waiting.lines.clone();
            merge_lines(&mut merged, lines.clone());
            let edited = self
                .state
                .session_service
                .edit_queued_prompt(watcher, waiting.prompt_id.clone(), prompt_text(&merged))
                .await;
            if matches!(edited, EditQueuedOutcome::Updated) {
                waiting.lines = merged;
                return;
            }
            queued.remove(watcher);
        }
        match self
            .server
            .send_to(watcher.to_string(), prompt_text(&lines), &from)
            .await
        {
            Ok(outcome) => {
                if let Some(prompt_id) = outcome.queued_id {
                    queued.insert(watcher.to_string(), Queued { prompt_id, lines });
                }
            }
            Err(_) => {
                tracing::warn!(target: "http.mcp", session = %watcher, "a watch prompt was refused");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::Status;

    fn fire(prev: Option<Status>, catch_up: bool) -> Fire {
        Fire {
            target: "abc".to_string(),
            new: Status::Idle,
            prev,
            catch_up,
        }
    }

    #[test]
    fn prompt_text_names_watch_session_status_and_previous_status() {
        let line = fire_line(7, "fix flaky test", &fire(Some(Status::Running), false));
        assert_eq!(
            line.text,
            "[aoe watch 7] Session \"fix flaky test\" (abc) is now Idle (was Running)."
        );
        let late = fire_line(7, "t", &fire(Some(Status::Running), true)).text;
        assert!(late.contains("(was Running; noticed late"), "{late}");
        let already = fire_line(7, "t", &fire(None, false)).text;
        assert_eq!(already, "[aoe watch 7] Session \"t\" (abc) is now Idle.");
        assert_eq!(
            ended_line(7, "t", "abc", "was trashed").text,
            "[aoe watch 7] Session \"t\" (abc) was trashed; the watch on it ended."
        );
    }

    #[test]
    fn merging_keeps_one_line_per_watch_and_target_with_the_latest_status() {
        let line = |watch, target: &str, text: &str| Line {
            watch_id: watch,
            target: target.to_string(),
            text: text.to_string(),
        };
        let mut queued = vec![line(1, "a", "old"), line(1, "b", "b")];
        merge_lines(
            &mut queued,
            vec![line(1, "a", "new"), line(2, "a", "other")],
        );
        assert_eq!(
            queued,
            vec![
                line(1, "a", "new"),
                line(1, "b", "b"),
                line(2, "a", "other")
            ]
        );
        assert_eq!(prompt_text(&queued), "new\nb\nother");
    }
}
