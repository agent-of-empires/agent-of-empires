//! What sessions asked their user for through `request_access`, `request_link`,
//! `request_adopt` and `find_session`, one pending request per session. The asking tool call waits on the entry
//! until the user answers. Held in memory: the Daemon restarting ends the request, and the
//! session asks again.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use aoe_daemon_client::{AccessRequestInfo, AccessRequestKind, McpAccess};

use crate::session::Status;
use tokio::sync::oneshot;

pub(crate) const MAX_REASON_CHARS: usize = 500;

/// A session an accepted `find_session` turned up.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
pub(crate) struct FoundSession {
    pub id: String,
    pub title: String,
}

/// How the user settled a request, as the waiting tool call reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AccessAnswer {
    /// Granted; `level` is the level an escalation was granted at, `found` what an accepted
    /// `find_session` found.
    Accepted {
        level: Option<McpAccess>,
        found: Option<Vec<FoundSession>>,
    },
    Denied,
    /// Accepted, but the sessions no longer allowed it.
    Unavailable,
}

struct Entry {
    info: AccessRequestInfo,
    answer: oneshot::Sender<AccessAnswer>,
}

pub struct AccessRequests {
    pending: Mutex<HashMap<String, Entry>>,
    last_id: AtomicU64,
    /// Sessions a request moved to waiting, which the last request to end moves back.
    waiting: Mutex<std::collections::HashSet<String>>,
}

impl Default for AccessRequests {
    /// Ids start from the clock, so a request of an earlier Daemon never matches a new one.
    fn default() -> Self {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_millis() as u64);
        Self {
            pending: Mutex::default(),
            last_id: AtomicU64::new(now),
            waiting: Mutex::default(),
        }
    }
}

impl AccessRequests {
    fn map(&self) -> std::sync::MutexGuard<'_, HashMap<String, Entry>> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Records `request` for `session`, replacing any earlier one (whose waiter is released
    /// without an answer). The receiver yields the user's answer.
    pub(crate) fn set(
        &self,
        session: &str,
        request: AccessRequestKind,
        reason: &str,
    ) -> (u64, oneshot::Receiver<AccessAnswer>) {
        let info = AccessRequestInfo {
            id: self.last_id.fetch_add(1, Ordering::Relaxed) + 1,
            request,
            reason: reason.chars().take(MAX_REASON_CHARS).collect(),
            created_at: crate::time::Timestamp::now().to_rfc3339(),
        };
        let id = info.id;
        let (answer, receiver) = oneshot::channel();
        self.map()
            .insert(session.to_string(), Entry { info, answer });
        (id, receiver)
    }

    pub(crate) fn get(&self, session: &str) -> Option<AccessRequestInfo> {
        self.map().get(session).map(|e| e.info.clone())
    }

    /// Settles the request with `answer` only while it still equals `expected`, so an answer
    /// to a request the session has since replaced does nothing.
    pub(crate) fn resolve_if(
        &self,
        session: &str,
        expected: &AccessRequestInfo,
        answer: AccessAnswer,
    ) -> bool {
        let mut map = self.map();
        if map.get(session).map(|e| &e.info) != Some(expected) {
            return false;
        }
        if let Some(entry) = map.remove(session) {
            let _ = entry.answer.send(answer);
        }
        true
    }

    /// Drops request `id` without an answer, for a waiter that gave up.
    pub(crate) fn forget(&self, session: &str, id: u64) {
        let mut map = self.map();
        if map.get(session).is_some_and(|e| e.info.id == id) {
            map.remove(session);
        }
    }

    /// Notes that a request put `session` into waiting.
    pub(crate) fn own_waiting(&self, session: &str) {
        self.waiting
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session.to_string());
    }

    /// The status ACP activity may set while a request holds `session` in waiting: a parallel
    /// tool call's `Running` would otherwise hide that the session waits on its user.
    pub(crate) fn hold(&self, session: &str, projected: Status) -> Status {
        let held = projected == Status::Running
            && self
                .waiting
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(session);
        if held {
            Status::Waiting
        } else {
            projected
        }
    }

    /// Whether a request had put `session` into waiting; forgets it.
    pub(crate) fn release_waiting(&self, session: &str) -> bool {
        self.waiting
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session)
    }

    /// Settles `session`'s pending request as granted when it asks for a level `level` covers;
    /// a link, adopt, search or wider escalation stays pending.
    pub(crate) fn settle_covered_escalation(&self, session: &str, level: McpAccess) {
        let mut map = self.map();
        let covered = map.get(session).is_some_and(|e| {
            matches!(e.info.request, AccessRequestKind::Escalate { level: asked }
                if !level.is_inherit() && level.covers(asked))
        });
        if covered {
            if let Some(entry) = map.remove(session) {
                let _ = entry.answer.send(AccessAnswer::Accepted {
                    level: Some(level),
                    found: None,
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn escalate(level: McpAccess) -> AccessRequestKind {
        AccessRequestKind::Escalate { level }
    }

    #[test]
    fn a_new_request_replaces_the_old_and_a_stale_answer_settles_nothing() {
        let requests = AccessRequests::default();
        let (_, mut first_waiter) = requests.set("a", escalate(McpAccess::Profile), "why");
        let first = requests.get("a").unwrap();
        let (_, mut second_waiter) =
            requests.set("a", AccessRequestKind::Link { peer: "b".into() }, "other");
        assert!(
            first_waiter.try_recv().is_err(),
            "the replaced waiter is released"
        );
        assert!(!requests.resolve_if("a", &first, AccessAnswer::Denied));
        let second = requests.get("a").unwrap();
        assert!(requests.resolve_if("a", &second, AccessAnswer::Denied));
        assert_eq!(second_waiter.try_recv(), Ok(AccessAnswer::Denied));
        assert!(requests.get("a").is_none());
    }

    #[test]
    fn a_held_session_stays_waiting_through_running_activity_until_released() {
        let requests = AccessRequests::default();
        requests.own_waiting("a");
        for (session, projected, want) in [
            ("a", Status::Running, Status::Waiting),
            ("a", Status::Idle, Status::Idle),
            ("a", Status::Error, Status::Error),
            ("b", Status::Running, Status::Running),
        ] {
            assert_eq!(
                requests.hold(session, projected),
                want,
                "{session} {projected:?}"
            );
        }
        assert!(requests.release_waiting("a"));
        assert_eq!(requests.hold("a", Status::Running), Status::Running);
    }

    #[test]
    fn a_new_level_settles_only_an_escalation_it_covers() {
        let requests = AccessRequests::default();
        let (_, mut search) = requests.set(
            "a",
            AccessRequestKind::Find {
                keywords: vec!["x".into()],
            },
            "why",
        );
        requests.settle_covered_escalation("a", McpAccess::Full);
        assert!(search.try_recv().is_err(), "a search stays pending");
        assert!(requests.get("a").is_some());

        let (_, mut wider) = requests.set("a", escalate(McpAccess::Full), "why");
        for level in [McpAccess::Profile, McpAccess::Inherit] {
            requests.settle_covered_escalation("a", level);
            assert!(wider.try_recv().is_err(), "{level:?} does not cover full");
        }
        requests.settle_covered_escalation("a", McpAccess::Full);
        assert_eq!(
            wider.try_recv(),
            Ok(AccessAnswer::Accepted {
                level: Some(McpAccess::Full),
                found: None
            })
        );
        assert!(requests.get("a").is_none());
    }

    #[test]
    fn forget_drops_only_the_named_request() {
        let requests = AccessRequests::default();
        let (old, _) = requests.set("a", escalate(McpAccess::Profile), "why");
        let (new, _) = requests.set("a", escalate(McpAccess::Full), "again");
        requests.forget("a", old);
        assert!(requests.get("a").is_some());
        requests.forget("a", new);
        assert!(requests.get("a").is_none());
    }

    #[test]
    fn the_reason_is_capped() {
        let requests = AccessRequests::default();
        requests.set(
            "a",
            escalate(McpAccess::Full),
            &"x".repeat(MAX_REASON_CHARS + 50),
        );
        assert_eq!(
            requests.get("a").unwrap().reason.chars().count(),
            MAX_REASON_CHARS
        );
    }
}
