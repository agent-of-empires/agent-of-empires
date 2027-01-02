//! Sending a message or a permission response to the selected session.

use super::*;
use crate::server::session_service::TerminalPromptBlocker;

const AGENT_BLOCKED: &str = "The agent has a dialog open. Your message was kept as a draft. \
    Dismiss the dialog in the terminal, then resend your message.";

/// Why a send is refused when native interaction ends before delivery.
pub(super) const NATIVE_UNAVAILABLE: &str = "Native interaction is unavailable.";
/// Why a send is refused when its row is gone before delivery.
pub(super) const SESSION_GONE: &str = "Session disappeared before the message could be sent.";
/// Why a send is refused when its row is trashed before delivery.
pub(super) const TRASH_READ_ONLY: &str = "Trash sessions are read-only";
/// Why a send is refused when a dialog the person didn't open takes the screen. That dialog
/// stays, so this only shows if it was already gone.
pub(super) const SEND_INTERRUPTED: &str = "The send was interrupted before delivery.";

/// Why a pending native preparation is dropped. A send that the person's own action superseded
/// (another row, view, mode, profile or dialog, Esc, or another action) keeps its text as that
/// session's draft, which the next send dialog for it pre-fills, and nothing is shown. Only a
/// refusal reopens the send dialog.
pub(super) enum Dropped {
    Superseded,
    Refused(&'static str),
}

pub(super) const UNREADABLE_REPLY_CONFIG: &str = "AoE could not read its configuration, so it does not know which keys to send. Nothing was sent. Fix the config file, then try again.";

/// Map a decision to its agent-defined keystroke sequence. Pure and
/// tmux-free so the choice-to-field mapping is unit-testable without a
/// real pane; `execute_permission_response` is the only caller.
pub(super) fn permission_response_tokens<'a>(
    response: &crate::agents::PermissionResponse<'a>,
    choice: crate::tui::dialogs::PermissionResponseChoice,
) -> Option<&'a [crate::agents::KeyToken<'a>]> {
    use crate::tui::dialogs::PermissionResponseChoice::*;
    match choice {
        Allow => Some(response.allow),
        AllowAlways => response.allow_always,
        Deny => Some(response.deny),
    }
}

/// Check the target pane once. Waiting for readiness would freeze the TUI.
fn deliver_to_live_pane(
    inst: &crate::session::Instance,
    tmux: &crate::tmux::Session,
    is_agent: bool,
    message: &str,
    delay: u64,
    pinned_pane: Option<&crate::daemon::AgentPaneIdentity>,
) -> Result<(), String> {
    let failed = |e: anyhow::Error| format!("Failed to send message: {e}");
    let resolved;
    let pane = match pinned_pane {
        Some(pane) => pane.pane_id.as_str(),
        None => {
            resolved = tmux
                .live_pane_target_with_deadline(&crate::tmux::TmuxCommandDeadline::new())
                .map_err(failed)?;
            &resolved
        }
    };
    let receipt = tmux.observe_input_pane(pane).map_err(failed)?;
    if is_agent {
        let markers = inst.blocked_markers();
        let input = if markers.is_empty() {
            inst.input_line_in(tmux, pane, &crate::tmux::TmuxCommandDeadline::new())
        } else {
            let capture = tmux.try_capture_pane_in(pane, 0).map_err(|error| {
                if inst.has_input_line_rule() {
                    crate::tmux::InputLine::UNREADABLE_MESSAGE.to_string()
                } else {
                    failed(error)
                }
            })?;
            let screen = crate::tmux::utils::strip_ansi(&capture);
            if TerminalPromptBlocker::declared(&markers, &screen).is_some() {
                return Err(AGENT_BLOCKED.to_string());
            }
            inst.input_line_of(&capture)
        };
        match input {
            crate::tmux::InputLine::Draft => {
                return Err(crate::tmux::InputLine::BUSY_MESSAGE.to_string())
            }
            crate::tmux::InputLine::Unreadable => {
                return Err(crate::tmux::InputLine::UNREADABLE_MESSAGE.to_string())
            }
            _ => {}
        }
    }
    #[cfg(test)]
    crate::tmux::test_helpers::after_input_check(pane);
    if let Some(pinned) = pinned_pane {
        tmux.send_keys_to_agent_pane(pinned, &receipt, message, delay)
    } else {
        crate::tmux::Session::send_keys_to_observed_pane(&receipt, message, delay, || {})
    }
    .map_err(failed)
}

impl HomeView {
    pub(in crate::tui) fn keep_operation_retry_draft(
        &mut self,
        id: String,
        text: String,
        reason: &str,
    ) {
        use crate::tui::dialogs::{InfoDialog, ScrollMode};

        self.info_dialog = Some(
            InfoDialog::sized_to_fit(
                "Operation Retry Not Sent",
                &format!(
                    "{reason}\nWhen Retry is available, reopen it to edit and submit explicitly.\n\nUnsent input (read-only copy):\n\n{text}"
                ),
            )
            .with_scroll_mode(ScrollMode::Top),
        );
        self.operation_retry_drafts.insert(id, text);
    }

    pub(in crate::tui) fn operation_retry_expected(&self, id: &str) -> Option<&str> {
        if !self.session_feed.current_observation_applied() || !self.session_feed.can_submit(id) {
            return None;
        }
        self.session_feed
            .applied_session(id)
            .and_then(|row| row.recovery.as_ref())
            .filter(|recovery| recovery.actions.retry_operation)
            .and_then(|recovery| recovery.observe_expected.as_deref())
    }

    pub fn set_instance_status(&mut self, id: &str, status: crate::session::Status) {
        self.mutate_instance(id, |inst| inst.status = status);
    }

    /// Mark a user interaction.
    ///
    /// The daemon stamps the canonical access time; gestures never save a
    /// local row/group mirror, including gestures that unsink a row.
    pub fn stamp_last_accessed(&mut self, id: &str) {
        // A session with a change in flight is stamped by that change's own
        // commit, so a second stamp is both redundant and refused by the
        // per-session command queue.
        if self.session_feed.has_pending(id) || self.session_feed.has_queued(id) {
            return;
        }
        if let Err(error) = self
            .session_feed
            .submit(id.to_owned(), crate::daemon::SessionMutation::Access)
        {
            tracing::warn!(target: "tui.home", session_id = %id, %error, "access request refused");
        }
    }

    /// Why the session's agent must not start or take input, if it is archived or trashed.
    pub(super) fn start_blocked(&self, session_id: &str) -> Option<crate::session::StartBlocked> {
        self.get_instance(session_id)?.ensure_startable().err()
    }

    /// Take the target the next message should be delivered to.
    pub(in crate::tui) fn take_send_target(&mut self) -> live_send::LiveSendTarget {
        std::mem::replace(
            &mut self.pending_send_target,
            live_send::LiveSendTarget::Agent,
        )
    }

    /// The Session title, without exposing an internal id when the row is gone.
    pub(super) fn send_title(&self, session_id: &str) -> String {
        self.get_instance(session_id)
            .map(|instance| instance.title.clone())
            .or_else(|| {
                self.session_feed
                    .applied_session(session_id)
                    .map(|row| row.title.clone())
            })
            .unwrap_or_else(|| "the Session".to_owned())
    }

    /// Shows why a send was refused before or at delivery, keeping its text for the dialog that
    /// reopens, in a send dialog already open for the session, and as the session's draft. A
    /// dialog already on screen stays, and dismissing it reopens the send.
    pub(super) fn refuse_send(
        &mut self,
        session_id: &str,
        target: live_send::LiveSendTarget,
        title: &str,
        message: &str,
        refusal: &str,
    ) {
        let refusal = if refusal.trim_end_matches('.') == NATIVE_UNAVAILABLE.trim_end_matches('.') {
            let destination = if matches!(&target, live_send::LiveSendTarget::Agent) {
                "agent"
            } else {
                "terminal"
            };
            format!(
                "Your message to {title} was not sent: aoe cannot type into the {destination} right now."
            )
        } else {
            refusal.to_owned()
        };
        let refusal = refusal.as_str();
        if self.defer_runtime_dialogs
            || !self.runtime_dialog_surface_available()
            || self.runtime_dialog_input_blocked()
            || !self.deferred_refusal_dialog.is_empty()
            || self.confirm_dialog.is_some()
        {
            // Refusal diagnostics survive even if a later snapshot removes the draft's row.
            if !self
                .deferred_refusal_dialog
                .iter()
                .any(|(id, queued_target, reason)| {
                    id == session_id && queued_target == &target && reason == refusal
                })
            {
                self.deferred_refusal_dialog.push((
                    session_id.to_owned(),
                    target.clone(),
                    refusal.to_owned(),
                ));
            }
            if !self.defer_runtime_dialogs {
                self.promote_deferred_refusal();
            }
        } else if self.info_dialog.is_none() {
            self.info_dialog = Some(InfoDialog::sized_to_fit("Send Failed", refusal));
        }
        // The draft keeps the text if this refusal is never dismissed or another replaces it. A
        // trashed row keeps none, nor does one purged since; the snapshot holds a live row the
        // profile filter hides.
        let live = match self.get_instance(session_id) {
            Some(inst) => !inst.is_trashed(),
            None => self
                .session_feed
                .applied_session(session_id)
                .is_some_and(|row| row.trashed_at.is_none()),
        };
        if live {
            self.merge_into_open_send_dialog(session_id, &target, message);
            self.send_drafts
                .insert((session_id.to_owned(), target.clone()), message.to_owned());
        }
        self.refused_send = Some((
            session_id.to_owned(),
            target,
            title.to_owned(),
            message.to_owned(),
            refusal.to_owned(),
        ));
    }

    /// Keeps the text of a send dropped before delivery: a refusal reopens its dialog, and a
    /// superseded send becomes the session's draft for that target, and also goes into the send
    /// dialog already open for it. An open dialog that already holds typed text gets the old
    /// text on the line above it, so neither is lost and the cursor stays put.
    pub(super) fn keep_unsent(
        &mut self,
        session_id: &str,
        target: live_send::LiveSendTarget,
        message: &str,
        why: Dropped,
    ) {
        match why {
            Dropped::Refused(refusal) => {
                let title = self.send_title(session_id);
                self.refuse_send(session_id, target, &title, message, refusal);
            }
            Dropped::Superseded => {
                self.merge_into_open_send_dialog(session_id, &target, message);
                // The draft outlives the open dialog, so closing it with Esc keeps the text.
                self.send_drafts
                    .insert((session_id.to_owned(), target), message.to_owned());
            }
        }
    }

    /// Puts `message` into the send dialog open for this session and target, if any. An empty
    /// dialog takes it; typed text gets it on the line above, with the cursor kept.
    fn merge_into_open_send_dialog(
        &mut self,
        session_id: &str,
        target: &live_send::LiveSendTarget,
        message: &str,
    ) {
        let open_for_it = matches!(&self.pending_message, Some(MessageIntent::Send(id)) if id == session_id)
            && &self.pending_send_target == target;
        match self.send_message_dialog.as_mut() {
            Some(dialog) if open_for_it && dialog.is_empty() => dialog.handle_paste(message),
            Some(dialog) if open_for_it => dialog.prepend_line(message),
            _ => {}
        }
    }

    /// Opens the send dialog for a session, pre-filled with its draft for `target` and then, on
    /// the next line, `paste`.
    pub(super) fn open_send_dialog_for(
        &mut self,
        session_id: String,
        title: &str,
        target: live_send::LiveSendTarget,
        paste: Option<&str>,
    ) {
        let label = live_send::format_target_label(title, &target);
        let mut dialog = crate::tui::dialogs::SendMessageDialog::new(&label);
        let draft = self.send_drafts.get(&(session_id.clone(), target.clone()));
        let text = match (draft, paste.filter(|text| !text.is_empty())) {
            (Some(draft), Some(paste)) => format!("{draft}\n{paste}"),
            (Some(draft), None) => draft.clone(),
            (None, paste) => paste.unwrap_or_default().to_owned(),
        };
        if !text.is_empty() {
            dialog.handle_paste(&text);
        }
        self.pending_message = Some(MessageIntent::Send(session_id));
        self.pending_send_target = target;
        self.send_message_dialog = Some(dialog);
    }

    /// Closes the info dialog, then reopens a send it refused at delivery with the same text,
    /// unless its row is trashed: that row is read-only, so the refusal is the end. A send
    /// dialog opened behind the refusal stays as it is; the refused text is the session's draft.
    pub(super) fn dismiss_info_dialog(&mut self) {
        if let Some(dialog) = self.info_dialog.take() {
            if self.shown_autostart_notice.as_deref() == Some(dialog.message()) {
                self.shown_autostart_notice = None;
            }
        }
        self.attach_project_progress = None;
        self.attach_project_failed = false;
        if !self.deferred_refusal_dialog.is_empty() {
            return;
        }
        // Do not promote unseen runtime confirmations while dispatching a key:
        // another key in the same paste-aware burst can arrive before drawing.
        self.reopen_refused_send();
    }

    pub(super) fn promote_deferred_refusal(&mut self) -> bool {
        // A takeover hides Home. Do not install an unseen modal, or cover another
        // visible modal whose mouse or keyboard handler may own input.
        if !self.runtime_dialog_surface_available()
            || self.runtime_dialog_input_blocked()
            || self.has_non_live_send_overlay()
        {
            return false;
        }
        if !self.deferred_refusal_dialog.is_empty() {
            let refusal = std::mem::take(&mut self.deferred_refusal_dialog)
                .into_iter()
                .map(|(_, _, reason)| reason)
                .collect::<Vec<_>>()
                .join("\n\n");
            self.info_dialog = Some(InfoDialog::sized_to_fit("Send Failed", &refusal));
            true
        } else {
            false
        }
    }

    pub(super) fn refused_send_belongs_to(&self, id: &str) -> bool {
        self.refused_send
            .as_ref()
            .is_some_and(|(owner, ..)| owner == id)
    }

    /// Keep a refused send as a draft only when its own quarantine was dismissed.
    /// A different row's resolution cannot consume the reopening record.
    pub(super) fn cancel_indeterminate_resolution(&mut self, resolving: bool) {
        let id = self.pending_indeterminate_resolution.take();
        if resolving
            && id
                .as_deref()
                .is_some_and(|id| self.refused_send_belongs_to(id))
        {
            self.keep_refused_send_as_draft();
        }
    }

    pub(super) fn keep_refused_send_as_draft(&mut self) {
        // Explicit Keep Blocked discards only this reopening record, not its
        // retained draft or any independently queued refusal diagnostic.
        if let Some((session_id, target, title, _, _)) = self.refused_send.take() {
            if self.send_drafts.contains_key(&(session_id, target)) {
                self.flash_status(format!(
                    "Your message to {title} wasn't sent; it's kept as a draft."
                ));
            }
        }
    }

    pub(super) fn reopen_refused_send(&mut self) {
        if self.runtime_dialog_input_blocked()
            || !self.deferred_refusal_dialog.is_empty()
            || self.info_dialog.is_some()
            || self.session_feed.namespace_blocked()
            || self.namespace_dialog_pending
            || self.retained_reveal_dialog_pending
            || !self.runtime_command_prompts.is_empty()
            || !self.runtime_command_diagnostics.is_empty()
            || !self.runtime_outcome_messages.is_empty()
            || !self.prompt_failure_queue.is_empty()
        {
            return;
        }
        if let Some(dialog) = &self.confirm_dialog {
            // Namespace and reveal confirmations, like a Session quarantine,
            // are not a decision to discard this unrelated reopening record.
            if self.pending_indeterminate_resolution.is_none()
                && !matches!(
                    dialog.action(),
                    "resolve_namespace_indeterminate" | "resume_reveal"
                )
            {
                self.keep_refused_send_as_draft();
            }
            return;
        }
        if self.refused_send.as_ref().is_some_and(|(id, ..)| {
            self.pending_indeterminate_queue
                .iter()
                .any(|(queued, _)| queued == id)
        }) {
            // A failed Unlock still leaves this row quarantined. Preserve the
            // reopening record until its own successful Unlock or explicit Keep.
            return;
        }
        if let Some((session_id, target, title, message, _)) = self.refused_send.take() {
            if self
                .get_instance(&session_id)
                .is_some_and(|inst| inst.is_trashed())
            {
                return;
            }
            if self.send_message_dialog.is_some() {
                // A dialog open for this session already holds the text: the refusal put it into
                // one open before it, and one opened since is pre-filled from the draft.
                let for_it = matches!(&self.pending_message, Some(MessageIntent::Send(id)) if id == &session_id)
                    && self.pending_send_target == target;
                if !for_it {
                    self.flash_status(format!("Kept your message as a draft for {title}."));
                }
                return;
            }
            // A direct dismissal or Unlock can run after navigation, just as
            // the draw path can. Don't open another row's composer when its
            // exact text is already safe. A vanished row may have no draft.
            if self.selected_session.as_deref() != Some(session_id.as_str())
                && self.send_drafts.get(&(session_id.clone(), target.clone())) == Some(&message)
            {
                self.flash_status(format!(
                    "Your message to {title} wasn't sent; it's kept as a draft."
                ));
                return;
            }
            let label = live_send::format_target_label(&title, &target);
            self.pending_message = Some(MessageIntent::Send(session_id));
            self.pending_send_target = target;
            let mut dialog = crate::tui::dialogs::SendMessageDialog::new(&label);
            dialog.handle_paste(&message);
            self.send_message_dialog = Some(dialog);
        }
    }

    /// Deliver a queued message to a pane the daemon has confirmed ready.
    pub(in crate::tui) fn finish_send(
        &mut self,
        session_id: &str,
        tmux_name: &str,
        target: live_send::LiveSendTarget,
        message: &str,
        lease: &crate::tui::session_feed::NativeLease,
        recovery: Option<&crate::tui::session_feed::RecoveryPane>,
    ) {
        if !lease.is_valid() || !self.session_feed.native_interaction_available() {
            let why = if lease.is_valid() || lease.revoked() {
                Dropped::Refused(NATIVE_UNAVAILABLE)
            } else {
                Dropped::Superseded
            };
            self.keep_unsent(session_id, target, message, why);
            return;
        }
        // An archived or trashed agent takes no input, even with a live pane
        // (#4118). The runtime refuses the prepare that produced the receipt,
        // so this keeps the refusal on the delivery path itself; the row it
        // reads is the runtime's committed snapshot.
        if matches!(target, live_send::LiveSendTarget::Agent) {
            if let Some(blocked) = self.start_blocked(session_id) {
                let title = self.send_title(session_id);
                self.refuse_send(session_id, target, &title, message, &blocked.to_string());
                return;
            }
        }
        let Some(inst) = self.get_instance(session_id).cloned() else {
            let title = self.send_title(session_id);
            self.refuse_send(session_id, target, &title, message, SESSION_GONE);
            return;
        };
        // A recovered Send keeps the daemon's exact pane through the draft check and Enter.
        let tmux_session = crate::tmux::Session::from_name(tmux_name);
        // Agent gets a tool-specific Enter delay so paste-burst-aware
        // agents (e.g. Codex) don't swallow the final Enter. Shells in
        // the paired terminal panes don't need the delay.
        let delay = match &target {
            live_send::LiveSendTarget::Agent => inst.send_keys_enter_delay(),
            live_send::LiveSendTarget::Terminal
            | live_send::LiveSendTarget::ContainerTerminal
            | live_send::LiveSendTarget::Tool(_)
            | live_send::LiveSendTarget::Page(_) => 0,
        };
        // Rechecks the stored row and keeps a CLI or TUI archive out until the keys land.
        let _input_lock = match &target {
            live_send::LiveSendTarget::Agent => {
                match inst.lock_for_input(recovery.map(|r| r.generation)) {
                    Ok(lock) => Some(lock),
                    Err(e) => {
                        let refusal =
                            match e.downcast_ref::<crate::session::LifecycleReservationError>() {
                                Some(crate::session::LifecycleReservationError::Superseded) => {
                                    "The agent changed before the message was sent. Try again."
                                        .to_string()
                                }
                                _ => e.to_string(),
                            };
                        self.refuse_send(session_id, target, &inst.title, message, &refusal);
                        return;
                    }
                }
            }
            _ => None,
        };
        if let Err(refusal) = deliver_to_live_pane(
            &inst,
            &tmux_session,
            matches!(target, live_send::LiveSendTarget::Agent),
            message,
            delay,
            recovery.map(|r| &r.identity),
        ) {
            self.refuse_send(session_id, target, &inst.title, message, &refusal);
            return;
        }
        self.stamp_last_accessed(session_id);
    }

    /// Send the tmux keystrokes for a permission-prompt decision straight
    /// to the selected session's agent pane. No pane-readiness wait like
    /// `execute_send_message` performs: this action only makes sense
    /// against an already-live pane showing a prompt, so there is nothing
    /// to revive.
    pub fn execute_permission_response(
        &mut self,
        session_id: &str,
        choice: crate::tui::dialogs::PermissionResponseChoice,
    ) {
        if !self.session_feed.native_interaction_available() {
            self.info_dialog = Some(InfoDialog::new(
                "Respond Failed",
                "Native interaction is unavailable.",
            ));
            return;
        }
        if let Some(blocked) = self.start_blocked(session_id) {
            self.info_dialog = Some(InfoDialog::new("Respond Failed", &blocked.to_string()));
            return;
        }
        let Some(inst) = self.get_instance(session_id) else {
            return;
        };
        if inst.is_structured() {
            return;
        }
        if inst.reply_config_unreadable() {
            self.info_dialog = Some(InfoDialog::new("Respond Failed", UNREADABLE_REPLY_CONFIG));
            return;
        }
        let Some(response) = inst
            .quick_response_agent()
            .and_then(|a| a.permission_response)
        else {
            return;
        };
        let Some(tokens) = permission_response_tokens(&response, choice) else {
            return;
        };
        let tmux_session = match crate::tmux::Session::new(&inst.id, &inst.title) {
            Ok(s) => s,
            Err(e) => {
                self.info_dialog = Some(InfoDialog::new(
                    "Respond Failed",
                    &format!("Failed to resolve session: {}", e),
                ));
                return;
            }
        };
        let _input_lock = match inst.lock_for_input(None) {
            Ok(lock) => lock,
            Err(error) => {
                self.info_dialog = Some(InfoDialog::new("Respond Failed", &error.to_string()));
                return;
            }
        };
        if let Err(e) = tmux_session.send_key_tokens(tokens) {
            self.info_dialog = Some(InfoDialog::new(
                "Respond Failed",
                &format!("Failed to send response: {}", e),
            ));
        }
    }

    pub(super) fn execute_declared_permission_response(
        &mut self,
        session_id: &str,
        choice: crate::tui::dialogs::PermissionResponseChoice,
        agent: &crate::plugin::agent_integration::DeclaredAgent,
    ) {
        if !self.session_feed.native_interaction_available() {
            self.info_dialog = Some(InfoDialog::new(
                "Respond Failed",
                "Native interaction is unavailable.",
            ));
            return;
        }
        if let Some(blocked) = self.start_blocked(session_id) {
            self.info_dialog = Some(InfoDialog::new("Respond Failed", &blocked.to_string()));
            return;
        }
        let Some(inst) = self.get_instance(session_id) else {
            self.info_dialog = Some(InfoDialog::new(
                "Respond Failed",
                "Session no longer exists.",
            ));
            return;
        };
        if inst.is_structured()
            || crate::plugin::agent_integration::replies_configured(inst)
            || !inst
                .reply_declaration()
                .is_some_and(|current| current.same_identity(agent))
        {
            self.info_dialog = Some(InfoDialog::new(
                "Response Not Sent",
                "The agent declaration changed or no longer permits this response.",
            ));
            return;
        }
        let tmux = match crate::tmux::Session::new(&inst.id, &inst.title) {
            Ok(session) => session,
            Err(error) => {
                self.info_dialog = Some(InfoDialog::new("Respond Failed", &error.to_string()));
                return;
            }
        };
        let _input_lock = match inst.lock_for_input(None) {
            Ok(lock) => lock,
            Err(error) => {
                self.info_dialog = Some(InfoDialog::new("Respond Failed", &error.to_string()));
                return;
            }
        };
        let result = agent
            .while_current(|| {
                agent.with_definition(|definition| {
                    let response = definition.permission_response?;
                    let tokens = permission_response_tokens(&response, choice)?;
                    Some(tmux.send_key_tokens(tokens))
                })
            })
            .flatten()
            .flatten();
        match result {
            Some(Ok(())) => {}
            Some(Err(error)) => {
                self.info_dialog = Some(InfoDialog::new("Respond Failed", &error.to_string()));
            }
            None => {
                self.info_dialog = Some(InfoDialog::new(
                    "Response Not Sent",
                    "The agent declaration changed or no longer permits this response.",
                ));
            }
        }
    }
}

#[cfg(test)]
mod permission_response_tokens_tests {
    use super::*;
    use crate::agents::{KeyToken, PermissionResponse};
    use crate::tui::dialogs::PermissionResponseChoice;

    #[test]
    fn maps_each_choice_to_its_own_field() {
        let response = PermissionResponse {
            allow: &[KeyToken::Literal("1")],
            allow_always: Some(&[KeyToken::Literal("2")]),
            deny: &[KeyToken::Literal("3")],
        };
        assert_eq!(
            permission_response_tokens(&response, PermissionResponseChoice::Allow),
            Some(response.allow)
        );
        assert_eq!(
            permission_response_tokens(&response, PermissionResponseChoice::AllowAlways),
            response.allow_always
        );
        assert_eq!(
            permission_response_tokens(&response, PermissionResponseChoice::Deny),
            Some(response.deny)
        );
        let without_always = PermissionResponse {
            allow_always: None,
            ..response
        };
        assert_eq!(
            permission_response_tokens(&without_always, PermissionResponseChoice::AllowAlways),
            None
        );
    }
}

#[cfg(all(test, unix))]
mod deliver_to_live_pane_tests {
    use super::*;
    use crate::tmux::test_helpers::{
        on_input_checked, on_text_typed, only_pane_id, split_pane, TmuxTestSession,
    };

    fn pane_shows(pane: &str, text: &str) -> bool {
        crate::tmux::tmux_command()
            .args(["capture-pane", "-p", "-t", pane])
            .output()
            .is_ok_and(|out| String::from_utf8_lossy(&out.stdout).contains(text))
    }

    /// The pane's screen; a failed capture fails the test rather than reading as nothing typed.
    fn captured(pane: &str) -> String {
        let out = crate::tmux::tmux_command()
            .args(["capture-pane", "-p", "-t", pane])
            .output()
            .expect("capture-pane");
        assert!(
            out.status.success(),
            "capture {pane}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// Whether any session on the server lists `pane`.
    fn pane_listed(pane: &str) -> bool {
        let out = crate::tmux::tmux_command()
            .args(["list-panes", "-a", "-F", "#{pane_id}"])
            .output()
            .expect("list-panes");
        assert!(
            out.status.success(),
            "list-panes: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .any(|line| line == pane)
    }

    fn lines_of(pane: &str) -> Vec<String> {
        captured(pane)
            .lines()
            .map(|line| line.trim().to_string())
            .collect()
    }

    fn start_cat(session: &TmuxTestSession) {
        let mut args: Vec<String> = ["new-session", "-d", "-s", session.name(), "sh", "-c"]
            .map(String::from)
            .into();
        args.push("exec cat".into());
        crate::tmux::utils::append_pane_base_index_args(&mut args, session.name());
        assert!(crate::tmux::tmux_command()
            .args(args)
            .status()
            .unwrap()
            .success());
    }

    fn wait_for(case: &str, what: &str, done: impl Fn() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !done() {
            assert!(std::time::Instant::now() < deadline, "{case}: {what}");
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }

    #[test]
    #[serial_test::serial]
    fn blocked_agent_refuses_input_until_the_dialog_clears() {
        crate::tmux::test_helpers::require_tmux!();
        let _home = crate::session::test_support::isolate_app_dir();
        let _registry = crate::server::test_support::install_blocked_marker_plugin();
        let session = TmuxTestSession::new("blocked_send");
        start_cat(&session);
        let pane = split_pane(
            session.name(),
            "stty -echo; echo 'ask anything'; echo 'Reached the concurrent session limit'; \
             exec cat",
        );
        crate::tmux::test_helpers::wait_for_pane_command(&pane, "cat");
        wait_for("blocked", "missing dialog", || {
            pane_shows(&pane, "Reached the concurrent session limit")
        });
        let mut inst = crate::session::Instance::new("blocked-send", "/tmp");
        inst.tool = "blocked-helper".into();
        inst.command = "blocked-helper".into();
        let tmux = crate::tmux::Session::from_name(session.name());
        let identity = crate::tmux::test_helpers::observe_test_agent(session.name(), &pane);
        let error =
            deliver_to_live_pane(&inst, &tmux, true, "tui-check", 0, Some(&identity)).unwrap_err();
        assert_eq!(error, AGENT_BLOCKED);
        let input = crate::tmux::InputPane::Resolved(&pane);
        input.send_literal("dismiss\n").unwrap();
        wait_for("blocked", "missing answer", || pane_shows(&pane, "dismiss"));
        assert!(!captured(&pane).contains("tui-check"));
        input.send_literal("\x1b[2J\x1b[Hask anything\n").unwrap();
        wait_for("dismiss", "dialog did not clear", || {
            captured(&pane).trim() == "ask anything"
        });
        deliver_to_live_pane(&inst, &tmux, true, "tui-check", 0, Some(&identity)).unwrap();
        wait_for("retry", "message not delivered", || {
            pane_shows(&pane, "tui-check")
        });
        assert_eq!(captured(&pane).matches("tui-check").count(), 1);
    }

    #[test]
    fn recovered_send_uses_the_receipt_pane_instead_of_the_default_target() {
        crate::tmux::test_helpers::require_tmux!();
        let session = TmuxTestSession::new("recovered_send");
        start_cat(&session);
        let first = only_pane_id(session.name());
        let pinned = split_pane(session.name(), "exec cat");
        crate::tmux::test_helpers::wait_for_pane_command(&pinned, "cat");
        let inst = crate::session::Instance::new("recovered-send", "/tmp");
        let tmux = crate::tmux::Session::from_name(session.name());
        let identity = crate::tmux::test_helpers::observe_test_agent(session.name(), &pinned);

        deliver_to_live_pane(&inst, &tmux, true, "original", 0, Some(&identity)).unwrap();
        wait_for("receipt pane", "input not delivered", || {
            pane_shows(&pinned, "original")
        });
        let pane = pinned.clone();
        crate::tmux::test_helpers::on_input_checked(&pinned, move || {
            assert!(crate::tmux::tmux_command()
                .args(["respawn-pane", "-k", "-t", &pane, "exec cat"])
                .status()
                .unwrap()
                .success());
            crate::tmux::test_helpers::wait_for_pane_command(&pane, "cat");
        });
        let error = deliver_to_live_pane(&inst, &tmux, true, "wrong-process", 0, Some(&identity))
            .unwrap_err();
        assert!(error.contains("confirmed agent process changed"), "{error}");
        crate::tmux::InputPane::Resolved(&pinned)
            .send_literal("same-pane-fence")
            .unwrap();
        wait_for("replacement", "replacement never echoed the fence", || {
            pane_shows(&pinned, "same-pane-fence")
        });
        assert!(!pane_shows(&pinned, "wrong-process"));
        assert!(crate::tmux::tmux_command()
            .args(["kill-pane", "-t", &pinned])
            .status()
            .unwrap()
            .success());
        assert_eq!(only_pane_id(session.name()), first);
        assert!(
            deliver_to_live_pane(&inst, &tmux, true, "replacement", 0, Some(&identity)).is_err()
        );
        let remaining = captured(&first);
        assert!(!remaining.contains("original") && !remaining.contains("replacement"));
    }

    /// The keys reach the pane the draft check read, or fail, even when the live target moves
    /// to another pane between the check and the send, or the checked pane moves to another
    /// session.
    #[test]
    fn a_send_types_into_the_pane_it_checked() {
        if !crate::tmux::is_tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        #[derive(Clone, Copy, PartialEq)]
        enum Then {
            /// The pin is dropped after the check.
            Unpin,
            /// The checked pane is killed as well.
            Kill,
            /// The checked pane is moved into another session after the check.
            Move,
            /// The checked pane is moved into another session after its text is typed.
            MoveBeforeEnter,
        }
        for (case, then) in [
            ("unpinned", Then::Unpin),
            ("killed", Then::Kill),
            ("moved", Then::Move),
            ("moved-before-enter", Then::MoveBeforeEnter),
        ] {
            let session = TmuxTestSession::new("tui_send");
            start_cat(&session);
            let other = TmuxTestSession::new("tui_send_other");
            start_cat(&other);
            let first = only_pane_id(session.name());
            let checked = split_pane(session.name(), "exec cat");
            let dir = tempfile::tempdir().unwrap();
            let pin = crate::tmux::vt::register_live_target_for_test(
                session.name(),
                dir.path(),
                &checked,
            );
            let move_pane = {
                let (pane, to) = (checked.clone(), format!("={}:", other.name()));
                move || {
                    assert!(crate::tmux::tmux_command()
                        .args(["join-pane", "-d", "-s", &pane, "-t", &to])
                        .status()
                        .unwrap()
                        .success());
                }
            };
            let target = checked.clone();
            on_input_checked(&checked, move || {
                drop(pin);
                match then {
                    Then::Kill => assert!(crate::tmux::tmux_command()
                        .args(["kill-pane", "-t", &target])
                        .status()
                        .unwrap()
                        .success()),
                    Then::Move => move_pane(),
                    Then::MoveBeforeEnter => on_text_typed(&target, move_pane),
                    Then::Unpin => {}
                }
            });
            let inst = crate::session::Instance::new("tui-send", "/tmp");
            let tmux = crate::tmux::Session::from_name(session.name());

            let sent = deliver_to_live_pane(&inst, &tmux, true, "hello", 0, None);

            match then {
                Then::Unpin => {
                    assert_eq!(sent, Ok(()), "{case}");
                    wait_for(case, "never typed", || pane_shows(&checked, "hello"));
                }
                Then::Kill => {
                    assert!(sent.is_err(), "{case}: {sent:?}");
                    assert!(!pane_listed(&checked), "{case}: still there");
                }
                Then::Move => {
                    assert!(sent.is_err(), "{case}: {sent:?}");
                    assert!(
                        !captured(&checked).contains("hello"),
                        "{case}: typed after the move"
                    );
                }
                Then::MoveBeforeEnter => {
                    let err = sent.expect_err(case);
                    assert!(
                        err.contains("did not submit") && err.contains(&checked),
                        "{case}: {err}"
                    );
                    wait_for(case, "never typed", || pane_shows(&checked, "hello"));
                    // cat echoes a line twice once it is submitted: the tty echo and its own
                    // output. The sentinel's two lines prove any Enter of ours was handled.
                    assert!(crate::tmux::tmux_command()
                        .args(["send-keys", "-t", &checked, "-l", "sentinel"])
                        .status()
                        .unwrap()
                        .success());
                    assert!(crate::tmux::tmux_command()
                        .args(["send-keys", "-t", &checked, "Enter"])
                        .status()
                        .unwrap()
                        .success());
                    wait_for(case, "sentinel never submitted", || {
                        lines_of(&checked)
                            .iter()
                            .filter(|line| line.ends_with("sentinel"))
                            .count()
                            == 2
                    });
                    let lines = lines_of(&checked);
                    assert!(
                        !lines.iter().any(|line| line == "hello"),
                        "{case}: Enter was sent: {lines:?}"
                    );
                    assert_eq!(
                        lines.iter().filter(|line| *line == "hellosentinel").count(),
                        2,
                        "{case}: {lines:?}"
                    );
                }
            }
            assert!(
                !captured(&first).contains("hello"),
                "{case}: typed into the other pane"
            );
        }
    }
}
