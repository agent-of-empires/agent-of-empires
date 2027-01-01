//! Cross-session per-turn usage history, kept in `acp_usage_turns` beside the
//! event log so `aoe stats` and the system-health surfaces can read it after
//! event retention has dropped the session's events.

use rusqlite::params;
use tracing::warn;

use super::{logged, EventStore};
use crate::process::usage::{
    delta_from_baseline, AgentUsage, ReportedUsage, TokenCounts, UsageBaseline, UsageCost,
    UsageTurnRecord,
};

pub(super) const USAGE_TURNS_TABLE: &str = "acp_usage_turns";

/// Per-turn rows are kept for one year.
const USAGE_RETENTION_MS: i64 = 365 * 24 * 3600 * 1000;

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

pub(super) fn ensure_schema(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    conn.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS {USAGE_TURNS_TABLE} (
            session_id        TEXT    NOT NULL,
            turn_id           TEXT    NOT NULL,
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
            ON {USAGE_TURNS_TABLE}(recorded_at_ms);"
    ))?;
    Ok(())
}

fn prune(conn: &rusqlite::Connection, now_ms: i64) {
    logged(
        conn.execute(
            &format!("DELETE FROM {USAGE_TURNS_TABLE} WHERE recorded_at_ms < ?1"),
            params![now_ms - USAGE_RETENTION_MS],
        ),
        "prune usage turns",
        "",
    );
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
    baseline_json: Option<&str>,
) -> rusqlite::Result<usize> {
    conn.execute(
        &format!(
            "INSERT OR IGNORE INTO {USAGE_TURNS_TABLE}
                (session_id, turn_id, recorded_at_ms, agent, model, project_path,
                 input_tokens, output_tokens, cached_read_tokens, cached_write_tokens,
                 cost_amount, cost_currency, source, baseline_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)"
        ),
        params![
            row.session_id,
            row.turn_id,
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

fn last_baseline(conn: &rusqlite::Connection, session_id: &str) -> Option<UsageBaseline> {
    let json: Option<String> = logged(
        conn.query_row(
            &format!(
                "SELECT baseline_json FROM {USAGE_TURNS_TABLE}
                 WHERE session_id = ?1 AND baseline_json IS NOT NULL
                 ORDER BY recorded_at_ms DESC, turn_id DESC LIMIT 1"
            ),
            params![session_id],
            |row| row.get(0),
        ),
        "read usage baseline",
        session_id,
    );
    json.and_then(|json| serde_json::from_str(&json).ok())
}

impl EventStore {
    /// Record one completed ACP turn from an adapter's cumulative report,
    /// storing only the non-negative delta since the previous turn. A lower
    /// cumulative total starts a new baseline. Idempotent on `(session_id, turn_id)`.
    pub fn record_acp_usage_turn(
        &self,
        session_id: &str,
        turn_id: &str,
        reported: &ReportedUsage,
        attribution: &UsageAttribution,
    ) -> bool {
        let conn = self.conn();
        let previous = last_baseline(&conn, session_id).unwrap_or_default();
        let delta = delta_from_baseline(&previous, reported);
        let row = UsageTurnRecord {
            session_id: session_id.to_owned(),
            turn_id: turn_id.to_owned(),
            recorded_at_ms: reported.as_of,
            agent: attribution.agent.clone(),
            model: reported.model.clone().or_else(|| attribution.model.clone()),
            project_path: attribution.project_path.clone(),
            tokens: delta.tokens,
            cost: delta.cost.clone(),
            source: reported.source.clone(),
        };
        let baseline = UsageBaseline::from_reported(reported);
        let baseline_json = serde_json::to_string(&baseline).ok();
        let result = if delta.is_empty() && previous == baseline {
            Ok(0)
        } else {
            insert_row(&conn, &row, baseline_json.as_deref())
        };
        let inserted = logged(result, "record usage turn", session_id);
        if inserted == Some(1) {
            prune(&conn, reported.as_of);
            self.bump_revision();
        }
        drop(conn);
        crate::process::usage::record_cached_usage(
            session_id,
            AgentUsage {
                tokens: reported.tokens,
                cost: reported.cost.clone(),
                model: reported.model.clone().or_else(|| attribution.model.clone()),
                as_of: reported.as_of,
                source: reported.source.clone(),
            },
        );
        inserted == Some(1)
    }

    /// Record one per-turn usage row reported by a plugin. Idempotent on
    /// `(session_id, turn_id)`; returns whether the row was new.
    pub fn record_plugin_usage_turn(&self, row: &UsageTurnRecord) -> bool {
        let conn = self.conn();
        let inserted = logged(
            insert_row(&conn, row, None),
            "record plugin usage turn",
            &row.session_id,
        );
        if inserted == Some(1) {
            prune(&conn, row.recorded_at_ms);
            self.bump_revision();
        }
        drop(conn);
        if inserted == Some(1) {
            crate::process::usage::record_cached_usage(
                &row.session_id,
                AgentUsage {
                    tokens: row.tokens,
                    cost: row.cost.clone(),
                    model: row.model.clone(),
                    as_of: row.recorded_at_ms,
                    source: row.source.clone(),
                },
            );
        }
        inserted == Some(1)
    }

    /// Usage turns recorded at or after `since_ms`, oldest first.
    pub fn usage_turns(&self, since_ms: i64) -> Vec<UsageTurnRecord> {
        let conn = self.reader();
        let mut statement = match conn.prepare(&format!(
            "SELECT session_id, turn_id, recorded_at_ms, agent, model, project_path,
                    input_tokens, output_tokens, cached_read_tokens, cached_write_tokens,
                    cost_amount, cost_currency, source
             FROM {USAGE_TURNS_TABLE} WHERE recorded_at_ms >= ?1
             ORDER BY recorded_at_ms, session_id, turn_id"
        )) {
            Ok(statement) => statement,
            Err(e) => {
                warn!(target: "acp.event_store", "read usage turns: {e}");
                return Vec::new();
            }
        };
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
        });
        let out: Vec<UsageTurnRecord> = match logged(rows, "read usage turns", "") {
            Some(rows) => rows.filter_map(|r| r.ok()).collect(),
            None => Vec::new(),
        };
        out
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
            source: "acp".into(),
            as_of: at,
        }
    }

    /// Turns store deltas; a cleared conversation starts a new baseline; a
    /// repeated turn id adds nothing.
    #[test]
    fn acp_turns_store_deltas_and_are_idempotent() {
        let (_dir, store) = store();
        let attribution = UsageAttribution {
            agent: Some("claude".into()),
            model: None,
            project_path: Some("/repo".into()),
        };
        assert!(store.record_acp_usage_turn("s-1", "1", &reported(100, 0.5, 1_000), &attribution));
        assert!(!store.record_acp_usage_turn("s-1", "1", &reported(100, 0.5, 1_000), &attribution));
        assert!(store.record_acp_usage_turn("s-1", "2", &reported(150, 0.9, 2_000), &attribution));
        // Cleared conversation: cumulative falls below the previous baseline.
        assert!(store.record_acp_usage_turn("s-1", "3", &reported(20, 0.2, 3_000), &attribution));

        let turns = store.usage_turns(0);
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
        let old = 1_000;
        let now = old + USAGE_RETENTION_MS + 1;
        let attribution = UsageAttribution::default();
        store.record_acp_usage_turn("s-1", "1", &reported(10, 0.1, old), &attribution);
        store.record_acp_usage_turn("s-1", "2", &reported(20, 0.2, now), &attribution);
        let turns = store.usage_turns(0);
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].recorded_at_ms, now);
    }

    #[test]
    fn plugin_rows_are_stored_and_cached() {
        let (_dir, store) = store();
        let row = UsageTurnRecord {
            session_id: "s-2".into(),
            turn_id: "turn-1".into(),
            recorded_at_ms: 5_000,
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
        assert!(store.record_plugin_usage_turn(&row));
        assert!(!store.record_plugin_usage_turn(&row));
        let turns = store.usage_turns(0);
        assert_eq!(turns.len(), 1);
        let cached = crate::process::usage::cached_usage("s-2").unwrap();
        assert_eq!(cached.source, "acme.omp");
        assert_eq!(cached.tokens.input, Some(7));
        crate::process::usage::forget_cached_usage("s-2");
    }

    /// An older database gains the usage table on open without losing events.
    #[test]
    fn a_database_without_the_usage_table_is_upgraded_on_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.db");
        let store = EventStore::open(&path, 100, std::sync::Arc::default()).unwrap();
        store
            .record(
                "s-1",
                1,
                &crate::acp::state::Event::Stopped {
                    reason: "end_turn".into(),
                    initiator: None,
                },
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
        store
            .conn()
            .execute_batch(&format!("DROP TABLE {USAGE_TURNS_TABLE};"))
            .unwrap();
        drop(store);

        let reopened = EventStore::open(&path, 100, std::sync::Arc::default()).unwrap();
        assert_eq!(reopened.highest_seq("s-1").unwrap(), 1);
        assert!(reopened.record_acp_usage_turn(
            "s-1",
            "1",
            &reported(5, 0.1, 1_000),
            &UsageAttribution::default()
        ));
        assert_eq!(reopened.usage_turns(0).len(), 1);
    }
}
