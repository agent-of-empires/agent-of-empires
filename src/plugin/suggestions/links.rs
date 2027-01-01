//! The primary link between a suggestion and the Session started from it.
//!
//! One row per item, so the database refuses a second primary. A start claims
//! the row under the Session id before it provisions and settles it afterwards.
//! A pending claim is only honoured while its start is in this process's
//! in-flight set, so a crash cannot strand one, however long a create runs.

use super::*;
use std::sync::Mutex;

static STARTING: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Keeps a Session id in the in-flight set until the start settles or is dropped.
pub struct Starting(String);

/// Marks `session_id` as being provisioned by this process.
pub fn mark_starting(session_id: &str) -> Starting {
    STARTING
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .push(session_id.to_owned());
    Starting(session_id.to_owned())
}

impl Drop for Starting {
    fn drop(&mut self) {
        let mut starting = STARTING.lock().unwrap_or_else(|p| p.into_inner());
        starting.retain(|id| *id != self.0);
    }
}

pub fn is_starting(session_id: &str) -> bool {
    STARTING
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .any(|id| id == session_id)
}

/// How the Session behind a link was started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartedVia {
    /// `POST /api/suggestions/start`: the preset's own prompt, agent and project.
    /// Holds the exact prompt it sent, so a preset edited later cannot change it.
    Start(Option<String>),
    /// A create carrying a suggestion, from "Start with changes".
    Wizard,
}

impl StartedVia {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Start(_) => "start",
            Self::Wizard => "wizard",
        }
    }

    /// The prompt a Start sent; none for the wizard.
    pub fn prompt(&self) -> Option<&str> {
        match self {
            Self::Start(prompt) => prompt.as_deref(),
            Self::Wizard => None,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Claim {
    Won,
    /// A live Session already holds the link.
    Session(String),
    /// Another start is still provisioning this Session.
    Starting(String),
    /// The auto-start attempt no longer names the item being started.
    Stale,
}

/// Where an auto-started Session came from: the kind that asked for it, and
/// the Project path it was admitted under, which is what its limit counts.
#[derive(Clone, Debug)]
pub struct AutoOrigin {
    pub criterion: String,
    pub project_path: String,
    /// The auto-start attempt row that authorized this start, compared with
    /// the item it names inside the link claim so a rename swap cannot start
    /// another item under the wrong attempt.
    pub attempt: Option<i64>,
    /// The trigger hash of the occurrence the sweep selected, compared with
    /// the live item at claim and start so a publish cannot swap in another
    /// occurrence under the same attempt.
    pub occurrence: Option<String>,
}

/// The Session a create claims a link for, and how it came to exist.
pub struct Start<'a> {
    /// Named before the Session is created.
    pub session_id: &'a str,
    pub via: StartedVia,
    /// `None` for a Session a user started.
    pub auto_start: Option<&'a AutoOrigin>,
}

/// The displayed occurrence, and whether a human-facing surface requested it.
pub struct StartGuard<'a> {
    pub trigger: Option<&'a str>,
    pub manual: bool,
}

/// Claims the primary link of an item for `start`'s Session. A link is taken
/// over when its Session is not `is_live` (trashed or gone; asked inside the
/// claim, so the answer is not older than the row) and its claim is no longer in
/// flight.
pub fn claim_link(
    conn: &Connection,
    profile: &str,
    provider_id: &str,
    item_id: &str,
    start: Start<'_>,
    is_live: &dyn Fn(&str) -> bool,
) -> rusqlite::Result<Claim> {
    claim_link_with_trigger(
        conn,
        profile,
        provider_id,
        item_id,
        start,
        StartGuard {
            trigger: None,
            manual: true,
        },
        is_live,
    )
}

/// A grouped item can only be started manually with the occurrence the client saw.
/// Flat clients retain the legacy behavior when they omit the trigger.
pub fn claim_link_with_trigger(
    conn: &Connection,
    profile: &str,
    provider_id: &str,
    item_id: &str,
    start: Start<'_>,
    guard: StartGuard<'_>,
    is_live: &dyn Fn(&str) -> bool,
) -> rusqlite::Result<Claim> {
    let Start {
        session_id,
        via,
        auto_start,
    } = start;
    let tx = conn.unchecked_transaction()?;
    // Re-read publication inside the transaction: a rename can retire this id
    // after the caller's earlier check, so a claim on it would start a second
    // Session for the renamed item.
    let live = match providers().into_iter().find(|p| p.id == provider_id) {
        Some(provider) => live_occurrence(&tx, profile, &provider, item_id)?,
        None => stored_occurrence(&tx, profile, provider_id, item_id)?,
    };
    let Some((criterion, trigger)) = live else {
        return Ok(Claim::Stale);
    };
    let grouped = is_grouped(&tx, profile, provider_id, item_id)?;
    if guard.trigger.is_some_and(|expected| expected != trigger)
        || grouped && (auto_start.is_some() || !guard.manual || guard.trigger.is_none())
    {
        return Ok(Claim::Stale);
    }
    if let Some(origin) = auto_start {
        if let Some(expected) = origin.occurrence.as_deref() {
            if (criterion.as_str(), trigger.as_str()) != (origin.criterion.as_str(), expected) {
                return Ok(Claim::Stale);
            }
        }
        // A rename can transfer a dismissal onto this item after its attempt
        // was claimed; auto start must not start a dismissed suggestion.
        if table_has_state(&tx, "suggestion_dismissals", profile, provider_id, item_id)? {
            return Ok(Claim::Stale);
        }
    }
    if let Some(attempt) = auto_start.and_then(|origin| origin.attempt) {
        let current: Option<String> = tx
            .query_row(
                "SELECT item_id FROM suggestion_auto_started
                 WHERE profile = ?1 AND provider_id = ?2 AND rowid = ?3",
                params![profile, provider_id, attempt],
                |row| row.get(0),
            )
            .optional()?;
        if current.as_deref() != Some(item_id) {
            return Ok(Claim::Stale);
        }
    }
    let inserted = tx.execute(
        "INSERT OR IGNORE INTO suggestion_links
             (profile, provider_id, item_id, holder, pending, started_via, started_prompt)
         VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6)",
        params![
            profile,
            provider_id,
            item_id,
            session_id,
            via.as_str(),
            via.prompt()
        ],
    )?;
    if inserted == 1 {
        record_auto(&tx, profile, provider_id, item_id, session_id, auto_start)?;
        tx.commit()?;
        return Ok(Claim::Won);
    }
    let (
        mut holder,
        mut pending,
        displaced_holder,
        displaced_pending,
        displaced_started_via,
        displaced_started_prompt,
    ): (
        String,
        bool,
        Option<String>,
        Option<bool>,
        Option<String>,
        Option<String>,
    ) = tx.query_row(
        "SELECT holder, pending, displaced_holder, displaced_pending,
                    displaced_started_via, displaced_started_prompt
             FROM suggestion_links
             WHERE profile = ?1 AND provider_id = ?2 AND item_id = ?3",
        params![profile, provider_id, item_id],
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
    )?;
    // An abandoned claim that displaced a destination link on rename: restore
    // the destination before deciding whether to take over or settle.
    if pending && !is_starting(&holder) && !is_live(&holder) && displaced_holder.is_some() {
        let dh = displaced_holder.clone().unwrap();
        let dp = displaced_pending.unwrap_or(false);
        let dv = displaced_started_via.clone().unwrap_or_default();
        let d_prompt = displaced_started_prompt.clone();
        tx.execute(
            "UPDATE suggestion_links
             SET holder = ?4, pending = ?5, started_via = ?6, started_prompt = ?7,
                 displaced_holder = NULL, displaced_pending = NULL,
                 displaced_started_via = NULL, displaced_started_prompt = NULL
             WHERE profile = ?1 AND provider_id = ?2 AND item_id = ?3",
            params![profile, provider_id, item_id, dh, dp, dv, d_prompt],
        )?;
        holder = dh;
        pending = dp;
    }
    if pending && is_starting(&holder) {
        return Ok(Claim::Starting(holder));
    }
    if is_live(&holder) {
        // A Session that was persisted but whose claim never settled: it is the
        // primary, whatever happened to the process that created it.
        tx.execute(
            "UPDATE suggestion_links SET pending = 0, displaced_holder = NULL,
                    displaced_pending = NULL, displaced_started_via = NULL,
                    displaced_started_prompt = NULL
             WHERE profile = ?1 AND provider_id = ?2 AND item_id = ?3",
            params![profile, provider_id, item_id],
        )?;
        tx.commit()?;
        return Ok(Claim::Session(holder));
    }
    tx.execute(
        "UPDATE suggestion_links
         SET holder = ?4, pending = 1, started_via = ?5, started_prompt = ?6
         WHERE profile = ?1 AND provider_id = ?2 AND item_id = ?3",
        params![
            profile,
            provider_id,
            item_id,
            session_id,
            via.as_str(),
            via.prompt()
        ],
    )?;
    record_auto(&tx, profile, provider_id, item_id, session_id, auto_start)?;
    tx.commit()?;
    Ok(Claim::Won)
}

/// The live occurrence of `id` when its provider is not in the active registry,
/// as with the fixture provider in store tests.
fn stored_occurrence(
    conn: &Connection,
    profile: &str,
    provider_id: &str,
    id: &str,
) -> rusqlite::Result<Option<(String, String)>> {
    let stored: Option<String> = conn
        .query_row(
            "SELECT item_json FROM suggestion_items
             WHERE profile = ?1 AND provider_id = ?2 AND item_id = ?3",
            params![profile, provider_id, id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(stored
        .and_then(|stored| serde_json::from_str::<Suggestion>(&stored).ok())
        .filter(|item| !item.stale)
        .map(|item| (item.criterion.clone(), trigger_hash(&item))))
}

/// Records the Session an auto start made, by its own id: a Session the user
/// started later can take the link over without taking the attribution with it.
fn record_auto(
    tx: &rusqlite::Transaction<'_>,
    profile: &str,
    provider_id: &str,
    item_id: &str,
    session_id: &str,
    auto_start: Option<&AutoOrigin>,
) -> rusqlite::Result<()> {
    let Some(auto_start) = auto_start else {
        return Ok(());
    };
    tx.execute(
        "INSERT OR REPLACE INTO suggestion_auto_sessions
             (session_id, profile, provider_id, item_id, criterion, project_path, pending)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1)",
        params![
            session_id,
            profile,
            provider_id,
            item_id,
            auto_start.criterion,
            auto_start.project_path
        ],
    )?;
    Ok(())
}

/// A primary link: the item, its Session and how that Session was started.
pub struct Link {
    pub provider_id: String,
    pub item_id: String,
    pub session_id: String,
    pub started_via: StartedVia,
}

/// Every primary link of `profile`. A claim still provisioning names a Session
/// that is not recorded yet, so a join to live Sessions drops it. `is_live`
/// answers whether a Session still exists, the same predicate `claim_link`
/// uses, so listing applies the same live-Session decision while recovering
/// an abandoned displaced link.
pub fn links(
    conn: &Connection,
    profile: &str,
    is_live: &dyn Fn(&str) -> bool,
) -> rusqlite::Result<Vec<Link>> {
    // A start that was abandoned (its Starting marker dropped without a
    // release) leaves a row whose claim moved a destination link on rename.
    // Restore that displaced destination so it is not hidden by the dead claim.
    let abandoned: Vec<(String, String)> = conn
        .prepare(
            "SELECT provider_id, item_id FROM suggestion_links
             WHERE profile = ?1 AND pending = 1 AND displaced_holder IS NOT NULL",
        )?
        .query_map([profile], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (provider_id, item_id) in abandoned {
        // The holder column names the abandoned claim; restore only when that
        // claim is no longer in flight.
        let holder: String = conn
            .query_row(
                "SELECT holder FROM suggestion_links
                 WHERE profile = ?1 AND provider_id = ?2 AND item_id = ?3",
                params![profile, provider_id, item_id],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or_default();
        if holder.is_empty() || is_starting(&holder) {
            continue;
        }
        if is_live(&holder) {
            // The incoming Session was persisted but never settled: it is the
            // primary, as `claim_link` decides. Do not restore the displaced
            // destination over it.
            conn.execute(
                "UPDATE suggestion_links SET pending = 0, displaced_holder = NULL,
                        displaced_pending = NULL, displaced_started_via = NULL,
                        displaced_started_prompt = NULL
                 WHERE profile = ?1 AND provider_id = ?2 AND item_id = ?3",
                params![profile, provider_id, item_id],
            )?;
            continue;
        }
        conn.execute(
            "UPDATE suggestion_links
             SET holder = displaced_holder, pending = displaced_pending,
                 started_via = displaced_started_via,
                 started_prompt = displaced_started_prompt,
                 displaced_holder = NULL, displaced_pending = NULL,
                 displaced_started_via = NULL, displaced_started_prompt = NULL
             WHERE profile = ?1 AND provider_id = ?2 AND item_id = ?3
               AND displaced_holder IS NOT NULL",
            params![profile, provider_id, item_id],
        )?;
    }
    conn.prepare(
        "SELECT provider_id, item_id, holder, started_via, started_prompt
         FROM suggestion_links WHERE profile = ?1",
    )?
    .query_map([profile], |row| {
        let via: String = row.get(3)?;
        Ok(Link {
            provider_id: row.get(0)?,
            item_id: row.get(1)?,
            session_id: row.get(2)?,
            started_via: if via == "start" {
                StartedVia::Start(row.get(4)?)
            } else {
                StartedVia::Wizard
            },
        })
    })?
    .collect()
}

/// Marks the claim of `session_id` as a created Session. The Session id,
/// not the item id, names the claim after a rename moved the item.
pub fn settle_link(
    conn: &Connection,
    profile: &str,
    provider_id: &str,
    session_id: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE suggestion_links SET pending = 0, displaced_holder = NULL,
                displaced_pending = NULL, displaced_started_via = NULL,
                displaced_started_prompt = NULL
         WHERE profile = ?1 AND provider_id = ?2 AND holder = ?3",
        params![profile, provider_id, session_id],
    )?;
    conn.execute(
        "UPDATE suggestion_auto_sessions SET pending = 0 WHERE session_id = ?1",
        params![session_id],
    )?;
    Ok(())
}

/// Frees the claim of `session_id` after its start failed, so Try again can take it.
/// A destination link the claim displaced on rename becomes primary again.
pub fn release_link(
    conn: &Connection,
    profile: &str,
    provider_id: &str,
    session_id: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM suggestion_links
         WHERE profile = ?1 AND provider_id = ?2 AND holder = ?3
           AND displaced_holder IS NULL",
        params![profile, provider_id, session_id],
    )?;
    conn.execute(
        "UPDATE suggestion_links
         SET holder = displaced_holder, pending = displaced_pending,
             started_via = displaced_started_via, started_prompt = displaced_started_prompt,
             displaced_holder = NULL, displaced_pending = NULL,
             displaced_started_via = NULL, displaced_started_prompt = NULL
         WHERE profile = ?1 AND provider_id = ?2 AND holder = ?3
           AND displaced_holder IS NOT NULL",
        params![profile, provider_id, session_id],
    )?;
    conn.execute(
        "DELETE FROM suggestion_auto_sessions WHERE session_id = ?1",
        params![session_id],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;

    #[test]
    fn the_database_admits_one_primary_link_per_item() {
        let conn = store();
        publish(&conn, "p", &[item("a", "assigned"), item("b", "assigned")]);
        publish(&conn, "q", &[item("a", "assigned")]);
        let none = |_: &str| false;
        let claim = |session: &str, live: &dyn Fn(&str) -> bool| {
            claim_link(
                &conn,
                "p",
                "acme.github",
                "a",
                Start {
                    session_id: session,
                    via: StartedVia::Start(None),
                    auto_start: None,
                },
                live,
            )
            .unwrap()
        };
        let first = mark_starting("s1");
        assert_eq!(claim("s1", &none), Claim::Won);
        assert_eq!(claim("s2", &none), Claim::Starting("s1".into()));
        settle_link(&conn, "p", "acme.github", "s1").unwrap();
        drop(first);
        let live = |id: &str| id == "s1";
        assert_eq!(claim("s3", &live), Claim::Session("s1".into()));
        // Another item and another profile are independent.
        assert_eq!(
            claim_link(
                &conn,
                "p",
                "acme.github",
                "b",
                Start {
                    session_id: "s4",
                    via: StartedVia::Start(None),
                    auto_start: None,
                },
                &live
            )
            .unwrap(),
            Claim::Won
        );
        assert_eq!(
            claim_link(
                &conn,
                "q",
                "acme.github",
                "a",
                Start {
                    session_id: "s5",
                    via: StartedVia::Start(None),
                    auto_start: None,
                },
                &live
            )
            .unwrap(),
            Claim::Won
        );
        // Trash (or deletion) frees it: the holder is no longer live.
        let sixth = mark_starting("s6");
        assert_eq!(claim("s6", &none), Claim::Won);
        // A failed start releases, and only its own claim.
        release_link(&conn, "p", "acme.github", "s3").unwrap();
        assert_eq!(claim("s7", &none), Claim::Starting("s6".into()));
        release_link(&conn, "p", "acme.github", "s6").unwrap();
        drop(sixth);
        assert_eq!(claim("s8", &none), Claim::Won);
    }

    #[test]
    fn a_claim_stranded_by_a_crash_is_taken_over_and_a_slow_create_is_not() {
        let conn = store();
        publish(&conn, "p", &[item("a", "assigned")]);
        let claim = |session: &str| {
            claim_link(
                &conn,
                "p",
                "acme.github",
                "a",
                Start {
                    session_id: session,
                    via: StartedVia::Start(None),
                    auto_start: None,
                },
                &|_| false,
            )
            .unwrap()
        };
        // A long create is still in flight, however long it has run.
        let slow = mark_starting("slow");
        assert_eq!(claim("slow"), Claim::Won);
        assert_eq!(claim("other"), Claim::Starting("slow".into()));
        // The process dies: nothing is in flight any more, and the row is left.
        drop(slow);
        assert_eq!(claim("after-crash"), Claim::Won, "no timer to wait out");
    }

    #[test]
    fn a_pending_claim_whose_session_was_persisted_is_settled_not_taken_over() {
        let conn = store();
        publish(&conn, "p", &[item("a", "assigned")]);
        let live = |id: &str| id == "made";
        let claim = |session: &str| {
            claim_link(
                &conn,
                "p",
                "acme.github",
                "a",
                Start {
                    session_id: session,
                    via: StartedVia::Wizard,
                    auto_start: None,
                },
                &live,
            )
            .unwrap()
        };
        // The create persisted its Session, then the process died (or the settle
        // failed) before the row left pending.
        let starting = mark_starting("made");
        assert_eq!(claim("made"), Claim::Won);
        drop(starting);
        assert_eq!(claim("dup"), Claim::Session("made".into()));
        let rows = links(&conn, "p", &|_| false).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].session_id, "made");
        assert_eq!(rows[0].started_via, StartedVia::Wizard);
        let pending: bool = conn
            .query_row("SELECT pending FROM suggestion_links", [], |r| r.get(0))
            .unwrap();
        assert!(!pending, "recovery settles the row");
    }

    #[test]
    fn a_claim_refuses_an_attempt_that_moved_to_another_item() {
        let conn = store();
        publish(&conn, "p", &[item("a", "assigned"), item("b", "assigned")]);
        let attempt = claim_auto_attempt(&conn, "p", "acme.github", "a")
            .unwrap()
            .unwrap();
        conn.execute(
            "UPDATE suggestion_auto_started SET item_id = 'b' WHERE rowid = ?1",
            [attempt],
        )
        .unwrap();
        let auto_start = AutoOrigin {
            criterion: "assigned".into(),
            project_path: "/repos/acme".into(),
            attempt: Some(attempt),
            occurrence: None,
        };
        let claim = claim_link(
            &conn,
            "p",
            "acme.github",
            "a",
            Start {
                session_id: "s1",
                via: StartedVia::Start(None),
                auto_start: Some(&auto_start),
            },
            &|_| false,
        )
        .unwrap();
        assert_eq!(claim, Claim::Stale);
        assert!(links(&conn, "p", &|_| false).unwrap().is_empty());
    }

    #[test]
    fn a_claim_refuses_an_occurrence_replaced_after_selection() {
        let conn = store();
        let p = provider();
        publish(&conn, "p", &[item("a", "assigned")]);
        let attempt = claim_auto_attempt(&conn, "p", &p.id, "a").unwrap().unwrap();
        let auto_start = AutoOrigin {
            criterion: "assigned".into(),
            project_path: "/repos/acme".into(),
            attempt: Some(attempt),
            occurrence: Some(trigger_hash(&item("a", "assigned"))),
        };
        let mut changed = item("a", "assigned");
        changed.draft.prompt = "Other".into();
        publish(&conn, "p", &[changed]);
        let claim = claim_link(
            &conn,
            "p",
            &p.id,
            "a",
            Start {
                session_id: "s1",
                via: StartedVia::Start(None),
                auto_start: Some(&auto_start),
            },
            &|_| false,
        )
        .unwrap();
        assert_eq!(claim, Claim::Stale);
        assert!(links(&conn, "p", &|_| false).unwrap().is_empty());
    }

    #[test]
    fn a_failed_start_takes_its_attribution_with_it() {
        let conn = store();
        publish(&conn, "p", &[item("a", "assigned")]);
        let auto_start = AutoOrigin {
            criterion: "assigned".into(),
            project_path: "/repos/acme".into(),
            attempt: None,
            occurrence: None,
        };
        claim_link(
            &conn,
            "p",
            "acme.github",
            "a",
            Start {
                session_id: "s1",
                via: StartedVia::Start(None),
                auto_start: Some(&auto_start),
            },
            &|_| false,
        )
        .unwrap();
        release_link(&conn, "p", "acme.github", "s1").unwrap();
        let pending: i64 = conn
            .query_row("SELECT COUNT(*) FROM suggestion_auto_sessions", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(pending, 0, "no Session holds a slot after a failed create");
    }

    #[test]
    fn a_manual_claim_refuses_an_id_retired_by_a_rename() {
        let conn = store();
        publish(&conn, "p", &[item("old", "assigned")]);
        let mut moved = item("new", "assigned");
        moved.previous_ids = vec!["old".into()];
        publish(&conn, "p", &[moved]);
        let claim = claim_link(
            &conn,
            "p",
            "acme.github",
            "old",
            Start {
                session_id: "s1",
                via: StartedVia::Start(None),
                auto_start: None,
            },
            &|_| false,
        )
        .unwrap();
        assert_eq!(claim, Claim::Stale);
        assert!(links(&conn, "p", &|_| false).unwrap().is_empty());
    }

    #[test]
    fn an_auto_claim_refuses_a_dismissal_moved_onto_the_item_by_a_rename() {
        let conn = store();
        let p = provider();
        publish(
            &conn,
            "p",
            &[item("old", "assigned"), item("new", "assigned")],
        );
        assert!(set_dismissed(&conn, "p", &p, "old", true, DismissScope::Item, None).unwrap());
        let attempt = claim_auto_attempt(&conn, "p", "acme.github", "new")
            .unwrap()
            .unwrap();
        let mut moved = item("new", "assigned");
        moved.previous_ids = vec!["old".into()];
        publish(&conn, "p", &[moved]);
        let auto_start = AutoOrigin {
            criterion: "assigned".into(),
            project_path: "/repos/acme".into(),
            attempt: Some(attempt),
            occurrence: Some(trigger_hash(&item("new", "assigned"))),
        };
        let claim = claim_link(
            &conn,
            "p",
            "acme.github",
            "new",
            Start {
                session_id: "s1",
                via: StartedVia::Start(None),
                auto_start: Some(&auto_start),
            },
            &|_| false,
        )
        .unwrap();
        assert_eq!(claim, Claim::Stale);
        assert!(links(&conn, "p", &|_| false).unwrap().is_empty());
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM suggestion_auto_sessions", [], |r| r
                .get::<_, i64>(
                0
            ))
            .unwrap(),
            0
        );
    }

    #[test]
    fn a_rename_keeps_an_in_progress_claim_over_the_destination_link() {
        let conn = store();
        publish(&conn, "p", &[item("a", "assigned"), item("b", "assigned")]);
        let none = |_: &str| false;
        claim_link(
            &conn,
            "p",
            "acme.github",
            "b",
            Start {
                session_id: "sB",
                via: StartedVia::Wizard,
                auto_start: None,
            },
            &none,
        )
        .unwrap();
        settle_link(&conn, "p", "acme.github", "sB").unwrap();
        let starting = mark_starting("sA");
        assert_eq!(
            claim_link(
                &conn,
                "p",
                "acme.github",
                "a",
                Start {
                    session_id: "sA",
                    via: StartedVia::Start(None),
                    auto_start: None,
                },
                &none,
            )
            .unwrap(),
            Claim::Won
        );
        let mut moved = item("b", "assigned");
        moved.previous_ids = vec!["a".into()];
        publish(&conn, "p", &[moved]);
        let rows = links(&conn, "p", &|_| false).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            (rows[0].item_id.as_str(), rows[0].session_id.as_str()),
            ("b", "sA")
        );
        settle_link(&conn, "p", "acme.github", "sA").unwrap();
        let pending: bool = conn
            .query_row("SELECT pending FROM suggestion_links", [], |r| r.get(0))
            .unwrap();
        assert!(!pending, "the renamed claim still settles by its Session");
        drop(starting);
    }

    #[test]
    fn a_failed_renamed_claim_restores_the_displaced_destination_link() {
        let conn = store();
        publish(&conn, "p", &[item("a", "assigned"), item("b", "assigned")]);
        let none = |_: &str| false;
        claim_link(
            &conn,
            "p",
            "acme.github",
            "b",
            Start {
                session_id: "held",
                via: StartedVia::Start(Some("old prompt".into())),
                auto_start: None,
            },
            &none,
        )
        .unwrap();
        settle_link(&conn, "p", "acme.github", "held").unwrap();
        let starting = mark_starting("incoming");
        assert_eq!(
            claim_link(
                &conn,
                "p",
                "acme.github",
                "a",
                Start {
                    session_id: "incoming",
                    via: StartedVia::Wizard,
                    auto_start: None,
                },
                &none,
            )
            .unwrap(),
            Claim::Won
        );
        let mut moved = item("b", "assigned");
        moved.previous_ids = vec!["a".into()];
        publish(&conn, "p", &[moved]);
        release_link(&conn, "p", "acme.github", "incoming").unwrap();
        let rows = links(&conn, "p", &|_| false).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            (rows[0].item_id.as_str(), rows[0].session_id.as_str()),
            ("b", "held")
        );
        assert_eq!(
            rows[0].started_via,
            StartedVia::Start(Some("old prompt".into()))
        );
        let pending: bool = conn
            .query_row("SELECT pending FROM suggestion_links", [], |r| r.get(0))
            .unwrap();
        assert!(!pending);
        drop(starting);
    }

    #[test]
    fn an_abandoned_renamed_claim_restores_the_displaced_destination_link() {
        let conn = store();
        publish(&conn, "p", &[item("a", "assigned"), item("b", "assigned")]);
        let none = |_: &str| false;
        claim_link(
            &conn,
            "p",
            "acme.github",
            "b",
            Start {
                session_id: "held",
                via: StartedVia::Start(Some("old prompt".into())),
                auto_start: None,
            },
            &none,
        )
        .unwrap();
        settle_link(&conn, "p", "acme.github", "held").unwrap();
        let starting = mark_starting("incoming");
        assert_eq!(
            claim_link(
                &conn,
                "p",
                "acme.github",
                "a",
                Start {
                    session_id: "incoming",
                    via: StartedVia::Wizard,
                    auto_start: None,
                },
                &none,
            )
            .unwrap(),
            Claim::Won
        );
        let mut moved = item("b", "assigned");
        moved.previous_ids = vec!["a".into()];
        publish(&conn, "p", &[moved]);
        // Abandon the in-flight create by dropping its Starting marker, without
        // calling release_link.
        drop(starting);
        let rows = links(&conn, "p", &|_| false).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            (rows[0].item_id.as_str(), rows[0].session_id.as_str()),
            ("b", "held")
        );
        assert_eq!(
            rows[0].started_via,
            StartedVia::Start(Some("old prompt".into()))
        );
        let pending: bool = conn
            .query_row("SELECT pending FROM suggestion_links", [], |r| r.get(0))
            .unwrap();
        assert!(!pending);
    }

    /// Abandoned rename with a live `incoming` Session: `b` is held, `a` is
    /// claimed by `incoming`, then `a` is renamed to `b` and the Starting
    /// marker is dropped without settling `incoming`. The Session ids are per
    /// test because the in-flight set is process-wide.
    fn abandoned_rename_with_live_incoming(incoming: &str) -> Connection {
        let conn = store();
        publish(&conn, "p", &[item("a", "assigned"), item("b", "assigned")]);
        let none = |_: &str| false;
        claim_link(
            &conn,
            "p",
            "acme.github",
            "b",
            Start {
                session_id: "held",
                via: StartedVia::Start(Some("old prompt".into())),
                auto_start: None,
            },
            &none,
        )
        .unwrap();
        settle_link(&conn, "p", "acme.github", "held").unwrap();
        let starting = mark_starting(incoming);
        assert_eq!(
            claim_link(
                &conn,
                "p",
                "acme.github",
                "a",
                Start {
                    session_id: incoming,
                    via: StartedVia::Wizard,
                    auto_start: None,
                },
                &none,
            )
            .unwrap(),
            Claim::Won
        );
        let mut moved = item("b", "assigned");
        moved.previous_ids = vec!["a".into()];
        publish(&conn, "p", &[moved]);
        // Abandon the in-flight create by dropping its Starting marker, but
        // incoming is still live: keep it as primary instead of restoring the
        // displaced destination over it.
        drop(starting);
        conn
    }

    #[test]
    fn a_live_abandoned_renamed_claim_does_not_restore_the_displaced_link() {
        let incoming = "live-incoming-links";
        let conn = abandoned_rename_with_live_incoming(incoming);
        let live = |id: &str| id == incoming;
        let rows = links(&conn, "p", &live).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            (rows[0].item_id.as_str(), rows[0].session_id.as_str()),
            ("b", incoming)
        );
        let pending: bool = conn
            .query_row("SELECT pending FROM suggestion_links", [], |r| r.get(0))
            .unwrap();
        assert!(!pending);
        let displaced: Option<String> = conn
            .query_row("SELECT displaced_holder FROM suggestion_links", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(displaced.is_none());
    }

    #[test]
    fn auto_candidates_keeps_a_live_abandoned_incoming_primary() {
        let incoming = "live-incoming-auto";
        let conn = abandoned_rename_with_live_incoming(incoming);
        let live = |id: &str| id == incoming;
        let p = provider();
        let candidates = auto_candidates(&conn, "p", &p, "assigned", &live)
            .unwrap()
            .into_iter()
            .map(|i| i.id)
            .collect::<Vec<_>>();
        // b is linked to incoming, so not a candidate.
        assert!(!candidates.contains(&"b".to_string()));
        let holder: String = conn
            .query_row("SELECT holder FROM suggestion_links", [], |r| r.get(0))
            .unwrap();
        assert_eq!(holder, incoming);
        let displaced: Option<String> = conn
            .query_row("SELECT displaced_holder FROM suggestion_links", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(displaced.is_none());
    }
}
