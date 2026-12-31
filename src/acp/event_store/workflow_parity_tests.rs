use super::test_support::{approval, approval_resolved, open_store, record_projection, seqs};
use super::{prune_completed_pairs, EventStore};
use crate::acp::state::{AcpState, Event};

const SESSION: &str = "workflow-prune-parity";

fn start(id: &str) -> Event {
    Event::WorkflowRunStarted {
        run_id: id.into(),
        started_at: None,
    }
}

fn finish(id: &str, inferred: bool) -> Event {
    Event::WorkflowRunFinished {
        run_id: id.into(),
        status: None,
        inferred: Some(inferred),
    }
}

fn replay(store: &EventStore) -> AcpState {
    let mut state = AcpState::default();
    for row in store.replay_from(SESSION, 0).unwrap() {
        state
            .apply_scoped_event(row.seq, &row.event, &row.metadata)
            .unwrap();
    }
    state
}

#[test]
fn reopening_an_eviction_witness_does_not_resurrect_a_retained_first_report() {
    let (_tmp, store) = open_store(0);
    let mut events = vec![start("target"), finish("target", false)];
    for index in 0..20 {
        let id = format!("later-{index}");
        events.extend([start(&id), finish(&id, true)]);
    }
    events.push(start("later-0"));
    // These independent task rows can still prune after the paired candidate
    // rolls back, even inside the caller's transaction.
    for _ in 0..2 {
        events.extend([
            Event::BackgroundTaskStarted {
                task_id: "shell".into(),
                tool_call_id: None,
                description: None,
                workflow: None,
                started_at: None,
            },
            Event::BackgroundTaskFinished {
                task_id: "shell".into(),
                status: None,
                exit_code: None,
                ended_at: None,
            },
        ]);
    }
    let cutoff = events.len() as i64;
    record_projection(&store, SESSION, 1, events);
    let live = replay(&store);
    assert!(!live.lifecycle_runs.iter().any(|run| run.run_id == "target"));
    assert_eq!(
        live.lifecycle_runs
            .iter()
            .filter(|run| run.finished)
            .count(),
        19
    );
    assert!(live
        .lifecycle_runs
        .iter()
        .any(|run| run.run_id == "later-0" && !run.finished));

    let deleted = {
        let mut conn = store.conn();
        let tx = conn.transaction().unwrap();
        let deleted = prune_completed_pairs(&tx, &store.schema, SESSION, cutoff).unwrap();
        tx.commit().unwrap();
        deleted
    };
    // Rolled-back workflow deletes must not inflate the reported count.
    assert_eq!(deleted, 2);
    let retained = store.replay_from(SESSION, 0).unwrap();
    assert!(!retained.iter().any(|row| row.seq == 44 || row.seq == 45));
    assert!(retained.iter().any(|row| row.seq == 4));
    let cold = replay(&store);
    assert_eq!(cold.lifecycle_runs, live.lifecycle_runs);
    assert_eq!(cold.background_tasks, live.background_tasks);
}

#[test]
fn redundant_reports_prune_but_first_close_and_explicit_correction_replay() {
    let (_tmp, store) = open_store(0);
    record_projection(
        &store,
        SESSION,
        1,
        [
            start("target"),
            finish("target", true),
            finish("target", false),
            finish("target", false),
        ],
    );
    let live = replay(&store);
    let deleted = {
        let conn = store.conn();
        prune_completed_pairs(&conn, &store.schema, SESSION, 4).unwrap()
    };
    assert_eq!(deleted, 1);
    assert_eq!(seqs(&store.replay_from(SESSION, 0).unwrap()), [1, 2, 3]);
    assert_eq!(replay(&store).lifecycle_runs, live.lifecycle_runs);
}

#[test]
fn failed_paired_delete_rolls_back_without_aborting_the_callers_transaction() {
    let (_tmp, store) = open_store(0);
    record_projection(
        &store,
        SESSION,
        1,
        [approval("request"), approval_resolved("request")],
    );
    {
        let mut conn = store.conn();
        conn.execute_batch(
            "CREATE TEMP TRIGGER fail_paired_delete AFTER DELETE ON acp_events
             WHEN OLD.session_id = 'workflow-prune-parity'
               AND OLD.discriminant = 'ApprovalRequested'
             BEGIN SELECT RAISE(FAIL, 'injected paired delete failure'); END;",
        )
        .unwrap();
        let tx = conn.transaction().unwrap();
        let error = prune_completed_pairs(&tx, &store.schema, SESSION, 2).unwrap_err();
        assert!(error.downcast_ref::<rusqlite::Error>().is_some());
        assert!(format!("{error:#}").contains("injected paired delete failure"));
        tx.commit().unwrap();
    }
    assert_eq!(seqs(&store.replay_from(SESSION, 0).unwrap()), [1, 2]);
}
