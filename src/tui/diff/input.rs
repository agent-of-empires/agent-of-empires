//! Input handling for the diff view

use std::path::PathBuf;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::DiffView;
use crate::tui::dialogs::DialogResult;

pub enum DiffAction {
    Continue,
    Close,
    EditFile(PathBuf),
}

impl DiffView {
    pub fn handle_key(&mut self, key: KeyEvent) -> DiffAction {
        // Handle warning dialog first (modal)
        if let Some(ref mut dialog) = self.warning_dialog {
            match dialog.handle_key(key) {
                DialogResult::Cancel | DialogResult::Submit(_) => {
                    self.warning_dialog = None;
                }
                DialogResult::Continue => {}
            }
            return DiffAction::Continue;
        }

        self.success_message = None;
        self.pending_path_copy = None;

        // Handle help overlay
        if self.show_help {
            match key.code {
                KeyCode::Esc | KeyCode::Char('?') => {
                    self.show_help = false;
                }
                _ => {}
            }
            return DiffAction::Continue;
        }

        // Handle branch selection dialog
        if self.branch_select.is_some() {
            return self.handle_branch_select_key(key);
        }

        // Normal diff view mode
        self.handle_normal_key(key)
    }

    /// Whether the warning dialog or help overlay covers the diff. It then
    /// owns every click, hover and wheel event on the screen.
    pub fn has_modal(&self) -> bool {
        self.warning_dialog.is_some() || self.show_help || self.branch_select.is_some()
    }

    /// An open modal takes every click; otherwise a file-list row selects.
    pub fn handle_click(&mut self, col: u16, row: u16) {
        if let Some(dialog) = &self.warning_dialog {
            if dialog.handle_click(col, row).is_some() {
                self.warning_dialog = None;
            }
            return;
        }
        if self.show_help {
            self.show_help = false;
            return;
        }
        let pos = ratatui::layout::Position::from((col, row));
        if let Some(state) = &mut self.branch_select {
            use crate::tui::dialogs::hit;
            let mouse = &self.branch_mouse;
            // A row applies its branch like Enter; the scroll indicators step
            // like the arrows; a click outside closes like Esc.
            let indicators = [
                (KeyCode::Up, mouse.more_above),
                (KeyCode::Down, mouse.more_below),
            ];
            let key = if !mouse.dialog.contains(pos) {
                KeyCode::Esc
            } else if let Some(idx) = hit(&mouse.rows, col, row) {
                state.selected = idx;
                KeyCode::Enter
            } else if let Some(key) = hit(&indicators, col, row) {
                key
            } else {
                return;
            };
            self.handle_branch_select_key(KeyEvent::from(key));
            return;
        }
        if self.file_list_inner.contains(pos) {
            let row_in_list = (row - self.file_list_inner.y) as usize;
            let file_index = self.file_list_scroll_offset + row_in_list;
            if file_index < self.files.len() && self.selected_file != file_index {
                self.selected_file = file_index;
                self.scroll_offset = 0;
            }
        }
    }

    /// Hover never moves the file-list selection, which j/k advance from.
    pub fn handle_hover(&mut self, col: u16, row: u16) -> bool {
        if self.branch_select.is_some() {
            let rects = self.branch_mouse.rects();
            return self.branch_mouse.hover.update(col, row, &rects);
        }
        self.warning_dialog
            .as_mut()
            .is_some_and(|dialog| dialog.handle_hover(col, row))
    }

    fn handle_normal_key(&mut self, key: KeyEvent) -> DiffAction {
        match (key.code, key.modifiers) {
            // Close view
            (KeyCode::Esc, _) | (KeyCode::Char('q'), _) => DiffAction::Close,

            // File navigation (j/k always navigate between files)
            (KeyCode::Up, _) | (KeyCode::Char('k'), _) => {
                self.prev_file();
                DiffAction::Continue
            }
            (KeyCode::Down, _) | (KeyCode::Char('j'), _) => {
                self.next_file();
                DiffAction::Continue
            }

            // Diff scrolling
            (KeyCode::PageUp, _) => {
                self.page_up();
                DiffAction::Continue
            }
            (KeyCode::PageDown, _) => {
                self.page_down();
                DiffAction::Continue
            }
            (KeyCode::Char('u'), KeyModifiers::CONTROL) => {
                self.half_page_up();
                DiffAction::Continue
            }
            (KeyCode::Char('d'), KeyModifiers::CONTROL) => {
                self.half_page_down();
                DiffAction::Continue
            }
            (KeyCode::Home, _) | (KeyCode::Char('g'), _) => {
                self.scroll_offset = 0;
                DiffAction::Continue
            }
            (KeyCode::End, _) | (KeyCode::Char('G'), _) => {
                self.scroll_down(u16::MAX);
                DiffAction::Continue
            }

            // Open external editor
            (KeyCode::Char('e'), _) | (KeyCode::Enter, _) => {
                if let Some(file) = self.selected_file() {
                    let full_path = self.repo_path.join(&file.path);
                    return DiffAction::EditFile(full_path);
                }
                DiffAction::Continue
            }

            // Branch selection
            (KeyCode::Char('b'), _) => {
                self.open_branch_select();
                DiffAction::Continue
            }

            // Refresh
            (KeyCode::Char('r'), _) => {
                self.refresh_files();
                DiffAction::Continue
            }

            // Copy the selected file's repo-relative path to the clipboard
            (KeyCode::Char('y'), _) => {
                self.copy_selected_path();
                DiffAction::Continue
            }

            // Toggle side-by-side (split) layout
            (KeyCode::Char('s'), _) => {
                self.split_view = !self.split_view;
                self.persist_split_view();
                DiffAction::Continue
            }

            // Toggle Markdown between rendered prose and its raw diff.
            (KeyCode::Char('m'), _) => {
                self.toggle_markdown_rendering();
                DiffAction::Continue
            }

            // Resize file list panel
            (KeyCode::Char('h'), _) | (KeyCode::Left, _) => {
                self.shrink_file_list();
                DiffAction::Continue
            }
            (KeyCode::Char('l'), _) | (KeyCode::Right, _) => {
                self.grow_file_list();
                DiffAction::Continue
            }

            // Help
            (KeyCode::Char('?'), _) => {
                self.show_help = true;
                DiffAction::Continue
            }

            _ => DiffAction::Continue,
        }
    }

    fn handle_branch_select_key(&mut self, key: KeyEvent) -> DiffAction {
        let Some(state) = &mut self.branch_select else {
            return DiffAction::Continue;
        };

        match key.code {
            KeyCode::Esc => {
                self.branch_select = None;
            }
            KeyCode::Enter => {
                let branch = state.branches.get(state.selected).cloned();
                if let Some(branch) = branch {
                    self.select_branch(branch);
                }
            }
            KeyCode::Up | KeyCode::Char('k') if state.selected > 0 => {
                state.selected -= 1;
            }
            KeyCode::Down | KeyCode::Char('j')
                if state.selected < state.branches.len().saturating_sub(1) =>
            {
                state.selected += 1;
            }
            _ => {}
        }
        DiffAction::Continue
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_file;
    use super::*;
    use crossterm::event::KeyModifiers;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn make_diff_view_no_warning() -> DiffView {
        DiffView::test_default()
    }

    fn cache_file_contents(view: &mut DiffView, path: &str, is_binary: bool) {
        view.file_contents_cache.insert(
            std::path::PathBuf::from(path),
            crate::git::diff::FileContents {
                path: std::path::PathBuf::from(path),
                old_path: None,
                status: crate::git::diff::FileStatus::Modified,
                old_content: String::new(),
                new_content: "# Preview".to_string(),
                patch: String::new(),
                is_binary,
            },
        );
    }

    #[test]
    fn m_key_toggles_only_text_markdown_and_resets_scroll() {
        // (path, binary, rendered after one press, scroll after)
        for (path, is_binary, rendered, scroll) in [
            ("README.md", false, false, 0),
            ("src/main.rs", false, true, 7),
            ("README.md", true, true, 7),
        ] {
            let mut view = make_diff_view_no_warning();
            view.files = vec![test_file(path)];
            cache_file_contents(&mut view, path, is_binary);
            view.scroll_offset = 7;
            assert!(matches!(
                view.handle_key(key(KeyCode::Char('m'))),
                DiffAction::Continue
            ));
            assert_eq!(
                view.markdown_rendered, rendered,
                "{path} binary={is_binary}"
            );
            assert_eq!(view.scroll_offset, scroll, "{path} binary={is_binary}");
            view.handle_key(key(KeyCode::Char('m')));
            assert!(view.markdown_rendered, "{path} toggles back");
        }
    }

    #[test]
    fn y_key_reports_clipboard_admission_failure_without_claiming_copy() {
        if !crate::process::test_support::isolated_test_process(
            "tui::diff::input::tests::y_key_reports_clipboard_admission_failure_without_claiming_copy",
            std::time::Duration::from_secs(5),
        ) {
            return;
        }
        let empty_bin = tempfile::tempdir().unwrap();
        let _env = crate::session::test_support::EnvGuard::set(&[("PATH", empty_bin.path())]);
        // No application executor owns clipboard output in this isolated consumer.
        let mut view = make_diff_view_no_warning();
        view.files = vec![test_file("src/app/foo.rs")];
        view.selected_file = 0;
        let action = view.handle_key(key(KeyCode::Char('y')));
        assert!(matches!(action, DiffAction::Continue));
        assert_eq!(
            view.success_message.as_deref(),
            Some("src/app/foo.rs: Copy failed: clipboard executor unavailable")
        );
    }

    #[test]
    fn newer_clipboard_result_cancels_superseded_path_copy_status() {
        let mut view = make_diff_view_no_warning();
        view.success_message = Some("src/old.rs: Copy queued".into());
        view.pending_path_copy = Some((7, "src/old.rs".into()));
        assert!(view.cancel_superseded_path_copy(8));
        assert!(view.pending_path_copy.is_none());
        assert_eq!(
            view.success_message.as_deref(),
            Some("src/old.rs: Copy superseded by a newer request")
        );
    }

    #[test]
    fn superseded_path_copy_is_cleared_without_new_feedback() {
        let mut view = make_diff_view_no_warning();
        view.success_message = Some("src/old.rs: Copy queued".into());
        view.pending_path_copy = Some((7, "src/old.rs".into()));
        assert!(view.reconcile_superseded_path_copy());
        assert!(view.pending_path_copy.is_none());
        assert_eq!(
            view.success_message.as_deref(),
            Some("src/old.rs: Copy superseded by a newer request")
        );
    }

    #[test]
    fn unrelated_clipboard_result_does_not_replace_diff_copy_status() {
        let mut view = make_diff_view_no_warning();
        view.success_message = Some("src/old.rs: Copy queued".into());
        view.pending_path_copy = Some((7, "src/old.rs".into()));

        assert!(!view.finish_path_copy(8, "Copied another value"));
        assert_eq!(
            view.success_message.as_deref(),
            Some("src/old.rs: Copy queued")
        );
        assert!(view.finish_path_copy(7, "Copy failed"));
        assert_eq!(
            view.success_message.as_deref(),
            Some("src/old.rs: Copy failed")
        );
        assert!(!view.finish_path_copy(7, "Copied"));
    }

    #[test]
    fn file_list_scroll_tracks_the_selected_file() {
        let mut view = make_diff_view_no_warning();
        view.files = (0..20)
            .map(|i| test_file(&format!("src/file_{i}.rs")))
            .collect();

        view.selected_file = 0;
        view.ensure_selected_file_visible_in_list(5);
        assert_eq!(view.file_list_scroll_offset, 0);

        view.selected_file = 5;
        view.ensure_selected_file_visible_in_list(5);
        assert_eq!(view.file_list_scroll_offset, 1);

        view.selected_file = 19;
        view.ensure_selected_file_visible_in_list(5);
        assert_eq!(view.file_list_scroll_offset, 15);

        view.selected_file = 14;
        view.ensure_selected_file_visible_in_list(5);
        assert_eq!(view.file_list_scroll_offset, 14);
    }
}
