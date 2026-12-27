//! Session-state probes derived from the log: turns, pending requests, and snapshots.

use std::collections::HashMap;

use crate::acp::establishment::{NativeResourceSelector, NativeResourceWitness};
use crate::acp::event_sender::{EventMetadata, LegacyIdleQuota, NativeAutonomousIdentity};
use anyhow::Result;
use rusqlite::{params, OptionalExtension};
use std::sync::Arc;

use super::{
    decode_logged, logged, query_strings, ControlKnowledge, EventStore, StoredEvent,
    NON_SUBSTANTIVE_EVENT_DISCRIMINANTS,
};
use crate::acp::approvals::{Approval, Nonce};
use crate::acp::state::{
    BackgroundTaskLaunch, Event, MonitorTask, Plan, RateLimitInfo, SubagentRecord, TurnIdentity,
    WorkflowAgents,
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

pub struct TerminalRepairLimit {
    pub info: RateLimitInfo,
    pub autonomous: Option<Arc<NativeAutonomousIdentity>>,
}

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
    pub witness: Option<std::sync::Arc<crate::acp::establishment::NativeResourceWitness>>,
}

/// Only a matching allocation's later completion can retire its launch.
const UNRESOLVED_BACKGROUND_AGENT_WHERE: &str = "
     FROM acp_events AS started
     WHERE started.session_id = ?1
       AND started.discriminant = 'BackgroundAgentLaunched'
       AND json_extract(started.event_json, '$.BackgroundAgentLaunched.agent_id') IS NOT NULL
       AND NOT EXISTS (
           SELECT 1 FROM acp_events later
           WHERE later.session_id = started.session_id
             AND later.discriminant = started.discriminant AND later.seq > started.seq
             AND json_extract(later.event_json, '$.BackgroundAgentLaunched.agent_id') =
                 json_extract(started.event_json, '$.BackgroundAgentLaunched.agent_id')
             AND (json_extract(later.qualification_json, '$.resource_ref') IS NOT NULL
                 OR json_extract(started.qualification_json, '$.resource_ref') IS NULL)
       )
       AND NOT EXISTS (
           SELECT 1 FROM acp_events finished
           WHERE finished.session_id = started.session_id
             AND finished.discriminant = 'BackgroundAgentCompleted' AND finished.seq > started.seq
             AND json_extract(finished.event_json, '$.BackgroundAgentCompleted.agent_id') =
                 json_extract(started.event_json, '$.BackgroundAgentLaunched.agent_id')
             AND json_extract(finished.qualification_json, '$.resource_ref')
                 IS json_extract(started.qualification_json, '$.resource_ref')
       )
     ORDER BY started.seq ASC";

const UNRESOLVED_BACKGROUND_TASKS_SQL: &str =
    "SELECT json_extract(started.event_json, '$.BackgroundTaskStarted.task_id') AS task_id,
            json_extract(started.event_json, '$.BackgroundTaskStarted.tool_call_id'),
            json_extract(started.event_json, '$.BackgroundTaskStarted.workflow'),
            started.scope, started.qualification_json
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
             AND (json_extract(later.qualification_json, '$.resource_ref') IS NOT NULL
                 OR json_extract(started.qualification_json, '$.resource_ref') IS NULL)
       )
       AND NOT EXISTS (
           SELECT 1 FROM acp_events AS finished
           WHERE finished.session_id = ?1
             AND finished.discriminant = 'BackgroundTaskFinished'
             AND finished.seq > started.seq
             AND json_extract(finished.event_json, '$.BackgroundTaskFinished.task_id') =
                 json_extract(started.event_json, '$.BackgroundTaskStarted.task_id')
             AND json_extract(finished.qualification_json, '$.resource_ref')
                 IS json_extract(started.qualification_json, '$.resource_ref')
       )
     ORDER BY started.seq ASC";

/// Monitor tasks whose wait still stands. Kept apart from busy checks.
const ARMED_MONITOR_TASKS_SQL: &str =
    "SELECT json_extract(started.event_json, '$.MonitorTaskStarted.task_id'),
            json_extract(started.event_json, '$.MonitorTaskStarted.tool_call_id'),
            wait.timeout_ms,
            started.scope, started.qualification_json
     FROM acp_events AS started
     JOIN acp_waits AS wait
       ON wait.session_id = started.session_id
      AND wait.owner = json_extract(started.event_json, '$.MonitorTaskStarted.task_id')
     WHERE started.session_id = ?1
       AND started.discriminant = 'MonitorTaskStarted'
       AND NOT EXISTS (
           SELECT 1 FROM acp_events AS later
           WHERE later.session_id = started.session_id
             AND later.discriminant = started.discriminant
             AND later.seq > started.seq
             AND json_extract(later.event_json, '$.MonitorTaskStarted.task_id') = wait.owner
             AND (json_extract(later.qualification_json, '$.resource_ref') IS NOT NULL
                 OR json_extract(started.qualification_json, '$.resource_ref') IS NULL)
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

/// Every subagent the log holds after the last `AgentSwitched`.
const LOGGED_SUBAGENT_IDS_SQL: &str = "SELECT DISTINCT
            json_extract(event_json, '$.SubagentUpdated.subagent.session_id')
     FROM acp_events
     WHERE session_id = ?1
       AND discriminant = 'SubagentUpdated'
       AND seq > COALESCE((SELECT MAX(seq) FROM acp_events
                           WHERE session_id = ?1
                             AND discriminant = 'AgentSwitched'), 0)";

/// Group child allocations once for all retained workflow parents.
fn workflow_agents(
    conn: &rusqlite::Connection,
    session_id: &str,
) -> Result<HashMap<String, HashMap<Option<uuid::Uuid>, WorkflowAgents>>> {
    const SQL: &str = "
        SELECT json_extract(started.event_json, '$.BackgroundAgentLaunched.agent_id'),
               json_extract(started.event_json, '$.BackgroundAgentLaunched.output_file'),
               json_extract(started.event_json, '$.BackgroundAgentLaunched.tool_call_id'),
               started.scope, started.qualification_json,
               json_extract(started.event_json, '$.BackgroundAgentLaunched.workflow.run_id'),
               EXISTS (
                   SELECT 1 FROM acp_events finished
                   WHERE finished.session_id = started.session_id
                     AND finished.discriminant = 'BackgroundAgentCompleted'
                     AND finished.seq > started.seq
                     AND json_extract(finished.event_json, '$.BackgroundAgentCompleted.agent_id') =
                         json_extract(started.event_json, '$.BackgroundAgentLaunched.agent_id')
                     AND json_extract(finished.qualification_json, '$.resource_ref')
                         IS json_extract(started.qualification_json, '$.resource_ref')
               )
        FROM acp_events started
        WHERE started.session_id = ?1 AND started.discriminant = 'BackgroundAgentLaunched'
          AND json_extract(started.event_json, '$.BackgroundAgentLaunched.workflow.run_id') IS NOT NULL
        ORDER BY started.seq ASC";
    let mut statement = conn.prepare_cached(SQL)?;
    let mut rows = statement.query([session_id])?;
    let mut groups: HashMap<String, HashMap<Option<uuid::Uuid>, WorkflowAgents>> = HashMap::new();
    while let Some(row) = rows.next()? {
        let agent: String = row.get(0)?;
        let run = optional_text(row, 5)?.ok_or_else(|| invalid_launch("workflow run is absent"))?;
        let witness = launch_witness(row, 3, 4, session_id)?;
        let parent = match witness.as_deref() {
            Some(witness) => {
                if !witness.matches_agent_launch(
                    &agent,
                    optional_text(row, 2)?.unwrap_or_default(),
                    optional_text(row, 1)?.unwrap_or_default(),
                    Some(run),
                ) {
                    return Err(invalid_launch(
                        "workflow resource selector differs from its launch",
                    )
                    .into());
                }
                match witness.selector.as_ref() {
                    NativeResourceSelector::WorkflowChild {
                        parent_allocation, ..
                    } => Some(*parent_allocation),
                    _ => {
                        return Err(
                            invalid_launch("workflow launch has no parent allocation").into()
                        )
                    }
                }
            }
            None => None,
        };
        if !groups.contains_key(run) {
            groups.insert(run.to_owned(), HashMap::new());
        }
        let known = groups
            .get_mut(run)
            .expect("run inserted")
            .entry(parent)
            .or_default();
        known.launched.insert(agent.clone());
        if row.get::<_, bool>(6)? {
            known.completed.insert(agent.clone());
        } else {
            known.completed.remove(&agent);
        }
        if let Some(witness) = witness {
            known.resources.insert(agent, witness);
        }
    }
    Ok(groups)
}

fn invalid_launch(message: &'static str) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        4,
        rusqlite::types::Type::Text,
        anyhow::anyhow!(message).into(),
    )
}

fn optional_text<'a>(
    row: &'a rusqlite::Row<'_>,
    column: usize,
) -> rusqlite::Result<Option<&'a str>> {
    row.get_ref(column)?.as_str_or_null().map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            column,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}

fn launch_witness(
    row: &rusqlite::Row<'_>,
    scope: usize,
    qualification: usize,
    session_id: &str,
) -> rusqlite::Result<Option<Arc<NativeResourceWitness>>> {
    let metadata =
        EventMetadata::decode_private(row.get(scope)?, optional_text(row, qualification)?)
            .map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    qualification,
                    rusqlite::types::Type::Text,
                    error.into(),
                )
            })?;
    if let Some(witness) = metadata.resource_witness.as_deref() {
        if witness.session_id != session_id || metadata.host_action || metadata.availability_denial
        {
            return Err(invalid_launch(
                "resource qualification has a different owner or role",
            ));
        }
    } else if metadata.resource_ref.is_some() {
        return Err(invalid_launch("resource launch has no first-I/O witness"));
    }
    Ok(metadata.resource_witness)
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
    ) -> Option<Vec<(StoredEvent, Option<Timestamp>)>> {
        let sql = "SELECT seq, event_json, created_at, scope, qualification_json FROM acp_events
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
        let read = || -> Result<_> {
            let conn = self.reader();
            let mut statement = conn.prepare(sql)?;
            let mut rows = statement.query(params![session_id, i64::try_from(seq)?, row_ids])?;
            let mut results = Vec::new();
            while let Some(row) = rows.next()? {
                let seq = u64::try_from(row.get::<_, i64>(0)?)?;
                let event: Event = serde_json::from_str(row.get_ref(1)?.as_str()?)?;
                let at = Timestamp::from_millis(row.get(2)?);
                let metadata =
                    EventMetadata::decode_private(row.get(3)?, row.get_ref(4)?.as_str_or_null()?)?;
                metadata.validate_for_event(&event)?;
                results.push((
                    StoredEvent {
                        seq,
                        event: Arc::new(event),
                        metadata,
                    },
                    at,
                ));
            }
            Ok(results)
        };
        match read() {
            Ok(results) => Some(results),
            Err(error) => {
                tracing::warn!(target: "acp.event_store", %session_id, %error, "read prompt handoffs");
                None
            }
        }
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

    /// The first prompt and its turn's prose, capped at `max_agent_bytes`.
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
                Event::Stopped { .. } | Event::AgentStartupError { .. }
                    if first_prompt.is_some() =>
                {
                    break
                }
                event if first_prompt.is_some() && event.is_channel_loss() => break,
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
    /// the previous turn end (`Stopped`, `AgentStartupError`, or native channel loss) up to
    /// that one, keeping at most about `max_bytes` from its end. `truncated` is set when text
    /// was left out or the start of the turn may have been pruned. `Some(None)` when no turn
    /// completed cleanly, `None` when a query or a row decode failed.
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
                concat!(
                    "SELECT MAX(seq) FROM acp_events
                     WHERE session_id = ?1
                       AND (discriminant IN ('Stopped', 'AgentStartupError') OR ",
                    native_channel_loss_sql!("event_json"),
                    ") AND seq < ?2"
                ),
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

    /// Nonces whose responders were neither resolved nor invalidated by loss.
    pub fn unresolved_approval_nonces(&self, session_id: &str) -> Vec<Nonce> {
        query_strings(
            &self.conn(),
            concat!(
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
               AND NOT EXISTS (
                   SELECT 1 FROM acp_events loss
                   WHERE loss.session_id = ?1
                     AND loss.discriminant = 'AcpConnectionUnavailable'
                     AND ",
                native_channel_loss_sql!("loss.event_json"),
                "
                     AND loss.seq > acp_events.seq
               )
             ORDER BY seq ASC"
            ),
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

    /// Every subagent the log holds, so a `session/load` replay leaves them as logged.
    pub fn logged_subagent_ids(&self, session_id: &str) -> std::collections::HashSet<String> {
        query_strings(
            &self.conn(),
            LOGGED_SUBAGENT_IDS_SQL,
            "logged_subagent_ids",
            session_id,
        )
        .into_iter()
        .collect()
    }

    fn has_open_subagent(&self, session_id: &str) -> Result<bool> {
        Ok(self
            .reader()
            .prepare_cached(OPEN_SUBAGENTS_SQL)?
            .exists(params![session_id])?)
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

    /// Unresolved background tasks and armed monitors.
    pub fn unresolved_background_task_launches(
        &self,
        session_id: &str,
    ) -> Result<Vec<BackgroundTaskLaunch>> {
        let conn = self.conn();
        let tx = conn.unchecked_transaction()?;
        let mut launches = {
            let mut statement = tx.prepare_cached(UNRESOLVED_BACKGROUND_TASKS_SQL)?;
            let rows = statement.query_map([session_id], |row| {
                let workflow = optional_text(row, 2)?
                    .map(serde_json::from_str)
                    .transpose()
                    .map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            2,
                            rusqlite::types::Type::Text,
                            Box::new(error),
                        )
                    })?;
                let launch = BackgroundTaskLaunch {
                    task_id: row.get(0)?,
                    tool_call_id: row.get(1)?,
                    workflow,
                    workflow_agents: WorkflowAgents::default(),
                    monitor: None,
                    witness: launch_witness(row, 3, 4, session_id)?,
                };
                if launch.witness.as_ref().is_some_and(|witness| {
                    !witness.matches_task_launch(
                        &launch.task_id,
                        launch.tool_call_id.as_deref(),
                        launch.workflow.as_ref(),
                    )
                }) {
                    return Err(invalid_launch(
                        "task resource selector differs from its launch",
                    ));
                }
                Ok(launch)
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        if launches.iter().any(|launch| launch.workflow.is_some()) {
            let mut groups = workflow_agents(&tx, session_id)?;
            for launch in &mut launches {
                if let Some(workflow) = &launch.workflow {
                    let allocation = launch.witness.as_ref().map(|witness| witness.allocation);
                    launch.workflow_agents = groups
                        .get_mut(&workflow.run_id)
                        .and_then(|parents| parents.remove(&allocation))
                        .unwrap_or_default();
                }
            }
        }
        {
            let mut statement = tx.prepare_cached(ARMED_MONITOR_TASKS_SQL)?;
            let mut rows = statement.query([session_id])?;
            while let Some(row) = rows.next()? {
                let launch = BackgroundTaskLaunch {
                    task_id: row.get(0)?,
                    tool_call_id: Some(row.get(1)?),
                    workflow: None,
                    workflow_agents: WorkflowAgents::default(),
                    monitor: Some(MonitorTask {
                        timeout_ms: row
                            .get::<_, Option<i64>>(2)?
                            .and_then(|ms| ms.try_into().ok()),
                    }),
                    witness: launch_witness(row, 3, 4, session_id)?,
                };
                if launch.witness.as_ref().is_some_and(|witness| {
                    !witness.matches_task_launch(
                        &launch.task_id,
                        launch.tool_call_id.as_deref(),
                        None,
                    )
                }) {
                    return Err(invalid_launch(
                        "monitor resource selector differs from its launch",
                    )
                    .into());
                }
                launches.push(launch);
            }
        }
        tx.commit()?;
        Ok(launches)
    }

    /// Standalone launch payload and qualification are read from the same SQLite row.
    pub fn unresolved_background_agent_launches(
        &self,
        session_id: &str,
    ) -> Result<Vec<UnresolvedBackgroundAgentLaunch>> {
        self.unresolved_background_agent_launches_inner(session_id, false)
    }

    /// Tracking retirement includes workflow children even after their parent task ended.
    pub fn unresolved_background_agent_tracking_launches(
        &self,
        session_id: &str,
    ) -> Result<Vec<UnresolvedBackgroundAgentLaunch>> {
        self.unresolved_background_agent_launches_inner(session_id, true)
    }

    fn unresolved_background_agent_launches_inner(
        &self,
        session_id: &str,
        include_workflows: bool,
    ) -> Result<Vec<UnresolvedBackgroundAgentLaunch>> {
        let conn = self.conn();
        let sql = format!(
            "SELECT json_extract(started.event_json, '$.BackgroundAgentLaunched.agent_id'),
                    json_extract(started.event_json, '$.BackgroundAgentLaunched.output_file'),
                    json_extract(started.event_json, '$.BackgroundAgentLaunched.workflow') IS NOT NULL,
                    json_extract(started.event_json, '$.BackgroundAgentLaunched.tool_call_id'),
                    started.scope, started.qualification_json,
                    json_extract(started.event_json, '$.BackgroundAgentLaunched.workflow.run_id')
             {UNRESOLVED_BACKGROUND_AGENT_WHERE}"
        );
        let mut statement = conn.prepare(&sql)?;
        let rows = statement.query_map([session_id], |row| {
            let workflow = row.get::<_, bool>(2)?;
            if workflow && !include_workflows {
                return Ok(None);
            }
            let workflow_run: Option<String> = row.get(6)?;
            if workflow && workflow_run.is_none() {
                return Err(invalid_launch("workflow agent launch has no run identity"));
            }
            let launch = UnresolvedBackgroundAgentLaunch {
                tool_call_id: optional_text(row, 3)?.unwrap_or_default().to_owned(),
                agent_id: row.get(0)?,
                output_file: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                witness: launch_witness(row, 4, 5, session_id)?,
            };

            if launch.witness.as_ref().is_some_and(|witness| {
                !witness.matches_agent_launch(
                    &launch.agent_id,
                    &launch.tool_call_id,
                    &launch.output_file,
                    workflow_run.as_deref(),
                )
            }) {
                return Err(invalid_launch(
                    "agent resource selector differs from its launch",
                ));
            }
            Ok(Some(launch))
        })?;
        Ok(rows
            .filter_map(|row| row.transpose())
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Full payloads of unresolved approval requests, in request order.
    pub fn pending_approval_requests(&self, session_id: &str) -> Vec<Approval> {
        query_strings(
            &self.conn(),
            concat!(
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
               AND NOT EXISTS (
                   SELECT 1 FROM acp_events loss
                   WHERE loss.session_id = ?1
                     AND loss.discriminant = 'AcpConnectionUnavailable'
                     AND ",
                native_channel_loss_sql!("loss.event_json"),
                "
                     AND loss.seq > acp_events.seq
               )
             ORDER BY seq ASC"
            ),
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

    /// Elicitation nonces whose responders remain available.
    pub fn unresolved_elicitation_nonces(&self, session_id: &str) -> Vec<Nonce> {
        query_strings(
            &self.conn(),
            concat!("SELECT json_extract(event_json, '$.ElicitationRequested.elicitation.nonce') AS nonce
             FROM acp_events
             WHERE session_id = ?1
               AND discriminant = 'ElicitationRequested'
               AND json_extract(event_json, '$.ElicitationRequested.elicitation.nonce') NOT IN (
                   SELECT json_extract(event_json, '$.ElicitationResolved.nonce')
                   FROM acp_events
                   WHERE session_id = ?1
                     AND discriminant = 'ElicitationResolved'
               )
               AND NOT EXISTS (
                   SELECT 1 FROM acp_events loss
                   WHERE loss.session_id = ?1
                     AND loss.discriminant = 'AcpConnectionUnavailable'
                     AND ", native_channel_loss_sql!("loss.event_json"), "
                     AND loss.seq > acp_events.seq
               )"),
            "unresolved_elicitation_nonces",
            session_id,
        )
        .into_iter()
        .map(Nonce)
        .collect()
    }

    pub fn has_in_flight_main_turn(&self, session_id: &str) -> Result<ControlKnowledge<bool>> {
        self.with_control_snapshot(session_id, |_, cursor| Ok(cursor.projection.main_open))
    }

    /// Qualified agent output since the last actual turn boundary, including a
    /// turn started by the agent without a host prompt.
    pub fn has_open_agent_turn(&self, session_id: &str) -> Result<ControlKnowledge<bool>> {
        self.with_control_snapshot(session_id, |_, cursor| {
            use ControlKnowledge::{Indeterminate, Known};
            Ok(
                match (
                    cursor.projection.agent_open,
                    cursor.projection.autonomous_open,
                ) {
                    (Known(true), _) | (_, Known(true)) => Known(true),
                    (Known(false), Known(false)) => Known(false),
                    _ => Indeterminate,
                },
            )
        })
    }

    pub fn has_open_turn(&self, session_id: &str) -> Result<ControlKnowledge<bool>> {
        use ControlKnowledge::{Indeterminate, Known};
        let main = self.has_in_flight_turn(session_id)?;
        if main == Known(true) {
            return Ok(main);
        }
        Ok(match (main, self.has_open_agent_turn(session_id)?) {
            (_, Known(true)) => Known(true),
            (Known(false), Known(false)) => Known(false),
            _ => Indeterminate,
        })
    }

    /// A recent background finish also holds the actor until its follow-up
    /// reaches a real turn boundary. Unknown control never authorizes retirement.
    pub fn holds_live_work(&self, session_id: &str) -> Result<ControlKnowledge<bool>> {
        use ControlKnowledge::{Indeterminate, Known};
        let open = self.has_open_turn(session_id)?;
        if open == Known(true) || self.has_open_subagent(session_id)? {
            return Ok(Known(true));
        }
        Ok(match (open, self.has_unhandled_finish(session_id)?) {
            (_, Known(true)) => Known(true),
            (Known(false), Known(false)) => Known(false),
            _ => Indeterminate,
        })
    }

    fn has_unhandled_finish(&self, session_id: &str) -> Result<ControlKnowledge<bool>> {
        use ControlKnowledge::{Indeterminate, Known};
        let stale_cutoff =
            crate::time::Timestamp::now().as_millis() - BACKGROUND_AGENT_STALE_AFTER_MS;
        self.with_control_snapshot(session_id, |conn, cursor| {
            let stopped = match cursor.projection.stopped_through {
                Known(seq) => Some(i64::try_from(seq)?),
                Indeterminate => None,
            };
            let recent: bool = conn.query_row(
                "SELECT EXISTS (
                     SELECT 1 FROM acp_events
                     WHERE session_id = ?1
                       AND discriminant IN ('BackgroundTaskFinished', 'BackgroundAgentCompleted')
                       AND created_at >= ?3
                       AND (?2 IS NULL OR seq > ?2))",
                params![session_id, stopped, stale_cutoff],
                |row| row.get(0),
            )?;
            Ok(if !recent {
                Known(false)
            } else if stopped.is_some() {
                Known(true)
            } else {
                Indeterminate
            })
        })
    }

    pub fn has_unsuccessful_main_outcome(
        &self,
        session_id: &str,
    ) -> Result<ControlKnowledge<bool>> {
        self.with_control_snapshot(session_id, |_, cursor| {
            Ok(cursor.projection.unsuccessful_main)
        })
    }

    /// True while a main turn, background task, workflow run, or recently reporting background agent is open.
    pub fn has_in_flight_turn(&self, session_id: &str) -> Result<ControlKnowledge<bool>> {
        {
            let conn = self.reader();
            if conn
                .prepare_cached(UNRESOLVED_BACKGROUND_TASKS_SQL)?
                .exists(params![session_id])?
                || conn
                    .prepare_cached(UNRESOLVED_WORKFLOW_RUNS_SQL)?
                    .exists(params![session_id])?
            {
                return Ok(ControlKnowledge::Known(true));
            }
        }
        let main = self.has_in_flight_main_turn(session_id)?;
        if main == ControlKnowledge::Known(true) {
            return Ok(main);
        }
        let conn = self.reader();
        let stale_cutoff =
            crate::time::Timestamp::now().as_millis() - BACKGROUND_AGENT_STALE_AFTER_MS;
        let bg_in_flight: i64 = conn.query_row(
            IN_FLIGHT_BACKGROUND_AGENT_SQL,
            params![session_id, stale_cutoff],
            |row| row.get(0),
        )?;
        Ok(if bg_in_flight > 0 {
            ControlKnowledge::Known(true)
        } else {
            main
        })
    }

    /// A sole quota notice and cost marker. Negotiated runs must own the output
    /// through the journal; older Claude adapters can report an idle quota only.
    pub fn terminal_repair_limit(
        &self,
        session_id: &str,
        latest_seq: u64,
    ) -> Result<Option<TerminalRepairLimit>> {
        use ControlKnowledge::Known;
        self.with_control_snapshot(session_id, |conn, cursor| {
            if cursor.seq != latest_seq
                || cursor.projection.main_open != Known(false)
                || !matches!(cursor.projection.park, Known(None))
            {
                return Ok(None);
            }
            let (start, identity) = match cursor.projection.autonomous_open {
                Known(true) => {
                    let Some(run) = Self::autonomous_commit(conn, session_id)?
                        .filter(|run| run.activity() == Known(true))
                    else {
                        return Ok(None);
                    };
                    (run.started, Some(run.identity))
                }
                Known(false) => {
                    // Attachment publishes an assignment even when the Native
                    // conversation did not change.
                    let terminal = conn.query_row(
                        "SELECT COALESCE(MAX(seq), 0) FROM acp_events
                         WHERE session_id = ?1 AND discriminant IN (
                             'Stopped', 'AgentStartupError', 'AcpConnectionUnavailable',
                             'AgentSwitched', 'SessionCleared', 'SessionContextReset'
                         )
                         UNION ALL
                         SELECT COALESCE(MAX(seq), 0) FROM (
                             SELECT seq, sid, LAG(sid) OVER (ORDER BY seq) AS previous
                             FROM (
                                 SELECT seq, json_extract(event_json, '$.AcpSessionAssigned.acp_session_id') AS sid
                                 FROM acp_events WHERE session_id = ?1
                                   AND discriminant = 'AcpSessionAssigned' AND scope IN (?2, ?3)
                             )
                         ) WHERE sid IS NOT previous
                         ORDER BY 1 DESC LIMIT 1",
                        params![
                            session_id,
                            crate::acp::event_sender::EventScope::SessionCurrent as i64,
                            crate::acp::event_sender::EventScope::OperationCurrent as i64,
                        ],
                        |row| row.get::<_, i64>(0),
                    )?;
                    (u64::try_from(terminal)?, None)
                }
                ControlKnowledge::Indeterminate => return Ok(None),
            };
            let mut statement = conn.prepare_cached(
                "SELECT seq, discriminant, event_json, scope, qualification_json
                   FROM acp_events WHERE session_id = ?1 AND seq > ?2 AND seq <= ?3
                   ORDER BY seq",
            )?;
            let mut rows = statement.query(params![
                session_id,
                i64::try_from(start)?,
                i64::try_from(latest_seq)?,
            ])?;
            let mut next = start + 1;
            let mut legacy_source = None;
            let mut text = String::new();
            let mut terminal_usage = false;
            while let Some(row) = rows.next()? {
                if u64::try_from(row.get::<_, i64>(0)?)? != next {
                    return Ok(None);
                }
                next += 1;
                let kind = row.get_ref(1)?.as_str()?;
                match kind {
                    "Stopped" | "UserPromptSent" | "UserDiffCommentsPrompt" | "ToolCallStarted" => {
                        return Ok(None);
                    }
                    "AgentMessageChunk" | "UsageUpdated" => {}
                    _ => continue,
                }
                let qualification = row.get_ref(4)?.as_str_or_null()?;
                let metadata = EventMetadata::decode_private(row.get(3)?, qualification)?;
                if let Some(identity) = &identity {
                    if metadata.native_origin != Some(identity.origin)
                        || metadata.reported_session_id.as_ref() != Some(&identity.root_session_id)
                        || metadata.operation.is_some()
                    {
                        return Ok(None);
                    }
                } else {
                    if metadata.legacy_idle_quota != Some(LegacyIdleQuota::ObservedOutput) {
                        return Ok(None);
                    }
                    let source = (metadata.native_origin, metadata.reported_session_id);
                    if let Some(known) = &legacy_source {
                        if *known != source {
                            return Ok(None);
                        }
                    } else {
                        legacy_source = Some(source);
                    }
                }
                match serde_json::from_str::<Event>(row.get_ref(2)?.as_str()?)? {
                    Event::AgentMessageChunk { text: chunk, .. } => {
                        let chunk = if text.is_empty() {
                            chunk.trim_start()
                        } else {
                            &chunk
                        };
                        if text.len().saturating_add(chunk.len())
                            > crate::acp::state::AGENT_TEXT_MAX_CHARS * 4
                        {
                            return Ok(None);
                        }
                        text.push_str(chunk);
                        terminal_usage = false;
                    }
                    Event::UsageUpdated { usage } => terminal_usage = usage.cost.is_some(),
                    _ => return Ok(None),
                }
            }
            if next != latest_seq + 1 || !terminal_usage {
                return Ok(None);
            }
            Ok(crate::acp::state::rate_limit_from_agent_text(&text).map(|info| {
                TerminalRepairLimit {
                    info,
                    autonomous: identity,
                }
            }))
        })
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
                concat!(
                    "SELECT MAX(seq) FROM acp_events
                 WHERE session_id = ?1
                   AND (discriminant IN ('Stopped', 'AgentStartupError')
                     OR ",
                    native_channel_loss_sql!("event_json"),
                    ")"
                ),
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

    fn fold_log(store: &EventStore) -> crate::acp::state::AcpState {
        let mut state = empty_state();
        for stored in store.replay_from("s-1", 0).unwrap() {
            state
                .apply_scoped_event(stored.seq, &stored.event, &stored.metadata)
                .unwrap();
        }
        state
    }

    #[test]
    fn first_prompt_and_first_turn_context() {
        let (_tmp, store) = open_store(1000);
        assert!(store.first_user_prompt("s-1").is_none());
        assert!(store.first_turn_context("s-1", 4096).is_none());
        store
            .record(
                "s-1",
                1,
                &user_prompt("first prompt"),
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
        store
            .record(
                "s-1",
                2,
                &user_prompt("second prompt"),
                &crate::acp::event_sender::EventMetadata::history(),
            )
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
    fn admitted_main_and_background_work_have_independent_knowledge() {
        use ControlKnowledge::{Indeterminate, Known};
        let progress = || Event::BackgroundAgentProgress {
            agent_id: "bg-1".into(),
            status: BackgroundAgentStatus::Running,
            tool_count: 1,
            tools: vec![],
            last_tool: None,
            last_text: None,
            at: crate::time::Timestamp::now(),
        };
        for (events, main, any) in [
            (
                vec![user_prompt("explicit but not admitted")],
                Known(false),
                Known(false),
            ),
            (
                vec![
                    user_prompt("go"),
                    Event::ThinkingStarted,
                    agent_chunk("work"),
                ],
                Known(true),
                Known(true),
            ),
            (
                vec![
                    user_prompt("go"),
                    Event::ThinkingStarted,
                    stopped("prompt_complete"),
                ],
                Known(false),
                Known(false),
            ),
            (
                vec![user_prompt("go"), Event::startup_error("boom")],
                Known(false),
                Known(false),
            ),
            (
                vec![
                    user_prompt("first"),
                    Event::ThinkingStarted,
                    stopped("prompt_complete"),
                    user_prompt("second"),
                    Event::ThinkingStarted,
                ],
                Known(true),
                Known(true),
            ),
            (
                vec![stopped("prompt_complete"), progress()],
                Known(false),
                Known(true),
            ),
            (
                vec![stopped("rate_limited"), progress()],
                Known(false),
                Known(true),
            ),
        ] {
            let (_tmp, store) = open_store(0);
            record_projection(&store, "s", 1, events);
            assert_eq!(store.has_in_flight_main_turn("s").unwrap(), main);
            assert_eq!(store.has_in_flight_turn("s").unwrap(), any);
        }
        let (_tmp, store) = open_store(0);
        store
            .record("s", 2, &progress(), &EventMetadata::history())
            .unwrap();
        assert_eq!(store.has_in_flight_main_turn("s").unwrap(), Indeterminate);
        assert_eq!(store.has_in_flight_turn("s").unwrap(), Known(true));
        let completed = Event::BackgroundAgentCompleted {
            agent_id: "bg-1".into(),
            status: BackgroundAgentStatus::Completed,
            tools: vec![],
            result: None,
            warning: None,
            ended_at: crate::time::Timestamp::now(),
        };
        store
            .record("s", 3, &completed, &EventMetadata::history())
            .unwrap();
        assert_eq!(store.has_in_flight_turn("s").unwrap(), Indeterminate);
        // A stale progress record does not turn unknown main state into known idle.
        let stale =
            crate::time::Timestamp::now().as_millis() - BACKGROUND_AGENT_STALE_AFTER_MS - 60_000;
        store.record_at("stale", 2, &progress(), stale).unwrap();
        assert_eq!(store.has_in_flight_turn("stale").unwrap(), Indeterminate);
    }

    #[test]
    fn unsuccessful_main_outcome_survives_historical_ambient_rows_until_host_boundary() {
        use ControlKnowledge::Known;
        for reason in [
            "prompt_failed",
            "prompt_rejected",
            "rate_limited",
            crate::acp::state::RATE_LIMIT_EXHAUSTED_RETRIES_REASON,
        ] {
            for boundary in [
                user_prompt("next explicit prompt"),
                Event::UserDiffCommentsPrompt {
                    intro: String::new(),
                    outro: String::new(),
                    is_multi_repo: false,
                    comments: vec![],
                    assembled_markdown: "review".into(),
                },
                stopped("prompt_complete"),
                Event::SessionCleared,
                Event::AgentSwitched {
                    from: "claude".into(),
                    to: "codex".into(),
                    reason: "explicit".into(),
                },
            ] {
                let (_tmp, store) = open_store(0);
                record_projection(
                    &store,
                    "s",
                    1,
                    [
                        user_prompt("original"),
                        Event::ThinkingStarted,
                        stopped(reason),
                    ],
                );
                record_from(
                    &store,
                    "s",
                    4,
                    [
                        agent_chunk("ambient"),
                        stopped("agent_idle"),
                        Event::PromptRuntimeError {
                            message: "later diagnostic".into(),
                            evidence: None,
                            native_subject: None,
                        },
                        Event::AcpSessionAssigned {
                            acp_session_id: "read-only".into(),
                            connection_ready: false,
                            native_subject: None,
                        },
                    ],
                );
                assert_eq!(
                    store.has_unsuccessful_main_outcome("s").unwrap(),
                    Known(true)
                );
                assert_eq!(store.has_in_flight_main_turn("s").unwrap(), Known(false));
                store
                    .record("s", 8, &boundary, &EventMetadata::host(&boundary))
                    .unwrap();
                assert_eq!(
                    store.has_unsuccessful_main_outcome("s").unwrap(),
                    Known(false)
                );
            }
        }
        // An owned diagnostic is terminal; historical ambient diagnostics are not.
        let (_tmp, store) = open_store(0);
        record_projection(
            &store,
            "s",
            1,
            [
                user_prompt("work"),
                Event::ThinkingStarted,
                Event::PromptRuntimeError {
                    message: "failed".into(),
                    evidence: None,
                    native_subject: None,
                },
            ],
        );
        assert_eq!(store.has_in_flight_main_turn("s").unwrap(), Known(false));
        assert_eq!(
            store.has_unsuccessful_main_outcome("s").unwrap(),
            Known(true)
        );
    }

    #[test]
    fn continuation_projection_read_errors_remain_errors() {
        let (_tmp, store) = open_store(0);
        store
            .conn()
            .execute_batch("DROP TABLE acp_rate_limit_budgets")
            .unwrap();
        assert!(store.has_in_flight_main_turn("s").is_err());
        assert!(store.has_unsuccessful_main_outcome("s").is_err());
        assert!(store.has_in_flight_turn("s").is_err());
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
            record_projection(&store, &id, 1, events);
            assert_eq!(
                store.holds_live_work(&id).unwrap(),
                ControlKnowledge::Known(holds),
                "case {i}"
            );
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
                provenance: None,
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
        let root_done = || {
            [
                user_prompt("go"),
                Event::ThinkingStarted,
                stopped("prompt_complete"),
            ]
        };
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
            record_projection(&store, &id, 1, root_done().into_iter().chain(events));
            assert_eq!(
                store.holds_live_work(&id).unwrap(),
                ControlKnowledge::Known(holds),
                "case {i}"
            );
        }
    }

    #[test]
    fn active_subagents_stay_in_announcement_order() {
        use crate::acp::state::SubagentState;
        let (_tmp, store) = open_store(1000);
        let child = |id: &str, state| Event::SubagentUpdated {
            subagent: SubagentRecord {
                session_id: id.into(),
                parent_session_id: "root".into(),
                provenance: None,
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

    /// A failed query is an error, never "no live work"; every aggregate
    /// preserves the failure and recovers after the store becomes readable.
    #[test]
    fn a_failed_query_is_unknown_not_idle() {
        let (_tmp, store) = open_store(1000);
        record_projection(
            &store,
            "s",
            1,
            vec![user_prompt("go"), stopped("prompt_complete")],
        );
        assert_eq!(
            store.holds_live_work("s").unwrap(),
            ControlKnowledge::Known(false)
        );

        store.test_set_unavailable(true);
        assert!(store.has_in_flight_main_turn("s").is_err());
        assert!(store.has_open_agent_turn("s").is_err());
        assert!(store.has_open_turn("s").is_err());
        assert!(store.holds_live_work("s").is_err());
        assert!(store.has_in_flight_turn("s").is_err());

        store.test_set_unavailable(false);
        assert_eq!(
            store.holds_live_work("s").unwrap(),
            ControlKnowledge::Known(false)
        );
    }

    /// An unhandled finish whose follow-up turn never came does not hold the
    /// runner forever.
    #[test]
    fn an_old_unhandled_finish_no_longer_holds_live_work() {
        let (_tmp, store) = open_store(1000);
        let old =
            crate::time::Timestamp::now().as_millis() - (BACKGROUND_AGENT_STALE_AFTER_MS + 60_000);
        let finished = Event::BackgroundTaskFinished {
            task_id: "t".into(),
            status: None,
            exit_code: None,
            ended_at: None,
        };
        record_projection(
            &store,
            "s",
            1,
            [user_prompt("go"), stopped("prompt_complete"), finished],
        );
        store
            .conn()
            .execute(
                "UPDATE acp_events SET created_at=?2 WHERE session_id=?1",
                params!["s", old],
            )
            .unwrap();
        assert_eq!(
            store.holds_live_work("s").unwrap(),
            ControlKnowledge::Known(false)
        );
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
                    connection_ready: false,
                    native_subject: None,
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

        // A failed request leaves the actual responders actionable. Native loss
        // retires those controls without fabricating any human decision, and a
        // later ready announcement must not resurrect the old nonces.
        record_from(
            &store,
            "s-1",
            9,
            [
                Event::PromptRuntimeError {
                    message: "ordinary request failure".into(),
                    evidence: None,
                    native_subject: None,
                },
                Event::Stopped {
                    reason: "prompt_failed".into(),
                    initiator: None,
                },
            ],
        );
        assert_eq!(store.pending_approval_requests("s-1").len(), 2);
        assert_eq!(store.unresolved_elicitation_nonces("s-1").len(), 1);
        record_from(
            &store,
            "s-1",
            11,
            [
                Event::AcpConnectionUnavailable {
                    source: crate::acp::state::AcpConnectionSource::Native,
                    cause: crate::acp::state::AcpConnectionCause::StdoutEof,
                    phase: crate::acp::state::AcpConnectionPhase::Established,
                    native_subject: None,
                },
                Event::AcpSessionAssigned {
                    acp_session_id: "retained".into(),
                    connection_ready: true,
                    native_subject: None,
                },
            ],
        );
        assert!(store.unresolved_approval_nonces("s-1").is_empty());
        assert!(store.pending_approval_requests("s-1").is_empty());
        assert!(store.unresolved_elicitation_nonces("s-1").is_empty());
        let after_loss = Nonce::new();
        record_from(
            &store,
            "s-1",
            13,
            [approval("new-owned-control"), elicitation(&after_loss)],
        );
        assert_eq!(
            store.unresolved_approval_nonces("s-1"),
            [Nonce("new-owned-control".into())]
        );
        assert_eq!(store.pending_approval_requests("s-1").len(), 1);
        assert_eq!(store.unresolved_elicitation_nonces("s-1"), [after_loss]);

        // A refused management attachment does not end the retained native
        // turn or resolve its callbacks. Only observed channel loss does.
        let management_elicitation = Nonce::new();
        record_projection(
            &store,
            "management",
            1,
            [
                user_prompt("retained work"),
                Event::ThinkingStarted,
                approval("retained-approval"),
                elicitation(&management_elicitation),
                Event::MonitorArmed {
                    description: Some("retained monitor".into()),
                    timeout_ms: None,
                    tool_call_id: None,
                },
                Event::ToolCallStarted {
                    tool_call: tool_call("retained-tool"),
                },
                Event::AcpConnectionUnavailable {
                    source: crate::acp::state::AcpConnectionSource::RunnerRecord,
                    cause: crate::acp::state::AcpConnectionCause::ControlProtocolUnknown,
                    phase: crate::acp::state::AcpConnectionPhase::Establishing,
                    native_subject: None,
                },
            ],
        );
        assert_eq!(
            store.has_in_flight_turn("management").unwrap(),
            ControlKnowledge::Known(true)
        );
        assert!(store.has_open_tool_call_in_epoch("management"));
        assert_eq!(store.pending_approval_requests("management").len(), 1);
        assert_eq!(
            store.unresolved_elicitation_nonces("management"),
            [management_elicitation]
        );
        assert!(store.latest_active_monitor("management").is_some());
        let mut loss = Event::AcpConnectionUnavailable {
            source: crate::acp::state::AcpConnectionSource::Native,
            cause: crate::acp::state::AcpConnectionCause::StdoutEof,
            phase: crate::acp::state::AcpConnectionPhase::Established,
            native_subject: None,
        };
        let subject = crate::acp::state::NativeEventSubject::channel(
            serde_json::from_value(serde_json::to_value([31u8; 32]).unwrap()).unwrap(),
            None,
            &loss,
        );
        if let Event::AcpConnectionUnavailable { native_subject, .. } = &mut loss {
            *native_subject = Some(subject);
        }
        store
            .record(
                "management",
                8,
                &loss,
                &crate::acp::event_sender::EventMetadata {
                    scope: crate::acp::event_sender::EventScope::SessionCurrent,
                    availability_denial: true,
                    ..crate::acp::event_sender::EventMetadata::history()
                },
            )
            .unwrap();
        assert_eq!(
            store.has_in_flight_turn("management").unwrap(),
            ControlKnowledge::Known(false)
        );
        assert!(!store.has_open_tool_call_in_epoch("management"));
        assert!(store.pending_approval_requests("management").is_empty());
        assert!(store.unresolved_elicitation_nonces("management").is_empty());
        assert!(store.latest_active_monitor("management").is_none());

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
            .unwrap()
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
        assert!(store
            .unresolved_background_agent_launches("s-2")
            .unwrap()
            .is_empty());

        // A completion row whose `agent_id` is not extractable must not blank
        // the whole scan: SQLite's `NOT IN` goes `NULL` once the subquery
        // yields one `NULL`. The store never writes such a row.
        store
            .record(
                "s-3",
                1,
                &bg_launched("bg-real-orphan", ""),
                &crate::acp::event_sender::EventMetadata::history(),
            )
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
            store
                .record(
                    "s-1",
                    seq,
                    &event,
                    &crate::acp::event_sender::EventMetadata::history(),
                )
                .unwrap();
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
        for stored in store.replay_from("s-1", 0).unwrap() {
            state
                .apply_scoped_event(stored.seq, &stored.event, &stored.metadata)
                .unwrap();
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
        let launches = store.unresolved_background_task_launches("s").unwrap();
        let monitor = BackgroundTaskLaunch {
            task_id: "task-a".into(),
            tool_call_id: Some("call-a".into()),
            workflow: None,
            workflow_agents: WorkflowAgents::default(),
            monitor: Some(MonitorTask {
                timeout_ms: Some(1_000),
            }),
            witness: None,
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
        store
            .record("s", 3, &stopped, &EventMetadata::history())
            .unwrap();
        assert!(store
            .unresolved_background_task_launches("s")
            .unwrap()
            .is_empty());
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
            store
                .record("s-1", seq, &event, &EventMetadata::history())
                .unwrap();
            let count = |state: &crate::acp::state::AcpState, workflow: bool| {
                state
                    .background_tasks
                    .iter()
                    .filter(|t| t.workflow == workflow)
                    .count()
            };
            let before = [count(&live, false), count(&live, true)];
            let finish = matches!(event, Event::BackgroundTaskFinished { .. });
            live.apply_scoped_event(seq, &event, &EventMetadata::history())
                .unwrap();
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
            for stored in store.replay_through("s-1", 0, cutoff).unwrap() {
                prefix
                    .apply_scoped_event(stored.seq, &stored.event, &stored.metadata)
                    .unwrap();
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
            store.replay_from("s-1", 0).unwrap().len() < 1200,
            "the prune must delete rows"
        );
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
            store
                .record(
                    "s-1",
                    seq,
                    &event,
                    &crate::acp::event_sender::EventMetadata::history(),
                )
                .unwrap();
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
            .expect("read retained events")
            .into_iter()
            .filter_map(
                |stored| match std::sync::Arc::unwrap_or_clone(stored.event) {
                    Event::BackgroundTaskStarted { task_id, .. } => Some(task_id),
                    _ => None,
                },
            )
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
            store
                .record("s-1", seq, &event, &EventMetadata::history())
                .unwrap();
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
            .unwrap()
            .into_iter()
            .filter_map(|stored| match stored.event.as_ref() {
                Event::WorkflowRunStarted { run_id, .. } => Some((true, run_id.clone())),
                Event::WorkflowRunFinished { run_id } => Some((false, run_id.clone())),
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
            store
                .record("s-1", seq, &event, &EventMetadata::history())
                .unwrap();
        }
        let stored = store.replay_from("s-1", 0).unwrap();
        let seqs = seqs(&stored);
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
            store
                .record("s-1", seq, &event, &EventMetadata::history())
                .unwrap();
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
            .unwrap()
            .into_iter()
            .filter_map(|stored| match stored.event.as_ref() {
                Event::WorkflowRunProgress { run_id, progress } => {
                    Some((run_id.clone(), progress.completed))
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
        for stored in store.replay_from("s-1", 0).unwrap() {
            folded
                .apply_scoped_event(stored.seq, &stored.event, &stored.metadata)
                .unwrap();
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
    /// slots, on replay or in the folded state.
    #[test]
    fn finished_workflows_do_not_displace_a_finished_shell() {
        use crate::acp::state::{
            AcpSessionId, AcpState, AgentName, WorkflowLaunch, MAX_FINISHED_BACKGROUND_TASKS,
        };

        let (_tmp, store) = open_store(3);
        let mut seq = 0;
        let mut record = |event: Event| {
            seq += 1;
            store
                .record(
                    "s-1",
                    seq,
                    &event,
                    &crate::acp::event_sender::EventMetadata::history(),
                )
                .unwrap();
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
        for stored in store.replay_from("s-1", 0).unwrap() {
            state
                .apply_scoped_event(stored.seq, &stored.event, &stored.metadata)
                .unwrap();
        }
        let shells: Vec<_> = state
            .background_tasks
            .iter()
            .filter(|task| !task.workflow)
            .collect();
        assert_eq!(shells.len(), 1);
        assert_eq!(shells[0].command, "make build");
        assert_eq!(
            shells[0].status,
            crate::acp::state::BackgroundTaskStatus::Completed
        );
        assert_eq!(state.workflow_runs.len(), MAX_FINISHED_BACKGROUND_TASKS + 5);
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
        store
            .record(
                "s-1",
                1,
                &started("toolu_old"),
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
        assert_eq!(
            store.has_in_flight_turn("s-1").unwrap(),
            ControlKnowledge::Known(true)
        );
        store
            .record(
                "s-1",
                2,
                &finished(),
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
        assert!(store.unresolved_background_task_ids("s-1").is_empty());
        assert_eq!(
            store.has_in_flight_turn("s-1").unwrap(),
            ControlKnowledge::Known(false)
        );
        store
            .record(
                "s-1",
                3,
                &started("toolu_reused"),
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
        store
            .record(
                "s-1",
                4,
                &started("toolu_latest"),
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
        store
            .record(
                "s-2",
                1,
                &finished(),
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
        assert_eq!(
            store.unresolved_background_task_launches("s-1").unwrap(),
            [BackgroundTaskLaunch {
                task_id: "t".into(),
                tool_call_id: Some("toolu_latest".into()),
                workflow: None,
                workflow_agents: WorkflowAgents::default(),
                monitor: None,
                witness: None,
            }]
        );
        assert_eq!(
            store.has_in_flight_turn("s-1").unwrap(),
            ControlKnowledge::Known(true)
        );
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
        store
            .record(
                "s-1",
                1,
                &started("t-1"),
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
        store
            .record(
                "s-1",
                2,
                &started("t-2"),
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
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
                &crate::acp::event_sender::EventMetadata::history(),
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
        let finished = |id: &str| Event::WorkflowRunFinished { run_id: id.into() };
        record_from(
            &store,
            "s-1",
            1,
            [
                started("a"),
                started("b"),
                started("a"),
                finished("b"),
                // A reused id: the last start is open, so it is listed exactly once.
                started("c"),
                finished("c"),
                started("c"),
            ],
        );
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
            store.unresolved_background_task_launches("s-1").unwrap(),
            [BackgroundTaskLaunch {
                task_id: "wfx".into(),
                tool_call_id: Some("toolu_wf".into()),
                workflow: Some(launch),
                workflow_agents: WorkflowAgents {
                    launched: ["a1".to_string(), "a2".to_string()].into(),
                    completed: ["a1".to_string()].into(),
                    resources: Default::default(),
                },
                monitor: None,
                witness: None,
            }]
        );
        let generic: Vec<String> = store
            .unresolved_background_agent_launches("s-1")
            .unwrap()
            .into_iter()
            .map(|l| l.agent_id)
            .collect();
        assert_eq!(generic, ["plain"]);
        // Teardown still sees every open agent, workflow ones included.
        assert_eq!(
            store.unresolved_background_agent_ids("s-1"),
            ["a2", "other-run", "plain"].map(String::from)
        );
        record_from(
            &store,
            "s-1",
            7,
            [Event::BackgroundTaskFinished {
                task_id: "wfx".into(),
                status: None,
                exit_code: None,
                ended_at: Some(crate::time::Timestamp::now()),
            }],
        );
        assert!(store
            .unresolved_background_task_launches("s-1")
            .unwrap()
            .is_empty());
        let tracking: Vec<_> = store
            .unresolved_background_agent_tracking_launches("s-1")
            .unwrap()
            .into_iter()
            .map(|launch| launch.agent_id)
            .collect();
        assert_eq!(tracking, ["a2", "other-run", "plain"]);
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
        record_projection(
            &store,
            "s-1",
            1,
            [
                user_prompt("first"),
                Event::ThinkingStarted,
                agent_chunk("first turn"),
                stopped("prompt_complete"),
                user_prompt("second"),
                Event::ThinkingStarted,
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
        record_projection(
            &store,
            "s-2",
            1,
            [
                Event::SessionCleared,
                Event::ThinkingStarted,
                agent_chunk("work"),
            ],
        );
        let mut outcome = store
            .replay_from("s-2", 0)
            .unwrap()
            .last()
            .unwrap()
            .metadata
            .clone();
        outcome.operation.as_mut().unwrap().outcome =
            Some(crate::acp::protocol::AcpOriginalRequestResult::Failed);
        store
            .record("s-2", 4, &stopped("rate_limited"), &outcome)
            .unwrap();
        {
            let conn = store.hold_writer();
            for (id, seq) in [("s-1", 12), ("s-2", 5)] {
                events::insert_event(&conn, &store.schema, id, seq, "{\"Opaque\":{", 0).unwrap();
            }
        }

        assert_eq!(store.unresolved_elicitation_nonces("s-1"), [nonce]);
        assert_eq!(
            store.has_in_flight_turn("s-1").unwrap(),
            ControlKnowledge::Known(true)
        );
        assert_eq!(
            store.rate_limit_interrupted_agent_turn("s-2").unwrap(),
            ControlKnowledge::Known(true)
        );
        // Fails closed (true) if a tool filter parses the malformed row, still in this epoch.
        assert!(store.has_open_tool_call_in_epoch("s-1"));
        store
            .record(
                "s-1",
                13,
                &tool_done("tc-open"),
                &super::EventMetadata::history(),
            )
            .unwrap();
        assert!(!store.has_open_tool_call_in_epoch("s-1"));
        // A closed prompt leaves the background agent as the open work.
        let terminal = stopped("prompt_complete");
        store
            .record("s-1", 14, &terminal, &super::EventMetadata::host(&terminal))
            .unwrap();
        assert_eq!(
            store.has_in_flight_turn("s-1").unwrap(),
            ControlKnowledge::Known(true)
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
            "s-channel-loss",
            1,
            [
                user_prompt("p"),
                agent_chunk("cut off on EOF"),
                Event::AcpConnectionUnavailable {
                    source: crate::acp::state::AcpConnectionSource::Native,
                    cause: crate::acp::state::AcpConnectionCause::StdoutEof,
                    phase: crate::acp::state::AcpConnectionPhase::Established,
                    native_subject: None,
                },
                user_prompt("again"),
                agent_chunk("answer after reconnect"),
                stopped("prompt_complete"),
            ],
        );
        let turn = store
            .last_completed_turn("s-channel-loss", 1024)
            .flatten()
            .expect("completed turn after reconnect");
        assert_eq!(
            (turn.end_seq, turn.text.as_str(), turn.truncated),
            (6, "answer after reconnect", false)
        );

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
