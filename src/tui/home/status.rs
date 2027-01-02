//! Canonical runtime projection and local system-health sampling.

use super::*;
use crate::session::Status;

struct RuntimeSessionLabel {
    title: String,
    qualified: String,
    use_project: bool,
    needs_id: bool,
}

impl RuntimeSessionLabel {
    fn new(title: &str, path: &str, missing: bool) -> Self {
        Self {
            title: title.to_owned(),
            qualified: if path.is_empty() {
                title.to_owned()
            } else {
                format!("{title} ({path})")
            },
            use_project: false,
            needs_id: missing,
        }
    }
}

impl HomeView {
    /// Local health samples observe every canonical row; daemon recovery owns mutations.
    pub(in crate::tui) fn pollable_instances(&self) -> Vec<Instance> {
        self.instances.values().cloned().collect()
    }

    pub fn request_plugin_ui_refresh(&mut self) {
        self.plugin_ui.request_refresh();
    }

    pub fn apply_plugin_ui_updates(&mut self) -> bool {
        let changed = self.plugin_ui.apply_pending();
        // At once: a key that comes next must not open a result of a worker that is gone.
        let changed = self.update_palette_pages() || changed;
        let mut invoke_changed = false;
        if let Some(result) = self.plugin_ui.poll_invoke() {
            invoke_changed = true;
            match result {
                Ok(()) => {}
                Err(crate::acp::client::HttpError::Transport) => {
                    self.flash_status("Plugin command outcome unknown");
                }
                Err(crate::acp::client::HttpError::Daemon(error)) => {
                    // A dropped Unix socket / TCP connection propagates as a
                    // DaemonClientError, not HttpError::Transport, so the reply
                    // outcome is unknown rather than a definite failure.
                    if matches!(
                        error,
                        crate::daemon::DaemonClientError::UnixTransport
                            | crate::daemon::DaemonClientError::Transport
                            | crate::daemon::DaemonClientError::Timeout
                    ) {
                        self.flash_status("Plugin command outcome unknown");
                    } else {
                        self.flash_status(format!("command failed: {error}"));
                    }
                }
                Err(crate::acp::client::HttpError::NotSent) => {
                    self.flash_status("Plugin command not sent");
                }
                Err(crate::acp::client::HttpError::PluginJobActive) => {
                    self.flash_status("A plugin command is still running");
                }
                Err(error) => {
                    self.flash_status(format!("command failed: {error}"));
                }
            }
        }
        if changed {
            self.refresh_projection_presentation();
        }
        changed || invoke_changed
    }

    /// Request a system-health sample in the background while either health
    /// surface is visible. Call `apply_metrics_updates` to pick up the result.
    pub fn request_metrics_refresh(&mut self) {
        let instances = self.pollable_instances();
        let tip_candidate = !self.system_health_tip_earned
            && !self.system_health_discovered
            && instances.len() >= crate::tips::SYSTEM_HEALTH_AGENT_THRESHOLD;
        if (self.show_diagnostics || self.system_health_open || tip_candidate)
            && !self.pending_metrics_refresh
        {
            self.metrics_poller.request_refresh(instances);
            self.pending_metrics_refresh = true;
        }
    }

    /// Apply any pending metrics sample. Returns true if a sample was applied
    /// so the caller can repaint the live readouts.
    pub fn apply_metrics_updates(&mut self) -> bool {
        use std::sync::mpsc::TryRecvError;

        match self.metrics_poller.try_recv_updates() {
            Ok(snapshot) => {
                self.metrics = snapshot;
                self.observe_system_health_tip_load();
                self.pending_metrics_refresh = false;
                true
            }
            Err(TryRecvError::Empty) => false,
            Err(TryRecvError::Disconnected) => {
                // The sampler thread died, so respawn or pending_metrics_refresh stays
                // stuck and the strip freezes.
                tracing::error!(
                    target: "tui.home",
                    "metrics poller worker gone; respawning a fresh poller",
                );
                self.metrics_poller = crate::tui::metrics_poller::MetricsPoller::new();
                self.pending_metrics_refresh = false;
                false
            }
        }
    }

    /// Toggle the diagnostics strip and persist the new state to
    /// `session.show_diagnostics_pane` so it survives restarts.
    pub fn toggle_diagnostics(&mut self) {
        self.show_diagnostics = !self.show_diagnostics;
        let enabled = self.show_diagnostics;
        if let Err(e) = update_config(|config| {
            config.session.show_diagnostics_pane = enabled;
        }) {
            tracing::warn!(
                target: "tui.home",
                "failed to persist show_diagnostics_pane: {e}",
            );
        }
    }

    pub fn open_system_health(&mut self) {
        self.system_health_discovered = true;
        if self.pending_tip_pop.map(|tip| tip.id) == Some("system-health") {
            self.pending_tip_pop = None;
        }
        let already_used = load_config()
            .ok()
            .flatten()
            .is_some_and(|config| config.app_state.used_system_health);
        if !already_used {
            if let Err(error) = update_app_state(|state| state.used_system_health = true) {
                tracing::warn!(target: "tui.home", "failed to persist System Health discovery: {error}");
            } else if let Ok(config) = load_config().map(|config| config.unwrap_or_default()) {
                self.tips_unseen = self.tips_unseen_count(&config);
            }
        }
        self.system_health_open = true;
        self.unfocus_suggestions();
        self.system_health_scroll = 0;
        self.diff_view = None;
        self.live_send = None;
        self.retained_focus = None;
        self.clear_preview_selection();
        self.request_metrics_refresh();
    }

    pub(super) fn observe_system_health_tip_load(&mut self) {
        if self.system_health_tip_earned || self.system_health_discovered {
            return;
        }
        if self.metrics.counts.agents < crate::tips::SYSTEM_HEALTH_AGENT_THRESHOLD {
            self.system_health_tip_high_samples = 0;
            return;
        }
        self.system_health_tip_high_samples = self.system_health_tip_high_samples.saturating_add(1);
        if self.system_health_tip_high_samples < crate::tips::SYSTEM_HEALTH_SAMPLE_THRESHOLD {
            return;
        }

        self.system_health_tip_earned = true;
        if let Err(error) = update_app_state(|state| state.system_health_tip_earned = true) {
            tracing::warn!(target: "tui.home", "failed to persist System Health tip signal: {error}");
            return;
        }
        let Ok(config) = load_config().map(|config| config.unwrap_or_default()) else {
            return;
        };
        self.tips_unseen = self.tips_unseen_count(&config);
        if config.session.show_tips
            && !config.app_state.used_system_health
            && !config
                .app_state
                .tips_seen
                .iter()
                .any(|id| id == "system-health")
            && self.pending_tip_pop.is_none()
        {
            self.pending_tip_pop = crate::tips::catalog()
                .iter()
                .find(|tip| tip.id == "system-health");
        }
    }

    pub fn connect_runtime(&mut self) {
        self.connect_runtime_prepared(None);
    }

    /// Connects the sidebar feed, reusing a connection startup already opened.
    pub(in crate::tui) fn connect_runtime_prepared(
        &mut self,
        prepared: Option<crate::tui::session_feed::Prepared>,
    ) {
        self.session_feed_reload_retry_at = None;
        self.session_feed_failed_cursor = None;
        self.canonical_metadata_lag = None;
        self.pending_created_attach = None;
        self.observed_sidebar_view = None;
        self.set_sidebar_source(crate::tui::session_feed::SidebarSource::Connecting, None);
        self.session_feed
            .connect_prepared(self.active_profile.clone().unwrap_or_default(), prepared);
    }

    /// The Daemon state the footer's R entry and the Connections hub surface. None while
    /// it is healthy, connecting, applying a change, or serving a City Hall client.
    pub(in crate::tui) fn daemon_attention(&self) -> Option<crate::tui::dialogs::DaemonAttention> {
        use crate::tui::dialogs::DaemonAttention;
        use crate::tui::session_feed::SidebarSource;
        if self.session_feed.namespace_indeterminate()
            || !self.pending_indeterminate_queue.is_empty()
            || self
                .pending_creation
                .as_ref()
                .is_some_and(|pending| pending.outcome_unknown)
        {
            return Some(DaemonAttention::OutcomeUnknown);
        }
        let version_skew = self.version_skew();
        match self.sidebar_source {
            SidebarSource::Connecting => None,
            SidebarSource::Disconnected => Some(self.offline_attention),
            SidebarSource::Daemon
                if self.session_feed.any_pending()
                    || self.pending_namespace_intent.is_some()
                    || self.pending_creation.is_some() =>
            {
                None
            }
            SidebarSource::Daemon if version_skew.is_some() => {
                version_skew.map(|skew| skew.attention)
            }
            SidebarSource::Daemon
                if self.session_feed.cityhall_mode()
                    || self.session_feed.native_interaction_available() =>
            {
                None
            }
            SidebarSource::Daemon if self.session_feed.mutations_available() => {
                Some(DaemonAttention::NativeUnavailable)
            }
            SidebarSource::Daemon => Some(DaemonAttention::ReadOnly),
        }
    }

    /// The Daemon's version skew while it is connected and not serving a City Hall client.
    fn version_skew(&self) -> Option<crate::tui::session_feed::VersionMismatch> {
        (self.sidebar_source == crate::tui::session_feed::SidebarSource::Daemon
            && !self.session_feed.cityhall_mode())
        .then(|| self.session_feed.version_mismatch())
        .flatten()
    }

    /// Both versions, for the Connections row.
    pub(in crate::tui) fn version_skew_detail(&self) -> Option<String> {
        let skew = self.version_skew()?;
        (self.daemon_attention() == Some(skew.attention)).then_some(skew.detail)
    }

    /// What the footer used to call "Runtime ready": connected, nothing applying, and native
    /// interaction granted. The footer no longer says so, so e2e tests read it from a file.
    #[cfg(debug_assertions)]
    pub(in crate::tui) fn runtime_settled(&self) -> bool {
        self.sidebar_source == crate::tui::session_feed::SidebarSource::Daemon
            && self.daemon_attention().is_none()
            && !self.session_feed.cityhall_mode()
            && !self.session_feed.any_pending()
            && self.pending_namespace_intent.is_none()
            && self.pending_creation.is_none()
            && self.runtime_outcome_messages.is_empty()
            && self.runtime_command_diagnostics.is_empty()
            && self.runtime_command_prompts.is_empty()
            && !self.namespace_dialog_pending
            && !self.retained_reveal_dialog_pending
            && self.deferred_refusal_dialog.is_empty()
            && self
                .info_dialog
                .as_ref()
                .is_none_or(|dialog| dialog.title() != "Runtime change")
            && self.session_feed.native_interaction_available()
    }

    /// Record where daemon-owned sidebar state comes from, logging the
    /// transition so a sidebar stuck on stale structured status is
    /// diagnosable from the log alone. `reason` says why the daemon is not
    /// the source and is ignored for `Daemon`.
    pub(in crate::tui) fn set_sidebar_source(
        &mut self,
        source: crate::tui::session_feed::SidebarSource,
        reason: Option<&str>,
    ) -> bool {
        use crate::tui::session_feed::SidebarSource;

        // The offline takeover already says the Daemon isn't responding; only a real
        // reason adds a line.
        let reason = (source == SidebarSource::Disconnected)
            .then(|| reason.filter(|reason| !reason.is_empty()))
            .flatten();
        let attention_cleared = std::mem::replace(
            &mut self.offline_attention,
            crate::tui::dialogs::DaemonAttention::Offline,
        ) != crate::tui::dialogs::DaemonAttention::Offline;
        if self.sidebar_source == source
            && reason == self.runtime_failure_reason.as_deref()
            && !attention_cleared
        {
            return false;
        }
        self.runtime_failure_reason = reason.map(str::to_owned);
        self.sidebar_source = source;
        if source != SidebarSource::Daemon {
            self.requeue_hidden_runtime_confirmation();
            self.pending_created_attach = None;
            self.drop_native_attachment(send::Dropped::Refused(send::NATIVE_UNAVAILABLE));
            self.teardown_live_send();
            self.close_structured_preview();
            self.preview_capture_worker = None;
            self.preview_capture_target = None;
        }
        match source {
            SidebarSource::Connecting => {
                tracing::info!(target: "tui.home", "sidebar: connecting to runtime")
            }
            SidebarSource::Daemon => tracing::info!(
                target: "tui.home",
                "sidebar: daemon reachable; rows follow /api/runtime/ws",
            ),
            SidebarSource::Disconnected => tracing::info!(
                target: "tui.home",
                reason = reason.unwrap_or(""),
                "sidebar: disconnected; session view unavailable",
            ),
        }
        true
    }

    /// Show the offline takeover in `attention`, with `reason` under it.
    pub(in crate::tui) fn set_offline_attention(
        &mut self,
        attention: crate::tui::dialogs::DaemonAttention,
        reason: Option<&str>,
    ) -> bool {
        let changed = self.set_sidebar_source(
            crate::tui::session_feed::SidebarSource::Disconnected,
            reason,
        );
        let attention_changed = self.offline_attention != attention;
        self.offline_attention = attention;
        changed || attention_changed
    }

    /// Durable row metadata needs a compatible profile load before acknowledging the revision.
    fn snapshot_requires_storage_reload(&self, snapshot: &crate::daemon::RuntimeSnapshot) -> bool {
        let row_ids: std::collections::HashSet<_> = snapshot
            .contents
            .sessions
            .iter()
            .map(|row| row.id.as_str())
            .collect();
        if self
            .in_flight_creation_id()
            .is_none_or(|id| !row_ids.contains(id))
            && self
                .instances
                .keys()
                .any(|id| !row_ids.contains(id.as_str()))
        {
            return true;
        }

        let namespace_changed = self.session_feed.applied_snapshot().is_none_or(|applied| {
            applied.contents.profiles.len() != snapshot.contents.profiles.len()
                || snapshot.contents.profiles.iter().any(|incoming| {
                    applied
                        .contents
                        .profiles
                        .iter()
                        .find(|previous| previous.name == incoming.name)
                        .is_none_or(|previous| previous.groups != incoming.groups)
                })
                || applied.contents.sessions.len() != snapshot.contents.sessions.len()
                || applied
                    .contents
                    .sessions
                    .iter()
                    .zip(&snapshot.contents.sessions)
                    .any(|(previous, row)| {
                        previous.id != row.id
                            || previous.workspace_repos != row.workspace_repos
                            || previous.workspace_dir != row.workspace_dir
                            || previous.workspace_branch != row.workspace_branch
                            || previous.workspace_created_at != row.workspace_created_at
                            || previous.workspace_cleanup_on_delete
                                != row.workspace_cleanup_on_delete
                            || previous.is_sandboxed != row.is_sandboxed
                            || previous.sandbox_container_name != row.sandbox_container_name
                    })
        });
        if namespace_changed {
            return true;
        }
        snapshot.contents.sessions.iter().any(|row| {
            // An unknown row in a tracked profile is handled by the caller's
            // addition check; one outside this view's scope is not its row.
            let Some(instance) = self.instances.get(&row.id) else {
                return false;
            };

            let expected_worktree = row
                .has_managed_worktree
                .then_some(row.branch.as_deref())
                .flatten();
            let actual_worktree = instance
                .worktree_info
                .as_ref()
                .map(|worktree| worktree.branch.as_str());
            instance.command != row.command
                || instance.extra_args != row.extra_args
                || instance.yolo_mode != row.yolo_mode
                || instance.scratch != row.scratch
                || instance.notify_on_waiting != row.notify_on_waiting
                || instance.notify_on_idle != row.notify_on_idle
                || instance.notify_on_error != row.notify_on_error
                || instance.project_path != row.project_path
                || instance.agent_session_id != row.agent_session_id
                || instance.parent_session_id != row.parent_session_id
                || instance.mcp_access != row.mcp_access
                || instance.lifecycle_generation != row.lifecycle_generation
                || instance.lifecycle_reservation != row.lifecycle_reservation
                || instance.trash_lifecycle_id != row.trash_lifecycle_id
                || instance.title != row.title
                || instance.group_path != row.group_path
                || instance.source_profile != row.profile
                || instance.tool != row.tool
                || instance.runtime != row.view
                || instance.base_branch_override != row.base_branch_override
                || actual_worktree != expected_worktree
        })
    }

    /// Present every drained error and retain every unknown-outcome ID until resolution.
    /// Both feed-drain paths use this sink so diagnostics and quarantines cannot be lost.
    pub(super) fn present_command_errors(
        &mut self,
        errors: Vec<crate::tui::session_feed::SessionCommandError>,
    ) -> bool {
        let had_errors = !errors.is_empty();
        let labels = errors
            .iter()
            .any(|error| !error.outcome_unknown)
            .then(|| self.runtime_session_labels(errors.iter().map(|error| error.id.as_str())));
        for error in &errors {
            if self
                .start_after_trash
                .as_ref()
                .is_some_and(|retry| retry.session_id == error.id)
            {
                self.start_after_trash = None;
                if let Some(view) = &mut self.suggestions_view {
                    view.set_error(format!(
                        "Couldn't move the blocked Session to Trash, so nothing started: {}",
                        error.message
                    ));
                }
            }
            if self
                .pending_archive_cursor
                .as_ref()
                .is_some_and(|pending| pending.id == error.id)
            {
                self.pending_archive_cursor = None;
            }
            if error.marks_unread && self.manual_unread_hold.as_deref() == Some(&error.id) {
                self.manual_unread_hold = None;
            }
            tracing::warn!(target: "tui.home", session_id = %error.id, operation = error.operation,
                cause = %error.message, outcome_unknown = error.outcome_unknown, "runtime command failed");
            if error.operation == "Attach Project"
                && self.attach_project_progress.as_deref() == Some(&error.id)
            {
                self.attach_project_failed = true;
            }
            if !error.outcome_unknown {
                let label = &labels.as_ref().expect("known error labels")[&error.id];
                let title = if label.use_project {
                    &label.qualified
                } else {
                    &label.title
                };
                let mut summary = format!("{} did not complete for {title}", error.operation);
                if let Some(reason) = error.reason.as_deref() {
                    summary.push_str(": ");
                    summary.push_str(reason);
                    if !matches!(reason.chars().last(), Some('.' | '!' | '?')) {
                        summary.push('.');
                    }
                } else {
                    summary.push_str(". Check the Session before you retry.");
                }
                if label.needs_id {
                    summary.push_str(&format!("\nSession ID: {}", error.id));
                }
                self.runtime_command_diagnostics.push(summary);
                continue;
            }
            let known = self
                .pending_indeterminate_resolution
                .as_deref()
                .is_some_and(|id| id == error.id)
                || self
                    .pending_indeterminate_queue
                    .iter()
                    .any(|(id, _)| *id == error.id);
            if !known {
                self.pending_indeterminate_queue
                    .push((error.id.clone(), error.operation.to_owned()));
                self.runtime_command_prompts.push(error.id.clone());
            }
        }

        // Quarantines and other bookkeeping are immediate; modal presentation is not.
        had_errors | (!self.defer_runtime_dialogs && self.promote_runtime_command_dialogs())
    }

    /// The selected row whose composer still owns pending input: either its
    /// requested mount has not landed or Fresh is holding its replay.
    /// App's input routing and runtime-dialog promotion use the same lookup.
    pub(in crate::tui) fn pending_structured_input_owner(&self) -> Option<&str> {
        let mount = self.structured_mount_activate.as_deref();
        let fresh = self
            .structured_paste_drain
            .as_deref()
            .filter(|owner| self.fresh_restart_in_flight.contains_key(*owner));
        if mount.is_none() && fresh.is_none() {
            return None;
        }
        let selected = self.selected_structured_session()?;
        mount
            .filter(|owner| *owner == selected.as_str())
            .or_else(|| fresh.filter(|owner| *owner == selected.as_str()))
    }

    /// App settles native send preparations after applying the feed. A runtime
    /// modal must not supersede that continuation, or cover a Structured view
    /// that owns (or is about to own) the keyboard after a mount lands.
    pub(super) fn runtime_dialog_input_blocked(&self) -> bool {
        self.pending_native_attachment
            .as_ref()
            .is_some_and(|pending| {
                matches!(
                    &pending.intent,
                    panes::PaneIntent::Send { .. }
                        | panes::PaneIntent::LiveSend(_)
                        | panes::PaneIntent::Focus(_)
                        | panes::PaneIntent::Attach
                )
            })
            || self.pending_plugin_page.is_some()
            || self.pending_structured_input_owner().is_some()
            || self
                .structured_preview
                .as_ref()
                .is_some_and(|view| view.is_active())
    }

    /// Resume a deflected, known refusal only after the draw pass has offered
    /// every pending prompt. An unrelated resolution must not consume its draft,
    /// and a refusal that still owns a quarantine must await that row's decision.
    fn resume_unblocked_refused_send(&mut self) -> bool {
        if self.has_dialog()
            || self.runtime_dialog_input_blocked()
            || self.pending_indeterminate_resolution.is_some()
            || self.session_feed.namespace_blocked()
            || self.namespace_dialog_pending
            || self.retained_reveal_dialog_pending
            || !self.deferred_refusal_dialog.is_empty()
            || !self.runtime_command_diagnostics.is_empty()
            || !self.runtime_command_prompts.is_empty()
            || !self.runtime_outcome_messages.is_empty()
            || !self.prompt_failure_queue.is_empty()
        {
            return false;
        }
        let Some((id, ..)) = self.refused_send.as_ref() else {
            return false;
        };
        if self
            .pending_indeterminate_queue
            .iter()
            .any(|(queued, _)| queued == id)
        {
            return false;
        }
        self.reopen_refused_send();
        self.refused_send.is_none()
    }

    /// Home's confirmation layer is not drawn under these takeover views.
    pub(super) fn runtime_dialog_surface_available(&self) -> bool {
        self.sidebar_source == crate::tui::session_feed::SidebarSource::Daemon
            && self.serve_view.is_none()
            && self.settings_view.is_none()
            && self.diff_view.is_none()
    }

    /// A warning which disappears with Home must be offered visibly again,
    /// not left as an input target for the first key after reconnect.
    pub(super) fn requeue_hidden_runtime_confirmation(&mut self) {
        match self.confirm_dialog.as_ref().map(|dialog| dialog.action()) {
            Some("resolve_indeterminate") => {
                self.confirm_dialog = None;
                if let Some(id) = self.pending_indeterminate_resolution.take() {
                    if self
                        .pending_indeterminate_queue
                        .iter()
                        .any(|(queued, _)| queued == &id)
                    {
                        self.runtime_command_prompts.retain(|queued| queued != &id);
                        self.runtime_command_prompts.insert(0, id);
                    }
                }
            }
            Some("resolve_namespace_indeterminate") => {
                self.confirm_dialog = None;
                self.namespace_dialog_pending = self.session_feed.namespace_indeterminate();
            }
            Some("resume_reveal") => {
                self.confirm_dialog = None;
                self.retained_reveal_dialog_pending = self.retained_reveal.is_some();
            }
            _ => {}
        }
    }

    pub(super) fn promote_runtime_command_dialogs(&mut self) -> bool {
        if !self.runtime_dialog_surface_available() || self.runtime_dialog_input_blocked() {
            return false;
        }
        let mut changed = false;
        if std::mem::take(&mut self.attach_project_failed) {
            self.attach_project_progress = None;
            if self
                .info_dialog
                .as_ref()
                .is_some_and(|dialog| dialog.title() == "Attaching Project")
            {
                self.info_dialog = None;
                changed = true;
            }
        }
        changed |= self.promote_deferred_refusal();
        if !self.deferred_refusal_dialog.is_empty() {
            return changed;
        }
        if let Some(dialog) = &self.info_dialog {
            if dialog.title() == "Send Failed" && !self.runtime_command_diagnostics.is_empty() {
                let diagnostics = std::mem::take(&mut self.runtime_command_diagnostics).join("\n");
                let message = format!(
                    "{}\n\nAnother runtime change failed:\n{diagnostics}",
                    dialog.message()
                );
                self.info_dialog = Some(
                    InfoDialog::sized_to_fit("Send Failed", &message)
                        .with_scroll_mode(crate::tui::dialogs::ScrollMode::Top),
                );
                changed = true;
            }
            // Never replace a refusal, or open a confirmation under another overlay.
            return changed;
        }
        if self.has_non_live_send_overlay() {
            return changed;
        }
        let diagnostics = std::mem::take(&mut self.runtime_command_diagnostics);
        if !diagnostics.is_empty() {
            self.info_dialog = Some(InfoDialog::sized_to_fit(
                "Runtime change",
                &diagnostics.join("\n"),
            ));
            return true;
        }
        if std::mem::take(&mut self.namespace_dialog_pending)
            && self.session_feed.namespace_indeterminate()
        {
            self.open_namespace_indeterminate_dialog();
            return true;
        }
        while !self.runtime_command_prompts.is_empty() {
            let id = self.runtime_command_prompts.remove(0);
            if let Some((id, operation)) = self
                .pending_indeterminate_queue
                .iter()
                .find(|(queued, _)| *queued == id)
                .cloned()
            {
                self.open_indeterminate_dialog(&id, &operation);
                return true;
            }
        }
        if self.retained_reveal_dialog_pending {
            self.offer_retained_reveal();
            changed |= self.confirm_dialog.is_some();
        }
        changed
    }

    /// One index for all canonical, locally displayed and queued/error rows.
    /// Counts include healthy siblings, not just commands which failed.
    fn runtime_session_labels<'a>(
        &'a self,
        extra: impl IntoIterator<Item = &'a str>,
    ) -> HashMap<String, RuntimeSessionLabel> {
        let mut labels = HashMap::new();
        if let Some(snapshot) = self.session_feed.applied_snapshot() {
            labels.extend(snapshot.contents.sessions.iter().map(|row| {
                (
                    row.id.clone(),
                    RuntimeSessionLabel::new(&row.title, &row.project_path, false),
                )
            }));
        }
        labels.extend(self.instances().map(|row| {
            (
                row.id.clone(),
                RuntimeSessionLabel::new(&row.title, &row.project_path, false),
            )
        }));
        for id in self
            .pending_indeterminate_queue
            .iter()
            .map(|(id, _)| id.as_str())
            .chain(extra)
        {
            labels
                .entry(id.to_owned())
                .or_insert_with(|| RuntimeSessionLabel::new("the Session", "", true));
        }
        let mut titles = HashMap::new();
        let mut qualified = HashMap::new();
        for label in labels.values() {
            *titles.entry(label.title.clone()).or_insert(0usize) += 1;
            *qualified.entry(label.qualified.clone()).or_insert(0usize) += 1;
        }
        for label in labels.values_mut() {
            label.use_project = titles[&label.title] > 1;
            label.needs_id |= qualified[&label.qualified] > 1;
        }
        labels
    }

    /// Identify ambiguous or missing rows in a separate detail, not the
    /// human-readable main sentence. Count each canonical/queued identity once.
    pub(super) fn runtime_quarantine_labels(&self, id: &str) -> (String, Vec<String>, String) {
        let labels = self.runtime_session_labels([id]);
        let mut details = Vec::new();
        if labels[id].needs_id {
            details.push(format!("Target Session ID: {id}"));
        }
        let others = self
            .pending_indeterminate_queue
            .iter()
            .filter(|(queued, _)| queued != id)
            .enumerate()
            .map(|(index, (queued, _))| {
                let label = &labels[queued];
                if label.needs_id {
                    details.push(format!("Other blocked Session {} ID: {queued}", index + 1));
                }
                label.qualified.clone()
            })
            .collect();
        let details = if details.is_empty() {
            String::new()
        } else {
            format!("\n\n{}", details.join("\n"))
        };
        (labels[id].qualified.clone(), others, details)
    }

    fn open_indeterminate_dialog(&mut self, id: &str, operation: &str) {
        self.runtime_command_prompts.retain(|queued| queued != id);
        self.pending_indeterminate_resolution = Some(id.to_string());
        let (title, others, details) = self.runtime_quarantine_labels(id);
        let other_sessions = if others.is_empty() {
            String::new()
        } else {
            format!("\n\nOther blocked Sessions: {}.", others.join(", "))
        };
        self.confirm_dialog = Some(
            ConfirmDialog::new(
                "Resolve Unknown Outcome",
                &format!(
                    "The previous change to {title} has an unknown outcome: {operation}.{other_sessions}{details}\n\nVerify the current canonical state, then unlock this row for a new action. Resolution submits no mutation. To reopen after Keep Blocked, use Ctrl+K: Resolve unknown runtime change."
                ),
                "resolve_indeterminate",
            )
            .buttons("Unlock", "Keep Blocked"),
        );
    }

    pub(super) fn apply_canonical_projection(
        &mut self,
        snapshot: &crate::daemon::RuntimeSnapshot,
        refresh_metadata: bool,
    ) -> anyhow::Result<()> {
        let mut next = indexmap::IndexMap::new();
        // Discover this creation's reservation without mutating the displayed model.
        let in_flight = self.in_flight_creation_id().or_else(|| {
            let pending = self.pending_creation.as_ref()?;
            if pending.confirmation.is_some() {
                return None;
            }
            snapshot
                .contents
                .sessions
                .iter()
                .find(|row| row.idempotency_key.as_deref() == Some(pending.request_key.as_str()))
                .map(|row| row.id.as_str())
        });
        let shown_profiles: Vec<_> = snapshot
            .contents
            .profiles
            .iter()
            .filter(|profile| {
                self.active_profile
                    .as_ref()
                    .is_none_or(|active| *active == profile.name)
            })
            .collect();
        let mut opened_storages = HashMap::new();
        for profile in &shown_profiles {
            // A peer can delete and recreate the profile between snapshots; a
            // store bound to the replaced directory never reads again.
            let bound = self
                .storages
                .get(&profile.name)
                .is_some_and(|storage| storage.verify_bound_profile().is_ok());
            if !bound {
                opened_storages.insert(
                    profile.name.clone(),
                    Storage::open(&profile.name, self.file_watch.clone())?,
                );
            }
        }
        // A new store has unread rows and unwired watches.
        let refresh_metadata = refresh_metadata || !opened_storages.is_empty();
        let mut profile_loads = HashMap::new();
        for profile in &shown_profiles {
            let needs_metadata = refresh_metadata
                || snapshot.contents.sessions.iter().any(|row| {
                    row.profile == profile.name
                        && in_flight != Some(row.id.as_str())
                        && self
                            .instances
                            .get(&row.id)
                            .is_none_or(|local| local.source_profile != row.profile)
                });
            if needs_metadata {
                let storage = opened_storages
                    .get(&profile.name)
                    .or_else(|| self.storages.get(&profile.name))
                    .expect("profile store staged");
                profile_loads.insert(profile.name.clone(), storage.load_complete_with_groups()?.0);
            }
        }
        let duplicate_reports = if refresh_metadata {
            let loads: Vec<(&str, &[Instance])> = profile_loads
                .iter()
                .map(|(name, rows)| (name.as_str(), rows.as_slice()))
                .collect();
            let stores: Vec<(&str, &Storage)> = self
                .storages
                .iter()
                .filter(|(name, _)| !opened_storages.contains_key(*name))
                .chain(opened_storages.iter())
                .map(|(name, storage)| (name.as_str(), storage))
                .collect();
            Some(crate::session::duplicate_reports(&loads, &stores))
        } else {
            None
        };
        // Each profile is loaded once; consume its owned rows instead of copying them again.
        let mut persisted_profiles: HashMap<_, _> = profile_loads
            .into_iter()
            .map(|(name, rows)| (name, Self::build_instances_map(rows)))
            .collect();
        let mut suggestion_names = Vec::new();
        for row in &snapshot.contents.sessions {
            if self
                .active_profile
                .as_ref()
                .is_some_and(|active| *active != row.profile)
                || in_flight == Some(row.id.as_str())
            {
                continue;
            }
            let reports = duplicate_reports
                .as_deref()
                .unwrap_or(&self.legacy_duplicate_reports);
            if let Some(report) = reports.iter().find(|report| report.id == row.id) {
                return Err(anyhow::Error::new(CanonicalMetadataConflict(
                    crate::session::safe_load_label(&report.actionable_message()),
                )));
            }
            // A refreshed profile must contain the row, even if the old display did.
            // Never manufacture native worktree/conversation metadata from a wire row.
            let mut instance = if let Some(rows) = persisted_profiles.get_mut(&row.profile) {
                let mut instance = rows.swap_remove(&row.id).ok_or_else(|| {
                    anyhow::Error::new(CanonicalMetadataLag {
                        profile: row.profile.clone(),
                        id: row.id.clone(),
                    })
                })?;
                if let Some(previous) = self.instances.get(&row.id) {
                    instance.merge_runtime_from_reload(previous);
                }
                instance
            } else {
                self.instances
                    .get(&row.id)
                    .filter(|local| local.source_profile == row.profile)
                    .cloned()
                    .ok_or_else(|| {
                        anyhow::Error::new(CanonicalMetadataLag {
                            profile: row.profile.clone(),
                            id: row.id.clone(),
                        })
                    })?
            };
            instance.title.clone_from(&row.title);
            if let Some(suggestion) = row.suggestion.as_ref() {
                instance.suggestion = Some(crate::session::SuggestionOrigin {
                    provider_id: suggestion.provider_id.clone(),
                    id: suggestion.id.clone(),
                    profile: suggestion.profile.clone(),
                    source_url: suggestion.source_url.clone(),
                });
                suggestion_names.push((row.id.clone(), suggestion.provider_name.clone()));
            }
            instance.project_path.clone_from(&row.project_path);
            instance.source_profile.clone_from(&row.profile);
            instance.group_path.clone_from(&row.group_path);
            instance.sort_index = row.sort_index;
            instance.tool.clone_from(&row.tool);
            instance.command.clone_from(&row.command);
            instance.extra_args.clone_from(&row.extra_args);
            instance.runtime = row.view;
            instance
                .base_branch_override
                .clone_from(&row.base_branch_override);
            instance.agent_session_id.clone_from(&row.agent_session_id);
            instance
                .parent_session_id
                .clone_from(&row.parent_session_id);
            instance.mcp_access = row.mcp_access;
            instance.lifecycle_generation = row.lifecycle_generation;
            instance
                .lifecycle_reservation
                .clone_from(&row.lifecycle_reservation);
            instance
                .trash_lifecycle_id
                .clone_from(&row.trash_lifecycle_id);
            instance.agent_pane.clone_from(&row.agent_pane);
            instance.auxiliary.clone_from(&row.auxiliary);
            instance.unread = row.unread;
            instance.yolo_mode = row.yolo_mode;
            instance.scratch = row.scratch;
            instance.notify_on_waiting = row.notify_on_waiting;
            instance.notify_on_idle = row.notify_on_idle;
            instance.notify_on_error = row.notify_on_error;
            match row.last_error.as_deref() {
                Some(error) => instance.last_error.set(error),
                None => instance.last_error.clear(),
            }
            instance.last_error_evidence = row.last_error_evidence;
            instance.pane_dead_observed = row.pane_dead_observed;
            if let Some(status) = Status::from_api_str(&row.status) {
                instance.status = status;
            }
            if let Some(worktree) = instance.worktree_info.as_mut() {
                if let Some(branch) = &row.branch {
                    worktree.branch.clone_from(branch);
                }
            }
            for (raw, current) in [
                (row.trashed_at.as_deref(), &mut instance.trashed_at),
                (row.archived_at.as_deref(), &mut instance.archived_at),
                (row.snoozed_until.as_deref(), &mut instance.snoozed_until),
                (row.pinned_at.as_deref(), &mut instance.pinned_at),
                (row.hidden_at.as_deref(), &mut instance.hidden_at),
                (
                    row.last_accessed_at.as_deref(),
                    &mut instance.last_accessed_at,
                ),
                (
                    row.idle_entered_at.as_deref(),
                    &mut instance.idle_entered_at,
                ),
                (
                    row.idle_dormant_since.as_deref(),
                    &mut instance.idle_dormant_since,
                ),
            ] {
                *current = raw.map(crate::time::Timestamp::parse_rfc3339).transpose()?;
            }
            let last_idle_at = row
                .last_idle_at
                .as_deref()
                .map(crate::time::Timestamp::parse_rfc3339)
                .transpose()?;
            instance.last_idle_at = instance.last_idle_at.max(last_idle_at);
            next.insert(row.id.clone(), instance);
        }
        for (id, name) in suggestion_names {
            self.suggestion_provider_names.insert(id, name);
        }
        if let Some(stub) = self
            .creating_stub_id
            .as_ref()
            .and_then(|id| self.instances.get(id))
            .cloned()
        {
            next.insert(stub.id.clone(), stub);
        }
        let mut trees = HashMap::new();
        for profile in &snapshot.contents.profiles {
            if self
                .active_profile
                .as_ref()
                .is_some_and(|active| *active != profile.name)
            {
                continue;
            }
            let rows: Vec<_> = next
                .values()
                .filter(|row| row.source_profile == profile.name)
                .cloned()
                .collect();
            trees.insert(
                profile.name.clone(),
                GroupTree::new_with_groups(&rows, &profile.groups),
            );
        }
        // No displayed row, approval or selection changes before every read and parse succeeds.
        self.one_letter_profile_tags = super::render::distinct_profile_initials(
            snapshot
                .contents
                .profiles
                .iter()
                .map(|profile| profile.name.as_str()),
        );
        self.instances = next;
        self.group_trees = trees;
        self.storages.extend(opened_storages);
        self.storages.retain(|name, _| {
            snapshot.contents.profiles.iter().any(|profile| {
                profile.name == *name
                    && self
                        .active_profile
                        .as_ref()
                        .is_none_or(|active| active == name)
            })
        });
        if let Some(reports) = duplicate_reports {
            log_legacy_duplicates_once(&reports);
            self.legacy_duplicate_reports = reports;
            let mut disk_profiles: Vec<_> = self.storages.keys().cloned().collect();
            disk_profiles.sort();
            self.rewire_disk_subscriptions(&disk_profiles);
            let config_profiles: Vec<_> = snapshot
                .contents
                .profiles
                .iter()
                .map(|profile| profile.name.clone())
                .collect();
            self.rewire_config_subscriptions(&config_profiles);
        }
        self.reconcile_in_flight_creation(&snapshot.contents.sessions);
        self.refresh_registered_projects();
        Ok(())
    }
    pub(super) fn record_canonical_projection_failure(
        &mut self,
        cursor: &crate::daemon::RuntimeCursor,
        error: &anyhow::Error,
    ) {
        let now = std::time::Instant::now();
        self.session_feed_failed_cursor = Some(cursor.clone());
        self.session_feed_reload_retry_at = Some(now + Self::CANONICAL_RELOAD_RETRY_INTERVAL);
        let message = if let Some(lag) = error.downcast_ref::<CanonicalMetadataLag>() {
            let same = self.canonical_metadata_lag.as_ref().is_some_and(|prior| {
                prior.epoch == cursor.epoch && prior.profile == lag.profile && prior.id == lag.id
            });
            if !same {
                self.reload_failure_state.record_canonical(&Ok(()));
                self.canonical_metadata_lag = Some(CanonicalMetadataLagState {
                    epoch: cursor.epoch.clone(),
                    profile: lag.profile.clone(),
                    id: lag.id.clone(),
                    first_seen: now,
                });
            }
            if now.duration_since(self.canonical_metadata_lag.as_ref().unwrap().first_seen)
                < Self::CANONICAL_RELOAD_RETRY_INTERVAL
            {
                return;
            }
            format!("Native metadata is still unavailable for profile '{}', session '{}'. Last complete state retained; waiting for a compatible canonical frame.",
                crate::session::safe_load_label(&lag.profile), crate::session::safe_load_label(&lag.id))
        } else {
            self.canonical_metadata_lag = None;
            match error.downcast_ref::<CanonicalMetadataConflict>() {
                Some(conflict) => conflict.to_string(),
                None => crate::session::sanitized_load_failure(error),
            }
        };
        self.reload_failure_state
            .record_canonical(&Err(anyhow::anyhow!(message)));
    }

    fn record_runtime_diagnostics(&mut self, health: &crate::daemon::RuntimeHealth) {
        let diagnostic = match health {
            crate::daemon::RuntimeHealth::Healthy => Ok(()),
            crate::daemon::RuntimeHealth::Degraded { profiles, .. } => {
                let owners = profiles
                    .iter()
                    .map(|profile| crate::session::safe_load_label(profile))
                    .collect::<Vec<_>>()
                    .join(", ");
                let files = self
                    .runtime_diagnostics
                    .iter()
                    .map(|diagnostic| format!("{}: {}", diagnostic.path, diagnostic.message))
                    .collect::<Vec<_>>()
                    .join("\n");
                Err(anyhow::anyhow!(
                    "Runtime read-only. Affected profiles: {}.\n{}",
                    if owners.is_empty() {
                        "global metadata"
                    } else {
                        &owners
                    },
                    files
                ))
            }
        };
        self.reload_failure_state.record_daemon(&diagnostic);
    }

    /// Apply a pending session-list result from the daemon. Returns true if
    /// the caller should redraw.
    pub fn apply_session_feed(&mut self) -> bool {
        self.apply_session_feed_with_dialogs(true)
    }

    /// Apply a pending session-list result without promoting a runtime dialog.
    /// The event loop dispatches the key that woke it before the next draw, so
    /// a dialog promoted here would eat a key the user never saw. The tick path
    /// promotes instead, always ahead of a draw.
    pub fn apply_session_feed_before_input(&mut self) -> bool {
        self.apply_session_feed_with_dialogs(false)
    }

    fn apply_session_feed_with_dialogs(&mut self, promote_dialogs: bool) -> bool {
        use crate::tui::session_feed::{SessionFeedResult, SidebarSource};
        use std::sync::mpsc::TryRecvError;

        self.defer_runtime_dialogs = !promote_dialogs;
        let pending_before =
            self.session_feed.any_pending() || self.pending_namespace_intent.is_some();
        let mut snapshot_applied = false;
        let diagnostics_changed = if let Some(diagnostics) = self.session_feed.take_diagnostics() {
            self.runtime_diagnostics = diagnostics;
            if let Some(snapshot) = self.session_feed.latest_snapshot() {
                self.record_runtime_diagnostics(&snapshot.contents.health);
            }
            true
        } else {
            false
        };
        let updated = match self.session_feed.try_recv() {
            Ok(result) => match result {
                SessionFeedResult::Snapshot(snapshot) => {
                    self.record_runtime_diagnostics(&snapshot.contents.health);
                    if self
                        .session_feed_reload_retry_at
                        .is_some_and(|retry_at| std::time::Instant::now() < retry_at)
                        && self.session_feed_failed_cursor.as_ref() == Some(&snapshot.cursor)
                    {
                        false
                    } else {
                        self.bind_in_flight_creation(&snapshot.contents.sessions);
                        let unknown_row = snapshot.contents.sessions.iter().any(|row| {
                            self.active_profile
                                .as_ref()
                                .is_none_or(|active| *active == row.profile)
                                && !self.instances.contains_key(&row.id)
                                && self.in_flight_creation_id() != Some(row.id.as_str())
                                && !self.pending_creation.as_ref().is_some_and(|pending| {
                                    pending.confirmation.is_none()
                                        && row.idempotency_key.as_deref()
                                            == Some(pending.request_key.as_str())
                                })
                        });
                        let refresh_metadata = self.session_feed_reload_retry_at.is_some()
                            || unknown_row
                            || self.snapshot_requires_storage_reload(&snapshot);
                        let mut metadata_changed = false;
                        match self.apply_canonical_projection(&snapshot, refresh_metadata) {
                            Err(error) => {
                                self.record_canonical_projection_failure(&snapshot.cursor, &error);
                            }
                            Ok(()) => {
                                metadata_changed = true;
                                for row in &snapshot.contents.sessions {
                                    self.apply_daemon_status_update(row);
                                    self.announce_prompt_failure(row);
                                    if !row.unread
                                        && self.manual_unread_hold.as_deref() == Some(&row.id)
                                    {
                                        self.manual_unread_hold = None;
                                    }
                                }
                                self.prompt_failures_seeded = true;
                                let ids: std::collections::HashSet<_> =
                                    self.instances.keys().map(String::as_str).collect();
                                self.structured_pending_approvals
                                    .retain(|id, _| ids.contains(id.as_str()));
                                self.structured_subagents
                                    .retain(|id, _| ids.contains(id.as_str()));
                                // Every profile's rows, not just the shown ones: a draft
                                // goes only with its row.
                                let live: std::collections::HashSet<_> = snapshot
                                    .contents
                                    .sessions
                                    .iter()
                                    .filter(|row| row.trashed_at.is_none())
                                    .map(|row| row.id.as_str())
                                    .collect();
                                self.send_drafts
                                    .retain(|(id, _), _| live.contains(id.as_str()));
                                // Nor does a refusal reopen its text once the row is gone.
                                if self
                                    .refused_send
                                    .as_ref()
                                    .is_some_and(|(id, ..)| !live.contains(id.as_str()))
                                {
                                    self.refused_send = None;
                                }
                                self.repository_order
                                    .clone_from(&snapshot.contents.repository_order);
                                self.refresh_projection_presentation();
                                self.session_feed_reload_retry_at = None;
                                self.session_feed_failed_cursor = None;
                                self.canonical_metadata_lag = None;
                                self.reload_failure_state.record_canonical(&Ok(()));
                                self.adopt_sidebar_view(snapshot.contents.sidebar_view.clone());
                                let profile_was_missing = self.active_profile_missing();
                                metadata_changed |=
                                    self.session_feed.mark_snapshot_applied(snapshot);
                                if !profile_was_missing && self.active_profile_missing() {
                                    self.flash_status("The active profile is no longer available. Choose another profile.");
                                }
                                snapshot_applied = true;
                                self.enforce_trash_read_only();
                            }
                        }
                        metadata_changed |= self.set_sidebar_source(SidebarSource::Daemon, None);
                        metadata_changed
                    }
                }
                SessionFeedResult::Unavailable(reason) => {
                    self.session_feed_reload_retry_at = None;
                    self.session_feed_failed_cursor = None;
                    self.canonical_metadata_lag = None;
                    self.pending_created_attach = None;
                    self.set_sidebar_source(SidebarSource::Disconnected, Some(&reason))
                }
                SessionFeedResult::Mismatched { attention, summary } => {
                    self.session_feed_reload_retry_at = None;
                    self.session_feed_failed_cursor = None;
                    self.canonical_metadata_lag = None;
                    self.pending_created_attach = None;
                    self.set_offline_attention(attention, Some(&summary))
                }
            },
            Err(TryRecvError::Empty) => false,
            Err(TryRecvError::Disconnected) => false,
        };
        if !self.session_feed.native_interaction_available() {
            self.drop_native_attachment(send::Dropped::Refused(send::NATIVE_UNAVAILABLE));
            if snapshot_applied || self.live_send.is_some() {
                self.teardown_live_send();
            }
        }
        let archive_cursor_changed = snapshot_applied && self.apply_pending_archive_cursor();
        let drained = self.session_feed.drain_command_errors();
        let command_error = self.present_command_errors(drained);
        let epoch = self.session_feed.applied_epoch();
        let canonical_base = self.diff_view.as_ref().and_then(|diff| {
            self.session_feed
                .applied_session(diff.session_id.as_deref()?)
                .filter(|row| row.profile == diff.profile)
                .and_then(|row| match row.workspace_repos.as_slice() {
                    [only] => only.base_branch_override.as_deref(),
                    _ => row.base_branch_override.as_deref(),
                })
        });
        let diff_changed = self
            .diff_view
            .as_mut()
            .is_some_and(|diff| diff.poll_base_save(epoch, canonical_base));
        if snapshot_applied {
            if let Some(id) = self
                .live_send
                .as_ref()
                .and_then(|live| live.session_id.clone())
                .filter(|id| {
                    self.get_instance(id)
                        .is_some_and(|instance| instance.is_unread())
                        && self.session_feed.can_submit(id)
                })
            {
                self.clear_unread_on_view(&id);
            }
        }
        // Apply bookkeeping even while a native send or Structured input owns
        // the next action. Present queued outcomes only after that owner settles.
        let promote_dialogs = promote_dialogs
            && self.runtime_dialog_surface_available()
            && !self.runtime_dialog_input_blocked();
        let outcomes_changed = self.apply_runtime_outcomes(promote_dialogs)
            | (promote_dialogs && self.promote_prompt_failure());
        let outcomes_changed =
            outcomes_changed | (promote_dialogs && self.resume_unblocked_refused_send());
        self.defer_runtime_dialogs = false;
        // A message that replaced the notice before it was dismissed puts it
        // back in the queue, to open again once that message is closed.
        let replaced = self
            .shown_autostart_notice
            .as_deref()
            .is_some_and(|notice| {
                self.info_dialog
                    .as_ref()
                    .is_none_or(|d| d.message() != notice)
            });
        if let Some(notice) = self.shown_autostart_notice.take_if(|_| replaced) {
            self.session_feed.queue_autostart_notice(notice);
        }
        // Opened only ahead of a draw, once the Daemon's list is up, and never
        // over another overlay or a structured view that owns the keys. It
        // closes only after all of it was drawn.
        let autostart_notice_shown = promote_dialogs
            && self.sidebar_source == SidebarSource::Daemon
            && !self.has_non_live_send_overlay()
            && !self
                .structured_preview
                .as_ref()
                .is_some_and(|view| view.is_active())
            && self
                .session_feed
                .take_autostart_notice()
                .is_some_and(|notice| {
                    self.info_dialog = Some(
                        crate::tui::dialogs::InfoDialog::sized_to_fit("Warning", &notice)
                            .with_scroll_mode(crate::tui::dialogs::ScrollMode::Top)
                            .requiring_read(),
                    );
                    self.shown_autostart_notice = Some(notice);
                    true
                });
        let pending_after =
            self.session_feed.any_pending() || self.pending_namespace_intent.is_some();
        updated
            || diagnostics_changed
            || autostart_notice_shown
            || command_error
            || diff_changed
            || archive_cursor_changed
            || outcomes_changed
            || pending_before != pending_after
    }

    pub(in crate::tui) fn apply_daemon_status_update(
        &mut self,
        row: &crate::daemon::SessionResponse,
    ) -> bool {
        let Some(status) = crate::session::Status::from_api_str(&row.status) else {
            return false;
        };
        let Some(instance) = self.instances.get_mut(&row.id) else {
            return false;
        };
        let mut changed = instance.status != status
            || instance.last_error.as_deref() != row.last_error.as_deref()
            || instance.last_error_evidence != row.last_error_evidence
            || instance.pane_dead_observed != row.pane_dead_observed;
        instance.status = status;
        match row.last_error.as_deref() {
            Some(error) => instance.last_error.set(error),
            None => instance.last_error.clear(),
        }
        instance.last_error_evidence = row.last_error_evidence;
        instance.pane_dead_observed = row.pane_dead_observed;
        if row.view != crate::session::View::Structured
            || row.archived_at.is_some()
            || row.trashed_at.is_some()
            || row.pending_approvals.is_empty()
        {
            changed |= self.structured_pending_approvals.remove(&row.id).is_some();
        } else if self.structured_pending_approvals.get(&row.id) != Some(&row.pending_approvals) {
            self.structured_pending_approvals
                .insert(row.id.clone(), row.pending_approvals.clone());
            changed = true;
        }
        if row.view == crate::session::View::Structured
            || row.archived_at.is_some()
            || row.trashed_at.is_some()
            || row.pending_approvals.is_empty()
        {
            self.integration_pending_approvals.remove(&row.id);
        } else if self.integration_pending_approvals.get(&row.id) != Some(&row.pending_approvals) {
            self.integration_pending_approvals
                .insert(row.id.clone(), row.pending_approvals.clone());
        }
        if row.view != crate::session::View::Structured
            || row.archived_at.is_some()
            || row.trashed_at.is_some()
            || row.subagents.is_empty()
        {
            changed |= self.structured_subagents.remove(&row.id).is_some();
        } else {
            let entry = (row.subagents.clone(), row.subagents_total);
            if self.structured_subagents.get(&row.id) != Some(&entry) {
                self.structured_subagents.insert(row.id.clone(), entry);
                changed = true;
            }
        }
        changed
    }
    /// Queue a structured approval response without blocking input handling.
    pub(super) fn resolve_structured_approval(
        &mut self,
        session_id: String,
        nonce: String,
        choice: crate::tui::dialogs::PermissionResponseChoice,
    ) {
        if let Some(blocked) = self.start_blocked(&session_id) {
            self.info_dialog = Some(InfoDialog::new("Respond Failed", &blocked.to_string()));
            return;
        }
        if self.get_instance(&session_id).is_none() {
            self.info_dialog = Some(InfoDialog::new(
                "Respond Failed",
                "The session is no longer available. The response was not sent.",
            ));
            return;
        }
        let decision = Self::approval_decision_wire(choice);
        self.remove_structured_pending_approval(&session_id, &nonce);
        self.structured_approval_poller.request_resolve(
            crate::tui::approval_poller::ApprovalRequest {
                session_id,
                nonce,
                decision,
            },
        );
    }

    /// Map a dialog choice to the ACP wire decision. Pure and standalone so a
    pub(super) fn approval_decision_wire(
        choice: crate::tui::dialogs::PermissionResponseChoice,
    ) -> crate::acp::protocol::ApprovalDecisionWire {
        use crate::acp::protocol::ApprovalDecisionWire;
        use crate::tui::dialogs::PermissionResponseChoice;
        match choice {
            PermissionResponseChoice::Allow => ApprovalDecisionWire::Allow,
            PermissionResponseChoice::AllowAlways => ApprovalDecisionWire::AllowAlways,
            PermissionResponseChoice::Deny => ApprovalDecisionWire::Deny,
        }
    }

    /// Apply completed structured approval requests without blocking the TUI.
    pub fn apply_structured_approval_results(&mut self) -> bool {
        use crate::tui::approval_poller::StructuredApprovalPoller;
        use std::sync::mpsc::TryRecvError;

        let mut changed = false;
        loop {
            match self.structured_approval_poller.try_recv_result() {
                Ok(result) => {
                    changed = true;
                    self.apply_structured_approval_result(result);
                }
                Err(TryRecvError::Empty) => return changed,
                Err(TryRecvError::Disconnected) => {
                    tracing::error!(
                        target: "tui.home",
                        "structured approval worker gone; respawning a fresh worker",
                    );
                    self.structured_approval_poller = StructuredApprovalPoller::new();
                    return true;
                }
            }
        }
    }

    fn remove_structured_pending_approval(&mut self, session_id: &str, nonce: &str) {
        let remove_empty = self
            .structured_pending_approvals
            .get_mut(session_id)
            .is_some_and(|approvals| {
                approvals.retain(|pending| pending.nonce != nonce);
                approvals.is_empty()
            });
        if remove_empty {
            self.structured_pending_approvals.remove(session_id);
        }
    }

    pub(super) fn apply_structured_approval_result(
        &mut self,
        result: crate::tui::approval_poller::ApprovalResult,
    ) {
        use crate::tui::approval_poller::ApprovalResolution;

        match result.resolution {
            // Success: the card is answered, so clear it. The optimistic removal in
            // `resolve_structured_approval` already did, but a poll tick may have re-added
            // the nonce between submit and apply.
            ApprovalResolution::Resolved => {
                self.remove_structured_pending_approval(&result.session_id, &result.nonce);
            }
            // Already resolved elsewhere (the dashboard, or the server's compare-and-set
            // lost the race): clear it and say so, matching the structured view's feedback
            // instead of dropping it silently. Guarded so it can't stomp an info dialog the
            // user is mid-read on.
            ApprovalResolution::Gone => {
                self.remove_structured_pending_approval(&result.session_id, &result.nonce);
                if self.info_dialog.is_none() {
                    self.info_dialog = Some(InfoDialog::new(
                        "Already Resolved",
                        "This approval was already answered elsewhere.",
                    ));
                }
            }
            // Transient failure: leave the card cleared and surface the error. The still
            // pending approval comes back on the next 1 Hz daemon poll, so there is no
            // manual re-insert coupled to request order.
            ApprovalResolution::Failed(error) => {
                if self.info_dialog.is_none() {
                    self.info_dialog = Some(InfoDialog::new(
                        "Respond Failed",
                        &format!("Failed to resolve approval: {error}"),
                    ));
                }
            }
        }
    }

    pub(super) fn auxiliary_presence_for_view(
        &self,
        instance: &Instance,
    ) -> crate::session::PanePresence {
        use crate::session::{AuxiliaryTarget, PanePresence};
        match &self.view_mode {
            ViewMode::Terminal => {
                let target = if instance.is_sandboxed()
                    && self.get_terminal_mode(&instance.id) == TerminalMode::Container
                {
                    AuxiliaryTarget::Container { index: 0 }
                } else {
                    AuxiliaryTarget::Host { index: 0 }
                };
                instance.auxiliary_presence(&target)
            }
            ViewMode::Tool(name) => instance.tool_presence(name),
            ViewMode::Structured => PanePresence::Unknown,
        }
    }
    pub(super) fn record_runtime_message(&mut self, message: String) {
        tracing::info!(target: "tui.runtime_outcome", message, "Runtime domain outcome");
        self.runtime_outcome_messages.push(message);
    }

    pub(super) fn record_purge_outcome(
        &mut self,
        id: &str,
        outcome: crate::daemon::PurgeOutcome,
        notes: &mut Vec<(String, String)>,
    ) {
        match outcome {
            crate::daemon::PurgeOutcome::Deleted {
                messages,
                cleanup_errors,
            } => {
                // A committed deletion needs no acknowledgement, and a modal here
                // can land under a permission or question dialog and swallow keys.
                // Its cleanup notes belong in the status line and the log.
                for message in messages {
                    tracing::info!(target: "tui.runtime_outcome", session = %id, message = %message, "Session deletion cleanup");
                    notes.push((id.to_owned(), message));
                }
                for error in cleanup_errors {
                    self.record_runtime_message(format!(
                        "{id}: Session deletion committed, but cleanup is incomplete: {error}"
                    ));
                }
            }
            crate::daemon::PurgeOutcome::Kept {
                messages,
                teardown_started,
            } => {
                self.record_runtime_message(format!(
                    "{id}: Session kept{}.",
                    if teardown_started {
                        " after runtime teardown began"
                    } else {
                        " without runtime teardown"
                    }
                ));
                for message in messages {
                    self.record_runtime_message(format!("{id}: {message}"));
                }
            }
        }
    }

    fn apply_runtime_outcomes(&mut self, promote_dialogs: bool) -> bool {
        use crate::daemon::{NamespaceOutcome, ReorderOutcome};
        use crate::tui::session_feed::{CommandFailure, SessionCommandOutcome};
        let row_outcomes = self.session_feed.drain_session_outcomes();
        let namespace = self.session_feed.drain_namespace_result();
        let mut changed = !row_outcomes.is_empty() || namespace.is_some();
        match self.session_feed.drain_workspace_ordering_result() {
            Some(Err(failure)) => {
                self.pending_order_change = None;
                self.flash_status(match failure {
                    crate::tui::session_feed::ViewWriteFailure::Refused(error) => {
                        format!("Order not saved: {error}")
                    }
                    crate::tui::session_feed::ViewWriteFailure::Unconfirmed(error) => format!(
                        "Order change unconfirmed ({error}); check the list before moving again"
                    ),
                });
                changed = true;
            }
            Some(Ok(crate::tui::session_feed::ViewWriteSettled::Applied(receipt))) => {
                if let Some(change) = self.pending_order_change.take() {
                    self.order_change_committed(change, &receipt);
                    changed = true;
                }
            }
            Some(Ok(crate::tui::session_feed::ViewWriteSettled::Superseded))
                if self.pending_order_change.take().is_some() =>
            {
                self.flash_status("The Daemon restarted before the order change showed");
                changed = true;
            }
            _ => {}
        }
        if let Some(result) = self.session_feed.drain_sidebar_view_result() {
            changed |= result.is_err();
            self.sidebar_view_settled(&result);
            // Snapshots applied while the write was pending were not shown or recorded, so
            // converge on the Daemon's value, which may carry another Client's change.
            changed |= self.converge_sidebar_view();
        }
        let mut purge_notes: Vec<(String, String)> = Vec::new();
        for (id, outcome) in row_outcomes {
            match outcome {
                SessionCommandOutcome::Trashed(receipt) => {
                    if self
                        .start_after_trash
                        .as_ref()
                        .is_some_and(|retry| retry.session_id == id)
                    {
                        if let Some(retry) = self.start_after_trash.take() {
                            if retry.epoch == receipt.cursor.epoch {
                                self.suggestions_feed.start_from(retry.key, retry.origin);
                            }
                        }
                    }
                    match receipt.outcome.relocation {
                        crate::daemon::TrashRelocationOutcome::Failed { reason } => {
                            self.record_runtime_message(format!("{id}: Session is in Trash, but its worktree relocation is incomplete: {reason}"));
                        }
                        crate::daemon::TrashRelocationOutcome::TeardownFailed { reason } => {
                            self.record_runtime_message(format!("{id}: Session is in Trash, but its tmux sessions could not be stopped: {reason}"));
                        }
                        crate::daemon::TrashRelocationOutcome::Relocated {
                            warning: Some(warning),
                        } => self.record_runtime_message(format!("{id}: {warning}")),
                        crate::daemon::TrashRelocationOutcome::Relocated { warning: None }
                        | crate::daemon::TrashRelocationOutcome::Skipped => {}
                    }
                }
                SessionCommandOutcome::Purged(receipt) => {
                    self.record_purge_outcome(&id, receipt.outcome, &mut purge_notes)
                }
                SessionCommandOutcome::Renamed(receipt) => {
                    for warning in receipt.outcome.warnings {
                        self.record_runtime_message(format!("{id}: {warning}"));
                    }
                }
                SessionCommandOutcome::WorktreeEdited(receipt) => {
                    for warning in receipt.outcome.warnings {
                        self.record_runtime_message(format!("{id}: {warning}"));
                    }
                }
                SessionCommandOutcome::ProjectAttached(receipt) => {
                    if self
                        .info_dialog
                        .as_ref()
                        .is_some_and(|dialog| dialog.title() == "Attaching Project")
                        && self.attach_project_progress.as_deref() == Some(&id)
                    {
                        self.attach_project_progress = None;
                        self.info_dialog = None;
                    }
                    let attached = receipt.outcome.attached;
                    self.record_runtime_message(format!(
                        "{id}: Attached '{}' at '{}' on branch '{}'{}{}.",
                        attached.name,
                        attached.worktree_path,
                        attached.branch,
                        if attached.branch_created {
                            " (new branch)"
                        } else {
                            " (existing branch)"
                        },
                        attached
                            .moved_to
                            .map(|path| format!("; session moved to '{path}'"))
                            .unwrap_or_default()
                    ));
                    for warning in receipt.outcome.warnings {
                        self.record_runtime_message(format!("{id}: {warning}"));
                    }
                    self.record_runtime_message(match receipt.outcome.worker {
                        crate::daemon::AttachedWorkerOutcome::Restarted => format!("{id}: The agent restarted and sees the attached project."),
                        crate::daemon::AttachedWorkerOutcome::NotRunning => format!("{id}: The stopped agent will see the project on its next start."),
                        crate::daemon::AttachedWorkerOutcome::RestartFailed { message } => format!("{id}: Project attachment committed, but the agent restart failed: {message}"),
                    });
                }
                SessionCommandOutcome::Restored(receipt) => match receipt.outcome {
                    crate::daemon::RestoreOutcome::Restored { warning } => {
                        if let Some(warning) = warning {
                            self.record_runtime_message(format!("{id}: {warning}"));
                        }
                        if self.selected_session.as_deref() == Some(id.as_str()) {
                            self.select_session_by_id(&id);
                        }
                    }
                    crate::daemon::RestoreOutcome::AlreadyRestored => self.record_runtime_message(
                        format!("{id}: already restored; canonical state retained"),
                    ),
                },
            }
        }
        if let Some(result) = namespace {
            let intent = self.pending_namespace_intent.take();
            match result {
                Err(
                    CommandFailure::Rejected(message)
                    | CommandFailure::RejectedWithReason(message)
                    | CommandFailure::CreateHookFailed(message),
                ) => {
                    if matches!(&intent, Some(NamespaceIntent::Reveal { .. })) {
                        self.retained_reveal = intent;
                        self.retained_reveal_dialog_pending = true;
                    }
                    self.record_runtime_message(format!("Namespace change rejected: {message}"))
                }
                Err(CommandFailure::Unknown(message)) => {
                    if matches!(&intent, Some(NamespaceIntent::Reveal { .. })) {
                        self.retained_reveal = intent;
                    }
                    self.pending_created_attach = None;
                    self.namespace_unknown_message = Some(message);
                    self.namespace_dialog_pending = true;
                }
                Ok(receipt) => match receipt.outcome {
                    NamespaceOutcome::Committed => match intent {
                        Some(intent @ NamespaceIntent::Reveal { .. }) => {
                            if let Err(error) = self.continue_reveal(intent) {
                                self.record_runtime_message(format!("Reveal cancelled: {error}"));
                            }
                        }
                        Some(NamespaceIntent::ProfileCreated(name)) => {
                            if let Err(error) = self.switch_profile(Some(name)) {
                                self.record_runtime_message(format!("Profile created, but changing the displayed profile failed: {error}"));
                            }
                        }
                        Some(NamespaceIntent::ProfileDeleted(name)) => {
                            self.rewire_after_profile_delete(&name);
                            self.show_profile_picker();
                        }
                        _ => {}
                    },
                    NamespaceOutcome::DeletedGroup(outcome) => {
                        if !outcome.group_removed {
                            self.record_runtime_message(
                                "The group remains in the canonical namespace.".to_owned(),
                            );
                        }
                        for session in outcome.sessions {
                            self.record_purge_outcome(
                                &session.id,
                                session.outcome,
                                &mut purge_notes,
                            );
                        }
                        for failure in outcome.failures {
                            self.record_runtime_message(format!(
                                "{}: {}",
                                failure.id, failure.message
                            ));
                        }
                    }
                    NamespaceOutcome::Reordered(outcome) => match outcome {
                        ReorderOutcome::Moved { destination } => {
                            let switch = match intent {
                                Some(NamespaceIntent::ReorderSession { id, switch }) => {
                                    self.follow_committed_reorder(&id, destination.as_ref());
                                    switch
                                }
                                Some(NamespaceIntent::ReorderGroup { switch }) => {
                                    self.rebuild_flat_items_keeping_cursor();
                                    self.update_selected();
                                    switch
                                }
                                _ => {
                                    self.rebuild_flat_items_keeping_cursor();
                                    self.update_selected();
                                    None
                                }
                            };
                            if let Some(change) = switch {
                                self.order_change_committed(change, &receipt.cursor);
                            }
                        }
                        ReorderOutcome::AtEdge => {}
                        ReorderOutcome::Stale => {
                            // Refresh is local and reports the stale move itself.
                            _ = self.refresh_after_stale_move();
                        }
                    },
                    NamespaceOutcome::ArchivedUnused(outcome) => self.unused_archived(outcome),
                },
            }
        }
        if !purge_notes.is_empty() {
            self.flash_status(purge_flash_text(&purge_notes));
            changed = true;
        }
        if promote_dialogs {
            changed |= self.promote_runtime_command_dialogs();
        }
        if promote_dialogs
            && !self.runtime_dialog_input_blocked()
            && !self.has_non_live_send_overlay()
            && !self.runtime_outcome_messages.is_empty()
        {
            let messages = std::mem::take(&mut self.runtime_outcome_messages);
            self.info_dialog = Some(InfoDialog::sized_to_fit(
                "Runtime change",
                &messages.join("\n"),
            ));
            changed = true;
        }
        changed
    }

    pub(super) fn open_namespace_indeterminate_dialog(&mut self) {
        self.namespace_dialog_pending = false;
        if !self.session_feed.namespace_indeterminate() {
            return;
        }
        let message = self
            .namespace_unknown_message
            .as_deref()
            .unwrap_or("The admitted namespace operation was interrupted.");
        self.confirm_dialog = Some(ConfirmDialog::new("Resolve Unknown Namespace Outcome", &format!("{message}\n\nReview the current canonical sessions, groups and profiles. Resolving acknowledges uncertainty; it does not retry the operation. Keep Blocked leaves the namespace quarantined. Reopen with Ctrl+K: Resolve unknown runtime change."), "resolve_namespace_indeterminate").buttons("Acknowledge", "Keep Blocked"));
    }

    /// Ask the draw pass to offer an unresolved outcome. The palette's Enter
    /// can be followed by another key in the same paste-aware burst; opening
    /// an unseen Unlock confirmation here would let that key submit it.
    pub(super) fn queue_next_indeterminate(&mut self) {
        if self.session_feed.namespace_indeterminate() {
            self.namespace_dialog_pending = true;
            return;
        }
        let Some((id, _)) = self.pending_indeterminate_queue.first() else {
            return;
        };
        let id = id.clone();
        self.runtime_command_prompts.retain(|queued| queued != &id);
        self.runtime_command_prompts.insert(0, id);
    }
}

/// One clause per distinct cleanup note, naming every session that raised it,
/// so a group delete cannot blur one session's cleanup into another's and no
/// note is dropped on the way to the status line.
pub(super) fn purge_flash_text(notes: &[(String, String)]) -> String {
    let mut grouped: Vec<(&str, Vec<&str>)> = Vec::new();
    for (id, message) in notes {
        match grouped.iter_mut().find(|(text, _)| *text == message) {
            Some((_, ids)) => ids.push(id),
            None => grouped.push((message, vec![id])),
        }
    }
    grouped
        .into_iter()
        .map(|(message, ids)| format!("{}: {message}", ids.join(", ")))
        .collect::<Vec<_>>()
        .join("; ")
}
