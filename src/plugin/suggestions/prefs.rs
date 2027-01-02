//! Preferences, provider switches and the refresh interval.

use std::borrow::Cow;

use super::*;

/// Refresh intervals the Settings select offers, in minutes.
pub const REFRESH_MINUTES: [u32; 5] = [5, 15, 30, 60, 120];

/// Partial update of the profile's suggestion preferences.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrefsPatch {
    /// The profile the caller selected the preferences under; checked by the route.
    pub expected_profile: Option<String>,
    pub homepage: Option<bool>,
    pub sidebar: Option<bool>,
    pub refresh_minutes: Option<u32>,
    pub show_source_ref: Option<bool>,
    /// Every provider id exactly once.
    pub provider_order: Option<Vec<String>>,
    /// One move, instead of `provider_order`.
    pub provider_move: Option<ProviderMove>,
    pub provider_enabled: Option<BTreeMap<String, bool>>,
}

/// Puts `id` beside `neighbor` in the order stored now, so a client holding an
/// older list keeps the moves made since.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderMove {
    pub id: String,
    pub neighbor: String,
    /// Just after `neighbor` rather than just before it.
    pub after: bool,
}

/// `(enabled, sort_order)` per stored provider; absent means off, last.
pub(super) fn provider_prefs(
    conn: &Connection,
    profile: &str,
) -> rusqlite::Result<HashMap<String, (bool, i64)>> {
    conn.prepare(
        "SELECT provider_id, enabled, sort_order FROM suggestion_provider_prefs WHERE profile = ?1",
    )?
    .query_map([profile], |row| {
        Ok((row.get(0)?, (row.get(1)?, row.get(2)?)))
    })?
    .collect()
}

/// Whether a provider with no stored switch is on: plugins start off, the
/// built-in agent provider starts on.
pub(super) fn default_enabled(provider_id: &str) -> bool {
    provider_id == super::AGENT_PROVIDER_ID
}

/// Ids of the plugin providers switched on, the ones with a worker to notify.
/// A provider with no stored switch is off.
pub fn enabled_providers(conn: &Connection, profile: &str) -> rusqlite::Result<HashSet<String>> {
    conn.prepare(
        "SELECT provider_id FROM suggestion_provider_prefs WHERE profile = ?1 AND enabled = 1",
    )?
    .query_map([profile], |row| row.get(0))?
    .collect()
}

/// Sort key in the saved order; unsaved providers follow, ties broken by id.
fn rank<'a>(stored: &HashMap<String, (bool, i64)>, id: &'a str) -> (i64, &'a str) {
    (stored.get(id).map_or(i64::from(i32::MAX), |p| p.1), id)
}

/// Provider indexes in the saved order.
pub(super) fn ordered_indexes(
    providers: &[Provider],
    stored: &HashMap<String, (bool, i64)>,
) -> Vec<usize> {
    let mut order: Vec<usize> = (0..providers.len()).collect();
    order.sort_by_key(|&i| rank(stored, &providers[i].id));
    order
}

/// The saved order of `known` with `step` applied; both its ids are in `known`.
fn moved(
    known: &[String],
    stored: &HashMap<String, (bool, i64)>,
    step: &ProviderMove,
) -> Vec<String> {
    let mut order: Vec<&String> = known.iter().filter(|id| **id != step.id).collect();
    order.sort_by_key(|id| rank(stored, id));
    let beside = order.iter().position(|id| **id == step.neighbor);
    let at = beside.map_or(order.len(), |at| at + usize::from(step.after));
    order.insert(at, &step.id);
    order.into_iter().cloned().collect()
}

pub(crate) const DEFAULT_REFRESH_MINUTES: u32 = 15;

/// `(homepage, sidebar, refresh_minutes, show_source_ref)`
/// of a profile that never saved any.
pub const DEFAULT_PREFS: Prefs = (true, false, DEFAULT_REFRESH_MINUTES, true);

pub(crate) type Prefs = (bool, bool, u32, bool);

pub fn prefs_json(prefs: Prefs, provider_order: &[&str]) -> Value {
    json!({
        "homepage": prefs.0,
        "sidebar": prefs.1,
        "refresh_minutes": prefs.2,
        "show_source_ref": prefs.3,
        "provider_order": provider_order,
    })
}

pub(super) fn load_prefs(conn: &Connection, profile: &str) -> rusqlite::Result<Prefs> {
    Ok(conn
        .query_row(
            "SELECT homepage, sidebar, refresh_minutes, show_source_ref FROM suggestion_preferences WHERE profile = ?1",
            [profile],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?
        .unwrap_or(DEFAULT_PREFS))
}

pub(crate) fn refresh_minutes(conn: &Connection, profile: &str) -> rusqlite::Result<u32> {
    load_prefs(conn, profile).map(|prefs| prefs.2)
}

/// Applies `patch` atomically; the inner `Err` is a validation message and
/// nothing is stored. The inner `Ok` says whether the stored refresh interval changed.
pub fn apply_prefs(
    conn: &Connection,
    profile: &str,
    known: &[String],
    patch: &PrefsPatch,
) -> anyhow::Result<Result<bool, String>> {
    if let Some(minutes) = patch.refresh_minutes {
        if !REFRESH_MINUTES.contains(&minutes) {
            return Ok(Err(format!(
                "refresh_minutes must be one of {REFRESH_MINUTES:?}"
            )));
        }
    }
    if let Some(order) = &patch.provider_order {
        let unique: HashSet<&String> = order.iter().collect();
        if unique.len() != order.len()
            || unique.len() != known.len()
            || !known.iter().all(|k| unique.contains(k))
        {
            return Ok(Err(
                "provider_order must list every provider exactly once".into()
            ));
        }
    }
    if let Some(step) = &patch.provider_move {
        if patch.provider_order.is_some()
            || step.id == step.neighbor
            || !known.contains(&step.id)
            || !known.contains(&step.neighbor)
        {
            return Ok(Err(
                "provider_move must name two different providers, without provider_order".into(),
            ));
        }
    }
    if let Some(enabled) = &patch.provider_enabled {
        if let Some(id) = enabled.keys().find(|id| !known.contains(id)) {
            return Ok(Err(format!("unknown provider {id:?}")));
        }
    }
    let refresh_changed = match patch.refresh_minutes {
        Some(minutes) => minutes != load_prefs(conn, profile)?.2,
        None => false,
    };
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "INSERT OR IGNORE INTO suggestion_preferences (profile) VALUES (?1)",
        [profile],
    )?;
    if let Some(v) = patch.homepage {
        tx.execute(
            "UPDATE suggestion_preferences SET homepage = ?2 WHERE profile = ?1",
            params![profile, v],
        )?;
    }
    if let Some(v) = patch.sidebar {
        tx.execute(
            "UPDATE suggestion_preferences SET sidebar = ?2 WHERE profile = ?1",
            params![profile, v],
        )?;
    }
    if let Some(v) = patch.refresh_minutes {
        tx.execute(
            "UPDATE suggestion_preferences SET refresh_minutes = ?2 WHERE profile = ?1",
            params![profile, v],
        )?;
    }
    if let Some(v) = patch.show_source_ref {
        tx.execute(
            "UPDATE suggestion_preferences SET show_source_ref = ?2 WHERE profile = ?1",
            params![profile, v],
        )?;
    }
    let order = match &patch.provider_move {
        Some(step) => Some(Cow::Owned(moved(
            known,
            &provider_prefs(&tx, profile)?,
            step,
        ))),
        None => patch.provider_order.as_deref().map(Cow::Borrowed),
    };
    for (position, id) in order.iter().flat_map(|order| order.iter()).enumerate() {
        tx.execute(
            "INSERT INTO suggestion_provider_prefs (profile, provider_id, enabled, sort_order) VALUES (?1, ?2, ?4, ?3)
             ON CONFLICT (profile, provider_id) DO UPDATE SET sort_order = ?3",
            params![profile, id, position as i64, default_enabled(id)],
        )?;
    }
    for (id, enabled) in patch.provider_enabled.iter().flatten() {
        tx.execute(
            "INSERT INTO suggestion_provider_prefs (profile, provider_id, enabled) VALUES (?1, ?2, ?3)
             ON CONFLICT (profile, provider_id) DO UPDATE SET enabled = ?3",
            params![profile, id, enabled],
        )?;
    }
    tx.commit()?;
    Ok(Ok(refresh_changed))
}

/// Sets `refreshing` on every snapshot provider: asked to refresh and not published since.
pub fn attach_refreshing(snapshot: &mut Value, requested: &HashSet<String>) {
    let Some(providers) = snapshot["providers"].as_array_mut() else {
        return;
    };
    for provider in providers {
        let is = provider["id"]
            .as_str()
            .is_some_and(|id| requested.contains(id));
        provider["refreshing"] = json!(is);
    }
}
