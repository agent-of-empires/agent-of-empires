//! Plugin-scoped idempotency keys for `sessions.message.send`: a key is delivered at most once.
//! A repeat waits on a delivery still in flight, and a finished one is replayed from the
//! `plugin_events.db` table for [`KEY_TTL`], so it survives a daemon restart. A key whose write
//! failed is held in memory and written again on a repeat of that key or the next finished
//! key; a restart before that write succeeds loses it.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::watch;

use aoe_plugin_api::session::MessageSendResponse;

use crate::plugin::host_api::DispatchError;
use crate::plugin::protocol::codes;

pub(crate) const MAX_KEY_BYTES: usize = 200;
pub(crate) const KEY_TTL: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

pub(crate) type Outcome = Result<MessageSendResponse, DispatchError>;

type Done = watch::Receiver<Option<Arc<Stored>>>;

/// A finished delivery as the first caller saw it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Stored {
    Ok(MessageSendResponse),
    Err {
        code: i64,
        message: String,
        data: Option<Value>,
    },
}

impl Stored {
    fn of(outcome: &Outcome) -> Self {
        match outcome {
            Ok(response) => Self::Ok(response.clone()),
            Err(e) => Self::Err {
                code: e.code,
                message: e.message.clone(),
                data: e.data.clone(),
            },
        }
    }

    /// The outcome a repeat answers with, marked `replayed`.
    pub(crate) fn replay(&self) -> Outcome {
        match self {
            Self::Ok(response) => Ok(MessageSendResponse {
                replayed: true,
                ..response.clone()
            }),
            Self::Err {
                code,
                message,
                data,
            } => {
                let mut data = match data {
                    Some(Value::Object(map)) => map.clone(),
                    _ => serde_json::Map::new(),
                };
                data.insert("replayed".into(), Value::Bool(true));
                Err(DispatchError {
                    code: *code,
                    message: message.clone(),
                    data: Some(Value::Object(data)),
                })
            }
        }
    }
}

pub(crate) enum Claim {
    /// No delivery under this key yet: the caller delivers and hands the outcome to `finish`.
    New(Pending),
    /// The first delivery is still running.
    Wait(Done),
    /// The first delivery finished.
    Replay(Stored),
}

pub struct MessageKeys {
    inner: Mutex<Inner>,
}

type Scope = (String, String);

struct Inner {
    conn: Connection,
    in_flight: HashMap<Scope, (String, Done)>,
    unsaved: HashMap<Scope, Finished>,
}

struct Finished {
    fingerprint: String,
    stored: Stored,
    at: i64,
}

impl MessageKeys {
    pub(crate) fn open(plugin_events_db: &Path) -> Result<Arc<Self>> {
        let schema = crate::events::Schema::new("plugin_automation_audit")?;
        let conn = crate::events::open(plugin_events_db, &schema)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .context("set busy timeout")?;
        create_table(&conn)?;
        Ok(Arc::new(Self {
            inner: Mutex::new(Inner {
                conn,
                in_flight: HashMap::new(),
                unsaved: HashMap::new(),
            }),
        }))
    }

    /// Settles what a call under `key` does. The same key with another session or message is
    /// `idempotency_conflict`.
    pub(crate) fn claim(
        self: &Arc<Self>,
        plugin_id: &str,
        key: &str,
        session_id: &str,
        message: &str,
    ) -> Result<Claim, DispatchError> {
        self.claim_at(plugin_id, key, session_id, message, now_ms())
    }

    fn claim_at(
        self: &Arc<Self>,
        plugin_id: &str,
        key: &str,
        session_id: &str,
        message: &str,
        now: i64,
    ) -> Result<Claim, DispatchError> {
        let fingerprint = fingerprint(session_id, message);
        let scope = (plugin_id.to_string(), key.to_string());
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((prior, done)) = inner.in_flight.get(&scope) {
            return if *prior == fingerprint {
                Ok(Claim::Wait(done.clone()))
            } else {
                Err(conflict())
            };
        }
        if let Some(kept) = inner.unsaved.get(&scope).filter(|k| k.at > now - ttl_ms()) {
            if kept.fingerprint != fingerprint {
                return Err(conflict());
            }
            let stored = kept.stored.clone();
            inner.write_held(&scope, now);
            return Ok(Claim::Replay(stored));
        }
        let row = inner
            .conn
            .query_row(
                "SELECT fingerprint, outcome FROM plugin_message_keys
                 WHERE plugin_id = ?1 AND key = ?2 AND finished_at > ?3",
                rusqlite::params![plugin_id, key, now - ttl_ms()],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()
            .map_err(|e| DispatchError::internal(format!("message key read failed: {e}")))?;
        if let Some((prior, outcome)) = row {
            if prior != fingerprint {
                return Err(conflict());
            }
            let stored = serde_json::from_str(&outcome)
                .map_err(|e| DispatchError::internal(format!("message key decode failed: {e}")))?;
            return Ok(Claim::Replay(stored));
        }
        let (tx, rx) = watch::channel(None);
        inner
            .in_flight
            .insert(scope.clone(), (fingerprint.clone(), rx));
        Ok(Claim::New(Pending {
            keys: Arc::clone(self),
            scope,
            fingerprint,
            tx: Some(tx),
        }))
    }

    /// Keeps the outcome when the session took the message, else frees the key.
    fn finish_at(&self, pending: &mut Pending, stored: Stored, taken: bool, now: i64) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if taken {
            let finished = Finished {
                fingerprint: pending.fingerprint.clone(),
                stored: stored.clone(),
                at: now,
            };
            inner.unsaved.insert(pending.scope.clone(), finished);
            inner.write_unsaved(now);
        }
        inner.in_flight.remove(&pending.scope);
        if let Some(tx) = pending.tx.take() {
            tx.send_replace(Some(Arc::new(stored)));
        }
    }
}

impl Inner {
    fn write_unsaved(&mut self, now: i64) {
        let Self { conn, unsaved, .. } = self;
        unsaved.retain(|scope, finished| {
            if finished.at <= now - ttl_ms() {
                return false;
            }
            match persist(conn, scope, finished, now) {
                Ok(()) => false,
                Err(e) => {
                    warn_held(scope, &e);
                    true
                }
            }
        });
    }

    /// Retries only `scope`'s held key, so a repeat waits on one write at most.
    fn write_held(&mut self, scope: &Scope, now: i64) {
        let Some(finished) = self.unsaved.get(scope) else {
            return;
        };
        match persist(&self.conn, scope, finished, now) {
            Ok(()) => {
                self.unsaved.remove(scope);
            }
            Err(e) => warn_held(scope, &e),
        }
    }
}

fn warn_held(scope: &Scope, e: &anyhow::Error) {
    tracing::warn!(
        target: "plugin.automation",
        plugin = %scope.0,
        "message key write failed, held in memory until a later write: {e:#}"
    );
}

fn create_table(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS plugin_message_keys (
             plugin_id   TEXT    NOT NULL,
             key         TEXT    NOT NULL,
             fingerprint TEXT    NOT NULL,
             outcome     TEXT    NOT NULL,
             finished_at INTEGER NOT NULL,
             PRIMARY KEY (plugin_id, key)
         );
         CREATE INDEX IF NOT EXISTS idx_plugin_message_keys_finished_at
             ON plugin_message_keys(finished_at);",
    )
    .context("create plugin_message_keys table")
}

fn persist(conn: &Connection, scope: &Scope, finished: &Finished, now: i64) -> Result<()> {
    conn.execute(
        "DELETE FROM plugin_message_keys WHERE finished_at <= ?1",
        [now - ttl_ms()],
    )?;
    conn.execute(
        "INSERT OR REPLACE INTO plugin_message_keys
             (plugin_id, key, fingerprint, outcome, finished_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        rusqlite::params![
            scope.0,
            scope.1,
            finished.fingerprint,
            serde_json::to_string(&finished.stored)?,
            finished.at
        ],
    )?;
    Ok(())
}

/// A claimed key whose delivery has not finished. Dropped unfinished (a panicked delivery), it
/// frees the key unrecorded, and a repeat delivers again.
pub(crate) struct Pending {
    keys: Arc<MessageKeys>,
    scope: (String, String),
    fingerprint: String,
    tx: Option<watch::Sender<Option<Arc<Stored>>>>,
}

impl Pending {
    /// `taken`: the session has the message (delivered, published, typed or queued), so a
    /// repeat must not deliver it again even when `outcome` is an error.
    pub(crate) fn finish(mut self, outcome: &Outcome, taken: bool) {
        let keys = Arc::clone(&self.keys);
        keys.finish_at(&mut self, Stored::of(outcome), taken, now_ms());
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        if self.tx.is_some() {
            let mut inner = self.keys.inner.lock().unwrap_or_else(|p| p.into_inner());
            inner.in_flight.remove(&self.scope);
        }
    }
}

/// Waits up to `deadline` for the first delivery under the key and replays its outcome.
pub(crate) async fn wait_replay(mut done: Done, deadline: std::time::Duration) -> Outcome {
    match tokio::time::timeout(deadline, done.wait_for(Option::is_some)).await {
        Ok(Ok(stored)) => stored.as_ref().expect("waited for Some").replay(),
        Ok(Err(_)) => Err(DispatchError::internal(
            "the first delivery under this idempotency_key failed; its outcome is unknown",
        )),
        Err(_) => Err(crate::plugin::session_api::delivery_timeout()),
    }
}

pub(crate) fn validate_key(key: &str) -> Result<(), DispatchError> {
    if key.is_empty() || key.len() > MAX_KEY_BYTES || key.chars().any(char::is_control) {
        return Err(DispatchError::with_kind(
            codes::INVALID_PARAMS,
            "idempotency_key_invalid",
            format!(
                "idempotency_key must be 1 to {MAX_KEY_BYTES} bytes without control characters"
            ),
        ));
    }
    Ok(())
}

fn conflict() -> DispatchError {
    DispatchError::with_kind(
        codes::CONFLICT,
        "idempotency_conflict",
        "idempotency_key was already used for another session or message",
    )
}

fn fingerprint(session_id: &str, message: &str) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write;
    let mut hasher = Sha256::new();
    for field in [session_id, message] {
        hasher.update((field.len() as u64).to_le_bytes());
        hasher.update(field.as_bytes());
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn now_ms() -> i64 {
    crate::time::Timestamp::now().as_millis()
}

fn ttl_ms() -> i64 {
    KEY_TTL.as_millis() as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    use aoe_plugin_api::session::MessageDisposition;

    fn sent() -> Outcome {
        Ok(MessageSendResponse {
            disposition: MessageDisposition::Sent,
            revived: false,
            replayed: false,
        })
    }

    fn new(claim: Result<Claim, DispatchError>) -> Pending {
        match claim.expect("claim") {
            Claim::New(pending) => pending,
            _ => panic!("expected a new claim"),
        }
    }

    fn replay(claim: Result<Claim, DispatchError>) -> Outcome {
        match claim.expect("claim") {
            Claim::Replay(stored) => stored.replay(),
            _ => panic!("expected a replay"),
        }
    }

    fn kind(e: &DispatchError) -> &str {
        e.data
            .as_ref()
            .and_then(|d| d.get("kind"))
            .and_then(Value::as_str)
            .unwrap_or_default()
    }

    #[test]
    fn a_finished_key_replays_across_reopen_until_it_expires() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("plugin_events.db");
        let t0 = 1_000_000_000_000;
        {
            let keys = MessageKeys::open(&db).unwrap();
            let mut pending = new(keys.claim_at("p", "k", "s", "hi", t0));
            keys.finish_at(&mut pending, Stored::of(&sent()), true, t0);
        }
        let keys = MessageKeys::open(&db).unwrap();
        let out = replay(keys.claim_at("p", "k", "s", "hi", t0 + 1)).expect("replayed ok");
        assert!(out.replayed);
        assert_eq!(out.disposition, MessageDisposition::Sent);
        let err = keys
            .claim_at("p", "k", "s", "other", t0 + 1)
            .err()
            .expect("another message under the key");
        assert_eq!(kind(&err), "idempotency_conflict");
        new(keys.claim_at("q", "k", "s", "hi", t0 + 1));
        new(keys.claim_at("p", "k", "s", "hi", t0 + ttl_ms() + 1));
    }

    #[test]
    fn only_a_taken_message_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let keys = MessageKeys::open(&dir.path().join("e.db")).unwrap();
        let t0 = 1_000_000_000_000;
        let error = DispatchError::with_kind(codes::SERVICE_UNAVAILABLE, "worker_not_ready", "x");
        let mut pending = new(keys.claim_at("p", "refused", "s", "hi", t0));
        keys.finish_at(&mut pending, Stored::of(&Err(error.clone())), false, t0);
        drop(pending);
        new(keys.claim_at("p", "refused", "s", "hi", t0));

        let mut pending = new(keys.claim_at("p", "published", "s", "hi", t0));
        keys.finish_at(&mut pending, Stored::of(&Err(error)), true, t0);
        let err = replay(keys.claim_at("p", "published", "s", "hi", t0))
            .expect_err("an error after the session took the message");
        assert_eq!(kind(&err), "worker_not_ready");
        assert_eq!(err.data.unwrap()["replayed"], true);
    }

    #[test]
    fn a_repeat_writes_only_its_own_held_key() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("e.db");
        let t0 = 1_000_000_000_000;
        let keys = MessageKeys::open(&db).unwrap();
        let mut a = new(keys.claim_at("p", "a", "s", "hi", t0));
        let mut b = new(keys.claim_at("p", "b", "s", "hi", t0));
        keys.inner
            .lock()
            .unwrap()
            .conn
            .execute_batch("DROP TABLE plugin_message_keys")
            .unwrap();
        keys.finish_at(&mut a, Stored::of(&sent()), true, t0);
        keys.finish_at(&mut b, Stored::of(&sent()), true, t0);
        create_table(&keys.inner.lock().unwrap().conn).unwrap();
        let out = replay(keys.claim_at("p", "a", "s", "hi", t0 + 1)).expect("held in memory");
        assert!(out.replayed);
        let held: Vec<String> = keys
            .inner
            .lock()
            .unwrap()
            .unsaved
            .keys()
            .map(|(_, key)| key.clone())
            .collect();
        assert_eq!(
            held,
            vec!["b".to_string()],
            "only the repeated key is written"
        );
        drop(keys);
        let keys = MessageKeys::open(&db).unwrap();
        replay(keys.claim_at("p", "a", "s", "hi", t0 + 2)).expect("written by the repeat");
    }

    #[tokio::test]
    async fn a_repeat_waits_on_the_delivery_in_flight() {
        let dir = tempfile::tempdir().unwrap();
        let keys = MessageKeys::open(&dir.path().join("e.db")).unwrap();
        let pending = new(keys.claim("p", "k", "s", "hi"));
        let Claim::Wait(done) = keys.claim("p", "k", "s", "hi").unwrap() else {
            panic!("a repeat in flight waits");
        };
        let err = keys
            .claim("p", "k", "s", "other")
            .err()
            .expect("conflict in flight");
        assert_eq!(kind(&err), "idempotency_conflict");
        let timeout = wait_replay(done.clone(), std::time::Duration::from_millis(1))
            .await
            .expect_err("still running");
        assert_eq!(kind(&timeout), "delivery_timeout");
        pending.finish(&sent(), true);
        let out = wait_replay(done, std::time::Duration::from_secs(5))
            .await
            .expect("the first outcome");
        assert!(out.replayed);
    }

    #[tokio::test]
    async fn a_dropped_delivery_frees_its_key() {
        let dir = tempfile::tempdir().unwrap();
        let keys = MessageKeys::open(&dir.path().join("e.db")).unwrap();
        let pending = new(keys.claim("p", "k", "s", "hi"));
        let Claim::Wait(done) = keys.claim("p", "k", "s", "hi").unwrap() else {
            panic!("a repeat in flight waits");
        };
        drop(pending);
        let err = wait_replay(done, std::time::Duration::from_secs(5))
            .await
            .expect_err("unknown outcome");
        assert_eq!(err.code, codes::INTERNAL_ERROR);
        new(keys.claim("p", "k", "s", "hi"));
    }

    #[test]
    fn keys_are_bounded() {
        let at_limit = "x".repeat(MAX_KEY_BYTES);
        let over = "x".repeat(MAX_KEY_BYTES + 1);
        for (key, ok) in [
            ("", false),
            ("job@2026-12-12T03:00:00Z", true),
            (at_limit.as_str(), true),
            (over.as_str(), false),
            ("a\nb", false),
        ] {
            assert_eq!(validate_key(key).is_ok(), ok, "{key:?}");
        }
    }
}
