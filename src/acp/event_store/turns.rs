//! Session-state probes derived from the log: turns, pending requests, and snapshots.

use std::collections::HashMap;

use rusqlite::{params, OptionalExtension};

use super::{
    decode_logged, logged, query_strings, EventStore, NON_SUBSTANTIVE_EVENT_DISCRIMINANTS,
};
use crate::acp::approvals::{Approval, Nonce};
use crate::acp::state::{
    BackgroundTaskLaunch, Event, Plan, SubagentRecord, TurnIdentity, WorkflowAgents,
};
use crate::events;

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

const LATER_PLAN_DROP_SQL: &str = "SELECT EXISTS(
     SELECT 1 FROM acp_events
     WHERE session_id = ?1
       AND seq > ?2
       AND (discriminant IN ('SessionCleared', 'AgentSwitched')
            OR (discriminant = 'PlanRemoved'
                AND json_extract(event_json, '$.PlanRemoved.plan_id') = ?3)))";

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
                   AND discriminant = 'AgentMessageChunk'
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
        let mut window: Vec<(i64, String, Option<String>)> = Vec::new();
        let mut bytes = 0usize;
        for row in rows {
            if bytes > max_bytes {
                truncated = true;
                break;
            }
            let (seq, json) = logged(row, what, session_id)?;
            let Event::AgentMessageChunk { text, message_id } =
                decode_logged(&json, session_id, what)?
            else {
                continue;
            };
            bytes += text.len();
            window.push((seq, text, message_id));
        }
        window.reverse();
        // As the transcript does: any other event or a changed id starts a new message,
        // and a chunk without an id joins the open one.
        let mut text = String::new();
        let mut prev_seq: Option<i64> = None;
        let mut last_message_id: Option<String> = None;
        for (seq, chunk, message_id) in window {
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
    /// `BackgroundTaskFinished`, for the same dead-worker detach as
    /// [`Self::unresolved_background_agent_ids`].
    pub fn unresolved_background_task_ids(&self, session_id: &str) -> Vec<String> {
        query_strings(
            &self.conn(),
            UNRESOLVED_BACKGROUND_TASKS_SQL,
            "unresolved_background_task_ids",
            session_id,
        )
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

    pub fn unresolved_background_task_launches(
        &self,
        session_id: &str,
    ) -> Vec<BackgroundTaskLaunch> {
        let conn = self.conn();
        let what = "unresolved_background_task_launches";
        let Some(mut statement) = logged(
            conn.prepare_cached(UNRESOLVED_BACKGROUND_TASKS_SQL),
            what,
            session_id,
        ) else {
            return Vec::new();
        };
        let rows = statement.query_map(params![session_id], |row| {
            Ok(BackgroundTaskLaunch {
                task_id: row.get(0)?,
                tool_call_id: row.get(1)?,
                workflow: row
                    .get::<_, Option<String>>(2)?
                    .and_then(|json| serde_json::from_str(&json).ok()),
                workflow_agents: WorkflowAgents::default(),
            })
        });
        let mut launches: Vec<BackgroundTaskLaunch> = logged(rows, what, session_id)
            .map(|rows| {
                rows.filter_map(|row| logged(row, what, session_id))
                    .collect()
            })
            .unwrap_or_default();
        drop(statement);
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
                    json_extract(event_json, '$.BackgroundAgentLaunched.workflow') IS NOT NULL\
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
    pub(crate) fn has_open_agent_turn(&self, session_id: &str) -> Option<bool> {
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
    pub(crate) fn try_in_flight_turn(&self, session_id: &str) -> Option<bool> {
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
    use crate::acp::state::{BackgroundAgentStatus, WorkflowLaunch, WorkflowProgress, WorkflowRef};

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

    /// Records `events` on `s-1` from seq 1 and returns their live fold.
    fn record_and_fold(store: &EventStore, events: Vec<Event>) -> crate::acp::state::AcpState {
        let mut live = empty_state();
        for (seq, event) in (1..).zip(events) {
            store.record("s-1", seq, &event).unwrap();
            live.apply_event(seq, event).unwrap();
        }
        live
    }

    fn fold_log(store: &EventStore) -> crate::acp::state::AcpState {
        let mut state = empty_state();
        for (seq, event) in store.replay_from("s-1", 0) {
            state.apply_event(seq, event).unwrap();
        }
        state
    }

    #[test]
    fn first_prompt_and_first_turn_context() {
        let (_tmp, store) = open_store(1000);
        assert!(store.first_user_prompt("s-1").is_none());
        assert!(store.first_turn_context("s-1", 4096).is_none());
        // Recorded out of order: the earliest seq wins.
        store
            .record("s-1", 2, &user_prompt("second prompt"))
            .unwrap();
        store
            .record("s-1", 1, &user_prompt("first prompt"))
            .unwrap();
        assert_eq!(
            store.first_user_prompt("s-1").as_deref(),
            Some("first prompt")
        );
        assert!(store.first_user_prompt("s-2").is_none());

        // (events, expected agent prose)
        let cases = [
            (
                vec![
                    user_prompt("p"),
                    agent_chunk("Looking at auth.rs. "),
                    agent_chunk("Patched the redirect."),
                    stopped("prompt_complete"),
                    user_prompt("now add a test"),
                    agent_chunk("second turn prose"),
                    stopped("prompt_complete"),
                ],
                "Looking at auth.rs. Patched the redirect.",
            ),
            (
                vec![
                    user_prompt("p"),
                    agent_chunk("first-turn prose"),
                    stopped("user_stopped"),
                    user_prompt("resume it"),
                    agent_chunk("second-turn prose"),
                    stopped("prompt_complete"),
                ],
                "first-turn prose",
            ),
            (vec![user_prompt("p"), stopped("prompt_complete")], ""),
        ];
        for (i, (events, agent)) in cases.into_iter().enumerate() {
            let id = format!("t-{i}");
            record_from(&store, &id, 1, events);
            assert_eq!(
                store.first_turn_context(&id, 4096),
                Some(("p".to_string(), agent.to_string())),
                "case {i}"
            );
        }

        record_from(
            &store,
            "c-1",
            1,
            [
                user_prompt("go"),
                agent_chunk(&"é".repeat(50)),
                stopped("prompt_complete"),
            ],
        );
        let (_, agent) = store.first_turn_context("c-1", 10).expect("has prompt");
        assert!(agent.len() <= 10 && agent.chars().all(|c| c == 'é'));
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
    fn existing_event_log_uses_composite_index_for_both_probe_branches() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("acp.db");
        let old_conn = rusqlite::Connection::open(&path).unwrap();
        old_conn
            .execute_batch(
                "CREATE TABLE acp_events (
                    session_id TEXT NOT NULL,
                    seq INTEGER NOT NULL,
                    event_json TEXT NOT NULL,
                    created_at INTEGER NOT NULL,
                    discriminant TEXT,
                    PRIMARY KEY (session_id, seq)
                 );
                 CREATE INDEX idx_acp_events_session_discriminant_seq
                    ON acp_events(session_id, discriminant, seq);
                 CREATE INDEX idx_acp_events_session_created_at
                    ON acp_events(session_id, created_at);",
            )
            .unwrap();
        drop(old_conn);

        let store = EventStore::open(&path, 1000).unwrap();
        let conn = store.conn();
        let mut stmt = conn
            .prepare(&format!(
                "EXPLAIN QUERY PLAN {IN_FLIGHT_BACKGROUND_AGENT_SQL}"
            ))
            .unwrap();
        let plan: Vec<String> = stmt
            .query_map(rusqlite::params!["session", 1], |row| {
                row.get::<_, String>(3)
            })
            .unwrap()
            .map(|row| row.unwrap())
            .collect();
        let composite_index_scans = plan
            .iter()
            .filter(|detail| detail.contains("idx_acp_events_session_discriminant_created_at"))
            .count();
        assert!(
            composite_index_scans >= 2,
            "expected both background-agent branches to use the composite index, got: {plan:?}"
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

    /// An unhandled finish whose follow-up turn never came does not hold the
    /// runner forever.
    #[test]
    fn an_old_unhandled_finish_no_longer_holds_live_work() {
        let (_tmp, store) = open_store(1000);
        let old =
            crate::time::Timestamp::now().as_millis() - (BACKGROUND_AGENT_STALE_AFTER_MS + 60_000);
        store.record_at("s", 1, &user_prompt("go"), old).unwrap();
        store
            .record_at("s", 2, &stopped("prompt_complete"), old)
            .unwrap();
        let finished = Event::BackgroundTaskFinished {
            task_id: "t".into(),
            status: None,
            exit_code: None,
            ended_at: None,
        };
        store.record_at("s", 3, &finished, old).unwrap();
        assert_eq!(store.holds_live_work("s"), Some(false));
    }

    #[test]
    fn snapshot_queries_read_the_latest_event() {
        use crate::acp::state::{PlanStep, PlanStepStatus};
        let (_tmp, store) = open_store(1000);
        let capabilities = |image| Event::PromptCapabilities {
            image,
            audio: false,
            embedded_context: image,
            load_session: None,
            steering: false,
        };
        let plan = |status| Event::PlanUpdated {
            plan: Plan {
                plan_id: "p".into(),
                version: 1,
                steps: vec![PlanStep {
                    id: "s-1".into(),
                    title: "Step one".into(),
                    detail: None,
                    status,
                }],
            },
        };
        assert_eq!(store.latest_prompt_capabilities("s-1"), None);
        assert!(store.latest_plan("s-1").is_none());
        record_from(
            &store,
            "s-1",
            1,
            [
                capabilities(true),
                plan(PlanStepStatus::Pending),
                Event::ThinkingStarted,
                capabilities(false),
                plan(PlanStepStatus::Done),
            ],
        );
        assert_eq!(
            store.latest_prompt_capabilities("s-1"),
            Some((false, false, false))
        );
        assert!(matches!(
            store.latest_plan("s-1").expect("plan").steps[0].status,
            PlanStepStatus::Done
        ));

        record_from(
            &store,
            "s-lifecycle",
            1,
            [
                Event::AcpSessionAssigned {
                    acp_session_id: "acp-1".into(),
                },
                Event::ModesAvailable {
                    current_mode_id: "default".into(),
                    modes: vec![],
                },
                Event::TurnStarted {
                    generation: 1,
                    ordinal: 1,
                },
            ],
        );
        for (id, seq, created_at) in [
            ("s-a", 1, 100),
            ("s-a", 2, 900),
            ("s-a", 3, 400),
            ("s-b", 1, 7000),
        ] {
            store
                .record_at(id, seq, &Event::ThinkingStarted, created_at)
                .unwrap();
        }
        let ids = |ids: &[&str]| ids.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(store.last_event_at_for_sessions(&[]).is_empty());
        let map =
            store.last_event_at_for_sessions(&ids(&["s-lifecycle", "s-a", "s-b", "s-missing"]));
        assert_eq!(
            map,
            HashMap::from([("s-a".to_string(), 900), ("s-b".to_string(), 7000)])
        );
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
    fn the_sweep_keeps_only_the_newest_turn_started_past_the_cutoff() {
        use crate::acp::state::TurnIdentity;

        let started = |ordinal| Event::TurnStarted {
            generation: 1,
            ordinal,
        };
        let finished_turns = |count: u64| -> Vec<Event> {
            (1..=count)
                .flat_map(|ordinal| {
                    [user_prompt("go"), started(ordinal)]
                        .into_iter()
                        .chain((0..5).map(|_| agent_chunk("x")))
                        .chain([stopped("end_turn")])
                })
                .collect()
        };
        let started_ordinals = |store: &EventStore, session: &str| -> Vec<u64> {
            store
                .replay_from(session, 0)
                .into_iter()
                .filter_map(|(_, event)| match event {
                    Event::TurnStarted { ordinal, .. } => Some(ordinal),
                    _ => None,
                })
                .collect()
        };

        let cases: [(&str, Vec<Event>, Vec<u64>); 3] = [
            (
                "open turn inside the window",
                vec![started(21), agent_chunk("x"), agent_chunk("x")],
                vec![21],
            ),
            (
                "superseded start inside the window",
                vec![started(21), started(22), agent_chunk("x")],
                vec![21, 22],
            ),
            (
                "newest start below the cutoff",
                vec![started(21)]
                    .into_iter()
                    .chain((0..4).map(|_| agent_chunk("x")))
                    .collect(),
                vec![21],
            ),
        ];

        for (label, tail, kept) in cases {
            let live = *kept.last().unwrap();
            let (_tmp, store) = open_store(3);
            record_from(&store, "s-2", 1, finished_turns(5));

            let mut events = finished_turns(20);
            while !((events.len() + tail.len()) as u64)
                .is_multiple_of(super::super::COMPLETED_WORK_SWEEP_INTERVAL)
            {
                events.push(agent_chunk("x"));
            }
            events.extend(tail);
            let seq_of = |wanted: u64| {
                events
                    .iter()
                    .position(|event| {
                        matches!(event, Event::TurnStarted { ordinal, .. } if *ordinal == wanted)
                    })
                    .unwrap() as u64
                    + 1
            };
            let (live_seq, oldest_kept_seq) = (seq_of(live), seq_of(kept[0]));
            record_from(&store, "s-1", 1, events);

            assert_eq!(started_ordinals(&store, "s-1"), kept, "{label}: s-1 starts");
            assert_eq!(
                store.lowest_seq("s-1"),
                Some(oldest_kept_seq),
                "{label}: lowest_seq"
            );
            assert_eq!(
                started_ordinals(&store, "s-2"),
                (1..=5).collect::<Vec<_>>(),
                "{label}: s-2 starts"
            );
            let state = fold_log(&store);
            assert_eq!(state.turn_seq, Some(live_seq), "{label}: turn_seq");
            assert_eq!(
                state.turn_identity,
                Some(TurnIdentity {
                    generation: 1,
                    ordinal: live
                }),
                "{label}: turn_identity"
            );
        }
    }

    /// A finished shell stays replayable until it falls out of the newest
    /// `MAX_FINISHED_BACKGROUND_TASKS`, even past the retention cap.
    #[test]
    fn finished_shells_beyond_the_keep_count_age_out_of_the_log() {
        use crate::acp::state::MAX_FINISHED_BACKGROUND_TASKS;

        let (_tmp, store) = open_store(3);
        let mut seq = 0;
        let mut record = |event: Event| {
            seq += 1;
            store.record("s-1", seq, &event).unwrap();
        };
        let total = MAX_FINISHED_BACKGROUND_TASKS + 5;
        for i in 0..total {
            record(Event::BackgroundTaskStarted {
                task_id: format!("t{i}"),
                tool_call_id: None,
                description: Some("sleep".into()),
                workflow: None,
                started_at: None,
            });
            record(Event::BackgroundTaskFinished {
                task_id: format!("t{i}"),
                status: None,
                exit_code: None,
                ended_at: None,
            });
        }
        // Open shells newer than every finished one must not use up kept slots.
        for i in 0..3 {
            record(Event::BackgroundTaskStarted {
                task_id: format!("open{i}"),
                tool_call_id: None,
                description: Some("sleep".into()),
                workflow: None,
                started_at: None,
            });
        }
        for _ in 0..150 {
            record(Event::AgentMessageChunk {
                text: "x".into(),
                message_id: None,
            });
        }

        let kept: Vec<String> = store
            .replay_from("s-1", 0)
            .into_iter()
            .filter_map(|(_, e)| match e {
                Event::BackgroundTaskStarted { task_id, .. } => Some(task_id),
                _ => None,
            })
            .collect();
        let expected: Vec<String> = (total - MAX_FINISHED_BACKGROUND_TASKS..total)
            .map(|i| format!("t{i}"))
            .chain((0..3).map(|i| format!("open{i}")))
            .collect();
        assert_eq!(kept, expected);
        assert_eq!(store.unresolved_background_task_ids("s-1").len(), 3);
    }

    /// An open run's start stays replayable past the retention cap, so a
    /// reload still counts it; an ended run's pair ages out.
    #[test]
    fn open_workflow_runs_survive_the_retention_prune() {
        let (_tmp, store) = open_store(3);
        let mut seq = 0;
        let mut record = |event: Event| {
            seq += 1;
            store.record("s-1", seq, &event).unwrap();
        };
        let started = |id: &str| Event::WorkflowRunStarted {
            run_id: id.into(),
            started_at: None,
        };
        record(started("done"));
        record(Event::WorkflowRunFinished {
            run_id: "done".into(),
        });
        record(started("open"));
        record(started("reused"));
        record(Event::WorkflowRunFinished {
            run_id: "reused".into(),
        });
        record(started("reused"));
        for _ in 0..150 {
            record(Event::AgentMessageChunk {
                text: "x".into(),
                message_id: None,
            });
        }

        let runs: Vec<(bool, String)> = store
            .replay_from("s-1", 0)
            .into_iter()
            .filter_map(|(_, e)| match e {
                Event::WorkflowRunStarted { run_id, .. } => Some((true, run_id)),
                Event::WorkflowRunFinished { run_id } => Some((false, run_id)),
                _ => None,
            })
            .collect();
        // A reused id keeps only its open start; the closed pair ages out.
        assert_eq!(
            runs,
            [(true, "open".to_string()), (true, "reused".to_string())]
        );
    }

    /// A progress row that lands with a lower seq than the run's current one
    /// does not leave a second pinned row.
    #[test]
    fn late_lower_seq_progress_leaves_one_row() {
        let (_tmp, store) = open_store(3);
        for seq in [20, 10] {
            let event = Event::WorkflowRunProgress {
                run_id: "r".into(),
                progress: WorkflowProgress {
                    label: None,
                    completed: Some(seq),
                    total: None,
                },
            };
            store.record("s-1", seq, &event).unwrap();
        }
        let seqs: Vec<u64> = store
            .replay_from("s-1", 0)
            .into_iter()
            .map(|(seq, _)| seq)
            .collect();
        assert_eq!(seqs, [20]);
    }

    /// A run's latest progress survives the retention cap as one row, and
    /// goes once the run ends; a reused id keeps its open run's progress.
    #[test]
    fn workflow_run_progress_is_pinned_replaced_and_swept_on_finish() {
        use crate::acp::state::{AcpSessionId, AcpState, AgentName};
        let (_tmp, store) = open_store(3);
        let mut seq = 0;
        let mut record = |event: Event| {
            seq += 1;
            store.record("s-1", seq, &event).unwrap();
        };
        let started = |id: &str| Event::WorkflowRunStarted {
            run_id: id.into(),
            started_at: None,
        };
        let progress = |id: &str, completed| Event::WorkflowRunProgress {
            run_id: id.into(),
            progress: WorkflowProgress {
                label: Some(format!("step {completed}")),
                completed: Some(completed),
                total: Some(9),
            },
        };
        let filler = |record: &mut dyn FnMut(Event), n| {
            for _ in 0..n {
                record(Event::AgentMessageChunk {
                    text: "x".into(),
                    message_id: None,
                });
            }
        };
        record(started("open"));
        record(progress("open", 1));
        record(progress("open", 2));
        record(started("done"));
        record(progress("done", 1));
        record(started("reused"));
        record(progress("reused", 1));
        record(Event::WorkflowRunFinished {
            run_id: "reused".into(),
        });
        record(started("reused"));
        record(progress("reused", 5));
        filler(&mut record, 150);
        record(Event::WorkflowRunFinished {
            run_id: "done".into(),
        });
        filler(&mut record, 150);

        let progresses: Vec<(String, Option<u64>)> = store
            .replay_from("s-1", 0)
            .into_iter()
            .filter_map(|(_, e)| match e {
                Event::WorkflowRunProgress { run_id, progress } => {
                    Some((run_id, progress.completed))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            progresses,
            [
                ("open".to_string(), Some(2)),
                ("reused".to_string(), Some(5))
            ]
        );

        let mut folded =
            AcpState::new(AcpSessionId("s-1".into()), AgentName("claude".into()), None);
        for (seq, event) in store.replay_from("s-1", 0) {
            folded.apply_event(seq, event).unwrap();
        }
        let open = folded
            .lifecycle_runs
            .iter()
            .find(|r| r.run_id == "open")
            .unwrap();
        let p = open.progress.as_ref().unwrap();
        assert_eq!(
            (p.label.as_deref(), p.completed, p.total),
            (Some("step 2"), Some(2), Some(9))
        );
    }

    /// Workflows share the task events but must not use up the shells' kept
    /// slots in the log.
    #[test]
    fn finished_workflows_do_not_displace_a_finished_shell() {
        use crate::acp::state::{
            AcpSessionId, AcpState, AgentName, WorkflowLaunch, MAX_FINISHED_BACKGROUND_TASKS,
        };

        let (_tmp, store) = open_store(3);
        let mut seq = 0;
        let mut record = |event: Event| {
            seq += 1;
            store.record("s-1", seq, &event).unwrap();
        };
        let finish = |id: &str| Event::BackgroundTaskFinished {
            task_id: id.into(),
            status: None,
            exit_code: None,
            ended_at: None,
        };
        record(Event::BackgroundTaskStarted {
            task_id: "shell".into(),
            tool_call_id: None,
            description: Some("make build".into()),
            workflow: None,
            started_at: None,
        });
        record(finish("shell"));
        for i in 0..MAX_FINISHED_BACKGROUND_TASKS + 5 {
            record(Event::BackgroundTaskStarted {
                task_id: format!("wf{i}"),
                tool_call_id: Some(format!("call-{i}")),
                description: Some("drafts".into()),
                workflow: Some(WorkflowLaunch {
                    run_id: format!("wf_{i}"),
                    name: "drafts".into(),
                    summary: None,
                    transcript_dir: String::new(),
                }),
                started_at: None,
            });
            record(finish(&format!("wf{i}")));
        }
        for _ in 0..150 {
            record(Event::AgentMessageChunk {
                text: "x".into(),
                message_id: None,
            });
        }

        let mut state = AcpState::new(AcpSessionId("s-1".into()), AgentName("claude".into()), None);
        for (seq, event) in store.replay_from("s-1", 0) {
            state.apply_event(seq, event).unwrap();
        }
        assert_eq!(state.workflow_runs.len(), MAX_FINISHED_BACKGROUND_TASKS + 5);
        assert!(state.background_tasks.iter().any(|t| t.task_id == "shell"));
        assert!(store.replay_from("s-1", 0).iter().any(|(_, e)| matches!(
            e,
            Event::BackgroundTaskStarted { task_id, .. } if task_id == "shell"
        )));
    }

    /// One id reused past the cap must not crowd an older distinct task out of
    /// the kept starts: the fold keeps one record per id.
    #[test]
    fn a_reused_task_id_does_not_displace_an_older_finished_task() {
        use crate::acp::state::{AcpSessionId, AcpState, AgentName, MAX_FINISHED_BACKGROUND_TASKS};

        let (_tmp, store) = open_store(3);
        let mut seq = 0;
        let mut record = |event: Event| {
            seq += 1;
            store.record("s-1", seq, &event).unwrap();
        };
        let mut run = |id: &str| {
            record(Event::BackgroundTaskStarted {
                task_id: id.into(),
                tool_call_id: None,
                description: Some("make build".into()),
                workflow: None,
                started_at: None,
            });
            record(Event::BackgroundTaskFinished {
                task_id: id.into(),
                status: None,
                exit_code: None,
                ended_at: None,
            });
        };
        run("older");
        for _ in 0..MAX_FINISHED_BACKGROUND_TASKS + 1 {
            run("reused");
        }
        for _ in 0..150 {
            record(Event::AgentMessageChunk {
                text: "x".into(),
                message_id: None,
            });
        }

        let mut state = AcpState::new(AcpSessionId("s-1".into()), AgentName("claude".into()), None);
        for (seq, event) in store.replay_from("s-1", 0) {
            state.apply_event(seq, event).unwrap();
        }
        assert!(state.background_tasks.iter().any(|t| t.task_id == "older"));
        assert!(state.background_tasks.iter().any(|t| t.task_id == "reused"));
    }

    /// Workflow runs are never evicted, so runs sharing a task id must all
    /// survive pruning, not just the newest start and finish.
    #[test]
    fn pruning_keeps_every_workflow_run_of_a_reused_task_id() {
        let (_tmp, store) = open_store(3);
        let start = |call: &str| Event::BackgroundTaskStarted {
            task_id: "wf".into(),
            tool_call_id: Some(call.into()),
            description: Some("drafts".into()),
            workflow: Some(WorkflowLaunch {
                run_id: format!("run-{call}"),
                name: format!("name-{call}"),
                summary: Some(format!("summary-{call}")),
                transcript_dir: String::new(),
            }),
            started_at: None,
        };
        let mut events = vec![
            start("call-1"),
            task_finished("wf"),
            start("call-2"),
            task_finished("wf"),
            start("call-3"),
        ];
        for _ in 0..150 {
            events.push(Event::AgentMessageChunk {
                text: "x".into(),
                message_id: None,
            });
        }
        let live = record_and_fold(&store, events);
        assert_eq!(live.workflow_runs.len(), 3);
        assert_eq!(fold_log(&store).workflow_runs, live.workflow_runs);
    }

    /// A producer that finishes and restarts one plain task id forever must not
    /// grow the log: only the latest start and its closing finish stay.
    #[test]
    fn pruning_bounds_the_history_of_a_reused_plain_task_id() {
        use crate::acp::state::MAX_FINISHED_BACKGROUND_TASKS;

        let task_rows = |cycles: usize| {
            let (_tmp, store) = open_store(3);
            let mut events = Vec::new();
            for _ in 0..cycles {
                events.extend([task_started("x", false), task_finished("x")]);
            }
            events.extend((0..150).map(|_| Event::AgentMessageChunk {
                text: "x".into(),
                message_id: None,
            }));
            let live = record_and_fold(&store, events);
            assert_eq!(fold_log(&store).background_tasks, live.background_tasks);
            store
                .replay_from("s-1", 0)
                .iter()
                .filter(|(_, e)| {
                    matches!(
                        e,
                        Event::BackgroundTaskStarted { .. } | Event::BackgroundTaskFinished { .. }
                    )
                })
                .count()
        };
        let small = task_rows(3);
        let large = task_rows(3 * MAX_FINISHED_BACKGROUND_TASKS);
        assert!(large <= 2, "kept {large} task rows");
        assert_eq!(small, large);
    }

    /// A shell reusing an open workflow's task id closes the run with no
    /// finish event. When the shell later ages out, replay must still close it.
    #[test]
    fn pruning_keeps_the_reuse_that_closed_a_workflow_run() {
        use crate::acp::state::MAX_FINISHED_BACKGROUND_TASKS;

        let (_tmp, store) = open_store(3);
        let mut events = vec![
            Event::BackgroundTaskStarted {
                task_id: "x".into(),
                tool_call_id: Some("call-1".into()),
                description: None,
                workflow: Some(WorkflowLaunch {
                    run_id: "run-1".into(),
                    name: "drafts".into(),
                    summary: None,
                    transcript_dir: String::new(),
                }),
                started_at: None,
            },
            task_started("x", false),
            task_finished("x"),
        ];
        for i in 0..=MAX_FINISHED_BACKGROUND_TASKS {
            events.push(task_started(&format!("s{i}"), false));
            events.push(task_finished(&format!("s{i}")));
        }
        for _ in 0..150 {
            events.push(Event::AgentMessageChunk {
                text: "x".into(),
                message_id: None,
            });
        }
        let live = record_and_fold(&store, events);
        assert!(live.background_tasks.iter().all(|t| t.task_id != "x"));
        assert!(live.workflow_runs[0].finished);
        let replayed = fold_log(&store);
        assert_eq!(replayed.background_tasks, live.background_tasks);
        assert_eq!(replayed.workflow_runs, live.workflow_runs);
    }

    /// Restarting a shell erases the finish that evicted an older shell. When
    /// that older shell's id is kept whole by workflow history, the hand-picked
    /// rows would replay without the eviction, so the prune must keep the log.
    fn evicted_by_a_restarted_shell() -> Vec<Event> {
        use crate::acp::state::MAX_FINISHED_BACKGROUND_TASKS;

        let mut events = vec![
            Event::BackgroundTaskStarted {
                task_id: "w".into(),
                tool_call_id: Some("call-1".into()),
                description: None,
                workflow: Some(WorkflowLaunch {
                    run_id: "run-1".into(),
                    name: "drafts".into(),
                    summary: None,
                    transcript_dir: String::new(),
                }),
                started_at: None,
            },
            task_started("w", false),
            task_finished("w"),
        ];
        for i in 0..MAX_FINISHED_BACKGROUND_TASKS {
            events.push(task_started(&format!("s{i}"), false));
            events.push(task_finished(&format!("s{i}")));
        }
        events.push(task_started("s3", false));
        events.extend((0..150).map(|_| Event::AgentMessageChunk {
            text: "x".into(),
            message_id: None,
        }));
        events
    }

    #[test]
    fn pruning_replays_an_eviction_whose_finish_a_restart_erased() {
        let (_tmp, store) = open_store(3);
        let live = record_and_fold(&store, evicted_by_a_restarted_shell());
        assert!(live.background_tasks.iter().all(|t| t.task_id != "w"));
        let replayed = fold_log(&store);
        assert_eq!(replayed.background_tasks, live.background_tasks);
        assert_eq!(replayed.workflow_runs, live.workflow_runs);
    }

    /// Restarting a shell erases the finish that evicted a plain shell, which
    /// no witness covers. The kept rows would replay with that shell still
    /// finished, so the prune must keep the whole log.
    #[test]
    fn pruning_keeps_the_task_log_when_the_pruned_log_would_diverge() {
        use crate::acp::state::MAX_FINISHED_BACKGROUND_TASKS;

        let (_tmp, store) = open_store(3);
        let mut events = evicted_by_a_restarted_shell();
        events.truncate(3 + 2 * MAX_FINISHED_BACKGROUND_TASKS);
        events.extend([
            task_started("n", false),
            task_finished("n"),
            task_started("n", false),
        ]);
        events.extend((0..150).map(|_| Event::AgentMessageChunk {
            text: "x".into(),
            message_id: None,
        }));
        let is_task = |e: &Event| {
            matches!(
                e,
                Event::BackgroundTaskStarted { .. } | Event::BackgroundTaskFinished { .. }
            )
        };
        let task_rows = events.iter().filter(|e| is_task(e)).count();
        let live = record_and_fold(&store, events);
        assert!(live.background_tasks.iter().all(|t| t.task_id != "s0"));
        let log = store.replay_from("s-1", 0);
        assert_eq!(log.iter().filter(|(_, e)| is_task(e)).count(), task_rows);
        let replayed = fold_log(&store);
        assert_eq!(replayed.background_tasks, live.background_tasks);
    }

    /// A workflow-owned shell evicted by newer finishes, then one shell
    /// finishing and restarting forever: every prune must still replay to the
    /// live state, and the kept rows must not grow with the restarts.
    #[test]
    fn pruning_a_mixed_history_stays_bounded_across_restarts() {
        let (_tmp, store) = open_store(0);
        let mut live = empty_state();
        let mut seq = 0;
        let mut record = |event: Event, live: &mut crate::acp::state::AcpState| {
            seq += 1;
            store.record("s-1", seq, &event).unwrap();
            live.apply_event(seq, event).unwrap();
            seq
        };
        let mut events = vec![
            Event::BackgroundTaskStarted {
                task_id: "w".into(),
                tool_call_id: Some("call-1".into()),
                description: None,
                workflow: Some(WorkflowLaunch {
                    run_id: "run-1".into(),
                    name: "drafts".into(),
                    summary: None,
                    transcript_dir: String::new(),
                }),
                started_at: None,
            },
            task_started("w", false),
            task_finished("w"),
        ];
        for i in 0..crate::acp::state::MAX_FINISHED_BACKGROUND_TASKS {
            events.push(task_started(&format!("s{i}"), false));
            events.push(task_finished(&format!("s{i}")));
        }
        for event in events {
            record(event, &mut live);
        }
        assert!(live.background_tasks.iter().all(|t| t.task_id != "w"));

        let task_rows = |store: &EventStore| {
            store
                .replay_from("s-1", 0)
                .iter()
                .filter(|(_, e)| {
                    matches!(
                        e,
                        Event::BackgroundTaskStarted { .. } | Event::BackgroundTaskFinished { .. }
                    )
                })
                .count()
        };
        let mut counts = Vec::new();
        for _ in 0..30 {
            record(task_started("s3", false), &mut live);
            record(task_finished("s3"), &mut live);
            let last = record(task_started("s3", false), &mut live);
            super::super::prune_background_tasks(&store.conn(), &store.schema, "s-1", last as i64)
                .unwrap();
            let replayed = fold_log(&store);
            assert_eq!(replayed.background_tasks, live.background_tasks);
            assert_eq!(replayed.workflow_runs, live.workflow_runs);
            counts.push(task_rows(&store));
        }
        assert_eq!(counts[9], counts[29], "kept rows grew: {counts:?}");
    }

    /// A second shell start on a reused id before any finish must not lose the
    /// reuse link when the cap later evicts the id: replay must not read busy.
    #[test]
    fn pruning_keeps_a_repeated_reuse_chain_across_the_cap() {
        use crate::acp::state::{BackgroundTaskStatus, MAX_FINISHED_BACKGROUND_TASKS};

        let (_tmp, store) = open_store(3);
        let mut events = vec![
            Event::BackgroundTaskStarted {
                task_id: "x".into(),
                tool_call_id: Some("call-1".into()),
                description: None,
                workflow: Some(WorkflowLaunch {
                    run_id: "run-1".into(),
                    name: "drafts".into(),
                    summary: None,
                    transcript_dir: String::new(),
                }),
                started_at: None,
            },
            task_started("x", false),
            task_started("x", false),
            task_finished("x"),
        ];
        for i in 0..=MAX_FINISHED_BACKGROUND_TASKS {
            events.push(task_started(&format!("s{i}"), false));
            events.push(task_finished(&format!("s{i}")));
        }
        for _ in 0..150 {
            events.push(Event::AgentMessageChunk {
                text: "x".into(),
                message_id: None,
            });
        }
        let live = record_and_fold(&store, events);
        assert!(live.background_tasks.iter().all(|t| t.task_id != "x"));
        let replayed = fold_log(&store);
        assert_eq!(replayed.background_tasks, live.background_tasks);
        assert_eq!(replayed.workflow_runs, live.workflow_runs);
        let busy = |s: &crate::acp::state::AcpState| {
            s.background_tasks
                .iter()
                .any(|t| t.status == BackgroundTaskStatus::Running)
        };
        assert!(!busy(&live));
        assert_eq!(busy(&replayed), busy(&live));
    }

    /// An id restarting after the cap evicted an older task must not hand that
    /// task's slot back: a cold replay has to match the live fold.
    #[test]
    fn a_restarted_task_id_keeps_its_finished_slot_and_the_evicted_stays_gone() {
        use crate::acp::state::{AcpSessionId, AcpState, AgentName, MAX_FINISHED_BACKGROUND_TASKS};

        let (_tmp, store) = open_store(3);
        let mut seq = 0;
        let mut events = Vec::new();
        let ids: Vec<String> = (0..=MAX_FINISHED_BACKGROUND_TASKS)
            .map(|i| format!("t{i}"))
            .collect();
        for id in &ids {
            events.push(Event::BackgroundTaskStarted {
                task_id: id.clone(),
                tool_call_id: None,
                description: Some("make build".into()),
                workflow: None,
                started_at: None,
            });
            events.push(Event::BackgroundTaskFinished {
                task_id: id.clone(),
                status: None,
                exit_code: None,
                ended_at: None,
            });
        }
        let newest = ids.last().unwrap().clone();
        events.push(Event::BackgroundTaskStarted {
            task_id: newest.clone(),
            tool_call_id: None,
            description: Some("make build".into()),
            workflow: None,
            started_at: None,
        });
        for _ in 0..150 {
            events.push(Event::AgentMessageChunk {
                text: "x".into(),
                message_id: None,
            });
        }
        let fresh = || AcpState::new(AcpSessionId("s-1".into()), AgentName("claude".into()), None);
        let mut live = fresh();
        for event in events {
            seq += 1;
            live.apply_event(seq, event.clone()).unwrap();
            store.record("s-1", seq, &event).unwrap();
        }
        let mut cold = fresh();
        for (seq, event) in store.replay_from("s-1", 0) {
            cold.apply_event(seq, event).unwrap();
        }

        let task_ids = |state: &AcpState| -> std::collections::BTreeSet<String> {
            state
                .background_tasks
                .iter()
                .map(|t| t.task_id.clone())
                .collect()
        };
        assert!(
            !task_ids(&live).contains(&ids[0]),
            "the live fold evicts the oldest"
        );
        assert_eq!(task_ids(&cold), task_ids(&live));
        assert!(cold
            .background_tasks
            .iter()
            .any(|t| t.task_id == newest
                && t.status == crate::acp::state::BackgroundTaskStatus::Running));
    }

    /// An older open task that finishes after a newer id restarts takes the
    /// slot that restart freed, as the live fold gives it.
    #[test]
    fn an_older_task_finishing_after_a_restart_keeps_its_slot() {
        use crate::acp::state::MAX_FINISHED_BACKGROUND_TASKS;

        let (_tmp, store) = open_store(3);
        let ids: Vec<String> = (0..=MAX_FINISHED_BACKGROUND_TASKS)
            .map(|i| format!("t{i}"))
            .collect();
        let newest = ids.last().unwrap();
        let mut events = vec![task_started("older", false)];
        for id in &ids {
            events.extend([task_started(id, false), task_finished(id)]);
        }
        events.extend([task_started(newest, false), task_finished("older")]);
        events.extend((0..150).map(|_| Event::AgentMessageChunk {
            text: "x".into(),
            message_id: None,
        }));
        let live = record_and_fold(&store, events);

        assert!(live.background_tasks.iter().any(|t| t.task_id == "older"));
        assert_eq!(fold_log(&store).background_tasks, live.background_tasks);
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

    /// Nothing guarantees an adapter task id stays unique for a session, so a
    /// finish only closes the starts before it.
    #[test]
    fn a_reused_task_id_is_open_after_its_earlier_finish() {
        let (_tmp, store) = open_store(1000);
        let started = |tool_call_id: &str| Event::BackgroundTaskStarted {
            task_id: "t".into(),
            tool_call_id: Some(tool_call_id.into()),
            description: Some("sleep".into()),
            workflow: None,
            started_at: None,
        };
        let finished = || Event::BackgroundTaskFinished {
            task_id: "t".into(),
            status: None,
            exit_code: None,
            ended_at: None,
        };
        store.record("s-1", 1, &started("toolu_old")).unwrap();
        assert!(store.has_in_flight_turn("s-1"));
        store.record("s-1", 2, &finished()).unwrap();
        assert!(store.unresolved_background_task_ids("s-1").is_empty());
        assert!(!store.has_in_flight_turn("s-1"));
        store.record("s-1", 3, &started("toolu_reused")).unwrap();
        store.record("s-1", 4, &started("toolu_latest")).unwrap();
        store.record("s-2", 1, &finished()).unwrap();
        assert_eq!(
            store.unresolved_background_task_launches("s-1"),
            [BackgroundTaskLaunch {
                task_id: "t".into(),
                tool_call_id: Some("toolu_latest".into()),
                workflow: None,
                workflow_agents: WorkflowAgents::default(),
            }]
        );
        assert!(store.has_in_flight_turn("s-1"));
        assert_eq!(
            store.unresolved_background_task_ids("s-1"),
            ["t".to_string()]
        );
    }

    #[test]
    fn unresolved_background_task_ids_skip_finished_tasks() {
        let (_tmp, store) = open_store(1000);
        let started = |id: &str| Event::BackgroundTaskStarted {
            task_id: id.into(),
            tool_call_id: None,
            description: Some("sleep".into()),
            workflow: None,
            started_at: None,
        };
        store.record("s-1", 1, &started("t-1")).unwrap();
        store.record("s-1", 2, &started("t-2")).unwrap();
        store
            .record(
                "s-1",
                3,
                &Event::BackgroundTaskFinished {
                    task_id: "t-1".into(),
                    status: None,
                    exit_code: None,
                    ended_at: None,
                },
            )
            .unwrap();
        assert_eq!(
            store.unresolved_background_task_ids("s-1"),
            ["t-2".to_string()]
        );
        assert!(store.unresolved_background_task_ids("s-2").is_empty());
    }

    #[test]
    fn unresolved_workflow_run_ids_skip_finished_runs_and_renewals() {
        let (_tmp, store) = open_store(1000);
        let started = |id: &str| Event::WorkflowRunStarted {
            run_id: id.into(),
            started_at: None,
        };
        store.record("s-1", 1, &started("a")).unwrap();
        store.record("s-1", 2, &started("b")).unwrap();
        store.record("s-1", 3, &started("a")).unwrap();
        store
            .record("s-1", 4, &Event::WorkflowRunFinished { run_id: "b".into() })
            .unwrap();
        // A reused id: the last start is open, so it is listed exactly once.
        store.record("s-1", 5, &started("c")).unwrap();
        store
            .record("s-1", 6, &Event::WorkflowRunFinished { run_id: "c".into() })
            .unwrap();
        store.record("s-1", 7, &started("c")).unwrap();
        let mut open = store.unresolved_workflow_run_ids("s-1");
        open.sort();
        assert_eq!(open, ["a".to_string(), "c".to_string()]);
        assert!(store.unresolved_workflow_run_ids("s-2").is_empty());
    }

    /// A workflow run's resume carries its launch and what the log recorded
    /// for its agents, and those agents stay out of the generic agent resume.
    #[test]
    fn an_open_workflow_resumes_with_its_recorded_agents() {
        let (_tmp, store) = open_store(1000);
        let launch = WorkflowLaunch {
            run_id: "wf_1".into(),
            name: "drafts".into(),
            summary: Some("draft them".into()),
            transcript_dir: "/home/u/.claude/wf_1".into(),
        };
        let workflow_agent = |agent_id: &str, run_id: &str| {
            let mut event = bg_launched(
                agent_id,
                &format!("/home/u/.claude/wf_1/agent-{agent_id}.jsonl"),
            );
            if let Event::BackgroundAgentLaunched { workflow, .. } = &mut event {
                *workflow = Some(WorkflowRef {
                    run_id: run_id.into(),
                    name: "drafts".into(),
                    phase: "Draft".into(),
                });
            }
            event
        };
        record_from(
            &store,
            "s-1",
            1,
            [
                Event::BackgroundTaskStarted {
                    task_id: "wfx".into(),
                    tool_call_id: Some("toolu_wf".into()),
                    description: Some("drafts".into()),
                    workflow: Some(launch.clone()),
                    started_at: None,
                },
                workflow_agent("a1", "wf_1"),
                workflow_agent("a2", "wf_1"),
                workflow_agent("other-run", "wf_2"),
                bg_launched("plain", "/tmp/plain.jsonl"),
                Event::BackgroundAgentCompleted {
                    agent_id: "a1".into(),
                    status: BackgroundAgentStatus::Completed,
                    tools: Vec::new(),
                    result: None,
                    warning: None,
                    ended_at: crate::time::Timestamp::now(),
                },
            ],
        );
        assert_eq!(
            store.unresolved_background_task_launches("s-1"),
            [BackgroundTaskLaunch {
                task_id: "wfx".into(),
                tool_call_id: Some("toolu_wf".into()),
                workflow: Some(launch),
                workflow_agents: WorkflowAgents {
                    launched: ["a1".to_string(), "a2".to_string()].into(),
                    completed: ["a1".to_string()].into(),
                },
            }]
        );
        let generic: Vec<String> = store
            .unresolved_background_agent_launches("s-1")
            .into_iter()
            .map(|l| l.agent_id)
            .collect();
        assert_eq!(generic, ["plain"]);
        // Teardown still sees every open agent, workflow ones included.
        assert_eq!(
            store.unresolved_background_agent_ids("s-1"),
            ["a2", "other-run", "plain"].map(String::from)
        );
    }

    /// Probes find event types through the indexed `discriminant` column, never by
    /// parsing every row. Each assertion fails if its query parses the malformed row.
    #[test]
    fn probes_do_not_parse_unrelated_rows() {
        use crate::acp::elicitations::Elicitation;
        let (_tmp, store) = open_store(0);
        let nonce = Nonce::new();
        let elicitation = Event::ElicitationRequested {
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
        let tool_done = |id: &str| Event::ToolCallCompleted {
            tool_call_id: id.into(),
            is_error: false,
            content: String::new(),
            output: Vec::new(),
            completed_at: crate::time::Timestamp::now(),
            async_subagent: false,
        };
        record_from(
            &store,
            "s-1",
            1,
            [
                user_prompt("first"),
                agent_chunk("first turn"),
                stopped("prompt_complete"),
                user_prompt("second"),
                bg_launched("bg-1", ""),
                elicitation,
                Event::ToolCallStarted {
                    tool_call: tool_call("tc-open"),
                },
                Event::ToolCallStarted {
                    tool_call: tool_call("tc-done"),
                },
                tool_done("tc-done"),
            ],
        );
        // An unprompted turn the rate limit interrupted.
        record_from(
            &store,
            "s-2",
            1,
            [agent_chunk("work"), stopped("rate_limited")],
        );
        {
            let conn = store.hold_writer();
            for id in ["s-1", "s-2"] {
                events::insert_event(&conn, &store.schema, id, 100, "{\"Opaque\":{", 0).unwrap();
            }
        }

        assert_eq!(store.unresolved_elicitation_nonces("s-1"), [nonce]);
        assert_eq!(store.try_in_flight_turn("s-1"), Some(true));
        assert!(store.rate_limit_interrupted_agent_turn("s-2"));
        // Fails closed (true) if a tool filter parses the malformed row, still in this epoch.
        assert!(store.has_open_tool_call_in_epoch("s-1"));
        store.record("s-1", 101, &tool_done("tc-open")).unwrap();
        assert!(!store.has_open_tool_call_in_epoch("s-1"));
        // A closed prompt leaves the background agent as the open work.
        store
            .record("s-1", 102, &stopped("prompt_complete"))
            .unwrap();
        assert_eq!(store.try_in_flight_turn("s-1"), Some(true));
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
        assert_eq!(turn.end_seq, 8);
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
}
