//! The rows of plugin pages with a terminal view, above every session.

use ratatui::prelude::Style;

use super::*;
use crate::plugin::ui_state::{TerminalPage, TerminalPageState};
use crate::tui::styles::Theme;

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
        let mut pages: Vec<&TerminalPage> = snapshot.terminal_pages.iter().collect();
        pages.sort_by_cached_key(|p| (p.title.to_lowercase(), p.plugin_id.clone()));
        pages
            .into_iter()
            .map(|page| Item::PluginPage {
                page: page.clone(),
                count: snapshot.page_count(page),
            })
            .collect()
    }

    pub(super) fn plugin_page_at_cursor(&self) -> Option<&TerminalPage> {
        match self.flat_items.get(self.cursor) {
            Some(Item::PluginPage { page, .. }) => Some(page),
            _ => None,
        }
    }

    /// Enter or a double click on a plugin row. False when the cursor is elsewhere.
    pub(super) fn activate_plugin_page(&mut self) -> bool {
        match self.plugin_page_at_cursor().map(|page| page.state) {
            None => return false,
            Some(TerminalPageState::NeedsApproval) => self.open_plugin_manager_at_cursor(),
            Some(_) => self.open_plugin_page_in_browser(),
        }
        true
    }

    pub(super) fn open_plugin_page_in_browser(&mut self) {
        let Some(page) = self.plugin_page_at_cursor().cloned() else {
            return;
        };
        // The dashboard's own link, so it keeps its token.
        let dashboard = self.web_dashboard_link();
        let Some(mut url) = dashboard.and_then(|url| reqwest::Url::parse(url).ok()) else {
            self.flash_status("The web dashboard isn't running");
            return;
        };
        url.set_path(&format!("/plugins/{}/{}", page.plugin_id, page.id));
        self.open_dashboard_url(url.as_str(), &page.title);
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
