//! Fill the table of waits that keep an idle worker from the event log that predates it.
//!
//! An agent process outlives the Daemon's update, so a monitor or wakeup it armed before the
//! update is only in the log. A wait that retention dropped from the log cannot be restored.

use anyhow::{Context, Result};
use std::path::Path;
use tracing::info;

pub fn run() -> Result<()> {
    migrate_database(&crate::session::get_app_dir()?.join("acp_events.db"))
}

fn migrate_database(path: &Path) -> Result<()> {
    if !path.try_exists()? {
        return Ok(());
    }
    let mut conn = crate::events::open(path, &crate::events::Schema::new("acp")?)
        .with_context(|| format!("open event store {}", path.display()))?;
    let events = crate::acp::event_store::rebuild_waits(&mut conn)?;
    info!(target: "migrations.v083", events, "Filled the ACP waits from the event log");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::v092_reconcile_acp::{
        migrate_database as reconcile_acp, migrate_with_snapshot,
    };
    use super::*;
    use crate::acp::{event_store::EventStore, state::Event};
    use crate::time::{Duration, Timestamp};

    /// The log as the previous version wrote it: no waits table, no monitor timeouts.
    #[test]
    fn waits_armed_before_the_table_still_hold_their_process() {
        const MIN: i64 = 60_000;
        let now = Timestamp::now();
        let monitor = r#"{"MonitorArmed":{"description":"ci"}}"#.to_string();
        let wakeup = |in_min: i64| {
            serde_json::to_string(&Event::WakeupScheduled {
                at: now + Duration::minutes(in_min),
                reason: None,
                tool_call_id: None,
            })
            .unwrap()
        };
        let lost = r#"{"BackgroundTaskFinished":{"task_id":"t"}}"#.to_string();
        let stopped =
            r#"{"BackgroundTaskFinished":{"task_id":"t","status":"stopped"}}"#.to_string();
        let end = r#"{"Stopped":{"reason":"end_turn"}}"#.to_string();
        let cleared = r#""SessionCleared""#.to_string();
        let bad_monitor = r#"{"MonitorArmed":{"description":7}}"#.to_string();
        let bad_wakeup = r#"{"WakeupScheduled":{"at":"soon"}}"#.to_string();
        // Up to v1.27 an end had no status, and a background Bash logs a marker like a monitor's.
        let marker = r#"{"MonitorArmed":{"description":null}}"#.to_string();
        let bash =
            r#"{"BackgroundTaskStarted":{"task_id":"t","tool_call_id":"c","description":"make"}}"#
                .to_string();
        let seen_end =
            r#"{"BackgroundTaskFinished":{"task_id":"t","ended_at":"2026-12-01T00:00:00Z"}}"#
                .to_string();
        let proxy_task = r#"{"BackgroundTaskStarted":{"task_id":"t"}}"#.to_string();
        let finished_bash = [marker.clone(), bash, seen_end];
        let finished_proxy_task = [proxy_task, lost.clone()];
        let beside_monitor = |done: &[String]| [&[monitor.clone()][..], done].concat();
        // (case, events an hour old, process age in minutes, still waits)
        let cases = [
            ("monitor", vec![monitor.clone(), end.clone()], 90, true),
            ("wakeup", vec![wakeup(600), end.clone()], 90, true),
            (
                "an earlier wakeup still pending",
                vec![wakeup(600), wakeup(-50), end.clone()],
                90,
                true,
            ),
            (
                "wakeup long past",
                vec![wakeup(-50), end.clone()],
                90,
                false,
            ),
            ("task nothing saw end", vec![lost.clone()], 90, true),
            ("task stopped later", vec![lost, stopped], 90, false),
            ("finished Bash", finished_bash.to_vec(), 90, false),
            (
                "finished Bash beside a monitor",
                beside_monitor(&finished_bash),
                90,
                true,
            ),
            (
                "finished proxy task",
                finished_proxy_task.to_vec(),
                90,
                false,
            ),
            (
                "finished proxy task beside a monitor",
                beside_monitor(&finished_proxy_task),
                90,
                true,
            ),
            ("marker without a start", vec![marker], 90, true),
            ("cleared", vec![monitor.clone(), cleared.clone()], 90, false),
            (
                "armed again after a clear",
                vec![monitor.clone(), cleared, monitor.clone()],
                90,
                true,
            ),
            (
                "replaced process",
                vec![monitor, wakeup(600), end.clone()],
                30,
                false,
            ),
            (
                "unreadable monitor",
                vec![bad_monitor.clone(), end.clone()],
                90,
                true,
            ),
            ("unreadable wakeup", vec![bad_wakeup, end.clone()], 90, true),
            (
                "unreadable monitor of a replaced process",
                vec![bad_monitor, end.clone()],
                30,
                false,
            ),
            ("no wait", vec![end], 90, false),
        ];
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("acp_events.db");
        migrate_database(&path).unwrap();
        assert!(!path.exists(), "no log, nothing to fill");
        let schema = crate::events::Schema::new("acp").unwrap();
        let conn = crate::events::open(&path, &schema).unwrap();
        let armed_at = now.as_millis() - 60 * MIN;
        for (name, events, ..) in &cases {
            for (seq, json) in (1..).zip(events) {
                crate::events::insert_event(&conn, &schema, name, seq, json, armed_at).unwrap();
            }
        }
        drop(conn);
        for pass in ["first run", "second run"] {
            migrate_database(&path).unwrap();
            reconcile_acp(&path).unwrap();
            migrate_with_snapshot(&path, EventStore::migrate_workflow_ledger).unwrap();
            let store = EventStore::open(&path, 0, Default::default()).unwrap();
            for (name, _, process_age, waits) in &cases {
                assert_eq!(
                    store.awaits_background_wake(name, now.as_millis() - process_age * MIN),
                    Some(*waits),
                    "{name}, {pass}"
                );
            }
        }
    }
}
