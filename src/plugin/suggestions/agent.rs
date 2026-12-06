//! The built-in provider: items pushed by agent sessions (MCP tool, CLI) instead
//! of a plugin worker. Items persist in the same store as plugin items.

use super::*;

pub(crate) const PROVIDER_ID: &str = "builtin.agent";
pub(crate) const CRITERION: &str = "agent";

pub(crate) fn provider() -> Provider {
    Provider {
        id: PROVIDER_ID.to_string(),
        name: "Agent".to_string(),
        spec: SuggestionsSpec {
            sources: vec![aoe_plugin_api::suggestions::SuggestionSource {
                criterion: CRITERION.to_string(),
                label: "Agent suggestions".to_string(),
                description: "Suggestions an agent session pushed.".to_string(),
                variables: Vec::new(),
                default_enabled: true,
            }],
            uses_agent: false,
        },
    }
}

/// What a session or the CLI supplies for one suggestion.
pub(crate) struct Push {
    /// A stable key; pushing it again replaces the item. Generated when absent.
    pub id: Option<String>,
    pub title: String,
    pub reason: String,
    pub prompt: String,
    pub project: Option<String>,
    /// Who pushed it, shown as the item's source reference.
    pub pushed_by: String,
}

/// Adds or replaces one item. Returns its id.
pub(crate) fn push(conn: &Connection, profile: &str, input: Push) -> Result<Value, DispatchError> {
    let provider = provider();
    let id = input
        .id
        .filter(|id| !id.trim().is_empty())
        .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());
    let item = Suggestion {
        id: id.clone(),
        title: input.title.clone(),
        reason: input.reason,
        source_url: String::new(),
        source_ref: input.pushed_by,
        preview: String::new(),
        author: None,
        project: input.project.filter(|p| !p.trim().is_empty()),
        mapping_key: None,
        criterion: CRITERION.to_string(),
        stale: false,
        variables: BTreeMap::new(),
        draft: aoe_plugin_api::SuggestionDraft {
            title: input.title,
            prompt: input.prompt,
        },
    };
    ingest::validate_item(&provider.spec, &item, true).map_err(DispatchError::invalid_params)?;
    let json = serde_json::to_string(&item)
        .map_err(|e| DispatchError::internal(format!("encode suggestion: {e}")))?;
    let tx = conn.unchecked_transaction().map_err(db_error)?;
    let was_visible = item_visible(&tx, profile, &id).map_err(db_error)?;
    // New items list first.
    tx.execute(
        "INSERT INTO suggestion_items (profile, provider_id, item_id, item_json, position, spec_hash)
         VALUES (?1, ?2, ?3, ?4,
                 (SELECT COALESCE(MIN(position), 0) - 1 FROM suggestion_items
                  WHERE profile = ?1 AND provider_id = ?2),
                 ?5)
         ON CONFLICT (profile, provider_id, item_id)
         DO UPDATE SET item_json = ?4, spec_hash = ?5",
        params![profile, PROVIDER_ID, id, json, spec_hash(&provider.spec)],
    )
    .map_err(db_error)?;
    prune_trigger_dismissals(&tx, profile, PROVIDER_ID, &[&item]).map_err(db_error)?;
    // Judged after the upsert and the prune, so only a push that newly shows an
    // item can break the cap. Replacing a listed item, or one whose dismissal
    // still holds, changes no count; the user's own Restore has no cap to keep.
    if !was_visible
        && item_visible(&tx, profile, &id).map_err(db_error)?
        && visible_count(&tx, profile).map_err(db_error)? as usize > MAX_ITEMS
    {
        return Err(DispatchError::invalid_params(format!(
            "at most {MAX_ITEMS} agent suggestions; dismiss some first"
        )));
    }
    record_status(&tx, profile, PROVIDER_ID, None).map_err(db_error)?;
    tx.commit().map_err(db_error)?;
    Ok(json!({ "ok": true, "id": id }))
}

/// Whether the stored item is listed: present and not dismissed.
fn item_visible(conn: &Connection, profile: &str, id: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM suggestion_items i
           WHERE i.profile = ?1 AND i.provider_id = ?2 AND i.item_id = ?3
             AND NOT EXISTS (SELECT 1 FROM suggestion_dismissals d
                             WHERE d.profile = i.profile
                               AND d.provider_id = i.provider_id
                               AND d.item_id = i.item_id))",
        params![profile, PROVIDER_ID, id],
        |row| row.get(0),
    )
}

fn visible_count(conn: &Connection, profile: &str) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT COUNT(*) FROM suggestion_items i
         WHERE i.profile = ?1 AND i.provider_id = ?2
           AND NOT EXISTS (SELECT 1 FROM suggestion_dismissals d
                           WHERE d.profile = i.profile
                             AND d.provider_id = i.provider_id
                             AND d.item_id = i.item_id)",
        params![profile, PROVIDER_ID],
        |row| row.get(0),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        init(&conn).unwrap();
        conn
    }

    fn push_one(conn: &Connection, id: Option<&str>, title: &str) -> Result<Value, DispatchError> {
        push(
            conn,
            "p",
            Push {
                id: id.map(str::to_string),
                title: title.into(),
                reason: "why".into(),
                prompt: "do it".into(),
                project: None,
                pushed_by: "Session A".into(),
            },
        )
    }

    #[test]
    fn pushed_items_show_without_setup_and_replace_by_id() {
        let conn = conn();
        let first = push_one(&conn, None, "One").unwrap();
        assert!(first["id"].as_str().is_some_and(|id| !id.is_empty()));
        push_one(&conn, Some("k"), "Two").unwrap();
        push_one(&conn, Some("k"), "Two again").unwrap();

        let snap = snapshot(&conn, "p", &[provider()]).unwrap();
        assert_eq!(snap["providers"][0]["enabled"], true);
        assert_eq!(snap["providers"][0]["status"], "ok");
        let titles: Vec<&str> = snap["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["title"].as_str().unwrap())
            .collect();
        assert_eq!(
            titles,
            ["Two again", "One"],
            "newest first, same id replaced"
        );
        assert_eq!(snap["items"][0]["source_ref"], "Session A");
    }

    #[test]
    fn dismissed_items_do_not_count_toward_the_cap() {
        let conn = conn();
        for n in 0..MAX_ITEMS {
            push_one(&conn, Some(&format!("k{n}")), "T").unwrap();
        }
        assert!(push_one(&conn, Some("extra"), "T").is_err());
        conn.execute(
            "INSERT INTO suggestion_dismissals (profile, provider_id, item_id) VALUES ('p', ?1, 'k0')",
            [PROVIDER_ID],
        )
        .unwrap();
        push_one(&conn, Some("extra"), "T").unwrap();
    }

    #[test]
    fn a_changed_item_that_revives_a_dismissal_is_refused_at_the_cap() {
        let conn = conn();
        for n in 0..MAX_ITEMS {
            push_one(&conn, Some(&format!("k{n}")), "T").unwrap();
        }
        set_dismissed(
            &conn,
            "p",
            &provider(),
            "k0",
            true,
            DismissScope::Trigger,
            None,
        )
        .unwrap();
        // Replacing a visible item keeps the count, and so does a push that
        // leaves the dismissal in place.
        push_one(&conn, Some("extra"), "T").unwrap();
        push_one(&conn, Some("k0"), "T").unwrap();
        // A new occurrence of the dismissed item would show over the cap.
        assert!(push_one(&conn, Some("k0"), "T changed").is_err());
        let snap = snapshot(&conn, "p", &[provider()]).unwrap();
        let k0 = snap["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["id"] == "k0")
            .unwrap();
        assert_eq!(k0["title"], "T", "the refused push changed nothing");
        assert_eq!(k0["dismissed"], true);
    }

    #[test]
    fn updates_and_hidden_items_pass_when_restore_left_the_provider_over_the_cap() {
        let conn = conn();
        for n in 0..MAX_ITEMS {
            push_one(&conn, Some(&format!("k{n}")), "T").unwrap();
        }
        let p = provider();
        set_dismissed(&conn, "p", &p, "k0", true, DismissScope::Item, None).unwrap();
        push_one(&conn, Some("extra"), "T").unwrap();
        // Restore is the user's own move, so the provider can sit above the cap.
        set_dismissed(&conn, "p", &p, "k0", false, DismissScope::Item, None).unwrap();
        // Neither of these newly shows an item, so both still write.
        push_one(&conn, Some("extra"), "T changed").unwrap();
        set_dismissed(&conn, "p", &p, "k1", true, DismissScope::Item, None).unwrap();
        push_one(&conn, Some("k1"), "T changed").unwrap();
        // Showing one more would raise the count further.
        assert!(push_one(&conn, Some("extra2"), "T").is_err());
    }

    #[test]
    fn empty_provider_is_ok_and_refused_input_is_invalid_params() {
        let conn = conn();
        let snap = snapshot(&conn, "p", &[provider()]).unwrap();
        assert_eq!(snap["providers"][0]["status"], "ok");
        let err = push_one(&conn, None, "  ").unwrap_err();
        assert_eq!(err.code, crate::plugin::protocol::codes::INVALID_PARAMS);
    }
}
