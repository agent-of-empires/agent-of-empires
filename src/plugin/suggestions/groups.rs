//! Presentation metadata is scoped to the current flat publication only.

use super::*;

pub(super) fn grouped_ids(
    conn: &Connection,
    profile: &str,
    provider: &str,
) -> rusqlite::Result<HashSet<String>> {
    conn.prepare(
        "SELECT item_id FROM suggestion_group_members WHERE profile = ?1 AND provider_id = ?2",
    )?
    .query_map(params![profile, provider], |row| row.get(0))?
    .collect()
}

pub fn is_grouped(
    conn: &Connection,
    profile: &str,
    provider: &str,
    id: &str,
) -> rusqlite::Result<bool> {
    table_has_state(conn, "suggestion_group_members", profile, provider, id)
}

pub(super) fn validate_groups(
    conn: &Connection,
    profile: &str,
    provider: &str,
    items: &[Suggestion],
    groups: &[SuggestionGroup],
) -> Result<(), DispatchError> {
    let bad = |message: &str| DispatchError::invalid_params(message.to_owned());
    let current: HashSet<_> = items.iter().map(|item| item.id.as_str()).collect();
    let mut grouped = HashSet::new();
    for group in groups {
        if group.member_ids.len() < 2 {
            return Err(bad("suggestion groups need at least two members"));
        }
        let members: HashSet<_> = group.member_ids.iter().collect();
        let anchors: HashSet<_> = group.anchor_order.iter().collect();
        if members.len() != group.member_ids.len()
            || anchors.len() != group.anchor_order.len()
            || anchors != members
        {
            return Err(bad(
                "group members must be unique and anchor_order a permutation",
            ));
        }
        for id in members {
            if !current.contains(id.as_str()) || !grouped.insert(id.as_str()) {
                return Err(bad("group members must be current IDs and disjoint"));
            }
        }
    }

    // Existing previous_ids continue to identify historical occurrences of the
    // same flat item. Never use a group member as a rename source for another
    // item, including one that disappeared from the latest publication.
    let prior = grouped_ids(conn, profile, provider).map_err(db_error)?;
    for item in items {
        if item
            .previous_ids
            .iter()
            .any(|id| grouped.contains(id.as_str()) || prior.contains(id))
        {
            return Err(bad(
                "a group member cannot be used as previous_ids of another item",
            ));
        }
    }
    Ok(())
}

pub(super) fn replace_groups(
    conn: &Connection,
    profile: &str,
    provider: &str,
    kept: &[&Suggestion],
    groups: &[SuggestionGroup],
) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM suggestion_group_members WHERE profile = ?1 AND provider_id = ?2",
        params![profile, provider],
    )?;
    let ids: HashSet<_> = kept.iter().map(|item| item.id.as_str()).collect();
    for (group_order, group) in groups.iter().enumerate() {
        for (member_order, id) in group.member_ids.iter().enumerate() {
            if !ids.contains(id.as_str()) {
                continue;
            }
            let anchor_order = group
                .anchor_order
                .iter()
                .position(|anchor| anchor == id)
                .expect("validated anchor permutation");
            conn.execute(
                "INSERT INTO suggestion_group_members VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    profile,
                    provider,
                    id,
                    group_order as i64,
                    member_order as i64,
                    anchor_order as i64
                ],
            )?;
        }
    }
    Ok(())
}

pub(super) fn read_groups(
    conn: &Connection,
    profile: &str,
    provider: &str,
    visible_ids: &HashSet<&str>,
) -> rusqlite::Result<Vec<SuggestionGroup>> {
    let mut stmt = conn.prepare(
        "SELECT item_id, group_order, anchor_order FROM suggestion_group_members
         WHERE profile = ?1 AND provider_id = ?2 ORDER BY group_order, member_order",
    )?;
    let mut groups = BTreeMap::<i64, Vec<(String, i64)>>::new();
    for row in stmt.query_map(params![profile, provider], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, i64>(2)?,
        ))
    })? {
        let (id, group, anchor) = row?;
        if visible_ids.contains(id.as_str()) {
            groups.entry(group).or_default().push((id, anchor));
        }
    }
    Ok(groups
        .into_values()
        .map(|mut members| {
            let member_ids = members.iter().map(|(id, _)| id.clone()).collect();
            members.sort_by_key(|(_, anchor)| *anchor);
            let anchor_order = members.into_iter().map(|(id, _)| id).collect();
            SuggestionGroup {
                member_ids,
                anchor_order,
            }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::super::fixtures::*;
    use super::*;

    const P: &str = "acme.github";

    fn group(members: &[&str], anchors: &[&str]) -> Value {
        json!({"member_ids": members, "anchor_order": anchors})
    }

    fn set_groups(
        conn: &Connection,
        items: &[Suggestion],
        groups: Value,
        version: u32,
    ) -> Result<Value, DispatchError> {
        set(
            conn,
            "p",
            P,
            &spec(),
            version,
            &json!({"items":items, "groups":groups}),
        )
    }

    #[test]
    fn rejects_bad_groups_before_any_rename_or_replacement() {
        let conn = store();
        let a = item("a", "assigned");
        let b = item("b", "assigned");
        let c = item("c", "assigned");
        publish(
            &conn,
            "p",
            &[a.clone(), b.clone(), c.clone(), item("old", "assigned")],
        );
        assert!(set_dismissed(
            &conn,
            "p",
            &provider(),
            "old",
            true,
            DismissScope::Item,
            None
        )
        .unwrap());
        let before = snap(&conn, "p");
        let mut a = a;
        a.previous_ids.push("old".into());
        for groups in [
            json!([group(&["a"], &["a"])]),
            json!([group(&["a", "b"], &["b", "b"])]),
            json!([group(&["a", "a"], &["a", "a"])]),
            json!([group(&["a", "missing"], &["a", "missing"])]),
            json!([
                group(&["a", "b"], &["a", "b"]),
                group(&["b", "c"], &["c", "b"])
            ]),
        ] {
            assert!(set_groups(&conn, &[a.clone(), b.clone(), c.clone()], groups, 76).is_err());
            assert_eq!(snap(&conn, "p"), before);
        }
        assert!(set_groups(
            &conn,
            &[a.clone(), b.clone()],
            json!([group(&["a", "b"], &["b", "a"])]),
            75
        )
        .is_err());
        assert_eq!(snap(&conn, "p"), before);
        a.previous_ids = vec!["b".into()];
        assert!(set_groups(&conn, &[a, b], json!([group(&["a", "b"], &["b", "a"])]), 76).is_err());
        assert_eq!(snap(&conn, "p"), before);
    }

    #[test]
    fn rank_split_rejoin_and_legacy_replace_keep_each_members_history() {
        let conn = store();
        let a = item("a", "assigned");
        let b = item("b", "assigned");
        let hash = trigger_hash(&a);
        let grouped = json!([group(&["a", "b"], &["a", "b"])]);
        set_groups(&conn, &[a.clone(), b.clone()], grouped.clone(), 76).unwrap();
        assert_eq!(snap(&conn, "p")["providers"][0]["groups"], grouped);
        assert!(set_dismissed(
            &conn,
            "p",
            &provider(),
            "a",
            true,
            DismissScope::Trigger,
            Some(&hash)
        )
        .unwrap());
        assert!(matches!(
            claim_link_with_trigger(
                &conn,
                "p",
                P,
                "b",
                Start {
                    session_id: "session-b",
                    via: StartedVia::Wizard,
                    auto_start: None,
                },
                StartGuard {
                    trigger: Some(&trigger_hash(&b)),
                    manual: true
                },
                &|_| false
            )
            .unwrap(),
            Claim::Won
        ));
        let reversed = json!([group(&["b", "a"], &["b", "a"])]);
        set_groups(&conn, &[b.clone(), a.clone()], reversed.clone(), 76).unwrap();
        let after = snap(&conn, "p");
        assert_eq!(after["providers"][0]["groups"], reversed);
        assert_eq!(after["items"][1]["trigger"], hash);
        assert_eq!(after["items"][1]["dismissed"], true);
        let mut renamed = a.clone();
        renamed.previous_ids = vec!["b".into()];
        assert!(set_groups(&conn, &[renamed], json!([]), 76).is_err());
        set(
            &conn,
            "p",
            P,
            &spec(),
            75,
            &json!({"items":[a.clone(), b.clone()]}),
        )
        .unwrap();
        assert_eq!(snap(&conn, "p")["providers"][0]["groups"], json!([]));
        set_groups(&conn, &[a.clone(), b], grouped.clone(), 76).unwrap();
        assert_eq!(snap(&conn, "p")["items"][0]["dismissed"], true);
        assert_eq!(
            conn.query_row(
                "SELECT holder FROM suggestion_links WHERE item_id='b'",
                [],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
            "session-b"
        );
    }

    #[test]
    fn changing_the_member_draft_releases_only_its_trigger_dismissal() {
        let conn = store();
        let mut a = item("a", "assigned");
        let b = item("b", "assigned");
        let grouped = json!([group(&["a", "b"], &["a", "b"])]);
        set_groups(&conn, &[a.clone(), b.clone()], grouped.clone(), 76).unwrap();
        let old = trigger_hash(&a);
        assert!(set_dismissed(
            &conn,
            "p",
            &provider(),
            "a",
            true,
            DismissScope::Trigger,
            Some(&old)
        )
        .unwrap());
        a.draft.prompt = "member-only draft".into();
        set_groups(&conn, &[a, b], grouped, 76).unwrap();
        assert_eq!(snap(&conn, "p")["items"][0]["dismissed"], false);
        assert!(!set_dismissed(
            &conn,
            "p",
            &provider(),
            "a",
            true,
            DismissScope::Item,
            Some(&old)
        )
        .unwrap());
    }

    #[test]
    fn regrouping_between_auto_attempt_and_link_refuses_the_start() {
        let conn = store();
        let a = item("a", "assigned");
        let b = item("b", "assigned");
        let p = provider();
        publish(&conn, "p", &[a.clone(), b.clone()]);
        let attempt = claim_auto_occurrence(&conn, "p", &p, "assigned", &a)
            .unwrap()
            .unwrap();
        set_groups(
            &conn,
            &[a.clone(), b.clone()],
            json!([group(&["a", "b"], &["b", "a"])]),
            76,
        )
        .unwrap();
        assert!(auto_candidates(&conn, "p", &p, "assigned", &|_| false)
            .unwrap()
            .is_empty());
        assert!(claim_auto_occurrence(&conn, "p", &p, "assigned", &b)
            .unwrap()
            .is_none());
        let auto = AutoOrigin {
            criterion: "assigned".into(),
            project_path: "/p".into(),
            attempt: Some(attempt),
            occurrence: Some(trigger_hash(&a)),
        };
        assert!(matches!(
            claim_link(
                &conn,
                "p",
                P,
                "a",
                Start {
                    session_id: "session-a",
                    via: StartedVia::Wizard,
                    auto_start: Some(&auto),
                },
                &|_| false
            )
            .unwrap(),
            Claim::Stale
        ));
        assert!(matches!(
            claim_link_with_trigger(
                &conn,
                "p",
                P,
                "a",
                Start {
                    session_id: "session-a",
                    via: StartedVia::Wizard,
                    auto_start: None,
                },
                StartGuard {
                    trigger: Some("stale"),
                    manual: true
                },
                &|_| false
            )
            .unwrap(),
            Claim::Stale
        ));
        let trigger = trigger_hash(&a);
        assert!(matches!(
            claim_link_with_trigger(
                &conn,
                "p",
                P,
                "a",
                Start {
                    session_id: "worker-session",
                    via: StartedVia::Wizard,
                    auto_start: None,
                },
                StartGuard {
                    trigger: Some(&trigger),
                    manual: false
                },
                &|_| false
            )
            .unwrap(),
            Claim::Stale
        ));
        // Flat providers retain worker Start even without an echoed trigger.
        publish(&conn, "p", &[a]);
        assert!(matches!(
            claim_link_with_trigger(
                &conn,
                "p",
                P,
                "a",
                Start {
                    session_id: "worker-session",
                    via: StartedVia::Wizard,
                    auto_start: None,
                },
                StartGuard {
                    trigger: None,
                    manual: false
                },
                &|_| false
            )
            .unwrap(),
            Claim::Won
        ));
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM suggestion_auto_sessions", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap(),
            0
        );
    }

    #[test]
    fn disabled_member_keeps_surviving_member_manual_and_refs_cost_no_slots() {
        let conn = store();
        let a = item("a", "assigned");
        let b = item("b", "quiet");
        let mut items = vec![a.clone(), b];
        items.extend((0..498).map(|id| item(&id.to_string(), "assigned")));
        let grouped = json!([group(&["a", "b"], &["b", "a"])]);
        assert_eq!(
            set_groups(&conn, &items, grouped.clone(), 76).unwrap()["accepted"],
            499
        );
        assert_eq!(
            snap(&conn, "p")["providers"][0]["groups"],
            json!([group(&["a"], &["a"])])
        );
        assert!(is_grouped(&conn, "p", P, "a").unwrap());
        assert!(set_source(&conn, "p", P, "quiet", true).is_ok());
        assert_eq!(
            set_groups(&conn, &items, grouped.clone(), 76).unwrap()["accepted"],
            500
        );
        items.push(item("overflow", "assigned"));
        assert!(set_groups(&conn, &items, grouped, 76).is_err());
        assert_eq!(snap(&conn, "p")["items"].as_array().unwrap().len(), 500);
        assert!(
            auto_candidates(&conn, "other", &provider(), "assigned", &|_| false)
                .unwrap()
                .is_empty()
        );
    }
}
