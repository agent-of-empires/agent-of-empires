use super::test_support::{agent_chunk, open_store, stopped, user_prompt};
use super::turns::BACKGROUND_AGENT_STALE_AFTER_MS;
use super::{ControlKnowledge, EventStore, RecordDisposition, COMPLETED_WORK_SWEEP_INTERVAL};
use crate::acp::establishment::NativeOperationCorrelation;
use crate::acp::event_sender::{EventMetadata, EventScope};
use crate::acp::protocol::{AcpOperationMetadata, AcpPromptObservation, AcpPromptWindowId};
use crate::acp::state::{
    AcpSessionId, AcpState, AgentName, Event, NativeEventOrigin, MAX_FINISHED_BACKGROUND_TASKS,
};

const SESSION: &str = "workflow-evidence";
const AUTO_MAX_EVENTS: usize = 80;
const RECENT: usize = MAX_FINISHED_BACKGROUND_TASKS;

#[derive(Clone, Copy, Debug)]
enum Retention {
    Automatic,
    Explicit,
}

const RETENTION_MODES: [Retention; 2] = [Retention::Automatic, Retention::Explicit];

fn empty_state() -> AcpState {
    AcpState::new(
        AcpSessionId(SESSION.into()),
        AgentName("claude".into()),
        None,
    )
}

fn start(id: &str) -> Event {
    Event::WorkflowRunStarted {
        run_id: id.into(),
        started_at: None,
    }
}

fn finish(id: &str, inferred: Option<bool>) -> Event {
    Event::WorkflowRunFinished {
        run_id: id.into(),
        status: None,
        inferred,
    }
}

struct History {
    store: EventStore,
    _tmp: tempfile::TempDir,
    live: AcpState,
    retention: Retention,
    origin: NativeEventOrigin,
    seq: u64,
    now: i64,
}

impl History {
    fn new(retention: Retention) -> Self {
        let (tmp, store) = open_store(match retention {
            Retention::Automatic => AUTO_MAX_EVENTS,
            Retention::Explicit => 0,
        });
        Self {
            store,
            _tmp: tmp,
            live: empty_state(),
            retention,
            origin: NativeEventOrigin {
                context: serde_json::from_value(serde_json::to_value([31u8; 32]).unwrap()).unwrap(),
                generation: 1,
                attempt_id: serde_json::from_value(serde_json::json!(uuid::Uuid::new_v4()))
                    .unwrap(),
                producer: uuid::Uuid::new_v4(),
                owner: None,
            },
            seq: 0,
            now: crate::time::Timestamp::now().as_millis(),
        }
    }

    fn append(&mut self, event: Event) -> u64 {
        self.append_at(event, self.now - 60_000)
    }

    fn append_at(&mut self, event: Event, at: i64) -> u64 {
        let metadata = match &event {
            Event::UserPromptSent { .. } | Event::Stopped { .. } => EventMetadata::host(&event),
            _ => EventMetadata {
                scope: EventScope::OperationCurrent,
                native_origin: Some(self.origin),
                operation: Some(operation()),
                prompt_observation: Some(AcpPromptObservation::Written {
                    window_id: AcpPromptWindowId::new(),
                }),
                ..EventMetadata::history()
            },
        };
        self.record(event, metadata, at)
    }

    fn record(&mut self, event: Event, metadata: EventMetadata, at: i64) -> u64 {
        self.seq += 1;
        // Use the ordinary scoped append, with an explicit stamp shared by the event
        // and ledger. Updating a raw event after append cannot age its ledger report.
        let json = EventStore::encode_event(&event).unwrap();
        let (disposition, _) = self
            .store
            .record_json(SESSION, self.seq, &event, &metadata, at, json)
            .unwrap();
        assert_eq!(disposition, RecordDisposition::Inserted);
        self.live
            .apply_scoped_event(self.seq, &event, &metadata)
            .unwrap();
        self.seq
    }

    fn stop_turn(&mut self, prompt: &str) {
        self.append(user_prompt(prompt));
        self.append(Event::ThinkingStarted);
        self.append(stopped("prompt_complete"));
    }

    fn hold(&self, expected: bool) {
        assert_eq!(
            self.store.has_open_turn(SESSION).unwrap(),
            ControlKnowledge::Known(false),
            "fixture must not hide a missing report hold behind open work"
        );
        assert_eq!(
            self.store.holds_live_work(SESSION).unwrap(),
            ControlKnowledge::Known(expected),
            "{:?} at seq {}",
            self.retention,
            self.seq
        );
    }

    fn parity(&self) {
        let mut cold = empty_state();
        for row in self.store.replay_from(SESSION, 0).unwrap() {
            cold.apply_scoped_event(row.seq, &row.event, &row.metadata)
                .unwrap();
        }
        assert_eq!(cold.lifecycle_runs, self.live.lifecycle_runs);
    }

    fn assert_raw(&self, seqs: &[u64], expected: bool) {
        let conn = self.store.conn();
        let mut query = conn
            .prepare("SELECT EXISTS(SELECT 1 FROM acp_events WHERE session_id = ?1 AND seq = ?2)")
            .unwrap();
        for &seq in seqs {
            let present = query
                .query_row(rusqlite::params![SESSION, seq as i64], |row| {
                    row.get::<_, bool>(0)
                })
                .unwrap();
            assert_eq!(present, expected, "{:?}: raw seq {seq}", self.retention);
        }
    }

    fn cross_retention_floor(&mut self) -> u64 {
        let old = self.now - 60_000;
        let disposable = self.record(
            agent_chunk("before protected turns"),
            EventMetadata::history(),
            old,
        );
        // Loaded turns set explicit prune's last-two-turn floor without a current
        // Stop that could consume the report under test.
        for _ in 0..3 {
            let prompt = user_prompt("loaded turn");
            let metadata = EventMetadata::host(&prompt);
            self.record(prompt, metadata, old);
            self.record(
                Event::ThinkingStarted,
                EventMetadata {
                    operation: Some(operation()),
                    ..EventMetadata::history()
                },
                old,
            );
        }
        let padding = match self.retention {
            Retention::Automatic => AUTO_MAX_EVENTS + COMPLETED_WORK_SWEEP_INTERVAL as usize,
            Retention::Explicit => 1152, // Past the newest-1000 floor.
        };
        for _ in 0..padding {
            self.record(agent_chunk("old transcript"), EventMetadata::history(), old);
        }
        disposable
    }

    fn prune_before(&self, before: i64) {
        let mut deleted = 0;
        self.store
            .prune_before(SESSION, before, &mut deleted)
            .unwrap();
        assert!(deleted > 0, "explicit pruning must delete real rows");
    }

    fn sweep(&mut self) {
        let disposable = self.cross_retention_floor();
        if matches!(self.retention, Retention::Explicit) {
            self.prune_before(self.now - 30_000);
        }
        self.assert_raw(&[disposable], false);
        self.parity();
    }

    fn evict_target_from_recent(&mut self) {
        for index in 0..RECENT + 4 {
            let id = format!("later-{index}");
            self.append(start(&id));
            // Later finishes must not provide a different producer-report hold.
            self.append(finish(&id, Some(true)));
        }
        assert!(!self
            .live
            .lifecycle_runs
            .iter()
            .any(|run| run.run_id == "target"));
    }
}

fn operation() -> AcpOperationMetadata {
    AcpOperationMetadata {
        correlation: NativeOperationCorrelation::new(None),
        outcome: None,
    }
}

#[test]
fn first_report_hold_survives_raw_deletion_but_stop_and_duplicate_do_not_rearm_it() {
    for retention in RETENTION_MODES {
        for inferred_first in [false, true] {
            let mut log = History::new(retention);
            log.stop_turn("initial turn");
            let anchor = log.append(start("target"));
            let mut old = vec![anchor];
            if inferred_first {
                old.push(log.append(finish("target", Some(true))));
            }
            old.push(log.append(finish("target", Some(false))));
            log.evict_target_from_recent();
            log.assert_raw(&old, true);
            log.hold(true);
            log.sweep();
            log.assert_raw(&old, false);
            log.hold(true);

            log.stop_turn("handle completion");
            log.hold(false);
            log.sweep();
            log.assert_raw(&old, false);
            let duplicate = log.append_at(finish("target", Some(false)), log.now);
            log.assert_raw(&[duplicate], true);
            log.hold(false);
            log.parity();
        }
    }
}

#[test]
fn expiry_uses_append_time_and_a_fresh_duplicate_cannot_refresh_it() {
    for retention in RETENTION_MODES {
        let mut log = History::new(retention);
        log.stop_turn("initial turn");
        let anchor = log.append(start("target"));
        let expired_at = log.now - BACKGROUND_AGENT_STALE_AFTER_MS - 60_000;
        let first = log.append_at(finish("target", Some(false)), expired_at);
        log.hold(false);
        log.evict_target_from_recent();
        log.sweep();
        log.assert_raw(&[anchor, first], false);
        log.hold(false);

        // Still within the hold window, but old enough for explicit history pruning.
        let duplicate = log.append(finish("target", Some(false)));
        log.assert_raw(&[duplicate], true);
        log.hold(false);
        log.sweep();
        log.assert_raw(&[duplicate], false);
        log.hold(false);
    }
}

#[test]
fn ambiguous_legacy_finish_is_not_a_report_and_does_not_consume_first_explicit_report() {
    let mut log = History::new(Retention::Explicit);
    log.stop_turn("initial turn");
    let anchor = log.append(start("target"));
    let unknown = log.append(finish("target", None));
    log.hold(false);
    let first = log.append(finish("target", Some(false)));
    log.hold(true);
    // Starting another execution is not acknowledgement of this pending report.
    let newer = log.append(start("target"));
    let inferred = log.append(finish("target", Some(true)));
    log.evict_target_from_recent();
    log.sweep();
    log.assert_raw(&[anchor, unknown, first, newer, inferred], false);
    log.hold(true);
}

#[test]
fn partial_prune_cannot_promote_a_surviving_duplicate_of_a_consumed_report() {
    let mut log = History::new(Retention::Explicit);
    log.stop_turn("initial turn");
    let anchor = log.append(start("target"));
    let original = log.append(finish("target", Some(false)));
    log.hold(true);
    log.stop_turn("handle completion");
    // First row on the retained side of the date cutoff; the original, its
    // anchor and the Stop are all older than the cutoff.
    let duplicate = log.append_at(finish("target", Some(false)), log.now);
    let newer = log.append(start("target"));
    log.append(finish("target", Some(true)));
    log.evict_target_from_recent();
    log.hold(false);
    log.cross_retention_floor();

    log.prune_before(log.now - 30_000);
    log.assert_raw(&[anchor, original], false);
    log.assert_raw(&[duplicate, newer], true);
    log.hold(false);
    log.parity();
    log.append(start("post-prune"));
    log.append(finish("post-prune", Some(true)));
    log.hold(false);
    log.parity();
}

#[test]
fn newest_start_remains_a_distinct_report_boundary_after_both_raw_starts_are_deleted() {
    for retention in RETENTION_MODES {
        let mut log = History::new(retention);
        log.stop_turn("initial turn");
        let older_start = log.append(start("target"));
        let original = log.append(finish("target", Some(false)));
        let newest_start = log.append(start("target"));
        let inferred = log.append(finish("target", Some(true)));
        log.evict_target_from_recent();
        log.hold(true);
        log.sweep();
        log.assert_raw(&[older_start, original, newest_start, inferred], false);
        log.hold(true);

        log.stop_turn("handle older completion");
        log.hold(false);
        let newest_report = log.append(finish("target", Some(false)));
        log.hold(true);
        log.parity();
        log.sweep();
        log.assert_raw(&[newest_report], false);
        log.hold(true);
    }
}

#[test]
fn raw_workflow_retention_is_bounded_by_recent_even_with_pending_reports() {
    for retention in RETENTION_MODES {
        let mut log = History::new(retention);
        log.stop_turn("initial turn");
        for index in 0..3 * RECENT {
            let id = format!("run-{index}");
            log.append(start(&id));
            log.append(finish(&id, Some(true)));
            log.append(finish(&id, Some(false)));
        }
        assert_eq!(log.live.lifecycle_runs.len(), RECENT);
        log.hold(true);
        log.sweep();
        log.hold(true);
        let raw_rows: i64 = log
            .store
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM acp_events WHERE session_id = ?1
                 AND discriminant IN ('WorkflowRunStarted', 'WorkflowRunFinished')",
                [SESSION],
                |row| row.get(0),
            )
            .unwrap();
        // Allow both finish edges for every displayed run, but none for the
        // 2 * RECENT older runs whose reports are still inside the hold window.
        assert!(
            raw_rows <= (3 * RECENT) as i64,
            "{retention:?} retained {raw_rows} raw workflow rows"
        );
    }
}
