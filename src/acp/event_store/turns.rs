//! Session-state probes derived from the log: turns, pending requests, and snapshots.

use std::collections::HashMap;

use rusqlite::{params, Connection, OptionalExtension};

use super::{
    decode_logged, logged, query_strings, try_query_strings, EventStore,
    NON_SUBSTANTIVE_EVENT_DISCRIMINANTS,
};
use crate::acp::approvals::{Approval, Nonce};
use crate::acp::state::{
    BackgroundTaskLaunch, Event, MonitorTask, Plan, SubagentRecord, TurnIdentity, WorkflowAgents,
};
use crate::events;
use crate::time::Timestamp;

/// A background agent silent this long without completing no longer holds a turn open.
pub(super) const BACKGROUND_AGENT_STALE_AFTER_MS: i64 = 6 * 60 * 1000;

const IN_FLIGHT_BACKGROUND_AGENT_SQL: &str = "SELECT COUNT(*) FROM (
     SELECT aid, MAX(created_at) AS last_at FROM (
         SELECT json_extract(event_json, '$.BackgroundAgentLaunched.agent_id') AS aid,
                created_at
           FROM acp_events WHERE session_id = ?1
             AND discriminant = 'BackgroundAgentLaunched'
             AND created_at >= ?2
         UNION ALL
         SELECT json_extract(event_json, '$.BackgroundAgentProgress.agent_id'),
                created_at
           FROM acp_events WHERE session_id = ?1
             AND discriminant = 'BackgroundAgentProgress'
             AND created_at >= ?2
     )
     WHERE aid IS NOT NULL
     GROUP BY aid
 ) started
 WHERE started.last_at >= ?2
   AND started.aid NOT IN (
     SELECT json_extract(event_json, '$.BackgroundAgentCompleted.agent_id')
       FROM acp_events WHERE session_id = ?1
         AND discriminant = 'BackgroundAgentCompleted'
 )";

fn task_launches(
    conn: &Connection,
    sql: &str,
    monitor: bool,
    session_id: &str,
) -> Vec<BackgroundTaskLaunch> {
    let what = "unresolved_background_task_launches";
    let Some(mut statement) = logged(conn.prepare_cached(sql), what, session_id) else {
        return Vec::new();
    };
    let rows = statement.query_map(params![session_id], |row| {
        let monitor = monitor
            .then(|| row.get::<_, Option<i64>>(3))
            .transpose()?
            .map(|ms| MonitorTask {
                timeout_ms: ms.and_then(|ms| ms.try_into().ok()),
            });
        Ok(BackgroundTaskLaunch {
            task_id: row.get(0)?,
            tool_call_id: row.get(1)?,
            workflow: row
                .get::<_, Option<String>>(2)?
                .and_then(|json| serde_json::from_str(&json).ok()),
            workflow_agents: WorkflowAgents::default(),
            monitor,
        })
    });
    logged(rows, what, session_id)
        .map(|rows| {
            rows.filter_map(|row| logged(row, what, session_id))
                .collect()
        })
        .unwrap_or_default()
}

/// What the terminal-repair pass needs to decide, and to publish safely.
pub struct TerminalRepairProbe {
    /// Newest seq of any kind, for the seq-conditional publish.
    pub latest_seq: u64,
    /// Newest substantive event, which decides whether to repair.
    pub substantive: Event,
    /// `created_at` of `substantive`, in ms since epoch.
    pub substantive_at_ms: i64,
    /// Identity from the last `TurnStarted` before the substantive event.
    pub owner: Option<TurnIdentity>,
}

/// A turn that ended cleanly. See [`EventStore::last_completed_turn`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletedTurn {
    /// Seq of the closing `Stopped`; unique per turn and increasing.
    pub end_seq: u64,
    /// `created_at` of the closing `Stopped`, in ms since epoch.
    pub end_at_ms: i64,
    /// Agent messages of the turn, separated by a blank line.
    pub text: String,
    /// Text was left out, or retention may have pruned the start of the turn.
    pub truncated: bool,
}

/// One unresolved `BackgroundAgentLaunched` row. See
/// [`EventStore::unresolved_background_agent_launches`].
#[derive(Debug, Clone)]
pub struct UnresolvedBackgroundAgentLaunch {
    pub agent_id: String,
    pub tool_call_id: String,
    pub output_file: String,
}

/// Launches with no matching completion, shared by both unresolved-launch
/// queries. Both `agent_id` extractions are `IS NOT NULL`-guarded: SQLite's
/// `NOT IN` evaluates to `NULL` (never true) for every row once the subquery
/// yields one `NULL`, so a single unextractable id would otherwise blank the
/// whole result instead of just miscounting that row.
const UNRESOLVED_BACKGROUND_AGENT_WHERE: &str = "
     FROM acp_events
     WHERE session_id = ?1
       AND discriminant = 'BackgroundAgentLaunched'
       AND json_extract(event_json, '$.BackgroundAgentLaunched.agent_id') IS NOT NULL
       AND json_extract(event_json, '$.BackgroundAgentLaunched.agent_id') NOT IN (
           SELECT json_extract(event_json, '$.BackgroundAgentCompleted.agent_id')
           FROM acp_events
           WHERE session_id = ?1
             AND discriminant = 'BackgroundAgentCompleted'
             AND json_extract(event_json, '$.BackgroundAgentCompleted.agent_id') IS NOT NULL
       )
     ORDER BY seq ASC";

const UNRESOLVED_BACKGROUND_TASKS_SQL: &str =
    "SELECT json_extract(started.event_json, '$.BackgroundTaskStarted.task_id') AS task_id,
            json_extract(started.event_json, '$.BackgroundTaskStarted.tool_call_id'),
            json_extract(started.event_json, '$.BackgroundTaskStarted.workflow')
     FROM acp_events AS started
     WHERE started.session_id = ?1
       AND started.discriminant = 'BackgroundTaskStarted'
       AND json_extract(started.event_json, '$.BackgroundTaskStarted.task_id') IS NOT NULL
       AND NOT EXISTS (
           SELECT 1 FROM acp_events AS later
           WHERE later.session_id = ?1
             AND later.discriminant = 'BackgroundTaskStarted'
             AND later.seq > started.seq
             AND json_extract(later.event_json, '$.BackgroundTaskStarted.task_id') =
                 json_extract(started.event_json, '$.BackgroundTaskStarted.task_id')
       )
       AND NOT EXISTS (
           SELECT 1 FROM acp_events AS finished
           WHERE finished.session_id = ?1
             AND finished.discriminant = 'BackgroundTaskFinished'
             AND finished.seq > started.seq
             AND json_extract(finished.event_json, '$.BackgroundTaskFinished.task_id') =
                 json_extract(started.event_json, '$.BackgroundTaskStarted.task_id')
       )
     ORDER BY started.seq ASC";

/// Monitor tasks whose wait still stands. Apart from the query above, which the busy
/// checks share.
const ARMED_MONITOR_TASKS_SQL: &str =
    "SELECT json_extract(started.event_json, '$.MonitorTaskStarted.task_id'),
            json_extract(started.event_json, '$.MonitorTaskStarted.tool_call_id'),
            NULL,
            wait.timeout_ms
     FROM acp_events AS started
     JOIN acp_waits AS wait
       ON wait.session_id = started.session_id
      AND wait.owner = json_extract(started.event_json, '$.MonitorTaskStarted.task_id')
     WHERE started.session_id = ?1
       AND started.discriminant = 'MonitorTaskStarted'
     ORDER BY started.seq ASC";

const UNRESOLVED_WORKFLOW_RUNS_SQL: &str =
    "SELECT json_extract(started.event_json, '$.WorkflowRunStarted.run_id')
     FROM acp_events AS started
     WHERE started.session_id = ?1
       AND started.discriminant = 'WorkflowRunStarted'
       AND json_extract(started.event_json, '$.WorkflowRunStarted.run_id') IS NOT NULL
       AND NOT EXISTS (
           SELECT 1 FROM acp_events AS later
           WHERE later.session_id = ?1
             AND later.discriminant IN ('WorkflowRunStarted', 'WorkflowRunFinished')
             AND later.seq > started.seq
             AND COALESCE(json_extract(later.event_json, '$.WorkflowRunStarted.run_id'),
                          json_extract(later.event_json, '$.WorkflowRunFinished.run_id')) =
                 json_extract(started.event_json, '$.WorkflowRunStarted.run_id')
       )
     ORDER BY started.seq ASC";

const LATER_PLAN_DROP_SQL: &str = "SELECT
     EXISTS(
         SELECT 1 FROM acp_events
         WHERE session_id = ?1
           AND discriminant IN ('SessionCleared', 'AgentSwitched')
           AND seq > ?2)
     OR EXISTS(
         SELECT 1 FROM acp_events
         WHERE session_id = ?1
           AND discriminant = 'PlanRemoved'
           AND seq > ?2
           AND json_extract(event_json, '$.PlanRemoved.plan_id') = ?3)";

/// Each subagent's latest snapshot, where it is still working. An
/// `AgentSwitched` drops the children announced before it. SQLite takes the
/// bare `event_json` from the `MAX(seq)` row of each group.
const OPEN_SUBAGENTS_SQL: &str = "SELECT latest.event_json
     FROM (SELECT event_json, MAX(seq) AS seq
           FROM acp_events
           WHERE session_id = ?1
             AND discriminant = 'SubagentUpdated'
             AND seq > COALESCE((SELECT MAX(seq) FROM acp_events
                                 WHERE session_id = ?1
                                   AND discriminant = 'AgentSwitched'), 0)
           GROUP BY json_extract(event_json, '$.SubagentUpdated.subagent.session_id')) AS latest
     WHERE json_extract(latest.event_json, '$.SubagentUpdated.subagent.state')
           IN ('running', 'requires_action')
     ORDER BY latest.seq ASC";

/// The latest snapshot of each working subagent, by first announcement, after
/// the last `AgentSwitched`. A subagent's own children are left out.
const ACTIVE_SUBAGENTS_SQL: &str = "WITH g AS (
       SELECT json_extract(event_json, '$.SubagentUpdated.subagent.session_id') AS id,
              MIN(seq) AS first, MAX(seq) AS last
       FROM acp_events
       WHERE session_id = ?1
         AND discriminant = 'SubagentUpdated'
         AND seq > COALESCE((SELECT MAX(seq) FROM acp_events
                             WHERE session_id = ?1
                               AND discriminant = 'AgentSwitched'), 0)
       GROUP BY id)
     SELECT e.event_json
     FROM g JOIN acp_events e ON e.session_id = ?1 AND e.seq = g.last
     WHERE json_extract(e.event_json, '$.SubagentUpdated.subagent.state')
           IN ('running', 'requires_action')
       AND json_extract(e.event_json, '$.SubagentUpdated.subagent.parent_session_id')
           NOT IN (SELECT id FROM g)
     ORDER BY g.first ASC";

/// The latest snapshot of every subagent, by first announcement, after the
/// last `AgentSwitched`, `SessionCleared` or `SessionContextReset`. Empty
/// unless, when read, the log's last `AcpSessionAssigned` is `?2` and follows
/// the last clear or reset: a launch-time check that nothing repeats after
/// `session/fork`. A switch is not part of it: its replacement is assigned
/// before `AgentSwitched` is published.
const LATEST_SUBAGENTS_SQL: &str = "WITH cut AS (
       SELECT COALESCE(MAX(seq), 0) AS seq FROM acp_events
       WHERE session_id = ?1
         AND discriminant IN ('AgentSwitched', 'SessionCleared', 'SessionContextReset')),
     reset AS (
       SELECT COALESCE(MAX(seq), 0) AS seq FROM acp_events
       WHERE session_id = ?1
         AND discriminant IN ('SessionCleared', 'SessionContextReset')),
     g AS (
       SELECT MIN(seq) AS first, MAX(seq) AS last
       FROM acp_events
       WHERE session_id = ?1
         AND discriminant = 'SubagentUpdated'
         AND seq > (SELECT seq FROM cut)
         AND EXISTS (SELECT 1 FROM acp_events a
                     WHERE a.session_id = ?1
                       AND a.discriminant = 'AcpSessionAssigned'
                       AND a.seq > (SELECT seq FROM reset)
                       AND json_extract(a.event_json, '$.AcpSessionAssigned.acp_session_id') = ?2
                       AND a.seq = (SELECT MAX(seq) FROM acp_events
                                    WHERE session_id = ?1
                                      AND discriminant = 'AcpSessionAssigned'))
       GROUP BY json_extract(event_json, '$.SubagentUpdated.subagent.session_id'))
     SELECT e.event_json
     FROM g JOIN acp_events e ON e.session_id = ?1 AND e.seq = g.last
     ORDER BY g.first ASC";

/// Every subagent the log holds after the last `AgentSwitched`.
/// SQLite takes the bare parent column from the `MAX(seq)` row.
const LOGGED_SUBAGENT_PARENTS_SQL: &str = "SELECT
            json_extract(event_json, '$.SubagentUpdated.subagent.session_id'),
            json_extract(event_json, '$.SubagentUpdated.subagent.parent_session_id'),
            MAX(seq)
     FROM acp_events
     WHERE session_id = ?1
       AND discriminant = 'SubagentUpdated'
       AND seq > COALESCE((SELECT MAX(seq) FROM acp_events
                           WHERE session_id = ?1
                             AND discriminant = 'AgentSwitched'), 0)
     GROUP BY 1";

/// The agents of workflow run `run_id` the log has launched, and those of
/// them it has completed.
fn workflow_agents(conn: &rusqlite::Connection, session_id: &str, run_id: &str) -> WorkflowAgents {
    let what = "workflow_agents";
    let ids = |sql: &str| -> std::collections::HashSet<String> {
        let Some(mut stmt) = logged(conn.prepare_cached(sql), what, session_id) else {
            return Default::default();
        };
        let rows = stmt.query_map(params![session_id, run_id], |row| row.get::<_, String>(0));
        logged(rows, what, session_id)
            .map(|rows| rows.filter_map(|r| r.ok()).collect())
            .unwrap_or_default()
    };
    const LAUNCHED: &str = "SELECT json_extract(event_json, '$.BackgroundAgentLaunched.agent_id')
         FROM acp_events
         WHERE session_id = ?1
           AND discriminant = 'BackgroundAgentLaunched'
           AND json_extract(event_json, '$.BackgroundAgentLaunched.workflow.run_id') = ?2";
    WorkflowAgents {
        launched: ids(LAUNCHED),
        completed: ids(&format!(
            "SELECT json_extract(event_json, '$.BackgroundAgentCompleted.agent_id')
             FROM acp_events
             WHERE session_id = ?1
               AND discriminant = 'BackgroundAgentCompleted'
               AND json_extract(event_json, '$.BackgroundAgentCompleted.agent_id') IN ({LAUNCHED})"
        )),
    }
}

impl EventStore {
    /// The plan the strip shows: `None` once a later clear, agent switch, or
    /// matching removal dropped it, as `AcpState` folds them.
    pub fn latest_plan(&self, session_id: &str) -> Option<Plan> {
        let conn = self.conn();
        let (seq, json) =
            events::latest_by_discriminant(&conn, &self.schema, session_id, "PlanUpdated")?;
        let Event::PlanUpdated { plan } = decode_logged(&json, session_id, "latest_plan")? else {
            return None;
        };
        let dropped = logged(
            conn.query_row(
                LATER_PLAN_DROP_SQL,
                params![session_id, seq as i64, plan.plan_id],
                |row| row.get::<_, bool>(0),
            ),
            "latest_plan",
            session_id,
        )?;
        (!dropped).then_some(plan)
    }

    /// Latest advertised `(image, audio, embedded_context)` prompt capabilities.
    pub fn latest_prompt_capabilities(&self, session_id: &str) -> Option<(bool, bool, bool)> {
        let (_, json) = events::latest_by_discriminant(
            &self.conn(),
            &self.schema,
            session_id,
            "PromptCapabilities",
        )?;
        match decode_logged(&json, session_id, "latest_prompt_capabilities")? {
            Event::PromptCapabilities {
                image,
                audio,
                embedded_context,
                ..
            } => Some((image, audio, embedded_context)),
            _ => None,
        }
    }

    /// Latest `created_at` (ms) of a substantive event per session; lifecycle
    /// metadata does not reset the idle clock.
    pub fn last_event_at_for_sessions(&self, session_ids: &[String]) -> HashMap<String, i64> {
        if session_ids.is_empty() {
            return HashMap::new();
        }
        events::last_event_at_for_topics(
            &self.conn(),
            &self.schema,
            session_ids,
            NON_SUBSTANTIVE_EVENT_DISCRIMINANTS,
        )
    }

    /// The failed handoffs and repeated sends after `seq` of the prompts in `row_ids`, in order,
    /// each with the time it was stored.
    /// `None` when the read failed.
    pub fn handoffs_after(
        &self,
        session_id: &str,
        seq: u64,
        row_ids: &[&str],
    ) -> Option<Vec<(u64, Event, Option<Timestamp>)>> {
        let what = "handoffs_after";
        let sql = "SELECT seq, event_json, created_at FROM acp_events
             WHERE session_id = ?1 AND seq > ?2
               AND discriminant IN ('PromptHandoffFailed', 'UserPromptSent')
               AND coalesce(json_extract(event_json, '$.PromptHandoffFailed.row_id'),
                            json_extract(event_json, '$.UserPromptSent.prompt_id'))
                   IN (SELECT value FROM json_each(?3))
             ORDER BY seq";
        #[cfg(any(test, debug_assertions))]
        let sql = if self.handoffs_fail.load(std::sync::atomic::Ordering::SeqCst) {
            "SELECT injected"
        } else {
            sql
        };
        let row_ids = serde_json::json!(row_ids).to_string();
        let rows = self.reader().prepare(sql).and_then(|mut statement| {
            statement
                .query_map(params![session_id, seq as i64, row_ids], |row| {
                    Ok((
                        row.get::<_, i64>(0)? as u64,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()
        });
        let events = logged(rows, what, session_id)?.into_iter();
        let decoded = events.filter_map(|(seq, json, ms)| {
            let event = decode_logged(&json, session_id, what)?;
            Some((seq, event, Timestamp::from_millis(ms)))
        });
        Some(decoded.collect())
    }

    /// Text of the session's first `UserPromptSent`.
    pub fn first_user_prompt(&self, session_id: &str) -> Option<String> {
        let json: String = logged(
            self.conn()
                .query_row(
                    "SELECT event_json FROM acp_events
                     WHERE session_id = ?1
                       AND discriminant = 'UserPromptSent'
                     ORDER BY seq ASC
                     LIMIT 1",
                    params![session_id],
                    |row| row.get(0),
                )
                .optional(),
            "first_user_prompt query",
            session_id,
        )
        .flatten()?;
        match decode_logged(&json, session_id, "first_user_prompt")? {
            Event::UserPromptSent { text, .. } => Some(text),
            _ => None,
        }
    }

    /// The first prompt and the agent prose of its turn (up to the first
    /// `Stopped`, whatever the reason), capped at `max_agent_bytes`.
    pub fn first_turn_context(
        &self,
        session_id: &str,
        max_agent_bytes: usize,
    ) -> Option<(String, String)> {
        // Streamed, so the read ends with the first turn rather than loading the whole history.
        let conn = self.conn();
        let what = "first_turn_context";
        let mut stmt = logged(
            conn.prepare(
                "SELECT event_json FROM acp_events
                 WHERE session_id = ?1
                 ORDER BY seq ASC",
            ),
            what,
            session_id,
        )?;
        let rows = logged(
            stmt.query_map(params![session_id], |row| row.get::<_, String>(0)),
            what,
            session_id,
        )?;
        let mut first_prompt: Option<String> = None;
        let mut agent = String::new();
        for event in rows
            .filter_map(|row| row.ok())
            .filter_map(|json| decode_logged(&json, session_id, what))
        {
            match event {
                Event::UserPromptSent { text, .. } if first_prompt.is_none() => {
                    first_prompt = Some(text);
                }
                Event::AgentMessageChunk { text, .. }
                    if first_prompt.is_some() && agent.len() < max_agent_bytes =>
                {
                    agent.push_str(&text);
                }
                Event::Stopped { .. } if first_prompt.is_some() => break,
                _ => {}
            }
        }
        let first_prompt = first_prompt?;
        if agent.len() > max_agent_bytes {
            let mut end = max_agent_bytes;
            while !agent.is_char_boundary(end) {
                end -= 1;
            }
            agent.truncate(end);
        }
        Some((first_prompt, agent))
    }

    /// The newest turn that ended with `Stopped { prompt_complete }`: the agent prose after
    /// the previous turn end (`Stopped` or `AgentStartupError`) up to that one, keeping at
    /// most about `max_bytes` from its end. `truncated` is set when text was left out or the
    /// start of the turn may have been pruned. `Some(None)` when no turn completed cleanly, `None` when a
    /// query or a row decode failed.
    pub fn last_completed_turn(
        &self,
        session_id: &str,
        max_bytes: usize,
    ) -> Option<Option<CompletedTurn>> {
        let what = "last_completed_turn";
        let conn = self.conn();
        let end: Option<(i64, i64)> = logged(
            conn.query_row(
                "SELECT seq, created_at FROM acp_events
                 WHERE session_id = ?1
                   AND discriminant = 'Stopped'
                   AND json_extract(event_json, '$.Stopped.reason') = 'prompt_complete'
                 ORDER BY seq DESC
                 LIMIT 1",
                params![session_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional(),
            what,
            session_id,
        )?;
        let Some((end_seq, end_at_ms)) = end else {
            return Some(None);
        };
        let boundary: Option<i64> = logged(
            conn.query_row(
                "SELECT MAX(seq) FROM acp_events
                 WHERE session_id = ?1
                   AND discriminant IN ('Stopped', 'AgentStartupError')
                   AND seq < ?2",
                params![session_id, end_seq],
                |row| row.get::<_, Option<i64>>(0),
            ),
            what,
            session_id,
        )?;
        let start_seq = boundary.unwrap_or(0);
        // Seqs are contiguous, so a hole means retention removed rows (pinned events survive).
        let kept: i64 = logged(
            conn.query_row(
                "SELECT COUNT(*) FROM acp_events
                 WHERE session_id = ?1 AND seq > ?2 AND seq < ?3",
                params![session_id, start_seq, end_seq],
                |row| row.get(0),
            ),
            what,
            session_id,
        )?;
        let mut truncated = kept < end_seq - start_seq - 1;
        let mut stmt = logged(
            conn.prepare(
                "SELECT seq, event_json FROM acp_events
                 WHERE session_id = ?1
                   AND discriminant IN ('AgentMessageChunk', 'PromptHandoffFailed')
                   AND seq > ?2 AND seq < ?3
                 ORDER BY seq DESC",
            ),
            what,
            session_id,
        )?;
        let rows = logged(
            stmt.query_map(params![session_id, start_seq, end_seq], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            }),
            what,
            session_id,
        )?;
        // Newest first, stopping once the cap is covered.
        let mut window: Vec<(i64, Option<(String, Option<String>)>)> = Vec::new();
        let mut bytes = 0usize;
        for row in rows {
            if bytes > max_bytes {
                truncated = true;
                break;
            }
            let (seq, json) = logged(row, what, session_id)?;
            let chunk = match decode_logged(&json, session_id, what)? {
                Event::AgentMessageChunk { text, message_id } => Some((text, message_id)),
                _ => None,
            };
            bytes += chunk.as_ref().map_or(0, |(text, _)| text.len());
            window.push((seq, chunk));
        }
        window.reverse();
        // As the transcript does: any other event but a failed handoff or a changed id
        // starts a new message, and a chunk without an id joins the open one.
        let mut text = String::new();
        let mut prev_seq: Option<i64> = None;
        let mut last_message_id: Option<String> = None;
        for (seq, chunk) in window {
            let Some((chunk, message_id)) = chunk else {
                if prev_seq == Some(seq - 1) {
                    prev_seq = Some(seq);
                }
                continue;
            };
            let id_changed =
                message_id.is_some() && last_message_id.is_some() && last_message_id != message_id;
            if !text.is_empty() && (id_changed || prev_seq.is_some_and(|p| seq != p + 1)) {
                text.push_str("\n\n");
            }
            if message_id.is_some() {
                last_message_id = message_id;
            }
            prev_seq = Some(seq);
            text.push_str(&chunk);
        }
        Some(Some(CompletedTurn {
            end_seq: end_seq as u64,
            end_at_ms,
            text,
            truncated,
        }))
    }

    /// When the newest turn ending after `after_seq` finished cleanly with model output (usage,
    /// thinking or a tool call): proof its account served a request. A local command that ends
    /// a turn without reaching the model is no such proof.
    pub fn model_turn_completed_after(&self, session_id: &str, after_seq: u64) -> Option<i64> {
        logged(
            self.conn()
                .query_row(
                    "SELECT e.created_at FROM acp_events e
                     WHERE e.session_id = ?1 AND e.seq > ?2 AND e.discriminant = 'Stopped'
                       AND json_extract(e.event_json, '$.Stopped.reason')
                           IN ('prompt_complete', 'inferred_prompt_complete')
                       AND EXISTS(
                         SELECT 1 FROM acp_events w
                         WHERE w.session_id = ?1 AND w.seq < e.seq
                           AND w.discriminant IN ('UsageUpdated', 'AgentThoughtChunk', 'ToolCallStarted')
                           AND w.seq > COALESCE((
                             SELECT MAX(b.seq) FROM acp_events b
                             WHERE b.session_id = ?1 AND b.seq < e.seq
                               AND b.discriminant IN ('Stopped', 'AgentStartupError')), 0))
                     ORDER BY e.seq DESC LIMIT 1",
                    params![session_id, after_seq as i64],
                    |row| row.get::<_, i64>(0),
                )
                .optional(),
            "model_turn_completed_after",
            session_id,
        )
        .flatten()
    }

    /// Nonces of `ApprovalRequested` events with no later `ApprovalResolved`.
    pub fn unresolved_approval_nonces(&self, session_id: &str) -> Vec<Nonce> {
        query_strings(
            &self.conn(),
            "SELECT json_extract(event_json, '$.ApprovalRequested.approval.nonce') AS nonce
             FROM acp_events
             WHERE session_id = ?1
               AND discriminant = 'ApprovalRequested'
               AND json_extract(event_json, '$.ApprovalRequested.approval.nonce') NOT IN (
                   SELECT json_extract(event_json, '$.ApprovalResolved.nonce')
                   FROM acp_events
                   WHERE session_id = ?1
                     AND discriminant = 'ApprovalResolved'
               )
             ORDER BY seq ASC",
            "unresolved_approval_nonces",
            session_id,
        )
        .into_iter()
        .map(Nonce)
        .collect()
    }

    /// Agent ids of `BackgroundAgentLaunched` events with no later
    /// `BackgroundAgentCompleted`. Read from the durable log rather than the
    /// control cache, which may be cold for a session no reader has hydrated
    /// since a daemon restart, so a dying worker's teardown can detach
    /// sub-agents its tailer will never report on again (#4001).
    pub fn unresolved_background_agent_ids(&self, session_id: &str) -> Vec<String> {
        query_strings(
            &self.conn(),
            &format!(
                "SELECT json_extract(event_json, '$.BackgroundAgentLaunched.agent_id') AS agent_id\
                 {UNRESOLVED_BACKGROUND_AGENT_WHERE}"
            ),
            "unresolved_background_agent_ids",
            session_id,
        )
    }

    /// Task ids of `BackgroundTaskStarted` events with no later
    /// `BackgroundTaskFinished`, and of armed monitors, for the same dead-worker detach as
    /// [`Self::unresolved_background_agent_ids`].
    pub fn unresolved_background_task_ids(&self, session_id: &str) -> Vec<String> {
        let conn = self.conn();
        [UNRESOLVED_BACKGROUND_TASKS_SQL, ARMED_MONITOR_TASKS_SQL]
            .iter()
            .flat_map(|sql| query_strings(&conn, sql, "unresolved_background_task_ids", session_id))
            .collect()
    }

    /// Run ids of `WorkflowRunStarted` events with no later
    /// `WorkflowRunFinished`; a repeated start is a lease renewal, not a run.
    pub fn unresolved_workflow_run_ids(&self, session_id: &str) -> Vec<String> {
        query_strings(
            &self.conn(),
            UNRESOLVED_WORKFLOW_RUNS_SQL,
            "unresolved_workflow_run_ids",
            session_id,
        )
    }

    /// Subagents whose latest snapshot is still working, for the dead-worker
    /// close-out.
    pub fn open_subagents(&self, session_id: &str) -> Vec<SubagentRecord> {
        query_strings(
            &self.conn(),
            OPEN_SUBAGENTS_SQL,
            "open_subagents",
            session_id,
        )
        .iter()
        .filter_map(
            |json| match decode_logged(json, session_id, "open_subagents")? {
                Event::SubagentUpdated { subagent, .. } => Some(subagent),
                _ => None,
            },
        )
        .collect()
    }

    /// The session's working subagents, oldest first, for the session list.
    pub fn active_subagents(&self, session_id: &str) -> Vec<SubagentRecord> {
        query_strings(
            &self.conn(),
            ACTIVE_SUBAGENTS_SQL,
            "active_subagents",
            session_id,
        )
        .iter()
        .filter_map(
            |json| match decode_logged(json, session_id, "active_subagents")? {
                Event::SubagentUpdated { subagent, .. } => Some(subagent),
                _ => None,
            },
        )
        .collect()
    }

    /// Each subagent's latest snapshot, oldest first, for a fork of ACP session `fork_from`.
    pub fn latest_subagents(
        &self,
        session_id: &str,
        fork_from: &str,
    ) -> rusqlite::Result<Vec<SubagentRecord>> {
        let rows = try_query_strings(
            &self.conn(),
            LATEST_SUBAGENTS_SQL,
            params![session_id, fork_from],
        )?;
        // A row that does not decode to its indexed kind fails the read, so a fork never
        // copies a short roster.
        let failure = |error: Box<dyn std::error::Error + Send + Sync>| {
            rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, error)
        };
        rows.iter()
            .map(|json| match serde_json::from_str(json) {
                Ok(Event::SubagentUpdated { subagent, .. }) => Ok(subagent),
                Ok(_) => Err(failure("a subagent row holds another event".into())),
                Err(error) => Err(failure(Box::new(error))),
            })
            .collect()
    }

    /// Every subagent the log holds, with the parent of its latest snapshot, so a
    /// `session/load` replay leaves them as logged.
    pub fn logged_subagent_parents(&self, session_id: &str) -> HashMap<String, String> {
        let what = "logged_subagent_parents";
        let conn = self.conn();
        let Some(mut stmt) = logged(
            conn.prepare_cached(LOGGED_SUBAGENT_PARENTS_SQL),
            what,
            session_id,
        ) else {
            return HashMap::new();
        };
        let rows = stmt.query_map(params![session_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        });
        logged(rows, what, session_id)
            .map(|rows| rows.filter_map(|r| r.ok()).collect())
            .unwrap_or_default()
    }

    /// `None` when the query failed.
    fn has_open_subagent(&self, session_id: &str) -> Option<bool> {
        logged(
            self.conn()
                .prepare_cached(OPEN_SUBAGENTS_SQL)
                .and_then(|mut statement| statement.exists(params![session_id])),
            "has_open_subagent",
            session_id,
        )
    }

    pub fn has_unresolved_background_tasks(&self, session_id: &str) -> bool {
        self.try_has_unresolved_background_tasks(session_id)
            .unwrap_or(false)
    }

    /// `None` when the query failed.
    fn try_has_unresolved_background_tasks(&self, session_id: &str) -> Option<bool> {
        logged(
            self.conn()
                .prepare_cached(UNRESOLVED_BACKGROUND_TASKS_SQL)
                .and_then(|mut statement| statement.exists(params![session_id])),
            "has_unresolved_background_tasks",
            session_id,
        )
    }

    /// `None` when the query failed.
    fn try_has_unresolved_workflow_runs(&self, session_id: &str) -> Option<bool> {
        logged(
            self.conn()
                .prepare_cached(UNRESOLVED_WORKFLOW_RUNS_SQL)
                .and_then(|mut statement| statement.exists(params![session_id])),
            "has_unresolved_workflow_runs",
            session_id,
        )
    }

    /// Unresolved background tasks and armed monitors.
    pub fn unresolved_background_task_launches(
        &self,
        session_id: &str,
    ) -> Vec<BackgroundTaskLaunch> {
        let conn = self.conn();
        let mut launches = task_launches(&conn, UNRESOLVED_BACKGROUND_TASKS_SQL, false, session_id);
        launches.extend(task_launches(
            &conn,
            ARMED_MONITOR_TASKS_SQL,
            true,
            session_id,
        ));
        for launch in &mut launches {
            if let Some(workflow) = &launch.workflow {
                launch.workflow_agents = workflow_agents(&conn, session_id, &workflow.run_id);
            }
        }
        launches
    }

    /// The same rows as [`Self::unresolved_background_agent_ids`], carrying
    /// the transcript path a resumed tailer needs. `Supervisor::attach` uses
    /// it to resume tracking a sub-agent that survived the restart instead of
    /// detaching it.
    pub fn unresolved_background_agent_launches(
        &self,
        session_id: &str,
    ) -> Vec<UnresolvedBackgroundAgentLaunch> {
        let conn = self.conn();
        let what = "unresolved_background_agent_launches";
        let sql = format!(
            "SELECT json_extract(event_json, '$.BackgroundAgentLaunched.agent_id'),\
                    json_extract(event_json, '$.BackgroundAgentLaunched.output_file'),\
                    json_extract(event_json, '$.BackgroundAgentLaunched.workflow') IS NOT NULL,\
                    json_extract(event_json, '$.BackgroundAgentLaunched.tool_call_id')\
             {UNRESOLVED_BACKGROUND_AGENT_WHERE}"
        );
        let Some(mut stmt) = logged(conn.prepare(&sql), what, session_id) else {
            return Vec::new();
        };
        // A workflow's agents resume with their run's journal, which owns
        // their completion (see `acp::workflow_journal`).
        let rows = stmt.query_map(params![session_id], |row| {
            let launch = UnresolvedBackgroundAgentLaunch {
                agent_id: row.get(0)?,
                output_file: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                tool_call_id: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
            };
            Ok((!row.get::<_, bool>(2)?).then_some(launch))
        });
        logged(rows, what, session_id)
            .map(|rows| rows.filter_map(|r| r.ok().flatten()).collect())
            .unwrap_or_default()
    }

    /// Full payloads of unresolved approval requests, in request order.
    pub fn pending_approval_requests(&self, session_id: &str) -> Vec<Approval> {
        query_strings(
            &self.conn(),
            "SELECT event_json
             FROM acp_events
             WHERE session_id = ?1
               AND discriminant = 'ApprovalRequested'
               AND json_extract(event_json, '$.ApprovalRequested.approval.nonce') NOT IN (
                   SELECT json_extract(event_json, '$.ApprovalResolved.nonce')
                   FROM acp_events
                   WHERE session_id = ?1
                     AND discriminant = 'ApprovalResolved'
               )
             ORDER BY seq ASC",
            "pending_approval_requests",
            session_id,
        )
        .iter()
        .filter_map(
            |json| match decode_logged(json, session_id, "pending_approval_requests")? {
                Event::ApprovalRequested { approval } => Some(approval),
                _ => None,
            },
        )
        .collect()
    }

    /// Whether a turn ended (`Stopped` or `AgentStartupError`) after `seq`. `None` when the
    /// query failed.
    pub fn turn_ended_after(&self, session_id: &str, seq: u64) -> Option<bool> {
        logged(
            self.conn().query_row(
                "SELECT EXISTS (
                     SELECT 1 FROM acp_events
                     WHERE session_id = ?1
                       AND seq > ?2
                       AND discriminant IN ('Stopped', 'AgentStartupError'))",
                params![session_id, seq as i64],
                |row| row.get::<_, bool>(0),
            ),
            "turn_ended_after query",
            session_id,
        )
    }

    /// Nonces of `ElicitationRequested` events with no matching `ElicitationResolved`.
    pub fn unresolved_elicitation_nonces(&self, session_id: &str) -> Vec<Nonce> {
        query_strings(
            &self.conn(),
            "SELECT json_extract(event_json, '$.ElicitationRequested.elicitation.nonce') AS nonce
             FROM acp_events
             WHERE session_id = ?1
               AND discriminant = 'ElicitationRequested'
               AND json_extract(event_json, '$.ElicitationRequested.elicitation.nonce') NOT IN (
                   SELECT json_extract(event_json, '$.ElicitationResolved.nonce')
                   FROM acp_events
                   WHERE session_id = ?1
                     AND discriminant = 'ElicitationResolved'
               )",
            "unresolved_elicitation_nonces",
            session_id,
        )
        .into_iter()
        .map(Nonce)
        .collect()
    }

    /// Turn output after the latest `Stopped`: a turn the agent started itself
    /// (a Monitor or background finish woke it), which opens with no
    /// `UserPromptSent`. The between-prompt watchdog ends such a turn with a
    /// `Stopped` once it goes quiet.
    pub fn has_open_agent_turn(&self, session_id: &str) -> Option<bool> {
        logged(
            self.conn().query_row(
                "SELECT EXISTS (
                     SELECT 1 FROM acp_events
                     WHERE session_id = ?1
                       AND discriminant IN ('AgentMessageChunk', 'AgentThoughtChunk', 'ToolCallStarted', 'ThinkingStarted')
                       AND seq > COALESCE((SELECT MAX(seq) FROM acp_events
                                           WHERE session_id = ?1
                                             AND discriminant = 'Stopped'), 0))",
                params![session_id],
                |row| row.get::<_, bool>(0),
            ),
            "has_open_agent_turn query",
            session_id,
        )
    }

    /// True while a turn is open: an in-flight prompt, background work, or a turn
    /// the agent started itself. `None` when a query failed, which callers that
    /// would stop live work must read as busy.
    pub fn has_open_turn(&self, session_id: &str) -> Option<bool> {
        if self.try_in_flight_turn(session_id)? {
            return Some(true);
        }
        self.has_open_agent_turn(session_id)
    }

    /// True while the agent process holds work a replacement would lose: an open
    /// turn, a working subagent, or a recent background finish the agent has not
    /// yet answered with a turn. `None` when a query failed.
    pub fn holds_live_work(&self, session_id: &str) -> Option<bool> {
        if self.has_open_turn(session_id)? || self.has_open_subagent(session_id)? {
            return Some(true);
        }
        self.has_unhandled_finish(session_id)
    }

    /// A background task or agent finished after the latest `Stopped`, so the
    /// agent's follow-up turn is still pending. Old finishes expire so a turn
    /// that never came cannot hold the runner forever.
    fn has_unhandled_finish(&self, session_id: &str) -> Option<bool> {
        let stale_cutoff =
            crate::time::Timestamp::now().as_millis() - BACKGROUND_AGENT_STALE_AFTER_MS;
        logged(
            self.conn().query_row(
                "SELECT EXISTS (
                     SELECT 1 FROM acp_events
                     WHERE session_id = ?1
                       AND discriminant IN ('BackgroundTaskFinished', 'BackgroundAgentCompleted')
                       AND created_at >= ?2
                       AND seq > COALESCE((SELECT MAX(seq) FROM acp_events
                                           WHERE session_id = ?1
                                             AND discriminant = 'Stopped'), 0))",
                params![session_id, stale_cutoff],
                |row| row.get::<_, bool>(0),
            ),
            "has_unhandled_finish query",
            session_id,
        )
    }

    /// `Some(None)` when no prompt exists, `None` when a query failed.
    fn latest_prompt_state(&self, session_id: &str) -> Option<Option<bool>> {
        let conn = self.conn();
        let prompt_seq = logged(
            conn.query_row(
                "SELECT MAX(seq) FROM acp_events
                 WHERE session_id = ?1
                   AND discriminant = 'UserPromptSent'",
                params![session_id],
                |row| row.get::<_, Option<i64>>(0),
            ),
            "main_turn_state prompt query",
            session_id,
        )?;
        let Some(prompt_seq) = prompt_seq else {
            return Some(None);
        };
        let terminator = logged(
            conn.query_row(
                "SELECT MIN(seq) FROM acp_events
                 WHERE session_id = ?1
                   AND seq > ?2
                   AND discriminant IN ('Stopped', 'AgentStartupError')",
                params![session_id, prompt_seq],
                |row| row.get::<_, Option<i64>>(0),
            ),
            "main_turn_state terminator query",
            session_id,
        )?;
        Some(Some(terminator.is_none()))
    }

    /// True while a main turn, background task, workflow run, or recently reporting background agent is open.
    pub fn has_in_flight_turn(&self, session_id: &str) -> bool {
        self.try_in_flight_turn(session_id).unwrap_or(false)
    }

    /// [`Self::has_in_flight_turn`], or `None` when any constituent query failed.
    pub fn try_in_flight_turn(&self, session_id: &str) -> Option<bool> {
        if self.try_has_unresolved_background_tasks(session_id)?
            || self.try_has_unresolved_workflow_runs(session_id)?
        {
            return Some(true);
        }
        match self.latest_prompt_state(session_id)? {
            None => return Some(false),
            Some(true) => return Some(true),
            Some(false) => {}
        }
        let conn = self.conn();
        let stale_cutoff =
            crate::time::Timestamp::now().as_millis() - BACKGROUND_AGENT_STALE_AFTER_MS;
        let bg_in_flight: i64 = logged(
            conn.query_row(
                IN_FLIGHT_BACKGROUND_AGENT_SQL,
                params![session_id, stale_cutoff],
                |row| row.get(0),
            ),
            "has_in_flight_turn bg-agent query",
            session_id,
        )?;
        Some(bg_in_flight > 0)
    }

    /// The agent text of the open turn when that turn has no prompt and ran no
    /// tool, else `None`.
    pub fn agent_turn_sole_text(&self, session_id: &str) -> Option<String> {
        let rows = query_strings(
            &self.conn(),
            "SELECT event_json FROM acp_events
             WHERE session_id = ?1
               AND seq > (SELECT IFNULL(MAX(seq), 0) FROM acp_events
                          WHERE session_id = ?1
                            AND discriminant IN ('Stopped', 'AgentStartupError'))
               AND discriminant IN ('UserPromptSent', 'UserDiffCommentsPrompt',
                                    'ToolCallStarted', 'AgentMessageChunk')
             ORDER BY seq ASC",
            "agent_turn_sole_text",
            session_id,
        );
        let mut text = String::new();
        for json in rows {
            match decode_logged(&json, session_id, "agent_turn_sole_text")? {
                Event::AgentMessageChunk { text: chunk, .. } => text.push_str(&chunk),
                _ => return None,
            }
        }
        (!text.is_empty()).then_some(text)
    }

    /// Read the inputs the terminal-repair pass decides on.
    pub fn terminal_repair_probe(&self, session_id: &str) -> Option<TerminalRepairProbe> {
        let conn = self.conn();
        let latest_seq = logged(
            conn.query_row(
                "SELECT MAX(seq) FROM acp_events WHERE session_id = ?1",
                params![session_id],
                |row| row.get::<_, Option<i64>>(0),
            ),
            "terminal_repair_probe latest seq",
            session_id,
        )
        .flatten()?;
        let placeholders = std::iter::repeat_n("?", NON_SUBSTANTIVE_EVENT_DISCRIMINANTS.len())
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "SELECT activity.event_json, activity.created_at, (
                    SELECT started.event_json FROM acp_events AS started
                    WHERE started.session_id = activity.session_id
                      AND started.discriminant = 'TurnStarted'
                      AND started.seq < activity.seq
                    ORDER BY started.seq DESC LIMIT 1
                 )
                 FROM acp_events AS activity
                 WHERE activity.session_id = ? AND activity.discriminant NOT IN ({placeholders})
                 ORDER BY activity.seq DESC
                 LIMIT 1"
        );
        let bind =
            std::iter::once(session_id).chain(NON_SUBSTANTIVE_EVENT_DISCRIMINANTS.iter().copied());
        let (json, substantive_at_ms, start): (String, i64, Option<String>) = logged(
            conn.query_row(&sql, rusqlite::params_from_iter(bind), |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .optional(),
            "terminal_repair_probe substantive event",
            session_id,
        )
        .flatten()?;
        let owner = match start
            .as_deref()
            .and_then(|json| decode_logged(json, session_id, "terminal_repair_probe turn start"))
        {
            Some(Event::TurnStarted {
                generation,
                ordinal,
            }) => Some(TurnIdentity {
                generation,
                ordinal,
            }),
            _ => None,
        };
        Some(TerminalRepairProbe {
            latest_seq: latest_seq as u64,
            substantive: decode_logged(&json, session_id, "terminal_repair_probe")?,
            substantive_at_ms,
            owner,
        })
    }

    /// True when the current turn epoch has a `ToolCallStarted` with no
    /// matching `ToolCallCompleted`. Fails closed (true) on a query error.
    pub fn has_open_tool_call_in_epoch(&self, session_id: &str) -> bool {
        let conn = self.conn();
        let epoch_start: i64 = logged(
            conn.query_row(
                "SELECT MAX(seq) FROM acp_events
                 WHERE session_id = ?1
                   AND discriminant IN ('Stopped', 'AgentStartupError')",
                params![session_id],
                |row| row.get::<_, Option<i64>>(0),
            ),
            "has_open_tool_call_in_epoch epoch query",
            session_id,
        )
        .flatten()
        .unwrap_or(0);
        logged(
            conn.query_row(
                "SELECT 1 FROM acp_events
                 WHERE session_id = ?1
                   AND seq > ?2
                   AND discriminant = 'ToolCallStarted'
                   AND json_extract(event_json, '$.ToolCallStarted.tool_call.id') NOT IN (
                       SELECT json_extract(event_json, '$.ToolCallCompleted.tool_call_id')
                         FROM acp_events
                        WHERE session_id = ?1
                          AND seq > ?2
                          AND discriminant = 'ToolCallCompleted'
                          -- `x NOT IN (a, NULL)` is NULL, which would hide every open call.
                          AND json_extract(event_json, '$.ToolCallCompleted.tool_call_id') IS NOT NULL
                   )
                 LIMIT 1",
                params![session_id, epoch_start],
                |row| row.get::<_, i64>(0),
            )
            .optional(),
            "has_open_tool_call_in_epoch",
            session_id,
        )
        .is_none_or(|open| open.is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;
    use crate::acp::approvals::ApprovalDecision;
    use crate::acp::state::{BackgroundAgentStatus, WorkflowLaunch};

    fn task_started(id: &str, workflow: bool) -> Event {
        Event::BackgroundTaskStarted {
            task_id: id.into(),
            tool_call_id: None,
            description: Some("make build".into()),
            workflow: workflow.then(|| WorkflowLaunch {
                run_id: format!("run-{id}"),
                name: "drafts".into(),
                summary: None,
                transcript_dir: String::new(),
            }),
            started_at: None,
        }
    }

    fn task_finished(id: &str) -> Event {
        Event::BackgroundTaskFinished {
            task_id: id.into(),
            status: None,
            exit_code: None,
            ended_at: None,
        }
    }

    fn empty_state() -> crate::acp::state::AcpState {
        use crate::acp::state::{AcpSessionId, AcpState, AgentName};
        AcpState::new(AcpSessionId("s-1".into()), AgentName("claude".into()), None)
    }

    fn fold_log(store: &EventStore) -> crate::acp::state::AcpState {
        let mut state = empty_state();
        for (seq, event) in store.replay_from("s-1", 0) {
            state.apply_event(seq, event).unwrap();
        }
        state
    }

    #[test]
    fn has_in_flight_turn_follows_the_latest_prompt_and_background_agents() {
        let (_tmp, store) = open_store(1000);
        let progress = |agent_id: &str| Event::BackgroundAgentProgress {
            agent_id: agent_id.into(),
            status: BackgroundAgentStatus::Running,
            tool_count: 1,
            tools: Vec::new(),
            last_tool: None,
            last_text: None,
            at: crate::time::Timestamp::now(),
        };
        let startup_error = Event::startup_error("boom");
        // (events, in flight)
        let cases = [
            (vec![], false),
            (vec![user_prompt("go"), agent_chunk("thinking")], true),
            (
                vec![
                    user_prompt("go"),
                    agent_chunk("done"),
                    stopped("prompt_complete"),
                ],
                false,
            ),
            (vec![user_prompt("go"), startup_error], false),
            (
                vec![
                    user_prompt("first"),
                    stopped("prompt_complete"),
                    user_prompt("second"),
                    agent_chunk("mid"),
                ],
                true,
            ),
            (
                vec![
                    user_prompt("go"),
                    stopped("prompt_complete"),
                    progress("bg-1"),
                ],
                true,
            ),
        ];
        for (i, (events, in_flight)) in cases.into_iter().enumerate() {
            let id = format!("s-{i}");
            record_from(&store, &id, 1, events);
            assert_eq!(store.has_in_flight_turn(&id), in_flight, "case {i}");
        }

        let completed = Event::BackgroundAgentCompleted {
            agent_id: "bg-1".into(),
            status: BackgroundAgentStatus::Completed,
            tools: Vec::new(),
            result: None,
            warning: None,
            ended_at: crate::time::Timestamp::now(),
        };
        store.record("s-5", 4, &completed).unwrap();
        assert!(
            !store.has_in_flight_turn("s-5"),
            "completion drains the turn"
        );

        record_from(
            &store,
            "stale",
            1,
            [user_prompt("go"), stopped("prompt_complete")],
        );
        let stale_at =
            crate::time::Timestamp::now().as_millis() - (BACKGROUND_AGENT_STALE_AFTER_MS + 60_000);
        store
            .record_at("stale", 3, &progress("bg-1"), stale_at)
            .unwrap();
        assert!(
            !store.has_in_flight_turn("stale"),
            "a silent background agent is gone"
        );

        let stale_launch_at =
            crate::time::Timestamp::now().as_millis() - (BACKGROUND_AGENT_STALE_AFTER_MS + 60_000);
        record_from(
            &store,
            "stale-launch",
            1,
            [user_prompt("go"), stopped("prompt_complete")],
        );
        store
            .record_at(
                "stale-launch",
                3,
                &bg_launched("bg-stale", "/tmp/bg-stale.jsonl"),
                stale_launch_at,
            )
            .unwrap();
        assert!(
            !store.has_in_flight_turn("stale-launch"),
            "an old launch without recent progress is stale"
        );

        record_from(
            &store,
            "recent-progress",
            1,
            [user_prompt("go"), stopped("prompt_complete")],
        );
        store
            .record_at(
                "recent-progress",
                3,
                &bg_launched("bg-recent", "/tmp/bg-recent.jsonl"),
                stale_launch_at,
            )
            .unwrap();
        store
            .record_at(
                "recent-progress",
                4,
                &progress("bg-recent"),
                crate::time::Timestamp::now().as_millis(),
            )
            .unwrap();
        assert!(
            store.has_in_flight_turn("recent-progress"),
            "recent progress keeps an old launch in flight"
        );
    }

    #[test]
    fn a_background_finish_holds_live_work_until_the_agent_answers() {
        let (_tmp, store) = open_store(1000);
        let started = Event::BackgroundTaskStarted {
            task_id: "t".into(),
            tool_call_id: None,
            description: Some("sleep".into()),
            workflow: None,
            started_at: None,
        };
        let finished = Event::BackgroundTaskFinished {
            task_id: "t".into(),
            status: None,
            exit_code: None,
            ended_at: None,
        };
        let run_started = Event::WorkflowRunStarted {
            run_id: "w".into(),
            started_at: None,
        };
        let run_finished = Event::WorkflowRunFinished { run_id: "w".into() };
        // (events, holds live work)
        let cases = [
            (vec![], false),
            (vec![user_prompt("go"), stopped("prompt_complete")], false),
            (
                vec![
                    user_prompt("go"),
                    run_started.clone(),
                    stopped("prompt_complete"),
                ],
                true,
            ),
            (
                vec![
                    user_prompt("go"),
                    run_started,
                    stopped("prompt_complete"),
                    run_finished,
                ],
                false,
            ),
            (
                vec![
                    user_prompt("go"),
                    started.clone(),
                    stopped("prompt_complete"),
                    finished.clone(),
                ],
                true,
            ),
            (
                vec![
                    user_prompt("go"),
                    started,
                    stopped("prompt_complete"),
                    finished,
                    agent_chunk("done"),
                    stopped("prompt_complete"),
                ],
                false,
            ),
        ];
        for (i, (events, holds)) in cases.into_iter().enumerate() {
            let id = format!("s-{i}");
            record_from(&store, &id, 1, events);
            assert_eq!(store.holds_live_work(&id), Some(holds), "case {i}");
        }
    }

    /// A child's latest snapshot decides; a switch drops the old agent's children.
    #[test]
    fn a_working_child_holds_live_work_until_it_idles() {
        use crate::acp::state::SubagentState;
        let (_tmp, store) = open_store(1000);
        let child = |id: &str, state| Event::SubagentUpdated {
            subagent: SubagentRecord {
                session_id: id.into(),
                parent_session_id: "root".into(),
                parent_tool_call_id: Some("msg-1".into()),
                title: None,
                description: None,
                state,
                stop_reason: None,
                error: None,
                cancel_capable: true,
                model: None,
                background: true,
                runs: 0,
            },
            at: crate::time::Timestamp::now(),
        };
        let switched = Event::AgentSwitched {
            from: "claude".into(),
            to: "codex".into(),
            reason: "user".into(),
        };
        let root_done = || [user_prompt("go"), stopped("end_turn")];
        // (events after the root's terminal, holds live work)
        let cases = [
            (vec![child("a", SubagentState::Running)], true),
            (vec![child("a", SubagentState::RequiresAction)], true),
            (vec![child("a", SubagentState::Unknown)], false),
            (
                vec![
                    child("a", SubagentState::Running),
                    child("a", SubagentState::Idle),
                ],
                false,
            ),
            (
                vec![
                    child("a", SubagentState::Running),
                    child("b", SubagentState::Idle),
                ],
                true,
            ),
            (vec![child("a", SubagentState::Running), switched], false),
        ];
        for (i, (events, holds)) in cases.into_iter().enumerate() {
            let id = format!("c-{i}");
            record_from(&store, &id, 1, root_done().into_iter().chain(events));
            assert_eq!(store.holds_live_work(&id), Some(holds), "case {i}");
        }
    }

    /// A fork copies each child's latest snapshot, oldest first, from after the last switch or clear.
    #[test]
    fn latest_subagents_are_one_snapshot_per_child_after_the_last_switch_or_clear() {
        use crate::acp::state::SubagentState;
        let (_tmp, store) = open_store(1000);
        let child = |id: &str, state| Event::SubagentUpdated {
            subagent: SubagentRecord {
                session_id: id.into(),
                parent_session_id: "root".into(),
                parent_tool_call_id: None,
                title: None,
                description: None,
                state,
                stop_reason: None,
                error: None,
                cancel_capable: true,
                model: None,
                background: false,
                runs: 0,
            },
            at: crate::time::Timestamp::now(),
        };
        let switched = Event::AgentSwitched {
            from: "claude".into(),
            to: "codex".into(),
            reason: "user".into(),
        };
        let assigned = Event::AcpSessionAssigned {
            acp_session_id: "acp-1".into(),
        };
        record_from(
            &store,
            "parent",
            1,
            [
                child("old", SubagentState::Idle),
                switched,
                assigned.clone(),
                child("a", SubagentState::Running),
                child("b", SubagentState::Idle),
                child("a", SubagentState::Idle),
            ],
        );
        let latest: Vec<_> = store
            .latest_subagents("parent", "acp-1")
            .unwrap()
            .into_iter()
            .map(|c| (c.session_id, c.state))
            .collect();
        assert_eq!(
            latest,
            [
                ("a".to_string(), SubagentState::Idle),
                ("b".to_string(), SubagentState::Idle)
            ]
        );
        assert!(store.latest_subagents("other", "acp-1").unwrap().is_empty());
        // The logged parent is the latest snapshot's, as a later fork attempt stores it.
        let mut refork = child("a", SubagentState::Idle);
        if let Event::SubagentUpdated { subagent, .. } = &mut refork {
            subagent.parent_session_id = "fork-2".into();
        }
        record_from(&store, "parent", 7, [refork]);
        let parents = store.logged_subagent_parents("parent");
        assert_eq!(
            (parents.len(), parents["a"].as_str(), parents["b"].as_str()),
            (2, "fork-2", "root")
        );
        record_from(
            &store,
            "cleared",
            1,
            [
                child("before", SubagentState::Idle),
                Event::SessionCleared,
                assigned,
                child("after", SubagentState::Idle),
            ],
        );
        let ids: Vec<_> = store
            .latest_subagents("cleared", "acp-1")
            .unwrap()
            .into_iter()
            .map(|c| c.session_id)
            .collect();
        assert_eq!(ids, ["after"]);
    }

    /// Children come back only while the parent's last assigned session is the one forked.
    #[test]
    fn latest_subagents_need_the_forked_conversation_to_be_current() {
        let (_tmp, store) = open_store(1000);
        let assigned = |id: &str| Event::AcpSessionAssigned {
            acp_session_id: id.into(),
        };
        let child = Event::SubagentUpdated {
            subagent: serde_json::from_value(serde_json::json!({
                "session_id": "c", "parent_session_id": "root", "state": "idle"
            }))
            .unwrap(),
            at: crate::time::Timestamp::now(),
        };
        let switched = Event::AgentSwitched {
            from: "claude".into(),
            to: "codex".into(),
            reason: "user".into(),
        };
        let cases = [
            (vec![assigned("acp-1"), child.clone()], 1),
            (vec![assigned("acp-2"), child.clone()], 0),
            (vec![assigned("acp-1"), child.clone(), assigned("acp-2")], 0),
            (
                vec![assigned("acp-1"), child.clone(), Event::SessionCleared],
                0,
            ),
            (vec![child.clone()], 0),
            // A switch publishes after its replacement's assignment.
            (vec![assigned("acp-1"), switched, child.clone()], 1),
        ];
        for (i, (events, expected)) in cases.into_iter().enumerate() {
            let id = format!("p-{i}");
            record_from(&store, &id, 1, events);
            let found = store.latest_subagents(&id, "acp-1").unwrap().len();
            assert_eq!(found, expected, "case {i}");
        }
    }

    /// A selected row that does not decode to a subagent snapshot fails the read instead of
    /// shortening it.
    #[test]
    fn latest_subagents_report_an_undecodable_row() {
        let wrong_type = r#"{"SubagentUpdated":{"subagent":{"session_id":"c","parent_session_id":"root","runs":"x"},"at":0}}"#;
        let other_variant = r#"{"AcpSessionAssigned":{"acp_session_id":"acp-1"}}"#;
        for json in [wrong_type, other_variant] {
            let (_tmp, store) = open_store(1000);
            let assigned = Event::AcpSessionAssigned {
                acp_session_id: "acp-1".into(),
            };
            record_from(&store, "parent", 1, [assigned]);
            store
                .conn()
                .execute(
                    "INSERT INTO acp_events (session_id, seq, event_json, created_at, discriminant)
                     VALUES ('parent', 2, ?1, 0, 'SubagentUpdated')",
                    params![json],
                )
                .unwrap();
            assert!(store.latest_subagents("parent", "acp-1").is_err(), "{json}");
        }
    }

    /// Only working children come back, in announcement order, without a
    /// subagent's own children.
    #[test]
    fn active_subagents_stay_in_announcement_order() {
        use crate::acp::state::SubagentState;
        let (_tmp, store) = open_store(1000);
        let child = |id: &str, state| Event::SubagentUpdated {
            subagent: SubagentRecord {
                session_id: id.into(),
                parent_session_id: "root".into(),
                parent_tool_call_id: None,
                title: None,
                description: None,
                state,
                stop_reason: None,
                error: None,
                cancel_capable: true,
                model: None,
                background: true,
                runs: 0,
            },
            at: crate::time::Timestamp::now(),
        };
        let ids = ["a", "b", "c"];
        let announced = ids.iter().map(|id| child(id, SubagentState::Running));
        let grandchild = match child("g", SubagentState::Running) {
            Event::SubagentUpdated { mut subagent, at } => {
                subagent.parent_session_id = "b".into();
                Event::SubagentUpdated { subagent, at }
            }
            other => other,
        };
        let events = announced.chain([
            grandchild,
            child("b", SubagentState::Idle),
            child("a", SubagentState::RequiresAction),
        ]);
        record_from(&store, "s", 1, events);
        let active = store.active_subagents("s");
        let got: Vec<_> = active.iter().map(|c| c.session_id.as_str()).collect();
        assert_eq!(got, ["a", "c"]);
        assert_eq!(active[0].state, SubagentState::RequiresAction);
    }

    /// An agent-initiated turn (a Monitor or background finish waking the
    /// agent) opens with no `UserPromptSent`, so only its own events show it.
    #[test]
    fn an_agent_initiated_turn_without_a_stop_is_open_work() {
        let (_tmp, store) = open_store(1000);
        let tool_call = || Event::ToolCallStarted {
            tool_call: crate::acp::state::ToolCall {
                id: "t".into(),
                name: "Bash".into(),
                kind: "execute".into(),
                args_preview: "{}".into(),
                prompt: None,
                started_at: crate::time::Timestamp::now(),
                parent_tool_call_id: None,
                memory_recall: None,
                tool_presentation: None,
                diffs: Vec::new(),
            },
        };
        // (events, open work)
        let cases = [
            (vec![user_prompt("go"), stopped("prompt_complete")], false),
            (
                vec![
                    user_prompt("go"),
                    stopped("prompt_complete"),
                    agent_chunk("woken"),
                    tool_call(),
                ],
                true,
            ),
            // Text thinking is the only output of a thought-only turn.
            (
                vec![
                    user_prompt("go"),
                    stopped("prompt_complete"),
                    Event::AgentThoughtChunk {
                        text: "hmm".into(),
                        message_id: None,
                    },
                ],
                true,
            ),
            (
                vec![
                    user_prompt("go"),
                    stopped("prompt_complete"),
                    agent_chunk("woken"),
                    tool_call(),
                    stopped("agent_idle"),
                ],
                false,
            ),
        ];
        for (i, (events, open)) in cases.into_iter().enumerate() {
            let id = format!("s-{i}");
            record_from(&store, &id, 1, events);
            assert_eq!(store.holds_live_work(&id), Some(open), "case {i}");
        }
    }

    /// A failed query is unknown, never "no live work": every aggregate that
    /// callers use to protect work reports `None`, and recovers afterwards.
    #[test]
    fn a_failed_query_is_unknown_not_idle() {
        let (_tmp, store) = open_store(1000);
        record_from(
            &store,
            "s",
            1,
            vec![user_prompt("go"), stopped("prompt_complete")],
        );
        assert_eq!(store.holds_live_work("s"), Some(false));

        store.test_set_unavailable(true);
        assert_eq!(store.try_in_flight_turn("s"), None);
        assert_eq!(store.has_open_agent_turn("s"), None);
        assert_eq!(store.has_open_turn("s"), None);
        assert_eq!(store.holds_live_work("s"), None);
        assert!(!store.has_in_flight_turn("s"), "the lossy bool stays false");

        store.test_set_unavailable(false);
        assert_eq!(store.holds_live_work("s"), Some(false));
    }

    #[test]
    fn unresolved_requests_and_background_launches_per_session() {
        use crate::acp::elicitations::{Elicitation, ElicitationOutcome};
        let (_tmp, store) = open_store(1000);
        let approval = |nonce: &str| Event::ApprovalRequested {
            approval: Approval {
                nonce: Nonce(nonce.into()),
                tool_call: tool_call("tc-1"),
                destructive: false,
                options: Vec::new(),
                choice: false,
                plan: None,
                requested_at: crate::time::Timestamp::now(),
                resolved: None,
            },
        };
        let elicitation = |nonce: &Nonce| Event::ElicitationRequested {
            elicitation: Elicitation {
                nonce: nonce.clone(),
                message: "Pick".into(),
                title: None,
                description: None,
                tool_call_id: None,
                kind: crate::acp::elicitations::ElicitationKind::Form {
                    questions: Vec::new(),
                },
                requested_at: crate::time::Timestamp::now(),
                resolved: None,
            },
        };
        let (e_a, e_b) = (Nonce::new(), Nonce::new());
        record_from(
            &store,
            "s-1",
            1,
            [
                approval("aaaa"),
                Event::ApprovalResolved {
                    nonce: Nonce("aaaa".into()),
                    decision: ApprovalDecision::Allow,
                },
                approval("bbbb"),
                approval("cccc"),
                elicitation(&e_a),
                elicitation(&e_b),
                Event::ElicitationResolved {
                    nonce: e_a,
                    outcome: ElicitationOutcome::Accepted,
                    answers: Vec::new(),
                },
            ],
        );
        assert_eq!(
            store.unresolved_approval_nonces("s-1"),
            [Nonce("bbbb".into()), Nonce("cccc".into())]
        );
        let pending: Vec<String> = store
            .pending_approval_requests("s-1")
            .into_iter()
            .map(|a| a.nonce.0)
            .collect();
        assert_eq!(pending, ["bbbb", "cccc"]);
        assert_eq!(store.unresolved_elicitation_nonces("s-1"), [e_b]);
        assert!(store.unresolved_approval_nonces("s-2").is_empty());
        assert!(store.unresolved_elicitation_nonces("s-2").is_empty());

        // A background launch with no matching completion is orphaned.
        let (_tmp, store) = open_store(1000);
        record_from(
            &store,
            "s-1",
            1,
            [
                bg_launched("bg-a", "/tmp/a.jsonl"),
                Event::BackgroundAgentCompleted {
                    agent_id: "bg-a".into(),
                    status: BackgroundAgentStatus::Completed,
                    tools: Vec::new(),
                    result: None,
                    warning: None,
                    ended_at: crate::time::Timestamp::now(),
                },
                bg_launched("bg-b", "/tmp/b.jsonl"),
                bg_launched("bg-c", ""),
            ],
        );

        assert_eq!(
            store.unresolved_background_agent_ids("s-1"),
            ["bg-b".to_string(), "bg-c".to_string()]
        );
        let launches: Vec<(String, String)> = store
            .unresolved_background_agent_launches("s-1")
            .into_iter()
            .map(|l| (l.agent_id, l.output_file))
            .collect();
        assert_eq!(
            launches,
            [
                ("bg-b".to_string(), "/tmp/b.jsonl".to_string()),
                ("bg-c".to_string(), String::new()),
            ]
        );
        assert!(store.unresolved_background_agent_ids("s-2").is_empty());
        assert!(store.unresolved_background_agent_launches("s-2").is_empty());

        // A completion row whose `agent_id` is not extractable must not blank
        // the whole scan: SQLite's `NOT IN` goes `NULL` once the subquery
        // yields one `NULL`. The store never writes such a row.
        store
            .record("s-3", 1, &bg_launched("bg-real-orphan", ""))
            .unwrap();
        store
            .conn()
            .execute(
                "INSERT INTO acp_events (session_id, seq, event_json, created_at, discriminant)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    "s-3",
                    2_i64,
                    "{\"BackgroundAgentCompleted\":{}}",
                    0_i64,
                    "BackgroundAgentCompleted",
                ],
            )
            .unwrap();

        assert_eq!(
            store.unresolved_background_agent_ids("s-3"),
            ["bg-real-orphan".to_string()],
            "an unextractable Completed row must not blank the whole scan"
        );
    }

    /// Retention must not erase the start of a long-running task (the open
    /// work could never be finished at teardown, and a cold fold would lose
    /// it) nor keep a start whose finish was pruned (it would read open).
    #[test]
    fn background_task_lifecycle_survives_the_retention_prune() {
        use crate::acp::state::{AcpSessionId, AcpState, AgentName};

        let (_tmp, store) = open_store(3);
        let task = |id: &str| Event::BackgroundTaskStarted {
            task_id: id.into(),
            tool_call_id: None,
            description: Some("sleep".into()),
            workflow: None,
            started_at: None,
        };
        let chunk = || Event::AgentMessageChunk {
            text: "x".into(),
            message_id: None,
        };
        let mut seq = 0;
        let mut record = |event: Event| {
            seq += 1;
            store.record("s-1", seq, &event).unwrap();
        };
        record(task("open"));
        record(task("done"));
        record(Event::BackgroundTaskFinished {
            task_id: "done".into(),
            status: None,
            exit_code: None,
            ended_at: None,
        });
        // An id reused after its finish: the second start is open and must
        // outlive the sweep that drops the completed first pair.
        record(task("reused"));
        record(Event::BackgroundTaskFinished {
            task_id: "reused".into(),
            status: None,
            exit_code: None,
            ended_at: None,
        });
        record(task("reused"));
        record(bg_launched("agent-open", ""));
        record(bg_launched("agent-done", ""));
        record(Event::BackgroundAgentCompleted {
            agent_id: "agent-done".into(),
            status: BackgroundAgentStatus::Completed,
            tools: Vec::new(),
            result: None,
            warning: None,
            ended_at: crate::time::Timestamp::now(),
        });
        // Enough events for the periodic sweep of completed work to run.
        for _ in 0..150 {
            record(chunk());
        }

        assert_eq!(
            store.unresolved_background_task_ids("s-1"),
            ["open".to_string(), "reused".to_string()]
        );
        assert_eq!(
            store.unresolved_background_agent_ids("s-1"),
            ["agent-open".to_string()]
        );
        let lifecycle_rows: i64 = store
            .conn()
            .query_row(
                "SELECT count(*) FROM acp_events WHERE session_id = 's-1' AND discriminant IN
                 ('BackgroundTaskStarted', 'BackgroundTaskFinished',
                  'BackgroundAgentLaunched', 'BackgroundAgentCompleted')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            lifecycle_rows, 5,
            "completed agents age out; a surviving task id keeps its latest start and closing finish"
        );
        let mut state = AcpState::new(AcpSessionId("s-1".into()), AgentName("claude".into()), None);
        for (seq, event) in store.replay_from("s-1", 0) {
            state.apply_event(seq, event).unwrap();
        }
        let running: Vec<_> = state
            .background_tasks
            .iter()
            .filter(|t| t.status == crate::acp::state::BackgroundTaskStatus::Running)
            .map(|t| t.task_id.as_str())
            .collect();
        assert_eq!(running, ["open", "reused"]);
    }

    #[test]
    fn an_armed_monitor_is_a_launch_to_resume_but_not_a_busy_session() {
        let (_tmp, store) = open_store(3);
        let armed = Event::MonitorArmed {
            description: None,
            timeout_ms: None,
            tool_call_id: Some("call-a".into()),
        };
        let started = Event::MonitorTaskStarted {
            tool_call_id: "call-a".into(),
            task_id: "task-a".into(),
            timeout_ms: Some(1_000),
        };
        record_from(&store, "s", 1, [armed, started]);
        let launches = store.unresolved_background_task_launches("s");
        let monitor = BackgroundTaskLaunch {
            task_id: "task-a".into(),
            tool_call_id: Some("call-a".into()),
            workflow: None,
            workflow_agents: WorkflowAgents::default(),
            monitor: Some(MonitorTask {
                timeout_ms: Some(1_000),
            }),
        };
        assert_eq!(launches, [monitor]);
        assert!(!store.has_unresolved_background_tasks("s"));
        // What a dead worker's close-out ends.
        assert_eq!(store.unresolved_background_task_ids("s"), ["task-a"]);
        let stopped = Event::BackgroundTaskFinished {
            task_id: "task-a".into(),
            status: Some(crate::acp::state::BackgroundTaskStatus::Stopped),
            exit_code: None,
            ended_at: None,
        };
        store.record("s", 3, &stopped).unwrap();
        assert!(store.unresolved_background_task_launches("s").is_empty());
    }

    /// Replaying the pruned log rebuilds the live tasks and workflow runs at
    /// every cutoff, over a pseudo-random history of reused ids, both kinds and
    /// stray finishes.
    #[test]
    fn pruned_task_log_replays_to_the_live_fold() {
        let (_tmp, store) = open_store(0);
        let mut rng: u64 = 0x2545_f491_4f6c_dd1d;
        let mut next = |n: u64| {
            rng = rng
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (rng >> 33) % n
        };
        let events: Vec<Event> = (0..1200)
            .enumerate()
            .map(|(n, _)| {
                let id = format!("t{}", next(100));
                if next(5) < 2 {
                    let workflow = next(2) == 0;
                    let mut event = task_started(&id, workflow);
                    if let Event::BackgroundTaskStarted { tool_call_id, .. } = &mut event {
                        *tool_call_id = workflow.then(|| format!("call-{n}"));
                    }
                    event
                } else {
                    task_finished(&id)
                }
            })
            .collect();
        let cutoffs = [150, 400, 401, 800, 1100, 1200];
        let mut live = empty_state();
        let mut at_cutoff = Vec::new();
        let mut evicted = [false; 2];
        for (seq, event) in (1..).zip(events) {
            store.record("s-1", seq, &event).unwrap();
            let count = |state: &crate::acp::state::AcpState, workflow: bool| {
                state
                    .background_tasks
                    .iter()
                    .filter(|t| t.workflow == workflow)
                    .count()
            };
            let before = [count(&live, false), count(&live, true)];
            let finish = matches!(event, Event::BackgroundTaskFinished { .. });
            live.apply_event(seq, event).unwrap();
            for kind in [false, true] {
                // Only eviction removes a record on a finish.
                evicted[kind as usize] |= finish && count(&live, kind) < before[kind as usize];
            }
            if cutoffs.contains(&seq) {
                at_cutoff.push((live.background_tasks.clone(), live.workflow_runs.clone()));
            }
        }
        assert_eq!(evicted, [true, true], "the cap must fire for both kinds");

        for (cutoff, (expected, expected_runs)) in cutoffs.into_iter().zip(at_cutoff) {
            super::super::prune_background_tasks(
                &store.conn(),
                &store.schema,
                "s-1",
                cutoff as i64,
            )
            .unwrap();
            let mut prefix = empty_state();
            for (seq, event) in store.replay_through("s-1", 0, cutoff) {
                prefix.apply_event(seq, event).unwrap();
            }
            assert_eq!(prefix.background_tasks, expected, "prefix at {cutoff}");
            assert_eq!(
                prefix.workflow_runs, expected_runs,
                "prefix runs at {cutoff}"
            );
            let replayed = fold_log(&store);
            assert_eq!(
                replayed.background_tasks, live.background_tasks,
                "full log after pruning at {cutoff}"
            );
            assert_eq!(
                replayed.workflow_runs, live.workflow_runs,
                "full log runs after pruning at {cutoff}"
            );
        }
        assert!(
            store.replay_from("s-1", 0).len() < 1200,
            "the prune must delete rows"
        );
    }

    #[test]
    fn last_completed_turn_reads_the_newest_clean_turn() {
        let (_tmp, store) = open_store(1000);
        let msg = |text: &str, id: &str| Event::AgentMessageChunk {
            text: text.into(),
            message_id: Some(id.into()),
        };
        assert_eq!(store.last_completed_turn("none", 1024), Some(None));

        record_from(
            &store,
            "s-1",
            1,
            [
                user_prompt("p1"),
                agent_chunk("first turn"),
                stopped("prompt_complete"),
                user_prompt("p2"),
                msg("Checking. ", "m1"),
                // Stored late, for the first prompt.
                crate::acp::state::test_support::handoff_failed(1),
                msg("Still checking.", "m1"),
                msg("Want me to push?", "m2"),
                stopped("prompt_complete"),
                // An open turn after the last clean one is not part of it.
                user_prompt("p3"),
                agent_chunk("partial"),
            ],
        );
        let turn = store
            .last_completed_turn("s-1", 1024)
            .flatten()
            .expect("completed turn");
        assert_eq!(turn.end_seq, 9);
        assert_eq!(turn.text, "Checking. Still checking.\n\nWant me to push?");
        assert!(turn.end_at_ms > 0);

        // An interrupted turn does not count, and its prose stays out of the next one.
        record_from(
            &store,
            "s-2",
            1,
            [
                user_prompt("p"),
                agent_chunk("cut off"),
                stopped("user_stopped"),
                user_prompt("again"),
                agent_chunk("answer"),
                stopped("prompt_complete"),
            ],
        );
        let turn = store
            .last_completed_turn("s-2", 1024)
            .flatten()
            .expect("completed turn");
        assert_eq!((turn.end_seq, turn.text.as_str()), (6, "answer"));

        record_from(
            &store,
            "s-3",
            1,
            [user_prompt("p"), agent_chunk("x"), stopped("user_stopped")],
        );
        assert_eq!(store.last_completed_turn("s-3", 1024), Some(None));
        record_from(
            &store,
            "s-4",
            1,
            [user_prompt("p"), stopped("prompt_complete")],
        );
        assert_eq!(
            store
                .last_completed_turn("s-4", 1024)
                .flatten()
                .map(|t| t.text),
            Some(String::new())
        );

        // A failed prompt's prose and a tool call between ID-less messages.
        record_from(
            &store,
            "s-5",
            1,
            [
                user_prompt("p"),
                agent_chunk("from the failed prompt"),
                Event::startup_error("boom"),
                user_prompt("again"),
                agent_chunk("Checking."),
                Event::AgentThoughtChunk {
                    text: "hm".into(),
                    message_id: None,
                },
                agent_chunk("Done."),
                stopped("prompt_complete"),
            ],
        );
        let turn = store
            .last_completed_turn("s-5", 1024)
            .flatten()
            .expect("completed turn");
        assert_eq!(
            (turn.text.as_str(), turn.truncated),
            ("Checking.\n\nDone.", false)
        );

        // The cap keeps the end and says so; a start cut by retention says so too.
        record_from(
            &store,
            "s-6",
            1,
            [
                user_prompt("p"),
                agent_chunk("aaaa"),
                Event::AgentThoughtChunk {
                    text: "hm".into(),
                    message_id: None,
                },
                agent_chunk("bbbb"),
                Event::AgentThoughtChunk {
                    text: "hm".into(),
                    message_id: None,
                },
                agent_chunk("cccc"),
                stopped("prompt_complete"),
            ],
        );
        let turn = store
            .last_completed_turn("s-6", 4)
            .flatten()
            .expect("completed turn");
        assert!(turn.truncated);
        assert!(turn.text.ends_with("cccc") && !turn.text.contains("aaaa"));
        record_from(
            &store,
            "s-7",
            50,
            [
                agent_chunk("tail of a pruned turn"),
                stopped("prompt_complete"),
            ],
        );
        // A pinned early event can survive retention while the turn's first chunks do not.
        record_from(
            &store,
            "s-8",
            1,
            [Event::AgentThoughtChunk {
                text: "pinned".into(),
                message_id: None,
            }],
        );
        record_from(
            &store,
            "s-8",
            5,
            [agent_chunk("tail"), stopped("prompt_complete")],
        );
        let turn = store
            .last_completed_turn("s-8", 1024)
            .flatten()
            .expect("completed turn");
        assert!(turn.truncated);
        let turn = store
            .last_completed_turn("s-7", 1024)
            .flatten()
            .expect("completed turn");
        assert!(turn.truncated);
    }

    fn bg_launched(agent_id: &str, output_file: &str) -> Event {
        Event::BackgroundAgentLaunched {
            agent_id: agent_id.into(),
            tool_call_id: format!("tc-{agent_id}"),
            description: "map backend".into(),
            prompt: "do it".into(),
            model: "claude-opus-4-8".into(),
            output_file: output_file.into(),
            started_at: crate::time::Timestamp::now(),
            workflow: None,
        }
    }

    #[test]
    fn latest_plan_checks_drops_by_discriminant_index() {
        use crate::acp::state::{PlanStep, PlanStepStatus};
        let (_tmp, store) = open_store(1000);
        let plan = |plan_id: &str| Event::PlanUpdated {
            plan: Plan {
                plan_id: plan_id.into(),
                version: 1,
                steps: vec![PlanStep {
                    id: "s-1".into(),
                    title: "Step one".into(),
                    detail: None,
                    status: PlanStepStatus::Pending,
                }],
            },
        };
        let removed = |plan_id: &str| Event::PlanRemoved {
            plan_id: plan_id.into(),
        };
        let cleared = Event::SessionCleared;
        let switched = Event::AgentSwitched {
            from: "claude".into(),
            to: "codex".into(),
            reason: "user".into(),
        };
        record_from(&store, "kept", 1, [plan("p"), removed("other")]);
        assert_eq!(store.latest_plan("kept").expect("plan").plan_id, "p");
        record_from(&store, "removed", 1, [plan("p"), removed("p")]);
        assert!(store.latest_plan("removed").is_none());
        record_from(&store, "cleared", 1, [plan("p"), cleared]);
        assert!(store.latest_plan("cleared").is_none());
        record_from(&store, "switched", 1, [plan("p"), switched]);
        assert!(store.latest_plan("switched").is_none());

        let conn = store.conn();
        let mut statement = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {LATER_PLAN_DROP_SQL}"))
            .unwrap();
        let steps: Vec<String> = statement
            .query_map(params!["kept", 1i64, "p"], |row| row.get(3))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let scans: Vec<&String> = steps.iter().filter(|s| s.contains("acp_events")).collect();
        let index = "idx_acp_events_session_discriminant_seq";
        assert!(!scans.is_empty(), "no event scan in plan: {steps:?}");
        assert!(
            scans
                .iter()
                .all(|step| step.starts_with("SEARCH") && step.contains(index)),
            "expected indexed lookups, got plan: {steps:?}"
        );
    }
}
