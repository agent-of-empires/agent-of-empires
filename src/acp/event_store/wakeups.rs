//! Scheduled wakeups and armed monitors.

use crate::time::Timestamp;
use rusqlite::{params, OptionalExtension};
use tracing::{debug, trace};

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
        let Event::WakeupScheduled { at, reason } =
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
                "SELECT 1 FROM acp_events
                 WHERE session_id = ?1
                   AND seq > ?2
                   AND discriminant = 'Stopped'
                 LIMIT 1",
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

    /// Whether a monitor or wakeup can still wake the agent process that started at
    /// `process_start_ms`. No event reports every way a monitor ends, but it never
    /// outlives its own timeout, counted from the end of the turn that armed it: the
    /// arm is logged before an approval the tool may wait for. `None` when the store
    /// could not tell.
    pub fn awaits_background_wake(&self, session_id: &str, process_start_ms: i64) -> Option<bool> {
        logged(
            self.try_awaits_background_wake(session_id, process_start_ms),
            "awaits_background_wake",
            session_id,
        )
    }

    fn try_awaits_background_wake(
        &self,
        session_id: &str,
        process_start_ms: i64,
    ) -> rusqlite::Result<bool> {
        let conn = self.conn();
        let mut statement = conn.prepare_cached(
            "SELECT armed.event_json,
                    COALESCE((SELECT created_at FROM acp_events
                              WHERE session_id = ?1
                                AND discriminant = 'Stopped'
                                AND seq > armed.seq
                              ORDER BY seq LIMIT 1), armed.created_at)
             FROM acp_events AS armed
             WHERE armed.session_id = ?1
               AND armed.discriminant IN ('MonitorArmed', 'WakeupScheduled')
               AND armed.created_at >= ?2
               AND armed.seq > COALESCE((SELECT MAX(seq) FROM acp_events
                                         WHERE session_id = ?1
                                           AND discriminant IN ('AgentSwitched', 'SessionCleared',
                                                                'SessionContextReset')), 0)
             ORDER BY armed.seq DESC",
        )?;
        let mut rows = statement.query(params![session_id, process_start_ms])?;
        let now_ms = Timestamp::now().as_millis();
        let mut rescheduled = false;
        while let Some(row) = rows.next()? {
            let due_ms = match serde_json::from_str(&row.get::<_, String>(0)?) {
                Ok(Event::MonitorArmed { timeout_ms, .. }) => {
                    let limit = i64::try_from(timeout_ms.unwrap_or(0)).unwrap_or(i64::MAX);
                    row.get::<_, i64>(1)?.saturating_add(limit)
                }
                // Only the latest schedule counts.
                Ok(Event::WakeupScheduled { .. }) if rescheduled => continue,
                Ok(Event::WakeupScheduled { at, .. }) => {
                    rescheduled = true;
                    at.as_millis()
                }
                Ok(_) => return Err(bad_row("not a monitor or wakeup")),
                Err(error) => return Err(bad_row(error)),
            };
            if due_ms > now_ms {
                return Ok(true);
            }
        }
        Ok(false)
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
        let Event::WakeupScheduled { at, reason } =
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

fn bad_row(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, error.into())
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;

    fn wakeup(secs_from_now: i64, reason: Option<&str>) -> Event {
        Event::WakeupScheduled {
            at: Timestamp::now() + crate::time::Duration::seconds(secs_from_now),
            reason: reason.map(Into::into),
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

        store.record("s-2", 1, &wakeup(-30, None)).unwrap();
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
            store.record(&id, 1, &armed).unwrap();
            record_from(&store, &id, 2, events);
            let got = store.latest_active_monitor(&id);
            assert_eq!(got.is_some(), active, "case {i}");
            if active {
                assert_eq!(got.unwrap().as_deref(), Some("watch"));
            }
        }
        store.record("none", 1, &user_prompt("hi")).unwrap();
        assert!(store.latest_active_monitor("none").is_none());
    }

    #[test]
    fn a_wait_ends_at_its_own_deadline_or_with_its_process() {
        const MIN: i64 = 60_000;
        let now = Timestamp::now().as_millis();
        let monitor = |timeout_min: i64| Event::MonitorArmed {
            description: Some("watch".into()),
            timeout_ms: Some((timeout_min * MIN) as u64),
        };
        let background_bash = || Event::MonitorArmed {
            description: None,
            timeout_ms: None,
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
                "wakeup brought forward",
                vec![(10, wakeup(600, None)), (9, wakeup(-60, None)), (9, end())],
                60,
                false,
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

        for json in ["{not json", "\"ThinkingStarted\""] {
            store.test_set_event_json("armed", 1, json);
            assert_eq!(store.awaits_background_wake("armed", 0), None, "{json}");
        }
        store.test_set_unavailable(true);
        assert_eq!(store.awaits_background_wake("no wait", 0), None);
    }
}
