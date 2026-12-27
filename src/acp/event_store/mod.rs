//! Disk-backed event log for structured view sessions.

mod account_limits;
mod attachments;
mod checkpoint;
#[cfg(test)]
mod corpus;
pub(crate) mod identity;
mod rate_limit;
pub mod read_stats;
mod replay;
mod search;
mod transcript_checkpoint;
pub(crate) mod transcript_grouping;
mod turns;
mod wakeups;

pub(crate) use wakeups::rebuild_waits;

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension};
use tracing::{debug, trace, warn};

use super::state::Event;
use crate::events;

pub use account_limits::{AccountState, WindowLimit};
pub use attachments::AttachmentBlob;
pub use checkpoint::{CheckpointHead, CheckpointWrite, StoredCheckpoint};
pub use rate_limit::{RateLimitPark, ResetProvenance};
pub use replay::last_replay_gap_end;
pub(super) use replay::ControlReplay;
pub use replay::{cursor_evicted, cursor_outside_retained, ReplayPage, ReplaySnapshot};
pub use search::ContentHit;
pub use transcript_checkpoint::TRANSCRIPT_RUNGS_KEPT;
pub use turns::{CompletedTurn, TerminalRepairProbe, UnresolvedBackgroundAgentLaunch};

/// Lifecycle and metadata events that do not count as session activity. All
/// but `PromptHandoffFailed` are also retention-pinned. `TurnStarted` is bookkeeping that every
/// reattach re-emits for an adopted turn, and pinned so a long turn keeps the
/// token a cold fold reads.
const NON_SUBSTANTIVE_EVENT_DISCRIMINANTS: &[&str] = &[
    "AvailableCommandsUpdated",
    "ModesAvailable",
    "CurrentModeChanged",
    "AcpSessionAssigned",
    "PromptCapabilities",
    "AuthStatusUpdated",
    "TurnStarted",
    "PromptHandoffFailed",
];

/// Paired lifecycle events as (start, start's id path, end, end's id path).
/// Teardown, cold folds, and unanswered-request checks find open work and
/// pending attention requests by pairing them, so the retention prune pins both
/// halves, and [`prune_completed_pairs`] drops a pair once it ends.
/// Background tasks are pruned by [`prune_background_tasks`] instead.
const PAIRED_RETENTION_EVENTS: &[(&str, &str, &str, &str)] = &[
    (
        "BackgroundAgentLaunched",
        "BackgroundAgentLaunched.agent_id",
        "BackgroundAgentCompleted",
        "BackgroundAgentCompleted.agent_id",
    ),
    (
        "WorkflowRunStarted",
        "WorkflowRunStarted.run_id",
        "WorkflowRunFinished",
        "WorkflowRunFinished.run_id",
    ),
    (
        "ApprovalRequested",
        "ApprovalRequested.approval.nonce",
        "ApprovalResolved",
        "ApprovalResolved.nonce",
    ),
    (
        "ElicitationRequested",
        "ElicitationRequested.elicitation.nonce",
        "ElicitationResolved",
        "ElicitationResolved.nonce",
    ),
];

/// How often (in seqs) a session's completed background work and superseded
/// `TurnStarted` rows are swept, which amortizes the delete scans.
const COMPLETED_WORK_SWEEP_INTERVAL: u64 = 64;

/// Rows the retention prune keeps: the pinned non-substantive events above, plus the
/// background work and task events, a run's latest progress (one row per
/// run, see [`replace_run_progress`]), and `AgentSwitched`, which bounds the
/// subagent queries.
const RETENTION_PINNED_EVENT_DISCRIMINANTS: &[&str] = &[
    "AvailableCommandsUpdated",
    "ModesAvailable",
    "CurrentModeChanged",
    "AcpSessionAssigned",
    "SessionContextReset",
    "SessionCleared",
    "AgentSwitched",
    "PromptCapabilities",
    "AuthStatusUpdated",
    "TurnStarted",
    "BackgroundAgentLaunched",
    "BackgroundAgentCompleted",
    "BackgroundTaskStarted",
    "BackgroundTaskFinished",
    "WorkflowRunStarted",
    "WorkflowRunFinished",
    "WorkflowRunProgress",
    "SubagentUpdated",
    "ApprovalRequested",
    "ApprovalResolved",
    "ElicitationRequested",
    "ElicitationResolved",
];

/// Turn ids a provider pushed, kept beside the log: a re-push has to be refused even when
/// the turn carried no agent text or retention has since dropped its rows.
const PROVIDER_TURN_TABLE: &str = "acp_provider_turns";

/// Idle read connections kept open; concurrent reads beyond this open more.
const MAX_IDLE_READERS: usize = 4;

/// SQLite-backed structured view event log.
pub struct EventStore {
    conn: Mutex<Connection>,
    /// Independent file-backed reader; private databases share `conn`.
    read_conn: Option<Mutex<Connection>>,
    readers: Mutex<Vec<Connection>>,
    db_path: std::path::PathBuf,
    schema: events::Schema,
    max_events_per_session: usize,
    /// Bumped after every committed write a projection of the log can see.
    revision: AtomicU64,
    /// Event rows the replay pages have read.
    #[cfg(any(test, debug_assertions))]
    rows_read: AtomicU64,
    /// Most event rows one replay read returned.
    #[cfg(any(test, debug_assertions))]
    largest_read: AtomicU64,
    #[cfg(test)]
    retained_read_gate: Mutex<Option<test_support::RetainedReadGate>>,
    #[cfg(any(test, debug_assertions))]
    floor_fails: std::sync::atomic::AtomicBool,
    #[cfg(any(test, debug_assertions))]
    through_fails: std::sync::atomic::AtomicBool,
    #[cfg(any(test, debug_assertions))]
    handoffs_fail: std::sync::atomic::AtomicBool,
    #[cfg(any(test, debug_assertions))]
    _temp_directory: Option<tempfile::TempDir>,
}

/// What recording a provider-pushed turn did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnAppend {
    /// The seqs the turn occupies and when it was stored, so a live subscriber can
    /// be sent the same block.
    Appended {
        first_seq: u64,
        last_seq: u64,
        recorded_at: crate::time::Timestamp,
    },
    /// The turn was already in the log, so nothing was written.
    Duplicate,
}

/// Create the provider turn table and invalidate grouping that predates indexed appends.
fn ensure_provider_turns(conn: &mut Connection) -> Result<()> {
    let tx = conn.transaction()?;
    tx.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS {PROVIDER_TURN_TABLE} (
            session_id TEXT NOT NULL,
            turn_id TEXT NOT NULL,
            grouping_accounted INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (session_id, turn_id)
        ) WITHOUT ROWID"
    ))
    .context("create provider turn table")?;
    let has_accounted: bool = tx.query_row(
        &format!(
            "SELECT COUNT(*) FROM pragma_table_info('{PROVIDER_TURN_TABLE}')
             WHERE name = 'grouping_accounted'"
        ),
        [],
        |row| row.get::<_, i64>(0).map(|count| count > 0),
    )?;
    if !has_accounted {
        tx.execute_batch(&format!(
            "ALTER TABLE {PROVIDER_TURN_TABLE}
             ADD COLUMN grouping_accounted INTEGER NOT NULL DEFAULT 0"
        ))?;
    }
    // Legacy turn ids do not identify their seq range. Any grouping for such a session
    // may cross an unindexed turn, even if a later ordinary write refreshed the index.
    // Clear only the derived states (never the events or dedup ids) and account for
    // those ids atomically, so subsequent opens preserve fresh grouping. An older
    // daemon writing after a downgrade leaves the new column at its legacy default.
    tx.execute_batch(&format!(
        "CREATE INDEX IF NOT EXISTS idx_acp_provider_turns_pending_grouping
         ON {PROVIDER_TURN_TABLE}(session_id) WHERE grouping_accounted = 0;
         UPDATE acp_events SET transcript_grouping = NULL
         WHERE transcript_grouping IS NOT NULL AND session_id IN (
             SELECT DISTINCT session_id FROM {PROVIDER_TURN_TABLE} WHERE grouping_accounted = 0
         );
         UPDATE {PROVIDER_TURN_TABLE} SET grouping_accounted = 1 WHERE grouping_accounted = 0"
    ))
    .context("invalidate legacy provider transcript grouping")?;
    tx.commit().context("migrate provider turn grouping")
}

/// Whether `turn_id` already names a turn in this session, by the turn's own record rather
/// than by the text it carried: a tool-only turn and a turn whose rows retention dropped are
/// both still present here.
fn provider_turn_present(conn: &Connection, session_id: &str, turn_id: &str) -> Result<bool> {
    let found: Option<i64> = conn
        .query_row(
            &format!("SELECT 1 FROM {PROVIDER_TURN_TABLE} WHERE session_id = ?1 AND turn_id = ?2"),
            rusqlite::params![session_id, turn_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

fn open_reader(db_path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI,
    )
    .with_context(|| format!("open read-only handle at {}", db_path.display()))?;
    conn.pragma_update(None, "query_only", "ON")
        .context("set query_only=ON on read handle")?;
    conn.busy_timeout(std::time::Duration::from_millis(1000))
        .context("set busy_timeout on read handle")?;
    Ok(conn)
}

/// A pooled read connection, or the writer's when none could be opened.
enum ReadConn<'a> {
    Pooled(&'a EventStore, Option<Connection>),
    Writer(MutexGuard<'a, Connection>),
}

impl std::ops::Deref for ReadConn<'_> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        match self {
            Self::Pooled(_, conn) => conn.as_ref().expect("held until drop"),
            Self::Writer(guard) => guard,
        }
    }
}

impl Drop for ReadConn<'_> {
    fn drop(&mut self) {
        if let Self::Pooled(store, conn) = self {
            let mut idle = store.readers.lock().unwrap_or_else(|p| p.into_inner());
            if idle.len() < MAX_IDLE_READERS {
                idle.extend(conn.take());
            }
        }
    }
}

impl EventStore {
    /// Open or create the database at `db_path`.
    pub fn open(db_path: &Path, max_events_per_session: usize) -> Result<Self> {
        // Prefix "acp" maps to the existing acp_events / acp_attachments tables.
        let schema = events::Schema::new("acp")?;
        let mut conn = events::open(db_path, &schema)?;
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_acp_events_session_discriminant_created_at
             ON acp_events(session_id, discriminant, created_at)",
        )
        .context("create background-agent probe index")?;
        identity::install(&mut conn)?;
        transcript_grouping::ensure_schema(&conn)?;
        if max_events_per_session != 0 {
            transcript_grouping::clear(&conn)?;
        }
        account_limits::ensure_schema(&conn).context("create account limits table")?;
        checkpoint::ensure_schema(&conn).context("create control checkpoint table")?;
        transcript_checkpoint::ensure_schema(&conn)
            .context("create transcript checkpoint table")?;
        ensure_provider_turns(&mut conn)?;
        wakeups::ensure_waits(&conn).context("create waits table")?;
        let private_database: bool = conn.query_row(
            "SELECT file = '' FROM pragma_database_list WHERE name = 'main'",
            [],
            |row| row.get(0),
        )?;
        let read_conn = if private_database {
            None
        } else {
            Some(Mutex::new(open_reader(db_path)?))
        };
        debug!(
            target: "acp.event_store",
            path = %db_path.display(),
            cap = max_events_per_session,
            "structured view event store opened"
        );
        Ok(Self {
            conn: Mutex::new(conn),
            read_conn,
            readers: Mutex::new(Vec::new()),
            db_path: db_path.to_path_buf(),
            schema,
            max_events_per_session,
            revision: AtomicU64::new(0),
            #[cfg(any(test, debug_assertions))]
            rows_read: AtomicU64::new(0),
            #[cfg(any(test, debug_assertions))]
            largest_read: AtomicU64::new(0),
            #[cfg(test)]
            retained_read_gate: Mutex::new(None),
            #[cfg(any(test, debug_assertions))]
            floor_fails: std::sync::atomic::AtomicBool::new(false),
            #[cfg(any(test, debug_assertions))]
            through_fails: std::sync::atomic::AtomicBool::new(false),
            #[cfg(any(test, debug_assertions))]
            handoffs_fail: std::sync::atomic::AtomicBool::new(false),
            #[cfg(any(test, debug_assertions))]
            _temp_directory: None,
        })
    }

    #[cfg(any(test, debug_assertions))]
    pub fn temporary_for_test(max_events_per_session: usize) -> Result<Self> {
        let directory = tempfile::tempdir()?;
        let mut store = Self::open(
            &directory.path().join("acp_events.db"),
            max_events_per_session,
        )?;
        store._temp_directory = Some(directory);
        Ok(store)
    }

    /// Changes whenever a write commits that a read of the log could observe.
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::SeqCst)
    }

    #[cfg(any(test, debug_assertions))]
    pub fn rows_read(&self) -> u64 {
        self.rows_read.load(Ordering::SeqCst)
    }

    /// Whether the rows read pass `above` within `within`.
    #[cfg(test)]
    pub(crate) fn wait_rows_read_above(&self, above: u64, within: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now() + within;
        while self.rows_read() <= above {
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        true
    }

    #[cfg(test)]
    pub(crate) fn largest_read(&self) -> u64 {
        self.largest_read.load(Ordering::SeqCst)
    }

    #[cfg(any(test, debug_assertions))]
    fn count_read(&self, rows: usize) {
        self.rows_read.fetch_add(rows as u64, Ordering::SeqCst);
        self.largest_read.fetch_max(rows as u64, Ordering::SeqCst);
    }

    pub(super) fn bump_revision(&self) {
        self.revision.fetch_add(1, Ordering::SeqCst);
    }

    #[track_caller]
    fn conn(&self) -> MutexGuard<'_, Connection> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        read_stats::record("writer_conn");
        conn
    }

    #[track_caller]
    fn read_conn(&self) -> MutexGuard<'_, Connection> {
        match self.read_conn.as_ref() {
            Some(conn) => {
                let conn = conn.lock().unwrap_or_else(|p| p.into_inner());
                read_stats::record("shared_read_conn");
                conn
            }
            None => {
                let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
                read_stats::record("writer_conn");
                conn
            }
        }
    }
    /// A connection for read-only queries that does not wait on writes.
    #[track_caller]
    fn reader(&self) -> ReadConn<'_> {
        if self.read_conn.is_none() {
            return ReadConn::Writer(self.conn());
        }
        let idle = self.readers.lock().unwrap_or_else(|p| p.into_inner()).pop();
        match idle.map_or_else(|| open_reader(&self.db_path), Ok) {
            Ok(conn) => {
                read_stats::record("pooled_read");
                ReadConn::Pooled(self, Some(conn))
            }
            Err(e) => {
                warn!(target: "acp.event_store", "read handle unavailable; reading on the writer: {e:#}");
                ReadConn::Writer(self.conn())
            }
        }
    }

    /// Make every query on the event table fail, or restore it.
    #[cfg(any(test, debug_assertions))]
    pub fn test_set_unavailable(&self, unavailable: bool) {
        let (from, to) = if unavailable {
            ("acp_events", "acp_events_offline")
        } else {
            ("acp_events_offline", "acp_events")
        };
        self.conn()
            .execute_batch(&format!("ALTER TABLE {from} RENAME TO {to}"))
            .unwrap();
    }

    /// Make only the lookup of pending waits fail.
    #[cfg(any(test, debug_assertions))]
    pub fn test_fail_wait_reads(&self) {
        self.conn()
            .execute_batch(&format!("DROP TABLE {}", wakeups::WAITS_TABLE))
            .unwrap();
    }

    /// Forget the waits and read them back from the log, as the update to their table does.
    #[cfg(any(test, debug_assertions))]
    pub fn test_rebuild_waits(&self) {
        rebuild_waits(&mut self.conn()).unwrap();
    }

    /// Make the replay floor read fail while the bounds and row scans keep working.
    #[cfg(any(test, debug_assertions))]
    pub fn test_fail_floor_reads(&self) {
        self.floor_fails
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Make every append fail while reads keep working, or restore appends.
    #[cfg(any(test, debug_assertions))]
    pub fn test_set_writes_failing(&self, failing: bool) {
        let sql = if failing {
            "CREATE TRIGGER fail_writes BEFORE INSERT ON acp_events \
             BEGIN SELECT RAISE(ABORT, 'injected'); END"
        } else {
            "DROP TRIGGER fail_writes"
        };
        self.conn().execute_batch(sql).unwrap();
    }

    /// Make bounded replays (`replay_through`) fail while other reads keep working.
    #[cfg(any(test, debug_assertions))]
    pub fn test_fail_through_reads(&self) {
        self.through_fails
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Make `handoffs_after` fail while other reads keep working.
    #[cfg(any(test, debug_assertions))]
    pub fn test_fail_handoff_reads(&self) {
        self.handoffs_fail
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Append one event (a duplicate seq is ignored), then prune past the retention cap.
    pub fn record(&self, session_id: &str, seq: u64, event: &Event) -> Result<()> {
        self.record_stamped(session_id, seq, event).map(|_| ())
    }

    /// [`Self::record`], returning the time it stored for the event.
    pub fn record_stamped(
        &self,
        session_id: &str,
        seq: u64,
        event: &Event,
    ) -> Result<crate::time::Timestamp> {
        let json = serde_json::to_string(event)
            .with_context(|| format!("serialise event for {session_id}@{seq}"))?;
        self.record_json(session_id, seq, event, json)
    }

    /// Append `events` as seqs `1..` in one transaction, for seeding long logs.
    #[cfg(any(test, debug_assertions))]
    pub fn test_record_all(&self, session_id: &str, events: &[Event]) {
        let now_ms = crate::time::Timestamp::now().as_millis();
        let mut conn = self.conn();
        let tx = conn.transaction().unwrap();
        for (i, event) in events.iter().enumerate() {
            let json = serde_json::to_string(event).unwrap();
            events::insert_event(&tx, &self.schema, session_id, i as u64 + 1, &json, now_ms)
                .unwrap();
        }
        tx.commit().unwrap();
        drop(conn);
        self.bump_revision();
    }

    /// Append a `RateLimit` whose reset was copied from an earlier event, stamped with when that
    /// reset was originally reported and the window it was reported for. Only an inherited reset
    /// carries the stamp; any other `RateLimit` is observed when it is recorded.
    pub fn record_inherited_rate_limit(
        &self,
        session_id: &str,
        seq: u64,
        event: &Event,
        observed_at_ms: i64,
        source_window: &str,
    ) -> Result<()> {
        self.record_rate_limit(
            session_id,
            seq,
            event,
            Some((observed_at_ms, source_window)),
            None,
        )
        .map(|_| ())
    }

    /// Append a `RateLimit`, stamped with the account the launch that hit it ran on, and with
    /// `inherited` (see [`Self::record_inherited_rate_limit`]) when its reset was copied.
    /// Returns the time it stored for the event.
    pub fn record_rate_limit(
        &self,
        session_id: &str,
        seq: u64,
        event: &Event,
        inherited: Option<(i64, &str)>,
        account: Option<&str>,
    ) -> Result<crate::time::Timestamp> {
        let json = rate_limit_json(session_id, seq, event, inherited, account)?;
        self.record_json(session_id, seq, event, json)
    }

    /// [`Self::record_inherited_rate_limit`] with the event's own recorded time.
    #[cfg(any(test, debug_assertions))]
    pub fn record_inherited_rate_limit_at(
        &self,
        session_id: &str,
        seq: u64,
        event: &Event,
        observed_at_ms: i64,
        source_window: &str,
        created_at_ms: i64,
    ) -> Result<()> {
        let json = rate_limit_json(
            session_id,
            seq,
            event,
            Some((observed_at_ms, source_window)),
            None,
        )?;
        events::insert_event(
            &self.conn(),
            &self.schema,
            session_id,
            seq,
            &json,
            created_at_ms,
        )?;
        Ok(())
    }

    /// Record a provider-pushed block at `allocated_first`, the seq the supervisor's allocator
    /// reserved for it. A stored seq beyond that reservation wins, so a counter that is behind
    /// the log never overwrites a row.
    pub fn append_provider_turn(
        &self,
        session_id: &str,
        turn_id: &str,
        allocated_first: u64,
        events: &[Event],
    ) -> Result<TurnAppend> {
        if events.is_empty() {
            anyhow::bail!("a transcript append needs at least one event");
        }
        let now_ms = crate::time::Timestamp::now().as_millis();
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        if provider_turn_present(&tx, session_id, turn_id)? {
            return Ok(TurnAppend::Duplicate);
        }
        let highest: i64 = tx.query_row(
            &format!(
                "SELECT COALESCE(MAX(seq), 0) FROM {} WHERE session_id = ?1",
                self.schema.events_table()
            ),
            rusqlite::params![session_id],
            |row| row.get(0),
        )?;
        let mut last_seq = u64::try_from(highest)?.max(allocated_first.saturating_sub(1));
        let first_seq = last_seq + 1;
        for event in events {
            last_seq += 1;
            let json = serde_json::to_string(event)?;
            events::insert_event(&tx, &self.schema, session_id, last_seq, &json, now_ms)?;
            if self.max_events_per_session == 0 {
                transcript_grouping::record(&tx, session_id, last_seq, event)?;
            }
        }
        // With the turn's rows and grouping, so the identity cannot be recorded for a
        // block that rolled back. Capped stores intentionally keep no grouping.
        tx.execute(
            &format!(
                "INSERT INTO {PROVIDER_TURN_TABLE} (session_id, turn_id, grouping_accounted)
                 VALUES (?1, ?2, 1)"
            ),
            rusqlite::params![session_id, turn_id],
        )?;
        tx.commit()?;
        self.bump_revision();
        events::prune_retention(
            &conn,
            &self.schema,
            session_id,
            self.max_events_per_session,
            RETENTION_PINNED_EVENT_DISCRIMINANTS,
        );
        Ok(TurnAppend::Appended {
            first_seq,
            last_seq,
            recorded_at: crate::time::Timestamp::from_millis(now_ms)
                .unwrap_or_else(crate::time::Timestamp::now),
        })
    }

    fn record_json(
        &self,
        session_id: &str,
        seq: u64,
        event: &Event,
        json: String,
    ) -> Result<crate::time::Timestamp> {
        // Millisecond precision, so a live fold matches what a replay reads back.
        let now_ms = crate::time::Timestamp::now().as_millis();
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let inserted = events::insert_event(&tx, &self.schema, session_id, seq, &json, now_ms)?;
        // A repeated seq keeps its first write, so report that write's time.
        let stored_ms = if inserted != 0 {
            now_ms
        } else {
            tx.query_row(
                &format!(
                    "SELECT created_at FROM {} WHERE session_id = ?1 AND seq = ?2",
                    self.schema.events_table()
                ),
                rusqlite::params![session_id, seq as i64],
                |row| row.get(0),
            )?
        };
        if inserted != 0 {
            rate_limit::update_rate_limit_budget(&tx, &self.schema, session_id, seq, event);
            wakeups::track_waits(&tx, session_id, seq, event, now_ms)?;
            if let Event::WorkflowRunProgress { run_id, .. } = event {
                replace_run_progress(&tx, &self.schema, session_id, run_id)?;
            }
            if self.max_events_per_session == 0 {
                transcript_grouping::record(&tx, session_id, seq, event)?;
            }
        }
        tx.commit()?;
        self.bump_revision();
        trace!(
            target: "acp.event_store",
            session = %session_id,
            seq,
            kind = event_kind(&json),
            bytes = json.len(),
            duplicate = inserted == 0,
            "recorded event"
        );
        let pruned = events::prune_retention(
            &conn,
            &self.schema,
            session_id,
            self.max_events_per_session,
            RETENTION_PINNED_EVENT_DISCRIMINANTS,
        );
        // A rung summarizes events a prune may have removed.
        if pruned > 0 {
            if let Err(e) = transcript_checkpoint::delete(&conn, session_id) {
                warn!(target: "acp.event_store", session = %session_id, "delete transcript checkpoints: {e}");
            }
        }
        if self.max_events_per_session != 0 && seq.is_multiple_of(COMPLETED_WORK_SWEEP_INTERVAL) {
            if let Some(cutoff) = events::retention_cutoff(
                &conn,
                &self.schema,
                session_id,
                self.max_events_per_session,
            ) {
                prune_completed_pairs(&conn, &self.schema, session_id, cutoff);
                prune_superseded_turn_starts(&conn, &self.schema, session_id, cutoff);
            }
        }
        Ok(crate::time::Timestamp::from_millis(stored_ms)
            .unwrap_or_else(crate::time::Timestamp::now))
    }

    /// Record with an explicit `created_at` (ms epoch) for recency-sensitive tests.
    /// Hold the writer connection, as a slow save does.
    #[cfg(any(test, debug_assertions))]
    pub fn hold_writer(&self) -> MutexGuard<'_, Connection> {
        self.conn()
    }

    #[cfg(any(test, debug_assertions))]
    pub fn record_at(
        &self,
        session_id: &str,
        seq: u64,
        event: &Event,
        created_at_ms: i64,
    ) -> Result<()> {
        let json = serde_json::to_string(event)?;
        let conn = self.conn();
        events::insert_event(&conn, &self.schema, session_id, seq, &json, created_at_ms)?;
        wakeups::track_waits(&conn, session_id, seq, event, created_at_ms)?;
        Ok(())
    }

    /// Highest seq stored for `session_id`, or 0.
    pub fn highest_seq(&self, session_id: &str) -> u64 {
        let max = events::highest_seq(&self.reader(), &self.schema, session_id);
        trace!(
            target: "acp.event_store",
            session = %session_id,
            highest_seq = max,
            "highest_seq query"
        );
        max
    }

    /// Lowest seq still stored for `session_id`, or `None` when nothing is.
    pub fn lowest_seq(&self, session_id: &str) -> Option<u64> {
        let min = events::lowest_seq(&self.reader(), &self.schema, session_id);
        trace!(
            target: "acp.event_store",
            session = %session_id,
            lowest_seq = ?min,
            "lowest_seq query"
        );
        min
    }

    /// Every session with stored events, with its highest seq.
    pub fn all_session_seqs(&self) -> Vec<(String, u64)> {
        let collected = events::all_topic_seqs(&self.conn(), &self.schema);
        debug!(
            target: "acp.event_store",
            sessions = collected.len(),
            "all_session_seqs hydration"
        );
        collected
    }

    pub fn highest_seq_checked(&self, session_id: &str) -> Result<u64> {
        let seq: i64 = self.conn().query_row(
            &format!(
                "SELECT COALESCE(MAX(seq), 0) FROM {} WHERE session_id = ?1",
                self.schema.events_table()
            ),
            rusqlite::params![session_id],
            |row| row.get(0),
        )?;
        Ok(u64::try_from(seq)?)
    }

    pub fn handoff_context_event(
        &self,
        session_id: &str,
        after: u64,
        through: u64,
    ) -> Result<Option<(u64, Event)>> {
        let found: Option<(i64, String)> = self.conn().query_row(
        &format!("SELECT seq, event_json FROM {} WHERE session_id = ?1 AND seq > ?2 AND seq <= ?3 AND discriminant IN ('AcpSessionAssigned', 'SessionContextReset', 'SessionCleared') ORDER BY seq DESC LIMIT 1", self.schema.events_table()),
        rusqlite::params![session_id, i64::try_from(after)?, i64::try_from(through)?],
        |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional()?;
        found
            .map(|(seq, json)| -> Result<_> {
                Ok((u64::try_from(seq)?, serde_json::from_str(&json)?))
            })
            .transpose()
    }
    pub fn delete_session_checked(&self, session_id: &str) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        for table in [
            self.schema.events_table(),
            self.schema.attachments_table(),
            self.schema.pending_attachments_table(),
            self.schema.rate_limit_budgets_table(),
            checkpoint::CHECKPOINT_TABLE,
            transcript_checkpoint::TABLE,
            PROVIDER_TURN_TABLE,
            wakeups::WAITS_TABLE,
        ] {
            tx.execute(
                &format!("DELETE FROM {table} WHERE session_id = ?1"),
                rusqlite::params![session_id],
            )?;
        }
        tx.commit()?;
        self.bump_revision();
        Ok(())
    }

    pub fn handoff_stopped_after(&self, session_id: &str, after: u64) -> Result<bool> {
        let conn = self.conn();
        let mut statement = conn.prepare(&format!(
        "SELECT event_json FROM {} WHERE session_id = ?1 AND seq > ?2 AND discriminant = 'Stopped' ORDER BY seq DESC",
        self.schema.events_table(),
    ))?;
        let rows = statement.query_map(
            rusqlite::params![session_id, i64::try_from(after)?],
            |row| row.get::<_, String>(0),
        )?;
        for json in rows {
            match serde_json::from_str::<Event>(&json?)? {
                Event::Stopped { reason, .. } if reason == "user_stopped" => return Ok(true),
                Event::Stopped { .. } => {}
                _ => anyhow::bail!("persisted Stopped discriminant has a different event payload"),
            }
        }
        Ok(false)
    }
    /// Drop every event for a session, cascading to its attachment blobs.
    pub fn delete_session(&self, session_id: &str) {
        let deleted = {
            let mut conn = self.conn();
            // One transaction, so no reader sees rungs of a deleted log.
            let deleted = conn.transaction().and_then(|tx| {
                checkpoint::delete(&tx, session_id);
                transcript_checkpoint::delete(&tx, session_id)?;
                for table in [PROVIDER_TURN_TABLE, wakeups::WAITS_TABLE] {
                    tx.execute(
                        &format!("DELETE FROM {table} WHERE session_id = ?1"),
                        rusqlite::params![session_id],
                    )?;
                }
                let deleted = events::delete_topic(&tx, &self.schema, session_id);
                tx.commit().map(|()| deleted)
            });
            deleted.unwrap_or_else(|e| {
                warn!(target: "acp.event_store", session = %session_id, "delete session: {e}");
                0
            })
        };
        self.bump_revision();
        debug!(
            target: "acp.event_store",
            session = %session_id,
            deleted,
            "deleted session events"
        );
    }
}

/// Keeps only the run's highest-seq progress row, so the pinned progress stays
/// one row per run even when a lower seq lands late.
fn replace_run_progress(
    conn: &Connection,
    schema: &events::Schema,
    session_id: &str,
    run_id: &str,
) -> Result<()> {
    let stateful = transcript_grouping::stored_states_to_delete(conn, session_id, run_id)?;
    if conn.is_autocommit() {
        anyhow::bail!("transaction ended while reading transcript grouping for {session_id}");
    }
    conn.execute(
        &format!(
            "DELETE FROM {t} WHERE session_id = ?1
               AND discriminant = 'WorkflowRunProgress'
               AND json_extract(event_json, '$.WorkflowRunProgress.run_id') = ?2
               AND seq < (SELECT MAX(seq) FROM {t} WHERE session_id = ?1
                 AND discriminant = 'WorkflowRunProgress'
                 AND json_extract(event_json, '$.WorkflowRunProgress.run_id') = ?2)",
            t = schema.events_table()
        ),
        rusqlite::params![session_id, run_id],
    )
    .with_context(|| format!("replace progress of {run_id} for {session_id}"))?;
    transcript_grouping::carry_over_deleted(conn, session_id, &stateful)
}

/// Deletes every `TurnStarted` past the retention cutoff except the newest,
/// which the cold fold keeps as the live turn token.
fn prune_superseded_turn_starts(
    conn: &Connection,
    schema: &events::Schema,
    session_id: &str,
    cutoff: i64,
) {
    let sql = format!(
        "DELETE FROM {t} WHERE session_id = ?1
           AND discriminant = 'TurnStarted'
           AND seq <= ?2
           AND seq < (SELECT MAX(seq) FROM {t} WHERE session_id = ?1
             AND discriminant = 'TurnStarted')",
        t = schema.events_table()
    );
    if let Err(e) = conn.execute(&sql, rusqlite::params![session_id, cutoff]) {
        warn!(target: "acp.event_store", "prune superseded turn starts {session_id}: {e}");
    }
}

/// Deletes paired lifecycle events that have ended and fell past the retention
/// cutoff, leaving open work and unanswered attention requests pinned. Starts go
/// first, so an end is never removed while its start survives (that start would
/// then read as open).
fn prune_completed_pairs(
    conn: &Connection,
    schema: &events::Schema,
    session_id: &str,
    cutoff: i64,
) {
    let events = schema.events_table();
    // Pinned progress of an ended run goes before its end can be deleted.
    let delete_progress = format!(
        "DELETE FROM {events} AS progress
         WHERE progress.session_id = ?1 AND progress.seq <= ?2
           AND progress.discriminant = 'WorkflowRunProgress'
           AND EXISTS (
               SELECT 1 FROM {events} AS ended
               WHERE ended.session_id = ?1 AND ended.discriminant = 'WorkflowRunFinished'
                 AND ended.seq > progress.seq
                 AND json_extract(ended.event_json, '$.WorkflowRunFinished.run_id') =
                     json_extract(progress.event_json, '$.WorkflowRunProgress.run_id'))"
    );
    if let Err(e) = conn.execute(&delete_progress, rusqlite::params![session_id, cutoff]) {
        warn!(target: "acp.event_store", "prune run progress {session_id}: {e}");
        return;
    }
    for (start, start_id, end, end_id) in PAIRED_RETENTION_EVENTS {
        // An end closes only the starts before it: ids may be reused.
        let delete_started = format!(
            "DELETE FROM {events} AS started
             WHERE started.session_id = ?1 AND started.seq <= ?2
               AND started.discriminant = '{start}'
               AND EXISTS (
                   SELECT 1 FROM {events} AS ended
                   WHERE ended.session_id = ?1 AND ended.discriminant = '{end}'
                     AND ended.seq > started.seq
                     AND json_extract(ended.event_json, '$.{end_id}') =
                         json_extract(started.event_json, '$.{start_id}'))"
        );
        let delete_ended = format!(
            "DELETE FROM {events} AS ended
             WHERE ended.session_id = ?1 AND ended.seq <= ?2
               AND ended.discriminant = '{end}'
               AND NOT EXISTS (
                   SELECT 1 FROM {events} AS started
                   WHERE started.session_id = ?1 AND started.discriminant = '{start}'
                     AND started.seq < ended.seq
                     AND json_extract(ended.event_json, '$.{end_id}') =
                         json_extract(started.event_json, '$.{start_id}'))"
        );
        for sql in [delete_started, delete_ended] {
            if let Err(e) = conn.execute(&sql, rusqlite::params![session_id, cutoff]) {
                warn!(target: "acp.event_store", "prune completed work {session_id}: {e}");
                return;
            }
        }
    }
    if let Err(e) = prune_background_tasks(conn, schema, session_id, cutoff) {
        warn!(target: "acp.event_store", "prune background tasks {session_id}: {e:#}");
    }
}

/// Folds the task events up to `cutoff` with the live fold and prunes them:
/// a plain id keeps only its latest start and the finish that closed it; an id
/// owning a workflow run keeps every event (runs are never evicted); any other
/// id keeps none. Cap eviction depends on history a restart erases, so the
/// kept rows are replayed first: if they would not rebuild the live tasks and
/// runs, nothing is deleted.
fn prune_background_tasks(
    conn: &Connection,
    schema: &events::Schema,
    session_id: &str,
    cutoff: i64,
) -> Result<()> {
    use super::state::{AcpState, BackgroundTaskStatus::Running};

    let events = schema.events_table();
    let task_events = "('BackgroundTaskStarted', 'BackgroundTaskFinished')";
    let rows: Vec<(i64, String)> = conn
        .prepare(&format!(
            "SELECT seq, event_json FROM {events}
             WHERE session_id = ?1 AND seq <= ?2 AND discriminant IN {task_events}
             ORDER BY seq"
        ))?
        .query_map(rusqlite::params![session_id, cutoff], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut decoded = Vec::with_capacity(rows.len());
    for (seq, json) in rows {
        let event = decode(&json).with_context(|| format!("decode task event {seq}"))?;
        decoded.push((seq, event));
    }
    let mut state = AcpState::default();
    let mut starts = std::collections::HashMap::new();
    let mut finishes = std::collections::HashMap::new();
    // Per evicted id: the rows of the finished records that made it overflow.
    let mut witnesses: Vec<(String, Vec<i64>)> = Vec::new();
    for (seq, event) in decoded.iter().cloned() {
        let mut finished_id = None;
        match &event {
            Event::BackgroundTaskStarted { task_id, .. } => {
                starts.insert(task_id.clone(), seq);
                finishes.remove(task_id);
            }
            Event::BackgroundTaskFinished { task_id, .. }
                if state
                    .background_tasks
                    .iter()
                    .any(|t| t.task_id == *task_id && t.status == Running) =>
            {
                finishes.insert(task_id.clone(), seq);
                finished_id = Some(task_id.clone());
            }
            _ => {}
        }
        let before: Vec<(String, bool)> = match finished_id {
            Some(_) => state
                .background_tasks
                .iter()
                .map(|t| (t.task_id.clone(), t.workflow))
                .collect(),
            None => Vec::new(),
        };
        state.apply_event(seq as u64, event)?;
        let Some(trigger) = finished_id else { continue };
        for (id, workflow) in before {
            if state.background_tasks.iter().any(|t| t.task_id == id) {
                continue;
            }
            let rows = state
                .background_tasks
                .iter()
                .filter(|t| t.workflow == workflow && t.status != Running)
                .map(|t| &t.task_id)
                .chain([&trigger])
                .flat_map(|id| [starts.get(id), finishes.get(id)])
                .flatten()
                .copied()
                .collect();
            witnesses.push((id, rows));
        }
    }
    let full_ids: std::collections::BTreeSet<&str> = state
        .workflow_runs
        .iter()
        .map(|r| r.task_id.as_str())
        .collect();
    let kept_seqs: Vec<i64> = state
        .background_tasks
        .iter()
        .flat_map(|t| [starts.get(&t.task_id), finishes.get(&t.task_id)])
        .flatten()
        .copied()
        .chain(
            witnesses
                .iter()
                .filter(|(id, _)| full_ids.contains(id.as_str()))
                .flat_map(|(_, rows)| rows.iter().copied()),
        )
        .collect();
    let mut replayed = AcpState::default();
    for (seq, event) in decoded {
        let id = match &event {
            Event::BackgroundTaskStarted { task_id, .. }
            | Event::BackgroundTaskFinished { task_id, .. } => task_id.as_str(),
            _ => continue,
        };
        if kept_seqs.contains(&seq) || full_ids.contains(id) {
            replayed.apply_event(seq as u64, event.clone())?;
        }
    }
    if replayed.background_tasks != state.background_tasks
        || replayed.workflow_runs != state.workflow_runs
    {
        debug!(
            target: "acp.event_store",
            "kept the task log of {session_id} unpruned: the pruned log would not replay to the live state"
        );
        return Ok(());
    }
    conn.execute(
        &format!(
            "DELETE FROM {events}
             WHERE session_id = ?1 AND seq <= ?2 AND discriminant IN {task_events}
               AND seq NOT IN (SELECT value FROM json_each(?3))
               AND COALESCE(
                     json_extract(event_json, '$.BackgroundTaskStarted.task_id'),
                     json_extract(event_json, '$.BackgroundTaskFinished.task_id'))
                   NOT IN (SELECT value FROM json_each(?4))"
        ),
        rusqlite::params![
            session_id,
            cutoff,
            serde_json::to_string(&kept_seqs)?,
            serde_json::to_string(&full_ids)?
        ],
    )?;
    Ok(())
}

/// A `RateLimit`'s JSON with its stamps, see `record_rate_limit`.
fn rate_limit_json(
    session_id: &str,
    seq: u64,
    event: &Event,
    inherited: Option<(i64, &str)>,
    account: Option<&str>,
) -> Result<String> {
    let mut value = serde_json::to_value(event)
        .with_context(|| format!("serialise event for {session_id}@{seq}"))?;
    let object = value
        .get_mut("RateLimit")
        .and_then(serde_json::Value::as_object_mut)
        .context("rate-limit stamp on an event that is not a RateLimit")?;
    if let Some((observed_at_ms, source_window)) = inherited {
        object.insert(
            rate_limit::INHERITED_OBSERVATION_KEY.into(),
            observed_at_ms.into(),
        );
        object.insert(
            rate_limit::INHERITED_WINDOW_KEY.into(),
            source_window.into(),
        );
    }
    if let Some(account) = account {
        object.insert(rate_limit::ACCOUNT_KEY.into(), account.into());
    }
    Ok(value.to_string())
}

fn decode(json: &str) -> Option<Event> {
    serde_json::from_str(json).ok()
}

fn decode_logged(json: &str, session_id: &str, what: &str) -> Option<Event> {
    serde_json::from_str(json)
        .map_err(|e| {
            warn!(
                target: "acp.event_store",
                session = %session_id,
                "{what}: deserialise failed: {e}"
            )
        })
        .ok()
}

/// Log a failed query as `None`.
fn logged<T>(result: rusqlite::Result<T>, what: &str, session_id: &str) -> Option<T> {
    result
        .map_err(|e| warn!(target: "acp.event_store", "{what} for {session_id}: {e}"))
        .ok()
}

/// Run a single-column string query bound to `session_id`; empty on error.
fn query_strings(conn: &Connection, sql: &str, what: &str, session_id: &str) -> Vec<String> {
    let Some(mut stmt) = logged(conn.prepare(sql), what, session_id) else {
        return Vec::new();
    };
    let rows = stmt.query_map(rusqlite::params![session_id], |row| row.get::<_, String>(0));
    logged(rows, what, session_id)
        .map(|rows| rows.filter_map(|r| r.ok()).collect())
        .unwrap_or_default()
}

/// Variant name of a serialized event, for trace breadcrumbs that must not
/// dump payloads. Serde writes `{"Variant":{..}}`, or `"Variant"` for unit ones.
fn event_kind(json: &str) -> &str {
    json.trim_start_matches(['{', '"'])
        .split(['"', ':'])
        .next()
        .unwrap_or_default()
}

#[cfg(test)]
pub(super) mod test_support {
    use super::*;
    use tempfile::TempDir;

    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(in crate::acp::event_store) enum RetainedReadStage {
        Snapshot,
        BeforeDecode,
        Through(u64),
    }

    pub(in crate::acp::event_store) struct RetainedReadGate {
        session: String,
        stage: RetainedReadStage,
        reached: std::sync::mpsc::Sender<()>,
        release: std::sync::mpsc::Receiver<()>,
    }

    pub(in crate::acp::event_store) fn gate_retained_read(
        store: &EventStore,
        session: &str,
        stage: RetainedReadStage,
    ) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (reached, entered) = std::sync::mpsc::channel();
        let (release, resume) = std::sync::mpsc::channel();
        let mut slot = store.retained_read_gate.lock().unwrap();
        assert!(slot.is_none());
        *slot = Some(RetainedReadGate {
            session: session.into(),
            stage,
            reached,
            release: resume,
        });
        (entered, release)
    }

    impl EventStore {
        pub(in crate::acp::event_store) fn pause_retained_read(
            &self,
            session: &str,
            stage: RetainedReadStage,
        ) {
            let gate = {
                let mut slot = self.retained_read_gate.lock().unwrap();
                if slot
                    .as_ref()
                    .is_some_and(|gate| gate.session == session && gate.stage == stage)
                {
                    slot.take()
                } else {
                    None
                }
            };
            if let Some(gate) = gate {
                gate.reached.send(()).unwrap();
                let _ = gate.release.recv();
            }
        }
    }

    pub(in crate::acp::event_store) fn open_store(max: usize) -> (TempDir, EventStore) {
        let tmp = TempDir::new().unwrap();
        let store = EventStore::open(&tmp.path().join("acp.db"), max).unwrap();
        (tmp, store)
    }

    /// Record `events` at consecutive seqs starting from `first_seq`.
    pub(in crate::acp::event_store) fn record_from(
        store: &EventStore,
        session_id: &str,
        first_seq: u64,
        events: impl IntoIterator<Item = Event>,
    ) {
        for (i, event) in events.into_iter().enumerate() {
            store
                .record(session_id, first_seq + i as u64, &event)
                .unwrap();
        }
    }

    pub(in crate::acp::event_store) fn seqs(events: &[(u64, Event)]) -> Vec<u64> {
        events.iter().map(|(seq, _)| *seq).collect()
    }

    pub use crate::acp::state::test_support::{
        chunk as agent_chunk, prompt as user_prompt, stopped,
    };

    pub(in crate::acp::event_store) fn tool_call(id: &str) -> crate::acp::state::ToolCall {
        crate::acp::state::ToolCall {
            prompt: None,
            id: id.into(),
            name: "Bash".into(),
            kind: "execute".into(),
            args_preview: "ls".into(),
            started_at: crate::time::Timestamp::now(),
            parent_tool_call_id: None,
            memory_recall: None,
            tool_presentation: None,
            diffs: Vec::new(),
        }
    }

    pub(in crate::acp::event_store) fn approval(nonce: &str) -> Event {
        Event::ApprovalRequested {
            approval: crate::acp::approvals::Approval {
                nonce: crate::acp::approvals::Nonce(nonce.into()),
                tool_call: tool_call("tc-approval"),
                destructive: false,
                options: Vec::new(),
                choice: false,
                plan: None,
                requested_at: crate::time::Timestamp::now(),
                resolved: None,
            },
        }
    }

    pub(in crate::acp::event_store) fn approval_resolved(nonce: &str) -> Event {
        Event::ApprovalResolved {
            nonce: crate::acp::approvals::Nonce(nonce.into()),
            decision: crate::acp::approvals::ApprovalDecision::Allow,
        }
    }

    pub(in crate::acp::event_store) fn elicitation(nonce: &str) -> Event {
        Event::ElicitationRequested {
            elicitation: crate::acp::elicitations::Elicitation {
                nonce: crate::acp::approvals::Nonce(nonce.into()),
                message: "Pick".into(),
                title: None,
                description: None,
                tool_call_id: None,
                kind: crate::acp::elicitations::ElicitationKind::Form {
                    questions: Vec::new(),
                },
                requested_at: crate::time::Timestamp::now(),
                resolved: None,
            },
        }
    }

    pub(in crate::acp::event_store) fn elicitation_resolved(nonce: &str) -> Event {
        Event::ElicitationResolved {
            nonce: crate::acp::approvals::Nonce(nonce.into()),
            outcome: crate::acp::elicitations::ElicitationOutcome::Accepted,
            answers: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;

    #[test]
    fn retention_keeps_every_pinned_event_in_both_serde_shapes() {
        let schema = events::Schema::new("acp").unwrap();
        let tmp = tempfile::TempDir::new().unwrap();
        let conn = events::open(&tmp.path().join("acp.db"), &schema).unwrap();
        for name in RETENTION_PINNED_EVENT_DISCRIMINANTS {
            for (shape, json) in [
                ("unit", format!("\"{name}\"")),
                ("struct", format!("{{\"{name}\":{{}}}}")),
            ] {
                let topic = format!("{name}-{shape}");
                events::insert_event(&conn, &schema, &topic, 1, &json, 1).unwrap();
                for seq in 2..=5u64 {
                    let filler = "{\"AgentMessageChunk\":{}}";
                    events::insert_event(&conn, &schema, &topic, seq, filler, 1).unwrap();
                }
                events::prune_retention(
                    &conn,
                    &schema,
                    &topic,
                    2,
                    RETENTION_PINNED_EVENT_DISCRIMINANTS,
                );
                let kept: Vec<u64> = events::scan(
                    &conn,
                    &schema,
                    &topic,
                    events::SeqBound::After(0),
                    events::Order::Asc,
                    None,
                )
                .into_iter()
                .map(|(s, _)| s)
                .collect();
                assert_eq!(kept, vec![1, 4, 5], "{name} ({shape})");
            }
        }
    }

    /// An unanswered attention request survives the retention cap, and its
    /// resolved pair is reclaimed at the next sweep so the pin stays bounded.
    #[test]
    fn attention_request_pairs_are_pinned_until_resolved_then_swept() {
        use crate::acp::approvals::Nonce;

        let (_tmp, store) = open_store(2);
        record_from(&store, "s-1", 1, [approval("a"), elicitation("e")]);
        record_from(
            &store,
            "s-1",
            3,
            (0..62).map(|i| agent_chunk(&format!("chunk-{i}"))),
        );
        assert_eq!(store.unresolved_approval_nonces("s-1"), [Nonce("a".into())]);
        assert_eq!(
            store.unresolved_elicitation_nonces("s-1"),
            [Nonce("e".into())]
        );

        record_from(
            &store,
            "s-1",
            65,
            [approval_resolved("a"), elicitation_resolved("e")],
        );
        record_from(
            &store,
            "s-1",
            67,
            (0..62).map(|i| agent_chunk(&format!("later-{i}"))),
        );

        let kept = seqs(&store.replay_from("s-1", 0));
        for gone in [1, 2, 65, 66] {
            assert!(
                !kept.contains(&gone),
                "a resolved pair kept seq {gone}: {kept:?}"
            );
        }
        assert!(store.unresolved_approval_nonces("s-1").is_empty());
        assert!(store.unresolved_elicitation_nonces("s-1").is_empty());
    }

    #[test]
    fn record_is_idempotent_and_persisted_shapes_stay_readable() {
        let (tmp, store) = open_store(1000);
        store
            .record_at("s-1", 1, &user_prompt("hi"), 1_000)
            .unwrap();
        let again = store.record_stamped("s-1", 1, &Event::ThinkingStarted);
        assert_eq!(
            again.ok(),
            crate::time::Timestamp::from_millis(1_000),
            "a repeated seq reports its first write's time"
        );
        store.record("s-1", 2, &agent_chunk("hi back")).unwrap();
        store.record("s-2", 1, &Event::ThinkingStarted).unwrap();
        drop(store);

        let store = EventStore::open(&tmp.path().join("acp.db"), 1000).unwrap();
        let replay = store.replay_from("s-1", 0);
        assert_eq!(seqs(&replay), [1, 2]);
        assert!(
            matches!(&replay[0].1, Event::UserPromptSent { text, .. } if text == "hi"),
            "the first write at a seq wins"
        );
        let mut listed = store.all_session_seqs();
        listed.sort();
        assert_eq!(listed, [("s-1".to_string(), 2), ("s-2".to_string(), 1)]);
        assert_eq!(store.lowest_seq("s-1"), Some(1));

        store.delete_session("s-1");
        assert_eq!(store.highest_seq("s-1"), 0);
        assert_eq!(store.lowest_seq("s-1"), None);
        assert_eq!(store.highest_seq("s-2"), 1, "siblings are untouched");

        // Persisted prompt shapes, legacy and current, stay readable.
        use crate::acp::state::DiffComment;
        let legacy: Event =
            serde_json::from_str(r#"{"UserPromptSent":{"text":"legacy"}}"#).expect("legacy event");
        assert!(
            matches!(legacy, Event::UserPromptSent { ref text, ref attachments, .. } if text == "legacy" && attachments.is_empty())
        );

        let comment = |repo_name: Option<&str>| DiffComment {
            id: "c-1".into(),
            repo_name: repo_name.map(Into::into),
            file_path: "src/main.rs".into(),
            side: "new".into(),
            start_line: 42,
            end_line: 45,
            body: "rename this".into(),
            captured_snippet: "fn main() {}".into(),
            language: Some("rust".into()),
            created_at: "2026-01-01T00:00:00Z".into(),
            updated_at: None,
        };
        let prompt = |repo_name| Event::UserDiffCommentsPrompt {
            intro: "Hey:".into(),
            outro: "Please address these comments.".into(),
            is_multi_repo: true,
            comments: vec![comment(repo_name)],
            assembled_markdown: "## Diff comments\n\n...".into(),
        };
        let json = serde_json::to_string(&prompt(None)).unwrap();
        for key in [
            "\"isMultiRepo\"",
            "\"assembledMarkdown\"",
            "\"filePath\"",
            "\"startLine\"",
        ] {
            assert!(json.contains(key), "{key} missing from {json}");
        }
        assert!(!json.contains("\"repoName\"") && !json.contains("\"updatedAt\""));

        store.record("shapes", 1, &prompt(Some("repoA"))).unwrap();
        match &store.replay_from("shapes", 0)[0].1 {
            Event::UserDiffCommentsPrompt {
                intro,
                is_multi_repo,
                comments,
                assembled_markdown,
                ..
            } => {
                assert_eq!(intro, "Hey:");
                assert!(*is_multi_repo);
                assert_eq!(comments[0].repo_name.as_deref(), Some("repoA"));
                assert_eq!(comments[0].start_line, 42);
                assert!(assembled_markdown.starts_with("## Diff comments"));
            }
            other => panic!("expected UserDiffCommentsPrompt, got {other:?}"),
        }
    }

    fn pinned_event(name: &str) -> Event {
        use crate::acp::state::{
            AuthStatus, AuthStatusKind, BackgroundAgentStatus, SubagentRecord, WorkflowProgress,
        };
        let now = crate::time::Timestamp::now;
        match name {
            "AvailableCommandsUpdated" => Event::AvailableCommandsUpdated { commands: vec![] },
            "ModesAvailable" => Event::ModesAvailable {
                current_mode_id: "default".into(),
                modes: vec![],
            },
            "CurrentModeChanged" => Event::CurrentModeChanged {
                current_mode_id: "default".into(),
            },
            "AcpSessionAssigned" => Event::AcpSessionAssigned {
                acp_session_id: "acp-xyz".into(),
            },
            "SessionContextReset" => Event::SessionContextReset {
                reason: "lost".into(),
            },
            "SessionCleared" => Event::SessionCleared,
            "AgentSwitched" => Event::AgentSwitched {
                from: "claude".into(),
                to: "codex".into(),
                reason: "user".into(),
            },
            "PromptCapabilities" => Event::PromptCapabilities {
                image: false,
                audio: false,
                embedded_context: false,
                load_session: None,
                steering: false,
            },
            "AuthStatusUpdated" => Event::AuthStatusUpdated {
                status: Some(AuthStatus {
                    kind: AuthStatusKind::ApiKey,
                    label: "API key".into(),
                    detail: None,
                    account: None,
                }),
            },
            "BackgroundAgentLaunched" => Event::BackgroundAgentLaunched {
                agent_id: "a-1".into(),
                tool_call_id: "t-1".into(),
                description: "d".into(),
                prompt: "p".into(),
                model: "m".into(),
                output_file: String::new(),
                workflow: None,
                started_at: now(),
            },
            "BackgroundAgentCompleted" => Event::BackgroundAgentCompleted {
                agent_id: "a-1".into(),
                status: BackgroundAgentStatus::Completed,
                tools: vec![],
                result: None,
                warning: None,
                ended_at: now(),
            },
            "BackgroundTaskStarted" => Event::BackgroundTaskStarted {
                task_id: "b-1".into(),
                tool_call_id: None,
                description: None,
                workflow: None,
                started_at: None,
            },
            "BackgroundTaskFinished" => Event::BackgroundTaskFinished {
                task_id: "b-1".into(),
                status: None,
                exit_code: None,
                ended_at: None,
            },
            "WorkflowRunStarted" => Event::WorkflowRunStarted {
                run_id: "w-1".into(),
                started_at: None,
            },
            "WorkflowRunFinished" => Event::WorkflowRunFinished {
                run_id: "w-1".into(),
            },
            "WorkflowRunProgress" => Event::WorkflowRunProgress {
                run_id: "w-1".into(),
                progress: WorkflowProgress {
                    label: None,
                    completed: Some(1),
                    total: Some(2),
                },
            },
            "SubagentUpdated" => Event::SubagentUpdated {
                subagent: SubagentRecord {
                    session_id: "child".into(),
                    parent_session_id: "parent".into(),
                    parent_tool_call_id: None,
                    title: None,
                    description: None,
                    state: Default::default(),
                    stop_reason: None,
                    error: None,
                    cancel_capable: false,
                    model: None,
                    background: false,
                    runs: 0,
                },
                at: now(),
            },
            "ApprovalRequested" => approval("a"),
            "ApprovalResolved" => approval_resolved("a"),
            "ElicitationRequested" => elicitation("e"),
            "ElicitationResolved" => elicitation_resolved("e"),
            "TurnStarted" => Event::TurnStarted {
                generation: 1,
                ordinal: 1,
            },
            other => panic!("no factory for pinned discriminant {other}"),
        }
    }

    #[test]
    fn every_pinned_discriminant_survives_retention() {
        for name in RETENTION_PINNED_EVENT_DISCRIMINANTS {
            let (_tmp, store) = open_store(3);
            let event = pinned_event(name);
            assert_eq!(event_kind(&serde_json::to_string(&event).unwrap()), *name);

            store.record("s-1", 1, &event).unwrap();
            record_from(&store, "s-1", 2, (2..=10).map(|_| Event::ThinkingStarted));
            let kept = seqs(&store.replay_from("s-1", 0));
            assert!(kept.contains(&1), "{name} was pruned: {kept:?}");
            assert!(!kept.contains(&2), "{name}: retention never ran: {kept:?}");
        }
    }

    #[test]
    fn legacy_rows_without_discriminant_keep_pinned_events_through_retention() {
        let (_tmp, store) = open_store(3);
        let table = store.schema.events_table().to_owned();
        let modes = serde_json::to_string(&pinned_event("ModesAvailable")).unwrap();
        let cleared = serde_json::to_string(&Event::SessionCleared).unwrap();
        let thinking = serde_json::to_string(&Event::ThinkingStarted).unwrap();
        {
            let conn = store.conn();
            let insert = |seq: i64, json: &str| {
                conn.execute(
                    &format!(
                        "INSERT INTO {table} (session_id, seq, event_json, created_at, discriminant)
                         VALUES ('s-1', ?1, ?2, 0, NULL)"
                    ),
                    rusqlite::params![seq, json],
                )
                .unwrap();
            };
            insert(1, &modes);
            insert(2, &cleared);
            for seq in 3..=10 {
                insert(seq, &thinking);
            }
        }
        store.record("s-1", 11, &Event::ThinkingStarted).unwrap();
        let kept = seqs(&store.replay_from("s-1", 0));
        assert!(kept.contains(&1), "ModesAvailable was pruned: {kept:?}");
        assert!(kept.contains(&2), "SessionCleared was pruned: {kept:?}");
        assert!(
            !kept.contains(&3),
            "non-pinned NULL rows survived: {kept:?}"
        );
    }

    #[test]
    fn a_provider_turn_lands_as_one_contiguous_block() {
        let store = EventStore::temporary_for_test(0).unwrap();
        store
            .record(
                "s",
                1,
                &Event::Stopped {
                    reason: "prompt_complete".into(),
                    initiator: None,
                },
            )
            .unwrap();
        let turn = |id: &str, text: &str| {
            vec![
                Event::AgentMessageChunk {
                    text: text.into(),
                    message_id: Some(id.into()),
                },
                Event::Stopped {
                    reason: "prompt_complete".into(),
                    initiator: None,
                },
            ]
        };
        assert!(matches!(
            store
                .append_provider_turn("s", "t1", store.highest_seq("s") + 1, &turn("t1", "a"))
                .unwrap(),
            TurnAppend::Appended {
                first_seq: 2,
                last_seq: 3,
                ..
            }
        ));
        assert_eq!(store.highest_seq("s"), 3);
        // A re-pushed turn writes nothing, so its seqs never move.
        assert_eq!(
            store
                .append_provider_turn("s", "t1", store.highest_seq("s") + 1, &turn("t1", "a"))
                .unwrap(),
            TurnAppend::Duplicate
        );
        assert_eq!(store.highest_seq("s"), 3);
        // A later turn continues after the one before it.
        assert!(matches!(
            store
                .append_provider_turn("s", "t2", store.highest_seq("s") + 1, &turn("t2", "b"))
                .unwrap(),
            TurnAppend::Appended {
                first_seq: 4,
                last_seq: 5,
                ..
            }
        ));
        assert_eq!(seqs(&store.replay_from("s", 0)), vec![1, 2, 3, 4, 5]);
        assert!(
            store
                .append_provider_turn("s", "t3", store.highest_seq("s") + 1, &[])
                .is_err(),
            "an empty turn is not a turn"
        );
    }

    fn provider_grouping_turn(id: &str) -> Vec<Event> {
        vec![
            user_prompt("go"),
            Event::AgentMessageChunk {
                text: "first".into(),
                message_id: Some(format!("{id}#1")),
            },
            Event::AgentMessageChunk {
                text: "second".into(),
                message_id: Some(format!("{id}#2")),
            },
            stopped("prompt_complete"),
        ]
    }

    fn grouping_at(
        store: &EventStore,
        id: &str,
        before: u64,
    ) -> crate::acp::transcript::TranscriptGrouping {
        let mut model = crate::acp::transcript::TranscriptModel::new();
        for (seq, event) in store.replay_from(id, 0) {
            if seq >= before {
                break;
            }
            model.observe_prior(seq, &event);
        }
        model.grouping()
    }

    #[test]
    fn provider_appends_keep_grouping_and_dedup_in_one_transaction() {
        for cap in [0, 100] {
            for mixed in [false, true] {
                let store = EventStore::temporary_for_test(cap).unwrap();
                let first = if mixed {
                    store.record("s", 1, &stopped("prompt_complete")).unwrap();
                    2
                } else {
                    1
                };
                let turn = provider_grouping_turn("t");
                store.append_provider_turn("s", "t", first, &turn).unwrap();
                let before_second = first + 2;
                let expected = (cap == 0).then(|| grouping_at(&store, "s", before_second));
                assert_eq!(
                    store.transcript_grouping_before("s", before_second),
                    expected
                );
                assert_eq!(
                    store
                        .append_provider_turn("s", "t", first + 4, &turn)
                        .unwrap(),
                    TurnAppend::Duplicate
                );
                assert_eq!(store.highest_seq("s"), first + 3);
                // A failed append must leave neither events, grouping nor the turn id.
                store.conn().execute_batch("CREATE TRIGGER reject_provider_id BEFORE INSERT ON acp_provider_turns BEGIN SELECT RAISE(ABORT, 'injected'); END").unwrap();
                assert!(store
                    .append_provider_turn("s", "next", first + 4, &provider_grouping_turn("next"))
                    .is_err());
                assert_eq!(store.highest_seq("s"), first + 3);
                store
                    .conn()
                    .execute_batch("DROP TRIGGER reject_provider_id")
                    .unwrap();
                assert!(matches!(
                    store
                        .append_provider_turn(
                            "s",
                            "next",
                            first + 4,
                            &provider_grouping_turn("next")
                        )
                        .unwrap(),
                    TurnAppend::Appended { .. }
                ));
            }
        }
    }

    #[test]
    fn legacy_provider_grouping_is_invalidated_once_without_losing_events_or_dedup() {
        for downgrade in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("events.db");
            let old_events = {
                let store = EventStore::open(&path, 0).unwrap();
                store.record("s", 1, &stopped("prompt_complete")).unwrap();
                store
                    .append_provider_turn("s", "t", 2, &provider_grouping_turn("t"))
                    .unwrap();
                store
                    .record("ordinary", 1, &user_prompt("unrelated"))
                    .unwrap();
                let conn = store.conn();
                conn.execute_batch("UPDATE acp_events SET transcript_grouping = NULL WHERE session_id = 's' AND seq >= 2").unwrap();
                if downgrade {
                    // A legacy writer only knows the original two columns.
                    conn.execute_batch("DELETE FROM acp_provider_turns WHERE session_id = 's'; INSERT INTO acp_provider_turns(session_id, turn_id) VALUES ('s', 't')").unwrap();
                } else {
                    conn.execute_batch("DROP INDEX idx_acp_provider_turns_pending_grouping; ALTER TABLE acp_provider_turns DROP COLUMN grouping_accounted").unwrap();
                }
                drop(conn);
                store.replay_from("s", 0)
            };
            let store = EventStore::open(&path, 0).unwrap();
            assert!(store.transcript_grouping_before("s", 4).is_none());
            assert!(store.transcript_grouping_before("ordinary", 2).is_some());
            // Compare the old rows themselves, not just the highest seq.
            assert_eq!(
                serde_json::to_value(store.replay_from("s", 0)).unwrap(),
                serde_json::to_value(old_events).unwrap()
            );
            assert_eq!(
                store
                    .append_provider_turn("s", "t", 6, &provider_grouping_turn("t"))
                    .unwrap(),
                TurnAppend::Duplicate
            );
            store
                .append_provider_turn("s", "next", 6, &provider_grouping_turn("next"))
                .unwrap();
            let expected = grouping_at(&store, "s", 8);
            assert_eq!(
                store.transcript_grouping_before("s", 8),
                Some(expected.clone())
            );
            drop(store);
            let reopened = EventStore::open(&path, 0).unwrap();
            assert_eq!(reopened.transcript_grouping_before("s", 8), Some(expected));
            assert_eq!(reopened.highest_seq("s"), 9);
        }
    }

    #[test]
    fn a_re_pushed_turn_is_refused_after_retention_drops_its_rows() {
        // One kept row: recording the second turn prunes the first turn's block.
        let store = EventStore::temporary_for_test(1).unwrap();
        let turn = |id: &str| {
            vec![
                Event::AgentMessageChunk {
                    text: "carried".into(),
                    message_id: Some(id.into()),
                },
                Event::Stopped {
                    reason: "prompt_complete".into(),
                    initiator: None,
                },
            ]
        };
        store
            .append_provider_turn("s", "t1", store.highest_seq("s") + 1, &turn("t1"))
            .unwrap();
        store
            .append_provider_turn("s", "t2", store.highest_seq("s") + 1, &turn("t2"))
            .unwrap();
        assert_eq!(
            seqs(&store.replay_from("s", 0)),
            vec![4],
            "retention dropped the first turn's rows"
        );
        assert_eq!(
            store
                .append_provider_turn("s", "t1", store.highest_seq("s") + 1, &turn("t1"))
                .unwrap(),
            TurnAppend::Duplicate,
            "the identity outlives the rows it was recorded with"
        );
    }
}
