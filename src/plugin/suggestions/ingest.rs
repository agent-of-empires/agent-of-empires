//! Worker RPC intake: validation of published items, checks and sources.

use super::*;

/// The enabled state of one provider's work sources: only what is declared,
/// with the manifest default unless the profile switched it.
pub(crate) fn work_sources(
    conn: &Connection,
    profile: &str,
    provider_id: &str,
    spec: &WorkSourcesSpec,
) -> Result<Value, DispatchError> {
    let overrides = work_overrides(conn, profile, provider_id).map_err(db_error)?;
    let sources: Vec<Value> = spec
        .sources
        .iter()
        .map(|s| {
            json!({
                "source_id": s.source_id,
                "enabled": work_effective_enabled(spec, &overrides, &s.source_id),
            })
        })
        .collect();
    Ok(json!({ "sources": sources }))
}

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
    let overrides = overrides(conn, profile, provider_id).map_err(db_error)?;
    let accepted = validate_items(spec, &overrides, api_version, request.items)
        .map_err(DispatchError::invalid_params)?;
    let first_stale: HashMap<String, i64> = conn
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
    // `unchecked_`: the connection is only reachable as `&Connection` behind the host mutex.
    let tx = conn.unchecked_transaction().map_err(db_error)?;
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

/// Returns the items of enabled criteria, or the first contract violation.
fn validate_items(
    spec: &SuggestionsSpec,
    overrides: &HashMap<String, bool>,
    api_version: u32,
    items: Vec<Suggestion>,
) -> Result<Vec<Suggestion>, String> {
    if items.len() > MAX_ITEMS {
        return Err(format!("suggestions.set accepts at most {MAX_ITEMS} items"));
    }
    let mut ids = HashSet::new();
    for item in &items {
        // `author` arrived in api_version 33; older workers must not publish it.
        if item.author.is_some() && api_version < AUTHOR_API_VERSION {
            return Err(format!(
                "suggestion {:?}: author requires api_version >= {AUTHOR_API_VERSION}",
                item.id
            ));
        }
        validate_item(spec, item, false)?;
        if !ids.insert(item.id.as_str()) {
            return Err(format!("duplicate suggestion id {:?}", item.id));
        }
    }
    Ok(items
        .into_iter()
        .filter(|item| effective_enabled(spec, overrides, &item.criterion))
        .collect())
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

/// Validates one publish against the declared sources and the field bounds,
/// before anything is stored. Every item must be valid: a worker that publishes
/// a broken item publishes none of them.
fn validate_work_items(spec: &WorkSourcesSpec, items: &[WorkItem]) -> Result<(), String> {
    if items.len() > MAX_ITEMS {
        return Err(format!("work_items.set accepts at most {MAX_ITEMS} items"));
    }
    let mut seen = HashSet::new();
    for item in items {
        if !spec.sources.iter().any(|s| s.source_id == item.source_id) {
            return Err(format!(
                "work item {:?}: undeclared source {:?}",
                item.item_id, item.source_id
            ));
        }
        let bounded = [
            ("source_id", item.source_id.len(), MAX_KEY_BYTES),
            ("item_id", item.item_id.len(), MAX_KEY_BYTES),
            ("kind", item.kind.len(), MAX_WORK_KIND_BYTES),
            ("title", item.title.len(), MAX_TITLE_BYTES),
            ("summary", item.summary.len(), MAX_WORK_SUMMARY_BYTES),
            ("url", item.url.len(), MAX_URL_BYTES),
            ("source_state", item.source_state.len(), MAX_KEY_BYTES),
            (
                "repo",
                item.repo.as_ref().map_or(0, String::len),
                MAX_KEY_BYTES,
            ),
        ];
        if let Some((name, _, max)) = bounded.iter().find(|(_, len, max)| len > max) {
            return Err(format!(
                "work item {:?}: {name} is limited to {max} bytes",
                item.item_id
            ));
        }
        for (name, text) in [
            ("item_id", item.item_id.as_str()),
            ("kind", item.kind.as_str()),
            ("title", item.title.as_str()),
            ("source_state", item.source_state.as_str()),
        ] {
            if text.trim().is_empty() {
                return Err(format!("work item {name} must not be empty"));
            }
        }
        if !is_http_url(&item.url) {
            return Err(format!(
                "work item {:?}: url must be an http(s) address",
                item.item_id
            ));
        }
        if item.links.len() > MAX_WORK_LINKS {
            return Err(format!(
                "work item {:?}: at most {MAX_WORK_LINKS} links",
                item.item_id
            ));
        }
        for link in &item.links {
            if !is_http_url(&link.url)
                || link
                    .label
                    .as_ref()
                    .is_some_and(|l| l.len() > MAX_TITLE_BYTES)
            {
                return Err(format!(
                    "work item {:?}: every link needs an http(s) url and a label of at most {MAX_TITLE_BYTES} bytes",
                    item.item_id
                ));
            }
        }
        if item.facets.len() > MAX_WORK_FACETS {
            return Err(format!(
                "work item {:?}: at most {MAX_WORK_FACETS} facets",
                item.item_id
            ));
        }
        for facet in &item.facets {
            if facet.id.len() > MAX_KEY_BYTES
                || facet.label.len() > MAX_TITLE_BYTES
                || facet.value.len() > MAX_TITLE_BYTES
            {
                return Err(format!(
                    "work item {:?}: facet {:?} is too long",
                    item.item_id, facet.id
                ));
            }
        }
        if item
            .metadata
            .as_ref()
            .is_some_and(|m| m.source.len() > MAX_KEY_BYTES)
        {
            return Err(format!(
                "work item {:?}: metadata.source is limited to {MAX_KEY_BYTES} bytes",
                item.item_id
            ));
        }
        if !seen.insert((item.source_id.as_str(), item.item_id.as_str())) {
            return Err(format!(
                "duplicate work item {:?} in source {:?}",
                item.item_id, item.source_id
            ));
        }
    }
    Ok(())
}

/// Everything a caller sees of an item except its state, so a republish that
/// only moves state apart from one that rewrites content.
fn work_content(item: &WorkItem) -> Value {
    let mut value = serde_json::to_value(item).unwrap_or(Value::Null);
    if let Value::Object(map) = &mut value {
        map.remove("state");
    }
    value
}

/// Stores one publish, recording a change for every item that appeared, moved
/// state or content, or went away, and advances the profile's cursor over them.
fn store_work_items(
    conn: &Connection,
    profile: &str,
    provider_id: &str,
    spec: &WorkSourcesSpec,
    items: &[WorkItem],
) -> Result<i64, DispatchError> {
    let previous: HashMap<(String, String), (String, i64)> = conn
        .prepare(
            "SELECT source_id, item_id, item_json, seq FROM work_items
             WHERE profile = ?1 AND provider_id = ?2",
        )
        .and_then(|mut query| {
            query
                .query_map(params![profile, provider_id], |row| {
                    Ok(((row.get(0)?, row.get(1)?), (row.get(2)?, row.get(3)?)))
                })?
                .collect()
        })
        .map_err(db_error)?;
    // `unchecked_`: the connection is only reachable as `&Connection` behind the host mutex.
    let tx = conn.unchecked_transaction().map_err(db_error)?;
    let start = cursor(&tx, profile).map_err(db_error)?;
    let mut next = start;
    let mut changes: Vec<(String, String, &str, i64)> = Vec::new();
    let hash = spec_hash(spec);
    let mut incoming = HashSet::new();
    for item in items {
        incoming.insert((item.source_id.as_str(), item.item_id.as_str()));
        let key = (item.source_id.clone(), item.item_id.clone());
        let change = match previous.get(&key) {
            None => Some("new"),
            Some((stored, _)) => match serde_json::from_str::<WorkItem>(stored) {
                Ok(old) if old.state != item.state => Some("state_changed"),
                Ok(old) if work_content(&old) != work_content(item) => Some("edited"),
                Ok(_) => None,
                Err(_) => Some("new"),
            },
        };
        let seq = match change {
            Some(change) => {
                next += 1;
                changes.push((item.source_id.clone(), item.item_id.clone(), change, next));
                next
            }
            None => previous.get(&key).map_or(0, |(_, seq)| *seq),
        };
        let json = serde_json::to_string(item)
            .map_err(|e| DispatchError::internal(format!("encode work item: {e}")))?;
        tx.execute(
            "INSERT INTO work_items (profile, provider_id, source_id, item_id, item_json, state, updated_at, seq, spec_hash)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT (profile, provider_id, source_id, item_id)
             DO UPDATE SET item_json = ?5, state = ?6, updated_at = ?7, seq = ?8, spec_hash = ?9",
            params![
                profile,
                provider_id,
                item.source_id,
                item.item_id,
                json,
                item.state.as_str(),
                item.updated_at,
                seq,
                hash
            ],
        )
        .map_err(db_error)?;
    }
    // A source the worker stopped publishing closes what it left behind.
    for (source_id, item_id) in previous.keys() {
        if incoming.contains(&(source_id.as_str(), item_id.as_str())) {
            continue;
        }
        next += 1;
        changes.push((source_id.clone(), item_id.clone(), "closed", next));
        tx.execute(
            "DELETE FROM work_items WHERE profile = ?1 AND provider_id = ?2 AND source_id = ?3 AND item_id = ?4",
            params![profile, provider_id, source_id, item_id],
        )
        .map_err(db_error)?;
    }
    for (source_id, item_id, change, seq) in &changes {
        tx.execute(
            "INSERT INTO work_item_changes (profile, provider_id, source_id, item_id, seq, change)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT (profile, provider_id, source_id, item_id)
             DO UPDATE SET seq = ?5, change = ?6",
            params![profile, provider_id, source_id, item_id, seq, change],
        )
        .map_err(db_error)?;
    }
    if next != start {
        tx.execute(
            "INSERT INTO work_item_cursors (profile, seq) VALUES (?1, ?2)
             ON CONFLICT (profile) DO UPDATE SET seq = ?2",
            params![profile, next],
        )
        .map_err(db_error)?;
    }
    tx.commit().map_err(db_error)?;
    Ok(next)
}

/// Validates and stores one publish of a provider's work items.
pub fn work_set(
    conn: &Connection,
    profile: &str,
    provider_id: &str,
    spec: &WorkSourcesSpec,
    params: &Value,
) -> Result<Value, DispatchError> {
    let request: SetWorkItems = serde_json::from_value(params.clone()).map_err(|e| {
        DispatchError::invalid_params(format!("invalid work_items.set params: {e}"))
    })?;
    let total = request.items.len();
    validate_work_items(spec, &request.items).map_err(DispatchError::invalid_params)?;
    let overrides = work_overrides(conn, profile, provider_id).map_err(db_error)?;
    // A source the profile switched off is not stored; switching it back on
    // shows it again at the next publish.
    let items: Vec<WorkItem> = request
        .items
        .into_iter()
        .filter(|item| work_effective_enabled(spec, &overrides, &item.source_id))
        .collect();
    let cursor = store_work_items(conn, profile, provider_id, spec, &items)?;
    Ok(json!({
        "ok": true,
        "accepted": items.len(),
        "dropped": total - items.len(),
        "cursor": cursor,
    }))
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
            let err = validate_items(&spec(), &HashMap::new(), AUTHOR_API_VERSION, vec![bad])
                .unwrap_err();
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
            assert!(validate_items(&spec(), &HashMap::new(), AUTHOR_API_VERSION, vec![ok]).is_ok());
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
                validate_items(&spec(), &HashMap::new(), AUTHOR_API_VERSION, vec![bad]).is_err(),
                "{url} accepted"
            );
        }
        let dup = validate_items(
            &spec(),
            &HashMap::new(),
            AUTHOR_API_VERSION,
            vec![item("a", "assigned"), item("a", "assigned")],
        );
        assert!(dup.unwrap_err().contains("duplicate"));
        let many = (0..=MAX_ITEMS)
            .map(|n| item(&n.to_string(), "assigned"))
            .collect();
        assert!(
            validate_items(&spec(), &HashMap::new(), AUTHOR_API_VERSION, many)
                .unwrap_err()
                .contains("at most 500")
        );
    }

    #[test]
    fn work_item_contract_violations_are_rejected() {
        type Mutate = fn(&mut WorkItem);
        let cases: [(&str, Mutate); 8] = [
            ("undeclared source", |i| i.source_id = "nope".into()),
            ("must not be empty", |i| i.title = " ".into()),
            ("http(s)", |i| i.url = "file:///etc/passwd".into()),
            ("limited to 512", |i| i.title = "x".repeat(513)),
            ("at most 16 links", |i| {
                i.links = (0..=MAX_WORK_LINKS)
                    .map(|_| aoe_plugin_api::WorkLink {
                        url: "https://example.com".into(),
                        label: None,
                    })
                    .collect()
            }),
            ("at most 32 facets", |i| {
                i.facets = (0..=MAX_WORK_FACETS)
                    .map(|_| aoe_plugin_api::WorkFacet {
                        id: "a".into(),
                        label: "A".into(),
                        value: "v".into(),
                    })
                    .collect()
            }),
            ("duplicate work item", |i| i.item_id = "1".into()),
            ("limited to 4096", |i| i.summary = "x".repeat(4097)),
        ];
        for (expected, mutate) in cases {
            let mut bad = work_item("issues", "1");
            mutate(&mut bad);
            let items = if expected.starts_with("duplicate") {
                vec![work_item("issues", "1"), bad]
            } else {
                vec![bad]
            };
            let err = validate_work_items(&work_spec(), &items).unwrap_err();
            assert!(err.contains(expected), "{expected:?} not in {err:?}");
        }
        assert!(validate_work_items(&work_spec(), &[work_item("issues", "1")]).is_ok());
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
        agent.spec.as_mut().unwrap().uses_agent = true;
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
