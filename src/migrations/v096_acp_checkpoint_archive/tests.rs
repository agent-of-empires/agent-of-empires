use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use rusqlite::{params, types::ValueRef, Connection};
use serde_json::{json, Value};

use super::{migrate_in, ARCHIVE, BACKUPS, CHECKPOINT, COLUMNS, COMPLETION};
use crate::acp::control_cache::{checkpoint_through, hydrate, CheckpointGate};
use crate::acp::establishment::NativeOperationCorrelation;
use crate::acp::event_sender::{EventMetadata, EventScope};
use crate::acp::event_store::{ControlKnowledge, EventStore};
use crate::acp::protocol::{AcpOperationMetadata, AcpOriginalRequestResult, AcpPromptObservation};
use crate::acp::state::{
    AcpSessionId, AcpState, AgentName, Event, LifecycleRunRecord, FOLD_VERSION,
};
use crate::migrations::{self, progress, VERSION_FILE};
use crate::session::{projection, test_support, Instance, Status, Storage, View};
use crate::time::Timestamp;

const DB: &str = "acp_events.db";
const AT: i64 = 1_700_000_000_000;

fn fixture_store(path: &Path) -> Result<EventStore> {
    // The real constructor installs the history incarnation. Restrict the fixture's
    // file mode before SQLite can create any sidecars from it.
    let file = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    file.as_file()
        .set_permissions(fs::Permissions::from_mode(0o600))?;
    file.persist_noclobber(path)?;
    EventStore::open(path, 0, Default::default())
}

// Read SQLite TEXT and BLOB directly: rusqlite's owned Value::Text would
// attempt UTF-8 conversion and couldn't witness malformed TEXT losslessly.
#[derive(Debug, PartialEq, Eq)]
enum Cell {
    Null,
    Integer(i64),
    Real(u64),
    Text(Vec<u8>),
    Blob(Vec<u8>),
}

fn rows(conn: &Connection, sql: &str) -> Result<Vec<Vec<Cell>>> {
    let mut statement = conn.prepare(sql)?;
    let width = statement.column_count();
    let result = statement
        .query_map([], |row| {
            (0..width)
                .map(|column| {
                    Ok(match row.get_ref(column)? {
                        ValueRef::Null => Cell::Null,
                        ValueRef::Integer(n) => Cell::Integer(n),
                        ValueRef::Real(n) => Cell::Real(n.to_bits()),
                        ValueRef::Text(bytes) => Cell::Text(bytes.to_vec()),
                        ValueRef::Blob(bytes) => Cell::Blob(bytes.to_vec()),
                    })
                })
                .collect::<rusqlite::Result<Vec<_>>>()
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(result)
}

fn journal(conn: &Connection) -> Result<Vec<Vec<Cell>>> {
    rows(conn, "SELECT * FROM acp_events ORDER BY session_id, seq")
}

fn archive(conn: &Connection) -> Result<Vec<Vec<Cell>>> {
    rows(
        conn,
        &format!("SELECT * FROM {ARCHIVE} ORDER BY session_id, last_seq, row_key"),
    )
}

fn backup_references(conn: &Connection) -> Result<Vec<Vec<Cell>>> {
    rows(
        conn,
        &format!("SELECT reference FROM {BACKUPS} ORDER BY reference"),
    )
}

fn put_checkpoint(conn: &Connection, id: &str, head: i64, version: u32, json: &str) -> Result<()> {
    conn.execute(
        &format!("INSERT OR REPLACE INTO {CHECKPOINT} ({COLUMNS}) VALUES (?1, ?2, ?3, 'idle', ?4)"),
        params![id, head, version, json],
    )?;
    Ok(())
}

fn state(id: &str) -> AcpState {
    AcpState::new(AcpSessionId(id.into()), AgentName("claude".into()), None)
}

fn main_checkpoint(state: &mut AcpState) -> Result<Value> {
    state.updated_at = Timestamp::from_millis(AT).unwrap();
    let mut value: Value = serde_json::from_str(&state.to_checkpoint()?)?;
    // The pinned main v9 writer has origin/uncertainty but no run_owners.
    assert!(value
        .as_object_mut()
        .unwrap()
        .remove("run_owners")
        .is_some());
    Ok(value)
}

fn failure_events() -> Result<[(Event, EventMetadata); 2]> {
    let origin = serde_json::from_value(json!({
        "context": vec![8; 32],
        "generation": 3,
        "attempt_id": "00000000-0000-4000-8000-000000000001",
        "producer": "00000000-0000-4000-8000-000000000002",
        "owner": {
            "pid": 47,
            "generation": 9,
            "birth_fingerprint": { "boot": vec![7; 32], "process": vec![6; 32] },
        },
    }))?;
    let correlation: NativeOperationCorrelation = serde_json::from_value(json!({
        "operation_id": "00000000-0000-4000-8000-000000000003",
        "request_nonce": null,
    }))?;
    let admission = EventMetadata {
        scope: EventScope::OperationCurrent,
        native_origin: Some(origin),
        operation: Some(AcpOperationMetadata {
            correlation,
            outcome: None,
        }),
        ..EventMetadata::history()
    };
    let terminal = EventMetadata {
        scope: EventScope::HistoryOnly,
        native_prompt_id: Some(12),
        operation: Some(AcpOperationMetadata {
            correlation,
            outcome: Some(AcpOriginalRequestResult::Failed),
        }),
        prompt_observation: Some(AcpPromptObservation::Written {
            window_id: serde_json::from_value(json!("00000000-0000-4000-8000-000000000004"))?,
        }),
        ..admission.clone()
    };
    Ok([
        (Event::ThinkingStarted, admission),
        (
            Event::PromptRuntimeError {
                message: "fixture prompt failed".into(),
                evidence: None,
                native_subject: None,
            },
            terminal,
        ),
    ])
}

// Seed the committed fields as they existed in the old journal. We are not
// simulating a live runner or claiming receipt authority for these fixtures.
fn seed_event(
    conn: &Connection,
    id: &str,
    seq: u64,
    discriminant: &str,
    event: &Event,
    metadata: &EventMetadata,
) -> Result<()> {
    conn.execute(
        "INSERT INTO acp_events (session_id, seq, event_json, created_at, discriminant, scope, qualification_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![id, i64::try_from(seq)?, serde_json::to_string(event)?, AT, discriminant, metadata.scope as i64, metadata.encode_private()?],
    )?;
    Ok(())
}

fn seed_failure(conn: &Connection, id: &str) -> Result<AcpState> {
    let mut state = state(id);
    for (index, ((event, metadata), kind)) in failure_events()?
        .into_iter()
        .zip(["ThinkingStarted", "PromptRuntimeError"])
        .enumerate()
    {
        let seq = index as u64 + 1;
        seed_event(conn, id, seq, kind, &event, &metadata)?;
        state.apply_scoped_event(seq, &event, &metadata)?;
    }
    assert_eq!(
        state.operation_diagnostic.as_deref(),
        Some("fixture prompt failed")
    );
    assert!(state.operation_diagnostic_origin.is_some());
    Ok(state)
}

fn legacy_handoff(mut row: Instance, failed_id: &str) -> Result<Value> {
    let mut handoff = test_support::launch_owed_handoff(&row);
    handoff.stage = crate::session::TerminalHandoffStage::RetirementPending;
    row.acp_session_id = Some(failed_id.into());
    row.resume_probe_failed_sid = Some(failed_id.into());
    let mut value = serde_json::to_value(row)?;
    let mut handoff = serde_json::to_value(handoff)?;
    handoff
        .as_object_mut()
        .unwrap()
        .remove("preserve_native_history");
    value["terminal_handoff"] = handoff;
    Ok(value)
}

#[test]
#[serial_test::serial]
fn runner_orders_handoff_ledger_and_archive_and_preserves_mixed_rows() -> Result<()> {
    let _home = test_support::isolate_app_dir();
    let app = crate::session::get_app_dir()?;
    let storage = Storage::new_unwatched("archive-upgrade")?;
    let sessions = storage.sessions_path();
    let legacy = legacy_handoff(Instance::new("handoff", "/tmp/repo"), "failed")?;
    fs::write(sessions, serde_json::to_vec(&[legacy])?)?;
    migrations::set_version(93)?;

    let path = app.join(DB);
    drop(fixture_store(&path)?);
    let conn = Connection::open(&path)?;
    // This is the v093 fixture boundary, not a current database masquerading
    // as one: v094's decision is absent and v095's ledger does not exist.
    conn.execute_batch(
        "DROP TABLE acp_workflow_generations; DROP TABLE acp_workflow_pending_reports;",
    )?;
    let workflow = EventMetadata {
        scope: EventScope::SessionCurrent,
        native_origin: failure_events()?[0].1.native_origin,
        ..EventMetadata::history()
    };
    for (seq, event, kind) in [
        (
            1,
            Event::WorkflowRunStarted {
                run_id: "run".into(),
                started_at: None,
            },
            "WorkflowRunStarted",
        ),
        (
            2,
            Event::WorkflowRunFinished {
                run_id: "run".into(),
                status: None,
                inferred: Some(false),
            },
            "WorkflowRunFinished",
        ),
    ] {
        seed_event(&conn, "workflow", seq, kind, &event, &workflow)?;
    }

    let main = main_checkpoint(&mut seed_failure(&conn, "historical")?)?;
    let mut empty = state("no-origin");
    empty.last_seq = 2;
    let no_origin = main_checkpoint(&mut empty)?;
    let mut assignment = no_origin.clone();
    assignment["state"]["session_id"] = json!("assignment");
    assignment
        .as_object_mut()
        .unwrap()
        .remove("operation_diagnostic_origin");
    assignment["state"]
        .as_object_mut()
        .unwrap()
        .remove("operation_output_uncertain");
    assignment["state"]["session_assigned_seq"] = json!(1);
    let mut workflow_v9 = assignment.clone();
    workflow_v9["state"]["session_id"] = json!("workflow");
    workflow_v9["state"]
        .as_object_mut()
        .unwrap()
        .remove("session_assigned_seq");
    workflow_v9["run_owners"] = json!([]);
    let mut ambiguous = no_origin.clone();
    ambiguous["run_owners"] = json!([]);
    let cases = [
        (
            "historical",
            main.to_string(),
            "main",
            "historical_native_failure",
            Some(1),
            Some(2),
        ),
        (
            "no-origin",
            no_origin.to_string(),
            "main",
            "missing_native_diagnostic",
            None,
            None,
        ),
        (
            "assignment",
            assignment.to_string(),
            "assignment_compatible",
            "no_historical_claim",
            None,
            None,
        ),
        (
            "workflow",
            workflow_v9.to_string(),
            "workflow",
            "no_historical_claim",
            None,
            None,
        ),
        (
            "ambiguous",
            ambiguous.to_string(),
            "unidentified",
            "ambiguous_checkpoint_layout",
            None,
            None,
        ),
        (
            "duplicate",
            r#"{"state":{},"st\u0061te":{}}"#.into(),
            "unidentified",
            "invalid_checkpoint_json",
            None,
            None,
        ),
        (
            "positional",
            "[{},null]".into(),
            "unidentified",
            "invalid_checkpoint_layout",
            None,
            None,
        ),
    ];
    for (id, payload, ..) in &cases {
        put_checkpoint(&conn, id, 2, 9, payload)?;
    }
    empty.session_id = AcpSessionId("current".into());
    put_checkpoint(&conn, "current", 2, FOLD_VERSION, &empty.to_checkpoint()?)?;
    conn.execute_batch(&format!(
        "INSERT INTO {CHECKPOINT} VALUES ('raw-text', 2, 9, 'idle', CAST(X'FF0080' AS TEXT));
         INSERT INTO {CHECKPOINT} VALUES ('raw-blob', 2, 9, 'idle', X'FF0080');"
    ))?;
    let sources = rows(
        &conn,
        &format!("SELECT {COLUMNS} FROM {CHECKPOINT} ORDER BY session_id"),
    )?;
    let events = journal(&conn)?;
    drop(conn);

    let phases = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&phases);
    migrations::run_migrations_with(Some(Arc::new(move |event| match event {
        progress::Event::Started { version, .. } => recorded.lock().unwrap().push((version, false)),
        progress::Event::Finished { version, .. } => recorded.lock().unwrap().push((version, true)),
        _ => {}
    })))?;
    assert_eq!(
        phases.lock().unwrap().as_slice(),
        [
            (94, false),
            (94, true),
            (95, false),
            (95, true),
            (96, false),
            (96, true)
        ]
    );
    migrations::assert_schema_current()?;
    let migrated: Value = serde_json::from_slice(&fs::read(sessions)?)?;
    assert_eq!(
        migrated[0]["terminal_handoff"]["preserve_native_history"],
        json!(true)
    );

    let store = EventStore::open_for_daemon(&path, 0)?;
    let conn = store.test_conn();
    assert_eq!(journal(&conn)?, events);
    assert_eq!(
        rows(
            &conn,
            &format!("SELECT {COLUMNS} FROM {CHECKPOINT} ORDER BY session_id")
        )?,
        sources
    );
    let expected_archive: Vec<_> = sources
        .into_iter()
        .filter(|row| row[2] == Cell::Integer(9))
        .collect();
    assert_eq!(
        rows(
            &conn,
            &format!("SELECT {COLUMNS} FROM {ARCHIVE} ORDER BY session_id")
        )?,
        expected_archive
    );
    assert_eq!(rows(&conn, "SELECT start_seq, first_report_seq FROM acp_workflow_generations WHERE session_id = 'workflow' AND run_id = 'run'")?, vec![vec![Cell::Integer(1), Cell::Integer(2)]]);

    for (id, layout, disposition, admission, terminal) in cases
        .iter()
        .map(|(id, _, layout, disposition, admission, terminal)| {
            (*id, *layout, *disposition, *admission, *terminal)
        })
        .chain([
            (
                "raw-text",
                "unidentified",
                "invalid_checkpoint_json",
                None,
                None,
            ),
            ("raw-blob", "unidentified", "invalid_row_types", None, None),
        ])
    {
        let actual: (String, String, Option<i64>, Option<i64>) = conn.query_row(
            &format!("SELECT layout, disposition, admission_seq, terminal_seq FROM {ARCHIVE} WHERE session_id = ?1"),
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
        assert_eq!(
            (actual.0.as_str(), actual.1.as_str(), actual.2, actual.3),
            (layout, disposition, admission, terminal),
            "{id}"
        );
    }
    for (id, cell) in [
        ("raw-text", Cell::Text(vec![0xff, 0, 0x80])),
        ("raw-blob", Cell::Blob(vec![0xff, 0, 0x80])),
    ] {
        assert_eq!(
            rows(
                &conn,
                &format!("SELECT state_json FROM {ARCHIVE} WHERE session_id = '{id}'")
            )?,
            vec![vec![cell]]
        );
    }
    Ok(())
}

#[test]
#[serial_test::serial]
fn committed_retry_adds_changed_v9_source_without_replacing_the_first_copy() -> Result<()> {
    let _home = test_support::isolate_app_dir();
    let app = crate::session::get_app_dir()?;
    migrations::set_version(95)?;
    let path = app.join(DB);
    drop(fixture_store(&path)?);
    let conn = Connection::open(&path)?;
    put_checkpoint(&conn, "session", 1, 9, "original invalid JSON")?;
    drop(conn);

    // Simulate a crash after the database transaction committed, but before the
    // real runner published its outer marker. Never roll back a published marker.
    migrate_in(&app)?;
    assert_eq!(fs::read(app.join(VERSION_FILE))?, b"95");
    let conn = Connection::open(&path)?;
    let first = archive(&conn)?;
    assert_eq!(first.len(), 1);
    let backups = backup_references(&conn)?;
    let completion_sql = format!("SELECT * FROM {COMPLETION}");
    let completion = rows(&conn, &completion_sql)?;
    assert_eq!(backups.len(), 1);
    drop(conn);

    migrate_in(&app)?;
    let conn = Connection::open(&path)?;
    assert_eq!(archive(&conn)?, first);
    assert_eq!(backup_references(&conn)?, backups);
    assert_eq!(rows(&conn, &completion_sql)?, completion);
    // Same session, coordinates and version, different bytes: another source,
    // not a replacement archive record or a duplicate to ignore.
    put_checkpoint(&conn, "session", 1, 9, "different invalid JSON")?;
    drop(conn);
    assert_eq!(fs::read(app.join(VERSION_FILE))?, b"95");

    migrations::run_migrations()?;
    migrations::assert_schema_current()?;
    let store = EventStore::open_for_daemon(&path, 0)?;
    let conn = store.test_conn();
    assert!(archive(&conn)?.contains(&first[0]));
    assert_eq!(
        rows(
            &conn,
            &format!("SELECT state_json FROM {ARCHIVE} ORDER BY state_json")
        )?,
        vec![
            vec![Cell::Text(b"different invalid JSON".to_vec())],
            vec![Cell::Text(b"original invalid JSON".to_vec())]
        ]
    );
    let updated = backup_references(&conn)?;
    assert_eq!(updated.len(), 2);
    assert!(updated.contains(&backups[0]));
    assert_ne!(rows(&conn, &completion_sql)?, completion);
    Ok(())
}

#[test]
#[serial_test::serial]
fn fresh_install_can_open_but_current_marker_cannot_replace_db_completion() -> Result<()> {
    let _home = test_support::isolate_app_dir();
    let app = crate::session::get_app_dir()?;
    let path = app.join(DB);
    // Start just before the cutover so no earlier Docker migration runs.
    migrations::set_version(95)?;
    assert!(!path.exists());
    migrations::run_migrations()?;
    migrations::assert_schema_current()?;
    let marker = fs::read(app.join(VERSION_FILE))?;
    let store = EventStore::open_for_daemon(&path, 0)?;
    {
        let conn = store.test_conn();
        let fresh: i64 = conn.query_row(
            &format!("SELECT c.fresh FROM {COMPLETION} c JOIN acp_history_store h USING (id, incarnation)"),
            [],
            |row| row.get(0),
        )?;
        assert_eq!(fresh, 1);
        assert!(archive(&conn)?.is_empty() && backup_references(&conn)?.is_empty());
    }
    drop(store);

    let conn = Connection::open(&path)?;
    conn.execute(&format!("DELETE FROM {COMPLETION}"), [])?;
    let identity = rows(&conn, "SELECT * FROM acp_history_store")?;
    assert_eq!(identity.len(), 1);
    drop(conn);
    migrations::run_migrations()?;
    assert!(
        EventStore::open_for_daemon(&path, 0).is_err(),
        "a current outer marker must not replace missing DB completion"
    );
    assert_eq!(fs::read(app.join(VERSION_FILE))?, marker);
    let conn = Connection::open(&path)?;
    assert_eq!(rows(&conn, "SELECT * FROM acp_history_store")?, identity);
    assert!(rows(&conn, &format!("SELECT * FROM {COMPLETION}"))?.is_empty());
    Ok(())
}

#[test]
#[serial_test::serial]
fn missing_expected_store_refuses_fresh_initialization() -> Result<()> {
    for case in ["structured", "acp-id", "handoff", "sidecar"] {
        let _home = test_support::isolate_app_dir();
        let app = crate::session::get_app_dir()?;
        migrations::set_version(95)?;
        let mut row = Instance::new("lost store", "/tmp/repo");
        row.runtime = View::Terminal;
        let (witness, bytes) = match case {
            "sidecar" => (app.join("acp_events.db-wal"), b"orphaned sidecar".to_vec()),
            _ => {
                match case {
                    "structured" => row.runtime = View::Structured,
                    "acp-id" => row.acp_session_id = Some("native-id".into()),
                    "handoff" => {
                        row.terminal_handoff =
                            Some(Box::new(test_support::launch_owed_handoff(&row)))
                    }
                    _ => unreachable!(),
                }
                (
                    Storage::new_unwatched("missing-store")?
                        .sessions_path()
                        .to_path_buf(),
                    serde_json::to_vec(&[row])?,
                )
            }
        };
        fs::write(&witness, &bytes)?;
        assert!(migrations::run_migrations().is_err(), "{case}");
        assert_eq!(fs::read(app.join(VERSION_FILE))?, b"95", "{case}");
        assert!(!app.join(DB).exists(), "{case}");
        assert_eq!(fs::read(witness)?, bytes, "{case}");
    }
    Ok(())
}

#[test]
#[serial_test::serial]
fn capped_checkpoint_only_failure_is_preserved_but_never_replayed() -> Result<()> {
    let _home = test_support::isolate_app_dir();
    let app = crate::session::get_app_dir()?;
    migrations::set_version(95)?;
    let storage = Storage::new_unwatched("archive-replay")?;
    let mut row = Instance::new("capped history", "/tmp/repo");
    row.source_profile = "archive-replay".into();
    row.runtime = View::Structured;
    row.status = Status::Idle;
    let id = row.id.as_str();
    let path = app.join(DB);
    let store = fixture_store(&path)?;
    let mut warm = seed_failure(&store.test_conn(), id)?;
    assert_eq!(store.lowest_seq(id), Some(1));
    assert_eq!(store.highest_seq(id)?, 2);

    drop(store);
    let store = EventStore::open(&path, 2, Default::default())?;
    for (seq, title) in [(3, "first notice"), (4, "retained notice")] {
        let notice = Event::SessionNotice {
            severity: "info".into(),
            title: title.into(),
            description: None,
            key: Some("fixture".into()),
        };
        store.record_at(id, seq, &notice, AT)?;
        warm.apply_scoped_event(seq, &notice, &EventMetadata::history())?;
    }
    assert_eq!(
        rows(
            &store.test_conn(),
            "SELECT seq FROM acp_events ORDER BY seq"
        )?,
        vec![vec![Cell::Integer(3)], vec![Cell::Integer(4)]]
    );
    assert_eq!(store.highest_seq(id)?, 4);
    // Add a display-only archive canary, not a workflow publication. It must
    // not reappear in the fold or seed a workflow generation or report.
    warm.lifecycle_runs.push(LifecycleRunRecord {
        run_id: "archived-only".into(),
        progress: None,
        started_at: Some(Timestamp::from_millis(AT).unwrap()),
        finished: false,
        inferred: false,
        status: None,
        owner: None,
    });
    let legacy = main_checkpoint(&mut warm)?.to_string();
    let context = crate::acp::state::NativeEventContext::capture(&row, &storage)?;
    let mut native = crate::acp::state::NativeAvailabilityProjection::resolve(
        None,
        Some(context),
        None,
        false,
        None,
    );
    native.ready = true;
    let before = projection::current_recovery(&row, &storage, Some(&warm), native, true)?
        .expect("warm fold exposes the diagnostic");
    assert_eq!(
        before.reason,
        projection::SessionRecoveryReason::OperationFailed
    );

    put_checkpoint(&store.test_conn(), id, 4, 9, &legacy)?;
    let source = rows(
        &store.test_conn(),
        &format!("SELECT {COLUMNS} FROM {CHECKPOINT}"),
    )?;
    let surviving_journal = journal(&store.test_conn())?;
    drop(store);

    migrations::run_migrations()?;
    let store = EventStore::open_for_daemon(&path, 0)?;
    let archived = archive(&store.test_conn())?;
    assert_eq!(
        rows(
            &store.test_conn(),
            &format!("SELECT {COLUMNS} FROM {ARCHIVE}")
        )?,
        source
    );
    assert_eq!(
        rows(
            &store.test_conn(),
            &format!("SELECT layout, disposition, admission_seq, terminal_seq FROM {ARCHIVE}"),
        )?,
        vec![vec![
            Cell::Text(b"main".to_vec()),
            Cell::Text(b"missing_matching_terminal".to_vec()),
            Cell::Null,
            Cell::Null,
        ]]
    );
    assert_eq!(store.load_checkpoint(id).unwrap().fold_version, 9);
    assert!(checkpoint_through(&store, id, 4).is_none());

    let (folded, _) = hydrate(
        &store,
        id,
        AgentName("claude".into()),
        None,
        None,
        &CheckpointGate::default(),
    );
    assert_eq!(folded.last_seq, 4);
    assert_eq!(folded.state.session_notices.len(), 1);
    assert_eq!(folded.state.session_notices[0].title, "retained notice");
    assert_eq!(
        store.load_checkpoint(id).unwrap().fold_version,
        FOLD_VERSION
    );
    assert!(checkpoint_through(&store, id, 4).is_some());
    assert!(folded.state.operation_diagnostic.is_none());
    assert!(folded.state.operation_diagnostic_origin.is_none());
    assert!(folded.state.lifecycle_runs.is_empty());
    assert!(
        projection::current_recovery(&row, &storage, Some(&folded.state), native, true)?.is_none()
    );
    assert_ne!(store.holds_live_work(id)?, ControlKnowledge::Known(true));
    {
        let conn = store.test_conn();
        assert!(rows(&conn, "SELECT * FROM acp_workflow_generations")?.is_empty());
        assert!(rows(&conn, "SELECT * FROM acp_workflow_pending_reports")?.is_empty());
        assert_eq!(archive(&conn)?, archived);
        assert_eq!(journal(&conn)?, surviving_journal);
    }
    drop(store);
    let reopened = EventStore::open_for_daemon(&path, 0)?;
    assert!(checkpoint_through(&reopened, id, 4).is_some());
    assert_eq!(archive(&reopened.test_conn())?, archived);
    Ok(())
}
