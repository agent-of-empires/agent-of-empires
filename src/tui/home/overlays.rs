//! Which overlay is up, and what it takes over from the list view.

use super::*;
use std::time::{Duration, Instant};

const FLASH_WINDOW: Duration = Duration::from_secs(3);

/// A status-bar message and the window it is shown for. `until` stays `None`
/// until a draw can actually show the text: a takeover view (settings, diff)
/// returns before the status bar renders, so a window armed when the message
/// arrived would run out unseen.
pub(in crate::tui) struct StatusFlash {
    pub(super) text: String,
    pub(super) until: Option<Instant>,
}

impl HomeView {
    /// Preserve pre-input authority only for this event; changed options or focus
    /// need a new actual frame before a subsequent event can submit.
    pub(super) fn begin_confirmation_input(&mut self) -> Option<ConfirmationToken> {
        let presented = self
            .presented_confirmation
            .filter(|token| token.input == self.confirmation_input_revision);
        if self.confirm_dialog.is_some()
            || self.unified_delete_dialog.is_some()
            || self.group_delete_options_dialog.is_some()
        {
            self.confirmation_input_revision = self
                .confirmation_input_revision
                .checked_add(1)
                .expect("confirmation input revision overflow");
            self.presented_confirmation = None;
        }
        presented
    }

    pub(in crate::tui) fn acknowledge_confirmation(&mut self, painted: Option<ConfirmationToken>) {
        self.presented_confirmation = painted.filter(|token| {
            token.input == self.confirmation_input_revision
                && (self
                    .confirm_dialog
                    .as_ref()
                    .is_some_and(|dialog| dialog.presentation_id() == token.dialog)
                    || self
                        .unified_delete_dialog
                        .as_ref()
                        .is_some_and(|pending| pending.dialog.presentation_id() == token.dialog)
                    || self
                        .group_delete_options_dialog
                        .as_ref()
                        .is_some_and(|dialog| dialog.presentation_id() == token.dialog))
        });
    }

    /// Expire the settings view's transient "Settings saved" toast when its
    /// window passes, so it fades even while the keyboard is idle. Returns true
    /// when a redraw is needed. No-op when the settings overlay isn't open.
    pub fn tick_settings_status(&mut self) -> bool {
        self.settings_view
            .as_mut()
            .is_some_and(|view| view.tick_status())
    }

    /// Tick dialog animations/timers and drain hook progress.
    /// Returns true when a redraw is needed.
    pub fn tick_dialog(&mut self) -> bool {
        let mut changed = false;

        if let Some(dialog) = &mut self.new_dialog {
            if dialog.tick() {
                changed = true;
            }
        }

        if let Some(view) = &mut self.serve_view {
            if view.tick() {
                changed = true;
            }
            if let Some(request) = view.take_launch() {
                self.pending_dashboard_launch = Some(request);
                changed = true;
            }
        }

        // Poll the plugin manager's in-flight discovery / update-check task.
        if let Some(dialog) = &mut self.plugin_manager_dialog {
            if dialog.tick() {
                changed = true;
            }
        }
        changed |= self.poll_companion_extension();
        changed |= self.tick_sandbox_login();
        if let Some(dialog) = &mut self.mcp_login_dialog {
            changed |= dialog.tick();
        }

        // Poll the skills manager's in-flight share.
        if let Some(dialog) = &mut self.skills_manager_dialog {
            if dialog.tick() {
                changed = true;
            }
        }

        // Mirror the daemon's creation progress into the placeholder's buffer.
        if self.new_dialog.is_none() {
            changed |= self.apply_creation_progress();
        }

        changed
    }

    /// Applies the diff view's finished background work. True means redraw.
    pub(crate) fn poll_diff(&mut self) -> bool {
        let Some(diff) = &mut self.diff_view else {
            return false;
        };
        let wait = std::time::Duration::ZERO;
        diff.land_scan(wait) | diff.land_file(wait)
    }

    /// Apply the Daemon's answer to a pending creation's extension offer, or a
    /// sent answer to the user. True when anything changed.
    fn poll_companion_extension(&mut self) -> bool {
        let mut changed = false;
        if let Some(pending) = self.pending_extension_offer.as_ref() {
            let received = match pending.result.try_recv() {
                Ok(result) => Some(result),
                Err(std::sync::mpsc::TryRecvError::Empty) => None,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    Some(Err("the offer request worker stopped".to_string()))
                }
            };
            if let Some(result) = received {
                let pending = self.pending_extension_offer.take().expect("offer pending");
                if let Some(dialog) = &mut self.new_dialog {
                    dialog.set_waiting_message(None);
                }
                changed = true;
                match result {
                    Ok(Some(offer)) => {
                        self.extension_install_dialog = Some(ExtensionInstallDialog::new(&offer));
                        self.pending_extension_install_data = Some(pending.data);
                    }
                    Ok(None) => self.continue_creation_after_extension(pending.data),
                    Err(error) => {
                        tracing::warn!(target: "tui.home", %error, "companion extension offer failed; creating the session without a prompt");
                        self.continue_creation_after_extension(pending.data);
                    }
                }
            }
        }
        if let Some(pending) = self.pending_extension_decision.as_ref() {
            let received = match pending.result.try_recv() {
                Ok(result) => Some(result),
                Err(std::sync::mpsc::TryRecvError::Empty) => None,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    Some(Err("the decision request worker stopped".to_string()))
                }
            };
            if let Some(result) = received {
                let pending = self
                    .pending_extension_decision
                    .take()
                    .expect("decision pending");
                if let Some(dialog) = &mut self.new_dialog {
                    dialog.set_waiting_message(None);
                }
                changed = true;
                match result {
                    Ok(()) if pending.installed => self.flash_status(format!(
                        "{} the {} companion extension",
                        if pending.is_update {
                            "Updated"
                        } else {
                            "Installed"
                        },
                        pending.display_name
                    )),
                    Ok(()) => {}
                    Err(error) => {
                        tracing::warn!(target: "tui.home", %error, "companion extension decision failed");
                        if pending.installed {
                            self.info_dialog = Some(InfoDialog::sized_to_fit(
                                "Companion extension not installed",
                                &format!(
                                    "{error}\n\nSome files may have changed already. Session creation continues."
                                ),
                            ));
                        }
                    }
                }
                self.continue_creation_after_extension(pending.data);
            }
        }
        changed
    }

    /// Carry on with a creation whose extension offer is settled.
    fn continue_creation_after_extension(&mut self, data: NewSessionData) {
        if let Some(action) = self.maybe_confirm_volume_ignores_globs(data) {
            self.pending_dialog_click_action = Some(action);
        }
    }

    /// Whether the user is currently looking at a surface where they're
    /// likely to want to copy text (URLs, error messages, release notes).
    /// The App uses this to release xterm mouse capture so the terminal's
    /// native drag-to-select works without a modifier; mouse capture comes
    /// back as soon as the surface is dismissed.
    ///
    /// Add new dialogs here only when their content is meant to be copied,
    /// not for every modal: capture toggling has a small but visible cost
    /// (the wheel-scroll on the dashboard preview won't work while it's
    /// off).
    pub fn wants_text_selection(&self) -> bool {
        let serve_open = self.serve_view.is_some();

        serve_open
            || self.info_dialog.is_some()
            || self.changelog_dialog.is_some()
            || self
                .welcome_dialog
                .as_ref()
                .is_some_and(|d| d.wants_text_selection())
    }

    /// Same membership as `has_dialog()` minus live-send. Two callers:
    ///
    /// - List-row click routing: clicks must keep working in live mode
    ///   (that's how the user switches the live target by clicking another
    ///   row), but every other modal surface should still freeze the list.
    /// - Preview-only fast path gate (`App::draw_preview_only`): the fast
    ///   path is exactly what live-send wants, so live-send itself can't
    ///   gate it off; any OTHER overlay does, since the fast path repaints
    ///   the snapshot underneath and only re-renders the preview pane.
    ///
    /// `has_dialog()` ORs `live_send.is_some()` on top, so it would also
    /// gate off the fast path it's supposed to enable; that's why the
    /// fast path needs this method instead.
    pub(in crate::tui) fn has_non_live_send_overlay(&self) -> bool {
        self.show_help
            || self.search_active
            || self.new_dialog.is_some()
            || self.confirm_dialog.is_some()
            || self.unified_delete_dialog.is_some()
            || self.group_delete_options_dialog.is_some()
            || self.rename_dialog.is_some()
            || self.worktree_name_dialog.is_some()
            || self.sandbox_login_dialog.is_some()
            || self.mcp_login_dialog.is_some()
            || self.new_group_dialog.is_some()
            || self.restart_dialog.is_some()
            || self.context_menu.is_some()
            || self.repo_trust_dialog.is_some()
            || self.create_hook_failed.is_some()
            || self.extension_install_dialog.is_some()
            || self.hooks_install_dialog.is_some()
            || self.volume_ignores_glob_dialog.is_some()
            || self.welcome_dialog.is_some()
            || self.no_agents_dialog.is_some()
            || self.changelog_dialog.is_some()
            || self.info_dialog.is_some()
            || self.connections_view.is_some()
            || self.snooze_duration_dialog.is_some()
            || self.session_filter_dialog.is_some()
            || self.profile_picker_dialog.is_some()
            || self.group_picker_dialog.is_some()
            || self.sort_picker_dialog.is_some()
            || self.project_session_picker_dialog.is_some()
            || self.projects_dialog.is_some()
            || self.attach_project_dialog.is_some()
            || self.plugin_manager_dialog.is_some()
            || self.skills_manager_dialog.is_some()
            || self.command_palette.is_some()
            || self.tool_picker_dialog.is_some()
            || self.plugin_link_picker_dialog.is_some()
            || self.send_message_dialog.is_some()
            || self.permission_response_dialog.is_some()
            || self.agent_question_dialog.is_some()
            || self.update_confirm_dialog.is_some()
            || self.tips_dialog.is_some()
            || self.serve_view.is_some()
            || self.settings_view.is_some()
            || self.diff_view.is_some()
    }

    /// True when live-send owns the keyboard: live mode is active and no
    /// other overlay has stolen focus on top of it. This is the same
    /// predicate `handle_key` uses to route keys straight to the agent pane,
    /// lifted into a helper so the app-level global keybindings (Ctrl+C in
    /// particular) can defer to live-send instead of quitting aoe (#2894).
    pub(in crate::tui) fn is_live_send_capturing(&self) -> bool {
        self.live_send.is_some() && !self.has_non_live_send_overlay()
    }

    /// Arm the live-send footer's "Ctrl+C sent to agent" flash. Called each
    /// time a Ctrl+C is forwarded to the agent in live mode so the reminder
    /// re-shows on every press (#2894).
    pub(in crate::tui) fn flash_ctrl_c_hint(&mut self) {
        self.live_send_ctrl_c_flash_until = Some(Instant::now() + FLASH_WINDOW);
    }

    /// Whether the "Ctrl+C sent to agent" footer flash is currently within
    /// its display window.
    pub(in crate::tui) fn live_send_ctrl_c_flash_active(&self) -> bool {
        self.live_send_ctrl_c_flash_until
            .is_some_and(|deadline| Instant::now() < deadline)
    }

    /// Show `text` in the status bar for a few seconds. For feedback on an
    /// action the user just took, where an acknowledgement would be noise.
    /// Matches the Ctrl+C hint's window so the two read as the same kind of
    /// thing.
    pub(in crate::tui) fn flash_status(&mut self, text: impl Into<String>) {
        self.status_flash = Some(StatusFlash {
            text: text.into(),
            until: None,
        });
    }

    /// Start the display window of a flash that has not been drawn yet. Called
    /// by the status bar render so the window measures time on screen.
    pub(in crate::tui) fn arm_status_flash(&mut self) {
        if let Some(flash) = self.status_flash.as_mut() {
            flash
                .until
                .get_or_insert_with(|| Instant::now() + FLASH_WINDOW);
        }
    }

    /// The flash text while it is still within its window.
    pub(in crate::tui) fn status_flash_text(&self) -> Option<&str> {
        self.status_flash
            .as_ref()
            .filter(|flash| flash.until.is_none_or(|until| Instant::now() < until))
            .map(|flash| flash.text.as_str())
    }

    /// Drop a flash whose window has closed, reporting whether anything
    /// changed so the caller can schedule the one repaint that clears it.
    pub(in crate::tui) fn expire_status_flash(&mut self) -> bool {
        if self
            .status_flash
            .as_ref()
            .is_some_and(|flash| flash.until.is_some_and(|until| Instant::now() >= until))
        {
            self.status_flash = None;
            return true;
        }
        false
    }

    pub fn has_dialog(&self) -> bool {
        self.live_send.is_some() || self.has_non_live_send_overlay()
    }

    /// Whether the paste-burst detector should fire for incoming key events.
    ///
    /// The detector exists to solve the home-view shortcut-shadowing problem:
    /// Mosh strips bracketed-paste markers, so a pasted stream of `KeyCode::Char`
    /// events would fire `n`/`d`/`r`/etc. shortcuts on the home view. When a
    /// dialog captures keys into a text input, those shortcuts don't fire,
    /// but the dialog also won't receive a synthesized `Paste` event unless
    /// it routes through `handle_paste`. Bursting through a dialog that only
    /// handles `Key` events strands the text in `pending_paste` and leaves
    /// the dialog's input empty.
    ///
    /// So: burst is safe when no dialog is open (home shortcuts at risk) or
    /// when one of the four paste-routed dialogs is open (rename / send_message
    /// / new / settings; each forwards to `handle_paste`). For every other
    /// dialog (command palette, profile picker, projects, info, etc.) keys
    /// must dispatch individually so the dialog input receives them.
    pub fn wants_paste_burst(&self) -> bool {
        if !self.has_dialog() {
            return true;
        }
        // Live-send mode is also paste-aware: handle_paste forwards
        // the chunk straight to the pane via the control-mode worker,
        // which is strictly faster and safer than letting the chars
        // fan out as individual KeyEvents and stream per-char tmux
        // commands.
        self.live_send.is_some()
            || self.rename_dialog.is_some()
            || self.send_message_dialog.is_some()
            || self.new_dialog.is_some()
            || self.settings_view.is_some()
    }

    /// Open `url` in the browser, or with its scheme's app when
    /// `session.preview_link_prefixes` allows it. aoe captures the mouse, so the
    /// host terminal can't; over SSH nothing opens, so the URL is copied via
    /// OSC 52 instead.
    pub(in crate::tui) fn open_link(&mut self, url: &str) {
        self.open_link_with_fallback(url, true, None);
    }

    /// Open a Session's associated record without copying plugin-provided text
    /// to the clipboard when no browser opens it.
    pub(in crate::tui) fn open_record_link(&mut self, url: &str) {
        self.open_link_with_fallback(url, false, None);
    }

    /// Open a plugin link. An absolute link carries no token and copies nothing;
    /// on failure its URL is shown so it stays reachable. A relative one may
    /// carry the dashboard token and is copied to the clipboard instead. Both
    /// name `what` when the link opens.
    pub(in crate::tui) fn open_plugin_link(&mut self, url: &str, is_absolute: bool, what: &str) {
        if is_absolute {
            self.open_link_with_fallback(url, false, Some(what));
        } else {
            self.open_dashboard_url(url, what);
        }
    }

    /// `what` names the link in the flash when it opens.
    fn open_link_with_fallback(&mut self, url: &str, copy_on_failure: bool, what: Option<&str>) {
        let opened = if crate::util::is_http_url(url) {
            crate::util::open_url::open_url(url)
        } else if crate::util::is_openable_link(url, &self.preview_link_prefixes) {
            crate::util::open_url::open_with_system(url).map(|exit| {
                if let Some(rx) = exit {
                    self.opener_exits.push((url.to_string(), rx));
                }
            })
        } else {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "not an allowed link prefix",
            ))
        };
        let status = match opened {
            Ok(()) => format!("opened {}", what.unwrap_or(url)),
            Err(e) if copy_on_failure => {
                let copy = crate::tui::clipboard::copy_to_clipboard(url);
                format!("{e}; {copy}")
            }
            // Record and absolute plugin links never copy to clipboard; show the
            // URL so it is still reachable when opening fails (e.g. over SSH).
            Err(e) => format!("{e}; {url}"),
        };
        self.flash_status(status);
    }

    /// Report system openers that exited unsuccessfully, which is how a scheme
    /// with no registered app fails; true when the flash changed.
    pub fn tick_opener(&mut self) -> bool {
        let failed = self.take_failed_openers();
        let Some((copied, flash)) = opener_failure_feedback(&failed) else {
            return false;
        };
        let copy = crate::tui::clipboard::copy_to_clipboard(&copied);
        self.flash_status(format!("{flash}; {copy}"));
        true
    }

    /// Drop every finished opener and return the failures in launch order.
    pub(super) fn take_failed_openers(&mut self) -> Vec<(String, std::process::ExitStatus)> {
        let mut failed = Vec::new();
        self.opener_exits.retain(|(url, rx)| match rx.try_recv() {
            Ok(status) => {
                if !status.success() {
                    failed.push((url.clone(), status));
                }
                false
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => true,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => false,
        });
        failed
    }

    pub(in crate::tui) fn expire_superseded_path_copy(&mut self) -> bool {
        let Some(view) = self.diff_view.as_mut() else {
            return false;
        };
        view.reconcile_superseded_path_copy()
    }

    pub(in crate::tui) fn clipboard_feedback(&mut self, ticket: u64, message: String) {
        if let Some(view) = self.diff_view.as_mut() {
            if view.finish_path_copy(ticket, &message) {
                return;
            }
            view.cancel_superseded_path_copy(ticket);
        }
        self.flash_status(message);
    }
}

/// Clipboard text and flash for failed openers; several are grouped so no URL is lost.
pub(super) fn opener_failure_feedback(
    failed: &[(String, std::process::ExitStatus)],
) -> Option<(String, String)> {
    match failed {
        [] => None,
        [(url, status)] => Some((url.clone(), format!("nothing opened it ({status}); {url}"))),
        _ => {
            let urls: Vec<&str> = failed.iter().map(|(url, _)| url.as_str()).collect();
            Some((
                urls.join("\n"),
                format!("nothing opened {} links: {}", urls.len(), urls.join(" ")),
            ))
        }
    }
}
