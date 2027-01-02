//! Cross-session per-turn usage history, kept in `acp_usage_turns` beside the
//! event log so `aoe stats` and the system-health surfaces can read it after
//! event retention has dropped the session's events.

use rusqlite::{params, OptionalExtension};

use super::EventStore;
use crate::process::usage::{
    delta_from_baseline, AgentUsage, ReportedUsage, TokenCounts, UsageBaseline, UsageCost,
    UsageTurnRecord,
};

pub(super) const USAGE_TURNS_TABLE: &str = "acp_usage_turns";
const USAGE_JOURNALS_TABLE: &str = "acp_usage_journals";
const USAGE_CHECKPOINTS_TABLE: &str = "acp_usage_checkpoints";

/// Per-turn rows are kept for one year.
const USAGE_RETENTION_MS: i64 = 365 * 24 * 3600 * 1000;

/// `(latest recorded_at_ms, input, output, cached_read, cached_write)` sums.
type SessionUsageTotalsRow = (
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
);

/// Who and where a turn belongs to, captured when the turn is recorded so a
/// later rename or folder move does not rewrite history.
#[derive(Debug, Clone, Default)]
pub struct UsageAttribution {
    pub agent: Option<String>,
    pub model: Option<String>,
    pub project_path: Option<String>,
}

impl UsageAttribution {
    /// Read the session's worker record for its agent, model and working
    /// directory. A pane session with no worker record leaves them unknown.
    pub fn from_session(session_id: &str) -> Self {
        crate::process::worker_registry::list()
            .ok()
            .and_then(|records| records.into_iter().find(|r| r.session_id == session_id))
            .map(|record| Self {
                agent: (!record.agent_name.is_empty()).then_some(record.agent_name),
                model: record.model,
                project_path: Some(record.cwd.display().to_string()),
            })
            .unwrap_or_default()
    }
}

pub(crate) fn ensure_schema(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    conn.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS {USAGE_TURNS_TABLE} (
            session_id        TEXT    NOT NULL,
            turn_id           TEXT    NOT NULL,
            journal_generation INTEGER NOT NULL DEFAULT 0,
            journal_seq       INTEGER,
            recorded_at_ms    INTEGER NOT NULL,
            agent             TEXT,
            model             TEXT,
            project_path      TEXT,
            input_tokens      INTEGER,
            output_tokens     INTEGER,
            cached_read_tokens INTEGER,
            cached_write_tokens INTEGER,
            cost_amount       REAL,
            cost_currency     TEXT,
            source            TEXT    NOT NULL,
            baseline_json     TEXT,
            PRIMARY KEY (session_id, turn_id)
        ) WITHOUT ROWID;
        CREATE INDEX IF NOT EXISTS idx_acp_usage_turns_recorded_at
            ON {USAGE_TURNS_TABLE}(recorded_at_ms);
        CREATE TABLE IF NOT EXISTS {USAGE_JOURNALS_TABLE} (
            session_id TEXT    PRIMARY KEY,
            generation INTEGER NOT NULL
        ) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS {USAGE_CHECKPOINTS_TABLE} (
            session_id         TEXT    PRIMARY KEY,
            journal_generation INTEGER NOT NULL,
            journal_seq        INTEGER,
            recorded_at_ms     INTEGER NOT NULL,
            baseline_json      TEXT    NOT NULL
        ) WITHOUT ROWID;"
    ))?;
    Ok(())
}

/// Delete rows older than the retention window. The cutoff uses Daemon time,
/// never a publisher's timestamp, so a future-dated report cannot prune rows.
fn prune(conn: &rusqlite::Connection, now_ms: i64) -> rusqlite::Result<()> {
    conn.execute(
        &format!("DELETE FROM {USAGE_TURNS_TABLE} WHERE recorded_at_ms < ?1"),
        params![now_ms - USAGE_RETENTION_MS],
    )?;
    Ok(())
}

fn daemon_now_ms() -> i64 {
    crate::time::Timestamp::now().as_millis()
}

fn opt_u64(value: Option<u64>) -> Option<i64> {
    value.map(|v| i64::try_from(v).unwrap_or(i64::MAX))
}

fn from_i64(value: Option<i64>) -> Option<u64> {
    value.and_then(|v| u64::try_from(v).ok())
}

fn insert_row(
    conn: &rusqlite::Connection,
    row: &UsageTurnRecord,
    generation: i64,
    journal_seq: Option<i64>,
    baseline_json: Option<&str>,
) -> rusqlite::Result<usize> {
    conn.execute(
        &format!(
            "INSERT OR IGNORE INTO {USAGE_TURNS_TABLE}
                (session_id, turn_id, journal_generation, journal_seq, recorded_at_ms,
                 agent, model, project_path,
                 input_tokens, output_tokens, cached_read_tokens, cached_write_tokens,
                 cost_amount, cost_currency, source, baseline_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)"
        ),
        params![
            row.session_id,
            row.turn_id,
            generation,
            journal_seq,
            row.recorded_at_ms,
            row.agent,
            row.model,
            row.project_path,
            opt_u64(row.tokens.input),
            opt_u64(row.tokens.output),
            opt_u64(row.tokens.cached_read),
            opt_u64(row.tokens.cached_write),
            row.cost.as_ref().map(|c| c.amount),
            row.cost.as_ref().map(|c| c.currency.as_str()),
            row.source,
            baseline_json,
        ],
    )
}

/// Keep the latest cumulative baseline outside turn-row retention so pruning
/// an old turn never makes the next cumulative report count in full.
fn save_checkpoint(
    conn: &rusqlite::Connection,
    session_id: &str,
    generation: i64,
    journal_seq: i64,
    recorded_at_ms: i64,
    baseline_json: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        &format!(
            "INSERT INTO {USAGE_CHECKPOINTS_TABLE}
                (session_id, journal_generation, journal_seq, recorded_at_ms, baseline_json)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(session_id) DO UPDATE SET
                journal_generation = excluded.journal_generation,
                journal_seq = excluded.journal_seq,
                recorded_at_ms = excluded.recorded_at_ms,
                baseline_json = excluded.baseline_json
             WHERE excluded.journal_generation > journal_generation
                OR (excluded.journal_generation = journal_generation
                    AND COALESCE(excluded.journal_seq, 0) >= COALESCE(journal_seq, 0))"
        ),
        params![
            session_id,
            generation,
            journal_seq,
            recorded_at_ms,
            baseline_json
        ],
    )?;
    Ok(())
}

/// The latest ACP cumulative baseline at or before `generation`. The durable
/// checkpoint survives turn-row retention; rows are the fallback for stores
/// written before the checkpoint existed. Equal observation times order by
/// journal generation and numeric sequence, not by text. A newer generation
/// can still use a preserved previous baseline until its own first row is
/// stored.
fn last_baseline(
    conn: &rusqlite::Connection,
    session_id: &str,
    generation: i64,
) -> rusqlite::Result<Option<UsageBaseline>> {
    let checkpoint: Option<String> = conn
        .query_row(
            &format!(
                "SELECT baseline_json FROM {USAGE_CHECKPOINTS_TABLE}
                 WHERE session_id = ?1 AND journal_generation <= ?2"
            ),
            params![session_id, generation],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(json) = checkpoint {
        return Ok(serde_json::from_str(&json).ok());
    }
    let json: Option<String> = conn
        .query_row(
            &format!(
                "SELECT baseline_json FROM {USAGE_TURNS_TABLE}
                 WHERE session_id = ?1 AND baseline_json IS NOT NULL
                   AND journal_generation <= ?2
                 ORDER BY journal_generation DESC, COALESCE(journal_seq, 0) DESC,
                          recorded_at_ms DESC, turn_id DESC LIMIT 1"
            ),
            params![session_id, generation],
            |row| row.get(0),
        )
        .optional()?;
    Ok(json.and_then(|json| serde_json::from_str(&json).ok()))
}

/// A usage turn computed against one journal generation and baseline, kept so a
/// failed insert retries the same delta without seeding a later conversation.
#[derive(Debug, Clone)]
pub(crate) struct PreparedAcpUsageTurn {
    session_id: String,
    generation: i64,
    journal_seq: i64,
    rows: Vec<UsageTurnRecord>,
    baseline_json: Option<String>,
    cache: AgentUsage,
}

impl PreparedAcpUsageTurn {
    pub(crate) fn generation(&self) -> i64 {
        self.generation
    }
}

fn journal_generation(conn: &rusqlite::Connection, session_id: &str) -> rusqlite::Result<i64> {
    Ok(conn
        .query_row(
            &format!("SELECT generation FROM {USAGE_JOURNALS_TABLE} WHERE session_id = ?1"),
            params![session_id],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(0))
}

fn clear_baseline(conn: &rusqlite::Connection, session_id: &str) -> rusqlite::Result<()> {
    conn.execute(
        &format!("UPDATE {USAGE_TURNS_TABLE} SET baseline_json = NULL WHERE session_id = ?1"),
        params![session_id],
    )?;
    conn.execute(
        &format!("DELETE FROM {USAGE_CHECKPOINTS_TABLE} WHERE session_id = ?1"),
        params![session_id],
    )?;
    Ok(())
}

impl EventStore {
    /// Compute one completed ACP turn against the current journal generation
    /// and baseline without writing it, so a failed insert can retry the same
    /// delta after storage recovers or the journal moves on.
    pub(crate) fn prepare_acp_usage_turn(
        &self,
        session_id: &str,
        seq: u64,
        reported: &ReportedUsage,
        attribution: &UsageAttribution,
    ) -> rusqlite::Result<PreparedAcpUsageTurn> {
        let conn = self.conn();
        let generation = journal_generation(&conn, session_id)?;
        self.prepare_acp_usage_turn_at(&conn, session_id, generation, seq, reported, attribution)
    }

    fn prepare_acp_usage_turn_at(
        &self,
        conn: &rusqlite::Connection,
        session_id: &str,
        generation: i64,
        seq: u64,
        reported: &ReportedUsage,
        attribution: &UsageAttribution,
    ) -> rusqlite::Result<PreparedAcpUsageTurn> {
        let previous = last_baseline(conn, session_id, generation)?.unwrap_or_default();
        let cumulative = delta_from_baseline(&previous, reported);
        let (delta_tokens, baseline_tokens) = if reported.tokens_are_turn {
            // Prompt-response tokens are this turn's values; add them to the
            // session total without subtracting the previous report.
            (reported.tokens, previous.tokens.added(&reported.tokens))
        } else {
            (
                cumulative.tokens,
                previous.tokens.merged_with(&reported.tokens),
            )
        };
        let (cost_amount, cost_currency) = match &reported.cost {
            Some(cost) => (Some(cost.amount), Some(cost.currency.clone())),
            None => (previous.cost_amount, previous.cost_currency.clone()),
        };
        let baseline = UsageBaseline {
            tokens: baseline_tokens,
            cost_amount,
            cost_currency,
        };
        let journal_seq = i64::try_from(seq).unwrap_or(i64::MAX);
        let model = reported.model.clone().or_else(|| attribution.model.clone());
        let mut rows = Vec::new();
        if !delta_tokens.is_empty() || cumulative.cost.is_some() {
            if reported.tokens_are_turn && reported.models.len() > 1 {
                let mut per_model: Vec<TokenCounts> =
                    reported.models.iter().map(|entry| entry.tokens).collect();
                let rest = per_model[1..]
                    .iter()
                    .fold(TokenCounts::default(), |total, tokens| total.added(tokens));
                if let Some(first) = per_model.first_mut() {
                    let remainder = |total: Option<u64>, other: Option<u64>| {
                        total.map(|total| total.saturating_sub(other.unwrap_or(0)))
                    };
                    first.input = remainder(delta_tokens.input, rest.input);
                    first.output = remainder(delta_tokens.output, rest.output);
                    first.cached_read = remainder(delta_tokens.cached_read, rest.cached_read);
                    first.cached_write = remainder(delta_tokens.cached_write, rest.cached_write);
                }
                for (index, entry) in reported.models.iter().enumerate() {
                    let cost = if index == 0 {
                        cumulative.cost.clone()
                    } else {
                        None
                    };
                    rows.push(UsageTurnRecord {
                        session_id: session_id.to_owned(),
                        turn_id: format!("{generation}:{seq}:{index}"),
                        recorded_at_ms: reported.as_of,
                        agent: attribution.agent.clone(),
                        model: entry.model.clone().or_else(|| model.clone()),
                        project_path: attribution.project_path.clone(),
                        tokens: per_model[index],
                        cost,
                        source: reported.source.clone(),
                    });
                }
            } else {
                let row_model = reported
                    .models
                    .first()
                    .and_then(|entry| entry.model.clone())
                    .or_else(|| model.clone());
                rows.push(UsageTurnRecord {
                    session_id: session_id.to_owned(),
                    turn_id: format!("{generation}:{seq}"),
                    recorded_at_ms: reported.as_of,
                    agent: attribution.agent.clone(),
                    model: row_model,
                    project_path: attribution.project_path.clone(),
                    tokens: delta_tokens,
                    cost: cumulative.cost.clone(),
                    source: reported.source.clone(),
                });
            }
        }
        let cache = AgentUsage {
            tokens: baseline.tokens,
            cost: baseline
                .cost_amount
                .zip(baseline.cost_currency.clone())
                .map(|(amount, currency)| UsageCost { amount, currency }),
            model,
            as_of: reported.as_of,
            source: reported.source.clone(),
        };
        Ok(PreparedAcpUsageTurn {
            session_id: session_id.to_owned(),
            generation,
            journal_seq,
            rows,
            baseline_json: serde_json::to_string(&baseline).ok(),
            cache,
        })
    }

    /// Write a prepared ACP turn. A row whose generation was left behind by a
    /// reset keeps its old turn key but never becomes a baseline for the new
    /// conversation, so a retry cannot shift its next turn's delta.
    pub(crate) fn insert_prepared_acp_usage_turn(
        &self,
        prepared: &PreparedAcpUsageTurn,
    ) -> rusqlite::Result<bool> {
        let mut conn = self.conn();
        let (inserted_rows, current_generation) = {
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let current_generation = journal_generation(&tx, &prepared.session_id)?;
            let store_baseline = prepared.generation == current_generation;
            let mut inserted_rows = 0usize;
            for row in &prepared.rows {
                let baseline_json = store_baseline
                    .then_some(prepared.baseline_json.as_deref())
                    .flatten();
                inserted_rows += insert_row(
                    &tx,
                    row,
                    prepared.generation,
                    Some(prepared.journal_seq),
                    baseline_json,
                )?;
            }
            if inserted_rows > 0 && store_baseline {
                if let Some(baseline_json) = prepared.baseline_json.as_deref() {
                    let recorded_at_ms = prepared
                        .rows
                        .iter()
                        .map(|row| row.recorded_at_ms)
                        .max()
                        .unwrap_or(0);
                    save_checkpoint(
                        &tx,
                        &prepared.session_id,
                        prepared.generation,
                        prepared.journal_seq,
                        recorded_at_ms,
                        baseline_json,
                    )?;
                }
            }
            tx.commit()?;
            (inserted_rows, current_generation)
        };
        if inserted_rows > 0 {
            if let Err(error) = prune(&conn, daemon_now_ms()) {
                tracing::warn!(target: "acp.event_store", session = %prepared.session_id,
                    "prune usage turns: {error}");
            }
            self.bump_revision();
        }
        drop(conn);
        if inserted_rows > 0 && prepared.generation == current_generation {
            crate::process::usage::record_cached_usage(
                &prepared.session_id,
                prepared.cache.clone(),
            );
        }
        Ok(inserted_rows > 0)
    }

    /// Record one completed ACP turn from an adapter's cumulative report,
    /// storing only the non-negative delta since the previous turn. A lower
    /// cumulative total starts a new baseline. Idempotent on the turn's journal
    /// generation and sequence.
    pub fn record_acp_usage_turn(
        &self,
        session_id: &str,
        seq: u64,
        reported: &ReportedUsage,
        attribution: &UsageAttribution,
    ) -> rusqlite::Result<bool> {
        let prepared = self.prepare_acp_usage_turn(session_id, seq, reported, attribution)?;
        self.insert_prepared_acp_usage_turn(&prepared)
    }

    /// Record a turn into the journal generation it was observed in.
    pub(crate) fn record_acp_usage_turn_at_generation(
        &self,
        session_id: &str,
        generation: i64,
        seq: u64,
        reported: &ReportedUsage,
        attribution: &UsageAttribution,
    ) -> rusqlite::Result<bool> {
        let conn = self.conn();
        let prepared = self.prepare_acp_usage_turn_at(
            &conn,
            session_id,
            generation,
            seq,
            reported,
            attribution,
        )?;
        drop(conn);
        self.insert_prepared_acp_usage_turn(&prepared)
    }

    /// Current ACP usage journal generation for a session.
    pub(crate) fn usage_journal_generation(&self, session_id: &str) -> rusqlite::Result<i64> {
        journal_generation(&self.conn(), session_id)
    }

    /// Record one per-turn usage row reported by a plugin. Idempotent on
    /// `(session_id, turn_id)`; returns whether the row was new.
    pub fn record_plugin_usage_turn(&self, row: &UsageTurnRecord) -> rusqlite::Result<bool> {
        let conn = self.conn();
        let inserted = insert_row(&conn, row, 0, None, None)? == 1;
        if inserted {
            if let Err(error) = prune(&conn, daemon_now_ms()) {
                tracing::warn!(target: "acp.event_store", session = %row.session_id,
                    "prune usage turns: {error}");
            }
            self.bump_revision();
        }
        drop(conn);
        if inserted {
            let cached = self.session_usage_totals(&row.session_id).ok().flatten();
            crate::process::usage::record_cached_usage(
                &row.session_id,
                cached.unwrap_or_else(|| AgentUsage {
                    tokens: row.tokens,
                    cost: row.cost.clone(),
                    model: row.model.clone(),
                    as_of: row.recorded_at_ms,
                    source: row.source.clone(),
                }),
            );
        }
        Ok(inserted)
    }

    fn bump_usage_journal(conn: &rusqlite::Connection, session_id: &str) -> rusqlite::Result<i64> {
        conn.execute(
            &format!(
                "INSERT INTO {USAGE_JOURNALS_TABLE} (session_id, generation) VALUES (?1, 1)
                 ON CONFLICT(session_id) DO UPDATE SET generation = generation + 1"
            ),
            params![session_id],
        )?;
        journal_generation(conn, session_id)
    }

    /// Start a new conversation boundary: a new generation and an empty
    /// cumulative baseline, keeping the recorded rows. The next report is
    /// counted in full, as after `/clear` or a context reset.
    pub fn reset_acp_usage_baseline(&self, session_id: &str) -> rusqlite::Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        Self::bump_usage_journal(&tx, session_id)?;
        clear_baseline(&tx, session_id)?;
        tx.commit()?;
        self.bump_revision();
        Ok(())
    }

    /// Mark a cleared journal as a new generation, so later turns reuse no
    /// recorded key, and start a new cumulative baseline.
    pub fn advance_usage_journal(&self, session_id: &str) -> rusqlite::Result<i64> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let generation = Self::bump_usage_journal(&tx, session_id)?;
        clear_baseline(&tx, session_id)?;
        tx.commit()?;
        self.bump_revision();
        Ok(generation)
    }

    /// Mark a cleared journal as a new generation while keeping the cumulative
    /// baseline: replaying the same native conversation continues its totals.
    pub(crate) fn advance_usage_journal_preserving_baseline(
        &self,
        session_id: &str,
    ) -> rusqlite::Result<i64> {
        let conn = self.conn();
        let generation = Self::bump_usage_journal(&conn, session_id)?;
        self.bump_revision();
        Ok(generation)
    }

    /// Total recorded usage for one session across its retained turns. The
    /// system-health snapshot falls back to it when a restart has emptied the
    /// Daemon's live observation cache.
    pub fn session_usage_totals(&self, session_id: &str) -> rusqlite::Result<Option<AgentUsage>> {
        let conn = self.reader();
        let totals: Option<SessionUsageTotalsRow> = conn
            .query_row(
                &format!(
                    "SELECT MAX(recorded_at_ms), SUM(input_tokens), SUM(output_tokens),
                            SUM(cached_read_tokens), SUM(cached_write_tokens)
                     FROM {USAGE_TURNS_TABLE} WHERE session_id = ?1"
                ),
                params![session_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .optional()?;
        let Some((Some(as_of), input, output, cached_read, cached_write)) = totals else {
            return Ok(None);
        };
        let cost: Option<(String, f64)> = conn
            .query_row(
                &format!(
                    "SELECT cost_currency, SUM(cost_amount) FROM {USAGE_TURNS_TABLE}
                     WHERE session_id = ?1 AND cost_currency IS NOT NULL
                       AND cost_amount IS NOT NULL
                     GROUP BY cost_currency ORDER BY SUM(cost_amount) DESC LIMIT 1"
                ),
                params![session_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let (model, source): (Option<String>, String) = conn.query_row(
            &format!(
                "SELECT model, source FROM {USAGE_TURNS_TABLE}
                 WHERE session_id = ?1 ORDER BY recorded_at_ms DESC, turn_id DESC LIMIT 1"
            ),
            params![session_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        Ok(Some(AgentUsage {
            tokens: TokenCounts {
                input: from_i64(input),
                output: from_i64(output),
                cached_read: from_i64(cached_read),
                cached_write: from_i64(cached_write),
            },
            cost: cost.map(|(currency, amount)| UsageCost { amount, currency }),
            model,
            as_of,
            source,
        }))
    }

    /// Total reported cost per currency across the retained per-turn rows.
    pub fn usage_cost_totals(&self, since_ms: i64) -> rusqlite::Result<Vec<UsageCost>> {
        let conn = self.reader();
        let mut statement = conn.prepare(&format!(
            "SELECT cost_currency, SUM(cost_amount) FROM {USAGE_TURNS_TABLE}
             WHERE recorded_at_ms >= ?1 AND cost_currency IS NOT NULL
               AND cost_amount IS NOT NULL
             GROUP BY cost_currency ORDER BY cost_currency"
        ))?;
        let rows = statement.query_map(params![since_ms], |row| {
            Ok(UsageCost {
                currency: row.get(0)?,
                amount: row.get(1)?,
            })
        })?;
        rows.collect()
    }

    /// Usage turns recorded at or after `since_ms`, oldest first.
    pub fn usage_turns(&self, since_ms: i64) -> rusqlite::Result<Vec<UsageTurnRecord>> {
        let conn = self.reader();
        let mut statement = conn.prepare(&format!(
            "SELECT session_id, turn_id, recorded_at_ms, agent, model, project_path,
                    input_tokens, output_tokens, cached_read_tokens, cached_write_tokens,
                    cost_amount, cost_currency, source
             FROM {USAGE_TURNS_TABLE} WHERE recorded_at_ms >= ?1
             ORDER BY recorded_at_ms, session_id, turn_id"
        ))?;
        let rows = statement.query_map(params![since_ms], |row| {
            let cost_amount: Option<f64> = row.get(10)?;
            let cost_currency: Option<String> = row.get(11)?;
            Ok(UsageTurnRecord {
                session_id: row.get(0)?,
                turn_id: row.get(1)?,
                recorded_at_ms: row.get(2)?,
                agent: row.get(3)?,
                model: row.get(4)?,
                project_path: row.get(5)?,
                tokens: TokenCounts {
                    input: from_i64(row.get(6)?),
                    output: from_i64(row.get(7)?),
                    cached_read: from_i64(row.get(8)?),
                    cached_write: from_i64(row.get(9)?),
                },
                cost: cost_amount
                    .zip(cost_currency)
                    .map(|(amount, currency)| UsageCost { amount, currency }),
                source: row.get(12)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, EventStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = EventStore::open(
            &dir.path().join("events.db"),
            100,
            std::sync::Arc::default(),
        )
        .unwrap();
        (dir, store)
    }

    fn reported(tokens: u64, cost: f64, at: i64) -> ReportedUsage {
        ReportedUsage {
            tokens: TokenCounts {
                input: Some(tokens),
                output: Some(tokens / 2),
                cached_read: None,
                cached_write: None,
            },
            cost: Some(UsageCost {
                amount: cost,
                currency: "USD".into(),
            }),
            model: Some("sonnet".into()),
            models: Vec::new(),
            tokens_are_turn: false,
            source: "acp".into(),
            as_of: at,
        }
    }

    /// Turns store deltas; a cleared conversation starts a new baseline; a
    /// repeated turn id adds nothing.
    #[test]
    fn acp_turns_store_deltas_and_are_idempotent() {
        let (_dir, store) = store();
        let now = daemon_now_ms();
        let attribution = UsageAttribution {
            agent: Some("claude".into()),
            model: None,
            project_path: Some("/repo".into()),
        };
        assert!(store
            .record_acp_usage_turn("s-1", 1, &reported(100, 0.5, now), &attribution)
            .unwrap());
        assert!(!store
            .record_acp_usage_turn("s-1", 1, &reported(100, 0.5, now), &attribution)
            .unwrap());
        assert!(store
            .record_acp_usage_turn("s-1", 2, &reported(150, 0.9, now + 1_000), &attribution)
            .unwrap());
        // Cleared conversation: cumulative falls below the previous baseline.
        assert!(store
            .record_acp_usage_turn("s-1", 3, &reported(20, 0.2, now + 2_000), &attribution)
            .unwrap());

        let turns = store.usage_turns(0).unwrap();
        assert_eq!(turns.len(), 3);
        assert_eq!(turns[0].tokens.input, Some(100));
        assert_eq!(turns[0].cost.as_ref().map(|c| c.amount), Some(0.5));
        assert_eq!(turns[1].tokens.input, Some(50));
        assert!((turns[1].cost.as_ref().unwrap().amount - 0.4).abs() < 1e-9);
        assert_eq!(turns[2].tokens.input, Some(20));
        assert_eq!(turns[0].agent.as_deref(), Some("claude"));
        assert_eq!(turns[0].project_path.as_deref(), Some("/repo"));
        assert_eq!(turns[0].model.as_deref(), Some("sonnet"));
    }

    #[test]
    fn rows_older_than_one_year_are_pruned_on_write() {
        let (_dir, store) = store();
        let old = daemon_now_ms() - USAGE_RETENTION_MS - 1;
        let attribution = UsageAttribution::default();
        store
            .record_acp_usage_turn("s-1", 1, &reported(10, 0.1, old), &attribution)
            .unwrap();
        store
            .record_acp_usage_turn("s-1", 2, &reported(20, 0.2, daemon_now_ms()), &attribution)
            .unwrap();
        let turns = store.usage_turns(0).unwrap();
        assert_eq!(turns.len(), 1);
        // The aged-out report still holds the cumulative baseline, so only the
        // increase is recorded as new spend.
        assert_eq!(turns[0].tokens.input, Some(10));
    }

    /// Aging out a session's turns from another session's write must not drop
    /// its cumulative baseline; the next report records only the increase.
    #[test]
    fn cross_session_pruning_keeps_the_cumulative_checkpoint() {
        let (_dir, store) = store();
        let now = daemon_now_ms();
        let attribution = UsageAttribution::default();
        store
            .record_acp_usage_turn("s-pruned", 1, &reported(100, 100.0, now), &attribution)
            .unwrap();
        let old = now - USAGE_RETENTION_MS - 1;
        {
            let conn = store.conn();
            conn.execute(
                "UPDATE acp_usage_turns SET recorded_at_ms = ?1 WHERE session_id = 's-pruned'",
                params![old],
            )
            .unwrap();
        }
        store
            .record_acp_usage_turn("s-other", 1, &reported(10, 1.0, now), &attribution)
            .unwrap();
        assert!(!store
            .usage_turns(0)
            .unwrap()
            .iter()
            .any(|turn| turn.session_id == "s-pruned"));

        store
            .record_acp_usage_turn(
                "s-pruned",
                2,
                &reported(101, 101.0, now + 1_000),
                &attribution,
            )
            .unwrap();
        let turns = store.usage_turns(0).unwrap();
        let resumed = turns
            .iter()
            .find(|turn| turn.session_id == "s-pruned")
            .unwrap();
        assert_eq!(resumed.tokens.input, Some(1));
        assert!((resumed.cost.as_ref().unwrap().amount - 1.0).abs() < 1e-9);
    }

    /// A future-dated plugin report does not prune older rows from other
    /// sessions: the cutoff is Daemon time, not the report's timestamp.
    #[test]
    fn a_future_dated_report_does_not_prune_history() {
        let (_dir, store) = store();
        store
            .record_acp_usage_turn(
                "s-1",
                1,
                &reported(10, 0.1, daemon_now_ms()),
                &UsageAttribution::default(),
            )
            .unwrap();
        let future = daemon_now_ms() + 2 * USAGE_RETENTION_MS;
        let row = UsageTurnRecord {
            session_id: "s-2".into(),
            turn_id: "turn-1".into(),
            recorded_at_ms: future,
            agent: None,
            model: None,
            project_path: None,
            tokens: TokenCounts {
                input: Some(1),
                ..TokenCounts::default()
            },
            cost: None,
            source: "acme.omp".into(),
        };
        store.record_plugin_usage_turn(&row).unwrap();
        let turns = store.usage_turns(0).unwrap();
        assert_eq!(turns.len(), 2);
        assert!(turns.iter().any(|t| t.session_id == "s-1"));
    }

    /// A journal clear starts a new generation, so a later turn with the same
    /// sequence number is stored beside the earlier rows and counts in full.
    #[test]
    fn a_cleared_journal_gets_a_new_usage_key_and_baseline() {
        let (_dir, store) = store();
        let now = daemon_now_ms();
        let attribution = UsageAttribution::default();
        store
            .record_acp_usage_turn("s-1", 1, &reported(100, 1.0, now), &attribution)
            .unwrap();
        assert_eq!(store.advance_usage_journal("s-1").unwrap(), 1);
        assert!(store
            .record_acp_usage_turn("s-1", 1, &reported(150, 1.5, now + 1_000), &attribution)
            .unwrap());
        let turns = store.usage_turns(0).unwrap();
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[1].tokens.input, Some(150));
        assert_eq!(turns[1].cost.as_ref().map(|c| c.amount), Some(1.5));
    }

    /// A journal generation advance for a replay keeps the cumulative baseline,
    /// and a prepared turn inserted after a reset keeps its old key without
    /// seeding the new conversation's baseline.
    #[test]
    fn journal_replay_keeps_baseline_and_stale_prepared_turn_does_not_seed_it() {
        let (_dir, replay_store) = store();
        let now = daemon_now_ms();
        let attribution = UsageAttribution::default();
        replay_store
            .record_acp_usage_turn("s-1", 1, &reported(100, 1.0, now), &attribution)
            .unwrap();
        assert_eq!(
            replay_store
                .advance_usage_journal_preserving_baseline("s-1")
                .unwrap(),
            1
        );
        replay_store
            .record_acp_usage_turn("s-1", 2, &reported(150, 1.5, now + 1_000), &attribution)
            .unwrap();
        let turns = replay_store.usage_turns(0).unwrap();
        assert_eq!(turns[1].turn_id, "1:2");
        assert_eq!(turns[1].tokens.input, Some(50));

        let (_dir2, retry_store) = store();
        let prepared = retry_store
            .prepare_acp_usage_turn("s-stale-retry", 2, &reported(100, 1.0, now), &attribution)
            .unwrap();
        retry_store
            .reset_acp_usage_baseline("s-stale-retry")
            .unwrap();
        assert!(retry_store
            .insert_prepared_acp_usage_turn(&prepared)
            .unwrap());
        assert!(crate::process::usage::cached_usage("s-stale-retry").is_none());
        retry_store
            .record_acp_usage_turn(
                "s-stale-retry",
                3,
                &reported(150, 1.5, now + 1_000),
                &attribution,
            )
            .unwrap();
        let turns = retry_store.usage_turns(0).unwrap();
        assert_eq!(turns[0].turn_id, "0:2");
        assert_eq!(turns[1].turn_id, "1:3");
        assert_eq!(turns[1].tokens.input, Some(150));
    }

    /// Equal observation times pick the higher numeric sequence as baseline.
    #[test]
    fn equal_time_baselines_order_by_numeric_sequence() {
        let (_dir, store) = store();
        let now = daemon_now_ms();
        let attribution = UsageAttribution::default();
        store
            .record_acp_usage_turn("s-1", 9, &reported(100, 1.0, now), &attribution)
            .unwrap();
        store
            .record_acp_usage_turn("s-1", 10, &reported(150, 1.5, now), &attribution)
            .unwrap();
        store
            .record_acp_usage_turn("s-1", 11, &reported(200, 2.0, now + 1_000), &attribution)
            .unwrap();
        let turns = store.usage_turns(0).unwrap();
        assert_eq!(turns[2].tokens.input, Some(50));
        assert!((turns[2].cost.as_ref().unwrap().amount - 0.5).abs() < 1e-9);
    }

    /// Prompt-response token totals are per prompt: each response adds its own
    /// tokens once, and the model breakdown keeps one row per model.
    #[test]
    fn prompt_turn_tokens_add_once_and_keep_the_model_breakdown() {
        use crate::process::usage::ModelUsage;
        let (_dir, store) = store();
        let attribution = UsageAttribution::default();
        let prompt = |input: u64, cost: f64, at: i64| ReportedUsage {
            tokens: TokenCounts {
                input: Some(input),
                output: Some(200),
                cached_read: Some(100),
                cached_write: Some(0),
            },
            models: vec![
                ModelUsage {
                    model: Some("model-a".into()),
                    tokens: TokenCounts {
                        input: Some(input - 400),
                        output: Some(120),
                        cached_read: Some(60),
                        cached_write: Some(0),
                    },
                },
                ModelUsage {
                    model: Some("model-b".into()),
                    tokens: TokenCounts {
                        input: Some(400),
                        output: Some(80),
                        cached_read: Some(40),
                        cached_write: Some(0),
                    },
                },
            ],
            tokens_are_turn: true,
            cost: Some(UsageCost {
                amount: cost,
                currency: "USD".into(),
            }),
            model: None,
            source: "acp".into(),
            as_of: at,
        };
        let now = daemon_now_ms();
        store
            .record_acp_usage_turn("s-turn", 1, &prompt(1000, 1.0, now), &attribution)
            .unwrap();
        store
            .record_acp_usage_turn("s-turn", 2, &prompt(1200, 1.5, now + 1_000), &attribution)
            .unwrap();
        let turns = store.usage_turns(0).unwrap();
        assert_eq!(turns.len(), 4);
        assert_eq!(turns[0].model.as_deref(), Some("model-a"));
        assert_eq!(turns[0].tokens.input, Some(600));
        assert_eq!(turns[0].cost.as_ref().map(|c| c.amount), Some(1.0));
        assert_eq!(turns[1].model.as_deref(), Some("model-b"));
        assert_eq!(turns[1].tokens.input, Some(400));
        assert!(turns[1].cost.is_none());
        assert_eq!(turns[2].model.as_deref(), Some("model-a"));
        assert_eq!(turns[2].tokens.input, Some(800));
        assert!(turns[2].cost.is_some());
        let totals = store.session_usage_totals("s-turn").unwrap().unwrap();
        assert_eq!(totals.tokens.input, Some(2200));
        assert_eq!(totals.tokens.output, Some(400));
        assert!((totals.cost.as_ref().unwrap().amount - 1.5).abs() < 1e-9);
    }

    /// A later sequence stays the baseline even when its observation clock is
    /// earlier than the previous turn's.
    #[test]
    fn checkpoint_order_ignores_a_backwards_observation_clock() {
        let (_dir, store) = store();
        let now = daemon_now_ms();
        let attribution = UsageAttribution::default();
        store
            .record_acp_usage_turn("s-clock", 1, &reported(100, 1.0, now), &attribution)
            .unwrap();
        store
            .record_acp_usage_turn(
                "s-clock",
                2,
                &reported(160, 1.6, now - 10_000),
                &attribution,
            )
            .unwrap();
        store
            .record_acp_usage_turn("s-clock", 3, &reported(200, 2.0, now), &attribution)
            .unwrap();
        let turns = store.usage_turns(0).unwrap();
        assert_eq!(turns[2].tokens.input, Some(40));
        assert!((turns[2].cost.as_ref().unwrap().amount - 0.4).abs() < 1e-9);
    }

    #[test]
    fn a_prune_failure_does_not_lose_a_committed_turn() {
        let (_dir, store) = store();
        let now = daemon_now_ms();
        let attribution = UsageAttribution::default();
        store
            .record_acp_usage_turn("s-prune-fail", 1, &reported(100, 1.0, now), &attribution)
            .unwrap();
        {
            let conn = store.conn();
            conn.execute(
                "UPDATE acp_usage_turns SET recorded_at_ms = ?1 WHERE session_id = 's-prune-fail'",
                params![now - USAGE_RETENTION_MS - 1],
            )
            .unwrap();
            conn.execute_batch(
                "CREATE TRIGGER refuse_usage_prune BEFORE DELETE ON acp_usage_turns
                 BEGIN SELECT RAISE(ABORT, 'prune failed'); END;",
            )
            .unwrap();
        }
        assert!(store
            .record_acp_usage_turn("s-prune-fail", 2, &reported(150, 1.5, now), &attribution,)
            .unwrap());
        let turns = store
            .usage_turns(0)
            .unwrap()
            .into_iter()
            .filter(|turn| turn.session_id == "s-prune-fail")
            .collect::<Vec<_>>();
        assert_eq!(turns.len(), 2);
        let cached = crate::process::usage::cached_usage("s-prune-fail").unwrap();
        assert_eq!(cached.tokens.input, Some(150));
        assert!((cached.cost.unwrap().amount - 1.5).abs() < 1e-9);
        crate::process::usage::forget_cached_usage("s-prune-fail");
    }

    #[test]
    fn a_checkpoint_failure_rolls_back_the_turn_row() {
        let (_dir, store) = store();
        let attribution = UsageAttribution::default();
        store
            .test_conn()
            .execute_batch(
                "CREATE TRIGGER refuse_usage_checkpoint BEFORE INSERT ON acp_usage_checkpoints
                 BEGIN SELECT RAISE(ABORT, 'checkpoint failed'); END;",
            )
            .unwrap();
        assert!(store
            .record_acp_usage_turn(
                "s-checkpoint-fail",
                1,
                &reported(100, 1.0, daemon_now_ms()),
                &attribution,
            )
            .is_err());
        assert!(store.usage_turns(0).unwrap().is_empty());
    }

    #[test]
    fn plugin_rows_are_stored_and_cached() {
        let (_dir, store) = store();
        let row = UsageTurnRecord {
            session_id: "s-2".into(),
            turn_id: "turn-1".into(),
            recorded_at_ms: daemon_now_ms(),
            agent: Some("omp".into()),
            model: Some("m".into()),
            project_path: Some("/p".into()),
            tokens: TokenCounts {
                input: Some(7),
                ..TokenCounts::default()
            },
            cost: None,
            source: "acme.omp".into(),
        };
        assert!(store.record_plugin_usage_turn(&row).unwrap());
        assert!(!store.record_plugin_usage_turn(&row).unwrap());
        let turns = store.usage_turns(0).unwrap();
        assert_eq!(turns.len(), 1);
        let cached = crate::process::usage::cached_usage("s-2").unwrap();
        assert_eq!(cached.source, "acme.omp");
        assert_eq!(cached.tokens.input, Some(7));
        crate::process::usage::forget_cached_usage("s-2");
    }

    #[test]
    fn session_totals_and_cost_totals_sum_the_recorded_turns() {
        let (_dir, store) = store();
        let now = daemon_now_ms();
        let attribution = UsageAttribution::default();
        store
            .record_acp_usage_turn("s-1", 1, &reported(100, 0.5, now), &attribution)
            .unwrap();
        store
            .record_acp_usage_turn("s-1", 2, &reported(150, 0.9, now + 1_000), &attribution)
            .unwrap();
        let usage = store.session_usage_totals("s-1").unwrap().unwrap();
        assert_eq!(usage.tokens.input, Some(150));
        assert!((usage.cost.unwrap().amount - 0.9).abs() < 1e-9);
        let totals = store.usage_cost_totals(0).unwrap();
        assert_eq!(totals.len(), 1);
        assert!((totals[0].amount - 0.9).abs() < 1e-9);
        assert!(store.session_usage_totals("missing").unwrap().is_none());
        crate::process::usage::forget_cached_usage("s-1");
    }
}
