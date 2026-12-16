//! Opt-in auto start: the per provider and criterion switch, the once-only
//! ledger, and the notes saying why an item was left as a suggestion.
//!
//! Off unless a row exists. The ledger is written before a Session is created, so
//! a crash or a failed create never starts the same item twice.
use super::*;

pub(crate) const DEFAULT_CAP: u32 = 3;
pub(crate) const MAX_CAP: u32 = 10;
pub(crate) const DEFAULT_IN_FLIGHT: u32 = 3;
pub(crate) const MAX_IN_FLIGHT: u32 = 10;

/// How far one criterion's auto start may go: `cap` items per refresh, and
/// `in_flight` Sessions running at once in any one Project the kind resolves to.
/// With `retained`, the kind's Sessions hold that limit until archived or
/// trashed instead of only while they run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AutoStart {
    pub cap: u32,
    pub in_flight: u32,
    pub retained: bool,
}

/// `Some(start)` turns auto start on for the criterion, `None` off. `true` only
/// when this turned it on from off: a cap change or a repeated request leaves
/// the refresh's allowance alone, so it must not wake the sweep.
pub(crate) fn set_auto_start(
    conn: &Connection,
    profile: &str,
    provider_id: &str,
    criterion: &str,
    start: Option<AutoStart>,
) -> rusqlite::Result<bool> {
    let was_on = conn
        .query_row(
            "SELECT 1 FROM suggestion_auto_start
             WHERE profile = ?1 AND provider_id = ?2 AND criterion = ?3",
            params![profile, provider_id, criterion],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    match start {
        Some(start) => conn.execute(
            "INSERT INTO suggestion_auto_start (profile, provider_id, criterion, cap, in_flight, retained)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT (profile, provider_id, criterion)
             DO UPDATE SET cap = ?4, in_flight = ?5, retained = ?6",
            params![
                profile,
                provider_id,
                criterion,
                start.cap,
                start.in_flight,
                start.retained
            ],
        )?,
        None => conn.execute(
            "DELETE FROM suggestion_auto_start
             WHERE profile = ?1 AND provider_id = ?2 AND criterion = ?3",
            params![profile, provider_id, criterion],
        )?,
    };
    Ok(start.is_some() && !was_on)
}

/// The cap and in-flight limit of each criterion with auto start on, by
/// `(provider, criterion)`.
pub(crate) fn auto_starts(
    conn: &Connection,
    profile: &str,
) -> rusqlite::Result<HashMap<(String, String), AutoStart>> {
    conn.prepare(
        "SELECT provider_id, criterion, cap, in_flight, retained
         FROM suggestion_auto_start WHERE profile = ?1",
    )?
    .query_map([profile], |row| {
        Ok((
            (row.get(0)?, row.get(1)?),
            AutoStart {
                cap: row.get(2)?,
                in_flight: row.get(3)?,
                retained: row.get(4)?,
            },
        ))
    })?
    .collect()
}

/// Records the attempt before the create. `false` when the item was attempted before.
pub(crate) fn claim_auto(
    conn: &Connection,
    profile: &str,
    provider_id: &str,
    item_id: &str,
) -> rusqlite::Result<bool> {
    Ok(conn.execute(
        "INSERT OR IGNORE INTO suggestion_auto_started (profile, provider_id, item_id, failure)
         VALUES (?1, ?2, ?3, NULL)",
        params![profile, provider_id, item_id],
    )? > 0)
}

/// Keeps the ledger row and records why the create failed.
pub(crate) fn fail_auto(
    conn: &Connection,
    profile: &str,
    provider_id: &str,
    item_id: &str,
    reason: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE suggestion_auto_started SET failure = ?4
         WHERE profile = ?1 AND provider_id = ?2 AND item_id = ?3",
        params![profile, provider_id, item_id, reason],
    )?;
    Ok(())
}

/// Frees the attempt of an item no Session was made for, so a later pass may
/// admit it again.
pub(crate) fn release_auto(
    conn: &Connection,
    profile: &str,
    provider_id: &str,
    item_id: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM suggestion_auto_started
         WHERE profile = ?1 AND provider_id = ?2 AND item_id = ?3",
        params![profile, provider_id, item_id],
    )?;
    Ok(())
}

/// Writes the provider's skip notes, `(item_id, note)`. A pass over every kind
/// replaces what was there; a pass for one kind (`prune` false) leaves the
/// notes the other kinds' last pass wrote.
pub(crate) fn set_auto_skips(
    conn: &Connection,
    profile: &str,
    provider_id: &str,
    skips: &[(String, String)],
    prune: bool,
) -> rusqlite::Result<()> {
    let tx = conn.unchecked_transaction()?;
    if prune {
        tx.execute(
            "DELETE FROM suggestion_auto_skips WHERE profile = ?1 AND provider_id = ?2",
            params![profile, provider_id],
        )?;
    }
    for (item_id, note) in skips {
        tx.execute(
            "INSERT OR REPLACE INTO suggestion_auto_skips (profile, provider_id, item_id, note)
             VALUES (?1, ?2, ?3, ?4)",
            params![profile, provider_id, item_id, note],
        )?;
    }
    tx.commit()
}

/// Live items of `criterion` auto start may consider, in published order: not
/// stale, dismissed, ever started by hand or by auto start.
pub(crate) fn auto_candidates(
    conn: &Connection,
    profile: &str,
    provider: &Provider,
    criterion: &str,
) -> anyhow::Result<Vec<Suggestion>> {
    let dismissed: HashSet<String> = conn
        .prepare(
            "SELECT item_id FROM suggestion_dismissals WHERE profile = ?1 AND provider_id = ?2",
        )?
        .query_map(params![profile, provider.id], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let attempted: HashSet<String> = conn
        .prepare(
            "SELECT item_id FROM suggestion_auto_started WHERE profile = ?1 AND provider_id = ?2",
        )?
        .query_map(params![profile, provider.id], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let linked: HashSet<String> = links(conn, profile)?
        .into_iter()
        .filter(|link| link.provider_id == provider.id)
        .map(|link| link.item_id)
        .collect();
    Ok(load_items(conn, profile, provider)?
        .into_iter()
        .filter(|item| {
            item.criterion == criterion
                && !item.stale
                && !dismissed.contains(&item.id)
                && !attempted.contains(&item.id)
                && !linked.contains(&item.id)
        })
        .collect())
}

/// A Session auto start created, and the Project path it was admitted under.
#[derive(Debug)]
pub(crate) struct AutoSession {
    pub session_id: String,
    /// `None` on a row adopted from a build that did not record it, which falls
    /// back to the Session's own path.
    pub project_path: Option<String>,
    /// Set while the create that made it is still in flight.
    pub pending: bool,
}

/// The Sessions auto start created for `criterion`. The attribution is keyed by
/// Session, so one whose item stopped being published still counts, one a user
/// started by hand is never among them, and one whose link a later start took
/// over keeps counting.
pub(crate) fn auto_sessions(
    conn: &Connection,
    profile: &str,
    provider_id: &str,
    criterion: &str,
) -> rusqlite::Result<Vec<AutoSession>> {
    conn.prepare(
        "SELECT session_id, project_path, pending FROM suggestion_auto_sessions
         WHERE profile = ?1 AND provider_id = ?2 AND criterion = ?3",
    )?
    .query_map(params![profile, provider_id, criterion], |row| {
        Ok(AutoSession {
            session_id: row.get(0)?,
            project_path: row.get(1)?,
            pending: row.get(2)?,
        })
    })?
    .collect()
}

/// Drops the attribution of Sessions the daemon no longer has.
pub(crate) fn forget_auto_sessions(
    conn: &Connection,
    profile: &str,
    session_ids: &[String],
) -> rusqlite::Result<()> {
    for session_id in session_ids {
        conn.execute(
            "DELETE FROM suggestion_auto_sessions WHERE profile = ?1 AND session_id = ?2",
            params![profile, session_id],
        )?;
    }
    Ok(())
}

/// Adds each source's `auto_start` (`null` when off) and, to items auto start
/// left alone or failed to start while it was on, `auto_note`.
pub(crate) fn attach_auto(
    conn: &Connection,
    profile: &str,
    snapshot: &mut Value,
) -> rusqlite::Result<()> {
    let starts = auto_starts(conn, profile)?;
    for provider in snapshot["providers"].as_array_mut().into_iter().flatten() {
        let provider_id = provider["id"].as_str().unwrap_or_default().to_string();
        for source in provider["sources"].as_array_mut().into_iter().flatten() {
            let criterion = source["criterion"].as_str().unwrap_or_default().to_string();
            source["auto_start"] = match starts.get(&(provider_id.clone(), criterion)) {
                Some(start) => json!({
                    "cap": start.cap,
                    "in_flight": start.in_flight,
                    "retained": start.retained
                }),
                None => Value::Null,
            };
        }
    }
    let notes =
        |table: &str, column: &str| -> rusqlite::Result<HashMap<(String, String), String>> {
            conn.prepare(&format!(
                "SELECT provider_id, item_id, {column} FROM {table}
             WHERE profile = ?1 AND {column} IS NOT NULL"
            ))?
            .query_map([profile], |row| {
                Ok(((row.get(0)?, row.get(1)?), row.get::<_, String>(2)?))
            })?
            .collect()
        };
    let skips = notes("suggestion_auto_skips", "note")?;
    let failures = notes("suggestion_auto_started", "failure")?;
    for item in snapshot["items"].as_array_mut().into_iter().flatten() {
        let provider_id = item["provider_id"].as_str().unwrap_or_default().to_string();
        let criterion = item["criterion"].as_str().unwrap_or_default().to_string();
        let key = (
            provider_id.clone(),
            item["id"].as_str().unwrap_or_default().to_string(),
        );
        // A note only means something while auto start is on for the item's kind:
        // turning it off clears a stale failure or skip with it.
        let on = starts.contains_key(&(provider_id, criterion));
        let skip = on.then(|| skips.get(&key)).flatten();
        if let Some(note) = on.then(|| failures.get(&key)).flatten().or(skip) {
            item["auto_note"] = json!(note);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;

    const P: &str = "acme.github";

    fn on(cap: u32, in_flight: u32) -> Option<AutoStart> {
        Some(AutoStart {
            cap,
            in_flight,
            retained: false,
        })
    }

    fn candidates(conn: &Connection) -> Vec<String> {
        auto_candidates(conn, "p", &provider(), "assigned")
            .unwrap()
            .into_iter()
            .map(|item| item.id)
            .collect()
    }

    #[test]
    fn auto_start_is_off_until_a_row_exists_and_is_profile_scoped() {
        let conn = store();
        assert!(auto_starts(&conn, "p").unwrap().is_empty());
        set_auto_start(&conn, "p", P, "assigned", on(5, 2)).unwrap();
        let key = (P.to_string(), "assigned".to_string());
        assert_eq!(
            auto_starts(&conn, "p").unwrap().get(&key),
            Some(&AutoStart {
                cap: 5,
                in_flight: 2,
                retained: false,
            })
        );
        set_auto_start(
            &conn,
            "p",
            P,
            "assigned",
            Some(AutoStart {
                cap: 5,
                in_flight: 2,
                retained: true,
            }),
        )
        .unwrap();
        assert!(auto_starts(&conn, "p")
            .unwrap()
            .get(&key)
            .is_some_and(|start| start.retained));
        assert!(auto_starts(&conn, "other").unwrap().is_empty());
        set_auto_start(&conn, "p", P, "assigned", None).unwrap();
        assert!(auto_starts(&conn, "p").unwrap().is_empty());
    }

    /// Only turning the switch on from off is an activation. A cap change and a
    /// repeat leave the refresh's allowance alone, so neither may wake a sweep.
    #[test]
    fn only_a_switch_turned_on_from_off_reports_activation() {
        let conn = store();
        assert!(set_auto_start(&conn, "p", P, "assigned", on(3, 3)).unwrap());
        assert!(!set_auto_start(&conn, "p", P, "assigned", on(5, 3)).unwrap());
        assert!(!set_auto_start(&conn, "p", P, "assigned", on(3, 1)).unwrap());
        set_auto_start(&conn, "p", P, "assigned", None).unwrap();
        assert!(!set_auto_start(&conn, "p", P, "assigned", None).unwrap());
        assert!(set_auto_start(&conn, "p", P, "assigned", on(1, 1)).unwrap());
    }

    #[test]
    fn an_item_is_a_candidate_until_attempted_dismissed_linked_or_stale() {
        let conn = store();
        let mut stale = item("stale", "assigned");
        stale.stale = true;
        publish(
            &conn,
            "p",
            &[
                item("open", "assigned"),
                item("tried", "assigned"),
                item("dismissed", "assigned"),
                item("linked", "assigned"),
                item("other", "quiet"),
                stale,
            ],
        );
        assert!(claim_auto(&conn, "p", P, "tried").unwrap());
        assert!(!claim_auto(&conn, "p", P, "tried").unwrap());
        conn.execute(
            "INSERT INTO suggestion_dismissals (profile, provider_id, item_id) VALUES ('p', ?1, 'dismissed')",
            [P],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO suggestion_links (profile, provider_id, item_id, holder, pending)
             VALUES ('p', ?1, 'linked', 's1', 0)",
            [P],
        )
        .unwrap();
        assert_eq!(candidates(&conn), ["open"]);
        // Attempts outlive a republish, so a dismissed-then-restored item is not retried.
        publish(
            &conn,
            "p",
            &[item("open", "assigned"), item("tried", "assigned")],
        );
        assert_eq!(candidates(&conn), ["open"]);
    }

    /// An attempt that made no Session is freed, so the item is a candidate
    /// again. A failure keeps its row, which is what stops a retry loop.
    #[test]
    fn a_released_attempt_lets_the_item_be_admitted_again() {
        let conn = store();
        publish(&conn, "p", &[item("a", "assigned")]);
        claim_auto(&conn, "p", P, "a").unwrap();
        assert!(candidates(&conn).is_empty(), "an attempt hides the item");
        release_auto(&conn, "p", P, "a").unwrap();
        assert_eq!(candidates(&conn), ["a"]);
        claim_auto(&conn, "p", P, "a").unwrap();
        fail_auto(&conn, "p", P, "a", "boom").unwrap();
        assert!(candidates(&conn).is_empty(), "a failure is not retried");
    }

    /// What the sweep counts: the Sessions auto start created for the criterion.
    /// A Session started by hand is not one, and a counted one survives its item
    /// leaving the publication.
    #[test]
    fn only_sessions_auto_start_created_hold_a_slot() {
        let conn = store();
        publish(
            &conn,
            "p",
            &[
                item("auto", "assigned"),
                item("by-hand", "assigned"),
                item("other-kind", "quiet"),
            ],
        );
        let link = |id: &str, session: &str, criterion: Option<&str>| {
            let auto = criterion.map(|criterion| AutoOrigin {
                criterion: criterion.to_string(),
                project_path: "/repos/acme".to_string(),
            });
            claim_link(
                &conn,
                "p",
                P,
                id,
                Start {
                    session_id: session,
                    via: StartedVia::Start(None),
                    auto_start: auto.as_ref(),
                },
                &|_| false,
            )
            .unwrap();
        };
        link("auto", "s-auto", Some("assigned"));
        link("other-kind", "s-quiet", Some("quiet"));
        // A failure keeps its attempt, and the Session the user then starts by
        // hand is no auto start of this kind.
        claim_auto(&conn, "p", P, "by-hand").unwrap();
        link("by-hand", "s-hand", None);
        let sessions = auto_counted(&conn, "assigned");
        assert_eq!(sessions, ["s-auto".to_string()]);
        // The provider stops publishing the item; its Session keeps the slot.
        publish(&conn, "p", &[]);
        assert_eq!(auto_counted(&conn, "assigned"), sessions);
    }

    fn auto_counted(conn: &Connection, criterion: &str) -> Vec<String> {
        auto_sessions(conn, "p", P, criterion)
            .unwrap()
            .into_iter()
            .map(|start| start.session_id)
            .collect()
    }

    #[test]
    fn a_failure_and_skips_surface_as_item_notes() {
        let conn = store();
        claim_auto(&conn, "p", P, "a").unwrap();
        fail_auto(
            &conn,
            "p",
            P,
            "a",
            "Auto start failed: boom. Start it by hand.",
        )
        .unwrap();
        set_auto_skips(&conn, "p", P, &[("b".into(), "ambiguous".into())], true).unwrap();
        set_auto_start(&conn, "p", P, "assigned", on(3, 3)).unwrap();
        let read = |conn: &Connection| {
            let mut snapshot = json!({
                "providers": [],
                "items": [
                    { "provider_id": P, "id": "a", "criterion": "assigned" },
                    { "provider_id": P, "id": "b", "criterion": "assigned" },
                ],
            });
            attach_auto(conn, "p", &mut snapshot).unwrap();
            snapshot
        };
        let snapshot = read(&conn);
        assert_eq!(
            snapshot["items"][0]["auto_note"],
            "Auto start failed: boom. Start it by hand."
        );
        assert_eq!(snapshot["items"][1]["auto_note"], "ambiguous");
        set_auto_start(&conn, "p", P, "assigned", None).unwrap();
        // Turning it off hides the skip and the failure note with it.
        assert!(read(&conn)["items"][1].get("auto_note").is_none());
        assert!(read(&conn)["items"][0].get("auto_note").is_none());
    }
}
