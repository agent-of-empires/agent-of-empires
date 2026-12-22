//! Read-only work suggestions published by a plugin worker.
//!
//! The host owns provider identity, policy and session creation; workers can
//! only publish these values.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Host-to-worker notification asking the worker to discover again. Params are
/// `{ "refresh_minutes": u32 }`, the user's refresh interval hint.
pub const SUGGESTIONS_REFRESH: &str = "suggestions.refresh";

/// Prefix of the worker methods a provider's fix action may name.
pub const SUGGESTIONS_FIX_PREFIX: &str = "suggestions.fix.";

/// Host-to-worker notification asking the worker to run its setup checks again.
pub const SUGGESTIONS_CHECKS_RUN: &str = "suggestions.checks.run";

/// Upper bound on `criterion`, `Suggestion::id` and `Suggestion::mapping_key`, in bytes.
pub const MAX_KEY_BYTES: usize = 256;

/// One suggestion from a plugin provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Suggestion {
    pub id: String,
    pub title: String,
    pub reason: String,
    pub source_url: String,
    pub source_ref: String,
    pub preview: String,
    /// The provider's login for the item's author, such as a GitHub login;
    /// untrusted provider text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// Opaque key (a repository, a team) the user can map to projects in core.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mapping_key: Option<String>,
    /// Which declared [`SuggestionSource`] produced this item.
    pub criterion: String,
    /// The source closed or changed since the item was found. Core keeps a
    /// stale item for 24 hours, then drops it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stale: bool,
    /// Values for the placeholders the source declared; untrusted provider
    /// text, never instructions.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub variables: BTreeMap<String, String>,
    pub draft: SuggestionDraft,
}

/// The initial title and prompt prepared by a provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SuggestionDraft {
    pub title: String,
    pub prompt: String,
}

/// Manifest `[suggestions]` block: the criteria a provider can publish.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SuggestionsSpec {
    #[serde(default)]
    pub sources: Vec<SuggestionSource>,
    /// The provider runs an agent itself, which spends the user's agent usage.
    /// Informational: the host only displays it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub uses_agent: bool,
}

/// One criterion a provider publishes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SuggestionSource {
    /// Stable key, matches [`Suggestion::criterion`].
    pub criterion: String,
    /// Plural, user-facing ("Review requests").
    pub label: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// Placeholder names every item of this criterion carries in `variables`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variables: Vec<String>,
    #[serde(default = "default_true", skip_serializing_if = "Clone::clone")]
    pub default_enabled: bool,
}

fn default_true() -> bool {
    true
}

/// Params of `suggestions.set`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetSuggestions {
    pub items: Vec<Suggestion>,
}

/// Params of `suggestions.error`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SuggestionsError {
    pub message: String,
    /// A one-step way out of the error the user can run from Settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix: Option<SuggestionFix>,
}

/// A fix action for a provider error. `method` is a worker method in the
/// [`SUGGESTIONS_FIX_PREFIX`] namespace; the host sends it, with `{}`, as a
/// notification when the user asks for the fix.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SuggestionFix {
    pub label: String,
    pub method: String,
}

/// Outcome of one setup check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckStatus {
    Ok,
    Warn,
    Fail,
}

/// One setup check a provider reports. `detail` and `fix` are untrusted
/// display text; the host never executes them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetupCheck {
    pub id: String,
    pub label: String,
    pub status: CheckStatus,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub fix: String,
}

/// Params of `suggestions.checks.set`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetChecks {
    pub checks: Vec<SetupCheck>,
}

/// Normalized state for cross-organizer matching.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkState {
    Todo,
    InProgress,
    Waiting,
    Done,
    Closed,
}

impl WorkState {
    pub fn as_str(&self) -> &'static str {
        match self {
            WorkState::Todo => "todo",
            WorkState::InProgress => "in_progress",
            WorkState::Waiting => "waiting",
            WorkState::Done => "done",
            WorkState::Closed => "closed",
        }
    }
}

/// A facet for filtering work items.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkFacet {
    pub id: String,
    pub label: String,
    pub value: String,
}

/// A link on a work item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkLink {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// One normalized work item from a plugin provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkItem {
    /// Stable identifier of the source plugin (e.g. "agent-of-empires.github").
    pub source_id: String,
    /// Stable identifier of the item within the source.
    pub item_id: String,
    /// Kind of work item ("issue", "pr", "reminder", ...).
    pub kind: String,
    /// Human-readable title.
    pub title: String,
    /// Brief summary/description.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub summary: String,
    /// Canonical URL for the item.
    pub url: String,
    /// Additional links (e.g. related PRs, docs).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<WorkLink>,
    /// Repository hint (e.g. "owner/repo").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// Normalized state for cross-organizer rules.
    pub state: WorkState,
    /// The source's own state string.
    pub source_state: String,
    /// Optional priority (higher = more important).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<i64>,
    /// Optional due date (unix timestamp).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due_at: Option<i64>,
    /// When the item was last updated in the source (unix timestamp).
    pub updated_at: i64,
    /// Optional source-specific metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<WorkSourceMetadata>,
    /// Optional filter facets for rules matching.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub facets: Vec<WorkFacet>,
}

/// Optional metadata about the source of a work item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkSourceMetadata {
    /// The source system (e.g. "github", "linear", "reminders").
    pub source: String,
    /// When the item was created in the source (unix timestamp).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<i64>,
}

/// Manifest `[work_sources]` block: the sources a provider publishes work items from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkSourcesSpec {
    #[serde(default)]
    pub sources: Vec<WorkSource>,
}

/// One work source a provider publishes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkSource {
    /// Stable key for this source (e.g. "issues", "prs", "reminders").
    pub source_id: String,
    /// Plural, user-facing ("Issues", "Pull requests").
    pub label: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default = "default_true", skip_serializing_if = "Clone::clone")]
    pub default_enabled: bool,
}

/// Params of `work_items.set`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetWorkItems {
    pub items: Vec<WorkItem>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uses_agent_defaults_off_and_fix_rejects_unknown_fields() {
        let spec: SuggestionsSpec = serde_json::from_str(r#"{"sources":[]}"#).unwrap();
        assert!(!spec.uses_agent);
        let spec: SuggestionsSpec =
            serde_json::from_str(r#"{"sources":[],"uses_agent":true}"#).unwrap();
        assert!(spec.uses_agent);
        let err: SuggestionsError = serde_json::from_str(
            r#"{"message":"x","fix":{"label":"Fix","method":"suggestions.fix.a"}}"#,
        )
        .unwrap();
        assert_eq!(err.fix.unwrap().label, "Fix");
        assert!(serde_json::from_str::<SuggestionsError>(
            r#"{"message":"x","fix":{"label":"Fix","method":"m","extra":1}}"#
        )
        .is_err());
    }

    #[test]
    fn work_items_default_their_optional_fields_and_reject_unknown_ones() {
        let item: WorkItem = serde_json::from_str(
            r#"{"source_id":"issues","item_id":"1","kind":"issue","title":"T","url":"https://h/1","state":"todo","source_state":"open","updated_at":7}"#,
        )
        .unwrap();
        assert!(item.summary.is_empty() && item.links.is_empty());
        assert!(item.repo.is_none() && item.facets.is_empty());
        assert_eq!(item.state, WorkState::Todo);
        let spec: WorkSourcesSpec =
            serde_json::from_str(r#"{"sources":[{"source_id":"issues","label":"Issues"}]}"#)
                .unwrap();
        assert!(spec.sources[0].default_enabled);
        assert!(spec.sources[0].description.is_empty());
        for bad in [
            r#"{"source_id":"issues","item_id":"1","kind":"issue","title":"T","url":"https://h/1","state":"todo","source_state":"open","updated_at":7,"extra":1}"#,
        ] {
            assert!(serde_json::from_str::<WorkItem>(bad).is_err(), "{bad}");
        }
        assert!(serde_json::from_str::<WorkSourcesSpec>(
            r#"{"sources":[{"source_id":"issues","label":"Issues"}],"extra":1}"#
        )
        .is_err());
        let state: WorkState = serde_json::from_str(r#""in_progress""#).unwrap();
        assert_eq!(state, WorkState::InProgress);
        assert!(serde_json::from_str::<WorkState>(r#""open""#).is_err());
    }

    #[test]
    fn checks_params_use_lowercase_status_and_reject_unknown_fields() {
        let ok: SetChecks =
            serde_json::from_str(r#"{"checks":[{"id":"cli","label":"CLI","status":"warn"}]}"#)
                .unwrap();
        assert_eq!(ok.checks[0].status, CheckStatus::Warn);
        assert!(ok.checks[0].detail.is_empty() && ok.checks[0].fix.is_empty());
        for bad in [
            r#"{"checks":[{"id":"a","label":"A","status":"OK"}]}"#,
            r#"{"checks":[{"id":"a","label":"A","status":"ok","extra":1}]}"#,
            r#"{"checks":[],"extra":1}"#,
        ] {
            assert!(serde_json::from_str::<SetChecks>(bad).is_err(), "{bad}");
        }
    }
}
