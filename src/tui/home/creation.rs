//! Creating a session: the request, its pending stub, and the cleanup a
//! cancel or a quit has to do.

use super::*;
use crate::tui::dialogs::{CreateHookFailedAction, DialogResult};

impl HomeView {
    /// `tool`, or the profile's first available tool when the dialog chose none (it ignores
    /// `session.default_tool`). The first listed agent when none is available.
    pub(super) fn tool_or_default(&self, tool: &str, profile: &str) -> String {
        let available = self.available_tools.for_profile(profile);
        crate::agents::resolve_default_tool(
            (!tool.is_empty()).then(|| tool.to_owned()),
            available.available_list(),
        )
        .unwrap_or_default()
    }

    /// Request session creation from the daemon. The stub is a display-only
    /// placeholder: the daemon provisions, runs the hooks, and commits the row,
    /// which then lands through the canonical feed.
    pub fn request_creation(
        &mut self,
        data: NewSessionData,
        trust_hooks: Option<bool>,
        trust_review: Option<crate::daemon::CreationTrustFingerprint>,
        skip_on_create: bool,
    ) {
        // The form shows its own refusal; only the recovery dialog keeps the request.
        let _ = self.submit_creation(CreationRequest {
            data,
            trust_hooks,
            trust_review,
            skip_on_create,
        });
    }

    pub(super) fn refuse_missing_creation_profile(&mut self, profile: &str) -> bool {
        if !self.session_feed.applied_profile_missing(profile) {
            return false;
        }
        self.info_dialog = Some(InfoDialog::sized_to_fit(
            "Profile Unavailable",
            &format!("Profile '{profile}' is no longer available. Choose another profile to create a session."),
        ));
        true
    }

    /// Sends `request` under a new stub, whose id is also the idempotency key, so a resubmit
    /// after a refusal is never answered with the refused attempt's replay.
    pub(super) fn submit_creation(
        &mut self,
        mut request: CreationRequest,
    ) -> Result<(), Box<CreationRequest>> {
        let data = &mut request.data;
        if self.pending_creation.is_some() {
            self.flash_status("A session is already being created");
            return Err(Box::new(request));
        }
        // The daemon owns the creation, so a disconnected runtime must refuse
        // before a placeholder claims a row that nothing will ever commit.
        if !self.session_feed.mutations_available() {
            self.new_dialog = None;
            self.info_dialog = Some(InfoDialog::sized_to_fit(
                "Cannot Create Session",
                "The local daemon is unavailable, so the session was not created.",
            ));
            return Err(Box::new(request));
        }
        let Some(origin_epoch) = self.session_feed.applied_epoch().map(str::to_owned) else {
            self.flash_status("Wait for the canonical runtime before creating a session");
            return Err(Box::new(request));
        };
        if self.refuse_missing_creation_profile(&data.profile) {
            return Err(Box::new(request));
        }
        // Pre-resolve the title with the same logic the daemon's builder runs,
        // so the placeholder and the committed row agree (otherwise an empty
        // title shows as the path basename here and a civilization name there).
        if data.title.is_empty() {
            let existing_titles: Vec<&str> = self
                .instances()
                .filter(|i| i.source_profile == data.profile)
                .map(|i| i.title.as_str())
                .collect();
            let existing_branches: Vec<&str> = self
                .instances()
                .filter(|i| i.source_profile == data.profile)
                .filter_map(|i| i.worktree_info.as_ref().map(|w| w.branch.as_str()))
                .collect();
            let taken_branches = crate::session::builder::collect_taken_branches_for_derived_dedupe(
                &existing_branches,
                &data.path,
                &data.extra_repo_paths,
                data.worktree_enabled,
                data.create_new_branch,
                data.scratch,
            );
            if let Ok(title) = crate::session::builder::resolve_title(
                &data.title,
                data.worktree_branch.as_deref(),
                data.worktree_enabled,
                &existing_titles,
                &taken_branches,
            ) {
                data.title = title;
            }
        }
        let stub_title = data.title.clone();
        let mut stub = Instance::new(&stub_title, &data.path);
        stub.tool = self.tool_or_default(&data.tool, &data.profile);
        stub.group_path = data.group.clone();
        stub.status = crate::session::Status::Creating;
        stub.yolo_mode = data.yolo_mode;
        stub.source_profile = data.profile.clone();
        // Set stub worktree_info so project-mode grouping works during creation.
        // The committed row replaces it once the daemon publishes the session.
        let stub_branch = data
            .worktree_branch
            .as_deref()
            .filter(|b| !b.is_empty())
            .map(ToString::to_string)
            .or_else(|| {
                data.worktree_enabled
                    .then(|| crate::session::builder::branch_name_from_title(&stub_title))
            });
        if let Some(branch) = stub_branch {
            stub.worktree_info = Some(crate::session::WorktreeInfo {
                branch,
                main_repo_path: data.path.clone(),
                managed_by_aoe: false,
                created_at: crate::time::Timestamp::now(),
                base_branch: data.base_branch.clone(),
            });
        }

        let stub_id = stub.id.clone();
        self.creating_stub_id = Some(stub_id.clone());
        self.instances.insert(stub_id.clone(), stub);
        self.rebuild_group_trees();
        self.creating_hook_progress.insert(
            stub_id.clone(),
            CreatingHookProgress {
                hook_output: Vec::new(),
                current_hook: None,
            },
        );
        self.rebuild_flat_items();
        if let Some(pos) = self
            .flat_items
            .iter()
            .position(|item| matches!(item, Item::Session { id, .. } if id == &stub_id))
        {
            self.cursor = pos;
            self.update_selected();
        }
        if let Some(dialog) = self.new_dialog.take() {
            dialog.remember_choices();
        }

        let mut body = wizard_create_body(
            &request.data,
            request.trust_hooks,
            request.trust_review.clone(),
        );
        body.idempotency_key = Some(stub_id.clone());
        body.skip_on_create = request.skip_on_create;
        if let Err(error) = self.session_feed.create_session(stub_id.clone(), body) {
            self.pending_creation = None;
            self.discard_creating_stub();
            self.info_dialog = Some(InfoDialog::sized_to_fit(
                "Creation Failed",
                &error.to_string(),
            ));
            return Err(Box::new(request));
        }
        self.pending_creation = Some(PendingCreation {
            request,
            daemon_id: None,
            request_key: stub_id,
            origin_epoch,
            cancel_requested: false,
            cancel_sent: false,
            outcome_unknown: false,
            confirmation: None,
            reload_retry_at: None,
        });
        Ok(())
    }

    /// Retry and Create without setup resubmit the kept request; Cancel drops it, as the
    /// daemon already rolled the failed attempt back. A resubmit refused before it is sent
    /// reopens the dialog with the same request, under the refusal's message.
    ///
    /// The daemon refuses a trust review that no longer matches, so a hook config changed
    /// since the refusal is reviewed again: without a prompt the request carries the new
    /// review, and with one the trust dialog takes over the kept request.
    pub(super) fn resolve_create_hook_failed(
        &mut self,
        result: DialogResult<CreateHookFailedAction>,
    ) {
        let DialogResult::Submit(action) = result else {
            if matches!(result, DialogResult::Cancel) {
                self.create_hook_failed = None;
            }
            return;
        };
        let Some((dialog, mut request)) = self.create_hook_failed.take() else {
            return;
        };
        request.skip_on_create = action == CreateHookFailedAction::CreateWithoutSetup;
        if let Some(review) = request.trust_review.as_ref() {
            match super::input::creation_trust_review(&request.data) {
                Ok((_, fingerprint)) if &fingerprint == review => {}
                Ok((trust, fingerprint)) if !trust.needs_prompt() => {
                    let decision = super::input::unprompted_trust_decision(&trust, fingerprint);
                    (request.trust_hooks, request.trust_review) = decision.into_request();
                }
                Ok(_) => {
                    let _ = self.review_creation_trust(request.data, request.skip_on_create);
                    self.pending_repo_trust_recovery = Some(dialog);
                    return;
                }
                // The daemon judges a review this process cannot rebuild.
                Err(error) => {
                    tracing::warn!(target: "tui.input", "Failed to review repo trust: {error:#}")
                }
            }
        }
        if let Err(request) = self.submit_creation(request) {
            self.create_hook_failed = Some((dialog, *request));
        }
    }

    pub(super) fn bind_in_flight_creation(&mut self, rows: &[crate::daemon::SessionResponse]) {
        let Some(pending) = self.pending_creation.as_mut() else {
            return;
        };
        if pending.confirmation.is_none() && pending.daemon_id.is_none() {
            if let Some(row) = rows
                .iter()
                .find(|row| row.idempotency_key.as_deref() == Some(pending.request_key.as_str()))
            {
                pending.daemon_id = Some(row.id.clone());
            }
        }
    }

    pub(super) fn reconcile_in_flight_creation(
        &mut self,
        rows: &[crate::daemon::SessionResponse],
    ) -> bool {
        self.bind_in_flight_creation(rows);
        let Some(pending) = self.pending_creation.as_ref() else {
            return false;
        };
        if pending.confirmation.is_some() {
            return false;
        }
        let Some(id) = pending
            .daemon_id
            .as_ref()
            .filter(|id| self.instances.contains_key(*id))
        else {
            return false;
        };
        let id = id.clone();
        self.hide_in_flight_reservation(&id);
        true
    }

    /// The daemon's session id for the creation this view is displaying.
    pub(super) fn in_flight_creation_id(&self) -> Option<&str> {
        self.pending_creation.as_ref()?.daemon_id.as_deref()
    }

    /// Drop the in-flight creation's own row from the sidebar. Deliberately not
    /// `remove_instance`: that records a deletion to persist, and this row is the
    /// daemon's, not one this view owns.
    fn hide_in_flight_reservation(&mut self, id: &str) {
        if self.instances.shift_remove(id).is_some() {
            self.rebuild_flat_items();
            match self.creating_stub_id.clone() {
                Some(stub) => self.select_session_by_id(&stub),
                None => self.update_selected(),
            }
        }
    }

    /// The command lane always keys the response by the original request key.
    fn creating_token(&self) -> Option<&str> {
        self.pending_creation
            .as_ref()
            .map(|pending| pending.request_key.as_str())
    }

    /// Remove the creating placeholder and its buffered progress. A creation
    /// whose id the daemon has not named yet stays pending, so its
    /// cancellation is still delivered once the id is known.
    fn discard_creating_stub(&mut self) {
        if let Some(stub_id) = self.creating_stub_id.take() {
            self.instances.shift_remove(&stub_id);
            self.creating_hook_progress.remove(&stub_id);
        }
        self.rebuild_group_trees();
        self.rebuild_flat_items();
        self.update_selected();
    }

    /// Ask the daemon to cancel the in-flight creation. The daemon finishes the
    /// phase in flight before rolling back, so the placeholder goes away now and
    /// no row appears unless the cancel arrived too late.
    pub fn cancel_creation(&mut self) {
        let Some(pending) = self.pending_creation.as_mut() else {
            self.new_dialog = None;
            return;
        };
        pending.cancel_requested = true;
        if let Some(id) = pending.daemon_id.clone().filter(|_| !pending.cancel_sent) {
            match self.session_feed.cancel_creation(id) {
                Ok(()) => pending.cancel_sent = true,
                Err(error) => {
                    tracing::warn!(target: "tui.home", %error, "creation cancellation was refused")
                }
            }
        }
        self.discard_creating_stub();
        self.new_dialog = None;
    }

    /// Bind the placeholder to the daemon's id and mirror the daemon's progress
    /// into its preview buffer. Idempotent: progress repeats until it settles.
    pub(super) fn apply_creation_progress(&mut self) -> bool {
        let Some(progress) = self.session_feed.drain_progress() else {
            return false;
        };
        let stub_id = self.creating_stub_id.clone();
        let mut changed = false;
        let mut deferred_cancel = None;
        let mut bound = None;
        {
            let Some(pending) = self.pending_creation.as_mut() else {
                return false;
            };
            let Some(entry) = progress.iter().find(|entry| match &pending.daemon_id {
                Some(id) => entry.session_id == *id,
                None => entry.request_key.as_deref() == Some(pending.request_key.as_str()),
            }) else {
                return false;
            };
            if pending.daemon_id.as_deref() != Some(entry.session_id.as_str()) {
                pending.daemon_id = Some(entry.session_id.clone());
                changed = true;
                bound = Some(entry.session_id.clone());
            }
            if pending.cancel_requested && !pending.cancel_sent {
                deferred_cancel = Some(entry.session_id.clone());
            }
            if let Some(buffer) = stub_id
                .as_ref()
                .and_then(|id| self.creating_hook_progress.get_mut(id))
            {
                let current = match &entry.command {
                    Some(command) => format!("{}: {}", phase_label(entry.phase), command),
                    None => phase_label(entry.phase).to_string(),
                };
                if buffer.current_hook.as_deref() != Some(current.as_str()) {
                    buffer.current_hook = Some(current);
                    changed = true;
                }
                if buffer.hook_output != entry.output {
                    buffer.hook_output.clone_from(&entry.output);
                    changed = true;
                }
            }
        }
        // The daemon's own reservation for this creation is now addressable, so
        // keep it out of the sidebar: the placeholder already represents it, and
        // two rows for one creation would double-render it.
        if let Some(id) = bound {
            self.hide_in_flight_reservation(&id);
        }
        // A cancellation asked for before the daemon named the creation lands
        // here, once it can be addressed.
        if let Some(id) = deferred_cancel {
            match self.session_feed.cancel_creation(id) {
                Ok(()) => self.pending_creation.as_mut().unwrap().cancel_sent = true,
                Err(error) => {
                    tracing::warn!(target: "tui.home", %error, "creation cancellation was refused")
                }
            }
        }
        changed
    }

    /// Attach only after an applied receipt or a current matching canonical row.
    pub fn apply_creation_results(&mut self) -> Option<String> {
        use crate::tui::session_feed::CommandFailure;
        let settled = self.session_feed.drain_creation_results();
        if let Some((stub_id, result)) = settled
            .into_iter()
            .find(|(token, _)| self.creating_token() == Some(token.as_str()))
        {
            match result {
                Ok(receipt) => {
                    let pending = self.pending_creation.as_mut()?;
                    pending.daemon_id = Some(receipt.outcome.id.clone());
                    pending.confirmation = Some(CreationConfirmation::Receipt(receipt));
                }
                Err(CommandFailure::Unknown(message)) => {
                    self.pending_creation.as_mut()?.outcome_unknown = true;
                    self.info_dialog = Some(InfoDialog::sized_to_fit(
                        "Creation outcome unknown",
                        &format!("{message}\nThe daemon may still be creating this session. Wait for its canonical row or cancel; do not submit a second creation yet."),
                    ));
                }
                Err(CommandFailure::CreateHookFailed(message)) => {
                    if let Some(pending) = self.settle_refused_creation(&stub_id) {
                        self.create_hook_failed =
                            Some((CreateHookFailedDialog::new(&message), pending.request));
                    }
                    return None;
                }
                Err(
                    CommandFailure::Rejected(message)
                    | CommandFailure::ContainerRemovalRequired(message)
                    | CommandFailure::ContainerLeaveRequired(message),
                ) => {
                    if self.settle_refused_creation(&stub_id).is_some() {
                        self.info_dialog =
                            Some(InfoDialog::sized_to_fit("Creation Failed", &message));
                    }
                    return None;
                }
            }
        }
        if !self.session_feed.current_snapshot_applied() {
            return None;
        }
        let pending = self.pending_creation.as_ref()?;
        if pending
            .reload_retry_at
            .is_some_and(|retry_at| std::time::Instant::now() < retry_at)
        {
            return None;
        }
        let receipt_confirmed = matches!(&pending.confirmation,
            Some(CreationConfirmation::Receipt(receipt))
                if self.session_feed.receipt_applied(&receipt.cursor));
        if !receipt_confirmed {
            if !pending.outcome_unknown && pending.confirmation.is_none() {
                return None;
            }
            let row = self
                .session_feed
                .applied_session(pending.daemon_id.as_deref()?)?;
            if row.idempotency_key.as_deref() != Some(pending.request_key.as_str())
                || matches!(row.status.as_str(), "Creating" | "Starting")
            {
                return None;
            }
            let row = row.clone();
            self.pending_creation.as_mut()?.confirmation =
                Some(CreationConfirmation::Canonical(row));
        }
        self.commit_created_session()
    }

    /// Drops a refused creation's stub. Returns its request unless the user had already
    /// cancelled, in which case the refusal is only flashed.
    fn settle_refused_creation(&mut self, stub_id: &str) -> Option<PendingCreation> {
        let pending = self.pending_creation.take()?;
        self.clear_creation_tracking(stub_id);
        self.rebuild_group_trees();
        self.rebuild_flat_items();
        self.update_selected();
        if pending.cancel_requested {
            self.flash_status("Creation was refused before commit");
            return None;
        }
        Some(pending)
    }

    fn clear_creation_tracking(&mut self, stub_id: &str) {
        self.creating_stub_id = None;
        self.pending_creation = None;
        self.instances.shift_remove(stub_id);
        self.creating_hook_progress.remove(stub_id);
    }

    /// Queues a notice, once per failure, when a session was created but its
    /// first prompt was not delivered. The tick path opens it.
    pub(super) fn announce_prompt_failure(&mut self, row: &crate::daemon::SessionResponse) {
        let Some(error) = &row.initial_prompt_error else {
            self.prompt_failures_announced.remove(&row.id);
            self.prompt_failure_queue.retain(|(id, _)| *id != row.id);
            return;
        };
        if !self.prompt_failures_announced.insert(row.id.clone()) || !self.prompt_failures_seeded {
            return;
        }
        let message = format!(
            "{} was created, but its first prompt was not delivered: {error}",
            row.title
        );
        self.prompt_failure_queue.push((row.id.clone(), message));
    }

    pub(super) fn reconnect_left_container_acknowledgements(&mut self) {
        // A dropped READ is harmless; a dropped WRITE receiver would erase an unseen
        // presentation after its worker commits. Keep pending and completed write obligations.
        self.left_containers_seeded = false;
        self.left_container_client = None;
        self.pending_left_container_seed = None;
        self.left_container_seed_retry_at = None;
    }

    /// Seed only from the feed's established client. Retry failed reads from the existing
    /// feed/tick path, never discovery or a second steady-state poller.
    pub(super) fn ensure_left_container_seed(&mut self) {
        if self.left_containers_seeded
            || self.pending_left_container_seed.is_some()
            || self.sidebar_source != crate::tui::session_feed::SidebarSource::Daemon
            || self
                .left_container_seed_retry_at
                .is_some_and(|at| std::time::Instant::now() < at)
        {
            return;
        }
        if let Some(client) = self.session_feed.connected_client() {
            self.request_left_container_seed(client);
        }
    }

    pub(super) fn request_left_container_seed(&mut self, client: crate::daemon::DaemonClient) {
        self.pending_left_container_seed = Some(crate::tui::worker::spawn_once(
            "aoe-left-container-seed",
            move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|error| error.to_string())?;
                runtime.block_on(async move {
                    let counts = client
                        .left_container_acknowledgements(crate::daemon::LeftContainerSurface::Tui)
                        .await
                        .map_err(|error| error.to_string())?;
                    Ok((client, counts))
                })
            },
        ));
    }

    pub(super) fn apply_left_container_seed(&mut self) -> bool {
        use std::sync::mpsc::TryRecvError;
        let Some(pending) = &self.pending_left_container_seed else {
            return false;
        };
        let result = match pending.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => Err("Acknowledgement worker stopped".into()),
        };
        self.pending_left_container_seed = None;
        match result {
            Ok((client, counts)) => {
                self.left_container_client = Some(client);
                for (id, count) in counts {
                    let saved = self.left_containers.entry(id).or_default();
                    *saved = (*saved).max(count);
                }
                self.left_containers_seeded = true;
                self.left_container_seed_retry_at = None;
            }
            Err(error) => {
                self.left_container_seed_retry_at =
                    Some(std::time::Instant::now() + std::time::Duration::from_secs(1));
                self.flash_status(format!(
                    "Could not read sandbox notice acknowledgements: {error}"
                ));
            }
        }
        true
    }

    /// Drain independently of input ownership or profile visibility. A successful write is
    /// not a displayed notice: the presentation obligation survives overlays and reconnects.
    pub(super) fn apply_left_container_ack(&mut self) -> bool {
        use std::sync::mpsc::TryRecvError;
        let Some(pending) = &self.pending_left_container_ack else {
            return false;
        };
        let result = match pending.result.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => Err("Acknowledgement worker stopped".into()),
        };
        let pending = self.pending_left_container_ack.take().unwrap();
        match result {
            Ok(None) => {
                self.left_container_queue
                    .retain(|(id, _, _)| *id != pending.id);
                self.left_container_ready
                    .retain(|(id, _, _)| *id != pending.id);
                return true;
            }
            Ok(Some(saved)) => {
                let count = self.left_containers.entry(pending.id.clone()).or_default();
                *count = (*count).max(saved.count);
                if saved.count > pending.count {
                    return true;
                }
            }
            Err(error) => {
                self.flash_status(format!(
                    "Sandbox notice acknowledgement was not saved: {error}"
                ));
            }
        }
        self.left_container_ready
            .push((pending.id, pending.count, pending.warning));
        true
    }

    /// Coalesce by occurrence, not text. Same-count canonical corrections update recovery
    /// instructions even while their write or presentation waits; N+1 remains independent.
    pub(super) fn announce_left_container(&mut self, row: &crate::daemon::SessionResponse) {
        let Some(warning) = &row.left_container else {
            self.left_container_queue.retain(|(id, _, _)| *id != row.id);
            self.left_container_ready.retain(|(id, _, _)| *id != row.id);
            if self
                .pending_left_container_ack
                .as_ref()
                .is_some_and(|pending| pending.id == row.id)
            {
                self.pending_left_container_ack = None;
            }
            return;
        };
        let count = row.left_container_count;
        if let Some(pending) = self
            .pending_left_container_ack
            .as_mut()
            .filter(|pending| pending.id == row.id && pending.count == count)
        {
            pending.warning.clone_from(warning);
            return;
        }
        if let Some((_, _, message)) = self
            .left_container_ready
            .iter_mut()
            .find(|(id, ready_count, _)| *id == row.id && *ready_count == count)
        {
            message.clone_from(warning);
            return;
        }
        let seen = self
            .left_containers
            .get(&row.id)
            .copied()
            .unwrap_or_default()
            .max(
                self.left_containers_presented
                    .get(&row.id)
                    .copied()
                    .unwrap_or_default(),
            );
        if count <= seen {
            self.left_container_queue.retain(|(id, _, _)| *id != row.id);
            return;
        }
        if self
            .pending_left_container_ack
            .as_ref()
            .is_some_and(|pending| pending.id == row.id && pending.count > count)
        {
            return;
        }
        if let Some((_, queued_count, message)) = self
            .left_container_queue
            .iter_mut()
            .find(|(id, _, _)| *id == row.id)
        {
            if count >= *queued_count {
                *queued_count = count;
                message.clone_from(warning);
            }
        } else {
            self.left_container_queue
                .push((row.id.clone(), count, warning.clone()));
        }
    }

    /// Only the tick path may promote: a key waking the pre-input pass has not seen the modal.
    pub(super) fn promote_left_container(&mut self) -> bool {
        if !self.left_containers_seeded
            || self.live_send.is_some()
            || self.info_dialog.is_some()
            || self.confirm_dialog.is_some()
            || self.has_non_live_send_overlay()
            || self
                .structured_preview
                .as_ref()
                .is_some_and(|view| view.is_active())
            || self.structured_preview_pending
            || self.pending_native_attachment.is_some()
            || self.pending_legacy_tool_preparation.is_some()
            || self.pending_plugin_page.is_some()
        {
            return false;
        }
        self.left_container_ready.retain(|(id, count, _)| {
            *count >= self.left_containers.get(id).copied().unwrap_or_default()
                && *count
                    > self
                        .left_containers_presented
                        .get(id)
                        .copied()
                        .unwrap_or_default()
        });
        if let Some(at) = self
            .left_container_ready
            .iter()
            .position(|(id, _, _)| self.get_instance(id).is_some())
        {
            let (id, count, warning) = self.left_container_ready.remove(at);
            let title = self.get_instance(&id).unwrap().title.clone();
            self.left_containers_presented
                .entry(id)
                .and_modify(|shown| *shown = (*shown).max(count))
                .or_insert(count);
            self.info_dialog = Some(InfoDialog::sized_to_fit(
                "Sandbox Container Left Behind",
                &format!("{title}: {warning}"),
            ));
            return true;
        }
        self.left_container_queue.retain(|(id, count, _)| {
            *count
                > self
                    .left_containers
                    .get(id)
                    .copied()
                    .unwrap_or_default()
                    .max(
                        self.left_containers_presented
                            .get(id)
                            .copied()
                            .unwrap_or_default(),
                    )
        });
        if self.pending_left_container_ack.is_some() {
            return false;
        }
        let Some(at) = self
            .left_container_queue
            .iter()
            .position(|(id, _, _)| self.get_instance(id).is_some())
        else {
            return false;
        };
        let Some(client) = self.left_container_client.clone() else {
            return false;
        };
        let (id, count, warning) = self.left_container_queue.remove(at);
        let session_id = id.clone();
        let result = crate::tui::worker::spawn_once("aoe-left-container-ack", move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| error.to_string())?;
            runtime.block_on(async move {
                match client
                    .acknowledge_left_container(
                        &session_id,
                        crate::daemon::LeftContainerSurface::Tui,
                        count,
                    )
                    .await
                {
                    Ok(saved) => Ok(Some(saved)),
                    Err(crate::daemon::DaemonClientError::Status { status, .. })
                        if status == reqwest::StatusCode::NOT_FOUND =>
                    {
                        Ok(None)
                    }
                    Err(error) => Err(error.to_string()),
                }
            })
        });
        self.pending_left_container_ack = Some(PendingLeftContainerAck {
            id,
            count,
            warning,
            result,
        });
        false
    }

    /// Opens the oldest queued prompt failure when no other dialog is open,
    /// offering to copy the retained prompt. True when one opened.
    pub(super) fn promote_prompt_failure(&mut self) -> bool {
        if self.prompt_failure_queue.is_empty()
            || self.info_dialog.is_some()
            || self.confirm_dialog.is_some()
            || self.has_non_live_send_overlay()
        {
            return false;
        }
        let (id, mut message) = self.prompt_failure_queue.remove(0);
        // A Session started from a suggestion holds no turn locally, so the
        // prompt comes from the item's link, the same one the web dashboard copies.
        let prompt = self
            .get_instance(&id)
            .and_then(|i| i.pending_initial_turn.as_ref())
            .map(|turn| turn.text.clone())
            .or_else(|| self.suggestions_feed.started_prompt(&id));
        match prompt {
            Some(text) => {
                message.push_str("\n\nCopy the prompt, then attach the session and paste it.");
                self.undelivered_prompt = Some(text);
                self.confirm_dialog = Some(
                    ConfirmDialog::new("Prompt not delivered", &message, "copy_undelivered_prompt")
                        .neutral()
                        .buttons("Copy prompt", "Close"),
                );
            }
            None => {
                message.push_str("\n\nAttach the session and type the prompt again.");
                self.info_dialog = Some(InfoDialog::sized_to_fit("Prompt not delivered", &message));
            }
        }
        true
    }

    fn commit_created_session(&mut self) -> Option<String> {
        // During the synchronous load the committed row must not be hidden as a reservation.
        let mut pending = self.pending_creation.take()?;
        let row = match pending.confirmation.as_ref()? {
            CreationConfirmation::Receipt(receipt) => &receipt.outcome,
            CreationConfirmation::Canonical(row) => row,
        };
        crate::tui::dialogs::remember_launch(
            &pending.request.data.tool,
            &pending.request.data.path,
        );
        let loaded = if self
            .active_profile
            .as_deref()
            .is_some_and(|active| active != row.profile)
        {
            self.switch_profile(Some(row.profile.clone()))
        } else {
            self.reload();
            Ok(())
        };
        let failure = match loaded {
            Err(error) => Some(format!(
                "The daemon created the session in profile {}, but its local view could not load: {error}",
                row.profile,
            )),
            Ok(()) if self.get_instance(&row.id).is_none() => Some(
                "The session is committed but not visible yet; its profile will be retried before attaching.".into(),
            ),
            Ok(()) => None,
        };
        if let Some(message) = failure {
            self.info_dialog = Some(InfoDialog::sized_to_fit("Session created", &message));
            pending.reload_retry_at =
                Some(std::time::Instant::now() + std::time::Duration::from_secs(5));
            self.pending_creation = Some(pending);
            return None;
        }
        if let Some(origin) = self
            .get_instance(&row.id)
            .and_then(|i| i.suggestion.clone())
        {
            self.suggestions_feed
                .link_started(&(origin.provider_id, origin.id), &row.id);
        }
        self.clear_creation_tracking(&pending.request_key);
        self.rebuild_group_trees();
        self.rebuild_flat_items();
        self.new_dialog = None;
        if pending.cancel_requested {
            self.flash_status("Creation had already committed; cancellation was too late");
            return None;
        }
        if !row.warnings.is_empty() {
            self.info_dialog = Some(InfoDialog::sized_to_fit(
                "Session warnings",
                &format!(
                    "Session was created, but setup emitted warnings:\n\n{}",
                    row.warnings.join("\n\n")
                ),
            ));
        }
        match self.reveal_session(&row.id, true) {
            Ok(_) => self.take_created_attach(),
            Err(error) => {
                self.record_runtime_message(format!(
                    "Session created; reveal not admitted: {error}"
                ));
                None
            }
        }
    }

    /// Clear the placeholder only after bounded cancellation admission at quit.
    pub(in crate::tui) async fn cleanup_pending_creation(&mut self) {
        let Some(pending) = self.pending_creation.as_ref() else {
            return;
        };
        match self
            .session_feed
            .cancel_creation_at_quit(
                &pending.request_key,
                pending.daemon_id.as_deref(),
                &pending.origin_epoch,
            )
            .await
        {
            Ok(_) => {}
            Err(
                crate::tui::session_feed::CommandFailure::Rejected(error)
                | crate::tui::session_feed::CommandFailure::CreateHookFailed(error)
                | crate::tui::session_feed::CommandFailure::ContainerRemovalRequired(error)
                | crate::tui::session_feed::CommandFailure::ContainerLeaveRequired(error),
            ) => {
                tracing::warn!(target: "tui.home", %error, "creation cancellation at quit was refused");
            }
            Err(crate::tui::session_feed::CommandFailure::Unknown(error)) => {
                tracing::warn!(target: "tui.home", %error, "creation cancellation at quit is unconfirmed");
            }
        }
        self.discard_creating_stub();
    }

    /// Check if there's a pending creation operation
    pub fn is_creation_pending(&self) -> bool {
        self.pending_creation.is_some()
    }

    /// Check if the currently selected session is the in-flight creating stub
    pub fn is_creating_stub_selected(&self) -> bool {
        match (&self.creating_stub_id, &self.selected_session) {
            (Some(stub_id), Some(selected)) => stub_id == selected,
            _ => false,
        }
    }

    /// Show a confirmation dialog warning that a session is being created.
    pub fn show_quit_during_creation_confirm(&mut self) {
        self.confirm_dialog = Some(ConfirmDialog::new(
            "Session Creating",
            "A session is still being created. Quit anyway? AoE requests cancellation and waits briefly for acknowledgement. The daemon finishes the current phase before rollback.",
            "quit_during_creation",
        ));
    }

    /// Whether `q` on the home screen should confirm before quitting.
    pub fn confirm_before_quit(&self) -> bool {
        self.confirm_before_quit
    }

    /// Show the "quit aoe?" confirmation, with a "don't warn me again"
    /// checkbox that flips `confirm_before_quit` off when ticked (#1569).
    pub fn show_quit_confirm(&mut self) {
        self.confirm_dialog = Some(
            self.confirm_by_repeating(
                crate::tui::home::bindings::ActionId::Quit,
                "Quit Agent of Empires",
                "Quit? Your sessions persist in the background.",
                "quit",
            )
            .neutral()
            .offering_dont_ask_again(),
        );
    }

    /// Persist `confirm_before_quit = false` and update the cached flag so
    /// the quit confirmation stops appearing. Called when the user ticks
    /// "don't warn me again" in the quit dialog.
    pub(in crate::tui) fn disable_confirm_before_quit(&mut self) {
        self.confirm_before_quit = false;
        if let Err(e) = update_config(|config| {
            config.session.confirm_before_quit = false;
        }) {
            tracing::warn!(target: "tui.home", "Failed to save config: {e}");
        }
    }

    /// Persist the "don't warn me again" opt-out for whichever confirm
    /// offered the checkbox. Both call sites (keyboard and click) route
    /// through this so the two paths can't disagree about which confirms
    /// are opt-out-able. Actions without a checkbox never reach it.
    pub(in crate::tui) fn apply_confirm_dont_ask_again(&mut self, action: &str) {
        match action {
            "quit" => self.disable_confirm_before_quit(),
            // Written globally, matching the quit opt-out. A profile that overrides
            // confirm_delete = true keeps prompting; that override is cleared from the
            // settings pane.
            "trash_session" => {
                if let Err(e) = update_config(|config| {
                    config.session.confirm_delete = false;
                }) {
                    tracing::warn!(target: "tui.home", "Failed to save config: {e}");
                }
            }
            _ => {}
        }
    }
}

/// Wizard output as the daemon's create request. `trust_hooks` carries the
/// user's decision; approval is valid only with the fingerprint that the
/// daemon recomputed for the exact configuration shown in the review.
pub(super) fn wizard_create_body(
    data: &NewSessionData,
    trust_hooks: Option<bool>,
    trust_review: Option<crate::daemon::CreationTrustFingerprint>,
) -> crate::daemon::CreateSessionBody {
    // The Daemon gives a Structured fork its source's sandbox. `true` only keeps the fork off
    // the host when the source is gone by now.
    let structured_fork = matches!(
        data.fork_seed,
        Some(crate::session::ForkSeed::Structured { .. })
    );
    crate::daemon::CreateSessionBody {
        title: Some(data.title.clone()),
        title_typed: data.title_typed,
        size: None,
        path: data.path.clone(),
        tool: data.tool.clone(),
        group: data.group.clone(),
        yolo_mode: data.yolo_mode,
        worktree_enabled: data.worktree_enabled,
        worktree_branch: data.worktree_branch.clone(),
        create_new_branch: data.create_new_branch,
        base_branch: data.base_branch.clone(),
        sandbox: (!structured_fork || data.sandbox).then_some(data.sandbox),
        extra_args: data.extra_args.clone(),
        sandbox_image: (!structured_fork && !data.sandbox_image.is_empty())
            .then(|| data.sandbox_image.clone()),
        pull_latest_image: false,
        extra_env: data.extra_env.clone(),
        hook_env: data.hook_env.clone(),
        extra_repo_paths: data.extra_repo_paths.clone(),
        workspace: data.workspace,
        // The dialog collects one base for the whole session; per-repo bases
        // are a CLI and web-wizard input for now (#3329).
        repo_bases: Vec::new(),
        command_override: data.command_override.clone(),
        custom_instruction: None,
        initial_prompt: data.initial_prompt.clone(),
        issue_text: data.issue_text.clone(),
        suggestion: data.suggestion.clone(),
        profile: Some(data.profile.clone()),
        // The dialog resolved this against the selected Agent's default view, so it is
        // the view the user saw in the toggle.
        view: Some(if data.structured {
            crate::session::View::Structured
        } else {
            crate::session::View::Terminal
        }),
        agent_name: None,
        agent_model: None,
        agent_effort: None,
        scratch: data.scratch,
        trust_hooks,
        trust_review,
        skip_on_create: false,
        import_acp_session_id: None,
        // The wizard resolved the parent's provider conversation id; the daemon
        // rebuilds the seed from it and re-checks fork capability, choosing the
        // structured or terminal shape from the requested view.
        fork_from: match &data.fork_seed {
            Some(crate::session::ForkSeed::Structured {
                parent_acp_session_id,
                ..
            }) => Some(parent_acp_session_id.clone()),
            Some(crate::session::ForkSeed::Terminal { parent, .. }) => {
                Some(parent.session_id.clone())
            }
            None => None,
        },
        fork_session_id: None,
        callback_url: None,
        idempotency_key: None,
        retry_origin: None,
        parent_session_id: None,
        mcp_access: Some(data.mcp_access).filter(|level| !level.is_inherit()),
        cli: None,
    }
}

/// Human label for a creation phase, shown beside the running hook command.
fn phase_label(phase: crate::daemon::CreationPhase) -> &'static str {
    use crate::daemon::CreationPhase;
    match phase {
        CreationPhase::Reserving => "Reserving",
        CreationPhase::Provisioning => "Preparing",
        CreationPhase::CreateHooks => "Running setup hooks",
        CreationPhase::LaunchHooks => "Running launch hooks",
    }
}

impl HomeView {
    /// Place the cursor for an archive toggle once the snapshot shows the row
    /// actually sank or rose. Returns whether the placement ran.
    pub(super) fn apply_pending_archive_cursor(&mut self) -> bool {
        let Some(pending) = self.pending_archive_cursor.take() else {
            return false;
        };
        let settled = self
            .instances
            .get(&pending.id)
            .is_some_and(|inst| inst.is_archived() == pending.archived);
        if !settled {
            // The snapshot predates the change; the next one carries it.
            self.pending_archive_cursor = Some(pending);
            return false;
        }
        self.rebuild_flat_items();
        if !pending.archived {
            self.select_session_by_id(&pending.id);
            if self.selected_session.as_deref() != Some(pending.id.as_str()) {
                // A reload frame can move the cursor off the row before it is
                // visible again; keep the intent and settle on the next
                // snapshot so the preview follows the row back.
                self.pending_archive_cursor = Some(pending);
                return false;
            }
            return true;
        }
        // Advance to the next session rather than following the archived row into
        // the Archived section: archiving reads as "I'm done with this one".
        match pending.successor {
            Some(next) => {
                self.select_session_by_id(&next);
            }
            None => self.clear_selection_off_archived_row(),
        }
        true
    }

    /// Leave no selection on a row that just sank into the Archived section: a
    /// session row already parked there must not become the selection, and the
    /// heading itself resolves to nothing.
    fn clear_selection_off_archived_row(&mut self) {
        self.cursor = self.cursor.min(self.flat_items.len().saturating_sub(1));
        let live = match self.flat_items.get(self.cursor) {
            Some(Item::Session { id, .. }) => self
                .instances
                .get(id)
                .is_some_and(|inst| !inst.is_archived()),
            _ => false,
        };
        if live {
            self.update_selected();
        } else {
            self.selected_session = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aoe_daemon_client::McpAccess;

    #[test]
    fn the_create_body_carries_a_chosen_level_and_leaves_inherit_unset() {
        for (level, expected) in [
            (McpAccess::Inherit, None),
            (McpAccess::Tree, Some(McpAccess::Tree)),
            (McpAccess::Profile, Some(McpAccess::Profile)),
            (McpAccess::Full, Some(McpAccess::Full)),
        ] {
            let data = NewSessionData {
                mcp_access: level,
                ..NewSessionData::default()
            };
            let body = wizard_create_body(&data, None, None);
            assert_eq!(body.mcp_access, expected, "{level:?}");
        }
    }
}
