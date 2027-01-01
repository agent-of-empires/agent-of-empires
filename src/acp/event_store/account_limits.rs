//! Per-account rate-limit and login state, keyed by the account's resolved config root.
//!
//! Outside the per-session event log so every session sees what any session learned.
//! Rows expire on their own; nothing here blocks an account indefinitely.

use rusqlite::params;

use super::{logged, EventStore};

pub(super) const ACCOUNT_LIMITS_TABLE: &str = "acp_account_limits";

/// Rows whose last limit report is older than this and that hold no deadline in force are
/// dropped on the next write.
const ACCOUNT_STATE_RETENTION_MS: i64 = 7 * 24 * 3600 * 1000;

/// The row kind holding a failed login; limit reports use their own quota-window name.
const LOGIN_ROW: &str = "";

/// Appended to a window's name for the row holding its estimated deadline, so an estimate never
/// shares a row with the window's reported one.
const ESTIMATE_SUFFIX: &str = "#estimate";

/// Creates the table: one row per account and quota window, plus one login row per account, and
/// one more per window holding its estimate.
pub(super) fn ensure_schema(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    conn.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS {ACCOUNT_LIMITS_TABLE} (
            account_key       TEXT    NOT NULL,
            window_kind       TEXT    NOT NULL,
            limited_until_ms  INTEGER NOT NULL DEFAULT 0,
            unusable_until_ms INTEGER NOT NULL DEFAULT 0,
            updated_at_ms     INTEGER NOT NULL,
            estimated         INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (account_key, window_kind)
        );"
    ))?;
    Ok(())
}

/// One quota window's reported limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowLimit {
    pub kind: String,
    pub until_ms: i64,
    /// `until_ms` is a guess (no reset time was reported), not a reported deadline.
    pub estimated: bool,
    /// When the report behind `until_ms` was observed.
    pub observed_at_ms: i64,
}

/// What is known about one account at a point in time.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AccountState {
    /// Each quota window's own deadline; windows expire independently.
    pub windows: Vec<WindowLimit>,
    pub unusable_until_ms: i64,
}

impl AccountState {
    /// The limit recorded for quota window `kind`: its reported deadline and its estimated one
    /// are separate entries, and this is the one that holds longer.
    pub fn window(&self, kind: &str) -> Option<&WindowLimit> {
        self.windows
            .iter()
            .filter(|window| window.kind == kind)
            .max_by_key(|window| window.until_ms)
    }

    /// Whether a session may be sent to this account at `now_ms`: every window has elapsed and
    /// the login is usable.
    pub fn has_headroom(&self, now_ms: i64) -> bool {
        self.unusable_until_ms <= now_ms && self.windows.iter().all(|w| w.until_ms <= now_ms)
    }

    /// When the account has headroom again, or `None` when that is not known: the login failed,
    /// or a deadline is only an estimate.
    pub fn free_at_ms(&self, now_ms: i64) -> Option<i64> {
        let in_force = || self.windows.iter().filter(|w| w.until_ms > now_ms);
        if self.unusable_until_ms > now_ms || in_force().any(|w| w.estimated) {
            return None;
        }
        in_force().map(|w| w.until_ms).max()
    }
}

impl EventStore {
    /// Record that `account_key`'s quota window `window_kind` is limited until `limited_until_ms`.
    /// Windows are independent: a report never changes another window's deadline. Within one
    /// window a report observed earlier than the stored one never overwrites it, so replaying the
    /// same park is idempotent.
    ///
    /// A window's reported deadline and its `estimated` one (the park carried no reset time) are
    /// separate entries. An estimate never replaces a reported deadline, in force or elapsed: a
    /// session that parked under it reads it as its baseline however late it is handled. A newer
    /// report replaces the estimates it supersedes.
    pub fn record_account_limit(
        &self,
        account_key: &str,
        limited_until_ms: i64,
        window_kind: &str,
        observed_at_ms: i64,
        estimated: bool,
    ) {
        let window_kind = if window_kind == LOGIN_ROW {
            "unknown"
        } else {
            window_kind
        };
        let conn = self.conn();
        let upsert_sql = format!(
            "INSERT INTO {ACCOUNT_LIMITS_TABLE}
                (account_key, window_kind, limited_until_ms, updated_at_ms, estimated)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(account_key, window_kind) DO UPDATE SET
                limited_until_ms = excluded.limited_until_ms,
                updated_at_ms = excluded.updated_at_ms,
                estimated = excluded.estimated
             WHERE excluded.updated_at_ms >= {ACCOUNT_LIMITS_TABLE}.updated_at_ms"
        );
        let upsert = |conn: &rusqlite::Connection, row: &str, estimated: bool| {
            conn.execute(
                &upsert_sql,
                params![
                    account_key,
                    row,
                    limited_until_ms,
                    observed_at_ms,
                    estimated
                ],
            )
        };
        let estimate_row = format!("{window_kind}{ESTIMATE_SUFFIX}");
        if estimated {
            let reported_in_force: bool = logged(
                conn.query_row(
                    &format!(
                        "SELECT EXISTS(SELECT 1 FROM {ACCOUNT_LIMITS_TABLE}
                         WHERE account_key = ?1 AND window_kind = ?2 AND estimated = 0
                           AND limited_until_ms > ?3)"
                    ),
                    params![account_key, window_kind, observed_at_ms],
                    |row| row.get(0),
                ),
                "record_account_limit",
                account_key,
            )
            .unwrap_or(false);
            if !reported_in_force {
                logged(
                    upsert(&conn, &estimate_row, true),
                    "record_account_limit",
                    account_key,
                );
            }
        } else {
            // One transaction: a report that landed beside the estimate it supersedes would
            // let the longer, stale estimate outlast a shortened deadline.
            let report = || -> rusqlite::Result<()> {
                let tx = conn.unchecked_transaction()?;
                if upsert(&tx, window_kind, false)? > 0 {
                    tx.execute(
                        &format!(
                            "DELETE FROM {ACCOUNT_LIMITS_TABLE}
                             WHERE account_key = ?1 AND window_kind = ?2 AND estimated = 1
                               AND updated_at_ms <= ?3"
                        ),
                        params![account_key, estimate_row, observed_at_ms],
                    )?;
                }
                tx.commit()
            };
            logged(report(), "record_account_limit", account_key);
        }
        prune(&conn, observed_at_ms);
        self.bump_revision();
    }

    /// Record that `account_key` cannot authenticate until `unusable_until_ms`. The later
    /// deadline wins, so replaying one startup error does not extend it. A login failure is not a
    /// limit report: it has its own row and orders nothing.
    pub fn record_account_unusable(
        &self,
        account_key: &str,
        unusable_until_ms: i64,
        observed_at_ms: i64,
    ) {
        let conn = self.conn();
        logged(
            conn.execute(
                &format!(
                    "INSERT INTO {ACCOUNT_LIMITS_TABLE}
                        (account_key, window_kind, unusable_until_ms, updated_at_ms)
                     VALUES (?1, ?2, ?3, 0)
                     ON CONFLICT(account_key, window_kind) DO UPDATE SET
                        unusable_until_ms = MAX(unusable_until_ms, excluded.unusable_until_ms)"
                ),
                params![account_key, LOGIN_ROW, unusable_until_ms],
            ),
            "record_account_unusable",
            account_key,
        );
        prune(&conn, observed_at_ms);
        self.bump_revision();
    }

    /// Record that a turn finished on `account_key` at `at_ms` without hitting a limit: every
    /// limit observed before then on a window that covers all models is over. A model's own
    /// window (`seven_day_opus`) may still hold for that model. The rows stay, ended at `at_ms`,
    /// so replaying an older report cannot bring its deadline back.
    pub fn record_account_success(&self, account_key: &str, at_ms: i64) {
        let conn = self.conn();
        let ended = logged(
            conn.execute(
                &format!(
                    "UPDATE {ACCOUNT_LIMITS_TABLE}
                     SET limited_until_ms = 0, updated_at_ms = ?2
                     WHERE account_key = ?1 AND window_kind != ?3
                       AND window_kind NOT LIKE 'five\\_hour\\_%' ESCAPE '\\'
                       AND window_kind NOT LIKE 'seven\\_day\\_%' ESCAPE '\\'
                       AND updated_at_ms < ?2 AND limited_until_ms > ?2"
                ),
                params![account_key, at_ms, LOGIN_ROW],
            ),
            "record_account_success",
            account_key,
        );
        if ended.is_some_and(|rows| rows > 0) {
            self.bump_revision();
        }
    }

    /// Accounts holding a limit in force at `now_ms`.
    pub fn limited_accounts(&self, now_ms: i64) -> Vec<String> {
        let conn = self.conn();
        let keys = conn
            .prepare(&format!(
                "SELECT DISTINCT account_key FROM {ACCOUNT_LIMITS_TABLE}
                 WHERE limited_until_ms > ?1"
            ))
            .and_then(|mut statement| {
                statement
                    .query_map(params![now_ms], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()
            });
        logged(keys, "limited_accounts", "").unwrap_or_default()
    }

    /// The stored state of `account_key`, `None` for an account never seen, or the lookup's
    /// error: a failed read says nothing about the account and must not read as headroom.
    pub fn account_state_checked(
        &self,
        account_key: &str,
    ) -> rusqlite::Result<Option<AccountState>> {
        let conn = self.conn();
        let mut statement = conn.prepare(&format!(
            "SELECT window_kind, limited_until_ms, unusable_until_ms, estimated, updated_at_ms
             FROM {ACCOUNT_LIMITS_TABLE} WHERE account_key = ?1"
        ))?;
        let rows = statement.query_map(params![account_key], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, bool>(3)?,
                row.get::<_, i64>(4)?,
            ))
        })?;
        let mut state = AccountState::default();
        let mut seen = false;
        for row in rows {
            let (kind, until_ms, unusable_until_ms, estimated, observed_at_ms) = row?;
            seen = true;
            state.unusable_until_ms = state.unusable_until_ms.max(unusable_until_ms);
            if kind != LOGIN_ROW {
                state.windows.push(WindowLimit {
                    kind: kind
                        .strip_suffix(ESTIMATE_SUFFIX)
                        .unwrap_or(&kind)
                        .to_string(),
                    until_ms,
                    estimated,
                    observed_at_ms,
                });
            }
        }
        Ok(seen.then_some(state))
    }

    /// The stored state of `account_key`, or `None` for an account never seen or a failed read.
    pub fn account_state(&self, account_key: &str) -> Option<AccountState> {
        logged(
            self.account_state_checked(account_key),
            "account_state",
            account_key,
        )
        .flatten()
    }
}

fn prune(conn: &rusqlite::Connection, now_ms: i64) {
    logged(
        conn.execute(
            &format!(
                "DELETE FROM {ACCOUNT_LIMITS_TABLE}
                 WHERE updated_at_ms < ?1 AND limited_until_ms <= ?2 AND unusable_until_ms <= ?2"
            ),
            params![now_ms - ACCOUNT_STATE_RETENTION_MS, now_ms],
        ),
        "prune account limits",
        "",
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: i64 = 3_600_000;
    const WEEK: i64 = 7 * 24 * HOUR;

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

    fn until(store: &EventStore, key: &str, kind: &str) -> Option<i64> {
        store
            .account_state(key)
            .and_then(|state| state.window(kind).map(|window| window.until_ms))
    }

    #[test]
    fn limit_state_is_idempotent_and_newer_reports_win() {
        let (_dir, store) = store();
        assert_eq!(store.account_state("/a"), None);

        store.record_account_limit("/a", 5_000, "usage", 1_000, false);
        store.record_account_limit("/a", 5_000, "usage", 1_000, false);
        let state = store.account_state("/a").unwrap();
        assert_eq!(until(&store, "/a", "usage"), Some(5_000));
        assert!(!state.has_headroom(4_999) && state.has_headroom(5_000));

        // A late report of an older park must not shorten the newer one.
        store.record_account_limit("/a", 2_000, "usage", 500, false);
        assert_eq!(until(&store, "/a", "usage"), Some(5_000));
        // A newer park of the same window replaces it, even with an earlier reset.
        store.record_account_limit("/a", 3_000, "usage", 2_000, false);
        assert_eq!(until(&store, "/a", "usage"), Some(3_000));
    }

    /// The weekly reset was reported with a date. A later park on the same account that
    /// carried none only has an estimate (the 1h doubling schedule), which is its own window's.
    #[test]
    fn an_estimated_deadline_never_shortens_a_dated_one() {
        let (_dir, store) = store();
        store.record_account_limit("/a", WEEK, "weekly", 1_000, false);

        store.record_account_limit("/a", 4 * HOUR, "usage", 2_000, true);
        let state = store.account_state("/a").unwrap();
        assert!(
            !state.has_headroom(5 * HOUR),
            "the weekly window still holds"
        );
        assert_eq!(until(&store, "/a", "weekly"), Some(WEEK));

        // Within one window an estimate never replaces a reported deadline still in force.
        store.record_account_limit("/a", 2 * HOUR, "weekly", 3_000, true);
        assert_eq!(until(&store, "/a", "weekly"), Some(WEEK));
        // Once the dated deadline has passed an estimate is a fresh limit again.
        store.record_account_limit("/a", WEEK + HOUR, "weekly", WEEK + 1_000, true);
        assert_eq!(until(&store, "/a", "weekly"), Some(WEEK + HOUR));
        // A newer dated report wins over an estimate.
        store.record_account_limit("/a", 2 * WEEK, "weekly", WEEK + 2_000, false);
        assert_eq!(until(&store, "/a", "weekly"), Some(2 * WEEK));
        // An estimate stays replaceable by another estimate.
        store.record_account_limit("/b", 100, "usage", 10, true);
        store.record_account_limit("/b", 50, "usage", 20, true);
        assert_eq!(until(&store, "/b", "usage"), Some(50));
    }

    fn insert_estimate(store: &EventStore, key: &str, kind: &str, until: i64, at: i64) {
        store
            .conn()
            .execute(
                &format!(
                    "INSERT INTO {ACCOUNT_LIMITS_TABLE}
                        (account_key, window_kind, limited_until_ms, updated_at_ms, estimated)
                     VALUES (?1, ?2, ?3, ?4, 1)"
                ),
                params![key, kind, until, at],
            )
            .unwrap();
    }

    /// A failed estimate write leaves what was stored: nothing is deleted unless its replacement
    /// was persisted, or the account would look free.
    #[test]
    fn a_failed_estimate_write_keeps_the_stored_evidence() {
        let (_dir, store) = store();
        insert_estimate(&store, "/a", "weekly", 5 * HOUR, 100);
        store
            .conn()
            .execute_batch(&format!(
                "CREATE TRIGGER refuse_estimates BEFORE INSERT ON {ACCOUNT_LIMITS_TABLE}
                 WHEN NEW.window_kind LIKE '%{ESTIMATE_SUFFIX}'
                 BEGIN SELECT RAISE(ABORT, 'refused'); END;"
            ))
            .unwrap();

        store.record_account_limit("/a", 6 * HOUR, "weekly", 200, true);

        let state = store.account_state("/a").unwrap();
        assert_eq!(until(&store, "/a", "weekly"), Some(5 * HOUR));
        assert!(!state.has_headroom(4 * HOUR), "the account is still held");
    }

    #[test]
    fn unusable_state_expires_and_keeps_the_later_deadline() {
        let (_dir, store) = store();
        store.record_account_unusable("/b", 9_000, 1_000);
        store.record_account_unusable("/b", 4_000, 1_500);
        let state = store.account_state("/b").unwrap();
        assert_eq!(state.unusable_until_ms, 9_000);
        assert!(state.windows.is_empty());
        assert!(!state.has_headroom(8_999));
        assert!(state.has_headroom(9_000), "the entry expires by itself");
    }

    /// Opening an older database adds the table without losing events.
    #[test]
    fn a_database_without_the_table_is_upgraded_on_open() {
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
                    prompt_response: None,
                },
                &crate::acp::event_sender::EventMetadata::history(),
            )
            .unwrap();
        store
            .conn()
            .execute_batch(&format!("DROP TABLE {ACCOUNT_LIMITS_TABLE};"))
            .unwrap();
        drop(store);

        let reopened = EventStore::open(&path, 100, std::sync::Arc::default()).unwrap();
        assert_eq!(
            reopened.highest_seq("s-1").unwrap(),
            1,
            "existing events survive"
        );
        reopened.record_account_limit("/a", 10, "usage", 5, false);
        assert!(reopened.account_state("/a").is_some());
        drop(reopened);
        let again = EventStore::open(&path, 100, std::sync::Arc::default()).unwrap();
        assert!(again.account_state("/a").is_some());
    }
}
