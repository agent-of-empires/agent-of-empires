//! Rows that open a program of no session: plugin pages with a terminal view, above every
//! session, and the home terminal, below them.

use ratatui::prelude::Style;

use super::*;
use crate::plugin::ui_state::{TerminalPage, TerminalPageState};
use crate::tui::session_feed::{NativeLease, NativePreparation, PreparedTerminal};
use crate::tui::styles::Theme;

/// Names a page across changes of its title and state.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(in crate::tui) struct PageKey {
    plugin_id: String,
    page_id: String,
}

impl PageKey {
    pub(super) fn of(page: &TerminalPage) -> Self {
        Self {
            plugin_id: page.plugin_id.clone(),
            page_id: page.id.clone(),
        }
    }

    fn is_home_terminal(&self) -> bool {
        self.plugin_id.is_empty()
    }

    /// Why live mode ended with the row's program.
    pub(super) fn ended(&self) -> &'static str {
        if self.is_home_terminal() {
            "The shell ended."
        } else {
            "The plugin's program ended or was restarted."
        }
    }
}

/// What to do with a page's view once it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PageIntent {
    Live,
    /// Live by a click, which must not start the view.
    Focus,
    Attach,
}

pub(super) struct PendingPluginPage {
    pub(super) key: PageKey,
    pub(super) title: String,
    pub(super) intent: PageIntent,
    /// What `preparation` asked for. An intent that differs waits for it to settle and asks again.
    pub(super) only_if_running: bool,
    pub(super) preparation: NativePreparation,
}

/// What the app does after a page's view was opened.
pub(in crate::tui) enum PageOpened {
    Redraw,
    Attach {
        tmux_name: String,
        /// The pane the Daemon opened. Missing only for a plugin's page.
        input_pane: Option<crate::session::LegacyToolObservation>,
        lease: NativeLease,
    },
}

/// What a row shows at its right end.
pub(super) fn row_note(state: TerminalPageState, count: u64, theme: &Theme) -> (String, Style) {
    match state {
        TerminalPageState::Ready => {
            let count = match count {
                0 => String::new(),
                1..=99 => count.to_string(),
                _ => "99+".to_string(),
            };
            (count, Style::default().fg(theme.waiting).bold())
        }
        TerminalPageState::Stopped => ("stopped".into(), Style::default().fg(theme.error)),
        TerminalPageState::NeedsApproval => {
            ("needs approval".into(), Style::default().fg(theme.dimmed))
        }
    }
}

impl HomeView {
    pub(super) fn plugin_page_rows(&self) -> Vec<Item> {
        let snapshot = &self.plugin_ui.snapshot;
        let pages = snapshot.terminal_pages.iter();
        let mut pages: Vec<&TerminalPage> = pages.filter(|p| !p.is_home_terminal()).collect();
        pages.sort_by_cached_key(|p| (p.title.to_lowercase(), p.plugin_id.clone()));
        pages
            .into_iter()
            .map(|page| Item::PluginPage {
                page: page.clone(),
                count: snapshot.page_count(page),
            })
            .collect()
    }

    /// `None` while the Daemon offers none.
    pub(super) fn home_terminal(&self) -> Option<&TerminalPage> {
        let mut pages = self.plugin_ui.snapshot.terminal_pages.iter();
        pages.find(|page| page.is_home_terminal())
    }

    pub(super) fn home_terminal_row(&self) -> Option<Item> {
        let listed = self.show_terminal_row || self.home_terminal_kept;
        let page = self.home_terminal().filter(|_| listed)?.clone();
        Some(Item::PluginPage { page, count: 0 })
    }

    /// Keep a selected row listed while the setting hides it, and drop it once the selection
    /// has left it.
    pub(super) fn sync_home_terminal_kept(&mut self) {
        let page = self.plugin_page_at_cursor();
        let kept = page.is_some_and(TerminalPage::is_home_terminal);
        let released = std::mem::replace(&mut self.home_terminal_kept, kept);
        if released && !kept && !self.show_terminal_row {
            self.rebuild_flat_items_keeping_cursor();
        }
    }

    pub(super) fn plugin_page_at_cursor(&self) -> Option<&TerminalPage> {
        match self.flat_items.get(self.cursor) {
            Some(Item::PluginPage { page, .. }) => Some(page),
            _ => None,
        }
    }

    /// The page that live mode types into.
    pub(super) fn live_page(&self) -> Option<&PageKey> {
        match &self.live_send.as_ref()?.target {
            live_send::LiveSendTarget::Page(key) => Some(key),
            _ => None,
        }
    }

    /// Whose output the preview shows: the selected session's ID or a name for the selected page.
    pub(super) fn preview_owner(&self) -> Option<String> {
        self.selected_session.clone().or_else(|| {
            let page = self.plugin_page_at_cursor()?;
            Some(format!("{}/{}", page.plugin_id, page.id))
        })
    }

    /// Open the plugin row under the cursor. False when the cursor is elsewhere.
    pub(super) fn activate_plugin_page(&mut self, intent: PageIntent) -> bool {
        let Some(page) = self.plugin_page_at_cursor().cloned() else {
            return false;
        };
        if page.state == TerminalPageState::NeedsApproval {
            self.open_plugin_manager_at_cursor();
        } else {
            self.open_plugin_view(&page, intent, false, None);
        }
        true
    }

    /// Select the home terminal's row, also one the setting hides, and open it.
    pub(super) fn open_home_terminal(&mut self) {
        self.home_terminal_kept = true;
        self.rebuild_flat_items();
        let row = self.flat_items.iter().position(
            |item| matches!(item, Item::PluginPage { page, .. } if page.is_home_terminal()),
        );
        if let Some(row) = row {
            self.cursor = row;
            self.update_selected();
            self.activate_plugin_page(PageIntent::Live);
        }
    }

    /// Open a page of a plugin where `link` points: in its terminal view, or in the browser when
    /// it has none.
    pub(super) fn open_page_link(&mut self, target: &crate::tui::dialogs::SearchPage, link: &str) {
        self.rebuild_flat_items();
        let row = self.flat_items.iter().position(|item| {
            matches!(item, Item::PluginPage { page, .. }
                if page.plugin_id == target.plugin_id && page.id == target.id)
        });
        let Some(row) = row else {
            let path = format!("/plugins/{}/{}", target.plugin_id, target.id);
            self.open_dashboard_path(&path, Some(link), &target.title);
            return;
        };
        self.cursor = row;
        self.update_selected();
        if let Some(page) = self.plugin_page_at_cursor().cloned() {
            self.open_plugin_view(&page, PageIntent::Live, false, Some(link.to_owned()));
        }
    }

    /// Ask the Daemon for the page's view; `take_plugin_page` goes on once it runs. With `link`,
    /// the plugin is told where in the page to go.
    pub(super) fn open_plugin_view(
        &mut self,
        page: &TerminalPage,
        intent: PageIntent,
        restart: bool,
        link: Option<String>,
    ) {
        let key = PageKey::of(page);
        if let Some(pending) = &mut self.pending_plugin_page {
            if pending.key == key && !restart && link.is_none() {
                pending.intent = intent;
                return;
            }
        }
        self.cancel_native_attachment();
        let size = match intent {
            PageIntent::Live | PageIntent::Focus => self.live_send_boot_size(),
            PageIntent::Attach => crate::terminal::get_size(),
        };
        let only_if_running = intent == PageIntent::Focus;
        let opening =
            self.session_feed
                .open_plugin_page(page.clone(), size, restart, only_if_running, link);
        match opening {
            Ok(preparation) => {
                self.pending_plugin_page = Some(PendingPluginPage {
                    key,
                    title: page.title.clone(),
                    intent,
                    only_if_running,
                    preparation,
                });
            }
            Err(error) => self.refuse_plugin_view(&page.title, &error.to_string()),
        }
    }

    fn refuse_plugin_view(&mut self, title: &str, error: &str) {
        let title = format!("Could not open {title}");
        // The refusal leads; the Daemon advice after it is a scroll away in a short window.
        let dialog = InfoDialog::sized_to_fit(&title, error)
            .with_scroll_mode(crate::tui::dialogs::ScrollMode::Top);
        self.info_dialog = Some(dialog);
    }

    /// Ask first when a running program could lose unsent text.
    pub(super) fn restart_plugin_view(&mut self) {
        let Some(page) = self.plugin_page_at_cursor().cloned() else {
            return;
        };
        if page.tmux_session.is_none() {
            // Not a restart: it may have started elsewhere since the last refresh.
            self.open_plugin_view(&page, PageIntent::Live, false, None);
            return;
        }
        self.confirm_dialog = Some(
            ConfirmDialog::new(
                &format!("Restart {}", page.title),
                "Its program ends and starts again. Text it has not sent yet can be lost.",
                "restart_plugin_view",
            )
            .buttons("Restart", "Cancel"),
        );
        self.pending_page_restart = Some(page);
    }

    /// Drop an opening the person has moved on from, so a late answer takes no keys.
    pub(super) fn drop_stale_plugin_page(&mut self) {
        let Some(pending) = &self.pending_plugin_page else {
            return;
        };
        let on_row = self.plugin_page_at_cursor().map(PageKey::of).as_ref() == Some(&pending.key);
        if !on_row || !pending.preparation.lease.is_valid() || self.has_non_live_send_overlay() {
            self.pending_plugin_page = None;
        }
    }

    /// Go on with a view the Daemon has opened. `None` while there is nothing new.
    pub(in crate::tui) fn take_plugin_page(&mut self) -> Option<PageOpened> {
        use tokio::sync::oneshot::error::TryRecvError;
        self.drop_stale_plugin_page();
        let pending = self.pending_plugin_page.as_mut()?;
        let opened = match pending.preparation.result.try_recv() {
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Closed) => Err("The request was interrupted".to_owned()),
            Ok(opened) => opened,
        };
        let pending = self.pending_plugin_page.take()?;
        self.settle_held_input(
            opened
                .as_ref()
                .ok()
                .and_then(|view| view.input_pane.clone()),
        );
        // A failed start is shown, also to a click that waited behind it.
        // So is a link the plugin didn't take: opening again would lose it.
        let refused = opened.as_ref().is_ok_and(|view| view.link_refused);
        let settled = pending.only_if_running || (opened.is_ok() && !refused);
        if settled && pending.only_if_running != (pending.intent == PageIntent::Focus) {
            let page = self.plugin_page_at_cursor()?.clone();
            let held = self.held_input.take();
            self.open_plugin_view(&page, pending.intent, false, None);
            self.held_input = held;
            return Some(PageOpened::Redraw);
        }
        let outdated = self.session_feed.version_mismatch().map(|m| m.advice());
        let PreparedTerminal {
            tmux_name,
            input_pane,
            link_refused,
            ..
        } = match opened {
            Ok(view) => view,
            Err(mut error) => {
                if let Some(hint) = &outdated {
                    error = format!("{error}\n\n{hint}");
                }
                self.refuse_plugin_view(&pending.title, &error);
                return Some(PageOpened::Redraw);
            }
        };
        let lease = pending.preparation.lease;
        let known = input_pane.is_some() || !pending.key.is_home_terminal();
        let attach = pending.intent == PageIntent::Attach && known;
        let running = attach || input_pane.is_some();
        self.note_view(&pending.key, running.then_some(&*tmux_name));
        if link_refused {
            self.info_dialog = Some(InfoDialog::sized_to_fit(
                "Result not confirmed",
                &format!(
                    "{0} is open, but its plugin didn't confirm the result. If {0} doesn't show it, choose it again.",
                    pending.title
                ),
            ));
            return Some(PageOpened::Redraw);
        }
        if attach {
            return Some(PageOpened::Attach {
                tmux_name,
                input_pane,
                lease,
            });
        }
        let Some(input_pane) = input_pane else {
            let ended = pending.key.ended();
            let ended = outdated.map_or(ended.to_owned(), |hint| format!("{ended}\n\n{hint}"));
            self.refuse_plugin_view(&pending.title, &ended);
            return Some(PageOpened::Redraw);
        };
        self.preview_scroll_offset = 0;
        let target = live_send::LiveSendTarget::Page(pending.key);
        let state = self.live_state(None, pending.title, &tmux_name, target);
        self.go_live(state, lease, None, input_pane);
        Some(PageOpened::Redraw)
    }

    /// Show at once which view runs, or that none does, without waiting for the next poll.
    fn note_view(&mut self, key: &PageKey, running: Option<&str>) {
        let rows = self.flat_items.iter_mut().filter_map(|item| match item {
            Item::PluginPage { page, .. } => Some(page),
            _ => None,
        });
        for page in (self.plugin_ui.snapshot.terminal_pages.iter_mut()).chain(rows) {
            if PageKey::of(page) == *key {
                page.tmux_session = running.map(str::to_owned);
            }
        }
    }

    /// What the preview says while the page's program doesn't run.
    pub(super) fn plugin_view_hint(&self, page: &TerminalPage) -> String {
        let key = bindings::label(bindings::ActionId::Activate, self.strict_hotkeys);
        let opening = self.pending_plugin_page.as_ref();
        match page.state {
            _ if opening.is_some_and(|pending| pending.key == PageKey::of(page)) => {
                "Starting\u{2026}".into()
            }
            TerminalPageState::NeedsApproval => {
                format!("The plugin needs approval. {key} opens its settings.")
            }
            _ if page.tmux_session.is_some() => send::NATIVE_UNAVAILABLE.into(),
            TerminalPageState::Stopped => format!("Stopped. {key} starts it again."),
            TerminalPageState::Ready => format!("Not running. {key} starts it."),
        }
    }

    pub(super) fn open_plugin_page_in_browser(&mut self) {
        let Some(page) = self.plugin_page_at_cursor().cloned() else {
            return;
        };
        let path = if page.is_home_terminal() {
            "/terminal".to_owned()
        } else {
            format!("/plugins/{}/{}", page.plugin_id, page.id)
        };
        self.open_dashboard_path(&path, None, &page.title);
    }

    fn open_dashboard_path(&mut self, path: &str, link: Option<&str>, title: &str) {
        // The dashboard's own link, so it keeps its token.
        let dashboard = self.web_dashboard_link();
        let Some(mut url) = dashboard.and_then(|url| reqwest::Url::parse(url).ok()) else {
            self.flash_status("The web dashboard isn't running");
            return;
        };
        url.set_path(path);
        if let Some(link) = link {
            url.query_pairs_mut().append_pair("link", link);
        }
        self.open_dashboard_url(url.as_str(), title);
    }

    pub(super) fn open_plugin_manager_at_cursor(&mut self) {
        let Some(id) = self.plugin_page_at_cursor().map(|p| p.plugin_id.clone()) else {
            return;
        };
        let mut dialog = crate::tui::dialogs::PluginManagerDialog::new();
        dialog.select_plugin(&id);
        self.plugin_manager_dialog = Some(dialog);
    }

    pub(super) fn open_plugin_settings_at_cursor(&mut self) {
        let Some(id) = self.plugin_page_at_cursor().map(|p| p.plugin_id.clone()) else {
            return;
        };
        self.open_settings();
        if let Some(settings) = &mut self.settings_view {
            settings.show_plugin(&id);
        }
    }
}
