//! Worker RPC intake: validation of published items, checks and sources.

use super::*;

pub(crate) fn sources(
    conn: &Connection,
    profile: &str,
    provider_id: &str,
    spec: &SuggestionsSpec,
) -> Result<Value, DispatchError> {
    let overrides = overrides(conn, profile, provider_id).map_err(db_error)?;
    let sources: Vec<Value> = spec
        .sources
        .iter()
        .map(|s| json!({ "criterion": s.criterion, "enabled": effective_enabled(spec, &overrides, &s.criterion) }))
        .collect();
    Ok(json!({ "sources": sources }))
}

pub fn set(
    conn: &Connection,
    profile: &str,
    provider_id: &str,
    spec: &SuggestionsSpec,
    api_version: u32,
    params: &Value,
) -> Result<Value, DispatchError> {
    set_at(
        conn,
        profile,
        provider_id,
        spec,
        api_version,
        params,
        crate::time::Timestamp::now().as_unix_secs(),
    )
}

fn set_at(
    conn: &Connection,
    profile: &str,
    provider_id: &str,
    spec: &SuggestionsSpec,
    api_version: u32,
    params: &Value,
    now: i64,
) -> Result<Value, DispatchError> {
    let request: SetSuggestions = serde_json::from_value(params.clone()).map_err(|e| {
        DispatchError::invalid_params(format!("invalid suggestions.set params: {e}"))
    })?;
    let total = request.items.len();
    // `unchecked_`: the connection is only reachable as `&Connection` behind the host mutex.
    // Immediate takes the write lock before the reconciliation reads.
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)
        .map_err(db_error)?;
    let overrides = overrides(&tx, profile, provider_id).map_err(db_error)?;
    let validated =
        validate_items(spec, api_version, request.items).map_err(DispatchError::invalid_params)?;
    let renames = item_renames(&validated);
    let published_hashes: HashMap<String, String> = validated
        .iter()
        .map(|item| (item.id.clone(), trigger_hash(item)))
        .collect();
    apply_item_renames(&tx, profile, provider_id, &renames, &published_hashes).map_err(db_error)?;
    let accepted: Vec<Suggestion> = validated
        .into_iter()
        .filter(|item| effective_enabled(spec, &overrides, &item.criterion))
        .collect();
    let first_stale: HashMap<String, i64> = tx
        .prepare(
            "SELECT item_id, since FROM suggestion_stale WHERE profile = ?1 AND provider_id = ?2",
        )
        .and_then(|mut q| {
            q.query_map(params![profile, provider_id], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect()
        })
        .map_err(db_error)?;
    // A stale item keeps the time it first went stale and expires after the TTL.
    // An expired item's time is kept too, so republishing it stale cannot start a new day.
    let mut stale_since: Vec<(&str, i64)> = Vec::new();
    let mut kept = Vec::with_capacity(accepted.len());
    for item in &accepted {
        if item.stale {
            let since = first_stale.get(&item.id).copied().unwrap_or(now);
            stale_since.push((item.id.as_str(), since));
            if now - since > STALE_TTL_SECS {
                continue;
            }
        }
        kept.push(item);
    }
    tx.execute(
        "DELETE FROM suggestion_stale WHERE profile = ?1 AND provider_id = ?2",
        params![profile, provider_id],
    )
    .map_err(db_error)?;
    for (id, since) in &stale_since {
        tx.execute(
            "INSERT INTO suggestion_stale (profile, provider_id, item_id, since) VALUES (?1, ?2, ?3, ?4)",
            params![profile, provider_id, id, since],
        )
        .map_err(db_error)?;
    }
    tx.execute(
        "DELETE FROM suggestion_items WHERE profile = ?1 AND provider_id = ?2",
        params![profile, provider_id],
    )
    .map_err(db_error)?;
    let hash = spec_hash(spec);
    for (position, item) in kept.iter().enumerate() {
        let json = serde_json::to_string(item)
            .map_err(|e| DispatchError::internal(format!("encode suggestion: {e}")))?;
        tx.execute(
            "INSERT INTO suggestion_items (profile, provider_id, item_id, item_json, position, spec_hash) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![profile, provider_id, item.id, json, position as i64, hash],
        )
        .map_err(db_error)?;
    }
    prune_trigger_dismissals(&tx, profile, provider_id, &kept).map_err(db_error)?;
    record_status(&tx, profile, provider_id, None).map_err(db_error)?;
    tx.commit().map_err(db_error)?;
    Ok(json!({ "ok": true, "accepted": kept.len(), "dropped": total - kept.len() }))
}

/// Old-to-new item ids the provider named in `previous_ids`, in order.
fn item_renames(published: &[Suggestion]) -> Vec<(String, String)> {
    let mut renames = Vec::new();
    for item in published {
        for old in &item.previous_ids {
            if old != &item.id {
                let rename = (old.clone(), item.id.clone());
                if !renames.contains(&rename) {
                    renames.push(rename);
                }
            }
        }
    }
    renames
}

const SINGLE_ROW_TABLES: [&str; 4] = [
    "suggestion_links",
    "suggestion_auto_started",
    "suggestion_auto_skips",
    "suggestion_stale",
];
const SESSION_TABLE: &str = "suggestion_auto_sessions";

struct RenamePair {
    old: String,
    new: String,
    order: usize,
    ledger: Option<RenameEntry>,
    blocked: HashMap<String, String>,
}

struct MoveEdge {
    pair: usize,
    old: String,
    new: String,
    order: usize,
    fingerprint: String,
}

/// Moves persisted per-item state from old ids to their new ids. Each pair is
/// recorded once, even when its rows stay behind because another row occupies
/// the destination; a blocked move is retried only for the source row it saw.
fn apply_item_renames(
    tx: &rusqlite::Transaction<'_>,
    profile: &str,
    provider_id: &str,
    renames: &[(String, String)],
    published_hashes: &HashMap<String, String>,
) -> rusqlite::Result<()> {
    let mut pending_by_old: HashMap<String, (RenameEntry, String, String)> = HashMap::new();
    for (entry, old, new) in pending_renames(tx, profile, provider_id)? {
        if let Some((previous, _, _)) =
            pending_by_old.insert(old.clone(), (entry, old.clone(), new))
        {
            update_rename_blocked(tx, previous.id, "")?;
        }
    }
    let declared_order: Vec<(String, String)> = renames
        .iter()
        .map(|(old, new)| (old.clone(), new.clone()))
        .collect();
    let mut pairs: Vec<RenamePair> = Vec::new();
    for (order, (old, new)) in declared_order.iter().enumerate() {
        let Some(entry) = latest_rename(tx, profile, provider_id, old, new, renames)? else {
            if let Some((pending, _, _)) = pending_by_old.remove(old) {
                update_rename_blocked(tx, pending.id, "")?;
            }
            pairs.push(RenamePair {
                old: old.clone(),
                new: new.clone(),
                order,
                ledger: None,
                blocked: HashMap::new(),
            });
            continue;
        };
        if entry.blocked.is_empty() {
            if let Some((pending, _, _)) = pending_by_old.remove(old) {
                update_rename_blocked(tx, pending.id, "")?;
            }
            continue;
        }
        if let Some((previous, _, _)) = pending_by_old.remove(old) {
            if previous.id != entry.id {
                update_rename_blocked(tx, previous.id, "")?;
            }
        }
        let blocked = entry.blocked.clone();
        pairs.push(RenamePair {
            old: old.clone(),
            new: new.clone(),
            order,
            ledger: Some(entry),
            blocked,
        });
    }
    let mut pending: Vec<_> = pending_by_old.into_values().collect();
    pending.sort_by_key(|(entry, _, _)| (entry.batch, entry.id));
    for (index, (entry, old, new)) in pending.into_iter().enumerate() {
        let blocked = entry.blocked.clone();
        pairs.push(RenamePair {
            old,
            new,
            order: 1_000_000 + index,
            ledger: Some(entry),
            blocked,
        });
    }
    if pairs.is_empty() {
        return Ok(());
    }
    reconcile_dismissals(tx, profile, provider_id, &mut pairs, published_hashes)?;
    for table in SINGLE_ROW_TABLES {
        reconcile_single_table(tx, profile, provider_id, table, &mut pairs)?;
    }
    reconcile_sessions(tx, profile, provider_id, &mut pairs)?;
    let mut batch: Option<i64> = None;
    for pair in pairs {
        let blocked = blocked_json(&pair.blocked);
        match pair.ledger {
            None => {
                let current = match batch {
                    Some(current) => current,
                    None => {
                        let current = next_rename_batch(tx, profile, provider_id)?;
                        batch = Some(current);
                        current
                    }
                };
                record_rename(
                    tx,
                    profile,
                    provider_id,
                    &pair.old,
                    &pair.new,
                    current,
                    &blocked,
                )?;
            }
            Some(entry) => {
                if blocked != blocked_json(&entry.blocked) {
                    update_rename_blocked(tx, entry.id, &blocked)?;
                }
            }
        }
    }
    Ok(())
}

/// Merges each destination's own dismissal with those of its previous IDs
/// once, keeping the best and dropping the rest, so a later restore cannot be
/// undone by replaying the rename.
fn reconcile_dismissals(
    tx: &rusqlite::Transaction<'_>,
    profile: &str,
    provider_id: &str,
    pairs: &mut [RenamePair],
    published_hashes: &HashMap<String, String>,
) -> rusqlite::Result<()> {
    let old_ids: HashSet<String> = pairs
        .iter()
        .filter(|pair| pair.ledger.is_none())
        .map(|pair| pair.old.clone())
        .collect();
    for pair in pairs.iter_mut() {
        pair.blocked.remove("suggestion_dismissals");
    }
    if old_ids.is_empty() {
        return Ok(());
    }
    let mut ids: BTreeSet<String> = BTreeSet::new();
    for pair in pairs.iter().filter(|pair| pair.ledger.is_none()) {
        ids.insert(pair.old.clone());
        ids.insert(pair.new.clone());
    }
    let mut read = tx.prepare_cached(
        "SELECT trigger FROM suggestion_dismissals
         WHERE profile = ?1 AND provider_id = ?2 AND item_id = ?3",
    )?;
    let mut triggers: HashMap<String, String> = HashMap::new();
    for id in &ids {
        if let Some(trigger) = read
            .query_row(params![profile, provider_id, id], |row| row.get(0))
            .optional()?
        {
            triggers.insert(id.clone(), trigger);
        }
    }
    // dest -> (rank, order, trigger)
    let mut best: BTreeMap<String, (u8, usize, String)> = BTreeMap::new();
    let mut consider = |dest: &str, trigger: &str, order: usize| {
        let rank = if trigger.is_empty() {
            0
        } else if published_hashes.get(dest).map(String::as_str) == Some(trigger) {
            1
        } else {
            2
        };
        if best
            .get(dest)
            .is_none_or(|(current_rank, current_order, _)| {
                (rank, order) < (*current_rank, *current_order)
            })
        {
            best.insert(dest.to_string(), (rank, order, trigger.to_string()));
        }
    };
    for dest in &ids {
        if !old_ids.contains(dest.as_str()) {
            if let Some(trigger) = triggers.get(dest) {
                consider(dest, trigger, 0);
            }
        }
    }
    for pair in pairs.iter().filter(|pair| pair.ledger.is_none()) {
        if let Some(trigger) = triggers.get(&pair.old) {
            consider(&pair.new, trigger, pair.order + 1);
        }
    }
    let mut delete = tx.prepare_cached(
        "DELETE FROM suggestion_dismissals
         WHERE profile = ?1 AND provider_id = ?2 AND item_id = ?3",
    )?;
    for id in &ids {
        delete.execute(params![profile, provider_id, id])?;
    }
    let mut insert = tx.prepare_cached(
        "INSERT INTO suggestion_dismissals (profile, provider_id, item_id, trigger)
         VALUES (?1, ?2, ?3, ?4)",
    )?;
    for (dest, (_, _, trigger)) in best {
        insert.execute(params![profile, provider_id, dest, trigger])?;
    }
    Ok(())
}

fn reconcile_single_table(
    tx: &rusqlite::Transaction<'_>,
    profile: &str,
    provider_id: &str,
    table: &str,
    pairs: &mut [RenamePair],
) -> rusqlite::Result<()> {
    let mut edges: Vec<MoveEdge> = Vec::new();
    for (index, pair) in pairs.iter_mut().enumerate() {
        let fingerprint = if pair.ledger.is_none() {
            match row_fingerprint(tx, table, profile, provider_id, &pair.old)? {
                Some(fingerprint) => fingerprint,
                None => continue,
            }
        } else {
            let Some(stored) = pair.blocked.get(table).cloned() else {
                continue;
            };
            match row_fingerprint(tx, table, profile, provider_id, &pair.old)? {
                Some(current) if current == stored => current,
                _ => {
                    pair.blocked.remove(table);
                    continue;
                }
            }
        };
        edges.push(MoveEdge {
            pair: index,
            old: pair.old.clone(),
            new: pair.new.clone(),
            order: pair.order,
            fingerprint,
        });
    }
    if edges.is_empty() {
        return Ok(());
    }
    let old_to_edge: HashMap<&str, usize> = edges
        .iter()
        .enumerate()
        .map(|(index, edge)| (edge.old.as_str(), index))
        .collect();
    let mut selected: HashSet<usize> = HashSet::new();
    let mut dropped: HashSet<usize> = HashSet::new();
    let mut claimed: HashSet<String> = HashSet::new();
    let mut leaving: HashSet<String> = HashSet::new();
    let mut done: HashSet<String> = HashSet::new();
    // Cycles are swaps, so select them before an alias into a cycle can take
    // the slot one of its members leaves.
    for start in 0..edges.len() {
        if done.contains(&edges[start].old) {
            continue;
        }
        let mut path: Vec<usize> = Vec::new();
        let mut seen: HashMap<String, usize> = HashMap::new();
        let mut current = edges[start].old.clone();
        loop {
            if done.contains(&current) {
                break;
            }
            if let Some(&at) = seen.get(&current) {
                for &edge in &path[at..] {
                    selected.insert(edge);
                }
                break;
            }
            let Some(&edge) = old_to_edge.get(current.as_str()) else {
                break;
            };
            seen.insert(current.clone(), path.len());
            path.push(edge);
            current = edges[edge].new.clone();
        }
        for edge in path {
            done.insert(edges[edge].old.clone());
        }
    }
    for &edge in &selected {
        claimed.insert(edges[edge].new.clone());
        leaving.insert(edges[edge].old.clone());
    }
    let mut remaining: HashSet<usize> = (0..edges.len())
        .filter(|index| !selected.contains(index))
        .collect();
    remaining.retain(|&edge| {
        if claimed.contains(&edges[edge].new) {
            dropped.insert(edge);
            false
        } else {
            true
        }
    });
    loop {
        let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
        for &edge in &remaining {
            let target = &edges[edge].new;
            if claimed.contains(target) {
                dropped.insert(edge);
                continue;
            }
            let free = !table_has_state(tx, table, profile, provider_id, target)?
                || leaving.contains(target);
            if free {
                groups.entry(target.clone()).or_default().push(edge);
            }
        }
        if groups.is_empty() {
            break;
        }
        let mut chosen: Vec<usize> = Vec::new();
        for mut group in groups.into_values() {
            group.sort_by_key(|&edge| edges[edge].order);
            let best = group[0];
            chosen.push(best);
            for &edge in &group[1..] {
                dropped.insert(edge);
            }
        }
        for edge in chosen {
            if remaining.remove(&edge) {
                selected.insert(edge);
                claimed.insert(edges[edge].new.clone());
                leaving.insert(edges[edge].old.clone());
            }
        }
        remaining.retain(|&edge| {
            if claimed.contains(&edges[edge].new) {
                dropped.insert(edge);
                false
            } else {
                true
            }
        });
        if remaining.is_empty() {
            break;
        }
    }
    // Two phases keep an id swap from overwriting the other row.
    let mut staged = Vec::with_capacity(selected.len());
    for &edge_index in &selected {
        let edge = &edges[edge_index];
        let temp = format!("__reconcile__{}", uuid::Uuid::new_v4().simple());
        let changed = tx.execute(
            &format!(
                "UPDATE {table} SET item_id = ?4
                 WHERE profile = ?1 AND provider_id = ?2 AND item_id = ?3"
            ),
            params![profile, provider_id, &edge.old, &temp],
        )?;
        if changed > 0 {
            staged.push((temp, edge.new.clone()));
        }
    }
    for (temp, new) in staged {
        tx.execute(
            &format!(
                "UPDATE {table} SET item_id = ?4
                 WHERE profile = ?1 AND provider_id = ?2 AND item_id = ?3"
            ),
            params![profile, provider_id, &temp, &new],
        )?;
    }
    // Stale cutoffs are not exclusive: a source whose row stays behind (blocked
    // by the destination or dropped for another previous ID) still has a cutoff
    // that applies. Keep the earlier of the two instead of losing it when the
    // source row is discarded.
    let mut folded: HashSet<usize> = HashSet::new();
    if table == "suggestion_stale" {
        for (edge_index, edge) in edges.iter().enumerate() {
            if selected.contains(&edge_index) {
                continue;
            }
            let source: Option<i64> = tx
                .query_row(
                    "SELECT since FROM suggestion_stale
                     WHERE profile = ?1 AND provider_id = ?2 AND item_id = ?3",
                    params![profile, provider_id, &edge.old],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(source) = source {
                let destination: Option<i64> = tx
                    .query_row(
                        "SELECT since FROM suggestion_stale
                         WHERE profile = ?1 AND provider_id = ?2 AND item_id = ?3",
                        params![profile, provider_id, &edge.new],
                        |row| row.get(0),
                    )
                    .optional()?;
                match destination {
                    Some(destination) => {
                        tx.execute(
                            "UPDATE suggestion_stale SET since = ?4
                             WHERE profile = ?1 AND provider_id = ?2 AND item_id = ?3",
                            params![profile, provider_id, &edge.new, source.min(destination)],
                        )?;
                    }
                    None => {
                        tx.execute(
                            "UPDATE suggestion_stale SET item_id = ?4
                             WHERE profile = ?1 AND provider_id = ?2 AND item_id = ?3",
                            params![profile, provider_id, &edge.old, &edge.new],
                        )?;
                    }
                }
                tx.execute(
                    "DELETE FROM suggestion_stale
                     WHERE profile = ?1 AND provider_id = ?2 AND item_id = ?3",
                    params![profile, provider_id, &edge.old],
                )?;
            }
            folded.insert(edge_index);
        }
    }
    for (edge_index, edge) in edges.iter().enumerate() {
        if selected.contains(&edge_index)
            || dropped.contains(&edge_index)
            || folded.contains(&edge_index)
        {
            pairs[edge.pair].blocked.remove(table);
        } else {
            pairs[edge.pair]
                .blocked
                .insert(table.to_string(), edge.fingerprint.clone());
        }
    }
    Ok(())
}

fn reconcile_sessions(
    tx: &rusqlite::Transaction<'_>,
    profile: &str,
    provider_id: &str,
    pairs: &mut [RenamePair],
) -> rusqlite::Result<()> {
    let mut moves: Vec<(String, String)> = Vec::new();
    for pair in pairs.iter_mut() {
        let participates = pair.ledger.is_none() || pair.blocked.contains_key(SESSION_TABLE);
        if !participates {
            continue;
        }
        if table_has_state(tx, SESSION_TABLE, profile, provider_id, &pair.old)? {
            moves.push((pair.old.clone(), pair.new.clone()));
        }
        pair.blocked.remove(SESSION_TABLE);
    }
    let mut staged = Vec::with_capacity(moves.len());
    for (old, new) in moves {
        let temp = format!("__reconcile__{}", uuid::Uuid::new_v4().simple());
        let changed = tx.execute(
            &format!(
                "UPDATE {SESSION_TABLE} SET item_id = ?4
                 WHERE profile = ?1 AND provider_id = ?2 AND item_id = ?3"
            ),
            params![profile, provider_id, &old, &temp],
        )?;
        if changed > 0 {
            staged.push((temp, new));
        }
    }
    for (temp, new) in staged {
        tx.execute(
            &format!(
                "UPDATE {SESSION_TABLE} SET item_id = ?4
                 WHERE profile = ?1 AND provider_id = ?2 AND item_id = ?3"
            ),
            params![profile, provider_id, &temp, &new],
        )?;
    }
    Ok(())
}

pub(crate) fn error(
    conn: &Connection,
    profile: &str,
    provider_id: &str,
    params: &Value,
) -> Result<Value, DispatchError> {
    let request: SuggestionsError = serde_json::from_value(params.clone()).map_err(|e| {
        DispatchError::invalid_params(format!("invalid suggestions.error params: {e}"))
    })?;
    if request.message.len() > MAX_ERROR_BYTES {
        return Err(DispatchError::invalid_params(format!(
            "suggestions.error message is limited to {MAX_ERROR_BYTES} bytes"
        )));
    }
    if let Some(fix) = &request.fix {
        validate_fix(fix).map_err(DispatchError::invalid_params)?;
    }
    let tx = conn.unchecked_transaction().map_err(db_error)?;
    record_status(&tx, profile, provider_id, Some(&request.message)).map_err(db_error)?;
    if let Some(fix) = &request.fix {
        tx.execute(
            "INSERT INTO suggestion_fixes (profile, provider_id, label, method) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (profile, provider_id) DO UPDATE SET label = ?3, method = ?4",
            params![profile, provider_id, fix.label, fix.method],
        )
        .map_err(db_error)?;
    }
    tx.commit().map_err(db_error)?;
    Ok(json!({ "ok": true }))
}

/// Replaces the provider's whole check list.
pub(crate) fn set_checks(
    conn: &Connection,
    profile: &str,
    provider_id: &str,
    params: &Value,
) -> Result<Value, DispatchError> {
    let request: SetChecks = serde_json::from_value(params.clone()).map_err(|e| {
        DispatchError::invalid_params(format!("invalid suggestions.checks.set params: {e}"))
    })?;
    validate_checks(&request.checks).map_err(DispatchError::invalid_params)?;
    let json = serde_json::to_string(&request.checks)
        .map_err(|e| DispatchError::internal(format!("encode checks: {e}")))?;
    conn.execute(
        "INSERT INTO suggestion_checks (profile, provider_id, checks_json) VALUES (?1, ?2, ?3)
         ON CONFLICT (profile, provider_id) DO UPDATE SET checks_json = ?3",
        params![profile, provider_id, json],
    )
    .map_err(db_error)?;
    Ok(json!({ "ok": true, "stored": request.checks.len() }))
}

fn validate_fix(fix: &SuggestionFix) -> Result<(), String> {
    if fix.label.trim().is_empty() || fix.label.len() > MAX_FIX_BYTES {
        return Err(format!(
            "fix label must be non-empty and at most {MAX_FIX_BYTES} bytes"
        ));
    }
    let name = fix.method.strip_prefix(SUGGESTIONS_FIX_PREFIX);
    let valid = fix.method.len() <= MAX_FIX_BYTES
        && name.is_some_and(|n| {
            !n.is_empty()
                && n.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
        });
    if !valid {
        return Err(format!(
            "fix method must be {SUGGESTIONS_FIX_PREFIX}<name> of at most {MAX_FIX_BYTES} bytes, using a-z 0-9 . _ -"
        ));
    }
    Ok(())
}

fn validate_checks(checks: &[SetupCheck]) -> Result<(), String> {
    if checks.len() > MAX_CHECKS {
        return Err(format!(
            "suggestions.checks.set accepts at most {MAX_CHECKS} checks"
        ));
    }
    let mut ids = HashSet::new();
    for check in checks {
        let id = &check.id;
        if id.trim().is_empty() || check.label.trim().is_empty() {
            return Err(format!("check {id:?}: id and label must not be empty"));
        }
        let bounded = [
            ("id", id.len(), MAX_KEY_BYTES),
            ("label", check.label.len(), MAX_TITLE_BYTES),
            ("detail", check.detail.len(), MAX_CHECK_TEXT_BYTES),
            ("fix", check.fix.len(), MAX_CHECK_TEXT_BYTES),
        ];
        if let Some((name, _, max)) = bounded.iter().find(|(_, len, max)| len > max) {
            return Err(format!("check {id:?}: {name} is limited to {max} bytes"));
        }
        if !ids.insert(id.as_str()) {
            return Err(format!("duplicate check id {id:?}"));
        }
    }
    Ok(())
}

/// Returns every validated item, enabled or not, or the first contract violation.
fn validate_items(
    spec: &SuggestionsSpec,
    api_version: u32,
    items: Vec<Suggestion>,
) -> Result<Vec<Suggestion>, String> {
    if items.len() > MAX_ITEMS {
        return Err(format!("suggestions.set accepts at most {MAX_ITEMS} items"));
    }
    let mut ids = HashSet::new();
    let mut previous_ids = HashSet::new();
    for item in &items {
        // `author` arrived in api_version 33; older workers must not publish it.
        if item.author.is_some() && api_version < AUTHOR_API_VERSION {
            return Err(format!(
                "suggestion {:?}: author requires api_version >= {AUTHOR_API_VERSION}",
                item.id
            ));
        }
        if !item.previous_ids.is_empty() && api_version < PREVIOUS_IDS_API_VERSION {
            return Err(format!(
                "suggestion {:?}: previous_ids requires api_version >= {PREVIOUS_IDS_API_VERSION}",
                item.id
            ));
        }
        validate_item(spec, item, false)?;
        if !ids.insert(item.id.as_str()) {
            return Err(format!("duplicate suggestion id {:?}", item.id));
        }
        for old in &item.previous_ids {
            if !previous_ids.insert(old.as_str()) {
                return Err(format!(
                    "suggestion {:?}: duplicate previous id {:?}",
                    item.id, old
                ));
            }
        }
    }
    Ok(items)
}

/// `link_optional` lets an item with no `source_url` through: the built-in
/// provider's items come from a session, not a web page.
pub(super) fn validate_item(
    spec: &SuggestionsSpec,
    item: &Suggestion,
    link_optional: bool,
) -> Result<(), String> {
    let id = &item.id;
    let source = spec
        .sources
        .iter()
        .find(|s| s.criterion == item.criterion)
        .ok_or_else(|| format!("undeclared suggestion criterion {:?}", item.criterion))?;
    for (name, value) in [
        ("id", id),
        ("title", &item.title),
        ("source_ref", &item.source_ref),
    ] {
        if value.trim().is_empty() {
            return Err(format!("suggestion {id:?}: {name} must not be empty"));
        }
    }
    if let Some(author) = &item.author {
        if author.trim().is_empty() {
            return Err(format!("suggestion {id:?}: author must not be empty"));
        }
        if author.chars().any(char::is_control) {
            return Err(format!(
                "suggestion {id:?}: author must not contain control characters"
            ));
        }
    }
    if item.previous_ids.len() > MAX_PREVIOUS_IDS {
        return Err(format!(
            "suggestion {id:?}: previous_ids accepts at most {MAX_PREVIOUS_IDS} ids"
        ));
    }
    for old in &item.previous_ids {
        if old.trim().is_empty() {
            return Err(format!(
                "suggestion {id:?}: previous_ids must not contain an empty id"
            ));
        }
        if old.len() > MAX_KEY_BYTES {
            return Err(format!(
                "suggestion {id:?}: previous_ids ids are limited to {MAX_KEY_BYTES} bytes"
            ));
        }
        if old == id {
            return Err(format!(
                "suggestion {id:?}: previous_ids must not contain its own id"
            ));
        }
    }
    let bounded = [
        ("id", id.len(), MAX_KEY_BYTES),
        ("title", item.title.len(), MAX_TITLE_BYTES),
        ("reason", item.reason.len(), MAX_REASON_BYTES),
        ("source_url", item.source_url.len(), MAX_URL_BYTES),
        ("source_ref", item.source_ref.len(), MAX_URL_BYTES),
        ("preview", item.preview.len(), MAX_PREVIEW_BYTES),
        (
            "author",
            item.author.as_ref().map_or(0, String::len),
            MAX_TITLE_BYTES,
        ),
        ("draft.title", item.draft.title.len(), MAX_TITLE_BYTES),
        (
            "draft.prompt",
            item.draft.prompt.len(),
            MAX_INITIAL_PROMPT_BYTES,
        ),
        (
            "project",
            item.project.as_ref().map_or(0, String::len),
            MAX_PROJECT_BYTES,
        ),
    ];
    if let Some((name, _, max)) = bounded.iter().find(|(_, len, max)| len > max) {
        return Err(format!(
            "suggestion {id:?}: {name} is limited to {max} bytes"
        ));
    }
    if let Some(key) = &item.mapping_key {
        check_mapping_key(key).map_err(|e| format!("suggestion {id:?}: {e}"))?;
    }
    if !(link_optional && item.source_url.is_empty()) && !is_http_url(&item.source_url) {
        return Err(format!(
            "suggestion {id:?}: source_url must be an http(s) URL"
        ));
    }
    let declared: BTreeSet<&str> = source.variables.iter().map(String::as_str).collect();
    let given: BTreeSet<&str> = item.variables.keys().map(String::as_str).collect();
    if declared != given {
        return Err(format!(
            "suggestion {id:?}: variables must be exactly the ones source {:?} declares",
            source.criterion
        ));
    }
    if item
        .variables
        .values()
        .any(|v| v.len() > MAX_VARIABLE_VALUE_BYTES)
    {
        return Err(format!(
            "suggestion {id:?}: variable values are limited to {MAX_VARIABLE_VALUE_BYTES} bytes"
        ));
    }
    Ok(())
}

/// An http(s) URL whose displayed host is the host a browser opens: ASCII
/// only, and an authority that is non-empty, has no userinfo and no
/// percent-encoding (browsers decode it before IDNA), and names a host.
fn is_http_url(url: &str) -> bool {
    if !url.is_ascii() || url.contains(|c: char| c.is_whitespace() || c.is_control() || c == '\\') {
        return false;
    }
    let Some((scheme, rest)) = url.split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return false;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty() || authority.contains(['@', '%']) || authority.starts_with(':') {
        return false;
    }
    // A bracketed IPv6 host keeps its colons and must end at `]` or `]:port`;
    // otherwise a single colon starts the port.
    let port = match authority.strip_prefix('[') {
        Some(v6) => match v6.split_once(']') {
            Some((_, "")) => None,
            Some((_, tail)) => match tail.strip_prefix(':') {
                Some(port) => Some(port),
                None => return false,
            },
            None => return false,
        },
        None if authority.matches(':').count() > 1 => return false,
        None => authority.split_once(':').map(|(_, port)| port),
    };
    port.is_none_or(|port| {
        port.bytes().all(|b| b.is_ascii_digit()) && (port.is_empty() || port.parse::<u16>().is_ok())
    })
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;

    #[test]
    fn contract_violations_are_rejected() {
        type Mutate = fn(&mut Suggestion);
        let cases: [(&str, Mutate); 25] = [
            ("undeclared", |i| i.criterion = "nope".into()),
            ("must not be empty", |i| i.title = " ".into()),
            ("http(s)", |i| i.source_url = "javascript:alert(1)".into()),
            ("http(s)", |i| i.source_url = "https://".into()),
            ("http(s)", |i| i.source_url = "https:///x".into()),
            ("http(s)", |i| i.source_url = "https://#f".into()),
            ("http(s)", |i| i.source_url = "https://:80/x".into()),
            ("http(s)", |i| {
                i.source_url = "https://real.com@evil.com/".into()
            }),
            ("http(s)", |i| {
                i.source_url = "https://exam\u{200b}ple.com/".into()
            }),
            ("http(s)", |i| {
                i.source_url = "https://%65xample.com/".into()
            }),
            ("http(s)", |i| {
                i.source_url = "https://exam%E2%80%8Bple.com/".into()
            }),
            ("http(s)", |i| i.source_url = "data:text/html,x".into()),
            ("http(s)", |i| i.source_url = "file:///etc/passwd".into()),
            ("http(s)", |i| i.source_url = "ftp://h/".into()),
            ("limited to 2048", |i| {
                i.source_url = format!("https://h/{}", "x".repeat(2040))
            }),
            ("limited to 256", |i| i.id = "x".repeat(257)),
            ("limited to 16384", |i| {
                i.preview = "x".repeat(16 * 1024 + 1)
            }),
            ("variables must be exactly", |i| i.variables.clear()),
            ("variables must be exactly", |i| {
                i.variables.insert("extra".into(), "v".into());
            }),
            ("mapping_key must not be empty", |i| {
                i.mapping_key = Some(" ".into())
            }),
            ("mapping_key is limited", |i| {
                i.mapping_key = Some("k".repeat(257))
            }),
            ("variable values", |i| {
                i.variables.insert("repo".into(), "x".repeat(2049));
            }),
            ("author must not be empty", |i| i.author = Some(" ".into())),
            ("control characters", |i| i.author = Some("a\u{0}b".into())),
            ("limited to 512", |i| i.author = Some("a".repeat(513))),
        ];
        for (expected, mutate) in cases {
            let mut bad = item("a", "assigned");
            mutate(&mut bad);
            let err = validate_items(&spec(), AUTHOR_API_VERSION, vec![bad]).unwrap_err();
            assert!(err.contains(expected), "{expected:?} not in {err:?}");
        }
        for url in [
            "HTTPS://example.com/x",
            "http://host:8080/p?q#f",
            "http://[::1]:8080/",
            "http://[::1]/",
        ] {
            let mut ok = item("a", "assigned");
            ok.source_url = url.into();
            assert!(validate_items(&spec(), AUTHOR_API_VERSION, vec![ok]).is_ok());
        }
        for url in [
            "https://example.com:7z/",
            "https://example.com:70000/",
            "http://[::1]:x/",
            "http://[::1/",
            "http://[::1]oops/",
            "https://example.com:80:90/",
            "https://example.com:+80/",
        ] {
            let mut bad = item("a", "assigned");
            bad.source_url = url.into();
            assert!(
                validate_items(&spec(), AUTHOR_API_VERSION, vec![bad]).is_err(),
                "{url} accepted"
            );
        }
        let dup = validate_items(
            &spec(),
            AUTHOR_API_VERSION,
            vec![item("a", "assigned"), item("a", "assigned")],
        );
        assert!(dup.unwrap_err().contains("duplicate"));
        let many = (0..=MAX_ITEMS)
            .map(|n| item(&n.to_string(), "assigned"))
            .collect();
        assert!(validate_items(&spec(), AUTHOR_API_VERSION, many)
            .unwrap_err()
            .contains("at most 500"));
    }

    fn scalar<T: rusqlite::types::FromSql>(conn: &Connection, sql: &str) -> T {
        conn.query_row(sql, [], |row| row.get(0)).unwrap()
    }

    fn renamed(id: &str, previous: &[&str]) -> Suggestion {
        let mut item = item(id, "assigned");
        item.previous_ids = previous.iter().map(|id| id.to_string()).collect();
        item
    }

    #[test]
    fn republishing_an_item_under_a_new_id_carries_its_state_over() {
        let conn = store();
        let p = provider();
        const P: &str = "acme.github";
        let mut old = item("old", "assigned");
        old.stale = true;
        old.source_url = "https://example.com/old-url".into();
        publish(&conn, "p", &[old]);
        let since: i64 = scalar(
            &conn,
            "SELECT since FROM suggestion_stale WHERE item_id = 'old'",
        );
        assert!(set_dismissed(&conn, "p", &p, "old", true, DismissScope::Item, None).unwrap());
        assert!(claim_auto(&conn, "p", P, "old").unwrap());
        fail_auto(&conn, "p", P, "old", "boom").unwrap();
        set_auto_skips(&conn, "p", P, &[("old".into(), "skip note".into())], true).unwrap();
        let origin = AutoOrigin {
            criterion: "assigned".into(),
            project_path: "/repos/acme".into(),
            attempt: None,
            occurrence: None,
        };
        assert_eq!(
            claim_link(
                &conn,
                "p",
                P,
                "old",
                Start {
                    session_id: "s1",
                    via: StartedVia::Start(None),
                    auto_start: Some(&origin),
                },
                &|_| false,
            )
            .unwrap(),
            Claim::Won
        );
        settle_link(&conn, "p", P, "s1").unwrap();

        let mut renamed_item = renamed("new", &["old"]);
        renamed_item.stale = true;
        renamed_item.source_url = "https://example.com/new-url".into();
        publish(&conn, "p", &[renamed_item]);

        let snapshot = snap(&conn, "p");
        assert_eq!(ids(&snapshot), ["new"]);
        assert_eq!(snapshot["items"][0]["dismissed"], true);
        assert_eq!(
            scalar::<i64>(
                &conn,
                "SELECT since FROM suggestion_stale WHERE item_id = 'new'"
            ),
            since
        );
        assert_eq!(
            scalar::<i64>(
                &conn,
                "SELECT COUNT(*) FROM suggestion_stale WHERE item_id = 'old'"
            ),
            0
        );
        assert_eq!(
            scalar::<Option<String>>(
                &conn,
                "SELECT failure FROM suggestion_auto_started WHERE item_id = 'new'"
            )
            .as_deref(),
            Some("boom")
        );
        assert!(!claim_auto(&conn, "p", P, "new").unwrap());
        assert_eq!(
            scalar::<String>(
                &conn,
                "SELECT note FROM suggestion_auto_skips WHERE item_id = 'new'"
            ),
            "skip note"
        );
        let links = links(&conn, "p").unwrap();
        assert_eq!(
            (links[0].item_id.as_str(), links[0].session_id.as_str()),
            ("new", "s1")
        );
        assert_eq!(
            scalar::<String>(
                &conn,
                "SELECT item_id FROM suggestion_auto_sessions WHERE session_id = 's1'"
            ),
            "new"
        );
    }

    #[test]
    fn auto_started_item_is_not_a_candidate_after_a_previous_id_rename() {
        let conn = store();
        let p = provider();
        publish(&conn, "p", &[item("old", "assigned")]);
        assert!(claim_auto(&conn, "p", &p.id, "old").unwrap());

        publish(&conn, "p", &[renamed("new", &["old"])]);
        assert!(!claim_auto(&conn, "p", &p.id, "new").unwrap());
        let candidates: Vec<_> = auto_candidates(&conn, "p", &p, "assigned")
            .unwrap()
            .into_iter()
            .map(|item| item.id)
            .collect();
        assert!(candidates.is_empty());
    }

    #[test]
    fn unchanged_id_publish_keeps_its_state() {
        let conn = store();
        let p = provider();
        publish(&conn, "p", &[item("a", "assigned")]);
        assert!(set_dismissed(&conn, "p", &p, "a", true, DismissScope::Item, None).unwrap());
        assert!(claim_auto(&conn, "p", &p.id, "a").unwrap());

        publish(&conn, "p", &[item("a", "assigned")]);
        assert_eq!(snap(&conn, "p")["items"][0]["dismissed"], true);
        assert!(!claim_auto(&conn, "p", &p.id, "a").unwrap());
    }

    #[test]
    fn items_sharing_a_url_or_title_stay_distinct_without_previous_ids() {
        let conn = store();
        let p = provider();
        let with = |id: &str| {
            let mut item = item(id, "assigned");
            item.title = "Same title".into();
            item.source_url = "https://www.icloud.com/reminders/".into();
            item
        };
        publish(&conn, "p", &[with("first"), with("second")]);
        assert!(set_dismissed(&conn, "p", &p, "first", true, DismissScope::Item, None).unwrap());
        publish(&conn, "p", &[with("first"), with("second")]);

        let snapshot = snap(&conn, "p");
        let dismissed = |id: &str| {
            snapshot["items"]
                .as_array()
                .unwrap()
                .iter()
                .find(|item| item["id"] == id)
                .unwrap()["dismissed"]
                .as_bool()
                .unwrap()
        };
        assert!(dismissed("first"));
        assert!(!dismissed("second"));
    }

    #[test]
    fn omitted_item_keeps_its_state_until_previous_ids_returns_it() {
        let conn = store();
        let p = provider();
        publish(&conn, "p", &[item("old", "assigned")]);
        assert!(claim_auto(&conn, "p", &p.id, "old").unwrap());
        publish(&conn, "p", &[]);
        assert!(!claim_auto(&conn, "p", &p.id, "old").unwrap());

        publish(&conn, "p", &[renamed("new", &["old"])]);
        assert!(auto_candidates(&conn, "p", &p, "assigned")
            .unwrap()
            .is_empty());
    }

    #[test]
    fn occupied_destination_keeps_both_histories_and_attempts() {
        let conn = store();
        let p = provider();
        const P: &str = "acme.github";
        publish(&conn, "p", &[item("a", "assigned"), item("b", "assigned")]);
        assert!(set_dismissed(&conn, "p", &p, "a", true, DismissScope::Item, None).unwrap());
        assert!(set_dismissed(&conn, "p", &p, "b", true, DismissScope::Item, None).unwrap());
        assert!(claim_auto(&conn, "p", P, "a").unwrap());
        assert!(claim_auto(&conn, "p", P, "b").unwrap());

        publish(&conn, "p", &[renamed("b", &["a"])]);
        assert_eq!(snap(&conn, "p")["items"][0]["dismissed"], true);
        assert_eq!(
            scalar::<i64>(
                &conn,
                "SELECT COUNT(*) FROM suggestion_dismissals WHERE item_id = 'b'"
            ),
            1
        );
        assert_eq!(
            scalar::<i64>(
                &conn,
                "SELECT COUNT(*) FROM suggestion_dismissals WHERE item_id = 'a'"
            ),
            0
        );
        for id in ["a", "b"] {
            assert_eq!(
                scalar::<i64>(
                    &conn,
                    &format!("SELECT COUNT(*) FROM suggestion_auto_started WHERE item_id = '{id}'")
                ),
                1
            );
        }
        fail_auto(&conn, "p", P, "a", "boom").unwrap();
        assert_eq!(
            scalar::<Option<String>>(
                &conn,
                "SELECT failure FROM suggestion_auto_started WHERE item_id = 'b'"
            ),
            None
        );
        assert_eq!(
            scalar::<Option<String>>(
                &conn,
                "SELECT failure FROM suggestion_auto_started WHERE item_id = 'a'"
            )
            .as_deref(),
            Some("boom")
        );
        release_auto(&conn, "p", P, "a").unwrap();
        assert_eq!(
            scalar::<i64>(
                &conn,
                "SELECT COUNT(*) FROM suggestion_auto_started WHERE item_id = 'b'"
            ),
            1
        );
    }

    #[test]
    fn a_repeated_id_transition_starts_a_new_rename_batch() {
        let conn = store();
        const P: &str = "acme.github";
        publish(&conn, "p", &[item("a", "assigned")]);
        assert!(claim_auto(&conn, "p", P, "a").unwrap());

        publish(&conn, "p", &[renamed("b", &["a"])]);
        publish(&conn, "p", &[renamed("a", &["b"])]);
        publish(&conn, "p", &[renamed("b", &["a"])]);
        assert_eq!(
            scalar::<String>(
                &conn,
                "SELECT item_id FROM suggestion_auto_started WHERE profile = 'p'"
            ),
            "b"
        );
        assert!(auto_candidates(&conn, "p", &provider(), "assigned")
            .unwrap()
            .is_empty());
    }

    #[test]
    fn blocked_destination_still_moves_its_unrelated_attempt() {
        let conn = store();
        let p = provider();
        const P: &str = "acme.github";
        publish(&conn, "p", &[item("a", "assigned"), item("b", "assigned")]);
        assert!(claim_auto(&conn, "p", P, "a").unwrap());
        set_auto_skips(
            &conn,
            "p",
            P,
            &[("b".into(), "reached the cap".into())],
            true,
        )
        .unwrap();

        publish(&conn, "p", &[renamed("b", &["a"])]);
        assert_eq!(
            scalar::<i64>(
                &conn,
                "SELECT COUNT(*) FROM suggestion_auto_started WHERE item_id = 'a'"
            ),
            0
        );
        assert_eq!(
            scalar::<i64>(
                &conn,
                "SELECT COUNT(*) FROM suggestion_auto_started WHERE item_id = 'b'"
            ),
            1
        );
        assert_eq!(
            scalar::<i64>(
                &conn,
                "SELECT COUNT(*) FROM suggestion_auto_skips WHERE item_id = 'b'"
            ),
            1
        );
        assert!(auto_candidates(&conn, "p", &p, "assigned")
            .unwrap()
            .iter()
            .all(|item| item.id != "b"));
    }

    #[test]
    fn disabled_source_renames_still_move_state() {
        let conn = store();
        let p = provider();
        publish(&conn, "p", &[item("old", "assigned")]);
        assert!(set_dismissed(&conn, "p", &p, "old", true, DismissScope::Item, None).unwrap());
        assert!(claim_auto(&conn, "p", &p.id, "old").unwrap());
        set_source(&conn, "p", &p.id, "assigned", false).unwrap();

        assert_eq!(
            publish(&conn, "p", &[renamed("new", &["old"])])["accepted"],
            0
        );
        assert_eq!(
            scalar::<i64>(
                &conn,
                "SELECT COUNT(*) FROM suggestion_dismissals WHERE item_id = 'new'"
            ),
            1
        );
        assert_eq!(
            scalar::<i64>(
                &conn,
                "SELECT COUNT(*) FROM suggestion_auto_started WHERE item_id = 'new'"
            ),
            1
        );
        assert_eq!(
            scalar::<i64>(
                &conn,
                "SELECT COUNT(*) FROM suggestion_dismissals WHERE item_id = 'old'"
            ),
            0
        );
    }

    #[test]
    fn several_previous_ids_with_state_do_not_collide() {
        let conn = store();
        let p = provider();
        publish(&conn, "p", &[item("a", "assigned"), item("b", "assigned")]);
        for id in ["a", "b"] {
            assert!(set_dismissed(&conn, "p", &p, id, true, DismissScope::Item, None).unwrap());
            assert!(claim_auto(&conn, "p", &p.id, id).unwrap());
        }

        publish(&conn, "p", &[renamed("c", &["a", "b"])]);
        publish(&conn, "p", &[renamed("c", &["a", "b"])]);
        assert_eq!(
            scalar::<i64>(
                &conn,
                "SELECT COUNT(*) FROM suggestion_dismissals WHERE item_id = 'c'"
            ),
            1
        );
        assert_eq!(
            scalar::<i64>(
                &conn,
                "SELECT COUNT(*) FROM suggestion_dismissals WHERE item_id IN ('a', 'b')"
            ),
            0
        );
        assert_eq!(
            scalar::<i64>(
                &conn,
                "SELECT COUNT(*) FROM suggestion_auto_started WHERE item_id = 'c'"
            ),
            1
        );
        assert_eq!(
            scalar::<i64>(
                &conn,
                "SELECT COUNT(*) FROM suggestion_auto_started WHERE item_id IN ('a', 'b')"
            ),
            1
        );
    }

    #[test]
    fn applied_rename_does_not_move_state_of_a_reused_id() {
        let conn = store();
        let p = provider();
        publish(&conn, "p", &[item("a", "assigned")]);
        publish(&conn, "p", &[renamed("b", &["a"])]);
        publish(&conn, "p", &[item("b", "assigned"), item("a", "assigned")]);
        assert!(set_dismissed(&conn, "p", &p, "a", true, DismissScope::Item, None).unwrap());

        publish(&conn, "p", &[renamed("b", &["a"]), item("a", "assigned")]);
        assert_eq!(
            scalar::<i64>(
                &conn,
                "SELECT COUNT(*) FROM suggestion_dismissals WHERE item_id = 'a'"
            ),
            1
        );
        assert_eq!(
            scalar::<i64>(
                &conn,
                "SELECT COUNT(*) FROM suggestion_dismissals WHERE item_id = 'b'"
            ),
            0
        );
    }

    #[test]
    fn swapping_previous_ids_stages_session_attribution_and_links() {
        let conn = store();
        const P: &str = "acme.github";
        publish(&conn, "p", &[item("a", "assigned"), item("b", "assigned")]);
        for (id, session) in [("a", "sA"), ("b", "sB")] {
            let origin = AutoOrigin {
                criterion: "assigned".into(),
                project_path: "/repos/acme".into(),
                attempt: None,
                occurrence: None,
            };
            assert_eq!(
                claim_link(
                    &conn,
                    "p",
                    P,
                    id,
                    Start {
                        session_id: session,
                        via: StartedVia::Start(None),
                        auto_start: Some(&origin),
                    },
                    &|_| false,
                )
                .unwrap(),
                Claim::Won
            );
        }

        for _ in 0..2 {
            publish(&conn, "p", &[renamed("a", &["b"]), renamed("b", &["a"])]);
            assert_eq!(
                scalar::<String>(
                    &conn,
                    "SELECT item_id FROM suggestion_auto_sessions WHERE session_id = 'sA'"
                ),
                "b"
            );
            assert_eq!(
                scalar::<String>(
                    &conn,
                    "SELECT item_id FROM suggestion_auto_sessions WHERE session_id = 'sB'"
                ),
                "a"
            );
            let links = links(&conn, "p").unwrap();
            let item_of = |session: &str| {
                links
                    .iter()
                    .find(|link| link.session_id == session)
                    .unwrap()
                    .item_id
                    .clone()
            };
            assert_eq!(item_of("sA"), "b");
            assert_eq!(item_of("sB"), "a");
        }
    }

    #[test]
    fn fresh_attempt_on_a_reused_id_stays_on_that_id() {
        let conn = store();
        const P: &str = "acme.github";
        publish(&conn, "p", &[item("a", "assigned"), item("b", "assigned")]);
        assert!(claim_auto(&conn, "p", P, "b").unwrap());

        publish(&conn, "p", &[renamed("a", &["b"]), renamed("b", &["a"])]);
        assert!(claim_auto(&conn, "p", P, "b").unwrap());
        fail_auto(&conn, "p", P, "b", "boom").unwrap();
        assert_eq!(
            scalar::<Option<String>>(
                &conn,
                "SELECT failure FROM suggestion_auto_started WHERE item_id = 'b'"
            )
            .as_deref(),
            Some("boom")
        );
        assert_eq!(
            scalar::<Option<String>>(
                &conn,
                "SELECT failure FROM suggestion_auto_started WHERE item_id = 'a'"
            ),
            None
        );
        release_auto(&conn, "p", P, "b").unwrap();
        assert_eq!(
            scalar::<i64>(
                &conn,
                "SELECT COUNT(*) FROM suggestion_auto_started WHERE item_id = 'a'"
            ),
            1
        );
    }

    #[test]
    fn attempt_id_follows_a_swap_completion() {
        let conn = store();
        const P: &str = "acme.github";
        publish(&conn, "p", &[item("a", "assigned"), item("b", "assigned")]);
        let attempted_a = claim_auto_attempt(&conn, "p", P, "a").unwrap().unwrap();
        assert!(claim_auto(&conn, "p", P, "b").unwrap());

        publish(&conn, "p", &[renamed("a", &["b"]), renamed("b", &["a"])]);
        fail_auto_attempt(&conn, "p", P, attempted_a, "boom").unwrap();
        assert_eq!(
            scalar::<Option<String>>(
                &conn,
                "SELECT failure FROM suggestion_auto_started WHERE item_id = 'b'"
            )
            .as_deref(),
            Some("boom")
        );
        assert_eq!(
            scalar::<Option<String>>(
                &conn,
                "SELECT failure FROM suggestion_auto_started WHERE item_id = 'a'"
            ),
            None
        );
        release_auto_attempt(&conn, "p", P, attempted_a).unwrap();
        assert_eq!(
            scalar::<i64>(
                &conn,
                "SELECT COUNT(*) FROM suggestion_auto_started WHERE item_id = 'b'"
            ),
            0
        );
        assert_eq!(
            scalar::<i64>(
                &conn,
                "SELECT COUNT(*) FROM suggestion_auto_started WHERE item_id = 'a'"
            ),
            1
        );
    }

    #[test]
    fn sweep_completion_writes_follow_a_rename() {
        let conn = store();
        const P: &str = "acme.github";
        publish(&conn, "p", &[item("old", "assigned")]);
        assert!(claim_auto(&conn, "p", P, "old").unwrap());
        assert_eq!(
            claim_link(
                &conn,
                "p",
                P,
                "old",
                Start {
                    session_id: "s1",
                    via: StartedVia::Start(None),
                    auto_start: None,
                },
                &|_| false,
            )
            .unwrap(),
            Claim::Won
        );

        publish(&conn, "p", &[renamed("mid", &["old"])]);
        publish(&conn, "p", &[renamed("new", &["mid"])]);
        publish(&conn, "p", &[item("new", "assigned")]);
        fail_auto(&conn, "p", P, "old", "boom").unwrap();
        assert_eq!(
            scalar::<Option<String>>(
                &conn,
                "SELECT failure FROM suggestion_auto_started WHERE item_id = 'new'"
            )
            .as_deref(),
            Some("boom")
        );
        settle_link(&conn, "p", P, "s1").unwrap();
        assert_eq!(
            scalar::<i64>(
                &conn,
                "SELECT pending FROM suggestion_links WHERE item_id = 'new'"
            ),
            0
        );
        release_auto(&conn, "p", P, "old").unwrap();
        assert_eq!(
            scalar::<i64>(
                &conn,
                "SELECT COUNT(*) FROM suggestion_auto_started WHERE item_id = 'new'"
            ),
            0
        );
    }

    #[test]
    fn rename_prefers_a_matching_dismissal_over_list_order() {
        let conn = store();
        let p = provider();
        let mut stale = item("a", "assigned");
        stale.reason = "Old content".into();
        let matching = item("b", "assigned");
        publish(&conn, "p", &[stale, matching]);
        assert!(set_dismissed(&conn, "p", &p, "a", true, DismissScope::Trigger, None).unwrap());
        assert!(set_dismissed(&conn, "p", &p, "b", true, DismissScope::Trigger, None).unwrap());

        publish(&conn, "p", &[renamed("c", &["a", "b"])]);
        let snapshot = snap(&conn, "p");
        assert_eq!(snapshot["items"][0]["dismissed"], true);
        for id in ["a", "b"] {
            assert_eq!(
                scalar::<i64>(
                    &conn,
                    &format!("SELECT COUNT(*) FROM suggestion_dismissals WHERE item_id = '{id}'")
                ),
                0
            );
        }
        assert_eq!(
            scalar::<i64>(
                &conn,
                "SELECT COUNT(*) FROM suggestion_dismissals WHERE item_id = 'c'"
            ),
            1
        );
    }

    #[test]
    fn rename_prefers_a_permanent_dismissal_then_replays_without_effect() {
        let conn = store();
        let p = provider();
        publish(&conn, "p", &[item("a", "assigned"), item("b", "assigned")]);
        assert!(set_dismissed(&conn, "p", &p, "a", true, DismissScope::Item, None).unwrap());
        assert!(set_dismissed(&conn, "p", &p, "b", true, DismissScope::Item, None).unwrap());
        publish(&conn, "p", &[renamed("c", &["a", "b"])]);
        let snapshot = snap(&conn, "p");
        assert_eq!(snapshot["items"][0]["dismissed"], true);
        assert_eq!(snapshot["items"][0]["dismissal"], "item");
        for id in ["a", "b"] {
            assert_eq!(
                scalar::<i64>(
                    &conn,
                    &format!("SELECT COUNT(*) FROM suggestion_dismissals WHERE item_id = '{id}'")
                ),
                0
            );
        }

        assert!(set_dismissed(&conn, "p", &p, "c", false, DismissScope::Item, None).unwrap());
        publish(&conn, "p", &[renamed("c", &["a", "b"])]);
        let snapshot = snap(&conn, "p");
        assert_eq!(snapshot["items"][0]["dismissed"], false);
        assert_eq!(
            scalar::<i64>(
                &conn,
                "SELECT COUNT(*) FROM suggestion_dismissals WHERE item_id = 'b'"
            ),
            0
        );
    }

    #[test]
    fn renaming_into_a_dismissed_id_does_not_rehide_it_after_restore() {
        let conn = store();
        let p = provider();
        publish(&conn, "p", &[item("a", "assigned"), item("c", "assigned")]);
        assert!(set_dismissed(&conn, "p", &p, "a", true, DismissScope::Item, None).unwrap());
        assert!(set_dismissed(&conn, "p", &p, "c", true, DismissScope::Item, None).unwrap());
        publish(&conn, "p", &[renamed("c", &["a"])]);
        assert_eq!(snap(&conn, "p")["items"][0]["dismissal"], "item");

        assert!(set_dismissed(&conn, "p", &p, "c", false, DismissScope::Item, None).unwrap());
        publish(&conn, "p", &[renamed("c", &["a"])]);
        assert_eq!(snap(&conn, "p")["items"][0]["dismissed"], false);
        assert_eq!(
            scalar::<i64>(
                &conn,
                "SELECT COUNT(*) FROM suggestion_dismissals WHERE profile = 'p'"
            ),
            0
        );
    }

    #[test]
    fn outdated_destination_dismissal_yields_to_a_permanent_previous_dismissal() {
        let conn = store();
        let p = provider();
        publish(&conn, "p", &[item("a", "assigned"), item("c", "assigned")]);
        assert!(set_dismissed(&conn, "p", &p, "a", true, DismissScope::Item, None).unwrap());
        assert!(set_dismissed(&conn, "p", &p, "c", true, DismissScope::Trigger, None).unwrap());

        let mut updated = renamed("c", &["a"]);
        updated.reason = "New comment".into();
        publish(&conn, "p", &[updated]);
        let snapshot = snap(&conn, "p");
        assert_eq!(snapshot["items"][0]["dismissed"], true);
        assert_eq!(snapshot["items"][0]["dismissal"], "item");
        assert_eq!(
            scalar::<i64>(
                &conn,
                "SELECT COUNT(*) FROM suggestion_dismissals WHERE item_id = 'a'"
            ),
            0
        );
    }

    #[test]
    fn blocked_rename_retries_only_the_source_row_it_saw() {
        let conn = store();
        const P: &str = "acme.github";
        publish(&conn, "p", &[item("a", "assigned"), item("b", "assigned")]);
        set_auto_skips(
            &conn,
            "p",
            P,
            &[("a".into(), "note a".into()), ("b".into(), "note b".into())],
            true,
        )
        .unwrap();
        publish(&conn, "p", &[renamed("b", &["a"])]);
        assert_eq!(
            scalar::<String>(
                &conn,
                "SELECT note FROM suggestion_auto_skips WHERE item_id = 'a'"
            ),
            "note a"
        );

        // A fresh item reuses a and starts; replaying the blocked publication
        // must not move that new attempt.
        assert!(claim_auto(&conn, "p", P, "a").unwrap());
        publish(&conn, "p", &[renamed("b", &["a"])]);
        assert_eq!(
            scalar::<i64>(
                &conn,
                "SELECT COUNT(*) FROM suggestion_auto_started WHERE item_id = 'a'"
            ),
            1
        );
        assert_eq!(
            scalar::<i64>(
                &conn,
                "SELECT COUNT(*) FROM suggestion_auto_started WHERE item_id = 'b'"
            ),
            0
        );

        conn.execute("DELETE FROM suggestion_auto_skips WHERE item_id = 'b'", [])
            .unwrap();
        publish(&conn, "p", &[renamed("b", &["a"])]);
        assert_eq!(
            scalar::<String>(
                &conn,
                "SELECT note FROM suggestion_auto_skips WHERE item_id = 'b'"
            ),
            "note a"
        );
        assert_eq!(
            scalar::<i64>(
                &conn,
                "SELECT COUNT(*) FROM suggestion_auto_skips WHERE item_id = 'a'"
            ),
            0
        );
    }

    #[test]
    fn a_blocked_rename_drops_its_marker_when_the_source_attempt_is_released() {
        let conn = store();
        const P: &str = "acme.github";
        publish(&conn, "p", &[item("b", "assigned"), item("c", "assigned")]);
        // c gets the lower row id, so a later claim on b reuses the released max
        // row id. The attempt generation still must not match the blocked one.
        assert!(claim_auto(&conn, "p", P, "c").unwrap());
        assert!(claim_auto(&conn, "p", P, "b").unwrap());
        publish(&conn, "p", &[renamed("c", &["b"])]);

        release_auto(&conn, "p", P, "b").unwrap();
        let fresh = claim_auto_attempt(&conn, "p", P, "b").unwrap().unwrap();
        publish(&conn, "p", &[renamed("d", &["c"])]);
        assert_eq!(
            scalar::<String>(
                &conn,
                &format!("SELECT item_id FROM suggestion_auto_started WHERE rowid = {fresh}")
            ),
            "b"
        );
        assert_eq!(
            scalar::<i64>(
                &conn,
                "SELECT COUNT(*) FROM suggestion_auto_started WHERE item_id = 'd'"
            ),
            1
        );
        assert_eq!(
            scalar::<i64>(
                &conn,
                "SELECT COUNT(*) FROM suggestion_auto_started WHERE item_id = 'c'"
            ),
            0
        );
    }

    #[test]
    fn replaying_a_mixed_publication_keeps_the_completed_rename_decision() {
        let conn = store();
        let p = provider();
        publish(
            &conn,
            "p",
            &[
                item("a", "assigned"),
                item("b", "assigned"),
                item("c", "assigned"),
            ],
        );
        assert!(set_dismissed(&conn, "p", &p, "a", true, DismissScope::Trigger, None).unwrap());
        assert!(set_dismissed(&conn, "p", &p, "c", true, DismissScope::Item, None).unwrap());
        let moved = renamed("b", &["a"]);
        publish(&conn, "p", &[moved.clone(), item("c", "assigned")]);
        let rows = || -> Vec<(String, String)> {
            conn.prepare(
                "SELECT item_id, trigger FROM suggestion_dismissals
                 WHERE profile = 'p' ORDER BY item_id",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
        };
        let from_a = trigger_hash(&item("a", "assigned"));
        assert_eq!(
            rows(),
            vec![
                ("b".to_string(), from_a.clone()),
                ("c".to_string(), String::new())
            ]
        );
        // a→b is already recorded; c→a moves the newer permanent dismissal to a.
        let mixed = || publish(&conn, "p", &[moved.clone(), renamed("a", &["c"])]);
        mixed();
        let decided = rows();
        assert_eq!(
            decided,
            vec![("a".to_string(), String::new()), ("b".to_string(), from_a)]
        );
        mixed();
        assert_eq!(rows(), decided, "a replay must not revive a→b");
    }

    #[test]
    fn a_blocked_stale_move_keeps_the_earlier_cutoff() {
        let conn = store();
        let now = crate::time::Timestamp::now().as_unix_secs();
        let stale = |id: &str| {
            let mut item = item(id, "assigned");
            item.stale = true;
            item
        };
        publish(&conn, "p", &[stale("a"), stale("b")]);
        for (id, since) in [("a", now - 3600), ("b", now - 60)] {
            conn.execute(
                "UPDATE suggestion_stale SET since = ?1 WHERE item_id = ?2",
                rusqlite::params![since, id],
            )
            .unwrap();
        }
        let mut moved = renamed("b", &["a"]);
        moved.stale = true;
        publish(&conn, "p", &[moved]);
        assert_eq!(
            scalar::<i64>(
                &conn,
                "SELECT since FROM suggestion_stale WHERE item_id = 'b'"
            ),
            now - 3600
        );
        assert_eq!(
            scalar::<i64>(
                &conn,
                "SELECT COUNT(*) FROM suggestion_stale WHERE item_id = 'a'"
            ),
            0
        );
    }

    #[test]
    fn a_blocked_link_move_keeps_the_same_holder_after_settlement() {
        let conn = store();
        const P: &str = "acme.github";
        publish(&conn, "p", &[item("a", "assigned"), item("b", "assigned")]);
        let origin = AutoOrigin {
            criterion: "assigned".into(),
            project_path: "/repos/acme".into(),
            attempt: None,
            occurrence: None,
        };
        for (id, session) in [("a", "sA"), ("b", "sB")] {
            assert_eq!(
                claim_link(
                    &conn,
                    "p",
                    P,
                    id,
                    Start {
                        session_id: session,
                        via: StartedVia::Start(None),
                        auto_start: Some(&origin),
                    },
                    &|_| false,
                )
                .unwrap(),
                Claim::Won
            );
        }
        publish(&conn, "p", &[renamed("b", &["a"])]);
        settle_link(&conn, "p", P, "sA").unwrap();
        release_link(&conn, "p", P, "sB").unwrap();
        publish(&conn, "p", &[renamed("b", &["a"])]);
        let rows = links(&conn, "p").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            (rows[0].item_id.as_str(), rows[0].session_id.as_str()),
            ("b", "sA")
        );
        assert_eq!(
            scalar::<i64>(
                &conn,
                "SELECT pending FROM suggestion_links WHERE item_id = 'b'"
            ),
            0
        );
    }

    #[test]
    fn cycle_swap_wins_over_an_alias_into_the_cycle() {
        let conn = store();
        const P: &str = "acme.github";
        publish(
            &conn,
            "p",
            &[
                item("a", "assigned"),
                item("b", "assigned"),
                item("c", "assigned"),
            ],
        );
        let origin = AutoOrigin {
            criterion: "assigned".into(),
            project_path: "/repos/acme".into(),
            attempt: None,
            occurrence: None,
        };
        for (id, session) in [("a", "sA"), ("b", "sB"), ("c", "sC")] {
            assert_eq!(
                claim_link(
                    &conn,
                    "p",
                    P,
                    id,
                    Start {
                        session_id: session,
                        via: StartedVia::Start(None),
                        auto_start: None,
                    },
                    &|_| false,
                )
                .unwrap(),
                Claim::Won
            );
        }
        let _ = origin;
        publish(
            &conn,
            "p",
            &[renamed("a", &["c", "b"]), renamed("b", &["a"])],
        );
        let links = links(&conn, "p").unwrap();
        let holder = |id: &str| {
            links
                .iter()
                .find(|link| link.item_id == id)
                .unwrap()
                .session_id
                .clone()
        };
        assert_eq!(holder("a"), "sB");
        assert_eq!(holder("b"), "sA");
        assert_eq!(holder("c"), "sC");
    }

    #[test]
    fn several_aliases_move_all_session_attribution() {
        let conn = store();
        const P: &str = "acme.github";
        publish(&conn, "p", &[item("a", "assigned"), item("b", "assigned")]);
        let origin = AutoOrigin {
            criterion: "assigned".into(),
            project_path: "/repos/acme".into(),
            attempt: None,
            occurrence: None,
        };
        for (id, session) in [("a", "sA"), ("b", "sB")] {
            assert_eq!(
                claim_link(
                    &conn,
                    "p",
                    P,
                    id,
                    Start {
                        session_id: session,
                        via: StartedVia::Start(None),
                        auto_start: Some(&origin),
                    },
                    &|_| false,
                )
                .unwrap(),
                Claim::Won
            );
        }
        publish(&conn, "p", &[renamed("c", &["a", "b"])]);
        assert_eq!(
            scalar::<i64>(
                &conn,
                "SELECT COUNT(*) FROM suggestion_auto_sessions WHERE item_id = 'c'"
            ),
            2
        );
    }

    #[test]
    fn previous_ids_are_versioned_bounded_and_unique() {
        let old_version = validate_items(
            &spec(),
            PREVIOUS_IDS_API_VERSION - 1,
            vec![renamed("a", &["old"])],
        );
        assert!(old_version.unwrap_err().contains(&format!(
            "previous_ids requires api_version >= {PREVIOUS_IDS_API_VERSION}"
        )));
        for (expected, previous) in [
            ("empty id", vec![" ".to_string()]),
            ("limited to 256", vec!["x".repeat(257)]),
            ("own id", vec!["a".to_string()]),
            (
                "at most 32",
                (0..=MAX_PREVIOUS_IDS).map(|n| format!("o{n}")).collect(),
            ),
        ] {
            let mut bad = item("a", "assigned");
            bad.previous_ids = previous;
            let err = validate_items(&spec(), PREVIOUS_IDS_API_VERSION, vec![bad]).unwrap_err();
            assert!(err.contains(expected), "{expected:?} not in {err:?}");
        }
        let err = validate_items(
            &spec(),
            PREVIOUS_IDS_API_VERSION,
            vec![renamed("a", &["old"]), renamed("b", &["old"])],
        )
        .unwrap_err();
        assert!(err.contains("duplicate previous id"), "{err:?}");
    }

    #[test]
    fn profiles_are_isolated_and_status_tracks_the_last_report() {
        let conn = store();
        assert_eq!(snap(&conn, "p")["providers"][0]["status"], "pending");
        publish(&conn, "p", &[item("a", "assigned")]);
        assert_eq!(ids(&snap(&conn, "p")), ["a"]);
        assert!(ids(&snap(&conn, "other")).is_empty());
        assert_eq!(snap(&conn, "p")["providers"][0]["status"], "ok");

        error(
            &conn,
            "p",
            "acme.github",
            &json!({ "message": "rate limited" }),
        )
        .unwrap();
        let failed = snap(&conn, "p");
        assert_eq!(failed["providers"][0]["status"], "error");
        assert_eq!(failed["providers"][0]["error"], "rate limited");
        assert_eq!(ids(&failed), ["a"], "last-good items survive an error");

        publish(&conn, "p", &[]);
        let empty = snap(&conn, "p");
        assert_eq!(empty["providers"][0]["status"], "ok");
        assert!(empty["providers"][0].get("error").is_none());
        assert!(ids(&empty).is_empty(), "an empty publish clears items");
    }

    #[test]
    fn source_override_beats_default_and_hides_items_at_read() {
        let conn = store();
        publish(&conn, "p", &[item("a", "assigned")]);
        set_source(&conn, "p", "acme.github", "assigned", false).unwrap();
        assert!(ids(&snap(&conn, "p")).is_empty());
        assert_eq!(
            snap(&conn, "p")["providers"][0]["sources"][0]["enabled"],
            false
        );

        set_source(&conn, "p", "acme.github", "quiet", true).unwrap();
        let dropped = publish(&conn, "p", &[item("a", "assigned"), item("q", "quiet")]);
        assert_eq!(dropped["accepted"], 1);
        assert_eq!(ids(&snap(&conn, "p")), ["q"]);
    }

    #[test]
    fn invalid_checks_are_rejected_and_keep_the_previous_list() {
        let conn = store();
        let good = json!({ "checks": [check("cli", "ok")] });
        set_checks(&conn, "p", "acme.github", &good).unwrap();
        let long = |n| "x".repeat(n);
        let many: Vec<Value> = (0..=MAX_CHECKS)
            .map(|n| check(&n.to_string(), "ok"))
            .collect();
        let cases = [
            ("at most 32", json!({ "checks": many })),
            ("must not be empty", json!({ "checks": [check(" ", "ok")] })),
            (
                "duplicate",
                json!({ "checks": [check("a", "ok"), check("a", "ok")] }),
            ),
            (
                "limited to 256",
                json!({ "checks": [check(&long(257), "ok")] }),
            ),
            (
                "fix is limited to 2048",
                json!({ "checks": [{ "id": "a", "label": "A", "status": "ok", "fix": long(2049) }] }),
            ),
            ("invalid", json!({ "checks": [check("a", "maybe")] })),
        ];
        for (expected, bad) in cases {
            let err = set_checks(&conn, "p", "acme.github", &bad).unwrap_err();
            assert!(
                err.message.contains(expected),
                "{expected:?} not in {:?}",
                err.message
            );
        }
        assert_eq!(
            snap(&conn, "p")["providers"][0]["checks"],
            json!([check("cli", "ok")])
        );
    }

    #[test]
    fn error_fix_is_validated_listed_without_its_method_and_cleared() {
        let conn = store();
        let fixed = |fix: serde_json::Value| {
            error(
                &conn,
                "p",
                "acme.github",
                &json!({ "message": "bad key", "fix": fix }),
            )
        };
        for bad in [
            json!({ "label": "Fix", "method": "refresh" }),
            json!({ "label": "Fix", "method": "suggestions.fix." }),
            json!({ "label": "Fix", "method": "suggestions.fix.A b" }),
            json!({ "label": " ", "method": "suggestions.fix.key" }),
            json!({ "label": "x".repeat(MAX_FIX_BYTES + 1), "method": "suggestions.fix.key" }),
        ] {
            assert!(fixed(bad.clone()).is_err(), "{bad}");
        }
        assert!(fix_method(&conn, "p", "acme.github").unwrap().is_none());

        fixed(json!({ "label": "Fix in Linear settings", "method": "suggestions.fix.sign-in" }))
            .unwrap();
        assert_eq!(
            fix_method(&conn, "p", "acme.github").unwrap().as_deref(),
            Some("suggestions.fix.sign-in")
        );
        let mut agent = provider();
        agent.spec.uses_agent = true;
        let entry = snapshot(&conn, "p", &[agent]).unwrap()["providers"][0].clone();
        assert_eq!(entry["uses_agent"], true);
        assert_eq!(entry["fix"], json!({ "label": "Fix in Linear settings" }));

        error(&conn, "p", "acme.github", &json!({ "message": "again" })).unwrap();
        assert!(fix_method(&conn, "p", "acme.github").unwrap().is_none());
        fixed(json!({ "label": "Fix", "method": "suggestions.fix.sign-in" })).unwrap();
        set(
            &conn,
            "p",
            "acme.github",
            &spec(),
            AUTHOR_API_VERSION,
            &json!({ "items": [] }),
        )
        .unwrap();
        assert!(fix_method(&conn, "p", "acme.github").unwrap().is_none());
        let entry = snapshot(&conn, "p", &[provider()]).unwrap()["providers"][0].clone();
        assert!(entry.get("fix").is_none() && entry.get("uses_agent").is_none());
    }
}
