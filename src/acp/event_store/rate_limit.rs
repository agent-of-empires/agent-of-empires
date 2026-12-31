//! Rate-limit parks and the redelivery budget that bounds auto-resume.

use rusqlite::{params, OptionalExtension};
use tracing::warn;

use super::{decode_logged, logged, EventStore};
use crate::acp::state::{Event, RateLimitInfo, StartupCause, RATE_LIMIT_EXHAUSTED_RETRIES_REASON};
use crate::events;

/// The interrupted content and authority its continuation must retain.
#[derive(Debug, PartialEq)]
pub struct InterruptedPrompt {
    pub text: String,
    pub attachments: Vec<crate::daemon::PromptAttachmentRef>,
    pub origin: crate::daemon::PromptOrigin,
    /// `None` for a daemon-written continuation of a turn that recorded none.
    pub owner: Option<crate::daemon::SessionCaller>,
}

/// Who a journaled turn was delivered as, `None` when nothing recorded it. Events older
/// than `owner` say only who sent a message.
fn recorded_owner(
    owner: Option<crate::daemon::SessionCaller>,
    origin_plugin: Option<String>,
) -> Option<crate::daemon::SessionCaller> {
    owner.or_else(|| {
        origin_plugin.map(|plugin_id| crate::daemon::SessionCaller::PluginMessage { plugin_id })
    })
}

/// A session parked on a provider rate limit.
#[derive(Debug, Clone)]
pub struct RateLimitPark {
    /// The latest reported limit; `None` for a park whose `RateLimit` row was pruned.
    pub info: Option<RateLimitInfo>,
    /// When the latest `RateLimit` was recorded (epoch ms), 0 when unknown.
    pub recorded_at_ms: i64,
    /// When the park's reset was last reported (epoch ms): `recorded_at_ms`, or the earlier
    /// event an inherited reset was copied from.
    pub observed_at_ms: i64,
    /// The window an inherited reset was reported for; `None` when the park's reset is its own.
    pub inherited_window: Option<String>,
    /// The redelivery cap already parked the session; only a queued prompt
    /// or a manual resume releases it.
    pub cap_reached: bool,
    /// When auto-resume last fired for this park, so a failed resume retries on a schedule.
    pub last_resume_attempt_ms: Option<i64>,
    pub scheduled_wake_failures: i64,
    pub last_scheduled_wake_failure_ms: Option<i64>,
    /// The account the limit was hit on, `None` for a `RateLimit` recorded without one.
    pub account: Option<String>,
}

/// Key the sink adds to a `RateLimit` whose reset it copied from an earlier event: when that
/// reset was originally reported (epoch ms). Decoding ignores it.
pub(super) const INHERITED_OBSERVATION_KEY: &str = "inherited_observed_at_ms";

/// Key beside it naming the window the inherited reset was reported for. Decoding ignores it.
pub(super) const INHERITED_WINDOW_KEY: &str = "inherited_window";

/// Key the sink adds to a `RateLimit` naming the account (its config-root key) of the launch
/// that hit it. Decoding ignores it.
pub(super) const ACCOUNT_KEY: &str = "account";

/// Where the latest `RateLimit`'s reset came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResetProvenance {
    /// When the reset was last reported (epoch ms): when the event was recorded, or for an
    /// inherited reset, when its source reported it.
    pub observed_at_ms: i64,
    /// The window an inherited reset was reported for, `None` for one the event carried itself.
    pub source_window: Option<String>,
}

fn latest_reset_provenance(
    conn: &rusqlite::Connection,
    session_id: &str,
) -> rusqlite::Result<Option<ResetProvenance>> {
    conn.query_row(
        &format!(
            "SELECT COALESCE(json_extract(event_json, '$.RateLimit.{INHERITED_OBSERVATION_KEY}'),
                            created_at),
                    json_extract(event_json, '$.RateLimit.{INHERITED_WINDOW_KEY}')
             FROM acp_events
             WHERE session_id = ?1 AND discriminant = 'RateLimit'
             ORDER BY seq DESC LIMIT 1"
        ),
        params![session_id],
        |row| {
            Ok(ResetProvenance {
                observed_at_ms: row.get(0)?,
                source_window: row.get(1)?,
            })
        },
    )
    .optional()
}

impl EventStore {
    /// The most recent `RateLimit` and the epoch ms it was recorded at.
    pub fn latest_rate_limit_event(&self, session_id: &str) -> Option<(RateLimitInfo, i64)> {
        let (json, created_at): (String, i64) = self
            .conn()
            .query_row(
                "SELECT event_json, created_at FROM acp_events
                 WHERE session_id = ?1
                   AND discriminant = 'RateLimit'
                 ORDER BY seq DESC LIMIT 1",
                params![session_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .ok()
            .flatten()?;
        match decode_logged(&json, session_id, "latest_rate_limit_event")? {
            Event::RateLimit { info } => Some((info, created_at)),
            _ => None,
        }
    }

    /// When the latest `RateLimit`'s reset was last reported, and for which window if the sink
    /// inherited it.
    pub fn latest_rate_limit_provenance(&self, session_id: &str) -> Option<ResetProvenance> {
        latest_reset_provenance(&self.conn(), session_id)
            .ok()
            .flatten()
    }

    /// The newest startup error, its recorded time (epoch ms) and its cause, unless a session
    /// assignment followed it: an assigned worker got past login.
    pub fn unassigned_startup_error(
        &self,
        session_id: &str,
    ) -> Option<(String, i64, Option<StartupCause>)> {
        self.read_unassigned_startup_error(session_id).flatten()
    }

    /// The session's container is gone and nothing has started it since: automatic restarts
    /// wait for an explicit start. `None` when the log can't be read.
    pub fn logged_missing_container(&self, session_id: &str) -> Option<bool> {
        Some(matches!(
            self.read_unassigned_startup_error(session_id)?,
            Some((_, _, Some(StartupCause::ContainerMissing)))
        ))
    }

    /// `None` when the read fails; `Some(None)` when there is no unassigned startup error.
    fn read_unassigned_startup_error(
        &self,
        session_id: &str,
    ) -> Option<Option<(String, i64, Option<StartupCause>)>> {
        let row: Option<(String, i64, bool)> = logged(
            self.conn()
                .query_row(
                    "SELECT event_json, created_at, EXISTS(
                         SELECT 1 FROM acp_events a
                         WHERE a.session_id = ?1 AND a.seq > e.seq
                           AND a.discriminant = 'AcpSessionAssigned')
                     FROM acp_events e
                     WHERE e.session_id = ?1 AND e.discriminant = 'AgentStartupError'
                     ORDER BY e.seq DESC LIMIT 1",
                    params![session_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional(),
            "unassigned_startup_error",
            session_id,
        )?;
        let Some((json, created_at, false)) = row else {
            return Some(None);
        };
        match decode_logged(&json, session_id, "unassigned_startup_error")? {
            Event::AgentStartupError { message, cause, .. } => {
                Some(Some((message, created_at, cause)))
            }
            _ => None,
        }
    }

    /// The session's current rate-limit park, unless a real continuation
    /// (a prompt, an agent switch, a new session, or an organic stop) superseded it.
    pub fn rate_limit_park(&self, session_id: &str) -> Option<RateLimitPark> {
        self.rate_limit_park_checked(session_id)
            .unwrap_or_else(|error| {
                warn!(target: "acp.event_store", "rate_limit_park for {session_id}: {error}");
                None
            })
    }

    pub fn rate_limit_park_checked(
        &self,
        session_id: &str,
    ) -> anyhow::Result<Option<RateLimitPark>> {
        let conn = self.conn();
        let latest_rate_limit: Option<(i64, String, i64, Option<String>)> = conn
            .query_row(
                &format!(
                    "SELECT seq, event_json, created_at,
                            json_extract(event_json, '$.RateLimit.{ACCOUNT_KEY}')
                     FROM acp_events
                     WHERE session_id = ?1 AND discriminant = 'RateLimit'
                     ORDER BY seq DESC LIMIT 1"
                ),
                params![session_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        let account = latest_rate_limit
            .as_ref()
            .and_then(|(.., account)| account.clone());
        let (anchor_seq, info, recorded_at_ms) = match latest_rate_limit {
            Some((seq, json, created_at, _)) => {
                let info = match decode_logged(&json, session_id, "rate_limit_park") {
                    Some(Event::RateLimit { info }) => Some(info),
                    _ => None,
                };
                (seq, info, created_at)
            }
            // Retention may have pruned the `RateLimit` row while its stop survives.
            None => conn
                .query_row(
                    "SELECT seq, created_at FROM acp_events
                     WHERE session_id = ?1 AND discriminant = 'Stopped'
                       AND json_extract(event_json, '$.Stopped.reason') = 'rate_limited'
                     ORDER BY seq DESC LIMIT 1",
                    params![session_id],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
                )
                .optional()?
                .map_or((0, None, 0), |(seq, created_at)| (seq, None, created_at)),
        };
        let cap_seq: Option<i64> = conn.query_row(
            "SELECT MAX(seq) FROM acp_events
                 WHERE session_id = ?1 AND seq > ?2 AND discriminant = 'Stopped'
                   AND json_extract(event_json, '$.Stopped.reason') = ?3",
            params![session_id, anchor_seq, RATE_LIMIT_EXHAUSTED_RETRIES_REASON],
            |row| row.get::<_, Option<i64>>(0),
        )?;
        let park_seq = match (cap_seq, anchor_seq) {
            (Some(cap), _) => cap,
            (None, 0) => return Ok(None),
            (None, anchor) => anchor,
        };
        let superseded: bool = conn.query_row(
            "SELECT EXISTS(
                   SELECT 1 FROM acp_events
                   WHERE session_id = ?1 AND seq > ?2
                     AND (discriminant IN ('UserPromptSent', 'UserDiffCommentsPrompt',
                                           'AgentSwitched', 'AcpSessionAssigned')
                       OR (discriminant = 'Stopped'
                           AND json_extract(event_json, '$.Stopped.reason')
                               NOT IN ('rate_limited', ?3))))",
            params![session_id, park_seq, RATE_LIMIT_EXHAUSTED_RETRIES_REASON],
            |row| row.get::<_, bool>(0),
        )?;
        if superseded {
            return Ok(None);
        }
        let last_resume_attempt_ms: Option<i64> = conn.query_row(
            "SELECT MAX(created_at) FROM acp_events
                 WHERE session_id = ?1 AND seq > ?2
                   AND discriminant = 'RateLimitAutoResumed'",
            params![session_id, anchor_seq],
            |row| row.get::<_, Option<i64>>(0),
        )?;
        let (last_scheduled_wake_failure_ms, scheduled_wake_failures) = conn.query_row(
            "SELECT MAX(created_at), COUNT(*)
                 FROM acp_events
                 WHERE session_id = ?1 AND seq > ?2
                   AND discriminant = 'AgentStartupError'
                   AND json_extract(event_json, '$.AgentStartupError.scheduled_wake') = 1",
            params![session_id, park_seq],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let provenance = latest_reset_provenance(&conn, session_id)?;
        let observed_at_ms = provenance
            .as_ref()
            .map_or(recorded_at_ms, |p| p.observed_at_ms);
        Ok(Some(RateLimitPark {
            info,
            recorded_at_ms,
            observed_at_ms,
            inherited_window: provenance.and_then(|p| p.source_window),
            cap_reached: cap_seq.is_some(),
            last_resume_attempt_ms,
            scheduled_wake_failures,
            last_scheduled_wake_failure_ms,
            account,
        }))
    }

    /// The prompt a rate limit interrupted: the latest `UserPromptSent` or
    /// diff-comments submission whose next terminal event is
    /// `Stopped { reason: "rate_limited" }`.
    pub fn rate_limited_turn_prompt(&self, session_id: &str) -> Option<InterruptedPrompt> {
        self.rate_limited_turn_prompt_checked(session_id)
            .unwrap_or_else(|error| {
                warn!(target: "acp.event_store", "rate_limited_turn_prompt for {session_id}: {error}");
                None
            })
    }

    pub fn rate_limited_turn_prompt_checked(
        &self,
        session_id: &str,
    ) -> anyhow::Result<Option<InterruptedPrompt>> {
        self.read_rate_limited_turn_prompt(session_id, false)
    }

    /// Before replacement, an assignment after a prompt's first terminal proves
    /// that the prompt belongs to an earlier worker, not to the current park.
    pub fn restart_rate_limited_turn_prompt(
        &self,
        session_id: &str,
    ) -> anyhow::Result<Option<InterruptedPrompt>> {
        self.read_rate_limited_turn_prompt(session_id, true)
    }

    /// Who the latest submitted prompt was delivered as.
    pub fn latest_turn_owner(
        &self,
        session_id: &str,
    ) -> anyhow::Result<Option<crate::daemon::SessionCaller>> {
        let json: Option<String> = self
            .conn()
            .query_row(
                "SELECT event_json FROM acp_events
                 WHERE session_id = ?1
                   AND discriminant IN ('UserPromptSent', 'UserDiffCommentsPrompt')
                 ORDER BY seq DESC
                 LIMIT 1",
                params![session_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(json) = json else {
            return Ok(None);
        };
        Ok(match serde_json::from_str(&json)? {
            Event::UserPromptSent {
                owner,
                origin_plugin,
                ..
            } => recorded_owner(owner, origin_plugin),
            Event::UserDiffCommentsPrompt { .. } => Some(crate::daemon::SessionCaller::User),
            _ => anyhow::bail!("unexpected event in latest prompt"),
        })
    }

    fn read_rate_limited_turn_prompt(
        &self,
        session_id: &str,
        fence_replaced: bool,
    ) -> anyhow::Result<Option<InterruptedPrompt>> {
        let conn = self.conn();
        let prompt: Option<(i64, String)> = conn
            .query_row(
                "SELECT seq, event_json FROM acp_events
                 WHERE session_id = ?1
                   AND discriminant IN ('UserPromptSent', 'UserDiffCommentsPrompt')
                 ORDER BY seq DESC
                 LIMIT 1",
                params![session_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((prompt_seq, prompt_json)) = prompt else {
            return Ok(None);
        };
        use crate::daemon::PromptOrigin;
        let prompt = match serde_json::from_str(&prompt_json)? {
            Event::UserPromptSent {
                text,
                attachments,
                origin,
                origin_plugin,
                owner,
                ..
            } => {
                let origin = match (origin, &origin_plugin) {
                    (PromptOrigin::Plugin, None) => PromptOrigin::Plugin,
                    _ => PromptOrigin::Aoe,
                };
                // Replayed text nothing recorded an owner for is the user's: plugin
                // provenance also stays on text the user rewrote.
                let owner = recorded_owner(owner, origin_plugin).unwrap_or_default();
                InterruptedPrompt {
                    text,
                    attachments,
                    origin,
                    owner: Some(owner),
                }
            }
            // The agent received only the assembled markdown.
            Event::UserDiffCommentsPrompt {
                assembled_markdown, ..
            } => InterruptedPrompt {
                text: assembled_markdown,
                attachments: Vec::new(),
                origin: PromptOrigin::Aoe,
                owner: Some(crate::daemon::SessionCaller::User),
            },
            _ => anyhow::bail!("unexpected event in interrupted prompt"),
        };
        let terminator: Option<(String, bool)> = conn
            .query_row(
                "SELECT terminal.event_json, CASE WHEN ?3 THEN EXISTS(
                    SELECT 1 FROM acp_events assigned
                    WHERE assigned.session_id = ?1 AND assigned.seq > terminal.seq
                      AND assigned.discriminant = 'AcpSessionAssigned'
                 ) ELSE 0 END
                 FROM acp_events terminal
                 WHERE terminal.session_id = ?1 AND terminal.seq > ?2
                   AND terminal.discriminant IN ('Stopped', 'AgentStartupError')
                 ORDER BY terminal.seq ASC
                 LIMIT 1",
                params![session_id, prompt_seq, fence_replaced],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((terminator, replaced)) = terminator else {
            return Ok(None);
        };
        match serde_json::from_str(&terminator)? {
            Event::Stopped { reason, .. } => {
                Ok((!replaced && reason == "rate_limited").then_some(prompt))
            }
            Event::AgentStartupError { .. } => Ok(None),
            _ => anyhow::bail!("unexpected event in interrupted prompt terminator"),
        }
    }

    /// Whether the latest park ended a turn nobody prompted: the agent worked
    /// since the previous terminal event, with no user prompt to redeliver.
    /// A `RateLimit` anchors it too, for a park interrupted before its stop.
    pub fn rate_limit_interrupted_agent_turn(&self, session_id: &str) -> bool {
        self.rate_limit_interrupted_agent_turn_checked(session_id)
            .unwrap_or_else(|error| {
                warn!(target: "acp.event_store", "rate_limit_interrupted_agent_turn for {session_id}: {error}");
                false
            })
    }

    pub fn rate_limit_interrupted_agent_turn_checked(
        &self,
        session_id: &str,
    ) -> rusqlite::Result<bool> {
        let conn = self.conn();
        // The park's first marker: retiring its runner can add a second stop.
        let stop_seq = conn.query_row(
            "SELECT MIN(seq) FROM acp_events
                 WHERE session_id = ?1
                   AND (discriminant = 'RateLimit'
                        OR (discriminant = 'Stopped'
                            AND json_extract(event_json, '$.Stopped.reason') = 'rate_limited'))
                   AND seq > (
                       SELECT IFNULL(MAX(seq), 0) FROM acp_events
                       WHERE session_id = ?1
                         AND (discriminant IN ('UserPromptSent', 'UserDiffCommentsPrompt',
                                               'AgentMessageChunk', 'ToolCallStarted')
                           OR (discriminant = 'Stopped'
                               AND json_extract(event_json, '$.Stopped.reason')
                                   != 'rate_limited')))",
            params![session_id],
            |row| row.get::<_, Option<i64>>(0),
        )?;
        let Some(stop_seq) = stop_seq else {
            return Ok(false);
        };
        let (prompts, worked) = conn.query_row(
            "SELECT IFNULL(SUM(discriminant IN ('UserPromptSent', 'UserDiffCommentsPrompt')), 0),
                        IFNULL(SUM(discriminant IN ('AgentMessageChunk', 'ToolCallStarted')), 0)
                 FROM acp_events
                 WHERE session_id = ?1
                   AND seq < ?2
                   AND seq > (
                       SELECT IFNULL(MAX(seq), 0) FROM acp_events
                       WHERE session_id = ?1
                         AND seq < ?2
                         AND discriminant IN ('Stopped', 'AgentStartupError'))",
            params![session_id, stop_seq],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )?;
        Ok(prompts == 0 && worked > 0)
    }

    /// Redeliveries in the current streak: automatic resumes that re-sent the
    /// interrupted prompt without a turn getting through. Read from the
    /// durable budget row, or derived from the log for sessions without one.
    pub fn rate_limit_redelivery_streak(&self, session_id: &str) -> i64 {
        let conn = self.conn();
        let durable: Option<i64> = logged(
            conn.query_row(
                &format!(
                    "SELECT spent FROM {} WHERE session_id = ?1",
                    self.schema.rate_limit_budgets_table()
                ),
                params![session_id],
                |row| row.get(0),
            )
            .optional(),
            "rate_limit budget row read",
            session_id,
        )
        .flatten();
        if let Some(spent) = durable {
            return spent;
        }
        logged(
            conn.query_row(
                &streak_sql("acp_events", false),
                params![session_id],
                |row| row.get::<_, i64>(0),
            ),
            "rate_limit_redelivery_streak",
            session_id,
        )
        .unwrap_or(0)
    }
}

/// The log derivation of the streak: automatic resume breadcrumbs after the
/// last organic boundary whose next prompt, startup error, or resume is the
/// redelivered `UserPromptSent`. `bounded` restricts it to rows below `?2`.
fn streak_sql(events_table: &str, bounded: bool) -> String {
    let below = if bounded { "AND r.seq < ?2" } else { "" };
    let next_below = if bounded { "AND n.seq < ?2" } else { "" };
    format!(
        "SELECT COUNT(*) FROM {events_table} r
         WHERE r.session_id = ?1
           AND r.discriminant = 'RateLimitAutoResumed'
           AND IFNULL(
                 json_extract(r.event_json, '$.RateLimitAutoResumed.manual'), 0) = 0
           {below}
           AND r.seq > (
               SELECT IFNULL(MAX(seq), 0) FROM {events_table}
               WHERE session_id = ?1
                 AND (discriminant = 'AgentSwitched'
                   OR (discriminant = 'Stopped'
                       AND json_extract(event_json, '$.Stopped.reason')
                           != 'rate_limited'))
           )
           AND IFNULL((
               SELECT n.discriminant FROM {events_table} n
               WHERE n.session_id = ?1
                 AND n.seq > r.seq
                 {next_below}
                 AND n.discriminant IN (
                       'UserPromptSent', 'AgentStartupError', 'RateLimitAutoResumed')
               ORDER BY n.seq ASC
               LIMIT 1
           ), '') = 'UserPromptSent'"
    )
}

/// Advance the durable redelivery budget for one newly inserted event,
/// following the same rules as the log derivation.
pub(super) fn update_rate_limit_budget(
    conn: &rusqlite::Transaction<'_>,
    schema: &events::Schema,
    session_id: &str,
    seq: u64,
    event: &Event,
) {
    enum Step {
        /// An automatic resume fired; its redelivery has not landed yet.
        Arm,
        /// The redelivered (or organic) prompt.
        Spend,
        /// A manual resume, or a spawn that burned no prompt: keep the spend, drop the arming.
        Disarm,
        /// An organic turn end or an agent switch ends the streak.
        Reset,
    }
    let step = match event {
        Event::RateLimitAutoResumed { manual: false, .. } => Step::Arm,
        Event::RateLimitAutoResumed { manual: true, .. } | Event::AgentStartupError { .. } => {
            Step::Disarm
        }
        Event::UserPromptSent { .. } => Step::Spend,
        Event::AgentSwitched { .. } => Step::Reset,
        Event::Stopped { reason, .. } if reason != "rate_limited" => Step::Reset,
        _ => return,
    };
    let table = schema.rate_limit_budgets_table();
    let existing: Option<(i64, i64)> = logged(
        conn.query_row(
            &format!("SELECT spent, armed FROM {table} WHERE session_id = ?1"),
            params![session_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional(),
        "budget row read",
        session_id,
    )
    .flatten();
    let (spent, armed) =
        existing.unwrap_or_else(|| seed_budget_from_log(conn, schema, session_id, seq));
    let (spent, armed) = match step {
        Step::Arm => (spent, 1),
        Step::Spend if armed == 1 => (spent + 1, 0),
        Step::Spend | Step::Disarm => (spent, 0),
        Step::Reset => (0, 0),
    };
    let wrote = conn
        .execute(
            &format!(
                "INSERT INTO {table} (session_id, spent, armed)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(session_id) DO UPDATE SET
                     spent = excluded.spent,
                     armed = excluded.armed"
            ),
            params![session_id, spent, armed],
        )
        .unwrap_or(0);
    if wrote == 0 {
        warn!(target: "acp.event_store", "budget row write {session_id}@{seq} failed");
    }
}

/// Derive `(spent, armed)` for a session without a budget row from the log
/// below `seq`.
fn seed_budget_from_log(
    conn: &rusqlite::Transaction<'_>,
    schema: &events::Schema,
    session_id: &str,
    seq: u64,
) -> (i64, i64) {
    let events_table = schema.events_table();
    let spent: i64 = conn
        .query_row(
            &streak_sql(events_table, true),
            params![session_id, seq as i64],
            |row| row.get(0),
        )
        .unwrap_or(0);
    // Armed iff the newest relevant event before `seq` is an automatic resume.
    let armed: i64 = conn
        .query_row(
            &format!(
                "SELECT IFNULL((
                    SELECT CASE WHEN d.discriminant = 'RateLimitAutoResumed'
                                AND IFNULL(json_extract(d.event_json,
                                    '$.RateLimitAutoResumed.manual'), 0) = 0
                            THEN 1 ELSE 0 END
                    FROM {events_table} d
                    WHERE d.session_id = ?1 AND d.seq < ?2
                      AND d.discriminant IN ('UserPromptSent', 'AgentStartupError',
                                             'RateLimitAutoResumed')
                    ORDER BY d.seq DESC LIMIT 1
                ), 0)"
            ),
            params![session_id, seq as i64],
            |row| row.get(0),
        )
        .unwrap_or(0);
    (spent, armed)
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;
    use crate::time::Timestamp;

    fn rate_limit_event(secs_until_reset: i64) -> Event {
        Event::RateLimit {
            info: RateLimitInfo {
                status: "usage limit reached".into(),
                resets_at: Some(
                    Timestamp::now() + crate::time::Duration::seconds(secs_until_reset),
                ),
                kind: "rate_limit".into(),
            },
        }
    }

    fn auto_resume() -> Event {
        Event::RateLimitAutoResumed {
            resets_at: Timestamp::now(),
            manual: false,
        }
    }

    #[test]
    fn checked_rate_limit_queries_distinguish_bad_history_from_no_park() {
        let (_tmp, store) = open_store(1000);
        let id = "checked";
        assert!(store.rate_limit_park_checked(id).unwrap().is_none());
        assert!(store
            .rate_limited_turn_prompt_checked(id)
            .unwrap()
            .is_none());
        assert!(!store.rate_limit_interrupted_agent_turn_checked(id).unwrap());

        store.record(id, 1, &stopped("rate_limited")).unwrap();
        store
            .conn()
            .execute(
                "UPDATE acp_events SET event_json = 'invalid' WHERE session_id = ?1",
                [id],
            )
            .unwrap();
        assert!(store.rate_limit_park_checked(id).is_err());
        assert!(store.rate_limit_interrupted_agent_turn_checked(id).is_err());

        store
            .conn()
            .execute(
                "UPDATE acp_events SET discriminant = 'UserPromptSent' WHERE session_id = ?1",
                [id],
            )
            .unwrap();
        assert!(store.rate_limited_turn_prompt_checked(id).is_err());

        let id = "checked-terminator";
        store.record(id, 1, &user_prompt("interrupted")).unwrap();
        store.record(id, 2, &stopped("rate_limited")).unwrap();
        store
            .conn()
            .execute(
                "UPDATE acp_events SET event_json = ?1 WHERE session_id = ?2 AND seq = 2",
                params![serde_json::to_string(&rate_limit_event(0)).unwrap(), id],
            )
            .unwrap();
        assert!(store.rate_limited_turn_prompt_checked(id).is_err());

        let id = "checked-park-metadata";
        store.record(id, 1, &rate_limit_event(0)).unwrap();
        store
            .conn()
            .execute(
                "UPDATE acp_events SET event_json = '{\"RateLimit\":{}}' WHERE session_id = ?1",
                [id],
            )
            .unwrap();
        assert!(store
            .rate_limit_park_checked(id)
            .unwrap()
            .unwrap()
            .info
            .is_none());
    }

    #[test]
    fn restart_replay_fences_a_terminal_followed_by_assignment() {
        let (_tmp, store) = open_store(1000);
        let id = "restart-current-park";
        let assignment = || Event::AcpSessionAssigned {
            acp_session_id: "native".into(),
        };
        for (index, event) in [
            user_prompt("old"),
            assignment(),
            rate_limit_event(0),
            stopped("rate_limited"),
        ]
        .iter()
        .enumerate()
        {
            store.record(id, index as u64 + 1, event).unwrap();
        }
        let prompt = store.restart_rate_limited_turn_prompt(id).unwrap().unwrap();
        assert_eq!(
            prompt.text, "old",
            "the prompt stopped on the assigned worker"
        );

        for (index, event) in [
            assignment(),
            Event::AgentMessageChunk {
                text: "new work".into(),
                message_id: None,
            },
            rate_limit_event(0),
            stopped("rate_limited"),
        ]
        .iter()
        .enumerate()
        {
            store.record(id, index as u64 + 5, event).unwrap();
        }
        assert!(store.rate_limit_park_checked(id).unwrap().is_some());
        assert!(store
            .restart_rate_limited_turn_prompt(id)
            .unwrap()
            .is_none());
        assert!(store.rate_limit_interrupted_agent_turn_checked(id).unwrap());
    }

    #[test]
    fn rate_limit_park_and_interrupted_prompt_read_back() {
        let (_tmp, store) = open_store(1000);
        let info = RateLimitInfo {
            status: "limited".into(),
            resets_at: None,
            kind: "usage".into(),
        };
        let cases: Vec<(&str, Vec<Event>, bool, bool)> = vec![
            ("bare park", vec![], true, false),
            (
                "failed resume",
                vec![auto_resume(), Event::startup_error("spawn failed")],
                true,
                false,
            ),
            (
                "a second rate-limited stop",
                vec![stopped("rate_limited")],
                true,
                false,
            ),
            (
                "prompt got through",
                vec![user_prompt("again")],
                false,
                false,
            ),
            (
                "agent switched",
                vec![Event::AgentSwitched {
                    from: "claude".into(),
                    to: "codex".into(),
                    reason: "rate_limited".into(),
                }],
                false,
                false,
            ),
            (
                "resumed with nothing to redeliver",
                vec![
                    Event::RateLimitAutoResumed {
                        resets_at: Timestamp::now(),
                        manual: true,
                    },
                    Event::AcpSessionAssigned {
                        acp_session_id: "acp-2".into(),
                    },
                ],
                false,
                false,
            ),
            ("user stopped", vec![stopped("user_stopped")], false, false),
            (
                "cap reached",
                vec![stopped(RATE_LIMIT_EXHAUSTED_RETRIES_REASON)],
                true,
                true,
            ),
        ];
        for (i, (label, events, parked, cap)) in cases.into_iter().enumerate() {
            let id = format!("s-{i}");
            record_from(
                &store,
                &id,
                1,
                [
                    Event::RateLimit { info: info.clone() },
                    stopped("rate_limited"),
                ],
            );
            record_from(&store, &id, 3, events);
            let got = store.rate_limit_park(&id);
            assert_eq!(got.is_some(), parked, "{label}: parked");
            if let Some(got) = got {
                assert_eq!(got.cap_reached, cap, "{label}: cap");
                assert!(got.info.is_some(), "{label}: carries the limit");
                assert_eq!(
                    got.last_resume_attempt_ms.is_some(),
                    label == "failed resume",
                    "{label}: resume attempt"
                );
            }
        }

        // A cap park whose RateLimit row is gone still reads as a cap park.
        store
            .record(
                "s-cap-only",
                1,
                &stopped(RATE_LIMIT_EXHAUSTED_RETRIES_REASON),
            )
            .unwrap();
        let cap_only = store.rate_limit_park("s-cap-only").expect("cap park");
        assert!(cap_only.cap_reached && cap_only.info.is_none());
        assert!(store.rate_limit_park("never-limited").is_none());

        // The interrupted prompt, and the latest limit event, are read back.
        let (_tmp, store) = open_store(1000);
        let attachment = crate::daemon::PromptAttachmentRef {
            id: "att-1".into(),
            kind: crate::daemon::PromptAttachmentKind::Image,
            mime_type: "image/png".into(),
            name: Some("shot.png".into()),
            size: 42,
        };
        let with_attachment = Event::UserPromptSent {
            merged_prompt_ids: Vec::new(),
            prompt_id: None,
            text: "look at this".into(),
            attachments: vec![attachment.clone()],
            synthesized: false,
            origin_plugin: None,
            origin_session: None,
            owner: None,
            origin: crate::daemon::PromptOrigin::Unknown,
        };
        // (events, expected prompt)
        let cases = [
            (
                vec![user_prompt("keep working"), stopped("rate_limited")],
                Some(("keep working", vec![])),
            ),
            (
                vec![with_attachment, stopped("rate_limited")],
                Some(("look at this", vec![attachment])),
            ),
            (
                vec![
                    Event::UserDiffCommentsPrompt {
                        intro: String::new(),
                        outro: String::new(),
                        is_multi_repo: false,
                        comments: Vec::new(),
                        assembled_markdown: "review notes".into(),
                    },
                    stopped("rate_limited"),
                ],
                Some(("review notes", vec![])),
            ),
            (vec![user_prompt("go"), stopped("prompt_complete")], None),
            // An agent-initiated turn hit the limit after a completed prompt.
            (
                vec![
                    user_prompt("old"),
                    stopped("prompt_complete"),
                    stopped("rate_limited"),
                ],
                None,
            ),
            (vec![], None),
        ];
        for (i, (events, want)) in cases.into_iter().enumerate() {
            let id = format!("s-{i}");
            record_from(&store, &id, 1, events);
            let want = want.map(|(text, attachments)| InterruptedPrompt {
                text: text.to_string(),
                attachments,
                origin: crate::daemon::PromptOrigin::Aoe,
                owner: Some(crate::daemon::SessionCaller::User),
            });
            assert_eq!(store.rate_limited_turn_prompt(&id), want, "case {i}");
        }

        // A plugin's own prompt stays the plugin's turn when it is replayed.
        let mut own = user_prompt("nightly");
        if let Event::UserPromptSent { origin, .. } = &mut own {
            *origin = crate::daemon::PromptOrigin::Plugin;
        }
        record_from(&store, "s-plugin", 1, vec![own, stopped("rate_limited")]);
        let prompt = store.rate_limited_turn_prompt("s-plugin").unwrap();
        assert_eq!(prompt.origin, crate::daemon::PromptOrigin::Plugin);
        // Without a recorded owner the text is the user's, whatever its origin.
        assert_eq!(prompt.owner, Some(crate::daemon::SessionCaller::User));

        let before = Timestamp::now().as_millis();
        store.record("latest", 1, &rate_limit_event(3600)).unwrap();
        let second = rate_limit_event(7200);
        let Event::RateLimit { info: ref expected } = second else {
            unreachable!()
        };
        let expected_resets = expected.resets_at;
        store.record("latest", 2, &second).unwrap();
        let after = Timestamp::now().as_millis();

        let (info, recorded_at) = store.latest_rate_limit_event("latest").expect("stored");
        assert_eq!(info.resets_at, expected_resets, "latest event wins");
        assert!((before..=after).contains(&recorded_at));
        assert!(store.latest_rate_limit_event("latest-none").is_none());

        // chrono wrote years past 9999 with a sign; such rows still load.
        store.record("legacy", 1, &rate_limit_event(0)).unwrap();
        store
            .conn()
            .execute(
                "UPDATE acp_events SET event_json = json_set(event_json, '$.RateLimit.info.resets_at', '+57000-01-01T00:00:00Z') WHERE session_id = 'legacy'",
                [],
            )
            .unwrap();
        let (info, _) = store.latest_rate_limit_event("legacy").expect("legacy row");
        assert_eq!(info.status, "usage limit reached");
        assert_eq!(info.kind, "rate_limit");
        assert_eq!(info.resets_at, Some(Timestamp::MAX));
    }

    #[test]
    fn rate_limit_redelivery_streak_survives_retention_and_budget_loss() {
        for cap in [3, 1] {
            let (_tmp, store) = open_store(cap);
            store
                .record("s-1", 1, &user_prompt("run the nightly task"))
                .unwrap();
            for cycle in 0..5 {
                let base = 2 + cycle * 4;
                record_from(
                    &store,
                    "s-1",
                    base,
                    [
                        auto_resume(),
                        user_prompt("run the nightly task"),
                        rate_limit_event(0),
                    ],
                );
                store
                    .record("s-1", base + 17, &stopped("rate_limited"))
                    .unwrap();
            }
            assert_eq!(store.rate_limit_redelivery_streak("s-1"), 5, "cap {cap}");

            record_from(
                &store,
                "s-1",
                40,
                [stopped("prompt_complete"), auto_resume()],
            );
            assert_eq!(store.rate_limit_redelivery_streak("s-1"), 0, "cap {cap}");
            store
                .record("s-1", 42, &user_prompt("run the nightly task"))
                .unwrap();
            assert_eq!(store.rate_limit_redelivery_streak("s-1"), 1, "cap {cap}");
        }

        // An upgraded session with no budget row seeds its streak from the log.
        let (_tmp, store) = open_store(1000);
        record_from(
            &store,
            "s-seed",
            1,
            [
                user_prompt("run the nightly task"),
                rate_limit_event(0),
                stopped("rate_limited"),
                auto_resume(),
                user_prompt("run the nightly task"),
                rate_limit_event(0),
            ],
        );
        store
            .record("s-seed", 21, &stopped("rate_limited"))
            .unwrap();
        store
            .conn()
            .execute(
                &format!(
                    "DELETE FROM {} WHERE session_id = ?1",
                    store.schema.rate_limit_budgets_table()
                ),
                params!["s-seed"],
            )
            .unwrap();
        assert_eq!(
            store.rate_limit_redelivery_streak("s-seed"),
            1,
            "derived from the log"
        );
        store.record("s-seed", 22, &auto_resume()).unwrap();
        assert_eq!(store.rate_limit_redelivery_streak("s-seed"), 1);
        store
            .record("s-seed", 23, &user_prompt("run the nightly task"))
            .unwrap();
        assert_eq!(store.rate_limit_redelivery_streak("s-seed"), 2);
    }

    #[test]
    fn interrupted_agent_turn_needs_agent_work_and_no_prompt() {
        let chunk = || Event::AgentMessageChunk {
            text: "x".into(),
            message_id: None,
        };
        let diff_comments = || Event::UserDiffCommentsPrompt {
            intro: String::new(),
            outro: String::new(),
            is_multi_repo: false,
            comments: Vec::new(),
            assembled_markdown: "review notes".into(),
        };
        let limit = || Event::RateLimit {
            info: RateLimitInfo {
                status: "limited".into(),
                resets_at: None,
                kind: "usage".into(),
            },
        };
        let cases: Vec<(&str, Vec<Event>, bool)> = vec![
            (
                "agent turn",
                vec![chunk(), limit(), stopped("rate_limited")],
                true,
            ),
            (
                "after a finished turn",
                vec![
                    user_prompt("old"),
                    stopped("end_turn"),
                    chunk(),
                    limit(),
                    stopped("rate_limited"),
                ],
                true,
            ),
            (
                "prompted turn",
                vec![
                    user_prompt("work"),
                    chunk(),
                    limit(),
                    stopped("rate_limited"),
                ],
                false,
            ),
            (
                "no agent work, as a startup limit",
                vec![limit(), stopped("rate_limited")],
                false,
            ),
            (
                "work belongs to the earlier turn",
                vec![
                    chunk(),
                    stopped("agent_idle"),
                    limit(),
                    stopped("rate_limited"),
                ],
                false,
            ),
            ("never limited", vec![chunk(), stopped("agent_idle")], false),
            (
                "park interrupted before its stop",
                vec![user_prompt("old"), stopped("end_turn"), chunk(), limit()],
                true,
            ),
            (
                "leftover runner retired after the park",
                vec![
                    chunk(),
                    limit(),
                    stopped("rate_limited"),
                    stopped("rate_limited"),
                ],
                true,
            ),
            (
                "resume launch failed after the park",
                vec![
                    chunk(),
                    limit(),
                    stopped("rate_limited"),
                    Event::startup_error("launch failed"),
                ],
                true,
            ),
            (
                "prompted turn, leftover runner retired",
                vec![
                    user_prompt("work"),
                    chunk(),
                    limit(),
                    stopped("rate_limited"),
                    stopped("rate_limited"),
                ],
                false,
            ),
            (
                "diff-comments turn",
                vec![diff_comments(), chunk(), limit(), stopped("rate_limited")],
                false,
            ),
        ];
        for (i, (label, events, want)) in cases.into_iter().enumerate() {
            let (_tmp, store) = open_store(1000);
            let id = format!("s-{i}");
            record_from(&store, &id, 1, events);
            assert_eq!(
                store.rate_limit_interrupted_agent_turn(&id),
                want,
                "{label}"
            );
        }
    }
}
