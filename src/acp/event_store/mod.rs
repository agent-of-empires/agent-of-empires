//! Disk-backed event log for structured view sessions.

// Management admission does not end work retained by the native runner. Keep
// this predicate identical across turn, responder, monitor and budget queries.
macro_rules! native_channel_loss_sql {
    ($json:literal) => {
        concat!(
            "(CASE WHEN discriminant = 'AcpConnectionUnavailable' THEN json_extract(",
            $json,
            ", '$.AcpConnectionUnavailable.source') IN ('sdk','control','native')",
            " AND json_type(",
            $json,
            ", '$.AcpConnectionUnavailable.native_subject.kind.AdmissionRefusal') IS NULL ELSE 0 END)"
        )
    };
}
mod account_limits;
mod attachments;
mod checkpoint;
pub mod control;
pub mod establishment;
use super::event_sender::EventMetadata;
#[cfg(test)]
use super::event_sender::EventScope;
pub use control::ControlKnowledge;
pub use establishment::{EstablishmentSeal, ReplayCommit};
#[cfg(test)]
mod corpus;
pub mod identity;
mod prune;
mod rate_limit;
pub mod read_stats;
mod replay;
mod search;
mod transcript_checkpoint;
pub mod transcript_grouping;
mod turns;
mod wakeups;
#[cfg(test)]
mod workflow_evidence_tests;
mod workflow_ledger;
#[cfg(test)]
mod workflow_migration_tests;
#[cfg(test)]
mod workflow_parity_tests;

pub use wakeups::rebuild_waits;

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension};
use tracing::{debug, trace, warn};

use super::state::Event;
use crate::events;

pub use account_limits::{AccountState, WindowLimit};
pub use attachments::AttachmentBlob;
pub use checkpoint::{CheckpointHead, CheckpointWrite, StoredCheckpoint};
pub use prune::{store_bytes, PrunePlan};
pub(crate) use rate_limit::LEGACY_QUOTA_RESTART_STOP;
pub use rate_limit::{RateLimitPark, ResetProvenance, LEGACY_REPLAY_SKIPPED_NOTICE};
pub use replay::last_replay_gap_end;
pub(super) use replay::ControlReplay;
pub use replay::{cursor_evicted, cursor_outside_retained, ReplayPage, ReplaySnapshot};
pub use search::ContentHit;
pub use transcript_checkpoint::TRANSCRIPT_RUNGS_KEPT;
pub use turns::{
    CompletedTurn, TerminalRepairLimit, TerminalRepairProbe, UnresolvedBackgroundAgentLaunch,
};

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
/// halves, and [`prune_completed_pairs`] drops a pair once it ends, unless Recent
/// still lists its run.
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
    "AcpConnectionUnavailable",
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
    "MonitorTaskStarted",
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

// Keep a few automatic checkpoints' worth of WAL space for reuse after a reset.
const WAL_REUSE_BYTES: i64 = 16 * 1024 * 1024;

/// SQLite-backed structured view event log.
pub struct EventStore {
    conn: Mutex<Connection>,
    /// Independent file-backed reader; private databases share `conn`.
    read_conn: Option<Mutex<Connection>>,
    readers: Mutex<Vec<Connection>>,
    db_path: std::path::PathBuf,
    source_identity: Option<crate::migrations::v096_acp_checkpoint_archive::SourceIdentity>,
    schema: events::Schema,
    max_events_per_session: usize,
    /// Bumped after every committed write a projection of the log can see.
    revision: AtomicU64,
    control_cache: Arc<super::control_cache::ControlStateCache>,
    /// Event rows the replay pages have read.
    #[cfg(any(test, debug_assertions))]
    rows_read: AtomicU64,
    /// Most event rows one replay read returned.
    #[cfg(any(test, debug_assertions))]
    largest_read: AtomicU64,
    #[cfg(any(test, debug_assertions))]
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

/// Create the provider turn table if this database predates it.
fn ensure_provider_turns(conn: &Connection) -> Result<()> {
    conn.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS {PROVIDER_TURN_TABLE} (
            session_id TEXT NOT NULL,
            turn_id TEXT NOT NULL,
            PRIMARY KEY (session_id, turn_id)
        ) WITHOUT ROWID"
    ))
    .context("create provider turn table")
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

#[derive(Debug, Clone)]
pub struct StoredEvent {
    pub seq: u64,
    pub event: std::sync::Arc<Event>,
    pub metadata: EventMetadata,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordDisposition {
    Inserted,
    Existing { seq: u64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventTableShape {
    Absent,
    Legacy { discriminant: bool },
    Scoped,
}

fn open_reader(
    db_path: &Path,
    source: Option<&crate::migrations::v096_acp_checkpoint_archive::SourceIdentity>,
) -> Result<Connection> {
    use rusqlite::OpenFlags;
    let (path, flags) = match source {
        Some(source) => (source.path(), OpenFlags::SQLITE_OPEN_NOFOLLOW),
        None => (db_path, OpenFlags::SQLITE_OPEN_URI),
    };
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | flags)
        .with_context(|| format!("open read-only handle at {}", db_path.display()))?;
    if let Some(source) = source {
        source.recheck(&conn)?;
    }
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
    pub fn event_table_shape(conn: &Connection) -> Result<EventTableShape> {
        let kind: Option<String> = conn
            .query_row(
                "SELECT type FROM sqlite_schema WHERE name = 'acp_events'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        let Some(kind) = kind else {
            return Ok(EventTableShape::Absent);
        };
        anyhow::ensure!(kind == "table", "acp_events is not a table");
        let mut statement = conn.prepare("PRAGMA table_info(acp_events)")?;
        let columns = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, bool>(3)?,
                    row.get::<_, i64>(5)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (name, kind, key) in [
            ("session_id", "TEXT", 1),
            ("seq", "INTEGER", 2),
            ("event_json", "TEXT", 0),
            ("created_at", "INTEGER", 0),
        ] {
            anyhow::ensure!(
                columns.iter().any(|column| column.0 == name
                    && column.1.eq_ignore_ascii_case(kind)
                    && column.2
                    && column.3 == key),
                "incompatible acp_events column {name}"
            );
        }
        let discriminant = columns.iter().find(|column| column.0 == "discriminant");
        anyhow::ensure!(
            discriminant.is_none_or(|column| column.1.eq_ignore_ascii_case("TEXT")),
            "incompatible ACP discriminant"
        );
        let scope = columns.iter().find(|column| column.0 == "scope");
        let qualification = columns
            .iter()
            .find(|column| column.0 == "qualification_json");
        match (scope, qualification) {
            (None, None) => Ok(EventTableShape::Legacy {
                discriminant: discriminant.is_some(),
            }),
            (Some(scope), Some(qualification)) => {
                anyhow::ensure!(
                    discriminant.is_some()
                        && scope.1.eq_ignore_ascii_case("INTEGER")
                        && scope.2
                        && qualification.1.eq_ignore_ascii_case("TEXT"),
                    "incompatible scoped ACP schema"
                );
                Ok(EventTableShape::Scoped)
            }
            _ => anyhow::bail!("incomplete ACP scope migration"),
        }
    }

    pub fn create_scoped_event_table(conn: &Connection) -> Result<()> {
        conn.execute_batch(
            "CREATE TABLE acp_events (
                session_id TEXT NOT NULL,
                seq INTEGER NOT NULL,
                event_json TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                discriminant TEXT,
                scope INTEGER NOT NULL DEFAULT 0 CHECK(scope IN (0,1,2,3)),
                qualification_json TEXT,
                CHECK(scope IN (0,1) OR qualification_json IS NOT NULL),
                PRIMARY KEY(session_id, seq)
            );",
        )?;
        Ok(())
    }

    pub fn validate_scope_rows(conn: &Connection) -> Result<()> {
        let mut statement = conn.prepare(
            "SELECT session_id, seq, event_json, created_at, discriminant, scope, qualification_json
             FROM acp_events"
        )?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let _: String = row.get(0)?;
            let seq: i64 = row.get(1)?;
            anyhow::ensure!(seq >= 0, "negative ACP sequence");
            let json = row.get_ref(2)?.as_str()?;
            let _: i64 = row.get(3)?;
            let _: Option<String> = row.get(4)?;
            serde_json::from_str::<serde::de::IgnoredAny>(json)
                .with_context(|| format!("invalid ACP JSON at sequence {seq}"))?;
            let metadata = EventMetadata::decode_private(
                row.get(5)?,
                row.get::<_, Option<String>>(6)?.as_deref(),
            )
            .with_context(|| format!("invalid ACP qualification at sequence {seq}"))?;
            if metadata.availability_denial {
                metadata.validate_for_event(&serde_json::from_str::<Event>(json)?)?;
            }
        }
        Ok(())
    }

    pub fn validate_auxiliary_tables(conn: &Connection) -> Result<()> {
        for (table, expected) in [
            (
                "acp_attachments",
                &[
                    ("session_id", "TEXT", true, 1),
                    ("seq", "INTEGER", true, 0),
                    ("attachment_id", "TEXT", true, 2),
                    ("kind", "TEXT", true, 0),
                    ("mime_type", "TEXT", true, 0),
                    ("name", "TEXT", false, 0),
                    ("data", "BLOB", true, 0),
                    ("created_at", "INTEGER", true, 0),
                ][..],
            ),
            (
                "acp_pending_attachments",
                &[
                    ("session_id", "TEXT", true, 1),
                    ("ref_id", "TEXT", true, 0),
                    ("attachment_id", "TEXT", true, 2),
                    ("kind", "TEXT", true, 0),
                    ("mime_type", "TEXT", true, 0),
                    ("name", "TEXT", false, 0),
                    ("data", "BLOB", true, 0),
                    ("created_at", "INTEGER", true, 0),
                ][..],
            ),
            (
                "acp_rate_limit_budgets",
                &[
                    ("session_id", "TEXT", true, 1),
                    ("spent", "INTEGER", true, 0),
                    ("armed", "INTEGER", true, 0),
                ][..],
            ),
            (
                "acp_establishment_commit",
                &[
                    ("session_id", "TEXT", true, 1),
                    ("seal_json", "TEXT", true, 0),
                ][..],
            ),
        ] {
            let mut statement =
                conn.prepare("SELECT name, type, \"notnull\", pk FROM pragma_table_info(?1)")?;
            let mut rows = statement.query([table])?;
            let mut seen = 0u16;
            while let Some(row) = rows.next()? {
                let name = row.get_ref(0)?.as_str()?;
                if let Some((index, (_, kind, not_null, key))) = expected
                    .iter()
                    .enumerate()
                    .find(|(_, column)| column.0 == name)
                {
                    anyhow::ensure!(
                        row.get_ref(1)?.as_str()?.eq_ignore_ascii_case(kind)
                            && row.get::<_, bool>(2)? == *not_null
                            && row.get::<_, i64>(3)? == *key,
                        "incompatible {table} column {name}"
                    );
                    seen |= 1 << index;
                }
            }
            anyhow::ensure!(
                seen == (1 << expected.len()) - 1,
                "incomplete {table} schema"
            );
        }
        Ok(())
    }

    pub fn preserve_legacy_budgets(
        tx: &rusqlite::Transaction<'_>,
        schema: &events::Schema,
    ) -> Result<()> {
        rate_limit::preserve_legacy_budgets(tx, schema)
    }

    /// Install private workflow evidence from the original stored publications.
    pub(crate) fn migrate_workflow_ledger(tx: &rusqlite::Transaction<'_>) -> Result<()> {
        if workflow_ledger::schema_present(tx)? {
            return workflow_ledger::validate_schema(tx);
        }
        workflow_ledger::create_schema(tx)?;
        let mut query = tx.prepare(
            "SELECT session_id, seq, event_json, created_at, scope, qualification_json
             FROM acp_events WHERE scope IN (2, 3)
               AND discriminant IN ('WorkflowRunStarted', 'WorkflowRunFinished')
             ORDER BY session_id, seq",
        )?;
        let mut rows = query.query([])?;
        let schema = events::Schema::new("acp")?;
        let cutoff =
            crate::time::Timestamp::now().as_millis() - turns::BACKGROUND_AGENT_STALE_AFTER_MS;
        let retire = |id: &str| -> Result<()> {
            let stopped = match control::ControlCursor::load(tx, &schema, id)?
                .projection
                .stopped_through
            {
                ControlKnowledge::Known(seq) => Some(seq),
                ControlKnowledge::Indeterminate => None,
            };
            workflow_ledger::retire(tx, id, stopped, cutoff)
        };
        let mut session = None::<String>;
        while let Some(row) = rows.next()? {
            let id = row.get_ref(0)?.as_str()?;
            if session.as_deref() != Some(id) {
                if let Some(previous) = session.replace(id.to_owned()) {
                    retire(&previous)?;
                }
            }
            let seq = u64::try_from(row.get::<_, i64>(1)?)?;
            let event: Event = decode(row.get_ref(2)?.as_str()?)
                .with_context(|| format!("decode stored workflow publication at sequence {seq}"))?;
            let qualification = row.get::<_, Option<String>>(5)?;
            let metadata = EventMetadata::decode_private(row.get(4)?, qualification.as_deref())?;
            workflow_ledger::record(tx, id, seq, &event, &metadata, row.get(3)?)?;
        }
        if let Some(id) = session {
            retire(&id)?;
        }
        Ok(())
    }

    /// Open or create the database using its sole control-state cache.
    pub fn open(
        db_path: &Path,
        max_events_per_session: usize,
        control_cache: Arc<super::control_cache::ControlStateCache>,
    ) -> Result<Self> {
        Self::open_connected(
            db_path,
            max_events_per_session,
            control_cache,
            events::connect(db_path)?,
            None,
        )
    }

    /// Open the installation's store only after its archive migration committed.
    pub fn open_for_daemon(db_path: &Path, max_events_per_session: usize) -> Result<Self> {
        let (conn, source) =
            crate::migrations::v096_acp_checkpoint_archive::open_migrated(db_path)?;
        events::configure_writer(&conn)?;
        Self::open_connected(
            db_path,
            max_events_per_session,
            Default::default(),
            conn,
            Some(source),
        )
    }

    fn open_connected(
        db_path: &Path,
        max_events_per_session: usize,
        control_cache: Arc<super::control_cache::ControlStateCache>,
        mut conn: Connection,
        source_identity: Option<crate::migrations::v096_acp_checkpoint_archive::SourceIdentity>,
    ) -> Result<Self> {
        let schema = events::Schema::new("acp")?;
        let recovery = || {
            format!(
                "Unsupported ACP event database at {db_path:?}. Preserve this file and its \
                 SQLite sidecars. Restore a consistent AoE application backup with matching \
                 ACP history and session data before restarting. Do not delete the database \
                 or reset the schema version"
            )
        };
        match Self::event_table_shape(&conn).with_context(recovery)? {
            EventTableShape::Absent => {
                let tx = conn.transaction()?;
                Self::create_scoped_event_table(&tx)?;
                events::initialize_schema(&tx, &schema)?;
                tx.execute_batch(
                    "ALTER TABLE acp_rate_limit_budgets
                     ADD COLUMN known INTEGER NOT NULL DEFAULT 1 CHECK (known IN (0,1));",
                )?;
                Self::create_establishment_metadata(&tx)?;
                workflow_ledger::create_schema(&tx)?;
                tx.commit()?;
            }
            EventTableShape::Scoped => {
                Self::validate_auxiliary_tables(&conn)
                    .and_then(|()| Self::validate_prompt_commit_schema(&conn))
                    .and_then(|()| Self::validate_autonomous_commit_schema(&conn))
                    .and_then(|()| Self::validate_budget_knowledge(&conn))
                    .and_then(|()| workflow_ledger::validate_schema(&conn))
                    .with_context(recovery)?;
                events::initialize_schema(&conn, &schema)?;
            }
            EventTableShape::Legacy { .. } => {
                return Err(anyhow::anyhow!("ACP event database predates scoped events"))
                    .with_context(recovery);
            }
        }
        conn.pragma_update(None, "journal_size_limit", WAL_REUSE_BYTES)
            .context("limit the recycled ACP WAL size")?;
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
        ensure_provider_turns(&conn)?;
        wakeups::ensure_waits(&conn).context("create waits table")?;
        let private_database: bool = conn.query_row(
            "SELECT file = '' FROM pragma_database_list WHERE name = 'main'",
            [],
            |row| row.get(0),
        )?;
        let read_conn = if private_database {
            None
        } else {
            Some(Mutex::new(open_reader(db_path, source_identity.as_ref())?))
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
            source_identity,
            schema,
            max_events_per_session,
            control_cache,
            revision: AtomicU64::new(0),
            #[cfg(any(test, debug_assertions))]
            rows_read: AtomicU64::new(0),
            #[cfg(any(test, debug_assertions))]
            largest_read: AtomicU64::new(0),
            #[cfg(any(test, debug_assertions))]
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

    pub fn control_cache(&self) -> &Arc<super::control_cache::ControlStateCache> {
        &self.control_cache
    }

    #[cfg(any(test, debug_assertions))]
    pub fn temporary_for_test(max_events_per_session: usize) -> Result<Self> {
        let directory = tempfile::tempdir()?;
        let mut store = Self::open(
            &directory.path().join("acp_events.db"),
            max_events_per_session,
            Default::default(),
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
    #[cfg(any(test, debug_assertions))]
    pub fn wait_rows_read_above(&self, above: u64, within: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now() + within;
        while self.rows_read() <= above {
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        true
    }

    #[cfg(any(test, debug_assertions))]
    pub fn largest_read(&self) -> u64 {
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

    #[cfg(any(test, debug_assertions))]
    pub fn test_conn(&self) -> MutexGuard<'_, Connection> {
        self.conn()
    }
    #[cfg(any(test, debug_assertions))]
    pub fn test_prune(&self, session_id: &str, cap: usize) {
        events::prune_retention(
            &self.conn(),
            &self.schema,
            session_id,
            cap,
            RETENTION_PINNED_EVENT_DISCRIMINANTS,
        );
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
        match idle.map_or_else(
            || open_reader(&self.db_path, self.source_identity.as_ref()),
            Ok,
        ) {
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
        self.control_cache.with_control(session_id, |cursor| {
            let mut conn = self.conn();
            let tx = conn.transaction()?;
            if provider_turn_present(&tx, session_id, turn_id)? {
                return Ok(TurnAppend::Duplicate);
            }
            let mut last_seq = Self::highest_seq_in_snapshot(&tx, session_id)?
                .max(allocated_first.saturating_sub(1));
            let first_seq = last_seq + 1;
            for event in events {
                last_seq += 1;
                let json = serde_json::to_string(event)?;
                events::insert_event(&tx, &self.schema, session_id, last_seq, &json, now_ms)?;
            }
            // With the turn's rows, so the identity cannot be recorded for a block that rolled back.
            tx.execute(
                &format!("INSERT INTO {PROVIDER_TURN_TABLE} (session_id, turn_id) VALUES (?1, ?2)"),
                rusqlite::params![session_id, turn_id],
            )?;
            tx.commit()?;
            *cursor = None;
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
        })
    }
    /// Public serde omits the subject; only the private journal adds it back.
    fn encode_event(event: &Event) -> Result<String> {
        let Some(subject) = event.native_subject() else {
            return Ok(serde_json::to_string(event)?);
        };
        let mut json = serde_json::to_vec(event)?;
        // These are externally tagged struct variants: {"Variant":{...}}.
        anyhow::ensure!(
            json.ends_with(b"}}"),
            "native subject requires a structured event payload"
        );
        json.truncate(json.len() - 2);
        json.extend_from_slice(b",\"native_subject\":");
        serde_json::to_writer(&mut json, &subject)?;
        json.extend_from_slice(b"}}");
        String::from_utf8(json).context("event serializer produced invalid UTF-8")
    }

    fn insert_scoped_event(
        tx: &rusqlite::Transaction<'_>,
        session_id: &str,
        seq: u64,
        json: &str,
        created_at: i64,
        metadata: &EventMetadata,
    ) -> Result<usize> {
        let qualification = metadata.encode_private()?;
        let seq = i64::try_from(seq).context("ACP sequence exceeds SQLite range")?;
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO acp_events
                (session_id, seq, event_json, created_at, discriminant, scope, qualification_json)
             VALUES (?1,?2,?3,?4,?5,?6,?7)",
            rusqlite::params![
                session_id,
                seq,
                json,
                created_at,
                event_kind(json),
                metadata.scope as i64,
                qualification
            ],
        )?;
        if inserted == 0 {
            let identical: Option<bool> = tx
                .query_row(
                    "SELECT event_json = ?3 AND scope = ?4 AND qualification_json IS ?5
                 FROM acp_events WHERE session_id = ?1 AND seq = ?2",
                    rusqlite::params![session_id, seq, json, metadata.scope as i64, qualification],
                    |row| row.get(0),
                )
                .optional()?;
            anyhow::ensure!(
                identical == Some(true),
                "conflicting ACP journal append at {session_id}@{seq}"
            );
        }
        Ok(inserted)
    }

    /// Append or accept an identical row; reject a conflicting sequence.
    pub fn record(
        &self,
        session_id: &str,
        seq: u64,
        event: &Event,
        metadata: &EventMetadata,
    ) -> Result<RecordDisposition> {
        self.record_stamped(session_id, seq, event, metadata)
            .map(|(disposition, _)| disposition)
    }
    pub fn record_stamped(
        &self,
        session_id: &str,
        seq: u64,
        event: &Event,
        metadata: &EventMetadata,
    ) -> Result<(RecordDisposition, crate::time::Timestamp)> {
        let json = Self::encode_event(event)
            .with_context(|| format!("serialise event for {session_id}@{seq}"))?;
        self.record_json(
            session_id,
            seq,
            event,
            metadata,
            crate::time::Timestamp::now().as_millis(),
            json,
        )
    }

    /// Append a `RateLimit` whose reset was copied from an earlier event, stamped with when that
    /// reset was originally reported and the window it was reported for. Only an inherited reset
    /// carries the stamp; any other `RateLimit` is observed when it is recorded.
    pub fn record_inherited_rate_limit(
        &self,
        session_id: &str,
        seq: u64,
        event: &Event,
        metadata: &EventMetadata,
        observed_at_ms: i64,
        source_window: &str,
    ) -> Result<RecordDisposition> {
        self.record_rate_limit(
            session_id,
            seq,
            event,
            metadata,
            Some((observed_at_ms, source_window)),
            None,
        )
        .map(|(disposition, _)| disposition)
    }
    /// Append a `RateLimit`, stamped with the account the launch that hit it ran on, and with
    /// `inherited` (see [`Self::record_inherited_rate_limit`]) when its reset was copied.
    /// Returns the time it stored for the event.
    pub fn record_rate_limit(
        &self,
        session_id: &str,
        seq: u64,
        event: &Event,
        metadata: &EventMetadata,
        inherited: Option<(i64, &str)>,
        account: Option<&str>,
    ) -> Result<(RecordDisposition, crate::time::Timestamp)> {
        let json = rate_limit_json(session_id, seq, event, inherited, account)?;
        self.record_json(
            session_id,
            seq,
            event,
            metadata,
            crate::time::Timestamp::now().as_millis(),
            json,
        )
    }
    /// Record qualified projection test data at an explicit observation time.
    #[cfg(any(test, debug_assertions))]
    pub fn record_quota_calendar_at(
        &self,
        session_id: &str,
        seq: u64,
        event: &Event,
        metadata: &EventMetadata,
        created_at_ms: i64,
        inherited: Option<(i64, &str)>,
    ) -> Result<RecordDisposition> {
        let json = match inherited {
            Some((observed_at_ms, source_window)) => rate_limit_json(
                session_id,
                seq,
                event,
                Some((observed_at_ms, source_window)),
                None,
            )?,
            None => Self::encode_event(event)?,
        };
        self.record_json(session_id, seq, event, metadata, created_at_ms, json)
            .map(|(disposition, _)| disposition)
    }

    fn record_json(
        &self,
        session_id: &str,
        seq: u64,
        event: &Event,
        metadata: &EventMetadata,
        now_ms: i64,
        json: String,
    ) -> Result<(RecordDisposition, crate::time::Timestamp)> {
        metadata.validate_for_event(event)?;
        anyhow::ensure!(
            metadata.clear_after_seq.is_none_or(|cut| cut < seq),
            "conversation display cut must precede its clear"
        );
        let recorded = self.append_controlled(session_id, seq, event, metadata, now_ms, |tx| {
            if let Some(recorded) =
                Self::record_autonomous_result(tx, session_id, seq, &json, now_ms, metadata)?
            {
                return Ok(recorded);
            }
            match Self::record_prompt_result(tx, session_id, seq, event, &json, now_ms, metadata)? {
                Some(recorded) => Ok(recorded),
                None => Ok(
                    match Self::insert_scoped_event(tx, session_id, seq, &json, now_ms, metadata)? {
                        0 => RecordDisposition::Existing { seq },
                        _ => RecordDisposition::Inserted,
                    },
                ),
            }
        })?;
        trace!(
            target: "acp.event_store",
            session = %session_id,
            seq,
            kind = event_kind(&json),
            bytes = json.len(),
            "recorded event"
        );
        Ok(recorded)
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
        let json = Self::encode_event(event)?;
        self.record_json(
            session_id,
            seq,
            event,
            &EventMetadata::history(),
            created_at_ms,
            json,
        )
        .map(|_| ())
    }

    /// Highest actual event or retained publication sequence; malformed facts refuse.
    pub fn highest_seq(&self, session_id: &str) -> Result<u64> {
        let conn = self.reader();
        let tx = conn.unchecked_transaction()?;
        let max = Self::highest_seq_in_snapshot(&tx, session_id)?;
        tx.commit()?;
        trace!(
            target: "acp.event_store",
            session = %session_id,
            highest_seq = max,
            "highest_seq query"
        );
        Ok(max)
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

    /// Publication counters retain sequence IDs after ordinary result rows are pruned.
    pub fn all_session_seqs(&self) -> Result<Vec<(String, u64)>> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        Self::validate_prompt_commit_schema(&tx)?;
        Self::validate_autonomous_commit_schema(&tx)?;
        let mut statement = tx.prepare(
            "SELECT session_id, MAX(seq) FROM (
                SELECT session_id, MAX(seq) AS seq FROM acp_events GROUP BY session_id
                UNION ALL
                SELECT session_id, MAX(
                    COALESCE(json_extract(prompt_commit_json, '$.diagnostic.seq'), 0),
                    COALESCE(json_extract(prompt_commit_json, '$.stopped'), 0))
                FROM acp_establishment_commit WHERE prompt_commit_json IS NOT NULL
                UNION ALL
                SELECT session_id, MAX(
                    COALESCE(json_extract(autonomous_commit_json, '$.started'), 0),
                    COALESCE(json_extract(autonomous_commit_json, '$.ended'), 0),
                    COALESCE(json_extract(autonomous_commit_json, '$.boundary.seq'), 0))
                FROM acp_establishment_commit WHERE autonomous_commit_json IS NOT NULL
             ) GROUP BY session_id",
        )?;
        let mut rows = statement.query([])?;
        let mut collected = Vec::new();
        while let Some(row) = rows.next()? {
            let seq = u64::try_from(row.get::<_, i64>(1)?)
                .context("negative ACP publication sequence")?;
            collected.push((row.get::<_, String>(0)?, seq));
        }
        drop(rows);
        drop(statement);
        tx.commit()?;
        debug!(
            target: "acp.event_store",
            sessions = collected.len(),
            "all_session_seqs hydration"
        );
        Ok(collected)
    }

    pub(super) fn highest_seq_in_snapshot(
        conn: &rusqlite::Connection,
        session_id: &str,
    ) -> Result<u64> {
        let seq: i64 = conn.query_row(
            "SELECT COALESCE(MAX(seq),0) FROM acp_events WHERE session_id=?1",
            rusqlite::params![session_id],
            |row| row.get(0),
        )?;
        let (retained, _) = Self::retained_publication_state(conn, session_id)?;
        Ok(u64::try_from(seq)?.max(retained))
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
        self.control_cache
            .with_control(session_id, |cursor| -> Result<()> {
                let mut conn = self.conn();
                let tx = conn.transaction()?;
                for table in [
                    self.schema.events_table(),
                    self.schema.attachments_table(),
                    self.schema.pending_attachments_table(),
                    self.schema.rate_limit_budgets_table(),
                    establishment::TABLE,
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
                workflow_ledger::purge(&tx, session_id)?;
                tx.commit()?;
                self.bump_revision();
                *cursor = None;
                Ok(())
            })?;
        self.control_cache.forget(session_id);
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
        if let Err(error) = self.delete_session_checked(session_id) {
            warn!(target: "acp.event_store", session = %session_id,
                "could not delete session events and private commit metadata: {error}");
        }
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
) -> rusqlite::Result<usize> {
    let sql = format!(
        "DELETE FROM {t} WHERE session_id = ?1
           AND discriminant = 'TurnStarted'
           AND seq <= ?2
           AND seq < (SELECT MAX(seq) FROM {t} WHERE session_id = ?1
             AND discriminant = 'TurnStarted')",
        t = schema.events_table()
    );
    conn.execute(&sql, rusqlite::params![session_id, cutoff])
}

/// The rows the fold needs to rebuild the finished runs it still lists in Recent,
/// and the full run state used to check the candidate pruned log.
fn recent_run_rows(
    conn: &Connection,
    schema: &events::Schema,
    session_id: &str,
) -> Result<(Vec<i64>, Vec<super::state::LifecycleRunRecord>)> {
    let events = schema.events_table();
    // The clears are folded too: they drop open runs a late finish must not revive.
    let rows: Vec<(i64, String, i64, Option<String>)> = conn
        .prepare(&format!(
            "SELECT seq,event_json,scope,qualification_json FROM {events}
             WHERE session_id = ?1 AND discriminant IN ('WorkflowRunStarted',
                 'WorkflowRunProgress', 'WorkflowRunFinished',
                 'SessionCleared', 'SessionContextReset')
             ORDER BY seq"
        ))?
        .query_map([session_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut state = super::state::AcpState::default();
    let mut rows_of = std::collections::HashMap::<String, Vec<i64>>::new();
    for (seq, json, scope, qualification) in rows {
        let metadata = EventMetadata::decode_private(scope, qualification.as_deref())?;
        let event = decode(&json).with_context(|| format!("decode run event {seq}"))?;
        let run_id = match &event {
            Event::WorkflowRunStarted { run_id, .. }
            | Event::WorkflowRunProgress { run_id, .. }
            | Event::WorkflowRunFinished { run_id, .. } => Some(run_id.as_str()),
            _ => None,
        };
        let record = |state: &super::state::AcpState| {
            let run = state
                .lifecycle_runs
                .iter()
                .find(|r| Some(r.run_id.as_str()) == run_id)?;
            Some((run.finished, run.owner, run.inferred, run.status))
        };
        let before = record(&state);
        state.apply_scoped_event(seq as u64, &event, &metadata)?;
        let Some(run_id) = run_id else { continue };
        let after = record(&state);
        let opened = match (before, after) {
            (Some((was_finished, was, ..)), Some((finished, owner, ..))) => {
                was != owner || (was_finished && !finished)
            }
            _ => before.is_none(),
        };
        let rows = rows_of.entry(run_id.to_owned()).or_default();
        if opened {
            rows.clear();
        }
        // Lease renewals and redundant finishes add nothing to the fold.
        let changed = match event {
            Event::WorkflowRunStarted { .. } => opened,
            Event::WorkflowRunFinished { .. } => before != after,
            _ => true,
        };
        if changed {
            rows.push(seq);
        }
    }
    let protected = state
        .lifecycle_runs
        .iter()
        .filter(|r| r.finished)
        .filter_map(|r| rows_of.remove(&r.run_id))
        .flatten()
        .collect();
    Ok((protected, state.lifecycle_runs))
}

/// Deletes paired lifecycle events that have ended and fell past the retention
/// cutoff, leaving open work, unanswered attention requests and the runs listed in
/// Recent pinned. Starts go first, so an end is never removed while its start
/// survives (that start would then read as open).
fn prune_completed_pairs(
    conn: &Connection,
    schema: &events::Schema,
    session_id: &str,
    cutoff: i64,
) -> Result<usize> {
    let events = schema.events_table();
    let (protected, runs_before) = recent_run_rows(conn, schema, session_id)?;
    let recent = serde_json::to_string(&protected)?;
    conn.execute_batch("SAVEPOINT prune_workflow_pairs")?;
    let pruned = (|| -> Result<Option<usize>> {
        // Pinned progress goes once its run ended, before that end can be deleted, or
        // once another worker's start replaced it.
        let delete_progress = format!(
            "DELETE FROM {events} AS progress
             WHERE progress.session_id = ?1 AND progress.seq <= ?2
               AND progress.seq NOT IN (SELECT value FROM json_each(?3))
               AND progress.discriminant = 'WorkflowRunProgress'
               AND (EXISTS (
                   SELECT 1 FROM {events} AS ended
                   WHERE ended.session_id = ?1 AND ended.discriminant = 'WorkflowRunFinished'
                     AND ended.seq > progress.seq
                     AND COALESCE(json_extract(ended.qualification_json, '$.native_origin.owner') =
                                  json_extract(progress.qualification_json, '$.native_origin.owner'), 1)
                     AND json_extract(ended.event_json, '$.WorkflowRunFinished.run_id') =
                         json_extract(progress.event_json, '$.WorkflowRunProgress.run_id'))
                 OR EXISTS (
                   SELECT 1 FROM {events} AS later
                   WHERE later.session_id = ?1 AND later.discriminant = 'WorkflowRunStarted'
                     AND later.seq > progress.seq
                     AND json_extract(later.qualification_json, '$.native_origin.owner')
                         IS NOT json_extract(progress.qualification_json, '$.native_origin.owner')
                     AND json_extract(later.event_json, '$.WorkflowRunStarted.run_id') =
                         json_extract(progress.event_json, '$.WorkflowRunProgress.run_id')))"
        );
        let mut deleted = conn
            .execute(
                &delete_progress,
                rusqlite::params![session_id, cutoff, recent],
            )
            .context("prune run progress")?;
        // Another worker's start under the same run id supersedes this one, which would
        // otherwise read as open once that worker's pair is pruned.
        let delete_superseded = format!(
            "DELETE FROM {events} AS started
             WHERE started.session_id = ?1 AND started.seq <= ?2
               AND started.seq NOT IN (SELECT value FROM json_each(?3))
               AND started.discriminant = 'WorkflowRunStarted'
               AND EXISTS (
                   SELECT 1 FROM {events} AS later
                   WHERE later.session_id = ?1 AND later.discriminant = 'WorkflowRunStarted'
                     AND later.seq > started.seq
                     AND json_extract(later.qualification_json, '$.native_origin.owner')
                         IS NOT json_extract(started.qualification_json, '$.native_origin.owner')
                     AND json_extract(later.event_json, '$.WorkflowRunStarted.run_id') =
                         json_extract(started.event_json, '$.WorkflowRunStarted.run_id'))"
        );
        deleted += conn
            .execute(
                &delete_superseded,
                rusqlite::params![session_id, cutoff, recent],
            )
            .context("prune superseded runs")?;
        let delete_started = format!(
            "DELETE FROM {events} AS started
             WHERE started.session_id = ?1 AND started.seq <= ?2
               AND started.discriminant = 'WorkflowRunStarted'
               AND started.seq NOT IN (SELECT value FROM json_each(?3))
               AND EXISTS (
                   SELECT 1 FROM {events} AS ended
                   WHERE ended.session_id = ?1 AND ended.discriminant = 'WorkflowRunFinished'
                     AND ended.seq > started.seq
                     AND json_extract(ended.qualification_json, '$.resource_ref')
                         IS json_extract(started.qualification_json, '$.resource_ref')
                     AND COALESCE(json_extract(ended.qualification_json, '$.native_origin.owner') =
                                  json_extract(started.qualification_json, '$.native_origin.owner'), 1)
                     AND json_extract(ended.event_json, '$.WorkflowRunFinished.run_id') =
                         json_extract(started.event_json, '$.WorkflowRunStarted.run_id'))"
        );
        let delete_ended = format!(
            "DELETE FROM {events} WHERE session_id = ?1 AND seq <= ?2
               AND seq NOT IN (SELECT value FROM json_each(?3))
               AND discriminant = 'WorkflowRunFinished'"
        );
        for sql in [delete_started, delete_ended] {
            deleted += conn.execute(&sql, rusqlite::params![session_id, cutoff, recent])?;
        }
        let (_, runs_after) = recent_run_rows(conn, schema, session_id)?;
        if runs_after != runs_before {
            debug!(
                target: "acp.event_store",
                "kept the paired log of {session_id} unpruned: the pruned log would not replay to the live run state"
            );
            return Ok(None);
        }
        conn.execute_batch("RELEASE prune_workflow_pairs")
            .context("release paired pruning savepoint")?;
        Ok(Some(deleted))
    })();
    let cleanup = if matches!(pruned, Ok(Some(_))) {
        Ok(())
    } else {
        let rollback = conn
            .execute_batch("ROLLBACK TO prune_workflow_pairs")
            .context("roll back paired pruning");
        // Release even if the candidate fold or rollback failed. The caller may
        // own a transaction, so failures must not leave our savepoint behind.
        let release = conn
            .execute_batch("RELEASE prune_workflow_pairs")
            .context("release paired pruning savepoint");
        rollback.and(release)
    };
    let mut deleted = match pruned {
        Ok(deleted) => {
            cleanup?;
            deleted.unwrap_or(0)
        }
        Err(error) => {
            return Err(match cleanup {
                Ok(()) => error,
                Err(cleanup) => error.context(format!("clean up paired pruning: {cleanup:#}")),
            });
        }
    };
    for (start, start_id, end, end_id) in PAIRED_RETENTION_EVENTS {
        if *start == "WorkflowRunStarted" {
            continue;
        }
        // An end closes only the starts before it, within the same resource.
        let pair = format!(
            "started.session_id = ended.session_id AND started.seq < ended.seq
             AND json_extract(ended.qualification_json, '$.resource_ref')
                 IS json_extract(started.qualification_json, '$.resource_ref')
             AND json_extract(ended.event_json, '$.{end_id}') =
                 json_extract(started.event_json, '$.{start_id}')"
        );
        let delete_started = format!(
            "DELETE FROM {events} AS started
             WHERE started.session_id = ?1 AND started.seq <= ?2
               AND started.discriminant = '{start}' AND EXISTS (
                   SELECT 1 FROM {events} AS ended
                   WHERE ended.discriminant = '{end}' AND {pair})"
        );
        let delete_ended = format!(
            "DELETE FROM {events} AS ended
             WHERE ended.session_id = ?1 AND ended.seq <= ?2
               AND ended.discriminant = '{end}' AND NOT EXISTS (
                   SELECT 1 FROM {events} AS started
                   WHERE started.discriminant = '{start}' AND {pair})"
        );
        for sql in [delete_started, delete_ended] {
            deleted += conn.execute(&sql, rusqlite::params![session_id, cutoff])?;
        }
    }
    deleted += conn
        .execute(
            &format!(
                "DELETE FROM {events} AS started
                 WHERE started.session_id = ?1 AND started.seq <= ?2
                 AND started.discriminant = 'MonitorTaskStarted'
                   AND NOT EXISTS (
                       SELECT 1 FROM {waits} AS wait
                       WHERE wait.session_id = ?1
                         AND wait.owner =
                             json_extract(started.event_json, '$.MonitorTaskStarted.task_id'))",
                waits = wakeups::WAITS_TABLE
            ),
            rusqlite::params![session_id, cutoff],
        )
        .context("prune ended monitors")?;
    workflow_ledger::retire(
        conn,
        session_id,
        None,
        crate::time::Timestamp::now().as_millis() - turns::BACKGROUND_AGENT_STALE_AFTER_MS,
    )?;
    match prune_background_tasks(conn, schema, session_id, cutoff) {
        Ok(tasks) => deleted += tasks,
        Err(e) if e.is::<rusqlite::Error>() => return Err(e.context("prune background tasks")),
        // A log that doesn't decode or fold keeps its task rows.
        Err(e) => warn!(target: "acp.event_store", "prune background tasks {session_id}: {e:#}"),
    }
    Ok(deleted)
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
) -> Result<usize> {
    use super::state::{AcpState, BackgroundTaskStatus::Running};

    let events = schema.events_table();
    let task_events = "('BackgroundTaskStarted', 'BackgroundTaskFinished')";
    let rows: Vec<(i64, String, i64, Option<String>)> = conn
        .prepare(&format!(
            "SELECT seq,event_json,scope,qualification_json FROM {events}
             WHERE session_id = ?1 AND seq <= ?2 AND discriminant IN {task_events}
             ORDER BY seq"
        ))?
        .query_map(rusqlite::params![session_id, cutoff], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut decoded = Vec::with_capacity(rows.len());
    for (seq, json, scope, qualification) in rows {
        let metadata = EventMetadata::decode_private(scope, qualification.as_deref())?;
        let event = decode(&json).with_context(|| format!("decode task event {seq}"))?;
        decoded.push((seq, event, metadata));
    }
    let mut state = AcpState::default();
    let mut starts = std::collections::HashMap::new();
    let mut finishes = std::collections::HashMap::new();
    // Per evicted id: the rows of the finished records that made it overflow.
    let mut witnesses: Vec<(String, Vec<i64>)> = Vec::new();
    for &(seq, ref event, ref metadata) in &decoded {
        let mut finished_id = None;
        match &event {
            Event::BackgroundTaskStarted { task_id, .. } => {
                starts.insert(task_id.clone(), seq);
                finishes.remove(task_id);
            }
            Event::BackgroundTaskFinished { task_id, .. }
                if state.background_tasks.iter().any(|t| {
                    t.task_id == *task_id
                        && t.status == Running
                        && t.resource_ref == metadata.resource_ref
                }) =>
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
        state.apply_scoped_event(seq as u64, event, metadata)?;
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
    for (seq, event, metadata) in decoded {
        let id = match &event {
            Event::BackgroundTaskStarted { task_id, .. }
            | Event::BackgroundTaskFinished { task_id, .. } => task_id.as_str(),
            _ => continue,
        };
        if kept_seqs.contains(&seq) || full_ids.contains(id) {
            replayed.apply_scoped_event(seq as u64, &event, &metadata)?;
        }
    }
    if replayed.background_tasks != state.background_tasks
        || replayed.workflow_runs != state.workflow_runs
    {
        debug!(
            target: "acp.event_store",
            "kept the task log of {session_id} unpruned: the pruned log would not replay to the live state"
        );
        return Ok(0);
    }
    let deleted = conn.execute(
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
    Ok(deleted)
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

#[cfg(any(test, debug_assertions))]
pub mod test_support {
    use super::*;
    use tempfile::TempDir;

    #[derive(Clone, Copy, PartialEq, Eq)]
    pub enum RetainedReadStage {
        Snapshot,
        BeforeDecode,
        Through(u64),
    }

    pub struct RetainedReadGate {
        session: String,
        stage: RetainedReadStage,
        reached: std::sync::mpsc::Sender<()>,
        release: std::sync::mpsc::Receiver<()>,
    }

    pub fn gate_retained_read(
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
        pub fn pause_retained_read(&self, session: &str, stage: RetainedReadStage) {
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
                _ = gate.release.recv();
            }
        }
    }

    pub fn open_store(max: usize) -> (TempDir, EventStore) {
        let tmp = TempDir::new().unwrap();
        let store = EventStore::open(&tmp.path().join("acp.db"), max, Default::default()).unwrap();
        (tmp, store)
    }

    /// Record `events` at consecutive seqs starting from `first_seq`.
    pub fn record_from(
        store: &EventStore,
        session_id: &str,
        first_seq: u64,
        events: impl IntoIterator<Item = Event>,
    ) {
        for (i, event) in events.into_iter().enumerate() {
            store
                .record(
                    session_id,
                    first_seq + i as u64,
                    &event,
                    &crate::acp::event_sender::EventMetadata::history(),
                )
                .unwrap();
        }
    }

    // Stored projection data only; no runtime Native capability is constructed.
    pub fn record_projection(
        store: &EventStore,
        session_id: &str,
        first_seq: u64,
        events: impl IntoIterator<Item = Event>,
    ) {
        use crate::acp::event_sender::{EventMetadata, EventScope};
        use crate::acp::protocol::{
            AcpOperationMetadata, AcpOriginalRequestResult, AcpPromptObservation, AcpPromptWindowId,
        };
        let origin = crate::acp::state::NativeEventOrigin {
            context: serde_json::from_value(serde_json::to_value([31u8; 32]).unwrap()).unwrap(),
            generation: 1,
            attempt_id: serde_json::from_value(serde_json::json!(uuid::Uuid::new_v4())).unwrap(),
            producer: uuid::Uuid::new_v4(),
            owner: None,
        };
        let mut correlation = crate::acp::establishment::NativeOperationCorrelation::new(None);
        let mut window_id = AcpPromptWindowId::new();
        for (offset, event) in events.into_iter().enumerate() {
            if matches!(event, Event::ThinkingStarted) {
                correlation = crate::acp::establishment::NativeOperationCorrelation::new(None);
                window_id = AcpPromptWindowId::new();
            }
            let failed = matches!(
                event,
                Event::RateLimit { .. } | Event::PromptRuntimeError { .. }
            );
            let metadata = match &event {
                Event::UserPromptSent { .. }
                | Event::UserDiffCommentsPrompt { .. }
                | Event::RateLimitAutoResumed { .. }
                | Event::SessionCleared
                | Event::AgentSwitched { .. }
                | Event::Stopped { .. } => EventMetadata::host(&event),
                Event::AgentStartupError { .. } => EventMetadata {
                    scope: EventScope::SessionCurrent,
                    native_origin: Some(origin),
                    ..EventMetadata::history()
                },
                Event::AcpSessionAssigned { .. } | Event::AcpConnectionUnavailable { .. } => {
                    EventMetadata::history()
                }
                _ => EventMetadata {
                    scope: EventScope::OperationCurrent,
                    native_origin: Some(origin),
                    operation: Some(AcpOperationMetadata {
                        correlation,
                        outcome: failed.then_some(AcpOriginalRequestResult::Failed),
                    }),
                    prompt_observation: Some(AcpPromptObservation::Written { window_id }),
                    ..EventMetadata::history()
                },
            };
            store
                .record(session_id, first_seq + offset as u64, &event, &metadata)
                .unwrap();
        }
    }

    pub fn seqs(events: &[StoredEvent]) -> Vec<u64> {
        events.iter().map(|event| event.seq).collect()
    }

    pub use crate::acp::state::test_support::{
        chunk as agent_chunk, prompt as user_prompt, stopped,
    };

    pub fn tool_call(id: &str) -> crate::acp::state::ToolCall {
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

    pub fn approval(nonce: &str) -> Event {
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

    pub fn approval_resolved(nonce: &str) -> Event {
        Event::ApprovalResolved {
            nonce: crate::acp::approvals::Nonce(nonce.into()),
            decision: crate::acp::approvals::ApprovalDecision::Allow,
        }
    }

    pub fn elicitation(nonce: &str) -> Event {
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

    pub fn elicitation_resolved(nonce: &str) -> Event {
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
    fn restored_legacy_database_requires_matching_application_backup() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("acp_events.db");
        let schema = events::Schema::new("acp")?;
        let conn = events::open(&path, &schema)?;
        let json = r#"{"UserPromptSent":{"text":"retained history"}}"#;
        events::insert_event(&conn, &schema, "retained", 1, json, 0)?;

        let error = EventStore::open(&path, 0, Default::default())
            .err()
            .context("legacy history was admitted without its authority")?;
        let message = error.to_string();
        assert!(message.contains("acp_events.db"), "{error:#}");
        assert!(
            message.contains("consistent AoE application backup"),
            "{error:#}"
        );
        let retained: String = conn.query_row(
            "SELECT event_json FROM acp_events WHERE session_id='retained' AND seq=1",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(retained, json);
        assert!(matches!(
            EventStore::event_table_shape(&conn)?,
            EventTableShape::Legacy { .. }
        ));
        Ok(())
    }

    #[test]
    fn non_substantive_events_are_pinned_except_prompt_handoff_failures() {
        for name in NON_SUBSTANTIVE_EVENT_DISCRIMINANTS {
            assert_eq!(
                RETENTION_PINNED_EVENT_DISCRIMINANTS.contains(name),
                *name != "PromptHandoffFailed",
                "{name}"
            );
        }
        assert!(NON_SUBSTANTIVE_EVENT_DISCRIMINANTS.contains(&"PromptHandoffFailed"));
    }

    #[test]
    fn wal_releases_space_after_recycling() {
        use crate::acp::state::test_support::chunk;

        let (dir, store) = open_store(0);
        let wal = dir.path().join("acp.db-wal");
        let wal_size = || wal.metadata().unwrap().len();
        let limit = WAL_REUSE_BYTES as usize;
        let metadata = EventMetadata::history();
        store
            .record("s-1", 1, &chunk(&"x".repeat(limit)), &metadata)
            .unwrap();
        assert!(wal_size() > limit as u64);

        store.record("s-1", 2, &chunk("next"), &metadata).unwrap();
        assert!(wal_size() <= limit as u64);
        assert_eq!(seqs(&store.replay_from("s-1", 0).unwrap()), [1, 2]);
    }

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

    #[test]
    fn record_is_idempotent_and_persisted_shapes_stay_readable() {
        let (tmp, store) = open_store(1000);
        store
            .record(
                "s-1",
                1,
                &user_prompt("hi"),
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
        store
            .record("s-1", 1, &user_prompt("hi"), &EventMetadata::history())
            .unwrap();
        assert!(store
            .record("s-1", 1, &Event::ThinkingStarted, &EventMetadata::history())
            .is_err());
        let mut legacy = EventMetadata::history();
        legacy.scope = EventScope::LegacyUnqualified;
        assert!(store.record("s-1", 1, &user_prompt("hi"), &legacy).is_err());
        let mut qualified = EventMetadata::history();
        qualified.operation = Some(crate::acp::protocol::AcpOperationMetadata {
            correlation: crate::acp::establishment::NativeOperationCorrelation::new(None),
            outcome: None,
        });
        assert!(store
            .record("s-1", 1, &user_prompt("hi"), &qualified)
            .is_err());
        store
            .record(
                "s-1",
                2,
                &agent_chunk("hi back"),
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
        store
            .record(
                "s-2",
                1,
                &Event::ThinkingStarted,
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
        drop(store);

        let store = EventStore::open(&tmp.path().join("acp.db"), 1000, Default::default()).unwrap();
        let replay = store.replay_from("s-1", 0).unwrap();
        assert_eq!(seqs(&replay), [1, 2]);
        assert!(
            matches!(replay[0].event.as_ref(), Event::UserPromptSent { text, .. } if text == "hi"),
            "conflicting appends leave the original payload unchanged"
        );
        assert_eq!(replay[0].metadata, EventMetadata::history());
        let mut listed = store.all_session_seqs().unwrap();
        listed.sort();
        assert_eq!(listed, [("s-1".to_string(), 2), ("s-2".to_string(), 1)]);
        assert_eq!(store.lowest_seq("s-1"), Some(1));

        store.delete_session("s-1");
        assert_eq!(store.highest_seq("s-1").unwrap(), 0);
        assert_eq!(store.lowest_seq("s-1"), None);
        assert_eq!(
            store.highest_seq("s-2").unwrap(),
            1,
            "siblings are untouched"
        );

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

        store
            .record(
                "shapes",
                1,
                &prompt(Some("repoA")),
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
        match store.replay_from("shapes", 0).unwrap()[0].event.as_ref() {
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

    #[test]
    fn retention_keeps_starts_until_their_own_allocation_ends() {
        let a = uuid::Uuid::from_u128(1).to_string();
        let b = uuid::Uuid::from_u128(2).to_string();
        for (start_ref, end_ref, closed) in [
            (Some(a.as_str()), None, false),
            (Some(a.as_str()), Some(b.as_str()), false),
            (Some(a.as_str()), Some(a.as_str()), true),
            (None, None, true),
        ] {
            let (_tmp, store) = open_store(3);
            let conn = store.conn();
            let start = Event::BackgroundTaskStarted {
                task_id: "reused".into(),
                tool_call_id: None,
                description: Some("tracked work".into()),
                workflow: None,
                started_at: None,
            };
            let end = Event::BackgroundTaskFinished {
                task_id: "reused".into(),
                status: None,
                exit_code: None,
                ended_at: None,
            };
            for (seq, event, reference) in [(1, start, start_ref), (2, end, end_ref)] {
                let json = serde_json::to_string(&event).unwrap();
                let qualification = reference
                    .map(|reference| serde_json::json!({ "resource_ref": reference }).to_string());
                conn.execute(
                    "INSERT INTO acp_events
                     (session_id, seq, event_json, created_at, discriminant, scope, qualification_json)
                     VALUES ('s', ?1, ?2, 0, ?3, ?4, ?5)",
                    rusqlite::params![seq, json, event_kind(&json),
                        if reference.is_some() { 1 } else { 0 }, qualification],
                ).unwrap();
            }
            for index in 0..24 {
                let task_id = format!("newer-{index}");
                for (seq, event) in [
                    (
                        3 + index * 2,
                        Event::BackgroundTaskStarted {
                            task_id: task_id.clone(),
                            tool_call_id: None,
                            description: Some("newer completed work".into()),
                            workflow: None,
                            started_at: None,
                        },
                    ),
                    (
                        4 + index * 2,
                        Event::BackgroundTaskFinished {
                            task_id,
                            status: None,
                            exit_code: None,
                            ended_at: None,
                        },
                    ),
                ] {
                    let json = serde_json::to_string(&event).unwrap();
                    conn.execute(
                        "INSERT INTO acp_events
                         (session_id, seq, event_json, created_at, discriminant, scope, qualification_json)
                         VALUES ('s', ?1, ?2, 0, ?3, 0, NULL)",
                        rusqlite::params![seq, json, event_kind(&json)],
                    )
                    .unwrap();
                }
            }
            for seq in 51..=56 {
                conn.execute(
                    "INSERT INTO acp_events
                     (session_id, seq, event_json, created_at, discriminant, scope, qualification_json)
                     VALUES ('s', ?1, '\"ThinkingStarted\"', 0, 'ThinkingStarted', 1, NULL)",
                    [seq],
                ).unwrap();
            }
            prune_completed_pairs(
                &conn,
                &store.schema,
                "s",
                events::retention_cutoff(&conn, &store.schema, "s", 3).unwrap(),
            )
            .unwrap();
            let starts: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM acp_events WHERE session_id = 's'
                 AND discriminant = 'BackgroundTaskStarted'
                 AND json_extract(event_json, '$.BackgroundTaskStarted.task_id') = 'reused'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(starts, i64::from(!closed), "{start_ref:?} / {end_ref:?}");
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

        let kept = seqs(&store.replay_from("s-1", 0).unwrap());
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
                &EventMetadata::history(),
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
                .append_provider_turn(
                    "s",
                    "t1",
                    store.highest_seq("s").unwrap() + 1,
                    &turn("t1", "a")
                )
                .unwrap(),
            TurnAppend::Appended {
                first_seq: 2,
                last_seq: 3,
                ..
            }
        ));
        assert_eq!(store.highest_seq("s").unwrap(), 3);
        // A re-pushed turn writes nothing, so its seqs never move.
        assert_eq!(
            store
                .append_provider_turn(
                    "s",
                    "t1",
                    store.highest_seq("s").unwrap() + 1,
                    &turn("t1", "a")
                )
                .unwrap(),
            TurnAppend::Duplicate
        );
        assert_eq!(store.highest_seq("s").unwrap(), 3);
        // A later turn continues after the one before it.
        assert!(matches!(
            store
                .append_provider_turn(
                    "s",
                    "t2",
                    store.highest_seq("s").unwrap() + 1,
                    &turn("t2", "b")
                )
                .unwrap(),
            TurnAppend::Appended {
                first_seq: 4,
                last_seq: 5,
                ..
            }
        ));
        assert_eq!(
            seqs(&store.replay_from("s", 0).unwrap()),
            vec![1, 2, 3, 4, 5]
        );
        assert!(
            store
                .append_provider_turn("s", "t3", store.highest_seq("s").unwrap() + 1, &[])
                .is_err(),
            "an empty turn is not a turn"
        );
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
            .append_provider_turn("s", "t1", store.highest_seq("s").unwrap() + 1, &turn("t1"))
            .unwrap();
        store
            .append_provider_turn("s", "t2", store.highest_seq("s").unwrap() + 1, &turn("t2"))
            .unwrap();
        assert_eq!(
            seqs(&store.replay_from("s", 0).unwrap()),
            vec![4],
            "retention dropped the first turn's rows"
        );
        assert_eq!(
            store
                .append_provider_turn("s", "t1", store.highest_seq("s").unwrap() + 1, &turn("t1"))
                .unwrap(),
            TurnAppend::Duplicate,
            "the identity outlives the rows it was recorded with"
        );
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
                connection_ready: false,
                native_subject: None,
            },
            "AcpConnectionUnavailable" => Event::AcpConnectionUnavailable {
                source: crate::acp::state::AcpConnectionSource::Control,
                cause: crate::acp::state::AcpConnectionCause::ReadFailed,
                phase: crate::acp::state::AcpConnectionPhase::Established,
                native_subject: None,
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
                status: None,
                inferred: Some(false),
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
                    provenance: None,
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
            "MonitorTaskStarted" => Event::MonitorTaskStarted {
                tool_call_id: "tc".into(),
                task_id: "t".into(),
                timeout_ms: None,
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

            store
                .record("s-1", 1, &event, &EventMetadata::history())
                .unwrap();
            record_from(&store, "s-1", 2, (2..=10).map(|_| Event::ThinkingStarted));
            let kept = seqs(&store.replay_from("s-1", 0).unwrap());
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
        store
            .record(
                "s-1",
                11,
                &Event::ThinkingStarted,
                &EventMetadata::history(),
            )
            .unwrap();
        let kept = seqs(&store.replay_from("s-1", 0).unwrap());
        assert!(kept.contains(&1), "ModesAvailable was pruned: {kept:?}");
        assert!(kept.contains(&2), "SessionCleared was pruned: {kept:?}");
        assert!(
            !kept.contains(&3),
            "non-pinned NULL rows survived: {kept:?}"
        );
    }
}
