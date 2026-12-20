//! Getting a pane warm enough to take live input, and the resize that
//! follows.

use super::*;

impl HomeView {
    fn agent_pane_is_warm(&self, session_id: &str) -> bool {
        let Some(inst) = self.get_instance(session_id) else {
            return false;
        };
        if !matches!(
            inst.status,
            crate::session::Status::Running
                | crate::session::Status::Waiting
                | crate::session::Status::Idle
                | crate::session::Status::Unknown
        ) {
            return false;
        }
        inst.tmux_session().is_ok_and(|s| s.exists())
    }

    /// Auxiliary warmth follows its own observation, independently of agent status.
    fn target_pane_is_warm(&self, session_id: &str, target: &live_send::LiveSendTarget) -> bool {
        let Some(inst) = self.get_instance(session_id) else {
            return false;
        };
        use crate::session::{AuxiliaryTarget, PanePresence};
        let presence = match target {
            live_send::LiveSendTarget::Agent => return self.agent_pane_is_warm(session_id),
            live_send::LiveSendTarget::Terminal => {
                inst.auxiliary_presence(&AuxiliaryTarget::Host { index: 0 })
            }
            live_send::LiveSendTarget::ContainerTerminal => {
                inst.auxiliary_presence(&AuxiliaryTarget::Container { index: 0 })
            }
            live_send::LiveSendTarget::Tool(name) => inst.tool_presence(name),
            live_send::LiveSendTarget::Page(_) => return false,
        };
        presence == PanePresence::Alive
    }

    pub(in crate::tui) fn input_preparation_feedback(
        &mut self,
        id: &str,
        target: &live_send::LiveSendTarget,
    ) -> Option<&'static str> {
        // An Error with a surviving pane may be a failed request or a shell
        // left by a dead agent. Only the daemon's Ensure can distinguish them.
        if matches!(target, live_send::LiveSendTarget::Agent)
            && self.get_instance(id).is_some_and(|inst| {
                inst.status == crate::session::Status::Error
                    && inst.agent_pane.state == crate::session::PanePresence::Alive
            })
        {
            return Some("Checking agent...");
        }
        if self.target_pane_is_warm(id, target) {
            return None;
        }
        self.set_instance_status(id, crate::session::Status::Starting);
        Some("Reviving session...")
    }

    /// Size to boot a cold/dead pane at on live-send entry: the visible
    /// preview output rect when known, else the full terminal. Seeding the boot
    /// here avoids an initial reflow; any post-toast geometry change is queued
    /// through the size-owning worker. Falls back to the terminal size for the
    /// rare entry with no prior preview frame, and to `None` if neither is
    /// available so tmux keeps its default.
    pub(in crate::tui) fn live_send_boot_size(&self) -> Option<(u16, u16)> {
        let pane = self.preview_pane_area;
        if pane.width > 0 && pane.height > 0 {
            Some((pane.width, pane.height))
        } else {
            // A zero-dimension terminal size is as unusable as none, so drop it and let
            // the start path keep tmux's default rather than be handed `-x 0`.
            crate::terminal::get_size().filter(|(cols, rows)| *cols > 0 && *rows > 0)
        }
    }

    /// Take the target the next live-send entry should prepare.
    pub(in crate::tui) fn take_live_send_target(
        &mut self,
    ) -> crate::tui::home::live_send::LiveSendTarget {
        std::mem::replace(
            &mut self.pending_live_send_target,
            crate::tui::home::live_send::LiveSendTarget::Agent,
        )
    }

    /// Enter live send against a pane the daemon has already confirmed ready.
    /// Recovery keeps the receipt's physical pane for both preview and input.
    pub(in crate::tui) fn enter_live_send_with(
        &mut self,
        session_id: &str,
        tmux_name: &str,
        target: crate::tui::home::live_send::LiveSendTarget,
        lease: crate::tui::session_feed::NativeLease,
        pinned_pane: Option<crate::daemon::AgentPaneIdentity>,
        input_pane: Option<crate::session::LegacyToolObservation>,
    ) -> Result<(), ()> {
        if !lease.is_valid() || !self.session_feed.native_interaction_available() {
            return Err(());
        }
        if self
            .get_instance(session_id)
            .is_none_or(|inst| inst.is_trashed())
        {
            return Err(());
        }
        // An archived or trashed agent takes no input, even with a live pane
        // (#4118). The runtime refuses the prepare before this point, so the
        // check only decides which refusal the operator reads; what it reads
        // is the runtime's own committed snapshot, not a local guess.
        if matches!(target, live_send::LiveSendTarget::Agent) {
            if let Some(blocked) = self.start_blocked(session_id) {
                self.info_dialog = Some(InfoDialog::new("Live send failed", &blocked.to_string()));
                return Err(());
            }
        }
        let Some(input_pane) = input_pane else {
            let message = if self.session_feed.version_mismatch().is_some() {
                "Restart the Daemon to use Live Send with this version of AoE."
            } else {
                "Could not confirm the terminal pane. Open live send again."
            };
            self.info_dialog = Some(InfoDialog::new("Live send failed", message));
            return Err(());
        };
        let inst = match self.get_instance(session_id) {
            Some(inst) => inst.clone(),
            None => {
                self.info_dialog = Some(InfoDialog::new(
                    "Live send failed",
                    "Session disappeared before live mode could start.",
                ));
                return Err(());
            }
        };
        if pinned_pane.as_ref()
            != self
                .live_send_worker
                .as_ref()
                .and_then(live_send::LiveSendWorker::pinned_identity)
                .map(std::sync::Arc::as_ref)
        {
            self.preview_cache = PreviewCache::default();
            self.preview_scroll_offset = 0;
            self.preview_explicit_tail = false;
            self.clear_preview_selection();
        }
        // Show the pane the keys now reach. A no-op on entry, where the target was picked
        // from the view; it flips the view on a leader `t` swap.
        if let Some(view_mode) = target.view_mode().filter(|mode| *mode != self.view_mode) {
            self.view_mode = view_mode;
            self.preview_scroll_offset = 0;
        }
        let state = self.live_state(Some(inst.id.clone()), inst.title, tmux_name, target);
        self.go_live(state, lease, pinned_pane, input_pane);
        // Entering live-send means the user is now viewing this session, so
        // clear any unread marker.
        self.clear_unread_on_view(&inst.id);
        // Live mode takes over the pane's size from here, so drop the non-live resize
        // bookkeeping and let exiting re-assert the preview geometry cleanly.
        self.clear_preview_pane_sync(session_id);
        self.stamp_last_accessed(session_id);
        Ok(())
    }

    pub(super) fn live_state(
        &self,
        session_id: Option<String>,
        title: String,
        tmux_name: &str,
        target: live_send::LiveSendTarget,
    ) -> live_send::LiveSendState {
        // The exit and leader applied with the keymap, not a fresh read: the watcher defers
        // reloads during live mode, and a target switch must not mix the two snapshots.
        let live_send::LiveSendChords {
            exit: exit_chords,
            leader,
        } = self.live_send_chords.clone();
        live_send::LiveSendState {
            session_id,
            title,
            tmux_name: tmux_name.to_string(),
            target,
            exit_chords,
            leader,
        }
    }

    /// Send keys to `state`'s pane from here on. The caller settled that it may take them.
    pub(super) fn go_live(
        &mut self,
        state: live_send::LiveSendState,
        lease: crate::tui::session_feed::NativeLease,
        pinned_pane: Option<crate::daemon::AgentPaneIdentity>,
        input_pane: crate::session::LegacyToolObservation,
    ) {
        let tmux_name = state.tmux_name.clone();
        let prev_tmux_name = self
            .live_send
            .as_ref()
            .map(|state| state.tmux_name.clone())
            .filter(|name| name != &tmux_name);
        if let Some(name) = prev_tmux_name {
            let was_pinned = self.live_pinned_pane().is_some();
            self.live_send_worker = None;
            // The render reconcile retargets the capture worker, but drop the previous
            // session's cached previews here so the first frames after the switch don't
            // paint session A's content under session B's header while B's worker spins up.
            // All targets are cleared, since a switch can retarget to Terminal or
            // ContainerTerminal and the view can flip to any of them right after.
            self.preview_cache = PreviewCache::default();
            self.terminal_preview_cache = PreviewCache::default();
            self.container_terminal_preview_cache = PreviewCache::default();
            self.tool_preview_cache = PreviewCache::default();
            if !was_pinned {
                crate::tmux::Session::from_name(&name).reset_size_to_latest_client();
            }
        }
        // Live mode owns the pane again, so the preview may re-arm the VT pipe.
        self.live_takeover = None;
        let watch_shell = state.target == live_send::LiveSendTarget::Agent;
        self.live_send = Some(state);
        // Ensure the long-lived preview capture worker exists so its waker can go to the
        // send worker below. It is not otherwise spawned here (it follows the displayed pane
        // for every view and is retargeted by `sync_preview_capture_worker` on the next
        // render), but it is already running whenever a session was previewed before entry;
        // spawning now closes the rare cold gap.
        if self.preview_capture_worker.is_none() {
            let worker = live_send::LiveCaptureWorker::spawn(self.preview_wake.clone());
            worker.set_native_input_lease(self.session_feed.native_input_lease());
            self.preview_capture_worker = Some(worker);
        }
        // Nudge the capture worker after each dispatched batch so typed echo is captured
        // immediately rather than a full fast-cadence cycle later.
        let capture_wake = self
            .preview_capture_worker
            .as_ref()
            .map(live_send::LiveCaptureWorker::waker);
        // The worker owns both the native lease and any recovery pin.
        self.live_send_worker = Some(live_send::LiveSendWorker::spawn_for_pane(
            tmux_name,
            capture_wake,
            lease,
            pinned_pane,
            Some(input_pane),
            watch_shell,
        ));
        // Start every live-mode entry (including a switch from another
        // session) with a disarmed leader menu, so a half-entered chord
        // can't carry over from a prior target.
        self.live_send_pending_leader = false;
        // The first post-toast draw queues the settled geometry through the
        // size-owning worker, even when a prior session used the same size.
        self.live_send_last_resize = None;
        self.live_send_resize_retry_at = None;
    }
}
