//! Protocol-agnostic durable event log over SQLite. Payloads are opaque JSON keyed by topic
//! and a caller-assigned `seq`. Tables are `<prefix>_events` and `<prefix>_attachments`; the
//! topic column is named `session_id` and the payload `event_json`, which consumers may rely on.

use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::types::Value;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension};
use tracing::{debug, warn};

#[derive(Debug, Clone)]
pub struct Schema {
    events_table: String,
    attachments_table: String,
    pending_attachments_table: String,
    rate_limit_budgets_table: String,
}

impl Schema {
    /// `[a-z_]+` only: SQLite cannot bind identifiers, so the prefix is interpolated.
    pub fn new(prefix: &str) -> Result<Self> {
        if prefix.is_empty() || !prefix.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') {
            anyhow::bail!("event log table prefix must be non-empty and match [a-z_]+");
        }
        Ok(Self {
            events_table: format!("{prefix}_events"),
            attachments_table: format!("{prefix}_attachments"),
            pending_attachments_table: format!("{prefix}_pending_attachments"),
            rate_limit_budgets_table: format!("{prefix}_rate_limit_budgets"),
        })
    }

    pub fn events_table(&self) -> &str {
        &self.events_table
    }

    pub fn attachments_table(&self) -> &str {
        &self.attachments_table
    }

    /// Keyed by an opaque `ref_id` and outside the retention prune, so blobs survive until
    /// their owning action fires.
    pub fn pending_attachments_table(&self) -> &str {
        &self.pending_attachments_table
    }

    /// Outside the retention prune so the redelivery cap survives every history cap.
    pub fn rate_limit_budgets_table(&self) -> &str {
        &self.rate_limit_budgets_table
    }
}

#[derive(Debug, Clone, Copy)]
pub enum SeqBound {
    After(u64),
    Before(u64),
    AfterThrough(u64, u64),
}

#[derive(Debug, Clone, Copy)]
pub enum Order {
    Asc,
    Desc,
}

/// Uses anonymous `?` placeholders, so callers bind positionally: topic or cutoff first,
/// then these patterns in order. Each name matches its struct form (`{"Name":..}`) and its
/// unit form (`"Name"`).
fn not_like_clauses(prefixes: &[&str]) -> (String, Vec<String>) {
    let fragment = prefixes
        .iter()
        .map(|_| "AND event_json NOT LIKE ? AND event_json NOT LIKE ?")
        .collect::<Vec<_>>()
        .join("\n               ");
    let patterns = prefixes
        .iter()
        .flat_map(|name| [format!("{{\"{name}\":%"), format!("\"{name}\"")])
        .collect();
    (fragment, patterns)
}

fn create_owner_only(path: &Path) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(path) {
        Ok(_) => Ok(()),
        // Reopening a database already open in this process would drop its SQLite locks.
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => create_dangling_target(path),
        Err(err) => Err(err),
    }
}

/// `create_new` also reports `AlreadyExists` for a symlink whose target is missing; create that
/// target owner-only so SQLite does not create it with the default mode.
fn create_dangling_target(path: &Path) -> std::io::Result<()> {
    match std::fs::metadata(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let link = std::fs::read_link(path)?;
            create_owner_only(&path.parent().unwrap_or(Path::new("")).join(link))
        }
        Err(err) => Err(err),
        Ok(_) => Ok(()),
    }
}

pub fn open(db_path: &Path, schema: &Schema) -> Result<Connection> {
    if let Some(parent) = db_path.parent() {
        if !parent.exists() {
            std::fs::create_dir_all(parent).with_context(|| {
                format!("create parent dir for event log at {}", parent.display())
            })?;
        }
    }
    // SQLite gives the -wal and -shm files the main file's mode, so create it owner-only first.
    // Private memory and temporary databases have no file to create.
    if !matches!(db_path.to_str(), Some("" | ":memory:")) {
        create_owner_only(db_path)
            .with_context(|| format!("create event log at {}", db_path.display()))?;
    }
    let conn = Connection::open(db_path)
        .with_context(|| format!("open event log at {}", db_path.display()))?;
    conn.pragma_update(None, "journal_mode", "WAL")
        .context("enable WAL mode")?;
    conn.pragma_update(None, "synchronous", "NORMAL")
        .context("set synchronous=NORMAL")?;
    let events = schema.events_table();
    let attachments = schema.attachments_table();
    let pending_attachments = schema.pending_attachments_table();
    let rate_limit_budgets = schema.rate_limit_budgets_table();
    conn.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS {events} (
            session_id   TEXT    NOT NULL,
            seq          INTEGER NOT NULL,
            event_json   TEXT    NOT NULL,
            created_at   INTEGER NOT NULL,
            discriminant TEXT,
            PRIMARY KEY (session_id, seq)
        );
        CREATE INDEX IF NOT EXISTS idx_{events}_session_seq
            ON {events}(session_id, seq);
        CREATE INDEX IF NOT EXISTS idx_{events}_session_created_at
            ON {events}(session_id, created_at);
        CREATE TABLE IF NOT EXISTS {attachments} (
            session_id    TEXT    NOT NULL,
            seq           INTEGER NOT NULL,
            attachment_id TEXT    NOT NULL,
            kind          TEXT    NOT NULL,
            mime_type     TEXT    NOT NULL,
            name          TEXT,
            data          BLOB    NOT NULL,
            created_at    INTEGER NOT NULL,
            PRIMARY KEY (session_id, attachment_id)
        );
        CREATE INDEX IF NOT EXISTS idx_{attachments}_session_seq
            ON {attachments}(session_id, seq);
        CREATE TABLE IF NOT EXISTS {pending_attachments} (
            session_id    TEXT    NOT NULL,
            ref_id        TEXT    NOT NULL,
            attachment_id TEXT    NOT NULL,
            kind          TEXT    NOT NULL,
            mime_type     TEXT    NOT NULL,
            name          TEXT,
            data          BLOB    NOT NULL,
            created_at    INTEGER NOT NULL,
            PRIMARY KEY (session_id, attachment_id)
        );
        CREATE INDEX IF NOT EXISTS idx_{pending_attachments}_session_ref
            ON {pending_attachments}(session_id, ref_id);
        CREATE INDEX IF NOT EXISTS idx_{pending_attachments}_created_at
            ON {pending_attachments}(created_at);
        CREATE TABLE IF NOT EXISTS {rate_limit_budgets} (
            session_id    TEXT    NOT NULL PRIMARY KEY,
            spent         INTEGER NOT NULL,
            armed         INTEGER NOT NULL
        );"
    ))
    .context("create event log schema")?;
    ensure_discriminant_column(&conn, events)?;
    Ok(conn)
}

fn ensure_discriminant_column(conn: &Connection, events: &str) -> Result<()> {
    let has_column: bool = conn
        .query_row(
            &format!(
                "SELECT COUNT(*) FROM pragma_table_info('{events}') WHERE name = 'discriminant'"
            ),
            [],
            |row| row.get::<_, i64>(0),
        )
        .map(|count| count > 0)
        .unwrap_or(false);
    if !has_column {
        conn.execute_batch(&format!(
            "BEGIN;
             ALTER TABLE {events} ADD COLUMN discriminant TEXT;
             UPDATE {events}
                SET discriminant = substr(
                    event_json,
                    instr(event_json, '\"') + 1,
                    instr(substr(event_json, instr(event_json, '\"') + 1), '\"') - 1
                )
              WHERE discriminant IS NULL AND instr(event_json, '\"') > 0;
             COMMIT;"
        ))
        .context("backfill discriminant column")?;
    }
    conn.execute_batch(&format!(
        "CREATE INDEX IF NOT EXISTS idx_{events}_session_discriminant_seq
            ON {events}(session_id, discriminant, seq);"
    ))
    .context("create discriminant index")?;
    Ok(())
}

/// The first quoted token, which is the variant name for both data and unit variants.
fn discriminant_of(json: &str) -> &str {
    let Some(open) = json.find('"') else {
        return "";
    };
    let rest = &json[open + 1..];
    match rest.find('"') {
        Some(close) => &rest[..close],
        None => "",
    }
}

pub fn latest_by_discriminant(
    conn: &Connection,
    schema: &Schema,
    topic: &str,
    discriminant: &str,
) -> Option<(u64, String)> {
    conn.query_row(
        &format!(
            "SELECT seq, event_json FROM {}
             WHERE session_id = ?1 AND discriminant = ?2
             ORDER BY seq DESC LIMIT 1",
            schema.events_table()
        ),
        params![topic, discriminant],
        |row| Ok((row.get::<_, i64>(0)? as u64, row.get::<_, String>(1)?)),
    )
    .optional()
    .ok()
    .flatten()
}

pub fn insert_event(
    conn: &Connection,
    schema: &Schema,
    topic: &str,
    seq: u64,
    json: &str,
    created_at: i64,
) -> Result<usize> {
    let sql = format!(
        "INSERT OR IGNORE INTO {} (session_id, seq, event_json, created_at, discriminant)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        schema.events_table()
    );
    conn.execute(
        &sql,
        params![topic, seq as i64, json, created_at, discriminant_of(json)],
    )
    .with_context(|| format!("insert {topic}@{seq}"))
}

pub fn count_since(
    conn: &Connection,
    schema: &Schema,
    topic: &str,
    min_created_at: i64,
) -> Result<u64> {
    let sql = format!(
        "SELECT COUNT(*) FROM {} WHERE session_id = ?1 AND created_at >= ?2",
        schema.events_table()
    );
    let count: i64 = conn
        .query_row(&sql, params![topic, min_created_at], |row| row.get(0))
        .with_context(|| format!("count events for {topic}"))?;
    Ok(count.max(0) as u64)
}

pub(crate) fn retention_cutoff(
    conn: &Connection,
    schema: &Schema,
    topic: &str,
    max_events: usize,
) -> Option<i64> {
    let events = schema.events_table();
    conn.query_row(
        &format!(
            "SELECT seq FROM {events}
             WHERE session_id = ?1
             ORDER BY seq DESC
             LIMIT 1 OFFSET ?2"
        ),
        params![topic, max_events as i64],
        |row| row.get(0),
    )
    .optional()
    .unwrap_or(None)
}

/// Returns how many events were pruned.
pub fn prune_retention(
    conn: &Connection,
    schema: &Schema,
    topic: &str,
    max_events: usize,
    pinned_prefixes: &[&str],
) -> usize {
    if max_events == 0 {
        return 0;
    }
    // Compute the cutoff once so the events and attachments deletes agree.
    let events = schema.events_table();
    let attachments = schema.attachments_table();
    let Some(cutoff) = retention_cutoff(conn, schema, topic, max_events) else {
        return 0;
    };
    let (clauses, patterns) = not_like_clauses(pinned_prefixes);
    // Deleting blobs whose events survive would leave replay pointing at missing data.
    let prune_sql = format!("DELETE FROM {events} WHERE session_id = ? AND seq <= ? {clauses}");
    let mut prune_params: Vec<Value> = vec![Value::Text(topic.to_owned()), Value::Integer(cutoff)];
    prune_params.extend(patterns.into_iter().map(Value::Text));
    let pruned = match conn.execute(&prune_sql, params_from_iter(prune_params)) {
        Ok(0) => return 0,
        Ok(pruned) => {
            debug!(
                target: "events",
                topic = %topic,
                pruned,
                cap = max_events,
                "pruned oldest events past retention cap"
            );
            pruned
        }
        Err(e) => {
            warn!(target: "events", "prune {topic}: {e}");
            return 0;
        }
    };
    // Tie the delete to event existence so a pinned event keeps its blobs.
    if let Err(e) = conn.execute(
        &format!(
            "DELETE FROM {attachments}
             WHERE session_id = ?1
               AND seq <= ?2
               AND seq NOT IN (SELECT seq FROM {events} WHERE session_id = ?1)"
        ),
        params![topic, cutoff],
    ) {
        warn!(target: "events", "prune attachments {topic}: {e}");
    }
    pruned
}

/// Whether no unpinned row at or below `seq` survives. Retention deletes every
/// unpinned row up to its cutoff, so a surviving one proves no prune passed `seq`.
pub fn pruned_past(
    conn: &Connection,
    schema: &Schema,
    topic: &str,
    seq: u64,
    pinned_prefixes: &[&str],
) -> bool {
    let (clauses, patterns) = not_like_clauses(pinned_prefixes);
    let sql = format!(
        "SELECT 1 FROM {} WHERE session_id = ? AND seq <= ? {clauses}
         ORDER BY seq DESC LIMIT 1",
        schema.events_table()
    );
    let mut values = vec![
        Value::Text(topic.to_owned()),
        Value::Integer(i64::try_from(seq).unwrap_or(i64::MAX)),
    ];
    values.extend(patterns.into_iter().map(Value::Text));
    match conn
        .query_row(&sql, params_from_iter(values), |_| Ok(()))
        .optional()
    {
        Ok(found) => found.is_none(),
        Err(e) => {
            warn!(target: "events", "check pruning of {topic}: {e}");
            true
        }
    }
}

/// `try_scan` that logs a failure and returns no rows.
pub fn scan(
    conn: &Connection,
    schema: &Schema,
    topic: &str,
    bound: SeqBound,
    order: Order,
    limit: Option<usize>,
) -> Vec<(u64, String)> {
    try_scan(conn, schema, topic, bound, order, limit).unwrap_or_else(|e| {
        warn!(target: "events", "scan for {topic}: {e}");
        Vec::new()
    })
}

/// A row-level error fails the page: a partial page would break the caller's cursor arithmetic.
pub fn try_scan(
    conn: &Connection,
    schema: &Schema,
    topic: &str,
    bound: SeqBound,
    order: Order,
    limit: Option<usize>,
) -> rusqlite::Result<Vec<(u64, String)>> {
    // Clamp before the cast so a `u64::MAX` cursor does not wrap negative.
    let (predicate, mut values) = match bound {
        SeqBound::After(v) => ("seq > ?", vec![v]),
        SeqBound::Before(v) if v > i64::MAX as u64 => ("seq <= ?", vec![v]),
        SeqBound::Before(v) => ("seq < ?", vec![v]),
        SeqBound::AfterThrough(after, through) => ("seq > ? AND seq <= ?", vec![after, through]),
    };
    let order_sql = match order {
        Order::Asc => "ASC",
        Order::Desc => "DESC",
    };
    let events = schema.events_table();
    let limit_sql = if limit.is_some() { " LIMIT ?" } else { "" };
    let sql = format!(
        "SELECT seq, event_json FROM {events}
         WHERE session_id = ? AND {predicate}
         ORDER BY seq {order_sql}{limit_sql}"
    );
    let mut stmt = conn.prepare(&sql)?;
    let map_row = |row: &rusqlite::Row| {
        let seq: i64 = row.get(0)?;
        let json: String = row.get(1)?;
        Ok((seq as u64, json))
    };
    if let Some(n) = limit {
        values.push(n as u64);
    }
    let args = std::iter::once(Value::Text(topic.to_string())).chain(
        values
            .into_iter()
            .map(|v| Value::Integer(i64::try_from(v).unwrap_or(i64::MAX))),
    );
    let rows = stmt.query_map(params_from_iter(args), map_row)?.collect();
    rows
}

pub fn highest_seq(conn: &Connection, schema: &Schema, topic: &str) -> u64 {
    try_highest_seq(conn, schema, topic).unwrap_or(0)
}

pub fn try_highest_seq(conn: &Connection, schema: &Schema, topic: &str) -> rusqlite::Result<u64> {
    let max: Option<i64> = conn.query_row(
        &format!(
            "SELECT MAX(seq) FROM {} WHERE session_id = ?1",
            schema.events_table()
        ),
        params![topic],
        |row| row.get(0),
    )?;
    Ok(max.map_or(0, |max| max as u64))
}

pub fn lowest_seq(conn: &Connection, schema: &Schema, topic: &str) -> Option<u64> {
    try_lowest_seq(conn, schema, topic).unwrap_or(None)
}

pub fn try_lowest_seq(
    conn: &Connection,
    schema: &Schema,
    topic: &str,
) -> rusqlite::Result<Option<u64>> {
    let min: Option<i64> = conn.query_row(
        &format!(
            "SELECT MIN(seq) FROM {} WHERE session_id = ?1",
            schema.events_table()
        ),
        params![topic],
        |row| row.get(0),
    )?;
    Ok(min.map(|m| m as u64))
}

/// Lowest seq a forward cursor can resume from without a gap. Retention keeps pinned rows,
/// so the first non-pinned row marks where the pruned history ends. Returns 1 when every
/// seq below it is still stored. When only pinned rows remain it is the lowest stored seq, or
/// one past the head if the seqs have a hole. Its queries read one snapshot only when the
/// caller holds a read transaction on `conn`.
pub fn replay_floor(
    conn: &Connection,
    schema: &Schema,
    topic: &str,
    pinned_prefixes: &[&str],
) -> rusqlite::Result<Option<u64>> {
    let events = schema.events_table();
    let (clauses, patterns) = not_like_clauses(pinned_prefixes);
    let mut bind: Vec<Value> = vec![Value::Text(topic.to_owned())];
    bind.extend(patterns.into_iter().map(Value::Text));
    let first_unpinned: Option<i64> = conn
        .query_row(
            &format!(
                "SELECT seq FROM {events} WHERE session_id = ? {clauses} ORDER BY seq LIMIT 1"
            ),
            params_from_iter(bind),
            |row| row.get(0),
        )
        .optional()?;
    let Some(first) = first_unpinned else {
        // Only pinned rows remain; a seq hole means retention pruned unpinned rows between them.
        let (count, lowest, highest): (i64, Option<i64>, Option<i64>) = conn.query_row(
            &format!("SELECT COUNT(*), MIN(seq), MAX(seq) FROM {events} WHERE session_id = ?1"),
            params![topic],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        return match lowest.zip(highest) {
            Some((lowest, highest)) if count != highest - lowest + 1 => {
                Ok(Some(highest as u64 + 1))
            }
            _ => try_lowest_seq(conn, schema, topic),
        };
    };
    // Only pinned rows can sit below `first`, so this count stays small.
    let below: i64 = conn.query_row(
        &format!("SELECT COUNT(*) FROM {events} WHERE session_id = ?1 AND seq < ?2"),
        params![topic, first],
        |row| row.get(0),
    )?;
    Ok(Some(if below == first - 1 { 1 } else { first as u64 }))
}

/// Walks the distinct topics with one index seek each, so the cost follows the
/// number of topics rather than the number of events.
pub fn all_topic_seqs(conn: &Connection, schema: &Schema) -> Vec<(String, u64)> {
    let sql = all_topic_seqs_sql(schema);
    let mut stmt = match conn.prepare(&sql) {
        Ok(s) => s,
        Err(e) => {
            warn!(target: "events", "prepare all_topic_seqs: {e}");
            return Vec::new();
        }
    };
    let rows = match stmt.query_map([], |row| {
        let id: String = row.get(0)?;
        let max: i64 = row.get(1)?;
        Ok((id, max as u64))
    }) {
        Ok(r) => r,
        Err(e) => {
            warn!(target: "events", "query all_topic_seqs: {e}");
            return Vec::new();
        }
    };
    rows.filter_map(|r| r.ok()).collect()
}

fn all_topic_seqs_sql(schema: &Schema) -> String {
    format!(
        "WITH RECURSIVE topics(id) AS (
             SELECT MIN(session_id) FROM {events}
             UNION ALL
             SELECT (SELECT MIN(session_id) FROM {events} WHERE session_id > topics.id)
             FROM topics WHERE topics.id IS NOT NULL
         )
         SELECT id, (SELECT MAX(seq) FROM {events} WHERE session_id = id)
         FROM topics WHERE id IS NOT NULL",
        events = schema.events_table()
    )
}

/// Latest `created_at` per topic, ignoring the `excluded` discriminants. One indexed
/// lookup per topic, so a long history is never scanned.
pub fn last_event_at_for_topics(
    conn: &Connection,
    schema: &Schema,
    topics: &[String],
    excluded: &[&str],
) -> HashMap<String, i64> {
    let mut out = HashMap::new();
    if topics.is_empty() {
        return out;
    }
    let placeholders = std::iter::repeat_n("?", excluded.len())
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!(
        "SELECT created_at FROM {events}
         WHERE session_id = ? AND discriminant NOT IN ({placeholders})
         ORDER BY created_at DESC
         LIMIT 1",
        events = schema.events_table(),
    );
    let mut stmt = match conn.prepare(&sql) {
        Ok(s) => s,
        Err(e) => {
            warn!(target: "events", "last_event_at_for_topics prepare: {e}");
            return out;
        }
    };
    for topic in topics {
        let bind = std::iter::once(topic.as_str()).chain(excluded.iter().copied());
        match stmt
            .query_row(params_from_iter(bind), |row| row.get::<_, i64>(0))
            .optional()
        {
            Ok(Some(created_at)) => {
                out.insert(topic.clone(), created_at);
            }
            Ok(None) => {}
            Err(e) => warn!(target: "events", "last_event_at_for_topics query: {e}"),
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
pub fn insert_attachment(
    conn: &Connection,
    schema: &Schema,
    topic: &str,
    seq: u64,
    attachment_id: &str,
    kind: &str,
    mime_type: &str,
    name: Option<&str>,
    data: &[u8],
    created_at: i64,
) -> bool {
    let sql = format!(
        "INSERT OR IGNORE INTO {}
            (session_id, seq, attachment_id, kind, mime_type, name, data, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        schema.attachments_table()
    );
    if let Err(e) = conn.execute(
        &sql,
        params![
            topic,
            seq as i64,
            attachment_id,
            kind,
            mime_type,
            name,
            data,
            created_at
        ],
    ) {
        warn!(
            target: "events",
            topic = %topic,
            attachment = %attachment_id,
            "insert attachment failed: {e}"
        );
        return false;
    }
    true
}

pub fn delete_attachments_for_seq(conn: &Connection, schema: &Schema, topic: &str, seq: u64) {
    if let Err(e) = conn.execute(
        &format!(
            "DELETE FROM {} WHERE session_id = ?1 AND seq = ?2",
            schema.attachments_table()
        ),
        params![topic, seq as i64],
    ) {
        warn!(
            target: "events",
            topic = %topic,
            seq,
            "rollback attachments failed: {e}"
        );
    }
}

pub fn load_attachment(
    conn: &Connection,
    schema: &Schema,
    topic: &str,
    attachment_id: &str,
) -> Option<(String, Vec<u8>)> {
    conn.query_row(
        &format!(
            "SELECT mime_type, data FROM {} WHERE session_id = ?1 AND attachment_id = ?2",
            schema.attachments_table()
        ),
        params![topic, attachment_id],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?)),
    )
    .optional()
    .unwrap_or_else(|e| {
        warn!(
            target: "events",
            topic = %topic,
            attachment = %attachment_id,
            "load attachment failed: {e}"
        );
        None
    })
}

#[allow(clippy::too_many_arguments)]
pub fn insert_pending_attachment(
    conn: &Connection,
    schema: &Schema,
    topic: &str,
    ref_id: &str,
    attachment_id: &str,
    kind: &str,
    mime_type: &str,
    name: Option<&str>,
    data: &[u8],
    created_at: i64,
) -> bool {
    let sql = format!(
        "INSERT OR IGNORE INTO {}
            (session_id, ref_id, attachment_id, kind, mime_type, name, data, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        schema.pending_attachments_table()
    );
    if let Err(e) = conn.execute(
        &sql,
        params![
            topic,
            ref_id,
            attachment_id,
            kind,
            mime_type,
            name,
            data,
            created_at
        ],
    ) {
        warn!(
            target: "events",
            topic = %topic,
            attachment = %attachment_id,
            "insert pending attachment failed: {e}"
        );
        return false;
    }
    true
}

#[allow(clippy::type_complexity)]
pub fn load_pending_attachments_for_ref(
    conn: &Connection,
    schema: &Schema,
    topic: &str,
    ref_id: &str,
) -> Vec<(String, String, String, Option<String>, Vec<u8>)> {
    let sql = format!(
        "SELECT attachment_id, kind, mime_type, name, data FROM {}
         WHERE session_id = ?1 AND ref_id = ?2
         ORDER BY rowid",
        schema.pending_attachments_table()
    );
    let mut stmt = match conn.prepare(&sql) {
        Ok(s) => s,
        Err(e) => {
            warn!(target: "events", topic = %topic, "prepare load pending attachments: {e}");
            return Vec::new();
        }
    };
    let rows = stmt.query_map(params![topic, ref_id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, Vec<u8>>(4)?,
        ))
    });
    match rows {
        Ok(iter) => iter.filter_map(|r| r.ok()).collect(),
        Err(e) => {
            warn!(target: "events", topic = %topic, "load pending attachments: {e}");
            Vec::new()
        }
    }
}

pub fn delete_pending_attachments_for_ref(
    conn: &Connection,
    schema: &Schema,
    topic: &str,
    ref_id: &str,
) {
    if let Err(e) = conn.execute(
        &format!(
            "DELETE FROM {} WHERE session_id = ?1 AND ref_id = ?2",
            schema.pending_attachments_table()
        ),
        params![topic, ref_id],
    ) {
        warn!(
            target: "events",
            topic = %topic,
            ref_id = %ref_id,
            "delete pending attachments failed: {e}"
        );
    }
}

pub fn pending_attachment_bytes_for_session(
    conn: &Connection,
    schema: &Schema,
    topic: &str,
) -> u64 {
    conn.query_row(
        &format!(
            "SELECT COALESCE(SUM(LENGTH(data)), 0) FROM {} WHERE session_id = ?1",
            schema.pending_attachments_table()
        ),
        params![topic],
        |row| row.get::<_, i64>(0),
    )
    .map(|n| n.max(0) as u64)
    .unwrap_or(0)
}

pub fn prune_pending_attachments_older_than(
    conn: &Connection,
    schema: &Schema,
    cutoff_ms: i64,
) -> usize {
    match conn.execute(
        &format!(
            "DELETE FROM {} WHERE created_at <= ?1",
            schema.pending_attachments_table()
        ),
        params![cutoff_ms],
    ) {
        Ok(n) => n,
        Err(e) => {
            warn!(target: "events", "prune pending attachments: {e}");
            0
        }
    }
}

pub fn delete_topic(conn: &Connection, schema: &Schema, topic: &str) -> usize {
    let deleted = match conn.execute(
        &format!(
            "DELETE FROM {} WHERE session_id = ?1",
            schema.events_table()
        ),
        params![topic],
    ) {
        Ok(n) => n,
        Err(e) => {
            warn!(target: "events", "delete {topic}: {e}");
            0
        }
    };
    if let Err(e) = conn.execute(
        &format!(
            "DELETE FROM {} WHERE session_id = ?1",
            schema.attachments_table()
        ),
        params![topic],
    ) {
        warn!(target: "events", "delete attachments {topic}: {e}");
    }
    if let Err(e) = conn.execute(
        &format!(
            "DELETE FROM {} WHERE session_id = ?1",
            schema.pending_attachments_table()
        ),
        params![topic],
    ) {
        warn!(target: "events", "delete pending attachments {topic}: {e}");
    }
    if let Err(e) = conn.execute(
        &format!(
            "DELETE FROM {} WHERE session_id = ?1",
            schema.rate_limit_budgets_table()
        ),
        params![topic],
    ) {
        warn!(target: "events", "delete rate-limit budget {topic}: {e}");
    }
    deleted
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mem(schema: &Schema) -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        let events = schema.events_table();
        let attachments = schema.attachments_table();
        let pending = schema.pending_attachments_table();
        conn.execute_batch(&format!(
            "CREATE TABLE {events} (session_id TEXT NOT NULL, seq INTEGER NOT NULL, event_json TEXT NOT NULL, created_at INTEGER NOT NULL, discriminant TEXT, PRIMARY KEY (session_id, seq));
             CREATE INDEX idx_{events}_session_discriminant_seq ON {events}(session_id, discriminant, seq);
             CREATE TABLE {attachments} (session_id TEXT NOT NULL, seq INTEGER NOT NULL, attachment_id TEXT NOT NULL, kind TEXT NOT NULL, mime_type TEXT NOT NULL, name TEXT, data BLOB NOT NULL, created_at INTEGER NOT NULL, PRIMARY KEY (session_id, attachment_id));
             CREATE TABLE {pending} (session_id TEXT NOT NULL, ref_id TEXT NOT NULL, attachment_id TEXT NOT NULL, kind TEXT NOT NULL, mime_type TEXT NOT NULL, name TEXT, data BLOB NOT NULL, created_at INTEGER NOT NULL, PRIMARY KEY (session_id, attachment_id));"
        ))
        .unwrap();
        conn
    }

    #[cfg(unix)]
    #[test]
    fn open_creates_owner_only_db_and_sidecars() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("e.db");
        let schema = Schema::new("demo").unwrap();
        let conn = open(&db, &schema).unwrap();
        insert_event(&conn, &schema, "a", 1, "\"x\"", 1).unwrap();
        for suffix in ["", "-wal", "-shm"] {
            let path = dir.path().join(format!("e.db{suffix}"));
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{}", path.display());
        }
    }

    #[cfg(unix)]
    #[test]
    fn open_through_a_dangling_symlink_creates_the_target_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("e.db");
        std::os::unix::fs::symlink("history.sqlite", &link).unwrap();
        let schema = Schema::new("demo").unwrap();
        let conn = open(&link, &schema).unwrap();
        insert_event(&conn, &schema, "a", 1, "\"x\"", 1).unwrap();
        for suffix in ["", "-wal", "-shm"] {
            let path = dir.path().join(format!("history.sqlite{suffix}"));
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{}", path.display());
        }
    }

    #[test]
    fn schema_rejects_bad_prefix() {
        assert!(Schema::new("").is_err());
        assert!(Schema::new("ACP").is_err());
        assert!(Schema::new("plugin-host").is_err());
        assert!(Schema::new("plugin1").is_err());
        let s = Schema::new("plugin_host").unwrap();
        assert_eq!(s.events_table(), "plugin_host_events");
        assert_eq!(s.attachments_table(), "plugin_host_attachments");
    }

    #[test]
    fn topic_keyed_append_scan_and_delete() {
        let schema = Schema::new("demo").unwrap();
        let conn = mem(&schema);
        for (topic, seq) in [("a", 1u64), ("a", 2), ("a", 3), ("b", 1)] {
            assert_eq!(
                insert_event(
                    &conn,
                    &schema,
                    topic,
                    seq,
                    &format!("\"e{seq}\""),
                    seq as i64
                )
                .unwrap(),
                1
            );
        }
        assert_eq!(
            insert_event(&conn, &schema, "a", 2, "\"dup\"", 0).unwrap(),
            0
        );

        assert_eq!(highest_seq(&conn, &schema, "a"), 3);
        assert_eq!(lowest_seq(&conn, &schema, "a"), Some(1));
        assert_eq!(highest_seq(&conn, &schema, "b"), 1);
        assert_eq!(highest_seq(&conn, &schema, "missing"), 0);
        assert_eq!(lowest_seq(&conn, &schema, "missing"), None);

        let fwd = scan(&conn, &schema, "a", SeqBound::After(0), Order::Asc, Some(2));
        assert_eq!(fwd, vec![(1, "\"e1\"".into()), (2, "\"e2\"".into())]);
        let back = scan(
            &conn,
            &schema,
            "a",
            SeqBound::Before(u64::MAX),
            Order::Desc,
            Some(2),
        );
        assert_eq!(back, vec![(3, "\"e3\"".into()), (2, "\"e2\"".into())]);

        let mut seqs = all_topic_seqs(&conn, &schema);
        seqs.sort();
        assert_eq!(seqs, vec![("a".into(), 3), ("b".into(), 1)]);
        let mut stmt = conn
            .prepare(&format!(
                "EXPLAIN QUERY PLAN {}",
                all_topic_seqs_sql(&schema)
            ))
            .unwrap();
        let plan: Vec<String> = stmt
            .query_map([], |row| row.get(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            plan.iter()
                .all(|step| !step.starts_with("SCAN demo_events")),
            "all_topic_seqs must seek per topic, not scan the log: {plan:?}"
        );

        assert_eq!(delete_topic(&conn, &schema, "a"), 3);
        assert_eq!(highest_seq(&conn, &schema, "a"), 0);
        assert_eq!(highest_seq(&conn, &schema, "b"), 1);
    }

    #[test]
    fn retention_prunes_oldest_but_keeps_pinned_events_and_their_attachments() {
        let schema = Schema::new("demo").unwrap();
        let conn = mem(&schema);
        insert_event(&conn, &schema, "t", 1, "{\"Pinned\":{}}", 1).unwrap();
        for seq in 2..=5u64 {
            insert_event(&conn, &schema, "t", seq, "{\"Chunk\":{}}", seq as i64).unwrap();
        }
        insert_attachment(
            &conn,
            &schema,
            "t",
            1,
            "pinned-att",
            "image",
            "image/png",
            None,
            b"keep",
            0,
        );
        insert_attachment(
            &conn,
            &schema,
            "t",
            2,
            "pruned-att",
            "image",
            "image/png",
            None,
            b"drop",
            0,
        );
        prune_retention(&conn, &schema, "t", 2, &["Pinned"]);
        let kept: Vec<u64> = scan(&conn, &schema, "t", SeqBound::After(0), Order::Asc, None)
            .into_iter()
            .map(|(s, _)| s)
            .collect();
        assert_eq!(kept, vec![1, 4, 5]);
        assert!(
            load_attachment(&conn, &schema, "t", "pinned-att").is_some(),
            "blob owned by a pinned (surviving) event must be kept"
        );
        assert!(
            load_attachment(&conn, &schema, "t", "pruned-att").is_none(),
            "blob owned by a pruned event must be dropped"
        );
    }

    #[test]
    fn attachments_roundtrip_and_scope() {
        let schema = Schema::new("demo").unwrap();
        let conn = mem(&schema);
        assert!(insert_attachment(
            &conn,
            &schema,
            "t",
            7,
            "att-1",
            "image",
            "image/png",
            Some("shot.png"),
            b"bytes",
            0
        ));
        let got = load_attachment(&conn, &schema, "t", "att-1");
        assert_eq!(got, Some(("image/png".into(), b"bytes".to_vec())));
        assert_eq!(load_attachment(&conn, &schema, "other", "att-1"), None);
        delete_attachments_for_seq(&conn, &schema, "t", 7);
        assert_eq!(load_attachment(&conn, &schema, "t", "att-1"), None);
    }

    #[test]
    fn latest_by_discriminant_returns_newest_match() {
        let schema = Schema::new("demo").unwrap();
        let conn = mem(&schema);
        insert_event(&conn, &schema, "t", 1, "{\"PlanUpdated\":{\"n\":1}}", 1).unwrap();
        insert_event(&conn, &schema, "t", 2, "{\"Chunk\":{}}", 2).unwrap();
        insert_event(&conn, &schema, "t", 3, "{\"PlanUpdated\":{\"n\":2}}", 3).unwrap();
        insert_event(&conn, &schema, "t", 4, "{\"Chunk\":{}}", 4).unwrap();
        assert_eq!(
            latest_by_discriminant(&conn, &schema, "t", "PlanUpdated"),
            Some((3, "{\"PlanUpdated\":{\"n\":2}}".to_string()))
        );
        assert_eq!(
            latest_by_discriminant(&conn, &schema, "t", "WakeupScheduled"),
            None
        );
        let last_at = last_event_at_for_topics(&conn, &schema, &["t".into()], &["Chunk"]);
        assert_eq!(last_at.get("t"), Some(&3), "excluded prefixes are skipped");
        insert_event(&conn, &schema, "t", 5, "\"ThinkingStarted\"", 5).unwrap();
        assert_eq!(
            latest_by_discriminant(&conn, &schema, "t", "ThinkingStarted"),
            Some((5, "\"ThinkingStarted\"".to_string()))
        );
        insert_event(&conn, &schema, "other", 9, "{\"PlanUpdated\":{\"n\":9}}", 9).unwrap();
        assert_eq!(
            latest_by_discriminant(&conn, &schema, "t", "PlanUpdated"),
            Some((3, "{\"PlanUpdated\":{\"n\":2}}".to_string()))
        );

        let plan: String = conn
            .query_row(
                &format!(
                    "EXPLAIN QUERY PLAN
                     SELECT seq, event_json FROM {}
                     WHERE session_id = ?1 AND discriminant = ?2
                     ORDER BY seq DESC LIMIT 1",
                    schema.events_table()
                ),
                params!["t", "PlanUpdated"],
                |row| row.get(3),
            )
            .unwrap();
        assert!(
            plan.contains("idx_demo_events_session_discriminant_seq"),
            "expected the discriminant index to be used, got plan: {plan}"
        );
    }

    #[test]
    fn ensure_discriminant_column_backfills_legacy_rows() {
        let schema = Schema::new("demo").unwrap();
        let events = schema.events_table();
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(&format!(
            "CREATE TABLE {events} (session_id TEXT NOT NULL, seq INTEGER NOT NULL, event_json TEXT NOT NULL, created_at INTEGER NOT NULL, PRIMARY KEY (session_id, seq));"
        ))
        .unwrap();
        for (seq, json) in [
            (1i64, "{\"PlanUpdated\":{\"n\":1}}"),
            (2, "{\"Chunk\":{}}"),
            (3, "\"ThinkingStarted\""),
        ] {
            conn.execute(
                &format!(
                    "INSERT INTO {events} (session_id, seq, event_json, created_at) VALUES ('t', ?1, ?2, ?1)"
                ),
                params![seq, json],
            )
            .unwrap();
        }
        ensure_discriminant_column(&conn, events).unwrap();
        assert_eq!(
            latest_by_discriminant(&conn, &schema, "t", "PlanUpdated"),
            Some((1, "{\"PlanUpdated\":{\"n\":1}}".to_string()))
        );
        assert_eq!(
            latest_by_discriminant(&conn, &schema, "t", "ThinkingStarted"),
            Some((3, "\"ThinkingStarted\"".to_string()))
        );
        ensure_discriminant_column(&conn, events).unwrap();
        assert_eq!(
            latest_by_discriminant(&conn, &schema, "t", "Chunk"),
            Some((2, "{\"Chunk\":{}}".to_string()))
        );
    }

    #[test]
    fn pending_attachments_store_roundtrip_survives_retention_prune() {
        let schema = Schema::new("demo").unwrap();
        let conn = mem(&schema);
        let put = |ref_id: &str, att: &str, data: &[u8], at: i64| {
            assert!(insert_pending_attachment(
                &conn,
                &schema,
                "t",
                ref_id,
                att,
                "image",
                "image/png",
                Some("a.png"),
                data,
                at,
            ));
        };
        put("q1", "a1", b"one", 100);
        put("q1", "a2", b"twotwo", 100);
        put("q2", "b1", b"three", 100);

        let q1 = load_pending_attachments_for_ref(&conn, &schema, "t", "q1");
        assert_eq!(
            q1.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(),
            ["a1", "a2"]
        );
        assert_eq!(q1[0].4, b"one");

        assert_eq!(
            pending_attachment_bytes_for_session(&conn, &schema, "t"),
            14
        );

        put("q1", "a1", b"ignored", 100);
        assert_eq!(
            pending_attachment_bytes_for_session(&conn, &schema, "t"),
            14
        );

        prune_retention(&conn, &schema, "t", 0, &[]);
        assert_eq!(
            pending_attachment_bytes_for_session(&conn, &schema, "t"),
            14
        );

        delete_pending_attachments_for_ref(&conn, &schema, "t", "q1");
        assert!(load_pending_attachments_for_ref(&conn, &schema, "t", "q1").is_empty());
        assert_eq!(pending_attachment_bytes_for_session(&conn, &schema, "t"), 5);

        assert!(insert_pending_attachment(
            &conn,
            &schema,
            "t",
            "q3",
            "c1",
            "image",
            "image/png",
            None,
            b"new",
            500,
        ));
        assert_eq!(prune_pending_attachments_older_than(&conn, &schema, 100), 1);
        assert_eq!(pending_attachment_bytes_for_session(&conn, &schema, "t"), 3);

        delete_topic(&conn, &schema, "t");
        assert_eq!(pending_attachment_bytes_for_session(&conn, &schema, "t"), 0);
    }
}
