//! What needs the user on this computer, as one number: what waits on the plugin pages, and the
//! Sessions that need them. The phone app shows it on its icon, added up over its computers.
//!
//! Counted here alone and with one time, so a message and the dashboard's page never tell the
//! phone two different things.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aoe_plugin_api::UiSlot;
use serde::Serialize;
use serde_json::Value;

use super::AppState;
use crate::daemon::SessionResponse;
use crate::plugin::ui_state::{Tone, UiSnapshot};
use crate::plugin::view::PluginPageView;

/// How long a page without a state keeps the number unknown. After a start its worker still has
/// to report; one that never does then counts as nothing.
const REPORT_WITHIN: Duration = Duration::from_secs(60);

/// The largest number the app takes.
const MAX: u64 = 9_999;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct NeedsYou {
    pub count: u64,
    /// When `count` changed last, by this computer's clock, in milliseconds. The phone keeps the
    /// newest.
    pub at: i64,
}

#[derive(Default)]
pub struct Tracker {
    last: Option<NeedsYou>,
    /// The pages without a state, and since when.
    unreported: HashMap<(String, String), Instant>,
}

impl Tracker {
    /// `None` while it is not known. Hold the lock from before `pages` and `ui` were read, so that a later
    /// reading is never overtaken by an earlier one.
    pub async fn read(
        &mut self,
        state: &Arc<AppState>,
        pages: &[PluginPageView],
        ui: &UiSnapshot,
    ) -> Option<NeedsYou> {
        if !self.all_reported(pages, ui, Instant::now()) {
            return None;
        }
        let snapshot = state.runtime.snapshot(state).await.ok()?;
        let sessions = &snapshot.value.contents.sessions;
        let count = count(sessions, pages, ui, crate::session::unread_enabled());
        Some(self.note(count, crate::time::Timestamp::now().as_millis()))
    }

    fn all_reported(&mut self, pages: &[PluginPageView], ui: &UiSnapshot, now: Instant) -> bool {
        let missing: HashSet<_> = pages
            .iter()
            .filter(|p| !p.hidden && ui.page_state(&p.plugin_id, &p.id).is_none())
            .map(|p| (p.plugin_id.clone(), p.id.clone()))
            .collect();
        self.unreported.retain(|page, _| missing.contains(page));
        for page in missing {
            self.unreported.entry(page).or_insert(now);
        }
        let waited = |since: &Instant| now.duration_since(*since) >= REPORT_WITHIN;
        self.unreported.values().all(waited)
    }

    fn note(&mut self, count: u64, now_ms: i64) -> NeedsYou {
        match self.last {
            Some(last) if last.count == count => last,
            // Newer than the one before, even if the clock went back.
            last => {
                let at = last.map_or(now_ms, |last| now_ms.max(last.at + 1));
                *self.last.insert(NeedsYou { count, at })
            }
        }
    }
}

/// The number now.
pub async fn current(state: &Arc<AppState>) -> Option<NeedsYou> {
    // It shows no plugins.
    if state.cityhall_mode {
        return None;
    }
    let mut tracker = state.needs_you.lock().await;
    let registry = crate::plugin::registry();
    let config = super::api::plugins::page_config(&registry).await;
    let pages: Vec<_> = registry
        .active()
        .flat_map(|p| p.pages(&config, &registry))
        .collect();
    let host = state.plugin_host.as_ref();
    let ui = host.map(|h| h.ui_snapshot()).unwrap_or_default();
    tracker.read(state, &pages, &ui).await
}

/// Each listed page's own count, and the Sessions that need the user as in the dashboard's
/// sidebar (`sessionNeedsYou` in `web/src/lib/sidebarSort.ts`). A page names the Sessions it
/// speaks for in `aoe.sessions`, also with a count of 0.
fn count(
    sessions: &[SessionResponse],
    pages: &[PluginPageView],
    ui: &UiSnapshot,
    unread: bool,
) -> u64 {
    let mut covered: HashSet<&str> = HashSet::new();
    let mut total = 0u64;
    for page in pages.iter().filter(|p| !p.hidden) {
        let Some(state) = ui.page_state(&page.plugin_id, &page.id) else {
            continue;
        };
        let aoe = &state["aoe"];
        let Some(own) = aoe["count"].as_u64() else {
            continue;
        };
        let named = aoe["sessions"].as_array().into_iter().flatten();
        covered.extend(named.filter_map(Value::as_str));
        total = total.saturating_add(own);
    }
    let attention: HashSet<&str> = ui
        .entries
        .iter()
        .filter(|e| e.slot == UiSlot::RowColumn && warns(&e.payload))
        .filter_map(|e| e.session_id.as_deref())
        .collect();
    let needs_you = |s: &&SessionResponse| {
        let set_aside = s.hidden
            || s.archived_at.is_some()
            || s.ignored_at.is_some()
            || s.snoozed_until.is_some()
            || s.trashed_at.is_some();
        !set_aside
            && !covered.contains(s.id.as_str())
            && (matches!(s.status.as_str(), "Waiting" | "Error")
                || s.urgent
                || attention.contains(s.id.as_str())
                || (unread && s.unread))
    };
    let sessions = sessions.iter().filter(needs_you).count() as u64;
    total.saturating_add(sessions).min(MAX)
}

fn warns(payload: &Value) -> bool {
    let tone = serde_json::from_value(payload["tone"].clone());
    matches!(tone, Ok(Tone::Warn | Tone::Danger))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin::ui_state::UiEntry;
    use crate::session::{Instance, Status};
    use serde_json::json;

    fn page(id: &str, hidden: bool) -> PluginPageView {
        PluginPageView {
            plugin_id: "acme".into(),
            id: id.into(),
            title: String::new(),
            icon: None,
            url: String::new(),
            capabilities: Vec::new(),
            deep_link: false,
            search: false,
            search_worker: None,
            placement: "sidebar",
            split_view: false,
            web_images: false,
            hidden,
            revision: None,
        }
    }

    fn entry(slot: UiSlot, id: &str, session: Option<&str>, payload: Value) -> UiEntry {
        UiEntry {
            plugin_id: "acme".into(),
            plugin_name: None,
            links_openable: false,
            slot,
            id: id.into(),
            session_id: session.map(Into::into),
            payload,
        }
    }

    #[test]
    fn pages_and_the_sessions_they_do_not_cover_count_once() {
        let session = |id: &str, status, change: fn(&mut SessionResponse)| {
            let mut inst = Instance::new(id, "/tmp");
            inst.status = status;
            let mut row = super::super::api::sessions::session_response_from_instance(&inst);
            row.id = id.into();
            change(&mut row);
            row
        };
        let sessions = [
            session("covered", Status::Waiting, |_| {}),
            session("waits", Status::Waiting, |_| {}),
            session("settled", Status::Waiting, |_| {}),
            session("warned", Status::Running, |_| {}),
            session("read", Status::Idle, |_| {}),
            session("unread", Status::Idle, |s| s.unread = true),
            session("hidden", Status::Error, |s| s.hidden = true),
        ];
        let state = |count, named| json!({"aoe": {"count": count, "sessions": named}});
        let ui = UiSnapshot {
            entries: vec![
                entry(
                    UiSlot::Page,
                    "calm",
                    None,
                    state(0, json!(["settled", "x"])),
                ),
                entry(UiSlot::Page, "desk", None, state(3, json!(["covered"]))),
                entry(
                    UiSlot::Page,
                    "board",
                    None,
                    state(2, json!(["covered", "x"])),
                ),
                entry(UiSlot::Page, "off", None, state(50, json!(["waits"]))),
                entry(
                    UiSlot::RowColumn,
                    "ci",
                    Some("warned"),
                    json!({"tone": "warn"}),
                ),
            ],
            ..Default::default()
        };
        let pages = [
            page("calm", false),
            page("desk", false),
            page("board", false),
            page("off", true),
        ];
        // The pages' three and two, and "waits" and "warned".
        assert_eq!(count(&sessions, &pages, &ui, false), 7);
        assert_eq!(count(&sessions, &pages, &ui, true), 8);
    }

    #[test]
    fn the_number_is_unknown_until_the_pages_have_reported() {
        let mut tracker = Tracker::default();
        let pages = [page("desk", false), page("off", true)];
        let nothing = UiSnapshot::default();
        let reported = UiSnapshot {
            entries: vec![entry(UiSlot::Page, "desk", None, json!({}))],
            ..Default::default()
        };
        let start = Instant::now();
        assert!(!tracker.all_reported(&pages, &nothing, start));
        assert!(tracker.all_reported(&pages, &reported, start));
        // Its worker starts again.
        let later = start + REPORT_WITHIN;
        assert!(!tracker.all_reported(&pages, &nothing, later));
        assert!(tracker.all_reported(&pages, &nothing, later + REPORT_WITHIN));

        let first = tracker.note(2, 1_000);
        assert_eq!(tracker.note(2, 5_000), first);
        assert_eq!(
            tracker.note(1, 900),
            NeedsYou {
                count: 1,
                at: 1_001
            }
        );
    }
}
