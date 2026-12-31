//! Durable first-report evidence, independent of the retained event journal.

use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};

use crate::acp::event_sender::{EventMetadata, EventScope};
use crate::acp::state::Event;

// A generation remembers the first report even after its pending hold retires.
// A pending hold can outlive its generation when a later start reuses the key.
const SCHEMA: &[(&str, &str, &str)] = &[
    (
        "table",
        "acp_workflow_generations",
        "CREATE TABLE acp_workflow_generations (
            session_id TEXT NOT NULL,
            owner_key TEXT NOT NULL,
            run_id TEXT NOT NULL,
            start_seq INTEGER NOT NULL CHECK (start_seq >= 0),
            watermark INTEGER NOT NULL CHECK (watermark >= start_seq),
            first_report_seq INTEGER CHECK (
                first_report_seq <= watermark AND (
                    first_report_seq > start_seq OR (first_report_seq = 0 AND start_seq = 0)
                )
            ),
            PRIMARY KEY (session_id, owner_key, run_id)
        ) WITHOUT ROWID, STRICT",
    ),
    (
        "table",
        "acp_workflow_pending_reports",
        "CREATE TABLE acp_workflow_pending_reports (
            session_id TEXT NOT NULL,
            seq INTEGER NOT NULL CHECK (seq >= 0),
            created_at INTEGER NOT NULL,
            PRIMARY KEY (session_id, seq)
        ) WITHOUT ROWID, STRICT",
    ),
    (
        "index",
        "acp_workflow_pending_reports_by_age",
        "CREATE INDEX acp_workflow_pending_reports_by_age
            ON acp_workflow_pending_reports (session_id, created_at)",
    ),
];

/// A partially installed schema must fail validation rather than be reseeded.
pub(super) fn schema_present(conn: &Connection) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE name IN (
           'acp_workflow_generations', 'acp_workflow_pending_reports',
           'acp_workflow_pending_reports_by_age'))",
        [],
        |row| row.get(0),
    )?)
}

/// Create the ledger within the caller's fresh-schema or migration transaction.
pub(super) fn create_schema(conn: &Connection) -> Result<()> {
    for &(_, name, sql) in SCHEMA {
        conn.execute_batch(sql)
            .with_context(|| format!("create workflow ledger object {name}"))?;
    }
    Ok(())
}

/// Require the versioned schema on open. Compare the stored DDL to check the
/// constraints and index definition as well as the columns and keys.
pub(super) fn validate_schema(conn: &Connection) -> Result<()> {
    let mut definition =
        conn.prepare("SELECT sql FROM main.sqlite_schema WHERE type = ?1 AND name = ?2")?;
    for &(kind, name, expected) in SCHEMA {
        let actual: Option<String> = definition
            .query_row(params![kind, name], |row| row.get(0))
            .optional()
            .with_context(|| format!("read workflow ledger definition for {name}"))?;
        ensure!(
            actual.as_deref() == Some(expected),
            "missing or incompatible workflow ledger {kind} {name}"
        );
    }
    Ok(())
}

/// Fold one newly inserted journal row (or one ordered seed row) in the caller's
/// write transaction. Rows at or below this key's watermark cannot change it.
pub(super) fn record(
    conn: &Connection,
    session_id: &str,
    seq: u64,
    event: &Event,
    metadata: &EventMetadata,
    created_at: i64,
) -> Result<()> {
    if !matches!(
        metadata.scope,
        EventScope::SessionCurrent | EventScope::OperationCurrent
    ) {
        return Ok(());
    }
    let (run_id, started) = match event {
        Event::WorkflowRunStarted { run_id, .. } => (run_id, true),
        Event::WorkflowRunFinished {
            run_id,
            inferred: Some(false),
            ..
        } => (run_id, false),
        _ => return Ok(()),
    };
    let seq =
        i64::try_from(seq).context("workflow ledger sequence exceeds SQLite integer range")?;
    // The empty key matches only other reports without an owner. The serialized
    // identity preserves the runner generation and birth fingerprint verbatim.
    let owner_key = metadata
        .native_origin
        .and_then(|origin| origin.owner)
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .context("serialize workflow ledger owner")?;
    let owner_key = owner_key.as_deref().unwrap_or("");

    if started {
        conn.prepare_cached(
            "INSERT INTO main.acp_workflow_generations AS incumbent
                (session_id, owner_key, run_id, start_seq, watermark)
             VALUES (?1, ?2, ?3, ?4, ?4)
             ON CONFLICT (session_id, owner_key, run_id) DO UPDATE
             SET start_seq = excluded.start_seq, watermark = excluded.watermark,
                 first_report_seq = NULL
             WHERE excluded.watermark > incumbent.watermark",
        )?
        .execute(params![session_id, owner_key, run_id, seq])?;
        return Ok(());
    }

    // A duplicate advances the watermark only. Even after retirement it does
    // not replace the first-report sequence or insert a new pending hold.
    let first_report: Option<i64> = conn
        .prepare_cached(
            "INSERT INTO main.acp_workflow_generations AS incumbent
                (session_id, owner_key, run_id, start_seq, watermark, first_report_seq)
             VALUES (?1, ?2, ?3, 0, ?4, ?4)
             ON CONFLICT (session_id, owner_key, run_id) DO UPDATE
             SET watermark = excluded.watermark,
                 first_report_seq = COALESCE(incumbent.first_report_seq, excluded.first_report_seq)
             WHERE excluded.watermark > incumbent.watermark
             RETURNING first_report_seq",
        )?
        .query_row(params![session_id, owner_key, run_id, seq], |row| {
            row.get(0)
        })
        .optional()?;
    if first_report == Some(seq) {
        conn.prepare_cached(
            "INSERT INTO main.acp_workflow_pending_reports (session_id, seq, created_at)
             VALUES (?1, ?2, ?3)",
        )?
        .execute(params![session_id, seq, created_at])?;
    }
    Ok(())
}

/// Remove only pending holds, preserving the generation's first-report witness.
/// The caller supplies a qualified, durable Stop boundary, if one is known.
pub(super) fn retire(
    conn: &Connection,
    session_id: &str,
    stopped: Option<u64>,
    stale_cutoff: i64,
) -> Result<()> {
    let stopped = stopped
        .map(i64::try_from)
        .transpose()
        .context("workflow ledger Stop sequence exceeds SQLite integer range")?;
    conn.prepare_cached(
        "DELETE FROM main.acp_workflow_pending_reports
         WHERE session_id = ?1 AND created_at < ?2",
    )?
    .execute(params![session_id, stale_cutoff])?;
    if let Some(stopped) = stopped {
        conn.prepare_cached(
            "DELETE FROM main.acp_workflow_pending_reports WHERE session_id = ?1 AND seq <= ?2",
        )?
        .execute(params![session_id, stopped])?;
    }
    Ok(())
}

/// `None` applies no Stop filter: a matching row is evidence of a possible
/// hold, not a known hold when the caller's Stop boundary is indeterminate.
pub(super) fn pending(
    conn: &Connection,
    session_id: &str,
    stopped: Option<i64>,
    stale_cutoff: i64,
) -> Result<bool> {
    let pending = conn
        .prepare_cached(
            "SELECT EXISTS (
                 SELECT 1 FROM main.acp_workflow_pending_reports
                 WHERE session_id = ?1 AND created_at >= ?3 AND (?2 IS NULL OR seq > ?2)
             )",
        )?
        .query_row(params![session_id, stopped, stale_cutoff], |row| row.get(0))?;
    Ok(pending)
}

/// Drop both kinds of evidence when the caller removes the session's journal.
pub(super) fn purge(conn: &Connection, session_id: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM main.acp_workflow_pending_reports WHERE session_id = ?1",
        [session_id],
    )?;
    conn.execute(
        "DELETE FROM main.acp_workflow_generations WHERE session_id = ?1",
        [session_id],
    )?;
    Ok(())
}
