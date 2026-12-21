//! Profile-scoped queries and writes: items, dismissals, presets, mappings,
//! checks and the snapshot read.

use super::*;

/// Drops what a provider's worker published, in every profile, so a
/// reinstalled or changed plugin starts `pending`. Sources, dismissals,
/// presets and mappings are user state and stay.
pub(crate) fn forget_publication(conn: &Connection, provider_id: &str) -> rusqlite::Result<()> {
    let tx = conn.unchecked_transaction()?;
    for table in [
        "suggestion_fixes",
        "suggestion_checks",
        "suggestion_stale",
        "suggestion_items",
        "suggestion_providers",
    ] {
        tx.execute(
            &format!("DELETE FROM {table} WHERE provider_id = ?1"),
            [provider_id],
        )?;
    }
    tx.commit()
}

/// The worker method behind the provider's current error fix, if any.
pub(crate) fn fix_method(
    conn: &Connection,
    profile: &str,
    provider_id: &str,
) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT method FROM suggestion_fixes WHERE profile = ?1 AND provider_id = ?2",
        params![profile, provider_id],
        |row| row.get(0),
    )
    .optional()
}

fn load_checks(
    conn: &Connection,
    profile: &str,
    provider_id: &str,
) -> anyhow::Result<Vec<SetupCheck>> {
    let stored: Option<String> = conn
        .query_row(
            "SELECT checks_json FROM suggestion_checks WHERE profile = ?1 AND provider_id = ?2",
            params![profile, provider_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(stored
        .and_then(|json| match serde_json::from_str(&json) {
            Ok(checks) => Some(checks),
            Err(e) => {
                tracing::warn!(
                    target: "plugin.suggestions",
                    provider = %provider_id,
                    "ignoring undecodable stored checks: {e}"
                );
                None
            }
        })
        .unwrap_or_default())
}

pub(super) fn record_status(
    conn: &Connection,
    profile: &str,
    provider_id: &str,
    error: Option<&str>,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO suggestion_providers (profile, provider_id, error, updated_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (profile, provider_id) DO UPDATE SET error = ?3, updated_at = ?4",
        params![
            profile,
            provider_id,
            error,
            crate::time::Timestamp::now().as_unix_secs()
        ],
    )?;
    // A new status replaces the old error's fix; `error` stores its own afterwards.
    conn.execute(
        "DELETE FROM suggestion_fixes WHERE profile = ?1 AND provider_id = ?2",
        params![profile, provider_id],
    )?;
    Ok(())
}

pub fn set_source(
    conn: &Connection,
    profile: &str,
    provider_id: &str,
    criterion: &str,
    enabled: bool,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO suggestion_sources (profile, provider_id, criterion, enabled)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (profile, provider_id, criterion) DO UPDATE SET enabled = ?4",
        params![profile, provider_id, criterion, enabled],
    )?;
    Ok(())
}

/// Stored items whose criterion is currently enabled.
pub(super) fn load_items(
    conn: &Connection,
    profile: &str,
    provider: &Provider,
) -> anyhow::Result<Vec<Suggestion>> {
    let overrides = overrides(conn, profile, &provider.id)?;
    let rows: Vec<String> = conn
        .prepare(
            "SELECT item_json FROM suggestion_items
             WHERE profile = ?1 AND provider_id = ?2 AND spec_hash = ?3 ORDER BY position",
        )?
        .query_map(
            params![profile, provider.id, spec_hash(&provider.spec)],
            |row| row.get(0),
        )?
        .collect::<Result<_, _>>()?;
    let mut items = Vec::with_capacity(rows.len());
    for row in rows {
        let item: Suggestion = serde_json::from_str(&row)?;
        if effective_enabled(&provider.spec, &overrides, &item.criterion) {
            items.push(item);
        }
    }
    Ok(items)
}

pub(crate) fn table_has_state(
    conn: &Connection,
    table: &str,
    profile: &str,
    provider_id: &str,
    item_id: &str,
) -> rusqlite::Result<bool> {
    conn.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM {table}
             WHERE profile = ?1 AND provider_id = ?2 AND item_id = ?3)"
        ),
        params![profile, provider_id, item_id],
        |row| row.get(0),
    )
}

/// A row of the rename ledger.
pub(crate) struct RenameEntry {
    pub id: i64,
    pub batch: i64,
    /// Tables whose move from the old ID was blocked, with the source row's
    /// fingerprint so a reused ID cannot be mistaken for the original row.
    pub blocked: HashMap<String, String>,
}

fn parse_blocked(raw: &str) -> HashMap<String, String> {
    if raw.is_empty() {
        return HashMap::new();
    }
    serde_json::from_str(raw).unwrap_or_default()
}

pub(crate) fn blocked_json(blocked: &HashMap<String, String>) -> String {
    if blocked.is_empty() {
        return String::new();
    }
    let sorted: BTreeMap<&String, &String> = blocked.iter().collect();
    serde_json::to_string(&sorted).unwrap_or_default()
}

/// The latest ledger row for `old` -> `new`, unless a later transition into
/// `old` superseded it. `declared` are the current publication's renames, so a
/// pair declared together with one into `old` does not reopen this pair on a
/// replay. `None` means the pair is new for this publication.
pub(crate) fn latest_rename(
    conn: &Connection,
    profile: &str,
    provider_id: &str,
    old: &str,
    new: &str,
    declared: &[(String, String)],
) -> rusqlite::Result<Option<RenameEntry>> {
    let row: Option<(i64, i64, String)> = conn
        .query_row(
            "SELECT id, batch, blocked FROM suggestion_item_renames
             WHERE profile = ?1 AND provider_id = ?2 AND old_item_id = ?3 AND new_item_id = ?4
             ORDER BY batch DESC, id DESC LIMIT 1",
            params![profile, provider_id, old, new],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((id, batch, blocked)) = row else {
        return Ok(None);
    };
    let superseded = conn
        .prepare(
            "SELECT old_item_id, new_item_id FROM suggestion_item_renames
             WHERE profile = ?1 AND provider_id = ?2 AND batch > ?3 AND new_item_id = ?4",
        )?
        .query_map(params![profile, provider_id, batch, old], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?
        .iter()
        .any(|pair| !declared.contains(pair));
    Ok((!superseded).then(|| RenameEntry {
        id,
        batch,
        blocked: parse_blocked(&blocked),
    }))
}

/// Pending blocked renames of this provider and profile whose latest row still
/// carries blocked tables.
pub(crate) fn pending_renames(
    conn: &Connection,
    profile: &str,
    provider_id: &str,
) -> rusqlite::Result<Vec<(RenameEntry, String, String)>> {
    conn.prepare(
        "SELECT r.id, r.batch, r.blocked, r.old_item_id, r.new_item_id
         FROM suggestion_item_renames r
         WHERE r.profile = ?1 AND r.provider_id = ?2 AND r.blocked <> ''
           AND r.id = (
               SELECT MAX(r2.id) FROM suggestion_item_renames r2
               WHERE r2.profile = r.profile AND r2.provider_id = r.provider_id
                 AND r2.old_item_id = r.old_item_id AND r2.new_item_id = r.new_item_id
           )
           AND NOT EXISTS (
               SELECT 1 FROM suggestion_item_renames later
               WHERE later.profile = r.profile AND later.provider_id = r.provider_id
                 AND later.batch > r.batch AND later.new_item_id = r.old_item_id
           )
         ORDER BY r.batch, r.id",
    )?
    .query_map(params![profile, provider_id], |row| {
        let raw: String = row.get(2)?;
        Ok((
            RenameEntry {
                id: row.get(0)?,
                batch: row.get(1)?,
                blocked: parse_blocked(&raw),
            },
            row.get(3)?,
            row.get(4)?,
        ))
    })?
    .collect()
}

pub(crate) fn next_rename_batch(
    conn: &Connection,
    profile: &str,
    provider_id: &str,
) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT COALESCE(MAX(batch), 0) + 1 FROM suggestion_item_renames
         WHERE profile = ?1 AND provider_id = ?2",
        params![profile, provider_id],
        |row| row.get(0),
    )
}

pub(crate) fn record_rename(
    conn: &Connection,
    profile: &str,
    provider_id: &str,
    old: &str,
    new: &str,
    batch: i64,
    blocked: &str,
) -> rusqlite::Result<i64> {
    conn.execute(
        "INSERT INTO suggestion_item_renames
             (profile, provider_id, old_item_id, new_item_id, batch, blocked)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![profile, provider_id, old, new, batch, blocked],
    )?;
    Ok(conn.last_insert_rowid())
}

pub(crate) fn update_rename_blocked(
    conn: &Connection,
    id: i64,
    blocked: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE suggestion_item_renames SET blocked = ?2 WHERE id = ?1",
        params![id, blocked],
    )?;
    Ok(())
}

/// Drops `table` from the blocked tables of every rename whose source is
/// `item_id`: the source row it recorded is gone, so a later row at that ID is
/// a new row and must not be moved by the retry.
pub(crate) fn clear_blocked_source(
    conn: &Connection,
    profile: &str,
    provider_id: &str,
    item_id: &str,
    table: &str,
) -> rusqlite::Result<()> {
    let rows: Vec<(i64, String)> = conn
        .prepare(
            "SELECT id, blocked FROM suggestion_item_renames
             WHERE profile = ?1 AND provider_id = ?2 AND old_item_id = ?3 AND blocked <> ''",
        )?
        .query_map(params![profile, provider_id, item_id], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?
        .collect::<Result<_, _>>()?;
    for (id, raw) in rows {
        let mut blocked = parse_blocked(&raw);
        if blocked.remove(table).is_some() {
            update_rename_blocked(conn, id, &blocked_json(&blocked))?;
        }
    }
    Ok(())
}

/// A stable fingerprint of one item's row in a single-row state table, used to
/// tell the original blocked source row from state a later publication or user
/// put at the same ID. `None` when the table has no row for the item.
pub(crate) fn row_fingerprint(
    conn: &Connection,
    table: &str,
    profile: &str,
    provider_id: &str,
    item_id: &str,
) -> rusqlite::Result<Option<String>> {
    match table {
        // The holder is the link's identity; settling only clears `pending`
        // and must not make a blocked move miss the same holder.
        "suggestion_links" => conn
            .query_row(
                "SELECT holder FROM suggestion_links
                 WHERE profile = ?1 AND provider_id = ?2 AND item_id = ?3",
                params![profile, provider_id, item_id],
                |row| row.get::<_, String>(0),
            )
            .optional(),
        // The row id distinguishes attempt generations; `failure` changes on
        // the same attempt and says nothing about which row was recorded.
        "suggestion_auto_started" => Ok(conn
            .query_row(
                "SELECT rowid FROM suggestion_auto_started
                 WHERE profile = ?1 AND provider_id = ?2 AND item_id = ?3",
                params![profile, provider_id, item_id],
                |row| row.get::<_, i64>(0),
            )
            .optional()?
            .map(|rowid| rowid.to_string())),
        "suggestion_auto_skips" => conn
            .query_row(
                "SELECT note FROM suggestion_auto_skips
                 WHERE profile = ?1 AND provider_id = ?2 AND item_id = ?3",
                params![profile, provider_id, item_id],
                |row| row.get::<_, String>(0),
            )
            .optional(),
        "suggestion_stale" => Ok(conn
            .query_row(
                "SELECT since FROM suggestion_stale
                 WHERE profile = ?1 AND provider_id = ?2 AND item_id = ?3",
                params![profile, provider_id, item_id],
                |row| row.get::<_, i64>(0),
            )
            .optional()?
            .map(|since| since.to_string())),
        _ => Ok(None),
    }
}

/// The ID that holds `item_id`'s auto-start attempt now, when a publication
/// renamed it. `None` when `item_id` still holds its own attempt or the ledger
/// has no path.
pub(crate) fn renamed_item_id(
    conn: &Connection,
    profile: &str,
    provider_id: &str,
    item_id: &str,
) -> rusqlite::Result<Option<String>> {
    const ATTEMPTS: &str = "suggestion_auto_started";
    if table_has_state(conn, ATTEMPTS, profile, provider_id, item_id)? {
        return Ok(None);
    }
    let mut current = item_id.to_string();
    let mut seen = HashSet::from([item_id.to_string()]);
    loop {
        if current != item_id && table_has_state(conn, ATTEMPTS, profile, provider_id, &current)? {
            break;
        }
        let next: Option<String> = conn
            .query_row(
                "SELECT new_item_id FROM suggestion_item_renames
                 WHERE profile = ?1 AND provider_id = ?2 AND old_item_id = ?3
                 ORDER BY batch DESC, id DESC LIMIT 1",
                params![profile, provider_id, current],
                |row| row.get(0),
            )
            .optional()?;
        let Some(next) = next else {
            break;
        };
        if !seen.insert(next.clone()) {
            return Ok(None);
        }
        current = next;
    }
    Ok((current != item_id).then_some(current))
}

/// The live occurrence of `id`: its criterion and trigger hash, when the
/// stored item is still published under the provider's current spec.
pub fn live_occurrence(
    conn: &Connection,
    profile: &str,
    provider: &Provider,
    id: &str,
) -> rusqlite::Result<Option<(String, String)>> {
    let stored: Option<String> = conn
        .query_row(
            "SELECT item_json FROM suggestion_items
             WHERE profile = ?1 AND provider_id = ?2 AND item_id = ?3 AND spec_hash = ?4",
            params![profile, provider.id, id, spec_hash(&provider.spec)],
            |row| row.get(0),
        )
        .optional()?;
    let Some(stored) = stored else {
        return Ok(None);
    };
    let Ok(item) = serde_json::from_str::<Suggestion>(&stored) else {
        return Ok(None);
    };
    let overrides = overrides(conn, profile, &provider.id)?;
    if item.stale || !effective_enabled(&provider.spec, &overrides, &item.criterion) {
        return Ok(None);
    }
    Ok(Some((item.criterion.clone(), trigger_hash(&item))))
}

pub(crate) fn find_item(
    conn: &Connection,
    profile: &str,
    provider: &Provider,
    id: &str,
) -> anyhow::Result<Option<Suggestion>> {
    let stored: Option<String> = conn
        .query_row(
            "SELECT item_json FROM suggestion_items
             WHERE profile = ?1 AND provider_id = ?2 AND item_id = ?3 AND spec_hash = ?4",
            params![profile, provider.id, id, spec_hash(&provider.spec)],
            |row| row.get(0),
        )
        .optional()?;
    let Some(stored) = stored else {
        return Ok(None);
    };
    let item: Suggestion = serde_json::from_str(&stored)?;
    let overrides = overrides(conn, profile, &provider.id)?;
    Ok(effective_enabled(&provider.spec, &overrides, &item.criterion).then_some(item))
}

/// Whether `origin` names an active provider's live, non-stale item in the
/// profile's store: what a session may be recorded as started from, the same
/// bar `prepare` applies.
pub fn is_published(
    conn: &Connection,
    profile: &str,
    providers: &[Provider],
    origin: &SuggestionOrigin,
) -> anyhow::Result<bool> {
    let Some(provider) = providers.iter().find(|p| p.id == origin.provider_id) else {
        return Ok(false);
    };
    Ok(find_item(conn, profile, provider, &origin.id)?.is_some_and(|item| !item.stale))
}

/// `false` when the provider has no such live item, so a stale client cannot
/// accumulate dismissals for ids that were never published, and when
/// `expected` names an occurrence other than the stored one, so a client that
/// acted on stale content never hides a newer occurrence. A permanent dismissal
/// is not weakened by a later trigger-scoped one.
pub fn set_dismissed(
    conn: &Connection,
    profile: &str,
    provider: &Provider,
    id: &str,
    dismissed: bool,
    scope: DismissScope,
    expected: Option<&str>,
) -> anyhow::Result<bool> {
    let Some(item) = find_item(conn, profile, provider, id)? else {
        return Ok(false);
    };
    let trigger = trigger_hash(&item);
    if dismissed && scope == DismissScope::Trigger && expected.is_some_and(|e| e != trigger) {
        return Ok(false);
    }
    if dismissed {
        let trigger = match scope {
            DismissScope::Item => String::new(),
            DismissScope::Trigger => trigger,
        };
        conn.execute(
            "INSERT INTO suggestion_dismissals (profile, provider_id, item_id, trigger)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (profile, provider_id, item_id) DO UPDATE SET
                 trigger = CASE WHEN suggestion_dismissals.trigger = ''
                                THEN '' ELSE excluded.trigger END",
            params![profile, provider.id, id, trigger],
        )?;
    } else {
        conn.execute(
            "DELETE FROM suggestion_dismissals WHERE profile = ?1 AND provider_id = ?2 AND item_id = ?3",
            params![profile, provider.id, id],
        )?;
    }
    Ok(true)
}

/// Clears each trigger-scoped dismissal whose item is now published with
/// different content. An item the provider dropped keeps its dismissal for
/// when it returns unchanged.
pub(crate) fn prune_trigger_dismissals(
    conn: &Connection,
    profile: &str,
    provider_id: &str,
    items: &[&Suggestion],
) -> rusqlite::Result<()> {
    if items.is_empty() {
        return Ok(());
    }
    // One keyed lookup per published item, so the work tracks what the provider
    // publishes rather than the dismissal history it keeps.
    let mut stored = conn.prepare_cached(
        "SELECT trigger FROM suggestion_dismissals
         WHERE profile = ?1 AND provider_id = ?2 AND item_id = ?3 AND trigger <> ''",
    )?;
    let mut clear = conn.prepare_cached(
        "DELETE FROM suggestion_dismissals
         WHERE profile = ?1 AND provider_id = ?2 AND item_id = ?3 AND trigger <> ''",
    )?;
    for item in items {
        let Some(trigger) = stored
            .query_row(params![profile, provider_id, item.id], |row| {
                row.get::<_, String>(0)
            })
            .optional()?
        else {
            continue;
        };
        if trigger != trigger_hash(item) {
            clear.execute(params![profile, provider_id, item.id])?;
        }
    }
    Ok(())
}

/// Driven from the items table, capped per provider, so the read tracks live
/// items, not historical dismissals, which outlive the items they hide. The
/// trigger is empty for a permanent dismissal.
const LIVE_DISMISSALS_SQL: &str =
    "SELECT i.provider_id, i.item_id, d.trigger FROM suggestion_items i
     JOIN suggestion_dismissals d
       ON d.profile = i.profile AND d.provider_id = i.provider_id AND d.item_id = i.item_id
     WHERE i.profile = ?1";

/// Round-robin across providers in order, each keeping its own item order, so
/// a client reading a prefix of the snapshot sees every provider.
fn interleave(lists: Vec<Vec<Value>>) -> Vec<Value> {
    let mut iters: Vec<_> = lists.into_iter().map(Vec::into_iter).collect();
    let mut out = Vec::new();
    loop {
        let before = out.len();
        for it in &mut iters {
            out.extend(it.next());
        }
        if out.len() == before {
            return out;
        }
    }
}

pub fn snapshot(conn: &Connection, profile: &str, providers: &[Provider]) -> anyhow::Result<Value> {
    let dismissals: HashMap<(String, String), String> = conn
        .prepare(LIVE_DISMISSALS_SQL)?
        .query_map([profile], |row| {
            Ok(((row.get(0)?, row.get(1)?), row.get(2)?))
        })?
        .collect::<Result<_, _>>()?;
    let stored = provider_prefs(conn, profile)?;
    let order = ordered_indexes(providers, &stored);
    let mut out_providers = Vec::with_capacity(providers.len());
    let mut per_provider: Vec<Vec<Value>> = Vec::new();
    for &index in &order {
        let provider = &providers[index];
        let enabled = stored
            .get(&provider.id)
            .map_or(default_enabled(&provider.id), |p| p.0);
        let status: Option<(Option<String>, i64)> = conn
            .query_row(
                "SELECT error, updated_at FROM suggestion_providers WHERE profile = ?1 AND provider_id = ?2",
                params![profile, provider.id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let overrides = overrides(conn, profile, &provider.id)?;
        let mut entry = json!({
            "id": provider.id,
            "name": provider.name,
            "enabled": enabled,
            "status": match &status {
                None if provider.id == AGENT_PROVIDER_ID => "ok",
                None => "pending",
                Some((None, _)) => "ok",
                Some((Some(_), _)) => "error",
            },
            "sources": provider.spec.sources.iter().map(|s| json!({
                "criterion": s.criterion,
                "label": s.label,
                "description": s.description,
                "variables": s.variables,
                "enabled": effective_enabled(&provider.spec, &overrides, &s.criterion),
            })).collect::<Vec<_>>(),
            "checks": load_checks(conn, profile, &provider.id)?,
        });
        if provider.spec.uses_agent {
            entry["uses_agent"] = json!(true);
        }
        if let Some((error, updated_at)) = status {
            entry["updated_at"] = json!(updated_at);
            if let Some(message) = error {
                entry["error"] = json!(message);
                let label: Option<String> = conn
                    .query_row(
                        "SELECT label FROM suggestion_fixes WHERE profile = ?1 AND provider_id = ?2",
                        params![profile, provider.id],
                        |row| row.get(0),
                    )
                    .optional()?;
                if let Some(label) = label {
                    entry["fix"] = json!({ "label": label });
                }
            }
        }
        out_providers.push(entry);
        if !enabled {
            continue;
        }
        let mut items = Vec::new();
        for item in load_items(conn, profile, provider)? {
            let dismissal = dismissals.get(&(provider.id.clone(), item.id.clone()));
            let mut value = serde_json::to_value(&item)?;
            value["provider_id"] = json!(provider.id);
            value["dismissed"] = json!(dismissal.is_some());
            // A client echoes this on a trigger-scoped dismissal, so a dismissal
            // meant for the occurrence it showed cannot hide a newer one.
            value["trigger"] = json!(trigger_hash(&item));
            if let Some(trigger) = dismissal {
                value["dismissal"] = json!(if trigger.is_empty() {
                    "item"
                } else {
                    "trigger"
                });
            }
            items.push(value);
        }
        per_provider.push(items);
    }
    let out_items = interleave(per_provider);
    let order_ids: Vec<&str> = order.iter().map(|&i| providers[i].id.as_str()).collect();
    let prefs = prefs_json(load_prefs(conn, profile)?, &order_ids);
    Ok(json!({ "providers": out_providers, "items": out_items, "prefs": prefs }))
}

/// The primary Session of each linked item, as snapshot JSON keyed by
/// `(provider_id, id)`, for links whose Session is live. Trashed Sessions do not count.
pub fn started_sessions<'a>(
    links: &[Link],
    instances: impl IntoIterator<Item = &'a Instance>,
) -> HashMap<(String, String), Value> {
    let live: HashMap<&str, &Instance> = instances
        .into_iter()
        .filter(|inst| !inst.is_trashed())
        .map(|inst| (inst.id.as_str(), inst))
        .collect();
    links
        .iter()
        .filter_map(|link| {
            let inst = live.get(link.session_id.as_str())?;
            Some((
                (link.provider_id.clone(), link.item_id.clone()),
                json!({
                    "id": inst.id,
                    "started_via": link.started_via.as_str(),
                    "initial_prompt": link.started_via.prompt(),
                    "title": inst.title,
                    "status": inst.status.wire_str(),
                    "archived": inst.is_archived(),
                    "created_at": inst.created_at,
                }),
            ))
        })
        .collect()
}

/// Sets `started_session` on the snapshot items that have one.
pub fn attach_started(snapshot: &mut Value, started: &HashMap<(String, String), Value>) {
    let Some(items) = snapshot["items"].as_array_mut() else {
        return;
    };
    for item in items {
        let key = (
            item["provider_id"].as_str().unwrap_or_default().to_string(),
            item["id"].as_str().unwrap_or_default().to_string(),
        );
        if let Some(session) = started.get(&key) {
            item["started_session"] = session.clone();
        }
    }
}

pub(super) fn check_mapping_key(key: &str) -> Result<(), String> {
    if key.trim().is_empty() {
        return Err("mapping_key must not be empty".into());
    }
    if key.len() > MAX_KEY_BYTES {
        return Err(format!("mapping_key is limited to {MAX_KEY_BYTES} bytes"));
    }
    Ok(())
}

/// A mapping's paths as the registered paths they name, or the first
/// violation. Run before storing; stored rows may go stale afterwards.
pub fn normalize_mapping(
    mapping_key: &str,
    paths: &[String],
    registered: &[Project],
) -> Result<Vec<String>, String> {
    check_mapping_key(mapping_key)?;
    if paths.is_empty() || paths.len() > MAX_MAPPING_PROJECTS {
        return Err(format!(
            "projects must list 1 to {MAX_MAPPING_PROJECTS} registered projects"
        ));
    }
    let mut stored: Vec<String> = Vec::with_capacity(paths.len());
    let registered = prepare::Resolver::new(registered);
    for path in paths {
        let project = registered
            .path(path)
            .ok_or_else(|| format!("{path:?} is not exactly one registered project"))?;
        if stored.contains(&project.path) {
            return Err(format!("{path:?} is listed twice"));
        }
        stored.push(project.path);
    }
    Ok(stored)
}

pub fn put_mapping(
    conn: &Connection,
    profile: &str,
    provider_id: &str,
    mapping_key: &str,
    projects: &[String],
) -> anyhow::Result<()> {
    conn.execute(
        "INSERT INTO suggestion_mappings (profile, provider_id, mapping_key, projects_json)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (profile, provider_id, mapping_key) DO UPDATE SET projects_json = ?4",
        params![
            profile,
            provider_id,
            mapping_key,
            serde_json::to_string(projects)?
        ],
    )?;
    Ok(())
}

/// `true` when a row existed.
pub fn delete_mapping(
    conn: &Connection,
    profile: &str,
    provider_id: &str,
    mapping_key: &str,
) -> rusqlite::Result<bool> {
    let rows = conn.execute(
        "DELETE FROM suggestion_mappings WHERE profile = ?1 AND provider_id = ?2 AND mapping_key = ?3",
        params![profile, provider_id, mapping_key],
    )?;
    Ok(rows > 0)
}

pub(super) fn get_mapping(
    conn: &Connection,
    profile: &str,
    provider_id: &str,
    mapping_key: &str,
) -> anyhow::Result<Option<Vec<String>>> {
    let stored: Option<String> = conn
        .query_row(
            "SELECT projects_json FROM suggestion_mappings
             WHERE profile = ?1 AND provider_id = ?2 AND mapping_key = ?3",
            params![profile, provider_id, mapping_key],
            |row| row.get(0),
        )
        .optional()?;
    Ok(stored.map(|s| serde_json::from_str(&s)).transpose()?)
}

/// Every stored mapping of the profile, including those of inactive
/// providers, so orphaned rows stay visible and removable. Paths are returned
/// as stored, stale or not.
pub fn list_mappings(conn: &Connection, profile: &str) -> anyhow::Result<Value> {
    let rows: Vec<(String, String, String)> = conn
        .prepare(
            "SELECT provider_id, mapping_key, projects_json FROM suggestion_mappings
             WHERE profile = ?1 ORDER BY provider_id, mapping_key",
        )?
        .query_map([profile], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<Result<_, _>>()?;
    let mappings = rows
        .into_iter()
        .map(|(provider_id, mapping_key, projects)| {
            let projects: Vec<String> = serde_json::from_str(&projects)?;
            Ok(json!({ "provider_id": provider_id, "mapping_key": mapping_key, "projects": projects }))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    Ok(json!({ "mappings": mappings }))
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;

    #[test]
    fn dismissals_persist_across_publishes_and_need_a_live_item() {
        let conn = store();
        let p = provider();
        let dismiss = |id: &str, dismissed, scope| {
            set_dismissed(&conn, "p", &p, id, dismissed, scope, None).unwrap()
        };
        assert!(!dismiss("a", true, DismissScope::Item));
        publish(&conn, "p", &[item("a", "assigned")]);
        assert!(dismiss("a", true, DismissScope::Item));
        publish(&conn, "p", &[]);
        publish(&conn, "p", &[item("a", "assigned")]);
        assert_eq!(snap(&conn, "p")["items"][0]["dismissed"], true);
        assert_eq!(snap(&conn, "other")["items"], json!([]));
        assert!(dismiss("a", false, DismissScope::Item));
        assert_eq!(snap(&conn, "p")["items"][0]["dismissed"], false);
    }

    #[test]
    fn a_trigger_dismissal_lasts_until_the_item_changes() {
        let conn = store();
        let p = provider();
        publish(&conn, "p", &[item("a", "assigned")]);
        assert!(set_dismissed(&conn, "p", &p, "a", true, DismissScope::Trigger, None).unwrap());
        // The same occurrence published again stays hidden.
        publish(&conn, "p", &[item("a", "assigned")]);
        assert_eq!(snap(&conn, "p")["items"][0]["dismissed"], true);
        assert_eq!(snap(&conn, "p")["items"][0]["dismissal"], "trigger");
        // A new occurrence, same id, shows again.
        let mut changed = item("a", "assigned");
        changed.reason = "New comment".into();
        publish(&conn, "p", &[changed]);
        assert_eq!(snap(&conn, "p")["items"][0]["dismissed"], false);
        assert!(snap(&conn, "p")["items"][0].get("dismissal").is_none());
    }

    #[test]
    fn a_dismissal_for_a_replaced_occurrence_is_refused() {
        let conn = store();
        let p = provider();
        publish(&conn, "p", &[item("a", "assigned")]);
        let shown = trigger_hash(&item("a", "assigned"));
        let mut changed = item("a", "assigned");
        changed.reason = "New comment".into();
        publish(&conn, "p", &[changed]);
        assert!(!set_dismissed(
            &conn,
            "p",
            &p,
            "a",
            true,
            DismissScope::Trigger,
            Some(&shown)
        )
        .unwrap());
        assert_eq!(snap(&conn, "p")["items"][0]["dismissed"], false);
        let now = snap(&conn, "p")["items"][0]["trigger"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(
            set_dismissed(&conn, "p", &p, "a", true, DismissScope::Trigger, Some(&now)).unwrap()
        );
        assert_eq!(snap(&conn, "p")["items"][0]["dismissed"], true);
    }

    #[test]
    fn a_publication_validated_against_an_older_spec_stays_hidden() {
        let conn = store();
        let new = || {
            let mut p = provider();
            p.spec.sources[0].label = "Renamed".into();
            p
        };
        publish(&conn, "p", &[item("a", "assigned")]);
        snap(&conn, "p");
        assert_eq!(ids(&snapshot(&conn, "p", &[provider()]).unwrap()), ["a"]);

        // The manifest changed, the old worker's rows are still stored.
        assert!(ids(&snapshot(&conn, "p", &[new()]).unwrap()).is_empty());
        assert!(find_item(&conn, "p", &new(), "a").unwrap().is_none());
        assert!(!set_dismissed(&conn, "p", &new(), "a", true, DismissScope::Item, None).unwrap());

        // A late write under the old spec stays hidden; one under the new spec shows.
        publish(&conn, "p", &[item("a", "assigned")]);
        assert!(ids(&snapshot(&conn, "p", &[new()]).unwrap()).is_empty());
        set(
            &conn,
            "p",
            "acme.github",
            &new().spec,
            aoe_plugin_api::API_VERSION,
            &json!({ "items": [item("a", "assigned")] }),
        )
        .unwrap();
        assert_eq!(ids(&snapshot(&conn, "p", &[new()]).unwrap()), ["a"]);
    }

    #[test]
    fn default_profile_publishes_and_reads_under_the_effective_profile() {
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(dir.path());
        let host =
            crate::plugin::host_api::HostApiState::open(&dir.path().join("e.db"), "", 100).unwrap();
        host.with_suggestions_db(|conn, profile| {
            assert_eq!(profile, crate::session::config::effective_profile(""));
            assert!(!profile.is_empty());
            publish(conn, profile, &[item("a", "assigned")]);
        });
        host.with_suggestions_db(|conn, profile| {
            assert_eq!(ids(&snap(conn, profile)), ["a"]);
            assert!(ids(&snap(conn, "")).is_empty());
        });
    }
}
