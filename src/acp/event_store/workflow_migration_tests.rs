use super::test_support::{open_store, record_projection, stopped};
use super::{ControlKnowledge::Known, EventStore};
use crate::acp::state::Event;

fn report(inferred: Option<bool>) -> Event {
    Event::WorkflowRunFinished {
        run_id: "old".into(),
        status: None,
        inferred,
    }
}

#[test]
fn ledger_upgrade_keeps_provable_reports_without_promoting_unknowns() {
    let (dir, store) = open_store(0);
    for (id, inferred) in [("reported", Some(false)), ("unknown", None)] {
        record_projection(&store, id, 1, [stopped("end_turn"), report(inferred)]);
    }
    let path = dir.path().join("acp.db");
    drop(store);
    let mut conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch(
        "DROP TABLE acp_workflow_generations; DROP TABLE acp_workflow_pending_reports;",
    )
    .unwrap();
    assert!(EventStore::open(&path, 0, Default::default()).is_err());
    for _ in 0..2 {
        let tx = conn.transaction().unwrap();
        EventStore::migrate_workflow_ledger(&tx).unwrap();
        tx.commit().unwrap();
    }
    drop(conn);

    let store = EventStore::open(&path, 0, Default::default()).unwrap();
    assert_eq!(store.holds_live_work("reported").unwrap(), Known(true));
    assert_eq!(store.holds_live_work("unknown").unwrap(), Known(false));
    record_projection(
        &store,
        "reported",
        3,
        [stopped("end_turn"), report(Some(false))],
    );
    record_projection(&store, "unknown", 3, [report(Some(false))]);
    assert_eq!(store.holds_live_work("reported").unwrap(), Known(false));
    assert_eq!(store.holds_live_work("unknown").unwrap(), Known(true));
    store.delete_session_checked("reported").unwrap();
    record_projection(
        &store,
        "reported",
        1,
        [stopped("end_turn"), report(Some(false))],
    );
    assert_eq!(store.holds_live_work("reported").unwrap(), Known(true));
}
