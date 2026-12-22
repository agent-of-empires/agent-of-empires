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
        "work_item_changes",
        "work_items",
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
    let Some(spec) = &provider.spec else {
        return Ok(Vec::new());
    };
    let overrides = overrides(conn, profile, &provider.id)?;
    let rows: Vec<String> = conn
        .prepare(
            "SELECT item_json FROM suggestion_items
             WHERE profile = ?1 AND provider_id = ?2 AND spec_hash = ?3 ORDER BY position",
        )?
        .query_map(params![profile, provider.id, spec_hash(spec)], |row| {
            row.get(0)
        })?
        .collect::<Result<_, _>>()?;
    let mut items = Vec::with_capacity(rows.len());
    for row in rows {
        let item: Suggestion = serde_json::from_str(&row)?;
        if effective_enabled(spec, &overrides, &item.criterion) {
            items.push(item);
        }
    }
    Ok(items)
}

pub(crate) fn find_item(
    conn: &Connection,
    profile: &str,
    provider: &Provider,
    id: &str,
) -> anyhow::Result<Option<Suggestion>> {
    let Some(spec) = &provider.spec else {
        return Ok(None);
    };
    let stored: Option<String> = conn
        .query_row(
            "SELECT item_json FROM suggestion_items
             WHERE profile = ?1 AND provider_id = ?2 AND item_id = ?3 AND spec_hash = ?4",
            params![profile, provider.id, id, spec_hash(spec)],
            |row| row.get(0),
        )
        .optional()?;
    let Some(stored) = stored else {
        return Ok(None);
    };
    let item: Suggestion = serde_json::from_str(&stored)?;
    let overrides = overrides(conn, profile, &provider.id)?;
    Ok(effective_enabled(spec, &overrides, &item.criterion).then_some(item))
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

/// A provider's work-source override in this profile.
pub fn set_work_source(
    conn: &Connection,
    profile: &str,
    provider_id: &str,
    source_id: &str,
    enabled: bool,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO work_source_overrides (profile, provider_id, source_id, enabled)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (profile, provider_id, source_id) DO UPDATE SET enabled = ?4",
        params![profile, provider_id, source_id, enabled as i32],
    )?;
    Ok(())
}

/// The profile's switches for one provider's work sources; a source without a
/// row follows the manifest default.
pub(super) fn work_overrides(
    conn: &Connection,
    profile: &str,
    provider_id: &str,
) -> rusqlite::Result<HashMap<String, bool>> {
    conn.prepare(
        "SELECT source_id, enabled FROM work_source_overrides
         WHERE profile = ?1 AND provider_id = ?2",
    )?
    .query_map(params![profile, provider_id], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? != 0))
    })?
    .collect()
}

/// What a caller asked the work feed for. `since` selects change rows as well
/// as items newer than that cursor; `due_before` does not apply to changes,
/// which carry no due date.
#[derive(Debug, Default, Clone)]
pub struct WorkFilter {
    pub source: Option<String>,
    pub kind: Option<String>,
    pub state: Option<WorkState>,
    pub repo: Option<String>,
    pub due_before: Option<i64>,
    pub since: Option<i64>,
}

impl WorkFilter {
    fn matches(&self, item: &WorkItem) -> bool {
        self.source.as_ref().is_none_or(|s| *s == item.source_id)
            && self.kind.as_ref().is_none_or(|k| *k == item.kind)
            && self.state.as_ref().is_none_or(|s| *s == item.state)
            && self
                .repo
                .as_ref()
                .is_none_or(|r| Some(r) == item.repo.as_ref())
            && self
                .due_before
                .is_none_or(|due| item.due_at.is_some_and(|at| at <= due))
    }
}

/// The profile's work feed: the declared sources, the items the filter matches,
/// and the cursor a caller reads changes from.
pub fn work_feed(
    conn: &Connection,
    profile: &str,
    providers: &[Provider],
    filter: &WorkFilter,
) -> anyhow::Result<Value> {
    let prefs = provider_prefs(conn, profile)?;
    let mut sources = Vec::new();
    let mut enabled: HashMap<(String, String), bool> = HashMap::new();
    for provider in providers {
        let Some(spec) = &provider.work_sources else {
            continue;
        };
        let overrides = work_overrides(conn, profile, &provider.id)?;
        let provider_on = prefs
            .get(&provider.id)
            .map_or(default_enabled(&provider.id), |(on, _)| *on);
        for source in &spec.sources {
            let on = provider_on && work_effective_enabled(spec, &overrides, &source.source_id);
            enabled.insert((provider.id.clone(), source.source_id.clone()), on);
            sources.push(json!({
                "provider_id": provider.id,
                "provider_name": provider.name,
                "source_id": source.source_id,
                "label": source.label,
                "description": source.description,
                "enabled": on,
            }));
        }
    }

    let rows: Vec<(String, String, String, i64, String)> = conn
        .prepare(
            "SELECT provider_id, source_id, item_json, seq, spec_hash FROM work_items
             WHERE profile = ?1 ORDER BY seq DESC",
        )?
        .query_map([profile], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })?
        .collect::<Result<_, _>>()?;
    let mut items = Vec::new();
    for (provider_id, source_id, stored, seq, hash) in rows {
        let Some(provider) = providers.iter().find(|p| p.id == provider_id) else {
            continue;
        };
        let Some(spec) = &provider.work_sources else {
            continue;
        };
        if hash != spec_hash(spec)
            || !enabled
                .get(&(provider_id.clone(), source_id))
                .copied()
                .unwrap_or(false)
        {
            continue;
        }
        let item: WorkItem = serde_json::from_str(&stored)?;
        if !filter.matches(&item) || filter.since.is_some_and(|since| seq <= since) {
            continue;
        }
        let mut value = serde_json::to_value(&item)?;
        value["provider_id"] = json!(provider_id);
        value["provider_name"] = json!(provider.name);
        value["seq"] = json!(seq);
        items.push(value);
    }

    let mut out = json!({
        "sources": sources,
        "items": items,
        "cursor": cursor(conn, profile)?,
    });
    if let Some(since) = filter.since {
        out["changes"] = json!(changes(
            conn,
            profile,
            &enabled,
            filter.source.as_deref(),
            since
        )?);
    }
    Ok(out)
}

pub(super) fn cursor(conn: &Connection, profile: &str) -> rusqlite::Result<i64> {
    Ok(conn
        .query_row(
            "SELECT seq FROM work_item_cursors WHERE profile = ?1",
            [profile],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(0))
}

fn changes(
    conn: &Connection,
    profile: &str,
    enabled: &HashMap<(String, String), bool>,
    source: Option<&str>,
    since: i64,
) -> anyhow::Result<Vec<Value>> {
    let rows: Vec<(String, String, String, i64, String)> = conn
        .prepare(
            "SELECT provider_id, source_id, item_id, seq, change FROM work_item_changes
             WHERE profile = ?1 AND seq > ?2 ORDER BY seq",
        )?
        .query_map(params![profile, since], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })?
        .collect::<Result<_, _>>()?;
    let mut out = Vec::new();
    for (provider_id, source_id, item_id, seq, change) in rows {
        if source.is_some_and(|wanted| wanted != source_id)
            || !enabled
                .get(&(provider_id.clone(), source_id.clone()))
                .copied()
                .unwrap_or(false)
        {
            continue;
        }
        out.push(json!({
            "provider_id": provider_id,
            "source_id": source_id,
            "item_id": item_id,
            "change": change,
            "seq": seq,
        }));
    }
    Ok(out)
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
            "sources": provider.spec.iter().flat_map(|spec| {
                spec.sources.iter().map(|s| json!({
                    "criterion": s.criterion,
                    "label": s.label,
                    "description": s.description,
                    "variables": s.variables,
                    "enabled": effective_enabled(spec, &overrides, &s.criterion),
                }))
            }).collect::<Vec<_>>(),
            "checks": load_checks(conn, profile, &provider.id)?,
        });
        if provider.spec.as_ref().is_some_and(|spec| spec.uses_agent) {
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
            p.spec.as_mut().unwrap().sources[0].label = "Renamed".into();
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
            new().spec.as_ref().unwrap(),
            aoe_plugin_api::API_VERSION,
            &json!({ "items": [item("a", "assigned")] }),
        )
        .unwrap();
        assert_eq!(ids(&snapshot(&conn, "p", &[new()]).unwrap()), ["a"]);
    }

    #[test]
    fn work_feed_honours_source_switches_and_filters() {
        let conn = store();
        let p = work_provider();
        conn.execute(
            "INSERT INTO suggestion_provider_prefs (profile, provider_id, enabled) VALUES ('p', 'acme.github', 1)",
            [],
        )
        .unwrap();
        let feed = |filter: &WorkFilter| work_feed(&conn, "p", &[work_provider()], filter).unwrap();
        let result = publish_work(&conn, "p", &[work_item("issues", "1")]);
        assert_eq!(result["accepted"], 1);
        // `prs` defaults off, so its items are not stored.
        let result = publish_work(
            &conn,
            "p",
            &[work_item("issues", "1"), work_item("prs", "9")],
        );
        assert_eq!(result["accepted"], 1);
        assert_eq!(result["dropped"], 1);
        assert_eq!(
            feed(&WorkFilter::default())["items"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert!(feed(&WorkFilter::default())["changes"].is_null());

        set_work_source(&conn, "p", "acme.github", "prs", true).unwrap();
        let mut pr = work_item("prs", "9");
        pr.kind = "pr".into();
        pr.state = WorkState::InProgress;
        pr.due_at = Some(100);
        publish_work(&conn, "p", &[work_item("issues", "1"), pr]);
        assert_eq!(
            feed(&WorkFilter::default())["items"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        for (filter, expected) in [
            (
                WorkFilter {
                    source: Some("prs".into()),
                    ..Default::default()
                },
                vec!["9"],
            ),
            (
                WorkFilter {
                    kind: Some("pr".into()),
                    ..Default::default()
                },
                vec!["9"],
            ),
            (
                WorkFilter {
                    state: Some(WorkState::Todo),
                    ..Default::default()
                },
                vec!["1"],
            ),
            (
                WorkFilter {
                    repo: Some("other/repo".into()),
                    ..Default::default()
                },
                vec![],
            ),
            (
                WorkFilter {
                    due_before: Some(99),
                    ..Default::default()
                },
                vec![],
            ),
            (
                WorkFilter {
                    due_before: Some(100),
                    ..Default::default()
                },
                vec!["9"],
            ),
        ] {
            let ids: Vec<String> = feed(&filter)["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|i| i["item_id"].as_str().unwrap().to_string())
                .collect();
            assert_eq!(ids, expected, "{filter:?}");
        }
        assert!(
            work_feed(&conn, "other", &[p], &WorkFilter::default()).unwrap()["items"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn work_feed_reports_changes_after_a_cursor() {
        let conn = store();
        let p = work_provider();
        conn.execute(
            "INSERT INTO suggestion_provider_prefs (profile, provider_id, enabled) VALUES ('p', 'acme.github', 1)",
            [],
        )
        .unwrap();
        publish_work(
            &conn,
            "p",
            &[work_item("issues", "1"), work_item("issues", "2")],
        );
        let first = work_feed(&conn, "p", &[work_provider()], &WorkFilter::default()).unwrap();
        let cursor = first["cursor"].as_i64().unwrap();
        assert_eq!(cursor, 2);

        let mut moved = work_item("issues", "1");
        moved.state = WorkState::Done;
        publish_work(&conn, "p", &[moved]);
        let feed = work_feed(
            &conn,
            "p",
            &[p],
            &WorkFilter {
                since: Some(cursor),
                ..Default::default()
            },
        )
        .unwrap();
        let changes: Vec<(&str, &str)> = feed["changes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| {
                (
                    c["item_id"].as_str().unwrap(),
                    c["change"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(changes, [("1", "state_changed"), ("2", "closed")]);
        let items: Vec<&str> = feed["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["item_id"].as_str().unwrap())
            .collect();
        assert_eq!(items, ["1"]);
        assert!(feed["cursor"].as_i64().unwrap() > cursor);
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
