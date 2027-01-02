//! Cross-session per-turn usage history, kept in `acp_usage_turns` beside the
//! event log so `aoe stats` and the system-health surfaces can read it after
//! event retention has dropped the session's events.

use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};

use super::EventStore;
use crate::process::usage::{
    add_cost, delta_from_baseline, normalize_currency, AgentUsage, ModelUsage, ReportedUsage,
    TokenCounts, UsageBaseline, UsageCost, UsageTurnRecord,
};

pub(super) const USAGE_TURNS_TABLE: &str = "acp_usage_turns";
const USAGE_JOURNALS_TABLE: &str = "acp_usage_journals";
const USAGE_CHECKPOINTS_TABLE: &str = "acp_usage_checkpoints";
const USAGE_PENDING_TABLE: &str = "acp_usage_pending";

/// Per-turn rows are kept for one year.
const USAGE_RETENTION_MS: i64 = 365 * 24 * 3600 * 1000;

/// `(latest recorded_at_ms, input, output, cached_read, cached_write, reasoning)`.
type SessionUsageTotalsRow = (
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
);

/// Who and where a turn belongs to, captured when the turn is recorded so a
/// later rename or folder move does not rewrite history.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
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
            turn_key          TEXT    NOT NULL,
            journal_generation INTEGER NOT NULL DEFAULT 0,
            journal_seq       INTEGER,
            conversation      INTEGER NOT NULL DEFAULT 0,
            recorded_at_ms    INTEGER NOT NULL,
            agent             TEXT,
            model             TEXT,
            project_path      TEXT,
            input_tokens      INTEGER,
            output_tokens     INTEGER,
            cached_read_tokens INTEGER,
            cached_write_tokens INTEGER,
            reasoning_tokens  INTEGER,
            cost_amount       REAL,
            cost_currency     TEXT,
            cost_is_prompt_level INTEGER NOT NULL DEFAULT 0,
            source            TEXT    NOT NULL,
            baseline_json     TEXT,
            PRIMARY KEY (session_id, turn_id)
        ) WITHOUT ROWID;
        CREATE INDEX IF NOT EXISTS idx_acp_usage_turns_recorded_at
            ON {USAGE_TURNS_TABLE}(recorded_at_ms);
        CREATE TABLE IF NOT EXISTS {USAGE_JOURNALS_TABLE} (
            session_id TEXT    PRIMARY KEY,
            generation INTEGER NOT NULL,
            conversation INTEGER NOT NULL DEFAULT 0
        ) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS {USAGE_CHECKPOINTS_TABLE} (
            session_id         TEXT    NOT NULL,
            conversation       INTEGER NOT NULL DEFAULT 0,
            journal_generation INTEGER NOT NULL,
            journal_seq        INTEGER,
            recorded_at_ms     INTEGER NOT NULL,
            baseline_json      TEXT    NOT NULL,
            PRIMARY KEY (session_id, conversation)
        ) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS {USAGE_PENDING_TABLE} (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            session_id TEXT NOT NULL,
            kind TEXT NOT NULL,
            payload_json TEXT,
            observed_at_ms INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_acp_usage_pending_session
            ON {USAGE_PENDING_TABLE}(session_id, id);"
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

fn retention_cutoff(now_ms: i64) -> i64 {
    now_ms - USAGE_RETENTION_MS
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
    conversation: i64,
    generation: i64,
    journal_seq: Option<i64>,
    baseline_json: Option<&str>,
) -> rusqlite::Result<usize> {
    conn.execute(
        &format!(
            "INSERT OR IGNORE INTO {USAGE_TURNS_TABLE}
                (session_id, turn_id, turn_key, journal_generation, journal_seq,
                 conversation, recorded_at_ms,
                 agent, model, project_path,
                 input_tokens, output_tokens, cached_read_tokens, cached_write_tokens,
                 reasoning_tokens, cost_amount, cost_currency, cost_is_prompt_level,
                 source, baseline_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15,
                     ?16, ?17, ?18, ?19, ?20)"
        ),
        params![
            row.session_id,
            row.turn_id,
            row.turn_key,
            generation,
            journal_seq,
            conversation,
            row.recorded_at_ms,
            row.agent,
            row.model,
            row.project_path,
            opt_u64(row.tokens.input),
            opt_u64(row.tokens.output),
            opt_u64(row.tokens.cached_read),
            opt_u64(row.tokens.cached_write),
            opt_u64(row.tokens.reasoning),
            row.cost.as_ref().map(|c| c.amount),
            row.cost
                .as_ref()
                .map(|c| normalize_currency(&c.currency))
                .as_deref(),
            i64::from(row.cost_is_prompt_level),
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
    conversation: i64,
    generation: i64,
    journal_seq: i64,
    recorded_at_ms: i64,
    baseline_json: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        &format!(
            "INSERT INTO {USAGE_CHECKPOINTS_TABLE}
                (session_id, conversation, journal_generation, journal_seq,
                 recorded_at_ms, baseline_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(session_id, conversation) DO UPDATE SET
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
            conversation,
            generation,
            journal_seq,
            recorded_at_ms,
            baseline_json
        ],
    )?;
    Ok(())
}

/// The latest ACP cumulative baseline for one conversation at or before
/// `generation`. A retained-journal clear bumps generation but keeps the
/// conversation, so its baseline still carries into the new journal. A real
/// reset bumps the conversation, so its new tail starts from an empty baseline
/// while any queued old tail keeps the old conversation's chain.
fn last_baseline(
    conn: &rusqlite::Connection,
    session_id: &str,
    generation: i64,
    conversation: i64,
) -> rusqlite::Result<Option<UsageBaseline>> {
    let checkpoint: Option<String> = conn
        .query_row(
            &format!(
                "SELECT baseline_json FROM {USAGE_CHECKPOINTS_TABLE}
                 WHERE session_id = ?1 AND conversation = ?2
                   AND journal_generation <= ?3"
            ),
            params![session_id, conversation, generation],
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
                 WHERE session_id = ?1 AND conversation = ?2 AND baseline_json IS NOT NULL
                   AND journal_generation <= ?3
                 ORDER BY journal_generation DESC, COALESCE(journal_seq, 0) DESC,
                          recorded_at_ms DESC, turn_id DESC LIMIT 1"
            ),
            params![session_id, conversation, generation],
            |row| row.get(0),
        )
        .optional()?;
    Ok(json.and_then(|json| serde_json::from_str(&json).ok()))
}

fn journal_state(conn: &rusqlite::Connection, session_id: &str) -> rusqlite::Result<(i64, i64)> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT generation, conversation FROM {USAGE_JOURNALS_TABLE}
                 WHERE session_id = ?1"
            ),
            params![session_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
        .unwrap_or((0, 0)))
}

/// Advance the journal generation, and the conversation identity when this is a
/// real usage reset.
fn bump_journal(
    conn: &rusqlite::Connection,
    session_id: &str,
    new_conversation: bool,
) -> rusqlite::Result<(i64, i64)> {
    conn.execute(
        &format!(
            "INSERT INTO {USAGE_JOURNALS_TABLE} (session_id, generation, conversation)
             VALUES (?1, 1, ?2)
             ON CONFLICT(session_id) DO UPDATE SET
                generation = generation + 1,
                conversation = conversation + ?2"
        ),
        params![session_id, i64::from(new_conversation)],
    )?;
    journal_state(conn, session_id)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PendingUsageTurn {
    seq: u64,
    reported: ReportedUsage,
    attribution: UsageAttribution,
}

fn counter_reconciles(aggregate: Option<u64>, values: impl Iterator<Item = Option<u64>>) -> bool {
    let mut any = false;
    let mut sum = 0u64;
    for value in values.flatten() {
        any = true;
        sum = sum.saturating_add(value);
    }
    match aggregate {
        Some(total) => sum == total,
        None => !any,
    }
}

/// Model slices belong to the selected token report only. The aggregate stays
/// authoritative: a missing or non-reconciling breakdown is dropped rather
/// than assigning a remainder to one model.
fn reconciled_models(reported: &ReportedUsage, aggregate: TokenCounts) -> Vec<ModelUsage> {
    if !reported.tokens_are_turn || reported.models.is_empty() {
        return Vec::new();
    }
    let models = &reported.models;
    let reconciles = counter_reconciles(
        aggregate.input,
        models.iter().map(|entry| entry.tokens.input),
    ) && counter_reconciles(
        aggregate.output,
        models.iter().map(|entry| entry.tokens.output),
    ) && counter_reconciles(
        aggregate.cached_read,
        models.iter().map(|entry| entry.tokens.cached_read),
    ) && counter_reconciles(
        aggregate.cached_write,
        models.iter().map(|entry| entry.tokens.cached_write),
    ) && counter_reconciles(
        aggregate.reasoning,
        models.iter().map(|entry| entry.tokens.reasoning),
    );
    if reconciles {
        models.clone()
    } else {
        Vec::new()
    }
}

/// Apply one ACP turn against the session's current journal generation and
/// conversation baseline. Returns whether any row was new.
fn apply_turn_in_tx(
    tx: &rusqlite::Connection,
    session_id: &str,
    seq: u64,
    reported: &ReportedUsage,
    attribution: &UsageAttribution,
) -> rusqlite::Result<bool> {
    let (generation, conversation) = journal_state(tx, session_id)?;
    let turn_key = format!("{generation}:{seq}");
    let applied: Option<i64> = tx
        .query_row(
            &format!(
                "SELECT 1 FROM {USAGE_TURNS_TABLE}
                 WHERE session_id = ?1 AND turn_key = ?2 LIMIT 1"
            ),
            params![session_id, turn_key],
            |row| row.get(0),
        )
        .optional()?;
    if applied.is_some() {
        return Ok(false);
    }
    let previous = last_baseline(tx, session_id, generation, conversation)?.unwrap_or_default();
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
        Some(cost) => (Some(cost.amount), Some(normalize_currency(&cost.currency))),
        None => (previous.cost_amount, previous.cost_currency.clone()),
    };
    let baseline = UsageBaseline {
        tokens: baseline_tokens,
        cost_amount,
        cost_currency,
    };
    let baseline_json = serde_json::to_string(&baseline).ok();
    let journal_seq = i64::try_from(seq).unwrap_or(i64::MAX);
    let model = reported.model.clone().or_else(|| attribution.model.clone());
    let mut rows = Vec::new();
    if !delta_tokens.is_empty() || cumulative.cost.is_some() {
        let models = reconciled_models(reported, delta_tokens);
        if !models.is_empty() {
            for (index, entry) in models.into_iter().enumerate() {
                rows.push(UsageTurnRecord {
                    session_id: session_id.to_owned(),
                    turn_id: format!("{turn_key}:{index}"),
                    turn_key: turn_key.clone(),
                    recorded_at_ms: reported.as_of,
                    agent: attribution.agent.clone(),
                    model: entry.model.or_else(|| model.clone()),
                    project_path: attribution.project_path.clone(),
                    tokens: entry.tokens,
                    // Prompt-level cost is stored once, not billed to a model.
                    cost: (index == 0).then(|| cumulative.cost.clone()).flatten(),
                    cost_is_prompt_level: true,
                    source: reported.source.clone(),
                });
            }
        } else {
            rows.push(UsageTurnRecord {
                session_id: session_id.to_owned(),
                turn_id: turn_key.clone(),
                turn_key,
                recorded_at_ms: reported.as_of,
                agent: attribution.agent.clone(),
                model: model.clone(),
                project_path: attribution.project_path.clone(),
                tokens: delta_tokens,
                cost: cumulative.cost.clone(),
                cost_is_prompt_level: true,
                source: reported.source.clone(),
            });
        }
    }
    let mut inserted = 0;
    for row in &rows {
        inserted += insert_row(
            tx,
            row,
            conversation,
            generation,
            Some(journal_seq),
            baseline_json.as_deref(),
        )?;
    }
    if inserted > 0 {
        if let Some(baseline_json) = baseline_json.as_deref() {
            save_checkpoint(
                tx,
                session_id,
                conversation,
                generation,
                journal_seq,
                reported.as_of,
                baseline_json,
            )?;
        }
    }
    Ok(inserted > 0)
}

/// Apply every queued usage operation for one session in enqueue order. The
/// caller owns the transaction, so a failure rolls back both the rows and the
/// queue entries.
fn apply_pending_in_tx(tx: &rusqlite::Connection, session_id: &str) -> rusqlite::Result<usize> {
    let entries: Vec<(i64, String, Option<String>)> = {
        let mut statement = tx.prepare(&format!(
            "SELECT id, kind, payload_json FROM {USAGE_PENDING_TABLE}
             WHERE session_id = ?1 ORDER BY id"
        ))?;
        let rows = statement.query_map(params![session_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut applied = 0;
    for (id, kind, payload) in entries {
        if kind == "reset" {
            bump_journal(tx, session_id, true)?;
        } else if let Some(payload) = payload {
            let pending: PendingUsageTurn = serde_json::from_str(&payload)
                .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
            apply_turn_in_tx(
                tx,
                session_id,
                pending.seq,
                &pending.reported,
                &pending.attribution,
            )?;
        }
        tx.execute(
            &format!("DELETE FROM {USAGE_PENDING_TABLE} WHERE id = ?1"),
            params![id],
        )?;
        applied += 1;
    }
    Ok(applied)
}

impl EventStore {
    /// Queue one completed ACP turn durably before applying it, so a failed
    /// insert or a restart replays it with its original identity and
    /// attribution.
    pub(crate) fn enqueue_acp_usage_turn(
        &self,
        session_id: &str,
        seq: u64,
        reported: &ReportedUsage,
        attribution: &UsageAttribution,
    ) -> rusqlite::Result<()> {
        let payload = serde_json::to_string(&PendingUsageTurn {
            seq,
            reported: reported.clone(),
            attribution: attribution.clone(),
        })
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        let conn = self.conn();
        conn.execute(
            &format!(
                "INSERT INTO {USAGE_PENDING_TABLE}
                    (session_id, kind, payload_json, observed_at_ms)
                 VALUES (?1, 'turn', ?2, ?3)"
            ),
            params![session_id, payload, daemon_now_ms()],
        )?;
        Ok(())
    }

    /// Queue a confirmed conversation reset durably, ordered with the turns
    /// around it.
    pub(crate) fn enqueue_acp_usage_reset(&self, session_id: &str) -> rusqlite::Result<()> {
        let conn = self.conn();
        conn.execute(
            &format!(
                "INSERT INTO {USAGE_PENDING_TABLE}
                    (session_id, kind, payload_json, observed_at_ms)
                 VALUES (?1, 'reset', NULL, ?2)"
            ),
            params![session_id, daemon_now_ms()],
        )?;
        Ok(())
    }

    /// Apply queued usage operations for one session in order. On failure the
    /// transaction rolls back and the queue stays for the next event or start.
    pub(crate) fn flush_usage_pending(&self, session_id: &str) -> rusqlite::Result<()> {
        let mut conn = self.conn();
        let applied = {
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let applied = apply_pending_in_tx(&tx, session_id)?;
            tx.commit()?;
            applied
        };
        if applied > 0 {
            if let Err(error) = prune(&conn, daemon_now_ms()) {
                tracing::warn!(target: "acp.event_store", session = %session_id,
                    "prune usage turns: {error}");
            }
            self.bump_revision();
        }
        drop(conn);
        if applied > 0 {
            self.refresh_cached_usage(session_id);
        }
        Ok(())
    }

    fn refresh_cached_usage(&self, session_id: &str) {
        match self.session_usage_totals(session_id) {
            Ok(Some(usage)) => crate::process::usage::record_cached_usage(session_id, usage),
            Ok(None) => crate::process::usage::forget_cached_usage(session_id),
            Err(error) => tracing::warn!(
                target: "acp.event_store",
                session = %session_id,
                "read retained usage for cache: {error}"
            ),
        }
    }

    /// Apply any queued usage operations at start so a turn durable before a
    /// restart is counted before the next one.
    pub(super) fn replay_pending_usage(&self) {
        let sessions: Vec<String> = {
            let conn = self.conn();
            conn.prepare(&format!(
                "SELECT DISTINCT session_id FROM {USAGE_PENDING_TABLE} ORDER BY session_id"
            ))
            .and_then(|mut statement| {
                let rows = statement.query_map([], |row| row.get(0))?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
            })
            .unwrap_or_default()
        };
        for session_id in sessions {
            if let Err(error) = self.flush_usage_pending(&session_id) {
                tracing::warn!(target: "acp.event_store", session = %session_id,
                    "replay queued usage: {error}");
            }
        }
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
        let mut conn = self.conn();
        let inserted = {
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let inserted = apply_turn_in_tx(&tx, session_id, seq, reported, attribution)?;
            tx.commit()?;
            inserted
        };
        if inserted {
            if let Err(error) = prune(&conn, daemon_now_ms()) {
                tracing::warn!(target: "acp.event_store", session = %session_id,
                    "prune usage turns: {error}");
            }
            self.bump_revision();
        }
        drop(conn);
        if inserted {
            self.refresh_cached_usage(session_id);
        }
        Ok(inserted)
    }

    /// Record one per-turn usage row reported by a plugin. Idempotent on
    /// `(session_id, turn_id)`; returns whether the row was new.
    pub fn record_plugin_usage_turn(&self, row: &UsageTurnRecord) -> rusqlite::Result<bool> {
        let conn = self.conn();
        let inserted = insert_row(&conn, row, 0, 0, None, None)? == 1;
        if inserted {
            if let Err(error) = prune(&conn, daemon_now_ms()) {
                tracing::warn!(target: "acp.event_store", session = %row.session_id,
                    "prune usage turns: {error}");
            }
            self.bump_revision();
        }
        drop(conn);
        if inserted {
            // An expired backfill was just pruned; cache only retained rows.
            self.refresh_cached_usage(&row.session_id);
        }
        Ok(inserted)
    }

    /// Start a new conversation boundary: a new generation and a new
    /// conversation baseline, keeping the recorded rows. The next report is
    /// counted in full, as after `/clear` or a context reset.
    pub fn reset_acp_usage_baseline(&self, session_id: &str) -> rusqlite::Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        apply_pending_in_tx(&tx, session_id)?;
        bump_journal(&tx, session_id, true)?;
        tx.commit()?;
        self.bump_revision();
        Ok(())
    }

    /// Mark a cleared journal as a new generation and conversation, so later
    /// turns reuse no recorded key and start a fresh cumulative baseline.
    pub fn advance_usage_journal(&self, session_id: &str) -> rusqlite::Result<i64> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        apply_pending_in_tx(&tx, session_id)?;
        let (generation, _) = bump_journal(&tx, session_id, true)?;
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
        let mut conn = self.conn();
        let (generation, applied) = {
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let applied = apply_pending_in_tx(&tx, session_id)?;
            let (generation, _) = bump_journal(&tx, session_id, false)?;
            tx.commit()?;
            (generation, applied)
        };
        self.bump_revision();
        drop(conn);
        if applied > 0 {
            self.refresh_cached_usage(session_id);
        }
        Ok(generation)
    }

    /// Total recorded usage for one session across its retained turns. The
    /// system-health snapshot falls back to it when a restart has emptied the
    /// Daemon's live observation cache.
    pub fn session_usage_totals(&self, session_id: &str) -> rusqlite::Result<Option<AgentUsage>> {
        let cutoff = retention_cutoff(daemon_now_ms());
        let conn = self.reader();
        let totals: Option<SessionUsageTotalsRow> = conn
            .query_row(
                &format!(
                    "SELECT MAX(recorded_at_ms), SUM(input_tokens), SUM(output_tokens),
                            SUM(cached_read_tokens), SUM(cached_write_tokens),
                            SUM(reasoning_tokens)
                     FROM {USAGE_TURNS_TABLE}
                     WHERE session_id = ?1 AND recorded_at_ms >= ?2"
                ),
                params![session_id, cutoff],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .optional()?;
        let Some((Some(as_of), input, output, cached_read, cached_write, reasoning)) = totals
        else {
            return Ok(None);
        };
        let cost_rows: Vec<(String, f64)> = {
            let mut statement = conn.prepare(&format!(
                "SELECT cost_currency, SUM(cost_amount) FROM {USAGE_TURNS_TABLE}
                 WHERE session_id = ?1 AND recorded_at_ms >= ?2
                   AND cost_currency IS NOT NULL AND cost_amount IS NOT NULL
                 GROUP BY cost_currency ORDER BY cost_currency"
            ))?;
            let rows = statement.query_map(params![session_id, cutoff], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut costs: Vec<UsageCost> = Vec::new();
        for (currency, amount) in cost_rows {
            add_cost(&mut costs, &UsageCost { amount, currency });
        }
        costs.sort_by(|a, b| {
            a.currency
                .to_ascii_lowercase()
                .cmp(&b.currency.to_ascii_lowercase())
        });
        let cost = (costs.len() == 1).then(|| costs[0].clone());
        let latest_acp: Option<(Option<String>, String, i64)> = conn
            .query_row(
                &format!(
                    "SELECT model, source, recorded_at_ms FROM {USAGE_TURNS_TABLE}
                     WHERE session_id = ?1 AND recorded_at_ms >= ?2 AND journal_seq IS NOT NULL
                     ORDER BY journal_generation DESC, journal_seq DESC, turn_id DESC LIMIT 1"
                ),
                params![session_id, cutoff],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let latest_plugin: Option<(Option<String>, String, i64)> = conn
            .query_row(
                &format!(
                    "SELECT model, source, recorded_at_ms FROM {USAGE_TURNS_TABLE}
                     WHERE session_id = ?1 AND recorded_at_ms >= ?2 AND journal_seq IS NULL
                     ORDER BY recorded_at_ms DESC, turn_id DESC LIMIT 1"
                ),
                params![session_id, cutoff],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let (model, source) = match (latest_acp, latest_plugin) {
            (Some(acp), Some(plugin)) if plugin.2 > acp.2 => (plugin.0, plugin.1),
            (Some(acp), _) => (acp.0, acp.1),
            (None, Some(plugin)) => (plugin.0, plugin.1),
            (None, None) => (None, "acp".into()),
        };
        Ok(Some(AgentUsage {
            tokens: TokenCounts {
                input: from_i64(input),
                output: from_i64(output),
                cached_read: from_i64(cached_read),
                cached_write: from_i64(cached_write),
                reasoning: from_i64(reasoning),
            },
            cost,
            costs,
            model,
            as_of,
            source,
        }))
    }

    /// Total reported cost per currency across the retained per-turn rows.
    pub fn usage_cost_totals(&self, since_ms: i64) -> rusqlite::Result<Vec<UsageCost>> {
        let cutoff = since_ms.max(retention_cutoff(daemon_now_ms()));
        let conn = self.reader();
        let mut statement = conn.prepare(&format!(
            "SELECT UPPER(TRIM(cost_currency)), SUM(cost_amount) FROM {USAGE_TURNS_TABLE}
             WHERE recorded_at_ms >= ?1 AND cost_currency IS NOT NULL
               AND cost_amount IS NOT NULL
             GROUP BY UPPER(TRIM(cost_currency)) ORDER BY UPPER(TRIM(cost_currency))"
        ))?;
        let rows = statement.query_map(params![cutoff], |row| {
            Ok(UsageCost {
                currency: row.get(0)?,
                amount: row.get(1)?,
            })
        })?;
        rows.collect()
    }

    /// Usage turns recorded at or after `since_ms`, oldest first.
    pub fn usage_turns(&self, since_ms: i64) -> rusqlite::Result<Vec<UsageTurnRecord>> {
        let cutoff = since_ms.max(retention_cutoff(daemon_now_ms()));
        let conn = self.reader();
        let mut statement = conn.prepare(&format!(
            "SELECT session_id, turn_id, turn_key, recorded_at_ms, agent, model, project_path,
                    input_tokens, output_tokens, cached_read_tokens, cached_write_tokens,
                    reasoning_tokens, cost_amount, cost_currency, cost_is_prompt_level, source
             FROM {USAGE_TURNS_TABLE} WHERE recorded_at_ms >= ?1
             ORDER BY recorded_at_ms, session_id, turn_id"
        ))?;
        let rows = statement.query_map(params![cutoff], |row| {
            let cost_amount: Option<f64> = row.get(12)?;
            let cost_currency: Option<String> = row.get(13)?;
            Ok(UsageTurnRecord {
                session_id: row.get(0)?,
                turn_id: row.get(1)?,
                turn_key: row.get(2)?,
                recorded_at_ms: row.get(3)?,
                agent: row.get(4)?,
                model: row.get(5)?,
                project_path: row.get(6)?,
                tokens: TokenCounts {
                    input: from_i64(row.get(7)?),
                    output: from_i64(row.get(8)?),
                    cached_read: from_i64(row.get(9)?),
                    cached_write: from_i64(row.get(10)?),
                    reasoning: from_i64(row.get(11)?),
                },
                cost: cost_amount
                    .zip(cost_currency)
                    .map(|(amount, currency)| UsageCost {
                        amount,
                        currency: normalize_currency(&currency),
                    }),
                cost_is_prompt_level: row.get::<_, i64>(14)? != 0,
                source: row.get(15)?,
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
                reasoning: None,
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

    /// Every read applies the retention cutoff even when no later write pruned.
    #[test]
    fn reads_hide_rows_past_the_retention_cutoff_without_a_write() {
        let (_dir, store) = store();
        let now = daemon_now_ms();
        store
            .record_acp_usage_turn(
                "s-old",
                1,
                &reported(100, 1.0, now),
                &UsageAttribution::default(),
            )
            .unwrap();
        {
            let conn = store.conn();
            conn.execute(
                "UPDATE acp_usage_turns SET recorded_at_ms = ?1 WHERE session_id = 's-old'",
                params![now - USAGE_RETENTION_MS - 1],
            )
            .unwrap();
        }
        assert!(store.session_usage_totals("s-old").unwrap().is_none());
        assert!(store.usage_cost_totals(0).unwrap().is_empty());
        assert!(store.usage_turns(0).unwrap().is_empty());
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
            turn_key: "turn-1".into(),
            recorded_at_ms: future,
            agent: None,
            model: None,
            project_path: None,
            tokens: TokenCounts {
                input: Some(1),
                ..TokenCounts::default()
            },
            cost: None,
            cost_is_prompt_level: false,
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

    /// A retained-journal clear keeps the conversation baseline, so a queued
    /// old write committing after it still anchors the next report.
    #[test]
    fn retained_replay_keeps_a_queued_baseline() {
        let (_dir, store) = store();
        let now = daemon_now_ms();
        let attribution = UsageAttribution::default();
        store
            .record_acp_usage_turn("s-replay", 1, &reported(50, 0.5, now), &attribution)
            .unwrap();
        store
            .enqueue_acp_usage_turn("s-replay", 2, &reported(100, 1.0, now), &attribution)
            .unwrap();
        assert_eq!(
            store
                .advance_usage_journal_preserving_baseline("s-replay")
                .unwrap(),
            1
        );
        store.flush_usage_pending("s-replay").unwrap();
        store
            .record_acp_usage_turn(
                "s-replay",
                2,
                &reported(150, 1.5, now + 1_000),
                &attribution,
            )
            .unwrap();
        let turns = store
            .usage_turns(0)
            .unwrap()
            .into_iter()
            .filter(|turn| turn.session_id == "s-replay")
            .collect::<Vec<_>>();
        assert_eq!(turns.len(), 3);
        assert!((turns[1].cost.as_ref().unwrap().amount - 0.5).abs() < 1e-9);
        assert!((turns[2].cost.as_ref().unwrap().amount - 0.5).abs() < 1e-9);
        let totals = store.session_usage_totals("s-replay").unwrap().unwrap();
        assert!((totals.cost.as_ref().unwrap().amount - 1.5).abs() < 1e-9);
    }

    /// A real reset keeps the old conversation's queued tail adding up to its
    /// own total, then starts the new conversation from a fresh baseline.
    #[test]
    fn reset_keeps_the_old_tail_total_without_seeding_the_new_conversation() {
        let (_dir, store) = store();
        let now = daemon_now_ms();
        let attribution = UsageAttribution::default();
        store
            .enqueue_acp_usage_turn("s-tail", 1, &reported(100, 1.0, now), &attribution)
            .unwrap();
        store
            .enqueue_acp_usage_turn("s-tail", 2, &reported(150, 1.5, now + 1), &attribution)
            .unwrap();
        store.enqueue_acp_usage_reset("s-tail").unwrap();
        store.flush_usage_pending("s-tail").unwrap();
        store
            .record_acp_usage_turn("s-tail", 1, &reported(150, 1.5, now + 2), &attribution)
            .unwrap();
        let turns: Vec<_> = store
            .usage_turns(0)
            .unwrap()
            .into_iter()
            .filter(|turn| turn.session_id == "s-tail")
            .collect();
        assert_eq!(turns.len(), 3);
        assert!((turns[0].cost.as_ref().unwrap().amount - 1.0).abs() < 1e-9);
        assert!((turns[1].cost.as_ref().unwrap().amount - 0.5).abs() < 1e-9);
        assert!((turns[2].cost.as_ref().unwrap().amount - 1.5).abs() < 1e-9);
        let totals = store.session_usage_totals("s-tail").unwrap().unwrap();
        assert!((totals.cost.as_ref().unwrap().amount - 3.0).abs() < 1e-9);
    }

    /// A queued operation survives a restart and is applied before the next
    /// completed turn, preserving its order and attribution.
    #[test]
    fn queued_turns_replay_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.db");
        {
            let store = EventStore::open(&path, 100, std::sync::Arc::default()).unwrap();
            let attribution = UsageAttribution {
                agent: Some("claude".into()),
                model: Some("sonnet".into()),
                project_path: Some("/repo".into()),
            };
            store
                .enqueue_acp_usage_turn(
                    "s-restart",
                    1,
                    &reported(100, 1.0, daemon_now_ms()),
                    &attribution,
                )
                .unwrap();
            // The process stops between queueing and applying the turn.
        }
        let store = EventStore::open(&path, 100, std::sync::Arc::default()).unwrap();
        store
            .record_acp_usage_turn(
                "s-restart",
                2,
                &reported(160, 1.6, daemon_now_ms()),
                &UsageAttribution::default(),
            )
            .unwrap();
        let turns = store.usage_turns(0).unwrap();
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].tokens.input, Some(100));
        assert_eq!(turns[0].agent.as_deref(), Some("claude"));
        assert_eq!(turns[0].model.as_deref(), Some("sonnet"));
        assert_eq!(turns[1].tokens.input, Some(60));
    }

    /// A confirmed reset that fails to apply stays queued, and the next turn
    /// is ordered after it rather than counted into the old conversation.
    #[test]
    fn a_failed_reset_is_replayed_in_order() {
        let (_dir, store) = store();
        let now = daemon_now_ms();
        let attribution = UsageAttribution::default();
        store
            .record_acp_usage_turn("s-reset", 1, &reported(100, 1.0, now), &attribution)
            .unwrap();
        store
            .test_conn()
            .execute_batch("ALTER TABLE acp_usage_journals RENAME TO offline_usage_journals")
            .unwrap();
        store.enqueue_acp_usage_reset("s-reset").unwrap();
        assert!(store.flush_usage_pending("s-reset").is_err());
        store
            .enqueue_acp_usage_turn("s-reset", 2, &reported(150, 1.5, now + 1), &attribution)
            .unwrap();
        store
            .test_conn()
            .execute_batch("ALTER TABLE offline_usage_journals RENAME TO acp_usage_journals")
            .unwrap();
        store.flush_usage_pending("s-reset").unwrap();
        let turns = store.usage_turns(0).unwrap();
        assert_eq!(turns.len(), 2);
        assert!((turns[0].cost.as_ref().unwrap().amount - 1.0).abs() < 1e-9);
        assert!((turns[1].cost.as_ref().unwrap().amount - 1.5).abs() < 1e-9);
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
        let (_dir, store) = store();
        let attribution = UsageAttribution::default();
        let prompt = |input: u64, cost: f64, at: i64| ReportedUsage {
            tokens: TokenCounts {
                input: Some(input),
                output: Some(200),
                cached_read: Some(100),
                cached_write: Some(0),
                reasoning: Some(10),
            },
            models: vec![
                ModelUsage {
                    model: Some("model-a".into()),
                    tokens: TokenCounts {
                        input: Some(input - 400),
                        output: Some(120),
                        cached_read: Some(60),
                        cached_write: Some(0),
                        reasoning: Some(6),
                    },
                },
                ModelUsage {
                    model: Some("model-b".into()),
                    tokens: TokenCounts {
                        input: Some(400),
                        output: Some(80),
                        cached_read: Some(40),
                        cached_write: Some(0),
                        reasoning: Some(4),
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
        assert!(turns[0].cost_is_prompt_level);
        assert_eq!(turns[1].model.as_deref(), Some("model-b"));
        assert_eq!(turns[1].tokens.input, Some(400));
        assert!(turns[1].cost.is_none());
        assert_eq!(turns[2].model.as_deref(), Some("model-a"));
        assert_eq!(turns[2].tokens.input, Some(800));
        assert!(turns[2].cost.is_some());
        let totals = store.session_usage_totals("s-turn").unwrap().unwrap();
        assert_eq!(totals.tokens.input, Some(2200));
        assert_eq!(totals.tokens.output, Some(400));
        assert_eq!(totals.tokens.reasoning, Some(20));
        assert!((totals.cost.as_ref().unwrap().amount - 1.5).abs() < 1e-9);

        let by_model = crate::process::usage::aggregate_usage(
            &turns,
            crate::process::usage::UsageGroupBy::Model,
            None,
        );
        let model_a = by_model.rows.iter().find(|r| r.key == "model-a").unwrap();
        assert!(model_a.costs.is_empty());
        assert_eq!(by_model.costs[0].amount, 1.5);
    }

    /// A non-reconciling breakdown drops the model slices but keeps the
    /// aggregate authoritative.
    #[test]
    fn a_non_reconciling_model_breakdown_keeps_only_the_aggregate() {
        let (_dir, store) = store();
        let attribution = UsageAttribution::default();
        let prompt = ReportedUsage {
            tokens: TokenCounts {
                input: Some(100),
                output: Some(50),
                cached_read: None,
                cached_write: None,
                reasoning: None,
            },
            models: vec![
                ModelUsage {
                    model: Some("a".into()),
                    tokens: TokenCounts {
                        input: Some(60),
                        output: Some(50),
                        cached_read: None,
                        cached_write: None,
                        reasoning: None,
                    },
                },
                ModelUsage {
                    model: Some("b".into()),
                    tokens: TokenCounts {
                        input: Some(60),
                        output: Some(0),
                        cached_read: None,
                        cached_write: None,
                        reasoning: None,
                    },
                },
            ],
            tokens_are_turn: true,
            cost: Some(UsageCost {
                amount: 1.0,
                currency: "USD".into(),
            }),
            model: Some("a".into()),
            source: "acp".into(),
            as_of: daemon_now_ms(),
        };
        store
            .record_acp_usage_turn("s-bad", 1, &prompt, &attribution)
            .unwrap();
        let turns = store.usage_turns(0).unwrap();
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].model.as_deref(), Some("a"));
        assert_eq!(turns[0].tokens.input, Some(100));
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
        // The expired row is past the retention cutoff even though the failed
        // prune left it physically present; the fresh turn is still visible.
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].tokens.input, Some(50));
        let cached = crate::process::usage::cached_usage("s-prune-fail").unwrap();
        assert_eq!(cached.tokens.input, Some(50));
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
            turn_key: "turn-1".into(),
            recorded_at_ms: daemon_now_ms(),
            agent: Some("omp".into()),
            model: Some("m".into()),
            project_path: Some("/p".into()),
            tokens: TokenCounts {
                input: Some(7),
                ..TokenCounts::default()
            },
            cost: None,
            cost_is_prompt_level: false,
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
    fn an_expired_plugin_backfill_is_not_cached() {
        let (_dir, store) = store();
        let row = UsageTurnRecord {
            session_id: "s-old-plugin".into(),
            turn_id: "turn-old".into(),
            turn_key: "turn-old".into(),
            recorded_at_ms: daemon_now_ms() - USAGE_RETENTION_MS - 1,
            agent: None,
            model: None,
            project_path: None,
            tokens: TokenCounts {
                input: Some(7),
                ..TokenCounts::default()
            },
            cost: Some(UsageCost {
                amount: 3.0,
                currency: "USD".into(),
            }),
            cost_is_prompt_level: false,
            source: "acme.omp".into(),
        };
        store.record_plugin_usage_turn(&row).unwrap();
        assert!(crate::process::usage::cached_usage("s-old-plugin").is_none());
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

    #[test]
    fn latest_model_uses_acp_sequence_and_plugin_observation_time() {
        let (_dir, store) = store();
        let now = daemon_now_ms();
        let attribution = UsageAttribution::default();
        let acp = |input: u64, model: &str| ReportedUsage {
            tokens: TokenCounts {
                input: Some(input),
                ..TokenCounts::default()
            },
            model: Some(model.into()),
            tokens_are_turn: false,
            source: "acp".into(),
            as_of: now,
            ..ReportedUsage::default()
        };
        store
            .record_acp_usage_turn("s-model", 9, &acp(10, "old"), &attribution)
            .unwrap();
        store
            .record_acp_usage_turn("s-model", 10, &acp(20, "new"), &attribution)
            .unwrap();
        assert_eq!(
            store
                .session_usage_totals("s-model")
                .unwrap()
                .unwrap()
                .model
                .as_deref(),
            Some("new")
        );
        let plugin = |turn: &str, model: &str, at: i64| UsageTurnRecord {
            session_id: "s-model".into(),
            turn_id: turn.into(),
            turn_key: turn.into(),
            recorded_at_ms: at,
            agent: None,
            model: Some(model.into()),
            project_path: None,
            tokens: TokenCounts {
                input: Some(1),
                ..TokenCounts::default()
            },
            cost: None,
            cost_is_prompt_level: false,
            source: "plugin-omp".into(),
        };
        store
            .record_plugin_usage_turn(&plugin("old-backfill", "old-plugin", now - 1_000))
            .unwrap();
        assert_eq!(
            store
                .session_usage_totals("s-model")
                .unwrap()
                .unwrap()
                .model
                .as_deref(),
            Some("new")
        );
        store
            .record_plugin_usage_turn(&plugin("fresh-plugin", "plugin-new", now + 1_000))
            .unwrap();
        assert_eq!(
            store
                .session_usage_totals("s-model")
                .unwrap()
                .unwrap()
                .model
                .as_deref(),
            Some("plugin-new")
        );
    }

    #[test]
    fn currency_spelling_shares_one_baseline_and_aggregate_identity() {
        let (_dir, store) = store();
        let now = daemon_now_ms();
        let attribution = UsageAttribution::default();
        let reported = |input: u64, amount: f64, currency: &str| ReportedUsage {
            tokens: TokenCounts {
                input: Some(input),
                ..TokenCounts::default()
            },
            cost: Some(UsageCost {
                amount,
                currency: currency.into(),
            }),
            tokens_are_turn: false,
            source: "acp".into(),
            as_of: now,
            ..ReportedUsage::default()
        };
        store
            .record_acp_usage_turn("s-usd", 1, &reported(10, 1.0, "USD"), &attribution)
            .unwrap();
        store
            .record_acp_usage_turn("s-usd", 2, &reported(20, 1.5, "usd"), &attribution)
            .unwrap();
        let turns = store.usage_turns(0).unwrap();
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[1].cost.as_ref().unwrap().currency, "USD");
        assert!((turns[1].cost.as_ref().unwrap().amount - 0.5).abs() < 1e-9);
        let totals = store.usage_cost_totals(0).unwrap();
        assert_eq!(totals.len(), 1);
        assert_eq!(totals[0].currency, "USD");
        assert!((totals[0].amount - 1.5).abs() < 1e-9);
        let session = store.session_usage_totals("s-usd").unwrap().unwrap();
        assert_eq!(session.costs.len(), 1);
        assert!((session.cost.unwrap().amount - 1.5).abs() < 1e-9);
    }

    #[test]
    fn session_totals_keep_mixed_currencies_separate() {
        let (_dir, store) = store();
        let now = daemon_now_ms();
        let attribution = UsageAttribution::default();
        let usd = |_stream_seq: u32| ReportedUsage {
            tokens: TokenCounts {
                input: Some(10),
                ..TokenCounts::default()
            },
            cost: Some(UsageCost {
                amount: 2.0,
                currency: "USD".into(),
            }),
            tokens_are_turn: true,
            source: "acp".into(),
            as_of: now,
            ..ReportedUsage::default()
        };
        let jpy = ReportedUsage {
            cost: Some(UsageCost {
                amount: 100.0,
                currency: "JPY".into(),
            }),
            ..usd(0)
        };
        store
            .record_acp_usage_turn("s-mixed", 1, &usd(1), &attribution)
            .unwrap();
        store
            .record_acp_usage_turn("s-mixed", 2, &jpy, &attribution)
            .unwrap();
        let usage = store.session_usage_totals("s-mixed").unwrap().unwrap();
        assert!(usage.cost.is_none());
        assert_eq!(usage.costs.len(), 2);
        let usd_total = usage.costs.iter().find(|c| c.currency == "USD").unwrap();
        let jpy_total = usage.costs.iter().find(|c| c.currency == "JPY").unwrap();
        assert!((usd_total.amount - 2.0).abs() < 1e-9);
        assert!((jpy_total.amount - 100.0).abs() < 1e-9);
    }
}
