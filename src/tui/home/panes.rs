//! Bringing a session's tmux panes up: terminal, container terminal, and
//! tool panes.

use super::*;

/// Which pane a native preparation targets: the session's own agent pane, or
/// one of its auxiliary panes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::tui) enum NativePane {
    Agent,
    Auxiliary(crate::session::AuxiliaryTarget),
}

/// What to do once the daemon confirms the prepared pane is ready. Previewing,
/// attaching, entering live send and delivering a message share one preparation, so the
/// continuation travels with it instead of blocking the UI thread.
pub(in crate::tui) enum PaneIntent {
    Preview,
    Attach,
    LiveSend(crate::tui::home::live_send::LiveSendTarget),
    /// Live send by a click, which must not start the pane.
    Focus(crate::tui::home::live_send::LiveSendTarget),
    Send {
        message: String,
        target: crate::tui::home::live_send::LiveSendTarget,
    },
}

impl PaneIntent {
    /// Whether the pane must run already: a click starts nothing.
    fn only_if_running(&self) -> bool {
        matches!(self, Self::Focus(_))
    }
}

impl NativePane {
    /// The auxiliary target a live-send target prepares, if it is one.
    fn for_live_send(target: &crate::tui::home::live_send::LiveSendTarget) -> anyhow::Result<Self> {
        use crate::tui::home::live_send::LiveSendTarget;
        Ok(match target {
            LiveSendTarget::Agent => Self::Agent,
            LiveSendTarget::Terminal => {
                Self::Auxiliary(crate::session::AuxiliaryTarget::Host { index: 0 })
            }
            LiveSendTarget::ContainerTerminal => {
                Self::Auxiliary(crate::session::AuxiliaryTarget::Container { index: 0 })
            }
            LiveSendTarget::Tool(tool_name) => {
                Self::Auxiliary(crate::session::AuxiliaryTarget::Tool {
                    tool_name: tool_name.clone(),
                })
            }
            LiveSendTarget::Page(_) => anyhow::bail!("A plugin page is not a session's pane"),
        })
    }
}

pub(super) struct PendingLegacyToolPreparation {
    id: String,
    pane: NativePane,
    size: Option<(u16, u16)>,
    intent: PaneIntent,
    adoption: crate::session::LegacyToolAdoption,
    profile_filter: Option<String>,
    view_mode: ViewMode,
    terminal_mode: TerminalMode,
}

pub(super) struct PendingNativeAttachment {
    id: String,
    pane: NativePane,
    profile_filter: Option<String>,
    source_profile: String,
    view_mode: ViewMode,
    terminal_mode: TerminalMode,
    pub(super) intent: PaneIntent,
    size: Option<(u16, u16)>,
    /// What `preparation` asked for. An intent that differs waits for it to settle and asks again.
    only_if_running: bool,
    preparation: crate::tui::session_feed::NativePreparation,
    checking_recovery: bool,
}

impl HomeView {
    pub(in crate::tui) fn prepare_native_attachment(
        &mut self,
        id: &str,
        pane: NativePane,
        size: Option<(u16, u16)>,
        intent: PaneIntent,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.get_instance(id).is_some_and(|inst| !inst.is_trashed()),
            "Trash sessions are read-only"
        );
        self.reconcile_native_attachment();
        if let Some(pending) = self.pending_native_attachment.as_mut() {
            if pending.id == id
                && pending.pane == pane
                && matches!(
                    (&pending.intent, &intent),
                    (PaneIntent::Preview, _)
                        | (
                            PaneIntent::LiveSend(_) | PaneIntent::Focus(_),
                            PaneIntent::LiveSend(_) | PaneIntent::Focus(_)
                        )
                )
            {
                // Enter or the second click of a double-click continues the same daemon
                // preparation; the row fence would refuse a second command.
                pending.intent = intent;
                pending.size = size;
                return Ok(());
            }
        }
        self.cancel_native_attachment();
        anyhow::ensure!(
            self.selected_session.as_deref() == Some(id),
            "Session is no longer selected"
        );
        if let NativePane::Auxiliary(crate::session::AuxiliaryTarget::Tool { tool_name }) = &pane {
            let row = self
                .get_instance(id)
                .ok_or_else(|| anyhow::anyhow!("Session is unknown to this view"))?;
            // A newly configured tool may not have been sampled in this projection yet.
            // The daemon must determine ownership from its fresh fenced metadata; a
            // missing observation is not presumed absence or permission to adopt.
            if let Some(observation) = row.auxiliary.iter().find(|observation|
                matches!(&observation.target, crate::session::AuxiliaryTarget::Tool { tool_name: name } if name == tool_name)) {
                if let Some(identity) = &observation.pane.legacy_tool {
                    let adoption = crate::session::LegacyToolAdoption {
                        tmux_session: observation
                            .pane
                            .tmux_session
                            .clone()
                            .ok_or_else(|| anyhow::anyhow!("Legacy pane name unavailable"))?,
                        identity: identity.identity.clone(),
                        server: identity.server.clone(),
                        profile: row.source_profile.clone(),
                        lifecycle_generation: row.lifecycle_generation,
                    };
                    let message = format!("Adopt legacy tool '{}' for '{}'\nRow: {} / {} / generation {}\nTmux: {} ({})\nConfirm ownership of this exact unmarked pane before opening it.",
                        tool_name, row.title, row.source_profile, row.id, row.lifecycle_generation,
                        adoption.tmux_session, adoption.identity);
                    self.pending_legacy_tool_preparation = Some(PendingLegacyToolPreparation {
                        id: id.to_owned(),
                        pane,
                        size,
                        intent,
                        adoption,
                        profile_filter: self.active_profile.clone(),
                        view_mode: self.view_mode.clone(),
                        terminal_mode: self.get_terminal_mode(id),
                    });
                    self.confirm_dialog = Some(
                        ConfirmDialog::new("Adopt Legacy Tool", &message, "adopt_legacy_tool")
                            .buttons("Adopt", "Cancel"),
                    );
                    return Ok(());
                }
                anyhow::ensure!(
                    observation.pane.state != crate::session::PanePresence::Unknown,
                    "Tool ownership is unavailable, invalid, or ambiguous; no tool was opened"
                );
            }
        }
        self.prepare_native_attachment_authorized(id, pane, size, intent, None)
    }

    pub(super) fn confirm_legacy_tool_preparation(&mut self) -> anyhow::Result<()> {
        let pending = self
            .pending_legacy_tool_preparation
            .take()
            .ok_or_else(|| anyhow::anyhow!("Legacy tool confirmation is no longer available"))?;
        anyhow::ensure!(
            self.selected_session.as_deref() == Some(&pending.id)
                && self.active_profile == pending.profile_filter
                && self.view_mode == pending.view_mode
                && self.get_terminal_mode(&pending.id) == pending.terminal_mode,
            "Tool selection changed while confirmation was open"
        );
        let row = self
            .get_instance(&pending.id)
            .ok_or_else(|| anyhow::anyhow!("Session no longer exists"))?;
        anyhow::ensure!(
            row.source_profile == pending.adoption.profile
                && row.lifecycle_generation == pending.adoption.lifecycle_generation,
            "Session identity changed while confirmation was open"
        );
        self.prepare_native_attachment_authorized(
            &pending.id,
            pending.pane,
            pending.size,
            pending.intent,
            Some(pending.adoption),
        )
    }

    fn prepare_native_attachment_authorized(
        &mut self,
        id: &str,
        pane: NativePane,
        size: Option<(u16, u16)>,
        intent: PaneIntent,
        adoption: Option<crate::session::LegacyToolAdoption>,
    ) -> anyhow::Result<()> {
        self.cancel_native_attachment();
        anyhow::ensure!(
            self.selected_session.as_deref() == Some(id),
            "Session is no longer selected"
        );
        anyhow::ensure!(
            self.get_instance(id).is_some_and(|inst| !inst.is_trashed()),
            "Trash sessions are read-only"
        );
        // The applied snapshot can trail by a frame; the profile the fence
        // compares comes from the row this view holds either way.
        let source_profile = self
            .session_feed
            .applied_session(id)
            .map(|row| row.profile.clone())
            .or_else(|| {
                self.get_instance(id)
                    .map(|inst| inst.source_profile.clone())
            })
            .ok_or_else(|| anyhow::anyhow!("Session is unknown to this view"))?;
        let only_if_running = intent.only_if_running();
        let require_idle_evidence = matches!(&intent, PaneIntent::Send { .. });
        let preparation = match &pane {
            NativePane::Agent if require_idle_evidence => {
                self.session_feed
                    .ensure_agent_for_send(id.into(), size, only_if_running)?
            }
            NativePane::Agent => {
                self.session_feed
                    .ensure_agent(id.into(), size, only_if_running)?
            }
            NativePane::Auxiliary(target) => self.session_feed.ensure_auxiliary(
                id.into(),
                target.clone(),
                size,
                adoption,
                only_if_running,
            )?,
        };
        // An admitted resend supersedes this target's old reopening record and
        // any unshown refusal, even if Send Failed was already visible earlier.
        // A legacy-tool confirmation or failed preparation is not an admission.
        if let PaneIntent::Send { target, .. } = &intent {
            self.deferred_refusal_dialog
                .retain(|(session, refused_target, _)| session != id || refused_target != target);
            if self
                .refused_send
                .as_ref()
                .is_some_and(|(session, refused_target, ..)| {
                    session == id && refused_target == target
                })
            {
                self.refused_send = None;
            }
        }
        self.pending_native_attachment = Some(PendingNativeAttachment {
            id: id.into(),
            pane,
            profile_filter: self.active_profile.clone(),
            source_profile,
            view_mode: self.view_mode.clone(),
            terminal_mode: self.get_terminal_mode(id),
            intent,
            size,
            only_if_running,
            preparation,
            checking_recovery: false,
        });
        Ok(())
    }

    /// Prepare the pane a live-send target needs, remembering that entering
    /// live send is the continuation.
    pub(in crate::tui) fn prepare_live_send_target(
        &mut self,
        id: &str,
        target: crate::tui::home::live_send::LiveSendTarget,
        size: Option<(u16, u16)>,
    ) -> anyhow::Result<()> {
        let pane = NativePane::for_live_send(&target)?;
        self.prepare_native_attachment(id, pane, size, PaneIntent::LiveSend(target))
    }

    /// Like [`Self::prepare_live_send_target`], for a click: a pane that ended is refused.
    pub(super) fn prepare_focus_target(
        &mut self,
        id: &str,
        target: crate::tui::home::live_send::LiveSendTarget,
        size: Option<(u16, u16)>,
    ) -> anyhow::Result<()> {
        let pane = NativePane::for_live_send(&target)?;
        self.prepare_native_attachment(id, pane, size, PaneIntent::Focus(target))
    }

    /// Prepare the pane a message is addressed to and remember the delivery. A refusal is shown
    /// as a refused send, so the dialog reopens with the text.
    pub(in crate::tui) fn prepare_send_target(
        &mut self,
        id: &str,
        target: crate::tui::home::live_send::LiveSendTarget,
        message: String,
        size: Option<(u16, u16)>,
    ) -> anyhow::Result<()> {
        let pane = NativePane::for_live_send(&target)?;
        // The submitted text carries the draft it was pre-filled with; a superseded send puts it back.
        self.send_drafts.remove(&(id.to_owned(), target.clone()));
        let intent = PaneIntent::Send {
            message: message.clone(),
            target: target.clone(),
        };
        let Err(error) = self.prepare_native_attachment(id, pane, size, intent) else {
            return Ok(());
        };
        let title = self.send_title(id);
        self.refuse_send(id, target, &title, &message, &error.to_string());
        Err(error)
    }

    /// Drops the pending preparation as superseded by the person's own action.
    pub(super) fn cancel_native_attachment(&mut self) {
        self.drop_native_attachment(send::Dropped::Superseded);
    }

    /// Drops the pending preparation; a send among them keeps its text as `why` says.
    pub(super) fn drop_native_attachment(&mut self, why: send::Dropped) {
        self.pending_legacy_tool_preparation = None;
        self.pending_plugin_page = None;
        self.held_input = None;
        if let Some(pending) = self.pending_native_attachment.take() {
            self.drop_pending(pending, why);
        }
    }

    fn drop_pending(&mut self, pending: PendingNativeAttachment, why: send::Dropped) {
        pending.preparation.lease.cancel_continuation();
        if let PaneIntent::Send { message, target } = pending.intent {
            self.keep_unsent(&pending.id, target, &message, why);
        }
    }

    /// Why the pending preparation no longer fits the view, if it doesn't. Causes the person
    /// didn't choose are checked first, so they show as refusals.
    fn stale_native_attachment(&self, pending: &PendingNativeAttachment) -> Option<send::Dropped> {
        use send::Dropped::{Refused, Superseded};
        if pending.preparation.lease.revoked() {
            return Some(Refused(send::NATIVE_UNAVAILABLE));
        }
        match self.get_instance(&pending.id) {
            None => return Some(Refused(send::SESSION_GONE)),
            Some(inst) if inst.is_trashed() => return Some(Refused(send::TRASH_READ_ONLY)),
            Some(_) => {}
        }
        if self.info_dialog.is_some() {
            return Some(Refused(send::SEND_INTERRUPTED));
        }
        let superseded = !pending.preparation.lease.is_valid()
            || self.selected_session.as_deref() != Some(&pending.id)
            || self.active_profile != pending.profile_filter
            || self.view_mode != pending.view_mode
            || self.get_terminal_mode(&pending.id) != pending.terminal_mode
            || self.has_non_live_send_overlay()
            || self
                .session_feed
                .applied_session(&pending.id)
                .is_none_or(|row| row.profile != pending.source_profile);
        superseded.then_some(Superseded)
    }

    pub(in crate::tui) fn reconcile_native_attachment(&mut self) {
        let why = self
            .pending_native_attachment
            .as_ref()
            .and_then(|pending| self.stale_native_attachment(pending));
        if let Some(why) = why {
            self.drop_native_attachment(why);
        }
        self.drop_stale_plugin_page();
    }

    pub(in crate::tui) fn take_native_attachment(&mut self) -> Option<ReadyNativeAttachment> {
        use tokio::sync::oneshot::error::TryRecvError;
        self.reconcile_native_attachment();
        let result = self
            .pending_native_attachment
            .as_mut()?
            .preparation
            .result
            .try_recv();
        if matches!(result, Err(TryRecvError::Empty)) {
            return None;
        }
        let mut pending = self.pending_native_attachment.take()?;
        self.settle_held_input(match &result {
            Ok(Ok(ready)) => ready.input_pane.clone(),
            _ => None,
        });
        // A failed start is shown, also to a click that waited behind it.
        let settled = pending.only_if_running || matches!(result, Ok(Ok(_)));
        if settled
            && pending.only_if_running != pending.intent.only_if_running()
            && pending.preparation.lease.is_valid()
        {
            self.prepare_waiting_intent(pending);
            return None;
        }
        let error = match result {
            Ok(Ok(ready)) if pending.preparation.lease.is_valid() => {
                if let Some(recovery) = ready.recovery.as_ref() {
                    let current = self.session_feed.applied_session(&pending.id);
                    if !current.is_some_and(|row| {
                        row.lifecycle_generation == recovery.generation
                            && row.agent_pane.state == crate::session::PanePresence::Alive
                            && row.agent_pane.tmux_session.as_deref() == Some(&ready.tmux_name)
                            && !matches!(row.status.as_str(), "Stopped" | "Creating" | "Deleting")
                    }) {
                        return self.refuse_native_attachment(
                            pending,
                            "The prepared agent changed before input could be delivered.",
                        );
                    }
                    if !pending.checking_recovery {
                        // Wait off the UI thread, then recheck the applied row above
                        // before handing the result to any continuation.
                        let (tx, rx) = tokio::sync::oneshot::channel();
                        let lease = pending.preparation.lease.clone();
                        let spawn = std::thread::Builder::new().spawn(move || {
                            if tx.is_closed() || !lease.is_valid() {
                                return;
                            }
                            let Some(recovery) = ready.recovery.as_ref() else {
                                return;
                            };
                            let deadline = crate::tmux::TmuxCommandDeadline::until(
                                std::time::Instant::now() + std::time::Duration::from_millis(250),
                            );
                            let confirmed = crate::tmux::Session::from_name(&ready.tmux_name)
                                .matches_agent_pane(&recovery.identity, &deadline)
                                .unwrap_or(false);
                            let result = if confirmed {
                                Ok(ready)
                            } else {
                                Err(concat!(
                                    "Could not confirm the agent is still running ",
                                    "in the prepared pane."
                                )
                                .into())
                            };
                            _ = tx.send(result);
                        });
                        if let Err(error) = spawn {
                            return self.refuse_native_attachment(
                                pending,
                                &format!("Could not start the agent pane check: {error}"),
                            );
                        }
                        pending.checking_recovery = true;
                        pending.preparation.result = rx;
                        self.pending_native_attachment = Some(pending);
                        return None;
                    }
                }
                return Some(ReadyNativeAttachment {
                    id: pending.id,
                    tmux_name: ready.tmux_name,
                    recovery: ready.recovery,
                    input_pane: ready.input_pane,
                    lease: pending.preparation.lease,
                    intent: pending.intent,
                });
            }
            Ok(Ok(_)) => {
                let why = if pending.preparation.lease.revoked() {
                    send::Dropped::Refused(send::NATIVE_UNAVAILABLE)
                } else {
                    send::Dropped::Superseded
                };
                self.drop_pending(pending, why);
                return None;
            }
            Ok(Err(error)) => error,
            Err(_) => "Runtime preparation interrupted".into(),
        };
        self.refuse_native_attachment(pending, &error)
    }

    /// Ask for the pane again, now that the preparation the intent waited behind has settled.
    fn prepare_waiting_intent(&mut self, pending: PendingNativeAttachment) {
        let held = self.held_input.take();
        match self.prepare_native_attachment(
            &pending.id,
            pending.pane,
            pending.size,
            pending.intent,
        ) {
            Ok(()) => self.held_input = held,
            Err(error) => {
                self.info_dialog = Some(InfoDialog::sized_to_fit(
                    "Live send failed",
                    &error.to_string(),
                ));
            }
        }
    }

    fn refuse_native_attachment(
        &mut self,
        pending: PendingNativeAttachment,
        error: &str,
    ) -> Option<ReadyNativeAttachment> {
        pending.preparation.lease.cancel_continuation();
        let title = match pending.intent {
            PaneIntent::Preview => "Tool preview failed",
            PaneIntent::Attach => "Attachment failed",
            PaneIntent::LiveSend(_) | PaneIntent::Focus(_) => "Live send failed",
            PaneIntent::Send { message, target } => {
                let title = self.send_title(&pending.id);
                // The feed queues an unknown preparation outcome for its own
                // resolution. Send Failed explains that no text was delivered;
                // do not repeat the raw transport cause in that dialog.
                let refusal = if self
                    .pending_indeterminate_queue
                    .iter()
                    .any(|(id, _)| id == &pending.id)
                {
                    send::NATIVE_UNAVAILABLE
                } else {
                    error
                };
                self.refuse_send(&pending.id, target, &title, &message, refusal);
                return None;
            }
        };
        self.info_dialog = Some(InfoDialog::sized_to_fit(title, error));
        None
    }

    /// Attach only after this restart's receipt and its compatible snapshot.
    pub fn restart_then_attach(
        &mut self,
        id: &str,
        size: Option<(u16, u16)>,
        skip_on_launch: bool,
    ) {
        self.queue_launch_then_attach(id, size, Some(skip_on_launch));
    }

    pub fn start_then_attach(&mut self, id: &str, size: Option<(u16, u16)>) {
        self.queue_launch_then_attach(id, size, None);
    }

    fn queue_launch_then_attach(
        &mut self,
        id: &str,
        size: Option<(u16, u16)>,
        restart_skip_on_launch: Option<bool>,
    ) {
        if self.restart_in_flight.contains(id) {
            return;
        }
        let Some(instance) = self.get_instance(id) else {
            return;
        };
        if instance.is_trashed() {
            return;
        }
        let source_profile = instance.source_profile.clone();
        self.cancel_native_attachment();
        let preparation = if let Some(skip_on_launch) = restart_skip_on_launch {
            let body = crate::daemon::RestartSessionBody {
                size: size.and_then(|(cols, rows)| {
                    Some(crate::daemon::TerminalSize {
                        cols: std::num::NonZeroU16::new(cols)?,
                        rows: std::num::NonZeroU16::new(rows)?,
                    })
                }),
                skip_on_launch,
                ..Default::default()
            };
            self.session_feed.restart_agent(id.into(), body)
        } else {
            self.session_feed.start_agent(id.into(), size)
        };
        match preparation {
            Ok(preparation) => {
                self.pending_native_attachment = Some(PendingNativeAttachment {
                    id: id.into(),
                    profile_filter: self.active_profile.clone(),
                    source_profile,
                    view_mode: self.view_mode.clone(),
                    terminal_mode: self.get_terminal_mode(id),
                    pane: NativePane::Agent,
                    intent: PaneIntent::Attach,
                    size,
                    only_if_running: false,
                    preparation,
                    checking_recovery: false,
                });
                self.restart_in_flight.insert(id.into());
            }
            Err(error) => {
                self.info_dialog = Some(InfoDialog::new(
                    if restart_skip_on_launch.is_some() {
                        "Restart failed"
                    } else {
                        "Start failed"
                    },
                    &format!("{error}\nReconnect the runtime and try again."),
                ))
            }
        }
    }

    /// Submit a daemon stop for id through the feed. The daemon snapshot remains authoritative.
    pub(in crate::tui) fn submit_daemon_stop_via_ui(&mut self, id: &str) -> anyhow::Result<()> {
        self.submit_daemon_stop(id).map(|_| ())
    }

    /// Submit a daemon stop and surface a refusal without mutating local state.
    pub(in crate::tui) fn submit_daemon_stop(&mut self, id: &str) -> anyhow::Result<bool> {
        match self
            .session_feed
            .submit(id.to_string(), crate::daemon::SessionMutation::Stop)
        {
            Ok(()) => Ok(true),
            Err(error) => {
                self.info_dialog = Some(InfoDialog::sized_to_fit(
                    "Stop failed",
                    &format!(
                        "Could not stop the session: {error}\nReconnect the runtime and try again."
                    ),
                ));
                Ok(false)
            }
        }
    }

    /// Get the terminal mode for a session (uses config default if not set)
    pub fn get_terminal_mode(&self, session_id: &str) -> TerminalMode {
        self.terminal_modes
            .get(session_id)
            .copied()
            .unwrap_or(self.default_terminal_mode)
    }

    /// Toggle terminal mode between Container and Host for a session
    pub fn toggle_terminal_mode(&mut self, session_id: &str) {
        self.cancel_native_attachment();
        let current = self.get_terminal_mode(session_id);
        let new_mode = match current {
            TerminalMode::Container => TerminalMode::Host,
            TerminalMode::Host => TerminalMode::Container,
        };
        self.terminal_modes.insert(session_id.to_string(), new_mode);
    }
    /// The terminal a session's Terminal view shows: its chosen mode when
    /// sandboxed, otherwise always the host terminal.
    pub(super) fn effective_terminal_mode(&self, session_id: &str) -> TerminalMode {
        match self.get_instance(session_id) {
            Some(inst) if inst.is_sandboxed() => self.get_terminal_mode(session_id),
            _ => TerminalMode::Host,
        }
    }

    /// Use the canonical observation of the selected paired terminal.
    pub(super) fn paired_terminal_running_for_display(&self, inst: &Instance) -> bool {
        use crate::session::{AuxiliaryTarget, PanePresence};
        let target = match self.effective_terminal_mode(&inst.id) {
            TerminalMode::Container => AuxiliaryTarget::Container { index: 0 },
            TerminalMode::Host => AuxiliaryTarget::Host { index: 0 },
        };
        matches!(
            inst.auxiliary_presence(&target),
            PanePresence::Alive | PanePresence::Dead
        )
    }
}
