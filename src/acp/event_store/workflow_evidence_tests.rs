use super::test_support::{agent_chunk, open_store, record_projection, stopped, user_prompt};
use super::{ControlKnowledge, EventStore};
use crate::acp::event_sender::EventMetadata;
use crate::acp::state::{AcpSessionId, AcpState, AgentName, Event};

const SESSION: &str = "workflow-evidence";

#[derive(Clone, Copy, Debug)]
enum Retention {
    Automatic,
    Explicit,
}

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
    live: AcpState,
    seq: u64,
    now: i64,
}

impl History {
    fn append(&mut self, event: Event) -> u64 {
        self.seq += 1;
        record_projection(&self.store, SESSION, self.seq, [event]);
        self.apply_newest();
        self.seq
    }

    fn history(&mut self, event: Event) {
        self.seq += 1;
        let metadata = if matches!(&event, Event::UserPromptSent { .. }) {
            EventMetadata::host(&event)
        } else {
            EventMetadata {
                operation: Some(crate::acp::protocol::AcpOperationMetadata {
                    correlation: crate::acp::establishment::NativeOperationCorrelation::new(None),
                    outcome: None,
                }),
                ..EventMetadata::history()
            }
        };
        self.store
            .record(SESSION, self.seq, &event, &metadata)
            .unwrap();
        self.apply_newest();
    }

    fn apply_newest(&mut self) {
        let stored = self.store.replay_from(SESSION, self.seq - 1).unwrap();
        assert_eq!(stored.len(), 1);
        self.live
            .apply_scoped_event(stored[0].seq, &stored[0].event, &stored[0].metadata)
            .unwrap();
        self.stamp(self.seq, self.now - 60_000);
    }

    fn stamp(&self, seq: u64, at: i64) {
        self.store
            .conn()
            .execute(
                "UPDATE acp_events SET created_at = ?1 WHERE session_id = ?2 AND seq = ?3",
                rusqlite::params![at, SESSION, seq as i64],
            )
            .unwrap();
    }

    fn hold(&self, expected: bool) {
        assert_eq!(
            self.store.holds_live_work(SESSION).unwrap(),
            ControlKnowledge::Known(expected)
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

    fn sweep(&mut self, retention: Retention) {
        // Disposable history must precede the protected last-two-turn window.
        for _ in 0..64 {
            self.history(agent_chunk("before protected turns"));
        }
        // Loaded historical turns establish the explicit history-prune bounds without
        // manufacturing a current Stop that would consume the report being tested.
        for _ in 0..3 {
            self.history(user_prompt("loaded turn"));
            self.history(Event::ThinkingStarted);
        }
        // Beyond both the automatic 64-event sweep and explicit newest-1000 floor.
        for _ in 0..1152 {
            self.history(agent_chunk("old transcript"));
        }
        if matches!(retention, Retention::Explicit) {
            let mut deleted = 0;
            self.store
                .prune_before(SESSION, self.now - 30_000, &mut deleted)
                .unwrap();
            assert!(deleted > 0, "explicit pruning must delete real rows");
        }
        assert!(self.store.replay_from(SESSION, 0).unwrap().len() < self.seq as usize);
        self.parity();
    }

    fn evict_target_from_recent(&mut self) {
        for index in 0..24 {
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

#[test]
fn first_report_hold_survives_real_retention_but_stop_and_duplicate_do_not_rearm_it() {
    for retention in [Retention::Automatic, Retention::Explicit] {
        for inferred_first in [false, true] {
            let (_tmp, store) = open_store(if matches!(retention, Retention::Automatic) {
                80
            } else {
                0
            });
            let mut log = History {
                store,
                live: empty_state(),
                seq: 0,
                now: crate::time::Timestamp::now().as_millis(),
            };
            log.append(user_prompt("initial turn"));
            log.append(Event::ThinkingStarted);
            log.append(stopped("prompt_complete"));
            log.append(start("target"));
            if inferred_first {
                log.append(finish("target", Some(true)));
            }
            log.append(finish("target", Some(false)));
            log.evict_target_from_recent();
            log.hold(true);
            log.sweep(retention);
            log.hold(true);
            log.append(user_prompt("handle completion"));
            log.append(Event::ThinkingStarted);
            log.append(stopped("prompt_complete"));
            log.hold(false);
            log.sweep(retention);
            let duplicate = log.append(finish("target", Some(false)));
            log.stamp(duplicate, log.now);
            log.hold(false);
            log.parity();
        }
    }
}

#[test]
fn expiry_keeps_first_report_identity_so_a_fresh_duplicate_cannot_refresh_it() {
    for retention in [Retention::Automatic, Retention::Explicit] {
        let (_tmp, store) = open_store(if matches!(retention, Retention::Automatic) {
            80
        } else {
            0
        });
        let mut log = History {
            store,
            live: empty_state(),
            seq: 0,
            now: crate::time::Timestamp::now().as_millis(),
        };
        log.append(user_prompt("initial turn"));
        log.append(Event::ThinkingStarted);
        log.append(stopped("prompt_complete"));
        log.append(start("target"));
        let first = log.append(finish("target", Some(false)));
        log.evict_target_from_recent();
        log.hold(true);
        log.stamp(first, log.now - 7 * 60_000);
        log.hold(false);
        log.sweep(retention);
        let duplicate = log.append(finish("target", Some(false)));
        log.stamp(duplicate, log.now);
        log.hold(false);
        log.sweep(retention);
        log.hold(false);
        assert!(log
            .store
            .replay_from(SESSION, 0)
            .unwrap()
            .iter()
            .any(|row| row.seq == first));
    }
}

#[test]
fn ambiguous_legacy_finish_is_not_a_report_and_does_not_consume_first_explicit_report() {
    let (_tmp, store) = open_store(0);
    let mut log = History {
        store,
        live: empty_state(),
        seq: 0,
        now: crate::time::Timestamp::now().as_millis(),
    };
    log.append(user_prompt("initial turn"));
    log.append(Event::ThinkingStarted);
    log.append(stopped("prompt_complete"));
    log.append(start("target"));
    log.append(finish("target", None));
    log.hold(false);
    log.append(finish("target", Some(false)));
    // Starting another execution is not acknowledgement of this pending report.
    log.append(start("target"));
    log.append(finish("target", Some(true)));
    log.evict_target_from_recent();
    log.hold(true);
    log.sweep(Retention::Explicit);
    log.hold(true);
}

#[test]
fn pruning_a_consumed_first_report_cannot_promote_a_surviving_duplicate() {
    let (_tmp, store) = open_store(0);
    let mut log = History {
        store,
        live: empty_state(),
        seq: 0,
        now: crate::time::Timestamp::now().as_millis(),
    };
    log.append(user_prompt("initial turn"));
    log.append(Event::ThinkingStarted);
    log.append(stopped("prompt_complete"));
    log.append(start("obsolete"));
    log.append(finish("obsolete", Some(true)));
    log.append(start("target"));
    let original = log.append(finish("target", Some(false)));
    log.append(user_prompt("handle completion"));
    log.append(Event::ThinkingStarted);
    let stop = log.append(stopped("prompt_complete"));
    let duplicate = log.append(finish("target", Some(false)));
    log.append(start("target"));
    log.append(finish("target", Some(true)));
    log.evict_target_from_recent();
    log.hold(false);
    let deleted =
        super::prune_completed_pairs(&log.store.conn(), &log.store.schema, SESSION, stop as i64)
            .unwrap();
    assert!(
        deleted > 0,
        "the cutoff must remove obsolete lifecycle rows"
    );
    let retained = log.store.replay_from(SESSION, 0).unwrap();
    assert!(retained.iter().any(|row| row.seq == duplicate));
    assert!(retained.iter().any(|row| row.seq == original));
    log.hold(false);
    log.parity();
    log.append(start("post-prune"));
    log.append(finish("post-prune", Some(true)));
    log.hold(false);
    log.parity();
}

#[test]
fn retention_preserves_newest_start_as_the_next_explicit_report_boundary() {
    for retention in [Retention::Automatic, Retention::Explicit] {
        let (_tmp, store) = open_store(if matches!(retention, Retention::Automatic) {
            80
        } else {
            0
        });
        let mut log = History {
            store,
            live: empty_state(),
            seq: 0,
            now: crate::time::Timestamp::now().as_millis(),
        };
        log.append(user_prompt("initial turn"));
        log.append(Event::ThinkingStarted);
        log.append(stopped("prompt_complete"));
        log.append(start("target"));
        let original = log.append(finish("target", Some(false)));
        let newest_start = log.append(start("target"));
        log.append(finish("target", Some(true)));
        log.evict_target_from_recent();
        log.hold(true);
        log.sweep(retention);
        log.hold(true);
        let retained = log.store.replay_from(SESSION, 0).unwrap();
        assert!(retained.iter().any(|row| row.seq == original));
        assert!(retained.iter().any(|row| row.seq == newest_start));
        log.append(user_prompt("handle older completion"));
        log.append(Event::ThinkingStarted);
        log.append(stopped("prompt_complete"));
        log.hold(false);
        log.append(finish("target", Some(false)));
        log.hold(true);
        log.parity();
        log.sweep(retention);
        log.hold(true);
    }
}
