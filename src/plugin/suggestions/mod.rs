//! Host side of plugin suggestions: validation of worker RPCs and the
//! profile-scoped store behind them.
//!
//! Rows are keyed by `effective_profile`, resolved by the callers on publish and
//! on read alike. A provider's display name and source metadata come from the
//! manifest; only status, items, source overrides, dismissals and start
//! presets are stored.
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use aoe_plugin_api::suggestions::{WorkSourcesSpec, MAX_KEY_BYTES, SUGGESTIONS_FIX_PREFIX};
use aoe_plugin_api::{
    SetChecks, SetSuggestions, SetWorkItems, SetupCheck, Suggestion, SuggestionDraft,
    SuggestionFix, SuggestionsError, SuggestionsSpec, WorkItem, WorkState,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

use super::host_api::DispatchError;
use crate::session::config::profile_config::resolve_config_or_warn;
use crate::session::config::repo_config::resolve_config_with_repo_or_warn;
use crate::session::projects::{self, Project};
use crate::session::{Instance, SuggestionOrigin, MAX_INITIAL_PROMPT_BYTES};
use std::path::Path;

const MAX_ITEMS: usize = 500;
const MAX_TITLE_BYTES: usize = 512;
const MAX_FIX_BYTES: usize = 64;
const MAX_REASON_BYTES: usize = 2048;
const MAX_URL_BYTES: usize = 2048;
const MAX_PROJECT_BYTES: usize = 4096;
const MAX_PREVIEW_BYTES: usize = 16 * 1024;
const MAX_VARIABLE_VALUE_BYTES: usize = 2048;
const MAX_ERROR_BYTES: usize = 4096;
const MAX_CHECKS: usize = 32;
/// How long an item stays listed after its provider marked it stale.
const STALE_TTL_SECS: i64 = 24 * 60 * 60;
const MAX_CHECK_TEXT_BYTES: usize = 2048;
/// The payload `api_version` a suggestion's `author` field needs.
const AUTHOR_API_VERSION: u32 = 33;
pub const MAX_MAPPING_PROJECTS: usize = 16;
/// Bounds of one published work item and of a publish as a whole.
const MAX_WORK_KIND_BYTES: usize = 64;
const MAX_WORK_SUMMARY_BYTES: usize = 4096;
const MAX_WORK_LINKS: usize = 16;
const MAX_WORK_FACETS: usize = 32;

/// An active plugin that declares `[suggestions]` or `[work_sources]` and has a worker.
pub struct Provider {
    pub id: String,
    pub name: String,
    pub spec: Option<SuggestionsSpec>,
    pub work_sources: Option<WorkSourcesSpec>,
}

pub fn providers() -> Vec<Provider> {
    let registry = crate::plugin::registry();
    std::iter::once(agent::provider())
        .chain(
            registry
                .active()
                .filter(|p| p.manifest.runtime.is_some())
                .filter_map(|p| {
                    let spec = p.manifest.suggestions.clone();
                    let work_sources = p.manifest.work_sources.clone();
                    (spec.is_some() || work_sources.is_some()).then_some(Provider {
                        id: p.id().to_string(),
                        name: p.manifest.name.clone(),
                        spec,
                        work_sources,
                    })
                }),
        )
        .collect()
}

/// Display name of the provider with `id`, or the built-in agent provider's name.
pub fn provider_name(id: &str) -> Option<String> {
    if id == AGENT_PROVIDER_ID {
        return Some(agent::provider().name);
    }
    crate::plugin::registry()
        .active()
        .find(|p| p.id() == id)
        .map(|p| p.manifest.name.clone())
}

/// Identifies the manifest spec a publication was validated against. Reads show
/// only items stamped with the provider's current spec, so a worker that
/// publishes late under an older manifest never surfaces under a newer one.
pub fn spec_hash<T: serde::Serialize>(spec: &T) -> String {
    use sha2::{Digest, Sha256};
    let bytes = serde_json::to_vec(spec).unwrap_or_default();
    Sha256::digest(bytes)
        .iter()
        .fold(String::new(), |acc, b| acc + &format!("{b:02x}"))
}

/// What a dismissal hides. `Item` hides the suggestion until the user restores
/// it; `Trigger` hides only the published occurrence, so the item returns once
/// the provider publishes it with different content.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DismissScope {
    #[default]
    Item,
    Trigger,
}

/// The parts of an item that make it the occurrence the user dismissed: what
/// it shows and what starting it would do. Named fields rather than the whole
/// item, so routing metadata, provenance and a field added later do not pass
/// for a new occurrence.
#[derive(serde::Serialize)]
struct Occurrence<'a> {
    title: &'a str,
    reason: &'a str,
    preview: &'a str,
    source_url: &'a str,
    source_ref: &'a str,
    variables: &'a BTreeMap<String, String>,
    draft: &'a SuggestionDraft,
}

/// Identifies the published occurrence of an item. A trigger-scoped dismissal
/// holds while this stays the same.
pub(crate) fn trigger_hash(item: &Suggestion) -> String {
    use sha2::{Digest, Sha256};
    let occurrence = Occurrence {
        title: &item.title,
        reason: &item.reason,
        preview: &item.preview,
        source_url: &item.source_url,
        source_ref: &item.source_ref,
        variables: &item.variables,
        draft: &item.draft,
    };
    let bytes = serde_json::to_vec(&occurrence).unwrap_or_default();
    Sha256::digest(bytes)
        .iter()
        .fold(String::new(), |acc, b| acc + &format!("{b:02x}"))
}

pub(crate) fn init(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS suggestion_providers (
             profile     TEXT NOT NULL,
             provider_id TEXT NOT NULL,
             error       TEXT,
             updated_at  INTEGER NOT NULL,
             PRIMARY KEY (profile, provider_id)
         );
         CREATE TABLE IF NOT EXISTS suggestion_items (
             profile     TEXT NOT NULL,
             provider_id TEXT NOT NULL,
             item_id     TEXT NOT NULL,
             item_json   TEXT NOT NULL,
             position    INTEGER NOT NULL DEFAULT 0,
             spec_hash   TEXT NOT NULL DEFAULT '',
             PRIMARY KEY (profile, provider_id, item_id)
         );
         CREATE TABLE IF NOT EXISTS suggestion_sources (
             profile     TEXT NOT NULL,
             provider_id TEXT NOT NULL,
             criterion   TEXT NOT NULL,
             enabled     INTEGER NOT NULL,
             PRIMARY KEY (profile, provider_id, criterion)
         );
         CREATE TABLE IF NOT EXISTS suggestion_dismissals (
             profile     TEXT NOT NULL,
             provider_id TEXT NOT NULL,
             item_id     TEXT NOT NULL,
             -- `''` is a permanent dismissal; otherwise the occurrence's hash.
             trigger     TEXT NOT NULL DEFAULT '',
             PRIMARY KEY (profile, provider_id, item_id)
         );
         CREATE TABLE IF NOT EXISTS suggestion_presets (
             profile     TEXT NOT NULL,
             provider_id TEXT NOT NULL,
             criterion   TEXT NOT NULL,
             preset_json TEXT NOT NULL,
             PRIMARY KEY (profile, provider_id, criterion)
         );
         CREATE TABLE IF NOT EXISTS suggestion_mappings (
             profile       TEXT NOT NULL,
             provider_id   TEXT NOT NULL,
             mapping_key   TEXT NOT NULL,
             projects_json TEXT NOT NULL,
             PRIMARY KEY (profile, provider_id, mapping_key)
         );
         CREATE TABLE IF NOT EXISTS suggestion_fixes (
             profile     TEXT NOT NULL,
             provider_id TEXT NOT NULL,
             label       TEXT NOT NULL,
             method      TEXT NOT NULL,
             PRIMARY KEY (profile, provider_id)
         );
         CREATE TABLE IF NOT EXISTS suggestion_stale (
             profile     TEXT NOT NULL,
             provider_id TEXT NOT NULL,
             item_id     TEXT NOT NULL,
             since       INTEGER NOT NULL,
             PRIMARY KEY (profile, provider_id, item_id)
         );
         CREATE TABLE IF NOT EXISTS suggestion_checks (
             profile     TEXT NOT NULL,
             provider_id TEXT NOT NULL,
             checks_json TEXT NOT NULL,
             PRIMARY KEY (profile, provider_id)
         );
         CREATE TABLE IF NOT EXISTS suggestion_preferences (
             profile         TEXT PRIMARY KEY,
             homepage        INTEGER NOT NULL DEFAULT 1,
             sidebar         INTEGER NOT NULL DEFAULT 0,
             refresh_minutes INTEGER NOT NULL DEFAULT 15,
             show_source_ref INTEGER NOT NULL DEFAULT 1
         );
         CREATE TABLE IF NOT EXISTS suggestion_links (
             profile     TEXT NOT NULL,
             provider_id TEXT NOT NULL,
             item_id     TEXT NOT NULL,
             holder      TEXT NOT NULL,
             pending     INTEGER NOT NULL,
             started_via TEXT NOT NULL DEFAULT 'wizard',
             started_prompt TEXT,
             PRIMARY KEY (profile, provider_id, item_id)
         );
         CREATE TABLE IF NOT EXISTS suggestion_auto_sessions (
             session_id   TEXT PRIMARY KEY,
             profile      TEXT NOT NULL,
             provider_id  TEXT NOT NULL,
             item_id      TEXT NOT NULL,
             criterion    TEXT NOT NULL,
             -- The Project path the sweep admitted it under; absent on rows
             -- adopted from a build that did not record one.
             project_path TEXT,
             pending      INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS suggestion_provider_prefs (
             profile     TEXT NOT NULL,
             provider_id TEXT NOT NULL,
             enabled     INTEGER NOT NULL DEFAULT 0,
             sort_order  INTEGER NOT NULL DEFAULT 2147483647,
             PRIMARY KEY (profile, provider_id)
         );
         CREATE TABLE IF NOT EXISTS suggestion_auto_start (
             profile     TEXT NOT NULL,
             provider_id TEXT NOT NULL,
             criterion   TEXT NOT NULL,
             cap         INTEGER NOT NULL,
             in_flight   INTEGER NOT NULL DEFAULT 3,
             PRIMARY KEY (profile, provider_id, criterion)
         );
         CREATE TABLE IF NOT EXISTS suggestion_auto_started (
             profile     TEXT NOT NULL,
             provider_id TEXT NOT NULL,
             item_id     TEXT NOT NULL,
             failure     TEXT,
             PRIMARY KEY (profile, provider_id, item_id)
         );
         CREATE TABLE IF NOT EXISTS suggestion_auto_skips (
             profile     TEXT NOT NULL,
             provider_id TEXT NOT NULL,
             item_id     TEXT NOT NULL,
             note        TEXT NOT NULL,
             PRIMARY KEY (profile, provider_id, item_id)
         );
         CREATE TABLE IF NOT EXISTS work_items (
             profile     TEXT NOT NULL,
             provider_id TEXT NOT NULL,
             source_id   TEXT NOT NULL,
             item_id     TEXT NOT NULL,
             item_json   TEXT NOT NULL,
             state       TEXT NOT NULL,
             updated_at  INTEGER NOT NULL,
             -- The change that last rewrote this row, for the `since` cursor.
             seq         INTEGER NOT NULL,
             spec_hash   TEXT NOT NULL DEFAULT '',
             PRIMARY KEY (profile, provider_id, source_id, item_id)
         );
         CREATE TABLE IF NOT EXISTS work_item_changes (
             profile     TEXT NOT NULL,
             provider_id TEXT NOT NULL,
             source_id   TEXT NOT NULL,
             item_id     TEXT NOT NULL,
             seq         INTEGER NOT NULL,
             change      TEXT NOT NULL,
             PRIMARY KEY (profile, provider_id, source_id, item_id)
         );
         CREATE TABLE IF NOT EXISTS work_item_cursors (
             profile TEXT PRIMARY KEY,
             seq     INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS work_source_overrides (
             profile     TEXT NOT NULL,
             provider_id TEXT NOT NULL,
             source_id   TEXT NOT NULL,
             enabled     INTEGER NOT NULL,
             PRIMARY KEY (profile, provider_id, source_id)
         );",
    )?;
    Ok(())
}

fn db_error(e: rusqlite::Error) -> DispatchError {
    DispatchError::internal(format!("suggestions store: {e}"))
}

/// Stored per-criterion switches; a criterion without a row follows the
/// manifest default.
fn overrides(
    conn: &Connection,
    profile: &str,
    provider_id: &str,
) -> rusqlite::Result<HashMap<String, bool>> {
    conn.prepare(
        "SELECT criterion, enabled FROM suggestion_sources WHERE profile = ?1 AND provider_id = ?2",
    )?
    .query_map(params![profile, provider_id], |row| {
        Ok((row.get(0)?, row.get(1)?))
    })?
    .collect()
}

fn effective_enabled(
    spec: &SuggestionsSpec,
    overrides: &HashMap<String, bool>,
    criterion: &str,
) -> bool {
    overrides.get(criterion).copied().unwrap_or_else(|| {
        spec.sources
            .iter()
            .find(|s| s.criterion == criterion)
            .is_some_and(|s| s.default_enabled)
    })
}

pub(super) fn work_effective_enabled(
    spec: &WorkSourcesSpec,
    overrides: &HashMap<String, bool>,
    source_id: &str,
) -> bool {
    overrides.get(source_id).copied().unwrap_or_else(|| {
        spec.sources
            .iter()
            .find(|s| s.source_id == source_id)
            .is_some_and(|s| s.default_enabled)
    })
}

mod agent;
mod auto;
mod ingest;
mod links;
mod prefs;
mod prepare;
mod preset;
mod store;
#[cfg(any(test, debug_assertions))]
pub mod test_support;

pub use agent::{push as push_agent, Push as AgentPush, PROVIDER_ID as AGENT_PROVIDER_ID};
pub use auto::*;
pub(crate) use ingest::*;
pub use links::*;
pub use prefs::*;
pub use prepare::*;
pub use preset::*;
pub use store::*;

#[cfg(test)]
mod fixtures {
    use super::*;
    use aoe_plugin_api::suggestions::WorkSource;
    use aoe_plugin_api::{SuggestionDraft, SuggestionSource};

    pub(super) fn spec() -> SuggestionsSpec {
        let source = |criterion: &str, variables: &[&str], default_enabled| SuggestionSource {
            criterion: criterion.into(),
            label: criterion.into(),
            description: String::new(),
            variables: variables.iter().map(|v| v.to_string()).collect(),
            default_enabled,
        };
        SuggestionsSpec {
            sources: vec![
                source("assigned", &["repo"], true),
                source("quiet", &[], false),
            ],
            uses_agent: false,
        }
    }

    pub(super) fn item(id: &str, criterion: &str) -> Suggestion {
        Suggestion {
            id: id.into(),
            title: "Work".into(),
            reason: "Assigned".into(),
            source_url: "https://example.com/1".into(),
            source_ref: "example/1".into(),
            preview: "body".into(),
            author: None,
            project: None,
            mapping_key: None,
            criterion: criterion.into(),
            stale: false,
            variables: if criterion == "assigned" {
                [("repo".to_string(), "acme/widgets".to_string())].into()
            } else {
                Default::default()
            },
            draft: SuggestionDraft {
                title: "Work".into(),
                prompt: "Do work".into(),
            },
        }
    }

    pub(super) fn store() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        init(&conn).unwrap();
        conn
    }

    pub(super) fn provider() -> Provider {
        Provider {
            id: "acme.github".into(),
            name: "GitHub".into(),
            spec: Some(spec()),
            work_sources: None,
        }
    }

    pub(super) fn work_spec() -> WorkSourcesSpec {
        WorkSourcesSpec {
            sources: vec![
                WorkSource {
                    source_id: "issues".into(),
                    label: "Issues".into(),
                    description: String::new(),
                    default_enabled: true,
                },
                WorkSource {
                    source_id: "prs".into(),
                    label: "Pull requests".into(),
                    description: String::new(),
                    default_enabled: false,
                },
            ],
        }
    }

    pub(super) fn work_item(source_id: &str, item_id: &str) -> WorkItem {
        WorkItem {
            source_id: source_id.into(),
            item_id: item_id.into(),
            kind: "issue".into(),
            title: "Fix it".into(),
            summary: String::new(),
            url: "https://example.com/1".into(),
            links: Vec::new(),
            repo: Some("acme/widgets".into()),
            state: WorkState::Todo,
            source_state: "open".into(),
            priority: None,
            due_at: None,
            updated_at: 7,
            metadata: None,
            facets: Vec::new(),
        }
    }

    pub(super) fn work_provider() -> Provider {
        Provider {
            id: "acme.github".into(),
            name: "GitHub".into(),
            spec: Some(spec()),
            work_sources: Some(work_spec()),
        }
    }

    pub(super) fn publish_work(conn: &Connection, profile: &str, items: &[WorkItem]) -> Value {
        work_set(
            conn,
            profile,
            "acme.github",
            &work_spec(),
            &json!({ "items": items }),
        )
        .unwrap()
    }

    pub(super) fn publish(conn: &Connection, profile: &str, items: &[Suggestion]) -> Value {
        set(
            conn,
            profile,
            "acme.github",
            &spec(),
            aoe_plugin_api::API_VERSION,
            &json!({ "items": items }),
        )
        .unwrap()
    }

    /// The snapshot with the fixture provider switched on, as providers start off.
    pub(super) fn snap(conn: &Connection, profile: &str) -> Value {
        conn.execute(
            "INSERT OR IGNORE INTO suggestion_provider_prefs (profile, provider_id, enabled)
             VALUES (?1, 'acme.github', 1)",
            [profile],
        )
        .unwrap();
        snapshot(conn, profile, &[provider()]).unwrap()
    }

    pub(super) fn ids(snapshot: &Value) -> Vec<&str> {
        snapshot["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["id"].as_str().unwrap())
            .collect()
    }

    pub(super) fn check(id: &str, status: &str) -> Value {
        json!({ "id": id, "label": id, "status": status, "detail": "d", "fix": "run it" })
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;

    #[test]
    fn init_and_forgetting_a_publication_keep_the_rows_only_the_user_can_recreate() {
        let conn = Connection::open_in_memory().unwrap();
        init(&conn).unwrap();
        assert_eq!(publish(&conn, "p", &[item("a", "assigned")])["accepted"], 1);
        conn.execute_batch(
            "INSERT INTO suggestion_dismissals (profile, provider_id, item_id) VALUES ('p', 'acme.github', 'a');
             INSERT INTO suggestion_presets VALUES ('p', 'acme.github', 'assigned', '{}');
             INSERT INTO suggestion_mappings VALUES ('p', 'acme.github', 'k', '[]');
             INSERT INTO suggestion_links VALUES ('p', 'acme.github', 'a', 'h', 0, 'wizard', NULL);",
        )
        .unwrap();
        init(&conn).unwrap();
        assert_eq!(ids(&snap(&conn, "p")), ["a"]);
        forget_publication(&conn, "acme.github").unwrap();
        for table in [
            "suggestion_dismissals",
            "suggestion_presets",
            "suggestion_mappings",
            "suggestion_links",
        ] {
            let rows: i64 = conn
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(rows, 1, "{table}");
        }
    }
}
