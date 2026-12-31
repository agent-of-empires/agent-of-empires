//! Scheduled wakeups and armed monitors.

use crate::time::Timestamp;
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashSet;
use tracing::{debug, trace};

use super::turns::BACKGROUND_AGENT_STALE_AFTER_MS;
use super::{decode_logged, logged, EventStore};
use crate::acp::state::Event;
use crate::events;

impl EventStore {
    /// The latest `WakeupScheduled`, while its `at` is still in the future.
    pub fn latest_pending_wakeup(&self, session_id: &str) -> Option<(Timestamp, Option<String>)> {
        let (_, json) = events::latest_by_discriminant(
            &self.conn(),
            &self.schema,
            session_id,
            "WakeupScheduled",
        )?;
        let Event::WakeupScheduled { at, reason, .. } =
            decode_logged(&json, session_id, "latest_pending_wakeup")?
        else {
            return None;
        };
        let now = Timestamp::now();
        if at <= now {
            return None;
        }
        trace!(
            target: "acp.event_store",
            session = %session_id,
            wake_at = %at,
            in_secs = (at - now).whole_seconds(),
            "latest_pending_wakeup: still pending"
        );
        Some((at, reason))
    }

    /// The description of an armed `Monitor`, until the user takes over or
    /// the work it fired ends its turn.
    pub fn latest_active_monitor(&self, session_id: &str) -> Option<Option<String>> {
        let conn = self.conn();
        let (armed_seq, json) =
            events::latest_by_discriminant(&conn, &self.schema, session_id, "MonitorArmed")?;
        let exists_after = |sql: &str, seq: i64| -> Option<i64> {
            conn.query_row(sql, params![session_id, seq], |row| row.get(0))
                .optional()
                .ok()
                .flatten()
        };
        let armed_seq = armed_seq as i64;
        let user_took_over = exists_after(
            "SELECT 1 FROM acp_events
             WHERE session_id = ?1
               AND seq > ?2
               AND discriminant = 'UserPromptSent'
             LIMIT 1",
            armed_seq,
        );
        if user_took_over.is_some() {
            return None;
        }
        let first_work_seq = exists_after(
            "SELECT MIN(seq) FROM acp_events
             WHERE session_id = ?1
               AND seq > ?2
               AND discriminant = 'ToolCallStarted'",
            armed_seq,
        );
        let turn_ended = first_work_seq.and_then(|work_seq| {
            exists_after(
                concat!(
                    "SELECT 1 FROM acp_events
                 WHERE session_id = ?1
                   AND seq > ?2
                   AND (discriminant = 'Stopped' OR ",
                    native_channel_loss_sql!("event_json"),
                    ")
                 LIMIT 1"
                ),
                work_seq,
            )
        });
        if turn_ended.is_some() {
            return None;
        }
        match decode_logged(&json, session_id, "latest_active_monitor")? {
            Event::MonitorArmed { description, .. } => Some(description),
            _ => None,
        }
    }

    /// Whether something armed since `process_start_ms` may still wake that agent process.
    /// `None` when the store could not tell.
    pub fn awaits_background_wake(&self, session_id: &str, process_start_ms: i64) -> Option<bool> {
        logged(
            self.conn().query_row(
                &format!(
                    "SELECT EXISTS (
                         SELECT 1 FROM {WAITS_TABLE}
                         WHERE session_id = ?1 AND armed_at >= ?2
                           AND COALESCE(due_at + ?3,
                                        (SELECT MAX(created_at) FROM acp_events
                                         WHERE session_id = ?1) + ?4) > ?5)"
                ),
                params![
                    session_id,
                    process_start_ms,
                    BACKGROUND_AGENT_STALE_AFTER_MS,
                    UNKNOWN_WAIT_QUIET_MS,
                    Timestamp::now().as_millis()
                ],
                |row| row.get(0),
            ),
            "awaits_background_wake",
            session_id,
        )
    }

    /// The `WakeupScheduled` whose timer fired the just-published prompt at
    /// `prompt_seq`: its `at` passed before the prompt arrived and no earlier
    /// prompt already claimed it.
    pub fn fired_wakeup_for_prompt(
        &self,
        session_id: &str,
        prompt_seq: u64,
    ) -> Option<(Timestamp, Option<String>)> {
        let conn = self.conn();
        let prompt_seq_i64 = prompt_seq as i64;
        let Some(prompt_created_ms) = conn
            .query_row(
                "SELECT created_at FROM acp_events
                 WHERE session_id = ?1 AND seq = ?2",
                params![session_id, prompt_seq_i64],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .ok()
            .flatten()
        else {
            trace!(
                target: "acp.event_store",
                session = %session_id,
                seq = prompt_seq,
                "fired_wakeup_for_prompt: prompt row missing"
            );
            return None;
        };
        let Some((wake_seq, wake_json)) = conn
            .query_row(
                "SELECT seq, event_json FROM acp_events
                 WHERE session_id = ?1
                   AND seq < ?2
                   AND discriminant = 'WakeupScheduled'
                 ORDER BY seq DESC LIMIT 1",
                params![session_id, prompt_seq_i64],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()
            .ok()
            .flatten()
        else {
            trace!(
                target: "acp.event_store",
                session = %session_id,
                prompt_seq,
                "fired_wakeup_for_prompt: no prior WakeupScheduled"
            );
            return None;
        };
        let Event::WakeupScheduled { at, reason, .. } =
            decode_logged(&wake_json, session_id, "fired_wakeup_for_prompt")?
        else {
            return None;
        };
        let at_ms = at.as_millis();
        if at_ms > prompt_created_ms {
            debug!(
                target: "acp.event_store",
                session = %session_id,
                prompt_seq,
                wake_seq,
                wake_at = %at,
                "fired_wakeup_for_prompt: wake `at` still in future relative to prompt; mid-wait follow-up, not a fire"
            );
            return None;
        }
        let claimed: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM acp_events
                 WHERE session_id = ?1
                   AND seq > ?2
                   AND seq < ?3
                   AND discriminant = 'UserPromptSent'
                   AND created_at >= ?4",
                params![session_id, wake_seq, prompt_seq_i64, at_ms],
                |row| row.get(0),
            )
            .unwrap_or(0);
        if claimed > 0 {
            debug!(
                target: "acp.event_store",
                session = %session_id,
                prompt_seq,
                wake_seq,
                claimed,
                "fired_wakeup_for_prompt: another prompt already claimed this wake"
            );
            return None;
        }
        debug!(
            target: "acp.event_store",
            session = %session_id,
            prompt_seq,
            wake_seq,
            wake_at = %at,
            "fired_wakeup_for_prompt: detected wake-fire"
        );
        Some((at, reason))
    }
}

/// What the agent process may still be woken by. Beside the log, so replay retention cannot
/// drop a live wait. `due_at` is NULL while the end is unknown; `owner` is the background
/// task or tool call a wait stands for.
pub(super) const WAITS_TABLE: &str = "acp_waits";

/// How long a session must be quiet before a wait with an unknown end is given up.
const UNKNOWN_WAIT_QUIET_MS: i64 = 24 * 60 * 60 * 1000;

pub(super) fn ensure_waits(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS {WAITS_TABLE} (
            session_id TEXT NOT NULL,
            seq        INTEGER NOT NULL,
            armed_at   INTEGER NOT NULL,
            timeout_ms INTEGER,
            due_at     INTEGER,
            owner      TEXT,
            PRIMARY KEY (session_id, seq)
        ) WITHOUT ROWID"
    ))
}

/// Rebuild the waits from the log, for a log older than their table. Returns the events read.
pub fn rebuild_waits(conn: &mut Connection) -> rusqlite::Result<usize> {
    let tx = conn.transaction()?;
    tx.execute_batch(&format!("DROP TABLE IF EXISTS {WAITS_TABLE}"))?;
    ensure_waits(&tx)?;
    let rows: Vec<(String, i64, i64, Option<Event>)> = tx
        .prepare(LOGGED_WAITS_SQL)?
        .query_map([], |row| {
            let session_id: String = row.get(0)?;
            let json: String = row.get(3)?;
            let event = decode_logged(&json, &session_id, "rebuild_waits");
            Ok((session_id, row.get(1)?, row.get(2)?, event))
        })?
        .collect::<rusqlite::Result<_>>()?;
    // An unreadable row may be a live wait, so it counts as one with an unknown end.
    let unreadable = Event::MonitorArmed {
        description: None,
        timeout_ms: None,
        tool_call_id: None,
    };
    let mut proxied = HashSet::new();
    for (i, (session_id, seq, created_at, event)) in rows.iter().enumerate() {
        let starts_bash = |(next_id, next_seq, _, next): &(String, i64, i64, Option<Event>)| {
            next_id == session_id
                && *next_seq == seq + 1
                && matches!(
                    next,
                    Some(Event::BackgroundTaskStarted {
                        tool_call_id: Some(_),
                        workflow: None,
                        ..
                    })
                )
        };
        match event {
            // A background Bash logs this marker directly before its start.
            Some(Event::MonitorArmed {
                description: None,
                timeout_ms: None,
                ..
            }) if rows.get(i + 1).is_some_and(starts_bash) => continue,
            Some(Event::BackgroundTaskStarted {
                task_id,
                tool_call_id: None,
                ..
            }) => {
                proxied.insert((session_id, task_id));
            }
            // A proxy reports only ends it saw; it used to leave the status out.
            Some(Event::BackgroundTaskFinished { task_id, .. })
                if proxied.contains(&(session_id, task_id)) =>
            {
                continue
            }
            _ => {}
        }
        let event = event.as_ref().unwrap_or(&unreadable);
        track_waits(&tx, session_id, *seq as u64, event, *created_at)?;
    }
    tx.commit()?;
    Ok(rows.len())
}

/// What may still wake each session's agent since its last clear, reset or agent switch. Steps
/// from session to session, so the index serves it without reading the log.
const LOGGED_WAITS_SQL: &str = "
    WITH RECURSIVE sessions(id) AS (
        SELECT MIN(session_id) FROM acp_events
        UNION ALL
        SELECT (SELECT MIN(session_id) FROM acp_events WHERE session_id > sessions.id)
        FROM sessions WHERE sessions.id IS NOT NULL
    )
    SELECT armed.session_id, armed.seq, armed.created_at, armed.event_json
    FROM sessions JOIN acp_events AS armed ON armed.session_id = sessions.id
    WHERE armed.discriminant IN ('MonitorArmed', 'WakeupScheduled', 'MonitorTaskStarted',
                                 'BackgroundTaskStarted', 'BackgroundTaskFinished')
      AND armed.seq > COALESCE((
          SELECT MAX(seq) FROM acp_events
          WHERE session_id = sessions.id
            AND discriminant IN ('SessionCleared', 'SessionContextReset', 'AgentSwitched')), 0)
    ORDER BY armed.session_id, armed.seq";

fn wait_millis(ms: u64) -> i64 {
    i64::try_from(ms).unwrap_or(i64::MAX / 2)
}

/// Every wait stands until it is due or its own call or task ends; a later one replaces none. A
/// timeout runs from the end of the turn, as the arm is logged before any approval.
pub(super) fn track_waits(
    conn: &Connection,
    session_id: &str,
    seq: u64,
    event: &Event,
    now_ms: i64,
) -> rusqlite::Result<()> {
    let (owner, timeout_ms, due_at) = match event {
        Event::MonitorArmed {
            timeout_ms: Some(0),
            ..
        } => return Ok(()),
        Event::MonitorArmed {
            timeout_ms,
            tool_call_id,
            ..
        } => (tool_call_id.as_ref(), timeout_ms.map(wait_millis), None),
        Event::WakeupScheduled {
            at, tool_call_id, ..
        } => (tool_call_id.as_ref(), None, Some(at.as_millis())),
        // Nothing saw this task end, so it may still run. Older logs give an end that was
        // seen only its time.
        Event::BackgroundTaskFinished {
            task_id,
            status: None,
            ended_at: None,
            ..
        } => (Some(task_id), None, None),
        Event::BackgroundTaskFinished { task_id: owner, .. }
        | Event::ToolCallCompleted {
            tool_call_id: owner,
            is_error: true,
            ..
        } => {
            return conn
                .execute(
                    &format!("DELETE FROM {WAITS_TABLE} WHERE session_id = ?1 AND owner = ?2"),
                    params![session_id, owner],
                )
                .map(drop);
        }
        // From here on the wait ends with the monitor's task.
        Event::MonitorTaskStarted {
            tool_call_id,
            task_id,
            timeout_ms,
        } => {
            return conn
                .execute(
                    &format!(
                        "UPDATE {WAITS_TABLE} SET owner = ?3, timeout_ms = COALESCE(?4, timeout_ms)
                         WHERE session_id = ?1 AND owner = ?2"
                    ),
                    params![
                        session_id,
                        tool_call_id,
                        task_id,
                        timeout_ms.map(wait_millis)
                    ],
                )
                .map(drop);
        }
        Event::Stopped { .. } => {
            return conn
                .execute(
                    &format!(
                        "UPDATE {WAITS_TABLE} SET due_at = ?2 + timeout_ms
                         WHERE session_id = ?1 AND due_at IS NULL AND timeout_ms IS NOT NULL"
                    ),
                    params![session_id, now_ms],
                )
                .map(drop);
        }
        Event::AgentSwitched { .. } | Event::SessionCleared | Event::SessionContextReset { .. } => {
            return conn
                .execute(
                    &format!("DELETE FROM {WAITS_TABLE} WHERE session_id = ?1"),
                    params![session_id],
                )
                .map(drop);
        }
        _ => return Ok(()),
    };
    // Only an owner's newest wait with no known end matters.
    conn.execute(
        &format!(
            "DELETE FROM {WAITS_TABLE}
             WHERE session_id = ?1
               AND (due_at + ?2 <= ?3
                    OR (?4 AND due_at IS NULL AND timeout_ms IS NULL AND owner IS ?5))"
        ),
        params![
            session_id,
            BACKGROUND_AGENT_STALE_AFTER_MS,
            now_ms,
            timeout_ms.is_none() && due_at.is_none(),
            owner
        ],
    )?;
    conn.execute(
        &format!(
            "INSERT INTO {WAITS_TABLE} (session_id, seq, armed_at, timeout_ms, due_at, owner)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)"
        ),
        params![session_id, seq as i64, now_ms, timeout_ms, due_at, owner],
    )
    .map(drop)
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;

    fn wakeup(secs_from_now: i64, reason: Option<&str>) -> Event {
        Event::WakeupScheduled {
            at: Timestamp::now() + crate::time::Duration::seconds(secs_from_now),
            reason: reason.map(Into::into),
            tool_call_id: None,
        }
    }

    fn ended(task_id: &str, status: Option<crate::acp::state::BackgroundTaskStatus>) -> Event {
        Event::BackgroundTaskFinished {
            task_id: task_id.into(),
            status,
            exit_code: None,
            ended_at: None,
        }
    }

    #[test]
    fn pending_and_fired_wakeups_follow_the_latest_schedule() {
        let (_tmp, store) = open_store(1000);
        record_from(
            &store,
            "s-1",
            1,
            [
                user_prompt("schedule a wake in 2m"),
                wakeup(60, Some("first schedule")),
                wakeup(120, Some("rescheduled")),
                user_prompt("btw, ping me when you wake"),
            ],
        );
        let (at, reason) = store.latest_pending_wakeup("s-1").expect("still pending");
        assert!((at - Timestamp::now()).whole_seconds() > 60);
        assert_eq!(reason.as_deref(), Some("rescheduled"));

        store
            .record(
                "s-2",
                1,
                &wakeup(-30, None),
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
        assert!(store.latest_pending_wakeup("s-2").is_none());

        // A fired wakeup is claimed once, by the first prompt past its time.
        let (_tmp, store) = open_store(1000);
        record_from(
            &store,
            "future",
            1,
            [
                user_prompt("schedule a wake"),
                wakeup(300, Some("test wake")),
                user_prompt("ping me when you wake"),
            ],
        );
        assert!(
            store.fired_wakeup_for_prompt("future", 3).is_none(),
            "a mid-wait follow-up is not a wake-fire"
        );

        record_from(
            &store,
            "past",
            1,
            [
                wakeup(-60, Some("test wake")),
                user_prompt("first prompt past at"),
                user_prompt("second prompt past at"),
            ],
        );
        let fired = store.fired_wakeup_for_prompt("past", 2).expect("wake-fire");
        assert_eq!(fired.1.as_deref(), Some("test wake"));
        assert!(
            store.fired_wakeup_for_prompt("past", 3).is_none(),
            "a later prompt must not claim the wake again"
        );
    }

    #[test]
    fn active_monitor_clears_on_takeover_or_after_fired_work_ends() {
        let (_tmp, store) = open_store(1000);
        let armed = Event::MonitorArmed {
            description: Some("watch".into()),
            timeout_ms: None,
            tool_call_id: None,
        };
        let work = Event::ToolCallStarted {
            tool_call: tool_call("tc-1"),
        };
        // (events after arming, still active)
        let cases = [
            (vec![], true),
            (vec![Event::ThinkingStarted, agent_chunk("resuming")], true),
            (vec![stopped("prompt_complete")], true),
            (vec![work.clone()], true),
            (vec![user_prompt("stop watching")], false),
            (vec![work.clone(), stopped("prompt_complete")], false),
            (vec![work, stopped("agent_idle")], false),
        ];
        for (i, (events, active)) in cases.into_iter().enumerate() {
            let id = format!("s-{i}");
            store
                .record(
                    &id,
                    1,
                    &armed,
                    &crate::acp::event_sender::EventMetadata::history(),
                )
                .unwrap();
            record_from(&store, &id, 2, events);
            let got = store.latest_active_monitor(&id);
            assert_eq!(got.is_some(), active, "case {i}");
            if active {
                assert_eq!(got.unwrap().as_deref(), Some("watch"));
            }
        }
        store
            .record(
                "none",
                1,
                &user_prompt("hi"),
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
        assert!(store.latest_active_monitor("none").is_none());
    }

    #[test]
    fn a_wait_ends_at_its_own_deadline_or_with_its_process() {
        const MIN: i64 = 60_000;
        let now = Timestamp::now().as_millis();
        let monitor = |timeout_min: i64| Event::MonitorArmed {
            description: Some("watch".into()),
            timeout_ms: Some((timeout_min * MIN) as u64),
            tool_call_id: None,
        };
        let unlimited = || Event::MonitorArmed {
            description: None,
            timeout_ms: None,
            tool_call_id: None,
        };
        let stop = Some(crate::acp::state::BackgroundTaskStatus::Stopped);
        let background_bash = || Event::MonitorArmed {
            description: None,
            timeout_ms: Some(0),
            tool_call_id: None,
        };
        let work = || Event::ToolCallStarted {
            tool_call: tool_call("tc-1"),
        };
        let end = || stopped("prompt_complete");
        let switched = Event::AgentSwitched {
            from: "claude".into(),
            to: "vibe".into(),
            reason: "manual".into(),
        };
        let reset = Event::SessionContextReset {
            reason: "reset".into(),
        };
        let by = |call: &str, mut event: Event| {
            if let Event::MonitorArmed { tool_call_id, .. }
            | Event::WakeupScheduled { tool_call_id, .. } = &mut event
            {
                *tool_call_id = Some(call.into());
            }
            event
        };
        let failed = |call: &str| Event::ToolCallCompleted {
            tool_call_id: call.into(),
            is_error: true,
            content: String::new(),
            output: Vec::new(),
            completed_at: Timestamp::now(),
            async_subagent: false,
            output_redacted: false,
            subagent_report_id: None,
        };
        let reported =
            |call: &str, task: &str, timeout_min: Option<i64>| Event::MonitorTaskStarted {
                tool_call_id: call.into(),
                task_id: task.into(),
                timeout_ms: timeout_min.map(|min| (min * MIN) as u64),
            };
        let started = |call: &str, task: &str| reported(call, task, None);
        // (case, events with their age in minutes, process age in minutes, still waits)
        let cases = [
            ("no wait", vec![(10, end())], 60, false),
            ("armed", vec![(10, monitor(30)), (10, end())], 60, true),
            (
                "a tool follows the arm in its turn",
                vec![(10, monitor(30)), (10, work()), (10, end())],
                60,
                true,
            ),
            (
                "a wake turn runs a tool",
                vec![
                    (10, monitor(30)),
                    (10, end()),
                    (9, work()),
                    (9, stopped("agent_idle")),
                ],
                60,
                true,
            ),
            (
                "a prompt does not end the monitor",
                vec![
                    (10, monitor(30)),
                    (10, end()),
                    (9, user_prompt("hi")),
                    (9, end()),
                ],
                60,
                true,
            ),
            ("timed out", vec![(40, monitor(30)), (40, end())], 60, false),
            (
                "approved long after the arm",
                vec![(40, monitor(30)), (10, end())],
                60,
                true,
            ),
            (
                "a short monitor after a long one",
                vec![(10, monitor(30)), (9, monitor(1)), (9, end())],
                60,
                true,
            ),
            (
                "a background command is tracked as a task",
                vec![(10, background_bash()), (10, end())],
                60,
                false,
            ),
            (
                "armed before the process started",
                vec![(10, monitor(30)), (10, end())],
                5,
                false,
            ),
            (
                "wakeup",
                vec![(10, wakeup(600, None)), (10, end())],
                60,
                true,
            ),
            (
                "wakeup scheduled before the process started",
                vec![(10, wakeup(600, None)), (10, end())],
                5,
                false,
            ),
            (
                "a later wakeup, which may have failed, replaces none",
                vec![(10, wakeup(600, None)), (9, wakeup(-480, None)), (9, end())],
                60,
                true,
            ),
            (
                "a due wakeup gets time to start its turn",
                vec![(10, wakeup(-60, None)), (10, end())],
                60,
                true,
            ),
            (
                "a wakeup long past",
                vec![(10, wakeup(-480, None)), (10, end())],
                60,
                false,
            ),
            (
                "an unknown end, a working day later",
                vec![(600, unlimited()), (600, end())],
                6000,
                true,
            ),
            (
                "an unknown end, after a quiet day",
                vec![(1500, unlimited()), (1441, end())],
                6000,
                false,
            ),
            (
                "a task nothing saw end",
                vec![(600, ended("a", None)), (600, end())],
                6000,
                true,
            ),
            (
                "a task stopped after that",
                vec![(600, ended("a", None)), (9, ended("a", stop)), (9, end())],
                6000,
                false,
            ),
            (
                "a stop of another task",
                vec![
                    (600, ended("a", None)),
                    (600, ended("b", None)),
                    (9, ended("b", stop)),
                ],
                6000,
                true,
            ),
            (
                "a stopped task beside a monitor",
                vec![
                    (600, unlimited()),
                    (600, ended("a", None)),
                    (9, ended("a", stop)),
                ],
                6000,
                true,
            ),
            (
                "a persistent monitor whose call failed",
                vec![(10, by("a", unlimited())), (9, failed("a")), (9, end())],
                60,
                false,
            ),
            (
                "a persistent monitor that was stopped",
                vec![
                    (10, by("a", unlimited())),
                    (10, started("a", "t")),
                    (9, ended("t", stop)),
                    (9, end()),
                ],
                60,
                false,
            ),
            (
                "a monitor stopped before its timeout",
                vec![
                    (10, by("a", monitor(30))),
                    (10, started("a", "t")),
                    (10, end()),
                    (9, ended("t", stop)),
                    (9, end()),
                ],
                60,
                false,
            ),
            (
                "one of two persistent monitors was stopped",
                vec![
                    (10, by("a", unlimited())),
                    (10, started("a", "t")),
                    (10, by("b", unlimited())),
                    (10, started("b", "u")),
                    (9, ended("t", stop)),
                    (9, end()),
                ],
                60,
                true,
            ),
            (
                "a persistent monitor whose result never came",
                vec![
                    (10, by("a", unlimited())),
                    (9, ended("t", stop)),
                    (9, end()),
                ],
                60,
                true,
            ),
            (
                "a result without a timeout keeps the arm's",
                vec![
                    (40, by("a", monitor(30))),
                    (40, started("a", "t")),
                    (40, end()),
                ],
                60,
                false,
            ),
            (
                "a persistent monitor past the timeout claude gave it",
                vec![
                    (40, by("a", unlimited())),
                    (40, reported("a", "t", Some(30))),
                    (40, end()),
                ],
                60,
                false,
            ),
            (
                "the given timeout runs from the turn end",
                vec![
                    (40, by("a", unlimited())),
                    (40, reported("a", "t", Some(30))),
                    (10, end()),
                ],
                60,
                true,
            ),
            (
                "a long wakeup whose call failed",
                vec![
                    (10, by("a", wakeup(600, None))),
                    (9, failed("a")),
                    (9, end()),
                ],
                60,
                false,
            ),
            (
                "a failed reschedule after a timer",
                vec![
                    (10, by("a", wakeup(600, None))),
                    (9, by("b", wakeup(900, None))),
                    (9, failed("b")),
                    (9, end()),
                ],
                60,
                true,
            ),
            (
                "switched",
                vec![(10, monitor(30)), (9, switched)],
                60,
                false,
            ),
            (
                "cleared",
                vec![(10, monitor(30)), (9, Event::SessionCleared)],
                60,
                false,
            ),
            (
                "reset",
                vec![(10, wakeup(600, None)), (9, reset)],
                60,
                false,
            ),
        ];
        let (_tmp, store) = open_store(1000);
        for (name, events, process_age, waits) in cases {
            for (seq, (age, event)) in (1..).zip(&events) {
                store.record_at(name, seq, event, now - age * MIN).unwrap();
            }
            assert_eq!(
                store.awaits_background_wake(name, now - process_age * MIN),
                Some(waits),
                "{name}"
            );
        }

        store.test_fail_wait_reads();
        assert_eq!(store.awaits_background_wake("no wait", 0), None);
    }

    #[test]
    fn a_wait_outlives_its_replay_events() {
        let (_tmp, store) = open_store(3);
        let armed = Event::MonitorArmed {
            description: None,
            timeout_ms: Some(1_800_000),
            tool_call_id: None,
        };
        for (seq, event) in (1..).zip([armed, stopped("end_turn")]) {
            store
                .record(
                    "s",
                    seq,
                    &event,
                    &crate::acp::event_sender::EventMetadata::history(),
                )
                .unwrap();
        }
        for seq in 3..20 {
            store
                .record(
                    "s",
                    seq,
                    &user_prompt("hi"),
                    &crate::acp::event_sender::EventMetadata::history(),
                )
                .unwrap();
        }
        assert!(
            store.lowest_seq("s") > Some(2),
            "the arm and its turn end are pruned"
        );
        assert_eq!(store.awaits_background_wake("s", 0), Some(true));
    }
}
