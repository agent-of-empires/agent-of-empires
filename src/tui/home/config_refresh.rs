//! Reloading config into the view, whether the user asked or the watcher
//! fired.

use super::*;

impl HomeView {
    /// The profile whose config the view should resolve. The active profile
    /// when one is selected, otherwise (all-profiles mode) the user's default
    /// profile. Never an empty string and never a hard-coded name.
    pub(in crate::tui) fn config_profile(&self) -> String {
        self.active_profile
            .clone()
            .unwrap_or_else(crate::session::config::resolve_default_profile)
    }

    /// Resolve `live_send_on_view_switch` for an existing session row:
    /// whether switching into Terminal or Tool view should auto-start
    /// live-send instead of waiting for a separate Enter/Tab/click. See
    /// `resolve_session_config_for` for resolution rules.
    pub(in crate::tui) fn live_send_on_view_switch(&self, session_id: &str) -> bool {
        self.resolve_session_config_for(session_id)
            .is_some_and(|s| s.live_send_on_view_switch)
    }

    /// True when Enter on the *currently selected session row* would
    /// enter live-send mode (and Tab would swap to a tmux attach).
    /// Returns `None` when the cursor is not on a session row (group or
    /// nothing selected) so the help overlay can fall back to a stable
    /// default rather than mislabel keys that don't apply. Honors per-
    /// profile overrides via `default_attach_mode(id)`.
    pub(in crate::tui) fn help_live_on_enter(&self) -> Option<bool> {
        let id = self.selected_session.as_deref()?;
        let mode = self.default_attach_mode(id)?;
        Some(matches!(mode, crate::session::AttachMode::LiveSend))
    }

    /// Refresh config-derived state for the active profile (Interactive
    /// path). Uses the lenient `resolve_config_or_warn` so transient
    /// parse errors fall back to defaults; user-initiated callers
    /// tolerate that because the next save will fix it. The watcher
    /// path uses `try_refresh_from_config_watcher` instead, which
    /// preserves previous in-memory state on parse failure rather than
    /// silently applying defaults.
    pub(in crate::tui) fn refresh_from_config(&mut self, origin: ConfigRefreshOrigin) {
        let profile = self.config_profile();
        let config = resolve_config_or_warn(&profile);
        self.apply_config_to_state(config, origin);
    }

    /// Watcher-path counterpart of `refresh_from_config`. Returns Err on
    /// TOML parse failure for the active profile so the tick loop can
    /// preserve the previous in-memory active config rather than silently
    /// flipping safety-affecting settings (e.g. `confirm_before_quit`)
    /// to defaults. The Err is consumed by `handle_tick_reload_config` in
    /// `App::run` and surfaced in the aggregated reload-failure dialog.
    ///
    /// Error attribution: `resolve_config` loads the global
    /// `<app_dir>/config.toml` first then merges per-profile overrides,
    /// so a Reload Failed dialog body rendered from this path can name
    /// a global parse error even when the watcher fired for a
    /// per-profile edit. `toml::de::Error` renders line and column
    /// without the source file path.
    pub(in crate::tui) fn try_refresh_from_config_watcher(&mut self) -> anyhow::Result<()> {
        let new_count = self
            .watcher_config_refresh_count
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;
        self.maybe_export_watcher_refresh_count(new_count);
        let profile = self.config_profile();
        let config = crate::session::resolve_config(&profile)?;
        // The Daemon owns plugin policy: link authority is marked beside
        // `plugin_name` in UI state, not re-derived here by swapping the
        // TUI's registry (which also reinstalls pane detection rules).
        self.apply_config_to_state(config, ConfigRefreshOrigin::Watcher);
        Ok(())
    }

    /// Re-read only `session.preview_link_prefixes`; true when it changed. A read
    /// failure is left to the full reload, which reports it.
    pub(in crate::tui) fn refresh_link_policy(&mut self) -> bool {
        let Ok(config) = crate::session::resolve_config(&self.config_profile()) else {
            return false;
        };
        let changed = self.preview_link_prefixes != config.session.preview_link_prefixes;
        self.set_link_prefixes(&config.session.preview_link_prefixes);
        changed
    }

    fn set_link_prefixes(&mut self, prefixes: &[String]) {
        crate::session::set_preview_link_prefixes(prefixes);
        self.preview_link_prefixes = prefixes.to_vec();
    }

    /// Apply a snapshot, reporting interactive warnings without interrupting watcher reloads.
    fn apply_config_to_state(
        &mut self,
        config: crate::session::Config,
        origin: ConfigRefreshOrigin,
    ) {
        self.default_terminal_mode = match config.sandbox.default_terminal_mode {
            DefaultTerminalMode::Host => TerminalMode::Host,
            DefaultTerminalMode::Container => TerminalMode::Container,
        };
        self.strict_hotkeys = config.session.strict_hotkeys;
        self.sandbox_by_default = config.sandbox.enabled_by_default;
        self.confirm_before_quit = config.session.confirm_before_quit;
        self.host_tab_title = config.session.host_tab_title;
        self.row_tag_mode = config.session.row_tag;
        self.show_activity_age = config.session.show_activity_age;
        self.show_structured_badge = config.session.show_structured_badge;
        let hide_snoozed_changed =
            self.hide_snoozed_with_stopped != config.session.hide_snoozed_with_stopped;
        self.hide_snoozed_with_stopped = config.session.hide_snoozed_with_stopped;
        self.set_sidebar_position(config.session.sidebar_position);
        self.narrow_layout = config.session.narrow_layout;
        self.narrow_breakpoint = config.session.narrow_breakpoint;
        self.split_terminal_height_percent = config.session.split_terminal_height_percent;
        self.split_terminal_min_width = config.session.split_terminal_min_width;
        self.split_terminal_min_height = config.session.split_terminal_min_height;
        self.show_diagnostics = config.session.show_diagnostics_pane;
        self.show_shortcut_bar = config.session.show_shortcut_bar;
        self.set_link_prefixes(&config.session.preview_link_prefixes);
        self.agent_clipboard_forward =
            config.tmux.clipboard != crate::session::config::TmuxSettingMode::Disabled;
        self.vt_live_enabled = config.tmux.vt_live;
        if let Some(worker) = self.preview_capture_worker.as_ref() {
            worker.set_vt_enabled(self.preview_vt_enabled(self.preview_capture_target.as_deref()));
            worker.set_clipboard_capture_enabled(self.agent_clipboard_forward);
        }
        self.profile_default_attach_mode = config.session.default_attach_mode;
        self.idle_decay_window =
            crate::tui::styles::idle_decay_window(config.theme.idle_decay_minutes);
        crate::session::set_unread_enabled(config.session.unread_indicator);
        self.tips_unseen = self.tips_unseen_count(&config);
        self.queue_shortcut_bar_tip(&config);
        let keybind_warnings = install_keybinds(&config);
        self.live_send_chords = live_send::LiveSendChords::from_config(&config);
        self.tool_configs = config.tools;
        self.tool_hotkey_cache = input::build_tool_hotkey_cache(&self.tool_configs);
        if matches!(origin, ConfigRefreshOrigin::Interactive) {
            self.show_key_config_errors(keybind_warnings);
        }
        // Interactive saves already dispatch `Action::SetTheme`; the theme is global-only.
        if matches!(origin, ConfigRefreshOrigin::Watcher) {
            self.pending_watcher_theme = Some(crate::session::config::resolve_theme_name());
        }
        if hide_snoozed_changed && self.hide_stopped_in_groups {
            self.rebuild_flat_items_keeping_cursor();
            self.update_selected();
        }
    }

    /// Report tool hotkey and `[keybinds]` warnings unless another dialog is up.
    pub(super) fn show_key_config_errors(&mut self, keybind_warnings: Vec<String>) {
        let mut warnings = input::validate_tool_hotkeys(&self.tool_configs);
        warnings.extend(keybind_warnings);
        if !warnings.is_empty() && self.info_dialog.is_none() {
            self.info_dialog = Some(InfoDialog::new("Key config errors", &warnings.join("\n")));
        }
    }

    /// Drain the theme name stashed by `apply_config_to_state` on the
    /// Watcher path. The tick loop in `App::run` calls this after
    /// `try_refresh_from_config_watcher` and dispatches the result to
    /// `App::set_theme`. Returns `None` outside the watcher path or
    /// after a previous take in the same tick.
    pub(in crate::tui) fn take_pending_watcher_theme(&mut self) -> Option<String> {
        self.pending_watcher_theme.take()
    }

    /// Export the watcher-config-refresh counter to a hidden file in
    /// the app dir when `AOE_E2E_DEBUG=1` is set on the TUI process.
    /// The file (`<app_dir>/.aoe_e2e_refresh_count`) is polled by the
    /// e2e harness as a deterministic completion signal for the
    /// watcher path. Production builds and non-e2e test runs never
    /// set the env var, so the file is never written. Write failures
    /// fall through to a `tracing::trace!`; the file is debug-only,
    /// so a missing write surfaces as a harness poll timeout rather
    /// than a hard error on the TUI side.
    fn maybe_export_watcher_refresh_count(&self, count: u64) {
        if std::env::var("AOE_E2E_DEBUG").as_deref() != Ok("1") {
            return;
        }
        let app_dir = match crate::session::get_app_dir() {
            Ok(p) => p,
            Err(e) => {
                tracing::trace!(
                    target: "tui.e2e_debug",
                    error = %e,
                    "AOE_E2E_DEBUG export skipped; app dir resolution failed"
                );
                return;
            }
        };
        let path = app_dir.join(".aoe_e2e_refresh_count");
        if let Err(e) = std::fs::write(&path, count.to_string()) {
            tracing::trace!(
                target: "tui.e2e_debug",
                error = %e,
                path = %path.display(),
                "AOE_E2E_DEBUG export failed"
            );
        }
    }
}

/// Make the config's `[keybinds]` the active keymap, logging and returning its warnings.
/// The only logging point: building the keymap is pure, since the settings page rebuilds
/// it on every search keystroke.
pub(super) fn install_keybinds(config: &crate::session::Config) -> Vec<String> {
    let (keymap, warnings) = super::keybinds::from_config(config);
    super::keybinds::install(keymap);
    for w in &warnings {
        tracing::warn!(
            target: "tui.input",
            action = %w.name,
            reason = %w.reason,
            "ignoring [keybinds] entry"
        );
    }
    warnings.iter().map(ToString::to_string).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::config::{profile_config::save_profile_config, SidebarPosition};
    use serial_test::serial;

    /// Invalid profile files must not replace a valid global sidebar preference.
    #[test]
    #[serial]
    fn sidebar_position_ignores_profile_overrides_on_startup_and_reload() {
        let temp = tempfile::TempDir::new().unwrap();
        let _guard = crate::session::test_support::isolate_app_dir_at(temp.path());
        let save_positions = |global_position, profile_position| {
            update_config(|config| config.session.sidebar_position = global_position).unwrap();
            let profile = serde_json::from_value(serde_json::json!({
                "session": { "sidebar_position": profile_position }
            }))
            .unwrap();
            save_profile_config("test", &profile).unwrap();
        };
        save_positions(SidebarPosition::Right, SidebarPosition::Left);
        let mut view = HomeView::new_for_test(
            Some("test".to_string()),
            AvailableTools::with_tools(&["claude"]),
            crate::file_watch::FileWatchService::noop(),
        )
        .unwrap();
        assert_eq!(view.sidebar_position, SidebarPosition::Right);

        save_positions(SidebarPosition::Left, SidebarPosition::Right);
        view.refresh_from_config(ConfigRefreshOrigin::Interactive);
        assert_eq!(view.sidebar_position, SidebarPosition::Left);

        save_positions(SidebarPosition::Right, SidebarPosition::Left);
        view.try_refresh_from_config_watcher().unwrap();
        assert_eq!(view.sidebar_position, SidebarPosition::Right);

        let profile_path = crate::session::get_profile_dir_path("test")
            .unwrap()
            .join("config.toml");
        std::fs::write(&profile_path, "[session\n").unwrap();
        view.refresh_from_config(ConfigRefreshOrigin::Interactive);
        assert_eq!(view.sidebar_position, SidebarPosition::Right);
        let reopened = HomeView::new(
            Some("test".to_string()),
            AvailableTools::with_tools(&["claude"]),
            crate::file_watch::FileWatchService::noop(),
        )
        .unwrap();
        assert_eq!(reopened.sidebar_position, SidebarPosition::Right);

        save_positions(SidebarPosition::Right, SidebarPosition::Left);
        std::fs::write(crate::session::config::config_path().unwrap(), "[session\n").unwrap();
        assert!(view.try_refresh_from_config_watcher().is_err());
        assert_eq!(view.sidebar_position, SidebarPosition::Right);
    }

    /// Live mode reads the exit and leader applied with the keymap, so an external edit
    /// reaches a later live-send entry or target switch only once a reload applies both.
    #[test]
    #[serial]
    fn live_send_chords_change_only_with_the_applied_keymap() {
        let temp = tempfile::TempDir::new().unwrap();
        let _guard = crate::session::test_support::isolate_app_dir_at(temp.path());
        let set_exit = |spec: &str| {
            update_config(|config| config.session.live_send_exit_chord = spec.to_string()).unwrap()
        };
        set_exit("C-e");
        save_profile_config("test", &Default::default()).unwrap();
        let mut view = HomeView::new_for_test(
            Some("test".to_string()),
            AvailableTools::with_tools(&["claude"]),
            crate::file_watch::FileWatchService::noop(),
        )
        .unwrap();
        let exit = |spec| live_send::parse_chord_list(spec);
        assert_eq!(view.live_send_chords.exit, exit("C-e"));

        set_exit("C-r");
        assert_eq!(view.live_send_chords.exit, exit("C-e"), "not yet applied");
        view.try_refresh_from_config_watcher().unwrap();
        assert_eq!(view.live_send_chords.exit, exit("C-r"));
    }

    /// Building the keymap is silent, so the settings page can rebuild it per search
    /// keystroke; applying config logs each problem once, under its TUI area target.
    #[test]
    fn keybind_and_live_send_problems_log_only_when_applied() {
        let mut config = crate::session::Config {
            keybinds: [("bogus".to_string(), vec!["F2".to_string()])].into(),
            ..Default::default()
        };
        config.session.live_send_leader = "Ctrl+".to_string();
        let logs = crate::session::test_support::LogCapture::start();
        let (_, warnings) = super::super::keybinds::describe(&config);
        assert_eq!(warnings.len(), 1);
        assert_eq!(logs.contents(), "", "the settings path never logs");

        install_keybinds(&config);
        live_send::LiveSendChords::from_config(&config);
        let out = logs.contents();
        assert_eq!(out.lines().count(), 2, "{out}");
        assert!(
            out.contains("tui.input") && out.contains("action=bogus"),
            "{out}"
        );
        assert!(
            out.contains("tui.live_send") && out.contains("unparseable leader"),
            "{out}"
        );
    }

    /// A bad `[keybinds]` entry is reported at startup and on interactive reloads, not
    /// from the watcher. Only an invalid entry is used, so the installed keymap stays empty.
    #[test]
    #[serial]
    fn bad_keybind_entries_surface_in_the_key_config_dialog() {
        let temp = tempfile::TempDir::new().unwrap();
        let _guard = crate::session::test_support::isolate_app_dir_at(temp.path());
        update_config(|config| {
            config
                .keybinds
                .insert("bogus".to_string(), vec!["F2".to_string()]);
        })
        .unwrap();
        save_profile_config("test", &Default::default()).unwrap();
        let mut view = HomeView::new_for_test(
            Some("test".to_string()),
            AvailableTools::with_tools(&["claude"]),
            crate::file_watch::FileWatchService::noop(),
        )
        .unwrap();
        let message = |view: &HomeView| view.info_dialog.as_ref().map(|d| d.message().to_string());
        let want = "[keybinds] bogus: unknown action; keeping the default keys";
        assert_eq!(message(&view).as_deref(), Some(want));

        view.info_dialog = None;
        view.try_refresh_from_config_watcher().unwrap();
        assert_eq!(message(&view), None);
        view.refresh_from_config(ConfigRefreshOrigin::Interactive);
        assert_eq!(message(&view).as_deref(), Some(want));
    }
}
