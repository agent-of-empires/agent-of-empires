//! Persisted control-fold checkpoints, so a cold fold replays only the tail of
//! the log. A checkpoint summarizes the log through `last_seq`; retention may
//! prune those events, but once it prunes past `last_seq` the tail no longer
//! continues the checkpoint. Deleting the session's log deletes it.

use std::collections::HashMap;

use rusqlite::{params, OptionalExtension};
use tracing::warn;

use super::EventStore;
use crate::session::Status;

pub(super) const CHECKPOINT_TABLE: &str = "acp_control_checkpoint";

pub(super) fn ensure_schema(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    conn.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS {CHECKPOINT_TABLE} (
            session_id     TEXT    NOT NULL PRIMARY KEY,
            last_seq       INTEGER NOT NULL,
            fold_version   INTEGER NOT NULL,
            sidebar_status TEXT    NOT NULL,
            state_json     TEXT    NOT NULL
        );"
    ))
}

/// The outcome of [`EventStore::write_checkpoint`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckpointWrite {
    Written,
    /// Past the stored log, or not newer than the stored checkpoint.
    Refused,
    Failed,
}

/// A stored checkpoint, as `AcpState::to_checkpoint` wrote it.
pub struct StoredCheckpoint {
    pub last_seq: u64,
    pub fold_version: u32,
    pub state_json: String,
}

/// A checkpoint's summary next to its session's highest stored seq.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointHead {
    pub last_seq: u64,
    pub fold_version: u32,
    /// `None` when the stored text is not a status.
    pub sidebar_status: Option<Status>,
    /// 0 when the session has no events.
    pub head_seq: u64,
}

impl EventStore {
    pub fn load_checkpoint(&self, session_id: &str) -> Option<StoredCheckpoint> {
        Self::try_load_checkpoint(&self.reader(), session_id).unwrap_or_else(|e| {
            warn!(target: "acp.event_store", session = %session_id, "load checkpoint: {e}");
            None
        })
    }

    pub(super) fn try_load_checkpoint(
        conn: &rusqlite::Connection,
        session_id: &str,
    ) -> rusqlite::Result<Option<StoredCheckpoint>> {
        conn.query_row(
            &format!(
                "SELECT last_seq, fold_version, state_json FROM {CHECKPOINT_TABLE}
                 WHERE session_id = ?1"
            ),
            [session_id],
            |row| {
                Ok(StoredCheckpoint {
                    last_seq: row.get::<_, i64>(0)? as u64,
                    fold_version: row.get::<_, i64>(1)? as u32,
                    state_json: row.get(2)?,
                })
            },
        )
        .optional()
    }

    /// Every checkpoint's summary, without its state, keyed by session.
    pub fn checkpoint_heads(&self) -> HashMap<String, CheckpointHead> {
        let conn = self.reader();
        let sql = format!(
            "SELECT c.session_id, c.last_seq, c.fold_version, c.sidebar_status,
                    (SELECT MAX(seq) FROM {events} e WHERE e.session_id = c.session_id)
             FROM {CHECKPOINT_TABLE} c",
            events = self.schema.events_table()
        );
        let rows = conn.prepare(&sql).and_then(|mut stmt| {
            stmt.query_map([], |row| {
                let status: String = row.get(3)?;
                Ok((
                    row.get::<_, String>(0)?,
                    CheckpointHead {
                        last_seq: row.get::<_, i64>(1)? as u64,
                        fold_version: row.get::<_, i64>(2)? as u32,
                        sidebar_status: serde_json::from_value(status.into()).ok(),
                        head_seq: row.get::<_, Option<i64>>(4)?.unwrap_or(0) as u64,
                    },
                ))
            })?
            .collect::<rusqlite::Result<HashMap<_, _>>>()
        });
        rows.unwrap_or_else(|e| {
            warn!(target: "acp.event_store", "load checkpoint heads: {e}");
            HashMap::new()
        })
    }

    /// Store a checkpoint at `last_seq`. Refused when `last_seq` is past the
    /// stored log or not newer than a checkpoint of the same version.
    pub fn write_checkpoint(
        &self,
        session_id: &str,
        last_seq: u64,
        sidebar_status: Status,
        state_json: &str,
    ) -> CheckpointWrite {
        let sql = format!(
            "INSERT INTO {CHECKPOINT_TABLE}
                (session_id, last_seq, fold_version, sidebar_status, state_json)
             SELECT ?1, ?2, ?3, ?4, ?5
             WHERE ?2 <= (SELECT COALESCE(MAX(seq), 0) FROM {events} WHERE session_id = ?1)
             ON CONFLICT(session_id) DO UPDATE SET
                last_seq = excluded.last_seq,
                fold_version = excluded.fold_version,
                sidebar_status = excluded.sidebar_status,
                state_json = excluded.state_json
             WHERE excluded.last_seq > {CHECKPOINT_TABLE}.last_seq
                OR excluded.fold_version != {CHECKPOINT_TABLE}.fold_version",
            events = self.schema.events_table()
        );
        let written = self.conn().execute(
            &sql,
            params![
                session_id,
                i64::try_from(last_seq).unwrap_or(i64::MAX),
                crate::acp::state::FOLD_VERSION,
                sidebar_status.as_str(),
                state_json
            ],
        );
        match written {
            Ok(0) => CheckpointWrite::Refused,
            Ok(_) => CheckpointWrite::Written,
            Err(e) => {
                warn!(target: "acp.event_store", session = %session_id, "write checkpoint: {e}");
                CheckpointWrite::Failed
            }
        }
    }

    /// Whether retention may have pruned events after `seq`, so a checkpoint
    /// there no longer continues into the stored tail.
    pub fn pruned_past(&self, session_id: &str, seq: u64) -> bool {
        crate::events::pruned_past(
            &self.reader(),
            &self.schema,
            session_id,
            seq,
            super::RETENTION_PINNED_EVENT_DISCRIMINANTS,
        )
    }

    pub fn delete_checkpoint(&self, session_id: &str) {
        delete(&self.conn(), session_id);
    }

    pub(in crate::acp) fn discard_checkpoint(&self, session_id: &str, stale: &StoredCheckpoint) {
        if let Err(e) = self.conn().execute(
            &format!(
                "DELETE FROM {CHECKPOINT_TABLE} WHERE session_id = ?1
                 AND last_seq = ?2 AND fold_version = ?3 AND state_json = ?4"
            ),
            params![
                session_id,
                stale.last_seq as i64,
                stale.fold_version,
                stale.state_json
            ],
        ) {
            warn!(target: "acp.event_store", session = %session_id, "discard stale checkpoint: {e}");
        }
    }
}

pub(super) fn delete(conn: &rusqlite::Connection, session_id: &str) {
    if let Err(e) = conn.execute(
        &format!("DELETE FROM {CHECKPOINT_TABLE} WHERE session_id = ?1"),
        [session_id],
    ) {
        warn!(target: "acp.event_store", session = %session_id, "delete checkpoint: {e}");
    }
}
