//! Pure selectors for rendering the daemon's plugin UI-state snapshot in the
//! native TUI (#2402), mirroring `web/src/lib/pluginUi.ts` but narrowed to what
//! a terminal can render: structured-view `StatusBar` / `DetailBadge` text,
//! `Notification` toasts, and `Pane` / `HomePane` blocks in a toggleable
//! overlay (#2467); session-scoped `RowColumn` text and `RowBadge` labels,
//! including itemized badges, in both home session lists; and `SortKey`
//! ordering in the remote-home picker. Icon glyphs are omitted; tooltips are
//! fallback labels for icon-only badges. Other slots have no native TUI surface.
//!
//! Side-effect-free, so the render layer can borrow the snapshot and the
//! filtering / tone-mapping is unit-testable without a daemon.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use aoe_plugin_api::UiSlot;
use ratatui::style::{Color, Style};
use serde_json::Value;

use crate::plugin::ui_state::{BadgePresentation, SortValue, Tone, UiEntry, UiSnapshot};
use crate::tui::styles::Theme;

/// Global entries for `slot`: those a plugin pushed without a `session_id`.
pub fn global_entries(snapshot: &UiSnapshot, slot: UiSlot) -> impl Iterator<Item = &UiEntry> {
    snapshot
        .entries
        .iter()
        .filter(move |e| e.slot == slot && e.session_id.is_none())
}

/// The object a badge renders from. With `items` (web shows those instead of
/// the top-level fields) it is the first item with text, since the TUI cannot
/// cycle; otherwise the payload itself.
fn badge_source(entry: &UiEntry) -> Option<&Value> {
    match entry.payload.get("items").and_then(Value::as_array) {
        Some(items) => items.iter().find(|i| {
            i.get("text")
                .and_then(Value::as_str)
                .is_some_and(|t| !t.trim().is_empty())
        }),
        None => Some(&entry.payload),
    }
}

/// The renderable `text` of a `StatusBar` / `DetailBadge` entry. Defensive: the
/// daemon validates payloads, but a skewed entry must not panic the renderer.
pub fn entry_text(entry: &UiEntry) -> Option<&str> {
    badge_source(entry)?
        .get("text")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// The entry's tone, if it carries a valid one.
pub fn entry_tone(entry: &UiEntry) -> Option<Tone> {
    badge_source(entry)?
        .get("tone")
        .and_then(|v| serde_json::from_value::<Tone>(v.clone()).ok())
}

/// A plugin's `sort-key`: which `row-column` to order by, and which way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SortSpec {
    pub plugin_id: String,
    pub entry_id: String,
    pub label: String,
    column: String,
    pub descending: bool,
}

/// Global `SortKey` entries in snapshot order. Entries missing a label or
/// column are skipped; direction defaults to ascending.
pub fn sort_specs(snapshot: &UiSnapshot) -> Vec<SortSpec> {
    let text = |e: &UiEntry, key: &str| {
        e.payload
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    global_entries(snapshot, UiSlot::SortKey)
        .filter_map(|e| {
            Some(SortSpec {
                plugin_id: e.plugin_id.clone(),
                entry_id: e.id.clone(),
                label: text(e, "label")?,
                column: text(e, "column")?,
                descending: e.payload.get("direction").and_then(Value::as_str) == Some("desc"),
            })
        })
        .collect()
}

/// `session_id` to the referenced `row-column`'s `sort_value`. Sessions without
/// a finite number or string are absent, and sink in [`compare_sort_values`].
pub fn sort_values<'a>(snapshot: &'a UiSnapshot, spec: &SortSpec) -> HashMap<&'a str, SortValue> {
    snapshot
        .entries
        .iter()
        .filter(|e| {
            e.slot == UiSlot::RowColumn && e.plugin_id == spec.plugin_id && e.id == spec.column
        })
        .filter_map(|e| {
            let value = match e.payload.get("sort_value")? {
                Value::Number(n) => SortValue::Number(n.as_f64().filter(|f| f.is_finite())?),
                Value::String(s) => SortValue::String(s.clone()),
                _ => return None,
            };
            Some((e.session_id.as_deref()?, value))
        })
        .collect()
}

/// Missing values sink in both directions; numbers sort before strings when
/// mixed.
pub fn compare_sort_values(
    a: Option<&SortValue>,
    b: Option<&SortValue>,
    descending: bool,
) -> Ordering {
    let ord = match (a, b) {
        (None, None) => return Ordering::Equal,
        (None, Some(_)) => return Ordering::Greater,
        (Some(_), None) => return Ordering::Less,
        (Some(SortValue::Number(x)), Some(SortValue::Number(y))) => x.total_cmp(y),
        (Some(SortValue::String(x)), Some(SortValue::String(y))) => x.cmp(y),
        (Some(SortValue::Number(_)), Some(SortValue::String(_))) => Ordering::Less,
        (Some(SortValue::String(_)), Some(SortValue::Number(_))) => Ordering::Greater,
    };
    if descending {
        ord.reverse()
    } else {
        ord
    }
}

/// Session-scoped `RowColumn` text and `RowBadge` labels, including itemized
/// badges. Icon-only badges use their tooltip; unlabeled icons stay omitted.
pub fn session_row_statuses<'a>(
    snapshot: &'a UiSnapshot,
    session_id: &'a str,
) -> impl Iterator<Item = (&'a str, &'a str, Option<Tone>, BadgePresentation)> + Clone {
    snapshot
        .entries
        .iter()
        .filter(move |entry| {
            entry.session_id.as_deref() == Some(session_id)
                && matches!(entry.slot, UiSlot::RowBadge | UiSlot::RowColumn)
        })
        .flat_map(|entry| {
            let items = entry.payload.get("items").and_then(Value::as_array);
            let item_statuses =
                items
                    .into_iter()
                    .flat_map(|items| items.iter())
                    .filter_map(move |item| {
                        let text = item
                            .get("text")
                            .or_else(|| item.get("tooltip"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|text| !text.is_empty())?;
                        let tone = item
                            .get("tone")
                            .and_then(|value| serde_json::from_value(value.clone()).ok());
                        let presentation = row_badge_presentation(item, item.get("text").is_some());
                        Some((entry.plugin_id.as_str(), text, tone, presentation))
                    });
            let fallback = std::iter::once(entry)
                .filter(move |_| items.is_none())
                .filter_map(|entry| {
                    let label = entry_text(entry);
                    let text = label.or_else(|| {
                        (entry.slot == UiSlot::RowBadge)
                            .then(|| entry.payload.get("tooltip").and_then(Value::as_str))
                            .flatten()
                            .map(str::trim)
                            .filter(|text| !text.is_empty())
                    })?;
                    let presentation = if entry.slot == UiSlot::RowBadge {
                        row_badge_presentation(&entry.payload, label.is_some())
                    } else {
                        BadgePresentation::Text
                    };
                    Some((
                        entry.plugin_id.as_str(),
                        text,
                        entry_tone(entry),
                        presentation,
                    ))
                });
            item_statuses.chain(fallback)
        })
}

/// An http(s) link carried by a Session's row-badge or row-column status entry.
pub struct SessionRowLink {
    pub plugin_id: String,
    /// The plugin's display name from the daemon response.
    pub plugin_name: String,
    pub url: String,
    /// The item's tooltip or text, empty when it has neither.
    pub label: String,
}

/// Openable http(s) links from the Session's row-badge and row-column entries,
/// in snapshot order and deduplicated by URL. The daemon marks each entry's
/// publisher as openable, so a plugin disabled elsewhere loses its links on
/// the next poll. Item links replace a top-level link, matching the web's
/// badge link resolution.
pub fn session_row_links(snapshot: &UiSnapshot, session_id: &str) -> Vec<SessionRowLink> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for entry in &snapshot.entries {
        if entry.session_id.as_deref() != Some(session_id)
            || !matches!(entry.slot, UiSlot::RowBadge | UiSlot::RowColumn)
            || !entry.links_openable
        {
            continue;
        }
        let mut push = |href: Option<&Value>, label: Option<&Value>| {
            let Some(href) = href.and_then(Value::as_str) else {
                return;
            };
            if !crate::util::is_http_url(href) || !seen.insert(href.to_string()) {
                return;
            }
            let label = label
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|label| !label.is_empty())
                .unwrap_or_default()
                .to_string();
            out.push(SessionRowLink {
                plugin_id: entry.plugin_id.clone(),
                plugin_name: entry.plugin_name.clone().unwrap_or_default(),
                url: href.to_string(),
                label,
            });
        };
        if let Some(items) = entry.payload.get("items").and_then(Value::as_array) {
            for item in items {
                push(
                    item.get("href"),
                    item.get("tooltip").or_else(|| item.get("text")),
                );
            }
        } else {
            push(
                entry.payload.get("href"),
                entry
                    .payload
                    .get("tooltip")
                    .or_else(|| entry.payload.get("text")),
            );
        }
    }
    out
}

fn row_badge_presentation(payload: &Value, uses_text: bool) -> BadgePresentation {
    if uses_text && payload.get("presentation").and_then(Value::as_str) == Some("glyph") {
        BadgePresentation::Glyph
    } else {
        BadgePresentation::Text
    }
}

/// Map a tone to a foreground style against the active theme. `None` renders
/// neutral. Reuses the theme's status colors rather than inventing fields.
pub fn tone_style(tone: Option<Tone>, theme: &Theme) -> Style {
    let color = tone_color(tone, theme);
    Style::default().fg(color)
}

fn tone_color(tone: Option<Tone>, theme: &Theme) -> Color {
    match tone {
        None | Some(Tone::Neutral) => theme.dimmed,
        Some(Tone::Info) => theme.accent,
        Some(Tone::Success) => theme.running,
        Some(Tone::Warn) => theme.waiting,
        Some(Tone::Danger) => theme.error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn snapshot(entries: serde_json::Value, notifications: serde_json::Value) -> UiSnapshot {
        serde_json::from_value(json!({
            "entries": entries,
            "notifications": notifications,
        }))
        .expect("snapshot deserializes")
    }

    #[test]
    fn session_row_statuses_selects_badges_and_columns_for_exact_session() {
        let snap = snapshot(
            json!([
                {"plugin_id":"gh","slot":"row-badge","id":"pr","session_id":"s1","payload":{"items":[{"text":"#42","icon":"git","tone":"success"},{"text":"✓","icon":"check","presentation":"glyph"},{"icon":"check","tooltip":"CI failed","presentation":"glyph","tone":"danger"},{"icon":"check"}]}},
                {"plugin_id":"gh","slot":"row-badge","id":"top","session_id":"s1","payload":{"text":"◐","presentation":"glyph"}},
                {"plugin_id":"gh","slot":"row-badge","id":"fallback","session_id":"s1","payload":{"tooltip":"fallback","presentation":"glyph"}},
                {"plugin_id":"linear","slot":"row-column","id":"issue","session_id":"s1","payload":{"text":"In Progress","tone":"info"}},
                {"plugin_id":"gh","slot":"row-badge","id":"pr","session_id":"s2","payload":{"text":"other"}},
                {"plugin_id":"gh","slot":"row-badge","id":"global","payload":{"text":"global"}}
            ]),
            json!([]),
        );
        let got: Vec<_> = session_row_statuses(&snap, "s1").collect();
        assert_eq!(
            got,
            vec![
                ("gh", "#42", Some(Tone::Success), BadgePresentation::Text),
                ("gh", "✓", None, BadgePresentation::Glyph),
                (
                    "gh",
                    "CI failed",
                    Some(Tone::Danger),
                    BadgePresentation::Text
                ),
                ("gh", "◐", None, BadgePresentation::Glyph),
                ("gh", "fallback", None, BadgePresentation::Text),
                (
                    "linear",
                    "In Progress",
                    Some(Tone::Info),
                    BadgePresentation::Text
                ),
            ]
        );
    }

    #[test]
    fn session_row_links_reads_badges_and_columns_for_exact_session() {
        let snap = snapshot(
            json!([
                {"plugin_id":"no-open","plugin_name":"No Open","links_openable":false,"slot":"row-badge","id":"denied","session_id":"s1","payload":{"text":"hidden","href":"https://example.test/pr/1"}},
                {"plugin_id":"gh","plugin_name":"GitHub","links_openable":true,"slot":"row-badge","id":"pr","session_id":"s1","payload":{"items":[
                    {"text":"\u{21c4}","href":"https://example.test/pr/1","tooltip":"PR #1"},
                    {"text":"\u{2713}","href":"https://example.test/pr/2"},
                    {"text":"bad","href":"javascript:alert(1)"}
                ]}},
                {"plugin_id":"linear","plugin_name":"Linear","links_openable":true,"slot":"row-column","id":"issue","session_id":"s1","payload":{"text":"In Progress","href":"https://example.test/issue/2","tooltip":"ENG-42"}},
                {"plugin_id":"gh","plugin_name":"GitHub","links_openable":true,"slot":"row-badge","id":"pr","session_id":"s2","payload":{"text":"other","href":"https://example.test/pr/9"}},
                {"plugin_id":"gh","plugin_name":"GitHub","links_openable":true,"slot":"row-badge","id":"global","payload":{"text":"global","href":"https://example.test/global"}}
            ]),
            json!([]),
        );
        let got: Vec<_> = session_row_links(&snap, "s1")
            .into_iter()
            .map(|link| (link.plugin_id, link.url, link.label, link.plugin_name))
            .collect();
        assert_eq!(
            got,
            vec![
                (
                    "gh".to_string(),
                    "https://example.test/pr/1".to_string(),
                    "PR #1".to_string(),
                    "GitHub".to_string()
                ),
                (
                    "gh".to_string(),
                    "https://example.test/pr/2".to_string(),
                    "\u{2713}".to_string(),
                    "GitHub".to_string()
                ),
                (
                    "linear".to_string(),
                    "https://example.test/issue/2".to_string(),
                    "ENG-42".to_string(),
                    "Linear".to_string()
                ),
            ]
        );
    }
}
